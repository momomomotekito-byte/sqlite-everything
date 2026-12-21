//! FTS5 custom tokenizer: `cjk_bigram`.
//!
//! A CJK-aware tokenizer for FTS5 tables. Kanji, hiragana and katakana runs
//! are split into overlapping two-character tokens ("bi-grams"), ASCII
//! alphanumeric runs stay single tokens, and everything else (whitespace,
//! punctuation, symbols) separates runs:
//!
//! ```sql
//! create virtual table t using fts5(body, tokenize='cjk_bigram');
//! insert into t(body) values('東京都でSQLiteを試す');
//! select * from t where t match '東京';
//! ```
//!
//! Tokenizing `東京都` yields `東京` and `京都`; tokenizing `Hello` yields
//! `hello`. Because every CJK character participates in two tokens, a
//! two-character query matches anywhere inside a longer run, which is what
//! makes substring search work for languages that do not use spaces.
//!
//! # Semantics
//!
//! - **CJK runs** (hiragana, katakana, kanji and the ideographic marks
//!   `々〆〇`): a run of `n >= 2` characters produces the `n - 1` overlapping
//!   two-character tokens; a run of exactly one character produces that
//!   character as a single token.
//! - **ASCII alphanumeric runs** (`[A-Za-z0-9]+`): one token per run, with
//!   ASCII letters folded to lower case so that indexing and querying are
//!   case-insensitive, like FTS5's built-in `unicode61` tokenizer.
//! - **Everything else**: skipped. The tokenizer receives byte offsets, so
//!   `iStart`/`iEnd` passed to the xToken callback are byte offsets into the
//!   original UTF-8 input.
//!
//! # Registering the tokenizer
//!
//! FTS5 does not expose a C symbol for the tokenizer API. The documented way
//! to reach it from a loadable extension is:
//!
//! 1. prepare `SELECT fts5(?1)`,
//! 2. bind an `fts5_api **` as a pointer value of type `"fts5_api_ptr"`,
//! 3. step the statement: FTS5 writes its `fts5_api *` through the pointer,
//! 4. finalize, then call `xCreateTokenizer()` on the returned object.
//!
//! Both `sqlite3_prepare_v2` and `sqlite3_bind_pointer` are part of the
//! `sqlite3_api_routines` table that SQLite hands to a loadable extension
//! (`sqlite3ext.h` maps them to `sqlite3_api->prepare_v2` and
//! `sqlite3_api->bind_pointer`), and `libsqlite3-sys` generates Rust
//! dispatchers for every entry of that table when the `loadable_extension`
//! feature is enabled. The `fts5_api` and `fts5_tokenizer` structs are also
//! already declared by `libsqlite3-sys`, so this module reuses those
//! bindings instead of redeclaring the layout of `fts5.h` by hand.
//!
//! FTS5 may be absent from the host (it is an optional SQLite module). In
//! that case `register()` succeeds without doing anything, so loading the
//! extension never fails just because the host lacks FTS5.
//!
//! # Wiring
//!
//! The `fts5_tokenizer` Cargo feature already exists. To enable the module,
//! `src/modules/mod.rs` needs
//! `#[cfg(feature = "fts5_tokenizer")] pub mod fts5_tokenizer;` and
//! `src/lib.rs` needs the matching `register(&db)?` call.

use rusqlite::{ffi, Connection, Result};
use std::ffi::{c_char, c_int, c_void, CStr};

/// Name under which the tokenizer is registered with FTS5.
const TOKENIZER_NAME: &CStr = c"cjk_bigram";

/// Type tag for the pointer that carries `fts5_api **` into the `fts5()` SQL
/// function. Must be a static string: SQLite stores the pointer, not a copy.
const FTS5_API_PTR: &CStr = c"fts5_api_ptr";

