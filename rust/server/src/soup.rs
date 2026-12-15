//! BeautifulSoup (`html.parser` builder) 的最小等价实现：
//! 解析 lxml 输出的中间串、img src 改写、`clean_html_content`、提取 `<body>` 内容并序列化。

use std::collections::HashMap;

use crate::epub_util::{python_unquote, windows_basename};
use crate::html_entities::lookup_named_entity;

const EMPTY_ELEMENT_TAGS: &[&str] = &[
    "area", "base", "basefont", "bgsound", "br", "col", "command", "embed", "frame", "hr",
    "image", "img", "input", "isindex", "keygen", "link", "menuitem", "meta", "nextid", "param",
    "source", "spacer", "track", "wbr",
];

const REMOVE_TAGS: &[&str] = &[
    "script", "style", "iframe", "video", "nav", "form", "button", "input",
];

#[derive(Debug, Clone)]
pub enum SNode {
    Element {
        name: String,
        attrs: Vec<(String, String)>,
        children: Vec<usize>,
        can_empty: bool,
    },
    Text(String),
    Comment(String),
    Pi(String),
    CData(String),
    Doctype(String),
}

#[derive(Debug, Clone)]
pub struct Soup {
    nodes: Vec<SNode>,
    roots: Vec<usize>,
}

struct SoupParser {
    soup: Soup,
    stack: Vec<usize>,
    preserve: Vec<usize>,
    already_closed: Vec<String>,
    data: String,
    raw: Option<(String, bool)>,
}

fn is_ascii_html_space(ch: char) -> bool {
    matches!(ch, ' ' | '\n' | '\t' | '\x0c' | '\r')
}

fn cp1252_byte(n: u32) -> Option<char> {
    match n {
        0x00..=0x7F | 0xA0..=0xFF => char::from_u32(n),
        0x80 => Some('€'),
        0x82 => Some('‚'),
        0x83 => Some('ƒ'),
        0x84 => Some('„'),
        0x85 => Some('…'),
        0x86 => Some('†'),
        0x87 => Some('‡'),
        0x88 => Some('ˆ'),
        0x89 => Some('‰'),
        0x8A => Some('Š'),
        0x8B => Some('‹'),
        0x8C => Some('Œ'),
        0x8E => Some('Ž'),
        0x91 => Some('‘'),
        0x92 => Some('’'),
        0x93 => Some('“'),
        0x94 => Some('”'),
        0x95 => Some('•'),
        0x96 => Some('–'),
        0x97 => Some('—'),
        0x98 => Some('˜'),
        0x99 => Some('™'),
        0x9A => Some('š'),
        0x9B => Some('›'),
        0x9C => Some('œ'),
        0x9E => Some('ž'),
        0x9F => Some('Ÿ'),
        _ => None,
    }
}

