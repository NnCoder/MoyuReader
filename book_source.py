"""远程书源（Legado / 阅读书源）的导入、搜索与收藏。

下载流水线（目录、正文、生成 Book）在 :mod:`source_download` 中。


实现的是书源规则的一个实用子集：CSS 选择器简写、XPath、JSONPath、模板
URL 与正则替换。规则中的 JavaScript 不会被执行，完全依赖 JS 的书源会被
标记为不可用。

书源列表、收藏与导入记录分开保存在 ``reader3_sources/`` 目录下的
``sources.json`` / ``favorites.json`` / ``lists.json``（已 gitignore）；导入书源
不会重写收藏，收藏变更也不会重写体积较大的书源列表。旧版单文件
``reader3_sources.json`` 会被自动读取并迁移。可用 ``READER3_SOURCES_DIR``
覆盖存储目录（``READER3_SOURCES_FILE`` 仍兼容，作为旧文件路径/目录名来源）。
"""

from __future__ import annotations

import ast
import gzip
import hashlib
import ipaddress
import json
import os
import re
import ssl
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime
from http.cookiejar import CookieJar
from typing import Any, Optional

from bs4 import BeautifulSoup

from source_rules import (
    apply_rule,
    is_js_rule,
    value_text,
    values_text,
)
from source_store import STORE_LOCK as _STORE_LOCK
from source_store import read_store as _read_store
from source_store import write_store as _write_store

ALLOW_PRIVATE = os.environ.get("READER3_SOURCE_ALLOW_PRIVATE") == "1"

MAX_SOURCE_LIST_BYTES = 8 * 1024 * 1024
MAX_PAGE_BYTES = 12 * 1024 * 1024
MAX_SOURCES = 1000

DEFAULT_HEADERS = {
    "User-Agent": (
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
        "(KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36"
    ),
    "Accept": "text/html,application/xhtml+xml,application/json;q=0.9,*/*;q=0.8",
    "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.6",
    "Accept-Encoding": "gzip",
}


class SourceError(Exception):
    """书源请求或规则解析失败。"""


# ---------------------------------------------------------------------------
# 通用工具
# ---------------------------------------------------------------------------

def _literal(value: Any) -> Any:
    """解析 JSON 或 Python 字面量（书源里的 header / options 常是单引号）。"""
    if isinstance(value, (dict, list)):
        return value
    if not isinstance(value, str) or not value.strip():
        return {}
    text = value.strip()
    try:
        return json.loads(text)
    except (ValueError, TypeError):
        pass
    try:
        return ast.literal_eval(text)
    except (ValueError, SyntaxError):
        return {}


def _headers_of(source: dict) -> dict:
    raw = source.get("header")
    data = _literal(raw)
    if not isinstance(data, dict):
        return {}
    return {str(k): str(v) for k, v in data.items() if isinstance(k, str)}


def _validate_url(url: str) -> None:
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme not in ("http", "https"):
        raise SourceError("只支持 http/https 地址")
    if not parsed.hostname:
        raise SourceError("地址缺少域名")
    if ALLOW_PRIVATE:
        return
    host = parsed.hostname.lower().strip(".")
    if host in ("localhost", "localhost.localdomain") or host.endswith(".local"):
        raise SourceError("不允许访问本机地址")
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return
    if ip.is_private or ip.is_loopback or ip.is_link_local or ip.is_reserved:
        raise SourceError("不允许访问内网地址")


def validate_url(url: str) -> None:
    """校验用户提供的远程地址（供 API 层复用）。"""
    _validate_url(url)


def _read_limited(resp, max_bytes: int) -> bytes:
    # gzip 时限制解压后的读取量，避免压缩炸弹把内存撑爆。
    if resp.headers.get("Content-Encoding") == "gzip":
        try:
            with gzip.GzipFile(fileobj=resp) as gz:
                raw = gz.read(max_bytes + 1)
        except (OSError, EOFError) as e:
            raise SourceError(f"解压响应失败：{e}") from e
    else:
        raw = resp.read(max_bytes + 1)
    if len(raw) > max_bytes:
        raise SourceError("远程内容过大")
    return raw


_META_CHARSET = re.compile(rb"""charset\s*=\s*["']?\s*([\w-]+)""", re.I)


