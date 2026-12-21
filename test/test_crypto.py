"""sqlite-everything 拡張の暗号・エンコード系関数の統合テスト。

Usage:
  python test/test_crypto.py [path-to-sqlite_everything.dll]

DLL は次の順で解決する:
  1. コマンドライン引数
  2. 環境変数 SQLITE_EVERYTHING_DLL
  3. <repo>/target/release/sqlite_everything.dll
  4. <repo>/target/debug/sqlite_everything.dll
  5. %TEMP%/opencode/sqlite-everything-target/release/sqlite_everything.dll

期待値は Python 標準ライブラリ（hashlib / hmac / base64 / urllib.parse /
html / quopri / codecs）で独立に計算して照合する。標準ライブラリに無い
blake3 は既知テストベクタ、base58 は本ファイル内の参照実装、
keccak256 は PyCryptodome があればそれを（無ければ既知ベクタ）で照合する。
`pragma_function_list` に存在しない関数は skip し、最後に
"passed: N, skipped: M, failed: K" を表示する。失敗があれば exit 1。
"""

import base64
import codecs
import hashlib
import hmac
import html
import os
import quopri
import sqlite3
import sys
import urllib.parse

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def resolve_dll() -> str:
    """DLL のパスを引数 → 環境変数 → 既定候補の順で解決する。"""
    if len(sys.argv) > 1:
        return sys.argv[1]
    env = os.environ.get("SQLITE_EVERYTHING_DLL")
    if env:
        return env
    candidates = [
        os.path.join(REPO_ROOT, "target", "release", "sqlite_everything.dll"),
        os.path.join(REPO_ROOT, "target", "debug", "sqlite_everything.dll"),
        os.path.join(
            os.environ.get("TEMP", ""),
            "opencode",
            "sqlite-everything-target",
            "release",
            "sqlite_everything.dll",
        ),
    ]
    for path in candidates:
        if os.path.isfile(path):
            return path
    sys.exit(
        "sqlite_everything.dll が見つかりません。"
        "引数か環境変数 SQLITE_EVERYTHING_DLL で指定してください。"
    )


DLL = resolve_dll()
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)
FUNCTIONS = {
    row[0] for row in con.execute("select distinct name from pragma_function_list")
}

passed = 0
skipped = 0
failures = []
skipped_names = set()


def have(name: str) -> bool:
    return name in FUNCTIONS


def check(needs, sql: str, expected, params=()) -> None:
    """1 アサーション。needs の関数が未登録なら skip する。"""
    global passed, skipped
    if isinstance(needs, str):
        needs = (needs,)
    missing = [name for name in needs if name not in FUNCTIONS]
    if missing:
        skipped += 1
        skipped_names.update(missing)
        return
    try:
        got = con.execute(sql, params).fetchone()[0]
    except Exception as exc:  # noqa: BLE001 - 失敗として記録する
        failures.append((needs, sql, params, expected, "ERROR: %s" % exc))
        return
    if got == expected:
        passed += 1
    else:
        failures.append((needs, sql, params, expected, got))


def check_error(needs, sql: str, params=()) -> None:
    """SQL エラーになることを確認する（NULL 入力の拒否など）。"""
    global passed, skipped
    if isinstance(needs, str):
        needs = (needs,)
    missing = [name for name in needs if name not in FUNCTIONS]
    if missing:
        skipped += 1
        skipped_names.update(missing)
        return
    try:
        con.execute(sql, params).fetchone()
    except sqlite3.Error:
        passed += 1
    else:
        failures.append((needs, sql, params, "SQL error", "no error"))


# ---------------------------------------------------------------------------
# 参照実装・期待値ヘルパー
# ---------------------------------------------------------------------------

SAMPLES = ["", "abc", "hello", "日本語", "The quick brown fox jumps over the lazy dog"]


def html_escape_ref(text: str) -> str:
    # html.escape は ' を &#x27; にするため、実装と同じ &#39; に揃える。
    return html.escape(text, quote=True).replace("&#x27;", "&#39;")


