"""vec_index のチャンク全表走査（SCAN_CHUNK=256）の回帰テスト。

対象: src/modules/vector_vtab.rs の VecIndexCursor
  - 全表走査は vec_id のキー順で 256 行ずつ取得し、走査開始時の
    MIN(vec_id)/MAX(vec_id) を境界として固定する。
  - LIMIT で途中終了できる（残りチャンクを読まない）。
  - 走査中の xUpdate（DELETE / INSERT）と干渉しない。

使い方:
  python test/vector_scan.py <path-to-sqlite_everything.dll>

出力: シナリオごとの PASS/FAIL 表。FAIL 時は SQL・期待値・実測値を表示。
"""
import os
import sqlite3
import struct
import sys
import unicodedata

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    "target", "debug", "sqlite_everything.dll"
)

SCAN_CHUNK = 256

# (番号, タイトル, [ (ラベル, SQL, 期待, 実測), ... ])
results = []


def f32(*values):
    """embedding BLOB: 指定した f32 をリトルエンディアンで詰める。"""
    return struct.pack("<%df" % len(values), *values)


def emb(i):
    return f32(i, i + 0.5, -i, 0.25)


def load():
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    con.execute("CREATE VIRTUAL TABLE v USING vec_index")
    return con


def fill(con, n, start=1):
    rows = [(i, emb(i)) for i in range(start, start + n)]
    with con:
        con.executemany("INSERT INTO v(vec_id, embedding) VALUES (?, ?)", rows)


def run(number, title, fn):
    checks = []
    try:
        fn(checks)
    except Exception as exc:  # 例外も FAIL として記録する
        checks.append(
            ("例外", "-", "例外なし", "%s: %s" % (type(exc).__name__, exc))
        )
    results.append((number, title, checks))


# --- 1. チャンク境界 255/256/257 ------------------------------------------
def scenario_boundary(checks):
    for n in (255, 256, 257):
        con = load()
        fill(con, n)
        expected_ids = list(range(1, n + 1))
        checks.append((
            "count(*) n=%d" % n,
            "SELECT count(*) FROM v",
            n,
            con.execute("SELECT count(*) FROM v").fetchone()[0],
        ))
        got_ids = [r[0] for r in con.execute("SELECT vec_id FROM v")]
        checks.append((
            "全件取得 vec_id n=%d" % n,
            "SELECT vec_id FROM v",
            expected_ids,
            got_ids,
        ))
        got_rows = con.execute(
            "SELECT vec_id, embedding, dim FROM v ORDER BY vec_id"
        ).fetchall()
        checks.append((
            "全件取得 embedding/dim n=%d" % n,
            "SELECT vec_id, embedding, dim FROM v ORDER BY vec_id",
            [(i, emb(i), 4) for i in expected_ids],
            got_rows,
        ))
        con.close()


# --- 2. LIMIT 早期終了 ----------------------------------------------------
def scenario_limit(checks):
    con = load()
    total = 20000
    fill(con, total)
    checks.append((
        "20000 行格納",
        "SELECT count(*) FROM v",
        total,
        con.execute("SELECT count(*) FROM v").fetchone()[0],
    ))
    got = [r[0] for r in con.execute("SELECT vec_id FROM v LIMIT 10")]
    checks.append((
        "LIMIT 10 は昇順先頭 10 件",
        "SELECT vec_id FROM v LIMIT 10",
        list(range(1, 11)),
        got,
    ))
    got = [r[0] for r in con.execute("SELECT vec_id FROM v LIMIT 1")]
    checks.append((
        "LIMIT 1 は先頭 1 件",
        "SELECT vec_id FROM v LIMIT 1",
        [1],
        got,
    ))
    # チャンク境界をまたぐ LIMIT でも欠番・重複がない
    got = [r[0] for r in con.execute("SELECT vec_id FROM v LIMIT 257")]
    checks.append((
        "LIMIT 257（境界またぎ）",
        "SELECT vec_id FROM v LIMIT 257",
        list(range(1, 258)),
        got,
    ))
    con.close()


