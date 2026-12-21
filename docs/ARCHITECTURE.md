# Architecture

`sqlite-everything` is a single SQLite loadable extension written in Rust. It is
built as a shared library (`cdylib`) that the host SQLite process loads at
runtime, and every function family is compiled behind a Cargo feature so the
same source tree can produce either the full extension or a slim one.

## Repository layout

```text
src/
  lib.rs              crate root: VERSION, HELP, init(), sqlite3_extension_init
  util.rs             shared argument helpers and FunctionFlags
  modules/
    mod.rs            module tree; every `pub mod` is #[cfg(feature = "...")]
    text.rs           scalar functions ...
    stats.rs          aggregates ...
    collations.rs     collations ...
    table_functions.rs virtual tables ...
    ...               one file per function family
test/
  test_all.py         integration tests for the core functions
  test_modules.py     integration tests for the modular families
  test_slim.py        verifies a slim build contains only what was enabled
  fuzz_smoke.py       adversarial inputs against every registered function
  inventory.py        lists registered functions / collations of a build
tools/
  check_names.py      cross-module (name, arity) collision checker
  gen_functions_doc.py generates docs/FUNCTIONS.md from a built extension
docs/                 user and design documentation
build.ps1             Windows build + test driver
.cargo/config.toml    ASCII target directory (see "Build environment")
.github/workflows/ci.yml  build matrix and integration tests
```

`Cargo.toml` declares `crate-type = ["cdylib", "rlib"]`: `cdylib` is the
loadable extension, `rlib` keeps the library linkable as a normal Rust crate.

## Entry point and loadable-extension mechanics

`src/lib.rs` exports the conventional SQLite entry symbol:

```rust
#[no_mangle]
pub unsafe extern "C" fn sqlite3_extension_init(
    db: *mut ffi::sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut ffi::sqlite3_api_routines,
) -> c_int {
    Connection::extension_init2(db, pz_err_msg, p_api, init)
}
```

A loadable extension must not link against `libsqlite3` itself: the host
process already contains SQLite, and the extension receives a
`sqlite3_api_routines` table of function pointers (`sqlite3ext.h`,
`SQLITE_EXTENSION_INIT2`). In this project that contract is provided by
rusqlite's `loadable_extension` feature (enabled in `Cargo.toml` together with
`collation`, `functions`, `vtab` and `window`):

1. `Connection::extension_init2` first rejects a NULL `p_api` with
   `SQLITE_ERROR`.
2. It calls `libsqlite3-sys`'s `rusqlite_extension_init2(p_api)`, which stores
   each function pointer from the table into process-wide atomics. Every
   generated Rust shim for a SQLite C function then dispatches through those
   atomics instead of a static link.
3. It wraps the host's `db` handle with `Connection::from_handle` (borrowed;
   the connection is not closed when the wrapper drops).
4. It runs the `init` closure and converts errors to an SQLite error code plus
   message.

`init` in `src/lib.rs` registers `sx_version()` and `sx_help()` (always
present), then calls each enabled module's `register(&db)`, and returns
`Ok(false)`. A `false` result means "loaded, not pinned": rusqlite maps it to
`SQLITE_OK`. Returning `Ok(true)` would map to `SQLITE_OK_LOAD_PERMANENTLY`
and keep the library loaded after the connection closes.

The API-table mechanism is also used directly by `src/modules/fts5_tokenizer.rs`:
FTS5 exposes no C symbol for its tokenizer API, so the module prepares
`SELECT fts5(?1)`, binds an `fts5_api **` pointer, and calls the returned
object's `xCreateTokenizer`. Both `sqlite3_prepare_v2` and
`sqlite3_bind_pointer` reach the extension through `sqlite3_api_routines`.

## Feature-gated builds

Each family is a Cargo feature in `Cargo.toml`:

- `default = ["full"]`, and `full` enables every module intended for the
  complete build.
- A module is compiled only when both gates agree:
  - `src/modules/mod.rs`: `#[cfg(feature = "text")] pub mod text;`
  - `src/lib.rs`: `#[cfg(feature = "text")] modules::text::register(&db)?;`
