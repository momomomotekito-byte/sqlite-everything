# 12. Performance Strategy through Compiler and Build Settings

- Date: 2026-12-19
- Target: sqlite-everything (a Rust SQLite loadable extension, `crate-type = ["cdylib", "rlib"]`)
- Environment: Windows x86_64 / `x86_64-pc-windows-gnu` / rustc 1.100.1 (LLVM 23.1.5) /
  MinGW-w64 GCC 16.2.0 (UCRT) / Intel Core i7-14700 (Raptor Lake, 20 cores)
- Nature: design study. **No implementation is included.** Except where a number is
  explicitly marked as measured (DLL size, toolchain versions, CPU name, current
  settings), all performance figures in the text are **estimates**.

## Overview

This document examines how much performance is left on the table in compiler and
build settings, and whether flags alone can reach 5×. The answer is **no**: the
release profile already uses fat LTO and a single codegen unit, so the remaining
levers (target CPU, PGO, local inlining hints, C-side flags) realistically total
10–30 % on pure-function microbenchmarks and only a few to ~10 % at the SQL level,
where Python/rusqlite call overhead dominates. The conclusion is therefore to keep
the current settings, adopt PGO as the main remaining compiler win, use
`target-cpu=native` only for local measurements, and invest serious 5× effort in
algorithms rather than flags.

---

## 0. Executive Summary (Conclusion First)

1. **The current release settings are already "almost fully optimized".** `Cargo.toml`
   has `lto = true` (= fat LTO), `codegen-units = 1`, `strip = true`, with `opt-level`
   at the release default of 3, `overflow-checks` at the release default of false, and
   `panic` at the default of unwind. **The remaining headroom from here is small.**
