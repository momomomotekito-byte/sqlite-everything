#!/usr/bin/env python3
"""End-to-end tests for the encrypted VFS (`enc`).

Usage:
    python test/enc_vfs.py <path-to-sqlite_everything.dll>

The extension is loaded once into a bootstrap in-memory connection; the VFS it
registers is process-wide, so every later connection can use
``file:<path>?vfs=enc&key=<key>``.
"""

import ctypes
import hashlib
import hmac
import os
import shutil
import sqlite3
import struct
import subprocess
import sys
import tempfile
import traceback
import zlib
from ctypes import POINTER, c_char_p, c_size_t, c_ubyte
from urllib.parse import quote

DLL = None
BOOT = None
PAGE = 4096
RESERVE = 96
PAYLOAD = PAGE - RESERVE
RESULTS = []

# Stream-file layout (see src/modules/enc_vfs.rs).
STREAM_PREFIX = 64
STREAM_NONCE_OFF = 12
STREAM_NONCE_LEN = 16
STREAM_MAGIC = b"SQE1JRNL"
STREAM_KDF_SALT = b"SQE1 stream key v1"
STREAM_KDF_ITERATIONS = 100000

_CTR_RAW = None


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


# ---------------------------------------------------------------------------
# Crypto helpers for inspecting stream files and building synthetic headers
# ---------------------------------------------------------------------------


def ctr_raw(key, iv, data):
    """AES-256-CTR XOR through the DLL's test-only C ABI."""
    global _CTR_RAW
    if _CTR_RAW is None:
        lib = ctypes.CDLL(DLL)
        fn = lib.sqlite_everything_enc_ctr_raw
        fn.argtypes = [c_char_p, c_char_p, c_char_p, c_size_t, POINTER(c_ubyte), c_size_t]
        fn.restype = ctypes.c_ssize_t
        _CTR_RAW = fn
    out = (c_ubyte * max(len(data), 1))()
    n = _CTR_RAW(key, iv, data, len(data), out, len(data))
    if n != len(data):
        raise RuntimeError("ctr_raw failed")
    return bytes(out[:n])


_MULTIPAGE = None
_STREAM_REKEY = None
_STREAM_SHRINK_EXTEND = None
_OPEN_JOURNAL = None

SQLITE_AUTH = 23
SQLITE_IOERR_TRUNCATE = 10 | (6 << 8)  # 1546


def multipage_write(path, offset, data, truncate_to=-1, verify_page1=False):
    """Drives one multi-page xWrite through the enc VFS (test-only ABI)."""
    global _MULTIPAGE
    if _MULTIPAGE is None:
        lib = ctypes.CDLL(DLL)
        fn = lib.sqlite_everything_enc_test_multipage_write
        fn.argtypes = [
            c_char_p,
            ctypes.c_longlong,
            ctypes.c_longlong,
            c_char_p,
            ctypes.c_int,
            ctypes.c_int,
        ]
        fn.restype = ctypes.c_int
        _MULTIPAGE = fn
    return _MULTIPAGE(
        os.path.abspath(path).encode(),
        truncate_to,
        offset,
        data,
        len(data),
        1 if verify_page1 else 0,
    )


def stream_rekey_nonces(path):
    """Shrinks a stream file and rewrites at the old end; returns the nonces."""
    global _STREAM_REKEY
    if _STREAM_REKEY is None:
        lib = ctypes.CDLL(DLL)
        fn = lib.sqlite_everything_enc_test_stream_rekey
        fn.argtypes = [c_char_p, POINTER(c_ubyte), POINTER(c_ubyte)]
        fn.restype = ctypes.c_int
        _STREAM_REKEY = fn
    before = (c_ubyte * STREAM_NONCE_LEN)()
    after = (c_ubyte * STREAM_NONCE_LEN)()
    rc = _STREAM_REKEY(os.path.abspath(path).encode(), before, after)
    return rc, bytes(before), bytes(after)


def stream_shrink_extend(path):
    """Shrinks a stream file then asks to extend it; returns the extension rc."""
    global _STREAM_SHRINK_EXTEND
    if _STREAM_SHRINK_EXTEND is None:
        lib = ctypes.CDLL(DLL)
        fn = lib.sqlite_everything_enc_test_stream_shrink_extend
        fn.argtypes = [c_char_p]
        fn.restype = ctypes.c_int
        _STREAM_SHRINK_EXTEND = fn
    return _STREAM_SHRINK_EXTEND(os.path.abspath(path).encode())


def open_journal_probe(path):
    """Opens `path` as a main journal through the enc VFS; returns the rc."""
    global _OPEN_JOURNAL
    if _OPEN_JOURNAL is None:
        lib = ctypes.CDLL(DLL)
        fn = lib.sqlite_everything_enc_test_open_journal
        fn.argtypes = [c_char_p]
        fn.restype = ctypes.c_int
        _OPEN_JOURNAL = fn
    return _OPEN_JOURNAL(os.path.abspath(path).encode())


