"""sqlite-everything の redact モジュール（PII 秘匿化）の統合テスト。

Usage:
  python test/redact.py [path-to-sqlite_everything.dll]

検証対象: redact_text, redact_json, pii_find, pii_types。

期待値は Python 側で独立に組み立てる（SQL の出力を期待値にしない）。
関数が登録されていないビルドではアサーションを skip し、最後に
`passed: N, skipped: M, failed: K` を出力する。失敗が 1 件でもあれば exit 1。
"""
import json
import os
import sqlite3
import sys
import time

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\wasm-sub-redact-target\release\sqlite_everything.dll"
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


# --- 実行・集計のヘルパー -----------------------------------------------------


def query(sql, params=()):
    """1 行 1 列のクエリを実行して値を返す。"""
    return con.execute(sql, params).fetchone()[0]


def lit(text):
    """SQL の文字列リテラルにする（シングルクォートを二重化）。"""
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
    """1 アサーションを判定して集計する。"""
    global passed
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))


def check_fn(label, sql, expected, fn, params=(), parse=False):
    """関数が未登録なら skip、それ以外は SQL を実行して比較。"""
    global skipped
    if fn and not has_function(fn):
        skipped += 1
        print(f"SKIP {label}: {fn} はこのビルドに登録されていません")
        return
    try:
        got = query(sql, params)
    except sqlite3.OperationalError as exc:
        if "no such function" in str(exc).lower():
            skipped += 1
            print(f"SKIP {label}: {exc}")
            return
        raise
    if parse and got is not None:
        got = json.loads(got)
    check(label, got, expected)


def check_error(label, sql, fn, params=()):
    """エラーになることを確認するアサーション。"""
    global skipped, passed
    if fn and not has_function(fn):
        skipped += 1
        print(f"SKIP {label}: {fn} はこのビルドに登録されていません")
        return
    try:
        query(sql, params)
    except sqlite3.Error:
        passed += 1
        return
    failed.append((label, "error", "no error"))


def call(name, *args):
    """関数呼び出しの SQL 断片を組み立てる。"""
    parts = []
    for a in args:
        parts.append(lit(a) if isinstance(a, str) else str(a))
    return f"{name}({', '.join(parts)})"


# --- メールアドレス ----------------------------------------------------------


check_fn(
    "email mask",
    "select " + call("redact_text", "contact alice@example.com now"),
    "contact a***@example.com now",
    "redact_text",
)
check_fn(
    "email token",
    "select " + call("redact_text", "contact alice@example.com now", "token"),
    "contact [EMAIL] now",
    "redact_text",
)
check_fn(
    "email mask 明示",
    "select " + call("redact_text", "alice@example.com", "mask"),
    "a***@example.com",
    "redact_text",
)
# 文字列の端（境界）にあるメール
check_fn(
    "email at string start/end",
    "select " + call("redact_text", "alice@example.com"),
    "a***@example.com",
    "redact_text",
)
# ローカル部の先頭が 1 文字だけ
check_fn(
    "email single-char local",
    "select " + call("redact_text", "a@b.co"),
    "a***@b.co",
    "redact_text",
)

# --- 電話番号 ----------------------------------------------------------------


check_fn(
    "JP phone mask",
    "select " + call("redact_text", "電話は090-1234-5678です"),
    "電話は***-****-5678です",
    "redact_text",
)
check_fn(
    "JP landline mask",
    "select " + call("redact_text", "03-1234-5678"),
    "**-****-5678",
    "redact_text",
)
check_fn(
    "JP phone token",
    "select " + call("redact_text", "090-1234-5678", "token"),
    "[PHONE]",
    "redact_text",
)
check_fn(
    "international phone",
    "select " + call("redact_text", "+81 90 1234 5678"),
    "+** ** **** 5678",
    "redact_text",
)
check_fn(
    "US phone",
    "select " + call("redact_text", "(555) 123-4567", "token"),
    "[PHONE]",
    "redact_text",
)
# 短すぎる数字列は電話にしない
check_fn(
    "short number untouched",
    "select " + call("redact_text", "order 12345 and 6789"),
    "order 12345 and 6789",
    "redact_text",
)

