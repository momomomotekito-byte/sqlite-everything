"""Build a platform wheel for the sqlite-everything Python package.

The package has no Python C extension: it ships the compiled SQLite
extension (DLL / .so / .dylib) as package data and a pure-Python loader, so
the wheel is tagged ``py3-none-<platform>``.

Usage:
  python tools/make_wheel.py <path-to-compiled-extension> [--out dist]

The output is written to ``bindings/python/dist`` by default.
"""
import argparse
import base64
import hashlib
import os
import platform
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PACKAGE = ROOT / "bindings" / "python" / "sqlite_everything"
DIST = ROOT / "bindings" / "python" / "dist"

NAME = "sqlite-everything"
MODULE = "sqlite_everything"
VERSION = "0.1.0"
SUMMARY = "Python loader for the sqlite-everything SQLite extension (926 functions, vector and column-store virtual tables)."


def library_name() -> str:
    if sys.platform.startswith(("win", "cygwin")):
        return "sqlite_everything.dll"
    if sys.platform == "darwin":
        return "libsqlite_everything.dylib"
    return "libsqlite_everything.so"


def platform_tag() -> str:
    machine = platform.machine().lower()
    if sys.platform.startswith(("win", "cygwin")):
        arch = "amd64" if machine in ("amd64", "x86_64") else (
            "arm64" if machine in ("arm64", "aarch64") else machine
        )
        return f"win_{arch}"
    if sys.platform == "darwin":
        if machine in ("arm64", "aarch64"):
            return "macosx_11_0_arm64"
        return "macosx_10_9_x86_64"
    arch = "aarch64" if machine in ("arm64", "aarch64") else "x86_64"
    return f"manylinux_2_17_{arch}"


def digest(data: bytes) -> str:
    return "sha256=" + base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()


def record_line(path: str, data: bytes | None) -> str:
    if data is None:
        return f"{path},,"
    return f"{path},{digest(data)},{len(data)}"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", help="compiled SQLite extension (dll/so/dylib)")
    parser.add_argument("--out", default=str(DIST), help="output directory")
    args = parser.parse_args()

    library = Path(args.library).resolve()
    if not library.is_file():
        print(f"library not found: {library}")
        return 1
    init = PACKAGE / "__init__.py"
    if not init.is_file():
        print(f"package init not found: {init}")
        return 1

    tag = platform_tag()
    dist_info = f"{MODULE}-{VERSION}.dist-info"
    wheel_name = f"{MODULE}-{VERSION}-py3-none-{tag}.whl"
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    wheel_path = out_dir / wheel_name

    library_data = library.read_bytes()
    init_data = init.read_bytes()
    entries = {
        f"{MODULE}/__init__.py": init_data,
        f"{MODULE}/data/{library_name()}": library_data,
        f"{dist_info}/METADATA": (
            "Metadata-Version: 2.1\n"
            f"Name: {NAME}\n"
            f"Version: {VERSION}\n"
            f"Summary: {SUMMARY}\n"
            "License: MIT\n"
            "Requires-Python: >=3.9\n"
            "Classifier: Programming Language :: Python :: 3\n"
            "Classifier: Topic :: Database\n"
            "Description-Content-Type: text/markdown\n"
            "\n"
            "```python\n"
            "import sqlite_everything as sx\n"
            "con = sx.connect()\n"
            "con.execute(\"select slugify('Hello, World!')\").fetchone()[0]  # hello-world\n"
            "```\n"
        ).encode(),
        f"{dist_info}/WHEEL": (
            "Wheel-Version: 1.0\n"
            "Generator: sqlite-everything make_wheel\n"
            "Root-Is-Purelib: false\n"
            f"Tag: py3-none-{tag}\n"
        ).encode(),
    }
    record = [record_line(name, data) for name, data in entries.items()]
    record.append(f"{dist_info}/RECORD,,")
    entries[f"{dist_info}/RECORD"] = ("\n".join(record) + "\n").encode()

    with zipfile.ZipFile(wheel_path, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data in entries.items():
            info = zipfile.ZipInfo(name)
            info.external_attr = 0o644 << 16
            archive.writestr(info, data)

    print(f"wrote {wheel_path}")
    print(f"  library: {library.name} ({len(library_data)} bytes)")
    print(f"  tag: py3-none-{tag}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