def stream_key(passphrase):
    """The key the VFS derives for journal/temp files from a passphrase."""
    if isinstance(passphrase, str):
        passphrase = passphrase.encode()
    return hashlib.pbkdf2_hmac(
        "sha256", passphrase, STREAM_KDF_SALT, STREAM_KDF_ITERATIONS, 64
    )


def read_stream_prefix(path):
    if not os.path.exists(path):
        return None
    with open(path, "rb") as handle:
        prefix = handle.read(STREAM_PREFIX)
    if len(prefix) < STREAM_PREFIX or prefix[:8] != STREAM_MAGIC:
        return None
    nonce = prefix[STREAM_NONCE_OFF:STREAM_NONCE_OFF + STREAM_NONCE_LEN]
    return nonce, os.path.getsize(path)


def decrypt_stream(path, key):
    nonce, size = read_stream_prefix(path)
    with open(path, "rb") as handle:
        raw = handle.read()[STREAM_PREFIX:]
    return nonce, ctr_raw(key[:32], nonce, raw)


def build_header(iterations, salt, kdf_id=1, memory_kib=0):
    header = bytearray(48)
    header[0:8] = b"SQE1ENCR"
    header[8:10] = struct.pack("<H", 1)
    header[10:12] = struct.pack("<H", 0)
    header[12] = kdf_id  # 1 = PBKDF2-HMAC-SHA256, 2 = Argon2id
    header[13] = 1  # AES-256-CTR
    header[16:20] = struct.pack("<I", iterations)
    header[20:36] = salt
    if kdf_id == 2:
        header[36:40] = struct.pack("<I", memory_kib)
    header[44:48] = struct.pack("<I", zlib.crc32(bytes(header[:44])) & 0xFFFFFFFF)
    return bytes(header)


# New-file defaults written by the VFS (see src/modules/enc_vfs.rs).
ARGON2_DEFAULT_MEMORY_KIB = 64 * 1024
ARGON2_DEFAULT_ITERATIONS = 3
ARGON2_MIN_MEMORY_KIB = 8 * 1024
ARGON2_MAX_MEMORY_KIB = 1024 * 1024
ARGON2_MIN_ITERATIONS = 1
ARGON2_MAX_ITERATIONS = 10

try:
    from argon2.low_level import Type as _Argon2Type, hash_secret_raw as _argon2_raw
    HAVE_ARGON2 = True
except ImportError:  # pragma: no cover - optional dependency
    HAVE_ARGON2 = False


def argon2_key(passphrase, salt, memory_kib, iterations):
    """Argon2id (p=1, 64-byte output), matching the VFS's derive_key_argon2."""
    if not HAVE_ARGON2:
        raise RuntimeError("argon2-cffi is not installed")
    return _argon2_raw(
        secret=passphrase.encode(),
        salt=salt,
        time_cost=iterations,
        memory_cost=memory_kib,
        parallelism=1,
        hash_len=64,
        type=_Argon2Type.ID,
    )



def empty_db_payload():
    """A valid 4000-byte SQLite page 1 with the 96-byte reserve declared."""
    page = bytearray(PAGE)
    page[0:16] = b"SQLite format 3\0"
    page[16:18] = PAGE.to_bytes(2, "big")
    page[18] = 1
    page[19] = 1
    page[20] = RESERVE
    page[21] = 64
    page[22] = 32
    page[23] = 32
    page[24:28] = (1).to_bytes(4, "big")
    page[28:32] = (1).to_bytes(4, "big")
    page[44:48] = (4).to_bytes(4, "big")
    page[56:60] = (1).to_bytes(4, "big")
    page[92:96] = (1).to_bytes(4, "big")
    page[100] = 0x0D
    page[105:107] = (PAGE - RESERVE).to_bytes(2, "big")
    return bytes(page[:PAYLOAD])


def build_encrypted_db(
    path, passphrase, header_iterations, kdf_id=1, header_memory_kib=0
):
    """Writes a one-page encrypted DB with the given KDF header parameters."""
    salt = os.urandom(16)
    header = build_header(header_iterations, salt, kdf_id, header_memory_kib)
    if kdf_id == 2:
        effective_memory = min(
            max(header_memory_kib, ARGON2_MIN_MEMORY_KIB), ARGON2_MAX_MEMORY_KIB
        )
        effective_iterations = min(
            max(header_iterations, ARGON2_MIN_ITERATIONS), ARGON2_MAX_ITERATIONS
        )
        master = argon2_key(
            passphrase, salt, effective_memory, effective_iterations
        )
    else:
        effective = min(max(header_iterations, 100000), 1000000)
        master = hashlib.pbkdf2_hmac(
            "sha256", passphrase.encode(), salt, effective, 64
        )
    iv = os.urandom(16)
    ciphertext = ctr_raw(master[:32], iv, empty_db_payload())
    tag = hmac.new(
        master[32:],
        b"SQE1" + struct.pack("<Q", 1) + iv + ciphertext + header,
        hashlib.sha256,
    ).digest()
    with open(path, "wb") as handle:
        handle.write(ciphertext + header + iv + tag)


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


