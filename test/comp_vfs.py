#!/usr/bin/env python3
"""`comp` VFS（ページ単位 zlib 圧縮 VFS）のエンドツーエンドテスト。

使い方:
    python test/comp_vfs.py <sqlite_everything.dll のパス>

拡張を 1 回だけインメモリ接続へロードする。VFS 登録はプロセス全体に効くので、
以降は `file:<path>?vfs=comp` でどの接続からも使える。
"""

import os
import random
import shutil
import sqlite3
import struct
import sys
import tempfile
import traceback
import zlib

DLL = None
BOOT = None

PAGE = 4096
HDR = 40
MAGIC = b"SQCMP001"
FLAG_ZLIB = 0x1
RESULTS = []


# ---------------------------------------------------------------------------
# ハーネス
# ---------------------------------------------------------------------------

def boot():
    """拡張を一度だけロードし、接続を生かしたまま保持する。"""
    global BOOT
    if BOOT is None:
        BOOT = sqlite3.connect(":memory:")
        BOOT.enable_load_extension(True)
        BOOT.load_extension(DLL)
        BOOT.enable_load_extension(False)
    return BOOT


def uri(path):
    path = os.path.abspath(path).replace("\\", "/")
    return "file:" + path + "?vfs=comp"


def connect(path, **kwargs):
    boot()
    return sqlite3.connect(uri(path), uri=True, timeout=10, **kwargs)


def plain(path):
    return sqlite3.connect(path, timeout=10)


def check(name, fn, tmp):
    try:
        fn(tmp)
        RESULTS.append((name, True, ""))
        print("ok   " + name)
    except Exception as exc:  # noqa: BLE001 - テストでは全例外を記録する
        RESULTS.append((name, False, "%s: %s" % (type(exc).__name__, exc)))
        print("FAIL " + name + " -> " + RESULTS[-1][2])
        traceback.print_exc()


def assert_true(cond, msg):
    if not cond:
        raise AssertionError(msg)


def assert_eq(got, want, msg=""):
    if got != want:
        raise AssertionError("%s got=%r want=%r" % (msg, got, want))


def slots(path):
    """圧縮ファイルのレコードを解析して、最終的なページ列 (page_no, orig_len, capacity, flags, data) を返す。"""
    with open(path, "rb") as fh:
        raw = fh.read()
    assert_true(len(raw) > 0, "空のファイル")
    pages = {}
    pos = 0
    index = 0
    while pos < len(raw):
        assert_true(len(raw) - pos >= HDR, "レコード %d のヘッダが途中で切れている (pos=%d len=%d)" % (index, pos, len(raw)))
        magic, page_no, orig_len, stored_len, capacity, crc, flags, _reserved = struct.unpack(
            "<8sQIIIIII", raw[pos:pos + HDR])
        assert_eq(magic, MAGIC, "レコード %d のマジック" % index)
        assert_eq(pos + HDR + capacity <= len(raw), True, "レコード %d の容量がファイル外" % index)
        payload = raw[pos + HDR:pos + HDR + stored_len]
        if flags & FLAG_ZLIB:
            data = zlib.decompress(payload)
        else:
            data = payload
        assert_eq(len(data), orig_len, "レコード %d の展開長" % index)
        crc_input = page_no.to_bytes(8, "little") + orig_len.to_bytes(4, "little") + data
        assert_eq(zlib.crc32(crc_input) & 0xFFFFFFFF, crc, "レコード %d の CRC" % index)
        pages[page_no] = (orig_len, capacity, flags, data)
        pos += HDR + capacity
        index += 1
    assert_eq(pos, len(raw), "末尾に余分なデータがある")
    return [(no,) + pages[no] for no in sorted(pages)]


# ---------------------------------------------------------------------------
# テスト
# ---------------------------------------------------------------------------

