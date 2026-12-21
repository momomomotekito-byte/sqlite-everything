# Novel Techniques in sqlite-everything

> **Disclaimer**: This is not legal advice. Patentability depends on jurisdiction,
> examination guidelines and claim drafting; a patent attorney must make the final
> call. This document is an engineer's honest audit of the code: "is there anything
> here that might be new, and what prior art would I expect to find?" It is not a
> patent search. No J-PlatPat, Google Patents, USPTO or DPMA search was performed.

## 1. Scope and method

- **Read in full** for this document:
  - `src/modules/window_functions.rs` (719 lines)
  - `src/modules/stat_rank.rs` (implementation part, 1-1439 of 2099)
  - `src/modules/ann_index.rs` (implementation part, 1-1345 of 1532)
  - `src/modules/fts5_tokenizer.rs` (560)
  - `src/modules/spellfix.rs` (1134)
  - `src/modules/sql_parse.rs` (1246)
  - `src/modules/decimal_type.rs` (949)
  - `src/modules/uint64.rs` (309), `compress.rs` (264), `csv_vtab.rs` (188),
    `csv_file_vtab.rs` (513)
- **Requested but absent**: `quantile_sketch.rs` and `bitmap_index.rs` do not exist in
  this repository. Nothing about them is claimed here.
- **Not read for this document**: `zip_write.rs`, `column_store.rs`, `vector_vtab.rs`,
  `stats_hist.rs`, `fts5_nfkc.rs` and the rest of `src/modules`. Ideas that live only
  there are out of scope; where a topic (for example ZIP splice editing) was not
  verified, it is marked as out of scope rather than guessed.
- Prior art is named from general knowledge only. Where I am not sure that a
  reference is the right one, the entry says **unconfirmed**.

Line numbers refer to the source at the time of writing.

## 2. Rating scale

| Rating | Meaning |
|---|---|
| **strong** | Clear distance from the prior art I can name, a concrete technical effect, and enough substance to support a claim. |
| **weak** | Known components combined, an engineering refinement, or something obvious to a practitioner once the problem is stated. |
| **unknown** | I cannot name prior art with confidence; novelty is neither confirmed nor denied (usually because the field was not searched). |

The rating is about *patentability*, not about code quality. A `weak` rating does not
mean the code is bad; it means I would not expect a patent to survive examination.

## 3. Summary

| # | Technique | Main evidence | Rating |
|---|---|---|---|
| 1 | Zero-initialized EWMA with exact O(1) inverse, latched alpha and pending protocol | window_functions.rs:288-429 | **unknown** |
| 2 | Stepped FIFO to recover the current row in an argument-less `xValue` | stat_rank.rs:897-999 | weak |
| 3 | Hybrid multiset: sorted buffer promoted one-way to an arena treap | stat_rank.rs:651-739 | weak |
| 4 | Multiplicity-counted order-statistic treap with dual subtree aggregates (`total`, `size`) | stat_rank.rs:133-257, 570-648 | weak |
| 5 | Deterministic treap priorities derived from the key (splitmix64 finalizer) | stat_rank.rs:121-131 | weak |
| 6 | Iterative merge-based treap deletion with a reused scratch stack | stat_rank.rs:446-538 | weak |
| 7 | Round-robin `NTILE` for streaming aggregates | stat_rank.rs:1192-1246 | weak |
| 8 | Radius-inflated lower-bound best-first IVF probing with provable early stop | ann_index.rs:1167-1200, 452-470 | weak |
| 9 | Deterministic k-means: fixed-seed k-means++, Elkan pruning with a 64-bit candidate mask, farthest-point reseed | ann_index.rs:606-933 | weak |
| 10 | Byte-content-keyed thread-local LRU for parsed index BLOBs | ann_index.rs:488-576 | weak |
| 11 | CJK bigram FTS5 tokenizer with unigram fallback and byte offsets | fts5_tokenizer.rs:280-379 | weak |
| 12 | Weighted Levenshtein with negative-cost-aware trimming and direction-swapped cost roles | spellfix.rs:52-83, 594-652 | weak |
| 13 | Bounded Levenshtein DP with length lower-bound prefilter and bounded max-heap top-k | spellfix.rs:96-149, 654-710 | weak |
| 14 | Borrowing-slice SQL tokenizer with depth-aware clause heuristics | sql_parse.rs:355-802 | weak |
| 15 | Fixed-point decimal: 19-digit chunk parsing, exact scale alignment, rescale-free comparison | decimal_type.rs:148-621 | weak |
| 16 | Typed unsigned 64-bit arithmetic over an 8-byte big-endian BLOB with polymorphic argument coercion | uint64.rs:1-141 | weak |
| 17 | Header-derived dynamic CSV schema with Arc-shared rows and case-insensitive de-duplication | csv_file_vtab.rs:58-295 | weak |

