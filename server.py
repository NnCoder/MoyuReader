import asyncio
import json
import os
import re
import secrets
import shutil
import tempfile
import threading
import time
import zipfile
import zlib
from functools import lru_cache
from typing import Optional
from urllib.parse import quote

from fastapi import FastAPI, Request, HTTPException, File, UploadFile
from fastapi.concurrency import run_in_threadpool
from fastapi.responses import HTMLResponse, FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from fastapi.templating import Jinja2Templates

import book_source
import companion
import deepseek
import settings
import source_download
from book_store import BookStoreError, load_book, save_book
from reader3 import Book, process_epub
from txt_import import process_txt

app = FastAPI()
templates = Jinja2Templates(directory="templates")

# Where are the book folders located?
BOOKS_DIR = "."

# 导入限制与元数据缓存（避免书库页为每本书加载书籍文件）
MAX_IMPORT_BYTES = 200 * 1024 * 1024
MAX_TXT_IMPORT_BYTES = 50 * 1024 * 1024
ALLOWED_IMPORT_EXTS = {".epub", ".txt"}
MAX_IMPORT_UNCOMPRESSED_BYTES = 1024 * 1024 * 1024
MAX_COVER_BYTES = 8 * 1024 * 1024
MAX_BATCH_DELETE = 200
META_FILE = "meta.json"
COVER_EXTS = (".jpg", ".jpeg", ".png", ".webp", ".gif")
_IMPORT_LOCK = asyncio.Lock()

# AI 伴读（小说模式）后台任务
_ANALYSIS_JOBS = {}

# 远程书源下载任务
_SOURCE_JOBS = {}
_SOURCE_JOBS_LOCK = threading.Lock()
SOURCE_JOB_TTL = 3600


@app.middleware("http")
async def limit_import_request(request: Request, call_next):
    """在解析 multipart 之前先用 Content-Length 挡掉过大的上传。"""
    if request.url.path == "/api/books/import":
        length = request.headers.get("content-length")
        if length:
            try:
                too_large = int(length) > MAX_IMPORT_BYTES + 1024 * 1024
            except ValueError:
                too_large = False
            if too_large:
                return JSONResponse(
                    {"detail": f"文件过大，最大支持 {MAX_IMPORT_BYTES // (1024 * 1024)} MB"},
                    status_code=413,
                )
    return await call_next(request)


@lru_cache(maxsize=10)
def load_book_cached(folder_name: str) -> Optional[Book]:
    """
    Loads a book from its ``_data`` folder (manifest + chapters, or legacy pickle).
    Cached so we don't re-read the disk on every click.
    """
    folder = os.path.join(BOOKS_DIR, folder_name)
    if not os.path.isdir(folder):
        return None

    try:
        return load_book(folder)
    except Exception as e:
        print(f"Error loading book {folder_name}: {e}")
        return None

_COVER_PALETTES = [
    ("#d63384", "#7c3aed"),
    ("#f97316", "#db2777"),
    ("#0ea5e9", "#2563eb"),
    ("#10b981", "#0f766e"),
    ("#8b5cf6", "#4f46e5"),
    ("#f59e0b", "#b45309"),
    ("#ef4444", "#991b1b"),
    ("#14b8a6", "#0e7490"),
]


def _book_summary(book_id: str, book: Book) -> dict:
    title = (book.metadata.title or "Untitled").strip()
    authors = [a for a in (book.metadata.authors or []) if a]
    return {
        "id": book_id,
        "title": title,
        "authors": authors,
        "author": ", ".join(authors),
        "chapters": len(book.spine),
        "processed_at": book.processed_at or "",
        "source_file": book.source_file or "",
    }