- Slim builds opt out of `full` and list only what they want:

  ```powershell
  cargo build --release --no-default-features --features text,math,json
  ```

- `file_io` is deliberately *not* part of `full`: reading and writing files is
  opt-in only.
- Feature gating controls which functions are registered at load time; the
  dependency crates themselves are still compiled. `docs/MODULAR_BUILDS.md`
  tracks the current feature list.
- `test/test_slim.py` verifies the other direction: a slim build exposes
  `slugify` and `dec_add` but not `haversine`, `to_roman` or `sha256`.

## Extension points

All registration happens on the `Connection` in each module's `register()`
function. There are four kinds:

### Scalar functions

`db.create_scalar_function(name, arity, flags, closure)`. The closure receives
a `functions::Context` and returns `rusqlite::Result<T>`, where `T` implements
`ToSql` (`i64`, `f64`, `String`, `Vec<u8>`, `Value`, `Option<_>`, ...).
Examples are `text.rs`, `crypto.rs`, `timef.rs`, `mathf.rs`, `jsonf.rs`,
`vector.rs` and `compress.rs`. The same name may be registered with different
arities (an intentional overload).

### Aggregate and window functions

- `db.create_aggregate_function(name, arity, flags, agg)` where `agg`
  implements `rusqlite::functions::Aggregate` with `init`, `step` and
  `finalize` (`src/modules/stats.rs`: `median`, `percentile`, `stddev`,
  `variance`, `mode`, `product`, `covar`, `corr`, `skewness`, `kurtosis`,
  `entropy_agg`).
- `db.create_window_function(...)` where the type implements
  `WindowAggregate`: the aggregate plus `inverse` and `value`
  (`src/modules/window_functions.rs`: `running_sum`, `running_avg`,
  `running_min`, `running_max`, `ewma`). Implementing `xInverse` lets SQLite
  maintain a sliding window in O(1) per row instead of replaying the frame.
  The same registration works as a plain aggregate.

Aggregates ignore NULL/NaN inputs; an empty group yields NULL.

### Collations

`db.create_collation(name, |a: &str, b: &str| -> Ordering)`
(`src/modules/collations.rs`):

| Name | Ordering |
|---|---|
| `NATURAL` | digit runs compared numerically (`file2` < `file10`) |
| `UNICODE_NOCASE` | case-insensitive Unicode comparison |
| `NUMERIC` | numeric-aware comparison |

They are used with `COLLATE` in `ORDER BY` / `WHERE` / index definitions.

### Virtual tables

Built on rusqlite's `vtab` API (`Module`, `VTab`, `VTabCursor`, `VTabConnection`).
Three shapes exist:

- **Table-valued functions** (`src/modules/table_functions.rs`):
  eponymous-only modules (`Module::eponymous_only_module()`) so they are used
  directly in `FROM` with hidden arguments:
  `select * from split('a,b,c', ',')`, `lines(text)`, `chars(text)`,
  `regex_matches(pattern, text)`. `best_index` forwards equality constraints
  on the hidden columns into the cursor.
- **CSV as a table** (`src/modules/csv_vtab.rs`, `csv_file_vtab.rs`):
  - `csv_each(text)` is eponymous-only and emits one row per field
    (`row_no`, `col_no`, `value`) with RFC 4180 quoting.
  - `csv_file(filename)` is a read-only module instantiated with
    `create virtual table t using csv_file('data.csv')`. The first record is
    the header and defines TEXT columns; file size is capped at 64 MiB.
- **Vector index** (`src/modules/vector_vtab.rs`):
  `vec_index` is a writable virtual table (`Module::update_module()` with
  `CreateVTab` / `UpdateVTab`) backed by the shadow table
  `vec_index_data(vec_id INTEGER PRIMARY KEY, embedding BLOB)`. It exposes
  `vec_id`, `embedding` (little-endian `f32` values) and a derived
  `dim = length(embedding) / 4`. It deliberately consumes no constraints:
  every scan reads all rows and ranking is expressed in SQL with distance
  functions plus `WHERE` / `ORDER BY` / `LIMIT` (brute-force KNN).

