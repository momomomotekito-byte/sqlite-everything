# 10. Novelty Assessment: Identifying Proprietary Techniques That Could Be Patent Candidates

> **Disclaimer**: This document is not legal advice. Patentability depends on national
> law, examination guidelines and how claims are written, so always consult a patent
> attorney before making a final decision. What follows is only an honest technical
> assessment, from an engineer who read the code, of "does this look novel" and "does
> prior art seem to exist".

## Overview

This document reviews the codebase for techniques that might be genuinely novel and
therefore worth a patent search. Thirteen candidates were evaluated against three
grades (strong / weak / unclear). The result: **none could be graded "strong"**. Most
of the codebase is high-quality, careful reimplementation of known algorithms, and
the few genuinely distinctive designs (the zero-initialized EWMA inverse, the
`xValue` stepped FIFO, the hybrid multiset) are either mathematically elementary or
narrow in technical effect. The document deliberately distinguishes "no prior art
was found" from "it is not novel", and it is not a patent search.

## 1. Scope and Method

- **Close reading**: full read of the six specified modules under `src/modules`
  - `ann_index.rs` (1,186 lines) / `stat_rank.rs` (1,957 lines) / `window_functions.rs` (719 lines)
  - `fts5_tokenizer.rs` (560 lines) / `csv_file_vtab.rs` (513 lines) / `spellfix.rs` (1,134 lines)
- **Additional close reading**: the full `fts5_nfkc.rs`, the full `vector_vtab.rs`, the first half of
  `column_store.rs`, and the beginnings of `stats_hist.rs` / `graph.rs` / `decimal_type.rs`
- **Whole-repo scan**: listed the leading doc lines of all 90 modules and extracted those with a strong algorithmic character
- **Prior-art spot check**: descriptions in in-code comments plus quick web searches
  (this is not a patent search. No formal search in J-PlatPat / Google Patents / USPTO / paper databases was performed)

Each evaluation cites the code evidence as `file:line`. Line numbers correspond to the source as of writing.

## 2. Grading Criteria

| Grade | Definition |
|---|---|
| **Strong** | The difference from prior art is clear, the technical effect can be described concretely, and there is substance that could become a claim |
| **Weak** | The components are publicly known, and the contribution is a combination or implementation trick. Or much of it is obvious to a person skilled in the art |
| **Unclear** | Prior art could not be identified and novelty cannot be judged (includes insufficient search) |

Note that these three grades assess *patentability*, which is a different axis from *implementation originality*.

## 3. Candidate Summary

| # | Candidate | Main file:line | Patentability |
|---|---|---|---|
| 1 | Exact O(1) xInverse for a zero-initialized EWMA | window_functions.rs:288-428 | Unclear |
| 2 | Stepped FIFO for xValue (recovering the current row value) | stat_rank.rs:897-970 | Weak |
| 3 | Hybrid multiset + order-statistic treap | stat_rank.rs:49-57, 133-712 | Weak |
| 4 | Key-derived hash as deterministic treap priority | stat_rank.rs:121-131 | Weak |
| 5 | Adaptive nprobe heuristic | ann_index.rs:887-895 | Weak |
| 6 | Deterministic k-means + farthest-point reseed | ann_index.rs:630-728 | Weak |
| 7 | LRU parse cache keyed by byte content | ann_index.rs:456-544 | Weak |
| 8 | CJK bigram FTS5 tokenizer | fts5_tokenizer.rs:291-379 | Weak |
| 9 | Offset-preserving NFKC-like normalization | fts5_nfkc.rs:293-350, 398-436 | Weak |
| 10 | CSV vtab with header-derived schema | csv_file_vtab.rs:58-141, 254-295 | Weak |
| 11 | Weighted edit distance (trim control with negative costs) | spellfix.rs:594-652 | Weak |
| 12 | Bounded DP + bounded-heap suggestion | spellfix.rs:96-149, 654-710 | Weak |
| 13 | Round-robin assignment in ntile_x | stat_rank.rs:1192-1246 | Weak |

## 4. Individual Evaluations

