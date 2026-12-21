# WASM binding

## Status (verified 2026-12-20)

**The wasm artifact builds and validates, but host execution is not verified.**
`cargo build --target wasm32-unknown-unknown --release` produces
`sqlite_everything.wasm` (full feature set, 7.3 MB) and
`wasmtime compile` accepts it.

Inspected with `test/wasm_sections.py`:

- **Imports (10):** only `__wbindgen_*` / `__wbg_getRandomValues`,
  `__wbg_getTime`, `__wbg_new_0`, `__wbg___wbindgen_throw`,
  `__wbg___wbindgen_jspi_spawn_poll`, plus externref table helpers. No SQLite
  imports.
- **Exports:** `memory`, `sqlite3_extension_init`, `sqlite3_os_init`,
  `sqlite3_os_end`, the `sqlite_wasm_*` shim functions,
  `rust_sqlite_wasm_{malloc,free,calloc,realloc,...}` and a large number of
  `__wbindgen_describe_*` helpers (1572 exports in total).

This means **SQLite itself is already statically linked into the wasm module**
(via `sqlite-wasm-rs`), but `sqlite3_open` / `sqlite3_exec` / `sqlite3_prepare`
are not exported, so a host cannot run SQL by calling exports alone. Executing
functions (e.g. `median`, `json pretty`) still needs the static-link host
pipeline described below.

## Why you cannot just load the extension into sql.js / wa-sqlite

`sqlite_everything` is a SQLite loadable extension: it registers functions on an
existing connection through `sqlite3_extension_init` and the
`sqlite3_api_routines` table. SQLite loads such extensions with
`sqlite3_load_extension()`, which relies on the host's dynamic loader
(`dlopen` / `LoadLibrary`).

WebAssembly has no equivalent of `dlopen`. Browser SQLite builds such as
[sql.js](https://sql.js.org/) and [wa-sqlite](https://github.com/rhashimoto/wa-sqlite)
compile SQLite into the same wasm module as the rest of the library and do not
provide dynamic extension loading, so they cannot open a separate `.wasm` file
as an extension. Loading `sqlite_everything` into those hosts at runtime is
therefore not a practical path.

## Realistic approach: statically link into a SQLite wasm build

The workable approach is to produce one wasm module that contains both SQLite
and this extension:

1. Build SQLite (the amalgamation, or a wasm build such as the official
   `sqlite3` wasm build) for wasm with the `SQLITE_ENABLE_*` options you need.
2. Build `sqlite_everything` as an `rlib` for `wasm32-unknown-unknown`.
3. Link both into the same module and register the extension on the connection,
   for example by calling the registration code after `sqlite3_open()`, or
   through `sqlite3_auto_extension()` with an init routine that uses the core
   API.

This requires a custom build pipeline that does not exist in this repository
yet. The current entry point is written for the loadable-extension API, so a
static build also needs a way to provide the API table, or an alternative init
path that registers the functions directly on a `sqlite3*` handle.

## Building the Rust side

```powershell
rustup target add wasm32-unknown-unknown
$env:CC_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\clang.exe'
$env:AR_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\llvm-ar.exe'
cargo build --target wasm32-unknown-unknown --release
```

Verified on 2026-12-20 (full feature set). The output contains the extension
code plus a statically linked SQLite, but no exported SQL entry points, so it
is still not a runnable database on its own.

## Constraints

| Feature / dependency | In a wasm build |
|---|---|
| `file_io` | **Not usable.** `wasm32-unknown-unknown` has no filesystem, and a browser does not provide one. |
| `csv_file_vtab` | **Not usable.** It reads and writes files through `std::fs`. |
| `zip_archive` | **Not supported.** Keep zip-related features out of wasm builds; they are not part of this binding and have not been validated on wasm. |
| `table_functions` | **Fine.** Virtual tables use only SQLite's vtab API and in-memory data. |
| `csv_vtab`, `vector_vtab`, `collations`, `window_functions` | Expected to work for the same reason (SQLite API and memory only), but unverified. |
| `fts5_tokenizer` | Only works if the SQLite wasm build includes FTS5. |
| `now_unix()`, `uuid4`, `uuid7`, `ulid`, `nanoid` | Depend on `std::time::SystemTime::now()`, which std does not implement on `wasm32-unknown-unknown`. They will panic unless the host provides a clock shim (e.g. through `wasm-bindgen`/`js-sys`) or the build targets a wasm platform with time support. |
| `regex`, `serde_json`, `chrono`, `blake3`, ... | Pure-Rust crates, expected to port, but unverified. |

Notes:

- Dependencies are compiled even when their feature is disabled (see
  `docs/MODULAR_BUILDS.md`), so the `zip` crate is still in the wasm dependency
  graph unless `Cargo.toml` changes. If it does not build for wasm, that has to
  be sorted out first.
- Memory is bounded by the wasm module's memory; the per-call caps in the
  extension (for example 64 MiB for file and zip helpers) still apply.
- There is no wasm test harness. Native tests live in `test/`.

## What would need to exist

- [ ] a wasm32 build configuration and CI job
- [ ] a SQLite wasm build with the extension statically linked
- [ ] a browser or Node test harness

## Example

[`example.html`](example.html) is a minimal, working browser example that uses
sql.js for plain SQLite only. It does not load this extension (see above); the
extension part is marked as a TODO.
