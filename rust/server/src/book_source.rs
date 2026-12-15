//! 远程书源（Legado / 阅读书源）的导入、搜索与收藏（对应 book_source.py）。
//!
//! 下载流水线在 `source_download.rs`。规则解析在 `source_rules.rs`。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::Local;
use regex::Regex;
use reqwest::blocking::{Client, ClientBuilder, Response as HttpResponse};
use reqwest::cookie::Jar;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use reqwest::Method;
use serde_json::{json, Map, Number, Value};
use sha1::{Digest, Sha1};
use url::{Host, Url};

use crate::source_rules::{
    apply_rule, is_js_rule, parse_dom, py_str, py_truthy, value_text, values_text, RVal,
};
use crate::source_store;

pub const MAX_SOURCE_LIST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PAGE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_SOURCES: usize = 1000;

const DEFAULT_HEADERS: [(&str, &str); 4] = [
    (
        "User-Agent",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
    ),
    (
        "Accept",
        "text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8",
    ),
    ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.6"),
    ("Accept-Encoding", "gzip"),
];

#[derive(Debug, Clone)]
pub struct SourceError(pub String);

impl SourceError {
    pub fn new(message: impl Into<String>) -> Self {
        SourceError(message.into())
    }
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SourceError {}

pub fn source_now_iso() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

// ---------------------------------------------------------------------------
// 通用工具
// ---------------------------------------------------------------------------

fn parse_number(token: &str) -> Option<Value> {
    let cleaned = token.replace('_', "");
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    let (sign, rest) = if let Some(r) = lower.strip_prefix('-') {
        (-1i64, r)
    } else if let Some(r) = lower.strip_prefix('+') {
        (1i64, r)
    } else {
        (1i64, lower.as_str())
    };
    if let Some(hex) = rest.strip_prefix("0x") {
        let n = i64::from_str_radix(hex, 16).ok()?;
        return Some(Value::Number(Number::from(n.checked_mul(sign)?)));
    }
    if let Some(oct) = rest.strip_prefix("0o") {
        let n = i64::from_str_radix(oct, 8).ok()?;
        return Some(Value::Number(Number::from(n.checked_mul(sign)?)));
    }
    if let Some(bin) = rest.strip_prefix("0b") {
        let n = i64::from_str_radix(bin, 2).ok()?;
        return Some(Value::Number(Number::from(n.checked_mul(sign)?)));
    }
    if rest.contains('.') || rest.contains('e') {
        let value = cleaned.parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        Number::from_f64(value).map(Value::Number)
    } else {
        let n = cleaned.parse::<i64>().ok()?;
        Some(Value::Number(Number::from(n)))
    }
}

struct PyLiteralParser<'a> {
    chars: Vec<char>,
    pos: usize,
    _marker: std::marker::PhantomData<&'a str>,
}

