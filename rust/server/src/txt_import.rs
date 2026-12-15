//! TXT 导入：把纯文本书拆成与 EPUB 相同的 `Book` 结构（对应 txt_import.py）。
//!
//! 编码识别只用标准库 + `encoding_rs`：BOM → 严格 UTF-8 → GB18030 / BIG5 打分
//! （有 NUL 字节时再加无 BOM UTF-16）。章节标题识别、metadata 提取、分卷/分章
//! 与兜底分节逐条对齐 Python 实现。

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::book::{BookMetadata, TocEntry};
use crate::store::{NewBook, NewChapter};

/// 没有章节标题时的兜底切分长度（字符数）。
const MAX_CHUNK_CHARS: usize = 15_000;

const BOMS: [(&[u8], &str); 5] = [
    (b"\xef\xbb\xbf", "utf-8-sig"),
    (b"\xff\xfe\x00\x00", "utf-32"),
    (b"\x00\x00\xfe\xff", "utf-32"),
    (b"\xff\xfe", "utf-16"),
    (b"\xfe\xff", "utf-16"),
];

const CJK_PUNCT: &str = "，。！？；：、“”‘’（）《》〈〉…—·「」『』【】";
const FREQUENT_CHARS: &str = include_str!("frequent_chars.txt");

fn frequent() -> &'static HashSet<char> {
    static SET: OnceLock<HashSet<char>> = OnceLock::new();
    SET.get_or_init(|| FREQUENT_CHARS.chars().collect())
}

fn is_cjk(ch: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&ch)
}

// --- 编码识别 ---

fn decode_score(text: &str) -> f64 {
    let sample: Vec<char> = text.chars().take(200_000).collect();
    if sample.is_empty() {
        return -1.0;
    }
    let frequent = frequent();
    let mut hits = 0usize;
    let mut bad = 0usize;
    for &ch in &sample {
        if frequent.contains(&ch) || CJK_PUNCT.contains(ch) {
            hits += 1;
        } else if ch == '\u{FFFD}' || ((ch as u32) < 32 && !matches!(ch, '\n' | '\r' | '\t')) {
            bad += 1;
        }
    }
    hits as f64 / sample.len() as f64 * 1000.0 - bad as f64 * 20.0
}

fn decode_utf16(data: &[u8], little_endian: bool) -> Option<String> {
    if data.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = data
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    let mut out = String::with_capacity(units.len());
    for decoded in char::decode_utf16(units) {
        out.push(decoded.ok()?);
    }
    Some(out)
}

fn decode_utf32(data: &[u8], little_endian: bool) -> Option<String> {
    if data.len() % 4 != 0 {
        return None;
    }
    let mut out = String::with_capacity(data.len() / 4);
    for quad in data.chunks_exact(4) {
        let code = if little_endian {
            u32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]])
        } else {
            u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]])
        };
        out.push(char::from_u32(code)?);
    }
    Some(out)
}

fn decode_encoding(data: &[u8], encoding: &'static encoding_rs::Encoding) -> Option<String> {
    let (cow, had_errors) = encoding.decode_without_bom_handling(data);
    if had_errors {
        return None;
    }
    Some(cow.into_owned())
}

/// 返回 `(text, encoding_name)`；无法识别时给出用户可读的错误。
pub fn decode_text(data: &[u8]) -> Result<(String, String), String> {
    if data.is_empty() {
        return Err("文件是空的".to_string());
    }

    for (bom, enc) in BOMS {
        if data.starts_with(bom) {
            let rest = &data[bom.len()..];
            let decoded = match enc {
                "utf-8-sig" => std::str::from_utf8(rest).ok().map(|text| text.to_string()),
                "utf-16" => decode_utf16(rest, bom == b"\xff\xfe"),
                "utf-32" => decode_utf32(rest, bom == b"\xff\xfe\x00\x00"),
                _ => None,
            };
            match decoded {
                Some(text) => return Ok((text, enc.to_string())),
                // Python 在 BOM 解码失败时 break，继续尝试严格 UTF-8 与候选编码
                None => break,
            }
        }
    }

    if let Ok(text) = std::str::from_utf8(data) {
        return Ok((text.to_string(), "utf-8".to_string()));
    }

    let sample = &data[..data.len().min(200_000)];
    let mut candidates: Vec<&str> = vec!["gb18030", "big5hkscs"];
    if sample.contains(&0) {
        candidates.push("utf-16-le");
        candidates.push("utf-16-be");
    }

    let mut best: Option<(f64, &str, String)> = None;
    for enc in candidates {
        let decoded = match enc {
            "gb18030" => decode_encoding(data, encoding_rs::GB18030),
            "big5hkscs" => decode_encoding(data, encoding_rs::BIG5),
            "utf-16-le" => decode_utf16(data, true),
            _ => decode_utf16(data, false),
        };
        let Some(text) = decoded else {
            continue;
        };
        let score = decode_score(&text);
        if best.as_ref().map(|item| score > item.0).unwrap_or(true) {
            best = Some((score, enc, text));
        }
    }

    match best {
        Some((_, enc, text)) => Ok((text, enc.to_string())),
        None => Err("无法识别文本编码（已尝试 UTF-8 / GB18030 / BIG5 / UTF-16）".to_string()),
    }
}

