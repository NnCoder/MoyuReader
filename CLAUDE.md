# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A self-hosted reader that turns an `.epub` or `.txt` into a browsable web library so you can read a book one chapter at a time and copy-paste text into an LLM. It is intentionally small and simple (no database, no tests, no build step).

## Commands

This project uses [uv](https://docs.astral.sh/uv/) (Python 3.10, pinned in `.python-version`).

```bash
uv sync                          # install dependencies from pyproject.toml / uv.lock
uv run reader3.py <file.epub|file.txt>  # process one book into <name>_data/ (registers it to the library)
uv run migrate_storage.py [--dry-run]   # convert legacy book.pkl folders to manifest + chapters
uv run server.py                 # start the web server at http://127.0.0.1:8123
pnpm --dir desktop run tauri dev # optional desktop shell (starts the server automatically)
```

There is no test suite, linter, or formatter configured. Books can be renamed, re-covered or deleted from the library page's per-card `⋯` menu, or deleted in bulk via the header's `选择` mode; deleting removes the `<name>_data/` directory permanently after a confirmation dialog with a required acknowledgement checkbox.

## Architecture

Two entry points with a strict producer/consumer split:

- **`reader3.py`** (producer) — CLI that parses an EPUB offline; `txt_import.py` does the same for plain text. `book_store.py` persists the resulting `Book` as `manifest.json` + per-chapter HTML.
- **`server.py`** (consumer) — FastAPI web server that reads persisted books and serves HTML.
- **`book_source.py` + `source_rules.py` + `source_store.py` + `source_download.py`** — optional third ingestion path: import Legado (阅读) book-source JSON, search remote sites, and download a book into `<title>_data` (see “远程书源” below). `source_store.py` owns the split local JSON store. This runs inside the server, not the CLI.

### Processing pipeline (`reader3.py`)

`process_epub()` is the core function and runs in this order:

1. `ebooklib` reads the EPUB.
2. Metadata is extracted into `BookMetadata`.
3. Images are written to `images/` with sanitized filenames and an `image_map` (`original_path -> images/<safe_fname>`) is built.
4. TOC is parsed recursively (`parse_toc_recursive`, handles `tuple` / `Link` / `Section`); if empty it falls back to a flat spine-derived TOC (`get_fallback_toc`).
5. The **spine** (linear reading order) is iterated to build `ChapterContent` objects: decode/fix `<img src>`, strip dangerous tags (`clean_html_content`), extract only `<body>` inner HTML, and derive plain text (`extract_plain_text`).
6. Everything is assembled into the `Book` dataclass and written by `book_store.save_book()`.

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

`book_store.py` writes each book folder as:

```
<name>_data/
  manifest.json        # version 4.0: metadata, TOC, image map, chapter index
  chapters/0000.html   # one HTML file per spine item, numbered by order
  images/              # EPUB images only
  meta.json            # lightweight library-card summary
  cover.<ext>          # optional user cover (jpg/jpeg/png/webp/gif)
```

`manifest.json` is written last (atomically), so a half-written folder is not treated as a valid book. `StoredBook` exposes the same reading interface as `Book` (`spine` holds `ChapterInfo` entries with id/href/title/order only); `chapter_content(i)` lazily reads `chapters/NNNN.html` and caches ~16 chapters, and `chapter_text(i)` derives plain text from that HTML on demand. This avoids loading the whole book for one chapter and drops the duplicated plain-text copy from storage.

`server.py` loads books with `load_book_cached()` (`@lru_cache(maxsize=10)`), keyed by folder name — so re-running the server does not re-read the source file, but editing `reader3.py` or `txt_import.py` requires re-processing books. Legacy folders containing only `book.pkl` still load (pickle fallback, including `__main__.Book` pickles written by the old CLI); `migrate_storage.py` converts them, verifies every chapter byte-for-byte, then renames `book.pkl` to `book.pkl.bak`.

The library page reads `<name>_data/meta.json` (`id/title/authors/chapters/processed_at/source_file`) so it does not load every book manifest. It is written atomically by `_write_summary()`; folders without it fall back to loading the book once and get the cache written best-effort. Re-processing a book rebuilds the folder, so the cache is refreshed next scan.

Remote book sources, import records and favorites live in the git-ignored `reader3_sources/` directory as separate `sources.json` / `lists.json` / `favorites.json` files (`READER3_SOURCES_DIR` overrides it). Each file is written atomically with `0600` (directory `0700`) where supported, and writes are granular: importing a list rewrites only `sources.json` + `lists.json`, favorite add/remove rewrites only `favorites.json`. Legacy single-file `reader3_sources.json` is read transparently, split on first use, then archived as `.bak`; `READER3_SOURCES_FILE` remains a compatibility override that derives the new directory name. The store merges imported lists by `(bookSourceUrl.rstrip('/'), bookSourceName)`, so importing the same list again updates sources instead of duplicating them; sources sharing a URL stay distinct.

### Web server (`server.py`)

- `BOOKS_DIR = "."` (hardcoded). The library view scans the current directory for folders ending in `_data` that contain a `meta.json`, `manifest.json`, or legacy `book.pkl`.
- Routes:
  - `/` — library listing (`library.html`)
  - `POST /api/books/import` — multipart EPUB/TXT upload (`file`); streams to a temp file, validates the EPUB zip/HTML when needed, then runs `process_epub` or `process_txt` + `book_store.save_book` into `<stem>_data`. Rejects other extensions (400), duplicates (409), invalid/empty files (400), EPUBs over `MAX_IMPORT_BYTES` (200 MB) and TXT over `MAX_TXT_IMPORT_BYTES` (50 MB) with 413. TXT is parsed with the original upload name so the title falls back to the real filename, not `upload.txt`. Partial output is removed on failure.
  - `POST /api/books/{book_id}/rename` — JSON `{title}`; trims/collapses whitespace, rejects empty or >200 chars (400), legacy `book.pkl`-only books (400, migrate first). Rewrites `manifest.metadata.title` and `meta.json` atomically; the folder name (and therefore the book id / reading position / companion data) is unchanged.
  - `POST /api/books/{book_id}/cover` — multipart image (`file`), ≤`MAX_COVER_BYTES` (8 MB), format detected from magic bytes (JPG/PNG/GIF/WEBP); writes `cover.<ext>` via temp file + `os.replace` and removes other cover files.
  - `DELETE /api/books/{book_id}/cover` — removes `cover.*`, restoring the generated gradient cover.
  - `DELETE /api/books/{book_id}` — permanently removes the book folder; 409 while a source-download job for it is running; cancels a running companion analysis job first; runs under `_IMPORT_LOCK` and clears `load_book_cached`.
  - `POST /api/books/batch-delete` — JSON `{ids: [...]}` (1–200, deduped) for the library's selection mode. Deletes under one `_IMPORT_LOCK` and reports per book (`deleted` / `failed` with `detail`), so a book that is missing or still downloading does not abort the rest; clears the cache only if something was deleted.
  - `/read/{book_id}` — redirects to chapter 0
  - `/read/{book_id}/cover` — serves the custom cover (`cover.<ext>` in the book folder); cards use `/read/{id}/cover?v=<mtime>` for cache busting
  - `/read/{book_id}/{chapter_index}` — reader page (`reader.html`); `?mini=1` renders the one-sentence slacking-off strip (`mini.html`) with an optional `ratio` start position
  - `/read/{book_id}/images/{image_name}` — serves extracted images via `FileResponse`
  - `/settings` — settings page (`settings.html`) with two tabs: AI key/model and 摸鱼模式 (client-side options in `localStorage`)
  - `/companion?book=<id>` — standalone 角色与关系 page (`companion_admin.html`): per-book / per-volume manual character & relationship management; entry points are the library card `⋯` menu and the reader's companion panel ⚙ link
  - `GET/POST /api/settings/ai` — read/update AI settings; POST is JSON, never returns the raw key
  - `/sources` — remote source page (`sources.html`)
  - `GET /api/sources` — imported sources (with `supported`/`reason`) + favorites
  - `POST /api/sources/import` — fetch and merge a Legado source-list JSON (`{"url": ...}`, max 8 MB, 1000 sources)
  - `GET /api/sources/search?q=&source=&name=&page=` — search one source (URL, optionally disambiguated by `name`) or all usable sources in parallel; returns `books` + per-source `errors`
  - `POST /api/sources/favorites`, `DELETE /api/sources/favorites/{favorite_id}` — favorites CRUD (favorites store metadata only)
  - `POST /api/sources/download` — validates the book payload and starts a daemon thread; returns `job_id`
  - `GET /api/sources/download/{job_id}` — job snapshot (`status/done/total/message/error`), polled by the page
- The `limit_import_request` middleware checks `Content-Length` before the multipart body is parsed, so uploads over the global 200 MB cap are rejected early. It is path-scoped to `/api/books/import`; the stricter 50 MB TXT cap is enforced while streaming (the extension is only known after the filename is parsed).
- Imports are serialized by `_IMPORT_LOCK`; the output folder is built in place and removed if processing fails. `load_book_cached.cache_clear()` runs after a successful import.

### Templates (`templates/`)

`reader.html` does the TOC→spine index resolution in client-side JavaScript: Jinja renders a `spineMap` (`{href: order}`) and `findAndGo()` maps a TOC filename to a `/read/{book_id}/{index}` route. Linear Prev/Next navigation is computed server-side from `chapter_index`. Keep both in mind when changing TOC or navigation behavior.

The fixed top bar (`#reading-bar`) spans the full width and shows the back-to-library link, book/chapter breadcrumb and `本章/全书` progress, and stays visible while scrolling. The sidebar (`#sidebar`) starts below the bar and keeps the book title + TOC filter fixed while only the TOC list scrolls; on desktop the top bar's menu button collapses it (`html.toc-collapsed` + negative `margin-left`) so the text gets the full width, remembered in `localStorage["reader3-sidebar-collapsed"]` and applied pre-paint in the head script. `server.py` resolves the chapter label with `_find_toc_title()` — the deepest TOC entry pointing at the current spine file, because one file can back several entries (book → part → chapter) — and the full TOC path with `_find_toc_path()`, passing `current_volume`, `prev_title` and `next_title` for the chapter header (volume tag + serif title + word count) and the prev/next chapter cards. The toolbar script removes a leading content heading that duplicates the chapter title and drops leading empty `<p>` blocks from EPUB front matter. The last inline script in `reader.html` also owns the TOC filter/read marks, click-to-open quick page-turn panel (`#quick-nav`), copy-selection with toast, keyboard shortcuts (`←/→`, `Home/End`, `Esc`), the sidebar drawer (≤900px) / desktop collapse, and image lazy-loading. `#quick-nav` holds the current `本章/全书` percentages and a progress bar (updated by `updateProgress()`), the prev/next links, and the `Aa` reading-settings popover (`#reading-settings`, which opens above the panel); the top bar's `Aa` button also opens the panel, and closing it closes the popover. Per-chapter read progress lives in `localStorage["reader3-chapters:<book_id>"]` as `{chapterIndex: maxRatio}`; a title gets the read mark as a dot at ≥98%. Copy uses the browser selection; the reading area has a persistent custom scrollbar, and dragging it stops the saved-position restore from snapping back.

Reading position is remembered in `localStorage["reader3-last-position:<book_id>"]` as `{chapter, ratio, at}`. `reader.html` saves it on scroll (debounced), `pagehide`, and tab hide; on open it restores the saved `ratio` for the current chapter — but only after the companion init (`reader3-ready`) and `load`, and it keeps re-aligning while the content height shifts (novel-mode highlights/panel change the scrollable height, and scroll anchoring would otherwise distort the ratio), suppressing saves until layout is stable. `library.html` reads the same key to rewrite each card's link to the saved chapter ("继续阅读") and show the last-read line.

`library.html` is a self-contained page: gradient covers use a CRC32-selected palette derived from the title, with the title and author typeset on the cover in a serif face (a custom cover image replaces that text); cards show reading progress, the last-read date and chapter count, and a client-side search (Ctrl/Cmd+K focuses it) filters on title + author. Each card has a `⋯` menu (rename / replace or delete custom cover / delete) wired to the `/api/books/{id}` endpoints; rename and delete use native `<dialog>`s, the cover picker is a hidden file input validated client-side against `MAX_COVER_MB`, and successful actions reload the page. The `批量管理` toggle switches the grid into selection mode (`selected` map keyed by book id): clicking a card toggles it, the bar offers 全选 / 取消全选 / 删除所选, and the search filter prunes hidden cards from the selection. Delete (single or batch) opens one dialog that lists the affected titles and keeps the danger button disabled until the "我已了解" checkbox is ticked; batch uses `POST /api/books/batch-delete` and shows per-book failures. The `＋ 导入书籍` dialog accepts `.epub` / `.txt`, supports click-to-pick and drag & drop (anywhere on the page), uploads with `XMLHttpRequest` progress, and displays `detail` from the import endpoint. The dialog's busy state blocks closing/backdrop/Esc while an upload is in flight; on success it reloads the library.

### Desktop shell (`desktop/`, Tauri 2)

`desktop/` is an optional thin Tauri 2 shell, not a second frontend: the main window ends up loading the server directly, so routing, templates, reading position, and novel mode all stay in `server.py` + `templates/`. The only IPC is the mini-mode window (`open_mini` / `exit_mini`); everything else is plain HTTP.

- `app.windows[0].url` in `desktop/src-tauri/tauri.conf.json` is `index.html`: the bundled splash (`desktop/src/index.html`) shows while the server starts. `desktop/src-tauri/src/lib.rs` then navigates the window to `http://127.0.0.1:8123/`.
- `"withGlobalTauri": true` exposes `window.__TAURI__` (including `core.invoke`) to the server-rendered pages so the reader can call `open_mini`. The capability in `capabilities/default.json` covers both `main` and `mini`, and its `remote.urls` grants IPC to `http://127.0.0.1:8123/*` and `http://localhost:8123/*` — without that, IPC from the server pages is blocked.
- Tauri 2.11+ also enforces the ACL for custom commands called from remote origins. `build.rs` therefore declares `AppManifest::commands(&["open_mini", "exit_mini"])` (autogenerating `allow-open-mini` / `allow-exit-mini` under `permissions/autogenerated/`), and `capabilities/default.json` grants those two permissions. Adding a new command requires doing both again, otherwise the page gets `<cmd> not allowed. Plugin not found`. The commands must also be `async fn`: a synchronous command runs on the main thread and `WebviewWindowBuilder::build()` deadlocks there.
- The window sets `"dragDropEnabled": false`. Tauri's native drag-drop handler is on by default and swallows OS file drops before the webview sees them, which made the library's HTML5 drag-and-drop import do nothing in the desktop app (it worked in a normal browser). The app does not use Tauri's native drag-drop events, so disabling it restores the web handlers.
- Auto-start (`launch_server` in `lib.rs`): if the port is already listening it just navigates and does **not** own that process; otherwise it finds the repo root (`READER3_REPO`, cwd, exe ancestors, and in debug `CARGO_MANIFEST_DIR`), prefers `.venv/Scripts/python.exe server.py`, falls back to `uv run server.py`, polls TCP readiness for up to 45s, and reports failures/timeouts to the splash via `window.reader3Status(...)`.
- The spawned `Child` is kept in `ServerState` and killed with `taskkill /PID <pid> /T /F` on `RunEvent::Exit` (the tree matters because `uv run`/the venv launcher may spawn the real Python). An attached server is left running.
- The splash also polls `http://127.0.0.1:8123` itself, so a server the user starts manually is picked up even if auto-start fails. Release-mode server output goes to `%LOCALAPPDATA%\Reader3\server.log`.
- `pnpm --dir desktop install`, then `pnpm --dir desktop run tauri dev`; `pnpm --dir desktop run tauri build` produces an installer.
- `desktop/src-tauri/.cargo/config.toml` is git-ignored and may hold a crates.io mirror for slow networks.
- Changing the server host/port requires updating `SERVER_PORT`/`SERVER_URL` in `lib.rs`, the splash URL in `desktop/src/index.html`, and the `uvicorn.run` bind in `server.py`.

### 摸鱼模式（桌面端）

The reading page's top bar shows a `摸鱼` button (`#bar-mini`, next to `Aa`) only when `showEntry` is on in `reader3-mini-settings` (the settings page's 显示「摸鱼」按钮 switch); it defaults off, and the entry refuses with a toast while off. The entry used to live in the `Aa` popover; it is now a top-bar button and the popover no longer contains mini-mode controls. Clicking it (and Alt+M, via `window.reader3StartMini`) opens the pre-entry dialog `#mini-dialog` (`showModal`) instead of entering immediately: it lists the controls (hover wheel, keyboard while focused, `Esc`/`⌂`) and offers quick style settings (background mode, overlay opacity, font size, max sentence length, window width, default anchor — read from and written back to `reader3-mini-settings`, with a live preview), plus a 更多设置 link. 取消 or Esc closes it; 确认进入 saves the settings, closes the dialog and calls `openMini()`. In the desktop app `openMini` calls the Rust `open_mini` command, which creates a second `mini` `WebviewWindow` — borderless, transparent, always-on-top, `skipTaskbar`, no shadow — loading `/read/{book_id}/{chapter}?mini=1&ratio=<current scroll ratio>`. The main window is hidden; the mini window is ~560×140 by default (width/anchor come from the settings tab).