def sha256_file(path):
    with open(path, "rb") as handle:
        return hashlib.sha256(handle.read()).hexdigest()


def rekey(path, old_key, new_key):
    """Calls `enc_rekey(path, old, new)`; returns 1 or None (SQL NULL)."""
    boot()
    return BOOT.execute(
        "select enc_rekey(?, ?, ?)",
        (os.path.abspath(path), old_key, new_key),
    ).fetchone()[0]


def backup(src_path, src_key, dst_path, dst_key):
    """Calls `enc_backup(src, src_key, dst, dst_key)`; returns 1 or None."""
    boot()
    return BOOT.execute(
        "select enc_backup(?, ?, ?, ?)",
        (
            os.path.abspath(src_path),
            src_key,
            os.path.abspath(dst_path),
            dst_key,
        ),
    ).fetchone()[0]


def open_probe(path, key, sql="select count(*) from sqlite_master"):
    conn = connect(path, key=key)
    try:
        return conn.execute(sql).fetchone()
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


def test_wal_supported(tmp):
    """The encrypted VFS accepts WAL mode (it used to be refused)."""
    path = make_file(tmp, "wal_mode.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x)")
        conn.commit()
        mode = conn.execute("pragma journal_mode=WAL").fetchone()[0]
        assert mode.lower() == "wal", mode
        conn.execute("insert into t values (1)")
        conn.commit()
        conn.execute("pragma wal_checkpoint(TRUNCATE)")
        assert conn.execute("select count(*) from t").fetchone()[0] == 1
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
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


def test_stream_same_offset_rewrite(tmp):
    """A rewrite at an already-written offset must switch to a fresh nonce."""
    path = make_file(tmp, "stream_rewrite.db")
    conn = connect(path)
    try:
        conn.execute("pragma journal_mode=PERSIST")
        conn.execute("pragma journal_size_limit=100000000")
        conn.execute("create table t(x integer)")
        conn.commit()
        conn.execute("pragma cache_size=-64")
        conn.execute("begin")
        for i in range(5000):
            conn.execute("insert into t values(?)", (i,))
        journal = path + "-journal"
        before = read_stream_prefix(journal)
        assert before is not None, "journal missing before commit"
        assert before[1] > STREAM_PREFIX, before[1]
        conn.commit()
        after = read_stream_prefix(journal)
        assert after is not None, "PERSIST journal missing after commit"
        assert after[1] > STREAM_PREFIX, after[1]
        assert after[0] != before[0], "CTR nonce was reused for a same-offset rewrite"
    finally:
        conn.close()


def test_persist_journal_reuse(tmp):
    """Reusing a non-empty journal must not re-key it while old data remains."""
    path = make_file(tmp, "stream_reuse.db")
    conn = connect(path)
    try:
        conn.execute("pragma journal_mode=PERSIST")
        conn.execute("pragma journal_size_limit=100000000")
        conn.execute("create table t(x text)")
        conn.commit()
        conn.execute("pragma cache_size=-64")
        conn.execute("begin")
        for i in range(5000):
            conn.execute("insert into t values(?)", ("row-%05d" % i,))
        conn.commit()
    finally:
        conn.close()

    journal = path + "-journal"
    key = stream_key("secret")
    nonce_before, plain_before = decrypt_stream(journal, key)
    assert len(plain_before) > 8192, len(plain_before)

    conn = connect(path)
    try:
        conn.execute("begin")
        # A single-row write touches only the first journal page, so the tail
        # of the old (much larger) journal must survive untouched.
        conn.execute("insert into t values('tiny')")
        if not os.path.exists(journal):
            return
        nonce_after, plain_after = decrypt_stream(journal, key)
        tail = 1024
        if len(plain_after) >= len(plain_before) and len(plain_before) > tail:
            assert nonce_after != nonce_before, "journal nonce was not rotated"
            assert plain_before[-tail:] == plain_after[-tail:], (
                "old journal ciphertext was left under a replaced nonce"
            )
        conn.rollback()
    finally:
        conn.close()