// --- 文本工具（对齐 Python 的 str.splitlines / strip） ---

/// Python `str.splitlines()`：除 `\n` / `\r` 外还识别 `\v`、`\f`、`\x1c-\x1e`、
/// `\x85`、`U+2028`、`U+2029` 作为换行符。
fn splitlines(text: &str) -> Vec<&str> {
    fn is_break(ch: char) -> bool {
        matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    }
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut iter = text.char_indices().peekable();
    while let Some((index, ch)) = iter.next() {
        if !is_break(ch) {
            continue;
        }
        lines.push(&text[start..index]);
        let mut next_start = index + ch.len_utf8();
        if ch == '\r' {
            if let Some(&(_, '\n')) = iter.peek() {
                iter.next();
                next_start += 1;
            }
        }
        start = next_start;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

fn basename_backslash(name: &str) -> &str {
    name.rsplit(|ch| ch == '/' || ch == '\\').next().unwrap_or("")
}

/// Python `os.path.splitext`（忽略开头连续的点）。
fn split_ext(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.') else {
        return (name, "");
    };
    let bytes = name.as_bytes();
    let mut i = 0usize;
    while i < dot {
        if bytes[i] != b'.' {
            return (&name[..dot], &name[dot..]);
        }
        i += 1;
    }
    (name, "")
}

// --- 章节标题识别 ---

const NOT_TITLE_START: &str = "的是中里内有在讲说写也就都又还很可不没被让把将时之";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Volume,
    Chapter,
}

#[derive(Debug, Clone)]
struct Heading {
    title: String,
    level: Level,
}

fn cn_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:正文\s*)?第\s*[0-9零〇一二三四五六七八九十百千万两]+\s*(?P<unit>[章回节话卷部篇集])(?P<sep>\s*[：:、.．·\-—]?\s*)(?P<rest>.{0,36})$",
        )
        .expect("CN_HEADING 正则无效")
    })
}

fn cn_special() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:楔子|序章|序言|引言|引子|前言|后记|尾声|终章|大结局|番外(?:篇)?|正文)(?:\s*[：:·\-—]?\s*.{0,24})?$",
        )
        .expect("CN_SPECIAL 正则无效")
    })
}

fn en_heading() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?P<word>chapter|part|book|prologue|epilogue|interlude)\b(?P<rest>.{0,56})$")
            .expect("EN_HEADING 正则无效")
    })
}

fn en_number() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:\d+|[IVXLCDM]+\.?|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|first|second|third)\b")
            .expect("EN_NUMBER 正则无效")
    })
}

fn body_prefix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^正文\s*").expect("正文前缀正则无效"))
}

