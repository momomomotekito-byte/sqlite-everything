"""Compare the sqlean text functions in this extension against sqlean.dll.

Usage:
    python test/sqlean_text.py [path\\to\\sqlite_everything.dll]

Both libraries are loaded into separate in-memory connections and every
case is executed on both. Results (value and type, or error message) must
match exactly; the script prints PASS/FAIL per function and a final tally.
"""
import math
import os
import random
import sqlite3
import struct
import sys

SQLEAN_DLL = os.environ.get(
    "SQLEAN_DLL",
    r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlean\sqlean.dll",
)


def connect(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    return con


def run(con, sql, params):
    try:
        row = con.execute(sql, params).fetchone()
        return ("ok", row[0] if row else None)
    except sqlite3.Error as exc:
        return ("err", type(exc).__name__, str(exc))


def same(a, b):
    if a[0] != b[0]:
        return False
    if a[0] == "err":
        return a[1:] == b[1:]
    x, y = a[1], b[1]
    if isinstance(x, float) and isinstance(y, float) and math.isnan(x) and math.isnan(y):
        return True
    return type(x) is type(y) and x == y


def show(value):
    text = repr(value)
    return text if len(text) <= 80 else text[:77] + "..."


# Argument values of every SQLite storage class.
TEXTS = [
    None,
    "",
    " ",
    "  hi  ",
    "abc",
    "abcdef",
    "aaa",
    "xyx",
    "あいうえ",
    "ああxあ",
    "\x00",
    "a\x00b",
    "a\x00a",
    "123",
    0,
    1,
    -5,
    123,
    9223372036854775807,
    -9223372036854775808,
    1.5,
    2.0,
    -0.0,
    1.0 / 3.0,
    1e-5,
    1e300,
    5e-324,
    float("inf"),
    float("-inf"),
    float("nan"),
    b"abc",
    b"\x01\x02",
]

# Length arguments: integers, integer-affinity text, and invalid values.
NS = [
    None,
    0,
    1,
    2,
    3,
    -1,
    -2,
    -3,
    -10,
    10,
    2.0,
    2.5,
    -0.5,
    "2",
    " 2 ",
    "+2",
    "-0",
    "0002",
    "2x",
    "2.5",
    "2e2",
    "",
    "  ",
    "9223372036854775808",
    9223372036854775807,
    -9223372036854775808,
    b"2",
    True,
    False,
]

CHARS = ["", " ", "a", "ab", "aab", "あ", "\x00", "a\x00", "xy"]
FILLS = ["", " ", "x", "xy", "あ", "\x00", "あい"]

# Random doubles, including subnormals and extreme exponents.
rng = random.Random(20261222)
for _ in range(500):
    TEXTS.append(struct.unpack("<d", struct.pack("<Q", rng.getrandbits(64)))[0])
for exp in (-323, -308, -100, -4, -1, 0, 1, 14, 15, 16, 100, 307, 308):
    for mant in (1.0, 1.5, 9.999999999999999):
        try:
            TEXTS.append(mant * (10.0 ** exp))
        except OverflowError:
            pass

cases = []


def add(sql, *params):
    cases.append((sql, params))


for t in TEXTS:
    add("select btrim(?)", t)
    add("select bit_length(?)", t)
    add("select left(?, ?)", t, 3)
    add("select lpad(?, ?)", t, 5)
    add("select rpad(?, ?)", t, 5)

for t in TEXTS:
    for c in CHARS:
        add("select btrim(?, ?)", t, c)
    for f in FILLS:
        add("select lpad(?, ?, ?)", t, 5, f)
        add("select rpad(?, ?, ?)", t, 5, f)

for t in TEXTS:
    for n in NS:
        add("select left(?, ?)", t, n)
        add("select right(?, ?)", t, n)
        # A huge positive length would make sqlean allocate ~2^63 bytes.
        if n != 9223372036854775807:
            add("select lpad(?, ?)", t, n)
            add("select rpad(?, ?)", t, n)

# Avoid huge allocations: an empty fill never pads.
for t in TEXTS:
    for n in (9223372036854775807, -9223372036854775808):
        add("select lpad(?, ?, '')", t, n)
        add("select rpad(?, ?, '')", t, n)

PAIRS = [("abc", "bc"), ("abc", ""), ("", ""), ("", "a"), ("あいう", "い"),
         ("a\x00b", "\x00"), ("a\x00b", "b"), ("aaa", "aa"), ("abc", "abcd"),
         (123, 2), (1.5, ".5"), (b"ab", "a")]
for h, n in PAIRS:
    add("select strpos(?, ?)", h, n)
    add("select starts_with(?, ?)", h, n)

TRIPLES = [("abc", "ac", "xy"), ("abc", "aa", "XY"), ("abc", "a", ""),
           ("abc", "", "x"), ("abc", "abc", "x"), ("あいうあ", "あい", "XY"),
           ("a\x00b", "\x00", ""), ("a\x00b", "a\x00", "XY"),
           ("abc", "a", "\x00"), ("abc", "a", "xyz")]
for t, f, to in TRIPLES:
    add("select translate(?, ?, ?)", t, f, to)

# Arity errors must match too.
for sql in (
    "select btrim()",
    "select btrim('a', 'b', 'c')",
    "select left('a')",
    "select left('a', 1, 2)",
    "select right('a')",
    "select lpad('a')",
    "select lpad('a', 2, 'x', 'y')",
    "select rpad('a')",
    "select strpos('a')",
    "select starts_with('a')",
    "select translate('a', 'b')",
    "select bit_length()",
    "select bit_length('a', 'b')",
):
    add(sql)


def main():
    if len(sys.argv) > 2:
        raise SystemExit("usage: python test/sqlean_text.py [dll]")
    dll = sys.argv[1] if len(sys.argv) > 1 else None
    if not dll or not os.path.exists(dll):
        raise SystemExit(f"extension DLL not found: {dll}")
    if not os.path.exists(SQLEAN_DLL):
        raise SystemExit(f"sqlean oracle not found: {SQLEAN_DLL}")

    oracle = connect(SQLEAN_DLL)
    local = connect(dll)

    mismatches = []
    for sql, params in cases:
        expected = run(oracle, sql, params)
        actual = run(local, sql, params)
        if not same(expected, actual):
            mismatches.append((sql, params, expected, actual))

    total = len(cases)
    matched = total - len(mismatches)
    for sql, params, expected, actual in mismatches[:60]:
        print(f"MISMATCH {sql}  params={show(params)}")
        print(f"  sqlean: {show(expected)}")
        print(f"  local : {show(actual)}")
    if len(mismatches) > 60:
        print(f"... and {len(mismatches) - 60} more mismatches")

    print()
    print(f"ケース総数: {total}")
    print(f"一致: {matched}")
    print(f"不一致: {len(mismatches)}")
    print("PASS" if not mismatches else "FAIL")
    return 0 if not mismatches else 1


if __name__ == "__main__":
    sys.exit(main())
