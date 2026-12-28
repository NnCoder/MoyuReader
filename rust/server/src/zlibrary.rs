//! Z-Library 独立资源支持：搜索、设置（域名 + 浏览器 Cookie）、下载 EPUB/TXT 并导入书库。
//!
//! 与 Legado 远程书源完全分开：独立设置文件 `reader3_zlibrary.json`、独立页面 `/zlibrary`、
//! 独立 API `/api/zlibrary/*`，不会写入 `reader3_sources/`。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::blocking::{Client, ClientBuilder};
use reqwest::header::{
    HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, LOCATION,
    REFERER, USER_AGENT,
};
use reqwest::redirect::Policy;
use scraper::{ElementRef, Html, Selector};
use serde_json::{json, Value};
use url::Url;

use crate::book::{self, BookSummary};
use crate::book_source::{decode_bytes, validate_url, SourceError};
use crate::epub_import;
use crate::store;
use crate::txt_import;

pub const DEFAULT_BASE_URL: &str = "https://zh.z-library.im";
const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";
const MAX_PAGE_BYTES: usize = 12 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: usize = 200 * 1024 * 1024;
const MAX_COOKIE_CHARS: usize = 32 * 1024;
const MAX_USER_AGENT_CHARS: usize = 512;

const QUERY_SAFE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Clone, Debug, Default)]
pub struct ZlibraryConfig {
    pub base_url: String,
    pub cookie: String,
    pub user_agent: String,
}

#[derive(Debug, Clone)]
pub struct ZlibraryImport {
    pub chapters: usize,
}

// ---------------------------------------------------------------------------
// 设置文件（独立于 reader3_sources/）
// ---------------------------------------------------------------------------

fn config_path(root: &Path) -> PathBuf {
    match std::env::var("READER3_ZLIBRARY_FILE") {
        Ok(value) if !value.trim().is_empty() => {
            let path = PathBuf::from(value.trim());
            if path.is_absolute() {
                path
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(path)
            }
        }
        _ => root.join("reader3_zlibrary.json"),
    }
}

fn read_saved(root: &Path) -> Option<ZlibraryConfig> {
    let text = fs::read_to_string(config_path(root)).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    if !data.is_object() {
        return None;
    }
    Some(ZlibraryConfig {
        base_url: data
            .get("base_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        cookie: data
            .get("cookie")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        user_agent: data
            .get("user_agent")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
    })
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) {}

fn write_config(root: &Path, config: &ZlibraryConfig) -> Result<(), SourceError> {
    let path = config_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| SourceError::new(format!("创建设置目录失败：{err}")))?;
    }
    let mut text = serde_json::to_string_pretty(&json!({
        "base_url": config.base_url,
        "cookie": config.cookie,
        "user_agent": config.user_agent,
    }))
    .map_err(|err| SourceError::new(format!("序列化设置失败：{err}")))?;
    text.push('\n');
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reader3_zlibrary.json");
    let tmp = path.with_file_name(format!(".{file_name}.{suffix:x}.tmp"));
    let result = (|| -> Result<(), std::io::Error> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        drop(file);
        set_file_mode(&tmp, 0o600);
        fs::rename(&tmp, &path)
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&tmp);
        return Err(SourceError::new(format!("写入选址设置失败：{err}")));
    }
    Ok(())
}

fn normalize_base_url(raw: &str) -> Result<String, SourceError> {
    let trimmed = raw.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        return Err(SourceError::new("请填写 Z-Library 地址"));
    }
    let parsed = Url::parse(&trimmed).map_err(|_| SourceError::new("Z-Library 地址格式无效"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(SourceError::new("只支持 http/https 地址"));
    }
    validate_url(&trimmed).map_err(|err| SourceError::new(format!("Z-Library 地址不可用：{}", err.0)))?;
    Ok(trimmed)
}

fn normalize_cookie(raw: &str) -> String {
    let mut items = Vec::new();
    for raw_line in raw.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.to_ascii_lowercase().starts_with("cookie:") {
            line = line[7..].trim();
        }
        for part in line.split(';') {
            let part = part.trim();
            if !part.is_empty() {
                items.push(part.to_string());
            }
        }
    }
    items.join("; ")
}

fn validate_cookie(cookie: &str) -> Result<(), SourceError> {
    if cookie.chars().count() > MAX_COOKIE_CHARS {
        return Err(SourceError::new("Cookie 过长"));
    }
    HeaderValue::from_str(cookie)
        .map(|_| ())
        .map_err(|_| SourceError::new("Cookie 内容包含非法字符"))
}

fn normalize_user_agent(raw: &str) -> String {
    raw.trim().replace(['\r', '\n'], " ")
}

fn validate_user_agent(user_agent: &str) -> Result<(), SourceError> {
    if user_agent.chars().count() > MAX_USER_AGENT_CHARS {
        return Err(SourceError::new("User-Agent 过长"));
    }
    if !user_agent.is_empty() {
        HeaderValue::from_str(user_agent)
            .map_err(|_| SourceError::new("User-Agent 内容包含非法字符"))?;
    }
    Ok(())
}

fn effective_user_agent(cfg: &ZlibraryConfig) -> &str {
    if cfg.user_agent.trim().is_empty() {
        DEFAULT_UA
    } else {
        cfg.user_agent.as_str()
    }
}

