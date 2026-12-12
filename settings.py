"""本地运行时设置（目前只有 AI 相关配置）。

优先级：本机设置文件 > 环境变量 / .env > 默认值。
设置文件默认是本项目根目录下的 ``reader3_settings.json``（已加入 .gitignore），
可以用 ``READER3_SETTINGS_FILE`` 指定其他路径。
"""

import json
import os
import tempfile
import time

DEFAULT_MODEL = "deepseek-chat"
DEFAULT_BASE_URL = "https://api.deepseek.com"

SETTINGS_FILE = os.environ.get("READER3_SETTINGS_FILE", "reader3_settings.json")


def load_env_file(path: str = ".env") -> None:
    """读取 .env 中的 KEY=VALUE 到 os.environ（已存在的环境变量不覆盖）。"""
    if not os.path.exists(path):
        return
    try:
        with open(path, "r", encoding="utf-8") as f:
            for line in f:
                line = line.strip()
                if not line or line.startswith("#") or "=" not in line:
                    continue
                key, _, value = line.partition("=")
                key, value = key.strip(), value.strip().strip('"').strip("'")
                if key and key not in os.environ:
                    os.environ[key] = value
    except OSError:
        return


def _settings_path() -> str:
    return SETTINGS_FILE


def _read() -> dict:
    try:
        with open(_settings_path(), "r", encoding="utf-8") as f:
            data = json.load(f)
    except (FileNotFoundError, json.JSONDecodeError, OSError):
        return {}
    return data if isinstance(data, dict) else {}


def _write(data: dict) -> None:
    path = os.path.abspath(_settings_path())
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)

    fd, tmp = tempfile.mkstemp(prefix=".reader3_settings.", suffix=".tmp", dir=directory)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, indent=2)
            f.write("\n")
        # 尽量收紧权限；Windows 上 chmod 基本无效，失败也不影响使用
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
        # Windows 上目标文件可能正被读取/杀毒软件扫描，replace 偶尔会失败，短暂重试
        last_error = None
        for _ in range(5):
            try:
                os.replace(tmp, path)
                break
            except PermissionError as e:
                last_error = e
                time.sleep(0.02)
        else:
            raise last_error
    except Exception:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def _saved_ai() -> dict:
    ai = _read().get("ai")
    return ai if isinstance(ai, dict) else {}


def _resolve(saved: dict) -> dict:
    api_key = saved.get("api_key")
    if not isinstance(api_key, str):
        api_key = os.environ.get("DEEPSEEK_API_KEY", "")
    model = saved.get("model") or os.environ.get("DEEPSEEK_MODEL", DEFAULT_MODEL)
    base_url = saved.get("base_url") or os.environ.get("DEEPSEEK_BASE_URL", DEFAULT_BASE_URL)
    return {
        "api_key": (api_key or "").strip(),
        "model": (model or DEFAULT_MODEL).strip(),
        "base_url": (base_url or DEFAULT_BASE_URL).strip().rstrip("/"),
    }


def get_ai_settings() -> dict:
    load_env_file()
    return _resolve(_saved_ai())


def mask_key(key: str) -> str:
    key = key or ""
    if not key:
        return ""
    if len(key) <= 8:
        return "•" * len(key)
    return key[:4] + "…" + key[-4:]


def ai_status() -> dict:
    load_env_file()
    saved = _saved_ai()
    cfg = _resolve(saved)
    if isinstance(saved.get("api_key"), str):
        source = "file" if saved["api_key"] else "none"
    else:
        source = "env" if cfg["api_key"] else "none"
    return {
        "configured": bool(cfg["api_key"]),
        "key_masked": mask_key(cfg["api_key"]),
        "source": source,
        "model": cfg["model"],
        "base_url": cfg["base_url"],
    }


def _clean_text(value, name: str, max_len: int) -> str:
    if not isinstance(value, str):
        raise ValueError(f"{name} 必须是字符串")
    value = value.strip()
    if len(value) > max_len:
        raise ValueError(f"{name} 过长（最多 {max_len} 个字符）")
    return value


def update_ai_settings(api_key=None, model=None, base_url=None) -> dict:
    """更新并保存 AI 设置。

    - ``api_key=None``：保持原值；空字符串：清除已保存的 key（回退到环境变量）
    - ``model`` / ``base_url``：空字符串表示恢复默认/环境变量
    """
    data = _read()
    ai = data.get("ai")
    ai = dict(ai) if isinstance(ai, dict) else {}

    if api_key is not None:
        key = _clean_text(api_key, "API Key", 512)
        if any(ch in key for ch in "\r\n"):
            raise ValueError("API Key 不能包含换行")
        if key:
            ai["api_key"] = key
        else:
            ai.pop("api_key", None)

    if model is not None:
        m = _clean_text(model, "模型名", 100)
        if m:
            ai["model"] = m
        else:
            ai.pop("model", None)

    if base_url is not None:
        b = _clean_text(base_url, "API 地址", 500).rstrip("/")
        if b and not (b.startswith("http://") or b.startswith("https://")):
            raise ValueError("API 地址必须以 http:// 或 https:// 开头")
        if b:
            ai["base_url"] = b
        else:
            ai.pop("base_url", None)

    data["ai"] = ai
    _write(data)
    return ai_status()
