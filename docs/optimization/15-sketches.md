# 15. Improvement design for sketch structures: Roaring / t-digest / GK / Count-Min / HyperLogLog

> **Overview (English summary).** This document proposes concrete, staged improvements to two sketch modules. For the bitmap index it proposes Roaring-style containers, a faster rank/select index, cache-key sharing, zero-word skipping in binary ops, 4-lane ILP, and an HLL-based cardinality estimate. For the quantile sketch it proposes buffered insertion with bulk merge, a compact BLOB format, a prefix-max query cache, incremental integer thresholds, in-place merging, duplicate aggregation, and an optional t-digest mode. Every speedup, error, and memory figure is an estimate. No new algorithm is claimed as novel; all of them are re-implementations or integrations of published work.

| Item | Content |
|---|---|
| Status | Design proposal (no implementation; nothing other than this document has been changed) |
| Target | `src/modules/bitmap_index.rs` (905 lines), `src/modules/quantile_sketch.rs` (802 lines) |
| Related | `07-aggregates.md` (preliminary study of approximate quantiles), `10-novelty.md` (novelty policy) |
| Numbers | Every speedup, error, and memory figure in this document is an **estimate**. Measured values appear only with an explicit citation. |

> Assumptions for estimates: x86-64 / around 3 GHz, release build, SQLite in the same process with the same query plan.
> Speedups are in-module speedups **M** (the ratio after removing the fixed costs of the SQLite VM and rusqlite). Let `n` be the row count,
> `k` the number of GK tuples, and `m` the bitmap bit length. Line numbers refer to the source at the time of writing.

---

## 0. Summary

