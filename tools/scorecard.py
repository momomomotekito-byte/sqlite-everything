"""Evidence-based scorecard for sqlite-everything.

Only reports measured facts (never invented scores), mapped to the audit
criteria: coverage, depth, quality, structure, performance, efficiency,
extensibility, stability, onboarding.

Usage:
  python tools/scorecard.py [--lib PATH] [--bench] [--json]
"""
import argparse
import glob
import json
import os
import sqlite3
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_LIB = os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)


def load(lib):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(lib)
    con.enable_load_extension(False)
    return con


def run(cmd):
    p = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    tail = (p.stdout or "").strip().splitlines()
    return p.returncode, tail[-1] if tail else (p.stderr or "")[:200]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--lib", default=DEFAULT_LIB)
    ap.add_argument("--bench", action="store_true", help="also run bench_compare (slow)")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args()

    if not os.path.exists(a.lib):
        sys.exit(f"extension not found: {a.lib} (build it first)")

    con = load(a.lib)
    host = set(r[0] for r in sqlite3.connect(":memory:").execute("select name from pragma_function_list"))
    functions = sorted(r[0] for r in con.execute("select distinct name from pragma_function_list") if r[0] not in host)
    collations = [r[0] for r in con.execute("pragma collation_list")]
    modules = [r[0] for r in con.execute("pragma module_list")]

    module_files = [f for f in glob.glob(os.path.join(ROOT, "src", "modules", "*.rs")) if not f.endswith("mod.rs")]
    src_lines = sum(sum(1 for _ in open(f, encoding="utf-8", errors="ignore")) for f in module_files)

    checks = {}
    for script in ("test/test_all.py", "test/test_modules.py"):
        path = os.path.join(ROOT, script)
        if os.path.exists(path):
            checks[script] = run([sys.executable, path, a.lib])

    facts = {
        "extension": os.path.basename(a.lib),
        "functions": len(functions),
        "module_files": len(module_files),
        "module_source_lines": src_lines,
        "collations": collations,
        "modules_vtab": modules,
        "tests": {k: {"exit": v[0], "summary": v[1]} for k, v in checks.items()},
    }
    if a.bench:
        sqlean = os.path.join(os.environ.get("TEMP", ""), "opencode", "extbench", "sqlean", "sqlean.dll")
        if os.path.exists(sqlean):
            facts["bench_vs_sqlean"] = run(
                [sys.executable, "tools/bench_compare.py"])[1]
        else:
            facts["bench_vs_sqlean"] = "not measured (sqlean DLL not found)"

    if a.json:
        print(json.dumps(facts, ensure_ascii=False, indent=1))
        return

    print("# scorecard (measured facts)")
    print(f"- extension: {facts['extension']}")
    print(f"- coverage: {facts['functions']} functions, {facts['module_files']} module files, "
          f"{facts['module_source_lines']} source lines")
    print(f"- extension points: collations={len(collations) - 3} custom, vtab modules={modules}")
    for k, v in facts["tests"].items():
        print(f"- {k}: exit={v['exit']} ({v['summary']})")
    if "bench_vs_sqlean" in facts:
        print(f"- bench vs sqlean: {facts['bench_vs_sqlean']}")
    print("- not measured here: memory use, long-run stability, cross-platform runtime")


if __name__ == "__main__":
    main()
