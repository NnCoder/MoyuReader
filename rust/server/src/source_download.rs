//! 把远程书源中的一本书下载成本地书籍目录（对应 source_download.py）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::book::{self, BookMetadata, BookSummary, TocEntry};
use crate::book_source::{
    field, headers_of, normalize_link_text, root_of, source_now_iso, squash, BookSource, Fetcher,
    RemoteBook, SourceError, MAX_PAGE_BYTES,
};
use crate::html::{parse_html, LDoc, LKind};
use crate::source_rules::{
    apply_rule, node_html, py_truthy, value_text, RVal,
};
use crate::store::{self, NewBook, NewChapter};

pub const MAX_CHAPTERS: usize = 3000;
pub const MAX_TOC_PAGES: usize = 30;
pub const MAX_CONTENT_PAGES: usize = 10;

const DANGEROUS_TAGS: [&str; 26] = [
    "script", "style", "iframe", "frame", "frameset", "object", "embed", "applet", "form",
    "button", "input", "select", "textarea", "option", "nav", "img", "picture", "video", "audio",
    "source", "track", "link", "meta", "base", "svg", "math",
];

const BLOCKED_ATTRS: [&str; 6] = ["srcdoc", "formaction", "action", "srcset", "xlink:href", "style"];

// 与 lxml HTML 序列化一致的 void 元素（仅保留净化后可能出现的）
const VOID_TAGS: [&str; 10] = [
    "area", "base", "basefont", "br", "col", "frame", "hr", "img", "input", "param",
];

fn is_dangerous(tag: &str) -> bool {
    DANGEROUS_TAGS.contains(&tag)
}

fn safe_href_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(https?://|//|/|\.{0,2}/|#)").unwrap())
}

fn block_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<(p|div|br|h\d|section|article)\b").unwrap())
}

fn context_book(source: &BookSource, book: &RemoteBook) -> Value {
    let mut map = Map::new();
    map.insert("name".to_string(), Value::String(book.name.clone()));
    map.insert("author".to_string(), Value::String(book.author.clone()));
    map.insert("origin".to_string(), Value::String(source.url()));
    map.insert("intro".to_string(), Value::String(book.intro.clone()));
    Value::Object(map)
}

fn rule_get<'a>(rule: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    rule.and_then(|value| value.as_object())
        .and_then(|map| map.get(key))
}

fn new_fetcher(source: &BookSource) -> Fetcher {
    Fetcher::new(Some(headers_of(&source.raw)))
}

fn fetch_rule(
    rules: Option<&Value>,
    key: &str,
    nodes: &[RVal],
    ctx: &Value,
) -> String {
    field(rule_get(rules, key), nodes, ctx, "\n", true)
}

#[derive(Debug, Clone)]
pub struct ChapterLink {
    pub title: String,
    pub url: String,
}

