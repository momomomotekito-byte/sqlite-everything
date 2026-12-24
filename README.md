# sqlite-everything

## Support the project

If this project is useful to you, donations are welcome:

| Network | Address |
|---|---|
| Bitcoin (BTC) | `bc1qs56jyjtx96z0l4unwdsrxcghg3hvzey0804am2` |
| Solana (SOL) | `GGLLdVL4KzRC4VHqB7Pz6tnuP3RKcEB5fB6PPYPhUTkN` |
| EVM (Ethereum and other EVM chains) | `0xEbFEa34D23F5379B43BcFf98d48300fE38b30Be1` |

One loadable SQLite extension written in Rust that bundles a broad, easy-to-use
set of scalar functions and aggregates. Load it once; call the functions with
plain names, no prefix.

[![CI](https://github.com/momomomotekito-byte/sqlite-everything/actions/workflows/ci.yml/badge.svg)](https://github.com/momomomotekito-byte/sqlite-everything/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/sqlite-everything)](https://pypi.org/project/sqlite-everything/)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Release](https://img.shields.io/github/v/release/momomomotekito-byte/sqlite-everything)](https://github.com/momomomotekito-byte/sqlite-everything/releases)

## What it is

`sqlite_everything` is a single SQLite **loadable extension** (`sqlite3_extension_init`)
that registers hundreds of functions, aggregates, window aggregates, table-valued
functions and virtual tables in one load:

- **One shared library, no prefix.** Every function is registered under a plain
  name such as `slugify`, `dec_add` or `time_bucket`.
- **Modular by Cargo feature.** Each function family is a feature, so a slim
  build can contain only `text`, `math` and `json` while the default build is
  the full set (see [Modular by design](#modular-by-design)).
- **Unicode-aware text.** Width, grapheme and CJK handling for Japanese and
  other scripts: `char_count`, `display_width`, `normalize_width`,
  `to_fullwidth`, `to_halfwidth`, `reverse_graphemes`, `is_cjk`.
- **Real virtual tables.** `hnsw_index` (HNSW KNN), `vec_index` (vector
  storage), `col_store` (column store), `csv_each`/`csv_file` (CSV), plus
  table-valued functions (`split`, `lines`, `chars`, `regex_matches`).
- **WASM-capable.** Builds for `wasm32-unknown-unknown` and can be hosted under
  wasmtime (see [WebAssembly](#webassembly)).
- **No network or filesystem surprises.** The default build is deterministic;
  `file_io` and `http_client` are opt-in features.

The current build registers **1,223 custom functions** (see
[docs/FUNCTIONS.md](docs/FUNCTIONS.md) for the complete list).

## Highlights

| Area | What you get |
|---|---|
| Text | Case conversion, slugify, truncate, padding, fuzzy matching, soundex, HTML stripping |
| Unicode | Character/byte counts, display width, full/half width conversion, CJK and RTL checks |
| Regex | Match/extract/replace, captures, split, `REGEXP` operator |
| Crypto | SHA-1/2/3, BLAKE2b/3, Keccak, MD5, HMAC, HKDF, PBKDF2, constant-time compare |
| Encoding | hex, base32/58/64, base64url, ASCII85, Z85, quoted-printable, URL, HTML |
| Time | Buckets, truncation, parsing/formatting, durations, time zones, business days, holidays, cron |
| Math | Exact decimal arithmetic, big integers, number theory, combinatorics, IEEE-754 inspection |
| Statistics | Aggregates, percentiles, histograms, rank helpers, quantile sketches, entropy |
| Geo | Haversine/Vincenty distance, bearing, geohash, polygons, bounding boxes |
| JSON | get/set/merge/patch, JSON Pointer, flatten, JSON5, CBOR and MessagePack bridges |
| Data formats | YAML, TOML, INI, XML, CSV, TSV, Markdown, XLSX, ZIP |
| IDs | UUIDv4/v7, ULID, KSUID, TSID, Snowflake, cuid2, nanoID, ObjectId |
| Validation | Email, URL, IP/CIDR, UUID, ISBN/EAN, IBAN, JWT, VIN, MAC, credit cards |
| Vectors | Dense vector math, quantization, top-k, int8/binary packing, ANN (IVF), HNSW |
| Programmer | SQL formatting/parsing, diff/patch, templates, path handling, URL parsing |
| Tables | Table-valued functions and writable virtual tables |

## Quick start

```python
import sqlite3
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension("./sqlite_everything")
con.enable_load_extension(False)

print(con.execute("select slugify('Hello, World!')").fetchone()[0])  # hello-world
print(con.execute("select dec_add('0.1', '0.2', 2)").fetchone()[0])  # 0.30
```

From the SQLite shell:

```sql
.load ./sqlite_everything
select sx_version();
select time_bucket(3600, 1700000123);
select sx_help();                       -- category cheat sheet
select sx_find('json%');                -- 'json_get|json_has|...' (microseconds)
select sx_find('json%', 'json');        -- ["json_get", "json_has", ...]
select sx_help('json_get');             -- json_get: s(2)
select * from sqlite_functions('json%'); -- name, narg, type
select sx_autoheal('{"a":1,}', 'json');  -- {"a":1}  (verified cascade repair)
select sx_autoheal_report('{"a":1,}', 'json'); -- JSON audit trail
select sx_heal_stats();                  -- cumulative repair counters
```

## Installation and loading

`sqlite_everything` is a normal SQLite loadable extension: any host that exposes
`sqlite3_load_extension()` can load it. The extension exports
`sqlite3_extension_init`, so the entry-point argument can be `NULL`.

### SQLite CLI

```sql
.load ./sqlite_everything
select sx_version();
```

Some distributions compile the shell with extension loading disabled; use one
built with `SQLITE_OMIT_LOAD_EXTENSION` unset.

### Python (`sqlite3`)

The Python package on PyPI bundles the compiled extension:

```powershell
pip install sqlite-everything
```

```python
import sqlite_everything as sx
con = sx.connect()          # opens :memory: and loads the extension
con.execute("select slugify('Hello, World!')").fetchone()[0]  # hello-world
```

Loading a library you built yourself:

```python
import sqlite3
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension("./sqlite_everything")
con.enable_load_extension(False)
```

### Encrypted databases (opt-in `encryption` feature)

The `enc` VFS encrypts database, journal and temporary files page by page
(AES-256-CTR + HMAC-SHA256, key from PBKDF2-HMAC-SHA256). It is registered when
the extension loads, so load it into one connection first:

```python
import sqlite3, sqlite_everything

boot = sqlite3.connect(":memory:")
sqlite_everything.load(boot)          # registers the `enc` VFS

con = sqlite3.connect("file:secret.db?vfs=enc&key=correct-horse", uri=True)
con.execute("create table t(x)")
con.execute("insert into t values (1)")
con.commit()

# A wrong (or missing) key cannot read the file:
# sqlite3.connect("file:secret.db?vfs=enc&key=wrong", uri=True) -> error
```

The key can also be a 128-character hex key (`key=hex:<...>`) or come from the
`SQLITE_ENC_KEY` environment variable. WAL mode is not supported by this VFS
(v1); the design and its limits are in [docs/design/encryption.md](docs/design/encryption.md).

### Node (`better-sqlite3`)

```powershell
npm install sqlite-everything better-sqlite3
```

```js
const { connect } = require("sqlite-everything");
const db = connect();          // opens :memory: and loads the extension
db.prepare("select time_bucket(3600, 1700000123)").get();
```

Or load the extension into an existing database:

```js
const Database = require("better-sqlite3");
const db = new Database(":memory:");
db.loadExtension("./sqlite_everything");
console.log(db.prepare("select time_bucket(3600, 1700000123)").get());
```

### Rust (`rusqlite`, feature `load_extension`)

```powershell
cargo add sqlite_everything rusqlite --features rusqlite/load_extension
```

```rust
let conn = rusqlite::Connection::open_in_memory()?;
conn.load_extension("./sqlite_everything", None)?;
```

### .NET (`Microsoft.Data.Sqlite`)

```csharp
using var connection = new SqliteConnection("Data Source=:memory:");
connection.Open();
connection.LoadExtension("./sqlite_everything");
```

### Go (`mattn/go-sqlite3`, cgo)

```go
db, _ := sql.Open("sqlite3", ":memory:")
conn, _ := db.Conn(context.Background())
conn.Raw(func(driverConn any) error {
    return driverConn.(*sqlite3.SQLiteConn).LoadExtension("./sqlite_everything", "")
})
```

### Java (`org.xerial`)

```java
SQLiteConfig config = new SQLiteConfig();
config.setEnableLoadExtension(true);
Connection conn = DriverManager.getConnection("jdbc:sqlite::memory:", config.toProperties());
((org.sqlite.SQLiteConnection) conn).loadExtension("./sqlite_everything");
```

### C

```c
sqlite3 *db;
char *err = 0;
sqlite3_open(":memory:", &db);
sqlite3_load_extension(db, "./sqlite_everything", "sqlite3_extension_init", &err);
```

See [docs/INTEGRATION.md](docs/INTEGRATION.md) and [`bindings/`](bindings) for the
per-language details.

## Modular by design

Every function family is a Cargo feature, so you can ship a slim extension with
only what you need:

```powershell
cargo build --release --no-default-features --features text,math,json
```

See [docs/MODULAR_BUILDS.md](docs/MODULAR_BUILDS.md) for the full feature list and
[docs/INTEGRATION.md](docs/INTEGRATION.md) for embedding it in Python, Node, Rust,
.NET, Go, Java or C.

```sql
.load ./sqlite_everything
select sx_help();
select time_bucket(3600, 1700000123);
```

`sx_version()` and `sx_help()` are always present. `file_io` is opt-in and is
not part of `full`.

## Function reference

The tables below show representative functions per category. The complete,
auto-generated list of every registered name is in
[docs/FUNCTIONS.md](docs/FUNCTIONS.md); [docs/API.md](docs/API.md) documents
arguments and edge cases.

### Category overview

| Category | Representative functions | Feature |
|---|---|---|
| Text | `slugify`, `title_case`, `truncate`, `levenshtein`, `soundex` | `text` |
| Unicode | `char_count`, `display_width`, `to_fullwidth`, `is_cjk` | `unicode`, `text_wide` |
| Regex | `regex_match`, `regex_extract`, `regex_replace`, `regexp` | `text`, `regex_extra` |
| Crypto | `sha256`, `blake3`, `hmac_sha256`, `hkdf_sha256`, `pbkdf2_sha256` | `crypto`, `crypto_more` |
| Encoding | `hex_encode`, `base64_encode`, `base58_encode`, `url_encode` | `crypto`, `encoding_extra` |
| Time | `time_bucket`, `date_trunc`, `parse_time`, `duration_parse`, `cron_next` | `time`, `time_extra`, `cron` |
| Math | `dec_add`, `big_pow`, `is_prime`, `factorial`, `int_pow` | `math`, `math_extra`, `math_big` |
| Statistics | `median`, `percentile`, `stddev`, `qsketch`, `zscore` | `stats`, `stats_scalar`, `quantile_sketch` |
| Geo | `haversine`, `bearing`, `geohash`, `point_in_polygon` | `geo`, `geo_deep` |
| IDs | `uuid4`, `uuid7`, `ulid`, `nanoid`, `snowflake` | `ids`, `id_extra` |
| JSON | `json_get`, `json_set_path`, `json_merge_patch`, `json_to_cbor` | `json`, `json_extra`, `ser_fmt` |
| Path | `path_ext`, `path_stem`, `path_join`, `path_normalize` | `path` |
| Validation | `is_email`, `is_url`, `is_ipv4`, `is_uuid`, `luhn` | `validate`, `validate_extra` |
| Network | `ip_to_int`, `cidr_contains`, `url_host`, `mac_normalize` | `ipnet`, `net_extra` |
| Money | `money_fmt`, `money_parse`, `money_split`, `money_words` | `money_fmt`, `money_i18n` |
| Color | `hex_to_rgb`, `rgb_to_hex`, `rgb_to_hsl`, `contrast_ratio` | `color` |
| Vectors | `vec_dim`, `vec_cosine`, `vec_topk`, `vec_f32_encode` | `vector`, `vector_deep` |
| ANN / graph | `ann_build`, `ann_query`, `graph_dijkstra`, `graph_pagerank` | `ann_index`, `graph` |
| Bitmap | `bitmap_from_list`, `bitmap_or`, `bitmap_rank`, `bitmap_select` | `bitmap_index` |
| Compression | `zlib_compress`, `gzip_compress`, `deflate_compress` | `compress` |
| Files/formats | `read_file`, `zip_read`, `xlsx_get`, `csv_to_json` | `file_io`, `zip_archive`, `xlsx` |
| Batch | `batch_apply`, `batch_map_json`, `batch_zip_apply` | `batch_api` |
| Window | `running_sum`, `running_avg`, `ewma` | `window_functions` |
| Table-valued | `split`, `lines`, `chars`, `regex_matches`, `csv_each` | `table_functions`, `csv_vtab` |
| Virtual tables | `hnsw_index`, `vec_index`, `col_store`, `csv_file` | see below |

### Text
| Function | Example | Result |
|---|---|---|
| `slugify(t)` | `slugify('Hello, World!')` | `hello-world` |
| `normalize_ws(t)` | `normalize_ws(' a  b ')` | `a b` |
| `title_case(t)` | `title_case('hello world')` | `Hello World` |
| `camel_case(t)` | `camel_case('hello world-test')` | `helloWorldTest` |
| `snake_case(t)` | `snake_case('Hello World-test')` | `hello_world_test` |
| `word_count(t)` | `word_count('a b  c')` | `3` |
| `reverse(t)` | `reverse('abc')` | `cba` |
| `truncate(t, n)` | `truncate('abcdef', 3)` | `abc` |
| `strip_html(t)` | `strip_html('<b>hi</b>')` | `hi` |
| `split_part(t, sep, n)` | `split_part('a,b,c', ',', 2)` | `b` |
| `repeat(t, n)` | `repeat('ab', 3)` | `ababab` |
| `pad_left(t, w, fill)` | `pad_left('7', 3, '0')` | `007` |
| `pad_right(t, w, fill)` | `pad_right('7', 3, '0')` | `700` |
| `levenshtein(a, b)` | `levenshtein('kitten', 'sitting')` | `3` |
| `jaro(a, b)` | `jaro('martha', 'marhta')` | `0.9444` |
| `similarity(a, b)` | `similarity('abc', 'abc')` | `1.0` |
| `soundex(t)` | `soundex('Robert')` | `R163` |

### Unicode and Japanese text

| Function | Example | Result |
|---|---|---|
| `char_count(t)` | `char_count('日本語')` | `3` |
| `byte_len(t)` | `byte_len('日本語')` | `9` |
| `display_width(t)` | `display_width('日本')` | `4` |
| `is_cjk(t)` | `is_cjk('日')` | `1` |
| `to_halfwidth(t)` | `to_halfwidth('ＡＢＣ')` | `ABC` |
| `to_fullwidth(t)` | `to_fullwidth('ABC')` | `ＡＢＣ` |
| `normalize_width(t)` | `normalize_width('ＡＢＣ')` | `ABC` |
| `codepoint(t)` | `codepoint('A')` | `65` |
| `from_codepoint(n)` | `from_codepoint(65)` | `A` |
| `reverse_graphemes(t)` | `reverse_graphemes('ab')` | `ba` |

Also available: `bidi_strip`, `zero_width_strip`, `is_rtl`, `strip_accents_deep`,
`script_counts`, `unaccent`.

### Regex
| Function | Example |
|---|---|
| `regex_match(text, pattern)` | `regex_match('abc123', '\d+')` → `1` |
| `regex_extract(text, pattern)` | `regex_extract('abc123', '(\d+)')` → `123` |
| `regex_replace(text, pattern, repl)` | `regex_replace('a1b2', '\d', '#')` → `a#b#` |
| `regexp(pattern, text)` | enables `'abc' REGEXP '^a'` |

Also available: `regex_captures`, `regex_captures_all`, `regex_count`,
`regex_escape`, `regex_full_match`, `regex_is_valid`, `regex_positions`,
`regex_split` and the `regex_find_all` table-valued function.

### Crypto / encoding

`sha256`, `sha512`, `blake3`, `hmac_sha256(key, msg)`, `hex_encode`, `hex_decode`,
`base64_encode`, `base64_decode`, `url_encode`, `url_decode`, `html_escape`.

```sql
select hex_encode('hi');     -- 6869
select base64_encode('hi');  -- aGk=
select length(sha256('abc')); -- 64
select length(hmac_sha256('key', 'msg')); -- 64
```

Additional families: `sha1`, `sha3_256`, `sha384`, `md5`, `blake2b_256`,
`keccak256`, `hmac_sha1`, `hmac_sha512`, `hkdf_sha256`, `pbkdf2_sha256`,
`pbkdf2_sha512`, `constant_time_eq`, `crc32`, `adler32`, `fnv1a_32`, `fnv1a_64`,
`xxhash32`, `murmur3_32`, and `base32`/`base58`/`base45` encoders (plus `ascii85`
and `z85`).

### Time
| Function | Example |
|---|---|
| `now_unix()` | current unix seconds |
| `time_bucket(seconds, ts)` | `time_bucket(3600, 1700000123)` → `1699999200` |
| `time_bucket_ms(ms, ts)` | same for milliseconds |
| `date_trunc(part, ts)` | `minute/hour/day/week/month/year` |
| `parse_time(text)` | RFC3339 or common formats → unix (`parse_time('2024-01-01')` → `1704067200`) |
| `format_time(ts, fmt)` | strftime-style |
| `day_of_week(ts)` | 1=Mon .. 7=Sun |
| `is_weekend(ts)` | boolean |
| `to_seconds(ms)` / `to_millis(s)` | unit conversion |
| `duration_parse('1h30m')` | `5400` |
| `duration_format(5400)` | `1h30m` |

Also available: `add_days`, `add_months`, `days_between`, `iso_week`,
`week_number`, `easter_date`, `holiday_jp`, `holiday_us`, `offset_parse`,
`format_in_offset`, `cron_next`, `cron_matches`, `rrule_next`.

### Math / decimal
| Function | Example | Result |
|---|---|---|
| `dec_add(a, b, scale)` | `dec_add('0.1', '0.2', 2)` | `0.30` |
| `dec_sub(a, b, scale)` | `dec_sub('1.00', '0.30', 2)` | `0.70` |
| `dec_mul(a, b, scale)` | `dec_mul('1.5', '2.0', 2)` | `3.00` |
| `dec_div(a, b, scale)` | `dec_div('1', '3', 4)` | `0.3333` |
| `dec_round(x, scale)` | `dec_round(1.2345, 2)` | `1.23` |
| `pct(part, whole)` | `pct(1, 4)` | `25.0` |
| `clamp(x, lo, hi)` | `clamp(5, 0, 3)` | `3` |
| `gcd(a, b)` / `lcm(a, b)` | | |
| `is_prime(n)` | `is_prime(97)` | `1` |
| `factorial(n)` / `fib(n)` | | |

Big-number helpers: `big_add`, `big_sub`, `big_mul`, `big_div`, `big_mod`,
`big_pow`, `big_gcd`, `big_is_prime`, `big_factorial`. Number theory:
`modpow`, `modinv`, `binomial`, `permutations`, `prime_factors`, `euler_totient`,
`divisor_count`, `digital_root`, `to_base`, `from_base`.

### Geo
| Function | Example |
|---|---|
| `haversine(lat1, lon1, lat2, lon2)` | `haversine(35.681236,139.767125,34.693738,135.502777)` → about `402744` m (Tokyo–Osaka) |
| `bearing(lat1, lon1, lat2, lon2)` | degrees 0-360 |
| `geohash(lat, lon, precision)` | `geohash(35.681236,139.767125,6)` → `xn76ur` |

Also: `haversine_km`, `vincenty_distance`, `destination_point`, `midpoint`,
`polygon_area`, `point_in_polygon`, `bbox_contains`, `dms_to_decimal`,
`latlon_validate`.

### IDs

`uuid4()`, `uuid7()`, `ulid()`, `nanoid(n)`.

More: `uuid7_timestamp`, `uuid_version`, `uuid_to_bytes`, `ksuid`, `tsid`,
`snowflake`, `snowflake_timestamp`, `objectid`, `cuid2`.

### JSON

`json_get(doc, pointer)` (dot or JSON-pointer path), `json_has`, `json_type_of`,
`json_format`.

```sql
select json_get('{"a":{"b":[10,20]}}', 'a.b.1'); -- 20
select json_type_of('{"a":null}', 'a');          -- null
select json_format('{"b":[1,2],"a":true}');
select replace(json_format('{"b":[1,2],"a":true}'), char(10), ' '); -- { "b": [ 1, 2 ], "a": true }
```

Also: `json_set_path`, `json_remove_path`, `json_merge`, `json_merge_patch`,
`json_patch_apply`, `json_keys`, `json_values`, `json_flatten`, `json_sum`,
`json_to_yaml`, `json_to_ini`, `json5_parse`, `json_to_cbor`, `json_to_msgpack`.

### Path

`path_ext`, `path_stem`, `path_filename`, `path_dir`, `path_join`.

```sql
select path_ext('/a/b.txt');    -- txt
select path_filename('/a/b.txt'); -- b.txt
select path_join('a/b', 'c');   -- a/b/c
```

### Validation

`is_email`, `is_url`, `is_ip`, `is_hex`, `is_uuid`, `luhn`.

Extended validators include `is_ipv4`, `is_ipv6`, `is_isbn10`, `is_isbn13`,
`is_ean13`, `is_iban`, `is_bic`, `is_jwt`, `is_vin`, `is_mac`, Japanese
phone/postal helpers (`is_japanese_phone`, `is_postal_code_jp`), `is_iso8601`,
`credit_card_brand`.

### Aggregates and window functions

`median(x)`, `percentile(x, p)`, `stddev(x)`, `variance(x)`, `mode(x)`, `product(x)`.

```sql
select median(v), percentile(v, 90) from (select 1 v union all select 2 union all select 3 union all select 10);
-- 2.5 | 7.9
```

Window aggregates (`OVER (...)`): `running_sum`, `running_avg`, `running_min`,
`running_max`, `running_median`, `running_percentile`, `running_count`, `ewma`,
`ntile_x`, `rank_x`, `dense_rank_x`, `percent_rank_x`, `cume_dist_x`.

```sql
select x, running_sum(x) over (order by x)
from (select 1 x union all select 2 union all select 3);
-- 1 | 1, 2 | 3, 3 | 6
```

### Meta

`sx_version()`, `sx_help()`.

## Virtual tables

All modules below are registered when the extension is loaded. Schema details and edge cases are
in [docs/API.md](docs/API.md) and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

### Table-valued functions

These are eponymous-only virtual tables: call them in `FROM`, they are read-only.

```sql
select value from split('a,b,c', ',');        -- a, b, c
select value from lines('one' || char(10) || 'two'); -- one, two
select group_concat(value, ', ') from split('a,b,c', ',');  -- a, b, c
select group_concat(value, ', ') from lines('one' || char(10) || 'two'); -- one, two
select group_concat(value, ', ') from chars('abc');  -- a, b, c
select group_concat(match, ', ') from regex_matches('\d+', 'a12b345'); -- 12, 345
select row_no, col_no, value from csv_each('name,age' || char(10) || 'Ann,30');
-- 2 | 1 | Ann
-- 2 | 2 | 30
```

`csv_each` honours RFC 4180 quoting (commas, newlines and `""` inside quotes),
accepts CRLF and consumes a `LIMIT` constraint, so the parser stops early.

### `csv_file(filename)`

A read-only virtual table over one CSV file. The first record is the header and
defines the schema (all columns are TEXT).

```sql
create virtual table t using csv_file('data.csv');
select * from t;
select csv_file_column_names('data.csv');
```

Files are limited to 64 MiB. The feature is `csv_file_vtab` and is unavailable
under WASM (no filesystem).

### `vec_index`

A writable virtual table for dense embeddings. Embeddings are little-endian
`f32` BLOBs, stored in a per-table shadow table
`<name>_data(vec_id INTEGER PRIMARY KEY, embedding BLOB)`.

```sql
create virtual table vi using vec_index;
insert into vi(vec_id, embedding) values
  (1, vec_f32_encode('1,0,0')),
  (2, vec_f32_encode('0,1,0'));

select vec_id, dim from vi order by vec_id; -- dim = length(embedding)/4

-- brute-force KNN: rank with an ordinary distance function
select vec_id,
       vec_l2(vec_f32_decode(embedding), vec_f32_decode(vec_f32_encode('0.9,0.1,0'))) as d
from vi order by d limit 2;
```

`vec_id` is the primary key and the rowid. `WHERE vec_id = ?` is served as a
point lookup; a `LIMIT` is pushed into the scan.

### `hnsw_index`

A writable HNSW approximate-nearest-neighbour index. Schema:
`vec_id INTEGER PRIMARY KEY, embedding BLOB, dim INTEGER, distance REAL`.

```sql
create virtual table hx using hnsw_index;
insert into hx(vec_id, embedding) values
  (1, vec_f32_encode('1,0,0')),
  (2, vec_f32_encode('0,1,0')),
  (3, vec_f32_encode('0,0,1'));

-- KNN: MATCH on embedding, then ORDER BY distance
select vec_id, distance from hx
where embedding match '[0.9,0.1,0]'
order by distance limit 2;
-- 1 | 0.1414...
-- 2 | 1.2728...

select hnsw_ef_search(128); -- tune the beam (NULL reports the current value)
```

Details:

- All vectors in one index share a dimension; a mismatching insert is an error.
- `MATCH` accepts an `f32` BLOB or text such as `[0.1, 0.2, 0.3]`.
- `distance` is L2 distance and is NULL on a plain scan.
- Without `MATCH`, the table is a chunked keyset scan; `LIMIT` stops it early.
- The graph is persisted in `{name}_nodes`, `{name}_edges` and `{name}_meta`;
  several `hnsw_index` tables can coexist in one database.
- Deleting a node removes its edges but does not repair the graph around it.

### `col_store`

A writable column-oriented virtual table with the schema
`rowid INTEGER PRIMARY KEY, cols TEXT`. Each column position is stored in its
own shadow table (`{name}_c0`, `{name}_c1`, ... up to 64 columns) and `cols` is
written as `v1|v2|v3`.

```sql
create virtual table cs using col_store;
insert into cs(cols) values ('a|b|c');
select rowid, cols, col_store_get(cols, 1) from cs;
-- 1 | a|b|c | b
```

`col_store_get(joined, index)` extracts one 0-based column. Missing columns
read back as empty strings; columns past the 64th are truncated.

### ANN and bitmap are functions, not virtual tables

`ann_index` is a set of scalar functions over a serialized IVF index:
`ann_build('1:1,0;2:0,1;3:0.9,0.1', 2)`, `ann_query(index, '1,0', 2)`,
`ann_recall`, `ann_size`, `ann_dim`, `ann_centroids`, `ann_stats`. With
`ann_registry` you can keep parsed indexes in memory and pass `i64` handles
(`ann_open`, `ann_query_handle`, `ann_close`):

```sql
select ann_handle_valid(ann_open('a:0,0;b:10,10;c:1,1', 2));       -- 1
select ann_query_handle(ann_open('a:0,0;b:10,10;c:1,1', 2), '0,0', 2);
-- a:0|c:1.414214
select ann_close(ann_open('a:0,0;b:10,10', 2));                     -- 1
```

`bitmap_index` is likewise a set of scalar functions over Roaring-style bitmap
BLOBs:

```sql
select bitmap_to_list(bitmap_or(bitmap_from_list('1,5,9'), bitmap_from_list('5,20')));
-- 1|5|9|20
select bitmap_rank(bitmap_from_list('1,5,9'), 5);    -- 2
select bitmap_select(bitmap_from_list('1,5,9'), 1);  -- 5
```

Graph helpers work on an `edge` list (`a-b`, with optional weights
`a-b:2`):

```sql
select graph_bfs('a-b,a-c,b-d', 'a');            -- a|b|c|d
select graph_dijkstra('a-b:2,b-c:3', 'a', 'c');  -- a->b->c:5
select graph_pagerank('a-b,b-c', 20, 0.85);      -- a:0.05|b:0.0925|c:0.128625
```

### Collations

Three Unicode-aware collations are registered next to the built-in ones:

```sql
select 'Ä' = 'ä' collate unicode_nocase;   -- 1
select x from (select 'a10' x union all select 'a2' union all select 'A1')
  order by x collate "NATURAL";            -- A1, a2, a10
select group_concat(x, ',') from
  (select '10' x union all select '9' union all select '2')
  order by x collate numeric;             -- 2,9,10
```

`NATURAL` is a SQL keyword, so write `COLLATE "NATURAL"` (quoted); the other
two (`UNICODE_NOCASE`, `NUMERIC`) can be written bare.

### FTS5 tokenizers

Custom FTS5 tokenizers for CJK text are registered as well:

```sql
create virtual table notes using fts5(body, tokenize='cjk_bigram');
insert into notes(body) values ('東京都でSQLiteを試す');
select body from notes where notes match '東京';   -- 東京都でSQLiteを試す
```

- `cjk_bigram` indexes CJK runs as overlapping bigrams, so a one-character
  query does not match a longer run (`'東'` does not match `東京都`).
- `trigram` matches any substring of three or more characters; shorter
  queries do not match longer documents.
- `unicode_nfkc` normalizes to NFKC first, so `ＡＢＣ` matches `abc`.

## Performance notes

- **Indexes first.** `hnsw_index` is the right tool for top-k vector search; a
  plain `vec_index` scan is brute force. Use `hnsw_index` for large sets and
  `vec_index` when you need exact distances or simple storage.
- **Point lookups.** `hnsw_index`, `vec_index` and `col_store` serve
  `WHERE <primary key> = ?` as a seek instead of a full scan; `col_store` also
  reads only the columns a row actually has.
- **Range scans.** `hnsw_index` handles range constraints on `vec_id`
  (`>`, `>=`, `<`, `<=`).
- **LIMIT.** `hnsw_index` (plain scan), `vec_index`, `col_store` and `csv_each`
  consume the `LIMIT`; for `csv_each` the parser stops early instead of
  parsing the whole document.
- **ORDER BY elimination.** `ORDER BY vec_id` on `hnsw_index` matches the
  natural scan order, so SQLite can skip the sort; `ORDER BY distance` after a
  `MATCH` is likewise free.
- **Tune the beam.** `hnsw_ef_search(n)` trades recall for latency (default
  `64`, max `4096`).
- **Batch API.** Every scalar UDF call pays a fixed boundary cost. `batch_apply`,
  `batch_map_json`, `batch_zip_apply` and friends run one function over many
  values in a single call:
  `batch_apply('slugify', 'A B|C D')` -> `a-b|c-d`,
  `batch_map_json('lower', '["A","B"]')` -> `["a","b"]`,
  `batch_zip_apply('levenshtein', 'ab|abc', '1|2')` -> `2|3`.
- **Regex.** Patterns are cached per thread in a bounded cache, but a
  cheap SQL prefilter (`where col like '%x%'`) still avoids running the regex
  on every row.
- **Bitmaps.** Roaring-style containers keep sparse bitmaps small and make
  boolean operations proportional to the set bits, not to the universe size.
- **Exact decimals.** `dec_*` uses `i128` fixed point, not binary floats.

## Build (Windows)

This project was set up on Windows with the GNU Rust toolchain and a mingw-w64
binutils (for `dlltool`).

```powershell
# once: rustup + WinLibs (mingw-w64) are installed
./build.ps1            # debug build + tests
./build.ps1 -Release   # release build + tests
```

On Windows, GNU ld cannot handle non-ASCII paths. If the repository lives
under such a path, point Cargo at an ASCII target directory first:

```powershell
$env:CARGO_TARGET_DIR = 'C:\cargo-target'
```

Manual build:

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;<mingw64>\bin;$env:Path"
cargo build --release
python test/test_all.py <target-dir>\release\sqlite_everything.dll
```

### Full and slim builds

```powershell
cargo build --release                                      # full + loadable
cargo build --release --no-default-features --features text,math,json
```

`--no-default-features` is required to opt out of `full`. `loadable` is on by
default; turn it off for a host that links the extension statically and owns
the SQLite connection.

### WebAssembly

```powershell
rustup target add wasm32-unknown-unknown
$env:CC_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\clang.exe'
$env:AR_wasm32_unknown_unknown = 'C:\Program Files\LLVM\bin\llvm-ar.exe'
cargo build --target wasm32-unknown-unknown --release
```

The full module is about 7.3 MB and has been validated under wasmtime
(`wasmtime compile sqlite_everything.wasm`). A WASI host (`examples/wasm_host.rs`)
also runs `median`, `json_pretty` and `sx_version`. See
[docs/WASM.md](docs/WASM.md) and `bindings/wasm/README.md`.

### Cross-compiling

Linux targets are cross-built with `zig cc`/`cargo-zigbuild`; macOS targets are
built by the macOS CI runner (the Apple SDK is required). See
[docs/PLATFORMS.md](docs/PLATFORMS.md).

## Testing and quality

The Python suites load the built DLL into a real SQLite host:

```powershell
.\test\run_all.ps1 -Dll <CARGO_TARGET_DIR>\release\sqlite_everything.dll
```

It exits non-zero if any suite fails. The current result is **17 suites,
1,617 checks, all passing**.

| Suite | Covers |
|---|---|
| `test_all.py` | Core: registration, function families, errors |
| `test_modules.py` | Every modular function plus the vtabs (hnsw, csv, ...) |
| `test_core.py` | Core integration |
| `test_crypto.py` | Hashing, HMAC, encoding, ciphers |
| `test_geo.py` | Geodesy, distance, formatting |
| `test_ids.py` | UUID/ULID/cuid2 and friends |
| `test_json.py` | JSON helpers and edge cases |
| `test_math.py` | Numbers, big integers, statistics |
| `test_net.py` | IP addresses, URLs, network helpers |
| `test_stats.py` | Aggregates and statistical functions |
| `test_text.py` | String and Unicode functions |
| `test_time.py` | Dates, time zones, durations |
| `hnsw_storage.py` | Shadow-table multiplexing, migration, rollback, two connections |
| `col_store_vtab.py` | `column_store` vtab: seek and LIMIT plans, ON CONFLICT, coexistence |
| `vector_vtab.py` | `vec_index`: seek plan, rekey, ON CONFLICT, dimensions |
| `vector_scan.py` | `vec_index` chunked scan: boundaries, LIMIT, writes during scan |
| `ser_fmt_vectors.py` | CBOR/MessagePack against the specification vectors |

`test_slim.py` checks a slim build
(`--no-default-features --features text,math,json`). Fuzzers are seeded and
reproducible (`FUZZ_SEED`); more than 220,000 rounds have produced 0 panics and
0 hangs:

```powershell
python test\fuzz_modules.py $Dll 20000
python test\fuzz_numeric.py $Dll 8000
```

`cargo test` is not the primary path: the crate is built as a loadable
extension, so Rust unit tests abort at the FFI boundary where libsqlite3-sys
routes calls through the extension API table. `cargo build --release --tests`
still type-checks them. See [docs/TESTING.md](docs/TESTING.md).

## Platform support

| Target | Status |
|---|---|
| Windows (`x86_64-pc-windows-gnu`) | built and tested locally; CI |
| Linux (`x86_64`, `aarch64`) | cross-built; CI on `ubuntu-latest` |
| macOS (`x86_64`, `aarch64`) | CI on `macos-latest` |
| `wasm32-unknown-unknown` | built; validated with wasmtime 50.0.3 |
| `wasm32-wasip1` | host example verified under wasmtime |

Windows, Linux and macOS builds and tests run in CI
(`.github/workflows/ci.yml` and `release.yml`). WASM is verified separately
with wasmtime. See [docs/PLATFORMS.md](docs/PLATFORMS.md).

## Limitations and FAQ

**Does it replace SQLite's JSON1?** No. The JSON helpers are additional; JSON1
is still available under its own names.

**Why is a function NULL instead of an error?** Many helpers return NULL for
invalid input (for example a vector with no parseable component, or a cosine of
a zero vector). Type errors on arguments are reported as SQL errors; see
[docs/API.md](docs/API.md).

**Are the IDs cryptographic?** No. `uuid4`, `uuid7`, `ulid` and `nanoid` combine
the clock, an atomic counter and address entropy through BLAKE3. They are unique
enough for data keys, not secrets.

**Does it open files or the network by itself?** No. `file_io` and `http_client`
are opt-in features, and `file_io` is not in `full`.

**Can I use several `hnsw_index` tables?** Yes. Every virtual table derives its shadow-table names from its own name (`{name}_nodes`, ...), so several instances coexist in one database.

**Why did my `hnsw_index` insert fail?** All vectors in one index must share a
dimension.

**Why does WASM behave differently?** Under WASM there is no filesystem, the
clock is virtual and randomness is deterministic. `file_io`, `csv_file`,
`zip_archive` and `xlsx_write_to_file` are unavailable or useless. See
[docs/WASM.md](docs/WASM.md).

**Why is the build target directory outside the repo?** On Windows, GNU ld
cannot handle the non-ASCII repository path, so `CARGO_TARGET_DIR` is pointed
at an ASCII path (see the build section). This is only needed for such paths.

**Is there a list of everything?** Yes: [docs/FUNCTIONS.md](docs/FUNCTIONS.md)
is generated from the built DLL; [docs/API.md](docs/API.md) has argument-level
details.

## Design notes

- No OS randomness: IDs are derived from time + atomic counter + address
  entropy through BLAKE3.
- Decimal math is exact fixed-point on `i128`, not binary floats.
- `regexp(pattern, text)` matches SQLite's `X REGEXP Y` calling convention.

## More documentation

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) · [docs/API.md](docs/API.md) ·
[docs/REFERENCE.md](docs/REFERENCE.md) · [docs/FUNCTIONS.md](docs/FUNCTIONS.md) ·
[docs/MODULAR_BUILDS.md](docs/MODULAR_BUILDS.md) ·
[docs/INTEGRATION.md](docs/INTEGRATION.md) · [docs/PERFORMANCE.md](docs/PERFORMANCE.md) ·
[docs/TESTING.md](docs/TESTING.md) · [docs/PLATFORMS.md](docs/PLATFORMS.md) ·
[docs/WASM.md](docs/WASM.md) · [docs/FAQ.md](docs/FAQ.md) · [docs/ROADMAP.md](docs/ROADMAP.md)

## License

Licensed under the MIT License (see [LICENSE](LICENSE)). If the project is
useful to you, the donation addresses are at the
[top of this README](#support-the-project).
