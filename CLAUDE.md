# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A self-hosted EPUB reader that turns an `.epub` into a browsable web library so you can read a book one chapter at a time and copy-paste text into an LLM. It is intentionally small and simple (no database, no tests, no build step).

## Commands

This project uses [uv](https://docs.astral.sh/uv/) (Python 3.10, pinned in `.python-version`).

```bash
uv sync                          # install dependencies from pyproject.toml / uv.lock
uv run reader3.py <file.epub>    # process one EPUB into <name>_data/ (registers it to the library)
uv run server.py                 # start the web server at http://127.0.0.1:8123
pnpm --dir desktop run tauri dev # optional desktop shell (server must already be running)
```

There is no test suite, linter, or formatter configured. To delete a book from the library, delete its `<name>_data/` directory.

## Architecture

Two entry points with a strict producer/consumer split:

- **`reader3.py`** (producer) — CLI that parses an EPUB offline and persists the result.
- **`server.py`** (consumer) — FastAPI web server that reads persisted books and serves HTML.

### Processing pipeline (`reader3.py`)

`process_epub()` is the core function and runs in this order:

1. `ebooklib` reads the EPUB.
2. Metadata is extracted into `BookMetadata`.
3. Images are written to `images/` with sanitized filenames and an `image_map` (`original_path -> images/<safe_fname>`) is built.
4. TOC is parsed recursively (`parse_toc_recursive`, handles `tuple` / `Link` / `Section`); if empty it falls back to a flat spine-derived TOC (`get_fallback_toc`).
5. The **spine** (linear reading order) is iterated to build `ChapterContent` objects: decode/fix `<img src>`, strip dangerous tags (`clean_html_content`), extract only `<body>` inner HTML, and derive plain text (`extract_plain_text`).
6. Everything is assembled into the `Book` dataclass and pickled.

### Data model (in `reader3.py`)

The master object is `Book` (`metadata`, `spine`, `toc`, `images`, plus `source_file`/`processed_at`/`version`). A physical EPUB file is a `ChapterContent`; a logical navigation entry is a `TOCEntry` (recursive via `children`). The distinction matters: one spine file can back multiple TOC entries.

### Persistence

The whole `Book` is serialized with `pickle` to `<name>_data/book.pkl`. `server.py` loads it with `load_book_cached()` (`@lru_cache(maxsize=10)`), keyed by folder name — so re-running the server does not re-read the EPUB, but editing `reader3.py` requires re-processing books.

### Web server (`server.py`)

- `BOOKS_DIR = "."` (hardcoded). The library view scans the current directory for folders ending in `_data` that contain a `book.pkl`.
- Routes:
  - `/` — library listing (`library.html`)
  - `/read/{book_id}` — redirects to chapter 0
  - `/read/{book_id}/{chapter_index}` — reader page (`reader.html`)
  - `/read/{book_id}/images/{image_name}` — serves extracted images via `FileResponse`

### Templates (`templates/`)

`reader.html` does the TOC→spine index resolution in client-side JavaScript: Jinja renders a `spineMap` (`{href: order}`) and `findAndGo()` maps a TOC filename to a `/read/{book_id}/{index}` route. Linear Prev/Next navigation is computed server-side from `chapter_index`. Keep both in mind when changing TOC or navigation behavior.

Reading position is remembered in `localStorage["reader3-last-position:<book_id>"]` as `{chapter, ratio, at}`. `reader.html` saves it on scroll (debounced), `pagehide`, and tab hide; on open it restores the saved `ratio` for the current chapter — but only after the companion init (`reader3-ready`) and `load`, and it keeps re-aligning while the content height shifts (novel-mode highlights/panel change the scrollable height, and scroll anchoring would otherwise distort the ratio), suppressing saves until layout is stable. `library.html` reads the same key to rewrite each card's link to the saved chapter ("继续阅读") and show the last-read line.

### Desktop shell (`desktop/`, Tauri 2)

`desktop/` is an optional thin Tauri 2 shell, not a second frontend: the main window loads the running server directly (`app.windows[0].url` in `desktop/src-tauri/tauri.conf.json`), so routing, templates, reading position, and novel mode all stay in `server.py` + `templates/`. There is no IPC and no bundled frontend beyond a stub `desktop/src/index.html`.

- `pnpm --dir desktop install`, then `pnpm --dir desktop run tauri dev` (start `uv run server.py` first).
- `pnpm --dir desktop run tauri build` produces a desktop installer.
- `desktop/src-tauri/.cargo/config.toml` is git-ignored and may hold a crates.io mirror for slow networks.
- Changing the server host/port also requires updating the window URL there.

## Porting / replication

`docs/IMPLEMENTATION.md` records the design reasoning and processing pipeline in full, aimed at replicating this reader to other platforms. Read it before restructuring the EPUB-parsing logic or porting to another client/framework. Key boundary: the parsing pipeline (`reader3.py`) is platform-agnostic; only serialization (`pickle`) and the serving/UI layer (`server.py` + templates) need to change per platform.

## AI 伴读（小说模式）

`reader.html` has a "小说模式" (novel mode) toggle that adds an AI companion panel: it highlights character names in the text and shows a character relationship graph + per-character timeline, distinguishing the protagonist from other roles. The timeline only shows character-attributed events (global "plot" events are excluded), has a sticky character filter chip row, and auto-scrolls to the chapter group matching the current reading position (marked 当前).

- **`companion.py`** — data model (`CompanionState` / `Volume` / `Character` / `Relationship` / `TimelineEvent`), JSON persistence to `<book>_data/companion.<卷序号>.json` (one file per volume — trilogies/合集 are split by top-level TOC entries via `get_volumes()`), prompt building, and incremental analysis. `analyze_step()` analyzes at most ~16K chars per step — long chapters are split into segments across steps, with `target` clamped to the current volume — and persists after each step. The model is prompted to return **only new or changed entries**; `merge_states()` merges them locally, so the output does not grow with the whole book's character/relationship/timeline count (which used to exceed `max_tokens` and truncate the JSON).
- **`deepseek.py`** — DeepSeek API client (OpenAI-compatible, stdlib `urllib`, no third-party deps). Config via env: `DEEPSEEK_API_KEY` (required), optional `DEEPSEEK_MODEL` (default `deepseek-chat`) and `DEEPSEEK_BASE_URL`. A `.env` file in the project root is read automatically.
- **Analysis model** — incremental & background ("slow catch-up"): `_catchup_worker` in `server.py` steps through chapters with sleeps between steps, so a user who has already read to the middle of a book can keep reading while the AI reads the backlog and catches up. Results are only *shown* once `analyzed_through` is within 1 chapter of the current position (`CATCHUP_GAP` in `reader.html`).
- **Non-AI (manual) mode** — without `DEEPSEEK_API_KEY`, the same panel works via manual CRUD (`POST/DELETE /api/companion/{book_id}/characters|relationships`). Highlighting and the graph operate off the same per-volume state file.
- **Relationship graph UI** (`reader.html`) — pure-SVG ego-graph (no library): drag-to-pan + wheel-to-zoom; clicking a node "jumps" to re-center on that character, with a back stack (`graphHistory`/`graphPos` + `goBack()`) and a `← 后退` button in the panel and the fullscreen overlay. The character popup (from clicking a name in the text) also embeds a small graph preview and closes on scroll.

Key endpoints (under `/api/companion/{book_id}`): `GET /` (state + analysis status), `POST /analyze?through=N`, plus character/relationship upsert + delete. All accept `?chapter=N` to select the current volume; AI and manual modes share the same per-volume `companion.<卷序号>.json` — the only difference is who writes it.

## Gotchas

- Content is rendered with `{{ content | safe }}`; safety relies on `clean_html_content()` stripping scripts/iframes/forms/inputs/comments, not on output escaping.
- Image serving sanitizes with `os.path.basename()` only; `BOOKS_DIR` being `.` means path handling assumes the server runs from the project root.
- `reader3.py` deletes and rebuilds the entire `output_dir` on every run (`shutil.rmtree`).
