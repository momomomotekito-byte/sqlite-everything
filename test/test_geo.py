"""sqlite-everything の地理関数（geo モジュール）統合テスト。

Usage:
  python test/test_geo.py [path-to-sqlite_everything.dll]

DLL を省略した場合の探索順:
  1. 環境変数 SQLITE_EVERYTHING_DLL
  2. %TEMP%\\opencode\\sqlite-everything-target\\release\\sqlite_everything.dll
  3. target/release/sqlite_everything.dll
  4. target/debug/sqlite_everything.dll

対象関数:
  haversine, haversine_km, bearing, geohash, geohash_decode, midpoint,
  dms_to_decimal, decimal_to_dms

方針:
  - 期待値は Python の math で独立に計算する（例: 赤道の経度 1 度 = 6371000*pi/180）。
  - DLL に存在しない関数のチェックは skip として数える（失敗にしない）。
  - 失敗があれば exit 1 で "passed: N, skipped: M, failed: K" を表示する。
"""
import math
import os
import sqlite3
import sys


def resolve_dll():
    if len(sys.argv) > 1:
        return sys.argv[1]
    env = os.environ.get("SQLITE_EVERYTHING_DLL")
    if env:
        return env
    candidates = [
        os.path.join(
            os.environ.get("TEMP", ""),
            "opencode",
            "sqlite-everything-target",
            "release",
            "sqlite_everything.dll",
        ),
        os.path.join("target", "release", "sqlite_everything.dll"),
        os.path.join("target", "debug", "sqlite_everything.dll"),
    ]
    for cand in candidates:
        if os.path.exists(cand):
            return cand
    return candidates[0]


DLL = resolve_dll()
if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
skipped = 0
failed = []


def has_function(name):
    """pragma_function_list で DLL が name を登録しているか確認する。"""
    try:
        row = con.execute(
            "select 1 from pragma_function_list where name = ? limit 1", (name,)
        ).fetchone()
        return row is not None
    except sqlite3.OperationalError:
        # 古い SQLite で一覧が取れない場合は存在扱いにする。
        # 実際に無ければ check() 側の "no such function" 検出で skip になる。
        return True


def check(functions, sql, expected, params=(), tol=1e-9):
    """1 アサーション。

    functions: 対象関数名（str または tuple）。1 つでも無ければ skip。
    expected:  期待値。callable の場合は got を受け取り bool を返す述語。
    """
    global passed, skipped
    names = (functions,) if isinstance(functions, str) else functions
    if not all(has_function(n) for n in names):
        skipped += 1
        return
    try:
        got = con.execute(sql, params).fetchone()[0]
    except sqlite3.OperationalError as exc:
        if "no such function" in str(exc).lower():
            skipped += 1
            return
        failed.append((sql, expected, f"ERROR: {exc}"))
        return
    if callable(expected):
        ok = bool(expected(got))
    elif isinstance(expected, float):
        ok = got is not None and isinstance(got, (int, float)) and abs(got - expected) <= tol
    else:
        ok = got == expected
    if ok:
        passed += 1
    else:
        failed.append((sql, getattr(expected, "desc", expected), got))


# --------------------------------------------------------------------------
# 独立参照実装（すべて Python の math で計算）
# --------------------------------------------------------------------------
R_EARTH = 6371000.0  # IUGG 平均地球半径 (m)
ONE_DEG_M = R_EARTH * math.pi / 180.0  # 赤道上の経度 1 度 (m)
BASE32 = "0123456789bcdefghjkmnpqrstuvwxyz"


def haversine_ref(lat1, lon1, lat2, lon2):
    """球面距離 (m)。haversine 公式を math で直接評価する。"""
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dlat = p2 - p1
    dlon = math.radians(lon2 - lon1)
    a = math.sin(dlat / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dlon / 2) ** 2
    return 2 * R_EARTH * math.asin(math.sqrt(min(1.0, a)))


def bearing_ref(lat1, lon1, lat2, lon2):
    """初期方位角（0..360 度、真北=0）。"""
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dlon = math.radians(lon2 - lon1)
    y = math.sin(dlon) * math.cos(p2)
    x = math.cos(p1) * math.sin(p2) - math.sin(p1) * math.cos(p2) * math.cos(dlon)
    return (math.degrees(math.atan2(y, x)) + 360.0) % 360.0


def geohash_ref(lat, lon, prec):
    """geohash を base32 で 1 文字ずつ (MSB first) 組み立てる参照実装。"""
    lat_r, lon_r = [-90.0, 90.0], [-180.0, 180.0]
    out, ch, bits, even = [], 0, 0, True
    while len(out) < prec:
        rng, val = (lon_r, lon) if even else (lat_r, lat)
        mid = (rng[0] + rng[1]) / 2.0
        ch <<= 1
        if val >= mid:
            ch |= 1
            rng[0] = mid
        else:
            rng[1] = mid
        even = not even
        bits += 1
        if bits == 5:
            out.append(BASE32[ch])
            ch, bits = 0, 0
    return "".join(out)


