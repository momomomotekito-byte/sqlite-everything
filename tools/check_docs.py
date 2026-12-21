"""Check that docs/FUNCTIONS.md lists every function the extension registers.

Compares the extension's functions (DLL minus the functions of a plain SQLite
connection) with the identifiers that appear in the documentation.

Usage:
  python tools/check_docs.py <path-to-sqlite_everything.dll>
"""
import os
import re
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    "target", "release", "sqlite_everything.dll"
)
DOC = os.path.join(os.path.dirname(__file__), "..", "docs", "FUNCTIONS.md")


def function_names(dll=None):
    con = sqlite3.connect(":memory:")
    if dll:
        con.enable_load_extension(True)
        con.load_extension(dll)
        con.enable_load_extension(False)
    names = {row[0] for row in con.execute("select name from pragma_function_list")}
    con.close()
    return names


registered = function_names(DLL) - function_names()
# Only backticked identifiers count as documentation entries, so prose words
# and crate names are not mistaken for functions.
documented = set(re.findall(r"`([a-z][a-z0-9_]{2,})`", open(DOC, encoding="utf-8").read()))

missing = sorted(registered - documented)
# A backticked name that is neither registered nor a plain SQLite builtin.
builtins = function_names()
stale = sorted(
    name for name in documented if name not in registered and name not in builtins
)

print(f"registered: {len(registered)}  documented tokens: {len(documented)}")
print(f"undocumented ({len(missing)}):")
for name in missing:
    print("  ", name)
print(f"documented but not registered ({len(stale)}):")
for name in stale:
    print("  ", name)
sys.exit(1 if missing else 0)
