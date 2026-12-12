"""把远程书源中的一本书下载成本地 ``Book``。

这个模块只负责“目录 → 正文 → 章节 → 书库目录”的下载流水线；书源存储、
搜索、收藏等仍在 :mod:`book_source` 中，避免两边的职责混在一起。
"""

from __future__ import annotations

import html as html_lib
import json
import os
import re
import tempfile
from datetime import datetime
from typing import Any, Callable, Optional

from bs4 import BeautifulSoup

from book_source import (
    BookSource,
    Fetcher,
    RemoteBook,
    SourceError,
    _field,
    _headers_of,
    _normalize_link,
    _root_of,
    _squash,
)
from book_store import save_book
from reader3 import (
    Book,
    BookMetadata,
    ChapterContent,
    TOCEntry,
    extract_plain_text,
)
from source_rules import apply_rule, node_html, value_text

MAX_CHAPTERS = 3000
MAX_TOC_PAGES = 30
MAX_CONTENT_PAGES = 10


def _context_book(source: BookSource, book: RemoteBook) -> dict:
    return {
        "name": book.name,
        "author": book.author,
        "origin": source.url,
        "intro": book.intro,
    }


def fetch_chapters(source: BookSource, book: RemoteBook,
                   fetcher: Optional[Fetcher] = None) -> list[dict]:
    """读取目录，返回 [{"title", "url"}]。"""
    fetcher = fetcher or Fetcher(_headers_of(source.raw))
    ctx = {"book": _context_book(source, book)}

    resp = fetcher.fetch(book.book_url)
    root = _root_of(resp)
    info_nodes = [root]
    if isinstance(book.extra, dict) and book.extra:
        info_nodes.append(book.extra)

    init_rule = source.rule_book_info.get("init")
    if init_rule:
        init_values, _ = apply_rule(init_rule, info_nodes, ctx)
        if init_values:
            info_nodes = init_values + info_nodes

    toc_url_raw = _field(source.rule_book_info.get("tocUrl"), info_nodes, ctx)
    toc_url = _normalize_link(toc_url_raw, resp.url) if toc_url_raw else ""
    toc_resp = resp
    if toc_url and toc_url != resp.url:
        toc_resp = fetcher.fetch(toc_url)
        root = _root_of(toc_resp)

    rules = source.rule_toc
    list_rule = rules.get("chapterList")
    nodes = [root]
    chapter_nodes, _ = apply_rule(list_rule, nodes, ctx)
    if not chapter_nodes and resp.url != toc_resp.url:
        root = _root_of(resp)
        chapter_nodes, _ = apply_rule(list_rule, [root], ctx)
    if not chapter_nodes and isinstance(root, list):
        chapter_nodes = root

    chapters: list[dict] = []
    seen_urls: set[str] = set()
    seen_pages: set[str] = {toc_resp.url}

    def collect(nodes_in: list[Any], page_url: str) -> None:
        name_rule = rules.get("chapterName") or "text"
        url_rule = rules.get("chapterUrl") or "href"
        extra = book.extra if isinstance(book.extra, dict) else {}
        for node in nodes_in:
            node_ctx = {**extra, **node} if isinstance(node, dict) else node
            title = _squash(_field(name_rule, [node_ctx], ctx))
            raw = _field(url_rule, [node_ctx], ctx)
            url = _normalize_link(raw, page_url)
            if not url or url in seen_urls:
                continue
            seen_urls.add(url)
            chapters.append({"title": title or f"第 {len(chapters) + 1} 章", "url": url})

    collect(chapter_nodes, toc_resp.url)

    next_rule = rules.get("nextTocUrl")
    pages = 0
    while next_rule and pages < MAX_TOC_PAGES:
        pages += 1
        raw_next = _field(next_rule, [root], ctx)
        next_url = _normalize_link(raw_next, toc_resp.url)
        if not next_url or next_url in seen_pages:
            break
        seen_pages.add(next_url)
        toc_resp = fetcher.fetch(next_url)
        root = _root_of(toc_resp)
        more, _ = apply_rule(list_rule, [root], ctx)
        if not more:
            break
        collect(more, toc_resp.url)
        if len(chapters) >= MAX_CHAPTERS:
            break

    return chapters[:MAX_CHAPTERS]


