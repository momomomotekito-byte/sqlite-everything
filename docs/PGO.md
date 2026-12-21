# PGO (Profile-Guided Optimization) build

- Date: 2026-12-19
- Scope: sqlite-everything (a SQLite loadable extension written in Rust, `crate-type = ["cdylib", "rlib"]`)
- Related: `docs/optimization/12-compiler.md` (proposal 6: PGO), `docs/PERFORMANCE.md`, `tools/pgo.ps1`
- Policy on numbers: nothing is measured unless it is explicitly labeled "estimated". The measurement table in §7 stays deliberately "not measured" until it is actually measured (it is never filled in with guesses).

---

## 1. What PGO is

PGO (Profile-Guided Optimization) feeds a compiler with the execution profile of real runs (which functions and which branches were taken, and how often), then uses that feedback when generating code. The build happens in two stages.

1. **Instrumented build**: build with `-C profile-generate`. Instrumentation code is inserted that counts how often each function and each edge (branch) executes, and at run time it writes that data to `.profraw` files.
2. **Profile collection**: run representative workloads (tests, benchmarks, real queries) against the instrumented DLL.
3. **Merge**: combine the multiple `.profraw` files into one `.profdata` with `llvm-profdata merge`.
4. **Use build**: rebuild with `-C profile-use`. LLVM uses the execution frequencies for optimizations such as:
   - prioritizing inlining (frequently called functions first)
   - basic-block layout (pack hot paths together, push error paths into cold regions)
   - branch-prediction hints
   - helping register allocation, tail duplication, and indirect-call resolution

PGO does not change the meaning of the code; it only changes code-generation decisions. The resulting DLL still runs on the baseline instruction set (portability is preserved). Unlike `target-cpu=native` (proposal 4), it can also be applied to distributed binaries, which is a big advantage.

In this repository the SQLite core (C code) is compiled with GCC, so it is outside PGO's scope; the benefit is limited to the Rust side (the extension itself plus Rust dependency crates).

---

## 2. Expected gains

- **Typical values**: 5-20%. For Rust, 5-15% is commonly cited, and for parser/interpreter workloads 10-20% is sometimes claimed (estimates, general figures).
- **Estimate for this project** (`12-compiler.md` proposal 6): 2-8% on full SQL workloads, 5-15% on pure-function micro-benchmarks (estimated).
- Why: SQL-level benchmarks are dominated by the fixed Python/rusqlite call overhead (about 2.8 µs per call, as measured and described in `docs/PERFORMANCE.md`), and PGO can only speed up the function body itself. By Amdahl's law the overall gain is diluted.
- **Noise**: `docs/PERFORMANCE.md` treats any difference below 1.3x as noise. A 5-15% difference cannot be judged from a single measurement (see §6).

---

## 3. Prerequisites

| Item | Requirement |
|---|---|
| Toolchain | rustup-managed stable (on this machine: rustc 1.100.1 / LLVM 23.1.5) |
| LLVM tools | `rustup component add llvm-tools-preview` (the source of `llvm-profdata.exe`) |
| Python | 3.x (to run workloads and benchmarks) |
| Linker | MinGW-w64 on windows-gnu (same as `build.ps1`) |
| Paths | The target dir must be **ASCII only** (GNU ld cannot handle non-ASCII paths; same reason as `.cargo/config.toml`) |

- Use an `llvm-profdata` from the **same LLVM version as rustc**. profdata from a different LLVM may be unreadable. `tools/pgo.ps1` prefers `$(rustc --print sysroot)\lib\rustlib\<host>\bin\llvm-profdata.exe` and searches the sysroot if it is missing.
- Even if the working directory is non-ASCII (`デフォルトプロジェクト`), keeping the target dir ASCII is enough. The script validates that `-PgoRoot` is ASCII and enforces it.

---

## 4. Usage

