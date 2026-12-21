"""SQL-level regression tests for the col_store virtual table.

Usage:
  python test/col_store_vtab.py <path-to-sqlite_everything.dll>

Covers the audit fixes:
  C1  shadow tables are prefixed by the virtual table name (two tables can
      coexist, DROP removes only the dropped table's storage, legacy fixed
      names are migrated)
  C2  a duplicate rowid INSERT fails unless it is INSERT OR REPLACE
  C4  a shrinking UPDATE clears only the stale columns
  C5  an out-of-range column index in col_store_get returns an empty string
  C8  a NULL meta.ncols is read as zero columns
"""
import os
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    "target", "release", "sqlite_everything.dll"
)

passed = 0
failed = []


def connect():
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    return con


def check(con, sql, expected):
    global passed
    got = con.execute(sql).fetchone()[0]
    if got == expected:
        passed += 1
    else:
        failed.append((sql, expected, got))


def check_error(con, sql, exc=sqlite3.IntegrityError):
    global passed
    try:
        con.execute(sql)
    except exc:
        passed += 1
    else:
        failed.append((sql, exc.__name__, "no error"))


def table_exists(con, name):
    return con.execute(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        (name,),
    ).fetchone()[0] == 1


def test_two_tables_coexist():
    global passed
    con = connect()
    con.execute("CREATE VIRTUAL TABLE cs1 USING col_store")
    con.execute("CREATE VIRTUAL TABLE cs2 USING col_store")
    con.execute("INSERT INTO cs1(rowid, cols) VALUES (1, 'a|b')")
    con.execute("INSERT INTO cs2(rowid, cols) VALUES (1, 'x|y|z')")

    check(con, "SELECT cols FROM cs1 WHERE rowid = 1", "a|b")
    check(con, "SELECT cols FROM cs2 WHERE rowid = 1", "x|y|z")
    # Each table owns prefixed shadow storage; no shared legacy names.
    for name in ("cs1_meta", "cs1_c0", "cs1_c1", "cs2_meta", "cs2_c0", "cs2_c2"):
        if table_exists(con, name):
            passed += 1
        else:
            failed.append((f"shadow table {name} exists", True, False))
    for legacy in ("col_store_meta", "col_store_c0"):
        if table_exists(con, legacy):
            failed.append((f"legacy table {legacy} absent", False, True))
        else:
            passed += 1

    con.execute("DROP TABLE cs2")
    check(con, "SELECT cols FROM cs1 WHERE rowid = 1", "a|b")
    for name in ("cs2_meta", "cs2_c0", "cs2_c1", "cs2_c2"):
        if table_exists(con, name):
            failed.append((f"{name} dropped", False, True))
        else:
            passed += 1
    if table_exists(con, "cs1_meta"):
        passed += 1
    else:
        failed.append(("cs1_meta survives DROP of cs2", True, False))
    con.close()


def test_duplicate_rowid():
    con = connect()
    con.execute("CREATE VIRTUAL TABLE dup USING col_store")
    con.execute("INSERT INTO dup(rowid, cols) VALUES (2, 'p|q')")
    check_error(con, "INSERT INTO dup(rowid, cols) VALUES (2, 'r')")
    # The failed insert must not have modified the existing row.
    check(con, "SELECT cols FROM dup WHERE rowid = 2", "p|q")

    # INSERT OR REPLACE is still allowed and replaces the row.
    con.execute("INSERT OR REPLACE INTO dup(rowid, cols) VALUES (2, 'r')")
    check(con, "SELECT cols FROM dup WHERE rowid = 2", "r")
    check(con, "SELECT count(*) FROM dup", 1)

    # A different rowid is of course fine.
    con.execute("INSERT INTO dup(rowid, cols) VALUES (3, 's')")
    check(con, "SELECT count(*) FROM dup", 2)
    con.close()


def test_legacy_migration():
    global passed
    con = connect()
    # Simulate storage written by an older version under fixed names.
    con.execute("CREATE TABLE col_store_meta(rowid INTEGER PRIMARY KEY, ncols INTEGER)")
    con.execute("CREATE TABLE col_store_c0(rowid INTEGER PRIMARY KEY, v BLOB)")
    con.execute("CREATE TABLE col_store_c1(rowid INTEGER PRIMARY KEY, v BLOB)")
    con.execute("INSERT INTO col_store_meta VALUES (1, 2)")
    con.execute("INSERT INTO col_store_c0 VALUES (1, 'm')")
    con.execute("INSERT INTO col_store_c1 VALUES (1, 'n')")

    con.execute("CREATE VIRTUAL TABLE migrated USING col_store")
    check(con, "SELECT cols FROM migrated WHERE rowid = 1", "m|n")
    if table_exists(con, "migrated_meta") and not table_exists(con, "col_store_meta"):
        passed += 1
    else:
        failed.append(("legacy tables renamed", True, False))
    # Writes keep working on the migrated storage.
    con.execute("INSERT INTO migrated(rowid, cols) VALUES (2, 'o|p')")
    check(con, "SELECT cols FROM migrated WHERE rowid = 2", "o|p")
    con.close()