def _write_summary(book_id: str, summary: dict) -> None:
    folder = os.path.join(BOOKS_DIR, book_id)
    path = os.path.join(folder, META_FILE)
    fd, tmp = tempfile.mkstemp(prefix=".meta.", suffix=".tmp", dir=folder)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(summary, f, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except OSError:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _read_summary(book_id: str) -> Optional[dict]:
    path = os.path.join(BOOKS_DIR, book_id, META_FILE)
    try:
        with open(path, "r", encoding="utf-8") as f:
            data = json.load(f)
    except (FileNotFoundError, json.JSONDecodeError, OSError):
        return None
    if not isinstance(data, dict):
        return None
    title = data.get("title")
    authors = data.get("authors")
    chapters = data.get("chapters")
    if not isinstance(title, str) or not isinstance(authors, list):
        return None
    if not isinstance(chapters, int) or chapters < 0:
        return None
    authors = [str(a) for a in authors]
    return {
        "id": book_id,
        "title": title,
        "authors": authors,
        "author": ", ".join(authors),
        "chapters": chapters,
        "processed_at": str(data.get("processed_at") or ""),
        "source_file": str(data.get("source_file") or ""),
    }


def _load_summary(book_id: str) -> Optional[dict]:
    """优先读 meta.json；老书库没有缓存时退回加载书籍文件，并补写缓存。"""
    summary = _read_summary(book_id)
    if summary:
        return summary

    book = load_book_cached(book_id)
    if not book:
        return None
    summary = _book_summary(book_id, book)
    try:
        _write_summary(book_id, summary)
    except OSError:
        pass
    return summary


def _cover_file(folder: str) -> Optional[str]:
    for ext in COVER_EXTS:
        path = os.path.join(folder, "cover" + ext)
        if os.path.isfile(path):
            return path
    return None


def _decorate_summary(summary: dict) -> dict:
    title = summary["title"] or "Untitled"
    palette = _COVER_PALETTES[zlib.crc32(title.encode("utf-8")) % len(_COVER_PALETTES)]
    cover_url = ""
    cover = _cover_file(os.path.join(BOOKS_DIR, summary["id"]))
    if cover:
        try:
            version = int(os.path.getmtime(cover))
        except OSError:
            version = 0
        cover_url = f"/read/{quote(summary['id'])}/cover?v={version}"
    return {
        **summary,
        "cover": cover_url,
        "cover_from": palette[0],
        "cover_to": palette[1],
    }


def list_books() -> list:
    books = []
    if os.path.exists(BOOKS_DIR):
        for item in os.listdir(BOOKS_DIR):
            if item.endswith("_data") and os.path.isdir(item):
                summary = _load_summary(item)
                if summary:
                    books.append(_decorate_summary(summary))
    books.sort(key=lambda b: (b["processed_at"], b["title"].lower()), reverse=True)
    return books


def _book_dir(book_id: str) -> str:
    """把 book_id 解析成 BOOKS_DIR 下的书籍目录，拒绝路径穿越和不存在的书。"""
    name = (book_id or "").strip()
    if (
        not name
        or name in {".", ".."}
        or not name.endswith("_data")
        or "/" in name
        or "\\" in name
    ):
        raise HTTPException(status_code=404, detail="Book not found")
    root = os.path.abspath(BOOKS_DIR)
    folder = os.path.abspath(os.path.join(root, name))
    if os.path.dirname(folder) != root or os.path.basename(folder) != name:
        raise HTTPException(status_code=404, detail="Book not found")
    if not os.path.isdir(folder) or not any(
        os.path.isfile(os.path.join(folder, f))
        for f in (META_FILE, "manifest.json", "book.pkl")
    ):
        raise HTTPException(status_code=404, detail="Book not found")
    return folder


def _write_json_atomic(path: str, data) -> None:
    folder = os.path.dirname(path)
    fd, tmp = tempfile.mkstemp(prefix=".json.", suffix=".tmp", dir=folder)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except OSError:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _cover_ext_from_head(head: bytes) -> Optional[str]:
    if head.startswith(b"\xff\xd8\xff"):
        return ".jpg"
    if head.startswith(b"\x89PNG\r\n\x1a\n"):
        return ".png"
    if head.startswith((b"GIF87a", b"GIF89a")):
        return ".gif"
    if len(head) >= 12 and head[:4] == b"RIFF" and head[8:12] == b"WEBP":
        return ".webp"
    return None


@app.get("/", response_class=HTMLResponse)
async def library_view(request: Request):
    """Lists all available processed books."""
    books = await run_in_threadpool(list_books)
    return templates.TemplateResponse("library.html", {
        "request": request,
        "books": books,
        "total_chapters": sum(b["chapters"] for b in books),
        "max_import_mb": MAX_IMPORT_BYTES // (1024 * 1024),
        "max_txt_mb": MAX_TXT_IMPORT_BYTES // (1024 * 1024),
        "max_cover_mb": MAX_COVER_BYTES // (1024 * 1024),
    })


def _find_toc_title(entries, href: str, depth: int = 0, best=None, best_depth: int = -1):
    """Deepest TOC title pointing at href.

    One spine file often backs several TOC entries (book → part → chapter);
    the deepest match is the most specific label for the reading toolbar.
    """
    target = (href or "").split("#", 1)[0]
    for entry in entries or []:
        file_href = (getattr(entry, "file_href", "") or "").split("#", 1)[0]
        title = (getattr(entry, "title", "") or "").strip()
        if file_href == target and title and depth > best_depth:
            best, best_depth = title, depth
        children = getattr(entry, "children", None) or []
        best, best_depth = _find_toc_title(children, target, depth + 1, best, best_depth)
    return best, best_depth


def _find_toc_path(entries, href: str, path: tuple[str, ...] = ()) -> tuple[str, ...]:
    """Deepest TOC path (root → leaf) pointing at href.

    Used to show the volume tag above the chapter title; the first element is
    only a volume when it is not the book title itself (flat/synthetic TOCs).
    """
    target = (href or "").split("#", 1)[0]
    best: tuple[str, ...] = ()

    def walk(nodes, node_path: tuple[str, ...]) -> None:
        nonlocal best
        for entry in nodes or []:
            title = (getattr(entry, "title", "") or "").strip()
            next_path = node_path + (title,) if title else node_path
            file_href = (getattr(entry, "file_href", "") or "").split("#", 1)[0]
            if file_href == target and next_path and len(next_path) > len(best):
                best = next_path
            walk(getattr(entry, "children", None), next_path)

    walk(entries, path)
    return best


@app.get("/read/{book_id}", response_class=HTMLResponse)
async def redirect_to_first_chapter(book_id: str):
    """Helper to just go to chapter 0."""
    return await read_chapter(book_id=book_id, chapter_index=0)


@app.get("/read/{book_id}/cover")
async def serve_cover(book_id: str):
    """书库卡片的自定义封面（`cover.jpg/png/webp/gif`，存放在书籍目录根部）。"""
    path = _cover_file(_book_dir(book_id))
    if not path:
        raise HTTPException(status_code=404, detail="Cover not found")
    return FileResponse(path)


@app.get("/read/{book_id}/{chapter_index}", response_class=HTMLResponse)
async def read_chapter(
    request: Request,
    book_id: str,
    chapter_index: int,
    mini: bool = False,
    ratio: str | None = None,
):
    """The main reader interface (``?mini=1`` renders the slacking-off sentence strip)."""
    book = load_book_cached(book_id)
    if not book:
        raise HTTPException(status_code=404, detail="Book not found")

    if chapter_index < 0 or chapter_index >= len(book.spine):
        raise HTTPException(status_code=404, detail="Chapter not found")

    try:
        current_chapter = book.chapter_content(chapter_index)
    except BookStoreError as e:
        raise HTTPException(status_code=500, detail=f"章节文件读取失败：{e}") from e

    # Calculate Prev/Next links
    prev_idx = chapter_index - 1 if chapter_index > 0 else None
    next_idx = chapter_index + 1 if chapter_index < len(book.spine) - 1 else None

    toc_path = _find_toc_path(book.toc, current_chapter.href)
    toc_title = toc_path[-1] if toc_path else None
    current_title = (toc_title or getattr(current_chapter, "title", "") or "").lstrip("/").strip()
    current_volume = ""
    if len(toc_path) > 1:
        volume_title = toc_path[0].lstrip("/").strip()
        if volume_title and volume_title != (book.metadata.title or "").strip():
            current_volume = volume_title

    def _spine_title(idx: int | None) -> str:
        if idx is None:
            return ""
        item = book.spine[idx]
        title, _ = _find_toc_title(book.toc, getattr(item, "href", "") or "")
        return (title or getattr(item, "title", "") or "").lstrip("/").strip()

    prev_title = _spine_title(prev_idx)
    next_title = _spine_title(next_idx)

    if mini:
        initial_ratio = None
        if ratio not in (None, ""):
            try:
                initial_ratio = min(1.0, max(0.0, float(ratio)))
            except (TypeError, ValueError):
                initial_ratio = None
        return templates.TemplateResponse("mini.html", {
            "request": request,
            "book_id": book_id,
            "book_title": book.metadata.title or "",
            "chapter_index": chapter_index,
            "chapter_title": current_title,
            "total_chapters": len(book.spine),
            "prev_idx": prev_idx,
            "next_idx": next_idx,
            "chapter_text": getattr(current_chapter, "text", "") or "",
            "initial_ratio": initial_ratio,
        })

    return templates.TemplateResponse("reader.html", {
        "request": request,
        "book": book,
        "current_chapter": current_chapter,
        "chapter_index": chapter_index,
        "book_id": book_id,
        "prev_idx": prev_idx,
        "next_idx": next_idx,
        "current_title": current_title,
        "current_volume": current_volume,
        "prev_title": prev_title,
        "next_title": next_title,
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


# --- 导入书籍（EPUB / TXT） ---

def _import_stem(filename: str) -> tuple[str, str]:
    name = os.path.basename((filename or "").replace("\\", "/")).strip()
    ext = os.path.splitext(name)[1].lower()
    if ext not in ALLOWED_IMPORT_EXTS:
        raise ValueError("只支持导入 .epub 或 .txt 文件")
    stem = name[: -len(ext)].strip().strip(".")
    if not stem:
        raise ValueError("文件名无效")
    stem = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", stem).strip().strip(".")
    if not stem:
        raise ValueError("文件名无效")
    return stem[:120].rstrip(" ."), ext


def _validate_epub(path: str) -> None:
    try:
        with zipfile.ZipFile(path) as zf:
            infos = zf.infolist()
            if sum(i.file_size for i in infos) > MAX_IMPORT_UNCOMPRESSED_BYTES:
                raise HTTPException(status_code=400, detail="EPUB 解压后体积过大，已拒绝导入")
            if not any(i.filename.lower().endswith((".html", ".xhtml", ".htm")) for i in infos):
                raise HTTPException(status_code=400, detail="不是有效的 EPUB 文件（没有可阅读的 HTML 章节）")
    except zipfile.BadZipFile:
        raise HTTPException(status_code=400, detail="不是有效的 EPUB 文件（无法解压）") from None
    except OSError as e:
        raise HTTPException(status_code=400, detail=f"读取 EPUB 失败：{e}") from e


@app.post("/api/books/import")
async def import_book(file: UploadFile = File(...)):
    """接收上传的 EPUB / TXT，解析后写入书库并返回书籍信息。"""
    try:
        stem, ext = _import_stem(file.filename)
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))

    book_id = stem + "_data"
    output_dir = os.path.join(BOOKS_DIR, book_id)
    tmp_dir = tempfile.mkdtemp(prefix="reader3-import-")
    tmp_path = os.path.join(tmp_dir, "upload" + ext)
    source_name = os.path.basename(
        (file.filename or ("book" + ext)).replace("\\", "/")
    )
    max_bytes = MAX_TXT_IMPORT_BYTES if ext == ".txt" else MAX_IMPORT_BYTES

    try:
        size = 0
        with open(tmp_path, "wb") as out:
            while True:
                chunk = await file.read(1024 * 1024)
                if not chunk:
                    break
                size += len(chunk)
                if size > max_bytes:
                    raise HTTPException(
                        status_code=413,
                        detail=f"文件过大，最大支持 {max_bytes // (1024 * 1024)} MB",
                    )
                out.write(chunk)
        if size == 0:
            raise HTTPException(status_code=400, detail="上传的文件为空")

        if ext == ".epub":
            _validate_epub(tmp_path)

        async with _IMPORT_LOCK:
            if os.path.isdir(output_dir):
                raise HTTPException(
                    status_code=409,
                    detail=f"书库中已存在「{stem}」，请先删除 {book_id} 目录再导入",
                )

            ok = False
            try:
                if ext == ".epub":
                    book = await run_in_threadpool(process_epub, tmp_path, output_dir)
                else:
                    book = await run_in_threadpool(
                        process_txt, tmp_path, output_dir, source_name
                    )
                if not book.spine:
                    raise ValueError("文件中没有可阅读的章节")
                book.source_file = source_name[:200]
                await run_in_threadpool(save_book, book, output_dir)
                try:
                    _write_summary(book_id, _book_summary(book_id, book))
                except OSError:
                    pass
                ok = True
            except Exception as e:
                raise HTTPException(status_code=400, detail=f"导入失败：{e}") from e
            finally:
                if not ok:
                    shutil.rmtree(output_dir, ignore_errors=True)

        load_book_cached.cache_clear()
        return {
            "id": book_id,
            "title": book.metadata.title,
            "author": ", ".join(book.metadata.authors),
            "chapters": len(book.spine),
        }
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)
        try:
            await file.close()
        except Exception:
            pass


