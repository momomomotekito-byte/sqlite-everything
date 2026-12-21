"""Rigorous A/B for HNSW KNN: alternating rounds over two DLLs."""
import random
import sqlite3
import statistics
import struct
import sys
import time

A = sys.argv[1]
B = sys.argv[2]
DIM = 16
N = 4000
QUERIES = 1000
ROUNDS = 9

rng = random.Random(1)
rows = [(i, struct.pack(f"<{DIM}f", *[rng.uniform(-1, 1) for _ in range(DIM)])) for i in range(N)]
qs = [struct.pack(f"<{DIM}f", *[rng.uniform(-1, 1) for _ in range(DIM)]) for _ in range(QUERIES)]
SQL = "select vec_id from h where embedding match ? order by distance limit 10"


def measure(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    con.execute("create virtual table h using hnsw_index")
    con.executemany("insert into h(vec_id, embedding) values (?, ?)", rows)
    con.commit()
    # warmup
    for q in qs[:100]:
        con.execute(SQL, (q,)).fetchall()
    t0 = time.perf_counter()
    for q in qs:
        con.execute(SQL, (q,)).fetchall()
    dt = time.perf_counter() - t0
    con.close()
    return dt


ratios = []
for r in range(ROUNDS):
    if r % 2 == 0:
        ta, tb = measure(A), measure(B)
    else:
        tb, ta = measure(B), measure(A)
    ratios.append(tb / ta)
    print(f"round {r + 1}: A={ta * 1e3:.1f} ms B={tb * 1e3:.1f} ms ratio B/A={tb / ta:.3f}")

ratios.sort()
med = statistics.median(ratios)
lo, hi = ratios[0], ratios[-1]
print(f"\nmedian ratio B/A = {med:.3f}  range [{lo:.3f}, {hi:.3f}]  (B={B.split(chr(92))[-1]})")
