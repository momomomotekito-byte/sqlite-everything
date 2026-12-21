# Contributing to sqlite-everything

Thanks for wanting to help! `sqlite-everything` is one loadable SQLite
extension that bundles a broad set of scalar functions, aggregates, window
functions, virtual tables and collations, written in Rust. Contributions of new
function families, bug fixes, documentation and tests are all welcome.

This document covers how to set up a development environment, build, test, add
a module and submit a pull request.

## Repository layout

```text
src/lib.rs            extension entry point (sqlite3_extension_init / init)
src/util.rs           shared argument helpers, error helper, deterministic flags
src/modules/mod.rs    list of feature-gated modules
src/modules/*.rs      one file per function family (73 modules)
test/test_all.py      integration test for the core functions
test/test_modules.py  integration test for the modular functions
test/test_slim.py     verifies a slim build contains only the requested modules
test/fuzz_smoke.py    adversarial inputs against every registered function
tools/check_names.py  cross-module function-name collision checker
tools/bench.py        micro-benchmark
tools/gen_functions_doc.py  regenerates docs/FUNCTIONS.md from a built library
docs/                 user and developer documentation
build.ps1             Windows convenience script (build + test)
.cargo/config.toml    pins an ASCII target directory (Windows workaround)
.github/workflows/ci.yml  CI: full + slim builds and tests on Linux/Windows/macOS
```

## Development environment

Common requirements on every platform:

- Rust **stable** via [rustup](https://rustup.rs) (the crate uses edition 2021)
- Python 3 (the test and tool scripts use only the standard library, including
  `sqlite3` with extension loading enabled)

### Windows

The documented Windows setup uses the **GNU Rust toolchain** together with a
**mingw-w64 binutils** package that provides `dlltool`:

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu
rustup default stable-x86_64-pc-windows-gnu
# mingw-w64 (WinLibs) - any distribution providing dlltool works, e.g.:
winget install BrechtSanders.WinLibs.POSIX.UCRT
```

Make both `cargo` and the mingw-w64 `bin` directory visible on `PATH`:

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;<mingw64>\bin;$env:Path"
```

Why `dlltool`? The `windows_x86_64_gnu` support crate generates import
libraries for the Windows system DLLs during the build, and it calls `dlltool`
from mingw-w64 binutils to do so. Without mingw-w64 on `PATH` the link step
fails. CI also builds on `windows-latest` with the default stable toolchain, so
an MSVC setup can work too, but the GNU + mingw-w64 combination is the one
`build.ps1` and this document assume.

### Linux / macOS

Nothing beyond rustup:

```bash
rustup toolchain install stable
cargo build
```

### Why the target directory is an ASCII path

GNU `ld` on Windows cannot handle non-ASCII paths, and this project lives under
a directory whose name contains non-ASCII characters (Japanese). The committed
`.cargo/config.toml` therefore pins the build output to an absolute ASCII path:

```toml
[build]
target-dir = "C:/Users/Administrator/AppData/Local/Temp/opencode/sqlite-everything-target"
```

Notes:

- That path is machine specific. Adjust it to any ASCII directory on your
  machine, or override it without editing the file:
  `$env:CARGO_TARGET_DIR = "C:\some\ascii\path"` (PowerShell) or
  `cargo build --target-dir C:\some\ascii\path`.
- **`.cargo/config.toml` is a Windows-only workaround.** On Linux and macOS it is
  harmless but pointless; override it with `--target-dir target` (or
  `CARGO_TARGET_DIR=target`) instead of committing local path changes.
- Everything below writes `<target-dir>` where your build output actually lands
  (from `CARGO_TARGET_DIR`, `--target-dir`, or `.cargo/config.toml`).

## Building

```powershell
cargo build            # debug
cargo build --release  # release (LTO, codegen-units = 1, stripped)
```

The library is produced both as a `cdylib` and an `rlib`:

| OS | Artifact |
|---|---|
| Windows | `sqlite_everything.dll` |
| Linux | `libsqlite_everything.so` |
| macOS | `libsqlite_everything.dylib` |

### Modular builds

Every function family is a Cargo feature and the default feature is `full`, so
a plain build contains everything. To build only what you need, opt out of the
defaults:

```powershell
cargo build --release --no-default-features --features text,math,json
```

`--no-default-features` is required, otherwise `full` re-enables all modules.
Features only gate which functions are registered at load time; the dependency
crates are compiled regardless. See [MODULAR_BUILDS.md](MODULAR_BUILDS.md) for
the feature table. One feature is special: `file_io` (filesystem access) is
**not** part of `full` and must be opted into explicitly.

### Windows convenience script

```powershell
./build.ps1            # debug build + test_all.py
./build.ps1 -Release   # release build + test_all.py
```

It prepends cargo and mingw-w64 to `PATH`, sets `CARGO_TARGET_DIR`, builds and
runs the integration test against the resulting DLL.

## Testing

**`cargo test` cannot be used for this crate.** The extension is built with
rusqlite's `loadable_extension` feature: the SQLite C API symbols are not linked
in, they are resolved at load time by the host process. A standalone Rust test
binary has no host to provide them and fails to link. There are also no
`#[test]` unit tests; the test suite is Python integration tests that load the
built library into a real SQLite connection.

Build first, then run the scripts against the library:

```powershell
python test/test_all.py <target-dir>\debug\sqlite_everything.dll
python test/test_modules.py <target-dir>\debug\sqlite_everything.dll
python test/fuzz_smoke.py <target-dir>\debug\sqlite_everything.dll
python tools/check_names.py
python tools/bench.py <target-dir>\release\sqlite_everything.dll   # optional
```

Slim-build check (build the slim library first, then verify the other modules
are absent):

```powershell
cargo build --release --no-default-features --features text,math
python test/test_slim.py <target-dir>\release\sqlite_everything.dll
```

Notes:

- **Always pass the library path explicitly.** The defaults are inconsistent:
  `test_all.py` and `bench.py` honour `CARGO_TARGET_DIR`, while
  `test_modules.py` assumes `target/debug/sqlite_everything.dll`.
- `test_slim.py` must be run against a slim build, never the full one.
- `tools/check_names.py` needs no library; it parses `src/modules/*.rs` and also
  compares names with the host SQLite builtins.
- `tools/bench.py` output is what gets recorded in
  [BENCHMARKS.md](BENCHMARKS.md).
- `python tools/gen_functions_doc.py <release lib>` regenerates
  [FUNCTIONS.md](FUNCTIONS.md).
- CI (`.github/workflows/ci.yml`) builds the full and the slim
  (`text,math`) extension on Ubuntu, Windows and macOS, then runs
  `test_all.py`, `test_modules.py` and `fuzz_smoke.py`.

## Adding a new module

Say you are adding a family called `my_feature`:

1. **Create `src/modules/my_feature.rs`.** Give it a module doc comment and a
   `register` function:

   ```rust
   //! My feature: one-line description of the family.
   use crate::util::{flags, s};
   use rusqlite::{Connection, Result};

   pub fn register(db: &Connection) -> Result<()> {
       db.create_scalar_function("my_fn", 1, flags(), |ctx| {
           Ok(my_fn(&s(ctx, 0)?))
       })?;
       Ok(())
   }
   ```

2. **Add it to `src/modules/mod.rs`** (keep the list alphabetical):

   ```rust
   #[cfg(feature = "my_feature")]
   pub mod my_feature;
   ```

   The module name does not have to equal the feature name (`json` lives in
   `jsonf.rs`, `time` in `timef.rs`), but matching names are the common case.

3. **Add the feature to `Cargo.toml`** and include it in `full`:

   ```toml
   full = [
     # ... existing entries ...
     "my_feature",
   ]
   # ...
   my_feature = []
   ```

4. **Register it in `src/lib.rs`** inside `init`, next to the related modules:

   ```rust
   #[cfg(feature = "my_feature")]
   modules::my_feature::register(&db)?;
   ```

5. **Add tests.** Add `check(...)` cases for every new function to
   `test/test_modules.py` (or `test/test_all.py` for core functions), covering
   normal values, NULL/empty input, boundary values and invalid input. Run the
   full and slim builds and all scripts listed above.

6. **Update the docs.** Add the feature to the table in
   [MODULAR_BUILDS.md](MODULAR_BUILDS.md), mention it in `README.md` if it is
   user facing, and regenerate `docs/FUNCTIONS.md` with
   `tools/gen_functions_doc.py`.

## Code style and conventions

- **No `unwrap`, `expect` or panicking code.** `src/` currently contains no
  `.unwrap()`, `.expect(...)`, `panic!`, `unreachable!` or `todo!`, and new code
  must keep it that way. Use `?`, `ok()?`, `unwrap_or*`, `match`, and
  checked/saturating arithmetic. A panic across the FFI boundary aborts the
  whole host process (this is what `test/fuzz_smoke.py` guards against), so
  every input must be handled gracefully.
- **Bound your outputs.** Functions that can grow text or allocate based on an
  argument must cap the result (see `MAX_TEXT_BYTES` in `text.rs`) so hostile
  input cannot exhaust memory.
- **NULL and types.** Use the helpers in `src/util.rs`:
  - required argument: `s(ctx, i)`, `int(ctx, i)`, `num(ctx, i)`; a NULL or
    missing value becomes a clear SQL error
  - nullable argument: `opt_s(ctx, i)` or `ctx.get::<Option<T>>(i)`
  - nullable result: return `Option<T>` from the closure (`Ok(None)` is SQL
    NULL) instead of inventing a sentinel such as `""` or `-1`
  - report errors with `util::err(msg)`, which surfaces as a user-function error
- **Deterministic flag.** Use `util::flags()` (`SQLITE_UTF8 |
  SQLITE_DETERMINISTIC`) only when the result depends solely on the arguments.
  Functions that use time or randomness must not set `DETERMINISTIC` (`ids.rs`
  uses plain `FunctionFlags::SQLITE_UTF8` for `uuid4`/`uuid7`/`ulid`/`nanoid`).
  Hash-seeded "random" helpers such as the ones in `random_extra.rs` are
  deterministic and keep the flag.
- **Unicode.** Work on `char`s (Unicode scalar values), never on raw bytes, so
  multi-byte text is never cut in the middle of a character (`text.rs`).
- **Comments in English.** Use `//!` module docs and `///` docs for every
  public or non-obvious function, explaining edge cases and limits.
- **Unique names.** Run `python tools/check_names.py`. The same `(name, arity)`
  registered by two different modules is a real collision and must be avoided.
  The same name with different arities inside one module is an intentional
  overload (e.g. optional separator) and is allowed. Also avoid shadowing host
  SQLite builtins unless there is a deliberate reason (report it in the PR).
- **No hidden side effects.** Functions are pure: no network, no shell, no
  global mutable state beyond compile-once caches, no reading of environment or
  files. Only the opt-in `file_io` module touches the filesystem, and it is not
  part of `full`.
- **Feature gating must stay consistent**: a module listed in `mod.rs` must have
  a matching feature, and vice versa.

## Submitting a pull request

1. Fork the repository and create a topic branch, e.g.
   `feat/my-feature` or `fix/json-null`.
2. Keep one logical change per PR. Do not mix refactoring with new features.
3. Build and test both configurations:
   - full: `cargo build --release` + `test_all.py`, `test_modules.py`,
     `fuzz_smoke.py`
   - slim: `cargo build --release --no-default-features --features text,math` +
     `test_slim.py`
   - `python tools/check_names.py`
4. Update the docs (`MODULAR_BUILDS.md`, `README.md`, regenerated
   `FUNCTIONS.md`) when behaviour or the feature list changes.
5. Open the PR with a clear description: what changed and why, which platform
   you tested on, the exact commands and their output, and any known
   limitations. Link the related issue if one exists.
6. CI runs the same build and test matrix on Linux, Windows and macOS; make
   sure it is green before asking for a review.

## Ethics

This extension runs inside someone else's database process, so we hold it to a
high standard:

- Do not add functions with hidden side effects: no network access, no process
  execution, no telemetry, no reading of files, environment variables or
  credentials unless the module is explicitly opt-in (like `file_io`) and the
  behaviour is documented.
- Do not add code that exfiltrates data or hides what it does. Be honest about
  limits and failure modes in the docs.
- Keep `file_io` out of `full`; users must consciously enable filesystem
  access.
- Report security vulnerabilities privately to the maintainers, not in a public
  issue. Give them time to fix the problem before disclosure.
- Be respectful and constructive in issues and reviews. Harassment or
  discriminatory behaviour is not acceptable.

## License

The repository is released under the MIT License (see [LICENSE](../LICENSE)).
The crate metadata in `Cargo.toml` declares `MIT OR Apache-2.0`; by submitting a
contribution you agree that it is licensed under MIT, the same terms as the
rest of the project. There is no CLA.

Only submit code you have the right to contribute. Do not paste code under an
incompatible license (e.g. GPL) into the project; if an algorithm or snippet was
adapted from somewhere, say so in the PR and in a source comment.
