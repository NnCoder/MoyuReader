//! `POST /api/books/import`：上传 EPUB / TXT 并写入书库（对应 server.py 的 import_book）。

use std::path::Path;
use std::sync::OnceLock;

use axum::extract::{Multipart, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use regex::Regex;
use serde_json::json;

use crate::book::{self, BookSummary};
use crate::epub_import;
use crate::store;
use crate::txt_import;
use crate::AppState;

const MAX_IMPORT_BYTES: usize = 200 * 1024 * 1024;
const MAX_TXT_IMPORT_BYTES: usize = 50 * 1024 * 1024;

fn bad_request(detail: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "detail": detail }))).into_response()
}

fn payload_too_large(detail: &str) -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({ "detail": detail })),
    )
        .into_response()
}

fn server_error(detail: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "detail": detail })),
    )
        .into_response()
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

fn invalid_filename_chars() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).expect("文件名字符正则无效"))
}

/// 与 server.py `_import_stem` 一致：返回 `(stem, ext)`，非法时给出 400 文案。
fn import_stem(filename: &str) -> Result<(String, String), String> {
    let name = basename_backslash(filename).trim().to_string();
    let (stem_part, ext) = split_ext(&name);
    let ext = ext.to_lowercase();
    if ext != ".epub" && ext != ".txt" && ext != ".pdf" {
        return Err("只支持导入 .epub、.txt 或 .pdf 文件".to_string());
    }
    let mut stem = stem_part.trim().trim_matches('.').to_string();
    if stem.is_empty() {
        return Err("文件名无效".to_string());
    }
    stem = invalid_filename_chars().replace_all(&stem, "_").into_owned();
    stem = stem.trim().trim_matches('.').to_string();
    if stem.is_empty() {
        return Err("文件名无效".to_string());
    }
    let stem: String = stem.chars().take(120).collect();
    let stem = stem
        .trim_end_matches(|ch| ch == ' ' || ch == '.')
        .to_string();
    Ok((stem, ext))
}

fn summary_of(book_id: &str, book: &store::NewBook) -> BookSummary {
    let title = book.metadata.title.trim();
    let title = if title.is_empty() { "Untitled" } else { title }.to_string();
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
        chapters: book.chapters.len() as i64,
        processed_at: book.processed_at.clone(),
        source_file: book.source_file.clone(),
        cover: String::new(),
        cover_from: String::new(),
        cover_to: String::new(),
    }
}

pub(crate) fn process_and_save(
    tmp_path: &Path,
    output_dir: &Path,
    source_name: &str,
    book_id: &str,
    ext: &str,
) -> Result<(String, String, usize), String> {
    let mut book = if ext == ".txt" {
        let data = std::fs::read(tmp_path).map_err(|err| err.to_string())?;
        txt_import::process_txt(&data, source_name)?
    } else if ext == ".pdf" {
        let data = std::fs::read(tmp_path).map_err(|err| err.to_string())?;
        crate::pdf_import::process_pdf(&data, source_name)?
    } else if ext == ".epub" {
        epub_import::process_epub(tmp_path, output_dir)?
    } else {
        return Err("只支持导入 .epub、.txt 或 .pdf 文件".to_string());
    };
    if book.chapters.is_empty() {
        return Err("文件中没有可阅读的章节".to_string());
    }
    book.source_file = source_name.chars().take(200).collect();
    store::save_book(output_dir, &book).map_err(|err| err.to_string())?;
    let summary = summary_of(book_id, &book);
    let _ = book::write_summary(output_dir, &summary);
    Ok((
        book.metadata.title.clone(),
        book.metadata
            .authors
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
            .join(", "),
        book.chapters.len(),
    ))
}

/// 命令行离线导入（对应 `reader3.py <file.epub|file.txt>`）：
/// 写入书库根目录 `root/data/<id>/`，ID 由 `book::generate_book_id` 生成。
pub fn import_local_file(
    root: &Path,
    source: &Path,
) -> Result<(String, String, String, usize), String> {
    if !source.is_file() {
        return Err(format!("文件不存在：{}", source.display()));
    }
    let raw_name = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (_stem, ext) = import_stem(&raw_name)?;
    let book_id = book::generate_book_id(root);
    let output_dir = book::books_dir(root).join(&book_id);
    let max_bytes = if ext == ".txt" {
        MAX_TXT_IMPORT_BYTES
    } else {
        MAX_IMPORT_BYTES
    };
    let size = std::fs::metadata(source).map(|meta| meta.len()).unwrap_or(0) as usize;
    if size > max_bytes {
        return Err(format!(
            "文件过大，最大支持 {} MB",
            max_bytes / (1024 * 1024)
        ));
    }
    if ext == ".epub" {
        epub_import::validate_epub(source)?;
    }
    let result = process_and_save(source, &output_dir, &raw_name, &book_id, &ext);
    match result {
        Ok((title, author, chapters)) => Ok((book_id, title, author, chapters)),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            Err(format!("导入失败：{err}"))
        }
    }
}

