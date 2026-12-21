"""Fuzz smoke test: throw adversarial inputs at every registered function.

A crash inside the extension aborts the process (FFI boundary), so this script
exits nonzero if anything panics. Seeded and reproducible.

Usage: python test/fuzz_smoke.py <path-to-extension>
"""
import os
import random
import sqlite3
import sys

LIB = sys.argv[1] if len(sys.argv) > 1 else os.path.join("target", "debug", "sqlite_everything.dll")
HOST = set(r[0] for r in sqlite3.connect(":memory:").execute("select name from pragma_function_list"))

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(LIB)
con.enable_load_extension(False)

names = [r[0] for r in con.execute("select distinct name from pragma_function_list")
         if r[0] not in HOST and not r[0].startswith("sqlite_")]

# Adversarial inputs: empty, unicode, huge, malformed, numeric, negative...
inputs = [
    "", " ", "a", "0", "-1", "1e309", "NaN", "null", "[]", "{}", "{{{{",
    "a,b,c", "1,2,3", "\\", "'", '"', "\u0000", "日本語テキスト", "🙂🙃",
    "x" * 1000, "1" * 300, "%s", "%%", "--", "/* */", "<a>", "a@b", "http://",
    "123e4567-e89b-12d3-a456-426614174000", "+09:00", "2024-02-29",
    "* * * * *", "1.2.3", ">=1.0.0", "+1", "-0.0", "0x10",
]

rng = random.Random(1234)
calls = 0
for name in names:
    for _ in range(12):
        nargs = rng.choice([0, 1, 1, 2, 2, 3])
        args = [rng.choice(inputs) for _ in range(nargs)]
        placeholders = ", ".join("?" * len(args))
        sql = f"select {name}({placeholders})"
        try:
            con.execute(sql, args).fetchone()
        except sqlite3.Error:
            pass
        calls += 1

print(f"fuzz smoke: {len(names)} functions, {calls} calls, no crash")
