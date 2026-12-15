//! EPUB 管线用到的 Python 语义辅助函数（urllib unquote、ntpath/posixpath、str.title 等）。

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Python `urllib.parse.unquote`：解码 `%HH` 为字节后按 UTF-8（errors='replace'）解码，`+` 不变。
pub fn python_unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Python `os.path.basename`（Windows / ntpath：`/` 与 `\` 都是分隔符，并去掉盘符）。
pub fn windows_basename(path: &str) -> String {
    let mut rest = path;
    let bytes = rest.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        rest = &rest[2..];
    }
    match rest.rfind(|ch| ch == '/' || ch == '\\') {
        Some(idx) => rest[idx + 1..].to_string(),
        None => rest.to_string(),
    }
}

/// Python `posixpath.dirname`。
pub fn posix_dirname(path: &str) -> String {
    let i = match path.rfind('/') {
        Some(idx) => idx + 1,
        None => 0,
    };
    let head = &path[..i];
    if head.is_empty() {
        return String::new();
    }
    if head.bytes().all(|b| b == b'/') {
        return head.to_string();
    }
    head.trim_end_matches('/').to_string()
}

/// Python `posixpath.join(a, b)`（两个参数）。
pub fn posix_join(a: &str, b: &str) -> String {
    if b.starts_with('/') {
        b.to_string()
    } else if a.is_empty() || a.ends_with('/') {
        format!("{a}{b}")
    } else {
        format!("{a}/{b}")
    }
}

/// Python `posixpath.normpath`。
pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else if path.starts_with('/') {
        1
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last() == Some(&"..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let joined = comps.join("/");
    let result = if initial_slashes > 0 {
        format!("{}{}", "/".repeat(initial_slashes), joined)
    } else {
        joined
    };
    if result.is_empty() {
        ".".to_string()
    } else {
        result
    }
}

/// Python `posixpath.splitext`。
pub fn posix_splitext(path: &str) -> (&str, &str) {
    let sep_index = path.rfind('/');
    let dot_index = path.rfind('.');
    let dot_ok = match (dot_index, sep_index) {
        (None, _) => false,
        (Some(dot), Some(sep)) => dot > sep,
        (Some(_), None) => true,
    };
    if let (true, Some(dot)) = (dot_ok, dot_index) {
        let start = sep_index.map(|i| i + 1).unwrap_or(0);
        let mut index = start;
        while index < dot {
            if path.as_bytes()[index] != b'.' {
                return (&path[..dot], &path[dot..]);
            }
            index += 1;
        }
    }
    (path, "")
}

/// Python `str.title()`。
pub fn python_title(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_letter = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if prev_letter {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
            } else {
                for upper in ch.to_uppercase() {
                    out.push(upper);
                }
            }
            prev_letter = true;
        } else {
            out.push(ch);
            prev_letter = false;
        }
    }
    out
}

/// `reader3.py` 的图片文件名清洗：只保留字母、数字与 `._-`，再 strip。
pub fn safe_image_filename(name: &str) -> String {
    name.chars()
        .filter(|ch| ch.is_alphabetic() || ch.is_numeric() || matches!(ch, '.' | '_' | '-'))
        .collect::<String>()
        .trim()
        .to_string()
}