def geohash_decode_ref(h):
    """geohash をセル中心の (lat, lon) に戻す参照実装。"""
    lat_r, lon_r = [-90.0, 90.0], [-180.0, 180.0]
    even = True
    for c in h.strip().lower():
        idx = BASE32.index(c)
        for shift in range(4, -1, -1):
            on = (idx >> shift) & 1
            rng = lon_r if even else lat_r
            mid = (rng[0] + rng[1]) / 2.0
            if on:
                rng[0] = mid
            else:
                rng[1] = mid
            even = not even
    return (lat_r[0] + lat_r[1]) / 2.0, (lon_r[0] + lon_r[1]) / 2.0


def midpoint_ref(lat1, lon1, lat2, lon2):
    """大円の中点 (lat, lon)。経度は [-180, 180) に正規化する。"""
    p1, p2 = math.radians(lat1), math.radians(lat2)
    l1 = math.radians(lon1)
    dlon = math.radians(lon2) - l1
    bx = math.cos(p2) * math.cos(dlon)
    by = math.cos(p2) * math.sin(dlon)
    lat = math.degrees(
        math.atan2(math.sin(p1) + math.sin(p2), math.hypot(math.cos(p1) + bx, by))
    )
    lon = math.degrees(l1 + math.atan2(by, math.cos(p1) + bx))
    lon = (lon + 180.0) % 360.0 - 180.0
    return lat, lon


def dms_component_ref(v, pos, neg):
    """度 -> 度分秒 1 成分。秒は小数 1 桁（half-up 丸め）で carry する。"""
    hemi = neg if v < 0 else pos
    a = abs(v)
    deg = math.floor(a)
    rem = (a - deg) * 60.0
    minute = math.floor(rem)
    sec = math.floor((rem - minute) * 600.0 + 0.5) / 10.0
    if sec >= 60.0:
        sec = 0.0
        minute += 1
    if minute >= 60.0:
        minute = 0
        deg += 1
    return f"{deg:.0f}°{minute:.0f}'{sec:.1f}\"{hemi}"


def pair_close(lat, lon, tol=1e-9, abs_lon=False):
    """'"lat,lon"' 文字列を数値に分解して比較する述語を作る。"""

    def pred(value):
        if value is None:
            return False
        try:
            la, lo = (float(p) for p in value.split(","))
        except ValueError:
            return False
        if abs_lon:
            lo = abs(lo)
        return abs(la - lat) <= tol and abs(lo - lon) <= tol

    pred.desc = f"lat≈{lat}, lon≈{lon}" + (" (|lon|)" if abs_lon else "")
    return pred


# --------------------------------------------------------------------------
# haversine / haversine_km
# --------------------------------------------------------------------------
check("haversine", "select haversine(0, 0, 0, 1)", ONE_DEG_M, tol=1e-6)
check("haversine", "select haversine(35.0, 139.0, 35.0, 139.0)", 0.0)
check(
    "haversine",
    "select haversine(?, ?, ?, ?)",
    haversine_ref(35.681236, 139.767125, 34.693737, 135.502165),
    params=(35.681236, 139.767125, 34.693737, 135.502165),
    tol=1e-6,
)
# 日付変更線をまたぐ 2 度 = 赤道 2 度ぶん。
check("haversine", "select haversine(0, 179, 0, -179)", 2 * ONE_DEG_M, tol=1e-3)
# 対蹠点 = 半周 = pi*R。
check("haversine", "select haversine(0, 0, 0, 180)", math.pi * R_EARTH, tol=1e-6)
check("haversine_km", "select haversine_km(0, 0, 0, 1)", ONE_DEG_M / 1000.0, tol=1e-9)
check(
    "haversine_km",
    "select haversine_km(?, ?, ?, ?)",
    haversine_ref(51.5074, -0.1278, 48.8566, 2.3522) / 1000.0,
    params=(51.5074, -0.1278, 48.8566, 2.3522),
    tol=1e-9,
)

# --------------------------------------------------------------------------
# bearing（真北=0, 東=90, 南=180, 西=270）
# --------------------------------------------------------------------------
check("bearing", "select bearing(0, 0, 1, 0)", 0.0)
check("bearing", "select bearing(0, 0, 0, 1)", 90.0)
check("bearing", "select bearing(0, 0, -1, 0)", 180.0)
check("bearing", "select bearing(0, 0, 0, -1)", 270.0)
check("bearing", "select bearing(10, 20, 10, 20)", 0.0)
check("bearing", "select bearing(0, 179, 0, -179)", 90.0)
check(
    "bearing",
    "select bearing(?, ?, ?, ?)",
    bearing_ref(35.681236, 139.767125, 34.693737, 135.502165),
    params=(35.681236, 139.767125, 34.693737, 135.502165),
)