def test_compression_ratio(tmp):
    """反復文字列の DB がプレーンより明確に小さくなる。"""
    rows = [("row-%06d " % i + "abcdefghij" * 40,) for i in range(3000)]
    comp_path = os.path.join(tmp, "ratio_comp.db")
    plain_path = os.path.join(tmp, "ratio_plain.db")

    con = connect(comp_path)
    con.execute("CREATE TABLE t(x TEXT)")
    con.executemany("INSERT INTO t VALUES (?)", rows)
    con.commit()
    con.close()

    con = plain(plain_path)
    con.execute("CREATE TABLE t(x TEXT)")
    con.executemany("INSERT INTO t VALUES (?)", rows)
    con.commit()
    con.execute("VACUUM")
    con.close()

    comp_size = os.path.getsize(comp_path)
    plain_size = os.path.getsize(plain_path)
    assert_true(comp_size < plain_size * 0.5,
                "圧縮率が不十分: comp=%d plain=%d" % (comp_size, plain_size))
    parsed = slots(comp_path)
    compressed = sum(1 for s in parsed if s[3] & FLAG_ZLIB)
    assert_true(compressed > 0, "zlib 圧縮されたスロットが無い")


def test_roundtrip_and_integrity(tmp):
    """往復（開き直して全行復元）と integrity_check。"""
    path = os.path.join(tmp, "roundtrip.db")
    expected = [("key-%04d" % i, "値" * (i % 50)) for i in range(500)]
    con = connect(path)
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, k TEXT, v TEXT)")
    con.executemany("INSERT INTO t(k, v) VALUES (?, ?)", expected)
    con.commit()
    con.close()

    con = connect(path)
    got = con.execute("SELECT k, v FROM t ORDER BY id").fetchall()
    assert_eq(got, expected, "全行の復元")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    assert_eq(con.execute("SELECT count(*) FROM t").fetchone()[0], len(expected), "行数")
    con.close()


def test_random_data(tmp):
    """圧縮できないランダムデータでも正しく往復する。"""
    rnd = random.Random(1234)
    path = os.path.join(tmp, "random.db")
    payloads = [bytes(rnd.getrandbits(8) for _ in range(rnd.randint(0, 3000)))
                for _ in range(120)]
    con = connect(path)
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB)")
    con.executemany("INSERT INTO t(b) VALUES (?)", [(p,) for p in payloads])
    con.commit()
    con.close()

    con = connect(path)
    got = [row[0] for row in con.execute("SELECT b FROM t ORDER BY id")]
    assert_eq(got, payloads, "ランダム BLOB の復元")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()

    parsed = slots(path)
    assert_true(any(not (s[3] & FLAG_ZLIB) for s in parsed),
                "非圧縮格納のスロットが無い（ランダムデータなのに全て圧縮？）")


def test_transaction_rollback(tmp):
    """ロールバックで未コミット行が消え、コミットは残る。"""
    path = os.path.join(tmp, "tx.db")
    con = connect(path)
    con.isolation_level = None
    con.execute("CREATE TABLE t(x TEXT)")
    con.execute("BEGIN")
    con.execute("INSERT INTO t VALUES ('rolled')")
    con.rollback()
    con.execute("BEGIN")
    con.execute("INSERT INTO t VALUES ('kept')")
    con.execute("COMMIT")
    assert_eq(con.execute("SELECT count(*) FROM t").fetchone()[0], 1, "ロールバック後の行数")
    con.close()

    con = connect(path)
    assert_eq(con.execute("SELECT x FROM t").fetchall(), [("kept",)], "残った行")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()


def test_multi_page(tmp):
    """複数ページにまたがる大きな DB でも正しい。"""
    path = os.path.join(tmp, "multipage.db")
    blob = "0123456789" * 500  # 5000 バイト
    con = connect(path)
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT)")
    con.executemany("INSERT INTO t(s) VALUES (?)", [(blob,) for _ in range(400)])
    con.commit()
    pages = con.execute("PRAGMA page_count").fetchone()[0]
    assert_true(pages >= 5, "ページ数が少なすぎる: %d" % pages)
    con.close()

    con = connect(path)
    count, total = con.execute("SELECT count(*), sum(length(s)) FROM t").fetchone()
    assert_eq(count, 400, "行数")
    assert_eq(total, 400 * len(blob), "合計長")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()


