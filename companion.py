"""AI 伴读（小说模式）：增量整理小说角色、人物关系与剧情时间线。

结果以 JSON 形式持久化在 ``<book>_data/companion.<卷序号>.json``（每卷一个文件），
与 book_store.py 生成的 manifest/chapters 并列。分析是增量的：只把「上次已分析之后」的新章节
发给大模型，并在已有结果上合并，避免重复 token 和人物丢失。
"""

import asyncio
import json
import os
from dataclasses import asdict, dataclass, field
from typing import Dict, List, Optional

import deepseek

STATE_FILE_PREFIX = "companion"  # 每卷一个状态文件：companion.<卷序号>.json
MAX_CHARS_PER_STEP = 16000  # 每步（一次 API 调用）最多发送的字符数；超长章会拆成多段

_ROLES = {"protagonist", "supporting", "antagonist", "minor"}


@dataclass
class Character:
    name: str
    role: str = "minor"
    aliases: List[str] = field(default_factory=list)
    description: str = ""


@dataclass
class Relationship:
    source: str
    target: str
    type: str = ""
    description: str = ""


@dataclass
class TimelineEvent:
    character: str = ""
    chapter_index: int = 0
    chapter_title: str = ""
    event: str = ""


@dataclass
class CompanionState:
    version: str = "1.0"
    volume: str = ""            # 卷标题（顶层 TOC 标题）
    volume_index: int = 0       # 卷序号
    volume_start: int = 0       # 该卷在 spine 中的起始下标（含）
    volume_end: int = 0         # 该卷在 spine 中的结束下标（含）
    analyzed_through: int = -1  # 已「完整」消费到的最后一个 spine 下标
    next_offset: int = 0        # 下一章（analyzed_through+1）已消费的字符数；0 表示未开始
    characters: List[Character] = field(default_factory=list)
    relationships: List[Relationship] = field(default_factory=list)
    timeline: List[TimelineEvent] = field(default_factory=list)
    # 按章记录「有歧义的称谓/头衔」指向哪个角色，如 {"12": {"教父": "迈克尔·柯里昂"}}。
    # 同一个「教父」在不同章可能指不同人，全局别名映射无法表达这种差异。
    chapter_aliases: Dict[int, Dict[str, str]] = field(default_factory=dict)


@dataclass
class Volume:
    index: int
    title: str
    start: int  # 该卷在 spine 中的起始下标（含）
    end: int    # 该卷在 spine 中的结束下标（含）


# --- 持久化（每卷一个文件） ---

def _state_path(book_dir: str, volume_index: int) -> str:
    return os.path.join(book_dir, f"{STATE_FILE_PREFIX}.{volume_index}.json")


def _normalize_chapter_aliases(raw) -> Dict[int, Dict[str, str]]:
    """把 JSON 里的章序号（字符串键）规范成 int，并丢弃空值/非法项。"""
    out: Dict[int, Dict[str, str]] = {}
    if not isinstance(raw, dict):
        return out
    for chapter, mapping in raw.items():
        try:
            idx = int(chapter)
        except (TypeError, ValueError):
            continue
        if not isinstance(mapping, dict):
            continue
        clean = {}
        for alias, name in mapping.items():
            a, n = str(alias or "").strip(), str(name or "").strip()
            if a and n:
                clean[a] = n
        if clean:
            out[idx] = clean
    return out


def _state_from_raw(raw: dict) -> CompanionState:
    return CompanionState(
        version=raw.get("version", "1.0"),
        volume=raw.get("volume", ""),
        volume_index=int(raw.get("volume_index", 0)),
        volume_start=int(raw.get("volume_start", 0)),
        volume_end=int(raw.get("volume_end", 0)),
        analyzed_through=int(raw.get("analyzed_through", -1)),
        next_offset=int(raw.get("next_offset", 0)),
        characters=[Character(**c) for c in raw.get("characters", [])],
        relationships=[Relationship(**r) for r in raw.get("relationships", [])],
        timeline=[TimelineEvent(**t) for t in raw.get("timeline", [])],
        chapter_aliases=_normalize_chapter_aliases(raw.get("chapter_aliases", {})),
    )


