"""Per-batch insert cost: distinguishes n log n (marginal cost grows slowly)
from an O(n)-per-insert step (marginal cost doubles with n)."""
import random
import sqlite3
import struct
import sys
import time

DLL = sys.argv[1] if len(sys.argv) > 1 else r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
DIM = 16
BATCH = 1000
TOTAL = 16000

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)
con.execute("create virtual table h using hnsw_index")
rng = random.Random(1)


def run(start):
    rows = [
        (i, struct.pack(f"<{DIM}f", *[rng.uniform(-1, 1) for _ in range(DIM)]))
        for i in range(start, start + BATCH)
    ]
    t0 = time.perf_counter()
    con.executemany("insert into h(vec_id, embedding) values (?, ?)", rows)
    return time.perf_counter() - t0


prev = None
for start in range(0, TOTAL, BATCH):
    dt = run(start)
    ratio = "" if prev is None else f"  x{dt / prev:.2f}"
    print(f"batch {start:6d}-{start + BATCH:6d}: {dt * 1000:8.1f} ms  {dt / BATCH * 1e6:7.1f} us/insert{ratio}")
    prev = dt
