# モジュール追加ガイド

この文書は `sqlite-everything` に新しい関数ファミリ（モジュール）を追加する開発者向けの手順と規約をまとめたものです。対象はスカラー関数・集計関数・ウィンドウ関数・照合順序（collation）・仮想テーブル（vtab）です。

実装の正は常にソースコードです。この文書の例は 2026-12 時点の `src/` を読んで書いています。

---

## 1. 全体像

モジュールは次の 4 か所に登録されます。

| 場所 | 役割 |
|---|---|
| `src/modules/<name>.rs` | 実装本体。`pub fn register(db: &Connection) -> rusqlite::Result<()>` を公開する |
| `src/modules/mod.rs` | `#[cfg(feature = "...")] pub mod <name>;` でモジュールを宣言する |
| `Cargo.toml` | `[features]` に機能名を定義し、`full` に含めるかを決める |
| `src/lib.rs` の `init()` | `#[cfg(feature = "...")] modules::<name>::register(&db)?;` で実際に登録する |

`register` は接続を受け取り、その接続に SQL から見える関数・集計・照合順序・仮想テーブルを登録します。`lib.rs` の `init()` は有効な全モジュールの `register` を順に呼び、最後に `Ok(false)` を返します。`sx_version()` と `sx_help()` は機能に関係なく常に登録されます。

---

## 2. 新モジュール追加手順

### 2.1 ファイルを作る

`src/modules/<name>.rs` を作り、先頭にモジュールドキュメント（`//!`）を書きます。何をするモジュールか、NULL や範囲外をどう扱うか、既存の SQLite 関数と意味が違う点を明記します。

### 2.2 `Cargo.toml` に feature を足す

`[features]` に機能名を宣言します。既定ビルド（`full`）に含めるなら `full = [ ... ]` の配列にも追加します。

```toml
full = [
  # ...
  "my_module",
]

my_module = []
```

他クレートや別 feature に依存する場合はここに書きます。

```toml
http_client = ["ureq"]
hash_agg = ["crypto", "crypto_more"]
```

### 2.3 `src/modules/mod.rs` に宣言する

`#[cfg(feature = "...")]` を必ず付け、アルファベット順に近い位置へ追加します。

```rust
#[cfg(feature = "my_module")]
pub mod my_module;
```

### 2.4 `src/lib.rs` の `init()` に登録を足す

```rust
#[cfg(feature = "my_module")]
modules::my_module::register(&db)?;
```

`register` の戻り値は `?` で伝播させます。モジュールを足したら、既定ビルドとスリムビルドの両方でコンパイルできることを確認します。

```powershell
cargo build --release
cargo build --release --no-default-features --features text,math,json
```

---

## 3. `register(&Connection)` の実例

共通の引数ヘルパは `src/util.rs` にあります。`flags()` は `SQLITE_UTF8 | SQLITE_DETERMINISTIC` を返します。

- `s(ctx, i)` / `int(ctx, i)` / `num(ctx, i)`: 必須引数。NULL や型違いはエラー。
- `opt_s(ctx, i)`: NULL を許す TEXT 引数。
- `err(msg)`: ユーザー関数エラーを作る。

### 3.1 スカラー関数（`src/modules/roman.rs`）

```rust
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("to_roman", 1, flags(), |ctx| {
        Ok(real_to_roman_value(num(ctx, 0)?).and_then(to_roman))
    })?;
    db.create_scalar_function("from_roman", 1, flags(), |ctx| {
        Ok(from_roman(&s(ctx, 0)?))
    })?;
    Ok(())
}
```

- 第 2 引数は引数の個数（`-1` で可変長）。
- 戻り値は `rusqlite::types::ToSqlOutput` に変換できる型。`Option<T>` を返すと `None` が SQL の NULL になる。
- 意味上の「変換できない値」は `Option::None`（NULL）で返す。引数が NULL や型違いの場合は `util::s` / `util::num` がエラーを返す。

### 3.2 集計関数（`src/modules/sqlean_stats.rs` / `src/modules/stats.rs`）

