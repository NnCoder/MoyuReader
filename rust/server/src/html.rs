//! libxml2 HTML 解析与 lxml pretty XML 序列化的等价实现。
//!
//! EPUB 章节先经过 ebooklib 的 `EpubHtml.get_content()`：libxml2 HTML 解析成树，
//! 只保留原 `<body>` 的子节点，再以 XML `pretty_print=True` 输出。章节处理与
//! EPUB3 nav 目录解析都依赖这里的 DOM。

use crate::html_entities::lookup_named_entity;

const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "basefont", "br", "col", "frame", "hr", "img", "input", "isindex", "link",
    "meta", "param",
];

const HEAD_ALLOWED: &[&str] = &[
    "title", "meta", "link", "style", "script", "base", "basefont", "noscript", "template",
];

/// 会隐式关闭已打开 `<p>` 的开始标签（libxml2 HTML4 规则）。
const P_CLOSERS: &[&str] = &[
    "address", "blockquote", "center", "dir", "div", "dl", "fieldset", "form", "h1", "h2", "h3",
    "h4", "h5", "h6", "hr", "isindex", "menu", "ol", "p", "pre", "table", "ul", "li", "dd", "dt",
    "listing", "xmp",
];

#[derive(Debug, Clone)]
pub enum LKind {
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
        text: String,
        /// `(子节点 id, tail 文本)`，与 lxml 的 text/tail 模型一致。
        children: Vec<(usize, String)>,
    },
    Comment(String),
    Pi { target: String, data: String },
}

#[derive(Debug, Clone)]
pub struct LDoc {
    pub nodes: Vec<LKind>,
    pub root: usize,
}

impl LDoc {
    fn new_element(&mut self, tag: &str, attrs: Vec<(String, String)>) -> usize {
        self.nodes.push(LKind::Element {
            tag: tag.to_string(),
            attrs,
            text: String::new(),
            children: Vec::new(),
        });
        self.nodes.len() - 1
    }

    fn new_comment(&mut self, data: String) -> usize {
        self.nodes.push(LKind::Comment(data));
        self.nodes.len() - 1
    }

    fn new_pi(&mut self, target: String, data: String) -> usize {
        self.nodes.push(LKind::Pi { target, data });
        self.nodes.len() - 1
    }

    fn append_child_node(&mut self, parent: usize, child: usize) {
        if let LKind::Element { children, .. } = &mut self.nodes[parent] {
            children.push((child, String::new()));
        }
    }

    fn append_text(&mut self, parent: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        if let LKind::Element {
            text: elem_text,
            children,
            ..
        } = &mut self.nodes[parent]
        {
            if let Some((_, tail)) = children.last_mut() {
                tail.push_str(text);
            } else {
                elem_text.push_str(text);
            }
        }
    }

    pub fn tag(&self, id: usize) -> Option<&str> {
        match &self.nodes[id] {
            LKind::Element { tag, .. } => Some(tag.as_str()),
            _ => None,
        }
    }

