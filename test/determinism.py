"""Determinism / reproducibility checks for sqlite-everything.

同じ引数に対して「決定論的」と称する関数が、実行環境によらず同じ値を返すかを
検証する。比較する 4 系統:

  * 同一プロセス内の独立した 2 接続 (conn-A / conn-B)
  * 別プロセスの 2 起動 (proc-1 / proc-2)

4 系統すべてが一致すれば PASS。1 つでも異なれば、関数名と各系統の値を
表示して FAIL とする。

シード付き乱数 API (rand_seed 等) が DLL に実在する場合は、同一シードで
同一列になることも確認する。実在しない場合は NOT AVAILABLE と報告する。

決定論的でないとドキュメントに明記されている関数 (now 系・乱数 ID 生成系など)
は EXCLUDED に理由付きで列挙し、比較対象から外す。

Usage:
  python test/determinism.py <path-to-sqlite_everything.dll>

Exit code: 0 when nothing failed, 1 otherwise.
"""
import json
import os
import sqlite3
import subprocess
import sys


# ---------------------------------------------------------------------------
# 比較対象: 同じ引数なら同じ結果になるはずの関数
# (式は SQL リテラルのみで構成し、外部状態に依存しない)
# ---------------------------------------------------------------------------
DETERMINISTIC_CASES = [
    ("rand_int 基本", "rand_int('abc', 1, 100)"),
    ("rand_int 負の範囲", "rand_int('seed', -50, 50)"),
    ("rand_int 逆順の境界", "rand_int('abc', 100, 1)"),
    ("rand_float 基本", "rand_float('abc')"),
    ("rand_float 別シード", "rand_float('xyz')"),
    ("rand_hex 4 バイト", "rand_hex('abc', 4)"),
    ("rand_hex 16 バイト", "rand_hex('seed', 16)"),
    ("rand_normal 標準正規", "rand_normal('abc', 0, 1)"),
    ("rand_password 8 文字", "rand_password('abc', 8)"),
    ("rand_shuffle 3 要素", "rand_shuffle('abc', 'a,b,c')"),
    ("rand_choice 3 要素", "rand_choice('abc', 'a,b,c')"),
    ("rand_bool p=0.5", "rand_bool('abc', 0.5)"),
    ("cuid2 シード seed", "cuid2('seed')"),
    ("cuid2 シード hello-world", "cuid2('hello-world')"),
    ("hash_rand abc", "hash_rand('abc')"),
    ("hash_rand 空文字", "hash_rand('')"),
]

# ---------------------------------------------------------------------------
# 除外リスト: 非決定論的とドキュメントに明記されている関数
# (docs/REFERENCE.md / API.md / INTEGRATION.md の記述に基づく)
# ---------------------------------------------------------------------------
EXCLUDED = [
    ("uuid4", "乱数部を持つ UUIDv4 (毎回異なる)"),
    ("uuid7", "現在ミリ秒 + 乱数部を持つ UUIDv7 (毎回異なる)"),
    ("gen_random_uuid", "乱数から生成する UUID (毎回異なる)"),
    ("ulid", "現在ミリ秒を埋め込む ULID。プロセス内で単調増加 (毎回異なる)"),
    ("nanoid", "非 OS エントロピーによるランダム NanoID (毎回異なる)"),
    ("ksuid", "エポック秒 + 16 バイト乱数の KSUID (毎回異なる)"),
    ("objectid", "5 バイト乱数 + プロセス内カウンタを持つ ObjectId (毎回異なる)"),
    ("snowflake", "現在ミリ秒を埋め込む Snowflake ID (時刻で変化)"),
    ("now", "現在時刻 (時計に依存)"),
    ("now_unix", "現在の Unix 時刻 (時計に依存、毎行再評価)"),
    ("random", "SQLite の乱数 (毎回異なる)"),
    ("randomblob", "SQLite の乱数 BLOB (毎回異なる)"),
]

# シード付き乱数 API の候補名 (実在すれば同一シードで同一列を検証する)
SEED_FUNCTIONS = ("rand_seed", "seed", "srand", "setseed", "random_seed")


def connect(dll):
    """1 つの独立した in-memory 接続に拡張をロードして返す。"""
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    try:
        con.load_extension(dll)
    finally:
        con.enable_load_extension(False)
    return con


def available_functions(con):
    return {row[0] for row in con.execute("select name from pragma_function_list")}


def normalize(value):
    """比較用に型情報込みの安定した表現へ変換する。"""
    if isinstance(value, bytes):
        return {"type": "bytes", "value": value.hex()}
    if isinstance(value, float):
        # 浮動小数は repr で厳密比較 (決定論的なら完全一致するはず)
        return {"type": "float", "value": repr(value)}
    if value is None:
        return {"type": "null", "value": None}
    return {"type": type(value).__name__, "value": str(value)}


