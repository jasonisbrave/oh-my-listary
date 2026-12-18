"""索引服务增量维护逻辑测试：使用假索引与临时目录，不启动真实监听或扫描。"""

from __future__ import annotations

from datetime import datetime
import os
from pathlib import Path
import tempfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest import mock

from oml.index_service import IndexService, MAINTENANCE_BATCH
from oml.indexer import FileIndex, IndexRescanError
from oml.watcher import ChangeCoalescer


class _FakeIndex:
    def __init__(self, *, scanning: bool = False):
        self.scanning = scanning
        self.roots: list[str] = []
        self.rescan_dir_calls: list[str] = []
        self.rescan_tree_calls: list[str] = []
        self.remove_subtree_calls: list[str] = []
        self.start_scan_calls: list[object] = []

    def stats(self):
        return SimpleNamespace(scanning=self.scanning)

    def is_path_excluded(self, _path: str) -> bool:
        return False

    def rescan_dir(self, path: str) -> int:
        self.rescan_dir_calls.append(path)
        return 0

    def rescan_tree(self, path: str) -> int:
        self.rescan_tree_calls.append(path)
        return 0

    def remove_subtree(self, path: str) -> tuple[int, int]:
        self.remove_subtree_calls.append(path)
        return 0, 0

    def start_scan(self, *, progress=None) -> None:
        self.start_scan_calls.append(progress)
        self.scanning = True


class IndexServiceMaintenanceTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "root"
        self.root.mkdir()
        self.service = IndexService({}, self.tmp / "data")
        self.service._active = True
        self.index = _FakeIndex()
        self.service._index = self.index
        self.service._coalescer = ChangeCoalescer()

    def test_maintenance_batch_is_1000(self):
        self.assertEqual(MAINTENANCE_BATCH, 1000)

    def test_existing_file_subtree_is_skipped_parent_rescanned(self):
        file_path = self.root / "present.txt"
        file_path.write_text("x", encoding="utf-8")
        self.service._coalescer.add(str(file_path))
        self.service._process_changes()
        self.assertEqual(self.index.rescan_dir_calls, [str(self.root)])
        self.assertEqual(self.index.rescan_tree_calls, [])
        self.assertEqual(self.index.remove_subtree_calls, [])

    def test_missing_file_subtree_is_removed_parent_rescanned(self):
        missing = self.root / "gone.txt"
        self.service._coalescer.add(str(missing))
        self.service._process_changes()
        self.assertEqual(self.index.rescan_dir_calls, [str(self.root)])
        self.assertEqual(self.index.remove_subtree_calls, [str(missing)])

    def test_directory_subtree_rescans_tree_and_parent_dir(self):
        subdir = self.root / "sub"
        subdir.mkdir()
        self.service._coalescer.add(str(subdir))
        self.service._process_changes()
        self.assertEqual(self.index.rescan_tree_calls, [str(subdir)])
        self.assertEqual(self.index.rescan_dir_calls, [str(self.root)])

    def test_overflow_during_scan_waits_until_scan_finishes(self):
        self.index.scanning = True
        self.service._coalescer.mark_overflow()
        self.service._process_changes()
        self.assertEqual(self.index.start_scan_calls, [])
        self.assertTrue(self.service._pending_full_scan)
        self.assertFalse(self.service._coalescer.overflowed)

        # 扫描仍在进行：继续保持待命，不重启扫描。
        self.service._process_changes()
        self.assertEqual(self.index.start_scan_calls, [])
        self.assertTrue(self.service._pending_full_scan)

        # 当前扫描结束后的下一轮维护才启动全量扫描，并清除标志。
        self.index.scanning = False
        self.service._process_changes()
        self.assertEqual(len(self.index.start_scan_calls), 1)
        self.assertFalse(self.service._pending_full_scan)

        self.service._process_changes()
        self.assertEqual(len(self.index.start_scan_calls), 1)


class _FreshFakeIndex(_FakeIndex):
    """上次全量扫描刚完成的假索引：仅按 24 小时规则不需要重扫。"""

    def stats(self):
        return SimpleNamespace(
            scanning=self.scanning,
            last_scan_iso=datetime.now().astimezone().isoformat(),
        )


class IndexServiceReactivationTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.service = IndexService({}, Path(self._tmp.name) / "data")
        self.service._started = True
        self.index = _FreshFakeIndex()
        self.service._index = self.index
        for name in ("_start_watchers_locked", "_start_maintenance_locked"):
            patcher = mock.patch.object(IndexService, name, lambda *args, **kwargs: None)
            patcher.start()
            self.addCleanup(patcher.stop)

    def test_fresh_index_within_24h_does_not_rescan(self):
        self.service.ensure_ready()
        self.assertEqual(self.index.start_scan_calls, [])

    def test_reactivate_after_deactivate_forces_full_scan(self):
        # 停用期间监听停止，变化无人记录：重新启用必须全量扫描，即使上次扫描很新。
        self.service.ensure_ready()
        self.service.deactivate()
        self.index.start_scan_calls.clear()
        self.service.ensure_ready()
        self.assertEqual(len(self.index.start_scan_calls), 1)


class _FailingTreeIndex(_FakeIndex):
    def __init__(self):
        super().__init__()
        self.errors = 0

    def stats(self):
        return SimpleNamespace(
            scanning=self.scanning,
            entries=0,
            dirs=0,
            files=0,
            last_scan_iso=None,
            errors=self.errors,
        )

    def rescan_tree(self, path: str) -> int:
        self.rescan_tree_calls.append(path)
        raise IndexRescanError(path)

    def record_error(self) -> None:
        self.errors += 1


