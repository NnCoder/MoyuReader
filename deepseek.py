"""DeepSeek API 客户端（OpenAI 兼容协议），零第三方依赖（仅用标准库 urllib）。

阻塞式请求。异步代码里请通过 ``asyncio.to_thread`` 调用，避免卡住事件循环。
"""

import json
import os
import re
import urllib.error
import urllib.request

DEFAULT_BASE_URL = "https://api.deepseek.com"
DEFAULT_MODEL = "deepseek-chat"
# deepseek-chat 单次最多生成 8K token；显式给足，避免长 JSON 被截断
DEFAULT_MAX_TOKENS = 8192


def load_env_file(path: str = ".env") -> None:
    """读取 .env 中的 KEY=VALUE 到 os.environ（已存在的环境变量不覆盖）。"""
    if not os.path.exists(path):
        return
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, _, value = line.partition("=")
            key, value = key.strip(), value.strip().strip('"').strip("'")
            if key and key not in os.environ:
                os.environ[key] = value


def get_api_key() -> str:
    load_env_file()
    return os.environ.get("DEEPSEEK_API_KEY", "")


def _env_int(name: str, default: int) -> int:
    try:
        return int(os.environ.get(name, default))
    except (TypeError, ValueError):
        return default


def chat(messages, api_key: str = None, model: str = None, temperature: float = 0.3,
         max_tokens: int = None, timeout: int = 180) -> str:
    """调用 chat/completions，返回助手消息的文本内容。"""
    api_key = api_key or get_api_key()
    if not api_key:
        raise RuntimeError("未配置 DEEPSEEK_API_KEY")
    model = model or os.environ.get("DEEPSEEK_MODEL", DEFAULT_MODEL)
    base = os.environ.get("DEEPSEEK_BASE_URL", DEFAULT_BASE_URL).rstrip("/")
    url = base + "/chat/completions"
    if max_tokens is None:
        max_tokens = _env_int("DEEPSEEK_MAX_TOKENS", DEFAULT_MAX_TOKENS)

    payload = {
        "model": model,
        "messages": messages,
        "temperature": temperature,
        "response_format": {"type": "json_object"},
    }
    if max_tokens and max_tokens > 0:
        payload["max_tokens"] = max_tokens
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={
            "Content-Type": "application/json",
            "Authorization": f"Bearer {api_key}",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="ignore")
        raise RuntimeError(f"DeepSeek API 错误 {e.code}: {body}") from e
    except urllib.error.URLError as e:
        raise RuntimeError(f"无法连接 DeepSeek API: {e.reason}") from e

    try:
        return data["choices"][0]["message"]["content"]
    except (KeyError, IndexError) as e:
        raise RuntimeError(f"DeepSeek 返回结构异常: {json.dumps(data, ensure_ascii=False)[:500]}") from e


def parse_json_response(text: str) -> dict:
    """把模型返回的文本解析成 dict，兼容被 markdown 代码块包裹的情况。

    JSON 被截断时给出明确的错误提示，便于上层判断是「模型输出超长」而不是数据本身有问题。
    """
    text = (text or "").strip()
    if text.startswith("```"):
        text = text.strip("`")
        if text.startswith("json"):
            text = text[4:]
        text = text.strip()
    try:
        obj = json.loads(text)
        if isinstance(obj, dict):
            return obj
    except json.JSONDecodeError:
        pass  # 可能被 markdown/说明文字包裹或截断，下面再尝试提取 {...}
    m = re.search(r"\{.*\}", text, re.DOTALL)
    if m:
        try:
            return json.loads(m.group(0))
        except json.JSONDecodeError as e:
            raise RuntimeError(f"无法解析模型返回的 JSON（可能被截断）: {e}") from e
    if "{" in text:
        raise RuntimeError("无法解析模型返回的 JSON（可能被截断）：JSON 对象不完整")
    raise RuntimeError("无法解析模型返回的 JSON：内容为空或不是 JSON 对象")


def chat_json(messages, api_key: str = None, **kwargs) -> dict:
    return parse_json_response(chat(messages, api_key=api_key, **kwargs))
