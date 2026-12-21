"""Verify a slim build: only text+math functions are present."""
import sqlite3
import sys

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(sys.argv[1])
con.enable_load_extension(False)

print("slugify:", con.execute("select slugify('a b')").fetchone()[0])
print("dec_add:", con.execute("select dec_add('0.1','0.2',2)").fetchone()[0])
for fn in ["haversine(0,0,0,1)", "to_roman(4)", "sha256('a')"]:
    try:
        con.execute(f"select {fn}").fetchone()
        print(f"UNEXPECTED present: {fn}")
        sys.exit(1)
    except sqlite3.OperationalError:
        print(f"absent as expected: {fn}")
print("slim build OK")
