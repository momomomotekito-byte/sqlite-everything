# 03-ANN: A design that beats sqlite-vec by 5x for vector search

- Target modules: `src/modules/ann_index.rs`, `src/modules/vector.rs`, `src/modules/vector_vtab.rs`
- Related benchmarks: `tools/bench_vec.py`, `tools/bench_compare.py`
- Source of measured values: `docs/PERFORMANCE.md`
- Status: research note (design only; no code has been changed)
- Treatment of numbers: **every number in the body except the three in chapter 0 is an "estimate"**. The basis is the complexity model readable from the code and extrapolation from publicly known typical values. They are not measurements.

**Overview.** Compared with sqlite-vec (vec0), our IVF index is on par for queries but about 6x slower to build. Because vec0 does an exact scan at this scale, our index scans 62.5% of the data yet still loses recall (0.955 vs 1.0). This note breaks down the cost, proposes ten improvements (SIMD distance kernels, k-means++/Elkan, radius-bounded adaptive nprobe, zero-copy index access, batch queries, and others), and combines them into a plan that targets ≥6x faster construction and 2-5x faster queries while keeping recall ≥0.98.

---

## 0. Current measurements (facts)

From `docs/PERFORMANCE.md` (N=3000, dim=64, 100 queries, k=10, single run):

| Metric | This extension (IVF) | sqlite-vec (vec0) |
|---|---:|---:|
| Build | 0.153 s | 0.025 s |
| Query (per call) | 0.216 ms | 0.215 ms |
| recall@10 | 0.955 | 1.0 (exact scan) |

What this tells us:

1. **Queries are on par, but we lose by 6.1x on construction.**
2. At this scale vec0 is an exact scan, and recall 1.0 follows from that. The fact that IVF takes the same time yet only gets recall 0.955 means **it is close to a full scan while still losing recall** (chapter 1).
3. The 0.153 s build is a real index construction including k-means. vec0's 0.025 s is just storing BLOBs and includes no index construction. Even so, aiming for 6x is worthwhile (from the user's point of view it is the same "load" time).

---

## 1. Current state as seen from the code (facts)

### 1.1 Query path

- `default_probe` (`ann_index.rs`): clamp `max(4k, (C+1)/2, 3)` to `C`.
  - N=3000, C=64, k=10 → `max(40, 32, 3)` = **40/64 = 62.5% of clusters scanned**.
  - With an average cluster size of 47, about 1,875 of 3,000 entries are scanned: 62.5% of a full scan.
- `query_entries`: distance to all centroids (C×D=4,096 elements, accumulated in f32→f64) → `ProbeHeap` → scan the entries of the selected clusters with f32 distances → `TopK` heap.
- `TopK::push` calls `key_cmp` on every comparison and compares id bytes only when distances are equal (it short-circuits, but the indirect cost of the comparison function itself remains).
- `parse_cached`: thread-local LRU. The key is a **memcmp of the whole BLOB** (about 780 KB). Even on a hit, the memcmp runs every time.
- `format_results`: formats the final k results with `fmt_num` (f64 rounding and `to_string`).

### 1.2 Build path

- `ann_build` receives its input as text `'id:a,b,c;...'`, parses it into f64 with `parse_f32_vec`, and copies it into `Vec<Vec<f64>>`.
- `kmeans`: initial centroids are **evenly spaced samples** (`points[i * n / c]`). Lloyd runs for at most 20 iterations.
  - One iteration = assignment (`nearest`: N×C×D = 3000×64×64 = 12.3M elements) + averaging + reseeding empty clusters.
  - Up to 20 iterations → **about 246 million f64 distance operations**.
- `l2_sq` (f64) is manually unrolled into 4 lanes. The indirection of `Vec<Vec<f64>>` hurts cache locality.
- After convergence, values are rounded to f32 and **all points are reassigned once more** (`nearest` again, N×C×D).
- `serialize` appends the id and f32 values per entry.