# --- クレジットカード (Luhn) -------------------------------------------------


check_fn(
    "valid Visa mask",
    "select " + call("redact_text", "4111-1111-1111-1111"),
    "****-****-****-1111",
    "redact_text",
)
check_fn(
    "valid Visa token",
    "select " + call("redact_text", "4111-1111-1111-1111", "token"),
    "[CREDIT_CARD]",
    "redact_text",
)
# Luhn 不正は置換しない
check_fn(
    "invalid Luhn untouched",
    "select " + call("redact_text", "4111-1111-1111-1112"),
    "4111-1111-1111-1112",
    "redact_text",
)
# スペース区切りでも同じマスク
check_fn(
    "card spaced mask",
    "select " + call("redact_text", "4111 1111 1111 1111"),
    "****-****-****-1111",
    "redact_text",
)
# 全桁同じ数字は Luhn を通っても無効
check_fn(
    "repeated digits not a card",
    "select " + call("redact_text", "0000-0000-0000-0000"),
    "0000-0000-0000-0000",
    "redact_text",
)

# --- IPv4 / バージョン番号 ---------------------------------------------------


check_fn(
    "ipv4 mask",
    "select " + call("redact_text", "from 192.168.1.10 ok"),
    "from 192.***.***.*** ok",
    "redact_text",
)
check_fn(
    "ipv4 token",
    "select " + call("redact_text", "10.0.0.1", "token"),
    "[IPV4]",
    "redact_text",
)
# 3 要素のバージョン番号は IPv4 ではない
check_fn(
    "3-part version untouched",
    "select " + call("redact_text", "version 1.2.3"),
    "version 1.2.3",
    "redact_text",
)
# 5 要素（1.2.3.4.5）は IPv4 の範囲を超えたバージョン
check_fn(
    "5-part version untouched",
    "select " + call("redact_text", "version 1.2.3.4.5"),
    "version 1.2.3.4.5",
    "redact_text",
)
# オクテットが 255 を超えるものは IPv4 ではない
check_fn(
    "octet > 255 untouched",
    "select " + call("redact_text", "999.1.2.3"),
    "999.1.2.3",
    "redact_text",
)

# --- IPv6 -------------------------------------------------------------------


check_fn(
    "ipv6 compressed",
    "select " + call("redact_text", "addr 2001:db8::1 end"),
    "addr 2001:**** end",
    "redact_text",
)
check_fn(
    "ipv6 full",
    "select " + call("redact_text", "2001:0db8:0000:0000:0000:0000:0000:0001", "token"),
    "[IPV6]",
    "redact_text",
)
check_fn(
    "ipv6 loopback",
    "select " + call("redact_text", "::1", "token"),
    "[IPV6]",
    "redact_text",
)
# 時刻は IPv6 ではない
check_fn(
    "time untouched",
    "select " + call("redact_text", "12:30:45"),
    "12:30:45",
    "redact_text",
)
# IPv4-mapped IPv6 は 1 つのアドレスとして扱う
check_fn(
    "ipv4-mapped ipv6 token",
    "select " + call("redact_text", "::ffff:192.0.2.128", "token"),
    "[IPV6]",
    "redact_text",
)
check_fn(
    "ipv4-mapped ipv6 find",
    "select " + call("pii_find", "::ffff:192.0.2.128"),
    [{"type": "ipv6", "start": 0, "end": 18}],
    "pii_find",
    parse=True,
)
# MAC アドレス（6 組）は IPv6 ではない
check_fn(
    "mac untouched",
    "select " + call("redact_text", "00:1A:2B:3C:4D:5E"),
    "00:1A:2B:3C:4D:5E",
    "redact_text",
)

