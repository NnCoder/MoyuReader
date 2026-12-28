# 墨鱼阅读 Desktop (Tauri 2)

A thin desktop shell that opens the existing 墨鱼阅读 web UI at
`http://127.0.0.1:8123`. It adds no frontend code — the page is served by the
Rust server in `rust/server/`, and the shell uses the same origin and
`localStorage` keys as the web version (the WebView2 profile itself is separate
from your browser).

## Run

The shell starts the Rust server automatically:

```bash
pnpm --dir desktop install    # first time only
pnpm --dir desktop run tauri dev
```

In development it runs `cargo run --manifest-path rust/server/Cargo.toml` so the
current source is used. In release builds it first looks for
`rust/server/target/release/reader3-server(.exe)` (or the debug binary), then
falls back to `cargo run --release`. Set `READER3_SERVER_BIN` to force a
specific binary, or start the server yourself with:

```bash
cargo run --manifest-path rust/server/Cargo.toml   # from the repository root
```

## Build

```bash
cargo build --release --manifest-path rust/server/Cargo.toml   # optional: prebuild server binary
pnpm --dir desktop run tauri build
```

The window URL is configured in `src-tauri/tauri.conf.json`
(`app.windows[0].url`). Change it there if the server moves.
