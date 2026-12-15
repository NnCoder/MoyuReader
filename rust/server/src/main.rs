//! reader3 的 Rust 后端。
//!
//! 目标是与 server.py 保持同一套 URL、模板与数据格式：书库页、阅读页、封面/图片、
//! 设置页、伴读管理页、书籍管理（重命名/封面/删除/批量删除）、TXT / EPUB 导入已迁移；
//! 伴读分析与远程书源等接口暂时返回 501。

mod book;
mod companion;
mod epub_import;
mod epub_util;
mod html;
mod html_entities;
mod import;
mod settings;
mod soup;
mod store;
mod text;
mod txt_import;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Multipart, Path as AxPath, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Json, Response},
    routing::{delete, get, post},
    Router,
};
use minijinja::{context, AutoEscape, Environment};
use serde::Deserialize;
use serde_json::json;

const TEMPLATES: [&str; 6] = [
    "library.html",
    "reader.html",
    "mini.html",
    "settings.html",
    "companion_admin.html",
    "sources.html",
];

const MAX_IMPORT_BYTES: usize = 200 * 1024 * 1024;
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
const MAX_BATCH_DELETE: usize = 200;

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) root: Arc<PathBuf>,
    pub(crate) env: Arc<Environment<'static>>,
    /// 与 server.py 的 `_IMPORT_LOCK` 对应：导入/删除/批量删除互斥。
    pub(crate) import_lock: Arc<tokio::sync::Mutex<()>>,
}

fn find_root() -> PathBuf {
    if let Ok(value) = std::env::var("READER3_REPO") {
        let dir = PathBuf::from(value);
        if dir.join("templates").join("reader.html").is_file() {
            return dir;
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 与 Python MarkupSafe 完全一致的转义集合（不转义 `/`）。
///
/// minijinja 默认还会把 `/` 转成 `&#x2f;`；在 HTML 正文/属性里二者等价，但模板
/// 会在 `<script>` 内插入自动转义的值（如 `spineMap` 的文件名），而浏览器不会
/// 解码 `<script>` 里的实体，`&#x2f;` 会破坏 JS 字符串。
fn markupsafe_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#39;"),
            '"' => out.push_str("&#34;"),
            _ => out.push(ch),
        }
    }
    out
}

fn load_templates(root: &Path) -> Environment<'static> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|name| {
        if name.ends_with(".html") {
            AutoEscape::Html
        } else {
            AutoEscape::None
        }
    });
    env.set_formatter(|out, state, value| {
        if matches!(state.auto_escape(), AutoEscape::Html) && !value.is_safe() {
            let escaped = markupsafe_escape(&value.to_string());
            out.write_str(&escaped).map_err(minijinja::Error::from)
        } else {
            minijinja::escape_formatter(out, state, value)
        }
    });
    for name in TEMPLATES {
        let path = root.join("templates").join(name);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("读取模板 {} 失败：{err}", path.display()));
        // Jinja2 的 universal newlines 会把 CRLF 归一成 LF，这里保持一致
        let source = source.replace("\r\n", "\n").replace('\r', "\n");
        env.add_template_owned(name.to_string(), source)
            .unwrap_or_else(|err| panic!("注册模板 {name} 失败：{err}"));
    }
    env
}

fn render(state: &AppState, name: &str, ctx: impl serde::Serialize) -> Response {
    match state
        .env
        .get_template(name)
        .and_then(|template| template.render(ctx))
    {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            eprintln!("[reader3] 模板 {name} 渲染失败：{err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(format!("模板渲染失败：{err}")),
            )
                .into_response()
        }
    }
}

fn not_found(detail: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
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

fn bad_request(detail: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "detail": detail })),
    )
        .into_response()
}

fn payload_too_large(detail: &str) -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({ "detail": detail })),
    )
        .into_response()
}