def load_state(book_dir: str, volume_index: int = 0) -> Optional[CompanionState]:
    path = _state_path(book_dir, volume_index)
    if not os.path.exists(path):
        return None
    try:
        with open(path, "r", encoding="utf-8") as f:
            return _state_from_raw(json.load(f))
    except Exception:
        return None


def save_state(book_dir: str, volume_index: int, state: CompanionState) -> None:
    path = _state_path(book_dir, volume_index)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(asdict(state), f, ensure_ascii=False, indent=2)
    os.replace(tmp, path)


def to_dict(state: Optional[CompanionState]) -> Optional[dict]:
    return asdict(state) if state else None


# --- 卷（volume）划分：把三部曲等合集按顶层 TOC 拆成独立分析单元 ---

def _first_spine_idx(entry, href_to_idx: Dict[str, int]) -> Optional[int]:
    """返回该 TOC 条目（含子项）在 spine 里第一次出现的下标；找不到返回 None。"""
    idx = href_to_idx.get(entry.file_href)
    if idx is not None:
        return idx
    for child in entry.children:
        idx = _first_spine_idx(child, href_to_idx)
        if idx is not None:
            return idx
    return None


def get_volumes(book) -> List[Volume]:
    """按顶层 TOC 条目把书拆成若干卷（三部曲 = 3 卷），每卷对应一段连续的 spine 下标。"""
    href_to_idx: Dict[str, int] = {}
    for i, ch in enumerate(book.spine):
        href_to_idx.setdefault(ch.href, i)

    starts = []
    for e in book.toc:
        idx = _first_spine_idx(e, href_to_idx)
        if idx is not None:
            starts.append((idx, e.title))
    starts.sort()

    n = len(book.spine)
    if not starts:
        return [Volume(0, book.metadata.title or "全书", 0, n - 1)]

    # 顶层条目通常不覆盖开头（前面是扉页/版权页），把它们并入第一卷
    starts[0] = (0, starts[0][1])

    volumes = []
    for i, (idx, title) in enumerate(starts):
        end = (starts[i + 1][0] - 1) if i + 1 < len(starts) else (n - 1)
        volumes.append(Volume(i, title, idx, end))
    return volumes


def volume_of(book, chapter_index: int) -> Volume:
    vols = get_volumes(book)
    for v in vols:
        if v.start <= chapter_index <= v.end:
            return v
    return vols[0] if chapter_index < vols[0].start else vols[-1]


def new_state_for_volume(vol: Volume) -> CompanionState:
    return CompanionState(
        volume=vol.title,
        volume_index=vol.index,
        volume_start=vol.start,
        volume_end=vol.end,
        analyzed_through=vol.start - 1,
        next_offset=0,
    )


# --- 合并 ---

def _normalize_role(role) -> str:
    r = (role or "minor").strip().lower()
    if r in _ROLES:
        return r
    mapping = {
        "主角": "protagonist", "主人公": "protagonist", "main": "protagonist", "hero": "protagonist",
        "配角": "supporting", "support": "supporting",
        "反派": "antagonist", "villain": "antagonist", "敌人": "antagonist",
        "次要": "minor", "其他": "minor", "other": "minor",
    }
    return mapping.get(r, "minor")


def _clean(s) -> str:
    return (s or "").strip()


