"""真机冒烟：自建索引的全量扫描、实时增量更新与排除规则（不需要注入按键，锁屏下也能跑）。

显式运行：python tests/smoke_index_watch.py
所有数据和索引都放在 %TEMP% 下的临时目录，结束（含失败）后清理。
"""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import sys
import tempfile
import time

PROJECT_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PROJECT_DIR))

THRESHOLD_S = 3.0


def log(message: str) -> None:
    print(message, flush=True)


def wait_until(predicate, timeout: float = THRESHOLD_S, interval: float = 0.05) -> float | None:
    started = time.perf_counter()
    deadline = started + timeout
    while True:
        value = predicate()
        if value:
            return time.perf_counter() - started
        if time.perf_counter() >= deadline:
            return None
        time.sleep(interval)


def _hit_names(service, terms, limit=50) -> list[str]:
    return [hit.name for hit in service.search(list(terms), limit)]


def _hit_paths(service, terms, limit=50) -> list[str]:
    return [hit.path for hit in service.search(list(terms), limit)]


def main() -> int:
    from oml.index_service import IndexService

    tmp_dir = Path(tempfile.mkdtemp(prefix="oml-smoke-watch-"))
    root = tmp_dir / "root"
    data_dir = tmp_dir / "indexdata"
    service = None
    try:
        (root / "src" / "oldname").mkdir(parents=True, exist_ok=True)
        (root / "excluded").mkdir(parents=True, exist_ok=True)
        target = root / "src" / "oldname" / "target.txt"
        target.write_text("x", encoding="utf-8")
        (root / "excluded" / "inside.txt").write_text("x", encoding="utf-8")
        log(f"临时索引目录: {tmp_dir}")

        builtin = {
            "roots": [str(root)],
            "exclude_names": ["excluded"],
            "exclude_paths": [],
        }
        service = IndexService(builtin, str(data_dir))
        service.start()
        service.activate()

        scanned = wait_until(
            lambda: (
                not service.status().scanning and service.search(["target"], 10)
            ),
            timeout=15.0,
        )
        if scanned is None:
            stats = service.status()
            log(f"失败：初始全量扫描未在 15 秒内完成 scanning={stats.scanning} entries={stats.entries}")
            return 1
        log(f"初始扫描完成: {scanned * 1000:.0f} ms, entries={service.status().entries}")
        if _hit_names(service, ["excluded"]) or _hit_names(service, ["inside"]):
            log("失败：排除目录不应进入索引")
            return 1

        # 1) 新建文件，3 秒内能搜到
        fresh = root / "src" / "fresh_unique_7f3a.txt"
        fresh.write_text("new", encoding="utf-8")
        elapsed = wait_until(lambda: "fresh_unique_7f3a.txt" in _hit_names(service, ["fresh_unique_7f3a"]))
        if elapsed is None or elapsed > THRESHOLD_S:
            log(f"失败：新建文件未在 {THRESHOLD_S} 秒内出现在索引中（耗时={elapsed}）")
            return 1
        log(f"新建文件命中: {elapsed * 1000:.0f} ms（阈值 {THRESHOLD_S * 1000:.0f} ms）")

        # 2) 删除文件，3 秒内搜不到
        fresh.unlink()
        elapsed = wait_until(lambda: not _hit_names(service, ["fresh_unique_7f3a"]))
        if elapsed is None or elapsed > THRESHOLD_S:
            log(f"失败：删除的文件未在 {THRESHOLD_S} 秒内从索引消失（耗时={elapsed}）")
            return 1
        log(f"删除文件移除: {elapsed * 1000:.0f} ms（阈值 {THRESHOLD_S * 1000:.0f} ms）")

        # 3) 重命名目录：旧路径消失、新路径能搜到
        old_dir = root / "src" / "oldname"
        new_dir = root / "src" / "newname_5c9b"
        os.rename(old_dir, new_dir)

        def renamed_ok():
            if _hit_names(service, ["oldname"]):
                return False
            paths = _hit_paths(service, ["target"])
            return (
                bool(paths)
                and all(p.lower().startswith(str(new_dir).lower()) for p in paths)
                and "newname_5c9b" in _hit_names(service, ["newname_5c9b"])
            )

        elapsed = wait_until(renamed_ok)
        if elapsed is None or elapsed > THRESHOLD_S:
            log(
                "失败：目录重命名未在 3 秒内同步 "
                f"old={_hit_names(service, ['oldname'])} new={_hit_paths(service, ['target'])}"
            )
            return 1
        log(f"目录重命名同步: {elapsed * 1000:.0f} ms（阈值 {THRESHOLD_S * 1000:.0f} ms）")

        # 4) 排除目录内的变化不影响索引
        entries_before = service.status().entries
        (root / "excluded" / "should_not_index_4d2e.txt").write_text("x", encoding="utf-8")
        poll_deadline = time.perf_counter() + 1.5
        seen_excluded = False
        while time.perf_counter() < poll_deadline:
            if _hit_names(service, ["should_not_index_4d2e"]):
                seen_excluded = True
                break
            time.sleep(0.05)
        entries_after = service.status().entries
        if seen_excluded or entries_after != entries_before:
            log(
                "失败：排除目录内的变化影响了索引 "
                f"seen={seen_excluded} entries={entries_before}->{entries_after}"
            )
            return 1
        log(f"排除目录变化未影响索引: entries={entries_after} 保持不变")

        log("冒烟通过：增量更新与排除规则符合预期")
        return 0
    finally:
        if service is not None:
            try:
                service.shutdown()
            except Exception as exc:
                log(f"关闭索引服务时出错: {exc}")
        shutil.rmtree(tmp_dir, ignore_errors=True)
        if tmp_dir.exists():
            log(f"警告：临时目录未清理: {tmp_dir}")
        else:
            log(f"已清理临时目录: {tmp_dir}")


if __name__ == "__main__":
    raise SystemExit(main())
