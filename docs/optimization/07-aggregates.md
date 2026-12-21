# 07. Design for speeding up aggregates and windows

| Item | Content |
|---|---|
| Status | Design proposal (no implementation; nothing outside this document is changed) |
| Scope | `src/modules/stats.rs`, `stats_scalar.rs`, `stats_hist.rs`, `stat_rank.rs`, `window_functions.rs` |
| Related | `docs/PERFORMANCE.md` |
| On the numbers | **Every factor, cycle count, and percentage in this document is an estimate.** Only values cited from `docs/PERFORMANCE.md` are measured. |

> Assumptions for the estimates: x86-64 / around 3 GHz, release build, memory that does not fit in cache (n ≥ 10^5),
> SQLite in the same process with the same query plan. Factors compare "the same input processed with the same output spec".

**Overview.** This document analyzes the aggregate and window functions in `stats.rs`, `stats_hist.rs`, `stat_rank.rs`, and `window_functions.rs` and identifies where the time goes. The main finding is that the cost is spread across five places: a full sort at finalize, the constant factor of quickselect, Welford's serial division, pointer chasing in the window treap, and `BTreeMap`'s log n operations. The highest value-per-effort fixes that keep exact results are monotonic deques for `running_min/max/range` (P6, est. 5–20x) and replacing the full sort in `stats_hist` with selection/radix sort/hashing (P11, est. 2–5x). 5x end-to-end is limited by SQLite VM fixed cost; 5x in module time is realistic.

---

## 0. Summary

- Current cost is spread across five places: the **full sort at finalize** (`stats_hist.rs`), **quickselect's constant factor** (`stats.rs` / `stats_scalar.rs`), **Welford's serial division** (`stats.rs`), **pointer chasing in the window treap** (`stat_rank.rs`), and **`BTreeMap`'s log n operations** (`window_functions.rs`).
- The most cost-effective exact changes are **(P6) monotonic deques for `running_min/max/range`** (est. 5–20x), **(P11) replacing `stats_hist`'s full sort with selection/radix sort/hashing** (est. 2–5x), and **(P5+P2) compressing the treap and using two heaps** (est. 2–5x).
- **5x for the whole query (end-to-end)** is limited to some cases because of SQLite VM fixed cost. **5x in module time** is realistic. The Amdahl formula in §2.2 shows the ceiling.
- For approximation (P7 reservoir, P8 GK/t-digest), the main value is **making memory O(k) / O(1/ε·log εn)**. A 10x time gain holds only under the condition "sort-bound or memory-bound" (§5). Existing function semantics are unchanged; new `*_approx` functions are added.
- Recommended order: **P6 → P11 → P9 → P4 → P1 → P10 → P2 → P5 → P3 → P12 → P7/P8**.

---

## 1. Current implementation and cost structure

### 1.1 Function → data structure → complexity

| Function family | File | step / inverse state | finalize / value |
|---|---|---|---|
| `median`, `percentile`, `mad` | `stats.rs` | push into `Vec<u64>` (f64 made into sort_key) | `select_nth_unstable` (median or quantile) + max of the lower half. `mad` does 2 selections + 3 `Vec`s |
| `stddev`, `variance` | `stats.rs` | Welford (`MeanVar {n, mean, m2}`), 1 division per row | sqrt of `m2/(n-1)` |
| `covar`, `corr` | `stats.rs` | Bivariate Welford (`CoMoment`), 1 division per row | formula only |
| `skewness`, `kurtosis` | `stats.rs` | 4th moments (`Moments4`, Pébay), 1 division per row + ~20 ops | formula only |
| `mode`, `entropy_agg` | `stats.rs` | `HashMap<ValueKey, u64>` (std = SipHash), TEXT/BLOB moved by ownership | scan / key sort + sum |
| `histogram` | `stats_hist.rs` | `(Vec<f64>, Option<f64>)` | **full sort** → linear bucketing |
| `ecdf`, `gini` | `stats_hist.rs` | `Vec<f64>` | **full sort** → runs / weighted sum |
| `trimmed_mean`, `winsorized_mean` | `stats_hist.rs` | `(Vec<f64>, Option<f64>)` | **full sort** |
| `iqr`, `mad` | `stats_hist.rs` | `Vec<f64>` | **full sort** (`mad` also does a selection) |
| `skew_kurt` | `stats_hist.rs` | `Vec<f64>` | scale → mean → moments in one pass |
| `rank_x`, `dense_rank_x`, `percent_rank_x`, `cume_dist_x` | `stat_rank.rs` | `Counts` push + `VecDeque` (row FIFO) | `count_less` / `count_le` / `distinct_less` = O(log n) |
| `running_median`, `running_percentile`, `running_iqr`, `running_range` | `stat_rank.rs` | `Counts` push / remove | `kth` = O(log n) |
| `running_min`, `running_max` | `window_functions.rs` | `BTreeMap<u64,u64>` push / remove = O(log n) | front / back = O(log n) |
| `running_sum`, `running_avg` | `window_functions.rs` | O(1) | O(1) |
| `ewma` | `window_functions.rs` | O(1) (`powf` on remove) | O(1) |

