#!/usr/bin/env python3
"""厳密な A/B マイクロベンチマーク（交互計測・統計付き）。

単発計測は実行ごとに ±30% 程度ぶれる（docs/optimization/09-profiling.md）。
本スクリプトは同一プロセス内で A/B を交互（AB, BA, AB, ...）に R ラウンド測り、
ラウンドごとの比を取り、中央値・最小値・平均・標準偏差・95% 信頼区間
（ブートストラップ）を Markdown 表で出力する。ノイズ帯（既定 1.3 倍）未満の
差は verdict 欄に "noise" と表示する。

比較モード:
  * 2 つの DLL       : --lib A.dll --lib-b B.dll
  * sqlean と比較    : --sqlean sqlean.dll（組み込みケースを A=ours / B=sqlean で実行）
  * 1 DLL 内の 2 SQL : --lib A.dll --sql-a "select ..." --sql-b "select ..."

ratio は時間比 B/A。1 より大きい = B の方が遅い = A の方が速い。

使用例:
    python tools/bench_rigorous.py --list
    python tools/bench_rigorous.py --lib target/release/sqlite_everything.dll \
        --lib-b target/release/sqlite_everything.dll    # A/A 校正（全ケース noise が期待値）
    python tools/bench_rigorous.py --sqlean C:/path/sqlean.dll \
        --filter "sha|median" --runs 21 --out bench.md
    python tools/bench_rigorous.py --lib target/release/sqlite_everything.dll \
        --sql-a "select sha256(?)" --sql-b "select md5(?)" --param hello
"""

import argparse
import gc
import hashlib
import os
import platform
import random
import re
import sqlite3
import statistics
import sys
import time
from collections import namedtuple
from datetime import datetime

DEFAULT_RUNS = 15
DEFAULT_WARMUP = 30
DEFAULT_TARGET_MS = 50.0
DEFAULT_MAX_ITERATIONS = 200_000
DEFAULT_NOISE = 1.3
BOOTSTRAP_RESAMPLES = 2000
AGG_ROWS = 10_000

TEXT = "The quick brown fox jumps over the lazy dog 0123456789 " * 8
WORD1, WORD2 = "kitten", "sitting"
JSON_DOC = '{"a":{"b":[1,2,3],"c":"x"},"d":true}'

# 組み込みケース。sqlean_sql は B 側が sqlean DLL のときだけ使う（関数名の差異）。
# agg=True のケースは集約用の 10,000 行テーブル t を事前に作る。
BuiltinCase = namedtuple("BuiltinCase", "name sql args sqlean_sql agg")

BUILTIN_CASES = [
    BuiltinCase("sha256", "select sha256(?)", (TEXT,), None, False),
    BuiltinCase("md5", "select md5(?)", (TEXT,), None, False),
    BuiltinCase("sha1", "select sha1(?)", (TEXT,), None, False),
    BuiltinCase("blake3", "select blake3(?)", (TEXT,), None, False),
    BuiltinCase("base64 enc", "select base64_encode(?)", (TEXT,),
                "select crypto_encode(?, 'base64')", False),
    BuiltinCase("base64 dec", "select base64_decode(?)", ("aGVsbG8gd29ybGQ=",),
                "select crypto_decode(?, 'base64')", False),
    BuiltinCase("levenshtein", "select levenshtein(?, ?)", (WORD1, WORD2), None, False),
    BuiltinCase("soundex", "select soundex(?)", ("Robert",), None, False),
    BuiltinCase("caverphone", "select caverphone(?)", ("Stevenson",), None, False),
    BuiltinCase("split_part", "select split_part(?, ',', 2)", ("a,b,c,d",), None, False),
    BuiltinCase("reverse", "select reverse(?)", (TEXT,), None, False),
    BuiltinCase("repeat", "select repeat('ab', ?)", (3,), None, False),
    BuiltinCase("regexp", "select regexp(?, ?)", ("\\d+", TEXT), None, False),
    BuiltinCase("json pretty", "select json_format(?)", (JSON_DOC,),
                "select json_pretty(?)", False),
    BuiltinCase("uuid4", "select uuid4()", (), None, False),
    BuiltinCase("median (10k rows)", "select median(x) from t", (), None, True),
    BuiltinCase("percentile (10k rows)", "select percentile(x, 90) from t", (), None, True),
    BuiltinCase("stddev (10k rows)", "select stddev(x) from t", (), None, True),
]

Case = namedtuple("Case", "name sql_a sql_b args agg")


class CaseError(Exception):
    """ケース実行時の利用者向けエラー（どちら側の失敗かを添える）。"""


