//! FTS5 custom tokenizer: `unicode_nfkc`.
//!
//! A normalizing tokenizer for FTS5 tables. Input text is folded to a
//! canonical-ish form before it is split into tokens:
//!
//! 1. fullwidth ASCII variants (U+FF01..U+FF5E) are narrowed to ASCII and
//!    the ideographic space U+3000 becomes a plain space,
//! 2. combining diacritical marks (U+0300..U+036F) are dropped,
//! 3. Latin-1 accented letters are folded to their ASCII base (`é` -> `e`,
//!    `ñ` -> `n`, ...),
//! 4. the result is lowercased.
//!
//! This is a pragmatic NFKC-style fold for search, not the full Unicode
//! NFKC algorithm: no compatibility decomposition, reordering or
//! composition is performed.
//!
//! ```sql
//! create virtual table t using fts5(body, tokenize='unicode_nfkc');
//! insert into t(body) values('Ｃａｆé 東京');
//! select * from t where t match 'cafe';
//! ```
//!
//! # Semantics
//!
//! - **Word runs**: letters, digits and `_` form one token per run, so
//!   `Hello_World` yields `hello_world`.
//! - **CJK characters** (Han ideographs, hiragana, katakana and the
//!   ideographic marks `々〆〇`) are emitted one character per token.
//! - **Everything else** (whitespace, punctuation, symbols, emoji) separates
//!   runs.
//! - **Offsets**: `iStart`/`iEnd` passed to the xToken callback are UTF-8
//!   byte offsets into the *original* input, not into the normalized text.
//!   Every normalization step maps one character to at most one character,
//!   so each emitted token can be traced back to the input span it came
//!   from. A dropped combining mark is folded into the span of the word it
//!   modifies, so highlighting covers the whole grapheme.
//!
//! # Registering the tokenizer
//!
//! FTS5 does not expose a C symbol for the tokenizer API. Like the
//! `cjk_bigram` module (`fts5_tokenizer.rs`), this module reaches it through
//! `SELECT fts5(?1)`:
//!
//! 1. prepare `SELECT fts5(?1)`,
//! 2. bind an `fts5_api **` as a pointer value of type `"fts5_api_ptr"`,
//! 3. step the statement: FTS5 writes its `fts5_api *` through the pointer,
//! 4. finalize, then call `xCreateTokenizer()` on the returned object.
//!
//! Both `sqlite3_prepare_v2` and `sqlite3_bind_pointer` are part of the
//! `sqlite3_api_routines` table that SQLite hands to a loadable extension,
//! and `libsqlite3-sys` generates Rust dispatchers for every entry of that
//! table when the `loadable_extension` feature is enabled. FTS5 may be
//! absent from the host (it is an optional SQLite module); in that case
//! `register()` succeeds without doing anything, so loading the extension
//! never fails just because the host lacks FTS5.
//!
//! # Wiring
//!
//! This module rides on the existing `fts5_tokenizer` Cargo feature:
//! `src/modules/mod.rs` needs
//! `#[cfg(feature = "fts5_tokenizer")] pub mod fts5_nfkc;` and `src/lib.rs`
//! needs the matching `register(&db)?` call.

use rusqlite::{ffi, Connection, Result};
use std::ffi::{c_char, c_int, c_void, CStr};

/// Name under which the tokenizer is registered with FTS5.
const TOKENIZER_NAME: &CStr = c"unicode_nfkc";

/// Type tag for the pointer that carries `fts5_api **` into the `fts5()` SQL
/// function. Must be a static string: SQLite stores the pointer, not a copy.
const FTS5_API_PTR: &CStr = c"fts5_api_ptr";

/// Handle for one tokenizer instance created by FTS5 for a table.
///
/// SQLite treats the value returned through `ppOut` as opaque: it is handed
/// back to `xTokenize` and `xDelete` and never dereferenced. The tokenizer
/// takes no arguments, so a zero-sized type is sufficient.
struct UnicodeNfkcTokenizer;

/// Signature of the xToken callback supplied by FTS5 to `xTokenize`.
type TokenCallback = unsafe extern "C" fn(
    p_ctx: *mut c_void,
    tflags: c_int,
    p_token: *const c_char,
    n_token: c_int,
    i_start: c_int,
    i_end: c_int,
) -> c_int;

