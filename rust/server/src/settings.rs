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

// ---------- 数据同步设置（多协议架构：当前支持 S3，预留 WebDAV 等） ----------

use crate::s3_client::S3Config;
use crate::webdav_client::WebDavConfig;

#[derive(Debug, Clone)]
pub struct SyncSettings {
    pub provider: String,
    pub auto_sync: bool,
    pub lan_access: bool,
    pub s3: S3Config,
    pub webdav: WebDavConfig,
}

#[derive(Serialize)]
pub struct S3Status {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_masked: String,
    pub secret_configured: bool,
    pub path_style: bool,
}

#[derive(Serialize)]
pub struct WebDavStatus {
    pub endpoint: String,
    pub username: String,
    pub password_masked: String,
    pub password_configured: bool,
    pub prefix: String,
}

#[derive(Serialize)]
pub struct SyncStatus {
    pub provider: String,
    pub configured: bool,
    pub auto_sync: bool,
    pub lan_access: bool,
    pub s3: S3Status,
    pub webdav: WebDavStatus,
}

pub fn lan_access_enabled(root: &Path) -> bool {
    read(root)
        .get("sync")
        .and_then(|v| v.get("lan_access"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn get_sync_settings(root: &Path) -> SyncSettings {
    let data = read(root);
    let sync = data.get("sync");
    let provider = sync
        .and_then(|v| v.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("s3")
        .trim()
        .to_lowercase();
    let auto_sync = sync
        .and_then(|v| v.get("auto_sync"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let lan_access = sync
        .and_then(|v| v.get("lan_access"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let s3 = sync.and_then(|v| v.get("s3"));
    let s3_str = |k: &str, def: &str| -> String {
        s3.and_then(|v| v.get(k))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| def.to_string())
    };
    let path_style = s3
        .and_then(|v| v.get("path_style"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let webdav = sync.and_then(|v| v.get("webdav"));
    let wd_str = |k: &str, def: &str| -> String {
        webdav
            .and_then(|v| v.get(k))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| def.to_string())
    };
    SyncSettings {
        provider: if provider.is_empty() { "s3".to_string() } else { provider },
        auto_sync,
        lan_access,
        s3: S3Config {
            endpoint: s3_str("endpoint", "").trim_end_matches('/').to_string(),
            region: s3_str("region", "auto"),
            bucket: s3_str("bucket", ""),
            prefix: s3_str("prefix", "moyureader/"),
            access_key: s3_str("access_key", ""),
            secret_key: s3_str("secret_key", ""),
            path_style,
        },
        webdav: WebDavConfig {
            endpoint: wd_str("endpoint", "").trim_end_matches('/').to_string(),
            username: wd_str("username", ""),
            password: wd_str("password", ""),
            prefix: wd_str("prefix", "moyureader/"),
        },
    }
}

pub fn sync_status(root: &Path) -> SyncStatus {
    let cfg = get_sync_settings(root);
    let s3_ok = !cfg.s3.endpoint.is_empty()
        && !cfg.s3.bucket.is_empty()
        && !cfg.s3.access_key.is_empty()
        && !cfg.s3.secret_key.is_empty();
    let webdav_ok = !cfg.webdav.endpoint.is_empty()
        && !cfg.webdav.username.is_empty()
        && !cfg.webdav.password.is_empty();
    let configured = match cfg.provider.as_str() {
        "s3" => s3_ok,
        "webdav" => webdav_ok,
        _ => false,
    };
    SyncStatus {
        provider: cfg.provider,
        configured,
        auto_sync: cfg.auto_sync,
        lan_access: cfg.lan_access,
        s3: S3Status {
            endpoint: cfg.s3.endpoint,
            region: cfg.s3.region,
            bucket: cfg.s3.bucket,
            prefix: cfg.s3.prefix,
            access_key: cfg.s3.access_key,
            secret_masked: mask_key(&cfg.s3.secret_key),
            secret_configured: !cfg.s3.secret_key.is_empty(),
            path_style: cfg.s3.path_style,
        },
        webdav: WebDavStatus {
            endpoint: cfg.webdav.endpoint,
            username: cfg.webdav.username,
            password_masked: mask_key(&cfg.webdav.password),
            password_configured: !cfg.webdav.password.is_empty(),
            prefix: cfg.webdav.prefix,
        },
    }
}

pub fn update_sync_settings(root: &Path, payload: &Value) -> Result<SyncStatus, String> {
    let mut data = read(root);
    if !data.is_object() {
        data = Value::Object(Default::default());
    }
    let root_map = data.as_object_mut().expect("data 已确保是对象");
    let mut sync_obj = root_map
        .get("sync")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(p) = payload.get("provider").and_then(Value::as_str) {
        let p = p.trim().to_lowercase();
        if p != "s3" && p != "webdav" {
            return Err("不支持的同步协议".to_string());
        }
        sync_obj.insert("provider".to_string(), Value::String(p));
    }
    if let Some(auto) = payload.get("auto_sync").and_then(Value::as_bool) {
        sync_obj.insert("auto_sync".to_string(), Value::Bool(auto));
    }
    if let Some(lan) = payload.get("lan_access").and_then(Value::as_bool) {
        sync_obj.insert("lan_access".to_string(), Value::Bool(lan));
    }

    if let Some(s3_in) = payload.get("s3").and_then(Value::as_object) {
        let mut s3_obj = sync_obj
            .get("s3")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        for (field, label, max_len) in [
            ("endpoint", "S3 Endpoint", 500),
            ("region", "Region", 100),
            ("bucket", "Bucket", 200),
            ("prefix", "路径前缀", 200),
            ("access_key", "Access Key", 256),
        ] {
            if let Some(v) = s3_in.get(field).filter(|v| !v.is_null()) {
                let mut text = clean_text(v, label, max_len)?;
                if field == "endpoint" {
                    text = text.trim_end_matches('/').to_string();
                    if !text.is_empty()
                        && !text.starts_with("http://")
                        && !text.starts_with("https://")
                    {
                        return Err("S3 Endpoint 必须以 http:// 或 https:// 开头".to_string());
                    }
                }
                if text.is_empty() {
                    s3_obj.remove(field);
                } else {
                    s3_obj.insert(field.to_string(), Value::String(text));
                }
            }
        }

        if let Some(v) = s3_in.get("secret_key").filter(|v| !v.is_null()) {
            let secret = clean_text(v, "Secret Key", 512)?;
            if secret.contains('\r') || secret.contains('\n') {
                return Err("Secret Key 不能包含换行".to_string());
            }
            if secret.is_empty() {
                s3_obj.remove("secret_key");
            } else {
                s3_obj.insert("secret_key".to_string(), Value::String(secret));
            }
        }

        if let Some(ps) = s3_in.get("path_style").and_then(Value::as_bool) {
            s3_obj.insert("path_style".to_string(), Value::Bool(ps));
        }

        sync_obj.insert("s3".to_string(), Value::Object(s3_obj));
    }

    if let Some(wd_in) = payload.get("webdav").and_then(Value::as_object) {
        let mut wd_obj = sync_obj
            .get("webdav")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        for (field, label, max_len) in [
            ("endpoint", "WebDAV 地址", 500),
            ("username", "WebDAV 用户名", 256),
            ("prefix", "WebDAV 路径前缀", 200),
        ] {
            if let Some(v) = wd_in.get(field).filter(|v| !v.is_null()) {
                let mut text = clean_text(v, label, max_len)?;
                if field == "endpoint" {
                    text = text.trim_end_matches('/').to_string();
                    if !text.is_empty()
                        && !text.starts_with("http://")
                        && !text.starts_with("https://")
                    {
                        return Err("WebDAV 地址必须以 http:// 或 https:// 开头".to_string());
                    }
                }
                if text.is_empty() {
                    wd_obj.remove(field);
                } else {
                    wd_obj.insert(field.to_string(), Value::String(text));
                }
            }
        }

        if let Some(v) = wd_in.get("password").filter(|v| !v.is_null()) {
            let pwd = clean_text(v, "WebDAV 密码", 512)?;
            if pwd.contains('\r') || pwd.contains('\n') {
                return Err("WebDAV 密码不能包含换行".to_string());
            }
            if pwd.is_empty() {
                wd_obj.remove("password");
            } else {
                wd_obj.insert("password".to_string(), Value::String(pwd));
            }
        }

        sync_obj.insert("webdav".to_string(), Value::Object(wd_obj));
    }

    root_map.insert("sync".to_string(), Value::Object(sync_obj));
    write_settings(root, &data)?;
    Ok(sync_status(root))
}

/// 导出便携配置包（包含完整同步密钥及可选 AI 配置），用于一键复制或生成配置二维码。
pub fn export_config_bundle(root: &Path, include_ai: bool) -> Value {
    let sync = get_sync_settings(root);
    let mut bundle = serde_json::Map::new();
    bundle.insert(
        "type".to_string(),
        Value::String("moyureader-config".to_string()),
    );
    bundle.insert("version".to_string(), serde_json::json!(1));
    bundle.insert(
        "sync".to_string(),
        serde_json::json!({
            "provider": sync.provider,
            "auto_sync": sync.auto_sync,
            "s3": {
                "endpoint": sync.s3.endpoint,
                "region": sync.s3.region,
                "bucket": sync.s3.bucket,
                "prefix": sync.s3.prefix,
                "access_key": sync.s3.access_key,
                "secret_key": sync.s3.secret_key,
                "path_style": sync.s3.path_style,
            },
            "webdav": {
                "endpoint": sync.webdav.endpoint,
                "username": sync.webdav.username,
                "password": sync.webdav.password,
                "prefix": sync.webdav.prefix,
            }
        }),
    );

    if include_ai {
        let ai = get_ai_settings(root);
        bundle.insert(
            "ai".to_string(),
            serde_json::json!({
                "api_key": ai.api_key,
                "model": ai.model,
                "base_url": ai.base_url,
            }),
        );
    }

    Value::Object(bundle)
}

/// 导入便携配置包（支持同时更新 sync 与可选 ai 配置）。
pub fn import_config_bundle(root: &Path, payload: &Value) -> Result<(SyncStatus, AiStatus), String> {
    let Some(obj) = payload.as_object() else {
        return Err("配置格式无效：必须是 JSON 对象".to_string());
    };
    if let Some(kind) = obj.get("type").and_then(Value::as_str) {
        if kind != "moyureader-config" {
            return Err(format!("不支持的配置类型：{kind}"));
        }
    }
    if !obj.contains_key("sync") && !obj.contains_key("ai") {
        return Err("配置包中未找到 sync 或 ai 字段".to_string());
    }

    if let Some(sync_val) = obj.get("sync") {
        if !sync_val.is_null() {
            update_sync_settings(root, sync_val)?;
        }
    }
    if let Some(ai_obj) = obj.get("ai").and_then(Value::as_object) {
        update_ai_settings(
            root,
            ai_obj.get("api_key"),
            ai_obj.get("model"),
            ai_obj.get("base_url"),
        )?;
    }

    Ok((sync_status(root), ai_status(root)))
}
