"""Head-to-head benchmark: sqlite-everything vs sqlean, same machine/process."""
import math
import sqlite3
import time

OURS = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
SQLEAN = r"C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\sqlean\sqlean.dll"


def connect(lib):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(lib)
    con.enable_load_extension(False)
    return con


a = connect(OURS)
b = connect(SQLEAN)

TEXT = "The quick brown fox jumps over the lazy dog 0123456789 " * 8
WORD1, WORD2 = "kitten", "sitting"
JSON_DOC = '{"a":{"b":[1,2,3],"c":"x"},"d":true}'

# aggregate data
for con in (a, b):
    con.execute("create table t(x real)")
    con.executemany("insert into t values (?)",
                    [((i * 2654435761) % 100000 / 7.0,) for i in range(10000)])

# (label, sql, params, iterations)
CASES = [
    ("sha256", "select sha256(?)", (TEXT,), 5000),
    ("md5", "select md5(?)", (TEXT,), 5000),
    ("sha1", "select sha1(?)", (TEXT,), 5000),
    ("blake3", "select blake3(?)", (TEXT,), 5000),
    ("base64 enc", "select base64_encode(?)", (TEXT,), 5000),
    ("base64 dec", "select base64_decode(?)", ("aGVsbG8gd29ybGQ=",), 5000),
    ("levenshtein", "select levenshtein(?, ?)", (WORD1, WORD2), 5000),
    ("soundex", "select soundex(?)", ("Robert",), 5000),
    ("caverphone", "select caverphone(?)", ("Stevenson",), 5000),
    ("split_part", "select split_part(?, ',', 2)", ("a,b,c,d",), 5000),
    ("reverse", "select reverse(?)", (TEXT,), 5000),
    ("repeat", "select repeat('ab', ?)", (3,), 5000),
    ("regexp", "select regexp(?, ?)", ("\\d+", TEXT), 2000),
    ("json pretty", "select json_format(?)", (JSON_DOC,), 5000),
    ("uuid4", "select uuid4()", (), 5000),
    ("median (10k rows)", "select median(x) from t", (), 200),
    ("percentile (10k rows)", "select percentile(x, 90) from t", (), 200),
    ("stddev (10k rows)", "select stddev(x) from t", (), 200),
]

# sqlean-specific names where they differ
SQLEAN_SQL = {
    "base64 enc": "select crypto_encode(?, 'base64')",
    "base64 dec": "select crypto_decode(?, 'base64')",
    "json pretty": "select json_pretty(?)",
}


def bench(con, sql, params, n):
    cur = con.cursor()
    cur.execute(sql, params).fetchone()  # warmup
    t0 = time.perf_counter()
    for _ in range(n):
        cur.execute(sql, params).fetchone()
    return n / (time.perf_counter() - t0)


print(f"{'case':22} {'ours':>12} {'sqlean':>12} {'ratio':>7}")
for label, sql, params, n in CASES:
    sq_sql = SQLEAN_SQL.get(label, sql)
    try:
        o = bench(a, sql, params, n)
    except sqlite3.Error as e:
        print(f"{label:22} ours ERROR: {e}")
        continue
    try:
        s = bench(b, sq_sql, params, n)
    except sqlite3.Error as e:
        print(f"{label:22} {o:12,.0f} sqlean ERROR: {e}")
        continue
    print(f"{label:22} {o:12,.0f} {s:12,.0f} {o / s:7.2f}x")
