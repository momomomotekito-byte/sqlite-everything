import json
import random
import sqlite3

NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"

rng = random.Random(5)
escaped = "".join(rng.choice(['\\"', "\\\\", "\\n", "\\t", "ab"]) for _ in range(140))
doc = json.dumps({"payload": [escaped for _ in range(60)], "deep": {"v": 7}})


def q(path, fn):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    try:
        return con.execute(f"select {fn}(?)", (doc,)).fetchone()[0]
    except Exception as e:  # noqa: BLE001
        return f"ERR {e}"


for fn in ["json_valid_or_null", "json_format"]:
    print(fn, "new:", "NULL" if q(NEW, fn) is None else "OK", " old:", "NULL" if q(OLD, fn) is None else "OK")

# Shrink: how many repeated strings until it breaks?
for count in (1, 2, 3, 5, 8, 13, 21, 34, 55, 60):
    d = json.dumps({"payload": [escaped for _ in range(count)], "deep": {"v": 7}})
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(NEW)
    con.enable_load_extension(False)
    valid = con.execute("select json_valid_or_null(?) is not null", (d,)).fetchone()[0]
    print(f"count={count:3d} bytes={len(d):6d} valid={valid}")
