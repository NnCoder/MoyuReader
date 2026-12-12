"""
Parses a plain-text book (.txt) into the same structure as an EPUB.

The web reader only knows about `Book` / `ChapterContent` / `TOCEntry`, so a
TXT file is split into chapters here and then flows through the exact same
storage/serving pipeline. Encoding detection is stdlib-only: BOM, UTF-8, then
GB18030 vs BIG5 (and BOM-less UTF-16) scored by common Chinese characters.
"""

import os
import re
import shutil
from dataclasses import dataclass, field
from datetime import datetime
from html import escape
from typing import List, NamedTuple, Optional, Sequence, Tuple

from reader3 import Book, BookMetadata, ChapterContent, TOCEntry

# 没有章节标题时的兜底切分长度（字符数）
MAX_CHUNK_CHARS = 15_000

_BOMS = (
    (b"\xef\xbb\xbf", "utf-8-sig"),
    (b"\xff\xfe\x00\x00", "utf-32"),
    (b"\x00\x00\xfe\xff", "utf-32"),
    (b"\xff\xfe", "utf-16"),
    (b"\xfe\xff", "utf-16"),
)

# 常用汉字（简 + 繁）与中文标点，用于在 GB18030 / BIG5 之间打分。
# 正确的解码结果会命中大量常用字，错误解码大多落在生僻字或私用区。
_FREQUENT = set(
    "的一是不了在人有我他这个们中来上大为和国地到以说时要就出会可也你对生能而子那得于着下自之年过发后作里用道行所然家种事成方多经么去法学如都同现当没动面起看定天分还进好小部其些主样理心她本前开但因只从想实日军者意无力它与长把机十民第公此已工使情明性知全三又关点正业外将两高间由问很最重并物手应战向头文体政美相见被利什二等产或新己制身果加西斯月话合回特代内信表化老给世位次度门任常先海通教儿原东声提立及比员解水名真论处走义各入几口认条平系气题活尔更别打女变四神总何电数安少报才结反受目太量再感建务做接必场件计管期市直德资命山金指克许统区保至队形社便空决治展马科司五基眼书非则听白却界达光放强即像难且权思王象完设式色路记南品住告类求据程北边死张该交规万取拉格望觉术领共确传师观清今切院让识候带导争运笑飞风步改收根干造言联持组每济车亲极林服快办议往元英士证近失转夫令准布始怎呢存未远叫台单影具罗字爱击流备兵连调深商算质团集百需价花党华城石级整府离况亚请技际约示复病息究线似官火断精满支视消越器容照须九增研写称企八功吗包片史委乎查轻易早曾除农找装广显吧阿李标谈吃图念六引历首医局突专费号尽另周较注语仅考落青随选列武红响虽推势参希古众构房半节土投某案黑维革划敌致陈律足态护七兴派孩验责营星够章音跟志底站严巴例防族供效续施留讲型料终答紧黄绝奇察母京段依批群项故按河米围江织害斗双境客纪采举杀攻父苏密低朝友诉止细愿千值仍男钱破网热助倒育属坐帝限船脸职速刻乐否刚威毛状率甚独球般普怕弹校苦创假久错承印晚兰试股拿脑预谁益阳若哪微尼继送急血惊伤素药适波夜省初喜卫源食险待述陆习置居劳财环排福纳欢雷警获模充负云停木游龙树疑层冷洲冲射略范竟句室异激汉村哈策演简卡罪判担州静退既衣您宗积余痛检差富灵协角占配征修皮挥胜降阶审沉坚善妈刘读啊超免压银买皇养伊怀执副乱抗犯追帮宣佛岁航优怪香著田铁控税左右份穿艺背阵草脚概恶块顿敢守酒岛托央户烈洋哥索胡款靠评版宝座释景顾弟登货互付伯慢欧换闻危忙核暗姐介坏讨丽良序升监临亮露永呼味野架域沙掉括舰鱼杂误湾吉减编楚肯测败屋跑梦散温困剑渐封救贵枪缺楼县尚毫移娘朋画班智亦耳恩短掌恐遗固席松秘谢鲁遇康虑幸均销钟诗藏赶剧票损忽巨炮旧端探湖录叶春乡附吸予礼港雨呀板庭妇归睛饭额含顺输摇招婚脱补谓督毒油疗旅泽材灭逐莫笔亡鲜词圣择寻厂睡博勒烟授诺伦岸奥唐卖俄炸载洛健堂旁宫喝借君禁阴园谋宋避抓荣姑孙逃牙束跳顶玉镇雪午练迫爷篇肉嘴馆遍凡础洞卷坦牛宁纸诸训私庄祖丝翻暴森塔默握戏隐熟骨访弱蒙歌店鬼软典欲萨伙遭盘爸扩盖弄雄稳忘亿刺拥徒姆杨齐赛趣曲刀床迎冰虚玩析窗醒妻透购替塞努休虎扬途侵刑绿兄迅套贸毕唯谷轮库迹尤竞街促延震弃甲伟麻川申缓潜闪售灯针哲络抵朱埃抱鼓植纯夏忍页杰筑折郑贝尊吴秀混臣雅振染盛怒舞圆搞狂措姓残秋培迷诚宽宇猛摆梅毁伸摩盟末乃悲拍丁赵硬麦蒋操耶阻订彩抽赞魔纷沿喊违妹浪汇币丰蓝殊献桌啦瓦莱援译夺汽烧距裁偏符勇触课敬哭懂墙袭召罚侠厅拜巧侧韩冒债曼融惯享戴童犹乘挂奖绍厚纵障讯涉彻刊丈爆乌役描洗玛患妙镜唱烦签仙彼弗症仿倾牌陷鸟轰咱菜闭奋庆撤泪茶疾缘播朗杜奶季丹狗尾仪偷奔珠虫驻孔宜艾桥淡翼恨繁寒伴叹旦愈潮粮缩罢聚径恰挑袋灰捕徐珍幕映裂泰隔启尖忠累炎暂估泛荒偿横拒瑞忆孤鼻闹羊呆厉衡胞零穷舍码赫婆魂灾洪腿胆津俗辩胸晓劲贫仁偶辑邦恢赖圈摸仰润堆碰艇稍迟辆废净凶署壁御奉旋冬矿抬蛋晨伏吹鸡倍糊秦盾杯租骑乏隆诊奴摄丧污渡旗甘耐凭扎抢绪粗肩梁幻菲皆碎宙叔岩荡综爬荷悉蒂返井壮薄悄扫敏碍殖详迪矛霍允幅撒剩凯颗骂赏液番箱贴漫酸郎腰舒眉忧浮辛恋餐吓挺励辞艘键伍峰尺昨黎辈贯侦滑券崇扰宪绕趋慈乔阅汗枝拖墨胁插箭腊粉泥氏彭拔骗凤慧媒佩愤扑龄驱惜豪掩兼跃尸肃帕驶堡届欣惠册储飘桑闲惨洁踪勃宾频仇磨递邪撞拟滚奏巡颜剂绩贡疯坡瞧截燃焦殿伪柳锁逼颇昏劝呈搜勤戒驾漂饮曹朵仔柔俩孟腐幼践籍牧凉牲佳娜浓芳稿竹腹跌逻垂遵脉貌柏狱猜怜惑陶兽帐饰贷昌叙躺钢沟寄扶铺邓寿惧询汤盗肥尝匆辉奈扣廷澳嘛董迁凝慰厌泪"
    "這個們說時為國會對過發後裡麼學現當沒動還進樣開從實與長機關點業將兩間問並應戰頭體見產員論處條氣題爾電數報結務場計資統區隊馬書則聽卻達強難權設記邊張該規萬覺術傳師觀讓識帶導爭運飛風幹辦議證轉準單羅愛擊備連調質團價黨華級離況亞請際約復線斷滿視須寫稱嗎裝廣顯歷醫專費號盡較語僅隨選紅響雖勢參眾構節態護興驗責夠嚴續講終緊黃絕織鬥雙紀採舉殺蘇訴細願錢網熱屬臉職樂剛狀獨彈創錯蘭腦預誰陽繼驚傷藥適衛險陸習勞財環納歡獲負雲遊龍衝範異漢簡擔靜積餘檢靈協佔徵揮勝階審堅媽劉讀壓銀買養懷執亂幫歲優鐵稅藝腳惡塊頓島戶歐換聞壞麗監臨艦魚雜誤灣編測敗夢溫劍漸貴槍樓縣畫遺謝魯慮銷鐘詩藏趕劇損舊錄葉鄉禮婦歸飯額輸搖脫補謂療澤滅筆鮮詞聖擇尋廠煙諾倫賣載洛宮陰謀榮孫頂鎮練爺館礎諸訓莊絲戲隱薩夥盤擴蓋穩億擁楊齊賽跡競棄偉傑築鄭貝吳殘誠寬擺毀趙麥蔣訂贊魔匯藍獻譯燒俠韓債慣戴猶獎紹縱訊徹烏瑪鏡煩簽傾鳥轟奮慶淚緣盧膽辯曉勁貧輯賴潤遲輛淨兇礦雞騎診攝喪憑搶緒綜蕩詳霍凱顆罵賞貼戀嚇勵辭鍵輩貫偵擾憲繞趨喬閱脅臘鳳慧憤撲齡驅躍屍肅駛屆惠冊儲飄閒潔蹤勃賓頻遞擬滾顏績貢瘋偽鎖頗勸駕飲倆孟腐踐籍涼濃芳邏脈獄憐陶獸帳貸敘鋼溝鄧壽懼詢盜嘗輝遷凝厭淚"
)
_CJK_PUNCT = set("，。！？；：、“”‘’（）《》〈〉…—·「」『』【】")


