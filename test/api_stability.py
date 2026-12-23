#!/usr/bin/env python3
"""API 後方互換性の固定テスト.

使い方:
    python test/api_stability.py <sqlite_everything.dll のパス> [--update]

DLL を読み込み、``pragma_function_list`` から独自関数（素の SQLite 組み込みを
除いた差分）の (name, narg) を集めて ``test/api_baseline.json`` と比較する。

判定:
- ベースラインに無い関数（新規追加）: 許容。警告のみ表示。
- ベースラインにある関数が消えた: FAIL（後方互換の破壊）。
- 同じ name で narg が減った（ベースラインの narg が現存しない）: FAIL。
- narg が増えた: 許容。情報として表示。

``--update`` を付けると現在の DLL の内容でベースラインを書き直す。
"""

import json
import os
import sqlite3
import sys

BASELINE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "api_baseline.json")


def custom_functions(dll):
    """DLL が追加した関数を {name: sorted([narg, ...])} で返す."""
    plain = sqlite3.connect(":memory:")
    base = {row[0] for row in plain.execute("select name from pragma_function_list")}
    plain.close()

    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)

    found = {}
    for name, narg in con.execute("select name, narg from pragma_function_list"):
        if name in base:
            continue
        found.setdefault(name, set()).add(narg)
    con.close()
    return {name: sorted(nargs) for name, nargs in found.items()}


def load_baseline(path):
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
    # 旧形式（name -> int）も受け付ける。
    functions = {}
    for name, nargs in data["functions"].items():
        functions[name] = sorted(nargs) if isinstance(nargs, list) else [nargs]
    return functions


def save_baseline(path, functions):
    data = {
        "description": "sqlite-everything の公開 SQL 関数と引数数のベースライン",
        "functions": dict(sorted(functions.items())),
    }
    with open(path, "w", encoding="utf-8", newline="\n") as fh:
        json.dump(data, fh, ensure_ascii=False, indent=2)
        fh.write("\n")


def compare(baseline, current):
    """戻り値: (消失, narg 減少, narg 増加, 新規)."""
    gone = sorted(set(baseline) - set(current))
    lost_nargs = []
    gained_nargs = []
    for name in sorted(set(baseline) & set(current)):
        old = set(baseline[name])
        new = set(current[name])
        lost = sorted(old - new)
        gained = sorted(new - old)
        if lost:
            lost_nargs.append((name, sorted(old), sorted(new), lost))
        elif gained:
            gained_nargs.append((name, sorted(old), sorted(new), gained))
    added = sorted(set(current) - set(baseline))
    return gone, lost_nargs, gained_nargs, added


def main(argv):
    update = "--update" in argv
    args = [a for a in argv if a != "--update"]
    if len(args) != 1:
        print(__doc__)
        return 2
    dll = args[0]
    if not os.path.exists(dll):
        print(f"FAIL DLL が見つかりません: {dll}")
        return 2

    current = custom_functions(dll)

    if update or not os.path.exists(BASELINE):
        save_baseline(BASELINE, current)
        print(f"ベースラインを更新しました: {BASELINE}")
        print(f"独自関数 {sum(len(v) for v in current.values())} 件 / {len(current)} 名")
        return 0

    baseline = load_baseline(BASELINE)
    gone, lost_nargs, gained_nargs, added = compare(baseline, current)

    base_count = sum(len(v) for v in baseline.values())
    print(f"ベースライン: {len(baseline)} 名 / {base_count} 関数")
    print(f"現在の DLL  : {len(current)} 名 / {sum(len(v) for v in current.values())} 関数")

    for name in gone:
        print(f"  消失: {name} (narg={baseline[name]})")
    for name, old, new, lost in lost_nargs:
        print(f"  narg 減少: {name} {old} -> {new} (消えた narg={lost})")
    for name, old, new, gained in gained_nargs:
        print(f"  narg 増加（許容）: {name} {old} -> {new}")
    for name in added:
        print(f"  新規（許容・要ベースライン更新）: {name} (narg={current[name]})")

    if gone or lost_nargs:
        print("\nFAIL 後方互換性が壊れています（関数の消失または narg の減少）")
        return 1
    print("\nPASS 後方互換性は保たれています")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
