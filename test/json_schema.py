"""sqlite-everything の JSON Schema 検証関数の統合テスト。

Usage:
  python test/json_schema.py [path-to-sqlite_everything.dll]

検証対象: json_schema_valid(doc, schema) -> 1/0、
json_schema_errors(doc, schema) -> エラーの JSON 配列（妥当なら []）。
不正な JSON・NULL・非 TEXT 引数は NULL。

期待値はこのファイル内に独立に列挙した（SQL の出力を期待値にしない）。
失敗が 1 件でもあれば exit 1。
"""
import json
import os
import sqlite3
import sys

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\wasm-sub-schema-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("SX_DLL", DEFAULT_DLL)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
failed = []


# --- ヘルパー -----------------------------------------------------------------


def j(value):
    """Python の値を JSON テキストにする。"""
    return json.dumps(value, ensure_ascii=False)


def valid(doc, schema):
    return con.execute("select json_schema_valid(?, ?)", (doc, schema)).fetchone()[0]


def error_list(doc, schema):
    raw = con.execute("select json_schema_errors(?, ?)", (doc, schema)).fetchone()[0]
    return None if raw is None else json.loads(raw)


def fail(label, message):
    failed.append(f"{label}: {message}")


def check_valid(label, doc, schema, expected):
    """valid の期待値（True/False/None=NULL）と errors との整合性を検証する。"""
    global passed
    got_valid = valid(doc, schema)
    errs = error_list(doc, schema)
    problems = []
    if expected is None:
        if got_valid is not None:
            problems.append(f"valid={got_valid!r}, 期待は NULL")
        if errs is not None:
            problems.append(f"errors={errs!r}, 期待は NULL")
    else:
        want = 1 if expected else 0
        if got_valid != want:
            problems.append(f"valid={got_valid!r}, 期待は {want}")
        if not isinstance(errs, list):
            problems.append(f"errors={errs!r}, 期待はリスト")
        elif bool(errs) == expected:
            problems.append(
                f"errors の空判定={not bool(errs)}, 期待は valid={expected}"
            )
        else:
            for e in errs:
                if set(e) != {"path", "keyword", "message"}:
                    problems.append(f"エラー要素のキーが不正: {e!r}")
                elif not isinstance(e["path"], str) or not (
                    e["path"] == "" or e["path"].startswith("/")
                ):
                    problems.append(f"path が JSON Pointer でない: {e!r}")
    if problems:
        fail(label, "; ".join(problems))
    else:
        passed += 1


def check_keywords(label, doc, schema, expected):
    """errors の keyword 一覧（ソート済み）を検証する。"""
    global passed
    errs = error_list(j(doc), j(schema))
    if not isinstance(errs, list):
        fail(label, f"errors={errs!r}, 期待はリスト")
        return
    got = sorted(e["keyword"] for e in errs)
    if got != sorted(expected):
        fail(label, f"keywords={got}, 期待は {sorted(expected)}")
    else:
        passed += 1


def check_paths(label, doc, schema, expected_paths):
    global passed
    errs = error_list(j(doc), j(schema))
    got = sorted(e["path"] for e in errs) if isinstance(errs, list) else errs
    if got != sorted(expected_paths):
        fail(label, f"paths={got}, 期待は {sorted(expected_paths)}")
    else:
        passed += 1


# --- type ---------------------------------------------------------------------
TYPE_CASES = [
    ("type string ok", "abc", {"type": "string"}, True),
    ("type string ng", 123, {"type": "string"}, False),
    ("type number ok", 1.5, {"type": "number"}, True),
    ("type integer ok", 7, {"type": "integer"}, True),
    ("type integer float ok", 1.0, {"type": "integer"}, True),
    ("type integer ng", 1.5, {"type": "integer"}, False),
    ("type boolean ok", True, {"type": "boolean"}, True),
    ("type boolean ng", "true", {"type": "boolean"}, False),
    ("type null ok", None, {"type": "null"}, True),
    ("type null ng", 0, {"type": "null"}, False),
    ("type object ok", {}, {"type": "object"}, True),
    ("type array ok", [], {"type": "array"}, True),
    ("type 複数型 ok", None, {"type": ["string", "null"]}, True),
    ("type 複数型 ng", 5, {"type": ["string", "null"]}, False),
    ("type 未知の型名は無視", 5, {"type": "mystery"}, True),
    ("type ネスト", {"a": "x"}, {"properties": {"a": {"type": "integer"}}}, False),
]

