"""Checks for the original text/analysis helpers."""
import sqlite3
import sys

DLL = sys.argv[1]
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
failed = []


def check(sql, expected):
    global passed
    got = con.execute(sql).fetchone()[0]
    if got == expected:
        passed += 1
    else:
        failed.append((sql, expected, got))


# mime_type
check("select mime_type('a.json')", "application/json")
check("select mime_type('X.PNG')", "image/png")
check("select mime_type('archive.tar.gz')", "application/gzip")
check("select mime_type('noext')", "application/octet-stream")
check("select mime_type('weird.zzz')", "application/octet-stream")
check("select mime_type('db.sqlite3')", "application/vnd.sqlite3")

# utf8_sanitize
check("select utf8_sanitize(x'61ff62')", "a\ufffdb")
check("select utf8_sanitize('日本語')", "日本語")
check("select utf8_sanitize(x'e697a5e69cac')", "日本")
check("select utf8_sanitize(x'f09f')", "\ufffd")
check("select utf8_sanitize(x'')", "")

# ip_to_cidr_merge
check("select ip_to_cidr_merge('192.168.0.0/24,192.168.1.0/24')", "192.168.0.0/23")
check("select ip_to_cidr_merge('10.0.0.0/8,10.1.0.0/16')", "10.0.0.0/8")
check("select ip_to_cidr_merge('10.0.0.0/25,10.0.0.128/25')", "10.0.0.0/24")
check("select ip_to_cidr_merge('192.168.0.5')", "192.168.0.5/32")
check("select ip_to_cidr_merge('10.0.0.0/8,2001:db8::/32')", "10.0.0.0/8|2001:db8::/32")
check("select ip_to_cidr_merge('2001:db8::/32,2001:db8::/48')", "2001:db8::/32")
check("select ip_to_cidr_merge('0.0.0.0/1,128.0.0.0/1')", "0.0.0.0/0")
check("select ip_to_cidr_merge('')", "")
check("select ip_to_cidr_merge('bad,10.0.0.0/8')", "10.0.0.0/8")

# csv_to_sql: the generated script recreates the data
_sql = con.execute(
    "select csv_to_sql('name,age' || char(10) || 'Ann,30' || char(10) || 'Bob,25', 'people')"
).fetchone()[0]
check("select instr(?, 'CREATE TABLE \"people\"') > 0".replace("?", "'" + _sql.replace("'", "''") + "'"), 1)
check("select instr(?, 'INTEGER') > 0".replace("?", "'" + _sql.replace("'", "''") + "'"), 1)
con.executescript(_sql)
check("select group_concat(name || ':' || age) from (select * from people order by age)", "Bob:25,Ann:30")
check("select count(*) from (select * from people where age is null)", 0)

# sql_lint
check("select instr(sql_lint('select * from t where a = NULL'), 'select_star') > 0", 1)
check("select instr(sql_lint('select * from t where a = NULL'), 'eq_null') > 0", 1)
check("select instr(sql_lint('delete from t'), 'delete_without_where') > 0", 1)
check("select instr(sql_lint('update t set a = 1'), 'update_without_where') > 0", 1)
check("select instr(sql_lint('select a from t where b like ''%x%'''), 'like_prefix') > 0", 1)
check("select sql_lint('select a from t where b = 1')", "[]")

# diff3_merge
check("select diff3_merge('A2' || char(10) || 'B' || char(10) || 'C', 'A' || char(10) || 'B' || char(10) || 'C', 'A' || char(10) || 'B' || char(10) || 'C')", "A2\nB\nC")
check("select diff3_merge('A' || char(10) || 'B' || char(10) || 'C', 'A' || char(10) || 'B' || char(10) || 'C', 'A' || char(10) || 'B' || char(10) || 'C2')", "A\nB\nC2")
check("select diff3_merge('A2' || char(10) || 'B', 'A' || char(10) || 'B', 'A3' || char(10) || 'B')", None)
check("select diff3_merge('A1' || char(10) || 'B', 'A' || char(10) || 'B', 'A1' || char(10) || 'B')", "A1\nB")

# color_blind_simulate
check("select color_blind_simulate('#808080', 'protanopia')", "#808080")
check("select length(color_blind_simulate('#FF0000', 'deuteranopia'))", 7)
check("select color_blind_simulate('#FF0000', 'deuteranopia') = color_blind_simulate('#FF0000', 'deuteranopia')", 1)
check("select color_blind_simulate('#FF0000', 'unknown')", None)
check("select color_blind_simulate('nope', 'protan')", None)

print(f"passed: {passed}, failed: {len(failed)}")
for item in failed:
    print("FAIL", item)
if failed:
    sys.exit(1)
