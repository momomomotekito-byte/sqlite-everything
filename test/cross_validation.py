"""標準ライブラリ／参照実装との相互運用性 (cross validation) チェック。

この DLL が提供する変換関数と、Python の参照実装を両方向で突き合わせる。

  * json_to_msgpack / msgpack_to_json  <->  msgpack パッケージ
  * yaml_to_json                      <->  yaml.safe_load (対応サブセットのみ)
  * json_to_cbor / cbor_to_json        <->  cbor2 (無ければスキップ)

比較はバイト列ではなく意味的 (JSON として等しいか) に行う。

Usage:
  python test/cross_validation.py <path-to-sqlite_everything.dll>
"""
import json
import os
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join("target", "debug", "sqlite_everything.dll")
if not os.path.exists(DLL):
    print(f"DLL が見つかりません: {DLL}")
    sys.exit(2)

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

try:
    import msgpack
except ImportError:
    msgpack = None

try:
    import yaml
except ImportError:
    yaml = None

try:
    import cbor2
except ImportError:
    cbor2 = None


# ---------------------------------------------------------------------------
# 意味的比較
# ---------------------------------------------------------------------------
def equiv(a, b):
    """JSON 由来の値どうしを意味的に比較する。

    - bool と数値を混同しない (Python では True == 1 のため)
    - int / float は値として比較 (1 == 1.0 は等しい)
    - dict / list は再帰的に比較
    """
    if isinstance(a, bool) or isinstance(b, bool):
        return isinstance(a, bool) and isinstance(b, bool) and a is b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return a == b
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(equiv(a[k], b[k]) for k in a)
    if isinstance(a, (list, tuple)) and isinstance(b, (list, tuple)):
        return len(a) == len(b) and all(equiv(x, y) for x, y in zip(a, b))
    return type(a) is type(b) and a == b


def show(v, limit=300):
    try:
        s = json.dumps(v, ensure_ascii=False, default=repr, sort_keys=True)
    except (TypeError, ValueError):
        s = repr(v)
    return s if len(s) <= limit else s[:limit] + " …"


# ---------------------------------------------------------------------------
# 集計
# ---------------------------------------------------------------------------
stats = {}      # format -> [ok, bad]
skips = {}      # format -> reason
details = []    # 不一致の詳細


def record(fmt, label, expected, got):
    ok, bad = stats.setdefault(fmt, [0, 0])
    if equiv(expected, got):
        stats[fmt][0] += 1
    else:
        stats[fmt][1] += 1
        details.append((fmt, label, expected, got))


def skip(fmt, reason):
    skips[fmt] = reason


def call(sql, arg):
    return con.execute(sql, (arg,)).fetchone()[0]


# ---------------------------------------------------------------------------
# サンプル
# ---------------------------------------------------------------------------
# JSON として表現できる値 (msgpack / cbor の両方向に使う)
JSON_SAMPLES = [
    "null",
    "true",
    "false",
    "0",
    "-1",
    "42",
    "-123456789",
    "9007199254740993",
    "18446744073709551615",
    "3.14",
    "-2.5",
    "0.0",
    '""',
    '"hello"',
    '"日本語テキスト"',
    "[]",
    "[1, 2, 3]",
    '[1, "two", true, null, 3.5]',
    "{}",
    '{"a": 1}',
    '{"a": {"b": [1, 2, {"c": null}]}}',
    '{"unicode": "😀", "キー": "値"}',
    '{"nested": [[[[]]]]}',
    '{"empty_obj": {}, "empty_arr": []}',
    "[true, false, true]",
    r'"escaped \"quote\" and \\ backslash \n newline"',
    '{"mixed": [1, 2.0, 3, "4", true, false, null]}',
    '{"deep": {"x": [{"y": [1, {"z": "end"}]}]}}',
]

# YAML の対応サブセット (単純なスカラー・リスト・マップ) のみ
YAML_SAMPLES = [
    "42",
    "hello",
    "true",
    "false",
    "null",
    "3.14",
    "-5",
    "123456789",
    "0.5",
    '"hello world"',
    "[1, 2, 3]",
    "- a\n- b\n- c",
    "a: 1\nb: 2",
    "name: app\nversion: 1.2.3",
    "outer:\n  inner: 1\n  flag: true",
    "- x: 1\n- x: 2",
    "[]",
    "{}",
    "a: [1, 2]\nb: {c: 3}",
    "greeting: こんにちは",
    "- - 1\n  - 2\n- 3",
    'key: "a: b"',
    "[1, null, 2]",
    "a:\n  b:\n    c: [1, 2]",
]


