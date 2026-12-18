"""文件搜索纯函数、后端选择、结果序号与防抖线程测试。"""

from __future__ import annotations

from collections import deque
import queue
import time
import unittest

from oml.everything import FileHit
from oml.filesearch import (
    FileResultTracker,
    FileSearchResult,
    FileSearchWorker,
    collect_debounced,
    format_file_row,
    rank_file_hits,
    select_backend,
    shorten_parent,
    split_terms,
)


def _hit(name: str, parent: str, *, is_dir: bool = False) -> FileHit:
    path = (parent.rstrip("\\/") + "\\" + name) if parent else name
    return FileHit(path=path, name=name, parent=parent, is_dir=is_dir)


class SplitAndRankTests(unittest.TestCase):
    def test_split_terms_removes_zero_width_and_whitespace(self):
        self.assertEqual(split_terms("  OML\u200b  Edge\u2060\t"), ["OML", "Edge"])
        self.assertEqual(split_terms("\ufeff\u200c\u200d  "), [])

    def test_multi_term_order_independent_and_all_terms_required(self):
        hits = [
            _hit("oml_search.py", r"D:\Code\Projects\oh-my-listary"),
            _hit("report.docx", r"D:\docs\oml"),
            _hit("other.txt", r"D:\Code"),
        ]
        a = rank_file_hits(["search", "oml"], hits, 10)
        b = rank_file_hits(["oml", "search"], hits, 10)
        self.assertEqual(a, b)
        self.assertEqual([h.name for h, _s in a], ["oml_search.py"])
        # 有词未命中任何字段则整体不匹配
        self.assertEqual(rank_file_hits(["oml", "zzz"], hits, 10), [])

    def test_filename_beats_parent_and_prefix_bonus(self):
        hits = [
            _hit("a.txt", r"D:\oml"),
            _hit("x_oml.txt", r"D:\docs"),
            _hit("oml.txt", r"D:\docs"),
        ]
        ranked = rank_file_hits(["oml"], hits, 10)
        self.assertEqual([h.name for h, _s in ranked], ["oml.txt", "x_oml.txt", "a.txt"])
        self.assertEqual([s for _h, s in ranked], [1300, 1000, 300])

    def test_multi_term_scores_sum_per_term_best_field(self):
        hits = [_hit("oml_search.py", r"C:\work")]
        ranked = rank_file_hits(["oml", "search"], hits, 10)
        self.assertEqual(ranked[0][1], 1300 + 1000)

    def test_case_insensitive_limit_and_zero_width(self):
        hits = [_hit("OML.txt", r"C:\A"), _hit("oml_long.md", r"C:\A")]
        ranked = rank_file_hits(["om\u200bl"], hits, 1)
        self.assertEqual(len(ranked), 1)
        self.assertEqual(ranked[0][0].name, "OML.txt")

    def test_tie_break_files_before_dirs_then_short_name(self):
        hits = [
            _hit("oml", r"C:\x", is_dir=True),
            _hit("oml_long", r"C:\x", is_dir=False),
            _hit("oml", r"C:\y", is_dir=False),
            _hit("oml_b", r"C:\x", is_dir=False),
        ]
        ranked = rank_file_hits(["oml"], hits, 10)
        self.assertEqual(
            [(h.name, h.is_dir) for h, _s in ranked],
            [("oml", False), ("oml_b", False), ("oml_long", False), ("oml", True)],
        )

    def test_empty_terms_or_limit_returns_nothing(self):
        hits = [_hit("a.txt", r"C:\x")]
        self.assertEqual(rank_file_hits([], hits, 10), [])
        self.assertEqual(rank_file_hits(["a"], hits, 0), [])


class BackendSelectionTests(unittest.TestCase):
    def test_select_backend_matrix(self):
        self.assertEqual(select_backend("auto", True, False), "everything")
        self.assertEqual(select_backend("auto", False, True), "builtin")
        self.assertEqual(select_backend("auto", False, False), None)
        self.assertEqual(select_backend("everything", True, True), "everything")
        self.assertEqual(select_backend("everything", False, True), None)
        self.assertEqual(select_backend("builtin", True, True), "builtin")
        self.assertEqual(select_backend("builtin", True, False), None)


class FormatTests(unittest.TestCase):
    def test_short_parent_unchanged(self):
        hit = _hit("a.txt", r"D:\docs")
        self.assertEqual(shorten_parent(r"D:\docs"), r"D:\docs")
        self.assertEqual(format_file_row(hit), "a.txt  D:\\docs")
        self.assertEqual(format_file_row(_hit("a.txt", "")), "a.txt")

    def test_long_parent_shortened_from_left(self):
        parent = r"D:\Code\Projects\oh-my-listary\very\deep\folder\inside"
        short = shorten_parent(parent, 30)
        self.assertLessEqual(len(short), 30)
        self.assertTrue(short.startswith("D:\\…\\"))
        self.assertTrue(short.endswith("\\inside"))
        row = format_file_row(_hit("ui.py", parent), 30)
        self.assertEqual(row, "ui.py  " + short)


