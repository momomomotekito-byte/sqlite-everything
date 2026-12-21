"""Generate docs/FUNCTIONS.md from a built extension.

Usage: python tools/gen_functions_doc.py [path-to-extension]
"""
import collections
import os
import sqlite3
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LIB = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)

host = set(r[0] for r in sqlite3.connect(":memory:").execute("select name from pragma_function_list"))
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(LIB)
con.enable_load_extension(False)
custom = sorted(r[0] for r in con.execute("select distinct name from pragma_function_list") if r[0] not in host)

groups = collections.defaultdict(list)
for name in custom:
    key = name.split("_")[0] if "_" in name else name
    groups[key].append(name)

lines = [
    "# Function reference",
    "",
    f"Auto-generated from `{os.path.basename(LIB)}` by `tools/gen_functions_doc.py`.",
    f"Total custom functions: **{len(custom)}**.",
    "",
]
for key in sorted(groups):
    lines.append(f"## {key} ({len(groups[key])})")
    lines.append("")
    lines.append(", ".join(f"`{n}`" for n in groups[key]))
    lines.append("")

out = os.path.join(ROOT, "docs", "FUNCTIONS.md")
with open(out, "w", encoding="utf-8") as f:
    f.write("\n".join(lines))
print(f"wrote {out}: {len(custom)} functions in {len(groups)} groups")