```rust
pub fn register(db: &Connection) -> Result<()> {
    db.create_aggregate_function("stddev_samp", 1, flags(), VarAgg::<{ VarKind::StdDevSamp as u8 }>)?;
    Ok(())
}
```

状態型 `Acc` と出力型 `Out` に対して `Aggregate<Acc, Out>` を実装します。

```rust
impl Aggregate<Acc, Option<f64>> for MyAgg {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Acc> { Ok(Acc::default()) }
    fn step(&self, ctx: &mut Context<'_>, acc: &mut Acc) -> Result<()> { /* 1 行分を畳み込む */ Ok(()) }
    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Acc>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.result()))
    }
}
```

- NULL と NaN は数値集計では無視し、空グループは NULL を返すのが本リポジトリの共通規約です（`stats.rs` 冒頭のドキュメント参照）。
- 非有限になった結果は NaN/inf を漏らさず NULL に落とします。

### 3.3 ウィンドウ関数（`src/modules/window_functions.rs`）

```rust
pub fn register(db: &Connection) -> Result<()> {
    db.create_window_function("running_sum", 1, flags(), RunningSum)?;
    Ok(())
}
```

`create_window_function` に渡す型は `Aggregate` と `WindowAggregate` の両方を実装します。

```rust
impl WindowAggregate<Acc, Option<f64>> for MyWindowAgg {
    fn value(&self, acc: Option<&mut Acc>) -> Result<Option<f64>> { /* 現在のフレーム値 */ }
    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Acc) -> Result<()> { /* フレームから外れる行を引く */ }
}
```

`inverse` を実装するとスライディングフレームが O(1)/行になります。`EXCLUDE` 句付きのフレームでは `xInverse` が呼ばれず再計算になる点は `window_functions.rs` に記載されています。

### 3.4 照合順序（`src/modules/collations.rs`）

```rust
pub fn register(db: &Connection) -> Result<()> {
    db.create_collation("NATURAL", natural_cmp)?;
    db.create_collation("NUMERIC", numeric_cmp)?;
    Ok(())
}
```

比較関数は `Fn(&str, &str) -> std::cmp::Ordering` です。SQL からは `ORDER BY name COLLATE NATURAL` のように使います。

### 3.5 仮想テーブル（`src/modules/vector_vtab.rs`）

```rust
const MODULE_NAME: &CStr = c"vec_index";

pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<VecIndexTab> = Module::update_module();
    db.create_module(MODULE_NAME, &MODULE, None)
}
```

`Module::update_module()` は書き込み可能なテーブル用です。読み取り専用のモジュールには対応するコンストラクタを使い、テーブル関数のようにモードを渡す場合は第 3 引数（補助データ）に `Some(mode)` を渡します（`table_functions.rs` 参照）。

---

## 4. 仮想テーブルの追加

仮想テーブルはもっとも壊れやすいので、既存の `vector_vtab.rs` と `column_store.rs` を雛形にするのが早道です。

### 4.1 `repr(C)` と base を先頭に

SQLite は構造体の先頭が `sqlite3_vtab` / `sqlite3_vtab_cursor` であることを前提にポインタを渡してきます。

```rust
#[repr(C)]
struct VecIndexTab {
    base: ffi::sqlite3_vtab, // 必ず先頭
    db: *mut ffi::sqlite3,
    database: String,
    table: String,
    // ...
}

#[repr(C)]
struct VecIndexCursor {
    base: ffi::sqlite3_vtab_cursor, // 必ず先頭
    rows: Vec<(i64, Option<Vec<u8>>)>,
    position: usize,
    // ...
}
```

- `base` は `ffi::sqlite3_vtab::default()` / `ffi::sqlite3_vtab_cursor::default()` で初期化する。
- 接続ポインタは `VTabConnection::handle()` から取る。`Connection::from_handle` はハンドルを閉じないので、借用中は元の接続の寿命を超えないこと。
- 生ポインタを持つ型をスレッド間で渡す必要があるときだけ `unsafe impl Send` を書く。必ず理由をコメントする。

