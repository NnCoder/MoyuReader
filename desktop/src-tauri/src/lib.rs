//! 墨鱼阅读桌面壳：桌面端（Windows 托盘 / 摸鱼小窗 / 拉起本地服务）与
//! Android 端（进程内启动本地服务）各自一个入口。

#[cfg(desktop)]
mod app_desktop;
#[cfg(mobile)]
mod app_mobile;

#[cfg(desktop)]
pub fn run() {
    app_desktop::run();
}

#[cfg(mobile)]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    app_mobile::run();
}