pub fn load_config(root: &Path) -> ZlibraryConfig {
    let saved = read_saved(root);
    let env_base = std::env::var("READER3_ZLIBRARY_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty());
    let env_cookie = std::env::var("READER3_ZLIBRARY_COOKIE").unwrap_or_default();
    let env_user_agent = std::env::var("READER3_ZLIBRARY_UA")
        .ok()
        .map(|value| normalize_user_agent(&value))
        .unwrap_or_default();

    let base_url = match saved.as_ref().map(|cfg| cfg.base_url.as_str()) {
        Some(value) if !value.is_empty() => value.trim_end_matches('/').to_string(),
        _ => env_base.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
    };
    let cookie = match saved.as_ref() {
        Some(cfg) => cfg.cookie.clone(),
        None => env_cookie,
    };
    let user_agent = match saved.as_ref() {
        Some(cfg) => cfg.user_agent.clone(),
        None => env_user_agent,
    };
    ZlibraryConfig { base_url, cookie, user_agent }
}

fn cookie_count(cookie: &str) -> usize {
    cookie
        .split(';')
        .filter(|part| part.trim().contains('='))
        .count()
}

pub fn settings_status(root: &Path) -> Value {
    let saved = read_saved(root);
    let cfg = load_config(root);
    let source = if saved.is_some() {
        "file"
    } else if !cfg.cookie.is_empty() {
        "env"
    } else {
        "none"
    };
    json!({
        "base_url": cfg.base_url,
        "default_base_url": DEFAULT_BASE_URL,
        "has_cookie": !cfg.cookie.is_empty(),
        "cookie_count": cookie_count(&cfg.cookie),
        "cookie_source": source,
        "user_agent": cfg.user_agent,
        "default_user_agent": DEFAULT_UA,
    })
}

pub fn update_settings(root: &Path, payload: &Value) -> Result<Value, SourceError> {
    let current = load_config(root);
    let mut base_url = current.base_url;
    let mut user_agent = current.user_agent;
    if let Some(value) = payload.get("base_url").and_then(Value::as_str) {
        if !value.trim().is_empty() {
            base_url = normalize_base_url(value)?;
        }
    }
    if let Some(value) = payload.get("user_agent").and_then(Value::as_str) {
        user_agent = normalize_user_agent(value);
    }
    let clear_cookie = payload
        .get("clear_cookie")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut cookie = current.cookie;
    if clear_cookie {
        cookie.clear();
    }
    if let Some(value) = payload.get("cookie").and_then(Value::as_str) {
        let normalized = normalize_cookie(value);
        if !normalized.is_empty() {
            cookie = normalized;
        }
    }
    validate_cookie(&cookie)?;
    validate_user_agent(&user_agent)?;
    let next = ZlibraryConfig {
        base_url,
        cookie,
        user_agent,
    };
    write_config(root, &next)?;
    Ok(settings_status(root))
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

struct RawResponse {
    status: u16,
    url: String,
    content_type: String,
    disposition: String,
    body: Vec<u8>,
}

struct PageText {
    text: String,
    url: String,
}

fn map_reqwest_error(err: &reqwest::Error) -> SourceError {
    if err.is_timeout() {
        return SourceError::new("请求超时");
    }
    if let Some(status) = err.status() {
        return SourceError::new(format!("HTTP {}", status.as_u16()));
    }
    let reason = std::error::Error::source(err)
        .map(|source| source.to_string())
        .unwrap_or_else(|| err.to_string());
    SourceError::new(format!("网络错误：{reason}"))
}

fn build_client(timeout_secs: u64) -> Result<Client, SourceError> {
    ClientBuilder::new()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| SourceError::new(format!("初始化 HTTP 客户端失败：{err}")))
}

fn resolve_url(base: &str, raw: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    match Url::parse(base).and_then(|base| base.join(raw)) {
        Ok(url) => url.to_string(),
        Err(_) => raw.to_string(),
    }
}

struct BrowserHints {
    sec_ch_ua: Option<String>,
    mobile: &'static str,
    platform: &'static str,
}

fn version_after<'a>(ua: &'a str, token: &str) -> Option<&'a str> {
    let start = ua.find(token)? + token.len();
    let rest = &ua[start..];
    let end = rest
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

fn browser_hints(ua: &str) -> BrowserHints {
    let mobile = if ua.contains("Mobile") { "?1" } else { "?0" };
    let platform = if ua.contains("Windows") {
        "Windows"
    } else if ua.contains("Android") {
        "Android"
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        "iOS"
    } else if ua.contains("Mac OS X") {
        "macOS"
    } else if ua.contains("CrOS") {
        "Chrome OS"
    } else if ua.contains("Linux") {
        "Linux"
    } else {
        ""
    };
    let edge = version_after(ua, "Edg/");
    let chrome = version_after(ua, "Chrome/");
    let (brand, brand_version, chromium_version) = match (edge, chrome) {
        (Some(edge_version), Some(chrome_version)) => {
            ("Microsoft Edge", edge_version, chrome_version)
        }
        (Some(edge_version), None) => ("Microsoft Edge", edge_version, edge_version),
        (None, Some(chrome_version)) => ("Google Chrome", chrome_version, chrome_version),
        (None, None) => {
            return BrowserHints {
                sec_ch_ua: None,
                mobile,
                platform,
            }
        }
    };
    BrowserHints {
        sec_ch_ua: Some(format!(
            "\"Not?A_Brand\";v=\"24\", \"Chromium\";v=\"{chromium_version}\", \"{brand}\";v=\"{brand_version}\""
        )),
        mobile,
        platform,
    }
}

fn fetch_site_for(referer: Option<&str>, current: &str) -> &'static str {
    let Some(referer) = referer else {
        return "none";
    };
    match (Url::parse(referer), Url::parse(current)) {
        (Ok(from), Ok(to))
            if from.scheme() == to.scheme() && from.host_str() == to.host_str() =>
        {
            "same-origin"
        }
        (Ok(_), Ok(_)) => "cross-site",
        _ => "same-origin",
    }
}

fn cookie_host_matches(base_host: &str, host: &str) -> bool {
    let base = base_host.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    if base.is_empty() || host.is_empty() {
        return false;
    }
    if host == base {
        return true;
    }
    if base.parse::<std::net::IpAddr>().is_ok() || host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    let labels = |value: &str| -> Vec<String> {
        value
            .split('.')
            .filter(|label| !label.is_empty())
            .map(str::to_string)
            .collect()
    };
    let base_labels = labels(&base);
    let host_labels = labels(&host);
    if base_labels.len() < 2 || host_labels.len() < 2 {
        return false;
    }
    let base_root = &base_labels[base_labels.len() - 2..];
    let host_root = &host_labels[host_labels.len() - 2..];
    base_root == host_root
}

fn apply_set_cookie(jar: &mut String, set_cookie: &str) -> bool {
    let mut parts = set_cookie.split(';');
    let Some(pair) = parts.next() else {
        return false;
    };
    let Some((name, value)) = pair.split_once('=') else {
        return false;
    };
    let name = name.trim();
    let value = value.trim();
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let mut remove = false;
    for attribute in parts {
        let attribute = attribute.trim();
        let lower = attribute.to_ascii_lowercase();
        if let Some(raw) = lower.strip_prefix("max-age=") {
            if raw.trim().parse::<i64>().map(|seconds| seconds <= 0).unwrap_or(false) {
                remove = true;
            }
        }
    }
    let mut items: Vec<(String, String)> = jar
        .split(';')
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            let (item_name, item_value) = part.split_once('=')?;
            Some((item_name.trim().to_string(), item_value.trim().to_string()))
        })
        .collect();
    if remove {
        let before = items.len();
        items.retain(|(item_name, _)| item_name != name);
        if items.len() == before {
            return false;
        }
    } else if let Some(item) = items.iter_mut().find(|(item_name, _)| item_name == name) {
        item.1 = value.to_string();
    } else {
        items.push((name.to_string(), value.to_string()));
    }
    let candidate = items
        .into_iter()
        .map(|(item_name, item_value)| format!("{item_name}={item_value}"))
        .collect::<Vec<_>>()
        .join("; ");
    if HeaderValue::from_str(&candidate).is_err() || candidate == *jar {
        return false;
    }
    *jar = candidate;
    true
}

