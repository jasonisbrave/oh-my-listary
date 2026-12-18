"""设置窗口表单字段的校验与映射（纯逻辑，不依赖 Tk）。"""

from __future__ import annotations

from .config import (
    FILE_SEARCH_BUILTIN_DEFAULTS,
    FILE_SEARCH_DEFAULTS,
    FILE_SEARCH_MAX_RANGE,
    FILE_SEARCH_MODES,
)
from .hotkey import parse_hotkey

# 数值字段的合法范围（闭区间）。
RANGES = {
    "double_ctrl_ms": (100, 1000),
    "width": (400, 1600),
    "font_size": (8, 32),
    "max_results": (3, 50),
}

LABELS = {
    "double_ctrl_ms": "双击间隔（毫秒）",
    "width": "面板宽度",
    "font_size": "字体大小",
    "max_results": "最多结果数",
}

BOOL_FIELDS = ("double_ctrl", "show_process", "topmost")
FILE_SEARCH_MODE_LABEL = "文件搜索模式"
FILE_SEARCH_MAX_LABEL = "文件搜索最多显示条数"
BUILTIN_LIST_LABELS = {
    "roots": "索引根目录",
    "exclude_names": "排除目录名",
    "exclude_paths": "排除路径",
}
BUILTIN_RAW_KEYS = {
    "roots": "file_search_roots",
    "exclude_names": "file_search_exclude_names",
    "exclude_paths": "file_search_exclude_paths",
}


def _validate_string_list(label: str, value) -> tuple[list[str] | None, str | None]:
    """校验表单里的字符串列表：必须为列表且每项是字符串，去空白项。"""
    if not isinstance(value, (list, tuple)):
        return None, f"{label}必须是字符串列表"
    result: list[str] = []
    for item in value:
        if not isinstance(item, str):
            return None, f"{label}必须是字符串列表"
        text = item.strip()
        if text:
            result.append(text)
    return result, None


def validate_settings_input(raw: dict) -> tuple[dict | None, dict[str, str]]:
    """校验表单原始输入（字符串/布尔），返回 (配置补丁或 None, 字段错误表)。"""
    errors: dict[str, str] = {}
    patch: dict = {}

    hotkey = str(raw.get("hotkey", "")).strip()
    try:
        parse_hotkey(hotkey)
        patch["hotkey"] = hotkey
    except Exception as exc:
        errors["hotkey"] = f"热键组合无效：{exc}"

    for name, (low, high) in RANGES.items():
        value = raw.get(name)
        try:
            if isinstance(value, bool):
                raise ValueError
            number = int(str(value).strip()) if isinstance(value, str) else int(value)
        except (TypeError, ValueError):
            errors[name] = f"{LABELS[name]}必须是 {low}–{high} 的整数"
            continue
        if not (low <= number <= high):
            errors[name] = f"{LABELS[name]}必须在 {low}–{high} 之间"
            continue
        patch[name] = number

    for name in BOOL_FIELDS:
        patch[name] = bool(raw.get(name))

    # 文件搜索字段：旧调用方（不带这些键）保持原有补丁结构不变。
    builtin_raw_keys = tuple(BUILTIN_RAW_KEYS.values())
    has_file_search = (
        "file_search_mode" in raw
        or "file_search_max_results" in raw
        or "file_search_builtin" in raw
        or any(key in raw for key in builtin_raw_keys)
    )
    if has_file_search:
        mode = str(raw.get("file_search_mode", FILE_SEARCH_DEFAULTS["mode"])).strip()
        if mode not in FILE_SEARCH_MODES:
            errors["file_search_mode"] = (
                f"{FILE_SEARCH_MODE_LABEL}无效，可选值：{' / '.join(FILE_SEARCH_MODES)}"
            )
        low, high = FILE_SEARCH_MAX_RANGE
        raw_max = raw.get(
            "file_search_max_results", str(FILE_SEARCH_DEFAULTS["max_results"])
        )
        try:
            if isinstance(raw_max, bool):
                raise ValueError
            number = int(str(raw_max).strip()) if isinstance(raw_max, str) else int(raw_max)
        except (TypeError, ValueError):
            errors["file_search_max_results"] = (
                f"{FILE_SEARCH_MAX_LABEL}必须是 {low}–{high} 的整数"
            )
        else:
            if not (low <= number <= high):
                errors["file_search_max_results"] = (
                    f"{FILE_SEARCH_MAX_LABEL}必须在 {low}–{high} 之间"
                )

        builtin_patch: dict | None = None
        builtin_sources: list[tuple[str, str, object]] = []
        if "file_search_builtin" in raw:
            nested = raw.get("file_search_builtin")
            if not isinstance(nested, dict):
                errors["file_search_builtin"] = "自建索引配置必须是字段字典"
            else:
                for field in ("roots", "exclude_names", "exclude_paths"):
                    if field in nested:
                        builtin_sources.append(
                            (field, f"file_search_builtin.{field}", nested[field])
                        )
        for field, raw_key in BUILTIN_RAW_KEYS.items():
            if raw_key in raw:
                builtin_sources.append((field, raw_key, raw[raw_key]))
        if builtin_sources:
            builtin_patch = {
                key: list(value) for key, value in FILE_SEARCH_BUILTIN_DEFAULTS.items()
            }
            for field, error_key, value in builtin_sources:
                label = BUILTIN_LIST_LABELS[field]
                cleaned, error = _validate_string_list(label, value)
                if error is not None:
                    errors[error_key] = error
                elif cleaned is not None:
                    builtin_patch[field] = cleaned

        if (
            "file_search_mode" not in errors
            and "file_search_max_results" not in errors
            and "file_search_builtin" not in errors
            and not any(key in errors for key in builtin_raw_keys)
            and not any(key.startswith("file_search_builtin.") for key in errors)
        ):
            file_patch = {"mode": mode, "max_results": number}
            if builtin_patch is not None:
                file_patch["builtin"] = builtin_patch
            patch["file_search"] = file_patch

    return (None if errors else patch), errors


def merge_settings(current: dict, patch: dict) -> dict:
    """把校验后的补丁合并进当前配置，返回新字典（不修改入参）。"""
    merged = dict(current)
    merged.update(patch)
    return merged
