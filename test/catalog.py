#!/usr/bin/env python3
"""catalog モジュールのテスト.

使い方:
    python test/catalog.py <sqlite_everything.dll のパス>

``sqlite_functions`` 仮想テーブル、``sx_find``、``sx_count_functions`` が
DLL の独自関数（素の SQLite 組み込みを除いた差分）を正しく報告するかを
独立に計算した期待値と突き合わせる。
"""

import re
import sqlite3
import sys
import traceback

DLL = None
CON = None
BASE = None   # 素の接続に元からある関数名
NAMES = None  # 拡張が追加した関数名（base との差分）
RESULTS = []


def sql_like(value, pattern):
    """SQLite の LIKE（大文字小文字を区別しない ASCII）を Python で再現."""
    parts = []
    for ch in pattern:
        if ch == "%":
            parts.append(".*")
        elif ch == "_":
            parts.append(".")
        else:
            parts.append(re.escape(ch))
    return re.match("^" + "".join(parts) + "$", value, re.IGNORECASE | re.DOTALL) is not None


def boot(dll):
    global DLL, CON, BASE, NAMES
    DLL = dll
    plain = sqlite3.connect(":memory:")
    BASE = {row[0] for row in plain.execute("select name from pragma_function_list")}
    plain.close()

    CON = sqlite3.connect(":memory:")
    CON.enable_load_extension(True)
    CON.load_extension(DLL)
    CON.enable_load_extension(False)
    NAMES = {row[0] for row in CON.execute("select name from pragma_function_list")} - BASE


def table_names(pattern=None):
    if pattern is None:
        rows = CON.execute("select name from sqlite_functions")
    else:
        rows = CON.execute("select name from sqlite_functions(?)", (pattern,))
    return [row[0] for row in rows]


def check(name, fn):
    try:
        fn()
        RESULTS.append((name, True, ""))
    except Exception:  # noqa: BLE001 - 失敗内容をそのまま集める
        RESULTS.append((name, False, traceback.format_exc()))


def eq(actual, expected, what):
    if actual != expected:
        raise AssertionError(f"{what}: expected {expected!r}, got {actual!r}")


# ---------------------------------------------------------------------------
# テスト本体
# ---------------------------------------------------------------------------

def test_table_equals_extension_names():
    eq(set(table_names()), NAMES, "sqlite_functions の name 集合")


def test_row_count_matches():
    (count,) = CON.execute("select count(*) from sqlite_functions").fetchone()
    eq(count, len(NAMES), "行数")


def test_no_duplicate_names():
    (total, distinct) = CON.execute(
        "select count(*), count(distinct name) from sqlite_functions"
    ).fetchone()
    eq(total, distinct, "name の重複")


def test_count_function():
    (count,) = CON.execute("select sx_count_functions()").fetchone()
    eq(count, len(NAMES), "sx_count_functions()")


def test_like_filter():
    for pattern in ("sx_%", "json%", "%vtab%", "%_%"):
        expected = {n for n in NAMES if sql_like(n, pattern)}
        actual = table_names(pattern)
        eq(set(actual), expected, f"LIKE {pattern!r}")
        eq(actual, sorted(actual), f"LIKE {pattern!r} の並び順")


def test_like_via_where():
    pattern = "sx_%"
    expected = {n for n in NAMES if sql_like(n, pattern)}
    rows = CON.execute(
        "select name from sqlite_functions where pattern = ?", (pattern,)
    ).fetchall()
    eq({r[0] for r in rows}, expected, "where pattern = ...")


def test_find_separator():
    for pattern in ("sx_%", "json%", "zzz_no_such_function%"):
        expected = sorted(n for n in NAMES if sql_like(n, pattern))
        value = CON.execute("select sx_find(?)", (pattern,)).fetchone()[0]
        if not expected:
            eq(value, "", f"sx_find({pattern!r}) 空")
            continue
        eq(value.split("|"), expected, f"sx_find({pattern!r}) の '|' 区切り")
        if len(expected) > 1:
            if "|" not in value:
                raise AssertionError(f"sx_find({pattern!r}) に区切り '|' が無い")


def test_builtins_excluded():
    names = set(table_names())
    overlap = names & BASE
    eq(overlap, set(), "組み込み名との重複")
    for builtin in ("abs", "upper", "substr", "length", "coalesce", "printf"):
        if builtin in names:
            raise AssertionError(f"組み込み {builtin!r} が含まれている")


def test_empty_result():
    for pattern in ("zzz_no_such_function%", "no-match-at-all"):
        eq(table_names(pattern), [], f"{pattern!r} の行")
        (count,) = CON.execute(
            "select count(*) from sqlite_functions(?)", (pattern,)
        ).fetchone()
        eq(count, 0, f"{pattern!r} の件数")
    # 一致が無くてもスカラー関数は壊れない。
    eq(CON.execute("select sx_find('zzz_no_such_function%')").fetchone()[0], "", "空の sx_find")
    (count,) = CON.execute("select sx_count_functions()").fetchone()
    if count <= 0:
        raise AssertionError("sx_count_functions() が 0")


def test_columns():
    rows = CON.execute("select name, narg, type from sqlite_functions").fetchall()
    for name, narg, kind in rows:
        if not isinstance(name, str):
            raise AssertionError(f"name が文字列でない: {name!r}")
        if not isinstance(narg, int):
            raise AssertionError(f"narg が整数でない: {name}={narg!r}")
        if kind not in ("s", "a", "w"):
            raise AssertionError(f"type が想定外: {name}={kind!r}")


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    boot(sys.argv[1])

    check("テーブルの name 集合が独自関数と一致", test_table_equals_extension_names)
    check("行数が独自関数数と一致", test_row_count_matches)
    check("name に重複が無い", test_no_duplicate_names)
    check("sx_count_functions が件数と一致", test_count_function)
    check("pattern による LIKE フィルタ", test_like_filter)
    check("where pattern = ... でもフィルタ", test_like_via_where)
    check("sx_find は '|' 区切り", test_find_separator)
    check("組み込み関数を含まない", test_builtins_excluded)
    check("空の結果でも動作する", test_empty_result)
    check("列の型 (name/narg/type)", test_columns)

    passed = sum(1 for _, ok, _ in RESULTS if ok)
    for name, ok, detail in RESULTS:
        print(("PASS " if ok else "FAIL ") + name)
        if not ok:
            print(detail)
    print(f"\n{passed}/{len(RESULTS)} passed (独自関数 {len(NAMES)} 件)")
    return 0 if passed == len(RESULTS) else 1


if __name__ == "__main__":
    sys.exit(main())
