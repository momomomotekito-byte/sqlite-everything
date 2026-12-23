//! sqlean-compatible miscellaneous functions.
//!
//! Ports of the remaining scalar functions from
//! [sqlean](https://github.com/nalgeon/sqlean) 0.30.0 that are not covered by
//! the other `sqlean_*` modules:
//!
//! * `encode` / `decode` (base32, base64, base85, hex, url) from `crypto`
//! * `hamming`, `edit_distance`, `osa_distance`, `dlevenshtein`,
//!   `jaro_winkler`, `phonetic_hash`, `rsoundex`, `translit`, `script_code`
//!   from `fuzzy`
//! * `lsmode` from `fileio`
//! * `gen_random_uuid`, `uuid_blob`, `uuid_str`, `uuid7_timestamp_ms` from `uuid`
//! * `sqlean_version`
//!
//! The behaviour (argument conversion, NULL/error handling and return types)
//! was verified against the official `sqlean.dll` build.
//!
//! The legacy file aliases `mkdir`, `readfile`, `writefile` and `symlink`
//! are intentionally not registered here: in this project they belong to the
//! `file_io` feature (off by default), which already provides them.

use std::os::raw::{c_char, c_int, c_void};

use rusqlite::ffi;
use rusqlite::Connection;

type ScalarFn =
    unsafe extern "C" fn(*mut ffi::sqlite3_context, c_int, *mut *mut ffi::sqlite3_value);

const FLAGS: c_int = ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC | ffi::SQLITE_INNOCUOUS;
const FLAGS_ND: c_int = ffi::SQLITE_UTF8 | ffi::SQLITE_INNOCUOUS;

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    let defs: [(&[u8], c_int, c_int, ScalarFn); 21] = [
        (b"encode\0", 2, FLAGS, encode_fn),
        (b"decode\0", 2, FLAGS, decode_fn),
        (b"hamming\0", 2, FLAGS, hamming_fn),
        (b"edit_distance\0", 2, FLAGS, edit_distance_fn),
        (b"osa_distance\0", 2, FLAGS, osa_distance_fn),
        (b"dlevenshtein\0", 2, FLAGS, dlevenshtein_fn),
        (b"jaro_winkler\0", 2, FLAGS, jaro_winkler_fn),
        (b"phonetic_hash\0", 1, FLAGS, phonetic_hash_fn),
        (b"rsoundex\0", 1, FLAGS, rsoundex_fn),
        (b"translit\0", 1, FLAGS, translit_fn),
        (b"script_code\0", 1, FLAGS, script_code_fn),
        (b"lsmode\0", 1, FLAGS, lsmode_fn),
        (b"gen_random_uuid\0", 0, FLAGS_ND, gen_random_uuid_fn),
        (b"uuid_blob\0", 1, FLAGS, uuid_blob_fn),
        (b"uuid_str\0", 1, FLAGS, uuid_str_fn),
        (b"uuid7_timestamp_ms\0", 1, FLAGS, uuid7_timestamp_ms_fn),
        (b"sqlean_version\0", 0, FLAGS, sqlean_version_fn),
        (b"iphost\0", 1, FLAGS, iphost_fn),
        (b"ipmasklen\0", 1, FLAGS, ipmasklen_fn),
        (b"regexp_capture\0", 2, FLAGS, regexp_capture_fn),
        (b"regexp_capture\0", 3, FLAGS, regexp_capture_fn),
    ];
    unsafe {
        let handle = db.handle();
        for (name, n_arg, flags, func) in defs {
            let rc = ffi::sqlite3_create_function_v2(
                handle,
                name.as_ptr().cast::<c_char>(),
                n_arg,
                flags,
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

/// Bytes of a text argument: NULL and BLOB yield `None`, numbers are
/// converted to text by SQLite. Embedded NULs are preserved.
unsafe fn text_arg(argv: *mut *mut ffi::sqlite3_value, idx: usize) -> Option<Vec<u8>> {
    let value = *argv.add(idx);
    match ffi::sqlite3_value_type(value) {
        ffi::SQLITE_NULL | ffi::SQLITE_BLOB => None,
        _ => {
            let ptr = ffi::sqlite3_value_text(value);
            if ptr.is_null() {
                return None;
            }
            let len = ffi::sqlite3_value_bytes(value) as usize;
            Some(std::slice::from_raw_parts(ptr, len).to_vec())
        }
    }
}

/// Bytes of a data argument: a blob as is, anything else as its text form.
unsafe fn data_arg(argv: *mut *mut ffi::sqlite3_value, idx: usize) -> Vec<u8> {
    let value = *argv.add(idx);
    if ffi::sqlite3_value_type(value) == ffi::SQLITE_BLOB {
        let len = ffi::sqlite3_value_bytes(value) as usize;
        let ptr = ffi::sqlite3_value_blob(value) as *const u8;
        if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len).to_vec()
        }
    } else {
        let len = ffi::sqlite3_value_bytes(value) as usize;
        let ptr = ffi::sqlite3_value_text(value);
        if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len).to_vec()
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

unsafe fn is_null(argv: *mut *mut ffi::sqlite3_value, idx: usize) -> bool {
    ffi::sqlite3_value_type(*argv.add(idx)) == ffi::SQLITE_NULL
}

fn transient() -> Option<unsafe extern "C" fn(*mut c_void)> {
    // SQLITE_TRANSIENT: SQLite copies the buffer before it is dropped.
    unsafe { std::mem::transmute::<isize, Option<unsafe extern "C" fn(*mut c_void)>>(-1) }
}

unsafe fn result_text(ctx: *mut ffi::sqlite3_context, bytes: &[u8]) {
    ffi::sqlite3_result_text(
        ctx,
        bytes.as_ptr().cast::<c_char>(),
        bytes.len() as c_int,
        transient(),
    );
}

unsafe fn result_blob(ctx: *mut ffi::sqlite3_context, bytes: &[u8]) {
    ffi::sqlite3_result_blob(
        ctx,
        bytes.as_ptr().cast::<c_void>(),
        bytes.len() as c_int,
        transient(),
    );
}

unsafe fn result_error(ctx: *mut ffi::sqlite3_context, message: &[u8]) {
    ffi::sqlite3_result_error(
        ctx,
        message.as_ptr().cast::<c_char>(),
        message.len() as c_int,
    );
}

unsafe fn result_error_nomem(ctx: *mut ffi::sqlite3_context) {
    ffi::sqlite3_result_error_nomem(ctx);
}

unsafe fn result_null(ctx: *mut ffi::sqlite3_context) {
    ffi::sqlite3_result_null(ctx);
}

unsafe fn result_int(ctx: *mut ffi::sqlite3_context, value: i64) {
    ffi::sqlite3_result_int64(ctx, value);
}

unsafe fn result_double(ctx: *mut ffi::sqlite3_context, value: f64) {
    ffi::sqlite3_result_double(ctx, value);
}

// ---------------------------------------------------------------------------
// encode / decode
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    Base32,
    Base64,
    Base85,
    Hex,
    Url,
}

fn groups_size(len: usize, group_len: usize, group_size: usize) -> usize {
    let groups = len / group_len + usize::from(!len.is_multiple_of(group_len));
    groups.saturating_mul(group_size)
}

/// Decodes the encoding-name argument. An invalid name is an error, not NULL.
unsafe fn codec_arg(
    ctx: *mut ffi::sqlite3_context,
    argv: *mut *mut ffi::sqlite3_value,
    idx: usize,
) -> Option<Codec> {
    let value = *argv.add(idx);
    if ffi::sqlite3_value_type(value) == ffi::SQLITE_BLOB {
        result_error(ctx, b"encoding name should be text");
        return None;
    }
    let ptr = ffi::sqlite3_value_text(value);
    if ptr.is_null() {
        result_error_nomem(ctx);
        return None;
    }
    let len = ffi::sqlite3_value_bytes(value) as usize;
    let bytes = std::slice::from_raw_parts(ptr, len);
    // The C code compares NUL-terminated names with strcmp.
    let name = match bytes.iter().position(|&b| b == 0) {
        Some(end) => &bytes[..end],
        None => bytes,
    };
    let codec = match name {
        b"base32" => Codec::Base32,
        b"base64" => Codec::Base64,
        b"base85" => Codec::Base85,
        b"hex" => Codec::Hex,
        b"url" => Codec::Url,
        _ => {
            let mut message = b"unknown encoding: ".to_vec();
            message.extend_from_slice(name);
            result_error(ctx, &message);
            return None;
        }
    };
    Some(codec)
}

unsafe extern "C" fn encode_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    if is_null(argv, 0) || is_null(argv, 1) {
        return result_null(ctx);
    }
    let codec = match codec_arg(ctx, argv, 1) {
        Some(codec) => codec,
        None => return,
    };
    let data = data_arg(argv, 0);
    let out = match codec {
        Codec::Base32 => base32_encode(&data),
        Codec::Base64 => base64_encode(&data),
        Codec::Base85 => base85_encode(&data),
        Codec::Hex => hex_encode(&data),
        Codec::Url => url_encode(&data),
    };
    result_text(ctx, &out);
}

