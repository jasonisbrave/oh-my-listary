"""文件搜索结果处理、后端选择、防抖查询线程与结果序号管理（不依赖 Tk）。"""

from __future__ import annotations

from dataclasses import dataclass
import queue
import threading
import time

from .everything import EverythingClient, FileHit
from .search import normalize_text

FILE_SEARCH_MODES = ("auto", "everything", "builtin")
FILE_SEARCH_DEFAULT_MAX = 8
FILE_SEARCH_MAX_LIMIT = (3, 30)


def split_terms(query: str) -> list[str]:
    """去掉零宽字符后按空白拆词。"""
    return normalize_text(str(query)).split()


def _score_file_term(term: str, name_l: str, parent_l: str) -> int | None:
    """单个词对文件名的得分；文件名命中高于父目录命中，前缀命中再加分。"""
    best: int | None = None
    if term in name_l:
        best = 1000 + (300 if name_l.startswith(term) else 0)
    if term in parent_l:
        path_score = 300
        if best is None or path_score > best:
            best = path_score
    return best


def rank_file_hits(
    terms: list[str], hits: list[FileHit], limit: int
) -> list[tuple[FileHit, int]]:
    """按词打分并排序：每个词都必须命中文件名或父目录，所有词得分求和。

    同分时文件排在文件夹前，名称短的在前，再按名称字母序。
    """
    clean_terms = [normalize_text(str(term)).casefold() for term in terms]
    clean_terms = [term for term in clean_terms if term]
    if not clean_terms or limit <= 0:
        return []
    scored: list[tuple[FileHit, int]] = []
    for hit in hits:
        name_l = hit.name.casefold()
        parent_l = hit.parent.casefold()
        total = 0
        matched_all = True
        for term in clean_terms:
            score = _score_file_term(term, name_l, parent_l)
            if score is None:
                matched_all = False
                break
            total += score
        if matched_all:
            scored.append((hit, total))
    scored.sort(
        key=lambda pair: (
            -pair[1],
            pair[0].is_dir,
            len(pair[0].name),
            pair[0].name.casefold(),
            pair[0].path.casefold(),
        )
    )
    return scored[:limit]


def select_backend(mode: str, everything_available: bool, builtin_available: bool) -> str | None:
    """后端选择集中在这里：auto 优先 Everything，其次自建索引。"""
    if mode == "everything":
        return "everything" if everything_available else None
    if mode == "builtin":
        return "builtin" if builtin_available else None
    if everything_available:
        return "everything"
    if builtin_available:
        return "builtin"
    return None


def shorten_parent(parent: str, max_length: int = 36) -> str:
    """父目录过长时保留盘符/根和末尾目录，从左侧省略。"""
    text = str(parent)
    if len(text) <= max_length:
        return text
    sep = "\\" if "\\" in text else "/"
    root = ""
    rest = text
    if len(text) >= 2 and text[1] == ":":
        root = text[:2]
        rest = text[2:].lstrip("\\/")
    elif text.startswith(("/", "\\")):
        root = sep
        rest = text.lstrip("\\/")
    parts = [part for part in rest.replace("/", sep).replace("\\", sep).split(sep) if part]
    if not parts:
        return text
    tail = [parts[-1]]
    for part in reversed(parts[:-1]):
        candidate_parts = [part] + tail
        prefix = (root if root.endswith(("\\", "/")) else root + sep) if root else ""
        candidate = prefix + "…" + sep + sep.join(candidate_parts)
        if len(candidate) <= max_length:
            tail = candidate_parts
        else:
            break
    prefix = (root if root.endswith(("\\", "/")) else root + sep) if root else ""
    return prefix + "…" + sep + sep.join(tail)


def format_file_row(hit: FileHit, max_parent_length: int = 36) -> str:
    """文件行：文件名 + 两个空格 + 父目录（过长从左侧省略）。"""
    if not hit.parent:
        return hit.name
    return f"{hit.name}  {shorten_parent(hit.parent, max_parent_length)}"


@dataclass(frozen=True)
class FileSearchResult:
    seq: int
    status: str  # "ok" | "error" | "unavailable"
    hits: tuple[FileHit, ...] = ()
    error: str = ""
    backend: str = ""
    partial: bool = False


