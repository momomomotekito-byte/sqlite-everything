"""HNSW KNN vs brute force: latency and recall, measured on the release DLL."""
import random
import sqlite3
import struct
import time

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

DIM, N, Q, K = 32, 1000, 100, 10
rng = random.Random(7)
vecs = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(N)]
queries = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(Q)]

con.execute("create virtual table h using hnsw_index")
payload = [(i, struct.pack(f"<{DIM}f", *v)) for i, v in enumerate(vecs)]
con.executemany("insert into h(vec_id, embedding) values (?, ?)", payload)


def qtext(v):
    return ",".join(f"{x:.5f}" for x in v)


def l2(a, b):
    return sum((x - y) ** 2 for x, y in zip(a, b))


# brute force reference
truth = []
for q in queries:
    scored = sorted(range(N), key=lambda i: l2(q, vecs[i]))[:K]
    truth.append(set(scored))

cur = con.cursor()
t0 = time.perf_counter()
results = []
for q in queries:
    rows = cur.execute(
        "select vec_id from h where embedding match ? order by distance limit ?",
        (qtext(q), K),
    ).fetchall()
    results.append(set(r[0] for r in rows))
hnsw_ms = (time.perf_counter() - t0) / Q * 1000

t0 = time.perf_counter()
for q in queries:
    sorted(range(N), key=lambda i: l2(q, vecs[i]))[:K]
brute_ms = (time.perf_counter() - t0) / Q * 1000

recall = sum(len(r & t) for r, t in zip(results, truth)) / (Q * K)
print(f"N={N} dim={DIM} k={K} queries={Q}")
print(f"hnsw KNN      : {hnsw_ms:.3f} ms/query")
print(f"brute force py: {brute_ms:.3f} ms/query")
print(f"speedup       : {brute_ms / hnsw_ms:.2f}x")
print(f"recall@{K}      : {recall:.3f}")
