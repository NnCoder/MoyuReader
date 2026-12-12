"""Legado（阅读）书源规则的实用子集。

只实现书源解析真正需要的部分：CSS 简写 / XPath / JSONPath / 模板与正则替换。
规则里的 JavaScript 不执行；带 ``@js:`` 的规则会尽量使用前面的基础规则，
完全依赖 JavaScript 的规则返回空值。
"""

from __future__ import annotations

import re
from typing import Any, Iterable

from bs4 import BeautifulSoup, Tag
from lxml import etree

_TEXT_KEYS = {"text", "textnodes", "owntext", "html", "all"}
_HTML_KEYS = {"html", "all"}
_ATTRS = {
    "href", "src", "onclick", "content", "alt", "title", "value", "id",
    "class", "data-src", "data-original", "data-id", "data-url",
}


def is_js_rule(rule: Any) -> bool:
    """规则是否完全依赖 JS（去掉 ``@js:`` 后缀后没有可用的基础规则）。"""
    if not isinstance(rule, str):
        return True
    rule = rule.strip()
    if not rule:
        return False
    if rule.startswith("<js>") or rule.startswith("@js:"):
        return True
    if "@js:" in rule:
        base = rule.split("@js:", 1)[0].strip()
        return not base
    if "<js>" in rule:
        return not rule.split("<js>", 1)[0].strip()
    return False


def _is_bs(node: Any) -> bool:
    return isinstance(node, (BeautifulSoup, Tag))


def _is_lxml(node: Any) -> bool:
    return isinstance(node, etree._Element)


def node_text(node: Any) -> str:
    if node is None:
        return ""
    if isinstance(node, str):
        return node
    if isinstance(node, (int, float)):
        return str(node)
    if _is_bs(node):
        return node.get_text("\n")
    if _is_lxml(node):
        return "\n".join(node.itertext())
    return ""


def node_html(node: Any) -> str:
    if node is None:
        return ""
    if isinstance(node, str):
        return node
    if _is_bs(node):
        return node.decode_contents() if isinstance(node, Tag) else str(node)
    if _is_lxml(node):
        parts = []
        if node.text:
            parts.append(node.text)
        for child in node:
            parts.append(etree.tostring(child, encoding="unicode"))
            if child.tail:
                parts.append(child.tail)
        return "".join(parts)
    return ""


def node_attr(node: Any, name: str) -> str:
    if isinstance(node, dict):
        value = node.get(name)
        return "" if value is None else str(value)
    if _is_bs(node) or _is_lxml(node):
        value = node.get(name)
        return "" if value is None else str(value)
    return ""


def value_text(value: Any) -> str:
    if isinstance(value, list):
        return "\n".join(v for v in (value_text(item) for item in value) if v)
    if isinstance(value, dict):
        return ""
    return node_text(value)


def values_text(values: Iterable[Any], sep: str = "\n") -> str:
    parts = [value_text(v).strip() for v in values]
    return sep.join(p for p in parts if p)


# ---------------------------------------------------------------------------
# 规则拆分
# ---------------------------------------------------------------------------

def _split_js(rule: str) -> str:
    """去掉 ``@js:`` 后缀，保留可用的基础规则。"""
    if "@js:" in rule:
        rule = rule.split("@js:", 1)[0]
    if "<js>" in rule:
        rule = rule.split("<js>", 1)[0]
    return rule.strip()


def _apply_regex(rule: str) -> tuple[str, str | None, str]:
    """把 ``rule##pattern##replacement`` 拆成规则 + 正则。"""
    parts = rule.split("##")
    if len(parts) < 2:
        return rule.strip(), None, ""
    pattern = parts[1]
    replacement = parts[2] if len(parts) > 2 else ""
    replacement = re.sub(r"\$(\d+)", r"\\\1", replacement)
    return parts[0].strip(), pattern, replacement