### 1.3 Data format

- Index BLOB: magic `ANIV` + version + dim + clusters + centroids (C×D×f32) + per-cluster entries (id + D×f32).
- About 780 KB for N=3000, D=64 (768 KB of vectors + ids + 16 KB of centroids).
- `vector_vtab` merely materializes a full scan of the shadow table `vec_index_data(vec_id, embedding BLOB)` into memory in `filter`. `best_index` consumes no constraints, and KNN ranking is left to SQL's `ORDER BY`. **ANN search does not exist here; it lives on the scalar-function side in `ann_index`**.

---

## 2. Bottleneck decomposition (estimated)

Estimated breakdown for the benchmark with N=3000, D=64, C=64, k=10, Q=100. Not measured, but derived from the complexity model.

### Breakdown of the 0.153 s build (estimated)

| Item | Estimated cost | Basis |
|---|---:|---|
| Text→f64 parse | 5-10 ms | `str::parse::<f64>` for 3000×64 = 192k components |
| k-means (20 iterations, scalar f64) | 100-130 ms | 246M elements × subtract, multiply, add. Effectively 2-3 GFLOPS |
| Reassignment after f32 rounding | 5-8 ms | 12.3M elements |
| Serialization | 1-3 ms | Writing 780 KB |

→ **k-means is about 80%**. Cutting this makes 6x a realistic target.

### Breakdown of the 0.216 ms query (estimated)

| Item | Estimated cost | Basis |
|---|---:|---|
| BLOB memcmp (on cache hit) | 10-20 µs | 780 KB ÷ about 50 GB/s |
| Centroid distances | 3-5 µs | 4,096 elements |
| Cluster scan (1,875 entries × 64 dim) | 120-160 µs | 120k elements, with f32→f64 conversion |
| TopK heap + formatting | 10-20 µs | k=10, `fmt_num` ×10 |

→ **The cluster scan is about 60-70%**. SIMD-izing the distance kernel and reducing the number of scanned entries both help.

### Note on fairness of the comparison

vec0's 0.215 ms is an exact scan of all 3,000 records (reading 768 KB every time). Our IVF reads only 62.5% yet takes the same time, which strongly suggests **our distance kernel is less efficient than vec0's** (because we accumulate in f64) (estimated). There is room for improvement on both sides.

---

## 3. Goals and success metrics

| Metric | Current | Goal | Meaning |
|---|---:|---:|---|
| Build (N=3000, D=64) | 0.153 s | **≤ 0.025 s (6x)** | Equal to or better than sqlite-vec |
| Query (k=10) | 0.216 ms | **≤ 0.108 ms (2x)**, ideal 0.043 ms (5x) | 2-5x faster than sqlite-vec's exact scan |
| recall@10 | 0.955 | **≥ 0.98** | Do not lose on quality |
| Index size | ~780 KB | ≤ 780 KB (no increase) | Quantization could even reduce it |

Definition of "win by 5x" (proposed): in the same process and on the same data, **queries are 5x faster and recall is at least 0.98**. Construction at least as fast. The benchmark should be made reproducible by extending `tools/bench_vec.py` to vary N, dimensionality and distribution (chapter 8).

---

## 4. List of options

| ID | Option | Main effect | Estimated speedup | Recall impact | Cost |
|---|---|---|---:|---|---|
| A1 | Adaptive nprobe via a distance lower bound | Query | 1.3-2.5× | Up to 1.0 if guaranteed | M |
| A2 | f32 SIMD distance kernel (AVX2/FMA) | Query, build | 2-5× (distance computation) | ±0.001 | M |
| A3 | 4-bit quantization + two-stage re-evaluation | Query, memory | 1.5-3× | 0 to −0.01 | L |
| A4 | HNSW | Query (large scale) | 3-10× | 0.95-0.99 | XL |
| A5 | LSH (p-stable projection) | Query (large scale) | 1-3× | 0.7-0.9 | L |
| A6 | The definitive k-means: k-means++ + Elkan | Build, recall | 3-8× (build) | +0.005-0.02 | M |
| A7 | Triangle-inequality centroid pruning | Query (large C) | 1.1-2× | None | S |
| A8 | mmap / zero-copy reference | Query | 1.05-1.15× | None | M |
| A9 | Batch query API | Query (per call) | 1.05-1.15× | None | S |
| A10 | Small TopK / allocation improvements | Query | 1.05-1.15× | None | S |