# --- enum / const -------------------------------------------------------------
ENUM_CASES = [
    ("enum ok", "a", {"enum": [1, "a", None]}, True),
    ("enum ng", "b", {"enum": [1, "a", None]}, False),
    ("enum 数値の同一視", 1.0, {"enum": [1]}, True),
    ("enum 配列", [1, 2], {"enum": [[1, 2], [3]]}, True),
    ("const ok", {"a": [1]}, {"const": {"a": [1]}}, True),
    ("const ng", 6, {"const": 5}, False),
]

# --- 数値 ---------------------------------------------------------------------
NUMBER_CASES = [
    ("minimum 境界", 5, {"minimum": 5}, True),
    ("minimum 未満", 4.9, {"minimum": 5}, False),
    ("maximum 超過", 6, {"maximum": 5}, False),
    ("maximum 境界", 5, {"maximum": 5}, True),
    ("exclusiveMinimum 境界", 5, {"exclusiveMinimum": 5}, False),
    ("exclusiveMinimum 超過", 5.1, {"exclusiveMinimum": 5}, True),
    ("exclusiveMaximum 境界", 5, {"exclusiveMaximum": 5}, False),
    ("exclusiveMaximum 未満", 4.9, {"exclusiveMaximum": 5}, True),
    ("数値キーワードは文字列に無効", "x", {"maximum": 5}, True),
    ("multipleOf 小数", 0.3, {"multipleOf": 0.1}, True),
    ("multipleOf ng", 10, {"multipleOf": 3}, False),
    ("multipleOf 整数", 12, {"multipleOf": 4}, True),
]

# --- 文字列 -------------------------------------------------------------------
STRING_CASES = [
    ("minLength ng", "ab", {"minLength": 3}, False),
    ("minLength 全角は文字数", "あいう", {"minLength": 3}, True),
    ("maxLength ng", "abc", {"maxLength": 2}, False),
    ("maxLength 全角", "日本", {"maxLength": 2}, True),
    ("pattern ok", "abc", {"pattern": "^[a-z]+$"}, True),
    ("pattern ng", "ABC", {"pattern": "^[a-z]+$"}, False),
    ("pattern は部分一致", "abc", {"pattern": "b+"}, True),
    ("pattern エスケープ", "123-4567", {"pattern": "^\\d{3}-\\d{4}$"}, True),
    ("pattern 不正な正規表現は無視", "abc", {"pattern": "("}, True),
    ("文字列キーワードは数値に無効", 1, {"minLength": 3}, True),
]

# --- 配列 ---------------------------------------------------------------------
ARRAY_CASES = [
    ("items 単一 ok", [1, 2, 3], {"items": {"type": "integer"}}, True),
    ("items 単一 ng", [1, "x"], {"items": {"type": "integer"}}, False),
    ("items タプル ok 余分は自由", ["a", 1, True],
     {"items": [{"type": "string"}, {"type": "integer"}]}, True),
    ("items タプル ng", ["a", "b"],
     {"items": [{"type": "string"}, {"type": "integer"}]}, False),
    ("minItems ng", [1], {"minItems": 2}, False),
    ("minItems ok", [1, 2], {"minItems": 2}, True),
    ("maxItems ng", [1, 2], {"maxItems": 1}, False),
    ("uniqueItems ok", [1, 2, 3], {"uniqueItems": True}, True),
    ("uniqueItems ng", [1, 2, 1], {"uniqueItems": True}, False),
    ("uniqueItems 1 と 1.0 は同一", [1, 1.0], {"uniqueItems": True}, False),
    ("uniqueItems オブジェクト", [{"a": 1}, {"a": 1}], {"uniqueItems": True}, False),
    ("uniqueItems ネスト", [[1], [2]], {"uniqueItems": True}, True),
    ("contains ok", ["a", 1], {"contains": {"type": "integer"}}, True),
    ("contains ng", ["a", "b"], {"contains": {"type": "integer"}}, False),
    ("contains 空配列", [], {"contains": {}}, False),
]