```powershell
# Default: collect a profile with test_modules.py -> verify with test_modules -> bench_compare
powershell -ExecutionPolicy Bypass -File tools\pgo.ps1

# Discard the cache and start over
powershell -ExecutionPolicy Bypass -File tools\pgo.ps1 -Clean

# Add workloads (the profile becomes more representative)
powershell -ExecutionPolicy Bypass -File tools\pgo.ps1 -Workload test\test_modules.py,tools\bench.py

# Run the benchmark 3 times
powershell -ExecutionPolicy Bypass -File tools\pgo.ps1 -BenchRepeat 3
```

| Option | Default | Meaning |
|---|---|---|
| `-Workload` | `test\test_modules.py` | List of Python scripts that take the DLL as their first argument |
| `-PgoRoot` | `%LOCALAPPDATA%\Temp\opencode\sqlite-everything-pgo` | Where profiles and target dirs are stored (must be ASCII) |
| `-Clean` | off | Delete `PgoRoot` before starting |
| `-SkipTests` | off | Skip `test_modules.py` on the final DLL |
| `-SkipBench` | off | Skip the final benchmark |
| `-BenchRepeat` | 1 | Number of benchmark repetitions |
| `-Force` | off | Keep collecting even if a workload fails |

### 4.1 What the script does, in order

1. **Check the toolchain**: verify that `cargo`, `rustc` and `python` exist; if `rustup component list --installed` lacks llvm-tools, run `rustup component add llvm-tools-preview`; locate `llvm-profdata.exe`.
2. **Prepare paths**: point `CARGO_TARGET_DIR` at `$PgoRoot\target-gen` / `target-use`. `RUSTFLAGS` and friends are set temporarily and **restored on exit**.
3. **Instrumented build**: `cargo build --release` with `RUSTFLAGS="-C profile-generate=<profiles>"` and `LLVM_PROFILE_FILE="<profiles>\sx-%p-%m.profraw"`.
4. **Run workloads**: execute the instrumented DLL from Python (default `python test\test_modules.py <DLL>`).
5. **Merge**: `llvm-profdata merge -o merged.profdata`.
6. **Use build**: `cargo build --release` with `RUSTFLAGS="-C profile-use=<merged.profdata> -C llvm-args=-pgo-warn-missing-function -C llvm-args=-pgo-warn-mismatch"`.
7. **Verify**: run `test\test_modules.py` against the PGO DLL (skipped with `-SkipTests`).
8. **Benchmark**: run `tools\bench_compare.py` (skipped with `-SkipBench`).

Note: because `tools/bench_compare.py` hardcodes the DLL path in a constant (`OURS`), the script writes a temporary copy of it into `$PgoRoot` with `OURS` pointed at the PGO DLL and runs that (no tracked file is modified). If it fails, for example because the sqlean DLL is missing, the script falls back to `tools/bench.py <DLL>`.

### 4.2 Doing the same thing manually

A simplified version of the example in `12-compiler.md` proposal 6:

```powershell
rustup component add llvm-tools-preview
$sysroot = rustc --print sysroot
$profdata = Join-Path $sysroot 'lib\rustlib\x86_64-pc-windows-gnu\bin\llvm-profdata.exe'
$pgo = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-pgo'
New-Item -ItemType Directory -Force "$pgo\profiles" | Out-Null

$env:CARGO_TARGET_DIR = "$pgo\target-gen"
$env:LLVM_PROFILE_FILE = "$pgo\profiles\sx-%p-%m.profraw"
$env:RUSTFLAGS = "-C profile-generate=$pgo\profiles"
cargo build --release
python test\test_modules.py "$env:CARGO_TARGET_DIR\release\sqlite_everything.dll"

& $profdata merge -o "$pgo\merged.profdata" (Get-ChildItem "$pgo\profiles" -Filter *.profraw | ForEach-Object FullName)

$env:CARGO_TARGET_DIR = "$pgo\target-use"
$env:RUSTFLAGS = "-C profile-use=$pgo\merged.profdata -C llvm-args=-pgo-warn-missing-function -C llvm-args=-pgo-warn-mismatch"
cargo build --release
```