All speedups are **estimates**. A4/A5 may lose on build time at N=3000, so they are marked "for large scale".

---

## 5. Details of each option

### A1. Adaptive nprobe based on distance lower bounds

**Mechanism**

At build time, store each cluster's radius (the maximum L2 distance of members from the centroid, or the 95th-percentile radius). At query time:

```text
1. Compute distances d(q, c) to all centroids
2. Push each cluster's lower bound lb_c = max(0, d(q, c) - radius_c) into a priority queue
3. Pop the smallest lower bound and scan that cluster. Once top-k has k items, θ = the k-th distance
4. Stop when the head's lb > θ (exact: no point closer than θ can exist in unexplored clusters)
```

The current `default_probe` is a fixed heuristic (4k or C/2). Replace it with "cutoff driven by the data and the query".

**Effect on speed (estimated)**

- Data with strong cluster structure: nprobe drops from 40 to 3-10, cutting the cluster scan by 1.5-2.5x.
- Uniform random data (the current benchmark): radii are large and lower bounds loose, so the cutoff rarely fires (nprobe 30-50, estimated). Gain in that case: 1.0-1.3x.
- Computing the lower bounds itself is only C subtractions, so it is negligible.

**Impact on recall**

The cutoff condition is mathematically exact, so in principle recall is 1.0 (no missed k-th neighbor). If radii are quantiles, however, the guarantee becomes probabilistic. Expect 0.955 → 0.98-1.0 in practice (estimated).

**Memory**: +C×4 bytes (256 B for 64 clusters, 1 KB for 256 clusters). The index format becomes version 2 with backward compatibility (v1 behaves as before, treating radii as unknown).

**Implementation cost**: M (3-5 days). Priority queue, storing radii, v2 parsing, tests.

**Risks**

- On uniform data it never cuts off and only adds overhead. Separate a "guaranteed mode (exact)" from a "fast mode (quantile radius)".
- Large clusters (large N/C) inflate radii and loosen the bounds. Either increase C or use a hierarchical IVF.

---

### A2. f32 SIMD distance kernel (AVX2/FMA, `std::arch`)

**Mechanism**

The current `l2_sq_f32` converts f32 to f64 one at a time and accumulates in 4 lanes, which makes compiler auto-vectorization hard. On x86_64, use AVX2 with 8 lanes × 4 accumulators (32 elements per loop) + FMA, handle the rest with 8 lanes, and horizontally add at the end.

```rust
#[target_feature(enable = "avx2,fma")]
unsafe fn l2_sq_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [_mm256_setzero_ps(); 4];
    let mut i = 0;
    while i + 32 <= n {
        for lane in 0..4 {
            let va = _mm256_loadu_ps(a.as_ptr().add(i + lane * 8));
            let vb = _mm256_loadu_ps(b.as_ptr().add(i + lane * 8));
            let d = _mm256_sub_ps(va, vb);
            acc[lane] = _mm256_fmadd_ps(d, d, acc[lane]);
        }
        i += 32;
    }
    // 8-element blocks → horizontal add → remainder handled scalar
    // ...
}
```

Dispatch evaluates `is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")` once via `OnceLock<bool>`. aarch64 uses NEON (`vfmaq_f32`) and wasm uses `simd128` with the same structure; unsupported environments fall back to the current scalar version.

**Effect on speed (estimated)**

