"""ser_fmt.rs (CBOR / MessagePack <-> JSON) を規格の既知ベクタで検証する。

CBOR は RFC 8949 Appendix A の代表的なベクタ、MessagePack は仕様上の既知値を
hex で比較する。エンコード (JSON -> バイナリ) は hex の完全一致、
デコード (バイナリ -> JSON) は JSON をパースした意味的等価で比較する
(数値の表記揺れ 1.0 / 1 は同一視するため)。

Usage:
  python test/ser_fmt_vectors.py [path-to-sqlite_everything.dll]
"""
import json
import os
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
failed = []


def check(label, got, expected):
    global passed
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))


def encode(fn, json_text, expected_hex):
    """JSON テキストをエンコードし、hex を比較する。"""
    got = con.execute(f"select hex({fn}(?))", (json_text,)).fetchone()[0]
    got = got.lower() if got is not None else None
    check(f"{fn}({json_text})", got, expected_hex.lower())


def encode_f64_deviation(json_text, spec_hex):
    """本実装は非整数を常に f64 で出力するため、規格の短い float 表記とは
    hex が一致しない。値が往復で一致することだけを検証し、差異を表示する。"""
    global passed
    got = con.execute("select hex(json_to_cbor(?))", (json_text,)).fetchone()[0]
    got = got.lower() if got is not None else None
    back = con.execute("select cbor_to_json(json_to_cbor(?))", (json_text,)).fetchone()[0]
    ok = (
        got is not None
        and got.startswith("fb")
        and back is not None
        and json.loads(back) == json.loads(json_text)
    )
    print(f"  DIFF json_to_cbor({json_text}): spec={spec_hex} got={got} (f64 固定・値は一致)")
    if ok:
        passed += 1
    else:
        failed.append((f"json_to_cbor({json_text}) roundtrip", spec_hex, got))


def decode(fn, hex_text, expected_json):
    """バイナリをデコードし、JSON をパースして意味的に比較する。

    expected_json が None のときは SQL NULL を期待する。
    """
    got = con.execute(f"select {fn}(?)", (bytes.fromhex(hex_text),)).fetchone()[0]
    label = f"{fn}(x'{hex_text}')"
    if expected_json is None:
        check(label, got, None)
        return
    if got is None:
        check(label, got, expected_json)
        return
    check(label, json.loads(got), json.loads(expected_json))


# ---------------------------------------------------------------------------
# CBOR (RFC 8949 Appendix A)
# ---------------------------------------------------------------------------
print("== CBOR encode (JSON -> CBOR, hex) ==")
CBOR_ENCODE = [
    # 符号なし整数
    ("0", "00"),
    ("1", "01"),
    ("10", "0a"),
    ("23", "17"),
    ("24", "1818"),
    ("100", "1864"),
    ("1000", "1903e8"),
    ("1000000", "1a000f4240"),
    # 負の整数
    ("-1", "20"),
    ("-10", "29"),
    ("-100", "3863"),
    ("-1000", "3903e7"),
    # 浮動小数 (1.1 は f64 なので一致する)
    ("1.1", "fb3ff199999999999a"),
    # 文字列
    ('""', "60"),
    ('"a"', "6161"),
    ('"IETF"', "6449455446"),
    # 配列・マップ
    ("[]", "80"),
    ("[1,2,3]", "83010203"),
    ("{}", "a0"),
    ('{"a":1,"b":[2,3]}', "a26161016162820203"),
    # 単純値
    ("true", "f5"),
    ("false", "f4"),
    ("null", "f6"),
]
for json_text, expected in CBOR_ENCODE:
    encode("json_to_cbor", json_text, expected)
# 規格は f32 / f16 も許すが、本実装は常に f64 を出力する (canonical ではないが適合)
encode_f64_deviation("100000.0", "fa47c35000")
encode_f64_deviation("1.0", "f93c00")

print("== CBOR decode (CBOR -> JSON) ==")
CBOR_DECODE = [
    ("00", "0"),
    ("20", "-1"),
    ("3903e7", "-1000"),
    ("fb3ff199999999999a", "1.1"),
    ("fa47c35000", "100000.0"),
    ("f93c00", "1.0"),
    ("6449455446", '"IETF"'),
    ("83010203", "[1,2,3]"),
    ("a26161016162820203", '{"a":1,"b":[2,3]}'),
    ("f5", "true"),
    ("f4", "false"),
    ("f6", "null"),
    # byte string -> base64 TEXT
    ("40", '""'),
    ("43010203", '"AQID"'),
    # tag は読み飛ばして中身をデコード
    ("c11a514b67b0", "1363896240"),
    # 0x81 は array(1) であって map ではない (map(1) は 0xa1)
    ("816161", '["a"]'),
]
for hex_text, expected in CBOR_DECODE:
    decode("cbor_to_json", hex_text, expected)

print("== CBOR malformed ==")
# 切り詰め (uint8 の引数がない)
decode("cbor_to_json", "18", None)
# map の値がない (a1 = map(1))
decode("cbor_to_json", "a16161", None)
# half float の infinity は JSON に表現できないので null になる
decode("cbor_to_json", "f97c00", "null")

# ---------------------------------------------------------------------------
# MessagePack
# ---------------------------------------------------------------------------
print("== MessagePack encode (JSON -> MessagePack, hex) ==")
MSGPACK_ENCODE = [
    ("0", "00"),
    ("127", "7f"),
    ("128", "cc80"),
    ("255", "ccff"),
    ("256", "cd0100"),
    ("-1", "ff"),
    ("-32", "e0"),
    ("-33", "d0df"),
    ("1.5", "cb3ff8000000000000"),
    ('"a"', "a161"),
    ('""', "a0"),
    ("[1,2]", "920102"),
    ('{"a":1}', "81a16101"),
    ("null", "c0"),
    ("true", "c3"),
    ("false", "c2"),
]
for json_text, expected in MSGPACK_ENCODE:
    encode("json_to_msgpack", json_text, expected)

print("== MessagePack decode (MessagePack -> JSON) ==")
MSGPACK_DECODE = [
    ("00", "0"),
    ("7f", "127"),
    ("cc80", "128"),
    ("cd0100", "256"),
    ("ff", "-1"),
    ("d0df", "-33"),
    ("cb3ff8000000000000", "1.5"),
    ("a161", '"a"'),
    ("920102", "[1,2]"),
    ("81a16101", '{"a":1}'),
    ("c0", "null"),
    ("c3", "true"),
    ("c2", "false"),
    # bin -> base64 TEXT
    ("c403010203", '"AQID"'),
]
for hex_text, expected in MSGPACK_DECODE:
    decode("msgpack_to_json", hex_text, expected)

# ---------------------------------------------------------------------------
# 集計
# ---------------------------------------------------------------------------
if failed:
    print(f"\n-- 失敗 {len(failed)} 件 --")
    for label, expected, got in failed:
        print(f"  NG {label}: expected={expected!r} got={got!r}")

total = passed + len(failed)
print(f"\n{'PASS' if not failed else 'FAIL'}: {passed}/{total} passed")
sys.exit(1 if failed else 0)
