"""Micro-benchmark for sqlite-everything.

Usage: python tools/bench.py [path-to-extension]
"""
import os
import sqlite3
import sys
import time

LIB = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(LIB)
con.enable_load_extension(False)

TEXT = "The quick brown fox jumps over the lazy dog 0123456789 " * 4
CASES = [
    ("slugify", "select slugify(?)"),
    ("normalize_ws", "select normalize_ws(?)"),
    ("levenshtein", "select levenshtein(?, ?)"),
    ("regex_match", "select regex_match(?, '\\d+')"),
    ("regex_replace", "select regex_replace(?, '\\d', '#')"),
    ("sha256", "select sha256(?)"),
    ("md5", "select md5(?)"),
    ("json_get", "select json_get(?, 'a.b')"),
    ("dec_add", "select dec_add('0.1', '0.2', 4)"),
    ("time_bucket", "select time_bucket(3600, 1700000123)"),
    ("vec_cosine", "select vec_cosine('1,2,3,4', '4,3,2,1')"),
    ("base64_encode", "select base64_encode(?)"),
]

N = 5000
print(f"{'function':16} {'ops/sec':>12}")
for name, sql in CASES:
    args = (TEXT, TEXT) if sql.count("?") == 2 else ((TEXT,) if "?" in sql else ())
    cur = con.cursor()
    t0 = time.perf_counter()
    for _ in range(N):
        cur.execute(sql, args).fetchone()
    dt = time.perf_counter() - t0
    print(f"{name:16} {N / dt:12,.0f}")