unsafe extern "C" fn decode_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    if is_null(argv, 0) || is_null(argv, 1) {
        return result_null(ctx);
    }
    let codec = match codec_arg(ctx, argv, 1) {
        Some(codec) => codec,
        None => return,
    };
    let data = data_arg(argv, 0);
    let decoded = match codec {
        Codec::Base32 => base32_decode(&data),
        Codec::Base64 => base64_decode(&data),
        Codec::Base85 => base85_decode(&data),
        Codec::Hex => hex_decode(&data),
        Codec::Url => url_decode(&data),
    };
    match decoded {
        Some(bytes) => result_blob(ctx, &bytes),
        None => result_null(ctx),
    }
}

const BASE64_CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(groups_size(src.len(), 3, 4));
    let mut i = 0;
    while i < src.len() {
        let octets = ((src[i] as u32) << 16)
            | ((if i + 1 < src.len() { src[i + 1] } else { 0 }) as u32) << 8
            | (if i + 2 < src.len() { src[i + 2] } else { 0 }) as u32;
        dst.push(BASE64_CHARS[((octets >> 18) & 0x3f) as usize]);
        dst.push(BASE64_CHARS[((octets >> 12) & 0x3f) as usize]);
        dst.push(BASE64_CHARS[((octets >> 6) & 0x3f) as usize]);
        dst.push(BASE64_CHARS[(octets & 0x3f) as usize]);
        i += 3;
    }
    let n = dst.len();
    match src.len() % 3 {
        1 => {
            dst[n - 1] = b'=';
            dst[n - 2] = b'=';
        }
        2 => dst[n - 1] = b'=',
        _ => {}
    }
    dst
}

/// Base64 value plus one, or `None` if `c` is not a base64 character.
fn base64_value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A' + 1),
        b'a'..=b'z' => Some(c - b'a' + 27),
        b'0'..=b'9' => Some(c - b'0' + 53),
        b'+' => Some(63),
        b'/' => Some(64),
        _ => None,
    }
}

fn base64_decode(src: &[u8]) -> Option<Vec<u8>> {
    if !src.len().is_multiple_of(4) {
        return None;
    }
    let mut padding = 0usize;
    if !src.is_empty() && src[src.len() - 1] == b'=' {
        padding += 1;
        if src[src.len() - 2] == b'=' {
            padding += 1;
        }
    }
    let data_len = src.len() - padding;
    let mut dst = Vec::new();
    let mut i = 0;
    while i < src.len() {
        let mut block = 0u32;
        for k in 0..4 {
            block <<= 6;
            if i + k >= data_len {
                continue;
            }
            let value = base64_value(src[i + k])?;
            block |= (value - 1) as u32;
        }
        let n_bytes = if i + 4 <= data_len { 3 } else { 3 - padding };
        dst.push((block >> 16) as u8);
        if n_bytes > 1 {
            dst.push((block >> 8) as u8);
        }
        if n_bytes > 2 {
            dst.push(block as u8);
        }
        i += 4;
    }
    Some(dst)
}

const BASE32_CHARS: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_encode(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(groups_size(src.len(), 5, 8));
    let mut i = 0;
    while i < src.len() {
        let mut octets = [0u32; 5];
        for octet in octets.iter_mut() {
            if i < src.len() {
                *octet = src[i] as u32;
                i += 1;
            }
        }
        let [o0, o1, o2, o3, o4] = octets;
        dst.push(BASE32_CHARS[(o0 >> 3) as usize]);
        dst.push(BASE32_CHARS[(((o0 & 0x07) << 2) | (o1 >> 6)) as usize]);
        dst.push(BASE32_CHARS[((o1 >> 1) & 0x1F) as usize]);
        dst.push(BASE32_CHARS[(((o1 & 0x01) << 4) | (o2 >> 4)) as usize]);
        dst.push(BASE32_CHARS[(((o2 & 0x0F) << 1) | (o3 >> 7)) as usize]);
        dst.push(BASE32_CHARS[((o3 >> 2) & 0x1F) as usize]);
        dst.push(BASE32_CHARS[(((o3 & 0x03) << 3) | (o4 >> 5)) as usize]);
        dst.push(BASE32_CHARS[(o4 & 0x1F) as usize]);
    }
    if !src.len().is_multiple_of(5) {
        let padding = 7 - (src.len() % 5) * 8 / 5;
        let n = dst.len();
        for k in 0..padding {
            dst[n - padding + k] = b'=';
        }
    }
    dst
}

