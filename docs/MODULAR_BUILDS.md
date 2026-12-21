# Modular builds

Every function family is a Cargo feature. A consumer can ship a tiny extension
with only the functions it needs, or the full one.

## Build the full extension

```powershell
cargo build --release
```

## Build only what you need

```powershell
# only text + math + json
cargo build --release --no-default-features --features text,math,json

# everything except the heavy regex/text module
cargo build --release --features full --no-default-features
```

`--no-default-features` is required to opt out of `full`.

## Feature list

| Feature | Functions |
|---|---|
| `text` | slugify, normalize_ws, title_case, ... soundex |
| `crypto` | sha256, sha512, blake3, hmac_sha256, hex/base64/url/html |
| `time` | now_unix, time_bucket, date_trunc, parse_time, ... |
| `math` | dec_add/sub/mul/div, dec_round, pct, clamp, gcd, lcm, is_prime, ... |
| `geo` | haversine, bearing, geohash |
| `stats` | median, percentile, stddev, variance, mode, product |
| `ids` | uuid4, uuid7, ulid, nanoid |
| `json` | json_get, json_has, json_type_of, json_pretty |
| `path` | path_ext, path_stem, path_filename, path_dir, path_join |
| `validate` | is_email, is_url, is_ip, is_hex, is_uuid, luhn |
| `color` | hex_to_rgb, rgb_to_hex, rgb_to_hsl, hsl_to_rgb, contrast_ratio, ... |
| `roman` | to_roman, from_roman, is_roman, roman_add, roman_sub |
| `semver` | semver_major/minor/patch, semver_valid, semver_compare, semver_satisfies |
| `finance` | compound_interest, future_value, present_value, npv, irr, loan_payment, ... |
| `ipnet` | ip_to_int, int_to_ip, cidr_contains, cidr_network, ip_is_private, ... |
| `diff` | common_prefix, common_suffix, diff_summary, unified_diff, ... |
| `unicode` | char_count, byte_len, codepoint, from_codepoint, display_width, ... |
| `encoding_extra` | base32/base58 encode/decode, rot13, xor_hex, xor_unhex |
| `hash_extra` | crc32, adler32, fnv1a_32, fnv1a_64, djb2, sdbm, checksum_xor |
| `english` | ordinal, pluralize, number_to_words, syllable_count, reading_time |
| `markdown_text` | md_to_text, md_headings, md_links, md_code_blocks |
| `xml_text` | xml_escape, xml_unescape, xml_tag_text, xml_attr |
| `csv_text` | csv_escape, csv_parse_line, csv_field, csv_to_json |
| `money_fmt` | money_fmt, money_parse, money_round, money_split, money_allocate |
| `stats_scalar` | list_mean, list_geomean, list_harmonic, list_quantile, zscore |
| `date_business` | is_business_day, add_business_days, easter_date, iso_week |
| `timezone` | offset_parse/format, format_in_offset, date_in_offset |
| `cron` | cron_valid, cron_fields, cron_matches, cron_next, cron_prev |
| `sql_format` | sql_compact, sql_indent, sql_strip_comments, sql_ident_quote |
| `yaml_json` | yaml_to_json, json_to_yaml, ini_parse, ini_get, ini_keys |
| `json_extra` | json_keys, json_values, json_set, json_remove, json_merge, json_flatten |
| `text_extra` | wrap_text, indent_text, dedent_text, quote_text, squish, ellipsis |
| `validate_extra` | is_isbn10/13, is_ean13, is_jwt, is_iban, credit_card_brand |
| `net_extra` | mac_normalize, url_host/port/path/query/origin, url_join |
| `math_extra` | modpow, modinv, binomial, permutations, to_base, from_base, digital_root |
| `array_extra` | list_len, list_get, list_contains, list_unique, list_sort, list_slice |
| `random_extra` | hash_rand, rand_int, rand_choice, rand_shuffle, weighted_choice, dice |
| `template` | template, template_has_var, template_vars, template_missing |
| `parse_extra` | parse_kv, parse_query, parse_cookie, parse_http_header, parse_logfmt, parse_bytes |
| `string_metrics` | entropy_bits, hamming_hex, jaccard_tokens, cosine_tokens, tf_most_common |
| `collations` | NATURAL (natural sort), UNICODE_NOCASE, NUMERIC -- use with `COLLATE` |
| `table_functions` | `split(text, sep)`, `lines(text)`, `chars(text)`, `regex_matches(pattern, text)` -- table-valued |
| `csv_vtab` | `csv_each(text)` -- CSV as a table (row_no, col_no, value), RFC4180 quoting |
| `crypto_more` | md5, sha1, sha3_256, keccak256, sha384, blake2b_256, hmac_sha1 |
| `window_functions` | running_sum, running_avg, running_min, running_max, ewma -- use with `OVER (...)` |
| `vector` | vec_dim, vec_norm, vec_normalize, vec_add/sub/scale, vec_dot, vec_cosine, vec_l2, vec_manhattan, vec_topk, vec_quantize |
| `compress` | zlib/gzip/deflate compress & decompress, compression_ratio |
| `file_io` | read_file, write_file, append_file, file_exists, file_size, file_mtime, list_dir, delete_file -- **not in `full`; opt-in only** |

## Notes

- Module-level features gate which functions are registered at load time. The
  dependency crates are compiled regardless; trimming dependencies is a possible
  follow-up.
- `sx_version()` and `sx_help()` are always present.
