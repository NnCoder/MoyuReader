use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tauri::{
    Manager, PhysicalPosition, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
#[cfg(windows)]
use windows_sys::Win32::Foundation::HWND;

const DEFAULT_SERVER_PORT: u16 = 8123;
const MINI_LABEL: &str = "mini";
const TRAY_ID: &str = "reader3-mini-tray";
const MINI_WIDTH: f64 = 560.0;
const MINI_HEIGHT: f64 = 140.0;
const READY_TIMEOUT: Duration = Duration::from_secs(45);

fn server_port() -> u16 {
    std::env::var("READER3_PORT")
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(DEFAULT_SERVER_PORT)
}

fn server_url() -> String {
    format!("http://127.0.0.1:{}/", server_port())
}

#[derive(Default)]
struct ServerState {
    /// 由本应用启动的服务进程；若启动时服务已在运行，这里保持 None（不接管别人的进程）。
    child: Mutex<Option<Child>>,
}

fn server_is_up() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], server_port()));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn is_repo_root(dir: &Path) -> bool {
    dir.join("rust").join("server").join("Cargo.toml").is_file()
        && dir.join("templates").join("reader.html").is_file()
}

/// 依次尝试环境变量、当前目录、可执行文件所在目录的父级，以及 `tauri dev` 的源码目录。
fn find_repo_root() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("READER3_REPO") {
        let dir = PathBuf::from(value);
        if is_repo_root(&dir) {
            return Some(dir);
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        if is_repo_root(&cwd) {
            return Some(cwd);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(Path::to_path_buf);
        for _ in 0..7 {
            let current = match dir {
                Some(d) => d,
                None => break,
            };
            if is_repo_root(&current) {
                return Some(current);
            }
            dir = current.parent().map(Path::to_path_buf);
        }
    }

    #[cfg(debug_assertions)]
    {
        let dev_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..");
        if is_repo_root(&dev_root) {
            return Some(dev_root);
        }
    }

    None
}

fn log_file_path(root: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        if !base.trim().is_empty() {
            return PathBuf::from(base).join("Reader3").join("server.log");
        }
    }
    root.join("reader3_server.log")
}

/// 启动 Rust 后端（`rust/server`）。
///
/// 开发模式用 `cargo run` 确保跑的是当前源码；发布模式优先直接启动已构建的
/// release 可执行文件，找不到时再退回 `cargo run --release`。
fn spawn_server(root: &Path) -> Result<Child, String> {
    let mut candidates: Vec<(String, Command)> = Vec::new();

    if let Ok(value) = std::env::var("READER3_SERVER_BIN") {
        let value = value.trim();
        if !value.is_empty() {
            candidates.push((value.to_string(), Command::new(value)));
        }
    }

    let manifest = root.join("rust").join("server").join("Cargo.toml");
    #[cfg(windows)]
    let server_exe = "reader3-server.exe";
    #[cfg(not(windows))]
    let server_exe = "reader3-server";

    if cfg!(debug_assertions) {
        let mut cmd = Command::new("cargo");
        cmd.arg("run")
            .arg("--manifest-path")
            .arg(&manifest);
        candidates.push((
            "cargo run --manifest-path rust/server/Cargo.toml".to_string(),
            cmd,
        ));

        let debug_bin = root
            .join("rust")
            .join("server")
            .join("target")
            .join("debug")
            .join(server_exe);
        if debug_bin.is_file() {
            candidates.push((debug_bin.display().to_string(), Command::new(&debug_bin)));
        }
    } else {
        for profile in ["release", "debug"] {
            let bin = root
                .join("rust")
                .join("server")
                .join("target")
                .join(profile)
                .join(server_exe);
            if bin.is_file() {
                candidates.push((bin.display().to_string(), Command::new(&bin)));
                break;
            }
        }
        let mut cmd = Command::new("cargo");
        cmd.arg("run")
            .arg("--release")
            .arg("--manifest-path")
            .arg(&manifest);
        candidates.push((
            "cargo run --release --manifest-path rust/server/Cargo.toml".to_string(),
            cmd,
        ));
    }

    let log_path = log_file_path(root);
    let mut errors: Vec<String> = Vec::new();

    for (label, mut cmd) in candidates {
        cmd.current_dir(root);

        if cfg!(debug_assertions) {
            // 开发模式下把服务日志直接输出到 `tauri dev` 的终端
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        } else {
            if let Some(parent) = log_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                if let Ok(err_file) = file.try_clone() {
                    cmd.stdout(Stdio::from(file)).stderr(Stdio::from(err_file));
                }
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            if !cfg!(debug_assertions) {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
        }

        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) => errors.push(format!("{label} -> {err}")),
        }
    }

    Err(errors.join("；"))
}

