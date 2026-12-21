# Platform support

Status as of 2026-12-21.

| Target | Status | How |
|---|---|---|
| `x86_64-pc-windows-gnu` | built, tested and verified in CI | native toolchain in this environment; GitHub Actions `windows-latest` |
| `x86_64-unknown-linux-gnu` | built, tested and verified in CI | `zig cc` cross-build locally; GitHub Actions `ubuntu-latest` runs the suites |
| `aarch64-unknown-linux-gnu` | cross-built (artifact present) | `zig cc`; needs `--fix-cortex-a53-843419` dropped |
| `x86_64-apple-darwin` / `aarch64-apple-darwin` | built and tested in CI | GitHub Actions `macos-latest` (the Apple SDK is required) |
| `wasm32-unknown-unknown` | built and validated | `cargo build --target wasm32-unknown-unknown --release`, `wasmtime compile` |
| `wasm32-wasip1` (host example) | runs | `examples/wasm_host.rs` under wasmtime |

Every platform runs the same suites in CI (`.github/workflows/ci.yml`):
`test_all.py`, `test_modules.py`, `hnsw_storage.py`, `col_store_vtab.py`,
`vector_vtab.py`, `vector_scan.py`, `ser_fmt_vectors.py` and the fuzz smoke
test. The last three-OS run was green on 2026-12-21.

## Toolchain used here

- Rust 1.100.1 (`x86_64-pc-windows-gnu`) via rustup
- mingw-w64 binutils (WinLibs) for `dlltool`
- Zig 0.17.1 as the cross C compiler/linker for Linux and wasm32-wasip1
- LLVM 23.1.7 (with the WebAssembly target) for wasm builds

## Notes

- On Windows, GNU ld cannot handle the non-ASCII repository path; set
  `CARGO_TARGET_DIR` to an ASCII path (see the README build section).
- `file_io` is opt-in and not part of `full`; it is unavailable under wasm.
- On wasm there is no filesystem and the clock is virtual (see `docs/WASM.md`).
