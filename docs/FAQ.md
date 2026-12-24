# FAQ

Common questions about `sqlite-everything`, answered from the implementation in
this repository.

## Why does the extension have 1,220 functions?

`sqlite-everything` is deliberately a bundle, not a single-purpose library: it
registers scalar functions, aggregates, window aggregates, table-valued
functions, collations and virtual tables from many function families (text,
crypto, time, math, geo, stats, ids, json, path, validate, color, roman, semver,
finance, ipnet, diff, unicode, ...).

At the time of writing, the generated reference
[docs/FUNCTIONS.md](FUNCTIONS.md) counts **1,220 registered custom function
names**. That file is produced from a built library by
`tools/gen_functions_doc.py`, so the number is a snapshot and grows as modules
are added.

The count measures breadth, not depth. Many entries are small helpers or
variants of the same idea in different modules, and a dedicated extension can
still implement one family better. If you do not need all of them, build a slim
extension (next question) - nothing forces you to load 1,220 functions.

## How do I build only the features I need?

Every function family is a Cargo feature, and `default = ["full"]`, so you have
to opt out of the defaults:

```powershell
cargo build --release --no-default-features --features text,math,json
```

`--no-default-features` is required, otherwise `full` re-enables everything.
The feature names are listed in `Cargo.toml`; `docs/MODULAR_BUILDS.md`
describes what each family provides.

Caveats from the implementation:

- Features gate which functions are **registered at load time**. The dependency
  crates are compiled regardless, so a slim build trims the loaded surface more
  than the build time or binary size.
- `file_io` is not part of `full` and is never enabled unless you ask for it.
- To verify a slim build, run `test/test_slim.py` against it: it checks that
  functions from other families are absent.

## What does the default build include?

`default = ["full"]`, and `full` enables every module feature except the opt-in
`file_io`. A plain `cargo build` therefore registers the whole library: scalar
functions, aggregates, window functions (`running_sum`, `ewma`, ...),
collations (`NATURAL`, `UNICODE_NOCASE`, `NUMERIC`), table-valued functions
(`split`, `lines`, `chars`, `regex_matches`), virtual tables (`csv_each`,
`csv_file`, `vec_index`) and the FTS5 tokenizers.

`sx_version()` and `sx_help()` are registered unconditionally, even in the
smallest build.

## How do I load the extension?

It is a standard SQLite loadable extension that exports
`sqlite3_extension_init`, so any host that can call `sqlite3_load_extension()`
can load it. The full matrix is in [INTEGRATION.md](INTEGRATION.md).

sqlite3 CLI:

```sql
.load ./sqlite_everything
select sx_version();
```

Python:

```python
import sqlite3
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension("./sqlite_everything")
con.enable_load_extension(False)
con.execute("select slugify('Hello, World!')").fetchone()  # ('hello-world',)
```

Node (`better-sqlite3`):

```js
const Database = require("better-sqlite3");
const db = new Database(":memory:");
db.loadExtension("./sqlite_everything");
```

Rust (`rusqlite`, with its `load_extension` feature):

```rust
let conn = rusqlite::Connection::open_in_memory()?;
conn.load_extension("./sqlite_everything", None)?;
```

C:

```c
sqlite3_load_extension(db, "./sqlite_everything", "sqlite3_extension_init", &err);
```

Because the entry point is named `sqlite3_extension_init`, passing a NULL entry
point also works.

## Does it do KYC, network calls or file access?

No identity/account/telemetry component and no network access: the extension
opens no sockets, ships no networking crates, and `std::net` is used only to
parse IP addresses (`is_ip`, `ip_to_int`, ...). There is nothing to sign up for
and nothing that phones home.

File access:

- `file_io` is **opt-in** and not part of `full`. When enabled it adds
  `read_file`, `write_file`, `append_file`, `file_exists`, `file_size`,
  `file_mtime`, `list_dir` and `delete_file`, giving SQL read/write access to
  the file system of the SQLite process. There is no path allowlist; never
  enable it for untrusted SQL (see [SECURITY.md](SECURITY.md)).
