"""統計系の関数・集約の統合テスト。

対象:
  集約      median, percentile, stddev, variance, mode, product,
            covar, corr, skewness, kurtosis, entropy_agg
  スカラー  list_mean, list_geomean, list_harmonic, list_rms,
            list_sum_squares, list_quantile, zscore, normalize_minmax,
            list_median, list_mode, list_variance, list_stddev, list_outliers

期待値は Python の statistics / math で独立に計算する。
拡張に存在しない関数はスキップし、最後に passed / skipped / failed を表示する。

Usage:
  python test/test_stats.py [path-to-sqlite_everything.dll]

DLL の探索順: 引数 -> 環境変数 SQLITE_EVERYTHING_DLL ->
<repo>/target/{release,debug}/sqlite_everything.dll ->
%TEMP%/opencode/sqlite-everything-target/release/sqlite_everything.dll
"""
import collections
import math
import os
import sqlite3
import statistics
import sys


def find_dll():
    if len(sys.argv) > 1:
        return sys.argv[1]
    env = os.environ.get("SQLITE_EVERYTHING_DLL")
    if env:
        return env
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    temp = os.environ.get("TEMP") or os.environ.get("TMP") or ""
    candidates = [
        os.path.join(root, "target", "release", "sqlite_everything.dll"),
        os.path.join(root, "target", "debug", "sqlite_everything.dll"),
        os.path.join(
            temp,
            "opencode",
            "sqlite-everything-target",
            "release",
            "sqlite_everything.dll",
        ),
    ]
    for path in candidates:
        if os.path.exists(path):
            return path
    return candidates[0]


DLL = find_dll()
if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

# 登録済み関数名の一覧 (SQLite >= 3.30)。取得できなければ None。
try:
    FUNCTIONS = {row[0] for row in con.execute("pragma function_list")}
except sqlite3.OperationalError:
    FUNCTIONS = None

passed = 0
skipped = 0
failed = []


def record(label, got, expected, tol=1e-9):
    """1 アサーション分の結果を判定して集計する。"""
    global passed
    if expected is None:
        ok = got is None
    elif isinstance(expected, str):
        ok = got == expected
    else:
        ok = got is not None and math.isclose(got, expected, rel_tol=tol, abs_tol=tol)
    if ok:
        passed += 1
    else:
        failed.append((label, expected, got))


def skip(label, needs):
    """必要な関数が無ければスキップとして記録し True を返す。"""
    global skipped
    if FUNCTIONS is None:
        return False
    missing = [name for name in needs if name not in FUNCTIONS]
    if not missing:
        return False
    skipped += 1
    print(f"SKIP  {label}  (missing: {', '.join(missing)})")
    return True


def guard_old_sqlite(label, exc):
    """pragma function_list が無い古い SQLite 向け: no such function はスキップ。"""
    global skipped
    if "no such function" in str(exc):
        skipped += 1
        print(f"SKIP  {label}  ({exc})")
        return True
    return False


def check(sql, expected, needs=(), tol=1e-9, label=None):
    """スカラー式を 1 つ評価して期待値と比較する。"""
    label = label or sql
    if skip(label, needs):
        return
    try:
        got = con.execute(sql).fetchone()[0]
    except sqlite3.OperationalError as exc:
        if guard_old_sqlite(label, exc):
            return
        raise
    record(label, got, expected, tol)


def aggregate(expr, values):
    """一時テーブル _t に values を入れて集約式 expr を評価する。"""
    con.execute("create temp table if not exists _t(x)")
    con.execute("delete from _t")
    con.executemany("insert into _t values (?)", [(v,) for v in values])
    return con.execute(f"select {expr} from _t").fetchone()[0]


def check_agg(expr, values, expected, needs=(), tol=1e-9, label=None):
    """集約を 1 回評価して期待値と比較する。"""
    label = label or f"{expr} over {values}"
    if skip(label, needs):
        return
    try:
        got = aggregate(expr, values)
    except sqlite3.OperationalError as exc:
        if guard_old_sqlite(label, exc):
            return
        raise
    record(label, got, expected, tol)


def check_xy(expr, xs, ys, expected, needs=(), tol=1e-9):
    """2 引数の集約 (covar, corr) を評価して比較する。"""
    label = f"{expr} over {list(zip(xs, ys))}"
    if skip(label, needs):
        return
    con.execute("create temp table if not exists _xy(x, y)")
    con.execute("delete from _xy")
    con.executemany("insert into _xy values (?, ?)", list(zip(xs, ys)))
    try:
        got = con.execute(f"select {expr} from _xy").fetchone()[0]
    except sqlite3.OperationalError as exc:
        if guard_old_sqlite(label, exc):
            return
        raise
    record(label, got, expected, tol)


# --- 独立計算用のヘルパー (statistics / math のみ使用) ------------------------
def percentile7(values, p):
    """線形補間 (type 7) のパーセンタイル。p は 0..100 にクランプ。"""
    ordered = sorted(values)
    p = min(max(p, 0.0), 100.0)
    if p == 0.0:
        return ordered[0]
    if p == 100.0:
        return ordered[-1]
    return statistics.quantiles(ordered, n=100, method="inclusive")[int(p) - 1]