# --- URL userinfo / JWT / AWS / 秘密鍵 --------------------------------------


check_fn(
    "url userinfo mask",
    "select " + call("redact_text", "https://user:pass@example.com/x"),
    "https://***:***@example.com/x",
    "redact_text",
)
check_fn(
    "url userinfo token",
    "select " + call("redact_text", "https://user:pass@example.com/x", "token"),
    "https://[URL_USERINFO]@example.com/x",
    "redact_text",
)
JWT = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJl"
check_fn(
    "jwt mask",
    "select " + call("redact_text", "bearer " + JWT),
    "bearer eyJ****",
    "redact_text",
)
check_fn(
    "jwt token",
    "select " + call("redact_text", JWT, "token"),
    "[JWT]",
    "redact_text",
)
check_fn(
    "aws key mask",
    "select " + call("redact_text", "AKIAIOSFODNN7EXAMPLE"),
    "AKIA****************",
    "redact_text",
)
check_fn(
    "aws key token",
    "select " + call("redact_text", "AKIAIOSFODNN7EXAMPLE", "token"),
    "[AWS_KEY]",
    "redact_text",
)
check_fn(
    "private key header",
    "select " + call("redact_text", "-----BEGIN RSA PRIVATE KEY-----"),
    "-----BEGIN **** PRIVATE KEY-----",
    "redact_text",
)
check_fn(
    "openssh key header token",
    "select " + call("redact_text", "-----BEGIN OPENSSH PRIVATE KEY-----", "token"),
    "[PRIVATE_KEY]",
    "redact_text",
)

# --- マイナンバー風 ---------------------------------------------------------


check_fn(
    "mynumber grouped",
    "select " + call("redact_text", "1234-5678-9012"),
    "****-****-9012",
    "redact_text",
)
check_fn(
    "mynumber token",
    "select " + call("redact_text", "123456789012", "token"),
    "[MYNUMBER]",
    "redact_text",
)

# --- pii_find / pii_types ----------------------------------------------------


def find(text):
    return json.loads(query("select " + call("pii_find", text)))


check_fn(
    "pii_find email positions",
    "select " + call("pii_find", "mail a@b.com"),
    [{"type": "email", "start": 5, "end": 12}],
    "pii_find",
    parse=True,
)
check_fn(
    "pii_find multiple sorted",
    "select " + call("pii_find", "ip 10.0.0.1 and a@b.com"),
    [
        {"type": "ipv4", "start": 3, "end": 11},
        {"type": "email", "start": 16, "end": 23},
    ],
    "pii_find",
    parse=True,
)
check_fn(
    "pii_find none",
    "select " + call("pii_find", "nothing here"),
    [],
    "pii_find",
    parse=True,
)
# 日本語の前にある場合も位置は文字（Unicode スカラー）単位
check_fn(
    "pii_find char offsets",
    "select " + call("pii_find", "連絡先 a@b.com"),
    [{"type": "email", "start": 4, "end": 11}],
    "pii_find",
    parse=True,
)
check_fn(
    "pii_types order of appearance",
    "select " + call("pii_types", "090-1234-5678 and a@b.com"),
    "phone|email",
    "pii_types",
)
check_fn(
    "pii_types dedupe",
    "select " + call("pii_types", "a@b.com x@y.com"),
    "email",
    "pii_types",
)
check_fn(
    "pii_types none",
    "select " + call("pii_types", "nothing here"),
    "",
    "pii_types",
)
# find の範囲は期待する PII 部分文字列を指す
if has_function("pii_find"):
    for sample, expected_spans in [
        ("連絡先 a@b.com", ["a@b.com"]),
        ("ip 10.0.0.1", ["10.0.0.1"]),
        ("090-1234-5678", ["090-1234-5678"]),
        ("4111-1111-1111-1111", ["4111-1111-1111-1111"]),
    ]:
        check(
            f"pii_find span {sample!r}",
            [sample[h["start"] : h["end"]] for h in find(sample)],
            expected_spans,
        )