class TrackerTests(unittest.TestCase):
    def test_tracker_accepts_current_seq_and_drops_stale(self):
        tracker = FileResultTracker()
        self.assertIsNone(tracker.result)
        seq1 = tracker.next_query()
        seq2 = tracker.next_query()
        self.assertGreater(seq2, seq1)
        old = FileSearchResult(seq1, "ok", (_hit("old.txt", "C:\\"),))
        new = FileSearchResult(seq2, "ok", (_hit("new.txt", "C:\\"),))
        self.assertFalse(tracker.offer(old))
        self.assertIsNone(tracker.result)
        self.assertTrue(tracker.offer(new))
        self.assertEqual(tracker.result, new)
        tracker.invalidate()
        self.assertIsNone(tracker.result)
        self.assertFalse(tracker.offer(new))


class _FakeClock:
    def __init__(self):
        self.now = 0.0

    def __call__(self):
        return self.now


class DebounceTests(unittest.TestCase):
    def _harness(self, first, scheduled, debounce=0.12):
        clock = _FakeClock()
        pending = deque(scheduled)

        def poll(timeout):
            end = clock.now + timeout
            if pending and pending[0][0] <= end:
                when, item = pending.popleft()
                clock.now = max(clock.now, when)
                return item
            clock.now = end
            return None

        result = collect_debounced(first, poll, clock, debounce)
        return result, clock.now

    def test_no_new_request_waits_full_debounce(self):
        result, ended = self._harness("first", [])
        self.assertEqual(result, "first")
        self.assertAlmostEqual(ended, 0.12)

    def test_requests_inside_window_merge_and_extend_deadline(self):
        result, ended = self._harness(
            "first", [(0.05, "a"), (0.10, "b"), (0.50, "late")], debounce=0.12
        )
        self.assertEqual(result, "b")
        self.assertAlmostEqual(ended, 0.22)

    def test_continuous_requests_keep_extending_until_gap(self):
        result, ended = self._harness(
            "first",
            [(0.05, "a"), (0.10, "b"), (0.15, "c"), (0.20, "d"), (0.50, "late")],
            debounce=0.10,
        )
        self.assertEqual(result, "d")
        self.assertAlmostEqual(ended, 0.30)


class _FakeClient:
    def __init__(self, hits=None, available=True, error=None):
        self.hits = hits or []
        self.available = available
        self.error = error
        self.queries: list[tuple[str, int]] = []

    def is_available(self):
        return self.available

    def search(self, query, max_results=256):
        self.queries.append((query, max_results))
        if self.error is not None:
            raise self.error
        return self.hits[:max_results]


class WorkerTests(unittest.TestCase):
    def _run(self, worker, posted_queue, timeout=2.0):
        worker.start()
        self.addCleanup(worker.stop)
        return posted_queue.get(timeout=timeout)

    def test_worker_executes_everything_backend_and_posts_seq(self):
        hits = [_hit("oml.txt", r"D:\work"), _hit("oml.py", r"D:\work")]
        client = _FakeClient(hits)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(out.put, debounce=0.02, client_factory=lambda: client)
        worker.submit(3, "oml", "auto", 1)
        result = self._run(worker, out)
        self.assertIsInstance(result, FileSearchResult)
        self.assertEqual(result.seq, 3)
        self.assertEqual(result.status, "ok")
        self.assertEqual([h.name for h in result.hits], ["oml.py"])
        self.assertEqual(client.queries, [("oml", 64)])

    def test_worker_debounces_to_latest_request(self):
        client = _FakeClient([_hit("abc.txt", "C:\\")])
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(out.put, debounce=0.08, client_factory=lambda: client)
        worker.start()
        self.addCleanup(worker.stop)
        for seq, query in ((1, "a"), (2, "ab"), (3, "abc")):
            worker.submit(seq, query, "auto", 8)
        result = out.get(timeout=2.0)
        self.assertEqual(result.seq, 3)
        self.assertEqual(client.queries, [("abc", 64)])

    def test_worker_reports_unavailable_and_errors(self):
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put, debounce=0.01, client_factory=lambda: _FakeClient(available=False)
        )
        worker.submit(1, "x", "everything", 8)
        result = self._run(worker, out)
        self.assertEqual((result.seq, result.status), (1, "unavailable"))

        out2: queue.Queue = queue.Queue()
        failing = _FakeClient(error=RuntimeError("boom"))
        worker2 = FileSearchWorker(
            out2.put, debounce=0.01, client_factory=lambda: failing
        )
        worker2.submit(2, "x", "auto", 8)
        result2 = self._run(worker2, out2)
        self.assertEqual((result2.seq, result2.status), (2, "error"))
        self.assertIn("boom", result2.error)

    def test_worker_auto_with_everything_unavailable_reports_unavailable(self):
        out: queue.Queue = queue.Queue()
        client = _FakeClient(available=False)
        worker = FileSearchWorker(out.put, debounce=0.01, client_factory=lambda: client)
        worker.submit(4, "x", "auto", 8)
        result = self._run(worker, out)
        self.assertEqual(result.status, "unavailable")
        self.assertEqual(client.queries, [])


