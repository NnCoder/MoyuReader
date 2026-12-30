//! reader3 的 Rust 后端。
//!
//! 目标是与 server.py 保持同一套 URL、模板与数据格式：书库页、阅读页、封面/图片、
//! 设置页、伴读管理页、书籍管理（重命名/封面/删除/批量删除）、TXT / EPUB 导入、
//! 远程书源（导入/搜索/收藏/下载任务）、AI 伴读（状态读取/增量分析/手动 CRUD）、
//! AI 设置写入均已迁移。

mod book;
mod book_source;
mod companion;
mod deepseek;
mod epub_import;
mod epub_util;
mod html;
mod html_entities;
mod import;
mod legacy;
mod pdf_import;
mod s3_client;
mod settings;
mod soup;
mod source_download;
mod source_rules;
mod source_store;
mod store;
mod sync;
mod text;
mod txt_import;
mod webdav_client;
mod zlibrary;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use serde::{Deserialize, Serialize};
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
    /// 用于判断“同一本书是否正在下载”的稳定键（源 URL + 书 URL），
    /// 与随机 book_id 解耦，避免重复下载。
    dedup_key: String,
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
struct AnalysisJob {
    id: u64,
    status: String,
    message: String,
    volume_index: i64,
    running: bool,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Serialize, Default)]
struct UpdateInstallJob {
    status: String, // "idle" | "downloading" | "installing" | "ready_android" | "error"
    downloaded_bytes: u64,
    total_bytes: u64,
    file_path: String,
    message: String,
    error: String,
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
    /// 与 server.py 的 `_ANALYSIS_JOBS` / `_TARGETS` 对应：AI 伴读后台任务。
    analysis_jobs: Arc<Mutex<HashMap<String, AnalysisJob>>>,
    analysis_targets: Arc<Mutex<HashMap<String, i64>>>,
    analysis_seq: Arc<AtomicU64>,
    lan_session: Arc<Mutex<Option<sync::LanSessionHandle>>>,
    update_job: Arc<Mutex<UpdateInstallJob>>,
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
        let source = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => embedded_template(name)
                .unwrap_or_else(|| panic!("读取模板 {} 失败", path.display()))
                .to_string(),
        };
        // Jinja2 的 universal newlines 会把 CRLF 归一成 LF，这里保持一致
        let source = source.replace("\r\n", "\n").replace('\r', "\n");
        env.add_template_owned(name.to_string(), source)
            .unwrap_or_else(|err| panic!("注册模板 {name} 失败：{err}"));
    }
    env
}

/// 模板编译进二进制：Android 等没有 templates/ 目录的宿主直接使用内置副本。
fn embedded_template(name: &str) -> Option<&'static str> {
    Some(match name {
        "library.html" => include_str!("../../../templates/library.html"),
        "reader.html" => include_str!("../../../templates/reader.html"),
        "mini.html" => include_str!("../../../templates/mini.html"),
        "settings.html" => include_str!("../../../templates/settings.html"),
        "companion_admin.html" => include_str!("../../../templates/companion_admin.html"),
        "sources.html" => include_str!("../../../templates/sources.html"),
        "zlibrary.html" => include_str!("../../../templates/zlibrary.html"),
        _ => return None,
    })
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

async fn save_ai_settings(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Response {
    match settings::update_ai_settings(
        &state.root,
        payload.get("api_key"),
        payload.get("model"),
        payload.get("base_url"),
    ) {
        Ok(status) => Json(status).into_response(),
        Err(err) => bad_request(&err),
    }
}

fn sync_status_json(root: &Path) -> Value {
    let status = settings::sync_status(root);
    let mut val = serde_json::to_value(status).unwrap_or_else(|_| json!({}));
    let port: u16 = std::env::var("READER3_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8123);
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "lan_web_url".to_string(),
            Value::String(sync::lan_web_url(port)),
        );
    }
    val
}

async fn api_sync_settings(State(state): State<AppState>) -> Json<Value> {
    Json(sync_status_json(&state.root))
}

async fn save_sync_settings(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Response {
    match settings::update_sync_settings(&state.root, &payload) {
        Ok(_) => Json(sync_status_json(&state.root)).into_response(),
        Err(err) => bad_request(&err),
    }
}

async fn api_sync_test(State(state): State<AppState>) -> Response {
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || sync::test_connection(&root)).await {
        Ok(Ok(())) => Json(json!({ "ok": true, "message": "连接成功" })).into_response(),
        Ok(Err(err)) => bad_request(&err),
        Err(err) => server_error(&format!("测试连接失败：{err}")),
    }
}

async fn api_sync_run(State(state): State<AppState>) -> Response {
    let _guard = state.import_lock.lock().await;
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || sync::run_sync(&root)).await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(err)) => bad_request(&err),
        Err(err) => server_error(&format!("同步失败：{err}")),
    }
}

async fn api_sync_client_state_get(State(state): State<AppState>) -> Json<sync::LocalSyncState> {
    Json(sync::load_local_state(&state.root))
}

