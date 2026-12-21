import sqlite3

con = sqlite3.connect(":memory:")
for name in ("sign", "json_pretty", "regexp", "median", "percentile"):
    rows = con.execute(
        "select name, builtin, type, narg from pragma_function_list where name = ?", (name,)
    ).fetchall()
    print(name, "->", rows)
