//! 多端数据同步引擎（书籍、阅读进度、阅读设置），基于 SyncBackend 抽象实现协议解耦。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path as AxPath, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use qrcode::render::svg;
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::book::books_dir;
use crate::companion;
use crate::s3_client::{S3Backend, SyncBackend};
use crate::settings;
use crate::webdav_client::WebDavBackend;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PositionEntry {
    pub chapter: i64,
    pub ratio: f64,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProgressState {
    #[serde(default)]
    pub positions: BTreeMap<String, PositionEntry>,
    #[serde(default)]
    pub chapters: BTreeMap<String, BTreeMap<String, f64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UiSettingsState {
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub reading: Value,
    #[serde(default)]
    pub novel_mode: String,
    #[serde(default)]
    pub mini: Value,
    #[serde(default)]
    pub library_sort: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalSyncState {
    #[serde(default)]
    pub settings: UiSettingsState,
    #[serde(default)]
    pub progress: ProgressState,
    #[serde(default)]
    pub deleted_books: BTreeMap<String, i64>,
    #[serde(default)]
    pub last_sync_at: i64,
}

pub type BookCompanionMap = BTreeMap<String, BTreeMap<String, companion::CompanionState>>;

#[derive(Debug, Serialize)]
pub struct SyncReport {
    pub uploaded_books: usize,
    pub downloaded_books: usize,
    pub deleted_books: usize,
    pub progress_updated: bool,
    pub companion_updated: bool,
    pub settings_updated: bool,
    pub last_sync_at: i64,
    pub state: LocalSyncState,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn state_path(root: &Path) -> PathBuf {
    root.join("reader3_sync_state.json")
}

pub fn load_local_state(root: &Path) -> LocalSyncState {
    fs::read_to_string(state_path(root))
        .ok()
        .and_then(|s| serde_json::from_str::<LocalSyncState>(&s).ok())
        .unwrap_or_default()
}

pub fn save_local_state(root: &Path, state: &LocalSyncState) -> Result<(), String> {
    let path = state_path(root);
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".reader3_sync_state.")
        .suffix(".tmp")
        .tempfile_in(root)
        .map_err(|e| format!("保存同步状态失败：{e}"))?;
    tmp.write_all(&bytes)
        .and_then(|_| tmp.flush())
        .map_err(|e| format!("保存同步状态失败：{e}"))?;
    tmp.persist(&path)
        .map(|_| ())
        .map_err(|e| format!("保存同步状态失败：{}", e.error))
}

pub fn record_deleted_book(root: &Path, book_id: &str) {
    let mut st = load_local_state(root);
    st.deleted_books.insert(book_id.to_string(), now_ms());
    st.progress.positions.remove(book_id);
    st.progress.chapters.remove(book_id);
    let _ = save_local_state(root, &st);
}

pub fn merge_progress(dst: &mut ProgressState, src: &ProgressState) -> bool {
    let mut changed = false;
    for (book_id, incoming) in &src.positions {
        let replace = match dst.positions.get(book_id) {
            Some(cur) => incoming.at > cur.at,
            None => true,
        };
        if replace {
            dst.positions.insert(book_id.clone(), incoming.clone());
            changed = true;
        }
    }
    for (book_id, chap_map) in &src.chapters {
        let entry = dst.chapters.entry(book_id.clone()).or_default();
        for (chap, ratio) in chap_map {
            let cur = entry.get(chap).copied().unwrap_or(0.0);
            if *ratio > cur + 1e-6 {
                entry.insert(chap.clone(), *ratio);
                changed = true;
            }
        }
    }
    changed
}

pub fn merge_client_state(root: &Path, incoming: &LocalSyncState) -> Result<LocalSyncState, String> {
    let mut local = load_local_state(root);
    if incoming.settings.updated_at > local.settings.updated_at {
        local.settings = incoming.settings.clone();
    }
    merge_progress(&mut local.progress, &incoming.progress);
    save_local_state(root, &local)?;
    Ok(local)
}

fn build_backend(root: &Path) -> Result<(Box<dyn SyncBackend>, String), String> {
    let cfg = settings::get_sync_settings(root);
    match cfg.provider.as_str() {
        "s3" => {
            let backend = S3Backend::new(cfg.s3)?;
            let prefix = backend.prefix();
            Ok((Box::new(backend), prefix))
        }
        "webdav" => {
            let backend = WebDavBackend::new(cfg.webdav)?;
            let prefix = backend.prefix();
            Ok((Box::new(backend), prefix))
        }
        other => Err(format!("同步协议「{other}」暂未实现")),
    }
}

pub fn test_connection(root: &Path) -> Result<(), String> {
    let (backend, _) = build_backend(root)?;
    backend.test_connection()
}

fn zip_book_dir(folder: &Path) -> Result<Vec<u8>, String> {
    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buf);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        add_dir_to_zip(&mut zip, folder, folder, opts)?;
        zip.finish().map_err(|e| format!("打包书籍失败：{e}"))?;
    }
    Ok(buf.into_inner())
}

fn add_dir_to_zip(
    zip: &mut ZipWriter<&mut Cursor<Vec<u8>>>,
    base: &Path,
    dir: &Path,
    opts: SimpleFileOptions,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        let path = entry.path();
        let rel = path
            .strip_prefix(base)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        if path.is_dir() {
            add_dir_to_zip(zip, base, &path, opts)?;
        } else if path.is_file() {
            zip.start_file(&rel, opts).map_err(|e| e.to_string())?;
            let mut f = File::open(&path).map_err(|e| e.to_string())?;
            let mut data = Vec::new();
            f.read_to_end(&mut data).map_err(|e| e.to_string())?;
            zip.write_all(&data).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn unzip_book_dir(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let parent = dest.parent().ok_or_else(|| "无效的目标路径".to_string())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp_dir = tempfile::Builder::new()
        .prefix(".sync_book_")
        .tempdir_in(parent)
        .map_err(|e| format!("创建临时目录失败：{e}"))?;

    let reader = Cursor::new(bytes);
    let mut archive = ZipArchive::new(reader).map_err(|e| format!("解压书籍包失败：{e}"))?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let Some(rel) = file.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out_path = tmp_dir.path().join(rel);
        if file.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
        } else {
            if let Some(p) = out_path.parent() {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            let mut out = File::create(&out_path).map_err(|e| e.to_string())?;
            std::io::copy(&mut file, &mut out).map_err(|e| e.to_string())?;
        }
    }
    if dest.exists() {
        fs::remove_dir_all(dest).map_err(|e| e.to_string())?;
    }
    fs::rename(tmp_dir.keep(), dest).map_err(|e| format!("落盘书籍目录失败：{e}"))?;
    Ok(())
}

fn local_book_ids(root: &Path) -> HashSet<String> {
    let dir = books_dir(root);
    let Ok(entries) = fs::read_dir(dir) else {
        return HashSet::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().is_dir() && e.path().join("manifest.json").is_file())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

fn parse_companion_volume(filename: &str) -> Option<i64> {
    let rest = filename.strip_prefix("companion.")?.strip_suffix(".json")?;
    rest.parse::<i64>().ok()
}

pub fn collect_companion_map(root: &Path) -> BookCompanionMap {
    let mut map = BookCompanionMap::new();
    let dir = books_dir(root);
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(book_id) = entry.file_name().into_string().ok() else {
            continue;
        };
        if !is_valid_book_id(&book_id) {
            continue;
        }
        let Ok(files) = fs::read_dir(&path) else {
            continue;
        };
        let mut vols = BTreeMap::new();
        for f in files.flatten() {
            let Some(name) = f.file_name().into_string().ok() else {
                continue;
            };
            if let Some(vol_idx) = parse_companion_volume(&name) {
                if let Some(st) = companion::load_state(&path, vol_idx) {
                    vols.insert(name, st);
                }
            }
        }
        if !vols.is_empty() {
            map.insert(book_id, vols);
        }
    }
    map
}

fn merge_companion_state_pair(
    local: &companion::CompanionState,
    remote: &companion::CompanionState,
) -> companion::CompanionState {
    let remote_val = serde_json::to_value(remote).unwrap_or(Value::Null);
    let mut merged = companion::merge_states(local, &remote_val);
    merged.analyzed_through = local.analyzed_through.max(remote.analyzed_through);
    if merged.volume.is_empty() && !remote.volume.is_empty() {
        merged.volume = remote.volume.clone();
    }
    merged
}

pub fn merge_companion_map(root: &Path, incoming: &BookCompanionMap) -> bool {
    let mut changed = false;
    for (book_id, vols) in incoming {
        if !is_valid_book_id(book_id) {
            continue;
        }
        let folder = books_dir(root).join(book_id);
        if !folder.is_dir() {
            continue;
        }
        for (filename, remote_st) in vols {
            let Some(vol_idx) = parse_companion_volume(filename) else {
                continue;
            };
            match companion::load_state(&folder, vol_idx) {
                Some(local_st) => {
                    let merged = merge_companion_state_pair(&local_st, remote_st);
                    let before = serde_json::to_vec(&local_st).ok();
                    let after = serde_json::to_vec(&merged).ok();
                    if before != after && companion::save_state(&folder, vol_idx, &merged).is_ok()
                    {
                        changed = true;
                    }
                }
                None => {
                    if companion::save_state(&folder, vol_idx, remote_st).is_ok() {
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

pub fn run_sync(root: &Path) -> Result<SyncReport, String> {
    let (backend, prefix) = build_backend(root)?;
    let mut state = load_local_state(root);

    let key_settings = format!("{prefix}state/settings.json");
    let key_progress = format!("{prefix}state/progress.json");
    let key_deleted = format!("{prefix}books/deleted.json");
    let books_prefix = format!("{prefix}books/");

    // 1. 合并阅读设置
    let mut settings_updated = false;
    if let Some(raw) = backend.get_object(&key_settings)? {
        if let Ok(remote_ui) = serde_json::from_slice::<UiSettingsState>(&raw) {
            if remote_ui.updated_at > state.settings.updated_at {
                state.settings = remote_ui;
                settings_updated = true;
            } else if state.settings.updated_at > remote_ui.updated_at {
                let bytes = serde_json::to_vec(&state.settings).map_err(|e| e.to_string())?;
                backend.put_object(&key_settings, &bytes, "application/json")?;
            }
        }
    } else if state.settings.updated_at > 0 {
        let bytes = serde_json::to_vec(&state.settings).map_err(|e| e.to_string())?;
        backend.put_object(&key_settings, &bytes, "application/json")?;
    }

    // 2. 合并阅读进度
    let mut progress_updated = false;
    if let Some(raw) = backend.get_object(&key_progress)? {
        if let Ok(remote_prog) = serde_json::from_slice::<ProgressState>(&raw) {
            let mut merged = state.progress.clone();
            if merge_progress(&mut merged, &remote_prog) {
                state.progress = merged;
                progress_updated = true;
            }
            let mut remote_check = remote_prog;
            if merge_progress(&mut remote_check, &state.progress) {
                let bytes = serde_json::to_vec(&state.progress).map_err(|e| e.to_string())?;
                backend.put_object(&key_progress, &bytes, "application/json")?;
            }
        }
    } else if !state.progress.positions.is_empty() || !state.progress.chapters.is_empty() {
        let bytes = serde_json::to_vec(&state.progress).map_err(|e| e.to_string())?;
        backend.put_object(&key_progress, &bytes, "application/json")?;
    }

    // 3. 合并删除墓碑
    let mut remote_deleted: BTreeMap<String, i64> = backend
        .get_object(&key_deleted)?
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let mut deleted_dirty = false;
    for (id, ts) in &remote_deleted {
        if state.deleted_books.get(id).copied().unwrap_or(0) < *ts {
            state.deleted_books.insert(id.clone(), *ts);
        }
    }
    for (id, ts) in &state.deleted_books {
        if remote_deleted.get(id).copied().unwrap_or(0) < *ts {
            remote_deleted.insert(id.clone(), *ts);
            deleted_dirty = true;
        }
    }
    if deleted_dirty {
        let bytes = serde_json::to_vec(&remote_deleted).map_err(|e| e.to_string())?;
        backend.put_object(&key_deleted, &bytes, "application/json")?;
    }

    // 4. 同步书籍包（data/<id>/ <-> <prefix>books/<id>.zip）
    let objs = backend.list_objects(&books_prefix)?;
    let mut remote_books: HashMap<String, String> = HashMap::new();
    for obj in objs {
        if let Some(rest) = obj.key.strip_prefix(&books_prefix) {
            if let Some(id) = rest.strip_suffix(".zip") {
                if !id.contains('/') && !id.contains('\\') && !id.contains("..") && !id.is_empty()
                    && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    remote_books.insert(id.to_string(), obj.key);
                }
            }
        }
    }

    let local_ids = local_book_ids(root);
    let mut uploaded_books = 0usize;
    let mut downloaded_books = 0usize;
    let mut deleted_count = 0usize;

    // 清理被远端删除的本地书籍，以及上传本地新增书籍
    for id in &local_ids {
        if state.deleted_books.contains_key(id) {
            let folder = books_dir(root).join(id);
            if folder.exists() && fs::remove_dir_all(&folder).is_ok() {
                deleted_count += 1;
            }
            if let Some(rkey) = remote_books.get(id) {
                let _ = backend.delete_object(rkey);
            }
            continue;
        }
        if !remote_books.contains_key(id) {
            let folder = books_dir(root).join(id);
            let zipped = zip_book_dir(&folder)?;
            let rkey = format!("{books_prefix}{id}.zip");
            backend.put_object(&rkey, &zipped, "application/zip")?;
            uploaded_books += 1;
        }
    }

    // 下载远端有而本地没有的书籍（且不在删除墓碑中）
    for (id, rkey) in &remote_books {
        if state.deleted_books.contains_key(id) {
            let _ = backend.delete_object(rkey);
            continue;
        }
        if !local_ids.contains(id) {
            if let Some(bytes) = backend.get_object(rkey)? {
                let dest = books_dir(root).join(id);
                unzip_book_dir(&bytes, &dest)?;
                downloaded_books += 1;
            }
        }
    }

    // 5. 合并并同步 AI 伴读分析进度（companion.<vol>.json）
    let key_companion = format!("{prefix}state/companion.json");
    let mut companion_updated = false;
    let remote_comp: Option<BookCompanionMap> = backend
        .get_object(&key_companion)?
        .and_then(|raw| serde_json::from_slice(&raw).ok());
    if let Some(ref rc) = remote_comp {
        if merge_companion_map(root, rc) {
            companion_updated = true;
        }
    }
    let local_comp = collect_companion_map(root);
    let comp_dirty = match &remote_comp {
        Some(rc) => serde_json::to_vec(&local_comp).ok() != serde_json::to_vec(rc).ok(),
        None => !local_comp.is_empty(),
    };
    if comp_dirty {
        let bytes = serde_json::to_vec(&local_comp).map_err(|e| e.to_string())?;
        backend.put_object(&key_companion, &bytes, "application/json")?;
    }

    state.last_sync_at = now_ms();
    save_local_state(root, &state)?;

    Ok(SyncReport {
        uploaded_books,
        downloaded_books,
        deleted_books: deleted_count,
        progress_updated,
        companion_updated,
        settings_updated,
        last_sync_at: state.last_sync_at,
        state,
    })
}

// ---------- 二维码渲染与局域网直传同步 ----------

pub fn render_qr_svg(content: &str) -> Result<String, String> {
    let code = QrCode::new(content.as_bytes()).map_err(|e| format!("生成二维码失败：{e}"))?;
    let image = code
        .render::<svg::Color>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#18181b"))
        .light_color(svg::Color("#ffffff"))
        .quiet_zone(true)
        .build();
    Ok(image)
}

fn to_white_bg_luma(img: &image::DynamicImage) -> image::GrayImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut gray = image::GrayImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let lum = ((r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000) as u32;
        // 透明像素按白底合成，避免透明背景二维码转灰度后变全黑
        let alpha = a as u32;
        let blended = (lum * alpha + 255 * (255 - alpha)) / 255;
        gray.put_pixel(x, y, image::Luma([blended as u8]));
    }
    gray
}

fn try_rqrr_decode(gray: image::GrayImage) -> Option<String> {
    let mut prepared = rqrr::PreparedImage::prepare(gray);
    for grid in prepared.detect_grids() {
        if let Ok((_meta, content)) = grid.decode() {
            if !content.trim().is_empty() {
                return Some(content);
            }
        }
    }
    None
}

pub fn decode_qr_image(bytes: &[u8]) -> Result<String, String> {
    let img =
        image::load_from_memory(bytes).map_err(|e| format!("读取二维码图片失败：{e}"))?;
    let gray = to_white_bg_luma(&img);
    if let Some(text) = try_rqrr_decode(gray.clone()) {
        return Ok(text);
    }

    let (w, h) = gray.dimensions();
    let max_dim = w.max(h);
    if max_dim > 1000 {
        let nw = (w as u64 * 800 / max_dim as u64).max(1) as u32;
        let nh = (h as u64 * 800 / max_dim as u64).max(1) as u32;
        let scaled = image::imageops::resize(&gray, nw, nh, image::imageops::FilterType::Triangle);
        if let Some(text) = try_rqrr_decode(scaled) {
            return Ok(text);
        }
    } else if max_dim < 260 && max_dim > 0 {
        let scaled = image::imageops::resize(&gray, w * 2, h * 2, image::imageops::FilterType::Nearest);
        if let Some(text) = try_rqrr_decode(scaled) {
            return Ok(text);
        }
    }

    Err("未在图片中识别到有效二维码，请确保二维码清晰完整".to_string())
}

fn is_valid_book_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && id.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn detect_lan_ip() -> String {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip();
                if !ip.is_loopback() {
                    return ip.to_string();
                }
            }
        }
    }
    "127.0.0.1".to_string()
}

const LAN_DISCOVERY_PORT: u16 = 48123;
const LAN_DISCOVERY_MAGIC: &[u8] = b"MOYUREADER_DISCOVER_V1";

fn device_label() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME", "USER", "USERNAME"] {
        if let Ok(v) = std::env::var(key) {
            let t = v.trim();
            if !t.is_empty() {
                return format!("{t} ({})", std::env::consts::OS);
            }
        }
    }
    format!("墨鱼阅读 ({})", std::env::consts::OS)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanPeerInfo {
    pub device_name: String,
    pub url: String,
    pub expires_at: i64,
}

fn lan_web_url_for_ip(ip: &str, port: u16) -> String {
    format!("http://{ip}:{port}")
}

pub fn lan_web_url(port: u16) -> String {
    lan_web_url_for_ip(&detect_lan_ip(), port)
}

fn generate_lan_code(token: &str) -> String {
    let mut num: u32 = 0;
    for b in token.as_bytes().iter().take(8) {
        num = num.wrapping_mul(31).wrapping_add(*b as u32);
    }
    format!("{:06}", num % 1_000_000)
}
fn generate_lan_token() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(now_ms().to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    let digest = hasher.finalize();
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

pub struct LanSessionHandle {
    pub url: String,
    pub shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for LanSessionHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Clone)]
struct LanServeState {
    root: Arc<PathBuf>,
    token: String,
    code: String,
    expires_at: i64,
    include_ai: bool,
}

#[derive(Deserialize)]
struct LanTokenQuery {
    token: Option<String>,
}

fn check_lan_auth(st: &LanServeState, token: Option<&str>) -> Result<(), Response> {
    if now_ms() > st.expires_at {
        return Err((StatusCode::GONE, "配对二维码已过期，请重新生成").into_response());
    }
    match token.map(str::trim) {
        Some(t) if t == st.token || t == st.code => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, "无效的配对令牌或配对码").into_response()),
    }
}

