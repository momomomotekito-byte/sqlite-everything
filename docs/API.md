# API reference (detailed specification)

This document specifies the SQL functions registered by the ten core feature
families of sqlite-everything: **text, crypto, time, math, geo, stats, ids,
json, path and validate**. It also covers their companion modules that ship in
the default `full` build (`text_extra`, `crypto_more`, `timezone`,
`date_business`, `cron`, `math_extra`, `stats_scalar`, `json_extra`,
`validate_extra`), the shared `collations` module, and the table-valued
functions from `table_functions` and `csv_vtab`.

Every function is registered globally without a prefix, so it is called by its
plain name. For a name-only index of the whole extension (1,223 functions), see
[FUNCTIONS.md](FUNCTIONS.md); for a quick tour, see the [README](../README.md).

Modules outside this document's scope include `color`, `roman`, `semver`,
`finance`, `ipnet`, `diff`, `unicode`, `encoding_extra`, `hash_extra`,
`english`, `markdown_text`, `xml_text`, `csv_text`, `money_fmt`, `sql_format`,
`yaml_json`, `net_extra`, `array_extra`, `random_extra`, `template`,
`parse_extra`, `string_metrics`, `window_functions`, `vector`, `compress`,
`file_io`, `csv_file_vtab`, `zip_archive`, `fts5_tokenizer`, `vector_vtab`,
`vector_deep`, `blob_array` and `uint64`. In particular the YAML/INI bridges
`json_to_yaml` and `json_to_ini` belong to `yaml_json` and are not part of the
JSON section below.

## Conventions

| Term | Meaning |
|---|---|
| `NULL` | SQL NULL |
| `INTEGER` | 64-bit signed integer |
| `REAL` | IEEE-754 double precision number |
| `TEXT` | UTF-8 text |
| `BLOB` | arbitrary byte string |
| `x` | any SQLite value |

* Function arity is fixed. Calling a function with the wrong number of
  arguments is a prepare-time SQL error.
* These functions read arguments with explicit types instead of relying on
  SQLite's implicit conversion. A value of the wrong storage class is an SQL
  error, not a silent conversion. The accepted classes are stated per row.
* **NULL handling is not uniform across the extension.** Some modules
  propagate NULL (`NULL → NULL`); others treat a NULL in a required argument
  as an SQL error (`NULL → error`). The family introduction or the row below
  states which applies.
* When a result cannot be represented (overflow, out-of-range timestamp,
  division by zero, malformed input), the function returns `NULL` unless the
  row says otherwise.
* Deterministic scalar functions are registered with `SQLITE_DETERMINISTIC`.
  The generators `uuid4`, `uuid7`, `ulid`, `nanoid` and the clock reader
  `now_unix` are not, so SQLite never constant-folds them.
* Examples are written as `expression` → `result` and assume the extension is
  loaded. `REAL` results are shown rounded. Regex escapes such as `\d` are
  passed through SQL string literals unchanged (SQLite does not interpret
  backslashes), so they reach the regex engine as written.

## Text functions

### text.rs

Character-counted (Unicode scalar values, never bytes). Required arguments:
`NULL → error` (`expected a text argument` / `expected a numeric argument`).

| Function | Example | Notes |
|---|---|---|
| `slugify(t)` | `slugify('Hello, World!')` → `hello-world` | Lowercases; each run of non-alphanumerics becomes one `-`; leading/trailing dashes dropped. Unicode letters are kept (`slugify('日本語 テスト')` → `日本語-テスト`). |
| `normalize_ws(t)` | `normalize_ws(' a  b ')` → `a b` | Collapses every whitespace run to one space and trims. |
| `title_case(t)` | `title_case('hello world')` → `Hello World` | Uppercases the first alphanumeric of each whitespace-delimited word; other characters and whitespace unchanged. |
| `camel_case(t)` | `camel_case('hello world-test')` → `helloWorldTest` | Words are split on non-alphanumerics and lowercased; first word stays lowercase. |
| `snake_case(t)` | `snake_case('Hello, World!')` → `hello_world` | Lowercase words joined with `_`. |
| `word_count(t)` | `word_count('a b  c')` → `3` | Counts whitespace-separated words. |
| `reverse(t)` | `reverse('abc')` → `cba` | Reverses Unicode scalar values; combining marks/emoji may split (use `reverse_graphemes` from `unicode` for grapheme safety). |
| `truncate(t, n)` | `truncate('abcdef', 3)` → `abc` | Keeps at most `n` characters. `n` is numeric (INTEGER or REAL, fractions truncated); `n < 0` behaves as 0. |
| `strip_html(t)` | `strip_html('<b>hi</b>')` → `hi` | Removes tags and comments; CDATA content is kept; `>` inside quotes does not close a tag; a `<` that does not start markup stays literal. |
| `split_part(t, sep, n)` | `split_part('a,b,c', ',', 2)` → `b` | 1-based; negative `n` counts from the end (`-1` is the last); `0` and out-of-range → `''`. Empty `sep`: whole string for `±1`, else `''`. |
| `repeat(t, n)` | `repeat('ab', 3)` → `ababab` | `n <= 0` or empty input → `''`. Errors when the result would exceed 16 MiB. |
| `pad_left(t, width, fill)` | `pad_left('7', 3, '0')` → `007` | Pads to `width` characters, cycling `fill`. Empty `fill` leaves the string unchanged; width is capped at 1,000,000. |
| `pad_right(t, width, fill)` | `pad_right('7', 3, '0')` → `700` | Same rules, padding on the right. |
| `levenshtein(a, b)` | `levenshtein('kitten', 'sitting')` → `3` | Character-based edit distance. |
| `jaro(a, b)` | `jaro('martha', 'marhta')` → `0.9444` | Jaro similarity in `0..1`. Two empty strings → `1.0`; one empty → `0.0`. |
| `similarity(a, b)` | `similarity('kitten', 'sitting')` → `0.5714` | `1 - levenshtein(a,b) / max(chars(a), chars(b))`; `1.0` when both are empty. |
| `soundex(t)` | `soundex('Robert')` → `R163` | American Soundex (four characters). Non-letters ignored; no ASCII letters → `''`. |
| `unaccent(t)` | `unaccent('Crème brûlée')` → `Creme brulee` | Folds common accented Latin letters and drops combining marks U+0300..U+036F. Unmapped characters pass through. |
| `casefold(t)` | `casefold('HELLO ß')` → `hello ss` | Unicode-aware folding: lowercase plus special cases (`ß`→`ss`, final sigma→`σ`, ligatures). |
| `starts_with_ci(a, b)` | `starts_with_ci('Hello', 'hello')` → `1` | Case-insensitive prefix test using `casefold`. |
| `ends_with_ci(a, b)` | `ends_with_ci('Hello', 'WORLD')` → `0` | Case-insensitive suffix test using `casefold`. |
| `escape_like(t)` | `escape_like('50%')` → `50\%` | Escapes `\`, `%` and `_` so the text is literal inside `LIKE ... ESCAPE '\'`. |
| `regexp(pattern, text)` | `'abc' regexp '^a'` → `1` | Enables the `X REGEXP Y` operator; SQLite calls `regexp(Y, X)`. Invalid pattern → `0`. |
| `regex_match(text, pattern)` | `regex_match('abc123', '\d+')` → `1` | `1` when the pattern matches anywhere. Invalid pattern → `0`. |
| `regex_extract(text, pattern)` | `regex_extract('abc123', '(\d+)')` → `123` | First capture group, or the whole match without groups. No match or invalid pattern → `NULL`. |
| `regex_replace(text, pattern, repl)` | `regex_replace('a1b2', '\d', '#')` → `a#b#` | Replaces all matches. `$1`/`${name}` group references are supported in `repl`. Invalid pattern returns the input unchanged. |

### text_extra.rs

Widths and counts accept any numeric SQL value (INTEGER or REAL, fractions
truncated). Negative values and NaN behave like zero. Required arguments:
`NULL → error`. Line endings (`\n` and CRLF) are preserved by the line-aware
functions.

