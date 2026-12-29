"""自建索引全量扫描基准：隔离数据目录启动 omlw.exe，计时一次 24 小时刷新触发的全量扫描。

用法:
  python scripts/full_scan_bench.py --exe target/release/omlw.exe --cli target/release/oml.exe \
      --base C:/path/base.sqlite3 --label baseline [--timeout 900] [--keep] [--roots "C:\\;D:\\"]

流程:
  1. 复制 base.sqlite3（在线备份 API 产出的独立快照）到临时数据目录，把 meta.last_scan_iso
     改为很久以前，迫使服务启动后按「上次全量扫描已超过 24 小时」跑一次全量扫描；
  2. 写最小 config.json（builtin 模式，root 为空时使用默认根 = 全部固定盘）；
  3. 以 OML_DATA_DIR 指向临时目录启动 omlw.exe，采样耗时、进程 CPU、WAL 文件峰值；
  4. 扫描完成后读 meta 与日志，经 oml.exe quit 退出并清理临时目录（--keep 保留）。
只写临时目录，不触碰真实 %APPDATA%\\oh-my-listary。
"""
import argparse
import ctypes
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
from ctypes import wintypes

OLD_ISO = "2000-01-01T00:00:00+08:00"


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", required=True, help="omlw.exe 路径")
    parser.add_argument("--cli", required=True, help="oml.exe 路径")
    parser.add_argument("--base", required=True, help="基准索引库文件（独立快照）")
    parser.add_argument("--label", required=True)
    parser.add_argument("--timeout", type=float, default=900.0)
    parser.add_argument("--roots", default="", help="分号分隔的根目录；留空 = 默认固定盘")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--scenario", default="warm", choices=["warm", "empty"], help="warm=用 base 索引库；empty=空库全量")
    return parser.parse_args()


def open_ro(db_path):
    return sqlite3.connect("file:" + db_path.replace("\\", "/") + "?mode=ro", uri=True, timeout=30)


def read_meta(db_path):
    if not os.path.exists(db_path):
        return {}
    con = open_ro(db_path)
    try:
        try:
            return dict(con.execute("SELECT key, value FROM meta").fetchall())
        except sqlite3.OperationalError:
            return {}
    finally:
        con.close()


def build_data_dir(base, data_dir, roots, scenario):
    shutil.rmtree(data_dir, ignore_errors=True)
    os.makedirs(data_dir)
    db = os.path.join(data_dir, "index.sqlite3")
    if scenario == "warm":
        shutil.copyfile(base, db)
        con = sqlite3.connect(db)
        con.execute("UPDATE meta SET value=? WHERE key='last_scan_iso'", (OLD_ISO,))
        con.execute("DELETE FROM meta WHERE key='scan_requested'")
        con.commit()
        con.close()
    root_list = [item for item in roots.split(";") if item]
    builtin = {"roots": root_list} if root_list else {}
    with open(os.path.join(data_dir, "config.json"), "w", encoding="utf-8") as handle:
        json.dump(
            {
                "double_ctrl": False,
                "hotkey": "ctrl+alt+shift+f12",
                "theme": "dark",
                "file_search": {"mode": "builtin", "builtin": builtin},
            },
            handle,
        )
    return db


class ProcSampler:
    def __init__(self, pid):
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
        k32.OpenProcess.restype = wintypes.HANDLE
        k32.GetProcessTimes.argtypes = [wintypes.HANDLE] + [ctypes.c_void_p] * 4
        k32.GetProcessTimes.restype = wintypes.BOOL
        k32.GetProcessIoCounters.argtypes = [wintypes.HANDLE, ctypes.c_void_p]
        k32.GetProcessIoCounters.restype = wintypes.BOOL
        self.k32 = k32
        self.handle = k32.OpenProcess(0x1000, False, pid)

    def sample(self):
        if not self.handle:
            return 0.0, 0, 0
        created, exited, kernel, user = (wintypes.FILETIME() for _ in range(4))
        self.k32.GetProcessTimes(
            self.handle, ctypes.byref(created), ctypes.byref(exited), ctypes.byref(kernel), ctypes.byref(user)
        )
        cpu = (
            (kernel.dwHighDateTime << 32 | kernel.dwLowDateTime)
            + (user.dwHighDateTime << 32 | user.dwLowDateTime)
        ) / 1e7
        io = (ctypes.c_ulonglong * 6)()
        self.k32.GetProcessIoCounters(self.handle, ctypes.byref(io))
        # IO_COUNTERS: ReadOp, WriteOp, OtherOp, ReadTransfer, WriteTransfer, OtherTransfer
        return cpu, io[3], io[4]


def main():
    args = parse_args()
    base_meta = read_meta(args.base) if args.scenario == "warm" else {}
    data_dir = os.path.join(os.environ["TEMP"], "oml-fullscan-bench-" + args.label)
    db = build_data_dir(args.base, data_dir, args.roots, args.scenario)
    wal = db + "-wal"
    env = dict(os.environ, OML_DATA_DIR=data_dir)
    started = time.time()
    proc = subprocess.Popen([os.path.abspath(args.exe)], env=env, creationflags=0x00000008)
    sampler = None
    try:
        for _ in range(50):
            time.sleep(0.1)
            if proc.poll() is not None:
                break
        sampler = ProcSampler(proc.pid)
        last_iso = base_meta.get("last_scan_iso")
        finished_at = None
        wal_peak = 0
        cpu0, _, _ = sampler.sample()
        while not proc.poll() and time.time() - started < args.timeout:
            time.sleep(0.25)
            try:
                size = os.path.getsize(wal)
                wal_peak = max(wal_peak, size)
            except OSError:
                pass
            meta = read_meta(db)
            iso = meta.get("last_scan_iso")
            if finished_at is None and iso and iso != last_iso and iso != OLD_ISO:
                finished_at = time.time()
                break
        elapsed = (finished_at or time.time()) - started
        cpu1, read_bytes, write_bytes = sampler.sample()
        meta = read_meta(db)
        logs = []
        for name in ("oml.log",):
            path = os.path.join(data_dir, name)
            if os.path.exists(path):
                with open(path, encoding="utf-8", errors="replace") as handle:
                    logs = [line.rstrip() for line in handle if "扫描" in line or "清理" in line or "对账" in line]
        print(
            json.dumps(
                {
                    "label": args.label,
                    "scenario": args.scenario,
                    "finished": finished_at is not None,
                    "elapsed_sec": round(elapsed, 1),
                    "cpu_sec": round(cpu1 - cpu0, 1),
                    "read_mb": round(read_bytes / 1e6, 1),
                    "write_mb": round(write_bytes / 1e6, 1),
                    "wal_peak_mb": round(wal_peak / 1e6, 1),
                    "db_bytes": os.path.getsize(db),
                    "meta_count_entries": meta.get("count_entries"),
                    "meta_last_scan_iso": meta.get("last_scan_iso"),
                    "meta_scan_id": meta.get("scan_id"),
                    "logs": logs[-6:],
                },
                ensure_ascii=False,
            ),
            flush=True,
        )
    finally:
        try:
            subprocess.run([os.path.abspath(args.cli), "quit"], env=env, timeout=30, check=False)
        except Exception as err:  # noqa: BLE001
            print("quit 失败:", err, flush=True)
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            print("进程未在 15 秒内退出，已强制结束", flush=True)
        if args.keep:
            print("保留数据目录:", data_dir, flush=True)
        else:
            shutil.rmtree(data_dir, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
