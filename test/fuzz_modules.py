"""Fuzz the text/parser functions with hostile inputs.

A Rust panic surfaces as sqlite3.OperationalError('unwinding panic'), so a
crash is recorded instead of killing the run. Usage:
  python test/fuzz_modules.py <path-to-sqlite_everything.dll> [rounds]
"""
import os
import random
import sqlite3
import string
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join("target", "debug", "sqlite_everything.dll")
ROUNDS = int(sys.argv[2]) if len(sys.argv) > 2 else 400

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

# (function SQL, number of arguments)
CASES = [
    ("json_pretty", 1), ("json_get", 2), ("json_type_of", 1),
    ("json5_valid", 1), ("toml_valid", 1), ("yaml_to_json", 1),
    ("xml_to_json", 1), ("csv_parse", 1), ("strip_html", 1),
    ("base64_decode", 1), ("hex_decode", 1), ("url_decode", 1),
    ("regexp", 2), ("glob", 2), ("markdown_to_html", 1),
    ("sql_format", 1), ("semver_parse", 1), ("ip_parse", 1),
    ("date_parse", 1), ("money_parse", 1), ("slugify", 1),
    ("soundex", 1), ("caverphone", 1), ("metaphone", 1),
    ("jaro", 2), ("levenshtein", 2), ("json_diff", 2),
    ("json_patch", 2), ("template_render", 2), ("split_part", 3),
    ("printf", 2), ("substr", 3),
]

ALPHABET = (
    string.printable
    + "あいうえお漢字"
    + "éàüßΩλ"
    + "\u0301\u200b\ufeff"
    + "{}[]()<>=:,;\"'`\\|/&%$#@!?*+-_.~^ \t\n\r"
)
SEEDS = [
    '{"a":{"b":[1,2,3]},"c":"x"}', "[1,2,3]", "<a href='x'>t</a>", "a,b,c",
    "a: b\nc: [1, 2]", "[[x]]\ny = 1", "2024-02-30", "12:99:99",
    "aGVsbG8=", "abcdef", "%zz%20", "^(a+)+$", "*.txt", "# Title\n- item",
    "1.2.3-rc.1", "::1", "$1,234.56", "select * from t where a = 1 -- x",
    "hello world", "Robert", "Stevenson", "{name}: {value}", "kitten", "sitting",
    "\u0000\u0001",
]


def hostile(rng):
    kind = rng.randrange(5)
    if kind == 0:
        seed = rng.choice(SEEDS)
        return seed[: rng.randrange(len(seed) + 1)]
    if kind == 1:
        seed = rng.choice(SEEDS)
        chars = list(seed)
        for _ in range(rng.randrange(1, 4)):
            if chars:
                chars[rng.randrange(len(chars))] = rng.choice(ALPHABET)
        return "".join(chars)
    if kind == 2:
        return "".join(rng.choice(ALPHABET) for _ in range(rng.randrange(0, 64)))
    if kind == 3:
        return rng.choice(ALPHABET) * rng.randrange(0, 200)
    return rng.choice(SEEDS) + rng.choice(SEEDS)


rng = random.Random(int(os.environ.get("FUZZ_SEED", "12345")))
panics = []
errors = 0
ok = 0
for _ in range(ROUNDS):
    fn, arity = rng.choice(CASES)
    args = [hostile(rng) for _ in range(arity)]
    sql = f"select {fn}({', '.join('?' * arity)})"
    try:
        con.execute(sql, args).fetchall()
        ok += 1
    except sqlite3.OperationalError as exc:
        if "unwinding panic" in str(exc) or "panicked" in str(exc):
            panics.append((fn, args, str(exc)))
        else:
            errors += 1
    except sqlite3.Error:
        errors += 1

print(f"rounds={ROUNDS} ok={ok} rejected={errors} panics={len(panics)}")
for fn, args, message in panics[:20]:
    print(f"PANIC {fn}{tuple(a[:60] for a in args)!r}: {message}")

# Second phase: structured binary inputs (compressed, zip, xlsx) with
# truncations and byte mutations - classic parser fuzzing.
import gzip
import io as _io
import zlib as _zlib
import zipfile as _zipfile


def xlsx_bytes():
    buffer = _io.BytesIO()
    with _zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("[Content_Types].xml",
                         '<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
                         '<Default Extension="xml" ContentType="application/xml"/></Types>')
        archive.writestr("xl/workbook.xml",
                         '<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
                         '<sheets><sheet name="S1" sheetId="1" r:id="rId1" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/></sheets></workbook>')
        archive.writestr("xl/worksheets/sheet1.xml",
                         '<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">'
                         '<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>hello</t></is></c>'
                         '<c r="B1"><v>42</v></c></row></sheetData></worksheet>')
    return buffer.getvalue()


ZIP_BYTES = None
_buffer = _io.BytesIO()
with _zipfile.ZipFile(_buffer, "w") as _archive:
    _archive.writestr("a.txt", "hello")
    _archive.writestr("dir/b.txt", "world" * 10)
ZIP_BYTES = _buffer.getvalue()

BLOB_SEEDS = [
    _zlib.compress(b"hello world " * 20),
    gzip.compress(b"hello world " * 20),
    ZIP_BYTES,
    xlsx_bytes(),
    b"",
    b"PK\x03\x04",
    b"\x1f\x8b\x08\x00",
    b"x\x9c",
]
BLOB_TARGETS = [
    "zlib_decompress", "gzip_decompress", "deflate_decompress",
    "zip_list", "zip_count", "zip_entries_json", "zip_size",
    "xlsx_is_xlsx", "xlsx_sheets", "xlsx_to_json", "xlsx_dimensions",
    "compression_ratio", "cbor_to_json", "msgpack_to_json",
]


def mutate_blob(rng):
    data = bytearray(rng.choice(BLOB_SEEDS))
    for _ in range(rng.randrange(1, 4)):
        kind = rng.randrange(5)
        if kind == 0 and data:
            data = data[: rng.randrange(len(data))]
        elif kind == 1 and data:
            pos = rng.randrange(len(data))
            data[pos] ^= 1 << rng.randrange(8)
        elif kind == 2 and data:
            pos = rng.randrange(len(data))
            data[pos:pos] = bytes([rng.randrange(256) for _ in range(rng.randrange(1, 8))])
        elif kind == 3 and data:
            pos = rng.randrange(len(data))
            del data[pos:pos + rng.randrange(1, 8)]
        else:
            data += bytes(rng.randrange(256) for _ in range(rng.randrange(0, 32)))
    return bytes(data[: 1 << 16])


blob_ok = 0
blob_rejected = 0
blob_panics = []
for _ in range(ROUNDS):
    fn = rng.choice(BLOB_TARGETS)
    payload = mutate_blob(rng)
    try:
        con.execute(f"select {fn}(?)", (payload,)).fetchall()
        blob_ok += 1
    except sqlite3.OperationalError as exc:
        if "unwinding panic" in str(exc) or "panicked" in str(exc):
            blob_panics.append((fn, payload[:40].hex(), str(exc)))
        else:
            blob_rejected += 1
    except sqlite3.Error:
        blob_rejected += 1

print(f"blob rounds={ROUNDS} ok={blob_ok} rejected={blob_rejected} panics={len(blob_panics)}")
for fn, payload, message in blob_panics[:20]:
    print(f"PANIC {fn}({payload}...): {message}")
sys.exit(1 if panics or blob_panics else 0)