def rms(values):
    return math.sqrt(math.fsum(v * v for v in values) / len(values))


def pearson(xs, ys):
    mx = statistics.fmean(xs)
    my = statistics.fmean(ys)
    num = math.fsum((x - mx) * (y - my) for x, y in zip(xs, ys))
    den = math.sqrt(
        math.fsum((x - mx) ** 2 for x in xs) * math.fsum((y - my) ** 2 for y in ys)
    )
    return num / den


def adjusted_skewness(values):
    """Excel SKEW と同じ調整済み Fisher-Pearson 歪度。"""
    n = len(values)
    m = statistics.fmean(values)
    m2 = math.fsum((x - m) ** 2 for x in values) / n
    m3 = math.fsum((x - m) ** 3 for x in values) / n
    return (m3 / m2 ** 1.5) * math.sqrt(n * (n - 1)) / (n - 2)


def adjusted_excess_kurtosis(values):
    """Excel KURT と同じ調整済み Fisher 過剰尖度。"""
    n = len(values)
    m = statistics.fmean(values)
    m2 = math.fsum((x - m) ** 2 for x in values) / n
    m4 = math.fsum((x - m) ** 4 for x in values) / n
    g2 = m4 / m2 ** 2 - 3
    return (n - 1) * ((n + 1) * g2 + 6) / ((n - 2) * (n - 3))


def shannon_bits(values):
    counts = collections.Counter(values)
    n = len(values)
    return -math.fsum((c / n) * math.log2(c / n) for c in counts.values())


def tukey_outliers(values):
    """Q1-1.5*IQR .. Q3+1.5*IQR の外側を元の順序で '|' 連結。"""
    q1 = percentile7(values, 25)
    q3 = percentile7(values, 75)
    iqr = q3 - q1
    low, high = q1 - 1.5 * iqr, q3 + 1.5 * iqr
    return "|".join(str(x) for x in values if x < low or x > high)


# --- 集約: 基本統計 ----------------------------------------------------------
NUM = [1, 2, 3, 4, 10]

check_agg("median(x)", NUM, statistics.median(NUM), needs=["median"])
check_agg("median(x)", [1, 2, 3, 4], statistics.median([1, 2, 3, 4]), needs=["median"])
check_agg("median(x)", [None, 1, None, 3], statistics.median([1, 3]), needs=["median"])
check_agg("median(x)", [None], None, needs=["median"], label="median of empty group")

check_agg("percentile(x, 25)", NUM, percentile7(NUM, 25), needs=["percentile"])
check_agg("percentile(x, 50)", NUM, percentile7(NUM, 50), needs=["percentile"])
check_agg("percentile(x, 90)", NUM, percentile7(NUM, 90), needs=["percentile"])
check_agg(
    "percentile(x, 150)", NUM, max(NUM), needs=["percentile"], label="percentile clamp 150"
)
check_agg(
    "percentile(x, NULL)",
    NUM,
    statistics.median(NUM),
    needs=["percentile"],
    label="percentile default p=50",
)

check_agg("stddev(x)", NUM, statistics.stdev(NUM), needs=["stddev"])
check_agg("variance(x)", NUM, statistics.variance(NUM), needs=["variance"])
check_agg("stddev(x)", [5], None, needs=["stddev"], label="stddev n=1 is NULL")

check_agg("mode(x)", ["a", "b", "b", "c"], statistics.mode(["a", "b", "b", "c"]), needs=["mode"])
check_agg("mode(x)", [2, 2, 3], statistics.mode([2, 2, 3]), needs=["mode"])
check(
    "select typeof(mode(x)) from (select 1 x union all select 1 union all select '1')",
    "integer",
    needs=["mode"],
    label="mode keeps the original type",
)

check_agg("product(x)", [2, 3, 4], math.prod([2, 3, 4]), needs=["product"])
check_agg("product(x)", [2, 0, 4], math.prod([2, 0, 4]), needs=["product"])
check_agg("product(x)", [None, 2], math.prod([2]), needs=["product"])
check_agg("product(x)", [None], None, needs=["product"], label="product of empty group")

# --- 集約: 二変量と高次モーメント --------------------------------------------
X = [1.0, 2.0, 3.0]
Y = [2.0, 4.0, 6.0]
_mx, _my = statistics.fmean(X), statistics.fmean(Y)
_cov = math.fsum((x - _mx) * (y - _my) for x, y in zip(X, Y)) / (len(X) - 1)
check_xy("covar(x, y)", X, Y, _cov, needs=["covar"])
check_xy("corr(x, y)", X, Y, pearson(X, Y), needs=["corr"])
check_xy("corr(x, y)", X, [6.0, 4.0, 2.0], pearson(X, [6.0, 4.0, 2.0]), needs=["corr"])

SKEWED = [1.0, 2.0, 3.0, 10.0]
check_agg("skewness(x)", SKEWED, adjusted_skewness(SKEWED), needs=["skewness"])
check_agg(
    "kurtosis(x)", SKEWED, adjusted_excess_kurtosis(SKEWED), needs=["kurtosis"]
)

