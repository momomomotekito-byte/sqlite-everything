import sqlite3

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
base = set(r[0] for r in sqlite3.connect(":memory:").execute("select name from pragma_function_list"))
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)
ext = set(r[0] for r in con.execute("select name from pragma_function_list"))
print("custom functions:", len(ext - base))
print("split rows:", con.execute("select count(*) from split('a,b', ',')").fetchone()[0])
print("collations:", [r[0] for r in con.execute("pragma collation_list")][-3:])