async fn lan_bundle_handler(
    State(st): State<LanServeState>,
    Query(q): Query<LanTokenQuery>,
) -> Response {
    if let Err(resp) = check_lan_auth(&st, q.token.as_deref()) {
        return resp;
    }
    let root = st.root.clone();
    let include_ai = st.include_ai;
    match tokio::task::spawn_blocking(move || {
        let config = settings::export_config_bundle(&root, include_ai);
        let state = load_local_state(&root);
        let companion = collect_companion_map(&root);
        let mut books: Vec<String> = local_book_ids(&root).into_iter().collect();
        books.sort();
        json!({
            "ok": true,
            "config": config,
            "state": state,
            "companion": companion,
            "books": books,
        })
    })
    .await
    {
        Ok(val) => Json(val).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("导出数据失败：{e}")).into_response(),
    }
}

async fn lan_book_handler(
    State(st): State<LanServeState>,
    AxPath(book_id): AxPath<String>,
    Query(q): Query<LanTokenQuery>,
) -> Response {
    if let Err(resp) = check_lan_auth(&st, q.token.as_deref()) {
        return resp;
    }
    if !is_valid_book_id(&book_id) {
        return (StatusCode::BAD_REQUEST, "无效的书籍 ID").into_response();
    }
    let folder = books_dir(&st.root).join(&book_id);
    if !folder.is_dir() {
        return (StatusCode::NOT_FOUND, "书籍不存在").into_response();
    }
    match tokio::task::spawn_blocking(move || zip_book_dir(&folder)).await {
        Ok(Ok(bytes)) => (
            [
                (header::CONTENT_TYPE, "application/zip"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("打包失败：{e}")).into_response(),
    }
}

#[derive(Debug, Serialize)]
pub struct LanSessionInfo {
    pub url: String,
    pub token: String,
    pub code: String,
    pub expires_at: i64,
    pub include_ai: bool,
    pub qr_payload: String,
    pub qr_svg: String,
}

async fn lan_book_upload_handler(
    State(st): State<LanServeState>,
    AxPath(book_id): AxPath<String>,
    Query(q): Query<LanTokenQuery>,
    body: Bytes,
) -> Response {
    if let Err(resp) = check_lan_auth(&st, q.token.as_deref()) {
        return resp;
    }
    if !is_valid_book_id(&book_id) {
        return (StatusCode::BAD_REQUEST, "无效的书籍 ID").into_response();
    }
    let dest = books_dir(&st.root).join(&book_id);
    if dest.join("manifest.json").is_file() {
        return Json(json!({ "ok": true, "skipped": true })).into_response();
    }
    match tokio::task::spawn_blocking(move || unzip_book_dir(&body, &dest)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("保存书籍失败：{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct LanStateUploadPayload {
    #[serde(flatten)]
    state: LocalSyncState,
    #[serde(default)]
    companion: BookCompanionMap,
}

async fn lan_state_upload_handler(
    State(st): State<LanServeState>,
    Query(q): Query<LanTokenQuery>,
    Json(payload): Json<LanStateUploadPayload>,
) -> Response {
    if let Err(resp) = check_lan_auth(&st, q.token.as_deref()) {
        return resp;
    }
    let root = st.root.clone();
    match tokio::task::spawn_blocking(move || -> Result<LocalSyncState, String> {
        let incoming = payload.state;
        let mut local = load_local_state(&root);
        if incoming.settings.updated_at > local.settings.updated_at {
            local.settings = incoming.settings;
        }
        merge_progress(&mut local.progress, &incoming.progress);
        for (id, ts) in &incoming.deleted_books {
            if local.deleted_books.get(id).copied().unwrap_or(0) < *ts {
                local.deleted_books.insert(id.clone(), *ts);
            }
        }
        for id in local.deleted_books.keys() {
            if is_valid_book_id(id) {
                let folder = books_dir(&root).join(id);
                if folder.exists() {
                    let _ = fs::remove_dir_all(&folder);
                }
            }
        }
        if !payload.companion.is_empty() {
            merge_companion_map(&root, &payload.companion);
        }
        local.last_sync_at = now_ms();
        save_local_state(&root, &local)?;
        Ok(local)
    })
    .await
    {
        Ok(Ok(state)) => Json(json!({ "ok": true, "state": state })).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("合并状态失败：{e}")).into_response(),
    }
}

pub async fn start_lan_session(
    root: Arc<PathBuf>,
    include_ai: bool,
    slot: Arc<Mutex<Option<LanSessionHandle>>>,
) -> Result<LanSessionInfo, String> {
    // 停止旧会话（drop 会触发旧 oneshot shutdown）
    if let Ok(mut guard) = slot.lock() {
        *guard = None;
    }

    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], 0)))
        .await
        .map_err(|e| format!("启动局域网传输服务失败：{e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取监听端口失败：{e}"))?
        .port();
    let ip = detect_lan_ip();
    let url = format!("http://{ip}:{port}");
    let token = generate_lan_token();
    let code = generate_lan_code(&token);
    let expires_at = now_ms() + 10 * 60 * 1000;

    let serve_state = LanServeState {
        root,
        token: token.clone(),
        code: code.clone(),
        expires_at,
        include_ai,
    };
    let app = Router::new()
        .route("/api/sync/lan/bundle", get(lan_bundle_handler))
        .route(
            "/api/sync/lan/book/{book_id}",
            get(lan_book_handler).post(lan_book_upload_handler),
        )
        .route("/api/sync/lan/state", post(lan_state_upload_handler))
        .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
        .with_state(serve_state);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (udp_tx, mut udp_rx) = tokio::sync::oneshot::channel::<()>();
    if let Ok(mut guard) = slot.lock() {
        // 用一个包装 sender，drop LanSessionHandle 时同时通知 HTTP 和 UDP 停止
        let (combo_tx, combo_rx) = tokio::sync::oneshot::channel::<()>();
        *guard = Some(LanSessionHandle {
            url: url.clone(),
            shutdown: Some(combo_tx),
        });
        tokio::spawn(async move {
            let _ = combo_rx.await;
            let _ = tx.send(());
            let _ = udp_tx.send(());
        });
    }

    let peer_resp = serde_json::to_vec(&LanPeerInfo {
        device_name: device_label(),
        url: url.clone(),
        expires_at,
    })
    .unwrap_or_default();

    // 启动 UDP 局域网发现监听（端口被占用时不阻塞主流程）
    if let Ok(udp) = tokio::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], LAN_DISCOVERY_PORT))).await {
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                tokio::select! {
                    _ = &mut udp_rx => break,
                    _ = tokio::time::sleep(Duration::from_secs(10 * 60)) => break,
                    res = udp.recv_from(&mut buf) => {
                        if let Ok((n, from)) = res {
                            if n >= LAN_DISCOVERY_MAGIC.len() && &buf[..LAN_DISCOVERY_MAGIC.len()] == LAN_DISCOVERY_MAGIC {
                                let _ = udp.send_to(&peer_resp, from).await;
                            }
                        }
                    }
                }
            }
        });
    }

    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                tokio::select! {
                    _ = rx => {},
                    _ = tokio::time::sleep(Duration::from_secs(10 * 60)) => {},
                }
            })
            .await;
    });

    let qr_payload = serde_json::to_string(&json!({
        "type": "moyureader-lan",
        "version": 1,
        "url": url,
        "token": token,
        "code": code,
        "include_ai": include_ai,
    }))
    .map_err(|e| e.to_string())?;
    let qr_svg = render_qr_svg(&qr_payload)?;

    Ok(LanSessionInfo {
        url,
        token,
        code,
        expires_at,
        include_ai,
        qr_payload,
        qr_svg,
    })
}

