"""Does ann_* cost scale with index size? (BLOB load vs parse vs scan)"""
import random
import sqlite3
import time

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

rng = random.Random(1)


def make(n):
    vecs = [[rng.uniform(-1, 1) for _ in range(64)] for _ in range(n)]
    blob = ";".join(f"{i}:" + ",".join(f"{x:.4f}" for x in v) for i, v in enumerate(vecs))
    return blob, ",".join(f"{x:.4f}" for x in vecs[0])


def bench(sql, args, reps=100):
    cur = con.cursor()
    cur.execute(sql, args).fetchone()
    t0 = time.perf_counter()
    for _ in range(reps):
        cur.execute(sql, args).fetchone()
    return (time.perf_counter() - t0) / reps * 1000


for n in (100, 1000, 3000):
    blob, q = make(n)
    idx = con.execute("select ann_build(?, ?)", (blob, min(64, max(1, n // 10)))).fetchone()[0]
    size = len(idx)
    print(f"n={n:5d} index={size/1024:8.1f} KiB  ann_size={bench('select ann_size(?)', (idx,)):.4f} ms"
          f"  ann_query={bench('select ann_query(?, ?, 10)', (idx, q)):.4f} ms")