/// Python `" ".join(text.split())`：按任意空白切分后再用单个空格连接。
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn file_response(path: &Path) -> Response {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            let mut response = Response::new(axum::body::Body::from(bytes));
            if let Ok(value) = mime.as_ref().parse() {
                response.headers_mut().insert(header::CONTENT_TYPE, value);
            }
            response
        }
        Err(_) => not_found("File not found"),
    }
}

// --- 页面 ---

async fn library_view(State(state): State<AppState>) -> Response {
    let books = book::list_books(&state.root);
    let total_chapters: i64 = books.iter().map(|item| item.chapters).sum();
    render(
        &state,
        "library.html",
        context! {
            books => books,
            total_chapters => total_chapters,
            max_import_mb => 200i64,
            max_txt_mb => 50i64,
            max_cover_mb => 8i64,
        },
    )
}

async fn read_first(State(state): State<AppState>, AxPath(book_id): AxPath<String>) -> Response {
    read_page(&state, &book_id, 0, false, None)
}

#[derive(Deserialize, Default)]
struct ReaderQuery {
    mini: Option<String>,
    ratio: Option<String>,
}

async fn read_chapter(
    State(state): State<AppState>,
    AxPath((book_id, chapter_index)): AxPath<(String, i64)>,
    Query(query): Query<ReaderQuery>,
) -> Response {
    if chapter_index < 0 {
        return not_found("Chapter not found");
    }
    let mini = query
        .mini
        .as_deref()
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on" | "t" | "y"
            )
        })
        .unwrap_or(false);
    read_page(&state, &book_id, chapter_index as usize, mini, query.ratio)
}

fn read_page(
    state: &AppState,
    book_id: &str,
    chapter_index: usize,
    mini: bool,
    ratio: Option<String>,
) -> Response {
    let Some(book) = book::load_book(&state.root, book_id) else {
        return not_found("Book not found");
    };
    if chapter_index >= book.spine.len() {
        return not_found("Chapter not found");
    }
    let chapter = match book::chapter_content(&book, chapter_index) {
        Ok(chapter) => chapter,
        Err(err) => return server_error(&format!("章节文件读取失败：{err}")),
    };

    let toc_path = book::find_toc_path(&book.toc, &chapter.href);
    let current_title = toc_path
        .last()
        .cloned()
        .unwrap_or_else(|| book.spine[chapter_index].title.clone());
    let current_title = current_title.trim_start_matches('/').trim().to_string();

    let mut current_volume = String::new();
    if toc_path.len() > 1 {
        let volume = toc_path[0].trim_start_matches('/').trim();
        if !volume.is_empty() && volume != book.metadata.title.trim() {
            current_volume = volume.to_string();
        }
    }

    let prev_idx = chapter_index.checked_sub(1);
    let next_idx = if chapter_index + 1 < book.spine.len() {
        Some(chapter_index + 1)
    } else {
        None
    };
    let prev_title = book::spine_title(&book, prev_idx);
    let next_title = book::spine_title(&book, next_idx);

    if mini {
        let initial_ratio = ratio
            .and_then(|value| value.parse::<f64>().ok())
            .map(|value| value.clamp(0.0, 1.0));
        return render(
            state,
            "mini.html",
            context! {
                book_id => book_id,
                book_title => book.metadata.title.clone(),
                chapter_index => chapter_index,
                chapter_title => current_title,
                total_chapters => book.spine.len(),
                prev_idx => prev_idx,
                next_idx => next_idx,
                chapter_text => chapter.text.clone(),
                initial_ratio => initial_ratio,
            },
        );
    }

    render(
        state,
        "reader.html",
        context! {
            book => book,
            current_chapter => chapter,
            chapter_index => chapter_index,
            book_id => book_id,
            prev_idx => prev_idx,
            next_idx => next_idx,
            current_title => current_title,
            current_volume => current_volume,
            prev_title => prev_title,
            next_title => next_title,
        },
    )
}

