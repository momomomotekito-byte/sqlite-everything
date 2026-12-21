# 09. Profiling Infrastructure — How to Decide Which Targets Can Yield 5×

> Historical analysis: function counts in this document (779) are from the
> analysis date; the current build registers 926.

> Status: design. This document covers policy, specification and procedure only; it does not change code.
> Related: `tools/bench.py`, `tools/bench_deep.py`, `tools/bench_compare.py`,
> `tools/bench_vec.py`, `docs/PERFORMANCE.md`, `docs/BENCHMARKS.md`
> Assumed environment: Windows / Intel Core i7-14700 (8 P-cores + 12 E-cores) /
> Python 3.14.7 / SQLite 3.50.4 (bundled with Python) / release build (LTO, codegen-units=1, strip)
>
> **Every number that appears in this document is an estimate.** The only values
> quoted as measurements are those already published in `docs/PERFORMANCE.md` and
> `docs/BENCHMARKS.md`. Any new number is explicitly marked "estimate" and must not
> be trusted until it is measured.

---

## Overview

This document answers one question: **which functions should we optimize to get a
5× speedup, and how do we decide that with evidence instead of intuition?** The
short answer is that we first have to build a trustworthy measurement harness,
because the current benchmarks are single-shot, noisy, and cover only about 30 of
the 779 functions (count at the time of this analysis; the current build has 926). Once fixed overhead is measured and subtracted, the functions
that do a lot of work per SQL call (aggregates, long inputs, row-proportional
processing) are the realistic 5× candidates, while fast scalar functions are not.
The sections below lay out the cost model, ten concrete measurement proposals, the
priority order, the acceptance thresholds, and the risks.

---

## 0. Summary

To aim for 5×, we must select functions that satisfy three conditions, rather than
picking "functions that merely look fast":
**(1) they take a large share of the time, (2) they are not buried under fixed
overhead, and (3) their headroom lies in the algorithm or in memory.**
The current benchmarks cannot tell us any of this.

This document reaches three conclusions:

1. **A 5× speedup is realistic only in areas that "do a lot of work in a single SQL
   call"** (aggregation, long text, row-proportional processing). For a scalar call
   that takes 3 µs, fixed overhead alone may account for 50–80 % of the total, so no
   matter how much faster the body becomes, the SQL-level speedup will not reach 5×
   (estimate).
2. **What we should measure first is the row-count scaling of aggregates and the
   per-call cost seen inside an in-SQL batch.** Because the Python loop's fixed
   overhead disappears there, the "body" of the 779 functions becomes directly
   visible.
3. **Make the benchmark harness statistical (warm-up, repetitions, median, confidence
   interval, baseline storage) within the first half day.** Unless we measure the
   noise, every later decision loses its justification.

---

## 1. Where We Stand

### 1.1 Structure of the current benchmarks

| Script | Cases | Repetitions N | Warm-up | Repeated measurement | Compared against | Output |
|---|---|---:|---|---|---|---|
| `tools/bench.py` | 12 scalar | 5,000 | none | none | none | stdout |
| `tools/bench_deep.py` | 21 (incl. 2 aggregates) | 3,000 (20 for PBKDF2) | once | none | none | stdout |
| `tools/bench_compare.py` | 18 | 5,000 (2,000 regexp, 200 aggregate) | once | none | sqlean | stdout |
| `tools/bench_vec.py` | build/query/recall | 100 queries | none | none | sqlite-vec | stdout |

Each of them measures a single interval with `time.perf_counter()` and reports
ops/sec directly. N per case is a hand-picked constant. Results are only printed to
the screen, never stored, and there is neither a regression-detection mechanism nor
any integration into CI.

### 1.2 Weaknesses (an honest list)

- **W1. Single measurement.** Every run happens once, with no repetitions, median or
  confidence interval. Even identical code can vary by a few percent to tens of
  percent between runs.
- **W2. Noise is never quantified.** `PERFORMANCE.md` says "anything under 1.3x is
  noise", but that is a felt threshold, not one derived from a distribution.