### Candidate 1: Exact O(1) xInverse for a Zero-Initialized EWMA

**What is new**

When implementing an EWMA as a SQLite window aggregate, choosing the
zero-initialized form `s_0 = 0`, `s_i = α·x_i + (1-α)·s_{i-1}` lets the departure
of the oldest row at the sliding frame's front be cancelled exactly by a single
subtraction:

```text
s -= α·(1-α)^(n-1)·x_oldest;  n -= 1
```

An ordinary EWMA that seeds with the first observation is history-dependent and
cannot use the same inverse computation. The code states the design proposition
explicitly: "zero initialization is the only convention that makes the O(1)
inverse exact". On top of that, it carries a protocol: α is latched from the first
valid row, and rows seen before α is decided are remembered in a `pending` counter
and consumed during the inverse.

**Difference from prior art**

Typical stream-processing EWMAs only move forward and tend to recompute inside a
sliding window. The inverse itself follows from the linearity of the recurrence,
but a concrete example that "adopts zero initialization as a convention and fuses
exact inversion, α latching and pending handling into the xInverse contract of a
SQL aggregate function (removing one row at a time from the front)" could not be
identified within this scope.

**Implementation evidence**

- `window_functions.rs:288-314` — derivation of the inverse formula and the rationale for zero initialization
- `window_functions.rs:315-321` — `EwmaState { alpha, s, n, pending }`
- `window_functions.rs:323-334` — latching of α (clamped to 0..=1)
- `window_functions.rs:352-375` — `remove` (subtracting weight `α(1-α)^(n-1)`, lines 369-372)
- `window_functions.rs:394-399` / `417-428` — the step/inverse protocol for rows before α is decided

**Doubts about novelty**

- Mathematically it is just a property of a linear recurrence, more a derivation than an "invention".
- Similar recurrences most likely already exist in statistical process control (SPC) sliding-window EWMA and in control-theory literature. This was not investigated that far.
- Floating-point error accumulation remains (the code itself admits it at 301-302).
- As a claim it risks being a "mathematical method" (US Alice/Mayo, Japan Article 29(1) main paragraph).

**Patentability: Unclear.** The idea is relatively original, but prior art
(especially in SPC) could not be confirmed, so novelty cannot be asserted.

### Candidate 2: Stepped FIFO for xValue (recovering the current row value)

**What is new**

SQLite's `xValue` does not receive the argument context of the current row. In a
frame that includes `FOLLOWING`, SQLite may have already `xStep`-ed later rows
before calling `xValue` (or the current row may not yet have been stepped). So the
code pushes stepped values into a FIFO and recovers "the value to return now" from
the difference between the output cursor `out` and the front index `base`. NULL is
compressed to 8 bytes per row as NaN (NaN never appears in real numbers, and
arguments are rejected by `number()`, so they can be distinguished).

**Difference from prior art**

SQLite's built-in window functions can access the current row directly from C's
window machinery, so the problem itself is specific to the extension API. Examples
of implementing rank-type functions in extensions are few, and no equivalent
technique was identified within this scope.

**Implementation evidence**

- `stat_rank.rs:897-916` — design comment on `Stepped` (why a FIFO is needed)
- `stat_rank.rs:929-970` — `push` / `next` (pop is amortized O(1), lines 959-967)
- `stat_rank.rs:993-999` — `current()` (None if the frame is empty)

**Doubts about novelty**

- It is just a queue, and could be seen as the natural workaround a skilled person would invent once they see the API constraint.
- The technical effect as a claim is limited to "working around the API's missing argument", so the scope is narrow.

**Patentability: Weak.** It looks novel, but the technical scope is narrow and the obviousness bar is high.

### Candidate 3: Hybrid Multiset + Order-Statistic Treap

**What is new**

The accumulator for a window aggregate keeps a multiset of values, where:

1. While small it uses a sorted `Vec` (contiguous memory, fast linear scan); once it
   exceeds `SMALL_MAX = 256` it **promotes one-way** into an order-statistic treap
   (so it does not thrash back and forth),