pub async fn import_book(State(state): State<AppState>, mut multipart: Multipart) -> Response {
    loop {
        match multipart.next_field().await {
            Ok(Some(field)) => {
                if field.name() != Some("file") {
                    continue;
                }
                return handle_upload_field(state, field).await;
            }
            Ok(None) => return bad_request("缺少上传文件"),
            Err(err) => return bad_request(&format!("上传请求格式无效：{err}")),
        }
    }
}

async fn handle_upload_field(
    state: AppState,
    mut field: axum::extract::multipart::Field<'_>,
) -> Response {
    use tokio::io::AsyncWriteExt;

    let raw_filename = field.file_name().unwrap_or("").to_string();
    let (_stem, ext) = match import_stem(&raw_filename) {
        Ok(value) => value,
        Err(detail) => return bad_request(&detail),
    };

    let book_id = book::generate_book_id(&state.root);
    let output_dir = book::books_dir(&state.root).join(&book_id);
    let fallback_name = format!("book{ext}");
    let name_ref = if raw_filename.is_empty() {
        fallback_name.as_str()
    } else {
        raw_filename.as_str()
    };
    let source_name = basename_backslash(name_ref).to_string();
    let max_bytes = if ext == ".txt" {
        MAX_TXT_IMPORT_BYTES
    } else {
        MAX_IMPORT_BYTES
    };

    let tmp_dir = match tempfile::Builder::new()
        .prefix("reader3-import-")
        .tempdir()
    {
        Ok(dir) => dir,
        Err(err) => return server_error(&format!("创建临时目录失败：{err}")),
    };
    let tmp_path = tmp_dir.path().join(format!("upload{ext}"));
    let mut out = match tokio::fs::File::create(&tmp_path).await {
        Ok(file) => file,
        Err(err) => return server_error(&format!("创建临时文件失败：{err}")),
    };

    let mut size = 0usize;
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                size += chunk.len();
                if size > max_bytes {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return payload_too_large(&format!(
                        "文件过大，最大支持 {} MB",
                        max_bytes / (1024 * 1024)
                    ));
                }
                if let Err(err) = out.write_all(&chunk).await {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    return server_error(&format!("写入临时文件失败：{err}"));
                }
            }
            Ok(None) => break,
            Err(err) => {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return bad_request(&format!("读取上传内容失败：{err}"));
            }
        }
    }
    if let Err(err) = out.flush().await {
        return server_error(&format!("写入临时文件失败：{err}"));
    }
    drop(out);
    if size == 0 {
        return bad_request("上传的文件为空");
    }

    if ext == ".epub" {
        if let Err(detail) = epub_import::validate_epub(&tmp_path) {
            return bad_request(&detail);
        }
    }

    let _guard = state.import_lock.lock().await;
    if output_dir.is_dir() {
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "detail": "这本书已存在，请先删除后再导入",
            })),
        )
            .into_response();
    }

    let out_dir = output_dir.clone();
    let tmp_file = tmp_path.clone();
    let src = source_name.clone();
    let id = book_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        process_and_save(&tmp_file, &out_dir, &src, &id, &ext)
    })
    .await;

    match result {
        Ok(Ok((title, author, chapters))) => Json(json!({
            "id": book_id,
            "title": title,
            "author": author,
            "chapters": chapters,
        }))
        .into_response(),
        Ok(Err(message)) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            bad_request(&format!("导入失败：{message}"))
        }
        Err(err) => {
            let _ = std::fs::remove_dir_all(&output_dir);
            bad_request(&format!("导入失败：{err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_import_stems() {
        assert_eq!(
            import_stem("我的书.txt").unwrap(),
            ("我的书".to_string(), ".txt".to_string())
        );
        assert_eq!(
            import_stem("C:\\dir\\a.b.epub").unwrap(),
            ("a.b".to_string(), ".epub".to_string())
        );
        assert_eq!(
            import_stem("a:b?.txt").unwrap(),
            ("a_b_".to_string(), ".txt".to_string())
        );
        assert_eq!(
            import_stem("book.pdf").unwrap(),
            ("book".to_string(), ".pdf".to_string())
        );
        assert!(import_stem("book.docx").is_err());
        assert!(import_stem(".txt").is_err());
    }
}
