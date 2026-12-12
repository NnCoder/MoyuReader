import asyncio
import os
import pickle
from functools import lru_cache
from typing import Optional

from fastapi import FastAPI, Request, HTTPException
from fastapi.responses import HTMLResponse, FileResponse
from fastapi.staticfiles import StaticFiles
from fastapi.templating import Jinja2Templates

import companion
import deepseek
from reader3 import Book, BookMetadata, ChapterContent, TOCEntry

app = FastAPI()
templates = Jinja2Templates(directory="templates")

# Where are the book folders located?
BOOKS_DIR = "."

# AI 伴读（小说模式）配置与后台任务
DEEPSEEK_API_KEY = deepseek.get_api_key()
_ANALYSIS_JOBS = {}

@lru_cache(maxsize=10)
def load_book_cached(folder_name: str) -> Optional[Book]:
    """
    Loads the book from the pickle file.
    Cached so we don't re-read the disk on every click.
    """
    file_path = os.path.join(BOOKS_DIR, folder_name, "book.pkl")
    if not os.path.exists(file_path):
        return None

    try:
        with open(file_path, "rb") as f:
            book = pickle.load(f)
        return book
    except Exception as e:
        print(f"Error loading book {folder_name}: {e}")
        return None

@app.get("/", response_class=HTMLResponse)
async def library_view(request: Request):
    """Lists all available processed books."""
    books = []

    # Scan directory for folders ending in '_data' that have a book.pkl
    if os.path.exists(BOOKS_DIR):
        for item in os.listdir(BOOKS_DIR):
            if item.endswith("_data") and os.path.isdir(item):
                # Try to load it to get the title
                book = load_book_cached(item)
                if book:
                    books.append({
                        "id": item,
                        "title": book.metadata.title,
                        "author": ", ".join(book.metadata.authors),
                        "chapters": len(book.spine)
                    })

    return templates.TemplateResponse("library.html", {"request": request, "books": books})

@app.get("/read/{book_id}", response_class=HTMLResponse)
async def redirect_to_first_chapter(book_id: str):
    """Helper to just go to chapter 0."""
    return await read_chapter(book_id=book_id, chapter_index=0)

@app.get("/read/{book_id}/{chapter_index}", response_class=HTMLResponse)
async def read_chapter(request: Request, book_id: str, chapter_index: int):
    """The main reader interface."""
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")

    if chapter_index < 0 or chapter_index >= len(book.spine):
        raise HTTPException(status_code=404, detail="Chapter not found")

    current_chapter = book.spine[chapter_index]

    # Calculate Prev/Next links
    prev_idx = chapter_index - 1 if chapter_index > 0 else None
    next_idx = chapter_index + 1 if chapter_index < len(book.spine) - 1 else None

    return templates.TemplateResponse("reader.html", {
        "request": request,
        "book": book,
        "current_chapter": current_chapter,
        "chapter_index": chapter_index,
        "book_id": book_id,
        "prev_idx": prev_idx,
        "next_idx": next_idx
    })

@app.get("/read/{book_id}/images/{image_name}")
async def serve_image(book_id: str, image_name: str):
    """
    Serves images specifically for a book.
    The HTML contains <img src="images/pic.jpg">.
    The browser resolves this to /read/{book_id}/images/pic.jpg.
    """
    # Security check: ensure book_id is clean
    safe_book_id = os.path.basename(book_id)
    safe_image_name = os.path.basename(image_name)

    img_path = os.path.join(BOOKS_DIR, safe_book_id, "images", safe_image_name)

    if not os.path.exists(img_path):
        raise HTTPException(status_code=404, detail="Image not found")

    return FileResponse(img_path)


# --- AI 伴读（小说模式） ---

_CATCHUP_DELAY = 1.5
_TARGETS = {}


def _companion_dir(book_id: str) -> str:
    return os.path.join(BOOKS_DIR, book_id)


def _load_or_create_state(book, book_id: str, chapter: int):
    dir = _companion_dir(book_id)
    vol = companion.volume_of(book, chapter)
    state = companion.load_state(dir, vol.index) or companion.new_state_for_volume(vol)
    return dir, vol, state


