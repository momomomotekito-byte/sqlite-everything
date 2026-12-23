# 品質レポート（保守性・可読性の現状）

- 対象: `sqlite-everything`（Rust 実装、`src/` + `examples/` + `test/` + `fuzz/` + `bindings/`）
- 測定日: 2026-12-23
- ツール: `rustc 1.100.1` / `clippy 0.1.100` / `rustfmt 1.11.0-stable`
- 実行: `cargo clippy --release`、`cargo fmt --check`
- 前提: 読み取り専用調査。本レポート以外は一切変更していない（git 操作もしていない）。

## サマリ

| 指標 | 値 | 評価 |
|---|---|---|
| Rust ファイル数 | 119 | — |
| 総行数 | 99,700 | 大規模 |
| clippy 警告 | **309 件** | 要改善（ビルドは成功） |
| `cargo fmt --check` 差分 | **86 ファイル / 586 ハンク** | 要改善（一括整形で解消可能） |
| `unsafe {` ブロック | 344 | 高（主に VFS / FTS5 境界） |
| `unsafe fn` | 55 | 高 |
| `unsafe impl` | 24 | 中 |
| TODO / FIXME / XXX / HACK | 7 | 低（良好） |
| `.unwrap()` | 45 | 低〜中（2 ファイルに集中） |
| `.expect(` | 78 | 中 |
| `#[allow(...)]` | 9 | 低（抑制は少なく健全） |

総評: 構造はモジュール分割されており、TODO と `#[allow]` の抑制が少ないのは良い状態。一方で **clippy 警告 309 件**と**未整形 86 ファイル**が残っており、コードベース全体の一貫性・可読性にムラがある。`unsafe` は 344 ブロックで、ほとんどが `enc_vfs.rs` / `comp_vfs.rs` と FTS5 系に集中している。

---

## 1. clippy 警告の分類

`--message-format=json` の出力から `level=warning` のみ集計。合計 **309 件**（ビルド自体はエラーなし、`EXIT=0`）。

### 種類別件数（上位）

| 件数 | 警告コード | 種別 | 概要 |
|---:|---|---|---|
| 71 | `clippy::chunks_exact_to_as_chunks` | clippy | `chunks_exact(N)` を `as_chunks` に置換可能 |
| 40 | `clippy::unnecessary_map_or` | clippy | `map_or` が必要以上に冗長 |
| 34 | `clippy::manual_is_multiple_of` | clippy | `x % n == 0` を `is_multiple_of` に |
| 20 | `clippy::manual_pattern_char_comparison` | clippy | 文字列パターンの手書き比較 |
| 15 | `clippy::byte_char_slices` | clippy | `&[b'a', b'b']` を `b"ab"` に |
| 11 | `clippy::excessive_precision` | clippy | 浮動小数リテラルの過剰桁 |
| 11 | `dead_code` | rustc | 未使用コード |
| 11 | `clippy::neg_cmp_op_on_partial_ord` | clippy | `!(a < b)` 等の否定比較 |
| 9 | `clippy::manual_div_ceil` | clippy | 手書き切り上げ除算 |
| 8 | `clippy::question_mark` | clippy | `?` に置換可能 |
| 8 | `clippy::manual_unwrap_or` | clippy | match を `unwrap_or` 系に |
| 6 | `clippy::manual_range_contains` | clippy | 範囲判定の手書き |
| 5 | `clippy::explicit_auto_deref` | clippy | 不要な明示デリファレンス |
| 5 | `clippy::map_or_identity` | clippy | `map_or` の同値変換 |
| 5 | `clippy::manual_checked_ops` | clippy | 手書きのオーバーフロー検査 |
| 5 | `clippy::collapsible_match` | clippy | ネスト match の統合 |

上記以外は 1〜4 件の頻度。内訳: `needless_question_mark`(4), `needless_range_loop`(4), `manual_clamp`(3), `map_flatten`(2), `redundant_guards`(2), `needless_late_init`(2), `manual_contains`(2), `too_many_arguments`(2), `type_complexity`(2), `while_let_loop`(2), `derivable_impls`(2), ほか 1 件ずつ（`unnecessary_lazy_evaluations`, `while_let_on_iterator`, `wrong_self_convention`, `single_match`, `assign_op_pattern`, `manual_strip`, `missing_const_for_thread_local`, `manual_unwrap_or_default`, `manual_saturating_arithmetic`, `manual_repeat_n`, `manual_c_str_literals`, `len_zero`, `large_enum_variant`, `large_const_arrays`, `implicit_saturating_sub`, `collapsible_str_replace`, `missing_safety_doc`, `unused_assignments`）。

