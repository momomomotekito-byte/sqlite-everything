"""Uniform-random vector search: BLOB API vs handle registry vs sqlite-vec."""
import random
import sqlite3
import sys
import time

OURS = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
sys.path.insert(0, r"C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\pyvec")
import sqlite_vec  # noqa: E402

DIM, N, Q, K = 64, 3000, 100, 10
rng = random.Random(42)
vecs = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(N)]
queries = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(Q)]

# sqlite-vec
sv = sqlite3.connect(":memory:")
sv.enable_load_extension(True)
sv.load_extension(sqlite_vec.loadable_path())
sv.execute(f"create virtual table v using vec0(embedding float[{DIM}])")
sv.executemany("insert into v(rowid, embedding) values (?, ?)",
               [(i, sqlite_vec.serialize_float32(x)) for i, x in enumerate(vecs)])
t0 = time.perf_counter()
for q in queries:
    sv.execute("select rowid, distance from v where embedding match ? order by distance limit ?",
               (sqlite_vec.serialize_float32(q), K)).fetchall()
sv_ms = (time.perf_counter() - t0) / Q * 1000

# ours
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(OURS)
con.enable_load_extension(False)
blob = ";".join(f"{i}:" + ",".join(f"{x:.4f}" for x in v) for i, v in enumerate(vecs))
qstrs = [",".join(f"{x:.4f}" for x in q) for q in queries]
idx = con.execute("select ann_build(?, ?)", (blob, 64)).fetchone()[0]
h = con.execute("select ann_open(?, ?)", (blob, 64)).fetchone()[0]

cur = con.cursor()
t0 = time.perf_counter()
for q in qstrs:
    cur.execute("select ann_query(?, ?, ?)", (idx, q, K)).fetchone()
blob_ms = (time.perf_counter() - t0) / Q * 1000

t0 = time.perf_counter()
for q in qstrs:
    cur.execute("select ann_query_handle(?, ?, ?)", (h, q, K)).fetchone()
handle_ms = (time.perf_counter() - t0) / Q * 1000

print(f"sqlite-vec (vec0)        : {sv_ms:.3f} ms/query")
print(f"ours ann_query (BLOB)   : {blob_ms:.3f} ms/query  ({blob_ms / sv_ms:.2f}x of sqlite-vec time)")
print(f"ours ann_query_handle   : {handle_ms:.3f} ms/query  ({handle_ms / sv_ms:.2f}x of sqlite-vec time)")
print(f"handle speedup over BLOB: {blob_ms / handle_ms:.2f}x")