/// Python `html.unescape` 在本管线中会遇到的子集：XML 五实体与数字引用。
fn html_unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'&' {
            let ch = text[i..].chars().next().expect("有效的 UTF-8 字符");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 < len && bytes[i + 1] == b'#' {
            let mut j = i + 2;
            let mut hex = false;
            if j < len && (bytes[j] == b'x' || bytes[j] == b'X') {
                hex = true;
                j += 1;
            }
            let digits_start = j;
            while j < len
                && if hex {
                    bytes[j].is_ascii_hexdigit()
                } else {
                    bytes[j].is_ascii_digit()
                }
            {
                j += 1;
            }
            if j > digits_start {
                let cp = u32::from_str_radix(&text[digits_start..j], if hex { 16 } else { 10 }).ok();
                if j < len && bytes[j] == b';' {
                    j += 1;
                }
                i = j;
                match cp {
                    Some(0) | Some(0xD800..=0xDFFF) | Some(0x110000..) | None => {
                        out.push('\u{FFFD}')
                    }
                    Some(value) => {
                        // html.unescape 会把 0x80-0x9F 按 cp1252 重映射
                        if (0x80..=0x9F).contains(&value) {
                            if let Some(ch) = cp1252_byte(value) {
                                out.push(ch);
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else if let Some(ch) = char::from_u32(value) {
                            out.push(ch);
                        } else {
                            out.push('\u{FFFD}');
                        }
                    }
                }
                continue;
            }
        }
        let mut j = i + 1;
        while j < len && bytes[j].is_ascii_alphanumeric() {
            j += 1;
        }
        if j > i + 1 && j < len && bytes[j] == b';' {
            let name = &text[i + 1..j];
            if let Some(ch) = lookup_named_entity(name) {
                out.push(ch);
                i = j + 1;
                continue;
            }
        }
        out.push('&');
        i += 1;
    }
    out
}

fn find_raw_close_bs(input: &str, from: usize, tag: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let tag = tag.as_bytes();
    let mut i = from;
    while i + 2 + tag.len() <= len {
        if bytes[i] == b'<' && bytes[i + 1] == b'/' {
            let name_start = i + 2;
            let name_end = name_start + tag.len();
            if bytes[name_start..name_end].eq_ignore_ascii_case(tag) {
                let after = name_end;
                if after >= len
                    || is_ascii_html_space(bytes[after] as char)
                    || bytes[after] == b'>'
                    || bytes[after] == b'/'
                {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

struct BsStartTag {
    name: String,
    attrs: Vec<(String, String)>,
    self_closing: bool,
    end: usize,
}

fn ascii_lowercase(text: &str) -> String {
    text.chars()
        .map(|ch| ch.to_ascii_lowercase())
        .collect::<String>()
}

fn is_space_byte(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn parse_bs_start_tag(input: &str, start: usize) -> Option<BsStartTag> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if start + 1 >= len || !bytes[start + 1].is_ascii_alphabetic() {
        return None;
    }
    let mut i = start + 1;
    let name_start = i;
    while i < len && !is_space_byte(bytes[i]) && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let name = ascii_lowercase(&input[name_start..i]);
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut self_closing = false;
    loop {
        while i < len && is_space_byte(bytes[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' {
            if i + 1 < len && bytes[i + 1] == b'>' {
                self_closing = true;
                i += 2;
                break;
            }
            i += 1;
            continue;
        }
        let attr_start = i;
        while i < len
            && !is_space_byte(bytes[i])
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == attr_start {
            i += 1;
            continue;
        }
        let attr_name = ascii_lowercase(&input[attr_start..i]);
        while i < len && is_space_byte(bytes[i]) {
            i += 1;
        }
        let mut value = String::new();
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && is_space_byte(bytes[i]) {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                value = html_unescape(&input[value_start..i]);
                if i < len {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < len && !is_space_byte(bytes[i]) && bytes[i] != b'>' {
                    i += 1;
                }
                value = html_unescape(&input[value_start..i]);
            }
        }
        // bs4 默认 on_duplicate_attribute=REPLACE（后者覆盖，保留原有键位置）
        if let Some(entry) = attrs.iter_mut().find(|(key, _)| key == &attr_name) {
            entry.1 = value;
        } else {
            attrs.push((attr_name, value));
        }
    }
    Some(BsStartTag {
        name,
        attrs,
        self_closing,
        end: i,
    })
}

fn parse_bs_end_tag(input: &str, start: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'<' || bytes[start + 1] != b'/' {
        return None;
    }
    if !bytes[start + 2].is_ascii_alphabetic() {
        return None;
    }
    let mut i = start + 2;
    let name_start = i;
    while i < len && !is_space_byte(bytes[i]) && bytes[i] != b'>' {
        i += 1;
    }
    let name = ascii_lowercase(&input[name_start..i]);
    match input[i..].find('>') {
        Some(pos) => Some((name, i + pos + 1)),
        None => Some((name, len)),
    }
}

impl SoupParser {
    fn new() -> Self {
        SoupParser {
            soup: Soup {
                nodes: Vec::new(),
                roots: Vec::new(),
            },
            stack: Vec::new(),
            preserve: Vec::new(),
            already_closed: Vec::new(),
            data: String::new(),
            raw: None,
        }
    }

    fn push_node(&mut self, node: SNode) -> usize {
        self.soup.nodes.push(node);
        self.soup.nodes.len() - 1
    }

    fn append_node(&mut self, id: usize) {
        if let Some(&parent) = self.stack.last() {
            if let SNode::Element { children, .. } = &mut self.soup.nodes[parent] {
                children.push(id);
            }
        } else {
            self.soup.roots.push(id);
        }
    }

    fn collapse_whitespace(&self, data: &str) -> String {
        if self.preserve.is_empty()
            && !data.is_empty()
            && data.chars().all(is_ascii_html_space)
        {
            if data.contains('\n') {
                "\n".to_string()
            } else {
                " ".to_string()
            }
        } else {
            data.to_string()
        }
    }

    /// 对应 BeautifulSoup.endData()：把累积的 current_data 落成 Text 节点。
    fn end_data(&mut self) {
        if self.data.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.data);
        let data = self.collapse_whitespace(&raw);
        let id = self.push_node(SNode::Text(data));
        self.append_node(id);
    }

    /// 对应 endData(Comment/ProcessingInstruction/...)：先 flush 文本，再把特殊数据落成节点。
    fn emit_special(&mut self, data: String, make: fn(String) -> SNode) {
        self.end_data();
        let mut value = data;
        if self.preserve.is_empty() && value.chars().all(is_ascii_html_space) {
            value = if value.contains('\n') {
                "\n".to_string()
            } else {
                " ".to_string()
            };
        }
        let id = self.push_node(make(value));
        self.append_node(id);
    }

    fn pop_tag(&mut self) {
        if let Some(id) = self.stack.pop() {
            if self.preserve.last() == Some(&id) {
                self.preserve.pop();
            }
        }
    }

    fn pop_to_tag(&mut self, name: &str) {
        if name == "[document]" {
            return;
        }
        let mut i = self.stack.len() as isize - 1;
        while i >= 0 {
            let has_open = self
                .stack
                .iter()
                .any(|&id| matches!(&self.soup.nodes[id], SNode::Element { name: n, .. } if n == name));
            if !has_open {
                break;
            }
            let id = self.stack[i as usize];
            let matched =
                matches!(&self.soup.nodes[id], SNode::Element { name: n, .. } if n == name);
            if matched {
                self.pop_tag();
                break;
            }
            self.pop_tag();
            i -= 1;
        }
    }

    fn handle_end_tag(&mut self, name: &str, check_already_closed: bool) {
        if check_already_closed {
            if let Some(pos) = self.already_closed.iter().position(|n| n == name) {
                self.already_closed.remove(pos);
                return;
            }
        }
        self.end_data();
        self.pop_to_tag(name);
    }

    fn handle_start_tag(
        &mut self,
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
        handle_empty: bool,
    ) {
        self.end_data();
        let can_empty = EMPTY_ELEMENT_TAGS.contains(&name.as_str());
        let id = self.push_node(SNode::Element {
            name: name.clone(),
            attrs,
            children: Vec::new(),
            can_empty,
        });
        self.append_node(id);
        self.stack.push(id);
        if name == "pre" || name == "textarea" {
            self.preserve.push(id);
        }
        if !self_closing
            && (name == "textarea" || name == "title" || name == "script" || name == "style")
        {
            let escapable = name == "textarea" || name == "title";
            self.raw = Some((name.clone(), escapable));
        }
        if can_empty && handle_empty {
            self.handle_end_tag(&name, false);
            self.already_closed.push(name);
        }
    }

    fn append_data(&mut self, text: &str) {
        self.data.push_str(text);
    }

    fn parse(mut self, input: &str) -> Soup {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        while i < len {
            if let Some((tag, escapable)) = self.raw.clone() {
                if let Some(close) = find_raw_close_bs(input, i, &tag) {
                    let chunk = &input[i..close];
                    let decoded = if escapable {
                        html_unescape(chunk)
                    } else {
                        chunk.to_string()
                    };
                    self.append_data(&decoded);
                    self.raw = None;
                    if let Some((name, end)) = parse_bs_end_tag(input, close) {
                        self.handle_end_tag(&name, true);
                        i = end;
                    } else {
                        i = len;
                    }
                } else {
                    let chunk = &input[i..];
                    let decoded = if escapable {
                        html_unescape(chunk)
                    } else {
                        chunk.to_string()
                    };
                    self.append_data(&decoded);
                    i = len;
                }
                continue;
            }
            if bytes[i] != b'<' {
                let start = i;
                while i < len && bytes[i] != b'<' {
                    i += 1;
                }
                let decoded = html_unescape(&input[start..i]);
                self.append_data(&decoded);
                continue;
            }
            let rest = &input[i..];
            if rest.starts_with("<!--") {
                let data_start = i + 4;
                if let Some(pos) = input[data_start..].find("-->") {
                    let data = input[data_start..data_start + pos].to_string();
                    self.emit_special(data, SNode::Comment);
                    i = data_start + pos + 3;
                } else {
                    let data = input[data_start..].to_string();
                    self.emit_special(data, SNode::Comment);
                    i = len;
                }
                continue;
            }
            if rest.starts_with("<?") {
                let data_start = i + 2;
                let Some(pos) = input[data_start..].find('>') else {
                    i = len;
                    continue;
                };
                let data = input[data_start..data_start + pos].to_string();
                self.emit_special(data, SNode::Pi);
                i = data_start + pos + 1;
                continue;
            }
            if rest.starts_with("<!") {
                let data_start = i + 2;
                let Some(pos) = input[data_start..].find('>') else {
                    i = len;
                    continue;
                };
                let raw_decl = &input[data_start..data_start + pos];
                if raw_decl.to_uppercase().starts_with("DOCTYPE ") {
                    let data = raw_decl["DOCTYPE ".len()..].to_string();
                    self.emit_special(data, SNode::Doctype);
                } else if raw_decl.to_uppercase().starts_with("CDATA[") {
                    let data = raw_decl["CDATA[".len()..].to_string();
                    self.emit_special(data, SNode::CData);
                }
                i = data_start + pos + 1;
                continue;
            }
            if rest.starts_with("</") && i + 2 < len && bytes[i + 2].is_ascii_alphabetic() {
                if let Some((name, end)) = parse_bs_end_tag(input, i) {
                    self.handle_end_tag(&name, true);
                    i = end;
                    continue;
                }
            }
            if i + 1 < len && bytes[i + 1].is_ascii_alphabetic() {
                if let Some(st) = parse_bs_start_tag(input, i) {
                    if st.self_closing {
                        self.handle_start_tag(st.name.clone(), st.attrs, true, false);
                        self.handle_end_tag(&st.name, true);
                    } else {
                        self.handle_start_tag(st.name, st.attrs, false, true);
                    }
                    i = st.end;
                    continue;
                }
            }
            self.append_data("<");
            i += 1;
        }
        if self.raw.is_some() {
            self.raw = None;
        }
        self.end_data();
        self.soup
    }
}

impl Soup {
    pub fn parse(input: &str) -> Soup {
        SoupParser::new().parse(input)
    }

    /// 对应 `for img in soup.find_all('img')` 的 src 重写。
    pub fn rewrite_images(&mut self, image_map: &HashMap<String, String>) {
        let mut stack: Vec<usize> = self.roots.clone();
        while let Some(id) = stack.pop() {
            match &mut self.nodes[id] {
                SNode::Element {
                    name,
                    attrs,
                    children,
                    ..
                } => {
                    if name == "img" {
                        let mut src_opt: Option<String> = None;
                        for (key, value) in attrs.iter() {
                            if key == "src" {
                                src_opt = Some(value.clone());
                                break;
                            }
                        }
                        if let Some(src) = src_opt {
                            if !src.is_empty() {
                                let decoded = python_unquote(&src);
                                let filename = windows_basename(&decoded);
                                let mapped = image_map
                                    .get(&decoded)
                                    .or_else(|| image_map.get(&filename));
                                if let Some(local) = mapped {
                                    if let Some((_, value)) =
                                        attrs.iter_mut().find(|(key, _)| key == "src")
                                    {
                                        *value = local.clone();
                                    }
                                }
                            }
                        }
                    }
                    stack.extend(children.iter().copied());
                }
                _ => {}
            }
        }
    }

    /// 对应 `clean_html_content`：删除危险/无用标签、注释与 input，保留兄弟文本。
    pub fn clean(&mut self) {
        let roots = std::mem::take(&mut self.roots);
        let mut kept_roots = Vec::new();
        for id in roots {
            if self.clean_node(id) {
                kept_roots.push(id);
            }
        }
        self.roots = kept_roots;
    }

    fn clean_node(&mut self, id: usize) -> bool {
        let children = match &self.nodes[id] {
            SNode::Comment(_) => return false,
            SNode::Element { name, children, .. } => {
                if REMOVE_TAGS.contains(&name.as_str()) {
                    return false;
                }
                children.clone()
            }
            _ => return true,
        };
        let mut kept = Vec::new();
        for cid in children {
            if self.clean_node(cid) {
                kept.push(cid);
            }
        }
        if let SNode::Element { children, .. } = &mut self.nodes[id] {
            *children = kept;
        }
        true
    }

    fn find_body(&self) -> Option<usize> {
        fn walk(soup: &Soup, id: usize) -> Option<usize> {
            if let SNode::Element { name, children, .. } = &soup.nodes[id] {
                if name == "body" {
                    return Some(id);
                }
                for cid in children {
                    if let Some(found) = walk(soup, *cid) {
                        return Some(found);
                    }
                }
            }
            None
        }
        for root in &self.roots {
            if let Some(found) = walk(self, *root) {
                return Some(found);
            }
        }
        None
    }

    /// 对应 `body = soup.find('body'); "".join(str(x) for x in body.contents)`，
    /// 找不到 body 时回退为整个 soup 的序列化。
    pub fn body_inner_html(&self) -> String {
        if let Some(body_id) = self.find_body() {
            if let SNode::Element { children, .. } = &self.nodes[body_id] {
                let mut out = String::new();
                for cid in children {
                    // Python: `"".join(str(x) for x in body.contents)`。
                    // Tag 走 `__str__` 完整序列化；NavigableString 子类（Text/PI/CDATA 等）
                    // 的 `str()` 直接返回原始 data，不带包裹或转义。
                    match &self.nodes[*cid] {
                        SNode::Element { .. } => self.serialize_node(*cid, &mut out),
                        SNode::Text(data)
                        | SNode::Comment(data)
                        | SNode::Pi(data)
                        | SNode::CData(data)
                        | SNode::Doctype(data) => out.push_str(data),
                    }
                }
                return out;
            }
        }
        let mut out = String::new();
        for id in &self.roots {
            self.serialize_node(*id, &mut out);
        }
        out
    }

    fn serialize_node(&self, id: usize, out: &mut String) {
        match &self.nodes[id] {
            SNode::Element {
                name,
                attrs,
                children,
                can_empty,
            } => {
                out.push('<');
                out.push_str(name);
                let mut sorted: Vec<&(String, String)> = attrs.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                for (key, value) in sorted {
                    out.push(' ');
                    out.push_str(key);
                    out.push('=');
                    let escaped = substitute_xml(value);
                    if escaped.contains('"') {
                        if escaped.contains('\'') {
                            out.push('"');
                            out.push_str(&escaped.replace('"', "&quot;"));
                            out.push('"');
                        } else {
                            out.push('\'');
                            out.push_str(&escaped);
                            out.push('\'');
                        }
                    } else {
                        out.push('"');
                        out.push_str(&escaped);
                        out.push('"');
                    }
                }
                if *can_empty && children.is_empty() {
                    out.push_str("/>");
                    return;
                }
                out.push('>');
                for cid in children {
                    self.serialize_node(*cid, out);
                }
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
            SNode::Text(text) => out.push_str(&substitute_xml(text)),
            SNode::Comment(data) => {
                out.push_str("<!--");
                out.push_str(data);
                out.push_str("-->");
            }
            SNode::Pi(data) => {
                out.push_str("<?");
                out.push_str(data);
                out.push('>');
            }
            SNode::CData(data) => {
                out.push_str("<![CDATA[");
                out.push_str(data);
                out.push_str("]]>");
            }
            SNode::Doctype(data) => {
                out.push_str("<!DOCTYPE ");
                out.push_str(data);
                out.push_str(">\n");
            }
        }
    }
}

fn substitute_xml(text: &str) -> String {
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

/// 完整章节 HTML 处理：lxml 中间串 -> bs4 -> 图片改写 -> 清理 -> body inner HTML。
pub fn process_chapter_html(
    raw_content: &[u8],
    image_map: &HashMap<String, String>,
) -> String {
    let doc = crate::html::parse_html_bytes(raw_content);
    let intermediate = doc.epub_body_intermediate();
    let mut soup = Soup::parse(&intermediate);
    soup.rewrite_images(image_map);
    soup.clean();
    soup.body_inner_html()
}
