# 11. Multi-Language Strategy — How to Aim for 5× on the Premise That "Any Language Is Allowed"

> Status: **design only**. This document contains no implementation.
> Date: 2026-12-19
> Target: `sqlite-everything` (a SQLite loadable extension written in Rust)
> Read as evidence: `Cargo.toml`, `build.ps1`, `docs/PLATFORMS.md`, `docs/BENCHMARKS.md`, `docs/PERFORMANCE.md`, `docs/WASM.md`, `bindings/wasm/README.md`, `Cargo.lock`, `src/lib.rs`, `src/util.rs`, `src/modules/{vector,ann_index,string_metrics,jsonf,text,text_wide,unicode,crypto,crypto_more,hash_extra,base_extra,encoding_extra}.rs`
> Toolchain measured in this environment: rustc 1.100.1 (`x86_64-pc-windows-gnu`, bundled LLVM 23.1.5), gcc 16.2.0 (MinGW-W64 UCRT, WinLibs), `cargo-zigbuild.exe` present, Zig 0.17.1 as documented in `docs/PLATFORMS.md` (not on this shell's PATH)
> **Handling of numbers**: measured values cite their source in `docs/BENCHMARKS.md` / `docs/PERFORMANCE.md`; every other multiplier, time or effort figure is labeled **estimate**.

## Overview

The question is what language(s) to use if a 5× speedup is the goal. The answer
this document reaches is: **language choice alone almost never gives 5×**; 5×
comes from either switching to a mature library or changing the algorithm. It
recommends staying in Rust with `std::arch` intrinsics and runtime dispatch as the
first step, borrowing existing C/C++ libraries where they are clearly faster, and
reserving C kernels, Zig `@Vector` and assembly/wasm experiments for cases backed
by measurements. GPU is rejected outright because the data per call is too small
for the transfer cost.

---

## 1. Executive Summary

**Conclusion (3 lines):**

1. **5× is mathematically almost impossible for "one SQL function call"**. As `docs/PERFORMANCE.md` says, call overhead alone is about 2.8 µs, so however many times faster the kernel becomes, the end-to-end improvement has a ceiling (§4 derives the formula). 5× should be pursued at the two layers **(L1) the kernel alone** and **(L3) bulk processing (TVF / vtab / aggregation / ANN)**.
2. **The prime choice is the Rust core + Rust intrinsics (`std::arch`) with runtime dispatch**. Because they lower to the same LLVM, the generated code is equivalent to C intrinsics, at the lowest cost in extra toolchains, FFI and cross-target support. Mixing in C is worth it only when (a) borrowing a mature SIMD library (zlib-ng, yyjson, simdjson, PCRE2-JIT) or (b) validating an AVX-512/NEON kernel that is hard to write in Rust.
3. **Zig `@Vector` is promising as an experimental slot for "spreading SIMD across x86/ARM/wasm from one source"**; C++ `std::simd` and assembly are on hold until evidence appears; **GPU is rejected for this workload** (data is too small and transfer cost dominates).

**Recommended end state (a proposal):**

```
Rust core (SQL registration, parsing, semantics, fallback)
  ├─ Rust intrinsics kernels (stable, runtime dispatch)   ← first step
  ├─ C SIMD kernels (via the cc crate, AVX2 / wasm SIMD128) ← only where evidence exists
  ├─ Zig @Vector kernels (experimental, cross from one source) ← spike
  └─ Existing SIMD libraries (zlib-ng / yyjson etc.)       ← bulk areas only
```

---

## 2. Premises and Current State

### 2.1 Repository Shape

| Item | Content | Evidence |
|---|---|---|
| Crate type | `cdylib` + `rlib` (both a SQLite extension and Rust embedding) | `Cargo.toml:24-25` |
| Modules | 81 modules (individually enabled by feature flags, default `full`) | `src/modules/mod.rs` |
| Main dependencies | `blake3`, `sha2`, `regex`, `serde_json`, `rusqlite`, `flate2`, `zip`, `scraper`, `ureq` | `Cargo.toml:8-22` |
| release profile | `lto = true`, `codegen-units = 1`, `strip = true` | `Cargo.toml:145-148` |
| Build | `build.ps1` adds WinLibs mingw64 to PATH and builds into an ASCII-path `CARGO_TARGET_DIR` | `build.ps1:4-14` |
| Targets | Windows x86_64-gnu / Linux x86_64 and aarch64 / macOS x86_64 and aarch64 (CI) / wasm32-unknown-unknown | `docs/PLATFORMS.md:5-13` |
| wasm | Builds succeed, but there is no host execution or test harness | `docs/WASM.md`, `bindings/wasm/README.md` |
| `.cargo/config.toml` | Target directory only. No `RUSTFLAGS` or `target-cpu` settings | `.cargo/config.toml` |

**Important fact about the current state**: `build.rs` does not exist. No C has
been built yet. But `Cargo.lock` already contains `cc 1.15.0`, pulled in by
`blake3 1.8.9`, `ring 0.17.14`, `aws-lc-sys 0.48.0` and `sqlite-wasm-rs 0.7.1`. In
other words, **a build path that invokes a C compiler is already part of this
project**, so adding `cc` to build-dependencies introduces no new environment
requirement.

### 2.2 Current Performance Profile (measured + derived)

Measured values from `docs/BENCHMARKS.md:30-45` (176-character ASCII input,
`N = 5000`, end-to-end including the Python loop). The µs/op column is a simple
inversion of ops/sec (not a new measurement).

| Function | ops/sec (measured) | µs/op (derived) | Function | ops/sec (measured) | µs/op (derived) |
|---|---:|---:|---|---:|---:|
| slugify | 179,297 | 5.58 | sha256 | 314,917 | 3.18 |
| normalize_ws | 246,743 | 4.05 | md5 | 265,514 | 3.77 |
| levenshtein | 340,502 | 2.94 | json_get | 346,093 | 2.89 |
| regex_match | 99,010 | 10.10 | dec_add | 314,576 | 3.18 |
| regex_replace | 63,900 | 15.65 | time_bucket | 611,180 | 1.64 |
| vec_cosine | 387,372 | 2.58 | base64_encode | 308,478 | 3.24 |

According to `docs/PERFORMANCE.md:3-5`, **the Python/rusqlite call overhead alone is about 2.8 µs**. Most of the table is therefore "function body + 2.8 µs", and the body is often under a µs. This fact is the starting point of the discussion in §4.

### 2.3 What Is Already Optimized (Little Headroom)

| Area | Current state | Evidence |
|---|---|---|
| SHA-256/SHA-512 | `sha2` uses CPU feature detection via `cpufeatures` (an implementation using x86 SHA-NI) | `Cargo.lock`: `sha2 -> cpufeatures` |
| BLAKE3 | Upstream selects AVX2/AVX-512/NEON at runtime | `blake3` dependency |
| Levenshtein | Common prefix/suffix trimming + small-matrix DP + Myers bit-parallel for large matrices | `src/modules/string_metrics.rs:405-534` |
| Vector ops | f64 manually unrolled into 4 lanes (meaningful because FP addition order cannot be freely reassociated by LLVM) | `src/modules/vector.rs:226-290` |
| ANN distance | f32 computed with four f64 accumulators | `src/modules/ann_index.rs:590-614` |
| JSON path access | Scans the document directly without building `serde_json::Value` | `src/modules/jsonf.rs:18-22` |
| Regex | the `regex` crate (in-memory DFA) + pattern cache | `docs/BENCHMARKS.md:56-57` |

**Implication**: many hash functions already use SIMD/SHA-NI upstream. "Rewrite in
C for 5×" is nearly impossible there; the realistic targets are "functions where
upstream is still scalar" (MD5, SHA-1, SHA-3/Keccak, BLAKE2b, FNV family) or "our
own distance/string scanning".

---

## 3. Inventory of Hotspot Candidates

For each of the four families (hash / distance / string / JSON), we organize the
functions that actually exist in the code and their SIMD headroom. All multipliers
are **estimates**.

### 3.1 Hash

| Function | Implementation | Current state | SIMD headroom |
|---|---|---|---|
| `sha256` / `sha512` | `sha2` crate | Uses SHA-NI (x86) | **Almost none** (1.0–1.1x estimate) |
| `blake3` | `blake3` crate | Uses AVX2/AVX-512 | **Almost none** (1.0x estimate) |
| `md5` | `crypto_more` (RustCrypto) | Scalar | 1.0–1.3x estimate for a single buffer (state is serial). 4–8x if hashing multiple messages in parallel |
| `sha1` / `sha3_256` / `keccak256` / `blake2b_256` | `crypto_more` | Scalar | 1.0–1.5x estimate for a single buffer (Keccak is usually vectorized as 4-way with AVX-512) |
| `fnv1a_64` | `hash_extra` | Scalar (serial dependency) | **Inherently serial** alone and not SIMD-able. Only "parallel independent inputs" such as `simhash`'s token stream gives 3–6x estimate |

### 3.2 Distance

| Function | Implementation | Current state | SIMD headroom |
|---|---|---|---|
| `vec_dot` / `vec_cosine` / `vec_l2` / `vec_manhattan` | `vector.rs` | f64 4 lanes | 2–4x estimate for dimensions ≥ 64. At dimension 4 it is parse-bound at ~1x |
| `vec_topk` / `vec_topk_l2` | `vector.rs` | Re-parses candidate text every time | **"Parse reduction / caching" pays off before SIMD** (2–5x estimate) |
| ANN distance (`l2_sq_f32` etc.) | `ann_index.rs` | f32→f64 conversion + 4 accumulators | Most promising. 2–4x estimate (distance loop alone) |
| `hamming_hex` / `hamming_text` | `string_metrics.rs` | Scalar | 2–4x estimate for long inputs (popcount/pshufb) |
| `levenshtein` / `levenshtein_ratio` | `string_metrics.rs:409-534` | Myers bit-parallel | 1.2–2.0x estimate (carry propagation limits it) |
| `jaro` / `similarity` | `text.rs` | Scalar O(n·m) | 2–3x estimate for long strings |

### 3.3 String

| Function group | Implementation | SIMD headroom |
|---|---|---|
| ASCII-family `slugify` / `normalize_ws` / `word_count` / `starts_with_ci` etc. | `text.rs`, `text_extra.rs` | 2–4x estimate on the ASCII fast path (though overhead dominates for short strings) |
| `char_count` / `display_width` / `casefold` / `reverse_graphemes` | `unicode.rs`, `text_wide.rs` | Mostly Unicode table lookups, so **SIMD helps little** (1.0–1.3x estimate) |
| `base64_*` / `hex_*` | `crypto.rs` | A classic SIMD target. 3–6x estimate (bulk) |
| `base32/58/62/85/36`, `quoted_printable` etc. | `encoding_extra.rs`, `base_extra.rs` | 2–4x estimate depending on the encoding |
| CSV parsing (`csv_text`, `csv_vtab`, `csv_file_vtab`) | Byte scanning | 2–5x estimate for bulk. **The prime 5× candidate** |
| FTS tokenizers (`fts5_trigram`, `fts5_nfkc`) | Per-document scanning | 2–3x estimate for bulk |

### 3.4 JSON

| Function | Implementation | SIMD headroom |
|---|---|---|
| `json_get` / `json_has` / `json_type_of` / `json_sum` | Direct scan (`jsonf.rs`) | 1.5–2.5x estimate for long documents. ~1x for short ones |
| `json_format` / `json_pretty` | Parse with `serde_json` → reformat | Parser-bound. 1.0–1.2x estimate with a SIMD kernel. **Swapping the parser (yyjson/simd-json) is bigger** |
| `json_paths` / `json_sort_keys` / `json_merge_patch` | Build `serde_json::Value` | Same as above |
| `json5`, `yaml_json` | Their own parsers | Out of scope (different document structure) |

### 3.5 Adjacent Bulk Areas (Where 5× Is Realistic)

| Area | Current state | Effect of switching language (estimate) |
|---|---|---|
| Compression (`compress`, `zip_archive`, `xlsx_read`) | `flate2` (miniz_oxide) | **1.5–3x with zlib-ng (C)** estimate. Useful for real xlsx/zip queries |
| CRC32 (zip) | Software computation | 2–5x estimate with hardware CRC (SSE4.2/ARM CRC) |
| Regex | `regex` crate (in-memory DFA) | 0.58x vs sqlean in `docs/PERFORMANCE.md`. PCRE2-JIT might give 2–10x (huge dependency) |
| ANN build/query | `ann_index.rs` | 1.3–2x estimate for the whole query via SIMD distance |
| Aggregates (`median`, `percentile`, `stddev`) | Rust scalar | Depends on data size. Already heavily optimized (`docs/PERFORMANCE.md:29-36`) |

---

## 4. Defining "5×" and Designing the Measurement

### 4.1 Three Measurement Layers

| Layer | What is measured | Means | Goal (this document's proposal) |
|---|---|---|---|
| **L1 kernel** | The pure function body (ns/op) | Criterion (Rust) / a custom harness. Add long inputs (1 KiB, 16 KiB, 1 MiB) | **5x on 4+ kernels** |
| **L2 single SQL call** | Including `cur.execute(...).fetchone()` | Extend `tools/bench.py` | **1.1–1.3x counts as pass** |
| **L3 bulk** | The whole query (TVF / vtab / aggregation / ANN / zip) | New benchmarks (e.g. 1 MiB CSV, 100k-row aggregate, ANN 10k points) | **2x passes, 5x is a stretch goal** |

`docs/BENCHMARKS.md:64-75` itself lists "no warm-up, no median, no long-input
cases" as open issues. **Without an L1 benchmark foundation, every language decision
is a guess**. That is why Phase 0 comes first.

### 4.2 Why 5× Is Nearly Impossible at L2 (Derivation)

- Let `o` be call overhead, `k` the kernel time, and `s` the kernel speedup.
- Improvement `R = (o + k) / (o + k/s)`.
- `R < 5` ⇔ `o + k < 5o + k` ⇔ `0 < 4o`. In other words, **as long as `o > 0`, no amount of speedup reaches 5×**.
- The reachable ceiling is `R_max = 1 + k/o` as `s → ∞`. With `o ≈ 2.8 µs` (measured, `docs/PERFORMANCE.md`):
  - `k = 0.5 µs` → `R_max ≈ 1.18x`
  - `k = 5 µs` → `R_max ≈ 2.8x`
  - `k = 22 µs` → `R_max ≈ 8.9x` (5× needs `s > 5` and `k > 8o ≈ 22 µs`)
- In the measured table (§2.2), only regex has `k` above a µs. **Claiming 5× for short-input single calls of hash, distance, string and JSON functions is impossible.**

**Implication**: it is honest to limit the 5× claim to L1 and L3 while defining L2
as "1.1–1.3x passes". In addition, optimizations that lower `o` itself (fewer
`String` copies of arguments, caching Unicode normalization, avoiding re-parsing of
ANN vectors) often help more than SIMD or a language switch. Multi-language work is
an investment in `k`, and should run in parallel with investment in `o`.

### 4.3 Fairness Rules for Measurement

1. Same machine, same SQLite, same input, same thread count.
2. The baseline is **the current build** (`cargo build --release`, LTO, cgu=1). `-C target-cpu=native` is used only for "checking the ceiling" in comparisons, never for the shipped artifact (the distributed DLL does runtime dispatch).
3. Number variability: median of at least 5 runs, with warm-up. Differences under 10 % count as noise (following the policy in `docs/BENCHMARKS.md:61-62`).
4. Result agreement: integer functions (hash/encoding) **must match bit-for-bit**. Floating point (distance/similarity) may allow a relative error of `1e-12` against a scalar reference, and this must be stated in the test.
5. wasm cannot be measured without a host (wasmtime / Node), so wasm multipliers are treated as "not measured".

---

## 5. Candidate Approaches

Unless stated otherwise, each "expected multiplier" is an **estimate**. Effort is in person-days (**estimate**).

### Approach A: Rust Core + C SIMD Kernels (AVX2 / AVX-512 intrinsics)

**Outline**: compile C with `build.rs` + the `cc` crate and call it through `extern "C"`. Split the AVX2 and AVX-512 versions into separate TUs, and do runtime dispatch on the Rust side with `is_x86_feature_detected!`.

**Target functions (4 families)**

| Family | Kernel | Expected multiplier (estimate) |
|---|---|---|
| Hash | MD5/SHA-1 over multiple buffers (when batchable in an aggregate/TVF), `simhash` token stream | 1.5–4x (1.0–1.3x for a simple hash alone) |
| Distance | `vec_dot/l2/cosine` (dim ≥ 32), ANN `l2_sq_f32`, `hamming_hex` | 2–4x |
| String | base64/hex, ASCII classification, CSV scanning, UTF-8 validation | 2–5x (bulk) |
| JSON | Byte scanning of quotes/escapes/structure, `memchr`-style string skipping | 1.5–2.5x (long documents) |

**Build method**:
- `[build-dependencies] cc = "1"` (1.15.0 already in Cargo.lock).
- `build.rs` inspects `TARGET` / `CARGO_CFG_TARGET_ARCH` to select sources (see §9).
- x86_64: `-mavx2 -mfma` (AVX-512 in a separate TU with `-mavx512f -mavx512bw`).
- aarch64: `-march=armv8-a+simd` (NEON).
- wasm32: `-msimd128` (C compiler is clang or `zig cc`. LLVM 23.1.7 with the wasm target is listed in `docs/PLATFORMS.md`).
- For cross builds set `CC_<target>` / `CFLAGS_<target>` / `AR_<target>` (cc-rs precedence is `<var>_<target>` > `<var>_<target_with_underscores>` > `<build-kind>_<var>` > `<var>`).

**Expected multiplier (overall)**: up to 4–5x on specific kernels, 2–3x on average (estimate).

**Portability**: x86_64 (Windows/Linux/macOS) is fine with AVX2. aarch64 needs a separate NEON implementation. wasm needs a separate SIMD128 implementation. **Always keeping a scalar Rust fallback makes it run on all 6/6 targets**. With SIMD paths only, 3/6.

**Risks**: (1) unsafe FFI boundaries, (2) aligning C compilers across cross builds, (3) Rust LTO does not extend to C objects, making the boundary opaque, (4) AVX-512 downclocking (older Intel) and CPU support differences, (5) maintenance across two languages.

**Implementation cost**: 15–25 person-days (estimate: 4 kernels × 2–4 days + dispatch/tests/cross adjustment).

---

### Approach B: Zig `@Vector`

**Outline**: write SIMD kernels in Zig, build them as C-ABI (`callconv(.c)`) objects/static libraries with `zig build-obj` / `zig build-lib` from `build.rs`, and link with `cc` (or use `zig cc` as the C compiler).

**Target functions (4 families)**

| Family | Kernel | Expected multiplier (estimate) |
|---|---|---|
| Hash | `simhash` token stream, independent FNV streams | 2–5x |
| Distance | f32/f64 dot/l2/cosine, ANN distance | 2–4x |
| String | ASCII classification, hex/base64, CSV scanning | 2–5x |
| JSON | Byte scanning (vector compare + mask) | 1.5–2.5x |

**Build method**: Zig 0.17.1 (`docs/PLATFORMS.md:22`). Run commands like `zig build-lib -O ReleaseFast -target x86_64-windows-gnu simd.zig` from `build.rs` via `std::process::Command`, and emit `cargo:rustc-link-search` + `cargo:rustc-link-lib=static=...`. Using `zig cc` would treat it like C, but cc-rs does not know the `.zig` extension so it cannot be passed directly.

**Expected multiplier (overall)**: 2–4x. `@Vector` lowers to LLVM vector types, so the code is equivalent to C intrinsics (estimate).

**Portability**: **Among the best**. The same `@Vector` code compiles to x86 (AVX2/AVX-512), aarch64 (NEON) and wasm32 (SIMD128). However, the compatibility of Zig targets (e.g. `wasm32-freestanding` vs Rust's `wasm32-unknown-unknown`) must be verified at the ABI level.

**Risks**: (1) Zig 0.17 has rapid API churn, requiring a pinned toolchain, (2) `zig` is not on PATH today, (3) Cargo–Zig build integration is home-grown, (4) team learning cost, (5) UCRT compatibility between `zig cc` and WinLibs UCRT.

**Implementation cost**: 15–25 person-days (estimate).

---

### Approach C: C++ `std::simd`

**Outline**: write kernels with C++ `std::simd` (C++26) or `<experimental/simd>` (GCC 12+), compiled with `cc::Build::new().cpp(true)`.

**Target functions (4 families)**

| Family | Kernel | Expected multiplier (estimate) |
|---|---|---|
| Hash | Multi-buffer hashing (if present) | 1.5–3x |
| Distance | dot/l2/cosine, ANN distance | 2–4x |
| String | base64/hex, CSV, ASCII classification | 2–4x |
| JSON | Byte scanning | 1.5–2x |

**Build method**: `cc::Build::new().cpp(true).file("src/simd/kernels.cpp").flag_if_supported("-std=c++26")`. Whether GCC 16.2.0's libstdc++ provides `std::simd` is **unverified** (`<experimental/simd>` is assumed to exist). On Windows GNU, libstdc++ gets linked, so without static linking (`-static-libstdc++`) the DLL gains dependencies. wasm needs clang + libc++ and is high risk.

**Expected multiplier (overall)**: 2–4x (estimate, comparable to Approach A).

**Portability**: x86_64 Linux/Windows is fine. aarch64 depends on a cross C++ toolchain. macOS (clang + libc++) depends on the state of `std::simd`. wasm is hard. **About 3–4/6**.

**Risks**: (1) C++ runtime DLL size/dependencies, (2) `std::simd` implementation differences (GCC/clang/MSVC), (3) exception/RTTI settings, (4) no wasm.

**Implementation cost**: 15–30 person-days (estimate).

---

### Approach D: Assembly Hot Loops

**Outline**: write only the innermost loops in assembly. With Rust use `global_asm!` (stable); via C use `.S` files (GNU targets only).

**Target functions (4 families)**

| Family | Target | Expected multiplier (estimate) |
|---|---|---|
| Hash | popcount loop, parallel FNV streams | 1.2–3x |
| Distance | f64/f32 dot, l2, hamming | 2–5x (+0 to 20 % vs C intrinsics) |
| String | ASCII scan, base64 | 2–4x |
| JSON | Innermost loop of byte classification | 1.5–3x |

**Build method**: `global_asm!(include_str!("simd/x86_64/dot.s"))` (built into Rust) is the easiest to integrate. If assembling `.S` with `cc`, use mingw gcc's GAS syntax. Windows GNU is fine with GAS, but an MSVC target would need MASM syntax (this repo is GNU-only, so not needed for now). aarch64/wasm require separate asm, and wasm is practically impossible.

**Expected multiplier (overall)**: 2–5x, but the gain over C intrinsics is small, so **the worst return on investment** (estimate).

**Portability**: **The worst**. 1/6 on x86_64 GNU, separate implementations elsewhere.

**Risks**: register allocation, stack alignment, ABI, undebuggability, per-CPU branching. Tests cannot be written (only comparison against scalar references).

**Implementation cost**: 20–40 person-days (estimate).

---

### Approach E: GPU (not applicable)

**Outline**: CUDA / ROCm / Vulkan compute / WebGPU.

**Target functions (4 families)**

| Family | Target | Expected multiplier (estimate) |
|---|---|---|
| Hash | Large batch hashing | < 0.1x for small data |
| Distance | Large-scale ANN build | Possibly > 5x for millions of vectors |
| String | Large-scale CSV scanning | < 1x including transfer |
| JSON | Large-scale NDJSON parsing | < 1x including transfer |

**Why not applicable**:
1. A SQLite extension processes **hundreds of bytes to a few kilobytes per function call**. GPU kernel launch + transfer (a few µs to tens of µs over PCIe) exceeds the compute time.
2. Even the project's largest bulk processing is ANN 3,000 points × 64 dimensions (query 0.216 ms, `docs/PERFORMANCE.md:22-27`). The CPU is fast enough, and GPU transfer is more expensive.
3. Dependencies are huge (CUDA driver, ROCm, Vulkan), it does not run on wasm/aarch64/CI, and a DLL cannot be distributed.
4. GPUs win on batches of millions of elements or more, which does not fit a SQLite extension's call model.

**Expected multiplier**: N/A (below 1x for small data, estimate).
**Portability**: Almost none.
**Risk**: The highest.
**Implementation cost**: 60+ person-days (estimate). **Rejected.**

---

### Approach F: WebAssembly SIMD128

**Outline**: use 128-bit SIMD (`v128`) for the wasm32 target only. In Rust use `core::arch::wasm32` intrinsics; in C use `clang --target=wasm32 -msimd128` or `zig cc -target wasm32-freestanding -msimd128`.

**Target functions (4 families)**

| Family | Kernel | Expected multiplier (estimate) |
|---|---|---|
| Hash | 4 lanes of BLAKE3, parallel FNV | 1.5–2.5x |
| Distance | f32x4 dot/l2 | 1.5–3x |
| String | ASCII classification, base64 | 2–3x |
| JSON | Byte scanning | 1.5–2.5x |

**Build method**: in Rust, enable SIMD128 for `wasm32-unknown-unknown` (some versions require `-C target-feature=+simd128`). In C use clang (set `CC_wasm32_unknown_unknown`) or `zig cc`. As `docs/WASM.md` says, the wasm build succeeds, but **there is no execution host, so benchmarks cannot be taken**.

**Expected multiplier (overall)**: 1.5–3x (wasm only, estimate).

**Portability**: wasm only (1/6). Other targets are irrelevant.

**Risks**: (1) no wasm host/test harness exists, (2) SQLite integration in wasm needs a custom static-linking pipeline (`bindings/wasm/README.md:24-40`), (3) call cost through the JS host may eat the SIMD gains.

**Implementation cost**: 10–15 person-days for Rust intrinsics only, 20–30 person-days with C + harness construction (estimate).

---

### Approach G: Rust Only (Comparison Baseline)

**Outline**: `std::arch` intrinsics + `#[target_feature]` + `is_x86_feature_detected!`. wasm uses `core::arch::wasm32`, aarch64 uses NEON intrinsics.

**Target functions (4 families)**

| Family | Kernel | Expected multiplier (estimate) |
|---|---|---|
| Hash | `simhash` parallelization, popcount family | 2–5x |
| Distance | dot/l2/cosine, ANN distance | 2–4x |
| String | base64/hex, ASCII classification, CSV | 2–5x |
| JSON | Byte scanning (can use `memchr`) | 1.5–2.5x |

**Build method**: No extra toolchain. Branch on `#[cfg(target_arch)]` and call unsafe `#[target_feature(enable = "avx2")]` functions after runtime detection. `std::simd` (portable SIMD) is nightly-only, so on stable 1.100.1 we use `std::arch`.

**Expected multiplier (overall)**: same LLVM as C intrinsics, so **the difference is within ±10 %** (estimate).

**Portability**: **The best**. All targets rustc supports (6/6). wasm is written with `cfg(target_arch = "wasm32")` too.

**Risks**: maintaining unsafe intrinsics, testing CPU feature detection, confirming the stable scope of AVX-512 intrinsics.

**Implementation cost**: 10–15 person-days (estimate).

---

### Approach H: Plain C with Auto-Vectorization + Multiversioning

**Outline**: write no intrinsics and let `-O3 -mavx2` auto-vectorize. CPU branching is done on the Rust side, and the C side builds variants with separate function names (`__attribute__((target("avx2")))` per function).

**Target functions**: byte scanning of string/JSON, simple distance loops.

**Expected multiplier (estimate)**: 1.5–3x. Worse than hand-written intrinsics, but shorter code and easier maintenance.

**Portability**: Anywhere C compiles (6/6, SIMD quality depends on the target).

**Risks**: auto-vectorization is fickle (code changes across compiler updates), performance depends on the LLVM/GCC version.

**Implementation cost**: 5–10 person-days (estimate).

---

### Approach I: Adopt Existing SIMD Libraries

**Outline**: before writing custom kernels, borrow mature C/C++ libraries.

| Library | Language | Replaces | Expected multiplier (estimate) | License |
|---|---|---|---|---|
| `zlib-ng` | C | `flate2` (miniz_oxide) | 1.5–3x (compress/decompress) | zlib |
| `yyjson` | C | `serde_json` (read) | 2–4x | MIT |
| `simdjson` | C++ | `serde_json` (read) | 2–4x | Apache-2.0 |
| `PCRE2` (JIT) | C | `regex` crate | 2–10x (pattern-dependent) | BSD |
| `Highway` | C++ | Custom SIMD in general | Comparable to Approach A | Apache-2.0 |

**Target functions (4 families)**: JSON parsing (yyjson/simdjson), string/CSV (Highway), hash (existing libraries give little), distance (expressed via Highway).

**Build method**: `cc` / `cmake` crates. `zlib-ng` can almost be swapped in through `flate2`'s `zlib-ng` backend feature. `yyjson` is single-file C and easy via `cc`.

**Expected multiplier (overall)**: Limited in scope but **the most reliably large multipliers** (JSON 2–4x, regex 2–10x, compression 1.5–3x, estimate).

**Portability**: yyjson/zlib-ng are good (portable C). simdjson/PCRE2-JIT are limited to x86/ARM and fail on wasm.

**Risks**: more dependencies and attack surface, license management, wasm availability, larger SQLite extension size.

**Implementation cost**: 3–10 person-days per library (estimate).

---

## 6. Comparing the Approaches (Scorecard)

Weights (5 criteria): expected multiplier 30% / portability 20% / low risk 20% / low cost 15% / maintainability 15%. Scores 1–5. **All are the author's estimated scores**.

| Approach | Multiplier | Portability | Risk | Cost | Maintainability | Weighted sum | Rank |
|---|---:|---:|---:|---:|---:|---:|---:|
| G: Rust intrinsics | 3 | 5 | 4 | 4 | 5 | **4.05** | 1 |
| H: Plain C + auto-vectorization | 3 | 3 | 4 | 4 | 3 | **3.35** | 2 |
| A: C SIMD intrinsics | 4 | 3 | 3 | 3 | 3 | **3.30** | 3 |
| B: Zig `@Vector` | 4 | 4 | 2 | 2 | 3 | **3.15** | 4 |
| F: WASM SIMD128 | 3 | 2 | 3 | 3 | 4 | **2.95** | 5 |
| C: C++ `std::simd` | 3 | 2 | 2 | 2 | 2 | **2.30** | 6 |
| D: Assembly | 4 | 1 | 1 | 1 | 1 | **1.90** | 7 |
| E: GPU | 1 | 1 | 1 | 1 | 1 | **1.00** | 8 |
| I: Existing libraries | 4 | 3 | 3 | 4 | 3 | **3.45** | (reference) |

> Approach I is "using existing assets" rather than "switching languages", but it is listed for reference since it is the area closest to 5×.

---

## 7. Comparison with "Rust Only"

**Advantages of Rust only:**
- No extra toolchain, FFI boundary, or cross C-compiler adjustment. CI stays on the current 6 targets.
- LTO (`lto = true`, `codegen-units = 1`) extends over the kernels. Inserting C cuts optimization at the boundary.
- The unsafe surface can be limited to intrinsic calls and verified with `cargo test` / `cargo fuzz` (`fuzz/` is a cargo-fuzz setup).
- Same language and same tests on every target, including wasm/aarch64.

**Limits of Rust only:**
- `std::simd` (portable SIMD) is nightly-only. On stable you must write `std::arch` intrinsics per target.
- Mature C/C++ libraries (zlib-ng, yyjson, simdjson, PCRE2) cannot be used as-is. This is the biggest practical benefit of "multi-language".
- The stable status of AVX-512 intrinsics depends on the version (assumed available in this repo's 1.100.1, to be verified).

**Numeric expectation**: Since it is the same LLVM backend, hand-written kernel performance differs from C intrinsics by within ±10 % (estimate). **The language difference never makes a kernel 5× faster**. 5× comes only from "switching to an existing library" or "changing the algorithm (e.g. Myers, fewer parses)".

**Conclusion**: write in Rust first, and limit C to "borrowing libraries" and "validating AVX-512/NEON that Rust cannot express".

---

## 8. Recommended Architecture

### 8.1 Layer Structure

```
┌─────────────────────────────────────────────────────────┐
│ SQL registration layer (existing register(): src/modules/*.rs) │
│   Semantics, argument conversion, fallback stay here      │
├─────────────────────────────────────────────────────────┤
│ Kernel dispatch (Rust)                                   │
│   cfg(target_arch) + cached is_x86_feature_detected!       │
│   Always has a scalar reference implementation            │
├───────────────┬──────────────────┬───────────────────────┤
│ Rust intrinsics │ C (cc, AVX2 etc.)│ Zig @Vector (exper.) │
│ (stable)        │ wasm SIMD128     │ Cross from one source │
└───────────────┴──────────────────┴───────────────────────┘
```

### 8.2 Design Principles

1. **The scalar reference implementation is always correct**: SIMD is guaranteed by tests to "produce the same result". Integer functions must match bit-for-bit; floating point must stay within a relative error of `1e-12`.
2. **Coarse-grained dispatch**: not a per-element callback, but the whole loop as one FFI call (to eliminate boundary overhead).
3. **Add a `simd` feature flag**, and whether to include it in `full` is undecided (§12). It must still work in slim builds like `--no-default-features --features text,json`.
4. **Do not use `target-cpu=native` for artifacts**: the distributed DLL does runtime dispatch. `native` is for comparison only.
5. **Design benchmarks and tests together**: a Criterion `benches/` and one scalar-vs-SIMD property test per kernel.

### 8.3 Proposed Directory Layout (no implementation)

```
src/simd/
  mod.rs            # Public functions and runtime dispatch
  scalar.rs         # Permanent reference implementation (pure Rust)
  x86.rs            # std::arch intrinsics (AVX2 / SSE2)
  wasm.rs           # core::arch::wasm32 (SIMD128)
  aarch64.rs        # NEON (future)
  c/
    x86_avx2.c       # Approach A (only if needed)
    wasm_simd128.c
    include/sx_simd.h
build.rs             # Only if Approach A is adopted
benches/
  kernels.rs         # L1 benchmarks (Criterion)
```

---

## 9. Concrete Steps to Mix C with the `cc` Crate (Implementation Outline of Approach A)

> This is a **design outline**; nothing is implemented. The cc 1.15.0 API specification (TARGET / CC_<target> resolution order) follows the cc-rs documentation from Context7.

### 9.1 `Cargo.toml`

```toml
[build-dependencies]
cc = "1"          # 1.15.0 already in Cargo.lock (via blake3 etc.)

[features]
simd = []         # Additional feature flag (whether to include in full is undecided)
```

### 9.2 `build.rs` (outline)

```rust
// build.rs (outline. Not implemented)
fn main() {
    println!("cargo:rerun-if-changed=src/simd/c");
    println!("cargo:rerun-if-env-changed=CC");
    // Do nothing if the simd feature is disabled (leave the existing build unchanged)
    if std::env::var_os("CARGO_FEATURE_SIMD").is_none() {
        return;
    }

    let target = std::env::var("TARGET").unwrap();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let mut build = cc::Build::new();
    build.include("src/simd/c/include").warnings(false);

    match arch.as_str() {
        "x86_64" => {
            // Keep the AVX2 and AVX-512 versions in separate TUs (do not mix in one TU)
            build.file("src/simd/c/x86_avx2.c");
            build.flag_if_supported("-mavx2");
            build.flag_if_supported("-mfma");
            build.file("src/simd/c/x86_avx512.c");
            // Note: -mavx512f applies to the whole TU, so a per-function
            // __attribute__((target("avx512f,bw"))) is an alternative
            build.flag_if_supported("-mavx512f");
            build.flag_if_supported("-mavx512bw");
        }
        "aarch64" => {
            build.file("src/simd/c/arm_neon.c");
            build.flag_if_supported("-march=armv8-a+simd");
        }
        "wasm32" => {
            build.file("src/simd/c/wasm_simd128.c");
            build.flag("-msimd128");
        }
        _ => {} // Scalar Rust implementation only
    }

    // Builds libsx_simd.a and automatically emits cargo:rustc-link-lib=static=sx_simd
    build.compile("sx_simd");
}
```

### 9.3 C Side (outline)

```c
// src/simd/c/x86_avx2.c (outline)
#include <stddef.h>
#if defined(__AVX2__)
#include <immintrin.h>

double sx_dot_f64_avx2(const double *a, const double *b, size_t n) {
    __m256d acc = _mm256_setzero_pd();
    size_t i = 0;
    for (; i + 4 <= n; i += 4) {
        __m256d x = _mm256_loadu_pd(a + i);
        __m256d y = _mm256_loadu_pd(b + i);
        acc = _mm256_fmadd_pd(x, y, acc);
    }
    double tmp[4];
    _mm256_storeu_pd(tmp, acc);
    double s = (tmp[0] + tmp[1]) + (tmp[2] + tmp[3]);
    for (; i < n; i++) s += a[i] * b[i];
    return s;
}
#endif
```

### 9.4 Rust-Side Declaration and Dispatch (outline)

```rust
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_avx2(a: &[f64], b: &[f64]) -> f64 {
    extern "C" {
        fn sx_dot_f64_avx2(a: *const f64, b: *const f64, n: usize) -> f64;
    }
    sx_dot_f64_avx2(a.as_ptr(), b.as_ptr(), a.len().min(b.len()))
}

pub fn dot(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
        return unsafe { dot_avx2(a, b) };
    }
    scalar::dot(a, b)
}
```

### 9.5 Cross-Compilation Environment Variables

| Target | Example setting | Evidence |
|---|---|---|
| Windows x86_64 GNU (host) | `build.ps1` puts mingw64 on PATH. `CC` defaults to `gcc` | `build.ps1:4-5`, gcc 16.2.0 measured |
| Linux x86_64 | `$env:CC_x86_64_unknown_linux_gnu = "zig cc -target x86_64-linux-gnu"` (consistent with zigbuild) | `docs/PLATFORMS.md:8` |
| Linux aarch64 | `$env:CC_aarch64_unknown_linux_gnu = "zig cc -target aarch64-linux-gnu"` | `docs/PLATFORMS.md:9` |
| macOS | No Apple SDK in this environment, so C cannot be built either. Use clang on CI (macOS runner) | `docs/PLATFORMS.md:10-16` |
| wasm32 | `$env:CC_wasm32_unknown_unknown = "clang --target=wasm32-unknown-unknown"` (LLVM 23.1.7) or `zig cc -target wasm32-freestanding` | `docs/PLATFORMS.md:23` |

### 9.6 Caveats

- **LTO boundary**: Rust's `lto = true` does not extend to C objects. Do not slice C functions too finely; put the whole loop in one function.
- **panic / unwind**: Do not panic across the boundary from `extern "C"` into C and back from C into Rust (C does not unwind).
- **Symbol visibility**: C symbols are included in the final `cdylib` link. `strip = true` is the existing setting.
- **Reproducibility**: A TU compiled with `-mavx2` must never run on a CPU without AVX2. Always go through the Rust-side runtime detection.
- **Testing**: As long as `cargo test` passes, the C build runs automatically (via build.rs). CI should build all 6 targets with the `simd` flag both on and off.

---

## 10. Numeric Target Matrix (All Estimates)

Estimated multipliers at L1 kernel (long input, warm). `G` = Rust intrinsics, `A` = C AVX2, `B` = Zig, `C` = C++, `D` = asm, `F` = wasm SIMD128.

| Kernel | Current state (baseline) | G | A | B | C | D | F | 5x verdict |
|---|---|---:|---:|---:|---:|---:|---:|---|
| SHA-256 176B | SHA-NI (upstream) | 1.0x | 1.0x | 1.0x | 1.0x | 1.0–1.1x | 1.0x | No |
| MD5 176B | Scalar | 1.1x | 1.0–1.3x | 1.0–1.3x | 1.0–1.2x | 1.2x | 1.0–1.2x | No |
| SHA-3/Keccak | Scalar | 1.0–1.2x | 1.0–1.2x | 1.0–1.2x | 1.0x | 1.1x | 1.0x | No (single buffer) |
| `simhash` 1 KiB | FNV serial | 3–6x | 3–6x | 3–6x | 2–5x | 3–6x | 2–4x | **Yes** |
| f64 dot (dim 1024) | 4 lanes | 2–4x | 2–4x | 2–4x | 2–4x | 2–4x | 1.5–3x | Borderline |
| f32 l2 (ANN, dim 64) | f32→f64 4 lanes | 2–4x | 2–4x | 2–4x | 2–4x | 2–4x | 1.5–3x | **Yes** (loop alone) |
| `vec_cosine` (dim 4) | Parse-bound | ~1x | ~1x | ~1x | ~1x | ~1x | ~1x | No (reduce parsing first) |
| `levenshtein` 1 KiB | Myers | 1.2–2x | 1.2–2x | 1.2–2x | 1.2–1.8x | 1.2–2x | 1.1–1.6x | No |
| `jaro` 1 KiB | O(n·m) | 2–3x | 2–3x | 2–3x | 2–3x | 2–3x | 1.5–2x | Borderline |
| `hamming_hex` 1 KiB | Scalar | 2–4x | 2–4x | 2–4x | 2–3x | 2–4x | 2–3x | Borderline |
| base64 1 KiB | Scalar | 3–6x | 3–6x | 3–6x | 3–5x | 3–6x | 2–3x | **Yes** |
| hex encode 1 KiB | Scalar | 3–6x | 3–6x | 3–6x | 3–5x | 3–4x | 2–3x | **Yes** |
| JSON scan 10 KiB | Byte scan | 1.5–2.5x | 1.5–2.5x | 1.5–2.5x | 1.5–2x | 1.5–2.5x | 1.5–2x | No |
| `json_format` 10 KiB | serde_json | ~1x | ~1x | ~1x | ~1x | ~1x | ~1x | No (2–4x if the parser is swapped) |
| CSV scan 1 MiB | Byte scan | 2–5x | 2–5x | 2–5x | 2–4x | 2–4x | 1.5–3x | **Yes** |

**How to read it**: "5x Yes" is limited to **bulk or parallel independent input** such as base64/hex, simhash and CSV. Hashes of a single message, short-document JSON, and edit distance do not reach 5x.

---

## 11. Risks and Countermeasures

| Risk | Impact | Countermeasure |
|---|---|---|
| FFI/unsafe bugs (bounds, length, alignment) | Memory corruption | Property tests against scalar references, consolidate boundaries into one file; Miri does not cover C, so the C side gets static analysis + fuzzing |
| Floating-point result differences | Test failures, changed ANN recall | Specify relative error 1e-12. Integer functions must match bit-for-bit |
| C fails to build on cross targets | CI red | Keep the `simd` flag off by default and enable gradually. Document `CC_<target>` in CI |
| C build for wasm | Corrupted wasm artifacts | Start with Rust intrinsics only for wasm (the Rust version of Approach F) |
| AVX-512 downclocking / unsupported CPUs | Slower or crashes | Runtime detection + AVX2 as the main path, AVX-512 in an optional TU |
| Maintenance across two languages | Long-term debt | Limit C to "borrowing libraries", keep kernels in Rust |
| Benchmark reproducibility | Wrong language choice | Build the Phase 0 benchmark foundation first. Median + warm-up + long input |
| Increased DLL size/dependencies | Distributability | Avoid the C++ runtime (C or Rust). `strip` already set |
| Missing existing tests (wasm) | Optimizing unverified code | Include a wasm host (wasmtime/Node) harness in Phase 0 |

---

## 12. Roadmap (with Decision Gates)

| Phase | Content | Gate (condition to proceed) | Effort (estimate) |
|---|---|---|---|
| **0. Measurement foundation** | Criterion L1 benchmarks (long-input cases), L3 benchmarks (CSV/ANN/zip), evaluating a wasm host | Current values and variance are recorded, and a 10 % difference can be distinguished | 3–5 person-days |
| **1. Rust intrinsics** | Distance (dot/l2/cosine/ANN), hex/base64, ASCII/JSON scan. Runtime dispatch | 3 kernels at ≥ 2x on L1, no regression on L2 | 10–15 person-days |
| **2. Evaluating existing libraries** | zlib-ng (flate2 backend), yyjson PoC, PCRE2-JIT PoC | Adopt only those showing ≥ 2x on L3 | 5–10 person-days |
| **3. C kernels (Approach A)** | Only kernels found "unreachable from Rust" in Phase 1/2, via `cc` | C is ≥ 20 % faster than the Rust version and builds on all targets | 10–20 person-days |
| **4. WASM SIMD128** | Rust intrinsics for wasm, benchmarking on a host (wasmtime/Node) | ≥ 1.5x on the wasm host | 10–20 person-days |
| **5. Zig spike (Approach B)** | Write one identical kernel in Zig `@Vector` and compare | Equal to the C/Rust version (within 10 %) and easier to maintain | 5–10 person-days |
| **On hold** | C++ `std::simd`, assembly, GPU | Only if Phase 1–5 shows a need | – |

**Decision principle**: A kernel that does not reach 5x in Phase 1 will not reach it by changing languages (same LLVM). Change languages only for "algorithm" or "existing library" reasons.

---

## 13. Decisions and Open Questions

**Decisions (this design's proposal):**
- GPU (Approach E) is rejected.
- The first choice is Rust intrinsics (Approach G). C (Approach A) is limited to "borrowing libraries" and "verified differences".
- Assembly (Approach D) and C++ `std::simd` (Approach C) are on hold.
- The 5x claim is limited to L1 kernels and L3 bulk, and L2 passes at 1.1–1.3x.

**Open questions:**
- Whether to include the `simd` feature flag in `full` (including it adds a C toolchain requirement for all users).
- Whether to enable AVX-512 by default (CPU differences are large).
- Whether to formally adopt Zig (depends on Phase 5).
- What to use as the wasm host (wasmtime / Node / browser).
- Enforcing the practice of keeping `-C target-cpu=native` local-benchmark-only.

---

## 14. Appendix: Function Map (Verified)

| Family | Module | Representative functions |
|---|---|---|
| Hash | `crypto.rs` | `sha256`, `sha512`, `blake3`, `hmac_sha256`, `pbkdf2_sha256`, `hkdf_sha256` |
| Hash | `crypto_more.rs` | `md5`, `sha1`, `sha3_256`, `keccak256`, `sha384`, `blake2b_256`, `hmac_sha1` |
| Hash | `hash_extra.rs` | `fnv1a_64` |
| Distance | `vector.rs` | `vec_dot`, `vec_cosine`, `vec_l2`, `vec_manhattan`, `vec_topk`, `vec_quantize` |
| Distance | `ann_index.rs` | ANN build/query (`l2_sq`, `l2_sq_f32`, k-means) |
| Distance | `string_metrics.rs` | `hamming_hex`, `hamming_text`, `levenshtein_ratio`, `jaccard_tokens`, `dice_coefficient`, `cosine_tokens`, `simhash`, `minhash_signature` |
| String | `text.rs` | `slugify`, `normalize_ws`, `word_count`, `levenshtein`, `jaro`, `soundex`, `casefold`, `starts_with_ci` |
| String | `unicode.rs` / `text_wide.rs` | `char_count`, `display_width`, `reverse_graphemes`, `strip_accents_deep`, `visible_width` |
| String | `crypto.rs` / `encoding_extra.rs` / `base_extra.rs` | `base64_*`, `hex_*`, `base32/58/62/85`, `quoted_printable` |
| JSON | `jsonf.rs` | `json_get`, `json_has`, `json_type_of`, `json_format`, `json_paths`, `json_sum` |
| JSON | `json_extra.rs` | `json_keys`, `json_values`, `json_set_path`, `json_merge`, `json_deep_merge`, `json_sort_keys` |
| JSON | `json5.rs` / `yaml_json.rs` | JSON5 / YAML conversion |

---

*This document is a design proposal; no code, Cargo.toml or build.ps1 was changed. All numbers are estimates or measured values from existing documents.*