/// xCreate: allocate a tokenizer handle.
///
/// `azArg`/`nArg` carry the arguments written after the tokenizer name in
/// `tokenize='unicode_nfkc ...'`; this tokenizer takes none and ignores them.
unsafe extern "C" fn x_create(
    _p_user_data: *mut c_void,
    _az_arg: *mut *const c_char,
    _n_arg: c_int,
    pp_out: *mut *mut ffi::Fts5Tokenizer,
) -> c_int {
    if pp_out.is_null() {
        return ffi::SQLITE_ERROR;
    }
    let handle = Box::into_raw(Box::new(UnicodeNfkcTokenizer)) as *mut ffi::Fts5Tokenizer;
    // SAFETY: pp_out is non-null and points to the out parameter owned by
    // FTS5.
    unsafe { *pp_out = handle };
    ffi::SQLITE_OK
}

/// xDelete: free a handle created by `x_create`.
unsafe extern "C" fn x_delete(tokenizer: *mut ffi::Fts5Tokenizer) {
    if tokenizer.is_null() {
        return;
    }
    // SAFETY: the pointer came from Box::into_raw in x_create and FTS5
    // destroys each handle exactly once.
    unsafe { drop(Box::from_raw(tokenizer as *mut UnicodeNfkcTokenizer)) };
}

/// xTokenize: emit the tokens of `p_text` through `x_token`.
unsafe extern "C" fn x_tokenize(
    _tokenizer: *mut ffi::Fts5Tokenizer,
    p_ctx: *mut c_void,
    _flags: c_int,
    p_text: *const c_char,
    n_text: c_int,
    x_token: Option<TokenCallback>,
) -> c_int {
    let Some(x_token) = x_token else {
        return ffi::SQLITE_ERROR;
    };
    if n_text < 0 || (p_text.is_null() && n_text > 0) {
        return ffi::SQLITE_ERROR;
    }
    if n_text == 0 {
        return ffi::SQLITE_OK;
    }
    // SAFETY: FTS5 guarantees that p_text points to n_text bytes of UTF-8
    // text for the duration of this call.
    let bytes = unsafe { std::slice::from_raw_parts(p_text as *const u8, n_text as usize) };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ffi::SQLITE_ERROR;
    };
    let result = for_each_token(text, |token, start, end| {
        // SAFETY: x_token is the callback supplied by FTS5 and p_ctx is the
        // context pointer FTS5 passed to xTokenize; token is a buffer that
        // lives for the duration of the call, and the offsets fit in c_int
        // because n_text does.
        unsafe {
            x_token(
                p_ctx,
                0,
                token.as_ptr() as *const c_char,
                token.len() as c_int,
                start as c_int,
                end as c_int,
            )
        }
    });
    match result {
        Ok(()) => ffi::SQLITE_OK,
        Err(rc) => rc,
    }
}

/// Registers the `unicode_nfkc` tokenizer on `db`.
///
/// Returns `Ok(())` without registering anything when the host SQLite
/// library was compiled without FTS5. Other failures (no memory, an FTS5
/// build without the tokenizer API, ...) are reported as errors.
pub fn register(db: &Connection) -> Result<()> {
    // SAFETY: `db` owns a live sqlite3 handle for the duration of the call.
    let db = unsafe { db.handle() };
    let Some(api) = fts5_api(db)? else {
        return Ok(());
    };
    // SAFETY: api was returned by FTS5 for this connection and points to a
    // table of function pointers that stays valid while the connection lives.
    unsafe {
        if (*api).iVersion < 1 {
            return Err(registration_err("FTS5 API version too old"));
        }
        let Some(create_tokenizer) = (*api).xCreateTokenizer else {
            return Err(registration_err("FTS5 API has no xCreateTokenizer"));
        };
        // FTS5 copies the contents of this struct during the call; the
        // function pointers stay valid because they are plain functions.
        let mut tokenizer = ffi::fts5_tokenizer {
            xCreate: Some(x_create),
            xDelete: Some(x_delete),
            xTokenize: Some(x_tokenize),
        };
        let rc = create_tokenizer(
            api,
            TOKENIZER_NAME.as_ptr(),
            std::ptr::null_mut(),
            &mut tokenizer,
            None,
        );
        if rc != ffi::SQLITE_OK {
            return Err(sqlite_err(rc));
        }
    }
    Ok(())
}

