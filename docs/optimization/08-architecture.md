# 08. Architecture redesign: structure if built from scratch, and the path to 5x

> Historical analysis: function counts in this document (779) are from the
> analysis date; the current build registers 926.

Scope: `sqlite-everything` (a single SQLite loadable extension, Rust, 90 modules / 779 functions at the time of this analysis; the current build has 926).
This document considers "how would we restructure it from scratch" under the assumption that we are aiming for 5x, compares each proposal's mechanism, expected factor, portability, risk, and implementation cost, and ends with a final recommendation.

> **On the numbers**
> - **Measured** = values measured this time on this machine (Windows / GNU toolchain, release DLL, 2026-12-19). A ±10–20% swing in a single measurement is treated as noise.
> - **Estimated** = figures derived from code structure, measurements, and general compiler/CPU behavior. Not asserted. Every factor is labeled "estimated".
> - Benchmark conditions: 176-character ASCII text, `select ... from t` (100k rows), Python 3 `sqlite3`, existing release DLL (`lto=true`, `codegen-units=1`).

**Overview.** This document asks where 5x can come from for a SQLite extension and compares architecture-level options (A–I). The central observation is that per-call boundary overhead plus up to three copies per string call caps lightweight functions at around 2x, while body-dominated functions (regex, JSON, distance, aggregates) can plausibly reach 5x or more. The strongest lever is not micro-optimization but reducing the number of UDF calls (proposal I: aggregates, TVFs, batching), backed by a portable build profile and a zero-copy return ABI.

---

## 1. Current structure (fact check)

### 1.1 Numbers

| Metric | Value | Source |
|---|---:|---|
| Module files (`src/modules/*.rs`) | 90 | directory |
| `register()` functions | 89 | source scan |
| `create_scalar_function` calls | 847 | source scan |
| Aggregate / window registrations | 37 | source scan |
| Collation registrations | 3 | source scan |
| Custom functions registered in a full build | 779 | `docs/FUNCTIONS.md` |
| Total in `pragma_function_list` (including built-ins) | 1,038 | measured |
| Rust source lines | 68,627 | source count |
| Release DLL size | 7,292,416 bytes | measured |
| Debug DLL size | 106,985,060 bytes | measured |
| `load_extension` time | median 1.40 ms | measured |
| Cargo feature count | 85 (including `default` / `full`) | `Cargo.toml` |
| `[profile.release]` | `lto=true`, `codegen-units=1`, `strip=true` | `Cargo.toml` |
| `target-cpu` / `panic` | defaults (baseline / unwind) | `Cargo.toml`, `.cargo/config.toml` |
| Use of SIMD / `target_feature` | effectively zero (a single `#[inline(always)]`) | source scan |

### 1.2 Call path

```text
SQL statement (prepared)
 └─ VDBE OP_Function
      └─ FuncDef.xSFunc                                   ← SQLite core function pointer
           └─ call_boxed_closure::<F, T>                    ← extern "C" monomorphized by rusqlite at registration
                ├─ catch_unwind
                ├─ sqlite3_user_data(ctx)                   ← API table (atomic load + indirect call)
                ├─ Context { args: Values::from_raw_parts(argv, argc) }
                ├─ (*boxed_f)(&mut ctx)                     ← direct call into the closure body
                │    ├─ ctx.get::<Option<String>>()         ← sqlite3_value_text + String copy (alloc #1)
                │    ├─ body computation → String / Vec<u8>  (alloc #2)
                │    └─ (for aggregates, a Box per group)
                └─ sql_result → ToSql → sqlite3_result_text(..., SQLITE_TRANSIENT)
                                                           ← another copy on the SQLite side (alloc #3)
```

What was confirmed (cross-checked by reading the rusqlite 0.44 source):

- Scalar functions are monomorphized per registration into `call_boxed_closure::<F, T>`. The closure is passed to `user_data` via `Box::into_raw`, and at call time `(*boxed_f)(&mut ctx)` is a **typed direct call**. There is no Rust `dyn` indirect call here.
- `FromSql for String` is `value.as_str().map(ToString::to_string)`, i.e. it **always copies** the input text. `Context::get_raw(i) -> ValueRef<'_>` allows reading it by borrow instead.
- `ToSql for String/str` is `assign_transient_text` (`SQLITE_TRANSIENT`), so SQLite **copies the return value once more**.