fn request(
    cfg: &ZlibraryConfig,
    url: &str,
    accept: &str,
    referer: Option<&str>,
    max_bytes: usize,
    timeout_secs: u64,
) -> Result<RawResponse, SourceError> {
    validate_url(url)?;
    let client = build_client(timeout_secs)?;
    let ua_text = effective_user_agent(cfg);
    let ua_header = HeaderValue::from_str(ua_text)
        .map_err(|_| SourceError::new("User-Agent 内容包含非法字符"))?;
    let hints = browser_hints(ua_text);
    let sec_ch_ua = hints
        .sec_ch_ua
        .as_deref()
        .and_then(|value| HeaderValue::from_str(value).ok());
    let sec_ch_platform = if hints.platform.is_empty() {
        None
    } else {
        HeaderValue::from_str(&format!("\"{}\"", hints.platform)).ok()
    };
    let base_host = Url::parse(&cfg.base_url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_default();
    let mut cookie_jar = cfg.cookie.clone();
    let mut current = url.to_string();
    for _ in 0..10 {
        validate_url(&current)?;
        let current_host = Url::parse(&current)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .unwrap_or_default();
        let allow_cookies = cookie_host_matches(&base_host, &current_host);
        let mut req = client
            .get(&current)
            .header(USER_AGENT, ua_header.clone())
            .header(ACCEPT, accept)
            .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.6")
            .header("sec-fetch-dest", "document")
            .header("sec-fetch-mode", "navigate")
            .header("sec-fetch-user", "?1")
            .header("sec-fetch-site", fetch_site_for(referer, &current))
            .header("upgrade-insecure-requests", "1");
        if let Some(value) = &sec_ch_ua {
            req = req
                .header("sec-ch-ua", value.clone())
                .header("sec-ch-ua-mobile", hints.mobile);
            if let Some(platform) = &sec_ch_platform {
                req = req.header("sec-ch-ua-platform", platform.clone());
            }
        }
        if allow_cookies && !cookie_jar.is_empty() {
            let cookie = HeaderValue::from_str(&cookie_jar)
                .map_err(|_| SourceError::new("Cookie 内容包含非法字符"))?;
            req = req.header(COOKIE, cookie);
        }
        if let Some(referer) = referer {
            if let Ok(value) = HeaderValue::from_str(referer) {
                req = req.header(REFERER, value);
            }
        }
        let mut response = req.send().map_err(|err| map_reqwest_error(&err))?;
        if allow_cookies {
            let updates: Vec<String> = response
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .map(str::to_string)
                .collect();
            for update in updates {
                apply_set_cookie(&mut cookie_jar, &update);
            }
        }
        let status = response.status();
        if status.is_redirection()
            && status.as_u16() != 304
            && response.headers().get(LOCATION).is_some()
        {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            if location.trim().is_empty() {
                return Err(SourceError::new("远程站点返回了无效的重定向"));
            }
            current = resolve_url(&current, &location);
            continue;
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let disposition = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut body = Vec::new();
        {
            let mut limited = response.by_ref().take(max_bytes as u64 + 1);
            limited
                .read_to_end(&mut body)
                .map_err(|err| SourceError::new(format!("读取响应失败：{err}")))?;
        }
        if body.len() > max_bytes {
            return Err(SourceError::new("远程内容过大"));
        }
        return Ok(RawResponse {
            status: status.as_u16(),
            url: current,
            content_type,
            disposition,
            body,
        });
    }
    Err(SourceError::new("重定向次数过多"))
}

fn challenge_error(status: u16, body_text: &str) -> Option<String> {
    let lower = body_text.to_ascii_lowercase();
    if status == 517
        || lower.contains("diamwall")
        || lower.contains("/.well-known/diamwall")
    {
        return Some(
            "被 Z-Library 的安全验证（DiamWall）拦截：请在浏览器打开站点完成验证，然后从开发者工具复制完整 Cookie（需包含 dwid、__diamwall、remix_userid、remix_userkey），并把同一浏览器的 User-Agent 填入 Z-Library 设置。"
                .to_string(),
        );
    }
    if lower.contains("just a moment...")
        || lower.contains("cf-chl")
        || lower.contains("challenge-platform")
        || lower.contains("attention required! | cloudflare")
    {
        return Some(
            "被 Cloudflare 验证拦截：请先在浏览器完成验证，并复制包含 cf_clearance 的完整 Cookie。"
                .to_string(),
        );
    }
    if status == 403 {
        return Some(
            "访问被拒绝（HTTP 403）：可能需要登录或通过站点验证，请检查 Cookie 设置。".to_string(),
        );
    }
    if status == 429 {
        return Some("请求过于频繁（HTTP 429），请稍后再试。".to_string());
    }
    None
}

fn fetch_page(
    cfg: &ZlibraryConfig,
    url: &str,
    referer: Option<&str>,
) -> Result<PageText, SourceError> {
    let response = request(
        cfg,
        url,
        "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8",
        referer,
        MAX_PAGE_BYTES,
        25,
    )?;
    let text = decode_bytes(&response.body, None, &response.content_type);
    if let Some(message) = challenge_error(response.status, &text) {
        return Err(SourceError::new(message));
    }
    if response.status >= 400 {
        let title = page_title(&text);
        let detail = if title.is_empty() {
            format!("请求失败：HTTP {}", response.status)
        } else {
            format!("请求失败：HTTP {}（{}）", response.status, title)
        };
        return Err(SourceError::new(detail));
    }
    Ok(PageText {
        text,
        url: response.url,
    })
}

fn is_login_page(url: &str, html: &str) -> bool {
    let path = Url::parse(url)
        .map(|parsed| parsed.path().to_ascii_lowercase())
        .unwrap_or_default();
    if path.contains("/login") || path.contains("/signin") {
        return true;
    }
    let lower = html.to_ascii_lowercase();
    lower.contains("name=\"password\"")
        || lower.contains("name='password'")
        || lower.contains("type=\"password\"")
        || lower.contains("type='password'")
}

// ---------------------------------------------------------------------------
// 解析：搜索页 / 详情页
// ---------------------------------------------------------------------------

fn css(selector: &str) -> Selector {
    Selector::parse(selector).expect("invalid static selector")
}

fn clean_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn element_text(element: &ElementRef) -> String {
    clean_text(&element.text().collect::<Vec<_>>().join(" "))
}

fn first_text_in(scope: &ElementRef, selectors: &[&str]) -> String {
    for raw in selectors {
        if let Ok(selector) = Selector::parse(raw) {
            if let Some(el) = scope.select(&selector).next() {
                let text = element_text(&el);
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    String::new()
}

fn cover_in(scope: &ElementRef, base: &str) -> String {
    for img in scope.select(&css("img")) {
        for attr in ["data-src", "data-lazy-src", "data-original", "src"] {
            if let Some(raw) = img.value().attr(attr) {
                let raw = raw.trim();
                if raw.is_empty() || raw.starts_with("data:") {
                    continue;
                }
                let url = resolve_url(base, raw);
                if url.starts_with("http://") || url.starts_with("https://") {
                    return url;
                }
            }
        }
    }
    String::new()
}

fn extract_format(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[^a-z0-9])(epub|pdf|txt|mobi|azw3?|fb2|djvu|docx?|rtf)(?:[^a-z0-9]|$)",
        )
        .expect("format regex")
    });
    re.captures(text)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_ascii_uppercase())
}

