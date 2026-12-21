"""Vector search head-to-head: sqlite-everything (IVF functions) vs sqlite-vec (vec0)."""
import json
import random
import sqlite3
import sys
import time

sys.path.insert(0, r"C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\pyvec")
import sqlite_vec  # noqa: E402

OURS = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

DIM, N, Q, K = 64, 3000, 100, 10
rng = random.Random(42)
vecs = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(N)]
queries = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(Q)]

# --- sqlite-vec ---
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(sqlite_vec.loadable_path())
con.enable_load_extension(False)
con.execute(f"create virtual table v using vec0(embedding float[{DIM}])")
t0 = time.perf_counter()
con.executemany("insert into v(rowid, embedding) values (?, ?)",
                [(i, sqlite_vec.serialize_float32(x)) for i, x in enumerate(vecs)])
vec_insert = time.perf_counter() - t0
t0 = time.perf_counter()
for q in queries:
    con.execute("select rowid, distance from v where embedding match ? order by distance limit ?",
                (sqlite_vec.serialize_float32(q), K)).fetchall()
vec_query = time.perf_counter() - t0

# --- sqlite-everything ---
con2 = sqlite3.connect(":memory:")
con2.enable_load_extension(True)
con2.load_extension(OURS)
con2.enable_load_extension(False)
blob = ";".join(f"{i}:" + ",".join(f"{x:.4f}" for x in v) for i, v in enumerate(vecs))
t0 = time.perf_counter()
idx = con2.execute("select ann_build(?, ?)", (blob, 64)).fetchone()[0]
our_build = time.perf_counter() - t0
qstrs = [",".join(f"{x:.4f}" for x in q) for q in queries]
t0 = time.perf_counter()
for qs in qstrs:
    con2.execute("select ann_query(?, ?, ?)", (idx, qs, K)).fetchone()
our_query = time.perf_counter() - t0

recall = con2.execute("select ann_recall(?, ?, ?)", (idx, blob, K)).fetchone()[0]

print(f"dataset: N={N} dim={DIM}, queries={Q}, k={K}")
print(f"{'':22} {'total s':>10} {'per query ms':>14}")
print(f"{'sqlite-vec build+insert':22} {vec_insert:10.3f}")
print(f"{'sqlite-vec query':22} {vec_query:10.3f} {vec_query / Q * 1000:14.3f}")
print(f"{'ours build':22} {our_build:10.3f}")
print(f"{'ours query':22} {our_query:10.3f} {our_query / Q * 1000:14.3f}")
print(f"ours recall@10 = {recall:.3f}")
