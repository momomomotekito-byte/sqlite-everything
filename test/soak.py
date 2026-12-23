#!/usr/bin/env python3
"""Soak / stability tests for the sqlite-everything extension.

Usage:
    python test/soak.py <path-to-sqlite_everything.dll>

What is measured:
  (a) open/close churn  -- the same database is opened and closed 1000 times
      and process memory is sampled every 100 cycles.  Memory must not keep
      growing: the peak after warm-up has to stay within MEM_LIMIT_MB of the
      post-warm-up baseline.
      RSS comes from psutil when available, else from
      GetProcessMemoryInfo (ctypes/psapi).  If neither works the memory part
      is reported as SKIP.
  (b) long-lived connection -- thousands of insert/select/update operations on
      one open connection.  Every result is verified, and the per-operation
      time of the second half must be < 3x the first half.
  (c) a shortened (a)+(b) over the encrypted `enc` VFS.

Exit status: 0 when nothing failed (skips allowed), 1 on any FAIL.
"""

import ctypes
import os
import shutil
import sqlite3
import sys
import tempfile
import time
import traceback
from urllib.parse import quote

DLL = None
BOOT = None
RESULTS = []  # (name, status, detail) with status in {"PASS", "FAIL", "SKIP"}

MIB = 1024 * 1024

OPEN_CLOSE_ITERS = 1000
OPEN_CLOSE_ROWS = 100
MEM_LIMIT_MB = 32.0

OPS_ITERS = 4000
OPS_BLOCKS = 40
TIME_RATIO_LIMIT = 3.0

ENC_OPEN_CLOSE_BUDGET = 12.0  # seconds spent on the enc open/close churn
ENC_OPEN_CLOSE_MAX = 300
ENC_OPS_ITERS = 600


class Skip(Exception):
    """Raised when a check cannot run in this environment."""


# ---------------------------------------------------------------------------
# Memory sampling
# ---------------------------------------------------------------------------

_MEM_GETTER = None
_MEM_SOURCE = None


def _build_mem_getter():
    global _MEM_GETTER, _MEM_SOURCE
    if _MEM_GETTER is not None:
        return _MEM_GETTER
    try:  # preferred: psutil RSS
        import psutil

        proc = psutil.Process()
        _MEM_GETTER = lambda: proc.memory_info().rss
        _MEM_SOURCE = "psutil RSS"
        return _MEM_GETTER
    except Exception:
        pass
    if sys.platform == "win32":  # fallback: ctypes + Windows API
        try:
            class PROCESS_MEMORY_COUNTERS(ctypes.Structure):
                _fields_ = [
                    ("cb", ctypes.c_ulong),
                    ("PageFaultCount", ctypes.c_ulong),
                    ("PeakWorkingSetSize", ctypes.c_size_t),
                    ("WorkingSetSize", ctypes.c_size_t),
                    ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                    ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                    ("PagefileUsage", ctypes.c_size_t),
                    ("PeakPagefileUsage", ctypes.c_size_t),
                ]

            kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
            get_info = getattr(kernel32, "K32GetProcessMemoryInfo", None)
            if get_info is None:
                psapi = ctypes.WinDLL("psapi", use_last_error=True)
                get_info = psapi.GetProcessMemoryInfo
            get_info.argtypes = [
                ctypes.c_void_p,
                ctypes.POINTER(PROCESS_MEMORY_COUNTERS),
                ctypes.c_ulong,
            ]
            get_info.restype = ctypes.c_int
            handle = kernel32.GetCurrentProcess()

            def read_ws():
                counters = PROCESS_MEMORY_COUNTERS()
                counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS)
                if not get_info(handle, ctypes.byref(counters), counters.cb):
                    raise OSError("GetProcessMemoryInfo failed")
                return int(counters.WorkingSetSize)

            _MEM_GETTER = read_ws
            _MEM_SOURCE = "ctypes WorkingSetSize"
            return _MEM_GETTER
        except Exception:
            pass
    _MEM_GETTER = False  # sentinel: unavailable
    _MEM_SOURCE = "unavailable"
    return _MEM_GETTER