def test_keyring_similar_names(tmp):
    """A DB named `alpha-j` must not supply the key for `alpha-journal`."""
    path = make_file(tmp, "alpha")
    other = make_file(tmp, "alpha-j")
    secret = "KEYRING_SECRET_VALUE_XYZ"

    conn = connect(path, key="key-one")
    try:
        conn.execute("create table t(x text)")
        conn.execute("insert into t values(?)", (secret,))
        conn.commit()
        conn.execute("pragma journal_mode=PERSIST")
        conn.execute("pragma journal_size_limit=100000000")
    finally:
        conn.close()
    conn = connect(other, key="key-two")
    try:
        conn.execute("create table u(y)")
        conn.commit()
    finally:
        conn.close()

    # Open both so the keyring holds `alpha` (key-one) and `alpha-j` (key-two).
    conn = connect(path, key="key-one")
    side = connect(other, key="key-two")
    try:
        conn.execute("pragma cache_size=-64")
        conn.execute("begin")
        conn.execute("delete from t")
        journal = path + "-journal"
        nonce, _size = read_stream_prefix(journal)
        assert nonce is not None, "journal missing"
        with open(journal, "rb") as handle:
            raw = handle.read()[STREAM_PREFIX:]
        as_first = ctr_raw(stream_key("key-one")[:32], nonce, raw)
        as_second = ctr_raw(stream_key("key-two")[:32], nonce, raw)
        assert secret.encode() in as_first, "journal was not encrypted with the DB's own key"
        assert secret.encode() not in as_second, "journal picked up a similar DB's key"
        conn.rollback()
    finally:
        side.close()
        conn.close()


def test_multipage_extend_write(tmp):
    """One xWrite spanning two pages past EOF must keep both pages."""
    boot()
    path = make_file(tmp, "multipage.db")
    page2 = (b"A" * PAYLOAD) + b"\x00" * RESERVE
    page3 = (b"B" * PAYLOAD) + b"\x00" * RESERVE
    os.environ["SQLITE_ENC_KEY"] = "secret"
    try:
        rc = multipage_write(path, PAGE, page2 + page3)
    finally:
        del os.environ["SQLITE_ENC_KEY"]
    assert rc == 0, "multi-page extend write was not preserved (rc=%d)" % rc
    assert os.path.getsize(path) == 3 * PAGE, os.path.getsize(path)


def test_empty_db_page1_hole(tmp):
    """Writing page 2 of an empty DB must seal a real page 1, not zeros."""
    boot()
    path = make_file(tmp, "hole.db")
    payload = (b"C" * PAYLOAD) + b"\x00" * RESERVE
    os.environ["SQLITE_ENC_KEY"] = "secret"
    try:
        rc = multipage_write(path, PAGE, payload, truncate_to=0, verify_page1=True)
    finally:
        del os.environ["SQLITE_ENC_KEY"]
    assert rc == 0, "page 1 hole was not a valid SQLite page (rc=%d)" % rc


def test_shrink_then_rewrite_rotates_nonce(tmp):
    """A shrinking truncate must force a re-key before offsets are reused."""
    boot()
    path = make_file(tmp, "stream_shrink.db")
    rc, before, after = stream_rekey_nonces(path)
    assert rc == 0, "stream rekey probe failed (rc=%d)" % rc
    assert before != after, "CTR nonce was reused after a shrinking truncate"


def test_shrink_then_extend_rejected(tmp):
    """An extending truncate after a shrinking one must be refused."""
    boot()
    path = make_file(tmp, "stream_extend.db")
    rc = stream_shrink_extend(path)
    assert rc == SQLITE_IOERR_TRUNCATE, "extension after shrink returned %d" % rc


def test_rekey_locked_fails(tmp):
    """Rekey must fail while another handle keeps the database open."""
    path = make_file(tmp, "rekey_locked.db")
    create_rows(path, 100, key="lock-A")
    digest = sha256_file(path)
    holder = open(path, "rb")
    try:
        assert rekey(path, "lock-A", "lock-B") is None, "rekey ran on an open DB"
    finally:
        holder.close()
    assert sha256_file(path) == digest, "file changed after a blocked rekey"
    assert rekey(path, "lock-A", "lock-B") == 1, "rekey failed after release"
    conn = connect(path, key="lock-B")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 100
    finally:
        conn.close()


def test_env_ignored_when_keyring_nonempty(tmp):
    """With keys in the keyring, SQLITE_ENC_KEY must not be used for streams."""
    # Two entries make the keyring non-empty and stop the single-key fallback,
    # so an unrelated stream path resolves to nothing.
    for name, key in (("kr_a.db", "ka"), ("kr_b.db", "kb")):
        path = make_file(tmp, name)
        conn = connect(path, key=key)
        try:
            conn.execute("create table t(x)")
            conn.commit()
        finally:
            conn.close()
    stray = make_file(tmp, "unrelated-journal")
    with open(stray, "wb") as handle:
        handle.write(b"x")
    os.environ["SQLITE_ENC_KEY"] = "env-only"
    try:
        rc = open_journal_probe(stray)
    finally:
        del os.environ["SQLITE_ENC_KEY"]
    assert rc == SQLITE_AUTH, "env key was used for a journal (rc=%d)" % rc


