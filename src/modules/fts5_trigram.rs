//! FTS5 custom tokenizer: `trigram`.
//!
//! A substring-search oriented tokenizer for FTS5 tables. The input text is
//! normalized (whitespace runs collapse to one space, letters are lowercased)
//! and then split into overlapping three-character grams:
//!
//! ```sql
//! create virtual table t using fts5(body, tokenize='trigram');
//! insert into t(body) values('Hello');
//! select * from t where t match '"ell"';  -- matches: "ell" is one token
//! ```
//!
//! Tokenizing `hello` yields `hel`, `ell`, `llo`; inputs of two characters or
//! fewer stay a single token (`ab` yields `ab`). Because every character
//! except the last two starts a token, a query of three or more characters
//! matches wherever it occurs, which is what makes the tokenizer suitable for
//! substring search.
//!
//! # Semantics
//!
//! - **Whitespace**: a run of whitespace (spaces, newlines, tabs, ...) is
//!   normalized to a single space before tokenizing. The normalized space
//!   keeps the byte range of the whole run.
//! - **Case**: letters are lowercased with Unicode case mapping so indexing
//!   and querying are case-insensitive. When lowercasing expands one
//!   character into several (`İ` becomes `i` plus a combining dot), every
//!   produced character keeps the source character's byte range.
//! - **Grams**: three consecutive characters of the normalized sequence,
//!   including normalized spaces, with a one-character stride.
//! - **Offsets**: `iStart`/`iEnd` passed to the xToken callback are UTF-8
//!   byte offsets into the *original* input: the start of the first character
//!   of the gram and the end of its last character.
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
//! `sqlite3_api_routines` table that SQLite hands to a loadable extension,
//! and `libsqlite3-sys` generates Rust dispatchers for every entry of that
//! table when the `loadable_extension` feature is enabled. The `fts5_api`
//! and `fts5_tokenizer` structs are declared by `libsqlite3-sys` as well, so
//! this module reuses those bindings instead of redeclaring `fts5.h`.
//!
//! FTS5 may be absent from the host (it is an optional SQLite module). In
//! that case `register()` succeeds without doing anything, so loading the
//! extension never fails just because the host lacks FTS5.
//!
//! # Wiring
//!
//! This module is compiled only when it is declared in `src/modules/mod.rs`
//! (`#[cfg(feature = "fts5_tokenizer")] pub mod fts5_trigram;`) and
//! `src/lib.rs` calls `modules::fts5_trigram::register(&db)?`. Registering it
//! next to the other FTS5 tokenizer is fine: FTS5 keeps one entry per name.

use rusqlite::{ffi, Connection, Result};
use std::ffi::{c_char, c_int, c_void, CStr};

/// Name under which the tokenizer is registered with FTS5.
const TOKENIZER_NAME: &CStr = c"trigram";

/// Type tag for the pointer that carries `fts5_api **` into the `fts5()` SQL
/// function. Must be a static string: SQLite stores the pointer, not a copy.
const FTS5_API_PTR: &CStr = c"fts5_api_ptr";

/// Handle for one tokenizer instance created by FTS5 for a table.
///
/// SQLite treats the value returned through `ppOut` as opaque: it is handed
/// back to `xTokenize` and `xDelete` and never dereferenced. A zero-sized
/// type is therefore sufficient today; any per-table configuration parsed
/// from `azArg` would be stored here.
struct TrigramTokenizer;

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
/// `tokenize='trigram ...'`; this tokenizer takes none and ignores them.
unsafe extern "C" fn x_create(
    _p_user_data: *mut c_void,
    _az_arg: *mut *const c_char,
    _n_arg: c_int,
    pp_out: *mut *mut ffi::Fts5Tokenizer,
) -> c_int {
    if pp_out.is_null() {
        return ffi::SQLITE_ERROR;
    }
    let handle = Box::into_raw(Box::new(TrigramTokenizer)) as *mut ffi::Fts5Tokenizer;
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
    unsafe { drop(Box::from_raw(tokenizer as *mut TrigramTokenizer)) };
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
        // context pointer FTS5 passed to xTokenize; token lives until the
        // callback returns, and the offsets fit in c_int because n_text does.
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

/// Registers the `trigram` tokenizer on `db`.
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

/// One character of the normalized text together with the byte range of the
/// original character(s) it was produced from.
struct NormalizedChar {
    ch: char,
    start: usize,
    end: usize,
}

/// Normalizes `text` for tokenizing.
///
/// Whitespace runs become a single space spanning the whole run, and every
/// other character is replaced by its lowercase expansion (usually one
/// character, occasionally several).
fn normalize(text: &str) -> Vec<NormalizedChar> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch.is_whitespace() {
            // Collapse the whole whitespace run into one space that keeps
            // the run's byte range.
            let mut end = start + ch.len_utf8();
            while let Some(&(i, next)) = chars.peek() {
                if !next.is_whitespace() {
                    break;
                }
                chars.next();
                end = i + next.len_utf8();
            }
            out.push(NormalizedChar {
                ch: ' ',
                start,
                end,
            });
        } else {
            let end = start + ch.len_utf8();
            // Lowercasing may expand one character into several; every
            // produced character keeps the source character's range.
            for lower in ch.to_lowercase() {
                out.push(NormalizedChar {
                    ch: lower,
                    start,
                    end,
                });
            }
        }
    }
    out
}

