# reader 3

![reader3](reader3.png)

A lightweight, self-hosted EPUB reader that lets you read through EPUB books one chapter at a time. This makes it very easy to copy paste the contents of a chapter to an LLM, to read along. Basically - get epub books (e.g. [Project Gutenberg](https://www.gutenberg.org/) has many), open them up in this reader, copy paste text around to your favorite LLM, and read together and along.

This project was 90% vibe coded just to illustrate how one can very easily [read books together with LLMs](https://x.com/karpathy/status/1990577951671509438). I'm not going to support it in any way, it's provided here as is for other people's inspiration and I don't intend to improve it. Code is ephemeral now and libraries are over, ask your LLM to change it in whatever way you like.

## Usage

The project uses [uv](https://docs.astral.sh/uv/). So for example, download [Dracula EPUB3](https://www.gutenberg.org/ebooks/345) to this directory as `dracula.epub`, then:

```bash
uv run reader3.py dracula.epub
```

This creates the directory `dracula_data`, which registers the book to your local library. We can then run the server:

```bash
uv run server.py
```

And visit [localhost:8123](http://localhost:8123/) to see your current Library. You can also import EPUBs from the library page: click **＋ 导入书籍** and pick a file, or drag an EPUB anywhere onto the page. Uploads are limited to 200 MB compressed (1 GB uncompressed); importing a book whose `<name>_data` folder already exists is rejected, so delete that folder first if you want to re-import it. You can easily add more books, or delete them from your library by deleting the folder. It's not supposed to be complicated or complex.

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

## AI settings

Open [localhost:8123/settings](http://localhost:8123/settings) (also linked
from the library and the novel-mode panel) to save a DeepSeek API key, model,
and API base URL. The key is stored locally in `reader3_settings.json`, which
is git-ignored; environment variables (`DEEPSEEK_API_KEY`, `DEEPSEEK_MODEL`,
`DEEPSEEK_BASE_URL`, or a `.env` file) still work as a fallback. Changes take
effect immediately, without restarting the server.

## License

MIT