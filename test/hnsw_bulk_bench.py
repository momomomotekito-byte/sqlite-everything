"""HNSW 一括 INSERT のスケーリング計測。

dim=16 のランダムベクトルを n = 5k, 10k, 20k, 40k, 80k 行まとめて INSERT し、
各 n を 3 回計測した中央値から

  * 行あたり時間 (us/row)
  * 直前の n からの倍率 (時間比 / 行数比)
  * 累積の指数 = log(時間比) / log(n 比)

を表にする。指数が 1.0 なら線形、1.3 なら超線形であることを意味する。

使い方:
  python test/hnsw_bulk_bench.py [path-to-sqlite_everything.dll] [--runs N]
"""
import os
import random
import sqlite3
import statistics
import struct
import sys
import time

DIM = 16
SIZES = (5_000, 10_000, 20_000, 40_000, 80_000)


def parse_args(argv):
    dll = None
    runs = 3
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--runs":
            i += 1
            runs = int(argv[i])
        elif dll is None:
            dll = arg
        else:
            sys.exit(f"不明な引数: {arg}")
        i += 1
    if dll is None:
        dll = os.path.join(
            os.environ.get("CARGO_TARGET_DIR", "target"),
            "release",
            "sqlite_everything.dll",
        )
    return dll, runs


def make_rows(n, seed=1):
    rng = random.Random(seed)
    return [
        (i, struct.pack(f"<{DIM}f", *[rng.uniform(-1.0, 1.0) for _ in range(DIM)]))
        for i in range(n)
    ]


def measure(dll, rows):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    con.execute("create virtual table h using hnsw_index")
    payload = rows
    t0 = time.perf_counter()
    con.executemany("insert into h(vec_id, embedding) values (?, ?)", payload)
    con.commit()
    dt = time.perf_counter() - t0
    con.close()
    return dt


def main():
    dll, runs = parse_args(sys.argv[1:])
    if not os.path.exists(dll):
        sys.exit(f"DLL が見つかりません: {dll}")
    print(f"DLL   : {dll}")
    print(f"dim   : {DIM}   runs/n: {runs} (中央値)")
    print()
    header = (
        f"{'n':>7} | {'median s':>9} | {'us/row':>8} | "
        f"{'時間比':>7} | {'行数比':>6} | {'指数':>5}"
    )
    print(header)
    print("-" * len(header))
    prev_n = None
    prev_t = None
    results = []
    for n in SIZES:
        rows = make_rows(n)
        samples = [measure(dll, rows) for _ in range(runs)]
        t = statistics.median(samples)
        results.append((n, t))
        per_row = t / n * 1e6
        if prev_n is None:
            ratio = nratio = expo = ""
        else:
            ratio = f"x{t / prev_t:.2f}"
            nratio = f"x{n / prev_n:.0f}"
            expo = f"{__import__('math').log(t / prev_t) / __import__('math').log(n / prev_n):.3f}"
        print(
            f"{n:>7} | {t:>9.3f} | {per_row:>8.2f} | "
            f"{ratio:>7} | {nratio:>6} | {expo:>5}"
        )
        prev_n, prev_t = n, t
    if len(results) >= 2:
        import math

        n0, t0 = results[0]
        n1, t1 = results[-1]
        total = math.log(t1 / t0) / math.log(n1 / n0)
        print()
        print(
            f"総合指数 ({n0} -> {n1}): {total:.3f} "
            f"(時間 {t1 / t0:.2f}x, 行数 {n1 / n0:.0f}x)"
        )


if __name__ == "__main__":
    main()
