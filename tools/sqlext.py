#!/usr/bin/env python3
"""sqlext: sqlite-everything 拡張を読み込んで SQL を実行する簡易 CLI。

使用例:
    python tools/sqlext.py run :memory: "select slugify('A B')"
    python tools/sqlext.py repl sample.db
    python tools/sqlext.py functions

拡張ライブラリのパスは次の順で決まる:
    1. --lib の指定
    2. 環境変数 SQLEXT_LIB
    3. CARGO_TARGET_DIR/release/sqlite_everything.dll
       （CARGO_TARGET_DIR が無ければ <リポジトリ>/target/release/sqlite_everything.dll）
"""

import argparse
import os
import sqlite3
import sys
import textwrap
import unicodedata

PROG = "sqlext"
LIB_NAME = "sqlite_everything.dll"

REPL_HELP = """\
.help            このヘルプを表示
.tables          テーブルとビューの一覧
.load <path>     SQLite 拡張を追加でロード
.exit / .quit    終了（Ctrl-D でも終了できます）
これ以外の入力は SQL として実行します（; で確定）。"""


class SqlextError(Exception):
    """利用者向けのエラー（メッセージをそのまま表示する）。"""


# ---------------------------------------------------------------------------
# 拡張ライブラリの解決と接続
# ---------------------------------------------------------------------------

def default_lib_path():
    """既定の拡張ライブラリのパスを返す。"""
    target = os.environ.get("CARGO_TARGET_DIR")
    if not target:
        root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        target = os.path.join(root, "target")
    return os.path.join(target, "release", LIB_NAME)


def resolve_lib(value):
    """--lib / SQLEXT_LIB / 既定値から拡張ライブラリの絶対パスを決める。"""
    lib = value or os.environ.get("SQLEXT_LIB") or default_lib_path()
    lib = os.path.abspath(os.path.expanduser(lib))
    if not os.path.isfile(lib):
        raise SqlextError(
            f"SQLite 拡張ライブラリが見つかりません: {lib}\n"
            "  --lib <path> で指定するか、環境変数 SQLEXT_LIB を設定してください。\n"
            "  （例: cargo build --release でビルドした sqlite_everything.dll を指定）"
        )
    return lib


def load_extension(con, lib):
    """拡張ロードの間だけ extension loading を有効にする。"""
    con.enable_load_extension(True)
    try:
        con.load_extension(lib)
    finally:
        con.enable_load_extension(False)


def connect(db, lib):
    """DB に接続して拡張をロードする。"""
    con = sqlite3.connect(db)
    try:
        load_extension(con, lib)
    except sqlite3.Error as exc:
        con.close()
        raise SqlextError(f"SQLite 拡張をロードできません: {lib}\n  {exc}") from exc
    except Exception:
        con.close()
        raise
    return con


# ---------------------------------------------------------------------------
# 表示幅を考慮した簡易表
# ---------------------------------------------------------------------------

def display_width(text):
    """端末表示上の文字幅（全角=2, 半角=1, 結合文字=0）を返す。"""
    width = 0
    for ch in text:
        if unicodedata.combining(ch):
            continue
        width += 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
    return width


def pad(text, width, right=False):
    """表示幅基準で空白を詰める。"""
    space = " " * max(0, width - display_width(text))
    return space + text if right else text + space


def format_value(value):
    """セル用に値を文字列化する（改行などは 1 行に潰す）。"""
    if value is None:
        return "NULL"
    if isinstance(value, bytes):
        return "x'" + value.hex().upper() + "'"
    text = str(value)
    return (
        text.replace("\r\n", "\\n")
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "    ")
    )


def is_numeric(value):
    """数値セルかどうか（bool は除外）。"""
    return type(value) in (int, float)