async fn api_sync_client_state_post(
    State(state): State<AppState>,
    Json(payload): Json<sync::LocalSyncState>,
) -> Response {
    match sync::merge_client_state(&state.root, &payload) {
        Ok(merged) => Json(merged).into_response(),
        Err(err) => server_error(&err),
    }
}

#[derive(Deserialize, Default)]
struct ConfigBundleQuery {
    include_ai: Option<bool>,
    qr: Option<bool>,
}

async fn api_sync_config_export(
    State(state): State<AppState>,
    Query(q): Query<ConfigBundleQuery>,
) -> Response {
    let include_ai = q.include_ai.unwrap_or(true);
    let bundle = settings::export_config_bundle(&state.root, include_ai);
    if q.qr.unwrap_or(false) {
        let compact = match serde_json::to_string(&bundle) {
            Ok(s) => s,
            Err(err) => return server_error(&format!("序列化配置失败：{err}")),
        };
        match sync::render_qr_svg(&compact) {
            Ok(qr_svg) => Json(json!({
                "ok": true,
                "bundle": bundle,
                "qr_payload": compact,
                "qr_svg": qr_svg,
            }))
            .into_response(),
            Err(err) => bad_request(&err),
        }
    } else {
        Json(json!({
            "ok": true,
            "bundle": bundle,
        }))
        .into_response()
    }
}

async fn api_sync_config_import(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Response {
    match settings::import_config_bundle(&state.root, &payload) {
        Ok((sync_st, ai_st)) => Json(json!({
            "ok": true,
            "sync": sync_st,
            "ai": ai_st,
        }))
        .into_response(),
        Err(err) => bad_request(&err),
    }
}

#[derive(Deserialize, Default)]
struct LanSessionReq {
    include_ai: Option<bool>,
}

async fn api_sync_lan_session(
    State(state): State<AppState>,
    payload: Option<Json<LanSessionReq>>,
) -> Response {
    let include_ai = payload.and_then(|p| p.0.include_ai).unwrap_or(true);
    match sync::start_lan_session(state.root.clone(), include_ai, state.lan_session.clone()).await {
        Ok(info) => Json(json!({ "ok": true, "session": info })).into_response(),
        Err(err) => server_error(&err),
    }
}

async fn api_sync_lan_discover(State(state): State<AppState>) -> Response {
    let self_url = state
        .lan_session
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|h| h.url.clone()));
    match tokio::task::spawn_blocking(move || sync::discover_lan_peers(1000, self_url.as_deref()))
        .await
    {
        Ok(Ok(peers)) => Json(json!({ "ok": true, "peers": peers })).into_response(),
        Ok(Err(err)) => server_error(&err),
        Err(err) => server_error(&format!("扫描局域网设备失败：{err}")),
    }
}

async fn api_sync_decode_qr(body: axum::body::Bytes) -> Response {
    if body.is_empty() {
        return bad_request("缺少二维码图片数据");
    }
    match tokio::task::spawn_blocking(move || sync::decode_qr_image(&body)).await {
        Ok(Ok(text)) => Json(json!({ "ok": true, "text": text })).into_response(),
        Ok(Err(err)) => bad_request(&err),
        Err(err) => server_error(&format!("解码二维码失败：{err}")),
    }
}

#[derive(Deserialize)]
struct LanPullReq {
    url: String,
    token: String,
}

async fn api_sync_lan_pull(
    State(state): State<AppState>,
    Json(req): Json<LanPullReq>,
) -> Response {
    let _guard = state.import_lock.lock().await;
    let root = state.root.clone();
    match tokio::task::spawn_blocking(move || sync::pull_from_lan(&root, &req.url, &req.token)).await
    {
        Ok(Ok(report)) => Json(json!({
            "ok": true,
            "report": report,
            "sync": settings::sync_status(&state.root),
            "ai": settings::ai_status(&state.root),
        }))
        .into_response(),
        Ok(Err(err)) => bad_request(&err),
        Err(err) => server_error(&format!("局域网拉取任务失败：{err}")),
    }
}

fn current_app_version() -> &'static str {
    option_env!("READER3_APP_VERSION")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next().unwrap_or(clean);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