def base58_encode_ref(data: bytes) -> str:
    alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
    zeros = len(data) - len(data.lstrip(b"\0"))
    number = int.from_bytes(data, "big")
    digits = []
    while number:
        number, rem = divmod(number, 58)
        digits.append(alphabet[rem])
    return "1" * zeros + "".join(reversed(digits))


def xor_ref(data: bytes, key: bytes) -> bytes:
    return bytes(byte ^ key[i % len(key)] for i, byte in enumerate(data))


def as_sql_value(raw: bytes):
    """デコード結果の型規則（UTF-8 なら TEXT、そうでなければ BLOB）に合わせる。"""
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError:
        return raw


try:
    from Crypto.Hash import keccak as _keccak

    def keccak256_ref(data: bytes) -> str:
        digest = _keccak.new(digest_bits=256)
        digest.update(data)
        return digest.hexdigest()

except ImportError:  # PyCryptodome が無い環境
    keccak256_ref = None

# PyCryptodome が無い場合に使う既知ベクタ（Ethereum でも使われる Keccak-256）。
KECCAK256_KNOWN = {
    b"": "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
    b"abc": "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45",
}

# ---------------------------------------------------------------------------
# ハッシュ（TEXT 入力を UTF-8 バイト列としてハッシュ）
# ---------------------------------------------------------------------------

for text in SAMPLES:
    raw = text.encode("utf-8")
    check("sha256", "select sha256(?)", hashlib.sha256(raw).hexdigest(), (text,))
    check("sha512", "select sha512(?)", hashlib.sha512(raw).hexdigest(), (text,))
    check("md5", "select md5(?)", hashlib.md5(raw).hexdigest(), (text,))
    check("sha1", "select sha1(?)", hashlib.sha1(raw).hexdigest(), (text,))
    check("sha3_256", "select sha3_256(?)", hashlib.sha3_256(raw).hexdigest(), (text,))
    check("sha384", "select sha384(?)", hashlib.sha384(raw).hexdigest(), (text,))
    check(
        "blake2b_256",
        "select blake2b_256(?)",
        hashlib.blake2b(raw, digest_size=32).hexdigest(),
        (text,),
    )

# BLOB 入力も受け付ける（sha256 / hex_encode / base64_encode 系）。
check("sha256", "select sha256(?)", hashlib.sha256(b"\x00\xff").hexdigest(), (b"\x00\xff",))

# blake3: Python に実装が無いため既知の公式テストベクタと性質で検証する。
check(
    "blake3",
    "select blake3('abc')",
    "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85",
)
check("blake3", "select length(blake3('abc'))", 64)
check("blake3", "select blake3('abc') = blake3('abc')", 1)
check("blake3", "select blake3('a') = blake3('b')", 0)

# keccak256 は SHA-3 とパディングだけが異なる。
for text in ("", "abc"):
    if keccak256_ref is not None:
        expected = keccak256_ref(text.encode("utf-8"))
    else:
        expected = KECCAK256_KNOWN[text.encode("utf-8")]
    check("keccak256", "select keccak256(?)", expected, (text,))
check(("keccak256", "sha3_256"), "select keccak256('abc') = sha3_256('abc')", 0)

# ---------------------------------------------------------------------------
# HMAC / PBKDF2
# ---------------------------------------------------------------------------

for key, msg in [
    ("key", "The quick brown fox jumps over the lazy dog"),
    ("", ""),
    ("日本語", "abc"),
]:
    key_b, msg_b = key.encode("utf-8"), msg.encode("utf-8")
    check(
        "hmac_sha256",
        "select hmac_sha256(?, ?)",
        hmac.new(key_b, msg_b, hashlib.sha256).hexdigest(),
        (key, msg),
    )
    check(
        "hmac_sha512",
        "select hmac_sha512(?, ?)",
        hmac.new(key_b, msg_b, hashlib.sha512).hexdigest(),
        (key, msg),
    )
    check(
        "hmac_sha1",
        "select hmac_sha1(?, ?)",
        hmac.new(key_b, msg_b, hashlib.sha1).hexdigest(),
        (key, msg),
    )

for iterations in (1, 2, 4096):
    check(
        "pbkdf2_sha256",
        "select pbkdf2_sha256(?, ?, ?)",
        hashlib.pbkdf2_hmac("sha256", b"password", b"salt", iterations, 32).hex(),
        ("password", "salt", iterations),
    )