### 1.3 Measured call cost

**One call per row (Python loop, `fetchone`):**

| Query | Measured | Meaning of the difference |
|---|---:|---|
| `select 1` | 1.31 µs/op | Python + statement execution only |
| `select ?` | 2.05 µs/op | Includes the string-bind copy |
| `select length(?)` (built-in) | 2.18 µs/op | |
| `select sx_version()` (own UDF, 0 args) | 2.08 µs/op | UDF boundary + about 0.77 µs |
| `select slugify(?)` | 3.51 µs/op | Boundary + string conversion + body |
| `select sha256(?)` | 3.02 µs/op | |

**Set-based (100k rows, one result from `sum(...)`, looping in SQL):**

| Expression | Measured ns/row | Difference from baseline (214 ns) |
|---|---:|---:|
| `sum(length(t))` (baseline) | 214 | — |
| `sum(length(slugify(t)))` | 1,030 | 818 |
| `sum(length(normalize_ws(t)))` | 1,162 | 950 |
| `sum(length(reverse(t)))` | 824 | 608 |
| `sum(length(word_count(t)))` | 697 | 481 |
| `sum(length(hex_encode(t)))` | 665 | 449 |
| `sum(length(upper(t)))` (built-in) | 647 | 431 |
| `sum(length(sha256(t)))` | 424 | 212 |
| `sum(length(base64_encode(t)))` | 513 | 302 |
| `sum(regex_match(t, '\d+'))` | 7,038 | 6,827 |
| `median(length(t))` (100k-row aggregate) | 249 | — |

### 1.4 Observations

1. **Total UDF cost per row is about 600–1000 ns for string functions** (measured). Even the built-in `upper()` is 431 ns/row, so the extension boundary is not unusually heavy.
2. **Rust function-pointer indirection is not the main cause.** The SQLite→xFunc indirect call always remains for an extension, and the closure call is already direct. What is heavy is the number of SQLite API calls, argument/return copies, allocations, and the function body.
3. **One string call involves up to 3 allocations** (input copy, body output, TRANSIENT copy to SQLite).
4. **For boundary-dominated functions (light text processing), even an infinitely fast body caps at around 2x** (estimated; see the Amdahl calculation in §2).
5. **For body-dominated functions (regex, JSON, distance, aggregates), 5x or more is realistically achievable** (estimated).
6. **Current measurements include the Python loop's fixed cost (1.3–2.8 µs)**, which dilutes structural differences. Structural comparisons should use set-based measurement or a C harness.

---

## 2. Definition of "5x" and the ceiling

### 2.1 5x of what

A 5x claim requires fixing the target.

| Target | Realism of 5x | Reason |
|---|---|---|
| Overall throughput (any SQL workload) | low (est.) | Depends on the ratio of boundary fixed cost to body. Impossible for light-function-heavy work |
| Hot function categories (regex / JSON / distance / compression) | medium–high (est.) | Engine replacement leaves 2–10x room |
| Specific heavy queries (TVF, aggregates, batch APIs) | high (est.) | The number of calls itself can be reduced. Existing example: regex TVF + LIMIT gives 1e4–1e6x (`docs/PERFORMANCE.md`) |
| Startup / load time | low | Already 1.4 ms |

### 2.2 Amdahl's-law ceiling (estimated)

`speedup = 1 / ((1 - f) + f / S)` (f = fraction of time that can be optimized, S = factor for that part).

Example: if `slugify` is 1,000 ns/row (boundary 300 ns + body 700 ns) (estimated):

| Measure | Calculation | Result (estimated) |
|---|---|---:|
| Body 5x | 1000 / (300 + 140) | 2.3x |
| Boundary zero | 1000 / 700 | 1.4x |
| Both (body 5x + boundary zero) | 1000 / 140 | 7.1x |

So **5x holds only for functions that are "heavy body, light boundary"**. For light functions, no matter how much the structure changes, around 2x is the ceiling (estimated).

---

## 3. Comparison of proposals (overview)

