# 14 - Applying simdjson's public design to jsonf.rs

> **Overview (English summary).** This document takes P1 ("SIMD structural-character detection") from `docs/optimization/06-json.md` and makes it concrete using simdjson's public documentation, breaking it into nine proposals (S1-S9). It first explains the cost model of a SQLite scalar function (a fixed ~2.8us overhead plus the work done by the function body), then summarizes the parts of simdjson's architecture worth borrowing (bitmask-based structural detection, prefix-XOR string skipping, kernel-level dispatch, a pushdown state machine) and the parts not worth borrowing (UTF-8 validation, the DOM tape, padded input). The conclusion is that realistic gains are 1.5-2.5x for the function alone on large documents and 1.1-1.6x end-to-end through SQL; a 5x gain is only plausible for very large documents because of the fixed per-call overhead.

- Status: design proposal only (nothing outside this document has been changed)
- Target: `src/modules/jsonf.rs`
- Role: makes P1 "SIMD structural-character detection" from `docs/optimization/06-json.md` concrete based on simdjson's public material, broken into nine proposals
- Numbers: every speedup in this document is marked **【estimate】** and is not a measurement. The only two measured figures cited are "about 2.8us of overhead per SQL call" and "a deep json_get in jsonf reached 9.8x in an optimization round", both recorded in `docs/PERFORMANCE.md`.

---

## 0. Premises

### 0.1 Cost model of a SQL scalar function

The cost of one SQL scalar function call splits into two layers.

```
one call = overhead of the SQL engine + rusqlite conversion, o (measured: about 2.8us)
         + work done by the function body, w
```

Starting from the measured values in `docs/PERFORMANCE.md`, achieving a 5x speedup through SQL requires

```
(o + w) / 5 >= o   <=>   w >= 4o = 11.2us
```

This inequality depends only on the measured overhead, so it is nearly exact. In other words:

- A function whose `w` is under 11us **cannot reach 5x through SQL no matter what you do**, even if SIMD reduces the function body to zero.
- Unless stated otherwise, speedups in this document are given both for "the function alone (microbenchmark)" and "through SQL".
- The smaller the document, the more `o` dominates. Documents below the threshold should not use SIMD at all (using it would be a regression).

### 0.2 The current jsonf.rs

Key points of `src/modules/jsonf.rs` (line numbers below refer to this file):

- `Scanner` (393-704) is a single-pass, recursive-descent validating scanner. `value()` (435-465) follows the path to the value, and siblings outside the path are validated and discarded by `skip_value()` (470-482). No `Value` tree is built.
- Paths are decomposed by `Tokens` (300-357) from either a JSON Pointer (RFC 6901) or dot notation. `array()` (539-579) handles array indices and `object()` (581-632) follows keys by comparing key spans (`key_matches`, 784-796).
- Strings are validated by `string()` (648-693) down to escapes, `\uXXXX`, and surrogate pairs. Numbers are validated for grammar by `scan_number()` (731-781), delegating only dangerous tokens to `serde_json`.
- Vectorization covers only **special characters inside strings** (`find_string_special`: 151-174, SWAR 177-196, AVX2 205-229) and **whitespace runs** (`skip_ws`: 236-251, AVX2 261-294). Detection of the structural characters `{ } [ ] : ,` is still scalar branching.
- The semantic source of truth is `serde_json::from_str::<Value>`: depth 128 (at most 127 containers), lone surrogates rejected, numbers that overflow to infinity rejected, duplicate keys last-wins (when following a path).
- Input is `&str`, and `text()` (88-90) uses rusqlite's `as_str_or_null()`. **TEXT with invalid UTF-8 becomes NULL here**, so UTF-8 validation never reaches jsonf.

---

## 1. simdjson's public design (summary)

simdjson abandons the "branch on every byte" parser and instead **builds bitmasks with SIMD comparisons and drives control flow with bitmask arithmetic**. The public material describes two front ends (DOM and On-Demand), but both share the same two-stage foundation.