def _run_regex(values: list[Any], pattern: str | None, replacement: str) -> list[Any]:
    if not pattern:
        return values
    out = []
    for value in values:
        text = value_text(value)
        try:
            out.append(re.sub(pattern, replacement, text))
        except re.error:
            out.append(text)
    return out


def apply_rule(rule: Any, nodes: list[Any], ctx: dict | None = None) -> tuple[list[Any], bool]:
    """执行一条书源规则，返回（结果列表, 是否 HTML）。"""
    ctx = ctx or {}
    if not isinstance(rule, str):
        return [], False
    rule = rule.strip()
    if not rule or is_js_rule(rule):
        return [], False

    for alternative in rule.split("||"):
        if not alternative.strip():
            continue
        values: list[Any] = []
        as_html = False
        for part in alternative.split("&&"):
            part = _split_js(part)
            if not part:
                continue
            part, pattern, replacement = _apply_regex(part)
            if not part:
                continue
            part_values, part_html = _eval_part(part, nodes, ctx)
            part_values = _run_regex(part_values, pattern, replacement)
            values.extend(part_values)
            as_html = as_html or part_html
        if values:
            return _flatten(values), as_html
    return [], False


def _flatten(values: list[Any]) -> list[Any]:
    out: list[Any] = []
    for value in values:
        if isinstance(value, list):
            out.extend(_flatten(value))
        elif value is not None and value != "":
            out.append(value)
    return out


def _eval_part(rule: str, nodes: list[Any], ctx: dict) -> tuple[list[Any], bool]:
    if rule.startswith("@css:"):
        return _eval_css(rule[5:], nodes, ctx)
    if rule.startswith(("@XPath:", "@xpath:")):
        return _eval_xpath(rule.split(":", 1)[1], nodes), False
    if rule.startswith("$"):
        return _eval_jsonpath(rule, nodes), False
    if "{{" in rule and not any(ch in rule.split("{{", 1)[0] for ch in "@.#$"):
        return [_render_template(rule, node, ctx) for node in nodes], False
    if rule.startswith("//") or rule.startswith("/"):
        return _eval_xpath(rule, nodes), False
    return _eval_css(rule, nodes, ctx)


# ---------------------------------------------------------------------------
# 模板
# ---------------------------------------------------------------------------

def _render_template(template: str, node: Any, ctx: dict) -> str:
    def repl(match: re.Match) -> str:
        expr = match.group(1).strip()
        if expr == "key":
            return str(ctx.get("key", ""))
        if expr == "page":
            return str(ctx.get("page", 1))
        if expr.startswith("book."):
            book = ctx.get("book") or {}
            return str(book.get(expr[5:], "") or "")
        if expr.startswith("$"):
            values = _jsonpath_get(node, expr)
            return values_text(values, sep=", ")
        return ""

    return re.sub(r"\{\{(.*?)\}\}", repl, template)


# ---------------------------------------------------------------------------
# JSONPath（够用的子集）
# ---------------------------------------------------------------------------

def _jsonpath_tokens(path: str) -> list[tuple[str, Any]]:
    tokens: list[tuple[str, Any]] = []
    i = 1 if path.startswith("$") else 0
    while i < len(path):
        if path.startswith("..", i):
            i += 2
            m = re.match(r"[^.\[]+", path[i:])
            name = m.group(0) if m else "*"
            if name != "*":
                tokens.append(("rec", name))
                i += len(name)
            else:
                tokens.append(("rec_all", None))
                i += 1
        elif path[i] == ".":
            i += 1
            m = re.match(r"[^.\[]+", path[i:])
            name = m.group(0) if m else "*"
            tokens.append(("field", name))
            i += len(name)
        elif path[i] == "[":
            end = path.find("]", i)
            if end == -1:
                break
            body = path[i + 1:end].strip().strip("'\"")
            if body == "*":
                tokens.append(("wild", None))
            elif body.startswith("?"):
                tokens.append(("filter", body))
            elif ":" in body:
                a, _, b = body.partition(":")
                tokens.append(("slice", (a.strip(), b.strip())))
            else:
                try:
                    tokens.append(("index", int(body)))
                except ValueError:
                    tokens.append(("field", body))
            i = end + 1
        else:
            i += 1
    return tokens