def test_header_iterations(tmp):
    """The KDF parameters stored in the header are honored and clamped."""
    path = make_file(tmp, "iter_default.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x)")
        conn.commit()
    finally:
        conn.close()
    with open(path, "rb") as handle:
        page = handle.read(PAGE)
    # New files default to Argon2id: KDF id 2, 3 passes, 64 MiB.
    assert page[PAYLOAD + 12] == 2, page[PAYLOAD + 12]
    stored = int.from_bytes(page[PAYLOAD + 16:PAYLOAD + 20], "little")
    assert stored == ARGON2_DEFAULT_ITERATIONS, stored
    stored_memory = int.from_bytes(page[PAYLOAD + 36:PAYLOAD + 40], "little")
    assert stored_memory == ARGON2_DEFAULT_MEMORY_KIB, stored_memory

    # A PBKDF2 header is still honored: 200000 only opens if the header value
    # is passed to PBKDF2 (the old fixed cost was 100000); 5_000_000 must be
    # clamped to 1_000_000.
    for header_iterations in (200000, 5000000):
        path = make_file(tmp, "iter_%d.db" % header_iterations)
        build_encrypted_db(path, "secret", header_iterations)
        conn = connect(path)
        try:
            assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
        finally:
            conn.close()


def test_kdf1_file_still_opens(tmp):
    """Existing PBKDF2 (KDF 1) files open, read and accept new writes."""
    path = make_file(tmp, "kdf1.db")
    build_encrypted_db(path, "secret", 100000)
    with open(path, "rb") as handle:
        page = handle.read(PAGE)
    assert page[PAYLOAD + 12] == 1, "helper did not build a KDF 1 header"

    conn = connect(path)
    try:
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
        conn.execute("create table t(x)")
        conn.execute("insert into t values(7)")
        conn.commit()
    finally:
        conn.close()
    with open(path, "rb") as handle:
        page = handle.read(PAGE)
    assert page[PAYLOAD + 12] == 1, "KDF 1 file was rewritten with another KDF"

    conn = connect(path)
    try:
        assert conn.execute("select x from t").fetchone()[0] == 7
    finally:
        conn.close()


def test_kdf2_default_new_file(tmp):
    """New files use Argon2id (KDF 2) and reopen with the same key."""
    path = make_file(tmp, "kdf2.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x)")
        conn.execute("insert into t values(42)")
        conn.commit()
    finally:
        conn.close()
    with open(path, "rb") as handle:
        page = handle.read(PAGE)
    assert page[PAYLOAD + 12] == 2, page[PAYLOAD + 12]
    conn = connect(path)
    try:
        assert conn.execute("select x from t").fetchone()[0] == 42
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_kdf2_parameters_clamped(tmp):
    """Out-of-range Argon2 memory/passes in a header are clamped on load."""
    if not HAVE_ARGON2:
        return
    path = make_file(tmp, "kdf2_clamp.db")
    # 1 KiB memory and 0 passes are clamped to 8 MiB and 1 pass.
    build_encrypted_db(
        path, "secret", 0, kdf_id=2, header_memory_kib=1024
    )
    with open(path, "rb") as handle:
        page = handle.read(PAGE)
    assert page[PAYLOAD + 12] == 2
    conn = connect(path)
    try:
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_rekey_roundtrip(tmp):
    """A multi-page DB rekeyed A->B opens only with B and keeps every row."""
    path = make_file(tmp, "rekey.db")
    create_rows(path, 4000, key="key-A")
    size_before = os.path.getsize(path)
    assert size_before > 4 * PAGE, size_before
    assert rekey(path, "key-A", "key-B") == 1
    assert os.path.getsize(path) == size_before, "rekey changed the page count"
    expect_db_error(lambda: open_probe(path, "key-A", "select count(*) from t"))
    conn = connect(path, key="key-B")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 4000
        assert conn.execute("select name from t where id=1234").fetchone() == ("name-01233",)
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_rekey_wrong_old_key_unchanged(tmp):
    """A wrong old key returns NULL and leaves the file byte-identical."""
    path = make_file(tmp, "rekey_wrong.db")
    create_rows(path, 200, key="right")
    digest = sha256_file(path)
    assert rekey(path, "wrong", "new") is None
    assert sha256_file(path) == digest, "file changed after a failed rekey"
    conn = connect(path, key="right")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 200
    finally:
        conn.close()