`Counts` in `stat_rank.rs` is "a sorted `Vec<(u64,u64)>` up to 256 distinct values, then an arena-style order-statistic treap". A `Node` is 56 bytes (`u64`×5 + `u32`×3 + padding), and `total` / `size` / `parent` are updated on every operation.

### 1.2 Per-row cost breakdown (estimated)

| Layer | Estimated cost | Basis |
|---|---:|---|
| SQLite VM + function ABI + `Context::get` | 30–40 cycles | Includes type checks and the `sqlite3_value_double` call. Same order as PERFORMANCE.md's "about 2.8 µs/query just for the rusqlite call" |
| `median` step (sort_key + push) | 5–10 cycles | 1 branch + write into a growing `Vec` |
| `stddev` step | 20–30 cycles | `divsd` (latency 13–20) + dependency chain |
| `corr` step | 25–40 cycles | `divsd` + ~12 floating-point ops |
| `skewness` step | 30–50 cycles | `divsd` + ~20 floating-point ops |
| one window treap operation (n = 10^4) | 100–300 cycles | depth ~13–27 × cache miss, rotation, parent update |
| finalize selection | 2–4 cycles/element | 2 comparisons + branch (irregular) |
| finalize sort | 20–40 cycles/element | `total_cmp` comparison × log n + swap |

The measured value in `docs/PERFORMANCE.md` (median 10k rows = 1,933 ops/s) is about 517 µs per query = about 51.7 ns per row ≈ 150 cycles. This is consistent with the estimates above.

### 1.3 Bottleneck classification

- **B1 Full sort at finalize**: `histogram`, `ecdf`, `gini`, `trimmed_mean`, `winsorized_mean`, `iqr`, `mad`. They pay O(n log n) when 1–2 order statistics would suffice.
- **B2 Selection constant factor**: `median`, `percentile`, `list_*`. `select_nth_unstable` is comparison-based with irregular branches.
- **B3 Serial dependency and division**: the Welford family. The per-row `1/n` sits on the dependency chain.
- **B4 Treap cache misses**: `Tree` in `stat_rank.rs`. 56 B nodes + `Option` branches + parent updates.
- **B5 Window inverse operations**: in frames where `xInverse` is called every row, `remove` is as heavy as `push`.
- **B6 Hashing and branching**: SipHash in `mode`/`entropy_agg`, sign branches in `sort_key`/`order_key`.
- **B7 Allocation**: with GROUP BY and many small groups, each group repeatedly grows and frees a `Vec`.

---

## 2. Goals, terminology, measurement

### 2.1 Definition of a factor

- **M (in-module factor)** = current `(step + inverse + value + finalize)` time ÷ the same time for the new implementation. SQLite VM and rusqlite fixed costs are excluded.
- **E (end-to-end factor)** = time ratio for the whole query, measured the same way as the tables in `docs/PERFORMANCE.md`.

For each proposal the document gives an **estimate of M** and, where relevant, an **estimate of E**. M reflects only how good the implementation is; E is diluted by fixed costs.

### 2.2 Amdahl's ceiling

Let `f` be the fraction of fixed cost (time not spent in our code, as a share of the whole query):

```
E = 1 / (f + (1 - f) / M)
```

| f (estimated) | M = 2 | M = 5 | M = 10 | M = ∞ |
|---:|---:|---:|---:|---:|
| 0.2 | 1.67x | 2.78x | 3.57x | 5.0x |
| 0.4 | 1.43x | 1.92x | 2.17x | 2.5x |
| 0.6 | 1.25x | 1.47x | 1.56x | 1.67x |

**Implication**: E = 5x requires "f ≤ 0.2 and a sufficiently large M". For simple aggregates (median etc.), f is about 0.4–0.6, so **E = 5x is limited to cases dominated by our code, such as window functions**. This document sets its 5x goal for M.

### 2.3 Measurement method and noise

- Existing: `tools/bench_deep.py` (`median`, `percentile` at 1000 rows), `tools/bench_compare.py` (median / percentile / stddev at 10k rows), `tools/bench.py`.
- To add (Phase 0): Rust measurement tests that call `step` / `finalize` directly (with `#[ignore]`, without changing product code). Measuring M requires this.
- As `docs/PERFORMANCE.md` states, **treat anything below 1.3x as noise**. Use the median of 5+ runs per case, one warm-up, and a fixed `EXPLAIN QUERY PLAN` when comparing.

---

## 3. List of proposals

