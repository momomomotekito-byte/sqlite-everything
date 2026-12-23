"""Scalability benchmark for the sqlite-everything extension (release DLL).

Measures, for n = 10k / 100k / (1M if affordable), each median of 3 runs:
  * bulk INSERT into hnsw_index (dim 16)
  * one KNN query on hnsw_index (k = 10)
  * vec_index point lookup (vec_id = ?) and full-table count(*)
and, on a fixed 100k rows, the cost of applying the scalar functions
slugify / sha256 / json_pretty.

Then it reports how time grows as rows double (x2 rows -> time ratio).
A ratio >= 4x for a doubling is flagged as a possible quadratic blow-up.

This is a measurement report, not a pass/fail test.

Usage:
  python test/scale_bench.py <path-to-sqlite_everything.dll>
"""
import json
import math
import random
import sqlite3
import statistics
import struct
import sys
import time

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_DLL
# Optional cap: python test/scale_bench.py <dll> <max_n>
MAX_N = int(sys.argv[2]) if len(sys.argv) > 2 else None

DIM = 16
K = 10
RUNS = 3
# Sizes to try. 1M is attempted only if the projected cost is affordable.
SIZES = [10_000, 100_000, 1_000_000]
# Skip a size if its projected insert time exceeds this budget (seconds).
TIME_BUDGET = 240.0
SCALAR_ROWS = 100_000
QUERY_REPS = 7  # per-query timing is tiny; repeat and take the median


def median_ms(fn, runs=RUNS):
    """Run fn `runs` times, return (median_seconds, all_seconds)."""
    samples = []
    for _ in range(runs):
        t0 = time.perf_counter()
        fn()
        samples.append(time.perf_counter() - t0)
    return statistics.median(samples), samples


def connect():
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    return con


def pack(vec):
    return struct.pack(f"<{DIM}f", *vec)


def make_rows(n, seed=1):
    rng = random.Random(seed)
    return [
        (i, pack([rng.uniform(-1, 1) for _ in range(DIM)]))
        for i in range(n)
    ]


