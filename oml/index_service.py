"""自建索引服务：管理索引生命周期、启动策略、目录监听与增量变化处理。"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timedelta
import os
import threading
import time

from . import config
from .indexer import FileIndex, IndexRescanError
from .watcher import ChangeCoalescer, DirectoryWatcher

# 上次全量扫描超过这个时长后，下次需要时重新做一次全量扫描。
FULL_SCAN_MAX_AGE = timedelta(hours=24)
# 增量维护线程每轮最多处理的脏目录/子树数量。
MAINTENANCE_BATCH = 1000
# 维护线程检查变化的间隔（秒）。
MAINTENANCE_INTERVAL = 1.0
# 同一路径增量重扫失败后的最大重排次数，超过后计入错误并放弃。
MAX_MAINTENANCE_RETRIES = 3
# 同一根目录的监听死亡后，两次重启尝试之间的最小间隔（秒）。
WATCH_RESTART_BACKOFF = 10.0


@dataclass(frozen=True)
class ServiceStatus:
    """自建索引服务当前状态快照。"""

    entries: int = 0
    dirs: int = 0
    files: int = 0
    scanning: bool = False
    watching: bool = False
    active: bool = False
    last_scan_iso: str | None = None
    errors: int = 0


class IndexService:
    """自建文件索引服务，可脱离界面单独构造和测试。"""

    def __init__(self, builtin_config, data_dir):
        self._builtin = config.normalize_builtin_config(builtin_config)
        self.data_dir = os.path.abspath(
            os.path.expanduser(os.path.expandvars(str(data_dir)))
        )
        self._lock = threading.RLock()
        self._index: FileIndex | None = None
        self._started = False
        self._active = False
        self._force_full_scan = False
        self._pending_full_scan = False
        self._watch_errors = 0
        self._maintenance_errors = 0
        self._retry_counts: dict[str, int] = {}
        self._watch_restart_times: dict[str, float] = {}
        self._watchers: list[DirectoryWatcher] = []
        self._coalescer: ChangeCoalescer | None = None
        self._maintenance_thread: threading.Thread | None = None
        self._maintenance_stop = threading.Event()

    # ------------------------------------------------------------------
    # 生命周期

    def _new_index(self) -> FileIndex:
        roots = self._builtin.get("roots") or None
        return FileIndex(
            data_dir=self.data_dir,
            roots=roots,
            exclude_names=self._builtin.get("exclude_names") or (),
            exclude_paths=self._builtin.get("exclude_paths") or (),
        )

    def start(self) -> None:
        """打开数据库（不扫描，也不启动监听线程）。"""
        with self._lock:
            if self._started and self._index is not None:
                return
            os.makedirs(self.data_dir, exist_ok=True)
            index = self._new_index()
            index.open()
            self._index = index
            self._started = True

    def activate(self) -> None:
        """启用自建索引：按需开始全量扫描并启动目录监听。"""
        with self._lock:
            self._active = True
        self.ensure_ready()

    def deactivate(self) -> None:
        """停用自建索引：停止监听并取消当前扫描，保留数据库连接。"""
        with self._lock:
            self._active = False
            # 停用期间监听已停止，此间的变化无人记录：下次启用时必须全量扫描，
            # 不能因为上次扫描还不到 24 小时就沿用旧索引。
            self._force_full_scan = True
        self._stop_runtime(close_index=False)

    def ensure_ready(self) -> None:
        """幂等地确保索引已打开、监听已启动、必要时后台开始全量扫描。"""
        with self._lock:
            self._active = True
            if not self._started or self._index is None:
                # 在锁内完成打开（只打开数据库，不扫描）。
                os.makedirs(self.data_dir, exist_ok=True)
                index = self._new_index()
                index.open()
                self._index = index
                self._started = True
            index = self._index
            assert index is not None
            stats = index.stats()
            force = self._force_full_scan
            need_scan = force or stats.last_scan_iso is None or self._scan_too_old(
                stats.last_scan_iso
            )
            if need_scan:
                if not stats.scanning:
                    try:
                        index.start_scan(progress=None)
                    except Exception:
                        self._force_full_scan = True
                    else:
                        self._force_full_scan = False
                        self._pending_full_scan = False
                        self._retry_counts.clear()
                else:
                    # 当前扫描忙时不吞掉请求，等它结束后由维护线程补一次全量扫描。
                    self._pending_full_scan = True
        # 逐根目录检查监听线程；死亡的单独重启并对该根目录补一次子树重扫。
        self._ensure_watchers(index)
        with self._lock:
            if self._maintenance_thread is None or not self._maintenance_thread.is_alive():
                self._start_maintenance_locked()

    @staticmethod
    def _scan_too_old(last_scan_iso: str | None) -> bool:
        if not last_scan_iso:
            return True
        try:
            then = datetime.fromisoformat(str(last_scan_iso))
        except ValueError:
            return True
        if then.tzinfo is None:
            then = then.astimezone()
        return datetime.now().astimezone() - then > FULL_SCAN_MAX_AGE

    def _make_watcher(
        self, index: FileIndex, root: str, coalescer: ChangeCoalescer
    ) -> DirectoryWatcher:
        def on_change(relative: str, base: str = root, coal=coalescer) -> None:
            if relative:
                path = (
                    relative
                    if os.path.isabs(relative)
                    else os.path.join(base, relative)
                )
                coal.add(path)

        return DirectoryWatcher(
            root,
            on_change,
            is_excluded=index.is_path_excluded,
            on_overflow=coalescer.mark_overflow,
            on_error=self._on_watch_error,
        )

    def _start_watchers_locked(self, index: FileIndex) -> None:
        old = self._watchers
        self._watchers = []
        self._watch_restart_times = {}
        for watcher in old:
            try:
                watcher.stop(timeout=1.0)
            except Exception:
                pass
        coalescer = ChangeCoalescer(
            root=None,
            is_excluded=index.is_path_excluded,
        )
        self._coalescer = coalescer
        for root in list(index.roots):
            watcher = self._make_watcher(index, root, coalescer)
            watcher.start()
            self._watchers.append(watcher)

    def _ensure_watchers(self, index: FileIndex) -> None:
        """逐根目录检查监听：死亡的按退避重启，并对该根目录做一次 rescan_tree。"""
        restart_roots: list[str] = []
        stop_old: list[DirectoryWatcher] = []
        with self._lock:
            if not self._started or self._index is not index:
                return
            if self._coalescer is None:
                self._start_watchers_locked(index)
                return
            coalescer = self._coalescer
            alive_by_key: dict[str, DirectoryWatcher] = {}
            for watcher in self._watchers:
                if watcher.is_alive():
                    alive_by_key.setdefault(os.path.normcase(watcher.root), watcher)
            roots = list(index.roots)
            root_keys = {os.path.normcase(root) for root in roots}
            new_watchers: list[DirectoryWatcher] = []
            now = time.monotonic()
            for root in roots:
                key = os.path.normcase(root)
                existing = alive_by_key.get(key)
                if existing is not None:
                    new_watchers.append(existing)
                    continue
                last = self._watch_restart_times.get(key)
                if last is not None and now - last < WATCH_RESTART_BACKOFF:
                    continue
                self._watch_restart_times[key] = now
                watcher = self._make_watcher(index, root, coalescer)
                watcher.start()
                new_watchers.append(watcher)
                restart_roots.append(root)
            for watcher in self._watchers:
                if os.path.normcase(watcher.root) not in root_keys:
                    stop_old.append(watcher)
            self._watchers = new_watchers
        for watcher in stop_old:
            try:
                watcher.stop(timeout=1.0)
            except Exception:
                pass
        for root in restart_roots:
            try:
                index.rescan_tree(root)
            except Exception:
                with self._lock:
                    self._maintenance_errors += 1

    def _on_watch_error(self, _message: str) -> None:
        with self._lock:
            self._watch_errors += 1

    def _start_maintenance_locked(self) -> None:
        self._maintenance_stop = threading.Event()
        stop = self._maintenance_stop
        thread = threading.Thread(
            target=self._maintenance_loop,
            args=(stop,),
            name="oml-index-maintenance",
            daemon=True,
        )
        self._maintenance_thread = thread
        thread.start()

    def _maintenance_loop(self, stop: threading.Event) -> None:
        while not stop.wait(MAINTENANCE_INTERVAL):
            if stop.is_set():
                break
            try:
                self._process_changes()
            except Exception:
                pass

    def _maybe_start_pending_scan(self, index: FileIndex) -> None:
        """溢出后待命的全量扫描：仅在当前没有扫描进行时启动，结束后再启动。"""
        with self._lock:
            if not self._pending_full_scan or not self._active:
                return
        try:
            if index.stats().scanning:
                return
            index.start_scan(progress=None)
        except Exception:
            return
        with self._lock:
            self._pending_full_scan = False
            self._force_full_scan = False
            self._retry_counts.clear()

    @staticmethod
    def _retry_key(path: str) -> str:
        return os.path.normcase(os.path.abspath(str(path)))

    def _clear_retry(self, path: str) -> None:
        key = self._retry_key(path)
        with self._lock:
            self._retry_counts.pop(key, None)

    def _handle_maintenance_failure(
        self, coalescer: ChangeCoalescer, path: str, index: FileIndex
    ) -> None:
        """增量重扫失败：同一路径最多重排 MAX_MAINTENANCE_RETRIES 次，之后计入错误放弃。"""
        key = self._retry_key(path)
        with self._lock:
            count = self._retry_counts.get(key, 0)
            if count < MAX_MAINTENANCE_RETRIES:
                self._retry_counts[key] = count + 1
                requeue = True
            else:
                self._retry_counts.pop(key, None)
                self._maintenance_errors += 1
                requeue = False
        if requeue:
            try:
                coalescer.add(path)
            except Exception:
                pass

    def _process_changes(self) -> None:
        with self._lock:
            if not self._active:
                return
            index = self._index
        if index is None:
            return
        self._maybe_start_pending_scan(index)
        self._ensure_watchers(index)
        with self._lock:
            coalescer = self._coalescer
        if coalescer is None:
            return
        batch = coalescer.take_batch(MAINTENANCE_BATCH)
        if batch.overflow:
            with self._lock:
                self._pending_full_scan = True
            return
        for path in batch.subtrees:
            try:
                if index.is_path_excluded(path):
                    self._clear_retry(path)
                    continue
                if os.path.isdir(path):
                    index.rescan_tree(path)
                elif not os.path.exists(path):
                    index.remove_subtree(path)
                # 存在但不是目录的文件：父目录已在 batch.dirs 中重扫，跳过。
                self._clear_retry(path)
            except Exception:
                self._handle_maintenance_failure(coalescer, path, index)
        for directory in batch.dirs:
            try:
                if index.is_path_excluded(directory):
                    self._clear_retry(directory)
                    continue
                if os.path.isdir(directory):
                    index.rescan_dir(directory)
                else:
                    index.remove_subtree(directory)
                self._clear_retry(directory)
            except Exception:
                self._handle_maintenance_failure(coalescer, directory, index)

    def rebuild(self) -> None:
        """立即开始一次非破坏性的全量重扫。"""
        self.ensure_ready()
        with self._lock:
            index = self._index
        if index is not None:
            index.start_scan(progress=None)
            with self._lock:
                self._pending_full_scan = False
                self._force_full_scan = False
                self._retry_counts.clear()

    def reconfigure(self, builtin_config) -> None:
        """范围或排除规则变化时关闭并重启运行时，然后强制全量扫描。"""
        normalized = config.normalize_builtin_config(builtin_config)
        with self._lock:
            if normalized == self._builtin:
                return
            self._builtin = normalized
            was_started = self._started
            was_active = self._active
        if not was_started:
            return
        self._stop_runtime(close_index=True)
        with self._lock:
            self._force_full_scan = True
            self._started = False
            self._index = None
        if was_started:
            self.start()
        if was_active:
            self.activate()

    # ------------------------------------------------------------------
    # 查询与状态

    def search(self, terms, limit: int):
        """在已打开索引中检索；未打开时按需初始化。"""
        with self._lock:
            index = self._index
        if index is None:
            self.ensure_ready()
            with self._lock:
                index = self._index
        if index is None:
            return []
        return index.search(terms, limit)

    def status(self) -> ServiceStatus:
        """返回当前计数、扫描/监视状态与错误数（不查询整表）。"""
        with self._lock:
            index = self._index
            watchers = list(self._watchers)
            active = self._active
            watch_errors = self._watch_errors + self._maintenance_errors
        if index is None:
            return ServiceStatus(active=active, watching=False, errors=watch_errors)
        stats = index.stats()
        watching = any(w.is_alive() for w in watchers)
        return ServiceStatus(
            entries=stats.entries,
            dirs=stats.dirs,
            files=stats.files,
            scanning=stats.scanning,
            watching=watching,
            active=active,
            last_scan_iso=stats.last_scan_iso,
            errors=getattr(stats, "errors", 0) + watch_errors,
        )

    # ------------------------------------------------------------------
    # 收尾

    def _stop_runtime(self, close_index: bool) -> None:
        with self._lock:
            watchers = list(self._watchers)
            self._watchers = []
            self._watch_restart_times = {}
            maintenance = self._maintenance_thread
            self._maintenance_thread = None
            maint_stop = self._maintenance_stop
            index = self._index
            coalescer = self._coalescer
            self._coalescer = None
        maint_stop.set()
        if maintenance is not None and maintenance.is_alive():
            maintenance.join(timeout=3.0)
        for watcher in watchers:
            try:
                watcher.stop(timeout=1.0)
            except Exception:
                pass
        if index is not None:
            try:
                index.cancel_scan()
                index.wait_idle(timeout=3.0)
            except Exception:
                pass
            if close_index:
                try:
                    index.close(timeout=1.0)
                except Exception:
                    pass
        if coalescer is not None:
            coalescer.mark_overflow()

    def shutdown(self) -> None:
        """停止监听、取消扫描、限时等待线程退出并关闭数据库。"""
        with self._lock:
            self._active = False
            self._started = False
            self._force_full_scan = False
            self._pending_full_scan = False
        self._stop_runtime(close_index=True)
        with self._lock:
            self._index = None
            self._watch_errors = 0
            self._maintenance_errors = 0
            self._retry_counts.clear()
            self._watch_restart_times = {}