fn base32_decode(src: &[u8]) -> Option<Vec<u8>> {
    let mut len = src.len();
    while len > 0 && src[len - 1] == b'=' {
        len -= 1;
    }
    let mut value = 0u32;
    let mut bits = 0usize;
    let mut dst = Vec::new();
    for &raw in &src[..len] {
        let c = match raw {
            b'A'..=b'Z' => raw - b'A',
            b'2'..=b'7' => raw - b'2' + 26,
            _ => return None,
        } as u32;
        value = ((value << 5) | c) & 0xFFF;
        bits += 5;
        if bits >= 8 {
            dst.push((value >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    if bits >= 5 || (value & ((1u32 << bits) - 1)) != 0 {
        return None;
    }
    Some(dst)
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

fn hex_encode(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(src.len() * 2);
    for &b in src {
        dst.push(HEX_LOWER[(b >> 4) as usize]);
        dst.push(HEX_LOWER[(b & 0x0F) as usize]);
    }
    dst
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

fn hex_decode(src: &[u8]) -> Option<Vec<u8>> {
    if !src.len().is_multiple_of(2) {
        return None;
    }
    let mut dst = Vec::with_capacity(src.len() / 2);
    for pair in src.as_chunks::<2>().0 {
        let hi = hex_digit(pair[0])?;
        let lo = hex_digit(pair[1])?;
        dst.push((hi << 4) | lo);
    }
    Some(dst)
}

fn url_unreserved(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~')
}

fn url_encode(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(src.len() * 3);
    for &b in src {
        if url_unreserved(b) {
            dst.push(b);
        } else {
            dst.push(b'%');
            dst.push(HEX_UPPER[(b >> 4) as usize]);
            dst.push(HEX_UPPER[(b & 0x0F) as usize]);
        }
    }
    dst
}

fn url_decode(src: &[u8]) -> Option<Vec<u8>> {
    let mut dst = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%' {
            if src.len() - i < 3 {
                return None;
            }
            let hi = hex_digit(src[i + 1])?;
            let lo = hex_digit(src[i + 2])?;
            dst.push((hi << 4) | lo);
            i += 3;
        } else if src[i] == b'+' {
            dst.push(b' ');
            i += 1;
        } else {
            dst.push(src[i]);
            i += 1;
        }
    }
    Some(dst)
}

fn base85_encode(src: &[u8]) -> Vec<u8> {
    let mut dst = Vec::with_capacity(groups_size(src.len(), 4, 5));
    let mut i = 0;
    while i < src.len() {
        let group_len = (src.len() - i).min(4);
        let mut tuple = 0u32;
        for j in 0..group_len {
            tuple |= (src[i + j] as u32) << (24 - 8 * j);
        }
        if tuple == 0 && group_len == 4 {
            dst.push(b'z');
            i += 4;
            continue;
        }
        let mut digits = [0u8; 5];
        let mut rest = tuple;
        for j in 0..5 {
            digits[4 - j] = (rest % 85) as u8;
            rest /= 85;
        }
        for &digit in digits.iter().take(group_len + 1) {
            dst.push(digit + 33);
        }
        i += 4;
    }
    dst
}

fn base85_decode(src: &[u8]) -> Option<Vec<u8>> {
    let mut dst = Vec::new();
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'z' {
            dst.extend_from_slice(&[0, 0, 0, 0]);
            i += 1;
            continue;
        }
        let group_len = (src.len() - i).min(5);
        if group_len == 1 {
            return None;
        }
        let mut digits = [0u8; 5];
        for k in 0..5 {
            if k >= group_len {
                digits[k] = 84;
                continue;
            }
            let digit = src[i + k].wrapping_sub(33);
            if digit > 84 {
                return None;
            }
            digits[k] = digit;
        }
        let tuple = digits[0] as u64 * 52200625
            + digits[1] as u64 * 614125
            + digits[2] as u64 * 7225
            + digits[3] as u64 * 85
            + digits[4] as u64;
        if tuple > u32::MAX as u64 {
            return None;
        }
        let bytes = [
            ((tuple >> 24) & 0xff) as u8,
            ((tuple >> 16) & 0xff) as u8,
            ((tuple >> 8) & 0xff) as u8,
            (tuple & 0xff) as u8,
        ];
        for &byte in bytes.iter().take(group_len - 1) {
            dst.push(byte);
        }
        i += 5;
    }
    Some(dst)
}

// ---------------------------------------------------------------------------
// UTF-8 decoding (Go semantics, as in sqlean's fuzzy common.h)
// ---------------------------------------------------------------------------

const RUNE_ERROR: u32 = 0xFFFD;

/// Decodes the first code point of `s` and returns it with its byte length.
/// Invalid sequences decode to U+FFFD with length 1.
fn utf8_decode(s: &[u8]) -> (u32, usize) {
    let c0 = s[0] as u32;
    if c0 < 0x80 {
        return (c0, 1);
    }
    let (size, lo, hi, mut c) = if (0xC2..=0xDF).contains(&(c0 as u8)) {
        (2usize, 0x80u8, 0xBFu8, c0 & 0x1F)
    } else if (0xE0..=0xEF).contains(&(c0 as u8)) {
        let lo = if c0 == 0xE0 { 0xA0 } else { 0x80 };
        let hi = if c0 == 0xED { 0x9F } else { 0xBF };
        (3, lo, hi, c0 & 0x0F)
    } else if (0xF0..=0xF4).contains(&(c0 as u8)) {
        let lo = if c0 == 0xF0 { 0x90 } else { 0x80 };
        let hi = if c0 == 0xF4 { 0x8F } else { 0xBF };
        (4, lo, hi, c0 & 0x07)
    } else {
        return (RUNE_ERROR, 1);
    };
    if s.len() < size || s[1] < lo || s[1] > hi {
        return (RUNE_ERROR, 1);
    }
    c = (c << 6) | (s[1] as u32 & 0x3F);
    for &byte in &s[2..size] {
        if !(0x80..=0xBF).contains(&byte) {
            return (RUNE_ERROR, 1);
        }
        c = (c << 6) | (byte as u32 & 0x3F);
    }
    (c, size)
}

fn utf8_runes(s: &[u8]) -> Vec<u32> {
    let mut runes = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let (c, size) = utf8_decode(&s[i..]);
        runes.push(c);
        i += size;
    }
    runes
}

// ---------------------------------------------------------------------------
// Distances
// ---------------------------------------------------------------------------

fn min2(a: usize, b: usize) -> usize {
    a.min(b)
}

fn min3(a: usize, b: usize, c: usize) -> usize {
    min2(min2(a, b), c)
}

fn hamming(a: &[u8], b: &[u8]) -> Option<usize> {
    let mut i = 0;
    let mut j = 0;
    let mut count = 0;
    while i < a.len() && j < b.len() {
        let (ca, sa) = utf8_decode(&a[i..]);
        let (cb, sb) = utf8_decode(&b[j..]);
        if ca != cb {
            count += 1;
        }
        i += sa;
        j += sb;
    }
    if i < a.len() || j < b.len() {
        return None;
    }
    Some(count)
}

fn damlev(a: &[u32], b: &[u32]) -> usize {
    let (na, nb) = (a.len(), b.len());
    let mut alphabet: Vec<u32> = a.iter().chain(b.iter()).copied().collect();
    alphabet.sort_unstable();
    alphabet.dedup();
    let nalpha = alphabet.len();
    let ia: Vec<usize> = a
        .iter()
        .map(|c| alphabet.binary_search(c).unwrap())
        .collect();
    let ib: Vec<usize> = b
        .iter()
        .map(|c| alphabet.binary_search(c).unwrap())
        .collect();
    let mut da = vec![0usize; nalpha];
    let cols = nb + 2;
    let mut m = vec![0usize; (na + 2) * cols];
    let max_dist = na + nb;
    m[0] = max_dist;
    for i in 0..=na {
        m[(i + 1) * cols] = max_dist;
        m[(i + 1) * cols + 1] = i;
    }
    for j in 0..=nb {
        m[j + 1] = max_dist;
        m[cols + j + 1] = j;
    }
    for i in 1..=na {
        let mut db = 0usize;
        for j in 1..=nb {
            let i1 = da[ib[j - 1]];
            let j1 = db;
            let cost = if a[i - 1] == b[j - 1] {
                db = j;
                0
            } else {
                1
            };
            let trans = m[i1 * cols + j1] + (i - i1 - 1) + 1 + (j - j1 - 1);
            m[(i + 1) * cols + j + 1] = min2(
                min3(
                    m[(i + 1) * cols + j] + 1,
                    m[i * cols + j + 1] + 1,
                    m[i * cols + j] + cost,
                ),
                trans,
            );
        }
        da[ia[i - 1]] = i;
    }
    m[(na + 1) * cols + nb + 1]
}

fn osa_distance(a: &[u32], b: &[u32]) -> usize {
    if a.len() < b.len() {
        return osa_distance(b, a);
    }
    let (na, nb) = (a.len(), b.len());
    let cols = nb + 1;
    let mut m = vec![0usize; 3 * cols];
    for (j, slot) in m.iter_mut().enumerate().take(cols) {
        *slot = j;
    }
    for i in 1..=na {
        m[(i % 3) * cols] = i;
        for j in 1..=nb {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut value = min3(
                m[((i - 1) % 3) * cols + j] + 1,
                m[(i % 3) * cols + j - 1] + 1,
                m[((i - 1) % 3) * cols + j - 1] + cost,
            );
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                value = min2(value, m[((i - 2) % 3) * cols + j - 2] + 1);
            }
            m[(i % 3) * cols + j] = value;
        }
    }
    m[(na % 3) * cols + nb]
}

fn jaro(a: &[u32], b: &[u32]) -> f64 {
    let (na, nb) = (a.len(), b.len());
    let mut amatch = vec![false; na];
    let mut bmatch = vec![false; nb];
    let longest = na.max(nb);
    let max_dist = if longest / 2 > 0 { longest / 2 - 1 } else { 0 };

    let mut matches = 0usize;
    for i in 0..na {
        let lo = i.saturating_sub(max_dist);
        let hi = min2(nb, i + max_dist + 1);
        for j in lo..hi {
            if a[i] == b[j] && !bmatch[j] {
                amatch[i] = true;
                bmatch[j] = true;
                matches += 1;
                break;
            }
        }
    }
    if matches == 0 {
        return 0.0;
    }

    let mut unaligned = 0usize;
    let mut p = 0usize;
    for i in 0..na {
        if amatch[i] {
            while p < nb && !bmatch[p] {
                p += 1;
            }
            if p < nb && a[i] != b[p] {
                unaligned += 1;
            }
            p += 1;
        }
    }

    let m = matches as f64;
    let t = unaligned as f64 / 2.0;
    (m / na as f64 + m / nb as f64 + (m - t) / m) / 3.0
}

fn jaro_winkler(a: &[u32], b: &[u32]) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut sim = jaro(a, b);
    let limit = a.len().min(b.len()).min(4);
    let mut prefix = 0;
    while prefix < limit && a[prefix] == b[prefix] {
        prefix += 1;
    }
    sim += 0.1 * prefix as f64 * (1.0 - sim);
    sim
}

// --- spellfix edit distance ---

const CCLASS_SILENT: u8 = 0;
const CCLASS_VOWEL: u8 = 1;
const CCLASS_B: u8 = 2;
const CCLASS_L: u8 = 6;
const CCLASS_R: u8 = 7;
const CCLASS_Y: u8 = 9;
const CCLASS_DIGIT: u8 = 10;
const CCLASS_SPACE: u8 = 11;
const CCLASS_OTHER: u8 = 12;
const CLASS_NAME: &[u8; 13] = b".ABCDHLRMY9 ?";

const FINAL_INS_COST_DIV: i32 = 4;

fn is_alpha(c: u8) -> bool {
    c.is_ascii_alphabetic()
}