# --- オブジェクト -------------------------------------------------------------
OBJECT_CASES = [
    ("properties + required ok", {"a": 1},
     {"properties": {"a": {"type": "integer"}}, "required": ["a"]}, True),
    ("properties の型 ng", {"a": "x"},
     {"properties": {"a": {"type": "integer"}}, "required": ["a"]}, False),
    ("required ng", {},
     {"properties": {"a": {"type": "integer"}}, "required": ["a"]}, False),
    ("properties 未存在は required なしなら ok", {}, {"properties": {"a": {}}}, True),
    ("additionalProperties false ok", {"a": 1},
     {"properties": {"a": {}}, "additionalProperties": False}, True),
    ("additionalProperties false ng", {"a": 1, "b": 2},
     {"properties": {"a": {}}, "additionalProperties": False}, False),
    ("additionalProperties schema ng", {"x": 1},
     {"additionalProperties": {"type": "string"}}, False),
    ("additionalProperties schema ok", {"x": "s"},
     {"additionalProperties": {"type": "string"}}, True),
    ("minProperties ng", {}, {"minProperties": 1}, False),
    ("maxProperties ng", {"a": 1, "b": 2}, {"maxProperties": 1}, False),
    ("patternProperties ok", {"S_x": "v"},
     {"patternProperties": {"^S_": {"type": "string"}}}, True),
    ("patternProperties ng", {"S_x": 5},
     {"patternProperties": {"^S_": {"type": "string"}}}, False),
    ("patternProperties は additionalProperties を免除", {"S_x": 1, "b": 2},
     {"patternProperties": {"^S_": {}}, "additionalProperties": False}, False),
    ("patternProperties 一致キーは追加扱いしない", {"S_x": 1},
     {"patternProperties": {"^S_": {}}, "additionalProperties": False}, True),
    ("propertyNames ok", {"abc": 1}, {"propertyNames": {"pattern": "^[a-z]+$"}}, True),
    ("propertyNames ng", {"Abc": 1}, {"propertyNames": {"pattern": "^[a-z]+$"}}, False),
]

# --- 組み合わせ ---------------------------------------------------------------
COMBINATOR_CASES = [
    ("anyOf ok", 1, {"anyOf": [{"type": "string"}, {"type": "integer"}]}, True),
    ("anyOf ng", 1.5, {"anyOf": [{"type": "string"}, {"type": "integer"}]}, False),
    ("allOf ok", 4, {"allOf": [{"type": "integer"}, {"minimum": 3}]}, True),
    ("allOf ng", 2, {"allOf": [{"type": "integer"}, {"minimum": 3}]}, False),
    ("oneOf ちょうど 1 つ", -1, {"oneOf": [{"type": "integer"}, {"minimum": 0}]}, True),
    ("oneOf 排他違反（2 つ一致）", 1,
     {"oneOf": [{"type": "integer"}, {"minimum": 0}]}, False),
    ("oneOf 0 個一致", "x", {"oneOf": [{"type": "integer"}, {"type": "boolean"}]}, False),
    ("not ok", 1, {"not": {"type": "string"}}, True),
    ("not ng", "x", {"not": {"type": "string"}}, False),
    ("if/then ok", {"t": "a", "x": 1},
     {"if": {"properties": {"t": {"const": "a"}}, "required": ["t"]},
      "then": {"required": ["x"]}}, True),
    ("if/then ng", {"t": "a"},
     {"if": {"properties": {"t": {"const": "a"}}, "required": ["t"]},
      "then": {"required": ["x"]}}, False),
    ("if/else ok", {"t": "b", "y": 1},
     {"if": {"properties": {"t": {"const": "a"}}, "required": ["t"]},
      "else": {"required": ["y"]}}, True),
    ("if/else ng", {"t": "b"},
     {"if": {"properties": {"t": {"const": "a"}}, "required": ["t"]},
      "else": {"required": ["y"]}}, False),
    ("if のみは何もしない", {"t": "a"}, {"if": {"type": "object"}}, True),
    ("boolean schema true", {"anything": [1]}, True, True),
    ("boolean schema false", 1, False, False),
]