/// Calls `emit` for every token of `text`, in order.
///
/// Stops and returns the callback's code as soon as `emit` returns anything
/// other than `SQLITE_OK`.
fn for_each_token(
    text: &str,
    mut emit: impl FnMut(&[u8], usize, usize) -> c_int,
) -> std::result::Result<(), c_int> {
    let chars = normalize(text);
    let mut token = String::new();
    if chars.len() <= 2 {
        // Zero, one or two characters: the whole normalized text is one
        // token (nothing at all for empty input).
        token.extend(chars.iter().map(|c| c.ch));
        if let (Some(first), Some(last)) = (chars.first(), chars.last()) {
            let rc = emit(token.as_bytes(), first.start, last.end);
            if rc != ffi::SQLITE_OK {
                return Err(rc);
            }
        }
        return Ok(());
    }
    // Overlapping 3-grams with a one-character stride; `windows` guarantees
    // exactly three elements per iteration.
    for window in chars.windows(3) {
        token.clear();
        token.extend(window.iter().map(|c| c.ch));
        let rc = emit(token.as_bytes(), window[0].start, window[2].end);
        if rc != ffi::SQLITE_OK {
            return Err(rc);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // NOTE: none of these tests opens a SQLite connection. This crate is
    // built with rusqlite's `loadable_extension` feature, which replaces
    // every SQLite entry point with a dispatcher reading a function table
    // installed by `sqlite3_extension_init`; a plain `cargo test` binary
    // never installs that table, so touching SQLite would abort the process.
    // The tests below only exercise the pure tokenizing core.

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
    fn three_char_grams_overlap() {
        assert_eq!(
            tokens("hello"),
            vec![
                ("hel".to_string(), 0, 3),
                ("ell".to_string(), 1, 4),
                ("llo".to_string(), 2, 5),
            ]
        );
    }

    #[test]
    fn short_input_is_a_single_token() {
        assert_eq!(tokens("ab"), vec![("ab".to_string(), 0, 2)]);
        assert_eq!(tokens("a"), vec![("a".to_string(), 0, 1)]);
        assert!(tokens("").is_empty());
    }

    #[test]
    fn case_is_folded() {
        assert_eq!(
            tokens("HeLLo"),
            vec![
                ("hel".to_string(), 0, 3),
                ("ell".to_string(), 1, 4),
                ("llo".to_string(), 2, 5),
            ]
        );
    }

    #[test]
    fn whitespace_runs_collapse_to_one_space() {
        // "a  \n b" normalizes to "a b"; the single space keeps the range of
        // the whole run, so the one 3-gram spans the full input.
        assert_eq!(tokens("a  \n b"), vec![("a b".to_string(), 0, 6)]);
    }

    #[test]
    fn multibyte_offsets_are_byte_positions() {
        assert_eq!(
            tokens("あいうえ"),
            vec![("あいう".to_string(), 0, 9), ("いうえ".to_string(), 3, 12),]
        );
    }

    #[test]
    fn lowercase_expansion_keeps_source_offsets() {
        // U+0130 (2 bytes) lowercases to "i" + combining dot; both characters
        // map back to the source range, so the offsets stay inside the input.
        let out = tokens("\u{130}x");
        assert_eq!(out, vec![("i\u{307}x".to_string(), 0, 3)]);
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
        let text = "hello";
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