/// Handle for one tokenizer instance created by FTS5 for a table.
///
/// SQLite treats the value returned through `ppOut` as opaque: it is handed
/// back to `xTokenize` and `xDelete` and never dereferenced. A zero-sized
/// type is therefore sufficient today; any per-table configuration parsed
/// from `azArg` would be stored here.
struct CjkBigramTokenizer;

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
/// `tokenize='cjk_bigram ...'`; this tokenizer takes none and ignores them.
unsafe extern "C" fn x_create(
    _p_user_data: *mut c_void,
    _az_arg: *mut *const c_char,
    _n_arg: c_int,
    pp_out: *mut *mut ffi::Fts5Tokenizer,
) -> c_int {
    if pp_out.is_null() {
        return ffi::SQLITE_ERROR;
    }
    let handle = Box::into_raw(Box::new(CjkBigramTokenizer)) as *mut ffi::Fts5Tokenizer;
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
    unsafe { drop(Box::from_raw(tokenizer as *mut CjkBigramTokenizer)) };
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
        // context pointer FTS5 passed to xTokenize; token is a subslice of
        // the input buffer, and the offsets fit in c_int because n_text does.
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

/// Registers the `cjk_bigram` tokenizer on `db`.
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

/// Character classes the tokenizer distinguishes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// `[A-Za-z0-9]`
    AsciiAlnum,
    /// Hiragana, katakana, kanji and ideographic marks.
    Cjk,
    /// Whitespace, punctuation, symbols, ...
    Separator,
}

fn classify(ch: char) -> Class {
    if ch.is_ascii_alphanumeric() {
        Class::AsciiAlnum
    } else if is_cjk(ch) {
        Class::Cjk
    } else {
        Class::Separator
    }
}