fn fetch_latest_release() -> Result<Value, String> {
    let url = std::env::var("READER3_UPDATE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.github.com/repos/NnCoder/MoyuReader/releases/latest".to_string());
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent("MoyuReader")
        .build()
        .map_err(|e| format!("初始化网络客户端失败：{e}"))?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("检查更新失败（请检查网络连接）：{e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        let current = current_app_version();
        return Ok(json!({
            "ok": true,
            "platform": std::env::consts::OS,
            "current_version": current,
            "latest_version": "",
            "has_update": false,
            "notes": "",
            "release_url": "https://github.com/NnCoder/MoyuReader/releases",
            "apk_url": "",
            "windows_url": "",
        }));
    }
    if !resp.status().is_success() {
        return Err(format!("获取版本信息失败（HTTP {}）", resp.status()));
    }
    let bytes = resp.bytes().map_err(|e| format!("读取更新响应失败：{e}"))?;
    let release: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("解析版本信息失败：{e}"))?;

    let current = current_app_version();
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let latest = tag.trim_start_matches(['v', 'V']);
    let has_update = !latest.is_empty() && is_newer_version(current, latest);
    let notes = release
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let release_url = release
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("https://github.com/NnCoder/MoyuReader/releases")
        .to_string();

    let mut apk_url = String::new();
    let mut windows_url = String::new();
    if let Some(assets) = release.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let name = asset
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let dl = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if dl.is_empty() {
                continue;
            }
            if apk_url.is_empty() && name.ends_with(".apk") {
                apk_url = dl.to_string();
            } else if windows_url.is_empty() && (name.ends_with(".exe") || name.ends_with(".msi"))
            {
                windows_url = dl.to_string();
            }
        }
    }

    Ok(json!({
        "ok": true,
        "platform": std::env::consts::OS,
        "current_version": current,
        "latest_version": latest,
        "has_update": has_update,
        "notes": notes,
        "release_url": release_url,
        "apk_url": apk_url,
        "windows_url": windows_url,
    }))
}

async fn api_check_update() -> Response {
    match tokio::task::spawn_blocking(fetch_latest_release).await {
        Ok(Ok(val)) => Json(val).into_response(),
        Ok(Err(err)) => bad_request(&err),
        Err(err) => server_error(&format!("检查更新任务失败：{err}")),
    }
}

#[derive(Deserialize, Default)]
struct InstallUpdateReq {
    url: Option<String>,
}

fn set_update_job<F: FnOnce(&mut UpdateInstallJob)>(slot: &Arc<Mutex<UpdateInstallJob>>, f: F) {
    if let Ok(mut guard) = slot.lock() {
        f(&mut guard);
    }
}