fn extract_size(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)\b\d+(?:\.\d+)?\s*(?:KB|MB|GB)\b").expect("size regex")
    });
    re.find(text)
        .map(|m| clean_text(m.as_str()))
        .unwrap_or_default()
}

fn extract_year(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\b(1[5-9]\d{2}|20\d{2})\b").expect("year regex")
    });
    re.find(text)
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

fn extract_book_id(book_url: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"/book/([^/?#]+)").expect("book id regex"));
    re.captures(book_url)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

#[derive(Default, Clone)]
struct SearchBook {
    id: String,
    title: String,
    author: String,
    cover_url: String,
    book_url: String,
    year: String,
    language: String,
    format: String,
    file_info: String,
}

impl SearchBook {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "title": self.title,
            "author": self.author,
            "cover_url": self.cover_url,
            "book_url": self.book_url,
            "year": self.year,
            "language": self.language,
            "format": self.format,
            "file_info": self.file_info,
        })
    }

    fn merge(&mut self, other: &SearchBook) {
        if self.title.is_empty() {
            self.title = other.title.clone();
        }
        if self.author.is_empty() {
            self.author = other.author.clone();
        }
        if self.cover_url.is_empty() {
            self.cover_url = other.cover_url.clone();
        }
        if self.year.is_empty() {
            self.year = other.year.clone();
        }
        if self.language.is_empty() {
            self.language = other.language.clone();
        }
        if self.format.is_empty() {
            self.format = other.format.clone();
        }
        if self.file_info.is_empty() {
            self.file_info = other.file_info.clone();
        }
    }
}

fn fill_meta(book: &mut SearchBook, info: &str, fallback_text: &str) {
    let format = extract_format(info).or_else(|| extract_format(fallback_text));
    let size = extract_size(info);
    let size = if size.is_empty() {
        extract_size(fallback_text)
    } else {
        size
    };
    if book.format.is_empty() {
        book.format = format.unwrap_or_default();
    }
    if !book.format.is_empty() || !size.is_empty() {
        book.file_info = match (book.format.is_empty(), size.is_empty()) {
            (false, false) => format!("{} · {}", book.format, size),
            (false, true) => book.format.clone(),
            (true, false) => size,
            (true, true) => String::new(),
        };
    }
}

fn parse_search_item(item: ElementRef, base: &str) -> Option<SearchBook> {
    let links: Vec<ElementRef> = item
        .select(&css("a[href*=\"/book/\"]"))
        .filter(|anchor| {
            anchor
                .value()
                .attr("href")
                .map(|href| href.contains("/book/"))
                .unwrap_or(false)
        })
        .collect();
    let link = links
        .iter()
        .find(|anchor| !element_text(anchor).is_empty())
        .or_else(|| {
            links.iter().find(|anchor| {
                anchor
                    .value()
                    .attr("title")
                    .map(|title| !title.trim().is_empty())
                    .unwrap_or(false)
            })
        })
        .or_else(|| links.first())?;
    let link = *link;
    let href = link.value().attr("href")?.trim();
    let book_url = resolve_url(base, href);
    if !book_url.starts_with("http://") && !book_url.starts_with("https://") {
        return None;
    }

    let mut title = element_text(&link);
    if title.is_empty() {
        title = link.value().attr("title").unwrap_or("").trim().to_string();
    }
    if title.is_empty() {
        title = first_text_in(
            &item,
            &[".book-title", "h2", "h3", "[itemprop=\"name\"]", ".title"],
        );
    }

    let author = first_text_in(
        &item,
        &[
            ".authors",
            ".author",
            "[itemprop=\"author\"]",
            "a[href*=\"/author/\"]",
        ],
    );
    let cover_url = cover_in(&item, base);
    let year = first_text_in(&item, &[".property_year .property_value", ".year"]);
    let language = first_text_in(
        &item,
        &[".property_language .property_value", ".language"],
    );
    let info = first_text_in(
        &item,
        &[
            ".property__file .property_value",
            ".property_file .property_value",
            ".property_format .property_value",
            ".file-info",
        ],
    );
    let fallback_text = element_text(&item);
    let mut book = SearchBook {
        id: extract_book_id(&book_url),
        title: clean_text(&title),
        author: clean_text(&author),
        cover_url,
        book_url,
        year: if year.is_empty() {
            extract_year(&fallback_text)
        } else {
            clean_text(&year)
        },
        language: clean_text(&language),
        format: String::new(),
        file_info: clean_text(&info),
    };
    fill_meta(&mut book, &info, &fallback_text);
    if book.title.is_empty() {
        return None;
    }
    Some(book)
}

fn fallback_container<'a>(anchor: ElementRef<'a>) -> ElementRef<'a> {
    let mut current = anchor;
    for _ in 0..5 {
        let Some(parent_node) = current.parent() else {
            break;
        };
        let Some(parent) = ElementRef::wrap(parent_node) else {
            break;
        };
        let tag = parent.value().name();
        let class = parent
            .value()
            .attr("class")
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(tag, "li" | "article" | "section")
            || class.contains("item")
            || class.contains("book")
            || class.contains("card")
        {
            return parent;
        }
        current = parent;
    }
    anchor
}

