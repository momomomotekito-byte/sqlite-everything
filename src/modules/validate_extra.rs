//! Extended validation predicates: ISBN-10, ISBN-13, EAN-13, JWT, IBAN, BIC,
//! credit-card brand detection, MAC addresses, ISO 8601 dates and durations,
//! slugs, IPv4 CIDR blocks and Japanese phone numbers.
//!
//! Every function takes a single TEXT argument; NULL input yields NULL.
//! Predicates return 1 for a valid value and 0 otherwise, while
//! `credit_card_brand` returns a lowercase brand name (or `unknown`).
//! Malformed input never raises an error. Checksum-based identifiers ignore
//! spaces and hyphens before validation.

use std::borrow::Cow;
use std::net::Ipv4Addr;

use rusqlite::functions::Context;

use crate::util::{flags, opt_s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("is_isbn10", 1, flags(), |ctx| predicate(ctx, is_isbn10))?;
    db.create_scalar_function("is_isbn13", 1, flags(), |ctx| predicate(ctx, is_isbn13))?;
    db.create_scalar_function("is_ean13", 1, flags(), |ctx| predicate(ctx, is_ean13))?;
    db.create_scalar_function("is_jwt", 1, flags(), |ctx| predicate(ctx, is_jwt))?;
    db.create_scalar_function("is_iban", 1, flags(), |ctx| predicate(ctx, is_iban))?;
    db.create_scalar_function("is_bic", 1, flags(), |ctx| predicate(ctx, is_bic))?;
    db.create_scalar_function("credit_card_brand", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| credit_card_brand(&t)))
    })?;
    db.create_scalar_function("is_mac", 1, flags(), |ctx| predicate(ctx, is_mac))?;
    db.create_scalar_function("is_iso8601", 1, flags(), |ctx| predicate(ctx, is_iso8601))?;
    db.create_scalar_function("is_duration_iso8601", 1, flags(), |ctx| {
        predicate(ctx, is_duration_iso8601)
    })?;
    db.create_scalar_function("is_slug", 1, flags(), |ctx| predicate(ctx, is_slug))?;
    db.create_scalar_function("is_ipv4_cidr", 1, flags(), |ctx| {
        predicate(ctx, is_ipv4_cidr)
    })?;
    db.create_scalar_function("is_japanese_phone", 1, flags(), |ctx| {
        predicate(ctx, is_japanese_phone)
    })?;
    Ok(())
}

/// Runs a boolean predicate over the first argument, propagating NULL.
fn predicate(ctx: &Context<'_>, f: fn(&str) -> bool) -> rusqlite::Result<Option<i64>> {
    Ok(opt_s(ctx, 0)?.map(|t| f(&t) as i64))
}

/// Strips the separators commonly used to group identifier digits, without
/// allocating when the input is already compact.
fn compact(s: &str) -> Cow<'_, str> {
    if s.chars().any(|c| c.is_whitespace() || c == '-') {
        Cow::Owned(
            s.chars()
                .filter(|c| !c.is_whitespace() && *c != '-')
                .collect(),
        )
    } else {
        Cow::Borrowed(s)
    }
}

/// EAN-13 checksum: weights alternate 1 and 3 from the left, total mod 10 is 0.
fn ean13_checksum_ok(t: &str) -> bool {
    if t.len() != 13 {
        return false;
    }
    let mut sum = 0u32;
    for (i, c) in t.chars().enumerate() {
        let d = match c.to_digit(10) {
            Some(d) => d,
            None => return false,
        };
        sum += if i % 2 == 0 { d } else { d * 3 };
    }
    sum % 10 == 0
}

/// ISBN-10: 9 digits plus a check digit that may be `X` (value 10).
fn is_isbn10(s: &str) -> bool {
    let t = compact(s);
    if t.len() != 10 {
        return false;
    }
    let mut sum = 0i64;
    for (i, c) in t.chars().enumerate() {
        let d = match c {
            '0'..='9' => c as i64 - '0' as i64,
            'X' | 'x' if i == 9 => 10,
            _ => return false,
        };
        sum += (10 - i as i64) * d;
    }
    sum % 11 == 0
}

/// ISBN-13: an EAN-13 with a 978 or 979 bookland prefix.
fn is_isbn13(s: &str) -> bool {
    let t = compact(s);
    t.len() == 13 && (t.starts_with("978") || t.starts_with("979")) && ean13_checksum_ok(&t)
}