# --- 书库管理（重命名 / 封面 / 删除） ---

@app.post("/api/books/{book_id}/rename")
async def rename_book(book_id: str, payload: dict):
    """只改显示用书名（manifest.metadata.title + meta.json），书籍目录保持不变。"""
    folder = _book_dir(book_id)
    raw = payload.get("title")
    title = " ".join(raw.split()) if isinstance(raw, str) else ""
    if not title:
        raise HTTPException(status_code=400, detail="书名不能为空")
    if len(title) > 200:
        raise HTTPException(status_code=400, detail="书名不能超过 200 个字符")
    manifest_file = os.path.join(folder, "manifest.json")
    if not os.path.isfile(manifest_file):
        raise HTTPException(
            status_code=400,
            detail="这本书还是旧版格式，请先运行 migrate_storage.py 迁移后再重命名",
        )

    def _apply() -> dict:
        try:
            with open(manifest_file, "r", encoding="utf-8") as f:
                manifest = json.load(f)
        except (OSError, ValueError) as e:
            raise HTTPException(status_code=500, detail=f"读取 manifest.json 失败：{e}") from e
        if not isinstance(manifest, dict):
            raise HTTPException(status_code=500, detail="manifest.json 格式无效")
        metadata = manifest.get("metadata")
        if not isinstance(metadata, dict):
            metadata = {}
            manifest["metadata"] = metadata
        metadata["title"] = title
        _write_json_atomic(manifest_file, manifest)

        summary = _read_summary(book_id)
        if summary is None:
            book = load_book_cached(book_id)
            summary = _book_summary(book_id, book) if book else {
                "id": book_id,
                "title": title,
                "authors": [],
                "author": "",
                "chapters": len(manifest.get("chapters") or []),
                "processed_at": str(manifest.get("processed_at") or ""),
                "source_file": str(manifest.get("source_file") or ""),
            }
        summary["title"] = title
        try:
            _write_summary(book_id, summary)
        except OSError:
            pass
        return summary

    summary = await run_in_threadpool(_apply)
    load_book_cached.cache_clear()
    return {"ok": True, "id": book_id, "title": title, "summary": summary}


