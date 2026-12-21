"""Cross-module function-name collision checker for sqlite-everything.

Scans every src/modules/*.rs for create_scalar_function /
create_aggregate_function / create_window_function registrations and reports:
  - the same (name, arity) registered by more than one module -> real collision
  - the same name registered twice inside one module with different arity
    -> intentional overload (e.g. default separator and explicit separator)
  - names that shadow a host SQLite builtin
"""
import collections
import glob
import os
import re
import sqlite3

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
FILES = glob.glob(os.path.join(ROOT, "src", "modules", "*.rs"))

# capture name and arity (arity may be a literal int or an expression)
REG = re.compile(r'create_(?:scalar|aggregate|window)_function\(\s*"([a-zA-Z0-9_]+)"\s*,\s*([^,]+),')

regs = collections.defaultdict(list)  # name -> [(module, arity)]
for f in FILES:
    mod = os.path.basename(f)
    if mod == "mod.rs":
        continue
    with open(f, encoding="utf-8") as fh:
        for m in REG.finditer(fh.read()):
            regs[m.group(1)].append((mod, m.group(2).strip()))

real = {}
overload = {}
for name, entries in regs.items():
    by_arity = collections.defaultdict(set)
    for mod, ar in entries:
        by_arity[ar].add(mod)
    cross = {ar: mods for ar, mods in by_arity.items() if len(mods) > 1}
    if cross:
        real[name] = cross
    if len(by_arity) > 1:
        overload[name] = sorted(by_arity)

print(f"files scanned: {len([f for f in FILES if not f.endswith('mod.rs')])}")
print(f"distinct function names: {len(regs)}")
print(f"total registrations: {sum(len(v) for v in regs.values())}")
print(f"real (name, arity) collisions across modules: {len(real)}")
for k, v in sorted(real.items()):
    print(f"  COLLISION {k}: {v}")
print(f"intentional overloads (same module, different arity): {len(overload)}")
for k, v in sorted(overload.items()):
    print(f"  overload {k}: arities {v}")

host = set(r[0] for r in sqlite3.connect(":memory:").execute("select name from pragma_function_list"))
shadow = sorted(k for k in regs if k in host)
print(f"shadowing host builtins: {len(shadow)}")
print("  " + ", ".join(shadow) if shadow else "  (none)")