def merge_states(existing: CompanionState, incoming: dict) -> CompanionState:
    """把模型返回的 JSON 合并进已有状态：角色按 name 覆盖（缺省字段沿用旧值），
    关系按「角色对」整体替换为当前状态（不保留已结束的旧关系），时间线去重追加。"""
    merged = CompanionState(
        version=existing.version,
        volume=existing.volume,
        volume_index=existing.volume_index,
        volume_start=existing.volume_start,
        volume_end=existing.volume_end,
        analyzed_through=existing.analyzed_through,
        next_offset=existing.next_offset,
        characters=list(existing.characters),
        relationships=list(existing.relationships),
        timeline=list(existing.timeline),
        chapter_aliases={ch: dict(m) for ch, m in existing.chapter_aliases.items()},
    )

    by_name: Dict[str, Character] = {c.name: c for c in existing.characters}
    for raw in incoming.get("characters", []):
        name = _clean(raw.get("name"))
        if not name:
            continue
        old = by_name.get(name)
        # 增量输出可能只带简介或定位：缺失的字段沿用旧值，避免把已知信息清空
        role = _normalize_role(raw.get("role")) if _clean(raw.get("role")) else (old.role if old else "minor")
        description = _clean(raw.get("description")) or (old.description if old else "")
        aliases = [_clean(a) for a in raw.get("aliases", []) if _clean(a)]
        if old:
            aliases = old.aliases + aliases
        c = Character(
            name=name,
            role=role,
            aliases=list(dict.fromkeys(aliases)),
            description=description,
        )
        by_name[name] = c
    merged.characters = list(by_name.values())

    # 按章记录歧义称谓的指向：同一章同一称谓以最新分析为准，其它称谓保留，
    # 这样超长章分多段分析时不会互相覆盖；指向不存在的角色则丢弃。
    known = set(by_name)
    for chapter, mapping in _normalize_chapter_aliases(incoming.get("chapter_aliases", {})).items():
        target = merged.chapter_aliases.setdefault(chapter, {})
        for alias, name in mapping.items():
            if name in known:
                target[alias] = name
        if not target:
            merged.chapter_aliases.pop(chapter, None)

    # 关系表示「当前状态」：模型一旦输出某对角色（不分 source/target 方向）的新关系，
    # 就用它替换这对角色此前的全部旧关系，避免「敌人」和「盟友」并存。
    def _pair(a: str, b: str) -> frozenset:
        return frozenset((a, b))

    incoming_rels: List[Relationship] = []
    touched_pairs: set = set()
    seen: set = set()
    for raw in incoming.get("relationships", []):
        src, dst = _clean(raw.get("source")), _clean(raw.get("target"))
        if not src or not dst or src == dst:
            continue
        rel = Relationship(src, dst, _clean(raw.get("type")), _clean(raw.get("description")))
        key = (src, dst, rel.type, rel.description)
        if key in seen:
            continue
        seen.add(key)
        incoming_rels.append(rel)
        touched_pairs.add(_pair(src, dst))
    merged.relationships = [
        r for r in existing.relationships
        if _pair(r.source, r.target) not in touched_pairs
    ] + incoming_rels

    tl_keys: Dict[tuple, TimelineEvent] = {(t.character, t.chapter_index, t.event): t for t in existing.timeline}
    for raw in incoming.get("timeline", []):
        t = TimelineEvent(
            character=_clean(raw.get("character")),
            chapter_index=int(raw.get("chapter_index", 0) or 0),
            chapter_title=_clean(raw.get("chapter_title")),
            event=_clean(raw.get("event")),
        )
        if t.event:
            tl_keys[(t.character, t.chapter_index, t.event)] = t
    merged.timeline = list(tl_keys.values())
    merged.timeline.sort(key=lambda t: (t.chapter_index, t.character))

    return merged


# --- 提示词 ---