/// Returns the connection's `fts5_api *`, or `None` if FTS5 is unavailable.
fn fts5_api(db: *mut ffi::sqlite3) -> Result<Option<*mut ffi::fts5_api>> {
    // SAFETY: db is a live connection and stmt is finalized on every path.
    unsafe {
        let mut stmt: *mut ffi::sqlite3_stmt = std::ptr::null_mut();
        let rc = ffi::sqlite3_prepare_v2(
            db,
            c"SELECT fts5(?1)".as_ptr(),
            -1,
            &mut stmt,
            std::ptr::null_mut(),
        );
        if rc != ffi::SQLITE_OK {
            return if fts5_unavailable(db) {
                Ok(None)
            } else {
                Err(sqlite_err(rc))
            };
        }
        let mut api: *mut ffi::fts5_api = std::ptr::null_mut();
        let rc = ffi::sqlite3_bind_pointer(
            stmt,
            1,
            &mut api as *mut *mut ffi::fts5_api as *mut c_void,
            FTS5_API_PTR.as_ptr(),
            None,
        );
        if rc != ffi::SQLITE_OK {
            ffi::sqlite3_finalize(stmt);
            return Err(sqlite_err(rc));
        }
        let rc = ffi::sqlite3_step(stmt);
        ffi::sqlite3_finalize(stmt);
        if rc != ffi::SQLITE_ROW {
            let code = if rc == ffi::SQLITE_DONE {
                ffi::SQLITE_ERROR
            } else {
                rc
            };
            return Err(sqlite_err(code));
        }
        if api.is_null() {
            return Err(registration_err("FTS5 returned a null fts5_api pointer"));
        }
        Ok(Some(api))
    }
}

/// True when the last error on `db` says that the `fts5()` function is
/// missing, i.e. the host was compiled without the FTS5 module.
fn fts5_unavailable(db: *mut ffi::sqlite3) -> bool {
    // SAFETY: db is a live connection and errmsg returns a nul-terminated
    // string owned by SQLite.
    unsafe {
        let msg = ffi::sqlite3_errmsg(db);
        if msg.is_null() {
            return false;
        }
        CStr::from_ptr(msg)
            .to_string_lossy()
            .contains("no such function: fts5")
    }
}

/// Wraps a SQLite result code as a rusqlite error.
fn sqlite_err(code: c_int) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)
}

/// Error for a registration step that failed without a SQLite result code.
fn registration_err(msg: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_ERROR), Some(msg.to_string()))
}

/// Applies the tokenizer's normalization pipeline to one character.
///
/// The steps run in the documented order:
/// 1. [`narrow_fullwidth`] narrows fullwidth ASCII forms and U+3000,
/// 2. combining diacritical marks (U+0300..U+036F) are dropped,
/// 3. [`fold_latin1`] folds accented Latin-1 letters to ASCII,
/// 4. [`lower_char`] lowercases the result.
///
/// Returns `None` when the character is dropped. Every other character maps
/// to exactly one character, so a normalized token can always be traced
/// back to the input characters it came from.
fn normalize_char(ch: char) -> Option<char> {
    let ch = narrow_fullwidth(ch);
    if matches!(ch, '\u{0300}'..='\u{036F}') {
        return None;
    }
    Some(lower_char(fold_latin1(ch)))
}

/// Narrows fullwidth ASCII variants and the ideographic space:
/// U+FF01..U+FF5E -> U+0021..U+007E and U+3000 -> U+0020.
fn narrow_fullwidth(ch: char) -> char {
    match ch {
        '\u{3000}' => ' ',
        '\u{FF01}'..='\u{FF5E}' => match char::from_u32(ch as u32 - 0xFEE0) {
            Some(narrow) => narrow,
            None => ch,
        },
        _ => ch,
    }
}

/// Folds Latin-1 accented letters to their ASCII base, preserving case so
/// that [`lower_char`] can be applied afterwards. Letters without a single
/// ASCII equivalent (Æ, ß, ...) are left unchanged; they are still
/// alphanumeric and therefore stay inside tokens.
fn fold_latin1(ch: char) -> char {
    match ch {
        '\u{C0}'..='\u{C5}' => 'A', // À Á Â Ã Ä Å
        '\u{C7}' => 'C',            // Ç
        '\u{C8}'..='\u{CB}' => 'E', // È É Ê Ë
        '\u{CC}'..='\u{CF}' => 'I', // Ì Í Î Ï
        '\u{D1}' => 'N',            // Ñ
        '\u{D2}'..='\u{D6}' => 'O', // Ò Ó Ô Õ Ö
        '\u{D8}' => 'O',            // Ø
        '\u{D9}'..='\u{DC}' => 'U', // Ù Ú Û Ü
        '\u{DD}' => 'Y',            // Ý
        '\u{E0}'..='\u{E5}' => 'a', // à á â ã ä å
        '\u{E7}' => 'c',            // ç
        '\u{E8}'..='\u{EB}' => 'e', // è é ê ë
        '\u{EC}'..='\u{EF}' => 'i', // ì í î ï
        '\u{F1}' => 'n',            // ñ
        '\u{F2}'..='\u{F6}' => 'o', // ò ó ô õ ö
        '\u{F8}' => 'o',            // ø
        '\u{F9}'..='\u{FC}' => 'u', // ù ú û ü
        '\u{FD}' | '\u{FF}' => 'y', // ý ÿ
        _ => ch,
    }
}

