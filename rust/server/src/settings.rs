//! 本地运行时设置（对应 settings.py）：优先级 设置文件 > 环境变量 / .env > 默认值。

use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

const DEFAULT_MODEL: &str = "deepseek-chat";
const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";

pub struct AiSettings {
    pub api_key: String,
    pub model: String,
    pub base_url: String,
}

#[derive(Serialize)]
pub struct AiStatus {
    pub configured: bool,
    pub key_masked: String,
    pub source: String,
    pub model: String,
    pub base_url: String,
}

fn settings_path(root: &Path) -> std::path::PathBuf {
    match std::env::var("READER3_SETTINGS_FILE") {
        Ok(value) if !value.trim().is_empty() => std::path::PathBuf::from(value),
        _ => root.join("reader3_settings.json"),
    }
}

/// 读取 .env 到进程环境变量（不覆盖已有变量），与 Python 端行为一致。
pub fn load_env_file(root: &Path) {
    let Ok(text) = fs::read_to_string(root.join(".env")) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        let key = key.trim();
        let value = value.trim().trim_matches('"').trim_matches('\'');
        if !key.is_empty() && std::env::var_os(key).is_none() {
            std::env::set_var(key, value);
        }
    }
}

fn read(root: &Path) -> Value {
    fs::read_to_string(settings_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()))
}

fn saved_string(root: &Path, field: &str) -> Option<String> {
    let data = read(root);
    data.get("ai")
        .and_then(|ai| ai.get(field))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn resolve(root: &Path) -> AiSettings {
    load_env_file(root);
    let api_key = saved_string(root, "api_key")
        .unwrap_or_else(|| std::env::var("DEEPSEEK_API_KEY").unwrap_or_default());
    let model = saved_string(root, "model")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env_or("DEEPSEEK_MODEL", DEFAULT_MODEL));
    let base_url = saved_string(root, "base_url")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env_or("DEEPSEEK_BASE_URL", DEFAULT_BASE_URL));
    AiSettings {
        api_key: api_key.trim().to_string(),
        model: model.trim().to_string(),
        base_url: base_url.trim().trim_end_matches('/').to_string(),
    }
}

pub fn get_ai_settings(root: &Path) -> AiSettings {
    resolve(root)
}

pub fn mask_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "•".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

pub fn ai_status(root: &Path) -> AiStatus {
    let saved_key = saved_string(root, "api_key");
    let cfg = resolve(root);
    let source = match &saved_key {
        Some(key) => {
            if key.is_empty() {
                "none"
            } else {
                "file"
            }
        }
        None => {
            if cfg.api_key.is_empty() {
                "none"
            } else {
                "env"
            }
        }
    };
    AiStatus {
        configured: !cfg.api_key.is_empty(),
        key_masked: mask_key(&cfg.api_key),
        source: source.to_string(),
        model: cfg.model,
        base_url: cfg.base_url,
    }
}