| # | Proposal | Main targets | Class | M estimate | Risk | Cost | Priority |
|---|---|---|---|---|---|---:|---|---:|
| P1 | Radix select | median, percentile, mad, list_* | exact | 1.5–3x (n≥10^5) | low | medium | high |
| P2 | Median via two heaps (window-capable) | running_median, running_percentile | exact | 1.5–4x | low | medium | medium |
| P3 | Welford lane splitting + block merging (SIMD) | stddev, variance, corr, skew, kurt | exact (rounding differs) | 1.5–2.5x | medium | medium | medium |
| P4 | Fused aggregates sharing a sort | Computing several quantiles/statistics at once | exact | 2–4x (with several statistics) | low | low–medium | high |
| P5 | Better treap memory layout | rank family, running_median/percentile/iqr | exact | 1.3–2x | low | high | medium |
| P6 | Monotonic deque for sliding windows | running_min/max/range | exact | 5–20x | low | low | **highest** |
| P7 | Reservoir sampling | median, percentile, iqr, mad (large) | approximate | 1.2–2x (alone), 5–10x fused | high (approx) | low | later |
| P8 | Approximate quantiles (GK, t-digest) | percentile, median, iqr (whole aggregate) | approximate | 2–5x (huge n) | high (approx) | medium | later |
| P9 | Branch removal in updates | All steps | exact | 1.1–1.4x | low | low | high |
| P10 | Cache-line shaping and locality | treap, sort keys, FIFO | exact | 1.1–1.5x | low | low–medium | medium |
| P11 | Replace finalize's full sort with selection/radix sort | histogram, ecdf, gini, iqr, mad, trimmed/winsorized | exact | 2–5x | low | low | **highest** |
| P12 | Faster hash aggregation | mode, entropy_agg | exact | 1.5–3x | low–medium (DoS) | low | medium |

Details of each proposal follow. All factors are **estimates**, with conditions (range of n, window size, data distribution) stated explicitly.

---

### P1. Radix select

| Item | Content |
|---|---|
| Targets | `median`, `percentile`, `median_abs_dev`/`mad` (`stats.rs`), `list_median`, `list_quantile`, `list_mad`, `list_outliers` (`stats_scalar.rs`), boundaries of `iqr` / `trimmed_mean` / `winsorized_mean` (with P11) |
| Class | exact |
| How | Values are already held as `sort_key` (a monotone u64), so instead of comparison-based `select_nth_unstable` use **MSD radix select**. Build a histogram of the top 8 bits (256 buckets) in one pass and recurse only into the bucket containing the k-th element. In-place via American flag (extra memory O(1)); each pass is a sequential read. Stop early once k is pinned to the min/max within a bucket. Fall back to `select_nth_unstable` for n < 4096 or beyond 4 passes. |
| Expected factor | **Est. M 1.5–3x** (n ≥ 10^5, uniform/normal data, 6–8 bit digits). At n = 10^4, **est. 1.0–1.3x** (fits in cache, so comparison selection is fast too). For `mad`, **est. 1.5–2x** by cutting two selections and three temporary `Vec`s. |
| Basis for the estimate | pdqselect does about 2n comparisons + irregular branches. Radix select does effectively a bit more than one pass (n + n/256 + …) + branchless bucket increments. The gap widens once n exceeds L2/L3. |
| Risk | **Correctness**: order statistics yield the same value as a full sort (exact, since it is based on the total order of the key). **Determinism**: unchanged. **Worst case**: if all elements share the same top bits, up to 8 passes can be slower than pdqselect → mitigate with a pass cap and fallback. NaN is already removed at step, so keys are fine. |
| Cost | Medium (120–180 lines for the selection function + cross-checking with the existing tests) |

---

### P2. Median via two heaps (sliding-window capable)

| Item | Content |
|---|---|
| Targets | `running_median`, `running_percentile` (p is latched, so fixed). `running_iqr` needs two p values, so it keeps P5's treap. |
| Class | exact |
| How | Keep a lower max-heap (below the median) and an upper min-heap (above the median) as binary heaps over `Vec`. Window values leave in FIFO order, so on `xInverse` add to a pending-deletion count (value → count), and pop the heap top while it is pending deletion (**lazy deletion**). The median is the two tops, read in O(1). `running_percentile` maintains the split position `target = floor(p/100·(n−1))`, moving it by only 0 or 1 as n changes. If pending elements exceed twice the heap total, rebuild once (amortized O(1)). |
| Expected factor | **Est. M 2–4x** (window n ≫ 256, once on the treap path). `value` goes O(log n) → O(1), and push/inverse use a contiguous-array heap that is cache-friendly. For n ≤ 256 the current sorted `Vec` is faster, so keep the old path there. |
| Basis for the estimate | A heap does log n comparisons per operation but with contiguous memory. The treap does the same log n but with inter-node pointers + rotations + parent updates. The `value` saving applies once per row. |
| Risk | **Correctness**: if the multiset is kept exactly, even type-7 interpolation matches the current code. **Determinism**: unchanged, since it depends only on the value multiset. **Memory**: lazy deletion can reach 2× the window in the worst case. The assumption that p does not change mid-way matches the current spec. EXCLUDE frames recompute without calling `xInverse`, so the assumption still holds. |
| Cost | Medium (heap + lazy deletion + rebuild, 150–250 lines) |

