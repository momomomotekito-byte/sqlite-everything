# Comparison with other SQLite extension projects

This document positions `sqlite-everything` against the SQLite extension
projects it is most often compared with: **sqlean**, **sqlite-vec**, the
official **ext/misc** extensions, **sqlite-vss**, **sqlite-html**,
**sqlite-http**, **sqlite-lines** and **sqlite-regex**. It lists both where
this project is ahead and where it is behind.

## How to read the numbers

- Function counts for **other** projects are rough estimates from their
  documentation (marked "est."). They change with every release.
- GitHub star counts below were retrieved on **2026-12-19**; they drift and
  should only be read as an order of magnitude for adoption.
- **No benchmarks were run for this document.** It makes no performance
  claims in either direction.
- **"1,223 functions" measures breadth, not depth.** It is the number of
  registered custom function names reported by `docs/FUNCTIONS.md`. It does
  not prove that any single function is as complete, fast, or numerically
  careful as a dedicated extension's implementation. Many entries are small
  helpers, and some are near-duplicates across modules.
- This snapshot was written against version 0.1.0 of this crate, which has
  no published release yet.

## At a glance

| Project | What it is | Functions (est.) | GitHub stars (2026-12-19) | Vector search | Prebuilt binaries | Split builds | FTS5 tokenizer |
|---|---|---|---|---|---|---|---|
| **sqlite-everything** (this project) | Broad all-in-one library: scalars, aggregates, window aggregates, table-valued functions, several virtual tables | 1,223 registered names | n/a (not measured) | IVF (`ann_index`) + HNSW (`hnsw_index`) indexes | **Yes** (HNSW) | **Yes** (129 feature-gated modules) | **Yes** (`cjk_bigram`) |
| **sqlean** | Curated "standard library" in 13 modules: crypto, define, fileio, fuzzy, ipaddr, math, rand, regexp, stats, text, time, uuid, vsv | ~200 | 4,404 | No (vsv is a CSV vtab) | Yes, many platforms | No (modules shipped separately) | No |
| **sqlite-vec** | Dedicated vector search | ~20 | 8,310 | Brute-force KNN `vec0` vtab with quantizers; no ANN index as far as documented | Yes, incl. WASM | No | No |
| **official ext/misc** | Dozens of small, independent reference extensions in the SQLite source tree: carray, series, fileio, zipfile, spellfix, statement, uint, ieee754, decimal, percentile, sha3, csv, compress, regexp, among others | A handful each | n/a (part of SQLite) | No | No (compile from source) | n/a (already separate) | No |
| **sqlite-vss** | ANN vector search on Faiss | Small set | 2,010 | **Yes** (Faiss ANN); deprecated in favor of sqlite-vec | Yes, but heavy and platform-limited | No | No |
| **sqlite-html** | HTML parsing, querying and creation | A handful | 395 | No | Yes (as far as known) | No | No |
| **sqlite-http** | HTTP requests from SQL | A handful | 268 | No | Yes (as far as known) | No | No |
| **sqlite-lines** | Read large files line by line as a table (NDJSON, logs, text) | 1-3 | 402 | No | Yes (as far as known) | No | No |
| **sqlite-regex** | Fast regular expressions | A handful | 208 | No | Yes (as far as known) | No | No |

## Where this project comes out ahead

### 1. Breadth in a single loadable file

`sqlite-everything` registers 1,223 custom function names in one extension, far
more than any of the projects above individually (est.). Loading it once gives
you text, crypto, time, math, geo, statistics, IDs, JSON, path, validation,
color, Roman numerals, semver, finance, IP/CIDR, diffing, Unicode, encoding,
hashing, English text helpers, Markdown/XML/CSV text handling, money
formatting, business dates, time zones, cron, SQL formatting, YAML/INI, extra
JSON, templates, parsing, string metrics, collations, table-valued functions,
compress, and vector helpers.

This is the main selling point, but it is a breadth claim only: it says
nothing about the depth, edge-case handling or performance of any individual
function. A focused extension can still do its one job better than we do.

### 2. A Japanese/CJK FTS5 tokenizer: `cjk_bigram`

The `fts5_tokenizer` module registers a custom FTS5 tokenizer named
`cjk_bigram`:

