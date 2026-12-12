"""远程书源本地存储：``reader3_sources/`` 下按用途分文件保存。

- ``sources.json``：导入的 Legado 书源列表（体积最大）
- ``favorites.json``：收藏的书籍
- ``lists.json``：导入记录（列表地址、时间、数量）

分开存储后，导入书源只重写 sources/lists，收藏变更只重写 favorites。
旧版单文件 ``reader3_sources.json`` 会在首次读取时自动拆分并归档为 ``.bak``。
"""

from __future__ import annotations

import json
import os
import tempfile
import threading
import time
from datetime import datetime
from typing import Any, Optional

DEFAULT_SOURCES_DIR = "reader3_sources"
DEFAULT_LEGACY_FILE = "reader3_sources.json"
SOURCES_DIR = os.environ.get("READER3_SOURCES_DIR", DEFAULT_SOURCES_DIR)
SOURCES_FILE = os.environ.get("READER3_SOURCES_FILE", DEFAULT_LEGACY_FILE)

# 写入顺序：先大后小；lists 最后写，迁移完成后再归档旧文件。
STORE_KEYS = ("sources", "favorites", "lists")
_STORE_FILES = {
    "sources": "sources.json",
    "favorites": "favorites.json",
    "lists": "lists.json",
}


def _legacy_store_path() -> str:
    return os.path.abspath(os.environ.get("READER3_SOURCES_FILE", SOURCES_FILE))


def store_dir() -> str:
    """新目录存储位置；兼容旧的 ``READER3_SOURCES_FILE`` 环境变量。"""
    explicit = os.environ.get("READER3_SOURCES_DIR")
    if explicit and explicit.strip():
        return os.path.abspath(explicit.strip())
    if os.environ.get("READER3_SOURCES_FILE"):
        base = _legacy_store_path()
        if base.lower().endswith(".json"):
            base = base[:-5]
        return base + "_d"
    return os.path.abspath(SOURCES_DIR)


def _store_file(key: str) -> str:
    return os.path.join(store_dir(), _STORE_FILES[key])


def _default_store() -> dict:
    return {"lists": [], "sources": [], "favorites": []}


# 书源/收藏的读-改-写需要串行化，避免并发请求互相覆盖。
STORE_LOCK = threading.Lock()


def _read_json(path: str) -> Any:
    try:
        with open(path, "r", encoding="utf-8") as f:
            return json.load(f)
    except (FileNotFoundError, json.JSONDecodeError, OSError):
        return None


def _read_legacy_store() -> dict:
    data = _read_json(_legacy_store_path())
    store = _default_store()
    if isinstance(data, dict):
        for key in STORE_KEYS:
            if isinstance(data.get(key), list):
                store[key] = data[key]
    return store


def read_store() -> dict:
    """读取三份分文件；缺失的文件回退旧单文件，旧文件首次读取时迁移。"""
    directory = store_dir()
    store = _default_store()
    legacy: Optional[dict] = None
    found = False

    for key in STORE_KEYS:
        path = os.path.join(directory, _STORE_FILES[key])
        data = _read_json(path)
        if data is None:
            if legacy is None:
                legacy = _read_legacy_store()
            store[key] = legacy[key]
            continue
        found = True
        if isinstance(data, dict) and isinstance(data.get(key), list):
            store[key] = data[key]
        elif isinstance(data, list):
            store[key] = data

    if found:
        return store

    if legacy is None:
        legacy = _read_legacy_store()
    if any(legacy[key] for key in STORE_KEYS):
        try:
            write_store(legacy)
            _archive_legacy_store()
        except OSError:
            pass
    return legacy


def _archive_legacy_store() -> None:
    """迁移成功后把旧单文件改名为 ``.bak``，避免删掉新文件时数据“复活”。"""
    path = _legacy_store_path()
    if not os.path.exists(path):
        return
    backup = path + ".bak"
    if os.path.exists(backup):
        backup = f"{path}.bak.{datetime.now():%Y%m%d%H%M%S}"
    try:
        os.replace(path, backup)
    except OSError:
        pass


def _write_json(path: str, payload: dict) -> None:
    directory = os.path.dirname(path)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=f".{os.path.basename(path)}.", suffix=".tmp", dir=directory)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(payload, f, ensure_ascii=False, indent=2)
            f.write("\n")
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
        for _ in range(5):
            try:
                os.replace(tmp, path)
                break
            except PermissionError:
                time.sleep(0.02)
        else:
            os.replace(tmp, path)
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def write_store(store: dict, keys: tuple[str, ...] = STORE_KEYS) -> None:
    """按文件分开写入；调用方只传本次改动涉及的 key，避免整库重写。"""
    for key in keys:
        items = store.get(key)
        _write_json(_store_file(key), {
            "version": 1,
            key: items if isinstance(items, list) else [],
        })