# --- 编码识别 ---

def _decode_score(text: str) -> float:
    sample = text[:200_000]
    if not sample:
        return -1.0
    hits = 0
    bad = 0
    for ch in sample:
        if ch in _FREQUENT or ch in _CJK_PUNCT:
            hits += 1
        elif ch == "�" or (ord(ch) < 32 and ch not in "\n\r\t"):
            bad += 1
    return hits / len(sample) * 1000.0 - bad * 20.0


def decode_text(data: bytes) -> Tuple[str, str]:
    """Return (text, encoding). Raises ValueError with a user-facing message."""
    if not data:
        raise ValueError("文件是空的")

    for bom, enc in _BOMS:
        if data.startswith(bom):
            try:
                return data.decode(enc), enc
            except UnicodeDecodeError:
                break

    try:
        return data.decode("utf-8"), "utf-8"
    except UnicodeDecodeError:
        pass

    sample = data[:200_000]
    candidates = ["gb18030", "big5hkscs"]
    if b"\x00" in sample:  # 无 BOM 的 UTF-16 通常夹着 NUL
        candidates += ["utf-16-le", "utf-16-be"]

    best = None
    for enc in candidates:
        try:
            text = data.decode(enc)
        except (UnicodeDecodeError, LookupError):
            continue
        score = _decode_score(text)
        if best is None or score > best[0]:
            best = (score, enc, text)

    if best is None:
        raise ValueError("无法识别文本编码（已尝试 UTF-8 / GB18030 / BIG5 / UTF-16）")
    return best[2], best[1]


