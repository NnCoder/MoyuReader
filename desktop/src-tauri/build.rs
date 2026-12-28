fn main() {
    // Tauri 2.11+ 对远程页面（http://127.0.0.1:8123）的 IPC 也会走 ACL 校验，
    // 自定义命令需要在这里声明，生成 allow-open-mini / allow-exit-mini 权限，
    // 再在 capabilities/default.json 里授予，否则会报 “Plugin not found”。
    let attributes = tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "open_mini",
            "exit_mini",
            "sample_mini_background",
            "start_mini_drag",
            "set_mini_click_through",
        ]),
    );
    tauri_build::try_build(attributes).expect("failed to run tauri-build");
}
