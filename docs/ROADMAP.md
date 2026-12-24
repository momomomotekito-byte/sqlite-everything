# Roadmap

sqlite-everything is a single loadable SQLite extension written in Rust: one
library, one `.load`, and a large catalog of functions, aggregates, collations,
virtual tables and tokenizers. This document records where the project stands
and what we would like to do next. It is intentionally conservative: items are
ordered by dependency and value, not by optimism, and nothing here comes with a
date.

## Where we are today

- **1,223 SQL functions and aggregates** across **129 modules** gated by Cargo features.
  Every family is a Cargo feature, so a slim build
  (`--no-default-features --features text,math`) is a first-class configuration,
  not an afterthought. `file_io` is deliberately opt-in and excluded from
  `full`.
- **Collations** (`NATURAL`, `UNICODE_NOCASE`, `NUMERIC`), **table-valued
  functions** (`split`, `lines`, `chars`, `regex_matches`), CSV virtual tables
  and window functions.
- **FTS5 custom tokenizers**: `cjk_bigram`, `trigram` and `unicode_nfkc`.
- **`vec_index` virtual table**: writable vector storage over a shadow table,
  with ranking expressed as ordinary SQL (currently brute-force KNN).
- **CI**: GitHub Actions on Linux, macOS and Windows, covering full and slim
  builds, the Python integration suite and a seeded fuzz smoke test.
- **MIT license** (see `LICENSE`).

Known constraints are part of the picture too: the extension is loadable-only
(no static embedding yet), there is no Rust test harness for SQLite-dependent
code, no binaries are published, and vector search scans every row.

## How to read this

Difficulty describes engineering risk, not calendar time:

- **Low** - small, self-contained, mostly mechanical.
- **Medium** - needs design decisions and cross-platform verification.
- **High** - open-ended; expect iterations, validation and unknowns.

## Near term

### 1. Final integration test across every module

**Why it matters.** With hundreds of functions behind dozens of features,
failures rarely come from one function being wrong. They come from seams: a
module registered under the wrong `cfg`, a feature combination that no longer
compiles, a function that panics only on one platform, or a tokenizer/vtab that
silently fails to load because the host lacks FTS5. The Python harness already
runs on three OSes; making it exhaustive (registered inventory vs. exercised
functions, every feature-gated registration path, full and slim builds) is what
turns "it works on my machine" into a believable release gate.

**Difficulty: Low-Medium.** The harness exists. The work is bookkeeping: derive
the expected inventory from the build, exercise every function in it, keep the
list maintainable as modules change, and handle platform differences (FTS5
availability, virtual tables, path handling) explicitly instead of hoping.

### 2. Make `cargo test` work (bundle SQLite for tests only)

**Why it matters.** Rust developers expect `cargo test`. Today integration
testing means building a shared library and running Python against it, and
SQLite-dependent Rust tests cannot run reliably because the crate is compiled in
loadable-extension mode against the host's SQLite ABI. If test builds could link
a bundled SQLite, module logic and SQL behavior could be tested with one command
on every platform, with no preinstalled SQLite and no Python.

**Difficulty: Medium.** The naive fix (a dev-dependency with `rusqlite/bundled`)
is the trap: in libsqlite3-sys, `loadable_extension` takes precedence over
`bundled`, so the bundled SQLite is silently not used, and Cargo's feature
unification means the test-only feature affects the whole test build. A clean
solution is a workspace split (the extension crate plus a test crate that links
bundled SQLite), or a feature design where loadable mode is opt-in and
test/dev mode is statically linked. This is the same mode split that static
linking needs, so the two items should be designed together.

### 3. Cross-platform binary distribution

**Why it matters.** Asking users to install Rust, a GNU toolchain and mingw-w64
before they can call `slugify` excludes almost everyone. CI already produces
Linux, macOS and Windows builds; publishing them with checksums and a
predictable naming scheme is the step that turns the project into something a
Python or Node user can download and load.