/// EAN-13: exactly 13 digits with a valid check digit.
fn is_ean13(s: &str) -> bool {
    let t = compact(s);
    t.len() == 13 && ean13_checksum_ok(&t)
}

/// One non-empty base64url segment (RFC 4648 section 5, unpadded per RFC 7515).
fn base64url_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() % 4 != 1
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// JWT: exactly three dot-separated, non-empty base64url segments.
fn is_jwt(s: &str) -> bool {
    let mut parts = s.trim().split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(header), Some(payload), Some(signature), None) => {
            base64url_segment(header) && base64url_segment(payload) && base64url_segment(signature)
        }
        _ => false,
    }
}

/// IBAN: two-letter country code, two check digits, then alphanumerics, with
/// the standard mod-97 check equal to 1. Spaces are ignored and the length is
/// checked against the country's registered format when the country is known.
fn is_iban(s: &str) -> bool {
    // Single allocation: drop whitespace and uppercase ASCII in one pass.
    let t: String = s
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if !(15..=34).contains(&t.len()) {
        return false;
    }
    let b = t.as_bytes();
    if !b[0..2].iter().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if !b[2..4].iter().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if !b[4..].iter().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    // The first two characters are ASCII letters, so this slice is safe.
    if let Some(expected) = iban_country_length(&t[..2]) {
        if t.len() != expected {
            return false;
        }
    }
    // Move the country code and check digits to the end, then fold every
    // character into the running remainder (letters expand to 10..=35).
    // Folding keeps the accumulator below 97 * 100, so u32 never overflows.
    let mut rem: u32 = 0;
    for &c in b[4..].iter().chain(b[0..4].iter()) {
        if c.is_ascii_digit() {
            rem = (rem * 10 + u32::from(c - b'0')) % 97;
        } else {
            rem = (rem * 100 + u32::from(c - b'A') + 10) % 97;
        }
    }
    rem == 1
}

/// Registered IBAN length per country (SWIFT IBAN Registry).
/// Unknown country codes fall back to the generic 15..=34 bounds.
fn iban_country_length(cc: &str) -> Option<usize> {
    Some(match cc {
        "AD" => 24,
        "AE" => 23,
        "AL" => 28,
        "AT" => 20,
        "AZ" => 28,
        "BA" => 20,
        "BE" => 16,
        "BG" => 22,
        "BH" => 22,
        "BI" => 27,
        "BR" => 29,
        "BY" => 28,
        "CH" => 21,
        "CR" => 22,
        "CY" => 28,
        "CZ" => 24,
        "DE" => 22,
        "DJ" => 27,
        "DK" => 18,
        "DO" => 28,
        "EE" => 20,
        "EG" => 29,
        "ES" => 24,
        "FI" => 18,
        "FK" => 18,
        "FO" => 18,
        "FR" => 27,
        "GB" => 22,
        "GE" => 22,
        "GI" => 23,
        "GL" => 18,
        "GR" => 27,
        "GT" => 28,
        "HN" => 28,
        "HR" => 21,
        "HU" => 28,
        "IE" => 22,
        "IL" => 23,
        "IQ" => 23,
        "IS" => 26,
        "IT" => 27,
        "JO" => 30,
        "KW" => 30,
        "KZ" => 20,
        "LB" => 28,
        "LC" => 32,
        "LI" => 21,
        "LT" => 20,
        "LU" => 20,
        "LV" => 21,
        "LY" => 25,
        "MC" => 27,
        "MD" => 24,
        "ME" => 22,
        "MK" => 19,
        "MN" => 20,
        "MR" => 27,
        "MT" => 31,
        "MU" => 30,
        "NI" => 28,
        "NL" => 18,
        "NO" => 15,
        "OM" => 23,
        "PK" => 24,
        "PL" => 28,
        "PS" => 29,
        "PT" => 25,
        "QA" => 29,
        "RO" => 24,
        "RS" => 22,
        "RU" => 33,
        "SA" => 24,
        "SC" => 31,
        "SD" => 18,
        "SE" => 24,
        "SI" => 19,
        "SK" => 24,
        "SM" => 27,
        "SO" => 23,
        "ST" => 25,
        "SV" => 28,
        "TL" => 23,
        "TN" => 24,
        "TR" => 26,
        "UA" => 29,
        "VA" => 22,
        "VG" => 24,
        "XK" => 20,
        "YE" => 30,
        _ => return None,
    })
}