check(
    "pbkdf2_sha256",
    "select pbkdf2_sha256(?, ?, ?)",
    hashlib.pbkdf2_hmac("sha256", "パス".encode(), "ソルト".encode(), 10, 32).hex(),
    ("パス", "ソルト", 10),
)

# ---------------------------------------------------------------------------
# hex / base64 / base64url
# ---------------------------------------------------------------------------

for text in SAMPLES:
    raw = text.encode("utf-8")
    check("hex_encode", "select hex_encode(?)", raw.hex(), (text,))
    check("hex_decode", "select hex_decode(?)", text, (raw.hex(),))
    check(
        "base64_encode",
        "select base64_encode(?)",
        base64.b64encode(raw).decode("ascii"),
        (text,),
    )
    check(
        "base64_decode",
        "select base64_decode(?)",
        text,
        (base64.b64encode(raw).decode("ascii"),),
    )

check("hex_encode", "select hex_encode(?)", "00ff", (b"\x00\xff",))
check("hex_decode", "select hex_decode(' de ad be ef ')", bytes.fromhex("deadbeef"))
check("hex_decode", "select hex_decode(?)", b"\xff", ("ff",))
check("hex_decode", "select hex_decode('zz')", None)
check("hex_decode", "select hex_decode('abc')", None)  # 奇数長は不正
check("base64_decode", "select base64_decode('aGVsbG8')", "hello")  # パディング省略可
check("base64_decode", "select base64_decode('!!!')", None)

for raw in (b"", b"hello", b"\xfb\xff", b"\x00\x00"):
    encoded = base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")
    check("base64url_encode", "select base64url_encode(?)", encoded, (raw,))
    check("base64url_decode", "select base64url_decode(?)", as_sql_value(raw), (encoded,))
check("base64url_decode", "select base64url_decode('aGVsbG8=')", "hello")  # パディング許容
check("base64url_decode", "select base64url_decode('+/8')", None)  # 標準アルファベットは不正

# ---------------------------------------------------------------------------
# URL / HTML
# ---------------------------------------------------------------------------

for text in SAMPLES:
    encoded = urllib.parse.quote(text, safe="-._~")
    check("url_encode", "select url_encode(?)", encoded, (text,))
    check("url_decode", "select url_decode(?)", text, (encoded,))

check("url_encode", "select url_encode('a b')", "a%20b")
check("url_encode", "select url_encode('AZaz09-._~')", "AZaz09-._~")
check("url_decode", "select url_decode('a+b%20c')", "a+b c")  # + はリテラル
check("url_decode", "select url_decode('%FF')", urllib.parse.unquote_to_bytes("%FF"))

for text in ("", '<a href="x">&\'', "日本語 & more"):
    check("html_escape", "select html_escape(?)", html_escape_ref(text), (text,))

# ---------------------------------------------------------------------------
# 追加エンコード: base32 / base32hex / base58 / ascii85 / quoted-printable
# ---------------------------------------------------------------------------

for text in SAMPLES:
    raw = text.encode("utf-8")
    encoded = base64.b32encode(raw).decode("ascii")
    check("base32_encode", "select base32_encode(?)", encoded, (text,))
    check("base32_decode", "select base32_decode(?)", text, (encoded,))
check("base32_decode", "select base32_decode('A')", None)  # 不可能な長さ
check("base32_decode", "select base32_decode('MZ')", None)  # 非正規な端数ビット

for text in ("", "foobar", "日本語"):
    raw = text.encode("utf-8")
    if hasattr(base64, "b32hexencode"):
        encoded = base64.b32hexencode(raw).decode("ascii")
        check("base32hex_encode", "select base32hex_encode(?)", encoded, (text,))
    elif text == "foobar":  # 古い Python 向けの RFC 4648 固定ベクタ
        encoded = "CPNMUOJ1E8======"
        check("base32hex_encode", "select base32hex_encode('foobar')", encoded)
    else:
        continue
    check("base32hex_decode", "select base32hex_decode(?)", text, (encoded,))

