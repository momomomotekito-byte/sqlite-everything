# 05-text: 5x on text processing (design document)

> Status: design proposal (not implemented)
> Scope: `src/modules/text.rs`, `src/modules/text_extra.rs`, `src/modules/text_wide.rs`, `src/modules/unicode.rs`, `src/modules/spellfix.rs`
> References: `docs/PERFORMANCE.md` (measured values), `docs/ARCHITECTURE.md`, `docs/WASM.md`
> **On the numbers**: every speedup factor, day estimate, and memory figure in this document is an **estimate**. The only measured values are those recorded in `docs/PERFORMANCE.md`; everything else is a projection made before measurement (assume ±50% uncertainty).

**Overview.** This document investigates whether the text-processing SQL functions can be made 5x faster and where that goal is even reachable. The short answer: 5x is realistic only for functions that *scan long inputs*; for short strings the fixed cost of crossing the SQL boundary dominates and caps the end-to-end gain. Thirteen proposals (P1–P13) are ranked by return on investment, and the recommended build order is P5 → P11 → P1 → P12 → P10 → P2 → P13 → P7 → P4 → P6 → P9 → P8 → P3.

---

## 0. Summary

- 5x is realistic only for functions that "scan long inputs": `reverse_graphemes` (3-30x), `ansi_strip` / `ansi_len` / `visible_width` / `truncate_width` (3-12x), `strip_html` on long text (3-6x), `levenshtein` on medium/long strings (5-30x).
- For `soundex`, short-string `jaro`, `repeat`/`pad_*`, `strip_prefix` and similar, **5x is structurally impossible** because the SQL call overhead (~2.8 us, measured in PERFORMANCE.md) or memcpy dominates. The ceiling is 1.2-2x in-module and 1.0-1.1x end-to-end (estimated).
- Recommended order: P5 → P11 → P1 → P12 → P10 → P2 → P13 → P7 → P4 → P6 → P9 → P8 → P3 (AVX2 only after measurement).
- Overall outlook (estimated): a geometric mean of 3-6x for the main functions on long-text workloads, and 1.2-1.6x on row-by-row short-text workloads where SQL overhead dominates.

---

## 1. Premise: where do we measure "5x"?

### 1.1 SQL boundary overhead (already measured)

According to the measurements in `docs/PERFORMANCE.md`, the overhead per call through Python/rusqlite is about **2.8 us**. End-to-end time therefore approximates

```
T_sql = T_overhead + T_body ≒ 2.8us + T_body
```

Even if `T_body` is made 5x faster, the improvement in `T_sql` is bounded:

| T_body (estimated) | T_sql (before → after 5x) | end-to-end factor (estimated) |
|---:|---:|---:|
| 0.2 us | 3.0 us → 2.84 us | 1.06x |
| 1 us | 3.8 us → 3.0 us | 1.27x |
| 5 us | 7.8 us → 3.8 us | 2.05x |
| 20 us | 22.8 us → 6.8 us | 3.35x |

In other words, **for short strings (body < 1 us), a 5x in-module speedup still yields only 1.05-1.3x end-to-end**. To talk about 5x meaningfully, "long input" has to be the representative workload.

### 1.2 Two metrics

This document always distinguishes two kinds of speedup:

- **In-module (pure-function) factor**: ns/op when calling `fn strip_html(s: &str) -> String` directly. This measures how good the algorithm is.
- **End-to-end (SQL) factor**: `select f(?)` run N times, as `tools/bench.py` does. This measures the speed a user actually feels.

### 1.3 Target workloads (benchmark corpus)

| ID | Content | Main targets |
|---|---|---|
| W1 | One 20 B English line | Short-string functions (to confirm overhead) |
| W2 | 1 KB English text | slugify, casefold, width |
| W3 | 4 KB HTML (~10% tags) | strip_html |
| W4 | 4 KB ANSI-colored log | ansi_strip, ansi_len, visible_width |
| W5 | 4 KB Japanese (kana + kanji mixed) | width, script_counts, reverse_graphemes |
| W6 | 128 B English word pair ×2 | levenshtein, jaro, spell_score |
| W7 | 5,000-word dictionary | spell_suggest |
| W8 | 1 KB with emoji ZWJ sequences, flags, combining marks | reverse_graphemes, display_width |

All are measured by extending `tools/bench.py` with N=5000 and the median of 5 runs. Following the standard in `PERFORMANCE.md`, **anything below 1.3x is treated as noise**.

---

## 2. Current-state analysis

### 2.1 Function inventory and bottleneck classification

Legend for the classification: **scan** = a loop over one byte / one character at a time, **classify** = a chain of range matches, **DP** = dynamic programming for edit distance, **alloc** = building a `Vec<char>`/`Vec<String>`/`String`, **copy** = memcpy of a result, **output** = building the result string.

"5x potential" is an in-module estimate.

#### text.rs (feature `text`)

| Function | Current implementation (line) | Complexity | Main bottleneck | 5x potential (estimated) |
|---|---|---|---|---|
| `slugify` | char loop + ASCII branch (211) | O(n) | branch + push one char | 2-4x |
| `normalize_ws` | `split_whitespace` + push (240) | O(n) | char scan | 1.5-2x |
| `title_case` | char loop + ASCII branch (256) | O(n) | branch | 2-3x |
| `camel_case` / `snake_case` | split by char predicate (285-337) | O(n) | char predicate | 2-3x |
| `word_count` | `split_whitespace().count()` | O(n) | char scan | 1.5-2x |
| `reverse` | `chars().rev()` (343) | O(n) | decoding | 1-1.5x |
| `truncate` | `char_indices().nth(n)` (352) | O(n) | decoding | 1-2x |
| `strip_html` | byte scan, 1 B/iter (378) | O(n) | scan | 3-6x |
| `split_part` | `split`/`rsplit` + `nth` (471) | O(n) | copy | 1.5-2x |
| `repeat` | `s.repeat(n)` (361) | O(n·k) | memcpy | 1.0-1.2x |
| `pad_left` / `pad_right` | chars count + repeat (497) | O(width) | memcpy | 1.2-1.5x |
| `levenshtein` / `levenshtein_bounded` | trim ends + DP + ASCII path (552-656) | O(n·m) | DP | 5-30x |
| `jaro` | window scan + union-find (661-759) | O(n·w) | window scan | 2-5x |
| `similarity` | levenshtein + `chars().count()` ×2 | O(n·m) | DP | 3-6x |
| `soundex` | single pass (766) | O(n) | short + SQL overhead | ≤2x |
| `unaccent` | char loop + big match (820) | O(n) | classify | 2-3x |
| `casefold` | char loop + ASCII branch (890) | O(n) | branch | 2-4x |
| `starts_with_ci` / `ends_with_ci` | ASCII uses `eq_ignore_ascii_case` (915-935) | O(n) | memcmp | 1x |
| `escape_like` | 2 passes (939) | O(n) | scan | 1.5-2.5x |
| `regexp` family | literal detection + thread-local cache (17-168) | external | regex crate | out of scope |