- The default build does include the `csv_file(filename)` virtual table, which
  reads one local CSV file (read-only, up to 64 MiB) when you create it. It is
  marked `DIRECTONLY`, so views and triggers cannot reach it.
- Compression and zip functions operate on in-memory BLOBs; they do not open
  files themselves.

## Is the randomness secure?

No. Nothing in this extension uses OS randomness, and the "random" helpers are
not a source of cryptographic entropy.

- `random_extra` (`hash_rand`, `rand_int`, `rand_choice`, `rand_shuffle`, ...)
  is a deterministic BLAKE3 stream over the text seed and an incrementing
  counter: the same seed and arguments always produce the same value.
- Identifier generators (`uuid4`, `uuid7`, `ulid`, `nanoid`) hash the current
  time, a process-wide atomic counter and address entropy through BLAKE3.
  `uuid4` sets the version-4 and variant bits; `uuid7`/`ulid` stay monotonic
  within a millisecond. They are unique enough for data keys, but they are not
  secrets.

For secret material (passwords, tokens, keys) use the OS facilities of the host
application. `rand_password` is a convenience generator over a printable
charset, not a password manager.

## Why can't I use `cargo test`?

Because the crate builds against rusqlite with the `loadable_extension`
feature. In that mode the SQLite C API is not linked in: every entry point is a
dispatcher that reads the `sqlite3_api_routines` table installed by
`sqlite3_extension_init` when a host loads the extension. A standalone Rust
test binary never installs that table, so tests that touch SQLite cannot run
there (the dispatcher asserts inside an `extern "C"` function, which aborts the
process instead of unwinding). Pure-Rust unit tests for helpers that never open
a connection can still run, but they do not verify the extension's SQL surface.

The supported verification path is to build the extension and load it into a
real SQLite connection:

```powershell
cargo build
python test/test_all.py <target-dir>\debug\sqlite_everything.dll
python test/test_modules.py <target-dir>\debug\sqlite_everything.dll
python test/fuzz_smoke.py <target-dir>\debug\sqlite_everything.dll
python tools/check_names.py
```

Notes:

- `test/fuzz_smoke.py` throws adversarial inputs at every registered function;
  a crash aborts the process, so a nonzero exit means a panic was caught.
- `test/inventory.py` counts the custom functions via `pragma_function_list`.
- CI (`.github/workflows/ci.yml`) builds the full and a slim configuration on
  Linux, Windows and macOS and runs these scripts against the built library.
- On Windows, if the repository path contains non-ASCII characters, set
  `CARGO_TARGET_DIR` to an ASCII path, because GNU `ld` cannot handle the
  non-ASCII project path.

## How do I use the FTS5 tokenizers?

With the `fts5_tokenizer` feature (included in `full`) the extension registers
three custom FTS5 tokenizers at load time: `cjk_bigram`, `trigram` and
`unicode_nfkc`. They are registered only when the host SQLite has FTS5 and
exposes the tokenizer API; otherwise loading still succeeds and the tokenizers
are simply absent. None of them takes options.

`cjk_bigram` - Japanese/CJK substring search:

```sql
create virtual table t using fts5(body, tokenize='cjk_bigram');
insert into t(body) values ('東京都で開催されるカンファレンス');
select * from t where t match '東京';
select * from t where t match '開催';
```

CJK runs become overlapping two-character tokens (`東京都` -> `東京`, `京都`),
a one-character run stays a unigram, ASCII alphanumeric runs stay one
lowercased token, and everything else separates runs.

`trigram` - substring search over normalized text:

```sql
create virtual table t3 using fts5(body, tokenize='trigram');
insert into t3(body) values ('Hello');
select * from t3 where t3 match '"ell"';
```

Whitespace runs collapse to one space, letters are lowercased, and the text is
cut into overlapping three-character grams. Query with three or more
characters (a quoted phrase keeps them adjacent); inputs of two characters or
fewer are indexed as one token.