fn detect_heading(line: &str) -> Option<Heading> {
    let s = line.trim();
    if s.is_empty() || s.chars().count() > 72 {
        return None;
    }

    if s.chars().count() <= 50 {
        if let Some(caps) = cn_heading().captures(s) {
            let unit = caps.name("unit").map(|m| m.as_str()).unwrap_or("");
            let rest = caps
                .name("rest")
                .map(|m| m.as_str().trim())
                .unwrap_or("");
            if !rest.is_empty() {
                let first = rest.chars().next().unwrap();
                if NOT_TITLE_START.contains(first) {
                    return None;
                }
                let sep = caps.name("sep").map(|m| m.as_str()).unwrap_or("");
                if unit == "节" && sep.is_empty() {
                    return None;
                }
            }
            if s.ends_with('。') || s.ends_with('，') || s.ends_with('；') {
                return None;
            }
            let stripped = body_prefix().replace(s, "");
            let title = if stripped.is_empty() {
                s.to_string()
            } else {
                stripped.into_owned()
            };
            let level = if "卷部篇".contains(unit) {
                Level::Volume
            } else {
                Level::Chapter
            };
            return Some(Heading { title, level });
        }

        if cn_special().is_match(s) {
            return Some(Heading {
                title: s.to_string(),
                level: Level::Chapter,
            });
        }
    }

    if let Some(caps) = en_heading().captures(s) {
        let word = caps
            .name("word")
            .map(|m| m.as_str().to_lowercase())
            .unwrap_or_default();
        let rest = caps
            .name("rest")
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        if matches!(word.as_str(), "chapter" | "part" | "book") && !rest.is_empty() {
            let first = rest.chars().next().unwrap();
            if !(en_number().is_match(rest)
                || first.is_uppercase()
                || ":.-—".contains(first))
            {
                return None;
            }
        }
        let level = if word == "part" || word == "book" {
            Level::Volume
        } else {
            Level::Chapter
        };
        return Some(Heading {
            title: s.to_string(),
            level,
        });
    }

    None
}

// --- 段落与内容 ---

fn blank_line_split() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n[ \t]*\n").expect("空行正则无效"))
}

fn paragraphs(text: &str) -> Vec<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let nonempty: Vec<String> = lines
        .iter()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    if nonempty.is_empty() {
        return Vec::new();
    }

    let cjk = text.chars().filter(|ch| is_cjk(*ch)).count();
    let blank = lines.iter().filter(|line| line.trim().is_empty()).count();
    let total_len: usize = nonempty.iter().map(|line| line.chars().count()).sum();
    let avg_len = total_len as f64 / nonempty.len() as f64;
    let hard_wrapped = cjk as f64 / (text.chars().count().max(1) as f64) < 0.2
        && avg_len < 95.0
        && (blank as f64) < lines.len() as f64 * 0.35;
    if hard_wrapped {
        let mut result = Vec::new();
        for block in blank_line_split().split(&text) {
            let joined = splitlines(block)
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !joined.is_empty() {
                result.push(joined);
            }
        }
        return result;
    }
    nonempty
}

fn split_long(text: &str, limit: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return vec![text.to_string()];
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut start = 0usize;
    while chars.len() - start > limit {
        let window = &chars[start..start + limit];
        let mut cut: Option<usize> = None;
        for (index, ch) in window.iter().enumerate() {
            if "。！？!?；;…".contains(*ch) {
                cut = Some(index);
            }
        }
        let cut = match cut {
            Some(index) if index > limit / 2 => index + 1,
            _ => limit,
        };
        let piece: String = chars[start..start + cut].iter().collect();
        pieces.push(piece.trim().to_string());
        start += cut;
    }
    let rest: String = chars[start..].iter().collect();
    let rest = rest.trim().to_string();
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces.into_iter().filter(|piece| !piece.is_empty()).collect()
}

#[derive(Debug, Clone)]
struct Section {
    title: String,
    level: Level,
    heading: String,
    lines: Vec<String>,
    preface: bool,
}

fn has_body(section: &Section) -> bool {
    section.lines.iter().any(|line| !line.trim().is_empty())
}

fn split_sections(text: &str) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    let mut preface: Vec<String> = Vec::new();
    let mut current: Option<usize> = None;

    for raw in splitlines(text) {
        if let Some(heading) = detect_heading(raw) {
            sections.push(Section {
                title: heading.title.clone(),
                level: heading.level,
                heading: heading.title,
                lines: Vec::new(),
                preface: false,
            });
            current = Some(sections.len() - 1);
        } else if let Some(index) = current {
            sections[index].lines.push(raw.to_string());
        } else {
            preface.push(raw.to_string());
        }
    }

    if preface.iter().any(|line| !line.trim().is_empty()) {
        sections.insert(
            0,
            Section {
                title: "前言".to_string(),
                level: Level::Chapter,
                heading: String::new(),
                lines: preface,
                preface: true,
            },
        );
    }
    sections
}

fn drop_duplicate_empty_sections(sections: Vec<Section>) -> Vec<Section> {
    let mut last_index: HashMap<String, usize> = HashMap::new();
    for (index, section) in sections.iter().enumerate() {
        last_index.insert(section.title.clone(), index);
    }
    sections
        .into_iter()
        .enumerate()
        .filter(|(index, section)| {
            has_body(section) || last_index.get(&section.title) == Some(index)
        })
        .map(|(_, section)| section)
        .collect()
}