def _decode_bytes(raw: bytes, charset: Optional[str], content_type: str = "") -> str:
    declared = []
    if charset:
        declared.append(charset)
    m = re.search(r"charset=([\w-]+)", content_type or "", re.I)
    if m:
        declared.append(m.group(1))
    m = _META_CHARSET.search(raw[:4096])
    if m:
        declared.append(m.group(1).decode("ascii", "ignore"))

    for enc in declared:
        try:
            return raw.decode(enc)
        except (UnicodeDecodeError, LookupError):
            continue
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        pass
    if not declared:
        try:
            from txt_import import decode_text
            return decode_text(raw)[0]
        except (ValueError, UnicodeDecodeError):
            pass
    for enc in ("gb18030", "big5hkscs"):
        try:
            return raw.decode(enc)
        except (UnicodeDecodeError, LookupError):
            continue
    return raw.decode("utf-8", "replace")


@dataclass
class Response:
    text: str
    url: str
    content_type: str
    data: Any = None
    is_json: bool = False


class Fetcher:
    """带 Cookie、超时和大小限制的同步 HTTP 客户端。"""

    def __init__(self, headers: Optional[dict] = None):
        self.headers = {str(k): str(v) for k, v in (headers or {}).items()}
        self.jar = CookieJar()
        self.opener = urllib.request.build_opener(
            urllib.request.HTTPCookieProcessor(self.jar)
        )
        self._insecure_opener = None

    def _request(self, url: str, options: dict, insecure: bool = False):
        method = str(options.get("method") or "GET").upper()
        headers = dict(DEFAULT_HEADERS)
        headers.update(self.headers)
        extra = options.get("headers")
        if isinstance(extra, dict):
            headers.update({str(k): str(v) for k, v in extra.items()})
        body = options.get("body")
        data = None
        if body is not None and method != "GET":
            data = str(body).encode("utf-8")
            headers.setdefault("Content-Type", "application/x-www-form-urlencoded")
        request = urllib.request.Request(url, data=data, headers=headers, method=method)
        opener = self.opener
        if insecure:
            if self._insecure_opener is None:
                context = ssl._create_unverified_context()
                self._insecure_opener = urllib.request.build_opener(
                    urllib.request.HTTPCookieProcessor(self.jar),
                    urllib.request.HTTPSHandler(context=context),
                )
            opener = self._insecure_opener
        return opener.open(request, timeout=15)

    def fetch(self, url: str, options: Optional[dict] = None,
              max_bytes: int = MAX_PAGE_BYTES) -> Response:
        _validate_url(url)
        options = options or {}
        try:
            try:
                resp = self._request(url, options)
            except urllib.error.URLError as e:
                if isinstance(e.reason, ssl.SSLCertVerificationError):
                    resp = self._request(url, options, insecure=True)
                else:
                    raise
            with resp:
                final_url = resp.geturl()
                _validate_url(final_url)
                raw = _read_limited(resp, max_bytes)
                content_type = resp.headers.get("Content-Type", "")
                text = _decode_bytes(raw, options.get("charset"), content_type)
        except urllib.error.HTTPError as e:
            raise SourceError(f"HTTP {e.code}") from e
        except urllib.error.URLError as e:
            raise SourceError(f"网络错误：{e.reason}") from e
        except TimeoutError as e:
            raise SourceError("请求超时") from e

        data = None
        is_json = False
        stripped = text.lstrip()
        if "json" in content_type.lower() or stripped.startswith(("{", "[")):
            try:
                data = json.loads(stripped)
                is_json = True
            except ValueError:
                pass
        return Response(text=text, url=final_url, content_type=content_type,
                        data=data, is_json=is_json)


# ---------------------------------------------------------------------------
# 书源模型
# ---------------------------------------------------------------------------

CRITICAL_SEARCH_RULES = ("bookList", "name", "bookUrl")