fn navigate_to_server(window: &tauri::WebviewWindow) {
    if let Ok(url) = tauri::Url::parse(&server_url()) {
        let _ = window.navigate(url);
    }
}

/// 把字符串安全地嵌进 JS 源码（不引入 serde 依赖）。
fn js_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn show_status(window: &tauri::WebviewWindow, message: &str, is_error: bool) {
    let script = format!(
        "window.reader3Status && window.reader3Status({}, {});",
        js_string(message),
        is_error
    );
    let _ = window.eval(&script);
}

// ---------- 摸鱼模式：置顶透明单句小窗 ----------

/// 只允许小窗加载本机阅读器页面，避免网页内容借 IPC 打开任意地址。
/// 端口跟随本地服务（`READER3_PORT`，默认 8123），不能写死。
fn is_reader_url(url: &str) -> bool {
    let Ok(parsed) = tauri::Url::parse(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() != "http" || (host != "127.0.0.1" && host != "localhost") {
        return false;
    }
    let Some(port) = parsed.port() else {
        return false;
    };
    (port == server_port() || port == DEFAULT_SERVER_PORT) && parsed.path().starts_with("/read/")
}

/// 摸鱼窗口最近一次的位置（物理像素，左上角）。用来区分「程序摆放」和「用户拖动」：
/// 只有和这里记录不一致的移动才视为用户拖动并落盘。
static LAST_MINI_POSITION: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// 摸鱼小窗是否处于「鼠标穿透」状态：开启后鼠标事件直接落到下层窗口。
static MINI_CLICK_THROUGH: AtomicBool = AtomicBool::new(false);
/// 托盘菜单里的「鼠标穿透」勾选项，用于和设置页/小窗状态同步。
static MINI_CLICK_THROUGH_ITEM: Mutex<Option<tauri::menu::CheckMenuItem<tauri::Wry>>> =
    Mutex::new(None);
/// 摸鱼小窗的 HWND：鼠标穿透后窗口收不到鼠标事件，低级鼠标钩子靠它判断光标是否在小窗上。
#[cfg(windows)]
static MINI_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Alt+左键拖动是否正在进行（用来到达鼠标松开时吞掉抬起事件）。
#[cfg(windows)]
static MINI_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
/// 供鼠标钩子回调转发滚轮/拖动事件使用。
#[cfg(windows)]
static MINI_APP: OnceLock<tauri::AppHandle> = OnceLock::new();

#[cfg(windows)]
fn record_mini_hwnd(mini: &tauri::WebviewWindow) {
    if let Ok(hwnd) = mini.hwnd() {
        MINI_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
    }
}

/// 把鼠标穿透状态应用到摸鱼小窗和托盘勾选项（不写 localStorage，由页面负责保存）。
fn apply_mini_click_through(app: &tauri::AppHandle, enabled: bool) {
    MINI_CLICK_THROUGH.store(enabled, Ordering::Relaxed);
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        if let Err(err) = mini.set_ignore_cursor_events(enabled) {
            eprintln!("[reader3] 设置鼠标穿透失败：{err}");
        }
    }
    if let Ok(guard) = MINI_CLICK_THROUGH_ITEM.lock() {
        if let Some(item) = guard.as_ref() {
            let _ = item.set_checked(enabled);
        }
    }
}

/// 托盘菜单切换鼠标穿透：同时通知摸鱼小窗更新设置并给出提示。
fn toggle_mini_click_through(app: &tauri::AppHandle) {
    let enabled = !MINI_CLICK_THROUGH.load(Ordering::Relaxed);
    apply_mini_click_through(app, enabled);
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        let _ = mini.eval(format!(
            "window.reader3ApplyClickThrough && window.reader3ApplyClickThrough({});",
            enabled
        ));
    }
}

fn mini_position_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("mini-window.txt"))
}