### 1.1 The two-stage structure: stage 1 / stage 2

simdjson's developer documentation splits the parser into two stages:

- **stage 1 (find marks)**: quickly locate structural elements and string boundaries, and validate UTF-8. The output is a sequence of indices (an index array) of structural characters and "pseudo-structural" characters.
- **stage 2 (structure building)**: consume stage 1's index array, validate the grammar, and (for the DOM) build a flat tree called the "tape". Unescaping strings and parsing numbers and atoms (`true` / `false` / `null`) happen here.

The On-Demand API does not build a tape; it lazily consumes stage 1's index array as needed. The DOM API materializes the tape and walks the tree by index rather than by pointer.

### 1.2 Structural-character bitmasks

Input is processed 64 bytes at a time (two 32-byte vectors on AVX2). For each byte class, vector compare → OR → `movemask` produces a 64-bit mask with one bit per byte.

- `structural`: the OR of the six characters `{ } [ ] : ,`
- `whitespace`: space, tab, LF, CR
- `quote`: `"`
- `backslash`: `\`

Then:

1. Using the string mask (§1.3), set `structural &= !string_mask`, **erasing structural characters that are inside strings**.
2. Using the whitespace mask, compute the "pseudo-structural" characters. A pseudo-structural character is a byte that is not inside a string, is not whitespace or structural, and whose preceding character is a structural character, whitespace, or a closing string quote (summarizing HACKING.md's definition). It points to the start of a number or atom.
3. Pass the positions of structural and pseudo-structural characters to stage 2 as an index array in order of appearance.

At this point, string contents, whitespace, and most content bytes become invisible to stage 2. Stage 2 only deals with "the number of tokens", not the number of bytes.

### 1.3 Bulk skipping of strings and escapes

Whether a byte is inside a string is decided from the quote and backslash masks.

- **Detecting escaped characters**: find runs where the length of consecutive backslashes is odd, and mark the position right after each such run as "escaped". The run end within a 64-bit word can be computed by addition carry propagation (turn a run of 1s into 0s and drop the carry into the first 0). Runs that cross a word boundary carry over.
- **Quote mask**: remove escaped quotes from the quote bits, then take the **prefix XOR** of the remaining bit string. Prefix XOR can be computed in a single instruction with a carry-less multiply (`clmul`) against an all-ones word. Since prefix XOR toggles "inside a string?" at each quote, it is exactly the in-string mask.
- stage 1 does **not** validate escape *grammar*. The validity of `\uXXXX` and surrogate consistency are checked in stage 2 (or at access time for On-Demand).
- UTF-8 validation is done in stage 1 separately from the string mask (simdjson even has a paper dedicated to UTF-8 validation alone).

### 1.4 Stage 2 and the tape

Stage 2 consumes the index array from the front and validates the grammar with a pushdown state machine using a stack of containers. In the DOM, each token is appended to the tape as a 64-bit element

```
[ document index (high bits) | node type (low bits) ]
```

The tape is a flat array without pointers, so serialization, caching, and skipping subtrees are easy. Type and index alone are enough to distinguish and walk objects, arrays, numbers, strings, and atoms.

### 1.5 Design principles

- **Eliminate branches**: instead of a per-byte `match`, use mask arithmetic (AND/OR/NOT/shift/`tzcnt`) to find the next position of interest.
- **Micro-parallelism**: classify many characters in a block with one instruction.
- **Runtime dispatch per implementation kernel**: detect CPU features and choose the AVX2 / SSE / NEON kernel once.
- **Padded input**: input is over-allocated by 64 bytes (`padded_string`) so a 64-byte block read never crosses the boundary; in return, the block loop needs no bounds checks.
- **Full validation**: both UTF-8 and the JSON grammar are validated. Not sacrificing semantics for speed is the stated position in the public material.

---

## 2. How we differ

### 2.1 Comparison table

| Aspect | simdjson | `jsonf.rs` |
|---|---|---|
| Input | Padded byte string (`padded_string`) | `&str`, borrowed as-is. No padding; every access is bounds-checked |
| UTF-8 validation | Done explicitly in stage 1 | Not needed. Already validated as `&str` (invalid UTF-8 is turned into NULL by rusqlite) |
| Output | DOM tape, or an On-Demand lazy view | `Span = (usize, usize)` for one path. `materialize()` (832-862) only when needed |
| Memory | Stage 1 index array + tape, O(n) | O(depth) for reference-style ops. Heap allocation only for the final output (enumeration/merge ops are O(n) separately) |
| Traversal | stage 1 and stage 2 separated | Single-pass recursive descent. Validation and path-following done together |
| SIMD scope | Masks over the whole document (structural, string, whitespace, UTF-8) | Only special characters inside strings and whitespace runs (151-294). No structural mask yet |
| Grammar source of truth | RFC 8259 + UTF-8 | Exact match with `serde_json::from_str::<Value>` (depth 128, surrogate pairs, numeric overflow, duplicate keys last-wins) |
| Usage | Standalone parser (aiming for GB/s) | SQLite scalar function. One document per row, parsed every time, 2.8us fixed cost |
| Purpose | Throughput on large documents | Latency per call and zero allocation |

### 2.2 Where we are already ahead

- **UTF-8 validation is entirely unnecessary**. simdjson validates UTF-8 in stage 1, but we receive a `&str`, so this cost is zero. simdjson's UTF-8 validation is a large enough cost to warrant its own paper, so this is not a like-for-like comparison.
- **We build no tree**. `json_get` / `json_has` / `json_type_of` return only spans. Neither a tape nor a `Value` is built, so memory bandwidth and allocation costs are structurally smaller than simdjson's DOM.
- **Path-directed traversal**. Subtrees outside the path are discarded without even creating a span.

### 2.3 Where we fall behind

- Everything outside strings is fully scalar. `{`, `}`, `,`, `:`, whitespace, numbers, and literals are processed byte by byte with `match` and `get`. A branch misprediction can occur once per token.
- AVX2 constant setup and feature detection are paid **per string and per whitespace gap**. `find_string_special` checks the 8-byte SWAR path before entering AVX2 (151-174), but in a document with many long strings this fixed cost accumulates.
- String traversal is structured to "return to scalar whenever a special character is hit", so strings with many escapes cannot use the full vector width.

### 2.4 A terminology correction

The task description calls the current state "AVX2 structural-character detection", but in the code AVX2 is used only for **special characters inside strings and whitespace**; a structural-character bitmask does not exist yet. This document assumes that difference and designs the introduction of a structural mask as S1 / S5.

---

## 3. What to borrow and what not to

### 3.1 Borrow

- Bitmasking of structural characters, whitespace, quotes, and backslashes (S1).
- Bulk detection of unescaped quotes via odd-length backslash runs + prefix XOR (S2).
- Runtime dispatch done once per kernel (S3).
- Bulk escape validation (S4).
- A pushdown state machine driven by the structural index sequence (S5).
- Mask-driven subtree skipping and a path-specialized locator (S6).
- The principle "mask arithmetic instead of branches".

### 3.2 Do not borrow (with reasons)

| Not borrowed | Reason |
|---|---|
| SIMD UTF-8 validation | Unreachable because input is `&str`. `text()` (88-90) turns invalid UTF-8 into NULL |
| Stage 1's whole-document index array | Requires an O(n) allocation. It only lives within one scalar-function call, so use stack-resident, block-local processing that does not pollute the heap |
| DOM tape | Not building a tree is jsonf's design. A tape is overkill for path references |
| 64-byte padded input | The cost of padding (memcpy + allocation) to copy borrowed input exceeds the bounds checks it would save |
| Multithreaded NDJSON processing | A SQLite scalar function is one document per call. Thread startup cost dominates |
| AVX-512 / dedicated kernels | Portability and build complexity. Measure with AVX2 + SWAR first |
| Claims of GB/s | simdjson's figures assume large documents, padded input, and DOM construction. This document's conditions differ: small-to-medium documents, path following, and exact-match semantics |

### 3.3 Improvements tuned to us (where we can beat simdjson)

1. **Fuse stage 1 and stage 2 per block**. simdjson materializes masks for the whole document and goes through an index array, whereas we keep one block's masks on the stack and feed them to the state machine immediately. This is cache-friendly and allocation-free.
2. **Path direction**. Rather than processing everything uniformly, build a token stream only along the path and discard the rest with a depth counter (S6).
3. **Fix the semantic oracle to serde_json**. simdjson's grammar differs from serde_json in the details (depth, surrogates, numbers), so enforce agreement with differential tests.

---

## 4. Proposals

Below, each proposal's "expected speedup" is written as function alone / through SQL. All figures are 【estimate】, justified only by Amdahl's arithmetic and algorithm analysis.

### S1. 32B block classifier and mask cursor

**Targets**: `Scanner::peek` (409-411), `Scanner::ws` (413-415), `skip_ws` (236-251), `find_string_special` (151-174) and its AVX2/SWAR implementations.

**How it works**

- Add to `Scanner` a small struct that holds the masks of the current 32-byte block (on the stack, no allocation).

```rust
struct Masks {
    base: usize,     // block start
    structural: u32, // { } [ ] : ,
    ws: u32,         // ' ' \t \n \r
    quote: u32,      // "
    backslash: u32,  // \
    control: u32,    // < 0x20
}
```

- Build each mask with 32-byte AVX2 compares, and recompute only when `i` leaves the block. One load per block benefits every token in that block.
- `ws()` skips whitespace bits with `tzcnt`. If there is no whitespace, it finishes in one instruction.
- Inside strings, share `quote` / `backslash` / `control` so that `_mm256_set1_epi8` constant setup is not paid per string.
- Jump to the next delimiter via `tzcnt` on `structural`. `skip_value`'s bracket/comma/colon handling can be replaced by "advance to the next structural bit".

**Expected speedup 【estimate】**: function alone 1.4-2.2x (≥10KB, documents with many keys and dense structure). Under 1KB, 1.0-1.1x. Through SQL 1.1-1.5x (large documents only).

**Risk**: high. Carrying masks across block boundaries, grammar equivalence, unsafe loads. Differential tests against a SWAR reference implementation and fuzzing are mandatory.

**Implementation cost**: high (300-500 lines + tests).

---

### S2. Bulk detection of unescaped quotes via prefix XOR

**Targets**: `find_string_special` (151-174), `find_string_special_avx2` (205-229), `Scanner::string` (648-693), `copy_string` (1017-1069).

**How it works**

- For blocks inside a string, find the "ends of odd-length runs" from the backslash mask `bs` (addition-carry method, carrying across word boundaries). `escaped = odd_run_ends << 1 | carry`.
- `stop = (quote & !escaped) | control` gives the next position to stop at. Since we do not stop at the backslash itself, long strings with escapes still use the full vector width.
- Pass the odd-parity carry from the end of one block to the start of the next.
- **Grammar validation** of escapes is done in bulk after stopping (or per block). `\uXXXX`, hex4, and surrogate pairs are checked as before (in coordination with S4).
- The portable path computes the prefix with 8-byte SWAR (repeated shift XOR) or falls back to scalar.

**Improvement over simdjson**: simdjson's stage 1 does not validate escape grammar, but we are required to be as strict as serde_json. So we split it: "coarse skipping with SIMD, escape validation in a separate pass proportional to the number of escapes".

**Expected speedup 【estimate】**: function alone 1.3-2.0x (documents with many escapes or long strings). Key-heavy short documents 1.0-1.1x. Through SQL 1.05-1.3x.

**Risk**: medium-high. Parity carry-over, surrogates, control characters, a trailing lone backslash.

**Implementation cost**: medium (120-200 lines).

---

### S3. Per-document runtime dispatch (kernel multiplexing)

**Targets**: call sites of `avx2_available()` (123-125) (168, 241), `find_string_special`, `skip_ws`.

**How it works**

- simdjson picks the CPU kernel once per implementation. Currently jsonf evaluates `is_x86_feature_detected!` per string and per whitespace gap.
- Decide once at the entry points `scan()` / `validate()` / `pretty()`, and dispatch to `scan_avx2` (annotated `#[target_feature(enable = "avx2")]`) or `scan_scalar`.
- Either make the scanner body a marker type `Scanner<Avx2>` / `Scanner<Scalar>`, or generate two implementations with a macro. On the AVX2 side, helpers get absorbed into the body with `#[inline(always)]` and constants are hoisted out of the loop.
- `is_x86_feature_detected!` is a cached atomic load + branch, a few cycles each. In a 1MB document with 50,000 strings this can amount to 150,000-250,000 cycles (50-80us at 3GHz) 【estimate】.

