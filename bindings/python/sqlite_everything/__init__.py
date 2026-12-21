"""Python bindings for the ``sqlite-everything`` SQLite extension.

Provides small helpers for loading the Rust-implemented loadable SQLite
extension (``sqlite_everything.dll`` / ``.so`` / ``.dylib``) into a Python
:mod:`sqlite3` connection.

Example::

    import sqlite_everything as sx

    con = sx.connect()
    con.execute("select slugify('Hello, World!')").fetchone()[0]
    # -> 'hello-world'

    # Loading into an existing connection
    import sqlite3
    con2 = sqlite3.connect(":memory:")
    sx.load(con2, "/path/to/sqlite_everything.dll")

Shared library search order when ``path`` is omitted:

1. The ``path`` argument (a file, or a directory containing the library)
2. The ``SQLEXT_LIB`` environment variable
3. ``data/sqlite_everything.<platform suffix>`` inside the package
   (``.dll`` / ``.so`` / ``.dylib``)

Because this package contains native code, the built wheel differs per
platform.
"""

from __future__ import annotations

import os
import sqlite3
import sys
from pathlib import Path
from typing import Any, List, Optional, Union

__version__ = "0.1.0"

__all__ = ["__version__", "connect", "functions", "load"]

_PathType = Union[str, os.PathLike]

#: File extensions treated as SQLite loadable extensions.
_EXTENSION_SUFFIXES = (".dll", ".so", ".dylib")

#: Base names of the shared library (Unix may add a "lib" prefix).
_LIBRARY_STEMS = ("sqlite_everything", "libsqlite_everything")


def _platform_suffix() -> str:
    """Return the shared library extension used on the running platform."""
    if sys.platform.startswith(("win", "cygwin")):
        return ".dll"
    if sys.platform == "darwin":
        return ".dylib"
    return ".so"


def _with_platform_suffix(path: Path, suffix: str) -> Path:
    """Append the platform extension to a path that has no extension.

    If the resulting file does not exist, return the original path and let
    SQLite's own search handle it.
    """
    if path.suffix:
        return path
    candidate = path.with_name(path.name + suffix)
    return candidate if candidate.exists() else path


def _resolve_library(path: Optional[_PathType] = None) -> Path:
    """Determine the actual path of the shared library.

    Search order: explicit argument -> environment variable -> data bundled
    with the package.

    Args:
        path: The library itself, or the directory containing it.

    Returns:
        The path of the shared library.

    Raises:
        RuntimeError: If the bundled library cannot be found.
    """
    suffix = _platform_suffix()

    if path is not None:
        candidate = Path(path)
        if candidate.is_dir():
            for stem in _LIBRARY_STEMS:
                for name in (stem + suffix, stem):
                    inner = candidate / name
                    if inner.is_file():
                        return inner
            return candidate / ("sqlite_everything" + suffix)
        return _with_platform_suffix(candidate, suffix)

    env_path = os.environ.get("SQLEXT_LIB")
    if env_path:
        return _with_platform_suffix(Path(env_path), suffix)

    data_dir = Path(__file__).resolve().parent / "data"
    preferred = data_dir / ("sqlite_everything" + suffix)
    if preferred.is_file():
        return preferred
    for stem in _LIBRARY_STEMS:
        for candidate in sorted(data_dir.glob(stem + ".*")):
            if candidate.suffix in _EXTENSION_SUFFIXES:
                return candidate

    raise RuntimeError(
        "sqlite-everything の共有ライブラリが見つかりません。"
        f"'{suffix}' を探索しました: {preferred}。"
        "path 引数または環境変数 SQLEXT_LIB で明示的に指定するか、"
        "パッケージの data ディレクトリにライブラリを配置してください。"
    )


def _check_connection(connection: object) -> sqlite3.Connection:
    """Validate that the value is a ``sqlite3.Connection`` and return it."""
    if not isinstance(connection, sqlite3.Connection):
        raise TypeError(
            "connection には sqlite3.Connection を指定してください"
            f" (指定された型: {type(connection).__name__})。"
        )
    return connection


def load(
    connection: sqlite3.Connection,
    path: Optional[_PathType] = None,
) -> sqlite3.Connection:
    """Load the shared library into an existing connection.

    Temporarily enables ``enable_load_extension(True)`` and always restores
    ``enable_load_extension(False)`` after loading.

    Args:
        connection: The :class:`sqlite3.Connection` to load the extension into.
        path: The path of the shared library, or the directory containing it.
            When omitted, the ``SQLEXT_LIB`` environment variable is checked
            first, then the bundled ``data/sqlite_everything.<suffix>``.

    Returns:
        The ``connection`` itself with the extension loaded (for chaining).

    Raises:
        TypeError: If ``connection`` is not a :class:`sqlite3.Connection`.
        RuntimeError: If the library cannot be found or fails to load.
    """
    _check_connection(connection)
    library = _resolve_library(path)

    if not hasattr(connection, "enable_load_extension"):
        raise RuntimeError(
            "この Python の sqlite3 モジュールは拡張のロードに対応していません"
            " (SQLITE_OMIT_LOAD_EXTENSION 付きでビルドされている可能性があります)。"
        )

    try:
        connection.enable_load_extension(True)
        try:
            connection.load_extension(str(library))
        finally:
            connection.enable_load_extension(False)
    except (sqlite3.Error, OSError) as exc:
        raise RuntimeError(
            "sqlite-everything の共有ライブラリをロードできませんでした: "
            f"{library} ({exc})"
        ) from exc

    return connection


