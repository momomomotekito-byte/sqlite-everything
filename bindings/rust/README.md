# Rust (rusqlite)

`sqlite_everything` is a standard SQLite loadable extension, so any Rust
program using `rusqlite` can load it at runtime with the `load_extension`
feature. There is no need to depend on the `sqlite_everything` crate itself:
the extension is a shared library (`dll` / `so` / `dylib`), not an rlib you
link against.

## 1. Enable the rusqlite feature

`Connection::load_extension` is only compiled when the `load_extension`
feature is enabled:

```toml
[dependencies]
rusqlite = { version = "0.44", features = ["load_extension"] }
```

Nothing else is required. If you also use `rusqlite`'s `bundled` feature, that
is fine too: the extension talks to SQLite through the `sqlite3_api_routines`
table, so it loads into whichever SQLite the host process uses.

## 2. Build the extension

From the repository root:

```powershell
cargo build --release
```

The loadable library is named after the platform:

| OS | File name |
|---|---|
| Windows | `sqlite_everything.dll` |
| Linux | `libsqlite_everything.so` |
| macOS | `libsqlite_everything.dylib` |

SQLite can also append the platform suffix itself when the plain path does not
exist (`./sqlite_everything` -> `sqlite_everything.dll`, `./libsqlite_everything`
-> `libsqlite_everything.so`), but passing the exact file name is the least
surprising option.

Note: this repository redirects Cargo's target directory (see
`.cargo/config.toml`), so the built library may not be under `./target`.

## 3. Load it

```rust
use rusqlite::{Connection, LoadExtensionGuard};

let conn = Connection::open_in_memory()?;

// Extension loading is unsafe: it dlopens arbitrary code.
// The guard re-disables loading when it is dropped.
{
    let _guard = unsafe { LoadExtensionGuard::new(&conn)? };
    // `None` lets SQLite find the entry point; this extension exports
    // `sqlite3_extension_init`, so no explicit name is needed.
    unsafe { conn.load_extension("./sqlite_everything", None::<&str>)? };
}
```

`Connection::load_extension(path, None)` is the core call:

- `path` is anything that implements `AsRef<Path>`.
- `None` means "let SQLite autodetect the entry point". The extension exports
  `sqlite3_extension_init`, which is exactly what SQLite looks for. If you
  prefer to be explicit, pass `Some("sqlite3_extension_init")`.

Both `LoadExtensionGuard::new` and `load_extension` are `unsafe` in current
`rusqlite` versions because loading a library executes its code in your
process. Only load extensions you trust, and avoid running untrusted SQL while
extension loading is enabled.

## 4. Use the functions

Once loaded, every function is a plain SQL name, no prefix:

```rust
let slug: String =
    conn.query_row("select slugify('Hello, World!')", [], |row| row.get(0))?;
assert_eq!(slug, "hello-world");

let version: String = conn.query_row("select sx_version()", [], |row| row.get(0))?;
let help: String = conn.query_row("select sx_help()", [], |row| row.get(0))?;
```

Aggregates work like any built-in aggregate:

```rust
let median: f64 = conn.query_row(
    "select median(x) from (select 1 as x union all select 3 union all select 10)",
    [],
    |row| row.get(0),
)?;
```

## 5. Full example

[`example.rs`](example.rs) is a complete, runnable program that loads the
extension and exercises scalar functions, an aggregate and the meta functions.
Put it in `src/main.rs` of a fresh crate with the `Cargo.toml` above, then:

```powershell
$env:SQLITE_EVERYTHING_EXT = "C:\path\to\sqlite_everything.dll"; cargo run
```

```bash
export SQLITE_EVERYTHING_EXT=/path/to/libsqlite_everything.so   # Linux
export SQLITE_EVERYTHING_EXT=/path/to/libsqlite_everything.dylib # macOS
cargo run
```

Without the environment variable, the example looks for the platform default
file name in the current directory.

## Troubleshooting

- **`The specified module could not be found` (Windows)**: the DLL must be
  built for the same architecture (x86_64 vs arm64) as your Rust process.
- **`file is not a database` / entry point errors**: make sure you point at the
  built extension library, not at a SQLite database file.
- **`no such function`**: the extension loaded but that family was compiled
  out. This project is modular; a build with `--no-default-features` only
  registers the features you selected (see `docs/MODULAR_BUILDS.md`).
- **macOS**: if loading by relative path fails, pass the absolute path; the
  dynamic loader resolves dependencies relative to the library location.