# --- $ref ---------------------------------------------------------------------
REF_CASES = [
    ("$ref definitions ok", 3,
     {"definitions": {"pos": {"type": "integer", "minimum": 1}},
      "$ref": "#/definitions/pos"}, True),
    ("$ref definitions ng", 0,
     {"definitions": {"pos": {"type": "integer", "minimum": 1}},
      "$ref": "#/definitions/pos"}, False),
    ("$ref $defs ok", "x", {"$defs": {"s": {"type": "string"}}, "$ref": "#/$defs/s"}, True),
    ("$ref $defs ng", 1, {"$defs": {"s": {"type": "string"}}, "$ref": "#/$defs/s"}, False),
    ("$ref 再帰 ok", {"child": {"child": {}}},
     {"type": "object", "properties": {"child": {"$ref": "#"}}}, True),
    ("$ref 再帰 ng", {"child": {"child": 1}},
     {"type": "object", "properties": {"child": {"$ref": "#"}}}, False),
    ("$ref の兄弟キーは無視", "long",
     {"$ref": "#/definitions/s", "maxLength": 1,
      "definitions": {"s": {"type": "string"}}}, True),
    ("$ref 配列 items 内", [1, 2],
     {"definitions": {"i": {"type": "integer"}}, "items": {"$ref": "#/definitions/i"}},
     True),
]

# --- ネストした総合ケース -----------------------------------------------------
NESTED_CASES = [
    ("総合 人物 ok",
     {"name": "Taro", "age": 30, "tags": ["a", "b"],
      "address": {"city": "Tokyo", "zip": "100-0001"}},
     {"type": "object",
      "properties": {
          "name": {"type": "string", "minLength": 1},
          "age": {"type": "integer", "minimum": 0, "maximum": 150},
          "tags": {"type": "array", "items": {"type": "string"}, "uniqueItems": True},
          "address": {"type": "object",
                      "properties": {"city": {"type": "string"},
                                     "zip": {"pattern": "^\\d{3}-\\d{4}$"}},
                      "required": ["city"]}},
      "required": ["name", "age"]}, True),
    ("総合 人物 ng（複数違反）",
     {"name": "", "age": -1, "tags": ["a", "a"],
      "address": {"zip": "bad"}},
     {"type": "object",
      "properties": {
          "name": {"type": "string", "minLength": 1},
          "age": {"type": "integer", "minimum": 0},
          "tags": {"type": "array", "uniqueItems": True},
          "address": {"type": "object",
                      "properties": {"zip": {"pattern": "^\\d{3}-\\d{4}$"}},
                      "required": ["city"]}},
      "required": ["name", "age"]}, False),
    ("未対応キーワードは無視",
     "not-an-email",
     {"format": "email", "title": "t", "dependencies": {"a": ["b"]},
      "additionalItems": False}, True),
]

ALL_CASES = (
    TYPE_CASES
    + ENUM_CASES
    + NUMBER_CASES
    + STRING_CASES
    + ARRAY_CASES
    + OBJECT_CASES
    + COMBINATOR_CASES
    + REF_CASES
    + NESTED_CASES
)

for label, doc, schema, expected in ALL_CASES:
    check_valid(label, j(doc), j(schema), expected)

# --- エラーの keyword / path ---------------------------------------------------
check_keywords("keyword type", {"a": 1},
               {"properties": {"a": {"type": "string"}}}, ["type"])