def bench_size(n, rows):
    """Return a dict of median times (ms) for one row count."""
    res = {}

    # --- HNSW bulk insert ------------------------------------------------
    con = connect()

    def do_insert():
        con.execute("drop table if exists h")
        con.execute("create virtual table h using hnsw_index")
        con.executemany(
            "insert into h(vec_id, embedding) values (?, ?)", rows
        )

    # 10k / 100k: median of 3 builds (rows are reused). 1M: one build only,
    # since a full rebuild three times would blow the time budget.
    insert_runs = RUNS if n <= 100_000 else 1
    insert_med, _ = median_ms(do_insert, runs=insert_runs)
    res["hnsw_insert"] = insert_med
    res["hnsw_insert_runs"] = insert_runs
    con.commit()

    # --- HNSW KNN, one query (k = 10) ------------------------------------
    rng = random.Random(99)
    q = pack([rng.uniform(-1, 1) for _ in range(DIM)])
    sql_knn = (
        "select vec_id from h where embedding match ? "
        "order by distance limit ?"
    )
    cur = con.cursor()
    cur.execute(sql_knn, (q, K)).fetchall()  # warmup
    knn_samples = []
    for _ in range(QUERY_REPS):
        t0 = time.perf_counter()
        cur.execute(sql_knn, (q, K)).fetchall()
        knn_samples.append(time.perf_counter() - t0)
    res["hnsw_knn"] = statistics.median(knn_samples)
    con.close()

    # --- vec_index point lookup and count(*) ----------------------------
    con = connect()
    con.execute("create virtual table v using vec_index")
    con.executemany(
        "insert into v(vec_id, embedding) values (?, ?)", rows
    )
    con.commit()

    mid = rows[len(rows) // 2][0]
    sql_point = "select dim from v where vec_id = ?"

    def do_point():
        con.execute(sql_point, (mid,)).fetchone()

    point_med, _ = median_ms(do_point, runs=QUERY_REPS)
    res["vec_point"] = point_med

    def do_count():
        con.execute("select count(*) from v").fetchone()

    count_med, _ = median_ms(do_count)
    res["vec_count"] = count_med
    con.close()
    return res


def bench_scalars(n=SCALAR_ROWS):
    """Time slugify / sha256 / json_pretty applied to n rows."""
    con = connect()
    con.execute("create table t(id integer primary key, s text, j text)")
    rng = random.Random(3)
    words = ["Hello World", "Ünïcode Tëxt", "a-b_c.d", "123 abc", "Ｆｕｌｌ"]
    rows = []
    for i in range(n):
        s = f"{rng.choice(words)} {i}"
        j = json.dumps(
            {"id": i, "tags": ["x", "y", i % 7], "nested": {"v": i * 1.5}},
            ensure_ascii=False,
        )
        rows.append((i, s, j))
    con.executemany("insert into t(id, s, j) values (?, ?, ?)", rows)
    con.commit()

    out = {}
    for label, sql in (
        ("slugify", "select sum(length(slugify(s))) from t"),
        ("sha256", "select sum(length(sha256(s))) from t"),
        ("json_pretty", "select sum(length(json_pretty(j))) from t"),
    ):
        med, _ = median_ms(lambda sql=sql: con.execute(sql).fetchone())
        out[label] = med
    con.close()
    return out


def fmt_sec(s):
    if s >= 1.0:
        return f"{s:8.3f} s "
    return f"{s * 1000:8.3f} ms"


def main():
    print(f"DLL : {DLL}")
    print(f"dim={DIM}  k={K}  runs={RUNS}  scalar_rows={SCALAR_ROWS}")
    print()

    results = {}  # n -> dict
    prev_insert = None
    for n in SIZES:
        if MAX_N is not None and n > MAX_N:
            print(
                f"n={n:>9,}: スキップ（上限 {MAX_N:,} 指定。1M は 100k の実測から"
                f" 大幅な長時間化が見込まれ、時間予算内に収まらないため）"
            )
            continue
        if prev_insert is not None and n > 100_000:
            # doubling rows should at most scale the insert time linearly-ish;
            # project from the last measurement with a x10 per 10x-rows factor
            factor = n / 100_000
            projected = prev_insert * factor
            if projected > TIME_BUDGET:
                print(
                    f"n={n:>9,}: スキップ（100k の実測 {fmt_sec(prev_insert).strip()} から"
                    f" 推定 {projected:.0f} s > 予算 {TIME_BUDGET:.0f} s）"
                )
                continue
        print(f"n={n:>9,}: 計測中 ...", flush=True)
        rows = make_rows(n)
        try:
            res = bench_size(n, rows)
        except Exception as e:  # keep the report alive if a size is too heavy
            print(f"n={n:>9,}: 失敗 {type(e).__name__}: {e}")
            continue
        results[n] = res
        prev_insert = res["hnsw_insert"]
        print(
            f"n={n:>9,}: insert {fmt_sec(res['hnsw_insert'])} | "
            f"knn {fmt_sec(res['hnsw_knn'])} | "
            f"vec point {fmt_sec(res['vec_point'])} | "
            f"count {fmt_sec(res['vec_count'])}",
            flush=True,
        )
        del rows

    print()
    print("=== 実測値（各 3 回の中央値）===")
    cols = ["hnsw_insert", "hnsw_knn", "vec_point", "vec_count"]
    names = ["hnsw INSERT", "hnsw KNN(k=10)", "vec 点検索", "vec count(*)"]
    header = f"{'n':>9} | " + " | ".join(f"{x:>14}" for x in names)
    print(header)
    print("-" * len(header))
    for n in sorted(results):
        cells = " | ".join(f"{fmt_sec(results[n][c]):>14}" for c in cols)
        print(f"{n:>9,} | {cells}")

    print()
    print("=== スカラー関数（10 万行に適用、3 回の中央値）===")
    sc = bench_scalars()
    for k in ("slugify", "sha256", "json_pretty"):
        per = sc[k] / SCALAR_ROWS * 1e6
        print(f"{k:>12}: {fmt_sec(sc[k])}  ({per:.3f} µs/行)")

    print()
    print("=== 行数倍増に対する時間の伸び ===")
    print("指数 = log(時間比) / log(行数比)。1.0 で線形、2.0 で二次。")
    sizes = sorted(results)
    anomalies = []
    for metric, label in zip(cols, names):
        print(f"[{label}]")
        for a, b in zip(sizes, sizes[1:]):
            ta, tb = results[a][metric], results[b][metric]
            factor = b / a
            ratio = tb / ta if ta > 0 else float("inf")
            exponent = math.log(ratio) / math.log(factor) if ratio > 0 else float("inf")
            flag = ""
            if exponent >= 1.5:
                flag = "  <== 超線形（指数 >= 1.5、二次に近い）"
                anomalies.append((label, a, b, ratio, exponent))
            elif exponent >= 1.2:
                flag = "  <== やや超線形（線形より伸びが大きい）"
            print(
                f"  n {a:>9,} -> {b:>9,} (x{factor:.0f}): "
                f"{fmt_sec(ta).strip()} -> {fmt_sec(tb).strip()}  "
                f"= x{ratio:.2f}  指数 {exponent:.2f}{flag}"
            )

    print()
    if anomalies:
        print("=== 二次関数的な異常の疑い ===")
        for label, a, b, r, e in anomalies:
            print(f"  {label}: {a:,} -> {b:,} で x{r:.2f}（指数 {e:.2f}）")
    else:
        print("=== 二次関数的な異常なし（指数 1.5 未満）===")


if __name__ == "__main__":
    main()
