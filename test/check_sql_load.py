import sqlite3

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\debug\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.execute("select load_extension(?, ?)", (DLL, "sqlite3_extension_init")).fetchone()
print("loaded via SQL load_extension:", con.execute("select slugify('A B')").fetchone()[0])
