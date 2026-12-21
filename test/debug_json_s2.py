import json
import random
import sqlite3

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

rng = random.Random(5)
escaped = "".join(rng.choice(['\\"', "\\\\", "\\n", "\\t", "ab"]) for _ in range(140))
doc = {"payload": [escaped for _ in range(60)], "deep": {"v": 7}}
text = json.dumps(doc)


def q(path, fn="json_get", ptr="deep.v"):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    try:
        return con.execute(f"select {fn}(?, ?)", (text, ptr)).fetchone()[0]
    except Exception as e:  # noqa: BLE001
        return f"ERROR: {e}"


print("old json_get:", q(OLD))
print("new json_get:", q(NEW))
for fn in ["json_has", "json_type_of", "json_format", "json_valid_or_null"]:
    print(fn, "->", q(NEW, fn))
print("python agrees doc parses:", json.loads(text) == doc)