# ---------------------------------------------------------------------------
# 拡張 DLL の解決・接続・データ準備
# ---------------------------------------------------------------------------

def default_lib():
    """argv 省略時の拡張パス（bench.py / bench_deep.py と同じ規則）。"""
    if os.name == "nt":
        name = "sqlite_everything.dll"
    elif sys.platform == "darwin":
        name = "libsqlite_everything.dylib"
    else:
        name = "libsqlite_everything.so"
    return os.path.join(os.environ.get("CARGO_TARGET_DIR", "target"), "release", name)


def file_sha256(path):
    """DLL の指紋（環境記録用）。"""
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def connect(lib):
    """拡張を 1 つ読み込んだメモリ DB 接続。"""
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    try:
        con.load_extension(lib)
    except Exception:
        con.close()
        raise
    finally:
        con.enable_load_extension(False)
    return con


def setup_aggregate(con):
    """集約ケース用の 10,000 行テーブル（bench_compare.py と同じ生成式）。"""
    con.execute("create table if not exists t(x real)")
    if con.execute("select count(*) from t").fetchone()[0] == 0:
        con.executemany(
            "insert into t values (?)",
            [((i * 2654435761) % 100000 / 7.0,) for i in range(AGG_ROWS)],
        )


# ---------------------------------------------------------------------------
# 統計（ブートストラップ 95% 信頼区間）
# ---------------------------------------------------------------------------

def _quantile(sorted_values, q):
    """ソート済み列の分位点（線形補間）。"""
    if len(sorted_values) == 1:
        return sorted_values[0]
    pos = q * (len(sorted_values) - 1)
    lo = int(pos)
    hi = min(lo + 1, len(sorted_values) - 1)
    frac = pos - lo
    return sorted_values[lo] * (1.0 - frac) + sorted_values[hi] * frac


def bootstrap_median_ci(values, seed, resamples=BOOTSTRAP_RESAMPLES, confidence=0.95):
    """中央値のパーセンタイル・ブートストラップ信頼区間。"""
    n = len(values)
    if n < 2:
        value = values[0] if values else float("nan")
        return value, value
    rng = random.Random(seed)
    medians = []
    for _ in range(resamples):
        sample = [values[rng.randrange(n)] for _ in range(n)]
        medians.append(statistics.median(sample))
    medians.sort()
    alpha = (1.0 - confidence) / 2.0
    return _quantile(medians, alpha), _quantile(medians, 1.0 - alpha)


def summarize(values, seed):
    """中央値・最小値・平均・標準偏差・95% CI をまとめる。"""
    n = len(values)
    ci_lo, ci_hi = bootstrap_median_ci(values, seed)
    return {
        "n": n,
        "median": statistics.median(values),
        "min": min(values),
        "mean": statistics.fmean(values),
        "stdev": statistics.stdev(values) if n >= 2 else 0.0,
        "ci_lo": ci_lo,
        "ci_hi": ci_hi,
    }


# ---------------------------------------------------------------------------
# 表示・判定
# ---------------------------------------------------------------------------

def fmt_duration(us):
    """µs を読みやすい時間表記にする。"""
    if us is None or us != us:  # NaN
        return "-"
    if us < 1e-3:
        return f"{us * 1e6:.0f} ps"
    if us < 1.0:
        return f"{us * 1e3:.0f} ns"
    if us < 1e3:
        return f"{us:.3g} µs"
    return f"{us / 1e3:.3g} ms"


def fmt_ratio(ratio):
    """倍率の表記。"""
    if ratio is None or ratio != ratio:  # NaN
        return "-"
    return f"{ratio:.3g}×"


def judge(ratio_stats, noise):
    """ノイズ帯と比の CI から verdict を決める。

    ratio = t_B / t_A なので、1 より大きい = B が遅い = A が速い。
    """
    median = ratio_stats["median"]
    effective = median if median >= 1.0 else 1.0 / median
    if effective < noise:
        return "noise"
    faster = "A faster" if median > 1.0 else "B faster"
    if ratio_stats["ci_lo"] > 1.0 or ratio_stats["ci_hi"] < 1.0:
        return faster
    return faster + "?"  # ノイズ帯は超えるが CI が 1.0 をまたぐ（要追加 runs）


def match_filter(name, pattern):
    """ケース名の絞り込み（正規表現・大小文字無視。壊れた regex は部分一致）。"""
    if not pattern:
        return True
    try:
        return re.search(pattern, name, re.IGNORECASE) is not None
    except re.error:
        return pattern.lower() in name.lower()