#### text_extra.rs (feature `text_extra`)

| Function | Current implementation | Complexity | Main bottleneck | 5x potential (estimated) |
|---|---|---|---|---|
| `wrap_text` | `chars().count()` per line + per word (112) | O(n) | repeated scanning | 2-4x |
| `wrap_hard` | push long word one char at a time (162) | O(n) | output | 2-3x |
| `rewrap` | `squish` + `wrap_text` | O(n) | composition | 2-3x |
| `indent_text` | count lines + `map_lines` (216) | O(n) | scan | 1.5-2.5x |
| `dedent_text` | 2 passes + byte zip (245) | O(n) | scan | 1.5-2x |
| `center_text` | `chars().count()` per line + cycle push (286) | O(n + width) | repeated scanning | 2-3x |
| `quote_text` | char loop (317) | O(n) | output | 1.5-2x |
| `unquote_text` | char loop (333) | O(n) | scan | 1.5-3x |
| `common_prefix_lines` | `split('\n').zip` (370) | O(n) | scan | 1.5-2x |
| `squish` | `split_whitespace` (387) | O(n) | char scan | 1.5-2x |
| `ellipsis` | `chars().count()` + `take(n).collect()` (401) | O(n) | 2 passes | 2-3x |
| `strip_prefix` / `strip_suffix` | always `to_string()` (414-421) | O(n) | copy | 1.0-1.2x |

#### text_wide.rs (feature `text_wide`)

| Function | Current implementation | Complexity | Main bottleneck | 5x potential (estimated) |
|---|---|---|---|---|
| `strip_accents_deep` | char loop + match (47) | O(n) | classify | 2-4x |
| `script_counts` | char loop + range test + `format!` (90) | O(n) | classify | 2-4x |
| `is_rtl` | `chars().any` (162) | O(n) | scan | 5-20x (ASCII early return) |
| `bidi_strip` | `chars().filter().collect()` (186) | O(n) | alloc + scan | 5-20x (ASCII) |
| `zero_width_strip` | same (199) | O(n) | alloc + scan | 5-20x (ASCII) |
| `normalize_newlines` | char loop (208) | O(n) | scan | 5-20x (no CR) |
| `visible_width` | `Vec<char>` + loop (240) | O(n) | alloc + classify | 3-8x |
| `ansi_strip` | `Vec<char>` + loop (409) | O(n) | alloc + scan | 4-10x |
| `ansi_len` | build the stripped result then `chars().count()` (425) | O(n) | wasted alloc | 5-12x |
| `truncate_width` | `Vec<char>` + width computation + second pass (489) | O(n) | alloc + 2 passes | 3-6x |

#### unicode.rs (feature `unicode`)

| Function | Current implementation | Complexity | Main bottleneck | 5x potential (estimated) |
|---|---|---|---|---|
| `char_count` | `chars().count()` (92) | O(n) | decoding (std may have a fast path) | 1.0-1.5x |
| `byte_len` | `len()` (97) | O(1) | none | 1x |
| `codepoint` | first char (102) | O(1) | none | 1x |
| `from_codepoint` | range check + `from_u32` (111) | O(1) | none | 1x |
| `to_codepoints` | `write!` per char (121) | O(n) | decimal formatting | 2-3x |
| `from_codepoints` | split + parse (137) | O(n) | parse | 1.5-2x |
| `is_ascii_text` | `s.is_ascii()` (145) | O(n/8) | already word-wise | 1.0-1.2x |
| `char_at` | `chars().nth` / `rev().nth` (154) | O(n) | decoding | 10-100x (ASCII) |
| `display_width` | `chars().map(char_width).sum()` (177) | O(n) | classify | 3-8x |
| `reverse_graphemes` | `String` + `Vec<String>` per cluster (189) | O(n) + one alloc per char | alloc | 3-30x |
| `to_fullwidth` | `map().collect()` (217) | O(n) | output 3x | 1.2-1.8x |
| `to_halfwidth` | `map().collect()` (230) | O(n) | output | 1.2-1.8x |
| `normalize_width` | `map().collect()` (243) | O(n) | output | 1.2-2x |
| `is_cjk` / `is_control` | first char (271-285) | O(1) | none | 1x |

#### spellfix.rs (feature `spellfix`)

| Function | Current implementation | Complexity | Main bottleneck | 5x potential (estimated) |
|---|---|---|---|---|
| `editdist_weighted` | trim ends + DP + ASCII path (63-83) | O(n·m) | DP | 1-5x (unit cost only) |
| `spell_suggest` | split + full sort + dedup + bounded DP (96) | O(D log D + Σ n·m) | DP + preprocessing | 3-10x |
| `spell_score` / `fuzzy_ratio` | weighted DP (155-170) | O(n·m) | DP | 5-20x |
| `caverphone` | ~35 full-buffer rewrites (176-266) | O(35·n) | many passes | 2-4x |
| `metaphone` | single pass (275) | O(n) | branch | 1.5-2x |
| `nysiis` | single pass (438) | O(n) | branch | 1.5-2x |
| `text_entropy` | histogram + `log2` (538) | O(n + k·libm) | scan | 1.5-2x |

### 2.2 Existing ASCII fast paths (an accurate inventory of "already partly implemented")

| Function | Location | Content |
|---|---|---|
| `slugify` | text.rs:215-225 | ASCII is lowercased without a table |
| `title_case` | text.rs:260-270 | ASCII is uppercased 1:1 |
| `unaccent` | text.rs:823-827 | ASCII skips the match entirely |
| `casefold` | text.rs:893-897 | ASCII is lowercased 1:1 |
| `starts_with_ci` / `ends_with_ci` | text.rs:916-920, 928-931 | ASCII uses `eq_ignore_ascii_case` |
| `levenshtein_bounded` | text.rs:574-577 | if both are ASCII, DP over `u8` slices |
| `jaro` | text.rs:668-671 | if both are ASCII, `u8` slices |
| `editdist_weighted` | spellfix.rs:70-78 | if both are ASCII, `u8` slices |
| `char_len` | spellfix.rs:576-581 | ASCII uses `len()` |
| `text_entropy` | spellfix.rs:539-558 | ASCII uses a `[u32; 256]` histogram |
| `strip_html` / `escape_like` | text.rs:378, 939 | the whole thing is a byte scan (ASCII delimiters only) |