fn drop_bare_toc_preface(mut sections: Vec<Section>) -> Vec<Section> {
    let Some(first) = sections.first() else {
        return sections;
    };
    if !first.preface {
        return sections;
    }
    let joined: String = first.lines.concat();
    let text = joined.trim().replace(' ', "").to_lowercase();
    if text == "目录" || text == "目錄" || text == "contents" {
        sections.remove(0);
    }
    sections
}

fn fallback_sections(text: &str) -> Vec<Section> {
    let mut pieces: Vec<String> = Vec::new();
    for paragraph in paragraphs(text) {
        pieces.extend(split_long(&paragraph, MAX_CHUNK_CHARS));
    }

    let mut chunks: Vec<Vec<String>> = Vec::new();
    let mut buf: Vec<String> = Vec::new();
    let mut size = 0usize;
    for piece in pieces {
        let piece_len = piece.chars().count();
        if !buf.is_empty() && size + piece_len + 2 > MAX_CHUNK_CHARS {
            chunks.push(std::mem::take(&mut buf));
            size = 0;
        }
        buf.push(piece);
        size += piece_len + 2;
    }
    if !buf.is_empty() {
        chunks.push(buf);
    }

    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| Section {
            title: format!("第 {} 节", index + 1),
            level: Level::Chapter,
            heading: String::new(),
            lines: chunk,
            preface: false,
        })
        .collect()
}

/// 与 Python `html.escape`（quote=True）一致。
fn html_escape(text: &str) -> String {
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

fn section_content(section: &Section) -> String {
    let paragraphs = paragraphs(&section.lines.join("\n"));
    let mut html_parts: Vec<String> = Vec::new();
    if !section.heading.is_empty() {
        html_parts.push(format!("<h2>{}</h2>", html_escape(&section.heading)));
    }
    for paragraph in &paragraphs {
        html_parts.push(format!("<p>{}</p>", html_escape(paragraph)));
    }
    if html_parts.is_empty() {
        html_parts.push("<p></p>".to_string());
    }
    html_parts.join("\n")
}

// --- 元数据 ---

fn split_authors(value: &str) -> Vec<String> {
    static SUFFIX: OnceLock<Regex> = OnceLock::new();
    let suffix = SUFFIX.get_or_init(|| {
        Regex::new(r"\s*(?:编著|編著|著|译|譯)\s*$").expect("作者后缀正则无效")
    });
    let cleaned = suffix.replace(value.trim(), "");
    let parts: Vec<String> = cleaned
        .split(|ch| matches!(ch, '、' | ',' | '，' | '/'))
        .map(|part| {
            part.trim()
                .trim_matches(|ch| ch == '《' || ch == '》')
                .to_string()
        })
        .filter(|part| !part.is_empty())
        .collect();
    parts.into_iter().take(5).collect()
}

fn title_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:书名|標題|标题|作品名)\s*[：:]\s*(.+)$").expect("书名正则无效"))
}

fn author_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:作者|著者)\s*[：:]\s*(.+)$").expect("作者正则无效"))
}

fn extract_metadata(text: &str, source_name: &str) -> (String, Vec<String>) {
    let stem = split_ext(basename_backslash(source_name)).0.trim().to_string();
    let mut title = if stem.is_empty() {
        "未命名".to_string()
    } else {
        stem.clone()
    };
    let mut authors: Vec<String> = Vec::new();

    let mut scanned = 0usize;
    for raw in splitlines(text).into_iter().take(200) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if detect_heading(line).is_some() {
            break;
        }
        scanned += 1;
        if scanned > 40 {
            break;
        }

        if title == stem {
            if let Some(caps) = title_line_re().captures(line) {
                let value: String = caps
                    .get(1)
                    .map(|m| m.as_str().trim().chars().take(200).collect())
                    .unwrap_or_default();
                if !value.is_empty() {
                    title = value;
                }
            }
        }
        if authors.is_empty() {
            if let Some(caps) = author_line_re().captures(line) {
                authors = split_authors(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
            }
        }
    }

    (title, authors)
}

// --- 组装 Book ---

fn toc_entry(section: &Section, href: &str) -> TocEntry {
    TocEntry {
        title: section.title.clone(),
        href: href.to_string(),
        file_href: href.to_string(),
        anchor: String::new(),
        children: Vec::new(),
    }
}

