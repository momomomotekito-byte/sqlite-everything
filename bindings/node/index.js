"use strict";

/**
 * sqlite-everything の Node.js バインディング（better-sqlite3 用）。
 *
 * better-sqlite3 の Database に sqlite_everything 拡張をロードし、
 * 拡張が登録した独自 SQL 関数の一覧を取得するための小さなヘルパー群。
 *
 * @example
 * const { connect } = require("sqlite-everything");
 * const db = connect(":memory:");
 * db.prepare("select slugify('Hello, World!')").pluck().get(); // => "hello-world"
 */

const path = require("node:path");

/** このパッケージに同梱される拡張ライブラリのファイル名。 */
const BUNDLED_LIB = "sqlite_everything.dll";

/**
 * 拡張ライブラリのパスを解決する。
 *
 * 優先順位:
 * 1. 引数で明示されたパス
 * 2. 環境変数 `SQLEXT_LIB`
 * 3. このファイルと同じディレクトリに同梱された `sqlite_everything.dll`
 *
 * @param {string} [libPath] 明示的な拡張ライブラリのパス。
 * @returns {string} 解決済みの拡張ライブラリのパス。
 */
function resolveLibPath(libPath) {
  if (libPath) {
    return libPath;
  }
  if (process.env.SQLEXT_LIB) {
    return process.env.SQLEXT_LIB;
  }
  return path.join(__dirname, BUNDLED_LIB);
}

/**
 * 既存の better-sqlite3 データベースに sqlite_everything 拡張をロードする。
 *
 * パスを省略した場合は `SQLEXT_LIB` 環境変数、それも無ければ同梱の
 * `sqlite_everything.dll` が使われる。Windows 以外のプラットフォームでは
 * 拡張子が異なるため、`SQLEXT_LIB` か第2引数でパスを指定すること。
 *
 * @param {import("better-sqlite3").Database} db 拡張をロードするデータベース。
 * @param {string} [libPath] 拡張ライブラリのパス。
 * @returns {import("better-sqlite3").Database} 引数の db をそのまま返す（チェーン用）。
 * @throws {TypeError} db が better-sqlite3 の Database ではない場合。
 * @throws {Error} 拡張のロードに失敗した場合。
 *
 * @example
 * const Database = require("better-sqlite3");
 * const { load } = require("sqlite-everything");
 * const db = load(new Database(":memory:"));
 */
function load(db, libPath) {
  if (!db || typeof db.loadExtension !== "function") {
    throw new TypeError("load(db, path): db は better-sqlite3 の Database を指定してください");
  }
  db.loadExtension(resolveLibPath(libPath));
  return db;
}

/**
 * データベースを開いて sqlite_everything 拡張をロードする。
 *
 * `filename` を省略するとインメモリデータベース（`:memory:`）を開く。
 * 拡張のロードに失敗した場合は、開いたデータベースを閉じてから例外を投げ直す。
 *
 * @param {string} [filename=":memory:"] データベースファイルのパス。
 * @param {string} [libPath] 拡張ライブラリのパス（省略時は {@link load} と同じ解決順）。
 * @returns {import("better-sqlite3").Database} 拡張ロード済みのデータベース。
 * @throws {Error} better-sqlite3 が導入されていない場合、またはロードに失敗した場合。
 *
 * @example
 * const { connect } = require("sqlite-everything");
 * const db = connect(":memory:");
 * db.prepare("select dec_add('0.1', '0.2', 2)").pluck().get(); // => "0.30"
 */
function connect(filename = ":memory:", libPath) {
  // peerDependency なので、connect を使うときだけ読み込む。
  const Database = require("better-sqlite3");
  const db = new Database(filename);
  try {
    load(db, libPath);
  } catch (err) {
    db.close();
    throw err;
  }
  return db;
}

/**
 * 接続に登録されている独自 SQL 関数名を `pragma_function_list` から取得する。
 *
 * SQLite 組み込み関数（`builtin = 1`）を除いた、拡張やアプリケーションが
 * 登録した関数（`builtin = 0`）の名前を、重複（引数の個数違い）を除いて
 * 昇順で返す。sqlite_everything 以外の拡張やユーザー定義関数も含まれる点に注意。
 *
 * @param {import("better-sqlite3").Database} db 対象のデータベース。
 * @returns {string[]} 独自関数名のソート済み配列。
 *
 * @example
 * const { connect, functions } = require("sqlite-everything");
 * const names = functions(connect(":memory:"));
 * names.includes("slugify"); // => true
 */
function functions(db) {
  const rows = db
    .prepare(
      "SELECT DISTINCT name FROM pragma_function_list " +
        "WHERE builtin = 0 AND name IS NOT NULL ORDER BY name"
    )
    .all();
  return rows.map((row) => row.name);
}

module.exports = {
  load,
  connect,
  functions,
};
