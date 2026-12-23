"""enc_crypto モジュールの検証テスト。

DLL を sqlite3 拡張としてロードし（HMAC の既知ベクタ用）、暗号プリミティブは
同じ DLL が公開する C ABI ブリッジ経由で呼び出す。

注意: `src/lib.rs` の init() はまだ enc_crypto::register() を呼んでいないため、
SQL スカラー関数 (enc_*) は通常のビルドでは存在しない。存在する場合は追加で
SQL 経由の往復・改ざん・誤ページ検証も実行し、無い場合は SKIP と表示する。

使い方:
    python test/enc_crypto.py <sqlite_everything.dll>
"""

import ctypes
import hashlib
import os
import sqlite3
import sys
import tempfile
from ctypes import POINTER, c_char_p, c_size_t, c_ubyte, c_uint32

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\wasm-sub-enccrypto-target\release\sqlite_everything.dll"
)

TAG_LEN = 16
PAGE_IV_LEN = 16
PAGE_OVERHEAD = PAGE_IV_LEN + TAG_LEN
KEY_LEN = 64


# --------------------------------------------------------------------------
# DLL ヘルパ
# --------------------------------------------------------------------------


class EncCrypto:
    def __init__(self, path):
        self.lib = ctypes.CDLL(path)

        self.lib.sqlite_everything_enc_derive_key.argtypes = [
            c_char_p, c_size_t, c_char_p, c_size_t, POINTER(c_ubyte)
        ]
        self.lib.sqlite_everything_enc_derive_key.restype = ctypes.c_int

        self.lib.sqlite_everything_enc_derive_key_argon2.argtypes = [
            c_char_p, c_size_t, c_char_p, c_size_t, c_uint32, c_uint32,
            POINTER(c_ubyte)
        ]
        self.lib.sqlite_everything_enc_derive_key_argon2.restype = ctypes.c_int

        for name in ("sqlite_everything_enc_encrypt_page",
                     "sqlite_everything_enc_decrypt_page"):
            fn = getattr(self.lib, name)
            fn.argtypes = [
                c_char_p, c_uint32, c_char_p, c_size_t, POINTER(c_ubyte), c_size_t
            ]
            fn.restype = ctypes.c_ssize_t

        self.lib.sqlite_everything_enc_ctr_raw.argtypes = [
            c_char_p, c_char_p, c_char_p, c_size_t, POINTER(c_ubyte), c_size_t
        ]
        self.lib.sqlite_everything_enc_ctr_raw.restype = ctypes.c_ssize_t

    def derive_key(self, passphrase, salt):
        out = (c_ubyte * KEY_LEN)()
        rc = self.lib.sqlite_everything_enc_derive_key(
            passphrase, len(passphrase), salt, len(salt), out
        )
        if rc != 0:
            raise RuntimeError("derive_key failed")
        return bytes(out)

    def derive_key_argon2(self, passphrase, salt, memory_kib, iterations):
        out = (c_ubyte * KEY_LEN)()
        rc = self.lib.sqlite_everything_enc_derive_key_argon2(
            passphrase, len(passphrase), salt, len(salt), memory_kib, iterations, out
        )
        if rc != 0:
            raise RuntimeError("derive_key_argon2 failed")
        return bytes(out)

    def encrypt_page(self, key, page_no, data):
        cap = PAGE_OVERHEAD + len(data)
        out = (c_ubyte * max(cap, 1))()
        n = self.lib.sqlite_everything_enc_encrypt_page(
            key, page_no, data, len(data), out, cap
        )
        if n < 0:
            raise RuntimeError("encrypt_page failed")
        return bytes(out[:n])

    def decrypt_page(self, key, page_no, data):
        cap = max(len(data), 1)
        out = (c_ubyte * cap)()
        n = self.lib.sqlite_everything_enc_decrypt_page(
            key, page_no, data, len(data), out, cap
        )
        return None if n < 0 else bytes(out[:n])

    def ctr_raw(self, key, iv, data):
        out = (c_ubyte * max(len(data), 1))()
        n = self.lib.sqlite_everything_enc_ctr_raw(
            key, iv, data, len(data), out, len(data)
        )
        if n < 0:
            raise RuntimeError("ctr_raw failed")
        return bytes(out[:n])