/// True for characters that take part in CJK bigrams.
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
/// Stops and returns the callback's code as soon as `emit` returns anything
/// other than `SQLITE_OK`.
fn for_each_token(
    text: &str,
    mut emit: impl FnMut(&[u8], usize, usize) -> c_int,
) -> std::result::Result<(), c_int> {
    let bytes = text.as_bytes();
    let mut chars = text.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        match classify(ch) {
            Class::Separator => {}
            Class::AsciiAlnum => {
                let mut end = start + ch.len_utf8();
                while let Some(&(i, c)) = chars.peek() {
                    if classify(c) != Class::AsciiAlnum {
                        break;
                    }
                    chars.next();
                    end = i + c.len_utf8();
                }
                // ASCII case folding keeps token and offsets 1:1.
                let lower = bytes[start..end].to_ascii_lowercase();
                let rc = emit(&lower, start, end);
                if rc != ffi::SQLITE_OK {
                    return Err(rc);
                }
            }
            Class::Cjk => {
                // Emit the overlapping pair (previous char, current char) as
                // the run grows; a run of one char falls back to a unigram.
                let mut first = start;
                let mut emitted = false;
                while let Some(&(i, c)) = chars.peek() {
                    if classify(c) != Class::Cjk {
                        break;
                    }
                    chars.next();
                    let end = i + c.len_utf8();
                    let rc = emit(&bytes[first..end], first, end);
                    if rc != ffi::SQLITE_OK {
                        return Err(rc);
                    }
                    emitted = true;
                    first = i;
                }
                if !emitted {
                    let end = start + ch.len_utf8();
                    let rc = emit(&bytes[start..end], start, end);
                    if rc != ffi::SQLITE_OK {
                        return Err(rc);
                    }
                }
            }
        }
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
    // that table, and the dispatcher's assertion panics inside an
    // `extern "C"` function, which aborts the process instead of unwinding.
    // End-to-end tests (create virtual table + MATCH) therefore belong to
    // test/test_all.py, which loads the built DLL into a real host.

    /// Collects `(token, start, end)` triples through the xToken callback.
    unsafe extern "C" fn collect(
        p_ctx: *mut c_void,
        _tflags: c_int,
        p_token: *const c_char,
        n_token: c_int,
        i_start: c_int,
        i_end: c_int,
    ) -> c_int {
        // SAFETY: x_tokenize passes the pointer we gave it, which points to a
        // live Vec of this element type.
        let out = unsafe { &mut *(p_ctx as *mut Vec<(String, usize, usize)>) };
        // SAFETY: FTS5 passes a valid token buffer of n_token bytes.
        let bytes = unsafe { std::slice::from_raw_parts(p_token as *const u8, n_token as usize) };
        out.push((
            String::from_utf8_lossy(bytes).into_owned(),
            i_start as usize,
            i_end as usize,
        ));
        ffi::SQLITE_OK
    }

    /// Runs the real xTokenize entry point and returns its tokens.
    fn tokens(input: &str) -> Vec<(String, usize, usize)> {
        let mut out: Vec<(String, usize, usize)> = Vec::new();
        // SAFETY: input is a valid UTF-8 buffer and collect matches the
        // callback contract above.
        let rc = unsafe {
            x_tokenize(
                std::ptr::null_mut(),
                &mut out as *mut _ as *mut c_void,
                ffi::FTS5_TOKENIZE_DOCUMENT,
                input.as_ptr() as *const c_char,
                input.len() as c_int,
                Some(collect),
            )
        };
        assert_eq!(rc, ffi::SQLITE_OK);
        out
    }

    #[test]
    fn kanji_runs_become_overlapping_bigrams() {
        assert_eq!(
            tokens("東京都"),
            vec![("東京".to_string(), 0, 6), ("京都".to_string(), 3, 9)]
        );
    }

    #[test]
    fn hiragana_and_katakana_bigram_too() {
        assert_eq!(
            tokens("あいう"),
            vec![("あい".to_string(), 0, 6), ("いう".to_string(), 3, 9)]
        );
        assert_eq!(
            tokens("カナダ"),
            vec![("カナ".to_string(), 0, 6), ("ナダ".to_string(), 3, 9)]
        );
    }

    #[test]
    fn single_cjk_character_is_kept() {
        assert_eq!(tokens("あ"), vec![("あ".to_string(), 0, 3)]);
    }

    #[test]
    fn ascii_runs_are_single_lowercase_tokens() {
        assert_eq!(
            tokens("Hello Rust2024"),
            vec![
                ("hello".to_string(), 0, 5),
                ("rust2024".to_string(), 6, 14),
            ]
        );
    }

    #[test]
    fn separators_split_runs() {
        assert_eq!(
            tokens("東京、大阪 あい"),
            vec![
                ("東京".to_string(), 0, 6),
                ("大阪".to_string(), 9, 15),
                ("あい".to_string(), 16, 22),
            ]
        );
        assert_eq!(
            tokens("a-b"),
            vec![("a".to_string(), 0, 1), ("b".to_string(), 2, 3)]
        );
    }

    #[test]
    fn script_changes_split_runs() {
        assert_eq!(
            tokens("東京abc大阪"),
            vec![
                ("東京".to_string(), 0, 6),
                ("abc".to_string(), 6, 9),
                ("大阪".to_string(), 9, 15),
            ]
        );
    }

    #[test]
    fn empty_input_yields_no_tokens() {
        assert!(tokens("").is_empty());
    }

    #[test]
    fn callback_error_is_returned() {
        unsafe extern "C" fn reject(
            _p_ctx: *mut c_void,
            _tflags: c_int,
            _p_token: *const c_char,
            _n_token: c_int,
            _i_start: c_int,
            _i_end: c_int,
        ) -> c_int {
            ffi::SQLITE_ERROR
        }
        let text = "あいう";
        // SAFETY: text is valid UTF-8 and reject matches the callback type.
        let rc = unsafe {
            x_tokenize(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                ffi::FTS5_TOKENIZE_DOCUMENT,
                text.as_ptr() as *const c_char,
                text.len() as c_int,
                Some(reject),
            )
        };
        assert_eq!(rc, ffi::SQLITE_ERROR);
    }

    #[test]
    fn invalid_utf8_is_an_error() {
        let bad = [0xE3u8, 0x81, 0xFF];
        let mut sink: Vec<(String, usize, usize)> = Vec::new();
        // SAFETY: the buffer is readable for its length; collect is not
        // reached because decoding fails first.
        let rc = unsafe {
            x_tokenize(
                std::ptr::null_mut(),
                &mut sink as *mut _ as *mut c_void,
                ffi::FTS5_TOKENIZE_DOCUMENT,
                bad.as_ptr() as *const c_char,
                bad.len() as c_int,
                Some(collect),
            )
        };
        assert_eq!(rc, ffi::SQLITE_ERROR);
    }

    #[test]
    fn create_delete_roundtrip() {
        let mut handle: *mut ffi::Fts5Tokenizer = std::ptr::null_mut();
        // SAFETY: handle is a valid out parameter and no arguments are read.
        let rc = unsafe { x_create(std::ptr::null_mut(), std::ptr::null_mut(), 0, &mut handle) };
        assert_eq!(rc, ffi::SQLITE_OK);
        assert!(!handle.is_null());
        // SAFETY: handle came from x_create and is destroyed once here.
        unsafe { x_delete(handle) };
    }
}