| # | Proposal | Expected factor (est.) | Portability | Risk | Cost | Priority |
|---|---|---|---|---:|---:|---:|
| A | Statically expand all functions into one module with macros | overall 1.0–1.1x | no impact | medium | high (15–25 person-days) | low |
| B | Generate the function table in `build.rs` | perf 1.0x / much better maintainability | no impact | low–medium | medium (5–10 person-days) | high |
| C | C/Zig/SIMD kernels only on hot paths | hot functions 2–5x, overall 1.2–1.5x | reduced | high | high (20–40 person-days) | medium |
| D | Profile-unit builds (tiny/standard/full/max-perf) | 1.0x alone, 1.02–1.05x with `panic=abort` | improved | low | low–medium (2–5 person-days) | high |
| E | PGO + BOLT | 1.05–1.2x, BOLT +2–8% | PGO portable / BOLT Linux-only | medium | medium (5–10 person-days) | medium |
| F | `target-cpu=native` + runtime dispatch | native 1.0–1.15x / dispatch + SIMD hot functions 2–4x | native is "this machine only" | high | medium–high (10–20 person-days) | medium |
| G | Shared-memory arena | 1.05–1.2x (allocation-bound functions) | no impact | medium | medium (10–15 person-days) | medium |
| H | Zero-copy return ABI | 1.03–1.1x (small) / 1.1–1.5x (large BLOB) | no impact | medium | medium (8–12 person-days) | medium |
| I | Boundary-reduction API (aggregates, TVF, batch) [added] | 5–100x for the target workload | no impact | medium | medium (10–20 person-days) | highest (if aiming for 5x) |

"Priority" is a judgment balancing contribution to 5x against risk. The next chapter details each proposal.

---

## 4. Details of each proposal

### A. Statically expanding all functions into one module with macros

**How it works**

A macro like `define_fn!` lists all functions as `fn` items and consolidates them into a single dispatcher (a few `extern "C"` shims per arity) holding a `match id`. `user_data` carries only the function ID. The current 847 monomorphized shims and `Box`es disappear.

**Expected factor: overall 1.0–1.1x (estimated).** Basis:

- Rust closure calls are already direct, and the only indirect call is SQLite's `FuncDef.xSFunc` (which cannot be removed while it is an extension).
- UDF total cost is measured at 600–1000 ns/row. Shaving a few ns to tens of ns from a layer inside that is only 1–5% (estimated).
- Side benefits: smaller code (est. 5–15%), possibly faster compilation, and macros preventing missing registrations.

**Effect on portability**: none. No CPU-specific code is produced. Unrelated to `target-cpu=native`.

**Risk**: medium. Macro debuggability, error messages, and `cfg` attribute handling get worse. Concentrating all functions in one file makes review hard. One macro change ripples to all 779 functions. The thick test suite (`test/`) means verification is still possible.

**Implementation cost**: high (est. 15–25 person-days). Rewriting 90 files + macro design + regression.

**Verdict**: **Do not do it.** Worst performance-per-cost, and its premise (eliminating function-pointer indirection) does not match the measurements. A last resort if code size must be cut.

---

### B. Compile-time code generation (generate the function table in `build.rs`)

**How it works**

Make a function manifest (`functions.toml` or declarative attributes in modules) the single source of truth, and have `build.rs` generate and `include!` the following:

- the `cfg` tree equivalent to `src/modules/mod.rs`
- the `register()` call sequence in `lib.rs`
- profile → feature-set definitions (proposal D)
- test lists and input for `docs/FUNCTIONS.md`
- (optional) per-arity dispatcher tables (a lightweight version of A)

**Expected factor: performance 1.0x.** Registration happens once at load time (measured load time 1.4 ms) and does not affect the hot path. The value is maintainability, completeness, and reducing the cost of implementing later proposals.

**Effect on portability**: none. Generated artifacts are platform-independent.

**Risk**: low–medium. Build reproducibility, worse IDE completion, `build.rs`'s own build time, hard-to-read generation errors. A policy decision is needed on whether to commit the generated artifacts.

**Implementation cost**: medium (est. 5–10 person-days).

**Verdict**: **Do this first.** It is not about performance, but it is the foundation for D, F, and A, and it structurally eliminates a class of bugs where the slim and full builds register different sets.

---

### C. Hybrid: C/Zig/SIMD kernels only on hot paths

**How it works**

Turn only the "body" of hot functions chosen by profiling into kernels, with a thin Rust adapter doing just argument and return conversion. Candidates and basis:

| Function family | Measured / status | Replacement example | Expected (est.) |
|---|---|---|---|
| regex | `regex_match` 7.0 µs/row (measured) | PCRE2 JIT / Hyperscan | 2–10x |
| JSON | parse on every call | simdjson / statement cache | 2–5x |
| Vector distance | scalar implementation | hand-written AVX2/AVX-512 | 2–8x |
| Compression | flate2 | zlib-ng / zstd | 2–4x |
| CSV / UTF-8 | scalar | simdcsv / simdutf8 | 2–5x |

Zig's role: using `zig cc` as the C compiler lets one toolchain cross-compile to every target and also allows portable SIMD with `@Vector`. Rather than mixing Zig in as a "runtime", **using it as the cross-compiler for C kernels** is the realistic option. If staying pure Rust, use `core::arch` intrinsics + cfg (stable) or crates like `wide` (`std::simd` is unavailable on stable).

**Expected factor: 2–5x for hot functions, 1.2–1.5x overall (estimated).** Amdahl with hot functions at 30–50% of runtime. The only area where 5x is possible, but not 5x overall.

**Effect on portability**: reduced. A C/Zig toolchain is needed on every CI OS (mingw C compiler on Windows GNU, Clang on macOS, GCC/Clang on Linux). PCRE2 JIT is unavailable on wasm, so an interpreter fallback is needed. Using `target-cpu=native` on the C side brings the same SIGILL problem as proposal F, so C kernels also need baseline + runtime dispatch.

**Risk**: high. Loading non-memory-safe code into the host's SQLite process. Two-language maintenance, supply chain, license checks (PCRE2 is BSD-3, simdjson Apache-2.0, zstd BSD, compatible with MIT/Apache-2.0). It may also show no gain when measured.

**Implementation cost**: high (est. 20–40 person-days). Functions are independent, so it can be rolled out incrementally.

**Verdict**: after profiling pins down the hotspots. Start by experimenting with regex and distance, and abandon if measured gain is below 2x.

---

### D. Building by "profile" rather than per-function features

**How it works**

Keep the 85 features but add named presets on top:

| Profile | Content (example) | Intended user |
|---|---|---|
| `tiny` | minimal text, math, json | Embedded, WASM, size-conscious distribution |
| `standard` | text, math, json, crypto, time, path, validate, stats | General applications |
| `full` | the current `full` | Everything |
| `max-perf` | `standard` or `full` + `target-cpu=native` + `panic=abort` + PGO | **This machine only (do not distribute)** |

Only `max-perf` emits a build-time warning, and its artifact name gets a `-native` suffix.

**Expected factor: 1.0x alone.** `panic=abort` removes the landing pads for rusqlite's `catch_unwind`, giving 1.02–1.05x (estimated) and a few % smaller size. The full `max-perf`, bundling PGO and SIMD below, is 1.2–1.4x (estimated).

**Effect on portability**: improved. Keep the default portable and separate "for this machine" under an explicit name. Profiles become the vessel for the portability policy.

**Risk**: low. Profile names may not match user demand, and feature-combination explosion remains under the profiles. `panic=abort` crashes the host process on panic, so it is not the default (even though fuzzing guarantees zero panics today, unwind is the safe default).

**Implementation cost**: low–medium (est. 2–5 person-days).

**Verdict**: **Early.** Its direct performance effect is small, but it is essential as the framework for deciding "how much of F/E goes into the distributed artifact".

---

### E. Profile-guided optimization (PGO) and BOLT

**How it works**

- PGO: build with `-Cprofile-generate=<dir>` → run representative workloads (`test/test_all.py`, `test/test_modules.py`, larger CSV/JSON/compression processing, `tools/bench*.py`) → `llvm-profdata merge` → rebuild with `-Cprofile-use=<merged.profdata>` alongside LTO.
- Where PGO helps: branch layout, inlining decisions for hot functions, and **value profiling of indirect calls** (placing code near the xFuncs among the 779 that are actually called).
- BOLT: relocate the linked binary using a profile. **Primarily targets Linux ELF, with no practical way to apply it to Windows PE/COFF DLLs** (estimated; the main development environment is Windows).

