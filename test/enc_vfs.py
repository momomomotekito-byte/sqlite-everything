#!/usr/bin/env python3
"""End-to-end tests for the encrypted VFS (`enc`).

Usage:
    python test/enc_vfs.py <path-to-sqlite_everything.dll>

The extension is loaded once into a bootstrap in-memory connection; the VFS it
registers is process-wide, so every later connection can use
``file:<path>?vfs=enc&key=<key>``.
"""

import os
import shutil
import sqlite3
import sys
import tempfile
import traceback
from urllib.parse import quote

DLL = None
BOOT = None
PAGE = 4096
RESULTS = []


def boot():
    """Loads the extension once and keeps the connection alive."""
    global BOOT
    if BOOT is None:
        BOOT = sqlite3.connect(":memory:")
        BOOT.enable_load_extension(True)
        BOOT.load_extension(DLL)
        BOOT.enable_load_extension(False)
    return BOOT


def uri(path, key="secret", extra=""):
    path = os.path.abspath(path).replace("\\", "/")
    out = "file:" + path + "?vfs=enc"
    if key is not None:
        out += "&key=" + quote(key, safe="")
    if extra:
        out += "&" + extra
    return out


def connect(path, key="secret", extra="", **kwargs):
    boot()
    return sqlite3.connect(uri(path, key, extra), uri=True, timeout=10, **kwargs)


def expect_db_error(fn):
    """Asserts that opening or using an encrypted database fails."""
    try:
        fn()
    except sqlite3.DatabaseError:
        return
    raise AssertionError("expected a database error")


def check(name, fn):
    try:
        fn()
        RESULTS.append((name, True, ""))
        print("PASS  " + name)
    except Exception as exc:  # noqa: BLE001 - report every failure
        RESULTS.append((name, False, repr(exc)))
        print("FAIL  " + name + " -> " + repr(exc))
        traceback.print_exc()


def make_file(tmp, name):
    path = os.path.join(tmp, name)
    if os.path.exists(path):
        os.remove(path)
    for suffix in ("-journal", "-wal", "-shm"):
        if os.path.exists(path + suffix):
            os.remove(path + suffix)
    return path


def create_rows(path, rows=2000, key="secret"):
    conn = connect(path, key)
    try:
        conn.execute("create table t(id integer primary key, name text, blob blob)")
        payload = b"x" * 200
        conn.executemany(
            "insert into t(name, blob) values(?, ?)",
            [("name-%05d" % i, payload) for i in range(rows)],
        )
        conn.commit()
    finally:
        conn.close()


def test_roundtrip(tmp):
    path = make_file(tmp, "roundtrip.db")
    create_rows(path, 5000)
    size = os.path.getsize(path)
    assert size > PAGE and size % PAGE == 0, size

    conn = connect(path)
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 5000
        assert conn.execute("select name from t where id=4321").fetchone() == ("name-04320",)
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_wrong_key(tmp):
    path = make_file(tmp, "wrongkey.db")
    create_rows(path, 100)

    def attempt():
        conn = connect(path, key="wrong")
        try:
            conn.execute("select count(*) from t").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_tamper(tmp):
    path = make_file(tmp, "tamper.db")
    create_rows(path, 100)
    with open(path, "r+b") as handle:
        handle.seek(200)  # inside page 1 ciphertext
        byte = handle.read(1)[0]
        handle.seek(200)
        handle.write(bytes([byte ^ 0x01]))
    def attempt():
        conn = connect(path)
        try:
            conn.execute("select count(*) from t").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_tag_tamper(tmp):
    path = make_file(tmp, "tagtamper.db")
    create_rows(path, 100)
    with open(path, "r+b") as handle:
        handle.seek(PAGE - 1)  # last tag byte of page 1
        byte = handle.read(1)[0]
        handle.seek(PAGE - 1)
        handle.write(bytes([byte ^ 0x80]))
    def attempt():
        conn = connect(path)
        try:
            conn.execute("select count(*) from t").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_plaintext_db_rejected(tmp):
    path = make_file(tmp, "plain.db")
    conn = sqlite3.connect(path)
    conn.execute("create table p(x)")
    conn.execute("insert into p values(1)")
    conn.commit()
    conn.close()
    def attempt():
        conn = connect(path)
        try:
            conn.execute("select * from p").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_encrypted_db_not_readable_without_vfs(tmp):
    path = make_file(tmp, "nodvfs.db")
    create_rows(path, 50)
    try:
        conn = sqlite3.connect(path)
        conn.execute("select count(*) from t").fetchone()
        conn.close()
    except sqlite3.DatabaseError:
        return
    raise AssertionError("encrypted database opened with the plain VFS")