fn resolve_href(hrefs: &[Option<String>], index: usize) -> String {
    if let Some(Some(href)) = hrefs.get(index) {
        return href.clone();
    }
    for href in hrefs.iter().skip(index + 1) {
        if let Some(href) = href {
            return href.clone();
        }
    }
    for href in hrefs.iter().take(index).rev() {
        if let Some(href) = href {
            return href.clone();
        }
    }
    String::new()
}

fn merge_duplicate_volumes(entries: Vec<TocEntry>) -> Vec<TocEntry> {
    let mut result: Vec<TocEntry> = Vec::new();
    let mut by_key: HashMap<(String, String), usize> = HashMap::new();
    for entry in entries {
        let key = (entry.title.clone(), entry.href.clone());
        if let Some(&index) = by_key.get(&key) {
            let prev = &mut result[index];
            let seen: HashSet<String> = prev
                .children
                .iter()
                .map(|child| child.file_href.clone())
                .collect();
            for child in entry.children {
                if !seen.contains(&child.file_href) {
                    prev.children.push(child);
                }
            }
            continue;
        }
        by_key.insert(key, result.len());
        result.push(entry);
    }
    result
}

fn build_toc(
    book_title: &str,
    sections: &[Section],
    hrefs: &[Option<String>],
    skip: &[bool],
) -> Vec<TocEntry> {
    let volume_positions: Vec<usize> = sections
        .iter()
        .enumerate()
        .filter(|(_, section)| section.level == Level::Volume)
        .map(|(index, _)| index)
        .collect();

    if !volume_positions.is_empty() {
        let mut toc: Vec<TocEntry> = Vec::new();
        let first_volume = volume_positions[0];
        let leading: Vec<usize> = (0..first_volume)
            .filter(|&index| !skip[index] && hrefs[index].is_some())
            .collect();

        for (k, &pos) in volume_positions.iter().enumerate() {
            let end = volume_positions
                .get(k + 1)
                .copied()
                .unwrap_or(sections.len());
            let mut children: Vec<usize> = (pos + 1..end)
                .filter(|&index| !skip[index] && hrefs[index].is_some())
                .collect();
            if k == 0 {
                let mut merged = leading.clone();
                merged.extend(children);
                children = merged;
            }
            let href = resolve_href(hrefs, pos);
            let child_entries = children
                .iter()
                .map(|&index| {
                    toc_entry(&sections[index], hrefs[index].as_deref().unwrap_or(""))
                })
                .collect();
            toc.push(TocEntry {
                title: sections[pos].title.clone(),
                href: href.clone(),
                file_href: href,
                anchor: String::new(),
                children: child_entries,
            });
        }
        return merge_duplicate_volumes(toc);
    }

    let entries: Vec<TocEntry> = (0..sections.len())
        .filter(|&index| hrefs[index].is_some())
        .map(|index| toc_entry(&sections[index], hrefs[index].as_deref().unwrap_or("")))
        .collect();
    if entries.is_empty() {
        return Vec::new();
    }
    if entries.len() == 1 {
        let first = (0..hrefs.len())
            .find(|&index| hrefs[index].is_some())
            .unwrap_or(0);
        let title = if !sections[first].heading.is_empty() {
            sections[first].title.clone()
        } else {
            book_title.to_string()
        };
        return vec![TocEntry {
            title,
            href: entries[0].href.clone(),
            file_href: entries[0].file_href.clone(),
            anchor: String::new(),
            children: Vec::new(),
        }];
    }
    vec![TocEntry {
        title: book_title.to_string(),
        href: entries[0].href.clone(),
        file_href: entries[0].file_href.clone(),
        anchor: String::new(),
        children: entries,
    }]
}

