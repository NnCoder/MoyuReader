//! 远程书源本地存储：`reader3_sources/` 下按用途分文件保存（对应 source_store.py）。
//!
//! - `sources.json`：导入的 Legado 书源列表
//! - `favorites.json`：收藏的书籍
//! - `lists.json`：导入记录
//!
//! 旧版单文件 `reader3_sources.json` 会在首次读取时拆分并归档为 `.bak`。

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::Local;
use serde_json::{json, Value};

const DEFAULT_SOURCES_DIR: &str = "reader3_sources";
const DEFAULT_LEGACY_FILE: &str = "reader3_sources.json";

pub const STORE_KEYS: [&str; 3] = ["sources", "favorites", "lists"];

fn store_file_name(key: &str) -> &'static str {
    match key {
        "sources" => "sources.json",
        "favorites" => "favorites.json",
        "lists" => "lists.json",
        _ => "unknown.json",
    }
}

fn abspath(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn legacy_store_path() -> PathBuf {
    let value = std::env::var("READER3_SOURCES_FILE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_LEGACY_FILE.to_string());
    abspath(Path::new(&value))
}

/// 新目录存储位置；兼容旧的 `READER3_SOURCES_FILE` 环境变量。
pub fn store_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("READER3_SOURCES_DIR") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return abspath(Path::new(trimmed));
        }
    }
    if std::env::var_os("READER3_SOURCES_FILE").is_some() {
        let mut base = legacy_store_path();
        let is_json = base
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_lowercase().ends_with(".json"))
            .unwrap_or(false);
        if is_json {
            let mut name = base
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            name.truncate(name.len() - 5);
            base.set_file_name(format!("{name}_d"));
        }
        return base;
    }
    abspath(Path::new(DEFAULT_SOURCES_DIR))
}

fn store_file(key: &str) -> PathBuf {
    store_dir().join(store_file_name(key))
}

fn default_store() -> Value {
    json!({"lists": [], "sources": [], "favorites": []})
}

pub fn store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn list_from_value(value: Option<&Value>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn store_sources(store: &Value) -> Vec<Value> {
    list_from_value(store.get("sources"))
}

fn store_favorites(store: &Value) -> Vec<Value> {
    list_from_value(store.get("favorites"))
}

fn store_lists(store: &Value) -> Vec<Value> {
    list_from_value(store.get("lists"))
}

fn read_legacy_store() -> Value {
    let mut store = default_store();
    if let Some(Value::Object(data)) = read_json(&legacy_store_path()) {
        for key in STORE_KEYS {
            if let Some(Value::Array(items)) = data.get(key) {
                store[key] = Value::Array(items.clone());
            }
        }
    }
    store
}

/// 读取三份分文件；缺失的文件回退旧单文件，旧文件首次读取时迁移。
pub fn read_store() -> Value {
    let directory = store_dir();
    let mut store = default_store();
    let mut legacy: Option<Value> = None;
    let mut found = false;

    for key in STORE_KEYS {
        let path = directory.join(store_file_name(key));
        let data = read_json(&path);
        if data.is_none() {
            let legacy_data = legacy.get_or_insert_with(read_legacy_store);
            store[key] = Value::Array(store_lists_key(legacy_data, key));
            continue;
        }
        found = true;
        let data = data.unwrap();
        match data {
            Value::Object(ref map) => {
                if let Some(Value::Array(items)) = map.get(key) {
                    store[key] = Value::Array(items.clone());
                }
            }
            Value::Array(items) => {
                store[key] = Value::Array(items);
            }
            _ => {}
        }
    }

    if found {
        return store;
    }

    let legacy = legacy.unwrap_or_else(read_legacy_store);
    let has_any = STORE_KEYS.iter().any(|key| !store_lists_key(&legacy, key).is_empty());
    if has_any {
        if write_store(&legacy, &STORE_KEYS).is_ok() {
            archive_legacy_store();
        }
    }
    legacy
}

fn store_lists_key(store: &Value, key: &str) -> Vec<Value> {
    list_from_value(store.get(key))
}

fn archive_legacy_store() {
    let path = legacy_store_path();
    if !path.exists() {
        return;
    }
    let mut backup = PathBuf::from(format!("{}.bak", path.display()));
    if backup.exists() {
        let stamp = Local::now().format("%Y%m%d%H%M%S");
        backup = PathBuf::from(format!("{}.bak.{}", path.display(), stamp));
    }
    let _ = fs::rename(&path, &backup);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

fn write_json(path: &Path, payload: &Value) -> io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    set_mode(directory, 0o700);

    let mut text = serde_json::to_string_pretty(payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    text.push('\n');

    let base = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("store.json");
    let suffix = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp = directory.join(format!(".{base}.{suffix}.tmp"));
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.flush()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    set_mode(&tmp, 0o600);

    let mut last_err: Option<io::Error> = None;
    for _ in 0..5 {
        match fs::rename(&tmp, path) {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }
    if let Some(err) = last_err {
        if let Err(final_err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(final_err);
        }
    }
    Ok(())
}

/// 按文件分开写入；调用方只传本次改动涉及的 key。
pub fn write_store(store: &Value, keys: &[&str]) -> io::Result<()> {
    for key in keys {
        let items = match store.get(*key) {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        let payload = json!({
            "version": 1,
            key.to_string(): items,
        });
        write_json(&store_file(key), &payload)?;
    }
    Ok(())
}

pub fn sources(store: &Value) -> Vec<Value> {
    store_sources(store)
}

pub fn favorites(store: &Value) -> Vec<Value> {
    store_favorites(store)
}

pub fn lists(store: &Value) -> Vec<Value> {
    store_lists(store)
}

pub fn set_key(store: &mut Value, key: &str, items: Vec<Value>) {
    if let Some(Value::Object(map)) = Some(&mut *store) {
        map.insert(key.to_string(), Value::Array(items));
    }
}

/// 供去重使用的小工具（保留顺序）。
pub fn dedupe_preserve<T: Eq + std::hash::Hash + Clone>(items: Vec<T>) -> Vec<T> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}