**No technique in this codebase earns a `strong` rating in my judgment.** That is not
a claim that nothing is original; it means that every idea I examined either has
identifiable prior art or lives in a field I did not search.

## 4. Individual assessments

### 1. Zero-initialized EWMA with exact O(1) inverse

**What is new.** When an EWMA is exposed as a SQLite window aggregate, the recurrence
`s_0 = 0`, `s_i = a*x_i + (1-a)*s_{i-1}` has a special property: the oldest value
carries weight `a*(1-a)^(n-1)`, so leaving the window is one exact subtraction
(`s -= a*(1-a)^(n-1)*x_oldest; n -= 1`). Seeding with the first observation instead
would make the value history-dependent and the inverse inexact. The code states this
as a design proposition, latches `alpha` from the first usable row (clamped to 0..=1),
and counts leading rows stepped before alpha was known in a `pending` counter so that
`xInverse` can consume them without guessing.

**Prior art.** EWMA is Roberts (1959), *Control Chart Tests Based on Geometric Moving
Averages*; sliding-window EWMA is standard in statistical process control and stream
processing. The inverse itself follows from linearity of the recurrence. A concrete
SQLite `xInverse` implementation with the latch/pending protocol was not found, but the
SPC literature was **not searched**.

**Implementation evidence.** window_functions.rs:288-314 (derivation and design
rationale), 315-321 (`EwmaState`), 323-334 (`latch`), 352-375 (`remove`, weight at
369-372), 393-405 (`step`), 417-429 (`inverse`).

**Rating: unknown.** The framing is the most original in the repo, but the mathematics
is elementary and SPC prior art is likely; without a search the question stays open.

### 2. Stepped FIFO for an argument-less `xValue`

**What is new.** SQLite's `xValue` receives no argument context for the current row.
With a `FOLLOWING` frame boundary, later rows may already have been stepped when the
current row is returned. The code queues every stepped value in a FIFO, tracks the
output cursor (`out`) and queue front (`base`), and recovers the current row's value by
index difference; NULL is stored as the NaN sentinel so the queue is 8 bytes per row.
`last` covers the case where the current row has not been stepped yet.

**Prior art.** A queue is a queue. The problem is specific to SQLite's window-extension
API. I could not name an equivalent extension implementation; OSS window-function
extensions were **not searched**.

**Implementation evidence.** stat_rank.rs:897-916 (why the FIFO is needed), 929-970
(`push`/`next`, amortized O(1) pops at 956-968), 993-999 (`current`).

**Rating: weak.** Plausibly novel in this exact API context, but narrow and arguably
obvious once the API constraint is understood.

### 3. Hybrid multiset: sorted buffer promoted one-way to an arena treap

**What is new.** Small frames live in a sorted `Vec<(key, count)>` (good cache
behaviour, short memmoves); past `SMALL_MAX = 256` the contents are migrated into a
treap. Promotion is one-way, so a frame oscillating around the threshold cannot
thrash. The same accumulator then serves `running_range`, `running_median`,
`running_percentile` and `running_iqr` with `xInverse` support.

**Prior art.** Adaptive hybrid containers are a standard engineering pattern
(e.g. B-trees that switch representations, small-vector optimisation). Sliding-window
medians via two heaps or Fenwick trees are textbook.

