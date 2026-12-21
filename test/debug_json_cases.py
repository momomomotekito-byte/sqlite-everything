import json
import sqlite3

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

cases = [
    '{"a":"b\\"c"}',
    '{"a":"b\\\\c"}',
    '{"a":"b\\\\\\"c"}',
    '{"a":"\\u0041"}',
    '{"a":"\\n"}',
    '{"a":"plain"}',
    '{"a":"' + "x" * 30 + '\\"y"}',
    '{"a":"' + "x" * 31 + '\\"y"}',
    '{"a":"' + "x" * 32 + '\\"y"}',
    '{"a":"' + "x" * 33 + '\\"y"}',
    '{"a":"' + "x" * 60 + '\\\\y"}',
    '{"a":"' + "x" * 61 + '\\\\y"}',
    '{"a":"' + "x" * 62 + '\\\\y"}',
    '{"a":"' + "x" * 63 + '\\\\y"}',
]


def connect(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    return con


old, new = connect(OLD), connect(NEW)
for c in cases:
    expect = True
    try:
        json.loads(c)
    except Exception:  # noqa: BLE001
        expect = False
    o = old.execute("select json_valid_or_null(?) is not null", (c,)).fetchone()[0]
    n = new.execute("select json_valid_or_null(?) is not null", (c,)).fetchone()[0]
    flag = "" if o == n else "   <-- MISMATCH"
    print(f"len={len(c):3d} python={int(expect)} old={o} new={n}{flag}  {c[:45]}")