async fn serve_cover(State(state): State<AppState>, AxPath(book_id): AxPath<String>) -> Response {
    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Cover not found");
    };
    let Some(path) = book::cover_file(&folder) else {
        return not_found("Cover not found");
    };
    file_response(&path)
}

async fn serve_image(
    State(state): State<AppState>,
    AxPath((book_id, image_name)): AxPath<(String, String)>,
) -> Response {
    let safe_name = Path::new(&image_name)
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Image not found");
    };
    let path = folder.join("images").join(safe_name);
    if !path.is_file() {
        return not_found("Image not found");
    }
    file_response(&path)
}

async fn settings_view(State(state): State<AppState>) -> Response {
    let ai = settings::ai_status(&state.root);
    render(&state, "settings.html", context! { ai => ai })
}

async fn companion_admin_view(State(state): State<AppState>) -> Response {
    let books = book::list_books(&state.root);
    render(&state, "companion_admin.html", context! { books => books })
}

async fn sources_view(State(state): State<AppState>) -> Response {
    render(&state, "sources.html", context! {})
}

// --- API ---

async fn api_ai_settings(State(state): State<AppState>) -> Json<settings::AiStatus> {
    Json(settings::ai_status(&state.root))
}

#[derive(Deserialize, Default)]
struct ChapterQuery {
    chapter: Option<i64>,
}

async fn api_companion(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<ChapterQuery>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let last = book.spine.len().saturating_sub(1) as i64;
    let chapter = query.chapter.unwrap_or(0).clamp(0, last);
    let volume = companion::volume_of(&book, chapter);
    let analyzed = companion::load_state(&book.root, volume.index);
    let cfg = settings::get_ai_settings(&state.root);
    Json(json!({
        "api_configured": !cfg.api_key.is_empty(),
        "model": cfg.model,
        "state": analyzed,
        "volume": { "index": volume.index, "title": volume.title },
        "volumes": companion::get_volumes(&book),
        "analysis": { "status": "idle", "message": "" },
    }))
    .into_response()
}

async fn api_sources() -> Json<serde_json::Value> {
    // 阶段 1：书源存储还没迁移，先返回空列表让页面可渲染
    Json(json!({ "sources": [], "favorites": [] }))
}

// --- 书籍管理（重命名 / 封面 / 删除） ---