- `templates/mini.html` is a standalone, AI-free page: it splits the chapter plain text into sentences (`Intl.Segmenter`, falling back to punctuation scanning; long sentences are split at commas up to `maxLen`) and shows exactly one. Chapter headings such as `第X章` / `Chapter N` are skipped. Crossing a chapter boundary navigates to the next/previous chapter with `?at=end` when going back.
- The mouse wheel works whenever the cursor is over the strip (no click or focus needed — Windows routes wheel messages to the hovered window); the keyboard (`↓/PageDown/Space`, `↑/PageUp/Shift+Space`, `Home/End`) works while the strip is focused. There are no global next/prev hotkeys. `Esc`, the hover `⌂` button, and closing the window (Alt+F4 / system close) all do the same thing: save the mini position and navigate the main window back to it. The window close is intercepted with `onCloseRequested` (which needs `core:window:allow-destroy` in the capability, because Tauri prevents the close while a JS listener exists and the API destroys the window itself).
- `Alt+M` is a global shortcut registered with `tauri-plugin-global-shortcut`: on a reader page it invokes `window.reader3StartMini()` in the main window (exposed by `reader.html`) so the strip opens at the current chapter and scroll ratio; with a mini window already open it shows/hides it; elsewhere it is still the boss key (hides/restores the main window). The shortcut is registered in `lib.rs`; a conflict only logs a warning.
- Position handoff uses the existing keys: mini writes `reader3-mini-pos:<book>` (`{chapter, sentence}`) and `reader3-last-position:<book>` (`{chapter, ratio}`) on navigation and before exiting; `exit_mini` navigates the main window back to the mini's chapter, so the reader's normal restore logic lands near the same sentence. On open, the mini prefers the saved sentence for the current chapter when it is within ~3 sentences of the position it was opened from (exact resume after exiting and re-entering); if the main reader has moved further away, it follows the passed scroll ratio instead.
- Appearance options (`reader3-mini-settings`): whether the reader entry is shown (default off); semi-transparent dark background (default) or fully transparent, with an adjustable overlay opacity (`bgAlpha`, 20–80%, default 40% — only the semi mode); font size; max sentence length; window width; default anchor. They live in the settings page's 摸鱼模式 tab and are read by both `mini.html` and the reader's top-bar button. Every control change is persisted to localStorage immediately (the 保存 button is kept as an explicit confirmation), and an open `mini.html` follows changes through a `storage` listener — appearance, font size and a sentence re-split at the same relative position. Pure-transparent mode defaults to dark text with a white glow so it reads over Word/Excel; the option can force white or dark.
- Browser fallback (no Tauri): the same URL opens in a `window.open` popup; it cannot stay on top or be transparent, and `Esc`/closing it navigates the opener back to the chapter when possible.

