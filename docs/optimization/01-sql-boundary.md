# Strategy for Reducing the Fixed Cost at the SQL Boundary

- Status: design document (no implementation, proposal only)
- Scope: `sqlite-everything` (rusqlite 0.44.0 / SQLite 3.50.4 host)
- Created: 2026-12-19
- Related: [docs/PERFORMANCE.md](../PERFORMANCE.md), [docs/BENCHMARKS.md](../BENCHMARKS.md), [docs/ARCHITECTURE.md](../ARCHITECTURE.md)

Number legend:

- **[measured]** A value measured on this machine for this investigation (conditions in §1).
- **[estimated]** A value derived from reading the code or from a model. Not a confirmed value.
- **[code]** The mechanism was confirmed in the source (not a number).

**Overview.** This document analyzes how much of a single SQL function call is spent on the boundary between Python, rusqlite and SQLite, and how much is spent on the actual work. The conclusion is that for short inputs the boundary dominates: even with a zero-cost function body, a single scalar call cannot be made more than 2.5x faster. Only batching many rows/elements into one UDF call (option D) can reliably exceed 5x, so D is the recommended priority, with option A (borrowing arguments) as a prerequisite.

---

## 0. Executive summary

1. **[measured]** Passing a 176-byte TEXT value through one scalar UDF costs about 3.4-3.5 µs. The breakdown is roughly 1.4 µs for the host (Python's execute+fetch), 1.2-1.6 µs of extension-specific fixed cost, and about 0.5 µs proportional to the number of bytes.
2. **[measured]** Chaining 8 UDFs costs 9.7 µs. That is +0.9 µs per stage, so the fixed cost is additive: every extra call pays the boundary again.
3. Therefore, keeping the "one call = one function" shape, even making the function body free gives only 1.2x, and even making the extension-specific boundary cost free gives at most 2.5x for a single call **[derived from measurement]**. Reaching 5x requires increasing "the amount of work done per boundary crossing".
4. The only approach that reliably exceeds 5x is **batching N rows/elements into a single UDF call** (option D in §6; 7-15x at N=1000 **[estimated]**).
5. Priority: **D (batching via aggregate + array map)**. As a prerequisite, A (borrowing arguments) must be done at the same time (§8).

---

## 1. Measurement method and caveats

Environment:

| Item | Value |
|---|---|
| OS | Windows |
| CPU | Intel Core i7-14700 (28 logical) |
| Host | `sqlite3` from Python 3.14.7 (SQLite 3.50.4) |
| Extension | `sqlite_everything.dll` release build (LTO, codegen-units=1, strip), 7,292,416 B, built 2026-12-19 12:50 (newer than the source change at 12:49 the same day) |
| Input | 176 B (repetitions of `"The quick brown fox jumps over the lazy dog 0123456789 "`) |
| Measurement | `cur.execute(sql, args).fetchone()` 30,000 times, repeated 7 times, median |
| Fit | Least squares fit of `t(n) = a + b·n` over 5 sizes: 16, 64, 176, 512, 1760 B |

Caveats:

- The numbers are **end-to-end values including the host (Python)**. They are not the time of the extension alone.
- Single machine, single run. The variation of `a` is on the order of 0.1-0.5 µs **[measured]** (over the past 3 runs, `a` for slugify fluctuated between 2.44 / 2.92 / 2.94 µs).
- `b` (the per-byte part) is easily affected by the cache near 1760 B and has large uncertainty **[estimated]**.
- Only relative differences within the same run are meaningful for comparisons.

---

## 2. Internal structure of the rusqlite boundary

### 2.1 Types and the call chain [code]

```
Context<'a> { ctx: *mut sqlite3_context, args: Values<'a> }   // functions.rs:87-90
Values<'a>  { args: &'a [*mut sqlite3_value] }                // types/raw_value.rs:16-18
```

The path of `Context::get::<T>(i)` (functions.rs:131-133):

```
Context::get
  → Values::get                     raw_value.rs:46-48   （self[idx].get(idx)）
  → Index<usize> for Values         raw_value.rs:87-94   (RawValue::from_ptr: pointer reinterpretation only)
  → RawValue::get<T>                raw_value.rs:178-191 (FromSql + error mapping)
  → RawValue::get_raw               raw_value.rs:196-198
  → ValueRef::from(&RawValue)       raw_value.rs:220-224
  → ValueRef::from_value            types/value_ref.rs:212-256
```

`Context::get_raw(i)` (functions.rs:156-158) is just `Values[i].get_raw()`.

The FFI calls that `ValueRef::from_value` issues per type:

| SQLite type | FFI calls | Breakdown (value_ref.rs:216-254) |
|---|---|---|
| TEXT | 3 | `sqlite3_value_type`, `sqlite3_value_text`, `sqlite3_value_bytes` |
| BLOB | 3 | `sqlite3_value_type`, `sqlite3_value_blob`, `sqlite3_value_bytes` |
| INTEGER | 2 | `sqlite3_value_type`, `sqlite3_value_int64` |
| REAL | 2 | `sqlite3_value_type`, `sqlite3_value_double` |
| NULL | 1 | `sqlite3_value_type` |

For TEXT, `sqlite3_value_text` calls `sqlite3ValueText(pVal, SQLITE_UTF8)` and, if the value is `MEM_Str|MEM_Term` and already UTF-8, simply returns a pointer to the existing buffer (sqlite3.c:88250-88263). **No copy happens here.** Only when BLOB/INTEGER/REAL is converted to text does SQLite allocate.

### 2.2 The extra copy in `get::<String>` [code]

- `FromSql for String`: `value.as_str().map(ToString::to_string)` (from_sql.rs:201-206)
  - `as_str()` = **full-buffer UTF-8 validation** via `std::str::from_utf8`
  - `to_string()` = **heap allocation + memcpy**
- `FromSql for Option<T>` just adds a NULL branch (from_sql.rs:286-294).

In other words, even though `ValueRef::Text(&[u8])` is already a borrow, `get::<String>` always copies it once.

### 2.3 Copying the `String` return value [code]

- `ToSql for String/str`: `assign_transient_text` (to_sql.rs:235-247)
- `Assign::assign_transient_text` → `assign_text_slice` → `assign_raw_text` (assign.rs:199-220)
- `assign_raw_text`, when length > 0, calls `sqlite3_result_text64(ctx, ptr, len, SQLITE_TRANSIENT, SQLITE_UTF8)` (assign.rs:164-196)
- On the SQLite side: `setResultStrOrError` → `sqlite3VdbeMemSetText`; because of `SQLITE_TRANSIENT` this becomes `sqlite3VdbeMemClearAndResize` + `memcpy` (sqlite3.c:88004-88020, 88055-88094, 95272-95312, 95474-95499)

So the return value is **built as a Rust String and then copied once more into SQLite's Mem**. Only for length 0 does `assign_empty_text` (SQLITE_STATIC, len 0) avoid the copy (assign.rs:171-174).

### 2.4 Indirection in loadable extensions [code]

In a `loadable_extension` build, every SQLite API call goes through `sqlite3_api_routines`. The generated code does, every time:

1. An Acquire load of an `AtomicPtr`
2. A null assert
3. A transmute to the function pointer
4. An indirect call

(Example: `sqlite3_value_text` is `bindgen_bundled_version_ext.rs:4583-4597` in libsqlite3-sys 0.41.0.)

This is on the order of a few ns per call **[estimated]**. With 4 such calls for one TEXT input/output, the total is about 10-20 ns **[estimated]**, so it is not the main cause of the microsecond-scale fixed cost.

### 2.5 The trampoline [code]

`call_boxed_closure` (functions.rs:603-627) does the following for every UDF call:

- `catch_unwind` (panic boundary)
- retrieve the `Box<F>` via `sqlite3_user_data`
- construct `Context` and `Values::from_raw_parts`
- indirectly call the `Box<F>`
- `sql_result` → `SqlFnOutput::into_sql` → `ToSql`/`assign_*`

---

## 3. Cost breakdown per call [measured]

n = 176 B. `a` = fixed cost (µs), `b` = per-byte cost (ns/B), `t(176)` = a + 176b.

| Case | a | b | t(176) | Interpretation |
|---|---:|---:|---:|---|
| `select 1` | 1.407 | -0.03 | 1.40 | Host round trip + VM only |
| `select ?` (TEXT bound) | 2.198 | 0.14 | 2.22 | Binding +0.79 |
| `select pi()` | 1.642 | -0.02 | 1.64 | Built-in 0-arg +0.23 |
| `select now_unix()` (UDF→INT) | 1.688 | -0.02 | 1.68 | UDF trampoline +0.28 |
| `select sx_version()` (UDF→TEXT) | 2.177 | 0.02 | 2.18 | TEXT result +0.49 |
| `select starts_with_ci(?, '')` (TEXT 1 arg→INT) | 2.620 | 0.61 | 2.73 | Argument read +0.14 (after subtracting the trampoline) |
| `select word_count(?)` | 2.551 | 2.26 | 2.95 | |
| `select slugify(?)` | 2.942 | 3.21 | 3.51 | |
| `select reverse(?)` | 2.981 | 2.19 | 3.37 | |
| `select truncate(?, 100000000)` | 2.980 | 1.73 | 3.28 | |
| `select upper(?)` (built-in) | 2.584 | 0.79 | 2.72 | For comparison with Rust UDFs |

What we can read from this:

- The host round trip is the largest single item (about 1.4 µs) **[measured]**.
- The UDF trampoline itself is about 0.28 µs **[measured difference]**.
- Storing a TEXT return value (including SQLite's copy) is about 0.4-0.5 µs **[measured difference]**.
- Reading one TEXT argument is 0.1-0.2 µs plus the per-byte part **[measured difference + estimated]**.
- At 176 B, for slugify the per-byte part is 0.57 µs (16%) and the fixed cost is 84% **[measured]**.

### 3.1 Resource ledger for one text→text call [code + estimated]

Using `slugify(x)` as an example (TEXT input, TEXT output):

| Resource | Count | Where |
|---|---:|---|
| Rust heap alloc/free | 2 | input `String` in `text_arg`, output `String` from `slugify` |
| SQLite heap alloc/free | 1 | result copy for `SQLITE_TRANSIENT` |
| memcpy | 3 | input copy / body→output / output→SQLite Mem (n+1 B) |
| UTF-8 validation | 1 | `String::from_utf8_lossy` |
| Indirect FFI | 4 | 3 arguments + 1 result |

With two arguments, Rust allocations become 3 and FFI calls become 7.

---

## 4. Where `String` is allocated today

### 4.1 Argument side

| Location | Code | What the allocation is for |
|---|---|---|
| `src/modules/text.rs:192-198` `text_arg` | `String::from_utf8_lossy(t).into_owned()` | Copies TEXT/BLOB every time. Even for valid UTF-8, `Cow::Borrowed` → `into_owned()` allocates and copies. Invalid bytes allocate a replacement string. |
| Same | `n.to_string()` | Allocates an INTEGER as a decimal string. |
| `src/util.rs:19-22` `s` | `ctx.get::<Option<String>>(i)?` | `as_str` (validation) + `to_string` (allocate + copy). Anything but TEXT is a type error. |
| `src/util.rs:26-28` `opt_s` | `ctx.get(i)` (`Option<String>`) | Same as above (NULL allowed). |

Call-site scale [measured count]:

| Pattern | Occurrences | Files |
|---|---:|---:|
| `text_arg(ctx, …)` | 192 | 15 |
| `s(ctx, …)` (`util::s`) | 459 | 55 |
| `opt_s(ctx, …)` | 22 | 5 |
| Total | **673** | - |

Files with many `text_arg(ctx`: `array_extra.rs` 50, `text.rs` 42, `json_extra.rs` 20, `yaml_json.rs` 15, `parse_extra.rs` 13, `mathf.rs` 10, `toml_parse.rs` 8, `xlsx_write.rs` 8, `zip_write.rs` 7.

Registration scale: 849 scalar functions, 20 aggregates, 17 windows, 6 vtab modules [measured count].

### 4.2 Return side (exhaustive for text.rs)

Registered functions that return `String` (line numbers are where they are defined):

`slugify` (211), `normalize_ws` (240), `title_case` (256), `camel_case` (319), `snake_case` (328), `reverse` (343), `truncate` (352), `strip_html` (378), `split_part` (471), `pad_left` (535), `pad_right` (543), `soundex` (766), `unaccent` (820), `casefold` (890), `escape_like` (939), `repeat` (`repeat_checked`, 361), `regex_replace` (158), `regex_extract` (`Option<String>`, 143-157; internally also allocates `m.as_str().to_string()`).

text.rs registers 27 scalars. Of those, 18 return TEXT (or `Option<TEXT>`).

Those returning `i64`/`f64`/`bool` use `sqlite3_result_int64`/`double` and allocate nothing (`word_count`, `levenshtein`, `jaro`, `similarity`, `starts_with_ci`, `ends_with_ci`, `regexp`, `regex_match`).

### 4.3 Why `String` when `ValueRef` is already a borrow

Because `text_arg` folds the coercion of three types (TEXT/BLOB/INTEGER) into a single `String` API [code]. A `Cow<'a, str>` or a small enum (borrowed / allocated / integer buffer) would let us keep the coercion while avoiding the copy. `util::s` has the same problem because it returns `Option<String>`.

---

## 5. Quantitative basis for "a function dominated by boundary fixed cost cannot reach 5x"

### 5.1 Upper bound for a single call [derived from measurement]

`slugify`, 176 B: `t = 3.51 µs`, `a = 2.94 µs`, per-byte part `= 0.57 µs`.

| Assumption | Remaining time | Speedup |
|---|---:|---:|
| Make the body and the per-byte part completely free (unrealistic) | 2.94 | **1.19x** |
| Also make the extension-specific fixed cost free, leaving only the host's 1.41 (impossible) | 1.41 | **2.49x** |

**For a single scalar call, no matter how clever the boundary becomes, 2.5x is the theoretical ceiling.** 5x is unreachable.

### 5.2 Upper bound for chaining [measured]

Chaining the same UDF k times in one expression (176 B):

| k | UDF chain µs | Increment per stage µs | Built-in `upper` chain µs |
|---:|---:|---:|---:|
| 1 | 3.35 | - | 2.73 |
| 2 | 4.50 | 1.15 | 3.15 |
| 3 | 5.28 | 0.97 | 3.50 |
| 4 | 6.07 | 0.91 | 3.79 |
| 5 | 7.03 | 0.92 | 4.16 |
| 6 | 7.64 | 0.86 | 4.58 |
| 7 | 8.67 | 0.89 | 5.39 |
| 8 | 9.71 | 0.91 | 5.78 |

- About 0.9 µs is added per stage (the fixed cost is additive) **[measured]**.
- Fully fusing k=8 (body cost 0) gives a theoretical ceiling of `9.71 / 3.35 = 2.9x` **[derived from measurement]**. Including realistic body cost, it is around 2x **[estimated]**.
- For reference: 8 chained built-in C functions still cost 5.78 µs. The boundary cost is not specific to Rust.

### 5.3 Long inputs change the picture

slugify on 5120 B is about 18 µs, mostly the per-byte part **[measured; first measurement including the 5120 B size]**. In that regime, reducing copies and improving algorithms directly help, and there is room for 5x. **"5x is impossible" is a conclusion limited to short inputs (fixed-cost dominated).**

### 5.4 Multi-row queries

The 1.4 µs host round trip happens once per statement, not per row. The per-row cost is `t - host ≈ 2.1 µs` (slugify 176 B) **[derived from measurement]**. As the row count grows, the host part is amortized, and in theory if the boundary were zero there would be room for more than 5x. But making the boundary zero is impossible: the feasible reductions (borrowing, static return values) are on the order of 0.2-0.7 µs, i.e. **only 1.1-1.5x** **[estimated]**. Even per row, 5x still requires "multiple jobs per crossing".

---

## 6. Options toward 5x

### 6.0 List

| # | Option | Mechanism | Scope | Implementation cost | Risk | Expected speedup (176 B, estimated) |
|---|---|---|---|---|---|---|
| A | Borrow all arguments | Change `text_arg` to `Cow<'a, str>` / a small enum. TEXT borrows via `as_str()`, BLOB is a lossy Cow, INTEGER uses a stack buffer | Every TEXT argument at all 673 sites | Medium | Low-medium | **1.02-1.2x** |
| B | Zero-copy return values | Return `StaticText(&'static str)` / `ArgSlice` implementing `SqlFnOutput` with `SQLITE_STATIC` | Static returns (`sx_version`, `sx_help`) and substrings of the input (`truncate`, `split_part`, no-op pad) | Low-medium | Medium (lifetime contract) | **1.05-1.15x** |
| C | Pipeline fusion | Run `sx_pipe(x, 'slugify\|reverse\|…')` as one UDF. The spec is cached in auxdata; intermediates are moved as `String` | Multi-stage transforms (k stages) | High | Medium | **k=8: 1.6-2.6x / k=32: 2-6x** |
| D | Batching via aggregate + array map | Aggregate rows into one array value (BLOB/JSON) and process N elements in one UDF with `sx_map(array, 'fn')` | Transforming a whole set | Medium-high | Medium | **N=1000: 7-15x** |
| E | Consolidate vtab row processing | Precompute per-row work in the cursor and make `xColumn` a pure read. Cache shared analysis | Multi-column TVFs | Medium | Low | **1.3-2.5x** |
| F | Prepared statement reuse | Enable rusqlite's `cache` feature and switch the vtab's `prepare` to `prepare_cached` | The vtab's `xFilter` | Low | Medium | **1.0-2x** (more when `xFilter` repeats during a join) |
| G | Auxdata cache | Store parsed constant arguments in `ctx.get_or_create_aux` | Regex patterns, pipeline specs | Low | Low | **1.02-1.1x** |
| H | Validated fast path | For TEXT, go to `&str` with just `from_utf8`, and skip re-validation if already validated | All text functions | Low-medium | Medium (invalid UTF-8) | **1.01-1.05x** |
| I | panic=abort / flag tuning | Remove the `catch_unwind` landing pad | Everywhere | Low | High (aborts the whole host) | **1.0-1.05x** |

### 6.1 Option A: borrow all arguments

- Mechanism: change `text_arg` into `TextArg<'a>`.
  - `TEXT` → `ValueRef::Text(t).as_str()` (borrow, UTF-8 validation only)
  - `BLOB` → `String::from_utf8_lossy(t)` (`Cow::Borrowed` if valid, allocate if not)
  - `INTEGER` → write into a 24-byte `[u8; 24]` stack buffer and return a `&str`
  - `NULL`/`REAL` → error
- Scope: `text_arg` 192 + `util::s` 459 + `opt_s` 22 = 673 sites. In the common TEXT case this removes 1 allocation and an n-byte copy.
- Implementation cost: medium. One helper, plus a mechanical change of callers from `&text_arg(...)?` to `text_arg(...)?.as_str()` (the compiler catches any missed site).
- Risk: low. The `ValueRef` lifetime is valid for the duration of the `Context`, and each function finishes using the value before returning. Keep the error message types intact.
- Expected speedup: 1.02-1.03x at 176 B, 1.1-1.2x at 5120 B **[estimated]** (the saving is one copy, computed from `b` in §3).
- Assessment: **irrelevant to 5x on its own.** But it is indispensable inside D/C.

### 6.2 Option B: zero-copy return values

- Mechanism: instead of `ToSql`, create a thin type that implements `SqlFnOutput` directly and calls `sqlite3_result_text64(..., SQLITE_STATIC, ...)`.
  - `StaticText(&'static str)`: constants for `sx_version`/`sx_help`.
  - `ArgSlice<'a>`: functions that return part of the argument (`truncate`, `split_part`, the no-op path of `pad`).
- Scope: among the 17 functions returning TEXT, those that need no new allocation.
- Implementation cost: low-medium (one type plus rewriting a few functions).
- Risk: medium. `SQLITE_STATIC` means "valid until the statement ends". Argument `Mem` is normally valid while the statement runs, but this depends on SQLite's specification. The safe choice is to restrict it to static string literals.
- Expected speedup: the 0.49 µs difference between `sx_version` and `now_unix` is the fixed cost of storing a result **[measured]**. Adding the 0.05 µs copy for 176 B gives about 0.5 µs saved → **1.10-1.15x** **[estimated]**.
- Assessment: does not reach 5x on its own.

### 6.3 Option C: pipeline fusion

- Mechanism: register `sx_pipe(x, spec)`. `spec` is a list of function names such as `'slugify>reverse>normalize_ws'`. Parse `spec` once via `ctx.get_or_create_aux` and expand it into a table of function pointers. Intermediate values are passed to the next stage as moved `String`s.
- Scope: multi-stage transforms that use k functions per row. Existing functions are reused as-is.
- Implementation cost: high (spec parser, function table, NULL/error propagation, documentation).
- Risk: medium (a larger API surface, mistakes in the spec string, auxdata lifetimes).
- Expected speedup: from the measured `chain(k)` and the fused `t_fused ≈ 3.35 + (k-1)·c_body` **[estimated]**:
  - `c_body` = 0.05-0.4 µs (depends on the function)
  - k=8: `9.71 / (3.35 + 7×0.05..0.4)` = **1.6-2.6x**
  - k=32: `31.2 / (3.35 + 31×0.05..0.4)` = **2.0-6.4x**
- Assessment: 5x requires k≈25 even for cheap functions (`c_body ≈ 0.05 µs`). For `c_body ≥ 0.18 µs` the asymptotic ceiling is below 5x, so it is unreachable in principle. With a realistic chain length of 5-10, it is around 2x.

### 6.4 Option D: batching via aggregate + array map

- Mechanism: aggregate rows into a single array value (existing `json_group_array`-like, or length-prefixed BLOB concatenation) → `sx_map(array, 'fn')` walks the N elements, runs each through the function and returns an array → expand with `json_each`/an array TVF.
- Scope: transforming a whole set. Boundary crossings drop from one per row to two per N rows (1 aggregate + 1 map).
- Implementation cost: medium-high (one aggregate + one map + a way to expand).
- Risk: medium. Memory for the intermediate array (N×element length), the query has to be rewritten, and ordering/NULL handling must be defined.
- Expected speedup: for N rows of 176 B elements **[estimated]**:
  - Today: `N × 2.1 µs` (per-row boundary cost, §5.4)
  - After batching: `N × c_agg + a_call + N × c_body`, with `c_agg ≈ 0.08 µs` **[estimated]** (measured 52 ns/row for the median aggregate + about 0.03 µs to write into the array)
  - With `c_body = 0.05-0.2 µs`, N=1000: `80 + 3.35 + 50..200 = 133-283 µs` versus `2100 µs` → **7-15x**
  - Even with `c_body = 0.4 µs` (heavy function), N=1000: `80+3.35+400 = 483` → **4.3x**
- Assessment: **the larger N is, the more the fixed cost is diluted to 1/N; this is the only approach that reliably exceeds 5x.**

### 6.5 Option E: consolidate vtab row processing

- Mechanism: for TVFs that currently compute every column in `VTabCursor::column`, precompute per row in `next()`/`filter()`. When several columns share the same analysis, keep the result in the cursor.
- Scope: TVFs that return several columns. `regex_find_all` already does this in `advance()` (regex_extra.rs:503-567); the target is TVFs that do not follow this shape. An audit is needed first.
- Implementation cost: medium (audit + fixing each TVF).
- Risk: low (does not change semantics).
- Expected speedup: if shared computation over k columns goes from k times to once, the computational part is up to k times faster, but the `xColumn` boundary cost remains → overall **1.3-2.5x** **[estimated]**.
- Assessment: does not reach 5x, but can help depending on how the TVF is used.

### 6.6 Option F: prepared statement reuse

- Mechanism: add `cache` to rusqlite's features in `Cargo.toml` (currently only `collation`, `functions`, `loadable_extension`, `vtab`, `window` **[code]**) and replace `conn.prepare(...)` inside vtabs with `prepare_cached`.
- Scope: `column_store.rs:424,435,511`, `csv_file_vtab.rs:410,426,478,489`, `vector_vtab.rs:293,374,443` and similar `xFilter`/internal queries.
- Implementation cost: low.
- Risk: medium (a cached statement could deadlock on re-entrancy on the same connection; memory).
- Expected speedup: if `xFilter` runs once, almost 1x. If `xFilter` repeats, e.g. in a nested-loop join, prepare time (a few µs to tens of µs **[estimated]**) dominates and **several times to 10x or more** is possible. Typically 1.0-2x.
- Assessment: irrelevant to scalar functions. A reliable improvement limited to vtabs.

### 6.7 Option G: auxdata cache

- Mechanism: with `ctx.get_or_create_aux(i, |vr| ...)` (functions.rs:192-207), keep the parsed constant argument alive for the duration of the statement.
- Scope: compiled regex patterns (currently a thread-local `HashMap` with a hash lookup every time: text.rs:22-41), the C pipeline spec.
- Implementation cost: low.
- Risk: low.
- Expected speedup: removing one hash lookup gives 1.02-1.05x **[estimated]**. The effect is large when combined with C to skip spec parsing.

### 6.8 Option H: validated fast path

- Mechanism: `ValueRef::Text` is not guaranteed by SQLite to be UTF-8 internally, so `std::str::from_utf8` validation is needed once. But do not validate twice: once in `text_arg`'s `from_utf8_lossy` and again in `get::<String>`'s `as_str`. Unifying on one validation in A is enough.
- Implementation cost: low.
- Risk: medium (`unsafe from_utf8_unchecked` is UB for invalid UTF-8).
- Expected speedup: 1.01-1.05x **[estimated]** (validation runs at GB/s scale).

### 6.9 Option I: panic=abort and others

- `[profile.release] panic = "abort"` removes the `catch_unwind` landing pad.
- Risk: high. A panic in any UDF aborts the whole host process. Not recommended for a library.
- Expected speedup: 1.0-1.05x **[estimated]**.

---

## 7. Combining the options

| Combination | Synergy | Expected speedup (estimated) |
|---|---|---|
| A + B | Removes copies on both input and output | 1.1-1.3x |
| A + D | Element processing inside the batch becomes borrow + move, minimizing `c_body` | **7-20x** (N=1000) |
| A + C | Intermediates inside the fusion become moves, so `c_body` is just the body | 2-6x (depends on k) |
| A + D + C | Apply a pipeline inside the batch | 10x or more is theoretically possible (estimated) |
| F + E | Removes both re-preparation and recomputation in vtabs | Depends on the vtab |

The important point is that **A is only 1.2x alone, but inside D/C it multiplies**. What reaches the 5x range is D (or C with a sufficiently large k), and A is its indispensable prerequisite.

---

## 8. Priority

**Top priority is D: "batching via aggregate + array map" (using A's borrowing helper internally).**

Reasons:

1. [measured] Each additional UDF stage in a chain costs about 0.9 µs. Fusion C is around 2x even at k=8, and 5x needs k≈25 even for cheap functions (unreachable in principle for `c_body ≥ 0.18 µs`).
2. [measured] The ceiling for a single call is 2.5x (§5.1). Even combining A/B/H/I gives about 1.3x.
3. [estimated] Only D dilutes the fixed cost to 1/N for large N, reaching 7-15x at N=1000. The per-row aggregate cost of 52 ns [measured] is only 2.5% of the 2.1 µs boundary cost.
4. It can reuse the existing aggregation machinery (stats.rs and others) and `array_extra`, and it does not change the behavior of existing functions (new functions only).

Plan:

1. Land A (`TextArg`) to stop the allocations at 673 sites.
2. Implement D (one aggregate + `sx_map` + a way to expand).
3. Add C (`sx_pipe`) in a form that can be reused as the spec argument of `sx_map`.
4. F (`prepare_cached` in vtabs) can proceed in parallel as an independent small improvement.

For the 5x goal, **D is the only real contender**. C does not reach it alone, but it pays off inside D.

---

## 9. Appendix: how to reproduce

The measurements were made with a script in a temporary directory (not included in the repository). The essentials:

```python
import sqlite3, statistics, time
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(r"...\sqlite_everything.dll")
con.enable_load_extension(False)
cur = con.cursor()

CASES = {
    "select 1": (),
    "select ?": ("The quick ... 176B ...",),
    "select now_unix()": (),
    "select sx_version()": (),
    "select starts_with_ci(?, '')": ("The quick ... 176B ...",),
    "select slugify(?)": ("The quick ... 176B ...",),
}
for sql, args in CASES.items():
    runs = []
    for _ in range(7):
        t0 = time.perf_counter()
        for _ in range(30000):
            cur.execute(sql, args).fetchone()
        runs.append((time.perf_counter() - t0) / 30000)
    print(sql, statistics.median(runs) * 1e6, "us")
```

`a`/`b` were obtained by least-squares fitting `t = a + b·n` to the medians for sizes 16, 64, 176, 512, 1760 B.

---

## 10. Not yet investigated / open items

- `util::s` is used at 459 sites, but this investigation did not check every caller's type coercion (TEXT only).
- The performance of the existing array aggregates usable for D (the `json_group_array` equivalent, `blob_array`) has not been measured.
- A full audit of the TVFs targeted by E has not been done.
- For long inputs (≥ 5 KB), `b` is noisy, and an accurate decomposition (copy / validation / body) has not been measured.
- Post-implementation numbers should be re-measured with the method in [docs/BENCHMARKS.md](../BENCHMARKS.md), not with this document's model.