### 4.2 `VTab` / `VTabCursor` / `CreateVTab` / `UpdateVTab`

- `unsafe impl VTab for X`: `connect`（既存テーブルへの接続）と `best_index`、`open`。
- `unsafe impl VTabCursor for X`: `filter`、`next`、`eof`、`column`、`rowid`。
- `impl CreateVTab for X`: `create`（`CREATE VIRTUAL TABLE` 時）と `destroy`（テーブル削除時）。非 eponymous にするなら `const KIND: VTabKind = VTabKind::Default;`。
- `impl UpdateVTab for X`: `insert` / `update` / `delete`。argv の並びは `[0] old rowid, [1] new rowid, [2..] 各列`。

### 4.3 シャドウテーブルの命名

実データは仮想テーブルの名前を接頭辞にした通常のテーブル（シャドウテーブル）へ保存します。

- `vector_vtab`: `<table>_data(vec_id INTEGER PRIMARY KEY, embedding BLOB)`
- `column_store`: `<table>_meta(rowid INTEGER PRIMARY KEY, ncols INTEGER)` と `<table>_c<index>(rowid INTEGER PRIMARY KEY, v BLOB)`

規約:

- シャドウ名は必ず仮想テーブル名を接頭辞にする（同一データベースに複数インスタンスを共存させるため）。
- スキーマ名（`main` / `temp` / 添付 DB）を含めて完全修飾し、識別子は `"` を二重化して引用する（`quote_ident`）。
- 旧バージョンの固定名シャドウテーブルがある場合は移行処理を入れる。`xConnect` 中は SQLite がスキーマ変更を拒否することがあるので、改名失敗時は旧名をそのまま使うフォールバックを持つ。
- `xDestroy` でシャドウテーブルを確実に削除する。

### 4.4 点検索プラン（`best_index`）

`best_index` は `idxNum` でプランを伝え、消費した制約に `argv_index` を割り当て、SQLite 側の再チェックを止めるときは `omit` を立てます。

`vector_vtab` の例:

```rust
const PLAN_FULL_SCAN: c_int = 0; // 制約なしの全走査
const PLAN_SEEK: c_int = 1;      // vec_id / rowid の等値検索
const PLAN_LIMIT: c_int = 2;     // LIMIT を消費する全走査
```

- `vec_id = ?`（または `rowid = ?`）の等値制約があれば `PLAN_SEEK`。`set_argv_index(1)`、`set_omit(true)`、`set_estimated_cost(1.0)`、`set_estimated_rows(1)`。
- `LIMIT` 制約だけなら `PLAN_LIMIT`。LIMIT を消費すると最初のチャンクを必要な分だけ読める。
- それ以外は `PLAN_FULL_SCAN` に現実的な推定コストを入れる。

`filter` 側では `idx_num` で分岐します。点検索は `WHERE key = ?1` を 1 行だけ引きます。全走査は 1 ステートメントで `ORDER BY key LIMIT` を使い、必要ならチャンク（`SCAN_CHUNK = 256`）に分けて、走査中に `xUpdate` が同じシャドウテーブルへ書き込んでも文が開きっぱなしにならないようにします。

数値の id はアプリケーションによっては REAL（例: Node の `better-sqlite3`）でバインドされるため、`util::int_like` / `int_like_ref` で整数として受けます。

---

## 5. テストの追加

### 5.1 `test/test_modules.py`

小さな統合チェックはここに足します。`check(sql, expected)` が 1 ケースを記録し、最後に `passed` / `failed` を表示して失敗時に終了コード 1 を返します。

```python
# my_module
check("select my_fn('abc')", "abc")
check("select my_fn(NULL) is null", 1)
```

vtab は `con.execute("create virtual table ... using ...")` で作り、INSERT / SELECT / UPDATE / DELETE / ON CONFLICT / 点検索 / LIMIT まで確認します（`hnsw_index` と `vec_index` の節が参考になります）。

### 5.2 ドメイン別テスト