## Porting / replication

`docs/IMPLEMENTATION.md` records the design reasoning and processing pipeline in full, aimed at replicating this reader to other platforms. Read it before restructuring the EPUB-parsing logic or porting to another client/framework. Key boundary: the parsing pipelines (`reader3.py` for EPUB, `txt_import.py` for plain text) are platform-agnostic; only persistence (`book_store.py`, now a JSON manifest + per-chapter HTML that other platforms can read directly) and the serving/UI layer (`server.py` + templates) need to change per platform.

## AI 伴读（小说模式）

`reader.html` has a "小说模式" (novel mode) toggle that adds an AI companion panel: it highlights character names in the text and shows a character relationship graph + per-character timeline, distinguishing the protagonist from other roles. Highlighting covers **canonical character names and non-generic aliases** (nicknames, codenames, short forms); generic titles/honorifics (国王、教父、老板、医生、先生、父亲、老大 …) are deliberately **not** wrapped as clickable names, because they can refer to different people even within one chapter and readers can disambiguate from context. The stoplist is `GENERIC_TITLES` in `reader.html` and only filters aliases — a canonical name that happens to equal a generic word still highlights. When a canonical name carries a generic title (e.g. 曼弗雷迪院长), `derivedTitleAliases()` also recognizes the bare stem (曼弗雷迪) and the title-first form (院长曼弗雷迪), so the phrase is highlighted as one mention instead of being split into 院长 + 弗雷迪 (where 弗雷迪 could wrongly match another character). The panel header reads `小说模式 · <当前卷名>` (the volume title from `companion.get_volumes()`, which falls back to the book title for single-volume books). The relationship graph is **empty by default** — it only renders after the reader clicks a highlighted character name in the text (there is no protagonist/first-character fallback). The panel has no add/relationship/view-all controls; those live on the standalone `/companion` page. The timeline shows **only the currently selected character's** events (global "plot" events are excluded; switch characters by clicking another highlighted name in the text), with a sticky header showing that character's name/role, and auto-scrolls to the chapter group matching the current reading position (marked 当前). Events after the current chapter are hidden by default (spoiler guard): the tab ends with `已隐藏 N 条后文事件（防剧透）` and a `显示后文（可能剧透）` toggle, which reveals the future groups marked 后文. When the stored analysis is ahead of the current position (`analyzed_through > chapter_index`, e.g. after jumping back from a later chapter or reading in another tab), the status line says so and the panel shows a note that character descriptions/relationships may contain later-book information — those are latest-state snapshots and are not filtered.