/// 读取上次拖动后的位置；落在所有显示器之外（例如副屏被拔掉）时返回 None。
fn load_mini_position(app: &tauri::AppHandle) -> Option<(i32, i32)> {
    let text = std::fs::read_to_string(mini_position_file(app)?).ok()?;
    let (x, y) = text.trim().split_once(',')?;
    let pos = (x.trim().parse::<i32>().ok()?, y.trim().parse::<i32>().ok()?);
    let visible = app.available_monitors().map(|monitors| {
        monitors.iter().any(|m| {
            let origin = m.position();
            let size = m.size();
            pos.0 >= origin.x - 40
                && pos.1 >= origin.y - 40
                && (pos.0 as i64) < origin.x as i64 + size.width as i64 - 60
                && (pos.1 as i64) < origin.y as i64 + size.height as i64 - 40
        })
    });
    if visible.unwrap_or(false) {
        Some(pos)
    } else {
        None
    }
}

fn save_mini_position(app: &tauri::AppHandle, pos: (i32, i32)) {
    let Some(file) = mini_position_file(app) else {
        return;
    };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(file, format!("{},{}", pos.0, pos.1));
}

fn anchor_position(
    app: &tauri::AppHandle,
    width: f64,
    height: f64,
    anchor: &str,
) -> Option<(f64, f64)> {
    let main = app.get_webview_window("main")?;
    let monitor = main.primary_monitor().ok().flatten()?;
    let scale = monitor.scale_factor();
    let size = monitor.size();
    let screen_w = size.width as f64 / scale;
    let screen_h = size.height as f64 / scale;
    let margin = 40.0;
    let x = if anchor == "bl" || anchor == "tl" {
        margin
    } else {
        screen_w - width - margin
    };
    let y = if anchor == "tl" || anchor == "tr" {
        margin + 40.0
    } else {
        screen_h - height - 120.0
    };
    Some((x.max(0.0), y.max(0.0)))
}

/// 摸鱼模式期间在 Windows 系统托盘展示图标，退出摸鱼或回到主界面后隐藏。
fn set_tray_visible(app: &tauri::AppHandle, visible: bool) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(visible);
    }
}

fn show_mini_from_tray(app: &tauri::AppHandle) {
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        if !mini.is_visible().unwrap_or(false) {
            let _ = mini.show();
        }
        let _ = mini.set_focus();
    }
}