**Difficulty: Medium.** The matrix is the easy part; the decisions are the hard
part. Which targets matter (Windows GNU vs MSVC, macOS arm64 vs x86_64, Linux
glibc vs musl)? How are artifacts named and versioned? Each artifact needs a
smoke test on a clean machine, and the Windows build still depends on a specific
toolchain and an ASCII target path. A consistent, reproducible release pipeline
is real work, but it is bounded.

### 4. WASM build

**Why it matters.** SQLite runs in browsers, Node, edge workers and notebooks. A
WASM build would make the catalog available where no native library can be
loaded, which is a large audience the project currently cannot serve.

**Difficulty: High.** WASM has no dynamic loading, so this only works by
compiling SQLite and the extension together (static mode, item 10) into one
module. The host build dictates which SQLite features exist (FTS5, virtual
tables). File I/O and VFS modules must be excluded, and a target must be chosen
(wasm32-unknown-unknown, WASI or Emscripten). Bundle size, C ABI glue and the
absence of threads are all constraints. This is a project, not a build flag.

## Mid term

### 5. ANN index (HNSW / IVF) for `vec_index`

**Why it matters.** `vec_index` stores embeddings and scans every row; ranking
is brute-force KNN written in SQL. That is fine for thousands of vectors and
painful for millions. A real approximate-nearest-neighbor index is the
difference between a demo and a usable vector store.

**Difficulty: High.** The index lives inside a virtual table, so it must survive
inserts, updates, deletes and rollbacks, be persisted in shadow tables, support
several distance metrics, and be validated on recall and latency, not just
exact-match correctness. HNSW gives the best query performance but is a serious
implementation (graph maintenance, memory layout, deletion handling). IVF is
simpler but needs training (k-means) and degrades when the data drifts. Either
way, the benchmark and correctness harness is as much work as the index itself.

### 6. `carray` equivalent

**Why it matters.** carray is the standard way for a host program to hand a C
array to SQLite without copying it into rows or JSON. It is useful for bulk
loading, vector arguments and `IN` lists, and it is a small compatibility piece
with outsized practical value.

**Difficulty: Medium.** The SQL side is a simple table-valued function. The
value comes from pointer binding (`sqlite3_bind_pointer`), which many drivers do
not expose; the real work is documenting per-language usage (ctypes in Python,
raw SQLite in C/Rust), getting lifetime and ownership safety right, and handling
element types and endianness carefully. A wrong pointer is a crash, so the API
must be hard to misuse.

### 7. `define` equivalent

**Why it matters.** Defining SQL functions from SQL (plus `eval`) lets users
shape the extension to their database without a Rust toolchain. It composes
naturally with the existing catalog and is one of the highest-leverage features
a function library can offer.

**Difficulty: High.** It requires dynamic function registration, persistent
storage of function bodies, recursive statement preparation on the same
connection, parameter binding by position and name, re-entrancy safety, and a
security story (`SQLITE_DIRECTONLY`, `trusted_schema`, recursion limits). The
table-valued variant is a virtual table that prepares and runs arbitrary
SELECTs. Powerful and dangerous in equal measure.

### 8. `uint` / `ieee754` equivalents

**Why it matters.** SQLite integers are signed 64-bit, which makes unsigned
values above 2^63-1 (hashes, counters, IDs) awkward, and bit-level float
inspection is needed for serialization, debugging and numeric analysis.

**Difficulty: Low.** These are small, well-understood functions. The only subtle
part is the representation at the SQLite boundary (text vs blob vs bit-cast
i64) and matching upstream semantics exactly.

### 9. VFS demo

**Why it matters.** A VFS is the most direct demonstration of how the extension
plugs into SQLite's I/O layer, and it documents `SQLITE_OK_LOAD_PERMANENTLY`,
`auto_extension` and platform file handling in working code. It is also the
foundation for anything like an encrypted or instrumented VFS later.