- **`companion.py`** — data model (`CompanionState` / `Volume` / `Character` / `Relationship` / `TimelineEvent`), JSON persistence to `<book>_data/companion.<卷序号>.json` (one file per volume — trilogies/合集 are split by top-level TOC entries via `get_volumes()`), prompt building, and incremental analysis. `chapter_aliases` (`{"<spine index>": {"小丑": "角色标准名"}}`) records what a genuinely ambiguous **non-generic** alias refers to in that chapter; generic titles/honorifics are neither requested as aliases nor highlighted, because they can switch referents even inside one chapter. Old state files may still list them as aliases and keep `chapter_aliases` entries; the frontend filters them through `GENERIC_TITLES`, so they produce no clickable spans. `merge_states()` updates it per alias (newer analysis wins; targets must be known characters), and the reader prefers local click choices > `chapter_aliases[当前章]` > a unique alias. Aliases shared by several characters with no binding are highlighted neutrally and open a candidate chooser instead of jumping to a potentially wrong character; the chosen binding is remembered per chapter in `localStorage["reader3-alias-bindings:<book_id>"]` (ticking 本卷都这样 stores it under `v:<volume index>` instead, which chapter entries override) and may target any known character (even one whose `aliases` does not list the word). `analyze_step()` analyzes at most ~16K chars per step — long chapters are split into segments across steps, with `target` clamped to the current volume — and persists after each step. The model is prompted to return **only new or changed entries**; `merge_states()` merges them locally, so the output does not grow with the whole book's character/relationship/timeline count (which used to exceed `max_tokens` and truncate the JSON). Relationships are current-state: re-outputting a pair (either direction) replaces all of that pair's older relationships, and a character's `role` can be corrected later (e.g. an emphasized side character demoted from `protagonist` to `supporting`); missing `role`/`description` fields keep the existing values.
- **`settings.py`** — local runtime settings, currently AI only. Saved to `reader3_settings.json` in the project root (git-ignored; override with `READER3_SETTINGS_FILE`), written atomically with `0600` where supported. `get_ai_settings()` resolves **saved file > environment / `.env` > defaults**; `ai_status()` returns a masked key (`sk-1…6f8f`) and never the raw one; `update_ai_settings(api_key="")` removes the saved key so it falls back to env. `ai_status`/`update_ai_settings` back `/settings` and `/api/settings/ai`.
- **`deepseek.py`** — DeepSeek API client (OpenAI-compatible, stdlib `urllib`, no third-party deps). Key/model/base URL come from `settings.get_ai_settings()` on every call (also `DEEPSEEK_API_KEY`/`DEEPSEEK_MODEL`/`DEEPSEEK_BASE_URL` env or `.env` fallbacks), so saving a key in the settings page takes effect without restarting the server.
- **Analysis model** — incremental & background ("slow catch-up"): `_catchup_worker` in `server.py` steps through chapters with sleeps between steps, so a user who has already read to the middle of a book can keep reading while the AI reads the backlog and catches up. Results are only *shown* once `analyzed_through` is within 1 chapter of the current position (`CATCHUP_GAP` in `reader.html`).
- **Non-AI (manual) mode** — without a configured key, the same panel works via manual CRUD (`POST/DELETE /api/companion/{book_id}/characters|relationships`), but the editing UI lives on the standalone `/companion` page (`companion_admin.html`, rendered with the same `books` summaries), not in the reading panel. That page picks a book + volume, lists all characters and relationships, and calls the same APIs with `?chapter=<卷起始章>`; adding a character with an existing name updates it (aliases are unioned). Entries: the library card `⋯` menu ("角色与关系", `/companion?book=<id>`) and the panel header's ⚙ link; the empty-state/status links also go there. Highlighting and the graph operate off the same per-volume state file.
- **Relationship graph UI** (`reader.html`) — pure-SVG ego-graph (no library): drag-to-pan + wheel-to-zoom; clicking a node "jumps" to re-center on that character, with a back stack (`graphHistory`/`graphPos` + `goBack()`) and a `← 后退` button in the panel and the fullscreen overlay. The character popup (from clicking a name in the text) also embeds a small graph preview and closes on scroll.