impl<'a> PyLiteralParser<'a> {
    fn new(input: &'a str) -> Self {
        PyLiteralParser {
            chars: input.chars().collect(),
            pos: 0,
            _marker: std::marker::PhantomData,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse(&mut self) -> Result<Value, ()> {
        self.skip_ws();
        let value = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.chars.len() {
            return Err(());
        }
        Ok(value)
    }

    fn parse_value(&mut self) -> Result<Value, ()> {
        self.skip_ws();
        let ch = self.peek().ok_or(())?;
        match ch {
            '{' => self.parse_dict(),
            '[' => self.parse_list(),
            '(' => self.parse_tuple(),
            '\'' | '"' => self.parse_string().map(Value::String),
            _ => self.parse_atom(),
        }
    }

    fn parse_atom(&mut self) -> Result<Value, ()> {
        let rest: String = self.chars[self.pos..].iter().collect();
        for (keyword, value) in [
            ("True", Value::Bool(true)),
            ("False", Value::Bool(false)),
            ("None", Value::Null),
        ] {
            if let Some(after) = rest.strip_prefix(keyword) {
                let next_ok = after
                    .chars()
                    .next()
                    .map(|c| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(true);
                if next_ok {
                    self.pos += keyword.chars().count();
                    return Ok(value);
                }
            }
        }
        let start = self.pos;
        let mut saw_digit = false;
        while let Some(c) = self.peek() {
            let allowed = c.is_ascii_alphanumeric()
                || matches!(c, '.' | '+' | '-' | '_')
                || c.is_whitespace() && false;
            if !allowed {
                break;
            }
            if c.is_ascii_digit() {
                saw_digit = true;
            }
            self.pos += 1;
        }
        if !saw_digit || self.pos == start {
            return Err(());
        }
        let token: String = self.chars[start..self.pos].iter().collect();
        parse_number(&token).ok_or(())
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        let quote = self.peek().ok_or(())?;
        // 三引号字符串
        if self.chars.get(self.pos + 1) == Some(&quote)
            && self.chars.get(self.pos + 2) == Some(&quote)
        {
            self.pos += 3;
            let mut out = String::new();
            while self.pos < self.chars.len() {
                if self.peek() == Some(quote)
                    && self.chars.get(self.pos + 1) == Some(&quote)
                    && self.chars.get(self.pos + 2) == Some(&quote)
                {
                    self.pos += 3;
                    return Ok(out);
                }
                let ch = self.chars[self.pos];
                self.pos += 1;
                if ch == '\\' && self.pos < self.chars.len() {
                    let escaped = self.parse_escape()?;
                    out.push(escaped);
                } else {
                    out.push(ch);
                }
            }
            return Err(());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.chars.len() {
            let ch = self.chars[self.pos];
            self.pos += 1;
            if ch == quote {
                return Ok(out);
            }
            if ch == '\\' {
                if self.pos >= self.chars.len() {
                    return Err(());
                }
                if self.chars[self.pos] == '\n' {
                    self.pos += 1;
                    continue;
                }
                out.push(self.parse_escape()?);
            } else if ch == '\n' || ch == '\r' {
                return Err(());
            } else {
                out.push(ch);
            }
        }
        Err(())
    }

    fn parse_escape(&mut self) -> Result<char, ()> {
        let ch = *self.chars.get(self.pos).ok_or(())?;
        self.pos += 1;
        let simple = match ch {
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'a' => Some('\x07'),
            'b' => Some('\x08'),
            'f' => Some('\x0c'),
            'v' => Some('\x0b'),
            '\\' => Some('\\'),
            '\'' => Some('\''),
            '"' => Some('"'),
            '\n' => Some('\n'),
            _ => None,
        };
        if let Some(simple) = simple {
            return Ok(simple);
        }
        if ch.is_ascii_digit() {
            let mut value = ch.to_digit(8).unwrap_or(0);
            for _ in 0..2 {
                match self.peek().and_then(|c| c.to_digit(8)) {
                    Some(digit) => {
                        value = value * 8 + digit;
                        self.pos += 1;
                    }
                    None => break,
                }
            }
            return char::from_u32(value).ok_or(());
        }
        let width = match ch {
            'x' => 2,
            'u' => 4,
            'U' => 8,
            _ => return Ok(ch),
        };
        let mut hex = String::new();
        for _ in 0..width {
            let digit = self.peek().ok_or(())?;
            if !digit.is_ascii_hexdigit() {
                return Err(());
            }
            hex.push(digit);
            self.pos += 1;
        }
        let code = u32::from_str_radix(&hex, 16).map_err(|_| ())?;
        char::from_u32(code).ok_or(())
    }

    fn parse_dict(&mut self) -> Result<Value, ()> {
        self.pos += 1; // {
        let mut map = Map::new();
        loop {
            self.skip_ws();
            if self.peek() == Some('}') {
                self.pos += 1;
                return Ok(Value::Object(map));
            }
            let key = match self.peek().ok_or(())? {
                '\'' | '"' => Value::String(self.parse_string()?),
                _ => self.parse_value()?,
            };
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(());
            }
            self.pos += 1;
            let value = self.parse_value()?;
            if let Value::String(key_text) = key {
                map.insert(key_text, value);
            }
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some('}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_list(&mut self) -> Result<Value, ()> {
        self.pos += 1; // [
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                }
                Some(']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(()),
            }
        }
    }

    fn parse_tuple(&mut self) -> Result<Value, ()> {
        self.pos += 1; // (
        self.skip_ws();
        if self.peek() == Some(')') {
            self.pos += 1;
            return Ok(Value::Array(Vec::new()));
        }
        let first = self.parse_value()?;
        self.skip_ws();
        if self.peek() == Some(')') {
            self.pos += 1;
            return Ok(first);
        }
        let mut items = vec![first];
        loop {
            self.skip_ws();
            match self.peek() {
                Some(')') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                Some(',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.peek() == Some(')') {
                        self.pos += 1;
                        return Ok(Value::Array(items));
                    }
                    items.push(self.parse_value()?);
                }
                _ => return Err(()),
            }
        }
    }
}

/// 解析 JSON 或 Python 字面量（书源里的 header / options 常是单引号）。
pub fn literal(value: Option<&Value>) -> Value {
    let Some(value) = value else {
        return Value::Object(Map::new());
    };
    match value {
        Value::Object(_) | Value::Array(_) => value.clone(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Value::Object(Map::new());
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return parsed;
            }
            PyLiteralParser::new(trimmed)
                .parse()
                .unwrap_or_else(|_| Value::Object(Map::new()))
        }
        _ => Value::Object(Map::new()),
    }
}

pub fn headers_of(source: &Value) -> HashMap<String, String> {
    let data = literal(source.get("header"));
    let Value::Object(map) = data else {
        return HashMap::new();
    };
    let mut headers = HashMap::new();
    for (key, value) in map {
        headers.insert(key, py_str(&value));
    }
    headers
}

fn ipv4_blocked(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    let [a, b, c, _] = octets;
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64 && false) // 100.64/10 在 Python 中不算 private/reserved
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 240
        || (a == 255 && b == 255 && c == 255)
}

fn ipv6_blocked(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return ipv4_blocked(mapped);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || (segments[0] & 0xff00) == 0xff00
}

fn allow_private() -> bool {
    std::env::var("READER3_SOURCE_ALLOW_PRIVATE")
        .ok()
        .as_deref()
        == Some("1")
}

fn host_blocked(host: &str) -> Option<&'static str> {
    if allow_private() {
        return None;
    }
    let host = host.to_lowercase();
    let host = host.trim_matches('.');
    if host == "localhost" || host == "localhost.localdomain" || host.ends_with(".local") {
        return Some("不允许访问本机地址");
    }
    let stripped = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = stripped.parse::<IpAddr>() {
        let blocked = match ip {
            IpAddr::V4(v4) => ipv4_blocked(v4),
            IpAddr::V6(v6) => ipv6_blocked(v6),
        };
        if blocked {
            return Some("不允许访问内网地址");
        }
    }
    None
}