Where a module has no side effects it calls `VTabConfig::Innocuous` in
`connect` (for example `table_functions.rs`, `csv_vtab.rs`). The FTS5
tokenizer (`fts5_tokenizer.rs`) is an additional extension point of its own.

## Error policy

Every function is written so that no SQL input can make it panic. Inputs are
handled in three tiers:

| Outcome | When | Examples |
|---|---|---|
| **SQL error** | The call is a programmer mistake: a required argument is NULL or has the wrong type, or a hard limit is exceeded. Raised as `rusqlite::Error::UserFunctionError` through `util::err`. | `util::s` / `int` / `num` report "expected a text/integer/numeric argument"; `repeat` beyond 16 MiB; `blob_new` above 1,000,000 elements; `csv_file` without a file name returns `rusqlite::Error::ModuleError`. |
| **NULL** | The input is well-formed SQL but there is no meaningful result: malformed JSON, an invalid path, mismatched vector dimensions, an out-of-range index, an unparsable timestamp, a corrupt zip/compressed stream, a zero vector for cosine, an empty aggregate group. Total functions such as `jsonf`, `vector`, `stats_scalar`, `compress` and `zip_archive` document this as their contract. | `json_get('not json', 'a')` → NULL; `vec_cosine('0,0', ...)` → NULL; `median(x)` over no rows → NULL. |
| **BLOB (`Vec<u8>`)** | The result is binary. rusqlite maps `Vec<u8>` (and `Value::Blob`) to SQLite BLOB. | `zlib_compress` / `gzip_compress` (returning `Option<Vec<u8>>`), `blob_array` output, `uuid_to_bytes`, raw HMAC digests, `uint64` and `ieee754` byte encoders. Some functions return TEXT when bytes are valid UTF-8 and BLOB otherwise (`*_decompress`, entry contents of `zip_read`). |

Aggregates return the original SQLite value where typing matters (`mode`
returns `Value`, not a string). Memory is bounded by explicit caps: 16 MiB for
generated text, 64 MiB for decompressed or CSV-file data, 4 KiB for random
payloads, 10,000 entries for zip archives.

## Determinism

`src/util.rs::flags()` returns

```rust
FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
```

and every pure scalar function, aggregate and window function is registered
with it. The flag allows SQLite to constant-fold calls, use expressions in
indexes and generated columns, and skip re-evaluation per row.

Anything that depends on the clock or fresh entropy must *not* be
deterministic, or SQLite may fold it to one value for the whole statement:

- `now_unix()` is registered with `SQLITE_UTF8` only (`timef.rs`).
- `uuid4`, `uuid7`, `ulid`, `nanoid` are registered with `SQLITE_UTF8` only
  (`ids.rs`): otherwise every row would get the same id.

The pseudo-random helpers in `random_extra.rs` are *seeded*: they expand
`blake3(seed || counter)`, so the same seed and arguments always give the same
result. They stay deterministic and keep the flag. `uuid*`/`ulid` entropy is
likewise derived from time, an atomic counter and address entropy through
BLAKE3 rather than OS randomness.

## Testing strategy

The authoritative tests are Python integration tests that load the built
shared library into a real host SQLite. Rust unit tests are not the primary
path because of the loadable-extension build:

- The crate is compiled with rusqlite's `loadable_extension`, so `libsqlite3-sys`
  resolves every SQLite call through the `sqlite3_api_routines` pointer table.
- A unit test that opens its own `rusqlite::Connection` never receives that
  table. The first shim call hits
  `assert!(!ptr.is_null(), "SQLite API not initialized or SQLite feature omitted")`
  and aborts at the FFI boundary instead of failing cleanly.
- `src/modules/vector_deep.rs` does contain a `#[cfg(test)] mod tests` (7 tests
  using `Connection::open_in_memory()`), but it can only run in a build where
  SQLite is linked normally, not in the loadable-extension configuration used
  here.