def test_transaction_rollback(tmp):
    path = make_file(tmp, "tx.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x integer)")
        conn.execute("insert into t values(1)")
        conn.commit()
        conn.execute("begin")
        conn.execute("insert into t values(2)")
        conn.execute("insert into t values(3)")
        conn.rollback()
        assert conn.execute("select group_concat(x) from t").fetchone()[0] == "1"
        conn.execute("begin")
        conn.execute("insert into t values(4)")
        conn.commit()
        assert conn.execute("select count(*) from t").fetchone()[0] == 2
    finally:
        conn.close()


def test_two_connections(tmp):
    path = make_file(tmp, "multi.db")
    writer = connect(path)
    reader = connect(path)
    try:
        writer.execute("create table t(x integer)")
        writer.commit()
        writer.execute("insert into t values(10)")
        writer.commit()
        assert reader.execute("select count(*) from t").fetchone()[0] == 1
        reader.execute("insert into t values(20)")
        reader.commit()
        assert writer.execute("select sum(x) from t").fetchone()[0] == 30
    finally:
        reader.close()
        writer.close()


def test_boundaries(tmp):
    # 0-byte file is initialized on open.
    path = make_file(tmp, "zero.db")
    open(path, "wb").close()
    conn = connect(path)
    try:
        assert conn.execute("select count(*) from sqlite_master").fetchone()[0] == 0
    finally:
        conn.close()
    assert os.path.getsize(path) == PAGE, os.path.getsize(path)

    # Exactly one page (empty database).
    path = make_file(tmp, "one.db")
    conn = connect(path)
    conn.close()
    assert os.path.getsize(path) == PAGE, os.path.getsize(path)
    conn = connect(path)
    try:
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()

    # Many pages.
    path = make_file(tmp, "many.db")
    create_rows(path, 3000)
    assert os.path.getsize(path) > 4 * PAGE

    # A non-multiple-of-4096 length is rejected instead of silently misread.
    path = make_file(tmp, "junk.db")
    create_rows(path, 100)
    with open(path, "r+b") as handle:
        handle.truncate(PAGE + 100)

    def attempt():
        conn = connect(path)
        try:
            conn.execute("select count(*) from t").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_no_plaintext_on_disk(tmp):
    path = make_file(tmp, "plaintext.db")
    secret_table = "SECRET_TABLE_NAME_XYZ"
    secret_value = "UNIQUE_SECRET_VALUE_1234567890"
    conn = connect(path)
    try:
        conn.execute("create table %s(x text)" % secret_table)
        conn.execute("insert into %s values(?)" % secret_table, [secret_value])
        conn.commit()
    finally:
        conn.close()
    data = open(path, "rb").read()
    assert not data.startswith(b"SQLite format 3")
    assert secret_table.encode() not in data
    assert secret_value.encode() not in data


