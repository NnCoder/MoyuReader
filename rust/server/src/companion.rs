//! 伴读状态的最小读取支持（阶段 1 只做 GET）：按卷拆分、读取卷状态文件。
//!
//! 状态文件是 `companion.<卷序号>.json`，结构由 Python 端定义；这里直接透传为
//! JSON 值，避免阶段 1 就复制整个合并逻辑。

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::book::{Book, TocEntry};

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
                .map(|(next, _)| next - 1)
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

pub fn load_state(folder: &Path, volume_index: i64) -> Option<serde_json::Value> {
    let path = folder.join(format!("companion.{volume_index}.json"));
    let text = fs::read_to_string(path).ok()?;
    let raw: serde_json::Value = serde_json::from_str(&text).ok()?;
    normalize_state(&raw)
}

/// 与 companion._state_from_raw() 一致：补默认字段、丢掉多余字段、规范化按章别名。
fn normalize_state(raw: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::{json, Map, Value};
    let obj = raw.as_object()?;

    fn as_int(value: &serde_json::Value) -> Option<i64> {
        match value {
            serde_json::Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
            serde_json::Value::Bool(b) => Some(if *b { 1 } else { 0 }),
            serde_json::Value::String(s) => s
                .trim()
                .parse::<i64>()
                .ok()
                .or_else(|| s.trim().parse::<f64>().ok().map(|f| f.trunc() as i64)),
            _ => None,
        }
    }

    fn int_field(obj: &Map<String, Value>, key: &str, default: i64) -> Option<i64> {
        match obj.get(key) {
            None => Some(default),
            Some(value) => as_int(value),
        }
    }

    fn normalize_characters(raw: Option<&Value>) -> Option<Value> {
        let items = match raw {
            None => return Some(json!([])),
            Some(Value::Array(items)) => items,
            Some(_) => return None,
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let item = item.as_object()?;
            out.push(json!({
                "name": item.get("name")?.clone(),
                "role": item.get("role").cloned().unwrap_or_else(|| json!("minor")),
                "aliases": item.get("aliases").cloned().unwrap_or_else(|| json!([])),
                "description": item.get("description").cloned().unwrap_or_else(|| json!("")),
            }));
        }
        Some(Value::Array(out))
    }

    fn normalize_relationships(raw: Option<&Value>) -> Option<Value> {
        let items = match raw {
            None => return Some(json!([])),
            Some(Value::Array(items)) => items,
            Some(_) => return None,
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let item = item.as_object()?;
            out.push(json!({
                "source": item.get("source")?.clone(),
                "target": item.get("target")?.clone(),
                "type": item.get("type").cloned().unwrap_or_else(|| json!("")),
                "description": item.get("description").cloned().unwrap_or_else(|| json!("")),
            }));
        }
        Some(Value::Array(out))
    }

    fn normalize_timeline(raw: Option<&Value>) -> Option<Value> {
        let items = match raw {
            None => return Some(json!([])),
            Some(Value::Array(items)) => items,
            Some(_) => return None,
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            let item = item.as_object()?;
            out.push(json!({
                "character": item.get("character").cloned().unwrap_or_else(|| json!("")),
                "chapter_index": item.get("chapter_index").cloned().unwrap_or_else(|| json!(0)),
                "chapter_title": item.get("chapter_title").cloned().unwrap_or_else(|| json!("")),
                "event": item.get("event").cloned().unwrap_or_else(|| json!("")),
            }));
        }
        Some(Value::Array(out))
    }

    fn normalize_chapter_aliases(raw: Option<&Value>) -> Value {
        let mut out = Map::new();
        let Some(Value::Object(map)) = raw else {
            return Value::Object(out);
        };
        for (chapter, mapping) in map {
            let Ok(index) = chapter.trim().parse::<i64>() else {
                continue;
            };
            let Value::Object(pairs) = mapping else {
                continue;
            };
            let mut clean = Map::new();
            for (alias, name) in pairs {
                let alias = alias.trim();
                let Value::String(name) = name else {
                    continue;
                };
                let name = name.trim();
                if !alias.is_empty() && !name.is_empty() {
                    clean.insert(alias.to_string(), Value::String(name.to_string()));
                }
            }
            if !clean.is_empty() {
                out.insert(index.to_string(), Value::Object(clean));
            }
        }
        Value::Object(out)
    }

    Some(json!({
        "version": obj.get("version").cloned().unwrap_or_else(|| json!("1.0")),
        "volume": obj.get("volume").cloned().unwrap_or_else(|| json!("")),
        "volume_index": int_field(obj, "volume_index", 0)?,
        "volume_start": int_field(obj, "volume_start", 0)?,
        "volume_end": int_field(obj, "volume_end", 0)?,
        "analyzed_through": int_field(obj, "analyzed_through", -1)?,
        "next_offset": int_field(obj, "next_offset", 0)?,
        "characters": normalize_characters(obj.get("characters"))?,
        "relationships": normalize_relationships(obj.get("relationships"))?,
        "timeline": normalize_timeline(obj.get("timeline"))?,
        "chapter_aliases": normalize_chapter_aliases(obj.get("chapter_aliases")),
    }))
}