# --- 3. 走査中の全削除 ----------------------------------------------------
def scenario_delete_during_scan(checks):
    for n in (257, 1000):
        con = load()
        fill(con, n)
        cur = con.execute("DELETE FROM v")
        checks.append((
            "DELETE 全行 n=%d" % n,
            "DELETE FROM v",
            n,
            cur.rowcount,
        ))
        checks.append((
            "削除後 count n=%d" % n,
            "SELECT count(*) FROM v",
            0,
            con.execute("SELECT count(*) FROM v").fetchone()[0],
        ))
        # 再度走査しても空のまま（残骸なし）
        checks.append((
            "削除後の全件取得 n=%d" % n,
            "SELECT vec_id FROM v",
            [],
            con.execute("SELECT vec_id FROM v").fetchall(),
        ))
        con.close()


# --- 4. 走査中の挿入（自己ループしない） ---------------------------------
def scenario_insert_during_scan(checks):
    for n in (257, 1000):
        con = load()
        fill(con, n)
        con.execute("INSERT INTO v(embedding) SELECT embedding FROM v")
        got = con.execute("SELECT count(*) FROM v").fetchone()[0]
        checks.append((
            "自己挿入が 2 倍以内で停止 n=%d" % n,
            "INSERT INTO v(embedding) SELECT embedding FROM v",
            True,
            got <= 2 * n,
        ))
        checks.append((
            "自己挿入が挿入前以上 n=%d" % n,
            "SELECT count(*) FROM v",
            True,
            got >= n,
        ))
        # 走査開始時の上界で打ち切られるので、ちょうど 2 倍になる
        checks.append((
            "自己挿入はちょうど 2 倍 n=%d" % n,
            "SELECT count(*) FROM v",
            2 * n,
            got,
        ))
        # vec_id は一意で連番のまま（重複なし）
        ids = [r[0] for r in con.execute("SELECT vec_id FROM v")]
        checks.append((
            "自己挿入後も vec_id 一意 n=%d" % n,
            "SELECT vec_id FROM v",
            list(range(1, 2 * n + 1)),
            ids,
        ))
        con.close()


# --- 5. 空テーブル --------------------------------------------------------
def scenario_empty(checks):
    con = load()
    checks.append((
        "空 count(*)",
        "SELECT count(*) FROM v",
        0,
        con.execute("SELECT count(*) FROM v").fetchone()[0],
    ))
    checks.append((
        "空 LIMIT 1",
        "SELECT * FROM v LIMIT 1",
        [],
        con.execute("SELECT * FROM v LIMIT 1").fetchall(),
    ))
    checks.append((
        "空 点検索",
        "SELECT * FROM v WHERE vec_id = 1",
        [],
        con.execute("SELECT * FROM v WHERE vec_id = 1").fetchall(),
    ))
    con.close()


# --- 6. トランザクション中のロールバック ---------------------------------
def scenario_rollback(checks):
    n = 600
    con = load()
    fill(con, n)
    con.isolation_level = None  # 明示的に BEGIN/ROLLBACK を制御する
    con.execute("BEGIN")
    con.execute("DELETE FROM v")
    checks.append((
        "BEGIN 内の削除後 count",
        "BEGIN; DELETE FROM v; SELECT count(*) FROM v",
        0,
        con.execute("SELECT count(*) FROM v").fetchone()[0],
    ))
    con.execute("ROLLBACK")
    checks.append((
        "ROLLBACK 後 count",
        "ROLLBACK; SELECT count(*) FROM v",
        n,
        con.execute("SELECT count(*) FROM v").fetchone()[0],
    ))
    checks.append((
        "ROLLBACK 後 vec_id",
        "SELECT vec_id FROM v",
        list(range(1, n + 1)),
        [r[0] for r in con.execute("SELECT vec_id FROM v")],
    ))
    checks.append((
        "ROLLBACK 後 embedding",
        "SELECT embedding FROM v WHERE vec_id = 300",
        emb(300),
        con.execute("SELECT embedding FROM v WHERE vec_id = 300").fetchone()[0],
    ))
    con.close()


