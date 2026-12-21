//! Core JSON helpers: read values by path, test whether a path exists, report
//! the JSON type at a path, pretty-print documents, plus small utilities for
//! pointer escaping, path enumeration, numeric sums, RFC 7396 merge patches
//! and validation.
//!
//! Paths accept both JSON Pointer syntax (RFC 6901: `/a/b/0`; the empty string
//! addresses the whole document) and dot notation (`a.b.0`). A path is treated
//! as a pointer when it is empty or starts with `/`; otherwise dots separate
//! keys. Dot-notation tokens are literal, so a key that itself contains a dot
//! must be addressed with pointer syntax (`/a.b`). Pointer tokens are
//! unescaped (`~1` -> `/`, `~0` -> `~`); any other `~` sequence makes the path
//! invalid. Array elements are addressed by a token made only of ASCII digits
//! (`-` never addresses an existing element).
//!
//! Malformed JSON, NULL/non-text arguments and unusable paths yield NULL
//! instead of an error, matching the other JSON modules.
//!
//! Path lookups scan the document text directly instead of building a
//! `serde_json::Value` tree: a single pass validates the JSON (with the same
//! grammar and nesting limit serde_json enforces) while following the path, so
//! `json_get`/`json_has`/`json_type_of`/`json_sum` allocate nothing until the
//! final value is materialized.
//!
//! Long runs inside strings and whitespace gaps are skipped with a
//! vectorized byte search: AVX2 on x86_64 (runtime-detected) and portable
//! 8-byte SWAR arithmetic everywhere else. `json_paths` likewise builds a
//! flat span arena instead of a `Value` tree.

use crate::util::flags;
use rusqlite::types::Value as SqlValue;
use rusqlite::{functions::Context, Connection, Result};
use serde_json::map::Entry;
use serde_json::{Map, Value};
use std::borrow::Cow;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("json_get", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(ptr)) => get_path(doc, ptr),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_has", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(ptr)) => has_path(doc, ptr),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_type_of", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(ptr)) => type_at(doc, ptr),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_format", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(pretty))
    })?;
    db.create_scalar_function("json_pointer_escape", 1, flags(), |ctx| {
        Ok(text(ctx, 0).map(escape_pointer))
    })?;
    db.create_scalar_function("json_pointer_unescape", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(unescape_pointer))
    })?;
    db.create_scalar_function("json_paths", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(paths))
    })?;
    db.create_scalar_function("json_sum", 2, flags(), |ctx| {
        let sum: Option<SqlValue> = match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(ptr)) => sum_at(doc, ptr),
            _ => None,
        };
        Ok(sum)
    })?;
    db.create_scalar_function("json_merge_patch", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(a), Some(b)) => merge_patch_json(a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_valid_or_null", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(valid_or_null))
    })?;
    Ok(())
}

/// Reads a TEXT argument by reference, turning NULL or non-text values into
/// `None`. Borrowing avoids copying the document on every call.
fn text<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a str> {
    ctx.get_raw(i).as_str_or_null().ok().flatten()
}

/// Parses a JSON document, mapping syntax errors to `None`.
fn parse(doc: &str) -> Option<Value> {
    serde_json::from_str(doc).ok()
}

// ---------------------------------------------------------------------------
// Raw scanning: validate and follow a path without building a value tree
// ---------------------------------------------------------------------------

/// Byte range of a JSON value inside the document.
type Span = (usize, usize);

// ---------------------------------------------------------------------------
// Vectorized byte search: AVX2 on x86_64, portable SWAR elsewhere
// ---------------------------------------------------------------------------
//
// The scanner only ever hunts for a handful of ASCII bytes:
//
// * inside a string: `"`, `\` and control bytes (`< 0x20`);
// * outside a string: the first non-whitespace byte.
//
// Both are "find the first byte matching a mask" problems, so each has one
// AVX2 implementation (32 bytes per iteration, runtime-detected) and one
// portable SWAR implementation (8 bytes per iteration of plain `u64`
// arithmetic). Every slice goes through `get`, so nothing reads past the end
// of the input and no input can panic.

/// `true` when AVX2 is available. `is_x86_feature_detected!` caches the CPU
/// check, so repeated calls are just a relaxed atomic load.
#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_available() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

/// High bit of every byte lane of `v` that is zero.
///
/// This is the classic SWAR `haszero` trick: a zero lane borrows from the lane
/// above it, and borrows only propagate towards more significant bytes, so the
/// lowest set bit always belongs to a real zero lane. Higher lanes may be
/// false positives, but callers only ever look at the first hit.
#[inline]
const fn zero_lanes(v: u64) -> u64 {
    v.wrapping_sub(0x0101_0101_0101_0101) & !v & 0x8080_8080_8080_8080
}

/// High bit of every byte lane that is `"`, `\` or a control byte.
#[inline]
const fn string_special_lanes(word: u64) -> u64 {
    let quote = zero_lanes(word ^ 0x2222_2222_2222_2222);
    let escape = zero_lanes(word ^ 0x5c5c_5c5c_5c5c_5c5c);
    // `byte & 0xE0 == 0` holds exactly for bytes below 0x20.
    let control = zero_lanes(word & 0xe0e0_e0e0_e0e0_e0e0);
    quote | escape | control
}

/// First byte at or after `from` that is `"`, `\` or a control byte, or
/// `b.len()` when there is none.
#[inline]
fn find_string_special(b: &[u8], from: usize) -> usize {
    let mut i = from.min(b.len());
    // One SWAR word covers most object keys and short strings, so the SIMD
    // constant setup is only paid when there is at least a full word of
    // ordinary characters ahead.
    if let Some(bytes) = b.get(i..i + 8) {
        if let Ok(word) = <[u8; 8]>::try_from(bytes) {
            let lanes = string_special_lanes(u64::from_le_bytes(word));
            if lanes != 0 {
                return i + (lanes.trailing_zeros() / 8) as usize;
            }
            i += 8;
        }
    } else {
        return find_string_special_swar(b, i);
    }
    #[cfg(target_arch = "x86_64")]
    if avx2_available() {
        // SAFETY: AVX2 support was just detected at runtime; the loads inside
        // are bounds-checked against the slice length.
        return unsafe { find_string_special_avx2(b, i) };
    }
    find_string_special_swar(b, i)
}