| Function | Example | Notes |
|---|---|---|
| `wrap_text(t, width)` | `replace(wrap_text('the quick brown fox', 10), char(10), '\|')` → `the quick\|brown fox` | Word wrap; words longer than `width` are left intact. `width = 0` disables wrapping. Existing newlines are wrapped per line; whitespace between words collapses. |
| `wrap_hard(t, width)` | `replace(wrap_hard('abcdefgh', 4), char(10), '\|')` → `abcd\|efgh` | Like `wrap_text`, but breaks over-long words so every wrapped line fits, except leading indentation of the first line. |
| `rewrap(t, width)` | `replace(rewrap('  one   two' \|\| char(10) \|\| 'three ', 7), char(10), '\|')` → `one two\|three` | Squishes all whitespace (including newlines) to single spaces, then wraps. `width = 0` only squishes. |
| `indent_text(t, n)` | `replace(indent_text('a' \|\| char(10) \|\| 'b', 2), char(10), '\|')` → `  a\|  b` | Prefixes every non-empty line with `n` spaces; empty lines stay empty. Total padding is capped at 8 MiB. |
| `dedent_text(t)` | `replace(dedent_text('    a' \|\| char(10) \|\| '  b'), char(10), '\|')` → `  a\|b` | Removes the longest common leading whitespace (spaces/tabs matched exactly). Blank lines are ignored when measuring; no common prefix → unchanged. |
| `center_text(t, width, fill)` | `center_text('ab', 5, '-')` → `-ab--` | Centers each line; `fill` cycles (empty `fill` means a space); an odd remainder goes right. Lines already `width` wide are unchanged; empty lines stay empty. |
| `quote_text(t)` | `quote_text('hi')` → `"hi"` | Wraps in double quotes and backslash-escapes `\` and `"`. |
| `unquote_text(t)` | `unquote_text('"a b"')` → `a b` | Removes one matching surrounding quote pair (`'` or `"`) and resolves `\n`, `\t`, `\r`, `\"`, `\'`, `\\`. Unknown escapes keep their character; a dangling `\` is kept. |
| `common_prefix_lines(a, b)` | `common_prefix_lines('a' \|\| char(10) \|\| 'b', 'a' \|\| char(10) \|\| 'c')` → `a` | Longest common prefix measured in whole lines, joined with newlines. |
| `squish(t)` | `squish('  a   b ')` → `a b` | Collapses whitespace runs to one space and trims. |
| `ellipsis(t, n)` | `ellipsis('abcdef', 3)` → `abc…` | If longer than `n` characters, keeps `n` and appends `…`. `n = 0` → `''`. Character-counted. |
| `strip_prefix(t, prefix)` | `strip_prefix('foobar', 'foo')` → `bar` | Removes `prefix` when present, otherwise returns `t`. |
| `strip_suffix(t, suffix)` | `strip_suffix('foobar', 'bar')` → `foo` | Removes `suffix` when present, otherwise returns `t`. |

## Crypto, hashing and encoding functions

### crypto.rs

Inputs of hashing functions and the hex/base64 encoders accept **TEXT or
BLOB** (binary data should be passed as BLOB); `url_encode`, `url_decode` and
`html_escape` accept TEXT only. Hashes and encoders return TEXT. Decoders
return TEXT when the decoded bytes are valid UTF-8 and BLOB otherwise, and
`NULL` when the encoded input is malformed. `NULL` or an unsupported storage
class in an argument is an SQL error.

| Function | Example | Notes |
|---|---|---|
| `sha256(x)` | `sha256('abc')` → `ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad` | SHA-256, 64 hex characters. |
| `sha512(x)` | `sha512('abc')` → `ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f` | SHA-512, 128 hex characters. |
| `blake3(x)` | `blake3('abc')` → `6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85` | BLAKE3, 64 hex characters. |
| `hmac_sha256(key, msg)` | `hmac_sha256('key', 'msg')` → `2d93cbc1be167bcb1637a4a23cbff01a7878f0c50ee833954ea5221bb1b8c628` | HMAC-SHA256, any key length including empty. |
| `hmac_sha512(key, msg)` | `hmac_sha512('key', 'msg')` → `1e4b55b925ccc28ed90d9d18fc2393fcbe164c0d84e67e173cc5aa486b7afc106633c66bdc309076f5f8d9fdbbb62456f894f2c23377fbcc12f4ab2940eb6d70` | HMAC-SHA512. |
| `hex_encode(x)` | `hex_encode('hi')` → `6869` | Lowercase hex. |
| `hex_decode(t)` | `hex_decode('6869')` → `hi` | ASCII whitespace is ignored. Odd length or non-hex → `NULL`. Result is BLOB when not UTF-8. |
| `base64_encode(x)` | `base64_encode('hello')` → `aGVsbG8=` | Standard alphabet with padding. |
| `base64_decode(t)` | `base64_decode('aGVsbG8=')` → `hello` | Padding optional; whitespace ignored; malformed → `NULL`. |
| `base64url_encode(x)` | `base64url_encode(x'fbff')` → `-_8` | URL-safe alphabet, no padding. |
| `base64url_decode(t)` | `hex(base64url_decode('-_8'))` → `FBFF` | URL-safe; padded input is accepted; malformed → `NULL`. |
| `url_encode(t)` | `url_encode('a b/')` → `a%20b%2F` | Percent-encodes every byte except RFC 3986 unreserved `A-Z a-z 0-9 - . _ ~`; space becomes `%20`, never `+`. |
| `url_decode(t)` | `url_decode('a%20b')` → `a b` | Decodes `%XX`. `+` stays a literal plus. Invalid UTF-8 is returned as BLOB. |
| `html_escape(t)` | `html_escape('<a>')` → `&lt;a&gt;` | Escapes `& < > " '` (`&` first). Double-escaping already-escaped text is intentional. |
| `constant_time_eq(a, b)` | `constant_time_eq('abc', 'abc')` → `1` | Best-effort constant-time comparison (the length itself is not hidden). |
| `pbkdf2_sha256(password, salt, iterations)` | `pbkdf2_sha256('password', 'salt', 1)` → `120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b` | PBKDF2-HMAC-SHA256 with a 32-byte key, returned as hex. `iterations` must be `1..=10,000,000`, otherwise an SQL error. |

### crypto_more.rs

These functions take TEXT only (BLOB is rejected), and `NULL → error` through
the shared required-text convention.

| Function | Example | Notes |
|---|---|---|
| `md5(t)` | `md5('abc')` → `900150983cd24fb0d6963f7d28e17f72` | MD5, 32 hex characters. |
| `sha1(t)` | `sha1('abc')` → `a9993e364706816aba3e25717850c26c9cd0d89d` | SHA-1, 40 hex characters. |
| `sha3_256(t)` | `sha3_256('abc')` → `3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532` | SHA3-256 (FIPS 202 padding, domain byte `0x06`). |
| `keccak256(t)` | `keccak256('abc')` → `4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45` | Original Keccak padding (Ethereum, domain byte `0x01`); differs from `sha3_256` only in padding. |
| `sha384(t)` | `sha384('abc')` → `cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7` | SHA-384, 96 hex characters. |
| `blake2b_256(t)` | `blake2b_256('abc')` → `bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319` | BLAKE2b with a 32-byte digest (RFC 7693). |
| `hmac_sha1(key, msg)` | `hmac_sha1('Jefe', 'what do ya want for nothing?')` → `effcdf6ae5eb2fa2d27416d5f184df9c259a7c79` | HMAC-SHA1 (RFC 2104); keys longer than 64 bytes are hashed first. |

## Time functions

### timef.rs

Timestamp arguments (`ts`) accept INTEGER seconds, REAL (truncated toward
zero), numeric TEXT, or ISO-8601 TEXT that `parse_time` understands. Bucket
sizes and `n` counts are strict INTEGER arguments. `NULL` in a required
argument → error. Results outside chrono's representable range are `NULL`,
except `date_trunc`, which returns its input unchanged.