fn download_update_blocking(
    root: &Path,
    slot: Arc<Mutex<UpdateInstallJob>>,
    explicit_url: Option<String>,
) {
    let url = match explicit_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(u) => u,
        None => match fetch_latest_release() {
            Ok(info) => {
                let key = if cfg!(target_os = "android") {
                    "apk_url"
                } else {
                    "windows_url"
                };
                info.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string()
            }
            Err(err) => {
                set_update_job(&slot, |j| {
                    j.status = "error".to_string();
                    j.error = err;
                });
                return;
            }
        },
    };

    if !url.starts_with("https://") && !url.starts_with("http://") {
        set_update_job(&slot, |j| {
            j.status = "error".to_string();
            j.error = "未找到当前平台的安装包下载地址".to_string();
        });
        return;
    }

    // 防止前端 UA 模拟（如桌面端 DevTools 手机模式）传入错误平台的安装包地址。
    let url_path_lower = url
        .split(['?', '#'])
        .next()
        .unwrap_or(&url)
        .to_ascii_lowercase();
    if cfg!(target_os = "windows") && url_path_lower.ends_with(".apk") {
        set_update_job(&slot, |j| {
            j.status = "error".to_string();
            j.error = "当前为 Windows 客户端，无法安装 Android APK 安装包".to_string();
        });
        return;
    }
    if cfg!(target_os = "android")
        && (url_path_lower.ends_with(".exe") || url_path_lower.ends_with(".msi"))
    {
        set_update_job(&slot, |j| {
            j.status = "error".to_string();
            j.error = "当前为 Android 客户端，无法安装 Windows 安装包".to_string();
        });
        return;
    }

    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .user_agent("MoyuReader")
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("初始化下载客户端失败：{e}");
            });
            return;
        }
    };

    let mut resp = match client.get(&url).send() {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let status = r.status();
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("下载安装包失败（HTTP {status}）");
            });
            return;
        }
        Err(e) => {
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("下载安装包失败：{e}");
            });
            return;
        }
    };

    let total = resp.content_length().unwrap_or(0);
    let dest_path = if cfg!(target_os = "android") {
        root.join("update.apk")
    } else {
        std::env::temp_dir().join("MoyuReader-setup-update.exe")
    };
    if let Some(parent) = dest_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_path = dest_path.with_extension("part");

    let mut file = match std::fs::File::create(&tmp_path) {
        Ok(f) => f,
        Err(e) => {
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("创建临时安装包失败：{e}");
            });
            return;
        }
    };

    set_update_job(&slot, |j| {
        j.total_bytes = total;
        j.downloaded_bytes = 0;
        j.message = "正在下载更新包…".to_string();
    });

    use std::io::{Read, Write};
    let mut buf = [0u8; 65536];
    let mut downloaded = 0u64;
    loop {
        match resp.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = file.write_all(&buf[..n]) {
                    set_update_job(&slot, |j| {
                        j.status = "error".to_string();
                        j.error = format!("写入安装包失败：{e}");
                    });
                    return;
                }
                downloaded += n as u64;
                set_update_job(&slot, |j| {
                    j.downloaded_bytes = downloaded;
                });
            }
            Err(e) => {
                set_update_job(&slot, |j| {
                    j.status = "error".to_string();
                    j.error = format!("下载中断：{e}");
                });
                return;
            }
        }
    }
    let _ = file.flush();
    drop(file);

    if let Err(e) = std::fs::rename(&tmp_path, &dest_path) {
        let _ = std::fs::remove_file(&dest_path);
        if let Err(e2) = std::fs::rename(&tmp_path, &dest_path) {
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("保存安装包失败：{e} / {e2}");
            });
            return;
        }
    }

    // 校验安装包文件头，避免误把错误页或跨平台包当作可执行安装包拉起后退出应用。
    let header = std::fs::File::open(&dest_path)
        .ok()
        .and_then(|mut f| {
            let mut magic = [0u8; 4];
            f.read(&mut magic).ok().map(|n| (magic, n))
        });
    #[cfg(target_os = "windows")]
    {
        let valid_pe = matches!(header, Some((m, n)) if n >= 2 && m[0] == b'M' && m[1] == b'Z');
        if !valid_pe {
            let _ = std::fs::remove_file(&dest_path);
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = "下载的文件不是有效的 Windows 安装包，已取消安装".to_string();
            });
            return;
        }
    }
    #[cfg(target_os = "android")]
    {
        let valid_apk = matches!(
            header,
            Some((m, n)) if n == 4 && m == [b'P', b'K', 0x03, 0x04]
        );
        if !valid_apk {
            let _ = std::fs::remove_file(&dest_path);
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = "下载的文件不是有效的 APK 安装包，已取消安装".to_string();
            });
            return;
        }
    }

    #[cfg(target_os = "windows")]
    {
        let current_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let installer_str = dest_path.to_string_lossy().to_string();
        let bat_path = std::env::temp_dir().join("moyureader_updater.bat");
        let bat_body = format!(
            "@echo off\r\ntimeout /t 2 /nobreak >nul\r\n\"{installer_str}\" /S\r\nif exist \"{current_exe}\" (\r\n  start \"\" \"{current_exe}\"\r\n)\r\ndel \"%~f0\"\r\n"
        );
        if let Err(e) = std::fs::write(&bat_path, bat_body) {
            set_update_job(&slot, |j| {
                j.status = "error".to_string();
                j.error = format!("创建自动安装脚本失败：{e}");
            });
            return;
        }
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        match std::process::Command::new("cmd")
            .args(["/C", "start", "", "/MIN"])
            .arg(&bat_path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(_) => {
                set_update_job(&slot, |j| {
                    j.status = "installing".to_string();
                    j.file_path = installer_str;
                    j.message = "下载完成，正在自动静默安装并重启…".to_string();
                });
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(600));
                    std::process::exit(0);
                });
            }
            Err(e) => {
                set_update_job(&slot, |j| {
                    j.status = "error".to_string();
                    j.error = format!("启动安装程序失败：{e}");
                });
            }
        }
    }

    #[cfg(target_os = "android")]
    {
        set_update_job(&slot, |j| {
            j.status = "ready_android".to_string();
            j.file_path = dest_path.to_string_lossy().to_string();
            j.message = "APK 下载完成，正在打开系统安装器…".to_string();
        });
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "android")))]
    {
        set_update_job(&slot, |j| {
            j.status = "error".to_string();
            j.error = "当前平台暂不支持自动安装，请前往 Release 手动下载".to_string();
        });
    }
}

async fn api_install_update(
    State(state): State<AppState>,
    payload: Option<Json<InstallUpdateReq>>,
) -> Response {
    {
        let mut guard = match state.update_job.lock() {
            Ok(g) => g,
            Err(_) => return server_error("更新状态锁异常"),
        };
        if guard.status == "downloading" || guard.status == "installing" {
            return Json(guard.clone()).into_response();
        }
        *guard = UpdateInstallJob {
            status: "downloading".to_string(),
            message: "正在准备下载…".to_string(),
            ..Default::default()
        };
    }

    let root = state.root.clone();
    let slot = state.update_job.clone();
    let url = payload.and_then(|p| p.0.url);
    tokio::task::spawn_blocking(move || download_update_blocking(&root, slot, url));
    let snapshot = state
        .update_job
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    Json(snapshot).into_response()
}

async fn api_update_status(State(state): State<AppState>) -> Json<UpdateInstallJob> {
    let snapshot = state
        .update_job
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    Json(snapshot)
}

#[derive(Deserialize)]
struct OpenUrlReq {
    url: String,
}

