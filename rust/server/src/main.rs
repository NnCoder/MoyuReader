//! reader3 的 Rust 后端。
//!
//! 目标是与 server.py 保持同一套 URL、模板与数据格式：书库页、阅读页、封面/图片、
//! 设置页、伴读管理页、书籍管理（重命名/封面/删除/批量删除）、TXT / EPUB 导入、
//! 远程书源（导入/搜索/收藏/下载任务）已迁移；伴读分析与 AI 设置写入等接口暂时返回 501。

mod book;
mod book_source;
mod companion;
mod epub_import;
mod epub_util;
mod html;
mod html_entities;
mod import;
mod settings;
mod soup;
mod source_download;
mod source_rules;
mod source_store;
mod store;
mod text;
mod txt_import;
mod zlibrary;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{DefaultBodyLimit, Multipart, Path as AxPath, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Json, Response},
    routing::{delete, get, post},
    Router,
};
use minijinja::{context, AutoEscape, Environment};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

use book_source::RemoteBook;
use source_rules::py_truthy;

const TEMPLATES: [&str; 7] = [
    "library.html",
    "reader.html",
    "mini.html",
    "settings.html",
    "companion_admin.html",
    "sources.html",
    "zlibrary.html",
];

const MAX_IMPORT_BYTES: usize = 200 * 1024 * 1024;
const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
const MAX_BATCH_DELETE: usize = 200;
const SOURCE_JOB_TTL: f64 = 3600.0;

#[derive(Clone)]
struct SourceJob {
    job_id: String,
    status: String,
    book_id: String,
    title: String,
    source: String,
    done: usize,
    total: usize,
    message: String,
    error: String,
    chapters: Option<usize>,
    started_ts: f64,
}

impl SourceJob {
    fn snapshot(&self) -> Value {
        let mut map = Map::new();
        map.insert("job_id".to_string(), Value::String(self.job_id.clone()));
        map.insert("status".to_string(), Value::String(self.status.clone()));
        map.insert("book_id".to_string(), Value::String(self.book_id.clone()));
        map.insert("title".to_string(), Value::String(self.title.clone()));
        map.insert("source".to_string(), Value::String(self.source.clone()));
        map.insert("done".to_string(), json!(self.done));
        map.insert("total".to_string(), json!(self.total));
        map.insert("message".to_string(), Value::String(self.message.clone()));
        map.insert("error".to_string(), Value::String(self.error.clone()));
        if let Some(chapters) = self.chapters {
            map.insert("chapters".to_string(), json!(chapters));
        }
        Value::Object(map)
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) root: Arc<PathBuf>,
    pub(crate) env: Arc<Environment<'static>>,
    /// 与 server.py 的 `_IMPORT_LOCK` 对应：导入/删除/批量删除互斥。
    pub(crate) import_lock: Arc<tokio::sync::Mutex<()>>,
    /// 与 server.py 的 `_SOURCE_JOBS` 对应：远程书源下载任务。
    source_jobs: Arc<Mutex<HashMap<String, SourceJob>>>,
    /// Z-Library 下载任务（与远程书源任务分开管理）。
    zlibrary_jobs: Arc<Mutex<HashMap<String, SourceJob>>>,
}

fn conflict(detail: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "detail": detail })),
    )
        .into_response()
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

// --- 远程书源 ---

fn source_text(value: Option<&Value>, limit: usize) -> String {
    match value {
        Some(Value::String(text)) => text.trim().chars().take(limit).collect(),
        _ => String::new(),
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn prune_job_map(jobs: &Arc<Mutex<HashMap<String, SourceJob>>>) {
    let cutoff = now_secs() - SOURCE_JOB_TTL;
    if let Ok(mut jobs) = jobs.lock() {
        jobs.retain(|_, job| {
            job.status == "running" || job.started_ts >= cutoff
        });
    }
}

fn prune_source_jobs(state: &AppState) {
    prune_job_map(&state.source_jobs);
    prune_job_map(&state.zlibrary_jobs);
}

fn map_downloading_book(jobs: &Arc<Mutex<HashMap<String, SourceJob>>>, book_id: &str) -> bool {
    jobs.lock()
        .map(|jobs| {
            jobs.values()
                .any(|job| job.book_id == book_id && job.status == "running")
        })
        .unwrap_or(false)
}

fn downloading_book(state: &AppState, book_id: &str) -> bool {
    map_downloading_book(&state.source_jobs, book_id)
        || map_downloading_book(&state.zlibrary_jobs, book_id)
}

fn random_job_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha1::new();
    hasher.update(
        format!("{nanos}:{counter}:{}", std::process::id()).as_bytes(),
    );
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

async fn api_sources(State(state): State<AppState>) -> Json<Value> {
    prune_source_jobs(&state);
    let result = tokio::task::spawn_blocking(|| {
        json!({
            "sources": book_source::list_sources(),
            "favorites": book_source::list_favorites(),
        })
    })
    .await
    .unwrap_or_else(|_| json!({ "sources": [], "favorites": [] }));
    Json(result)
}

async fn import_sources(payload: Json<Value>) -> Response {
    let url = source_text(payload.get("url"), 1000);
    match tokio::task::spawn_blocking(move || book_source::import_source_list(&url)).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("导入失败：{err}")),
    }
}

