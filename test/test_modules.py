"""Integration checks for the modular functions added by subagents.

Usage:
  python test/test_modules.py <path-to-sqlite_everything.dll>
"""
import io
import os
import sqlite3
import struct
import sys
import tempfile
import threading
import zipfile
import zlib

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join("target", "debug", "sqlite_everything.dll")
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
failed = []


def check(sql, expected):
    global passed
    got = con.execute(sql).fetchone()[0]
    ok = got == expected if not isinstance(expected, float) else (
        got is not None and abs(got - expected) < 1e-6
    )
    if ok:
        passed += 1
    else:
        failed.append((sql, expected, got))


# hash_extra (cross-checked against Python's zlib / known FNV vectors)
check("select crc32('123456789')", zlib.crc32(b"123456789"))
check("select adler32('Wikipedia')", zlib.adler32(b"Wikipedia"))
check("select fnv1a_32('a')", 0xE40C292C)
_fnv64 = 0xAF63DC4C8601EC8C
if _fnv64 > 2**63 - 1:
    _fnv64 -= 2**64
check("select fnv1a_64('a')", _fnv64)
check("select djb2('a')", (5381 * 33 + ord("a")) & 0xFFFFFFFF)
check("select checksum_xor('ab')", ord("a") ^ ord("b"))

# roman
check("select to_roman(1994)", "MCMXCIV")
check("select from_roman('MCMXCIV')", 1994)
check("select is_roman('IIII')", 0)
check("select roman_add('IV', 'VI')", "X")
check("select roman_sub('X', 'IV')", "VI")

# unicode
check("select char_count('héllo')", 5)
check("select byte_len('héllo')", 6)
check("select codepoint('A')", 65)
check("select from_codepoint(66)", "B")
check("select to_codepoints('AB')", "65 66")
check("select is_ascii_text('héllo')", 0)
check("select char_at('abc', -1)", "c")

# ipnet
check("select ip_to_int('1.2.3.4')", 16909060)
check("select int_to_ip(16909060)", "1.2.3.4")
check("select cidr_contains('10.0.0.0/8', '10.1.2.3')", 1)
check("select cidr_contains('10.0.0.0/8', '11.1.2.3')", 0)
check("select cidr_network('10.1.2.3/8')", "10.0.0.0/8")
check("select ip_is_private('192.168.1.1')", 1)
check("select ip_version('::1')", 6)

# stats_scalar
check("select list_mean('1,2,3')", 2.0)
check("select list_quantile('0,10', 50)", 5.0)
check("select list_rms('3,4')", 3.5355339059327378)
check("select zscore(5, 4, 2)", 0.5)
check("select normalize_minmax(5, 0, 10)", 0.5)

# color
check("select hex_to_rgb('#ff0000')", "255,0,0")
check("select rgb_to_hex(255, 0, 0)", "#ff0000")
check("select contrast_ratio('#000000', '#ffffff')", 21.0)

# csv_text
check('select csv_field(\'a,"b,c",d\', 1)', "b,c")
check("select csv_escape('a,b')", '"a,b"')

# english
check("select ordinal(1)", "1st")
check("select ordinal(22)", "22nd")
check("select number_to_words(123)", "one hundred twenty-three")

# markdown_text
check("select md_to_text('# Hi **x**')", "Hi x")

# math_extra
check("select modpow(2, 10, 1000)", 24)
check("select to_base(255, 16)", "ff")
check("select digital_root(999)", 9)

# random_extra (deterministic)
check("select rand_int('seed', 5, 5)", 5)
check("select rand_int('s', 0, 1000) = rand_int('s', 0, 1000)", 1)

# string_metrics
check("select round(jaccard_tokens('a b', 'b c'), 4)", 0.3333)

# timezone
check("select offset_parse('+09:00')", 540)
check("select date_in_offset(1700000000, 540)", "2023-11-15")

# xml_text
check("select xml_escape('<a>')", "&lt;a&gt;")
check("select xml_tag_text('<a>hi</a>', 'a')", "hi")

# date_business
check("select is_business_day(1700000000)", 1)
check("select easter_date(2024)", "2024-03-31")
check("select iso_week(1700000000)", "2023-W46")

# money_fmt
check("select money_symbol('JPY')", "¥")
check("select money_fmt(1234.56, 'USD')", "$1,234.56")
check("select money_split(10.0, 3)", "3.34|3.33|3.33")

# text_extra
check("select squish('  a   b  ')", "a b")
check("select quote_text('a\"b')", '"a\\"b"')
check("select ellipsis('abcdef', 3)", "abc…")

# array_extra
check("select list_len('a,b,c')", 3)
check("select list_get('a,b,c', -1)", "c")
check("select list_unique('a,b,a')", "a,b")
check("select list_slice('a,b,c,d', 1, 3)", "b,c")
check("select list_flatten('1,2;3,4', ',', ';')", "1,2,3,4")

# cron
check("select cron_valid('*/15 9-17 * * 1-5')", 1)
check("select cron_matches('0 0 * * *', 1704067200)", 1)
check("select cron_next('0 0 * * *', 1704067200)", 1704153600)

