#!/usr/bin/env python3
"""Performance comparison: plain default VFS vs the encrypted ``enc`` VFS.

Usage:
    python test/enc_perf.py <path-to-sqlite_everything.dll> [--rows N] [--rounds N] [--key K]

`--key` is passed as the `key=` URI parameter (default `secret`). A raw
`hex:<128 hex digits>` key skips PBKDF2, which is useful to separate
key-derivation cost from page-codec cost.

For each round the same workload is run on (a) a plain SQLite database and
(b) an encrypted one (``file:...?vfs=enc&key=...``), alternating the order so
neither side systematically benefits from OS cache warmth. Reported numbers
are the median over the rounds:

* open      - connect (+ first statement) time, i.e. key derivation cost
* insert    - create table + 20000 inserts in one transaction + commit
* query     - full scan aggregate, 200 point lookups, range aggregate
* size      - final database file size in bytes

The script prints a table and the enc/plain ratio for every metric (>1 means
the encrypted VFS is slower). It exits 0 unless the workload fails.
"""

import argparse
import os
import shutil
import sqlite3
import statistics
import sys
import tempfile
import time
from urllib.parse import quote

DLL = None
BOOT = None
PAGE = 4096


def boot():
    """Loads the extension once (registers the process-wide enc VFS)."""
    global BOOT
    if BOOT is None:
        BOOT = sqlite3.connect(":memory:")
        BOOT.enable_load_extension(True)
        BOOT.load_extension(DLL)
        BOOT.enable_load_extension(False)
    return BOOT


def uri(path, key):
    path = os.path.abspath(path).replace("\\", "/")
    return "file:" + path + "?vfs=enc&key=" + quote(key, safe="")


def connect_plain(path):
    return sqlite3.connect(path, timeout=10)


def connect_enc(path, key="secret"):
    boot()
    return sqlite3.connect(uri(path, key), uri=True, timeout=10)


def make_rows(rows):
    payload = b"x" * 200
    return [("name-%05d" % i, payload) for i in range(rows)]


def run_workload(connect, path, rows_data):
    """Runs one full round; returns a dict of timings and the file size."""
    if os.path.exists(path):
        os.remove(path)
    for suffix in ("-journal", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)

    t0 = time.perf_counter()
    conn = connect(path)
    # Force a real page read so the open cost includes the key derivation.
    conn.execute("select count(*) from sqlite_master").fetchone()
    open_time = time.perf_counter() - t0

    t0 = time.perf_counter()
    conn.execute("create table t(id integer primary key, name text, blob blob)")
    conn.executemany("insert into t(name, blob) values(?, ?)", rows_data)
    conn.commit()
    insert_time = time.perf_counter() - t0
    conn.close()

    conn = connect(path)
    # Warm-up read so the timer excludes the open/key-derivation cost that is
    # reported separately (otherwise PBKDF2 would dominate the query metric).
    conn.execute("select count(*) from sqlite_master").fetchone()
    t0 = time.perf_counter()
    scan = conn.execute(
        "select count(*), sum(length(blob)), max(id) from t"
    ).fetchone()
    point = 0
    for i in range(0, len(rows_data), max(1, len(rows_data) // 200)):
        point += conn.execute(
            "select length(blob) from t where id=?", (i + 1,)
        ).fetchone()[0]
    ranged = conn.execute(
        "select count(*), sum(id) from t where id between ? and ?",
        (len(rows_data) // 4, 3 * len(rows_data) // 4),
    ).fetchone()
    query_time = time.perf_counter() - t0
    conn.close()

    assert scan[0] == len(rows_data), scan
    assert ranged[0] > 0, ranged
    assert point > 0
    return {
        "open": open_time,
        "insert": insert_time,
        "query": query_time,
        "size": os.path.getsize(path),
    }


METRICS = ("open", "insert", "query", "size")


def main():
    global DLL
    parser = argparse.ArgumentParser()
    parser.add_argument("dll")
    parser.add_argument("--rows", type=int, default=20000)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--key", default="secret")
    args = parser.parse_args()

    DLL = os.path.abspath(args.dll)
    if not os.path.exists(DLL):
        print("DLL not found: " + DLL)
        return 2
    rows_data = make_rows(args.rows)

    tmp = tempfile.mkdtemp(prefix="enc_perf_")
    samples = {"plain": {m: [] for m in METRICS}, "enc": {m: [] for m in METRICS}}
    try:
        for round_no in range(args.rounds):
            order = (("plain", connect_plain), ("enc", lambda p: connect_enc(p, args.key)))
            if round_no % 2 == 1:
                order = order[::-1]
            for name, connect in order:
                path = os.path.join(tmp, "%s_%d.db" % (name, round_no))
                result = run_workload(connect, path, rows_data)
                for metric in METRICS:
                    samples[name][metric].append(result[metric])
                os.remove(path)
    finally:
        if BOOT is not None:
            BOOT.close()
        shutil.rmtree(tmp, ignore_errors=True)

    medians = {
        name: {m: statistics.median(v) for m, v in metrics.items()}
        for name, metrics in samples.items()
    }
    print("rows=%d rounds=%d (median)" % (args.rows, args.rounds))
    print("%-8s %12s %12s %8s" % ("metric", "plain", "enc", "enc/plain"))
    for metric in METRICS:
        plain = medians["plain"][metric]
        enc = medians["enc"][metric]
        ratio = enc / plain if plain else float("inf")
        unit = "s" if metric != "size" else "B"
        print(
            "%-8s %10.4f%-1s %10.4f%-1s %8.2fx"
            % (metric, plain, unit, enc, unit, ratio)
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
