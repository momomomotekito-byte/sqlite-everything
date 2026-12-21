# 02. Design study: making regexp 5x faster than sqlean (PCRE2)

- Date: 2026-12-19
- Scope: `src/modules/text.rs` (`regexp` / `regex_match` / `regex_extract` / `regex_replace`), `src/modules/regex_extra.rs` (`regex_count` / `regex_captures` / `regex_positions` / `regex_find_all` TVF and others)
- Dependencies: `regex 1.13.2` / `regex-automata 0.4.19` / `regex-syntax 0.8.12` (from `Cargo.lock`)
- Target of comparison: sqlean's `regexp` (= PCRE2. `src/regexp/regexp.c` compiles with `PCRE2_UTF | PCRE2_UCP` and reuses `pcre2_match_data`. It does not use JIT)
- Related: `docs/PERFORMANCE.md` (regexp 0.58x), `tools/bench_compare.py:45`
- Number legend: **[measured]** = measured on this machine during this study, or a value recorded in `docs/PERFORMANCE.md`. **[estimated]** = extrapolated or estimated from measurements.

**Overview.** The headline question is whether our `regexp` can be made 5x faster than sqlean's PCRE2. The answer depends on which metric you use. At the SQL microbenchmark level, 5x is impossible in principle because the ~2 µs call overhead dominates (the ceiling is about 1.3-2.2x). At the engine level, on long text, with many matches or with no match, 5x is exceeded with room to spare (measured headroom of 70-153x). The biggest practical problem is not the engine: `cached_regex()` clones the compiled `Regex` on every call, which discards regex-automata's search cache and rebuilds the lazy DFA from scratch. Fixing that (option A) is the top priority.

---

## 0. Conclusions (up front)

1. **The answer to "5x" changes unless you separate the metrics.**
   - In the **SQL microbenchmark** (`select regexp('\d+', TEXT)`, TEXT = 440 bytes, `tools/bench_compare.py`), 5x over sqlean is **impossible in principle**. The reason is the fixed cost described below: even if ours were a zero-cost engine, the ceiling is **about 1.3-2.2x** [estimate based on measurements].
   - For the **engine alone, long text, many matches, or no match**, 5x is not merely realistic but comfortably exceeded (measured headroom of 70-153x).
2. **The current 0.58x is not mainly because "Rust regex is slower than PCRE2".** The main cause is that `cached_regex()` does `clone()` on the `Regex` every time, and cloning in `regex-automata` rebuilds the search cache pool, so the lazy DFA is constructed from zero on every call (measured: for `\d+`, warm 53.5 ns → with clone 3,744 ns, **a 70x difference**). Fixing this (option A) is the top priority.
3. **`\d+` is expensive because of "construction", not "matching".** In HIR, `\d` is a Unicode class of about 60 ranges, which expands into an NFA over UTF-8 byte sequences and increases the number of DFA states (Dense DFA memory: `[0-9]+` is 204 B while `\d+` is 32,940 B, **161x** [measured]). Once warm, `\d+` runs at 53.5 ns, comparable to 64.7 ns for `[0-9]+`.

---

## 1. Measurement premises

- Benchmark definition: `TEXT = "The quick brown fox jumps over the lazy dog 0123456789 " * 8` (440 bytes, ASCII), `select regexp(?, ?)` with `('\d+', TEXT)`, 2,000 times.
- Both sides pay the same call fixed cost (Python + sqlite3 + rusqlite). The measured `select ?` is **about 2.0 µs/call** [measured].
- sqlean uses PCRE2's backtracking engine (no JIT). Rust `regex` is a linear-time NFA/DFA engine, so their worst-case guarantees differ.
- The ratio is `ours ops/s ÷ sqlean ops/s` (following the existing convention).

---

## 2. Current measurements

### 2.1 SQL level

| Case | ours ops/s | sqlean ops/s | Ratio | Source |
|---|---:|---:|---:|---|
| `regexp('\d+', TEXT 440B)` | 91,861 | 157,831 | **0.58x** | `docs/PERFORMANCE.md` |
| Same (re-measured, best of 5) | 89,415 | 245,607 | **0.36x** | This study [measured] |
| `regexp('\d+', TEXT 55B)` | 99,426 | 162,402 | 0.61x | This study [measured] |
| `regexp('\d+', TEXT 3,520B)` | 78,584 | 114,559 | 0.69x | This study [measured] |
| `regexp('\d+', TEXT 28,160B)` | 48,320 | 32,504 | **1.49x** | This study [measured] |