**Implementation evidence.** stat_rank.rs:651-712 (`SMALL_MAX`, promotion in
`Counts::push` at 699-710), 684-739 (`push`/`remove`), 757-813 (queries dispatch to
buffer or tree).

**Rating: weak.** The migration is an engineering refinement, not a new structure.

### 4. Multiplicity-counted order-statistic treap with dual subtree aggregates

**What is new.** Each node is one distinct key with `count` copies, `total` (values in
the subtree) and `size` (distinct keys in the subtree). This lets a single
`xInverse` drop exactly one copy of a duplicate value, and gives `kth`, `count_less`,
`count_le` and `distinct_less` in O(log n) expected time. `-0.0` is normalised to
`0.0` so equal values share a key.

**Prior art.** Order-statistic trees are CLRS material; Fenwick trees for rank
statistics are competitive-programming standard; window medians via two heaps are
classic. The combination of multiplicity plus two aggregates is a normal augmenting
pattern.

**Implementation evidence.** stat_rank.rs:133-163 (`Node`, `Tree`), 242-257 (`pull`),
259-369 (rotations maintaining both aggregates), 570-648 (queries).

**Rating: weak.** Known structure, known augmentation technique.

### 5. Deterministic treap priorities derived from the key

**What is new.** `priority(key) = splitmix64(key)` gives every key a reproducible
priority without a random source or per-node seed, and equal values always produce
the same tree shape.

**Prior art.** Treaps: Aragon & Seidel (1989), *Randomized Search Trees*. splitmix64:
Steele, Lea & Flood (2014). Hashing a key into a priority is common in persistent maps.

**Implementation evidence.** stat_rank.rs:121-131, 143, 221-240.

**Rating: weak.** A known trick applied in a known place.

### 6. Iterative merge-based treap deletion with a reused scratch stack

**What is new.** Deleting a key merges its two children (standard treap merge) but
with an explicit stack stored on the tree and reused across calls, so deletion is
recursive-free and allocation-free after warm-up; the merged subtree is spliced into
the parent and aggregates are fixed on the path upward.

**Prior art.** Treap merge/split is classical; explicit-stack conversion of recursion
is a common Rust technique.

**Implementation evidence.** stat_rank.rs:446-477 (`merge`), 479-538 (`remove_key`),
160-162 (the `scratch` field).

**Rating: weak.** Implementation craft, not a new method.

### 7. Round-robin `NTILE` for streaming aggregates

**What is new.** SQL `NTILE` needs the final partition size; a streaming aggregate does
not have it. The code assigns by 1-based position modulo bucket count, so every bucket
receives the same count (±1) and a row's assignment never changes because of later
rows. Bucket count is latched from the first usable value and `xInverse` is a no-op.

**Prior art.** `NTILE` is SQL:2003. Modulo assignment is trivial.

**Implementation evidence.** stat_rank.rs:1192-1206 (state and `bucket`), 1216-1229
(latch), 1241-1245 (inverse rationale).

**Rating: weak.** Different semantics from the standard, but the mechanism is
elementary.

### 8. Radius-inflated lower-bound best-first IVF probing with provable early stop

**What is new.** Each cluster gets a radius (largest member distance from its
centroid, inflated by `max*(1+1e-6)+1e-6` so f32 rounding cannot break the bound).
Queries visit clusters in increasing order of `max(0, d(q,c) - radius)` and stop as
soon as the k-th distance is below the next lower bound, so the result equals a full
scan while touching as few clusters as possible. `ann_query_n` keeps the same skip
test for an explicit probe count; `nprobe >= clusters` bypasses centroid ranking.

**Prior art.** IVF: SIFT-based work including Jégou et al. (2011), *Product
Quantization for Nearest Neighbor Search*. Triangle-inequality pruning: Elkan (2003).
Lower-bound ordered traversal with early termination is standard branch-and-bound and
appears in vector-search libraries. The exact combination here was not searched.

**Implementation evidence.** ann_index.rs:452-470 (radius computation), 1167-1200
(`query_entries_adaptive` and `probe_order`), 1130-1165 (`query_entries`),
1106-1115 (`default_probe` for recall measurement).