/// BIC/SWIFT (ISO 9362): four letters of business party prefix, two letters
/// of country code, two alphanumeric location characters and an optional
/// three-character alphanumeric branch code.
fn is_bic(s: &str) -> bool {
    let t = s.trim();
    if !matches!(t.len(), 8 | 11) {
        return false;
    }
    let b = t.as_bytes();
    b[..6].iter().all(|c| c.is_ascii_alphabetic())
        && b[6..].iter().all(|c| c.is_ascii_alphanumeric())
}

/// Card network inferred from the issuer identification number. Non-digit
/// characters are ignored, and the digit count must be plausible for the
/// detected network.
fn credit_card_brand(s: &str) -> String {
    let digits: Cow<'_, str> = if s.bytes().all(|b| b.is_ascii_digit()) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(s.chars().filter(|c| c.is_ascii_digit()).collect())
    };
    card_brand(digits.as_ref()).to_string()
}

/// Brand name for a string of digits; `unknown` when the prefix or the length
/// does not match a known network.
fn card_brand(d: &str) -> &'static str {
    if !(12..=19).contains(&d.len()) {
        return "unknown";
    }
    let brand = if d.starts_with('4') {
        "visa"
    } else if d.starts_with("34") || d.starts_with("37") {
        "amex"
    } else if prefix_in(d, 2, 51, 55) || prefix_in(d, 4, 2221, 2720) {
        "mastercard"
    } else if d.starts_with("6011")
        || d.starts_with("65")
        || prefix_in(d, 3, 644, 649)
        || prefix_in(d, 6, 622126, 622925)
    {
        // Discover is tested before UnionPay on purpose: 622126..=622925 is a
        // Discover range that also starts with UnionPay's "62".
        "discover"
    } else if prefix_in(d, 4, 3528, 3589) {
        "jcb"
    } else if d.starts_with("62") {
        "unionpay"
    } else {
        return "unknown";
    };
    if brand_length_ok(brand, d.len()) {
        brand
    } else {
        "unknown"
    }
}

/// Plausible digit counts for each network (ISO/IEC 7812 identification).
fn brand_length_ok(brand: &str, len: usize) -> bool {
    match brand {
        "visa" => matches!(len, 13 | 16 | 19),
        "mastercard" => len == 16,
        "amex" => len == 15,
        "discover" | "jcb" | "unionpay" => (16..=19).contains(&len),
        _ => false,
    }
}

/// Parses the first `n` digits and checks whether they fall in `lo..=hi`.
fn prefix_in(d: &str, n: usize, lo: u32, hi: u32) -> bool {
    let head = match d.get(..n) {
        Some(head) => head,
        None => return false,
    };
    match head.parse::<u32>() {
        Ok(v) => (lo..=hi).contains(&v),
        Err(_) => false,
    }
}

/// MAC-48 address: six two-digit hex octets separated by `:` or `-`, using
/// the same separator throughout.
fn is_mac(s: &str) -> bool {
    let t = s.trim();
    let (sep, other) = if t.contains(':') {
        (':', '-')
    } else if t.contains('-') {
        ('-', ':')
    } else {
        return false;
    };
    if t.contains(other) {
        return false;
    }
    let mut octets = 0;
    for part in t.split(sep) {
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        octets += 1;
    }
    octets == 6
}

// ---------------------------------------------------------------------------
// ISO 8601 helpers
// ---------------------------------------------------------------------------

/// Parses exactly `width` ASCII digits.
fn fixed_digits(s: &str, width: usize) -> Option<u32> {
    if s.len() != width || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn is_leap_year(y: u32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Proleptic Gregorian calendar check (year 0000 is allowed by ISO 8601).
fn is_valid_ymd(y: u32, m: u32, d: u32) -> bool {
    let max_day = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    (1..=max_day).contains(&d)
}

/// ISO 8601 calendar date in extended format: `YYYY-MM-DD`.
fn is_iso_date(d: &str) -> bool {
    let mut parts = d.split('-');
    let (y, m, day) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(y), Some(m), Some(day), None) => (y, m, day),
        _ => return false,
    };
    match (fixed_digits(y, 4), fixed_digits(m, 2), fixed_digits(day, 2)) {
        (Some(y), Some(m), Some(day)) => is_valid_ymd(y, m, day),
        _ => false,
    }
}