- CJK runs (hiragana, katakana, kanji and ideographic marks) are indexed as
  overlapping bigrams, so every CJK character participates in two tokens.
- Other words are tokenized like FTS5's `unicode61`, case-insensitively.
- Everything else is skipped. Offsets are byte-based.

None of the compared projects ships an FTS5 tokenizer at all; FTS5's built-in
`unicode61`, `porter`, `ascii` and `trigram` come from SQLite core, not from
ext/misc. The tokenizer is registered through the FTS5 API at load time and is
a no-op on hosts whose FTS5 build does not expose the tokenizer API.

Honest limits: there is no dictionary-based or morphological segmentation (no
MeCab/jieba-equivalent), no stop-word list, no tokenizer options, and no
trigram variant is registered. For production Japanese search, a
morphological tokenizer may still be the better choice.

### 3. Modules without a counterpart in the compared set

Among the compared projects, none provides equivalents for: `cron` (parse,
match, next/prev, describe), `semver`, Roman numerals, color conversion and
contrast, money formatting/parsing, SQL pretty-printing, a template engine,
unified diffing, Markdown extraction, YAML/INI to JSON conversion, time-zone
offset handling, extended JSON path helpers, structured parsers
(kv/query/cookie/HTTP header/logfmt), URL/MAC helpers, business-date
arithmetic, table-valued `split`/`lines`/`chars`/`regex_matches`, the
`csv_each` table, `zip_*` scalar readers, the `vec_index` virtual table, or
the CJK tokenizer.

Some capabilities do overlap elsewhere, with different interfaces:
`zipfile` (ext/misc) is a virtual table while ours are scalar functions;
CSV is covered by ext/misc `csv` and sqlean `vsv`; vectors overlap
sqlite-vec; `fileio` overlaps sqlean and ext/misc; regexp overlaps sqlean,
sqlite-regex and ext/misc.

### 4. Split builds

Every function family is a Cargo feature (58 module features). A consumer can
build a slim extension with, for example,
`--no-default-features --features text,math,json`. Sqlean also offers
separate module binaries, and ext/misc is already separate by construction,
but the monolithic single-purpose extensions (sqlite-vec, sqlite-vss,
sqlite-regex, ...) offer no such split.

Caveat, repeated from `docs/MODULAR_BUILDS.md`: features gate which functions
are *registered at load time*; dependency crates are still compiled. This
trims the loaded surface, not fully the build time or binary weight.

### 5. Window aggregates

`running_sum`, `running_avg`, `running_min`, `running_max` (with an inverse
step) and `ewma` are registered with `sqlite3_create_window_function`, so they
are true sliding-window aggregates usable with `OVER (...)`. None of the
compared projects provides window aggregates (est.).

## Where this project comes out behind

### 1. Vector search: no ANN index

`vec_index` is a virtual table over a shadow table of `f32` blobs; every scan
reads all rows, and ranking is plain SQL with `ORDER BY`/`LIMIT` over a
distance function. There is no approximate nearest-neighbor index, no
`MATCH`-style KNN operator, no quantization index and no partition pruning.

- **sqlite-vss** provides real ANN search via Faiss (though it is deprecated
  and has not been pushed to since 2024).
- **sqlite-vec** is a dedicated, heavily optimized brute-force engine with
  quantizers, distance functions and bindings for many languages.

Our vector support is a convenience inside a general library, not a
competitive vector engine. At scale it will lose.

### 2. Distribution: no prebuilt binaries

Sqlean, sqlite-vec, sqlite-vss and the single-purpose extensions publish
ready-to-load binaries for common platforms (several also publish WASM builds
and language packages). This project publishes PyPI wheels for Windows, Linux
and macOS (plus release binaries on GitHub), but building from source still
needs a Rust toolchain and, on Windows, the GNU toolchain plus mingw-w64
`dlltool`; with a non-ASCII repository path, also an ASCII target directory
because GNU ld cannot handle such paths (see `README.md`).

### 3. Maturity