def escape_cell(text):
    """Markdown 表のセル用エスケープ。"""
    return " ".join(str(text).split()).replace("|", "\\|")


# ---------------------------------------------------------------------------
# 計測
# ---------------------------------------------------------------------------

def fetch(cur, sql, params):
    """1 回実行して 1 行だけ読む（同じ形を両側に強制する）。"""
    cur.execute(sql, params).fetchone()


def prepare(cur, sql, params, side):
    """初回実行。失敗したらどちら側の SQL かを添えて CaseError にする。"""
    try:
        fetch(cur, sql, params)
    except sqlite3.Error as exc:
        raise CaseError(f"{side}: {exc} (SQL: {sql})") from exc


def measure(cur, sql, params, iterations):
    """iterations 回のブロックを 1 区間で測り、経過秒を返す。"""
    start = time.perf_counter()
    for _ in range(iterations):
        cur.execute(sql, params).fetchone()
    return time.perf_counter() - start


def calibrate(cur_a, sql_a, args_a, cur_b, sql_b, args_b, target_s, max_iterations):
    """1 ブロックが目標時間に収まる反復回数を決める（両側で同じ回数を使う）。"""
    pilot = 5
    per_iter_a = measure(cur_a, sql_a, args_a, pilot) / pilot
    per_iter_b = measure(cur_b, sql_b, args_b, pilot) / pilot
    slowest = max(per_iter_a, per_iter_b)
    if slowest <= 0:
        return max_iterations
    return max(1, min(max_iterations, int(target_s / slowest)))


def run_case(case, cur_a, cur_b, iterations, warmup, runs, target_s,
             max_iterations, seed):
    """1 ケースをウォームアップ → 交互 R ラウンド計測し、統計を返す。"""
    prepare(cur_a, case.sql_a, case.args, "A")
    prepare(cur_b, case.sql_b, case.args, "B")
    for _ in range(warmup):
        fetch(cur_a, case.sql_a, case.args)
        fetch(cur_b, case.sql_b, case.args)

    if iterations is None:
        iterations = calibrate(
            cur_a, case.sql_a, case.args,
            cur_b, case.sql_b, case.args,
            target_s, max_iterations,
        )

    times_a, times_b, ratios = [], [], []
    gc.disable()
    try:
        for run in range(runs):
            # ABBA: 偶数ラウンドは A→B、奇数ラウンドは B→A。
            if run % 2 == 0:
                elapsed_a = measure(cur_a, case.sql_a, case.args, iterations)
                elapsed_b = measure(cur_b, case.sql_b, case.args, iterations)
            else:
                elapsed_b = measure(cur_b, case.sql_b, case.args, iterations)
                elapsed_a = measure(cur_a, case.sql_a, case.args, iterations)
            times_a.append(elapsed_a / iterations * 1e6)  # µs/op
            times_b.append(elapsed_b / iterations * 1e6)
            ratios.append(elapsed_b / elapsed_a)
    finally:
        gc.enable()

    return {
        "iterations": iterations,
        "a": summarize(times_a, seed),
        "b": summarize(times_b, seed + 1),
        "ratio": summarize(ratios, seed + 2),
    }


# ---------------------------------------------------------------------------
# ケースの組み立て
# ---------------------------------------------------------------------------

def build_cases(args, b_is_sqlean):
    """--sql-a/--sql-b 指定ならそのペア、なければ組み込みケース。"""
    if args.sql_a:
        params = tuple(args.param)
        cases = []
        for index, sql_a in enumerate(args.sql_a):
            sql_b = args.sql_b[index] if index < len(args.sql_b) else sql_a
            label = sql_a if len(sql_a) <= 40 else sql_a[:39] + "…"
            cases.append(Case(f"sql{index + 1}: {label}", sql_a, sql_b, params, False))
    else:
        cases = []
        for case in BUILTIN_CASES:
            sql_b = (case.sqlean_sql or case.sql) if b_is_sqlean else case.sql
            cases.append(Case(case.name, case.sql, sql_b, case.args, case.agg))
    return [case for case in cases if match_filter(case.name, args.filter)]


# ---------------------------------------------------------------------------
# レポート
# ---------------------------------------------------------------------------

