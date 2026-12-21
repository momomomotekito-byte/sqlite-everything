"""How much of json_get is per-byte structural scanning? Compare compact vs pretty."""
import json
import sqlite3
import statistics
import sys
import time

DLL = sys.argv[1] if len(sys.argv) > 1 else r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

doc = {"items": [{"id": i, "name": f"name-{i}", "tags": ["a", "b"], "ok": i % 2 == 0} for i in range(300)]}
compact = json.dumps(doc, separators=(",", ":"))
pretty = json.dumps(doc, indent=4)
print("compact bytes:", len(compact), " pretty bytes:", len(pretty))


def bench(sql, arg, n=300):
    cur = con.cursor()
    cur.execute(sql, (arg,)).fetchone()
    times = []
    for _ in range(5):
        t0 = time.perf_counter()
        for _ in range(n):
            cur.execute(sql, (arg,)).fetchone()
        times.append(time.perf_counter() - t0)
    return statistics.median(times) / n * 1e6  # us


for sql in ("select json_get(?, 'items.299.id')", "select json_valid_or_null(?) is not null"):
    c = bench(sql, compact)
    p = bench(sql, pretty)
    print(f"{sql[:40]:42} compact {c:7.2f} us  pretty {p:7.2f} us  pretty/compact {p/c:5.2f}")
    assert con.execute(sql, (pretty,)).fetchone()[0] is not None, "pretty document must still parse"
    assert con.execute(sql, (compact,)).fetchone()[0] is not None, "compact document must still parse"
