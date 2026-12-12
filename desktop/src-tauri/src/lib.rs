use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::{Manager, RunEvent};

const SERVER_PORT: u16 = 8123;
const SERVER_URL: &str = "http://127.0.0.1:8123/";
const READY_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Default)]
struct ServerState {
    /// 由本应用启动的服务进程；若启动时服务已在运行，这里保持 None（不接管别人的进程）。
    child: Mutex<Option<Child>>,
}

fn server_is_up() -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], SERVER_PORT));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

fn is_repo_root(dir: &Path) -> bool {
    dir.join("server.py").is_file() && dir.join("pyproject.toml").is_file()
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

/// 优先用项目的 .venv（`uv sync` 会创建），避免 `uv run` 再包一层子进程；
/// 找不到 .venv 时退回 `uv run server.py`。
fn spawn_server(root: &Path) -> Result<Child, String> {
    let mut candidates: Vec<(String, Command)> = Vec::new();

    #[cfg(windows)]
    let venv_python = root.join(".venv").join("Scripts").join("python.exe");
    #[cfg(not(windows))]
    let venv_python = root.join(".venv").join("bin").join("python");

    if venv_python.is_file() {
        let mut cmd = Command::new(&venv_python);
        cmd.arg("server.py");
        candidates.push((venv_python.display().to_string(), cmd));
    }

    let mut uv_cmd = Command::new("uv");
    uv_cmd.args(["run", "server.py"]);
    candidates.push(("uv run server.py".to_string(), uv_cmd));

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
    if let Ok(url) = tauri::Url::parse(SERVER_URL) {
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

fn launch_server(app: tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };

    // 服务已在运行（用户自己启动的，或上一次残留）：直接接入，退出时也不去杀它
    if server_is_up() {
        navigate_to_server(&window);
        return;
    }

    let Some(root) = find_repo_root() else {
        show_status(
            &window,
            "找不到 Reader3 项目目录（需要 server.py 和 pyproject.toml）。\n可以设置环境变量 READER3_REPO 指向项目目录，或手动运行 uv run server.py 后点「手动打开」。",
            true,
        );
        return;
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
                            "本地服务启动失败（{detail}）。\n请检查依赖是否已安装（uv sync），或查看日志：{}",
                            log_file_path(&root).display()
                        ),
                        true,
                    );
                    return;
                }

                if Instant::now() >= deadline {
                    show_status(
                        &window,
                        "本地服务启动超时。\n请确认 8123 端口没有被占用，或在项目目录手动运行 uv run server.py 后点「手动打开」。",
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
                    "无法启动本地服务：{err}\n请先执行 uv sync，或手动运行 uv run server.py。"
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

    // Windows 下 `uv run` 会再起一个 python 子进程，用 taskkill /T 把整棵进程树收掉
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
        .manage(ServerState::default())
        .setup(|app| {
            let handle = app.handle().clone();
            std::thread::spawn(move || launch_server(handle));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Reader3 desktop");

    app.run(|app_handle, event| {
        if matches!(event, RunEvent::Exit) {
            stop_server(app_handle);
        }
    });
}
