# Optimization programme -- summary and assignments

Date: 2026-12-19. This directory holds the strategy documents produced by 12
research agents, each focused on one layer. They are designs, not
implementations; the implementation is tracked below.

## The central finding

With a per-call overhead `o`, the end-to-end speedup is `R = (o + k) / (o + k/s)`.
As `s -> infinity`, `R -> (o + k) / o`. So **5x is impossible for any function
whose job `k` is not several times larger than the call overhead `o`**. Measured
overhead estimates ranged from ~0.4us (builtin `upper()` baseline) to ~3us
(Python-loop method) -- the exact value must be measured per harness, never
assumed.

5x is therefore only reachable in three layers:

1. **Bulk / batch processing** -- one call handles N rows (the only layer with a
   mathematical guarantee of 5x+).
2. **SIMD kernels** -- SHA-NI, AVX2 for hashing, base64, distances.
3. **Work where our code dominates** -- ANN build, window aggregates, JSON
   parsing of large documents.

## Documents

| # | Document | Layer |
|---|---|---|
| 01 | `01-sql-boundary.md` | call overhead, zero-copy, batch API |
| 02 | `02-regex.md` | regex engine, DFA, literal prefilter |
| 03 | `03-ann.md` | IVF/HNSW, SIMD distances, adaptive nprobe |
| 04 | `04-hashing.md` | SHA-NI, CRC32 HW, hex/base64 SIMD |
| 05 | `05-text.md` | SWAR, AVX2 classification, Myers |
| 06 | `06-json.md` | SIMD structural scan, zero-copy |
| 07 | `07-aggregates.md` | radix select, 2-heap, fused aggregates |
| 08 | `08-architecture.md` | static dispatch, profiles, PGO |
| 09 | `09-profiling.md` | measurement harness redesign |
| 10 | `10-novelty.md` | honest novelty assessment |
| 11 | `11-multi-language.md` | C/Zig/asm kernels, cc crate |
| 12 | `12-compiler.md` | flags, target-cpu, PGO, BOLT |

## Implementation assignments (this round)

| File | Assignment |
|---|---|
| `src/modules/batch_api.rs` | batch apply/map (bulk layer) |
| `src/modules/crypto.rs` | AVX2 hex/xor/base64 with runtime dispatch |
| `src/modules/sha_ni.rs` | SHA-256 via SHA-NI intrinsics + fallback |
| `src/modules/ann_index.rs` | k-means++/Elkan, f32, lower-bound nprobe |
| `src/modules/jsonf.rs` | AVX2 structural scan, zero-copy |
| `src/modules/vector.rs` | AVX2/FMA distance kernels |
| `src/modules/text.rs` | SWAR ASCII fast paths |
| `src/modules/stats.rs` | radix select, fused aggregates |
| `src/modules/regex_extra.rs` | regex-automata DFA + prefilter |
| `src/modules/string_metrics.rs` | scratch reuse, faster hashing |
| `tools/profile_sweep.py` | measure and rank every function |
| `tools/pgo.ps1` + `docs/PGO.md` | profile-guided optimization |

## Honest novelty note

`10-novelty.md` found **no strong patent-grade novelty**. The only items whose
prior art could not be ruled out are the exact O(1) inverse of the
zero-initialized EWMA and the `xValue` FIFO in `stat_rank`. Earlier claims
(distance-lower-bound nprobe, combined CJK+NFKC tokenizer, weighted edit
distance cutoff) did not match the implementation and are withdrawn.

## Already applied

- Regex cache no longer clones `Regex` (clone resets the lazy-DFA cache pool;
  measured ~70x). `regexp` went from 0.58x to 1.63x vs sqlean on the SQL bench.
- HNSW KNN: the graph was reloaded from the shadow tables on every query
  (~5.37 ms/query). It is now cached in the vtab (`RefCell<Option<Arc<Hnsw>>>`,
  invalidated on every write): **0.164 ms/query** (32.7x), recall 0.999.

## Compiler-level results (measured)

- **PGO is not possible on this host**: `-C profile-generate` needs
  `profiler_builtins`, which the `x86_64-pc-windows-gnu` standard library in
  this toolchain does not ship (`can't find crate for profiler_builtins`).
- **`-C target-cpu=native` gives no measurable gain** on the SQL bench: every
  case came out `noise` in an A/A-calibrated ABBA comparison (runs=7). The hot
  code is already memory/integer bound and uses runtime-dispatched AVX2 where it
  matters, so a native build only helps portability-hostile corner cases.
- Conclusion: compiler flags are exhausted; LTO, codegen-units=1 and strip were
  already set.

## Rigorous head-to-head (bench_rigorous, runs=7, noise band 1.3x)

| case | ours | sqlean | ratio | verdict |
|---|---:|---:|---:|---|
| median (10k rows) | 485 us | 1.32 ms | 2.74x | A faster |
| percentile (10k rows) | 563 us | 1.41 ms | 2.55x | A faster |
| regexp | 3.44 us | 6.06 us | 1.76x | A faster |
| sha256 | 3.35 us | 4.91 us | 1.44x | A faster |
| levenshtein | 3.63 us | 2.73 us | 0.75x | B faster |
| other 13 cases | -- | -- | 0.8-1.07x | noise |

Vector search on uniform-random data (handle registry): 0.064 ms/query vs
sqlite-vec 0.229 ms = 3.58x faster.