Note: for **one-shot aggregates** (`SELECT median(x) FROM t`), two heaps are not advantageous. Accumulating into a `Vec` and selecting once at finalize is faster than doing a log n heap operation per row (est. 1.5–2x). Two heaps are a technique for running functions queried row by row.

---

### P3. Welford lane splitting + block merging (SIMD)

| Item | Content |
|---|---|
| Targets | `stddev`, `variance`, `covar`, `corr`, `skewness`, `kurtosis` (`stats.rs`), `skew_kurt` (`stats_hist.rs`) |
| Class | exact (floating-point rounding order changes) |
| How | Since `step` is called one row at a time, **row-wise SIMD is impossible**. Three things are possible. (a) **Lane splitting**: distribute by `i % 4` into 4 independent Welford states, cutting the dependency chain to 1/4. At finalize, merge with Chan's parallel merge formula (Appendix A) in 3 merges. (b) **Block merging**: buffer 4 rows, compute the block mean/M2 with a constant divisor (×0.25), then merge into the main state once → divisions drop to 1/4. (c) **Auto-vectorizing finalize**: `skew_kurt`'s m2/m3/m4 are three independent accumulators, so rewriting them as bounds-check-free slice iteration tends to auto-vectorize to f64x4. |
| Expected factor | step: **est. 1.5–2.5x** (fewer divisions and a shorter dependency chain). `skew_kurt` finalize loop: **est. 2–4x**. E: **est. 1.2–1.8x** (diluted by fixed costs). |
| Basis for the estimate | `divsd` has latency 13–20 and about 4-cycle throughput. With 4 dependency chains it approaches throughput-bound. Block merging also cuts the number of divisions to 1/4. |
| Risk | **Correctness**: the merge formula is mathematically equivalent, but rounding order changes, so the least-significant bits may differ. Existing tests allow 1e-9 so they pass, but bit-identity is not guaranteed (§7 specifies ULP comparison). **Determinism**: fixed lane order, so deterministic on the same machine and input. **Numerical stability**: merging higher moments is sensitive to cancellation. Verify Pébay's formulas against the original source and add extreme-value tests. |
| Cost | Medium (merge formulas and tests. `corr` also needs covariance merging) |

---

### P4. Fused aggregation of multiple statistics sharing a sort

| Item | Content |
|---|---|
| Targets | Cases that compute several order statistics of the same column (`median`, `percentile`, `iqr`, `mad`, `trimmed_mean`, `histogram`, `ecdf`, `gini`) in one query |
| Class | exact |
| How | SQLite aggregate instances cannot share state, so add **composite functions that return several values from one aggregate function**: `quantiles(x, '25,50,75')` → TEXT, `dist_summary(x)` → a `skew:kurt` form or a `min:q1:median:q3:max` form. Internally, collect once and, depending on n and k, choose the crossover between "k selections O(kn)" and "one sort O(n log n)" (sort is generally better for k ≥ 3, estimated). This extends the idea behind the existing `running_iqr` sharing one `Counts` to non-window aggregates. |
| Expected factor | **Est. M 2–4x** (when 3+ statistics are combined into one function, compared with 3 separate aggregates). No change for a single statistic. |
| Basis for the estimate | Three aggregates pay for value collection and memory bandwidth three times. One function collects once and sorts once. |
| Risk | **Correctness**: unchanged if each statistic's definition matches the existing one. **Determinism**: unchanged, since it reads after sorting. **API**: output becomes TEXT/JSON and must be parsed. Existing functions are unchanged. |
| Cost | Low–medium (only registration and formatting of new functions. Reuse the existing core selection/sorting) |

---

### P5. Better treap memory layout

