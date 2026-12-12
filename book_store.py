"""书库持久化：``manifest.json`` + 每章一个 HTML 文件。

旧版把整本 ``Book`` 用 pickle 写进 ``book.pkl``：打开任意一章都要反序列化整本书，
文件也随书变大。新格式只把元数据 / 目录 / 章节索引写进 ``manifest.json``，正文
按 ``chapters/NNNN.html`` 存放，读取时按需加载单章、派生纯文本并做小缓存。

旧书库仍可直接读取（``book.pkl`` 回退）；``migrate_book()`` 负责一次性迁移。
"""

from __future__ import annotations

import json
import os
import pickle
import tempfile
import threading
from collections import OrderedDict
from dataclasses import dataclass
from datetime import datetime
from typing import Dict, List, Optional, Union

from bs4 import BeautifulSoup

from reader3 import Book, BookMetadata, ChapterContent, TOCEntry

MANIFEST_NAME = "manifest.json"
CHAPTERS_DIR = "chapters"
LEGACY_NAME = "book.pkl"
STORAGE_VERSION = "4.0"
MAX_CACHED_CHAPTERS = 16
_METADATA_FIELDS = (
    "title", "language", "authors", "description",
    "publisher", "date", "identifiers", "subjects",
)
_BLOCK_TAGS = (
    "p", "div", "h1", "h2", "h3", "h4", "h5", "h6",
    "li", "blockquote", "section", "article", "tr",
)


class BookStoreError(Exception):
    """书库文件缺失、损坏或写入失败。"""


class _LegacyUnpickler(pickle.Unpickler):
    """早期 CLI 直接运行时把类记录成 ``__main__.Book``，这里映射回 reader3。"""

    _CLASSES = {
        "Book": Book,
        "BookMetadata": BookMetadata,
        "ChapterContent": ChapterContent,
        "TOCEntry": TOCEntry,
    }

    def find_class(self, module, name):
        if module == "__main__" and name in self._CLASSES:
            return self._CLASSES[name]
        return super().find_class(module, name)


@dataclass(frozen=True)
class ChapterInfo:
    """章节索引项（不含正文，正文按需从 ``chapters/`` 读取）。"""
    id: str
    href: str
    title: str
    order: int


def manifest_path(book_dir: str) -> str:
    return os.path.join(book_dir, MANIFEST_NAME)


def legacy_path(book_dir: str) -> str:
    return os.path.join(book_dir, LEGACY_NAME)


def _chapter_file(index: int) -> str:
    return f"{CHAPTERS_DIR}/{index:04d}.html"


# --- 序列化 ---

def _metadata_to_dict(metadata: BookMetadata) -> dict:
    return {name: getattr(metadata, name, None) for name in _METADATA_FIELDS}


def _metadata_from_dict(data) -> BookMetadata:
    data = data if isinstance(data, dict) else {}
    title = data.get("title")
    language = data.get("language")
    authors = data.get("authors")
    identifiers = data.get("identifiers")
    subjects = data.get("subjects")
    return BookMetadata(
        title=title if isinstance(title, str) and title else "Untitled",
        language=language if isinstance(language, str) and language else "en",
        authors=[a for a in authors if isinstance(a, str)] if isinstance(authors, list) else [],
        description=data.get("description") if isinstance(data.get("description"), str) else None,
        publisher=data.get("publisher") if isinstance(data.get("publisher"), str) else None,
        date=data.get("date") if isinstance(data.get("date"), str) else None,
        identifiers=[a for a in identifiers if isinstance(a, str)] if isinstance(identifiers, list) else [],
        subjects=[a for a in subjects if isinstance(a, str)] if isinstance(subjects, list) else [],
    )


def _toc_to_dict(entry: TOCEntry) -> dict:
    return {
        "title": entry.title or "",
        "href": entry.href or "",
        "file_href": entry.file_href or "",
        "anchor": entry.anchor or "",
        "children": [_toc_to_dict(child) for child in entry.children],
    }


def _toc_from_dict(data) -> TOCEntry:
    data = data if isinstance(data, dict) else {}
    children = data.get("children")
    return TOCEntry(
        title=str(data.get("title") or ""),
        href=str(data.get("href") or ""),
        file_href=str(data.get("file_href") or ""),
        anchor=str(data.get("anchor") or ""),
        children=[_toc_from_dict(c) for c in children] if isinstance(children, list) else [],
    )


def _count_toc(entries) -> int:
    return sum(1 + _count_toc(e.children) for e in entries)


# --- 原子写入 ---

