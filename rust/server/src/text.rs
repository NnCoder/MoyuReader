//! 章节 HTML 派生纯文本（对应 book_store.py 的 `_html_to_text`）。
//!
//! Python 端用 BeautifulSoup：`<br>` 换行、块级标签后补换行，行内元素之间用空格
//! 分隔，最后按行压缩空白并丢弃空行。这里用轻量扫描实现同样的效果。

const BLOCK_TAGS: [&str; 13] = [
    "p", "div", "h1", "h2", "h3", "h4", "h5", "h6", "li", "blockquote", "section", "article",
    "tr",
];

/// 找到标签的结束 `>`，跳过属性值引号里的 `>`（`<img alt="1 > 0">`）。
fn tag_end(tag: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in tag.char_indices() {
        match quote {
            Some(current) if ch == current => quote = None,
            Some(_) => {}
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '>' => return Some(index),
            None => {}
        }
    }
    None
}

pub fn html_to_text(html: &str) -> String {
    if html.trim().is_empty() {
        return String::new();
    }

    let mut raw = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(offset) = rest.find('<') {
        raw.push_str(&rest[..offset]);
        let after = &rest[offset..];
        let Some(end) = tag_end(after) else {
            // 未闭合的标签：当作空白处理，结束扫描
            raw.push(' ');
            rest = "";
            break;
        };
        let tag = &after[1..end];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if name == "br" {
            raw.push('\n');
        } else {
            raw.push(' ');
            if closing && BLOCK_TAGS.contains(&name.as_str()) {
                raw.push('\n');
            }
        }
        rest = &after[end + 1..];
    }
    raw.push_str(rest);

    let decoded = html_escape::decode_html_entities(&raw);
    decoded
        .lines()
        .map(|line| {
            line.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