2. **5× is impossible through compiler settings alone.** At the SQL level this
   project's benchmarks are dominated by Python/rusqlite call fixed overhead
   (`docs/PERFORMANCE.md`: about 2.8 µs/call), so flags can only speed up the function
   body. Even doubling the body changes the total by only tens of percent (Amdahl's law).
3. What helps most is **`target-cpu=native` (local measurement only)** and **PGO**.
   Even combined, a realistic expectation is 10–25 % on pure-function microbenchmarks
   and 3–10 % at the SQL level **(estimate)**. Given the noise band (PERFORMANCE.md
   treats anything under 1.3× as noise), a 5 % difference cannot be judged without
   repeated measurement.
4. On this machine **BOLT is not possible** (no PE/COFF support). `panic="abort"`
   targets size, and the speed expectation is low.
5. To seriously chase 5×, invest not in the compiler but in **algorithms**
   (improving function implementations as in the earlier "Optimizer round"). Flags
   merely skim a few points off "the last 10 %".

---

## 1. Current Settings (Facts Read from the Repo)

### 1.1 Cargo.toml (the relevant part, verbatim)

```toml
[lib]
crate-type = ["cdylib", "rlib"]

[profile.release]
lto = true
codegen-units = 1
strip = true
```

- 204 dependency packages (count of `name =` lines in `Cargo.lock`), 90 `.rs` files
  under `src/modules` (measured). Everything is linked into one DLL with the `full` feature.
- release DLL: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll`
  = **7,292,416 bytes** (measured, as of 2026-12-19 12:50).

### 1.2 .cargo/config.toml (verbatim)

```toml
[build]
# GNU ld on Windows cannot handle non-ASCII paths, so keep target/ on an ASCII path.
target-dir = "C:/Users/Administrator/AppData/Local/Temp/opencode/sqlite-everything-target"
```

- Because the working directory is non-ASCII (`デフォルトプロジェクト`), `target/`
  is relocated to an ASCII path that GNU ld can handle. **For this reason, experiments
  with linker-related flags must be done especially carefully, keeping paths ASCII.**
- Currently `rustflags` is not set at all = **the CPU is the generic x86-64 baseline**.

### 1.3 build.ps1 (the essential part, verbatim)

```powershell
$mingw = 'C:\Users\Administrator\AppData\Local\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin'
$env:Path = "$env:USERPROFILE\.cargo\bin;$mingw;$env:Path"
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target'

if ($Release) {
    cargo build --release
    $dll = Join-Path $env:CARGO_TARGET_DIR 'release\sqlite_everything.dll'
} else {
    cargo build
    $dll = Join-Path $env:CARGO_TARGET_DIR 'debug\sqlite_everything.dll'
}

Write-Host "built: $dll"
python test\test_all.py $dll
```

- The linker is MinGW-w64 GNU ld (the `gcc.exe` driver, GCC 16.2.0, UCRT).
- Tests are `python test\test_all.py`; benchmarks are `python tools\bench.py`.

### 1.4 Toolchain (measured)

| Item | Value |
|---|---|
| host | `x86_64-pc-windows-gnu` |
| rustc | 1.100.1 (2026-11-25) |
| LLVM | 23.1.5 |
| CPU | Intel Core i7-14700 (Raptor Lake, `native - currently raptorlake` in `rustc --print target-cpus`) |
| AVX2 | Supported (Raptor Lake) |
| AVX-512 | Effectively disabled (disabled on consumer Raptor Lake) |
| Linker | MinGW-w64 GNU ld / GCC 16.2.0 (UCRT) |

### 1.5 Summary of the Current State

| Setting | Current | Source |
|---|---|---|
| `opt-level` | release default = 3 (not explicit) | Cargo default |
| `lto` | `true` (= `"fat"`) | Cargo.toml |
| `codegen-units` | 1 | Cargo.toml |
| `strip` | `true` | Cargo.toml |
| `panic` | `unwind` (default) | not explicit |
| `overflow-checks` | `false` (release default) | not explicit |
| `target-cpu` | unspecified (baseline) | no rustflags in `.cargo/config.toml` |
| `target-feature` | unspecified | same |

**Interpretation**: fat LTO + CGU=1 is the strongest "pay build time for performance"
setting available. The remaining levers are limited to (a) the CPU instruction set,
(b) profile-guided optimization, (c) fine-tuning local code generation, and (d) flags
for the C side (SQLite itself).

---

## 2. Expected Ceiling and Why "5× Is Impossible"

Here we organize, with evidence, why "5× through compiler settings" is impossible.

1. **The major optimizations are already applied.** With fat LTO and CGU=1,
   inlining, constant folding and devirtualization of indirect calls already happen
   cross-crate. Any further flags are for "the last few to a dozen percent".
2. **Call fixed overhead cannot be removed by the compiler.** The SQL benchmark loops
   over `cur.execute(...).fetchone()`, and the fixed overhead of Python/rusqlite/SQLite
   VM is about 2.8 µs per call (measured statement in `docs/PERFORMANCE.md`). Even if
   the function body took zero time, the total time would bottom out at this overhead.
3. **Rule of thumb**: the sum of additional compiler measures over an already-optimized
   release build is usually in the 10–30 % range (estimate). Even with
   `target-cpu=native` + PGO combined, around 20–30 % on pure-function microbenchmarks
   and a few to ~10 % at the SQL level are realistic.
4. **Where 5×-class differences appear**: (a) comparison with a debug/unoptimized build,
   (b) local improvement of specific loops through vectorization (2–4× is possible),
   (c) algorithm changes. "The whole extension 5× faster with flags alone" does not
   hold, given 1–3 above.

> All numbers are estimates. To confirm with measurement, use the protocol in §6.

---

## 3. List of Approaches (12)

| # | Approach | Expected improvement (estimate) | Portability | Risk | Implementation cost | Recommendation |
|---|---|---|---:|---:|---:|---:|
| 1 | Make `opt-level = 3` explicit | 0% (already applied) | No impact | Low | Minimal | ○ (explicit only) |
| 2 | `lto = "fat"` | Status quo (already applied) | No impact | Low | Done | ◎ (keep) |
| 3 | `codegen-units = 1` | Status quo (already applied) | No impact | Low | Done | ◎ (keep) |
| 4 | `target-cpu=native` | 3–10% overall / 5–15% pure function | **Large (not distributable)** | High (crashes) | Small | △ (measurement only) |
| 5 | `+avx2` + runtime dispatch | 5–30% on target functions | Preserved | Medium (unsafe) | Medium–high | ○ (design study) |
| 6 | PGO | 2–8% overall / 5–15% pure function | Preserved | Medium (representativeness) | Medium | ◎ (the main candidate) |
| 7 | BOLT | 5–15% (typical Linux values) | Preserved | High | High | ✕ (impossible in this environment) |
| 8 | `panic = "abort"` | 0–3%, smaller size | Preserved | **High (instant process death)** | Small | △ (measurement only) |
| 9 | `strip = true` | 0% speed | No impact | Low (debuggability) | Done | ◎ (keep) |
| 10 | `overflow-checks = false` | 0% (already default) | No impact | Low | Minimal | ○ (explicit only) |
| 11 | Inlining hints | 1–5% | No impact | Low–medium | Low | ○ (hot path only) |
| 12 | `-C llvm-args` | 0–3% | No impact | Medium (reproducibility) | Low | △ (experiment only) |

Supplementary measures (outside the numbered approaches): C-side `CFLAGS` (§4.13),
`-Z build-std` (§4.14).

---

## 4. Details of Each Approach

### Approach 1: Make `opt-level = 3` explicit

- **Mechanism**: LLVM's `-O3`, maximizing loop unrolling, vectorization, inlining, etc.
  Since the release profile default is 3, there is no numerical difference today.
- **Expected improvement**: 0% (already applied; a configuration fact, not an estimate).
  In general the difference from `opt-level = 2` is within ±5%, and `-O2` is sometimes
  faster (due to icache pressure from larger code) **(estimate)**.
- **Portability**: no effect.
- **Risk**: none. Only longer build time.
- **Implementation cost**: one line.
- **Verdict**: making `[profile.release] opt-level = 3` explicit fixes the "intent",
  but does not change performance. An A/B against `opt-level = 2` is worth measuring once.

### Approach 2: `lto = "fat"`

- **Mechanism**: combine all crates' LLVM bitcode into one and optimize (whole-program
  analysis). This enables cross-module inlining, resolving indirect calls, and dead
  code elimination.
- **Expected improvement**: already applied via `lto = true` (= fat) → 0% more from here.
  In general the difference from no-LTO is 5–20% (estimate); from thin LTO, 0–5% (estimate).
- **Portability**: no effect.
- **Risk**: increased build time and memory (204 packages, 7.3 MB DLL).
- **Implementation cost**: already configured.
- **Verdict**: keep. Dropping to thin LTO to speed the dev loop is an option, but sacrifices a few percent of performance.

### Approach 3: `codegen-units = 1`

- **Mechanism**: consolidate code generation for LLVM into a single module, maximizing
  in-crate inlining and optimization. When combined with fat LTO it also affects the number of LTO partitions.
- **Expected improvement**: already 1 → 0% more. In general moving from the default (around 16) to 1 gives 3–10% (estimate).
- **Portability**: no effect.
- **Risk**: no parallel code generation, so builds are slow.
- **Implementation cost**: already configured.
- **Note**: overriding `codegen-units` or `opt-level` via `[profile.release.package."*"]`
  causes per-package builds and dilutes fat LTO's benefit. Treat touching dependency
  crates individually as a last resort.

### Approach 4: `target-cpu=native`

- **Mechanism**: `-C target-cpu=native` enables the host CPU's instruction set
  (raptorlake on this machine). This makes AVX2, FMA, BMI1/2, ADX, POPCNT, etc.
  available, improving auto-vectorization, instruction selection and branch optimization.
- **Expected improvement**: 5–15% on CPU-bound functions (hash, vector distance, regex,
  compression, JSON parsing); 3–10% at the SQL level because it is diluted by call
  fixed overhead **(estimate)**.
- **Portability**: **a major problem**. The generated DLL assumes AVX2 etc. and
  crashes instantly with an illegal instruction on unsupported CPUs. **It cannot be
  used for a distributed build.**
- **Risk**: crashes (old CPUs), reduced build reproducibility (build-machine
  dependence), confusion with the WASM target (never specify it when following `docs/WASM.md`).
- **Implementation cost**: small (one environment variable + rebuild all dependencies).
- **Concrete example on this machine**:

```powershell
# Measurement only. Use a separate target-dir so as not to break other builds' caches.
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target-native'
$env:RUSTFLAGS = '-C target-cpu=native'
cargo build --release
```

- **Portable middle ground**: `-C target-cpu=x86-64-v3` (AVX2 generation; Intel from
  2013, AMD from 2015). It keeps most of native's benefit while still running on older
  CPUs. `x86-64-v4` (AVX-512) is pointless here since this CPU effectively disables AVX-512.

### Approach 5: `target-feature=+avx2` + runtime dispatch

- **Mechanism**: keep the generic x86-64 baseline, implement only the functions that
  use AVX2 as unsafe functions annotated with `#[target_feature(enable = "avx2")]`,
  and branch at runtime with `is_x86_feature_detected!("avx2")` (`std::arch`). Adding
  `-C target-feature=+avx2` **globally** breaks portability just like Approach 4, so the
  correct approach is to combine it with per-function attributes.
- **Expected improvement**: 5–30% on target functions (estimate), e.g. vector ops,
  hashing, distance computation. Because a check costs once per call, it can hurt short functions.
- **Portability**: preserved (runtime detection). The branch and code bloat remain.
- **Risk**: correctness of unsafe (call restrictions of `target_feature` functions),
  maintaining two implementations, test coverage. regex, blake3 and others already do
  runtime dispatch internally, which overlaps with writing our own.
- **Implementation cost**: medium–high (selecting functions, implementing, benchmarking, verifying).
- **Concrete example (conceptual)**:

```rust
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hamming_avx2(a: &[u8], b: &[u8]) -> u64 { /* implement with std::arch */ }

#[cfg(target_arch = "x86_64")]
fn hamming(a: &[u8], b: &[u8]) -> u64 {
    if is_x86_feature_detected!("avx2") {
        unsafe { hamming_avx2(a, b) }   // the call is unsafe
    } else {
        hamming_scalar(a, b)
    }
}
```

### Approach 6: PGO (Profile-Guided Optimization)

- **Mechanism**: (1) an instrumented build with `-C profile-generate`, (2) run
  representative workloads to collect a profile (`.profraw`), (3) merge with
  `llvm-profdata merge`, (4) apply with `-C profile-use`, prioritizing the branches
  and functions that are actually taken for inlining, block placement and branch-prediction hints.
- **Expected improvement**: commonly 5–15% for Rust code, and 10–20% for parser/interpreter
  workloads. Because this extension is dominated by SQL call fixed overhead, **2–8%
  (SQL overall)**, **5–15% on pure-function microbenchmarks (estimate)**.
- **Portability**: fully preserved (the profile is machine-specific, but the generated code is baseline).
- **Risk**: if the workload is unrepresentative it can backfire (paths absent from the
  profile get deprioritized). Build time doubles and the procedure is more complex.
- **Implementation cost**: medium (add llvm-tools, script it, run tests/benchmarks twice).
- **Concrete example on this machine**:

```powershell
# 0) Prerequisite (if llvm-profdata is missing)
rustup component add llvm-tools

$toolchainBin = "$env:USERPROFILE\.rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin"
$profdata = Join-Path $toolchainBin 'llvm-profdata.exe'
$pgoDir = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-pgo'
New-Item -ItemType Directory -Force $pgoDir | Out-Null

# 1) Instrumented build
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target-pgo-gen'
$env:RUSTFLAGS = "-C profile-generate=$pgoDir"
$env:LLVM_PROFILE_FILE = "$pgoDir\sx-%p-%m.profraw"
cargo build --release

# 2) Run representative workloads (tests + benchmarks + real queries)
$dll = Join-Path $env:CARGO_TARGET_DIR 'release\sqlite_everything.dll'
python test\test_all.py $dll
python tools\bench.py $dll

# 3) Merge the profiles
& $profdata merge -o "$pgoDir\merged.profdata" (Get-ChildItem $pgoDir -Filter *.profraw | ForEach-Object FullName)

# 4) Optimized build
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target-pgo-use'
$env:RUSTFLAGS = "-C profile-use=$pgoDir\merged.profdata"
cargo build --release
```

- **Caveat**: always use an `llvm-profdata` from the **same LLVM 23.1.5 line as
  rustc** (profdata from a different LLVM may not be readable). The C-side SQLite is
  GCC and outside PGO's scope.

### Approach 7: BOLT

- **Mechanism**: relayout the linked binary based on an execution profile (hot/cold
  splitting of basic blocks, function placement optimization). It helps after LTO.
- **Expected improvement**: 5–15% for typical large binaries (estimate).
- **Portability**: only code layout changes, so generated-code semantics do not change.
- **Risk**: **LLVM BOLT mainly targets ELF (Linux), and PE/COFF Windows DLLs are not
  supported**. Profile collection also assumes Linux's `perf`. It cannot run on this machine.
- **Implementation cost**: high (Linux environment, perf, BOLT toolchain).
- **Verdict**: defer in this environment. Reconsider if a plan to ship Linux artifacts emerges.

### Approach 8: `panic = "abort"`

- **Mechanism**: do not generate unwind tables and landing pads; on panic call
  `abort()`. This reduces code size and enables optimizations that assume unwind semantics are absent.
- **Expected improvement**: 0–3% speed (estimate, often nearly no difference). Size
  drops by a few to 15% **(estimate, not measured)**.
- **Portability**: no effect.
- **Risk**: **high**. This DLL is loaded into hosts like sqlite3.exe or a Python process.
  With `panic = "abort"`, any panic inside the extension kills the entire host process
  instantly (SQLite cannot return `SQLITE_ERROR`). Even today, unwinding across the
  `extern "C"` boundary aborts, so the difference is mainly "Rust-side `catch_unwind`
  stops working" plus code size. The design assumes no panic at the sqlite3 extension
  FFI boundary, and this changes the behavior when that assumption breaks to "certainly
  crashes".
- **Implementation cost**: small (one line), but verification (fuzzing, all tests) is mandatory.
- **Verdict**: worth trying for measurement. Not recommended as the distribution default.

### Approach 9: `strip = true`

- **Mechanism**: remove symbols and debug info from the artifact.
- **Expected improvement**: 0% speed (only load time and file size; the icache impact
  is negligible). The current 7,292,416 bytes is the stripped value (measured).
- **Portability**: no effect.
- **Risk**: stack traces and symbol resolution become unavailable, making production
  triage harder. `strip = "debuginfo"` (keeping symbols) is a middle ground.
- **Implementation cost**: already configured.
- **Verdict**: keep. Strip only on release; use a separate profile for CI analysis.

### Approach 10: `overflow-checks = false`

- **Mechanism**: remove integer overflow checks. This is the release profile default,
  so nothing changes.
- **Expected improvement**: 0% (already default). If checks were on, about 1–5%
  **(estimate, for arithmetic-heavy code)**.
- **Portability**: no effect.
- **Risk**: disabling checks turns bugs into silent wrapping. Keep checks on in dev and
  fuzzing (`[profile.dev] overflow-checks = true` / a fuzz profile).
- **Implementation cost**: minimal (just make it explicit).
- **Verdict**: make `[profile.release] overflow-checks = false` explicit to fix the
  intent; do nothing more.

### Approach 11: Inlining hints

- **Mechanism**: `#[inline]` (hint to expand small functions cross-module),
  `#[inline(always)]` (force), `#[inline(never)]` / `#[cold]` (move error paths to a
  cold region and keep the hot path dense).
- **Expected improvement**: 1–5% (estimate). With fat LTO, cross-module inlining already
  works, so the extra gain is small. Abusing `#[inline(always)]` can pressure the icache
  and backfire.
- **Portability**: no effect.
- **Risk**: code bloat, longer builds, backfire.
- **Implementation cost**: low (but measure one function at a time).
- **Where it pays**: the hot path of function-registration dispatch, small conversion
  helpers, error construction (`#[cold]`). `#[inline(always)]` is a last resort.

### Approach 12: `-C llvm-args`

- **Mechanism**: pass LLVM pass and code-generation options directly through rustc.
- **Examples (validity depends on the LLVM version)**:

```powershell
$env:RUSTFLAGS = '-C llvm-args=-unroll-threshold=600'
# Other examples worth trying: -C llvm-args=-enable-machine-outliner (size reduction)
```

- **Expected improvement**: mostly 0–3% (estimate). Occasionally 5–10% if it lands, but rarely.
- **Portability**: no effect (same code).
- **Risk**: with the new PassManager (LLVM 23), legacy options are sometimes silently
  ignored. They disappear with rustc updates. Not reproducible, hard to share with a team.
- **Implementation cost**: low, but each flag needs an A/B, so the return is low.
- **Verdict**: experiment only. If adopted, append the reason and measurement to this document.

### 4.13 Supplementary: C-side (SQLite itself) flags

- **Mechanism**: `rusqlite` → `libsqlite3-sys` compiles SQLite's C code with GCC via the
  `cc` crate. On GNU toolchains, C code does not participate in Rust's LTO
  (cross-language LTO needs clang + lld). Because `:memory:` SQL execution also goes
  through this C code, C-side optimization cannot be ignored.
- **Expected improvement**: 1–5% (estimate).
- **Portability**: with `-march=native`, not distributable, same as Approach 4.
- **Risk**: CFLAGS propagate to every C dependency. `-O3` is on by default, but
  `-march=native` must be set deliberately.
- **Implementation cost**: small.

```powershell
# Measurement only
$env:CFLAGS = '-O3 -march=native'
cargo build --release
```

### 4.14 Supplementary: `-Z build-std` (nightly only)

- **Mechanism**: rebuild std / core / alloc ourselves, applying target-cpu to std too.
- **Expected improvement**: 2–8% (estimate).
- **Portability**: same constraint as Approach 4 (when set to native).
- **Risk**: requires nightly, long build times, toolchain churn.
- **Implementation cost**: medium.
- **Verdict**: defer for this repository, which runs on stable.

---

## 5. Concrete Settings for This Machine (Summary)

### 5.1 Settings to Keep in the Repo (status quo + explicit)

Make `[profile.release]` in `Cargo.toml` "self-explanatory" (performance unchanged):

```toml
[profile.release]
opt-level = 3        # Same as the default. Make it explicit and fixed
lto = "fat"          # Same as true. Explicit
codegen-units = 1
panic = "unwind"     # Not abort, to protect the host process across the FFI boundary
overflow-checks = false
strip = true
```

Keep only the target-dir setting in `.cargo/config.toml`, and **do not set `rustflags`
permanently** (it would break CI and other developers' environments).

### 5.2 Local Measurement Build (not distributed)

```powershell
# Measure Approach 4 and Approach 6 separately. Use separate target-dirs so as not to break caches.
$env:CARGO_TARGET_DIR = 'C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target-native'
$env:RUSTFLAGS = '-C target-cpu=native'
cargo build --release
```

### 5.3 Portable Distribution Candidate

```powershell
# Allow up to the AVX2 generation (x86-64-v3). Intel from 2013 / AMD from 2015.
$env:RUSTFLAGS = '-C target-cpu=x86-64-v3'
```

The distribution principle is "baseline build + runtime dispatch for hot functions only
(Approach 5)". `native` is strictly for local ceiling checks.

### 5.4 A/B Profile Settings via Environment Variables (without touching Cargo.toml)

Cargo lets profile settings be overridden by environment variables:

```powershell
$env:CARGO_PROFILE_RELEASE_OPT_LEVEL = '2'   # compare against -O3
$env:CARGO_PROFILE_RELEASE_LTO = 'thin'      # compare against fat (also shortens build time)
cargo build --release
```

Do not forget to unset the environment variables after measuring (they persist in the session).

---

## 6. Measurement Protocol (to detect differences)

Because `docs/PERFORMANCE.md` treats "anything under 1.3× as noise", a 5–15% compiler
difference cannot be decided with a single run. The following is recommended.

1. **Same machine, same process setup**, alternating between the DLLs being compared,
   repeating 5–10 times, and comparing **medians**.
2. Always run `python tools\bench.py <dll>` and `python test\test_all.py <dll>` for
   each configuration (checking not only performance but correctness regressions).
3. Look at both the SQL level (including Python overhead) and pure-function
   microbenchmarks. It is normal for the former to be small and the latter large.
4. Also record DLL size and build time (7,292,416 bytes is the current baseline, measured).
5. If a difference is under 5%, state that it "may be noise" and do not use it for an adoption decision.

---

## 7. Recommended Roadmap (by Priority)

| Priority | Measure | Reason |
|---:|---|---|
| 1 | Build measurement infrastructure (repetition, median, size recording) | Within the 1.3× noise band, 5–15% differences are buried |
| 2 | PGO (Approach 6) | The largest expected gain while keeping distributability |
| 3 | Check the ceiling with `target-cpu=native` (Approach 4, measurement only) | To learn the upper bound of headroom |
| 4 | Design study of `x86-64-v3` + runtime dispatch (Approach 5) | To use AVX2 for distribution while preserving portability |
| 5 | C-side `CFLAGS` (§4.13, measurement only) | Cheap, with 1–5% expected |
| 6 | Inlining hints (Approach 11, hot path only) | A small improvement. Measure as you go |
| 7 | `panic="abort"` / `llvm-args` / BOLT (Approaches 7, 8, 12) | Risk and cost do not justify the expected gain |

---

## 8. Conclusion

- The current `Cargo.toml` is already near the ceiling of release optimization (fat LTO + CGU=1).
- The remaining headroom is `target-cpu`, PGO, local hints and C-side flags, and even combined it is realistically **10–30% (pure functions, estimate) / a few to ~10% (SQL overall, estimate)**.
- **5× is impossible through compiler settings alone.** To chase 5×, move to algorithm improvements.
- Whatever the setting, confirm a reproducible difference with the protocol in §6 before adopting it. All numbers in this document are estimates, not measurements.