class BookSource:
    def __init__(self, raw: dict):
        self.raw = raw

    @property
    def name(self) -> str:
        return str(self.raw.get("bookSourceName") or "未命名书源").strip()

    @property
    def url(self) -> str:
        return str(self.raw.get("bookSourceUrl") or "").strip().rstrip("/")

    @property
    def group(self) -> str:
        return str(self.raw.get("bookSourceGroup") or "").strip()

    @property
    def enabled(self) -> bool:
        return bool(self.raw.get("enabled", True))

    @property
    def comment(self) -> str:
        return str(self.raw.get("bookSourceComment") or "").strip()

    @property
    def rule_search(self) -> dict:
        return self.raw.get("ruleSearch") or {}

    @property
    def rule_book_info(self) -> dict:
        return self.raw.get("ruleBookInfo") or {}

    @property
    def rule_toc(self) -> dict:
        return self.raw.get("ruleToc") or {}

    @property
    def rule_content(self) -> dict:
        return self.raw.get("ruleContent") or {}

    def support_status(self) -> tuple[bool, str]:
        try:
            source_type = int(self.raw.get("bookSourceType") or 0)
        except (TypeError, ValueError):
            source_type = 0
        if source_type != 0:
            return False, "仅支持文字书源"

        search_url = str(self.raw.get("searchUrl") or "")
        if not search_url:
            return False, "缺少搜索地址"
        if is_js_rule(search_url):
            return False, "搜索地址依赖 JavaScript"

        for key in CRITICAL_SEARCH_RULES:
            rule = str(self.rule_search.get(key) or "")
            if not rule:
                return False, f"缺少搜索规则 {key}"
            if is_js_rule(rule):
                return False, f"搜索规则 {key} 依赖 JavaScript"

        toc = self.rule_toc
        if not str(toc.get("chapterList") or "").strip():
            return False, "缺少目录规则"
        if is_js_rule(toc.get("chapterList")):
            return False, "目录规则依赖 JavaScript"
        for key in ("chapterName", "chapterUrl"):
            rule = str(toc.get(key) or "")
            if rule and is_js_rule(rule):
                return False, f"目录规则 {key} 依赖 JavaScript"

        content = str(self.rule_content.get("content") or "").strip()
        if not content:
            return False, "缺少正文规则"
        if is_js_rule(content):
            return False, "正文规则依赖 JavaScript"

        return True, ""

    def summary(self) -> dict:
        supported, reason = self.support_status()
        return {
            "name": self.name,
            "url": self.url,
            "group": self.group,
            "enabled": self.enabled,
            "supported": supported,
            "reason": reason,
            "comment": self.comment,
        }


@dataclass
class RemoteBook:
    source_url: str
    source_name: str
    name: str
    author: str = ""
    book_url: str = ""
    cover_url: str = ""
    intro: str = ""
    kind: str = ""
    word_count: str = ""
    last_chapter: str = ""
    extra: dict = field(default_factory=dict)

    def to_dict(self) -> dict:
        return {
            "source_url": self.source_url,
            "source_name": self.source_name,
            "name": self.name,
            "author": self.author,
            "book_url": self.book_url,
            "cover_url": self.cover_url,
            "intro": self.intro,
            "kind": self.kind,
            "word_count": self.word_count,
            "last_chapter": self.last_chapter,
            "extra": self.extra or {},
        }


# ---------------------------------------------------------------------------
# 本地存储（书源列表 + 收藏，读写在 source_store 中）
# ---------------------------------------------------------------------------

def import_source_list(url: str) -> dict:
    """从远程 URL 导入一份书源列表（JSON 数组）。"""
    url = (url or "").strip()
    if not url:
        raise SourceError("请填写书源列表地址")
    resp = Fetcher().fetch(url, max_bytes=MAX_SOURCE_LIST_BYTES)
    data = resp.data
    if data is None:
        try:
            data = json.loads(resp.text)
        except ValueError as e:
            raise SourceError("书源列表不是有效的 JSON") from e
    if isinstance(data, dict):
        for key in ("sources", "data", "bookSources"):
            if isinstance(data.get(key), list):
                data = data[key]
                break
    if not isinstance(data, list):
        raise SourceError("书源列表格式不正确（应为 JSON 数组）")

    items = []
    for item in data[:MAX_SOURCES]:
        if not isinstance(item, dict):
            continue
        if not str(item.get("bookSourceName") or "").strip():
            continue
        if not str(item.get("bookSourceUrl") or "").strip():
            continue
        items.append(item)
    if not items:
        raise SourceError("没有找到可用的书源")

    record = {
        "url": url,
        "imported_at": datetime.now().isoformat(timespec="seconds"),
        "count": len(items),
    }
    with _STORE_LOCK:
        store = _read_store()
        merged = {}
        for item in store["sources"]:
            if isinstance(item, dict):
                merged[_source_key(item)] = item
        for item in items:
            merged[_source_key(item)] = item
        store["sources"] = list(merged.values())
        store["lists"] = [r for r in store["lists"]
                          if isinstance(r, dict) and r.get("url") != url]
        store["lists"].append(record)
        _write_store(store, ("sources", "lists"))
    return record


def _source_key(source: dict) -> tuple[str, str]:
    return (
        str(source.get("bookSourceUrl") or "").strip().rstrip("/"),
        str(source.get("bookSourceName") or "").strip(),
    )