What runs instead:

| Script | Purpose |
|---|---|
| `test/test_all.py` | Exercises the core functions and aggregates (text, regex, crypto, time, math, geo, ids, json, path, validate, aggregates, ...). Floats are compared with a 1e-6 tolerance. |
| `test/test_modules.py` | Exercises the modular families, cross-checking against Python references (`zlib.crc32`, `zlib.adler32`, `zipfile`, ...) and known vectors. |
| `test/test_slim.py` | Confirms a slim build exposes only the enabled families. |
| `test/fuzz_smoke.py` | Calls every registered function with adversarial inputs (empty, huge, malformed, Unicode, embedded NUL, ...). A crash aborts the process, so a clean exit means no panics. |
| `test/inventory.py` | Counts registered functions and checks the table-valued functions and collations of a build. |
| `tools/check_names.py` | Static scan of `create_*_function` registrations: cross-module `(name, arity)` collisions, intentional overloads, and shadowing of host built-ins. |
| `tools/gen_functions_doc.py` | Regenerates `docs/FUNCTIONS.md` from `pragma_function_list` of a loaded build. |

`.github/workflows/ci.yml` builds the full extension on Ubuntu, Windows and
macOS, builds a slim `text,math` variant, then runs `test_all.py`,
`test_modules.py` and `fuzz_smoke.py` against each produced library.

## Build environment (Windows GNU)

The project is developed on Windows with the GNU Rust toolchain
(`x86_64-pc-windows-gnu`) and a mingw-w64 binutils installation (WinLibs,
needed for `dlltool` during linking).

`build.ps1`:

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$mingw;$env:Path"
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target'
cargo build            # or cargo build --release with -Release
python test\test_all.py <target>\debug\sqlite_everything.dll
```

`.cargo/config.toml` pins the same directory:

```toml
[build]
# GNU ld on Windows cannot handle non-ASCII paths, so keep target/ on an ASCII path.
target-dir = "C:/Users/Administrator/AppData/Local/Temp/opencode/sqlite-everything-target"
```

The reason is the repository path itself: it lives under a directory whose name
contains non-ASCII characters (`デフォルトプロジェクト`). The GNU linker used by
the mingw toolchain fails on such paths, so all build artifacts are redirected
to an ASCII-only target directory. The `[profile.release]` settings are
`lto = true`, `codegen-units = 1`, `strip = true` for a small, fully optimized
extension DLL.

## Dependencies

| Crate | Used for |
|---|---|
| `rusqlite` (features `collation`, `functions`, `loadable_extension`, `vtab`, `window`) | SQLite bindings, function/aggregate/window/collation/vtab registration, and the loadable-extension API-table dispatch. |
| `regex` | Regular-expression scalar helpers (`regex_match`, `regex_extract`, `regex_replace`, the `REGEXP` operator) and the `regex_matches` table-valued function. |
| `chrono` | Timestamp parsing/formatting and calendar arithmetic (`timef`, `timezone`, `date_business`, `cron`). |
| `serde_json` | JSON parsing and emission (`jsonf`, `json_extra`, `yaml_json`, `csv_to_json`). |
| `sha2` | SHA-256/512 digests and HMAC-SHA256, plus SHA-384 in `crypto_more`. |
| `blake3` | `blake3()` hash, the entropy source for ids, and the seeded PRNG in `random_extra`. |
| `hmac` | HMAC-SHA256 (`crypto`) and HMAC-SHA1 (`crypto_more`). |
| `hex` | Hex encoding/decoding of digests and payloads. |
| `base64` | Base64 encoding/decoding. |
| `percent-encoding` | URL encoding/decoding (`url_encode`, `url_decode`). |
| `flate2` | zlib / gzip / raw DEFLATE compression in `compress`. |
| `zip` (deflate only) | Reading in-memory zip archives in `zip_archive`. |

Python's standard library (`sqlite3`, `zlib`, `zipfile`, `datetime`, ...) is
the only test-time dependency.