- **W3. Python loop fixed overhead.** Every op runs `cur.execute(sql, args).fetchone()`.
  `PERFORMANCE.md` says that "the Python/rusqlite call alone costs about 2.8 us".
  The smaller the function, the more this dominates the measured value.
- **W4. The fixed-overhead figure has no clear source and contradicts other records.**
  `time_bucket` in `BENCHMARKS.md` is 611,180 ops/s = 1.64 us/op, which cannot
  arise if fixed overhead were 2.8 us (the ceiling would be 357k ops/s). The two
  documents were probably produced on different machines, builds and inputs,
  which shows that **fixed overhead is not a constant**.
- **W5. The same function name is fed different inputs.** `bench.py` passes 176
  characters, `bench_compare.py` passes 352 characters (`TEXT * 8`). Numbers cannot
  be lined up across the docs.
- **W6. Only one input size.** Superlinear growth (Levenshtein, hashing, Markdown,
  SQL pretty-printing, deep JSON) is invisible; we only learn "slow or fast".
- **W7. Aggregate row counts and N are ad hoc.** `bench_deep.py` uses 1,000 rows;
  `bench_compare.py` uses 10,000 rows × 200 iterations. step and finalize are not
  separated, and row-count dependence is unknown.
- **W8. Coverage is extremely small.** Of 779 functions, only about 30 cases are
  measured. It is more likely than not that slow functions remain undiscovered.
- **W9. Memory is never observed.** There are no allocation counts, byte counts or
  peaks. A 5× headroom often comes from reducing copies rather than from a better
  algorithm.
- **W10. No regression detection.** The table in `PERFORMANCE.md` is a manual
  transcription of single-shot values; comparison against past values is not
  automated.
- **W11. Environment is barely recorded.** `BENCHMARKS.md` says only "OS: Windows".
  There is no git sha, DLL hash, compiler, CPU, power plan, or Python/SQLite version.
- **W12. Not reproducible.** `bench_compare.py` and `bench_vec.py` hard-code
  absolute paths under this machine's Temp directory, so they do not run in CI or on
  another machine.
- **W13. In-process A/B is sequential.** A is measured in full before B, so
  frequency drift, heat and cache state bias one side. There is no A/A test.
- **W14. The hybrid CPU is ignored.** The i7-14700 mixes P-cores and E-cores, and
  when the Windows scheduler migrates a thread the runtime can change a lot
  (estimated 20–50 % difference). There is no affinity pinning or priority setting.
- **W15. Output is human-oriented print only.** Without CSV/JSON, ranking, regression
  comparison and CI aggregation are all manual.

### 1.3 Internal inconsistency of the numbers (important)

`PERFORMANCE.md`'s "fixed overhead ~2.8 us" and `BENCHMARKS.md`'s `time_bucket`
1.64 us/op cannot both hold. `sha256` also differs between documents: 314,917 ops/s
(3.18 us/op) in `bench.py` versus 329,750 ops/s in `bench_compare.py`, for the same
function. The difference must come from input length, build or runtime environment,
but without records we cannot pin it down.

One design principle follows:
**never assume fixed overhead; measure it every time, in the same process, with
the same argument shapes, and subtract it.** Proposal 1 below specifies exactly this.

---

## 2. Measurement Model: Splitting Cost into Four Layers

We decompose a single observed time `t_obs` as follows (the formula is a design
model, not a measurement):

```text
t_obs(f, args) = t_loop + t_prepare + t_bind(args) + t_step(f) + t_out + t_jitter
t_step(f)     = t_vdbe + t_args + t_body(f) + t_ret
```

| Layer | Contents | Estimated order |
|---|---|---:|
| L0: Python | `cur.execute` + `fetchone` + tuple creation | 0.5–1.0 us (estimate) |
| L1: SQLite VDBE | stepping a prepared statement, argument binding, `sqlite3_value` conversion | 0.5–1.5 us (estimate) |
| L2: function body | the Rust implementation (B) | 0 to tens of us |
| L3: internals | allocation, JSON parsing, regex, sorting | breakdown of the body |

