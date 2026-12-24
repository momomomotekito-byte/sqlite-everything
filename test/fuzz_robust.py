#!/usr/bin/env python3
"""Robustness fuzzer for every registered function.

Usage:
    python test/fuzz_robust.py <path-to-sqlite_everything.dll> [trials] [seed]

For every registered function and arity it calls the function with randomly
chosen hostile arguments (NULL, empty text, malformed JSON, extreme integers,
huge strings, NUL bytes, blobs, ...). SQL errors are expected, but the process
must survive every call, and functions flagged SQLITE_DETERMINISTIC must
return the same value for the same arguments twice.

The script prints one line per unexpected behaviour and "DONE" at the end, so
a crash (missing DONE) identifies the offending function from the last line.
"""

import math
import random
import sqlite3
import sys

DLL = sys.argv[1]
TRIALS = int(sys.argv[2]) if len(sys.argv) > 2 else 20
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else 1

# SQLITE_DETERMINISTIC from sqlite3.h.
DETERMINISTIC = 0x800

CON = sqlite3.connect(":memory:")
CON.enable_load_extension(True)
CON.load_extension(DLL)
CON.enable_load_extension(False)

POOL = [
    None,
    "",
    "x",
    "[]",
    "{}",
    "[1,2,3]",
    "[[1,2],[3,4]]",
    '{"a":1}',
    "[",
    "not json",
    '"unterminated',
    "1:2",
    "999999999999999999999999",
    0,
    -1,
    1,
    2,
    10,
    2**63 - 1,
    -(2**63),
    1e308,
    -1e308,
    3.14159,
    float("nan"),
    float("inf"),
    b"",
    b"\x00\xff",
    "あいう",
    "\x00",
    "a" * 10000,
    "0.0.0.0/0",
    "{}:{}",
]

rows = CON.execute("select name, narg, flags from pragma_function_list where narg >= 0").fetchall()
ARITIES = {}
for name, narg, fl in rows:
    ARITIES.setdefault(name, {})[narg] = ARITIES.get(name, {}).get(narg, 0) | fl

rng = random.Random(SEED)
calls = 0
issues = 0
for name in sorted(ARITIES):
    for narg, fl in sorted(ARITIES[name].items()):
        if narg == 0:
            continue
        placeholders = ",".join("?" * narg)
        sql = f"select {name}({placeholders})"
        for _ in range(TRIALS):
            args = [rng.choice(POOL) for _ in range(narg)]
            print(f"CALL {name}/{narg} {args!r}"[:300], flush=True)
            calls += 1
            try:
                first = CON.execute(sql, args).fetchone()
            except sqlite3.Error:
                continue
            except BaseException as exc:  # noqa: BLE001 - fuzzing
                issues += 1
                print(f"UNEXPECTED {name}/{narg} {args!r}: {exc!r}", flush=True)
                continue
            if fl & DETERMINISTIC:
                try:
                    second = CON.execute(sql, args).fetchone()
                except sqlite3.Error as exc:
                    issues += 1
                    print(f"NONDET-ERROR {name}/{narg} {args!r}: {exc!r}", flush=True)
                    continue
                if first != second:
                    issues += 1
                    print(
                        f"NONDETERMINISTIC {name}/{narg} {args!r}: {first!r} != {second!r}",
                        flush=True,
                    )
            # A REAL result must never be NaN: SQLite converts NaN to NULL, so
            # a NaN (or a textual "nan") escaping a function is a real bug.
            # Infinity IS legitimate in SQLite (e.g. sinh(1e308), exp(1000),
            # 1e308 * 10 all return inf), so it is recorded but not an issue.
            if isinstance(first, tuple) and first:
                value = first[0]
                if isinstance(value, float) and math.isnan(value):
                    issues += 1
                    print(f"NAN {name}/{narg} {args!r}: {value!r}", flush=True)
                elif isinstance(value, str) and value.strip().lower() in ("nan", "-nan"):
                    issues += 1
                    print(f"NAN-TEXT {name}/{narg} {args!r}: {value!r}", flush=True)
                elif isinstance(value, float) and math.isinf(value):
                    print(f"INFO-INF {name}/{narg} {args!r}: {value!r}", flush=True)

print(f"calls: {calls}  issues: {issues}", flush=True)
print("DONE", flush=True)