pub fn validate_url(url: &str) -> Result<(), SourceError> {
    let lower = url.trim().to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(SourceError::new("只支持 http/https 地址"));
    }
    let parsed = Url::parse(url.trim()).map_err(|_| SourceError::new("地址缺少域名"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(SourceError::new("只支持 http/https 地址"));
    }
    let host = match parsed.host() {
        Some(Host::Domain(domain)) => domain.to_string(),
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => ip.to_string(),
        None => return Err(SourceError::new("地址缺少域名")),
    };
    if host.trim().is_empty() {
        return Err(SourceError::new("地址缺少域名"));
    }
    if let Some(reason) = host_blocked(&host) {
        return Err(SourceError::new(reason));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 解码与 HTTP 客户端
// ---------------------------------------------------------------------------

fn decode_with(label: &str, raw: &[u8]) -> Option<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("utf-8") || trimmed.eq_ignore_ascii_case("utf8") {
        return std::str::from_utf8(raw).ok().map(|s| s.to_string());
    }
    let encoding = encoding_rs::Encoding::for_label(trimmed.as_bytes())
        .or_else(|| {
            if trimmed.eq_ignore_ascii_case("big5hkscs") {
                Some(encoding_rs::BIG5)
            } else {
                None
            }
        })?;
    let (text, had_errors) = encoding.decode_without_bom_handling(raw);
    if had_errors {
        None
    } else {
        Some(text.into_owned())
    }
}

fn meta_charset(raw: &[u8]) -> Option<String> {
    static RE: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::bytes::Regex::new(r#"(?i)charset\s*=\s*["']?\s*([\w-]+)"#).unwrap()
    });
    let head = &raw[..raw.len().min(4096)];
    let caps = re.captures(head)?;
    let group = caps.get(1)?;
    Some(String::from_utf8_lossy(group.as_bytes()).into_owned())
}

pub fn decode_bytes(raw: &[u8], charset: Option<&str>, content_type: &str) -> String {
    let mut declared: Vec<String> = Vec::new();
    if let Some(charset) = charset {
        if !charset.is_empty() {
            declared.push(charset.to_string());
        }
    }
    if let Ok(re) = Regex::new(r"(?i)charset=([\w-]+)") {
        if let Some(caps) = re.captures(content_type) {
            if let Some(m) = caps.get(1) {
                declared.push(m.as_str().to_string());
            }
        }
    }
    if let Some(meta) = meta_charset(raw) {
        declared.push(meta);
    }

    for enc in &declared {
        if let Some(text) = decode_with(enc, raw) {
            return text;
        }
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        return text.to_string();
    }
    if declared.is_empty() {
        if let Ok((text, _)) = crate::txt_import::decode_text(raw) {
            return text;
        }
    }
    if let Some(text) = decode_with("gb18030", raw) {
        return text;
    }
    if let Some(text) = decode_with("big5hkscs", raw) {
        return text;
    }
    String::from_utf8_lossy(raw).into_owned()
}

#[derive(Debug, Clone)]
pub struct Response {
    pub text: String,
    pub url: String,
    pub content_type: String,
    pub data: Option<Value>,
    pub is_json: bool,
}

pub struct Fetcher {
    headers: HashMap<String, String>,
    jar: Arc<Jar>,
    normal: RefCell<Option<Client>>,
    insecure: RefCell<Option<Client>>,
}

impl Fetcher {
    pub fn new(headers: Option<HashMap<String, String>>) -> Self {
        Fetcher {
            headers: headers.unwrap_or_default(),
            jar: Arc::new(Jar::default()),
            normal: RefCell::new(None),
            insecure: RefCell::new(None),
        }
    }

    fn build_client(&self, insecure: bool) -> Result<Client, SourceError> {
        let mut builder = ClientBuilder::new()
            .timeout(Duration::from_secs(15))
            .cookie_provider(self.jar.clone());
        if insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        builder
            .build()
            .map_err(|err| SourceError::new(format!("网络错误：{err}")))
    }

    fn client(&self, insecure: bool) -> Result<Client, SourceError> {
        let cell = if insecure { &self.insecure } else { &self.normal };
        if let Some(client) = cell.borrow().as_ref() {
            return Ok(client.clone());
        }
        let client = self.build_client(insecure)?;
        *cell.borrow_mut() = Some(client.clone());
        Ok(client)
    }

    fn send(
        &self,
        url: &str,
        options: &Value,
        insecure: bool,
    ) -> Result<HttpResponse, reqwest::Error> {
        let opts = options.as_object();
        let method_text = opts
            .and_then(|map| map.get("method"))
            .filter(|value| py_truthy(value))
            .map(py_str)
            .unwrap_or_else(|| "GET".to_string())
            .to_uppercase();
        let method = Method::from_bytes(method_text.as_bytes()).unwrap_or(Method::GET);

        let mut header_map = HeaderMap::new();
        for (key, value) in DEFAULT_HEADERS {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                header_map.insert(name, val);
            }
        }
        for (key, value) in &self.headers {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                header_map.insert(name, val);
            }
        }
        if let Some(Value::Object(extra)) = opts.and_then(|map| map.get("headers")) {
            for (key, value) in extra {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(key.as_bytes()),
                    HeaderValue::from_str(&py_str(value)),
                ) {
                    header_map.insert(name, val);
                }
            }
        }

        let body_value = opts.and_then(|map| map.get("body"));
        let data = match body_value {
            Some(value) if !value.is_null() && method != Method::GET => {
                if !header_map.contains_key(reqwest::header::CONTENT_TYPE) {
                    if let Ok(val) =
                        HeaderValue::from_str("application/x-www-form-urlencoded")
                    {
                        header_map.insert(CONTENT_TYPE, val);
                    }
                }
                Some(py_str(value).into_bytes())
            }
            _ => None,
        };

        let client = self.client(insecure).unwrap_or_else(|_| {
            // client() 只会在极端 TLS 初始化失败时出错；这里仍返回一个请求错误。
            Client::new()
        });
        let mut request = client.request(method, url).headers(header_map);
        if let Some(bytes) = data {
            request = request.body(bytes);
        }
        request.send()
    }

    pub fn fetch(
        &self,
        url: &str,
        options: Option<&Value>,
        max_bytes: usize,
    ) -> Result<Response, SourceError> {
        validate_url(url)?;
        let empty = Value::Object(Map::new());
        let options = options.unwrap_or(&empty);

        let mut response = match self.send(url, options, false) {
            Ok(resp) => resp,
            Err(err) => {
                if is_cert_error(&err) {
                    self.send(url, options, true)
                        .map_err(|err| map_request_error(&err))?
                } else {
                    return Err(map_request_error(&err));
                }
            }
        };

        let status = response.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(SourceError::new(format!("HTTP {}", status.as_u16())));
        }
        let final_url = response.url().as_str().to_string();
        validate_url(&final_url)?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();

        let mut raw = Vec::new();
        let read_result = {
            let mut limited = response.by_ref().take(max_bytes as u64 + 1);
            limited.read_to_end(&mut raw)
        };
        if let Err(err) = read_result {
            return Err(SourceError::new(format!("读取响应失败：{err}")));
        }
        if raw.len() > max_bytes {
            return Err(SourceError::new("远程内容过大"));
        }

        let charset = options
            .as_object()
            .and_then(|map| map.get("charset"))
            .and_then(|value| value.as_str());
        let text = decode_bytes(&raw, charset, &content_type);

        let mut data = None;
        let mut is_json = false;
        let stripped = text.trim_start();
        if content_type.to_lowercase().contains("json")
            || stripped.starts_with('{')
            || stripped.starts_with('[')
        {
            if let Ok(parsed) = serde_json::from_str::<Value>(stripped) {
                data = Some(parsed);
                is_json = true;
            }
        }
        Ok(Response {
            text,
            url: final_url,
            content_type,
            data,
            is_json,
        })
    }
}