/// Portable 8-bytes-at-a-time fallback of [`find_string_special`].
fn find_string_special_swar(b: &[u8], from: usize) -> usize {
    let mut i = from.min(b.len());
    while let Some(bytes) = b.get(i..i + 8) {
        let Ok(word) = <[u8; 8]>::try_from(bytes) else {
            break;
        };
        let lanes = string_special_lanes(u64::from_le_bytes(word));
        if lanes != 0 {
            return i + (lanes.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while let Some(&c) = b.get(i) {
        if matches!(c, b'"' | b'\\' | 0x00..=0x1f) {
            return i;
        }
        i += 1;
    }
    b.len()
}

/// AVX2 version of [`find_string_special`]: 32 bytes per iteration.
///
/// # Safety
/// The caller must ensure AVX2 is available on this CPU (checked with
/// `is_x86_feature_detected!`); all loads are bounds-checked regardless.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_string_special_avx2(b: &[u8], from: usize) -> usize {
    use std::arch::x86_64::*;
    let len = b.len();
    let mut i = from.min(len);
    let quote = _mm256_set1_epi8(b'"' as i8);
    let escape = _mm256_set1_epi8(b'\\' as i8);
    let high = _mm256_set1_epi8(0xe0u8 as i8);
    let zero = _mm256_setzero_si256();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len` keeps the unaligned 32-byte load in bounds;
        // the caller guarantees AVX2 support for the intrinsics.
        let chunk = unsafe { _mm256_loadu_si256(b.as_ptr().add(i).cast::<__m256i>()) };
        let quote_hit = _mm256_cmpeq_epi8(chunk, quote);
        let escape_hit = _mm256_cmpeq_epi8(chunk, escape);
        let control_hit = _mm256_cmpeq_epi8(_mm256_and_si256(chunk, high), zero);
        let hits = _mm256_or_si256(_mm256_or_si256(quote_hit, escape_hit), control_hit);
        let mask = _mm256_movemask_epi8(hits) as u32;
        if mask != 0 {
            return i + mask.trailing_zeros() as usize;
        }
        i += 32;
    }
    // Fewer than 32 bytes left: finish with the portable word loop.
    //
    // An overlapping tail load (reloading the last 32 bytes and masking out the
    // scanned positions) was implemented and measured at 1.005x -- no gain,
    // because this function is re-entered for every escape and the scalar tail
    // is only a few bytes -- so it was removed again.
    find_string_special_swar(b, i)
}


/// Whitespace as defined by RFC 8259, skipped in 32-byte chunks when the CPU
/// supports AVX2. The common case (no whitespace at all) stays one branch,
/// and short runs (a space after `:`, one indent level) stay in the tight
/// scalar loop: measured on this code, AVX2 only wins from runs of eight
/// bytes on.
fn skip_ws(b: &[u8], from: usize) -> usize {
    if !matches!(b.get(from), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        return from;
    }
    // A word-at-a-time classifier for short runs was tried here and measured
    // at 0.76-0.92x against the previous build: a few spaces between tokens
    // are cheaper to step over than to classify with a 64-bit mask, so it was
    // removed.
    #[cfg(target_arch = "x86_64")]
    if matches!(b.get(from + 7), Some(b' ' | b'\t' | b'\n' | b'\r')) && avx2_available() {
        // SAFETY: AVX2 support was just detected at runtime; loads inside are
        // bounds-checked against the slice length.
        return unsafe { skip_ws_avx2(b, from) };
    }
    let mut i = from;
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// AVX2 version of [`skip_ws`]: returns the first index at or after `from`
/// whose byte is not space, tab, newline or carriage return.
///
/// # Safety
/// The caller must ensure AVX2 is available on this CPU (checked with
/// `is_x86_feature_detected!`); all loads are bounds-checked regardless.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn skip_ws_avx2(b: &[u8], from: usize) -> usize {
    use std::arch::x86_64::*;
    let len = b.len();
    let mut i = from.min(len);
    let space = _mm256_set1_epi8(b' ' as i8);
    let tab = _mm256_set1_epi8(b'\t' as i8);
    let newline = _mm256_set1_epi8(b'\n' as i8);
    let cr = _mm256_set1_epi8(b'\r' as i8);
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len` keeps the unaligned 32-byte load in bounds;
        // the caller guarantees AVX2 support for the intrinsics.
        let chunk = unsafe { _mm256_loadu_si256(b.as_ptr().add(i).cast::<__m256i>()) };
        let ws = _mm256_or_si256(
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, space),
                _mm256_cmpeq_epi8(chunk, tab),
            ),
            _mm256_or_si256(
                _mm256_cmpeq_epi8(chunk, newline),
                _mm256_cmpeq_epi8(chunk, cr),
            ),
        );
        // Exactly 32 lanes, so inverting the 32-bit mask is exact.
        let non_ws = !(_mm256_movemask_epi8(ws) as u32);
        if non_ws != 0 {
            return i + non_ws.trailing_zeros() as usize;
        }
        i += 32;
    }
    while matches!(b.get(i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        i += 1;
    }
    i
}

/// Iterator over path tokens. Dot-notation tokens borrow from the path;
/// pointer tokens are `~`-unescaped (and allocated) only when they contain an
/// escape, so the common case stays allocation-free.
#[derive(Clone)]
struct Tokens<'a> {
    parts: Option<std::str::Split<'a, char>>,
    pointer: bool,
}

impl<'a> Tokens<'a> {
    /// Splits `path` into tokens, rejecting invalid RFC 6901 escapes up front.
    fn new(path: &'a str) -> Option<Self> {
        if path.is_empty() {
            return Some(Tokens::empty());
        }
        if let Some(rest) = path.strip_prefix('/') {
            let bytes = rest.as_bytes();
            let mut k = 0;
            while k < bytes.len() {
                if bytes[k] == b'~' {
                    match bytes.get(k + 1) {
                        Some(b'0' | b'1') => k += 2,
                        _ => return None,
                    }
                } else {
                    k += 1;
                }
            }
            Some(Tokens {
                parts: Some(rest.split('/')),
                pointer: true,
            })
        } else {
            Some(Tokens {
                parts: Some(path.split('.')),
                pointer: false,
            })
        }
    }

    /// No tokens: addresses the whole document.
    const fn empty() -> Self {
        Tokens {
            parts: None,
            pointer: false,
        }
    }
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Cow<'a, str>;

    fn next(&mut self) -> Option<Cow<'a, str>> {
        let raw = self.parts.as_mut()?.next()?;
        if self.pointer {
            // `new` already validated the escapes, so unescaping cannot fail.
            unescape_pointer_token(raw)
        } else {
            Some(Cow::Borrowed(raw))
        }
    }
}

/// Decodes one JSON Pointer token (`~1` -> `/`, `~0` -> `~`). Any other
/// escape, or a trailing `~`, is invalid per RFC 6901. Borrows when the token
/// contains no escape.
fn unescape_pointer_token(raw: &str) -> Option<Cow<'_, str>> {
    if !raw.contains('~') {
        return Some(Cow::Borrowed(raw));
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '~' => match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => return None,
            },
            other => out.push(other),
        }
    }
    Some(Cow::Owned(out))
}

/// Array index from a token: ASCII digits only. `-` and anything else never
/// address an existing element.
fn array_index(tok: &str) -> Option<usize> {
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tok.parse().ok()
}

/// Single-pass JSON scanner: validates the document exactly like
/// `serde_json::from_str::<Value>` would while following a path, so nothing is
/// parsed twice and no value tree is built.
struct Scanner<'a> {
    b: &'a [u8],
    i: usize,
    /// Mirrors serde_json's recursion budget (`remaining_depth` starts at 128).
    depth: u8,
}

