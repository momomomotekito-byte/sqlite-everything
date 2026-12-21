"""Insert scaling: incremental graph update should be near-linear, not O(n^2)."""
import random
import sqlite3
import struct
import sys
import time

DLL = sys.argv[1] if len(sys.argv) > 1 else r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
DIM = 16


def measure(n):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    con.execute("create virtual table h using hnsw_index")
    rng = random.Random(1)
    rows = [(i, struct.pack(f"<{DIM}f", *[rng.uniform(-1, 1) for _ in range(DIM)])) for i in range(n)]
    t0 = time.perf_counter()
    con.executemany("insert into h(vec_id, embedding) values (?, ?)", rows)
    return time.perf_counter() - t0


prev = None
for n in (500, 1000, 2000, 4000):
    dt = measure(n)
    growth = "" if prev is None else f"  growth x{dt / prev:.2f} for x2 rows"
    print(f"n={n:5d}  insert {dt * 1000:9.1f} ms{growth}")
    prev = dt
