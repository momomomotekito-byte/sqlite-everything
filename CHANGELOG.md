# Changelog

## v0.1.0 (2026-12-21)

First tagged release.

- One loadable SQLite extension with **926 functions and aggregates**, 97 modules
  behind Cargo features.
- Text and Unicode functions with Japanese support (case folding, widths,
  normalization, kana handling), JSON/JSON5/YAML/TOML/XML, crypto and hashing,
  time zones and cron, statistics and sketches, geo, math and big integers,
  diff/patch, templates, SQL formatting and parsing.
- Virtual tables: `hnsw_index` (HNSW vector search), `vec_index`, `col_store`,
  `csv_each`, `csv_file`.
- Collations `NATURAL`, `UNICODE_NOCASE`, `NUMERIC`.
- FTS5 tokenizers `cjk_bigram`, `trigram`, `unicode_nfkc`.
- CBOR and MessagePack conversion (`json_to_cbor`, `cbor_to_json`,
  `json_to_msgpack`, `msgpack_to_json`).
- Batch API that runs one function over many values in one call.
- WASM support: `wasm32-unknown-unknown` module and a WASI host example.
- Complete per-function reference in `docs/REFERENCE.md` and an expanded
  `README.md` guide; documentation examples are executed by
  `test/verify_doc_examples.py`.