def connect(
    database: _PathType = ":memory:",
    path: Optional[_PathType] = None,
    **connect_kwargs: Any,
) -> sqlite3.Connection:
    """Convenience function that opens a connection, loads sqlite-everything, and returns it.

    Args:
        database: Database name or path passed to :func:`sqlite3.connect`.
            Defaults to ``":memory:"``.
        path: Path of the shared library (see :func:`load`). Optional.
        **connect_kwargs: Extra arguments such as ``timeout`` or
            ``check_same_thread`` passed straight to :func:`sqlite3.connect`.

    Returns:
        A :class:`sqlite3.Connection` with the extension loaded.

    Raises:
        RuntimeError: If loading the extension fails (the connection is closed).
        sqlite3.Error: If the connection itself cannot be opened.
    """
    connection = sqlite3.connect(database, **connect_kwargs)
    try:
        load(connection, path)
    except BaseException:
        connection.close()
        raise
    return connection


_BASELINE_FUNCTIONS: Optional[set] = None


def _baseline_functions() -> set:
    """Return the function keys ``(name, type, narg)`` that a bare SQLite connection has from the start.

    Functions that SQLite itself registers at runtime, such as FTS5 or rtree,
    show up as ``builtin = 0`` in ``PRAGMA function_list``; take the
    difference against this baseline so they are not mistaken for
    extension-provided functions. The result is computed once per process and
    cached.
    """
    global _BASELINE_FUNCTIONS
    if _BASELINE_FUNCTIONS is None:
        baseline = sqlite3.connect(":memory:")
        try:
            _BASELINE_FUNCTIONS = {
                (str(row[0]), row[2], row[4])
                for row in baseline.execute("PRAGMA function_list").fetchall()
            }
        finally:
            baseline.close()
    return _BASELINE_FUNCTIONS


def functions(connection: sqlite3.Connection) -> List[str]:
    """Return the names of the custom functions registered on a connection.

    Reads ``PRAGMA function_list`` (SQLite 3.38 or later) and returns the
    sorted difference against the baseline of a bare SQLite connection
    (including SQLite's own functions such as FTS5 and rtree). On older
    SQLite versions it falls back to parsing the output of ``sx_help()``.

    Args:
        connection: The :class:`sqlite3.Connection` to inspect.

    Returns:
        A list of function names (deduplicated, ascending). If
        sqlite-everything is not loaded, the list is empty (or contains only
        other application-defined functions).

    Raises:
        TypeError: If ``connection`` is not a :class:`sqlite3.Connection`.
    """
    _check_connection(connection)

    # Older SQLite silently ignores unknown PRAGMAs, so an empty result can
    # mean either "pragma not supported" or "no functions".
    rows = connection.execute("PRAGMA function_list").fetchall()
    if not rows:
        try:
            connection.execute("SELECT sx_help()").fetchone()
        except sqlite3.Error:
            return []
        return _functions_from_help(connection)

    baseline = _baseline_functions()
    names = {
        str(row[0])
        for row in rows
        if (str(row[0]), row[2], row[4]) not in baseline
        and not str(row[0]).startswith("sqlite_")
    }
    return sorted(names)


def _functions_from_help(connection: sqlite3.Connection) -> List[str]:
    """Extract function names from ``sx_help()`` text (for older SQLite)."""
    try:
        row = connection.execute("SELECT sx_help()").fetchone()
    except sqlite3.Error as exc:
        raise RuntimeError(
            "独自関数の一覧を取得できませんでした。接続に sqlite-everything が"
            " ロードされているか確認してください。"
        ) from exc

    names = {"sx_help", "sx_version"}
    for line in str(row[0] if row else "").splitlines():
        # Everything after "--" is a comment; "(...)" is an argument list or
        # description, so drop both.
        line = line.split("--", 1)[0]
        while "(" in line and ")" in line:
            start = line.index("(")
            end = line.index(")", start)
            line = line[:start] + " " + line[end + 1 :]
        for token in line.split():
            if (
                token[:1].isalpha()
                and token.islower()
                and token.replace("_", "").isalnum()
            ):
                names.add(token)
    return sorted(names)