# ---------------------------------------------------------------------------
# MessagePack
# ---------------------------------------------------------------------------
def check_msgpack():
    fmt = "msgpack"
    if msgpack is None:
        skip(fmt, "Python の msgpack パッケージが無い")
        return
    for doc in JSON_SAMPLES:
        obj = json.loads(doc)

        # 自分でエンコード -> 参照実装でデコード
        raw = call("select json_to_msgpack(?)", doc)
        if raw is None:
            record(fmt, f"ours->py {doc}", obj, "<NULL>")
        else:
            try:
                got = msgpack.unpackb(bytes(raw), raw=False, strict_map_key=False)
            except Exception as exc:  # noqa: BLE001
                got = f"<decode error: {exc}>"
            record(fmt, f"ours->py {doc}", obj, got)

        # 参照実装でエンコード -> 自分でデコード
        blob = msgpack.packb(obj, use_bin_type=True)
        text = call("select msgpack_to_json(?)", blob)
        if text is None:
            record(fmt, f"py->ours {doc}", obj, "<NULL>")
        else:
            try:
                got = json.loads(text)
            except Exception as exc:  # noqa: BLE001
                got = f"<json error: {exc}> {text!r}"
            record(fmt, f"py->ours {doc}", obj, got)


# ---------------------------------------------------------------------------
# YAML
# ---------------------------------------------------------------------------
def check_yaml():
    fmt = "yaml"
    if yaml is None:
        skip(fmt, "Python の pyyaml パッケージが無い")
        return
    for doc in YAML_SAMPLES:
        expected = yaml.safe_load(doc)
        text = call("select yaml_to_json(?)", doc)
        if text is None:
            record(fmt, f"yaml_to_json {doc!r}", expected, "<NULL>")
        else:
            try:
                got = json.loads(text)
            except Exception as exc:  # noqa: BLE001
                got = f"<json error: {exc}> {text!r}"
            record(fmt, f"yaml_to_json {doc!r}", expected, got)


# ---------------------------------------------------------------------------
# CBOR
# ---------------------------------------------------------------------------
def check_cbor():
    fmt = "cbor"
    if cbor2 is None:
        skip(fmt, "Python の cbor2 パッケージが無い")
        return
    for doc in JSON_SAMPLES:
        obj = json.loads(doc)

        # 自分でエンコード -> 参照実装でデコード
        raw = call("select json_to_cbor(?)", doc)
        if raw is None:
            record(fmt, f"ours->py {doc}", obj, "<NULL>")
        else:
            try:
                got = cbor2.loads(bytes(raw))
            except Exception as exc:  # noqa: BLE001
                got = f"<decode error: {exc}>"
            record(fmt, f"ours->py {doc}", obj, got)

        # 参照実装でエンコード -> 自分でデコード
        blob = cbor2.dumps(obj)
        text = call("select cbor_to_json(?)", blob)
        if text is None:
            record(fmt, f"py->ours {doc}", obj, "<NULL>")
        else:
            try:
                got = json.loads(text)
            except Exception as exc:  # noqa: BLE001
                got = f"<json error: {exc}> {text!r}"
            record(fmt, f"py->ours {doc}", obj, got)


# ---------------------------------------------------------------------------
# 実行
# ---------------------------------------------------------------------------
check_msgpack()
check_yaml()
check_cbor()

print(f"DLL: {DLL}")
print(f"サンプル数: JSON {len(JSON_SAMPLES)} / YAML {len(YAML_SAMPLES)}")
print()

for fmt in ("msgpack", "yaml", "cbor"):
    if fmt in skips:
        print(f"[{fmt}] スキップ: {skips[fmt]}")
        continue
    ok, bad = stats.get(fmt, (0, 0))
    print(f"[{fmt}] 一致 {ok} 件 / 不一致 {bad} 件")

if details:
    print()
    print(f"=== 不一致の詳細 ({len(details)} 件) ===")
    for fmt, label, expected, got in details:
        print(f"- [{fmt}] {label}")
        print(f"    期待 (参照実装): {show(expected)}")
        print(f"    実際 (この DLL): {show(got)}")

total_bad = sum(bad for _, bad in stats.values())
sys.exit(1 if total_bad else 0)