**Missing coverage (the main battlefield of this document)**: `text_wide.rs` and `unicode.rs` have almost no ASCII specialization (except `is_ascii_text`). In `spellfix`, `caverphone`/`metaphone`/`nysiis` are ASCII-only processing, yet `s()` copies the `String`.

### 2.3 Inventory of allocations and copies

| Source | Location | Per call | Impact |
|---|---|---|---|
| `String` copy of the argument | `util::s` (util.rs:19), `text_arg` (text.rs:192) | 1 alloc + memcpy per argument | Every text function. Noticeable with huge arguments (dictionaries, documents) |
| `Vec<char>` | levenshtein/jaro/editdist (non-ASCII), visible_width, ansi_strip, truncate_width | 1 alloc + 4 B/char | 10,000 elements for 4 KB of Japanese |
| `Vec<String>` | reverse_graphemes (unicode.rs:190) | **1 alloc per cluster** | Worst case. Even for ASCII, one per character |
| `BTreeMap` | text_entropy non-ASCII (spellfix.rs:559) | 1 tree | Proportional to the number of symbols |
| `BinaryHeap` + full sort | spell_suggest (spellfix.rs:101-107) | Proportional to dictionary size | O(D log D) |
| Output `String` | Each function | 1 alloc | Unavoidable (SQLite copies the result) |

### 2.4 Structural classification of bottlenecks

1. **Scan type** (1 byte / 1 char loop): strip_html, ansi_strip, normalize_newlines, quote/unquote, escape_like → delimiter search and run-batched processing pay off.
2. **Classify type** (chain of range matches): width, combining, script, accent → table lookup and ASCII branching pay off.
3. **DP type**: levenshtein, jaro, weighted → algorithm changes (bit-parallel) are the biggest weapon.
4. **Alloc type**: reverse_graphemes, the `Vec<char>` family, ansi_len → several-fold gain from structural changes.
5. **Copy type**: s(), strip_prefix, repeat, pad → 5x is not possible. Ceiling set by Cow and memcpy.

---

## 3. Design principle: ASCII fast path + non-ASCII fallback

We promote the existing implementations (2.2) to a general principle and apply the same shape to every function.

### 3.1 Tier model

