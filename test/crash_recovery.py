#!/usr/bin/env python3
"""Crash-recovery / durability test for the `enc` VFS (and the plain VFS).

Usage:
    python test/crash_recovery.py <path-to-sqlite_everything.dll> [trials]

For every trial a child process is spawned (same interpreter, this file with
``--child``).  The child:

1. loads the extension into a bootstrap connection (registers the process-wide
   ``enc`` VFS, exactly as the README describes),
2. opens ``file:<db>?vfs=enc&key=<key>`` (or the plain file for the control run),
3. inserts and COMMITs one batch of rows,
4. starts a second transaction, shrinks the page cache so uncommitted pages are
   forced out to the database file, and keeps INSERTing,
5. is killed (TerminateProcess, no cleanup) by the parent while that second
   transaction is still open.

The parent then re-opens the database and checks:

* ``PRAGMA integrity_check`` == ``ok``,
* every committed row is still there, byte for byte,
* not a single row of the uncommitted transaction leaked in (no partial apply),
* the database is still writable afterwards.

The same procedure runs against the plain (unencrypted) VFS as a control so the
``enc`` result can be compared with SQLite's own rollback behaviour.
"""

import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import traceback
from urllib.parse import quote

KEY = "crash-recovery-key"
COMMITTED = 100          # rows in the committed batch
PAYLOAD = "c" * 200
UNCOMMITTED_PAYLOAD = "u" * 200
KILL_AFTER = 300         # kill once this many uncommitted rows were written
TRIALS = 5

BOOT = None


def boot(dll):
    """Loads the extension once into a bootstrap connection (kept alive)."""
    global BOOT
    if BOOT is None:
        BOOT = sqlite3.connect(":memory:")
        BOOT.enable_load_extension(True)
        BOOT.load_extension(dll)
        BOOT.enable_load_extension(False)
    return BOOT


def connect(dll, path, enc):
    boot(dll)
    path = os.path.abspath(path).replace("\\", "/")
    if enc:
        uri = "file:" + path + "?vfs=enc&key=" + quote(KEY, safe="")
        return sqlite3.connect(uri, uri=True, timeout=15, isolation_level=None)
    return sqlite3.connect(path, timeout=15, isolation_level=None)


# ---------------------------------------------------------------------------
# Child process
# ---------------------------------------------------------------------------


def child_main(mode, dll, db, ready, progress):
    enc = mode == "enc"
    boot(dll)  # keep the bootstrap connection alive for the whole child
    con = connect(dll, db, enc)
    try:
        con.execute("PRAGMA journal_mode=DELETE")
        con.execute("PRAGMA synchronous=FULL")
        con.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, payload TEXT)")
        con.execute("BEGIN")
        con.executemany(
            "INSERT INTO t VALUES (?, ?)",
            [(i, PAYLOAD) for i in range(1, COMMITTED + 1)],
        )
        con.execute("COMMIT")

        with open(ready, "w") as f:
            f.write("ready")

        # Tiny page cache: uncommitted pages spill into the database file, so a
        # crash has to be undone by the journal, not just by dropping memory.
        con.execute("PRAGMA cache_size=10")
        con.execute("BEGIN")
        i = COMMITTED + 1
        while True:
            con.execute("INSERT INTO t VALUES (?, ?)", (i, UNCOMMITTED_PAYLOAD))
            i += 1
            if i % 25 == 0:
                with open(progress, "w") as f:
                    f.write(str(i - COMMITTED - 1))
    finally:
        con.close()


# ---------------------------------------------------------------------------
# Parent process
# ---------------------------------------------------------------------------


def list_db_files(db):
    d = os.path.dirname(db)
    base = os.path.basename(db)
    out = []
    for name in sorted(os.listdir(d)):
        if name.startswith(base):
            p = os.path.join(d, name)
            out.append("%s (%d bytes)" % (name, os.path.getsize(p)))
    return out