async fn api_open_url(Json(req): Json<OpenUrlReq>) -> Response {
    let url = req.url.trim().to_string();
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return bad_request("仅支持 http/https 链接");
    }
    #[cfg(target_os = "windows")]
    {
        let res = std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .spawn();
        return match res {
            Ok(_) => Json(json!({ "ok": true })).into_response(),
            Err(err) => server_error(&format!("打开浏览器失败：{err}")),
        };
    }
    #[cfg(target_os = "macos")]
    {
        let res = std::process::Command::new("open").arg(&url).spawn();
        return match res {
            Ok(_) => Json(json!({ "ok": true })).into_response(),
            Err(err) => server_error(&format!("打开浏览器失败：{err}")),
        };
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        let res = std::process::Command::new("xdg-open").arg(&url).spawn();
        return match res {
            Ok(_) => Json(json!({ "ok": true })).into_response(),
            Err(err) => server_error(&format!("打开浏览器失败：{err}")),
        };
    }
    #[cfg(target_os = "android")]
    {
        Json(json!({ "ok": false, "fallback": "navigate" })).into_response()
    }
}

#[derive(Deserialize, Default)]
struct ChapterQuery {
    chapter: Option<i64>,
}

fn cancel_analysis(state: &AppState, book_id: &str) {
    if let Ok(mut jobs) = state.analysis_jobs.lock() {
        if let Some(job) = jobs.remove(book_id) {
            job.cancel.store(true, Ordering::SeqCst);
        }
    }
    if let Ok(mut targets) = state.analysis_targets.lock() {
        targets.remove(book_id);
    }
}

fn load_or_create_state(
    book: &book::Book,
    chapter: i64,
) -> (companion::Volume, companion::CompanionState) {
    let volume = companion::volume_of(book, chapter);
    let state = companion::load_state(&book.root, volume.index)
        .unwrap_or_else(|| companion::CompanionState::new_for_volume(&volume));
    (volume, state)
}

async fn catchup_worker(
    state: AppState,
    book_id: String,
    volume_index: i64,
    job_id: u64,
    cancel: Arc<AtomicBool>,
) {
    let result: Result<(), String> = async {
        let book = book::load_book(&state.root, &book_id)
            .ok_or_else(|| "Book not found".to_string())?;
        let api_key = settings::get_ai_settings(&state.root).api_key;
        if api_key.is_empty() {
            return Err("未配置 AI Key，请先在设置页配置".to_string());
        }
        let volume = companion::get_volumes(&book)
            .into_iter()
            .find(|volume| volume.index == volume_index)
            .ok_or_else(|| "Volume not found".to_string())?;
        let folder = book::books_dir(&state.root).join(&book_id);
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            let target = state
                .analysis_targets
                .lock()
                .ok()
                .and_then(|targets| targets.get(&book_id).copied())
                .unwrap_or(-1)
                .min(volume.end);
            let current = companion::load_state(&folder, volume_index)
                .unwrap_or_else(|| companion::CompanionState::new_for_volume(&volume));
            let start = current.analyzed_through + 1;
            if target < volume.start || start > target || start > volume.end {
                break;
            }
            let before = (current.analyzed_through, current.next_offset);
            let updated = match companion::analyze_step(
                &state.root,
                &book,
                &folder,
                current,
                &api_key,
                target,
                Some(&cancel),
            )
            .await
            {
                Ok(companion::AnalyzeOutcome::Updated(updated)) => updated,
                Ok(companion::AnalyzeOutcome::Cancelled) => return Ok(()),
                Err(err) => return Err(err),
            };
            if cancel.load(Ordering::SeqCst) {
                return Ok(());
            }
            if (updated.analyzed_through, updated.next_offset) == before {
                break;
            }
            for _ in 0..15 {
                if cancel.load(Ordering::SeqCst) {
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
        Ok(())
    }
    .await;

    if cancel.load(Ordering::SeqCst) {
        return;
    }
    if let Ok(mut jobs) = state.analysis_jobs.lock() {
        if let Some(job) = jobs.get_mut(&book_id) {
            if job.id == job_id {
                job.running = false;
                match result {
                    Ok(()) => {
                        job.status = "done".to_string();
                        job.message.clear();
                    }
                    Err(err) => {
                        job.status = "error".to_string();
                        job.message = err;
                    }
                }
            }
        }
    }
}

async fn api_companion(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<ChapterQuery>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let chapter = query.chapter.unwrap_or(0);
    let volume = companion::volume_of(&book, chapter);
    let analyzed = companion::load_state(&book.root, volume.index).map(|s| s.to_value());
    let (status, message) = match state
        .analysis_jobs
        .lock()
        .ok()
        .and_then(|jobs| jobs.get(&book_id).cloned())
    {
        Some(job) => {
            if job.running {
                ("running".to_string(), String::new())
            } else {
                (job.status, job.message)
            }
        }
        None => ("idle".to_string(), String::new()),
    };
    let cfg = settings::get_ai_settings(&state.root);
    Json(json!({
        "api_configured": !cfg.api_key.is_empty(),
        "model": cfg.model,
        "state": analyzed,
        "volume": { "index": volume.index, "title": volume.title },
        "volumes": companion::get_volumes(&book),
        "analysis": { "status": status, "message": message },
    }))
    .into_response()
}

#[derive(Deserialize, Default)]
struct ThroughQuery {
    through: Option<i64>,
}

async fn api_companion_analyze(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<ThroughQuery>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    if settings::get_ai_settings(&state.root).api_key.is_empty() {
        return bad_request("未配置 AI Key，请先在设置页配置");
    }
    let last = book.spine.len().saturating_sub(1) as i64;
    let through = query.through.unwrap_or(0).max(0).min(last);
    let volume = companion::volume_of(&book, through);

    if let Ok(mut targets) = state.analysis_targets.lock() {
        let entry = targets.entry(book_id.clone()).or_insert(-1);
        if through > *entry {
            *entry = through;
        }
    }

    let running_same = state
        .analysis_jobs
        .lock()
        .ok()
        .map(|mut jobs| match jobs.get_mut(&book_id) {
            Some(job) if job.running => {
                if job.volume_index == volume.index {
                    true
                } else {
                    job.cancel.store(true, Ordering::SeqCst);
                    false
                }
            }
            _ => false,
        })
        .unwrap_or(false);
    if running_same {
        return Json(json!({ "status": "running" })).into_response();
    }

    let job_id = state.analysis_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut jobs) = state.analysis_jobs.lock() {
        jobs.insert(
            book_id.clone(),
            AnalysisJob {
                id: job_id,
                status: "running".to_string(),
                message: String::new(),
                volume_index: volume.index,
                running: true,
                cancel: cancel.clone(),
            },
        );
    }
    tokio::spawn(catchup_worker(
        state.clone(),
        book_id,
        volume.index,
        job_id,
        cancel,
    ));
    Json(json!({ "status": "started" })).into_response()
}

async fn companion_upsert_character(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<ChapterQuery>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return bad_request("角色名不能为空");
    }
    let (volume, current) = load_or_create_state(&book, query.chapter.unwrap_or(0));
    let incoming = json!({ "characters": [payload] });
    let next = companion::merge_states(&current, &incoming);
    if let Err(err) = companion::save_state(&book.root, volume.index, &next) {
        return server_error(&err);
    }
    Json(next.to_value()).into_response()
}