def display(norm):
    if norm is None:
        return "<missing>"
    if norm["type"] == "bytes":
        return f"bytes:{norm['value']}"
    if norm["type"] == "float":
        return f"float:{norm['value']}"
    if norm["type"] == "null":
        return "NULL"
    return f"{norm['type']}:{norm['value']}"


def evaluate(con, expr):
    """式を評価し、正規化した結果を返す。エラーは内容を保持して返す。"""
    try:
        row = con.execute(f"select {expr}").fetchone()
        return normalize(row[0])
    except sqlite3.Error as exc:
        return {"type": "error", "value": str(exc)}


def evaluate_all(dll):
    """1 接続で全ケースを評価し {ケース名: 正規化値} を返す。"""
    con = connect(dll)
    out = {}
    for name, expr in DETERMINISTIC_CASES:
        out[name] = evaluate(con, expr)
    con.close()
    return out


def run_worker(dll):
    """子プロセスモード: 全ケースを評価して JSON を標準出力へ出す。"""
    result = evaluate_all(dll)
    sys.stdout.write(json.dumps(result, ensure_ascii=True))
    return 0


def run_subprocess(dll):
    proc = subprocess.run(
        [sys.executable, os.path.abspath(__file__), dll, "--worker"],
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"worker failed (exit {proc.returncode}): {proc.stderr.strip()}"
        )
    return json.loads(proc.stdout)


def run_seeded_check(dll):
    """シード付き乱数 API が実在すれば同一シードで同一列を確認する。"""
    con = connect(dll)
    names = available_functions(con)
    present = [n for n in SEED_FUNCTIONS if n in names]
    if not present:
        print("シード付き乱数: NOT AVAILABLE (rand_seed 等のシード API はこの DLL に無い)")
        con.close()
        return None
    results = []
    for fn in present:
        # 2 つの独立接続で同一シードを設定し、続く乱数列を比較する
        seqs = []
        for _ in range(2):
            c = connect(dll)
            try:
                c.execute(f"select {fn}(42)")
                seq = [c.execute("select rand_int('x', 0, 1000000)").fetchone()[0] for _ in range(5)]
            except sqlite3.Error as exc:
                seq = [f"ERROR: {exc}"]
            c.close()
            seqs.append(seq)
        ok = seqs[0] == seqs[1]
        results.append((fn, ok, seqs))
        print(f"シード付き乱数 {fn}(42): {'PASS' if ok else 'FAIL'}")
        if not ok:
            print(f"  接続1: {seqs[0]}")
            print(f"  接続2: {seqs[1]}")
    con.close()
    return all(ok for _, ok, _ in results)


def main(argv):
    if len(argv) < 2:
        sys.exit(f"usage: {os.path.basename(argv[0])} <path-to-sqlite_everything.dll> [--worker]")
    dll = argv[1]
    if not os.path.exists(dll):
        sys.exit(f"DLL not found: {dll}")
    if "--worker" in argv[2:]:
        return run_worker(dll)

    print(f"DLL: {dll}")
    print(f"比較対象: {len(DETERMINISTIC_CASES)} ケース x 4 系統 (conn-A/conn-B/proc-1/proc-2)\n")

    # 同一プロセス内の独立した 2 接続
    conn_a = evaluate_all(dll)
    conn_b = evaluate_all(dll)
    # 別プロセスの 2 起動
    proc_1 = run_subprocess(dll)
    proc_2 = run_subprocess(dll)

    sources = [
        ("conn-A", conn_a),
        ("conn-B", conn_b),
        ("proc-1", proc_1),
        ("proc-2", proc_2),
    ]

    passed = 0
    failed = 0
    skipped = 0
    failures = []
    for name, _expr in DETERMINISTIC_CASES:
        values = {}
        for label, data in sources:
            if name not in data:
                values[label] = None
            elif data[name]["type"] == "error" and "no such function" in data[name]["value"]:
                values[label] = None
            else:
                values[label] = data[name]

        if any(v is None for v in values.values()):
            skipped += 1
            print(f"SKIP {name}: DLL に関数が無い")
            continue

        distinct = {display(v) for v in values.values()}
        if len(distinct) == 1:
            passed += 1
            print(f"PASS {name} = {display(values['conn-A'])}")
        else:
            failed += 1
            failures.append(name)
            print(f"FAIL {name}")
            for label, _ in sources:
                print(f"    {label}: {display(values[label])}")

    print()
    print("除外リスト (非決定論的と明記されているため比較しない):")
    for fn_name, reason in EXCLUDED:
        print(f"  - {fn_name}: {reason}")

    seeded = run_seeded_check(dll)

    print()
    print(f"集計: PASS={passed} FAIL={failed} SKIP={skipped} 合計={len(DETERMINISTIC_CASES)}")
    if seeded is not None:
        print(f"シード付き乱数: {'PASS' if seeded else 'FAIL'}")
    if failures:
        print("FAIL した関数: " + ", ".join(failures))
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.stdout.reconfigure(encoding="utf-8")
    except (AttributeError, OSError):
        pass
    sys.exit(main(sys.argv))