fn collect_chapters(
    source: &BookSource,
    book: &RemoteBook,
    rules: Option<&Value>,
    nodes_in: &[RVal],
    ctx: &Value,
    page_url: &str,
    chapters: &mut Vec<ChapterLink>,
    seen_urls: &mut HashSet<String>,
) {
    let name_default = Value::String("text".to_string());
    let url_default = Value::String("href".to_string());
    let name_rule = match rule_get(rules, "chapterName") {
        Some(value) if py_truthy(value) => value,
        _ => &name_default,
    };
    let url_rule = match rule_get(rules, "chapterUrl") {
        Some(value) if py_truthy(value) => value,
        _ => &url_default,
    };
    let extra = match &book.extra {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    let _ = source;
    for node in nodes_in {
        let node_ctx = match node {
            RVal::Json(Value::Object(map)) => {
                let mut merged = extra.clone();
                for (key, value) in map {
                    merged.insert(key.clone(), value.clone());
                }
                RVal::Json(Value::Object(merged))
            }
            other => other.clone(),
        };
        let node_list = vec![node_ctx];
        let title = squash(&field(Some(name_rule), &node_list, ctx, "\n", true));
        let raw_url = field(Some(url_rule), &node_list, ctx, "\n", true);
        let url = normalize_link_text(&raw_url, page_url);
        if url.is_empty() || seen_urls.contains(&url) {
            continue;
        }
        seen_urls.insert(url.clone());
        let title = if title.is_empty() {
            format!("第 {} 章", chapters.len() + 1)
        } else {
            title
        };
        chapters.push(ChapterLink { title, url });
    }
}

pub fn fetch_chapters(
    source: &BookSource,
    book: &RemoteBook,
    fetcher: Option<&Fetcher>,
) -> Result<Vec<ChapterLink>, SourceError> {
    let owned;
    let fetcher = match fetcher {
        Some(fetcher) => fetcher,
        None => {
            owned = new_fetcher(source);
            &owned
        }
    };
    let mut ctx_map = Map::new();
    ctx_map.insert(
        "book".to_string(),
        context_book(source, book),
    );
    let ctx = Value::Object(ctx_map);

    let check_result = fetcher.fetch(&book.book_url, None, MAX_PAGE_BYTES)?;
    let mut resp = check_result;
    let mut root = root_of(&resp);
    let mut info_nodes = vec![root.clone()];
    if let Value::Object(map) = &book.extra {
        if !map.is_empty() {
            info_nodes.push(RVal::Json(book.extra.clone()));
        }
    }

    let book_info = source.rule_book_info();
    if let Some(init_rule) = rule_get(book_info, "init") {
        if py_truthy(init_rule) {
            let (init_values, _) = apply_rule(init_rule, &info_nodes, &ctx);
            if !init_values.is_empty() {
                let mut combined = init_values;
                combined.extend(info_nodes);
                info_nodes = combined;
            }
        }
    }

    let toc_url_raw = fetch_rule(book_info, "tocUrl", &info_nodes, &ctx);
    let toc_url = if toc_url_raw.is_empty() {
        String::new()
    } else {
        normalize_link_text(&toc_url_raw, &resp.url)
    };
    let mut toc_resp = resp.clone();
    if !toc_url.is_empty() && toc_url != resp.url {
        toc_resp = fetcher.fetch(&toc_url, None, MAX_PAGE_BYTES)?;
        root = root_of(&toc_resp);
    }

    let rules = source.rule_toc();
    let list_rule = rule_get(rules, "chapterList");
    let mut chapter_nodes = match list_rule {
        Some(rule) => apply_rule(rule, std::slice::from_ref(&root), &ctx).0,
        None => Vec::new(),
    };
    if chapter_nodes.is_empty() && resp.url != toc_resp.url {
        root = root_of(&resp);
        chapter_nodes = match list_rule {
            Some(rule) => apply_rule(rule, std::slice::from_ref(&root), &ctx).0,
            None => Vec::new(),
        };
    }
    if chapter_nodes.is_empty() {
        if let RVal::Json(Value::Array(items)) = &root {
            chapter_nodes = items.iter().cloned().map(RVal::Json).collect();
        }
    }

    let mut chapters: Vec<ChapterLink> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut seen_pages: HashSet<String> = HashSet::new();
    seen_pages.insert(toc_resp.url.clone());

    collect_chapters(
        source,
        book,
        rules,
        &chapter_nodes,
        &ctx,
        &toc_resp.url,
        &mut chapters,
        &mut seen_urls,
    );

    if let Some(next_rule) = rule_get(rules, "nextTocUrl") {
        let mut pages = 0usize;
        while py_truthy(next_rule) && pages < MAX_TOC_PAGES {
            pages += 1;
            let raw_next = field(Some(next_rule), std::slice::from_ref(&root), &ctx, "\n", true);
            let next_url = normalize_link_text(&raw_next, &toc_resp.url);
            if next_url.is_empty() || seen_pages.contains(&next_url) {
                break;
            }
            seen_pages.insert(next_url.clone());
            toc_resp = fetcher.fetch(&next_url, None, MAX_PAGE_BYTES)?;
            root = root_of(&toc_resp);
            let more = match list_rule {
                Some(rule) => apply_rule(rule, std::slice::from_ref(&root), &ctx).0,
                None => Vec::new(),
            };
            if more.is_empty() {
                break;
            }
            collect_chapters(
                source,
                book,
                rules,
                &more,
                &ctx,
                &toc_resp.url,
                &mut chapters,
                &mut seen_urls,
            );
            if chapters.len() >= MAX_CHAPTERS {
                break;
            }
        }
    }
    chapters.truncate(MAX_CHAPTERS);
    Ok(chapters)
}

// ---------------------------------------------------------------------------
// 正文清洗
// ---------------------------------------------------------------------------

struct CleanTree<'a> {
    doc: &'a LDoc,
}

