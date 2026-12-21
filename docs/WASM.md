# WASM status

**Built successfully and re-verified on 2026-12-20** (wasm32-unknown-unknown, full
feature set, 7.3 MB) and the module **validates under wasmtime 50.0.3**
(`wasmtime compile sqlite_everything.wasm`).

## What works

```powershell
rustup target add wasm32-unknown-unknown
# clang must be the full LLVM build (it has the WebAssembly target);
# LLVM-MinGW's clang does not.
$env:CC_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\clang.exe'
$env:AR_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\llvm-ar.exe'
cargo build --target wasm32-unknown-unknown --release
```

Output: `target/wasm32-unknown-unknown/release/sqlite_everything.wasm`
(full feature set; a slim build is much smaller, e.g.
`--no-default-features --features text,math,json`).

This was only possible after installing a clang/LLVM build that contains the
WebAssembly target. `LLVM-MinGW`'s clang does not; the full LLVM package does.

`ureq` (the HTTP client) is an optional dependency behind the `http_client`
feature, so the default build no longer compiles rustls/aws-lc-sys - that used
to fail for wasm and was an unused dependency in native builds anyway.

## Standalone host shims

There is no JavaScript host in a standalone wasm library, so `src/wasm_shim.rs`
(compiled only for wasm targets) provides the symbols `sqlite-wasm-rs` expects:

| Symbol | Behaviour |
|---|---|
| `sqlite_wasm_sleep` | Does not block; advances a virtual millisecond clock |
| `sqlite_wasm_now_ms` | Returns the virtual clock |
| `sqlite_wasm_random` | Seeded SplitMix64 (not cryptographic) |
| `sqlite_wasm_tz_offset` | Always UTC (offset 0) |

## Host execution (WASI) - works

`examples/wasm_host.rs` is a static-link host that opens a connection,
registers every module through `sqlite_everything::register_on` and runs
`median`, `json_pretty` and `sx_version`. Verified on 2026-12-20 under wasmtime:

```text
median(1,3,2) = 2
json_pretty = {
    "b": [
        1,
        2
    ],
    "a": true
}
sx_version = 0.1.0
```

Recipe (Windows, Zig provides wasi-libc because the Rust toolchain has no C
headers for wasm32-wasip1):

```powershell
$env:CC_wasm32_wasip1 = "<repo>\tools\zigcc.bat"   # rewrites the target triple
$env:AR_wasm32_wasip1 = "<LLVM>\bin\llvm-ar.exe"
cargo build --target wasm32-wasip1 --example wasm_host `
    --no-default-features --features "text,json,stats,rusqlite/bundled"
wasmtime run target/wasm32-wasip1/debug/examples/wasm_host.wasm
```

Notes:
- `CC` must be a single executable path: a multi-word value is ignored by
  cc-rs, which then uses the host compiler and produces COFF objects that
  rust-lld cannot link.
- Zig's default UBSan is disabled in the wrapper (its handlers are not linked).
- The `loadable` feature must be off (it is on by default): it routes every
  SQLite call through the extension API table, which a standalone host does
  not have. `register_on(&db)` registers the modules directly instead.
- rusqlite's `bundled` feature compiles the SQLite amalgamation for WASI; the
  `wasm32-unknown-unknown` module build instead uses `sqlite-wasm-rs`.

## Runtime limitations under wasm

- `file_io`, `csv_file_vtab`, `zip_archive`, `xlsx_write_to_file` and other
  filesystem functions are unavailable or useless (no filesystem).
- Time functions see the virtual clock, not wall time.
- Random/ID functions are deterministic.
- The wasm module is a library: a host (JS via wasm-bindgen or a custom
  embedding) must instantiate it and call `sqlite3_extension_init`.

## Using it from the browser

Load the wasm module in a host that embeds SQLite for wasm (or link the
extension into the SQLite wasm build), then call the exported
`sqlite3_extension_init` with the sqlite3 handle and API table.
See `bindings/wasm/README.md` for the static-linking approach.