By pattern (TEXT 440B, best of 5) [measured]:

| Pattern | ours ops/s | sqlean ops/s | Ratio |
|---|---:|---:|---:|
| `\d+` | 91,580 | 174,721 | 0.52x |
| `[0-9]+` | 229,608 | 511,444 | 0.45x |
| `\w+` | 147,822 | 215,072 | 0.69x |
| `fox` (pure literal path) | 301,223 | 341,402 | 0.88x |
| `q[a-z]+` | 110,820 | 206,118 | 0.54x |
| `^The` | 108,677 | 536,207 | **0.20x** |
| `dog$` | 124,237 | 192,149 | 0.65x |
| `(?i)QUICK` | 94,355 | 497,822 | **0.19x** |

The longer the text, the more ours overtakes sqlean (1.49x at 28 KB), because ours scales linearly while PCRE2 backtracks, which makes both its constant factor and worst case heavy [one measured point + estimate]. **This is the direction in which to pursue 5x.**

### 2.2 Fixed cost (common to both)

| Expression | µs/call | Meaning |
|---|---:|---|
| `select ?` | 1.99-2.08 | Pure round trip with one parameter [measured] |
| `select starts_with_ci(?, ?)` | 2.85 | Floor for a Rust function with two text arguments [measured] |
| `select regexp('fox', ?)` | 3.32 | Floor for the literal path (`str::contains`) [measured] |

**The arithmetic of 5x**: against sqlean's measured 4.07 µs/call, 5x requires 0.81 µs/call. That is below the 2.0 µs fixed cost of `select ?`, so it is **impossible even with a negative-cost engine**. Even taking the 6.34 µs in `docs/PERFORMANCE.md` as the baseline, 5x is 1.27 µs/call, still below the ~2.85 µs floor for a two-argument function.