@app.post("/api/books/{book_id}/cover")
async def upload_cover(book_id: str, file: UploadFile = File(...)):
    """替换书库卡片封面：按文件头识别格式，写进书籍目录的 cover.<ext>。"""
    folder = _book_dir(book_id)
    tmp = None
    try:
        fd, tmp = tempfile.mkstemp(prefix=".cover.", suffix=".tmp", dir=folder)
        size = 0
        head = b""
        with os.fdopen(fd, "wb") as out:
            while True:
                chunk = await file.read(1024 * 1024)
                if not chunk:
                    break
                size += len(chunk)
                if size > MAX_COVER_BYTES:
                    raise HTTPException(
                        status_code=413,
                        detail=f"封面图片不能超过 {MAX_COVER_BYTES // (1024 * 1024)} MB",
                    )
                if len(head) < 12:
                    head += chunk[: 12 - len(head)]
                out.write(chunk)
        if size == 0:
            raise HTTPException(status_code=400, detail="封面图片是空的")
        ext = _cover_ext_from_head(head)
        if not ext:
            raise HTTPException(status_code=400, detail="只支持 JPG / PNG / WEBP / GIF 图片")

        target = os.path.join(folder, "cover" + ext)
        os.replace(tmp, target)
        tmp = None
        for other in COVER_EXTS:
            path = os.path.join(folder, "cover" + other)
            if path != target:
                try:
                    os.unlink(path)
                except OSError:
                    pass
        return {
            "ok": True,
            "cover": f"/read/{quote(book_id)}/cover?v={int(os.path.getmtime(target))}",
        }
    finally:
        if tmp:
            try:
                os.unlink(tmp)
            except OSError:
                pass
        try:
            await file.close()
        except Exception:
            pass