#[derive(Debug, Deserialize)]
struct LanRemoteBundle {
    config: Value,
    state: LocalSyncState,
    #[serde(default)]
    companion: BookCompanionMap,
    #[serde(default)]
    books: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct LanPullReport {
    pub config_imported: bool,
    pub uploaded_books: usize,
    pub downloaded_books: usize,
    pub deleted_books: usize,
    pub progress_updated: bool,
    pub companion_updated: bool,
    pub settings_updated: bool,
    pub last_sync_at: i64,
    pub state: LocalSyncState,
}

pub fn pull_from_lan(root: &Path, url: &str, token: &str) -> Result<LanPullReport, String> {
    let base = url.trim().trim_end_matches('/');
    if !base.starts_with("http://") && !base.starts_with("https://") {
        return Err("局域网地址必须以 http:// 或 https:// 开头".to_string());
    }
    let tok = token.trim();
    if tok.is_empty() {
        return Err("缺少配对令牌或配对码".to_string());
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;

    let bundle_url = format!("{base}/api/sync/lan/bundle?token={tok}");
    let resp = client
        .get(&bundle_url)
        .send()
        .map_err(|e| format!("连接对方设备失败（请确认两台设备在同一局域网）：{e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        return Err(format!("对方设备拒绝访问 ({status})：{body}"));
    }
    let bytes = resp
        .bytes()
        .map_err(|e| format!("读取对方数据包失败：{e}"))?;
    let remote: LanRemoteBundle = serde_json::from_slice(&bytes)
        .map_err(|e| format!("解析对方数据包失败：{e}"))?;

    // 1. 导入配置（同步配置 + 可选 AI 设置）
    settings::import_config_bundle(root, &remote.config)?;

    // 2. 合并设置、进度与删除墓碑
    let mut local = load_local_state(root);
    let mut settings_updated = false;
    if remote.state.settings.updated_at > local.settings.updated_at {
        local.settings = remote.state.settings.clone();
        settings_updated = true;
    }
    let progress_updated = merge_progress(&mut local.progress, &remote.state.progress);
    for (id, ts) in &remote.state.deleted_books {
        if local.deleted_books.get(id).copied().unwrap_or(0) < *ts {
            local.deleted_books.insert(id.clone(), *ts);
        }
    }

    let local_ids = local_book_ids(root);
    let remote_set: HashSet<String> = remote.books.iter().cloned().collect();
    let mut deleted_books = 0usize;
    let mut downloaded_books = 0usize;
    let mut uploaded_books = 0usize;

    // 清理被对方删除的本地书籍
    for id in &local_ids {
        if local.deleted_books.contains_key(id) {
            let folder = books_dir(root).join(id);
            if folder.exists() && fs::remove_dir_all(&folder).is_ok() {
                deleted_books += 1;
            }
        }
    }

    // 3. 拉取对方有而本地没有的书籍
    for id in &remote.books {
        if !is_valid_book_id(id) || local.deleted_books.contains_key(id) || local_ids.contains(id) {
            continue;
        }
        let book_url = format!("{base}/api/sync/lan/book/{id}?token={tok}");
        let bresp = client
            .get(&book_url)
            .send()
            .map_err(|e| format!("下载书籍 {id} 失败：{e}"))?;
        if !bresp.status().is_success() {
            continue;
        }
        let bytes = bresp
            .bytes()
            .map_err(|e| format!("读取书籍 {id} 数据失败：{e}"))?;
        let dest = books_dir(root).join(id);
        unzip_book_dir(&bytes, &dest)?;
        downloaded_books += 1;
    }

    // 4. 推送本地有而对方没有的书籍（双向同步）
    for id in &local_ids {
        if !is_valid_book_id(id) || local.deleted_books.contains_key(id) || remote_set.contains(id) {
            continue;
        }
        let folder = books_dir(root).join(id);
        let zipped = zip_book_dir(&folder)?;
        let put_url = format!("{base}/api/sync/lan/book/{id}?token={tok}");
        let presp = client
            .post(&put_url)
            .header("Content-Type", "application/zip")
            .body(zipped)
            .send()
            .map_err(|e| format!("推送书籍 {id} 失败：{e}"))?;
        if presp.status().is_success() {
            uploaded_books += 1;
        }
    }

    // 5. 合并 AI 伴读分析进度，并将合并后的全部状态回写给对方
    let companion_updated = merge_companion_map(root, &remote.companion);
    let merged_companion = collect_companion_map(root);

    local.last_sync_at = now_ms();
    let state_url = format!("{base}/api/sync/lan/state?token={tok}");
    let mut state_val = serde_json::to_value(&local).map_err(|e| e.to_string())?;
    if let Some(obj) = state_val.as_object_mut() {
        obj.insert(
            "companion".to_string(),
            serde_json::to_value(&merged_companion).map_err(|e| e.to_string())?,
        );
    }
    let state_bytes = serde_json::to_vec(&state_val).map_err(|e| e.to_string())?;
    let _ = client
        .post(&state_url)
        .header("Content-Type", "application/json")
        .body(state_bytes)
        .send();

    save_local_state(root, &local)?;

    Ok(LanPullReport {
        config_imported: true,
        uploaded_books,
        downloaded_books,
        deleted_books,
        progress_updated,
        companion_updated,
        settings_updated,
        last_sync_at: local.last_sync_at,
        state: local,
    })
}

pub fn discover_lan_peers(
    timeout_ms: u64,
    exclude_url: Option<&str>,
) -> Result<Vec<LanPeerInfo>, String> {
    let sock = UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| format!("初始化局域网发现套接字失败：{e}"))?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));

