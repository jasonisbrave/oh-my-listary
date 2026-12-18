"""Persistent settings and recent-window memory stored under %APPDATA%."""

from __future__ import annotations

import json
import os
from pathlib import Path
import tempfile

def _data_dir() -> Path:
    override = os.environ.get("OML_DATA_DIR")
    if override:
        return Path(os.path.expandvars(os.path.expanduser(override)))
    return Path(os.environ.get("APPDATA", str(Path.home() / "AppData" / "Roaming"))) / "oh-my-listary"


APP_DIR = _data_dir()
CONFIG_PATH = APP_DIR / "config.json"
STATE_PATH = APP_DIR / "state.json"

FILE_SEARCH_MODES = ("auto", "everything", "builtin")
FILE_SEARCH_MAX_RANGE = (3, 30)
FILE_SEARCH_BUILTIN_DEFAULTS = {
    "roots": [],
    "exclude_names": ["$recycle.bin", "system volume information", "node_modules", ".git", "__pycache__"],
    "exclude_paths": ["%WINDIR%"],
}
FILE_SEARCH_DEFAULTS = {
    "mode": "auto",
    "max_results": 8,
    "builtin": FILE_SEARCH_BUILTIN_DEFAULTS,
}

DEFAULTS = {
    "hotkey": "ctrl+g",
    "double_ctrl": True,
    "double_ctrl_ms": 350,
    "max_results": 12,
    "width": 720,
    "font_size": 14,
    "show_process": True,
    "topmost": True,
    "theme": "dark",
    "file_search": {"mode": "auto", "max_results": 8, "builtin": FILE_SEARCH_BUILTIN_DEFAULTS},
}

# 与设置窗口校验范围一致；加载旧/坏配置时转成整数并夹到闭区间。
INT_FIELD_RANGES = {
    "double_ctrl_ms": (100, 1000),
    "width": (400, 1600),
    "font_size": (8, 32),
    "max_results": (3, 50),
}
BOOL_FIELDS = ("double_ctrl", "show_process", "topmost")


def _normalize_int(value, default: int, low: int, high: int) -> int:
    """把配置值规范化为闭区间内整数；类型/格式非法时返回默认值。"""
    number: int | None = None
    if not isinstance(value, bool):
        if isinstance(value, int):
            number = value
        elif isinstance(value, float):
            try:
                if value.is_integer():
                    number = int(value)
            except (OverflowError, ValueError):
                number = None
        elif isinstance(value, str):
            try:
                number = int(value.strip(), 10)
            except ValueError:
                number = None
    if number is None:
        return default
    return max(low, min(high, number))


def _normalize_bool(value, default: bool) -> bool:
    """把配置值转成布尔；无法识别时返回默认值。"""
    if isinstance(value, bool):
        return value
    if isinstance(value, int) and value in (0, 1):
        return bool(value)
    if isinstance(value, str):
        text = value.strip().lower()
        if text in ("true", "1", "yes", "on"):
            return True
        if text in ("false", "0", "no", "off"):
            return False
    return default


def _normalize_hotkey(value, default: str) -> str:
    if isinstance(value, str) and value.strip():
        return value.strip()
    return default


def _normalize_settings(settings: dict) -> dict:
    """规范化已知配置字段：非法值回落默认，其余字段保留。"""
    for key, (low, high) in INT_FIELD_RANGES.items():
        default = int(DEFAULTS[key])
        settings[key] = _normalize_int(settings.get(key), default, low, high)
    for key in BOOL_FIELDS:
        settings[key] = _normalize_bool(settings.get(key), bool(DEFAULTS[key]))
    settings["hotkey"] = _normalize_hotkey(settings.get("hotkey"), DEFAULTS["hotkey"])
    settings["file_search"] = _normalize_file_search(settings.get("file_search"))
    return settings


def _default_builtin() -> dict:
    """返回自建索引配置默认值的独立副本。"""
    return {key: list(value) for key, value in FILE_SEARCH_BUILTIN_DEFAULTS.items()}


def _default_file_search() -> dict:
    """返回文件搜索配置默认值的独立副本（含嵌套 builtin）。"""
    return {
        "mode": FILE_SEARCH_DEFAULTS["mode"],
        "max_results": FILE_SEARCH_DEFAULTS["max_results"],
        "builtin": _default_builtin(),
    }