# --------------------------------------------------------------------------
# テスト
# --------------------------------------------------------------------------

TESTS = []


def test(fn):
    TESTS.append(fn)
    return fn


def hx(s):
    return bytes.fromhex(s)


def load_sql(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.execute("select load_extension(?, ?)", (dll, "sqlite3_extension_init"))
    # lib.rs の init() は enc_crypto::register を呼ばないため、モジュール自身が
    # 公開するエントリポイントで enc_* SQL 関数を追加登録する。
    try:
        con.execute(
            "select load_extension(?, ?)",
            (dll, "sqlite_everything_enc_crypto_init"),
        )
    except sqlite3.OperationalError:
        pass  # エントリポイントが無いビルドでは SQL テストを SKIP
    return con


# enc_seal のヘッダ: magic(5) | version(1) | salt(16) | iv(16) | tag(32)
SEAL_HEADER_LEN = 5 + 1 + 16 + 16 + 32
# enc_file_encrypt のヘッダ: magic(5) | version(1) | salt(16) | base_iv(16)
FILE_HEADER_LEN = 5 + 1 + 16 + 16
CHUNK = 64 * 1024


def pattern(n):
    """非 UTF-8 になり得る決定的なバイト列。"""
    return bytes((i * 131 + 17) & 0xFF for i in range(n))


def sql_seal(con, passphrase, data):
    return con.execute("select enc_seal(?, ?)", (passphrase, data)).fetchone()[0]


def sql_open(con, passphrase, sealed):
    value = con.execute("select enc_open(?, ?)", (passphrase, sealed)).fetchone()[0]
    if value is None:
        return None
    return value.encode("utf-8") if isinstance(value, str) else bytes(value)


def sql_file_encrypt(con, src, dst, passphrase):
    return con.execute(
        "select enc_file_encrypt(?, ?, ?)", (str(src), str(dst), passphrase)
    ).fetchone()[0]


def sql_file_decrypt(con, src, dst, passphrase):
    return con.execute(
        "select enc_file_decrypt(?, ?, ?)", (str(src), str(dst), passphrase)
    ).fetchone()[0]


def temp_leftovers(directory, out_name):
    prefix = f".{out_name}.tmp-"
    return [n for n in os.listdir(directory) if n.startswith(prefix)]


def make_tests(enc, con):
    @test
    def nist_ctr_aes256_known_answer():
        """NIST SP 800-38A F.5.5 CTR-AES256 の既知ベクタ"""
        key = hx("603deb1015ca71be2b73aef0857d7781"
                 "1f352c073b6108d72d9810a30914dff4")
        iv = hx("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")
        plaintext = hx(
            "6bc1bee22e409f96e93d7e117393172a"
            "ae2d8a571e03ac9c9eb76fac45af8e51"
            "30c81c46a35ce411e5fbc1191a0a52ef"
            "f69f2445df4f9b17ad2b417be66c3710"
        )
        expected = hx(
            "601ec313775789a5b7a7f504bbf3d228"
            "f443e3ca4d62b59aca84e990cacaf5c5"
            "2b0930daa23de94ce87017ba2d84988d"
            "dfc9c58db67aada613c2dd08457941a6"
        )
        got = enc.ctr_raw(key, iv, plaintext)
        assert got == expected, f"expected {expected.hex()}, got {got.hex()}"
        # 要件で明示された 2 ブロック目までを個別に確認
        assert got[:16].hex() == "601ec313775789a5b7a7f504bbf3d228"
        assert got[16:32].hex() == "f443e3ca4d62b59aca84e990cacaf5c5"

    @test
    def rfc4231_hmac_sha256_case_2():
        """RFC 4231 Test Case 2 の HMAC-SHA256（SQL の hmac_sha256 経由）"""
        got = con.execute(
            "select hmac_sha256(?, ?)", ("Jefe", "what do ya want for nothing?")
        ).fetchone()[0]
        expected = ("5bdcc146bf60754e6a042426089575c7"
                    "5a003f089d2739839dec58b964ec3843")
        assert got == expected, f"expected {expected}, got {got}"

    @test
    def pbkdf2_matches_hashlib():
        """PBKDF2-HMAC-SHA256 10 万回・64 バイト出力が hashlib と一致"""
        for passphrase, salt in [
            (b"correct horse battery staple", b"page salt"),
            (b"", b""),
            (b"password", b"salt"),
        ]:
            got = enc.derive_key(passphrase, salt)
            expected = hashlib.pbkdf2_hmac(
                "sha256", passphrase, salt, 100_000, dklen=KEY_LEN
            )
            assert got == expected, f"passphrase={passphrase!r} salt={salt!r}"

    @test
    def argon2id_matches_reference():
        """Argon2id の鍵導出が Python argon2-cffi と一致（64 バイト出力）"""
        try:
            from argon2.low_level import Type, hash_secret_raw
        except ImportError:
            raise Skip("argon2-cffi が未インストール")
        for passphrase, salt in [
            (b"correct horse battery staple", b"0123456789abcdef"),
            (b"", b"page salt"),
        ]:
            for memory_kib, iterations in [(8192, 1), (16384, 2)]:
                got = enc.derive_key_argon2(
                    passphrase, salt, memory_kib, iterations
                )
                expected = hash_secret_raw(
                    secret=passphrase,
                    salt=salt,
                    time_cost=iterations,
                    memory_cost=memory_kib,
                    parallelism=1,
                    hash_len=KEY_LEN,
                    type=Type.ID,
                )
                assert got == expected, (
                    f"pass={passphrase!r} salt={salt!r} "
                    f"m={memory_kib} t={iterations}"
                )

    @test
    def argon2id_is_deterministic_and_parameter_sensitive():
        """同じ入力は同じ鍵、salt・メモリ・反復の違いで鍵が変わる"""
        salt = b"0123456789abcdef"
        base = enc.derive_key_argon2(b"pass", salt, 8192, 2)
        assert base == enc.derive_key_argon2(b"pass", salt, 8192, 2)
        assert base != enc.derive_key_argon2(b"pass", b"fedcba9876543210", 8192, 2)
        assert base != enc.derive_key_argon2(b"pass", salt, 16384, 2)
        assert base != enc.derive_key_argon2(b"pass", salt, 8192, 3)
        assert base != enc.derive_key_argon2(b"other", salt, 8192, 2)
        # PBKDF2 とは別の鍵（KDF の取り違えを検出できる）
        assert base != enc.derive_key(b"pass", salt)

    @test
    def argon2id_rejects_short_salt():
        """Argon2 の最小 salt 長（8 バイト）未満は C ABI が -1 を返す"""
        try:
            enc.derive_key_argon2(b"pass", b"short", 8192, 1)
        except RuntimeError:
            return
        raise AssertionError("short salt was accepted")

    @test
    def key_layout_is_stable():
        """鍵導出は決定的で、salt が違えば鍵も違う"""
        a = enc.derive_key(b"pass", b"salt")
        b = enc.derive_key(b"pass", b"salt")
        c = enc.derive_key(b"pass", b"other")
        assert a == b
        assert a != c

    @test
    def roundtrip_various_lengths():
        """空平文・非 16 倍数・境界長・全ページ番号で往復"""
        key = enc.derive_key(b"pass", b"salt")
        for page in (0, 1, 7, 0xFFFFFFFF):
            for length in (0, 1, 15, 16, 17, 31, 1000, 4096):
                plaintext = bytes((i * 31 + 7) & 0xFF for i in range(length))
                sealed = enc.encrypt_page(key, page, plaintext)
                assert len(sealed) == PAGE_OVERHEAD + length
                assert enc.decrypt_page(key, page, sealed) == plaintext, (
                    f"page={page} length={length}"
                )

    @test
    def encryption_uses_fresh_iv():
        """同一ページを再暗号化すると IV も暗号文も変わる（keystream 再利用なし）"""
        key = enc.derive_key(b"pass", b"salt")
        data = b"same page content"
        a = enc.encrypt_page(key, 10, data)
        b = enc.encrypt_page(key, 10, data)
        assert a[:PAGE_IV_LEN] != b[:PAGE_IV_LEN], "IV reused"
        assert a[PAGE_OVERHEAD:] != b[PAGE_OVERHEAD:], "keystream reused"
        assert enc.decrypt_page(key, 10, a) == data
        assert enc.decrypt_page(key, 10, b) == data
        c = enc.encrypt_page(key, 11, data)
        assert enc.decrypt_page(key, 11, c) == data

    @test
    def iv_is_authenticated():
        """IV を差し替えると MAC で拒否される"""
        key = enc.derive_key(b"pass", b"salt")
        data = b"page with an authenticated iv"
        a = enc.encrypt_page(key, 3, data)
        b = enc.encrypt_page(key, 3, data)
        swapped = b[:PAGE_IV_LEN] + a[PAGE_IV_LEN:]
        assert enc.decrypt_page(key, 3, swapped) is None

    @test
    def tampering_is_detected():
        """1 ビット反転（タグ・暗号文の全ビット）で復号が None"""
        key = enc.derive_key(b"pass", b"salt")
        sealed = enc.encrypt_page(key, 42, b"page data that must stay intact")
        for bit in range(len(sealed) * 8):
            bad = bytearray(sealed)
            bad[bit // 8] ^= 1 << (bit % 8)
            assert enc.decrypt_page(key, 42, bytes(bad)) is None, f"bit {bit}"

    @test
    def wrong_page_is_rejected():
        """誤ったページ番号では None"""
        key = enc.derive_key(b"pass", b"salt")
        sealed = enc.encrypt_page(key, 5, b"page five")
        assert enc.decrypt_page(key, 6, sealed) is None
        assert enc.decrypt_page(key, 5, sealed) == b"page five"

    @test
    def wrong_key_is_rejected():
        """誤った鍵では None"""
        key = enc.derive_key(b"pass", b"salt")
        other = enc.derive_key(b"other", b"salt")
        sealed = enc.encrypt_page(key, 1, b"secret page")
        assert enc.decrypt_page(other, 1, sealed) is None

    @test
    def short_input_is_rejected():
        """IV+タグ長未満の入力は None"""
        key = enc.derive_key(b"pass", b"salt")
        for length in range(PAGE_OVERHEAD):
            assert enc.decrypt_page(key, 0, b"\x00" * length) is None

    @test
    def seal_open_roundtrip():
        """enc_seal/enc_open の往復（空・非 16 倍数・1 MiB・テキスト）"""
        for length in (0, 1, 15, 16, 17, 31, 1000, 1024 * 1024):
            data = pattern(length)
            sealed = sql_seal(con, b"pass phrase", data)
            assert isinstance(sealed, bytes)
            assert len(sealed) == SEAL_HEADER_LEN + length
            assert sql_open(con, b"pass phrase", sealed) == data, f"length={length}"
        text = "日本語テキスト".encode("utf-8")
        opened = con.execute(
            "select enc_open(?, ?)", (b"pw", sql_seal(con, b"pw", text))
        ).fetchone()[0]
        assert opened == "日本語テキスト", f"got {opened!r}"

    @test
    def seal_uses_fresh_salt_and_iv():
        """同じ平文でも毎回 salt/IV が異なる"""
        data = b"same plaintext"
        a = sql_seal(con, b"pw", data)
        b = sql_seal(con, b"pw", data)
        assert a != b
        assert a[6:6 + 16] != b[6:6 + 16], "salt reused"
        assert a[22:38] != b[22:38], "iv reused"
        assert a[SEAL_HEADER_LEN:] != b[SEAL_HEADER_LEN:], "ciphertext reused"

    @test
    def seal_wrong_key_is_rejected():
        """誤ったパスフレーズでは enc_open が NULL"""
        sealed = sql_seal(con, b"right", b"secret payload")
        assert sql_open(con, b"wrong", sealed) is None

    @test
    def seal_tamper_is_detected():
        """ヘッダ・タグ・暗号文の 1 バイト改ざんで NULL"""
        sealed = sql_seal(con, b"pw", b"payload that must stay intact")
        for offset, label in [
            (0, "magic"),
            (5, "version"),
            (6, "salt"),
            (22, "iv"),
            (38, "tag"),
            (SEAL_HEADER_LEN, "ciphertext"),
        ]:
            bad = bytearray(sealed)
            bad[offset] ^= 0x01
            assert sql_open(con, b"pw", bytes(bad)) is None, f"{label} @ {offset}"

    @test
    def seal_truncation_is_rejected():
        """切り詰めた封緘データは NULL"""
        sealed = sql_seal(con, b"pw", b"1234567890")
        for cut in (1, 10, 32, SEAL_HEADER_LEN - 1, SEAL_HEADER_LEN):
            truncated = sealed[:cut]
            assert sql_open(con, b"pw", truncated) is None, f"cut={cut}"

    @test
    def file_roundtrip_various_sizes():
        """ファイル暗号化の往復（0・1・64 KiB・64 KiB+1・数 MiB）"""
        sizes = (0, 1, CHUNK, CHUNK + 1, 3 * 1024 * 1024 + 123)
        with tempfile.TemporaryDirectory() as d:
            for size in sizes:
                src = os.path.join(d, f"in-{size}")
                enc = os.path.join(d, f"enc-{size}")
                out = os.path.join(d, f"out-{size}")
                data = pattern(size)
                with open(src, "wb") as f:
                    f.write(data)
                assert sql_file_encrypt(con, src, enc, b"file pass") == 1
                assert sql_file_decrypt(con, enc, out, b"file pass") == 1
                with open(out, "rb") as f:
                    assert f.read() == data, f"size={size}"

    @test
    def file_wrong_key_leaves_no_output():
        """誤鍵では失敗し out_path を作らず、既存ファイルも変更しない"""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "in")
            enc = os.path.join(d, "enc")
            out = os.path.join(d, "out")
            with open(src, "wb") as f:
                f.write(b"data" * 1000)
            assert sql_file_encrypt(con, src, enc, b"right") == 1
            assert sql_file_decrypt(con, enc, out, b"wrong") is None
            assert not os.path.exists(out), "out_path must not be created"
            assert temp_leftovers(d, "out") == [], "temporary file left behind"
            with open(out, "wb") as f:
                f.write(b"sentinel")
            assert sql_file_decrypt(con, enc, out, b"wrong") is None
            with open(out, "rb") as f:
                assert f.read() == b"sentinel", "existing out_path was modified"

    @test
    def file_tamper_is_detected():
        """暗号化ファイルの 1 バイト改ざんで失敗し out を作らない"""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "in")
            enc = os.path.join(d, "enc")
            out = os.path.join(d, "out")
            with open(src, "wb") as f:
                f.write(pattern(CHUNK + 100))
            assert sql_file_encrypt(con, src, enc, b"pw") == 1
            with open(enc, "rb") as f:
                blob = bytearray(f.read())
            for offset in (0, 5, 6, 22, FILE_HEADER_LEN, FILE_HEADER_LEN + 32,
                           len(blob) // 2, len(blob) - 1):
                bad = bytearray(blob)
                bad[offset] ^= 0x80
                bad_path = os.path.join(d, f"bad-{offset}")
                with open(bad_path, "wb") as f:
                    f.write(bad)
                assert sql_file_decrypt(con, bad_path, out, b"pw") is None, (
                    f"offset={offset}"
                )
                assert not os.path.exists(out)
                assert temp_leftovers(d, "out") == []

    @test
    def file_truncation_is_detected():
        """ヘッダ切り詰め・末尾切り詰め・最終チャンク丸ごと削除で失敗"""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "in")
            enc = os.path.join(d, "enc")
            out = os.path.join(d, "out")
            with open(src, "wb") as f:
                f.write(pattern(2 * CHUNK + 7))
            assert sql_file_encrypt(con, src, enc, b"pw") == 1
            with open(enc, "rb") as f:
                blob = f.read()
            cases = {
                "header-short": blob[:FILE_HEADER_LEN - 1],
                "header-only": blob[:FILE_HEADER_LEN],
                "one-byte-short": blob[:-1],
                "sentinel-removed": blob[:-32],
            }
            for label, data in cases.items():
                path = os.path.join(d, label)
                with open(path, "wb") as f:
                    f.write(data)
                assert sql_file_decrypt(con, path, out, b"pw") is None, label
                assert not os.path.exists(out), label
                assert temp_leftovers(d, "out") == [], label

    @test
    def file_empty_input_is_rejected():
        """完全に空の入力（ヘッダ未満）は NULL"""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "empty")
            out = os.path.join(d, "out")
            open(src, "wb").close()
            assert sql_file_decrypt(con, src, out, b"pw") is None
            assert not os.path.exists(out)

    @test
    def file_output_is_owner_only():
        """復号後の出力（一時ファイル由来）は所有者のみ RW（POSIX のみ）"""
        if os.name != "posix":
            raise Skip("POSIX のパーミッション検査はこの OS では対象外")
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "in")
            enc_path = os.path.join(d, "enc")
            out = os.path.join(d, "out")
            with open(src, "wb") as f:
                f.write(pattern(4096))
            assert sql_file_encrypt(con, src, enc_path, b"pw") == 1
            assert sql_file_decrypt(con, enc_path, out, b"pw") == 1
            mode = os.stat(out).st_mode & 0o777
            assert mode & 0o077 == 0, f"mode {mode:o}"

    @test
    def sql_scalars_if_registered():
        """enc_* SQL 関数が登録されていれば SQL 経由でも検証（未接続なら SKIP）"""
        try:
            con.execute("select enc_derive_key('p', 's')").fetchone()
        except sqlite3.OperationalError:
            raise Skip("enc_* SQL 関数が未登録（lib.rs の init() 未接続）")
        key_hex = con.execute("select enc_derive_key('p', 's')").fetchone()[0]
        assert len(key_hex) == KEY_LEN * 2
        sealed = con.execute(
            "select enc_encrypt_page(?, 3, 'hello page')", (key_hex,)
        ).fetchone()[0]
        opened = con.execute(
            "select enc_decrypt_page(?, 3, ?)", (key_hex, sealed)
        ).fetchone()[0]
        assert opened == "hello page"
        assert con.execute(
            "select enc_decrypt_page(?, 4, ?)", (key_hex, sealed)
        ).fetchone()[0] is None
        assert con.execute(
            "select enc_decrypt_page(?, 3, 'zz')", (key_hex,)
        ).fetchone()[0] is None


class Skip(Exception):
    pass


def main():
    dll = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_DLL
    print(f"DLL: {dll}")
    enc = EncCrypto(dll)
    con = load_sql(dll)

    make_tests(enc, con)

    passed = failed = skipped = 0
    for fn in TESTS:
        name = fn.__name__
        try:
            fn()
        except Skip as e:
            skipped += 1
            print(f"SKIP {name}: {e}")
        except Exception as e:  # noqa: BLE001 - 失敗内容を必ず表示する
            failed += 1
            print(f"FAIL {name}: {e}")
        else:
            passed += 1
            print(f"PASS {name}")

    print(f"\n{passed} passed, {failed} failed, {skipped} skipped")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