# semver
check("select semver_major('1.2.3')", 1)
check("select semver_compare('1.2.3', '1.10.0')", -1)
check("select semver_satisfies('1.5.0', '^1.2.0')", 1)
check("select semver_satisfies('2.0.0', '^1.2.0')", 0)

# diff
check("select common_prefix('abcx', 'abcy')", "abc")
check("select common_suffix('xabc', 'yabc')", "abc")
check("select similarity_ratio('a\nb', 'a\nc')", 0.5)

# template
check("select template('hi {{name}}', '{\"name\":\"bob\"}')", "hi bob")
check("select template_missing('{{a}} {{b}}', '{\"a\":1}')", "b")

# parse_extra
check("select json_get(parse_kv('a=1;b=2'), 'a')", "1")
check("select parse_bytes('10MB')", 10000000)
check("select parse_size_human(1572864)", "1.5 MB")
check("select parse_bool('yes')", 1)

# yaml_json
check("select json_get(yaml_to_json('a: 1'), 'a')", "1")
check("select ini_get('[a]' || char(10) || 'x=1', 'a', 'x')", "1")

# json_extra
check("select json_keys('{\"a\":1,\"b\":2}')", "a|b")
check("select json_array_len('[1,2,3]')", 3)
check("select json_get(json_set_path('{\"a\":1}', 'b', '2'), 'b')", "2")
check("select json_flatten('{\"a\":{\"b\":1}}')", "a.b=1")

# sql_format
check("select sql_compact('select  a   from b')", "select a from b")
check("select sql_keyword_count('select * from t where x=1')", 3)
check("select sql_ident_quote('a\"b')", '"a""b"')
check("select sql_table_names('select * from users join orders on 1')", "users|orders")
check("select sql_strip_comments('select 1 -- hi')", "select 1")

# net_extra
check("select mac_normalize('aa-bb-cc-dd-ee-ff')", "AA:BB:CC:DD:EE:FF")
check("select url_host('https://example.com/a?x=1')", "example.com")
check("select url_path('https://example.com/a?x=1')", "/a")
check("select url_origin('https://example.com/a')", "https://example.com")
check("select url_join('https://a.com/b/c', '../d')", "https://a.com/d")

# collations
check("select group_concat(x, ',') from (select x from (select 'file10' as x union all select 'file2' union all select 'file1') order by x collate \"NATURAL\")", "file1,file2,file10")

# table-valued functions
check("select group_concat(value, ',') from split('a,b,c', ',')", "a,b,c")
check("select group_concat(value, ',') from lines('one' || char(10) || 'two')", "one,two")
check("select group_concat(value, ',') from chars('abc')", "a,b,c")
check("select group_concat(match, ',') from regex_matches('\\d+', 'a12b345')", "12,345")

# csv virtual table
check("select group_concat(value, ',') from csv_each('a,b' || char(10) || '1,2')", "a,b,1,2")
check("select group_concat(value, ',') from csv_each('\"x,y\",z')", "x,y,z")
# LIMIT is pushed into the parser (consumed), so these also pin the row set.
check("select count(*) from csv_each('a,b,c')", 3)
check("select count(*) from (select * from csv_each('a,b,c') limit 2)", 2)
check("select count(*) from (select * from csv_each('a,b,c') limit 0)", 0)
check(
    "select group_concat(value) from (select value from csv_each('a,b,c') limit 2)",
    "a,b",
)
check("select value from csv_each('\"x,y\",z') limit 1", "x,y")

# csv_file: column names escape the `|` separator (and `\` itself)
with tempfile.NamedTemporaryFile("w", suffix=".csv", delete=False, encoding="utf-8") as _f:
    _f.write("a|b,c\\d,plain\n1,2,3\n")
    _csv_name = _f.name
check(
    f"select csv_file_column_names('{_csv_name.replace(chr(39), chr(39) * 2)}')",
    "a\\|b|c\\\\d|plain",
)
os.remove(_csv_name)

# csv_file: rowid equality starts at that row and stops after it
with tempfile.NamedTemporaryFile("w", suffix=".csv", delete=False, encoding="utf-8") as _f2:
    _f2.write("a,b\n1,2\n3,4\n5,6\n")
    _csv2 = _f2.name
con.execute(f"create virtual table cf2 using csv_file('{_csv2}')")
check("select a from cf2 where rowid = 2", "3")
check("select count(*) from cf2 where rowid = 99", 0)
check("select count(*) from cf2 where rowid = 0", 0)
check("select count(*) from cf2", 3)
os.remove(_csv2)

# compress
check("select zlib_decompress(zlib_compress('hello hello hello'))", "hello hello hello")
check("select gzip_decompress(gzip_compress('abc'))", "abc")
check("select deflate_decompress(deflate_compress('abc'))", "abc")
check("select zlib_decompress('not zlib') is null", 1)

# vector
check("select vec_dim('1,2,3')", 3)
check("select vec_dot('1,2', '3,4')", 11.0)
check("select vec_l2('0,0', '3,4')", 5.0)
check("select vec_cosine('1,0', '1,0')", 1.0)
check("select vec_normalize('3,4')", "0.600000,0.800000")

