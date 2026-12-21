# 16. Vector search (vector / vector_deep / ann_index / ann_registry / hnsw_index / vector_vtab)

> **Overview (English summary).** This document surveys public designs for vector search (sqlite-vec's `vec0`, HNSW, Faiss, pgvector) and maps them onto this project's vector modules. It finds that for uniformly random high-dimensional data, distance concentration makes triangle-inequality pruning nearly useless, so a 3x gain must come from constant-factor work in the distance kernel and from parallelism rather than from smarter pruning. It proposes eight improvements (P1-P8), with P1 (multi-vector kernel + threshold gate + cluster-parallel scan) as top priority. Every speedup is an estimate and the recall impact of each proposal is stated.

- Survey date: 2026-12-20
- Targets: `src/modules/vector.rs`, `vector_deep.rs`, `ann_index.rs`, `ann_registry.rs`, `hnsw_index.rs`, `vector_vtab.rs`
- Approach: study public material and write up "how to apply it to our implementation" as a design. No code changes are made.
- Every "expected speedup" is an **estimate**, with the reasoning (number of loads, operations, Amdahl) stated alongside. Actual measurement is left to the verification plan in §6.

---

## 0. Summary

| Priority | Proposal | Main targets | Expected speedup (estimate) | Recall impact | Cost |
|---|---|---|---|---|---|
| **P1** | **Combined plan aiming at 3x on uniform random data** (multi-vector kernel + threshold gate + cluster parallelism) | `ann_index.rs` `scan_vectors_avx2` / `query_entries_adaptive`, the analogous parts of `ann_registry.rs` | **3-6x** (conservatively 3x) | unchanged (exact) | medium |
| P2 | Incremental HNSW updates (keep the graph cache + persist only dirty parts) | `hnsw_index.rs` `HnswTab::{insert,update,delete}`, `load_graph`, `flush` | 3-10x (bulk insert) | unchanged | medium |
| P3 | Flatten the HNSW inner loop (u32 arena + prefetch) | `Hnsw::distance`, `greedy`, `search_layer_visited` | 1.5-2.5x | unchanged | medium |
| P4 | Strengthen HNSW neighbor selection (full Algorithm 4) and make parameters dynamic | `select_neighbours`, `prune`, `insert` | ef 0.6-0.8x at the same recall | **improved** (+2-5pt) | low-medium |
| P5 | IVF with PQ/int8 encoding + exact re-rank (IVFADC+R) | `ann_index.rs` `serialize` / `parse_index` / `query_entries*` | 2-6x (large n) | -0.5 to -2pt | high |
| P6 | vec0-style chunk storage (vector_vtab and HNSW persistence) | `vector_vtab.rs` `filter`, the shadow tables of `hnsw_index.rs` | full scan 2-4x, delete >10x | unchanged | medium-high |
| P7 | Byte-budget registry, content-key sharing, and consolidation of implementations | `ann_registry.rs` `open_index` / `with_index` / the duplicated `kmeans` | 1.2-2x (on reopen) | unchanged | low |
| P8 | BLOB f32 path and kernel fusion for scalar functions | `vector.rs` `pair_args` / `topk`, `vector_deep.rs` `int8_dot` | 1.5-3x (large TEXT workloads) | unchanged | low |

**The P1 conclusion first**: on uniform random data the distances concentrate, so pruning by the triangle inequality barely helps (the k-th distance ≈ the mean distance). Therefore 3x is not obtained by "searching more cleverly" but from the **constant factor of the distance computation and from parallelism**. P1 aims for 3x without sacrificing exactness or recall at all.

---

## 1. Survey of public information

### 1.1 sqlite-vec / `vec0`

**Sources**: sqlite-vec README, `ARCHITECTURE.md`, the official docs at `alexgarcia.xyz/sqlite-vec`, and `sqlite-vec.c`.

**Key design points**

1. **Fixed-size chunking**
   - `vec0` does not store one vector per row directly; it groups rows into chunks of `chunk_size` (default **1024**, settable with `chunk_size=N`, **max 4096**, **must be a multiple of 8**).
   - The shadow tables are roughly:
     - `xyz_chunks(chunk_id, size, validity BLOB, rowids BLOB, partitionNN, ...)`
       - `validity`: a `chunk_size / 8`-byte bitmap (deleted slots are 0)
       - `rowids`: a `chunk_size * 8`-byte rowid array
     - `xyz_rowids(rowid, id, chunk_id, chunk_offset)`: reverse lookup from rowid to slot
     - `xyz_vector_chunksNN(rowid, vector BLOB)`: a per-chunk BLOB for each vector column
     - `xyz_metadatachunksNN(rowid, data BLOB)`: a chunk per metadata column
     - `xyz_auxiliary(rowid, valueNN)`: auxiliary columns
   - The goals are threefold: (a) no single BLOB grows without bound (SQLite's length limit and rewrite cost), (b) deletes only require clearing a bit, (c) during KNN you can read chunks in order and produce `min(k, chunk_size)` candidates per chunk before merging.
2. **Three kinds: metadata / partition key / auxiliary**
   - metadata columns: up to 16. Only `TEXT/INTEGER/FLOAT/BOOLEAN`. Usable as a pre-filter in a KNN `WHERE`. The chunk storage format differs per type: BOOLEAN is a bitmap, TEXT is a fixed-length view (long strings go to another table).
   - partition key: up to 4. Vectors with the same key value are physically co-located. `=` and range constraints restrict the search range. However, it is stated that below "a few hundred vectors per key" over-partitioning makes it slower.
   - auxiliary columns: up to 16. Not usable in `WHERE`, but retrievable with `SELECT` without a JOIN.
3. **Encoding the query plan in `idxStr`**
   - The first character is `FULLSCAN` / `POINT` / `KNN`, and the following 4-character blocks describe the kind of `argv[i]` (MATCH, k, `rowid IN`, partition constraint, metadata constraint, point id). This concentrates the vtab `xBestIndex` / `xFilter` contract into a single string.
4. KNN is basically **a full chunk scan + merge of the top k**. Within the public README, `vec0` does not ship graph-based ANN as standard. The repository contains experimental IVF / DiskANN / rescore C files, but these are not the main line in the public docs.
5. It provides float / int8 / binary vector formats and guides for binary quantization, scalar quantization, and Matryoshka, prioritizing "small, runs anywhere, reasonably fast."

**Implications for us**

- The chunk approach is a direct design guide for `vector_vtab`'s "materialize all rows" and for HNSW's one-BLOB-per-node persistence (→ P6).
- Metadata pre-filtering and partition keys are concepts our `ann_*` does not yet have. If IVF clusters are treated as partitions, they can be reused as cluster-constrained queries.
- The `idxStr` idea is a reference when extending `hnsw_index`'s `best_index` (MATCH only).

### 1.2 HNSW (Malkov & Yashunin, 2016/2018)

**Sources**: the public abstract of arXiv:1603.09320 plus the paper's published algorithm description.

**Key design points**

- **Hierarchize** the proximity graph. Each element's top level is determined by an exponentially decaying distribution (in implementation convention `mL = 1/ln(M)`, `level = floor(-ln(U) * mL)`). Upper layers are sparse "highways"; lower layers are denser.
- Search descends greedily from the top layer and runs an **ef-width beam search** at layer 0. The abstract states this yields logarithmic scaling.
- Parameters:
  - `M`: max links per layer (a memory/accuracy trade-off). Layer 0 is conventionally `M0 = 2M`.
  - `efConstruction`: candidate-list width during construction. Larger means better graph quality and slower construction.
  - `efSearch`: beam width during search. Larger means higher recall and slower search.
- **Neighbor-selection heuristic** (Algorithm 4 in the paper): examine candidates nearest first and keep one only if it is closer to the query than every already-kept neighbor. Plain k-nearest-neighbor selection makes links clump locally and fail to cross cluster boundaries. The abstract says the heuristic helps a lot on "high-recall, clustered data".
- Deletion breaks the graph structure, so Faiss and others do not support it (see below).

**Implications for us**

- `hnsw_index.rs` already has the hierarchy, greedy descent, beam, heuristic (the version without `extendCandidates`), and `prune`. The differences are "reload the whole graph and write it back on every update" and "neighbor references go through `HashMap<i64, Node>`".
- `M0 = 2M` matches ours (`M0 = 2 * M`, same as the hnswlib convention).

### 1.3 Faiss

**Sources**: the Faiss wiki `Faiss-indexes.md` / `Guidelines-to-choose-an-index.md`, and the paper "Billion-scale similarity search with GPUs" (public abstract of arXiv:1702.08734).

**Key design points**

- **Flat**: exact. `4*d` bytes per vector. The baseline for all comparisons.
- **IVF (cell-probe)**: split into `nlist` cells with k-means and store in inverted lists. A query scans only `nprobe` cells. Speedup is proportional to `nprobe/nlist`, but it fails if the true neighbors are not selected. A rule of thumb for `nlist` is `C*sqrt(N)` (C≈4-16, under 1M). Training needs `30*K` to `256*K` samples.
- **PQ (Product Quantization)**: split the d dimensions into M subspaces and quantize each with 8 bits (256 centers). One vector = M bytes. Distances can be computed "in the compressed domain" with a LUT (ADC: asymmetric distance computation).
- **IVFADC**: the coarse quantizer produces residuals, and PQ encodes the residuals. **IVFADC+R** narrows PQ candidates to the top k' and then re-ranks with the original vectors.
- **SQ**: fp16 / 8-bit / 6-bit / 4-bit. **OPQ**: rotate before PQ to make compression easier. **RaBitQ**: 1 bit per dimension + small overhead.
- **HNSW**: `IndexHNSWFlat` etc. M of 4-64 is a rule of thumb. Memory is `d*4 + M*2*4` bytes per vector. No deletion support.
- **GPU k-selection**: hold distances in registers and compare against the threshold in parallel so that heap updates almost never happen. The abstract says this design reached 55% of theoretical peak.

**Implications for us**

- Our IVF is "Flat's inverted lists + a radius lower bound" and has no PQ. For large n, reading the raw vectors dominates, so PQ codes + re-rank (P5) is the same direction as Faiss's mainstream.
- The GPU paper's k-selection applies directly to the CPU: **do not put every distance into the heap; sieve by threshold, and push only survivors**. This is the basis for P1(b).
- `nlist ≈ C*sqrt(N)` is a reason to revisit our `MAX_CLUSTERS=256` cap (for N=1M, Faiss's rule of thumb is 4-16k clusters).

### 1.4 pgvector

**Sources**: pgvector README (v1.0.0 series as of 2026).

**Key design points**

- Types: `vector` (f32, up to 16,000 dims), `halfvec` (fp16), `bit`, `sparsevec`. Distances: L2 `<->`, inner product `<#>` (negative value), cosine `<=>`, L1 `<+>`, Hamming `<~>`, Jaccard `<%>`.
- **HNSW**: `m` default **16**, `ef_construction` default **64**. Search uses `hnsw.ef_search` default **40**, `hnsw.max_scan_tuples` default **20000**, `hnsw.scan_mem_multiplier`. In v1.0, **iterative index scans are enabled by default for HNSW**.
- **IVFFlat**: `lists` starts at `rows/1000` up to 1M rows, and `sqrt(rows)` beyond. `ivfflat.probes` defaults to -1 = `sqrt(lists)` (changed from 1 in v1.0). `probes = lists` makes it exact.
- **Guidance**:
  - First put a B-tree on the filter column; if selectivity is high, exact search wins. Approximate indexes help when "the fraction after filtering is large".
  - For multi-tenancy, use `LIST` partitioning or separate tables (sharing one approximate index causes recall interference).
  - Put distance filters outside the materialized CTE (due to the current behavior of the Postgres executor).
  - **Quantization + re-rank**: shrink the index with `halfvec`, quantize to 1 bit with binary quantization, then re-rank with the original vectors.
  - Not indexable: `NULL` vectors, zero vectors for cosine.
  - Speed up construction with `maintenance_work_mem` and parallel workers. `CREATE INDEX CONCURRENTLY`.
- Limits: HNSW `vector` up to 2,000 dims (halfvec 4,000, bit 64,000, sparse 1,000 non-zero). When dimensions exceed this, work around it with "halfvec / binary / subvector / dimension reduction".

**Implications for us**

- Our `ann_query` (adaptive probing) has a "exact stopping condition" one step beyond pgvector's `probes`. On the other hand, pgvector's **iterative scan** (fetching additional candidates to raise recall) is absent from our HNSW.
- Letting `ef_search` be set from SQL is the same as our `hnsw_ef_search()`. Make `m` / `ef_construction` settable from SQL too (P4).
- pgvector's type split for quantization + re-rank (`vector` vs `halfvec`) can be mapped onto our `vector_deep` f32/int8/binary codecs (P5/P8).

---

## 2. Our implementation and the differences

### 2.1 Current technology map

| Feature | Ours | sqlite-vec | pgvector | Faiss |
|---|---|---|---|---|
| Vector representation | TEXT `a,b,c` → f64 (`vector.rs`). f32/int8/binary codecs (`vector_deep.rs`) | float/int8/bit inside vec0 | vector/halfvec/bit/sparsevec | f32, SQ, PQ, RaBitQ |
| Distance kernels | AVX2+FMA (4 accumulators, 8 lanes) | portable C | per-type C | SIMD/GPU, BLAS |
| Approximate index | IVF BLOB (`ann_index.rs`), HNSW vtab (`hnsw_index.rs`) | mostly full scan (experimental IVF) | IVFFlat, HNSW | Flat/IVF/PQ/IVFADC/HNSW/… |
| Clustering | k-means++ + **Elkan** + empty-cluster reassignment | k-means of the experimental IVF | IVFFlat's k-means | k-means (GPU-capable), HNSW quantizer |
| Search pruning | radius lower bound + **adaptive probing (exact stop)** | none | fixed `probes`, iterative scan | fixed `nprobe` + re-rank |
| Handle management | **process-shared registry** (LRU 64) | none | Postgres indexes | in-process objects |
| Persistence | IVF = a single BLOB, HNSW = shadow tables (one row per edge) | chunks + bitmaps | Postgres WAL | custom serialization |

### 2.2 IVF's k-means++ / Elkan (`ann_index.rs::kmeans`)

- Initialization: pick the first center uniformly with `SplitMix64` (fixed seed `0x9E37…`), then pick subsequent centers with probability proportional to the squared distance to the nearest center. Deterministic.
- Iteration: run Lloyd's algorithm pruned by **Elkan's triangle inequality**. Each point keeps an upper bound `u` and a per-center lower bound `lower`, and when `d(a,j) >= 2u` it skips the distance computation by setting `lower[j] = max(lower[j], d(a,j)/2)`. A 64-cluster bitmask enumerates the centers that could possibly be compared, branch-free.
- Floating-point safety: the upper bound is an estimate after the move, so it is re-anchored by the distance to the assigned center before use (also noted in the comment). Empty clusters are refilled with "the point farthest from the current center", and all lower bounds are invalidated on refill.
- Stop: `MAX_ITER = 10` or centers no longer move.
- Differences:
  - `ann_registry.rs` has a **copy that does not use Elkan**. The comment says "adaptive queries do not depend on clustering differences", but duplicated code is a breeding ground for future inconsistency (→ P7).
  - Faiss / pgvector run k-means as "training" on large samples and grow `nlist` with data size. We have a fixed cap `MAX_CLUSTERS = 256`.
  - Faiss has residual PQ and pgvector has quantization after clustering. We have neither.

### 2.3 Handle registry (`ann_registry.rs`)

- A single process-wide `OnceLock<RwLock<Registry>>`. `Registry { next_handle, tick: AtomicU64, entries: HashMap<i64, RegistryEntry> }`.
- `RegistryEntry { index: Arc<ParsedIndex>, bytes: usize, last_used: AtomicU64 }`. Capacity is an LRU of `MAX_ENTRIES = 64` entries (evicting the smallest tick).
- Handles increase monotonically and are not reused (at saturation the last value is reused). `with_index` does a single hash lookup under the read lock, clones the `Arc`, then releases the lock, so a long query does not block other connections.
- SQL API: `ann_open(text, clusters)`, `ann_open_blob(blob)`, `ann_query_handle(h, q, k)`, `ann_close(h)`, `ann_registry_size()`, `ann_registry_stats()`, `ann_handle_valid(h)`.
- Differences:
  - sqlite-vec / pgvector have no counterpart. Faiss keeps C++ objects in-process, but not as an SQL-visible handle table.
  - Our `MAX_ENTRIES` is a limit on the **number of entries**, so holding 64 indexes with large dimensions and n makes the memory limit meaningless. We already record `bytes` but do not use it for eviction.

### 2.4 HNSW vtab (`hnsw_index.rs`)

- A non-eponymous vtab for `CREATE VIRTUAL TABLE ... USING hnsw_index`. Columns are `vec_id, embedding, dim, distance`. Shadow tables are `hnsw_nodes(vec_id PK, embedding BLOB, level)`, `hnsw_edges(src, level, dst, PK(src,level,dst))`, `hnsw_meta(key, value)`.
- Parameters: `M = 16`, `M0 = 32`, `EF_CONSTRUCTION = 200`, `EF_SEARCH = 64` (overridable with `hnsw_ef_search(n)`, max 4096), `MAX_LEVEL = 32`, and the level is determined by `SplitMix64` of `id`.
- Graph: `NodeMap = HashMap<i64, Node, IdHasher>`, vectors in a contiguous arena (on delete, free ranges are coalesced and reused), `dirty: HashSet<(i64, usize)>`.
- Search: greedy descent through the upper layers → `ef` beam at layer 0. `visited` is `clear()`ed per layer to reuse capacity. Neighbor selection uses Algorithm 4's heuristic (without `extendCandidates`). On insert, `add_link` for each neighbor → `prune` if over the limit.
- Reads: the vtab instance keeps `graph_cache: RefCell<Option<Arc<Hnsw>>>` reused across queries. **On every write it does `invalidate_graph` → `load_graph` (read all shadow tables) → `flush` (DELETE + INSERT OR IGNORE per dirty level)**.
- Differences:
  - pgvector's HNSW is a native Postgres index with defaults `m=16 / ef_construction=64 / ef_search=40`. Ours is quality-leaning with `ef_construction=200` and wider with `ef_search=64`.
  - Faiss's HNSW has no deletion support. We have `remove`, but each delete scans all nodes' adjacency.
  - Our vtab treats "shadow tables as truth, memory as cache". pgvector treats "the index file as truth, persisted via WAL".

### 2.5 Vector vtab and scalar functions

- `vector_vtab.rs`: `vec_index(vec_id, embedding, dim)` + `vec_index_data`. `filter` materializes every row into `Vec<(i64, Option<Vec<u8>>)>`. No MATCH and no KNN.
- `vector.rs`: parse TEXT input into `Vec<f64>` then compute. `vec_dim/norm/normalize/add/sub/scale/dot/cosine/l2/manhattan/topk/topk_l2/quantize`. AVX2+FMA kernels are already used in `scale_and_sum_sq`, `dot`, `cosine`, `l2`, `manhattan`.
- `vector_deep.rs`: f32/int8/binary encode/decode, dot product, L2, Hamming, named metrics, mean, covariance, Pearson. `INT8_BLOCK = 1024`.
- Differences: sqlite-vec completes KNN inside the vec0 vtab. Ours is split into `vec_index` (full scan) and `hnsw_index` (graph), and `vec_index` has no KNN. `vector_deep`'s codecs are good material, but `ann_index` does not use them and holds f32 directly.

---

## 3. Proposals

### P1 (top priority): a combined plan aiming at 3x on uniform random data

**Targets**: `ann_index.rs::scan_vectors_avx2`, `l2_sq_f32_avx2`, `TopK::push`, `query_entries`, `query_entries_adaptive`, and the analogous scan in `ann_registry.rs`.

**Why "constant factor and parallelism" rather than "pruning"**

In uniformly random high dimensions, distances concentrate. For d=768 uniform [0,1], the relative standard deviation of distance is roughly `O(1/√d)` ≈ 2-3%. Even for the k=10 neighbors of n=100k, the k-th distance is only about 0.91-0.93 of the mean distance. Therefore:

- The radius lower bound `d(q,c) - r` is nearly 0, and cluster pruning barely helps.
- Early termination by partial distance also barely helps: the threshold is close to the mean, so `f ≈ threshold / full distance ≈ 0.92`, i.e. it cuts only about 8%.
- Adaptive probing is "exact" but visits nearly all clusters.

So the 3x must come from **the per-vector cost of the distance computation** and from **multiple cores**. The following three steps form one package.

#### P1(a) Multi-vector kernel (sharing query registers)

- Current state: `scan_vectors_avx2` calls `l2_sq_f32_avx2(query, vector)` one vector at a time. The function comment says "process two vectors at once to share query loads", but the code does not do that.
- How: hold the query `_mm256_loadu_ps(query + j)` for each 8-dim block in registers, and for **v vectors (v=2-4)** perform `sub` + `fma` with the same query registers. Accumulators are v × 1 (the sum of each vector's 4 accumulators). Loads per block are `v + 1` (v vectors + 1 query), covering FMA work for v vectors.
- Rationale: currently there are 2 loads per FMA. If the load ports are 2/cycle, then 1 FMA/cycle is load-bound. At v=4 it becomes 1.25 loads/FMA, approaching FMA-bound (2/cycle). Theoretical ceiling 1.6x.
- Expected speedup: **1.6-1.9x** (dim ≥ 128, n ≥ 10k).
- Recall: unchanged. The distance definition and operations are the same (only the summation order changes).
- Risk: register pressure (at v=4, 4 vectors + 4 accumulators + query + temporaries ≈ 13 ymm). More complex remainder handling (when the cluster's vector count is not a multiple of v). Always keep a scalar fallback.
- Cost: medium (about 150 lines + tests).

#### P1(b) Threshold gate (eliminating hsum and heap updates)

- How: once all dimensions' accumulators are ready, first compare the 8 lanes **as f32** against the threshold (the squared current k-th distance, already broadcast). Use `_mm256_cmp_ps` + `movemask` to decide at once "which vectors could be candidates", and hsum + `TopK::push` only the candidates. Early on, when TopK is not full, push every vector.
- Exactness: the candidate condition is `dist² <= worst²`. Equal distances may enter by id tie-break, so keep `<=` and leave the final decision to the existing `TopK::push`. Any dropped vector has `dist² > worst²` confirmed, so it cannot be in the top-k.
- Rationale: for k=10, the expected number of heap pushes after the first few is on the order of `k·ln(n)`, and relative to the distance computation the hsum (a dependency chain of about 8-12 cycles per vector) and the push branch are not negligible. Comparing 8 at once nearly eliminates the hsum.
- Expected speedup: **1.1-1.3x** (combined with P1(a)).
- Recall: unchanged.
- Risk: the threshold must be read inside the loop (one load of the TopK head, one branch). While the heap is small the gate simply does not fire. Do not drop the equality case in the f32 comparison.
- Cost: low (about 80 lines).

#### P1(c) Cluster-parallel scan

- How: when the estimated number of vectors to scan (the length of `cluster_range`) for the "next cluster to scan" sequence from `ProbeOrder` in `query_entries_adaptive` exceeds a threshold (e.g. 32k), distribute across 2-4 threads. Each thread keeps an independent `TopK`, and the final merge is deterministic by the total order of `(distance, id)`. `ParsedIndex` is immutable and `Sync` (`Arc`), so SQLite connections are never touched.
- Exactness: each cluster is scanned exactly once and the merge uses a total order, so the top-k set is the same as the single-threaded version.
- Rationale: on uniform random data, adaptive stopping scans nearly all clusters, so parallel efficiency is high. 4 cores gives a theoretical 4x, realistically 3.2x (80%).
- Expected speedup: **3-3.8x** (4 cores), **1.8-1.9x** even with 2 cores.
- Recall: unchanged.
- Risk: thread-startup overhead (a regression for small n → fall back by threshold). Over-parallelism from concurrent queries on multiple connections (cap the thread count per process). Using `std::thread::scope` makes lifetimes safe. SQLite permits other threads inside a scalar function, but guard the invariant "never touch a connection or statement" with comments and types.
- Cost: medium (about 120 lines + merge tests).

**Combined estimate**: `1.7 × 1.2 × 3.2 ≈ 6.5x`. Conservatively `1.6 × 1.1 × 1.8 ≈ 3.2x` (2 cores). **The 3x goal is reachable even on 2 cores.** P1(a)(b) alone is just under 2x, so an improvement remains even under tight hardware constraints.

**Verification**: on uniform random data (d=128/768/1536, n=10k/100k/1M, k=1/10/100), check 1) `ann_recall` is 1.0, 2) the result string (including id order) is identical to the old implementation, 3) wall time and scaling with thread count. Benchmark through SQL (`ann_build` → `ann_query`), with a `#[cfg(test)]` timer for inner-function benchmarks.

---

### P2: Incremental HNSW updates

**Targets**: `hnsw_index.rs::HnswTab::{insert, update, delete}`, `load_graph`, `flush`, `graph_cache`, `invalidate_graph`.

**How it works**: currently every write does `invalidate_graph()` → `load_graph()` (SQL read of all nodes and edges) → `flush()` (delete and re-insert all dirty levels). Replace this with:

1. On write, keep the `Arc<Hnsw>` in `graph_cache` and apply the insert/delete via `Arc::make_mut` (in place when there are no other readers).
2. Restrict `flush` to "one row per new node" and "DELETE + INSERT only the changed levels" (the same as now, but without rebuilding the whole graph).
3. Detect external changes: keep the shadow-table generation in `hnsw_meta`, or compare SQLite's `data_version` with our vtab's last write time. Discard `graph_cache` on transaction rollback.

**Expected speedup**: since the O(n) load per insert disappears, **3-10x** at n=10k and more at n=100k. Bulk insert (in a single transaction) benefits especially.

**Effect on recall**: none (the same insert order yields the same graph. The random level is determined by id, so it is reproducible).

**Risk**: cache consistency across multiple vtab instances and connections. Inconsistency on rollback. `Arc::make_mut` copying would backfire. Introduce it first with a single connection and explicit transactions, and lean on the safe side with generation counters.

**Cost**: medium (about 200 lines).

---

### P3: Flattening the HNSW inner loop

**Targets**: `Hnsw::distance`, `Hnsw::greedy`, `Hnsw::search_layer_visited`, `NodeMap`, `Hnsw::remove`.

**How it works**:

- Split `HashMap<i64, Node, IdHasher>` into `Vec<Node>` + `HashMap<i64, u32>` (id → index). Adjacency lists are `Vec<u32>` (node indices). `distance` becomes one hash lookup + array access.
- Prefetch neighboring vectors with `_mm_prefetch` (compute the next candidate's `vector_start` and prefetch it).
- Make `visited` a u32 bitset (node indices are contiguous) or a SwissTable-style open addressing structure. It is currently `HashSet<i64, IdHasher>` with a hash and pointer chasing each time.
- On delete, move the last node into the gap and update its index (O(1) amortized), while persisting the same i64 ids.

**Expected speedup**: **1.5-2.5x** (both query and construction). Rationale: the inner loop is "walk the adjacency list + compute the distance to each neighbor", and currently each neighbor involves a hash lookup. Arrayizing reduces cache misses and hashing.

**Effect on recall**: none (the search order can stay identical if the heap tie-break remains `(dist, id)`).

**Risk**: consistency of index compaction with `entry` / `dirty`. Id conversion for persistence.

**Cost**: medium (about 200 lines).

---

### P4: Strengthening HNSW neighbor selection and making parameters dynamic

**Targets**: `select_neighbours`, `prune`, `insert`, `level_for`, `register`.

**How it works**:

1. Implement the full Algorithm 4 from the paper:
   - `extendCandidates`: add the candidates' neighbors to the candidate set (improves graph connectivity).
   - `keepPrunedConnections`: if the heuristic dropped candidates but `M` is not filled, bring them back in distance order (prevents isolation).
2. Make `M` and `efConstruction` configurable via vtab arguments (`USING hnsw_index(m=32, ef_construction=400)`) and `hnsw_m(n)` / `hnsw_ef_construction(n)`.
3. Determine levels from an exponential distribution with `mL = 1/ln(M)` (currently it hashes the id; the distribution shape is the same but is not consistent with M).

**Expected speedup**: for the same recall, `ef_search` can shrink to 0.6-0.8x; alternatively at the same ef, **recall@10 +2-5pt**. Construction time 1.2-2x.

**Effect on recall**: improved.

**Risk**: `extendCandidates` increases memory and time from candidate expansion. `keepPrunedConnections` may add links and slow queries slightly. Making parameters variable makes reproducible tests harder, so keep the defaults as they are.

**Cost**: low-medium (about 120 lines).

---

### P5: IVF with PQ/int8 encoding + exact re-rank (IVFADC+R)

**Targets**: `ann_index.rs::Entry`, `serialize`, `parse_index`, `build`, `query_entries`, `query_entries_adaptive`, `ann_stats`.

**How it works**:

- Store a PQ code (M subspaces × 8 bits) in each entry as a separate section from the f32 vector. M divides dim (e.g. dim=768 with M=96 gives 8 dims per subspace and a 96-byte code).
- Train the codebook with k-means per cluster or globally at index-build time (deterministic seed).
- At query time, build a per-subspace LUT (`M × 256`) and compute code distances with ADC. Keep the top `k' = k × rerank_factor` (default 4).
- Finally re-rank exactly with the f32 vectors. Bump `VERSION` to 2 and keep reading the old format.
- The int8 variant is "scalar quantization + re-rank", simpler than PQ but with a quarter of the compression ratio.

**Expected speedup**: **2-6x** for large n (where vectors no longer fit in cache and memory bandwidth binds). For small n the LUT construction and re-rank overhead may drop below 1x, so use the PQ path only when `n × dim` is above a threshold.

**Effect on recall**: even with re-ranking, PQ misses cost **-0.5 to -2pt**. Raising `k'` improves it but trades against speed. Always measure with `ann_recall`.

**Risk**: codebook training time and determinism, index size growth (codes + codebook), tuning `k'`, format backward compatibility.

**Cost**: high (about 400-600 lines + benchmarks).

---

### P6: vec0-style chunk storage (vector_vtab and HNSW persistence)

**Targets**: `vector_vtab.rs::VecIndexCursor::filter` and the shadow schema, `hnsw_index.rs`'s `hnsw_nodes` / `hnsw_edges`.

**How it works**:

- Replace `vec_index_data` with `vec_chunks(chunk_id, size, validity BLOB, rowids BLOB)` + `vec_vector_chunks(chunk_id, vectors BLOB)`. `chunk_size` defaults to 1024 (a multiple of 8).
- Insert into an empty slot (a 0 bit in validity); delete by clearing a bit only. Keep rowids in the `rowids` array.
- The cursor streams per chunk, abandoning materialization into a `Vec` of all rows.
- For HNSW, change `hnsw_edges` to `(src, level) → adjacency BLOB`, abandoning one edge per row.

**Expected speedup**: full scan **2-4x**, delete **>10x**, memory usage **5-10x less**. Rationale: currently per-row BLOBs and `Option<Vec<u8>>` allocations dominate; chunking turns this into large sequential reads.

**Effect on recall**: none (storage format only).

**Risk**: migrating existing databases, a more complex `xUpdate` (finding empty slots), validity consistency, visibility within transactions.

**Cost**: medium-high (about 300-500 lines).

---

### P7: Byte-budget registry, content-key sharing, and consolidation of implementations

**Targets**: `ann_registry.rs::{open_index, with_index, MAX_ENTRIES}`, `RegistryEntry`, `kmeans` (duplicated implementation).

**How it works**:

1. Change the `MAX_ENTRIES = 64` count limit into a **byte budget** (default 256MiB, set with `ann_registry_budget(bytes)`) LRU. `RegistryEntry::bytes` is already recorded.
2. When `ann_open_blob(blob)` opens a BLOB with identical content, share the existing handle via a content hash (xxhash + length + equality check) and manage lifetime with reference counting.
3. Move the duplicated code between `ann_index.rs` and `ann_registry.rs` (`ParsedIndex`, `kmeans`, `TopK`, `ProbeOrder` …) into a shared module and use Elkan in both. At minimum, end the "only one side gets fixed" state.

**Expected speedup**: reopen of the same index **1.2-2x**, improved effectiveness of the memory limit. The maintainability benefit exceeds the performance benefit.

**Effect on recall**: none (adaptive queries are exact. Even if clustering changes with Elkan, the result is the same).

**Risk**: handle lifetime and reference counting, hash collisions (ruled out by content comparison), other references when a shared handle is `ann_close`d.

**Cost**: low (about 150 lines).

---

### P8: BLOB f32 path and kernel fusion for scalar functions

**Targets**: `vector.rs::{pair_args, dot, cosine, l2, topk, topk_l2}`, `vector_deep.rs::{f32_dot, int8_dot, binary_hamming}`.

**How it works**:

1. Add functions that read f32 BLOBs directly, such as `vec_f32_dot/blob`, `vec_f32_l2`, `vec_f32_cosine`, avoiding TEXT → `Vec<f64>` parsing and allocation. Share `vector_deep`'s `f32_dot` with `vector.rs`'s kernels.
2. `vec_topk(query, candidates, k)`: parse the candidate string once and early-terminate with the heap threshold. Eliminates re-parsing when there are many candidates.
3. Fuse `vec_normalize` + `vec_dot` into `vec_cosine` (do not build a normalized vector every time).
4. Unroll `int8_dot` into 4 lanes for inputs exceeding `INT8_BLOCK = 1024`, with scalar handling of the remainder.

**Expected speedup**: **1.5-3x** (workloads that parse large TEXT vectors repeatedly). 2-4x with BLOB input.

**Effect on recall**: none (the final computation stays f64, only rounding differs).

**Risk**: API-addition compatibility, and the possibility that the least-significant-bit difference between f32 and f64 breaks strict test comparisons.

**Cost**: low (about 150 lines).

---

## 4. Implementation order

1. **P1** (top priority, doubles as the measurement infrastructure): fix the benchmark first, then stack (a) → (b) → (c). At each step confirm `ann_recall = 1.0` and identical results.
2. **P7**: tidy the registry and build the foundation on which P1's changes can be consolidated in one place.
3. **P3 → P4 → P2**: HNSW inner loop → quality → persistence, in that order. P2 pairs well with P3's indexing.
4. **P6**: shadow-schema migration. Doing it after P2 lets the write path be designed once.
5. **P8**: independent. Anytime.
6. **P5**: last. After format v2 and the benchmarks are stable.

## 5. Parameter comparison table

| Parameter | Ours | pgvector | Faiss / HNSW paper | sqlite-vec |
|---|---|---|---|---|
| HNSW M | 16 (fixed) | 16 (default) | 4-64 rule of thumb, paper uses a few to a few dozen | — |
| HNSW M0 | 32 | 2M | 2M (hnswlib convention) | — |
| efConstruction | 200 (fixed) | 64 (default) | larger = higher quality | — |
| efSearch | 64 (`hnsw_ef_search`) | 40 (`hnsw.ef_search`) | `efSearch` | — |
| IVF cluster count | max 256 | `lists` (`rows/1000` or `sqrt(rows)`) | `4√N`-`16√N` | experimental |
| Probe count | adaptive (exact stop) | `sqrt(lists)` (default) | fixed `nprobe` | — |
| chunk size | none (one vector per row) | none (Postgres pages) | none | 1024 (max 4096, multiple of 8) |
| Registry capacity | 64 entries | none | none | none |

## 6. Verification plan

- **Correctness**: in addition to existing unit tests, compare "identical output to the old implementation" for each P1 on uniform random data, clustered data, duplicate vectors, k > n, and an empty index. Include id tie-breaking in distance equality.
- **Performance**: build indexes with `ann_build` at d=128/768/1536, n=10k/100k/1M, and run `ann_query` 1,000 times. Record the median and p95. Check scaling at 1/2/4 threads. Measure after warm-up.
- **Recall**: `ann_recall(index, queries, k)` must be 1.0 (exact). Only P5 has a pass line of 0.98 or above.
- **Memory**: compare `ann_registry_stats()`'s bytes and the process RSS before and after P6.
- **Regression**: the whole `cargo test` + `cargo clippy`. Ensure the same results on the scalar path when AVX2 is disabled.

## 7. Sources

- sqlite-vec README / repository: https://github.com/asg017/sqlite-vec
- sqlite-vec `ARCHITECTURE.md`: https://github.com/asg017/sqlite-vec/blob/main/ARCHITECTURE.md
- sqlite-vec official docs (vec0 / metadata / partition key / auxiliary): https://alexgarcia.xyz/sqlite-vec/features/vec0.html
- sqlite-vec source (`chunk_size` default 1024, max 4096, multiple of 8): https://github.com/asg017/sqlite-vec/blob/main/sqlite-vec.c
- Malkov, Yashunin. "Efficient and robust approximate nearest neighbor search using Hierarchical Navigable Small World graphs." arXiv:1603.09320. https://arxiv.org/abs/1603.09320
- Faiss wiki "Faiss indexes": https://github.com/facebookresearch/faiss/wiki/Faiss-indexes
- Faiss wiki "Guidelines to choose an index": https://github.com/facebookresearch/faiss/wiki/Guidelines-to-choose-an-index
- Johnson, Douze, Jégou. "Billion-scale similarity search with GPUs." arXiv:1702.08734. https://arxiv.org/abs/1702.08734
- pgvector README: https://github.com/pgvector/pgvector
- pgvector docs (HNSW / IVFFlat / filtering / quantization): within the README above
- Elkan, C. "Using the Triangle Inequality to Accelerate k-Means." ICML 2003. (Also cited in the pgvector README acknowledgments)
- Arthur, D., Vassilvitskii, S. "k-means++: The Advantages of Careful Seeding." SODA 2007. (Same as above)
