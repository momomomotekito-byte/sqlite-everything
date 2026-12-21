"""Batch API vs per-row SQL calls: the boundary win, measured end to end."""
import sqlite3
import statistics
import time

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

VALUES = [f"hello world {i}" for i in range(200)]
LIST = "|".join(VALUES)

cases = [
    ("slugify", "slugify(?)", "batch_apply('slugify', ?)"),
    ("upper", "upper(?)", "batch_apply('upper', ?)"),
    ("sha256", "sha256(?)", "batch_apply('sha256', ?)"),
]

print(f"{'fn':10} {'per-row ops/s':>14} {'batch ops/s':>12} {'batch/per-row':>14}")
for label, one, batch in cases:
    cur = con.cursor()
    cur.execute(f"select {one}", (VALUES[0],)).fetchone()
    cur.execute(f"select {batch}", (LIST,)).fetchone()
    one_times, batch_times = [], []
    for _ in range(7):
        t0 = time.perf_counter()
        for v in VALUES:
            cur.execute(f"select {one}", (v,)).fetchone()
        one_times.append(time.perf_counter() - t0)
        t0 = time.perf_counter()
        cur.execute(f"select {batch}", (LIST,)).fetchone()
        batch_times.append(time.perf_counter() - t0)
    a = statistics.median(one_times)
    b = statistics.median(batch_times)
    print(f"{label:10} {len(VALUES) / a:14,.0f} {len(VALUES) / b:12,.0f} {a / b:14.2f}x")