# --- 7. 点検索との併用（チャンク境界の id） ------------------------------
def scenario_point_lookup(checks):
    n = 700
    con = load()
    fill(con, n)
    full = {r[0]: (r[0], r[1], r[2])
            for r in con.execute("SELECT vec_id, embedding, dim FROM v")}
    for i in (1, 255, 256, 257, 258, 511, 512, 513, 700):
        got = con.execute(
            "SELECT vec_id, embedding, dim FROM v WHERE vec_id = ?", (i,)
        ).fetchall()
        checks.append((
            "点検索 vec_id=%d" % i,
            "SELECT vec_id, embedding, dim FROM v WHERE vec_id = %d" % i,
            [full[i]],
            got,
        ))
        got_rowid = con.execute(
            "SELECT dim FROM v WHERE rowid = ?", (i,)
        ).fetchone()
        checks.append((
            "rowid 検索 vec_id=%d" % i,
            "SELECT dim FROM v WHERE rowid = %d" % i,
            (4,),
            got_rowid,
        ))
    # 全表走査と点検索を交互に使っても状態が壊れない
    con.execute("SELECT vec_id FROM v LIMIT 257").fetchall()
    checks.append((
        "走査後の点検索",
        "SELECT vec_id FROM v WHERE vec_id = 256",
        [(256,)],
        con.execute("SELECT vec_id FROM v WHERE vec_id = 256").fetchall(),
    ))
    # 範囲外の点検索
    checks.append((
        "範囲外の点検索",
        "SELECT vec_id FROM v WHERE vec_id = 701",
        [],
        con.execute("SELECT vec_id FROM v WHERE vec_id = 701").fetchall(),
    ))
    con.close()


run(1, "境界 255/256/257 行の全件取得", scenario_boundary)
run(2, "LIMIT 早期終了 (20000 行)", scenario_limit)
run(3, "走査中の全削除", scenario_delete_during_scan)
run(4, "走査中の挿入（自己ループなし）", scenario_insert_during_scan)
run(5, "空テーブル", scenario_empty)
run(6, "トランザクション中のロールバック", scenario_rollback)
run(7, "点検索との併用（チャンク境界）", scenario_point_lookup)


def width(text):
    return sum(2 if unicodedata.east_asian_width(ch) in "WF" else 1 for ch in str(text))


def pad(text, size):
    text = str(text)
    return text + " " * (size - width(text))


def truncate(text, size):
    text = str(text)
    if width(text) <= size:
        return text
    out = ""
    used = 0
    for ch in text:
        w = 2 if unicodedata.east_asian_width(ch) in "WF" else 1
        if used + w > size - 1:
            break
        out += ch
        used += w
    return out + "…"


# --- 結果表 --------------------------------------------------------------
total_checks = 0
failed_checks = 0
for number, title, checks in results:
    bad = [c for c in checks if c[2] != c[3]]
    total_checks += len(checks)
    failed_checks += len(bad)
    status = "PASS" if not bad else "FAIL"
    print("%s %d. %s (%d/%d)" % (status, number, title, len(checks) - len(bad), len(checks)))

failed = [r for r in results if any(c[2] != c[3] for c in r[2])]
print()
print("PASS: %d  FAIL: %d  (チェック総数 %d)" % (
    total_checks - failed_checks, failed_checks, total_checks))
if failed:
    print()
    for number, title, checks in failed:
        print("=== 失敗詳細: %d. %s ===" % (number, title))
        for label, sql, expected, got in checks:
            if expected == got:
                continue
            print("- チェック : %s" % label)
            print("  SQL      : %s" % sql)
            print("  期待     : %s" % truncate(repr(expected), 200))
            print("  実測     : %s" % truncate(repr(got), 200))

sys.exit(1 if failed_checks else 0)