**Difficulty: Medium.** The VFS must outlive connections and be thread-safe, and
the file API differs between Windows and Unix. As a demo it can stay small (a
read-only wrapper or an I/O logger), but it must be explicit that it is not
production storage.

### 10. Static linking (`SQLITE_CORE`)

**Why it matters.** Many consumers cannot load a shared library: mobile apps,
WASM, embedded devices, and applications that already embed SQLite. Static
linking also unlocks the test story (item 2) and is a prerequisite for WASM
(item 4) and for several binding scenarios (item 11).

**Difficulty: Medium.** The code already centers on `init(Connection)`, which is
close to what static embedding needs. The hard parts are Cargo feature design
(loadable vs core, without feature unification mixing them), removing reliance
on the extension-API indirection, entry-point and symbol handling on Windows,
and a second CI matrix so both modes stay green.

### 11. Language bindings (pip / npm)

**Why it matters.** Most users live in Python or JavaScript. A `pip install` /
`npm install` that ships the right binary and loads it automatically removes the
entire toolchain barrier and makes the catalog discoverable.

**Difficulty: Medium.** The wrapper is small; the packaging is not. Every
supported platform needs an artifact (which depends on item 3), versions must
track the extension, the loader must find the right shared library, and tests
must run against each artifact. Python can ship a pure-Python package with the
library as data; npm can use per-platform `optionalDependencies`. The long tail
is platform packaging, not code.

## Long term

### 12. Automated benchmark comparisons

**Why it matters.** The pitch is "one extension instead of many". That claim is
only credible if performance is measured and tracked against plain SQLite and
the specialized extensions it replaces, rather than asserted.

**Difficulty: Medium.** Micro-benchmarks are easy to write and easy to mislead
with: shared CI runners are noisy, and comparing engines fairly requires
identical schemas, workloads and warm-up. The work is a stable harness, stored
baselines, a fair comparison set and a policy for what counts as a regression.
`tools/bench.py` is a starting point, not the answer.

### 13. Expanded fuzzing

**Why it matters.** Hundreds of functions sit behind an FFI boundary where a
Rust panic aborts the host process. One malformed input that kills a user's
database connection is worse than a wrong answer. The seeded smoke fuzz is a
good first line, not sufficient coverage.

**Difficulty: Medium-High.** cargo-fuzz needs nightly and works best with
sanitizers on Linux. Reaching deep code paths needs structured generators for
SQL, blobs, JSON and vtab statements, and differential testing against reference
crates catches wrong results, not just crashes. Then comes triage: minimizing,
deduplicating and fixing findings is ongoing work, not a one-time task.

### 14. Documentation site

**Why it matters.** A 1,223-function catalog does not fit in a README. A
searchable site with per-function examples, a feature matrix and versioned docs
is how people will actually find `dec_add` instead of reimplementing it, and it
is the natural home for the integration and safety notes currently scattered
across Markdown files.

**Difficulty: Low-Medium.** mdBook (or similar) plus the existing
`tools/gen_functions_doc.py` covers most of it, and GitHub Pages hosting is
trivial. The real cost is content: examples per function, keeping it in sync
with the code, and writing the security and embedding guides properly.

## Sequencing

A rough dependency map:

| Work item | Depends on / unlocks |
|---|---|
| 1. Integration tests | Should run continuously; a gate for everything else |
| 2. `cargo test` | Shares the loadable/core split with 10 |
| 10. Static linking | 2, 4 and parts of 11 |
| 3. Binary distribution | 11 and general adoption |
| 5. ANN index | Needs 1 and 12 to prove recall and latency |
| 7. `define` | Needs 1 and 13 (security review and fuzzing) |

If forced to pick an order inside the near term: integration tests first (they
protect everything), then the loadable/core split (it unblocks both `cargo test`
and static linking), then binaries, then WASM.

## Out of scope (for now)

The project stays a single, dependency-conscious extension: no network access
from functions, no hidden background threads, no OS-randomness claims, and no
fork of SQLite itself. Ideas that require changing the host database rather than
extending it belong in a different project.