SYSTEM_PROMPT = """你是一名中文小说阅读助手。你的任务是根据用户提供的小说章节内容，增量整理小说的人物、人物关系和剧情时间线。

规则：
1. 只基于提供的文本，不要编造文本中不存在的内容。若某章标注了「第 X/Y 段」，说明该章被拆成多段发送，你看到的只是其中一段，只基于该段内容提取，不要臆测未出现的部分。
2. 人物：提取所有出现的有名字的角色（不要提取代词"他/她"或无名角色）。给出标准名（最常用称呼）、别名列表、角色定位、一句话简介。角色定位（role）可以随剧情修正：若之前标为主角的人物后来发现只是着墨较多的配角，重新输出该角色并把 role 改为 supporting（或 antagonist/minor）；反之若有配角逐渐成为真正的主角，也改为 protagonist；主角重心转移到新人物时，同时修正旧主角的定位。真正的全书主角通常只有 1 个（多主线的书最多 2 个），不要因为某个人物一段时间内戏份集中就长期标成主角。
3. 关系：source/target 用人物标准名，type 用简短关系类型（父子、母子、师徒、朋友、恋人、敌人、同事、上下级、仇人、主仆等），description 用一句话说明「当前」的关系状态。关系有变化时只输出当前的关系（程序会替换这对角色之前的旧关系）。不要为同一段关系输出多个并列的 type（如「父子」「父子与保护者」「父子与继承者」只保留最贴切的一个，其余细节写进 description）；只有确实同时成立的多重关系（如既是亲戚又是上下级）才分开列出。
4. 时间线：按章节顺序记录每个角色的关键事件，character 必须是该角色的标准名（不要输出 character 为空字符串的全局剧情事件，也不要为同一事件重复输出多个角色条目，选择最相关的角色）。chapter_index 用给到的章节序号（整数），chapter_title 用给到的章节标题。
5. 增量：你会看到「当前已有的人物/关系/时间线」和「新增章节内容」。只输出「新增」或「需要修正」的条目，已有且没有变化的角色、关系、时间线不要重复输出——程序会自动与已有数据合并。若同一角色有新信息（含定位变化），输出该角色以覆盖旧简介/定位；若两人的关系发生变化（如敌人→盟友、师徒→决裂），直接输出变化后的新关系即可，程序会用这对角色的新关系替换其此前记录的所有旧关系（不必再输出旧关系）。
6. 别名与称谓：像「国王」「教父」「老板」「医生」「先生」「父亲」「老大」这类泛称/头衔，同一章里都可能指不同角色，读者能根据上下文分辨，因此不要放进 aliases（正文不会把它们当作可点击的角色名）；描述人物和事件时直接使用角色标准名。只有稳定的昵称、代号、简称才放进 aliases。若某个真正的别名（非泛称）在不同章节指不同角色，可按章记录 chapter_aliases（章序号 → {别名: 角色标准名}）；泛称不必记录，角色标准名必须出现在 characters 中。
7. 只输出一个 JSON 对象，不要输出任何其它文字、解释或 markdown 代码块。JSON 顶层结构必须严格为：
{"characters":[{"name":"标准名","role":"protagonist|supporting|antagonist|minor","aliases":["别名"],"description":"一句话简介"}],"relationships":[{"source":"A","target":"B","type":"关系类型","description":"一句话说明"}],"timeline":[{"character":"角色标准名","chapter_index":0,"chapter_title":"章节标题","event":"事件简述"}],"chapter_aliases":{"12":{"小丑":"角色标准名"}}}
"""


def build_user_prompt(state: CompanionState, segments: List[tuple], volume_title: str = "") -> str:
    parts = []
    if volume_title:
        parts.append(f"【当前卷】{volume_title}（只分析本卷内容，不要与其它卷的人物混淆）")
    parts.append("【当前已有的人物/关系/时间线】")
    parts.append(json.dumps({
        "characters": [asdict(c) for c in state.characters],
        "relationships": [asdict(r) for r in state.relationships],
        "timeline": [asdict(t) for t in state.timeline],
        "chapter_aliases": {str(ch): m for ch, m in state.chapter_aliases.items()},
    }, ensure_ascii=False))
    parts.append("")
    parts.append("【新增章节内容】")
    for idx, title, text, part, parts_total in segments:
        if parts_total > 1:
            parts.append(f"\n章节 {idx}（标题：{title}，第 {part}/{parts_total} 段）：\n{text}")
        else:
            parts.append(f"\n章节 {idx}（标题：{title}）：\n{text}")
    parts.append("")
    parts.append("请只输出新增或需要修正的条目（不要重复已有且无变化的内容），输出严格 JSON。")
    return "\n".join(parts)


# --- 增量分析 ---

def _is_skippable(text: str) -> bool:
    """空文本 / 目录页 / 版权（CIP）页，不参与 AI 分析。"""
    t = (text or "").strip()
    if not t:
        return True
    head = t[:30].lstrip().lower()
    if head.startswith("目录") or head.startswith("目 录"):
        return True
    if head.startswith("contents") or head.startswith("table of contents"):
        return True
    if "在版编目" in t[:200]:
        return True
    return False