_DANGEROUS_TAGS = (
    "script", "style", "iframe", "frame", "frameset", "object", "embed", "applet",
    "form", "button", "input", "select", "textarea", "option", "nav", "img",
    "picture", "video", "audio", "source", "track", "link", "meta", "base",
    "svg", "math",
)
_BLOCKED_ATTRS = {"srcdoc", "formaction", "action", "srcset", "xlink:href", "style"}
_SAFE_HREF = re.compile(r"^(https?://|//|/|\.{0,2}/|#)", re.I)


def _clean_content_html(raw: str) -> str:
    soup = BeautifulSoup(raw, "lxml")
    for tag in soup(_DANGEROUS_TAGS):
        tag.decompose()
    for tag in soup.find_all(True):
        for attr in list(tag.attrs):
            lower = str(attr).lower()
            if lower.startswith("on") or lower in _BLOCKED_ATTRS:
                del tag[attr]
        href = tag.get("href")
        if isinstance(href, str) and not _SAFE_HREF.match(href.strip()):
            del tag["href"]
    body = soup.body or soup
    content = body.decode_contents() if hasattr(body, "decode_contents") else str(body)
    content = content.strip()
    if not re.search(r"<(p|div|br|h\d|section|article)\b", content, re.I):
        text = soup.get_text("\n")
        return _text_to_paragraphs(text)
    return content


def _text_to_paragraphs(text: str) -> str:
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    paragraphs = [p.strip() for p in re.split(r"\n+", text) if p.strip()]
    return "".join(f"<p>{html_lib.escape(p)}</p>" for p in paragraphs)


def _apply_content_regex(raw: str, rule: Any) -> str:
    if not isinstance(rule, str):
        return raw
    m = re.match(r"^##(.+?)(?:##(.*))?$", rule.strip(), re.S)
    if not m:
        return raw
    pattern = m.group(1)
    replacement = re.sub(r"\$(\d+)", r"\\\1", m.group(2) or "")
    try:
        return re.sub(pattern, replacement, raw)
    except re.error:
        return raw


def fetch_content(source: BookSource, url: str, fetcher: Optional[Fetcher] = None,
                  book: Optional[RemoteBook] = None) -> str:
    """抓取并清洗一章正文，返回 HTML。"""
    fetcher = fetcher or Fetcher(_headers_of(source.raw))
    ctx = {"book": _context_book(source, book) if book else {}}
    rules = source.rule_content
    content_rule = rules.get("content")
    next_rule = rules.get("nextContentUrl")

    chunks: list[str] = []
    visited: set[str] = set()
    page_url = url
    for _ in range(MAX_CONTENT_PAGES):
        if page_url in visited:
            break
        visited.add(page_url)
        resp = fetcher.fetch(page_url)
        root = _root_of(resp)
        values, as_html = apply_rule(content_rule, [root], ctx)
        if not values:
            raise SourceError("没有解析到正文")
        if as_html:
            chunks.append("\n".join(node_html(v) for v in values))
        else:
            chunks.append("\n".join(value_text(v) for v in values))

        if not next_rule:
            break
        raw_next = _field(next_rule, [root], ctx)
        next_url = _normalize_link(raw_next, resp.url)
        if not next_url or next_url in visited:
            break
        page_url = next_url

    raw = "\n".join(chunks)
    raw = _apply_content_regex(raw, rules.get("replaceRegex"))
    return _clean_content_html(raw)