@app.delete("/api/books/{book_id}/cover")
async def delete_cover(book_id: str):
    """删除自定义封面（cover.*），恢复按书名生成的默认封面。"""
    folder = _book_dir(book_id)
    removed = False
    for ext in COVER_EXTS:
        try:
            os.unlink(os.path.join(folder, "cover" + ext))
            removed = True
        except OSError:
            pass
    return {"ok": True, "removed": removed}


def _downloading_book(book_id: str) -> bool:
    with _SOURCE_JOBS_LOCK:
        return any(
            job.get("book_id") == book_id and job.get("status") == "running"
            for job in _SOURCE_JOBS.values()
        )


def _cancel_analysis_work(book_id: str) -> None:
    """停掉这本书的后台伴读分析，避免删除目录后工作线程还在写文件。"""
    job = _ANALYSIS_JOBS.pop(book_id, None)
    if job and not job["task"].done():
        job["task"].cancel()
    _TARGETS.pop(book_id, None)


@app.delete("/api/books/{book_id}")
async def delete_book(book_id: str):
    """删除整本书（含章节、图片和伴读数据），不可恢复。"""
    folder = _book_dir(book_id)
    if _downloading_book(book_id):
        raise HTTPException(status_code=409, detail="这本书正在下载中，暂时无法删除")

    _cancel_analysis_work(book_id)

    async with _IMPORT_LOCK:
        def _remove() -> None:
            if not os.path.isdir(folder):
                raise HTTPException(status_code=404, detail="Book not found")
            shutil.rmtree(folder)

        await run_in_threadpool(_remove)

    load_book_cached.cache_clear()
    return {"ok": True, "id": book_id}


