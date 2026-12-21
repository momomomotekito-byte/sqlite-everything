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

def run_block(block):
    """Execute one fenced SQL block in order and check `-- result` comments.

    Returns `(checked, bad)`. Lines that cannot be executed (placeholders, CLI
    commands) end the block's checking but keep what was verified so far.
    """
    work = sqlite3.connect(":memory:")
    work.enable_load_extension(True)
    work.load_extension(DLL)
    work.enable_load_extension(False)
    checked = 0
    bad = []
    index = 0
    try:
        while index < len(block):
            raw = block[index].strip()
            index += 1
            if not raw or raw.startswith("--"):
                continue
            code, _, expected = raw.partition(" -- ")
            if not expected and index < len(block):
                follower = block[index].strip()
                if follower.startswith("-- ") and not follower.startswith("-- -"):
                    expected = follower[3:]
                    index += 1
            if any(mark in code for mark in ("?", "…", "...", "<", "N)")):
                break
            selects = code.lstrip().lower().startswith(("select", "with"))
            try:
                if selects:
                    rows = work.execute(code).fetchall()
                else:
                    # Setup lines may hold several statements (DDL + inserts).
                    work.executescript(code)
                    rows = []
            except sqlite3.Error:
                break
            if not (expected and selects and rows and len(rows[0]) == 1):
                continue
            values = [row[0] for row in rows]
            got = values[0]
            candidates = [str(values[0]), ", ".join(str(v) for v in values)]
            # Multi-line or structured results are compared elsewhere.
            if expected.startswith(("{", "[")):
                continue
            checked += 1
            if expected not in candidates and not any(same(expected, c) for c in candidates):
                bad.append((code, expected, got))
        return (checked, bad)
    finally:
        work.close()


print(f"table examples checked: {checked}  skipped: {skipped}  mismatched: {len(bad)}")
for name, number, expr, expected, got in bad[:40]:
    print(f"  {name}:{number}  {expr}")
    print(f"      expected {expected!r}  got {got!r}")

# Second pass: execute the SQL fenced code blocks in order, checking the
# `-- result` comments of select lines.
block_checked = 0
block_bad = []
for name in ("README.md", os.path.join("docs", "API.md")):
    path = os.path.join(ROOT, name)
    lines = open(path, encoding="utf-8").read().splitlines()
    in_fence = False
    language = ""
    block = []
    start = 0
    for number, line in enumerate(lines + ["```"], 1):
        stripped = line.strip()
        if stripped.startswith("```"):
            if in_fence:
                if language in ("", "sql", "SQL"):
                    checked_here, bad_here = run_block(block)
                    block_checked += checked_here
                    block_bad.extend(
                        (name, start, expr, expected, got)
                        for expr, expected, got in bad_here
                    )
                block = []
            else:
                language = stripped[3:].strip()
            in_fence = not in_fence
            start = number
            continue
        if in_fence:
            block.append(line)

print(f"code block examples checked: {block_checked}  mismatched: {len(block_bad)}")
for name, number, expr, expected, got in block_bad[:40]:
    print(f"  {name}:{number}  {expr}")
    print(f"      expected {expected!r}  got {got!r}")
sys.exit(1 if bad or block_bad else 0)


# Second pass: execute the SQL fenced code blocks in order, checking the
# `-- result` comments of select lines.
block_checked = 0
block_skipped = 0
block_bad = []
for name in ("README.md", os.path.join("docs", "API.md")):
    path = os.path.join(ROOT, name)
    lines = open(path, encoding="utf-8").read().splitlines()
    in_fence = False
    block = []
    start = 0
    for number, line in enumerate(lines + ["```"], 1):
        stripped = line.strip()
        if stripped.startswith("```"):
            if in_fence:
                outcome = run_block(block)
                if outcome is None:
                    block_skipped += len(block)
                else:
                    checked_here, bad_here = outcome
                    block_checked += checked_here
                    block_bad.extend((name, start, expr, expected, got)
                                     for expr, expected, got in bad_here)
                block = []
            in_fence = not in_fence
            start = number
            continue
        if in_fence:
            block.append(line)

print(f"code blocks checked: {block_checked}  skipped lines: {block_skipped}  mismatched: {len(block_bad)}")
for name, number, expr, expected, got in block_bad[:40]:
    print(f"  {name}:{number}  {expr}")
    print(f"      expected {expected!r}  got {got!r}")
sys.exit(1 if bad or block_bad else 0)
