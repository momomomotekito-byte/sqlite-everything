"""Execute the SQL examples embedded in docs/API.md and README.md.

Every table row of the form `fn(args)` | `expr` -> `expected` is run against
the built extension and compared with the documented result. Mismatches are
printed with the file and line so the documentation can be corrected.

Usage:
  python test/verify_doc_examples.py [path-to-extension]
"""
import os
import re
import sqlite3
import sys

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# `fn(args)` | `expr` -> `expected` | (API.md)
ARROW = re.compile(r"^\|\s*`([^`]+)`\s*\|\s*`([^`]+)`\s*→\s*`([^`]*)`")
# `fn(args)` | `expr` | `expected` | (README.md)
THREE = re.compile(r"^\|\s*`([^`]+)`\s*\|\s*`([^`]+)`\s*\|\s*`([^`]+)`\s*\|")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)


def run(expr):
    sql = expr if re.match(r"\s*(select|with)\b", expr, re.IGNORECASE) else f"select {expr}"
    row = con.execute(sql).fetchone()
    if row is None:
        return None
    if len(row) == 1:
        return row[0]
    return ",".join("" if value is None else str(value) for value in row)


def same(expected, got):
    if got is None:
        return expected.strip().upper() == "NULL"
    text = str(got)
    if text == expected:
        return True
    try:
        # The docs round floats for readability: compare at the documented
        # number of decimals.
        decimals = len(expected.split(".")[1]) if "." in expected else 0
        return round(float(text), decimals) == float(expected)
    except (ValueError, IndexError):
        return False


checked = 0
skipped = 0
bad = []
for name in ("README.md", os.path.join("docs", "API.md")):
    path = os.path.join(ROOT, name)
    for number, line in enumerate(open(path, encoding="utf-8"), 1):
        match = ARROW.match(line) or THREE.match(line)
        if not match:
            continue
        expr, expected = match.group(2), match.group(3)
        # Markdown tables escape a literal pipe as \|.
        expr = expr.replace("\\|", "|")
        expected = expected.replace("\\|", "|")
        # Placeholders and truncated results cannot be executed verbatim.
        if any(mark in expr or mark in expected for mark in ("…", "...", "<", "?", "N)")):
            skipped += 1
            continue
        if "\n" in expected:
            skipped += 1
            continue
        try:
            got = run(expr)
        except sqlite3.Error as exc:
            bad.append((name, number, expr, expected, f"ERROR {exc}"))
            continue
        checked += 1
        if not same(expected, got):
            bad.append((name, number, expr, expected, got))

print(f"checked: {checked}  skipped: {skipped}  mismatched: {len(bad)}")
for name, number, expr, expected, got in bad[:40]:
    print(f"  {name}:{number}  {expr}")
    print(f"      expected {expected!r}  got {got!r}")
sys.exit(1 if bad else 0)