def _jsonpath_get(root: Any, path: str) -> list[Any]:
    current = [root]
    for kind, arg in _jsonpath_tokens(path):
        nxt: list[Any] = []
        for value in current:
            if kind == "field":
                if isinstance(value, dict) and arg in value:
                    nxt.append(value[arg])
                elif isinstance(value, list):
                    for item in value:
                        if isinstance(item, dict) and arg in item:
                            nxt.append(item[arg])
            elif kind == "index":
                if isinstance(value, list) and -len(value) <= arg < len(value):
                    nxt.append(value[arg])
            elif kind == "wild":
                if isinstance(value, list):
                    nxt.extend(value)
                elif isinstance(value, dict):
                    nxt.extend(value.values())
            elif kind == "slice":
                if isinstance(value, list):
                    a, b = arg
                    nxt.extend(value[int(a) if a else None:int(b) if b else None])
            elif kind == "rec":
                nxt.extend(_recursive_values(value, arg))
            elif kind == "rec_all":
                nxt.extend(_recursive_all(value))
        current = nxt
    return current


def _recursive_values(value: Any, key: str) -> list[Any]:
    out: list[Any] = []
    if isinstance(value, dict):
        for k, v in value.items():
            if k == key:
                out.append(v)
            out.extend(_recursive_values(v, key))
    elif isinstance(value, list):
        for item in value:
            out.extend(_recursive_values(item, key))
    return out


def _recursive_all(value: Any) -> list[Any]:
    out: list[Any] = []
    if isinstance(value, dict):
        for v in value.values():
            out.append(v)
            out.extend(_recursive_all(v))
    elif isinstance(value, list):
        for item in value:
            out.append(item)
            out.extend(_recursive_all(item))
    return out


def _eval_jsonpath(rule: str, nodes: list[Any]) -> list[Any]:
    out: list[Any] = []
    for node in nodes:
        if isinstance(node, (dict, list, str, int, float)):
            out.extend(_jsonpath_get(node, rule))
    return out


# ---------------------------------------------------------------------------
# XPath
# ---------------------------------------------------------------------------

def _eval_xpath(rule: str, nodes: list[Any]) -> list[Any]:
    out: list[Any] = []
    for node in nodes:
        root = node
        if _is_bs(node):
            try:
                root = etree.HTML(str(node))
            except etree.ParserError:
                continue
        elif not _is_lxml(node):
            continue
        if root is None:
            continue
        try:
            result = root.xpath(rule)
        except (etree.XPathError, ValueError):
            continue
        out.extend(r for r in result if r is not None)
    return out


# ---------------------------------------------------------------------------
# CSS 简写
# ---------------------------------------------------------------------------

_TAIL_INDEX = re.compile(r"^(.*?)\.(!?-?\d+)(?::(-?\d+))?$")
_TAIL_BARE_EXCLUDE = re.compile(r"^(.*?)!(\d+)$")
_TAIL_BRACKET_SLICE = re.compile(r"^(.*)\[(!?-?\d*):(!?-?\d*)\]$")
_TAIL_BRACKET_INDEX = re.compile(r"^(.*)\[(!?-?\d+)\]$")


def _parse_selector(step: str) -> tuple[str, list[str]]:
    """把 ``class.item.0`` / ``tag.a.0`` / ``a.0`` 拆成选择器和索引标记。"""
    if step.startswith("children["):
        m = re.match(r"children\[(!?-?\d+)\]$", step)
        return "*", [m.group(1)] if m else []
    if step.startswith("text."):
        return step, []

    for prefix, css in (("class.", "."), ("id.", "#"), ("tag.", "")):
        if step.startswith(prefix):
            parts = step[len(prefix):].split(".")
            return css + parts[0], parts[1:]
    return _split_tail_index(step)