async fn companion_delete_character(
    State(state): State<AppState>,
    AxPath((book_id, name)): AxPath<(String, String)>,
    Query(query): Query<ChapterQuery>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let (volume, mut current) = load_or_create_state(&book, query.chapter.unwrap_or(0));
    current.characters.retain(|character| character.name != name);
    current
        .relationships
        .retain(|rel| rel.source != name && rel.target != name);
    if let Err(err) = companion::save_state(&book.root, volume.index, &current) {
        return server_error(&err);
    }
    Json(current.to_value()).into_response()
}

async fn companion_upsert_relationship(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<ChapterQuery>,
    Json(payload): Json<Value>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let source = payload.get("source").unwrap_or(&Value::Null);
    let target = payload.get("target").unwrap_or(&Value::Null);
    if !py_truthy(source) || !py_truthy(target) {
        return bad_request("source/target 不能为空");
    }
    let (volume, current) = load_or_create_state(&book, query.chapter.unwrap_or(0));
    let incoming = json!({ "relationships": [payload] });
    let next = companion::merge_states(&current, &incoming);
    if let Err(err) = companion::save_state(&book.root, volume.index, &next) {
        return server_error(&err);
    }
    Json(next.to_value()).into_response()
}

#[derive(Deserialize, Default)]
struct RelationshipDeleteQuery {
    source: Option<String>,
    target: Option<String>,
    #[serde(rename = "type")]
    rel_type: Option<String>,
    chapter: Option<i64>,
}