fn parse_fallback_anchor(anchor: ElementRef, base: &str) -> Option<SearchBook> {
    let href = anchor.value().attr("href")?.trim();
    let book_url = resolve_url(base, href);
    if !book_url.starts_with("http://") && !book_url.starts_with("https://") {
        return None;
    }
    let container = fallback_container(anchor);
    let mut title = element_text(&anchor);
    if title.is_empty() {
        title = anchor.value().attr("title").unwrap_or("").trim().to_string();
    }
    if title.is_empty() {
        title = first_text_in(
            &container,
            &[".book-title", "h2", "h3", "h4", "[itemprop=\"name\"]"],
        );
    }
    let author = first_text_in(
        &container,
        &[
            ".authors",
            ".author",
            "[itemprop=\"author\"]",
            "a[href*=\"/author/\"]",
        ],
    );
    let cover_url = cover_in(&container, base);
    let year = first_text_in(&container, &[".property_year .property_value", ".year"]);
    let language = first_text_in(
        &container,
        &[".property_language .property_value", ".language"],
    );
    let info = first_text_in(
        &container,
        &[
            ".property__file .property_value",
            ".property_file .property_value",
            ".property_format .property_value",
            ".file-info",
        ],
    );
    let container_text = element_text(&container);
    let mut book = SearchBook {
        id: extract_book_id(&book_url),
        title: clean_text(&title),
        author: clean_text(&author),
        cover_url,
        book_url,
        year: if year.is_empty() {
            extract_year(&container_text)
        } else {
            clean_text(&year)
        },
        language: clean_text(&language),
        format: String::new(),
        file_info: clean_text(&info),
    };
    fill_meta(&mut book, &info, &container_text);
    if book.title.is_empty() {
        return None;
    }
    Some(book)
}

struct SearchPage {
    books: Vec<SearchBook>,
    has_next: bool,
}

fn href_has_page(href: &str, page: i64) -> bool {
    let needle = format!("page={page}");
    let mut start = 0usize;
    while let Some(idx) = href[start..].find(&needle) {
        let abs = start + idx;
        let before_ok = abs == 0
            || matches!(href.as_bytes()[abs - 1], b'?' | b'&');
        let after = abs + needle.len();
        let after_ok = after >= href.len()
            || matches!(href.as_bytes()[after], b'&' | b'#' | b' ');
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len();
    }
    href.contains(&format!("/page/{page}"))
}

fn parse_search_html(html: &str, base: &str, page: i64) -> SearchPage {
    let doc = Html::parse_document(html);
    let mut order: Vec<String> = Vec::new();
    let mut map: HashMap<String, SearchBook> = HashMap::new();
    let mut push_book = |book: SearchBook| {
        if let Some(existing) = map.get_mut(&book.book_url) {
            existing.merge(&book);
        } else {
            order.push(book.book_url.clone());
            map.insert(book.book_url.clone(), book);
        }
    };

    let items: Vec<_> = doc.select(&css("div.resItemBox")).collect();
    if !items.is_empty() {
        for item in items {
            if let Some(book) = parse_search_item(item, base) {
                push_book(book);
            }
        }
    } else {
        for anchor in doc.select(&css("a[href*=\"/book/\"]")) {
            if let Some(book) = parse_fallback_anchor(anchor, base) {
                push_book(book);
            }
        }
    }

    let mut books = Vec::new();
    let mut seen = HashSet::new();
    for url in order {
        if seen.insert(url.clone()) {
            if let Some(book) = map.remove(&url) {
                books.push(book);
            }
        }
    }

    let next_page = page + 1;
    let has_next = doc.select(&css("a[href]")).any(|anchor| {
        anchor
            .value()
            .attr("href")
            .map(|href| href_has_page(href, next_page))
            .unwrap_or(false)
    }) || doc.select(&css("a[rel=\"next\"], link[rel=\"next\"]")).next().is_some();

    SearchPage { books, has_next }
}