**Rating: weak.** Best-first search with a valid lower bound is the obvious thing to
do once radii exist; the contribution is careful correctness, not a new principle.

### 9. Deterministic k-means with Elkan pruning and a 64-bit candidate mask

**What is new.** k-means++ seeding from a fixed splitmix64 seed, Lloyd iterations with
Elkan bounds where candidates whose lower bound is not below the current upper bound
are skipped through a 64-bit word mask (`mask.trailing_zeros()`), an upper bound
re-anchored on the current centroid each iteration, empty clusters reseeded from the
farthest point, and single-member clusters protected from being emptied. Same input,
same index bytes, on every platform.

**Prior art.** k-means++: Arthur & Vassilvitskii (2007). Elkan: (2003). Bitmask
iteration over candidates is a standard micro-optimisation. Deterministic seeding is
common in reproducible builds and tests.

**Implementation evidence.** ann_index.rs:606-629 (PRNG), 661-699 (seeding), 718-883
(Elkan loop, mask at 770-807), 885-933 (reseed).

**Rating: weak.** Assembled from known parts.

### 10. Byte-content-keyed thread-local LRU for parsed index BLOBs

**What is new.** Rather than hashing a serialized index, the cache compares the full
BLOB bytes with `memcmp` (rationale: for hundreds of KiB a hash costs as much as
parsing, and comparison cannot collide), capped at 4 entries and 64 MiB per thread,
returning `Arc<ParsedIndex>`.

**Prior art.** Content-addressed caches and LRUs are everywhere; the memcmp-vs-hash
trade-off is a well-known consideration.

**Implementation evidence.** ann_index.rs:488-547 (`IndexCache`), 549-576
(`thread_local!`, `parse_cached`), 73-86 (constants).

**Rating: weak.** A sensible cache policy, not a new one.

### 11. CJK bigram FTS5 tokenizer with unigram fallback and byte offsets

**What is new.** Runs of CJK characters become overlapping 2-character tokens; a
single-character run falls back to a unigram; ASCII alphanumeric runs become one
lowercased token; everything else separates. Byte offsets into the original UTF-8
input are passed to `xToken` (no normalisation, so offsets are 1:1). The range table
excludes the katakana middle dot.

**Prior art.** Lucene `CJKAnalyzer`/`CJKBigramFilter`, Elasticsearch CJK analysis, and
SQLite FTS5's own `trigram` tokenizer. Bigram indexing for Japanese is a textbook
technique.

**Implementation evidence.** fts5_tokenizer.rs:280-299 (`Class`, `classify`), 301-319
(`is_cjk`), 321-379 (`for_each_token`).

**Rating: weak.** Fully known technique, competently implemented. Note a practical
limit: halfwidth katakana is classified as CJK but is not NFKC-folded here, so
`ｶﾅ` and `カナ` do not match.

### 12. Weighted Levenshtein with negative-cost-aware trimming

**What is new.** The DP row follows the shorter string, swapping insert and delete
costs when the strings are swapped (the transformation direction flips). Common
prefix/suffix trimming is done **only when all costs are non-negative**, because with
negative costs deleting and re-inserting an equal character can be cheaper, so
trimming would change the result. ASCII is compared byte-wise without allocation.

**Prior art.** Wagner & Fischer (1974) for the edit-distance matrix; Ukkonen (1985)
for trimming. Negative-cost edit distance is unusual but is a correctness argument,
not a new algorithm.

**Implementation evidence.** spellfix.rs:52-83 (`editdist_weighted`), 594-652
(`editdist_dp`; trim condition 601-618, direction swap 619-624).

**Rating: weak.** Standard DP with careful edge-case handling.

### 13. Bounded Levenshtein DP with prefilter and top-k heap

**What is new.** `spell_suggest` keeps a bounded max-heap of the best candidates; the
current worst distance is the cutoff for the next candidate, and the length difference
(a Levenshtein lower bound) skips candidates before the DP starts. Inside the DP, a row
whose minimum exceeds the limit is abandoned (every path to the end passes through
that row).

**Prior art.** Ukkonen's banded DP, early abandon in approximate string matching
(Hyyro 2003 survey), top-k heaps: all textbook.