関数ファミリごとの `test/test_<domain>.py`（例: `test_text.py`、`test_stats.py`）も追加します。こちらの規約:

- 先頭の docstring に使い方と終了コードの意味を書く。
- 期待値は Python 側の独立実装（`re`、`unicodedata` など）で計算し、拡張の出力をコピーしない。
- 各アサーションの前に `pragma_function_list` を見て、関数が無いスリムビルドでは「スキップ」として数える。
- 最後の行は `passed: N, skipped: M, failed: K`。

### 5.3 `test/run_all.ps1`

新しいスイートは `$Suites` 配列に追加します。

```powershell
.\test\run_all.ps1 -Dll C:\path\to\sqlite_everything.dll
```

ファイルが無いスイートは `[skip]` になり、どれか 1 つでも失敗するとスクリプトは非ゼロで終わります。

### 5.4 ファジング

- 既存の Python ファザ: `python test\fuzz_modules.py $Dll 20000`（テキストパーサと zip/xlsx/cbor/msgpack などのバイナリ）、`python test\fuzz_numeric.py $Dll 8000`（数値・日付・統計の極値）。`FUZZ_SEED` で再現できます。
- Rust の cargo-fuzz ハーネスは `fuzz/` にあります（`cargo +nightly fuzz run fuzz_sql`）。ただし `mod modules` は非公開なので、クレート外からモジュール内部へカバレッジは届きません。深くファズするなら、クレート側に純粋関数の公開ラッパ（例: `pub mod api`）を足してから `fuzz_targets/fuzz_sql.rs` を差し替えます。

### 5.5 ドキュメント生成

DLL をビルドしたうえで、リポジトリルートから実行します。

```powershell
python tools\gen_functions_doc.py <DLL>   # docs/FUNCTIONS.md を登録関数から生成
python tools\gen_reference.py <DLL>       # docs/REFERENCE.md を生成（説明が無いと非ゼロ終了）
python tools\check_docs.py <DLL>          # 全登録関数が FUNCTIONS.md に載っているか検査
```

`gen_reference.py` は `docs/reference/*.json` のフラグメント（`{"fn_name": {"desc": "...", "example": "..."}}`）をマージし、例が無ければテストやドキュメント中の SQL から拾います。新しい関数には説明フラグメントを追加してください。`check_docs.py` はバッククォートされた識別子だけをドキュメント項目として数えます。

> 注: `cargo test` は loadable extension では FFI 境界で落ちます。Rust のユニットテストは `cargo build --release --tests` で型チェックし、実行検証は上記の Python スイートで行います。

---

## 6. 既定オフにする基準

次に該当する機能は `full` に入れず、明示的に有効化する opt-in feature にします。

- **ファイル I/O**: ファイルの読み書き・削除・ディレクトリ走査（例: `file_io`。`full` には含まれない）。
- **ネットワーク**: 外向き HTTP など（例: `http_client = ["ureq"]`。`full` には含まれない）。
- **暗号化・鍵素材**: 暗号化 VFS や暗号プリミティブ（例: `encryption`。機能としては存在するが、利用側が明示的に選ぶ）。
- **環境依存・非決定的なもの**: 時刻、乱数、ホストのファイルシステムやネットワークに結果が左右されるもの。
- **プラットフォーム固有**: WASM で使えない機能（ファイルシステム前提の vtab など）。

反対に、純粋で決定的な文字列・数値・JSON・統計処理は既定で `full` に入れます。

---

## 7. 命名規約

- SQL 関数名は `snake_case`。ファミリの接頭辞を揃える（`json_`、`vec_`、`html_`、`xlsx_` など）。
- 接頭辞の衝突は `python tools/check_names.py <DLL>` で確認する。
- Rust の型名は `CamelCase`、定数は `UPPER_SNAKE_CASE`、モジュールファイルは `snake_case.rs`。
- feature 名とファイル名は通常一致させますが、既存の例外があります（feature `json` → `jsonf.rs`、`time` → `timef.rs`、`math` → `mathf.rs`、`path` → `pathf.rs`、`file_io` → `fileio.rs` + `fileio_deep.rs`、`xlsx` → `xlsx_read.rs` + `xlsx_write.rs`）。例外を作る場合は `mod.rs` と `lib.rs` の対応を明示する。
- 仮想テーブルのモジュール名は `CStr` 定数（`const MODULE_NAME: &CStr = c"..."`）にまとめる。

