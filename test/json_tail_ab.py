"""A/B: prefix-XOR string skipping vs the previous build, on escape-heavy JSON."""
import json
import random
import sqlite3
import statistics
import time

OLD = r"C:\Users\Administrator\AppData\Local\Temp\opencode\baseline_json.dll"
NEW = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"

rng = random.Random(5)
# Strings dominated by escapes: quotes, backslashes, tabs, newlines.
escaped = ''.join(rng.choice(['\\"', '\\\\', '\\n', '\\t']) for _ in range(140))
doc = {"payload": [escaped for _ in range(60)], "deep": {"v": 7}}
text = json.dumps(doc)
print("document bytes:", len(text), "escape sequences per string:", escaped.count("\\"))


def connect(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    con.enable_load_extension(False)
    return con


a, b = connect(OLD), connect(NEW)
SQL = "select json_get(?, 'deep.v')"
for con in (a, b):
    assert con.execute(SQL, (text,)).fetchone()[0] == "7", "outputs differ!"

N = 2000
ratios = []
for _ in range(9):
    times = []
    for con in (a, b):
        cur = con.cursor()
        cur.execute(SQL, (text,)).fetchone()
        t0 = time.perf_counter()
        for _ in range(N):
            cur.execute(SQL, (text,)).fetchone()
        times.append(time.perf_counter() - t0)
    ratios.append(times[0] / times[1])
med = statistics.median(ratios)
print(f"ratio old/new median: {med:.3f}x  (min {min(ratios):.3f}, max {max(ratios):.3f})")
print("VERDICT:", "KEEP (>=1.3x)" if med >= 1.3 else "REVERT (<1.3x)")
