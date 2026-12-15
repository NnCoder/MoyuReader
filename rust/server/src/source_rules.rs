//! Legado（阅读）书源规则的实用子集（对应 source_rules.py）。
//!
//! 只实现书源解析真正需要的部分：CSS 简写 / XPath / JSONPath / 模板与正则替换。
//! 规则里的 JavaScript 不执行；带 `@js:` 的规则尽量使用前面的基础规则，
//! 完全依赖 JavaScript 的规则返回空值。

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use ego_tree::NodeId;
use regex::Regex;
use scraper::{ElementRef, Html, Node as SNode, Selector};
use serde_json::{Number, Value};
use sxd_document::dom::{
    ChildOfElement, ChildOfRoot, Element as XElement,
};
use sxd_xpath::nodeset::Node as XNode;
use sxd_xpath::{Context, Factory, Value as XValue};

const TEXT_KEYS: [&str; 5] = ["text", "textnodes", "owntext", "html", "all"];
const HTML_KEYS: [&str; 2] = ["html", "all"];
const ATTRS: [&str; 14] = [
    "href",
    "src",
    "onclick",
    "content",
    "alt",
    "title",
    "value",
    "id",
    "class",
    "data-src",
    "data-original",
    "data-id",
    "data-url",
    "srcset",
];

#[derive(Clone)]
pub struct DomNode {
    pub html: Arc<Html>,
    pub id: NodeId,
}

#[derive(Clone, Debug)]
pub struct RawNode {
    pub tag: Option<String>,
    pub comment: Option<String>,
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<(Box<RawNode>, String)>,
}

#[derive(Clone)]
pub enum RVal {
    Dom(DomNode),
    Raw(Box<RawNode>),
    Json(Value),
}

impl RVal {
    pub fn json(value: Value) -> Self {
        RVal::Json(value)
    }

    fn is_json_object(&self) -> bool {
        matches!(self, RVal::Json(Value::Object(_)))
    }
}

impl std::fmt::Debug for RVal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RVal::Dom(node) => write!(f, "Dom({:?})", node.id),
            RVal::Raw(node) => write!(f, "Raw({:?})", node.tag),
            RVal::Json(value) => write!(f, "Json({value})"),
        }
    }
}

// ---------------------------------------------------------------------------
// Python 值语义辅助
// ---------------------------------------------------------------------------

pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub fn py_float_str(n: f64) -> String {
    if n.is_nan() {
        return "nan".to_string();
    }
    if n.is_infinite() {
        return if n.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    if n == 0.0 {
        return if n.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    if n.fract() == 0.0 && n.abs() < 1e16 {
        return format!("{n:.1}");
    }
    let text = format!("{n}");
    // Python 的浮点 str 在大部分常见范围内与 Rust 一致；科学计数法补上小数部分。
    if let Some(pos) = text.find(['e', 'E']) {
        let (mantissa, exp) = text.split_at(pos);
        if !mantissa.contains('.') {
            return format!("{mantissa}.0{exp}");
        }
    }
    text
}

pub(crate) fn py_repr_string(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::new();
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 32 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => py_number_str(n),
        Value::String(s) => py_repr_string(s),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_string(k), py_repr(v)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
    }
}

fn py_number_str(number: &Number) -> String {
    if let Some(i) = number.as_i64() {
        return i.to_string();
    }
    if let Some(u) = number.as_u64() {
        return u.to_string();
    }
    if let Some(f) = number.as_f64() {
        return py_float_str(f);
    }
    number.to_string()
}

pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => py_number_str(n),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => py_repr(value),
    }
}

// ---------------------------------------------------------------------------
// 规则基础操作
// ---------------------------------------------------------------------------

/// 规则是否完全依赖 JS（去掉 `@js:` 后缀后没有可用的基础规则）。
pub fn is_js_rule(rule: &Value) -> bool {
    let Some(text) = rule.as_str() else {
        return true;
    };
    let rule = text.trim();
    if rule.is_empty() {
        return false;
    }
    if rule.starts_with("<js>") || rule.starts_with("@js:") {
        return true;
    }
    if let Some(pos) = rule.find("@js:") {
        return rule[..pos].trim().is_empty();
    }
    if let Some(pos) = rule.find("<js>") {
        return rule[..pos].trim().is_empty();
    }
    false
}

pub fn is_js_rule_str(rule: &str) -> bool {
    is_js_rule(&Value::String(rule.to_string()))
}

fn split_js(rule: &str) -> String {
    let mut result = rule;
    if let Some(pos) = result.find("@js:") {
        result = &result[..pos];
    }
    if let Some(pos) = result.find("<js>") {
        result = &result[..pos];
    }
    result.trim().to_string()
}