- The distance computation itself: 4-6x (estimated). At dim=64 there are only two loops plus a horizontal add, so overhead grows and the ceiling is around 5x.
- Whole query: 2-3x (distances are 60%+ of it). Build: 3-5x.

**Impact on recall**

f32 accumulation has more rounding error than f64, but at dim=64 with values in roughly [-1,1] the difference is ~1e-6 relative. The top-k boundary only flips near equal distances, so the recall impact is ±0.001 (estimated). Final results are shown to 6 digits, so it is practically indistinguishable.

**Memory**: none.

**Implementation cost**: M (2-4 days: three kernels + dispatch + error tests against the scalar version).

**Risks**

- Correctness of `unsafe` and `target_feature`. An equality test against the scalar version (relative error 1e-5) is mandatory.
- Build verification on cross platforms (Windows/MSVC, GNU, wasm, ARM).
- It may overlap with future Rust auto-vectorization, but that causes no real harm.

---

### A3. Reduce memory bandwidth with 4-bit quantization + two-stage re-evaluation

**Mechanism**

Per-cluster, per-dimension scalar quantization (4-bit, 16 levels):

```text
For each cluster c, store min[c][d], scale[c][d] = (max[c][d] - min[c][d]) / 15
code[e][d] = round((x[d] - min[c][d]) / scale[c][d])   // 4 bits per component, 2 components per byte

Approximate distance: dq = Σ_d (q[d] - (min[c][d] + code[e][d] * scale[c][d]))²
Error upper bound: err[c] = sqrt(Σ_d (scale[c][d] / 2)²)

Guaranteed re-evaluation:
  dq - err ≤ true distance ≤ dq + err
  If dq - err > θ (current k-th), exclude it
  Otherwise compute exactly with the f32 vector and finalize
```

Stage 1 scans only the 4-bit data (32 B/vector at dim=64); only candidates whose upper bound exceeds θ are read as f32 in stage 2. Hot data fits in L2 and memory bandwidth drops 8x.

**Effect on speed (estimated)**

- 2-4x if memory-bound. But unpacking 4-bit data (mask, shift, table lookup) adds compute, so at N=3000 it is 1.5-2.5x (estimated).
- Beyond N=100k the data spills out of L2/L3 and bandwidth savings really matter (estimated 3-5x).

**Impact on recall**

In exact mode using the error bound, final recall is identical to f32 (zero difference). In heuristic mode, where only the top M are re-evaluated, it is 0.98-0.99 (estimated).

**Memory**

- Quantized data: N×D/2 bytes (3000×32 = 96 KB) + min/scale (C×D×2×4 B = 32 KB).
- Keeping f32 as well would increase memory. Operating purely on quantized data reduces 768 KB → 128 KB. But f32 is needed for the final re-evaluation (partial retention of the top M is also acceptable).

**Implementation cost**: L (1-2 weeks: quantizer, error-bound computation, two-stage search, v3 format, tests).

**Risks**

- At N=3000 the data already fits in cache, so the effect is likely small.
- Quantization error reduces recall. Forgetting to store the error bound breaks the guarantee.
- Per-dimension min/max is sensitive to outliers (clamp them).

---

### A4. HNSW

**Mechanism**

A hierarchical graph. Higher layers are coarser, and local search happens in lower layers. Each node has M edges (bidirectional). On insertion, search efConstruction candidates and choose M. Queries descend with a beam of ef.

Suggested parameters: M=16, M0=32, efConstruction=200, ef=64.

**Effect on speed (estimated)**

- Query: at N=3000 with ef=64, 500-1,500 distance computations. Combined with A2, 0.02-0.05 ms (3-10x).
- Build: roughly 3000 × 200 × log(3000) distance computations plus graph management, 0.05-0.3 s (estimated). **This is at least as slow as the current IVF build, going against the 6x build goal**. It only pays off at N ≥ 100k.

**Impact on recall**: 0.95-0.99 (depends on parameters, estimated).

**Memory**: 768 KB of vectors + graph 3000 × 16 × 2 × 4 B ≈ 384 KB.