/// Lowercases one character without changing the character count: when the
/// Unicode lowercase mapping expands (e.g. `İ`), only the first character is
/// kept so the 1:1 offset mapping stays intact.
fn lower_char(ch: char) -> char {
    match ch.to_lowercase().next() {
        Some(lower) => lower,
        None => ch,
    }
}

/// Character classes the tokenizer distinguishes after normalization.
enum Class {
    /// Letters, digits and `_`: consecutive characters form one token.
    Word,
    /// Han ideographs, kana and related characters: one token each.
    Cjk,
    /// Whitespace, punctuation, symbols, ...: separates runs.
    Separator,
}

fn classify(ch: char) -> Class {
    if is_cjk(ch) {
        Class::Cjk
    } else if ch == '_' || ch.is_alphanumeric() {
        Class::Word
    } else {
        Class::Separator
    }
}

/// True for characters that are tokenized one at a time: Han ideographs,
/// hiragana, katakana and the ideographic marks `々〆〇`.
fn is_cjk(ch: char) -> bool {
    // The katakana middle dot (U+30FB) sits in the katakana block but is punctuation.
    if ch == '\u{30FB}' {
        return false;
    }
    matches!(
        ch as u32,
        0x3005..=0x3007    // 々 〆 〇
        | 0x3040..=0x309F  // hiragana
        | 0x30A0..=0x30FF  // katakana (including the long vowel mark, U+30FC)
        | 0x31F0..=0x31FF  // katakana phonetic extensions
        | 0x3400..=0x4DBF  // CJK unified ideographs extension A
        | 0x4E00..=0x9FFF  // CJK unified ideographs
        | 0xF900..=0xFAFF  // CJK compatibility ideographs
        | 0xFF65..=0xFF9F  // halfwidth katakana
        | 0x20000..=0x2FA1F // extensions B-F and compatibility supplement
    )
}

/// Calls `emit` for every token of `text`, in order.
///
/// Each token is passed as its normalized bytes plus the byte span of the
/// original input it came from. Stops and returns the callback's code as
/// soon as `emit` returns anything other than `SQLITE_OK`.
fn for_each_token(
    text: &str,
    mut emit: impl FnMut(&[u8], usize, usize) -> c_int,
) -> std::result::Result<(), c_int> {
    let mut word = String::new();
    let mut word_start = 0;
    let mut word_end = 0;
    for (start, ch) in text.char_indices() {
        let end = start + ch.len_utf8();
        let Some(normalized) = normalize_char(ch) else {
            // The mark maps to nothing; keep it inside the span of the word
            // it modifies so highlighting covers the whole grapheme.
            if !word.is_empty() {
                word_end = end;
            }
            continue;
        };
        match classify(normalized) {
            Class::Word => {
                if word.is_empty() {
                    word_start = start;
                }
                word.push(normalized);
                word_end = end;
            }
            Class::Cjk => {
                flush_word(&mut word, word_start, word_end, &mut emit)?;
                let mut buf = [0u8; 4];
                let token = normalized.encode_utf8(&mut buf);
                let rc = emit(token.as_bytes(), start, end);
                if rc != ffi::SQLITE_OK {
                    return Err(rc);
                }
            }
            Class::Separator => flush_word(&mut word, word_start, word_end, &mut emit)?,
        }
    }
    flush_word(&mut word, word_start, word_end, &mut emit)
}

