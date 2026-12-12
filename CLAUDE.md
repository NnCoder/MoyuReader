# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A self-hosted reader that turns an `.epub` or `.txt` into a browsable web library so you can read a book one chapter at a time and copy-paste text into an LLM. It is intentionally small and simple (no database, no tests, no build step).

## Commands

This project uses [uv](https://docs.astral.sh/uv/) (Python 3.10, pinned in `.python-version`).

```bash
uv sync                          # install dependencies from pyproject.toml / uv.lock
uv run reader3.py <file.epub|file.txt>  # process one book into <name>_data/ (registers it to the library)
uv run server.py                 # start the web server at http://127.0.0.1:8123
pnpm --dir desktop run tauri dev # optional desktop shell (starts the server automatically)
```

There is no test suite, linter, or formatter configured. To delete a book from the library, delete its `<name>_data/` directory.

## Architecture

Two entry points with a strict producer/consumer split:

- **`reader3.py`** (producer) — CLI that parses an EPUB offline and persists the result; `txt_import.py` does the same for plain text.
- **`server.py`** (consumer) — FastAPI web server that reads persisted books and serves HTML.

### Processing pipeline (`reader3.py`)

`process_epub()` is the core function and runs in this order:

1. `ebooklib` reads the EPUB.
2. Metadata is extracted into `BookMetadata`.
3. Images are written to `images/` with sanitized filenames and an `image_map` (`original_path -> images/<safe_fname>`) is built.
4. TOC is parsed recursively (`parse_toc_recursive`, handles `tuple` / `Link` / `Section`); if empty it falls back to a flat spine-derived TOC (`get_fallback_toc`).
5. The **spine** (linear reading order) is iterated to build `ChapterContent` objects: decode/fix `<img src>`, strip dangerous tags (`clean_html_content`), extract only `<body>` inner HTML, and derive plain text (`extract_plain_text`).
6. Everything is assembled into the `Book` dataclass and pickled.

### TXT pipeline (`txt_import.py`)

`process_txt()` produces the same `Book`/`ChapterContent`/`TOCEntry` objects, so serving, companion analysis, and reading-position logic are unchanged. It is stdlib-only (no extra dependency):

1. Decode bytes: BOM (UTF-8/UTF-16/UTF-32) → strict UTF-8 → otherwise GB18030 vs BIG5 (`big5hkscs`) scored by the density of common Chinese characters and punctuation, with BOM-less UTF-16 candidates added when NUL bytes are present. A score gap is normally large (~900 vs ~70).
2. Extract `书名: / 作者:` lines from the front matter (before the first heading, max 40 lines); the filename stem is the title fallback.
3. Split on headings: `第X章/回/节/话/集` (chapter) and `第X卷/部/篇` (volume), plus `楔子/序章/番外/…` and English `Chapter N / Part X`. Heading-only sections are skipped (this also drops the chapter list some TXT files put at the top), but volume entries stay in the TOC and point at their first chapter.
4. TOC shape: volumes (if any) are top-level TOC entries with chapters as children; otherwise a synthetic root entry (book title) holds all chapters. This matters because `companion.get_volumes()` splits analysis units by **top-level** TOC entries — a flat TOC would create one volume per chapter.
5. With no recognizable heading, fall back to ~15,000-character chunks (`第 N 节`), split at sentence punctuation where possible.
6. Each non-empty section becomes one spine page: plain text is converted to `<h2>heading</h2>` + `<p>` paragraphs (blank-line/line-length heuristics decide hard-wrapped vs one-paragraph-per-line English), and the plain-text field joins paragraphs with blank lines for copy/search/AI.

TXT imports have no images; everything else (library cards, reading position, novel mode) works identically.

### Data model (in `reader3.py`)

The master object is `Book` (`metadata`, `spine`, `toc`, `images`, plus `source_file`/`processed_at`/`version`). A physical EPUB file is a `ChapterContent`; a logical navigation entry is a `TOCEntry` (recursive via `children`). The distinction matters: one spine file can back multiple TOC entries.

### Persistence

The whole `Book` is serialized with `pickle` to `<name>_data/book.pkl`. `server.py` loads it with `load_book_cached()` (`@lru_cache(maxsize=10)`), keyed by folder name — so re-running the server does not re-read the source file, but editing `reader3.py` or `txt_import.py` requires re-processing books.

The library also keeps a light `<name>_data/meta.json` summary (`id/title/authors/chapters/processed_at/source_file`) so the home page does not unpickle every `book.pkl`. It is written atomically by `_write_summary()`; legacy folders without it fall back to `book.pkl` once and get the cache written best-effort. Re-processing a book rebuilds the folder, so the cache is refreshed next scan.

### Web server (`server.py`)

- `BOOKS_DIR = "."` (hardcoded). The library view scans the current directory for folders ending in `_data` that contain a `book.pkl`.
- Routes:
  - `/` — library listing (`library.html`)
  - `POST /api/books/import` — multipart EPUB/TXT upload (`file`); streams to a temp file, validates the EPUB zip/HTML when needed, then runs `process_epub` or `process_txt` + `save_to_pickle` into `<stem>_data`. Rejects other extensions (400), duplicates (409), invalid/empty files (400), EPUBs over `MAX_IMPORT_BYTES` (200 MB) and TXT over `MAX_TXT_IMPORT_BYTES` (50 MB) with 413. TXT is parsed with the original upload name so the title falls back to the real filename, not `upload.txt`. Partial output is removed on failure.
  - `/read/{book_id}` — redirects to chapter 0
  - `/read/{book_id}/{chapter_index}` — reader page (`reader.html`)
  - `/read/{book_id}/images/{image_name}` — serves extracted images via `FileResponse`
  - `/settings` — AI key/model settings page (`settings.html`)
  - `GET/POST /api/settings/ai` — read/update AI settings; POST is JSON, never returns the raw key
- The `limit_import_request` middleware checks `Content-Length` before the multipart body is parsed, so uploads over the global 200 MB cap are rejected early. It is path-scoped to `/api/books/import`; the stricter 50 MB TXT cap is enforced while streaming (the extension is only known after the filename is parsed).
- Imports are serialized by `_IMPORT_LOCK`; the output folder is built in place and removed if processing fails. `load_book_cached.cache_clear()` runs after a successful import.

### Templates (`templates/`)

`reader.html` does the TOC→spine index resolution in client-side JavaScript: Jinja renders a `spineMap` (`{href: order}`) and `findAndGo()` maps a TOC filename to a `/read/{book_id}/{index}` route. Linear Prev/Next navigation is computed server-side from `chapter_index`. Keep both in mind when changing TOC or navigation behavior.

The fixed top bar (`#reading-bar`) shows book/chapter title and `本章/全书` progress, hides while scrolling down, and returns on scroll-up or hover near the top. `server.py` resolves the chapter label with `_find_toc_title()` — the deepest TOC entry pointing at the current spine file, because one file can back several entries (book → part → chapter). The last inline script in `reader.html` also owns the TOC filter/read marks, copy-chapter/copy-selection with toast, keyboard shortcuts (`←/→`, `Home/End`, `Esc`), the ≤900px sidebar drawer, and image lazy-loading. Per-chapter read progress lives in `localStorage["reader3-chapters:<book_id>"]` as `{chapterIndex: maxRatio}`; a title gets the read mark at ≥98%. Copy uses the rendered `.book-content` `innerText` (it preserves paragraph breaks) and falls back to the server-extracted text embedded as JSON.

Reading position is remembered in `localStorage["reader3-last-position:<book_id>"]` as `{chapter, ratio, at}`. `reader.html` saves it on scroll (debounced), `pagehide`, and tab hide; on open it restores the saved `ratio` for the current chapter — but only after the companion init (`reader3-ready`) and `load`, and it keeps re-aligning while the content height shifts (novel-mode highlights/panel change the scrollable height, and scroll anchoring would otherwise distort the ratio), suppressing saves until layout is stable. `library.html` reads the same key to rewrite each card's link to the saved chapter ("继续阅读") and show the last-read line.

`library.html` is a self-contained page: gradient "covers" are derived server-side from the title (first alphanumeric character + a CRC32-selected palette), cards show chapter count/date/reading progress, and a client-side search filters on title + author. The `＋ 导入书籍` dialog accepts `.epub` / `.txt`, supports click-to-pick and drag & drop (anywhere on the page), uploads with `XMLHttpRequest` progress, and displays `detail` from the import endpoint. The dialog's busy state blocks closing/backdrop/Esc while an upload is in flight; on success it reloads the library.

### Desktop shell (`desktop/`, Tauri 2)

`desktop/` is an optional thin Tauri 2 shell, not a second frontend: the main window ends up loading the server directly, so routing, templates, reading position, and novel mode all stay in `server.py` + `templates/`. There is no IPC.

- `app.windows[0].url` in `desktop/src-tauri/tauri.conf.json` is `index.html`: the bundled splash (`desktop/src/index.html`) shows while the server starts. `desktop/src-tauri/src/lib.rs` then navigates the window to `http://127.0.0.1:8123/`.
- Auto-start (`launch_server` in `lib.rs`): if the port is already listening it just navigates and does **not** own that process; otherwise it finds the repo root (`READER3_REPO`, cwd, exe ancestors, and in debug `CARGO_MANIFEST_DIR`), prefers `.venv/Scripts/python.exe server.py`, falls back to `uv run server.py`, polls TCP readiness for up to 45s, and reports failures/timeouts to the splash via `window.reader3Status(...)`.
- The spawned `Child` is kept in `ServerState` and killed with `taskkill /PID <pid> /T /F` on `RunEvent::Exit` (the tree matters because `uv run`/the venv launcher may spawn the real Python). An attached server is left running.
- The splash also polls `http://127.0.0.1:8123` itself, so a server the user starts manually is picked up even if auto-start fails. Release-mode server output goes to `%LOCALAPPDATA%\Reader3\server.log`.
- `pnpm --dir desktop install`, then `pnpm --dir desktop run tauri dev`; `pnpm --dir desktop run tauri build` produces an installer.
- `desktop/src-tauri/.cargo/config.toml` is git-ignored and may hold a crates.io mirror for slow networks.
- Changing the server host/port requires updating `SERVER_PORT`/`SERVER_URL` in `lib.rs`, the splash URL in `desktop/src/index.html`, and the `uvicorn.run` bind in `server.py`.

## Porting / replication

`docs/IMPLEMENTATION.md` records the design reasoning and processing pipeline in full, aimed at replicating this reader to other platforms. Read it before restructuring the EPUB-parsing logic or porting to another client/framework. Key boundary: the parsing pipelines (`reader3.py` for EPUB, `txt_import.py` for plain text) are platform-agnostic; only serialization (`pickle`) and the serving/UI layer (`server.py` + templates) need to change per platform.

## AI 伴读（小说模式）

`reader.html` has a "小说模式" (novel mode) toggle that adds an AI companion panel: it highlights character names in the text and shows a character relationship graph + per-character timeline, distinguishing the protagonist from other roles. The timeline only shows character-attributed events (global "plot" events are excluded), has a sticky character filter chip row, and auto-scrolls to the chapter group matching the current reading position (marked 当前).

- **`companion.py`** — data model (`CompanionState` / `Volume` / `Character` / `Relationship` / `TimelineEvent`), JSON persistence to `<book>_data/companion.<卷序号>.json` (one file per volume — trilogies/合集 are split by top-level TOC entries via `get_volumes()`), prompt building, and incremental analysis. `analyze_step()` analyzes at most ~16K chars per step — long chapters are split into segments across steps, with `target` clamped to the current volume — and persists after each step. The model is prompted to return **only new or changed entries**; `merge_states()` merges them locally, so the output does not grow with the whole book's character/relationship/timeline count (which used to exceed `max_tokens` and truncate the JSON).
- **`settings.py`** — local runtime settings, currently AI only. Saved to `reader3_settings.json` in the project root (git-ignored; override with `READER3_SETTINGS_FILE`), written atomically with `0600` where supported. `get_ai_settings()` resolves **saved file > environment / `.env` > defaults**; `ai_status()` returns a masked key (`sk-1…6f8f`) and never the raw one; `update_ai_settings(api_key="")` removes the saved key so it falls back to env. `ai_status`/`update_ai_settings` back `/settings` and `/api/settings/ai`.
- **`deepseek.py`** — DeepSeek API client (OpenAI-compatible, stdlib `urllib`, no third-party deps). Key/model/base URL come from `settings.get_ai_settings()` on every call (also `DEEPSEEK_API_KEY`/`DEEPSEEK_MODEL`/`DEEPSEEK_BASE_URL` env or `.env` fallbacks), so saving a key in the settings page takes effect without restarting the server.
- **Analysis model** — incremental & background ("slow catch-up"): `_catchup_worker` in `server.py` steps through chapters with sleeps between steps, so a user who has already read to the middle of a book can keep reading while the AI reads the backlog and catches up. Results are only *shown* once `analyzed_through` is within 1 chapter of the current position (`CATCHUP_GAP` in `reader.html`).
- **Non-AI (manual) mode** — without a configured key, the same panel works via manual CRUD (`POST/DELETE /api/companion/{book_id}/characters|relationships`). Highlighting and the graph operate off the same per-volume state file. The panel header has a ⚙ link to `/settings`; when unconfigured, the status line also links there.
- **Relationship graph UI** (`reader.html`) — pure-SVG ego-graph (no library): drag-to-pan + wheel-to-zoom; clicking a node "jumps" to re-center on that character, with a back stack (`graphHistory`/`graphPos` + `goBack()`) and a `← 后退` button in the panel and the fullscreen overlay. The character popup (from clicking a name in the text) also embeds a small graph preview and closes on scroll.

Key endpoints (under `/api/companion/{book_id}`): `GET /` (state + analysis status), `POST /analyze?through=N`, plus character/relationship upsert + delete. All accept `?chapter=N` to select the current volume; AI and manual modes share the same per-volume `companion.<卷序号>.json` — the only difference is who writes it.

## Gotchas

- Content is rendered with `{{ content | safe }}`; safety relies on `clean_html_content()` stripping scripts/iframes/forms/inputs/comments, not on output escaping. TXT content is escaped when `txt_import.py` builds its `<h2>/<p>` HTML, so no EPUB-specific cleaning runs on it.
- Image serving sanitizes with `os.path.basename()` only; `BOOKS_DIR` being `.` means path handling assumes the server runs from the project root.
- `reader3.py` deletes and rebuilds the entire `output_dir` on every run (`shutil.rmtree`); `process_txt` does the same after parsing succeeds.
- TXT chapter/volume detection is regex- and heuristic-based (`_CN_HEADING`, `_CN_SPECIAL`, `_EN_HEADING`); a line that starts like a heading but is prose can create a spurious chapter. Heading-only sections are skipped, which also removes the chapter list many TXT files put at the top.