async def _catchup_worker(book_id: str, volume_index: int) -> None:
    """后台慢分析：逐步分析到目标进度，每步之间稍作停顿，慢慢追上用户位置。"""
    job = _ANALYSIS_JOBS.get(book_id)
    try:
        book = load_book_cached(book_id)
        if not book:
            raise RuntimeError("Book not found")
        vol = next((v for v in companion.get_volumes(book) if v.index == volume_index), None)
        if vol is None:
            raise RuntimeError("Volume not found")
        while True:
            target = min(_TARGETS.get(book_id, -1), vol.end)
            state = companion.load_state(_companion_dir(book_id), volume_index) or companion.new_state_for_volume(vol)
            start = state.analyzed_through + 1
            if target < vol.start or start > target or start > vol.end:
                break
            before = (state.analyzed_through, state.next_offset)
            state = await companion.analyze_step(book, _companion_dir(book_id), state, DEEPSEEK_API_KEY, target)
            if (state.analyzed_through, state.next_offset) == before:
                break
            await asyncio.sleep(_CATCHUP_DELAY)
    except asyncio.CancelledError:
        return
    except Exception as e:
        if job:
            job["status"] = "error"
            job["message"] = str(e)
        return
    if job:
        job["status"] = "done"
        job["message"] = ""


@app.get("/api/companion/{book_id}")
async def companion_status(book_id: str, chapter: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")

    vol = companion.volume_of(book, chapter)
    state = companion.load_state(_companion_dir(book_id), vol.index)
    job = _ANALYSIS_JOBS.get(book_id)
    status = "idle"
    message = ""
    if job:
        if not job["task"].done():
            status = "running"
        else:
            status = job.get("status", "done")
            message = job.get("message", "")

    return {
        "api_configured": bool(DEEPSEEK_API_KEY),
        "model": os.environ.get("DEEPSEEK_MODEL", deepseek.DEFAULT_MODEL),
        "state": companion.to_dict(state),
        "volume": {"index": vol.index, "title": vol.title},
        "volumes": [{"index": v.index, "title": v.title, "start": v.start, "end": v.end} for v in companion.get_volumes(book)],
        "analysis": {"status": status, "message": message},
    }


@app.post("/api/companion/{book_id}/analyze")
async def companion_analyze(book_id: str, through: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")
    if not DEEPSEEK_API_KEY:
        raise HTTPException(status_code=400, detail="未配置 DEEPSEEK_API_KEY")

    through = max(0, min(through, len(book.spine) - 1))
    vol = companion.volume_of(book, through)
    _TARGETS[book_id] = max(_TARGETS.get(book_id, -1), through)

    job = _ANALYSIS_JOBS.get(book_id)
    if job and not job["task"].done():
        if job.get("volume_index") == vol.index:
            return {"status": "running"}
        job["task"].cancel()

    task = asyncio.create_task(_catchup_worker(book_id, vol.index))
    _ANALYSIS_JOBS[book_id] = {"task": task, "status": "running", "message": "", "volume_index": vol.index}
    return {"status": "started"}


# --- 手动管理（非 AI 模式） ---

@app.post("/api/companion/{book_id}/characters")
async def companion_upsert_character(book_id: str, payload: dict, chapter: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")
    name = (payload.get("name") or "").strip()
    if not name:
        raise HTTPException(status_code=400, detail="角色名不能为空")
    dir, vol, state = _load_or_create_state(book, book_id, chapter)
    state = companion.merge_states(state, {"characters": [payload]})
    companion.save_state(dir, vol.index, state)
    return companion.to_dict(state)


@app.delete("/api/companion/{book_id}/characters/{name}")
async def companion_delete_character(book_id: str, name: str, chapter: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")
    dir, vol, state = _load_or_create_state(book, book_id, chapter)
    state.characters = [c for c in state.characters if c.name != name]
    state.relationships = [r for r in state.relationships if r.source != name and r.target != name]
    companion.save_state(dir, vol.index, state)
    return companion.to_dict(state)


@app.post("/api/companion/{book_id}/relationships")
async def companion_upsert_relationship(book_id: str, payload: dict, chapter: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")
    if not (payload.get("source") and payload.get("target")):
        raise HTTPException(status_code=400, detail="source/target 不能为空")
    dir, vol, state = _load_or_create_state(book, book_id, chapter)
    state = companion.merge_states(state, {"relationships": [payload]})
    companion.save_state(dir, vol.index, state)
    return companion.to_dict(state)


@app.delete("/api/companion/{book_id}/relationships")
async def companion_delete_relationship(book_id: str, source: str = "", target: str = "", type: str = "", chapter: int = 0):
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")
    dir, vol, state = _load_or_create_state(book, book_id, chapter)
    state.relationships = [
        r for r in state.relationships
        if not (r.source == source and r.target == target and r.type == type)
    ]
    companion.save_state(dir, vol.index, state)
    return companion.to_dict(state)


if __name__ == "__main__":
    import uvicorn
    print("Starting server at http://127.0.0.1:8123")
    uvicorn.run(app, host="127.0.0.1", port=8123)