2. Each node carries a duplicate `count`, a subtree value count `total`, and a
   subtree distinct-key count `size`, so xInverse can remove "just one duplicate"
   (deleting the key only when the last one goes),
3. `kth` / `count_less` / `count_le` / `distinct_less` are all provided in expected O(log n).

A single foundation serves median / percentile (type 7) / IQR / rank / dense_rank /
cume_dist. Deletion merges children instead of rotating, and the merge is made
iterative with an explicit stack (no recursion).

**Difference from prior art**

The order-statistic tree (a BST with subtree sizes) is a classic from textbooks
(CLRS), and sliding-window medians are canonically done with two heaps or a Fenwick
tree. Adaptive promotion from a buffer to a tree is also a common engineering
pattern. What differs is dropping duplicates one at a time to match SQLite's
xInverse contract, and unifying several statistical functions into one accumulator.

**Implementation evidence**

- `stat_rank.rs:49-57` — module design comment
- `stat_rank.rs:133-163` — `Node { key, count, total, size, prio, left, right, parent }`
- `stat_rank.rs:571-648` — `kth` / `count_less` / `count_le` / `distinct_less`
- `stat_rank.rs:446-538` — iterative merge and merge-based deletion
- `stat_rank.rs:651-712` — `SMALL_MAX`, promotion, one-way behavior

**Doubts about novelty**

The data structure itself is hardly novel. Order statistics with a Fenwick tree is
standard competitive programming, and two-heap medians are widely known. What is
worth crediting is the API-integration design.

**Patentability: Weak.** It remains a combination of known elements plus engineering.

### Candidate 4: Key-Derived Hash as Deterministic Treap Priority

**What is new**

Using `priority(key) = splitmix64(key)` gives the same key the same priority every
time without a random source. Because keys are f64 values encoded as totally
ordered u64, equal values give the same tree shape. This is reproducible and needs
no stored seed.

**Difference from prior art**

Using a hash as a treap priority is already known (e.g. persistent-map
implementations), and the splitmix64 finalizer is public.

**Implementation evidence**

- `stat_rank.rs:121-131` — definition and intent of `priority`
- `stat_rank.rs:143` / `221-240` — the `prio` field and node assignment

**Doubts about novelty** It is a trick for choosing priorities only; tree operations are standard.

**Patentability: Weak.**

### Candidate 5: Adaptive nprobe Heuristic

**What is new**

`ann_query` automatically sets `nprobe = min(C, max(3, max(4k, ceil(C/2))))`. When
scanning all clusters it skips centroid ranking and scans the vectors directly.

**Difference from prior art**

IVF (inverted file) and nprobe are classics from Jégou et al. 2011. Tuning nprobe is
a standard parameter, and research on adapting it exists.

**Implementation evidence**

- `ann_index.rs:887-895` — `default_probe`
- `ann_index.rs:899-930` — `query_entries` (full scan when `nprobe >= clusters`, lines 906-913)
- `ann_index.rs:816-885` — `ProbeHeap`, which selects the top clusters

**Doubts about novelty (important)**

This is **not "adaptation based on a distance lower bound"**. Distance is used only
for ranking cluster selection; nprobe is a static formula of k and the cluster
count, and there is no mechanism that prunes the search using a distance lower
bound. The example theme's name does not match the implementation.

**Patentability: Weak.** A simple heuristic over known IVF, with only limited evidence of effect.

### Candidate 6: Deterministic k-means + Farthest-Point Reseed

**What is new**

- Initial centroids are fixed at evenly spaced input points `i*n/c` (no randomness)
- Each point is assigned to its nearest centroid (L2); centroids move to the mean of their members
- An empty cluster is reseeded with "the point farthest from its centroid", and a single-member cluster is not emptied
- Ties go to the smallest index, at most 20 iterations, stop on convergence when centroids are unchanged

The same input always yields the same index BLOB, improving reproducibility, testability and cache efficiency.

**Difference from prior art**

k-means++ is the standard probabilistic seeding. Many libraries implement empty-cluster reassignment (e.g. scikit-learn splits the largest cluster). Farthest-point seeding resembles Gonzalez's k-center method. Deterministic k-means itself is not rare.

