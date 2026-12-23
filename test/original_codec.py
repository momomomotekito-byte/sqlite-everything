"""sqlite-everything の original_codec モジュールの統合テスト。

Usage:
  python test/original_codec.py [path-to-sqlite_everything.dll]

検証対象: punycode_encode, punycode_decode, hashids_encode, hashids_decode,
         base91_encode, base91_decode。

参照実装 (入っていれば突き合わせる):
  - punycode: Python 標準の str コーデック (RFC 3492)
  - hashids:  pip install hashids
  - base91:   pip install pybase91
関数が登録されていないビルドではアサーションを skip し、最後に
`passed: N, skipped: M, failed: K` と参照実装と一致した件数を出力する。
失敗が 1 件でもあれば exit 1。
"""
import os
import random
import sqlite3
import sys

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\wasm-sub-origcodec-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("SX_DLL", DEFAULT_DLL)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
skipped = 0
failed = []
reference_matches = 0

# 任意の参照実装。
try:
    import hashids as ref_hashids
except Exception:  # noqa: BLE001
    ref_hashids = None
try:
    import pybase91 as ref_base91
except Exception:  # noqa: BLE001
    ref_base91 = None


# --- 実行・集計のヘルパー -----------------------------------------------------


def query(sql, params=()):
    return con.execute(sql, params).fetchone()[0]


def lit(text):
    return "'" + text.replace("'", "''") + "'"


def has_function(name):
    try:
        rows = con.execute(
            "select count(*) from pragma_function_list where name = ?", (name,)
        ).fetchall()
        return any(row[0] for row in rows)
    except sqlite3.OperationalError:
        return True


def check(label, got, expected):
    global passed
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))


def check_ref(label, got, expected):
    """参照実装との一致を数えるアサーション。"""
    global reference_matches
    if got == expected:
        reference_matches += 1
        check(label, got, expected)
    else:
        check(label, got, expected)


def call(name, *args):
    parts = []
    for a in args:
        if a is None:
            parts.append("NULL")
        elif isinstance(a, str):
            parts.append(lit(a))
        elif isinstance(a, bytes):
            parts.append("x'" + a.hex() + "'")
        else:
            parts.append(str(a))
    return f"{name}({', '.join(parts)})"


def run(label, sql, fn, params=()):
    """関数が未登録なら skip、それ以外は SQL を実行して値を返す。"""
    global skipped
    if fn and not has_function(fn):
        skipped += 1
        return _MISSING
    try:
        return query(sql, params)
    except sqlite3.OperationalError as exc:
        if "no such function" in str(exc).lower():
            skipped += 1
            return _MISSING
        raise


_MISSING = object()


def expect(label, name, args, expected):
    got = run(label, "select " + call(name, *args), name)
    if got is not _MISSING:
        check(label, got, expected)


def expect_ref(label, name, args, expected):
    got = run(label, "select " + call(name, *args), name)
    if got is not _MISSING:
        check_ref(label, got, expected)


def expect_error(label, name, args):
    global skipped, passed
    if name and not has_function(name):
        skipped += 1
        return
    try:
        query("select " + call(name, *args))
    except sqlite3.Error:
        passed += 1
        return
    except Exception as exc:  # noqa: BLE001
        failed.append((label, "error", repr(exc)))
        return
    failed.append((label, "error", "no error"))


# --- Punycode ---------------------------------------------------------------

print("== punycode ==")
for plain, encoded in [
    ("münchen", "mnchen-3ya"),
    ("例え", "r8jz45g"),
    ("日本語テスト", "zckzah9945czlbtz6h"),
    ("😀🎉", "dk8hn3b"),
    ("abc", "abc-"),
    ("", ""),
    ("ü", "tda"),
]:
    expect(f"punycode_encode {plain!r}", "punycode_encode", [plain], encoded)
    expect(f"punycode_decode {encoded!r}", "punycode_decode", [encoded], plain)

# 往復 + 標準コーデックとの突き合わせ。
rng = random.Random(1234)
pool = (
    [chr(c) for c in range(0x20, 0x7F)]
    + list("日本語テスト漢字")
    + ["ü", "é", "ñ", "Ω", "中", "😀", "🎉", "→", "ψ"]
)
samples = ["", "a", "abc", "münchen", "例え", "😀🎉", "日本語" * 50]
for _ in range(120):
    samples.append("".join(rng.choice(pool) for _ in range(rng.randint(0, 30))))
for s in samples:
    ref = s.encode("punycode").decode("ascii")
    expect_ref(f"punycode_encode ref {s!r}", "punycode_encode", [s], ref)
    got = run(f"punycode_decode {ref!r}", "select " + call("punycode_decode", ref), "punycode_decode")
    if got is not _MISSING:
        check(f"punycode roundtrip {s!r}", got, s)

# 大きな入力。
big = "日本語とemoji😀" * 2000
ref_big = big.encode("punycode").decode("ascii")
expect_ref("punycode_encode big", "punycode_encode", [big], ref_big)
expect("punycode_decode big", "punycode_decode", [ref_big], big)