---

## 5. Choosing workloads

- **Representativeness matters most.** Paths that never appear in the profile are treated as cold, so exercise not only the tests but the SQL patterns you actually use (larger inputs, vtab, JSON, regex, aggregates, and so on).
- `-Workload` accepts any number of "Python scripts that take the DLL path as their first argument" (`test\test_modules.py`, `tools\bench.py`, etc.).
- Do not change the workload or the sources between the generate and use builds.

---

## 6. Measurement protocol

Same as `12-compiler.md` §6. A PGO difference (a few percent to a dozen percent) cannot be judged from a single run.

1. On the same machine and with the same process setup, alternate between the DLLs being compared, repeat 5-10 times, and compare **medians**.
2. Run `python tools\bench.py <dll>`, `python tools\bench_compare.py`, and `python test\test_all.py <dll>` for each configuration (checking both performance and correctness).
3. Look at both full SQL workloads (including Python overhead) and pure-function micro-benchmarks.
4. Record DLL size and build time as well.
5. If the difference is under 5%, state explicitly that it "may be noise" and do not use it for an adoption decision.

---

## 7. Measurement example (placeholder)

> This table is **not measured**. Do not fill in numbers by guessing. Once measured, add the actual values together with the measurement conditions (rustc/LLVM version, CPU, workload, repetition count).

| Item | Value |
|---|---|
| Measurement date | not measured |
| rustc / LLVM | not measured |
| CPU | not measured |
| Baseline DLL size | not measured (the existing release DLL is 7,292,416 bytes; a measurement from `12-compiler.md`) |
| PGO DLL size | not measured |
| Instrumented build time | not measured |
| Use build time | not measured |
| `tools\bench.py` median (baseline) | not measured |
| `tools\bench.py` median (PGO) | not measured |
| `tools\bench_compare.py` (PGO) | not measured |
| Improvement on full SQL | not measured |
| Improvement on pure-function micro-benchmarks | not measured |

---

## 8. Caveats

### 8.1 Reproducibility

- Profiles depend on the machine, OS and workload. Never **commit** `.profraw` or `merged.profdata` to the repository.
- A PGO DLL runs on the baseline instruction set, but the binary is only identical given "the same sources + the same profile + the same toolchain". PGO is an optimization, not evidence of correctness (always run the tests).
- Do not change sources between the generate and use builds. If you do, LLVM detects the hash mismatch. The script passes `-pgo-warn-mismatch`, so it only warns, but quality suffers.
- Always use the `llvm-profdata` bundled with rustc (same LLVM version).

### 8.2 Caching

- `RUSTFLAGS` is part of Cargo's fingerprint. Mixing PGO and normal builds in the same target dir causes a full rebuild every time, which is why the script separates `target-gen` / `target-use`.
- Delete old `.profraw` files before collecting (the script removes them every time).
- Even when reusing `target-gen`, start over with `-Clean` after changing code.

### 8.3 In CI

- PGO is expensive (two builds plus workload runs). It is practical to apply it only to release builds, not to every PR.
- Cache the profile (`merged.profdata`) as an artifact (key: toolchain version + workload + representative commit). Fall back to a normal build when there is none.
- Never feed production data to an instrumented build (`.profraw` writes files).
- Always run the tests for PGO builds too.

### 8.4 Other notes

- It can be combined with `lto = true` (fat LTO). Build time roughly doubles (estimated).
- When combining with `target-cpu=native`, measure one factor at a time with separate target dirs (`12-compiler.md` §5.2). Do not ship native builds.
- BOLT does not support PE/COFF, so it cannot be used in this environment (`12-compiler.md` proposal 7).
- `strip = true` can be kept independently of PGO.

---

## 9. References

- `docs/optimization/12-compiler.md` (proposal 6: PGO)
- `docs/PERFORMANCE.md` (noise band, call overhead)
- Rustc book: Profile-guided optimization —
  https://doc.rust-lang.org/rustc/profile-guided-optimization.html