Simplified: `t_obs ≈ F(arity, type) + B(f) + ε` (`F` = fixed overhead, `B` = body,
`ε` = noise). `F` lies somewhere between 1.6 and 2.8 us (estimate, because of the
inconsistency in §1.3).

### 2.1 Three modes for separation

| Mode | SQL shape | What it measures |
|---|---|---|
| A: end-to-end | `select f(?, ...)` | F + B |
| B: floor | `select ?1`, `select length(?)`, `select abs(?)`, `select sx_version()` | F (per arity/type) |
| C: in-SQL batch | a recursive CTE calls `f` N times and consumes the result with `sum(length(...))` | one Python call + N×(F + B) |

Subtraction:

```text
B ≈ t_A − t_B                                   (error amplification for fast functions)
B ≈ (t_C − t_loop) / N − (t_B_batch − t_loop) / N   (stable for both slow and fast)
```

A SQL sketch of the batch (design example):

```sql
WITH RECURSIVE c(i) AS (
  SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 10000
)
SELECT sum(length(sha256(?))) FROM c;
```

**Pitfalls:**
- The extension's functions are registered with `SQLITE_DETERMINISTIC` (`src/util.rs::flags`).
  If an argument is a **literal**, SQLite folds the call once at prepare time.
  Always pass a **bound parameter** or an expression that changes per row.
- If the return value is not consumed, the optimizer may eliminate the call, so
  always use it, e.g. via `sum(length(...))`.
- The cost of generating CTE rows itself (estimated tens of ns/row) is cancelled out
  by measuring the floor batch the same way.

### 2.2 Aggregates need a different model

```text
t_agg(n) = t_init + n × (t_value_read + t_step) + t_finalize
```

By varying the row count n over {100, 1k, 10k, 100k} and doing a linear regression,
we can separate **the slope = per-row cost (value read + step)** from **the intercept
= finalize**. Since `median` at 10k rows runs at 1,933 ops/s = 517 us/call (measured,
PERFORMANCE.md), the per-row cost is about 52 ns (estimate). The fixed overhead of
1.6–2.8 us is only 0.3–0.5 % here. **Aggregates are the best observation window for
the 5× search.**

---

## 3. Measurement Proposals (9 + 1)

For each proposal: mechanism / information gained / implementation cost (estimate) /
caveats.

### Proposal 1: Separate SQL-level and pure-function-level measurement (subtracting fixed overhead)

**Mechanism**
- Measure modes A/B/C from §2.1 in sequence, in the same process, on the same
  connection, with the same input.
- Provide a floor per arity and argument type: `select ?1` (0 args), `select length(?)`
  (TEXT 1), `select abs(?)` (INT 1), `select ?1 || ?2` (TEXT 2), `select sx_version()`.
- For aggregates, sweep row counts per §2.2 and separate step and finalize by regression.
- Output `F`, `B`, `B/F`, and per-row cost.

**Information gained**
- An empirical effective fixed overhead F (per arity/type), which resolves the
  contradiction in §1.3.
- A clear classification of whether "the body is slow" or "the glue layer is slow".
- The upper bound on 5× potential: `max_speedup ≈ t_obs / F`.

**Implementation cost**: medium (estimated 1–2 days). The minimal approach is to
build a shared harness in `tools/bench_lib.py` and use it from the four existing
scripts.

**Caveats (noise sources, pitfalls)**
- Subtraction amplifies error. When `B << F` the relative error grows by `F/B`, so
  fast functions must always be measured in batch mode.
- F depends on the argument type (TEXT vs INT vs BLOB have different conversion
  costs). Compare only with matched types.
- A batch makes the statement long, increasing SQLite VM instructions and memory.
  Keep N around 10k and measure the floor batch at the same N.