**Implementation cost**: XL (2-4 weeks: insert, delete, update, serialization, SQLite vtab integration, reproducibility).

**Risks**

- Heavy construction, which conflicts with the main goal (6x faster build).
- Delete/update handling is complex. A BLOB persistence format must be designed.
- Tests are unstable unless determinism (random seed) is preserved.

**Positioning**: a second index for a future with larger N. Not the main actor this time.

---

### A5. LSH (p-stable projection)

**Mechanism**

Project with a Gaussian random matrix W (L tables × D dimensions) and quantize each table into a B-bit hash. At query time, gather candidates from the same buckets in the L tables and re-evaluate them in f32.

Suggested parameters: L=16, B=8.

**Effect on speed (estimated)**

- Build: N×L×D = 3000×16×64 = 3.07M multiplications ≈ 1-5 ms (estimated). **The fastest build**.
- Query: on average 3000/256 ≈ 12 candidates per table × 16 = about 200 candidates → 200 distance computations. 0.02-0.05 ms (estimated).

**Impact on recall**: 0.7-0.9 (estimated). Poor separation on uniform, high-dimensional data, and parameter tuning is difficult.

**Memory**: projection matrix 16×64×4 B = 4 KB + hash tables (~N×L×8 B = 384 KB).

**Implementation cost**: L (1-2 weeks).

**Risks**

- Recall tuning tends to stall. The 0.98 goal is tough.
- Data-distribution dependent. It can beat IVF on real embeddings, but there is no guarantee.
- A deterministic RNG (fixed seed) is required.

**Positioning**: a fallback when build speed matters most. Unlikely to meet the recall goal.

---

### A6. The definitive clustering: k-means++ + Elkan + f32 SoA

**Mechanism**

1. **k-means++ initialization**: D² sampling (pick each point with probability proportional to the squared distance to the nearest centroid), made deterministic with a fixed-seed xorshift64*. Choose the best initial set from `2 + ln(C)` greedy trials.
2. **Prune assignment with Elkan's triangle inequality**: maintain the centroid distance matrix `d(c_i, c_j)` plus per-point upper bound `u(x)` and lower bounds `l(x, c)`. Skip many distance computations with `d(x, c) ≥ max(0, d(x, c_old) - d(c_old, c))`. Update bounds from centroid movement.
3. **SoA data layout**: replace `Vec<Vec<f64>>` with a contiguous `Vec<f32>` (N×D). Reuse the A2 SIMD kernel for distances.
4. **Early termination**: stop when the total centroid movement is below a threshold or the relative change in inertia < 1e-4. Max iterations 20 → 10.

**Effect on speed (estimated)**

- k-means++ reduces iterations 20 → 6-8 (estimated).
- Elkan cuts distance computations per iteration to 1/2-1/3 (estimated).
- SIMD f32 makes distances 3-5x faster (A2).
- Total 8-20x (estimated). Conservatively, 6x is within reach: 0.153 s → 0.01-0.025 s.

**Impact on recall**: better inertia, higher centroid quality → recall +0.005-0.02 (estimated).

**Memory**: 768 KB with f32 SoA (down from 1.5 MB with f64) + centroid distance matrix C²×4 B = 16 KB.

**Implementation cost**: M-L (3-7 days).

**Risks**

- Bugs in Elkan's bound updates cause either "just slower" or "wrong assignment". Add debug asserts for the invariants (lower bound ≤ true distance ≤ upper bound).
- Determinism: fixed seed + tie-break (ascending index) guarantees the same centroid sequence from the same input.
- Even with a fixed k-means++ seed, changing the floating-point order changes results. Guarantee it with SoA + a fixed order.

---

### A7. Centroid pruning via the triangle inequality (at query time)

**Mechanism**

Store the centroid distance matrix (C×C f32) in the index. At query time, first compute the distance `d(q, c*)` to the nearest centroid `c*`, then for each `c_j` compute