impl<'a> CleanTree<'a> {
    fn serialize_children(&self, id: usize, out: &mut String) {
        if let LKind::Element { children, .. } = &self.doc.nodes[id] {
            for (child_id, tail) in children {
                self.serialize_node(*child_id, out);
                escape_text(tail, out);
            }
        }
    }

    fn serialize_node(&self, id: usize, out: &mut String) {
        match &self.doc.nodes[id] {
            LKind::Element {
                tag,
                attrs,
                text,
                children,
            } => {
                let tag_lower = tag.to_ascii_lowercase();
                if is_dangerous(&tag_lower) {
                    return;
                }
                out.push('<');
                out.push_str(&tag_lower);
                for (name, value) in clean_attrs(attrs) {
                    let quote = if value.contains('"') && !value.contains('\'') {
                        '\''
                    } else {
                        '"'
                    };
                    out.push(' ');
                    out.push_str(&name);
                    out.push('=');
                    out.push(quote);
                    escape_attr(&value, quote, out);
                    out.push(quote);
                }
                if VOID_TAGS.contains(&tag_lower.as_str()) && text.is_empty() && children.is_empty() {
                    out.push_str("/>");
                    return;
                }
                out.push('>');
                escape_text(text, out);
                for (child_id, tail) in children {
                    self.serialize_node(*child_id, out);
                    escape_text(tail, out);
                }
                out.push_str("</");
                out.push_str(&tag_lower);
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

    fn collect_text(&self, id: usize, pieces: &mut Vec<String>) {
        match &self.doc.nodes[id] {
            LKind::Element {
                tag,
                text,
                children,
                ..
            } => {
                if is_dangerous(&tag.to_ascii_lowercase()) {
                    return;
                }
                if !text.is_empty() {
                    pieces.push(text.clone());
                }
                for (child_id, tail) in children {
                    self.collect_text(*child_id, pieces);
                    if !tail.is_empty() {
                        pieces.push(tail.clone());
                    }
                }
            }
            LKind::Comment(_) | LKind::Pi { .. } => {}
        }
    }
}

fn clean_attrs(attrs: &[(String, String)]) -> Vec<(String, String)> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, String)> = Vec::new();
    for (raw_name, value) in attrs {
        let name = raw_name.to_ascii_lowercase();
        if !seen.insert(name.clone()) {
            continue;
        }
        if name.starts_with("on") || BLOCKED_ATTRS.contains(&name.as_str()) {
            continue;
        }
        if name == "href" && !safe_href_regex().is_match(value.trim()) {
            continue;
        }
        out.push((name, value.clone()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn escape_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr(value: &str, quote: char, out: &mut String) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quote == '"' => out.push_str("&quot;"),
            '\'' if quote == '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

/// 与 Python `html.escape(text, quote=True)` 一致。
fn python_html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn text_to_paragraphs(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let splitter = Regex::new(r"\n+").unwrap();
    let mut out = String::new();
    for part in splitter.split(&normalized) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push_str("<p>");
        out.push_str(&python_html_escape(part));
        out.push_str("</p>");
    }
    out
}

fn find_body(doc: &LDoc) -> Option<usize> {
    match &doc.nodes[doc.root] {
        LKind::Element { children, .. } => children.iter().find_map(|(child_id, _)| {
            match &doc.nodes[*child_id] {
                LKind::Element { tag, .. } if tag.eq_ignore_ascii_case("body") => Some(*child_id),
                _ => None,
            }
        }),
        _ => None,
    }
}

pub fn clean_content_html(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let doc = parse_html(&normalized);
    let tree = CleanTree { doc: &doc };
    let body_id = find_body(&doc).unwrap_or(doc.root);
    let mut content = String::new();
    tree.serialize_children(body_id, &mut content);
    let content = content.trim().to_string();
    if !block_regex().is_match(&content) {
        let mut pieces = Vec::new();
        tree.collect_text(doc.root, &mut pieces);
        let text = pieces.join("\n");
        return text_to_paragraphs(&text);
    }
    content
}

fn convert_content_replacement(replacement: &str) -> Option<String> {
    // 第一步与 Python 一致：把 `$1` 转成 `\1`。
    let mut staged = String::new();
    let chars: Vec<char> = replacement.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
            staged.push('\\');
            i += 1;
            while i < chars.len() && chars[i].is_ascii_digit() {
                staged.push(chars[i]);
                i += 1;
            }
        } else {
            staged.push(chars[i]);
            i += 1;
        }
    }
    // 第二步：解析 Python re.sub 模板里的反斜杠转义，并输出 Rust regex 模板。
    let chars: Vec<char> = staged.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            if i + 1 >= chars.len() {
                return None;
            }
            let next = chars[i + 1];
            if next.is_ascii_digit() {
                out.push_str("${");
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    out.push(chars[i]);
                    i += 1;
                }
                out.push('}');
                continue;
            }
            match next {
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'f' => out.push('\u{0c}'),
                'v' => out.push('\u{0b}'),
                'a' => out.push('\u{07}'),
                'b' => out.push('\u{08}'),
                c if c.is_ascii_alphabetic() => return None,
                c => {
                    out.push('\\');
                    out.push(c);
                }
            }
            i += 2;
            continue;
        }
        if ch == '$' {
            out.push_str("$$");
        } else {
            out.push(ch);
        }
        i += 1;
    }
    Some(out)
}