    let mut targets = vec![
        format!("255.255.255.255:{LAN_DISCOVERY_PORT}"),
        format!("127.0.0.1:{LAN_DISCOVERY_PORT}"),
    ];
    let lan_ip = detect_lan_ip();
    if let Ok(std::net::IpAddr::V4(v4)) = lan_ip.parse::<std::net::IpAddr>() {
        let oct = v4.octets();
        let sub_bcast = format!("{}.{}.{}.255:{LAN_DISCOVERY_PORT}", oct[0], oct[1], oct[2]);
        if !targets.contains(&sub_bcast) {
            targets.push(sub_bcast);
        }
    }

    for addr in &targets {
        let _ = sock.send_to(LAN_DISCOVERY_MAGIC, addr);
    }

    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms.clamp(300, 3000));
    let mut peers: Vec<LanPeerInfo> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut buf = [0u8; 1024];
    let now = now_ms();

    while std::time::Instant::now() < deadline {
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Ok(info) = serde_json::from_slice::<LanPeerInfo>(&buf[..n]) {
                    let is_self = exclude_url.is_some_and(|u| u == info.url);
                    if !is_self
                        && info.expires_at > now
                        && !info.url.is_empty()
                        && seen.insert(info.url.clone())
                    {
                        peers.push(info);
                    }
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    Ok(peers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_progress_by_latest_timestamp_and_max_ratio() {
        let mut a = ProgressState::default();
        a.positions.insert(
            "book1".to_string(),
            PositionEntry { chapter: 2, ratio: 0.3, at: 100 },
        );
        a.chapters
            .entry("book1".to_string())
            .or_default()
            .insert("2".to_string(), 0.5);

        let mut b = ProgressState::default();
        b.positions.insert(
            "book1".to_string(),
            PositionEntry { chapter: 5, ratio: 0.8, at: 200 },
        );
        b.chapters
            .entry("book1".to_string())
            .or_default()
            .insert("2".to_string(), 0.2);

        assert!(merge_progress(&mut a, &b));
        assert_eq!(a.positions["book1"].chapter, 5);
        assert_eq!(a.chapters["book1"]["2"], 0.5);
    }

    #[test]
    fn renders_qr_svg_and_roundtrips_config_bundle() {
        let svg_str = render_qr_svg("{\"type\":\"moyureader-config\",\"version\":1}").unwrap();
        assert!(svg_str.contains("<svg"));
        assert!(svg_str.contains("</svg>"));

        let tmp = tempfile::tempdir().unwrap();
        let incoming = json!({
            "type": "moyureader-config",
            "version": 1,
            "sync": {
                "provider": "s3",
                "auto_sync": true,
                "s3": {
                    "endpoint": "https://s3.example.com",
                    "region": "auto",
                    "bucket": "mybucket",
                    "prefix": "moyu/",
                    "access_key": "AK123",
                    "secret_key": "SK456",
                    "path_style": true
                }
            },
            "ai": {
                "api_key": "sk-test-123456",
                "model": "deepseek-chat",
                "base_url": "https://api.deepseek.com"
            }
        });
        settings::import_config_bundle(tmp.path(), &incoming).unwrap();
        let exported = settings::export_config_bundle(tmp.path(), true);
        assert_eq!(exported["sync"]["s3"]["bucket"], "mybucket");
        assert_eq!(exported["sync"]["s3"]["secret_key"], "SK456");
        assert_eq!(exported["ai"]["api_key"], "sk-test-123456");

        let without_ai = settings::export_config_bundle(tmp.path(), false);
        assert!(without_ai.get("ai").is_none());

        // 生成一张 PNG 二维码并用 decode_qr_image 离线解码
        let qr = QrCode::new(b"moyureader-qr-test").unwrap();
        let w = qr.width() as u32;
        let scale = 6u32;
        let quiet = 4u32;
        let size = (w + quiet * 2) * scale;
        let mut luma = image::GrayImage::from_pixel(size, size, image::Luma([255u8]));
        for y in 0..w {
            for x in 0..w {
                if qr[(x as usize, y as usize)] == qrcode::Color::Dark {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            luma.put_pixel(
                                (x + quiet) * scale + dx,
                                (y + quiet) * scale + dy,
                                image::Luma([0u8]),
                            );
                        }
                    }
                }
            }
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageLuma8(luma)
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(decode_qr_image(&png_bytes).unwrap(), "moyureader-qr-test");
    }

    #[test]
    fn merges_companion_progress_and_characters() {
        let tmp = tempfile::tempdir().unwrap();
        let book_dir = books_dir(tmp.path()).join("book1");
        fs::create_dir_all(&book_dir).unwrap();

        let vol = companion::Volume {
            index: 0,
            title: "第一卷".to_string(),
            start: 0,
            end: 10,
        };
        let mut local = companion::CompanionState::new_for_volume(&vol);
        local.analyzed_through = 3;
        local.characters.push(companion::Character {
            name: "林冲".to_string(),
            role: "major".to_string(),
            aliases: vec!["豹子头".to_string()],
            description: "八十万禁军教头".to_string(),
        });
        companion::save_state(&book_dir, 0, &local).unwrap();

        let mut remote = companion::CompanionState::new_for_volume(&vol);
        remote.analyzed_through = 7;
        remote.characters.push(companion::Character {
            name: "鲁智深".to_string(),
            role: "major".to_string(),
            aliases: vec![],
            description: "花和尚".to_string(),
        });
        let mut incoming = BookCompanionMap::new();
        let mut vols = BTreeMap::new();
        vols.insert("companion.0.json".to_string(), remote);
        incoming.insert("book1".to_string(), vols);

        assert!(merge_companion_map(tmp.path(), &incoming));
        let merged = companion::load_state(&book_dir, 0).unwrap();
        assert_eq!(merged.analyzed_through, 7);
        assert_eq!(merged.characters.len(), 2);
    }
}