fn build_book(text: &str, title: &str, authors: &[String], source_file: &str) -> Option<NewBook> {
    let mut sections = split_sections(text);
    sections = drop_duplicate_empty_sections(sections);
    sections = drop_bare_toc_preface(sections);
    let headings = sections
        .iter()
        .filter(|section| !section.heading.is_empty())
        .count();
    let body_sections = sections.iter().filter(|section| has_body(section)).count();
    let long_text = text.trim().chars().count() > MAX_CHUNK_CHARS;

    // 完全没有标题，或标题全是开头的目录清单（正文整块）时，改用字数兜底
    if headings == 0 || (headings >= 2 && body_sections <= 1 && long_text) {
        sections = fallback_sections(text);
    }
    if sections.is_empty() {
        sections = vec![Section {
            title: title.to_string(),
            level: Level::Chapter,
            heading: String::new(),
            lines: splitlines(text).into_iter().map(str::to_string).collect(),
            preface: false,
        }];
    }

    // 空的章节页（常见于文件开头的目录清单）不进入正文
    let mut skip: Vec<bool> = sections.iter().map(|section| !has_body(section)).collect();
    if skip.iter().all(|skipped| *skipped) {
        skip = vec![false; sections.len()];
    }

    let mut spine: Vec<NewChapter> = Vec::new();
    let mut hrefs: Vec<Option<String>> = vec![None; sections.len()];
    let mut written = 0usize;
    for (index, section) in sections.iter().enumerate() {
        if skip[index] {
            continue;
        }
        written += 1;
        let content = section_content(section);
        let href = format!("txt-{written:04}.html");
        hrefs[index] = Some(href.clone());
        spine.push(NewChapter {
            id: format!("txt-{written:04}"),
            href,
            title: section.title.clone(),
            order: spine.len() as i64,
            content,
        });
    }
    if spine.is_empty() {
        return None;
    }

    let cjk = text.chars().filter(|ch| is_cjk(*ch)).count();
    let language = if cjk as f64 / (text.chars().count().max(1) as f64) >= 0.05 {
        "zh"
    } else {
        "en"
    };
    let toc = build_toc(title, &sections, &hrefs, &skip);

    Some(NewBook {
        metadata: BookMetadata {
            title: title.to_string(),
            language: language.to_string(),
            authors: authors.iter().cloned().map(Some).collect(),
            description: None,
            publisher: None,
            date: None,
            identifiers: Vec::new(),
            subjects: Vec::new(),
        },
        source_file: basename_backslash(source_file).to_string(),
        processed_at: now_iso(),
        toc,
        images: Vec::new(),
        chapters: spine,
    })
}

/// 与 Python `datetime.now().isoformat()` 一致（本地时间，微秒为 0 时省略小数）。
pub fn now_iso() -> String {
    let now = chrono::Local::now();
    if now.timestamp_subsec_micros() == 0 {
        now.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        now.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// 解析 TXT 字节，返回可写入书库的 `NewBook`；失败时给出用户可读的错误。
pub fn process_txt(data: &[u8], source_name: &str) -> Result<NewBook, String> {
    let (text, encoding) = decode_text(data)?;
    let text = text
        .trim_start_matches('\u{feff}')
        .replace('\0', "")
        .replace('\u{0c}', "\n");
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if text.trim().is_empty() {
        return Err("文件里没有可阅读的文字".to_string());
    }

    let source_file = basename_backslash(source_name);
    let (title, authors) = extract_metadata(&text, source_file);
    let book = build_book(&text, &title, &authors, source_file)
        .ok_or_else(|| "没有解析出可阅读的章节".to_string())?;

    println!("Decoded TXT as {encoding}; {} chapters", book.chapters.len());
    Ok(book)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_bom_and_utf8() {
        let (text, enc) = decode_text("\u{feff}你好".as_bytes()).unwrap();
        assert_eq!(enc, "utf-8-sig");
        assert_eq!(text, "你好");
        let (text, enc) = decode_text("hello".as_bytes()).unwrap();
        assert_eq!(enc, "utf-8");
        assert_eq!(text, "hello");
        assert!(decode_text(b"").is_err());
    }

    #[test]
    fn detects_cn_headings() {
        let h = detect_heading("  第一章 初始  ").unwrap();
        assert_eq!(h.title, "第一章 初始");
        assert_eq!(h.level, Level::Chapter);
        let h = detect_heading("正文 第二卷 风起").unwrap();
        assert_eq!(h.title, "第二卷 风起");
        assert_eq!(h.level, Level::Volume);
        assert!(detect_heading("第一章的内容是很长的句子。").is_none());
        assert!(detect_heading("第一节没有分隔").is_none());
        assert!(detect_heading("楔子").is_some());
    }

    #[test]
    fn strips_author_suffix() {
        assert_eq!(split_authors("张三 著"), vec!["张三"]);
        assert_eq!(split_authors("《甲》、乙 / 丙"), vec!["甲", "乙", "丙"]);
    }
}
