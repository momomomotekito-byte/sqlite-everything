import sqlite3
import struct

DLL = r"C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll"
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)
con.execute("create virtual table h using hnsw_index")
print("before:", con.execute("select hnsw_tx_stats()").fetchone()[0])
con.execute("insert into h(vec_id, embedding) values (1, ?)", (struct.pack("<2f", 1.0, 2.0),))
print("after insert:", con.execute("select hnsw_tx_stats()").fetchone()[0])
print("nodes:", con.execute("select count(*) from hnsw_nodes").fetchone())
con.execute("begin")
con.execute("insert into h(vec_id, embedding) values (2, ?)", (struct.pack("<2f", 2.0, 3.0),))
print("inside tx:", con.execute("select hnsw_tx_stats()").fetchone()[0])
con.commit()
print("after commit:", con.execute("select hnsw_tx_stats()").fetchone()[0])
print("select:", con.execute("select vec_id, dim from h").fetchall())