**Implementation evidence**

- `ann_index.rs:8-11` / `630-636` — design comments
- `ann_index.rs:650-657` — evenly spaced initialization
- `ann_index.rs:659-684` — iteration and convergence test
- `ann_index.rs:688-728` — `reseed_empty`

**Doubts about novelty** The elements are known; it is a combination, and the claimed technical effect is weak.

**Patentability: Weak.**

### Candidate 7: LRU Parse Cache Keyed by Byte Content

**What is new**

A thread-local LRU (4 entries, 64 MiB cap) keyed on the serialized index BLOB by
full byte comparison rather than a hash. For keys of hundreds of kilobytes, the
design reasoning is that BLAKE3/FNV costs as much as parsing while `memcmp` runs at
memory bandwidth and has no collisions. Returning `Arc<ParsedIndex>` lets a repeat
query on the same BLOB skip parsing.

**Difference from prior art**

LRU caches and content-addressed caches are common. Choosing comparison over hashing is a micro-optimization decision.

**Implementation evidence**

- `ann_index.rs:456-460` — comment on the rationale
- `ann_index.rs:461-515` — `IndexCache` (promoting `get`, byte-capped `put`)
- `ann_index.rs:517-544` — thread_local and `parse_cached`
- `ann_index.rs:73-78` — constants

**Doubts about novelty** It is not a new data structure but an optimization of a known caching policy.

**Patentability: Weak.**

### Candidate 8: CJK Bigram FTS5 Tokenizer

**What is new**

A run of CJK (hiragana, katakana, kanji, 々〆〇; but ・ excluded) becomes overlapping two-character
tokens, a one-character run becomes a unigram, an ASCII alphanumeric run becomes a single lowercase token, and anything
else is a separator. FTS5's xToken is passed byte offsets into the original text (no normalization, so 1:1).

**Difference from prior art**