| Tier | Test | What to do | Examples |
|---|---|---|---|
| **Tier 0: all ASCII** | `s.is_ascii()` (std's word-wise scan) | Branch entirely to a byte path. Only for functions whose semantics match | slugify, casefold, unaccent, bidi_strip, is_rtl, truncate, char_at |
| **Tier 1: ASCII delimiter scan** | every special byte is ASCII | Scan bytes for the delimiter and `push_str` the run | strip_html (`<`), ANSI (`ESC`), normalize_newlines (`\r`), wrap (`\n`) |
| **Tier 2: run-wise hybrid** | mixed text | Use SWAR to find non-ASCII byte positions, process ASCII runs in bulk, and char-decode only the non-ASCII | slugify, casefold, unaccent, strip_accents_deep, width |
| **Tier 3: full char path** | Unicode properties needed for every char | Keep the current implementation | script_counts, reverse_graphemes (non-ASCII), non-ASCII width |

### 3.2 Invariant checklist

For every function that gains a fast path, fix the following with tests.

1. **Semantic identity**: the fast path and the fallback path produce byte-identical output (differential test against a reference implementation).
2. **UTF-8 boundary preservation**: output is always valid UTF-8; never slice mid-character. ASCII delimiters (always < 0x80) and continuation bytes (always >= 0x80) never overlap, so byte scanning is boundary-safe.
3. **Contract preservation**: saturation at `max + 1` for bounded distance, "return as-is if no match" for `strip_*`, reserving room for `…` in `truncate_width`, the `MAX_PAD_WIDTH` clamp for `pad_*`, the 16 MiB limit for `repeat`.
4. **Termination and boundedness**: allocation does not grow unboundedly as input grows (interning is capped).
5. **No panics**: table lookups use `get` or masking. Handle extreme values such as `i64::MIN` (follow the existing tests).
6. **ASCII paths never break on the presence of non-ASCII**: on mixed input they always fall back at the boundary.

### 3.3 Proposed shared helper API (`src/modules/textfast.rs`)

A new (internal-only, no SQL functions registered) module that consolidates SWAR primitives and boundary checks. It uses only `u64` arithmetic, needs no `unsafe`, and works unchanged on WASM32.

```rust
// API to provide (proposal)
pub fn find_byte(hay: &[u8], needle: u8) -> Option<usize>;
pub fn find_any2(hay: &[u8], a: u8, b: u8) -> Option<(usize, u8)>;
pub fn next_non_ascii(hay: &[u8]) -> usize;
pub fn count_byte(hay: &[u8], needle: u8) -> usize;
pub fn continuation_bytes(hay: &[u8]) -> usize; // number of UTF-8 continuation bytes
pub fn ascii_letter_count(hay: &[u8]) -> usize; // example of SWAR classification
```

---

## 4. Proposals

### 4.0 List

| ID | Theme | Main targets | Estimated factor (in-module) | Confidence | Cost |
|---|---|---|---|---|---:|---|
| P1 | memchr/SIMD delimiter search | strip_html, ANSI, delimiter functions | 1.2-8x | high | S |
| P2 | SWAR ASCII classification + run processing | slugify, casefold, unaccent | 2-4x | high | M |
| P3 | AVX2 classify | width, script_counts | 0.8-3x | low | L |
| P4 | Precomputed Unicode tables | width, combining, script | 1.5-3x (non-ASCII) | medium | M |
| P5 | Faster grapheme clustering | reverse_graphemes | 3-30x | high | M |
| P6 | rodata static tables | soundex, unaccent, caverphone | 1.1-2x | high | S |
| P7 | Cow zero-copy | arguments in general, no-op paths | 1.05-5x | medium | M |
| P8 | Precompiled FSM | caverphone, strip_html | 1.1-4x | medium | M |
| P9 | string interning | spell_suggest, phonetic codes | 1.0-10x (load-dependent) | medium | M |
| P10 | Myers bit-parallel Levenshtein | levenshtein, spell_score | 3-30x | high | M |
| P11 | Byte-oriented width computation (drop `Vec<char>`) | width family, ansi family, char_at | 3-100x | high | M |
| P12 | SWAR character counting | ellipsis, wrap, pad, center | 1.0-3x | high | S |
| P13 | Bit-set matching for Jaro | jaro | 1-5x | medium | M |

Cost: S = 1 person-day or less, M = 2-4 person-days, L = 5 person-days or more.

---

### P1. Delimiter search with a SWAR byte scanner

- **Theme**: memchr/SIMD delimiter search
- **Target functions**: `strip_html` (text.rs:378), `ansi_strip`/`ansi_len`/`visible_width`/`truncate_width` (text_wide.rs), `normalize_newlines`, `wrap_text`/`wrap_hard`/`indent_text`/`dedent_text`/`common_prefix_lines` (text_extra.rs), `split_part`, `escape_like`, `quote_text`/`unquote_text` (text.rs), `spellfix::replace_all`/`contains`. The ESC search in the **width family** also belongs here.
- **How it works**:
  1. `textfast::find_byte(hay, needle)`: read 8 bytes with `u64::from_le_bytes`, then `x = w ^ splat(needle)` and `zero_byte_mask(x) = x.wrapping_sub(LO) & !x & HI` (LO=0x0101.., HI=0x8080..). The lowest set bit of the mask gives the first matching byte. A tail shorter than 8 bytes is handled scalar.
  2. `strip_html` replaces the 1 B loop over `bytes[i] != b'<'` with `find_byte(b'<')`. Text runs are still copied in bulk with `push_str(&s[text_start..i])` (already memcpy). The comment/CDATA `find("-->")` stays as is.
  3. The ANSI family uses `find_byte(b'\x1b')` to copy everything up to ESC in bulk, then passes the ESC onward to the existing `ansi_sequence_end`.
  4. `normalize_newlines` returns `s.to_string()` immediately if `find_byte(b'\r')` is `None`.
  5. Replace `spellfix::replace_all`'s `buf[i..].iter().position(|&b| b == from[0])` (spellfix.rs:768) with `find_byte`.
- **Dependency policy**: the `memchr` crate is not a direct dependency (it exists in Cargo.lock as a transitive dependency via regex). To preserve this repository's "zero-dependency modules" character, implement our own SWAR first. Only if the benchmark falls short, keep the option of making `memchr` a direct, feature-gated dependency (pros: runtime selection of SSE2/AVX2 on x86 and NEON on ARM; cons: an added dependency).
- **Expected factor (estimated)**:

  | Function | Estimate | Condition |
  |---|---:|---|
  | `strip_html` | 3-6x | mostly text (tag ratio <10%) |
  | `strip_html` | 1.5-2x | mostly tags |
  | `ansi_strip` | 3-8x | long logs with rare ESC (combined with P11) |
  | `visible_width` | 2-5x | mostly ASCII |
  | `normalize_newlines` | 5-20x | no CR |
  | `split_part` | 1.2-2x | single-byte delimiter |
  | `escape_like` | 1.5-2.5x | rare special characters |
  | `caverphone` (via replace_all) | 1.2-2x | overall |

- **Risks**:
  - The classic caveat of `zero_byte_mask`: a 0x01 byte immediately after a 0x00 byte sets a false high bit. It is **correct for "find the first match"** (the lowest bit is always a true 0x00), but be careful when reusing it for `count_byte`. Unit tests with patterns containing 0x00/0x01/0x80 are mandatory.
  - Off-by-one in the tail handling.
  - Absorb endianness with `from_le_bytes`/`to_le_bytes` (a single load on x86).
  - `strip_html`'s `i` is commented as "possibly inside a multi-byte character" (text.rs:386). Since `<` is ASCII it never collides with a continuation byte, so the position returned by `find_byte` is always a char boundary. Document this invariant in a comment.
- **Implementation cost**: S (1-2 person-days + benchmark).

---

### P2. SWAR ASCII classification and bulk ASCII-run processing

- **Theme**: ASCII classification with SWAR (8 characters at a time in a 64-bit word)
- **Target functions**: `slugify`, `casefold`, `unaccent`, `title_case`, `word_iter` in `camel_case`/`snake_case`, `strip_accents_deep` (text_wide.rs), `quote_text`, `escape_like`, character counting in `wrap_text`/`ellipsis`/`pad`/`center_text`, and ASCII letter counting in `script_counts`.
- **How it works**:
  1. Use `next_non_ascii(hay)` to carve out the longest all-ASCII run (`w & 0x8080.. != 0` tests 8 bytes at once).
  2. Within a run, process with a rodata `[u8; 256]` translation table or a state machine, and emit with `push_str`.
     - `slugify`: alphanumeric runs → lowercase and copy; non-alphanumeric runs → a single dash (carry the `pending_dash` state across runs).
     - `casefold`: copy the ASCII run, then `make_ascii_lowercase()`.
     - `unaccent`/`strip_accents_deep`: copy ASCII runs wholesale (mark removal only applies to non-ASCII).
  3. When non-ASCII appears, process just that one char with the existing logic and then return to run scanning.
- **Expected factor (estimated)**: `slugify` 2-4x, `casefold` 2-4x, `unaccent` 2-3x, `strip_accents_deep` 2-4x, `title_case` 2-3x, `wrap_text`/`ellipsis` 2-3x (not double-counted with P12). Mostly-Japanese text gives 1-1.5x (the non-ASCII fallback dominates).
- **Risks**: run boundaries are always ASCII boundaries, so it is safe, but carrying state (pending_dash, at_word_start, combining context) incorrectly changes semantics. Add many differential tests for mixed strings (`"日本語 abc"`, `"a é b"`).
- **Implementation cost**: M (2-3 person-days).

---

### P3. AVX2 classify (x86_64 only, runtime detection)

- **Theme**: AVX2 classify
- **Target functions**: `display_width`/`visible_width` (width classification), `script_counts`, `char_count` (continuation byte count), and the tag/text boundary in `strip_html`.
- **How it works**: branch on `is_x86_feature_detected!("avx2")` and, in an `unsafe fn` marked `#[target_feature(enable = "avx2")]`, classify 32 bytes at once. Range tests use a signed-comparison bias (`xor 0x80`), take a mask with `_mm256_movemask_epi8`, and count width-1 characters with `popcount`. **Only blocks where all 32 bytes are ASCII** are vector-processed; if even one high bit is set, fall back to scalar (UTF-8 lead bytes are 0xC2..0xF4 and block boundaries need not be char boundaries).
- **Expected factor (estimated)**: 1.5-3x over SWAR (length >= 256 B, classification-heavy). For short strings 0.8-1.2x (detection + branch cost). Only worthwhile if, after applying P1/P2/P11, profiling shows classification still accounts for 20% or more.
- **Risks**:
  - These 5 files currently contain no `unsafe`. AVX2 intrinsics require `unsafe`, which conflicts with the repository's safety policy (unsafe only at FFI entry points).
  - Portability: fully exclude on wasm32 (`docs/WASM.md`) and ARM with `cfg`, guaranteeing the fallback.
  - Needs a mechanism to test both branches of runtime detection in the CI matrix (Ubuntu/Windows/macOS).
  - Instruction-cache bloat, and the constraint that `std::simd` is nightly-only and unavailable on stable.
- **Implementation cost**: L (5-8 person-days). **Recommendation: defer (measure-gated)**.

---

### P4. Precomputing Unicode range tables

- **Theme**: Precompute the binary search over Unicode tables
- **Target functions**: `is_combining`/`is_wide`/`is_cjk_char` in `unicode.rs`, `is_zero_width`/`is_wide_char`/`is_rtl_char`/`is_bidi_control`/`is_zero_width_removed` in `text_wide.rs`, `soundex_digit`, `accent_fold`, and the script buckets in `script_counts`. The direct beneficiaries are **width**, **soundex**, and **unaccent**.
- **How it works**:
  1. Define a class value `u16` that packs properties into bits (bit0 combining, bit1 wide, bit2 zero_width, bit3 rtl, bit4 bidi_control, bit5 cjk, bit6 latin, bit7 zero_width_removed, ...).
  2. A two-level page table:
     ```rust
     // output of tools/gen_unicode_tables.py (proposal)
     pub static L1: [u8; 0x1100] = [...];          // code point >> 8 -> page id
     pub static PAGES: [[u8; 256]; N] = [...];     // page id -> 256 classes

     #[inline]
     pub fn class(c: char) -> u8 {
         let cp = c as u32;
         PAGES[L1[(cp >> 8) as usize] as usize][(cp & 0xFF) as usize]
     }
     ```
     Deduplicating identical pages keeps N in the tens. Total ~20 KB (estimated) of rodata. ASCII concentrates in page 0, so it stays in cache.
  3. Single source of truth: put the range list in a declarative spec file (or `const RANGES: &[(u32, u32, u16)]` in `text_tables.rs`) and have the Python tool generate the Rust. Run `--check` (regenerated output matches) in CI.
  4. Merge the duplicated `is_wide`/`is_wide_char` and `is_combining`/`is_zero_width` between `text_wide.rs` and `unicode.rs` into the same table, expressing per-function differences with bit masks.
- **Expected factor (estimated)**: 1.5-3x for width and combining checks on mostly non-ASCII text. On mostly ASCII, the Tier 0 branch means the table is never reached, so roughly 1x.
- **Risks**:
  - The current `matches!` and the table could diverge semantically → unify the source and compile the generator's output directly.
  - Do not replace std Unicode properties such as `c.is_alphabetic()` (only hand-written range lists are in scope).
  - Table size and review burden (generated output is hard to review as a diff → rely on `--check` and reviewing the generation spec).
- **Implementation cost**: M (2-3 person-days).

---

### P5. Faster grapheme clustering

- **Theme**: Faster grapheme clustering
- **Target functions**: `reverse_graphemes` (unicode.rs:189). In future, share it with grapheme-aware `truncate_width` and with width/boundary checks.
- **How it works**:
  1. Currently, each cluster heap-allocates a `String`, pushes it into a `Vec<String>`, and finally does a reversed collect. **Even for ASCII input this allocates once per character** (unicode.rs:190-211).
  2. New implementation: a single forward pass records only the byte offsets of cluster boundaries into a `Vec<u32>`. The attach test is identical to the current one (`is_combining`, previous is ZWJ, regional-indicator pair) but reproduced with state variables (`last_start`, `last_chars`, `last_first`, `join_next`) without building strings.
  3. Output is just `String::with_capacity(s.len())` with boundaries pushed in reverse via `push_str`. There are only two allocations (the boundary Vec and the output), far fewer than the current "one String per cluster".
  4. ASCII specialization: every attach condition involves a non-ASCII char (combining mark, ZWJ, regional indicator), so for all-ASCII input each character is its own cluster → `s.bytes().rev().map(char::from).collect()`.
- **Expected factor (estimated)**: ASCII 10-30x, mixed Japanese/emoji 3-8x. Allocation count goes from O(chars) to O(1).
- **Risks**: Must match left-to-right grouping exactly. In particular (a) a leading isolated combining mark is its own cluster in the current code, (b) consecutive regional indicators pair up two at a time, (c) ZWJ chains. Keep the old implementation as a `#[cfg(test)]` reference and run 10,000 differential cases with a deterministic RNG (SplitMix64).
- **Implementation cost**: M (2-3 person-days).

---

### P6. rodata static tables

- **Theme**: Static rodata tables
- **Target functions**: `soundex` (`soundex_digit`), `unaccent` (`accent_fold`), the rewrite table in `caverphone`, `is_vowel`, the offsets in `to_fullwidth`/`to_halfwidth`.
- **How it works**: Define `const` arrays in `src/modules/text_tables.rs`.
  - `const SOUNDEX: [u8; 128] = [...]` indexed by uppercase ASCII.
  - `const ACCENT_LATIN1: [u8; 0x100]` (single-char folds) + a small `match` for multi-char expansions (`Æ`→"AE", `ß`→"ss", `Þ`→"TH"). `accent_fold` (text.rs:836) and `strip_accents_deep` (text_wide.rs:47) share the same table, selecting the target set with a bit.
  - The compiler's `match` often becomes a jump table or binary tree anyway, but an explicit table guarantees rodata placement and a single bounds check.
- **Expected factor (estimated)**: `soundex` 1.3-2x (in-module; end-to-end 1.02-1.1x), `unaccent` 1.2-2x, `caverphone` 1.1-1.3x.
- **Risks**: Double maintenance of table and logic; a missed mask on out-of-range indices (always use `get` or `& 0x7F`).
- **Implementation cost**: S (1 person-day).

---

### P7. Zero-copy via Cow (input arguments)

- **Theme**: Zero-copy strings (Cow)
- **Target functions**: `util::s`, `text_arg` (text.rs:192), `strip_prefix`/`strip_suffix`, `bidi_strip`/`zero_width_strip`/`normalize_newlines` (unchanged cases), `strip_html` (no tags), `wrap_text`/`indent_text` (lines that already fit), `truncate`/`ellipsis` (short input), `split_part` (no delimiter).
- **How it works**:
  - `fn s<'a>(ctx: &'a Context, i: usize) -> Result<Cow<'a, str>>`: for `ValueRef::Text(t)` from `ctx.get_raw(i)`, borrow via `std::str::from_utf8(t)` (when valid UTF-8); invalid UTF-8/BLOB becomes an owned `from_utf8_lossy`; INTEGER becomes an owned `n.to_string()`.
  - Change each function's argument to `&str` and call `let a = s(ctx, 0)?; f(&a)` at the call site.
  - **Important constraint**: rusqlite scalar functions take the return value as `ToSql`, and SQLite copies the result. A `Context` borrow cannot outlive the closure call, so **true zero-copy of the output is impossible at the API level**. Only input borrowing is possible, and "return the input unchanged if nothing changed" cannot be done at the boundary (it is still copied once). This proposal is limited to reducing input copies and intermediate buffers.
  - `from_utf8` validation remains O(n), so even `byte_len`-like functions do not reach 5x (only the copy is saved).
- **Expected factor (estimated)**: save one alloc + memcpy per large argument. 1.05-1.3x for 4 KB input, 1.3-2x for a 50 KB dictionary, 2-5x for unchanged cases (`bidi_strip`/`zero_width_strip`/`normalize_newlines` on ASCII/no-CR).
- **Risks**: Lifetimes and the rusqlite API constraint; preserving existing semantics for BLOB/invalid UTF-8 (`text_arg` does lossy conversion); the type change touches many call sites (migrate incrementally, limited to the 5 files); mistakes in the `Cow` branch.
- **Implementation cost**: M (2-4 person-days).

---

### P8. Precompiled finite state machine

- **Theme**: Precompiled finite state machine
- **Target functions**: `caverphone` (spellfix.rs:176), `strip_html`, `unquote_text`, `ansi_sequence_end`, `wrap_hard`.
- **How it works**:
  - `caverphone` currently does ~35 full-buffer rewrites (`replace_prefix`/`replace_suffix`/`replace_all`/`map_byte`/`collapse_runs`). Because each rule sees the output of the previous one, they can be fused into a single stateful pass transducer: state = (at start?, distance from end, previous output byte, pending pattern length). Chains of 1:1 transforms are precomputed as a 256-byte composition table.
  - `strip_html` is already FSM-shaped. Tabulate the transitions, and in the text state advance quickly with P1's `find_byte`.
  - `unquote_text` copies runs with `find_byte(b'\\')`.
- **Expected factor (estimated)**: `caverphone` 2-4x (end-to-end 1.1-1.5x for short words), `strip_html` an additional 1.1-1.3x on top of P1.
- **Risks**: Breaking the semantics of rule order changes the output. Beyond Caverphone 2.0's official examples (Stevenson, Peter, able, social, mbmb), random-word differential tests against the old implementation are mandatory. Readability drops a lot.
- **Implementation cost**: M (2-4 person-days, caverphone), S (`strip_html`).

---

### P9. string interning

- **Theme**: string interning
- **Target functions**: `spell_suggest` (dictionary entries and char_len), `caverphone`/`metaphone`/`nysiis` (repeated same word), `casefold`/`unaccent` (repeated same value).
- **How it works**:
  - A thread-local bounded LRU (`HashMap<Box<str>, Entry>` with a 256-entry cap, cleared on overflow). An Entry holds char_len, an ASCII flag, the phonetic code, and the folded string.
  - `spell_suggest`: cache the "split/sort/dedup/char_len done" entry table keyed by the dictionary string (helps SQL that passes the same dictionary row after row). Also drop the full sort and, when only the top entries are needed, use `select_nth_unstable` + local sort to make it O(D).
  - Cache phonetic codes as (word → code).
- **Expected factor (estimated)**: 1.5-3x for repeated calls with the same dictionary, up to 5-10x for repeated phonetic codes of the same word, 0.95-1.05x for one-off calls (hash cost). Highly load-dependent.
- **Risks**: Memory boundedness (always cap it), thread-local destruction, hash cost O(len) on huge dictionaries eroding the benefit, regressions on one-off workloads. It may stay feature-off until the benchmark shows a win.
- **Implementation cost**: M (2-3 person-days).

---

### P10. Myers bit-parallel Levenshtein

- **Theme**: (Outside the nine required themes, but added because it has the biggest ROI)
- **Target functions**: `levenshtein` (text.rs:552), `levenshtein_bounded`, `similarity`, `spell_score`, `fuzzy_ratio`, `editdist_bounded`, `spell_suggest`, `editdist_weighted` (unit cost only).
- **How it works**: The Hyyrö/Myers bit-vector method. Precompute a position bitmask `peq` for each character of `b` (`[u64; 256]` for ASCII, a small `HashMap<char, u64>` for non-ASCII), then update the score with a few `u64` operations per character of `a` (split into u64 blocks when `m > 64`).
  - Bounded variant: cut off using a lower bound from the remaining characters (return `max + 1` if `score > max + remaining`). For small cutoffs, though, the current row-minimum cutoff (Ukkonen-style) is already strong, so Myers helps most when unbounded or with a large cutoff.
  - `editdist_weighted` with arbitrary costs cannot be bit-parallelized easily, so it falls back to the existing DP.
- **Expected factor (estimated)**: 5-15x for length 16-64, 10-30x for 64-256, 1-3x below 8. `spell_suggest` is distance-dominated, so 3-10x.
- **Risks**: Unicode (mask keys are chars), the bounded contract (`max + 1` saturation), consistency with the end trimming, exactness of the last row. Random differential tests against the existing DP as reference (including Japanese, emoji, combining marks) are mandatory.
- **Implementation cost**: M (3-4 person-days).

---

### P11. Byte-oriented width computation (drop `Vec<char>`)

- **Theme**: (A combination of classification table and scanning. The **main event for width**)
- **Target functions**: `visible_width`, `ansi_strip`, `ansi_len`, `truncate_width` (text_wide.rs), `display_width`, `char_at`, `char_count` (unicode.rs).
- **How it works**:
  - A shared `fn width_scan(s: &str, stop_at: Option<i64>) -> (i64, usize)`: byte scanning. Printable ASCII (0x20..=0x7E) counts as width 1 for the run (SWAR mask + popcount). Control characters (0x00..=0x1F, 0x7F) count 0, ESC skips `ansi_sequence_end` in a byte version. Only non-ASCII is char-decoded to look up its width class.
  - `ansi_strip`: copy non-ESC runs in bulk with `push_str`.
  - `ansi_len`: count without allocating (currently it builds the stripped `String` and does `chars().count()`).
  - `truncate_width`: drop the width precomputation and copy up to the budget in one pass (currently `Vec<char>` + width computation + a second pass).
  - `display_width`: share the same `width_scan`.
  - `char_at`: for ASCII, `s.as_bytes().get(i)` / from the end `len - |i|` in O(1).
- **Expected factor (estimated)**: `ansi_strip` 4-10x, `ansi_len` 5-12x, `visible_width` 3-8x, `truncate_width` 3-6x, `display_width` 3-8x, `char_at` (ASCII) 10-100x (proportional to length).
- **Risks**: The byte version of the ANSI parser must consume exactly like the char version (escape syntax is all ASCII, so it is safe). Non-ASCII decoding boundaries. Reuse the existing colored/OSC/emoji tests and differentially compare against the char version on random input.
- **Implementation cost**: M (2-3 person-days).

---

### P12. Character counting with SWAR

- **Theme**: SWAR ASCII classification (counting specialization)
- **Target functions**: `char_count` (unicode.rs:92), `ellipsis`, `wrap_text`/`wrap_hard`, `pad`, `center_text`, `truncate`, `char_len` (spellfix).
- **How it works**: In UTF-8, `char count = byte length - continuation byte count`. Detect continuation bytes (`b & 0xC0 == 0x80`) 8 at a time and popcount them (using `zero_byte_mask` from Appendix A):
  ```rust
  let t = w & 0xC0C0_C0C0_C0C0_C0C0;
  count += zero_byte_mask(t ^ 0x8080_8080_8080_8080).count_ones() as usize;
  ```
  Each byte of `t ^ 0x80..` is one of {0x00,0x40,0x80,0xC0} and never becomes 0x01, so `zero_byte_mask` produces no false positives (assuming valid UTF-8).
  Alternatively, just applying Tier 0: `if s.is_ascii() { s.len() } else { s.chars().count() }` everywhere already helps functions that scan twice.
- **Expected factor (estimated)**: 2-3x for functions that "count then scan again" such as `ellipsis`/`wrap`/`center`. For `char_count` itself, std's `Chars::count` may already have a word-wise fast path in recent versions, so 1.0-1.5x (needs measurement).
- **Risks**: Small. Mask false positives are limited as described, but add unit tests anyway.
- **Implementation cost**: S (1 person-day).

---

### P13. Bit-set matching for Jaro

- **Theme**: (An additional DP-family idea. **jaro**)
- **Target functions**: `jaro` (text.rs:661).
- **How it works**: If ASCII and length <= 64, precompute a position mask per character `peq[256]: u64`. From the window mask `((1 << hi) - 1) ^ ((1 << lo) - 1)` and the unmatched mask, take the smallest unmatched position in O(1) with `trailing_zeros`. This is equivalent to the current greedy "first unmatched within the window" (smallest index). Above 64 use u64 blocks. The transposition pass stays as is.
- **Expected factor (estimated)**: 2-5x for length 32 or more, 1-1.5x for short strings.
- **Risks**: Equivalence of the greedy choice, window-size edge cases (`(max/2).saturating_sub(1)`), non-ASCII stays on the old path. Confirm with differential tests that it matches the current union-find dense path.
- **Implementation cost**: M (2 person-days).

---

## 5. Functions where 5x is impossible or unrealistic (an honest assessment)

"5x for every function" is impossible. The following have structurally low ceilings.

| Function | Reason | Realistic ceiling (estimated) |
|---|---|---|
| `byte_len` | O(1). Already optimal aside from the argument copy | 1.0-1.5x (only the copy saved via Cow) |
| `codepoint` / `from_codepoint` / `is_cjk` / `is_control` | First char / O(1) | 1x |
| `is_ascii_text` | std `is_ascii` is already word-wise | 1.0-1.2x |
| `starts_with_ci` / `ends_with_ci` (ASCII) | Already `eq_ignore_ascii_case`. PERFORMANCE.md shows `starts_with_ci` was already improved **~546x** by a prior optimization (measured) | 1x |
| `soundex` | Short input, 4-char output. The SQL call (~2.8 us) dominates | in-module 2x, end-to-end 1.02-1.1x |
| `repeat` / `pad_left` / `pad_right` | Output construction is **memcpy-bound** | 1.0-1.3x |
| `strip_prefix` / `strip_suffix` | The result must be copied | 1.0-1.2x |
| `reverse` | ASCII is already near memcpy + reverse. Non-ASCII requires decoding | 1.0-1.5x |
| `normalize_ws` / `squish` (short) | copy + split | 1.5-2x |
| `quote_text` | Without special chars, 1 copy + 2 bytes | 1.0-1.2x (2x with special chars) |
| `truncate` (unchanged) | copy | 1.0-1.2x |
| `to_fullwidth` | Output is 3x the input. Write-bound | 1.2-1.8x |
| `to_codepoints` | Decimal formatting + push. SQL overhead is large too | 2-3x |
| `from_codepoints` | Parse-bound | 1.5-2x |
| `text_entropy` (non-ASCII) | Histogram O(n) + `log2` (**libm**). With all-unique symbols, N calls to `log2` make it libm-bound | 1.5-2x |
| `jaro` (short) / `levenshtein` (len<8) | Setup exceeds the body. SQL overhead dominates | 1-3x |
| `caverphone` / `metaphone` / `nysiis` (short words) | SQL overhead dominates | in-module 2-4x, end-to-end 1.05-1.2x |
| `split_part` (long result) | Copy-bound | 1.5-2x |

**In short**: 5x is realistic only for functions that "scan long inputs" (strip_html / ansi / width / grapheme / levenshtein). On short-string workloads, no matter what you do, end-to-end 1.2-1.6x is close to the ceiling (estimated).

---

## 6. Priority (ROI)

| Rank | ID | Estimated factor | Cost | Risk | Reason |
|---:|---|---:|---|---|---|
| 1 | P5 | 3-30x | M | low | Just fixes an allocation-structure flaw. Semantics can be pinned with tests |
| 2 | P11 | 3-100x | M | low | Removes `Vec<char>` and multiple scans. Existing tests are extensive |
| 3 | P1 | 1.2-8x | S | low | A small shared helper that pays off broadly |
| 4 | P12 | 1-3x | S | low | Likewise small and broad |
| 5 | P10 | 3-30x | M | medium | Algorithmic shift. Backed by tests |
| 6 | P2 | 2-4x | M | low | Applying the principle consistently |
| 7 | P13 | 1-5x | M | medium | Improvement to jaro alone |
| 8 | P7 | 1.05-5x | M | medium | Reduces argument copies. Affects every function |
| 9 | P4 | 1.5-3x | M | medium | Makes non-ASCII classification O(1) |
| 10 | P6 | 1.1-2x | S | low | Small and reliable |
| 11 | P9 | 1-10x | M | medium | Load-dependent. Decide by benchmark |
| 12 | P8 | 1.1-4x | M | high | Large semantic risk |
| 13 | P3 | 0.8-3x | L | high | Decide by profiling after Phases 1-3 |

---

## 7. Validation plan

1. **Pure-function unit tests**: add tests that do not need a `Connection` under each module's `#[cfg(test)]` (so they also run in a loadable-extension build). Confirm the fast path matches the reference implementation.
2. **Differential tests**: keep the old implementation as `reference_*` under `#[cfg(test)]` and compare 10,000 cases with SplitMix64 deterministic RNG (ASCII / Japanese / emoji / combining marks / control chars / ESC / 0x00 / 0x01 / around 0x80).
3. **Invariant tests**: UTF-8 validity of output (guaranteed by the type), idempotence and non-increasing length for `bidi_strip` etc., display width <= width for `truncate_width`, and the saturation contract for bounded distance.
4. **Benchmarks**: extend `tools/bench.py` to W1-W8. N=5000, median of 5 runs, with in-module measured separately by a Rust `Instant` loop. Follow PERFORMANCE.md's <1.3x noise rule and record before/after comparisons in tables.
5. **Regression**: keep `test/test_all.py`, `test/test_modules.py`, `test/fuzz_smoke.py`, `test/test_slim.py` green at every stage. Confirm AVX2 code compiles in the 3-OS CI + slim + wasm32 builds.
6. **Record**: for each implementation, append measured before → after to the "Optimizer round" section of `docs/PERFORMANCE.md`.

---

## 8. Roadmap

| Phase | Content | Estimate (estimated) | Goal |
|---|---|---|---|
| 1 | P5, P11, P1, P12 | 2-3 days | 3-10x for long-text grapheme/ansi/width/strip_html |
| 2 | P10, P13, P2 | 3-5 days | Distance family 5-30x, ASCII transforms 2-4x |
| 3 | P7, P4, P6 | 3-5 days | Argument-copy reduction, O(1) non-ASCII classification |
| 4 | P9, P8 | 4-6 days | Improvements for repeated workloads and caverphone |
| 5 (decision) | P3 (AVX2) | 5-8 days | Do it only if profiling after Phases 1-3 shows classification at 20% or more |

Run benchmarks at the end of each phase and record ineffective proposals as "rejected" (the decision not to do something is also a result).

---

## 9. Ripple effects and out of scope

- The `textfast` helpers (P1/P2/P12) can be reused by `string_metrics.rs`, `fts5_tokenizer.rs`, `collations.rs`, `markdown_text.rs`, and `html_pro.rs`. However, the change scope of this document is limited to the above 5 files plus the new helper.
- Out of scope: `fts5_nfkc.rs` (a separate Unicode-normalization implementation), the `regex` family (governed by an external crate), `collations`, the FTS5 tokenizer as a whole. These are covered by separate design documents.

---

## 10. Appendix: algorithm sketches

### A. SWAR `find_byte`

```rust
const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;

#[inline]
fn zero_byte_mask(x: u64) -> u64 {
    x.wrapping_sub(LO) & !x & HI
}

pub fn find_byte(hay: &[u8], needle: u8) -> Option<usize> {
    let splat = u64::from(needle) * LO;
    let mut i = 0;
    while i + 8 <= hay.len() {
        let w = u64::from_le_bytes(hay[i..i + 8].try_into().unwrap()) ^ splat;
        let m = zero_byte_mask(w);
        if m != 0 {
            return Some(i + (m.trailing_zeros() as usize) / 8);
        }
        i += 8;
    }
    hay[i..].iter().position(|&b| b == needle).map(|p| i + p)
}
```

### B. Detecting ASCII runs

```rust
pub fn next_non_ascii(hay: &[u8]) -> usize {
    let mut i = 0;
    while i + 8 <= hay.len() {
        let w = u64::from_le_bytes(hay[i..i + 8].try_into().unwrap());
        if w & HI != 0 {
            let bytes = w.to_le_bytes();
            return i + bytes.iter().position(|&b| b >= 0x80).unwrap();
        }
        i += 8;
    }
    i + hay[i..].iter().position(|&b| b >= 0x80).unwrap_or(hay.len() - i)
}
```

### C. Myers bit-parallel Levenshtein (skeleton for m <= 64)

```rust
let mut pv = !0u64;
let mut mv = 0u64;
let mut score = m;
for (i, &c) in a.iter().enumerate() {
    let eq = peq(c);
    let xv = eq | mv;
    let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
    let ph = mv | !(xh | pv);
    let mh = pv & xh;
    score += ((ph >> (m - 1)) & 1) as usize;
    score -= ((mh >> (m - 1)) & 1) as usize;
    // bounded: cut off using the lower bound from remaining characters
    // if bounded && score > max + (a.len() - i - 1) { return max + 1; }
    let ph = (ph << 1) | 1;
    let mh = mh << 1;
    pv = mh | !(xv | ph);
    mv = ph & xv;
}
// score is the distance
```

### D. Page-table layout

```
code point (21 bit)
   ├─ upper 13 bit (cp >> 8) ──► L1[0x1100] (u8) ──► page id
   └─ lower 8 bit (cp & 0xFF) ─────────────────────► PAGES[page][low] (u8 class)
```

ASCII (cp < 0x80) is fully covered by the first 128 entries of page 0.

### E. Grapheme boundaries (the new algorithm for reverse_graphemes)

```
input s
  ├─ s.is_ascii() → output the byte sequence reversed and stop
  └─ forward scan:
       state: join_next (previous was ZWJ), last_start, last_chars, last_first
       for each char c
         attach = clusters not empty && (join_next || is_combining(c) || RI pair)
         if not attach, record last_start as a boundary
       finally record s.len() as a boundary
output: for boundaries in reverse, push_str s[boundary[i]..boundary[i+1]]
```