**Expected speedup 【estimate】**: function alone 1.1-1.3x (key-heavy documents). Through SQL 1.03-1.15x. Nearly 1.0x for small documents.

**Risk**: low. Semantics do not change; only code structure.

**Implementation cost**: medium (100-150 lines of refactoring).

---

### S4. Bulk validation of `\u` escapes and surrogates

**Targets**: the escape branch of `Scanner::string` (660-691), `hex4` (696-698), `hex4_at` (716-725), `copy_string` (1040-1062).

**How it works**

- Find the positions of `\u` within a block (AND of `backslash << 8` and the `u` mask).
- In a block with no `\u`, validate in one table lookup that the byte after every escape is one of `" \ / b f n r t` (a bitmask of the allowed set or `shuffle_epi8`).
- Only in blocks that contain `\u`, validate the 4 hex digits together. Each digit is checked with branchless range tests `c - '0' <= 9` or `(c | 0x20) - 'a' <= 5`, and 4 bytes can be loaded as a `u32` and checked with SWAR.
- Surrogate pairs (high → immediately following low) stay in scalar processing, run once per `\u`. Escapes are rare, so this is sufficient.
- Reduce `hex4_at`'s four bounds-checked `get`s to a single 4-byte slice fetch.

**Expected speedup 【estimate】**: function alone 1.2-1.6x (escape-heavy documents, JSON-in-JSON strings, etc.). Ordinary documents 1.0x. Through SQL 1.0-1.1x.