def test_boundary_sizes(tmp):
    """境界サイズ（0, 1, 4095, 4096, 4097, 8191, 8192, 8193, 1MiB）の往復。"""
    sizes = [0, 1, 100, 4095, 4096, 4097, 8191, 8192, 8193, 1024 * 1024]
    path = os.path.join(tmp, "boundary.db")
    blobs = [bytes(((i * 37 + j * 11) & 0xFF) for j in range(i)) for i in sizes]
    con = connect(path)
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, b BLOB)")
    con.executemany("INSERT INTO t(b) VALUES (?)", [(b,) for b in blobs])
    con.commit()
    con.close()

    con = connect(path)
    got = [row[0] for row in con.execute("SELECT b FROM t ORDER BY id")]
    assert_eq([len(g) for g in got], sizes, "各サイズ")
    for index, (g, w) in enumerate(zip(got, blobs)):
        assert_eq(g, w, "サイズ %d の内容" % sizes[index])
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()


def test_page_sizes(tmp):
    """SQLite のページサイズ (1024/4096/65536) を変えても正しい。"""
    for page_size in (1024, 4096, 65536):
        path = os.path.join(tmp, "pagesize_%d.db" % page_size)
        con = connect(path)
        con.execute("PRAGMA page_size=%d" % page_size)
        con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT)")
        con.executemany("INSERT INTO t(s) VALUES (?)",
                        [("p%d-%d" % (page_size, i),) for i in range(300)])
        con.commit()
        assert_eq(con.execute("PRAGMA page_size").fetchone()[0], page_size, "設定したページサイズ")
        con.close()

        con = connect(path)
        assert_eq(con.execute("SELECT count(*) FROM t").fetchone()[0], 300, "行数")
        assert_eq(con.execute("PRAGMA page_size").fetchone()[0], page_size, "再オープンのページサイズ")
        assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok",
                  "integrity_check (page_size=%d)" % page_size)
        con.close()


def test_shrink_vacuum(tmp):
    """大量削除 + VACUUM で縮小（xTruncate）しても壊れない。"""
    path = os.path.join(tmp, "shrink.db")
    con = connect(path)
    con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT)")
    con.executemany("INSERT INTO t(s) VALUES (?)", [("z" * 2000,) for _ in range(300)])
    con.commit()
    big = os.path.getsize(path)
    con.execute("DELETE FROM t")
    con.commit()
    con.execute("VACUUM")
    con.close()
    small = os.path.getsize(path)
    assert_true(small < big, "VACUUM で縮小していない: big=%d small=%d" % (big, small))

    con = connect(path)
    assert_eq(con.execute("SELECT count(*) FROM t").fetchone()[0], 0, "削除後の行数")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()


def test_plaintext_rejected(tmp):
    """平文 DB を comp VFS で開くと明確なエラーになる。"""
    path = os.path.join(tmp, "plain.db")
    con = plain(path)
    con.execute("CREATE TABLE t(x)")
    con.execute("INSERT INTO t VALUES (1)")
    con.commit()
    con.close()
    before = os.path.getsize(path)

    con = None
    try:
        con = connect(path)
        con.execute("SELECT count(*) FROM sqlite_master").fetchone()
    except sqlite3.DatabaseError as exc:
        message = str(exc).lower()
        assert_true("not a database" in message or "malformed" in message,
                    "不明瞭なエラー: %s" % exc)
    else:
        raise AssertionError("平文 DB がエラー無しで開けてしまった")
    finally:
        if con is not None:
            con.close()
    assert_eq(os.path.getsize(path), before, "平文 DB が書き換えられた")