def list_sources() -> list[dict]:
    return [BookSource(s).summary() for s in _read_store()["sources"] if isinstance(s, dict)]


def get_source(url_or_name: str, name: str = "") -> BookSource:
    """按 URL 或名称查找书源；同一 URL 下有多个源时，可再用名称精确匹配。"""
    wanted = (url_or_name or "").strip().rstrip("/")
    wanted_name = (name or "").strip()
    fallback: Optional[BookSource] = None
    for raw in _read_store()["sources"]:
        if not isinstance(raw, dict):
            continue
        source = BookSource(raw)
        if source.url == wanted:
            if not wanted_name or source.name == wanted_name:
                return source
            if fallback is None:
                fallback = source
        elif not wanted_name and source.name == url_or_name:
            return source
    if fallback is not None:
        return fallback
    raise SourceError("书源不存在，请先导入书源列表")


def list_favorites() -> list[dict]:
    return [f for f in _read_store()["favorites"] if isinstance(f, dict)]


def _clip(value: Any, limit: int) -> str:
    return str(value or "").strip()[:limit]


def add_favorite(book: dict) -> dict:
    source_url = _clip(book.get("source_url"), 500)
    book_url = _clip(book.get("book_url"), 1500)
    name = _clip(book.get("name"), 300)
    if not source_url or not book_url or not name:
        raise SourceError("收藏信息不完整")
    _validate_url(source_url)
    _validate_url(book_url)

    extra = book.get("extra") if isinstance(book.get("extra"), dict) else {}
    if extra:
        try:
            if len(json.dumps(extra, ensure_ascii=False)) > 64_000:
                extra = {}
        except (TypeError, ValueError):
            extra = {}

    record = {
        "id": hashlib.sha1(f"{source_url}|{book_url}".encode("utf-8")).hexdigest()[:12],
        "source_url": source_url,
        "source_name": _clip(book.get("source_name"), 200),
        "name": name,
        "author": _clip(book.get("author"), 200),
        "book_url": book_url,
        "cover_url": _clip(book.get("cover_url"), 1500),
        "intro": _clip(book.get("intro"), 4000),
        "kind": _clip(book.get("kind"), 200),
        "word_count": _clip(book.get("word_count"), 100),
        "last_chapter": _clip(book.get("last_chapter"), 300),
        "extra": extra,
        "saved_at": datetime.now().isoformat(timespec="seconds"),
    }
    with _STORE_LOCK:
        store = _read_store()
        store["favorites"] = [f for f in store["favorites"]
                              if isinstance(f, dict) and f.get("id") != record["id"]]
        store["favorites"].insert(0, record)
        _write_store(store, ("favorites",))
    return record


def remove_favorite(favorite_id: str) -> None:
    with _STORE_LOCK:
        store = _read_store()
        before = len(store["favorites"])
        store["favorites"] = [f for f in store["favorites"]
                              if not (isinstance(f, dict) and f.get("id") == favorite_id)]
        if len(store["favorites"]) == before:
            raise SourceError("收藏不存在")
        _write_store(store, ("favorites",))


def book_id_for_title(title: str) -> str:
    """把书名转换成书库目录名（过滤 Windows 非法字符）。"""
    stem = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "_", title or "").strip().strip(".")
    stem = re.sub(r"\s+", " ", stem).strip()
    if not stem:
        stem = "未命名"
    return stem[:120].rstrip(" .") + "_data"


# ---------------------------------------------------------------------------
# 搜索
# ---------------------------------------------------------------------------

def _split_options(raw: str) -> tuple[str, dict]:
    raw = (raw or "").strip()
    m = re.search(r",\s*(\{.*\})\s*$", raw)
    if not m:
        return raw, {}
    options = _literal(m.group(1))
    return raw[:m.start()].strip(), options if isinstance(options, dict) else {}


def _fill_template(text: str, key: str, page: int) -> str:
    text = text.replace("{{key}}", urllib.parse.quote(key))
    text = text.replace("{{page}}", str(page))
    return text


def _build_search_url(source: BookSource, key: str, page: int) -> tuple[str, dict]:
    raw = str(source.raw.get("searchUrl") or "")
    path, options = _split_options(raw)
    path = _fill_template(path, key, page)
    options = dict(options)
    if options.get("body") is not None:
        options["body"] = _fill_template(str(options["body"]), key, page)
    url = urllib.parse.urljoin(source.url + "/", path)
    return url, options


