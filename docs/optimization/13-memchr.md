# 13-memchr: Designing the application of memchr 2.8.4's SIMD techniques to text / csv / html

> **Overview (English summary).** This document studies how the SIMD techniques used inside the `memchr` crate (version 2.8.4) can be applied to three of this project's scanning modules: `text`, `csv_text`, and `html_dom`. The conclusion is that the most valuable thing to borrow is the *structure* (vector-width main loop, overlapping tail load, deferred movemask, anchor-based prefiltering, runtime dispatch with length thresholds, and an ISA-independent mask abstraction) rather than any single instruction. Ten concrete proposals (P1-P10) are derived, the top priority being P1: an AVX2 set-classification rewrite of `csv_text::scan_special`. All speedup numbers in this document are **estimates** (see the note below), not measurements.

> Status: design proposal (not implemented)
> Targets: `src/modules/text.rs`, `src/modules/csv_text.rs`, `src/modules/html_dom.rs`
> Related: `docs/optimization/05-text.md` (existing SWAR/AVX2 design), `docs/optimization/08-architecture.md` (dispatch), `docs/optimization/09-profiling.md` (measurement), `docs/optimization/00-SUMMARY.md` (the mathematical 5x ceiling)
> Reference implementation: memchr 2.8.4 (`C:\Users\Administrator\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\memchr-2.8.4`)
> **About the numbers**: every speedup factor, day estimate, and LOC figure in this document is an **estimate**, not a measurement. The only measured numbers live in `docs/PERFORMANCE.md`. Assume each speedup carries roughly ±50% uncertainty.

---

## 0. Summary

- What is worth importing from memchr is not the individual instructions but the **structure**:
  1. **Run the main body at full vector width and absorb the edges with overlapping loads** (minimize the scalar tail).
  2. **For multiple needles, OR the comparison results first and movemask afterwards** (deferred movemask).
  3. **Narrow candidates with an anchor (a rare byte), then verify only those candidates** (packed pair).
  4. **Use runtime dispatch plus a length threshold** so "short inputs never touch the vector path".
  5. **Abstract the mask representation so it is ISA-independent** (MoveMask).
- This document does not copy memchr verbatim; it **improves** on it in these respects:
  - memchr stops at 1/2/3 needles (beyond that it recommends a `[bool; 256]` table or a scalar loop), but this design uses a two-table `pshufb` nibble classifier to detect **up to 8 needles in a single pass**.
  - Every proposal applies a mask design that **explicitly excludes UTF-8 continuation bytes** (`hi[8..16] = 0`, i.e. the `(b & 0xC0) == 0x80` continuation-byte test).
  - **Overlapping-tail bit masks** are applied to all existing scanners, eliminating the scalar tail.
  - **Thresholds** are tabulated under the assumption that each one is fixed by measurement per function.
- There are 10 proposals across 3 files. Total **3-4 weeks (estimate, one person)**. Top priority: **P1: `scan_special` in csv_text**.

---

## 1. Techniques in memchr 2.8.4

### 1.1 Layer structure

memchr is organized into five layers: "public API → arch facade → ISA implementation → generic vector loop → vector-type abstraction." This separation is almost identical in shape to the AVX2 module design in this project's `text.rs`, so the structure itself is a useful reference even if no code is copied.

| Layer | File | Role |
|---|---|---|
| Public API | `src/memchr.rs`, `src/lib.rs` | `memchr`, `memchr2`, `memchr3`, `count`, `iter`, etc. |
| arch facade | `src/arch/x86_64/memchr.rs` | Runtime dispatch (ifunc macro) |
| ISA shell | `src/arch/x86_64/avx2/memchr.rs`, `.../sse2/memchr.rs` | Chooses AVX2/SSE2/one-byte based on length |
| Generic vector loop | `src/arch/generic/memchr.rs` | The actual body: aligned loads, 4x unroll, tail handling |
| Vector-type abstraction | `src/vector.rs` | `Vector` / `CmpEq` / `MoveMask` |

The point of this layering is that the algorithm (the generic loop) is written once against an abstract vector type, while each ISA only supplies the primitives. That keeps the algorithm portable and testable, which is exactly the property this project wants for `text.rs`.

### 1.2 The basic shape: broadcast / compare / movemask

The comment at `src/arch/generic/memchr.rs` L18-48 captures the essence in pseudocode. Condensed to 128 bits, it is:

```
needle = splat(n1)                        # n1 in every byte
while i <= len - 16:
    chunk = load(haystack[i..i+16])
    eqs   = cmpeq(needle, chunk)           # matching byte -> 0xFF, others -> 0x00
    mask  = movemask(eqs)                 # bit i = most significant bit of byte i
    if mask != 0:
        return i + trailing_zeros(mask)    # lowest matching position
    i += 16
# remainder one byte at a time
```

On x86 these correspond to `_mm256_set1_epi8` (broadcast), `_mm256_cmpeq_epi8`, and `_mm256_movemask_epi8` (`src/vector.rs` L220-312). Why it is fast: one 16- or 32-byte compare processes a whole chunk at once, and `movemask` compresses "which lanes matched" into a single integer, so the code only branches once per chunk instead of once per byte.

### 1.3 Word-at-a-time zero-byte detection (portable fallback)

For environments without vector instructions, memchr has a SWAR implementation that treats a `usize` as a vector of 8-bit lanes. From `src/arch/all/memchr.rs` L877-884:

```rust
fn has_zero_byte(x: usize) -> bool {
    const LO: usize = splat(0x01);
    const HI: usize = splat(0x80);
    (x.wrapping_sub(LO) & !x & HI) != 0
}
```

The borrow from `x - 0x01..` sets the high bit of each zero byte, `& !x` keeps only bytes that were originally zero, and `& HI` narrows to the high bit. The main body advances two words at a time with `LOOP_BYTES = 2 * USIZE_BYTES` (L42), following the skeleton: one unaligned leading word → aligned loop → remainder byte by byte (L127-171). This is the same expression used in this project's `text.rs` L74-76 `zero_byte_mask` and `csv_text.rs` L65-68 `byte_match_mask`.