**Expected factor: PGO 1.05–1.2x (estimated; 5–15% is typical for large, branch-heavy code), BOLT a further +2–8% (estimated, Linux only).** The more a workload concentrates on a few hot functions out of 779, the closer to the ceiling.

**Effect on portability**: PGO profiles are CPU-independent (workload-dependent), so they can be used for portable artifacts. However, they depend on the LLVM version. BOLT is Linux-only.

**Risk**: medium. Profile staleness, workload overfitting, longer CI, reproducibility (discipline needed on whether to commit profiles or generate them in CI).

**Implementation cost**: medium (est. 5–10 person-days including CI).

**Verdict**: once the benchmark and profiling infrastructure are stable. PGO is nearly harmless, so measure and discard it if the gain is below 5%.

---

### F. Native target CPU + runtime dispatch

**How it works**

- Default is baseline (x86-64 = SSE2, aarch64 = NEON, wasm32 explicitly specified).
- Only `max-perf` uses `-C target-cpu=native`.
- For distribution, **runtime dispatch**: at load time use `is_x86_feature_detected!` to choose the kernel and swap the implementation **at registration time** (zero per-call branching). `#[target_feature(enable="avx2")]` functions are called unsafely, but since the choice is confined to initialization the safety boundary is narrow. Keep the granularity at "the whole loop", not per small UDF (`#[target_feature]` functions cannot be inlined, so branch cost would eat the gain).