def render_meta(lib_a, lib_b, same_lib, args):
    """環境フィンガープリント（再現と比較に必要な情報）。"""
    lines = [f"- A: `{lib_a}` (sha256 `{file_sha256(lib_a)[:16]}`)"]
    if lib_b is None:
        lines.append("- B: A と同じ接続（1 DLL 内の 2 SQL 比較）")
    elif same_lib:
        lines.append(
            f"- B: `{lib_b}` (sha256 `{file_sha256(lib_b)[:16]}`) — A と同一（A/A 校正）"
        )
    else:
        lines.append(f"- B: `{lib_b}` (sha256 `{file_sha256(lib_b)[:16]}`)")
    if args.iterations is not None:
        iter_desc = f"{args.iterations} 固定"
    else:
        iter_desc = f"自動（目標 {args.target_ms:g} ms/ブロック）"
    lines += [
        f"- 環境: Python {platform.python_version()} / "
        f"SQLite {sqlite3.sqlite_version} / {platform.platform()}",
        f"- 設定: runs {args.runs} / iterations {iter_desc} / warmup {args.warmup} / "
        f"noise {args.noise:g}× / bootstrap {BOOTSTRAP_RESAMPLES} 回",
        f"- 実行日時: {datetime.now():%Y-%m-%d %H:%M:%S}",
        "- ratio = B/A（時間比）。1 より大きい = B が遅い = A が速い。",
    ]
    return lines


def render_report(meta, rows):
    """Markdown レポート（要約表 + 詳細表）。"""
    out = ["# bench_rigorous", ""]
    out.extend(meta)
    out += [
        "",
        "## summary",
        "",
        "| case | A median | B median | ratio | verdict |",
        "|---|---:|---:|---:|---|",
    ]
    for row in rows:
        name = escape_cell(row["case"])
        if "error" in row:
            out.append(f"| {name} | - | - | - | error: {escape_cell(row['error'])} |")
            continue
        out.append(
            f"| {name} | {fmt_duration(row['a']['median'])} "
            f"| {fmt_duration(row['b']['median'])} "
            f"| {fmt_ratio(row['ratio']['median'])} | {row['verdict']} |"
        )

    out += [
        "",
        "## detail (per-op)",
        "",
        "| case | side | iters | median | min | mean | stddev | 95% CI |",
        "|---|---:|---:|---:|---:|---:|---:|---|",
    ]
    for row in rows:
        if "error" in row:
            continue
        name = escape_cell(row["case"])
        iters = row["iterations"]
        for side, key in (("A", "a"), ("B", "b")):
            stats = row[key]
            out.append(
                f"| {name} | {side} | {iters} "
                f"| {fmt_duration(stats['median'])} | {fmt_duration(stats['min'])} "
                f"| {fmt_duration(stats['mean'])} | {fmt_duration(stats['stdev'])} "
                f"| [{fmt_duration(stats['ci_lo'])}, {fmt_duration(stats['ci_hi'])}] |"
            )
        stats = row["ratio"]
        out.append(
            f"| {name} | B/A | {iters} "
            f"| {fmt_ratio(stats['median'])} | {fmt_ratio(stats['min'])} "
            f"| {fmt_ratio(stats['mean'])} | {fmt_ratio(stats['stdev'])} "
            f"| [{fmt_ratio(stats['ci_lo'])}, {fmt_ratio(stats['ci_hi'])}] |"
        )
    return "\n".join(out) + "\n"


# ---------------------------------------------------------------------------
# 引数解析と main
# ---------------------------------------------------------------------------

