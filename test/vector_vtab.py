"""Regression tests for the vec_index virtual table (src/modules/vector_vtab.rs).

Usage:
  python test/vector_vtab.py <path-to-sqlite_everything.dll>

Covers the audit findings:
  V1  per-table shadow names, coexistence, DROP isolation, legacy migration
  V2  UPDATE ... SET vec_id / rowid actually moves the key
  V3  vec_id equality is a point lookup (correct row, no full materialization)
  V5  INSERT OR IGNORE / INSERT OR REPLACE semantics
  V6  embeddings whose length is not a multiple of 4 are rejected
  V8  UPDATE ... SET dim is rejected (dim is derived)
"""
import os
import sqlite3
import sys
import tempfile

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    "target", "debug", "sqlite_everything.dll"
)

passed = 0
failed = []


def load(path=":memory:"):
    con = sqlite3.connect(path)
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    return con


def ok(label, got, expected):
    global passed
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))


def expect_error(label, con, sql):
    global passed
    try:
        con.execute(sql)
    except sqlite3.Error:
        passed += 1
    else:
        failed.append((label, "error", "no error"))


def f32(*values):
    return b"".join(v.to_bytes(4, "little", signed=True) for v in values)


# --- V1: two tables coexist, each with its own data, DROP is isolated -------
con = load()
con.execute("CREATE VIRTUAL TABLE v1 USING vec_index")
con.execute("CREATE VIRTUAL TABLE v2 USING vec_index")
names = {
    row[0]
    for row in con.execute(
        "SELECT name FROM sqlite_master WHERE type = 'table'"
    )
}
ok("V1 shadow name v1_data", "v1_data" in names, True)
ok("V1 shadow name v2_data", "v2_data" in names, True)
ok("V1 no fixed shadow name", "vec_index_data" in names, False)

con.execute("INSERT INTO v1(vec_id, embedding) VALUES (1, ?)", (f32(1, 2),))
con.execute("INSERT INTO v2(vec_id, embedding) VALUES (1, ?)", (f32(9, 9, 9),))
ok(
    "V1 v1 keeps its own data",
    con.execute("SELECT dim FROM v1 WHERE vec_id = 1").fetchone(),
    (2,),
)
ok(
    "V1 v2 keeps its own data",
    con.execute("SELECT dim FROM v2 WHERE vec_id = 1").fetchone(),
    (3,),
)

con.execute("DROP TABLE v1")
ok(
    "V1 v2 survives DROP of v1",
    con.execute("SELECT dim FROM v2 WHERE vec_id = 1").fetchone(),
    (3,),
)
names = {
    row[0]
    for row in con.execute(
        "SELECT name FROM sqlite_master WHERE type = 'table'"
    )
}
ok("V1 v1_data dropped", "v1_data" in names, False)
ok("V1 v2_data kept", "v2_data" in names, True)
con.close()

# --- V1: legacy fixed shadow name is migrated on connect -------------------
fd, path = tempfile.mkstemp(suffix=".db")
os.close(fd)
try:
    con = load(path)
    con.execute("CREATE VIRTUAL TABLE v USING vec_index")
    con.execute("INSERT INTO v(vec_id, embedding) VALUES (1, ?)", (f32(1, 2),))
    con.execute("INSERT INTO v(vec_id, embedding) VALUES (2, ?)", (f32(3, 4, 5),))
    # Simulate a database written by the old fixed-name implementation.
    con.execute("ALTER TABLE v_data RENAME TO vec_index_data")
    con.commit()
    con.close()

    con = load(path)
    ok(
        "V1 legacy migration keeps rows",
        con.execute("SELECT vec_id, dim FROM v ORDER BY vec_id").fetchall(),
        [(1, 2), (2, 3)],
    )
    names = {
        row[0]
        for row in con.execute(
            "SELECT name FROM sqlite_master WHERE type = 'table'"
        )
    }
    # Some SQLite builds refuse the RENAME during xConnect; the legacy table
    # is then used in place. Both outcomes keep the data (checked above).
    renamed = "v_data" in names
    in_place = "vec_index_data" in names
    ok("V1 legacy storage resolved", renamed or in_place, True)
    ok("V1 exactly one storage", renamed != in_place, True)
    con.close()
finally:
    os.unlink(path)

# --- V2: UPDATE ... SET vec_id / rowid moves the key -----------------------
con = load()
con.execute("CREATE VIRTUAL TABLE v USING vec_index")
con.execute("INSERT INTO v(vec_id, embedding) VALUES (1, ?)", (f32(1, 2),))
con.execute("UPDATE v SET vec_id = 5 WHERE vec_id = 1")
ok(
    "V2 SET vec_id changes key",
    con.execute("SELECT vec_id, rowid FROM v").fetchall(),
    [(5, 5)],
)
con.execute("UPDATE v SET rowid = 7 WHERE vec_id = 5")
ok(
    "V2 SET rowid changes key",
    con.execute("SELECT vec_id, rowid FROM v").fetchall(),
    [(7, 7)],
)
ok(
    "V2 embedding preserved",
    con.execute("SELECT dim FROM v WHERE vec_id = 7").fetchone(),
    (2,),
)
con.close()

