import random
import sqlite3
import time

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

rng = random.Random(9)
sparse = sorted(rng.sample(range(1_000_000), 100))
dense = list(range(0, 100_000, 2))
ls, ld = ",".join(map(str, sparse)), ",".join(map(str, dense))


def connect(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    return con


old, new = connect(OLD), connect(NEW)
for label, data in (("sparse 100 bits / 1M", ls), ("dense 50k bits / 100k", ld)):
    so = len(old.execute("select bitmap_from_list(?)", (data,)).fetchone()[0])
    sn = len(new.execute("select bitmap_from_list(?)", (data,)).fetchone()[0])
    sql = "select bitmap_popcount(bitmap_and(bitmap_from_list(?), bitmap_from_list(?)))"
    assert old.execute(sql, (data, data)).fetchone()[0] == new.execute(sql, (data, data)).fetchone()[0]
    times = []
    for con in (old, new):
        cur = con.cursor()
        cur.execute(sql, (data, data)).fetchone()
        t0 = time.perf_counter()
        for _ in range(200):
            cur.execute(sql, (data, data)).fetchone()
        times.append(time.perf_counter() - t0)
    print(
        f"{label:22} bytes old={so:8d} new={sn:8d} ({so/max(sn,1):5.1f}x smaller)  "
        f"op old={times[0]*5:6.2f} ms new={times[1]*5:6.2f} ms ({times[0]/times[1]:5.2f}x)"
    )