class _FakeServiceStatus:
    def __init__(self, scanning: bool = False):
        self.scanning = scanning


class _FakeIndexService:
    def __init__(self, hits=None, *, scanning=False, error=None):
        self.hits = list(hits or [])
        self.scanning = scanning
        self.error = error
        self.ensure_calls = 0
        self.searches: list[tuple[list[str], int]] = []

    def ensure_ready(self):
        self.ensure_calls += 1
        if self.error is not None:
            raise self.error

    def search(self, terms, limit):
        self.searches.append((list(terms), int(limit)))
        return self.hits[:limit]

    def status(self):
        return _FakeServiceStatus(scanning=self.scanning)


class BuiltinBackendWorkerTests(unittest.TestCase):
    def _run(self, worker, posted_queue, timeout=2.0):
        worker.start()
        self.addCleanup(worker.stop)
        return posted_queue.get(timeout=timeout)

    def test_builtin_backend_uses_service_and_marks_partial_when_scanning(self):
        hits = [_hit("oml_index.py", r"D:\work"), _hit("文件.txt", r"D:\docs")]
        service = _FakeIndexService(hits, scanning=True)
        client = _FakeClient(available=True)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: client,
            index_service=service,
        )
        worker.submit(7, "oml 文件", "builtin", 2)
        result = self._run(worker, out)
        self.assertEqual(result.seq, 7)
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.backend, "builtin")
        self.assertTrue(result.partial)
        self.assertEqual([hit.name for hit in result.hits], ["oml_index.py", "文件.txt"])
        self.assertEqual(service.ensure_calls, 1)
        self.assertEqual(service.searches, [(["oml", "文件"], 2)])
        self.assertEqual(client.queries, [])

    def test_builtin_backend_partial_false_when_scan_finished(self):
        service = _FakeIndexService([_hit("done.txt", r"D:\x")], scanning=False)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: _FakeClient(),
            index_service=service,
        )
        worker.submit(1, "done", "builtin", 5)
        result = self._run(worker, out)
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.backend, "builtin")
        self.assertFalse(result.partial)

    def test_auto_falls_back_to_builtin_when_everything_unavailable(self):
        service = _FakeIndexService([_hit("fallback.txt", r"D:\x")])
        client = _FakeClient(available=False)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: client,
            index_service=service,
        )
        worker.submit(2, "fallback", "auto", 4)
        result = self._run(worker, out)
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.backend, "builtin")
        self.assertEqual([hit.name for hit in result.hits], ["fallback.txt"])
        self.assertEqual(client.queries, [])

    def test_auto_prefers_everything_when_available_even_with_service(self):
        service = _FakeIndexService([_hit("builtin.txt", r"D:\x")])
        client = _FakeClient([_hit("edge.txt", r"D:\x")], available=True)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: client,
            index_service=service,
        )
        worker.submit(3, "edge", "auto", 4)
        result = self._run(worker, out)
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.backend, "everything")
        self.assertEqual([hit.name for hit in result.hits], ["edge.txt"])
        self.assertEqual(service.ensure_calls, 0)

    def test_builtin_without_service_is_unavailable_not_everything_fallback(self):
        client = _FakeClient([_hit("edge.txt", r"D:\x")], available=True)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put, debounce=0.01, client_factory=lambda: client
        )
        worker.submit(4, "edge", "builtin", 4)
        result = self._run(worker, out)
        self.assertEqual(result.status, "unavailable")
        self.assertEqual(client.queries, [])

    def test_builtin_service_error_reports_error_with_backend(self):
        service = _FakeIndexService(error=RuntimeError("disk full"))
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: _FakeClient(),
            index_service=service,
        )
        worker.submit(5, "x", "builtin", 4)
        result = self._run(worker, out)
        self.assertEqual(result.status, "error")
        self.assertEqual(result.backend, "builtin")
        self.assertIn("disk full", result.error)

    def test_empty_query_does_not_call_service_search(self):
        service = _FakeIndexService([_hit("should_not.txt", r"D:\x")], scanning=True)
        out: queue.Queue = queue.Queue()
        worker = FileSearchWorker(
            out.put,
            debounce=0.01,
            client_factory=lambda: _FakeClient(),
            index_service=service,
        )
        worker.submit(6, "  \u200b ", "builtin", 4)
        result = self._run(worker, out)
        self.assertEqual(result.status, "ok")
        self.assertEqual(result.backend, "builtin")
        self.assertEqual(result.hits, ())
        self.assertEqual(service.ensure_calls, 1)
        self.assertEqual(service.searches, [])


if __name__ == "__main__":
    unittest.main()