The crate is at 0.1.0 with no published release and no compatibility
guarantees.
Continuous integration does build and test on Linux, Windows and macOS, and
there is a Python test suite plus a fuzz smoke test, but sqlean and ext/misc
have years of production exposure, and sqlite-vec is widely deployed. Expect
rough edges; function names and behavior may still change.

### 4. Size and dependencies

One `cdylib` links Rust runtime plus `regex`, `chrono`, `serde_json`, `zip`,
`flate2`, `sha2`, `blake3`, `hmac`, `base64`, `percent-encoding` and
`rusqlite`. A focused extension is much smaller and has a smaller attack
surface. No exact megabyte figure is quoted here because no release binary is
published to measure.

### 5. Specific pieces from sqlean and ext/misc that are missing

- **`define`** (define scalar functions at runtime from SQL) - sqlean.
- **`carray`** (bind C arrays by pointer) - ext/misc.
- **`series` / `generate_series`** (sequence virtual table) - ext/misc.
- **`spellfix`** (fuzzy spelling virtual table) and **`statement`** (prepared
  statement virtual table) - ext/misc.
- The official **`uint` collation** - ext/misc. We provide `uint64_*`
  arithmetic helpers (values as 8-byte big-endian blobs), but not that
  collation.
- The official **`ieee754(X)`** entry point - ext/misc. We provide
  `ieee754_*` decomposition helpers (bits, exponent, mantissa, next/prev,
  blob conversion, ...), but not that exact function.
- A real **HTTP client** (sqlite-http), **HTML DOM querying** (sqlite-html),
  and a **streaming line reader** (sqlite-lines). Our `lines(text)` splits an
  in-memory string; it does not stream a large file.

### 6. No WASM, no static linking, no language bindings

Several of the compared projects ship WebAssembly builds and Python, Node,
Rust or Go packages. This project is a loadable extension only. There is no
documented static-link or bundled-embedding path (the crate also builds as an
`rlib`, but that is not a supported embedding story yet), and no pip/npm
package.

## Project notes

### sqlean

The closest comparison in spirit: a curated, modular set of C extensions
(4,404 stars on 2026-12-19). It overlaps with our crypto, math, stats, text,
time, uuid, regexp, fuzzy, ipaddr, fileio and CSV-vtab functionality, and it
does some of those with a level of polish and battle-testing we do not claim.
It has `define`, mature prebuilt distributions and years of use. We register
many more functions overall (est.) and cover many families it does not (cron,
semver, color, diff, markdown, YAML/INI, SQL formatting, templates, zip, extra
JSON, CJK tokenizer, ...).

### sqlite-vec

The reference dedicated vector extension (8,310 stars). Its `vec0` virtual
table, quantizers, distance functions, WASM build and multi-language bindings
make it the tool to reach for when vector search is the job. Our vector module
(scalar helpers plus a brute-force `vec_index` vtab) does not compete with it
on indexing or performance; its only advantage is that it comes in the same
binary as everything else.

### official ext/misc

Dozens of small reference extensions maintained with SQLite itself: carray,
series, fileio, zipfile, spellfix, statement, uint, ieee754, decimal,
percentile, sha3, csv, compress, regexp and others. They are authoritative and
tiny, but each is a separate load and there is no binary distribution - you
compile them yourself. We cover several of the same ideas (regexp, file I/O,
zip, CSV, compression, decimal arithmetic, percentile, sha3) with different
interfaces, and we lack carray, series, spellfix, statement, the `uint`
collation and the exact `ieee754(X)` entry point.

### sqlite-vss

The only compared project with a true ANN index (Faiss-backed, 2,010 stars).
It is heavy, platform-limited and deprecated by its author in favor of
sqlite-vec; the repository has not been pushed to since 2024. It still marks
the clearest vector-search gap in this project: we have no ANN index at all.

### sqlite-html

Real HTML parsing/querying (395 stars). Ours is text-level XML/HTML handling
only (`strip_html`, `xml_escape`, `xml_tag_text`, ...), with no DOM-style
extraction. If you need to query HTML documents, use sqlite-html.

### sqlite-http

Makes HTTP requests from SQL (268 stars). We have no HTTP client function at
all - only `url_*` parsing helpers. This is a gap, not an overlap.

### sqlite-lines