/// ISO 8601 date, date-time or time of day in extended format:
/// `YYYY-MM-DD`, `YYYY-MM-DDThh:mm[:ss[.fraction]][Z|±hh:mm]` or
/// `hh:mm[:ss[.fraction]]`. `T`/`Z` may be lowercase.
fn is_iso8601(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    match t.find(|c: char| c == 'T' || c == 't') {
        Some(i) => is_iso_date(&t[..i]) && is_iso_time(&t[i + 1..]),
        None => is_iso_date(t) || is_iso_time(t),
    }
}

/// Time of day with an optional timezone designator.
fn is_iso_time(s: &str) -> bool {
    let mut body = s;
    let last = s.as_bytes().last().copied();
    if last == Some(b'Z') || last == Some(b'z') {
        body = &s[..s.len() - 1];
    } else if let Some(i) = s.rfind(|c: char| c == '+' || c == '-') {
        if !is_tz_offset(&s[i..]) {
            return false;
        }
        body = &s[..i];
    }
    is_iso_time_body(body)
}

/// Offset from UTC: `±hh`, `±hhmm` or `±hh:mm`.
fn is_tz_offset(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 2 || (b[0] != b'+' && b[0] != b'-') {
        return false;
    }
    let digits = &b[1..];
    let (h, m): (&[u8], &[u8]) = match digits.len() {
        2 => (digits, &b"00"[..]),
        4 => (&digits[..2], &digits[2..]),
        5 if digits[2] == b':' => (&digits[..2], &digits[3..]),
        _ => return false,
    };
    let two = |x: &[u8]| -> Option<u32> {
        if x.len() == 2 && x.iter().all(|c| c.is_ascii_digit()) {
            Some(u32::from(x[0] - b'0') * 10 + u32::from(x[1] - b'0'))
        } else {
            None
        }
    };
    match (two(h), two(m)) {
        (Some(h), Some(m)) => h <= 23 && m <= 59,
        _ => false,
    }
}

/// `hh:mm[:ss][.fraction]` (comma also accepted as the decimal separator).
fn is_iso_time_body(s: &str) -> bool {
    let (hms, fraction) = match s.find(|c: char| c == '.' || c == ',') {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    if let Some(f) = fraction {
        if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    let mut parts = hms.split(':');
    let (h, m, sec) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), sec, None) => (h, m, sec),
        _ => return false,
    };
    let h = match fixed_digits(h, 2) {
        Some(v) => v,
        None => return false,
    };
    let m = match fixed_digits(m, 2) {
        Some(v) => v,
        None => return false,
    };
    let sec = match sec {
        Some(x) => match fixed_digits(x, 2) {
            Some(v) => Some(v),
            None => return false,
        },
        None => None,
    };
    h <= 23 && m <= 59 && sec.map_or(true, |v| v <= 59)
}

/// ISO 8601 duration: `[-]P[nY][nM][nW][nD][T[nH][nM][nS]]` with at least one
/// component, strictly decreasing units, and no mixing of weeks with other
/// components. A decimal fraction is allowed on the final component only.
fn is_duration_iso8601(s: &str) -> bool {
    let t = s.trim();
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && b[i] == b'-' {
        i += 1;
    }
    if i >= b.len() || b[i] != b'P' {
        return false;
    }
    i += 1;

    let mut in_time = false;
    let mut any = false;
    let mut date_rank = 0u8;
    let mut time_rank = 0u8;
    let mut saw_week = false;
    let mut saw_date = false;
    let mut saw_time = false;

    while i < b.len() {
        if b[i] == b'T' {
            if in_time {
                return false;
            }
            in_time = true;
            i += 1;
            continue;
        }

        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
        let mut has_fraction = false;
        if i < b.len() && (b[i] == b'.' || b[i] == b',') {
            has_fraction = true;
            i += 1;
            let frac_start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == frac_start {
                return false;
            }
        }
        if i >= b.len() {
            return false; // unit designator missing
        }
        let unit = b[i];
        i += 1;
        any = true;

        if in_time {
            let rank = match unit {
                b'H' => 1,
                b'M' => 2,
                b'S' => 3,
                _ => return false,
            };
            if rank <= time_rank {
                return false;
            }
            time_rank = rank;
            saw_time = true;
        } else {
            let rank = match unit {
                b'Y' => 1,
                b'M' => 2,
                b'W' => 3,
                b'D' => 4,
                _ => return false,
            };
            if rank <= date_rank {
                return false;
            }
            date_rank = rank;
            if unit == b'W' {
                saw_week = true;
            } else {
                saw_date = true;
            }
        }

        // A fraction is only meaningful on the smallest (final) component.
        if has_fraction && i != b.len() {
            return false;
        }
    }

    any && (!in_time || saw_time) && !(saw_week && (saw_date || saw_time))
}