**Difference to be aware of**: this expression produces a false positive for a `0x01` immediately following a zero. That is harmless for a search that only uses the lowest set bit (any false positive is always at a higher position than the real zero), but it **cannot be used to count all matches**. That is why `text.rs`'s `count_byte` (L140-157) uses a stricter variant:

```
t = (x & 0x7f..) + 0x7f..;
!(t | x | 0x7f..) & 0x80..
```

memchr likewise uses a dedicated routine for `count` (`movemask().count_ones()`) (`src/arch/generic/memchr.rs` L349-401). This separation between "a cheap mask for searching" and "a strict mask for counting" is a design decision that should be preserved.

### 1.4 Alignment and tail (most important)

The core is the comment at `src/arch/generic/memchr.rs` L52-77 and the implementation at L143-230. The steps:

1. Search the **leading unaligned chunk** once (`start` has unknown alignment).
2. **Advance to the aligned position**: `cur = start + (V::BYTES - (start as usize & V::ALIGN))`. From here on, loads are aligned.
3. **The main body compares four vectors at a time** (`LOOP_SIZE = 4 * V::BYTES`, L107), ORs the results, and tests **once** whether "the mask could be non-zero". Only on a hit does it extract each vector's movemask in order (L171-207).
4. **The remainder is handled one vector at a time** with unaligned loads (L212-218).
5. **Finally an overlapping load from `end - V::BYTES`** is performed (L223-228). The trailing bytes overlap the previous load, but the overlapping region is known to contain no match, so it is safe.

The mask that distinguishes the overlapping region from "already scanned" is `MoveMask::all_zeros_except_least_significant(overlap)` (`src/vector.rs` L96-122, implementation L154-157), with a usage example on the packed-pair side at `src/arch/generic/packedpair.rs` L138-144. **This one technique alone eliminates "the 31-byte scalar tail,"** so it has the highest value of anything to apply.

Why the overlapping load works: after processing whole vectors, the leftover is shorter than one vector. Instead of handling it byte by byte, you load one more full vector ending exactly at the buffer end. Some bytes were already scanned, but you mask out those bit positions, so only the genuinely new bytes can produce a match.

### 1.5 Detecting multiple needles at once

`One` / `Two` / `Three` target 1/2/3 bytes respectively. The body ORs each vector's `cmpeq` into a single mask, and only when there is a hit does it OR the individual masks and take the lowest set bit (`src/arch/generic/memchr.rs` L525-545, etc.). The `Two`/`Three` unroll is two vectors (`LOOP_SIZE = 2 * V::BYTES`).

memchr itself says that "three bytes is the point of diminishing returns; beyond that, a `[bool; 256]` array or a different strategy is better" (`src/arch/x86_64/avx2/memchr.rs` L16-20). This design extends beyond that limit with `pshufb` classification (P1 in section 3.1).

### 1.6 packed pair (substring prefilter)

From `src/arch/all/packedpair/mod.rs` and `src/arch/generic/packedpair.rs`:

- Choose **two highly predictive bytes** from the needle. The default is a frequency rank from `DefaultFrequencyRank` (`src/arch/all/packedpair/mod.rs` L149-197, L249-338), which picks the rarest pair of bytes.
- For each 32B block, load the block at two shift positions, take the **AND** of the `cmpeq` results, then `movemask`. Because it is an AND, false positives are few.
- For each candidate bit set in the mask, verify fully with `memcmp` (`src/arch/generic/packedpair.rs` L238-255).
- It has a clear lower bound, `min_haystack_len = max(needle.len(), max(index1, index2) + V::BYTES)` (L55-57).
- The tail uses the same overlapping load plus mask (L138-144).

This embodies the general principle "before searching, narrow candidates with a cheap predicate," which applies directly to HTML's `</tag` search (P3 in section 3.3).

### 1.7 memmem selection and thresholds

`src/memmem/searcher.rs` picks an implementation based on needle length:

- **2..=32 bytes**: use packed-pair search directly (`do_packed_search`, L994-1027). With long needles the candidates multiply and `memcmp` dominates, turning the worst case into a product; capping at 32 preserves linearity.
- Otherwise: Two-Way plus a prefilter.
- Very short haystacks: Rabin-Karp.
- **Reverse search is not SIMD-ized** (Two-Way only, L446-457). The comments state this is a deliberate choice with a clear reason.

### 1.8 Runtime dispatch

The `unsafe_ifunc!` macro at `src/arch/x86_64/memchr.rs` L58-120:

- Initialize an `AtomicPtr<()>` with a detection function; on the first call, store the function pointer for AVX2/SSE2/fallback.
- Subsequent calls go straight through the stored pointer without re-running CPU detection.

Also, the facade's `find_raw` (L179-219) does **not** have `#[target_feature]`. Adding it would prevent inlining into the caller and lose the benefit of handling short haystacks in generic code (comment at L206-217). **"Put `target_feature` only on the hot inner function and keep the outer function inlinable"** is the same policy as this project's `text.rs` L494-514.

### 1.9 MoveMask abstraction and ISA differences

`MoveMask` at `src/vector.rs` L96-122 abstracts "how a mask is represented":

- x86 / wasm: one bit per byte (`SensibleMoveMask`).
- aarch64 NEON: there is no movemask instruction, so it builds a 4-bit-spaced mask with `vshrn_n_u16(..., 4)` + `& 0x8888...` (L349-395). Consequently `first_offset` is `trailing_zeros >> 2` (L458-489).
- `movemask_will_have_non_zero` on NEON uses `vpmaxq_u8` to decide non-zeroness first, and only generates the real mask on a hit (L384-395).

Separating "extract the position" from "decide whether any exists" is a shape that AVX2 can achieve with `_mm256_testz_si256`.

### 1.10 Wrap-up: technique → implication for this design