# --- 章节标题识别 ---

_CN_NUM = r"[0-9零〇一二三四五六七八九十百千万两]+"
_CN_HEADING = re.compile(
    rf"^(?:正文\s*)?第\s*{_CN_NUM}\s*(?P<unit>[章回节话卷部篇集])"
    rf"(?P<sep>\s*[：:、.．·\-—]?\s*)(?P<rest>.{{0,36}})$"
)
_CN_SPECIAL = re.compile(
    r"^(?:楔子|序章|序言|引言|引子|前言|后记|尾声|终章|大结局|番外(?:篇)?|正文)"
    r"(?:\s*[：:·\-—]?\s*.{0,24})?$"
)
_EN_HEADING = re.compile(
    r"^(?P<word>chapter|part|book|prologue|epilogue|interlude)\b(?P<rest>.{0,56})$",
    re.IGNORECASE,
)
_EN_NUMBER = re.compile(
    r"^(?:\d+|[IVXLCDM]+\.?|one|two|three|four|five|six|seven|eight|nine|ten|"
    r"eleven|twelve|first|second|third)\b",
    re.IGNORECASE,
)
# 以这些字开头时，多半是正文句子而不是标题
_NOT_TITLE_START = set("的是中里内有在讲说写也就都又还很可不没被让把将时之")