# crypto_more
check("select md5('abc')", "900150983cd24fb0d6963f7d28e17f72")
check("select sha1('abc')", "a9993e364706816aba3e25717850c26c9cd0d89d")
check("select sha3_256('abc')", "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532")
check("select keccak256('abc')", "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45")

# sha_ni (hardware SHA-256 with fallback)
check("select sha256_hw('abc')", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
check("select sha1_hw('abc')", "a9993e364706816aba3e25717850c26c9cd0d89d")

# batch API (bulk processing: one SQL call handles N values)
check("select batch_apply('slugify', 'a b|c d')", "a-b|c-d")
check("select batch_count('upper', 'x|y|z')", 3)
check("select batch_map_json('lower', '[\"A\",\"B\"]')", "[\"a\",\"b\"]")
check("select batch_sort_by('slugify', 'b a|c b|a c')", "a c|b a|c b")
check("select instr(batch_supported(), 'slugify') > 0", 1)

# HNSW index virtual table
con.execute("create virtual table hi using hnsw_index")
con.execute("insert into hi(vec_id, embedding) values (1, x'0000803f00000040')")
con.execute("insert into hi(vec_id, embedding) values (2, x'0000004000004040')")
con.execute("insert into hi(vec_id, embedding) values (3, x'0000404000008040')")
check("select count(*) from hi", 3)
check("select dim from hi where vec_id = 1", 2)
# Node's better-sqlite3 binds every number as REAL: vtab ids must accept it.
con.execute("insert into hi(vec_id, embedding) values (7.0, x'0000803f00000040')")
check("select count(*) from hi where vec_id = 7", 1)
con.execute("delete from hi where rowid = 7.0")
check("select count(*) from hi where vec_id = 7", 0)

# Autocommit inserts: each statement is its own transaction, so the virtual
# table's xSync runs per row. Regression guard for a RefCell double borrow in
# the deferred edge flush (found outside this suite).
con.commit()
con.isolation_level = None
for _i in range(4, 7):
    con.execute(f"insert into hi(vec_id, embedding) values ({_i}, x'0000803f00000040')")
check("select count(*) from hi", 6)
check("select dim from hi where vec_id = 6", 2)
con.isolation_level = ""
# Edges must actually reach the shadow table (once missing: the deferred
# flush took the dirty set twice and wrote nothing).
check("select min(count(*), 1) from hi_edges", 1)
# A second hnsw_index table in the same database must not share storage with
# the first one (shadow tables are prefixed with the virtual table name).
con.execute("create virtual table hi2 using hnsw_index")
con.execute("insert into hi2(vec_id, embedding) values (1, x'0000004000004040')")
check("select count(*) from hi2", 1)
check("select count(*) from hi", 6)
check("select dim from hi2 where vec_id = 1", 2)

# hnsw_index point / range lookups (vec_id equality -> PLAN_SEEK, ranges ->
# PLAN_RANGE: > >= < <= and BETWEEN as two constraints), all served by an
# index scan. hi holds vec_id 1..6 and hi2 holds vec_id 1.
check("select count(*) from hi where vec_id = 3", 1)
check("select count(*) from hi where vec_id between 2 and 4", 3)
check("select count(*) from hi where vec_id > 4", 2)
check("select count(*) from hi where vec_id >= 6", 1)
check("select count(*) from hi where vec_id < 2", 1)
check("select count(*) from hi where vec_id <= 0", 0)
check("select count(*) from hi where vec_id between 10 and 20", 0)
check("select group_concat(vec_id) from (select vec_id from hi where vec_id between 2 and 4 order by vec_id)", "2,3,4")
check("select count(*) from hi where vec_id = 999", 0)
# Range delete removes rows from both the vtab and its shadow node table.
# Kept last within this section: afterwards hi has 4 rows.
con.execute("delete from hi where vec_id between 5 and 6")
check("select count(*) from hi", 4)
check("select count(*) from hi_nodes where vec_id >= 5", 0)
# IN with a duplicate value must not duplicate rows.
check("select count(*) from hi where vec_id in (1, 1)", 1)
# Delete then re-insert the same id in one transaction: the old reverse links
# must be pruned instead of silently re-attaching to the new node (audit F12).
con.commit()
con.execute("begin")
con.execute("delete from hi where vec_id = 4")
con.execute("insert into hi(vec_id, embedding) values (4, x'0000803f00000040')")
con.execute("commit")
check("select count(*) from hi where vec_id = 4", 1)
check("select count(*) from hi", 4)
# Same-id update must keep the row (audit F3).
con.execute("update hi set embedding = x'0000004000004040' where vec_id = 3")
check("select count(*) from hi where vec_id = 3", 1)
check("select dim from hi where vec_id = 3", 2)
# F14: an explicit NULL embedding is a type error, not a silent row delete.
try:
    con.execute("update hi set embedding = NULL where vec_id = 3")
except sqlite3.OperationalError:
    passed += 1
else:
    failed.append(("update NULL embedding must fail", "error", "no error"))
check("select count(*) from hi where vec_id = 3", 1)
# F15: hnsw_ef_search is connection-scoped, so another thread on the same
# connection sees the value (it used to be thread-local).
_c2 = sqlite3.connect(":memory:", check_same_thread=False)
_c2.enable_load_extension(True)
_c2.load_extension(DLL)
_c2.enable_load_extension(False)
_c2.execute("select hnsw_ef_search(16)")
_seen = []
_t = threading.Thread(
    target=lambda: _seen.append(_c2.execute("select hnsw_ef_search(NULL)").fetchone()[0])
)
_t.start()
_t.join()
_c2.close()
if _seen == [16]:
    passed += 1
else:
    failed.append(("hnsw_ef_search across threads", [16], _seen))

# F5: a commit on another connection must invalidate this connection's cached
# graph, otherwise KNN keeps answering from the stale copy.
_vec = struct.pack("<2f", 1.0, 2.0)
with tempfile.TemporaryDirectory() as _td:
    _path = os.path.join(_td, "two_connections.db")
    _a = sqlite3.connect(_path)
    _a.enable_load_extension(True)
    _a.load_extension(DLL)
    _a.enable_load_extension(False)
    _a.execute("create virtual table h using hnsw_index")
    _a.execute("insert into h(vec_id, embedding) values (1, ?)", (_vec,))
    _a.commit()
    _knn = "select count(*) from (select vec_id from h where embedding match ?)"
    first = _a.execute(_knn, (_vec,)).fetchone()[0]  # fills the cache
    _b = sqlite3.connect(_path)
    _b.enable_load_extension(True)
    _b.load_extension(DLL)
    _b.enable_load_extension(False)
    _b.execute("insert into h(vec_id, embedding) values (2, ?)", (_vec,))
    _b.commit()
    after = _a.execute(_knn, (_vec,)).fetchone()[0]
    _b.close()
    _a.close()
    if first == 1 and after == 2:
        passed += 1
    else:
        failed.append(("two-connection cache invalidation", [1, 2], [first, after]))

# A descending full scan pins both key bounds, so a self-insert of smaller ids
# terminates after one pass instead of walking down forever.
con.execute("create virtual table hz using hnsw_index")
con.commit()
con.execute("begin")
con.executemany(
    "insert into hz(vec_id, embedding) values (?, ?)", [(_i, _vec) for _i in range(300)]
)
con.execute("commit")
con.execute(
    "insert into hz(vec_id, embedding) select vec_id - 1000, embedding from hz order by vec_id desc"
)
check("select count(*) from hz", 600)
check("select min(vec_id) from hz_nodes", -1000)

# ANN registry (handle-based, no BLOB copy per call)
_h = con.execute("select ann_open('a:0,0;b:10,10;c:1,1', 2)").fetchone()[0]
check("select ann_handle_valid(?)".replace("?", str(_h)), 1)
check(f"select substr(ann_query_handle({_h}, '0,0', 1), 1, 2)", "a:")
check(f"select ann_close({_h})", 1)
check(f"select ann_handle_valid({_h})", 0)

# bitmap index
check("select bitmap_to_list(bitmap_from_list('1,5,9'))", "1|5|9")
check("select bitmap_popcount(bitmap_from_range(0, 10))", 10)
check("select bitmap_rank(bitmap_from_list('1,5,9'), 5)", 2)
check("select bitmap_select(bitmap_from_list('1,5,9'), 1)", 5)
check("select bitmap_contains(bitmap_from_list('1,5,9'), 5)", 1)
check("select bitmap_next_set(bitmap_from_list('1,5,9'), 1)", 5)
check("select bitmap_to_list(bitmap_and(bitmap_from_list('1,5,9'), bitmap_from_list('5,9,20')))", "5|9")
check("select bitmap_to_list(bitmap_or(bitmap_from_list('1,5'), bitmap_from_list('5,9')))", "1|5|9")
check("select bitmap_to_list(bitmap_xor(bitmap_from_list('1,5'), bitmap_from_list('5,9')))", "1|9")
check("select bitmap_to_list(bitmap_andnot(bitmap_from_list('1,5,9'), bitmap_from_list('5')))", "1|9")

# container boundaries: array, bitmap, run and multi-container rank/select
check("select bitmap_to_list(bitmap_from_list('0,65536,131072'))", "0|65536|131072")
check("select bitmap_popcount(bitmap_from_list('0,65536,131072'))", 3)
check("select bitmap_rank(bitmap_from_list('0,65536,131072'), 65536)", 2)
check("select bitmap_select(bitmap_from_list('0,65536,131072'), 2)", 131072)
check("select bitmap_contains(bitmap_from_list('0,65536,131072'), 65536)", 1)
check("select bitmap_next_set(bitmap_from_list('0,65536,131072'), 0)", 65536)
check("select bitmap_popcount(bitmap_from_range(10, 20))", 10)
check("select bitmap_to_list(bitmap_from_range(10, 12))", "10|11")
check("select bitmap_rank(bitmap_from_range(0, 100000), 65535)", 65536)
check("select bitmap_rank(bitmap_from_range(0, 100000), 65536)", 65537)
check("select bitmap_select(bitmap_from_range(0, 100000), 65536)", 65536)
check("select bitmap_popcount(bitmap_and(bitmap_from_range(0, 100000), bitmap_from_range(50000, 150000)))", 50000)
check("select bitmap_popcount(bitmap_or(bitmap_from_range(0, 10), bitmap_from_range(10, 20)))", 20)
check("select bitmap_popcount(bitmap_xor(bitmap_from_range(0, 10), bitmap_from_range(5, 15)))", 10)
check("select bitmap_cardinality_estimate(bitmap_from_range(0, 1000)) > 0", 1)

# quantile sketch (GK)
_q = con.execute("select qsketch_new(0.01)").fetchone()[0]
for _v in (5, 1, 9, 3, 7, 2, 8, 4, 6, 10):
    _q = con.execute("select qsketch_add(?, ?)", (_q, _v)).fetchone()[0]
_qh = "x'" + bytes(_q).hex() + "'"
check(f"select qsketch_count({_qh})", 10)
check(f"select qsketch_error({_qh}) <= 0.011", 1)
_qm = con.execute(f"select qsketch_query({_qh}, 50)").fetchone()[0]
if 4.0 <= _qm <= 7.0:
    passed += 1
else:
    failed.append(("qsketch median in [4,7]", "4..7", _qm))

# window functions
con.execute("create table w(x real)")
con.executemany("insert into w values (?)", [(1,), (2,), (3,)])
check("select max(v) from (select running_sum(x) over (order by x) v from w)", 6.0)
check("select running_avg(x) over (order by x rows between 1 preceding and current row) from w order by x limit 1 offset 1", 1.5)
check("select running_min(x) over (order by x rows between 1 preceding and current row) from w order by x limit 1 offset 1", 1.0)
check("select ewma(x, 0.5) over (order by x rows between 1 preceding and current row) from w order by x limit 1 offset 1", 1.25)

# zip archive
_buf = io.BytesIO()
with zipfile.ZipFile(_buf, "w") as _z:
    _z.writestr("a.txt", "hello")
    _z.writestr("b.txt", "world")
con.execute("create table zz(z blob)")
con.execute("insert into zz values (?)", (_buf.getvalue(),))
check("select zip_count(z) from zz", 2)
check("select zip_read(z, 'a.txt') from zz", "hello")
check("select zip_has(z, 'b.txt') from zz", 1)
check("select zip_list(z) from zz", "a.txt|b.txt")

# csv file virtual table (dynamic schema from the header)
_csvp = os.path.join(os.environ.get("TEMP", "."), "sx_test.csv").replace("\\", "/")
with open(_csvp, "w", encoding="utf-8", newline="") as _f:
    _f.write("name,age\nAlice,30\nBob,25\n")
con.execute(f"create virtual table cv using csv_file('{_csvp}')")
check("select count(*) from cv", 2)
check("select name from cv order by age desc limit 1", "Alice")
check("select age from cv where name = 'Bob'", "25")
os.remove(_csvp)

# vector index virtual table
con.execute("create virtual table vi using vec_index")
con.execute("insert into vi(vec_id, embedding) values (1, x'0000803f00000040')")
con.execute("insert into vi(vec_id, embedding) values (2, x'0000004000004040')")
check("select count(*) from vi", 2)
check("select dim from vi where vec_id = 1", 2)
con.execute("delete from vi where vec_id = 2")
check("select count(*) from vi", 1)

# fts5 cjk bigram tokenizer
con.execute("create virtual table ft using fts5(body, tokenize='cjk_bigram')")
con.execute("insert into ft values ('東京都で開催されるカンファレンス')")
con.execute("insert into ft values ('Hello World conference')")
check("select count(*) from ft where ft match '東京'", 1)
check("select count(*) from ft where ft match '開催'", 1)
check("select count(*) from ft where ft match '大阪'", 0)
check("select count(*) from ft where ft match 'conference'", 1)
con.execute("create virtual table ft2 using fts5(body, tokenize='trigram')")
con.execute("insert into ft2 values ('hello world')")
check("select count(*) from ft2 where ft2 match 'ell'", 1)
con.execute("create virtual table ft3 using fts5(body, tokenize='unicode_nfkc')")
con.execute("insert into ft3 values ('Café Ｈｅｌｌｏ')")
check("select count(*) from ft3 where ft3 match 'cafe'", 1)
check("select count(*) from ft3 where ft3 match 'hello'", 1)

# ieee754
check("select ieee754_bits(1.0)", "3ff0000000000000")
check("select ieee754_from_bits('3ff0000000000000')", 1.0)
check("select ieee754_sign(-2.0)", -1)
check("select ieee754_next(0.0) > 0", 1)

# vector_deep / blob_array / uint64
check("select length(vec_f32_encode('1,2,3'))", 12)
check("select vec_f32_decode(vec_f32_encode('1.5,2.5'))", "1.5,2.5")
check("select blob_len(blob_from_list('1,2,3'))", 3)
check("select blob_to_list(blob_from_list('1,2,3'))", "1,2,3")
check("select uint64_to_hex(uint64_from_hex('ffffffffffffffff'))", "ffffffffffffffff")
check("select uint64_cmp(uint64_from_hex('1'), uint64_from_hex('2'))", -1)

# text_wide
check("select strip_accents_deep('Crème brûlée')", "Creme brulee")
check("select is_rtl('مرحبا')", 1)
check("select zero_width_strip('a' || char(8203) || 'b')", "ab")
check("select normalize_newlines('a' || char(13) || char(10) || 'b')", "a" + chr(10) + "b")
check("select visible_width('日本')", 4)
check("select ansi_len(char(27) || '[31mabc')", 3)

# id_extra
check("select length(ksuid())", 27)
check("select length(objectid(1700000000))", 24)
check("select objectid_timestamp(objectid(1700000000))", 1700000000)
check("select length(tsid())", 13)
check("select snowflake_worker(snowflake(5, 7))", 5)
check("select snowflake_seq(snowflake(5, 7))", 7)

# time_extra
check("select weekday_name(1700000000)", "Tuesday")
check("select month_name(1)", "January")
check("select days_between(0, 86400)", 1)
check("select age_human(0, 60)", "1 minute ago")
check("select quarter_end(1700000000)", 1704067199)
check("select week_number(1700000000)", 46)

# csv_write
check("select csv_write_row('[\"a\",\"b,c\"]')", 'a,"b,c"')
check("select csv_write_rows('[[\"a\",\"b\"],[\"1\",\"2\"]]')", "a,b" + chr(10) + "1,2")
check("select csv_transpose('a,b' || char(10) || '1,2')", "a,1" + chr(10) + "b,2")
check("select csv_select_columns('name,age' || char(10) || 'Alice,30', 'age')", "age" + chr(10) + "30")

# money_i18n
check("select money_compact(1234567)", "1.2M")
check("select currency_decimals('JPY')", 0)
check("select currency_name('USD')", "US Dollar")
check("select money_fmt_locale(1234.56, 'EUR', 'de_DE')", "1.234,56 €")

# holiday
check("select is_holiday(parse_time('2026-01-01'), 'jp')", 1)
check("select holiday_count(2026, 'jp') >= 15", 1)
check("select is_holiday(parse_time('2026-07-04'), 'us')", 1)

# base_extra
check("select base36_decode(base36_encode('hello'))", "hello")
check("select base2_encode('A')", "01000001")
check("select base2_decode('01000001')", "A")
check("select z85_decode(z85_encode('abcd'))", "abcd")

# html_dom
check("select html_title('<html><title>Hi</title></html>')", "Hi")
check("select html_links('<a href=\"x\">a</a><a href=\"y\">b</a>')", "x|y")
check("select html_text('<b>hi</b> <i>x</i>')", "hi x")
check("select html_attr('<a href=\"u\">x</a>', 'a', 'href')", "u")

# spellfix
check("select editdist_weighted('kitten', 'sitting', 1, 1, 1)", 3)
check("select spell_score('hello', 'hello')", 1.0)
check("select caverphone('Stevenson')", "STFNSN1111")
check("select spell_suggest('helo', 'hello,help,world', 2)", "hello:0.8000|help:0.7500")

# decimal_type
check("select decimal_cmp(decimal_add('0.1', '0.2'), '0.3')", 0)
check("select decimal_div('1', '3', 4)", "0.3333")
check("select decimal_scale('1.250')", 3)
check("select decimal_precision('123.45')", 5)

# template_deep
check("select template_filter('{{x|upper}}', '{\"x\":\"ab\"}')", "AB")
check("select template_if('{{#x}}yes{{/x}}', '{\"x\":true}')", "yes")
check("select template_compile('{{  x  }}')", "{{x}}")

# zip_write
check("select zip_count(zip_create('a.txt:hello'))", 1)
check("select zip_read(zip_add(zip_create('a.txt:hello'), 'b.txt', 'world'), 'b.txt')", "world")
check("select zip_remove(zip_create('a.txt:hello'), 'a.txt') is not null", 1)

# regex_extra
check("select regex_count('a1b2', '\\d')", 2)
check("select regex_full_match('abc', 'a.c')", 1)
check("select regex_find_all_text('a12b345', '\\d+')", "12|345")
check("select regex_positions('a12b', '\\d+')", "1:3")
check("select regex_is_valid('[')", 0)
check("select regex_split('a1b2c', '\\d')", "a|b|c")
check("select regex_escape('a.b')", "a\\.b")
check("select regex_nth_capture('abc123', '([a-z]+)(\\d+)', 2)", "123")
check("select group_concat(match, ',') from regex_find_all('\\d+', 'a12b')", "12")

# geo_deep
check("select round(vincenty_distance(0, 0, 0, 1))", 111319)
check("select bearing_to_compass(0)", "N")
check("select bearing_to_compass(90)", "E")
check("select latlon_validate(91, 0)", 0)
check("select bbox_contains('35,139,36,140', 35.5, 139.5)", 1)
check("select geohash_precision('xn76ur')", 6)

# sql_parse
check("select sql2_select_columns('select a, b as x from t')", "a|b")
check("select sql2_where_columns('select * from t where a = 1 and b > 2')", "a|b")
check("select sql2_param_names('select * from t where a = ?1 and b = :name')", "?1|:name")
check("select sql2_is_select('select 1')", 1)
check("select sql2_insert_table('insert into foo values (1)')", "foo")
check("select sql2_limit_value('select 1 limit 5')", 5)

# terminal
check("select human_bytes(1536)", "1.5 KB")
check("select human_count(1234)", "1.2K")
check("select ansi_clean(char(27) || '[31mabc')", "abc")
check("select length(sparkline('1,2,3'))", 3)

# math_big
check("select big_add('999999999999999999999999', '1')", "1000000000000000000000000")
check("select big_mul('123456789', '987654321')", "121932631112635269")
check("select big_div('100', '7')", "14")
check("select big_pow('2', 10)", "1024")
check("select big_factorial(5)", "120")
check("select big_cmp('2', '10')", -1)

# diff_patch
check("select patch_apply('a' || char(10) || 'b', diff_unified('a' || char(10) || 'b', 'a' || char(10) || 'c'))", "a" + chr(10) + "c")
check("select patch_hunks(diff_unified('x' || char(10) || 'y', 'x' || char(10) || 'z'))", 1)
check("select patch_is_valid(diff_unified('a', 'b'))", 1)

# toml_parse
check("select toml_get('a = 1', 'a')", "1")
check("select toml_get('[db]' || char(10) || 'host = \"x\"', 'db.host')", "x")
check("select toml_keys('a = 1' || char(10) || '[b]' || char(10) || 'c = 2')", "a|b.c")
check("select toml_array_len('x = [1,2,3]', 'x')", 3)

# json5
check("select json5_parse('{a: 1, b: [1,2,],}')", '{"a":1,"b":[1,2]}')
check("select json5_get('{a: {b: 2}}', '/a/b')", "2")
check("select json5_keys('{a: 1, b: 2}')", "a|b")
check("select json5_has_trailing_comma('[1,2,]')", 1)

# ser_fmt: CBOR / MessagePack
check(
    "select cbor_to_json(json_to_cbor('{\"a\":[1,true,null],\"b\":\"x\"}'))",
    '{"a":[1,true,null],"b":"x"}',
)
check(
    "select msgpack_to_json(json_to_msgpack('{\"a\":[1,true,null],\"b\":\"x\"}'))",
    '{"a":[1,true,null],"b":"x"}',
)
check("select hex(json_to_cbor(1))", "01")
check("select hex(json_to_cbor(-1))", "20")
check("select hex(json_to_cbor('\"a\"'))", "6161")
check("select hex(json_to_cbor('[1,2]'))", "820102")
check("select hex(json_to_cbor('true'))", "F5")
check("select hex(json_to_cbor('null'))", "F6")
check("select hex(json_to_msgpack(1))", "01")
check("select hex(json_to_msgpack(-1))", "FF")
check("select hex(json_to_msgpack('\"a\"'))", "A161")
check("select hex(json_to_msgpack('[1,2]'))", "920102")
check("select cbor_to_json(x'f6')", "null")
check("select cbor_to_json(x'9f0102ff')", "[1,2]")  # indefinite array
check("select cbor_to_json(x'7f61616162ff')", '"ab"')  # indefinite text
check("select cbor_to_json(x'f93c00')", "1.0")  # half precision
check("select cbor_to_json(x'c11a514b67b0')", "1363896240")  # tag 1
check("select cbor_to_json(x'43010203')", '"AQID"')  # byte string -> base64
check("select msgpack_to_json(x'c0')", "null")
check("select msgpack_to_json(x'c403010203')", '"AQID"')  # bin -> base64
check("select cbor_to_json(x'ff')", None)  # truncated
check("select msgpack_to_json(x'd40000')", None)  # ext type

# sqlite_ip / regex capture helpers (sqlean-compatible)
check("select iphost('192.168.1.5/24')", "192.168.1.5")
check("select iphost('nonsense')", None)
check("select ipmasklen('::1')", 128)
check("select ipmasklen('1.2.3.4')", 32)
check("select regexp_capture('abc123', '([a-z]+)(\\d+)', 2)", "123")
check("select regexp_capture('abc', '(z)')", None)

# hash aggregates and SQL-defined functions
check("select sha256_agg(x) = sha256('ab') from (select 'a' x union all select 'b')", 1)
check("select sha384_agg(x) = sha384('ab') from (select 'a' x union all select 'b')", 1)
check("select sha512_agg(x) = sha512('ab') from (select 'a' x union all select 'b')", 1)
check("select md5_agg(x) = md5('ab') from (select 'a' x union all select 'b')", 1)
check("select sha1_agg(x) = sha1('ab') from (select 'a' x union all select 'b')", 1)
check("select blake3_agg(x) = blake3('ab') from (select 'a' x union all select 'b')", 1)
check("select define('sumn', ':n * (:n + 1) / 2') is null", 1)
check("select sumn(5)", 15)
check("select eval('select 10 + 32')", "42")
check("select eval('select 1, 2, 3', '|')", "1|2|3")
check("select eval('select 1; select 2; select 3;')", "1 2 3")
check("select undefine('sumn') is null", 1)

# validate_more
check("select is_email_rfc('a@b.co')", 1)
check("select is_email_rfc('a@b')", 0)
check("select is_domain_name('example.com')", 1)
check("select is_iso8601_date('2024-02-29')", 1)
check("select is_iso8601_date('2023-02-29')", 0)
check("select is_rfc3339('2024-01-01T00:00:00Z')", 1)
check("select is_vin('1HGCM82633A004352')", 1)
check("select is_postal_code_jp('123-4567')", 1)
check("select is_uuid_urn('urn:uuid:123e4567-e89b-12d3-a456-426614174000')", 1)

# stat_rank window aggregates
con.execute("create table rk(x int)")
con.executemany("insert into rk values (?)", [(1,), (1,), (2,)])
check("select group_concat(v, ',') from (select rank_x(x) over (order by x) v from rk)", "1,1,3")
check("select group_concat(v, ',') from (select dense_rank_x(x) over (order by x) v from rk)", "1,1,2")
check("select running_median(x) over (order by x rows between 1 preceding and current row) from rk order by x limit 1 offset 1", 1.0)

# graph
check("select graph_bfs('a-b,a-c,b-d', 'a')", "a|b|c|d")
check("select graph_shortest_path('a-b,b-c', 'a', 'c')", "a->b->c")
check("select graph_components('a-b,c-d')", "a,b|c,d")
check("select graph_topo_sort('a-b,b-c')", "a|b|c")
check("select graph_has_cycle('a-b,b-a')", 1)
check("select graph_dijkstra('a-b:2,b-c:3', 'a', 'c')", "a->b->c:5")

# ann_index (IVF approximate nearest neighbour)
check("select ann_size(ann_build('a:0,0;b:10,10;c:1,1', 2))", 3)
check("select ann_dim(ann_build('a:0,0;b:10,10;c:1,1', 2))", 2)
check("select ann_is_valid(ann_build('a:0,0;b:10,10;c:1,1', 2))", 1)
check("select instr(ann_query(ann_build('a:0,0;b:10,10;c:1,1', 2), '0.5,0.5', 2), 'a:') > 0", 1)
check("select ann_recall(ann_build('a:0,0;b:10,10;c:1,1', 2), 'a:0,0;b:10,10;c:1,1', 2) >= 0.9", 1)
# Duplicate ids in a serialized index are rejected (ambiguous hit counts).
_dup = (
    b"ANIV"
    + bytes([1])
    + struct.pack("<II", 2, 1)  # dim, clusters
    + struct.pack("<2f", 0.0, 0.0)  # centroid
    + struct.pack("<I", 2)  # entries in the cluster
    + struct.pack("<I", 1) + b"a" + struct.pack("<2f", 0.0, 0.0)
    + struct.pack("<I", 1) + b"a" + struct.pack("<2f", 1.0, 1.0)
)
_dup_got = con.execute("select ann_size(?)", (_dup,)).fetchone()[0]
if _dup_got is None:
    passed += 1
else:
    failed.append(("duplicate ids rejected", None, _dup_got))

# column store virtual table
con.execute("create virtual table cs using col_store")
con.execute("insert into cs(rowid, cols) values (1, 'a|b|c')")
check("select cols from cs where rowid = 1", "a|b|c")
check("select col_store_get(cols, 1) from cs where rowid = 1", "b")
con.execute("update cs set cols = 'x|y' where rowid = 1")
check("select cols from cs where rowid = 1", "x|y")
con.execute("delete from cs where rowid = 1")
check("select count(*) from cs", 0)

# xlsx write + read round trip
_x = "xlsx_create('[ [\"name\",\"age\"], [\"Alice\",30] ]')"
check(f"select xlsx_is_xlsx({_x})", 1)
check(f"select xlsx_sheets({_x})", "Sheet1")
check(f"select xlsx_get({_x}, 'Sheet1', 'A1')", "name")
check(f"select xlsx_get({_x}, 'Sheet1', 'B2')", "30")
check(f"select xlsx_row({_x}, 'Sheet1', 1)", "name|age")
check(f"select xlsx_validate({_x})", 1)
check("select xlsx_get(xlsx_set_cell(xlsx_create('[[\"a\"]]'), 'Sheet1', 'A1', 'z'), 'Sheet1', 'A1')", "z")
check("select xlsx_sheets(xlsx_create_sheets('{\"S1\":[[\"x\"]],\"S2\":[[\"y\"]]}'))", "S1|S2")
check("select xlsx_get(xlsx_create_sheets('{\"S1\":[[\"x\"]],\"S2\":[[\"y\"]]}'), 'S2', 'A1')", "y")

# html_pro (real HTML5 parser + CSS selectors)
check("select html_pro_select('<a href=\"x\">Hello</a><b>World</b>', 'b')", "World")
check("select html_pro_meta('<meta name=\"a\" content=\"b\">')", "a=b")
check("select html_pro_links('<a href=\"u1\">a</a><a href=\"u2\">b</a>')", "u1|u2")
check("select html_pro_select_count('<i>1</i><i>2</i>', 'i')", 2)

# http_client (opt-in feature; only test when the build includes it)
if con.execute("select count(*) from pragma_function_list where name = 'http_url_ok'").fetchone()[0]:
    check("select http_url_ok('https://example.com')", 1)
    check("select http_url_ok('ftp://example.com')", 0)
    check("select http_get('not a url') is null", 1)

print(f"passed: {passed}, failed: {len(failed)}")
for sql, exp, got in failed:
    print(f"FAIL  {sql}\n   expected: {exp!r}\n   got:      {got!r}")
sys.exit(1 if failed else 0)