- An aggregate's "per row" cost includes value conversion. To see step alone,
  also take the difference against the built-in `sum(x)`.

### Proposal 2: Automatic sweep and ranking of all 800+ functions

**Mechanism**
- Enumeration: subtract host built-ins from `pragma_function_list` (the same
  technique as `test/fuzz_smoke.py`). The current build has **779 functions**
  (`docs/FUNCTIONS.md`). Classify scalar/aggregate/window via the `type` column.
- Argument specs: `test/test_all.py` (86 checks) and `test/test_modules.py` (279)
  already contain representative calls for every function. Extract `select <name>(...)`,
  replace literals with `?`, and bind them. For functions without a spec, try generic
  samples like `fuzz_smoke.py`, and **record functions that return an error as
  skipped** (do not measure them).
- Measure each function per the procedure in Proposal 3 and emit
  `ns/call`, median, CI and allocations to CSV.
- Rank two ways: (a) absolute per-call value, (b) `share = per-call × call weight`.
  While the weights are unknown, use (a) as the main ranking and (b) only for
  row-proportional cases.

**Information gained**
- The distribution across the 779 functions and the top N. A list of unmeasured and
  errored functions. Discovery of slow functions.
- One sweep takes 10–20 minutes (estimate: 779 functions × 7 repetitions × ~0.1 s).

**Implementation cost**: medium (estimated 1–2 days). Most of the effort is in
filling in argument specs and handling errors.

**Caveats**
- Representative arguments are "typical", not worst-case. Functions that depend
  heavily on input (Levenshtein, regex, JSON) must be covered separately by scaling
  (Proposals 1 and 4).
- Function names collide across arities. Key by `(name, narg)`.
- Table-valued functions and collations do not appear in `pragma_function_list`,
  so handle them separately.
- One slow function makes the whole sweep slow. Cap the time per function.

### Proposal 3: Warm-up, median, confidence interval

**Mechanism**
- Per case: warm-up (by time or count) → R blocks (each N iterations) → median, MAD,
  min/max, bootstrap 95 % CI.
- Adjust N automatically so that "one block takes 100–200 ms" (large N for fast
  functions, small N for slow ones).
- Record both `perf_counter` (wall clock) and `process_time` (CPU time).
- Report every outlier instead of discarding it (discarding hides noise).
- Store results as JSON: `{"case": ..., "n": ..., "median_us": ..., "ci": [...], "rounds": [...]}`.

**Information gained**
- The uncertainty of the point estimate, and the minimum difference needed to
  judge a ratio.
- The run-to-run spread = the noise floor, which replaces W2's "1.3x is noise" with
  a measured value.

**Implementation cost**: small (estimated 0.5–1 day). Factor the four existing
scripts into shared functions.

**Caveats**
- Repetition does not remove systematic bias (turbo, core migration, power plan).
  A median only gives the center of the distribution; it does not guarantee truth.
- Blocks are correlated. The CI is a rough guide, not a strict independence-based
  interval.
- With R≈7 the CI width is about ±5 % (estimate). To decide a 5 % difference,
  increase R or use the paired comparison in Proposal 4.
- Measure with Python GC disabled (`gc.disable()`); this is separate from the
  function body's own allocations.

### Proposal 4: In-process A/B (interleaved)

**Mechanism**
- Load two implementations (ours/sqlean, old/new, before/after optimization) in the
  same process on separate connections, and measure R rounds in **ABBA interleaved
  blocks** (never all-A then all-B).
- Per round compute the ratio `r_i = t_B_i / t_A_i`, then report the median ratio and
  a bootstrap CI.
- Always run one **A/A test** (same library on both sides) to calibrate the null
  distribution of the ratio.
- Every round, measure a canary (a fixed `sha256` or an empty Python loop) to detect
  drift.

**Information gained**
- A point estimate and CI for the ratio, whether an order effect exists, and this
  machine's effective noise floor.
- The condition under which we may say "it improved" (the CI excludes 1.0 **and**
  the difference is practically meaningful).

