"""Parallel cluster scan: correctness and speed above the 16384-entry threshold."""
import random
import sqlite3
import time

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

rng = random.Random(11)
DIM, Q, K = 16, 50, 10


def run(n):
    vecs = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(n)]
    blob = ";".join(f"{i}:" + ",".join(f"{x:.4f}" for x in v) for i, v in enumerate(vecs))
    h = con.execute("select ann_open(?, ?)", (blob, 64)).fetchone()[0]
    queries = [",".join(f"{rng.uniform(-1, 1):.4f}" for _ in range(DIM)) for _ in range(Q)]

    def l2(a, b):
        return sum((x - y) ** 2 for x, y in zip(a, b))

    truth = []
    for q in queries:
        qv = [float(x) for x in q.split(",")]
        truth.append(set(sorted(range(n), key=lambda i: l2(qv, vecs[i]))[:K]))

    cur = con.cursor()
    t0 = time.perf_counter()
    hits = []
    for q in queries:
        out = cur.execute("select ann_query_handle(?, ?, ?)", (h, q, K)).fetchone()[0]
        hits.append(set(int(p.split(":")[0]) for p in out.split("|")))
    ms = (time.perf_counter() - t0) / Q * 1000
    recall = sum(len(a & b) for a, b in zip(hits, truth)) / (Q * K)
    con.execute("select ann_close(?)", (h,))
    return ms, recall


for n in (10000, 20000, 40000):
    ms, rec = run(n)
    print(f"N={n:6d}  {ms:7.3f} ms/query  recall@{K}={rec:.3f}")
