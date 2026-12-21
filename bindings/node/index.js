"use strict";

/**
 * Node.js bindings for sqlite-everything (for better-sqlite3).
 *
 * Small helpers to load the sqlite_everything extension into a
 * better-sqlite3 Database and to list the custom SQL functions it registers.
 *
 * @example
 * const { connect } = require("sqlite-everything");
 * const db = connect(":memory:");
 * db.prepare("select slugify('Hello, World!')").pluck().get(); // => "hello-world"
 */

const path = require("node:path");

/** File name of the extension library bundled with this package. */
const BUNDLED_LIB = "sqlite_everything.dll";

/**
 * Resolve the path of the extension library.
 *
 * Priority:
 * 1. An explicit path argument
 * 2. The `SQLEXT_LIB` environment variable
 * 3. The `sqlite_everything.dll` bundled next to this file
 *
 * @param {string} [libPath] Explicit path of the extension library.
 * @returns {string} The resolved path of the extension library.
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
 * Load the sqlite_everything extension into an existing better-sqlite3 database.
 *
 * If the path is omitted, the `SQLEXT_LIB` environment variable is used, and
 * failing that the bundled `sqlite_everything.dll`. On platforms other than
 * Windows the extension differs, so specify a path via `SQLEXT_LIB` or the
 * second argument.
 *
 * @param {import("better-sqlite3").Database} db Database to load the extension into.
 * @param {string} [libPath] Path of the extension library.
 * @returns {import("better-sqlite3").Database} The same db argument (for chaining).
 * @throws {TypeError} If db is not a better-sqlite3 Database.
 * @throws {Error} If loading the extension fails.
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
 * Open a database and load the sqlite_everything extension.
 *
 * If `filename` is omitted, an in-memory database (`:memory:`) is opened.
 * If loading the extension fails, the opened database is closed and the
 * exception is rethrown.
 *
 * @param {string} [filename=":memory:"] Path of the database file.
 * @param {string} [libPath] Path of the extension library (same resolution order as {@link load} when omitted).
 * @returns {import("better-sqlite3").Database} Database with the extension loaded.
 * @throws {Error} If better-sqlite3 is not installed, or if loading fails.
 *
 * @example
 * const { connect } = require("sqlite-everything");
 * const db = connect(":memory:");
 * db.prepare("select dec_add('0.1', '0.2', 2)").pluck().get(); // => "0.30"
 */
function connect(filename = ":memory:", libPath) {
  // peerDependency, so load it only when connect is used.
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
 * Get the names of the custom SQL functions registered on a connection from `pragma_function_list`.
 *
 * Excludes SQLite built-in functions (`builtin = 1`) and returns the names of
 * functions registered by extensions or the application (`builtin = 0`),
 * deduplicated (same name with different argument counts) and sorted
 * ascending. Note that this includes functions from extensions other than
 * sqlite_everything as well as user-defined functions.
 *
 * @param {import("better-sqlite3").Database} db Database to inspect.
 * @returns {string[]} Sorted array of custom function names.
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