| memchr technique | Source file | Implication for this project |
|---|---|---|
| Vector body + overlapping tail | `arch/generic/memchr.rs` L163-229 | Eliminate the scalar tail in all scanners |
| 4x unroll + OR + deferred movemask | same L107, L171-207 | Reduce `find_any3` to one movemask per block |
| 1/2/3 needles | `arch/x86_64/avx2/memchr.rs` | Extend to 8 needles with `pshufb` |
| packed pair | `arch/all/packedpair/mod.rs`, `arch/generic/packedpair.rs` | Turn `</tag` into an anchor + verification |
| ifunc | `arch/x86_64/memchr.rs` L58- | Hoist dispatch out of loops into a scanner struct |
| MoveMask abstraction | `vector.rs` L96-122 | Absorb ISA differences; future NEON/wasm |
| Length-based fallback | `arch/x86_64/avx2/memchr.rs` L188-199 | Basis for threshold design (32/16 bytes) |
| Dedicated count routine | `arch/generic/memchr.rs` L349-401 | `count_byte` / `split_part` |

---

## 2. Current-state analysis

### 2.1 `src/modules/text.rs`

| Function / area | Lines | Current state | Bottleneck |
|---|---|---|---|
| SWAR helpers | 54-157 | `zero_byte_mask` (74), `load8` (84), `find_byte` (96), `find_any3` (115), `count_byte` (145) | Fixed 8 B per iteration. No unroll, alignment, or overlapping tail. Multi-needle builds a mask per needle |
| AVX2 module | 170-491 | `ascii_run_len` (182), `ascii_lowercase` (203), `escape_like` (235), `common_prefix_len` (300), `common_suffix_len` (339), `lev_dp` (411) | x86 only. `escape_like` is two-pass. prefix/suffix tails are byte by byte |
| Dispatch | 494-514, 517-529 | `is_x86_feature_detected!` + length threshold on every call | Repeated in a loop, the branches add up |
| `char_offset` | 859-892 | Counts non-continuation bytes with SWAR | 8 B per iteration. No AVX2 |
| `truncate` | 895-913 | ASCII prefix → `char_offset` | Depends on `char_offset` |
| `split_part` / `split_part_byte` | 1067-1170 | Single-byte delimiter repeats `find_byte` | Pays the prologue per delimiter |
| `common_prefix_len` / `common_suffix_len` | 1268-1345 | AVX2 (32 B) + SWAR fallback | The 31 B tail is byte by byte |
| `escape_like` | 1939-1977 | AVX2 is two-pass (count → copy) | Two memory passes, two mask generations |

The existing AVX2 is shaped as "close the loop inside a single `target_feature` function" (L234-293, 300-370), which is the same idea as memchr's facade design. What is missing is (a) AVX2 for simple byte search, (b) overlapping tails, (c) set classification for multiple needles, and (d) continuation-byte awareness.

### 2.2 `src/modules/csv_text.rs`

| Function / area | Lines | Current state | Bottleneck |
|---|---|---|---|
| `byte_match_mask` | 53-68 | SWAR zero-byte detection | Has false positives (usable only for the lowest bit) |
| `scan_special` | 70-107 | 4 B scalar run-up → 8 B SWAR → scalar tail. ORs a mask per needle | 8 B per iteration. With N=4, four mask generations. Many branches |
| `parse_record` | 157-270 | Counts `,`/`"` byte by byte at the start (166-172). `scan_special` inside the quote loop (255/257) | Count pass + scan pass |
| `parse_records` | 278-... | Fast path (284-306) and quoted path (317-...). `scan_special` in 6 places | Same |
| `csv_escape` | 425-... | `scan_special` + `find('"')` loop | Same |
| `csv_row_count` | 499-... | One-byte state machine + `scan_special` (539/541) | Same |
| `csv_detect_delimiter` | 661-694 | One-byte state machine + counting 4 candidates | Branches |
| `csv_columns_count` | 731-... | One-byte state machine + `scan_special` (774/776) | Same |
| `push_json_string` | 600-630 | `match` on every byte | Branch per byte |
| `tsv_escape` | 799-815 | `find(|c| matches!(...))` char closure | Char decoding |

**Important point**: `csv_text` cannot depend on the `text` feature (modules are gated independently, `src/modules/mod.rs` L39-40). That is why the SWAR code is duplicated between `text.rs` and `csv_text.rs`. Any improvement must therefore live in a shared module (section 3.0).

### 2.3 `src/modules/html_dom.rs`