| Function | Example | Notes |
|---|---|---|
| `now_unix()` | `typeof(now_unix())` → `integer` | Current Unix time in seconds (UTC). Non-deterministic. |
| `time_bucket(size, ts)` | `time_bucket(3600, 1700000123)` → `1699999200` | Floors `ts` to a multiple of `size` seconds using Euclidean division, so negatives round down (`time_bucket(10, -1)` → `-10`). `size <= 0` returns `ts`; overflow near `i64::MIN` returns `ts`. |
| `time_bucket_ms(size, ts)` | `time_bucket_ms(1000, 1700000123456)` → `1700000123000` | Same flooring logic for millisecond-style inputs; no unit conversion is performed, the unit is whatever the caller passes. |
| `date_trunc(part, ts)` | `date_trunc('minute', -1)` → `-60` | Truncates to `second`, `minute`, `hour`, `day`, `week` (Monday start), `month`, `quarter` or `year`; names are case-insensitive and may be plural. Unknown units and out-of-range calendar values return `ts` unchanged. |
| `parse_time(t)` | `parse_time('2024-01-02T03:04:05Z')` → `1704164645` | RFC 3339 first, then `%Y-%m-%d %H:%M:%S`, `%Y-%m-%dT%H:%M:%S`, `%Y-%m-%d %H:%M`, `%Y-%m-%d`, `%Y/%m/%d %H:%M:%S`, `%Y/%m/%d`. Strings without a zone are UTC. Unparsable → `NULL`. |
| `format_time(ts, fmt)` | `format_time(0, '%Y-%m-%d')` → `1970-01-01` | chrono strftime formatting (UTC). Invalid format specifiers or out-of-range `ts` → `NULL`. |
| `day_of_week(ts)` | `day_of_week(1704326400)` → `4` | `1` = Monday … `7` = Sunday. `NULL` out of range. |
| `is_weekend(ts)` | `is_weekend(1704326400)` → `0` | `1` for Saturday/Sunday, else `0`. `NULL` out of range. |
| `to_seconds(ms)` | `to_seconds(-1500)` → `-2` | Floor division by 1000 (`div_euclid`), so negative values round down rather than toward zero. |
| `to_millis(seconds)` | `to_millis(-1)` → `-1000` | Multiplies by 1000; `NULL` on overflow. |
| `duration_parse(t)` | `duration_parse('1h30m')` → `5400` | Units `s m h d w` (case-insensitive), fractions allowed (`1.5h`), a leading `-`/`+` applies to the whole value, a trailing bare number means seconds (`'90'` → 90). An unknown unit discards the number before it (`'1x'` → 0). Saturates at the `i64` bounds. |
| `duration_format(seconds)` | `duration_format(5400)` → `1h30m` | Uses `w d h m s`, omits zero units, prints `0s` for zero and a leading `-` for negatives. |
| `add_seconds(ts, n)` | `add_seconds(0, 90)` → `90` | `NULL` on overflow. |
| `add_days(ts, n)` | `add_days(0, -1)` → `-86400` | `NULL` on overflow. |
| `add_months(ts, n)` | `add_months(1704067200, 1)` → `1706745600` | Keeps the time of day; the day is clamped to the target month's last day. `NULL` on overflow or out of range. |
| `start_of_quarter(ts)` | `start_of_quarter(1704326400)` → `1704067200` | 00:00 UTC of the first day of the quarter. `NULL` out of range. |
| `days_in_month(ts)` | `days_in_month(1704326400)` → `31` | `NULL` out of range. |

### timezone.rs

Offsets are **minutes from UTC** (`+09:00` = 540). Offset arguments accept
INTEGER minutes, REAL (rounded), or text in any form `offset_parse` accepts
(`+09:00`, `-0530`, `+9`, `Z`, `UTC`, …). Timestamp arguments accept INTEGER,
REAL (truncated) or numeric TEXT. `NULL` in a required argument → error;
invalid offset text → error (not `NULL`). No DST rules are applied: pass the
offset actually in effect.

| Function | Example | Notes |
|---|---|---|
| `offset_parse(t)` | `offset_parse('+09:00')` → `540` | Malformed text or a value outside `-12:00..=+14:00` → `NULL`. |
| `offset_format(minutes)` | `offset_format(540)` → `+09:00` | Signed `±HH:MM`. Pure formatter, no range check (`offset_format(1500)` → `+25:00`). Accepts text offsets as input too. |
| `format_in_offset(ts, offset, fmt)` | `format_in_offset(1700000000, 540, '%Y-%m-%d %H:%M')` → `2023-11-15 07:13` | chrono strftime in a fixed offset (`%z`, `%:z`, `%Z` work). Returns `''` when `ts` is out of range, the offset is impossible for chrono (≥ 24 hours), or `fmt` is invalid. |
| `date_in_offset(ts, offset)` | `date_in_offset(1700000000, 540)` → `2023-11-15` | `YYYY-MM-DD`; same failure mode (`''`). |
| `time_in_offset(ts, offset)` | `time_in_offset(1700000000, 540)` → `07:13:20` | `HH:MM:SS`; same failure mode (`''`). |
| `convert_offset(ts, from, to)` | `convert_offset(1700000000, 540, -330)` → `1700000000` | A Unix timestamp is an absolute instant, so the value is returned unchanged; the offsets are only type-checked. |
| `offset_hours(offset)` | `offset_hours(330)` → `5.5` | Offset as fractional hours. |
| `offset_from_name(t)` | `offset_from_name('JST')` → `540` | Case-insensitive fixed-offset abbreviation; unknown → `NULL`. Standard offsets only (no DST variants); ambiguous `IST` resolves to India (+05:30). |
| `offset_add(a, b)` | `offset_add(540, -330)` → `210` | Sum in minutes; `NULL` on overflow. |
| `offset_diff(a, b)` | `offset_diff(540, -330)` → `870` | `a - b`; `NULL` on overflow. |
| `offset_is_valid(offset)` | `offset_is_valid(840)` → `1` | `1` when within `-12:00..=+14:00` (`-720..=840`). |
| `format_rfc3339_offset(ts, offset, frac_digits)` | `format_rfc3339_offset(1700000000, 540, 3)` → `2023-11-15T07:13:20.000+09:00` | RFC 3339 with `frac_digits` fractional digits, clamped to 0..9 (second resolution, so always zeros). `''` on the same failures as `format_in_offset`. |

Known names for `offset_from_name` (hours): `utc gmt ut z wet` (0), `jst kst` (+9),
`hkt sgt awst` (+8), `acst` (+9:30), `aest` (+10), `nzst` (+12), `ist` (+5:30),
`npt` (+5:45), `pkt` (+5), `msk` (+3), `eet` (+2), `cet wat` (+1), `sast gst` (+2),
`eat` (+3), `est` (-5), `cst` (-6), `mst` (-7), `pst` (-8), `akst` (-9), `hst` (-10),
`ast` (-4), `nst` (-3:30), `art brt uyt` (-3), `clt` (-4), `cot pet` (-5), `vet` (-4).

### date_business.rs

All timestamp arguments are strict INTEGER Unix seconds (UTC): `NULL` or a
non-integer → error. Timestamps outside chrono's range → `NULL`. Dates are
returned as ISO `YYYY-MM-DD`, ISO weeks as `YYYY-Www`.