async fn rename_book(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    payload: Json<serde_json::Value>,
) -> Response {
    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let title = payload
        .get("title")
        .and_then(|value| value.as_str())
        .map(collapse_whitespace)
        .unwrap_or_default();
    if title.is_empty() {
        return bad_request("书名不能为空");
    }
    if title.chars().count() > 200 {
        return bad_request("书名不能超过 200 个字符");
    }
    if !folder.join("manifest.json").is_file() {
        return bad_request("这本书还是旧版格式，请先运行 migrate_storage.py 迁移后再重命名");
    }
    if let Err(detail) = book::rename_manifest_title(&folder, &title) {
        return server_error(&detail);
    }

    let mut summary = match book::read_summary(&state.root, &book_id) {
        Some(summary) => summary,
        None => match book::load_book(&state.root, &book_id) {
            Some(book) => book::summary_from_book(&book_id, &book),
            None => {
                // 与 Python 端一致：manifest 可读但书籍加载失败时，用 manifest 拼摘要
                let manifest: serde_json::Value = std::fs::read_to_string(folder.join("manifest.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or(serde_json::Value::Null);
                let chapters = manifest
                    .get("chapters")
                    .and_then(|value| value.as_array())
                    .map(|items| items.len() as i64)
                    .unwrap_or(0);
                book::BookSummary {
                    id: book_id.clone(),
                    title: title.clone(),
                    authors: Vec::new(),
                    author: String::new(),
                    chapters,
                    processed_at: manifest
                        .get("processed_at")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    source_file: manifest
                        .get("source_file")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    cover: String::new(),
                    cover_from: String::new(),
                    cover_to: String::new(),
                }
            }
        },
    };
    summary.title = title.clone();
    let _ = book::write_summary(&folder, &summary);

    Json(json!({
        "ok": true,
        "id": book_id,
        "title": title,
        "summary": summary,
    }))
    .into_response()
}

fn cover_ext_from_head(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\xff\xd8\xff") {
        return Some(".jpg");
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some(".gif");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some(".webp");
    }
    None
}

async fn upload_cover(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    mut multipart: Multipart,
) -> Response {
    use std::io::Write;

    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let mut tmp = match tempfile::NamedTempFile::new_in(&folder) {
        Ok(tmp) => tmp,
        Err(err) => return server_error(&format!("创建临时文件失败：{err}")),
    };

    let mut size = 0usize;
    let mut head: Vec<u8> = Vec::with_capacity(12);
    let mut found = false;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => return bad_request(&format!("上传请求格式无效：{err}")),
        };
        if field.name() != Some("file") {
            continue;
        }
        found = true;
        let mut field = field;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    size += chunk.len();
                    if size > MAX_COVER_BYTES {
                        return payload_too_large(&format!(
                            "封面图片不能超过 {} MB",
                            MAX_COVER_BYTES / (1024 * 1024)
                        ));
                    }
                    let need = 12usize.saturating_sub(head.len());
                    if need > 0 {
                        head.extend_from_slice(&chunk[..chunk.len().min(need)]);
                    }
                    if let Err(err) = tmp.write_all(&chunk) {
                        return server_error(&format!("写入封面失败：{err}"));
                    }
                }
                Ok(None) => break,
                Err(err) => return bad_request(&format!("读取上传内容失败：{err}")),
            }
        }
        break;
    }
    if !found {
        return bad_request("缺少封面文件");
    }
    if size == 0 {
        return bad_request("封面图片是空的");
    }
    let Some(ext) = cover_ext_from_head(&head) else {
        return bad_request("只支持 JPG / PNG / WEBP / GIF 图片");
    };

    let target = folder.join(format!("cover{ext}"));
    if let Err(err) = tmp.persist(&target) {
        return server_error(&format!("保存封面失败：{}", err.error));
    }
    for other in book::COVER_EXTS {
        if other != ext {
            let _ = std::fs::remove_file(folder.join(format!("cover{other}")));
        }
    }
    Json(json!({
        "ok": true,
        "cover": format!(
            "/read/{}/cover?v={}",
            book::quote_id(&book_id),
            book::cover_version(&target)
        ),
    }))
    .into_response()
}

async fn delete_cover(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
) -> Response {
    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let mut removed = false;
    for ext in book::COVER_EXTS {
        if std::fs::remove_file(folder.join(format!("cover{ext}"))).is_ok() {
            removed = true;
        }
    }
    Json(json!({ "ok": true, "removed": removed })).into_response()
}

async fn delete_book(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
) -> Response {
    let Some(folder) = book::book_dir(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let _guard = state.import_lock.lock().await;
    match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&folder)).await {
        Ok(Ok(())) => Json(json!({ "ok": true, "id": book_id })).into_response(),
        Ok(Err(err)) => server_error(&format!("删除失败：{err}")),
        Err(err) => server_error(&format!("删除任务失败：{err}")),
    }
}

