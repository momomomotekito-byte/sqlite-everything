"""bencode.rs (bencode_encode / bencode_decode) の総合テスト。

検証内容:
  - JSON <-> bencode の往復（意味的等価）
  - オブジェクトキーの UTF-8 バイト順ソート
  - 日本語（マルチバイト）文字列
  - ネスト（配列・オブジェクト混在）
  - 境界（0, 1, -1, i64::MIN / i64::MAX）
  - null / 真偽値の規約（非可逆であること）
  - 不正入力（デコード・エンコードの両方）が NULL になること
  - 深さ制限（128段は可、129段は不可）
  - サイズ制限（16 MiB 超は NULL）
  - 不正 UTF-8 のデコード規約（ロッシー -> U+FFFD）

Usage:
  python test/bencode.py [path-to-sqlite_everything.dll]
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


def enc(json_text):
    """JSON テキスト -> bencode BLOB（SQL NULL は None）。"""
    return con.execute("select bencode_encode(?)", (json_text,)).fetchone()[0]


def dec(blob):
    """bencode -> JSON テキスト（SQL NULL は None）。"""
    return con.execute("select bencode_decode(?)", (blob,)).fetchone()[0]


def check_enc(label, json_text, expected_bytes):
    check(f"encode {label}", enc(json_text), expected_bytes)


def check_enc_null(label, json_text):
    check(f"encode NULL {label}", enc(json_text), None)


def check_dec(label, blob, expected_json):
    got = dec(blob)
    if expected_json is None:
        check(f"decode {label}", got, None)
        return
    check(f"decode {label}", None if got is None else json.loads(got), json.loads(expected_json))


def check_dec_null(label, blob):
    check(f"decode NULL {label}", dec(blob), None)


def check_roundtrip(label, json_text):
    """エンコード -> デコードで意味的に元へ戻ることを確認する。"""
    blob = enc(json_text)
    if blob is None:
        check(f"roundtrip {label}", None, json_text)
        return
    out = dec(blob)
    check(f"roundtrip {label}", None if out is None else json.loads(out), json.loads(json_text))


# ---------------------------------------------------------------------------
# 基本エンコード（正確なバイト列）
# ---------------------------------------------------------------------------
print("== encode: exact bytes ==")
check_enc("int 0", "0", b"i0e")
check_enc("int 1", "1", b"i1e")
check_enc("int -1", "-1", b"i-1e")
check_enc("int 42", "42", b"i42e")
check_enc("int -42", "-42", b"i-42e")
check_enc("empty string", '""', b"0:")
check_enc("string spam", '"spam"', b"4:spam")
check_enc("empty list", "[]", b"le")
check_enc("empty object", "{}", b"de")
check_enc("list", "[1,2,3]", b"li1ei2ei3ee")
check_enc("nested list", '["a",[1]]', b"l1:ali1eee")
# キーはソートされる（入力順 b,a -> 出力 a,b）
check_enc("object sorted", '{"b":1,"a":2}', b"d1:ai2e1:bi1ee")
check_enc("object one", '{"a":1}', b"d1:ai1ee")
check_enc("true -> i1e", "true", b"i1e")
check_enc("false -> i0e", "false", b"i0e")
check_enc("null -> 0:", "null", b"0:")

# ---------------------------------------------------------------------------
# キーの UTF-8 バイト順
# ---------------------------------------------------------------------------
print("== encode: key byte order ==")
# 'z' = 0x7a は 'é' = 0xc3 0xa9 より小さい
check_enc("ascii before multibyte", '{"é":1,"z":2}', b"d1:zi2e2:\xc3\xa9i1ee")
# 'あ' = 0xe3 0x81 0x82、'a' = 0x61
check_enc("a before hiragana", '{"あ":1,"a":2}', b"d1:ai2e3:\xe3\x81\x82i1ee")
# 長さの異なるキー: "a" は "aa" の接頭辞なので先
check_enc("prefix key first", '{"aa":1,"a":2}', b"d1:ai2e2:aai1ee")

# ---------------------------------------------------------------------------
# 日本語・ネスト・往復
# ---------------------------------------------------------------------------
print("== roundtrip ==")
check_enc("japanese", '"日本語"', b"9:\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e")
check_dec("japanese", b"9:\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e", '"日本語"')

ROUNDTRIP = [
    "0", "1", "-1", "42", "-42",
    '""', '"hello"', '"日本語テキスト"', '"emoji 🚀"',
    "[]", "{}", "[1,2,3]", '{"a":1,"b":[2,3],"c":{"d":"e"}}',
    "[true,false]",  # 真偽値は i1e/i0e -> 1/0 になるので下で別途扱う
    '[[[[1]]]]',
    '{"z":0,"a":1,"m":2}',
    '[{"x":[1,{"y":2}]}]',
]
for text in ROUNDTRIP:
    # true/false は整数へ変わるので往復比較からは除外
    if text == "[true,false]":
        continue
    check_roundtrip(text, text)

# 真偽値は 1/0 に落ちる（規約の明文化どおり非可逆）
check_dec("bool lossy true", b"i1e", "1")
check_dec("bool lossy false", b"i0e", "0")
# null は空文字列に落ちる（規約の明文化どおり非可逆）
check_dec("null lossy", b"0:", '""')

# ---------------------------------------------------------------------------
# 境界値
# ---------------------------------------------------------------------------
print("== boundaries ==")
check_enc("i64 min", "-9223372036854775808", b"i-9223372036854775808e")
check_enc("i64 max", "9223372036854775807", b"i9223372036854775807e")
check_dec("i64 min", b"i-9223372036854775808e", "-9223372036854775808")
check_dec("i64 max", b"i9223372036854775807e", "9223372036854775807")
check_enc_null("i64 max + 1", "9223372036854775808")
check_enc_null("i64 min - 1", "-9223372036854775809")
check_dec_null("i64 overflow", b"i9223372036854775808e")
check_dec_null("i64 underflow", b"i-9223372036854775809e")

# ---------------------------------------------------------------------------
# 不正な JSON（エンコード -> NULL）
# ---------------------------------------------------------------------------
print("== invalid encode ==")
for bad in ["", "{", "}", "[1,]", "nul", "tru", "1 2", '"unterminated', "NaN", "Infinity"]:
    check_enc_null(repr(bad), bad)
# bencode は浮動小数点を持たない
for bad in ["1.5", "1.0", "1e2", "-0.5"]:
    check_enc_null(f"float {bad}", bad)
# 非 TEXT / NULL 引数
check("encode SQL NULL", con.execute("select bencode_encode(NULL)").fetchone()[0], None)
check("encode integer arg", con.execute("select bencode_encode(1)").fetchone()[0], None)

# ---------------------------------------------------------------------------
# 不正な bencode（デコード -> NULL）
# ---------------------------------------------------------------------------
print("== invalid decode ==")
INVALID = [
    b"",            # 空
    b"i",           # 未終端
    b"ie",          # 数字なし
    b"i-e",         # 符号のみ
    b"i03e",        # 先頭ゼロ
    b"i-0e",        # -0
    b"i1",          # 'e' なし
    b"i+1e",        # '+' 不可
    b"i 1e",        # 空白
    b"i1.5e",       # 小数
    b"i1ee",        # 余剰
    b"-1",          # 負の長さ
    b"1",           # ':' なし
    b"1:",          # 本体不足
    b"2:ab",        # 長さ不一致（実際は一致するが下と区別）
    b"2:a",         # 本体不足
    b"01:a",        # 長さの先頭ゼロ
    b"00:",         # 長さの先頭ゼロ
    b"l",           # 未終端リスト
    b"d",           # 未終端辞書
    b"di1ei2ee",    # キーが文字列でない
    b"d1:ai1e1:ai2ee",  # 重複キー
    b"d1:bi1e1:ai2ee",  # キー順序違反
    b"d1:ai1e",     # 値なし
    b"i1ei2e",      # 末尾ゴミ
    b"1:aX",        # 末尾ゴミ
    b"e",           # 先頭が終端
    b"x",           # 未知の型
    b"2:ab",        # 実際は有効（下で有効テストに入れる）
]
# "2:ab" は有効なので上のリストから除外する
INVALID = [b for b in INVALID if b != b"2:ab"]
for blob in INVALID:
    check_dec_null(repr(blob), blob)

# 有効だが紛らわしいもの
check_dec("empty string", b"0:", '""')
check_dec("two-byte string", b"2:ab", '"ab"')
check_dec("empty list", b"le", "[]")
check_dec("empty dict", b"de", "{}")

# TEXT を BLOB 代わりに受け付ける
check("decode from TEXT", con.execute("select bencode_decode('i7e')").fetchone()[0], "7")
check("decode SQL NULL", con.execute("select bencode_decode(NULL)").fetchone()[0], None)
check("decode integer arg", con.execute("select bencode_decode(1)").fetchone()[0], None)

# ---------------------------------------------------------------------------
# 不正 UTF-8 のデコード規約（ロッシー）
# ---------------------------------------------------------------------------
print("== invalid utf-8 ==")
# 0xff は不正 -> U+FFFD
check("decode 0xff", json.loads(dec(b"1:\xff")), "\ufffd")
# 0xe3 0x81 は途中で切れた 3 バイト列 -> U+FFFD
check("decode truncated utf8", json.loads(dec(b"2:\xe3\x81")), "\ufffd")
# 有効な UTF-8 はそのまま
check("decode valid utf8", json.loads(dec(b"3:\xe3\x81\x82")), "あ")
# 不正バイトの後ろに有効文字が続く
check("decode mixed", json.loads(dec(b"3:\xffab")), "\ufffdab")

# ---------------------------------------------------------------------------
# 深さ制限（128 段は可、129 段は不可）
# ---------------------------------------------------------------------------
print("== depth limit ==")
deep_ok = b"l" * 128 + b"e" * 128
deep_ng = b"l" * 129 + b"e" * 129
check("decode depth 128 ok", dec(deep_ok) is not None, True)
check_dec_null("decode depth 129", deep_ng)
json_ok = "[" * 127 + "]" * 127
json_ng = "[" * 129 + "]" * 129
# encode は serde_json の再帰上限のため 127 段まで（decode は 128 段）。
check("encode depth 127 ok", enc(json_ok) is not None, True)
check_enc_null("encode depth 129", json_ng)

# ---------------------------------------------------------------------------
# サイズ制限（16 MiB 超は NULL）
# ---------------------------------------------------------------------------
print("== size limit ==")
LIMIT = 16 * 1024 * 1024
oversized = b"x" * (LIMIT + 1)
check("decode oversized", dec(oversized), None)
# ちょうど上限の文字列 BLOB は長さヘッダ込みで上限を超えるため NULL になる。
# 上限内に収まる長さで往復できることを確認する。
inner = LIMIT - 16
blob = str(inner).encode() + b":" + b"a" * inner
check("decode under limit", dec(blob) is not None, True)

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