def test_rekey_tampered_unchanged(tmp):
    """A tampered page fails MAC verification: NULL and no file change."""
    path = make_file(tmp, "rekey_tamper.db")
    create_rows(path, 200, key="k")
    with open(path, "r+b") as handle:
        handle.seek(200)  # inside page 1 ciphertext
        byte = handle.read(1)[0]
        handle.seek(200)
        handle.write(bytes([byte ^ 0x01]))
    digest = sha256_file(path)
    assert rekey(path, "k", "k2") is None
    assert sha256_file(path) == digest, "file changed after a failed rekey"


def test_rekey_plaintext_rejected(tmp):
    """A plaintext SQLite DB is not a valid encrypted DB: NULL, unchanged."""
    path = make_file(tmp, "rekey_plain.db")
    conn = sqlite3.connect(path)
    try:
        conn.execute("create table p(x)")
        conn.execute("insert into p values(1)")
        conn.commit()
    finally:
        conn.close()
    digest = sha256_file(path)
    assert rekey(path, "anything", "new") is None
    assert sha256_file(path) == digest, "plaintext file changed"


def test_rekey_page_counts(tmp):
    """Empty (one page), one page with data, and many pages all rekey."""
    # Empty database: exactly one page.
    path = make_file(tmp, "rekey_empty.db")
    conn = connect(path)
    conn.close()
    assert os.path.getsize(path) == PAGE
    assert rekey(path, "secret", "empty-new") == 1
    conn = connect(path, key="empty-new")
    try:
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()

    # A small database holding data (a table normally spans two pages; the
    # exactly-one-page case is the empty database above).
    path = make_file(tmp, "rekey_one.db")
    conn = connect(path)
    try:
        conn.execute("create table t(x)")
        conn.execute("insert into t values(1)")
        conn.commit()
    finally:
        conn.close()
    assert os.path.getsize(path) % PAGE == 0
    assert rekey(path, "secret", "one-new") == 1
    conn = connect(path, key="one-new")
    try:
        assert conn.execute("select x from t").fetchone()[0] == 1
    finally:
        conn.close()

    # Many pages.
    path = make_file(tmp, "rekey_many.db")
    create_rows(path, 3000)
    assert os.path.getsize(path) > 4 * PAGE
    assert rekey(path, "secret", "many-new") == 1
    conn = connect(path, key="many-new")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 3000
    finally:
        conn.close()


def test_rekey_same_key(tmp):
    """Rekeying to the same key succeeds and the DB stays readable."""
    path = make_file(tmp, "rekey_same.db")
    create_rows(path, 300, key="same")
    assert rekey(path, "same", "same") == 1
    conn = connect(path, key="same")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 300
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_rekey_then_write(tmp):
    """After a rekey, writes continue under fresh nonces and persist."""
    path = make_file(tmp, "rekey_write.db")
    create_rows(path, 100, key="A")
    assert rekey(path, "A", "B") == 1
    conn = connect(path, key="B")
    try:
        conn.execute("insert into t(name, blob) values('after', x'00')")
        conn.commit()
        assert conn.execute("select count(*) from t").fetchone()[0] == 101
    finally:
        conn.close()
    conn = connect(path, key="B")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 101
        assert conn.execute("select name from t where id=101").fetchone() == ("after",)
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()
    expect_db_error(lambda: open_probe(path, "A", "select count(*) from t"))


def test_rekey_hex_keys(tmp):
    """Passphrase -> hex key and hex key -> passphrase both work."""
    path = make_file(tmp, "rekey_hex.db")
    create_rows(path, 100, key="start")
    hex_key = "hex:" + "cd" * 64
    assert rekey(path, "start", hex_key) == 1
    conn = connect(path, key=hex_key)
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 100
    finally:
        conn.close()
    assert rekey(path, hex_key, "final") == 1
    conn = connect(path, key="final")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 100
    finally:
        conn.close()


def test_rekey_refuses_journal(tmp):
    """A lingering journal makes rekey fail safely; removing it unblocks."""
    path = make_file(tmp, "rekey_journal.db")
    create_rows(path, 50, key="j")
    digest = sha256_file(path)
    with open(path + "-journal", "wb") as handle:
        handle.write(b"leftover")
    try:
        assert rekey(path, "j", "k") is None
        assert sha256_file(path) == digest, "file changed while a journal existed"
    finally:
        os.remove(path + "-journal")
    assert rekey(path, "j", "k") == 1
    conn = connect(path, key="k")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 50
    finally:
        conn.close()