async fn batch_delete_books(
    State(state): State<AppState>,
    payload: Json<serde_json::Value>,
) -> Response {
    let ids = match payload.get("ids").and_then(|value| value.as_array()) {
        Some(items) if !items.is_empty() => items,
        _ => return bad_request("请选择要删除的书籍"),
    };
    let mut unique: Vec<String> = Vec::new();
    for item in ids {
        let Some(id) = item.as_str() else {
            return bad_request("书籍 ID 无效");
        };
        if id.trim().is_empty() {
            return bad_request("书籍 ID 无效");
        }
        if !unique.iter().any(|existing| existing == id) {
            unique.push(id.to_string());
        }
    }
    if unique.len() > MAX_BATCH_DELETE {
        return bad_request(&format!("一次最多删除 {MAX_BATCH_DELETE} 本书"));
    }

    let _guard = state.import_lock.lock().await;
    let mut deleted: Vec<String> = Vec::new();
    let mut failed: Vec<serde_json::Value> = Vec::new();
    for book_id in unique {
        let Some(folder) = book::book_dir(&state.root, &book_id) else {
            failed.push(json!({ "id": book_id, "detail": "书籍不存在，可能已被删除" }));
            continue;
        };
        let path = folder.clone();
        match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await {
            Ok(Ok(())) => deleted.push(book_id),
            Ok(Err(err)) => {
                failed.push(json!({ "id": book_id, "detail": format!("删除失败：{err}") }))
            }
            Err(err) => {
                failed.push(json!({ "id": book_id, "detail": format!("删除失败：{err}") }))
            }
        }
    }
    Json(json!({
        "ok": failed.is_empty(),
        "deleted": deleted,
        "failed": failed,
    }))
    .into_response()
}

async fn not_implemented() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "detail": "该接口尚未迁移到 Rust 后端（阶段 1）" })),
    )
        .into_response()
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(library_view))
        .route("/read/{book_id}", get(read_first))
        .route("/read/{book_id}/cover", get(serve_cover))
        .route(
            "/read/{book_id}/images/{image_name}",
            get(serve_image),
        )
        .route("/read/{book_id}/{chapter_index}", get(read_chapter))
        .route("/settings", get(settings_view))
        .route("/companion", get(companion_admin_view))
        .route("/sources", get(sources_view))
        .route("/api/settings/ai", get(api_ai_settings).post(not_implemented))
        .route("/api/companion/{book_id}", get(api_companion))
        .route(
            "/api/companion/{book_id}/analyze",
            post(not_implemented),
        )
        .route(
            "/api/companion/{book_id}/characters",
            post(not_implemented),
        )
        .route(
            "/api/companion/{book_id}/characters/{name}",
            delete(not_implemented),
        )
        .route(
            "/api/companion/{book_id}/relationships",
            post(not_implemented).delete(not_implemented),
        )
        .route("/api/sources", get(api_sources))
        .route("/api/sources/import", post(not_implemented))
        .route("/api/sources/search", get(not_implemented))
        .route("/api/sources/favorites", post(not_implemented))
        .route(
            "/api/sources/favorites/{favorite_id}",
            delete(not_implemented),
        )
        .route("/api/sources/download", post(not_implemented))
        .route(
            "/api/sources/download/{job_id}",
            get(not_implemented),
        )
        .route("/api/books/import", post(import::import_book))
        .route("/api/books/batch-delete", post(batch_delete_books))
        .route("/api/books/{book_id}/rename", post(rename_book))
        .route(
            "/api/books/{book_id}/cover",
            post(upload_cover).delete(delete_cover),
        )
        .route("/api/books/{book_id}", delete(delete_book))
        // 导入 200 MB 上限在这里兜底，具体扩展名的更严格限制在流式读取时判断
        .layer(DefaultBodyLimit::max(MAX_IMPORT_BYTES + 1024 * 1024))
        .with_state(state)
}

#[tokio::main]
async fn main() {
    let root = find_root();
    if !root.join("templates").join("reader.html").is_file() {
        eprintln!(
            "找不到 templates/reader.html，请在仓库根目录运行，或设置 READER3_REPO 指向项目目录。"
        );
        std::process::exit(1);
    }
    let env = load_templates(&root);
    let state = AppState {
        root: Arc::new(root),
        env: Arc::new(env),
        import_lock: Arc::new(tokio::sync::Mutex::new(())),
    };

    let port: u16 = std::env::var("READER3_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8123);
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let app = router(state);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("无法监听 {addr}：{err}");
            std::process::exit(1);
        }
    };
    println!("Starting server at http://127.0.0.1:{port}");
    if let Err(err) = axum::serve(listener, app).await {
        eprintln!("服务退出：{err}");
    }
}