**Implementation cost**: small (estimated 0.5 day).

**Caveats**
- Many functions share a name, so they cannot coexist on one connection. Use two
  connections, though their statement caches and heap state will never be perfectly
  matched.
- The side measured first may be favored (cache). ABBA and randomized order cancel this.
- Comparing against sqlean is not purely an implementation difference: different
  argument conversion, flags and function names (e.g. `base64_encode` vs
  `crypto_encode(?, 'base64')`) can mean we are measuring different work.
- The ratio CI is an approximation (bootstrap of the median), not a rigorous test.

### Proposal 5: Memory allocator instrumentation

**Mechanism**
- Rust side: replace `#[global_allocator]` with a counting wrapper (AtomicU64 for
  alloc/dealloc counts and bytes), enabled only under the Cargo feature
  `bench-alloc`. Take differences before and after a call to report per-call
  counts, bytes and peak.
- Host side: measure RSS / working set (via the OS API from Python) around N calls.
  If needed, read the equivalent of `sqlite3_status` via ctypes (only if host
  symbols are available).
- Output: `allocs/call`, `bytes/call`, `peak_bytes`, and a ranking of the top functions.

**Information gained**
- Identification of excessive copying, unnecessary `String` creation and large
  temporary buffers. Among 5× candidates, functions where "the algorithm is the
  same but allocations can be reduced" need only small changes.

**Implementation cost**: medium (estimated 1–1.5 days: add feature + wrapper + report).

**Caveats**
- The counter's atomic operations distort each allocation by a few ns (estimate).
  This can matter for functions under 100 ns, so measure with a feature build
  separate from release.
- An allocator keeps free lists, so in steady state the net allocation may look like
  zero. **Count "events"** rather than only the current amount after subtraction.
- RSS has page granularity (usually 4 KiB), so small leaks are invisible unless N is large.
- Replacing the global allocator affects the whole DLL. Make it explicit that this is a benchmark build.

### Proposal 6: Sampling profile with perf / ETW

**Mechanism**
- Linux: counters via `perf stat -e cycles,instructions,cache-misses,branch-misses`,
  samples via `perf record -F 999 -g -- python ...`. Run it on the CI's Ubuntu.
- Windows: ETW (WPR CPU profile → aggregate in WPA) or the Visual Studio profiler.
  ETW often needs administrator rights.
- Going through the Python loop is dominated by Python frames, so **combine with the
  in-SQL batch (mode C of Proposal 1)** and aggregate only extension DLL frames.
- Symbols are needed. Since release uses `strip = true`, prepare a profiling-only
  profile (`strip = false`, `debug = 1`) separately.

**Information gained**
- Per-function and per-instruction samples, IPC, cache misses and branch
  mispredictions.
- Distinguishing "spends time but has room to get faster (low IPC = memory-bound)"
  from "executes many instructions".

**Implementation cost**: medium to large (estimated 1–2 days; most of the work is
environment setup and symbol resolution).

**Caveats**
- Sampling is around 1 ms (estimate), so short cases do not collect enough samples.
  Use batches to reach the second scale.
- Inlining erases function names, and stacks may be inaccurate.
- Virtualized CI VMs may not permit perf events (`perf_event_paranoid`). Collect locally or on self-hosted runners.
- ETW/WPA needs administrator rights and expertise.

### Proposal 7: Flame graphs

**Mechanism**
- Linux: `perf script | inferno-collapse` → SVG. `cargo flamegraph` also works.
- Windows: export the WPA flame view, or visualize the Visual Studio profile output.
  Collecting on Linux CI is the easiest.
- Draw **differential flame graphs** before and after an optimization, red (increase)
  / blue (decrease).

**Information gained**
- The breakdown of the whole stack: which subroutine (JSON parsing, sorting,
  allocation) eats what fraction of the body. This translates Proposal 6's numbers
  into "what to fix".

**Implementation cost**: small to medium (estimated 0.5–1 day).