fn to_lower(c: u8) -> u8 {
    c.to_ascii_lowercase()
}

fn char_class(prev: u8, c: u8) -> u8 {
    let index = (c & 0x7f) as usize;
    if prev == 0 {
        INIT_CLASS[index]
    } else {
        MID_CLASS[index]
    }
}

fn char_at(s: &[u8], i: usize) -> u8 {
    if i < s.len() {
        s[i]
    } else {
        0
    }
}

fn insert_or_delete_cost(prev: u8, c: u8, next: u8) -> i32 {
    let class_c = char_class(prev, c);
    if class_c == CCLASS_SILENT {
        return 1;
    }
    if prev == c {
        return 10;
    }
    if class_c == CCLASS_VOWEL && (prev == b'r' || next == b'r') {
        return 20;
    }
    let class_prev = char_class(prev, prev);
    if class_c == class_prev {
        if class_c == CCLASS_VOWEL {
            return 15;
        }
        return 50;
    }
    100
}

fn substitute_cost(prev: u8, from: u8, to: u8) -> i32 {
    if from == to {
        return 0;
    }
    if from == (to ^ 0x20) && is_alpha(to) {
        return 0;
    }
    let class_from = char_class(prev, from);
    let class_to = char_class(prev, to);
    if class_from == class_to {
        return 40;
    }
    if (CCLASS_B..=CCLASS_Y).contains(&class_from) && (CCLASS_B..=CCLASS_Y).contains(&class_to) {
        return 75;
    }
    100
}

fn edit_distance_spellfix(a_in: &[u8], b_in: &[u8]) -> Option<i64> {
    if !a_in.is_ascii() || !b_in.is_ascii() {
        return None;
    }
    let mut a = a_in;
    let mut b = b_in;
    let mut dc = 0u8;
    while !a.is_empty() && !b.is_empty() && a[0] == b[0] {
        dc = a[0];
        a = &a[1..];
        b = &b[1..];
    }
    if a.is_empty() && b.is_empty() {
        return Some(0);
    }

    let mut res: i64 = 0;
    if a.is_empty() {
        let mut prev = dc;
        for (xb, &cb) in b.iter().enumerate() {
            res +=
                (insert_or_delete_cost(prev, cb, char_at(b, xb + 1)) / FINAL_INS_COST_DIV) as i64;
            prev = cb;
        }
        return Some(res);
    }
    if b.is_empty() {
        let mut prev = dc;
        for (xa, &ca) in a.iter().enumerate() {
            res += insert_or_delete_cost(prev, ca, char_at(a, xa + 1)) as i64;
            prev = ca;
        }
        return Some(res);
    }
    if a.len() == 1 && a[0] == b'*' {
        return Some(0);
    }

    let nb = b.len();
    let mut m = vec![0i64; nb + 1];
    let mut cx = vec![0u8; nb + 1];

    m[0] = 0;
    cx[0] = dc;
    let mut bprev = dc;
    for xb in 1..=nb {
        let cb = b[xb - 1];
        cx[xb] = cb;
        m[xb] = m[xb - 1] + insert_or_delete_cost(bprev, cb, char_at(b, xb)) as i64;
        bprev = cb;
    }

    let mut ca = 0u8;
    let mut aprev = dc;
    for xa in 1..=a.len() {
        let last_a = xa == a.len();
        ca = a[xa - 1];
        let anext = char_at(a, xa);
        if ca == b'*' && last_a {
            break;
        }
        let mut d = m[0];
        m[0] = d + insert_or_delete_cost(aprev, ca, anext) as i64;
        for xb in 1..=nb {
            let cb = b[xb - 1];
            let bnext = char_at(b, xb);

            let mut ins_cost = insert_or_delete_cost(cx[xb - 1], cb, bnext);
            if last_a {
                ins_cost /= FINAL_INS_COST_DIV;
            }
            let del_cost = insert_or_delete_cost(cx[xb], ca, bnext);
            let sub_cost = substitute_cost(cx[xb - 1], ca, cb);

            let mut total = ins_cost as i64 + m[xb - 1];
            let mut ncx = cb;
            if del_cost as i64 + m[xb] < total {
                total = del_cost as i64 + m[xb];
                ncx = ca;
            }
            if sub_cost as i64 + d < total {
                total = sub_cost as i64 + d;
            }
            d = m[xb];
            m[xb] = total;
            cx[xb] = ncx;
        }
        aprev = ca;
    }

    if ca == b'*' {
        let mut best = m[1];
        for &val in m.iter().take(nb + 1).skip(1) {
            if val < best {
                best = val;
            }
        }
        res = best;
    } else {
        res = m[nb];
    }
    Some(res)
}

// ---------------------------------------------------------------------------
// Phonetic codes
// ---------------------------------------------------------------------------

const NO_CLASS: u8 = 0x77;