**Risk**: medium. Hex validation of `\u`, the surrogate range, and matching the existing error path (NULL).

**Implementation cost**: medium (100-180 lines + differential tests).

---

### S5. Mask-driven whole-document validator (validate_fast)

**Targets**: `validate()` (815-823), `json_valid_or_null` (1619-1625). Later it also becomes the first phase of `scan()`.

**How it works**

- Scan the whole document block by block and generate the event sequence of "structural character / quote / scalar start" on the fly from S1's masks. Do not build a whole-document index array.
- Validate the grammar with a pushdown state machine using a container stack `[u8; 128]`. Each entry holds a few bits for "array/object" and "what is expected next (value, or comma-or-close, key, colon)".
- For string events, call S2's string scanning and jump straight to the end. For numbers and atoms, call the existing `scan_number` / `literal`.
- Skip whitespace with the mask. Valid if the root state is "after a value, at end of document" and depth is 0.
- Because it is non-recursive, there is no stack-overflow concern even at the depth-128 boundary. Use the same depth counting as `enter()` (418-425) (up to 127 containers).
- The semantic source of truth is `serde_json`: no trailing commas, no multiple roots, no empty input, BOM matching the existing behavior.

**Expected speedup 【estimate】**: function alone 1.8-2.8x (typical documents ≥10KB). Under 1KB, 1.0x (gated by threshold). Through SQL, 1.1-1.8x for `json_valid_or_null` (5x is hard because the output document copy remains).

