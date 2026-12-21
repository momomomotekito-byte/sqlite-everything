"""A/B: buffered GK insertion vs the previous per-value compression."""
import random
import sqlite3
import statistics
import time

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

rng = random.Random(1)
vals = [rng.random() for _ in range(100000)]


def measure(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    con.execute("create table t(x)")
    con.executemany("insert into t values (?)", [(v,) for v in vals])
    times = []
    for _ in range(5):
        t0 = time.perf_counter()
        con.execute("select qsketch(x, 50) from t").fetchone()
        times.append(time.perf_counter() - t0)
    return statistics.median(times)


old = measure(OLD)
new = measure(NEW)
print(f"qsketch aggregate over 100k rows: old {old*1000:8.2f} ms  new {new*1000:8.2f} ms  speedup {old/new:5.2f}x")