Key endpoints (under `/api/companion/{book_id}`): `GET /` (state + analysis status), `POST /analyze?through=N`, plus character/relationship upsert + delete. All accept `?chapter=N` to select the current volume; AI and manual modes share the same per-volume `companion.<卷序号>.json` — the only difference is who writes it.

## 远程书源

`/sources` (`templates/sources.html`) imports a [Legado / 阅读](https://github.com/gedoor/legado) book-source JSON list, searches it, favorites books, and downloads one into the local library. The UI is self-contained: source list + status, search (all usable sources or one), result cards with 收藏/下载, favorites list, and a fixed download-progress box that polls the job; on success it links to `/read/<book_id>/0`.

- **`source_rules.py`** — rule engine. `apply_rule(rule, nodes, ctx)` returns `(values, as_html)` and tries, per `&&`/`||` part: `@css:` → `@XPath:` → JSONPath (`$…`) → `{{template}}` → XPath (`//` or `/`) → CSS. Supports Legado shorthand (`class.x.0@tag.a.0@text`, `id.x`, `tag.x`, `children[N]`, `text.xxx`, indices `.0`/`.-1`/`.!-1`, bare `!0`, slices `[0:1]`), `##pattern##replacement`, and JSON dict-key steps for JSON sources. `@js:` / `<js>` suffixes are stripped (the base rule is used); JS-only rules are unsupported.
- **`book_source.py`** — `BookSource`, favorites, and search. `BookSource.support_status()` decides whether a source is usable (type 0, non-JS `searchUrl`, and `bookList/name/bookUrl`, `chapterList/chapterName/chapterUrl`, `content` rules). `search_all()` runs usable sources in a 6-thread pool and dedupes by `(source_url, book_url)`.
- **`source_store.py`** — local store for sources/favorites/import records, split under `reader3_sources/`; handles per-file atomic writes, lazy migration of the legacy single file, and the store lock.
- **`source_download.py`** — download pipeline, imported by `server.py` as a sibling module. `fetch_chapters()` follows `tocUrl` and `nextTocUrl` (≤30 pages); `fetch_content()` follows `nextContentUrl` (≤10 pages), applies `replaceRegex`, and sanitizes to `<p>` HTML. `download_book()` fetches the TOC + every chapter, tolerates individual chapter failures (fails only if all fail), writes into a temp dir and `os.replace`s it to `<title>_data`.
- **HTTP `Fetcher`** — urllib + cookie jar, gzip, redirects, 15 s timeout, decompressed response caps, charset detection (declared → UTF-8 → `txt_import.decode_text` → GB18030/BIG5), and one unverified-SSL retry on certificate errors. URLs are checked for http(s) and against localhost/private/reserved IPs (`READER3_SOURCE_ALLOW_PRIVATE=1` lifts this for fixtures); source JSON is untrusted data and its JavaScript is never executed.
- **Download jobs** — `POST /api/sources/download` accepts either `title` or `name` (the UI sends search/favorite objects) and resolves the source by URL + `source_name`, because several sources can share one `bookSourceUrl`. Jobs are in-memory (`_SOURCE_JOBS`, 1 h TTL), duplicate running downloads and existing `<book_id>_data` are rejected with 409; failure cleans up its temp directory and never deletes an existing book folder. Downloaded books use one synthetic root TOC entry (all chapters as children), so novel-mode sees a single volume; there are no images.

## Gotchas

- Content is rendered with `{{ content | safe }}`; safety relies on `clean_html_content()` stripping scripts/iframes/forms/inputs/comments, not on output escaping. TXT content is escaped when `txt_import.py` builds its `<h2>/<p>` HTML, so no EPUB-specific cleaning runs on it. Remote-source content goes through `source_download._clean_content_html()` instead, which drops script/style/iframe/object/svg/etc., `on*`/`style` attributes, and non-http(s) `href`s.
- Image serving sanitizes with `os.path.basename()` only; `BOOKS_DIR` being `.` means path handling assumes the server runs from the project root.
- `reader3.py` deletes and rebuilds the entire `output_dir` on every run (`shutil.rmtree`); `process_txt` does the same after parsing succeeds.
- TXT chapter/volume detection is regex- and heuristic-based (`_CN_HEADING`, `_CN_SPECIAL`, `_EN_HEADING`); a line that starts like a heading but is prose can create a spurious chapter. Heading-only sections are skipped, which also removes the chapter list many TXT files put at the top.