fn error_chain_contains(err: &reqwest::Error, needles: &[&str]) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(item) = current {
        let text = item.to_string().to_lowercase();
        if needles.iter().any(|needle| text.contains(needle)) {
            return true;
        }
        current = item.source();
    }
    false
}

fn is_cert_error(err: &reqwest::Error) -> bool {
    error_chain_contains(err, &["certificate", "cert", "unknown issuer", "bad signature"])
}

fn map_request_error(err: &reqwest::Error) -> SourceError {
    if err.is_timeout() || error_chain_contains(&err, &["timed out", "timeout"]) {
        return SourceError::new("请求超时");
    }
    if err.is_status() {
        if let Some(status) = err.status() {
            return SourceError::new(format!("HTTP {}", status.as_u16()));
        }
    }
    if let Some(status) = err.status() {
        return SourceError::new(format!("HTTP {}", status.as_u16()));
    }
    let reason = std::error::Error::source(&err)
        .map(|source| source.to_string())
        .unwrap_or_else(|| err.to_string());
    SourceError::new(format!("网络错误：{reason}"))
}

// ---------------------------------------------------------------------------
// 书源模型
// ---------------------------------------------------------------------------

const CRITICAL_SEARCH_RULES: [&str; 3] = ["bookList", "name", "bookUrl"];

fn py_int_value(value: &Value) -> i64 {
    if !py_truthy(value) {
        return 0;
    }
    match value {
        Value::Bool(b) => {
            if *b {
                1
            } else {
                0
            }
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                u.min(i64::MAX as u64) as i64
            } else if let Some(f) = n.as_f64() {
                f as i64
            } else {
                0
            }
        }
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

#[derive(Debug, Clone)]
pub struct BookSource {
    pub raw: Value,
}

impl BookSource {
    pub fn new(raw: Value) -> Self {
        BookSource { raw }
    }

    fn raw_get(&self, key: &str) -> Option<&Value> {
        self.raw.as_object().and_then(|map| map.get(key))
    }

    fn raw_str_or(&self, key: &str, fallback: &str) -> String {
        match self.raw_get(key) {
            Some(value) if py_truthy(value) => py_str(value),
            _ => fallback.to_string(),
        }
    }

    pub fn name(&self) -> String {
        self.raw_str_or("bookSourceName", "未命名书源")
            .trim()
            .to_string()
    }

    pub fn url(&self) -> String {
        self.raw_str_or("bookSourceUrl", "")
            .trim()
            .trim_end_matches('/')
            .to_string()
    }

    pub fn group(&self) -> String {
        self.raw_str_or("bookSourceGroup", "")
            .trim()
            .to_string()
    }

    pub fn comment(&self) -> String {
        self.raw_str_or("bookSourceComment", "")
            .trim()
            .to_string()
    }

    pub fn enabled(&self) -> bool {
        match self.raw_get("enabled") {
            None => true,
            Some(value) => py_truthy(value),
        }
    }

    pub fn rule_search(&self) -> Option<&Value> {
        self.raw_get("ruleSearch").filter(|value| py_truthy(value))
    }

    pub fn rule_book_info(&self) -> Option<&Value> {
        self.raw_get("ruleBookInfo").filter(|value| py_truthy(value))
    }

    pub fn rule_toc(&self) -> Option<&Value> {
        self.raw_get("ruleToc").filter(|value| py_truthy(value))
    }

    pub fn rule_content(&self) -> Option<&Value> {
        self.raw_get("ruleContent").filter(|value| py_truthy(value))
    }

    fn rule_get<'a>(&self, rule: Option<&'a Value>, key: &str) -> Option<&'a Value> {
        rule.and_then(|value| value.as_object())
            .and_then(|map| map.get(key))
    }

    pub fn support_status(&self) -> (bool, String) {
        let source_type = self
            .raw_get("bookSourceType")
            .map(py_int_value)
            .unwrap_or(0);
        if source_type != 0 {
            return (false, "仅支持文字书源".to_string());
        }

        let search_url = self.raw_str_or("searchUrl", "");
        if search_url.is_empty() {
            return (false, "缺少搜索地址".to_string());
        }
        if is_js_rule(&Value::String(search_url)) {
            return (false, "搜索地址依赖 JavaScript".to_string());
        }

        let rule_search = self.rule_search();
        for key in CRITICAL_SEARCH_RULES {
            let rule_value = self.rule_get(rule_search, key);
            let rule = match rule_value {
                Some(value) if py_truthy(value) => py_str(value),
                _ => String::new(),
            };
            if rule.is_empty() {
                return (false, format!("缺少搜索规则 {key}"));
            }
            if is_js_rule(&Value::String(rule)) {
                return (false, format!("搜索规则 {key} 依赖 JavaScript"));
            }
        }

        let toc = self.rule_toc();
        let chapter_list_raw = self.rule_get(toc, "chapterList");
        let chapter_list = match chapter_list_raw {
            Some(value) if py_truthy(value) => py_str(value),
            _ => String::new(),
        };
        if chapter_list.trim().is_empty() {
            return (false, "缺少目录规则".to_string());
        }
        if is_js_rule(chapter_list_raw.unwrap_or(&Value::Null)) {
            return (false, "目录规则依赖 JavaScript".to_string());
        }
        for key in ["chapterName", "chapterUrl"] {
            let rule_value = self.rule_get(toc, key);
            let rule = match rule_value {
                Some(value) if py_truthy(value) => py_str(value),
                _ => String::new(),
            };
            if !rule.is_empty() && is_js_rule(&Value::String(rule)) {
                return (false, format!("目录规则 {key} 依赖 JavaScript"));
            }
        }

        let content_raw = self.rule_get(self.rule_content(), "content");
        let content = match content_raw {
            Some(value) if py_truthy(value) => py_str(value),
            _ => String::new(),
        };
        let content = content.trim().to_string();
        if content.is_empty() {
            return (false, "缺少正文规则".to_string());
        }
        if is_js_rule(&Value::String(content)) {
            return (false, "正文规则依赖 JavaScript".to_string());
        }
        (true, String::new())
    }

    pub fn summary(&self) -> Value {
        let (supported, reason) = self.support_status();
        let mut map = Map::new();
        map.insert("name".to_string(), Value::String(self.name()));
        map.insert("url".to_string(), Value::String(self.url()));
        map.insert("group".to_string(), Value::String(self.group()));
        map.insert("enabled".to_string(), Value::Bool(self.enabled()));
        map.insert("supported".to_string(), Value::Bool(supported));
        map.insert("reason".to_string(), Value::String(reason));
        map.insert("comment".to_string(), Value::String(self.comment()));
        Value::Object(map)
    }
}