# 不正入力。
expect_error("punycode_decode invalid digit", "punycode_decode", ["!!!@@@"])
expect_error("punycode_decode overflow", "punycode_decode", ["9999999999999999999999"])

# --- Hashids ----------------------------------------------------------------

print("== hashids ==")
hashid_cases = [
    ("", 0, [1, 2, 3]),
    ("this is my salt", 0, [1, 2, 3]),
    ("this is my salt", 16, [1, 23, 456]),
    ("salt", 8, [0]),
    ("s", 0, [9007199254740991]),
    ("arbitrary salt", 16, [1, 23, 456]),
    ("x", 0, [12345]),
    ("日本語のsalt", 4, [7, 8, 9]),
    ("salt", 100, [42]),
]
for salt, ml, nums in hashid_cases:
    nums_text = ",".join(str(n) for n in nums)
    args = [nums_text, salt] if ml == 0 else [nums_text, salt, ml]
    if ref_hashids is not None:
        ref = ref_hashids.Hashids(salt, ml).encode(*nums)
        expect_ref(f"hashids_encode ref salt={salt!r} ml={ml} nums={nums}", "hashids_encode", args, ref)
        expect_ref(
            f"hashids_decode ref {ref!r}",
            "hashids_decode",
            [ref, salt],
            ",".join(str(n) for n in nums),
        )
    else:
        got = run("hashids_encode", "select " + call("hashids_encode", *args), "hashids_encode")
        if got is not _MISSING:
            expect("hashids roundtrip", "hashids_decode", [got, salt], nums_text)

# 空数値列 → 空文字列。
expect("hashids_encode empty", "hashids_encode", ["", "salt"], "")
# 不正 id → 空文字列 (リファレンス同様)。
expect("hashids_decode invalid", "hashids_decode", ["ZZZZZZ", "salt"], "")
# 不正な数値列 → エラー。
expect_error("hashids_encode bad numbers", "hashids_encode", ["1,x,3", "salt"])
expect_error("hashids_encode negative", "hashids_encode", ["-1", "salt"])

# --- base91 -----------------------------------------------------------------

print("== base91 ==")
expect("base91_encode hello", "base91_encode", ["Hello, world!"], '>OwJh>}A"=r@@Y?F')
expect("base91_decode hello", "base91_decode", ['>OwJh>}A"=r@@Y?F'], "Hello, world!")
expect("base91_encode empty", "base91_encode", [""], "")
expect("base91_decode empty", "base91_decode", [""], "")

# 日本語・絵文字 (UTF-8 テキスト) の往復。
for text in ["日本語テスト", "😀🎉", "münchen", "a" * 1000]:
    enc = run("base91_encode", "select " + call("base91_encode", text), "base91_encode")
    if enc is not _MISSING:
        expect(f"base91 text roundtrip {text[:10]!r}", "base91_decode", [enc], text)

# 任意バイト列との突き合わせ (BLOB で渡す)。
rng = random.Random(99)
byte_samples = [b"", b"\x00", b"\xff\x00\x01", bytes(range(256))]
for _ in range(80):
    byte_samples.append(bytes(rng.randrange(256) for _ in range(rng.randint(0, 40))))
for data in byte_samples:
    if ref_base91 is not None:
        ref = ref_base91.encode(data).decode("ascii")
        expect_ref(f"base91_encode ref {data[:6]!r}", "base91_encode", [data], ref)
    enc = run("base91_encode", "select " + call("base91_encode", data), "base91_encode")
    if enc is not _MISSING:
        got = run("base91_decode", "select " + call("base91_decode", enc), "base91_decode")
        if got is not _MISSING:
            # 非 UTF-8 は BLOB で返る。
            got_bytes = got.encode("utf-8") if isinstance(got, str) else got
            check(f"base91 roundtrip {data[:6]!r}", got_bytes, data)

# --- NULL と非テキスト -------------------------------------------------------

print("== null / type ==")
for name in [
    "punycode_encode",
    "punycode_decode",
    "hashids_decode",
    "base91_encode",
    "base91_decode",
]:
    expect(f"{name}(NULL)", name, [None], None)
expect("hashids_encode(NULL,...)", "hashids_encode", [None, "salt"], None)
expect("hashids_encode(...,NULL)", "hashids_encode", ["1,2", None], None)
# min_length の NULL は省略時 (0) と同じ扱い。
base = run("hashids_encode", "select " + call("hashids_encode", "1,2", "salt"), "hashids_encode")
if base is not _MISSING:
    expect("hashids_encode min_length NULL", "hashids_encode", ["1,2", "salt", None], base)

# 非テキスト引数はエラー。
expect_error("punycode_encode integer", "punycode_encode", [123])
expect_error("base91_decode integer", "base91_decode", [123])
expect_error("hashids_encode integer numbers", "hashids_encode", [123, "salt"])

# --- 集計 -------------------------------------------------------------------

print(f"reference matches: {reference_matches}")
if failed:
    for label, expected, got in failed:
        print(f"FAIL {label}: expected={expected!r} got={got!r}")
print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
sys.exit(1 if failed else 0)