def test_compressed_needs_vfs(tmp):
    """comp で作った DB は通常 VFS では読めない（マジックが SQLite と違う）。"""
    path = os.path.join(tmp, "needs_vfs.db")
    con = connect(path)
    con.execute("CREATE TABLE t(x)")
    con.executemany("INSERT INTO t VALUES (?)", [(i,) for i in range(100)])
    con.commit()
    con.close()

    con = plain(path)
    try:
        con.execute("SELECT count(*) FROM sqlite_master").fetchone()
    except sqlite3.DatabaseError as exc:
        assert_true("not a database" in str(exc).lower() or "malformed" in str(exc).lower(),
                    "不明瞭なエラー: %s" % exc)
    else:
        raise AssertionError("comp DB が通常 VFS で読めてしまった")
    finally:
        con.close()


def test_wal_rejected(tmp):
    """WAL は明確に拒否され、DB が使用不能にならない。"""
    path = os.path.join(tmp, "wal.db")
    con = connect(path)
    con.execute("CREATE TABLE t(x)")
    con.commit()
    try:
        mode = con.execute("PRAGMA journal_mode=WAL").fetchone()[0]
    except sqlite3.DatabaseError:
        mode = "delete"
    assert_true(mode.lower() != "wal", "WAL が有効になってしまった: %s" % mode)
    # 拒否後も通常の読み書きが続けられる。
    con.execute("INSERT INTO t VALUES (42)")
    con.commit()
    assert_eq(con.execute("SELECT x FROM t").fetchone()[0], 42, "WAL 拒否後の書き込み")
    con.close()

    con = connect(path)
    assert_eq(con.execute("SELECT x FROM t").fetchone()[0], 42, "再オープン後の読み出し")
    assert_eq(con.execute("PRAGMA journal_mode").fetchone()[0].lower(), "delete",
              "再オープン時のジャーナルモード")
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    con.close()


def test_empty_db(tmp):
    """空の DB（テーブル無し）も往復できる。"""
    path = os.path.join(tmp, "empty.db")
    con = connect(path)
    con.close()
    con = connect(path)
    assert_eq(con.execute("PRAGMA integrity_check").fetchone()[0], "ok", "integrity_check")
    assert_eq(con.execute("SELECT count(*) FROM sqlite_master").fetchone()[0], 0, "オブジェクト数")
    con.close()


# ---------------------------------------------------------------------------
# エントリポイント
# ---------------------------------------------------------------------------

def main():
    global DLL
    if len(sys.argv) < 2:
        print("usage: python test/comp_vfs.py <sqlite_everything.dll>")
        return 2
    DLL = os.path.abspath(sys.argv[1])
    if not os.path.exists(DLL):
        print("DLL が見つかりません: " + DLL)
        return 2

    tmp = tempfile.mkdtemp(prefix="comp_vfs_")
    try:
        tests = [
            ("compression_ratio", test_compression_ratio),
            ("roundtrip_and_integrity", test_roundtrip_and_integrity),
            ("random_data", test_random_data),
            ("transaction_rollback", test_transaction_rollback),
            ("multi_page", test_multi_page),
            ("boundary_sizes", test_boundary_sizes),
            ("page_sizes", test_page_sizes),
            ("shrink_vacuum", test_shrink_vacuum),
            ("plaintext_rejected", test_plaintext_rejected),
            ("compressed_needs_vfs", test_compressed_needs_vfs),
            ("wal_rejected", test_wal_rejected),
            ("empty_db", test_empty_db),
        ]
        for name, fn in tests:
            check(name, fn, tmp)
    finally:
        if BOOT is not None:
            BOOT.close()
        shutil.rmtree(tmp, ignore_errors=True)

    passed = sum(1 for _, ok, _ in RESULTS if ok)
    failed = [r for r in RESULTS if not r[1]]
    print("\n%d/%d passed" % (passed, len(RESULTS)))
    for name, _, err in failed:
        print("  FAILED: %s %s" % (name, err))
    return 0 if not failed else 1


if __name__ == "__main__":
    sys.exit(main())
