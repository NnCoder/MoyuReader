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

fn clean_text(value: &Value, name: &str, max_len: usize) -> Result<String, String> {
    let Some(text) = value.as_str() else {
        return Err(format!("{name} 必须是字符串"));
    };
    let text = text.trim();
    if text.chars().count() > max_len {
        return Err(format!("{name} 过长（最多 {max_len} 个字符）"));
    }
    Ok(text.to_string())
}

fn write_settings(root: &Path, data: &Value) -> Result<(), String> {
    let path = settings_path(root);
    let folder = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(folder).map_err(|err| format!("保存设置失败：{err}"))?;
    let mut bytes = serde_json::to_vec_pretty(data).map_err(|err| format!("保存设置失败：{err}"))?;
    bytes.push(b'\n');

    use std::io::Write;
    let mut tmp = tempfile::Builder::new()
        .prefix(".reader3_settings.")
        .suffix(".tmp")
        .tempfile_in(folder)
        .map_err(|err| format!("保存设置失败：{err}"))?;
    tmp.write_all(&bytes)
        .map_err(|err| format!("保存设置失败：{err}"))?;
    tmp.flush().map_err(|err| format!("保存设置失败：{err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600));
    }

    // Windows 上目标文件可能正被读取/杀毒软件扫描，replace 偶尔会失败，短暂重试。
    let mut file = tmp;
    for attempt in 0..5 {
        match file.persist(&path) {
            Ok(_) => return Ok(()),
            Err(err) => {
                file = err.file;
                if attempt == 4 {
                    return Err(format!("保存设置失败：{}", err.error));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    Ok(())
}

/// 对应 settings.update_ai_settings：保持其它字段不变，只更新传入的 AI 字段。
/// `None` 表示保持原值；空字符串表示清除已保存值（回退到环境变量）。
pub fn update_ai_settings(
    root: &Path,
    api_key: Option<&Value>,
    model: Option<&Value>,
    base_url: Option<&Value>,
) -> Result<AiStatus, String> {
    let mut data = read(root);
    if !data.is_object() {
        data = Value::Object(Default::default());
    }
    let root_map = data.as_object_mut().expect("data 已确保是对象");
    let mut ai = root_map
        .get("ai")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(value) = api_key.filter(|value| !value.is_null()) {
        let key = clean_text(value, "API Key", 512)?;
        if key.contains('\r') || key.contains('\n') {
            return Err("API Key 不能包含换行".to_string());
        }
        if key.is_empty() {
            ai.remove("api_key");
        } else {
            ai.insert("api_key".to_string(), Value::String(key));
        }
    }

    if let Some(value) = model.filter(|value| !value.is_null()) {
        let name = clean_text(value, "模型名", 100)?;
        if name.is_empty() {
            ai.remove("model");
        } else {
            ai.insert("model".to_string(), Value::String(name));
        }
    }

    if let Some(value) = base_url.filter(|value| !value.is_null()) {
        let url = clean_text(value, "API 地址", 500)?
            .trim_end_matches('/')
            .to_string();
        if !url.is_empty()
            && !url.starts_with("http://")
            && !url.starts_with("https://")
        {
            return Err("API 地址必须以 http:// 或 https:// 开头".to_string());
        }
        if url.is_empty() {
            ai.remove("base_url");
        } else {
            ai.insert("base_url".to_string(), Value::String(url));
        }
    }

    root_map.insert("ai".to_string(), Value::Object(ai));
    write_settings(root, &data)?;
    Ok(ai_status(root))
}