def render_table(headers, rows):
    """列幅を表示幅で揃えた簡易表を文字列で返す。数値セルは右寄せ。"""
    headers = [str(h) for h in headers]
    cells = [[format_value(v) for v in row] for row in rows]
    widths = [display_width(h) for h in headers]
    for row in cells:
        for i, cell in enumerate(row):
            if i >= len(widths):
                widths.append(display_width(cell))
            else:
                widths[i] = max(widths[i], display_width(cell))

    lines = [
        " | ".join(pad(h, widths[i]) for i, h in enumerate(headers)).rstrip(),
        "-+-".join("-" * w for w in widths),
    ]
    for raw, row in zip(rows, cells):
        parts = [pad(cell, widths[i], right=is_numeric(raw[i])) for i, cell in enumerate(row)]
        lines.append(" | ".join(parts).rstrip())
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# SQL 実行
# ---------------------------------------------------------------------------

def execute_and_print(con, sql):
    """1 文の SQL を実行し、結果は表、非 SELECT は OK を表示する。"""
    before = con.total_changes
    cur = con.execute(sql)
    if cur.description is not None:
        headers = [col[0] for col in cur.description]
        rows = cur.fetchall()
        print(render_table(headers, rows))
        if not rows:
            print("(0 行)")
        return
    con.commit()
    changed = con.total_changes - before
    print(f"OK（{changed} 行変更）" if changed else "OK")


# ---------------------------------------------------------------------------
# サブコマンド
# ---------------------------------------------------------------------------

def cmd_run(args):
    lib = resolve_lib(args.lib)
    con = connect(args.db, lib)
    try:
        execute_and_print(con, " ".join(args.sql))
    finally:
        con.close()
    return 0


def cmd_functions(args):
    lib = resolve_lib(args.lib)
    con = sqlite3.connect(":memory:")
    try:
        # 拡張ロード前の組み込み関数名を控えておき、差分を独自関数とみなす。
        host = {row[0] for row in con.execute("select name from pragma_function_list")}
        load_extension(con, lib)
        cur = con.execute("select * from pragma_function_list")
        columns = [col[0] for col in cur.description]
        entries = {}
        for row in cur.fetchall():
            record = dict(zip(columns, row))
            name = record["name"]
            if name in host:
                continue
            entry = entries.setdefault(name, {"nargs": set(), "types": set()})
            if record.get("narg") is not None:
                entry["nargs"].add(int(record["narg"]))
            entry["types"].add(record.get("type") or "")
    finally:
        con.close()

    if not entries:
        print("独自関数は登録されていません。")
        return 0

    rows = []
    for name in sorted(entries):
        entry = entries[name]
        rows.append([name, summarize_nargs(entry["nargs"]), summarize_types(entry["types"])])
    print(render_table(["関数", "引数", "種別"], rows))
    print(f"独自関数: {len(rows)} 個")
    return 0


def summarize_nargs(nargs):
    """引数の数を 1 セルにまとめる（-1 は可変長）。"""
    if not nargs:
        return ""
    if len(nargs) == 1:
        n = next(iter(nargs))
        return "可変" if n == -1 else n
    return "/".join("可変" if n == -1 else str(n) for n in sorted(nargs))


TYPE_NAMES = {"s": "スカラー", "a": "集約", "w": "ウィンドウ"}


def summarize_types(types):
    """関数種別を 1 セルにまとめる。"""
    names = [TYPE_NAMES.get(t, t) for t in sorted(types) if t]
    return "/".join(names)


def cmd_repl(args):
    lib = resolve_lib(args.lib)
    con = connect(args.db, lib)
    try:
        print(f"sqlite-everything REPL（データベース: {args.db}）")
        print(f"拡張: {lib}")
        print("終了は Ctrl-D、ヘルプは .help。")
        run_repl(con, lib)
    finally:
        con.close()
    return 0