check_keywords("keyword required", {}, {"required": ["a", "b"]},
               ["required", "required"])
check_paths("path 配列要素", [1, "x", 3], {"items": {"type": "integer"}}, ["/1"])
check_paths("path ネスト", {"items": [{"x": "bad"}]},
            {"properties": {"items": {"items": {"properties": {"x": {"type": "integer"}}}}}},
            ["/items/0/x"])
check_paths("path エスケープ", {"a/b~c": 1},
            {"properties": {"a/b~c": {"type": "string"}}},
            ["/a~1b~0c"])
check_keywords("keyword oneOf 排他", 1,
               {"oneOf": [{"type": "integer"}, {"minimum": 0}]}, ["oneOf"])
check_keywords("keyword uniqueItems", [1, 1], {"uniqueItems": True}, ["uniqueItems"])
check_keywords("keyword additionalProperties", {"b": 1},
               {"properties": {"a": {}}, "additionalProperties": False},
               ["additionalProperties"])
check_keywords("keyword $ref 未解決", 1, {"$ref": "#/definitions/missing"}, ["$ref"])

# --- 不正な JSON / NULL / 非 TEXT ----------------------------------------------
check_valid("doc が不正 JSON", "{not json", "{}", None)
check_valid("schema が不正 JSON", "1", "{not json", None)
check_valid("doc が空文字列", "", "{}", None)
check_valid("doc が NULL", None, "{}", None)
check_valid("schema が NULL", "1", None, None)
check_valid("doc が非 TEXT（整数）", 123, "{}", None)
check_valid("schema が非 TEXT（整数）", "1", 123, None)

# --- 深さの制限 ---------------------------------------------------------------
# $ref 連鎖で検証の深さ 100 を作る（JSON の入れ子は浅いまま、スキーマ再帰の
# 上限 64 を超えさせる）。
defs = {f"n{i}": {"$ref": f"#/definitions/n{i + 1}"} for i in range(100)}
defs["n100"] = {"type": "integer"}
deep_schema = {"definitions": defs, "$ref": "#/definitions/n0"}
check_valid("深さ 100 は $depth で打ち切り", "1", j(deep_schema), False)
deep_errs = error_list("1", j(deep_schema))
if isinstance(deep_errs, list) and any(e["keyword"] == "$depth" for e in deep_errs):
    passed += 1
else:
    fail("深さ制限の keyword", f"errors={deep_errs!r}")

# 上限内の深さは正常。
ok_schema = {"type": "integer"}
ok_doc = 1
for _ in range(20):
    ok_schema = {"type": "object", "properties": {"a": ok_schema}}
    ok_doc = {"a": ok_doc}
check_valid("深さ 20 は正常", j(ok_doc), j(ok_schema), True)

# 自己参照 $ref は無限再帰せず打ち切られる。
check_valid("自己参照 $ref は停止する", "1", j({"$ref": "#"}), False)
self_errs = error_list("1", j({"$ref": "#"}))
if isinstance(self_errs, list) and any(e["keyword"] == "$depth" for e in self_errs):
    passed += 1
else:
    fail("自己参照の $depth", f"errors={self_errs!r}")

# --- サイズの制限 -------------------------------------------------------------
big_bad = ["x"] * 2000
errs = error_list(j(big_bad), j({"items": {"type": "integer"}}))
if isinstance(errs, list) and len(errs) == 1000:
    passed += 1
else:
    fail("エラー件数の上限", f"len={0 if errs is None else len(errs)}, 期待は 1000")
check_valid("巨大配列の valid は 0", j(big_bad), j({"items": {"type": "integer"}}), False)
check_valid("巨大配列（妥当）", j(list(range(2000))),
            j({"items": {"type": "integer"}}), True)

# --- まとめ -------------------------------------------------------------------
total = passed + len(failed)
print(f"json_schema: {total} 件中 passed: {passed}, failed: {len(failed)}")
for message in failed:
    print("  FAIL", message)
sys.exit(1 if failed else 0)