| Item | Content |
|---|---|
| Targets | `rank_x`, `dense_rank_x`, `percent_rank_x`, `cume_dist_x`, `running_median`, `running_percentile`, `running_iqr`, `running_range` (`stat_rank.rs`) |
| Class | exact |
| How | `Node` is currently 56 B (`u64`×5 + `u32`×3 + padding, `stat_rank.rs:134`). (a) **Compress to 32 B**: `key` stays u64, while `total` / `count` / `left` / `right` / `prio` become u32 (document the saturating limit of fewer than 2^32 rows) → 2 nodes per cache line. (b) **Drop `parent`** and perform insert/delete rotations with an explicit path stack (the existing `scratch`). (c) **Hot/cold split**: put `key` / `left` / `right` / `total` touched on descent in the first 32 B. (d) Keep node 0 as a permanent **sentinel** to remove `Option` branches and the 1-based conversion. (e) Separate `size` (distinct count) into another array used by `dense_rank`, untouched on the normal `kth` / `count_less` path. |
| Expected factor | **Est. M 1.3–2x** (treap path). Memory 0.57x (56 B → 32 B). E: **est. 1.2–1.6x**. |
| Basis for the estimate | An operation at depth d does d random accesses. 1 node/line vs 2 nodes/line roughly halves the misses. Parent-update writes also disappear. |
| Risk | **Correctness**: a structural change only, so unchanged. Verifiable with the existing `counts_match_a_sorted_model` (2000 random operations). **Determinism**: the tree shape is the same if the priority function is the same. u32 imposes a 4-billion-row limit, so decide and document the meaning when saturating. |
| Cost | High (full rewrite of `Tree` + tests) |

---

### P6. Monotonic deque for sliding windows

| Item | Content |
|---|---|
| Targets | `running_min`, `running_max` (`BTreeMap` in `window_functions.rs`), `running_range` (min/max of `Counts` in `stat_rank.rs`) |
| Class | exact |
| How | Maintain a **monotonic increasing deque** of `(value, count)` for the minimum. push x: pop trailing values ≥ x, then push. inverse x: if the front is x, decrement its count, and pop when it reaches 0. Since the window is FIFO this is exact. Max is symmetric. `running_range` keeps both a min deque and a max deque. O(1) amortized. |
| Expected factor | **Est. M 5–20x** (window n ≥ 1000). E: **est. 2–5x**. The best cost-effectiveness of the 12 proposals. |
| Basis for the estimate | Currently push / remove / min / max are each O(log n), and `BTreeMap` nodes require pointer chasing. A deque is a few operations on a contiguous array. |
| Risk | **Correctness**: handling duplicates by count matches exactly. **Determinism**: unchanged. EXCLUDE frames recompute without calling `xInverse`, so the assumption holds. |
| Cost | Low (a few dozen lines + the existing SQL oracle tests) |

---

### P7. Reservoir sampling

| Item | Content |
|---|---|
| Targets | Large-group `median`, `percentile`, `iqr`, `mad` (added as new functions `median_approx`, `percentile_approx(x, p, k)`) |
| Class | approximate |
| How | Keep a reservoir of k items (default 8192, max 65536). For the i-th item: push if i ≤ k; otherwise draw `r = rand(i)` with a deterministic xorshift and, if `r < k`, replace the r-th. finalize selects over k items (O(k)). Memory is independent of n. |
| Expected factor | **Est. M 1.2–2x** (single selection-based aggregate, n ≥ 10^6). **With fused aggregation (P4) where a sort is involved, est. 5–10x** (n = 10^6: n log n → k log k). Memory **O(n) → O(k)**. Falls back to exact computation for n ≤ k. |
| Basis for the estimate | step is "count + random comparison", about the same as `Vec::push`. Only finalize can be cut, so a large factor appears only when finalize is O(n log n). |
| Risk | **Approximation**: the rank error of a sample quantile is bounded by a DKW-type inequality `P(|error| ≥ εn) ≤ 2exp(−2kε²)` (k=8192, ε=0.02 → about 0.3%). Value error depends on the distribution's density. **Determinism**: with a fixed seed it is deterministic for the same input and row order, but changes with the query plan or row order. **API**: existing function semantics are unchanged; add `*_approx`. |
| Cost | Low (about 100 lines) |

---

### P8. Approximate quantiles (t-digest, GK) with O(1) memory

| Item | Content |
|---|---|
| Targets | Whole-aggregate `percentile`, `median`, `iqr` (new functions `percentile_gk(x, p, eps)`, `median_tdigest(x)`, etc.). `running_*` is out of scope because it cannot delete. |
| Class | approximate |
| How | **GK**: specify ε and maintain a summary with a buffer + compaction. Each element `(v_i, g_i, Δ_i)` satisfies the invariant `g_i + Δ_i ≤ 2εn`, guaranteeing memory `O((1/ε)·log(εn))` and rank error ≤ εn. **t-digest**: a scale function `k(q) ∝ asin(2q−1)` that clusters finely at the tails and coarsely in the middle. Memory is proportional to the compression parameter δ (effectively O(δ)). finalize interpolates the p point. |
| Expected factor | **Est. M 2–5x** (n ≥ 10^7, memory-bound). For n ≤ 10^6 the step compaction is heavy, so **est. 0.8–1.5x** (it can even be slower). O(1) memory (constant in n) is the main value. |
| Basis for the estimate | Per-row insert is a buffer append + rare compaction. It beats `Vec` push + final selection only when n greatly exceeds cache/memory bandwidth. |
| Risk | **Approximation**: GK guarantees rank error but the value error at p depends on the distribution. t-digest has no formal guarantee (empirically good). **Determinism**: GK is deterministic; t-digest depends on merge order (deterministic if the order is fixed). **API**: existing functions unchanged. |
| Cost | Medium (GK ~150 lines, t-digest ~250 lines + error tests) |

