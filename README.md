# reader 3

![reader3](reader3.png)

A lightweight, self-hosted ebook reader that lets you read through EPUB or plain-text (TXT) books one chapter at a time. This makes it very easy to copy paste the contents of a chapter to an LLM, to read along. Basically - get epub books (e.g. [Project Gutenberg](https://www.gutenberg.org/) has many), open them up in this reader, copy paste text around to your favorite LLM, and read together and along.

This project was 90% vibe coded just to illustrate how one can very easily [read books together with LLMs](https://x.com/karpathy/status/1990577951671509438). I'm not going to support it in any way, it's provided here as is for other people's inspiration and I don't intend to improve it. Code is ephemeral now and libraries are over, ask your LLM to change it in whatever way you like.

## Usage

The project uses [uv](https://docs.astral.sh/uv/). So for example, download [Dracula EPUB3](https://www.gutenberg.org/ebooks/345) to this directory as `dracula.epub`, then:

```bash
uv run reader3.py dracula.epub
```

Plain text works the same way:

```bash
uv run reader3.py novel.txt
```

TXT files are decoded automatically (UTF-8, GB18030, BIG5, and UTF-16 are detected), split on chapter headings such as `第一章` / `第1卷` / `Chapter 1`, and grouped by volume when the text has them. If no headings are found, the text is split into ~15,000-character sections so a chapter stays small enough to paste into an LLM.

Either command creates the directory `<name>_data`, which registers the book to your local library. We can then run the server:

```bash
uv run server.py
```

And visit [localhost:8123](http://localhost:8123/) to see your current Library. You can also import books from the library page: click **＋ 导入书籍** and pick an EPUB or TXT file, or drag one anywhere onto the page. EPUB uploads are limited to 200 MB compressed (1 GB uncompressed); TXT uploads are limited to 50 MB. Importing a book whose `<name>_data` folder already exists is rejected, so delete that book first if you want to re-import it.

Each card's **⋯** button opens a small menu: rename the book (display title only — the folder stays the same, so reading position and companion data are kept), replace the cover with a JPG/PNG/WEBP/GIF (max 8 MB) or restore the generated gradient cover, and delete the book. For bulk removal, click **选择** in the header, pick cards (or 全选), and use **删除所选**. Deletion always shows a confirmation dialog listing the affected books and stays disabled until you tick "我已了解，删除后无法恢复"; removing a book deletes its whole folder permanently.

A sort control above the grid orders the library by **最近读过** (default — books you have opened, most recent first; unread books follow by added time), **名称** (pinyin-aware title order), or **加入时间** (newest import first). The choice is remembered in your browser.

Each `<name>_data` folder contains a `manifest.json` (metadata, table of contents, chapter index), one `chapters/NNNN.html` per reading page, and an `images/` folder for EPUB images. A custom cover is stored as `cover.<ext>` in the folder root. Chapters are loaded on demand, so opening a chapter does not read the whole book. Books created by older versions (`book.pkl`) still open (they must be converted before they can be renamed); convert them in place with:

```bash
uv run migrate_storage.py --dry-run   # report what would be converted
uv run migrate_storage.py             # convert, keeping book.pkl.bak
```

While reading, a fixed top bar shows the back-to-library link, the book/chapter breadcrumb and chapter/book progress, and each chapter opens with a volume tag, title and word count. Use `←`/`→` for previous/next chapter, `Home`/`End` for the start/end of the current chapter, and the bar button to copy the current selection. Click the text to open a quick page-turn panel with previous/next links, the current chapter/book progress and the `Aa` reading-settings button, so you do not have to scroll to the bottom or hunt for the theme controls; the bar's `Aa` button opens the same panel. The chapter footer has previous/next cards showing the target chapter titles. On wide windows the menu button next to 书库 collapses the table of contents to give the text the full width (your choice is remembered); on narrow windows the same button opens the TOC as a drawer. The TOC also has a filter box, marks finished chapters, and scrolls to the current chapter automatically.

## Remote book sources (optional)

Open [localhost:8123/sources](http://localhost:8123/sources) (also linked from the library) to import a [Legado / 阅读](https://github.com/gedoor/legado) book-source JSON list, search across the usable sources, favorite books, and download them into the local library as `<title>_data` folders. The import box is prefilled with the XIU2/Yuedu mirror list:

```
https://ghfast.top/https://raw.githubusercontent.com/XIU2/Yuedu/master/shuyuan
```

The source rules supported are a practical subset: CSS selectors and Legado shorthand (`class.x.0@tag.a.0@text`), XPath, JSONPath, `{{key}}` / `{{page}}` / `{{$.field}}` templates, `&&` / `||`, and `##regex##replacement`. Rules that require JavaScript (`@js:` or `<js>`) are not executed; a source whose search URL or core rules are JS-only is shown as unavailable and skipped. Sources that share a domain are kept separate (matched by name), so importing lists like the one above is safe.

Imported sources, import records and favorites are stored separately in `reader3_sources/` (`sources.json`, `lists.json`, `favorites.json`; git-ignored), so importing a large source list does not rewrite your favorites. Override the directory with `READER3_SOURCES_DIR`. An older single `reader3_sources.json` is read automatically, split into the new files on first use, and kept as `reader3_sources.json.bak`. Downloading is asynchronous: the server extracts the TOC and chapters in the background and the page polls progress. Private/localhost addresses are rejected unless `READER3_SOURCE_ALLOW_PRIVATE=1` is set (useful for testing against a local fixture). Downloads are for personal use; respect the source site's terms and local copyright rules.

## Desktop app (optional)

A thin [Tauri 2](https://tauri.app/) shell opens the same web UI in a desktop
window and starts the local server for you, so there is only one thing to
launch:

```bash
pnpm --dir desktop install        # first time only
pnpm --dir desktop run tauri dev
```

It shows a splash while the server starts, then loads
`http://127.0.0.1:8123`. If the server is already running, the app attaches to
it and leaves it running when the window closes. The app finds the project by
walking up from its own executable; set `READER3_REPO` if your checkout is
somewhere unusual. To build an installer, run
`pnpm --dir desktop run tauri build` — note that the installer still expects a
source checkout (Python server and `.venv`) on the target machine; bundling
Python into a fully standalone app is not implemented yet.

### Slacking-off strip (摸鱼模式)

In the desktop app, first enable **显示「摸鱼」按钮** on the settings page's
摸鱼模式 tab (it is off by default), then click **摸鱼** in the reader's top
bar. A dialog first explains the controls and offers quick appearance
settings (background, opacity, font size, sentence length, window width and
corner) with a live preview; click **确认进入** to enter. The main window is
hidden and a small always-on-top strip shows one sentence at a
time; drag it wherever it is least conspicuous — the strip reopens at the last
position you dragged it to, and the default corner in the settings is only the
fallback before the first drag. Put the mouse over the strip
and turn the wheel for the next/previous sentence — no click needed, even when
another app has focus. While the strip is focused, `↓`/`PageDown`/`Space` also
move to the next sentence and `↑`/`PageUp`/`Shift+Space` to the previous one. `Esc`, the hover `⌂` button, or
closing the window all return to the main reader at the same point; `Alt+M`
opens the same entry dialog from the reading page (or shows/hides the strip
once open) and the strip reopens at its last sentence. Launching the app again
while it is already running has exactly the same effect as one `Alt+M` press
(it does not start a second window), which is a convenient way to bring back a
boss-key-hidden window when there is no taskbar entry to click. Chapters
advance automatically at the last sentence.

The **摸鱼模式** tab on the settings page controls whether the reader shows
the entry at all, the background (semi-transparent with an adjustable overlay
opacity, or fully transparent), text colour, font size, maximum sentence
length, window width, and default corner. Changes take effect as soon as you
change them — the save button is only there to confirm; an open strip follows
along. A pure-transparent strip
shows only text (dark text with a light glow by default, for Word/Excel). The
same URL works in a normal browser via a popup, but it cannot stay on top or be
transparent there. The strip is visible to screen sharing.

## AI settings

Open [localhost:8123/settings](http://localhost:8123/settings) (also linked
from the library and the novel-mode panel) to save a DeepSeek API key, model,
and API base URL. The key is stored locally in `reader3_settings.json`, which
is git-ignored; environment variables (`DEEPSEEK_API_KEY`, `DEEPSEEK_MODEL`,
`DEEPSEEK_BASE_URL`, or a `.env` file) still work as a fallback. Changes take
effect immediately, without restarting the server. The same page has a
**摸鱼模式** tab for the slacking-off strip options described above.

Characters and relationships are maintained on a separate
[localhost:8123/companion](http://localhost:8123/companion) page, opened from a
book card's `⋯` menu ("角色与关系") or the novel-mode panel's ⚙ link. It lets you
add, update, and delete characters and relationships per book and per volume.
The novel-mode relationship graph starts empty and only appears after you click
a character name in the text or a character tag in the timeline; the reading
panel itself has no editing controls. Generic titles and honorifics such as
国王 or 教父 are not highlighted at all: they can refer to different people even
within one chapter, and readers can tell from the surrounding context. Only
canonical names and distinctive aliases (nicknames, codenames) are clickable.
A canonical name that carries a title (曼弗雷迪院长) is also matched without the
title and with the title in front (曼弗雷迪 / 院长曼弗雷迪), so it is highlighted
as one mention rather than split into fragments that could hit another character.
A non-generic alias shared by several characters is still resolved per chapter:
clicking an unresolved mention asks which character you mean (the choice is
remembered for that chapter in your browser; tick 本卷都这样 to apply it to the
whole volume). To avoid spoilers, the character timeline hides events from
chapters after the one you
are reading; a button at the bottom reveals them with a warning. If the AI has
already analyzed past your current position (for example after jumping back
from a later chapter), the panel shows a note that can be dismissed (it comes
back only if the AI analyzes further), because character descriptions and
relationships reflect the latest analyzed state.

## License

MIT