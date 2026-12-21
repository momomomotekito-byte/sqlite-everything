"""Attribute ann_query time: parse vs centroid scan vs candidate scan vs heap."""
import random
import sqlite3
import sys
import time

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

DIM, N = 64, 3000
rng = random.Random(42)
vecs = [[rng.uniform(-1, 1) for _ in range(DIM)] for _ in range(N)]
blob = ";".join(f"{i}:" + ",".join(f"{x:.4f}" for x in v) for i, v in enumerate(vecs))
idx = con.execute("select ann_build(?, ?)", (blob, 64)).fetchone()[0]
q = ",".join(f"{x:.4f}" for x in vecs[0])


def bench(sql, args, n=200):
    cur = con.cursor()
    cur.execute(sql, args).fetchone()
    t0 = time.perf_counter()
    for _ in range(n):
        cur.execute(sql, args).fetchone()
    return (time.perf_counter() - t0) / n * 1000


print("ann_size        ms:", round(bench("select ann_size(?)", (idx,)), 4))
print("ann_query k=10  ms:", round(bench("select ann_query(?, ?, 10)", (idx, q)), 4))
print("ann_query_n np=1  ms:", round(bench("select ann_query_n(?, ?, 10, 1)", (idx, q)), 4))
print("ann_query_n np=8  ms:", round(bench("select ann_query_n(?, ?, 10, 8)", (idx, q)), 4))
print("ann_query_n np=40 ms:", round(bench("select ann_query_n(?, ?, 10, 40)", (idx, q)), 4))
print("ann_query_n np=64 ms:", round(bench("select ann_query_n(?, ?, 10, 64)", (idx, q)), 4))