| Function / area | Lines | Current state | Bottleneck |
|---|---|---|---|
| `Scanner::next` | 98-124 | `rest.find('<')` (std's memchr equivalent) | Already memchr-class. Fast |
| `markup` | 128-203 | `find("-->")`, `find("]]>")`, `find_tag_end`, char predicates for name boundaries | Mostly string finds; not bad |
| `find_tag_end` | 216-233 | `char_indices` + a quote state machine byte by byte | **Largest bottleneck.** The longer the tag/attributes, the more it matters |
| `find_declaration_end` | 237-257 | `char_indices` + quotes + bracket depth | Same (DOCTYPE internal subset) |
| `find_ci` | 260-273 | `char_indices` at every position + windowed `eq_ignore_ascii_case` | **O(n·m)**. Compares m bytes at every position |
| `find_close_tag` | 277-295 | Repeats `find_ci` while advancing one char at a time | Re-scans on mismatch |
| `parse_attrs` | 637-694 | char-predicate `find` + `trim` + per-attribute `to_ascii_lowercase` allocation | Number of attributes × allocations |
| `decode_entities` | 706-727 | `find('&')` + `find(';')` | Already memchr-class |
| `collapse_ws` | 759-761 | `split_whitespace` → `Vec` → `join` | Two allocations |

`Scanner::next`'s `<` search is already fast because std's `str::find(char)` uses a memchr equivalent internally. **The real bottlenecks are the `find_tag_end` state machine and the O(n·m) re-scan in `find_ci`.**

### 2.4 Observations common to all three files

1. SWAR is duplicated across the three files (because of feature separation).
2. Every scan restart pays the prologue (threshold check, mask setup, branches).
3. Multi-needle does not scale past 3-4 (mask generation grows linearly).
4. The tail is almost always scalar (a loss of up to 7 B / 31 B).
5. UTF-8 boundary handling is ad hoc (just `is_char_boundary` stepping back).

---

## 3. Improvement proposals

### 3.0 Shared design: a feature-independent scanning module

**Goal**: stop duplicating the same SWAR/SIMD across three files. To respect the constraint that `csv_text` / `html_dom` must build even without the `text` feature (`src/modules/mod.rs`), the new module lives in a **core that belongs to no feature**.

**Placement proposal**: `src/scan.rs` (or `src/modules/scan_util.rs` registered unconditionally in `mod.rs`). Contents:

```rust
// Always compiled. No extern crate additions.
pub(crate) struct Needle1 { needle: u8 }
pub(crate) struct Needle3 { needles: [u8; 3] }
pub(crate) struct ByteSet<const N: usize> { lo: [u8; 16], hi: [u8; 16] } // N <= 8

impl<const N: usize> ByteSet<N> {
    pub(crate) fn new(needles: [u8; N]) -> Self; // build lo/hi tables (cheap, could be per call)
    pub(crate) fn find(&self, hay: &[u8], from: usize) -> usize; // match position or hay.len()
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx2 { /* only inner functions with target_feature(enable="avx2") */ }

// SWAR/scalar always compiled: oracle and non-x86 fallback
fn find_swar<...>(...) -> usize;
fn find_scalar<...>(...) -> usize;
```

**Principles**:
- Always keep one scalar implementation as an oracle (compare all branches in tests).
- Confine `unsafe` to the `avx2` module; the public function is a safe API.
- Below the threshold it falls back to scalar, so short SQL strings run at the same speed as today.
- Add no new crate dependency (this is **not** a request to depend on memchr; only the technique is borrowed).

In what follows, every proposal except P1 assumes "(after the scan module is introduced)".

---

### P1: csv `scan_special` → AVX2 set classification + overlapping tail + threshold

**Target functions**: `src/modules/csv_text.rs::scan_special` (L70-107) and all callers (parse_record L255/257, parse_records L284/299/401/403, csv_escape L427, csv_row_count L539/541, csv_columns_count L774/776).

**How it works**:
- If the input length `bytes.len() - from < 32`, fall back to the current scalar path. Drop the 4 B scalar run-up (L81-87) (memchr also avoids vectors below 32; `arch/x86_64/avx2/memchr.rs` L188-199).
- AVX2 block (32 B):
  - `N <= 3`: OR the `cmpeq` results (same as memchr's `Two`/`Three`).
  - `N >= 4`: `pshufb` nibble classification. Assign bit `1 << k` to each needle `k`, with
    `lo[l] = OR_{n: n & 15 == l} 1 << k`, `hi[h] = OR_{n: n >> 4 == h} 1 << k`.
    Then set **`hi[8..16] = 0`** so that non-ASCII bytes (including UTF-8 continuation bytes 0x80-0xBF) can never match.
  - `m = !movemask(cmpeq(shuffle(lo, v & 0x0F) & shuffle(hi, (v >> 4) & 0x0F), zero))`
  - Decide "any match?" first with `_mm256_testz_si256(x, x)`; only generate the movemask for blocks that have a candidate.
- **Overlapping tail**: even when fewer than 32 B remain, read one block starting at `len - 32` and mask out the already-scanned part with `!((1 << overlap) - 1)` (same as memchr `arch/generic/memchr.rs` L219-228 and `arch/generic/packedpair.rs` L138-144).
- The return value stays as today: "match position or `bytes.len()`".

Why it is fast: the current code advances 8 B per iteration and generates one mask per needle, so with N=4 that is four mask generations for every 8 bytes. The new code advances 32 B per iteration and classifies all needles with two `pshufb` lookups and one compare, i.e. the per-byte cost drops by roughly an order of magnitude before memory bandwidth becomes the limit.

**Expected speedup** (**estimate**): in-module 2-4x (long unquoted rows, N=4). Rows dense with quotes 1.2-2x. End-to-end on a 1 MB CSV 1.5-2.5x. Rows under 32 B 1.0x. The theoretical figure is "8 B/iteration × 4 needles" → "32 B/iteration × 1 classification" = 8-16x, but memory-boundedness and branches bring it down to 2-4x.

**Risks**:
- `unsafe` AVX2. The overlapping tail reads before `from` and could return a match below `from` → masking is mandatory.
- `pshufb` returns 0 when the index's high bit is set. `v >> 4` is a 16-bit shift that mixes in the neighbouring byte, so it must be stripped with `& 0x0F`.
- Bit assignment tops out at 8 needles. Assert `const N <= 8` at compile time.
- Allowing non-ASCII matches would break UTF-8 boundaries → pin `hi[8..16] = 0` with tests (verify across all 256 bytes × `N` sets).
- On aarch64/wasm, keep the old code via `cfg`.

**Implementation cost**: about 120 LOC + about 80 LOC of tests, 0.5-1 person-day.

---

### P2: html `find_tag_end` / `find_declaration_end` → anchor + SIMD state machine

**Target functions**: `src/modules/html_dom.rs::find_tag_end` (L216-233), `find_declaration_end` (L237-257). Callers are `Scanner::markup` L154/161/172/184.

**How it works**:
- `find_tag_end`: scan the set `{'>', '"', '\''}` with P1's classifier (N=3).
  - `'>'` hit → outside quotes, return immediately.
  - `'"'` / `'\''` hit → jump to the same quote with `find_byte` (the AVX2 version from P4). A `'>'` inside quotes is skipped naturally.
- `find_declaration_end`: classify the set `{'>', '"', '\'', '[', ']'}` (N=5). Update the state (quote, bracket depth) **only on a hit**. `<!DOCTYPE html>` finishes in one block.
- Tag-name boundaries (L169, L188) stay scalar because names are short (a few bytes); treat them as being below the threshold of 32.
- The tail is an overlapping load + mask. Returned positions are limited to `from` and later.

Why it is fast: the current loop inspects each byte through `char_indices` and a branchy state machine, so its cost is proportional to the byte count with a heavy constant. Classifying 32 bytes at once means the state machine only runs when a byte that actually matters appears; ordinary tag body bytes are skipped a block at a time.

**Expected speedup** (**estimate**): 3-8x on long tags/attributes (SVG, data URIs, inline script attributes containing JSON-LD). 1.2-2x on whole ordinary HTML documents (`html_text`). Short tags only → below threshold → scalar → 1.0x.

**Risks**:
- Preserve the current semantics exactly: quotes are only `'"'` and `'\''`, closing uses the same character, an unclosed quote runs to the end.
- All special bytes are ASCII, so the return value is always on a char boundary. Even if a continuation byte is loaded, the comparison targets are ASCII, so no false match occurs (guaranteed by the classifier's `hi[8..16] = 0`).
- Building the 5-needle classification table per tag would lose; build it once as `const`/`static`, or make `ByteSet::new` a `const fn` so it becomes a compile-time constant.
- Overlapping-tail masking. Computing bit positions when `from` is non-zero.

**Implementation cost**: about 150 LOC + about 100 LOC of tests, 1 person-day.

---

### P3: html `find_ci` / `find_close_tag` → anchored preprocessing (packed-pair style)

**Target functions**: `find_ci` (L260-273), `find_close_tag` (L277-295).

**How it works**:
- `find_ci(haystack, needle)`: anchor on the needle's first byte. If it is ASCII, search for the two case variants with `find_byte2` (a case-insensitive anchor) and verify the window at each candidate with `eq_ignore_ascii_case`. If the needle's first byte is non-ASCII, fall back to the current `char_indices`.
- `find_close_tag`: the needle is `"</name"`. The anchor is the leading `'<'`. Because `'<'` is rare in HTML text, even huge script/style bodies yield few candidates. At each candidate, compare a needle-length window with `eq_ignore_ascii_case` and check, as today, that the following byte is `'>'` / `'/'` / whitespace. On mismatch, set `from = pos + 1`.
- This is a reduced form of packed pair (`arch/all/packedpair/mod.rs` L149-197, `arch/generic/packedpair.rs` L238-255): "narrow candidates with a rare byte, then memcmp only the candidates." No frequency table is needed; the structural anchor `'<'` suffices.

Why it is fast: the current `find_ci` re-compares `m` bytes at every position, and `find_close_tag` restarts that from each successive character, giving O(n·m) with a char-decoding constant on top. Anchoring turns it into a cheap scan for a rare byte plus a handful of full comparisons, i.e. close to O(n + hits·m).

**Expected speedup** (**estimate**): 5-20x on documents with large script/style. 1.2-1.6x for `html_title` / `html_text` on ordinary documents. The longer the needle `m`, the more it helps (the current code compares m bytes at every position plus char decoding).

**Risks**:
- `eq_ignore_ascii_case` semantics: fold case only for ASCII, compare non-ASCII byte-exactly. The `str` and `[u8]` versions agree.
- The current `find_ci` skips a position with `None` when `haystack.get(i..i+n)` is not on a boundary. If the needle is ASCII-only this is equivalent to a byte compare (non-ASCII inside the window always mismatches). But if the **needle may contain non-ASCII**, keep the current fallback.
- Ensure `from` is on a char boundary (the caller guarantees this via `self.pos` or `html[from..]`).
- Early exit when `'<'` does not appear at all.

**Implementation cost**: about 60 LOC + about 40 LOC of tests, 0.5 person-day.

---

### P4: text `find_byte` / `find_any3` / `count_byte` → AVX2 scanner + deferred movemask + 4x unroll

**Target functions**: `find_byte` (L96-112), `find_any3` (L115-138), `count_byte` (L145-157). Consumers: `strip_html` (L980/1026/1033), `escape_like_swar` (L1961/1968), `split_part_byte` (L1121/1158/1166).

**How it works**:
- Build a `struct ByteScan { needle: u8, avx2: bool }` once and share it across searches (hoisting the per-call `is_x86_feature_detected!`).
- AVX2 `find_byte`: the same skeleton as memchr `arch/generic/memchr.rs` L163-229.
  - One unaligned leading block → aligned main loop over 4×32 B (`LOOP_SIZE = 4 * V::BYTES`).
  - OR the four vectors' `cmpeq` → test in bulk with `_mm256_testz_si256` → extract each `movemask` in order only on a hit.
  - Remaining 32 B units unaligned → finally an overlapping load from `len - 32` + mask.
- `find_any3`: OR of three `cmpeq`. On a hit, OR the masks and take `trailing_zeros`. Which needle matched is decided by reading `bytes[pos]` (same as today).
- `count_byte`: accumulate `movemask(cmpeq).count_ones()` per 32 B (same as memchr `arch/generic/memchr.rs` L382-385).
- Threshold 32 B. Keep SWAR as the aarch64/wasm fallback.

**Expected speedup** (**estimate**): `find_byte` / `find_any3` on long inputs 2-4x, `count_byte` 2-4x. `strip_html` on long inputs 1.3-2x, `split_part` (large n) 1.2-2x. Short inputs 1.0x.

**Risks**:
- `unsafe` AVX2. The invariants of mask, tail, and first-match.
- `find_byte`/`find_any3` must still guarantee "lowest bit = a true match" under classification (the same holds for the ORed mask).
- Do not break the non-x86 `cfg`.

**Implementation cost**: about 200 LOC + about 120 LOC of tests, 1-1.5 person-days.

---

### P5: text `common_prefix_len` / `common_suffix_len` tail → overlapping load + mask

**Target functions**: the AVX2 versions `common_prefix_len` (L300-332), `common_suffix_len` (L339-370), and the SWAR versions (L1280-1345).

**How it works**:
- After the main loop, when `i < max`, read the last 32 B starting at `start = max - 32` (assuming max ≥ 32).
- prefix: `overlap = i - start` is the known match length. Force the low bits to "match" with `m |= (1 << overlap) - 1` and interpret only the mismatch bits.
- suffix: the known matches are at the end (high bits of the mask), so `m |= u32::MAX << overlap`.
- Boundary rounding (stepping back with `is_char_boundary`) stays as is.

**Expected speedup** (**estimate**): up to 2x for 32-64 B inputs, 1.1-1.3x for long inputs. Over whole `levenshtein`, 1.02-1.1x (the DP dominates).

**Risks**: low. Only do the overlapping load when max ≥ 32. Preserve the boundary-rounding invariant (`i <= max`).

**Implementation cost**: about 60 LOC, 0.5 person-day.

---

### P6: text `char_offset` → AVX2 continuation-byte mask

**Target functions**: `char_offset` (L859-892), consumer `truncate` (L895-913).

**How it works**:
- Per 32 B: `cont = movemask(cmpeq(v & 0xC0, 0x80))`.
- lead count = `32 - cont.count_ones()`.
- Only in the block where `count + leads > n`, use the existing byte loop to find the n-th lead.
- Remainder scalar.

**Expected speedup** (**estimate**): 2-4x on long Japanese/emoji strings. `truncate` end-to-end on 4 KB of Japanese 1.5-3x. ASCII stays at 1.0x through the existing fast path.

**Risks**: low. Preserve the `b & 0xC0 != 0x80` semantics. Return only lead-byte positions.

**Implementation cost**: about 70 LOC, 0.5 person-day.

---

### P7: text `escape_like` single-pass

**Target functions**: `escape_like` (L1939-1950) and the AVX2 version (L235-293).

**How it works**:
- Today it is two passes: "count special characters" → "copy".
- Merge into one pass: take a mask per 32 B block, and at hit positions `push_str` the span + insert `\\`.
- Reserve capacity `s.len() + s.len() / 8` up front (at most one reallocation).
- For sparse special characters a single pass wins. For dense ones the counting pass may have helped, so also propose an "adaptive" variant that samples the density of the first few blocks and switches to two passes.

**Expected speedup** (**estimate**): 1.2-1.8x (dense specials), 1.05-1.2x (sparse). End-to-end 1.0-1.5x.

**Risks**: capacity estimate, UTF-8 (specials are ASCII only), semantics of the existing tests. If measurement shows a regression, switch by threshold.

**Implementation cost**: about 50 LOC, 0.5 person-day.

---

### P8: text `split_part_byte` → block-wise popcount skipping

**Target functions**: `split_part_byte` (L1118-1170).

**How it works**:
- Positive `n`: count the delimiters in a 32 B block with `movemask(...).count_ones()`, and if `idx >= count`, skip the whole block (`idx -= count`).
- Only in the last block, locate the position with bit tricks (`m &= m - 1` repeated idx times).
- Negative `n`: get the total with the AVX2 `count_byte`, then `rfind` from the end.

**Expected speedup** (**estimate**): 1.5-3x when delimiters are dense and `n` is large. 1.0-1.5x for small `n`.

**Risks**: low. Index arithmetic only.

**Implementation cost**: about 40 LOC, 0.25 person-day.

---

### P9: html details (`parse_attrs` / `decode_entities` / `collapse_ws`)

**Target functions**: `parse_attrs` (L637-694), `decode_entities` (L706-727), `collapse_ws` (L759-761).

**How it works**:
- `parse_attrs`: find the name terminator with a byte-set search over "whitespace / `=` / `/`". Jump over quoted values with `find_byte(q)`. Allocate for `to_ascii_lowercase` only when uppercase is present.
- `decode_entities`: the `'&'` and `';'` finds are already memchr-class, so the change is minor (expected 1.0-1.1x). Low priority.
- `collapse_ws`: replace the two allocations of `split_whitespace` → `Vec` → `join` with a single pass into one `String`.

**Expected speedup** (**estimate**): 1.3-2x on attribute-heavy documents, `collapse_ws` 1.5-2x plus fewer allocations.

**Risks**: low. Preserve the leniency of attribute parsing (no quotes, no value, stray characters).

**Implementation cost**: about 80 LOC, 0.5 person-day.

---

### P10: other csv scanning loops (`push_json_string` / `csv_detect_delimiter` / `tsv_escape`)

**Target functions**: `push_json_string` (L600-630), `csv_detect_delimiter` (L661-694), `tsv_escape` (L799-815).

**How it works**:
- `push_json_string`: scan the escape target set `{'"', '\\', 0x00-0x1F}` with the classifier and copy spans. Today it matches byte by byte. Control characters are "the 0x00-0x1F range", so express the control class in the `hi` table.
- `csv_detect_delimiter`: classify the set `{'"', ',', ';', '\t', '|'}` and update the quote state only on a hit.
- `tsv_escape`: replace the char closure `find(|c| matches!(...))` with a byte scan `find_any3(b'\t', b'\n', b'\r')`.

**Expected speedup** (**estimate**): 1.5-3x each (long fields). Whole-CSV end-to-end is dominated by other work, 1.05-1.2x.

**Risks**: low-medium. Control-character classification in JSON escaping, quote-state preservation.

**Implementation cost**: about 100 LOC, 0.5-1 person-day.

---

### 3.11 Summary of proposals

| # | Target | Technique | Expected speedup (in-module, **estimate**) | Risk | Cost |
|---|---|---|---|---|---|
| P1 | csv `scan_special` | AVX2 set classification + overlapping tail + threshold | 2-4x | medium (unsafe) | 0.5-1 day |
| P2 | html `find_tag_end` / `find_declaration_end` | anchor + SIMD state machine | 3-8x | medium | 1 day |
| P3 | html `find_ci` / `find_close_tag` | anchor + verify (packed-pair style) | 5-20x | low-medium | 0.5 day |
| P4 | text `find_byte` / `find_any3` / `count_byte` | AVX2 + deferred movemask + 4x unroll | 2-4x | medium | 1-1.5 days |
| P5 | text `common_prefix/suffix_len` | overlapping tail + mask | 1.1-2x | low | 0.5 day |
| P6 | text `char_offset` | AVX2 continuation-byte mask | 2-4x | low | 0.5 day |
| P7 | text `escape_like` | single-pass | 1.2-1.8x | low | 0.5 day |
| P8 | text `split_part_byte` | block popcount skipping | 1.5-3x | low | 0.25 day |
| P9 | html `parse_attrs` / `collapse_ws` | byte-set search + single pass | 1.3-2x | low | 0.5 day |
| P10 | csv `push_json_string` etc. | set classification + span copy | 1.5-3x | low-medium | 0.5-1 day |

**Total**: 3-4 weeks (**estimate**, one person, including measurement and regression).

### 3.12 What we will not do (non-goals)

- **Do not add the memchr crate as a dependency.** Take only the technique into our own implementation (adding a dependency changes the module layout).
- Skip the SSE2 middle tier (16-31 B) this time. AVX2 + SWAR in two tiers is judged sufficient (memchr has three tiers: SSE2 below 32, one byte below 16, but this project's inputs are mostly short, so adding a 16-31 B tier is not worth the code **estimate**).
- NEON / wasm SIMD are out of scope this time. A `MoveMask`-equivalent abstraction would make future porting possible (memchr's `vector.rs` L314-491 is the reference).
- Reverse-search SIMD is something memchr does not do either, but this project's `common_suffix_len` already has AVX2, so P5 improves it.

---

## 4. Designing UTF-8 boundary safety

### 4.1 Invariants

- **I1**: A position that matches an ASCII needle is always on a character boundary.
- **I2**: Continuation bytes (0x80-0xBF) are never in the match set.
- **I3**: In an overlapping window, "already scanned" is removed by a bit mask.
- **I4**: Boundary rounding happens exactly once, just before returning, preserving `i <= max`.

### 4.2 Masks by use case

| Use case | Mask / test | Guarantee |
|---|---|---|
| Counting characters (`char_offset`, `truncate`) | `cont = (b & 0xC0) == 0x80`; lead = `!cont` | Count only lead bytes |
| Classifying an arbitrary byte set (P1/P2/P10) | `hi[8..16] = 0` | Nothing ≥ 0x80 can ever match |
| common prefix | mismatch byte position → step back with `is_char_boundary` | Returned position is a boundary of `a` |
| common suffix | step back with `is_char_boundary` on both strings | A boundary in both |
| Overlapping tail (forward) | `m &= !((1 << overlap) - 1)` | Never return below `from` |
| Overlapping tail (backward) | `m |= u32::MAX << overlap` | Ignore the already-scanned end |
| rfind / suffix | `MoveMask::last_offset` + `leading_zeros` | The last match |

### 4.2.1 Set classification that accounts for continuation bytes

When building `hi[h]` for `pshufb` classification, explicitly zero the entries for `h = 8..15` even if only ASCII needles are inserted. Because `v & 0x0F` yields a value in 0-15 for continuation bytes too, the zero on the `hi` side is the only barrier.

Likewise, when detecting control characters by range comparison (`b < 0x20`), continuation bytes are ≥ 0x80 and therefore out of range → safe. Conversely, if the condition is "≥ 0x80", you must distinguish continuation bytes from lead bytes.

### 4.3 Counterexamples and the tests that prevent them

Pin the following with property tests:

1. Passing 0xA0 (a continuation-byte value) as a needle must not return a position inside a multi-byte character.
2. Even when `from` is a non-boundary position (only for functions that permit byte scanning), the returned position must be a boundary.
3. Boundary lengths 31 / 32 / 33 / 63 / 64 / 65 (both threshold and vector boundaries).
4. Inputs whose end is exactly a vector length (the overlapping-tail `overlap = 0` case).
5. Full-width space, emoji (4 B), combining characters, CRLF, CSV with a BOM.
6. Full 256-byte check of the `hi` table: only bytes in the set match.

---

## 5. Runtime dispatch and thresholds

### 5.1 memchr-style ifunc vs. this project

| Method | Example | Cost | Use when |
|---|---|---|---|
| Detect per call | current `text.rs` L494-514 | `is_x86_feature_detected!` is cached by std in an AtomicU32 → load + branch | Once per function call is fine |
| ifunc (AtomicPtr) | memchr `arch/x86_64/memchr.rs` L58-120 | Detect once, indirect call thereafter | Calling a stateless API many times |
| Scanner struct | this design's `ByteScan` | Decide once at construction, then read fields | Searching several times in a loop |

**Conclusion**: global mutable state (ifunc) is disadvantageous for testing and reproducibility, so it is not adopted. Instead, (a) single calls keep the current `is_x86_feature_detected!`, and (b) multi-iteration loops such as `scan_special` and `split_part_byte` hoist the decision into a scanner struct.

### 5.2 Threshold proposal (all need measurement)

| Function | Scalar/SWAR | AVX2 | Rationale |
|---|---:|---:|---|
| `scan_special` | < 32 | ≥ 32 | memchr's AVX2 minimum length 32 (`avx2/memchr.rs` L188-199) |
| `find_byte` / `find_any3` | < 32 | ≥ 32 | Same |
| `count_byte` | < 32 | ≥ 32 | Same |
| `escape_like` | < 64 | ≥ 64 | Keep the current value; re-measure after P7 |
| `common_prefix/suffix_len` | < 32 | ≥ 32 | Current value |
| `char_offset` | < 32 | ≥ 32 | New. Decide from per-block branch vs. compare |
| `find_tag_end` | < 48 | ≥ 48 | Starts higher than 32 because of state-machine overhead (**estimate**) |
| `find_ci` | < needle + 32 | ≥ | Match packed pair's `min_haystack_len` (`generic/packedpair.rs` L55-57) |
| `split_part_byte` | < 64 | ≥ 64 | Multi-iteration, so a lower threshold may still pay off (**estimate**) |

Thresholds are chosen by sweeping 16/32/48/64/128 with `tools/bench.py`.

### 5.3 Measurement method

- **in-module**: a criterion-equivalent manual timer (this repository has no criterion dependency), running the pure function N=50,000 times directly, median of 5.
- **end-to-end**: extend the existing `tools/bench.py`, N=5000, median of 5.
- **Noise band**: as in `05-text.md`, treat **< 1.3x as noise**.
- **Workloads**: W1-W8 from `05-text.md`, plus W9 = 1 MB CSV, W10 = 100 KB HTML (with script/style), W11 = 4 KB Japanese text.
- **ABBA**: alternate before/after on the same machine (cancels thermal and cache bias).

---

## 6. Verification plan

1. **Oracle**: keep the existing scalar implementation as a `#[cfg(test)]` reference and compare against it with proptest / quickcheck.
   - All input lengths 0..=256, random byte strings + a valid-UTF-8 generator.
   - 1..=8 needles, `from` at every position.
   - Return-value invariant: "it is a match position" or "it is `len`, with no match before it".
2. **Miri**: SIMD intrinsics cannot run under Miri, so verify the non-SIMD fallback with Miri and the SIMD path with real hardware + property tests.
3. **Boundary tests**: turn the cases in 4.3 into explicit regression tests.
4. **Differential fuzzing**: add CSV/HTML parsers to the existing `fuzz/` and compare scalar vs. SIMD output.
5. **Benchmark regression**: measure per 5.3 before and after each P. Do not adopt anything below 1.3x.

---

## 7. Rough schedule (estimate)

| Week | Work |
|---|---|
| 1 | `scan` module skeleton + P1 + benchmark infrastructure |
| 2 | P4 + P6 + P5 |
| 3 | P2 + P3 + P9 |
| 4 | P7 + P8 + P10 + regression measurement and documentation |

Total 3-4 weeks (**estimate**, one person). P1 alone would be under a week.

---

## 8. Sources

### memchr 2.8.4 (crate)

- `src/arch/generic/memchr.rs` — the generic vector-loop body (alignment, 4x unroll, overlapping tail, count). Pseudocode L18-48, design comment L52-77, `LOOP_SIZE` L107, body L163-229, count L349-401.
- `src/arch/all/memchr.rs` — architecture-independent SWAR fallback. `has_zero_byte` L877-884, `LOOP_BYTES` L42.
- `src/arch/x86_64/memchr.rs` — runtime dispatch (`unsafe_ifunc!`). L58-120.
- `src/arch/x86_64/avx2/memchr.rs` — AVX2 shell (One/Two/Three, length-based fallback to SSE2). Threshold branch L188-199.
- `src/arch/x86_64/sse2/memchr.rs` — SSE2 shell.
- `src/arch/generic/packedpair.rs` — SIMD implementation of packed pair. `min_haystack_len` L55-57, tail mask L138-144, candidate verification L238-255.
- `src/arch/all/packedpair/mod.rs` — frequency heuristic for pair selection. L149-197, L249-338.
- `src/memmem/searcher.rs` — algorithm selection and thresholds. `do_packed_search` (2..=32) L994-1027, reverse non-SIMD L446-457.
- `src/vector.rs` — `Vector`/`CmpEq`/`MoveMask` abstraction. L96-122, x86 impl L208-312, NEON impl L314-491, wasm L493-544.
- `src/memchr.rs` — public API and dispatch to arch (e.g. L504-531).

### This project

- `src/modules/text.rs` — SWAR L54-157, AVX2 L170-491, dispatch L494-529, `char_offset` L859-892, `split_part_byte` L1118-1170, prefix/suffix L1268-1345, `escape_like` L1939-1977.
- `src/modules/csv_text.rs` — SWAR L53-107, parser L157-420, JSON escaping L600-630, detector L661-694, TSV L799-815.
- `src/modules/html_dom.rs` — scanner L86-213, `find_tag_end` L216-233, `find_declaration_end` L237-257, `find_ci` L260-273, `find_close_tag` L277-295, attributes L637-694, entities L706-727, `collapse_ws` L759-761.
- `src/modules/mod.rs` — the basis for feature separation (L1-9, L39-40, L83-84).

### References (primary sources cited by memchr's comments)

- https://gms.tf/stdfind-and-memchr-optimizations.html (source of memchr's pseudocode, `src/arch/generic/memchr.rs` L10-11)
- http://0x80.pl/articles/simd-strfind.html (the generic SIMD underlying packed pair, `src/arch/all/packedpair/mod.rs` L12)

---

## 9. Priority (pick one)

**Top priority: P1 (AVX2 set classification + overlapping tail + threshold for csv_text `scan_special`)**

Reasons:

1. **It matches the layer where 5x is mathematically possible.** As `00-SUMMARY.md` says, 5x is only guaranteed in the bulk layer. CSV typically processes 1 MB-class documents in a single call.
2. **Changing one function benefits all six call sites** (parse_record / parse_records / csv_escape / csv_row_count / csv_columns_count).
3. **An oracle already exists.** The current scalar implementation can serve directly as a reference, making property tests easy to write.
4. **It becomes the first implementation of the `scan` module** and the foundation for P2/P4/P10. Establishing `ByteSet` and the AVX2 unsafe boundary here means everything later is reuse.
5. **The estimated effect is large**: in-module 2-4x, end-to-end on large CSV 1.5-2.5x (**estimate**). Note, however, that short inputs under 32 B remain 1.0x.

If P1 is implemented and measured below 1.3x, either raise the threshold or switch to the runner-up P4 (the common text scanner).