fn convert_replacement(replacement: &str) -> String {
    // Python re.sub 的 `$1` 已被转成 `\1`；统一转为 Rust regex 的 `${1}`。
    let chars: Vec<char> = replacement.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next.is_ascii_digit() {
                out.push_str("${");
                out.push(next);
                i += 2;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    out.push(chars[i]);
                    i += 1;
                }
                out.push('}');
                continue;
            }
            match next {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                _ => {
                    out.push(next);
                }
            }
            i += 2;
            continue;
        }
        if ch == '$' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            out.push_str("${");
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                out.push(chars[i]);
                i += 1;
            }
            out.push('}');
            continue;
        }
        if ch == '$' {
            out.push_str("$$");
            i += 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn run_regex(values: Vec<RVal>, pattern: Option<&str>, replacement: &str) -> Vec<RVal> {
    let Some(pattern) = pattern else {
        return values;
    };
    if pattern.is_empty() {
        return values;
    }
    let compiled = Regex::new(pattern);
    let rust_repl = convert_replacement(replacement);
    values
        .into_iter()
        .map(|value| {
            let text = value_text(&value);
            let replaced = match &compiled {
                Ok(re) => re.replace_all(&text, rust_repl.as_str()).into_owned(),
                Err(_) => text,
            };
            RVal::Json(Value::String(replaced))
        })
        .collect()
}

fn split_regex_rule(part: &str) -> (String, Option<String>, String) {
    let parts: Vec<&str> = part.split("##").collect();
    if parts.len() < 2 {
        return (part.trim().to_string(), None, String::new());
    }
    let base = parts[0].trim().to_string();
    let pattern = parts[1].to_string();
    let replacement = parts.get(2).copied().unwrap_or("").to_string();
    (base, Some(pattern), replacement)
}

fn flatten_values(values: Vec<RVal>) -> Vec<RVal> {
    let mut out = Vec::new();
    fn push(value: RVal, out: &mut Vec<RVal>) {
        match value {
            RVal::Json(Value::Array(items)) => {
                for item in items {
                    push(RVal::Json(item), out);
                }
            }
            RVal::Json(Value::Null) => {}
            RVal::Json(Value::String(ref s)) if s.is_empty() => {}
            other => out.push(other),
        }
    }
    for value in values {
        push(value, &mut out);
    }
    out
}

pub fn apply_rule(rule: &Value, nodes: &[RVal], ctx: &Value) -> (Vec<RVal>, bool) {
    let Some(rule_text) = rule.as_str() else {
        return (Vec::new(), false);
    };
    let rule = rule_text.trim();
    if rule.is_empty() || is_js_rule_str(rule) {
        return (Vec::new(), false);
    }

    for alternative in rule.split("||") {
        if alternative.trim().is_empty() {
            continue;
        }
        let mut values: Vec<RVal> = Vec::new();
        let mut as_html = false;
        for part in alternative.split("&&") {
            let part = split_js(part);
            if part.is_empty() {
                continue;
            }
            let (base, pattern, replacement) = split_regex_rule(&part);
            if base.is_empty() {
                continue;
            }
            let (part_values, part_html) = eval_part(&base, nodes, ctx);
            let part_values = run_regex(part_values, pattern.as_deref(), &replacement);
            values.extend(part_values);
            as_html = as_html || part_html;
        }
        if !values.is_empty() {
            return (flatten_values(values), as_html);
        }
    }
    (Vec::new(), false)
}

fn eval_part(rule: &str, nodes: &[RVal], ctx: &Value) -> (Vec<RVal>, bool) {
    if let Some(rest) = rule.strip_prefix("@css:") {
        return eval_css(rest, nodes, ctx);
    }
    if let Some(pos) = rule.find(':') {
        let prefix = &rule[..pos];
        if prefix == "@XPath" || prefix == "@xpath" {
            return (eval_xpath(&rule[pos + 1..], nodes), false);
        }
    }
    if rule.starts_with('$') {
        return (eval_jsonpath(rule, nodes), false);
    }
    if let Some(pos) = rule.find("{{") {
        let prefix = &rule[..pos];
        if !prefix.chars().any(|ch| matches!(ch, '@' | '.' | '#' | '$')) {
            let values = nodes
                .iter()
                .map(|node| RVal::Json(Value::String(render_template(rule, node, ctx))))
                .collect();
            return (values, false);
        }
    }
    if rule.starts_with("//") || rule.starts_with('/') {
        return (eval_xpath(rule, nodes), false);
    }
    eval_css(rule, nodes, ctx)
}

// ---------------------------------------------------------------------------
// 节点文本 / HTML / 属性
// ---------------------------------------------------------------------------

pub fn dom_node(html: Arc<Html>, id: NodeId) -> RVal {
    RVal::Dom(DomNode { html, id })
}

pub fn parse_dom(text: &str) -> RVal {
    let html = Arc::new(Html::parse_document(text));
    let id = html.tree.root().id();
    RVal::Dom(DomNode { html, id })
}

fn dom_ignored_text_tag(node: &ego_tree::NodeRef<'_, SNode>) -> bool {
    matches!(node.value(), SNode::Element(element)
        if matches!(element.name(), "script" | "style"))
}

fn collect_dom_text(html: &Html, id: NodeId, out: &mut Vec<String>) {
    let Some(node) = html.tree.get(id) else {
        return;
    };
    match node.value() {
        SNode::Text(text) => out.push(text.text.to_string()),
        SNode::Element(_) | SNode::Document | SNode::Fragment => {
            // bs4 的 get_text 不包含 <script>/<style> 的内容。
            if dom_ignored_text_tag(&node) {
                return;
            }
            for child in node.children() {
                collect_dom_text(html, child.id(), out);
            }
        }
        _ => {}
    }
}

fn dom_get_text_raw(html: &Html, id: NodeId) -> String {
    let mut pieces = Vec::new();
    let Some(node) = html.tree.get(id) else {
        return String::new();
    };
    // 自身若为文本节点（极少见）也计入；元素则取全部后代文本。
    if let SNode::Text(text) = node.value() {
        return text.text.to_string();
    }
    if dom_ignored_text_tag(&node) {
        return String::new();
    }
    for child in node.children() {
        collect_dom_text(html, child.id(), &mut pieces);
    }
    pieces.concat()
}

fn dom_text(html: &Html, id: NodeId) -> String {
    let mut pieces = Vec::new();
    if let Some(node) = html.tree.get(id) {
        if let SNode::Text(text) = node.value() {
            return text.text.to_string();
        }
        if !dom_ignored_text_tag(&node) {
            for child in node.children() {
                collect_dom_text(html, child.id(), &mut pieces);
            }
        }
    }
    pieces.join("\n")
}

fn raw_text_pieces(node: &RawNode, out: &mut Vec<String>) {
    if node.tag.is_some() {
        if !node.text.is_empty() {
            out.push(node.text.clone());
        }
        for (child, tail) in &node.children {
            if child.tag.is_some() {
                raw_text_pieces(child, out);
            }
            if !tail.is_empty() {
                out.push(tail.clone());
            }
        }
    } else if !node.text.is_empty() {
        out.push(node.text.clone());
    }
}

fn raw_node_text(node: &RawNode) -> String {
    let mut pieces = Vec::new();
    raw_text_pieces(node, &mut pieces);
    pieces.join("\n")
}

fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(ch),
        }
    }
    out
}

