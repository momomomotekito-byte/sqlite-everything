"""Compare sqlean_misc functions against the official sqlean.dll.

Usage:
    python test/sqlean_misc.py <path-to-sqlite_everything.dll>

The oracle is the official sqlean build at SQLEAN_DLL. Every deterministic
case is executed on both connections and the result (value and type, or the
error message) is compared. Random UUIDs are checked for shape only.
"""

import math
import os
import re
import sqlite3
import sys

SQLEAN_DLL = os.environ.get(
    "SQLEAN_DLL",
    r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlean\sqlean.dll",
)


def open_conn(path):
    conn = sqlite3.connect(":memory:")
    conn.enable_load_extension(True)
    conn.load_extension(path)
    return conn


def outcome(conn, sql, params):
    try:
        row = conn.execute(sql, params).fetchone()
        return ("value", row[0] if row else None)
    except sqlite3.Error as exc:
        return ("error", str(exc))


def normalize(result):
    kind, value = result
    if kind == "error":
        return ("error", value)
    if value is None:
        return ("null", None)
    if isinstance(value, bool):
        return ("int", int(value))
    if isinstance(value, int):
        return ("int", value)
    if isinstance(value, float):
        # NaN never compares equal; keep its bit pattern via repr.
        return ("float", repr(value))
    if isinstance(value, bytes):
        return ("blob", value)
    return ("text", value)


# (label, sql, params)
CASES = []


def case(label, sql, params=()):
    CASES.append((label, sql, params))


# --- encode / decode -------------------------------------------------------
for fmt in ["base32", "base64", "base85", "hex", "url"]:
    for data in [b"", b"hello", b"\x00\x01\x02\xfe\xff", b"a" * 7, b"abcd", "日本語".encode()]:
        case(f"encode {fmt} {data!r}", "select encode(?, ?)", (data, fmt))
    for text in ["", "aGVsbG8=", "68656c6c6f", "!!", "A", "z", "====", "%41%42", "a+b", "%zz"]:
        case(f"decode {fmt} {text!r}", "select decode(?, ?)", (text, fmt))
case("encode text arg", "select encode(?, 'hex')", ("hello",))
case("encode int arg", "select encode(?, 'base64')", (123,))
case("encode real arg", "select encode(?, 'hex')", (1.5,))
case("encode null data", "select encode(NULL, 'hex')")
case("encode null fmt", "select encode('x', NULL)")
case("encode blob fmt", "select encode('x', ?)", (b"hex",))
case("encode unknown fmt", "select encode('x', 'nope')")
case("encode unknown fmt with nul", "select encode('x', cast(x'6e6f70650078' as text))")
case("encode empty fmt", "select encode('x', '')")
case("decode null data", "select decode(NULL, 'hex')")
case("decode null fmt", "select decode('00', NULL)")
case("decode blob fmt", "select decode('00', ?)", (b"hex",))
case("decode unknown fmt", "select decode('00', 'nope')")
case("decode empty", "select decode('', 'base64')")
case("decode hex odd", "select decode('abc', 'hex')")
case("decode hex upper", "select decode('ABCDEF', 'hex')")
case("decode base64 nopad", "select decode('abc', 'base64')")
case("decode base64 badpad", "select decode('====', 'base64')")
case("decode base32 nopad", "select decode('MZXW6', 'base32')")
case("decode url bad escape", "select decode('%4', 'url')")
case("decode url trailing pct", "select decode('%', 'url')")

for n in range(0, 13):
    data = bytes(range(n))
    for fmt in ["base32", "base64", "base85", "hex", "url"]:
        case(f"encode roundtrip {fmt} {n}", "select encode(?, ?)", (data, fmt))

# --- distances -------------------------------------------------------------
pairs = [
    ("", ""),
    ("", "abc"),
    ("abc", ""),
    ("abc", "abc"),
    ("kitten", "sitting"),
    ("ca", "abc"),
    ("abc", "ca"),
    ("martha", "marhta"),
    ("DWAYNE", "DUANE"),
    ("dixon", "dicksonx"),
    ("日本語", "日本人"),
    ("ñandú", "nandu"),
    ("a", "b"),
    ("ab", "ba"),
    ("abcde", "edcba"),
]
for a, b in pairs:
    for fn in ["hamming", "edit_distance", "osa_distance", "dlevenshtein", "jaro_winkler"]:
        case(f"{fn} {a!r} {b!r}", f"select {fn}(?, ?)", (a, b))
case("hamming unicode diff len", "select hamming('é', 'e')")
case("edit_distance non-ascii", "select edit_distance('é', 'e')")
case("edit_distance star", "select edit_distance('ab*', 'abcdef')")
case("edit_distance star only", "select edit_distance('*', 'abcdef')")
case("edit_distance upper", "select edit_distance('Hello', 'hello')")
case("distance null", "select dlevenshtein(NULL, 'a')")
case("distance blob", "select dlevenshtein(?, 'a')", (b"abc",))
case("distance int", "select dlevenshtein(12, '12')")
case("jaro invalid utf8", "select jaro_winkler(cast(x'ff61' as text), 'a')")
case("osa invalid utf8", "select osa_distance(cast(x'ff61' as text), 'ab')")
case("hamming invalid utf8", "select hamming(cast(x'ff' as text), 'x')")

# --- phonetic / transliteration -------------------------------------------
words = [
    "",
    "hello",
    "Hello",
    "knight",
    "KNIGHT",
    "gnome",
    "write",
    "judge",
    "catch",
    "123",
    "a b c",
    "O'Brien",
    "Привет",
    "日本語",
    "ñ",
    "ß",
    "Щ",
    "Ω",
    "שלום",
    "مرحبا",
]
for word in words:
    for fn in ["phonetic_hash", "rsoundex", "translit", "script_code"]:
        case(f"{fn} {word!r}", f"select {fn}(?)", (word,))
