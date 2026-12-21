# Benchmarks

Micro-benchmark results for the sqlite-everything extension, measured with
[`tools/bench.py`](../tools/bench.py).

## How to reproduce

```powershell
python tools\bench.py path\to\sqlite_everything.dll
```

With no argument, `bench.py` falls back to
`$CARGO_TARGET_DIR/release/sqlite_everything.dll` (or `target/release/...`).

The run below used:

```powershell
python tools\bench.py C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll
```

## Setup

- OS: Windows
- Database: in-memory SQLite (`:memory:`), extension loaded once
- Extension: `sqlite_everything.dll`, release build
- Iterations per case: 5,000 (`N = 5000` in `bench.py`)
- Input text: `"The quick brown fox jumps over the lazy dog 0123456789 " * 4` (176 chars)
- Measured: 2026-12-19

## Results

| function       | ops/sec |
|----------------|--------:|
| slugify        | 179,297 |
| normalize_ws   | 246,743 |
| levenshtein    | 340,502 |
| regex_match    |  99,010 |
| regex_replace  |  63,900 |
| sha256         | 314,917 |
| md5            | 265,514 |
| json_get       | 346,093 |
| dec_add        | 314,576 |
| time_bucket    | 611,180 |
| vec_cosine     | 387,372 |
| base64_encode  | 308,478 |

## How to read these numbers

- **Only relative comparisons within the same machine and run are meaningful.**
  Absolute ops/sec depend on CPU, Python version, SQLite version, extension
  build flags (LTO, `target-cpu`, etc.) and system load.
- Each op includes the Python-side overhead of `cur.execute(...).fetchone()`
  in a loop, so the numbers are end-to-end call costs, not pure function
  execution time.
- Regex patterns are compiled once and cached inside the extension, so the
  `regex_match` / `regex_replace` rows measure matching cost, not pattern
  compilation.
- The input is a fixed 176-character ASCII string. For very short inputs the
  per-call overhead dominates; for much longer inputs the per-function cost
  will scale differently (e.g. hashing and Levenshtein are superlinear).
- This is a single run with no warm-up and no repetition; treat differences
  below ~10% as noise.

## Where to improve next

- Regex: compiling the pattern on every call has already been eliminated
  (patterns are cached), so the regex rows now reflect real matching cost.
- JSON: `json_get` still parses the document on every call. Reducing the
  number of parses (e.g. a small per-statement cache keyed by document) is
  the next candidate.
- Harness: add a warm-up phase, run each case several times and report the
  median, and raise `N` for the fastest functions to reduce timing noise.
- Comparison: extend the script with a few long-input cases so the
  superlinear functions (Levenshtein, hashes, regex on long text) can be
  tracked separately from per-call overhead.

## hnsw_index (2026-12)

Recent measurements for the `hnsw_index` virtual table. Each A/B was run either
alternately or as a comparison in the same environment, shown as "before -> after".
Absolute values depend on the environment, so read them as relative comparisons
within the same machine.

### Equality and range search

| Case | Before | After |
|---|---:|---:|
| `vec_id` equality search | 12.2 us | 4.4 us |
| `vec_id` range search (`n=16000`, `between 1000 and 1100`) | 4,638 us | 40 us |

### ORDER BY vec_id DESC

`ORDER BY vec_id DESC` no longer needs a sort step. It has been confirmed that
`USE TEMP B-TREE FOR ORDER BY` no longer appears in `EXPLAIN QUERY PLAN`.

### Chunked full table scan (`n=16000`, `SCAN_CHUNK=128`)

| Query | Before | After | Ratio |
|---|---:|---:|---:|
| `select ... limit 10` | 2,346.8 us | 51.6 us | 45.5x |
| `order by vec_id desc limit 5` | 6,186.2 us | 48.8 us | 126.8x |
| `count(*)` (full table scan) | 4,504.9 us | 5,413.9 us | 0.83x (regression) |

`count(*)` regressed because of the per-chunk prepare cost (listed as a worsening, not an improvement).

### Bulk delete (1000 of 16000 rows)

| Before | After |
|---:|---:|
| 11,118 ms | 18 ms |

### Insert build (`n=4000`)

| Before | After | Ratio |
|---|---:|---:|
| 630 ms | 490-497 ms | about 1.28x |

Values after fixing edge persistence. "After" is the range over several runs (490-497 ms).

## Conclusion: sub-1.0x sqlean functions (2026-12)

Four attempts to lift functions that measured below sqlean all landed under
the 1.3x adoption bar and were reverted (values are rigorous A/B medians):

| Attempt | Result |
|---|---|
| split_part local fast paths | 1.01x |
| stddev direct ValueRef match | 0.947x (regression) |
| stddev raw-FFI aggregate | 1.05x |
| repeat small-buffer fill | 0.999x |

These calls take about 1 us, so the cost is dominated by the SQLite/rusqlite
call wrapper, which a function-local change cannot remove; the remaining gap
is not closable on this axis. Further effort goes to compute-heavy paths
(vector search, batch API, JSON, compression), where wins are already measured.
