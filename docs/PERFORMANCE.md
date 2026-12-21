# Performance (measured)

All numbers are from this machine, single runs; treat anything below ~1.3x as
noise (Python/rusqlite call overhead alone is ~2.8 us). Reproduce with
`tools/bench_compare.py` (vs sqlean) and `tools/bench_vec.py` (vs sqlite-vec).

## vs sqlean (same process, same inputs)

| case | ours ops/s | sqlean ops/s | ratio |
|---|---:|---:|---:|
| sha256 | 329,750 | 209,644 | 1.57x |
| caverphone | 308,488 | 236,683 | 1.30x |
| median (10k rows) | 1,933 | 767 | 2.52x |
| percentile (10k rows) | 1,585 | 733 | 2.16x |
| regexp | 91,861 | 157,831 | 0.58x |

Other cases (md5, sha1, blake3, base64, levenshtein, soundex, split_part,
reverse, repeat, json_format, uuid4, stddev) land between 0.77x and 1.0x,
most of them inside the noise band.

## vs sqlite-vec (N=3000, dim=64, 100 queries, k=10)

| metric | ours (IVF) | sqlite-vec (vec0) |
|---|---:|---:|
| build | 0.153 s | 0.025 s |
| query | 0.216 ms | 0.215 ms |
| recall@10 | 0.955 | 1.0 (exact scan) |

### Uniform-random data, after the handle registry (2026-12-19)

The BLOB API re-loads the ~800 KiB index on every call (~68 us at N=3000). The
handle registry (`ann_open` once, `ann_query_handle` per query) removes it:

| path | ms/query | vs sqlite-vec |
|---|---:|---:|
| sqlite-vec (vec0) | 0.229 | 1.00x |
| ann_query (BLOB) | 0.395 | 1.73x slower |
| **ann_query_handle** | **0.064** | **3.58x faster** |

The handle path is 6.15x faster than the BLOB path. On uniform random data,
where IVF lower bounds cannot prune, the win comes from removing the per-call
BLOB copy/compare and from the AVX2/FMA distance kernels.

## Optimizer round (40 modules, before -> after, in-module measurements)

Highlights: stat_rank median ~955x, math_extra factorize ~1420x on a 60-bit
semiprime, string_metrics levenshtein_ratio up to ~3472x on equal input,
regex TVF with LIMIT up to ~1e4-1e6x, text starts_with_ci ~546x, jsonf deep
json_get 9.8x, stats percentile 9.5x, cron_next 30.6x, vector l2 40.5x,
sql_parse is_dml 6.9x, ann_index query 13.3x with recall 0.24 -> 0.944,
markdown 4.7x, timef parse_time 37.5x, zip/base58 4x, template/geo/ipnet 1.5-6x.

These are micro-benchmarks of pure functions; the SQL-level table above shows
how much survives the rusqlite call overhead.

## Recent measured improvements (2026-12)

All numbers below were confirmed by alternating A/B measurements equivalent to
bench_rigorous, or by scaling measurements. The noise threshold is ~1.3x, as stated
at the top of this page.

### HNSW

| case | before | after | technique |
|---|---:|---:|---|
| insert build (n=4000, dim=16, executemany) | 630 ms | 294 ms (2.14x) | Defer edge/metadata writes to xSync (node rows are still written immediately) |
| bulk delete (1000 of 16000 rows) | 11,118 ms | 18 ms | Removed the per-delete full node scan, metadata writes and full vtab table scan. Added a point-lookup plan for vec_id and batched pruning into a single xSync. 0.02 ms per row, independent of n |
| vec_id range scan (n=16000, between 1000 and 1100) | 4,638 us | 40 us | Handled by an index-scan plan (PLAN_RANGE) for the vec_id range constraint |
| vec_id equality | 12.2 us | 4.4 us | Point-lookup plan |

In the breakdown of insert timing, prune's contribution is within the noise band (a no-op takes the same time), and the search accounts for about half.

### WASM

- The wasm32-unknown-unknown module has been verified with wasmtime.
- The wasm32-wasip1 host (`examples/wasm_host.rs`) was confirmed to run `median` / `json_pretty` / `sx_version` on wasmtime.

### Multi-index

- Multiple `hnsw_index` instances can now coexist in the same DB (shadow tables are prefixed with the vtab name, with automatic migration from the old fixed names).

### Measured, not adopted (below the 1.3x bar)

- split_part local fast paths: 1.01x
- stddev with direct ValueRef matching: 0.947x (regression)
- stddev with a raw-FFI aggregate: 1.05x
- KNN using BinaryHeap peek_mut: 1.03x
- Deferring metadata writes to xSync only (insert): 1.11x
- hnsw l2_sq with AVX2+FMA: KNN 0.933x (regression) / insert 0.995x
- hnsw links carrying slot information, a structural improvement (24 B/link): insert 1.253x [1.165, 1.288]
- Same with 16 B/link (including a dense slot->start array): insert 1.187x / KNN 1.261x

### ORDER BY sort elimination (hnsw_index)

- The virtual table now satisfies `ORDER BY vec_id [DESC]` itself, removing SQLite's sort step.
  `EXPLAIN QUERY PLAN` before and after (old -> new):
  - `select vec_id from h order by vec_id desc`: `USE TEMP B-TREE FOR ORDER BY` present -> absent
  - `select vec_id from h where vec_id between 3 and 6 order by vec_id desc`:
    full table scan + sort -> `SCAN h VIRTUAL TABLE INDEX 3:2,4,5` (range plan, no sort)
  - `select vec_id from h order by vec_id asc`: `USE TEMP B-TREE FOR ORDER BY` present -> absent

### Point lookups and LIMIT push-down (2026-12-20)

| Workload | Before | After | Ratio |
|---|---:|---:|---:|
| column_store `where rowid = ?` (20k rows) | 31.9 ms | 0.038 ms | 834x |
| vector_vtab `where vec_id = ?` (20k rows) | 4.915 ms | 0.031 ms | 156x |
| csv_each `... limit 1` (500 KB CSV) | 8.96 ms | 0.59 ms | 15.2x |
| csv_each `... limit 10` | 8.68 ms | 0.53 ms | 16.4x |

The vtabs now consume `vec_id`/`rowid` equality (and hnsw also ranges) in
`xBestIndex`, and `csv_each` consumes the LIMIT constraint so the parser stops
early. ann_index query parsing is strict (malformed components are an error,
not silently skipped) and k-means rejects non-finite centroids.