class FileResultTracker:
    """跟踪当前查询序号：旧序号的结果一律丢弃，面板隐藏时序号失效。"""

    def __init__(self):
        self.seq = 0
        self.result: FileSearchResult | None = None

    def next_query(self) -> int:
        self.seq += 1
        self.result = None
        return self.seq

    def invalidate(self) -> None:
        self.seq += 1
        self.result = None

    def offer(self, result: FileSearchResult) -> bool:
        if result.seq != self.seq:
            return False
        self.result = result
        return True


def collect_debounced(first, poll, clock, debounce: float):
    """收集防抖窗口内的最新请求：每次新请求都把截止时间往后推 debounce 秒。

    ``poll(timeout)`` 返回新请求，或在等待超时/收到停止信号时返回 None。
    该函数是纯逻辑，测试可注入假的 poll 与时钟而无需真实等待。
    """
    latest = first
    deadline = clock() + debounce
    while True:
        now = clock()
        remaining = deadline - now
        if remaining <= 0:
            return latest
        item = poll(remaining)
        if item is None:
            return latest
        latest = item
        deadline = clock() + debounce


class FileSearchWorker:
    """单个守护线程：对查询防抖合并后调用 Everything 后端并把结果投递回面板队列。"""

    def __init__(
        self,
        post,
        *,
        debounce: float = 0.12,
        client_factory=None,
        builtin_available: bool = False,
        index_service=None,
    ):
        self._post = post
        self._debounce = float(debounce)
        self._client_factory = client_factory or EverythingClient
        self._builtin_available = bool(builtin_available)
        self._index_service = index_service
        self._requests: queue.Queue = queue.Queue()
        self._stopped = False
        self._started = False
        self._thread = threading.Thread(
            target=self._run, name="oml-file-search", daemon=True
        )

    def set_index_service(self, index_service) -> None:
        """设置自建索引服务；传入服务对象即视自建后端可用（即使仍在扫描）。"""
        self._index_service = index_service
        if index_service is not None:
            self._builtin_available = True

    def start(self) -> None:
        if self._started:
            return
        self._started = True
        self._thread.start()

    def submit(self, seq: int, query: str, mode: str, max_results: int) -> None:
        if self._stopped:
            return
        self._requests.put((int(seq), str(query), str(mode), int(max_results)))

    def stop(self) -> None:
        """请求线程结束；不 join、不阻塞调用线程。"""
        if self._stopped:
            return
        self._stopped = True
        self._requests.put(None)

    def _poll(self, timeout: float):
        try:
            return self._requests.get(timeout=timeout)
        except queue.Empty:
            return None

    def _run(self) -> None:
        client = None
        while not self._stopped:
            try:
                first = self._requests.get(timeout=0.2)
            except queue.Empty:
                continue
            if self._stopped or first is None:
                return
            request = collect_debounced(first, self._poll, time.monotonic, self._debounce)
            if self._stopped:
                return
            if client is None:
                try:
                    client = self._client_factory()
                except Exception:
                    client = None
            result = self._execute(request, client)
            try:
                self._post(result)
            except Exception:
                return

    def _execute(self, request, client) -> FileSearchResult:
        seq, query, mode, max_results = request
        try:
            everything_available = bool(client is not None and client.is_available())
        except Exception:
            everything_available = False
        builtin_available = self._index_service is not None or self._builtin_available
        backend = select_backend(mode, everything_available, builtin_available)
        if backend is None:
            return FileSearchResult(seq, "unavailable")
        terms = split_terms(query)
        if backend == "builtin":
            if self._index_service is None:
                return FileSearchResult(seq, "unavailable", backend="builtin")
            try:
                service = self._index_service
                service.ensure_ready()
                if not terms:
                    hits = []
                else:
                    hits = service.search(terms, int(max_results))
                partial = bool(getattr(service.status(), "scanning", False))
            except Exception as exc:
                return FileSearchResult(
                    seq, "error", error=str(exc), backend="builtin"
                )
            return FileSearchResult(
                seq,
                "ok",
                tuple(hits),
                backend="builtin",
                partial=partial,
            )
        try:
            candidates = client.search(query, max_results=max(int(max_results) * 4, 64))
        except Exception as exc:
            return FileSearchResult(seq, "error", error=str(exc), backend="everything")
        if not terms:
            return FileSearchResult(seq, "ok", (), backend="everything")
        ranked = rank_file_hits(terms, list(candidates), int(max_results))
        return FileSearchResult(
            seq,
            "ok",
            tuple(hit for hit, _score in ranked),
            backend="everything",
        )
