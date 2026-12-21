"""sqlite-everything の拡張マイクロベンチマーク。

tools/bench.py と同じ方法で拡張を読み込み、JSON・テンプレート・SQL整形・
Markdown・cron・semver・エンコード・HMAC/PBKDF2・圧縮・ベクトル・集約関数まで、
より広い関数群の ops/sec を測る。

使い方:
    python tools/bench_deep.py [path-to-extension] [--n N] [--only PATTERN] [--list]

path-to-extension を省略すると CARGO_TARGET_DIR/release/sqlite_everything.dll
(Windows) を使う。CARGO_TARGET_DIR が無ければ target/release。
このビルドに関数が含まれていない場合は skip として表示し、エラーにしない。
--n N で全ケースの反復回数を上書きできる。
"""
import base64
import binascii
import os
import sqlite3
import sys
import time
import zlib
from collections import namedtuple

DEFAULT_N = 3000
PBKDF2_N = 20
PBKDF2_ITERATIONS = 1000
AGG_ROWS = 1000

TEXT = "The quick brown fox jumps over the lazy dog 0123456789 " * 4

JSON_DOC = (
    '{"items":[{"name":"alpha","tags":["x","y"]},{"name":"beta","tags":[]}],'
    '"meta":{"count":2,"nested":{"a":1,"b":[true,false,null]}},"s":"text value"}'
)
TEMPLATE = "Hello {{user.name}}, you have {{count}} items in {{cart}}."
TEMPLATE_VARS = '{"user":{"name":"world"},"count":3,"cart":"basket"}'
SQL_TEXT = (
    "select a.id, b.name, count(*) as n from accounts a "
    "join balances b on b.account_id = a.id "
    "where a.active = 1 and b.amount > 100 group by a.id, b.name "
    "order by n desc limit 10"
)
MARKDOWN = (
    "# Title\n\nSome **bold** and _italic_ text with [a link](https://example.com).\n\n"
    "- one\n- two\n\n```sql\nselect 1;\n```\n"
)
CSV_LINE = '42,"hello, world",2026-01-02,true'
HMAC_KEY = "secret-key"

B64 = base64.b64encode(TEXT.encode()).decode()
HEX = binascii.hexlify(TEXT.encode()).decode()
ZLIB = zlib.compress(TEXT.encode())

Case = namedtuple("Case", "name fn sql args n")


def case(name, fn, sql, args=(), n=None):
    return Case(name, fn, sql, args, n)


CASES = [
    case("json_get", "json_get", "select json_get(?, 'items.0.name')", (JSON_DOC,)),
    case("json_keys", "json_keys", "select json_keys(?)", (JSON_DOC,)),
    case("json_flatten", "json_flatten", "select json_flatten(?)", (JSON_DOC,)),
    case("template", "template", "select template(?, ?)", (TEMPLATE, TEMPLATE_VARS)),
    case("sql_indent", "sql_indent", "select sql_indent(?)", (SQL_TEXT,)),
    case("md_to_text", "md_to_text", "select md_to_text(?)", (MARKDOWN,)),
    case("cron_next", "cron_next", "select cron_next('*/5 * * * *', ?)", (1700000123,)),
    case("semver_satisfies", "semver_satisfies", "select semver_satisfies(?, ?)", ("1.4.2", "^1.2.0")),
    case("base64_encode", "base64_encode", "select base64_encode(?)", (TEXT,)),
    case("base64_decode", "base64_decode", "select base64_decode(?)", (B64,)),
    case("hex_encode", "hex_encode", "select hex_encode(?)", (TEXT,)),
    case("hex_decode", "hex_decode", "select hex_decode(?)", (HEX,)),
    case("url_join", "url_join", "select url_join(?, ?)", ("https://example.com/a/b/c", "../d?q=1")),
    case("path_normalize", "path_normalize", "select path_normalize(?)", ("a/./b/../c//d.txt",)),
    case("csv_parse_line", "csv_parse_line", "select csv_parse_line(?)", (CSV_LINE,)),
    case("hmac_sha256", "hmac_sha256", "select hmac_sha256(?, ?)", (HMAC_KEY, TEXT)),
    case("hmac_sha512", "hmac_sha512", "select hmac_sha512(?, ?)", (HMAC_KEY, TEXT)),
    case(
        "pbkdf2_sha256",
        "pbkdf2_sha256",
        "select pbkdf2_sha256('password', 'salt', ?)",
        (PBKDF2_ITERATIONS,),
        PBKDF2_N,
    ),
    case("zlib_compress", "zlib_compress", "select zlib_compress(?)", (TEXT,)),
    case("zlib_decompress", "zlib_decompress", "select zlib_decompress(?)", (ZLIB,)),
    case("vec_cosine", "vec_cosine", "select vec_cosine(?, ?)", ("1,2,3,4,5,6,7,8", "8,7,6,5,4,3,2,1")),
    case("median", "median", "select median(x) from bench_rows"),
    case("percentile", "percentile", "select percentile(x, ?) from bench_rows", (95.0,)),
]