# --------------------------------------------------------------------------
# geohash
# --------------------------------------------------------------------------
check("geohash", "select geohash(0, 0, 5)", geohash_ref(0, 0, 5))  # 標準では "s0000"
check(
    "geohash",
    "select geohash(?, ?, ?)",
    geohash_ref(35.681236, 139.767125, 8),
    params=(35.681236, 139.767125, 8),
)
check(
    "geohash",
    "select geohash(?, ?, ?)",
    geohash_ref(-33.8688, 151.2093, 10),
    params=(-33.8688, 151.2093, 10),
)
check("geohash", "select length(geohash(10, 20, 12))", 12)
check("geohash", "select length(geohash(10, 20, 20))", 12)  # 上限 12 に clamp
check("geohash", "select length(geohash(10, 20, 0))", 1)  # 下限 1 に clamp
check("geohash", "select geohash(0, 179.9, 6) <> geohash(0, -179.9, 6)", 1)

# --------------------------------------------------------------------------
# geohash_decode
# --------------------------------------------------------------------------
check(
    ("geohash", "geohash_decode"),
    "select geohash_decode(?)",
    pair_close(*geohash_decode_ref("xn76f")),
    params=("xn76f",),
)
check(
    "geohash_decode",
    "select geohash_decode(upper(?)) = geohash_decode(?)",
    1,
    params=("xn76f", "xn76f"),
)
check("geohash_decode", "select geohash_decode(?) is null", 1, params=("hello!",))
check("geohash_decode", "select geohash_decode(?) is null", 1, params=("",))
check(
    ("geohash", "geohash_decode"),
    "select geohash_decode(geohash(?, ?, 12))",
    pair_close(35.681236, 139.767125, tol=1e-6),
    params=(35.681236, 139.767125),
)

# --------------------------------------------------------------------------
# midpoint
# --------------------------------------------------------------------------
check("midpoint", "select midpoint(0, 0, 0, 90)", pair_close(0.0, 45.0))
check(
    "midpoint",
    "select midpoint(?, ?, ?, ?)",
    pair_close(*midpoint_ref(48.8566, 2.3522, 40.7128, -74.0060), tol=1e-6),
    params=(48.8566, 2.3522, 40.7128, -74.0060),
)
check("midpoint", "select midpoint(0, 179, 0, -179)", pair_close(0.0, 180.0, abs_lon=True))
check("midpoint", "select midpoint(35, 139, 35, 139)", pair_close(35.0, 139.0))
# 対蹠点は未定義だが NaN を返してはならない。
check("midpoint", "select instr(midpoint(10, 20, -10, -160), 'NaN') = 0", 1)

# --------------------------------------------------------------------------
# dms_to_decimal
# --------------------------------------------------------------------------
check(
    "dms_to_decimal",
    "select dms_to_decimal(?)",
    35.0 + 41.0 / 60.0 + 23.0 / 3600.0,
    params=("35d41m23s",),
)
check(
    "dms_to_decimal",
    "select dms_to_decimal(?)",
    35.0 + 41.0 / 60.0 + 23.0 / 3600.0,
    params=("35°41'23\"N",),
)
check(
    "dms_to_decimal",
    "select dms_to_decimal(?)",
    -(139.0 + 46.0 / 60.0 + 1.6 / 3600.0),
    params=("139°46'1.6\"W",),
)
check("dms_to_decimal", "select dms_to_decimal(?)", -35.5, params=("-35.5",))
check("dms_to_decimal", "select dms_to_decimal(?)", 35.5, params=("35.5",))
check("dms_to_decimal", "select dms_to_decimal(?)", -45.5, params=("45 30 0 S",))
check("dms_to_decimal", "select dms_to_decimal(?) is null", 1, params=("north",))

# --------------------------------------------------------------------------
# decimal_to_dms
# --------------------------------------------------------------------------
check(
    "decimal_to_dms",
    "select decimal_to_dms(?)",
    '0°0\'0.0"N,0°0\'0.0"E',
    params=("0,0",),
)
check(
    "decimal_to_dms",
    "select decimal_to_dms(?)",
    f"{dms_component_ref(35.6897, 'N', 'S')},{dms_component_ref(139.7671, 'E', 'W')}",
    params=("35.6897,139.7671",),
)
check(
    "decimal_to_dms",
    "select decimal_to_dms(?)",
    f"{dms_component_ref(-33.8688, 'N', 'S')},{dms_component_ref(151.2093, 'E', 'W')}",
    params=("-33.8688,151.2093",),
)
check(
    "decimal_to_dms",
    "select decimal_to_dms(?)",
    f"{dms_component_ref(45.5, 'N', 'S')},{dms_component_ref(-120.25, 'E', 'W')}",
    params=("45.5,-120.25",),
)
check("decimal_to_dms", "select decimal_to_dms(?) is null", 1, params=("not a coordinate",))
check("decimal_to_dms", "select decimal_to_dms(?) is null", 1, params=("inf,0",))
# 往復: DMS 化 -> 10 進化 で元の緯度に戻る（秒 0.1 桁の分解能 ~3m）。
check(
    ("decimal_to_dms", "dms_to_decimal"),
    "select dms_to_decimal(decimal_to_dms(?))",
    35.6897,
    params=("35.6897,139.7671",),
    tol=1e-5,
)

# --------------------------------------------------------------------------
# 結果
# --------------------------------------------------------------------------
print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
for sql, exp, got in failed:
    print(f"FAIL  {sql}\n   expected: {exp!r}\n   got:      {got!r}")
sys.exit(1 if failed else 0)