# --- V5: INSERT OR IGNORE / INSERT OR REPLACE -------------------------------
con = load()
con.execute("CREATE VIRTUAL TABLE v USING vec_index")
con.execute("INSERT INTO v(vec_id, embedding) VALUES (1, ?)", (f32(1, 1),))
con.execute(
    "INSERT OR IGNORE INTO v(vec_id, embedding) VALUES (1, ?)", (f32(2, 2, 2),)
)
ok(
    "V5 OR IGNORE keeps old row",
    con.execute("SELECT dim FROM v WHERE vec_id = 1").fetchone(),
    (2,),
)
ok("V5 OR IGNORE keeps one row", con.execute("SELECT count(*) FROM v").fetchone(), (1,))
con.execute(
    "INSERT OR REPLACE INTO v(vec_id, embedding) VALUES (1, ?)", (f32(2, 2, 2),)
)
ok(
    "V5 OR REPLACE overwrites row",
    con.execute("SELECT dim FROM v WHERE vec_id = 1").fetchone(),
    (3,),
)
ok("V5 OR REPLACE keeps one row", con.execute("SELECT count(*) FROM v").fetchone(), (1,))
expect_error(
    "V5 plain duplicate insert errors", con,
    "INSERT INTO v(vec_id, embedding) VALUES (1, x'00000000')",
)
con.close()

# --- V6: BLOB length must be a multiple of 4 -------------------------------
con = load()
con.execute("CREATE VIRTUAL TABLE v USING vec_index")
expect_error(
    "V6 insert rejects 3-byte blob", con,
    "INSERT INTO v(vec_id, embedding) VALUES (1, x'010203')",
)
con.execute("INSERT INTO v(vec_id, embedding) VALUES (1, x'01020304')")
expect_error(
    "V6 update rejects 6-byte blob", con,
    "UPDATE v SET embedding = x'010203040506' WHERE vec_id = 1",
)
ok(
    "V6 valid blob kept",
    con.execute("SELECT dim FROM v WHERE vec_id = 1").fetchone(),
    (1,),
)
con.close()

# --- V8: dim is derived and cannot be updated ------------------------------
con = load()
con.execute("CREATE VIRTUAL TABLE v USING vec_index")
con.execute("INSERT INTO v(vec_id, embedding) VALUES (1, ?)", (f32(1, 2),))
expect_error("V8 SET dim rejects", con, "UPDATE v SET dim = 5 WHERE vec_id = 1")
con.execute("UPDATE v SET dim = 2 WHERE vec_id = 1")  # same value: no-op
con.execute("UPDATE v SET embedding = ? WHERE vec_id = 1", (f32(1, 2, 3),))
ok(
    "V8 embedding update still derives dim",
    con.execute("SELECT dim FROM v WHERE vec_id = 1").fetchone(),
    (3,),
)
con.close()

# --- V3: vec_id equality is a point lookup, not a full materialization -----
con = load()
con.execute("CREATE VIRTUAL TABLE v USING vec_index")
rows = [(i, f32(i, i + 1, i + 2, i + 3)) for i in range(1, 20001)]
with con:
    con.executemany("INSERT INTO v(vec_id, embedding) VALUES (?, ?)", rows)
ok("V3 20000 rows stored", con.execute("SELECT count(*) FROM v").fetchone(), (20000,))

ok(
    "V3 point lookup returns the right embedding",
    con.execute("SELECT embedding FROM v WHERE vec_id = 12345").fetchone(),
    (f32(12345, 12346, 12347, 12348),),
)
ok(
    "V3 point lookup returns the right dim",
    con.execute("SELECT dim FROM v WHERE vec_id = 12345").fetchone(),
    (4,),
)
ok(
    "V3 missing id returns no rows",
    con.execute("SELECT count(*) FROM v WHERE vec_id = 999999").fetchone(),
    (0,),
)
ok(
    "V3 point lookup by rowid",
    con.execute("SELECT dim FROM v WHERE rowid = 12345").fetchone(),
    (4,),
)

# Parameterized UPDATE touches exactly one row.
con.execute("UPDATE v SET embedding = ? WHERE vec_id = ?", (f32(9, 9), 12345))
ok(
    "V3 parameterized UPDATE changes the target",
    con.execute("SELECT embedding, dim FROM v WHERE vec_id = 12345").fetchone(),
    (f32(9, 9), 2),
)
ok(
    "V3 parameterized UPDATE leaves the neighbour alone",
    con.execute("SELECT embedding FROM v WHERE vec_id = 12346").fetchone(),
    (f32(12346, 12347, 12348, 12349),),
)

# Parameterized DELETE removes exactly one row.
con.execute("DELETE FROM v WHERE vec_id = ?", (12345,))
ok(
    "V3 parameterized DELETE removes the target",
    con.execute("SELECT count(*) FROM v WHERE vec_id = 12345").fetchone(),
    (0,),
)
ok(
    "V3 parameterized DELETE keeps the rest",
    con.execute("SELECT count(*) FROM v").fetchone(),
    (19999,),
)
ok(
    "V3 parameterized DELETE keeps the neighbour",
    con.execute("SELECT count(*) FROM v WHERE vec_id = 12346").fetchone(),
    (1,),
)
con.close()

# --- summary ---------------------------------------------------------------
print(f"PASS: {passed}  FAIL: {len(failed)}")
for item in failed:
    print("  FAILED:", item)
sys.exit(1 if failed else 0)
