#!/usr/bin/env python3
"""sqlite-everything の全独自関数をスイープ計測する。

release の SQLite 拡張 DLL をロードし、``pragma_function_list`` に載る
独自関数 (ホストの組み込みを除く) をすべて列挙して、arity に応じた
代表引数 (数値・文字列・JSON・リスト・BLOB) で 1 回あたりのコストを測る。

計測方法:
  - ウォームアップ 20 回 -> 計測 200 回 (--iterations で変更)
  - 1 回ごとの所要時間の中央値を ns/op とする
  - SQL エラーになった引数の組み合わせは次の候補へフォールバックし、
    全候補が失敗した関数は「失敗」として記録して続行する

Usage:
    python tools/profile_sweep.py [path-to-extension] [options]

Examples:
    python tools/profile_sweep.py
    python tools/profile_sweep.py target/release/sqlite_everything.dll --top 20
    python tools/profile_sweep.py --filter json --json
"""

import argparse
import json
import os
import sqlite3
import statistics
import sys
import time

DEFAULT_LIB = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
WARMUP = 20
ITERATIONS = 200

# 代表的な引数値。arity に応じて型を混ぜる。
SAMPLES = {
    "int": 42,
    "text": "Hello, World! The quick brown fox jumps over the lazy dog 0123456789",
    "json": '{"a": {"b": 1}, "items": [1, 2, 3], "name": "demo"}',
    "list": "1,2,3,4",
    "blob": bytes(range(32)),
    "blob16": bytes(range(16)),
}

# arity ごとの候補。先頭から順に試し、最初に成功した組み合わせを計測する。
ARG_SETS = {
    0: [()],
    1: [("text",), ("int",), ("json",), ("list",), ("blob",), ("blob16",)],
    2: [
        ("text", "text"),
        ("json", "text"),
        ("int", "int"),
        ("list", "list"),
        ("blob", "text"),
        ("text", "int"),
        ("blob", "int"),
    ],
    3: [
        ("text", "text", "text"),
        ("int", "int", "int"),
        ("json", "text", "text"),
        ("list", "list", "int"),
        ("blob", "text", "text"),
        ("blob", "int", "int"),
    ],
}


def resolve_lib(value):
    """argv[1] か既定パスから拡張ライブラリの絶対パスを決める。"""
    lib = os.path.abspath(os.path.expanduser(value or DEFAULT_LIB))
    if not os.path.isfile(lib):
        raise SystemExit(
            f"エラー: SQLite 拡張ライブラリが見つかりません: {lib}\n"
            "  使い方: python tools/profile_sweep.py [path-to-sqlite_everything.dll]\n"
            "  (cargo build --release で作った sqlite_everything.dll を指定してください)"
        )
    return lib


def connect(lib):
    """:memory: に接続して拡張をロードし、(接続, ホスト組み込み関数名) を返す。"""
    con = sqlite3.connect(":memory:")
    host = {row[0] for row in con.execute("select name from pragma_function_list")}
    con.enable_load_extension(True)
    try:
        con.load_extension(lib)
    except sqlite3.Error as exc:
        con.close()
        raise SystemExit(f"エラー: SQLite 拡張をロードできません: {lib}\n  {exc}")
    finally:
        con.enable_load_extension(False)
    return con, host


def list_functions(con, host):
    """独自関数を (name, narg, type) の集合として列挙する。"""
    try:
        rows = con.execute("select name, narg, type from pragma_function_list")
    except sqlite3.OperationalError:
        # type 列がない古い SQLite。全部スカラー扱いにする。
        rows = ((name, narg, "s") for name, narg in con.execute("select name, narg from pragma_function_list"))
    entries = set()
    for name, narg, ftype in rows:
        if name in host or name.startswith("sqlite_"):
            continue
        entries.add((name, -1 if narg is None else int(narg), ftype or "s"))
    return sorted(entries)


def measure(con, name, narg, ftype, iterations):
    """候補引数を順に試し、最初に成功した呼び出しの中央値 ns を返す。"""
    cur = con.cursor()
    # narg = -1 (可変長) は代表的な引数個数をいくつか試す。
    arities = [narg] if narg >= 0 else [2, 3, 1]
    last_error = None
    for arity in arities:
        placeholders = ", ".join(["?"] * arity)
        over = " over ()" if ftype == "w" else ""
        sql = f"select {name}({placeholders}){over}"
        # 4 引数以上は代表値の定義がないので、汎用の候補で試す。
        candidates = ARG_SETS.get(arity) or [
            (("text",) * arity),
            (("int",) * arity),
            ("text",) + ("int",) * (arity - 1),
        ]
        for labels in candidates:
            args = tuple(SAMPLES[label] for label in labels)
            try:
                for _ in range(WARMUP):
                    cur.execute(sql, args).fetchone()
                samples = []
                clock = time.perf_counter_ns
                for _ in range(iterations):
                    start = clock()
                    cur.execute(sql, args).fetchone()
                    samples.append(clock() - start)
            except sqlite3.Error as exc:
                last_error = str(exc)
                continue
            return {
                "arity": arity,
                "args": ",".join(labels),
                "ns_per_op": statistics.median(samples),
            }
    return {"error": last_error or "成功する引数の組み合わせが見つかりません"}