def _atomic_write_json(path: str, data) -> None:
    directory = os.path.dirname(path) or "."
    fd, tmp = tempfile.mkstemp(prefix=".manifest.", suffix=".tmp", dir=directory)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


# --- 写入 ---

def save_book(book: Union[Book, "StoredBook"], output_dir: str) -> dict:
    """把 ``Book`` / ``StoredBook`` 写成 manifest + 分章文件，返回 manifest。"""
    os.makedirs(output_dir, exist_ok=True)
    chapters_dir = os.path.join(output_dir, CHAPTERS_DIR)
    os.makedirs(chapters_dir, exist_ok=True)

    chapters: List[dict] = []
    for index, chapter in enumerate(book.spine):
        rel = _chapter_file(index)
        path = os.path.join(output_dir, rel)
        # StoredBook 的 spine 只有索引，需要按需取正文
        if hasattr(chapter, "content"):
            content = chapter.content
        else:
            content = book.chapter_content(index).content
        # 以字节写入，避免换行被文本模式改写，保证迁移前后内容一致
        with open(path, "wb") as f:
            f.write((content or "").encode("utf-8"))
        chapters.append({
            "id": chapter.id,
            "href": chapter.href,
            "title": chapter.title,
            "order": chapter.order,
            "file": rel,
        })

    _remove_stale_chapters(chapters_dir, len(chapters))

    manifest = {
        "version": STORAGE_VERSION,
        "metadata": _metadata_to_dict(book.metadata),
        "source_file": book.source_file or "",
        "processed_at": book.processed_at or "",
        "toc": [_toc_to_dict(entry) for entry in book.toc],
        "images": dict(book.images or {}),
        "chapters": chapters,
    }
    _atomic_write_json(manifest_path(output_dir), manifest)
    return manifest


def _remove_stale_chapters(chapters_dir: str, keep: int) -> None:
    """重写同一目录时清掉多余的分章文件（按数字文件名判断）。"""
    try:
        names = os.listdir(chapters_dir)
    except OSError:
        return
    for name in names:
        if not name.endswith(".html"):
            continue
        stem = name[:-5]
        if stem.isdigit() and int(stem) >= keep:
            try:
                os.unlink(os.path.join(chapters_dir, name))
            except OSError:
                pass


# --- 读取 ---

def _html_to_text(html: str) -> str:
    """从章节 HTML 派生纯文本：保留段落换行，行内空白压缩。"""
    if not html.strip():
        return ""
    soup = BeautifulSoup(html, "lxml")
    for br in soup.find_all("br"):
        br.replace_with("\n")
    for tag in soup.find_all(_BLOCK_TAGS):
        tag.append("\n")
    lines = [" ".join(line.split()) for line in soup.get_text(" ").splitlines()]
    return "\n".join(line for line in lines if line)


class StoredBook:
    """按需加载章节的书籍视图，接口与 :class:`reader3.Book` 对齐。"""

    def __init__(self, root: str, manifest: dict):
        if not isinstance(manifest, dict):
            raise BookStoreError("manifest.json 格式无效")
        raw_chapters = manifest.get("chapters")
        if not isinstance(raw_chapters, list):
            raise BookStoreError("manifest.json 缺少章节列表")
        raw_images = manifest.get("images")
        raw_toc = manifest.get("toc")

        self.root = root
        self.version = str(manifest.get("version") or STORAGE_VERSION)
        self.metadata = _metadata_from_dict(manifest.get("metadata"))
        self.source_file = str(manifest.get("source_file") or "")
        self.processed_at = str(manifest.get("processed_at") or "")
        self.images: Dict[str, str] = (
            {str(k): str(v) for k, v in raw_images.items()} if isinstance(raw_images, dict) else {}
        )
        self.toc = [_toc_from_dict(item) for item in raw_toc] if isinstance(raw_toc, list) else []
        self.spine: List[ChapterInfo] = []
        for index, item in enumerate(raw_chapters):
            if not isinstance(item, dict):
                raise BookStoreError(f"manifest.json 第 {index} 章格式无效")
            order = item.get("order")
            self.spine.append(ChapterInfo(
                id=str(item.get("id") or f"chapter-{index + 1:04d}"),
                href=str(item.get("href") or ""),
                title=str(item.get("title") or ""),
                order=order if isinstance(order, int) else index,
            ))
        self._cache: "OrderedDict[int, ChapterContent]" = OrderedDict()
        self._cache_lock = threading.Lock()

    def chapter_content(self, index: int) -> ChapterContent:
        info = self.spine[index]
        with self._cache_lock:
            cached = self._cache.get(index)
            if cached is not None:
                self._cache.move_to_end(index)
                return cached
        html = self._read_chapter_html(index)
        chapter = ChapterContent(
            id=info.id,
            href=info.href,
            title=info.title,
            content=html,
            text=_html_to_text(html),
            order=info.order,
        )
        with self._cache_lock:
            self._cache[index] = chapter
            self._cache.move_to_end(index)
            while len(self._cache) > MAX_CACHED_CHAPTERS:
                self._cache.popitem(last=False)
        return chapter

    def chapter_text(self, index: int) -> str:
        return self.chapter_content(index).text or ""

    def _read_chapter_html(self, index: int) -> str:
        path = os.path.join(self.root, _chapter_file(index))
        try:
            with open(path, "rb") as f:
                return f.read().decode("utf-8", errors="replace")
        except OSError as e:
            raise BookStoreError(f"读取章节失败：{path}") from e


