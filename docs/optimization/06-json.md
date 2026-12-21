# 06 - Design for 5x on JSON / YAML / TOML

- Status: design proposal only (nothing outside this document is changed)
- Scope: `src/modules/jsonf.rs`, `src/modules/json_extra.rs`, `src/modules/json5.rs`, `src/modules/yaml_json.rs`, `src/modules/toml_parse.rs`
- References: `docs/PERFORMANCE.md` (measured values), the source of each module
- **On the numbers**: every factor in this document is an **estimate**, not a measurement. The only values cited as measured are the two recorded in `docs/PERFORMANCE.md` (SQL call overhead of about 2.8us per call, and `jsonf`'s deep `json_get` at 9.8x in an optimization round). The basis for each factor is the arithmetic or algorithmic analysis written under each proposal, and it must be replaced by measurement after implementation.

**Overview.** This document looks at the JSON/YAML/TOML/INI/JSON5 function families and asks where a 5x speedup is achievable. The central finding is that the "5x" claim must be split into *function-only* and *through-SQL*: because each SQL call costs ~2.8us of fixed overhead, a function whose body is under ~11us can never be 5x faster end-to-end. The biggest structural win is avoiding building a full `Value` tree when only a path is needed (P3/P6/P7).

---

## 0. Premise

### 0.1 Think in layers

The cost of one SQL scalar function call splits into two layers.

```
one call = SQL execution + rusqlite conversion overhead o (docs/PERFORMANCE.md: ~2.8us)
         + work done by the function body w
```

The 5x arithmetic follows from this. Even if the work were infinitely fast, the total cannot be faster than o, so to be **5x through SQL** we need

```
(o + w) / 5 >= o   <=>   w >= 4o = 11.2us
```

This is an estimate, but the inequality is almost exact because it depends only on the measured overhead. That means:

- A function with `w` under 11us **cannot be 5x through SQL no matter what**, even if a function-only microbenchmark could show 5x.
- Whenever a 5x claim is made, it must state whether it refers to the function alone (pure-function benchmark) or through SQL.

Since public functions in this project are normally called from SQL, this document lists both.

### 0.2 Current cost structure of the 5 target files

| Module | Functions | Current approach | Main cost |
|---|---|---|---|
| `jsonf.rs` | `json_get` / `json_has` / `json_type_of` / `json_valid_or_null` | Custom `Scanner` doing one-pass validation plus path following (`jsonf.rs:204-535`). No value tree is built | Byte-by-byte loop, scanning strings one byte at a time, re-parsing the final subtree in `materialize` (`jsonf.rs:544-574`) |
| `jsonf.rs` | `json_format` / `json_paths` / `json_merge_patch` | Convert to `serde_json::Value` and process | `Value` construction (BTreeMap + String node allocation), re-serialization |
| `json_extra.rs` | All 13 functions | Copy the argument into a `String` (`text_arg` → `util::s`, `json_extra.rs:85-87`) and, in principle, parse everything into `Value` | One full-document copy + `Value` construction + re-serialization on output |
| `json5.rs` | `json5_parse` / `json5_get` / `json5_keys` / `json5_strip_comments` / `json5_has_trailing_comma` | Custom char-based recursive-descent `Parser` (`json5.rs:106-435`) → `Node` → `Value` | `chars().next()` on every `peek()`, `peek_at()` is O(n) via `chars().nth()`, a `String` allocation in `normalize_number` plus a `serde_json` re-parse for every number (`json5.rs:398-460`) |
| `yaml_json.rs` | `yaml_to_json` / `yaml_get` / `yaml_keys` / `yaml_array_len` | `yaml_lines` expands every line into a `Vec<Line>` (`yaml_json.rs:104-168`) → recursive descent → `Value` | Line vector, `Value` construction; `yaml_get` also builds the whole document |
| `yaml_json.rs` | `json_to_yaml` | `render_yaml` builds a `String` per node, with `format!` and re-splitting `child.lines()` (`yaml_json.rs:589-659`) | One `String` per node, re-scanning strings |
| `yaml_json.rs` | INI family | `parse_ini` builds `BTreeMap<String, BTreeMap<String, String>>` (`yaml_json.rs:772-815`) | A `String` per section and key. `ini_get` also builds everything |
| `toml_parse.rs` | All 5 functions | Line-oriented parser `Document` (`toml_parse.rs:80-214`). Arguments copied via `util::s` | Key `String` allocations, `HashSet` for `explicit`/`closed`, `toml_get`/`toml_array_len` also build everything |

### 0.3 Optimizations already in place (don't reinvent them)

- `jsonf`: one-pass path-following scan (measured 9.8x, `docs/PERFORMANCE.md`). Arguments are borrowed via `get_raw().as_str_or_null()` (`jsonf.rs:83-85`).
- `jsonf::sum_array_text`: integers are added straight from digits into `i128`, and only the needed tokens go to serde (`jsonf.rs:731-823`).
- `jsonf::merge_patch`: one lookup per key via `Entry` (`jsonf.rs:834-861`).
- `json_extra::deep_merge` / `set_at`: value moves and `Entry`.
- `json5::strip_comments`: byte scan looking only for ASCII delimiters; ordinary strings are copied by run (`json5.rs:481-571`).
- `yaml_json::split_key_value`: fast path for lines without quotes or backslashes (`yaml_json.rs:217-239`).
- `toml_parse::parse_basic_string`: if there are no escapes, scan without creating a `String` (`toml_parse.rs:282-334`).
- `json_extra::sort_keys_in`: does not rebuild if already sorted (`json_extra.rs:553-581`).

---

## 1. Summary of the proposals

| ID | Proposal | Main targets | Function-only factor (est.) | Through-SQL factor (est.) | Cost | Risk |
|---|---|---|---|---:|---:|---|---|
| P1 | SIMD structural-character detection (simd-json style) | `jsonf::Scanner`, `json5` strings, TOML strings | 2-4x | 1.1-1.6x (large docs) | high | high |
| P2 | Eliminate string copies (borrowed args / borrowed output) | Argument and output handling in all 5 files | 1.03-1.2x | 1.02-1.1x | low | low |
| P3 | Lazy path resolution (validate everything, build only the path) | `json5_get`, `yaml_get`, `toml_get`, `ini_get`, `*_array_len` | 1.5-6x | 1.3-4x | medium | medium |
| P4 | Faster number parsing | `json5` numbers, `jsonf::number`, TOML scalars | 1.2-3x | 1.1-1.5x | medium | medium |
| P5 | Memory pool / arena | `json_extra`, `json5::Node`, YAML/TOML trees | 1.2-2x | 1.1-1.5x | high | high |
| P6 | Streaming (event stream) | All read-only functions | 1.5-6x | 1.3-4x | high | high |
| P7 | `serde_json::value::RawValue` | `json_get` subtree, `json_set_path`, `json_merge` | 1.2-2.5x | 1.1-2x | medium | medium |
| P8 | Precompute indices | `json5_has_trailing_comma`, `json_patch_apply` | 1.1-2.5x | 1.1-1.5x | low-medium | low-medium |
| P9 | Precompile JSON Pointer | `json5_get` tokens, `jsonf::Tokens`, `json_extra::tokens` | 1.02-1.15x | 1.02-1.1x | low | low |
| P10 | Single-buffer YAML writer | `json_to_yaml` | 2-4x (3-5x for deep docs) | 2-4x | low-medium | low |
| P11 | Byte-oriented JSON5 parser | `json5_parse`, `json5_get`, `json5_keys` | 2-4x (3-5x for string-heavy) | 1.5-3x | medium | medium |
| P12 | Streaming and capacity reservation for line-oriented parsers | YAML line vector, TOML `Document`, INI | 1.2-2.5x | 1.2-2.5x | medium | low-medium |

Only P3 (INI, array length), P6 (array length), P10, and parts of P11 reach "5x", and only in function-only benchmarks or on large documents. Section 4 classifies this function by function.

---

## 2. Details of each proposal

### P1. SIMD structural-character detection (simd-json style)

**Target functions**
- The whole `jsonf::Scanner`, especially `skip_ws` (`jsonf.rs:100-105`), `string` (`jsonf.rs:385-428`), `number` (`jsonf.rs:445-495`), and the recursion in `value` (`jsonf.rs:246-276`).
- `json5::Parser::parse_string` (`json5.rs:259-284`) and `strip_comments` (`json5.rs:481-571`).
- `toml_parse::parse_basic_string` / `parse_literal_string` (`toml_parse.rs:282-361`).

**How it works**
1. Load 64 bytes (AVX2) or 16 bytes (SSE2/NEON) and reduce the comparison results to a bitmask.
2. OR together the masks for `"`, `\`, and control characters (`< 0x20`), then jump to "the next position of interest" with `trailing_zeros`. This is the same structure as simd-json's string scan: a long string with no escapes no longer has to be examined byte by byte.
3. Also build a mask that classifies structural characters `{ } [ ] : ,` and whitespace, so `jsonf`'s "read a sibling subtree that is not on the path" step (the recursion of `Scanner::value(Tokens::empty())`) can be skipped with a bracket-depth counter plus mask scanning. Strings are skipped wholesale by the scan above, so skipping runs at nearly memchr speed.
4. Portability: SSE2 is the x86_64 baseline, NEON on aarch64. Gate `std::arch` intrinsics with `cfg(target_arch)` and keep a scalar fallback. WASM uses the scalar path.

**Expected factor (estimated)**
- `json_get` / `json_has` / `json_type_of` / `json_valid_or_null` (function alone, documents of 100KB+): 2-4x. The longer the strings, the closer to the upper bound.
- String scanning in `json5_parse`: 2-3x.
- TOML string scanning: 2-3x.
- Through SQL: 1.1-1.6x for large documents, 1.0x for small ones (overhead dominates).
- **5x is not reachable in principle**: the current scanner is already a single-pass, branch-predictable dense loop, and SIMD only trims string and whitespace scanning. The path-following control flow itself remains.

**Risks (high)**
- Introducing unsafe code. A mistake in the boundary read (the final chunk) is immediate UB.
- Must keep a grammar byte-identical to serde_json (surrogates, depth 128, number overflow).
- Architecture differences and testing difficulty. A fuzz corpus is mandatory.

**Implementation cost: high** (400-700 lines plus fuzz tests). If adding a dependency is allowed, `memchr` (already in Cargo.lock as a transitive dependency of `regex`) can replace just the string search at lower cost.

---

### P2. Eliminating string copies

**Target functions**
- `json_extra::text_arg` (`json_extra.rs:85-87`): because `util::s` returns a `String`, the whole document is copied on every call.
- `json5::text` (`json5.rs:65-67`), `yaml_json::text_arg` (`yaml_json.rs:87-89`), `toml_parse::text_arg` (`toml_parse.rs:70-72`): likewise an owned `String`.
- String output in `jsonf::materialize` (`jsonf.rs:544-574`) and `json_valid_or_null` (`jsonf.rs:865-871`): copied once more on the output side.
- `json5::pointer_tokens` / `unescape_token` (`json5.rs:654-680`): allocates a `String` per token even without escapes.
- `yaml_json::path_tokens` (`yaml_json.rs:991-1008`), `json_extra::tokens` (`json_extra.rs:221-229`).

**How it works**
- Borrow arguments as `&str` via `ctx.get_raw(i).as_str_or_null()` (the same as `jsonf::text`).
- For output, use `ToSqlOutput::Borrowed(ValueRef::Text(..))` and return a substring of the input directly (safe because SQLite copies the result when the function returns). `json_valid_or_null` stops doing `doc.to_string()`.
- Tokens become `Cow<'_, str>`, owned only when there is an escape.

**Expected factor (estimated): 1.03-1.2x** (1.02-1.1x through SQL). Rationale: a 1MB memcpy is roughly 30-60us while serde_json parsing is 3-10ms/MB, so it barely helps tree-building functions. It helps relatively more for light scanning functions like `json_array_len`, or functions whose output is the input itself like `json_valid_or_null`. For small documents, saving one heap allocation (tens of ns) helps.

**Risk: low** (only lifetimes change). **Implementation cost: low** (5-20 lines per file).

---

### P3. Lazy path resolution (validate everything, build only the path)

**Positioning**: `jsonf`'s `Scanner` already works this way (one-pass scan, implemented). This proposal extends the same principle to the other 4 modules.

**Target functions**
- `json5_get` (`json5.rs:641-650`): currently `parse_document → into_value()` (convert the whole tree) → `value_at`.
- `yaml_get` / `yaml_array_len` (`yaml_json.rs:1012-1044`): turn the whole document into `Value` and then navigate.
- `toml_get` / `toml_array_len` (`toml_parse.rs:622-678`): build the whole `Document` and then navigate.
- `ini_get` (`yaml_json.rs:953-956`): build every section into a `BTreeMap` and then look it up.
- `json_array_at` (`json_extra.rs:189-204`): turn the whole array into `Value` and then `get`.

**How it works**
- **To keep semantics unchanged, the whole document is always validated** (currently invalid documents return NULL too). What changes is that "validation also builds only the value on the path".
- JSON5: pass the target token sequence to `Parser`; when `parse_value` sees a value off the path, validate it and discard it without building a `Node`. At the end, call `into_value()` only on the relevant `Node`.
- YAML: since it is a line-oriented parser, off-path blocks are skipped by following indentation (still validating scalars). It could also stream without building `Vec<Line>` (combine with P12).
- TOML: validate each line's key and value, but do not insert off-path values into the `Map`. Keep the `explicit` / `closed` consistency checks.
- INI: validate line by line while keeping only the final value of the target section and key (duplicates: last wins).
- Arrays: count elements from `[`, convert only the target index to `Value`, and skip-validate the rest.

**Expected factor (estimated)**
- `ini_get` (large INI, tens of thousands of lines): 3-6x, because the line scan is cheap and the `BTreeMap` + `String` allocations can be removed. **Within 5x range**.
- `json5_get` (large document): 2-4x.
- `yaml_get` / `toml_get` / `toml_array_len` / `yaml_array_len`: 1.5-3x.
- `json_array_at` (large array): 2-4x.
- Through SQL: 1.3-4x for large documents.
- **Why 5x is hard**: the cost of full validation remains. `Value` construction is roughly 50-70% of total parse time (estimated), so even eliminating construction entirely tends to cap at 2-3x (only INI, where construction is a larger share, reaches 5x).

**Risk: medium**. Needs differential tests for duplicate-key last-wins, ordering (key sorting from `BTreeMap`), NULL for invalid documents, and empty-container handling.

**Implementation cost: medium** (100-200 lines per format).

---

### P4. Faster number parsing

**Target functions**
- `json5::Parser::parse_decimal_number` (`json5.rs:398-434`): `normalize_number` allocates a `String` and calls `serde_json::from_str` for every number.
- `jsonf::Scanner::number` (`jsonf.rs:445-495`): a fast path exists, but risky tokens call serde.
- `toml_parse::scalar_value` (`toml_parse.rs:512-579`): multi-pass classification + `Cow` + `parse::<f64>`.
- `jsonf::sum_array_text` (`jsonf.rs:731-823`): integers are already fast; only decimal tokens go to serde.

**How it works**
- Accumulate integer digits into a `u64` and fall back to serde/`f64` only on overflow (turn the `sum_array_text` technique into a shared helper).
- For decimals, read the mantissa (`u64`), the decimal-point position, and the exponent yourself and assemble the `f64` with `mantissa as f64 * 10f64.powi(exp)`. Delegate boundary cases that may not match serde (extreme exponents, `-0`, beyond `u64::MAX`) to serde.
- For JSON5 normalization, write into a stack buffer `[u8; 32]` and borrow via `str::from_utf8` (zero allocations).
- For TOML, make token classification one pass, parse integers directly as `i64`, and keep the existing `valid_float` for decimals.

**Expected factor (estimated)**
- `json5_parse` (number-heavy document): 2-3x.
- `json_valid_or_null` / `json_get` (number-heavy): 1.2-1.6x.
- `toml_to_json` (number-heavy): 1.2-1.5x.
- Through SQL: 1.1-1.5x.
- 5x: impossible. Numbers are only part of the document, so Amdahl's law caps the gain.

**Risk: medium**. Must match serde_json's number representation exactly (`1e2` → `100.0`, `-0` → `-0.0`, `u64::MAX` stays an integer). Cross-check random number strings against serde with `proptest` or similar.

**Implementation cost: medium** (~150 lines of shared helper plus differential tests).

---

### P5. Memory pool / arena

**Target functions**: all tree-building functions in `json_extra`, `json5::Node`, YAML `Value`, TOML `Document::root`.

**How it works**
- Create an arena (a simple bump allocator) per call and place a borrowed tree that lives only within the phase (`JsonNode<'a>`, where strings are `&'a str` into the input) instead of `Value`. Only the output becomes an owned `String`.
- Alternative: serde_json's `Map` defaults to `BTreeMap`. During parsing, append to `Vec<(String, Value)>` and, keeping the last of duplicate keys, stable-sort and deduplicate at the end to produce the same output order as a `BTreeMap`. Contiguous memory improves cache efficiency.
- Store strings together in the arena to reduce `String` header allocations.

**Expected factor (estimated): 1.2-2x** (1.1-1.5x through SQL). 5x: impossible, because the syntax-analysis part of parsing remains.

**Risk (high)**: `serde_json::Value` is not arena-friendly, so rewriting every function to a custom tree type has a large blast radius. Lifetime complexity grows. **Implementation cost: high** (500+ lines).

---

### P6. Streaming (event stream / SAX-style traversal)

**Target functions**: `json_keys` / `json_values` / `json_array_len` / `json_array_at` / `json_flatten` / `json_walk_paths` / `json_sum_values` / `json_paths` / `json_format` (`json_extra.rs`, `jsonf.rs`), `yaml_keys` / `yaml_array_len`, `toml_keys`, `ini_keys`, `json5_keys`.

**How it works**
- Evolve an event stream for JSON, `enum Event<'a> { StartObject, Key(&'a str), StartArray, Number(&'a str), String(&'a str), Bool, Null, EndObject, EndArray }`, out of `jsonf::Scanner`. Strings borrow spans of the input (decoding happens only on output).
- Each consumer just folds events:
  - `json_array_len`: read and discard events per element (do not build subtrees).
  - `json_array_at`: stringify only the element at the index.
  - `json_keys` / `json_values` / `json_flatten` / `json_walk_paths`: keep the path as indices in a `Vec<usize>` and extract only the needed positions.
  - `json_format`: format directly from events (without going through `Value`).
  - `toml_keys` / `ini_keys`: collect leaf paths directly from the line parser.
- **Ordering trap**: `serde_json::Map` defaults to `BTreeMap`, so current output is in key order. The event stream arrives in document order, so emitting directly would change behavior. Child event spans must be collected per object and sorted by key (still cheaper than building `Value`).

**Expected factor (estimated)**
- `json_array_len` (large array): 3-6x. **Within 5x range** (element construction is dropped entirely).
- `json_array_at`: 2-4x.
- `json_keys` / `json_values`: 2-3x (sorting remains).
- `json_flatten` / `json_walk_paths`: 1.5-3x (output construction is the bottleneck).
- `json_format` / `json_paths`: 2-3.5x.
- Through SQL: 1.3-4x for large documents.

**Risk (high)**: output order, duplicate-key last-wins, number normalization. Differential tests are mandatory. **Implementation cost: high**.

---

### P7. Using `serde_json::value::RawValue`

**Target functions**
- `materialize` in `json_get` (`jsonf.rs:544-574`): currently the final array/object value is re-parsed with `serde_json::from_str::<Value>` and re-serialized with `to_string` (once in the scan, once in materialize).
- `json_set_path` / `json_remove_path` (`json_extra.rs:265-357`), `json_merge` / `json_deep_merge` (`json_extra.rs:409-451`), and `test` in `json_patch_apply` (`json_extra.rs:630-673`).

**How it works**
- Enable serde_json's `raw_value` feature and hold a "validated raw span" as `Box<RawValue>`. `json_get` returns the span from the scan as a `RawValue`, avoiding conversion to `Value`.
- However, the current `json_get` compacts containers and normalizes numbers. For full backward compatibility, provide an emitter that directly does "remove whitespace + normalize only numbers with `serde_json::Number`" from the span.
- For `set` / `remove`, carry unchanged subtrees as `RawValue` and convert only the modified path to `Value` (to embed a `Value` into a `RawValue`, use `serde_json::value::to_raw_value`).
- `test` should compare after number normalization, not on raw bytes.

**Expected factor (estimated)**
- `json_get` returning a large subtree: 1.5-2.5x.
- `json_set_path` / `json_remove_path`: 1.2-1.8x.
- `json_merge` / `json_deep_merge`: 1.3-2x.
- Through SQL: 1.1-2x.
- **5x: impossible**. The final output serialization cost remains.

**Risk: medium** (adding a feature, output compatibility, `RawValue` comparison semantics). **Implementation cost: medium**.

---

### P8. Precomputing indices

**Target functions**
- `json5_has_trailing_comma` (`json5.rs:592-635`): after `parse_document` parses the whole text, it scans from the start again to find commas (2 passes).
- `json_patch_apply` (`json_extra.rs:612-623`): re-resolves the path for each operation.
- `json_sort_keys` (`json_extra.rs:542-581`): a two-stage "check sorted → rebuild" (conditional, so already fine).
- `json_paths` / `json_flatten` (`jsonf.rs:649-712`, `json_extra.rs:506-538`): growing and shrinking the path buffer.

**How it works**
- **Fused scanning** that gathers several pieces of information in one pass: `json5_has_trailing_comma` only needs one scan if it records "the comma is followed by whitespace only, then `}` / `]`" during the parse.
- `patch_apply` caches the common prefix of operation paths to reduce re-descent in `parent_mut`. But changes invalidate the cache, so look ahead at the operation sequence and batch only consecutive operations on the same parent.
- **Cross-call caching is not possible**: scalar functions are stateless and the document changes every row. Caching by document hash would require table functions or session state, which is outside this design. So the benefit of "precomputing indices" is limited to multiple scans within one call.

**Expected factor (estimated)**
- `json5_has_trailing_comma`: 1.5-2.5x.
- `json_patch_apply` (many operations): 1.2-1.5x.
- `json_sort_keys`: 1.1-1.3x.
- Through SQL: 1.1-1.5x. **5x: impossible**.

**Risk: low-medium** (that the fused scan does not change semantics). **Implementation cost: low-medium**.

---

### P9. Precompiling JSON Pointer

**Target functions**
- `json5::pointer_tokens` / `unescape_token` (`json5.rs:654-680`): copies every token into a `String`.
- `jsonf::Tokens` (`jsonf.rs:110-168`): `clone`s the `Split` per element (`jsonf.rs:296`, `348`). Pointer-escape validation runs every time.
- `json_extra::tokens` (`json_extra.rs:221-229`): allocates a `Vec<Cow>` per call.

**How it works**
- Compile the pointer once into `SmallVec<[Token; 8]>` (or a fixed array plus length), holding borrowed tokens as `&str` plus an escape flag.
- Only tokens containing escapes become owned.
- `Scanner` holds the token sequence by reference and stops `clone`-ing.

**Expected factor (estimated): 1.02-1.15x** (1.2-1.3x for long pointers or many operations). **5x: impossible**. It is close to noise compared to parsing the whole string, but the cost is low so it is worth doing along the way.

**Risk: low**. **Implementation cost: low**.

---

### P10. Single-buffer YAML writer

**Target functions**: `json_to_yaml` → `render_yaml` (`yaml_json.rs:589-659`), `yaml_string` (`yaml_json.rs:663-734`).

**How it works**
- Replace `render_yaml`'s "return a `String` per node, re-split by the parent with `lines()`" with direct writing via `fn write_yaml(out: &mut String, value: &Value, indent: usize)`.
- Replace `format!` with `out.push_str` / `write!`. For indentation, slice from a reused padding buffer rather than `" ".repeat()`.
- Pre-size with `with_capacity` estimated from the `json_to_yaml` input length.
- Integrate `yaml_string`'s `has_special` scan into a single `chars()` pass (it is already one pass, but merge the parts duplicated with `looks_numeric` and the `reserved` check).

**Expected factor (estimated): 2-4x** (3-5x for deep documents). The output character count itself is the lower bound, so extremely large documents can reach 5x. **5x is in range only for "large, deep documents"**.

**Risk: low** (existing tests verify exact output strings). **Implementation cost: low-medium**.

---

### P11. Byte-oriented JSON5 parser

**Target functions**: `Parser::peek` / `peek_at` / `bump` / `eat` / `skip_ws` / `parse_string` / `parse_identifier` / `parse_decimal_number` (`json5.rs:106-435`).

**How it works**
- Keep `text: &str` but advance `pos` in bytes and do ASCII checks with `bytes[pos]`.
- Scan strings byte-wise for `"` / `\` / control chars / newlines (P1's SIMD can apply too). Multi-byte characters never appear as delimiters, so searching for ASCII delimiters never breaks UTF-8 boundaries (the same argument as `strip_comments`; see the comment at `json5.rs:484-486`).
- `peek_at(1)` uses a byte position + `chars().next()` instead of `chars().nth(1)`.
- Identifiers get an ASCII fast path (`[A-Za-z0-9_$]`) plus a Unicode fallback.
- Numbers share the helper with P4.

**Expected factor (estimated): 2-4x** (3-5x for string-heavy documents). 1.5-3x through SQL. **5x is within range for long-string documents**.

**Risk: medium** (UTF-8 handling, escapes, surrogates). **Implementation cost: medium**.

---

### P12. Streaming and capacity reservation for line-oriented parsers

**Target functions**
- `yaml_lines` (`yaml_json.rs:104-168`): allocates a whole `Vec<Line>`.
- `parse_ini` (`yaml_json.rs:772-815`): a double `BTreeMap`.
- `Document::parse` / `open_header` / `assign` (`toml_parse.rs:106-214`): two `HashSet`s and a `Vec<String>`.
- Argument copies (overlaps with P2, but do it together here).

**How it works**
- YAML: recursive descent over an iterator with one line of lookahead instead of a `Vec<Line>`. Indentation stays a byte count.
- INI: `ini_parse` / `ini_to_json` still need a `Map` output, but `ini_get` / `ini_keys` become lazy scans (P3). Reserve `sections` capacity from the number of `[section]` occurrences.
- TOML: allocate `explicit` / `closed` only for documents that have headers or inline tables (`Option<HashSet>`). `with_capacity` for `root` at roughly lines/4 (serde_json's `Map` is a `BTreeMap`, so capacity reservation has limited effect; it only helps combined with P5's Vec idea).
- Keep `sections` as `Vec<String>` (needed for output).

**Expected factor (estimated)**
- YAML parse: 1.2-1.8x.
- TOML parse: 1.3-2x.
- INI: 1.5-2.5x (`ini_get` is 3-6x together with P3).

**Risk: low-medium**. **Implementation cost: medium**.

---

## 3. How to enforce the "parse JSON only once" principle

### 3.1 Definitions

Distinguish the terms.

- **Parse**: analyze syntax and obtain a meaningful structure (`Value`, event stream, spans).
- **Scan**: read the same text again (validation, delimiter search, indexing).
- **Serialize**: turn the result into SQL text.

Principle: **within one SQL call, never run the same input text through `serde_json::from_str` (or equivalent syntax analysis) more than once.** Scanning is allowed as many times as needed to reuse spans. Serialization happens once.

### 3.2 Current inventory (violations / near-violations)

| Function | Current state | Verdict |
|---|---|---|
| `json_get` | One validation scan → `materialize` re-parses the final subtree (`jsonf.rs:544-574`) | **Near-violation** (subtree only, but doubled) |
| `json5_get` | `parse_document` → `into_value()` converts the **whole document** to `Value` → uses only one path (`json5.rs:641-650`) | **Violation** (should convert only the needed subtree) |
| `json5_has_trailing_comma` | `parse_document` → byte-scans the whole text again (`json5.rs:592-635`) | **Violation** (2 passes) |
| `json_format` | To `Value` → pretty serialize | Legal (1 parse, 1 serialize) |
| `json_paths` | To `Value` → recursive output | Legal |
| `json_merge_patch` / `json_patch_apply` | Document once + patch once | Legal (separate inputs count separately) |
| `yaml_get` / `toml_get` / `ini_get` | Build the whole document → use only one path | Legal but inefficient (improved by P3) |
| `json_sum` | One scan + numeric addition | Legal |
| `yaml_to_json` / `toml_to_json` / `json5_parse` | 1 parse + 1 serialize | Legal |

### 3.3 How to enforce it

1. **Code convention**: state at the top of each module: "at most one `from_str` per input text per call; the only exception is materializing the final span".
2. **Enforce with types (recommended)**: create a `ParseOnce<'a>` wrapper for tests. `ParseOnce::parse()` hits a `debug_assert!` on the second call. Running every function's unit tests through this wrapper mechanically detects double parsing.
3. **Differential tests**: compare before and after on the same corpus (serde_json's test suite, local YAML/TOML samples, fuzz-generated documents) and verify byte-identical output. Extend `test/test_json.py` and `fuzz/`.
4. **Benchmark floor**: add JSON/YAML/TOML cases to `tools/bench_deep.py` and record the pre-improvement ops/s as the floor (following `docs/PERFORMANCE.md`'s "below 1.3x is noise" standard).
5. **Review angle**: make `rg 'from_str|to_value|to_string' src/modules/json*.rs src/modules/yaml_json.rs src/modules/toml_parse.rs` a PR checklist item, and explain in a comment at each occurrence "which time is this".

### 3.4 Exceptions

- Multiple independent inputs (document and patch, YAML and INI, ...) each count once.
- Final-value conversions like `materialize` are acceptable because they cover only that span, not the whole document (though P7 reduces them).
- The operation sequence in `json_patch_apply` is applied in memory after parsing the patch once (no re-parse).

---

## 4. Classifying the realism of 5x

### 4.1 Criteria

- **Function alone** (pure-function microbenchmark): can algorithmic improvement reach 5x?
- **Through SQL** (real use): does it satisfy `w >= 11.2us` from §0.1? For small documents, even a zero-cost function is not 5x.
- All estimated. A document size of 100KB or more counts as "large".

### 4.2 Functions where 5x is realistic (conditional)

| Function | Condition | Basis (estimated) |
|---|---|---|
| `ini_get` | Large INI, P3 lazy scan | Removes whole `BTreeMap` construction, leaving only line validation (3-6x) |
| `json_array_len` | Large array, P6 streaming | All element `Value` construction can be dropped (3-6x) |
| `toml_array_len` / `yaml_array_len` | Large document, P3 | Does not build anything off the path (2-3x, into 5x territory if the array is huge) |
| `json5_get` | Large JSON5, P3+P11 | Byte-oriented plus removing full-tree conversion (3-5x) |
| `json5_parse` | String-heavy, P11(+P1) | SIMD string scanning (3-5x) |
| `json_to_yaml` | Large, deep document, P10 | Per-node allocations become a single buffer (3-5x) |

### 4.3 Functions where 5x is impossible

| Function | Reason |
|---|---|
| `json_pointer_escape` / `json_pointer_unescape` | Targets are small. Through SQL, overhead dominates, so even a zero-cost function is not 5x |
| `json_has` / `json_type_of` / `json_get` (small document, single scalar) | `w << 11.2us`. Already a one-pass scan, and only grammar scanning remains |
| `json_sum` (small array) | Same. Numeric addition is already optimized |
| `json5_has_trailing_comma` (small document) | Fused scanning caps it around 2x |
| `json_set_path` / `json_remove_path` / `json_merge` / `json_deep_merge` / `json_patch_apply` | As long as input/output normalization (BTreeMap order, compact form, number normalization) is preserved, full re-serialization is needed. 2-3x ceiling |
| `json_sort_keys` | Needs validation + sorting + output. Around 2x |
| `toml_keys` / `toml_sections` | Needs full-text validation. Around 2x |
| `json_keys` / `json_values` (JSON) | Output requires key order, so sorting remains. 2-3x |
| `yaml_get` / `toml_get` (medium size) | Full validation remains. 1.5-3x |

### 4.4 What could reach 5x if the spec changed

- `json_set_path` / `json_remove_path` / `json_merge`: if the output changed from "normalized compact JSON" to "a text splice that preserves the original formatting", full re-parse and re-serialize could be avoided, reaching 3-8x (estimated). But the return-value semantics change, so it is safer to add it as a separate function (e.g. `json_set_raw`).
- `json_get`: if container output changed from "compact normalized" to "the original span", `materialize`'s re-parse disappears entirely (2-3x, 5x territory for large subtrees). Likewise, a separate function is recommended.

---

## 5. Recommended implementation order

1. **Phase 1 (low risk, low cost)**: P2 (borrowed args), P9 (pointer), P10 (YAML writer), P8's fused scan, P4's JSON5 numbers. This far should give 1.1-2x through SQL and 2-4x for YAML output (estimated).
2. **Phase 2 (medium cost, medium risk)**: P3 (lazy path, INI/JSON5 first), P11 (JSON5 byte-oriented), P12 (line-oriented).
3. **Phase 3 (architecture)**: P6 (event stream) → P7 (RawValue) → P5 (arena, only if needed).
4. **Phase 4 (SIMD)**: P1. Measure against the plain implementation up to Phase 3 before deciding (adding it first would lose the comparison baseline).

After each phase, run the JSON cases in `tools/bench_deep.py` and the differential tests, and append the measurements to `docs/PERFORMANCE.md`.

---

## 6. Measurement and validation plan

- **Benchmark matrix**: document size (1KB / 10KB / 100KB / 1MB) × shape (deep / wide / string-heavy / number-heavy / large array) × function (3-5 per module). Add `json_*`, `yaml_*`, `toml_*`, `ini_*`, `json5_*` to `tools/bench_deep.py`.
- **Both through SQL and function-only**: the SQL layer via `tools/bench_deep.py`, function-only via a small bench inside `#[cfg(test)]` (or criterion as a dev-dependency).
- **Differential tests**: keep the pre-change implementation as a test-only module and compare exhaustively over the corpus. Since output is `Option<String>`, exact comparison works.
- **Fuzz**: add JSON5/YAML/TOML/INI targets to `fuzz/`. Check panics, infinite loops, the depth limit, and UTF-8 boundaries.
- **Numbers**: the factors in this design are estimates and must be replaced with measurements after implementation. Follow `docs/PERFORMANCE.md`'s policy (below 1.3x is noise).

---

## 7. Summary

- The biggest leverage is "do not build a `Value` tree" (P3/P6/P7). Grammar scanning of parsing fundamentally remains, but node allocation, string allocation, and re-serialization can be cut.
- 5x is realistic only in function-only benchmarks, or for functions where construction cost dominates, such as INI, array length, the YAML writer, and JSON5 (estimated).
- To aim for 5x through SQL, the baseline work must exceed 11us (the arithmetic derived from the 2.8us overhead).
- "Parse JSON only once" is mechanically enforced with the `ParseOnce` wrapper and differential tests.
- As long as output normalization (key order, compact form, number representation) is preserved, 5x for the `set` / `merge` family is impossible. If the spec changes, add it as a separate function.

**Again: every factor in this document is an estimate, not a measurement. Always verify with benchmarks at implementation time.**