**Caveats**
- With too few samples the lower frames are missing.
- If symbol resolution fails, the graph is full of `[unknown]`.
- Reading the differential colors takes practice. Compare with identical input and N.

### Proposal 8: Regression detection (comparison against the previous baseline)

**Mechanism**
- Store the baseline as JSON:
  `{"schema": 1, "env": {git, dll_sha256, python, sqlite, cpu, os}, "cases": {"sha256/1": {"median_us": ..., "ci": [...], "n": ...}}}`
- Compare by ratio: previous/current median ratio, plus an approximate CI built from both CIs.
- **Canary normalization**: measure the same canary each time; when the environment
  changed, compare "canary ratios" instead of absolute values. If the environment
  fingerprint changed, refuse to compare by default and require `--force`.
- Decision: warn when `ratio ≥ 1.10` **and** `CI lower ≥ 1.05`; fail (soft) when `ratio ≥ 1.25`.
- Storage: in the repo while small (`tools/bench_baseline/*.json`), with history in
  CI artifacts or release assets.

**Information gained**
- Early regression detection and a history of improvements. Manual updates of
  `PERFORMANCE.md` become unnecessary.

**Implementation cost**: small to medium (estimated 0.5–1 day).

**Caveats**
- Shared CI runners are noisy and prone to false positives. A hard gate should be
  self-hosted, or use only large thresholds.
- Decide when the baseline is updated (e.g. only on merges to main), or a bad value
  gets frozen as the reference.
- Comparing against a baseline from a different environment yields meaningless
  conclusions (fingerprint is mandatory).

### Proposal 9: Benchmark automation in CI

**Mechanism**
- Add a bench job to the existing build-test matrix.
  - PR: a small subset (top 50 functions + 3 representative workloads) within 5 minutes.
  - nightly / main: full sweep + regression comparison + artifact upload.
- Upload result CSV/JSON and comment a comparison table on the PR.
- Make one OS (Ubuntu) canonical for the environment. Ratios are still meaningful on other OSes.

**Information gained**
- Continuous visibility and automatic regression detection. History is kept even when nobody is watching.

**Implementation cost**: small to medium (estimated 0.5–1 day).

**Caveats**
- GitHub shared runners are very noisy and unsuitable for a hard gate.
- Benchmarks must not slow the tests too much (PR within 5 minutes).
- First and second runs differ depending on cache (cargo, Python). Absorb this with warm-up.
- Watch the time limits of the free tier.

### Proposal 10 (additional, high cost): Rust pure-function benchmarks through the rlib

**Mechanism**
- `Cargo.toml` uses `crate-type = ["cdylib", "rlib"]`, so `benches/` can link the
  crate. With a statistical benchmark harness, call pure functions extracted from
  the `register()` closures directly.
- This requires refactoring each function's implementation out of the closure into
  a `pub(crate) fn` (part of the 884 registrations).

**Information gained**
- The true value of B(f) with the SQL layer removed entirely. Allocator counts and
  flame graphs can also be collected without SQL noise. In the long run this is the most reliable number.

**Implementation cost**: large (estimated 3–5 days: refactoring and maintenance).

**Caveats**
- Because it bypasses the real call path (including argument conversion), interpret
  it alongside SQL-level numbers.
- Tests are mandatory so the extraction refactor does not change behavior.
- Ongoing maintenance cost.

---

## 4. "What Should We Measure First to Pick the 5× Targets?"

### 4.1 The first week (estimated 3 days of work)

| Order | Content | Estimated time | What it decides |
|---|---|---|---|
| 0 | Add Proposal 3 (statistical harness) | 0.5 day | The noise floor for all later decisions |
| 1 | Sweep 3 aggregates (median, percentile, stddev) over rows {100, 1k, 10k, 100k} + regression | 0.5 day | Per-row cost, finalize, overall aggregate weight |
| 2 | Sweep all scalar functions via in-SQL batches (Proposal 1C + Proposal 2) | 1–1.5 days | Distribution and top N of the 779 bodies' cost |
| 3 | Input-size curves {16, 176, 1k, 16k, 256k} for the top 30 | 0.5 day | Identification of superlinear (O(n²)-like) behavior |
| 4 | Allocator (Proposal 5) and flame graphs (Proposal 7) for the top 10 | 1 day | Turn "where to fix, by how much" into concrete items |

