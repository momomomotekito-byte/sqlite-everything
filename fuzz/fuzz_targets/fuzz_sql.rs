#![no_main]

//! fuzz_sql: sqlite-everything 用の cargo-fuzz ターゲット。
//!
//! ## なぜ SQL を実行しないのか
//!
//! 本来このターゲットは「入力から SQL 文字列を組み立て、ロードした拡張に対して
//! 実行する」ことを狙う名前だが、このクレートは loadable extension (cdylib) で、
//! crate ルートから見える公開 API は次の 2 つだけ:
//!
//! - `VERSION` 定数
//! - `sqlite3_extension_init`（SQLite ランタイムの `sqlite3_api_routines` を
//!   要求する unsafe なエントリポイント。fuzz プロセス単体では安全に呼べない）
//!
//! `src/modules` 以下の関数は `pub` だが、`mod modules` 自体が private なため
//! crate の外からは名前解決できない。
//!
//! したがってここでは拡張のロードや SQL の実行は行わず、入力バイト列から
//! 文字列を作って「panic しないことを確認する範囲」の文字列処理だけを fuzz する。
//! クレート側に pub な純粋関数のラッパーが追加されたら、このターゲットを
//! そこへ差し替えるのが望ましい。

use libfuzzer_sys::fuzz_target;
use sqlite_everything::VERSION;
use std::hint::black_box;

fuzz_target!(|data: &[u8]| {
    // 1. 入力バイト列 -> 文字列。
    //    不正な UTF-8 でも panic しないよう lossy 変換で &str にする。
    let raw = String::from_utf8_lossy(data);
    let s: &str = raw.as_ref();

    // 2. 先頭の 1 文字をモード選択に使い、残りを本体にする。
    //    `chars.as_str()` は char 境界を保つので、バイト位置で切るより安全。
    let mut chars = s.chars();
    let mode = chars.next().map(|c| c as u32 % 4).unwrap_or(0);
    let body = chars.as_str();

    // 3. モード別の文字列処理。すべて panic しない標準ライブラリ操作のみ。
    match mode {
        // 空白区切り・行分割
        0 => {
            black_box(body.split_whitespace().count());
            black_box(body.lines().count());
        }
        // 大小文字変換（Unicode の特殊ケースを通す）
        1 => {
            black_box(body.to_lowercase());
            black_box(body.to_uppercase());
        }
        // すべての char 境界でのスライス（境界処理の確認）
        2 => {
            for (i, _) in body.char_indices() {
                black_box(&body[i..]);
            }
        }
        // SQL 文字列リテラルのクォート（sqlite の quote() と同じ規則）と
        // LIKE パターンのエスケープ。これは crate の関数ではなく、
        // このハーネス内の参照実装。
        _ => {
            black_box(format!("'{}'", body.replace('\'', "''")));
            let like = body
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            black_box(like);
        }
    }

    // 4. crate へのリンクを保ちつつ、公開 API のうち安全に触れる VERSION を参照する。
    //    sqlite3_extension_init は p_api が必要なので呼び出さない。
    black_box(VERSION);
});