Ceiling (assuming ours' regex cost = 0):

| sqlean baseline | Ceiling ratio = sqlean time ÷ ours floor |
|---|---|
| Measured 4.07 µs | 4.07 / 2.85-3.32 = **1.23-1.43x** |
| Documented 6.34 µs | 6.34 / 2.85-3.32 = **1.91-2.22x** |

### 2.3 Engine alone (Rust, 440B ASCII text, 200k iterations, LTO release) [measured]

| Pattern | `regex::Regex` | Dense DFA | Lazy DFA |
|---|---:|---:|---:|
| `\d+` | 71.0 ns | 97.0 ns | 93.1 ns |
| `[0-9]+` | 63.1 ns | 92.6 ns | 86.5 ns |
| `\w+` | 42.8 ns | **17.8 ns** | 20.0 ns |
| `fox` | 42.0 ns | 21.8 ns | 23.2 ns |
| `q[a-z]+` | 58.5 ns | 31.5 ns | 23.4 ns |
| `^The` | 43.0 ns | 15.7 ns | 15.5 ns |
| `dog$` | 56.4 ns | 188.6 ns | **593.0 ns** |
| `(?i)QUICK` | 98.9 ns | 24.4 ns | 15.6 ns |
| Reference: `memchr(b'7')` | 6.5 ns | | |
| Reference: `str::contains("fox")` | 11.2 ns | | |

In other words, **a warm `is_match` is already 40-100 ns**. The room to gain 5x from here is limited; the real loss is throwing the cache away on every call.

### 2.4 Cloning discards the cache (the main cause of 0.58x)

In `regex-automata 0.4.19`, `meta::Regex` **creates a new cache pool on every `Clone`** (`regex-automata-0.4.19/src/meta/regex.rs:1980-1993`). The `Cache` (lazy DFA state) is independent per pool, so as long as `cached_regex()` returns `re.clone()`, the DFA state built last time is never used.

| Pattern | warm (reusing the same `Regex`) | `clone().is_match()` (equivalent to current text.rs) | Difference |
|---|---:|---:|---:|
| `\d+` | 53.5 ns | **3,744 ns** | **70x** |
| `\w+` | 48.0 ns | **7,337 ns** | **153x** |
| `[0-9]+` | 64.7 ns | 431.8 ns | 6.7x |
| `fox` | 42.5 ns | 401.4 ns | 9.4x |
| `^The` | 43.8 ns | 417.8 ns | 9.5x |

[measured]. Compilation itself is even more expensive: `Regex::new` takes 67.9 µs for `\d+`, 429 µs for `\w+`, 177 µs for `(?i)quick`, 20.6 µs for `a+` [measured]. The cache does work (`regex_is_valid('\w+')` takes 2.83 µs and does not compile [measured]), yet **only the search cache is discarded every time** in the current setup.

The same problem exists in `regex_extra.rs` (`cache_lookup(...).cloned()`, `src/modules/regex_extra.rs:52-57, 71-83`). The only exception is the TVF `regex_find_all`, where the cursor holds an `Option<Regex>` so it stays warm for the duration of the query (`regex_extra.rs:491-511`).

### 2.5 Cost decomposition [measured + estimated]

| Item | Cost | Status |
|---|---:|---|
| SQL/Python round trip | 2.0 µs | measured |
| Conversion/dispatch of two text arguments | +0.8 µs | measured (based on `starts_with_ci`) |
| Lazy DFA rebuild by clone, `\d+` | 3.7 µs (up to 7.3 µs equivalent in the DLL context) | measured (probe) / estimated (DLL) |
| Actual matching (warm) | 0.05-0.1 µs | measured |
| Residual (extra cost in the DLL context) | a few µs | estimated, needs re-measurement |

The total does not match the measured 10.2 µs, leaving a few µs unexplained. This is presumed to be the effect of pool creation, the allocator and frequency in the DLL context, but **the relative conclusions (clone dominates, fixed cost blocks 5x) are independently supported by each measurement**.

---

## 3. Why `\d+` is especially slow (from regex-syntax HIR)

Actual output of `regex_syntax::parse` (run during this study):

```
\d+      Repetition { min: 1, max: None, sub: Class({'0'..='9', '٠'..='٩', '۰'..='۹', '߀'..='߉',
         '०'..='९', '০'..='৯', ... }) }        ← debug output 1,195 chars, about 60 ranges
[0-9]+   Repetition { sub: Class({'0'..='9'}) }  ← 1 range
(?-u:\d) Repetition { sub: Class({0..=9}) }      ← byte class
\w+      Repetition { sub: Class({...}) }        ← debug output 14,149 chars, over a thousand ranges
(?i)quick Concat([Class({'Q','q'}), ..., Class({'K','k','K'})])  ← 2 cases per char + the Kelvin sign
```

1. **`\d` in HIR is `ClassUnicode`** (the whole Unicode Nd category), whereas ASCII `[0-9]` is 1 range. `\w` has over a thousand ranges.
2. **When converting to a Thompson NFA it is expanded into UTF-8 byte sequences.** A single range is split into several sequences of up to 4 bytes, and each sequence becomes a chain of NFA states. `\d` with about 60 ranges is hundreds of states, and `\w` is thousands. `[0-9]` needs only 1 state.
3. **The lazy DFA determinizes states on demand.** The number of DFA states is determined by subsets of NFA states, and Unicode classes generate a large number of "continuation states per UTF-8 lead byte". Measured Dense DFA sizes:

   | Pattern | Dense DFA memory |
   |---|---:|
   | `[0-9]+` | 204 B |
   | `fox` | 424 B |
   | `(?i)quick` | 2,504 B |
   | `\d+` | **32,940 B** |
   | `\p{Greek}+` | 14,484 B |
   | `\w+` | **342,452 B** |

   `\d+` is 161x `[0-9]+`, and `\w+` is 1,678x [measured].
4. **Once warm, the class itself is cheap**: `\d+` 53.5 ns versus `[0-9]+` 64.7 ns [measured]. What is slow is "building the states for the first time", and that happens on every call because of the clone.
5. Note: when the haystack is pure ASCII, non-ASCII digits are multi-byte in UTF-8, so `\d` matches exactly what `[0-9]` does. Likewise `\w` reduces to `[0-9A-Za-z_]` and `\s` to ASCII whitespace. **ASCII interpretation restricted to ASCII haystacks is semantically safe** (but applying `(?-u:...)` directly to user patterns is not acceptable, because it changes semantics, e.g. `.` becomes byte-wise).

---

## 4. Option catalog

Unless noted otherwise, expected speedup means "engine-level speedup over the current implementation [estimated]".

### Option A: Persist the search cache (stop cloning)

| Item | Content |
|---|---|
| Mechanism | Stop `cached_regex()` from cloning and returning `Regex`; instead hold a borrow of the `RefCell<HashMap<..>>` and run `with_regex(pattern, \|re\| re.is_match(..))`. Alternatively hold `regex_automata::meta::Regex` + a thread-local `Cache` and use `search_with`. For `regex_extra`, change the `Mutex` to thread-local and align `full_match` with the same caching policy. |
| Patterns helped | **All**. Especially Unicode classes (`\d`, `\w`), case-insensitive, and complex patterns. `\d+` has 70x and `\w+` 153x headroom [measured]. |
| Patterns not helped | Pure literals (already routed through `str::contains`, never reaching regex). |
| Expected speedup | Engine alone: 7-150x. SQL level: 1.3-2x (because of the fixed cost). Even more for long text, many matches, no match. |
| Risk | Low. Memory (the 64-entry cache cap already exists). `RefCell` re-entrancy cannot happen because `is_match` does not call back. Under multithreading, thread-local is correct and the Mutex contention disappears. |
| Implementation cost | **Small** (1-2 days + existing tests). |

### Option B: Pre-build a Dense DFA and turn `is_match` into a one-instruction loop

| Item | Content |
|---|---|
| Mechanism | Build a complete DFA once with `regex_automata::dfa::dense::Builder` and call `try_search_fwd`. A state transition is a single array lookup. |
| Patterns helped | Class-heavy, case-insensitive, anchored: `\w+` 2.4x, `(?i)` 4x, `^The` 2.7x, `fox` 1.9x [measured]. |
| Patterns not helped | `\d+` (0.73x: 97 vs 71 ns), `dog$` (0.3x: 189 vs 56 ns), capture enumeration (a DFA tracks positions only), huge classes (334 KB/DFA for `\w+`). |
| Expected speedup | 0.3-4x, median ~1.5x [based on measurements]. |
| Risk | Memory blowup, build time, exceeding the DFA size limit (build failure) → a fallback is mandatory. For huge classes like `\w+`, the lazy DFA is safer. |
| Implementation cost | **Medium** (3-5 days including the fallback). |

### Option C: Keep the Lazy DFA (hybrid) cache

| Item | Content |
|---|---|
| Mechanism | Hold `hybrid::dfa::DFA` + a thread-local `Cache` and call `try_search_fwd`. This is effectively explicit control over what the meta engine does internally. Nearly synonymous with option A, but you manage the cache's lifetime and size yourself. |
| Patterns helped | `\w+` 20 ns, `(?i)` 15.6 ns, `\d+` 93 ns, `^The` 15.5 ns [measured]. |
| Patterns not helped | `dog$` (593 ns; a trailing anchor is bad for a forward DFA). |
| Expected speedup | 1-4x (little extra after option A). |
| Risk | Low. Only cache size management. |
| Implementation cost | **Small-medium**. |

### Option D: One-pass DFA

| Item | Content |
|---|---|
| Mechanism | `dfa::onepass::DFA`. Each state has at most one transition, and capture positions can be tracked. The meta engine selects it automatically when one-pass is possible. |
| Patterns helped | Anchored patterns with one-pass structure (fixed shapes like `^(\w+)=(\w+)$`, `regex_full_match` family). |
| Patterns not helped | General unanchored searches, most patterns that are not one-pass. |
| Expected speedup | 1-2x [estimated]. May help capture-heavy functions. |
| Risk | Low. |
| Implementation cost | **Small** (when used explicitly). |

### Option E: Literal extraction + memchr prefilter

| Item | Content |
|---|---|
| Mechanism | Extract the set of literals that "must be present" from HIR, jump to candidate positions with `memchr`/`memchr2`/`memchr3` (Aho-Corasick for several), then verify with the main engine. Pure literals take the existing `contains` path. |
| Patterns helped | Those with a mandatory literal: `ERROR\d+`, `\w+@\w+`, `prefix.*suffix`, `fox\|dog`. |
| Patterns not helped | `\d+`, `\w+`, `.+` with no literal. |
| Expected speedup | 2-10x (more when candidates are rare) [estimated]. The 6.5 ns of `memchr` [measured] is the lower bound. |
| Risk | Low. False positives are safe but **false negatives are forbidden**. Take care with patterns that can match empty and with proving necessity under `(?i)`. |
| Implementation cost | **Medium** (correctness proof + tests). Small if you just let meta's prefilter do the work. |

### Option F: Hybrid (extend the existing literal path)

| Item | Content |
|---|---|
| Mechanism | Extend the existing `is_literal_pattern` and dispatch `^lit` → `starts_with`, `lit$` → `ends_with`, `^lit$` → `==`, single class + → a dedicated scan. |
| Patterns helped | Shapes common in practice (validation, prefix matching). |
| Patterns not helped | General complex patterns (fall back to the existing engine). |
| Expected speedup | 1.5-10x (only for matching shapes) [estimated]. |
| Risk | Low (decide conservatively and fall back when in doubt). |
| Implementation cost | **Small**. |

### Option G: Dedicated SIMD prefilter

| Item | Content |
|---|---|
| Mechanism | Scan the leading byte set (a 256-bit bitmap) or a small literal set with SIMD (SSE2/AVX2/NEON). Teddy-style multi-literal support is also possible. |
| Patterns helped | Those starting with a few fixed bytes/literals. |
| Patterns not helped | Those starting with any byte (`.*`) or a Unicode class. |
| Expected speedup | 1.2-3x [estimated] (`memchr` is already strong). |
| Risk | Medium: unsafe, CPU feature detection, portability (there is a WASM build), maintenance. |
| Implementation cost | **Large**. |

### Option H: Specialized engine per pattern kind

| Item | Content |
|---|---|
| Mechanism | Classify HIR: (1) pure literal, (2) single class +, (3) anchored validation shape, (4) other. Handle 1-3 with dedicated linear scanners and, for ASCII haystacks, fall back to ASCII interpretation. 4 uses the existing engine. |
| Patterns helped | `\d+`, `^\d+$`, `[A-Z]{2}\d{4}`, email-like, date-like. |
| Patterns not helped | General patterns. |
| Expected speedup | 5-50x for matching patterns at the engine level [estimated]. At the SQL level this compresses to 1.3-2x because of the fixed cost. |
| Risk | Medium: semantic equivalence (leftmost-first, empty matches, Unicode). Differential testing is mandatory. |
| Implementation cost | **Large** (1-2 weeks + fuzz/differential tests). |

### Option I: Call C's POSIX regex via FFI

| Item | Content |
|---|---|
| Mechanism | `regcomp`/`regexec` (libc). |
| Patterns helped | Almost none. POSIX ERE does not support `\d`, `\w`, non-greedy, lookbehind, `(?i)` or Unicode classes (`\d` is the character `d`). |
| Patterns not helped | Almost everything that SQL `regexp` does. |
| Expected speedup | Not comparable because of semantic mismatch (even if faster, worth less than 1x). |
| Risk | **High**: ReDoS with backtracking implementations (e.g. musl). The Windows CRT has no POSIX regex. Behavior differs between implementations. |
| Implementation cost | **Large** (extra-large if a separate implementation must be bundled for Windows). |
| Verdict | **Rejected**. |

### Option J: Call PCRE2 via FFI (identical to sqlean)

| Item | Content |
|---|---|
| Mechanism | Link the same PCRE2 as sqlean. |
| Patterns helped | Equivalent to sqlean. |
| Patterns not helped | Equivalent (the difference is only the wrapper). |
| Expected speedup | About 1x (same engine as the opponent). |
| Risk | **High**: ReDoS from backtracking, match/depth limits. |
| Implementation cost | **Large**. |
| Verdict | **Rejected** (does not solve 5x and loses safety). |

### Option K: Hyperscan (etc.)

| Item | Content |
|---|---|
| Mechanism | Intel's SIMD NFA/DFA hybrid. Multiple patterns at once, streaming. |
| Patterns helped | Literal-heavy, many simultaneous patterns, high throughput. |
| Patterns not helped | Capture enumeration (essentially group 0 only; SOM is limited), lookbehind and some lookahead, Unicode properties (limited), leftmost-first and empty-match enumeration semantics. |
| Expected speedup | 3-20x (throughput) [estimated]. |
| Risk | **High**: semantic mismatch (the biggest risk), AVX2 requirement, Windows builds, huge binaries, and the Intel version is unmaintained, having moved to the Vectorscan fork. |
| Implementation cost | **Extra-large**. |
| Verdict | **Rejected** (cannot preserve SQL function semantics). |

---

## 5. Comparison matrix

| Option | Main effect | Expected speedup | Semantic compatibility | ReDoS | Cost | Priority |
|---|---|---:|---|---|---|---|
| **A. Cache persistence** | All patterns, the single biggest factor | 7-150x (engine) / 1.3-2x (SQL) | ◎ | None | Small | **1 (mandatory)** |
| B. Dense DFA | Classes, `(?i)` | 0.3-4x | ◎ | None | Medium | 3 |
| C. Lazy DFA cache | Explicit control of A | 1-4x | ◎ | None | Small-medium | 2 |
| D. One-pass | Anchored captures | 1-2x | ◎ | None | Small | 4 |
| E. Literal + memchr | With literals | 2-10x | ◎ (proof of necessity) | None | Medium | 3 |
| F. Hybrid extension | Common shapes | 1.5-10x | ◎ | None | Small | 2 |
| G. SIMD prefilter | Leading byte only | 1.2-3x | ◎ | None | Large | 5 |
| H. Pattern specialization | Simple classes, validation shapes | 5-50x (when applicable) | △ (needs differential tests) | None | Large | 3 |
| I. POSIX FFI | — | ~0x | × | Yes | Large | Rejected |
| J. PCRE2 FFI | Same as sqlean | 1x | △ | Yes | Large | Rejected |
| K. Hyperscan | Throughput | 3-20x | × | None | Extra-large | Rejected |

---

## 6. Classification of the feasibility of 5x

### Impossible (for this metric)
- **5x over sqlean in the SQL microbenchmark `regexp('\d+', 440B)`**. The ceiling is 1.3-2.2x [estimate based on measurements]. The ~2 µs fixed cost dominates, and the 0.8-1.3 µs/call needed for 5x is below the function-call floor.
- "5x over the current state" in the same benchmark is also blocked by the boundary (current 10.9 µs → 2.2 µs is below the ~2.9 µs floor).

### Realistic (fully achievable)
- **Option A alone gives 1.3-2x at the SQL level** (0.58x → equivalent to 0.8-1.2x) [estimated].
- **5x or more for long text, many matches, no match, TVFs, count/replace.** At 28 KB we are already at 1.49x, and after the cache fix 5x+ is in sight [estimated].
- **At the engine level** there is already 70-153x headroom versus the clone path [measured].
- Options E (with literals) and F (common shapes) add 1.5-10x for individual cases.

### What does not contribute to 5x
- Options B/C/D alone give only 1-4x after option A. Without doing A first, the effect is invisible.
- I/J/K are rejected for semantic and safety reasons before speed even matters.

---

## 7. Recommended roadmap

- **Phase 0 (mandatory, prerequisite)**: option A. Change `cached_regex` in `text.rs` to a borrowing API without cloning, and make the `Mutex` in `regex_extra.rs` thread-local. Make `text_arg` a `Cow<str>` to trim unnecessary copies. This alone is expected to recover most of the 0.58x.
- **Phase 1**: option C (explicit cache management) and F (`^lit` / `lit$` / single class). Keep the warm lazy DFA for the `is_match` family.
- **Phase 2**: option E (mandatory-literal prefilter) and D (one-pass for anchored captures).
- **Phase 3**: option H (ASCII-specialized scanner). Only after differential tests and fuzzing are in place.
- **Rejected**: I, J, K.

---

## 8. Verification plan

1. **Benchmarks**: keep the regexp cases in `tools/bench_compare.py` and add:
   - Long text (3.5 KB / 28 KB / 1 MB)
   - No-match text
   - `regex_count`, `regex_replace`, `regex_captures_all`, `regex_find_all` TVF + LIMIT
   - Patterns: `\d+`, `[0-9]+`, `\w+`, `(?i)foo`, `^...$`, with literals
2. **Correctness**: in addition to the existing `cargo test` and `test/test_all.py`, a differential test over random UTF-8 strings × a pattern corpus asserting "old and new implementations produce exactly the same output" (`is_match`, the span sequence of `find_iter`, the group sequence of `captures`). There is a `fuzz/` directory, so add targets there.
3. **Semantic pitfalls**: leftmost-first, the empty-match repetition rule (`MatchSpans` reproduces it), and the equivalence of Unicode classes with the ASCII fast path.
4. **Safety**: confirm the new paths are linear time by doubling the input size (ReDoS regression).

---

## 9. Appendix: reproduction steps

- SQL level: `python tools/bench_compare.py` (requires `sqlite_everything.dll` and `sqlean.dll`).
- Engine alone: in a temporary directory put `regex = "=1.13.2"` and `regex-automata = { version = "=0.4.19", features = ["dfa-build", "dfa-search", "hybrid"] }`, and loop `Regex::is_match` / `dense::DFA::try_search_fwd` / `hybrid::dfa::DFA::try_search_fwd` 200k times.
- Clone reproduction: loop `let re = Regex::new(p)?; re.clone().is_match(&text)` (equivalent to the current text.rs).
- HIR: the `Debug` output of `regex_syntax::parse(p)`.