fn restore_main_from_tray(app: &tauri::AppHandle) {
    set_tray_visible(app, false);
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        // 走 mini.html 自己的 exitToMain 流程：保存当前位置、通知主窗口跳转并关闭摸鱼窗
        let _ = mini.eval("window.reader3ExitToMain ? window.reader3ExitToMain() : undefined");
        // 页面尚未加载完或脚本异常时的兜底：稍后强制关窗，由 Destroyed 事件恢复主窗口
        let fallback = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1200));
            if let Some(mini) = fallback.get_webview_window(MINI_LABEL) {
                let _ = mini.close();
            }
        });
    } else if let Some(main) = app.get_webview_window("main") {
        let _ = main.show();
        let _ = main.set_focus();
    }
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{CheckMenuItem, Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let show_item = MenuItem::with_id(app, "show_mini", "显示摸鱼小窗", true, None::<&str>)?;
    let main_item = MenuItem::with_id(app, "restore_main", "回到主界面", true, None::<&str>)?;
    let click_item = CheckMenuItem::with_id(
        app,
        "toggle_click_through",
        "鼠标穿透",
        true,
        MINI_CLICK_THROUGH.load(Ordering::Relaxed),
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 墨鱼阅读", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &main_item, &click_item, &quit_item])?;
    if let Ok(mut slot) = MINI_CLICK_THROUGH_ITEM.lock() {
        *slot = Some(click_item);
    }

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("墨鱼阅读 · 摸鱼模式")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            if event.id() == "show_mini" {
                show_mini_from_tray(app);
            } else if event.id() == "restore_main" {
                restore_main_from_tray(app);
            } else if event.id() == "toggle_click_through" {
                toggle_mini_click_through(app);
            } else if event.id() == "quit" {
                app.exit(0);
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_mini_from_tray(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    let tray = builder.build(app)?;
    // 只在摸鱼模式下展示，普通阅读时隐藏
    tray.set_visible(false)?;
    Ok(())
}

#[tauri::command]
async fn open_mini(
    app: tauri::AppHandle,
    url: String,
    width: Option<f64>,
    height: Option<f64>,
    anchor: Option<String>,
    always_on_top: Option<bool>,
    click_through: Option<bool>,
) -> Result<(), String> {
    eprintln!("[reader3] open_mini 请求：{url}");
    if !is_reader_url(&url) {
        eprintln!("[reader3] open_mini 已拒绝：只允许打开本机阅读页面");
        return Err("只允许打开本机阅读页面".to_string());
    }
    let parsed = tauri::Url::parse(&url).map_err(|err| {
        eprintln!("[reader3] open_mini 地址解析失败：{err}");
        err.to_string()
    })?;
    let pinned = always_on_top.unwrap_or(true);
    let click_through = click_through.unwrap_or(false);

    // 已经开过就复用（可能被 Alt+M 隐藏），同时导航到当前章节
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        #[cfg(windows)]
        record_mini_hwnd(&mini);
        let _ = mini.navigate(parsed);
        let _ = mini.set_always_on_top(pinned);
        apply_mini_click_through(&app, click_through);
        let _ = mini.show();
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.hide();
        }
        let _ = mini.set_focus();
        set_tray_visible(&app, true);
        eprintln!("[reader3] 已复用摸鱼窗口");
        return Ok(());
    }

    let width = width.unwrap_or(MINI_WIDTH).clamp(320.0, 1200.0);
    let height = height.unwrap_or(MINI_HEIGHT).clamp(90.0, 400.0);

    // 上次拖动到的位置优先；没有记录（或记录的位置已不在任何屏幕上）时按默认角落摆放。
    let saved_position = load_mini_position(&app);

    let mut builder = WebviewWindowBuilder::new(&app, MINI_LABEL, WebviewUrl::External(parsed))
        .title("墨鱼阅读")
        .inner_size(width, height)
        .min_inner_size(280.0, 80.0)
        .resizable(true)
        .decorations(false)
        .transparent(true)
        .always_on_top(pinned)
        .skip_taskbar(true)
        .shadow(false)
        .visible(false)
        .focused(true);

    if saved_position.is_none() {
        if let Some((x, y)) =
            anchor_position(&app, width, height, anchor.as_deref().unwrap_or("br"))
        {
            builder = builder.position(x, y);
        }
    }

    let mini = match builder.build() {
        Ok(mini) => {
            eprintln!("[reader3] 已创建摸鱼窗口 {width}x{height}");
            #[cfg(windows)]
            record_mini_hwnd(&mini);
            mini
        }
        Err(err) => {
            eprintln!("[reader3] 创建摸鱼窗口失败：{err}");
            return Err(err.to_string());
        }
    };

    // 恢复位置用物理坐标，避免多屏不同缩放时逻辑坐标换算偏差。
    if let Some((x, y)) = saved_position {
        let _ = mini.set_position(PhysicalPosition::new(x, y));
    }

    // 记录程序刚摆好的位置，并监听窗口移动：用户拖动后把新位置落盘，下次进入直接复用。
    if let Ok(pos) = mini.outer_position() {
        *LAST_MINI_POSITION.lock().unwrap() = Some((pos.x, pos.y));
    }
    let event_app = app.clone();
    mini.on_window_event(move |event| {
        if let WindowEvent::Moved(pos) = event {
            let mut last = LAST_MINI_POSITION.lock().unwrap();
            if last.as_ref() != Some(&(pos.x, pos.y)) {
                *last = Some((pos.x, pos.y));
                save_mini_position(&event_app, (pos.x, pos.y));
            }
        }
    });

    apply_mini_click_through(&app, click_through);
    let _ = mini.show();
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.hide();
    }
    let _ = mini.set_focus();
    set_tray_visible(&app, true);
    Ok(())
}

/// 摸鱼小窗启动或设置变化时同步鼠标穿透状态（保存到 localStorage 由页面自己完成）。
#[tauri::command]
async fn set_mini_click_through(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    apply_mini_click_through(&app, enabled);
    Ok(())
}