def verify(dll, db, enc, uncommitted_written):
    """Re-opens the database and returns a list of failure strings."""
    problems = []
    con = None
    # A terminated process can leave the file briefly locked on Windows.
    for _ in range(100):
        try:
            con = connect(dll, db, enc)
            break
        except sqlite3.OperationalError as exc:
            if "locked" not in str(exc).lower() and "busy" not in str(exc).lower():
                raise
            time.sleep(0.1)
    if con is None:
        return ["re-open failed: database stayed locked"]

    try:
        rows = con.execute("PRAGMA integrity_check").fetchall()
        integrity = "; ".join(str(r[0]) for r in rows)
        if integrity != "ok":
            problems.append("integrity_check = %r" % integrity)

        ids = [r[0] for r in con.execute("SELECT id FROM t ORDER BY id")]
        expected = list(range(1, COMMITTED + 1))
        if ids != expected:
            leaked = [i for i in ids if i > COMMITTED]
            missing = [i for i in expected if i not in ids]
            problems.append(
                "rows after recovery: %d (expected %d); leaked=%s missing=%s"
                % (len(ids), COMMITTED, leaked[:20], missing[:20])
            )

        bad = con.execute(
            "SELECT count(*) FROM t WHERE payload <> ?", (PAYLOAD,)
        ).fetchone()[0]
        if bad:
            problems.append("%d committed rows have a corrupted payload" % bad)

        if uncommitted_written < KILL_AFTER:
            problems.append(
                "only %d uncommitted rows were written before the kill "
                "(wanted >= %d); crash may not have hit an open transaction"
                % (uncommitted_written, KILL_AFTER)
            )

        # The database must still be usable after recovery.
        con.execute("BEGIN")
        con.execute(
            "INSERT INTO t VALUES (?, ?)", (COMMITTED + 1, "after-recovery")
        )
        con.execute("COMMIT")
        n = con.execute("SELECT count(*) FROM t").fetchone()[0]
        if n != COMMITTED + 1:
            problems.append("post-recovery insert: count = %d (expected %d)"
                            % (n, COMMITTED + 1))
        integrity2 = con.execute("PRAGMA integrity_check").fetchone()[0]
        if integrity2 != "ok":
            problems.append("integrity_check after re-insert = %r" % integrity2)
    except Exception:
        problems.append("verification raised:\n" + traceback.format_exc())
    finally:
        con.close()
    return problems


def run_trial(dll, mode, trial):
    enc = mode == "enc"
    tmp = tempfile.mkdtemp(prefix="sx-crash-")
    db = os.path.join(tmp, "crash.db")
    ready = os.path.join(tmp, "ready")
    progress = os.path.join(tmp, "progress")
    log_path = os.path.join(tmp, "child.log")
    label = "[%s trial %d]" % (mode, trial)
    problems = []
    uncommitted_written = 0
    try:
        with open(log_path, "w") as log:
            proc = subprocess.Popen(
                [sys.executable, os.path.abspath(__file__), "--child",
                 mode, dll, db, ready, progress],
                stdout=log, stderr=subprocess.STDOUT,
            )
            try:
                deadline = time.time() + 60
                while not os.path.exists(ready):
                    if proc.poll() is not None:
                        problems.append(
                            "child exited early (code %s):\n%s"
                            % (proc.returncode, open(log_path, "r",
                               errors="replace").read())
                        )
                        break
                    if time.time() > deadline:
                        problems.append("child never reached the commit point")
                        break
                    time.sleep(0.01)

                if not problems:
                    deadline = time.time() + 60
                    while True:
                        if os.path.exists(progress):
                            try:
                                with open(progress) as f:
                                    uncommitted_written = int(f.read() or 0)
                            except (OSError, ValueError):
                                pass
                        if uncommitted_written >= KILL_AFTER:
                            break
                        if proc.poll() is not None:
                            problems.append(
                                "child died before the kill (code %s)"
                                % proc.returncode)
                            break
                        if time.time() > deadline:
                            problems.append(
                                "timed out waiting for %d uncommitted rows "
                                "(saw %d)" % (KILL_AFTER, uncommitted_written))
                            break
                        time.sleep(0.01)
            finally:
                if proc.poll() is None:
                    proc.kill()  # hard kill: no cleanup, no commit
                proc.wait(timeout=15)

        if not problems:
            files = list_db_files(db)
            print("  %s files after kill: %s" % (label, ", ".join(files)))
            problems = verify(dll, db, enc, uncommitted_written)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)

    if problems:
        print("  %s FAIL (uncommitted rows written: %d)"
              % (label, uncommitted_written))
        for p in problems:
            for line in str(p).rstrip().splitlines():
                print("      " + line)
        return False
    print("  %s PASS (uncommitted rows written before kill: %d, "
          "committed rows recovered: %d)" % (label, uncommitted_written, COMMITTED))
    return True


def main(argv):
    if len(argv) >= 2 and argv[1] == "--child":
        _, _, mode, dll, db, ready, progress = argv[:7]
        child_main(mode, dll, db, ready, progress)
        return 0

    if len(argv) < 2:
        print("usage: python test/crash_recovery.py <sqlite_everything.dll> [trials]")
        return 2
    dll = os.path.abspath(argv[1])
    trials = int(argv[2]) if len(argv) > 2 else TRIALS
    if not os.path.exists(dll):
        print("DLL not found: %s" % dll)
        return 2

    boot(dll)
    print("DLL: %s" % dll)
    print("trials: %d per VFS, kill after %d uncommitted rows" % (trials, KILL_AFTER))
    results = {}
    for mode in ("enc", "plain"):
        print("[%s VFS]" % mode)
        ok = 0
        for t in range(1, trials + 1):
            try:
                if run_trial(dll, mode, t):
                    ok += 1
            except Exception:
                print("  [%s trial %d] FAIL (harness error)" % (mode, t))
                for line in traceback.format_exc().rstrip().splitlines():
                    print("      " + line)
        results[mode] = ok
        print("[%s VFS] %d/%d PASS" % (mode, ok, trials))

    print("summary: enc %d/%d, plain %d/%d"
          % (results["enc"], trials, results["plain"], trials))
    return 0 if all(v == trials for v in results.values()) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