CJK bigram indexing is a classic of information retrieval (Lucene's CJKAnalyzer / CJKBigramFilter, standard practice for Japanese search). Single-kanji fallback is also known.

**Implementation evidence**

- `fts5_tokenizer.rs:20-30` — description of semantics
- `fts5_tokenizer.rs:291-319` — `classify` / `is_cjk`
- `fts5_tokenizer.rs:325-379` — `for_each_token` (generating the overlapping pairs)

**Doubts about novelty**

Almost entirely known. In addition, half-width katakana is not folded by NFKC, so
`ｶﾅ` and `カナ` do not match (`is_cjk` includes half-width katakana, but normalization
lives in another module and is not called from this tokenizer). That is a practical
limitation, not a novelty issue.

**Patentability: Weak.**

### Candidate 9: Offset-Preserving NFKC-like Normalization

**What is new**

Normalization is constrained to "one character → at most one character", the token
is the normalized byte string, and `iStart`/`iEnd` keep the **original input's** byte
offsets. Combining diacritics are dropped but absorbed into the preceding word's
span so that `highlight()` covers the whole grapheme. The order of full-width→half-width,
Latin-1 accent→ASCII and lowercasing is made explicit.

**Difference from prior art**

Lucene's ICU/ASCII folding involves offset correction. NFKC plus offset tracking is a known problem; this is a limited fold, not full NFKC (lines 13-15 admit it).

**Implementation evidence**

- `fts5_nfkc.rs:282-299` — the `normalize_char` pipeline
- `fts5_nfkc.rs:303-312` / `318-340` / `345-350` — the individual stages
- `fts5_nfkc.rs:393-436` / `407-414` — the offset-preserving loop and span absorption of combining marks

**Doubts about novelty**

The "1:1 only" design is a constrained version of a known approach. It is also coarse in that Æ and ß are not folded.

**Patentability: Weak.**

### Candidate 10: CSV vtab with Header-Derived Schema

**What is new**

It reads the start of the file and dynamically generates a `CREATE TABLE`
statement from the header: case-insensitive duplicate-name resolution (appending
`_2`), empty names become `columnN`, an all-empty header becomes a single `value`
column, BOM removal, pad/truncate of ragged rows, sharing rows across all cursors via
`Arc`, DIRECTONLY, and a 64 MiB cap with re-check after reading.

**Difference from prior art**

Many CSV vtabs exist, including SQLite's official ext/misc/csv.c, and many build a schema from the header.

**Implementation evidence**

- `csv_file_vtab.rs:36-48` / `152-158` — `Arc<CsvData>` sharing
- `csv_file_vtab.rs:58-141` — connect (DIRECTONLY, size check, BOM, ragged normalization)
- `csv_file_vtab.rs:254-295` — `schema_sql` / `column_names`
- `csv_file_vtab.rs:303-357` — RFC 4180 parser

**Doubts about novelty** The care of the implementation is commendable, but technical novelty is hard to grant.

**Patentability: Weak.**

### Candidate 11: Weighted Edit Distance (Trim Control with Negative Costs)

**What is new**

The DP rows are fixed to the shorter string, and when the strings are swapped the
insert/delete costs are swapped too (the transformation direction flips). Common
prefix/suffix trimming is done **only when all costs are non-negative** (with
negative costs, "delete and reinsert the same character" can be cheaper, so
trimming changes the result). ASCII is compared as bytes, non-ASCII as chars.

**Difference from prior art**

Weighted Levenshtein and Ukkonen's common-prefix trim are known. Attention to
negative costs is unusual, but the DP itself is standard.

**Implementation evidence**

- `spellfix.rs:52-83` / `594-652`
- `spellfix.rs:601-618` — conditions for trimming
- `spellfix.rs:619-624` — fixing to the shorter row and swapping ins/del

**Doubts about novelty** There is almost no algorithmic novelty. Correctness with negative costs is a matter of implementation quality.

**Patentability: Weak.**

### Candidate 12: Bounded DP + Bounded-Heap Suggestion

**What is new**

In `spell_suggest`, the cutoff is "the worst distance currently held", and candidates are skipped early using the length difference (a Levenshtein lower bound). In the bounded DP, a row is rejected as soon as its row minimum exceeds the
limit (since any path must pass through that row, the final distance would exceed it too). The result is a top-k in a bounded max-heap, then sorted at the end.

**Difference from prior art**

Ukkonen's banded DP, early abandon and top-k heaps are all textbook.

**Implementation evidence**

- `spellfix.rs:96-149` (length lower bound 119-122, cutoff 109-118)
- `spellfix.rs:654-710` (rejection by row minimum 693-706)

**Doubts about novelty** A completely known combination.

**Patentability: Weak.**

### Candidate 13: Round-Robin Assignment in ntile_x

**What is new**

SQL's `NTILE` splits into contiguous blocks after knowing the final partition
size, but a streaming aggregate does not know the size. So it assigns alternately
by "1-based position of non-NULL values % bucket count". Each bucket gets the same
count (±1), and a row's assignment does not depend on later rows. The bucket count
is latched from the first valid value, and the inverse is a no-op (assignment does
not depend on frame contents).

**Difference from prior art**

Standard NTILE assigns contiguously. Round-robin is a semantic variant not seen in
existing implementations, but the mechanism is a simple modulo.

**Implementation evidence**

- `stat_rank.rs:1192-1206` — state and `bucket()`
- `stat_rank.rs:1216-1229` — latching the bucket count
- `stat_rank.rs:1241-1245` — rationale for the no-op inverse

**Doubts about novelty** The mechanism is trivial. Because the semantics differ from
the standard, splitting it into a separate function named `ntile_x` is a sound
design, but its patent value is thin.

**Patentability: Weak.**

## 5. Matching against the Example Themes

| Example | Exists? | Actual content |
|---|---|---|
| Adaptive nprobe based on a distance lower bound | **Name differs** | nprobe is the static formula `max(3, max(4k, ceil(C/2)))` (ann_index.rs:887-895). There is no pruning by a distance lower bound |
| O(log n) window quantiles via an order-statistic treap | Exists | `kth` at stat_rank.rs:571-648 and the hybrid multiset at 651-712 |
| Exact O(1) inverse for a zero-initialized EWMA | Exists | window_functions.rs:288-375 |
| CJK bigram + NFKC tokenizer | **Separated** | `cjk_bigram` (fts5_tokenizer.rs) and `unicode_nfkc` (fts5_nfkc.rs) are different tokenizers, and NFKC is not applied to bigrams |
| CSV vtab that builds a schema from the header | Exists | csv_file_vtab.rs:112-141 |
| Early termination and pruning in weighted edit distance | **Partial** | Early termination and pruning are in the bounded DP with unit costs (spellfix.rs:654-710). The weighted version (594-652) has no cutoff |
| mode via a typed multiset | **Does not exist** | There is no `mode`-family function in src/modules (the multiset is in stat_rank, but mode is not implemented) |

## 6. Things Deliberately Not Made Candidates (Publicly Known Techniques)

To avoid overstatement, the following are explicitly excluded.

- **IEEE-754 total-order u64 keys**: stat_rank.rs:94-119, window_functions.rs:175-194. A bit trick well known from Rust's `total_cmp` and radix sort.
- **TopK / nearest-cluster selection with a bounded max-heap**: ann_index.rs:737-809, 816-885. Standard.
- **Four-accumulator L2 distance**: ann_index.rs:587-614. An ordinary ILP optimization.
- **IVF binary format and bounds checks**: ann_index.rs:32-50, 377-449. A custom format but not patentable.
- **Phonetic codes Caverphone/Metaphone/NYSIIS**: spellfix.rs:172-532. Implementations of known algorithms.
- **Shadow-table vtab**: vector_vtab.rs:1-26, column_store.rs:1-24. A general vtab pattern.
- **Kahan summation**: stats_hist.rs:83-111. Publicly known.
- **The procedure for obtaining the FTS5 API** (`SELECT fts5(?1)` + `sqlite3_bind_pointer`): fts5_tokenizer.rs:206-252. The method documented in SQLite's official docs.
- **RFC 4180 parser**: csv_file_vtab.rs:303-357. Publicly known.
- **Histogram aggregation from a sorted array**: stats_hist.rs:193-220. Publicly known.

## 7. Which Are Genuinely Distinctive?

Honestly, the following two (plus one runner-up).

1. **Exact O(1) xInverse for a zero-initialized EWMA** (Candidate 1)
   - The math is elementary, but the implementation that states the design
     proposition "only zero initialization makes the inverse exact" and lands it,
     together with α latching and the pending protocol, into SQLite's xInverse
     contract has no other concrete example I have seen. Patentability, however, is
     unclear, and prior-art research in the SPC field is essential.
2. **Stepped FIFO** (Candidate 2)
   - A concrete solution to the API constraint that `xValue` has no arguments, with
     no comparable example identified in similar extension implementations.
     Technically small, but the most "original as an implementation".
3. **Runner-up: hybrid multiset** (Candidate 3)
   - The data structure is textbook, but "serve median / percentile / IQR / rank /
     cume_dist from one accumulator with xInverse support" has value as a system design.

**Overall**: The codebase is mostly "high-quality, careful reimplementation of known
algorithms", and no highly patentable proprietary technique was found. Even for the
two above, establishing them as claims requires pinning down their technical effect
and doing a serious prior-art search.

## 8. Limitations and Next Steps

- This document is **not a patent search**. Prior art was checked only through in-code comments and quick web searches.
- No candidate could be graded "strong" for novelty. That means "prior art could not be confirmed and so it cannot be asserted", not "there is no originality".
- What to do next:
  1. Search prior patents for Candidates 1, 2 and 3 in J-PlatPat / Google Patents / USPTO
  2. For Candidate 1, search SPC (statistical process control) and stream-processing sliding-window EWMA papers
  3. For Candidate 2, search window-function implementations in SQLite extensions (including OSS)
  4. For Candidate 3, search data-structure papers on sliding-window order statistics
- Candidate 1's strength changes depending on whether "zero initialization", "α latching" and "the pending counter" can be essential claim elements. The inverse formula alone would be weak.
