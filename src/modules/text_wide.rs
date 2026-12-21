//! Wide and terminal-oriented text helpers: deep accent stripping, script
//! counting, bidi / zero-width / ANSI cleanup, newline normalization and
//! display-width aware truncation.
//!
//! Everything here is dependency free (std + rusqlite) and works on Unicode
//! scalar values, so multi-byte text is never split in the middle of a
//! character. Width calculations are approximate: East Asian Width is a
//! hand-written range list (not the full UAX #11 table) and emoji ZWJ
//! sequences are counted per code point.

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("strip_accents_deep", 1, flags(), |ctx| {
        Ok(strip_accents_deep(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("script_counts", 1, flags(), |ctx| {
        Ok(script_counts(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("is_rtl", 1, flags(), |ctx| Ok(is_rtl(&s(ctx, 0)?)))?;
    db.create_scalar_function("bidi_strip", 1, flags(), |ctx| Ok(bidi_strip(&s(ctx, 0)?)))?;
    db.create_scalar_function("zero_width_strip", 1, flags(), |ctx| {
        Ok(zero_width_strip(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("normalize_newlines", 1, flags(), |ctx| {
        Ok(normalize_newlines(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("visible_width", 1, flags(), |ctx| {
        Ok(visible_width(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ansi_strip", 1, flags(), |ctx| Ok(ansi_strip(&s(ctx, 0)?)))?;
    db.create_scalar_function("ansi_len", 1, flags(), |ctx| Ok(ansi_len(&s(ctx, 0)?)))?;
    db.create_scalar_function("truncate_width", 2, flags(), |ctx| {
        // REAL widths are accepted and truncated toward zero.
        let width = ctx.get::<Option<f64>>(1)?.map_or(0i64, |w| w as i64);
        Ok(truncate_width(&s(ctx, 0)?, width))
    })?;
    Ok(())
}

/// Remove diacritics from Latin, Greek and Cyrillic text.
///
/// Every combining mark in U+0300..U+036F (Combining Diacritical Marks) is
/// dropped, and precomposed Latin-1 letters are folded to their base letters
/// (`"Crème brûlée"` -> `"Creme brulee"`, `"e\u{301}"` -> `"e"`). Characters
/// outside those sets are kept unchanged.
pub fn strip_accents_deep(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            // Combining marks shared by Latin, Greek and Cyrillic.
            '\u{0300}'..='\u{036F}' => {}
            // Latin-1 Supplement: precomposed accents and ligatures.
            'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => out.push('A'),
            'Æ' => out.push_str("AE"),
            'Ç' => out.push('C'),
            'È' | 'É' | 'Ê' | 'Ë' => out.push('E'),
            'Ì' | 'Í' | 'Î' | 'Ï' => out.push('I'),
            'Ð' => out.push('D'),
            'Ñ' => out.push('N'),
            'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => out.push('O'),
            'Ù' | 'Ú' | 'Û' | 'Ü' => out.push('U'),
            'Ý' => out.push('Y'),
            'Þ' => out.push_str("TH"),
            'ß' => out.push_str("ss"),
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => out.push('a'),
            'æ' => out.push_str("ae"),
            'ç' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' => out.push('e'),
            'ì' | 'í' | 'î' | 'ï' => out.push('i'),
            'ð' => out.push('d'),
            'ñ' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' => out.push('o'),
            'ù' | 'ú' | 'û' | 'ü' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'þ' => out.push_str("th"),
            _ => out.push(c),
        }
    }
    out
}

/// Count letters per script and return a compact JSON object with the fixed
/// keys `latin`, `cjk`, `hiragana`, `katakana`, `hangul`, `cyrillic`,
/// `arabic` and `other`.
///
/// Whitespace, digits, punctuation, symbols and combining marks are ignored.
/// Letters of scripts without a dedicated key (Greek, Hebrew, Thai, ...) are
/// counted as `other`.
pub fn script_counts(s: &str) -> String {
    let mut latin = 0usize;
    let mut cjk = 0usize;
    let mut hiragana = 0usize;
    let mut katakana = 0usize;
    let mut hangul = 0usize;
    let mut cyrillic = 0usize;
    let mut arabic = 0usize;
    let mut other = 0usize;
    for c in s.chars() {
        if !c.is_alphabetic() {
            continue;
        }
        let n = c as u32;
        if is_latin_letter(n) {
            latin += 1;
        } else if (0x3040..=0x309F).contains(&n) {
            hiragana += 1;
        } else if (0x30A0..=0x30FF).contains(&n)
            || (0x31F0..=0x31FF).contains(&n)
            || (0xFF66..=0xFF9F).contains(&n)
        {
            katakana += 1;
        } else if matches!(
            n,
            0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7A3 | 0xFFA0..=0xFFDC
        ) {
            hangul += 1;
        } else if matches!(
            n,
            0x0400..=0x052F | 0x1C80..=0x1C8F | 0x2DE0..=0x2DFF | 0xA640..=0xA69F
        ) {
            cyrillic += 1;
        } else if matches!(
            n,
            0x0600..=0x06FF
                | 0x0750..=0x077F
                | 0x0870..=0x08FF
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
                | 0x1EE00..=0x1EEFF
        ) {
            arabic += 1;
        } else if matches!(
            n,
            0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F | 0x30000..=0x3134F
        ) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    format!(
        "{{\"latin\":{},\"cjk\":{},\"hiragana\":{},\"katakana\":{},\"hangul\":{},\"cyrillic\":{},\"arabic\":{},\"other\":{}}}",
        latin, cjk, hiragana, katakana, hangul, cyrillic, arabic, other
    )
}

fn is_latin_letter(n: u32) -> bool {
    matches!(
        n,
        0x41..=0x5A        // ASCII A-Z
            | 0x61..=0x7A  // ASCII a-z
            | 0xC0..=0x24F // Latin-1 Supplement letters, Extended-A/B
            | 0x1E00..=0x1EFF // Latin Extended Additional
            | 0xFF21..=0xFF3A // fullwidth A-Z
            | 0xFF41..=0xFF5A // fullwidth a-z
    )
}

/// 1 when `s` contains a character from the Arabic or Hebrew script blocks,
/// 0 otherwise.
pub fn is_rtl(s: &str) -> i64 {
    if s.chars().any(is_rtl_char) {
        1
    } else {
        0
    }
}

fn is_rtl_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0590..=0x05FF     // Hebrew
            | 0x0600..=0x06FF // Arabic
            | 0x0750..=0x077F // Arabic Supplement
            | 0x08A0..=0x08FF // Arabic Extended-A
            | 0xFB1D..=0xFB4F // Hebrew presentation forms
            | 0xFB50..=0xFDFF // Arabic presentation forms A
            | 0xFE70..=0xFEFF // Arabic presentation forms B
            | 0x1EE00..=0x1EEFF // Arabic mathematical forms
    )
}

/// Remove bidirectional control characters: LRM/RLM (U+200E/U+200F),
/// embeddings and overrides (U+202A..U+202E) and isolates (U+2066..U+2069).
pub fn bidi_strip(s: &str) -> String {
    s.chars().filter(|c| !is_bidi_control(*c)).collect()
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Remove zero-width characters: ZWSP/ZWNJ/ZWJ (U+200B..U+200D), the word
/// joiner (U+2060) and the BOM / zero-width no-break space (U+FEFF).
pub fn zero_width_strip(s: &str) -> String {
    s.chars().filter(|c| !is_zero_width_removed(*c)).collect()
}

fn is_zero_width_removed(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}')
}

/// Convert CRLF and lone CR line endings to LF.
pub fn normalize_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_cr = false;
    for c in s.chars() {
        match c {
            '\r' => {
                out.push('\n');
                prev_cr = true;
            }
            '\n' => {
                // The LF of a CRLF pair was already covered by the CR.
                if !prev_cr {
                    out.push('\n');
                }
                prev_cr = false;
            }
            _ => {
                out.push(c);
                prev_cr = false;
            }
        }
    }
    out
}

/// Terminal display width: 0 for combining / zero-width characters and
/// control characters, 2 for CJK / emoji / fullwidth characters and 1 for
/// everything else.
///
/// ANSI escape sequences are skipped, so colored text measures as its
/// visible content. Emoji ZWJ sequences are counted per code point and come
/// out too wide; East Asian Ambiguous characters are counted as 1.
pub fn visible_width(s: &str) -> i64 {
    let chars: Vec<char> = s.chars().collect();
    visible_width_chars(&chars)
}

fn visible_width_chars(chars: &[char]) -> i64 {
    let mut width: i64 = 0;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '\u{1b}' {
            i = ansi_sequence_end(chars, i);
        } else {
            width = width.saturating_add(cell_width(c));
            i += 1;
        }
    }
    width
}

/// Width of a single character in terminal cells.
fn cell_width(c: char) -> i64 {
    if c.is_control() || is_zero_width(c) {
        0
    } else if is_wide_char(c) {
        2
    } else {
        1
    }
}

/// Approximate zero-width test: combining marks, bidi marks, variation
/// selectors, emoji modifiers, tag characters and Hangul medial/final jamo.
fn is_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'                    // soft hyphen
            | '\u{0300}'..='\u{036F}'  // combining diacritics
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
            | '\u{1160}'..='\u{11FF}'  // Hangul medial/final jamo
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{200B}'..='\u{200F}'  // zero-width characters and bidi marks
            | '\u{202A}'..='\u{202E}'  // bidi embedding controls
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'  // variation selectors
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{FEFF}'
            | '\u{1F3FB}'..='\u{1F3FF}' // emoji modifiers (skin tones)
            | '\u{E0020}'..='\u{E007F}' // tag characters
    )
}

/// Approximate East Asian Wide/Fullwidth test for the common CJK, Hangul,
/// kana and emoji ranges.
fn is_wide_char(c: char) -> bool {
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

/// Remove ANSI escape sequences (CSI like `ESC[31m`, OSC like `ESC]8;;url` and
/// simple two-character escapes), keeping all other text untouched.
pub fn ansi_strip(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '\u{1b}' {
            i = ansi_sequence_end(&chars, i);
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Number of characters left after removing ANSI escape sequences.
pub fn ansi_len(s: &str) -> i64 {
    i64::try_from(ansi_strip(s).chars().count()).map_or(i64::MAX, |n| n)
}

/// Index just past an ANSI escape sequence starting at `start` (which must
/// point at ESC). A lone ESC is consumed on its own.
fn ansi_sequence_end(chars: &[char], start: usize) -> usize {
    let mut i = start + 1;
    match chars.get(i) {
        Some('[') => {
            i += 1;
            // Parameter bytes (0x30..=0x3F) and intermediate bytes (0x20..=0x2F).
            while let Some(&b) = chars.get(i) {
                if ('\u{20}'..='\u{3F}').contains(&b) {
                    i += 1;
                } else {
                    break;
                }
            }
            // Final byte (0x40..=0x7E).
            if let Some(&b) = chars.get(i) {
                if ('\u{40}'..='\u{7E}').contains(&b) {
                    i += 1;
                }
            }
        }
        Some(']') => {
            i += 1;
            // OSC runs until BEL or ST (ESC '\').
            while let Some(&b) = chars.get(i) {
                if b == '\u{07}' {
                    i += 1;
                    break;
                }
                if b == '\u{1b}' && chars.get(i + 1) == Some(&'\\') {
                    i += 2;
                    break;
                }
                i += 1;
            }
        }
        Some(&b) if ('\u{40}'..='\u{5F}').contains(&b) => {
            i += 1; // Two-character escape such as ESC c.
        }
        Some(&b) if ('\u{20}'..='\u{2F}').contains(&b) => {
            i += 1; // Intermediate byte, followed by a final byte.
            if let Some(&f) = chars.get(i) {
                if ('\u{30}'..='\u{7E}').contains(&f) {
                    i += 1;
                }
            }
        }
        _ => {}
    }
    i
}

/// Truncate `s` to at most `width` terminal cells and append the ellipsis
/// `…` when something was cut.
///
/// Strings that already fit are returned unchanged (ANSI sequences
/// included). Otherwise one cell is reserved for the ellipsis, ANSI
/// sequences are copied without counting, and a character that would cross
/// the limit stops the scan. A non-positive width yields an empty string.
pub fn truncate_width(s: &str, width: i64) -> String {
    let chars: Vec<char> = s.chars().collect();
    let total = visible_width_chars(&chars);
    if width < 0 || (width == 0 && total > 0) {
        return String::new();
    }
    if total <= width {
        return s.to_string();
    }
    // width >= 1 here: one cell is reserved for the ellipsis.
    let budget = width - 1;
    let mut out = String::with_capacity(s.len());
    let mut used: i64 = 0;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '\u{1b}' {
            let end = ansi_sequence_end(&chars, i);
            if let Some(seq) = chars.get(i..end) {
                for &e in seq {
                    out.push(e);
                }
            }
            i = end;
            continue;
        }
        let w = cell_width(c);
        if used.saturating_add(w) > budget {
            break;
        }
        out.push(c);
        used = used.saturating_add(w);
        i += 1;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn strip_accents_deep_folds_latin1_and_combining_marks() -> rusqlite::Result<()> {
        let conn = db()?;
        let call = |text: &str| -> rusqlite::Result<String> {
            conn.query_row("select strip_accents_deep(?1)", [text], |row| row.get(0))
        };
        assert_eq!(call("Crème brûlée")?, "Creme brulee");
        assert_eq!(call("e\u{301}")?, "e");
        // Greek and Cyrillic use the same combining mark block.
        assert_eq!(call("α\u{301}β")?, "αβ");
        assert_eq!(call("Привет")?, "Привет");
        assert_eq!(call("日本語")?, "日本語");
        Ok(())
    }

    #[test]
    fn script_counts_reports_each_script() -> rusqlite::Result<()> {
        let conn = db()?;
        let counts: String = conn.query_row(
            "select script_counts('abc 日本 ひら カナ 한글 Привет مرحبا')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            counts,
            r#"{"latin":3,"cjk":2,"hiragana":2,"katakana":2,"hangul":2,"cyrillic":6,"arabic":5,"other":0}"#
        );
        // Greek has no dedicated bucket and lands in "other".
        let greek: String =
            conn.query_row("select script_counts('αβγ')", [], |row| row.get(0))?;
        assert_eq!(
            greek,
            r#"{"latin":0,"cjk":0,"hiragana":0,"katakana":0,"hangul":0,"cyrillic":0,"arabic":0,"other":3}"#
        );
        Ok(())
    }

    #[test]
    fn direction_and_invisible_characters() -> rusqlite::Result<()> {
        let conn = db()?;
        let rtl = |text: &str| -> rusqlite::Result<i64> {
            conn.query_row("select is_rtl(?1)", [text], |row| row.get(0))
        };
        assert_eq!(rtl("hello")?, 0);
        assert_eq!(rtl("hello مرحبا")?, 1);
        assert_eq!(rtl("שלום")?, 1);

        let bidi: String = conn.query_row(
            "select bidi_strip(?1)",
            ["a\u{200E}b\u{202A}c\u{202E}d\u{2066}e\u{2069}f"],
            |row| row.get(0),
        )?;
        assert_eq!(bidi, "abcdef");

        let zero: String = conn.query_row(
            "select zero_width_strip(?1)",
            ["a\u{200B}\u{200C}\u{200D}\u{FEFF}\u{2060}b"],
            |row| row.get(0),
        )?;
        assert_eq!(zero, "ab");
        Ok(())
    }

    #[test]
    fn newlines_are_normalized_to_lf() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "select normalize_newlines(?1)",
            ["a\r\nb\rc\nd\r\n\r\n"],
            |row| row.get(0),
        )?;
        assert_eq!(out, "a\nb\nc\nd\n\n");
        Ok(())
    }

    #[test]
    fn ansi_sequences_are_removed_and_not_counted() -> rusqlite::Result<()> {
        let conn = db()?;
        let colored = "\u{1b}[1;31mred\u{1b}[0m";
        let stripped: String =
            conn.query_row("select ansi_strip(?1)", [colored], |row| row.get(0))?;
        assert_eq!(stripped, "red");
        let len: i64 = conn.query_row("select ansi_len(?1)", [colored], |row| row.get(0))?;
        assert_eq!(len, 3);
        // OSC sequences (for example hyperlinks) end at BEL or ST.
        let osc = "\u{1b}]8;;https://example.com\u{7}link\u{1b}]8;;\u{7}";
        let stripped: String = conn.query_row("select ansi_strip(?1)", [osc], |row| row.get(0))?;
        assert_eq!(stripped, "link");
        Ok(())
    }

    #[test]
    fn visible_width_and_width_truncation() -> rusqlite::Result<()> {
        let conn = db()?;
        let width = |text: &str| -> rusqlite::Result<i64> {
            conn.query_row("select visible_width(?1)", [text], |row| row.get(0))
        };
        assert_eq!(width("abc")?, 3);
        assert_eq!(width("日本")?, 4);
        assert_eq!(width("e\u{301}")?, 1);
        assert_eq!(width("\u{1F600}")?, 2);
        assert_eq!(width("\u{1b}[31mab\u{1b}[0m")?, 2);

        let cut = |text: &str, n: i64| -> rusqlite::Result<String> {
            conn.query_row(
                "select truncate_width(?1, ?2)",
                rusqlite::params![text, n],
                |row| row.get(0),
            )
        };
        assert_eq!(cut("abcdef", 10)?, "abcdef");
        assert_eq!(cut("abcdef", 3)?, "ab…");
        assert_eq!(cut("日本語", 4)?, "日…");
        assert_eq!(cut("日本語", 5)?, "日本…");
        assert_eq!(cut("abc", 1)?, "…");
        assert_eq!(cut("abc", 0)?, "");
        Ok(())
    }
}