#[derive(Deserialize, Default)]
struct SourceSearchQuery {
    q: Option<String>,
    source: Option<String>,
    name: Option<String>,
    page: Option<i64>,
}

async fn search_sources(Query(query): Query<SourceSearchQuery>) -> Response {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.is_empty() {
        return bad_request("请输入搜索关键词");
    }
    if q.chars().count() > 100 {
        return bad_request("关键词过长");
    }
    let page = query.page.unwrap_or(1).clamp(1, 50);
    let source = query.source.unwrap_or_default();
    let name = source_text(
        query.name.as_ref().map(|value| Value::String(value.clone())).as_ref(),
        200,
    );
    match tokio::task::spawn_blocking(move || {
        book_source::search_all(&q, page, &source, &name)
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("搜索失败：{err}")),
    }
}

async fn save_source_favorite(payload: Json<Value>) -> Response {
    let payload = payload.0;
    match tokio::task::spawn_blocking(move || book_source::add_favorite(&payload)).await {
        Ok(Ok(record)) => Json(record).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("保存收藏失败：{err}")),
    }
}

async fn delete_source_favorite(AxPath(favorite_id): AxPath<String>) -> Response {
    match tokio::task::spawn_blocking(move || book_source::remove_favorite(&favorite_id)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(err)) => not_found(&err.0),
        Err(err) => server_error(&format!("删除收藏失败：{err}")),
    }
}

async fn start_source_download(
    State(state): State<AppState>,
    payload: Json<Value>,
) -> Response {
    let payload = payload.0;
    let source_url = source_text(payload.get("source_url"), 500);
    let book_url = source_text(payload.get("book_url"), 1500);
    let title_value = match payload.get("title") {
        Some(value) if py_truthy(value) => Some(value),
        _ => payload.get("name"),
    };
    let title = source_text(title_value, 160);
    if source_url.is_empty() || book_url.is_empty() || title.is_empty() {
        return bad_request("书源、书籍链接和书名不能为空");
    }
    if let Err(err) = book_source::validate_url(&book_url) {
        return bad_request(&err.0);
    }
    let source_name = source_text(payload.get("source_name"), 200);
    let source = match book_source::get_source(&source_url, &source_name) {
        Ok(source) => source,
        Err(err) => return bad_request(&err.0),
    };
    let (supported, reason) = source.support_status();
    if !supported {
        let detail = if reason.is_empty() {
            "该源不支持下载".to_string()
        } else {
            reason
        };
        return bad_request(&detail);
    }

    let book_id = book_source::book_id_for_title(&title);
    let output_dir = state.root.join(&book_id);
    if output_dir.is_dir() {
        return conflict(&format!("书库中已存在「{}」", title));
    }
    if downloading_book(&state, &book_id) {
        return conflict("这本书正在下载中");
    }

    let remote_book = RemoteBook {
        source_url: source.url(),
        source_name: source.name(),
        name: title.clone(),
        author: source_text(payload.get("author"), 200),
        book_url,
        cover_url: source_text(payload.get("cover_url"), 1500),
        intro: source_text(payload.get("intro"), 4000),
        kind: source_text(payload.get("kind"), 200),
        word_count: source_text(payload.get("word_count"), 100),
        last_chapter: source_text(payload.get("last_chapter"), 300),
        extra: match payload.get("extra") {
            Some(Value::Object(map)) => Value::Object(map.clone()),
            _ => Value::Object(Map::new()),
        },
    };

    let job_id = random_job_id();
    let source_label = source.name();
    let job = SourceJob {
        job_id: job_id.clone(),
        status: "running".to_string(),
        book_id: book_id.clone(),
        title: title.clone(),
        source: source_label,
        done: 0,
        total: 0,
        message: "正在解析目录…".to_string(),
        error: String::new(),
        chapters: None,
        started_ts: now_secs(),
    };
    if let Ok(mut jobs) = state.source_jobs.lock() {
        jobs.insert(job_id.clone(), job);
    }

    let jobs = state.source_jobs.clone();
    let thread_job_id = job_id.clone();
    std::thread::spawn(move || {
        let progress = |done: usize, total: usize, message: &str| {
            if let Ok(mut jobs) = jobs.lock() {
                if let Some(job) = jobs.get_mut(&thread_job_id) {
                    job.done = done;
                    job.total = total;
                    job.message = message.to_string();
                }
            }
        };
        let outcome =
            source_download::download_book(&source, &remote_book, &output_dir, Some(&progress));
        if let Ok(mut jobs) = jobs.lock() {
            if let Some(job) = jobs.get_mut(&thread_job_id) {
                match outcome {
                    Ok(result) => {
                        let chapters = result.chapters.len();
                        job.status = "done".to_string();
                        job.done = chapters;
                        job.total = chapters;
                        job.message = format!("下载完成，共 {chapters} 章");
                        job.chapters = Some(chapters);
                    }
                    Err(err) => {
                        job.status = "error".to_string();
                        job.error = err.0;
                        job.message = "下载失败".to_string();
                    }
                }
            }
        }
    });

    Json(json!({
        "job_id": job_id,
        "book_id": book_id,
        "title": title,
    }))
    .into_response()
}