- The current `bitmap_index.rs` is a **dense u32 word array** (only trimming trailing zero words) and lacks Roaring's container split and RLE. `quantile_sketch.rs` has **only GK**, and performs a `Vec::insert` (an O(k) memmove) for every row.
- Three items are most worth importing from papers and specifications:
  1. **Roaring containers** (switch between array / bitset / run by cardinality) → the size and work of sparse bitmaps become proportional to "the actual number of elements" instead of "the maximum position" (estimated 10-50x).
  2. **Buffered merging for GK** (the same shape as t-digest's progressive merging) → cut the per-row memmove to about k/b (estimated 5-15x).
  3. **HLL register estimation** → relieve the saturation of the existing `bitmap_cardinality_estimate` (relative standard error 1.04/√m, estimated range extended by about 2^8).
- t-digest is added not as a replacement for GK but as a **new tail-specialized mode** (with no worst-case guarantee).
- The Count-Min sketch has no natural application point on either file's current SQL surface, so **this design does not implement it** (§4.3 gives the reason and where it could go in the future).
- **No novelty is claimed.** Every proposal is a re-implementation or integration of a published algorithm (§7).

---

## 1. Current state of the target implementations

### 1.1 `bitmap_index.rs`

| Functions | Data structure | Complexity (current) |
|---|---|---|
| `bitmap_from_list`, `bitmap_from_range` | Dense `Vec<u32>` (LE), up to 4 Mi words = 16 MiB | Proportional to the maximum position |
| `bitmap_to_list` | u64 word scan + `trailing_zeros` | O(words) |
| `bitmap_and/or/xor/andnot` | Allocates the max length of both operands, operates on u64, trims at the end | O(max(len_a, len_b)) |
| `bitmap_popcount`, `bitmap_contains` | Linear scan / direct word access | O(words) / O(1) |
| `bitmap_rank`, `bitmap_select`, `bitmap_next_set` | `RankIndex` (cumulative popcount `Vec<u64>` every 256 bit) + thread-local LRU | rank: block lookup + ≤8 popcounts, select: binary search in `find_block` + ≤8 words + `select_in_word` |
| `bitmap_cardinality_estimate` | Linear Counting (`-m ln(V/m)`, m = bit count) | O(words), saturates at high occupancy |

Design points:

- The external format is "a BLOB of length a multiple of 4 = a u32 word sequence" with no header or container. Any BLOB whose length is a multiple of 4 is a valid bitmap.
- `RankIndex` stores only the prefix sum per 8 words (256 bit). `select` does a binary search in the block array and then scans at most 8 words.
- `RankCache` holds at most 4 entries, each up to 1 MiB. The key is the entire BLOB, and each `put` makes another copy with `key.to_vec()`. Hits are decided by a full `memcmp` (collision-free but O(size)).
- `bitmap_cardinality_estimate` estimates "the number of distinct values when uniform hashes are placed into m bit slots" with Linear Counting. Once the bits are nearly full, the estimate sticks at m.

### 1.2 `quantile_sketch.rs`

| Functions | Data structure | Complexity (current) |
|---|---|---|
| `qsketch` (aggregate), `qsketch_add` | `Sketch` = `eps`, `n`, `p`, `Vec<Entry>` (`value: f64`, `g: u64`, `delta: u64` = 24 B each) | `add`: binary search O(log k) + `Vec::insert` O(k) |
| `qsketch_merge` | Linear merge of two sorted sequences + `compress` | O(k_a + k_b) |
| `qsketch_query` | Linear scan accumulating rmin from the front | O(k) |
| `qsketch_new`, `qsketch_count`, `qsketch_error` | BLOB round trip | O(k) (parse) |
| `qsketch_exact` | Parse the value sequence → sort all → type-7 | O(n log n) |

- Capacity is `max(ceil(4/eps), 16)`. GK's theoretical space is O((1/ε)·log(εn)), so this is deliberately small (memory-first).
- `compress` works right to left, merging neighbors while `g_i + g_{i+1} + Δ_{i+1} ≤ 2εn`. It does not use the original BAND condition (`Δ_i ≥ Δ_{i+1}`), but the main invariant is preserved.
- The BLOB is `QSK1` + a 36 B header + 24 B × tuple count, storing value, g, and Δ at fixed width.

---

## 2. Summary of techniques from papers and specifications

### 2.1 Roaring bitmap (Lemire et al. 2016, RoaringFormatSpec)

Represents a set of 32-bit integers in two levels: "high 16 bits = key, low 16 bits = container". There are three container types:

| Type | Representation | Size |
|---|---|---|
| array | Sorted `u16` sequence | 2·cardinality bytes |
| bitset | Fixed 65536-bit bitmap (`u64`×1024) | Always 8192 bytes |
| run | Sequence of `(start, length−1)` | 2 + 4·runs bytes |

Core techniques:

- **Type switching by cardinality**: use array if a container's cardinality is ≤ 4096, bitset otherwise. Use run only when it is "smaller than the bitset (8192 B) and also smaller than the array (2c B)". The spec recommends ≤ 2047 runs (2048 runs gives 8194 B, larger than the bitset).
- **Container-wise operations**: AND/OR/XOR/ANDNOT match keys, compute only the common keys container to container, and pick the output type from the result cardinality. Both bitset → word ops; both array → linear merge; array vs bitset → check only the array's values.
- **rank/select**: global rank from a prefix sum of container cardinalities, and inside a container by binary search (array) or popcount (bitset). select works the same way.
- **Portable format**: cookie → descriptive header (key and cardinality−1) → offsets → container bodies. The same set can have multiple serializations (depending on the presence of run cookies).

The only guarantee is exactness of the set operations; the compression ratio is data-dependent. The paper reports that it is "several times faster, sometimes up to two orders of magnitude faster, than RLE-style formats (WAH/Concise/EWAH), and more compact as well".

### 2.2 t-digest (Dunning & Ertl 2019)

Summarizes a distribution with a sequence of clusters (centroid = mean and weight). The core technique is the **scale function**:

```text
k1(q) = δ/(2π) · asin(2q − 1)                      # classic
k2(q) = δ/(4 ln(n/δ) + 24) · ln(q/(1−q))
k3(q) = δ/(4 ln(n/δ) + 21) · { ln 2q        (q ≤ 1/2)
                              −ln 2(1−q)   (q > 1/2) }
```

- Each cluster is constrained so that its "width in k-space" is at most 1: `k(q_right) − k(q_left) ≤ 1`.
- k1 makes cluster size proportional to √(q(1−q)), k2 to q(1−q), and k3 to min(q, 1−q). Clusters get smaller in the tails (q ≈ 0, 1), so the **relative error** approaches a constant.
- Merging is "buffer, sort, then merge with existing centroids". For each output centroid, compute `q_limit = k^{-1}(k(q) + 1)` once and keep merging while `q ≤ q_limit`.
- With the same δ, the union of multiple digests is still a valid digest (mergeable).
- Accuracy is empirically good (especially in the tails), but there is **no worst-case rank guarantee**. Weak ordering after merging affects the error.

### 2.3 Greenwald–Khanna (SIGMOD 2001)

Keeps tuples `(v_i, g_i, Δ_i)` in value order. `rmin_i = Σ_{j≤i} g_j` and `rmax_i = rmin_i + Δ_i` are lower and upper bounds on the true rank.

**Invariants**:

```text
(1) g_i + Δ_i ≤ 2εn        (all tuples)
(2) Σ g_i = n
```

- Insert: binary search the position, set `g = 1`, `Δ = ⌊2εn⌋ − 1` if internal, `Δ = 0` if min or max (both ends are exact sentinels).
- Compress: merge adjacent `i, i+1` only while `g_i + g_{i+1} + Δ_{i+1} ≤ 2εn`. The original BAND variant additionally enforces `band(Δ_i) ≤ band(Δ_{i+1})` to derive a space bound.
- Query: find the first i with `rmin_i + Δ_i > r + εn` and return `v_{i−1}`. This guarantees `|true rank − r| ≤ εn`.
- Space: O((1/ε)·log(εn)). Mergeable, but the ε after merge is a size-weighted average and can never be better than the inputs.

### 2.4 Count-Min Sketch (Cormode & Muthukrishnan 2005)

A counter array with `d` rows × `w` columns. `w = ⌈e/ε⌉`, `d = ⌈ln(1/δ)⌉`.

- Update: add `c` to the counter at the hash `h_j(x)` in each row.
- Point query: `min_j C[j][h_j(x)]`. With non-negative updates it never underestimates.
- Guarantee: the estimate `f̂` satisfies `f(x) ≤ f̂ ≤ f(x) + εN` with probability `1−δ` (N is the total update mass).
- **conservative update**: compute `m = min_j C[j][h_j(x)]` and update only the rows equal to the minimum to `m + c`. This greatly reduces overestimation in practice.
- Merging is element-wise addition (linearity). Range queries can be supported with difference counters.

### 2.5 HyperLogLog (Flajolet et al. 2007, HLL++ 2013)

`m = 2^b` registers `M[1..m]`. Split an element's hash into the top b bits (register index) and the remaining `w` bits, compute `ρ(w) =` the position of the leftmost 1 (1-based), and set `M[j] = max(M[j], ρ(w))`.

**Estimator** (harmonic mean):

```text
E = α_m · m² / Σ_j 2^(−M[j])
α_m = 0.7213 / (1 + 1.079/m)   (m ≥ 128; m = 16/32/64 use 0.673/0.697/0.709)
standard error σ ≈ 1.04 / √m
```

Corrections:

- Small range: if `E ≤ 2.5m` and the zero-register count `V > 0`, use Linear Counting `m·ln(m/V)`.
- Large range (32-bit hash): `−2^32·ln(1 − E/2^32)`.
- Merging is the max per register.

HLL++ adds a 64-bit hash, empirical bias correction, and a sparse representation (promoted to dense). HLL is powerful because of the model "each element contributes to one register under a uniform hash", and because **the maximum register value captures the log-scale of the cardinality**.

---

## 3. Differences from our implementation

| Structure | Technique from paper/spec | Our implementation | Key difference |
|---|---|---|---|
| Roaring | 16-bit keys + array/bitset/run containers, 4096 threshold, container-wise ops, portable format | Dense u32 word sequence, only trailing-zero trim. No runs | Size is proportional to the maximum position even for sparse sets. `bitmap_from_range(0, 2^27)` is 16 MiB; Roaring would be 1 run |
| t-digest | centroid + scale function k, cluster width ≤ 1 in k-space, tail relative accuracy, mergeable | GK only (`(v,g,Δ)` tuples) | No t-digest relative error or tail specialization. GK guarantees absolute rank error εn |
| GK | Invariants `g_i+Δ_i ≤ 2εn`, `Σg=n`, `Δ=⌊2εn⌋−1`, compression condition, O(1/ε·log εn) | Implements the same invariants. Right-to-left compression (no BAND), capacity 4/ε, `Vec::insert` per row | Capacity is below the theory. Insertion is an O(k) memmove. Compression on every capacity overflow. Query is a linear scan |
| Count-Min | d×w counters, min query, conservative update, additive merge | None | Not implemented. Not applied in this design (§4.3) |
| HyperLogLog | Registers `M[j]=max ρ`, harmonic mean, α_m, small/large corrections, max merge | Linear Counting only (`cardinality_estimate`) | No register structure, so it saturates at m under high occupancy |

Notes:

- The difference from Roaring is not just "compression" but also **how much memory an operation touches** and **the locality of rank/select**. Our `RankIndex` scans the whole dense array, whereas Roaring touches only the non-empty containers.
- GK's invariants themselves match the original. The differences are mostly engineering: capacity, insertion cost, and compression frequency.
- HLL's "registers" can be computed **without adding a new data structure** by treating each byte of an existing BLOB as one register (§4.1 B6). The uniform-hash-occupancy assumption is the same as Linear Counting's.

---

## 4. Proposals

### 4.1 Bitmaps (`bitmap_index.rs`)

#### B1. Incremental introduction of Roaring-style containers

| Item | Content |
|---|---|
| Target | `bitmap_arg` (132–142), `words_from_positions` (176–196), `binary_op` (377–393), `popcount_bytes` (317–323), `RankIndex` (518–612), `positions_to_text` (201–225), `range_bitmap` (425–472) |
| Classification | Exact (set operations are identical) |
| How | Internally hold `enum Container { Array(Vec<u16>), Bits(Box<[u64; 1024]>), Run(Vec<(u16, u16)>) }` plus a key-ascending `Vec<(u16, Container)>`. `bitmap_arg` decodes the dense BLOB into containers and stores them in the cache (B3). AND/OR/XOR/ANDNOT match keys and operate container to container, choosing array if cardinality ≤ 4096, run if it is smaller than both array and bitset, and bitset otherwise. rank/select use a prefix sum of container cardinalities + in-container rank/select. The external format stays the existing dense BLOB (compatible). Optionally add `bitmap_encode(blob, 'roaring')` / `bitmap_decode` to provide a portable format for storage and transfer |
| Expected speedup | Sparse (density ≤ 1%): operations **estimated 10-50x**, BLOB size **estimated 20-100x**. Range bitmaps via runs **estimated 10^3x in size**. Dense (≥ 25%): **estimated 0.9-1.2x** (container-branching overhead) |
| Basis of estimate | Sparse sets touch only what is proportional to the number of non-empty containers and elements. When dense, the word work is the same and only container-boundary checks are added. The paper also reports large differences on sparse, sorted data |
| Effect on accuracy | None (make it bit-exact) |
| Risk | Implementation size. Boundary bugs in container type switching (array↔bitset). Redesigning the cache's memory limit. If the external format changes, it must not collide with arbitrary BLOBs, so **separating it under new function names is safer** |
| Implementation cost | High (500-800 lines + tests using the existing dense implementation as an oracle). Stage 1: `RankIndex` internal representation only; stage 2: operations; stage 3: new format |
| Priority | Medium (largest effect, largest cost) |

#### B2. u32 rank/select index, Eytzinger layout, PDEP select

| Item | Content |
|---|---|
| Target | `RankIndex` (518–545), `find_block` (615–626), `select` (580–611), `select_in_word` (630–640) |
| Classification | Exact |
| How | (a) Make `block_rank` a `Vec<u32>` (`MAX_BITS = 2^27`, so the prefix sum fits in 2^32). (b) Arrange the block array in Eytzinger layout (BFS order) to improve binary-search branch prediction and prefetching. (c) `select_in_word`: skip bytes with a 256-entry byte-popcount table, and when BMI2 is available use `pdep(1 << k, word)` + `tzcnt` for O(1). AMD Zen1/2 have slow PDEP, so fall back via runtime detection. (d) Keep `rank`'s current ≤8 popcounts |
| Expected speedup | select **estimated 1.2-1.8x** (BLOBs ≥ 1 MiB), rank **estimated 1.0-1.1x**, index memory **0.5x**, build **estimated 1.1-1.3x** |
| Basis of estimate | Binary search over 512 Ki blocks means up to 19 random accesses. u32 doubles the entries per cache line, and Eytzinger improves locality of the comparison path. `select_in_word` replaces an average of k/2 bit scans with a few instructions |
| Effect on accuracy | None |
| Risk | Making block_rank u32 conflicts with a future change extending `MAX_BITS` beyond 2^32, so add a constant assertion. Off-by-one in Eytzinger construction. CPU dependence of PDEP |
| Implementation cost | Low-medium (100-180 lines) |
| Priority | High (low-risk, local improvement) |

#### B3. Key sharing and fingerprint-based early rejection in the parse cache

| Item | Content |
|---|---|
| Target | `RankCache::get/put` (653–687), `rank_index_cached` (697–708), call sites (89–116) |
| Classification | Exact (cache semantics unchanged) |
| How | (a) Make `bitmap_arg` return `Arc<[u8]>`, shared between the cache and the function body, removing the `key.to_vec()` on `put`. (b) Store a 64-bit fingerprint ("length + hash of the first/last 32 bytes") per entry, and have `get` compare length → fingerprint → full `memcmp`. This makes a miss O(1). (c) Explicitly document that a full comparison on a hit is unavoidable because the design is collision-free (do not make it probabilistic) |
| Expected speedup | **Estimated 1.1-1.4x** on alternating access with many misses, **estimated 1.0-1.1x** on repeated hits of the same BLOB (memcmp dominates). Memory 1.0x |
| Basis of estimate | A 1 MiB memcmp costs tens of µs due to memory bandwidth. Fingerprint comparison is a few ns. On a hit, however, the full comparison remains |
| Effect on accuracy | None (the fingerprint is only a filter) |
| Risk | Call-site changes from `Arc` (rank/select read the same `bytes`, so ownership cannot simply move). Accounting for the cache's memory limit |
| Implementation cost | Low (60-120 lines) |
| Priority | Medium |

#### B4. Zero-word skipping and effective-length truncation in binary ops

| Item | Content |
|---|---|
| Target | `binary_op` (377–393), `trim_zero_words` (395–421) |
| Classification | Exact |
| How | Find each operand's longest non-zero word `significant_words()` from the end in u64. Use `min` as the effective length for AND, the left operand for ANDNOT, and `max` for OR/XOR. Inside the u64 loop: for AND, `a==0 || b==0` gives 0; for OR, if one side is 0 copy the other; for ANDNOT, `a==0` gives 0. Do the same for the trailing u32 word. Remove the final trim and cut at the effective length |
| Expected speedup | AND with very different lengths **estimated 2-10x** (output writes are proportional to the min length), same length **estimated 1.2-2x**, OR **estimated 1.1-1.5x**. Dense and same length **estimated 1.0-1.2x** |
| Basis of estimate | Currently it always allocates the max length and writes every word. Not reading the shorter operand's trailing zeros also lets it skip zero-filling the output |
| Effect on accuracy | None |
| Risk | Handling the trailing u32 word, zero-extension semantics (same as current), miscounting the effective length |
| Implementation cost | Low (60-100 lines) |
| Priority | High |

#### B5. 4-lane unrolling of popcount and boolean ops (ILP)

| Item | Content |
|---|---|
| Target | `popcount_bytes` (317–323), `binary_op`, `RankIndex::build` (526–540) |
| Classification | Exact |
| How | Split popcount across 4 independent u64 accumulators, adding 4 words per iteration (hides POPCNT's latency 3 / throughput 1). For binary ops, after `Vec::resize(len, 0)`, write by index in 8-byte units to avoid `extend_from_slice`'s capacity checks, and manually unroll u64×4 |
| Expected speedup | popcount **estimated 1.5-2.5x** (≥ 1 MiB, L2 or larger), binary ops **estimated 1.5-2.5x** (up to memory bandwidth). ≤ 64 KiB **estimated 1.0-1.3x** |
| Basis of estimate | The current `total += count_ones()` is limited by the addition dependency chain (about 3 cycles/word). With 4 lanes it approaches throughput-bound (1 word/cycle). At large sizes, bandwidth is the ceiling |
| Effect on accuracy | None |
| Risk | Almost none (only code complexity) |
| Implementation cost | Low (40-80 lines) |
| Priority | High |

#### B6. High-occupancy cardinality estimation with HLL registers (`bitmap_cardinality_estimate`)

| Item | Content |
|---|---|
| Target | `cardinality_estimate` (496–511) |
| Classification | Approximate (upper/lower-bound guarantees are probabilistic) |
| How | Treat each byte of the BLOB as one register (w = 8 bit): `M_j = leading_zeros(byte) + 1` (0 bytes → 0). `Z = Σ 2^(−M_j)`, `E_H = α_m·m²/Z` (m = byte count, α_m from the HLL formula). If `E_H ≤ 2.5m` and zero registers `V > 0`, use the current bit-level Linear Counting; otherwise use `E_H`. For m < 16, use Linear Counting only. Document the saturation ceiling of 8-bit registers (estimated value ≈ α_m·m·2^8) |
| Expected speedup | Speed **estimated 1.0x** (same scan). Accuracy at high occupancy goes from "saturating at m" to **relative standard error 1.04/√(m/8)** (e.g. 3.3% at 8 Ki bit, 0.29% at 1 Mi bit). The estimated ceiling extends to `α_m·m·2^8` ≈ 23·m (m in bits) |
| Basis of estimate | If each element sets one bit under a uniform hash, registers cut at byte boundaries exactly match HLL's `M[j] = max ρ` (register number = low bits, ρ = position of the leftmost 1 within the byte). The standard error is HLL's analytical result itself |
| Effect on accuracy | Low occupancy unchanged (Linear Counting is more accurate). High occupancy greatly improved. It requires the "uniform hash occupancy" assumption, under which both estimators are meaningless for structured input like `bitmap_from_range` (same as current). Document this |
| Risk | Reinterpreting arbitrary BLOBs, discontinuity at the switch boundary, the 8-bit limit, bias on non-uniform data |
| Implementation cost | Medium (100-150 lines + statistical tests on synthetic hash sets) |
| Priority | Medium |

### 4.2 Quantile sketch (`quantile_sketch.rs`)

#### Q1. Buffered insertion + bulk merge

| Item | Content |
|---|---|
| Target | `Sketch::add` (235–259), `Sketch::compress` (261–288), the flush before `to_blob` / `query` / `merge` |
| Classification | Approximate (guarantees remain GK's) |
| How | Keep `buffer: Vec<f64>` (capacity b = max(64, ⌊1/(2ε)⌋), capped at 4096). `add` just pushes and does `n += 1`. Every b items, `buffer.sort_unstable_by(total_cmp)` → linear merge with existing entries → one `compress()`. `query` / `to_blob` / `merge` flush first. The scalar `qsketch_add` converts to a BLOB every time, so it flushes every time (the benefit is mainly on the aggregate path) |
| Expected speedup | Elements moved per row ≈ k/b (6.25 at k=400, b=64) vs. current ≈ k/2 (200) → about 30x fewer memmoves. Overall add **estimated 5-15x** (n ≥ 10^5, ε=0.01), and at ε=0.001 (k=4000) **estimated 10-30x**. At small n the sort dominates, so **estimated 1.0-1.5x** |
| Basis of estimate | `Vec::insert` moves up to 9.6 KiB (400 × 24 B) per row. With batching, it is one merge (about 464 items) per 64 rows |
| Effect on accuracy | The invariants hold with the same threshold, so the εn guarantee is unchanged. The tuple sequence may differ (compression timing differs). Determinism is preserved (fixed b, stable merge with `total_cmp`) |
| Risk | Forgetting to serialize the buffer (always flush), ordering of duplicate values, consistency of `n` and `Σg`, memory +b×8 B |
| Implementation cost | Medium (100-180 lines) |
| Priority | **Highest** |

#### Q2. BLOB format v2 (varint + XOR delta)

| Item | Content |
|---|---|
| Target | `to_blob` (398–412), `from_blob` (414–465), `HEADER_LEN`/`ENTRY_LEN` (83–86) |
| Classification | Exact (reversible encoding) |
| How | `QSK2` magic + kind byte. Values are the XOR with the previous value in Gorilla style (window of leading/trailing zeros + significant bits), `g` and `Δ` written as LEB128 varints. Typically value 8 B + g 1 B + Δ 2-4 B = 11-13 B (currently 24 B). Keep `QSK1` read-only |
| Expected speedup | BLOB size **estimated 1.8-2.5x** (3x+ for sorted, near values), scalar round trip **estimated 1.5-2x**, aggregate finalize **estimated 1.2-1.5x** |
| Basis of estimate | Currently value, g, and Δ are always 8 B fixed. g is mostly 1, and Δ is around n·2ε, fitting in 2-4 B. Values are sorted, so the XOR's high bits are shared |
| Effect on accuracy | None |
| Risk | Strict varint validation (no infinite loop on a corrupt BLOB), QSK1 compatibility, endianness |
| Implementation cost | Medium (150-250 lines) |
| Priority | High |

#### Q3. O(log k) query via a prefix-rmax cache

| Item | Content |
|---|---|
| Target | `Sketch::query` (290–320) |
| Classification | Exact (result identical) |
| How | Since `rmax_i = rmin_i + Δ_i` is not monotonic, build its prefix max `P_i = max_{j≤i} rmax_j` in O(k) and cache it (dirty flag). Binary search for the first i with `P_i > target + bound` and return `v_{i−1}` (i=0 is the minimum). The prefix max makes it exactly equivalent to the linear scan |
| Expected speedup | At k=400, a single query **estimated 5-20x**. In aggregation there is one finalize, so E is about 1x. It pays off for multiple queries against the same BLOB (combined with Q2) |
| Basis of estimate | 400 comparisons become about 9. However, the O(k) BLOB parse remains |
| Effect on accuracy | None |
| Risk | Proving and testing prefix-max equivalence, missed invalidation |
| Implementation cost | Low (40-80 lines) |
| Priority | Medium |

#### Q4. Incrementally maintained integer threshold

| Item | Content |
|---|---|
| Target | `add` (247–253), `compress` (269–278) |
| Classification | Approximate (same guarantee) |
| How | Keep `thresh: u64 = ⌊2εn⌋` and `frac: f64` in the state. Per row do `frac += 2ε`, and when `frac ≥ 1` do `thresh += 1; frac -= 1`. Set Δ = `thresh.saturating_sub(1)`, and compress with the integer comparison `merged_g + anchor.delta ≤ thresh`. Every 1024 rows, recompute from n to reset rounding error |
| Expected speedup | add **estimated 1.05-1.2x**, compress **estimated 1.1-1.3x** |
| Basis of estimate | Removes the per-row multiplication, floor, and u64 cast. After Q1 it is memmove-dominated, so the relative effect is small |
| Effect on accuracy | Maintains the invariant exactly in integers (more consistent than the current f64→u64 conversion). The tuple sequence may differ |
| Risk | f64 error accumulation (mitigated by periodic recomputation), ε being an arbitrary f64 |
| Implementation cost | Low (30-60 lines) |
| Priority | Medium |

#### Q5. In-place merge and skipping unnecessary compress

| Item | Content |
|---|---|
| Target | `Sketch::merge` (330–396) |
| Classification | Approximate (same guarantee, aiming for identical output) |
| How | Return a clone for empty input. If the sum fits in capacity, skip the final compress. Resize the larger `Vec` to `n_a + n_b` and merge from the back with two read pointers and one write pointer (overlap-safe). `successor_gap` reads only from the other side. Equal values add g/Δ |
| Expected speedup | Merge **estimated 1.3-2x**, peak memory **0.5-0.7x** |
| Basis of estimate | Eliminates allocating the output `Vec` and copying all elements. Compress only on capacity overflow |
| Effect on accuracy | Identical output if it reproduces the current rules exactly |
| Risk | Index bugs in backward merging, order dependence of equal-value handling |
| Implementation cost | Medium (80-150 lines) |
| Priority | Medium |

#### Q6. Aggregating duplicates into g

| Item | Content |
|---|---|
| Target | `Sketch::add` (240–259) |
| Classification | Approximate (GK guarantee preserved) |
| How | If, right after the insertion position (start of the equal-value tuples), there is an equal tuple satisfying `g + Δ + 1 ≤ thresh`, do `g += 1` instead of creating a new tuple (also incrementing `n`). This is equivalent to "insert right after the equal value and merge with the neighbor" and preserves the invariants. Otherwise do a normal insert |
| Expected speedup | Columns with a high duplicate rate **estimated 3-50x** (e.g. 99% duplicates, distinct 100 → about 100 tuples, almost no memmove). On distinct data **estimated 0.97-1.0x** (a slight loss from the equality check) |
| Basis of estimate | The tuple count is capped at the number of distinct values, reducing `Vec::insert`'s movement |
| Effect on accuracy | As long as the invariants hold, the guarantee is unchanged. The interpretation of rank intervals for duplicate values follows the existing documentation |
| Risk | Proving the invariant (exactly verifying the merge condition), incrementing g on the max tuple, `total_cmp` behavior for −0.0/+0.0/NaN |
| Implementation cost | Medium (60-120 lines + property tests) |
| Priority | High (helps on real data with many duplicates) |

#### Q7. t-digest mode (tail-specialized approximation)

| Item | Content |
|---|---|
| Target | New functions `qdigest_new(delta)`, `qdigest_add`, `qdigest_merge`, `qdigest_query` (inside `quantile_sketch.rs`). Existing `qsketch_*` unchanged |
| Classification | Approximate (no worst-case guarantee) |
| How | Keep `Centroid { mean: f64, weight: u64 }` in ascending mean order. Sort buffer b ≈ 10δ and merge neighbors with `q_limit = k^{-1}(k(q) + 1)` (k defaults to k3, k1/k2 selectable). Query by linear interpolation between centroids (median assumption). δ is 100-500 |
| Expected speedup | add **estimated 1.5-3x** (append + rare sort), query **estimated 3-10x** (binary search), memory ≈ δ×16 B. Tail accuracy at the same memory **estimated 3-10x better** (empirical) |
| Basis of estimate | The cluster count is capped by δ. In the tails, clusters split down to one sample each. k3 is proportional to min(q,1−q) |
| Effect on accuracy | Targets relative error but with **no guarantee**. Keep GK as the default and let the user choose |
| Risk | Dependence on merge order (non-determinism), no guarantee, an additional BLOB format, implementation size |
| Implementation cost | High (250-400 lines + per-distribution error tests) |
| Priority | Low-medium (limited to uses where the tails matter) |

### 4.3 Why Count-Min Sketch is not applied

CMS is a structure that estimates "element frequency", and there is no natural input for it on either file's current SQL surface (bitmap set operations, quantile summaries). Forcing it in would lead to one of the following:

- Using CMS-estimated frequencies for GK's duplicate aggregation (Q6) → the estimation error could break the εn guarantee (unacceptable).
- Replacing a bitmap's popcount with CMS → popcount is exact and O(words), so approximating it is meaningless.

If **a different aggregate** such as `topk_approx(x, k)` or `freq_sketch(x, eps, delta)` is added in the future, this section's techniques (`w = ⌈e/ε⌉`, `d = ⌈ln(1/δ)⌉`, conservative update, additive merge) can be used as-is. This design records the decision "not applied" itself as a deliverable.

---

## 5. Priorities and roadmap

| Phase | Proposals | Reason |
|---|---|---|
| Phase 1 (exact, low risk) | **Q1, B4, B5, Q4, B2** | Existing tests serve as an oracle, and the expected speedups are large |
| Phase 2 (structure, format) | **Q6, Q2, B3, Q3, Q5, B1 stage 1** | Involves format changes, caching, and merging |
| Phase 3 (approximate, extension) | **B6, B1 stages 2-3, Q7** | Requires organizing assumptions and guarantees |

Expected combined results (estimate):

| Case | Combination | M estimate |
|---|---|---|
| AND/OR/rank of sparse bitmaps | B1 + B4 + B5 + B2 | 10-50x (sparse) |
| popcount/boolean ops on dense bitmaps | B5 + B4 | 1.5-3x |
| Repeated rank/select | B2 + B3 | 1.3-2x |
| Cardinality estimation (high occupancy) | B6 | Accuracy only (speed 1x) |
| `qsketch` aggregation (large n) | Q1 + Q6 + Q4 | 5-15x (higher if many duplicates) |
| BLOB round trip | Q2 | 1.5-2x |
| Tail quantiles | Q7 | Accuracy 3-10x (no guarantee) |

---

## 6. Guarantees and API impact

| Proposal | Classification | Guarantee | Impact on existing API |
|---|---|---|---|
| B1 | Exact | Set operations exact | Internals unchanged. New format separated under new functions |
| B2 | Exact | rank/select exactly equal | None |
| B3 | Exact | Cache only | Internal signature change |
| B4 | Exact | Exactly equal | None |
| B5 | Exact | Exactly equal | None |
| B6 | Approximate | HLL's probabilistic error under the uniform-hash assumption | The value of `bitmap_cardinality_estimate` changes (it still means the same thing: a "hint") |
| Q1 | Approximate | GK's εn | The output BLOB may change (same guarantee) |
| Q2 | Exact | Reversible | New format is `QSK2`. `QSK1` is readable |
| Q3 | Exact | Query result identical | None |
| Q4 | Approximate | GK's εn | The output BLOB may change |
| Q5 | Approximate | GK's εn | Aims for identical merge output |
| Q6 | Approximate | GK's εn | The output BLOB may change |
| Q7 | Approximate | None (empirical accuracy) | New function family |

---

## 7. An honest assessment of novelty

Each proposal in this design is a re-implementation or integration of a published algorithm.

- Roaring's containers, t-digest's scale function, GK's invariants, CMS's counters, and HLL's registers are all well known from papers and specifications. We do not claim them as patent candidates.
- The combinations (treating bytes of an existing BLOB as HLL registers, aggregating GK's equal tuples into g, etc.) also likely have similar ideas in prior art. Even with implementation tricks, under the criteria of `10-novelty.md` they remain "weak".
- The value of this design is **to make it possible to choose improvements by making the trade-offs in guarantee, error, and memory explicit, without changing the meaning of existing SQLite functions**. This is evaluated as an engineering result, not as patentability.

---

## 8. Verification plan

1. **Use the existing implementation as an oracle (B1-B5)**: rank/select/popcount/set operations must be bit-exactly equal to the current implementation on random BLOBs (lengths 0, 4, 8, 1 word, 7 words, 8 words, 9 words, 2^n words), positions 0/31/32/end/max, densities 0-100%.
2. **HLL (B6)**: on synthetic bitmaps built from u uniform hashes (u = 10^0..10^6 in log steps), compare the true value, Linear Counting, and HLL, recording relative error and bias. For structured input (ranges), confirm that "it is meaningless" as specified.
3. **GK (Q1, Q4, Q6)**: run the existing `check_rank` on uniform / sorted / reverse / duplicate / center-heavy / outlier distributions, ε ∈ {0.001, 0.01, 0.1, 0.5}, n ≤ 10^6. Compare zero guarantee violations, tuple counts, and determinism (same input → same bytes).
4. **BLOB format (Q2)**: round-trip equality on random sketches. Bit flips, truncation, and length tampering must produce errors (not panics). Backward compatibility with `QSK1`.
5. **Query (Q3)**: on random sketches, the linear scan and the prefix-max version must agree for all p.
6. **Merge (Q5)**: byte-identical to the current `merge` output (or equivalent with the same guarantee). All combinations of empty input, identical input, one side only, and different eps.
7. **t-digest (Q7)**: on uniform / normal / exponential / log-normal / duplicate / sorted, compare with the exact type-7 quantiles. Report the rank error at p ∈ {0.1, 1, 5, 25, 50, 75, 95, 99, 99.9} (empirical, not guaranteed).
8. **Fuzzing**: add `Sketch::from_blob` and `bitmap_arg` to the existing `fuzz/` targets (during implementation).
9. **Benchmarks**: add cases to `tools/bench_deep.py`, `tools/bench_compare.py`, and `tools/profile_sweep.py`, using ABBA with A/A calibration and the median of 5 or more runs. Anything below 1.3x is treated as noise.

---

## 9. Sources

- Lemire, D., Ssi-Yan-Kai, G., Kaser, O. *Consistently faster and smaller compressed bitmaps with Roaring.* Software: Practice and Experience 46(11):1547–1569, 2016. arXiv:1603.06549, DOI 10.1002/spe.2402.
- Lemire, D., Kaser, O., Kurz, N. *Roaring Bitmaps: Implementation of an Optimized Software Library.* Software: Practice and Experience 48(4):529–544, 2018. arXiv:1709.07821.
- RoaringBitmap. *RoaringFormatSpec: specification of the compressed-bitmap Roaring formats.* https://github.com/RoaringBitmap/RoaringFormatSpec (Apache-2.0)
- Dunning, T., Ertl, O. *Computing Extremely Accurate Quantiles Using t-Digests.* arXiv:1902.04023, 2019.
- Dunning, T. *The Size of a t-Digest.* arXiv:1903.09921, 2019.
- Greenwald, M., Khanna, S. *Space-efficient online computation of quantile summaries.* SIGMOD 2001, pp. 58–66. DOI 10.1145/375663.375670.
- Assadi, S. et al. *Generalizing Greenwald–Khanna Streaming Quantile Summaries for Weighted Inputs.* ICDT 2023. arXiv:2303.06288.
- Akinshin, A. *Greenwald–Khanna quantile estimator.* 2021. https://aakinshin.net/posts/greenwald-khanna-quantile-estimator/ (secondary source)
- Cormode, G., Muthukrishnan, S. *An Improved Data Stream Summary: The Count-Min Sketch and its Applications.* Journal of Algorithms 55(1):58–75, 2005 (LATIN 2004 version: https://dsf.berkeley.edu/cs286/papers/countmin-latin2004.pdf).
- Estan, C., Varghese, G. *New directions in traffic measurement and accounting.* SIGCOMM 2002 (the practical origin of conservative update).
- Flajolet, P., Fusy, É., Gandouet, O., Meunier, F. *HyperLogLog: the analysis of a near-optimal cardinality estimation algorithm.* DMTCS Proceedings AH:127–146, 2007. http://algo.inria.fr/flajolet/Publications/FlFuGaMe07.pdf
- Heule, S., Nunkesser, M., Hall, A. *HyperLogLog in Practice: Algorithmic Engineering of a State of the Art Cardinality Estimation Algorithm.* EDBT 2013 (HLL++).
- Whang, K.-Y., Vander-Zanden, B. T., Taylor, H. M. *A linear-time probabilistic counting algorithm for database applications.* ACM TODS 15(2):208–229, 1990 (Linear Counting).
- Jacobson, G. *Space-efficient static trees and graphs.* FOCS 1989 (rank/select).
- Vigna, S. *Broadword implementation of rank/select queries.* WEA 2008 (select bit tricks).
- Khuong, P.-V., Morin, P. *Array layouts for comparison-based searching.* ACM Journal of Experimental Algorithmics 22, 2017. arXiv:1509.05053 (Eytzinger layout).
- Pelkonen, T. et al. *Gorilla: A Fast, Scalable, In-Memory Time Series Database.* PVLDB 8(12), 2015 (XOR delta compression).

---

## Appendix A: Key formulas

**GK**:

```text
rmin_i = Σ_{j≤i} g_j ,  rmax_i = rmin_i + Δ_i
invariants: g_i + Δ_i ≤ 2εn ,  Σ g_i = n
insert (internal): Δ = ⌊2εn⌋ − 1
compress: merge if g_i + g_{i+1} + Δ_{i+1} ≤ 2εn
query: first i with rmin_i + Δ_i > r + εn → v_{i−1}
```

**t-digest**:

```text
k1(q) = δ/(2π)·asin(2q−1)
k2(q) = δ/(4 ln(n/δ)+24)·ln(q/(1−q))
k3(q) = δ/(4 ln(n/δ)+21)·{ ln 2q (q≤1/2) ; −ln 2(1−q) (q>1/2) }
each centroid: k(q_right) − k(q_left) ≤ 1
q_limit = k^{-1}(k(q) + 1)
```

**Count-Min**:

```text
w = ⌈e/ε⌉ ,  d = ⌈ln(1/δ)⌉
f̂(x) = min_j C[j][h_j(x)]
f(x) ≤ f̂(x) ≤ f(x) + εN  (probability 1−δ)
```

**HyperLogLog**:

```text
M[j] = max_i ρ(hash_i) ,  ρ = position of leftmost 1 (1-based)
E = α_m·m² / Σ_j 2^(−M[j]) ,  α_m = 0.7213/(1 + 1.079/m) (m ≥ 128)
σ ≈ 1.04/√m
small range: E ≤ 2.5m and V > 0 → m·ln(m/V)
large range (32 bit): −2^32·ln(1 − E/2^32)
merge: M[j] = max(M_a[j], M_b[j])
```

**Linear Counting** (current `cardinality_estimate`):

```text
m = number of bit slots ,  V = number of zeros
n̂ = −m·ln(V/m)  (saturates at m if V = 0)
```

---

*This document is a design proposal and does not change any code. All numbers are estimates.*