async fn companion_delete_relationship(
    State(state): State<AppState>,
    AxPath(book_id): AxPath<String>,
    Query(query): Query<RelationshipDeleteQuery>,
) -> Response {
    let Some(book) = book::load_book(&state.root, &book_id) else {
        return not_found("Book not found");
    };
    let source = query.source.unwrap_or_default();
    let target = query.target.unwrap_or_default();
    let rel_type = query.rel_type.unwrap_or_default();
    let (volume, mut current) = load_or_create_state(&book, query.chapter.unwrap_or(0));
    current.relationships.retain(|rel| {
        !(rel.source == source && rel.target == target && rel.r#type == rel_type)
    });
    if let Err(err) = companion::save_state(&book.root, volume.index, &current) {
        return server_error(&err);
    }
    Json(current.to_value()).into_response()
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

fn map_downloading_by_key(jobs: &Arc<Mutex<HashMap<String, SourceJob>>>, key: &str) -> bool {
    jobs.lock()
        .map(|jobs| {
            jobs.values()
                .any(|job| job.dedup_key == key && job.status == "running")
        })
        .unwrap_or(false)
}

fn downloading_key(state: &AppState, key: &str) -> bool {
    map_downloading_by_key(&state.source_jobs, key)
        || map_downloading_by_key(&state.zlibrary_jobs, key)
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

    let dedup_key = format!("{source_url}\n{book_url}");
    if downloading_key(&state, &dedup_key) {
        return conflict("这本书正在下载中");
    }

    let book_id = book::generate_book_id(&state.root);
    let output_dir = book::books_dir(&state.root).join(&book_id);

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
        dedup_key: dedup_key.clone(),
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

    let dedup_key = book_url.clone();
    if downloading_key(&state, &dedup_key) {
        return conflict("这本书正在下载中");
    }

    let book_id = book::generate_book_id(&state.root);

    let job_id = random_job_id();
    let job = SourceJob {
        job_id: job_id.clone(),
        status: "running".to_string(),
        book_id: book_id.clone(),
        dedup_key: dedup_key.clone(),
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
    if !folder.join("manifest.json").is_file() && folder.join("book.pkl").is_file() {
        if let Err(detail) = legacy::migrate_legacy(&folder, false) {
            return server_error(&format!("迁移旧版书籍失败：{detail}"));
        }
    }
    if !folder.join("manifest.json").is_file() {
        return bad_request("这本书还是旧版格式，无法读取 manifest.json");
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
    cancel_analysis(&state, &book_id);
    let _guard = state.import_lock.lock().await;
    match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&folder)).await {
        Ok(Ok(())) => {
            sync::record_deleted_book(&state.root, &book_id);
            Json(json!({ "ok": true, "id": book_id })).into_response()
        }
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
        cancel_analysis(&state, &book_id);
        let path = folder.clone();
        match tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&path)).await {
            Ok(Ok(())) => {
                sync::record_deleted_book(&state.root, &book_id);
                deleted.push(book_id);
            }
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

const APP_LOGO_PNG: &[u8] = include_bytes!("../../../desktop/src-tauri/icons/128x128.png");

async fn serve_logo() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        APP_LOGO_PNG,
    )
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/logo.png", get(serve_logo))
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
        .route("/api/settings/ai", get(api_ai_settings).post(save_ai_settings))
        .route("/api/settings/sync", get(api_sync_settings).post(save_sync_settings))
        .route("/api/sync/test", post(api_sync_test))
        .route("/api/sync/run", post(api_sync_run))
        .route("/api/sync/client-state", get(api_sync_client_state_get).post(api_sync_client_state_post))
        .route(
            "/api/sync/config-bundle",
            get(api_sync_config_export).post(api_sync_config_import),
        )
        .route("/api/sync/lan-session", post(api_sync_lan_session))
        .route("/api/sync/lan-discover", get(api_sync_lan_discover))
        .route("/api/sync/lan-pull", post(api_sync_lan_pull))
        .route(
            "/api/sync/decode-qr",
            post(api_sync_decode_qr).layer(DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .route("/api/app/check-update", get(api_check_update))
        .route("/api/app/install-update", post(api_install_update))
        .route("/api/app/update-status", get(api_update_status))
        .route("/api/app/open-url", post(api_open_url))
        .route("/api/companion/{book_id}", get(api_companion))
        .route(
            "/api/companion/{book_id}/analyze",
            post(api_companion_analyze),
        )
        .route(
            "/api/companion/{book_id}/characters",
            post(companion_upsert_character),
        )
        .route(
            "/api/companion/{book_id}/characters/{name}",
            delete(companion_delete_character),
        )
        .route(
            "/api/companion/{book_id}/relationships",
            post(companion_upsert_relationship).delete(companion_delete_relationship),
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

fn print_usage() {
    eprintln!(
        "用法：
  reader3-server                      启动 Web 服务（默认 http://127.0.0.1:8123，可用 READER3_PORT 覆盖）
  reader3-server <file.epub|file.txt> 离线导入一本书到书库 data/<id>/
  reader3-server import <file>        同上
  reader3-server migrate [--dry-run] [--delete-backup] [书籍目录...]
                                      把旧版 book.pkl 迁移为 manifest + 分章 HTML"
    );
}

fn cli_migrate(args: &[String]) -> i32 {
    let mut dry_run = false;
    let mut delete_backup = false;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--delete-backup" => delete_backup = true,
            value => dirs.push(PathBuf::from(value)),
        }
    }
    if dirs.is_empty() {
        let data_dir = book::books_dir(Path::new("."));
        if let Ok(entries) = std::fs::read_dir(&data_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    dirs.push(entry.path());
                }
            }
        }
        dirs.sort();
    }
    let mut pending: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            eprintln!("目录不存在：{}", dir.display());
            return 2;
        }
        if !dir.join("manifest.json").is_file() {
            pending.push(dir);
        }
    }
    if pending.is_empty() {
        println!("没有需要迁移的旧书库。");
        return 0;
    }
    let mut failed = 0;
    for dir in pending {
        let name = dir
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string());
        if !dir.join("book.pkl").is_file() {
            continue;
        }
        if dry_run {
            match legacy::load_legacy(&dir) {
                Ok(Some(book)) => println!(
                    "[dry-run] {name}：{} 章 · {}",
                    book.chapters.len(),
                    book.metadata.title
                ),
                Ok(None) => println!("[dry-run] {name}：没有 book.pkl"),
                Err(err) => {
                    failed += 1;
                    eprintln!("[fail] {name}：{err}");
                }
            }
            continue;
        }
        match legacy::migrate_legacy(&dir, delete_backup) {
            Ok(Some(chapters)) => {
                let backup = if delete_backup {
                    "（已删除备份）".to_string()
                } else {
                    "book.pkl.bak".to_string()
                };
                println!("[ok] {name}：{chapters} 章，备份 {backup}");
            }
            Ok(None) => println!("[skip] {name}：无需迁移"),
            Err(err) => {
                failed += 1;
                eprintln!("[fail] {name}：{err}");
            }
        }
    }
    if failed > 0 {
        1
    } else {
        0
    }
}