def run_repl(con, lib):
    """対話ループ。Ctrl-D で終了。"""
    buffer = ""
    while True:
        prompt = "sqlext> " if not buffer else "   ...> "
        try:
            line = input(prompt)
        except EOFError:
            print()
            if buffer.strip():
                repl_execute(con, buffer)
            break
        except KeyboardInterrupt:
            print()
            buffer = ""
            continue

        stripped = line.strip()
        if not buffer and not stripped:
            continue
        if not buffer and stripped.startswith("."):
            action = run_dot_command(con, stripped, lib)
            if action == "exit":
                break
            if action == "sql":
                repl_execute(con, stripped)
            continue

        buffer += line + "\n"
        if sqlite3.complete_statement(buffer):
            sql, buffer = buffer, ""
            repl_execute(con, sql)


def repl_execute(con, sql):
    try:
        execute_and_print(con, sql)
    except sqlite3.Error as exc:
        print(f"エラー: {exc}", file=sys.stderr)


def run_dot_command(con, line, lib):
    """ドットコマンドを処理する。

    戻り値: "handled"（処理済み）/ "sql"（SQL として実行）/ "exit"（終了）
    """
    command, _, argument = line.partition(" ")
    argument = argument.strip()

    if command == ".help":
        print(REPL_HELP)
        return "handled"

    if command == ".tables":
        names = [
            row[0]
            for row in con.execute(
                "select name from sqlite_master "
                "where type in ('table', 'view') and name not like 'sqlite_%' "
                "order by name"
            )
        ]
        if not names:
            print("（テーブルはありません）")
        else:
            width = 80
            try:
                width = os.get_terminal_size().columns
            except OSError:
                pass
            print(textwrap.fill("  ".join(names), width=max(20, width)))
        return "handled"

    if command == ".load":
        if not argument:
            print("使い方: .load <path>")
            print(f"現在ロード済み: {lib}")
            return "handled"
        path = argument.strip("'\"")
        try:
            load_extension(con, path)
            print(f"ロードしました: {path}")
        except sqlite3.Error as exc:
            print(f"ロード失敗: {exc}", file=sys.stderr)
        return "handled"

    if command in (".exit", ".quit"):
        return "exit"

    # 上記以外は SQL として実行する（SQLite が構文エラーを返す）。
    return "sql"


# ---------------------------------------------------------------------------
# 引数解析
# ---------------------------------------------------------------------------

def add_lib_option(parser, suppress=False):
    """--lib を追加する。サブコマンド側では未指定時に親の値を壊さない。"""
    parser.add_argument(
        "--lib",
        metavar="PATH",
        default=argparse.SUPPRESS if suppress else None,
        help="SQLite 拡張ライブラリのパス（既定: SQLEXT_LIB または "
        "CARGO_TARGET_DIR/release/sqlite_everything.dll）",
    )


def build_parser():
    parser = argparse.ArgumentParser(
        prog=PROG,
        description="sqlite-everything 拡張を読み込んで SQL を実行する簡易 CLI。",
    )
    add_lib_option(parser)
    sub = parser.add_subparsers(dest="command", required=True, metavar="COMMAND")

    run = sub.add_parser("run", help="SQL を実行して結果を表形式で表示")
    add_lib_option(run, suppress=True)
    run.add_argument("db", help="データベースのパス（:memory: も可）")
    run.add_argument("sql", nargs="+", metavar="SQL", help="実行する SQL")
    run.set_defaults(func=cmd_run)

    repl = sub.add_parser("repl", help="対話的に SQL を実行")
    add_lib_option(repl, suppress=True)
    repl.add_argument("db", help="データベースのパス（:memory: も可）")
    repl.set_defaults(func=cmd_repl)

    functions = sub.add_parser("functions", help="登録されている独自関数の一覧を表示")
    add_lib_option(functions, suppress=True)
    functions.set_defaults(func=cmd_functions)

    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except SqlextError as exc:
        print(f"{PROG}: エラー: {exc}", file=sys.stderr)
        return 1
    except sqlite3.Error as exc:
        print(f"{PROG}: SQLite エラー: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print()
        return 130


if __name__ == "__main__":
    sys.exit(main())
