"""bson_codec (JSON <-> BSON) のテスト.

sqlite_everything.dll をインメモリ DB にロードし、json_to_bson / bson_to_json
の往復、BSON 固有型の表現、不正入力、深さ制限を検証する.

使い方:
    python test\\bson_codec.py <sqlite_everything.dll のパス>
"""

import json
import os
import sqlite3
import struct
import sys

TOTAL = 0
PASSED = 0
FAILURES = []


def connect(dll_path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll_path)
    con.enable_load_extension(False)
    return con


def call(con, sql, value):
    try:
        return con.execute(sql, (value,)).fetchone()[0]
    except sqlite3.Error as exc:  # NULL を期待する場面では例外も失敗扱い
        return ("ERROR", type(exc).__name__, str(exc))


def check(label, got, want):
    global TOTAL, PASSED
    TOTAL += 1
    if got == want:
        PASSED += 1
    else:
        FAILURES.append((label, want, got))


def to_bson(con, text):
    return call(con, "SELECT json_to_bson(?)", text)


def to_json(con, blob):
    return call(con, "SELECT bson_to_json(?)", sqlite3.Binary(blob))


def check_roundtrip(con, label, text):
    blob = to_bson(con, text)
    if not isinstance(blob, bytes):
        check(label, blob, "BSON")
        return
    out = to_json(con, blob)
    if not isinstance(out, str):
        check(label, out, "JSON")
        return
    check(label, json.loads(out), json.loads(text))


# BSON ドキュメントを手で組み立てる (深さ制限の境界テスト用).
def doc(elements=b""):
    body = elements + b"\x00"
    return struct.pack("<i", len(body) + 4) + body


def nested_documents(levels):
    payload = doc()
    for _ in range(levels - 1):
        payload = doc(b"\x03a\x00" + payload)
    return payload


def nested_arrays(levels):
    payload = doc()
    for _ in range(levels):
        payload = doc(b"\x04a\x00" + payload)
    return payload