@app.post("/api/books/batch-delete")
async def batch_delete_books(payload: dict):
    """批量删除书籍，逐本返回结果：单本失败（下载中/不存在）不影响其它书。"""
    raw = payload.get("ids")
    if not isinstance(raw, list) or not raw:
        raise HTTPException(status_code=400, detail="请选择要删除的书籍")
    ids: list = []
    for item in raw:
        if not isinstance(item, str) or not item.strip():
            raise HTTPException(status_code=400, detail="书籍 ID 无效")
        if item not in ids:
            ids.append(item)
    if len(ids) > MAX_BATCH_DELETE:
        raise HTTPException(
            status_code=400, detail=f"一次最多删除 {MAX_BATCH_DELETE} 本书"
        )

    deleted: list = []
    failed: list = []
    async with _IMPORT_LOCK:
        for book_id in ids:
            try:
                folder = _book_dir(book_id)
            except HTTPException as e:
                detail = "书籍不存在，可能已被删除" if e.status_code == 404 else str(e.detail)
                failed.append({"id": book_id, "detail": detail})
                continue
            if _downloading_book(book_id):
                failed.append({"id": book_id, "detail": "正在下载中，暂时无法删除"})
                continue
            _cancel_analysis_work(book_id)
            try:
                await run_in_threadpool(shutil.rmtree, folder)
            except OSError as e:
                failed.append({"id": book_id, "detail": f"删除失败：{e}"})
                continue
            deleted.append(book_id)

    if deleted:
        load_book_cached.cache_clear()
    return {"ok": not failed, "deleted": deleted, "failed": failed}