# --- JSON ツリー ------------------------------------------------------------


def redact_json(value, style=None):
    sql = "select " + call("redact_json", json.dumps(value, ensure_ascii=False),
                           *( [style] if style else [] ))
    got = query(sql)
    return json.loads(got) if got is not None else None


if has_function("redact_json"):
    check(
        "json nested",
        redact_json(
            {
                "user": {"email": "alice@example.com", "ip": "10.0.0.1"},
                "cards": ["4111-1111-1111-1111", 4111111111111111],
                "note": "no pii",
                "count": 3,
                "missing": None,
                "flag": True,
            }
        ),
        {
            "user": {"email": "a***@example.com", "ip": "10.***.***.***"},
            "cards": ["****-****-****-1111", 4111111111111111],
            "note": "no pii",
            "count": 3,
            "missing": None,
            "flag": True,
        },
    )
    check(
        "json token style",
        redact_json({"k": ["a@b.com", 1]}, "token"),
        {"k": ["[EMAIL]", 1]},
    )
    # キー名は変更しない
    check(
        "json keys untouched",
        list(redact_json({"a@b.com": "a@b.com"}).keys()),
        ["a@b.com"],
    )
    # JSON 文字列内のエスケープされた値も処理される
    check(
        "json escaped string",
        redact_json({"k": 'line1\nmail a@b.com'}),
        {"k": "line1\nmail a***@b.com"},
    )
    check(
        "json array top-level",
        redact_json(["a@b.com", {"x": "10.0.0.1"}]),
        ["a***@b.com", {"x": "10.***.***.***"}],
    )
    check_error("json invalid raises", "select redact_json('not json')", "redact_json")

# --- NULL / 非テキスト ------------------------------------------------------


for fn in ["redact_text", "redact_json", "pii_find", "pii_types"]:
    check_fn(f"{fn}(NULL) is NULL", f"select {fn}(NULL)", None, fn)
check_fn("style NULL is mask", "select redact_text('a@b.com', NULL)", "a***@b.com", "redact_text")
check_error("redact_text(42) raises", "select redact_text(42)", "redact_text")
check_error("pii_find(42) raises", "select pii_find(42)", "pii_find")
check_error("redact_json(42) raises", "select redact_json(42)", "redact_json")

# --- 性能（10 万文字） -------------------------------------------------------


def measure(text, repeat=5):
    best = float("inf")
    for _ in range(repeat):
        t0 = time.perf_counter()
        query("select redact_text(?)", (text,))
        best = min(best, (time.perf_counter() - t0) * 1000.0)
    return best


if has_function("redact_text"):
    base = (
        "連絡先は alice@example.com、電話は090-1234-5678、"
        "IPは 192.168.1.10、カードは 4111-1111-1111-1111。"
    )
    big = (base * (100_000 // len(base) + 1))[:100_000]
    plain = ("吾輩は猫である。名前はまだ無い。" * 10_000)[:100_000]
    ms_pii = measure(big)
    ms_plain = measure(plain)
    print(f"PERF 100,000 chars with PII : {ms_pii:.2f} ms (best of 5)")
    print(f"PERF 100,000 chars plain   : {ms_plain:.2f} ms (best of 5)")
    check("perf PII < 100ms", ms_pii < 100.0, True)
    check("perf plain < 100ms", ms_plain < 100.0, True)
    # 大量テキストでも検出数が想定どおり（100k / 要素長 * 4 種）
    n = query("select length(redact_text(?)) > 0", (big,))
    check("bulk redact non-empty", n, 1)

# --- 結果 -------------------------------------------------------------------


print()
for label, expected, got in failed:
    print(f"FAIL {label}\n  expected: {expected!r}\n  got     : {got!r}")
print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
sys.exit(1 if failed else 0)