**特徴:** 大半は「より新しい標準 API があって書き換え可能」という機械的な指摘（`chunks_exact_to_as_chunks` 71 + `unnecessary_map_or` 40 + `manual_is_multiple_of` 34 = 145 件、全体の 47%）。ロジックの誤りではなく可読性・イディオム統一の問題。`neg_cmp_op_on_partial_ord`(11) と `manual_checked_ops`(5) は NaN / オーバーフロー時の挙動に注意が必要なため、機械的な自動修正は避けるべき。

### ファイル別件数（上位 10）

| 件数 | ファイル |
|---:|---|
| 13 | `src/modules/sqlean_hash.rs` |
| 13 | `src/modules/crypto_more.rs` |
| 12 | `src/modules/validate_more.rs` |
| 12 | `src/modules/csv_text.rs` |
| 11 | `src/modules/base_extra.rs` |
| 11 | `src/modules/crypto.rs` |
| 10 | `src/modules/regex_extra.rs` |
| 10 | `src/modules/sqlean_misc.rs` |
| 10 | `src/modules/vector_deep.rs` |
| 10 | `src/modules/stat_rank.rs` |
| 10 | `src/modules/stats.rs` |

（10 件で同率のため 11 ファイルを表示。警告は特定モジュールに偏らず、全体に広く分散している。）

---

## 2. `cargo fmt --check` の差分

- **差分のあるファイル: 86**（Rust ソース 119 ファイル中 72%）
- 差分ハンク数: 586

### ハンク数上位（ファイル別）

| ハンク | ファイル |
|---:|---|
| 27 | `src/modules/timef.rs` |
| 26 | `src/modules/cron.rs` |
| 20 | `src/modules/crypto.rs` |
| 19 | `src/modules/date_business.rs` |
| 16 | `src/modules/time_extra.rs` |
| 15 | `src/modules/hnsw_index.rs` |
| 15 | `src/modules/mod.rs` |
| 15 | `src/modules/english.rs` |
| 15 | `src/modules/csv_text.rs` |
| 15 | `src/modules/ann_index.rs` |

`cargo fmt` 一発で全差分が機械的に解消できる。スタイルの揺れはレビュー時に本質でない差分を増やし、可読性を下げる最大の要因。

---

## 3. 構造メトリクス

### 3-1. モジュール行数上位 10

| 行数 | ファイル |
|---:|---|
| 2,721 | `src/modules/enc_vfs.rs` |
| 2,667 | `src/modules/hnsw_index.rs` |
| 2,274 | `src/modules/stat_rank.rs` |
| 2,190 | `src/modules/text.rs` |
| 2,159 | `src/modules/xlsx_read.rs` |
| 2,116 | `src/modules/xlsx_write.rs` |
| 2,044 | `src/modules/yaml_json.rs` |
| 1,952 | `src/modules/stats.rs` |
| 1,944 | `src/modules/sqlean_misc.rs` |
| 1,924 | `src/modules/batch_api.rs` |

平均 約 838 行/ファイル。上位 10 ファイルが全体の約 24% を占める。2,000 行超のファイルが 10 個あり、1 ファイル 1 責務としては大きい。

### 3-2. ファイル別 unsafe ブロック数

合計: `unsafe {` **344**、`unsafe fn` **55**、`unsafe impl` **24**。

| `unsafe {` | `unsafe fn` | ファイル |
|---:|---:|---|
| 113 |  | `src/modules/enc_vfs.rs` |
| 67 |  | `src/modules/comp_vfs.rs` |
| 21 |  | `src/modules/crypto.rs` |
| 19 |  | `src/modules/vector.rs` |
| 17 |  | `src/modules/enc_crypto.rs` |
| 15 |  | `src/modules/fts5_tokenizer.rs` |
| 15 |  | `src/modules/fts5_trigram.rs` |
| 10 |  | `src/modules/fts5_nfkc.rs` |
| 10 |  | `src/modules/text.rs` |
| 8 |  | `src/modules/define_macros.rs` |

`enc_vfs.rs` + `comp_vfs.rs` で unsafe ブロック全体の **52%**（180 / 344）を占める。SQLite VFS コールバックのような C ABI 境界であり本質的に unsafe が必要だが、境界が 2 ファイルに集中しているため監査範囲は比較的狭い。

### 3-3. TODO / FIXME / unwrap / expect