**Risk**: high. Grammar equivalence (the most dangerous is the "valid vs. invalid boundary"), depth boundaries (127/128), numbers and surrogates. In addition to the existing tests (1627-1984), differential fuzzing against serde_json is mandatory.

**Implementation cost**: high (350-500 lines + tests).

---

### S6. Path-specialized second-phase locator (for validated documents)

**Targets**: `scan()` (801-811), `Scanner::value` / `array` / `object` (435-632).

**How it works**

- Precondition: the document has been validated by S5 (or the existing scanner). After that we no longer need to consider "invalid JSON".
- Read the masks linearly, keeping only `depth` and the path cursor:
  - Jump strings to their end. Compare with the path token only when at a key position of the target object (decode an escaped key only when it becomes a candidate).
  - Arrays keep an index counter per depth and descend into the child only for the target index.
  - Skip non-target values by reading until the depth returns to the starting level (only watching bracket matching).
  - Duplicate keys are last-wins: overwrite `found` for each matching member so the last match wins. For nested paths, also arrange that "a child of the earlier duplicate is found but not in the later duplicate" gives the same result as the current `object()` (581-632).
- An empty path returns the whole document `(0, len)`.
- If the path is not found, `None`. If the document is invalid, the caller's validation has already failed first.

**Expected speedup 【estimate】**: the locator alone is 3-6x faster than the current scan 【estimate】. Combined with S5, `json_get` overall 1.5-2.2x (large documents). Through SQL 1.1-1.6x. Fusing into S5 as a single pass could add another 1.1-1.3x, but increases cost and risk.