CAT = ["a", "a", "b", "b"]
check_agg("entropy_agg(x)", CAT, shannon_bits(CAT), needs=["entropy_agg"])
check_agg(
    "entropy_agg(x)",
    ["a", "b", "c", "d"],
    shannon_bits(["a", "b", "c", "d"]),
    needs=["entropy_agg"],
)

# --- スカラー: 平均系 --------------------------------------------------------
L = [1.0, 2.0, 3.0, 4.0]

check("select list_mean('1,2,3,4')", statistics.mean(L), needs=["list_mean"])
check("select list_mean(' 2 , 4 ')", statistics.mean([2, 4]), needs=["list_mean"])
check(
    "select list_mean('1,x,3')",
    statistics.mean([1, 3]),
    needs=["list_mean"],
    label="list_mean skips invalid entries",
)
check(
    "select list_geomean('4,9')",
    statistics.geometric_mean([4, 9]),
    needs=["list_geomean"],
)
check(
    "select list_geomean('4,9,-1,0')",
    statistics.geometric_mean([4, 9]),
    needs=["list_geomean"],
    label="list_geomean ignores non-positive",
)
check(
    "select list_harmonic('2,4')",
    statistics.harmonic_mean([2, 4]),
    needs=["list_harmonic"],
)
check("select list_rms('3,4')", rms([3, 4]), needs=["list_rms"])
check("select list_rms('-3')", rms([-3]), needs=["list_rms"])
check(
    "select list_sum_squares('1,2,3')",
    math.fsum(v * v for v in [1, 2, 3]),
    needs=["list_sum_squares"],
)

# --- スカラー: 分位点・標準化 ------------------------------------------------
Q = [0.0, 10.0, 20.0, 30.0]

check("select list_quantile('0,10,20,30', 25)", percentile7(Q, 25), needs=["list_quantile"])
check("select list_quantile('0,10,20,30', 50)", percentile7(Q, 50), needs=["list_quantile"])
check("select list_quantile('0,10,20,30', 100)", percentile7(Q, 100), needs=["list_quantile"])
check(
    "select list_quantile('0,10,20,30', 150)",
    percentile7(Q, 150),
    needs=["list_quantile"],
    label="list_quantile clamps p",
)

check("select zscore(12, 10, 2)", (12 - 10) / 2, needs=["zscore"])
check("select zscore(5, 10, 0)", 0.0, needs=["zscore"], label="zscore zero spread")
check(
    "select normalize_minmax(5, 0, 10)",
    (5 - 0) / (10 - 0),
    needs=["normalize_minmax"],
)
check(
    "select normalize_minmax(5, 3, 3)",
    0.0,
    needs=["normalize_minmax"],
    label="normalize_minmax zero range",
)

# --- スカラー: 中央値・最頻値・ばらつき・外れ値 ------------------------------
check("select list_median('1,2,3,4')", statistics.median([1, 2, 3, 4]), needs=["list_median"])
check("select list_median('3,1,2')", statistics.median([3, 1, 2]), needs=["list_median"])
check("select list_mode('1,2,2,3')", statistics.mode([1, 2, 2, 3]), needs=["list_mode"])
check(
    "select list_stddev('1,2,3,4')",
    statistics.stdev([1, 2, 3, 4]),
    needs=["list_stddev"],
)
check(
    "select list_variance('1,2,3,4')",
    statistics.variance([1, 2, 3, 4]),
    needs=["list_variance"],
)
check(
    "select list_stddev('2,2,2')",
    statistics.stdev([2, 2, 2]),
    needs=["list_stddev"],
    label="list_stddev constant list",
)

OUT = [1.0, 2.0, 3.0, 4.0, 100.5]
check(
    f"select list_outliers('{','.join(str(v) for v in OUT)}')",
    tukey_outliers(OUT),
    needs=["list_outliers"],
)
check(
    "select list_outliers('1,2,3,4')",
    tukey_outliers([1.0, 2.0, 3.0, 4.0]),
    needs=["list_outliers"],
    label="list_outliers none",
)
check(
    "select list_outliers('1,2')",
    None,
    needs=["list_outliers"],
    label="list_outliers n<4 is NULL",
)

# --- NULL とエッジケース ----------------------------------------------------
check("select list_mean(NULL)", None, needs=["list_mean"])
check("select list_quantile('1,2,3', NULL)", None, needs=["list_quantile"])
check("select zscore(NULL, 0, 1)", None, needs=["zscore"])
check("select normalize_minmax(1, NULL, 2)", None, needs=["normalize_minmax"])
check("select list_geomean('-1,0')", None, needs=["list_geomean"])
check("select list_harmonic('-2')", None, needs=["list_harmonic"])
check("select list_mode('')", None, needs=["list_mode"])

print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
for label, expected, got in failed:
    print(f"FAIL  {label}\n   expected: {expected!r}\n   got:      {got!r}")
sys.exit(1 if failed else 0)