```text
lb_j = |d(q, c*) - d(c*, c_j)|   (lower bound from the triangle inequality)
```

If `lb_j ≥ θ` (the current k-th distance), skip computing `d(q, c_j)` entirely. Combined with A1's cutoff, "computing lower bounds" and "selecting probe candidates" can share work.

**Effect on speed (estimated)**

- At C=64 the full centroid distance computation is only 4,096 elements, so savings are 1.1-1.3x (estimated).
- At C=256 or more, 2-3x (estimated). It pays off at scale.

**Impact on recall**: none, since the lower bound is exact.

**Memory**: C²×4 B = 16 KB (C=64) to 256 KB (C=256). Including it in the index grows its size, so recomputing at query time is also an option (C² is small).

**Implementation cost**: S (1-2 days).

**Risks**: nearly meaningless at the current scale. Add it when increasing C.

---

### A8. Zero-copy reference to the index (mmap-resident)

**Mechanism**

The current `parse_cached` fully parses the BLOB into an owned `ParsedIndex` and does a 780 KB memcmp for key comparison every time. Instead:

1. Reference the BLOB pointer that SQLite passes directly, read offsets from the header, and build `&[u8]`/`&[f32]` views (no copy).
2. The cache key is `(ptr, len, hash of the first 16 bytes)`. Same pointer and same length means the same BLOB (SQLite guarantees the validity of the BLOB during the function call).
3. **Alignment adaptation**: SQLite BLOBs do not guarantee 4-byte alignment. Check `ptr as usize % align_of::<f32>() == 0`; when aligned use a zero-copy `&[f32]`, and when unaligned fall back to `read_unaligned` (no real penalty on x86/ARM) or an aligned copy.

**Effect on speed (estimated)**

- Eliminating the 780 KB memcmp: 10-20 µs/query → 1.05-1.15x (big when combined with the batch API).
- The first-parse copy disappears too, but 99 of the 100 benchmark queries are cache hits, so the main effect is the memcmp reduction.

**Impact on recall**: none.

**Memory**: no copy of the index in thread-local storage. It only references the BLOB in SQLite's page cache.

**Implementation cost**: M (3-5 days: verifying unsafe and lifetimes).

**Risks**

- BLOB pointer reuse (a different BLOB landing at the same address after free) can cause misidentification. Combine the leading hash with magic validation to reduce the collision probability.
- Endianness assumption (little-endian).
- An unaligned f32 reference is UB in Rust. Avoid it with `read_unaligned` or an aligned copy.
- wasm's memory model needs different handling.

---

### A9. Batch query API

**Mechanism**

```sql
SELECT ann_query_batch(:index, '0.1,0.2,...;0.3,0.4,...', 10);
-- → 'id1:0.5|id2:0.7;id1:0.2|...'
```

Process several queries in one call: parse once, reuse the output buffer, reuse the TopK heap. The benchmark's 100-iteration loop becomes one SQL call.

**Effect on speed (estimated)**

- SQL call overhead of ~2.8 µs × 100 = 0.28 ms (1.3% of the 21.6 ms total) is small, but memcmp, allocations and heap initialization disappear with batching: 1.05-1.15x (estimated).
- Thread-local cache hit rate also improves.

**Impact on recall**: none.

**Memory**: output buffer (queries × k × ~32 B).

**Implementation cost**: S (1-2 days).

**Risks**: bloating the SQL interface. Escaping rules for the delimiters must be decided (are `;` and `|` allowed in ids?).

---

### A10. Small TopK / allocation improvements

**Mechanism**

- Store `TopK` items in a stack array (like `SmallVec`) when `k ≤ 64`.
- Store `ProbeHeap` in a stack array when `C ≤ 256`.
- Reorganize `key_cmp` calls around distance comparison (compare ids only on equal distance, keeping the current short-circuit but inlining the function call).
- Give `format_results`'s output buffer `with_capacity(k * 24)`.