async fn source_download_status(
    State(state): State<AppState>,
    AxPath(job_id): AxPath<String>,
) -> Response {
    prune_source_jobs(&state);
    let snapshot = state
        .source_jobs
        .lock()
        .ok()
        .and_then(|jobs| jobs.get(&job_id).map(SourceJob::snapshot));
    match snapshot {
        Some(job) => Json(job).into_response(),
        None => not_found("下载任务不存在或已过期"),
    }
}

// --- Z-Library（独立于远程书源） ---

async fn zlibrary_view(State(state): State<AppState>) -> Response {
    render(&state, "zlibrary.html", context! {})
}

async fn api_zlibrary_settings(State(state): State<AppState>) -> Response {
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || zlibrary::settings_status(&root)).await {
        Ok(status) => Json(status).into_response(),
        Err(err) => server_error(&format!("读取 Z-Library 设置失败：{err}")),
    }
}

async fn update_zlibrary_settings(
    State(state): State<AppState>,
    payload: Json<Value>,
) -> Response {
    let root = state.root.clone();
    let payload = payload.0;
    match tokio::task::spawn_blocking(move || zlibrary::update_settings(&root, &payload)).await {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("保存 Z-Library 设置失败：{err}")),
    }
}

async fn test_zlibrary(State(state): State<AppState>) -> Response {
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || zlibrary::test_connection(&root)).await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("连接测试失败：{err}")),
    }
}

#[derive(Deserialize, Default)]
struct ZlibrarySearchQuery {
    q: Option<String>,
    page: Option<i64>,
}

async fn search_zlibrary(
    State(state): State<AppState>,
    Query(query): Query<ZlibrarySearchQuery>,
) -> Response {
    let q = query.q.unwrap_or_default().trim().to_string();
    if q.is_empty() {
        return bad_request("请输入搜索关键词");
    }
    if q.chars().count() > 100 {
        return bad_request("关键词过长");
    }
    let page = query.page.unwrap_or(1).clamp(1, 50);
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || zlibrary::search(&root, &q, page)).await {
        Ok(Ok(result)) => Json(result).into_response(),
        Ok(Err(err)) => bad_request(&err.0),
        Err(err) => server_error(&format!("搜索失败：{err}")),
    }
}