fn apply_content_regex(raw: &str, rule: Option<&Value>) -> String {
    let Some(Value::String(rule)) = rule else {
        return raw.to_string();
    };
    let trimmed = rule.trim();
    let re = Regex::new(r"(?s)^##(.+?)(?:##(.*))?$").unwrap();
    let Some(caps) = re.captures(trimmed) else {
        return raw.to_string();
    };
    let pattern = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let replacement = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let Some(rust_replacement) = convert_content_replacement(replacement) else {
        return raw.to_string();
    };
    match Regex::new(pattern) {
        Ok(compiled) => compiled
            .replace_all(raw, rust_replacement.as_str())
            .into_owned(),
        Err(_) => raw.to_string(),
    }
}

pub fn fetch_content(
    source: &BookSource,
    url: &str,
    fetcher: Option<&Fetcher>,
    book: Option<&RemoteBook>,
) -> Result<String, SourceError> {
    let owned;
    let fetcher = match fetcher {
        Some(fetcher) => fetcher,
        None => {
            owned = new_fetcher(source);
            &owned
        }
    };
    let mut ctx_map = Map::new();
    ctx_map.insert(
        "book".to_string(),
        match book {
            Some(book) => context_book(source, book),
            None => Value::Object(Map::new()),
        },
    );
    let ctx = Value::Object(ctx_map);
    let rules = source.rule_content();
    let content_rule = rule_get(rules, "content");
    let next_rule = rule_get(rules, "nextContentUrl");

    let mut chunks: Vec<String> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut page_url = url.to_string();
    for _ in 0..MAX_CONTENT_PAGES {
        if visited.contains(&page_url) {
            break;
        }
        visited.insert(page_url.clone());
        let resp = fetcher.fetch(&page_url, None, MAX_PAGE_BYTES)?;
        let root = root_of(&resp);
        let (values, as_html) = match content_rule {
            Some(rule) => apply_rule(rule, std::slice::from_ref(&root), &ctx),
            None => (Vec::new(), false),
        };
        if values.is_empty() {
            return Err(SourceError::new("没有解析到正文"));
        }
        let joined = if as_html {
            values.iter().map(node_html).collect::<Vec<_>>().join("\n")
        } else {
            values
                .iter()
                .map(value_text)
                .collect::<Vec<_>>()
                .join("\n")
        };
        chunks.push(joined);

        match next_rule {
            Some(rule) if py_truthy(rule) => {}
            _ => break,
        }
        let raw_next = field(next_rule, std::slice::from_ref(&root), &ctx, "\n", true);
        let next_url = normalize_link_text(&raw_next, &resp.url);
        if next_url.is_empty() || visited.contains(&next_url) {
            break;
        }
        page_url = next_url;
    }

    let raw = chunks.join("\n");
    let raw = apply_content_regex(&raw, rule_get(rules, "replaceRegex"));
    Ok(clean_content_html(&raw))
}