---

### P9. Branchless updates

| Item | Content |
|---|---|
| Targets | All `step` / `inverse` (`sort_key`, `order_key`, `number`, `Counts::push`, treap descent) |
| Class | exact |
| How | (a) Branchless `sort_key`: `bits ^ ((((bits as i64) >> 63) as u64) \| (1 << 63))` (sign 0 → set the sign bit, sign 1 → flip all bits). (b) Branchless `-0.0` normalization in `order_key` via `x + 0.0` (IEEE rule: -0.0 + 0.0 = +0.0). (c) Replace `number()`'s `filter(|x| !x.is_nan())` with the single comparison `if x == x`. (d) To avoid `Vec` capacity checks, call `reserve` once before finalize (growth can't leave step, but `reserve_exact` can be hinted at aggregate init). (e) Consolidate moment-family `is_finite` checks from step into finalize. (f) The `Option<f64>` latch becomes a dedicated bool flag tested once. |
| Expected factor | **Est. M 1.1–1.4x** (step-dominated aggregates). E: **est. 1.05–1.15x**. |
| Basis for the estimate | Branches are mostly predictable, so the saving is small. What helps is the sign branch in `sort_key` / `order_key` and the `Option` chains. |
| Risk | **Correctness**: same computation, so unchanged. **Determinism**: unchanged. Bit tricks hurt readability, so comments are mandatory. |
| Cost | Low |

---

### P10. Cache-line shaping and data locality

| Item | Content |
|---|---|
| Targets | `Tree` nodes (with P5), `Counts::small`, `Stepped`'s `VecDeque`, `stats_hist` sort keys |
| Class | exact |
| How | (a) Place compressed `Node`s (32 B) two at a time in a `#[repr(align(64))]` arena so they never straddle a line (or align to 64 B for one node/line). (b) Allocate the arena in "near the parent" order rather than insertion order, so descent paths tend to be contiguous addresses. (c) Turn `VecDeque<f64>` into a ring buffer (`Vec<f64>` + head index), removing the two wrap branches. (d) `stats_hist` currently sorts `f64` with `total_cmp`, but converting to the `sort_key` u64 first removes the comparator call and shares the same key representation as P1/P11. |
| Expected factor | **Est. M 1.1–1.3x** (treap), **est. 1.2–1.5x** (`stats_hist` sort). |
| Basis for the estimate | A cache miss is tens of cycles. Improving locality scales with the miss rate, but the ceiling is around 2x. |
| Risk | **Correctness**: unchanged. **Determinism**: unchanged. More memory (up to 14% from alignment). |
| Cost | Low–medium |

---

### P11. Replace finalize's full sort with selection/radix sort

| Item | Content |
|---|---|
| Targets | `histogram`, `ecdf`, `gini`, `trimmed_mean`, `winsorized_mean`, `iqr`, `mad` (`stats_hist.rs`) |
| Class | exact |
| How | (a) **`iqr` / `mad` / `trimmed_mean` / `winsorized_mean` need no sort**: they need only the boundary order statistics, so radix select (P1) makes them O(n). `mad` selects the median, rewrites to deviations, then selects again (current sort → selection becomes selection → selection). `trimmed_mean` selects both boundaries then sums. `winsorized_mean` selects the two boundary values and corrects the end contributions from the total sum in O(n). (b) **`histogram` needs no sort**: count into a `HashMap<i64, u64>` of bucket indices (a `Vec<u64>` if the bucket width is small), then sort only the bucket indices at the end. The number of distinct buckets is usually far smaller than n. (c) **`ecdf` / `gini` need order**: use LSD radix sort on u64 keys (8 bits × 8 passes) instead of comparison sort, removing the `total_cmp` comparator. (d) Delete `v.clone()` in `list_outliers` (`stats_scalar.rs:353`). |
| Expected factor | **Est. M 2–5x** (finalize, n ≥ 10^4). E: **est. 1.5–3x**. For `histogram` with few buckets, **est. 5–10x**. |
| Basis for the estimate | Comparison sort does log n comparisons + swap per element. Selection is effectively 2–3 cycles/element. Radix sort is 8 passes of moves but branchless and contiguous. |
| Risk | **Correctness**: radix sort is exact on the key's total order. Selection gives the same order statistics. The order of equal elements does not affect histogram / ecdf / gini output (equal values are not distinguished). **Determinism**: unchanged. Hash-based histogram also fixes output order by sorting bucket indices. |
| Cost | Low (each finalize can change independently) |