def _default_settings() -> dict:
    """返回默认配置的独立副本，避免调用方改动嵌套的 file_search。"""
    result = dict(DEFAULTS)
    result["file_search"] = _default_file_search()
    return result


def _clean_string_list(value) -> list[str] | None:
    """把字符串列表规范化为去空白、去空项的新列表；非列表或含非字符串项返回 None。"""
    if not isinstance(value, (list, tuple)):
        return None
    cleaned: list[str] = []
    for item in value:
        if not isinstance(item, str):
            return None
        text = item.strip()
        if text:
            cleaned.append(text)
    return cleaned


def normalize_builtin_config(value) -> dict:
    """补齐并归一化自建索引配置：三字段必须是字符串列表，非法值回退默认值。"""
    result = _default_builtin()
    if not isinstance(value, dict):
        return result
    for key in ("roots", "exclude_names", "exclude_paths"):
        if key in value:
            cleaned = _clean_string_list(value[key])
            if cleaned is not None:
                result[key] = cleaned
    return result


def _normalize_file_search(value) -> dict:
    """补齐旧配置缺少的文件搜索字段，并丢弃非法值。"""
    result = _default_file_search()
    if not isinstance(value, dict):
        return result
    mode = value.get("mode")
    if mode in FILE_SEARCH_MODES:
        result["mode"] = mode
    max_results = value.get("max_results")
    low, high = FILE_SEARCH_MAX_RANGE
    if isinstance(max_results, int) and not isinstance(max_results, bool):
        if low <= max_results <= high:
            result["max_results"] = max_results
    result["builtin"] = normalize_builtin_config(value.get("builtin"))
    return result


def load_config() -> dict:
    config = _default_settings()
    if CONFIG_PATH.exists():
        try:
            data = json.loads(CONFIG_PATH.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                for key, value in data.items():
                    if key in DEFAULTS:
                        config[key] = value
                config = _normalize_settings(config)
        except (OSError, ValueError):
            pass
    else:
        config = _normalize_settings(config)
    return config


def ensure_config_template() -> None:
    if not CONFIG_PATH.exists():
        APP_DIR.mkdir(parents=True, exist_ok=True)
        CONFIG_PATH.write_text(
            json.dumps(_default_settings(), indent=2, ensure_ascii=False), encoding="utf-8"
        )


def write_config_atomic(settings: dict, path: Path | None = None) -> None:
    """原子写入配置：合并已有文件里的其他键，写同目录临时文件后 os.replace。"""
    target = Path(path) if path is not None else CONFIG_PATH
    merged: dict = {}
    if target.exists():
        try:
            existing = json.loads(target.read_text(encoding="utf-8"))
            if isinstance(existing, dict):
                merged.update(existing)
        except (OSError, ValueError):
            pass
    merged.update(
        {
            k: _normalize_file_search(v) if k == "file_search" else v
            for k, v in settings.items()
            if k in DEFAULTS
        }
    )
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=".config-", suffix=".tmp", dir=str(target.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as tmp:
            json.dump(merged, tmp, indent=2, ensure_ascii=False)
            tmp.flush()
            os.fsync(tmp.fileno())
        os.replace(tmp_name, target)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def load_recency() -> dict[str, int]:
    if not STATE_PATH.exists():
        return {}
    try:
        data = json.loads(STATE_PATH.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            return {}
        recency = data.get("recency")
        if not isinstance(recency, dict):
            return {}
        result: dict[str, int] = {}
        for key, value in recency.items():
            if isinstance(value, bool):
                continue
            try:
                result[str(key)] = int(value)
            except (TypeError, ValueError, OverflowError):
                continue
        return result
    except (OSError, ValueError):
        pass
    return {}


def record_use(key: str) -> None:
    recency = load_recency()
    recency[key] = recency.get(key, 0) + 1
    APP_DIR.mkdir(parents=True, exist_ok=True)
    STATE_PATH.write_text(json.dumps({"recency": recency}, ensure_ascii=False, indent=2), encoding="utf-8")