class _FakeWatcher:
    created: list["_FakeWatcher"] = []

    def __init__(self, root, on_change, is_excluded=None, on_overflow=None, on_error=None):
        self.root = root
        self.alive = True
        self.stopped = False
        self.__class__.created.append(self)

    def start(self) -> None:
        self.alive = True

    def is_alive(self) -> bool:
        return self.alive

    def stop(self, timeout: float = 1.0) -> None:
        self.alive = False
        self.stopped = True


class _WatcherIndex(_FakeIndex):
    def __init__(self, roots):
        super().__init__()
        self.roots = list(roots)
        self.errors = 0

    def record_error(self) -> None:
        self.errors += 1


class IndexServiceRepairTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "root"
        self.root.mkdir()

    def _new_service(self, index):
        service = IndexService({}, self.tmp / "data")
        service._active = True
        service._started = True
        service._index = index
        service._coalescer = ChangeCoalescer()
        return service

    def test_maintenance_retry_is_capped_at_three_requeues(self):
        subdir = self.root / "sub"
        subdir.mkdir()
        index = _FailingTreeIndex()
        service = self._new_service(index)
        service._coalescer.add(str(subdir))

        for _ in range(6):
            service._process_changes()

        # 首次 + 3 次重排 = 4 次尝试，之后放弃并计一次错误。
        self.assertEqual(index.rescan_tree_calls, [str(subdir)] * 4)
        self.assertEqual(index.rescan_dir_calls, [str(self.root)] * 4)
        self.assertEqual(service._retry_counts, {})
        self.assertEqual(service._maintenance_errors, 1)
        self.assertEqual(service.status().errors, 1)

    def test_force_scan_request_is_kept_while_scan_is_busy(self):
        index = _FreshFakeIndex(scanning=True)
        service = self._new_service(index)
        service._force_full_scan = True
        patchers = []
        for name in ("_start_watchers_locked", "_start_maintenance_locked"):
            patcher = mock.patch.object(IndexService, name, lambda *args, **kwargs: None)
            patcher.start()
            patchers.append(patcher)
            self.addCleanup(patcher.stop)

        service.ensure_ready()

        self.assertEqual(index.start_scan_calls, [])
        self.assertTrue(service._force_full_scan)
        self.assertTrue(service._pending_full_scan)

        index.scanning = False
        service._process_changes()
        self.assertEqual(len(index.start_scan_calls), 1)
        self.assertFalse(service._pending_full_scan)
        self.assertFalse(service._force_full_scan)

    def test_dead_watcher_restarts_per_root_with_rescan_and_backoff(self):
        root1 = self.root / "one"
        root2 = self.root / "two"
        root1.mkdir()
        root2.mkdir()
        index = _WatcherIndex([str(root1), str(root2)])
        service = self._new_service(index)
        now = [100.0]
        _FakeWatcher.created = []

        with mock.patch("oml.index_service.DirectoryWatcher", _FakeWatcher), mock.patch(
            "oml.index_service.time.monotonic", side_effect=lambda: now[0]
        ):
            service._start_watchers_locked(index)
            watchers = list(service._watchers)
            self.assertEqual([w.root for w in watchers], [str(root1), str(root2)])
            self.assertEqual(index.rescan_tree_calls, [])
            watcher1, watcher2 = watchers

            # 只有 root2 的监听死亡：只重启它并重扫它的子树，root1 不动。
            watcher2.alive = False
            service._ensure_watchers(index)
            self.assertEqual(index.rescan_tree_calls, [str(root2)])
            current = {w.root: w for w in service._watchers}
            self.assertIs(current[str(root1)], watcher1)
            self.assertIsNot(current[str(root2)], watcher2)
            restarted = current[str(root2)]
            self.assertTrue(restarted.alive)

            # 10 秒退避内再次死亡：不重启、不重扫。
            restarted.alive = False
            now[0] = 105.0
            service._ensure_watchers(index)
            self.assertEqual(index.rescan_tree_calls, [str(root2)])
            self.assertEqual([w.root for w in service._watchers], [str(root1)])

            # 超过退避间隔后允许重启一次。
            now[0] = 111.0
            service._ensure_watchers(index)
            self.assertEqual(index.rescan_tree_calls, [str(root2), str(root2)])
            self.assertEqual(
                [w.root for w in service._watchers], [str(root1), str(root2)]
            )

    def test_rebuild_is_bounded_when_old_scan_thread_stuck_in_scandir(self):
        target = self.root / "a.txt"
        target.write_text("x", encoding="utf-8")
        data_dir = self.tmp / "index-data"
        index = FileIndex(
            data_dir=data_dir,
            roots=[str(self.root)],
            exclude_names=(),
            exclude_paths=(),
        )
        index.open()
        service = IndexService({}, data_dir)
        service._active = True
        service._started = True
        service._index = index
        entered = threading.Event()
        release = threading.Event()
        real_scandir = os.scandir
        root_key = os.path.normcase(str(self.root))

        def slow_scandir(path):
            if os.path.normcase(os.path.abspath(str(path))) == root_key:
                entered.set()
                release.wait(5)
            return real_scandir(path)

        try:
            with mock.patch("oml.indexer.os.scandir", side_effect=slow_scandir), mock.patch.object(
                IndexService, "_ensure_watchers", lambda *args, **kwargs: None
            ), mock.patch.object(
                IndexService, "_start_watchers_locked", lambda *args, **kwargs: None
            ), mock.patch.object(
                IndexService, "_start_maintenance_locked", lambda *args, **kwargs: None
            ):
                index.start_scan()
                self.assertTrue(entered.wait(2))
                started = time.monotonic()
                service.rebuild()
                elapsed = time.monotonic() - started
                self.assertLess(elapsed, 1.0)
                release.set()
                self.assertTrue(index.wait_idle(5))
        finally:
            release.set()
            index.close(timeout=2.0)


if __name__ == "__main__":
    unittest.main()
