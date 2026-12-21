import json
import random
import sqlite3

NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(NEW)
con.enable_load_extension(False)

rng = random.Random(5)
parts = [rng.choice(['\\"', "\\\\", "\\n", "\\t", "ab"]) for _ in range(140)]
escaped = "".join(parts)


def ok(doc):
    return con.execute("select json_valid_or_null(?) is not null", (doc,)).fetchone()[0] == 1


def pyok(doc):
    try:
        json.loads(doc)
        return True
    except Exception:  # noqa: BLE001
        return False


print("one string fails:", pyok('{"a":"' + escaped + '"}') and not ok('{"a":"' + escaped + '"}'))
lo, hi = 1, len(escaped)
while lo < hi:
    mid = (lo + hi) // 2
    doc = '{"a":"' + escaped[:mid] + '"}'
    if pyok(doc) and not ok(doc):
        hi = mid
    else:
        lo = mid + 1
doc = '{"a":"' + escaped[:lo] + '"}'
print("minimal failing length:", lo, "python valid:", pyok(doc), "ext valid:", ok(doc))
print("prefix repr:", repr(escaped[:lo]))
print("doc byte len:", len(doc))