def main():
    if len(sys.argv) < 2:
        print("usage: python bson_codec.py <sqlite_everything.dll>")
        return 2
    dll = sys.argv[1]
    if not os.path.exists(dll):
        print(f"見つかりません: {dll}")
        return 2
    con = connect(dll)

    # ---- 1. 往復 (ネスト・配列・数値・null・日本語・空オブジェクト) ----
    roundtrips = {
        "empty object": "{}",
        "nested": '{"a":{"b":{"c":[1,2,3]}},"d":[]}',
        "array mixed": '{"a":[1,"two",3.5,null,true,false,[],{}]}',
        "null": '{"a":null}',
        "japanese": '{"名前":"山田太郎","都市":"東京都","emoji":"🚀"}',
        "numbers": (
            '{"i0":0,"i32":2147483647,"i64":9223372036854775807,'
            '"neg":-9223372036854775808,"f":1.5,"tiny":1e-300,"huge":1e300,'
            '"negzero":-0.0}'
        ),
        "string escapes": '{"s":"quote:\\" backslash:\\\\ tab:\\t newline:\\n"}',
        "string with NUL": '{"s":"a\\u0000b"}',
        "long string": '{"s":"' + "あ" * 5000 + '"}',
        "deep-ish": "{" + '"k":{' * 60 + '"x":1' + "}" * 60 + "}",
    }
    for label, text in roundtrips.items():
        check_roundtrip(con, f"roundtrip {label}", text)

    # 整数の BSON 型 (Int32 / Int64 / Double) も確認する.
    for label, text, element_type in [
        ("int32", '{"a":1}', 0x10),
        ("int64", '{"a":3000000000}', 0x12),
        ("double", '{"a":1.5}', 0x01),
    ]:
        blob = to_bson(con, text)
        check(f"number type {label}", blob[4] if isinstance(blob, bytes) else blob, element_type)

    # ---- 2. BSON 固有型 (フィールド値として現れる) ----
    # label: (フィールド値の JSON, BSON 要素型, デコード後の期待値)
    date = {"$date": "2020-01-02T03:04:05.678Z"}
    specials = {
        "objectid": ('{"$oid":"507f1f77bcf86cd799439011"}', 0x07,
                     {"$oid": "507f1f77bcf86cd799439011"}),
        "datetime": ('{"$date":"2020-01-02T03:04:05.678Z"}', 0x09, date),
        "datetime millis": ('{"$date":1577934245678}', 0x09, date),
        "binary": ('{"$binary":{"base64":"AQID","subType":"04"}}', 0x05,
                   {"$binary": {"base64": "AQID", "subType": "04"}}),
        "decimal128": ('{"$numberDecimal":"123.456"}', 0x13,
                       {"$numberDecimal": "123.456"}),
        "regex": ('{"$regularExpression":{"pattern":"^a.*z$","options":"im"}}', 0x0B,
                  {"$regularExpression": {"pattern": "^a.*z$", "options": "im"}}),
        "timestamp": ('{"$timestamp":{"t":1700000000,"i":7}}', 0x11,
                      {"$timestamp": {"t": 1700000000, "i": 7}}),
        "code": ('{"$code":"function () { return 1; }"}', 0x0D,
                 {"$code": "function () { return 1; }"}),
        "code with scope": ('{"$code":"x + y","$scope":{"x":1,"y":2}}', 0x0F,
                            {"$code": "x + y", "$scope": {"x": 1, "y": 2}}),
        "symbol": ('{"$symbol":"sym"}', 0x0E, {"$symbol": "sym"}),
        "minkey": ('{"$minKey":1}', 0xFF, {"$minKey": 1}),
        "maxkey": ('{"$maxKey":1}', 0x7F, {"$maxKey": 1}),
        "undefined": ('{"$undefined":true}', 0x06, {"$undefined": True}),
        "numberInt": ('{"$numberInt":"42"}', 0x10, 42),
        "numberLong": ('{"$numberLong":"42"}', 0x12, 42),
        "numberDouble NaN": ('{"$numberDouble":"NaN"}', 0x01,
                             {"$numberDouble": "NaN"}),
        "numberDouble Infinity": ('{"$numberDouble":"Infinity"}', 0x01,
                                  {"$numberDouble": "Infinity"}),
    }
    for label, (inner, element_type, want) in specials.items():
        blob = to_bson(con, '{"v":' + inner + "}")
        if not isinstance(blob, bytes):
            check(f"special {label} encodes", blob, "BSON")
            continue
        check(f"special {label} element type", blob[4], element_type)
        out = to_json(con, blob)
        if not isinstance(out, str):
            check(f"special {label} decodes", out, "JSON")
            continue
        check(f"special {label} roundtrip", json.loads(out).get("v"), want)

    # 通常オブジェクトは $ 付きキーでも (単独で既知の型でなければ) 文書のまま.
    check_roundtrip(con, "plain $ key", '{"$x":1,"y":2}')
    check_roundtrip(con, "plain object with $oid-like extra", '{"$oid":"x","other":1}')
    check_roundtrip(con, "top-level $oid key", '{"$oid":"507f1f77bcf86cd799439011"}')

    # ---- 3. 不正入力 ----
    good = to_bson(con, '{"a":1,"b":"x"}')
    json_invalid = [
        "",
        "null",
        "[]",
        "1",
        '"x"',
        "true",
        "{",
        '{"a":}',
        '{"a":1} trailing',
        '{"a":01}',
        '{"a":"\\q"}',
        '{"a":"\\ud800"}',
        '{"v":{"$oid":"zzz"}}',
        '{"v":{"$date":"not a date"}}',
        '{"v":{"$binary":{"base64":"!!!","subType":"00"}}}',
        '{"v":{"$binary":{"base64":"AQID","subType":"zz"}}}',
        '{"v":{"$numberDecimal":"not-a-number"}}',
        '{"a\\u0000b":1}',
        " " * (16 * 1024 * 1024 + 1) + "{}",
    ]
    for text in json_invalid:
        label = "json invalid " + repr(text[:30])
        check(label, to_bson(con, text), None)

    bson_invalid = [
        ("empty", b""),
        ("short", b"\x00"),
        ("text", b"not bson"),
        ("truncated", good[:-1]),
        ("trailing", good + b"\x00"),
        ("length +1", struct.pack("<i", len(good) + 1) + good[4:]),
        ("length huge", struct.pack("<i", 0x7FFFFFFF) + good[4:]),
        ("length negative", struct.pack("<i", -1) + good[4:]),
        ("bad element type", good[:4] + b"\x00" + good[5:]),
        ("oversized prefix", struct.pack("<i", 17 * 1024 * 1024)),
    ]
    for label, blob in bson_invalid:
        check("bson invalid " + label, to_json(con, blob), None)

    # 空ドキュメント (長さ 5) は有効.
    check("empty bson document", to_json(con, b"\x05\x00\x00\x00\x00"), "{}")

    # ---- 4. 深さ制限 (128 は可, 129 は NULL) ----
    def nested_json(levels):
        return '"a":{' * (levels - 1) + '"x":1' + "}" * (levels - 1)

    deep_ok = "{" + nested_json(128) + "}"
    deep_ng = "{" + nested_json(129) + "}"
    check("json depth 128 accepted", isinstance(to_bson(con, deep_ok), bytes), True)
    check("json depth 129 rejected", to_bson(con, deep_ng), None)
    check(
        "bson depth 128 accepted",
        isinstance(to_json(con, nested_documents(128)), str),
        True,
    )
    check("bson depth 129 rejected", to_json(con, nested_documents(129)), None)
    check(
        "bson array depth 128 accepted",
        isinstance(to_json(con, nested_arrays(127)), str),
        True,
    )
    check("bson array depth 129 rejected", to_json(con, nested_arrays(128)), None)

    # ---- 結果 ----
    for label, want, got in FAILURES:
        print(f"FAIL {label}: want={want!r} got={got!r}")
    print()
    print(f"一致: {PASSED} / {TOTAL}   不一致: {TOTAL - PASSED}")
    print("PASS" if not FAILURES else "FAIL")
    return 0 if not FAILURES else 1


if __name__ == "__main__":
    sys.exit(main())