def test_huge_index():
    con = connect()
    check(con, "SELECT col_store_get('a|b|c', 9223372036854775807)", "")
    check(con, "SELECT col_store_get('a|b|c', -1)", "")
    check(con, "SELECT col_store_get('a|b|c', 2)", "c")
    con.close()


def test_shrinking_update():
    con = connect()
    con.execute("CREATE VIRTUAL TABLE shrink USING col_store")
    con.execute("INSERT INTO shrink(rowid, cols) VALUES (10, 'a|b|c|d')")
    con.execute("UPDATE shrink SET cols = 'z' WHERE rowid = 10")
    check(con, "SELECT cols FROM shrink WHERE rowid = 10", "z")
    check(con, "SELECT ncols FROM shrink_meta WHERE rowid = 10", 1)
    # Columns beyond the new width must be gone from their shadow tables.
    for index in range(1, 4):
        check(con, f"SELECT count(*) FROM shrink_c{index} WHERE rowid = 10", 0)
    check(con, "SELECT v FROM shrink_c0 WHERE rowid = 10", "z")

    # Growing again and shrinking twice must not resurrect stale values.
    con.execute("UPDATE shrink SET cols = 'a|b|c' WHERE rowid = 10")
    con.execute("UPDATE shrink SET cols = 'x' WHERE rowid = 10")
    check(con, "SELECT cols FROM shrink WHERE rowid = 10", "x")
    con.close()


def test_null_ncols():
    con = connect()
    con.execute("CREATE VIRTUAL TABLE nul USING col_store")
    con.execute("INSERT INTO nul(rowid, cols) VALUES (1, 'a|b')")
    con.execute("UPDATE nul_meta SET ncols = NULL WHERE rowid = 1")
    # C8: a NULL width is read as zero columns instead of erroring.
    check(con, "SELECT cols FROM nul WHERE rowid = 1", "")
    con.close()


def test_seek_rowid():
    """C3: a rowid equality reads only that row, for SELECT/UPDATE/DELETE."""
    con = connect()
    con.execute("CREATE VIRTUAL TABLE seek USING col_store")
    total = 20000
    target = 12345
    con.executemany(
        "INSERT INTO seek(rowid, cols) VALUES (?, ?)",
        ((i, f"v{i}|x{i % 7}") for i in range(1, total + 1)),
    )
    con.commit()

    # Correct row for an existing rowid.
    check(con, f"SELECT cols FROM seek WHERE rowid = {target}", f"v{target}|x{target % 7}")
    check(con, f"SELECT rowid FROM seek WHERE rowid = {target}", target)
    # Missing rowid -> no row.
    check(con, "SELECT count(*) FROM seek WHERE rowid = 999999", 0)
    # Full scan still sees every row.
    check(con, "SELECT count(*) FROM seek", total)

    # UPDATE touches only the targeted row.
    con.execute(f"UPDATE seek SET cols = 'updated|z' WHERE rowid = {target}")
    check(con, f"SELECT cols FROM seek WHERE rowid = {target}", "updated|z")
    check(con, "SELECT count(*) FROM seek WHERE cols = 'updated|z'", 1)
    check(con, "SELECT count(*) FROM seek", total)

    # DELETE removes only the targeted row.
    con.execute(f"DELETE FROM seek WHERE rowid = {target}")
    check(con, "SELECT count(*) FROM seek", total - 1)
    check(con, f"SELECT count(*) FROM seek WHERE rowid = {target}", 0)
    check(con, "SELECT cols FROM seek WHERE rowid = 1", "v1|x1")
    con.close()


def test_limit_pushdown():
    """LIMIT is consumed by the scan: right rows, right order, no regression."""
    con = connect()
    con.execute("CREATE VIRTUAL TABLE lim USING col_store")
    con.executemany(
        "INSERT INTO lim(rowid, cols) VALUES (?, ?)",
        ((i, f"a{i}|b{i}") for i in range(1, 501)),
    )
    con.commit()
    check(con, "SELECT group_concat(rowid) FROM (SELECT rowid FROM lim LIMIT 5)", "1,2,3,4,5")
    check(con, "SELECT cols FROM lim LIMIT 1", "a1|b1")
    check(con, "SELECT count(*) FROM (SELECT * FROM lim LIMIT 0)", 0)
    check(con, "SELECT count(*) FROM (SELECT * FROM lim LIMIT 100)", 100)
    check(con, "SELECT count(*) FROM (SELECT * FROM lim LIMIT 1000)", 500)
    # Offsets still work (only LIMIT is consumed).
    check(con, "SELECT rowid FROM lim LIMIT 1 OFFSET 9", 10)
    con.close()


def main():
    for test in (
        test_two_tables_coexist,
        test_duplicate_rowid,
        test_legacy_migration,
        test_huge_index,
        test_shrinking_update,
        test_null_ncols,
        test_seek_rowid,
        test_limit_pushdown,
    ):
        try:
            test()
        except Exception as exc:  # noqa: BLE001 - report and continue
            failed.append((test.__name__, "no exception", repr(exc)))

    print(f"passed: {passed}, failed: {len(failed)}")
    for item in failed:
        print("FAIL:", item)
    if failed:
        sys.exit(1)
    print("col_store vtab OK")


if __name__ == "__main__":
    main()
