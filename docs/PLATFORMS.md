# Platform support

Status as of 2026-12-19.

| Target | Status | How |
|---|---|---|
| `x86_64-pc-windows-gnu` | built and tested | native toolchain in this environment |
| `x86_64-unknown-linux-gnu` | cross-built (artifact present) | `cargo zigbuild --release --target x86_64-unknown-linux-gnu` |
| `aarch64-unknown-linux-gnu` | cross-built (artifact present) | `cargo zigbuild --release --target aarch64-unknown-linux-gnu` |
| `x86_64-apple-darwin` | CI (not cross-built here) | needs the Apple SDK; the macOS GitHub runner builds it |
| `aarch64-apple-darwin` | CI (not cross-built here) | same |
| `wasm32-unknown-unknown` | built | `cargo build --target wasm32-unknown-unknown --release` |

Cross-built Linux artifacts were produced but not executed here (no Linux host).
The macOS targets fail on this machine with the zig linker because the Apple SDK
is missing; they are covered by `.github/workflows/release.yml` on a macOS runner.

Re-verified on 2026-12-20 with `zig cc` as the cross compiler/linker:
`x86_64-unknown-linux-gnu` produces `libsqlite_everything.so` (ELF x86-64) directly,
`aarch64-unknown-linux-gnu` produces an ELF aarch64 shared object only after
dropping `--fix-cortex-a53-843419` (a GNU-ld-only flag that zig's lld rejects).
Without a cross toolchain the plain `cargo build --target ...-linux-gnu` fails at
the link step (the Windows clang/lld cannot link ELF).

## Toolchain used here

- Rust 1.100.1 (`x86_64-pc-windows-gnu`) via rustup
- mingw-w64 binutils (WinLibs) for `dlltool`
- Zig 0.17.1 + `cargo-zigbuild` for cross-compiling Linux
- LLVM 23.1.7 (with the WebAssembly target) for wasm builds

## Notes

- The `.cargo/config.toml` target dir points at an ASCII path because GNU ld on
  Windows cannot handle the non-ASCII repository path; override it on other hosts.
- `file_io` is opt-in and not part of `full`; it is unavailable under wasm.
- On wasm there is no filesystem and the clock is virtual (see `docs/WASM.md`).