/// Slug: lowercase ASCII letters and digits, grouped by single hyphens.
fn is_slug(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// IPv4 CIDR block: a dotted-quad address and a prefix length of 0..=32,
/// written without sign or leading zero.
fn is_ipv4_cidr(s: &str) -> bool {
    let t = s.trim();
    let (addr, prefix) = match t.split_once('/') {
        Some(parts) => parts,
        None => return false,
    };
    if addr.parse::<Ipv4Addr>().is_err() {
        return false;
    }
    if prefix.is_empty() || prefix.len() > 2 || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if prefix.len() > 1 && prefix.starts_with('0') {
        return false;
    }
    match prefix.parse::<u8>() {
        Ok(p) => p <= 32,
        Err(_) => false,
    }
}

/// Japanese domestic phone number: leading 0, 10 or 11 digits, with optional
/// hyphens, spaces or parentheses as separators.
fn is_japanese_phone(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    let mut digits = String::with_capacity(t.len());
    for c in t.chars() {
        match c {
            '0'..='9' => digits.push(c),
            '-' | ' ' | '(' | ')' => {}
            _ => return false,
        }
    }
    let b = digits.as_bytes();
    // 10 digits for landlines, 11 for mobiles/IP phones; the second digit of
    // a real Japanese number is never 0.
    (b.len() == 10 || b.len() == 11) && b[0] == b'0' && b[1] != b'0'
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn scalar_i64(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn scalar_text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn scalar_opt_i64(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn scalar_opt_text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Builds an IBAN with correct check digits so length rules can be tested
    /// independently of the mod-97 checksum.
    fn iban_with_check_digits(country: &str, bban: &str) -> String {
        let mut rem = 0u32;
        for c in format!("{bban}{country}00").chars() {
            if let Some(d) = c.to_digit(10) {
                rem = (rem * 10 + d) % 97;
            } else {
                rem = (rem * 100 + (c as u32 - 'A' as u32) + 10) % 97;
            }
        }
        format!("{country}{:02}{bban}", 98 - rem)
    }

    #[test]
    fn isbn_and_ean_checksums() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar_i64(&db, "SELECT is_isbn10('0-306-40615-2')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_isbn10('080442957X')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_isbn10('0306406153')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_isbn13('978-0-306-40615-7')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_isbn13('9770306406158')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ean13('4006381333931')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_ean13('4006381333932')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ean13('9770306406158')")?, 1);
        Ok(())
    }

    #[test]
    fn jwt_structure() -> rusqlite::Result<()> {
        let db = setup()?;
        let token = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
                     eyJzdWIiOiIxMjM0NTY3ODkwIn0.\
                     dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
        assert_eq!(scalar_i64(&db, &format!("SELECT is_jwt('{token}')"))?, 1);
        assert_eq!(
            scalar_i64(&db, "SELECT is_jwt('eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0')")?,
            0
        );
        assert_eq!(scalar_i64(&db, "SELECT is_jwt('a.b.c')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_jwt('a..b')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_jwt('a+b.c.d')")?, 0);
        // Padded segments are not valid in JWS compact serialization.
        assert_eq!(scalar_i64(&db, "SELECT is_jwt('ab.cd.ef==')")?, 0);
        Ok(())
    }

    #[test]
    fn iban_and_bic() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar_i64(&db, "SELECT is_iban('GB82WEST12345698765432')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_iban('DE89370400440532013000')")?,
            1
        );
        assert_eq!(scalar_i64(&db, "SELECT is_iban('NO9386011117947')")?, 1);
        assert_eq!(
            scalar_i64(&db, "SELECT is_iban('GB82 WEST 1234 5698 7654 32')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_iban('GB83WEST12345698765432')")?,
            0
        );
        // Correct mod-97 but one character too long for GB.
        let wrong_len = iban_with_check_digits("GB", "WEST123456987654321");
        assert_eq!(
            scalar_i64(&db, &format!("SELECT is_iban('{wrong_len}')"))?,
            0
        );
        // Same construction with the registered length is accepted.
        let right_len = iban_with_check_digits("GB", "WEST12345698765432");
        assert_eq!(right_len, "GB82WEST12345698765432");
        assert_eq!(
            scalar_i64(&db, &format!("SELECT is_iban('{right_len}')"))?,
            1
        );

        assert_eq!(scalar_i64(&db, "SELECT is_bic('DEUTDEFF')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_bic('DEUTDEFF500')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_bic('DEUTDEFF5')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_bic('DEUT-DEFF')")?, 0);
        // The bank prefix and country code must be letters.
        assert_eq!(scalar_i64(&db, "SELECT is_bic('1EUTDEFF')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_bic('DEUT1EFF')")?, 0);
        Ok(())
    }

    #[test]
    fn card_brands() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('4111111111111111')")?,
            "visa"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('5500000000000004')")?,
            "mastercard"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('2221000000000009')")?,
            "mastercard"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('340000000000009')")?,
            "amex"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('6011000000000004')")?,
            "discover"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('6221260000000000')")?,
            "discover"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('3530111333300000')")?,
            "jcb"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('6200000000000005')")?,
            "unionpay"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('1234567890123456')")?,
            "unknown"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('4111 1111 1111 1111')")?,
            "visa"
        );
        // Implausible lengths are not attributed to a network.
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('411111111111')")?,
            "unknown"
        );
        assert_eq!(
            scalar_text(&db, "SELECT credit_card_brand('4111111111111111111')")?,
            "visa"
        );
        Ok(())
    }

    #[test]
    fn mac_addresses() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00:1A:2B:3C:4D:5E')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00-1a-2b-3c-4d-5e')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00:1A:2B:3C:4D')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00:1A:2B:3C:4D:5E:6F')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00:1A:2B:3C:4D:ZZ')")?, 0);
        // Mixed separators are rejected.
        assert_eq!(scalar_i64(&db, "SELECT is_mac('00:1A:2B-3C:4D:5E')")?, 0);
        Ok(())
    }

    #[test]
    fn null_input_yields_null() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar_opt_i64(&db, "SELECT is_isbn10(NULL)")?, None);
        assert_eq!(scalar_opt_i64(&db, "SELECT is_mac(NULL)")?, None);
        assert_eq!(
            scalar_opt_text(&db, "SELECT credit_card_brand(NULL)")?,
            None
        );
        // Empty text is not an error either.
        assert_eq!(scalar_i64(&db, "SELECT is_iban('')")?, 0);
        assert_eq!(scalar_text(&db, "SELECT credit_card_brand('')")?, "unknown");
        Ok(())
    }

    #[test]
    fn iso8601_dates_and_times() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('2024-02-29')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('2023-02-29')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('2024-13-01')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('2024-04-31')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('2024-1-01')")?, 0);
        assert_eq!(
            scalar_i64(&db, "SELECT is_iso8601('2024-12-31T23:59:59Z')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_iso8601('2024-12-31t23:59:59.250+09:00')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_iso8601('2024-12-31T24:00:00')")?,
            0
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_iso8601('2024-12-31T23:59:59+0900')")?,
            1
        );
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('23:59:59')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('23:59')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_iso8601('')")?, 0);
        Ok(())
    }

    #[test]
    fn iso8601_durations() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar_i64(&db, "SELECT is_duration_iso8601('P1Y2M3DT4H5M6S')")?,
            1
        );
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('PT30S')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P3W')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('-P1D')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('PT0.5S')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('PT')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P1W2D')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P1D2W')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P1YT')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('P1Y2Y')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_duration_iso8601('1Y')")?, 0);
        Ok(())
    }

    #[test]
    fn slugs_and_ipv4_cidr() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar_i64(&db, "SELECT is_slug('hello-world-2')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_slug('a')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_slug('Hello')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_slug('a--b')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_slug('-a')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_slug('a_b')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('192.168.0.1/24')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('0.0.0.0/0')")?, 1);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('10.0.0.0/33')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('10.0.0.0')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('10.0.0.0/024')")?, 0);
        assert_eq!(scalar_i64(&db, "SELECT is_ipv4_cidr('999.0.0.1/8')")?, 0);
        Ok(())
    }

    #[test]
    fn japanese_phone_numbers() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('03-1234-5678')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('09012345678')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('090-1234-5678')")?,
            1
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('090-1234-567')")?,
            0
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('190-1234-5678')")?,
            0
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('00-1234-5678')")?,
            0
        );
        assert_eq!(
            scalar_i64(&db, "SELECT is_japanese_phone('090-1234-567a')")?,
            0
        );
        Ok(())
    }
}
