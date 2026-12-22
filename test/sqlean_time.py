#!/usr/bin/env python3
"""sqlean_time 互換性テスト。

sqlean 0.30.0 の time 拡張 (オラクル) と本プロジェクトの DLL を別コネクションに
ロードし、now / age / date_add / date_part / make_date / make_timestamp /
to_timestamp を同じ引数で実行して結果 (型・値・エラー) を比較する。

使い方:
    python test/sqlean_time.py <本プロジェクトの DLL>
    python test/sqlean_time.py <本プロジェクトの DLL> <sqlean.dll>
"""
import sqlite3
import struct
import sys

SQLEAN_DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlean\sqlean.dll"


def connect(path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(path)
    return con


def run(con, expr):
    try:
        value = con.execute("select " + expr).fetchone()[0]
        return ("ok", value)
    except Exception as exc:  # noqa: BLE001 - compare the message
        return ("err", str(exc))


def same(a, b):
    if a[0] != b[0]:
        return False
    if a[0] == "err":
        return a[1] == b[1]
    va, vb = a[1], b[1]
    if type(va) is not type(vb):
        return False
    if isinstance(va, float):
        return struct.pack("<d", va) == struct.pack("<d", vb)
    return va == vb


def sql(x):
    if x is None:
        return "NULL"
    if isinstance(x, bool):
        return "1" if x else "0"
    if isinstance(x, (int, float)):
        return repr(x)
    return "'" + str(x).replace("'", "''") + "'"


def expressions():
    exprs = []

    # --- constructors -----------------------------------------------------
    dates = [
        (2023, 1, 15), (2023, 13, 1), (2023, 2, 30), (2023, 0, 1), (2023, 1, 0),
        (2023, -1, 5), (2024, 2, 29), (1900, 2, 29), (2000, 2, 29),
        (1969, 12, 31), (1970, 1, 1), (2038, 1, 19), (9999, 12, 31), (0, 1, 1),
        (-1, 1, 1), (-1, 12, 31),
        (2147483647, 1, 1), (2147483648, 1, 1),
        (-2147483648, 1, 1), (-2147483649, 1, 1),
        ("2023", "1", "15"), (2023, 1, "15"), (2023.0, 1, 15),
        ("2023.0", 1, 15), (" 2023 ", 1, 15), (1e3, 1, 15),
        (2023, 1, None), (None, 1, 1),
    ]
    for y, m, d in dates:
        exprs.append(f"make_date({sql(y)},{sql(m)},{sql(d)})")

    stamps = [
        (2023, 1, 15, 10, 20, 30), (2023, 1, 15, 10, 20, 0),
        (1969, 12, 31, 23, 59, 59), (1970, 1, 1, 0, 0, 0),
        (2023, 12, 31, 23, 59, 59), (2024, 2, 29, 23, 59, 59),
        (2023, 1, 15, 25, 61, 61), (2023, 1, 15, -1, -1, -1),
        (2023, 1, 15, 0, 0, 0), ("2023", "1", "15", "10", "20", "30"),
        (2023, 1, 15, 10, 20, None), (2023, 1, 15, 2147483648, 0, 0),
    ]
    for p in stamps:
        exprs.append("make_timestamp(" + ",".join(sql(v) for v in p) + ")")

    unix = [
        0, 1, -1, 1673778030, -1000000, 253402300799, -62135596800,
        9223372036854775807, -9223372036854775808, 1.5, 1e3,
        "123", "123.0", " 123 ", "123x", "abc", None, "",
        "+123", "00123", "9223372036854775808", "-9223372036854775808",
        "0x10", "1e3", "\t42\n",
    ]
    for v in unix:
        exprs.append(f"to_timestamp({sql(v)})")

    # --- date_part --------------------------------------------------------
    times = [
        "make_date(2023,1,15)",
        "make_date(1969,12,31)",
        "make_date(2000,2,29)",
        "make_date(0,1,1)",
        "make_date(-1,12,31)",
        "to_timestamp(0)",
        "to_timestamp(-1)",
        "to_timestamp(-1000000)",
        "make_timestamp(2023,12,31,23,59,59)",
        "make_timestamp(1900,1,1,0,0,0)",
        "make_timestamp(2100,3,1,12,0,0)",
        "to_timestamp(9223372036854775807)",
        "to_timestamp(-9223372036854775808)",
        "x'010000000E7791F70000000000'",  # 1970-01-01
        "x'020000000E7791F70000000000'",  # 不正バージョン
        "x'010000000E7791F7FFFFFFFF00'",  # 不正 nsec
        "x'0100'",                        # 短すぎる
        "x'010000000E7791F700000000'",      # 12 バイト
        "x'010000000E7791F7000000000000'",  # 14 バイト
        "'2023-01-15'",                    # テキスト
        "123",                             # 整数
        "NULL",
    ]
    fields = [
        "year", "years", "month", "months", "day", "days", "hour", "hours",
        "minute", "minutes", "second", "seconds", "milli", "milliseconds",
        "micro", "microseconds", "nano", "nanoseconds", "isoyear", "isoweek",
        "week", "isodow", "yearday", "doy", "dayofyear", "weekday", "dow",
        "dayofweek", "epoch", "quarter", "quarters", "century", "millennium",
        "decade", "bogus", "", "Year",
    ]
    for t in times:
        for f in fields:
            exprs.append(f"date_part({sql(f)}, {t})")

    # 数値や blob のフィールド名 (テキスト変換 / エラー)
    for f in ["1", "1.5", "1e20", "-2.25", "0.0001", "123456789012345.0",
              "0.1", "1e15", "1e-5", "1234567890123456.0", "-0.0"]:
        exprs.append(f"date_part({f}, to_timestamp(0))")
    exprs.append("date_part(1.0/3.0, to_timestamp(0))")
    exprs.append("date_part(-1.0/3.0, to_timestamp(0))")
    exprs.append("date_part(x'0102', to_timestamp(0))")
    exprs.append("date_part(x'0102', NULL)")
    exprs.append("date_part('year', NULL)")
    exprs.append("date_part(NULL, to_timestamp(0))")

    # --- age --------------------------------------------------------------
    pairs = [
        ("to_timestamp(0)", "to_timestamp(86400)"),
        ("to_timestamp(86400)", "to_timestamp(0)"),
        ("to_timestamp(123456789)", "to_timestamp(123456789)"),
        ("make_timestamp(2023,1,15,10,20,30)", "make_timestamp(2022,1,15,10,20,30)"),
        ("make_date(0,1,1)", "make_date(9999,12,31)"),
        ("to_timestamp(9223372036854775807)", "to_timestamp(-9223372036854775808)"),
        ("to_timestamp(-9223372036854775808)", "to_timestamp(9223372036854775807)"),
        ("to_timestamp(0)", "5"), ("5", "to_timestamp(0)"),
        ("to_timestamp(0)", "NULL"), ("NULL", "to_timestamp(0)"),
        ("'x'", "to_timestamp(0)"),
        ("x'010000000E7791F70000000000'", "x'010000000E7791F70000000001'"),
    ]
    for a, b in pairs:
        exprs.append(f"age({a}, {b})")

    # --- date_add ---------------------------------------------------------
    dur = [
        0, 1, -1, 86400000000000, -86400000000000, 1000000000,
        9223372036854775807, -9223372036854775808,
        "1000000000", " 1000000000 ", "1000000000.0", 1.5, "x", None,
    ]
    for d in dur:
        exprs.append(f"date_add(make_timestamp(2023,1,15,10,20,30), {sql(d)})")
    exprs.append("date_add(to_timestamp(0), 86400)")
    exprs.append("date_add(NULL, 1)")
    exprs.append("date_add('2023-01-15', 1)")
    exprs.append("date_add(x'0100', 1)")
    exprs.append("date_add(to_timestamp(0), x'01')")

    return exprs


def check_now(ours, oracle):
    """now() は時刻なので、型とフォーマット、±2 秒以内かで比較する。"""
    results = []
    for expr in ("typeof(now())", "length(now())"):
        a, b = run(ours, expr), run(oracle, expr)
        results.append((expr, a, b, same(a, b)))
    a = run(ours, "date_part('epoch', now())")
    b = run(oracle, "date_part('epoch', now())")
    ok = a[0] == b[0] == "ok" and abs(a[1] - b[1]) <= 2.0
    results.append(("date_part('epoch', now()) (差 <= 2s)", a, b, ok))
    return results


def main():
    if len(sys.argv) < 2:
        print("使い方: python test/sqlean_time.py <本プロジェクトの DLL> [sqlean.dll]")
        return 2
    ours = connect(sys.argv[1])
    oracle = connect(sys.argv[2] if len(sys.argv) > 2 else SQLEAN_DLL)

    matched = mismatched = 0
    failures = []
    for expr in expressions():
        a, b = run(ours, expr), run(oracle, expr)
        if same(a, b):
            matched += 1
        else:
            mismatched += 1
            failures.append((expr, a, b))

    now_matched = now_mismatched = 0
    for expr, a, b, ok in check_now(ours, oracle):
        if ok:
            now_matched += 1
        else:
            now_mismatched += 1
            failures.append((expr, a, b))

    for expr, a, b in failures:
        print(f"FAIL: {expr}")
        print(f"      ours   = {a!r}")
        print(f"      sqlean = {b!r}")

    total = matched + mismatched + now_matched + now_mismatched
    print()
    print(f"一致: {matched + now_matched} 件 / 不一致: {mismatched + now_mismatched} 件 (計 {total} 件)")
    print("PASS" if mismatched + now_mismatched == 0 else "FAIL")
    return 0 if mismatched + now_mismatched == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
