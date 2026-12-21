"""A/B: sparse set-bit merge vs dense word pass for bitmap boolean ops."""
import random
import sqlite3
import statistics
import time

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

rng = random.Random(9)
a = sorted(rng.sample(range(1_000_000), 100))
b = sorted(rng.sample(range(1_000_000), 100))
la = ",".join(map(str, a))
lb = ",".join(map(str, b))


def connect(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    return con


old, new = connect(OLD), connect(NEW)
for op in ("bitmap_and", "bitmap_or", "bitmap_xor", "bitmap_andnot"):
    sql = f"select bitmap_to_list({op}(bitmap_from_list(?), bitmap_from_list(?)))"
    assert old.execute(sql, (la, lb)).fetchone()[0] == new.execute(sql, (la, lb)).fetchone()[0], op
    times = []
    for con in (old, new):
        cur = con.cursor()
        cur.execute(sql, (la, lb)).fetchone()
        t0 = time.perf_counter()
        for _ in range(300):
            cur.execute(sql, (la, lb)).fetchone()
        times.append(time.perf_counter() - t0)
    print(f"{op:16} old {times[0]*1000:8.2f} ms  new {times[1]*1000:8.2f} ms  ratio {times[0]/times[1]:5.2f}x")