class _Heading(NamedTuple):
    title: str
    level: str  # "volume" | "chapter"


def _detect_heading(line: str) -> Optional[_Heading]:
    s = line.strip()
    if not s or len(s) > 72:
        return None

    if len(s) <= 50:
        m = _CN_HEADING.fullmatch(s)
        if m:
            unit = m.group("unit")
            rest = (m.group("rest") or "").strip()
            if rest:
                if rest[0] in _NOT_TITLE_START:
                    return None
                if unit == "节" and not (m.group("sep") or ""):
                    return None
            if s.endswith(("。", "，", "；")):
                return None
            title = re.sub(r"^正文\s*", "", s) or s
            return _Heading(title, "volume" if unit in "卷部篇" else "chapter")

        if _CN_SPECIAL.fullmatch(s):
            return _Heading(s, "chapter")

    m = _EN_HEADING.fullmatch(s)
    if m:
        word = m.group("word").lower()
        rest = (m.group("rest") or "").strip()
        if word in {"chapter", "part", "book"} and rest:
            if not (_EN_NUMBER.match(rest) or rest[0].isupper() or rest[0] in ":.-—"):
                return None
        return _Heading(s, "volume" if word in {"part", "book"} else "chapter")

    return None


# --- 段落与内容 ---

def _paragraphs(text: str) -> List[str]:
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    lines = text.split("\n")
    nonempty = [ln.strip() for ln in lines if ln.strip()]
    if not nonempty:
        return []

    cjk = sum(1 for ch in text if "一" <= ch <= "鿿")
    blank = sum(1 for ln in lines if not ln.strip())
    avg_len = sum(len(ln) for ln in nonempty) / len(nonempty)
    hard_wrapped = (
        cjk / max(1, len(text)) < 0.2
        and avg_len < 95
        and blank < len(lines) * 0.35
    )
    if hard_wrapped:
        paragraphs = []
        for block in re.split(r"\n[ \t]*\n", text):
            joined = " ".join(ln.strip() for ln in block.splitlines() if ln.strip())
            if joined:
                paragraphs.append(joined)
        return paragraphs
    return nonempty


def _split_long(text: str, limit: int) -> List[str]:
    if len(text) <= limit:
        return [text]
    pieces = []
    start = 0
    while len(text) - start > limit:
        window = text[start:start + limit]
        cut = max(window.rfind(ch) for ch in "。！？!?；;…")
        cut = cut + 1 if cut > limit // 2 else limit
        pieces.append(text[start:start + cut].strip())
        start += cut
    rest = text[start:].strip()
    if rest:
        pieces.append(rest)
    return [p for p in pieces if p]


@dataclass
class _Section:
    title: str
    level: str
    heading: str = ""
    lines: List[str] = field(default_factory=list)
    preface: bool = False


def _has_body(section: _Section) -> bool:
    return any(line.strip() for line in section.lines)


def _split_sections(text: str) -> List[_Section]:
    sections: List[_Section] = []
    preface: List[str] = []
    current: Optional[_Section] = None

    for raw in text.splitlines():
        heading = _detect_heading(raw)
        if heading:
            current = _Section(title=heading.title, level=heading.level, heading=heading.title)
            sections.append(current)
        elif current is None:
            preface.append(raw)
        else:
            current.lines.append(raw)

    if any(line.strip() for line in preface):
        sections.insert(0, _Section(title="前言", level="chapter", lines=preface, preface=True))
    return sections


def _drop_duplicate_empty_sections(sections: List[_Section]) -> List[_Section]:
    """文件开头的目录清单只有标题；同名标题后面再次出现时，丢掉前面那份。"""
    last_index = {s.title: i for i, s in enumerate(sections)}
    return [
        s for i, s in enumerate(sections)
        if _has_body(s) or last_index[s.title] == i
    ]


def _drop_bare_toc_preface(sections: List[_Section]) -> List[_Section]:
    """单独的「目录」二字不单独成章。"""
    if not sections or not sections[0].preface:
        return sections
    text = "".join(sections[0].lines).strip().replace(" ", "").lower()
    if text in {"目录", "目錄", "contents"}:
        return sections[1:]
    return sections


