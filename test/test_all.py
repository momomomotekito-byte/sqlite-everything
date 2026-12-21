"""Integration tests for sqlite-everything.

Loads the built DLL into an in-memory SQLite database and exercises every
registered function and aggregate.

Usage:
  python test/test_all.py [path-to-sqlite_everything.dll]
"""
import datetime as _dt
import math
import os
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "debug", "sqlite_everything.dll"
)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
failed = []


def check(sql, expected, label=None):
    global passed
    got = con.execute(sql).fetchone()[0]
    ok = got == expected if not isinstance(expected, float) else (
        got is not None and abs(got - expected) < 1e-6
    )
    label = label or sql
    if ok:
        passed += 1
    else:
        failed.append((label, expected, got))


# --- meta -------------------------------------------------------------------
check("select sx_version()", con.execute("select sx_version()").fetchone()[0])
check("select instr(sx_help(), 'AGGREGATE') > 0", 1)

# --- text -------------------------------------------------------------------
check("select slugify('Hello, World!')", "hello-world")
check("select normalize_ws('  a\tb\n c  ')", "a b c")
check("select title_case('hello world')", "Hello World")
check("select camel_case('hello world-test')", "helloWorldTest")
check("select snake_case('Hello World-test')", "hello_world_test")
check("select word_count('a b  c')", 3)
check("select reverse('abc')", "cba")
check("select truncate('abcdef', 3)", "abc")
check("select strip_html('<b>hi</b> <i>x</i>')", "hi x")
check("select split_part('a,b,c', ',', 2)", "b")
check("select split_part('a,b,c', ',', -1)", "c")
check("select repeat('ab', 3)", "ababab")
check("select pad_left('7', 3, '0')", "007")
check("select pad_right('7', 3, '0')", "700")
check("select levenshtein('kitten', 'sitting')", 3)
check("select round(jaro('martha', 'marhta'), 4)", 0.9444)
check("select similarity('abc', 'abc')", 1.0)
check("select soundex('Robert')", "R163")

# --- regex ------------------------------------------------------------------
check("select regex_match('abc123', '\\d+')", 1)
check("select regex_extract('abc123', '(\\d+)')", "123")
check("select regex_replace('a1b2', '\\d', '#')", "a#b#")
check("select 'abc' regexp '^a'", 1)

# --- crypto -----------------------------------------------------------------
check("select sha256('abc')",
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
check("select length(blake3('abc'))", 64)
check("select length(hmac_sha256('key', 'msg'))", 64)
check("select hex_encode('hi')", "6869")
check("select hex_decode('6869')", "hi")
check("select base64_encode('hi')", "aGk=")
check("select base64_decode('aGk=')", "hi")
check("select url_encode('a b/c')", "a%20b%2Fc")
check("select url_decode('a%20b')", "a b")
check("select html_escape('<a&b>')", "&lt;a&amp;b&gt;")

# --- time -------------------------------------------------------------------
check("select abs(now_unix() - strftime('%s','now')) < 60", 1)
check("select time_bucket(3600, 1700000123)", 1699999200)
_epoch = 1700000123
_dt_utc = _dt.datetime.fromtimestamp(_epoch, _dt.timezone.utc)
check(f"select date_trunc('day', {_epoch})", int(_dt_utc.replace(hour=0, minute=0, second=0).timestamp()))
check("select parse_time('2023-11-14 22:15:23')", _epoch)
check("select format_time(1700000123, '%Y-%m-%d')", "2023-11-14")
check(f"select day_of_week({_epoch})", _dt_utc.isoweekday())
check(f"select is_weekend({_epoch})", 0)
check("select to_seconds(1500)", 1)
check("select to_millis(2)", 2000)
check("select duration_parse('1h30m')", 5400)
check("select duration_format(5400)", "1h30m")

# --- math -------------------------------------------------------------------
check("select dec_add('0.1', '0.2', 2)", "0.30")
check("select dec_sub('1.00', '0.30', 2)", "0.70")
check("select dec_mul('1.5', '2.0', 2)", "3.00")
check("select dec_div('1', '3', 4)", "0.3333")
check("select dec_round(1.2345, 2)", "1.23")
check("select pct(1, 4)", 25.0)
check("select clamp(5, 0, 3)", 3)
check("select gcd(12, 18)", 6)
check("select lcm(4, 6)", 12)
check("select is_prime(97)", 1)
check("select factorial(5)", 120)
check("select fib(10)", 55)

# --- geo --------------------------------------------------------------------
check("select round(haversine(0,0,0,1))", round(6371000 * math.pi / 180))
check("select round(bearing(0,0,0,1))", 90)
check("select substr(geohash(35.68, 139.76, 6), 1, 2)", "xn")

# --- ids --------------------------------------------------------------------
check("select length(uuid4())", 36)
check("select substr(uuid4(), 15, 1)", "4")
check("select substr(uuid7(), 15, 1)", "7")
check("select length(ulid())", 26)
check("select length(nanoid(10))", 10)

# --- json -------------------------------------------------------------------
check("select json_get('{\"a\":{\"b\":[1,2]}}', 'a.b.1')", "2")
check("select json_has('{\"a\":{\"b\":[1,2]}}', 'a.b.0')", 1)
check("select json_type_of('{\"a\":1}', 'a')", "number")
check("select instr(json_format('{\"a\":1}'), char(10)) > 0", 1)

# --- path -------------------------------------------------------------------
check("select path_ext('a/b.txt')", "txt")
check("select path_stem('a/b.txt')", "b")
check("select path_filename('a/b.txt')", "b.txt")
check("select path_dir('a/b.txt')", "a")
check("select path_join('a', 'b')", os.path.join("a", "b"))

# --- validate ---------------------------------------------------------------
check("select is_email('a@b.co')", 1)
check("select is_url('https://x.y')", 1)
check("select is_ip('127.0.0.1')", 1)
check("select is_hex('deadBEEF')", 1)
check("select is_uuid('123e4567-e89b-12d3-a456-426614174000')", 1)
check("select luhn('4111111111111111')", 1)

# --- aggregates -------------------------------------------------------------
con.execute("create table t(x real)")
con.executemany("insert into t values (?)", [(1,), (2,), (3,), (4,), (10,)])
check("select median(x) from t", 3.0)
check("select percentile(x, 50) from t", 3.0)
check("select round(stddev(x), 4) from t", round(math.sqrt(12.5), 4))
check("select variance(x) from t", 12.5)
con.execute("create table u(x text)")
con.executemany("insert into u values (?)", [("a",), ("b",), ("b",), ("c",)])
check("select mode(x) from u", "b")
con.execute("create table p(x int)")
con.executemany("insert into p values (?)", [(2,), (3,), (4,)])
check("select product(x) from p", 24)

print(f"passed: {passed}, failed: {len(failed)}")
for label, exp, got in failed:
    print(f"FAIL  {label}\n   expected: {exp!r}\n   got:      {got!r}")
sys.exit(1 if failed else 0)