#[derive(Debug, Clone)]
pub struct RemoteBook {
    pub source_url: String,
    pub source_name: String,
    pub name: String,
    pub author: String,
    pub book_url: String,
    pub cover_url: String,
    pub intro: String,
    pub kind: String,
    pub word_count: String,
    pub last_chapter: String,
    pub extra: Value,
}

impl RemoteBook {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("source_url".to_string(), Value::String(self.source_url.clone()));
        map.insert("source_name".to_string(), Value::String(self.source_name.clone()));
        map.insert("name".to_string(), Value::String(self.name.clone()));
        map.insert("author".to_string(), Value::String(self.author.clone()));
        map.insert("book_url".to_string(), Value::String(self.book_url.clone()));
        map.insert("cover_url".to_string(), Value::String(self.cover_url.clone()));
        map.insert("intro".to_string(), Value::String(self.intro.clone()));
        map.insert("kind".to_string(), Value::String(self.kind.clone()));
        map.insert("word_count".to_string(), Value::String(self.word_count.clone()));
        map.insert(
            "last_chapter".to_string(),
            Value::String(self.last_chapter.clone()),
        );
        map.insert(
            "extra".to_string(),
            if self.extra.is_object() {
                self.extra.clone()
            } else {
                Value::Object(Map::new())
            },
        );
        Value::Object(map)
    }
}

// ---------------------------------------------------------------------------
// 本地存储
// ---------------------------------------------------------------------------

fn store_lock() -> std::sync::MutexGuard<'static, ()> {
    source_store::store_lock()
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

fn store_array<'a>(store: &'a Value, key: &str) -> &'a [Value] {
    match store.get(key) {
        Some(Value::Array(items)) => items.as_slice(),
        _ => &[],
    }
}

fn set_store_array(store: &mut Value, key: &str, items: Vec<Value>) {
    if let Some(map) = store.as_object_mut() {
        map.insert(key.to_string(), Value::Array(items));
    }
}

fn source_key(source: &Value) -> (String, String) {
    let url = source
        .get("bookSourceUrl")
        .filter(|value| py_truthy(value))
        .map(py_str)
        .unwrap_or_default();
    let name = source
        .get("bookSourceName")
        .filter(|value| py_truthy(value))
        .map(py_str)
        .unwrap_or_default();
    (url.trim().trim_end_matches('/').to_string(), name.trim().to_string())
}