fn run_cli(args: &[String]) -> i32 {
    let first = args[0].as_str();
    match first {
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        "migrate" => cli_migrate(&args[1..]),
        "import" => {
            if args.len() != 2 {
                print_usage();
                return 1;
            }
            import_one(&args[1])
        }
        value if value.to_ascii_lowercase().ends_with(".epub")
            || value.to_ascii_lowercase().ends_with(".txt")
            || value.to_ascii_lowercase().ends_with(".pdf") =>
        {
            if args.len() != 1 {
                print_usage();
                return 1;
            }
            import_one(value)
        }
        _ => {
            print_usage();
            1
        }
    }
}

fn import_one(path: &str) -> i32 {
    let root = find_root();
    match import::import_local_file(&root, Path::new(path)) {
        Ok((book_id, title, author, chapters)) => {
            println!("Saved {chapters} chapters to {book_id}");
            println!("\n--- Summary ---");
            println!("Title: {title}");
            println!("Authors: {author}");
            println!("Physical Files (Spine): {chapters}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn build_state(root: PathBuf) -> AppState {
    let env = load_templates(&root);
    AppState {
        root: Arc::new(root),
        env: Arc::new(env),
        import_lock: Arc::new(tokio::sync::Mutex::new(())),
        source_jobs: Arc::new(Mutex::new(HashMap::new())),
        zlibrary_jobs: Arc::new(Mutex::new(HashMap::new())),
        analysis_jobs: Arc::new(Mutex::new(HashMap::new())),
        analysis_targets: Arc::new(Mutex::new(HashMap::new())),
        analysis_seq: Arc::new(AtomicU64::new(0)),
        lan_session: Arc::new(Mutex::new(None)),
        update_job: Arc::new(Mutex::new(UpdateInstallJob {
            status: "idle".to_string(),
            ..Default::default()
        })),
    }
}

fn resolve_bind_ip(root: &Path) -> [u8; 4] {
    if let Ok(host) = std::env::var("READER3_HOST") {
        let h = host.trim();
        if let Ok(ip) = h.parse::<std::net::Ipv4Addr>() {
            return ip.octets();
        }
        if h == "*" || h.eq_ignore_ascii_case("all") {
            return [0, 0, 0, 0];
        }
    }
    if settings::lan_access_enabled(root) {
        [0, 0, 0, 0]
    } else {
        [127, 0, 0, 1]
    }
}

/// 在当前进程内启动服务（供 Android 等无法拉起子进程的宿主调用）。
/// `root` 同时用作书库/设置目录，模板从二进制内置副本读取。
pub fn spawn_embedded(root: PathBuf, port: u16) {
    let ip = resolve_bind_ip(&root);
    let addr = SocketAddr::from((ip, port));
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("无法创建异步运行时：{err}");
                return;
            }
        };
        runtime.block_on(async move {
            let app = router(build_state(root));
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => listener,
                Err(err) => {
                    eprintln!("无法监听 {addr}：{err}");
                    return;
                }
            };
            println!("Starting embedded server at http://{addr}");
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("服务退出：{err}");
            }
        });
    });
}

/// 桌面 CLI / 服务端入口：带参数走离线导入/迁移，无参数启动 HTTP 服务。
pub fn run_main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        std::process::exit(run_cli(&args));
    }
    let root = find_root();
    if !root.join("templates").join("reader.html").is_file() {
        eprintln!(
            "找不到 templates/reader.html，请在仓库根目录运行，或设置 READER3_REPO 指向项目目录。"
        );
        std::process::exit(1);
    }
    let port: u16 = std::env::var("READER3_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8123);
    let ip = resolve_bind_ip(&root);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("无法创建异步运行时：{err}");
            std::process::exit(1);
        }
    };
    runtime.block_on(async move {
        let addr = SocketAddr::from((ip, port));
        let app = router(build_state(root));
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("无法监听 {addr}：{err}");
                std::process::exit(1);
            }
        };
        println!("Starting server at http://127.0.0.1:{port} (bind: {addr})");
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("服务退出：{err}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{is_newer_version, parse_semver};

    #[test]
    fn compares_semver_versions() {
        assert_eq!(parse_semver("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_semver("1.4.2-rc1"), Some((1, 4, 2)));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.1", "v0.2.0"));
    }
}