for text in SAMPLES:
    encoded = base58_encode_ref(text.encode("utf-8"))
    check("base58_encode", "select base58_encode(?)", encoded, (text,))
    check("base58_decode", "select base58_decode(?)", text, (encoded,))
check("base58_decode", "select base58_decode('0OIl')", None)  # アルファベット外

for text in ("", "hello", "abc", "Man is distinguished"):
    raw = text.encode("utf-8")
    encoded = base64.a85encode(raw).decode("ascii")
    check("ascii85_encode", "select ascii85_encode(?)", encoded, (text,))
    check("ascii85_decode", "select ascii85_decode(?)", text, (encoded,))
check("ascii85_decode", "select ascii85_decode('<~BOu!rDZ~>')", "hello")
check("ascii85_decode", "select ascii85_decode('!')", None)  # 1 文字の最終グループ

check(
    "quoted_printable_encode",
    "select quoted_printable_encode('a=b')",
    quopri.encodestring(b"a=b").decode("ascii"),
)
check(
    "quoted_printable_decode",
    "select quoted_printable_decode(quoted_printable_encode(?))",
    "日本語 = trailing  \nnext\tline",
    ("日本語 = trailing  \nnext\tline",),
)
check("quoted_printable_decode", "select quoted_printable_decode('abc=\ndef')", "abcdef")
check("quoted_printable_decode", "select quoted_printable_decode('bad=zz')", None)
check("quoted_printable_decode", "select quoted_printable_decode('lone=')", None)

# ---------------------------------------------------------------------------
# rot13 / binary / xor
# ---------------------------------------------------------------------------

for text in ("", "Hello, World! 123", "abcXYZ", "日本語"):
    check("rot13", "select rot13(?)", codecs.encode(text, "rot13"), (text,))
check("rot13", "select rot13(rot13(?))", "abcXYZ", ("abcXYZ",))

for n in (0, 1, 10, 42, -42, 2**62):
    expected = ("-" + format(abs(n), "b")) if n < 0 else format(n, "b")
    check("binary_encode", "select binary_encode(?)", expected, (n,))
    check("binary_decode", "select binary_decode(?)", n, (expected,))
check("binary_decode", "select binary_decode('102')", None)
check("binary_decode", "select binary_decode('')", None)

for data, key in (("abc", "k"), ("hello", "key"), ("", "k"), ("日本語", "kB")):
    encoded = xor_ref(data.encode("utf-8"), key.encode("utf-8")).hex()
    check("xor_hex", "select xor_hex(?, ?)", encoded, (data, key))
    check("xor_unhex", "select xor_unhex(?, ?)", data, (encoded, key))
check("xor_hex", "select xor_hex('abc', '')", None)  # 空キーは不正

# ---------------------------------------------------------------------------
# 定数時間比較
# ---------------------------------------------------------------------------

for a, b, expected in (
    ("abc", "abc", 1),
    ("abc", "abd", 0),
    ("abc", "ab", 0),
    ("", "", 1),
    ("日本語", "日本語", 1),
):
    check("constant_time_eq", "select constant_time_eq(?, ?)", expected, (a, b))

# ---------------------------------------------------------------------------
# エラー系: NULL や範囲外の引数は SQL エラー
# ---------------------------------------------------------------------------

check_error("sha256", "select sha256(NULL)")
check_error("md5", "select md5(NULL)")
check_error("hmac_sha1", "select hmac_sha1('key', NULL)")
check_error("pbkdf2_sha256", "select pbkdf2_sha256('p', 's', 0)")
check_error("pbkdf2_sha256", "select pbkdf2_sha256('p', 's', -1)")

# ---------------------------------------------------------------------------
# 集計
# ---------------------------------------------------------------------------

for needs, sql, params, expected, got in failures:
    print("FAIL [%s] %s  params=%r" % (", ".join(needs), sql, params))
    print("  expected: %r" % (expected,))
    print("  got:      %r" % (got,))

if skipped_names:
    print("skipped (未登録): %s" % ", ".join(sorted(skipped_names)))

print("passed: %d, skipped: %d, failed: %d" % (passed, skipped, len(failures)))
sys.exit(1 if failures else 0)