| Function | Example | Notes |
|---|---|---|
| `is_business_day(ts)` | `is_business_day(1704326400)` → `1` | `1` on Monday–Friday, else `0`. `NULL` out of range. |
| `next_business_day(ts)` | `next_business_day(1704326400)` → `1704412800` | 00:00 UTC of the first business day **strictly after** the day of `ts`; Friday, Saturday and Sunday all roll to Monday. |
| `add_business_days(ts, n)` | `datetime(add_business_days(1704326400, 1), 'unixepoch')` → `2024-01-05 00:00:00` | Shifts by `n` business days (negative allowed), keeping the time of day. `n = 0` is the identity. A weekend start treats the nearest business day in the direction of travel as the first one. `NULL` out of range. |
| `business_days_between(a, b)` | `business_days_between(1704067200, 1704412800)` → `5` | Number of Monday–Friday dates in the inclusive range `[a, b]`. `NULL` when the date of `a` is after the date of `b`, or out of range. |
| `easter_date(year)` | `easter_date(2024)` → `2024-03-31` | Gregorian Easter Sunday (Anonymous Gregorian algorithm). `NULL` outside years 1–9999. |
| `iso_week(ts)` | `iso_week(1704326400)` → `2024-W01` | ISO 8601 week. `NULL` out of range. |
| `quarter_of_year(ts)` | `quarter_of_year(1704326400)` → `1` | Calendar quarter 1–4. `NULL` out of range. |
| `fiscal_year(ts, start_month)` | `fiscal_year(1704326400, 4)` → `2023` | Label is the calendar year in which the fiscal year starts. `start_month` must be 1–12, else `NULL`; `NULL` also out of range. |
| `next_n_business_days(ts, n)` | `next_n_business_days(1704326400, 3)` → `2024-01-05\|2024-01-08\|2024-01-09` | The next `n` business dates after the day of `ts`, joined with `\|`. `n = 0` → `''`; `n < 0` or `n > 10000` → `NULL`. |
| `business_date_add_months(ts, n)` | `datetime(business_date_add_months(cast(strftime('%s','2026-01-31 15:00:00') as integer), 1), 'unixepoch')` → `2026-03-02 15:00:00` | Adds `n` months, clamps to the target month's end, then snaps a weekend result to the nearest weekday in the direction of travel. Keeps the time of day; `n = 0` is the identity. |
| `is_leap_year_ts(ts)` | `is_leap_year_ts(1704326400)` → `1` | `1` when the UTC year of `ts` is a leap year. `NULL` out of range. |

### cron.rs

Expressions use five fields: `minute hour day-of-month month day-of-week`.
Each field accepts `*`, single numbers, ranges (`9-17`), lists (`1,15,30`) and
steps (`*/15`, `9-17/2`). Weekday `0` is Sunday and `7` is accepted as Sunday.
Timestamps are UNIX seconds (strict INTEGER) interpreted in UTC with minute
resolution (seconds are ignored). `NULL` in a required argument → error.

| Function | Example | Notes |
|---|---|---|
| `cron_valid(expr)` | `cron_valid('*/15 9-17 * * 1-5')` → `1` | `0` for malformed expressions (wrong field count, out-of-range values, reversed ranges, step 0). |
| `cron_fields(expr)` | `cron_fields('0 0 1 1 0')` → `min=0 hour=0 dom=1 mon=1 dow=0` | Expanded, sorted, de-duplicated fields. `NULL` when invalid. |
| `cron_expand(expr, field)` | `cron_expand('*/15 9-17 * * 1-5', 'minute')` → `0,15,30,45` | Field names: `minute\|min\|0`, `hour\|1`, `dom\|day\|day-of-month\|2`, `month\|mon\|3`, `dow\|weekday\|day-of-week\|4` (case-insensitive). `NULL` for an invalid expression or unknown field. |
| `cron_describe(expr)` | `cron_describe('*/15 9-17 * * 1-5')` → `At minute 0,15,30,45 past hour 9-17 on Monday-Friday` | Short English description. `NULL` when invalid. |
| `cron_matches(expr, ts)` | `cron_matches('0 0 * * 1', 1704067200)` → `1` | `1` when the minute of `ts` matches. Invalid expressions → `0`. |
| `cron_matches_day(expr, ts)` | `cron_matches_day('0 0 15 * *', 1705276800)` → `1` | Date-only match (time of day ignored, month field honored). Invalid → `0`. |
| `cron_next(expr, from)` | `cron_next('0 0 * * *', 1704067200)` → `1704153600` | First matching minute strictly after `from`, minute-aligned. `NULL` when nothing matches within eight years, the expression is invalid, or arithmetic overflows. |
| `cron_prev(expr, from)` | `cron_prev('0 0 * * *', 1704067200)` → `1703980800` | First matching minute strictly before `from`. Same `NULL` cases. |
| `cron_next_n(expr, from, n)` | `cron_next_n('0 0 * * *', 1704067200, 3)` → `1704153600\|1704240000\|1704326400` | Up to `n` matches joined with `\|` (at most 1000). `n <= 0` → `''`; invalid expression or no match → `NULL`. |
| `cron_prev_n(expr, from, n)` | `cron_prev_n('0 0 * * *', 1704067200, 2)` → `1703980800\|1703894400` | Same, backwards. |

When both day-of-month and day-of-week are restricted, a day matches if
**either** field matches (classic Vixie cron). A field covering its whole range
behaves like `*`.

## Math functions

### mathf.rs

`NULL` arguments propagate to `NULL`. Non-numeric storage classes are errors.
Decimal operands (`a`, `b`) are read as TEXT (numbers must be quoted), while
`dec_round`'s `x` and every `scale` are numeric. Decimal inputs are exact
fixed-point on `i128`; results saturate instead of overflowing, and rounding
is half away from zero. Invalid decimal literals, division by zero and
out-of-domain integer arguments return `NULL`.

| Function | Example | Notes |
|---|---|---|
| `dec_round(x, scale)` | `dec_round(1.005, 2)` → `1.01` | Rounds using the shortest decimal representation (not the binary double), returning text with exactly `scale` decimals. `scale` is clamped to 0..12. Non-finite `x` → `NULL`. |
| `dec_add(a, b, scale)` | `dec_add('0.1', '0.2', 2)` → `0.30` | Exact decimal addition. Inputs accept a sign, one decimal point and an `e`/`E` exponent. Invalid literal → `NULL`. |
| `dec_sub(a, b, scale)` | `dec_sub('1.00', '0.30', 2)` → `0.70` | Exact decimal subtraction. |
| `dec_mul(a, b, scale)` | `dec_mul('1.5', '2.0', 2)` → `3.00` | Exact decimal multiplication. |
| `dec_div(a, b, scale)` | `dec_div('1', '3', 4)` → `0.3333` | Exact decimal division, rounded half away from zero. Zero divisor → `NULL`. |
| `pct(part, whole)` | `pct(1, 4)` → `25.0` | `part / whole * 100` as REAL. `whole = 0` or non-finite → `NULL`. |
| `clamp(x, lo, hi)` | `clamp(5, 0, 3)` → `3.0` | `lo > hi` or non-finite arguments → `NULL`. |
| `gcd(a, b)` | `gcd(-12, 18)` → `6` | GCD of absolute values. `NULL` if the true GCD does not fit in `i64` (the `i64::MIN` case). |
| `lcm(a, b)` | `lcm(4, 6)` → `12` | `0` if either is 0; `NULL` on overflow. |
| `is_prime(n)` | `is_prime(97)` → `1` | Deterministic Miller–Rabin for the full `i64` range. Negatives, 0 and 1 are not prime. |
| `factorial(n)` | `factorial(5)` → `120` | Defined for `0..=20`; outside → `NULL`. |
| `fib(n)` | `fib(10)` → `55` | `fib(0) = 0`, `fib(1) = 1`; defined for `0..=92`; outside → `NULL`. |
| `safe_div(a, b)` | `safe_div(10, 4)` → `2.5` | Division that returns `NULL` instead of infinity/NaN (`b = 0` or non-finite result). |
| `int_pow(base, exp)` | `int_pow(2, 10)` → `1024` | Integer power; negative exponent or overflow → `NULL`. |
| `is_pow2(n)` | `is_pow2(64)` → `1` | `1` when `n > 0` and a power of two. |
| `next_pow2(n)` | `next_pow2(5)` → `8` | Smallest power of two ≥ `n`; `n <= 0` → `1`; `NULL` if the result exceeds `i64::MAX`. |
| `bit_count(n)` | `bit_count(255)` → `8` | Number of set bits in the 64-bit two's-complement representation (`bit_count(-1)` → 64). |

### math_extra.rs

Required arguments: `NULL → error`. Invalid domains return `NULL`, and
combinatorial counts saturate at `i64::MAX` instead of overflowing.