fn raw_serialize(node: &RawNode, include_tail_tail: bool, tail: &str, out: &mut String) {
    if let Some(tag) = &node.tag {
        out.push('<');
        out.push_str(tag);
        for (key, value) in &node.attrs {
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(value));
            out.push('"');
        }
        if node.text.is_empty() && node.children.is_empty() {
            out.push_str("/>");
        } else {
            out.push('>');
            out.push_str(&escape_xml_text(&node.text));
            for (child, child_tail) in &node.children {
                raw_serialize(child, true, child_tail, out);
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
    } else if let Some(comment) = &node.comment {
        out.push_str("<!--");
        out.push_str(comment);
        out.push_str("-->");
    }
    if include_tail_tail {
        out.push_str(&escape_xml_text(tail));
    }
}

fn raw_node_html(node: &RawNode) -> String {
    if node.tag.is_some() {
        let mut out = String::new();
        out.push_str(&node.text);
        for (child, tail) in &node.children {
            let mut child_str = String::new();
            raw_serialize(child, true, tail, &mut child_str);
            out.push_str(&child_str);
            out.push_str(tail);
        }
        out
    } else {
        String::new()
    }
}

fn json_node_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => py_number_str(n),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        _ => String::new(),
    }
}

pub fn node_text(node: &RVal) -> String {
    match node {
        RVal::Dom(dom) => dom_text(&dom.html, dom.id),
        RVal::Raw(raw) => raw_node_text(raw),
        RVal::Json(value) => json_node_text(value),
    }
}

pub fn node_html(node: &RVal) -> String {
    match node {
        RVal::Dom(dom) => {
            let Some(tree_node) = dom.html.tree.get(dom.id) else {
                return String::new();
            };
            if tree_node.value().is_element() {
                if let Some(element) = ElementRef::wrap(tree_node) {
                    return element.inner_html();
                }
            }
            // Document / Fragment：取最外层元素（通常是 <html>）。
            for child in tree_node.children() {
                if child.value().is_element() {
                    if let Some(element) = ElementRef::wrap(child) {
                        return element.html();
                    }
                }
            }
            String::new()
        }
        RVal::Raw(raw) => raw_node_html(raw),
        RVal::Json(Value::String(s)) => s.clone(),
        RVal::Json(_) => String::new(),
    }
}

pub fn node_attr(node: &RVal, name: &str) -> String {
    match node {
        RVal::Dom(dom) => {
            let Some(tree_node) = dom.html.tree.get(dom.id) else {
                return String::new();
            };
            if let Some(element) = ElementRef::wrap(tree_node) {
                let Some(value) = element.attr(name) else {
                    return String::new();
                };
                // bs4 会把 class / accesskey 解析成列表，str(value) 得到列表 repr。
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "class" | "accesskey"
                ) {
                    let tokens: Vec<String> = value
                        .split_whitespace()
                        .map(py_repr_string)
                        .collect();
                    return format!("[{}]", tokens.join(", "));
                }
                return value.to_string();
            }
            String::new()
        }
        RVal::Raw(raw) => raw
            .attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default(),
        RVal::Json(Value::Object(map)) => match map.get(name) {
            None | Some(Value::Null) => String::new(),
            Some(value) => py_str(value),
        },
        RVal::Json(_) => String::new(),
    }
}

pub fn value_text(node: &RVal) -> String {
    match node {
        RVal::Json(Value::Array(items)) => {
            let parts: Vec<String> = items
                .iter()
                .map(|item| value_text(&RVal::Json(item.clone())))
                .filter(|text| !text.is_empty())
                .collect();
            parts.join("\n")
        }
        RVal::Json(Value::Object(_)) => String::new(),
        _ => node_text(node),
    }
}

pub fn values_text(values: &[RVal], sep: &str) -> String {
    let parts: Vec<String> = values
        .iter()
        .map(|value| value_text(value).trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    parts.join(sep)
}

// ---------------------------------------------------------------------------
// 模板
// ---------------------------------------------------------------------------

fn json_ctx_get(ctx: &Value, key: &str, default: Value) -> Value {
    match ctx.get(key) {
        Some(value) => value.clone(),
        None => default,
    }
}

fn render_template(template: &str, node: &RVal, ctx: &Value) -> String {
    let regex = template_regex();
    let mut out = String::new();
    let mut last = 0usize;
    for caps in regex.captures_iter(template) {
        let Some(full) = caps.get(0) else { continue };
        out.push_str(&template[last..full.start()]);
        let expr = caps
            .get(1)
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_default();
        let replacement = if expr == "key" {
            let value = json_ctx_get(ctx, "key", Value::String(String::new()));
            py_str(&value)
        } else if expr == "page" {
            let value = json_ctx_get(ctx, "page", Value::Number(Number::from(1)));
            py_str(&value)
        } else if let Some(rest) = expr.strip_prefix("book.") {
            let book = ctx.get("book");
            let value = match book {
                Some(Value::Object(map)) => map.get(rest).cloned().unwrap_or(Value::String(String::new())),
                Some(other) if py_truthy(other) => {
                    // 非 dict 的 book 在 Python 中会抛 AttributeError；这里按空值处理。
                    Value::String(String::new())
                }
                _ => Value::String(String::new()),
            };
            if py_truthy(&value) {
                py_str(&value)
            } else {
                String::new()
            }
        } else if expr.starts_with('$') {
            let values = jsonpath_get_rval(node, &expr);
            let text_values: Vec<RVal> = values;
            values_text(&text_values, ", ")
        } else {
            String::new()
        };
        out.push_str(&replacement);
        last = full.end();
    }
    out.push_str(&template[last..]);
    out
}

fn template_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{(.*?)\}\}").unwrap())
}