**Effect on speed (estimated)**: 1.05-1.15x. Mostly from fewer heap allocations.

**Impact on recall**: none.

**Memory**: none.

**Implementation cost**: S (half a day to a day).

**Risks**: almost none. Measure, and drop it if it doesn't help.

---

## 6. Combined strategy: aim for 6x build and 2x query at the same time

Some options don't reach 6x alone, so combine them. The order is "highest value for the cost".

### Phase 1: 6x build (0.153 s → ≤ 0.025 s)

Combination: **A6 (k-means++ + Elkan + SoA f32) + A2 (SIMD distances) + parsing straight into f32**

| Element | Estimated contribution | Estimated remaining time |
|---|---:|---:|
| Current | 1× | 0.153 s |
| Parse straight into f32 | 1.1× | 0.139 s |
| A2 SIMD kernel | 3× | 0.046 s |
| A6 k-means++ (iterations 20→7) | 2.8× | 0.016 s |
| A6 Elkan (assignment distances 1/2.5) | 1.5× (initial assignment only) | 0.012 s |
| Fixed costs (serialization, etc.) | — | ~0.005 s |
| **Total** | **~8×** | **~0.02 s** |

Conservatively 5-8x (estimated). 0.025 s is well within reach.

### Phase 2: 2x query (0.216 ms → ≤ 0.108 ms, ideal 0.043 ms)

Combination: **A2 (SIMD) + A1 (lower-bound nprobe) + A8 (zero copy) + A9 (batch) + A10 (small items)**

| Element | Estimated contribution | Estimated remaining time |
|---|---:|---:|
| Current | 1× | 0.216 ms |
| A2 SIMD kernel | 2.2× | 0.098 ms |
| A1 lower-bound nprobe (nprobe 40→~15) | 1.6× | 0.061 ms |
| A8 zero copy (memcmp reduction) | 1.08× | 0.056 ms |
| A9 batch (fewer calls/allocations) | 1.05× | 0.054 ms |
| A10 small items | 1.05× | 0.051 ms |
| **Total** | **~4.2×** | **~0.05 ms** |

Conservatively 2-2.5x (estimated). 5x depends on how well SIMD and nprobe do.

### Phase 3: quality (recall 0.955 → 0.98+)

- A6's centroid quality improvement (+0.005-0.02, estimated).
- A1's exact mode guarantees recall.
- Also measure on realistic embedding distributions (uniform random is the worst case).

### Phase 4: scaling (for N ≥ 100k, not the main goal this time)

- A3 (4-bit) + A4 (HNSW) + A7 (centroid pruning), switching based on N.
- At N=100k, D=384 the index is ~150 MB, where A3's bandwidth reduction and A4's graph search come into their own (estimated).

### Recommended implementation order

1. A2 (SIMD) — the foundation that helps both query and build.
2. A6 (k-means++/Elkan) — the star of the 6x build.
3. A1 (lower-bound nprobe) — the star of the query, with a recall-guarantee design.
4. A10 → A9 → A8 — accumulate small wins.
5. A3/A4/A5/A7 are deferred until N grows.

---

## 7. Verification plan

- Extend `tools/bench_vec.py` to cover:
  - N: 3,000 / 30,000 / 100,000
  - dim: 64 / 128 / 384 / 768
  - k: 10 / 100
  - Distribution: uniform random, Gaussian mixture (cluster structure), real embeddings (public datasets)
  - Comparison: sqlite-vec vec0 (exact scan), and Faiss/HNSW reference values where possible
- Metrics: build time, query p50/p95, recall@k (`ann_recall`), index size, peak memory.
- Measure each option as an independently toggleable feature so its contribution can be isolated.
- Regression: keep all existing `ann_index.rs` tests (determinism, boundary values, 5000 dimensions) passing with every option.

---

## 8. Originality that could be patent candidates

> **Disclaimer**: the following are technical observations only, not legal advice. Patentability should be judged together with a patent expert on the basis of prior-art searches (patent databases, non-patent literature).