### 4.2 Decision rules

| Observation | Interpretation | Next action |
|---|---|---|
| Large aggregate slope (e.g. > 100 ns/row) | step or value conversion dominates | A shared improvement that helps all aggregates (the prime 5× target) |
| 2× input gives 4× time (exponent ≈ 2) | O(n²) | Algorithm change makes 5× or more realistic |
| Batch per-call ≥ 10× the median | The body is slow | Break it down with a flame graph |
| allocs/call of several or more | Excessive copying | Buffer reuse, `SmallVec`, borrowing |
| Fixed overhead ≥ 80 % of total | Even a faster body caps at ~1.2x | Attack the shared fixed cost (argument conversion, flags) |

### 4.3 Why This Order (the Arithmetic of 5×)

Let p be the share of observed time taken by fixed overhead F. Then even an
infinitely fast body is capped at `1/p`.

- `sha256`: 3.18 us/op (measured). If F ≈ 1.6 us (estimate), p ≈ 0.5 → cap 2x.
  Making the body 5× faster still leaves the total at 1.9 us → **about 1.7x** (estimate).
- `median` (10k rows): 517 us/call (measured). If F ≈ 1.6 us, p ≈ 0.003 →
  a 5× faster body gives almost 5× overall → **5x is realistic**.

In other words, **the right place to look for 5× is functions that process many rows
or characters per call**. Chasing 5× on fast scalar functions has poor
cost-effectiveness. Conversely, an improvement that lowers F itself helps every
function, so for functions with large p it may be worth more than 5× on one function.

### 4.4 Known Candidates (visible in the documents)

- `json_get` **parses the document every time** ("Where to improve next" in
  `BENCHMARKS.md`). Parse caching or lazy evaluation could bring large gains.
- `regex_match` / `regex_replace` already cache patterns. The next headroom is
  reducing copies of match results.
- Parsing functions such as `md_to_text`, `sql_indent`, `template`, `json_flatten`
  tend to be superlinear in input length (needs measurement).
- Aggregates (`median`, `percentile`, `mode`) are row-proportional, so improvements
  to value conversion and sorting help directly.

---

## 5. Noise Sources and Countermeasures

| Noise source | Impact (estimate) | Countermeasure |
|---|---|---|
| CPU turbo / frequency variation | 10–30 % | Repetition, median, ABBA, fixed power plan |
| Migration between P/E cores | 20–50 % | Pin the process affinity to one P-core |
| OS scheduler / background (Defender, indexing) | few % to outliers | Raise priority, repeat, report outliers openly |
| Hyperthreading sibling | few % | Core isolation (affinity to a separate physical core) |
| ASLR / code placement | few % | In-process A/B |
| Allocator state | few % | Warm-up |
| Python GC | few % | `gc.disable()` |
| Page cache (csv_file etc.) | large | Preload |
| Power plan | 10–20 % | Fix to High performance |
| Virtualization / CI runner | large (tens of %) | Self-hosted, or compare ratios only |
| Distortion from the measurement itself (allocator counters etc.) | few ns/event | Separate features, use only where the impact is small |

Record the environment every time:
`{git sha, DLL sha256, CPU, core count, OS, Python, SQLite, power plan, timestamp}`.

---

## 6. Acceptance Criteria (numeric targets)

- **Noise-floor goal**: on the same machine, the 95 % CI width of a ratio is within
  ±3 % (estimate: large N + R≥7 + paired comparison).
- **Adoption criterion**: the CI does not include 1.0 **and** the ratio is ≥ 1.05
  (practically meaningful).
