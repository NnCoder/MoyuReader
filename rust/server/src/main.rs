//! reader3-server 可执行入口；主要实现位于 `lib.rs`（同时供 Android 进程内嵌启动）。

fn main() {
    reader3_server::run_main();
}