// ---------------------------------------------------------------------------
// 构建并写入书籍
// ---------------------------------------------------------------------------

fn extract_plain_text(content: &str) -> String {
    let doc = parse_html(content);
    let tree = CleanTree { doc: &doc };
    let mut pieces = Vec::new();
    tree.collect_text(doc.root, &mut pieces);
    let joined = pieces.join(" ");
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn build_book(
    source: &BookSource,
    book: &RemoteBook,
    chapters: &[ChapterLink],
    progress: Option<&dyn Fn(usize, usize, &str)>,
) -> Result<NewBook, SourceError> {
    let fetcher = new_fetcher(source);
    let mut built_titles: Vec<String> = Vec::with_capacity(chapters.len());
    let mut built_contents: Vec<String> = Vec::with_capacity(chapters.len());
    let mut built_plains: Vec<String> = Vec::with_capacity(chapters.len());
    let total = chapters.len();
    let mut failed = 0usize;

    for (index, chapter) in chapters.iter().enumerate() {
        let fallback_title = format!("第 {} 章", index + 1);
        let title = if chapter.title.trim().is_empty() {
            fallback_title
        } else {
            chapter.title.trim().to_string()
        };
        let body = match fetch_content(source, &chapter.url, Some(&fetcher), Some(book)) {
            Ok(body) => body,
            Err(err) => {
                failed += 1;
                format!(
                    "<p>（本章下载失败：{}）</p>",
                    python_html_escape(&err.0)
                )
            }
        };
        let content = format!("<h2>{}</h2>{}", python_html_escape(&title), body);
        let plain = extract_plain_text(&content);
        built_titles.push(title.clone());
        built_contents.push(content);
        built_plains.push(plain);
        if let Some(progress) = progress {
            progress(index + 1, total, &title);
        }
    }

    if built_titles.is_empty() {
        return Err(SourceError::new("目录为空，无法下载"));
    }
    if failed == total {
        return Err(SourceError::new("全部章节下载失败"));
    }

    let title = if book.name.is_empty() {
        "未命名书籍".to_string()
    } else {
        book.name.clone()
    };
    let authors: Vec<Option<String>> = if book.author.is_empty() {
        Vec::new()
    } else {
        vec![Some(book.author.clone())]
    };
    let sample: String = built_plains
        .iter()
        .take(3)
        .map(|plain| plain.chars().take(500).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ");
    let sample_chars: Vec<char> = sample.chars().collect();
    let cjk = sample_chars
        .iter()
        .filter(|ch| ('\u{4e00}'..='\u{9fff}').contains(*ch))
        .count();
    let language = if (cjk as f64) / (sample_chars.len().max(1) as f64) >= 0.05 {
        "zh"
    } else {
        "en"
    };

    let mut children: Vec<TocEntry> = Vec::with_capacity(built_titles.len());
    let mut new_chapters: Vec<NewChapter> = Vec::with_capacity(built_titles.len());
    for (index, title) in built_titles.iter().enumerate() {
        let id = format!("src-{:04}", index + 1);
        let href = format!("{id}.html");
        children.push(TocEntry {
            title: title.clone(),
            href: href.clone(),
            file_href: href.clone(),
            anchor: String::new(),
            children: Vec::new(),
        });
        new_chapters.push(NewChapter {
            id,
            href,
            title: title.clone(),
            order: index as i64,
            content: built_contents[index].clone(),
        });
    }
    let first_href = children
        .first()
        .map(|entry| entry.href.clone())
        .unwrap_or_default();
    let toc = vec![TocEntry {
        title: title.clone(),
        href: first_href.clone(),
        file_href: first_href,
        anchor: String::new(),
        children,
    }];

    let metadata = BookMetadata {
        title,
        language: language.to_string(),
        authors,
        description: if book.intro.is_empty() {
            None
        } else {
            Some(book.intro.clone())
        },
        ..BookMetadata::default()
    };
    let source_file: String = format!("{} · {}", source.name(), book.book_url)
        .chars()
        .take(200)
        .collect();
    Ok(NewBook {
        metadata,
        source_file,
        processed_at: source_now_iso(),
        toc,
        images: Vec::new(),
        chapters: new_chapters,
    })
}

pub fn download_book(
    source: &BookSource,
    book: &RemoteBook,
    output_dir: &Path,
    progress: Option<&dyn Fn(usize, usize, &str)>,
) -> Result<NewBook, SourceError> {
    if output_dir.exists() {
        return Err(SourceError::new(
            "书库中已存在同名书籍，请先删除后再下载",
        ));
    }

    let fetcher = new_fetcher(source);
    let chapters = fetch_chapters(source, book, Some(&fetcher))?;
    if chapters.is_empty() {
        return Err(SourceError::new("没有解析到目录"));
    }
    if let Some(progress) = progress {
        progress(0, chapters.len(), "目录解析完成");
    }

    let result = build_book(source, book, &chapters, progress)?;

    let absolute = if output_dir.is_absolute() {
        output_dir.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(output_dir)
    };
    let parent = absolute
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    fs::create_dir_all(&parent)
        .map_err(|err| SourceError::new(format!("创建书库目录失败：{err}")))?;
    let tempdir = tempfile::Builder::new()
        .prefix(".reader3-download-")
        .tempdir_in(&parent)
        .map_err(|err| SourceError::new(format!("创建临时目录失败：{err}")))?;
    let tmp_path = tempdir.keep();

    let write_result = (|| -> Result<(), SourceError> {
        store::save_book(&tmp_path, &result)
            .map_err(|err| SourceError::new(format!("写入书籍失败：{err}")))?;
        let book_id = absolute
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let title_trimmed = result.metadata.title.trim();
        let title = if title_trimmed.is_empty() {
            "Untitled".to_string()
        } else {
            title_trimmed.to_string()
        };
        let authors: Vec<String> = result
            .metadata
            .authors
            .iter()
            .filter_map(|author| author.as_deref())
            .filter(|author| !author.is_empty())
            .map(str::to_string)
            .collect();
        let summary = BookSummary {
            id: book_id,
            title,
            author: authors.join(", "),
            authors,
            chapters: result.chapters.len() as i64,
            processed_at: result.processed_at.clone(),
            source_file: result.source_file.clone(),
            cover: String::new(),
            cover_from: String::new(),
            cover_to: String::new(),
        };
        book::write_summary(&tmp_path, &summary)
            .map_err(|err| SourceError::new(format!("写入 meta.json 失败：{err}")))?;
        fs::rename(&tmp_path, output_dir)
            .map_err(|err| SourceError::new(format!("保存书籍目录失败：{err}")))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_dir_all(&tmp_path);
        return Err(err);
    }
    Ok(result)
}

/// 供测试/诊断使用：不依赖网络地构造一个最小上下文。
#[allow(dead_code)]
fn _unused_ctx() -> HashMap<String, String> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_matches_python_cases() {
        let cases: &[(&str, &str)] = &[
            ("plain <b>bold</b> no blocks", "<p>plain <b>bold</b> no blocks</p>"),
            ("a<span>x</span>b", "<p>a<span>x</span>b</p>"),
            (" a\n\n b ", "<p>a\n\n b </p>"),
            ("<title>T</title>hello", "<p>hello</p>"),
            ("<p>a</p><script>bad</script>tail", "<p>a</p>tail"),
            (
                "<div><p>line1</p><script>x</script>tail<p>line2</p></div>",
                "<div><p>line1</p>tail<p>line2</p></div>",
            ),
            ("<div><script>bad</script></div>", "<div></div>"),
            ("<div><nested><script>x</script>y</nested></div>", "<div><nested>y</nested></div>"),
            ("<div>a<!--c-->b</div>", "<div>a<!--c-->b</div>"),
            ("<!-- hello -->", ""),
            ("<div><br><img src=x>txt</div>", "<div><br/>txt</div>"),
            ("<div>a<hr>b</div>", "<div>a<hr/>b</div>"),
            ("<div></div>", "<div></div>"),
            ("<p></p>", "<p></p>"),
            (
                r#"<div z="1" a="2" m="3">x</div>"#,
                r#"<div a="2" m="3" z="1">x</div>"#,
            ),
            (
                r#"<div a="1" b="2" a="3">x</div>"#,
                r#"<div a="1" b="2">x</div>"#,
            ),
            (r#"<DIV CLASS="X">x</DIV>"#, r#"<div class="X">x</div>"#),
            (
                r#"<div><a href="javascript:alert(1)" onclick="x" title="ok">a</a></div>"#,
                r#"<div><a title="ok">a</a></div>"#,
            ),
            (
                r#"<div><a href=" https://x/y ">a</a></div>"#,
                r#"<div><a href=" https://x/y ">a</a></div>"#,
            ),
            (
                r#"<div title='a"b&amp;c&lt;d'>x</div>"#,
                r#"<div title='a"b&amp;c&lt;d'>x</div>"#,
            ),
            (
                r#"<div data-json='{"a":1}'>x</div>"#,
                r#"<div data-json='{"a":1}'>x</div>"#,
            ),
            (
                r#"<div title="a'b">x</div>"#,
                r#"<div title="a'b">x</div>"#,
            ),
            ("<ul><li>1</li><li>2</li></ul>", "<p>1</p><p>2</p>"),
            ("<custom>A</custom>B", "<p>A</p><p>B</p>"),
            ("<span>a</span><span>b</span>", "<p>a</p><p>b</p>"),
            ("   ", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(clean_content_html(input), *expected, "input={input:?}");
        }
    }

    #[test]
    fn content_regex_works() {
        assert_eq!(
            apply_content_regex("abc123def", Some(&Value::String("##(\\d+)##[$1]".to_string()))),
            "abc[123]def"
        );
        assert_eq!(
            apply_content_regex("abc", Some(&Value::String("x".to_string()))),
            "abc"
        );
    }

    #[test]
    fn paragraphs_escape() {
        assert_eq!(
            text_to_paragraphs(" a & <b> \"q\" 's' \r\n\r\n b "),
            "<p>a &amp; &lt;b&gt; &quot;q&quot; &#x27;s&#x27;</p><p>b</p>"
        );
    }
}