### P1. Adaptive nprobe based on distance lower bounds (cluster radius + top-k cutoff)

- **Content**: store cluster radii in the index and explore `lb_c = max(0, d(q, c) - radius_c)` in ascending order with a priority queue. Using the k-th top-k distance θ as an upper bound, cut off exactly when `lb > θ`.
- **Basis for novelty (estimated)**: IVF nprobe is generally a fixed value or a heuristic (Faiss, etc.). Elkan's k-means prunes "assignment", not "search". The mechanism also differs from graph-based (HNSW) and learned scoring (ScaNN). The combination of "radius lower bound + cutoff by the k-th distance + staged probing" could be the core of a claim. A prior-art search is needed.
- **Estimated strength**: medium to strong.

### P2. Two-stage search with error bounds (quantized lower bound + f32 re-evaluation)

- **Content**: store an error upper bound `err[c]` for each 4-bit quantized cluster and use `dq - err ≤ d ≤ dq + err` to "exclude candidates that need no re-evaluation, with proof". Only candidates that need re-evaluation are read as f32.
- **Basis for novelty (estimated)**: PQ/SQ usually stops at an approximate value. approximate-then-rerank is widely known, but "embedding the upper-bound computation that proves re-evaluation unnecessary into the index format" is specific. A claim could be limited to the storage format of the bound and the exclusion condition.
- **Estimated strength**: medium.

### P3. Alignment-adaptive zero-copy access to SQLite BLOBs

- **Content**: inspect at runtime the alignment of the BLOB pointer SQLite passes; when aligned, reference `&[f32]`-equivalent zero-copy, and when unaligned switch to an aligned copy or unaligned reads. The cache key is pointer + length + leading hash.
- **Basis for novelty (estimated)**: zero-copy in general is known. But solving the constraint that SQLite BLOBs carry no alignment guarantee with a "runtime branch" is specific, and the usage context as a SQLite extension is identified. A claim limited to SQLite extensions could hold.
- **Estimated strength**: medium.

### P4. k-means construction with guaranteed determinism (fixed seed + deterministic tie-break)

- **Content**: as a SQLite user-defined function, guarantee "same input → same BLOB". Fixed xorshift seed, ascending-index tie-break, fixed SoA operation order.
- **Basis for novelty (estimated)**: non-determinism in parallel k-means is a known problem. Implementing determinism itself is nearly trivial, and k-means++ is known too, so estimated patentability is weak. Mentioned only as a differentiator.

### P5. Reusing the candidate heap in batch queries

- **Content**: reuse the TopK heap and output buffer across several queries.
- **Basis for novelty (estimated)**: a general optimization; estimated patentability is very weak.

**Summary**: technical originality ranks P1 > P2 > P3 (estimated). None of these can be asserted before a prior-art search of papers and patents.

---

## 9. Risks and open issues

1. **Nature of the benchmark data**: uniform random is neither the best nor the worst case for IVF, but with no cluster structure A1's lower bounds rarely help. Re-measuring on real embeddings is mandatory.
2. **N=3000 is small**: 768 KB fits in L2. Do not conflate conclusions with those at large scale (memory-bound). Measure A3's effect only after N grows.
3. **Fairness of the comparison**: vec0 is an exact scan. Prepare a separate comparison for when sqlite-vec gains an ANN index.
4. **Floating-point determinism**: SIMD and SoA change the operation order. Fix test expectations at the "6-digit display" level.
5. **Platforms**: AVX2 is x86_64 only. Fallbacks and CI verification are needed for ARM (NEON), wasm (simd128) and unsupported environments.
6. **Unsafe surface**: A2 and A8 add unsafe. Cover it with tests and Miri (where possible).
7. **Index format versioning**: A1 (radii), A3 (quantization), A7 (centroid matrix) extend the format. Decide v1 backward compatibility and the `ann_is_valid` specification first.