`unicode_nfkc` - accent/width-insensitive word search:

```sql
create virtual table tn using fts5(body, tokenize='unicode_nfkc');
insert into tn(body) values ('Ｃａｆé 東京');
select * from tn where tn match 'cafe';
```

It narrows fullwidth ASCII, maps U+3000 to a space, drops combining marks
(U+0300..U+036F), folds Latin-1 accents to ASCII and lowercases. Letters,
digits and `_` form word tokens; CJK characters are emitted one per token.
Despite the name this is a pragmatic NFKC-style fold, not the full Unicode NFKC
algorithm (no compatibility decomposition, reordering or composition).

## Is vector search ANN?

No. `vec_index` is a writable virtual table over a shadow table of `f32` blobs
(`vec_index_data`), and every scan reads all rows: it is brute-force KNN. The
module deliberately consumes no constraints, so you rank with ordinary SQL:

```sql
select vec_id
from vec_index
order by vec_l2(vec_f32_decode(embedding), '0.1,0.2,0.3')
limit 10;
```

`vec_topk(query, candidates, k)` is also brute force over the provided
candidate list. There is no HNSW/IVF/PQ index, no `MATCH` KNN operator and no
quantization index. That is fine for small or medium sets; for large-scale
vector search use a dedicated extension such as `sqlite-vec`.

## What license is it under?

MIT. See [LICENSE](../LICENSE). The crate metadata in `Cargo.toml` declares
`MIT OR Apache-2.0`, but the repository's license file is MIT.

## How do I read the benchmarks?

Run the micro-benchmark against a release build:

```powershell
python tools/bench.py <target-dir>\release\sqlite_everything.dll
```

It runs 12 representative calls 5,000 times each and prints ops/sec. Recorded
numbers and the setup are in [BENCHMARKS.md](BENCHMARKS.md).

How to read them:

- Only compare rows from the same machine and the same run.
- Each op includes the Python `execute(...).fetchone()` overhead, so these are
  end-to-end call costs, not pure function time.
- Regex patterns are compiled once and cached inside the extension.
- It is a single run without warm-up; differences below roughly 10% are noise.
- The input is a fixed 176-character ASCII string; long inputs scale
  differently (hashes and Levenshtein are superlinear).

## When should I use this instead of sqlean or another extension?

Use `sqlite-everything` when you want many families available after one load,
and the ability to trim them with Cargo features. Use a focused extension when
one job matters and maturity matters:

| Need | Better choice |
|---|---|
| Vector search at scale | `sqlite-vec` (or `sqlite-vss` for real ANN, though it is deprecated) |
| Mature, separately distributed modules with prebuilt binaries | `sqlean` |
| Defining functions from SQL at runtime | sqlean's `define` |
| `carray`, `series`, `spellfix`, `statement` virtual tables | SQLite's official `ext/misc` |
| HTML parsing/querying | `sqlite-html` |
| HTTP requests from SQL | `sqlite-http` |
| Streaming a huge file line by line | `sqlite-lines` |
| Regex-heavy workloads | `sqlite-regex` |

Sqlean is the closest in spirit: a curated modular standard library with
overlap in crypto, math, stats, text, time, uuid, regexp, fuzzy, ipaddr, fileio
and CSV. It is more battle-tested and ships binaries; this project covers more
families in one file (cron, semver, color, diff, markdown, YAML/INI, SQL
formatting, templates, zip, extra JSON, FTS5 tokenizers, ...) but is young
(0.1.0, no published release) and has no prebuilt binaries.

Rule of thumb: if the extension is the product, use the specialist; if you want
one broad toolbox inside an app, use this one - and if the SQL is untrusted,
build a slim configuration without `file_io`.

## How do I see which functions are available?

```sql
select sx_help();
select sx_version();
select name, narg from pragma_function_list
where name not like 'sqlite_%' order by name;
```