---

## 8. エラー規約（NULL とエラーの使い分け）

| 状況 | 返すもの |
|---|---|
| 意味的に変換・計算できない値（範囲外、パース不能な文字列など） | `NULL`（`Option::None`） |
| 引数が NULL である、または期待する SQL 型でない（必須引数） | エラー（`util::s` / `int` / `num` 経由） |
| 集計での NULL / NaN 入力 | 無視（空グループは NULL） |
| 結果が NaN / 非有限 | NULL に落とす |
| 仮想テーブルの不正な引数・更新 | `Error::ModuleError("vtab名: ...")` |
| 主キー重複などの制約違反 | `Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_CONSTRAINT), ...)` |
| どのような入力でも | panic しない（`unwrap` を安易に使わない） |

エラーメッセージは仮想テーブル名など対象を接頭辞にして、何が悪いかを具体的に書きます。

---

## 9. unsafe の書き方

- FFI ポインタの操作だけに限定し、`unsafe { ... }` の範囲は最小にする。
- すべての `unsafe` ブロックに `// SAFETY:` コメントを付け、ポインタの有効性・寿命・所有権・スレッド安全性のうち何を根拠に安全と言えるかを書く。
- `#[repr(C)]` の型では `base` を必ず先頭に置く。
- `Connection::from_handle` のようにハンドルを借用するだけの API では、ドロップ時に元の接続を閉じないことをコメントで明示する。
- `unsafe impl Send` は生ポインタをスレッド境界に渡す必要があるときだけ。理由をコメントする。
- シャドウテーブルへの文は、`xUpdate` の実行中に開いたままにしない（カーソルは行をメモリへコピーする）。

---

## 10. チェックリスト

新しいモジュールを追加したら、次をすべて確認します。

- [ ] `src/modules/<name>.rs` に `pub fn register(db: &Connection) -> rusqlite::Result<()>` がある
- [ ] モジュールドキュメント（`//!`）に意味・NULL・エラーの扱いを書いた
- [ ] `Cargo.toml` に feature を追加し、`full` に入れるか決めた（I/O・ネットワーク・暗号化は入れない）
- [ ] `src/modules/mod.rs` に `#[cfg(feature = "...")] pub mod ...;` を追加した
- [ ] `src/lib.rs` の `init()` に `#[cfg(feature = "...")] modules::...::register(&db)?;` を追加した
- [ ] `cargo build --release` が通る
- [ ] `cargo build --release --no-default-features --features text,math,json` が通る
- [ ] `cargo build --release --tests` でユニットテストが型チェックできる
- [ ] `test/test_modules.py` に代表ケースを追加した（NULL・境界値・エラーケースを含む）
- [ ] ドメイン別の `test/test_<domain>.py` を追加または更新した（`pragma_function_list` でスキップ可能にする）
- [ ] `test/run_all.ps1` の `$Suites` にスイートを追加した
- [ ] 極値入力で panic しない（`fuzz_modules.py` / `fuzz_numeric.py` を回した）
- [ ] 仮想テーブルなら: `repr(C)` の base、シャドウ命名、`xDestroy`、`best_index` の点検索と LIMIT、`xUpdate` の ON CONFLICT を確認した
- [ ] `python tools/check_names.py <DLL>` で名前衝突が無い
- [ ] `python tools/gen_functions_doc.py <DLL>` と `python tools/gen_reference.py <DLL>` を実行した
- [ ] `python tools/check_docs.py <DLL>` が通る（非ゼロなら未記載の関数を `docs/FUNCTIONS.md` に追記）
- [ ] `docs/MODULAR_BUILDS.md` の feature 表を更新した
- [ ] 差分を読み直し、既存モジュールの意味を変えていない
