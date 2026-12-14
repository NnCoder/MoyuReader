//! 书库写入：与 book_store.py 的 `save_book` 一致的 manifest v4 格式
//! （manifest.json 最后原子写入，正文按 `chapters/NNNN.html` 存放）。

use std::fs;
use std::io;
use std::path::Path;

use serde::Serialize;

use crate::book::{write_atomic, BookMetadata, TocEntry};

pub const STORAGE_VERSION: &str = "4.0";

#[derive(Debug, Clone)]
pub struct NewChapter {
    pub id: String,
    pub href: String,
    pub title: String,
    pub order: i64,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct NewBook {
    pub metadata: BookMetadata,
    pub source_file: String,
    pub processed_at: String,
    pub toc: Vec<TocEntry>,
    /// 按插入顺序保存的 `原始路径 -> images/<文件名>` 映射。
    pub images: Vec<(String, String)>,
    pub chapters: Vec<NewChapter>,
}

#[derive(Serialize)]
struct ManifestChapter<'a> {
    id: &'a str,
    href: &'a str,
    title: &'a str,
    order: i64,
    file: String,
}

#[derive(Serialize)]
struct Manifest<'a> {
    version: &'a str,
    metadata: &'a BookMetadata,
    source_file: &'a str,
    processed_at: &'a str,
    toc: &'a [TocEntry],
    images: serde_json::Map<String, serde_json::Value>,
    chapters: Vec<ManifestChapter<'a>>,
}

/// 写入整本书。目录不存在时创建；manifest.json 最后原子写入。
pub fn save_book(folder: &Path, book: &NewBook) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    let chapters_dir = folder.join("chapters");
    fs::create_dir_all(&chapters_dir)?;

    let mut chapters: Vec<ManifestChapter> = Vec::with_capacity(book.chapters.len());
    for (index, chapter) in book.chapters.iter().enumerate() {
        let rel = format!("chapters/{index:04}.html");
        fs::write(folder.join(&rel), chapter.content.as_bytes())?;
        chapters.push(ManifestChapter {
            id: &chapter.id,
            href: &chapter.href,
            title: &chapter.title,
            order: chapter.order,
            file: rel,
        });
    }
    remove_stale_chapters(&chapters_dir, chapters.len());

    let mut images = serde_json::Map::new();
    for (key, value) in &book.images {
        images.insert(key.clone(), serde_json::Value::String(value.clone()));
    }

    let manifest = Manifest {
        version: STORAGE_VERSION,
        metadata: &book.metadata,
        source_file: &book.source_file,
        processed_at: &book.processed_at,
        toc: &book.toc,
        images,
        chapters,
    };
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_atomic(&folder.join("manifest.json"), &bytes)
}

/// 重写同一目录时清掉多余的分章文件（与 `_remove_stale_chapters` 一致）。
fn remove_stale_chapters(chapters_dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(chapters_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".html") else {
            continue;
        };
        if !stem.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        if let Ok(index) = stem.parse::<usize>() {
            if index >= keep {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