def _split_tail_index(selector: str) -> tuple[str, list[str]]:
    tokens: list[str] = []
    while True:
        m = _TAIL_BRACKET_SLICE.match(selector)
        if m and m.group(1).strip():
            selector = m.group(1)
            tokens.insert(0, f"{m.group(2) or ''}:{m.group(3) or ''}")
            continue
        m = _TAIL_BRACKET_INDEX.match(selector)
        if m and m.group(1).strip():
            selector = m.group(1)
            tokens.insert(0, m.group(2))
            continue
        m = _TAIL_INDEX.match(selector)
        if m and m.group(1).strip():
            selector = m.group(1)
            tokens.insert(0, m.group(2) + (f":{m.group(3)}" if m.group(3) else ""))
            continue
        m = _TAIL_BARE_EXCLUDE.match(selector)
        if m and m.group(1).strip():
            selector = m.group(1)
            tokens.insert(0, "!" + m.group(2))
            continue
        break
    return selector, tokens


def _apply_indices(items: list[Any], tokens: list[str]) -> list[Any]:
    for token in tokens:
        token = token.strip()
        if not token:
            continue
        if token.startswith("!"):
            index = int(token[1:])
            if -len(items) <= index < len(items):
                index %= len(items)
                items = items[:index] + items[index + 1:]
        elif ":" in token:
            a, b = token.split(":", 1)
            items = items[int(a) if a else None:int(b) if b else None]
        else:
            index = int(token)
            items = [items[index]] if -len(items) <= index < len(items) else []
    return items


def _select(node: Any, selector: str) -> list[Any]:
    if selector == "*":
        if _is_bs(node):
            return node.find_all(True, recursive=False)
        if _is_lxml(node):
            return list(node)
        return []
    if selector.startswith("text."):
        wanted = selector[5:]
        if _is_bs(node):
            return [el for el in node.find_all(True) if wanted in el.get_text()]
        return []
    if _is_bs(node):
        try:
            return node.select(selector)
        except Exception:
            return []
    if _is_lxml(node):
        try:
            soup = BeautifulSoup(etree.tostring(node, encoding="unicode"), "lxml")
            return soup.select(selector)
        except Exception:
            return []
    return []


def _extract(nodes: list[Any], key: str) -> list[Any]:
    key_lower = key.lower()
    out: list[Any] = []
    for node in nodes:
        if key_lower == "text":
            out.append(node_text(node))
        elif key_lower == "textnodes":
            out.append(node_text(node))
        elif key_lower == "owntext":
            if _is_bs(node):
                out.append("".join(node.find_all(string=True, recursive=False)))
            elif _is_lxml(node):
                out.append(node.text or "")
            else:
                out.append(node_text(node))
        elif key_lower in _HTML_KEYS:
            out.append(node_html(node))
        elif isinstance(node, dict):
            out.append(node.get(key))
        else:
            out.append(node_attr(node, key))
    return [v for v in out if v not in (None, "")]


def _eval_css(rule: str, nodes: list[Any], ctx: dict) -> tuple[list[Any], bool]:
    steps = [step.strip() for step in rule.split("@") if step.strip()]
    if not steps:
        return [], False

    current = nodes
    as_html = False
    for index, step in enumerate(steps):
        key_lower = step.lower()
        if key_lower in _TEXT_KEYS:
            current = _extract(current, step)
            as_html = key_lower in _HTML_KEYS
            continue
        is_attr = key_lower in _ATTRS or (
            index > 0
            and not step.startswith(("class.", "id.", "tag.", "text.", "children["))
            and re.fullmatch(r"[A-Za-z_][\w:-]*", step) is not None
        )
        if is_attr:
            current = _extract(current, step)
            continue
        if (current and all(isinstance(item, dict) for item in current)
                and not step.startswith(("class.", "id.", "tag.", "text.", "children["))):
            current = _extract(current, step)
            continue

        selector, tokens = _parse_selector(step)
        selected: list[Any] = []
        for node in current:
            selected.extend(_apply_indices(_select(node, selector), tokens))
        current = selected
    return current, as_html