**What `target-cpu=native` breaks (this project's specific context)**

1. **SIGILL in distributed artifacts**: SQLite extensions ship as Python wheels, Node modules, and Docker images to other machines. A binary assuming AVX-512 dies instantly on a CPU without AVX2.
2. **Mismatch between build and run machines**: CI containers, VMs, heterogeneous cloud nodes.
3. **Hybrid CPUs**: P-cores and E-cores may support different instructions. `is_x86_feature_detected!` caches the result from the first executing core, so migration can cause a false detection.
4. **Loss of reproducibility**: neither benchmarks nor binaries can be compared across machines.
5. **Disabled or error during cross-compilation** (when host and target differ).
6. **Meaningless for WASM** (wasm32 is also a supported target, as `wasm_shim.rs` shows).
7. **Floating-point differences**: Rust does not enable fast-math so reassociation does not happen, but target-features change LLVM's auto-vectorization and FMA contraction, which can change the least-significant bits. Consistency with the determinism promise in `docs/ARCHITECTURE.md` must be checked.
8. **Excessive instruction choice**: AVX-512 downclocking and code-size growth can make things slower.

**Expected factor: `native` alone 1.0–1.15x (estimated).** For this kind of string/hash-heavy code, 5–10% is typical. Runtime dispatch chosen at init is nearly free. Combined with SIMD kernels, hot functions reach 2–4x (estimated).

**Effect on portability**: `native` means "this machine only". Dispatch is portable. They should be treated as distinct things even within proposal F.

**Risk**: high (SIGILL, false detection, non-reproducible CI, `unsafe`).

**Implementation cost**: medium–high (est. 10–20 person-days).

**Verdict**: do not make `native` the default. Runtime dispatch only when C (SIMD kernels) is introduced, and only at kernel entry points.

---

### G. Shared-memory arena

**How it works**

Reset a thread-local bump arena (e.g. reuse a 256 KiB buffer) per call, and place argument conversion, regex captures, JSON temporaries, CSV parsing, and aggregate intermediates on it. Aggregates span calls, so use a per-group arena (or a Vec pool). Move results into memory owned by SQLite (paired with proposal H). Borrow inputs with `ctx.get_raw(i).as_str()`, eliminating the `String` copy (alloc #1).

**Expected factor: 1.05–1.2x for allocation-bound functions (estimated), 1.02–1.1x overall.** Basis: up to 3 allocations per string UDF. On Windows malloc/free is about 30–60 ns each (estimated), so 2–3 of them is 100–150 ns/row (estimated). Against the measured slugify 818 ns/row, that is 12–18% (estimated). For large intermediates (CSV/JSON/zip) memory peak also drops.

**Effect on portability**: none. Thread-locals work on every target, and wasm is single-threaded.

**Risk**: medium. Lifetimes, aliasing, `unsafe`, arena bloat, leaking aggregate state. SQLite assumes one thread per connection so thread-locals are safe, but if the host moves a connection between threads the cache must be tied to the connection.

**Implementation cost**: medium (est. 10–15 person-days; efficient together with H).

**Verdict**: mid-stream, together with H. Its effect is easy to measure.

---

### H. Zero-copy return ABI

**How it works**

Currently the return value is copied again via `SQLITE_TRANSIENT` (§1.2). Instead:

- Write directly into a buffer allocated with `sqlite3_malloc64`, and **pass `sqlite3_free` as the destructor** to `sqlite3_result_text64` / `sqlite3_result_blob64`, transferring ownership.
- For functions that can return the input as-is (already normalized, not truncated, ...), do not use `SQLITE_STATIC` by default (it depends on the lifetime of SQLite's value register); if making an exception, document the lifetime justification.
- Bypass rusqlite's `ToSql` and provide a custom output type that calls `sqlite3_result_*` directly through the loadable extension's API table.

**Expected factor: 1.03–1.1x for small return values (estimated), 1.1–1.5x for large BLOBs (compression, zip, base64) (estimated), 1.02–1.05x overall.** Since the copy is proportional to result size, 1 MB BLOBs benefit most. The reduced memory peak is worth more than the speed.

**Effect on portability**: none (API table only; identical on all targets).

**Risk**: medium. Ownership or destructor mistakes crash the host process. Misusing `SQLITE_STATIC` causes use-after-free.

**Implementation cost**: medium (est. 8–12 person-days).

**Verdict**: together with G. Even at about 1.05x, one safe output type benefits every function.

---

### I. [Added] Boundary-reduction API (aggregates, TVF, batch)

**If aiming for 5x, this is the main event.** Structural changes cannot remove the floor of one UDF call per row, but reducing the number of calls removes the floor.

- Aggregates: consolidate "many rows → one result" like `median` (already implemented).
- TVF: `regex_matches(pattern, text)` is already implemented, and combined with `LIMIT` has examples of 1e4–1e6x improvement (`docs/PERFORMANCE.md`).
- JSON: cut per-call parsing with a statement cache (`docs/BENCHMARKS.md` lists it as the next candidate).
- Batch: an API that processes several values in one call (SQLite has no vector UDF, so substitute TVF / aggregates).

**Expected factor: 5–100x for the target workload (estimated).** No portability impact. The risk is API design complexity and user education. Cost medium (est. 10–20 person-days).

---

## 5. The trade-off between "an extension others can use" and "fastest on this machine"

### 5.1 Two extremes

| | Extension others can use (portable) | Fastest on this machine (native) |
|---|---|---|
| Build | baseline ISA, no C, `panic=unwind` | `target-cpu=native`, PGO, `panic=abort`, BOLT |
| Gain (estimated) | baseline | +5–15% (+15–25% with PGO) |
| Distribution | yes | **no** (SIGILL) |
| Reproducibility | high | low |
| Support | all OSes via CI | only the machine it was built on |

### 5.2 Three-layer model (recommendation)

| Layer | Content | Distributed |
|---|---|---|
| L1 portable | baseline ISA, pure Rust, default profile | yes |
| L2 portable + dispatch | runtime CPU detection selects SIMD kernels. The same binary runs on all CPUs | yes |
| L3 native | `target-cpu=native` + local PGO + BOLT | **no** (research / local measurement only) |

- **Principle: distribute only L1/L2.** L3 is labeled `max-perf`, warns at build time, and is listed separately in benchmark tables.
- Numerically, `native` alone gains 5–10% (estimated), which does not justify SIGILL support, the CI matrix, and lost reproducibility. L2 (runtime dispatch) recovers 80–90% of it (estimated).
- PGO is CPU-independent so it can go in L2 (limited to the same LLVM version).
- When verifying performance in CI, use an explicit value like `-C target-cpu=x86-64-v3` rather than `native`. `native` changes results per runner CPU and cannot be compared.
- Release notes should report only L1/L2 numbers. L3 numbers must be labeled "reference: this machine".

---

## 6. Combinations and synergy

| Combination | Content | Overall factor (estimated) |
|---|---|---:|
| B + D | manifest + profiles | 1.0x (foundation) |
| D + F + E | max-perf: native + PGO + abort | 1.15–1.4x |
| G + H | arena + ownership-transfer ABI | 1.05–1.15x |
| C + F | SIMD kernels + registration-time dispatch | hot functions 2–4x, overall 1.2–1.5x |
| I alone | boundary reduction | 5–100x depending on the target |

There is synergy, but **even all together do not reach 5x overall** (estimated). To reach 5x you need I (boundary reduction) or focused investment in body-dominated functions.

Order dependencies:

- `build.rs` manifest (B) → profiles (D) → switching PGO (E) and SIMD (C).
- Benchmark infrastructure (set-based / C harness) → everything. Current Python-loop measurement hides the differences.
- Runtime dispatch (F) → when C kernels are introduced.
- Arena (G) → H (they share the same ownership model).

---

## 7. Final recommendation

### 7.1 Where to start (order)

1. **Redesign measurement (top priority)**: add a set-based benchmark (the form in §1.3) and, ideally, a C harness to `tools/`. Without removing the Python loop's 1.3–2.8 µs fixed cost, structural differences are buried in noise. **Do not optimize without measurement.**
2. **B: generate the function table in `build.rs`** (5–10 person-days, estimated): generate registration, features, tests, and docs from the manifest. The foundation for later proposals.
3. **D: profiles (tiny/standard/full/max-perf)** (2–5 person-days, estimated): bundle `panic=abort` and the settings below into `max-perf`, and document the no-distribution rule.
4. **G + H: borrowed arguments + arena + ownership-transfer return** (15–25 person-days, estimated): shared infrastructure that benefits every function. Target 1.05–1.15x (estimated).
5. **Pin down hotspots → C: SIMD/engine replacement** (start with regex and distance, 5–10 person-days each): abandon if below 2x.
6. **F: registration-time dispatch** only at SIMD kernel entry points (5–10 person-days, estimated).
7. **E: PGO** (once CI can reproduce it, 5–10 person-days, estimated). BOLT only if there is a Linux release.
8. **I: boundary-reduction API**, the top priority as a parallel track if aiming for 5x. Roll out the existing TVF and aggregate success stories horizontally.

### 7.2 What not to do

- **Do not do A (macro expansion of everything).** Its premise about indirect calls does not match the measurements, and it is the most expensive.
- **Do not make `target-cpu=native` the default.** Distributed artifacts are always L1/L2. Native is only `max-perf` and "reference values".
- **Do not add PGO/SIMD before measuring.** Keep the discipline of discarding anything below 5%.

### 7.3 How to realistically aim for 5x

- **Overall 5x is unrealistic** (estimated). As long as boundary fixed cost exists, around 2x is the ceiling for light-function-heavy workloads.
- **If aiming for 5x**: focus on body-dominated functions (regex, JSON, distance, compression, aggregates), and stack engine replacement (C) + registration-time dispatch (F) + PGO (E). Further reduce the number of calls with the boundary-reduction API (I). For a workload that satisfies all three, 5x or more is realistic (estimated).

---

## Appendix A: Basis for estimates and validation method

- The Amdahl calculations are based on the measured values in §1.3 and a boundary fixed cost of 200–400 ns/row (estimated).
- PGO 5–15%, `native` 5–10%, and SIMD 2–5x are estimates from general compiler-optimization experience, not measurements specific to this codebase.
- Validation method: run `tools/bench.py` (an improved set-based version) and `test/` before and after each measure, and compare on the same machine and input. Report factors as medians and reject differences under 10%.
- The measured values in this document come from a single measurement with no warm-up. They include ±10–20% variation.

## Appendix B: Queries used for the measurements in this document

```sql
-- Set-based (100k rows, t is one column of 176-character ASCII text)
create table t(t text);
select sum(length(t)) from t;                    -- baseline
select sum(length(slugify(t))) from t;
select sum(length(normalize_ws(t))) from t;
select sum(length(reverse(t))) from t;
select sum(length(word_count(t))) from t;
select sum(length(hex_encode(t))) from t;
select sum(length(upper(t))) from t;             -- comparison with a built-in
select sum(length(sha256(t))) from t;
select sum(length(base64_encode(t))) from t;
select sum(regex_match(t, '\d+')) from t;
select median(length(t)) from t;
```

```sql
-- One call per row (Python loop)
select 1;
select ?;
select length(?);
select sx_version();
select slugify(?);
select sha256(?);
```