# --- 设置 ---

@app.get("/settings", response_class=HTMLResponse)
async def settings_view(request: Request):
    """AI Key 等本地设置页。角色/关系维护在独立的 /companion 页面。"""
    return templates.TemplateResponse("settings.html", {
        "request": request,
        "ai": settings.ai_status(),
    })


@app.get("/companion", response_class=HTMLResponse)
async def companion_admin_view(request: Request):
    """角色与关系管理页（按书、按卷手动维护），入口在书库卡片菜单和阅读面板。"""
    books = await run_in_threadpool(list_books)
    return templates.TemplateResponse("companion_admin.html", {
        "request": request,
        "books": books,
    })


@app.get("/api/settings/ai")
async def get_ai_settings():
    return settings.ai_status()


@app.post("/api/settings/ai")
async def save_ai_settings(payload: dict):
    try:
        return settings.update_ai_settings(
            api_key=payload.get("api_key"),
            model=payload.get("model"),
            base_url=payload.get("base_url"),
        )
    except ValueError as e:
        raise HTTPException(status_code=400, detail=str(e))


# --- 远程书源 ---

def _source_text(value, limit: int) -> str:
    if not isinstance(value, str):
        return ""
    return value.strip()[:limit]


def _prune_source_jobs() -> None:
    cutoff = time.time() - SOURCE_JOB_TTL
    with _SOURCE_JOBS_LOCK:
        stale = [
            job_id for job_id, job in _SOURCE_JOBS.items()
            if job.get("status") != "running" and job.get("started_ts", 0) < cutoff
        ]
        for job_id in stale:
            _SOURCE_JOBS.pop(job_id, None)


def _source_job_snapshot(job_id: str) -> Optional[dict]:
    with _SOURCE_JOBS_LOCK:
        job = _SOURCE_JOBS.get(job_id)
        if not job:
            return None
        snapshot = dict(job)
    snapshot.pop("started_ts", None)
    return snapshot


def _run_source_download(job_id: str, source, remote_book, output_dir: str) -> None:
    def progress(done: int, total: int, message: str) -> None:
        with _SOURCE_JOBS_LOCK:
            job = _SOURCE_JOBS.get(job_id)
            if job:
                job.update(done=done, total=total, message=message)

    try:
        result = source_download.download_book(source, remote_book, output_dir, progress)
        with _SOURCE_JOBS_LOCK:
            job = _SOURCE_JOBS.get(job_id)
            if job:
                job.update(
                    status="done",
                    done=len(result.spine),
                    total=len(result.spine),
                    message=f"下载完成，共 {len(result.spine)} 章",
                    chapters=len(result.spine),
                )
        load_book_cached.cache_clear()
    except Exception as e:
        # download_book 只在成功时把临时目录换名成 output_dir，这里不要删除
        # output_dir，否则失败任务可能误删另一任务/已有书籍。
        with _SOURCE_JOBS_LOCK:
            job = _SOURCE_JOBS.get(job_id)
            if job:
                job.update(status="error", error=str(e), message="下载失败")


@app.get("/sources", response_class=HTMLResponse)
async def sources_view(request: Request):
    """远程书源管理页。"""
    return templates.TemplateResponse("sources.html", {"request": request})


@app.get("/api/sources")
async def get_sources():
    _prune_source_jobs()
    return {
        "sources": book_source.list_sources(),
        "favorites": book_source.list_favorites(),
    }


@app.post("/api/sources/import")
async def import_sources(payload: dict):
    url = _source_text(payload.get("url"), 1000)
    try:
        record = await run_in_threadpool(book_source.import_source_list, url)
    except book_source.SourceError as e:
        raise HTTPException(status_code=400, detail=str(e))
    return record


@app.get("/api/sources/search")
async def search_sources(q: str = "", source: str = "", name: str = "", page: int = 1):
    q = (q or "").strip()
    if not q:
        raise HTTPException(status_code=400, detail="请输入搜索关键词")
    if len(q) > 100:
        raise HTTPException(status_code=400, detail="关键词过长")
    try:
        return await run_in_threadpool(
            book_source.search_all, q, max(1, min(int(page), 50)),
            source, _source_text(name, 200),
        )
    except book_source.SourceError as e:
        raise HTTPException(status_code=400, detail=str(e))
    except Exception as e:
        raise HTTPException(status_code=500, detail=f"搜索失败：{e}") from e