| Function | Example | Notes |
|---|---|---|
| `modpow(base, exp, m)` | `modpow(2, 10, 1000)` → `24` | `(base ^ exp) mod m`. `NULL` when `exp < 0` or `m <= 0`. A negative base is normalized to its residue in `[0, m)`. |
| `modinv(a, m)` | `modinv(3, 11)` → `4` | Modular inverse in `[0, m)`. `NULL` when `m <= 0` or `a` and `m` are not coprime. |
| `binomial(n, k)` | `binomial(5, 2)` → `10` | `C(n, k)`; `0` for negative arguments or `k > n`; saturates at `i64::MAX`. |
| `permutations(n, k)` | `permutations(5, 2)` → `20` | `P(n, k)`; same domain rules and saturation. |
| `to_base(n, base)` | `to_base(255, 16)` → `ff` | Base `2..=36`, lowercase digits above 9, leading `-` for negatives. `NULL` outside the base range. |
| `from_base(t, base)` | `from_base('ff', 16)` → `255` | Base `2..=36`; surrounding whitespace, a leading sign and either letter case are accepted. `NULL` for an unsupported base, empty/invalid digits, or a value outside `i64`. |
| `digit_sum(n)` | `digit_sum(1234)` → `10` | Sum of the decimal digits of `\|n\|`. |
| `digital_root(n)` | `digital_root(9875)` → `2` | Repeated digit sum until one digit remains; `0` for 0. |
| `signum(x)` | `signum(-42)` → `-1` | `-1`, `0` or `1`. The argument is read as REAL, so `-0.5` keeps its sign; `-0.0` and NaN count as zero. (Exposed as `signum` so SQLite's built-in `sign()` is never shadowed.) |
| `divisor_count(n)` | `divisor_count(28)` → `6` | Number of positive divisors of `\|n\|`; `0` for 0; saturates. |
| `divisor_sum(n)` | `divisor_sum(28)` → `56` | Sum of the positive divisors of `\|n\|`; `0` for 0; saturates at `i64::MAX`. |
| `prime_factors(n)` | `prime_factors(12)` → `2,2,3` | Comma-separated prime factors with multiplicity; `''` for -1, 0 and 1. |
| `euler_totient(n)` | `euler_totient(36)` → `12` | Euler's phi of `\|n\|`: count of integers in `1..=\|n\|` coprime to it. `phi(1) = 1`, `phi(0) = 0`. |
| `collatz_steps(n)` | `collatz_steps(27)` → `111` | Steps to reach 1; `1` takes zero steps. `NULL` for `n <= 0` or if the sequence does not finish within 1,000,000 steps. |

## Geo functions

Latitudes are clamped to `-90..=90` and longitudes to `-180..=180` before the
trigonometric formulas; distances use the mean Earth radius of 6,371,000 m.
All arguments are required: `NULL → error`.

| Function | Example | Notes |
|---|---|---|
| `haversine(lat1, lon1, lat2, lon2)` | `haversine(0, 0, 0, 1)` → `111194.927` | Great-circle distance in meters. Finite even for antipodal points (the central angle is clamped to the asin domain). |
| `haversine_km(lat1, lon1, lat2, lon2)` | `haversine_km(0, 0, 0, 1)` → `111.195` | Same distance in kilometers. |
| `bearing(lat1, lon1, lat2, lon2)` | `bearing(0, 0, 1, 0)` → `0.0` | Initial bearing in degrees normalized to `0..360`. Identical points (and NaN input) → `0.0`. |
| `geohash(lat, lon, precision)` | `geohash(35.6812, 139.7671, 8)` → `xn76urx6` | Standard geohash alphabet. `precision` must be INTEGER and is clamped to 1..12 at the SQL boundary. |
| `geohash_decode(hash)` | `geohash_decode('xn76urx6')` → `35.68127632141113,139.76720809936523` | Returns the center of the cell as `lat,lon`. Case-insensitive; empty or invalid characters → `NULL`. |
| `midpoint(lat1, lon1, lat2, lon2)` | `midpoint(0, 0, 0, 90)` → `0,45` | Great-circle midpoint as `lat,lon`; antimeridian-safe. Antipodal points are undefined but a finite point is returned. |
| `dms_to_decimal(dms)` | `dms_to_decimal('35d41m23s')` → `35.689722` | Accepts `35d41m23s`, `35°41'23"N`, `-35 41 23`, a plain `35.5`, etc. Uppercase `S`/`W` force a negative sign; a negative degrees field also does. No numbers → `NULL`. |
| `decimal_to_dms(latlon)` | `decimal_to_dms('35.6897,139.7671')` → `35°41'22.9"N,139°46'1.6"E` | Formats `lat,lon` with hemisphere letters, seconds to one decimal. `NULL` unless the first two comma-separated numbers are finite. |

## Scalar list statistics (stats_scalar.rs)

Lists are comma-separated TEXT, e.g. `'1,2,3'`. Entries that are empty,
unparseable or non-finite (NaN/Inf) are skipped. `NULL` input → `NULL`; a list
with no usable entry → `NULL`; non-TEXT list input is an error.

| Function | Example | Notes |
|---|---|---|
| `list_mean(t)` | `list_mean('1,2,3,4')` → `2.5` | Arithmetic mean with a compensated sum; rescales on overflow. |
| `list_geomean(t)` | `list_geomean('4,9,-1,0')` → `6.0` | Geometric mean of the strictly positive entries; `NULL` if none. |
| `list_harmonic(t)` | `list_harmonic('2,4')` → `2.6667` | Harmonic mean of the strictly positive entries; `NULL` if none. |
| `list_rms(t)` | `list_rms('3,4')` → `3.5355` | Root mean square, magnitude-scaled to avoid overflow. |
| `list_sum_squares(t)` | `list_sum_squares('1,2,3')` → `14.0` | Sum of squares; may be `+Inf` on overflow. |
| `list_quantile(t, p)` | `list_quantile('0,10,20,30', 50)` → `15.0` | Linear-interpolation quantile (type 7); `p` is clamped to 0..100; `NULL` for an empty list or NaN `p`. |
| `zscore(x, mean, sd)` | `zscore(12, 10, 2)` → `1.0` | `(x - mean) / sd`; `sd = 0` → `0.0`; `NULL` for non-finite arguments. |
| `normalize_minmax(x, min, max)` | `normalize_minmax(5, 0, 10)` → `0.5` | `(x - min) / (max - min)`; `max = min` → `0.0`; `NULL` for non-finite arguments. |
| `list_median(t)` | `list_median('1,2,3,4')` → `2.5` | Mean of the two middle values for an even count, computed as `a/2 + b/2` to avoid overflow. |
| `list_mode(t)` | `list_mode('1,2,2,3')` → `2.0` | Most frequent value; ties go to the smallest value. |
| `list_variance(t)` | `list_variance('1,2,3,4')` → `1.6667` | Sample variance (n−1 denominator); `NULL` for fewer than two usable values. |
| `list_stddev(t)` | `list_stddev('2,2,2')` → `0.0` | Sample standard deviation; magnitude-scaled Welford update; `NULL` for fewer than two values. |
| `list_outliers(t)` | `list_outliers('1,2,3,4,100')` → `100` | Values outside the Tukey fences `Q1 − 1.5·IQR` / `Q3 + 1.5·IQR`, in original order, joined with `\|`. Needs ≥ 4 values (`NULL` otherwise); `''` means no outliers. |

## Aggregate statistics (stats.rs)

These eleven functions are true SQL aggregates: they can appear in any
aggregate context (`GROUP BY`, `HAVING`, `ORDER BY`) and accept a
`FILTER (WHERE ...)` clause.

| Function | Example | Notes |
|---|---|---|
| `median(x)` | `(select median(column1) from (values (1),(2),(3),(4)))` → `2.5` | Middle value; for an even count the average of the two middle values, computed as `a/2 + b/2` so huge values cannot overflow. |
| `percentile(x, p)` | `(select percentile(column1, 25) from (values (0),(10),(20),(30)))` → `7.5` | `p` in 0..100, clamped; NaN falls back to 50; the first non-NULL `p` in the group wins. Linear interpolation between ranks (type 7, like Excel `PERCENTILE.INC` / NumPy default). |
| `stddev(x)` | `(select stddev(column1) from (values (1),(2),(3),(4),(5)))` → `1.5811` | **Sample** standard deviation (n−1). `NULL` for n < 2. Welford update, stable with large offsets. |
| `variance(x)` | `(select variance(column1) from (values (1),(2),(3),(4),(5)))` → `2.5` | **Sample** variance (n−1). `NULL` for n < 2. |
| `mode(x)` | `(select mode(column1) from (values (1),(1),(2)))` → `1` | Most frequent value, compared type-first (`1`, `1.0` and `'1'` are distinct; order INTEGER < REAL < TEXT < BLOB). Ties go to the smallest key. Returns the original SQLite value. `NULL` ignored. |
| `product(x)` | `(select product(column1) from (values (2),(3),(4)))` → `24.0` | Multiplies non-NULL values; `NULL` for an empty group; becomes `0` once a zero is seen; `0 × Inf` (NaN) → `NULL`. |
| `covar(x, y)` | `(select covar(column1, column2) from (values (1,2),(2,4),(3,6)))` → `2.0` | **Sample** covariance (n−1); rows where either side is NULL/NaN are skipped; `NULL` for n < 2. |
| `corr(x, y)` | `(select corr(column1, column2) from (values (1,2),(2,4),(3,6)))` → `1.0` | Pearson correlation clamped to −1..1; `NULL` when either series has zero spread or n < 2. |
| `skewness(x)` | `(select skewness(column1) from (values (1),(2),(3),(4),(5)))` → `0.0` | Adjusted Fisher–Pearson skewness (same as Excel `SKEW`); `NULL` for n < 3 or zero spread. |
| `kurtosis(x)` | `(select kurtosis(column1) from (values (1),(2),(3),(4)))` → `-1.2` | Adjusted Fisher **excess** kurtosis (same as Excel `KURT`); `NULL` for n < 4 or zero spread. |
| `entropy_agg(x)` | `(select entropy_agg(column1) from (values ('a'),('a'),('b'),('b')))` → `1.0` | Shannon entropy in bits over distinct values, type-aware like `mode`. `NULL` for an empty group; a single category gives `0.0`. |

Common semantics: `NULL` and NaN inputs are ignored, so an empty group yields
`NULL`. Numeric aggregates read their arguments as INTEGER/REAL; a TEXT
argument is an SQL error (unlike built-in `avg()`, which coerces it). Results
that are not finite (overflow, an infinity in the input, zero spread) come
back as `NULL`, never NaN or infinity.

### GROUP BY examples

```sql
with sales(dept, amount) as (
  values ('A', 10), ('A', 20), ('A', 40), ('B', 5), ('B', 15)
)
select dept,
       median(amount)        as med,
       percentile(amount, 25) as p25,
       stddev(amount)         as sd,
       variance(amount)       as var,
       mode(amount)           as mode,
       product(amount)        as prod
from sales
group by dept
order by dept;
```

| dept | med | p25 | sd | var | mode | prod |
|---|---|---|---|---|---|---|
| A | 20.0 | 15.0 | 15.275252 | 233.333333 | 10 | 8000.0 |
| B | 10.0 | 7.5 | 7.071068 | 50.0 | 5 | 75.0 |

Two-argument aggregates in the same shape:

```sql
with t(x, y) as (values (1, 2), (2, 4), (3, 6))
select covar(x, y) as cov, corr(x, y) as r from t;
-- 2.0 | 1.0
```

### Window (OVER) usage

These aggregates are registered as plain aggregates without an `xInverse` /
`xValue` implementation, so SQLite **rejects** them in a window context:

```sql
select x, median(x) over (order by x) from (values (1), (2), (3));
-- median() may not be used as a window function
```

The same error is raised for `percentile`, `stddev`, `variance`, `mode`,
`product`, `covar`, `corr`, `skewness`, `kurtosis` and `entropy_agg`. Built-in
window aggregates still work normally:

```sql
select x, sum(x) over (order by x) from (values (1), (2), (3));
-- 1 | 1
-- 2 | 3
-- 3 | 6
```

To compute a running statistic, use a correlated subquery instead:

```sql
with t(x) as (values (1), (2), (3))
select x, (select median(y) from t y where y.x <= t.x) as running_median
from t;
-- 1 | 1.0
-- 2 | 1.5
-- 3 | 2.0
```

For genuinely incremental windows, the `window_functions` feature provides
`running_sum`, `running_avg`, `running_min`, `running_max` and `ewma`, which
are registered as window functions and accept `OVER (...)`.

## ID functions (ids.rs)

Generators are non-deterministic and are not constant-folded. Entropy comes
from time, a process-wide atomic counter and the output address mixed through
BLAKE3 (deliberately no OS randomness); UUIDv7 and ULID are monotonic within a
process and a backwards clock never lowers their timestamp. Inspectors are
deterministic and raise an SQL error for invalid input or `NULL`.

| Function | Example | Notes |
|---|---|---|
| `uuid4()` | `length(uuid4())` → `36` | Random (version 4, RFC 9562 variant) UUID as canonical lowercase text. |
| `uuid7()` | `uuid_version(uuid7())` → `7` | Time-ordered UUIDv7: 48-bit Unix milliseconds plus a 12-bit sequence. Strictly increasing within a process. |
| `ulid()` | `length(ulid())` → `26` | 26-character Crockford base32 ULID (48-bit millisecond timestamp + 80-bit random part). Monotonic within a process. |
| `nanoid(n)` | `length(nanoid(21))` → `21` | URL-friendly ID from the alphabet `_-0123456789a-zA-Z`. `n` is clamped to 1..128, so `nanoid(0)` still returns one character. |
| `uuid_version(t)` | `uuid_version('550e8400-e29b-41d4-a716-446655440000')` → `4` | Version nibble. Accepts canonical `8-4-4-4-12`, 32 plain hex digits, `{...}` braces and a `urn:uuid:` prefix, case-insensitively. Error if not a UUID. |
| `uuid7_timestamp(t)` | `uuid7_timestamp(uuid7()) > 0` → `1` | 48-bit Unix-millisecond timestamp of a UUIDv7. Error if the text is not a UUIDv7. |
| `ulid_timestamp(t)` | `ulid_timestamp(ulid()) > 0` → `1` | Millisecond timestamp of a ULID. Error if not a ULID. |
| `uuid_to_bytes(t)` | `length(uuid_to_bytes(uuid4()))` → `16` | 16-byte BLOB. Error if not a UUID. |
| `bytes_to_uuid(b)` | `bytes_to_uuid(x'00112233445566778899aabbccddeeff')` → `00112233-4455-6677-8899-aabbccddeeff` | Canonical UUID text. Error unless the BLOB is exactly 16 bytes. |

## JSON functions

### Path syntax (shared by jsonf.rs and json_extra.rs)

* A path that is empty or starts with `/` is a **JSON Pointer** (RFC 6901):
  `/a/b/0`. The empty path addresses the whole document. `~1` decodes to `/`
  and `~0` to `~`; in `jsonf` any other `~` sequence makes the path invalid.
* Any other path is **dot notation**: `a.b.0`. Tokens are literal, so a key
  containing a dot must be addressed with pointer syntax (`/a.b`).
* Array elements are addressed by a token made only of ASCII digits. `-`
  never addresses an existing element for reads. `jsonf` accepts leading zeros
  in indices; `json_set_path`, `json_remove_path` and `json_patch_apply` use
  strict RFC 6901 indices (`0` or digits without a leading zero).
* Malformed JSON, `NULL`/non-TEXT arguments and unusable paths yield `NULL`
  instead of an error.

### jsonf.rs

| Function | Example | Notes |
|---|---|---|
| `json_get(doc, path)` | `json_get('{"a":{"b":[10,20]}}', 'a.b.1')` → `20` | Strings are returned raw; every other value in compact JSON form. A JSON `null` value is the text `null`, while a missing path is SQL `NULL` (use `json_has` to distinguish). |
| `json_has(doc, path)` | `json_has('{"a":1}', 'b')` → `0` | `1` when the path exists, `0` when not. `NULL` only for an invalid document/path or non-text argument. |
| `json_type_of(doc, path)` | `json_type_of('{"a":null}', 'a')` → `null` | One of `null`, `boolean`, `number`, `string`, `array`, `object`. `NULL` when the path does not exist. |
| `json_format(doc)` | `replace(json_format('{"a":1}'), char(10), '\|')` → `{\|  "a": 1\|}` | Pretty-printed (two-space indent) JSON. `NULL` for malformed input. |
| `json_pointer_escape(key)` | `json_pointer_escape('a/b~c')` → `a~1b~0c` | Escapes one key for a JSON Pointer (`~` → `~0` first, then `/` → `~1`). `NULL` for non-text. |
| `json_paths(doc)` | `json_paths('{"a":{"b":1},"c":[2,3]}')` → `/a\|/a/b\|/c\|/c/0\|/c/1` | Every node path in pre-order (containers included, root excluded) as pointers joined with `\|`. `''` when there are no children; `NULL` for invalid JSON. |
| `json_sum(doc, path)` | `json_sum('{"v":[1,2,3]}', 'v')` → `6` | Sums the numeric array at `path`. `NULL` when the path is missing, is not an array, or the array contains a non-number. An empty array sums to `0`. Exact integer sums stay INTEGER; any float (or an integer sum outside `i64`) produces REAL. |
| `json_merge_patch(a, b)` | `json_merge_patch('{"a":1}', '{"a":null}')` → `{}` | RFC 7396 merge patch: objects merge recursively, `null` removes a member, any non-object patch replaces the target. `NULL` for malformed input. |
| `json_valid_or_null(doc)` | `json_valid_or_null('{"a":1}')` → `{"a":1}` | Returns the document unchanged when it is valid JSON, `NULL` otherwise. |

### json_extra.rs

| Function | Example | Notes |
|---|---|---|
| `json_keys(doc)` | `json_keys('{"a":1,"b":2}')` → `a\|b` | Object keys, or array indices as text, joined with `\|`. `NULL` for scalars or invalid JSON. |
| `json_values(doc)` | `json_values('[true,[1,2]]')` → `true\|[1,2]` | Top-level values joined with `\|`: strings unquoted, everything else compact JSON. A scalar document yields one entry. |
| `json_array_len(doc)` | `json_array_len('[1,2,3]')` → `3` | Element count for arrays; `NULL` for every other JSON type or invalid JSON. |
| `json_set_path(doc, path, value)` | `json_set_path('{"a":1}', 'a', '2')` → `{"a":2}` | `value` is parsed as JSON, falling back to a JSON string when it is not valid JSON. Missing objects/arrays are created along the path; `-` appends to an array; an out-of-range index → `NULL`; an empty path replaces the whole document. |
| `json_remove_path(doc, path)` | `json_remove_path('{"a":1,"b":2}', 'a')` → `{"b":2}` | A missing path leaves the document unchanged. Removing the root (empty path) → `NULL`; a non-numeric index into an array → `NULL`. |
| `json_merge(a, b)` | `json_merge('{"a":1,"b":2}', '{"b":3}')` → `{"a":1,"b":3}` | Shallow merge of two objects; `b` wins on conflicts. `NULL` unless both sides are objects. |
| `json_flatten(doc)` | `json_flatten('{"a":{"b":1,"c":[2,3]}}')` → `a.b=1\|a.c[0]=2\|a.c[1]=3` | Leaf entries as `path=value` joined with `\|`; object members use dots, arrays `[i]`; empty containers are kept as leaves. A scalar root yields just its value. |
| `json_deep_merge(a, b)` | `json_deep_merge('{"a":{"x":1}}', '{"a":{"y":2}}')` → `{"a":{"x":1,"y":2}}` | Recursive merge: objects merge member by member, everything else is taken from `b`. `NULL` for invalid JSON on either side. |
| `json_sort_keys(doc)` | `json_sort_keys('{"b":1,"a":2}')` → `{"a":2,"b":1}` | Recursively sorts object keys; arrays keep their order. `NULL` for invalid JSON. |
| `json_sum_values(doc)` | `json_sum_values('{"a":1,"b":[2,3]}')` → `6` | Sums every number nested anywhere in the document. Returns INTEGER when the total is whole and exactly representable, otherwise REAL. `NULL` for invalid JSON. |
| `json_walk_paths(doc)` | `json_walk_paths('{"a":{"b":1},"d":[]}')` → `a.b\|d` | Leaf paths joined with `\|` (empty containers count as leaves). A scalar root is reported as `$`. `NULL` for invalid JSON. |
| `json_patch_apply(doc, patch)` | `json_patch_apply('{"a":1}', '[{"op":"replace","path":"/a","value":2}]')` → `{"a":2}` | Applies an RFC 6902-style patch array with `add`, `remove`, `replace`, `test`, `move` and `copy`. A missing parent, failing `test`, or malformed operation makes the whole patch return `NULL`. |

## Path functions (pathf.rs)

Lexical only: nothing touches the filesystem. Both `/` and `\` are separators
on every platform. Roots are a leading separator, a drive (`C:`), or a UNC
share (`\\server\share`). Returned paths keep the separator style of their
input; `path_join` falls back to the platform separator only when neither
argument contains one. Hidden files (`.bashrc`) have no extension,
`archive.tar.gz` has extension `gz` and stem `archive.tar`, and a trailing dot
gives an empty extension. `NULL` or non-TEXT arguments yield `NULL`.

| Function | Example | Notes |
|---|---|---|
| `path_ext(p)` | `path_ext('archive.tar.gz')` → `gz` | `NULL` when there is no extension (including hidden files); `''` for a trailing dot. |
| `path_stem(p)` | `path_stem('archive.tar.gz')` → `archive.tar` | Final component without its extension; `.bashrc` keeps its leading dot. |
| `path_filename(p)` | `path_filename('a/b/')` → `b` | Final component, skipping `.` and trailing separators. `NULL` for an empty path, `..`, or a root only. |
| `path_dir(p)` | `path_dir('a/b/c.txt')` → `a/b` | Parent directory. `''` for a single relative component (`path_dir('a')` → `''`); `NULL` for a root only (`/`, `C:\`) or empty input. |
| `path_join(a, b)` | `path_join('a/b', 'c')` → `a/b/c` | A rooted `b` replaces `a`; an empty argument leaves the other untouched; separators are unified to one style. |
| `path_is_absolute(p)` | `path_is_absolute('C:\x')` → `1` | `1` for a leading separator, a drive **root** or a UNC share. `C:x` is drive-relative → `0`; `''` → `0`. |
| `path_normalize(p)` | `path_normalize('a/./b/../c')` → `a/c` | Folds `.` and `..`, keeps the root intact, preserves separator style. `''` stays `''`; a relative path that vanishes becomes `.`. |
| `path_parts(p)` | `path_parts('/a/./b/../c')` → `a\|b\|..\|c` | Non-empty components except `.`, joined with `\|` (`..` is kept). `''` for empty input. |
| `path_with_ext(p, ext)` | `path_with_ext('a/b.txt', 'md')` → `a/b.md` | Replaces the extension of the final component; one leading dot of `ext` is stripped; an empty `ext` removes the extension; paths without a final component are returned unchanged. |
| `path_common_prefix(a, b)` | `path_common_prefix('a/b/c', 'a/b/d')` → `a/b` | Longest common prefix ending on a component boundary. The root is compared case-insensitively, components case-sensitively. `''` when the roots differ. |

## Validation functions

### validate.rs

Predicates return `1` for a valid value and `0` otherwise, after trimming
surrounding whitespace. `NULL` or non-TEXT input is an SQL error, with one
exception: `is_port` accepts numbers and returns `0` for `NULL`.

| Function | Example | Notes |
|---|---|---|
| `is_email(t)` | `is_email('a@b.com')` → `1` | Practical RFC 5322 check: exactly one `@`, dot-atom local part (≤ 64 chars), DNS domain or an address literal (`[192.0.2.1]`, `[IPv6:::1]`), total ≤ 254 chars. |
| `is_url(t)` | `is_url('https://example.com')` → `1` | Only `http`/`https`; a host is required; userinfo and an optional valid port are allowed; bracketed IPv6 literals supported; whitespace/control characters rejected. |
| `is_ip(t)` | `is_ip('::1')` → `1` | Any IPv4 or IPv6 address; IPv6 zone suffixes (`fe80::1%eth0`) are accepted. |
| `is_hex(t)` | `is_hex('abc')` → `1` | Non-empty hexadecimal digits; odd lengths are valid; `0x` prefix and embedded spaces are not. |
| `is_uuid(t)` | `is_uuid('550e8400-e29b-41d4-a716-446655440000')` → `1` | Canonical `8-4-4-4-12` text (36 chars), case-insensitive. |
| `luhn(t)` | `luhn('4111111111111111')` → `1` | Luhn check digit. Spaces and hyphens between digits are ignored, any other character invalidates; at least two digits; must start and end with a digit. |
| `is_ipv4(t)` | `is_ipv4('1.2.3.4')` → `1` | Dotted-quad IPv4. |
| `is_ipv6(t)` | `is_ipv6('::1')` → `1` | IPv6, optionally with a zone suffix. |
| `is_domain(t)` | `is_domain('example.com')` → `1` | Hostname with at least two labels, each valid (≤ 63 chars, no leading/trailing `-`), and an alphabetic TLD of two or more characters. `localhost` and `example.123` are rejected. |
| `is_json(t)` | `is_json('{}')` → `1` | Well-formed JSON text of any top-level type. |
| `is_port(x)` | `is_port(NULL)` → `0` | `1` when the value is a whole number in 1..65535. Accepts INTEGER, REAL (must have no fractional part) or numeric TEXT; `NULL` and anything else → `0` (never an error). |

### validate_extra.rs

One TEXT argument. `NULL` → `NULL`; a non-TEXT value → error; malformed text
never raises an error. Checksum-based identifiers ignore spaces and hyphens.

| Function | Example | Notes |
|---|---|---|
| `is_isbn10(t)` | `is_isbn10('0-306-40615-2')` → `1` | Nine digits plus a check digit that may be `X` (value 10). |
| `is_isbn13(t)` | `is_isbn13('978-0-306-40615-7')` → `1` | EAN-13 checksum with a `978` or `979` bookland prefix. |
| `is_ean13(t)` | `is_ean13('4006381333931')` → `1` | Exactly 13 digits with a valid EAN-13 checksum. |
| `is_jwt(t)` | `is_jwt('a.b.c')` → `0` | Exactly three non-empty base64url segments (unpadded, RFC 7515). The example fails because one-character segments are invalid base64url length. |
| `is_iban(t)` | `is_iban('GB82WEST12345698765432')` → `1` | Spaces ignored, uppercased; 2 letters, 2 check digits, alphanumerics; mod-97 equals 1; the length is checked against the SWIFT registry when the country is known. |
| `is_bic(t)` | `is_bic('DEUTDEFF')` → `1` | ISO 9362: 8 or 11 characters; first 6 letters, the rest alphanumeric. |
| `credit_card_brand(t)` | `credit_card_brand('4111 1111 1111 1111')` → `visa` | Returns `visa`, `mastercard`, `amex`, `discover`, `jcb`, `unionpay` or `unknown` (lowercase). Non-digits are ignored; the digit count must be plausible for the detected network. `NULL` → `NULL`. |
| `is_mac(t)` | `is_mac('00:1A:2B:3C:4D:5E')` → `1` | MAC-48: six two-digit hex octets with one consistent separator (`:` or `-`). |
| `is_iso8601(t)` | `is_iso8601('2024-02-29')` → `1` | Extended-format date, time or date-time: `YYYY-MM-DD`, `YYYY-MM-DDThh:mm[:ss[.fraction]][Z\|±hh:mm]` or `hh:mm[:ss[.fraction]]`; `T`/`Z` may be lowercase; calendar fields are range-checked. |
| `is_duration_iso8601(t)` | `is_duration_iso8601('PT30S')` → `1` | `[-]P[nY][nM][nW][nD][T[nH][nM][nS]]` with at least one component, strictly decreasing units, no mixing of weeks with other components, and a fraction only on the final component. |
| `is_slug(t)` | `is_slug('hello-world')` → `1` | Non-empty lowercase ASCII letters/digits grouped by single hyphens (`a--b`, `-a`, `Hello` are rejected). |
| `is_ipv4_cidr(t)` | `is_ipv4_cidr('192.168.0.1/24')` → `1` | Dotted-quad address plus `/0`..`/32`, without a sign or leading zeros in the prefix. |
| `is_japanese_phone(t)` | `is_japanese_phone('03-1234-5678')` → `1` | Japanese domestic number: 10 or 11 digits, starting with `0`, second digit non-zero; separators `-`, spaces and parentheses are ignored, other characters invalidate. |

## Collations (collations.rs)

Collations are used with the `COLLATE` operator; they affect comparisons,
`ORDER BY`, `GROUP BY`, `DISTINCT` and indexes that declare them.

| Collation | Example | Ordering |
|---|---|---|
| `NATURAL` | `(select group_concat(x, ',') from (select 'file10' x union all select 'file2' union all select 'file1' order by x collate "NATURAL"))` → `file1,file2,file10` | Runs of ASCII digits compare numerically (`file2` < `file10`). Equal numeric runs are ordered by original run length, so leading zeros stay stable. Other characters compare by code point. |
| `UNICODE_NOCASE` | `'a' = 'A' collate UNICODE_NOCASE` → `1` | Lowercases both sides with Unicode `to_lowercase`, then compares. |
| `NUMERIC` | `'2' collate NUMERIC < '10'` → `1` | When both sides parse as numbers after trimming, compares them as `f64`; otherwise falls back to plain text comparison. Compare with the default collation, where `'2' < '10'` is `0`. |

`NATURAL` is also an SQL keyword (`NATURAL JOIN`), so some positions require
quoting the collation name: `COLLATE "NATURAL"`. `UNICODE_NOCASE` and `NUMERIC`
can be used unquoted.

## Table-valued functions

These are eponymous-only virtual tables: read-only tables produced by calling
the module with arguments in the `FROM` clause. The visible column(s) come
first; the arguments are hidden columns supplied as equality constraints.
`select *` returns only the visible columns. `split`, `lines`, `chars` and
`regex_matches` are registered by the `table_functions` feature; `csv_each`
by `csv_vtab`.

| Function | Schema | Rows |
|---|---|---|
| `split(text, sep)` | `value` (hidden: `text`, `sep`) | One row per `text.split(sep)` part. Empty `text` → no rows; empty `sep` → the whole text as one row. |
| `lines(text)` | `value` (hidden: `text`) | One row per line (Rust `str::lines`: split on `\n`, a trailing `\r` stripped, a trailing newline does not add an empty row). `''` → no rows. |
| `chars(text)` | `value` (hidden: `text`) | One row per Unicode scalar value. `''` → no rows. |
| `regex_matches(pattern, text)` | `match` (hidden: `pattern`, `text`) | One row per non-overlapping regex match (the whole match; capture groups are not emitted). Invalid pattern → no rows. |
| `csv_each(text)` | `row_no`, `col_no`, `value` (hidden: `text`) | One row per CSV field. Row and column numbers are 1-based. RFC 4180 quoting is honored (commas, newlines and `""` inside quotes); CRLF is accepted; there is no header handling. A blank line yields one empty field for that row; a trailing newline does not add an extra row. `''` → no rows. |

```sql
select * from split('a,b,c', ',');
-- a
-- b
-- c

select * from lines('one' || char(10) || 'two');
-- one
-- two

select * from chars('ab');
-- a
-- b

select * from regex_matches('\d+', 'a12b345');
-- 12
-- 345

select * from csv_each('name,age' || char(10) || 'Ann,30');
-- 1 | 1 | name
-- 1 | 2 | age
-- 2 | 1 | Ann
-- 2 | 2 | 30
```

Constraints on the hidden argument columns are pushed into the scan, while
`WHERE` clauses on the visible column filter the produced rows:

```sql
select * from split('a,b,c', ',') where value <> 'b';
-- a
-- c
```



