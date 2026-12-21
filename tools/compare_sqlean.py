"""Compare every function of this extension with sqlean (same machine).

For each side it lists the registered custom functions, then checks the
functions that exist on both sides with the same argument count by feeding
sample inputs and comparing the results.

Usage:
  python compare_sqlean.py <sqlite_everything.dll> <sqlean.dll>
"""
import itertools
import sqlite3
import sys

OURS, SQLEAN = sys.argv[1], sys.argv[2]


def open_with(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    return con


plain = sqlite3.connect(":memory:")
builtins = {r[0] for r in plain.execute("select name from pragma_function_list")}
plain.close()


def custom(con):
    rows = con.execute("select name, narg from pragma_function_list").fetchall()
    return {(name, narg) for name, narg in rows if name not in builtins}


ours, sqlean = open_with(OURS), open_with(SQLEAN)
ours_set, sqlean_set = custom(ours), custom(sqlean)
ours_names = {name for name, _ in ours_set}
sqlean_names = {name for name, _ in sqlean_set}

print(f"ours: {len(ours_names)} names, sqlean: {len(sqlean_names)} names")
only_sqlean = sorted(sqlean_names - ours_names)
only_ours = sorted(ours_names - sqlean_names)
common = sorted(ours_names & sqlean_names)
print(f"common: {len(common)}  only sqlean: {len(only_sqlean)}  only ours: {len(only_ours)}")
print("only sqlean:", ", ".join(only_sqlean[:40]))
print("only ours (first 40):", ", ".join(only_ours[:40]))

POOL = [
    "abc", "Hello, World!", "日本語 テスト", "", "a,b,c", "  x  ", "123", "-1.5",
    "2024-01-15", "kitten", "sitting", "0.1", "10", "a-b", None, 0, 7, -3, 2.5,
]
import random

rng = random.Random(1)
diffs = []
compared = 0
for name in common:
    for narg in sorted({n for nm, n in ours_set if nm == name} & {n for nm, n in sqlean_set if nm == name}):
        if narg < 0 or narg > 3:
            continue
        for _ in range(12):
            args = tuple(rng.choice(POOL) for _ in range(narg))
            placeholders = ", ".join("?" * narg)
            sql = f"select {name}({placeholders})"
            try:
                a = ours.execute(sql, args).fetchone()
            except sqlite3.Error as exc:
                a = ("ERROR", type(exc).__name__)
            try:
                b = sqlean.execute(sql, args).fetchone()
            except sqlite3.Error as exc:
                b = ("ERROR", type(exc).__name__)
            compared += 1
            same = a == b
            if not same and isinstance(a, tuple) and isinstance(b, tuple) and len(a) == len(b) == 1:
                x, y = a[0], b[0]
                if isinstance(x, float) and isinstance(y, float) and abs(x - y) < 1e-6:
                    same = True
            if not same:
                diffs.append((name, args, a, b))

print(f"behaviour checks: {compared}  differences: {len(diffs)}")
from collections import Counter

by_name = Counter(name for name, *_ in diffs)
print("names with differing results:", dict(by_name.most_common(25)))
for name, args, a, b in diffs[:20]:
    print(f"  {name}{args}: ours={a!r} sqlean={b!r}")