// ---------------------------------------------------------------------------
// JSONPath（够用的子集）
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum JToken {
    Field(String),
    Index(i64),
    Wild,
    Slice(String, String),
    Rec(String),
    RecAll,
    Filter,
}

fn jsonpath_tokens(path: &str) -> Vec<JToken> {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let mut tokens = Vec::new();
    let mut i = if chars.first() == Some(&'$') { 1 } else { 0 };
    while i < len {
        if i + 1 < len && chars[i] == '.' && chars[i + 1] == '.' {
            i += 2;
            let start = i;
            while i < len && chars[i] != '.' && chars[i] != '[' {
                i += 1;
            }
            let name: String = if i > start {
                chars[start..i].iter().collect()
            } else {
                "*".to_string()
            };
            if name != "*" {
                tokens.push(JToken::Rec(name));
            } else {
                tokens.push(JToken::RecAll);
                i += 1;
            }
        } else if chars[i] == '.' {
            i += 1;
            let start = i;
            while i < len && chars[i] != '.' && chars[i] != '[' {
                i += 1;
            }
            let name: String = if i > start {
                chars[start..i].iter().collect()
            } else {
                "*".to_string()
            };
            tokens.push(JToken::Field(name));
            if i == start {
                i += 1;
            }
        } else if chars[i] == '[' {
            let end = (i..len).find(|&j| chars[j] == ']');
            let Some(end) = end else {
                break;
            };
            let body: String = chars[i + 1..end].iter().collect();
            let body = body
                .trim()
                .trim_matches(|ch| ch == '\'' || ch == '"')
                .to_string();
            if body == "*" {
                tokens.push(JToken::Wild);
            } else if body.starts_with('?') {
                tokens.push(JToken::Filter);
            } else if let Some((a, b)) = body.split_once(':') {
                tokens.push(JToken::Slice(a.trim().to_string(), b.trim().to_string()));
            } else if let Ok(index) = body.parse::<i64>() {
                tokens.push(JToken::Index(index));
            } else {
                tokens.push(JToken::Field(body));
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    tokens
}

fn recursive_values(value: &Value, key: &str, out: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if k == key {
                    out.push(v.clone());
                }
                recursive_values(v, key, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                recursive_values(item, key, out);
            }
        }
        _ => {}
    }
}

fn recursive_all(value: &Value, out: &mut Vec<Value>) {
    match value {
        Value::Object(map) => {
            for v in map.values() {
                out.push(v.clone());
                recursive_all(v, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                out.push(item.clone());
                recursive_all(item, out);
            }
        }
        _ => {}
    }
}

fn py_slice(items: &[Value], a: &str, b: &str) -> Vec<Value> {
    let len = items.len() as i64;
    let parse_bound = |text: &str| -> Option<i64> {
        if text.is_empty() {
            None
        } else {
            text.parse::<i64>().ok()
        }
    };
    let start = match parse_bound(a.trim()) {
        None => 0,
        Some(v) if v < 0 => (len + v).max(0),
        Some(v) => v.min(len),
    };
    let end = match parse_bound(b.trim()) {
        None => len,
        Some(v) if v < 0 => (len + v).max(0),
        Some(v) => v.min(len),
    };
    if start >= end || start < 0 {
        return Vec::new();
    }
    let start = start as usize;
    let end = end as usize;
    items[start..end].to_vec()
}

fn jsonpath_get_rval(root: &RVal, path: &str) -> Vec<RVal> {
    let mut current = vec![root.clone()];
    for token in jsonpath_tokens(path) {
        let mut next: Vec<RVal> = Vec::new();
        for value in current {
            let RVal::Json(json) = &value else {
                continue;
            };
            match &token {
                JToken::Field(field) => match json {
                    Value::Object(map) => {
                        if let Some(v) = map.get(field) {
                            next.push(RVal::Json(v.clone()));
                        }
                    }
                    Value::Array(items) => {
                        for item in items {
                            if let Value::Object(map) = item {
                                if let Some(v) = map.get(field) {
                                    next.push(RVal::Json(v.clone()));
                                }
                            }
                        }
                    }
                    _ => {}
                },
                JToken::Index(index) => {
                    if let Value::Array(items) = json {
                        let len = items.len() as i64;
                        if *index >= -len && *index < len {
                            let idx = if *index < 0 { *index + len } else { *index } as usize;
                            next.push(RVal::Json(items[idx].clone()));
                        }
                    }
                }
                JToken::Wild => match json {
                    Value::Array(items) => {
                        for item in items {
                            next.push(RVal::Json(item.clone()));
                        }
                    }
                    Value::Object(map) => {
                        for v in map.values() {
                            next.push(RVal::Json(v.clone()));
                        }
                    }
                    _ => {}
                },
                JToken::Slice(a, b) => {
                    if let Value::Array(items) = json {
                        for item in py_slice(items, a, b) {
                            next.push(RVal::Json(item));
                        }
                    }
                }
                JToken::Rec(key) => {
                    let mut found = Vec::new();
                    recursive_values(json, key, &mut found);
                    for v in found {
                        next.push(RVal::Json(v));
                    }
                }
                JToken::RecAll => {
                    let mut found = Vec::new();
                    recursive_all(json, &mut found);
                    for v in found {
                        next.push(RVal::Json(v));
                    }
                }
                JToken::Filter => {}
            }
        }
        current = next;
    }
    current
}

fn eval_jsonpath(rule: &str, nodes: &[RVal]) -> Vec<RVal> {
    let mut out = Vec::new();
    for node in nodes {
        let RVal::Json(value) = node else {
            continue;
        };
        if matches!(
            value,
            Value::Object(_) | Value::Array(_) | Value::String(_) | Value::Number(_)
        ) {
            out.extend(jsonpath_get_rval(node, rule));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// XPath
// ---------------------------------------------------------------------------

fn is_xml_name_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || !ch.is_ascii()
}

fn is_xml_name_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' || !ch.is_ascii()
}

fn sanitize_xml_name(name: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in name.chars().enumerate() {
        if idx == 0 {
            if is_xml_name_start(ch) && ch != ':' {
                out.push(ch);
            } else {
                out.push('_');
            }
        } else if is_xml_name_char(ch) && ch != ':' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "_".to_string()
    } else {
        out
    }
}

fn xml_escape_comment(text: &str) -> String {
    text.replace("--", "- -")
}

fn dom_xml_serialize(html: &Html, id: NodeId, out: &mut String) {
    let Some(node) = html.tree.get(id) else {
        return;
    };
    match node.value() {
        SNode::Element(element) => {
            let tag = sanitize_xml_name(element.name());
            out.push('<');
            out.push_str(&tag);
            for (key, value) in element.attrs() {
                out.push(' ');
                out.push_str(&sanitize_xml_name(key));
                out.push_str("=\"");
                out.push_str(&escape_xml_attr(value));
                out.push('"');
            }
            let children: Vec<_> = node.children().collect();
            let has_content = !children.is_empty();
            if !has_content {
                out.push_str("/>");
            } else {
                out.push('>');
                for child in children {
                    dom_xml_serialize(html, child.id(), out);
                }
                out.push_str("</");
                out.push_str(&tag);
                out.push('>');
            }
        }
        SNode::Text(text) => out.push_str(&escape_xml_text(&text.text)),
        SNode::Comment(comment) => {
            out.push_str("<!--");
            out.push_str(&xml_escape_comment(&comment.comment));
            out.push_str("-->");
        }
        SNode::Document | SNode::Fragment => {
            for child in node.children() {
                dom_xml_serialize(html, child.id(), out);
            }
        }
        _ => {}
    }
}

fn dom_xpath_xml(dom: &DomNode) -> String {
    let Some(node) = dom.html.tree.get(dom.id) else {
        return String::new();
    };
    if node.value().is_element() {
        let mut inner = String::new();
        dom_xml_serialize(&dom.html, dom.id, &mut inner);
        let tag = node
            .value()
            .as_element()
            .map(|e| e.name().to_string())
            .unwrap_or_default();
        if tag.eq_ignore_ascii_case("html") {
            return inner;
        }
        return format!("<html><body>{inner}</body></html>");
    }
    let mut out = String::new();
    for child in node.children() {
        dom_xml_serialize(&dom.html, child.id(), &mut out);
    }
    if !out.to_ascii_lowercase().contains("<html") {
        out = format!("<html><body>{out}</body></html>");
    }
    out
}

fn raw_xml_serialize(node: &RawNode, include_tail: bool, tail: &str, out: &mut String) {
    if let Some(tag) = &node.tag {
        let safe_tag = sanitize_xml_name(tag);
        out.push('<');
        out.push_str(&safe_tag);
        for (key, value) in &node.attrs {
            out.push(' ');
            out.push_str(&sanitize_xml_name(key));
            out.push_str("=\"");
            out.push_str(&escape_xml_attr(value));
            out.push('"');
        }
        if node.text.is_empty() && node.children.is_empty() {
            out.push_str("/>");
        } else {
            out.push('>');
            out.push_str(&escape_xml_text(&node.text));
            for (child, child_tail) in &node.children {
                raw_xml_serialize(child, true, child_tail, out);
            }
            out.push_str("</");
            out.push_str(&safe_tag);
            out.push('>');
        }
    } else if let Some(comment) = &node.comment {
        out.push_str("<!--");
        out.push_str(&xml_escape_comment(comment));
        out.push_str("-->");
    }
    if include_tail {
        out.push_str(&escape_xml_text(tail));
    }
}

fn raw_xpath_xml(raw: &RawNode) -> String {
    let mut out = String::new();
    raw_xml_serialize(raw, false, "", &mut out);
    out
}

fn raw_from_sxd_element(element: XElement<'_>) -> RawNode {
    let attrs: Vec<(String, String)> = element
        .attributes()
        .iter()
        .map(|attr| {
            (
                attr.name().local_part().to_string(),
                attr.value().to_string(),
            )
        })
        .collect();
    let mut node = RawNode {
        tag: Some(element.name().local_part().to_ascii_lowercase()),
        comment: None,
        attrs,
        text: String::new(),
        children: Vec::new(),
    };
    let mut leading = true;
    for child in element.children() {
        match child {
            ChildOfElement::Element(child_el) => {
                node.children
                    .push((Box::new(raw_from_sxd_element(child_el)), String::new()));
                leading = false;
            }
            ChildOfElement::Text(text) => {
                if leading {
                    node.text.push_str(text.text());
                } else if let Some((_, tail)) = node.children.last_mut() {
                    tail.push_str(text.text());
                } else {
                    node.text.push_str(text.text());
                }
            }
            ChildOfElement::Comment(comment) => {
                node.children.push((
                    Box::new(RawNode {
                        tag: None,
                        comment: Some(comment.text().to_string()),
                        attrs: Vec::new(),
                        text: String::new(),
                        children: Vec::new(),
                    }),
                    String::new(),
                ));
                leading = false;
            }
            ChildOfElement::ProcessingInstruction(_) => {}
        }
    }
    node
}

fn xpath_number(n: f64) -> RVal {
    match Number::from_f64(n) {
        Some(number) => RVal::Json(Value::Number(number)),
        None => RVal::Json(Value::String(py_float_str(n))),
    }
}

fn convert_xpath_node(node: XNode<'_>) -> Option<RVal> {
    match node {
        XNode::Element(el) => Some(RVal::Raw(Box::new(raw_from_sxd_element(el)))),
        XNode::Attribute(attr) => Some(RVal::Json(Value::String(attr.value().to_string()))),
        XNode::Text(text) => Some(RVal::Json(Value::String(text.text().to_string()))),
        XNode::Comment(comment) => {
            Some(RVal::Json(Value::String(comment.text().to_string())))
        }
        XNode::ProcessingInstruction(pi) => {
            Some(RVal::Json(Value::String(pi.value().unwrap_or("").to_string())))
        }
        XNode::Root(_) | XNode::Namespace(_) => None,
    }
}

fn eval_xpath(rule: &str, nodes: &[RVal]) -> Vec<RVal> {
    let factory = Factory::new();
    let xpath = match factory.build(rule) {
        Ok(Some(xpath)) => xpath,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for node in nodes {
        let xml = match node {
            RVal::Dom(dom) => dom_xpath_xml(dom),
            RVal::Raw(raw) => raw_xpath_xml(raw),
            RVal::Json(_) => continue,
        };
        if xml.trim().is_empty() {
            continue;
        }
        let Ok(package) = sxd_document::parser::parse(&xml) else {
            continue;
        };
        let document = package.as_document();
        let root_element = document
            .root()
            .children()
            .into_iter()
            .find_map(|child| match child {
                ChildOfRoot::Element(el) => Some(el),
                _ => None,
            });
        let Some(context_node) = root_element else {
            continue;
        };
        let context = Context::new();
        let Ok(value) = xpath.evaluate(&context, context_node) else {
            continue;
        };
        match value {
            XValue::Nodeset(nodeset) => {
                for xnode in nodeset.document_order() {
                    if let Some(converted) = convert_xpath_node(xnode) {
                        out.push(converted);
                    }
                }
            }
            XValue::Boolean(b) => out.push(RVal::Json(Value::Bool(b))),
            XValue::Number(n) => out.push(xpath_number(n)),
            XValue::String(s) => out.push(RVal::Json(Value::String(s))),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// CSS 简写
// ---------------------------------------------------------------------------

fn parse_selector(step: &str) -> (String, Vec<String>) {
    if step.starts_with("children[") {
        let re = tail_children_regex();
        if let Some(caps) = re.captures(step) {
            if let Some(m) = caps.get(1) {
                return ("*".to_string(), vec![m.as_str().to_string()]);
            }
        }
        return ("*".to_string(), Vec::new());
    }
    if step.starts_with("text.") {
        return (step.to_string(), Vec::new());
    }
    for (prefix, css) in [("class.", "."), ("id.", "#"), ("tag.", "")] {
        if let Some(rest) = step.strip_prefix(prefix) {
            let mut parts = rest.split('.');
            let first = parts.next().unwrap_or("");
            let tokens: Vec<String> = parts.map(str::to_string).collect();
            return (format!("{css}{first}"), tokens);
        }
    }
    split_tail_index(step)
}

fn split_tail_index(selector: &str) -> (String, Vec<String>) {
    let mut selector = selector.to_string();
    let mut tokens: Vec<String> = Vec::new();
    loop {
        if let Some(caps) = tail_slice_regex().captures(&selector) {
            let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if !base.trim().is_empty() {
                let a = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let b = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                tokens.insert(0, format!("{a}:{b}"));
                selector = base.to_string();
                continue;
            }
        }
        if let Some(caps) = tail_bracket_index_regex().captures(&selector) {
            let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if !base.trim().is_empty() {
                let token = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
                tokens.insert(0, token);
                selector = base.to_string();
                continue;
            }
        }
        if let Some(caps) = tail_index_regex().captures(&selector) {
            let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if !base.trim().is_empty() {
                let idx = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                let slice = caps.get(3).map(|m| m.as_str()).unwrap_or("");
                let token = if slice.is_empty() {
                    idx.to_string()
                } else {
                    format!("{idx}:{slice}")
                };
                tokens.insert(0, token);
                selector = base.to_string();
                continue;
            }
        }
        if let Some(caps) = tail_bare_exclude_regex().captures(&selector) {
            let base = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if !base.trim().is_empty() {
                let idx = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                tokens.insert(0, format!("!{idx}"));
                selector = base.to_string();
                continue;
            }
        }
        break;
    }
    (selector, tokens)
}

fn tail_children_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^children\[(!?-?\d+)\]$").unwrap())
}
fn tail_slice_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.*)\[(!?-?\d*):(!?-?\d*)\]$").unwrap())
}
fn tail_bracket_index_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.*)\[(!?-?\d+)\]$").unwrap())
}
fn tail_index_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.*?)\.(!?-?\d+)(?::(-?\d+))?$").unwrap())
}
fn tail_bare_exclude_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(.*?)!(\d+)$").unwrap())
}
fn attr_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][\w:-]*$").unwrap())
}