def load_legacy_book(book_dir: str) -> Optional[Book]:
    path = legacy_path(book_dir)
    if not os.path.exists(path):
        return None
    try:
        with open(path, "rb") as f:
            book = _LegacyUnpickler(f).load()
    except Exception as e:
        raise BookStoreError(f"读取 book.pkl 失败：{path}") from e
    if not isinstance(book, Book):
        raise BookStoreError(f"book.pkl 内容不是 Book：{path}")
    return book


def load_book(book_dir: str) -> Optional[Union[StoredBook, Book]]:
    """优先读 manifest；没有时回退旧版 ``book.pkl``；都不存在返回 None。"""
    path = manifest_path(book_dir)
    if os.path.exists(path):
        try:
            with open(path, "r", encoding="utf-8") as f:
                manifest = json.load(f)
            return StoredBook(book_dir, manifest)
        except (OSError, ValueError, BookStoreError) as e:
            if not os.path.exists(legacy_path(book_dir)):
                raise BookStoreError(f"读取 manifest.json 失败：{path}") from e
    return load_legacy_book(book_dir)


# --- 迁移 ---

def verify_migration(old: Book, book_dir: str) -> List[str]:
    """逐章比对迁移结果，返回问题列表。"""
    problems: List[str] = []
    new = load_book(book_dir)
    if not isinstance(new, StoredBook):
        return ["迁移后无法通过 manifest 加载"]
    if len(new.spine) != len(old.spine):
        problems.append(f"章节数不一致：{len(old.spine)} -> {len(new.spine)}")
        return problems
    if new.metadata.title != old.metadata.title:
        problems.append("书名不一致")
    if new.metadata.authors != old.metadata.authors:
        problems.append("作者不一致")
    if new.images != old.images:
        problems.append("图片映射不一致")
    if _count_toc(new.toc) != _count_toc(old.toc):
        problems.append("目录条目数不一致")
    for index, chapter in enumerate(old.spine):
        try:
            content = new.chapter_content(index).content
        except BookStoreError as e:
            problems.append(f"第 {index} 章读取失败：{e}")
            break
        if content != chapter.content:
            problems.append(f"第 {index} 章正文不一致")
            break
        if (chapter.text or "").strip() and not new.chapter_text(index).strip():
            problems.append(f"第 {index} 章纯文本为空")
            break
    return problems


def migrate_book(book_dir: str, delete_backup: bool = False) -> dict:
    """把旧版书库目录迁移为新格式，``book.pkl`` 保留为 ``.bak``。"""
    if os.path.exists(manifest_path(book_dir)):
        return {"status": "already", "book_dir": book_dir}
    old = load_legacy_book(book_dir)
    if old is None:
        return {"status": "missing", "book_dir": book_dir}

    chapters_dir = os.path.join(book_dir, CHAPTERS_DIR)
    had_chapters = os.path.isdir(chapters_dir)
    try:
        manifest = save_book(old, book_dir)
        problems = verify_migration(old, book_dir)
        if problems:
            raise BookStoreError("；".join(problems))
    except Exception:
        try:
            os.unlink(manifest_path(book_dir))
        except OSError:
            pass
        if not had_chapters:
            import shutil
            shutil.rmtree(chapters_dir, ignore_errors=True)
        raise

    backup = legacy_path(book_dir) + ".bak"
    if os.path.exists(backup):
        backup = f"{legacy_path(book_dir)}.bak.{datetime.now():%Y%m%d%H%M%S}"
    os.replace(legacy_path(book_dir), backup)
    if delete_backup:
        try:
            os.unlink(backup)
        except OSError:
            pass
        backup = ""
    return {
        "status": "migrated",
        "book_dir": book_dir,
        "chapters": len(manifest["chapters"]),
        "backup": backup,
    }