def test_journal_encrypted(tmp):
    path = make_file(tmp, "journal.db")
    secret = "JOURNAL_SECRET_VALUE_ABC"
    conn = connect(path)
    try:
        conn.execute("create table j(x text)")
        conn.commit()
        conn.execute("insert into j values(?)", [secret])
        conn.commit()
        assert conn.execute("pragma journal_mode=PERSIST").fetchone()[0].lower() == "persist"
        conn.execute("delete from j")
        conn.commit()
        journal = path + "-journal"
        assert os.path.exists(journal), "PERSIST journal should remain"
        data = open(journal, "rb").read()
        assert secret.encode() not in data, "journal leaked plaintext"
        assert not data.startswith(b"\xd9\xd5\x05\xf9"), "plain SQLite journal header"
        assert data.startswith(b"SQE1JRNL"), data[:8]
    finally:
        conn.close()


def test_wal_rejected(tmp):
    path = make_file(tmp, "wal.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x)")
        conn.commit()
        try:
            mode = conn.execute("pragma journal_mode=WAL").fetchone()[0]
        except sqlite3.DatabaseError:
            return
        assert mode.lower() != "wal", mode
    finally:
        conn.close()


def test_temp_files(tmp):
    path = make_file(tmp, "temp.db")
    conn = connect(path)
    try:
        conn.execute("pragma temp_store=FILE")
        conn.execute("pragma cache_size=-64")
        conn.execute("create table t(x text)")
        conn.executemany(
            "insert into t values(?)",
            [(("%06d-" % i) + "z" * 120,) for i in range(20000)],
        )
        conn.commit()
        rows = conn.execute("select x from t order by x").fetchall()
        assert len(rows) == 20000
        assert rows[0][0].startswith("000000-")
        assert rows[-1][0].startswith("019999-")
    finally:
        conn.close()


def test_hex_key(tmp):
    path = make_file(tmp, "hexkey.db")
    key = "hex:" + "ab" * 64
    conn = connect(path, key=key)
    try:
        conn.execute("create table t(x)")
        conn.execute("insert into t values(42)")
        conn.commit()
    finally:
        conn.close()
    conn = connect(path, key=key)
    try:
        assert conn.execute("select x from t").fetchone()[0] == 42
    finally:
        conn.close()
    def attempt():
        conn = connect(path, key="different")
        try:
            conn.execute("select x from t").fetchone()
        finally:
            conn.close()

    expect_db_error(attempt)


def test_env_key_fallback(tmp):
    path = make_file(tmp, "envkey.db")
    os.environ["SQLITE_ENC_KEY"] = "env-secret"
    try:
        conn = connect(path, key=None)
        try:
            conn.execute("create table t(x)")
            conn.execute("insert into t values(7)")
            conn.commit()
        finally:
            conn.close()
        conn = connect(path, key=None)
        try:
            assert conn.execute("select x from t").fetchone()[0] == 7
        finally:
            conn.close()
    finally:
        del os.environ["SQLITE_ENC_KEY"]


def main():
    global DLL
    if len(sys.argv) != 2:
        print("usage: python test/enc_vfs.py <sqlite_everything.dll>")
        return 2
    DLL = os.path.abspath(sys.argv[1])
    if not os.path.exists(DLL):
        print("DLL not found: " + DLL)
        return 2

    tmp = tempfile.mkdtemp(prefix="enc_vfs_")
    try:
        tests = [
            ("roundtrip", test_roundtrip),
            ("wrong_key", test_wrong_key),
            ("tamper_ciphertext", test_tamper),
            ("tamper_tag", test_tag_tamper),
            ("plaintext_db_rejected", test_plaintext_db_rejected),
            ("encrypted_db_needs_vfs", test_encrypted_db_not_readable_without_vfs),
            ("transaction_rollback", test_transaction_rollback),
            ("two_connections", test_two_connections),
            ("boundaries", test_boundaries),
            ("no_plaintext_on_disk", test_no_plaintext_on_disk),
            ("journal_encrypted", test_journal_encrypted),
            ("wal_rejected", test_wal_rejected),
            ("temp_files", test_temp_files),
            ("hex_key", test_hex_key),
            ("env_key_fallback", test_env_key_fallback),
        ]
        for name, fn in tests:
            check(name, lambda fn=fn: fn(tmp))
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