impl<'a> Scanner<'a> {
    fn new(doc: &'a str) -> Self {
        Scanner {
            b: doc.as_bytes(),
            i: 0,
            depth: 128,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn ws(&mut self) {
        self.i = skip_ws(self.b, self.i);
    }

    /// Enters a container, mirroring serde_json's recursion accounting.
    fn enter(&mut self) -> std::result::Result<(), ()> {
        self.depth = self.depth.saturating_sub(1);
        if self.depth == 0 {
            Err(())
        } else {
            Ok(())
        }
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_add(1);
    }

    /// Validates one JSON value. `Ok(Some(span))` is the value the remaining
    /// path resolves to (for duplicate object members the last one wins,
    /// matching the map serde_json builds); `Ok(None)` is a valid document
    /// with a missing path.
    fn value(&mut self, mut tokens: Tokens<'_>) -> std::result::Result<Option<Span>, ()> {
        self.ws();
        let start = self.i;
        let tok = tokens.next();
        let span = match self.peek().ok_or(())? {
            b'n' => {
                self.literal(b"null")?;
                Some((start, self.i))
            }
            b't' => {
                self.literal(b"true")?;
                Some((start, self.i))
            }
            b'f' => {
                self.literal(b"false")?;
                Some((start, self.i))
            }
            b'"' => {
                self.string()?;
                Some((start, self.i))
            }
            b'-' | b'0'..=b'9' => {
                self.number()?;
                Some((start, self.i))
            }
            b'[' => return self.array(tokens, tok, start),
            b'{' => return self.object(tokens, tok, start),
            _ => return Err(()),
        };
        Ok(if tok.is_none() { span } else { None })
    }

    /// Validates one JSON value without tracking spans or path tokens. Every
    /// value the path does not resolve to goes through here, so the hot skip
    /// path carries no token or span bookkeeping.
    fn skip_value(&mut self) -> std::result::Result<(), ()> {
        self.ws();
        match self.peek().ok_or(())? {
            b'n' => self.literal(b"null"),
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'"' => self.string(),
            b'-' | b'0'..=b'9' => self.number(),
            b'[' => self.skip_array(),
            b'{' => self.skip_object(),
            _ => Err(()),
        }
    }

    fn skip_array(&mut self) -> std::result::Result<(), ()> {
        self.enter()?;
        self.i += 1; // '['
        self.ws();
        if self.peek() == Some(b']') {
            self.i += 1;
        } else {
            loop {
                self.skip_value()?;
                self.ws();
                match self.peek().ok_or(())? {
                    b',' => self.i += 1,
                    b']' => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.leave();
        Ok(())
    }

    fn skip_object(&mut self) -> std::result::Result<(), ()> {
        self.enter()?;
        self.i += 1; // '{'
        self.ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
        } else {
            loop {
                self.ws();
                self.string()?;
                self.ws();
                if self.peek() != Some(b':') {
                    return Err(());
                }
                self.i += 1;
                self.skip_value()?;
                self.ws();
                match self.peek().ok_or(())? {
                    b',' => self.i += 1,
                    b'}' => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.leave();
        Ok(())
    }

    fn array(
        &mut self,
        rest: Tokens<'_>,
        tok: Option<Cow<'_, str>>,
        start: usize,
    ) -> std::result::Result<Option<Span>, ()> {
        self.enter()?;
        self.i += 1; // '['
        self.ws();
        let is_target = tok.is_none();
        let want = tok.as_deref().and_then(array_index);
        let mut found = None;
        if self.peek() == Some(b']') {
            self.i += 1;
        } else {
            let mut idx: usize = 0;
            loop {
                if want == Some(idx) {
                    found = self.value(rest.clone())?;
                } else {
                    self.skip_value()?;
                }
                idx = idx.saturating_add(1);
                self.ws();
                match self.peek().ok_or(())? {
                    b',' => self.i += 1,
                    b']' => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.leave();
        Ok(if is_target {
            Some((start, self.i))
        } else {
            found
        })
    }

    fn object(
        &mut self,
        rest: Tokens<'_>,
        tok: Option<Cow<'_, str>>,
        start: usize,
    ) -> std::result::Result<Option<Span>, ()> {
        self.enter()?;
        self.i += 1; // '{'
        self.ws();
        let is_target = tok.is_none();
        let mut found = None;
        if self.peek() == Some(b'}') {
            self.i += 1;
        } else {
            loop {
                self.ws();
                let key_start = self.i;
                self.string()?;
                let key_end = self.i;
                self.ws();
                if self.peek() != Some(b':') {
                    return Err(());
                }
                self.i += 1;
                self.ws();
                match &tok {
                    Some(t) if key_matches(self.b, key_start, key_end, t) => {
                        // Keep scanning: a later duplicate key overrides this.
                        found = self.value(rest.clone())?;
                    }
                    _ => {
                        self.skip_value()?;
                    }
                }
                self.ws();
                match self.peek().ok_or(())? {
                    b',' => self.i += 1,
                    b'}' => {
                        self.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.leave();
        Ok(if is_target {
            Some((start, self.i))
        } else {
            found
        })
    }

    fn literal(&mut self, word: &[u8]) -> std::result::Result<(), ()> {
        match self.b.get(self.i..) {
            Some(rest) if rest.starts_with(word) => {
                self.i += word.len();
                Ok(())
            }
            _ => Err(()),
        }
    }

    /// Validates a JSON string, including escape syntax and surrogate pairing
    /// (serde_json rejects lone surrogates when deserializing into `Value`).
    /// Runs of ordinary characters are skipped with the vectorized search
    /// instead of one branch per byte.
    /// Validates a JSON string, including escape syntax and surrogate pairing
    /// (serde_json rejects lone surrogates when deserializing into `Value`).
    /// Runs of ordinary characters are skipped with the vectorized search
    /// instead of one branch per byte.
    ///
    /// A prefix-parity (simdjson S2 style) single-pass variant was implemented
    /// and measured at 1.17x on escape-heavy JSON across nine runs (min 1.15,
    /// median 1.18, max 1.36) -- below the 1.3x bar -- so it was removed. The
    /// measurement is kept here for the record.
    fn string(&mut self) -> std::result::Result<(), ()> {
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.i += 1;
        loop {
            self.i = find_string_special(self.b, self.i);
            match self.b.get(self.i).copied().ok_or(())? {
                b'"' => {
                    self.i += 1;
                    return Ok(());
                }
                b'\\' => {
                    let esc = self.b.get(self.i + 1).copied().ok_or(())?;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => self.i += 2,
                        b'u' => {
                            self.i += 2;
                            let first = self.hex4()?;
                            if (0xDC00..=0xDFFF).contains(&first) {
                                return Err(());
                            }
                            if (0xD800..=0xDBFF).contains(&first) {
                                // A leading surrogate must be followed by a
                                // `\uXXXX` trailing surrogate.
                                if self.b.get(self.i) != Some(&b'\\')
                                    || self.b.get(self.i + 1) != Some(&b'u')
                                {
                                    return Err(());
                                }
                                self.i += 2;
                                let second = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return Err(());
                                }
                            }
                        }
                        _ => return Err(()),
                    }
                }
                // The search only stops at `"`, `\` or a control byte, and
                // the first two are handled above.
                _ => return Err(()),
            }
        }
    }

    /// Four hex digits of a `\u` escape.
    fn hex4(&mut self) -> std::result::Result<u16, ()> {
        hex4_at(self.b, &mut self.i).ok_or(())
    }

    /// Validates a JSON number.
    fn number(&mut self) -> std::result::Result<(), ()> {
        scan_number(self.b, &mut self.i).ok_or(())
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Four hex digits starting at `i`, advancing past them.
fn hex4_at(b: &[u8], i: &mut usize) -> Option<u16> {
    let end = i.checked_add(4)?;
    let chunk = b.get(*i..end)?;
    let mut v: u16 = 0;
    for &c in chunk {
        v = (v << 4) | hex_val(c)? as u16;
    }
    *i = end;
    Some(v)
}

/// Validates a JSON number starting at `i`, advancing past it. The
/// plain-integer fast path cannot overflow, so only risky tokens are checked
/// against serde_json's own parser (it rejects numbers that overflow to
/// infinity).
fn scan_number(b: &[u8], i: &mut usize) -> Option<()> {
    let start = *i;
    if b.get(*i) == Some(&b'-') {
        *i += 1;
    }
    match b.get(*i).copied()? {
        b'0' => {
            *i += 1;
            if matches!(b.get(*i), Some(b'0'..=b'9')) {
                return None;
            }
        }
        b'1'..=b'9' => {
            *i += 1;
            while matches!(b.get(*i), Some(b'0'..=b'9')) {
                *i += 1;
            }
        }
        _ => return None,
    }
    let sign = usize::from(b.get(start) == Some(&b'-'));
    let mut risky = *i - start - sign > 19;
    if b.get(*i) == Some(&b'.') {
        risky = true;
        *i += 1;
        if !matches!(b.get(*i), Some(b'0'..=b'9')) {
            return None;
        }
        while matches!(b.get(*i), Some(b'0'..=b'9')) {
            *i += 1;
        }
    }
    if matches!(b.get(*i), Some(b'e' | b'E')) {
        risky = true;
        *i += 1;
        if matches!(b.get(*i), Some(b'+' | b'-')) {
            *i += 1;
        }
        if !matches!(b.get(*i), Some(b'0'..=b'9')) {
            return None;
        }
        while matches!(b.get(*i), Some(b'0'..=b'9')) {
            *i += 1;
        }
    }
    if risky {
        let token = std::str::from_utf8(b.get(start..*i)?).ok()?;
        serde_json::from_str::<serde_json::Number>(token).ok()?;
    }
    Some(())
}

/// Compares an object key (the quoted span `b[start..end]`) with a path token.
fn key_matches(b: &[u8], start: usize, end: usize, tok: &str) -> bool {
    let Some(inner) = b.get(start + 1..end.saturating_sub(1)) else {
        return false;
    };
    if !inner.contains(&b'\\') {
        return inner == tok.as_bytes();
    }
    // Escaped keys are rare: decode them exactly like serde_json would.
    std::str::from_utf8(&b[start..end])
        .ok()
        .and_then(|raw| serde_json::from_str::<String>(raw).ok())
        .is_some_and(|key| key == tok)
}

/// Scans `doc` once, following `ptr`. `None` when the document is malformed or
/// the path is unusable; `Some(None)` when the document is valid but the path
/// is missing.
fn scan(doc: &str, ptr: &str) -> Option<Option<Span>> {
    let tokens = Tokens::new(ptr)?;
    let mut sc = Scanner::new(doc);
    sc.ws();
    let span = sc.value(tokens).ok()?;
    sc.ws();
    if sc.i != sc.b.len() {
        return None;
    }
    Some(span)
}

/// Validates a whole document with the same grammar and nesting limit as
/// `serde_json::from_str::<Value>`, without the path-token machinery.
fn validate(doc: &str) -> bool {
    let mut sc = Scanner::new(doc);
    sc.ws();
    if sc.skip_value().is_err() {
        return false;
    }
    sc.ws();
    sc.i == sc.b.len()
}

// ---------------------------------------------------------------------------
// Value materialization
// ---------------------------------------------------------------------------

/// SQL text for the JSON value in `doc[start..end]`: strings are decoded,
/// every other value is re-serialized in compact form exactly like
/// `Value::to_string`.
fn materialize(doc: &str, start: usize, end: usize) -> Option<String> {
    let raw = doc.get(start..end)?;
    match raw.as_bytes().first().copied()? {
        b'"' => {
            let inner = raw.get(1..raw.len().checked_sub(1)?)?;
            if inner.as_bytes().contains(&b'\\') {
                serde_json::from_str::<String>(raw).ok()
            } else {
                Some(inner.to_string())
            }
        }
        b'n' => Some("null".to_string()),
        b't' => Some("true".to_string()),
        b'f' => Some("false".to_string()),
        _ => {
            // serde_json canonicalizes numbers (`1e2` -> `100.0`), so keep its
            // formatting except for plain integers, which round-trip exactly.
            if raw != "-0" && raw.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
                if let Ok(n) = raw.parse::<i64>() {
                    return Some(n.to_string());
                }
                if let Ok(n) = raw.parse::<u64>() {
                    return Some(n.to_string());
                }
            }
            serde_json::from_str::<Value>(raw)
                .ok()
                .map(|value| value.to_string())
        }
    }
}

/// JSON type name from the first byte of an already validated value.
fn type_name_at(first: u8) -> &'static str {
    match first {
        b'{' => "object",
        b'[' => "array",
        b'"' => "string",
        b't' | b'f' => "boolean",
        b'n' => "null",
        _ => "number",
    }
}

/// Value at `ptr` as SQL text: strings are returned raw, every other value in
/// its compact JSON form. A missing path is SQL NULL, while a JSON `null`
/// value is the text `null` (use [`has_path`] to tell them apart).
fn get_path(doc: &str, ptr: &str) -> Option<String> {
    let (start, end) = scan(doc, ptr)??;
    materialize(doc, start, end)
}

/// Whether the path exists. Invalid documents or paths yield `None` (NULL),
/// a valid document with a missing path yields `Some(false)`.
fn has_path(doc: &str, ptr: &str) -> Option<bool> {
    Some(scan(doc, ptr)?.is_some())
}

/// JSON type name at `ptr`, NULL when the path does not exist.
fn type_at(doc: &str, ptr: &str) -> Option<&'static str> {
    let (start, _) = scan(doc, ptr)??;
    doc.as_bytes().get(start).map(|&first| type_name_at(first))
}

// ---------------------------------------------------------------------------
// Formatting, enumeration, sums, merge patches and validation
// ---------------------------------------------------------------------------

/// Indented JSON (2 spaces), NULL for malformed input.
///
/// One pass over the input text: whitespace is skipped, tokens are copied
/// verbatim and containers are tracked on an explicit stack, so nesting never
/// recurses. Copied tokens re-parse to exactly the value serde_json would have
/// produced (strings keep their original escapes, numbers their original
/// spelling); object members keep document order, and duplicate keys still
/// resolve to the last member when the text is re-parsed. The nesting budget
/// is the same 128-level counter as [`Scanner`] (at most 127 containers).
fn pretty(doc: &str) -> Option<String> {
    let b = doc.as_bytes();
    // Pre-size the buffer so the formatter does not repeatedly reallocate.
    let mut out = String::with_capacity(doc.len().saturating_mul(2).max(32));
    // Closing byte of every open container; `depth` is the current nesting.
    // The 127 slots cover the whole recursion budget, so no heap stack is
    // needed (and deep input cannot exhaust the call stack).
    let mut stack = [0u8; 127];
    let mut depth = 0usize;
    let mut i = skip_ws(b, 0);

    'value: loop {
        i = skip_ws(b, i);
        match b.get(i).copied()? {
            open @ (b'{' | b'[') => {
                // Every container counts, even an empty one, exactly like
                // serde_json's recursion counter.
                if depth >= stack.len() {
                    return None;
                }
                let close = if open == b'{' { b'}' } else { b']' };
                i = skip_ws(b, i + 1);
                if b.get(i) == Some(&close) {
                    out.push_str(if open == b'{' { "{}" } else { "[]" });
                    i += 1;
                } else {
                    if let Some(slot) = stack.get_mut(depth) {
                        *slot = close;
                    }
                    depth += 1;
                    out.push(open as char);
                    out.push('\n');
                    push_indent(&mut out, depth);
                    if open == b'{' {
                        i = write_member_key(doc, i, &mut out)?;
                    }
                    continue 'value;
                }
            }
            b'"' => i = copy_string(doc, i, &mut out)?,
            b'n' => i = copy_literal(b, i, "null", &mut out)?,
            b't' => i = copy_literal(b, i, "true", &mut out)?,
            b'f' => i = copy_literal(b, i, "false", &mut out)?,
            b'-' | b'0'..=b'9' => i = copy_number(doc, i, &mut out)?,
            _ => return None,
        }

        // One value is complete: emit separators and closers until the next
        // value starts or the document ends.
        loop {
            if depth == 0 {
                i = skip_ws(b, i);
                return (i == b.len()).then_some(out);
            }
            let close = stack.get(depth - 1).copied()?;
            i = skip_ws(b, i);
            match b.get(i).copied()? {
                b',' => {
                    i += 1;
                    out.push_str(",\n");
                    push_indent(&mut out, depth);
                    if close == b'}' {
                        i = write_member_key(doc, i, &mut out)?;
                    }
                    continue 'value;
                }
                c if c == close => {
                    i += 1;
                    depth = depth.saturating_sub(1);
                    out.push('\n');
                    push_indent(&mut out, depth);
                    out.push(close as char);
                }
                _ => return None,
            }
        }
    }
}

/// Appends `level` levels of the two-space indent used by [`pretty`].
fn push_indent(out: &mut String, level: usize) {
    const PAD: &str = "                                                                ";
    let mut spaces = level.saturating_mul(2);
    while spaces > PAD.len() {
        out.push_str(PAD);
        spaces -= PAD.len();
    }
    if let Some(part) = PAD.get(..spaces) {
        out.push_str(part);
    }
}

/// Validates an object member key at `i`, copies it verbatim (escapes
/// included) and appends the `": "` separator.
fn write_member_key(doc: &str, i: usize, out: &mut String) -> Option<usize> {
    let b = doc.as_bytes();
    let i = copy_string(doc, skip_ws(b, i), out)?;
    let i = skip_ws(b, i);
    if b.get(i) != Some(&b':') {
        return None;
    }
    out.push_str(": ");
    Some(i + 1)
}

/// Validates one JSON string at `i` and copies its raw bytes (quotes and
/// escapes included) into `out`. Returns the index just past the closing
/// quote. Runs of ordinary characters are skipped with the vectorized search.
fn copy_string(doc: &str, mut i: usize, out: &mut String) -> Option<usize> {
    let b = doc.as_bytes();
    if b.get(i) != Some(&b'"') {
        return None;
    }
    out.push('"');
    i += 1;
    loop {
        let run = i;
        i = find_string_special(b, i);
        match b.get(i).copied()? {
            b'"' => {
                // `run..=i` ends at an ASCII delimiter, so it is a char
                // boundary; copy the whole plain string in one go.
                out.push_str(doc.get(run..i + 1)?);
                return Some(i + 1);
            }
            b'\\' => {
                // `run..i` ends at an ASCII delimiter, so it is a char boundary.
                out.push_str(doc.get(run..i)?);
                let esc_start = i;
                let esc = b.get(i + 1).copied()?;
                match esc {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => i += 2,
                    b'u' => {
                        i += 2;
                        let first = hex4_at(b, &mut i)?;
                        if (0xDC00..=0xDFFF).contains(&first) {
                            return None;
                        }
                        if (0xD800..=0xDBFF).contains(&first) {
                            // A leading surrogate must be followed by a
                            // `\uXXXX` trailing surrogate.
                            if b.get(i) != Some(&b'\\') || b.get(i + 1) != Some(&b'u') {
                                return None;
                            }
                            i += 2;
                            let second = hex4_at(b, &mut i)?;
                            if !(0xDC00..=0xDFFF).contains(&second) {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                }
                out.push_str(doc.get(esc_start..i)?);
            }
            // `find_string_special` only stops at `"`, `\` or a control byte,
            // and the first two are handled above.
            _ => return None,
        }
    }
}

/// Validates one JSON literal at `i` and appends `word` to `out`.
fn copy_literal(b: &[u8], i: usize, word: &str, out: &mut String) -> Option<usize> {
    if !b.get(i..)?.starts_with(word.as_bytes()) {
        return None;
    }
    out.push_str(word);
    Some(i + word.len())
}

/// Validates a JSON number at `i` and copies its token verbatim into `out`.
fn copy_number(doc: &str, i: usize, out: &mut String) -> Option<usize> {
    let mut end = i;
    scan_number(doc.as_bytes(), &mut end)?;
    out.push_str(doc.get(i..end)?);
    Some(end)
}

/// Escapes one key for embedding in a JSON Pointer (RFC 6901): `~` -> `~0`
/// first, then `/` -> `~1`.
fn escape_pointer(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    push_escaped(&mut out, key);
    out
}

/// Inverse of [`escape_pointer`]: `~0` -> `~`, `~1` -> `/`. NULL for any other
/// `~` sequence or a trailing `~`.
fn unescape_pointer(raw: &str) -> Option<String> {
    unescape_pointer_token(raw).map(Cow::into_owned)
}

/// Appends `key` with RFC 6901 escaping.
fn push_escaped(out: &mut String, key: &str) {
    if !key.bytes().any(|b| b == b'~' || b == b'/') {
        out.push_str(key);
        return;
    }
    for c in key.chars() {
        match c {
            '~' => out.push_str("~0"),
            '/' => out.push_str("~1"),
            other => out.push(other),
        }
    }
}

// ---------------------------------------------------------------------------
// Path enumeration: one scan into a flat span arena, no Value tree
// ---------------------------------------------------------------------------

/// Kind of a [`PathNode`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Scalar,
    Object,
    Array,
}

/// Sentinel for "no node" in the arena links.
const NO_NODE: usize = usize::MAX;

/// One JSON value in the flat arena built by [`paths`]: its raw key span when
/// it is an object member, plus links to its first child and next sibling.
/// Children are chained through `next_sibling`, so the arena stays one `Vec`
/// and every subtree is addressed by index.
struct PathNode {
    key_start: usize,
    key_end: usize,
    first_child: usize,
    next_sibling: usize,
    kind: NodeKind,
}

impl PathNode {
    const fn new(kind: NodeKind) -> Self {
        PathNode {
            key_start: 0,
            key_end: 0,
            first_child: NO_NODE,
            next_sibling: NO_NODE,
            kind,
        }
    }
}

/// Single-pass builder for the [`PathNode`] arena. It shares the validation
/// code with the lookup scanner, so malformed documents are rejected exactly
/// like `serde_json::from_str::<Value>` would reject them.
struct PathTree<'a> {
    sc: Scanner<'a>,
    nodes: Vec<PathNode>,
}

impl<'a> PathTree<'a> {
    fn new(doc: &'a str) -> Self {
        PathTree {
            sc: Scanner::new(doc),
            // Compact JSON averages well over 16 bytes per value; the Vec
            // grows geometrically if the estimate is low.
            nodes: Vec::with_capacity(doc.len() / 16),
        }
    }

    /// Appends `child` to `parent`'s child list, `last` being the current last
    /// child (`NO_NODE` when the list is empty). All indices come from
    /// `self.nodes.len()`, so failed lookups simply cannot happen; `get_mut`
    /// keeps the function panic-free anyway.
    fn attach(&mut self, parent: usize, last: &mut usize, child: usize) {
        if *last == NO_NODE {
            if let Some(node) = self.nodes.get_mut(parent) {
                node.first_child = child;
            }
        } else if let Some(node) = self.nodes.get_mut(*last) {
            node.next_sibling = child;
        }
        *last = child;
    }

    /// Parses one value, appending its subtree to the arena, and returns the
    /// node index.
    fn value(&mut self) -> std::result::Result<usize, ()> {
        self.sc.ws();
        let idx = self.nodes.len();
        match self.sc.peek().ok_or(())? {
            b'{' => {
                self.nodes.push(PathNode::new(NodeKind::Object));
                self.object(idx)?;
            }
            b'[' => {
                self.nodes.push(PathNode::new(NodeKind::Array));
                self.array(idx)?;
            }
            b'"' => {
                self.nodes.push(PathNode::new(NodeKind::Scalar));
                self.sc.string()?;
            }
            b'n' => {
                self.nodes.push(PathNode::new(NodeKind::Scalar));
                self.sc.literal(b"null")?;
            }
            b't' => {
                self.nodes.push(PathNode::new(NodeKind::Scalar));
                self.sc.literal(b"true")?;
            }
            b'f' => {
                self.nodes.push(PathNode::new(NodeKind::Scalar));
                self.sc.literal(b"false")?;
            }
            b'-' | b'0'..=b'9' => {
                self.nodes.push(PathNode::new(NodeKind::Scalar));
                self.sc.number()?;
            }
            _ => return Err(()),
        }
        Ok(idx)
    }

    fn object(&mut self, idx: usize) -> std::result::Result<(), ()> {
        self.sc.enter()?;
        self.sc.i += 1; // '{'
        self.sc.ws();
        let mut last = NO_NODE;
        if self.sc.peek() == Some(b'}') {
            self.sc.i += 1;
        } else {
            loop {
                self.sc.ws();
                let key_start = self.sc.i;
                self.sc.string()?;
                let key_end = self.sc.i;
                self.sc.ws();
                if self.sc.peek() != Some(b':') {
                    return Err(());
                }
                self.sc.i += 1;
                self.sc.ws();
                let child = self.value()?;
                if let Some(node) = self.nodes.get_mut(child) {
                    node.key_start = key_start;
                    node.key_end = key_end;
                }
                self.attach(idx, &mut last, child);
                self.sc.ws();
                match self.sc.peek().ok_or(())? {
                    b',' => self.sc.i += 1,
                    b'}' => {
                        self.sc.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.sc.leave();
        Ok(())
    }

    fn array(&mut self, idx: usize) -> std::result::Result<(), ()> {
        self.sc.enter()?;
        self.sc.i += 1; // '['
        self.sc.ws();
        let mut last = NO_NODE;
        if self.sc.peek() == Some(b']') {
            self.sc.i += 1;
        } else {
            loop {
                let child = self.value()?;
                self.attach(idx, &mut last, child);
                self.sc.ws();
                match self.sc.peek().ok_or(())? {
                    b',' => self.sc.i += 1,
                    b']' => {
                        self.sc.i += 1;
                        break;
                    }
                    _ => return Err(()),
                }
            }
        }
        self.sc.leave();
        Ok(())
    }
}

/// Decoded key of an object member: borrowed while the raw key has no escape,
/// otherwise decoded exactly like serde_json. The document is already
/// validated, so a decode error is impossible input; `None` keeps it
/// panic-free.
fn decoded_key<'a>(doc: &'a str, node: &PathNode) -> Option<Cow<'a, str>> {
    let raw = doc.get(node.key_start..node.key_end)?;
    let inner = raw.get(1..raw.len().checked_sub(1)?)?;
    if !inner.as_bytes().contains(&b'\\') {
        return Some(Cow::Borrowed(inner));
    }
    serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
}

/// Every node path in pre-order (containers included, root excluded) written
/// as JSON Pointers and joined with `|`. Empty text means the document has no
/// children. Note that a `|` inside a key makes the joined form ambiguous.
///
/// One scan builds a flat arena of spans; no `serde_json::Value` tree and no
/// per-node `String` is allocated. Object members are emitted in sorted key
/// order with duplicate keys resolved to the last member, exactly matching
/// the `BTreeMap` inside `serde_json::Map`.
fn paths(doc: &str) -> Option<String> {
    let mut tree = PathTree::new(doc);
    tree.sc.ws();
    let root = tree.value().ok()?;
    tree.sc.ws();
    if tree.sc.i != tree.sc.b.len() {
        return None;
    }
    // The joined pointer text is usually larger than the document itself.
    let mut out = String::with_capacity(doc.len());
    let mut path = String::with_capacity(32);
    // Reused stack of (decoded key, node) member lists, one range per open
    // object, so emitting allocates nothing per object.
    let mut scratch: Vec<(Cow<'_, str>, usize)> = Vec::with_capacity(16);
    emit_paths(doc, &tree.nodes, root, &mut scratch, &mut path, &mut out).ok()?;
    Some(out)
}

/// Emits `parent`'s descendants in pre-order into `out`. Recursion depth is
/// bounded by the scanner's nesting limit (128), so the stack cannot overflow.
fn emit_paths<'a>(
    doc: &'a str,
    nodes: &[PathNode],
    parent: usize,
    scratch: &mut Vec<(Cow<'a, str>, usize)>,
    path: &mut String,
    out: &mut String,
) -> std::result::Result<(), ()> {
    let node = nodes.get(parent).ok_or(())?;
    match node.kind {
        NodeKind::Scalar => Ok(()),
        NodeKind::Array => {
            let mut child = node.first_child;
            let mut index = IndexDigits::new();
            while child != NO_NODE {
                let len = path.len();
                path.push('/');
                index.next(path);
                push_path(out, path);
                let entry = nodes.get(child).ok_or(())?;
                // Scalars have no descendants: skip the recursive call.
                if entry.kind != NodeKind::Scalar {
                    emit_paths(doc, nodes, child, scratch, path, out)?;
                }
                path.truncate(len);
                child = entry.next_sibling;
            }
            Ok(())
        }
        NodeKind::Object => {
            let mark = scratch.len();
            let mut child = node.first_child;
            while child != NO_NODE {
                let entry = nodes.get(child).ok_or(())?;
                scratch.push((decoded_key(doc, entry).ok_or(())?, child));
                child = entry.next_sibling;
            }
            if let Some(members) = scratch.get_mut(mark..) {
                members.sort_by(|a, b| a.0.cmp(&b.0));
            }
            let mut k = mark;
            while k < scratch.len() {
                // Duplicate keys collapse like BTreeMap::insert: keep the last.
                let mut last = k;
                while last + 1 < scratch.len() && scratch[last + 1].0 == scratch[k].0 {
                    last += 1;
                }
                let len = path.len();
                path.push('/');
                if let Some((key, _)) = scratch.get(last) {
                    push_escaped(path, key);
                }
                push_path(out, path);
                let child = scratch.get(last).map(|member| member.1).ok_or(())?;
                // Scalars have no descendants: skip the recursive call.
                if !nodes.get(child).is_some_and(|n| n.kind == NodeKind::Scalar) {
                    emit_paths(doc, nodes, child, scratch, path, out)?;
                }
                path.truncate(len);
                k = last + 1;
            }
            scratch.truncate(mark);
            Ok(())
        }
    }
}

/// Appends `path` to the `|`-joined output. Paths are never empty (they always
/// start with `/`), so `out.is_empty()` identifies the first element.
fn push_path(out: &mut String, path: &str) {
    if !out.is_empty() {
        out.push('|');
    }
    out.push_str(path);
}

/// Decimal counter for array indices. Each array in [`emit_paths`] owns one:
/// the token is formatted once and then incremented in place, so emitting an
/// element costs a digit bump instead of a division.
struct IndexDigits {
    buf: [u8; 20],
    start: usize,
    end: usize,
    started: bool,
}

impl IndexDigits {
    const fn new() -> Self {
        IndexDigits {
            buf: [b'0'; 20],
            start: 19,
            end: 20,
            started: false,
        }
    }

    /// Appends the next index to `path`.
    fn next(&mut self, path: &mut String) {
        if self.started {
            self.bump();
        } else {
            self.started = true;
        }
        if let Ok(digits) = std::str::from_utf8(&self.buf[self.start..self.end]) {
            path.push_str(digits);
        }
    }

    /// Adds one to the decimal token, carrying towards the left.
    fn bump(&mut self) {
        let mut k = self.end;
        loop {
            k -= 1;
            if self.buf[k] != b'9' {
                self.buf[k] += 1;
                return;
            }
            self.buf[k] = b'0';
            if k == self.start {
                if self.start == 0 {
                    // Unreachable for documents that fit in memory (a path
                    // index has at most 19 digits), but never underflow.
                    return;
                }
                self.start -= 1;
                self.buf[self.start] = b'1';
                return;
            }
        }
    }
}

/// Sum of the numeric array at `ptr`. NULL when the path is missing, is not an
/// array, or the array contains a non-number. Empty arrays sum to 0.
fn sum_at(doc: &str, ptr: &str) -> Option<SqlValue> {
    let (start, end) = scan(doc, ptr)??;
    sum_array_text(doc.get(start..end)?)
}

/// One element of a numerically summed array.
enum Exact {
    I64(i64),
    U64(u64),
}

/// Sums a validated JSON array of numbers without allocating. Integer tokens
/// that serde_json is guaranteed to store as integers are accumulated from
/// their digits directly; every other token is left to serde_json so the
/// result matches what `Value`-based summing produced.
fn sum_array_text(raw: &str) -> Option<SqlValue> {
    let b = raw.as_bytes();
    let mut i = skip_ws(b, 0);
    if b.get(i) != Some(&b'[') {
        return None;
    }
    i += 1;
    let mut int_sum: i128 = 0;
    let mut real_sum = 0.0f64;
    let mut has_real = false;
    loop {
        i = skip_ws(b, i);
        match b.get(i).copied()? {
            b']' => break,
            b',' => {
                i += 1;
                continue;
            }
            // Only numbers contribute; anything else makes the sum NULL.
            c if c == b'-' || c.is_ascii_digit() => {}
            _ => return None,
        }
        let start = i;
        let negative = b.get(i) == Some(&b'-');
        if negative {
            i += 1;
        }
        let mut acc: u64 = 0;
        let mut overflow = false;
        while let Some(d @ b'0'..=b'9') = b.get(i).copied() {
            match acc
                .checked_mul(10)
                .and_then(|v| v.checked_add((d - b'0') as u64))
            {
                Some(v) => acc = v,
                None => overflow = true,
            }
            i += 1;
        }
        let fractional = matches!(b.get(i).copied(), Some(b'.' | b'e' | b'E'));
        if fractional {
            while matches!(
                b.get(i).copied(),
                Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            ) {
                i += 1;
            }
        }
        let exact = if fractional || overflow {
            None
        } else if negative {
            match acc {
                // `-0` is stored as a float by serde_json.
                0 => None,
                n if n <= (i64::MAX as u64) + 1 => Some(Exact::I64((n as i64).wrapping_neg())),
                _ => None,
            }
        } else {
            Some(Exact::U64(acc))
        };
        match exact {
            Some(Exact::I64(v)) => int_sum += v as i128,
            Some(Exact::U64(v)) => int_sum += v as i128,
            None => {
                let token = raw.get(start..i)?;
                let number: serde_json::Number = serde_json::from_str(token).ok()?;
                if let Some(v) = number.as_i64() {
                    int_sum += v as i128;
                } else if let Some(v) = number.as_u64() {
                    int_sum += v as i128;
                } else {
                    let v = number.as_f64()?;
                    has_real = true;
                    real_sum += v;
                }
            }
        }
        i = skip_ws(b, i);
        match b.get(i).copied()? {
            b',' => i += 1,
            b']' => break,
            _ => return None,
        }
    }
    if has_real {
        Some(SqlValue::Real(int_sum as f64 + real_sum))
    } else {
        match i64::try_from(int_sum) {
            Ok(i) => Some(SqlValue::Integer(i)),
            Err(_) => Some(SqlValue::Real(int_sum as f64)),
        }
    }
}

/// RFC 7396 merge patch of two JSON documents.
fn merge_patch_json(a: &str, b: &str) -> Option<String> {
    let target = parse(a)?;
    let patch = parse(b)?;
    serde_json::to_string(&merge_patch(target, patch)).ok()
}

/// RFC 7396: objects merge recursively, `null` removes a member, and any
/// non-object patch replaces the target wholesale.
fn merge_patch(target: Value, patch: Value) -> Value {
    match patch {
        Value::Object(patch_map) => {
            let mut base = match target {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            for (key, patch_value) in patch_map {
                if patch_value.is_null() {
                    base.remove(&key);
                    continue;
                }
                // One lookup per key instead of remove + insert.
                match base.entry(key) {
                    Entry::Occupied(mut slot) => {
                        let old = std::mem::replace(slot.get_mut(), Value::Null);
                        slot.insert(merge_patch(old, patch_value));
                    }
                    Entry::Vacant(slot) => {
                        slot.insert(merge_patch(Value::Null, patch_value));
                    }
                }
            }
            Value::Object(base)
        }
        other => other,
    }
}

/// Returns the document unchanged when it is valid JSON, NULL otherwise.
/// Validation scans the text without building a value tree.
fn valid_or_null(doc: &str) -> Option<String> {
    if validate(doc) {
        Some(doc.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::register;
    use rusqlite::Connection;
    use serde_json::Value;

    /// Deterministic xorshift64 generator for the SIMD-vs-scalar checks.
    #[cfg(target_arch = "x86_64")]
    struct Rng(u64);

    #[cfg(target_arch = "x86_64")]
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// The AVX2 and SWAR string searches must agree on every input, including
    /// short strings, escapes, control bytes, multi-byte UTF-8 and empty
    /// tails. 10,000 pseudo-random cases with a fixed seed.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_and_swar_string_search_agree() {
        use super::{avx2_available, find_string_special_avx2, find_string_special_swar};
        if !avx2_available() {
            return;
        }
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let alphabet: &[u8] = b"abc{}[]:,\"\\ \t\n\x01\x1f\x7f\xc3\xa9";
        let mut bytes = Vec::new();
        for _ in 0..10_000 {
            let len = (rng.next() % 96) as usize;
            bytes.clear();
            for _ in 0..len {
                let k = (rng.next() % alphabet.len() as u64) as usize;
                if let Some(&c) = alphabet.get(k) {
                    bytes.push(c);
                }
            }
            let from = (rng.next() as usize) % (bytes.len() + 1);
            let scalar = find_string_special_swar(&bytes, from);
            // SAFETY: AVX2 availability was checked above.
            let vector = unsafe { find_string_special_avx2(&bytes, from) };
            assert_eq!(scalar, vector, "from={from} bytes={bytes:?}");
        }
    }

    /// Same contract for the whitespace skip.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_and_scalar_whitespace_skip_agree() {
        use super::{avx2_available, skip_ws_avx2};
        if !avx2_available() {
            return;
        }
        let mut rng = Rng(0x0123_4567_89ab_cdef);
        let alphabet: &[u8] = b" \t\n\r{}x\"0";
        let mut bytes = Vec::new();
        for _ in 0..10_000 {
            let len = (rng.next() % 96) as usize;
            bytes.clear();
            for _ in 0..len {
                let k = (rng.next() % alphabet.len() as u64) as usize;
                if let Some(&c) = alphabet.get(k) {
                    bytes.push(c);
                }
            }
            let from = (rng.next() as usize) % (bytes.len() + 1);
            let mut scalar = from;
            while matches!(
                bytes.get(scalar).copied(),
                Some(b' ' | b'\t' | b'\n' | b'\r')
            ) {
                scalar += 1;
            }
            // SAFETY: AVX2 availability was checked above.
            let vector = unsafe { skip_ws_avx2(&bytes, from) };
            assert_eq!(scalar, vector, "from={from} bytes={bytes:?}");
        }
    }

    fn setup() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory database");
        register(&db).expect("register json functions");
        db
    }

    fn text(db: &Connection, sql: &str) -> Option<String> {
        db.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    fn int(db: &Connection, sql: &str) -> Option<i64> {
        db.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    fn real(db: &Connection, sql: &str) -> Option<f64> {
        db.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    fn json(db: &Connection, sql: &str) -> Value {
        serde_json::from_str(&text(db, sql).expect(sql)).expect(sql)
    }

    #[test]
    fn get_has_and_type_of_handle_missing_invalid_and_non_text() {
        let db = setup();
        assert_eq!(
            text(&db, r#"SELECT json_get('{"a":{"b":[10,20]}}', 'a.b.1')"#).as_deref(),
            Some("20")
        );
        assert_eq!(
            text(&db, r#"SELECT json_get('{"a":{"b":[10,20]}}', '/a/b/1')"#).as_deref(),
            Some("20")
        );
        // Strings come back raw; a JSON null is the text "null".
        assert_eq!(
            text(&db, r#"SELECT json_get('{"s":"raw"}', 's')"#).as_deref(),
            Some("raw")
        );
        assert_eq!(
            text(&db, r#"SELECT json_get('{"n":null}', 'n')"#).as_deref(),
            Some("null")
        );
        // Missing path, malformed document, NULL and non-text pointer.
        assert_eq!(text(&db, r#"SELECT json_get('{"a":1}', 'missing')"#), None);
        assert_eq!(text(&db, "SELECT json_get('{oops', 'a')"), None);
        assert_eq!(text(&db, "SELECT json_get(NULL, 'a')"), None);
        assert_eq!(text(&db, r#"SELECT json_get('{"a":1}', 7)"#), None);

        assert_eq!(int(&db, r#"SELECT json_has('{"a":1}', 'a')"#), Some(1));
        assert_eq!(int(&db, r#"SELECT json_has('{"a":1}', 'b')"#), Some(0));
        assert_eq!(int(&db, "SELECT json_has('nope', 'a')"), None);

        assert_eq!(
            text(&db, r#"SELECT json_type_of('{"a":[1]}', 'a')"#).as_deref(),
            Some("array")
        );
        assert_eq!(
            text(&db, r#"SELECT json_type_of('{"a":null}', 'a')"#).as_deref(),
            Some("null")
        );
        assert_eq!(text(&db, r#"SELECT json_type_of('{"a":1}', 'b')"#), None);
    }

    #[test]
    fn dot_and_pointer_syntax_stay_unambiguous() {
        let db = setup();
        let doc = r#"{"a.b":1,"a":{"b":2},"x/y":3,"x~y":4,"arr":[5,6],"":9}"#;
        let get = |path: &str| text(&db, &format!("SELECT json_get('{}', '{}')", doc, path));

        // Dots split in dot notation; a pointer keeps "a.b" as one key.
        assert_eq!(get("a.b").as_deref(), Some("2"));
        assert_eq!(get("/a.b").as_deref(), Some("1"));
        // Dot tokens are literal; pointer tokens use ~1 / ~0 escapes.
        assert_eq!(get("x/y").as_deref(), Some("3"));
        assert_eq!(get("/x~1y").as_deref(), Some("3"));
        assert_eq!(get("x~y").as_deref(), Some("4"));
        assert_eq!(get("/x~0y").as_deref(), Some("4"));
        // Invalid pointer escape.
        assert_eq!(get("/x~2y"), None);
        // Array indices work in both syntaxes; "-" addresses nothing.
        assert_eq!(get("arr.0").as_deref(), Some("5"));
        assert_eq!(get("/arr/1").as_deref(), Some("6"));
        assert_eq!(get("arr.-"), None);
        // "/" is the empty key; "" is the whole document.
        assert_eq!(get("/"), Some("9".to_string()));
        assert_eq!(get("").map(|v| v.starts_with('{')), Some(true));
    }

    #[test]
    fn lookups_handle_edge_cases_without_a_value_tree() {
        let db = setup();
        // Escaped keys decode before matching.
        assert_eq!(
            text(&db, r#"SELECT json_get('{"a\u0062":1}', 'ab')"#).as_deref(),
            Some("1")
        );
        // Duplicate members: the last one wins, like serde_json's map.
        assert_eq!(
            text(&db, r#"SELECT json_get('{"a":1,"a":2}', 'a')"#).as_deref(),
            Some("2")
        );
        assert_eq!(
            text(&db, r#"SELECT json_get('{"a":{"b":1},"a":{}}', 'a.b')"#),
            None
        );
        // Leading zeros still address an index; junk never does.
        assert_eq!(
            text(&db, r#"SELECT json_get('[10,20]', '001')"#).as_deref(),
            Some("20")
        );
        assert_eq!(text(&db, r#"SELECT json_get('[10]', '+0')"#), None);
        // Numbers are canonicalized exactly like Value::to_string.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_get('[1e2,-0,18446744073709551615]', '0')"#
            )
            .as_deref(),
            Some("100.0")
        );
        assert_eq!(
            text(
                &db,
                r#"SELECT json_get('[1e2,-0,18446744073709551615]', '1')"#
            )
            .as_deref(),
            Some("-0.0")
        );
        assert_eq!(
            text(
                &db,
                r#"SELECT json_get('[1e2,-0,18446744073709551615]', '2')"#
            )
            .as_deref(),
            Some("18446744073709551615")
        );
        // Trailing garbage invalidates the whole document.
        assert_eq!(text(&db, r#"SELECT json_get('{"a":1} x', 'a')"#), None);
        // Deep nesting stays valid up to serde_json's limit (127 containers).
        let ok = format!("{}1{}", "[".repeat(127), "]".repeat(127));
        let too_deep = format!("{}1{}", "[".repeat(128), "]".repeat(128));
        assert_eq!(
            text(&db, &format!("SELECT json_has('{}', '')", ok)),
            Some("1".to_string())
        );
        assert_eq!(
            text(&db, &format!("SELECT json_has('{}', '')", too_deep)),
            None
        );
    }

    #[test]
    fn pretty_prints_valid_json_and_null_otherwise() {
        let db = setup();
        let out = text(&db, r#"SELECT json_format('{"b":2,"a":[1]}')"#).expect("pretty output");
        assert!(out.contains('\n'));
        let reparsed: Value = serde_json::from_str(&out).expect("pretty output reparses");
        assert_eq!(reparsed, serde_json::json!({"a": [1], "b": 2}));
        assert_eq!(text(&db, "SELECT json_format('{oops')"), None);
        assert_eq!(text(&db, "SELECT json_format(NULL)"), None);
    }

    #[test]
    fn pointer_escape_round_trips_through_pointer_lookup() {
        let db = setup();
        assert_eq!(
            text(&db, r#"SELECT json_pointer_escape('a/b~c')"#).as_deref(),
            Some("a~1b~0c")
        );
        assert_eq!(text(&db, "SELECT json_pointer_escape(NULL)"), None);
        assert_eq!(
            text(&db, r#"SELECT json_pointer_unescape('a~1b~0c')"#).as_deref(),
            Some("a/b~c")
        );
        assert_eq!(
            text(&db, r#"SELECT json_pointer_unescape('plain')"#).as_deref(),
            Some("plain")
        );
        assert_eq!(text(&db, r#"SELECT json_pointer_unescape('a~2b')"#), None);
        assert_eq!(text(&db, "SELECT json_pointer_unescape(NULL)"), None);
        assert_eq!(
            text(
                &db,
                r#"SELECT json_get('{"a/b~c":7}', '/' || json_pointer_escape('a/b~c'))"#
            )
            .as_deref(),
            Some("7")
        );
    }

    #[test]
    fn paths_lists_every_node_as_a_pointer() {
        let db = setup();
        assert_eq!(
            text(&db, r#"SELECT json_paths('{"a":{"b":1},"c":[2,3]}')"#).as_deref(),
            Some("/a|/a/b|/c|/c/0|/c/1")
        );
        assert_eq!(
            text(&db, r#"SELECT json_paths('{"a/b":{"~":1}}')"#).as_deref(),
            Some("/a~1b|/a~1b/~0")
        );
        assert_eq!(text(&db, "SELECT json_paths('[]')").as_deref(), Some(""));
        assert_eq!(text(&db, "SELECT json_paths('oops')"), None);
    }

    #[test]
    fn sum_adds_numeric_arrays_and_rejects_the_rest() {
        let db = setup();
        assert_eq!(
            int(&db, r#"SELECT json_sum('{"v":[1,2,3]}', 'v')"#),
            Some(6)
        );
        assert_eq!(int(&db, "SELECT json_sum('[]', '')"), Some(0));
        assert_eq!(real(&db, "SELECT json_sum('[1.5,2]', '')"), Some(3.5));
        // Integer overflow falls back to REAL.
        assert_eq!(
            real(&db, "SELECT json_sum('[9223372036854775807,1]', '')"),
            Some(9_223_372_036_854_775_808.0)
        );
        // Non-numbers, non-arrays, missing paths and bad documents are NULL.
        assert_eq!(int(&db, r#"SELECT json_sum('[1,"2"]', '')"#), None);
        assert_eq!(int(&db, r#"SELECT json_sum('{"a":1}', 'a')"#), None);
        assert_eq!(int(&db, r#"SELECT json_sum('[1]', 'nope')"#), None);
        assert_eq!(int(&db, "SELECT json_sum('oops', '')"), None);
    }

    #[test]
    fn merge_patch_follows_rfc7396() {
        let db = setup();
        let patch =
            |a: &str, b: &str| json(&db, &format!("SELECT json_merge_patch('{}', '{}')", a, b));

        assert_eq!(
            patch(r#"{"a":"b"}"#, r#"{"a":"c"}"#),
            serde_json::json!({"a": "c"})
        );
        assert_eq!(
            patch(r#"{"a":{"b":"c"}}"#, r#"{"a":{"b":"d","c":null}}"#),
            serde_json::json!({"a": {"b": "d"}})
        );
        assert_eq!(
            patch(r#"{"a":"b"}"#, r#"{"a":null}"#),
            serde_json::json!({})
        );
        assert_eq!(
            patch(r#"["a","b"]"#, r#"["c","d"]"#),
            serde_json::json!(["c", "d"])
        );
        // A non-object patch replaces the target.
        assert_eq!(patch(r#"{"a":"b"}"#, r#"["c"]"#), serde_json::json!(["c"]));
        assert_eq!(patch(r#"{"a":"b"}"#, "null"), Value::Null);
        assert_eq!(patch(r#"{"a":"b"}"#, r#""str""#), serde_json::json!("str"));

        assert_eq!(
            text(&db, r#"SELECT json_merge_patch('{"a":1}', 'oops')"#),
            None
        );
        assert_eq!(text(&db, "SELECT json_merge_patch(NULL, '{}')"), None);
    }

    #[test]
    fn valid_or_null_passes_valid_documents_through() {
        let db = setup();
        assert_eq!(
            text(&db, r#"SELECT json_valid_or_null(' {"a":1} ')"#).as_deref(),
            Some(" {\"a\":1} ")
        );
        assert_eq!(text(&db, "SELECT json_valid_or_null('{oops')"), None);
        assert_eq!(text(&db, "SELECT json_valid_or_null('1 2')"), None);
        assert_eq!(text(&db, "SELECT json_valid_or_null(NULL)"), None);
        // serde_json rejects numbers that overflow to infinity.
        assert_eq!(text(&db, "SELECT json_valid_or_null('1e999')"), None);
    }
}