case("phonetic null", "select phonetic_hash(NULL)")
case("phonetic blob", "select phonetic_hash(?)", (b"abc",))
case("phonetic int", "select phonetic_hash(42)")
case("translit invalid utf8", "select translit(cast(x'ff41' as text))")
case("script invalid utf8", "select script_code(cast(x'ff41' as text))")
case("script mixed", "select script_code('abcПривет')")
case("script greek", "select script_code('αβγ')")
case("script hebrew", "select script_code('שלום')")
case("script arabic", "select script_code('مرحبا')")
case("script digits", "select script_code('123')")
case("script digits and cyrillic", "select script_code('123Привет')")
case("script latin range", "select script_code('ÀÉ')")
case("script times", "select script_code('×÷')")
case("translit nul", "select hex(translit(cast(x'610062' as text)))")

# --- lsmode ----------------------------------------------------------------
for value in [0, 493, 420, 33188, 123, 0o40755, 0o120777, 0o177777, 0o200000, -1, 3.5, "755", None, b"123", 65535]:
    case(f"lsmode {value!r}", "select lsmode(?)", (value,))

# --- uuid ------------------------------------------------------------------
uuids = [
    "00000000-0000-0000-0000-000000000000",
    "123e4567-e89b-12d3-a456-426614174000",
    "018f4f8e-7a3c-7c2b-9d4e-0123456789ab",
    "018f4f8e7a3c7c2b9d4e0123456789ab",
    "{123e4567-e89b-12d3-a456-426614174000}",
    "urn:uuid:123e4567-e89b-12d3-a456-426614174000",
    "URN:UUID:123E4567-E89B-12D3-A456-426614174000",
    "not-a-uuid",
    "",
]
for u in uuids:
    for fn in ["uuid_str", "uuid_blob", "uuid7_timestamp_ms"]:
        case(f"{fn} {u!r}", f"select {fn}(?)", (u,))
case("uuid_str blob16", "select uuid_str(?)", (bytes(range(16)),))
case("uuid_blob blob16", "select uuid_blob(?)", (bytes(range(16)),))
case("uuid7_timestamp_ms blob16 v7", "select uuid7_timestamp_ms(?)", (bytes.fromhex("018f4f8e7a3c7c2b9d4e0123456789ab"),))
case("uuid_str blob15", "select uuid_str(?)", (bytes(15),))
case("uuid_str blob17", "select uuid_blob(?)", (bytes(17),))
case("uuid_str null", "select uuid_str(NULL)")
case("uuid_str int", "select uuid_str(123)")
case("uuid_str real", "select uuid_str(1.5)")
case("uuid_str bad hyphens", "select uuid_str('123e4567-e89b-12d3-a456426614174000')")
case("uuid_str bad brace", "select uuid_str('{123e4567-e89b-12d3-a456-426614174000')")
case("uuid_str bad hex", "select uuid_str('123e4567-e89b-12d3-a456-42661417400g')")
case("uuid_str 32 bad hex", "select uuid_str('123e4567e89b12d3a45642661417400g')")
case("uuid_str urn upper", "select uuid_str('urn:UUID:123e4567-e89b-12d3-a456-426614174000')")
case("uuid_str urn bad", "select uuid_str('urn:uuid123e4567-e89b-12d3-a456-426614174000')")
case("uuid_str nul text", "select uuid_str(cast(x'31323365343536372d653839622d313264332d613435362d34323636313431373430303000' as text))")

# --- transliteration / script over the table ranges -----------------------
for lo, hi in [(0xA0, 0x2AF), (0x386, 0x3CE), (0x400, 0x4FF), (0x1E00, 0x1EFF), (0xFB00, 0xFB06)]:
    for cp in range(lo, hi + 1):
        ch = chr(cp)
        case(f"translit U+{cp:04X}", "select translit(?)", (ch,))
        case(f"script U+{cp:04X}", "select script_code(?)", (ch,))

# --- version ---------------------------------------------------------------
case("version", "select sqlean_version()")

# --- random uuid (shape only) ----------------------------------------------
RANDOM_CASES = ["select gen_random_uuid()"]


def check_random(conn):
    value = conn.execute("select gen_random_uuid()").fetchone()[0]
    ok = isinstance(value, str) and re.fullmatch(
        r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}", value
    )
    return ("ok" if ok else "bad", value)


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: python test/sqlean_misc.py <sqlite_everything.dll>")
    ours_path = sys.argv[1]
    oracle = open_conn(SQLEAN_DLL)
    ours = open_conn(ours_path)

    matched = 0
    mismatched = 0
    failures = []
    for label, sql, params in CASES:
        expected = normalize(outcome(oracle, sql, params))
        actual = normalize(outcome(ours, sql, params))
        if expected == actual:
            matched += 1
        else:
            mismatched += 1
            failures.append((label, sql, params, expected, actual))

    for sql in RANDOM_CASES:
        o = check_random(oracle)
        a = check_random(ours)
        if o[0] == a[0] == "ok":
            matched += 1
        else:
            mismatched += 1
            failures.append((sql, sql, (), o, a))

    for label, sql, params, expected, actual in failures:
        print(f"MISMATCH: {label}")
        print(f"  sql:      {sql}  params={params!r}")
        print(f"  expected: {expected!r}")
        print(f"  actual:   {actual!r}")

    total = matched + mismatched
    print(f"\n{total} cases: {matched} matched, {mismatched} mismatched")
    sys.exit(0 if mismatched == 0 else 1)


if __name__ == "__main__":
    main()