fn phonetic_hash(s: &[u8]) -> Option<String> {
    if !s.is_ascii() {
        return None;
    }
    let mut s = s;
    if s.len() > 2 && matches!(to_lower(s[0]), b'g' | b'k') && to_lower(s[1]) == b'n' {
        s = &s[1..];
    }

    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut prev = NO_CLASS;
    let mut prevx = NO_CLASS;
    let mut initial = true;
    for (i, &raw) in s.iter().enumerate() {
        let c = to_lower(raw);
        let next = if i + 1 < s.len() {
            to_lower(s[i + 1])
        } else {
            0
        };
        let next2 = if i + 2 < s.len() {
            to_lower(s[i + 2])
        } else {
            0
        };
        if c == b'w' && next == b'r' {
            continue;
        }
        if c == b'd' && (next == b'j' || next == b'g') {
            continue;
        }
        if c == b't' && next == b'c' && next2 == b'h' {
            continue;
        }
        let cls = if initial {
            INIT_CLASS[c as usize]
        } else {
            MID_CLASS[c as usize]
        };
        if cls == CCLASS_SPACE {
            continue;
        }
        if cls == CCLASS_OTHER && prev != CCLASS_DIGIT {
            continue;
        }
        initial = false;
        if cls == CCLASS_VOWEL && (prevx == CCLASS_R || prevx == CCLASS_L) {
            continue;
        }
        if (cls == CCLASS_R || cls == CCLASS_L) && prevx == CCLASS_VOWEL && !out.is_empty() {
            out.pop();
        }
        prev = cls;
        if cls == CCLASS_SILENT {
            continue;
        }
        prevx = cls;
        let code = CLASS_NAME[cls as usize];
        if out.is_empty() || code != out[out.len() - 1] {
            out.push(code);
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn rsoundex_encode(c: u8) -> u8 {
    match to_lower(c) {
        b'b' | b'p' => b'1',
        b'f' | b'v' => b'2',
        b'c' | b'k' | b's' => b'3',
        b'g' | b'j' => b'4',
        b'q' | b'x' | b'z' => b'5',
        b'd' | b't' => b'6',
        b'l' => b'7',
        b'm' | b'n' => b'8',
        b'r' => b'9',
        _ => b'0',
    }
}

fn rsoundex(s: &[u8]) -> Option<String> {
    if !s.is_ascii() {
        return None;
    }
    let start = s.iter().position(|&c| is_alpha(c));
    let start = match start {
        Some(start) => start,
        None => return Some(String::new()),
    };
    let mut out = vec![s[start].to_ascii_uppercase()];
    let mut prev = 0u8;
    for &c in &s[start..] {
        let code = rsoundex_encode(c);
        if code != prev {
            out.push(code);
            prev = code;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

// ---------------------------------------------------------------------------
// Transliteration and script detection
// ---------------------------------------------------------------------------

fn translit(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    let mut i = 0;
    while i < s.len() {
        let (c, size) = utf8_decode(&s[i..]);
        i += size;
        if c < 0x80 {
            out.push(c as u8);
            continue;
        }
        match TRANSLIT_TABLE.binary_search_by_key(&c, |&(from, _)| from) {
            Ok(pos) => {
                for &byte in TRANSLIT_TABLE[pos].1.iter() {
                    if byte == 0 {
                        break;
                    }
                    out.push(byte);
                }
            }
            Err(_) => out.push(b'?'),
        }
    }
    out
}

const SCRIPT_LATIN: i32 = 0x0001;
const SCRIPT_CYRILLIC: i32 = 0x0002;
const SCRIPT_GREEK: i32 = 0x0004;
const SCRIPT_HEBREW: i32 = 0x0008;
const SCRIPT_ARABIC: i32 = 0x0010;

fn is_latin(c: u32) -> bool {
    if c < 0x80 {
        return is_alpha(c as u8);
    }
    (0x00C0..=0x02AF).contains(&c) && c != 0x00D7 && c != 0x00F7
}

fn script_code(s: &[u8]) -> i32 {
    let mut mask = 0i32;
    let mut seen_digit = false;
    let mut i = 0;
    while i < s.len() {
        let (c, size) = utf8_decode(&s[i..]);
        i += size;
        if is_latin(c) {
            mask |= SCRIPT_LATIN;
        } else if (b'0' as u32..=b'9' as u32).contains(&c) {
            seen_digit = true;
        } else if (0x0400..=0x04FF).contains(&c) {
            mask |= SCRIPT_CYRILLIC;
        } else if (0x0386..=0x03CE).contains(&c) {
            mask |= SCRIPT_GREEK;
        } else if (0x0590..=0x05FF).contains(&c) {
            mask |= SCRIPT_HEBREW;
        } else if (0x0600..=0x06FF).contains(&c) {
            mask |= SCRIPT_ARABIC;
        }
    }
    if mask == 0 && seen_digit {
        mask = SCRIPT_LATIN;
    }
    match mask {
        0 => 999,
        SCRIPT_LATIN => 215,
        SCRIPT_CYRILLIC => 220,
        SCRIPT_GREEK => 200,
        SCRIPT_HEBREW => 125,
        SCRIPT_ARABIC => 160,
        _ => 998,
    }
}

// ---------------------------------------------------------------------------
// lsmode
// ---------------------------------------------------------------------------

const MAX_MODE: i64 = 0o177777;
const FS_MODE_SIZE: usize = 11;

fn file_mode_string(mode: u32) -> String {
    let mut buf = [0u8; FS_MODE_SIZE];
    buf[0] = match mode & 0o170000 {
        0o100000 => b'-',
        0o040000 => b'd',
        0o120000 => b'l',
        0o010000 => b'p',
        0o020000 => b'c',
        0o060000 => b'b',
        0o140000 => b's',
        _ => b'?',
    };
    let letters = *b"rwx";
    for i in 0..9 {
        let bit = 1u32 << (8 - i);
        buf[1 + i] = if mode & bit != 0 {
            letters[i % 3]
        } else {
            b'-'
        };
    }
    String::from_utf8_lossy(&buf[..10]).into_owned()
}

// ---------------------------------------------------------------------------
// UUID
// ---------------------------------------------------------------------------

const UUID_SIZE: usize = 16;

fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn xtob(x1: u8, x2: u8) -> Option<u8> {
    Some((hex_value(x1)? << 4) | hex_value(x2)?)
}

fn has_prefix_fold(s: &[u8], prefix: &[u8]) -> bool {
    if s.len() < prefix.len() {
        return false;
    }
    s[..prefix.len()]
        .iter()
        .zip(prefix)
        .all(|(&c, &p)| c.to_ascii_lowercase() == p)
}

fn uuid_parse(s: &[u8]) -> Option<[u8; UUID_SIZE]> {
    let mut u = [0u8; UUID_SIZE];
    let body: &[u8] = match s.len() {
        36 => s,
        // urn:uuid:xxxxxxxx-...
        45 => {
            if !has_prefix_fold(s, b"urn:uuid:") {
                return None;
            }
            &s[9..]
        }
        // {xxxxxxxx-...}
        38 => {
            if s[0] != b'{' || s[37] != b'}' {
                return None;
            }
            &s[1..]
        }
        32 => {
            for i in 0..UUID_SIZE {
                u[i] = xtob(s[i * 2], s[i * 2 + 1])?;
            }
            return Some(u);
        }
        _ => return None,
    };
    if body[8] != b'-' || body[13] != b'-' || body[18] != b'-' || body[23] != b'-' {
        return None;
    }
    const OFFSETS: [usize; UUID_SIZE] = [0, 2, 4, 6, 9, 11, 14, 16, 19, 21, 24, 26, 28, 30, 32, 34];
    for i in 0..UUID_SIZE {
        u[i] = xtob(body[OFFSETS[i]], body[OFFSETS[i] + 1])?;
    }
    Some(u)
}

fn uuid_format(u: &[u8; UUID_SIZE]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, &byte) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a UUID argument: NULL, an invalid value or a blob that is not
/// 16 bytes sets the NULL result.
unsafe fn arg_uuid(
    ctx: *mut ffi::sqlite3_context,
    argv: *mut *mut ffi::sqlite3_value,
    idx: usize,
) -> Option<[u8; UUID_SIZE]> {
    let value = *argv.add(idx);
    match ffi::sqlite3_value_type(value) {
        ffi::SQLITE_NULL => {
            result_null(ctx);
            None
        }
        ffi::SQLITE_BLOB => {
            let len = ffi::sqlite3_value_bytes(value) as usize;
            if len != UUID_SIZE {
                result_null(ctx);
                return None;
            }
            let ptr = ffi::sqlite3_value_blob(value) as *const u8;
            let mut u = [0u8; UUID_SIZE];
            u.copy_from_slice(std::slice::from_raw_parts(ptr, UUID_SIZE));
            Some(u)
        }
        _ => {
            let ptr = ffi::sqlite3_value_text(value);
            if ptr.is_null() {
                result_error_nomem(ctx);
                return None;
            }
            let len = ffi::sqlite3_value_bytes(value) as usize;
            let s = std::slice::from_raw_parts(ptr, len);
            match uuid_parse(s) {
                Some(u) => Some(u),
                None => {
                    result_null(ctx);
                    None
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

unsafe extern "C" fn hamming_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let a = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let b = match text_arg(argv, 1) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    match hamming(&a, &b) {
        Some(d) => result_int(ctx, d as i64),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn edit_distance_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let a = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let b = match text_arg(argv, 1) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    match edit_distance_spellfix(&a, &b) {
        Some(d) => result_int(ctx, d),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn osa_distance_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let a = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let b = match text_arg(argv, 1) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let (ra, rb) = (utf8_runes(&a), utf8_runes(&b));
    result_int(ctx, osa_distance(&ra, &rb) as i64);
}

unsafe extern "C" fn dlevenshtein_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let a = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let b = match text_arg(argv, 1) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let (ra, rb) = (utf8_runes(&a), utf8_runes(&b));
    let dist = if ra.is_empty() {
        rb.len()
    } else if rb.is_empty() {
        ra.len()
    } else if ra == rb {
        0
    } else {
        damlev(&ra, &rb)
    };
    result_int(ctx, dist as i64)
}

unsafe extern "C" fn jaro_winkler_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let a = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let b = match text_arg(argv, 1) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    let (ra, rb) = (utf8_runes(&a), utf8_runes(&b));
    result_double(ctx, jaro_winkler(&ra, &rb));
}

unsafe extern "C" fn phonetic_hash_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let s = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    match phonetic_hash(&s) {
        Some(code) => result_text(ctx, code.as_bytes()),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn rsoundex_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let s = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    match rsoundex(&s) {
        Some(code) => result_text(ctx, code.as_bytes()),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn translit_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let s = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    result_text(ctx, &translit(&s));
}

unsafe extern "C" fn script_code_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let s = match text_arg(argv, 0) {
        Some(v) => v,
        None => return result_null(ctx),
    };
    result_int(ctx, script_code(&s) as i64);
}

/// Parses `addr` or `addr/mask`; the mask must fit the address family.
fn parse_ipmask(text: &str) -> Option<(std::net::IpAddr, Option<u8>)> {
    match text.split_once('/') {
        Some((host, mask)) => {
            let ip: std::net::IpAddr = host.parse().ok()?;
            let mask: u8 = mask.parse().ok()?;
            let full = if ip.is_ipv4() { 32 } else { 128 };
            (mask <= full).then_some((ip, Some(mask)))
        }
        None => Some((text.parse().ok()?, None)),
    }
}

unsafe extern "C" fn iphost_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let Some(bytes) = text_arg(argv, 0) else {
        return result_null(ctx);
    };
    let text = String::from_utf8_lossy(&bytes);
    match parse_ipmask(&text) {
        Some((ip, _)) => result_text(ctx, ip.to_string().as_bytes()),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn ipmasklen_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let Some(bytes) = text_arg(argv, 0) else {
        return result_null(ctx);
    };
    let text = String::from_utf8_lossy(&bytes);
    match parse_ipmask(&text) {
        Some((_, Some(mask))) => result_int(ctx, i64::from(mask)),
        Some((ip, None)) => result_int(ctx, if ip.is_ipv4() { 32 } else { 128 }),
        None => result_null(ctx),
    }
}

unsafe extern "C" fn regexp_capture_fn(
    ctx: *mut ffi::sqlite3_context,
    argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    let Some(text) = text_arg(argv, 0) else {
        return result_null(ctx);
    };
    let Some(pattern) = text_arg(argv, 1) else {
        return result_null(ctx);
    };
    let group = if argc >= 3 {
        // A NULL group means NULL, like every other NULL argument here.
        if unsafe { ffi::sqlite3_value_type(*argv.add(2)) } == ffi::SQLITE_NULL {
            return result_null(ctx);
        }
        match int_arg(argv, 2) {
            Some(n) if n >= 0 => n as usize,
            _ => {
                let raw = text_arg(argv, 2)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                result_error(ctx, format!("invalid group: {raw}").as_bytes());
                return;
            }
        }
    } else {
        0
    };
    let text = String::from_utf8_lossy(&text);
    let pattern = String::from_utf8_lossy(&pattern);
    let regex = match regex::Regex::new(&pattern) {
        Ok(regex) => regex,
        Err(err) => {
            result_error(ctx, format!("invalid pattern: {err}").as_bytes());
            return;
        }
    };
    match regex.captures(&text) {
        Some(captures) => match captures.get(group) {
            Some(m) => result_text(ctx, m.as_str().as_bytes()),
            None => result_error(ctx, format!("invalid group: {group}").as_bytes()),
        },
        None => result_null(ctx),
    }
}

unsafe extern "C" fn lsmode_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    match int_arg(argv, 0) {
        Some(mode) if (0..=MAX_MODE).contains(&mode) => {
            result_text(ctx, file_mode_string(mode as u32).as_bytes())
        }
        _ => result_null(ctx),
    }
}

unsafe extern "C" fn gen_random_uuid_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut ffi::sqlite3_value,
) {
    let mut u = [0u8; UUID_SIZE];
    ffi::sqlite3_randomness(UUID_SIZE as c_int, u.as_mut_ptr().cast::<c_void>());
    u[6] = (u[6] & 0x0f) | (4 << 4);
    u[8] = (u[8] & 0x3f) | 0x80;
    result_text(ctx, uuid_format(&u).as_bytes());
}

unsafe extern "C" fn uuid_str_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    if let Some(u) = arg_uuid(ctx, argv, 0) {
        result_text(ctx, uuid_format(&u).as_bytes());
    }
}

unsafe extern "C" fn uuid_blob_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    if let Some(u) = arg_uuid(ctx, argv, 0) {
        result_blob(ctx, &u);
    }
}

unsafe extern "C" fn uuid7_timestamp_ms_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    argv: *mut *mut ffi::sqlite3_value,
) {
    if let Some(u) = arg_uuid(ctx, argv, 0) {
        if u[6] >> 4 != 7 {
            result_null(ctx);
            return;
        }
        let mut ms: i64 = 0;
        for &byte in &u[..6] {
            ms = (ms << 8) | byte as i64;
        }
        result_int(ctx, ms);
    }
}

unsafe extern "C" fn sqlean_version_fn(
    ctx: *mut ffi::sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut ffi::sqlite3_value,
) {
    result_text(ctx, b"0.30.0");
}

// ---------------------------------------------------------------------------
// Generated tables (character classes and transliteration)
// ---------------------------------------------------------------------------

const MID_CLASS: [u8; 128] = [
    12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 12, 12, 12, 12, 0, 12, 12, 12, 12, 12, 12, 12, 12,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 12, 12, 12, 12, 12, 12, 12, 1, 2, 3, 4, 1, 2, 3, 0, 1,
    3, 3, 6, 8, 8, 1, 2, 3, 7, 3, 4, 1, 2, 2, 3, 1, 3, 12, 12, 12, 12, 12, 12, 1, 2, 3, 4, 1, 2, 3,
    0, 1, 3, 3, 6, 8, 8, 1, 2, 3, 7, 3, 4, 1, 2, 2, 3, 1, 3, 12, 12, 12, 12, 12,
];

const INIT_CLASS: [u8; 128] = [
    12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    10, 10, 10, 10, 10, 10, 10, 10, 10, 10, 12, 12, 12, 12, 12, 12, 12, 1, 2, 3, 4, 1, 2, 3, 0, 1,
    3, 3, 6, 8, 8, 1, 2, 3, 7, 3, 4, 1, 2, 2, 3, 9, 3, 12, 12, 12, 12, 12, 12, 1, 2, 3, 4, 1, 2, 3,
    0, 1, 3, 3, 6, 8, 8, 1, 2, 3, 7, 3, 4, 1, 2, 2, 3, 9, 3, 12, 12, 12, 12, 12,
];
const TRANSLIT_TABLE: [(u32, [u8; 4]); 389] = [
    (0x00A0, [32, 0, 0, 0]),
    (0x00B5, [117, 0, 0, 0]),
    (0x00C0, [65, 0, 0, 0]),
    (0x00C1, [65, 0, 0, 0]),
    (0x00C2, [65, 0, 0, 0]),
    (0x00C3, [65, 0, 0, 0]),
    (0x00C4, [65, 101, 0, 0]),
    (0x00C5, [65, 97, 0, 0]),
    (0x00C6, [65, 69, 0, 0]),
    (0x00C7, [67, 0, 0, 0]),
    (0x00C8, [69, 0, 0, 0]),
    (0x00C9, [69, 0, 0, 0]),
    (0x00CA, [69, 0, 0, 0]),
    (0x00CB, [69, 0, 0, 0]),
    (0x00CC, [73, 0, 0, 0]),
    (0x00CD, [73, 0, 0, 0]),
    (0x00CE, [73, 0, 0, 0]),
    (0x00CF, [73, 0, 0, 0]),
    (0x00D0, [68, 0, 0, 0]),
    (0x00D1, [78, 0, 0, 0]),
    (0x00D2, [79, 0, 0, 0]),
    (0x00D3, [79, 0, 0, 0]),
    (0x00D4, [79, 0, 0, 0]),
    (0x00D5, [79, 0, 0, 0]),
    (0x00D6, [79, 101, 0, 0]),
    (0x00D7, [120, 0, 0, 0]),
    (0x00D8, [79, 0, 0, 0]),
    (0x00D9, [85, 0, 0, 0]),
    (0x00DA, [85, 0, 0, 0]),
    (0x00DB, [85, 0, 0, 0]),
    (0x00DC, [85, 101, 0, 0]),
    (0x00DD, [89, 0, 0, 0]),
    (0x00DE, [84, 104, 0, 0]),
    (0x00DF, [115, 115, 0, 0]),
    (0x00E0, [97, 0, 0, 0]),
    (0x00E1, [97, 0, 0, 0]),
    (0x00E2, [97, 0, 0, 0]),
    (0x00E3, [97, 0, 0, 0]),
    (0x00E4, [97, 101, 0, 0]),
    (0x00E5, [97, 97, 0, 0]),
    (0x00E6, [97, 101, 0, 0]),
    (0x00E7, [99, 0, 0, 0]),
    (0x00E8, [101, 0, 0, 0]),
    (0x00E9, [101, 0, 0, 0]),
    (0x00EA, [101, 0, 0, 0]),
    (0x00EB, [101, 0, 0, 0]),
    (0x00EC, [105, 0, 0, 0]),
    (0x00ED, [105, 0, 0, 0]),
    (0x00EE, [105, 0, 0, 0]),
    (0x00EF, [105, 0, 0, 0]),
    (0x00F0, [100, 0, 0, 0]),
    (0x00F1, [110, 0, 0, 0]),
    (0x00F2, [111, 0, 0, 0]),
    (0x00F3, [111, 0, 0, 0]),
    (0x00F4, [111, 0, 0, 0]),
    (0x00F5, [111, 0, 0, 0]),
    (0x00F6, [111, 101, 0, 0]),
    (0x00F7, [58, 0, 0, 0]),
    (0x00F8, [111, 0, 0, 0]),
    (0x00F9, [117, 0, 0, 0]),
    (0x00FA, [117, 0, 0, 0]),
    (0x00FB, [117, 0, 0, 0]),
    (0x00FC, [117, 101, 0, 0]),
    (0x00FD, [121, 0, 0, 0]),
    (0x00FE, [116, 104, 0, 0]),
    (0x00FF, [121, 0, 0, 0]),
    (0x0100, [65, 0, 0, 0]),
    (0x0101, [97, 0, 0, 0]),
    (0x0102, [65, 0, 0, 0]),
    (0x0103, [97, 0, 0, 0]),
    (0x0104, [65, 0, 0, 0]),
    (0x0105, [97, 0, 0, 0]),
    (0x0106, [67, 0, 0, 0]),
    (0x0107, [99, 0, 0, 0]),
    (0x0108, [67, 104, 0, 0]),
    (0x0109, [99, 104, 0, 0]),
    (0x010A, [67, 0, 0, 0]),
    (0x010B, [99, 0, 0, 0]),
    (0x010C, [67, 0, 0, 0]),
    (0x010D, [99, 0, 0, 0]),
    (0x010E, [68, 0, 0, 0]),
    (0x010F, [100, 0, 0, 0]),
    (0x0110, [68, 0, 0, 0]),
    (0x0111, [100, 0, 0, 0]),
    (0x0112, [69, 0, 0, 0]),
    (0x0113, [101, 0, 0, 0]),
    (0x0114, [69, 0, 0, 0]),
    (0x0115, [101, 0, 0, 0]),
    (0x0116, [69, 0, 0, 0]),
    (0x0117, [101, 0, 0, 0]),
    (0x0118, [69, 0, 0, 0]),
    (0x0119, [101, 0, 0, 0]),
    (0x011A, [69, 0, 0, 0]),
    (0x011B, [101, 0, 0, 0]),
    (0x011C, [71, 104, 0, 0]),
    (0x011D, [103, 104, 0, 0]),
    (0x011E, [71, 0, 0, 0]),
    (0x011F, [103, 0, 0, 0]),
    (0x0120, [71, 0, 0, 0]),
    (0x0121, [103, 0, 0, 0]),
    (0x0122, [71, 0, 0, 0]),
    (0x0123, [103, 0, 0, 0]),
    (0x0124, [72, 104, 0, 0]),
    (0x0125, [104, 104, 0, 0]),
    (0x0126, [72, 0, 0, 0]),
    (0x0127, [104, 0, 0, 0]),
    (0x0128, [73, 0, 0, 0]),
    (0x0129, [105, 0, 0, 0]),
    (0x012A, [73, 0, 0, 0]),
    (0x012B, [105, 0, 0, 0]),
    (0x012C, [73, 0, 0, 0]),
    (0x012D, [105, 0, 0, 0]),
    (0x012E, [73, 0, 0, 0]),
    (0x012F, [105, 0, 0, 0]),
    (0x0130, [73, 0, 0, 0]),
    (0x0131, [105, 0, 0, 0]),
    (0x0132, [73, 74, 0, 0]),
    (0x0133, [105, 106, 0, 0]),
    (0x0134, [74, 104, 0, 0]),
    (0x0135, [106, 104, 0, 0]),
    (0x0136, [75, 0, 0, 0]),
    (0x0137, [107, 0, 0, 0]),
    (0x0138, [107, 0, 0, 0]),
    (0x0139, [76, 0, 0, 0]),
    (0x013A, [108, 0, 0, 0]),
    (0x013B, [76, 0, 0, 0]),
    (0x013C, [108, 0, 0, 0]),
    (0x013D, [76, 0, 0, 0]),
    (0x013E, [108, 0, 0, 0]),
    (0x013F, [76, 46, 0, 0]),
    (0x0140, [108, 46, 0, 0]),
    (0x0141, [76, 0, 0, 0]),
    (0x0142, [108, 0, 0, 0]),
    (0x0143, [78, 0, 0, 0]),
    (0x0144, [110, 0, 0, 0]),
    (0x0145, [78, 0, 0, 0]),
    (0x0146, [110, 0, 0, 0]),
    (0x0147, [78, 0, 0, 0]),
    (0x0148, [110, 0, 0, 0]),
    (0x0149, [39, 110, 0, 0]),
    (0x014A, [78, 71, 0, 0]),
    (0x014B, [110, 103, 0, 0]),
    (0x014C, [79, 0, 0, 0]),
    (0x014D, [111, 0, 0, 0]),
    (0x014E, [79, 0, 0, 0]),
    (0x014F, [111, 0, 0, 0]),
    (0x0150, [79, 0, 0, 0]),
    (0x0151, [111, 0, 0, 0]),
    (0x0152, [79, 69, 0, 0]),
    (0x0153, [111, 101, 0, 0]),
    (0x0154, [82, 0, 0, 0]),
    (0x0155, [114, 0, 0, 0]),
    (0x0156, [82, 0, 0, 0]),
    (0x0157, [114, 0, 0, 0]),
    (0x0158, [82, 0, 0, 0]),
    (0x0159, [114, 0, 0, 0]),
    (0x015A, [83, 0, 0, 0]),
    (0x015B, [115, 0, 0, 0]),
    (0x015C, [83, 104, 0, 0]),
    (0x015D, [115, 104, 0, 0]),
    (0x015E, [83, 0, 0, 0]),
    (0x015F, [115, 0, 0, 0]),
    (0x0160, [83, 0, 0, 0]),
    (0x0161, [115, 0, 0, 0]),
    (0x0162, [84, 0, 0, 0]),
    (0x0163, [116, 0, 0, 0]),
    (0x0164, [84, 0, 0, 0]),
    (0x0165, [116, 0, 0, 0]),
    (0x0166, [84, 0, 0, 0]),
    (0x0167, [116, 0, 0, 0]),
    (0x0168, [85, 0, 0, 0]),
    (0x0169, [117, 0, 0, 0]),
    (0x016A, [85, 0, 0, 0]),
    (0x016B, [117, 0, 0, 0]),
    (0x016C, [85, 0, 0, 0]),
    (0x016D, [117, 0, 0, 0]),
    (0x016E, [85, 0, 0, 0]),
    (0x016F, [117, 0, 0, 0]),
    (0x0170, [85, 0, 0, 0]),
    (0x0171, [117, 0, 0, 0]),
    (0x0172, [85, 0, 0, 0]),
    (0x0173, [117, 0, 0, 0]),
    (0x0174, [87, 0, 0, 0]),
    (0x0175, [119, 0, 0, 0]),
    (0x0176, [89, 0, 0, 0]),
    (0x0177, [121, 0, 0, 0]),
    (0x0178, [89, 0, 0, 0]),
    (0x0179, [90, 0, 0, 0]),
    (0x017A, [122, 0, 0, 0]),
    (0x017B, [90, 0, 0, 0]),
    (0x017C, [122, 0, 0, 0]),
    (0x017D, [90, 0, 0, 0]),
    (0x017E, [122, 0, 0, 0]),
    (0x017F, [115, 0, 0, 0]),
    (0x0192, [102, 0, 0, 0]),
    (0x0218, [83, 0, 0, 0]),
    (0x0219, [115, 0, 0, 0]),
    (0x021A, [84, 0, 0, 0]),
    (0x021B, [116, 0, 0, 0]),
    (0x0386, [65, 0, 0, 0]),
    (0x0388, [69, 0, 0, 0]),
    (0x0389, [73, 0, 0, 0]),
    (0x038A, [73, 0, 0, 0]),
    (0x038C, [79, 0, 0, 0]),
    (0x038E, [89, 0, 0, 0]),
    (0x038F, [79, 0, 0, 0]),
    (0x0390, [105, 0, 0, 0]),
    (0x0391, [65, 0, 0, 0]),
    (0x0392, [66, 0, 0, 0]),
    (0x0393, [71, 0, 0, 0]),
    (0x0394, [68, 0, 0, 0]),
    (0x0395, [69, 0, 0, 0]),
    (0x0396, [90, 0, 0, 0]),
    (0x0397, [73, 0, 0, 0]),
    (0x0398, [84, 104, 0, 0]),
    (0x0399, [73, 0, 0, 0]),
    (0x039A, [75, 0, 0, 0]),
    (0x039B, [76, 0, 0, 0]),
    (0x039C, [77, 0, 0, 0]),
    (0x039D, [78, 0, 0, 0]),
    (0x039E, [88, 0, 0, 0]),
    (0x039F, [79, 0, 0, 0]),
    (0x03A0, [80, 0, 0, 0]),
    (0x03A1, [82, 0, 0, 0]),
    (0x03A3, [83, 0, 0, 0]),
    (0x03A4, [84, 0, 0, 0]),
    (0x03A5, [89, 0, 0, 0]),
    (0x03A6, [70, 0, 0, 0]),
    (0x03A7, [67, 104, 0, 0]),
    (0x03A8, [80, 115, 0, 0]),
    (0x03A9, [79, 0, 0, 0]),
    (0x03AA, [73, 0, 0, 0]),
    (0x03AB, [89, 0, 0, 0]),
    (0x03AC, [97, 0, 0, 0]),
    (0x03AD, [101, 0, 0, 0]),
    (0x03AE, [105, 0, 0, 0]),
    (0x03AF, [105, 0, 0, 0]),
    (0x03B1, [97, 0, 0, 0]),
    (0x03B2, [98, 0, 0, 0]),
    (0x03B3, [103, 0, 0, 0]),
    (0x03B4, [100, 0, 0, 0]),
    (0x03B5, [101, 0, 0, 0]),
    (0x03B6, [122, 0, 0, 0]),
    (0x03B7, [105, 0, 0, 0]),
    (0x03B8, [116, 104, 0, 0]),
    (0x03B9, [105, 0, 0, 0]),
    (0x03BA, [107, 0, 0, 0]),
    (0x03BB, [108, 0, 0, 0]),
    (0x03BC, [109, 0, 0, 0]),
    (0x03BD, [110, 0, 0, 0]),
    (0x03BE, [120, 0, 0, 0]),
    (0x03BF, [111, 0, 0, 0]),
    (0x03C0, [112, 0, 0, 0]),
    (0x03C1, [114, 0, 0, 0]),
    (0x03C3, [115, 0, 0, 0]),
    (0x03C4, [116, 0, 0, 0]),
    (0x03C5, [121, 0, 0, 0]),
    (0x03C6, [102, 0, 0, 0]),
    (0x03C7, [99, 104, 0, 0]),
    (0x03C8, [112, 115, 0, 0]),
    (0x03C9, [111, 0, 0, 0]),
    (0x03CA, [105, 0, 0, 0]),
    (0x03CB, [121, 0, 0, 0]),
    (0x03CC, [111, 0, 0, 0]),
    (0x03CD, [121, 0, 0, 0]),
    (0x03CE, [105, 0, 0, 0]),
    (0x0400, [69, 0, 0, 0]),
    (0x0401, [69, 0, 0, 0]),
    (0x0402, [68, 0, 0, 0]),
    (0x0403, [71, 0, 0, 0]),
    (0x0404, [69, 0, 0, 0]),
    (0x0405, [90, 0, 0, 0]),
    (0x0406, [73, 0, 0, 0]),
    (0x0407, [73, 0, 0, 0]),
    (0x0408, [74, 0, 0, 0]),
    (0x0409, [73, 0, 0, 0]),
    (0x040A, [78, 0, 0, 0]),
    (0x040B, [68, 0, 0, 0]),
    (0x040C, [75, 0, 0, 0]),
    (0x040D, [73, 0, 0, 0]),
    (0x040E, [85, 0, 0, 0]),
    (0x040F, [68, 0, 0, 0]),
    (0x0410, [65, 0, 0, 0]),
    (0x0411, [66, 0, 0, 0]),
    (0x0412, [86, 0, 0, 0]),
    (0x0413, [71, 0, 0, 0]),
    (0x0414, [68, 0, 0, 0]),
    (0x0415, [69, 0, 0, 0]),
    (0x0416, [90, 104, 0, 0]),
    (0x0417, [90, 0, 0, 0]),
    (0x0418, [73, 0, 0, 0]),
    (0x0419, [73, 0, 0, 0]),
    (0x041A, [75, 0, 0, 0]),
    (0x041B, [76, 0, 0, 0]),
    (0x041C, [77, 0, 0, 0]),
    (0x041D, [78, 0, 0, 0]),
    (0x041E, [79, 0, 0, 0]),
    (0x041F, [80, 0, 0, 0]),
    (0x0420, [82, 0, 0, 0]),
    (0x0421, [83, 0, 0, 0]),
    (0x0422, [84, 0, 0, 0]),
    (0x0423, [85, 0, 0, 0]),
    (0x0424, [70, 0, 0, 0]),
    (0x0425, [75, 104, 0, 0]),
    (0x0426, [84, 99, 0, 0]),
    (0x0427, [67, 104, 0, 0]),
    (0x0428, [83, 104, 0, 0]),
    (0x0429, [83, 104, 99, 104]),
    (0x042A, [97, 0, 0, 0]),
    (0x042B, [89, 0, 0, 0]),
    (0x042C, [89, 0, 0, 0]),
    (0x042D, [69, 0, 0, 0]),
    (0x042E, [73, 117, 0, 0]),
    (0x042F, [73, 97, 0, 0]),
    (0x0430, [97, 0, 0, 0]),
    (0x0431, [98, 0, 0, 0]),
    (0x0432, [118, 0, 0, 0]),
    (0x0433, [103, 0, 0, 0]),
    (0x0434, [100, 0, 0, 0]),
    (0x0435, [101, 0, 0, 0]),
    (0x0436, [122, 104, 0, 0]),
    (0x0437, [122, 0, 0, 0]),
    (0x0438, [105, 0, 0, 0]),
    (0x0439, [105, 0, 0, 0]),
    (0x043A, [107, 0, 0, 0]),
    (0x043B, [108, 0, 0, 0]),
    (0x043C, [109, 0, 0, 0]),
    (0x043D, [110, 0, 0, 0]),
    (0x043E, [111, 0, 0, 0]),
    (0x043F, [112, 0, 0, 0]),
    (0x0440, [114, 0, 0, 0]),
    (0x0441, [115, 0, 0, 0]),
    (0x0442, [116, 0, 0, 0]),
    (0x0443, [117, 0, 0, 0]),
    (0x0444, [102, 0, 0, 0]),
    (0x0445, [107, 104, 0, 0]),
    (0x0446, [116, 99, 0, 0]),
    (0x0447, [99, 104, 0, 0]),
    (0x0448, [115, 104, 0, 0]),
    (0x0449, [115, 104, 99, 104]),
    (0x044A, [97, 0, 0, 0]),
    (0x044B, [121, 0, 0, 0]),
    (0x044C, [121, 0, 0, 0]),
    (0x044D, [101, 0, 0, 0]),
    (0x044E, [105, 117, 0, 0]),
    (0x044F, [105, 97, 0, 0]),
    (0x0450, [101, 0, 0, 0]),
    (0x0451, [101, 0, 0, 0]),
    (0x0452, [100, 0, 0, 0]),
    (0x0453, [103, 0, 0, 0]),
    (0x0454, [101, 0, 0, 0]),
    (0x0455, [122, 0, 0, 0]),
    (0x0456, [105, 0, 0, 0]),
    (0x0457, [105, 0, 0, 0]),
    (0x0458, [106, 0, 0, 0]),
    (0x0459, [105, 0, 0, 0]),
    (0x045A, [110, 0, 0, 0]),
    (0x045B, [100, 0, 0, 0]),
    (0x045C, [107, 0, 0, 0]),
    (0x045D, [105, 0, 0, 0]),
    (0x045E, [117, 0, 0, 0]),
    (0x045F, [100, 0, 0, 0]),
    (0x1E02, [66, 0, 0, 0]),
    (0x1E03, [98, 0, 0, 0]),
    (0x1E0A, [68, 0, 0, 0]),
    (0x1E0B, [100, 0, 0, 0]),
    (0x1E1E, [70, 0, 0, 0]),
    (0x1E1F, [102, 0, 0, 0]),
    (0x1E40, [77, 0, 0, 0]),
    (0x1E41, [109, 0, 0, 0]),
    (0x1E56, [80, 0, 0, 0]),
    (0x1E57, [112, 0, 0, 0]),
    (0x1E60, [83, 0, 0, 0]),
    (0x1E61, [115, 0, 0, 0]),
    (0x1E6A, [84, 0, 0, 0]),
    (0x1E6B, [116, 0, 0, 0]),
    (0x1E80, [87, 0, 0, 0]),
    (0x1E81, [119, 0, 0, 0]),
    (0x1E82, [87, 0, 0, 0]),
    (0x1E83, [119, 0, 0, 0]),
    (0x1E84, [87, 0, 0, 0]),
    (0x1E85, [119, 0, 0, 0]),
    (0x1EF2, [89, 0, 0, 0]),
    (0x1EF3, [121, 0, 0, 0]),
    (0xFB00, [102, 102, 0, 0]),
    (0xFB01, [102, 105, 0, 0]),
    (0xFB02, [102, 108, 0, 0]),
    (0xFB05, [115, 116, 0, 0]),
    (0xFB06, [115, 116, 0, 0]),
];
