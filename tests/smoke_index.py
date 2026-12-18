"""自建索引冒烟与性能测量（显式运行；全部在临时目录，不扫描真实磁盘）。"""

from __future__ import annotations

import math
import statistics
import sys
import tempfile
import time
from pathlib import Path

PROJECT_DIR = Path(__file__).resolve().parent.parent
if str(PROJECT_DIR) not in sys.path:
    sys.path.insert(0, str(PROJECT_DIR))

from oml.indexer import FileIndex  # noqa: E402


def _build_tree(root: Path) -> None:
    """生成约 2000 个目录、20000 个文件（含中文和中划线文件名）。"""
    for d in range(2000):
        group = d // 100
        directory = root / f"group-{group:02d}" / f"项目目录-{d:04d}"
        directory.mkdir(parents=True, exist_ok=True)
        for f in range(10):
            if f == 0:
                name = f"年度报告-{d:04d}-{f:02d}-final.txt"
            elif f == 1:
                name = f"report-{d:04d}-{f:02d}.log"
            else:
                name = f"note-{d:04d}-{f:02d}.txt"
            (directory / name).write_bytes(b"x")


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="oml-smoke-index-") as tmp:
        base = Path(tmp)
        root = base / "tree"
        data_dir = base / "index"
        root.mkdir()
        started = time.perf_counter()
        _build_tree(root)
        build_seconds = time.perf_counter() - started
        print(f"生成目录树耗时: {build_seconds:.2f}s")

        index = FileIndex(
            data_dir,
            roots=[str(root)],
            exclude_names=[],
            exclude_paths=[],
        )
        index.open()
        try:
            scan_start = time.perf_counter()
            index.start_scan()
            if not index.wait_idle(60):
                print("FAIL: 扫描超时")
                return 1
            scan_seconds = time.perf_counter() - scan_start
            stats = index.stats()
            rate = stats.entries / scan_seconds if scan_seconds > 0 else float("inf")
            print(
                f"扫描: {stats.entries} 项（目录 {stats.dirs}，文件 {stats.files}），"
                f"耗时 {scan_seconds:.3f}s，速率 {rate:.0f} 项/秒，错误 {stats.errors}"
            )
            if stats.errors != 0:
                print("FAIL: 扫描出现错误")
                return 1
            if stats.files < 20000:
                print(f"FAIL: 文件数不足 20000（实际 {stats.files}）")
                return 1
            if rate < 10000:
                print(f"FAIL: 扫描速率低于 10000 项/秒（实际 {rate:.0f}）")
                return 1

            queries = [
                ("年度报告-1234-00", "年度报告-1234-00-final.txt", True),
                ("report-0777-01", "report-0777-01.log", True),
                ("年度报告 1234", "年度报告-1234-00-final.txt", True),
                ("1234 年度报告", "年度报告-1234-00-final.txt", True),
                ("年度报告-0000-00", "年度报告-0000-00-final.txt", True),
                ("年度报告-1999-00", "年度报告-1999-00-final.txt", True),
                ("report-1999-01", "report-1999-01.log", True),
                ("report-0000-01", "report-0000-01.log", True),
                ("年度报告", None, True),
                ("report", None, True),
                ("final.txt", None, True),
                ("0000", None, True),
                ("9999", None, False),
                ("不存在的词", None, False),
                ("zzz_no_such", None, False),
                ("年度报告 zzz_no_such", None, False),
                ("note-1500", "note-1500-02.txt", True),
                ("1500 note", "note-1500-02.txt", True),
                ("report-1500", "report-1500-01.log", True),
                ("final 1988", "年度报告-1988-00-final.txt", True),
            ]
            assert len(queries) == 20

            # 预热一次，排除首次访问 SQLite 页面缓存的影响。
            index.search("年度报告-1234-00", 8)

            latencies: list[float] = []
            failures: list[str] = []
            for query, expected_name, should_hit in queries:
                t0 = time.perf_counter()
                hits = index.search(query, 8)
                elapsed = time.perf_counter() - t0
                latencies.append(elapsed)
                names = [hit.name for hit in hits]
                if should_hit and not hits:
                    failures.append(f"查询 {query!r} 应有命中但结果为空")
                if not should_hit and hits:
                    failures.append(f"查询 {query!r} 应无命中但返回 {names[:3]}")
                if expected_name is not None and expected_name not in names:
                    failures.append(
                        f"查询 {query!r} 未包含预期命中 {expected_name!r}，实际 {names}"
                    )
                print(
                    f"查询 {query!r}: {len(hits)} 条，{elapsed * 1000:.1f} ms"
                    + (f"，首条 {names[0]!r}" if names else "")
                )

            ordered = sorted(latencies)
            avg_ms = statistics.mean(latencies) * 1000
            p95_index = min(len(ordered) - 1, max(0, math.ceil(0.95 * len(ordered)) - 1))
            p95_ms = ordered[p95_index] * 1000
            print(f"检索延迟: 平均 {avg_ms:.1f} ms，P95 {p95_ms:.1f} ms")
            if failures:
                for line in failures:
                    print(f"FAIL: {line}")
                return 1
            if p95_ms >= 100:
                print(f"FAIL: P95 延迟 {p95_ms:.1f} ms 不低于 100 ms 门槛")
                return 1
            print("OK: 自建索引扫描与检索冒烟通过")
            return 0
        finally:
            index.close()


if __name__ == "__main__":
    raise SystemExit(main())
