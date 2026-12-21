# Testing

Status as of 2026-12-20.

## Building the extension first

The Python suites load the built DLL, so build it once:

```powershell
$mingwBin = 'C:\Users\Administrator\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin'
$env:Path = "$env:USERPROFILE\.cargo\bin;$mingwBin;$env:Path"
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target'
cargo build --release
```

`CARGO_TARGET_DIR` must be an ASCII path: GNU ld on Windows cannot handle the
non-ASCII repository path.

## One-command run

```powershell
.\test\run_all.ps1 -Dll <CARGO_TARGET_DIR>\release\sqlite_everything.dll
```

It runs every deterministic suite and exits non-zero if any fails.
Current result: **17 suites, 1,617 checks, all passing** (86 core + 381 module
+ 930 in the ten domain suites + 7 hnsw_storage scenarios + 51 col_store +
34 vector_vtab + 54 vector_scan + 74 ser_fmt vectors).

## The suites

| Suite | Covers |
|---|---|
| `test_all.py` | Core: registration, function families, errors |
| `test_modules.py` | Every modular function plus the wtabs (hnsw, csv, ...) |
| `test_core.py` | Core integration |
| `test_crypto.py` | Hashing, HMAC, encoding, ciphers |
| `test_geo.py` | Geodesy, distance, formatting |
| `test_ids.py` | UUID/ULID/cuid2 and friends |
| `test_json.py` | JSON helpers and edge cases |
| `test_math.py` | Numbers, big integers, statistics |
| `test_net.py` | IP addresses, URLs, network helpers |
| `test_stats.py` | Aggregates and statistical functions |
| `test_text.py` | String and Unicode functions |
| `test_time.py` | Dates, time zones, durations |
| `hnsw_storage.py` | Shadow-table multiplexing, migration, rollback, two connections |
| `col_store_vtab.py` | `column_store` vtab: seek and LIMIT plans, ON CONFLICT, coexistence |
| `vector_vtab.py` | `vector_vtab`: seek plan, rekey, ON CONFLICT, dimensions |
| `vector_scan.py` | `vector_vtab` chunked scan: boundaries, LIMIT, writes during scan |
| `ser_fmt_vectors.py` | CBOR/MessagePack against the specification vectors |
| `verify_doc_examples.py` | Executes every SQL example in README.md and API.md |

`test_slim.py` is separate: it checks a slim build
(`--no-default-features --features text,math,json`).

## Fuzzers

Reproducible with `FUZZ_SEED`:

```powershell
python test\fuzz_modules.py $Dll 20000   # text parsers + binary (zip/xlsx/cbor/msgpack)
python test\fuzz_numeric.py $Dll 8000    # numeric/date/stats functions with extreme values
```

A Rust panic surfaces as `sqlite3.OperationalError('unwinding panic')` and is
reported with the failing SQL and arguments. Cumulative result so far: more
than 220,000 rounds with **0 panics** and 0 hangs.

## Benchmarks and tools

| Tool | Purpose |
|---|---|
| `tools/bench_rigorous.py` | Alternating A/B with medians, bootstrap CI and the 1.3x noise band |
| `tools/bench_compare.py`, `tools/bench_deep.py`, `tools/bench_batch.py` | sqlean / workload comparisons |
| `test/hnsw_insert_scaling.py`, `test/hnsw_insert_profile.py`, `test/hnsw_knn_ab.py` | HNSW insert growth and KNN A/B |
| `test/hnsw_bench.py` | KNN latency and recall@k against brute force |
| `test/ann_handle_bench.py`, `test/ann_scale.py` | ANN registry handles |
| `tools/profile_sweep.py` | Per-function timing sweep |
| `tools/check_names.py` | Registered-name collisions |
| `tools/check_docs.py` | Every registered function is documented |
| `tools/make_wheel.py` | Builds the platform wheel for the Python package |
| `test/wasm_sections.py` | Imports/exports of a wasm module |
| `tools/zigcc.ps1` / `tools/zigcc.bat` | C compiler wrapper for wasm32-wasip1 builds |

## Why not `cargo test`

The crate is built as a loadable extension: libsqlite3-sys routes every call
through the extension API table, which only a host process installs. The Rust
unit tests therefore abort at the FFI boundary; the Python suites above load
the DLL into a real SQLite host instead. `cargo build --release --tests` still
type-checks the unit tests.

## Known gaps

- Linux runtime: cross-built ELF artifacts exist, but this environment cannot
  run them (WSL2's VM service is unavailable here). A host or CI runner with
  working virtualization is needed.
- `file_io` and `http_client` are opt-in and not part of the default suites.