**Risk**: medium. Duplicate keys, escaped keys, array-index saturation, and matching the span end (including the closing bracket of a container).

**Implementation cost**: medium-high (200-300 lines).

---

### S7. Word-at-a-time number scanning

**Targets**: `scan_number` (731-781), the digit runs in `sum_array_text` (1485-1577).

**How it works**

- After the sign and first digit, advance through the `[0-9]` run with 8-byte SWAR. Once an out-of-range byte is found, process `.` / `e` / `E` from there in scalar.
- Integers of up to 19 digits are settled directly, keeping the `serde_json` fallback (only for dangerous tokens).
- Numbers are usually 1-20 bytes, so AVX2 is not used. SWAR is optimal for a length that fits in one word.

**Expected speedup 【estimate】**: function alone 1.03-1.12x (number-heavy documents). Through SQL 1.0-1.05x.

**Risk**: low. The existing numeric-agreement tests against `serde_json` can be reused.

**Implementation cost**: low (40-80 lines).

---

### S8. Precompiling path tokens and word-at-a-time key comparison

**Targets**: `Tokens` (300-357), `Tokens::clone` (557, 609), `key_matches` (784-796).

**How it works**

- Compile tokens once per call into a fixed-size array (e.g. `[Token; 16]`, spilling to `Vec`), where `Token` is `{ start: u32, len: u32, escaped: bool }` borrowing the path string. Decode only escaped tokens into a separate buffer.
- `Scanner` holds `&[Token]` and an index instead of cloning `Split`.
- Make `key_matches` compare length → 8-byte word compare (a single load if ≤8 bytes) → remainder. Only keys with escapes go through the existing serde path.

**Expected speedup 【estimate】**: function alone 1.02-1.1x (the upper bound for long paths / key-heavy documents). Through SQL 1.02-1.08x.

**Risk**: low.

**Implementation cost**: low (60-100 lines).

---

### S9. Mask-driven copying in `pretty` / `copy_string`

**Targets**: `pretty` (909-986), `copy_string` (1017-1069), `write_member_key` (1003-1012).

**How it works**

- `copy_string` already copies in runs, but restarts `find_string_special` on every escape. Use S2's masks to find the next unescaped quote within a block in bulk, and handle only the escape sequence separately.
- Size the output buffer from the input's non-whitespace character count plus an indent estimate, rather than `doc.len() * 2` (pretty output is usually 1.2-1.8x).
- `write_member_key` merges key validation and copying into one mask scan.