**Implementation evidence.** spellfix.rs:96-149 (length check 119-122, cutoff 109-118),
654-667 (`editdist_bounded`), 669-710 (`bounded_dp`, row-minimum abandon 693-706).

**Rating: weak.** A pure combination of known techniques.

### 14. Borrowing-slice SQL tokenizer with depth-aware clause heuristics

**What is new.** Tokens borrow slices of the input SQL (only punctuation is stored
inline), so tokenisation allocates only the token vector. The inspection functions
track parenthesis depth to find the outermost SELECT list, stop WHERE at the next
top-level keyword, skip table names/aliases/collations when collecting column
references, resolve `WITH`/`EXPLAIN` prefixes to the main verb, and render expressions
with context-sensitive spacing (`CAST(` glued unlike `IN (`).

**Prior art.** General-purpose lexers and full parsers exist (`sqlparser-rs`,
SQLite's own `sqlite3_prepare`). Heuristic token-based inspection is common in lint
tools.

**Implementation evidence.** sql_parse.rs:355-367 (`SpTok`), 380-486 (`sp_tokenize`),
488-508 (`sp_quoted`), 523-543 (case-folding binary search over the sorted keyword
table), 582-626 (depth-first keyword search), 628-669 (main verb), 671-743 (table and
identifier paths), 761-802 (renderer).

**Rating: weak.** A nice utility, but each heuristic is ordinary parsing craft.

### 15. Fixed-point decimal: 19-digit chunk parsing, exact alignment, rescale-free comparison

**What is new.** Values are `i128` mantissa plus decimal scale. Parsing walks bytes
once, folding digits into a `u64` 19 at a time so the u128 overflow checks run once per
chunk, and folds the exponent into the scale without changing the value. Arithmetic
aligns to the larger scale exactly; division shifts whichever side needs the smaller
power of ten; ties round half away from zero. Comparison first compares the number of
integer digits (digit count minus scale) and then digit-by-digit with implicit
trailing zeros, so no rescaling is needed. Rendering is allocation-light.

**Prior art.** IEEE 754-2008 decimal, Python's `decimal`, `rust_decimal`,
`bigdecimal`, and SQL `DECIMAL` all cover fixed-point decimal arithmetic. Digit-count
comparison is the standard way to compare big integers.

**Implementation evidence.** decimal_type.rs:38-43 (representation), 148-281 (parse),
283-307 (canonical form), 314-390 (add/sub/mul/div/rem/round), 407-447 (int,
precision, compare), 454-473 (compile-time `POW10`), 478-505 (chunked digits),
507-543 (rounding and rescaling), 591-621 (`cmp_abs`).

**Rating: weak.** A very careful implementation of a well-studied concept.

### 16. Typed unsigned 64-bit arithmetic over an 8-byte big-endian BLOB

**What is new.** Because SQLite INTEGER is signed, u64 values travel as 8-byte
big-endian BLOBs; every argument reader accepts BLOB, INTEGER (two's-complement bit
pattern), non-negative REAL (truncating, rejecting values that round to 2^64) and
hexadecimal TEXT with `0x`/`_` forms. Arithmetic wraps, comparison is unsigned, and
`uint64_to_i64`/`i64_to_uint64` reinterpret the same bits.

**Prior art.** Storing values SQLite cannot represent as big-endian BLOBs is a common
workaround (IPv6 addresses, hashes); hex parsing is routine.

**Implementation evidence.** uint64.rs:1-15 (design note), 84-96 (`u64_arg`),
98-119 (BLOB/REAL), 121-141 (hex text).

**Rating: weak.** Clever coercion, no new principle.

### 17. Header-derived dynamic CSV schema with Arc-shared rows

**What is new.** At `CREATE VIRTUAL TABLE` time the file is read (64 MiB cap, checked
before and after reading), a UTF-8 BOM is stripped, the first record becomes a
`CREATE TABLE` schema, duplicate header names are made unique case-insensitively
(`_2`, `_3`, ...), empty names become `columnN` (or a single `value` column when the
whole header is blank), ragged rows are padded/truncated to header width, `Arc<CsvData>`
shares rows across cursors, and the module is DIRECTONLY so untrusted schema cannot
read local files.

**Prior art.** SQLite's own `ext/misc/csv.c` and many CSV virtual-table implementations
derive schemas from headers.

**Implementation evidence.** csv_file_vtab.rs:36-48 (`CsvData`/`Arc`), 58-141
(`connect`), 143-150 (`best_index` estimates), 253-267 (`schema_sql`), 269-295
(`column_names`), 297-357 (RFC 4180 record parser).

**Rating: weak.** Good engineering, no patentable distance from the prior art.

## 5. Explicitly excluded (known techniques)

To avoid inflation, these were considered and deliberately not listed:

- IEEE-754 total-order u64 encoding: stat_rank.rs:94-119, window_functions.rs:175-194.
  Standard bit trick (`f64::total_cmp`, radix-sort literature).
- Bounded max-heap top-k and nearest-centroid selection: ann_index.rs:942-1104.
- Four-accumulator L2 distance: ann_index.rs:631-659. Plain ILP unrolling.
- IVF binary serialisation and bounds-checked reader: ann_index.rs:318-486. A
  custom format, no patentable subject matter.
- Caverphone/Metaphone/NYSIIS: spellfix.rs:172-532. Implementations of published
  algorithms.
- RFC 4180 parsing: csv_file_vtab.rs:297-357, csv_vtab.rs:139-188.
- Buffer-reusing phonetic rewrite helpers: spellfix.rs:717-849. Allocation hygiene.
- Sorted keyword table with case-folding binary search: sql_parse.rs:523-543.

## 6. The three that are actually the most original

Chosen honestly, from the evidence above. Two of the three are still `weak`; one is
`unknown`.

1. **Zero-initialized EWMA with exact O(1) inverse (idea 1, `unknown`).**
   No other technique in the codebase commits to a design proposition and then
   carries it through a protocol (zero initialisation -> exact weight subtraction ->
   alpha latch -> pending counter). It is the only idea where I could not even name
   the field's prior art with confidence, which is exactly what `unknown` means.
   *Claim sketch (not legal advice)*: a method for incrementally maintaining an
   exponentially weighted moving average in a sliding window database aggregate,
   comprising: initialising the accumulator to zero; latching the smoothing factor
   from the first usable input row; recording leading rows processed before the
   smoothing factor was known in a pending counter; and, on removal of the oldest
   row, subtracting `alpha * (1 - alpha)^(n-1) * x` from the accumulator and
   decrementing the pending counter first when it is non-zero.

2. **Stepped FIFO for an argument-less `xValue` (idea 2, `weak`).**
   It is the most *implementation-specific* idea: it exists only because of a concrete
   API gap, and it has a clear correctness argument. It is rated `weak` only because
   the scope is small and the mechanism is a queue.
   *Claim sketch*: a method for recovering the current row's argument in a window
   aggregate callback that receives no argument context, comprising: enqueueing each
   stepped value in order; maintaining an output cursor and a queue-front index;
   returning the value at the index difference; storing NULL as a NaN sentinel; and
   falling back to the most recently stepped value when the current row has not been
   stepped yet.

3. **Multiplicity-counted treap with dual aggregates as one window-statistics
   accumulator (idea 4 + 3, `weak`).**
   Individually the pieces are textbook, but as a system it replaces a pile of
   separate accumulators (median, percentile, IQR, rank, dense rank, cume_dist) with
   one `xInverse`-correct structure. System-level originality, not algorithmic.
   *Claim sketch*: a data structure for windowed order statistics comprising: a node
   storing a key, a multiplicity, a subtree value total and a subtree distinct count;
   a reverse update that decrements the multiplicity and removes the node only at the
   last copy; and a one-way promotion from a sorted buffer to the tree at a size
   threshold.

**Overall**: this codebase is overwhelmingly "careful, high-quality reimplementation
of known algorithms". I found no technique that I would call patent-grade with
confidence. The three above deserve a real prior-art search before any filing
decision; the rest would need a genuinely new technical effect, not just a good
implementation.