/// Emits the pending word run (if any) and resets it.
fn flush_word(
    word: &mut String,
    start: usize,
    end: usize,
    emit: &mut impl FnMut(&[u8], usize, usize) -> c_int,
) -> std::result::Result<(), c_int> {
    if word.is_empty() {
        return Ok(());
    }
    let rc = emit(word.as_bytes(), start, end);
    word.clear();
    if rc != ffi::SQLITE_OK {
        return Err(rc);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE: none of these tests open a SQLite connection. This crate is built
    // with rusqlite's `loadable_extension` feature, which replaces every
    // SQLite entry point with a dispatcher reading a function table installed
    // by `sqlite3_extension_init`. A plain `cargo test` binary never installs
    // that table, so only pure functions (no ffi calls that dispatch) are
    // tested here. End-to-end tests (create virtual table + MATCH) belong to
    // the Python suite, which loads the built DLL into a real host.

    /// Runs `for_each_token` and collects `(token, start, end)` triples.
    fn tokens(input: &str) -> Vec<(String, usize, usize)> {
        let mut out: Vec<(String, usize, usize)> = Vec::new();
        let rc = for_each_token(input, |token, start, end| {
            out.push((String::from_utf8_lossy(token).into_owned(), start, end));
            ffi::SQLITE_OK
        });
        assert_eq!(rc, Ok(()));
        out
    }

    #[test]
    fn normalization_pipeline_order() {
        // Fullwidth is narrowed first, then the accent fold and lowercase.
        assert_eq!(normalize_char('\u{FF25}'), Some('e')); // fullwidth E
        assert_eq!(normalize_char('\u{00C9}'), Some('e')); // É
        assert_eq!(normalize_char('\u{3000}'), Some(' ')); // ideographic space
        assert_eq!(normalize_char('\u{0301}'), None); // combining acute
    }

    #[test]
    fn fullwidth_forms_are_narrowed() {
        // Every fullwidth character is 3 UTF-8 bytes in the input, the
        // normalized token is plain ASCII.
        assert_eq!(
            tokens("ＡＢＣ１２３！"),
            vec![("abc123".to_string(), 0, 18)]
        );
        // U+3000 separates like a normal space.
        assert_eq!(
            tokens("a\u{3000}b"),
            vec![("a".to_string(), 0, 1), ("b".to_string(), 4, 5)]
        );
    }

    #[test]
    fn accents_fold_to_ascii() {
        assert_eq!(
            tokens("Café Ñandú"),
            vec![("cafe".to_string(), 0, 5), ("nandu".to_string(), 6, 13)]
        );
    }

    #[test]
    fn combining_marks_are_dropped_but_kept_in_the_span() {
        // e + combining acute (U+0301, 2 bytes): the token is "e" while the
        // span covers the whole grapheme.
        assert_eq!(tokens("e\u{0301}"), vec![("e".to_string(), 0, 3)]);
        // A mark between two word characters does not split the run.
        assert_eq!(tokens("a\u{0301}b"), vec![("ab".to_string(), 0, 4)]);
    }

    #[test]
    fn cjk_characters_are_single_character_tokens() {
        assert_eq!(
            tokens("日本語"),
            vec![
                ("日".to_string(), 0, 3),
                ("本".to_string(), 3, 6),
                ("語".to_string(), 6, 9),
            ]
        );
        // A word run next to CJK text is flushed before the CJK token.
        assert_eq!(
            tokens("xあ"),
            vec![("x".to_string(), 0, 1), ("あ".to_string(), 1, 4)]
        );
    }

    #[test]
    fn underscore_joins_word_runs() {
        assert_eq!(
            tokens("Hello_World-42"),
            vec![
                ("hello_world".to_string(), 0, 11),
                ("42".to_string(), 12, 14),
            ]
        );
    }

    #[test]
    fn separators_and_empty_input() {
        assert!(tokens("").is_empty());
        assert!(tokens(" ,.; ").is_empty());
        assert_eq!(
            tokens("a b"),
            vec![("a".to_string(), 0, 1), ("b".to_string(), 2, 3)]
        );
    }

    #[test]
    fn callback_error_is_returned() {
        let rc = for_each_token("a", |_, _, _| ffi::SQLITE_ERROR);
        assert_eq!(rc, Err(ffi::SQLITE_ERROR));
    }

    #[test]
    fn create_delete_roundtrip() {
        let mut handle: *mut ffi::Fts5Tokenizer = std::ptr::null_mut();
        // SAFETY: handle is a valid out parameter and no arguments are read.
        let rc = unsafe { x_create(std::ptr::null_mut(), std::ptr::null_mut(), 0, &mut handle) };
        assert_eq!(rc, ffi::SQLITE_OK);
        assert!(!handle.is_null());
        // SAFETY: handle came from x_create and is destroyed exactly once.
        unsafe { x_delete(handle) };
    }
}
