"""sqlean_hash の互換性テスト.

sqlean.dll (オラクル) と本プロジェクトの sqlite_everything.dll を別々の
インメモリ DB にロードし、xxHash 系のスカラー関数 4 個と集約関数 4 個を
同じ入力に対して実行して結果 (値と型) を比較する.

使い方:
    python test\\sqlean_hash.py <sqlite_everything.dll のパス> [sqlean.dll のパス]
"""

import os
import random
import sqlite3
import sys

SCALARS = ["xxh32", "xxh64", "xxh3_64", "xxh3_128"]
AGGREGATES = ["xxh32_agg", "xxh64_agg", "xxh3_64_agg", "xxh3_128_agg"]

DEFAULT_ORACLE = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlean\sqlean.dll"


def connect(dll_path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll_path)
    con.enable_load_extension(False)
    con.execute("CREATE TABLE t(x)")
    return con


def scalar(con, func, value):
    """スカラー関数 1 回. 例外は (型名, メッセージ) のタプルで返す."""
    try:
        return con.execute(f"SELECT {func}(?)", (value,)).fetchone()[0]
    except sqlite3.Error as exc:
        return ("ERROR", type(exc).__name__, str(exc))


def aggregate(con, func, values):
    con.execute("DELETE FROM t")
    con.executemany("INSERT INTO t VALUES (?)", [(v,) for v in values])
    try:
        return con.execute(f"SELECT {func}(x) FROM t").fetchone()[0]
    except sqlite3.Error as exc:
        return ("ERROR", type(exc).__name__, str(exc))


def same(a, b):
    """厳密一致. None 同士は一致, bytes は型も含めて完全一致."""
    if isinstance(a, tuple) or isinstance(b, tuple):
        return a == b
    if a is None or b is None:
        return a is None and b is None
    return type(a) is type(b) and a == b


def make_values():
    rng = random.Random(20261223)
    values = [
        None,
        "",
        "a",
        "abc",
        "hello",
        "The quick brown fox jumps over the lazy dog",
        "日本語テキスト",
        "a\u0000b",
        "x" * 1000,
        b"",
        b"\x00",
        b"abc",
        b"\x00\xff\x01\x02",
        bytes(range(256)),
        0,
        1,
        -1,
        123,
        -9223372036854775808,
        9223372036854775807,
        9007199254740993,
        0.0,
        -0.0,
        0.1,
        3.5,
        -1.5,
        1.0,
        1e-5,
        1e-4,
        123456789012345.0,
        1234567890123456.0,
        1.2345678901234567,
        1e100,
        1e300,
        5e-324,
        1.7976931348623157e308,
        float("inf"),
        float("-inf"),
        float("nan"),
    ]
    # ブロック境界付近の長さのテキスト.
    for size in (3, 4, 8, 15, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 240, 241, 1024):
        values.append("".join(rng.choice("abc日本語") for _ in range(size)))
        values.append(bytes(rng.randrange(256) for _ in range(size)))
    # ランダムな浮動小数.
    for _ in range(40):
        values.append(rng.uniform(-1e6, 1e6))
    return values


def make_columns():
    rng = random.Random(20261224)
    columns = {
        "empty": [],
        "one": ["abc"],
        "only_nulls": [None] * 5,
        "with_null": ["a", None, "c", None],
        "mixed": [b"ab", "cd", 12, 3.5, None, "日本語"],
        "ints": [0, 1, 2, 3, 4, 5],
        "floats": [0.1, 1.5, -2.25, 1e300, 1e-300],
        "blobs": [b"\x00\x01", b"\xff", b""],
        "long": ["x" * 500, "y" * 500, "z" * 500],
    }
    for size in (2, 3, 7, 33, 130):
        columns[f"rand_text{size}"] = [
            "".join(rng.choice("ab日本") for _ in range(rng.randrange(20)))
            for _ in range(size)
        ]
    return columns


def main():
    if len(sys.argv) < 2:
        print("usage: python sqlean_hash.py <sqlite_everything.dll> [sqlean.dll]")
        return 2
    mine_dll = sys.argv[1]
    oracle_dll = sys.argv[2] if len(sys.argv) > 2 else DEFAULT_ORACLE
    for path in (mine_dll, oracle_dll):
        if not os.path.exists(path):
            print(f"見つかりません: {path}")
            return 2

    mine = connect(mine_dll)
    oracle = connect(oracle_dll)

    total = 0
    passed = 0
    failures = []

    # スカラー関数.
    for value in make_values():
        for func in SCALARS:
            total += 1
            want = scalar(oracle, func, value)
            got = scalar(mine, func, value)
            if same(got, want):
                passed += 1
            else:
                failures.append((f"scalar {func}", value, want, got))

    # 集約関数.
    for col_name, values in make_columns().items():
        for func in AGGREGATES:
            total += 1
            want = aggregate(oracle, func, values)
            got = aggregate(mine, func, values)
            if same(got, want):
                passed += 1
            else:
                failures.append((f"agg {func}", col_name, want, got))

    for label, value, want, got in failures:
        print(f"FAIL {label}: oracle={want!r} mine={got!r} input={value!r}")

    print()
    print(f"一致: {passed} / {total}   不一致: {total - passed}")
    print("PASS" if not failures else "FAIL")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
