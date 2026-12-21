"""``sqlite-everything`` SQLite 拡張の Python バインディング。

Rust で実装されたローダブル SQLite 拡張 (``sqlite_everything.dll`` /
``.so`` / ``.dylib``) を Python の :mod:`sqlite3` 接続にロードするための
小さなヘルパーを提供します。

使用例::

    import sqlite_everything as sx

    con = sx.connect()
    con.execute("select slugify('Hello, World!')").fetchone()[0]
    # -> 'hello-world'

    # 既存の接続にロードする場合
    import sqlite3
    con2 = sqlite3.connect(":memory:")
    sx.load(con2, "/path/to/sqlite_everything.dll")

``path`` を省略した場合の共有ライブラリ探索順:

1. 引数 ``path`` (ファイル、またはライブラリを置いたディレクトリ)
2. 環境変数 ``SQLEXT_LIB``
3. パッケージ内の ``data/sqlite_everything.<platform suffix>``
   (``.dll`` / ``.so`` / ``.dylib``)

このパッケージはネイティブコードを含むため、ビルドした wheel は
プラットフォームごとに異なります。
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

#: SQLite のローダブル拡張として扱う拡張子。
_EXTENSION_SUFFIXES = (".dll", ".so", ".dylib")

#: 共有ライブラリのベース名（Unix では "lib" 接頭辞が付くことがある）。
_LIBRARY_STEMS = ("sqlite_everything", "libsqlite_everything")


def _platform_suffix() -> str:
    """実行中のプラットフォームで使われる共有ライブラリの拡張子を返す。"""
    if sys.platform.startswith(("win", "cygwin")):
        return ".dll"
    if sys.platform == "darwin":
        return ".dylib"
    return ".so"


def _with_platform_suffix(path: Path, suffix: str) -> Path:
    """拡張子の無いパスにプラットフォームの拡張子を補う。

    補ったファイルが存在しない場合は、SQLite 側の探索に任せて
    元のパスをそのまま返す。
    """
    if path.suffix:
        return path
    candidate = path.with_name(path.name + suffix)
    return candidate if candidate.exists() else path


def _resolve_library(path: Optional[_PathType] = None) -> Path:
    """共有ライブラリの実パスを決める。

    明示指定 -> 環境変数 -> パッケージ同梱データ、の順に探索する。

    Args:
        path: ライブラリ本体、またはライブラリが置かれたディレクトリ。

    Returns:
        共有ライブラリのパス。

    Raises:
        RuntimeError: 同梱ライブラリが見つからない場合。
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
    """``sqlite3.Connection`` であることを検証して返す。"""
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
    """共有ライブラリを既存の接続にロードする。

    一時的に ``enable_load_extension(True)`` にし、ロード後は必ず
    ``enable_load_extension(False)`` に戻します。

    Args:
        connection: 拡張をロードする :class:`sqlite3.Connection`。
        path: 共有ライブラリのパス、またはそれが置かれたディレクトリ。
            省略時は環境変数 ``SQLEXT_LIB``、次にパッケージ同梱の
            ``data/sqlite_everything.<suffix>`` を探します。

    Returns:
        拡張をロードした ``connection`` 自体（チェーン用）。

    Raises:
        TypeError: ``connection`` が :class:`sqlite3.Connection` でない場合。
        RuntimeError: ライブラリが見つからない、またはロードに失敗した場合。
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
    """接続を開き、sqlite-everything をロードして返す便利関数。

    Args:
        database: :func:`sqlite3.connect` に渡すデータベース名・パス。
            デフォルトは ``":memory:"``。
        path: 共有ライブラリのパス（:func:`load` 参照）。省略可。
        **connect_kwargs: ``timeout`` や ``check_same_thread`` など、
            :func:`sqlite3.connect` にそのまま渡す追加引数。

    Returns:
        拡張ロード済みの :class:`sqlite3.Connection`。

    Raises:
        RuntimeError: 拡張のロードに失敗した場合（接続は閉じられます）。
        sqlite3.Error: 接続自体を開けなかった場合。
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
    """素の SQLite 接続が最初から持つ関数キー ``(name, type, narg)`` を返す。

    FTS5 や rtree など SQLite 自身が実行時に登録する関数は
    ``PRAGMA function_list`` 上で ``builtin = 0`` と表示されるため、
    それらを独自関数と誤認しないようベースラインとして差分を取る。
    結果はプロセス内で一度だけ計算してキャッシュする。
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
    """接続に登録されている独自関数の名前を返す。

    ``PRAGMA function_list`` (SQLite 3.38 以降) を読み、素の SQLite 接続の
    ベースライン（FTS5・rtree などの SQLite 自身の関数を含む）との差分を
    ソートして返します。古い SQLite では ``sx_help()`` の出力を解析する
    フォールバックを使います。

    Args:
        connection: 調べる :class:`sqlite3.Connection`。

    Returns:
        関数名のリスト（重複なし・昇順）。sqlite-everything が未ロードの
        場合は空リスト（または他のアプリケーション定義関数のみ）。

    Raises:
        TypeError: ``connection`` が :class:`sqlite3.Connection` でない場合。
    """
    _check_connection(connection)

    # 古い SQLite は未知の PRAGMA を黙って無視するため、空結果は
    # 「pragma 非対応」と「関数が無い」の両方を意味しうる。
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
    """``sx_help()`` のテキストから関数名を抽出する（古い SQLite 向け）。"""
    try:
        row = connection.execute("SELECT sx_help()").fetchone()
    except sqlite3.Error as exc:
        raise RuntimeError(
            "独自関数の一覧を取得できませんでした。接続に sqlite-everything が"
            " ロードされているか確認してください。"
        ) from exc

    names = {"sx_help", "sx_version"}
    for line in str(row[0] if row else "").splitlines():
        # "--" 以降はコメント、"(...)" は引数リストや説明文なので除く。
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