def _fallback_sections(text: str) -> List[_Section]:
    """没有可用章节标题时，按约 1.5 万字一节切分。"""
    paragraphs = _paragraphs(text)
    pieces: List[str] = []
    for paragraph in paragraphs:
        pieces.extend(_split_long(paragraph, MAX_CHUNK_CHARS))

    chunks: List[List[str]] = []
    buf: List[str] = []
    size = 0
    for piece in pieces:
        if buf and size + len(piece) + 2 > MAX_CHUNK_CHARS:
            chunks.append(buf)
            buf, size = [], 0
        buf.append(piece)
        size += len(piece) + 2
    if buf:
        chunks.append(buf)

    return [
        _Section(title=f"第 {i} 节", level="chapter", lines=list(chunk))
        for i, chunk in enumerate(chunks, 1)
    ]


def _section_content(section: _Section) -> Tuple[str, str]:
    paragraphs = _paragraphs("\n".join(section.lines))
    html_parts = []
    if section.heading:
        html_parts.append(f"<h2>{escape(section.heading)}</h2>")
    html_parts.extend(f"<p>{escape(p)}</p>" for p in paragraphs)
    if not html_parts:
        html_parts.append("<p></p>")

    plain_parts = ([section.heading] if section.heading else []) + paragraphs
    return "\n".join(html_parts), "\n\n".join(plain_parts).strip()


# --- 元数据 ---

def _split_authors(value: str) -> List[str]:
    value = re.sub(r"\s*(?:编著|編著|著|译|譯)\s*$", "", value.strip())
    return [
        part.strip().strip("《》")
        for part in re.split(r"[、,，/]", value)
        if part.strip()
    ][:5]


def _extract_metadata(text: str, source_name: str) -> Tuple[str, List[str]]:
    stem = os.path.splitext(os.path.basename(source_name))[0].strip()
    title = stem or "未命名"
    authors: List[str] = []

    scanned = 0
    for raw in text.splitlines()[:200]:
        line = raw.strip()
        if not line:
            continue
        if _detect_heading(line):
            break
        scanned += 1
        if scanned > 40:
            break

        m = re.match(r"^(?:书名|標題|标题|作品名)\s*[：:]\s*(.+)$", line)
        if m and title == stem:
            title = m.group(1).strip()[:200] or title
        m = re.match(r"^(?:作者|著者)\s*[：:]\s*(.+)$", line)
        if m and not authors:
            authors = _split_authors(m.group(1))

    return title, authors


# --- 组装 Book ---

def _toc_entry(section: _Section, href: str) -> TOCEntry:
    return TOCEntry(title=section.title, href=href, file_href=href, anchor="")


def _resolve_href(hrefs: Sequence[Optional[str]], index: int) -> str:
    if hrefs[index]:
        return hrefs[index]  # type: ignore[return-value]
    for i in range(index + 1, len(hrefs)):
        if hrefs[i]:
            return hrefs[i]  # type: ignore[return-value]
    for i in range(index - 1, -1, -1):
        if hrefs[i]:
            return hrefs[i]  # type: ignore[return-value]
    return ""


def _merge_duplicate_volumes(entries: List[TOCEntry]) -> List[TOCEntry]:
    """文件开头的目录清单可能把卷名也列一遍，按「卷名 + 首个文件」合并。"""
    result: List[TOCEntry] = []
    by_key = {}
    for entry in entries:
        key = (entry.title, entry.href)
        if key not in by_key:
            by_key[key] = len(result)
            result.append(entry)
            continue
        index = by_key[key]
        prev = result[index]
        seen = {child.file_href for child in prev.children}
        children = list(prev.children)
        children.extend(c for c in entry.children if c.file_href not in seen)
        result[index] = TOCEntry(
            title=prev.title, href=prev.href, file_href=prev.file_href,
            anchor=prev.anchor, children=children,
        )
    return result