fn page_title(html: &str) -> String {
    let doc = Html::parse_document(html);
    for selector in ["h1", "title"] {
        if let Ok(sel) = Selector::parse(selector) {
            if let Some(el) = doc.select(&sel).next() {
                let text = element_text(&el);
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    String::new()
}

#[derive(Clone, Debug)]
struct DownloadCandidate {
    url: String,
    ext: Option<String>,
    label: String,
}

fn parse_download_candidates(html: &str, detail_url: &str) -> Vec<DownloadCandidate> {
    let doc = Html::parse_document(html);
    let mut by_url: HashMap<String, DownloadCandidate> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for anchor in doc.select(&css("a[href]")) {
        let Some(raw_href) = anchor.value().attr("href") else {
            continue;
        };
        let raw_href = raw_href.trim();
        if raw_href.is_empty()
            || raw_href.starts_with('#')
            || raw_href.to_ascii_lowercase().starts_with("javascript:")
        {
            continue;
        }
        let lower_href = raw_href.to_ascii_lowercase();
        let class = anchor
            .value()
            .attr("class")
            .unwrap_or("")
            .to_ascii_lowercase();
        let looks_like_download = lower_href.contains("/dl/")
            || lower_href.contains("/download")
            || class.contains("dlbutton")
            || class.contains("download")
            || anchor.value().attr("download").is_some();
        if !looks_like_download {
            continue;
        }
        if lower_href.contains("/book/") && !lower_href.contains("/download") {
            continue;
        }
        let url = resolve_url(detail_url, raw_href);
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }

        let own_text = element_text(&anchor);
        let title_attr = anchor
            .value()
            .attr("title")
            .unwrap_or("")
            .trim()
            .to_string();
        let data_format = anchor
            .value()
            .attr("data-format")
            .unwrap_or("")
            .trim()
            .to_string();
        let mut combined = format!("{} {} {} {}", own_text, title_attr, data_format, class);
        combined.push(' ');
        combined.push_str(raw_href);
        let mut ext = extract_format(&combined);
        if ext.is_none() {
            if let Some(parent_node) = anchor.parent() {
                if let Some(parent) = ElementRef::wrap(parent_node) {
                    let parent_text = element_text(&parent);
                    if !parent_text.is_empty() && parent_text.chars().count() <= 160 {
                        combined.push(' ');
                        combined.push_str(&parent_text);
                        ext = extract_format(&combined);
                    }
                }
            }
        }
        let label = if !own_text.is_empty() {
            own_text
        } else if !title_attr.is_empty() {
            title_attr
        } else if let Some(value) = ext.as_ref() {
            value.clone()
        } else {
            "下载".to_string()
        };
        let candidate = DownloadCandidate {
            url: url.clone(),
            ext,
            label,
        };
        if let Some(existing) = by_url.get_mut(&url) {
            if existing.ext.is_none() && candidate.ext.is_some() {
                existing.ext = candidate.ext.clone();
            }
            if existing.label == "下载" && candidate.label != "下载" {
                existing.label = candidate.label.clone();
            }
        } else {
            order.push(url.clone());
            by_url.insert(url, candidate);
        }
    }

    let mut candidates: Vec<DownloadCandidate> = order
        .into_iter()
        .filter_map(|url| by_url.remove(&url))
        .collect();
    candidates.sort_by_key(|candidate| match candidate.ext.as_deref() {
        Some("EPUB") => 0,
        Some("TXT") => 1,
        None => 2,
        _ => 3,
    });
    candidates
}

fn looks_epub_zip(bytes: &[u8]) -> bool {
    bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") || bytes.starts_with(b"PK\x07\x08")
}

fn looks_pdf(bytes: &[u8]) -> bool {
    bytes.starts_with(b"%PDF-")
}

fn looks_other_binary(bytes: &[u8]) -> bool {
    const MAGICS: [&[u8]; 7] = [
        b"BOOKMOBI",
        b"\xD0\xCF\x11\xE0",
        b"MZ",
        b"Rar!",
        b"7z\xBC\xAF",
        b"\x1F\x8B",
        b"GIF8",
    ];
    if MAGICS.iter().any(|magic| bytes.starts_with(magic)) {
        return true;
    }
    if bytes.starts_with(b"\xFF\xD8\xFF") || bytes.starts_with(b"\x89PNG") {
        return true;
    }
    bytes.iter().take(4096).any(|&byte| byte == 0)
}

fn filename_from_disposition(disposition: &str) -> String {
    if disposition.trim().is_empty() {
        return String::new();
    }
    if let Ok(re) = Regex::new(r"(?i)filename\*\s*=\s*UTF-8''([^;]+)") {
        if let Some(caps) = re.captures(disposition) {
            if let Some(m) = caps.get(1) {
                let raw = m.as_str().trim().trim_matches('"');
                return percent_encoding::percent_decode_str(raw)
                    .decode_utf8_lossy()
                    .into_owned();
            }
        }
    }
    if let Ok(re) = Regex::new(r#"(?i)filename\s*=\s*"([^"]+)"|filename\s*=\s*([^;]+)"#) {
        if let Some(caps) = re.captures(disposition) {
            let value = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str().trim())
                .unwrap_or("");
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    String::new()
}

fn basename_any(name: &str) -> String {
    name.rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn extension_of(name: &str) -> String {
    let base = basename_any(name);
    match base.rfind('.') {
        Some(idx) if idx + 1 < base.len() => base[idx + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// 对外 API
// ---------------------------------------------------------------------------

pub fn test_connection(root: &Path) -> Result<Value, SourceError> {
    let cfg = load_config(root);
    let url = format!("{}/", cfg.base_url.trim_end_matches('/'));
    let page = fetch_page(&cfg, &url, None)?;
    let login = is_login_page(&page.url, &page.text);
    let title = page_title(&page.text);
    Ok(json!({
        "ok": true,
        "url": page.url,
        "title": title,
        "login": login,
        "message": if login {
            "连接成功，但站点要求登录；下载可能需要填写 Cookie"
        } else {
            "连接成功"
        },
    }))
}

fn search_page_html(
    cfg: &ZlibraryConfig,
    q: &str,
    page: i64,
) -> Result<PageText, SourceError> {
    let encoded = percent_encoding::utf8_percent_encode(q, QUERY_SAFE).to_string();
    let referer = format!("{}/", cfg.base_url.trim_end_matches('/'));
    let primary = format!(
        "{}/s/{}?page={}",
        cfg.base_url.trim_end_matches('/'),
        encoded,
        page
    );
    match fetch_page(cfg, &primary, Some(&referer)) {
        Ok(result) => Ok(result),
        Err(err) if err.0.contains("HTTP 404") => {
            let query = url::form_urlencoded::byte_serialize(q.as_bytes()).collect::<String>();
            let fallback = format!(
                "{}/s/?q={}&page={}",
                cfg.base_url.trim_end_matches('/'),
                query,
                page
            );
            fetch_page(cfg, &fallback, Some(&referer))
        }
        Err(err) => Err(err),
    }
}

pub fn search(root: &Path, query: &str, page: i64) -> Result<Value, SourceError> {
    let cfg = load_config(root);
    let page = page.clamp(1, 50);
    let page_text = search_page_html(&cfg, query, page)?;
    let parsed = parse_search_html(&page_text.text, &page_text.url, page);
    if parsed.books.is_empty() && is_login_page(&page_text.url, &page_text.text) {
        return Err(SourceError::new(
            "需要登录 Z-Library：请先在浏览器登录，再把浏览器 Cookie 填入 Z-Library 设置。",
        ));
    }
    Ok(json!({
        "books": parsed.books.iter().map(SearchBook::to_value).collect::<Vec<_>>(),
        "page": page,
        "has_next": parsed.has_next,
        "url": page_text.url,
    }))
}

fn choose_format_and_extension(
    candidate: Option<&DownloadCandidate>,
    resp: &RawResponse,
) -> Result<(&'static str, &'static str), String> {
    let ct = resp.content_type.to_ascii_lowercase();
    let filename = filename_from_disposition(&resp.disposition);
    let name_ext = extension_of(&filename);
    let cand_ext = candidate
        .and_then(|item| item.ext.as_deref())
        .unwrap_or("")
        .to_ascii_uppercase();

    if ct.contains("pdf") || name_ext == "pdf" || looks_pdf(&resp.body) {
        return Err("PDF".to_string());
    }
    if looks_epub_zip(&resp.body) {
        return Ok((".epub", "EPUB"));
    }
    if ct.contains("text/html") || ct.contains("application/xhtml") {
        return Err("HTML".to_string());
    }
    if cand_ext == "EPUB" {
        return Err("EPUB 校验失败".to_string());
    }
    if looks_other_binary(&resp.body) {
        return Err(if cand_ext.is_empty() {
            "不支持的文件格式".to_string()
        } else {
            cand_ext
        });
    }
    match txt_import::decode_text(&resp.body) {
        Ok((text, _)) => {
            let trimmed = text.trim_start().to_ascii_lowercase();
            if trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html") {
                return Err("HTML".to_string());
            }
            Ok((".txt", "TXT"))
        }
        Err(_) => Err(if cand_ext.is_empty() {
            "不支持的文件格式".to_string()
        } else {
            cand_ext
        }),
    }
}

fn process_and_save_download(
    tmp_path: &Path,
    output_dir: &Path,
    source_name: &str,
    book_id: &str,
    ext: &str,
    fallback_title: &str,
) -> Result<(String, String, usize), String> {
    let mut book = if ext == ".txt" {
        let data = fs::read(tmp_path).map_err(|err| err.to_string())?;
        txt_import::process_txt(&data, source_name)?
    } else {
        epub_import::validate_epub(tmp_path)?;
        epub_import::process_epub(tmp_path, output_dir)?
    };
    if book.chapters.is_empty() {
        return Err("文件中没有可阅读的章节".to_string());
    }
    if book.metadata.title.trim().is_empty() || book.metadata.title.trim() == "Untitled" {
        if !fallback_title.trim().is_empty() {
            book.metadata.title = fallback_title.trim().to_string();
        }
    }
    book.source_file = source_name.chars().take(200).collect();
    store::save_book(output_dir, &book).map_err(|err| err.to_string())?;
    let authors: Vec<String> = book
        .metadata
        .authors
        .iter()
        .filter_map(|author| author.as_deref())
        .filter(|author| !author.is_empty())
        .map(str::to_string)
        .collect();
    let title = book.metadata.title.trim();
    let title = if title.is_empty() { "Untitled" } else { title }.to_string();
    let summary = BookSummary {
        id: book_id.to_string(),
        title: title.clone(),
        author: authors.join(", "),
        authors,
        chapters: book.chapters.len() as i64,
        processed_at: book.processed_at.clone(),
        source_file: book.source_file.clone(),
        cover: String::new(),
        cover_from: String::new(),
        cover_to: String::new(),
    };
    let _ = book::write_summary(output_dir, &summary);
    Ok((title, summary.author, book.chapters.len()))
}

pub fn download_and_import(
    root: &Path,
    book_id: &str,
    fallback_title: &str,
    book_url: &str,
    progress: &dyn Fn(usize, usize, &str),
) -> Result<ZlibraryImport, SourceError> {
    let cfg = load_config(root);
    validate_url(book_url)?;

    progress(0, 4, "正在打开书籍页面…");
    let detail_url;
    let candidates = if book_url.contains("/dl/") {
        detail_url = book_url.to_string();
        vec![DownloadCandidate {
            url: book_url.to_string(),
            ext: extract_format(book_url),
            label: "下载".to_string(),
        }]
    } else {
        let detail = fetch_page(&cfg, book_url, None)?;
        detail_url = detail.url.clone();
        let candidates = parse_download_candidates(&detail.text, &detail_url);
        if candidates.is_empty() {
            if is_login_page(&detail_url, &detail.text) {
                return Err(SourceError::new(
                    "需要登录 Z-Library：请先在浏览器登录，再把浏览器 Cookie 填入 Z-Library 设置。",
                ));
            }
            return Err(SourceError::new(
                "没有找到可下载的 EPUB/TXT 链接（可能需要登录，或站点页面已更新）",
            ));
        }
        candidates
    };

    progress(1, 4, "正在下载文件…");
    let mut downloaded: Option<(Vec<u8>, &'static str, &'static str, String)> = None;
    let mut errors: Vec<String> = Vec::new();
    let mut unsupported: Vec<String> = Vec::new();
    for candidate in &candidates {
        if let Some(ext) = candidate.ext.as_deref() {
            if ext != "EPUB" && ext != "TXT" {
                unsupported.push(ext.to_string());
                continue;
            }
        }
        let response = match request(
            &cfg,
            &candidate.url,
            "*/*",
            Some(&detail_url),
            MAX_DOWNLOAD_BYTES,
            120,
        ) {
            Ok(resp) => resp,
            Err(err) => {
                errors.push(err.0);
                continue;
            }
        };
        let ct_lower = response.content_type.to_ascii_lowercase();
        if response.status >= 400 || ct_lower.contains("text/html") {
            let body_text = decode_bytes(&response.body, None, &response.content_type);
            if let Some(message) = challenge_error(response.status, &body_text) {
                return Err(SourceError::new(message));
            }
            if is_login_page(&response.url, &body_text) {
                return Err(SourceError::new(
                    "需要登录 Z-Library：请先在浏览器登录，再把浏览器 Cookie 填入 Z-Library 设置。",
                ));
            }
            if response.status >= 400 {
                errors.push(format!("下载链接返回 HTTP {}", response.status));
            } else {
                errors.push("下载链接返回了网页而不是文件（可能需要登录）".to_string());
            }
            continue;
        }
        match choose_format_and_extension(Some(candidate), &response) {
            Ok((ext, format)) => {
                let filename = filename_from_disposition(&response.disposition);
                let filename = basename_any(&filename);
                downloaded = Some((response.body, ext, format, filename));
                break;
            }
            Err(reason) => {
                if reason == "HTML" {
                    errors.push("下载链接返回了网页而不是文件（可能需要登录）".to_string());
                } else if reason == "EPUB 校验失败" {
                    errors.push("下载内容不是有效的 EPUB 文件".to_string());
                } else {
                    unsupported.push(reason);
                }
            }
        }
    }
    let Some((body, ext, _format, fetched_name)) = downloaded else {
        if !unsupported.is_empty() && errors.is_empty() {
            let list = unsupported
                .into_iter()
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>();
            let list = if list.is_empty() {
                "未知格式".to_string()
            } else {
                list.join(" / ")
            };
            return Err(SourceError::new(format!(
                "这本书只提供 {list} 格式，暂不支持导入阅读（仅支持 EPUB / TXT）"
            )));
        }
        if errors.is_empty() {
            return Err(SourceError::new("没有可下载的 EPUB/TXT 文件"));
        }
        return Err(SourceError::new(format!(
            "下载失败：{}",
            errors.into_iter().next().unwrap_or_default()
        )));
    };

    progress(2, 4, "正在解析并导入书库…");
    let tempdir = tempfile::Builder::new()
        .prefix(".reader3-zlib-")
        .tempdir_in(root)
        .map_err(|err| SourceError::new(format!("创建临时目录失败：{err}")))?;
    let tmp_path = tempdir.path().join(format!("download{ext}"));
    fs::write(&tmp_path, &body).map_err(|err| SourceError::new(format!("写入文件失败：{err}")))?;
    drop(body);

    let out_dir = tempdir.path().join("book");
    let filename = if fetched_name.is_empty() {
        format!("{}{}", fallback_title.trim(), ext)
    } else if extension_of(&fetched_name).is_empty() {
        format!("{fetched_name}{ext}")
    } else {
        fetched_name
    };
    let source_name: String = filename.chars().take(200).collect();
    let (_title, _author, chapters) =
        process_and_save_download(&tmp_path, &out_dir, &source_name, book_id, ext, fallback_title)
            .map_err(|err| SourceError::new(format!("导入失败：{err}")))?;

    progress(3, 4, "正在写入书库…");
    let final_dir = book::books_dir(root).join(book_id);
    if final_dir.exists() {
        return Err(SourceError::new(format!(
            "书库中已存在「{}」",
            fallback_title
        )));
    }
    fs::rename(&out_dir, &final_dir)
        .map_err(|err| SourceError::new(format!("保存书籍失败：{err}")))?;
    Ok(ZlibraryImport { chapters })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_classic_search_results() {
        let html = r#"
        <html><body>
          <div class="resItemBox resItemBoxBooks">
            <div class="itemCover"><a href="/book/123/abc"><img data-src="//cdn.example.com/c1.jpg" src="data:image/gif;base64,x"></a></div>
            <div class="resItemBoxBooksInfo">
              <h3 itemprop="name"><a href="/book/123/abc">三体</a></h3>
              <div class="authors"><a href="/author/li">刘慈欣</a></div>
              <div class="bookDetailsBox">
                <div class="property_year"><div class="property_value">2008</div></div>
                <div class="property_language"><div class="property_value">Chinese</div></div>
                <div class="property__file"><div class="property_value">EPUB, 1.2MB</div></div>
              </div>
            </div>
          </div>
          <a href="/s/test?page=2">下一页</a>
        </body></html>
        "#;
        let parsed = parse_search_html(html, "https://zh.z-library.im/", 1);
        assert_eq!(parsed.books.len(), 1);
        let book = &parsed.books[0];
        assert_eq!(book.title, "三体");
        assert_eq!(book.author, "刘慈欣");
        assert_eq!(book.url_for_test(), "https://zh.z-library.im/book/123/abc");
        assert_eq!(book.cover_url, "https://cdn.example.com/c1.jpg");
        assert_eq!(book.id, "123");
        assert_eq!(book.year, "2008");
        assert_eq!(book.language, "Chinese");
        assert_eq!(book.format, "EPUB");
        assert_eq!(book.file_info, "EPUB · 1.2MB");
        assert!(parsed.has_next);
    }

    #[test]
    fn parses_fallback_search_results() {
        let html = r#"
        <html><body>
          <ul>
            <li class="book-item">
              <a href="/book/999"><img src="/cover.jpg"></a>
              <a href="/book/999" title="Book Nine">Book Nine</a>
              <span class="author">Author A</span>
              <div class="bookDetailsBox">2020 · English · PDF 5 MB</div>
            </li>
          </ul>
        </body></html>
        "#;
        let parsed = parse_search_html(html, "https://zh.z-library.im/", 1);
        assert_eq!(parsed.books.len(), 1);
        let book = &parsed.books[0];
        assert_eq!(book.title, "Book Nine");
        assert_eq!(book.author, "Author A");
        assert_eq!(book.cover_url, "https://zh.z-library.im/cover.jpg");
        assert_eq!(book.format, "PDF");
        assert!(!parsed.has_next);
    }

    #[test]
    fn picks_epub_download_link() {
        let html = r#"
        <html><body>
          <div class="book-details-button">
            <a href="/dl/42/pdfhash" class="btn">PDF, 10MB</a>
            <a href="/dl/42/epubhash" class="btn btn-primary dlButton">EPUB, 1.2MB</a>
            <a href="/dl/42/txthash" title="TXT">下载 TXT</a>
          </div>
        </body></html>
        "#;
        let candidates =
            parse_download_candidates(html, "https://zh.z-library.im/book/42/title");
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].ext.as_deref(), Some("EPUB"));
        assert_eq!(
            candidates[0].url,
            "https://zh.z-library.im/dl/42/epubhash"
        );
        assert_eq!(candidates[1].ext.as_deref(), Some("TXT"));
        assert_eq!(candidates[2].ext.as_deref(), Some("PDF"));
    }

    #[test]
    fn detects_challenge_and_login() {
        let diamwall = "<html><title>Access Denied | DiamWall</title></html>";
        assert!(challenge_error(517, diamwall).is_some());
        assert!(challenge_error(200, "<html>Just a moment...</html>").is_some());
        assert!(challenge_error(200, "<html>ok</html>").is_none());
        assert!(is_login_page(
            "https://zh.z-library.im/login",
            "<html><input type=\"password\"></html>"
        ));
        assert!(!is_login_page(
            "https://zh.z-library.im/book/1",
            "<html><a href=\"/login\">登录</a></html>"
        ));
    }

    #[test]
    fn normalizes_cookie_and_base_url() {
        assert_eq!(
            normalize_cookie("Cookie: a=1;\n b=2; a=1"),
            "a=1; b=2; a=1"
        );
        assert_eq!(
            normalize_base_url("https://zh.z-library.im///").unwrap(),
            "https://zh.z-library.im"
        );
        assert!(normalize_base_url("ftp://example.com").is_err());
    }

    #[test]
    fn derives_browser_hints_from_user_agent() {
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36 Edg/158.0.0.0";
        let hints = browser_hints(edge);
        assert_eq!(hints.platform, "Windows");
        assert_eq!(hints.mobile, "?0");
        assert!(hints
            .sec_ch_ua
            .as_deref()
            .unwrap_or_default()
            .contains("Microsoft Edge"));
        let firefox = browser_hints("Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0");
        assert!(firefox.sec_ch_ua.is_none());
        assert_eq!(firefox.platform, "Linux");
        assert_eq!(
            fetch_site_for(Some("https://zh.z-library.im/"), "https://zh.z-library.im/s/a"),
            "same-origin"
        );
        assert_eq!(
            fetch_site_for(Some("https://zh.z-library.im/"), "https://cdn.example.com/a"),
            "cross-site"
        );
        assert_eq!(
            fetch_site_for(None, "https://zh.z-library.im/"),
            "none"
        );
        assert!(validate_user_agent("Mozilla/5.0 (Windows NT 10.0)").is_ok());
        assert!(validate_user_agent("bad\r\nvalue").is_err());
    }

    #[test]
    fn merges_set_cookie_headers_and_scopes_cookies() {
        let mut jar = "a=1; __diamwall=old".to_string();
        assert!(apply_set_cookie(&mut jar, "__diamwall=new; Path=/; HttpOnly"));
        assert_eq!(jar, "a=1; __diamwall=new");
        assert!(apply_set_cookie(&mut jar, "dwid=abc123; domain=z-library.im; path=/"));
        assert_eq!(jar, "a=1; __diamwall=new; dwid=abc123");
        assert!(apply_set_cookie(&mut jar, "a=; Max-Age=0; Path=/"));
        assert_eq!(jar, "__diamwall=new; dwid=abc123");
        assert!(!apply_set_cookie(&mut jar, "bad name=1"));
        assert!(cookie_host_matches("zh.z-library.im", "zh.z-library.im"));
        assert!(cookie_host_matches("zh.z-library.im", "cdn.z-library.im"));
        assert!(cookie_host_matches("zh.z-library.im", "z-library.im"));
        assert!(!cookie_host_matches("zh.z-library.im", "example.com"));
    }
}

impl SearchBook {
    #[cfg(test)]
    fn url_for_test(&self) -> &str {
        &self.book_url
    }
}
