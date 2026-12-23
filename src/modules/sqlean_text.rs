//! sqlean-compatible text helpers (`sqlean_text`).
//!
//! These functions mirror the text extension from
//! [sqlean](https://github.com/nalgeon/sqlean) 0.30.0, which itself is a
//! port of the string functions from PostgreSQL. The behaviour was
//! verified against the official `sqlean.dll` build.
//!
//! The functions are registered through SQLite's C API so that arguments are
//! converted exactly like sqlean's C code does:
//!
//! * TEXT arguments use `sqlite3_value_text`, i.e. SQLite's own conversion:
//!   INTEGER and REAL values get their canonical text form, while NULL and
//!   BLOB arguments yield NULL.
//! * Length arguments use `sqlite3_value_numeric_type`: only values with
//!   INTEGER affinity are accepted (`'2'`, `' 2 '`, `'+2'` work; `2.0`,
//!   `'2.5'`, `'2e2'` yield NULL).
//! * Results keep embedded NUL characters and are returned with an explicit
//!   length, exactly like sqlean.
//!
//! Character positions and lengths are counted in Unicode characters (UTF-8
//! code points), not bytes, but `bit_length` counts UTF-8 bytes.

use std::collections::HashSet;
use std::os::raw::{c_char, c_int, c_void};

use rusqlite::ffi;
use rusqlite::Connection;

type ScalarFn =
    unsafe extern "C" fn(*mut ffi::sqlite3_context, c_int, *mut *mut ffi::sqlite3_value);

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    let defs: [(&[u8], c_int, ScalarFn); 12] = [
        (b"btrim\0", 1, btrim_fn),
        (b"btrim\0", 2, btrim_fn),
        (b"left\0", 2, left_fn),
        (b"right\0", 2, right_fn),
        (b"lpad\0", 2, lpad_fn),
        (b"lpad\0", 3, lpad_fn),
        (b"rpad\0", 2, rpad_fn),
        (b"rpad\0", 3, rpad_fn),
        (b"strpos\0", 2, strpos_fn),
        (b"starts_with\0", 2, starts_with_fn),
        (b"translate\0", 3, translate_fn),
        (b"bit_length\0", 1, bit_length_fn),
    ];
    unsafe {
        let handle = db.handle();
        for (name, n_arg, func) in defs {
            let rc = ffi::sqlite3_create_function_v2(
                handle,
                name.as_ptr().cast::<c_char>(),
                n_arg,
                ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC,
                std::ptr::null_mut(),
                Some(func),
                None,
                None,
                None,
            );
            if rc != ffi::SQLITE_OK {
                return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None));
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Raw argument/result plumbing
// ---------------------------------------------------------------------------

/// TEXT argument converted by SQLite itself.
///
/// `None` (SQL NULL) is returned for NULL and BLOB arguments, matching
/// sqlean's rejection of blobs in text positions.
unsafe fn text_arg(argv: *mut *mut ffi::sqlite3_value, idx: usize) -> Option<String> {
    let value = *argv.add(idx);
    match ffi::sqlite3_value_type(value) {
        ffi::SQLITE_NULL | ffi::SQLITE_BLOB => None,
        _ => {
            let ptr = ffi::sqlite3_value_text(value);
            if ptr.is_null() {
                return None;
            }
            let len = ffi::sqlite3_value_bytes(value) as usize;
            let bytes = std::slice::from_raw_parts(ptr, len);
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

/// INTEGER argument: only values whose numeric type is INTEGER qualify.
unsafe fn int_arg(argv: *mut *mut ffi::sqlite3_value, idx: usize) -> Option<i64> {
    let value = *argv.add(idx);
    if ffi::sqlite3_value_numeric_type(value) == ffi::SQLITE_INTEGER {
        Some(ffi::sqlite3_value_int64(value))
    } else {
        None
    }
}

unsafe fn result_text(ctx: *mut ffi::sqlite3_context, text: &str) {
    // SQLITE_TRANSIENT: SQLite copies the text before the Rust buffer drops.
    let transient = std::mem::transmute::<isize, Option<unsafe extern "C" fn(*mut c_void)>>(-1);
    ffi::sqlite3_result_text(
        ctx,
        text.as_ptr().cast::<c_char>(),
        text.len() as c_int,
        transient,
    );
}

unsafe fn result_int(ctx: *mut ffi::sqlite3_context, value: i64) {
    ffi::sqlite3_result_int64(ctx, value);
}

unsafe fn result_null(ctx: *mut ffi::sqlite3_context) {
    ffi::sqlite3_result_null(ctx);
}

// ---------------------------------------------------------------------------
// Function callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn btrim_fn(
    ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let chars = if argc > 1 {
        match text_arg(argv, 1) {
            Some(chars) => chars,
            None => return result_null(ctx),
        }
    } else {
        " ".to_string()
    };
    result_text(ctx, &btrim(&text, &chars));
}

unsafe extern "C" fn left_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let n = match int_arg(argv, 1) {
        Some(n) => n,
        None => return result_null(ctx),
    };
    result_text(ctx, &take_left(&text, n));
}

unsafe extern "C" fn right_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let n = match int_arg(argv, 1) {
        Some(n) => n,
        None => return result_null(ctx),
    };
    result_text(ctx, &take_right(&text, n));
}

unsafe extern "C" fn lpad_fn(
    ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    pad_fn(ctx, argc, argv, true)
}

unsafe extern "C" fn rpad_fn(
    ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    pad_fn(ctx, argc, argv, false)
}

unsafe fn pad_fn(
    ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
    left: bool,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let n = match int_arg(argv, 1) {
        Some(n) => n,
        None => return result_null(ctx),
    };
    let fill = if argc > 2 {
        match text_arg(argv, 2) {
            Some(fill) => fill,
            None => return result_null(ctx),
        }
    } else {
        " ".to_string()
    };
    match pad(&text, n, &fill, left) {
        Some(out) => result_text(ctx, &out),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn strpos_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let haystack = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let needle = match text_arg(argv, 1) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let pos = match haystack.find(&needle) {
        Some(byte) => haystack[..byte].chars().count() as i64 + 1,
        None => 0,
    };
    result_int(ctx, pos);
}

unsafe extern "C" fn starts_with_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let prefix = match text_arg(argv, 1) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    result_int(ctx, i64::from(text.starts_with(&prefix)));
}

unsafe extern "C" fn translate_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let text = match text_arg(argv, 0) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let from = match text_arg(argv, 1) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    let to = match text_arg(argv, 2) {
        Some(text) => text,
        None => return result_null(ctx),
    };
    result_text(ctx, &translate(&text, &from, &to));
}