def _normalize_link(raw: Any, base_url: str) -> str:
    text = str(raw or "").strip()
    if not text:
        return ""
    text = re.sub(r",\s*\{.*\}\s*$", "", text).strip()
    if text.startswith(("http://", "https://")):
        return text
    if text.startswith("//"):
        return "http:" + text
    if not text.startswith("/") or "(" in text or "'" in text or '"' in text:
        m = re.search(r"""['"]([^'"]+)['"]""", text)
        if m:
            text = m.group(1)
    if text.startswith("javascript:"):
        return ""
    if text.startswith(("http://", "https://")):
        return text
    if text.startswith("//"):
        return "http:" + text
    if text.startswith("/"):
        return urllib.parse.urljoin(base_url, text)
    if re.fullmatch(r"[\w./?=&%:#~+-]+", text):
        return urllib.parse.urljoin(base_url, text)
    return ""


def _field(rule: Any, nodes: list[Any], ctx: dict, sep: str = "\n",
           first: bool = True) -> str:
    if not isinstance(rule, str) or not rule.strip():
        return ""
    values, _ = apply_rule(rule, nodes, ctx)
    if first:
        for value in values:
            text = value_text(value).strip()
            if text:
                return text
        return ""
    return values_text(values, sep=sep).strip()


def _squash(text: str) -> str:
    return re.sub(r"\s+", " ", text or "").strip()


def _root_of(resp: Response) -> Any:
    if resp.is_json:
        return resp.data
    return BeautifulSoup(resp.text, "lxml")


def search(source: BookSource, key: str, page: int = 1) -> list[RemoteBook]:
    key = (key or "").strip()
    if not key:
        raise SourceError("搜索关键词不能为空")
    supported, reason = source.support_status()
    if not supported:
        raise SourceError(reason or "该源不支持")

    url, options = _build_search_url(source, key, page)
    resp = Fetcher(_headers_of(source.raw)).fetch(url, options)
    root = _root_of(resp)
    ctx = {"key": key, "page": page}
    nodes = [root]

    book_nodes, _ = apply_rule(source.rule_search.get("bookList"), nodes, ctx)
    if not book_nodes and isinstance(root, list):
        book_nodes = root
    if not book_nodes:
        return []

    rules = source.rule_search
    results: list[RemoteBook] = []
    seen: set[str] = set()
    for node in book_nodes:
        ctx_node = dict(ctx)
        if isinstance(node, dict):
            ctx_node["book"] = node
        name = _squash(_field(rules.get("name"), [node], ctx_node))
        raw_url = _field(rules.get("bookUrl"), [node], ctx_node)
        book_url = _normalize_link(raw_url, resp.url)
        if not name or not book_url or book_url in seen:
            continue
        seen.add(book_url)
        results.append(RemoteBook(
            source_url=source.url,
            source_name=source.name,
            name=name,
            author=_squash(_field(rules.get("author"), [node], ctx_node)),
            book_url=book_url,
            cover_url=_normalize_link(_field(rules.get("coverUrl"), [node], ctx_node), resp.url),
            intro=_field(rules.get("intro"), [node], ctx_node, first=False).strip(),
            kind=_squash(_field(rules.get("kind"), [node], ctx_node, sep=", ", first=False)),
            word_count=_squash(_field(rules.get("wordCount"), [node], ctx_node)),
            last_chapter=_squash(_field(rules.get("lastChapter"), [node], ctx_node)),
            extra=node if isinstance(node, dict) else {},
        ))
    return results


def search_all(key: str, page: int = 1, source_url: str = "",
               source_name: str = "") -> dict:
    """搜索单个源或所有可用源，返回书籍与各源错误。"""
    if source_url:
        sources = [get_source(source_url, source_name)]
    else:
        sources = []
        for raw in _read_store()["sources"]:
            if not isinstance(raw, dict):
                continue
            source = BookSource(raw)
            if source.enabled and source.support_status()[0]:
                sources.append(source)

    books: list[dict] = []
    errors: list[dict] = []
    seen: set[tuple[str, str]] = set()

    def run(src: BookSource) -> tuple[BookSource, list[RemoteBook], str]:
        try:
            return src, search(src, key, page), ""
        except Exception as e:  # 单个源失败不影响其他源
            return src, [], str(e)

    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(max_workers=6) as pool:
        for src, found, error in pool.map(run, sources):
            if error:
                errors.append({"source": src.name, "error": error})
                continue
            for book in found:
                dedupe_key = (book.source_url, book.book_url)
                if dedupe_key in seen:
                    continue
                seen.add(dedupe_key)
                books.append(book.to_dict())
    return {"books": books, "errors": errors}
