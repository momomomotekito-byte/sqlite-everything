// Package sqlite_everything provides small helpers for loading the
// sqlite-everything loadable SQLite extension from Go programs that use
// github.com/mattn/go-sqlite3.
//
// The extension is a native shared library (sqlite_everything.dll on Windows,
// sqlite_everything.so on Linux, sqlite_everything.dylib on macOS) that must be
// built before use. SQLite loads extensions per connection, so on a pooled
// *sql.DB every connection needs the extension; Open returns a pool pinned to
// a single loaded connection.
//
// # Build requirements
//
// github.com/mattn/go-sqlite3 uses cgo, so CGO_ENABLED=1 and a C compiler are
// required. Extension loading is compiled in by default and can be removed
// with the sqlite_omit_load_extension build tag. Functions additionally needs
// SQLite's introspection pragmas, enabled in mattn/go-sqlite3 with the
// sqlite_introspect build tag.
package sqlite_everything

import (
	"context"
	"database/sql"
	"errors"
	"fmt"

	sqlite3 "github.com/mattn/go-sqlite3"
)

// EntryPoint is the entry point exported by the sqlite-everything extension.
// It is passed as the second argument of load_extension().
const EntryPoint = "sqlite3_extension_init"

// Load loads the sqlite-everything extension into conn.
//
// It runs the SQL function
//
//	select load_extension(?, ?)
//
// with path as the library path and EntryPoint as the entry point.
//
// The github.com/mattn/go-sqlite3 driver must be built with extension loading
// enabled (the default; the sqlite_omit_load_extension build tag disables it),
// which requires cgo and a C compiler. SQLite disables the load_extension()
// SQL function by default for security reasons, so when the SQL call fails
// Load retries through the driver's (*sqlite3.SQLiteConn).LoadExtension, which
// enables extension loading for the duration of the load.
func Load(conn *sql.Conn, path string) error {
	if conn == nil {
		return errors.New("sqlite-everything: load: nil connection")
	}
	if path == "" {
		return errors.New("sqlite-everything: load: empty extension path")
	}

	ctx := context.Background()
	_, sqlErr := conn.ExecContext(ctx, "select load_extension(?, ?)", path, EntryPoint)
	if sqlErr == nil {
		return nil
	}

	// SQLite keeps the load_extension() SQL function disabled by default.
	// mattn/go-sqlite3 enables it only while its own LoadExtension runs, so
	// fall back to that API instead of giving up.
	rawErr := conn.Raw(func(driverConn any) error {
		c, ok := driverConn.(*sqlite3.SQLiteConn)
		if !ok {
			return fmt.Errorf("unexpected driver connection type %T", driverConn)
		}
		return c.LoadExtension(path, EntryPoint)
	})
	if rawErr == nil {
		return nil
	}

	return fmt.Errorf("sqlite-everything: load %q: sql load_extension: %w; driver LoadExtension: %w", path, sqlErr, rawErr)
}

// Open opens a SQLite database with the given DSN, loads the sqlite-everything
// extension, and returns the connection pool.
//
// The DSN is passed to github.com/mattn/go-sqlite3 unchanged, for example
// ":memory:" or "file:app.db?_foreign_keys=on".
//
// Because SQLite loads extensions per connection, Open pins the pool to a
// single connection (SetMaxOpenConns(1)) so every query is guaranteed to see
// the extension's functions. If you need more concurrency, open the database
// yourself and call Load on each connection, or use a driver.Connector that
// loads the extension in Connect.
func Open(dsn, path string) (*sql.DB, error) {
	db, err := sql.Open("sqlite3", dsn)
	if err != nil {
		return nil, fmt.Errorf("sqlite-everything: open %q: %w", dsn, err)
	}
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)

	conn, err := db.Conn(context.Background())
	if err != nil {
		db.Close()
		return nil, fmt.Errorf("sqlite-everything: connect %q: %w", dsn, err)
	}
	defer conn.Close()

	if err := Load(conn, path); err != nil {
		db.Close()
		return nil, fmt.Errorf("sqlite-everything: open %q: %w", dsn, err)
	}
	return db, nil
}

// Functions returns the sorted names of the SQL functions registered on conn,
// excluding SQLite's built-in functions.
//
// After a successful Load the result contains the functions provided by
// sqlite-everything, plus anything else the application registered on the
// connection. The list comes from PRAGMA function_list, which requires
// SQLite's introspection pragmas; with github.com/mattn/go-sqlite3, build the
// package with the sqlite_introspect tag to enable them.
func Functions(ctx context.Context, conn *sql.Conn) ([]string, error) {
	if conn == nil {
		return nil, errors.New("sqlite-everything: functions: nil connection")
	}

	rows, err := conn.QueryContext(ctx,
		`SELECT DISTINCT name FROM pragma_function_list WHERE builtin = 0 ORDER BY name`)
	if err != nil {
		return nil, fmt.Errorf("sqlite-everything: list functions (is the function_list pragma available?): %w", err)
	}
	defer rows.Close()

	var names []string
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, fmt.Errorf("sqlite-everything: scan function name: %w", err)
		}
		names = append(names, name)
	}
	if err := rows.Err(); err != nil {
		return nil, fmt.Errorf("sqlite-everything: list functions: %w", err)
	}
	return names, nil
}