fn apply_indices(mut items: Vec<RVal>, tokens: &[String]) -> Vec<RVal> {
    for token in tokens {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(rest) = token.strip_prefix('!') {
            let Ok(index) = rest.parse::<i64>() else {
                continue;
            };
            let len = items.len() as i64;
            if -len <= index && index < len {
                let mut normalized = index % len;
                if normalized < 0 {
                    normalized += len;
                }
                items.remove(normalized as usize);
            }
        } else if let Some((a, b)) = token.split_once(':') {
            let len = items.len() as i64;
            let parse_bound = |text: &str| -> Option<i64> {
                if text.is_empty() {
                    None
                } else {
                    text.parse::<i64>().ok()
                }
            };
            let start = match parse_bound(a) {
                None => 0,
                Some(v) if v < 0 => (len + v).max(0),
                Some(v) => v.min(len),
            };
            let end = match parse_bound(b) {
                None => len,
                Some(v) if v < 0 => (len + v).max(0),
                Some(v) => v.min(len),
            };
            if start >= end || start < 0 {
                items = Vec::new();
            } else {
                items = items[start as usize..end as usize].to_vec();
            }
        } else {
            let Ok(index) = token.parse::<i64>() else {
                items = Vec::new();
                continue;
            };
            let len = items.len() as i64;
            if -len <= index && index < len {
                let normalized = if index < 0 { index + len } else { index } as usize;
                let value = items[normalized].clone();
                items = vec![value];
            } else {
                items = Vec::new();
            }
        }
    }
    items
}