/// 采样摸鱼小窗背后的桌面亮度（0–255，取窗口中位数，忽略小窗自身的文字像素），
/// 用于纯透明模式下自动选择白字/深色字。非 Windows 或采样失败时返回 None。
#[cfg(windows)]
fn sample_mini_background_luminance(app: &tauri::AppHandle) -> Option<f64> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };

    let mini = app.get_webview_window(MINI_LABEL)?;
    let pos = mini.outer_position().ok()?;
    let size = mini.outer_size().ok()?;
    let width = size.width as i32;
    let height = size.height as i32;
    if width <= 0 || height <= 0 {
        return None;
    }

    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        if screen.is_null() {
            return None;
        }
        let mem = CreateCompatibleDC(screen);
        if mem.is_null() {
            ReleaseDC(std::ptr::null_mut(), screen);
            return None;
        }

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(
            mem,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if bmp.is_null() || bits.is_null() {
            DeleteDC(mem);
            ReleaseDC(std::ptr::null_mut(), screen);
            return None;
        }

        let old = SelectObject(mem, bmp);
        let copied = BitBlt(mem, 0, 0, width, height, screen, pos.x, pos.y, SRCCOPY);
        let luminance = if copied != 0 {
            let pixels =
                std::slice::from_raw_parts(bits as *const u8, (width as usize) * (height as usize) * 4);
            let step_x = (width / 48).max(1) as usize;
            let step_y = (height / 24).max(1) as usize;
            let mut values = Vec::new();
            let mut y = 0usize;
            while y < height as usize {
                let row = y * width as usize * 4;
                let mut x = 0usize;
                while x < width as usize {
                    let i = row + x * 4;
                    let b = pixels[i] as u32;
                    let g = pixels[i + 1] as u32;
                    let r = pixels[i + 2] as u32;
                    values.push((2126 * r + 7152 * g + 722 * b) / 10000);
                    x += step_x;
                }
                y += step_y;
            }
            if values.is_empty() {
                None
            } else {
                // 取中位数：小窗里的文字只占少数像素，不会把结果带偏
                values.sort_unstable();
                Some(values[values.len() / 2] as f64)
            }
        } else {
            None
        };

        SelectObject(mem, old);
        DeleteObject(bmp);
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        luminance
    }
}

#[tauri::command]
async fn sample_mini_background(app: tauri::AppHandle) -> Option<f64> {
    #[cfg(windows)]
    {
        sample_mini_background_luminance(&app)
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        None
    }
}

#[tauri::command]
async fn exit_mini(app: tauri::AppHandle, main_url: Option<String>) -> Result<(), String> {
    set_tray_visible(&app, false);
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        let _ = mini.close();
    }
    if let Some(main) = app.get_webview_window("main") {
        if let Some(url) = main_url {
            if is_reader_url(&url) {
                if let Ok(parsed) = tauri::Url::parse(&url) {
                    let _ = main.navigate(parsed);
                }
            }
        }
        let _ = main.show();
        let _ = main.set_focus();
    }
    Ok(())
}

/// Win+D / 「显示桌面」会把桌面窗口提到普通窗口之上；未置顶的摸鱼小窗因此被桌面盖住。
/// 前台切到桌面（Progman / WorkerW）时，把未置顶的小窗抬到桌面之上，但随后立即恢复非置顶，
/// 这样桌面上仍能看到小窗，切换到其他应用时它又会被正常遮挡。
#[cfg(windows)]
fn spawn_mini_desktop_watch(app: tauri::AppHandle) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE,
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
        WS_EX_TOPMOST,
    };

    std::thread::spawn(move || {
        let mut raised_for_desktop = false;
        loop {
            std::thread::sleep(Duration::from_millis(120));

            let desktop_foreground = unsafe {
                let fg = GetForegroundWindow();
                if fg.is_null() {
                    false
                } else {
                    let mut buf = [0u16; 32];
                    let len = GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32);
                    let len = len.max(0) as usize;
                    let class = String::from_utf16_lossy(&buf[..len]);
                    class.eq_ignore_ascii_case("Progman")
                        || class.eq_ignore_ascii_case("WorkerW")
                }
            };

            if !desktop_foreground {
                raised_for_desktop = false;
                continue;
            }
            if raised_for_desktop {
                continue;
            }

            let Some(mini) = app.get_webview_window(MINI_LABEL) else {
                continue;
            };
            if !mini.is_visible().unwrap_or(false) {
                continue;
            }
            let Ok(hwnd) = mini.hwnd() else {
                continue;
            };
            let raw = hwnd.0 as HWND;

            unsafe {
                if (GetWindowLongPtrW(raw, GWL_EXSTYLE) & WS_EX_TOPMOST as isize) != 0 {
                    // 已置顶的小窗本来就会留在桌面之上
                    continue;
                }
                let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
                // 先置顶再取消置顶：窗口回到普通 z-order 的最上层（高于桌面），但不保持置顶
                SetWindowPos(raw, HWND_TOPMOST, 0, 0, 0, 0, flags);
                std::thread::sleep(Duration::from_millis(20));
                SetWindowPos(raw, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
            }
            raised_for_desktop = true;
        }
    });
}