def sweep(con, entries, iterations, pattern):
    """全関数を計測し、(遅い順の成功結果, 失敗結果) を返す。"""
    needle = pattern.lower() if pattern else None
    results = []
    failed = []
    for name, narg, ftype in entries:
        if needle and needle not in name.lower():
            continue
        outcome = measure(con, name, narg, ftype, iterations)
        if "error" in outcome:
            failed.append({"function": name, "arity": narg, "type": ftype, "error": outcome["error"]})
        else:
            results.append(
                {
                    "function": name,
                    "arity": outcome["arity"],
                    "type": ftype,
                    "ns_per_op": outcome["ns_per_op"],
                    "args": outcome["args"],
                }
            )
    results.sort(key=lambda row: row["ns_per_op"], reverse=True)
    return results, failed


def floor_of(results):
    """最も速い関数 (固定費の下限推定) を返す。"""
    return min(results, key=lambda row: row["ns_per_op"]) if results else None


def print_table(results, failed, top):
    """遅い順の表と失敗一覧を表示する。"""
    shown = results if top <= 0 else results[:top]
    headers = ("function", "arity", "ns/op", "args type")
    rows = [
        (row["function"], str(row["arity"]), f"{row['ns_per_op']:,.1f}", row["args"])
        for row in shown
    ]
    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row):
            widths[i] = max(widths[i], len(cell))
    right_aligned = {1, 2}  # arity と ns/op は右寄せ

    def line(cells):
        parts = [
            cell.rjust(widths[i]) if i in right_aligned else cell.ljust(widths[i])
            for i, cell in enumerate(cells)
        ]
        return "  ".join(parts).rstrip()

    print(line(headers))
    print("  ".join("-" * w for w in widths))
    for row in rows:
        print(line(row))

    if not results and not failed:
        print("(該当する関数がありません)")

    if failed:
        print()
        print(f"失敗 (SQL エラー): {len(failed)} 件")
        for row in failed[:10]:
            message = " ".join(row["error"].split())
            if len(message) > 80:
                message = message[:77] + "..."
            print(f"  {row['function']}({row['arity']}): {message}")
        if len(failed) > 10:
            print(f"  ... 残り {len(failed) - 10} 件は --json で確認できます")


def main(argv=None):
    parser = argparse.ArgumentParser(
        prog="profile_sweep",
        description="sqlite-everything の全独自関数をスイープ計測して遅い順に表示する。",
    )
    parser.add_argument(
        "lib",
        nargs="?",
        metavar="PATH",
        help=f"SQLite 拡張ライブラリ (既定: {DEFAULT_LIB})",
    )
    parser.add_argument(
        "--top",
        type=int,
        default=50,
        metavar="N",
        help="表示する件数 (0 で全件、既定 50)",
    )
    parser.add_argument("--json", action="store_true", help="JSON で出力する")
    parser.add_argument("--filter", metavar="TEXT", help="関数名の部分一致で絞り込む")
    parser.add_argument(
        "--iterations",
        type=int,
        default=ITERATIONS,
        metavar="N",
        help=f"1 関数あたりの計測回数 (既定 {ITERATIONS})",
    )
    args = parser.parse_args(argv)
    if args.iterations < 1:
        parser.error("--iterations は 1 以上を指定してください")

    lib = resolve_lib(args.lib)
    con, host = connect(lib)
    try:
        entries = list_functions(con, host)
        results, failed = sweep(con, entries, args.iterations, args.filter)
    finally:
        con.close()

    total = len(results) + len(failed)
    floor = floor_of(results)
    if args.json:
        payload = {
            "library": lib,
            "iterations": args.iterations,
            "warmup": WARMUP,
            "filter": args.filter,
            "functions": total,
            "measured": len(results),
            "failed": len(failed),
            "floor_ns_per_op": floor["ns_per_op"] if floor else None,
            "floor": floor,
            "results": results if args.top <= 0 else results[: args.top],
            "errors": failed,
        }
        print(json.dumps(payload, ensure_ascii=False, indent=2))
        return 0

    print(f"library: {lib}")
    print(f"functions: {len(entries)}   iterations: {args.iterations} (+{WARMUP} warmup)")
    print()
    print_table(results, failed, args.top)
    print()
    print(
        f"計測: 成功 {len(results)} 件 / 失敗 {len(failed)} 件"
        f" (--filter 後 {total} 件、表示は上 {min(len(results), args.top) if args.top > 0 else len(results)} 件)"
    )
    if floor:
        print(
            "固定費の推定 (下限): "
            f"{floor['ns_per_op']:,.1f} ns/op"
            f"  (最速: {floor['function']}, arity {floor['arity']}, args: {floor['args']})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