def default_lib():
    """argv 省略時の拡張パス。bench.py と同じく CARGO_TARGET_DIR を尊重する。"""
    if os.name == "nt":
        name = "sqlite_everything.dll"
    elif sys.platform == "darwin":
        name = "libsqlite_everything.dylib"
    else:
        name = "libsqlite_everything.so"
    return os.path.join(os.environ.get("CARGO_TARGET_DIR", "target"), "release", name)


def parse_args(argv):
    """戻り値: (lib, n 上書き, only フィルタ, 一覧モード)。"""
    lib = None
    n = None
    only = None
    list_only = False
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg in ("-h", "--help"):
            print(__doc__)
            raise SystemExit(0)
        if arg == "--list":
            list_only = True
        elif arg == "--n" or arg.startswith("--n="):
            if arg == "--n":
                i += 1
                if i >= len(argv):
                    raise SystemExit("--n には値が必要です")
                n = int(argv[i])
            else:
                n = int(arg.split("=", 1)[1])
        elif arg == "--only" or arg.startswith("--only="):
            if arg == "--only":
                i += 1
                if i >= len(argv):
                    raise SystemExit("--only には値が必要です")
                only = argv[i]
            else:
                only = arg.split("=", 1)[1]
        elif lib is None and not arg.startswith("-"):
            lib = arg
        else:
            raise SystemExit(f"不明な引数: {arg} (--help を参照)")
        i += 1
    return lib, n, only, list_only


def available_names(con):
    """登録済み関数名の集合。pragma が使えない古い SQLite では None。"""
    try:
        return {row[0] for row in con.execute("select distinct name from pragma_function_list")}
    except sqlite3.Error:
        return None


def setup_data(con):
    """集約関数を測るための 1000 行テーブル。"""
    con.execute("create table bench_rows(x real)")
    con.executemany(
        "insert into bench_rows(x) values (?)",
        [((i * 7919) % AGG_ROWS + (i % 7) * 0.125,) for i in range(AGG_ROWS)],
    )


def main(argv):
    lib, n_override, only, list_only = parse_args(argv)
    if list_only:
        for c in CASES:
            print(c.name)
        return 0
    lib = lib or default_lib()

    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(lib)
    con.enable_load_extension(False)
    setup_data(con)
    available = available_names(con)

    total = ran = skipped = errors = 0
    print(f"{'function':<24} {'ops/sec':>12}")
    for c in CASES:
        if only and only.lower() not in c.name.lower():
            continue
        total += 1
        if available is not None and c.fn not in available:
            skipped += 1
            print(f"{c.name:<24} {'skip':>12}")
            continue
        n = n_override if n_override is not None else (c.n or DEFAULT_N)
        cur = con.cursor()
        try:
            cur.execute(c.sql, c.args).fetchone()  # ウォームアップ
            t0 = time.perf_counter()
            for _ in range(n):
                cur.execute(c.sql, c.args).fetchone()
            dt = time.perf_counter() - t0
        except Exception as exc:  # noqa: BLE001 - 1 ケースの失敗で全体を止めない
            errors += 1
            msg = " ".join(str(exc).split())
            print(f"{c.name:<24} error: {msg}")
            continue
        ran += 1
        rate = n / dt if dt > 0 else float("inf")
        print(f"{c.name:<24} {rate:12,.0f}")

    print()
    print(f"total {total} cases: {ran} ran, {skipped} skipped, {errors} errors")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