    pub fn attr(&self, id: usize, name: &str) -> Option<&str> {
        match &self.nodes[id] {
            LKind::Element { attrs, .. } => attrs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str()),
            _ => None,
        }
    }

    /// 所有直接子节点（元素、注释、PI）的 id，按文档顺序。对应 lxml `element[i]`。
    pub fn child_nodes(&self, id: usize) -> Vec<usize> {
        match &self.nodes[id] {
            LKind::Element { children, .. } => children.iter().map(|(cid, _)| *cid).collect(),
            _ => Vec::new(),
        }
    }

    /// 直接子元素中指定标签的元素 id 列表。对应 lxml `element.findall(tag)`。
    pub fn child_elements(&self, id: usize, tag: &str) -> Vec<usize> {
        match &self.nodes[id] {
            LKind::Element { children, .. } => children
                .iter()
                .filter_map(|(cid, _)| match &self.nodes[*cid] {
                    LKind::Element { tag: child_tag, .. } if child_tag == tag => Some(*cid),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn find_direct(&self, id: usize, tag: &str) -> Option<usize> {
        self.child_elements(id, tag).into_iter().next()
    }

    /// 第一个直接子节点（含注释/PI），对应 lxml `element[0]`。
    pub fn first_child_node(&self, id: usize) -> Option<usize> {
        match &self.nodes[id] {
            LKind::Element { children, .. } => children.first().map(|(cid, _)| *cid),
            _ => None,
        }
    }

    /// lxml `text_content()`（XPath string value）：元素自身文本 + 后代元素文本 + 各层 tail。
    pub fn text_content(&self, id: usize) -> Result<String, String> {
        match &self.nodes[id] {
            LKind::Element { .. } => {
                let mut out = String::new();
                self.collect_text(id, &mut out);
                Ok(out)
            }
            LKind::Comment(_) => {
                Err("Input object is not an XML element: HtmlComment".to_string())
            }
            LKind::Pi { .. } => Err("Input object is not an XML element: HtmlProcessingInstruction"
                .to_string()),
        }
    }

    fn collect_text(&self, id: usize, out: &mut String) {
        if let LKind::Element {
            text, children, ..
        } = &self.nodes[id]
        {
            out.push_str(text);
            for (cid, tail) in children {
                if matches!(&self.nodes[*cid], LKind::Element { .. }) {
                    self.collect_text(*cid, out);
                }
                out.push_str(tail);
            }
        }
    }

    /// 查找文档中第一个标签为 `tag`、且任意属性值等于 `attr_value` 的元素（`//tag[@*='...']`）。
    pub fn find_by_tag_and_any_attr(&self, tag: &str, attr_value: &str) -> Option<usize> {
        fn walk(
            doc: &LDoc,
            id: usize,
            tag: &str,
            attr_value: &str,
            found: &mut Option<usize>,
        ) {
            if found.is_some() {
                return;
            }
            if let LKind::Element {
                tag: node_tag,
                attrs,
                children,
                ..
            } = &doc.nodes[id]
            {
                if node_tag == tag && attrs.iter().any(|(_, v)| v == attr_value) {
                    *found = Some(id);
                    return;
                }
                for (cid, _) in children {
                    walk(doc, *cid, tag, attr_value, found);
                }
            }
        }
        let mut found = None;
        for cid in self.child_nodes(self.root) {
            walk(self, cid, tag, attr_value, &mut found);
            if found.is_some() {
                break;
            }
        }
        found
    }

    fn find_body_id(&self) -> Option<usize> {
        fn walk(doc: &LDoc, id: usize) -> Option<usize> {
            if let LKind::Element {
                tag, children, ..
            } = &doc.nodes[id]
            {
                if tag == "body" {
                    return Some(id);
                }
                for (cid, _) in children {
                    if let Some(found) = walk(doc, *cid) {
                        return Some(found);
                    }
                }
            }
            None
        }
        for cid in self.child_nodes(self.root) {
            if let Some(found) = walk(self, cid) {
                return Some(found);
            }
        }
        None
    }

    /// 复刻 `EpubHtml.get_content()`：只取原 `<body>` 的子节点（丢弃 body.text），
    /// 以 lxml `pretty_print=True` 的 XML 形式序列化为一个 `<body>` 片段。
    pub fn epub_body_intermediate(&self) -> String {
        let Some(body_id) = self.find_body_id() else {
            return "<body/>".to_string();
        };
        let children = match &self.nodes[body_id] {
            LKind::Element { children, .. } => children.clone(),
            _ => return "<body/>".to_string(),
        };
        if children.is_empty() {
            return "<body/>".to_string();
        }
        let mixed = children.iter().any(|(_, tail)| !tail.is_empty());
        let mut out = String::from("<body>");
        if mixed {
            for (cid, tail) in &children {
                self.serialize_node(*cid, false, 2, &mut out);
                out.push_str(&escape_xml_text(tail));
            }
            out.push_str("</body>");
        } else {
            for (cid, _) in &children {
                out.push('\n');
                out.push_str(&indent(2));
                self.serialize_node(*cid, true, 2, &mut out);
            }
            out.push('\n');
            out.push_str(&indent(1));
            out.push_str("</body>");
        }
        out
    }

    fn serialize_node(&self, id: usize, format: bool, depth: usize, out: &mut String) {
        match &self.nodes[id] {
            LKind::Element {
                tag,
                attrs,
                text,
                children,
            } => {
                out.push('<');
                out.push_str(tag);
                for (key, value) in attrs {
                    out.push(' ');
                    out.push_str(key);
                    out.push_str("=\"");
                    out.push_str(&escape_xml_attr(value));
                    out.push('"');
                }
                if children.is_empty() && text.is_empty() {
                    out.push_str("/>");
                    return;
                }
                out.push('>');
                let mixed = !text.is_empty()
                    || children.iter().any(|(_, tail)| !tail.is_empty());
                if mixed {
                    out.push_str(&escape_xml_text(text));
                    for (cid, tail) in children {
                        self.serialize_node(*cid, false, depth + 1, out);
                        out.push_str(&escape_xml_text(tail));
                    }
                } else if format {
                    for (cid, _) in children {
                        out.push('\n');
                        out.push_str(&indent(depth + 1));
                        self.serialize_node(*cid, true, depth + 1, out);
                    }
                    out.push('\n');
                    out.push_str(&indent(depth));
                } else {
                    for (cid, _) in children {
                        self.serialize_node(*cid, false, depth + 1, out);
                    }
                }
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
            LKind::Comment(data) => {
                out.push_str("<!--");
                out.push_str(data);
                out.push_str("-->");
            }
            LKind::Pi { target, data } => {
                out.push_str("<?");
                out.push_str(target);
                if !data.is_empty() {
                    out.push(' ');
                    out.push_str(data);
                }
                out.push_str("?>");
            }
        }
    }
}

fn indent(depth: usize) -> String {
    "  ".repeat(depth)
}

fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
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
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_html_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn is_xml_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(cp, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

fn ascii_lowercase(text: &str) -> String {
    text.chars()
        .map(|ch| ch.to_ascii_lowercase())
        .collect::<String>()
}

/// 解码 HTML 文本/属性中的实体（libxml2 HTML 规则：命名实体必须带分号且只认 HTML4+apos；
/// 数字引用分号可选，非法 XML 字符丢弃）。
pub fn decode_entities(text: &str) -> String {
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
        // 数字字符引用
        if i + 1 < len && bytes[i + 1] == b'#' {
            let mut j = i + 2;
            let mut hex = false;
            if j < len && (bytes[j] == b'x' || bytes[j] == b'X') {
                hex = true;
                j += 1;
            }
            let digits_start = j;
            if hex {
                while j < len && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                }
            } else {
                while j < len && bytes[j].is_ascii_digit() {
                    j += 1;
                }
            }
            if j == digits_start {
                if j < len && bytes[j] == b';' {
                    // `&#;` / `&#x;`：libxml2 输出空
                    i = j + 1;
                } else {
                    out.push('&');
                    i += 1;
                }
                continue;
            }
            let digits = &text[digits_start..j];
            let value = u32::from_str_radix(digits, if hex { 16 } else { 10 }).ok();
            if j < len && bytes[j] == b';' {
                j += 1;
            }
            i = j;
            if let Some(cp) = value {
                if let Some(ch) = char::from_u32(cp) {
                    if is_xml_char(ch) {
                        out.push(ch);
                    }
                }
            }
            continue;
        }
        // 命名实体：&name;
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

struct StartTag {
    name: String,
    attrs: Vec<(String, String)>,
    self_closing: bool,
    end: usize,
}

fn parse_start_tag(input: &str, start: usize) -> Option<StartTag> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if start + 1 >= len || !bytes[start + 1].is_ascii_alphabetic() {
        return None;
    }
    let mut i = start + 1;
    let name_start = i;
    while i < len && !is_html_space(bytes[i]) && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let name = ascii_lowercase(&input[name_start..i]);
    let mut attrs: Vec<(String, String)> = Vec::new();
    let mut self_closing = false;
    loop {
        while i < len && is_html_space(bytes[i]) {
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
        let first = bytes[i];
        if !(first.is_ascii_alphabetic() || first == b'_' || first == b':' || first == b'.') {
            // libxml2 跳过非法属性名 token（如 `"weird"`、`=x`），不产生属性
            while i < len && !is_html_space(bytes[i]) && bytes[i] != b'>' && bytes[i] != b'/' {
                i += 1;
            }
            continue;
        }
        let attr_start = i;
        while i < len
            && !is_html_space(bytes[i])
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
        while i < len && is_html_space(bytes[i]) {
            i += 1;
        }
        let mut value = String::new();
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && is_html_space(bytes[i]) {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                value = decode_entities(&input[value_start..i]);
                if i < len {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < len && !is_html_space(bytes[i]) && bytes[i] != b'>' {
                    i += 1;
                }
                value = decode_entities(&input[value_start..i]);
            }
        }
        // libxml2：重复属性先出现者胜
        if !attrs.iter().any(|(key, _)| key == &attr_name) {
            attrs.push((attr_name, value));
        }
    }
    Some(StartTag {
        name,
        attrs,
        self_closing,
        end: i,
    })
}

fn parse_end_tag(input: &str, start: usize) -> Option<(String, usize)> {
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
    while i < len && !is_html_space(bytes[i]) && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let name = ascii_lowercase(&input[name_start..i]);
    match input[i..].find('>') {
        Some(pos) => Some((name, i + pos + 1)),
        None => Some((name, len)),
    }
}

fn find_raw_close(input: &str, from: usize, tag: &str) -> Option<usize> {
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
                    || is_html_space(bytes[after])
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

struct LParser {
    doc: LDoc,
    stack: Vec<usize>,
    body_started: bool,
    pending_raw: Option<String>,
}

impl LParser {
    fn new() -> Self {
        let mut nodes = Vec::new();
        nodes.push(LKind::Element {
            tag: "html".to_string(),
            attrs: Vec::new(),
            text: String::new(),
            children: Vec::new(),
        });
        LParser {
            doc: LDoc { nodes, root: 0 },
            stack: vec![0],
            body_started: false,
            pending_raw: None,
        }
    }

    fn tag_of(&self, id: usize) -> &str {
        self.doc.tag(id).unwrap_or("")
    }

    fn stack_has_tag(&self, tag: &str) -> bool {
        self.stack.iter().any(|&id| self.tag_of(id) == tag)
    }

    fn start_head(&mut self) {
        self.stack.truncate(1);
        let head = self.doc.new_element("head", Vec::new());
        self.doc.append_child_node(self.doc.root, head);
        self.stack.push(head);
    }

    fn start_body(&mut self) {
        self.stack.truncate(1);
        let body = self.doc.new_element("body", Vec::new());
        self.doc.append_child_node(self.doc.root, body);
        self.stack.push(body);
        self.body_started = true;
    }

    fn apply_auto_close(&mut self, tag: &str) {
        if P_CLOSERS.contains(&tag) {
            if let Some(idx) = self
                .stack
                .iter()
                .rposition(|&id| self.tag_of(id) == "p")
            {
                self.stack.truncate(idx);
            }
        }
        if tag == "a" {
            if let Some(idx) = self
                .stack
                .iter()
                .rposition(|&id| self.tag_of(id) == "a")
            {
                self.stack.truncate(idx);
            }
        }
        if tag == "li" {
            for idx in (1..self.stack.len()).rev() {
                let t = self.tag_of(self.stack[idx]).to_string();
                if t == "li" {
                    self.stack.truncate(idx);
                    break;
                }
                if matches!(t.as_str(), "ul" | "ol" | "menu" | "dir") {
                    break;
                }
            }
        }
        if tag == "dt" || tag == "dd" {
            for idx in (1..self.stack.len()).rev() {
                let t = self.tag_of(self.stack[idx]).to_string();
                if t == "dt" || t == "dd" {
                    self.stack.truncate(idx);
                    break;
                }
                if matches!(t.as_str(), "dl" | "table" | "body") {
                    break;
                }
            }
        }
        if tag == "option" {
            for idx in (1..self.stack.len()).rev() {
                let t = self.tag_of(self.stack[idx]).to_string();
                if t == "option" {
                    self.stack.truncate(idx);
                    break;
                }
                if matches!(t.as_str(), "select" | "optgroup" | "body") {
                    break;
                }
            }
        }
        if tag == "optgroup" {
            for idx in (1..self.stack.len()).rev() {
                let t = self.tag_of(self.stack[idx]).to_string();
                if t == "optgroup" {
                    self.stack.truncate(idx);
                    break;
                }
                if matches!(t.as_str(), "select" | "body") {
                    break;
                }
            }
        }
        let is_table_tag = matches!(
            tag,
            "tr" | "td" | "th" | "thead" | "tbody" | "tfoot"
        );
        if is_table_tag {
            let mut cut: Option<usize> = None;
            for idx in (1..self.stack.len()).rev() {
                let t = self.tag_of(self.stack[idx]).to_string();
                if t == "table" || t == "body" {
                    break;
                }
                let relevant = match tag {
                    "tr" => matches!(t.as_str(), "tr" | "td" | "th"),
                    "td" | "th" => matches!(t.as_str(), "td" | "th"),
                    _ => matches!(t.as_str(), "thead" | "tbody" | "tfoot" | "tr" | "td" | "th"),
                };
                if relevant {
                    cut = Some(idx);
                }
            }
            if let Some(idx) = cut {
                self.stack.truncate(idx);
            }
        }
    }

    fn handle_start_tag(&mut self, tag: &str, attrs: Vec<(String, String)>, self_closing: bool) {
        let current = *self.stack.last().unwrap_or(&self.doc.root);
        match tag {
            "html" => return,
            "head" => {
                if !self.body_started {
                    self.start_head();
                }
                return;
            }
            "body" => {
                if self.stack_has_tag("body") {
                    return;
                }
                self.start_body();
                return;
            }
            _ => {}
        }

        // 在 head 中出现非 head 标签：libxml2 关闭 head 并把内容移入 body
        if let Some(head_idx) = self.stack.iter().position(|&id| self.tag_of(id) == "head") {
            if !HEAD_ALLOWED.contains(&tag) {
                self.stack.truncate(head_idx);
            }
        }

        if self.stack.len() == 1 {
            if HEAD_ALLOWED.contains(&tag) && !self.body_started {
                self.start_head();
            } else {
                self.start_body();
            }
        }

        self.apply_auto_close(tag);
        let eid = self.doc.new_element(tag, attrs);
        let parent = *self.stack.last().unwrap_or(&self.doc.root);
        let _ = current;
        self.doc.append_child_node(parent, eid);
        let is_void = VOID_ELEMENTS.contains(&tag);
        if !is_void && !self_closing {
            self.stack.push(eid);
            if tag == "script" || tag == "style" {
                self.pending_raw = Some(tag.to_string());
            }
        }
    }

    fn handle_end_tag(&mut self, name: &str) {
        if name == "html" {
            self.stack.truncate(1);
            return;
        }
        if let Some(idx) = (1..self.stack.len())
            .rev()
            .find(|&idx| self.tag_of(self.stack[idx]) == name)
        {
            self.stack.truncate(idx);
        }
    }

    fn current(&self) -> usize {
        *self.stack.last().unwrap_or(&self.doc.root)
    }

    fn parse(mut self, input: &str) -> LDoc {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        while i < len {
            if let Some(raw_tag) = self.pending_raw.take() {
                if let Some(close) = find_raw_close(input, i, &raw_tag) {
                    let parent = self.current();
                    self.doc.append_text(parent, &input[i..close]);
                    if let Some((name, end)) = parse_end_tag(input, close) {
                        self.handle_end_tag(&name);
                        i = end;
                    } else {
                        i = len;
                    }
                } else {
                    let parent = self.current();
                    self.doc.append_text(parent, &input[i..]);
                    i = len;
                }
                continue;
            }
            if bytes[i] != b'<' {
                let start = i;
                while i < len && bytes[i] != b'<' {
                    i += 1;
                }
                let mut decoded = decode_entities(&input[start..i]);
                let is_html_ws = |ch: char| {
                    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c')
                };
                // libxml2 在 head 中遇到非空白文本时会关闭 head，把内容移到 body。
                if !self.body_started
                    && !decoded.chars().all(is_html_ws)
                    && self.tag_of(self.current()) == "head"
                {
                    if let Some(head_idx) = self
                        .stack
                        .iter()
                        .position(|&id| self.tag_of(id) == "head")
                    {
                        self.stack.truncate(head_idx);
                        decoded = decoded.trim_start_matches(is_html_ws).to_string();
                    }
                }
                if self.stack.len() == 1 {
                    let is_html_ws = |ch: char| {
                        matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c')
                    };
                    if decoded.chars().all(is_html_ws) {
                        // 文档开头的空白不生成隐式 body/段落
                        continue;
                    }
                    if !self.body_started {
                        let trimmed = decoded.trim_start_matches(is_html_ws).to_string();
                        decoded = trimmed;
                        // libxml2 将隐式 body 开头的裸文本包进隐式 <p>
                        self.start_body();
                        let p = self.doc.new_element("p", Vec::new());
                        let body = *self.stack.last().unwrap();
                        self.doc.append_child_node(body, p);
                        self.stack.push(p);
                    }
                }
                let parent = self.current();
                self.doc.append_text(parent, &decoded);
                continue;
            }
            // starts with '<'
            let rest = &input[i..];
            if rest.starts_with("<!--") {
                let data_start = i + 4;
                if let Some(pos) = input[data_start..].find("-->") {
                    let data = input[data_start..data_start + pos].to_string();
                    let parent = self.current();
                    let cid = self.doc.new_comment(data);
                    self.doc.append_child_node(parent, cid);
                    i = data_start + pos + 3;
                } else {
                    let data = input[data_start..].to_string();
                    let parent = self.current();
                    let cid = self.doc.new_comment(data);
                    self.doc.append_child_node(parent, cid);
                    i = len;
                }
                continue;
            }
            if rest.starts_with("<?") {
                let content_start = i + 2;
                let Some(pos) = input[content_start..].find('>') else {
                    i = len;
                    continue;
                };
                let raw = &input[content_start..content_start + pos];
                let mut target_end = 0usize;
                for (idx, ch) in raw.char_indices() {
                    if ch.is_whitespace() || ch == '?' {
                        break;
                    }
                    target_end = idx + ch.len_utf8();
                }
                let target = raw[..target_end].to_string();
                let data = raw[target_end..]
                    .trim_start_matches(|ch: char| ch.is_whitespace())
                    .to_string();
                let parent = self.current();
                let pid = self.doc.new_pi(target, data);
                self.doc.append_child_node(parent, pid);
                i = content_start + pos + 1;
                continue;
            }
            if rest.starts_with("<!") {
                let start2 = i + 2;
                match input[start2..].find('>') {
                    Some(pos) => i = start2 + pos + 1,
                    None => i = len,
                }
                continue;
            }
            if rest.starts_with("</") {
                if let Some((name, end)) = parse_end_tag(input, i) {
                    self.handle_end_tag(&name);
                    i = end;
                    continue;
                }
            } else if let Some(st) = parse_start_tag(input, i) {
                self.handle_start_tag(&st.name, st.attrs, st.self_closing);
                i = st.end;
                continue;
            }
            // 不是有效标签的 '<' 按普通文本处理
            let parent = self.current();
            self.doc.append_text(parent, "<");
            i += 1;
        }
        self.doc
    }
}

pub fn parse_html(input: &str) -> LDoc {
    LParser::new().parse(input)
}

pub fn parse_html_bytes(bytes: &[u8]) -> LDoc {
    let text = String::from_utf8_lossy(bytes);
    let text = text.as_ref().strip_prefix('\u{feff}').unwrap_or(text.as_ref());
    parse_html(text)
}
