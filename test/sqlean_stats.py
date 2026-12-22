"""sqlean_stats の互換性テスト.

sqlean.dll (オラクル) と本プロジェクトの sqlite_everything.dll を別々の
インメモリ DB にロードし、同じ入力列に対して 9 個の集約関数を実行して
結果を比較する.

使い方:
    python test\\sqlean_stats.py <sqlite_everything.dll のパス> [sqlean.dll のパス]
"""

import math
import os
import random
import sqlite3
import sys

FUNCS = [
    "percentile_25",
    "percentile_75",
    "percentile_90",
    "percentile_95",
    "percentile_99",
    "stddev_pop",
    "stddev_samp",
    "var_pop",
    "var_samp",
]

DEFAULT_ORACLE = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlean\sqlean.dll"


def connect(dll_path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll_path)
    con.enable_load_extension(False)
    con.execute("CREATE TABLE t(x)")
    return con


def aggregate(con, func, values):
    con.execute("DELETE FROM t")
    con.executemany("INSERT INTO t VALUES (?)", [(v,) for v in values])
    row = con.execute(f"SELECT {func}(x) FROM t").fetchone()
    return row[0]


def same(a, b):
    """厳密一致. NULL 同士は一致. 符号付きゼロと NaN も区別する."""
    if a is None or b is None:
        return a is None and b is None
    if isinstance(a, float) and isinstance(b, float):
        if math.isnan(a) and math.isnan(b):
            return True
        # ビット単位で比較 (0.0 と -0.0 を区別).
        return struct_pack(a) == struct_pack(b)
    return a == b


def struct_pack(x):
    import struct

    return struct.pack("<d", x)


def make_columns():
    rng = random.Random(20261222)
    cols = {}

    cols["empty"] = []
    cols["one"] = [5.0]
    cols["one_neg"] = [-5.0]
    cols["one_null"] = [None]
    cols["only_nulls"] = [None] * 7
    cols["two"] = [1.0, 3.0]
    cols["same"] = [7.0] * 5
    cols["four"] = [1.0, 2.0, 3.0, 4.0]
    cols["five"] = [1.0, 2.0, 3.0, 4.0, 5.0]
    cols["0..10"] = list(range(11))
    cols["0..1000"] = list(range(1001))
    cols["with_null"] = [1.0, None, 3.0, None, 5.0]
    cols["null_edges"] = [None, 1.0, 2.0, None, 4.0, None]
    cols["negatives"] = [-10.0, -5.0, 0.0, 5.0, 10.0]
    cols["neg_mixed"] = [-3.5, -100.0, -0.25, -7.0]
    cols["fractions"] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]
    cols["tiny"] = [1e-10, 2e-10, 3e-10, 4e-10]
    cols["huge_offset"] = [1e9 + 1, 1e9 + 2, 1e9 + 3]
    cols["huge_offset2"] = [1e9 + 0.1, 1e9 + 0.2, 1e9 + 0.3]
    cols["large"] = [1e15, 1e15 + 1, 1e15 + 2]
    cols["extreme"] = [1e308, -1e308]
    cols["extreme3"] = [1.7e308, -1.7e308, 1e308]
    cols["inf"] = [1.0, float("inf"), 3.0]
    cols["ninf"] = [1.0, float("-inf"), 3.0]
    cols["both_inf"] = [float("-inf"), 1.0, float("inf")]
    cols["inf_inf"] = [float("inf"), float("inf")]
    cols["ninf_inf"] = [float("-inf"), float("inf")]
    cols["mixed_sign_zero"] = [0.0, -0.0, 0.0, -0.0]
    cols["ints"] = [1, 2, 3, 4, 5]
    cols["big_ints"] = [9007199254740993, 9007199254740992, 0]
    cols["numeric_text"] = ["12", "3.5", " 7 ", "-2"]
    cols["bad_text"] = ["abc", "12abc", ""]
    cols["mixed_types"] = [1, "2", 3.5, None, "x", 4]

    for size in (1, 2, 3, 7, 10, 33, 100, 999, 1000):
        cols[f"rand{size}"] = [rng.uniform(-1000, 1000) for _ in range(size)]
    cols["rand_norm1000"] = [rng.gauss(0, 1) for _ in range(1000)]
    cols["rand_with_null"] = [
        None if rng.random() < 0.3 else rng.uniform(-100, 100) for _ in range(500)
    ]
    return cols


def main():
    if len(sys.argv) < 2:
        print("usage: python sqlean_stats.py <sqlite_everything.dll> [sqlean.dll]")
        return 2
    mine_dll = sys.argv[1]
    oracle_dll = sys.argv[2] if len(sys.argv) > 2 else DEFAULT_ORACLE
    for p in (mine_dll, oracle_dll):
        if not os.path.exists(p):
            print(f"見つかりません: {p}")
            return 2

    mine = connect(mine_dll)
    oracle = connect(oracle_dll)
    columns = make_columns()

    total = 0
    passed = 0
    failures = []
    for col_name, values in columns.items():
        for func in FUNCS:
            total += 1
            want = aggregate(oracle, func, values)
            got = aggregate(mine, func, values)
            if same(got, want):
                passed += 1
            else:
                failures.append((col_name, func, values, want, got))

    for col_name, func, values, want, got in failures:
        preview = values if len(values) <= 8 else values[:8] + ["..."]
        print(f"FAIL {col_name} {func}: oracle={want!r} mine={got!r} input={preview}")

    print()
    print(f"一致: {passed} / {total}   不一致: {total - passed}")
    print("PASS" if not failures else "FAIL")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