---

### P12. Faster hash aggregation

| Item | Content |
|---|---|
| Targets | `mode`, `entropy_agg` (`stats.rs`) |
| Class | exact |
| How | (a) Replace std SipHash with an in-module fast hasher (multiply + rotate, FxHash-like). (b) For small cardinality, keep a linear array `(key, count)` of up to 8 elements and promote to a `HashMap` beyond that (the same two-stage scheme as `Counts::small`). (c) For string keys, compute and store the hash once. |
| Expected factor | **Est. M 1.5–3x** (numeric keys mostly), **est. 1.2–2x** for string keys. |
| Basis for the estimate | SipHash13 takes tens of cycles for an 8-byte key while FxHash takes a few. Small cardinality can avoid hashing entirely. |
| Risk | **Correctness**: equality and tie-breaking (smallest key) unchanged. **Determinism**: unchanged if finalize keeps walking keys in order as now. **DoS**: SipHash protects against collision attacks. In environments that accept untrusted SQL input, collision attacks could succeed, so document this and, if needed, restrict the fast hasher to the "numeric-only domain" case. |
| Cost | Low |

---

### Supporting proposals (details omitted)

- **P13 Buffer reuse (fewer allocations under GROUP BY)**: keep a TLS pool of `Vec`s returned by `finalize` and reuse them for the next group. With many small groups, **est. M 1.3–2x**. The risk is the cap on retained memory. Cost low.
- **P14 Parallelizing finalize (rayon)**: parallelize the sort and moments for large n. **Est. M 3–5x** on 8 cores, but it carries risks (added dependency, oversubscription, using threads inside a SQLite connection) so it is **deferred**. Also consider that it is unavailable on the `wasm32` target.

---

## 4. 5x while staying exact

Combinations of the exact family (P1–P6, P9–P13) and estimates for M / E.

| Case | Combination | M est. | E est. | Distance to 5x |
|---|---|---:|---:|---|
| Full-sort family (histogram, ecdf, gini, trimmed, iqr, mad) | P11 + P10 + P9 | 3–6x | 1.5–3x | M in range. E depends on n |
| window median/percentile (large window) | P5 + P2 + P10 + P9 | 3–6x | 2–4x | conditional |
| running_min/max/range | P6 | 5–20x | 2–5x | M easy, E capped |
| Single order statistic (median, percentile) | P1 + P9 | 1.5–2.5x | 1.3–2x | does not reach |
| Fusing several statistics | P4 + P11 | 2–4x | 1.5–2.5x | conditional |
| stddev/corr/skew | P3 + P9 | 1.5–2.5x | 1.2–1.8x | does not reach |
| GROUP BY many groups | P13 | 1.3–2x | 1.2–1.8x | does not reach |

**Conclusion (estimated)**:

- **M = 5x is reachable with P6 alone, or P11 + P10 + P9**.
- **E = 5x is realistic only for window cases where our code is 80% or more of query time (P6)**. For simple aggregates, SQLite VM fixed cost remains, so around 2x is near the ceiling (§2.2).
- It is therefore honest to judge "5x" by M and list E as a reference.

---

## 5. 10x through approximation

Approximate proposals (P7, P8) trade exactness for memory and "a finalize independent of n".

| Path | Memory | Time gain | Where 10x holds | Where 10x does not |
|---|---|---|---|---|
| P7 reservoir (k=8192–65536) | O(k) | single selection: **est. 1.2–2x** / fused sort: **est. 5–10x** | finalize is O(n log n) (several quantiles, fused aggregates) or n far exceeds memory | single median (finalize is already O(n) selection), n ≤ k |
| P8 GK / t-digest | O(1/ε·log εn) / O(δ) | **est. 2–5x** (n ≥ 10^7) | huge n, memory-bound, whole aggregate only | n ≤ 10^6 (compaction is heavy), sliding window (cannot delete) |

Error guidelines (estimated, from standard theory):

- Reservoir quantile rank error: `P(|error| ≥ εn) ≤ 2exp(−2kε²)`. k=8192, ε=0.02 → about 0.3%. Value error depends on the density.
- GK: guarantees rank error ≤ εn. Memory `O((1/ε)·log(εn))`.
- t-digest: no formal guarantee. Higher compression δ makes the tails more accurate.

**Design policy**:

- **Do not change the meaning** of existing `median` / `percentile` etc. Add approximations as new functions like `median_approx`, `percentile_approx`, `percentile_gk` so the user chooses explicitly.
- Determinism: with a fixed seed (reservoir) and fixed merge order (t-digest), results are deterministic for the same input and query plan. Document that row order or plan changes can change results.
- Do not make "10x" the goal of approximation. **The main goal is bounded memory and scalability**, with 10x time as a conditional by-product.