async fn start_zlibrary_download(
    State(state): State<AppState>,
    payload: Json<Value>,
) -> Response {
    let payload = payload.0;
    let title = source_text(payload.get("title"), 160);
    let book_url = source_text(payload.get("book_url"), 2000);
    if title.is_empty() || book_url.is_empty() {
        return bad_request("书名和书籍链接不能为空");
    }
    if let Err(err) = book_source::validate_url(&book_url) {
        return bad_request(&err.0);
    }

    let book_id = book_source::book_id_for_title(&title);
    let output_dir = state.root.join(&book_id);
    if output_dir.is_dir() {
        return conflict(&format!("书库中已存在「{}」", title));
    }
    if downloading_book(&state, &book_id) {
        return conflict("这本书正在下载中");
    }

    let job_id = random_job_id();
    let job = SourceJob {
        job_id: job_id.clone(),
        status: "running".to_string(),
        book_id: book_id.clone(),
        title: title.clone(),
        source: "Z-Library".to_string(),
        done: 0,
        total: 4,
        message: "正在打开书籍页面…".to_string(),
        error: String::new(),
        chapters: None,
        started_ts: now_secs(),
    };
    if let Ok(mut jobs) = state.zlibrary_jobs.lock() {
        jobs.insert(job_id.clone(), job);
    }

    let jobs = state.zlibrary_jobs.clone();
    let thread_job_id = job_id.clone();
    let root = state.root.clone();
    let thread_book_id = book_id.clone();
    let thread_title = title.clone();
    let thread_book_url = book_url;
    std::thread::spawn(move || {
        let progress = |done: usize, total: usize, message: &str| {
            if let Ok(mut jobs) = jobs.lock() {
                if let Some(job) = jobs.get_mut(&thread_job_id) {
                    job.done = done;
                    job.total = total;
                    job.message = message.to_string();
                }
            }
        };
        let outcome = zlibrary::download_and_import(
            &root,
            &thread_book_id,
            &thread_title,
            &thread_book_url,
            &progress,
        );
        if let Ok(mut jobs) = jobs.lock() {
            if let Some(job) = jobs.get_mut(&thread_job_id) {
                match outcome {
                    Ok(result) => {
                        job.status = "done".to_string();
                        job.done = 4;
                        job.total = 4;
                        job.message = format!("下载完成，共 {} 章", result.chapters);
                        job.chapters = Some(result.chapters);
                    }
                    Err(err) => {
                        job.status = "error".to_string();
                        job.error = err.0;
                        job.message = "下载失败".to_string();
                    }
                }
            }
        }
    });

    Json(json!({
        "job_id": job_id,
        "book_id": book_id,
        "title": title,
    }))
    .into_response()
}

async fn zlibrary_download_status(
    State(state): State<AppState>,
    AxPath(job_id): AxPath<String>,
) -> Response {
    prune_source_jobs(&state);
    let snapshot = state
        .zlibrary_jobs
        .lock()
        .ok()
        .and_then(|jobs| jobs.get(&job_id).map(SourceJob::snapshot));
    match snapshot {
        Some(job) => Json(job).into_response(),
        None => not_found("下载任务不存在或已过期"),
    }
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
    if downloading_book(&state, &book_id) {
        return conflict("这本书正在下载中，暂时无法删除");
    }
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
        if downloading_book(&state, &book_id) {
            failed.push(json!({ "id": book_id, "detail": "正在下载中，暂时无法删除" }));
            continue;
        }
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
        .route("/zlibrary", get(zlibrary_view))
        .route(
            "/api/zlibrary/settings",
            get(api_zlibrary_settings).post(update_zlibrary_settings),
        )
        .route("/api/zlibrary/test", get(test_zlibrary))
        .route("/api/zlibrary/search", get(search_zlibrary))
        .route("/api/zlibrary/download", post(start_zlibrary_download))
        .route(
            "/api/zlibrary/download/{job_id}",
            get(zlibrary_download_status),
        )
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
        .route("/api/sources/import", post(import_sources))
        .route("/api/sources/search", get(search_sources))
        .route("/api/sources/favorites", post(save_source_favorite))
        .route(
            "/api/sources/favorites/{favorite_id}",
            delete(delete_source_favorite),
        )
        .route("/api/sources/download", post(start_source_download))
        .route(
            "/api/sources/download/{job_id}",
            get(source_download_status),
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
        source_jobs: Arc::new(Mutex::new(HashMap::new())),
        zlibrary_jobs: Arc::new(Mutex::new(HashMap::new())),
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