def _write_meta(book_id: str, output_dir: str, book: Book) -> None:
    authors = [a for a in (book.metadata.authors or []) if a]
    summary = {
        "id": book_id,
        "title": (book.metadata.title or "Untitled").strip(),
        "authors": authors,
        "author": ", ".join(authors),
        "chapters": len(book.spine),
        "processed_at": book.processed_at,
        "source_file": book.source_file,
    }
    path = os.path.join(output_dir, "meta.json")
    fd, tmp = tempfile.mkstemp(prefix=".meta.", suffix=".tmp", dir=output_dir)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(summary, f, ensure_ascii=False, indent=2)
        os.replace(tmp, path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def build_book(source: BookSource, book: RemoteBook, chapters: list[dict],
               progress: Optional[Callable[[int, int, str], None]] = None) -> Book:
    fetcher = Fetcher(_headers_of(source.raw))
    spine: list[ChapterContent] = []
    total = len(chapters)
    failed = 0

    for index, chapter in enumerate(chapters):
        title = (chapter.get("title") or f"第 {index + 1} 章").strip()
        try:
            body = fetch_content(source, chapter["url"], fetcher, book)
        except Exception as e:
            failed += 1
            body = f"<p>（本章下载失败：{html_lib.escape(str(e))}）</p>"
        content = f"<h2>{html_lib.escape(title)}</h2>{body}"
        plain = extract_plain_text(BeautifulSoup(content, "lxml"))
        spine.append(ChapterContent(
            id=f"src-{index + 1:04d}",
            href=f"src-{index + 1:04d}.html",
            title=title,
            content=content,
            text=plain,
            order=index,
        ))
        if progress:
            progress(index + 1, total, title)

    if not spine:
        raise SourceError("目录为空，无法下载")
    if failed == total:
        raise SourceError("全部章节下载失败")

    title = book.name or "未命名书籍"
    authors = [book.author] if book.author else []
    sample = " ".join(c.text[:500] for c in spine[:3])
    cjk = sum(1 for ch in sample if "一" <= ch <= "鿿")
    language = "zh" if cjk / max(1, len(sample)) >= 0.05 else "en"

    children = [
        TOCEntry(
            title=c.title,
            href=c.href,
            file_href=c.href,
            anchor="",
            children=[],
        )
        for c in spine
    ]
    first = spine[0]
    toc = [TOCEntry(
        title=title,
        href=first.href,
        file_href=first.href,
        anchor="",
        children=children,
    )]

    return Book(
        metadata=BookMetadata(
            title=title,
            language=language,
            authors=authors,
            description=book.intro or None,
        ),
        spine=spine,
        toc=toc,
        images={},
        source_file=f"{source.name} · {book.book_url}"[:200],
        processed_at=datetime.now().isoformat(timespec="seconds"),
    )


def download_book(source: BookSource, book: RemoteBook, output_dir: str,
                  progress: Optional[Callable[[int, int, str], None]] = None) -> Book:
    """下载整本书并写入 ``output_dir``（已存在则报错）。"""
    if os.path.exists(output_dir):
        raise SourceError("书库中已存在同名书籍，请先删除后再下载")

    fetcher = Fetcher(_headers_of(source.raw))
    chapters = fetch_chapters(source, book, fetcher)
    if not chapters:
        raise SourceError("没有解析到目录")
    if progress:
        progress(0, len(chapters), "目录解析完成")

    result = build_book(source, book, chapters, progress)

    parent = os.path.dirname(os.path.abspath(output_dir)) or "."
    os.makedirs(parent, exist_ok=True)
    tmp_dir = tempfile.mkdtemp(prefix=".reader3-download-", dir=parent)
    try:
        save_book(result, tmp_dir)
        book_id = os.path.basename(output_dir)
        _write_meta(book_id, tmp_dir, result)
        os.replace(tmp_dir, output_dir)
    except Exception:
        import shutil
        shutil.rmtree(tmp_dir, ignore_errors=True)
        raise
    return result