---

## 6. Priority and roadmap

| Phase | Content | Reason |
|---|---|---|
| Phase 0 | Measurement harness (Rust bench for M + existing Python benches) | Replace estimates with measurements. 5x decisions cannot be made without this |
| Phase 1 (low risk, high impact) | **P6, P11, P9, P4**, sorting keys for P10 | Exactness is guaranteed and verifiable with existing tests. Est. M 2–20x |
| Phase 2 (structural) | **P1, P2, P5, P3, P12** | Larger rewrites. Do P5 and P10 together |
| Phase 3 (approximation) | **P7, P8** | As new functions. Decide the error spec and documentation first |
| Deferred | P14 (rayon) | Dependency and threading risk |

Acceptance criteria per phase:

- Phase 1: measured M ≥ 2x (the lower bound of the estimate) for the target cases.
- Phase 2: M ≥ 3x for large windows, and M ≥ 3x for `mad` / `iqr`.
- Phase 3: the error of the approximate functions is within spec (εn for GK, a k-dependent probabilistic bound for reservoir).

---

## 7. Validation plan

1. **Use existing tests as an oracle**: the tests in `stats.rs`, `stats_hist.rs`, `stats_scalar.rs`, plus `counts_match_a_sorted_model` (2000 random operations), `inverse_matches_recomputation_on_a_sliding_frame`, and `large_partition_stays_exact` in `stat_rank.rs`.
2. **Additional property tests**:
   - Radix select == the rank value of a full sort (random f64, with duplicates and extremes).
   - Two heaps == treap (random push/inverse sequences).
   - Monotonic deque == `BTreeMap` (with duplicates).
   - Block-merged Welford == plain Welford (relative error within 1e-12).
   - Approximation: statistically confirm GK's rank error ≤ εn on random data. For reservoir, confirm the error distribution over several seeds.
3. **Bit-identity policy**: even in the exact family, only P3 changes rounding order, so allow ULP comparison (e.g. within 4 ULP) there while requiring exact value equality everywhere else.
4. **Regression gate**: `cargo test` (feature `full`) fully passing + the benchmark's M meeting the phase acceptance criteria.
5. **Benchmark procedure**: as in §2.3. Anything below 1.3x is not judged as an improvement.

---

## 8. Risks and open questions

- **u32 row limit** (P5): decide the meaning of saturation beyond 2^32 rows.
- **Naming and exposure of approximate functions** (P7, P8): whether to put `*_approx` in the default `full` feature or a separate feature.
- **Safety of the fast hasher** (P12): tolerance for collision attacks with untrusted SQL input.
- **EXCLUDE frames** (P2, P6): `xInverse` is not called and `xStep` is replayed. The deque/heap assumptions were confirmed to hold, but tests must be added.
- **`p` latch spec**: currently the first non-NULL value is fixed. Should approximate functions follow the same spec?
- **GROUP BY row order**: document that the determinism of approximations depends on the plan.
- **wasm32**: SIMD (P3) and threads (P14) behave differently on the target. Stay with portable auto-vectorization.
- **Uncertainty of estimates**: the factors here are based on a cost model and implementation experience, to be replaced by Phase 0 measurements. Differences below 1.3x are not claimed.

---

## Appendix A: formulas

**Chan's parallel merge (mean, M2)**:

```
δ = μ_b − μ_a
n = n_a + n_b
μ = μ_a + δ·n_b/n
M2 = M2_a + M2_b + δ²·n_a·n_b/n
```

**Covariance merge**:

```
C = C_a + C_b + δx·δy·n_a·n_b/n   (δx = μx_b − μx_a, δy = μy_b − μy_a)
```

**Pébay's M3 / M4 merge** (for reference; verify against the original source at implementation time):

```
M3 = M3_a + M3_b + δ³·n_a·n_b·(n_a − n_b)/n²
     + 3δ·(n_a·M2_b − n_b·M2_a)/n

M4 = M4_a + M4_b + δ⁴·n_a·n_b·(n_a² − n_a·n_b + n_b²)/n³
     + 6δ²·(n_a²·M2_b + n_b²·M2_a)/n²
     + 4δ·(n_a·M3_b − n_b·M3_a)/n
```

**GK invariant**: for each summary element `(v_i, g_i, Δ_i)`, `g_i + Δ_i ≤ 2εn` and `Σg_i = n`. The rank error at an insertion position is ≤ εn.

**Reservoir quantile error**: the empirical distribution of a uniform sample of size k satisfies the DKW inequality `P(sup|F̂ − F| ≥ ε) ≤ 2exp(−2kε²)`. The probabilistic bound on rank error follows from this.

---

*This document is a design proposal and changes no code. All numbers are estimates except those cited from `docs/PERFORMANCE.md`.*
