//! DeepSeek API 客户端（OpenAI 兼容协议，对应 deepseek.py）。

use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use crate::settings;

const DEFAULT_MAX_TOKENS: i64 = 8192;

fn env_int(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(default)
}

/// 调用 chat/completions，返回助手消息的文本内容。
pub fn chat(
    root: &std::path::Path,
    messages: &[Value],
    api_key: Option<&str>,
    model: Option<&str>,
    temperature: f64,
    max_tokens: Option<i64>,
    timeout_secs: u64,
) -> Result<String, String> {
    let cfg = settings::get_ai_settings(root);
    let api_key = api_key
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or(cfg.api_key);
    if api_key.is_empty() {
        return Err("未配置 AI Key，请先在设置页配置".to_string());
    }
    let model = model
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or(cfg.model);
    let base = cfg.base_url.trim_end_matches('/');
    let url = format!("{base}/chat/completions");
    let max_tokens = max_tokens.unwrap_or_else(|| env_int("DEEPSEEK_MAX_TOKENS", DEFAULT_MAX_TOKENS));

    let mut payload = json!({
        "model": model,
        "messages": messages,
        "temperature": temperature,
        "response_format": { "type": "json_object" },
    });
    if max_tokens > 0 {
        payload
            .as_object_mut()
            .expect("payload 是对象")
            .insert("max_tokens".to_string(), json!(max_tokens));
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|err| format!("无法连接 DeepSeek API: {err}"))?;
    let body = serde_json::to_vec(&payload)
        .map_err(|err| format!("DeepSeek 请求序列化失败: {err}"))?;
    let response = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {api_key}"))
        .body(body)
        .send()
        .map_err(|err| format!("无法连接 DeepSeek API: {err}"))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(format!("DeepSeek API 错误 {}: {body}", status.as_u16()));
    }
    let bytes = response
        .bytes()
        .map_err(|err| format!("无法连接 DeepSeek API: {err}"))?;
    let data: Value = serde_json::from_slice(&bytes).map_err(|err| format!("DeepSeek 返回结构异常: {err}"))?;
    match data
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        Some(content) => Ok(content.to_string()),
        None => {
            let text = serde_json::to_string(&data).unwrap_or_default();
            let clipped: String = text.chars().take(500).collect();
            Err(format!("DeepSeek 返回结构异常: {clipped}"))
        }
    }
}

/// 把模型返回的文本解析成 JSON 对象，兼容 markdown 代码块包裹。
pub fn parse_json_response(text: &str) -> Result<Value, String> {
    let mut text = text.trim().to_string();
    if text.starts_with("```") {
        text = text.trim_matches('`').to_string();
        if let Some(rest) = text.strip_prefix("json") {
            text = rest.to_string();
        }
        text = text.trim().to_string();
    }

    if let Ok(value) = serde_json::from_str::<Value>(&text) {
        if value.is_object() {
            return Ok(value);
        }
    }

    let re = Regex::new(r"(?s)\{.*\}").expect("JSON 提取正则无效");
    if let Some(found) = re.find(&text) {
        return serde_json::from_str::<Value>(found.as_str())
            .map_err(|err| format!("无法解析模型返回的 JSON（可能被截断）: {err}"));
    }
    if text.contains('{') {
        return Err("无法解析模型返回的 JSON（可能被截断）：JSON 对象不完整".to_string());
    }
    Err("无法解析模型返回的 JSON：内容为空或不是 JSON 对象".to_string())
}

pub fn chat_json(
    root: &std::path::Path,
    messages: &[Value],
    api_key: Option<&str>,
) -> Result<Value, String> {
    let content = chat(root, messages, api_key, None, 0.3, None, 180)?;
    parse_json_response(&content)
}