/// 手动拖动摸鱼小窗（替代 `data-tauri-drag-region` 触发的 `start_dragging`）。
///
/// Windows 下 tao 的 `drag_window` 在窗口刚 hide/show 时可能进入不了系统移动循环，
/// 内部 `dragging` 标志一直保持 true，之后所有 `start_dragging` 都会被忽略（窗口再也拖不动）。
/// 这里改为在独立线程里跟随光标直接 `SetWindowPos`，不依赖 tao 的拖拽状态，左键松开即结束。
#[tauri::command]
async fn start_mini_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(windows)]
    {
        // HWND 是裸指针，不是 Send；在线程间用 usize 传递，回到线程内再还原。
        let hwnd = window.hwnd().map_err(|err| err.to_string())?.0 as usize;
        std::thread::spawn(move || mini_drag_loop(hwnd as HWND));
        Ok(())
    }
    #[cfg(not(windows))]
    {
        window.start_dragging().map_err(|err| err.to_string())
    }
}

#[cfg(windows)]
fn mini_drag_loop(hwnd: HWND) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    };

    unsafe {
        let mut start_cursor = POINT { x: 0, y: 0 };
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetCursorPos(&mut start_cursor) == 0 || GetWindowRect(hwnd, &mut rect) == 0 {
            return;
        }
        let (win_x, win_y) = (rect.left, rect.top);
        let mut last = (win_x, win_y);
        loop {
            if (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8000) == 0 {
                break;
            }
            let mut cursor = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut cursor) == 0 {
                break;
            }
            let x = win_x + (cursor.x - start_cursor.x);
            let y = win_y + (cursor.y - start_cursor.y);
            if (x, y) != last {
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                last = (x, y);
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
}

/// 鼠标穿透时小窗本身收不到鼠标事件，用低级鼠标钩子补回两类操作：
/// - 滚轮：光标在小窗上时吞掉滚轮并转发给页面翻句；
/// - Alt + 左键拖动：吞掉按下事件并移动小窗（其余点击照常落到下层窗口）。
#[cfg(windows)]
unsafe extern "system" fn mini_mouse_hook(
    code: i32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    unsafe {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LMENU, VK_RMENU};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetWindowRect, IsWindowVisible, MSLLHOOKSTRUCT, WM_LBUTTONDOWN,
        WM_LBUTTONUP, WM_MOUSEWHEEL,
    };

    if code < 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let msg = wparam as u32;
    if msg != WM_MOUSEWHEEL && msg != WM_LBUTTONDOWN && msg != WM_LBUTTONUP {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    if !MINI_CLICK_THROUGH.load(Ordering::Relaxed) {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let hwnd = MINI_HWND.load(Ordering::Relaxed) as HWND;
    if hwnd.is_null() || IsWindowVisible(hwnd) == 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    if msg == WM_LBUTTONUP {
        if MINI_DRAG_ACTIVE.swap(false, Ordering::Relaxed) {
            return 1;
        }
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    let info = &*(lparam as *const MSLLHOOKSTRUCT);
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    let inside = info.pt.x >= rect.left
        && info.pt.x < rect.right
        && info.pt.y >= rect.top
        && info.pt.y < rect.bottom;
    if !inside {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }

    if msg == WM_MOUSEWHEEL {
        let raw = ((info.mouseData >> 16) & 0xFFFF) as i16;
        if raw == 0 {
            return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
        }
        // 浏览器 deltaY：向下滚为正；Windows 滚轮 delta 向下为负，这里取反后转发。
        let delta = -(raw as i32);
        if let Some(app) = MINI_APP.get() {
            let app = app.clone();
            std::thread::spawn(move || {
                if let Some(mini) = app.get_webview_window(MINI_LABEL) {
                    let _ = mini.eval(format!(
                        "window.reader3MiniWheel && window.reader3MiniWheel({});",
                        delta
                    ));
                }
            });
        }
        return 1;
    }

    // WM_LBUTTONDOWN：只有按住 Alt 时才拦截用于拖动，否则放行给下层窗口
    let alt_down = ((GetAsyncKeyState(VK_LMENU as i32) | GetAsyncKeyState(VK_RMENU as i32))
        as u16
        & 0x8000)
        != 0;
    if !alt_down {
        return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
    }
    if MINI_DRAG_ACTIVE.swap(true, Ordering::Relaxed) {
        return 1;
    }
    let hwnd_addr = hwnd as usize;
    std::thread::spawn(move || mini_drag_loop(hwnd_addr as HWND));
    1
    }
}

#[cfg(windows)]
fn spawn_mini_mouse_hook() {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, SetWindowsHookExW, TranslateMessage, WH_MOUSE_LL,
    };

    std::thread::spawn(|| unsafe {
        let hook = SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(mini_mouse_hook),
            GetModuleHandleW(std::ptr::null()),
            0,
        );
        if hook.is_null() {
            eprintln!("[reader3] 安装鼠标钩子失败：鼠标穿透时滚轮翻句和 Alt+拖动将不可用");
            return;
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

/// Alt+M：
/// - 已有摸鱼条：显示/隐藏它；
/// - 没有摸鱼条且在阅读页：让阅读页按当前章节和滚动比例打开摸鱼条（快速进入）；
/// - 其它情况仍是老板键：隐藏/恢复主窗口。
fn toggle_mini(app: &tauri::AppHandle) {
    if let Some(mini) = app.get_webview_window(MINI_LABEL) {
        if mini.is_visible().unwrap_or(false) {
            let _ = mini.hide();
        } else {
            let _ = mini.show();
            let _ = mini.set_focus();
        }
        return;
    }

    let Some(main) = app.get_webview_window("main") else {
        return;
    };

    if !main.is_visible().unwrap_or(false) {
        let _ = main.show();
        let _ = main.set_focus();
        return;
    }

    let on_reader_page = main
        .url()
        .map(|url| url.path().starts_with("/read/"))
        .unwrap_or(false);

    if on_reader_page {
        // reader.html 暴露的入口：当前章节 + 实时滚动比例一起带进小窗
        let _ = main.eval("window.reader3StartMini && window.reader3StartMini();");
        return;
    }

    let _ = main.hide();
}

fn launch_server(app: tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };

    // 把实际服务地址告诉启动页，自定义端口时轮询和「手动打开」也指向正确端口。
    let script = format!(
        "window.reader3ServerUrl && window.reader3ServerUrl({});",
        js_string(&server_url())
    );
    let _ = window.eval(&script);

    // 服务已在运行（用户自己启动的，或上一次残留）：直接接入，退出时也不去杀它
    if server_is_up() {
        navigate_to_server(&window);
        return;
    }

    let Some(root) = find_repo_root() else {
        // 独立安装包（无源码目录）模式下，直接在进程内启动内嵌服务端，数据写入应用数据目录。
        let root = app
            .path()
            .app_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("moyu-reader"));
        if let Err(err) = std::fs::create_dir_all(&root) {
            eprintln!("[reader3] 创建数据目录失败：{err}");
        }
        let port = server_port();
        unsafe {
            std::env::set_var("READER3_PORT", port.to_string());
            std::env::set_var("READER3_REPO", &root);
            std::env::set_var("READER3_SETTINGS_FILE", root.join("reader3_settings.json"));
            std::env::set_var("READER3_SOURCES_DIR", root.join("reader3_sources"));
            std::env::set_var("READER3_ZLIBRARY_FILE", root.join("reader3_zlibrary.json"));
        }
        reader3_server::spawn_embedded(root, port);

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if server_is_up() {
                show_status(&window, "服务已就绪，正在打开…", false);
                navigate_to_server(&window);
                return;
            }
            if Instant::now() > deadline {
                show_status(
                    &window,
                    "内置服务启动超时，请检查端口 8123 是否被占用后重试。",
                    true,
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };

    match spawn_server(&root) {
        Ok(child) => {
            if let Ok(mut guard) = app.state::<ServerState>().child.lock() {
                *guard = Some(child);
            }

            let deadline = Instant::now() + READY_TIMEOUT;
            loop {
                if server_is_up() {
                    show_status(&window, "服务已就绪，正在打开…", false);
                    navigate_to_server(&window);
                    return;
                }

                // 服务进程提前退出（例如依赖缺失、端口冲突）时尽快报错，而不是干等超时
                let mut exit_code = None;
                if let Ok(mut guard) = app.state::<ServerState>().child.lock() {
                    if let Some(child) = guard.as_mut() {
                        if let Ok(Some(status)) = child.try_wait() {
                            exit_code = Some(status.code());
                            guard.take();
                        }
                    }
                }
                if let Some(code) = exit_code {
                    let detail = code
                        .map(|c| format!("退出码 {c}"))
                        .unwrap_or_else(|| "已退出".to_string());
                    show_status(
                        &window,
                        &format!(
                            "本地服务启动失败（{detail}）。\n请确认 Rust 后端可正常编译（cargo build --manifest-path rust/server/Cargo.toml），或查看日志：{}",
                            log_file_path(&root).display()
                        ),
                        true,
                    );
                    return;
                }

                if Instant::now() >= deadline {
                    show_status(
                        &window,
                        &format!(
                            "本地服务启动超时。\n请确认 {} 端口没有被占用，或在项目目录手动运行 cargo run --manifest-path rust/server/Cargo.toml 后点「手动打开」。",
                            server_port()
                        ),
                        true,
                    );
                    return;
                }

                std::thread::sleep(Duration::from_millis(400));
            }
        }
        Err(err) => {
            show_status(
                &window,
                &format!(
                    "无法启动本地服务：{err}\n请确认已安装 Rust 工具链，或手动运行 cargo run --manifest-path rust/server/Cargo.toml。"
                ),
                true,
            );
        }
    }
}

fn stop_server(app: &tauri::AppHandle) {
    let Some(state) = app.try_state::<ServerState>() else {
        return;
    };
    let Ok(mut guard) = state.child.lock() else {
        return;
    };
    let Some(mut child) = guard.take() else {
        return;
    };

    // Windows 下 `cargo run` 会再起一个服务子进程，用 taskkill /T 把整棵进程树收掉
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", pid.as_str(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }

    let _ = child.kill();
    let _ = child.wait();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        // 应用已在运行时再次启动 exe（快捷方式/开始菜单）不再开第二个窗口，
        // 而是在已有实例里执行一次和 Alt+M 完全相同的切换。
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            toggle_mini(app);
        }))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state() == ShortcutState::Pressed
                        && shortcut.matches(Modifiers::ALT, Code::KeyM)
                    {
                        toggle_mini(app);
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            open_mini,
            exit_mini,
            sample_mini_background,
            start_mini_drag,
            set_mini_click_through
        ])
        .manage(ServerState::default())
        .setup(|app| {
            let shortcut = Shortcut::new(Some(Modifiers::ALT), Code::KeyM);
            if let Err(err) = app.global_shortcut().register(shortcut) {
                eprintln!("[reader3] 注册摸鱼快捷键 Alt+M 失败：{err}");
            }

            let handle = app.handle().clone();
            std::thread::spawn(move || launch_server(handle));
            #[cfg(windows)]
            {
                let _ = MINI_APP.set(app.handle().clone());
                spawn_mini_desktop_watch(app.handle().clone());
                spawn_mini_mouse_hook();
            }
            if let Err(err) = setup_tray(app) {
                eprintln!("[reader3] 创建托盘图标失败：{err}");
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Reader3 desktop");

    app.run(|app_handle, event| match event {
        RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } if label == MINI_LABEL => {
            // 用户直接关掉摸鱼窗时恢复主窗口，避免应用“消失”在后台
            set_tray_visible(app_handle, false);
            apply_mini_click_through(app_handle, false);
            #[cfg(windows)]
            {
                MINI_HWND.store(0, Ordering::Relaxed);
                MINI_DRAG_ACTIVE.store(false, Ordering::Relaxed);
            }
            if let Some(main) = app_handle.get_webview_window("main") {
                let _ = main.show();
                let _ = main.set_focus();
            }
        }
        RunEvent::Exit => stop_server(app_handle),
        _ => {}
    });
}