pub fn import_source_list(url: &str) -> Result<Value, SourceError> {
    let url = url.trim();
    if url.is_empty() {
        return Err(SourceError::new("请填写书源列表地址"));
    }
    let fetcher = Fetcher::new(None);
    let resp = fetcher.fetch(url, None, MAX_SOURCE_LIST_BYTES)?;
    let data = match resp.data {
        Some(data) => data,
        None => serde_json::from_str::<Value>(&resp.text)
            .map_err(|_| SourceError::new("书源列表不是有效的 JSON"))?,
    };
    let data = match data {
        Value::Object(map) => {
            let mut unwrapped = None;
            for key in ["sources", "data", "bookSources"] {
                if let Some(Value::Array(items)) = map.get(key) {
                    unwrapped = Some(Value::Array(items.clone()));
                    break;
                }
            }
            match unwrapped {
                Some(value) => value,
                None => Value::Object(map),
            }
        }
        other => other,
    };
    let Value::Array(entries) = data else {
        return Err(SourceError::new("书源列表格式不正确（应为 JSON 数组）"));
    };

    let mut items: Vec<Value> = Vec::new();
    for item in entries.into_iter().take(MAX_SOURCES) {
        let Value::Object(ref map) = item else {
            continue;
        };
        let name_ok = map
            .get("bookSourceName")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .map(|name| !name.trim().is_empty())
            .unwrap_or(false);
        if !name_ok {
            continue;
        }
        let url_ok = map
            .get("bookSourceUrl")
            .filter(|value| py_truthy(value))
            .map(py_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if !url_ok {
            continue;
        }
        items.push(item);
    }
    if items.is_empty() {
        return Err(SourceError::new("没有找到可用的书源"));
    }

    let mut record = Map::new();
    record.insert("url".to_string(), Value::String(url.to_string()));
    record.insert(
        "imported_at".to_string(),
        Value::String(source_now_iso()),
    );
    record.insert(
        "count".to_string(),
        Value::Number(Number::from(items.len() as u64)),
    );
    let record_value = Value::Object(record);

    let _guard = store_lock();
    let mut store = source_store::read_store();
    let mut merged: Vec<Value> = Vec::new();
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    for item in store_array(&store, "sources") {
        if item.is_object() {
            let key = source_key(item);
            if let Some(&pos) = index.get(&key) {
                merged[pos] = item.clone();
            } else {
                index.insert(key, merged.len());
                merged.push(item.clone());
            }
        }
    }
    for item in &items {
        let key = source_key(item);
        if let Some(&pos) = index.get(&key) {
            merged[pos] = item.clone();
        } else {
            index.insert(key, merged.len());
            merged.push(item.clone());
        }
    }
    set_store_array(&mut store, "sources", merged);
    let mut lists: Vec<Value> = store_array(&store, "lists")
        .iter()
        .filter(|entry| {
            entry.is_object()
                && entry.get("url").and_then(|value| value.as_str()) != Some(url)
        })
        .cloned()
        .collect();
    lists.push(record_value.clone());
    set_store_array(&mut store, "lists", lists);
    source_store::write_store(&store, &["sources", "lists"])
        .map_err(|err| SourceError::new(format!("写入书源存储失败：{err}")))?;
    Ok(record_value)
}

pub fn list_sources() -> Vec<Value> {
    let store = source_store::read_store();
    store_array(&store, "sources")
        .iter()
        .filter(|item| item.is_object())
        .map(|item| BookSource::new(item.clone()).summary())
        .collect()
}

pub fn get_source(url_or_name: &str, name: &str) -> Result<BookSource, SourceError> {
    let wanted = url_or_name.trim().trim_end_matches('/');
    let wanted_name = name.trim();
    let store = source_store::read_store();
    let mut fallback: Option<BookSource> = None;
    for raw in store_array(&store, "sources") {
        if !raw.is_object() {
            continue;
        }
        let source = BookSource::new(raw.clone());
        if source.url() == wanted {
            if wanted_name.is_empty() || source.name() == wanted_name {
                return Ok(source);
            }
            if fallback.is_none() {
                fallback = Some(source);
            }
        } else if wanted_name.is_empty() && source.name() == url_or_name {
            return Ok(source);
        }
    }
    fallback.ok_or_else(|| SourceError::new("书源不存在，请先导入书源列表"))
}

pub fn list_favorites() -> Vec<Value> {
    let store = source_store::read_store();
    store_array(&store, "favorites")
        .iter()
        .filter(|item| item.is_object())
        .cloned()
        .collect()
}

fn clip(value: Option<&Value>, limit: usize) -> String {
    let text = match value {
        Some(value) if py_truthy(value) => py_str(value),
        _ => String::new(),
    };
    text.trim().chars().take(limit).collect()
}

fn sha1_hex(text: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(40);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn python_json_escape(text: &str) -> String {
    let mut out = String::new();
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn python_json_dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => python_json_escape(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(python_json_dumps).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", python_json_escape(k), python_json_dumps(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

pub fn add_favorite(book: &Value) -> Result<Value, SourceError> {
    let map = book.as_object();
    let get = |key: &str| map.and_then(|m| m.get(key));
    let source_url = clip(get("source_url"), 500);
    let book_url = clip(get("book_url"), 1500);
    let name = clip(get("name"), 300);
    if source_url.is_empty() || book_url.is_empty() || name.is_empty() {
        return Err(SourceError::new("收藏信息不完整"));
    }
    validate_url(&source_url)?;
    validate_url(&book_url)?;

    let mut extra = match get("extra") {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        _ => Value::Object(Map::new()),
    };
    if extra.as_object().map(|m| !m.is_empty()).unwrap_or(false)
        && python_json_dumps(&extra).chars().count() > 64_000
    {
        extra = Value::Object(Map::new());
    }

    let mut record = Map::new();
    record.insert(
        "id".to_string(),
        Value::String(sha1_hex(&format!("{source_url}|{book_url}"))[..12].to_string()),
    );
    record.insert("source_url".to_string(), Value::String(source_url));
    record.insert(
        "source_name".to_string(),
        Value::String(clip(get("source_name"), 200)),
    );
    record.insert("name".to_string(), Value::String(name));
    record.insert(
        "author".to_string(),
        Value::String(clip(get("author"), 200)),
    );
    record.insert("book_url".to_string(), Value::String(book_url));
    record.insert(
        "cover_url".to_string(),
        Value::String(clip(get("cover_url"), 1500)),
    );
    record.insert(
        "intro".to_string(),
        Value::String(clip(get("intro"), 4000)),
    );
    record.insert("kind".to_string(), Value::String(clip(get("kind"), 200)));
    record.insert(
        "word_count".to_string(),
        Value::String(clip(get("word_count"), 100)),
    );
    record.insert(
        "last_chapter".to_string(),
        Value::String(clip(get("last_chapter"), 300)),
    );
    record.insert("extra".to_string(), extra);
    record.insert(
        "saved_at".to_string(),
        Value::String(source_now_iso()),
    );
    let record_value = Value::Object(record);
    let record_id = record_value
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();

    let _guard = store_lock();
    let mut store = source_store::read_store();
    let mut favorites: Vec<Value> = store_array(&store, "favorites")
        .iter()
        .filter(|entry| {
            !(entry.is_object()
                && entry.get("id").and_then(|value| value.as_str()) == Some(record_id.as_str()))
        })
        .cloned()
        .collect();
    favorites.insert(0, record_value.clone());
    set_store_array(&mut store, "favorites", favorites);
    source_store::write_store(&store, &["favorites"])
        .map_err(|err| SourceError::new(format!("写入书源存储失败：{err}")))?;
    Ok(record_value)
}

pub fn remove_favorite(favorite_id: &str) -> Result<(), SourceError> {
    let _guard = store_lock();
    let mut store = source_store::read_store();
    let before = store_array(&store, "favorites").len();
    let favorites: Vec<Value> = store_array(&store, "favorites")
        .iter()
        .filter(|entry| {
            !(entry.is_object()
                && entry.get("id").and_then(|value| value.as_str()) == Some(favorite_id))
        })
        .cloned()
        .collect();
    if favorites.len() == before {
        return Err(SourceError::new("收藏不存在"));
    }
    set_store_array(&mut store, "favorites", favorites);
    source_store::write_store(&store, &["favorites"])
        .map_err(|err| SourceError::new(format!("写入书源存储失败：{err}")))?;
    Ok(())
}

pub fn book_id_for_title(title: &str) -> String {
    let illegal = Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap();
    let spaces = Regex::new(r"\s+").unwrap();
    let replaced = illegal.replace_all(title, "_");
    let trimmed = replaced.trim().trim_matches('.');
    let squashed = spaces.replace_all(trimmed, " ");
    let squashed = squashed.trim();
    let stem = if squashed.is_empty() {
        "未命名"
    } else {
        squashed
    };
    let limited: String = stem.chars().take(120).collect();
    let limited = limited.trim_end_matches([' ', '.']);
    format!("{limited}_data")
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

fn split_options(raw: &str) -> (String, Map<String, Value>) {
    let raw = raw.trim();
    let re = Regex::new(r",\s*(\{.*\})\s*$").unwrap();
    let Some(caps) = re.captures(raw) else {
        return (raw.to_string(), Map::new());
    };
    let whole = caps.get(0).expect("capture 0");
    let Some(group) = caps.get(1) else {
        return (raw.to_string(), Map::new());
    };
    let options = match literal(Some(&Value::String(group.as_str().to_string()))) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    (raw[..whole.start()].trim().to_string(), options)
}

const QUOTE_SAFE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

fn fill_template(text: &str, key: &str, page: i64) -> String {
    let encoded = percent_encoding::utf8_percent_encode(key, QUOTE_SAFE).to_string();
    text.replace("{{key}}", &encoded)
        .replace("{{page}}", &page.to_string())
}

fn urljoin(base: &str, relative: &str) -> String {
    match Url::parse(base) {
        Ok(base_url) => match base_url.join(relative) {
            Ok(joined) => joined.to_string(),
            Err(_) => relative.to_string(),
        },
        Err(_) => {
            if relative.starts_with("http://") || relative.starts_with("https://") {
                relative.to_string()
            } else if relative.starts_with("//") {
                format!("http:{relative}")
            } else {
                relative.to_string()
            }
        }
    }
}

pub fn build_search_url(source: &BookSource, key: &str, page: i64) -> (String, Map<String, Value>) {
    let raw = source.raw_str_or("searchUrl", "");
    let (path, mut options) = split_options(&raw);
    let path = fill_template(&path, key, page);
    if let Some(body) = options.get("body").cloned() {
        if !body.is_null() {
            let filled = fill_template(&py_str(&body), key, page);
            options.insert("body".to_string(), Value::String(filled));
        }
    }
    let url = urljoin(&format!("{}/", source.url()), &path);
    (url, options)
}

pub fn normalize_link(raw: &Value, base_url: &str) -> String {
    let text = match raw {
        Value::String(s) => s.clone(),
        value if py_truthy(value) => py_str(value),
        _ => String::new(),
    };
    normalize_link_text(&text, base_url)
}

pub fn normalize_link_text(raw: &str, base_url: &str) -> String {
    let mut text = raw.trim().to_string();
    if text.is_empty() {
        return String::new();
    }
    let junk = Regex::new(r",\s*\{.*\}\s*$").unwrap();
    text = junk.replace(&text, "").trim().to_string();
    if text.starts_with("http://") || text.starts_with("https://") {
        return text;
    }
    if text.starts_with("//") {
        return format!("http:{text}");
    }
    if !text.starts_with('/') || text.contains('(') || text.contains('\'') || text.contains('"') {
        let quoted = Regex::new(r#"['"]([^'"]+)['"]"#).unwrap();
        if let Some(caps) = quoted.captures(&text) {
            if let Some(m) = caps.get(1) {
                text = m.as_str().to_string();
            }
        }
    }
    if text.starts_with("javascript:") {
        return String::new();
    }
    if text.starts_with("http://") || text.starts_with("https://") {
        return text;
    }
    if text.starts_with("//") {
        return format!("http:{text}");
    }
    if text.starts_with('/') {
        return urljoin(base_url, &text);
    }
    let simple = Regex::new(r"^[\w./?=&%:#~+\-]+$").unwrap();
    if simple.is_match(&text) {
        return urljoin(base_url, &text);
    }
    String::new()
}

pub fn field(
    rule: Option<&Value>,
    nodes: &[RVal],
    ctx: &Value,
    sep: &str,
    first: bool,
) -> String {
    let Some(rule) = rule else {
        return String::new();
    };
    let Value::String(text) = rule else {
        return String::new();
    };
    if text.trim().is_empty() {
        return String::new();
    }
    let (values, _) = apply_rule(rule, nodes, ctx);
    if first {
        for value in &values {
            let text = value_text(value).trim().to_string();
            if !text.is_empty() {
                return text;
            }
        }
        return String::new();
    }
    values_text(&values, sep).trim().to_string()
}

pub fn squash(text: &str) -> String {
    let re = Regex::new(r"\s+").unwrap();
    re.replace_all(text, " ").trim().to_string()
}

pub fn root_of(resp: &Response) -> RVal {
    if resp.is_json {
        RVal::Json(resp.data.clone().unwrap_or(Value::Null))
    } else {
        parse_dom(&resp.text)
    }
}

fn rule_value<'a>(rules: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    rules
        .and_then(|value| value.as_object())
        .and_then(|map| map.get(key))
}

pub fn search(source: &BookSource, key: &str, page: i64) -> Result<Vec<RemoteBook>, SourceError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(SourceError::new("搜索关键词不能为空"));
    }
    let (supported, reason) = source.support_status();
    if !supported {
        return Err(SourceError::new(if reason.is_empty() {
            "该源不支持"
        } else {
            reason.as_str()
        }));
    }

    let (url, options) = build_search_url(source, key, page);
    let options_value = Value::Object(options);
    let fetcher = Fetcher::new(Some(headers_of(&source.raw)));
    let resp = fetcher.fetch(&url, Some(&options_value), MAX_PAGE_BYTES)?;
    let root = root_of(&resp);
    let ctx = json!({ "key": key, "page": page });
    let nodes = vec![root.clone()];

    let rules = source.rule_search();
    let book_list_rule = rule_value(rules, "bookList");
    let (mut book_nodes, _) = match book_list_rule {
        Some(rule) => apply_rule(rule, &nodes, &ctx),
        None => (Vec::new(), false),
    };
    if book_nodes.is_empty() {
        if let RVal::Json(Value::Array(items)) = &root {
            book_nodes = items.iter().cloned().map(RVal::Json).collect();
        }
    }
    if book_nodes.is_empty() {
        return Ok(Vec::new());
    }

    let mut results: Vec<RemoteBook> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for node in book_nodes {
        let mut ctx_node = ctx.clone();
        if let RVal::Json(Value::Object(map)) = &node {
            if let Some(ctx_map) = ctx_node.as_object_mut() {
                ctx_map.insert("book".to_string(), Value::Object(map.clone()));
            }
        }
        let node_list = vec![node.clone()];
        let name = squash(&field(
            rule_value(rules, "name"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        ));
        let raw_url = field(
            rule_value(rules, "bookUrl"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        );
        let book_url = normalize_link_text(&raw_url, &resp.url);
        if name.is_empty() || book_url.is_empty() || seen.contains(&book_url) {
            continue;
        }
        seen.insert(book_url.clone());
        let cover_raw = field(
            rule_value(rules, "coverUrl"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        );
        let author = squash(&field(
            rule_value(rules, "author"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        ));
        let intro = field(
            rule_value(rules, "intro"),
            &node_list,
            &ctx_node,
            "\n",
            false,
        )
        .trim()
        .to_string();
        let kind = squash(&field(
            rule_value(rules, "kind"),
            &node_list,
            &ctx_node,
            ", ",
            false,
        ));
        let word_count = squash(&field(
            rule_value(rules, "wordCount"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        ));
        let last_chapter = squash(&field(
            rule_value(rules, "lastChapter"),
            &node_list,
            &ctx_node,
            "\n",
            true,
        ));
        let extra = match &node {
            RVal::Json(Value::Object(map)) => Value::Object(map.clone()),
            _ => Value::Object(Map::new()),
        };
        results.push(RemoteBook {
            source_url: source.url(),
            source_name: source.name(),
            name,
            author,
            book_url: book_url.clone(),
            cover_url: normalize_link_text(&cover_raw, &resp.url),
            intro,
            kind,
            word_count,
            last_chapter,
            extra,
        });
    }
    Ok(results)
}

pub fn search_all(
    key: &str,
    page: i64,
    source_url: &str,
    source_name: &str,
) -> Result<Value, SourceError> {
    let sources: Vec<BookSource> = if !source_url.is_empty() {
        vec![get_source(source_url, source_name)?]
    } else {
        let store = source_store::read_store();
        store_array(&store, "sources")
            .iter()
            .filter(|raw| raw.is_object())
            .filter_map(|raw| {
                let source = BookSource::new(raw.clone());
                if source.enabled() && source.support_status().0 {
                    Some(source)
                } else {
                    None
                }
            })
            .collect()
    };

    let results: Arc<Mutex<Vec<Option<Result<Vec<RemoteBook>, String>>>>> =
        Arc::new(Mutex::new(
            (0..sources.len()).map(|_| None).collect::<Vec<_>>(),
        ));
    if !sources.is_empty() {
        let workers = sources.len().min(6);
        let next_index = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sources_ref = &sources;
        let results_ref = &results;
        let next_ref = &next_index;
        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(move || loop {
                    let index = next_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if index >= sources_ref.len() {
                        break;
                    }
                    let outcome = search(&sources_ref[index], key, page)
                        .map_err(|err| err.0);
                    if let Ok(mut guard) = results_ref.lock() {
                        guard[index] = Some(outcome);
                    }
                });
            }
        });
    }

    let mut books: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let outcomes = results.lock().map(|guard| guard.clone()).unwrap_or_default();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let Some(outcome) = outcome else { continue };
        let source = &sources[index];
        match outcome {
            Err(error) => {
                let mut item = Map::new();
                item.insert("source".to_string(), Value::String(source.name()));
                item.insert("error".to_string(), Value::String(error));
                errors.push(Value::Object(item));
            }
            Ok(found) => {
                for book in found {
                    let dedupe = (book.source_url.clone(), book.book_url.clone());
                    if !seen.insert(dedupe) {
                        continue;
                    }
                    books.push(book.to_value());
                }
            }
        }
    }
    Ok(json!({ "books": books, "errors": errors }))
}

/// 供下载模块复用的字段辅助。
pub fn remote_rule_field(
    rules: Option<&Value>,
    key: &str,
    nodes: &[RVal],
    ctx: &Value,
    sep: &str,
    first: bool,
) -> String {
    field(rule_value(rules, key), nodes, ctx, sep, first)
}