fn dom_descendant_elements(html: &Html, id: NodeId) -> Vec<NodeId> {
    fn walk(html: &Html, id: NodeId, out: &mut Vec<NodeId>) {
        let Some(node) = html.tree.get(id) else {
            return;
        };
        for child in node.children() {
            if child.value().is_element() {
                out.push(child.id());
            }
            walk(html, child.id(), out);
        }
    }
    let mut out = Vec::new();
    if let Some(node) = html.tree.get(id) {
        for child in node.children() {
            if child.value().is_element() {
                out.push(child.id());
            }
            walk(html, child.id(), &mut out);
        }
    }
    out
}

fn dom_direct_elements(html: &Html, id: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    if let Some(node) = html.tree.get(id) {
        for child in node.children() {
            if child.value().is_element() {
                out.push(child.id());
            }
        }
    }
    out
}

fn select_css_from_dom(dom: &DomNode, selector: &str) -> Vec<RVal> {
    let Ok(parsed) = Selector::parse(selector) else {
        return Vec::new();
    };
    let Some(node) = dom.html.tree.get(dom.id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(element) = ElementRef::wrap(node) {
        for matched in element.select(&parsed) {
            out.push(dom_node(dom.html.clone(), matched.id()));
        }
    } else {
        for matched in dom.html.select(&parsed) {
            out.push(dom_node(dom.html.clone(), matched.id()));
        }
    }
    out
}

fn select_css_from_raw(raw: &RawNode, selector: &str) -> Vec<RVal> {
    let Ok(parsed) = Selector::parse(selector) else {
        return Vec::new();
    };
    let html = raw_xpath_xml(raw);
    if html.trim().is_empty() {
        return Vec::new();
    }
    let parsed_html = Arc::new(Html::parse_document(&html));
    parsed_html
        .select(&parsed)
        .map(|matched| dom_node(parsed_html.clone(), matched.id()))
        .collect()
}

fn select_node(node: &RVal, selector: &str) -> Vec<RVal> {
    if selector == "*" {
        return match node {
            RVal::Dom(dom) => dom_direct_elements(&dom.html, dom.id)
                .into_iter()
                .map(|id| dom_node(dom.html.clone(), id))
                .collect(),
            RVal::Raw(raw) => raw
                .children
                .iter()
                .map(|(child, _)| RVal::Raw(child.clone()))
                .collect(),
            RVal::Json(_) => Vec::new(),
        };
    }
    if let Some(wanted) = selector.strip_prefix("text.") {
        return match node {
            RVal::Dom(dom) => dom_descendant_elements(&dom.html, dom.id)
                .into_iter()
                .filter(|id| dom_get_text_raw(&dom.html, *id).contains(wanted))
                .map(|id| dom_node(dom.html.clone(), id))
                .collect(),
            _ => Vec::new(),
        };
    }
    match node {
        RVal::Dom(dom) => select_css_from_dom(dom, selector),
        RVal::Raw(raw) => select_css_from_raw(raw, selector),
        RVal::Json(_) => Vec::new(),
    }
}

fn extract_values(nodes: Vec<RVal>, key: &str) -> Vec<RVal> {
    let key_lower = key.to_lowercase();
    let mut out: Vec<RVal> = Vec::new();
    for node in nodes {
        let value: Option<RVal> = if key_lower == "text" || key_lower == "textnodes" {
            Some(RVal::Json(Value::String(node_text(&node))))
        } else if key_lower == "owntext" {
            let text = match &node {
                RVal::Dom(dom) => {
                    let mut text = String::new();
                    if let Some(tree_node) = dom.html.tree.get(dom.id) {
                        for child in tree_node.children() {
                            if let SNode::Text(t) = child.value() {
                                text.push_str(&t.text);
                            }
                        }
                    }
                    text
                }
                RVal::Raw(raw) => {
                    if raw.tag.is_some() {
                        raw.text.clone()
                    } else {
                        raw_node_text(raw)
                    }
                }
                RVal::Json(_) => node_text(&node),
            };
            Some(RVal::Json(Value::String(text)))
        } else if HTML_KEYS.contains(&key_lower.as_str()) {
            Some(RVal::Json(Value::String(node_html(&node))))
        } else {
            match &node {
                RVal::Json(Value::Object(map)) => map.get(key).cloned().map(RVal::Json),
                _ => {
                    let attr = node_attr(&node, key);
                    if attr.is_empty() {
                        None
                    } else {
                        Some(RVal::Json(Value::String(attr)))
                    }
                }
            }
        };
        if let Some(value) = value {
            let keep = match &value {
                RVal::Json(Value::Null) => false,
                RVal::Json(Value::String(s)) => !s.is_empty(),
                _ => true,
            };
            if keep {
                out.push(value);
            }
        }
    }
    out
}

fn eval_css(rule: &str, nodes: &[RVal], ctx: &Value) -> (Vec<RVal>, bool) {
    let steps: Vec<&str> = rule
        .split('@')
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .collect();
    if steps.is_empty() {
        return (Vec::new(), false);
    }
    let mut current: Vec<RVal> = nodes.to_vec();
    let mut as_html = false;
    for (index, step) in steps.iter().enumerate() {
        let key_lower = step.to_lowercase();
        if TEXT_KEYS.contains(&key_lower.as_str()) {
            current = extract_values(current, step);
            as_html = HTML_KEYS.contains(&key_lower.as_str());
            continue;
        }
        let special_prefix = step.starts_with("class.")
            || step.starts_with("id.")
            || step.starts_with("tag.")
            || step.starts_with("text.")
            || step.starts_with("children[");
        let is_attr = ATTRS.contains(&key_lower.as_str())
            || (index > 0
                && !special_prefix
                && attr_name_regex().is_match(step));
        if is_attr {
            current = extract_values(current, step);
            continue;
        }
        if !current.is_empty()
            && current.iter().all(|item| item.is_json_object())
            && !special_prefix
        {
            current = extract_values(current, step);
            continue;
        }
        let (selector, tokens) = parse_selector(step);
        let mut selected: Vec<RVal> = Vec::new();
        for node in &current {
            let matched = select_node(node, &selector);
            selected.extend(apply_indices(matched, &tokens));
        }
        current = selected;
    }
    let _ = ctx;
    // 保持与 Python 一致：JSON 字段键步骤需要 ctx 仅用于模板，这里不读取。
    let _ = RefCell::new(&mut as_html);
    (current, as_html)
}

// 抑制未使用告警：保留与 Python 语义一致的辅助函数占位。
#[allow(dead_code)]
fn _unused(_: &HashSet<String>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn describe(rule: &str, nodes: &[RVal], ctx: &Value) -> (bool, Vec<String>) {
        let (values, as_html) = apply_rule(&Value::String(rule.to_string()), nodes, ctx);
        let out = values
            .iter()
            .map(|value| match value {
                RVal::Json(Value::String(text)) => text.clone(),
                _ => {
                    if as_html {
                        node_html(value)
                    } else {
                        value_text(value)
                    }
                }
            })
            .collect();
        (as_html, out)
    }

    #[test]
    fn rule_parity_with_python() {
        let html = r#"<html><body>
<div id="main" class="wrap">
  <ul class="list">
    <li class="item" data-id="1"><a href="/b1">One <b>Bold</b></a><span class="price">10</span></li>
    <li class="item" data-id="2"><a href="/b2">Two</a><span class="price">20</span></li>
    <li class="item" data-id="3"><a>Three</a></li>
  </ul>
  <div class="detail"><p class="p1">甲</p>tail text<p class="p2">乙</p></div>
  <!-- comment -->
</div>
</body></html>"#;
        let soup = parse_dom(html);
        let ctx = json!({"key": "k", "page": 2, "book": {"name": "书"}});
        let html_cases: Vec<(&str, bool, Vec<&str>)> = vec![
            ("class.item@tag.a@text", false, vec!["One \nBold", "Two", "Three"]),
            ("class.item.0@tag.a@text", false, vec!["One \nBold"]),
            ("class.item[1:3]@tag.a@text", false, vec![]),
            ("class.item.!0@tag.a@text", false, vec!["Two", "Three"]),
            ("class.item!0@tag.a@text", false, vec![]),
            ("class.item@tag.a.0@href", false, vec!["/b1", "/b2"]),
            ("class.item@a@href", false, vec![]),
            ("class.item@text", false, vec!["One \nBold\n10", "Two\n20", "Three"]),
            ("class.wrap@children[0]@class", false, vec!["['list']"]),
            (
                "class.detail@html",
                true,
                vec!["<p class=\"p1\">甲</p>tail text<p class=\"p2\">乙</p>"],
            ),
            ("class.detail@owntext", false, vec!["tail text"]),
            ("class.detail@textnodes", false, vec!["甲\ntail text\n乙"]),
            ("tag.li@data-id", false, vec!["1", "2", "3"]),
            ("@css:.item .price", false, vec!["10", "20"]),
            ("class.item@tag.a@text##o##0", false, vec!["One \nB0ld", "Tw0", "Three"]),
            (
                r"class.item@tag.a@text##(\w+)##[$1]",
                false,
                vec!["[One] \n[Bold]", "[Two]", "[Three]"],
            ),
            ("//li/@data-id", false, vec!["1", "2", "3"]),
            ("//span[@class='price']/text()", false, vec!["10", "20"]),
            ("@XPath://p/text()", false, vec!["甲", "乙"]),
            ("//p", false, vec!["甲", "乙"]),
            ("//li/a/@href||//span/text()", false, vec!["/b1", "/b2"]),
            (
                "class.item@tag.a@text&&class.item@tag.a@href",
                false,
                vec!["One \nBold", "Two", "Three", "/b1", "/b2"],
            ),
            ("tag.li@text.span", false, vec![]),
            ("{{key}}-{{page}}-{{book.name}}", false, vec!["k-2-书"]),
        ];
        for (rule, expect_html, expected) in html_cases {
            let (as_html, values) = describe(rule, std::slice::from_ref(&soup), &ctx);
            assert_eq!(as_html, expect_html, "as_html rule={rule}");
            assert_eq!(values, expected, "rule={rule}");
        }

        let data = json!({
            "items": [
                {"name": "n1", "tags": ["a", "b"], "nested": {"name": "x"}},
                {"name": "n2", "tags": ["c", "d"], "nested": {"name": "y"}}
            ],
            "arr": [1, 2, 3, 4],
            "one": {"deep": {"target": "T"}}
        });
        let root = RVal::Json(data);
        let json_cases: Vec<(&str, Vec<&str>)> = vec![
            ("$.items[*].name", vec!["n1", "n2"]),
            ("$.items.0.name", vec![]),
            ("$.items[0:1].name", vec!["n1"]),
            ("$.items[*].tags", vec!["a", "b", "c", "d"]),
            ("$.items[*].tags[*]", vec!["a", "b", "c", "d"]),
            ("$.arr[1:3]", vec!["2", "3"]),
            ("$.arr.0", vec![]),
            ("$..name", vec!["n1", "x", "n2", "y"]),
            ("$..target", vec!["T"]),
            ("$.items[*]", vec!["", ""]),
            ("$.one.deep.target", vec!["T"]),
            ("$.items[?(@.name)]", vec![]),
            ("{{$..target}}", vec!["T"]),
            ("{{key}}/{{page}}", vec!["k/2"]),
            ("$.items[*].name##1##X", vec!["nX", "n2"]),
            (" $.one.deep.target ", vec!["T"]),
            ("$.one.deep.target@js:return 1", vec!["T"]),
            ("@js:return 1", vec![]),
            ("//li/@data-id<js>js()</js>", vec![]),
        ];
        for (rule, expected) in json_cases {
            let (as_html, values) = describe(rule, std::slice::from_ref(&root), &ctx);
            assert!(!as_html, "as_html rule={rule}");
            assert_eq!(values, expected, "rule={rule}");
        }
    }
}
