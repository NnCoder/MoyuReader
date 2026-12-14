//! reader3 的 Rust 后端（阶段 1：只读服务）。
//!
//! 目标是与 server.py 保持同一套 URL、模板与数据格式：书库页、阅读页、封面/图片、
//! 设置页、伴读管理页、`/api/settings/ai` 与 `/api/companion/{id}` 已迁移；
//! 导入、删除、伴读分析与远程书源等写接口暂时返回 501。

mod book;
mod companion;
mod settings;
mod text;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Path as AxPath, Query, State},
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

#[derive(Clone)]
struct AppState {
    root: Arc<PathBuf>,
    env: Arc<Environment<'static>>,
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
        .route("/api/books/import", post(not_implemented))
        .route("/api/books/batch-delete", post(not_implemented))
        .route(
            "/api/books/{book_id}/rename",
            post(not_implemented),
        )
        .route(
            "/api/books/{book_id}/cover",
            post(not_implemented).delete(not_implemented),
        )
        .route("/api/books/{book_id}", delete(not_implemented))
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
