//! Unicode helpers: character counting, code point conversion, a rough
//! display width, width folding and a simple grapheme-aware reverse.
//!
//! Everything here is dependency free and deliberately approximate:
//! - grapheme clusters are recognised only through combining marks,
//!   variation selectors, emoji modifiers, tag characters, ZWJ sequences and
//!   regional-indicator pairs (this is not full UAX #29 segmentation),
//! - display width uses a hand-written East Asian Width approximation,
//! - width conversion covers the ASCII <-> fullwidth forms only, not kana.

use crate::util::{err, flags, s};
use rusqlite::{functions::Context, types::Value, Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("char_count", 1, flags(), |ctx| {
        Ok(char_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("byte_len", 1, flags(), |ctx| {
        Ok(byte_len(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("codepoint", 1, flags(), |ctx| {
        Ok(codepoint(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("from_codepoint", 1, flags(), |ctx| {
        Ok(from_codepoint(int_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("to_codepoints", 1, flags(), |ctx| {
        Ok(to_codepoints(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("from_codepoints", 1, flags(), |ctx| {
        Ok(from_codepoints(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("is_ascii_text", 1, flags(), |ctx| {
        Ok(is_ascii_text(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("char_at", 2, flags(), |ctx| {
        Ok(char_at(&s(ctx, 0)?, int_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("display_width", 1, flags(), |ctx| {
        Ok(display_width(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("reverse_graphemes", 1, flags(), |ctx| {
        Ok(reverse_graphemes(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("to_fullwidth", 1, flags(), |ctx| {
        Ok(to_fullwidth(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("to_halfwidth", 1, flags(), |ctx| {
        Ok(to_halfwidth(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("normalize_width", 1, flags(), |ctx| {
        Ok(normalize_width(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("is_cjk", 1, flags(), |ctx| {
        Ok(is_cjk(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("is_control", 1, flags(), |ctx| {
        Ok(is_control(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Integer argument that also accepts REAL and numeric TEXT, mirroring
/// SQLite's CAST-to-INTEGER rules: REAL is truncated toward zero and TEXT is
/// parsed as a number. NULL, BLOB and non-numeric TEXT are SQL errors.
fn int_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    match ctx.get::<Option<Value>>(i)? {
        None | Some(Value::Null) => Err(err("expected an integer argument")),
        Some(Value::Integer(n)) => Ok(n),
        Some(Value::Real(f)) => Ok(real_to_i64(f)),
        Some(Value::Text(t)) => {
            let t = t.trim();
            if let Ok(n) = t.parse::<i64>() {
                Ok(n)
            } else if let Ok(f) = t.parse::<f64>() {
                Ok(real_to_i64(f))
            } else {
                Err(err("expected an integer argument"))
            }
        }
        Some(Value::Blob(_)) => Err(err("expected an integer argument")),
    }
}

/// `f64` -> `i64` with the semantics of a Rust `as` cast: truncates toward
/// zero, saturates at the `i64` bounds and maps NaN to 0. Never panics.
fn real_to_i64(f: f64) -> i64 {
    f as i64
}

/// Number of Unicode scalar values in `s`.
pub fn char_count(s: &str) -> i64 {
    s.chars().count() as i64
}

/// Length of `s` in UTF-8 bytes.
pub fn byte_len(s: &str) -> i64 {
    s.len() as i64
}

/// Code point of the first character, or -1 when `s` is empty.
pub fn codepoint(s: &str) -> i64 {
    match s.chars().next() {
        Some(c) => c as u32 as i64,
        None => -1,
    }
}

/// Character for a code point; `None` (SQL NULL) when the value is invalid
/// (negative, beyond U+10FFFF, or a lone surrogate).
pub fn from_codepoint(n: i64) -> Option<String> {
    if n < 0 || n > 0x10FFFF {
        return None;
    }
    // The range check above makes the cast lossless; from_u32 rejects the
    // surrogate range U+D800..=U+DFFF.
    char::from_u32(n as u32).map(|c| c.to_string())
}

/// Space-separated decimal code points, e.g. `"65 66 67"`.
pub fn to_codepoints(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for c in s.chars() {
        if !out.is_empty() {
            out.push(' ');
        }
        // Writing to a String cannot fail.
        let _ = write!(out, "{}", c as u32);
    }
    out
}

/// Builds a string from whitespace-separated decimal code points. Tokens that
/// are not valid code points (non-numeric, negative, overflowing, surrogates
/// or beyond U+10FFFF) are skipped.
pub fn from_codepoints(text: &str) -> String {
    text.split_whitespace()
        .filter_map(|token| token.parse::<u32>().ok())
        .filter_map(char::from_u32)
        .collect()
}

/// 1 when every character is ASCII, 0 otherwise.
pub fn is_ascii_text(s: &str) -> i64 {
    s.is_ascii() as i64
}

/// The `i`-th character (0-based). Negative indexes count from the end
/// (-1 is the last character). Out-of-range indexes return an empty string.
///
/// Only the requested character is visited: no intermediate `Vec<char>` is
/// built, so this is O(n) in the worst case but allocation-light.
pub fn char_at(s: &str, i: i64) -> String {
    let found = if i >= 0 {
        usize::try_from(i).ok().and_then(|n| s.chars().nth(n))
    } else {
        // unsigned_abs() is at least 1 for a negative i and never overflows,
        // even for i64::MIN.
        usize::try_from(i.unsigned_abs())
            .ok()
            .and_then(|n| s.chars().rev().nth(n - 1))
    };
    match found {
        Some(c) => c.to_string(),
        None => String::new(),
    }
}

/// Rough terminal width: 0 for combining marks and other zero-width
/// characters, 2 for wide (CJK/fullwidth/emoji) characters and 1 for
/// everything else.
///
/// This is an approximation: emoji ZWJ sequences (e.g. a family emoji) are
/// counted per code point and therefore come out too wide, and East Asian
/// Ambiguous characters are counted as 1.
pub fn display_width(s: &str) -> i64 {
    // Fast path: every ASCII character is exactly one column wide.
    if s.is_ascii() {
        return s.len() as i64;
    }
    let mut width = 0i64;
    for c in s.chars() {
        // ASCII is never combining or wide, so only non-ASCII characters
        // pay for the width tables.
        width += if c.is_ascii() { 1 } else { char_width(c) };
    }
    width
}

/// Reverses `s` at an approximate grapheme-cluster level so that combining
/// marks, variation selectors, emoji modifiers, tag characters and ZWJ
/// joined sequences stay attached to their base character, and regional
/// indicator pairs (flags) stay together.
///
/// Limitations: this is not UAX #29 segmentation - Indic conjunct clusters,
/// Hangul syllable sequences and exotic marks outside [`is_combining`] can
/// still be split.
pub fn reverse_graphemes(s: &str) -> String {
    // Byte ranges `[start, end)` of the clusters in forward order. Storing
    // ranges instead of an owned `String` per cluster avoids one heap
    // allocation per grapheme and lets the reversed output reuse the input
    // bytes as slices.
    let mut clusters: Vec<(usize, usize)> = Vec::new();
    let mut join_next = false;
    for (i, c) in s.char_indices() {
        let next = i + c.len_utf8();
        let pairs_with_flag = is_regional_indicator(c)
            && clusters.last().map_or(false, |&(start, end)| {
                let mut it = s[start..end].chars();
                match (it.next(), it.next()) {
                    (Some(first), None) => is_regional_indicator(first),
                    _ => false,
                }
            });
        match clusters.last_mut() {
            Some(last) if join_next || is_combining(c) || pairs_with_flag => last.1 = next,
            _ => clusters.push((i, next)),
        }
        join_next = c == '\u{200D}';
    }
    let mut out = String::with_capacity(s.len());
    for &(start, end) in clusters.iter().rev() {
        out.push_str(&s[start..end]);
    }
    out
}

/// Maps ASCII printable characters to their fullwidth forms and the ASCII
/// space to U+3000: U+0021..U+007E -> U+FF01..U+FF5E. Other characters are
/// left unchanged (halfwidth kana is not widened).
pub fn to_fullwidth(text: &str) -> String {
    // Fast path: only ASCII space and U+0021..U+007E are widened.
    if !text
        .bytes()
        .any(|b| b == b' ' || (b'!'..=b'~').contains(&b))
    {
        return text.to_owned();
    }
    // Only ASCII is widened, so the byte level is enough: ASCII bytes are
    // mapped one by one and every non-ASCII character is copied verbatim
    // (its bytes are never touched).
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    let mut copied = 0;
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'!'..=b'~' => {
                if copied < i {
                    out.push_str(&text[copied..i]);
                }
                out.push(if b == b' ' {
                    '\u{3000}'
                } else {
                    offset_char(b as char, 0xFEE0)
                });
                copied = i + 1;
                i += 1;
            }
            0x00..=0x7F => i += 1,
            // Lead byte of a multi-byte character: skip it whole.
            _ => i += utf8_char_len(b),
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Maps fullwidth ASCII forms back to ASCII and U+3000 to a space:
/// U+FF01..U+FF5E -> U+0021..U+007E. Kana (fullwidth or halfwidth) is left
/// unchanged; use a kana table for that.
pub fn to_halfwidth(text: &str) -> String {
    // Fast path: the only mapped characters are U+3000 and U+FF01..U+FF5E,
    // which live in 3-byte sequences led by 0xE3 or 0xEF.
    if !text.bytes().any(|b| b == 0xE3 || b == 0xEF) {
        return text.to_owned();
    }
    map_width(text, |c| match c {
        '\u{3000}' => Some(' '),
        '\u{FF01}'..='\u{FF5E}' => Some(offset_char(c, -0xFEE0)),
        _ => None,
    })
}

/// Width-normalizes text for searching: fullwidth ASCII letters and digits
/// become halfwidth and U+3000 becomes a space, while kana and fullwidth
/// punctuation are preserved.
pub fn normalize_width(text: &str) -> String {
    // Fast path: only U+3000 and fullwidth alphanumerics are folded, all in
    // 3-byte sequences led by 0xE3 or 0xEF.
    if !text.bytes().any(|b| b == 0xE3 || b == 0xEF) {
        return text.to_owned();
    }
    map_width(text, |c| match c {
        '\u{3000}' => Some(' '),
        '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}' => {
            Some(offset_char(c, -0xFEE0))
        }
        _ => None,
    })
}

/// One-pass width mapper: unchanged runs are copied as slices and only
/// characters with a mapped form are re-encoded, so the result is built
/// directly without an intermediate `String` or per-character allocation.
fn map_width(text: &str, map: impl Fn(char) -> Option<char>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (i, c) in text.char_indices() {
        if let Some(mapped) = map(c) {
            if copied < i {
                out.push_str(&text[copied..i]);
            }
            out.push(mapped);
            copied = i + c.len_utf8();
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Length in bytes of the UTF-8 character starting with `lead`. Only called
/// on the lead byte of a valid character; anything unexpected counts as one
/// byte so a caller can never loop forever.
fn utf8_char_len(lead: u8) -> usize {
    match lead {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

/// Shifts a code point by `delta`, returning `c` unchanged when the result is
/// outside the Unicode range or a surrogate.
fn offset_char(c: char, delta: i32) -> char {
    let n = c as i64 + delta as i64;
    if n < 0 || n > 0x10FFFF {
        return c;
    }
    match char::from_u32(n as u32) {
        Some(mapped) => mapped,
        None => c,
    }
}

/// 1 when the first character is a CJK character (Han ideograph, kana,
/// Hangul, Bopomofo, CJK punctuation or fullwidth form), 0 otherwise
/// (including empty text).
pub fn is_cjk(text: &str) -> i64 {
    match text.chars().next() {
        Some(c) if is_cjk_char(c) => 1,
        _ => 0,
    }
}

/// 1 when the first character is a Unicode control character (general
/// category Cc, e.g. tab/newline), 0 otherwise (including empty text).
pub fn is_control(text: &str) -> i64 {
    match text.chars().next() {
        Some(c) if c.is_control() => 1,
        _ => 0,
    }
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF     // Hangul jamo
            | 0x2E80..=0x303F  // CJK radicals, punctuation, ideographic space
            | 0x3040..=0x33FF  // kana, Bopomofo, Hangul compat jamo, CJK compat
            | 0x3400..=0x4DBF  // CJK extension A
            | 0x4E00..=0x9FFF  // CJK unified ideographs
            | 0xA960..=0xA97F  // Hangul jamo extended-A
            | 0xAC00..=0xD7FF  // Hangul syllables, jamo extended-B
            | 0xF900..=0xFAFF  // CJK compatibility ideographs
            | 0xFE30..=0xFE4F  // CJK compatibility forms
            | 0xFF00..=0xFFEF  // fullwidth and halfwidth forms
            | 0x1B000..=0x1B16F // kana supplement
            | 0x20000..=0x2FA1F // CJK extensions B-F and compatibility supplement
            | 0x30000..=0x3134F // CJK extension G
    )
}

fn char_width(c: char) -> i64 {
    if is_combining(c) {
        0
    } else if is_wide(c) {
        2
    } else {
        1
    }
}

/// Approximate combining-mark test, covering the common mark blocks plus
/// zero-width and attaching characters (variation selectors, emoji
/// modifiers, tag characters, Hangul vowel/final jamo).
fn is_combining(c: char) -> bool {
    // Fast reject: the first combining range starts at U+0300.
    if (c as u32) < 0x300 {
        return false;
    }
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{0483}'..='\u{0489}'
            | '\u{0591}'..='\u{05BD}'
            | '\u{05BF}'
            | '\u{05C1}'..='\u{05C2}'
            | '\u{05C4}'..='\u{05C5}'
            | '\u{05C7}'
            | '\u{0610}'..='\u{061A}'
            | '\u{064B}'..='\u{065F}'
            | '\u{0670}'
            | '\u{06D6}'..='\u{06DC}'
            | '\u{06DF}'..='\u{06E4}'
            | '\u{06E7}'..='\u{06E8}'
            | '\u{06EA}'..='\u{06ED}'
            | '\u{0900}'..='\u{0903}'
            | '\u{093A}'..='\u{093C}'
            | '\u{0941}'..='\u{0948}'
            | '\u{094D}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{1160}'..='\u{11FF}'   // Hangul vowel/final jamo
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200F}'   // zero-width space/joiners, bidi marks
            | '\u{2060}'..='\u{2064}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'   // variation selectors
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{FEFF}'
            | '\u{1F3FB}'..='\u{1F3FF}' // emoji modifiers (skin tones)
            | '\u{E0020}'..='\u{E007F}' // tag characters
    )
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

/// Approximate East Asian Wide/Fullwidth test for the common CJK, Hangul and
/// emoji ranges. This is a hand-written range list, not the UAX #11 table,
/// so exotic code points can be misclassified.
fn is_wide(c: char) -> bool {
    // Fast reject: the first wide range starts at U+1100.
    if (c as u32) < 0x1100 {
        return false;
    }
    matches!(
        c as u32,
        // Hangul leading jamo
        0x1100..=0x115F
            // CJK, kana, Hangul, fullwidth forms
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x16FE0..=0x16FE4
            | 0x17000..=0x18CD5
            | 0x1B000..=0x1B2FB
            // emoji that terminals draw double width
            | 0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x1F004
            | 0x1F0CF
            | 0x1F18E
            | 0x1F191..=0x1F19A
            | 0x1F200..=0x1F320
            | 0x1F32D..=0x1F335
            | 0x1F337..=0x1F37C
            | 0x1F37E..=0x1F393
            | 0x1F3A0..=0x1F3CA
            | 0x1F3CF..=0x1F3D3
            | 0x1F3E0..=0x1F3F0
            | 0x1F3F4
            | 0x1F3F8..=0x1F43E
            | 0x1F440
            | 0x1F442..=0x1F4FC
            | 0x1F4FF..=0x1F53D
            | 0x1F54B..=0x1F54E
            | 0x1F550..=0x1F567
            | 0x1F57A
            | 0x1F595..=0x1F596
            | 0x1F5A4
            | 0x1F5FB..=0x1F64F
            | 0x1F680..=0x1F6C5
            | 0x1F6CC
            | 0x1F6D0..=0x1F6D2
            | 0x1F6D5..=0x1F6D7
            | 0x1F6EB..=0x1F6EC
            | 0x1F6F4..=0x1F6FC
            | 0x1F7E0..=0x1F7EB
            | 0x1F90C..=0x1F93A
            | 0x1F93C..=0x1F945
            | 0x1F947..=0x1F9FF
            | 0x1FA70..=0x1FAFF
            // CJK extensions beyond the BMP
            | 0x20000..=0x3FFFD
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn char_and_byte_counts() -> Result<()> {
        let conn = db()?;
        let (chars, bytes): (i64, i64) = conn.query_row(
            "select char_count('aé日'), byte_len('aé日')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(chars, 3);
        assert_eq!(bytes, 6); // 1 + 2 + 3 UTF-8 bytes
        Ok(())
    }

    #[test]
    fn code_points_round_trip() -> Result<()> {
        let conn = db()?;
        let cp: i64 = conn.query_row("select codepoint('A日')", [], |r| r.get(0))?;
        assert_eq!(cp, 65);
        let empty: i64 = conn.query_row("select codepoint('')", [], |r| r.get(0))?;
        assert_eq!(empty, -1);
        let back: Option<String> = conn.query_row("select from_codepoint(26085)", [], |r| r.get(0))?;
        assert_eq!(back.as_deref(), Some("日"));
        let bad: Option<String> =
            conn.query_row("select from_codepoint(1114112)", [], |r| r.get(0))?;
        assert_eq!(bad, None);
        Ok(())
    }

    #[test]
    fn code_point_lists() -> Result<()> {
        let conn = db()?;
        let list: String = conn.query_row("select to_codepoints('ABC')", [], |r| r.get(0))?;
        assert_eq!(list, "65 66 67");
        let text: String = conn.query_row(
            "select from_codepoints('72 105 9999999 33')",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(text, "Hi!"); // the invalid code point is skipped
        Ok(())
    }

    #[test]
    fn ascii_detection() -> Result<()> {
        let conn = db()?;
        let yes: i64 = conn.query_row("select is_ascii_text('hello')", [], |r| r.get(0))?;
        assert_eq!(yes, 1);
        let no: i64 = conn.query_row("select is_ascii_text('é')", [], |r| r.get(0))?;
        assert_eq!(no, 0);
        Ok(())
    }

    #[test]
    fn char_at_handles_negative_indexes() -> Result<()> {
        let conn = db()?;
        let get = |i: i64| -> Result<String> {
            conn.query_row("select char_at('日本語', ?1)", [i], |r| r.get(0))
        };
        assert_eq!(get(0)?, "日");
        assert_eq!(get(-1)?, "語");
        assert_eq!(get(3)?, "");
        assert_eq!(get(-4)?, "");
        Ok(())
    }

    #[test]
    fn display_width_is_rough_terminal_width() -> Result<()> {
        let conn = db()?;
        let width = |text: &str| -> Result<i64> {
            conn.query_row("select display_width(?1)", [text], |r| r.get(0))
        };
        assert_eq!(width("abc")?, 3);
        assert_eq!(width("日本")?, 4);
        assert_eq!(width("e\u{0301}")?, 1); // combining acute is zero width
        Ok(())
    }

    #[test]
    fn reverse_graphemes_keeps_marks_attached() -> Result<()> {
        let conn = db()?;
        let rev = |text: &str| -> Result<String> {
            conn.query_row("select reverse_graphemes(?1)", [text], |r| r.get(0))
        };
        assert_eq!(rev("abc")?, "cba");
        assert_eq!(rev("a\u{0301}b")?, "ba\u{0301}");
        Ok(())
    }

    #[test]
    fn from_codepoint_coerces_numbers_and_rejects_invalid() -> Result<()> {
        let conn = db()?;
        // TEXT and REAL are coerced like SQLite's CAST-to-INTEGER.
        let text: Option<String> =
            conn.query_row("select from_codepoint('26085')", [], |r| r.get(0))?;
        assert_eq!(text.as_deref(), Some("日"));
        let real: Option<String> = conn.query_row("select from_codepoint(65.9)", [], |r| r.get(0))?;
        assert_eq!(real.as_deref(), Some("A")); // 65.9 truncates to 65
        // Surrogate, negative and out-of-Unicode values give SQL NULL.
        let surrogate: Option<String> =
            conn.query_row("select from_codepoint(55296)", [], |r| r.get(0))?;
        assert_eq!(surrogate, None); // 0xD800 is not a scalar value
        let negative: Option<String> =
            conn.query_row("select from_codepoint(-1)", [], |r| r.get(0))?;
        assert_eq!(negative, None);
        // Non-numeric TEXT is an error, not a panic.
        let bad = conn.query_row::<Option<String>, _, _>(
            "select from_codepoint('abc')",
            [],
            |r| r.get(0),
        );
        assert!(bad.is_err());
        Ok(())
    }

    #[test]
    fn char_at_coerces_indexes_and_survives_extremes() -> Result<()> {
        let conn = db()?;
        let real: String = conn.query_row("select char_at('日本語', 1.9)", [], |r| r.get(0))?;
        assert_eq!(real, "本");
        let text: String = conn.query_row("select char_at('abc', '-1')", [], |r| r.get(0))?;
        assert_eq!(text, "c");
        // i64::MIN must not overflow when negated.
        let min: String = conn.query_row("select char_at('abc', ?1)", [i64::MIN], |r| r.get(0))?;
        assert_eq!(min, "");
        let huge: String =
            conn.query_row("select char_at('abc', ?1)", [i64::MAX], |r| r.get(0))?;
        assert_eq!(huge, "");
        Ok(())
    }

    #[test]
    fn width_conversion() -> Result<()> {
        let conn = db()?;
        let call = |sql: &str, arg: &str| -> Result<String> {
            conn.query_row(sql, [arg], |r| r.get(0))
        };
        assert_eq!(
            call("select to_fullwidth(?1)", "A 1?")?,
            "\u{FF21}\u{3000}\u{FF11}\u{FF1F}"
        );
        assert_eq!(
            call("select to_halfwidth(?1)", "\u{FF21}\u{3000}\u{FF11}\u{FF1F}")?,
            "A 1?"
        );
        // normalize_width folds ASCII-width forms but keeps kana and punctuation.
        assert_eq!(
            call(
                "select normalize_width(?1)",
                "\u{FF21}\u{FF22}\u{FF23}\u{FF11}\u{FF12}\u{FF13}\u{3000}\u{30AB}\u{30CA}\u{FF01}"
            )?,
            "ABC123 \u{30AB}\u{30CA}\u{FF01}"
        );
        Ok(())
    }

    #[test]
    fn cjk_and_control_predicates() -> Result<()> {
        let conn = db()?;
        let cjk: i64 = conn.query_row("select is_cjk('日本語')", [], |r| r.get(0))?;
        assert_eq!(cjk, 1);
        let kana: i64 = conn.query_row("select is_cjk('カ')", [], |r| r.get(0))?;
        assert_eq!(kana, 1);
        let latin: i64 = conn.query_row("select is_cjk('A')", [], |r| r.get(0))?;
        assert_eq!(latin, 0);
        let empty: i64 = conn.query_row("select is_cjk('')", [], |r| r.get(0))?;
        assert_eq!(empty, 0);
        let tab: i64 = conn.query_row("select is_control(char(9))", [], |r| r.get(0))?;
        assert_eq!(tab, 1);
        let visible: i64 = conn.query_row("select is_control('a')", [], |r| r.get(0))?;
        assert_eq!(visible, 0);
        Ok(())
    }

    #[test]
    fn reverse_graphemes_keeps_zwj_and_flags_together() -> Result<()> {
        let conn = db()?;
        let rev = |text: &str| -> Result<String> {
            conn.query_row("select reverse_graphemes(?1)", [text], |r| r.get(0))
        };
        // A ZWJ joined family emoji stays one cluster.
        assert_eq!(
            rev("a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}b")?,
            "b\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}a"
        );
        // Regional-indicator pairs (flags) are not split.
        assert_eq!(
            rev("\u{1F1EF}\u{1F1F5}\u{1F1FA}\u{1F1F8}")?,
            "\u{1F1FA}\u{1F1F8}\u{1F1EF}\u{1F1F5}"
        );
        // Emoji modifiers stay attached to their base.
        assert_eq!(rev("x\u{1F44D}\u{1F3FD}")?, "\u{1F44D}\u{1F3FD}x");
        Ok(())
    }

    #[test]
    fn width_fast_paths_round_trips_and_edges() -> Result<()> {
        let conn = db()?;
        let call =
            |sql: &str, arg: &str| -> Result<String> { conn.query_row(sql, [arg], |r| r.get(0)) };
        // No mapped characters: the fast path returns the input unchanged.
        assert_eq!(call("select to_fullwidth(?1)", "日本語\t")?, "日本語\t");
        assert_eq!(call("select to_halfwidth(?1)", "日本語")?, "日本語");
        assert_eq!(call("select normalize_width(?1)", "abc 123")?, "abc 123");
        // Fullwidth <-> halfwidth round trip over all printable ASCII.
        let ascii: String = (0x20u8..=0x7E).map(|b| b as char).collect();
        assert_eq!(
            call("select to_halfwidth(to_fullwidth(?1))", ascii.as_str())?,
            ascii
        );
        // normalize_width is idempotent.
        let once = call(
            "select normalize_width(?1)",
            "\u{FF21}\u{FF22}\u{FF23}\u{FF11}\u{3000}\u{30AB}\u{FF01}",
        )?;
        assert_eq!(call("select normalize_width(?1)", once.as_str())?, once);
        // Empty input and a leading combining mark.
        assert_eq!(call("select reverse_graphemes(?1)", "")?, "");
        assert_eq!(
            call("select reverse_graphemes(?1)", "\u{0301}ab")?,
            "ba\u{0301}"
        );
        let empty_width: i64 = conn.query_row("select display_width('')", [], |r| r.get(0))?;
        assert_eq!(empty_width, 0);
        Ok(())
    }

    #[test]
    fn display_width_handles_emoji_modifiers() -> Result<()> {
        let conn = db()?;
        let width = |text: &str| -> Result<i64> {
            conn.query_row("select display_width(?1)", [text], |r| r.get(0))
        };
        assert_eq!(width("\u{1F44D}\u{1F3FD}")?, 2); // base emoji is wide, skin tone is zero width
        Ok(())
    }
}
