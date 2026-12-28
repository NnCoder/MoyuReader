//! AI 伴读（小说模式，对应 companion.py）：按卷拆分的角色 / 关系 / 时间线状态、
//! 增量合并、提示词构建与单步分析。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::book::{Book, TocEntry};
use crate::deepseek;

pub const STATE_FILE_PREFIX: &str = "companion";
pub const MAX_CHARS_PER_STEP: usize = 16_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Character {
    pub name: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Relationship {
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineEvent {
    #[serde(default)]
    pub character: String,
    #[serde(default)]
    pub chapter_index: i64,
    #[serde(default)]
    pub chapter_title: String,
    #[serde(default)]
    pub event: String,
}

fn default_role() -> String {
    "minor".to_string()
}

fn default_version() -> String {
    "1.0".to_string()
}

fn default_analyzed_through() -> i64 {
    -1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionState {
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub volume: String,
    #[serde(default)]
    pub volume_index: i64,
    #[serde(default)]
    pub volume_start: i64,
    #[serde(default)]
    pub volume_end: i64,
    #[serde(default = "default_analyzed_through")]
    pub analyzed_through: i64,
    #[serde(default)]
    pub next_offset: i64,
    #[serde(default)]
    pub characters: Vec<Character>,
    #[serde(default)]
    pub relationships: Vec<Relationship>,
    #[serde(default)]
    pub timeline: Vec<TimelineEvent>,
    #[serde(default, deserialize_with = "deserialize_chapter_aliases")]
    pub chapter_aliases: BTreeMap<i64, BTreeMap<String, String>>,
}

impl CompanionState {
    pub fn new_for_volume(vol: &Volume) -> Self {
        CompanionState {
            version: default_version(),
            volume: vol.title.clone(),
            volume_index: vol.index,
            volume_start: vol.start,
            volume_end: vol.end,
            analyzed_through: vol.start - 1,
            next_offset: 0,
            characters: Vec::new(),
            relationships: Vec::new(),
            timeline: Vec::new(),
            chapter_aliases: BTreeMap::new(),
        }
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

fn deserialize_chapter_aliases<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<i64, BTreeMap<String, String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(normalize_chapter_aliases(&raw))
}

fn normalize_chapter_aliases(raw: &Value) -> BTreeMap<i64, BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let Some(map) = raw.as_object() else {
        return out;
    };
    for (chapter, mapping) in map {
        let Ok(index) = chapter.trim().parse::<i64>() else {
            continue;
        };
        let Some(pairs) = mapping.as_object() else {
            continue;
        };
        let mut clean_map = BTreeMap::new();
        for (alias, name) in pairs {
            let alias = alias.trim();
            let name = match name {
                Value::String(text) => text.trim().to_string(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            if !alias.is_empty() && !name.is_empty() {
                clean_map.insert(alias.to_string(), name);
            }
        }
        if !clean_map.is_empty() {
            out.insert(index, clean_map);
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    pub index: i64,
    pub title: String,
    pub start: i64,
    pub end: i64,
}

fn first_spine_idx(entry: &TocEntry, href_to_idx: &HashMap<&str, i64>) -> Option<i64> {
    if let Some(idx) = href_to_idx.get(entry.file_href.as_str()) {
        return Some(*idx);
    }
    entry
        .children
        .iter()
        .find_map(|child| first_spine_idx(child, href_to_idx))
}

/// 按顶层 TOC 条目把书拆成若干卷（与 companion.get_volumes 一致）。
pub fn get_volumes(book: &Book) -> Vec<Volume> {
    let mut href_to_idx: HashMap<&str, i64> = HashMap::new();
    for (index, chapter) in book.spine.iter().enumerate() {
        href_to_idx
            .entry(chapter.href.as_str())
            .or_insert(index as i64);
    }

    let mut starts: Vec<(i64, String)> = book
        .toc
        .iter()
        .filter_map(|entry| {
            first_spine_idx(entry, &href_to_idx)
                .map(|idx| (idx, entry.title.trim().to_string()))
        })
        .collect();
    // 与 Python `starts.sort()` 一致：先按下标，再按卷名
    starts.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let n = book.spine.len() as i64;
    if starts.is_empty() {
        return vec![Volume {
            index: 0,
            title: if book.metadata.title.is_empty() {
                "全书".to_string()
            } else {
                book.metadata.title.clone()
            },
            start: 0,
            end: n - 1,
        }];
    }

    // 顶层条目通常不覆盖开头（扉页/版权页），并入第一卷
    starts[0].0 = 0;

    starts
        .iter()
        .enumerate()
        .map(|(index, (start, title))| Volume {
            index: index as i64,
            title: title.clone(),
            start: *start,
            end: starts
                .get(index + 1)
                .map(|(next, _)| (*next - 1).max(*start))
                .unwrap_or(n - 1),
        })
        .collect()
}

pub fn volume_of(book: &Book, chapter_index: i64) -> Volume {
    let volumes = get_volumes(book);
    if volumes.is_empty() {
        return Volume {
            index: 0,
            title: String::new(),
            start: 0,
            end: 0,
        };
    }
    if let Some(found) = volumes
        .iter()
        .find(|v| v.start <= chapter_index && chapter_index <= v.end)
    {
        return found.clone();
    }
    if chapter_index < volumes[0].start {
        volumes[0].clone()
    } else {
        volumes[volumes.len() - 1].clone()
    }
}

pub fn state_path(folder: &Path, volume_index: i64) -> std::path::PathBuf {
    folder.join(format!("{STATE_FILE_PREFIX}.{volume_index}.json"))
}

pub fn load_state(folder: &Path, volume_index: i64) -> Option<CompanionState> {
    let text = fs::read_to_string(state_path(folder, volume_index)).ok()?;
    serde_json::from_str::<CompanionState>(&text).ok()
}

pub fn save_state(folder: &Path, volume_index: i64, state: &CompanionState) -> Result<(), String> {
    let path = state_path(folder, volume_index);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(state).map_err(|err| err.to_string())?;
    fs::write(&tmp, text.as_bytes()).map_err(|err| format!("保存伴读状态失败：{err}"))?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存伴读状态失败：{err}"));
    }
    Ok(())
}

// --- 合并 ---

fn normalize_role(role: &str) -> String {
    let raw = if role.trim().is_empty() {
        "minor"
    } else {
        role.trim()
    };
    let r = raw.to_ascii_lowercase();
    match r.as_str() {
        "protagonist" | "supporting" | "antagonist" | "minor" => r,
        "主角" | "主人公" | "main" | "hero" => "protagonist".to_string(),
        "配角" | "support" => "supporting".to_string(),
        "反派" | "villain" | "敌人" => "antagonist".to_string(),
        "次要" | "其他" | "other" => "minor".to_string(),
        _ => "minor".to_string(),
    }
}

fn clean(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().trim().to_string(),
    }
}

fn raw_items<'a>(incoming: &'a Value, key: &str) -> &'a [Value] {
    incoming
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn value_to_int(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        Some(Value::Bool(flag)) => {
            if *flag {
                1
            } else {
                0
            }
        }
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().map(|f| f.trunc() as i64))
            .unwrap_or(0),
        _ => 0,
    }
}

fn pair_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// 对应 companion.merge_states：角色按 name 覆盖（缺省字段沿用旧值），
/// 关系按角色对整体替换，时间线去重追加。
pub fn merge_states(existing: &CompanionState, incoming: &Value) -> CompanionState {
    let mut merged = existing.clone();

    let mut by_name: Vec<Character> = existing.characters.clone();
    for raw in raw_items(incoming, "characters") {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let name = clean(obj.get("name"));
        if name.is_empty() {
            continue;
        }
        let old = by_name.iter().find(|c| c.name == name).cloned();
        let raw_role = clean(obj.get("role"));
        let role = if !raw_role.is_empty() {
            normalize_role(&raw_role)
        } else {
            old.as_ref()
                .map(|c| c.role.clone())
                .unwrap_or_else(default_role)
        };
        let mut description = clean(obj.get("description"));
        if description.is_empty() {
            if let Some(old) = &old {
                description = old.description.clone();
            }
        }
        let mut aliases: Vec<String> = obj
            .get("aliases")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|value| clean(Some(value)))
                    .filter(|value| !value.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        if let Some(old) = &old {
            let mut combined = old.aliases.clone();
            combined.append(&mut aliases);
            aliases = combined;
        }
        let mut seen = HashSet::new();
        aliases.retain(|alias| seen.insert(alias.clone()));
        let next = Character {
            name,
            role,
            aliases,
            description,
        };
        if let Some(slot) = by_name.iter_mut().find(|c| c.name == next.name) {
            *slot = next;
        } else {
            by_name.push(next);
        }
    }
    merged.characters = by_name;

    let known: HashSet<String> = merged
        .characters
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let incoming_aliases = normalize_chapter_aliases(
        incoming.get("chapter_aliases").unwrap_or(&Value::Null),
    );
    for (chapter, mapping) in incoming_aliases {
        let target = merged.chapter_aliases.entry(chapter).or_default();
        for (alias, name) in mapping {
            if known.contains(&name) {
                target.insert(alias, name);
            }
        }
        if target.is_empty() {
            merged.chapter_aliases.remove(&chapter);
        }
    }

    let mut incoming_rels: Vec<Relationship> = Vec::new();
    let mut touched_pairs: HashSet<(String, String)> = HashSet::new();
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();
    for raw in raw_items(incoming, "relationships") {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let src = clean(obj.get("source"));
        let dst = clean(obj.get("target"));
        if src.is_empty() || dst.is_empty() || src == dst {
            continue;
        }
        let rel = Relationship {
            source: src,
            target: dst,
            r#type: clean(obj.get("type")),
            description: clean(obj.get("description")),
        };
        let key = (
            rel.source.clone(),
            rel.target.clone(),
            rel.r#type.clone(),
            rel.description.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        touched_pairs.insert(pair_key(&rel.source, &rel.target));
        incoming_rels.push(rel);
    }
    let mut relationships: Vec<Relationship> = existing
        .relationships
        .iter()
        .filter(|rel| !touched_pairs.contains(&pair_key(&rel.source, &rel.target)))
        .cloned()
        .collect();
    relationships.extend(incoming_rels);
    merged.relationships = relationships;

    let mut timeline = existing.timeline.clone();
    for raw in raw_items(incoming, "timeline") {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let event = TimelineEvent {
            character: clean(obj.get("character")),
            chapter_index: value_to_int(obj.get("chapter_index")),
            chapter_title: clean(obj.get("chapter_title")),
            event: clean(obj.get("event")),
        };
        if event.event.is_empty() {
            continue;
        }
        if let Some(slot) = timeline.iter_mut().find(|item| {
            item.character == event.character
                && item.chapter_index == event.chapter_index
                && item.event == event.event
        }) {
            *slot = event;
        } else {
            timeline.push(event);
        }
    }
    timeline.sort_by(|a, b| {
        a.chapter_index
            .cmp(&b.chapter_index)
            .then_with(|| a.character.cmp(&b.character))
    });
    merged.timeline = timeline;

    merged
}

// --- 提示词 ---

pub const SYSTEM_PROMPT: &str = "\
你是一名中文小说阅读助手。你的任务是根据用户提供的小说章节内容，增量整理小说的人物、人物关系和剧情时间线。

规则：
1. 只基于提供的文本，不要编造文本中不存在的内容。若某章标注了「第 X/Y 段」，说明该章被拆成多段发送，你看到的只是其中一段，只基于该段内容提取，不要臆测未出现的部分。
2. 人物：提取所有出现的有名字的角色（不要提取代词\"他/她\"或无名角色）。给出标准名（最常用称呼）、别名列表、角色定位、一句话简介。角色定位（role）可以随剧情修正：若之前标为主角的人物后来发现只是着墨较多的配角，重新输出该角色并把 role 改为 supporting（或 antagonist/minor）；反之若有配角逐渐成为真正的主角，也改为 protagonist；主角重心转移到新人物时，同时修正旧主角的定位。真正的全书主角通常只有 1 个（多主线的书最多 2 个），不要因为某个人物一段时间内戏份集中就长期标成主角。
3. 关系：source/target 用人物标准名，type 用简短关系类型（父子、母子、师徒、朋友、恋人、敌人、同事、上下级、仇人、主仆等），description 用一句话说明「当前」的关系状态。关系有变化时只输出当前的关系（程序会替换这对角色之前的旧关系）。不要为同一段关系输出多个并列的 type（如「父子」「父子与保护者」「父子与继承者」只保留最贴切的一个，其余细节写进 description）；只有确实同时成立的多重关系（如既是亲戚又是上下级）才分开列出。
4. 时间线：按章节顺序记录每个角色的关键事件，character 必须是该角色的标准名（不要输出 character 为空字符串的全局剧情事件，也不要为同一事件重复输出多个角色条目，选择最相关的角色）。chapter_index 用给到的章节序号（整数），chapter_title 用给到的章节标题。
5. 增量：你会看到「当前已有的人物/关系/时间线」和「新增章节内容」。只输出「新增」或「需要修正」的条目，已有且没有变化的角色、关系、时间线不要重复输出——程序会自动与已有数据合并。若同一角色有新信息（含定位变化），输出该角色以覆盖旧简介/定位；若两人的关系发生变化（如敌人→盟友、师徒→决裂），直接输出变化后的新关系即可，程序会用这对角色的新关系替换其此前记录的所有旧关系（不必再输出旧关系）。
6. 别名与称谓：像「国王」「教父」「老板」「医生」「先生」「父亲」「老大」这类泛称/头衔，同一章里都可能指不同角色，读者能根据上下文分辨，因此不要放进 aliases（正文不会把它们当作可点击的角色名）；描述人物和事件时直接使用角色标准名。只有稳定的昵称、代号、简称才放进 aliases。若某个真正的别名（非泛称）在不同章节指不同角色，可按章记录 chapter_aliases（章序号 → {别名: 角色标准名}）；泛称不必记录，角色标准名必须出现在 characters 中。
7. 只输出一个 JSON 对象，不要输出任何其它文字、解释或 markdown 代码块。JSON 顶层结构必须严格为：
{\"characters\":[{\"name\":\"标准名\",\"role\":\"protagonist|supporting|antagonist|minor\",\"aliases\":[\"别名\"],\"description\":\"一句话简介\"}],\"relationships\":[{\"source\":\"A\",\"target\":\"B\",\"type\":\"关系类型\",\"description\":\"一句话说明\"}],\"timeline\":[{\"character\":\"角色标准名\",\"chapter_index\":0,\"chapter_title\":\"章节标题\",\"event\":\"事件简述\"}],\"chapter_aliases\":{\"12\":{\"小丑\":\"角色标准名\"}}}
";

pub struct Segment {
    pub index: i64,
    pub title: String,
    pub text: String,
    pub part: usize,
    pub parts_total: usize,
}

pub fn build_user_prompt(state: &CompanionState, segments: &[Segment], volume_title: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !volume_title.is_empty() {
        parts.push(format!(
            "【当前卷】{volume_title}（只分析本卷内容，不要与其它卷的人物混淆）"
        ));
    }
    parts.push("【当前已有的人物/关系/时间线】".to_string());
    let mut state_map = Map::new();
    state_map.insert(
        "characters".to_string(),
        serde_json::to_value(&state.characters).unwrap_or_else(|_| json!([])),
    );
    state_map.insert(
        "relationships".to_string(),
        serde_json::to_value(&state.relationships).unwrap_or_else(|_| json!([])),
    );
    state_map.insert(
        "timeline".to_string(),
        serde_json::to_value(&state.timeline).unwrap_or_else(|_| json!([])),
    );
    let mut aliases_map = Map::new();
    for (chapter, mapping) in &state.chapter_aliases {
        aliases_map.insert(
            chapter.to_string(),
            serde_json::to_value(mapping).unwrap_or_else(|_| json!({})),
        );
    }
    state_map.insert(
        "chapter_aliases".to_string(),
        Value::Object(aliases_map),
    );
    parts.push(crate::book_source::python_json_dumps(&Value::Object(
        state_map,
    )));
    parts.push(String::new());
    parts.push("【新增章节内容】".to_string());
    for segment in segments {
        if segment.parts_total > 1 {
            parts.push(format!(
                "\n章节 {}（标题：{}，第 {}/{} 段）：\n{}",
                segment.index, segment.title, segment.part, segment.parts_total, segment.text
            ));
        } else {
            parts.push(format!(
                "\n章节 {}（标题：{}）：\n{}",
                segment.index, segment.title, segment.text
            ));
        }
    }
    parts.push(String::new());
    parts.push(
        "请只输出新增或需要修正的条目（不要重复已有且无变化的内容），输出严格 JSON。"
            .to_string(),
    );
    parts.join("\n")
}

// --- 增量分析 ---

fn is_skippable(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let head: String = trimmed
        .chars()
        .take(30)
        .collect::<String>()
        .trim_start()
        .to_lowercase();
    if head.starts_with("目录") || head.starts_with("目 录") {
        return true;
    }
    if head.starts_with("contents") || head.starts_with("table of contents") {
        return true;
    }
    let first200: String = trimmed.chars().take(200).collect();
    first200.contains("在版编目")
}

fn spine_titles(book: &Book) -> HashMap<i64, String> {
    let mut by_href: HashMap<String, String> = HashMap::new();
    fn walk(entries: &[TocEntry], by_href: &mut HashMap<String, String>) {
        for entry in entries {
            if !entry.file_href.is_empty() {
                by_href.insert(entry.file_href.clone(), entry.title.clone());
            }
            walk(&entry.children, by_href);
        }
    }
    walk(&book.toc, &mut by_href);
    let mut out = HashMap::new();
    for (index, chapter) in book.spine.iter().enumerate() {
        let title = by_href
            .get(&chapter.href)
            .cloned()
            .unwrap_or_else(|| chapter.title.clone());
        out.insert(index as i64, title);
    }
    out
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn char_slice(text: &str, start: usize, take: usize) -> String {
    text.chars().skip(start).take(take).collect()
}

fn collect_segments(
    book: &Book,
    titles: &HashMap<i64, String>,
    start_idx: i64,
    target: i64,
    start_offset: i64,
) -> Result<(Vec<Segment>, i64, i64), String> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut total = 0usize;
    let mut idx = start_idx;
    let mut offset = start_offset.max(0) as usize;

    while idx <= target {
        let Some(info) = book.spine.get(idx as usize) else {
            break;
        };
        let text = crate::book::chapter_content(book, idx as usize)
            .map(|chapter| chapter.text)
            .unwrap_or_default();
        let text = text.trim().to_string();
        if is_skippable(&text) {
            idx += 1;
            offset = 0;
            continue;
        }
        let length = char_len(&text);
        let parts = ((length + MAX_CHARS_PER_STEP - 1) / MAX_CHARS_PER_STEP).max(1);
        let title = titles
            .get(&idx)
            .cloned()
            .unwrap_or_else(|| info.title.clone());
        if parts > 1 {
            let piece = char_slice(&text, offset, MAX_CHARS_PER_STEP);
            let part = offset / MAX_CHARS_PER_STEP + 1;
            let piece_len = char_len(&piece);
            segments.push(Segment {
                index: idx,
                title,
                text: piece,
                part,
                parts_total: parts,
            });
            offset += piece_len;
            if offset >= length {
                idx += 1;
                offset = 0;
            }
            break;
        } else {
            if !segments.is_empty() && total + length > MAX_CHARS_PER_STEP {
                break;
            }
            segments.push(Segment {
                index: idx,
                title,
                text,
                part: 0,
                parts_total: 0,
            });
            total += length;
            idx += 1;
            offset = 0;
        }
    }
    Ok((segments, idx, offset as i64))
}

pub enum AnalyzeOutcome {
    Updated(CompanionState),
    Cancelled,
}

/// 分析下一小步；只分析当前卷，超长章拆成多段，逐步保存。
pub async fn analyze_step(
    root: &Path,
    book: &Book,
    book_dir: &Path,
    mut state: CompanionState,
    api_key: &str,
    target: i64,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<AnalyzeOutcome, String> {
    let last = book.spine.len() as i64 - 1;
    let target = target.min(state.volume_end).min(last);
    let start_idx = state.analyzed_through + 1;
    if start_idx > target || start_idx >= book.spine.len() as i64 {
        return Ok(AnalyzeOutcome::Updated(state));
    }

    let titles = spine_titles(book);
    let (segments, end_idx, end_offset) =
        collect_segments(book, &titles, start_idx, target, state.next_offset)?;

    if !segments.is_empty() {
        let messages = vec![
            json!({ "role": "system", "content": SYSTEM_PROMPT }),
            json!({ "role": "user", "content": build_user_prompt(&state, &segments, &state.volume) }),
        ];
        let root_owned = root.to_path_buf();
        let api_key_owned = api_key.to_string();
        let incoming = tokio::task::spawn_blocking(move || {
            deepseek::chat_json(&root_owned, &messages, Some(&api_key_owned))
        })
        .await
        .map_err(|err| format!("AI 调用任务失败：{err}"))??;
        if cancelled
            .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            .unwrap_or(false)
        {
            return Ok(AnalyzeOutcome::Cancelled);
        }
        state = merge_states(&state, &incoming);
    }

    state.analyzed_through = end_idx - 1;
    state.next_offset = end_offset;
    save_state(book_dir, state.volume_index, &state)?;
    Ok(AnalyzeOutcome::Updated(state))
}