unsafe extern "C" fn bit_length_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let value = *argv;
    match ffi::sqlite3_value_type(value) {
        ffi::SQLITE_NULL | ffi::SQLITE_BLOB => result_null(ctx),
        _ => {
            if ffi::sqlite3_value_text(value).is_null() {
                return result_null(ctx);
            }
            let bits = i64::from(ffi::sqlite3_value_bytes(value)) * 8;
            result_int(ctx, bits);
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

fn btrim(text: &str, chars: &str) -> String {
    let set: HashSet<char> = chars.chars().collect();
    text.trim_matches(|c| set.contains(&c)).to_string()
}

/// Number of characters kept for `n`: `n` itself when non-negative, or
/// `length + n` (clamped at zero) when negative. Shared by `left`/`right`.
fn keep_count(len: usize, n: i64) -> usize {
    let len = len as i128;
    let n = n as i128;
    let keep = if n >= 0 { n.min(len) } else { (len + n).max(0) };
    keep as usize
}

fn take_left(text: &str, n: i64) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[..keep_count(chars.len(), n)].iter().collect()
}

fn take_right(text: &str, n: i64) -> String {
    let chars: Vec<char> = text.chars().collect();
    let keep = keep_count(chars.len(), n);
    chars[chars.len() - keep..].iter().collect()
}

fn pad(text: &str, n: i64, fill: &str, left: bool) -> Option<String> {
    if n <= 0 {
        return Some(String::new());
    }
    let n = n as usize;
    let chars: Vec<char> = text.chars().collect();
    if chars.len() >= n {
        return Some(chars[..n].iter().collect());
    }
    if fill.is_empty() {
        return Some(text.to_string());
    }
    let need = n - chars.len();
    let fill: Vec<char> = fill.chars().collect();
    let mut padding = String::new();
    padding.try_reserve(need).ok()?;
    for i in 0..need {
        padding.push(fill[i % fill.len()]);
    }
    if left {
        padding.push_str(text);
        Some(padding)
    } else {
        let mut out = text.to_string();
        out.push_str(&padding);
        Some(out)
    }
}

fn translate(text: &str, from: &str, to: &str) -> String {
    let from: Vec<char> = from.chars().collect();
    let to: Vec<char> = to.chars().collect();
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match from.iter().position(|&f| f == c) {
            // Characters beyond the end of `to` are deleted.
            Some(i) => {
                if let Some(&replacement) = to.get(i) {
                    out.push(replacement);
                }
            }
            None => out.push(c),
        }
    }
    out
}
