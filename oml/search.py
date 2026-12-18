"""Fuzzy subsequence matching with sensible ranking bonuses."""

from __future__ import annotations

from .windows import WindowItem


def _subsequence_score(query: str, text: str) -> int | None:
    if not query:
        return 0
    query = query.lower()
    text = text.lower()
    direct = text.find(query)
    if direct >= 0:
        score = 1000 - direct
        if direct == 0:
            score += 200
        if direct > 0 and not text[direct - 1].isalnum():
            score += 120
        return score

    pos = 0
    score = 0
    streak = 0
    first = -1
    for ch in query:
        found = text.find(ch, pos)
        if found < 0:
            return None
        if first < 0:
            first = found
        if found == pos and pos > 0:
            streak += 1
            score += 6 + streak * 3
        else:
            streak = 0
            score += 2
        if found == 0 or not text[found - 1].isalnum():
            score += 12
        pos = found + 1
    return score - min(first, 40)


_ZERO_WIDTH_CHARS = "\u200b\u200c\u200d\u2060\ufeff"
_ZERO_WIDTH_TABLE = str.maketrans("", "", _ZERO_WIDTH_CHARS)


def _normalize(text: str) -> str:
    """去掉零宽字符（U+200B/200C/200D/2060/FEFF）。"""
    return text.translate(_ZERO_WIDTH_TABLE)


# 文件搜索复用同一套文本归一化规则。
normalize_text = _normalize


def score_window(query: str, item: WindowItem) -> int | None:
    query = _normalize(query)
    if not query.strip():
        return 0
    terms = query.split() or [""]
    fields = tuple(_normalize(value).strip() for value in (item.title, item.exe_name, item.class_name))
    total = 0
    for term in terms:
        best: int | None = None
        for value in fields:
            if not value:
                continue
            matched = _subsequence_score(term, value)
            if matched is not None and (best is None or matched > best):
                best = matched
        if best is None:
            return None
        total += best
    return total


def rank_windows(query: str, items: list[WindowItem], limit: int = 12) -> list[tuple[WindowItem, int]]:
    scored: list[tuple[WindowItem, int]] = []
    for item in items:
        score = score_window(query, item)
        if score is not None:
            scored.append((item, score))
    scored.sort(key=lambda pair: (-pair[1], pair[0].title.lower()))
    return scored[:limit]
