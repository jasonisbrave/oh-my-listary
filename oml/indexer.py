"""自建文件索引：迭代扫描目录、SQLite 持久化与按文件名检索（只用标准库）。"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime
import os
import sqlite3
import threading
import time

from . import win32api
from .everything import FileHit
from .filesearch import rank_file_hits, split_terms
from .search import normalize_text

SCHEMA_VERSION = 2
INDEX_FILENAME = "index.sqlite3"
FILE_ATTRIBUTE_REPARSE_POINT = 0x400
# 扫描时按目录批量提交，检索每次最多取这么多候选交给 rank_file_hits 排序。
CANDIDATE_FACTOR = 20
CANDIDATE_CAP = 2000
# 重启扫描时等待旧线程退出的上限；不为卡住的文件系统无限阻塞调用线程。
START_JOIN_TIMEOUT = 0.2
# close() 未显式给出超时时的有界等待时间。
DEFAULT_CLOSE_TIMEOUT = 3.0


class IndexRescanError(RuntimeError):
    """增量重扫目录失败且旧索引已保留，可稍后重试。"""

    def __init__(self, path: str, message: str | None = None):
        self.path = str(path)
        super().__init__(message or f"重扫目录未完成，已保留旧索引：{self.path}")


def _path_under(path: str, directory: str) -> bool:
    """判断路径是否等于 directory 或位于其下（用于保留失败目录的旧行）。"""
    if path == directory:
        return True
    prefix = directory if directory.endswith(os.sep) else directory + os.sep
    return path.startswith(prefix)


@dataclass(frozen=True)
class IndexStats:
    """索引统计快照。"""

    entries: int = 0
    dirs: int = 0
    files: int = 0
    scanning: bool = False
    last_scan_iso: str | None = None
    errors: int = 0
    last_scan_errors: int = 0


def is_reparse_point(st_file_attributes: int) -> bool:
    """判断文件属性是否带重解析点标记（junction、符号链接、卷挂载点等）。"""
    return bool(int(st_file_attributes or 0) & FILE_ATTRIBUTE_REPARSE_POINT)


def default_roots() -> list[str]:
    """返回所有本地固定磁盘的根目录（如 ``C:\\``）。"""
    mask = int(win32api.logical_drives())
    roots: list[str] = []
    for index in range(26):
        if not (mask & (1 << index)):
            continue
        root = f"{chr(65 + index)}:\\"
        try:
            if int(win32api.drive_type(root)) == win32api.DRIVE_FIXED:
                roots.append(root)
        except OSError:
            continue
    return roots


def _expand_path(path: str) -> str:
    """展开环境变量/用户目录，转绝对路径并规范化。"""
    text = os.path.expanduser(os.path.expandvars(str(path)))
    return os.path.abspath(text)


def _path_key(path: str) -> str:
    """用于排除规则比较的规范化路径键。"""
    return os.path.normcase(_expand_path(path))


def _path_within(path_key: str, base_key: str) -> bool:
    """判断已 normcase 的路径是否等于 base 或位于其下。"""
    if path_key == base_key:
        return True
    prefix = base_key if base_key.endswith(("\\", "/")) else base_key + os.sep
    return path_key.startswith(prefix)


def _like_escape(text: str) -> str:
    """转义 LIKE 模式中的通配符和转义符本身。"""
    return text.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")


class FileIndex:
    """自建文件名索引，后台扫描、持久化并可并发检索。"""

    def __init__(
        self,
        data_dir,
        roots=None,
        exclude_names=(),
        exclude_paths=(),
    ):
        self.data_dir = os.path.abspath(os.path.expanduser(str(data_dir)))
        raw_roots = list(roots) if roots else []
        if raw_roots:
            self.roots = [_expand_path(root) for root in raw_roots if str(root).strip()]
        else:
            self.roots = default_roots()
        self.exclude_names = {
            normalize_text(str(name)).strip().casefold()
            for name in (exclude_names or ())
            if str(name).strip()
        }
        self.exclude_paths = [
            _path_key(path)
            for path in (exclude_paths or ())
            if str(path).strip()
        ]

        self._lock = threading.RLock()
        self._conn: sqlite3.Connection | None = None
        self._stop = threading.Event()
        self._scanning = False
        self._errors = 0
        self._last_scan_errors = 0
        self._thread: threading.Thread | None = None
        self._scan_threads: list[threading.Thread] = []
        self._latest_scan_id = 0
        self._counts = {"entries": 0, "dirs": 0, "files": 0}

    # ------------------------------------------------------------------
    # 打开 / 关闭

    def open(self) -> None:
        """打开或新建 ``<data_dir>/index.sqlite3``。"""
        with self._lock:
            if self._conn is not None:
                return
            os.makedirs(self.data_dir, exist_ok=True)
            db_path = os.path.join(self.data_dir, INDEX_FILENAME)
            conn = sqlite3.connect(db_path, timeout=30, check_same_thread=False)
            try:
                conn.execute("PRAGMA journal_mode=WAL")
                conn.execute("PRAGMA synchronous=NORMAL")
                version = conn.execute("PRAGMA user_version").fetchone()[0]
                if int(version) != SCHEMA_VERSION:
                    conn.execute("DROP TABLE IF EXISTS entries")
                    conn.execute("DROP TABLE IF EXISTS meta")
                    self._create_schema(conn)
                    conn.execute(f"PRAGMA user_version={SCHEMA_VERSION}")
                    conn.commit()
                else:
                    self._create_schema(conn)
                    conn.commit()
            except Exception:
                conn.close()
                raise
            self._conn = conn
            row = conn.execute("SELECT value FROM meta WHERE key='last_errors'").fetchone()
            self._errors = int(row[0]) if row else 0
            row = conn.execute(
                "SELECT value FROM meta WHERE key='last_scan_errors'"
            ).fetchone()
            try:
                self._last_scan_errors = int(row[0]) if row else 0
            except (TypeError, ValueError):
                self._last_scan_errors = 0
            scan_row = conn.execute("SELECT value FROM meta WHERE key='scan_id'").fetchone()
            try:
                self._latest_scan_id = int(scan_row[0]) if scan_row else 0
            except (TypeError, ValueError):
                self._latest_scan_id = 0
            self._refresh_counts_locked()

    def _refresh_counts_locked(self) -> None:
        """从数据库一次性重算内存计数（仅在打开、扫描结束或子树重扫后调用）。"""
        conn = self._conn
        if conn is None:
            return
        row = conn.execute(
            "SELECT COUNT(*), "
            "COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0), "
            "COALESCE(SUM(CASE WHEN is_dir=0 THEN 1 ELSE 0 END), 0) "
            "FROM entries"
        ).fetchone()
        self._counts = {
            "entries": int(row[0] or 0),
            "dirs": int(row[1] or 0),
            "files": int(row[2] or 0),
        }

    @staticmethod
    def _subtree_bounds(directory: str) -> tuple[str, str, str]:
        directory = os.path.abspath(str(directory))
        prefix = directory if directory.endswith(os.sep) else directory + os.sep
        return directory, prefix, prefix + "\U0010ffff"

    def _set_failed_subtrees_locked(
        self, conn: sqlite3.Connection, failed_dirs: list[str]
    ) -> None:
        """把需要保留旧行的失败目录写入连接级临时表，供清理旧行时排除。"""
        conn.execute("DELETE FROM failed_subtree")
        if failed_dirs:
            conn.executemany(
                "INSERT INTO failed_subtree (dir, prefix, upper) VALUES (?, ?, ?)",
                [self._subtree_bounds(path) for path in failed_dirs],
            )

    def record_error(self, count: int = 1) -> None:
        """由上层在增量重试放弃等情况累计错误数。"""
        with self._lock:
            self._errors += max(1, int(count))

    @staticmethod
    def _create_schema(conn: sqlite3.Connection) -> None:
        conn.execute(
            "CREATE TABLE IF NOT EXISTS entries ("
            "path TEXT PRIMARY KEY, "
            "name TEXT NOT NULL, "
            "parent TEXT NOT NULL, "
            "is_dir INTEGER NOT NULL, "
            "bucket TEXT NOT NULL, "
            "name_cf TEXT NOT NULL, "
            "scan_id INTEGER NOT NULL DEFAULT 0)"
        )
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_entries_name_cf ON entries(name_cf)"
        )
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_entries_bucket_name "
            "ON entries(bucket, name_cf)"
        )
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_entries_parent ON entries(parent)"
        )
        conn.execute(
            "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)"
        )
        conn.execute(
            "CREATE TEMP TABLE IF NOT EXISTS failed_subtree ("
            "dir TEXT NOT NULL, prefix TEXT NOT NULL, upper TEXT NOT NULL)"
        )

    def close(self, timeout: float | None = None) -> bool:
        """取消扫描、有界等待后台线程退出并关闭数据库连接。

        返回是否所有后台扫描线程都已退出；超过 ``timeout`` 仍未退出的线程
        保持 daemon，之后对已关闭连接的使用会安全失败。
        """
        self.cancel_scan()
        wait = DEFAULT_CLOSE_TIMEOUT if timeout is None else max(0.0, float(timeout))
        deadline = time.monotonic() + wait
        with self._lock:
            threads = [t for t in self._scan_threads if t.is_alive()]
            latest = self._thread
        if latest is not None and latest.is_alive() and latest not in threads:
            threads.append(latest)
        for thread in threads:
            remaining = deadline - time.monotonic()
            if remaining > 0:
                thread.join(remaining)
        alive = any(thread.is_alive() for thread in threads)
        with self._lock:
            conn = self._conn
            self._conn = None
            if conn is not None:
                try:
                    conn.close()
                except Exception:
                    pass
            self._scanning = False
        return not alive

    def __enter__(self) -> "FileIndex":
        self.open()
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        self.close()

    def _require_conn(self) -> sqlite3.Connection:
        if self._conn is None:
            raise RuntimeError("索引尚未打开")
        return self._conn

    # ------------------------------------------------------------------
    # 扫描

    def start_scan(self, rebuild: bool = False, progress=None) -> None:
        """启动后台全量扫描线程。

        ``rebuild`` 参数为兼容旧接口保留：现在每次全量扫描都使用新的
        ``scan_id`` 写入条目，扫描正常结束后删除所有更早扫描留下的旧行，
        因此不再需要先清空表；扫描期间仍可检索已有条目。
        """
        del rebuild
        with self._lock:
            self._require_conn()
            old_thread = self._thread
            if old_thread is not None and old_thread.is_alive():
                self._stop.set()
        if old_thread is not None and old_thread.is_alive():
            # 只做很短的有界等待，避免慢文件系统阻塞调用线程（如 Tk 主线程的 rebuild）。
            old_thread.join(START_JOIN_TIMEOUT)
        with self._lock:
            conn = self._require_conn()
            self._latest_scan_id += 1
            scan_id = self._latest_scan_id
            conn.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('scan_id', ?)",
                (str(scan_id),),
            )
            conn.commit()
            self._stop = threading.Event()
            self._scanning = True
            self._errors = 0
            stop = self._stop
            thread = threading.Thread(
                target=self._scan_worker,
                args=(scan_id, progress, stop),
                name="oml-index-scan",
                daemon=True,
            )
            self._thread = thread
            self._scan_threads = [t for t in self._scan_threads if t.is_alive()]
            self._scan_threads.append(thread)
            thread.start()

    def cancel_scan(self) -> None:
        """请求扫描尽快停止。"""
        self._stop.set()

    def wait_idle(self, timeout: float | None = None) -> bool:
        """等待后台扫描结束；在 timeout 内结束返回 True。"""
        thread = self._thread
        if thread is not None and thread.is_alive():
            thread.join(timeout)
        if thread is not None and thread.is_alive():
            return False
        with self._lock:
            return not self._scanning

    def _is_excluded_path(self, path_key: str) -> bool:
        return any(_path_within(path_key, base) for base in self.exclude_paths)

    def is_path_excluded(self, path: str) -> bool:
        """判断路径本身或其任一层目录名/路径是否命中排除规则。"""
        raw = str(path)
        if self._is_excluded_path(_path_key(raw)):
            return True
        normalized = _expand_path(raw)
        for part in normalized.replace("/", "\\").split("\\"):
            if not part or (len(part) == 2 and part.endswith(":")):
                continue
            name_key = normalize_text(part).strip().casefold()
            if name_key and name_key in self.exclude_names:
                return True
        return False

    def _collect_directory(
        self,
        directory: str,
        stop: threading.Event | None = None,
    ):
        """迭代扫描单个目录，返回待写入行、子目录和本次计数。"""
        rows: list[tuple[str, str, str, int, str, str]] = []
        subdirs: list[str] = []
        dirs_inc = 0
        files_inc = 0
        errors = 0
        completed = True
        cancelled = False
        try:
            with os.scandir(directory) as iterator:
                for entry in iterator:
                    if stop is not None and stop.is_set():
                        completed = False
                        cancelled = True
                        break
                    name = entry.name
                    name_key = normalize_text(name).casefold()
                    entry_path = entry.path
                    if self._is_excluded_path(_path_key(entry_path)):
                        continue
                    try:
                        if entry.is_symlink():
                            # 符号链接文件不收录，链接目录不进入。
                            continue
                        if entry.is_dir(follow_symlinks=False):
                            if name_key in self.exclude_names:
                                # 目录名命中排除规则：整棵子树不进。
                                continue
                            attrs = getattr(
                                entry.stat(follow_symlinks=False),
                                "st_file_attributes",
                                0,
                            )
                            if is_reparse_point(attrs):
                                # junction / 卷挂载点等不进入，避免循环和重复索引。
                                continue
                            parent = os.path.dirname(entry_path)
                            rows.append(
                                (entry_path, name, parent, 1, name_key[:1], name_key)
                            )
                            subdirs.append(entry_path)
                            dirs_inc += 1
                        elif entry.is_file(follow_symlinks=False):
                            parent = os.path.dirname(entry_path)
                            rows.append(
                                (entry_path, name, parent, 0, name_key[:1], name_key)
                            )
                            files_inc += 1
                    except OSError:
                        errors += 1
                        continue
        except OSError:
            errors += 1
            completed = False
        return rows, subdirs, dirs_inc, files_inc, errors, completed, cancelled

    def _scan_worker(self, scan_id: int, progress, stop: threading.Event) -> None:
        dirs_count = 0
        files_count = 0
        errors = 0
        cancelled = False
        failed_dirs: list[str] = []
        try:
            stack = list(reversed(self.roots))
            while stack and not stop.is_set():
                directory = stack.pop()
                dir_key = _path_key(directory)
                if self._is_excluded_path(dir_key):
                    continue
                (
                    rows,
                    subdirs,
                    dirs_inc,
                    files_inc,
                    errors_inc,
                    completed,
                    was_cancelled,
                ) = self._collect_directory(directory, stop)
                dirs_count += dirs_inc
                files_count += files_inc
                errors += errors_inc
                if was_cancelled or stop.is_set():
                    cancelled = True
                    break
                if not completed:
                    # 目录打不开或读取中途失败：记住该目录，清理旧行时保留其旧条目。
                    failed_dirs.append(directory)
                if completed and rows:
                    with self._lock:
                        conn = self._conn
                        if conn is None or scan_id != self._latest_scan_id:
                            cancelled = True
                            break
                        conn.executemany(
                            "INSERT OR REPLACE INTO entries "
                            "(path, name, parent, is_dir, bucket, name_cf, scan_id) "
                            "VALUES (?, ?, ?, ?, ?, ?, ?)",
                            [row + (scan_id,) for row in rows],
                        )
                        conn.commit()
                        self._errors = errors
                        self._counts = {
                            "entries": dirs_count + files_count,
                            "dirs": dirs_count,
                            "files": files_count,
                        }
                elif not completed:
                    with self._lock:
                        if scan_id == self._latest_scan_id:
                            self._errors = errors
                for subdir in subdirs:
                    stack.append(subdir)
                if progress is not None:
                    progress(dirs_count + files_count, dirs_count, files_count, errors)

            if stop.is_set():
                cancelled = True
            with self._lock:
                conn = self._conn
                latest = scan_id == self._latest_scan_id
                if latest:
                    self._errors = errors
                if conn is not None and not cancelled and not stop.is_set() and latest:
                    # 全量扫描完整结束：删除更早扫描留下的条目，
                    # 但枚举失败的目录及其后代保留旧行，等待下次成功扫描。
                    with conn:
                        self._set_failed_subtrees_locked(conn, failed_dirs)
                        if failed_dirs:
                            conn.execute(
                                "DELETE FROM entries WHERE scan_id < ? AND NOT EXISTS ("
                                "SELECT 1 FROM failed_subtree f "
                                "WHERE entries.path = f.dir "
                                "OR (entries.path >= f.prefix AND entries.path < f.upper))",
                                (scan_id,),
                            )
                        else:
                            conn.execute(
                                "DELETE FROM entries WHERE scan_id < ?", (scan_id,)
                            )
                        finished = (
                            datetime.now().astimezone().isoformat(timespec="seconds")
                        )
                        for key, value in (
                            ("last_scan_iso", finished),
                            ("last_errors", str(errors)),
                            ("last_scan_errors", str(len(failed_dirs))),
                        ):
                            conn.execute(
                                "INSERT OR REPLACE INTO meta (key, value) VALUES (?, ?)",
                                (key, value),
                            )
                    self._last_scan_errors = len(failed_dirs)
                    self._refresh_counts_locked()
                    if progress is not None:
                        progress(dirs_count + files_count, dirs_count, files_count, errors)
                elif conn is not None:
                    # 取消或旧扫描被新扫描取代后：按实际数据库内容恢复计数。
                    self._refresh_counts_locked()
        except Exception:
            with self._lock:
                if scan_id == self._latest_scan_id:
                    self._errors = errors + 1
                    if self._conn is not None:
                        try:
                            self._refresh_counts_locked()
                        except Exception:
                            pass
        finally:
            with self._lock:
                if scan_id == self._latest_scan_id:
                    self._scanning = False
                try:
                    self._scan_threads.remove(threading.current_thread())
                except ValueError:
                    pass

    # ------------------------------------------------------------------
    # 统计与检索

    def stats(self) -> IndexStats:
        """返回当前索引入库数量、扫描状态与错误数。"""
        with self._lock:
            conn = self._require_conn()
            last_row = conn.execute(
                "SELECT value FROM meta WHERE key='last_scan_iso'"
            ).fetchone()
            return IndexStats(
                entries=int(self._counts["entries"]),
                dirs=int(self._counts["dirs"]),
                files=int(self._counts["files"]),
                scanning=bool(self._scanning),
                last_scan_iso=str(last_row[0]) if last_row else None,
                errors=int(self._errors),
                last_scan_errors=int(self._last_scan_errors),
            )

    # ------------------------------------------------------------------
    # 增量更新

    def rescan_dir(self, path: str) -> int:
        """重扫目录的直属子项：先删除 parent=path 的旧行，再插入当前内容。

        目录枚举未完成时保持旧行不变并抛出 ``IndexRescanError``，由调用方重排重试。
        """
        directory = _expand_path(path)
        with self._lock:
            conn = self._require_conn()
            if self.is_path_excluded(directory) or not os.path.isdir(directory):
                rows = []
                dirs_inc = 0
                completed = True
            else:
                rows, _subdirs, dirs_inc, _files_inc, _errors, completed, _cancelled = (
                    self._collect_directory(directory)
                )
            if not completed:
                raise IndexRescanError(directory)
            scan_row = conn.execute(
                "SELECT COUNT(*), "
                "COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0) "
                "FROM entries WHERE parent=?",
                (directory,),
            ).fetchone()
            old_count = int(scan_row[0] or 0)
            old_dirs = int(scan_row[1] or 0)
            new_rows = rows
            new_count = len(new_rows)
            new_dirs = dirs_inc
            scan_id = self._latest_scan_id
            with conn:
                conn.execute("DELETE FROM entries WHERE parent=?", (directory,))
                if new_rows:
                    conn.executemany(
                        "INSERT OR REPLACE INTO entries "
                        "(path, name, parent, is_dir, bucket, name_cf, scan_id) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?)",
                        [row + (scan_id,) for row in new_rows],
                    )
            self._counts["entries"] += new_count - old_count
            self._counts["dirs"] += new_dirs - old_dirs
            self._counts["files"] += (new_count - new_dirs) - (old_count - old_dirs)
            return new_count

    def remove_subtree(self, path: str) -> tuple[int, int]:
        """按主键范围删除路径自身及其下所有已索引条目。

        返回 ``(删除的条目数, 其中目录数)``，并同步扣减内存计数。
        """
        directory = _expand_path(path)
        prefix = directory if directory.endswith(os.sep) else directory + os.sep
        upper = prefix + "\U0010ffff"
        with self._lock:
            conn = self._require_conn()
            row = conn.execute(
                "SELECT COUNT(*), "
                "COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0) "
                "FROM entries WHERE path = ? OR (path >= ? AND path < ?)",
                (directory, prefix, upper),
            ).fetchone()
            old_count = int(row[0] or 0)
            old_dirs = int(row[1] or 0)
            with conn:
                conn.execute(
                    "DELETE FROM entries WHERE path = ? OR (path >= ? AND path < ?)",
                    (directory, prefix, upper),
                )
            self._counts["entries"] = max(0, self._counts["entries"] - old_count)
            self._counts["dirs"] = max(0, self._counts["dirs"] - old_dirs)
            self._counts["files"] = max(
                0, self._counts["files"] - (old_count - old_dirs)
            )
            return old_count, old_dirs

    def rescan_tree(self, path: str) -> int:
        """收集子树新内容后在一个事务里替换旧条目（不修改扫描元数据）。

        - 子树中个别子目录枚举失败：保留这些失败目录及其后代的旧行，其余正常替换。
        - 子树根目录本身未完成或打不开：整棵旧子树不动并抛出 ``IndexRescanError``。
        """
        root_path = _expand_path(path)
        if self.is_path_excluded(root_path) or not os.path.isdir(root_path):
            self.remove_subtree(root_path)
            return 0
        inserted = 0
        # 非配置根目录的子树根节点本身也应恢复为索引条目；配置根与全量扫描一致不入库。
        root_key = _path_key(root_path)
        configured_roots = {_path_key(item) for item in self.roots}
        root_row = None
        if root_key not in configured_roots:
            try:
                root_stat = os.lstat(root_path)
            except OSError as exc:
                raise IndexRescanError(root_path) from exc
            attrs = getattr(root_stat, "st_file_attributes", 0)
            if is_reparse_point(attrs):
                self.remove_subtree(root_path)
                return 0
            name = os.path.basename(root_path.rstrip("\\/"))
            name_key = normalize_text(name).casefold()
            if name and name_key not in self.exclude_names:
                parent = os.path.dirname(root_path)
                root_row = (root_path, name, parent, 1, name_key[:1], name_key)

        new_rows: list[tuple[str, str, str, int, str, str]] = []
        failed_dirs: list[str] = []
        errors_found = 0
        stack = [root_path]
        while stack:
            directory = stack.pop()
            if self._is_excluded_path(_path_key(directory)):
                continue
            rows, subdirs, _d, _f, errs, completed, _c = self._collect_directory(
                directory
            )
            errors_found += errs
            if not completed:
                if directory == root_path:
                    raise IndexRescanError(root_path)
                failed_dirs.append(directory)
                continue
            new_rows.extend(rows)
            stack.extend(subdirs)

        if failed_dirs:
            new_rows = [
                row
                for row in new_rows
                if not any(_path_under(row[0], failed) for failed in failed_dirs)
            ]
        all_new = ([root_row] if root_row is not None else []) + new_rows

        directory, prefix, upper = self._subtree_bounds(root_path)
        failed_exists = (
            "EXISTS (SELECT 1 FROM failed_subtree f "
            "WHERE entries.path = f.dir "
            "OR (entries.path >= f.prefix AND entries.path < f.upper))"
        )
        with self._lock:
            conn = self._require_conn()
            scan_id = self._latest_scan_id
            with conn:
                self._set_failed_subtrees_locked(conn, failed_dirs)
                totals = conn.execute(
                    "SELECT COUNT(*), "
                    "COALESCE(SUM(CASE WHEN is_dir=1 THEN 1 ELSE 0 END), 0), "
                    f"COALESCE(SUM(CASE WHEN {failed_exists} THEN 1 ELSE 0 END), 0), "
                    "COALESCE(SUM(CASE WHEN is_dir=1 AND "
                    f"{failed_exists} THEN 1 ELSE 0 END), 0) "
                    "FROM entries WHERE path = ? "
                    "OR (path >= ? AND path < ?)",
                    (directory, prefix, upper),
                ).fetchone()
                old_count = int(totals[0] or 0)
                old_dirs = int(totals[1] or 0)
                preserved_count = int(totals[2] or 0)
                preserved_dirs = int(totals[3] or 0)
                if failed_dirs:
                    conn.execute(
                        "DELETE FROM entries WHERE (path = ? "
                        "OR (path >= ? AND path < ?)) AND NOT "
                        f"{failed_exists}",
                        (directory, prefix, upper),
                    )
                else:
                    conn.execute(
                        "DELETE FROM entries WHERE path = ? "
                        "OR (path >= ? AND path < ?)",
                        (directory, prefix, upper),
                    )
                if all_new:
                    conn.executemany(
                        "INSERT OR REPLACE INTO entries "
                        "(path, name, parent, is_dir, bucket, name_cf, scan_id) "
                        "VALUES (?, ?, ?, ?, ?, ?, ?)",
                        [row + (scan_id,) for row in all_new],
                    )
            deleted_count = old_count - preserved_count
            deleted_dirs = old_dirs - preserved_dirs
            inserted_count = len(all_new)
            inserted_dirs = sum(1 for row in all_new if row[3])
            self._counts["entries"] = max(
                0, self._counts["entries"] + inserted_count - deleted_count
            )
            self._counts["dirs"] = max(
                0, self._counts["dirs"] + inserted_dirs - deleted_dirs
            )
            self._counts["files"] = max(
                0,
                self._counts["files"]
                + (inserted_count - inserted_dirs)
                - (deleted_count - deleted_dirs),
            )
            if failed_dirs or errors_found:
                self._errors += max(1, errors_found)
            inserted = inserted_count
        return inserted

    def search(self, terms, limit: int) -> list[FileHit]:
        """按文件名检索：所有词都须是不区分大小写的文件名子串。"""
        limit = int(limit)
        if limit <= 0:
            return []
        if isinstance(terms, str):
            raw_terms = split_terms(terms)
        else:
            raw_terms = [
                normalize_text(str(term)).strip().casefold()
                for term in (terms or ())
            ]
        clean_terms = [term for term in raw_terms if term]
        if not clean_terms:
            return []

        clauses = ["name_cf LIKE ? ESCAPE '\\'" for _ in clean_terms]
        params: list[object] = [
            f"%{_like_escape(term)}%" for term in clean_terms
        ]
        candidate_limit = min(CANDIDATE_CAP, max(limit, limit * CANDIDATE_FACTOR))
        sql = (
            "SELECT path, name, parent, is_dir FROM entries WHERE "
            + " AND ".join(clauses)
            + " LIMIT ?"
        )
        params.append(candidate_limit)
        with self._lock:
            conn = self._require_conn()
            rows = conn.execute(sql, params).fetchall()
        hits = [
            FileHit(
                path=str(path),
                name=str(name),
                parent=str(parent),
                is_dir=bool(is_dir),
            )
            for path, name, parent, is_dir in rows
        ]
        ranked = rank_file_hits(clean_terms, hits, limit)
        return [hit for hit, _score in ranked]