- **TODO 系 合計 7 件:** `jsonf.rs`(2), `batch_api.rs`(1), `json5.rs`(1), `roman.rs`(1), `terminal.rs`(1), `yaml_json.rs`(1)
- **`.unwrap()` 合計 45 件:** `enc_crypto.rs`(19), `geo.rs`(16) に集中（他は `sqlean_time.rs`(4), `cron.rs`(3), `sqlean_misc.rs`(2), `bson_codec.rs`(1)）
- **`.expect(` 合計 78 件:** 上位は `enc_vfs.rs`(16), `jsonf.rs`(9), `enc_crypto.rs`(7), `english.rs`(6), `xlsx_write.rs`(6)

`unwrap()` は 45 件中 35 件（78%）が 2 ファイルに集中している。特に `geo.rs` と `enc_crypto.rs` は入力由来の panic リスクとして優先確認したい。

---

## 4. 所見

1. **整形の不統一が最も広い問題。** 86/119 ファイル（72%）が `rustfmt` 未適用。機能には影響しないが、diff ノイズ・レビュー負荷・マージ競合の原因になる。
2. **clippy 警告は「新旧イディオムの混在」。** 309 件のうち約半分が、より新しい標準 API への置換提案。コードの質のばらつきを示しており、`cargo clippy --fix` で大部分が自動解消可能。
3. **`dead_code` 11 件**は保守性の観点から要確認（本当に不要か、機能フラグ依存で条件付きコンパイルすべきか）。
4. **`unsafe` は VFS と FTS5 に集中。** 総量は多いが分布は偏っており、`enc_vfs.rs`（113 ブロック）は重点監査対象。
5. **巨大ファイルの存在。** 2,000 行超が 10 ファイル。テストを含むとはいえ 1 ファイルの責務分担・分割余地を検討する価値がある。
6. **`unwrap()`/`expect()` の集中。** `geo.rs`・`enc_crypto.rs`・`enc_vfs.rs` は panic 経路として優先的に精査すべき。
7. **良い点:** TODO が 7 件と少なく、`#[allow]` 抑制も 9 件のみ。警告を隠すのではなく正直に残している状態で、改善の余地が可視化されている。

---

## 5. 優先順位付き改善案

| 優先度 | 施策 | 理由 / 期待効果 | コマンド例 |
|---|---|---|---|
| **P0** | `cargo fmt` を一括適用し、CI に `cargo fmt --check` を追加 | 86 ファイルの差分を即解消。今後のスタイル揺れを防止 | `cargo fmt` |
| **P1** | `cargo clippy --fix` を試行し、残りを手修正 | 309 件の大半（新 API 置換系）を自動解消。ただし P3 の危険警告は除外 | `cargo clippy --fix --allow-dirty` |
| **P2** | `CI` に `cargo clippy -- -D warnings` を段階導入（まず警告数を上限固定） | 新規警告の増加を止め、後退を防ぐ | `cargo clippy -- -D warnings` |
| **P3** | `neg_cmp_op_on_partial_ord`(11)・`manual_checked_ops`(5)・`implicit_saturating_sub`(1) は手動で意味を確認してから修正 | NaN 比較・オーバーフロー時の挙動が変わり得る | 該当箇所を個別レビュー |
| **P4** | `dead_code` 11 件を精査（削除 or `cfg` 化） | 未使用コードの整理 | `cargo clippy 2>&1 | Select-String dead_code` |
| **P5** | `enc_vfs.rs` の unsafe 113 ブロックを監査し、各ブロックに安全条件コメント / `// SAFETY:` を付与 | 最大の unsafe 集中箇所。安全性の根拠を明文化 | 手動レビュー |
| **P5** | `geo.rs`・`enc_crypto.rs` の `unwrap()`（計 35 件）を `?` / `unwrap_or` / 明示エラーに置換 | panic リスク低減 | 手動置換 |
| **P6** | 2,000 行超ファイル（`enc_vfs`, `hnsw_index`, `stat_rank`, `text`, `xlsx_*`, `yaml_json`, `stats`, `sqlean_misc`, `batch_api`）をサブモジュール分割検討 | 見通し・並行開発・レビュー容易性の向上 | 設計検討 |
| **P7** | `#![deny(unsafe_op_in_unsafe_fn)]` 等の安全 lint を Cargo.toml / lib.rs に段階導入 | unsafe 境界の規律を機械的に担保 | `lib.rs` の `lints` 設定 |

### 補足
- clippy 警告はすべて release プロファイル、デフォルト lint セットでの計測。名目 309 件のうち rustc 由来は `dead_code`(11) と `unused_assignments`(1) の 12 件で、残り 297 件が clippy。
- 整形と clippy の自動修正は差分が大きいため、**機能変更と混ぜず**、単独コミットで行うのを推奨。