def test_wal_mode(tmp):
    """WAL mode: checkpoint, reopen, two connections, no plaintext on disk."""
    path = make_file(tmp, "wal.db")
    conn = connect(path, "wal-key")
    try:
        assert conn.execute("pragma journal_mode=WAL").fetchone()[0] == "wal"
        conn.execute("create table t(id integer primary key, v text)")
        conn.executemany(
            "insert into t(v) values (?)", [("wal-%d" % i,) for i in range(500)]
        )
        conn.commit()
        reader = connect(path, "wal-key")
        try:
            assert reader.execute("select count(*) from t").fetchone()[0] == 500
            conn.execute("insert into t(v) values ('later')")
            conn.commit()
            assert reader.execute("select count(*) from t").fetchone()[0] == 501
        finally:
            reader.close()
        assert conn.execute("pragma wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
    finally:
        conn.close()
    conn = connect(path, "wal-key")
    try:
        assert conn.execute("pragma journal_mode").fetchone()[0] == "wal"
        assert conn.execute("select count(*) from t").fetchone()[0] == 501
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()
    for name in ("wal.db", "wal.db-wal", "wal.db-shm"):
        full = os.path.join(tmp, name)
        if os.path.exists(full):
            raw = open(full, "rb").read()
            assert b"wal-" not in raw, "plaintext in " + name
    expect_db_error(lambda: open_probe(path, "wrong-key", "select count(*) from t"))


_WRITER = """
import sqlite3, sys
dll, db_uri, tag, rows = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
boot = sqlite3.connect(":memory:")
boot.enable_load_extension(True); boot.load_extension(dll); boot.enable_load_extension(False)
con = sqlite3.connect(db_uri, uri=True, timeout=60)
for i in range(rows):
    con.execute("insert into t(v) values (?)", ("%s-%d" % (tag, i),))
    con.commit()
con.close()
"""


def test_wal_concurrent_processes(tmp):
    """Three processes writing in WAL mode must all commit without loss."""
    path = make_file(tmp, "wal_conc.db")
    key = "conc-key"
    conn = connect(path, key)
    try:
        assert conn.execute("pragma journal_mode=WAL").fetchone()[0] == "wal"
        conn.execute("create table t(id integer primary key, v text)")
        conn.commit()
    finally:
        conn.close()
    script = os.path.join(tmp, "wal_writer.py")
    with open(script, "w", encoding="utf-8") as fh:
        fh.write(_WRITER)
    db_uri = uri(path, key)
    rows = 60
    procs = [
        subprocess.Popen(
            [sys.executable, script, DLL, db_uri, "p%d" % n, str(rows)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        for n in range(3)
    ]
    for proc in procs:
        _, err = proc.communicate(timeout=180)
        assert proc.returncode == 0, err.decode("utf-8", "replace")
    conn = connect(path, key)
    try:
        total = conn.execute("select count(*) from t").fetchone()[0]
        assert total == 3 * rows, total
        assert (
            conn.execute("select count(distinct v) from t").fetchone()[0] == 3 * rows
        )
        assert conn.execute("pragma wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_wal_crash_recovery(tmp):
    """Killing a writer mid-WAL must leave a database that reopens cleanly."""
    import time

    path = make_file(tmp, "wal_crash.db")
    key = "crash-key"
    conn = connect(path, key)
    try:
        assert conn.execute("pragma journal_mode=WAL").fetchone()[0] == "wal"
        conn.execute("create table t(id integer primary key, v text)")
        conn.execute("insert into t(v) values ('seed')")
        conn.commit()
    finally:
        conn.close()
    script = os.path.join(tmp, "wal_crash_writer.py")
    with open(script, "w", encoding="utf-8") as fh:
        fh.write(_WRITER)
    proc = subprocess.Popen(
        [sys.executable, script, DLL, uri(path, key), "crash", "100000"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    time.sleep(1.5)
    proc.kill()
    proc.wait(timeout=60)
    conn = connect(path, key)
    try:
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
        seen = conn.execute("select count(*) from t").fetchone()[0]
        assert seen >= 1, seen
        # A crashed WAL must still accept new writes.
        conn.execute("insert into t(v) values ('after-crash')")
        conn.commit()
        assert (
            conn.execute("select count(*) from t where v='after-crash'").fetchone()[0]
            == 1
        )
        assert conn.execute("pragma wal_checkpoint(TRUNCATE)").fetchone()[0] == 0
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_backup_roundtrip(tmp):
    """A backup A->B opens only with B, keeps every row, and leaves A usable."""
    src = make_file(tmp, "backup_src.db")
    dst = make_file(tmp, "backup_dst.db")
    create_rows(src, 300, key="key-A")
    assert backup(src, "key-A", dst, "key-B") == 1
    assert os.path.exists(dst), "backup did not create the destination"
    conn = connect(dst, key="key-B")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 300
        assert conn.execute("select name from t where id=42").fetchone() == (
            "name-00041",
        )
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()
    expect_db_error(lambda: open_probe(dst, "key-A", "select count(*) from t"))
    conn = connect(src, key="key-A")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 300
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()


def test_backup_wrong_src_key(tmp):
    """A wrong source key returns NULL and does not create the destination."""
    src = make_file(tmp, "backup_wrong.db")
    dst = make_file(tmp, "backup_wrong_out.db")
    create_rows(src, 50, key="right")
    assert backup(src, "wrong", dst, "dst-key") is None
    assert not os.path.exists(dst), "destination created after a failed backup"
    conn = connect(src, key="right")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 50
    finally:
        conn.close()


def test_backup_plaintext_src_rejected(tmp):
    """A plaintext source is not an encrypted DB: NULL and no destination."""
    src = make_file(tmp, "backup_plain.db")
    conn = sqlite3.connect(src)
    try:
        conn.execute("create table p(x)")
        conn.execute("insert into p values(1)")
        conn.commit()
    finally:
        conn.close()
    dst = make_file(tmp, "backup_plain_out.db")
    assert backup(src, "anything", dst, "k") is None
    assert not os.path.exists(dst), "destination created for a plaintext source"


def test_backup_replaces_existing_dst(tmp):
    """Backing up over an existing encrypted DB replaces its contents."""
    src = make_file(tmp, "backup_replace_src.db")
    dst = make_file(tmp, "backup_replace_dst.db")
    create_rows(src, 120, key="fresh")
    create_rows(dst, 7, key="stale")
    assert backup(src, "fresh", dst, "new-key") == 1
    conn = connect(dst, key="new-key")
    try:
        assert conn.execute("select count(*) from t").fetchone()[0] == 120
        assert conn.execute("pragma integrity_check").fetchone()[0] == "ok"
    finally:
        conn.close()
    expect_db_error(lambda: open_probe(dst, "stale", "select count(*) from t"))


def test_backup_many_rows_identical(tmp):
    """1000 rows survive the backup byte-for-byte (id and text)."""
    src = make_file(tmp, "backup_many_src.db")
    dst = make_file(tmp, "backup_many_dst.db")
    conn = connect(src, key="many-A")
    try:
        conn.execute("create table t(id integer primary key, name text)")
        conn.executemany(
            "insert into t(name) values(?)",
            [("row-%04d" % i,) for i in range(1000)],
        )
        conn.commit()
    finally:
        conn.close()
    assert backup(src, "many-A", dst, "many-B") == 1

    def rows(path, key):
        conn = connect(path, key=key)
        try:
            return conn.execute("select id, name from t order by id").fetchall()
        finally:
            conn.close()

    expected = [(i + 1, "row-%04d" % i) for i in range(1000)]
    assert rows(src, "many-A") == expected
    assert rows(dst, "many-B") == expected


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
            ("wal_supported", test_wal_supported),
            ("temp_files", test_temp_files),
            ("hex_key", test_hex_key),
            ("env_key_fallback", test_env_key_fallback),
            ("stream_same_offset_rewrite", test_stream_same_offset_rewrite),
            ("persist_journal_reuse", test_persist_journal_reuse),
            ("keyring_similar_names", test_keyring_similar_names),
            ("multipage_extend_write", test_multipage_extend_write),
            ("empty_db_page1_hole", test_empty_db_page1_hole),
            ("shrink_then_rewrite_rotates_nonce", test_shrink_then_rewrite_rotates_nonce),
            ("shrink_then_extend_rejected", test_shrink_then_extend_rejected),
            ("header_iterations", test_header_iterations),
            ("kdf1_file_still_opens", test_kdf1_file_still_opens),
            ("kdf2_default_new_file", test_kdf2_default_new_file),
            ("kdf2_parameters_clamped", test_kdf2_parameters_clamped),
            ("rekey_roundtrip", test_rekey_roundtrip),
            ("rekey_wrong_old_key_unchanged", test_rekey_wrong_old_key_unchanged),
            ("rekey_tampered_unchanged", test_rekey_tampered_unchanged),
            ("rekey_plaintext_rejected", test_rekey_plaintext_rejected),
            ("rekey_page_counts", test_rekey_page_counts),
            ("rekey_same_key", test_rekey_same_key),
            ("rekey_then_write", test_rekey_then_write),
            ("rekey_hex_keys", test_rekey_hex_keys),
            ("rekey_refuses_journal", test_rekey_refuses_journal),
            ("rekey_locked_fails", test_rekey_locked_fails),
            ("backup_roundtrip", test_backup_roundtrip),
            ("backup_wrong_src_key", test_backup_wrong_src_key),
            ("backup_plaintext_src_rejected", test_backup_plaintext_src_rejected),
            ("backup_replaces_existing_dst", test_backup_replaces_existing_dst),
            ("backup_many_rows_identical", test_backup_many_rows_identical),
            ("env_ignored_when_keyring_nonempty", test_env_ignored_when_keyring_nonempty),
            ("wal_mode", test_wal_mode),
            ("wal_concurrent_processes", test_wal_concurrent_processes),
            ("wal_crash_recovery", test_wal_crash_recovery),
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