def _spine_titles(book) -> Dict[int, str]:
    """用 TOC 的章标题覆盖 spine 里通用的 "Section N" 标题。

    TOC 是一棵树：父节点（如"教父""第一部"）常指向其下第一章所在的文件，叶子
    才是真正的章标题。按深度优先遍历，同一文件「后出现的（更具体的）标题覆盖
    先出现的」，即可得到每个 spine 文件最具体的章名（如"第一章"）。
    """
    by_href: Dict[str, str] = {}

    def walk(entries) -> None:
        for e in entries:
            if e.file_href:
                by_href[e.file_href] = e.title
            walk(e.children)

    walk(book.toc)
    return {i: by_href.get(ch.href, ch.title) for i, ch in enumerate(book.spine)}


def _collect_segments(book, titles: Dict[int, str], start_idx: int, target: int, start_offset: int):
    """从 (start_idx, start_offset) 起收集下一步要发送的分段。

    返回 (segments, end_idx, end_offset)：
    - segments: [(index, title, text, part, parts), ...]，part/parts 仅当该章被拆成
      多段时有效，否则为 0。
    - end_idx / end_offset：消费后的位置。end_idx 是「下一个要处理的 spine 下标」，
      end_offset 是该章内已消费的字符数（整章消费完后为 0）。

    规则：小章整章发送、可多章合并到 MAX_CHARS_PER_STEP；超长章按
    MAX_CHARS_PER_STEP 拆成多段、每步只发其中一段，避免截断丢内容。
    """
    segments: List[tuple] = []
    total = 0
    idx = start_idx
    offset = start_offset

    while idx <= target:
        ch = book.spine[idx]
        text = (book.chapter_text(idx) or "").strip()
        if _is_skippable(text):
            idx += 1
            offset = 0
            continue

        parts = max(1, (len(text) + MAX_CHARS_PER_STEP - 1) // MAX_CHARS_PER_STEP)
        title = titles.get(idx, ch.title)
        if parts > 1:
            # 超长章：本步只发其中一个分段，不再合并后续章
            piece = text[offset:offset + MAX_CHARS_PER_STEP]
            part = offset // MAX_CHARS_PER_STEP + 1
            segments.append((idx, title, piece, part, parts))
            offset += len(piece)
            total = MAX_CHARS_PER_STEP
            if offset >= len(text):
                idx += 1
                offset = 0
            break
        else:
            # 整章：能装进本步就装，装不下留到下一步
            if segments and total + len(text) > MAX_CHARS_PER_STEP:
                break
            segments.append((idx, title, text, 0, 0))
            total += len(text)
            idx += 1
            offset = 0

    return segments, idx, offset


async def analyze_step(book, book_dir: str, state: CompanionState, api_key: str, target: int) -> CompanionState:
    """分析「下一小步」：跳过空文本/目录/版权页，最多发送 MAX_CHARS_PER_STEP 字。

    只分析当前卷（target 会被夹到 state.volume_end 之内）；超长章拆成多段、分多步
    发送（进度由 next_offset 记录）；每步合并结果并保存。调用方在每一步之间自行
    sleep，即可实现「慢分析」——从本卷开头逐步向前读，慢慢追赶用户的阅读进度。
    """
    target = min(target, state.volume_end, len(book.spine) - 1)
    start_idx = state.analyzed_through + 1
    if start_idx > target or start_idx >= len(book.spine):
        return state

    titles = _spine_titles(book)
    segments, end_idx, end_offset = _collect_segments(book, titles, start_idx, target, state.next_offset)

    if segments:
        messages = [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": build_user_prompt(state, segments, state.volume)},
        ]
        incoming = await asyncio.to_thread(deepseek.chat_json, messages, api_key)
        state = merge_states(state, incoming)

    state.analyzed_through = end_idx - 1
    state.next_offset = end_offset
    save_state(book_dir, state.volume_index, state)
    return state
