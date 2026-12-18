"""真实 Everything 只读冒烟脚本（显式运行：python tests/smoke_everything.py）。

只发送版本/数据库状态查询和只读搜索；Everything 未运行时打印「未运行」并以 0 退出。
Everything 可用时在 %TEMP% 下创建唯一空文件，查询并等待索引命中后打印命中证据并删除文件。
"""

from __future__ import annotations

import os
import secrets
import sys
import tempfile
import time
from pathlib import Path

PROJECT_DIR = Path(__file__).resolve().parent.parent
if str(PROJECT_DIR) not in sys.path:
    sys.path.insert(0, str(PROJECT_DIR))

from oml.everything import EverythingClient, EverythingError  # noqa: E402

POLL_INTERVAL_SECONDS = 0.5
POLL_TIMEOUT_SECONDS = 15.0


def _same_file(path: str, target: Path) -> bool:
    try:
        return os.path.samefile(path, target)
    except OSError:
        return os.path.normcase(os.path.abspath(path)) == os.path.normcase(str(target))


def main() -> int:
    client = EverythingClient(timeout_ms=2000)
    hwnd = client._find_window()
    if not hwnd:
        print("Everything：未运行")
        return 0
    if not client.is_available():
        print("Everything：窗口存在，但数据库尚未加载")
        return 2

    version = client.version() or "未知"
    print("数据库已加载：是")
    print(f"版本：{version}")

    target = Path(tempfile.gettempdir()) / (
        f"oml_smoke_{os.getpid()}_{secrets.token_hex(4)}.txt"
    )
    fd = os.open(str(target), os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    os.close(fd)
    try:
        start = time.monotonic()
        hits = []
        matched = False
        while True:
            try:
                hits = client.search(target.name, 20)
            except EverythingError as exc:
                print(f"真实命中查询失败：{exc}", file=sys.stderr)
                return 1
            matched = any(_same_file(hit.path, target) for hit in hits)
            elapsed = time.monotonic() - start
            if matched or elapsed >= POLL_TIMEOUT_SECONDS:
                break
            time.sleep(POLL_INTERVAL_SECONDS)
        elapsed = time.monotonic() - start
        print(f"目标临时文件：{target}")
        print(f"查询：search({target.name!r}, 20)")
        print(f"命中数：{len(hits)}，等待耗时：{elapsed:.2f}s")
        for index, hit in enumerate(hits[:5], 1):
            print(f"  命中路径 {index}：{hit.path}")
        if not matched:
            print(
                f"失败：{POLL_TIMEOUT_SECONDS:.0f} 秒内未在 Everything 中命中刚创建的文件",
                file=sys.stderr,
            )
            return 1
        matched_path = next(hit.path for hit in hits if _same_file(hit.path, target))
        print(f"真实命中验证通过：{target.name} -> {matched_path}")
    finally:
        target.unlink(missing_ok=True)
        print(f"已删除临时文件：{target}")

    try:
        oml_hits = client.search("oml", 10)
        print(f"search('oml', 10) 命中数：{len(oml_hits)}")
        for index, hit in enumerate(oml_hits[:5], 1):
            print(f"  {index}. {hit.path}")
        none = client.search("surely_no_such_file_zzq", 10)
        print(f"search('surely_no_such_file_zzq', 10) 命中数：{len(none)}")
    except EverythingError as exc:
        print(f"Everything 查询失败：{exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
