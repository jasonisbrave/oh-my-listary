"""自建文件索引核心测试：只用临时目录，绝不扫描真实磁盘。"""

from __future__ import annotations

import os
from pathlib import Path
import sqlite3
import tempfile
import threading
import time
import unittest
from unittest import mock

from oml.indexer import (
    FileIndex,
    IndexRescanError,
    default_roots,
    is_reparse_point,
)


def _write(path: Path, text: str = "x") -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")


class FileIndexTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "root"
        self.data_dir = self.tmp / "indexdata"
        self.root.mkdir()

    def _index(self, **kwargs) -> FileIndex:
        params = {
            "roots": [str(self.root)],
            "exclude_names": [],
            "exclude_paths": [],
        }
        params.update(kwargs)
        index = FileIndex(self.data_dir, **params)
        index.open()
        self.addCleanup(index.close)
        return index

    def _scan(self, index: FileIndex) -> None:
        index.start_scan()
        self.assertTrue(index.wait_idle(10), "扫描未在 10 秒内完成")

    def _names(self, hits) -> list[str]:
        return [hit.name for hit in hits]

    def test_scan_and_search_words_chinese_multiword(self):
        _write(self.root / "docs" / "年度报告.docx")
        _write(self.root / "docs" / "report-final.txt")
        _write(self.root / "docs" / "sub" / "月度报告.md")
        _write(self.root / "src" / "main.py")
        (self.root / "报告目录").mkdir()

        index = self._index()
        self._scan(index)
        stats = index.stats()
        self.assertFalse(stats.scanning)
        self.assertEqual(stats.errors, 0)
        self.assertIsNotNone(stats.last_scan_iso)
        self.assertEqual(stats.dirs, 4)
        self.assertEqual(stats.files, 4)
        self.assertEqual(stats.entries, 8)

        self.assertEqual(
            set(self._names(index.search("报告", 10))),
            {"年度报告.docx", "月度报告.md", "报告目录"},
        )
        self.assertEqual(
            self._names(index.search("年度 报告", 10)),
            ["年度报告.docx"],
        )
        self.assertEqual(self._names(index.search("report", 10)), ["report-final.txt"])
        self.assertEqual(self._names(index.search("REPORT", 10)), ["report-final.txt"])
        self.assertEqual(self._names(index.search("docx", 10)), ["年度报告.docx"])
        # 目录项 is_dir 正确
        dir_hit = index.search("报告目录", 5)[0]
        self.assertTrue(dir_hit.is_dir)
        self.assertEqual(dir_hit.path, str(self.root / "报告目录"))
        self.assertEqual(dir_hit.parent, str(self.root))
        # 任一空/无结果
        self.assertEqual(index.search("", 10), [])
        self.assertEqual(index.search("   ", 10), [])
        self.assertEqual(index.search("不存在的词", 10), [])
        self.assertEqual(index.search("报告", 0), [])
        self.assertEqual(index.search("report", -1), [])

    def test_search_limit_and_term_order_independent(self):
        _write(self.root / "alpha-beta.txt")
        _write(self.root / "beta-alpha.txt")
        _write(self.root / "alpha.txt")
        index = self._index()
        self._scan(index)
        first = self._names(index.search("alpha beta", 10))
        second = self._names(index.search("beta alpha", 10))
        self.assertEqual(first, second)
        self.assertEqual(set(first), {"alpha-beta.txt", "beta-alpha.txt"})
        self.assertEqual(self._names(index.search("alpha beta", 1)), first[:1])
        # 词列表与字符串等价
        self.assertEqual(
            self._names(index.search(["ALPHA", "beta"], 10)),
            first,
        )

    def test_like_wildcards_escaped(self):
        _write(self.root / "100%_done.txt")
        _write(self.root / "a_b.txt")
        _write(self.root / "plain.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(self._names(index.search("100%", 10)), ["100%_done.txt"])
        self.assertEqual(self._names(index.search("a_b", 10)), ["a_b.txt"])
        self.assertEqual(
            set(self._names(index.search("_", 10))),
            {"100%_done.txt", "a_b.txt"},
        )
        self.assertEqual(self._names(index.search("%", 10)), ["100%_done.txt"])

    def test_exclude_names_and_paths(self):
        _write(self.root / "keep" / "a.txt")
        _write(self.root / "node_modules" / "x.js")
        _write(self.root / "sub" / "NODE_MODULES" / "y.js")
        _write(self.root / "skipme" / "s.txt")
        _write(self.root / "keep" / "skipme" / "z.txt")
        _write(self.root / "keepish" / "w.txt")
        _write(self.root / "other" / "b.txt")
        _write(self.root / "keep" / "node_modules")  # 文件名同名但不是目录，不被排除
        index = self._index(
            exclude_names=["Node_Modules"],
            exclude_paths=[
                str(self.root / "skipme"),
                str(self.root / "keep" / "skipme"),
                str(self.root / "other"),
            ],
        )
        self._scan(index)
        names = set(self._names(index.search(
            "a b w x y z s", 100
        )))
        self.assertEqual(self._names(index.search("a.txt", 10)), ["a.txt"])
        self.assertEqual(self._names(index.search("node_modules", 10)), ["node_modules"])
        self.assertEqual(self._names(index.search("w.txt", 10)), ["w.txt"])
        self.assertEqual(self._names(index.search("b.txt", 10)), [])
        self.assertEqual(self._names(index.search("y.js", 10)), [])
        self.assertEqual(self._names(index.search("s.txt", 10)), [])
        self.assertEqual(self._names(index.search("z.txt", 10)), [])
        self.assertEqual(names, set())

    def test_reparse_point_predicate(self):
        self.assertFalse(is_reparse_point(0))
        self.assertFalse(is_reparse_point(0x10))
        self.assertTrue(is_reparse_point(0x400))
        self.assertTrue(is_reparse_point(0x410))
        self.assertFalse(is_reparse_point(0x800))

    def test_persistence_reopen_does_not_rescan(self):
        _write(self.root / "persist" / "记住我.txt")
        index = self._index()
        self._scan(index)
        before = index.stats()
        index.close()

        reopened = FileIndex(self.data_dir, roots=[str(self.tmp / "unused")])
        reopened.open()
        try:
            after = reopened.stats()
            self.assertEqual(after.entries, before.entries)
            self.assertEqual(after.dirs, before.dirs)
            self.assertEqual(after.files, before.files)
            self.assertEqual(after.last_scan_iso, before.last_scan_iso)
            self.assertFalse(after.scanning)
            self.assertEqual(self._names(reopened.search("记住我", 10)), ["记住我.txt"])
        finally:
            reopened.close()

    def test_rebuild_replaces_stale_entries(self):
        _write(self.root / "old.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(self._names(index.search("old", 10)), ["old.txt"])
        (self.root / "old.txt").unlink()
        _write(self.root / "new.txt")
        index.start_scan(rebuild=True)
        self.assertTrue(index.wait_idle(10))
        self.assertEqual(index.search("old", 10), [])
        self.assertEqual(self._names(index.search("new", 10)), ["new.txt"])
        self.assertEqual(index.stats().files, 1)

    def test_cancel_scan_leaves_consistent_state(self):
        for i in range(5):
            _write(self.root / f"dir{i}" / f"file{i}.txt")
        index = self._index()
        started = threading.Event()
        release = threading.Event()
        real_scandir = os.scandir

        class BlockingIterator:
            def __init__(self, real_iterator):
                self._real = real_iterator
                self._blocked = False

            def __enter__(self):
                self._real.__enter__()
                return self

            def __exit__(self, *exc):
                return self._real.__exit__(*exc)

            def __iter__(self):
                return self

            def __next__(self):
                if not self._blocked:
                    self._blocked = True
                    started.set()
                    release.wait(5)
                return next(self._real)

        def fake_scandir(path):
            real = real_scandir(path)
            if os.path.normcase(str(path)) == os.path.normcase(str(self.root)):
                return BlockingIterator(real)
            return real

        with mock.patch("oml.indexer.os.scandir", side_effect=fake_scandir):
            index.start_scan()
            self.assertTrue(started.wait(5), "扫描未开始")
            index.cancel_scan()
            release.set()
            self.assertTrue(index.wait_idle(10))
        stats = index.stats()
        self.assertFalse(stats.scanning)
        self.assertIsNone(stats.last_scan_iso)
        # 取消后的数据处于一致状态，可以正常检索且可再次完整扫描。
        index.search("file", 10)
        self._scan(index)
        self.assertEqual(index.stats().files, 5)

    def test_default_roots_and_empty_roots_use_fixed_drives(self):
        mask = (1 << 2) | (1 << 3) | (1 << 4)  # C: D: E:
        types = {"C:\\": 3, "D:\\": 5, "E:\\": 3}
        with mock.patch("oml.indexer.win32api.logical_drives", return_value=mask), \
                mock.patch("oml.indexer.win32api.drive_type", side_effect=lambda r: types[r]):
            self.assertEqual(default_roots(), ["C:\\", "E:\\"])
            for roots in (None, []):
                index = FileIndex(self.data_dir, roots=roots)
                self.assertEqual(index.roots, ["C:\\", "E:\\"])

    def test_scan_errors_on_missing_root_do_not_crash(self):
        missing = str(self.tmp / "not-there")
        index = self._index(roots=[str(self.root), missing])
        self._scan(index)
        stats = index.stats()
        self.assertFalse(stats.scanning)
        self.assertGreaterEqual(stats.errors, 1)
        self.assertIsNotNone(stats.last_scan_iso)

    # ------------------------------------------------------------------
    # S3b-2：scan_id、增量重扫与增量统计

    def test_full_scan_uses_new_scan_id_and_removes_old_rows_after_success(self):
        _write(self.root / "old.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(self._names(index.search("old", 10)), ["old.txt"])

        (self.root / "old.txt").unlink()
        _write(self.root / "new.txt")

        entered = threading.Event()
        release = threading.Event()
        real_scandir = os.scandir

        class BlockingIterator:
            def __init__(self, real_iterator):
                self._real = real_iterator
                self._blocked = False

            def __enter__(self):
                self._real.__enter__()
                return self

            def __exit__(self, *exc):
                return self._real.__exit__(*exc)

            def __iter__(self):
                return self

            def __next__(self):
                if not self._blocked:
                    self._blocked = True
                    entered.set()
                    release.wait(5)
                return next(self._real)

        def fake_scandir(path):
            real = real_scandir(path)
            if os.path.normcase(str(path)) == os.path.normcase(str(self.root)):
                return BlockingIterator(real)
            return real

        with mock.patch("oml.indexer.os.scandir", side_effect=fake_scandir):
            index.start_scan()
            self.assertTrue(entered.wait(5), "全量扫描未开始")
            # 扫描尚未完成时旧条目仍可见，不是先清空再扫描。
            self.assertEqual(self._names(index.search("old", 10)), ["old.txt"])
            self.assertTrue(index.stats().scanning)
            release.set()
            self.assertTrue(index.wait_idle(10))

        self.assertEqual(index.search("old", 10), [])
        self.assertEqual(self._names(index.search("new", 10)), ["new.txt"])
        with index._lock:
            conn = index._require_conn()
            scan_value = conn.execute(
                "SELECT value FROM meta WHERE key='scan_id'"
            ).fetchone()[0]
            scan_ids = [
                row[0]
                for row in conn.execute(
                    "SELECT DISTINCT scan_id FROM entries"
                ).fetchall()
            ]
        self.assertEqual(scan_value, "2")
        self.assertEqual(scan_ids, [2])

    def test_rescan_dir_replaces_children_counts_and_scan_id(self):
        directory = self.root / "dir"
        _write(directory / "a.txt")
        _write(directory / "still.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(index.stats().entries, 3)  # dir 自身 + 两个文件

        (directory / "a.txt").unlink()
        _write(directory / "c.txt")
        inserted = index.rescan_dir(str(directory))
        self.assertEqual(inserted, 2)
        self.assertEqual(index.search("a.txt", 10), [])
        self.assertEqual(self._names(index.search("still", 10)), ["still.txt"])
        self.assertEqual(self._names(index.search("c.txt", 10)), ["c.txt"])
        stats = index.stats()
        self.assertEqual((stats.entries, stats.dirs, stats.files), (3, 1, 2))
        with index._lock:
            conn = index._require_conn()
            rows = conn.execute(
                "SELECT DISTINCT scan_id FROM entries WHERE parent = ?",
                (str(directory),),
            ).fetchall()
        self.assertEqual([row[0] for row in rows], [1])

    def test_rescan_dir_before_any_full_scan_uses_scan_id_zero(self):
        directory = self.root / "early"
        _write(directory / "x.txt")
        index = self._index()
        inserted = index.rescan_dir(str(directory))
        self.assertEqual(inserted, 1)
        with index._lock:
            conn = index._require_conn()
            row = conn.execute(
                "SELECT scan_id FROM entries WHERE path = ?",
                (str(directory / "x.txt"),),
            ).fetchone()
        self.assertEqual(row[0], 0)

    def test_remove_subtree_removes_only_prefix_boundary(self):
        _write(self.root / "foo" / "bar" / "x.txt")
        _write(self.root / "foobar" / "y.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(index.stats().entries, 5)

        removed_count, removed_dirs = index.remove_subtree(str(self.root / "foo"))
        self.assertEqual((removed_count, removed_dirs), (3, 2))  # foo、bar、x.txt
        stats = index.stats()
        self.assertEqual((stats.entries, stats.dirs, stats.files), (2, 1, 1))
        self.assertEqual(index.search("x.txt", 10), [])
        self.assertEqual(self._names(index.search("bar", 10)), ["foobar"])
        self.assertEqual(self._names(index.search("y.txt", 10)), ["y.txt"])
        self.assertEqual(self._names(index.search("foobar", 10)), ["foobar"])

    def test_rescan_tree_updates_counts_without_full_count_query(self):
        old = self.root / "olddir"
        _write(old / "sub" / "inside.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(index.stats().entries, 3)

        new = self.root / "newdir"
        os.rename(old, new)
        with mock.patch.object(
            index,
            "_refresh_counts_locked",
            side_effect=AssertionError("增量维护不应触发全表 COUNT"),
        ) as refresh:
            index.remove_subtree(str(old))
            index.rescan_tree(str(new))
            refresh.assert_not_called()
        stats = index.stats()
        self.assertEqual((stats.entries, stats.dirs, stats.files), (3, 2, 1))
        self.assertEqual(self._names(index.search("newdir", 10)), ["newdir"])
        self.assertEqual(self._names(index.search("inside", 10)), ["inside.txt"])

    def test_rescan_tree_restores_renamed_directory_root_and_children(self):
        old = self.root / "olddir"
        _write(old / "sub" / "inside.txt")
        index = self._index()
        self._scan(index)
        self.assertEqual(index.stats().entries, 3)

        new = self.root / "newdir"
        os.rename(old, new)
        _write(new / "added.txt")
        index.remove_subtree(str(old))
        self.assertEqual(index.search("olddir", 10), [])
        self.assertEqual(index.search("inside", 10), [])

        index.rescan_tree(str(new))
        stats = index.stats()
        self.assertEqual((stats.entries, stats.dirs, stats.files), (4, 2, 2))
        self.assertEqual(self._names(index.search("newdir", 10)), ["newdir"])
        self.assertEqual(self._names(index.search("sub", 10)), ["sub"])
        inside = index.search("inside", 10)
        self.assertEqual(self._names(inside), ["inside.txt"])
        self.assertEqual(inside[0].parent, str(new / "sub"))

    def test_v1_database_is_rebuilt_to_v2_on_open(self):
        self.data_dir.mkdir(parents=True, exist_ok=True)
        db_path = self.data_dir / "index.sqlite3"
        conn = sqlite3.connect(str(db_path))
        try:
            conn.execute("CREATE TABLE entries (path TEXT PRIMARY KEY, name TEXT NOT NULL)")
            conn.execute("INSERT INTO entries (path, name) VALUES ('C:\\\\fake', 'fake')")
            conn.execute("PRAGMA user_version=1")
            conn.commit()
        finally:
            conn.close()

        index = self._index()
        try:
            stats = index.stats()
            self.assertEqual(stats.entries, 0)
            with index._lock:
                db = index._require_conn()
                self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 2)
                columns = {row[1] for row in db.execute("PRAGMA table_info(entries)")}
            self.assertIn("scan_id", columns)
            _write(self.root / "after.txt")
            self._scan(index)
            self.assertEqual(self._names(index.search("after", 10)), ["after.txt"])
        finally:
            index.close()

    def test_stats_reads_memory_counts_without_count_query(self):
        _write(self.root / "one.txt")
        _write(self.root / "sub" / "two.txt")
        index = self._index()
        self._scan(index)
        expected = index.stats()
        self.assertEqual((expected.entries, expected.dirs, expected.files), (3, 1, 2))

        real = index._conn

        class NoCountProxy:
            def __getattr__(self, name):
                return getattr(real, name)

            def execute(self, sql, *args, **kwargs):
                if "COUNT" in str(sql).upper():
                    raise AssertionError(f"stats 不应执行 COUNT 查询：{sql}")
                return real.execute(sql, *args, **kwargs)

        index._conn = NoCountProxy()
        try:
            stats = index.stats()
        finally:
            index._conn = real
        self.assertEqual(stats.entries, expected.entries)
        self.assertEqual(stats.dirs, expected.dirs)
        self.assertEqual(stats.files, expected.files)


    # ------------------------------------------------------------------
    # 第四轮返修：扫描失败保留旧索引、有界重启与关闭

    @staticmethod
    def _failing_scandir(failed_dirs):
        real_scandir = os.scandir
        failed = {
            os.path.normcase(os.path.abspath(str(path))) for path in failed_dirs
        }

        def fake(path):
            key = os.path.normcase(os.path.abspath(str(path)))
            if key in failed:
                raise PermissionError(13, "denied", str(path))
            return real_scandir(path)

        return fake

    def test_rescan_dir_failure_keeps_old_rows_and_raises(self):
        subdir = self.root / "sub"
        _write(subdir / "old.txt")
        _write(self.root / "top.txt")
        index = self._index()
        self._scan(index)
        before = index.stats()
        self.assertEqual((before.entries, before.dirs, before.files), (3, 1, 2))

        with mock.patch(
            "oml.indexer.os.scandir",
            side_effect=self._failing_scandir([subdir]),
        ):
            with self.assertRaises(IndexRescanError):
                index.rescan_dir(str(subdir))

        after = index.stats()
        self.assertEqual(
            (after.entries, after.dirs, after.files),
            (before.entries, before.dirs, before.files),
        )
        self.assertEqual(self._names(index.search("old", 10)), ["old.txt"])
        self.assertEqual(self._names(index.search("top", 10)), ["top.txt"])

    def test_rescan_tree_partial_failure_keeps_failed_old_rows(self):
        tree = self.root / "tree"
        good = tree / "good"
        bad = tree / "bad"
        _write(good / "a.txt")
        _write(bad / "old.txt")
        _write(bad / "sub" / "old2.txt")
        index = self._index()
        self._scan(index)
        before = index.stats()
        self.assertEqual((before.entries, before.dirs, before.files), (7, 4, 3))

        (good / "a.txt").unlink()
        _write(good / "new.txt")
        (bad / "old.txt").unlink()
        _write(bad / "newbad.txt")
        with mock.patch(
            "oml.indexer.os.scandir",
            side_effect=self._failing_scandir([bad]),
        ):
            inserted = index.rescan_tree(str(tree))
        # 新写入：tree 根 + good 目录 + good/new.txt；bad 子树被保留。
        self.assertEqual(inserted, 3)

        stats = index.stats()
        self.assertEqual((stats.entries, stats.dirs, stats.files), (7, 4, 3))
        self.assertEqual(
            set(self._names(index.search("old", 10))),
            {"old.txt", "old2.txt"},
        )
        self.assertEqual(self._names(index.search("new.txt", 10)), ["new.txt"])
        self.assertEqual(index.search("newbad", 10), [])
        self.assertEqual(index.search("a.txt", 10), [])

    def test_rescan_tree_root_failure_keeps_whole_tree(self):
        tree = self.root / "tree"
        _write(tree / "old.txt")
        index = self._index()
        self._scan(index)
        before = index.stats()

        with mock.patch(
            "oml.indexer.os.scandir",
            side_effect=self._failing_scandir([tree]),
        ):
            with self.assertRaises(IndexRescanError):
                index.rescan_tree(str(tree))

        after = index.stats()
        self.assertEqual(
            (after.entries, after.dirs, after.files),
            (before.entries, before.dirs, before.files),
        )
        self.assertEqual(self._names(index.search("tree", 10)), ["tree"])
        self.assertEqual(self._names(index.search("old", 10)), ["old.txt"])

    def test_rescan_tree_success_uses_latest_scan_id(self):
        tree = self.root / "tree"
        _write(tree / "a.txt")
        index = self._index()
        self._scan(index)
        (tree / "a.txt").unlink()
        _write(tree / "b.txt")
        with index._lock:
            index._latest_scan_id = 7

        index.rescan_tree(str(tree))

        self.assertEqual(index.search("a.txt", 10), [])
        self.assertEqual(self._names(index.search("b", 10)), ["b.txt"])
        with index._lock:
            conn = index._require_conn()
            ids = {row[0] for row in conn.execute("SELECT scan_id FROM entries")}
        self.assertEqual(ids, {7})

    def test_full_scan_failure_preserves_failed_dir_rows_until_next_success(self):
        bad = self.root / "bad"
        good = self.root / "good"
        _write(bad / "old.txt")
        _write(bad / "sub" / "old2.txt")
        _write(good / "keep.txt")
        index = self._index()
        self._scan(index)
        initial = index.stats()
        self.assertEqual((initial.entries, initial.dirs, initial.files), (6, 3, 3))
        self.assertEqual(initial.last_scan_errors, 0)

        (bad / "old.txt").unlink()
        (bad / "sub" / "old2.txt").unlink()
        _write(good / "new.txt")
        with mock.patch(
            "oml.indexer.os.scandir",
            side_effect=self._failing_scandir([bad]),
        ):
            index.start_scan()
            self.assertTrue(index.wait_idle(10))

        stats = index.stats()
        self.assertEqual(stats.last_scan_errors, 1)
        self.assertEqual((stats.entries, stats.dirs, stats.files), (7, 3, 4))
        self.assertIsNotNone(stats.last_scan_iso)
        self.assertGreaterEqual(stats.errors, 1)
        self.assertEqual(
            set(self._names(index.search("old", 10))),
            {"old.txt", "old2.txt"},
        )
        self.assertEqual(self._names(index.search("new", 10)), ["new.txt"])
        with index._lock:
            conn = index._require_conn()
            scan_ids = {
                row[0]
                for row in conn.execute(
                    "SELECT scan_id FROM entries WHERE path LIKE ?",
                    (str(bad) + os.sep + "%",),
                )
            }
            meta_value = conn.execute(
                "SELECT value FROM meta WHERE key='last_scan_errors'"
            ).fetchone()[0]
        self.assertIn(1, scan_ids)
        self.assertEqual(meta_value, "1")

        # 下一次成功的全量扫描清掉保留的旧行并重置 last_scan_errors。
        index.start_scan()
        self.assertTrue(index.wait_idle(10))
        stats = index.stats()
        self.assertEqual(stats.last_scan_errors, 0)
        self.assertEqual(self._names(index.search("old", 10)), [])
        self.assertEqual((stats.entries, stats.dirs, stats.files), (5, 3, 2))
        self.assertEqual(self._names(index.search("keep", 10)), ["keep.txt"])
        self.assertEqual(self._names(index.search("new", 10)), ["new.txt"])

    def test_start_scan_is_bounded_when_old_thread_stuck_in_scandir(self):
        _write(self.root / "a.txt")
        index = self._index()
        entered = threading.Event()
        release = threading.Event()
        real_scandir = os.scandir

        def slow_scandir(path):
            if os.path.normcase(os.path.abspath(str(path))) == os.path.normcase(
                str(self.root)
            ):
                entered.set()
                release.wait(5)
            return real_scandir(path)

        with mock.patch("oml.indexer.os.scandir", side_effect=slow_scandir):
            index.start_scan()
            self.assertTrue(entered.wait(2))
            started = time.monotonic()
            index.start_scan()
            elapsed = time.monotonic() - started
            self.assertLess(elapsed, 1.0)
            release.set()
            self.assertTrue(index.wait_idle(5))
        self.assertEqual(self._names(index.search("a.txt", 10)), ["a.txt"])

    def test_close_timeout_returns_false_and_worker_fails_safely(self):
        _write(self.root / "a.txt")
        index = self._index()
        entered = threading.Event()
        release = threading.Event()
        real_scandir = os.scandir

        def slow_scandir(path):
            if os.path.normcase(os.path.abspath(str(path))) == os.path.normcase(
                str(self.root)
            ):
                entered.set()
                release.wait(5)
            return real_scandir(path)

        with mock.patch("oml.indexer.os.scandir", side_effect=slow_scandir):
            index.start_scan()
            self.assertTrue(entered.wait(2))
            thread = index._thread
            started = time.monotonic()
            closed = index.close(timeout=0.1)
            elapsed = time.monotonic() - started
            self.assertFalse(closed)
            self.assertLess(elapsed, 1.0)
            with index._lock:
                self.assertIsNone(index._conn)
                self.assertFalse(index._scanning)
            release.set()
            if thread is not None:
                thread.join(2.0)
                self.assertFalse(thread.is_alive())


if __name__ == "__main__":
    unittest.main()