def _build_toc(book_title: str, sections: List[_Section],
               hrefs: Sequence[Optional[str]], skip: Sequence[bool]) -> List[TOCEntry]:
    volume_positions = [i for i, s in enumerate(sections) if s.level == "volume"]

    if volume_positions:
        toc: List[TOCEntry] = []
        first_volume = volume_positions[0]
        leading = [i for i in range(first_volume) if not skip[i] and hrefs[i]]

        for k, pos in enumerate(volume_positions):
            end = volume_positions[k + 1] if k + 1 < len(volume_positions) else len(sections)
            children = [j for j in range(pos + 1, end) if not skip[j] and hrefs[j]]
            if k == 0:
                children = leading + children
            href = _resolve_href(hrefs, pos)
            toc.append(TOCEntry(
                title=sections[pos].title,
                href=href,
                file_href=href,
                anchor="",
                children=[_toc_entry(sections[j], hrefs[j]) for j in children],  # type: ignore[arg-type]
            ))
        return _merge_duplicate_volumes(toc)

    entries = [_toc_entry(sections[i], hrefs[i]) for i in range(len(sections)) if hrefs[i]]  # type: ignore[arg-type]
    if not entries:
        return []
    if len(entries) == 1:
        first = next(i for i, href in enumerate(hrefs) if href)
        title = sections[first].title if sections[first].heading else book_title
        return [TOCEntry(title=title, href=entries[0].href,
                         file_href=entries[0].file_href, anchor="")]
    return [TOCEntry(title=book_title, href=entries[0].href,
                     file_href=entries[0].file_href, anchor="", children=entries)]


def _build_book(text: str, title: str, authors: List[str],
                source_file: str) -> Book:
    sections = _split_sections(text)
    sections = _drop_duplicate_empty_sections(sections)
    sections = _drop_bare_toc_preface(sections)
    headings = sum(1 for s in sections if s.heading)
    body_sections = sum(1 for s in sections if _has_body(s))
    long_text = len(text.strip()) > MAX_CHUNK_CHARS

    # 完全没有标题，或标题全是开头的目录清单（正文整块）时，改用字数兜底
    if headings == 0 or (headings >= 2 and body_sections <= 1 and long_text):
        sections = _fallback_sections(text)
    if not sections:
        sections = [_Section(title=title, level="chapter", lines=text.splitlines())]

    # 空的章节页（常见于文件开头的目录清单）不进入正文
    skip = [not _has_body(s) for s in sections]
    if not any(not skipped for skipped in skip):
        skip = [False] * len(sections)

    spine: List[ChapterContent] = []
    hrefs: List[Optional[str]] = [None] * len(sections)
    written = 0
    for i, section in enumerate(sections):
        if skip[i]:
            continue
        written += 1
        content, plain = _section_content(section)
        href = f"txt-{written:04d}.html"
        hrefs[i] = href
        spine.append(ChapterContent(
            id=f"txt-{written:04d}",
            href=href,
            title=section.title,
            content=content,
            text=plain,
            order=len(spine),
        ))

    cjk = sum(1 for ch in text if "一" <= ch <= "鿿")
    metadata = BookMetadata(
        title=title,
        language="zh" if cjk / max(1, len(text)) >= 0.05 else "en",
        authors=authors,
    )
    toc = _build_toc(title, sections, hrefs, skip)

    return Book(
        metadata=metadata,
        spine=spine,
        toc=toc,
        images={},
        source_file=os.path.basename(source_file.replace("\\", "/")),
        processed_at=datetime.now().isoformat(),
    )


def process_txt(txt_path: str, output_dir: str,
                source_name: Optional[str] = None) -> Book:
    """Parse a TXT file and prepare its output directory."""
    with open(txt_path, "rb") as f:
        data = f.read()

    text, encoding = decode_text(data)
    text = text.lstrip("﻿").replace("\x00", "").replace("\x0c", "\n")
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    if not text.strip():
        raise ValueError("文件里没有可阅读的文字")

    source_file = source_name or os.path.basename(txt_path)
    title, authors = _extract_metadata(text, source_file)
    book = _build_book(text, title, authors, source_file)
    if not book.spine:
        raise ValueError("没有解析出可阅读的章节")

    if os.path.exists(output_dir):
        shutil.rmtree(output_dir)
    os.makedirs(output_dir, exist_ok=True)

    print(f"Decoded TXT as {encoding}; {len(book.spine)} chapters")
    return book
