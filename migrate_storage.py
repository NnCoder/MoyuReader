"""把旧版 ``book.pkl`` 书库迁移为 ``manifest.json`` + ``chapters/``。

用法::

    python migrate_storage.py --dry-run          # 只检查，不写文件
    python migrate_storage.py                    # 迁移当前目录下所有旧书
    python migrate_storage.py 某本书_data        # 只迁移指定目录
    python migrate_storage.py --delete-backup    # 迁移成功后删除 book.pkl.bak

迁移会逐章校验正文与迁移前完全一致，成功后把 ``book.pkl`` 改名为
``book.pkl.bak``，不会直接删除。
"""

from __future__ import annotations

import argparse
import os
import sys

from book_store import (
    BookStoreError,
    legacy_path,
    load_legacy_book,
    manifest_path,
    migrate_book,
)


def find_book_dirs(args: list[str]) -> list[str]:
    """返回待检查的书库目录；没传参数时扫描当前目录的 ``*_data``。"""
    if args:
        dirs = []
        for value in args:
            path = os.path.abspath(value)
            if not os.path.isdir(path) and os.path.isdir(path + "_data"):
                path += "_data"
            dirs.append(path)
        return dirs
    return [
        os.path.join(os.getcwd(), name)
        for name in sorted(os.listdir(os.getcwd()))
        if name.endswith("_data") and os.path.isdir(name)
    ]


def describe(book_dir: str) -> str:
    legacy = load_legacy_book(book_dir)
    if legacy is None:
        return ""
    return f"{len(legacy.spine)} 章 · {legacy.metadata.title}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="迁移书库到 manifest + 分章存储")
    parser.add_argument("books", nargs="*", help="书库目录（默认扫描当前目录的 *_data）")
    parser.add_argument("--dry-run", action="store_true", help="只检查，不写入")
    parser.add_argument("--delete-backup", action="store_true", help="迁移成功后删除 book.pkl.bak")
    options = parser.parse_args(argv)

    book_dirs = find_book_dirs(options.books)
    pending = [d for d in book_dirs if not os.path.exists(manifest_path(d))]
    if options.books and len(book_dirs) == 1 and not os.path.isdir(book_dirs[0]):
        print(f"目录不存在：{book_dirs[0]}", file=sys.stderr)
        return 2

    if not pending:
        print("没有需要迁移的旧书库。")
        return 0

    failed = 0
    for book_dir in pending:
        name = os.path.basename(book_dir)
        try:
            if not os.path.exists(legacy_path(book_dir)):
                continue
            if options.dry_run:
                print(f"[dry-run] {name}：{describe(book_dir)}")
                continue
            result = migrate_book(book_dir, delete_backup=options.delete_backup)
            if result["status"] == "migrated":
                backup = result["backup"] or "（已删除备份）"
                print(f"[ok] {name}：{result['chapters']} 章，备份 {backup}")
            else:
                print(f"[skip] {name}：{result['status']}")
        except BookStoreError as e:
            failed += 1
            print(f"[fail] {name}：{e}", file=sys.stderr)
        except Exception as e:  # 单本失败不影响其它书
            failed += 1
            print(f"[fail] {name}：{e}", file=sys.stderr)

    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