def build_parser():
    parser = argparse.ArgumentParser(
        prog="bench_rigorous",
        description="交互計測と統計（中央値・min・mean・stdev・95% CI）で A/B を厳密に比べる。",
    )
    parser.add_argument(
        "--lib", metavar="PATH",
        help="A 側の拡張 DLL（既定: CARGO_TARGET_DIR/release/sqlite_everything.dll）",
    )
    parser.add_argument(
        "--lib-b", metavar="PATH",
        help="B 側の拡張 DLL（省略時は A と同じ接続で SQL 同士を比較）",
    )
    parser.add_argument(
        "--sqlean", metavar="PATH",
        help="B 側を sqlean DLL にする（--lib-b と排他。組み込みケースを A=ours/B=sqlean で実行）",
    )
    parser.add_argument(
        "--sql-a", action="append", default=[], metavar="SQL",
        help="比較する SQL（A 側）。複数指定で複数ケース",
    )
    parser.add_argument(
        "--sql-b", action="append", default=[], metavar="SQL",
        help="比較する SQL（B 側）。--sql-a と対応。省略時は A と同じ SQL",
    )
    parser.add_argument(
        "--param", action="append", default=[], metavar="VALUE",
        help="単発 SQL にバインドする値（? の個数分。文字列として渡す）",
    )
    parser.add_argument(
        "--runs", type=int, default=DEFAULT_RUNS,
        help=f"交互実行のラウンド数（既定 {DEFAULT_RUNS}）",
    )
    parser.add_argument(
        "--iterations", type=int, default=None,
        help="1 ブロックの反復回数（既定: 目標時間から自動調整）",
    )
    parser.add_argument(
        "--target-ms", type=float, default=DEFAULT_TARGET_MS,
        help=f"自動調整時の 1 ブロック目標時間 ms（既定 {DEFAULT_TARGET_MS:g}）",
    )
    parser.add_argument(
        "--max-iterations", type=int, default=DEFAULT_MAX_ITERATIONS,
        help=f"自動調整の上限（既定 {DEFAULT_MAX_ITERATIONS}）",
    )
    parser.add_argument(
        "--warmup", type=int, default=DEFAULT_WARMUP,
        help=f"ウォームアップ回数（既定 {DEFAULT_WARMUP}）",
    )
    parser.add_argument(
        "--filter", metavar="PATTERN",
        help="ケース名の絞り込み（正規表現・大小文字無視）",
    )
    parser.add_argument(
        "--noise", type=float, default=DEFAULT_NOISE,
        help=f"ノイズ帯（既定 {DEFAULT_NOISE}）",
    )
    parser.add_argument("--out", metavar="FILE", help="Markdown レポートの保存先")
    parser.add_argument(
        "--seed", type=int, default=12345, help="ブートストラップの乱数シード",
    )
    parser.add_argument(
        "--list", action="store_true", help="組み込みケース名を一覧表示して終了",
    )
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    if args.list:
        for case in BUILTIN_CASES:
            print(case.name)
        return 0
    if args.runs < 2:
        print("--runs は 2 以上にしてください（標準偏差・CI に必要）", file=sys.stderr)
        return 2
    if args.iterations is not None and args.iterations < 1:
        print("--iterations は 1 以上にしてください", file=sys.stderr)
        return 2
    if args.noise <= 1.0:
        print("--noise は 1.0 より大きくしてください", file=sys.stderr)
        return 2
    if args.sqlean and args.lib_b:
        print("--sqlean と --lib-b は同時に指定できません", file=sys.stderr)
        return 2
    if args.sql_b and not args.sql_a:
        print("--sql-b は --sql-a と一緒に指定してください", file=sys.stderr)
        return 2

    lib_a = os.path.abspath(os.path.expanduser(args.lib or default_lib()))
    lib_b = None
    if args.sqlean:
        lib_b = os.path.abspath(os.path.expanduser(args.sqlean))
    elif args.lib_b:
        lib_b = os.path.abspath(os.path.expanduser(args.lib_b))
    for lib in (lib_a, lib_b):
        if lib and not os.path.isfile(lib):
            print(f"拡張 DLL が見つかりません: {lib}", file=sys.stderr)
            return 2

    cases = build_cases(args, b_is_sqlean=args.sqlean is not None)
    if not cases:
        print("実行するケースがありません（--filter を見直してください）", file=sys.stderr)
        return 2

    same_lib = lib_b is not None and os.path.normcase(lib_a) == os.path.normcase(lib_b)

    con_a = None
    con_b = None
    try:
        con_a = connect(lib_a)
        con_b = connect(lib_b) if lib_b is not None else con_a
        if any(case.agg for case in cases):
            setup_aggregate(con_a)
            if con_b is not con_a:
                setup_aggregate(con_b)
        cur_a = con_a.cursor()
        cur_b = con_b.cursor()

        rows = []
        errors = 0
        for index, case in enumerate(cases):
            try:
                result = run_case(
                    case, cur_a, cur_b,
                    iterations=args.iterations,
                    warmup=args.warmup,
                    runs=args.runs,
                    target_s=args.target_ms / 1000.0,
                    max_iterations=args.max_iterations,
                    seed=args.seed + index * 10,
                )
            except (CaseError, sqlite3.Error) as exc:
                errors += 1
                rows.append({"case": case.name, "error": " ".join(str(exc).split())})
                print(f"error: {case.name}", file=sys.stderr)
                continue
            result["case"] = case.name
            result["verdict"] = judge(result["ratio"], args.noise)
            rows.append(result)
            print(f"done: {case.name}", file=sys.stderr)

        meta = render_meta(lib_a, lib_b, same_lib, args)
        report = render_report(meta, rows)
        sys.stdout.write(report)
        if args.out:
            with open(args.out, "w", encoding="utf-8") as handle:
                handle.write(report)
        return 1 if errors else 0
    finally:
        if con_a is not None:
            con_a.close()
        if con_b is not None and con_b is not con_a:
            con_b.close()


if __name__ == "__main__":
    sys.exit(main())