def memory_bytes():
    getter = _build_mem_getter()
    if getter is False:
        raise Skip("メモリ取得手段がない（psutil も Windows API も不可）")
    return getter()


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

def boot():
    """Loads the extension once into a kept-alive in-memory connection."""
    global BOOT
    if BOOT is None:
        BOOT = sqlite3.connect(":memory:")
        BOOT.enable_load_extension(True)
        BOOT.load_extension(DLL)
        BOOT.enable_load_extension(False)
    return BOOT


def enc_uri(path, key="soak-secret"):
    path = os.path.abspath(path).replace("\\", "/")
    return "file:" + path + "?vfs=enc&key=" + quote(key, safe="")


def make_db(path, rows=OPEN_CLOSE_ROWS):
    """Creates a small database used by the open/close churn."""
    if os.path.exists(path):
        os.remove(path)
    for suffix in ("-journal", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    conn = sqlite3.connect(path)
    try:
        conn.execute("create table soak(id integer primary key, name text, blob blob)")
        conn.executemany(
            "insert into soak(name, blob) values(?, ?)",
            [("row-%04d" % i, b"z" * 64) for i in range(rows)],
        )
        conn.commit()
    finally:
        conn.close()
    return rows


def check(name, fn):
    try:
        detail = fn()
        RESULTS.append((name, "PASS", detail or ""))
        print("PASS  %s%s" % (name, ("  [" + detail + "]") if detail else ""))
    except Skip as exc:
        RESULTS.append((name, "SKIP", str(exc)))
        print("SKIP  %s -> %s" % (name, exc))
    except Exception as exc:  # noqa: BLE001 - report every failure
        RESULTS.append((name, "FAIL", repr(exc)))
        print("FAIL  %s -> %r" % (name, exc))
        traceback.print_exc()


# ---------------------------------------------------------------------------
# (a) open/close churn + memory
# ---------------------------------------------------------------------------

def _open_plain(path):
    # The extension is loaded once (see boot): loading it on every connection
    # would exhaust the process-wide Windows TLS slots of the Rust runtime
    # long before 1000 cycles ("out of TLS indexes, aborting").
    boot()
    conn = sqlite3.connect(path, timeout=10)
    try:
        return conn.execute("select count(*) from soak").fetchone()[0]
    finally:
        conn.close()


def _open_enc(path):
    boot()
    conn = sqlite3.connect(enc_uri(path), uri=True, timeout=10)
    try:
        return conn.execute("select count(*) from soak").fetchone()[0]
    finally:
        conn.close()


def open_close_churn(path, iterations, opener, expected_rows, label):
    # About ten memory samples regardless of the churn length.
    checkpoint = max(1, iterations // 10)
    samples = []  # (iteration, bytes)
    for i in range(1, iterations + 1):
        got = opener(path)
        if got != expected_rows:
            raise AssertionError(
                "%s: iteration %d returned row count %r, expected %d"
                % (label, i, got, expected_rows)
            )
        if i % checkpoint == 0 or i == iterations:
            samples.append((i, memory_bytes()))

    # Verify the database survived the churn.
    conn = sqlite3.connect(path) if label.startswith("plain") else sqlite3.connect(
        enc_uri(path), uri=True, timeout=10
    )
    try:
        integrity = conn.execute("pragma integrity_check").fetchone()[0]
        count = conn.execute("select count(*) from soak").fetchone()[0]
    finally:
        conn.close()
    if integrity != "ok":
        raise AssertionError("%s: integrity_check after churn = %r" % (label, integrity))
    if count != expected_rows:
        raise AssertionError(
            "%s: %d rows after churn, expected %d" % (label, count, expected_rows)
        )

    shown = " ".join("%d:%0.1fMB" % (i, b / MIB) for i, b in samples)
    warm = min(checkpoint * 2, iterations)  # ignore start-up allocations
    after = [b for i, b in samples if i >= warm]
    if not after:
        raise Skip("%s: %d 回ではウォームアップ後のサンプルがない" % (label, iterations))
    baseline = after[0]
    peak = max(after)
    delta = peak - baseline
    detail = "%d 回, %s, 基準 %0.1fMB, ピーク %0.1fMB, 増加 %0.1fMB (上限 %0.0fMB) [%s]" % (
        iterations,
        _MEM_SOURCE,
        baseline / MIB,
        peak / MIB,
        delta / MIB,
        MEM_LIMIT_MB,
        shown,
    )
    if delta > MEM_LIMIT_MB * MIB:
        raise AssertionError(
            "%s: メモリが増え続けている（ウォームアップ後 +%0.1fMB > 上限 %0.0fMB）: %s"
            % (label, delta / MIB, MEM_LIMIT_MB, shown)
        )
    return detail


def test_plain_open_close(tmp):
    path = os.path.join(tmp, "plain_churn.db")
    rows = make_db(path)
    memory_bytes()  # fail fast (Skip) before the churn if no memory source
    return open_close_churn(path, OPEN_CLOSE_ITERS, _open_plain, rows, "plain open/close")


def test_enc_open_close(tmp):
    path = os.path.join(tmp, "enc_churn.db")
    boot()
    rows = make_db(path)  # plain DB is recreated below through the enc VFS
    os.remove(path)
    conn = sqlite3.connect(enc_uri(path), uri=True, timeout=10)
    try:
        conn.execute("create table soak(id integer primary key, name text, blob blob)")
        conn.executemany(
            "insert into soak(name, blob) values(?, ?)",
            [("row-%04d" % i, b"z" * 64) for i in range(rows)],
        )
        conn.commit()
    finally:
        conn.close()
    memory_bytes()  # fail fast (Skip) before the churn if no memory source

    # PBKDF2 on every open is expensive: size the churn to a time budget.
    t0 = time.perf_counter()
    _open_enc(path)
    one = max(time.perf_counter() - t0, 1e-3)
    iterations = int(ENC_OPEN_CLOSE_BUDGET / one)
    iterations = max(10, min(ENC_OPEN_CLOSE_MAX, iterations))
    return open_close_churn(path, iterations, _open_enc, rows, "enc open/close")


# ---------------------------------------------------------------------------
# (b) long-lived connection: correctness + per-op time ratio
# ---------------------------------------------------------------------------

def ops_soak(conn, iterations, label):
    conn.execute("create table kv(k integer primary key, v text, n integer)")
    conn.commit()
    block = max(1, iterations // OPS_BLOCKS)
    blocks = []  # (ops, seconds)
    for start in range(0, iterations, block):
        stop = min(start + block, iterations)
        t0 = time.perf_counter()
        for i in range(start, stop):
            conn.execute(
                "insert into kv(k, v, n) values(?, ?, ?)",
                (i, "v-%06d" % i, i * 3),
            )
            row = conn.execute("select v, n from kv where k = ?", (i,)).fetchone()
            if row != ("v-%06d" % i, i * 3):
                raise AssertionError(
                    "%s: op %d read back %r, expected %r"
                    % (label, i, row, ("v-%06d" % i, i * 3))
                )
            conn.execute("update kv set n = n + 1 where k = ?", (i,))
            row = conn.execute("select n from kv where k = ?", (i,)).fetchone()
            if row != (i * 3 + 1,):
                raise AssertionError(
                    "%s: op %d update read back %r, expected %d"
                    % (label, i, row, i * 3 + 1)
                )
        conn.commit()
        blocks.append((stop - start, time.perf_counter() - t0))

    total = conn.execute("select count(*) from kv").fetchone()[0]
    if total != iterations:
        raise AssertionError("%s: %d rows, expected %d" % (label, total, iterations))
    total_n = conn.execute("select sum(n) from kv").fetchone()[0]
    expected_n = sum(i * 3 + 1 for i in range(iterations))
    if total_n != expected_n:
        raise AssertionError(
            "%s: sum(n) = %r, expected %d" % (label, total_n, expected_n)
        )
    for k in (0, iterations // 2, iterations - 1):
        row = conn.execute("select v, n from kv where k = ?", (k,)).fetchone()
        if row != ("v-%06d" % k, k * 3 + 1):
            raise AssertionError("%s: spot check k=%d -> %r" % (label, k, row))

    # Drop the first block (statement cache / page warm-up), then compare halves.
    measured = blocks[1:] if len(blocks) > 3 else blocks
    half = len(measured) // 2
    first, second = measured[:half], measured[half:]
    first_ops = sum(o for o, _ in first)
    second_ops = sum(o for o, _ in second)
    first_s = sum(t for _, t in first)
    second_s = sum(t for _, t in second)
    if not first_ops or not second_ops:
        raise Skip("%s: ブロック数が足りない" % label)
    first_us = first_s / first_ops * 1e6
    second_us = second_s / second_ops * 1e6
    ratio = second_us / first_us if first_us > 0 else float("inf")
    detail = "%d 回, 前半 %0.1fµs/op, 後半 %0.1fµs/op, 比 %0.2fx (上限 %0.1fx)" % (
        iterations,
        first_us,
        second_us,
        ratio,
        TIME_RATIO_LIMIT,
    )
    if ratio >= TIME_RATIO_LIMIT:
        raise AssertionError(
            "%s: 後半が前半より遅すぎる（比 %0.2fx >= %0.1fx）: 前半 %0.1fµs/op, 後半 %0.1fµs/op"
            % (label, ratio, TIME_RATIO_LIMIT, first_us, second_us)
        )
    return detail


def test_plain_ops(tmp):
    path = os.path.join(tmp, "plain_ops.db")
    if os.path.exists(path):
        os.remove(path)
    conn = sqlite3.connect(path, timeout=10)
    try:
        conn.enable_load_extension(True)
        conn.load_extension(DLL)
        conn.enable_load_extension(False)
        return ops_soak(conn, OPS_ITERS, "plain ops")
    finally:
        conn.close()


def test_enc_ops(tmp):
    path = os.path.join(tmp, "enc_ops.db")
    if os.path.exists(path):
        os.remove(path)
    boot()
    conn = sqlite3.connect(enc_uri(path), uri=True, timeout=10)
    try:
        return ops_soak(conn, ENC_OPS_ITERS, "enc ops")
    finally:
        conn.close()


# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

def main():
    global DLL
    if len(sys.argv) != 2:
        print("usage: python test/soak.py <sqlite_everything.dll>")
        return 2
    DLL = os.path.abspath(sys.argv[1])
    if not os.path.exists(DLL):
        print("DLL not found: " + DLL)
        return 2

    tmp = tempfile.mkdtemp(prefix="soak_")
    try:
        check("(a) plain open/close x%d + memory" % OPEN_CLOSE_ITERS, lambda: test_plain_open_close(tmp))
        check("(b) plain long-lived connection x%d" % OPS_ITERS, lambda: test_plain_ops(tmp))
        check("(c) enc open/close (short) + memory", lambda: test_enc_open_close(tmp))
        check("(c) enc long-lived connection x%d (short)" % ENC_OPS_ITERS, lambda: test_enc_ops(tmp))
    finally:
        if BOOT is not None:
            BOOT.close()
        shutil.rmtree(tmp, ignore_errors=True)

    passed = sum(1 for _, s, _ in RESULTS if s == "PASS")
    skipped = sum(1 for _, s, _ in RESULTS if s == "SKIP")
    failed = [r for r in RESULTS if r[1] == "FAIL"]
    print("\npassed: %d, skipped: %d, failed: %d" % (passed, skipped, len(failed)))
    for name, _, err in failed:
        print("  FAILED: %s %s" % (name, err))
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main())