Streams large files line by line as a table (402 stars). Our `lines(text)`
table-valued function splits a string that is already in memory, and
`read_file` loads a whole file; neither is a streaming reader. Different use
case.

### sqlite-regex

Fast regular expressions in Rust (208 stars). We overlap with
`regex_match`, `regex_extract`, `regex_replace` and the `regexp` operator
function, and we also build on the Rust `regex` crate. No benchmark was run,
so no performance claim is made; the dedicated extension is the safer choice
if regex is the main job.

## What this document does not claim

- It is not a benchmark, a correctness comparison, or a security review.
- Function counts for other projects are estimates; our own 1,223 comes from
  `docs/FUNCTIONS.md` and counts registered names.
- Star counts are a snapshot from 2026-12-19 and will be stale quickly.
- Having a module here does not mean parity with a dedicated tool. When in
  doubt, prefer the specialized extension.

## Measured comparison with sqlean 0.30.0 (2026-12-21)

Both extensions were loaded into separate in-memory connections and their
registered function sets compared mechanically (built-in SQLite functions
excluded), then every shared name with a shared argument count was called with
random sample arguments and the results compared.

- Ours: 1,223 names; sqlean (all-in-one `sqlean.dll`): 264 names.
- Shared names: 22; only sqlean: 242; only ours: 904.

The 22 shared names are `blake3`, `caverphone`, `date_trunc`, `levenshtein`,
`md5`, `median`, `percentile`, `rand_float`, `rand_int`, `regexp`, `repeat`,
`reverse`, `sha1`, `sha256`, `sha384`, `sha512`, `soundex`, `split_part`,
`stddev`, `uuid4`, `uuid7` and `variance`. Their differences fall into three
groups:

| Kind | Example | Note |
|---|---|---|
| Deliberate representation | `sha256('x')` | Ours returns lowercase hex text, sqlean returns the raw BLOB; the digest bytes are identical |
| Deliberate strictness | `split_part(NULL, ',', 1)` | Ours raises a type error, sqlean returns NULL (documented: required arguments are errors) |
| Documented behaviour | `date_trunc('bogus', 123)` | Ours returns the input unchanged (documented and tested), sqlean returns NULL |
| Algorithmic edges | `caverphone('')` | Ours `1111111111` (padded per the Caverphone 2.0 spec), sqlean `''` |

sqlean-only names are mostly its aliases and dedicated modules: `crypto_*`
(including `*_agg` aggregates), `define` / `define_free`, `fileio`, `dlevenshtein`,
`btrim`, `char_length`, `age`, `duration` units (`dur_h`, `dur_m`, ...), plus
`ipaddr`, `math`, `rand`, `regexp`, `stats`, `text`, `time`, `uuid` and `vsv`
helpers. Only-ours names cover the remaining families listed in
`docs/FUNCTIONS.md`.

## Measured comparison with sqlite-vec 0.1.9 (2026-12-21)

Same 4,000 vectors (dim 16), 200 queries, k = 10, brute-force reference:

| Implementation | Build | KNN | recall@10 |
|---|---:|---:|---:|
| `hnsw_index` (ours) | 316.5 ms | **55.2 us** | 0.999 |
| sqlite-vec `vec0` | **10.2 ms** | 103.6 us | 1.000 |

Ours answers queries about 1.9x faster at near-perfect recall; sqlite-vec's
default `vec0` is an exact brute-force scan, so it builds much faster and has
recall 1.000 by construction.

The full per-function mapping (every one of sqlean's 264 names with its status)
is generated by `tools/compare_sqlean_map.py` into
[COMPARISON_SQLEAN.md](COMPARISON_SQLEAN.md): 22 same name, 21 verified
equivalent under another name, 154 same family only, 67 without a counterpart.

## Remaining sqlean names (2026-12)

After the parity work, 4 of sqlean's 264 names have no counterpart in the
default build: `mkdir`, `readfile`, `writefile` and `symlink`. They are file
system functions, which this project keeps in the opt-in `file_io` feature
(under its own names such as `read_file` / `write_file`), deliberately outside
the default build. Everything else is present by name or verified equivalent
(see COMPARISON_SQLEAN.md: 99 same name, 21 equivalent, 140 same family).
