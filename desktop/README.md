# Reader3 Desktop (Tauri 2)

A thin desktop shell that opens the existing Reader3 web UI at
`http://127.0.0.1:8123`. It adds no frontend code and no IPC — the page is
served by `server.py`, and the shell uses the same origin and `localStorage`
keys as the web version (the WebView2 profile itself is separate from your
browser).

## Run

```bash
uv run server.py              # from the repository root
pnpm --dir desktop install    # first time only
pnpm --dir desktop run tauri dev
```

## Build

```bash
pnpm --dir desktop run tauri build
```

The window URL is configured in `src-tauri/tauri.conf.json`
(`app.windows[0].url`). Change it there if the server moves.