- **Score for 5× candidates**:
  `score(f) = share(f) × (1 − 1 / expected_speedup(f))`
  where `share` is the fraction of measured time and `expected_speedup` is estimated
  from the scaling exponent and the allocation count (estimate).
- **Regression**: warn at ratio ≥ 1.10 and CI lower ≥ 1.05; fail at ≥ 1.25.
- **Declaring 5× achieved**: in an in-process A/B, the CI lower bound of the ratio
  must exceed 5.0. A single-shot display of 5.2x does not count.

---

## 7. Implementation Roadmap

| Phase | Content | Estimated effort | Depends on |
|---|---|---|---|
| P0 | Proposal 3 (statistical harness) + JSON output + environment fingerprint | 0.5–1 day | none |
| P1 | Proposal 1 (floor, batch, aggregate sweep) | 1–2 days | P0 |
| P2 | Proposal 2 (sweep + argument specs) | 1–2 days | P1 |
| P3 | Proposal 4 (interleaved A/B + A/A calibration + canary) | 0.5 day | P0 |
| P4 | Proposal 8 (baseline + regression comparison) | 0.5–1 day | P3 |
| P5 | Proposal 7 (flame graphs) → Proposal 5 (allocator) | 1–2 days | P2 |
| P6 | Proposal 9 (CI integration) | 0.5–1 day | P4 |
| P7 | Proposal 6 (perf/ETW) | 1–2 days | P5 |
| P8 | Proposal 10 (pure-function benchmarks, if needed) | 3–5 days | P1, refactor |

Total roughly 8–16 person-days (estimate). The 3–5 days of P0–P2 are enough to
produce the 5× candidate list.

---

## 8. Risks

- **Over-measuring**: polishing infrastructure while optimization stalls. Timebox P0–P2.
- **Micro-benchmark optimization**: only one SQL case gets faster and real use does
  not benefit. Always run a row-proportional workload (aggregates, many rows) alongside.
- **Unrealistic argument specs**: if the sweep's representative arguments differ
  from real use, the ranking is skewed. Start from real examples in `test_all.py` /
  `test_modules.py`.
- **Wrong conclusions from noise**: fix the acceptance criteria (§6) first, and
  always report with a CI.
- **Benchmark maintenance burden**: a sweep becomes stale unless automated. Include
  generation and storage in the mechanism.
- **Code changes made for measurement**: isolate the allocator and symbols behind
  features and never mix them into the release.

---

## 9. Appendix: Observations on the Current Files (no changes made)

| File | Observation |
|---|---|
| `tools/bench.py` | No warm-up, single-shot, fixed N. A target for replacement with the statistical functions in `bench_lib.py`. |
| `tools/bench_deep.py` | Handling skips via `available_names` is a good design. Aggregates use only 1,000 rows with no row sweep. |
| `tools/bench_compare.py` | A prototype of in-process A/B. Hard-coded absolute paths, sequential execution, no A/A test. |
| `tools/bench_vec.py` | Only build/query totals. No query distribution, warm-up or repetition. Paths depend on the machine. |
| `docs/PERFORMANCE.md` | The 2.8 us fixed overhead has no known source. A table of single-shot values with missing environment info. |
| `docs/BENCHMARKS.md` | It admits its own weaknesses (warm-up, repetition, long inputs); P0–P2 here are a continuation of that. |
| `.github/workflows/ci.yml` | Build + test + fuzz only. No bench job. |

---

## 10. Conclusion

1. First make the harness statistical and measure fixed overhead (P0).
2. Use aggregates and in-SQL batches to measure every function's body cost in the
   region where fixed overhead matters least (P1–P2).
3. Only then layer input scaling, allocator and flame graphs onto the top results.
4. Aim 5× at "row-proportional, long-input, parsing" functions. 5× on fast scalars is
   arithmetically unreachable.
5. Attach environment info and CIs to every number, and detect regressions automatically.

With this order, one week (estimated 3–5 days) yields both "the top 10 candidates for
5×" and "the expected multiplier and evidence for each".
