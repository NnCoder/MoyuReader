//! Android 入口：Android 上无法像桌面一样拉起 `reader3-server` 子进程，
//! 因此把 `reader3-server` 作为库编进 APK，在当前进程内监听 127.0.0.1，
//! 再让主窗口加载本地服务页面（模板已编译进二进制，数据写入应用私有目录）。

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use tauri::Manager;

const SERVER_PORT: u16 = 8123;

pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let root = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("moyu-reader"));
            if let Err(err) = std::fs::create_dir_all(&root) {
                eprintln!("[reader3] 创建数据目录失败：{err}");
            }
            // 所有可写数据都落在应用私有目录里，服务内部沿用同一套环境变量约定。
            // 这里在启动服务线程之前一次性设置，之后不再修改，避免并发读写环境变量。
            unsafe {
                std::env::set_var("READER3_PORT", SERVER_PORT.to_string());
                std::env::set_var("READER3_REPO", &root);
                std::env::set_var("READER3_SETTINGS_FILE", root.join("reader3_settings.json"));
                std::env::set_var("READER3_SOURCES_DIR", root.join("reader3_sources"));
                std::env::set_var("READER3_ZLIBRARY_FILE", root.join("reader3_zlibrary.json"));
            }
            eprintln!("[reader3] Android 数据目录：{}", root.display());

            reader3_server::spawn_embedded(root, SERVER_PORT);

            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let addr = SocketAddr::from(([127, 0, 0, 1], SERVER_PORT));
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    if TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok() {
                        break;
                    }
                    if Instant::now() > deadline {
                        if let Some(win) = handle.get_webview_window("main") {
                            let _ = win.eval(
                                "window.reader3Status && window.reader3Status('本地服务启动超时，请重试或重启应用。', true);",
                            );
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                if let Some(win) = handle.get_webview_window("main") {
                    let url = format!("http://127.0.0.1:{SERVER_PORT}/");
                    if let Ok(parsed) = tauri::Url::parse(&url) {
                        let _ = win.navigate(parsed);
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building 墨鱼阅读")
        .run(|_, _| {});
}
