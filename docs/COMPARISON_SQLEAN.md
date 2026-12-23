# sqlean function coverage

Compared with sqlean 0.30.0 (`sqlean.dll`): 264 sqlean function names.
`equiv` means a differently named function in this extension produced the
same results for the sampled arguments; `family` means no 1:1 equivalent was
verified but the same family exists here; `missing` means nothing comparable.

- same name: 99
- verified equivalent under another name: 21
- same family only: 140
- missing: 4

| sqlean | args | status | ours / family |
|---|---:|---|---|
| `age` | 2 | same | age |
| `bit_length` | 1 | same | bit_length |
| `blake3` | 1 | same | blake3 |
| `blake3_agg` | 1 | same | blake3_agg |
| `btrim` | 1 | same | btrim |
| `caverphone` | 1 | same | caverphone |
| `char_length` | 1 | equiv | char_count |
| `character_length` | 1 | equiv | char_count |
| `crypto_blake3` | 1 | equiv | blake3 |
| `crypto_blake3_agg` | 1 | same | crypto_blake3_agg |
| `crypto_decode` | 2 | family | crypto/hash functions |
| `crypto_encode` | 2 | family | crypto/hash functions |
| `crypto_md5` | 1 | equiv | md5 |
| `crypto_md5_agg` | 1 | same | crypto_md5_agg |
| `crypto_sha1` | 1 | equiv | sha1 |
| `crypto_sha1_agg` | 1 | same | crypto_sha1_agg |
| `crypto_sha256` | 1 | equiv | sha256 |
| `crypto_sha256_agg` | 1 | same | crypto_sha256_agg |
| `crypto_sha384` | 1 | equiv | sha384 |
| `crypto_sha384_agg` | 1 | same | crypto_sha384_agg |
| `crypto_sha512` | 1 | equiv | sha512 |
| `crypto_sha512_agg` | 1 | same | crypto_sha512_agg |
| `crypto_xxh32` | 1 | same | crypto_xxh32 |
| `crypto_xxh32_agg` | 1 | same | crypto_xxh32_agg |
| `crypto_xxh3_128` | 1 | same | crypto_xxh3_128 |
| `crypto_xxh3_128_agg` | 1 | same | crypto_xxh3_128_agg |
| `crypto_xxh3_64` | 1 | same | crypto_xxh3_64 |
| `crypto_xxh3_64_agg` | 1 | same | crypto_xxh3_64_agg |
| `crypto_xxh64` | 1 | same | crypto_xxh64 |
| `crypto_xxh64_agg` | 1 | same | crypto_xxh64_agg |
| `date_add` | 2 | same | date_add |
| `date_part` | 2 | same | date_part |
| `date_trunc` | 2 | same | date_trunc |
| `decode` | 2 | same | decode |
| `define` | 2 | same | define |
| `define_free` | 0 | same | define_free |
| `dlevenshtein` | 2 | same | dlevenshtein |
| `dur_h` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `dur_m` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `dur_ms` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `dur_ns` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `dur_s` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `dur_us` | 0 | family | duration helpers (`duration_parse`/`duration_format`) |
| `edit_distance` | 2 | same | edit_distance |
| `encode` | 2 | same | encode |
| `eval` | 1 | same | eval |
| `fileio_append` | 2 | family | `file_io` feature (opt-in) |
| `fileio_mkdir` | 1 | family | `file_io` feature (opt-in) |
| `fileio_mode` | 1 | family | `file_io` feature (opt-in) |
| `fileio_read` | 1 | family | `file_io` feature (opt-in) |
| `fileio_symlink` | 2 | family | `file_io` feature (opt-in) |
| `fileio_write` | 2 | family | `file_io` feature (opt-in) |
| `fuzzy_caver` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_damlev` | 2 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_editdist` | 2 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_hamming` | 2 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_jarowin` | 2 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_leven` | 2 | equiv | levenshtein |
| `fuzzy_osadist` | 2 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_phonetic` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_rsoundex` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_script` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_soundex` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `fuzzy_translit` | 1 | family | fuzzy matching (`english`, `spellfix`) |
| `gen_random_uuid` | 0 | same | gen_random_uuid |
| `hamming` | 2 | same | hamming |
| `ip_contains` | 2 | equiv | cidr_contains |
| `ip_family` | 1 | family | `ipnet`, `net_extra` |
| `ip_host` | 1 | family | `ipnet`, `net_extra` |
| `ip_masklen` | 1 | family | `ipnet`, `net_extra` |
| `ip_network` | 1 | family | `ipnet`, `net_extra` |
| `ipcontains` | 2 | equiv | cidr_contains |
| `ipfamily` | 1 | equiv | ip_version |
| `iphost` | 1 | same | iphost |
| `ipmasklen` | 1 | same | ipmasklen |
| `ipnetwork` | 1 | equiv | cidr_network |
| `jaro_winkler` | 2 | same | jaro_winkler |
| `left` | 2 | same | left |
| `levenshtein` | 2 | same | levenshtein |
| `lpad` | 2 | same | lpad |
| `lsmode` | 1 | same | lsmode |
| `make_date` | 3 | same | make_date |
| `make_timestamp` | 6 | same | make_timestamp |
| `math_acos` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_acosh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_asin` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_asinh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_atan` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_atan2` | 2 | family | math helpers (`mathf`, `math_extra`) |
| `math_atanh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_ceil` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_cos` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_cosh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_degrees` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_exp` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_floor` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_ln` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_log` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_log10` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_log2` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_mod` | 2 | family | math helpers (`mathf`, `math_extra`) |
| `math_pi` | 0 | family | math helpers (`mathf`, `math_extra`) |
| `math_pow` | 2 | family | math helpers (`mathf`, `math_extra`) |
| `math_radians` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_round` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_sin` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_sinh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_sqrt` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_tan` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_tanh` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `math_trunc` | 1 | family | math helpers (`mathf`, `math_extra`) |
| `md5` | 1 | same | md5 |
| `md5_agg` | 1 | same | md5_agg |
| `median` | 1 | same | median |
| `mkdir` | 1 | missing |  |
| `now` | 0 | same | now |
| `osa_distance` | 2 | same | osa_distance |
| `percentile` | 2 | same | percentile |
| `percentile_25` | 1 | same | percentile_25 |
| `percentile_75` | 1 | same | percentile_75 |
| `percentile_90` | 1 | same | percentile_90 |
| `percentile_95` | 1 | same | percentile_95 |
| `percentile_99` | 1 | same | percentile_99 |
| `phonetic_hash` | 1 | same | phonetic_hash |
| `rand_exp` | 0 | family | `random_extra` |
| `rand_float` | 0 | same | rand_float |
| `rand_int` | 0 | same | rand_int |
| `rand_keyed_float` | 2 | family | `random_extra` |
| `rand_keyed_int` | 2 | family | `random_extra` |
| `rand_norm` | 0 | family | `random_extra` |
| `rand_secure_blob` | 1 | family | `random_extra` |
| `rand_secure_int` | 0 | family | `random_extra` |
| `rand_seed` | 0 | family | `random_extra` |
| `readfile` | 1 | missing |  |
| `regexp` | 2 | same | regexp |
| `regexp_capture` | 2 | same | regexp_capture |
| `regexp_like` | 2 | equiv | regex_match |
| `regexp_replace` | 3 | equiv | regex_replace |
| `regexp_substr` | 2 | equiv | regex_extract |
| `repeat` | 2 | same | repeat |
| `reverse` | 1 | same | reverse |
| `right` | 2 | same | right |
| `rpad` | 2 | same | rpad |
| `rsoundex` | 1 | same | rsoundex |
| `script_code` | 1 | same | script_code |
| `sha1` | 1 | same | sha1 |
| `sha1_agg` | 1 | same | sha1_agg |
| `sha256` | 1 | same | sha256 |
| `sha256_agg` | 1 | same | sha256_agg |
| `sha384` | 1 | same | sha384 |
| `sha384_agg` | 1 | same | sha384_agg |
| `sha512` | 1 | same | sha512 |
| `sha512_agg` | 1 | same | sha512_agg |
| `soundex` | 1 | same | soundex |
| `split_part` | 3 | same | split_part |
| `sqlean_version` | 0 | same | sqlean_version |
| `starts_with` | 2 | same | starts_with |
| `stats_median` | 1 | equiv | median |
| `stats_p25` | 1 | family | `stats`, `stats_scalar` |
| `stats_p75` | 1 | family | `stats`, `stats_scalar` |
| `stats_p90` | 1 | family | `stats`, `stats_scalar` |
| `stats_p95` | 1 | family | `stats`, `stats_scalar` |
| `stats_p99` | 1 | family | `stats`, `stats_scalar` |
| `stats_perc` | 2 | family | `stats`, `stats_scalar` |
| `stats_stddev` | 1 | family | `stats`, `stats_scalar` |
| `stats_stddev_pop` | 1 | family | `stats`, `stats_scalar` |
| `stats_stddev_samp` | 1 | family | `stats`, `stats_scalar` |
| `stats_var` | 1 | family | `stats`, `stats_scalar` |
| `stats_var_pop` | 1 | family | `stats`, `stats_scalar` |
| `stats_var_samp` | 1 | family | `stats`, `stats_scalar` |
| `stddev` | 1 | same | stddev |
| `stddev_pop` | 1 | same | stddev_pop |
| `stddev_samp` | 1 | same | stddev_samp |
| `strpos` | 2 | same | strpos |
| `symlink` | 2 | missing |  |
| `text_bitsize` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_casefold` | 1 | equiv | casefold |
| `text_concat` | -1 | family | text functions (`docs/API.md`, text section) |
| `text_contains` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_count` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_has_prefix` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_has_suffix` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_index` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_join` | -1 | family | text functions (`docs/API.md`, text section) |
| `text_last_index` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_left` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_length` | 1 | equiv | char_count |
| `text_like` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_lower` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_lpad` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_ltrim` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_repeat` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_replace` | 3 | family | text functions (`docs/API.md`, text section) |
| `text_reverse` | 1 | equiv | reverse |
| `text_right` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_rpad` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_rtrim` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_size` | 1 | equiv | byte_len |
| `text_slice` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_split` | 3 | family | text functions (`docs/API.md`, text section) |
| `text_substring` | 2 | family | text functions (`docs/API.md`, text section) |
| `text_title` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_translate` | 3 | family | text functions (`docs/API.md`, text section) |
| `text_trim` | 1 | family | text functions (`docs/API.md`, text section) |
| `text_upper` | 1 | family | text functions (`docs/API.md`, text section) |
| `time_add` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_add_date` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_after` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_before` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_compare` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_date` | 3 | family | time functions (`docs/API.md`, time section) |
| `time_equal` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_fmt_date` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_fmt_datetime` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_fmt_iso` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_fmt_time` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_get_day` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_hour` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_isoweek` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_isoyear` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_minute` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_month` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_nano` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_second` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_weekday` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_year` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_get_yearday` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_micro` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_milli` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_nano` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_now` | 0 | family | time functions (`docs/API.md`, time section) |
| `time_parse` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_round` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_since` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_sub` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_to_micro` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_to_milli` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_to_nano` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_to_unix` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_trunc` | 2 | family | time functions (`docs/API.md`, time section) |
| `time_unix` | 1 | family | time functions (`docs/API.md`, time section) |
| `time_until` | 1 | family | time functions (`docs/API.md`, time section) |
| `to_timestamp` | 1 | same | to_timestamp |
| `translate` | 3 | same | translate |
| `translit` | 1 | same | translit |
| `undefine` | 1 | same | undefine |
| `uuid4` | 0 | same | uuid4 |
| `uuid7` | 0 | same | uuid7 |
| `uuid7_timestamp_ms` | 1 | same | uuid7_timestamp_ms |
| `uuid_blob` | 1 | same | uuid_blob |
| `uuid_str` | 1 | same | uuid_str |
| `var_pop` | 1 | same | var_pop |
| `var_samp` | 1 | same | var_samp |
| `variance` | 1 | same | variance |
| `writefile` | 2 | missing |  |
| `xxh32` | 1 | same | xxh32 |
| `xxh32_agg` | 1 | same | xxh32_agg |
| `xxh3_128` | 1 | same | xxh3_128 |
| `xxh3_128_agg` | 1 | same | xxh3_128_agg |
| `xxh3_64` | 1 | same | xxh3_64 |
| `xxh3_64_agg` | 1 | same | xxh3_64_agg |
| `xxh64` | 1 | same | xxh64 |
| `xxh64_agg` | 1 | same | xxh64_agg |

In the other direction, 108 of the 1024 names in this extension have an exact or verified sqlean counterpart; the rest cover families sqlean does not provide (see the table above).
