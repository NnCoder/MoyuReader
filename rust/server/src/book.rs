//! 书库读取：manifest.json + chapters/NNNN.html（与 book_store.py 的读取语义一致）。
//!
//! 阶段 1 只读新版格式（manifest v4）；旧版 `book.pkl` 需要先用 Python 版迁移。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::text::html_to_text;

const MANIFEST_NAME: &str = "manifest.json";
const META_FILE: &str = "meta.json";
const CHAPTERS_DIR: &str = "chapters";
pub const COVER_EXTS: [&str; 5] = [".jpg", ".jpeg", ".png", ".webp", ".gif"];

#[derive(Debug, Clone, Serialize, Default)]
pub struct BookMetadata {
    pub title: String,
    pub language: String,
    pub authors: Vec<Option<String>>,
    pub description: Option<String>,
    pub publisher: Option<String>,
    pub date: Option<String>,
    pub identifiers: Vec<Option<String>>,
    pub subjects: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TocEntry {
    pub title: String,
    pub href: String,
    pub file_href: String,
    pub anchor: String,
    pub children: Vec<TocEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChapterInfo {
    pub id: String,
    pub href: String,
    pub title: String,
    pub order: i64,
}

#[derive(Debug, Clone)]
pub struct Book {
    pub metadata: BookMetadata,
    pub source_file: String,
    pub processed_at: String,
    pub toc: Vec<TocEntry>,
    pub spine: Vec<ChapterInfo>,
    pub images: HashMap<String, String>,
    pub root: PathBuf,
}

impl Serialize for Book {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Book", 6)?;
        state.serialize_field("metadata", &self.metadata)?;
        state.serialize_field("source_file", &self.source_file)?;
        state.serialize_field("processed_at", &self.processed_at)?;
        state.serialize_field("toc", &self.toc)?;
        state.serialize_field("spine", &self.spine)?;
        state.serialize_field("images", &self.images)?;
        state.end()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChapterContent {
    pub href: String,
    pub content: String,
    pub text: String,
}

#[derive(Debug, Serialize, Clone)]
pub struct BookSummary {
    pub id: String,
    pub title: String,
    pub authors: Vec<String>,
    pub author: String,
    pub chapters: i64,
    pub processed_at: String,
    pub source_file: String,
    pub cover: String,
    pub cover_from: String,
    pub cover_to: String,
}

/// 与 Python `urllib.parse.quote` 的默认 safe 集合一致（字母数字 + `-._~`）。
const COVER_URL_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

pub fn quote_id(id: &str) -> String {
    percent_encoding::utf8_percent_encode(id, COVER_URL_SET).to_string()
}

/// 封面 URL 的 `?v=` 版本号（取 mtime 的整秒，与 Python `int(getmtime())` 一致）。
pub fn cover_version(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

const COVER_PALETTES: [(&str, &str); 8] = [
    ("#d63384", "#7c3aed"),
    ("#f97316", "#db2777"),
    ("#0ea5e9", "#2563eb"),
    ("#10b981", "#0f766e"),
    ("#8b5cf6", "#4f46e5"),
    ("#f59e0b", "#b45309"),
    ("#ef4444", "#991b1b"),
    ("#14b8a6", "#0e7490"),
];

// --- manifest 反序列化 ---

#[derive(Debug, Deserialize)]
struct Manifest {
    #[serde(default)]
    metadata: Option<ManifestMetadata>,
    #[serde(default)]
    source_file: Option<String>,
    #[serde(default)]
    processed_at: Option<String>,
    #[serde(default)]
    toc: Option<Vec<TocEntry>>,
    #[serde(default)]
    images: Option<HashMap<String, String>>,
    #[serde(default)]
    chapters: Option<Vec<ManifestChapter>>,
}

#[derive(Debug, Deserialize, Default)]
struct ManifestMetadata {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    authors: Option<Vec<Option<String>>>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    identifiers: Option<Vec<Option<String>>>,
    #[serde(default)]
    subjects: Option<Vec<Option<String>>>,
}

#[derive(Debug, Deserialize)]
struct ManifestChapter {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    href: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    order: Option<i64>,
}

impl Default for TocEntry {
    fn default() -> Self {
        TocEntry {
            title: String::new(),
            href: String::new(),
            file_href: String::new(),
            anchor: String::new(),
            children: Vec::new(),
        }
    }
}

impl<'de> Deserialize<'de> for TocEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize, Default)]
        struct Raw {
            #[serde(default)]
            title: Option<String>,
            #[serde(default)]
            href: Option<String>,
            #[serde(default)]
            file_href: Option<String>,
            #[serde(default)]
            anchor: Option<String>,
            #[serde(default)]
            children: Option<Vec<TocEntry>>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(TocEntry {
            title: raw.title.unwrap_or_default(),
            href: raw.href.unwrap_or_default(),
            file_href: raw.file_href.unwrap_or_default(),
            anchor: raw.anchor.unwrap_or_default(),
            children: raw.children.unwrap_or_default(),
        })
    }
}

/// 校验 book_id 并解析成书籍目录（拒绝路径穿越与不存在的书）。
pub fn book_dir(root: &Path, book_id: &str) -> Option<PathBuf> {
    let name = book_id.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name.ends_with("_data")
        || name.contains('/')
        || name.contains('\\')
    {
        return None;
    }
    let folder = root.join(name);
    if !folder.is_dir() {
        return None;
    }
    let has_marker = [META_FILE, MANIFEST_NAME, "book.pkl"]
        .iter()
        .any(|f| folder.join(f).is_file());
    if !has_marker {
        return None;
    }
    Some(folder)
}

/// 读取一本书：只支持 manifest v4（旧版 book.pkl 需先用 Python 迁移）。
pub fn load_book(root: &Path, book_id: &str) -> Option<Book> {
    let folder = book_dir(root, book_id)?;
    let manifest_text = fs::read_to_string(folder.join(MANIFEST_NAME)).ok()?;
    let manifest: Manifest = match serde_json::from_str(&manifest_text) {
        Ok(manifest) => manifest,
        Err(err) => {
            eprintln!("[reader3] 读取 {book_id} 的 manifest.json 失败：{err}");
            return None;
        }
    };
    let chapters = manifest.chapters?;

    let raw_meta = manifest.metadata.unwrap_or_default();
    let metadata = BookMetadata {
        title: non_empty(raw_meta.title).unwrap_or_else(|| "Untitled".to_string()),
        language: non_empty(raw_meta.language).unwrap_or_else(|| "en".to_string()),
        authors: raw_meta.authors.unwrap_or_default(),
        description: raw_meta.description,
        publisher: raw_meta.publisher,
        date: raw_meta.date,
        identifiers: raw_meta.identifiers.unwrap_or_default(),
        subjects: raw_meta.subjects.unwrap_or_default(),
    };

    let spine = chapters
        .into_iter()
        .enumerate()
        .map(|(index, item)| ChapterInfo {
            id: item
                .id
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| format!("chapter-{:04}", index + 1)),
            href: item.href.unwrap_or_default(),
            title: item.title.unwrap_or_default(),
            order: item.order.unwrap_or(index as i64),
        })
        .collect();

