# fuzz

`sqlite-everything` の [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
（libFuzzer）ハーネス。

## ターゲット

| ターゲット | 内容 |
|---|---|
| `fuzz_sql` | 入力バイト列を文字列として解釈し、panic しない文字列処理を実行する |

## 前提

- Rust **nightly**（`rustup toolchain install nightly`）
- `cargo-fuzz`（`cargo install cargo-fuzz`）
- C++11 コンパイラ（MSVC / clang など）

### Windows の場合

libFuzzer の公式サポートは Unix 系（Linux / macOS）が中心だが、
cargo-fuzz 0.13 以降は MSVC AddressSanitizer による Windows の基本サポートがある。
MSVC ツールチェーンと nightly を揃えたうえで実行する。
MSVC 環境で必要なら `--no-include-main-msvc` を付ける。
問題が出る場合は WSL / Linux 上での実行を推奨する。

## 実行方法

リポジトリのルートで実行する（cargo-fuzz が `fuzz/` を自動で見つける）:

```sh
cargo +nightly fuzz run fuzz_sql
```

時間を区切る場合（libFuzzer の引数は `--` のあとに渡す）:

```sh
cargo +nightly fuzz run fuzz_sql -- -max_total_time=60
```

並列実行:

```sh
cargo +nightly fuzz run fuzz_sql -- -jobs=4 -workers=4
```

## seed corpus の作り方

corpus は `fuzz/corpus/fuzz_sql/` に置く（初回実行時に自動作成・追記される）。
シードは「先頭 1 文字 = モード（0〜3 に丸められる）、残り = 本体」として解釈される。

PowerShell:

```powershell
New-Item -ItemType Directory -Force fuzz/corpus/fuzz_sql | Out-Null
Set-Content -NoNewline fuzz/corpus/fuzz_sql/seed_sql.txt   "0 select * from t where name = 'x';"
Set-Content -NoNewline fuzz/corpus/fuzz_sql/seed_utf8.txt  "1 Hello, World! ÄÖÜßİı"
Set-Content -NoNewline fuzz/corpus/fuzz_sql/seed_ja.txt    "2 日本語のテキスト"
Set-Content -NoNewline fuzz/corpus/fuzz_sql/seed_quote.txt "3 O'Reilly 100% _under_ \back"
```

sh:

```sh
mkdir -p fuzz/corpus/fuzz_sql
printf '%s' "0 select * from t where name = 'x';" > fuzz/corpus/fuzz_sql/seed_sql.txt
printf '%s' "1 Hello, World! ÄÖÜßİı"                > fuzz/corpus/fuzz_sql/seed_utf8.txt
printf '%s' "2 日本語のテキスト"                     > fuzz/corpus/fuzz_sql/seed_ja.txt
printf '%s' "3 O'Reilly 100% _under_ \back"         > fuzz/corpus/fuzz_sql/seed_quote.txt
```

手元にある入力ファイルを単発で流してもよい（ディレクトリを渡すと corpus として扱われる）:

```sh
cargo +nightly fuzz run fuzz_sql fuzz/corpus/fuzz_sql/some_input
```

corpus の最小化:

```sh
cargo +nightly fuzz cmin fuzz_sql
```

## 制限

このクレートは **loadable extension（cdylib）** であり、crate ルートから
見える公開 API は次の 2 つだけ:

- `VERSION` 定数
- `sqlite3_extension_init`（SQLite の `sqlite3_api_routines` を要求する
  unsafe エントリポイント）

`src/modules` 以下の関数は `pub` だが、`mod modules` 自体が private なので
crate の外からは名前解決できない。そのため:

- このハーネスは **SQL の実行や拡張のロードを行わない**。
- 対象は文字列の解釈と、panic しない範囲の標準文字列操作のみ。
- 各モジュール（関数・集計・仮想テーブル等）の内部にはカバレッジが届かない。
- 深い fuzz が必要なら、クレート側に pub な純粋関数のラッパー
  （例: `pub mod api`）を追加したうえで `fuzz_sql.rs` を差し替えること。

## クラッシュを見つけたら

```sh
# 再現
cargo +nightly fuzz run fuzz_sql fuzz/artifacts/fuzz_sql/<artifact>

# 最小化
cargo +nightly fuzz tmin fuzz_sql fuzz/artifacts/fuzz_sql/<artifact>
```

`fuzz/artifacts/fuzz_sql/` にクラッシュ入力が保存される。
`target/`, `corpus/`, `artifacts/`, `coverage/` はリポジトリにコミットしない
（`.gitignore` への追記を推奨）。