@app.post("/api/sources/favorites")
async def save_source_favorite(payload: dict):
    try:
        return await run_in_threadpool(book_source.add_favorite, payload)
    except book_source.SourceError as e:
        raise HTTPException(status_code=400, detail=str(e))


@app.delete("/api/sources/favorites/{favorite_id}")
async def delete_source_favorite(favorite_id: str):
    try:
        await run_in_threadpool(book_source.remove_favorite, favorite_id)
    except book_source.SourceError as e:
        raise HTTPException(status_code=404, detail=str(e))
    return {"ok": True}


@app.post("/api/sources/download")
async def start_source_download(payload: dict):
    source_url = _source_text(payload.get("source_url"), 500)
    book_url = _source_text(payload.get("book_url"), 1500)
    title = _source_text(payload.get("title") or payload.get("name"), 160)
    if not source_url or not book_url or not title:
        raise HTTPException(status_code=400, detail="书源、书籍链接和书名不能为空")
    try:
        book_source.validate_url(book_url)
        source = book_source.get_source(
            source_url, _source_text(payload.get("source_name"), 200)
        )
    except book_source.SourceError as e:
        raise HTTPException(status_code=400, detail=str(e))

    supported, reason = source.support_status()
    if not supported:
        raise HTTPException(status_code=400, detail=reason or "该源不支持下载")

    book_id = book_source.book_id_for_title(title)
    output_dir = os.path.join(BOOKS_DIR, book_id)
    if os.path.isdir(output_dir):
        raise HTTPException(status_code=409, detail=f"书库中已存在「{title}」")

    with _SOURCE_JOBS_LOCK:
        for job in _SOURCE_JOBS.values():
            if job.get("book_id") == book_id and job.get("status") == "running":
                raise HTTPException(status_code=409, detail="这本书正在下载中")

    remote_book = book_source.RemoteBook(
        source_url=source.url,
        source_name=source.name,
        name=title,
        author=_source_text(payload.get("author"), 200),
        book_url=book_url,
        cover_url=_source_text(payload.get("cover_url"), 1500),
        intro=_source_text(payload.get("intro"), 4000),
        kind=_source_text(payload.get("kind"), 200),
        word_count=_source_text(payload.get("word_count"), 100),
        last_chapter=_source_text(payload.get("last_chapter"), 300),
        extra=payload.get("extra") if isinstance(payload.get("extra"), dict) else {},
    )

    job_id = secrets.token_hex(8)
    with _SOURCE_JOBS_LOCK:
        _SOURCE_JOBS[job_id] = {
            "job_id": job_id,
            "status": "running",
            "book_id": book_id,
            "title": title,
            "source": source.name,
            "done": 0,
            "total": 0,
            "message": "正在解析目录…",
            "error": "",
            "started_ts": time.time(),
        }
    threading.Thread(
        target=_run_source_download,
        args=(job_id, source, remote_book, output_dir),
        daemon=True,
    ).start()
    return {"job_id": job_id, "book_id": book_id, "title": title}


@app.get("/api/sources/download/{job_id}")
async def source_download_status(job_id: str):
    _prune_source_jobs()
    job = _source_job_snapshot(job_id)
    if not job:
        raise HTTPException(status_code=404, detail="下载任务不存在或已过期")
    return job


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
        api_key = deepseek.get_api_key()
        if not api_key:
            raise RuntimeError("未配置 AI Key，请先在设置页配置")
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
            state = await companion.analyze_step(book, _companion_dir(book_id), state, api_key, target)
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

    cfg = settings.get_ai_settings()
    return {
        "api_configured": bool(cfg["api_key"]),
        "model": cfg["model"],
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
    if not deepseek.get_api_key():
        raise HTTPException(status_code=400, detail="未配置 AI Key，请先在设置页配置")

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