    Some(Book {
        metadata,
        source_file: manifest.source_file.unwrap_or_default(),
        processed_at: manifest.processed_at.unwrap_or_default(),
        toc: manifest.toc.unwrap_or_default(),
        spine,
        images: manifest.images.unwrap_or_default(),
        root: folder,
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

/// 按需读取一章正文（chapters/NNNN.html，与 Python 端一致按索引而非 manifest.file）。
pub fn chapter_content(book: &Book, index: usize) -> Result<ChapterContent, String> {
    let info = book
        .spine
        .get(index)
        .ok_or_else(|| "章节不存在".to_string())?;
    let path = book
        .root
        .join(CHAPTERS_DIR)
        .join(format!("{:04}.html", index));
    let bytes = fs::read(&path)
        .map_err(|err| format!("读取章节失败：{}（{err}）", path.display()))?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let text = html_to_text(&content);
    Ok(ChapterContent {
        href: info.href.clone(),
        content,
        text,
    })
}

// --- TOC 标题解析（对应 server.py 的 _find_toc_title / _find_toc_path） ---

fn clean_href(href: &str) -> &str {
    href.split('#').next().unwrap_or("")
}

fn clean_title(title: &str) -> &str {
    title.trim()
}

/// 指向该文件的最深 TOC 条目标题（一个 spine 文件常对应 书→部→章 多层）。
pub fn find_toc_title(entries: &[TocEntry], href: &str) -> Option<(String, usize)> {
    fn walk(
        entries: &[TocEntry],
        target: &str,
        depth: usize,
        best: &mut Option<(String, usize)>,
    ) {
        for entry in entries {
            let file_href = clean_href(&entry.file_href);
            let title = entry.title.trim();
            if file_href == target && !title.is_empty() {
                let deeper = best.as_ref().map(|(_, d)| depth > *d).unwrap_or(true);
                if deeper {
                    *best = Some((title.to_string(), depth));
                }
            }
            walk(&entry.children, target, depth + 1, best);
        }
    }
    let target = clean_href(href);
    let mut best = None;
    walk(entries, target, 0, &mut best);
    best
}

/// 指向该文件的最深 TOC 路径（根 → 叶），用于顶部卷名标签。
pub fn find_toc_path(entries: &[TocEntry], href: &str) -> Vec<String> {
    let target = clean_href(href);
    fn walk(entries: &[TocEntry], target: &str, path: &[String], best: &mut Vec<String>) {
        for entry in entries {
            let title = clean_title(&entry.title);
            let mut next: Vec<String> = path.to_vec();
            if !title.is_empty() {
                next.push(title.to_string());
            }
            let file_href = clean_href(&entry.file_href);
            if file_href == target && !next.is_empty() && next.len() > best.len() {
                *best = next.clone();
            }
            walk(&entry.children, target, &next, best);
        }
    }
    let mut best = Vec::new();
    walk(entries, target, &[], &mut best);
    best
}

pub fn spine_title(book: &Book, index: Option<usize>) -> String {
    let Some(index) = index else {
        return String::new();
    };
    let Some(item) = book.spine.get(index) else {
        return String::new();
    };
    let from_toc = find_toc_title(&book.toc, &item.href).map(|(title, _)| title);
    clean_title(&from_toc.unwrap_or_else(|| item.title.clone()))
        .trim_start_matches('/')
        .trim()
        .to_string()
}

// --- 书库摘要（meta.json，缺失时回退到 manifest） ---

#[derive(Debug, Deserialize)]
struct MetaFile {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    authors: Option<Vec<String>>,
    #[serde(default)]
    chapters: Option<i64>,
    #[serde(default)]
    processed_at: Option<String>,
    #[serde(default)]
    source_file: Option<String>,
}

pub fn list_books(root: &Path) -> Vec<BookSummary> {
    let mut books = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return books;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with("_data") || !entry.path().is_dir() {
            continue;
        }
        if let Some(summary) = load_summary(root, &name) {
            books.push(decorate_summary(root, summary));
        }
    }
    books.sort_by(|a, b| {
        (b.processed_at.clone(), b.title.to_lowercase())
            .cmp(&(a.processed_at.clone(), a.title.to_lowercase()))
    });
    books
}

/// 优先读 meta.json；没有缓存时加载 manifest 生成摘要并尽力补写 meta.json。
pub fn load_summary(root: &Path, book_id: &str) -> Option<BookSummary> {
    if let Some(summary) = read_summary(root, book_id) {
        return Some(summary);
    }
    let book = load_book(root, book_id)?;
    let summary = summary_from_book(book_id, &book);
    let _ = write_summary(&book.root, &summary);
    Some(summary)
}

pub fn read_summary(root: &Path, book_id: &str) -> Option<BookSummary> {
    let text = fs::read_to_string(root.join(book_id).join(META_FILE)).ok()?;
    let meta: MetaFile = serde_json::from_str(&text).ok()?;
    let title = meta.title?;
    let authors = meta.authors?;
    let chapters = meta.chapters?;
    if chapters < 0 {
        return None;
    }
    Some(BookSummary {
        id: book_id.to_string(),
        title,
        author: authors.join(", "),
        authors,
        chapters,
        processed_at: meta.processed_at.unwrap_or_default(),
        source_file: meta.source_file.unwrap_or_default(),
        cover: String::new(),
        cover_from: String::new(),
        cover_to: String::new(),
    })
}

pub fn summary_from_book(book_id: &str, book: &Book) -> BookSummary {
    let title = {
        let trimmed = book.metadata.title.trim();
        if trimmed.is_empty() {
            "Untitled".to_string()
        } else {
            trimmed.to_string()
        }
    };
    let authors: Vec<String> = book
        .metadata
        .authors
        .iter()
        .filter_map(|author| author.as_deref())
        .filter(|author| !author.is_empty())
        .map(str::to_string)
        .collect();
    BookSummary {
        id: book_id.to_string(),
        title,
        author: authors.join(", "),
        authors,
        chapters: book.spine.len() as i64,
        processed_at: book.processed_at.clone(),
        source_file: book.source_file.clone(),
        cover: String::new(),
        cover_from: String::new(),
        cover_to: String::new(),
    }
}

/// 与 server.py `_book_summary()` 的字段顺序一致（json! 会按字母序输出）。
#[derive(Serialize)]
struct SummaryFile<'a> {
    id: &'a str,
    title: &'a str,
    authors: &'a [String],
    author: &'a str,
    chapters: i64,
    processed_at: &'a str,
    source_file: &'a str,
}

pub fn write_summary(folder: &Path, summary: &BookSummary) -> std::io::Result<()> {
    let value = SummaryFile {
        id: &summary.id,
        title: &summary.title,
        authors: &summary.authors,
        author: &summary.author,
        chapters: summary.chapters,
        processed_at: &summary.processed_at,
        source_file: &summary.source_file,
    };
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    write_atomic(&folder.join(META_FILE), &bytes)
}

/// 先写同目录临时文件再 rename，避免留下半截文件。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let folder = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(folder)?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// 重命名只会改 `manifest.metadata.title`；保留 manifest 里其它字段与键序。
pub fn rename_manifest_title(folder: &Path, title: &str) -> Result<(), String> {
    let path = folder.join(MANIFEST_NAME);
    let text = fs::read_to_string(&path).map_err(|err| format!("读取 manifest.json 失败：{err}"))?;
    let mut manifest: serde_json::Value =
        serde_json::from_str(&text).map_err(|err| format!("读取 manifest.json 失败：{err}"))?;
    let Some(root) = manifest.as_object_mut() else {
        return Err("manifest.json 格式无效".to_string());
    };
    let metadata = root
        .entry("metadata")
        .or_insert_with(|| serde_json::Value::Object(Default::default()));
    if !metadata.is_object() {
        *metadata = serde_json::Value::Object(Default::default());
    }
    metadata
        .as_object_mut()
        .expect("metadata 已确保是对象")
        .insert(
            "title".to_string(),
            serde_json::Value::String(title.to_string()),
        );
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|err| err.to_string())?;
    write_atomic(&path, &bytes).map_err(|err| format!("写入 manifest.json 失败：{err}"))
}

fn decorate_summary(root: &Path, summary: BookSummary) -> BookSummary {
    let palette = COVER_PALETTES[(crc32fast::hash(summary.title.as_bytes()) as usize)
        % COVER_PALETTES.len()];
    let folder = root.join(&summary.id);
    let cover = COVER_EXTS
        .iter()
        .map(|ext| folder.join(format!("cover{ext}")))
        .find(|path| path.is_file());
    let cover_url = cover
        .as_ref()
        .map(|path| {
            format!(
                "/read/{}/cover?v={}",
                quote_id(&summary.id),
                cover_version(path)
            )
        })
        .unwrap_or_default();
    BookSummary {
        cover: cover_url,
        cover_from: palette.0.to_string(),
        cover_to: palette.1.to_string(),
        ..summary
    }
}

pub fn cover_file(folder: &Path) -> Option<PathBuf> {
    COVER_EXTS
        .iter()
        .map(|ext| folder.join(format!("cover{ext}")))
        .find(|path| path.is_file())
}
