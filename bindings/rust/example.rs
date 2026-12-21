//! Complete rusqlite example: load `sqlite_everything` as a runtime extension.
//!
//! This program does NOT link the `sqlite_everything` crate (no rlib
//! dependency). The extension is loaded dynamically by SQLite, exactly like
//! any other loadable extension.
//!
//! Cargo.toml:
//!
//! ```toml
//! [dependencies]
//! rusqlite = { version = "0.44", features = ["load_extension"] }
//! ```
//!
//! Build the extension first, from the repository root:
//!
//! ```text
//! cargo build --release
//! ```
//!
//! The artifact is `sqlite_everything.dll` on Windows,
//! `libsqlite_everything.so` on Linux and `libsqlite_everything.dylib` on macOS.
//! (This repository redirects Cargo's target directory; see
//! `.cargo/config.toml`.)
//!
//! Run this example with the path to that library:
//!
//! ```text
//! set SQLITE_EVERYTHING_EXT=...\sqlite_everything.dll          (Windows)
//! export SQLITE_EVERYTHING_EXT=.../libsqlite_everything.so     (Linux)
//! export SQLITE_EVERYTHING_EXT=.../libsqlite_everything.dylib  (macOS)
//! cargo run
//! ```

use rusqlite::{Connection, LoadExtensionGuard};
use std::path::PathBuf;

/// File name of the built extension for the current platform.
fn default_library_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "sqlite_everything.dll"
    } else if cfg!(target_os = "macos") {
        "libsqlite_everything.dylib"
    } else {
        "libsqlite_everything.so"
    }
}

/// Resolve the extension path: `SQLITE_EVERYTHING_EXT` wins, otherwise the
/// platform default file name in the current directory is used.
fn extension_path() -> PathBuf {
    match std::env::var_os("SQLITE_EVERYTHING_EXT") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(default_library_name()),
    }
}

fn main() -> rusqlite::Result<()> {
    let ext = extension_path();
    if !ext.exists() {
        eprintln!(
            "extension not found: {}\n\
             build it with `cargo build --release` and point SQLITE_EVERYTHING_EXT \
             at the library (expected file name on this platform: {})",
            ext.display(),
            default_library_name()
        );
        std::process::exit(1);
    }

    let conn = Connection::open_in_memory()?;

    // Extension loading is a dangerous operation: while it is enabled, any
    // SQL can dlopen arbitrary code. `LoadExtensionGuard` re-disables it as
    // soon as it is dropped, so keep the scope tight and do not run
    // untrusted SQL inside it.
    {
        let _guard = unsafe { LoadExtensionGuard::new(&conn)? };
        // `None` lets SQLite find the entry point. This extension exports
        // `sqlite3_extension_init`, so no explicit name is needed.
        // Equivalent explicit form: `Some("sqlite3_extension_init")`.
        unsafe { conn.load_extension(&ext, None::<&str>)? };
    }

    // From here on, every function is a plain SQL name, no prefix.

    let version: String = conn.query_row("select sx_version()", [], |row| row.get(0))?;
    println!("sqlite_everything version: {version}");

    let slug: String = conn.query_row("select slugify('Hello, World!')", [], |row| row.get(0))?;
    println!("slugify('Hello, World!')        = {slug}");

    let dec: String = conn.query_row("select dec_add('0.1', '0.2', 2)", [], |row| row.get(0))?;
    println!("dec_add('0.1', '0.2', 2)       = {dec}");

    let bucket: i64 =
        conn.query_row("select time_bucket(3600, 1700000123)", [], |row| row.get(0))?;
    println!("time_bucket(3600, 1700000123)   = {bucket}");

    // Aggregates behave like built-in aggregates.
    let median: f64 = conn.query_row(
        "select median(x) from (select 1 as x union all select 3 union all select 10)",
        [],
        |row| row.get(0),
    )?;
    println!("median(1, 3, 10)               = {median}");

    // Several scalar functions in one statement.
    let mut stmt = conn.prepare("select sha256('abc'), uuid4(), jaro('martha', 'marhta')")?;
    let (sha, uuid, jaro) = stmt.query_row([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, f64>(2)?,
        ))
    })?;
    println!("sha256('abc')                  = {sha}");
    println!("uuid4()                        = {uuid}");
    println!("jaro('martha', 'marhta')       = {jaro:.4}");

    // `sx_help()` lists every function family the loaded build provides.
    let help: String = conn.query_row("select sx_help()", [], |row| row.get(0))?;
    println!("\n--- sx_help() (first line) ---");
    println!("{}", help.lines().next().unwrap_or_default());

    Ok(())
}