**Expected speedup 【estimate】**: function alone 1.1-1.4x (`json_format`, large documents). Through SQL 1.05-1.2x.

**Risk**: low-medium. Exact-match tests on the output string already exist, so regressions are easy to catch.

**Implementation cost**: medium (80-150 lines).

---

## 5. Priority (given the constraints of a SQLite scalar function)

### 5.1 Constraints

- **Parse every time**: no state can persist between calls. Masks or paths from the previous call cannot be cached, so any precomputation must pay for itself within a single call.
- **Fixed boundary cost of 2.8us**: for small documents `w << o`. For a few hundred bytes, SIMD setup can be pure added cost.
- **Output cost remains**: `json_valid_or_null` returns the whole document (`doc.to_string()`, 1619-1625). `json_get` `materialize`s the final value (832-862). Making validation faster does not remove this part.
- **One document per call, single thread**: parallelization and NDJSON speedups do not help.

### 5.2 Decision rules

1. Measure first. Measure the current `w` on documents ≥10KB and check whether it exceeds 11.2us. If not, record that 5x through SQL is impossible for that function and stop.
2. Below the threshold (initial value 256 bytes), keep the current scalar path. Do not allow regressions.
3. As per `docs/PERFORMANCE.md`, treat anything below 1.3x as noise and revert the change.
4. After each phase, run the existing tests + serde_json differential + fuzz.

### 5.3 Implementation order

| Phase | Proposals | Reason | Expected 【estimate】 |
|---|---|---|---|
| 0 | Measurement infrastructure | Without a baseline, the 1.3x criterion cannot be applied | - |
| 1 | S3, S8, S7 | Low risk, low-medium cost. Unlikely to regress even on small documents | Accumulated 1.1-1.4x for the function alone |
| 2 | S2, S9, S4 | String/formatting family. Helps `json_format` and escape-heavy data | 1.2-1.8x (relevant documents) |
| 3 | S1 → S5 → S6 | The main structural work. S1 is the foundation for S5/S6 | 1.5-2.5x on large documents |

Phase 1 helps every function but will not reach 5x alone. Phase 2 helps output-construction paths like `json_format`. Only Phase 3 moves the large-document performance of `json_get` / `json_has` / `json_type_of` / `json_valid_or_null`.

**If the workload is mostly documents under 1KB, stopping at Phase 2 is fine.** Phase 3 will not show up in the through-SQL numbers (it gets buried in `o`).

### 5.4 Expectations by function

| Function | Main proposals | Function alone 【estimate】 | Through SQL 【estimate】 | Notes |
|---|---|---:|---:|---|
| `json_valid_or_null` | S5 | 1.8-2.8x | 1.1-1.8x | The output copy remains. 5x only for large documents |
| `json_get` / `json_has` / `json_type_of` (large documents) | S1+S5+S6 | 1.5-2.2x | 1.1-1.6x | The deeper the path, the more the locator helps |
| `json_get` (small documents) | S3+S8 | 1.0-1.1x | about 1.0x | Fixed cost dominates |
| `json_format` | S2+S9 | 1.2-1.6x | 1.05-1.2x | Large output |
| `json_sum` | S7 | 1.05-1.15x | 1.0-1.05x | Only when number-dominated |
| `json_paths` | S1 (limited) | 1.1-1.4x | 1.05-1.15x | `PathTree` (1159-1293) needs key spans and sibling links, so S6 does not apply directly |

### 5.5 The realism of 5x

- **Function alone**: applying `validate_fast` to 1MB-class documents, 2-3x is realistic 【estimate】. 5x only for extreme documents with short strings and dense structure.
- **Through SQL**: documents satisfying `w >= 11.2us` start at about 3.4KB if the current rate is 300MB/s, about 1.1KB at 100MB/s, and about 11KB at 1GB/s. So **documents of tens of KB or more** are within 5x range. For typical row data, 1.1-1.5x is the ceiling.
- Aiming for 5x also requires removing the output copy in `json_valid_or_null` (`ToSqlOutput::Borrowed`) and the re-parse in `materialize` (P2/P7 in 06-json.md), not just SIMD.

---

## 6. Verification plan

1. **Oracle**: keep `serde_json::from_str::<Value>` and the pre-change `Scanner` for tests only. For each document, compare "valid or not", "span", and "SQL output" exactly.
2. **Corpus**: existing unit tests (1627-1984), JSONTestSuite (seriot.ch's n_/y_/i_ cases), jsonexamples-style real documents, and fuzz-generated documents.
3. **Boundary cases**: depth 127/128, lone surrogates, invalid `\u` hex, `1e999`, `-0`, duplicate keys and nesting, trailing garbage, empty input, whitespace only, BOM, strings with control characters, huge keys, extremely long numbers.
4. **SIMD vs. scalar equivalence**: extend the existing `avx2_and_swar_string_search_agree` (1652-1675) and `avx2_and_scalar_whitespace_skip_agree` (1678-1709) to the mask cursor, prefix XOR, and state machine. Over 10,000 fixed-seed pseudorandom cases.
5. **Fuzz**: add JSON input to `fuzz/fuzz_targets/fuzz_sql.rs` and check for panics, infinite loops, depth overrun, and UTF-8 boundaries.
6. **Miri**: AVX2 intrinsics cannot run under Miri, so run only the SWAR/scalar paths under Miri and cover AVX2 with on-hardware differential tests.
7. **Measurement**: criterion or a `#[cfg(test)]` microbenchmark for the function alone, and `tools/bench_deep.py` for the SQL path. Measure across document sizes (256B / 4KB / 64KB / 1MB) × shapes (dense objects, numeric arrays, long strings, escape-heavy, deep nesting).
8. **Adoption criteria**: no regression over 5% on small documents, and at least 1.3x on large ones. If not met, revert.

---

## 7. Summary

- The essence of simdjson is "replace per-byte branching with mask arithmetic and a state machine". The structural-character bitmask, the string skip via odd backslash runs + prefix XOR, the stage 1/2 separation, and the tape are its embodiments.
- We already have an advantageous skeleton: single-pass, non-constructing, path-following. What is worth borrowing is mask arithmetic and bulk skipping, not the tape or the padding.
- A realistic ceiling is 1.5-2.5x for the function alone (large documents) and 1.1-1.6x through SQL 【estimate】. 5x is limited to cases like `json_valid_or_null` on large documents.
- The order is low-risk S3/S8/S7 → string-family S2/S9/S4 → structural S1/S5/S6. If the workload is small documents, the structural work does not pay off.
- If carried out, benchmark and run differential tests before and after each phase, and do not adopt anything below 1.3x.

---

## 8. Sources

- simdjson repository README (https://github.com/simdjson/simdjson, visited 2026-12-20)
- simdjson HACKING.md (design notes, stage 1/2 roles and the pseudo-structural character definition: https://github.com/simdjson/simdjson/blob/master/HACKING.md)
- G. Langdale, D. Lemire, "Parsing Gigabytes of JSON per Second", The VLDB Journal 28(6), 2019. arXiv:1902.08318 (https://arxiv.org/abs/1902.08318)
- J. Keiser, D. Lemire, "Validating UTF-8 In Less Than One Instruction Per Byte", Software: Practice and Experience 51(5), 2021. arXiv:2010.03090
- J. Keiser, D. Lemire, "On-Demand JSON: A Better Way to Parse Documents?", Software: Practice and Experience 54(6), 2024. arXiv:2312.17149
- This repository: `docs/PERFORMANCE.md` (SQL call overhead about 2.8us, jsonf deep json_get 9.8x), `docs/optimization/06-json.md` (existing JSON optimization design), `src/modules/jsonf.rs`

Note: this document summarizes and paraphrases public material and does not copy simdjson's prose or code. All speedups are estimates and must be replaced with measurements during implementation.
