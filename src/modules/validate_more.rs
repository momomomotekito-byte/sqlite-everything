//! Additional validation predicates.
//!
//! Strict e-mail addresses, RFC 1035 domain names, IPv4-mapped IPv6 addresses,
//! ISO 8601 dates and date-times, RFC 3339 timestamps, ISO 639/3166 codes,
//! hexadecimal colors, credit-card and IMEI numbers, VINs, Japanese postal
//! codes and My Numbers, and UUID URNs.
//!
//! Every SQL function takes one TEXT argument and returns 1 for a valid value
//! and 0 otherwise; surrounding whitespace is ignored. NULL or non-TEXT input
//! is reported as an ordinary SQLite error (never a panic). All checks work on
//! bytes or characters with fixed bounds, so malformed or very long input stays
//! cheap.

use std::net::Ipv6Addr;

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("is_email_rfc", 1, flags(), |ctx| {
        Ok(i64::from(is_email_rfc(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_domain_name", 1, flags(), |ctx| {
        Ok(i64::from(is_domain_name(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_ipv4_mapped_ipv6", 1, flags(), |ctx| {
        Ok(i64::from(is_ipv4_mapped_ipv6(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_iso8601_date", 1, flags(), |ctx| {
        Ok(i64::from(is_iso8601_date(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_iso8601_datetime", 1, flags(), |ctx| {
        Ok(i64::from(is_iso8601_datetime(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_rfc3339", 1, flags(), |ctx| {
        Ok(i64::from(is_rfc3339(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_iso639_language", 1, flags(), |ctx| {
        Ok(i64::from(is_iso639_language(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_iso3166_country", 1, flags(), |ctx| {
        Ok(i64::from(is_iso3166_country(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_color_hex", 1, flags(), |ctx| {
        Ok(i64::from(is_color_hex(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_credit_card_number", 1, flags(), |ctx| {
        Ok(i64::from(is_credit_card_number(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_imei", 1, flags(), |ctx| {
        Ok(i64::from(is_imei(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_vin", 1, flags(), |ctx| {
        Ok(i64::from(is_vin(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_postal_code_jp", 1, flags(), |ctx| {
        Ok(i64::from(is_postal_code_jp(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_my_number_jp", 1, flags(), |ctx| {
        Ok(i64::from(is_my_number_jp(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_uuid_urn", 1, flags(), |ctx| {
        Ok(i64::from(is_uuid_urn(&s(ctx, 0)?)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// E-mail and domain names
// ---------------------------------------------------------------------------

/// Strict e-mail address in RFC 5321/5322 dot-atom form.
///
/// Compared with `is_email` this rejects address literals
/// (`user@[192.0.2.1]`), requires a fully qualified domain name whose
/// top-level label is alphabetic, and enforces the 254-character address,
/// 64-character local part and 253-character domain limits.
pub fn is_email_rfc(t: &str) -> bool {
    let t = t.trim();
    if t.is_empty() || t.len() > 254 {
        return false;
    }
    let (local, domain) = match t.rsplit_once('@') {
        Some(parts) => parts,
        None => return false,
    };
    if local.contains('@') || domain.contains('@') {
        return false;
    }
    is_email_local(local) && is_email_domain(domain)
}

/// Dot-atom local part: non-empty atoms of `atext` joined by single dots, at
/// most 64 characters.
fn is_email_local(local: &str) -> bool {
    !local.is_empty()
        && local.len() <= 64
        && local
            .split('.')
            .all(|atom| !atom.is_empty() && atom.chars().all(atext))
}

/// RFC 5322 `atext`; the dot is a separator, not part of an atom.
fn atext(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '/'
                | '='
                | '?'
                | '^'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
        )
}

/// Domain part of a strict e-mail address: a valid domain name with at least
/// one dot and an alphabetic top-level label of two or more characters.
fn is_email_domain(domain: &str) -> bool {
    if !is_domain_name(domain) {
        return false;
    }
    match domain.rsplit_once('.') {
        Some((_, tld)) => tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()),
        None => false,
    }
}

/// RFC 1035 domain name: non-empty, at most 253 characters, made of
/// dot-separated labels of 1..=63 ASCII letters, digits or hyphens. A label
/// may not start or end with a hyphen (the first character may be a digit, as
/// RFC 1123 allows for host names). The trailing root dot is not accepted.
pub fn is_domain_name(t: &str) -> bool {
    let t = t.trim();
    !t.is_empty() && t.len() <= 253 && t.split('.').all(is_dns_label)
}

/// One RFC 1035 label, with the RFC 1123 relaxation for a leading digit.
fn is_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

// ---------------------------------------------------------------------------
// IPv6
// ---------------------------------------------------------------------------

/// IPv4-mapped IPv6 address: any IPv6 text whose value lies in
/// `::ffff:0:0/96` (for example `::ffff:192.0.2.128` or `::ffff:c000:280`).
pub fn is_ipv4_mapped_ipv6(t: &str) -> bool {
    match t.trim().parse::<Ipv6Addr>() {
        Ok(addr) => matches!(addr.segments(), [0, 0, 0, 0, 0, 0xffff, _, _]),
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// ISO 8601 and RFC 3339
// ---------------------------------------------------------------------------

/// ISO 8601 calendar date in extended format, `YYYY-MM-DD`, with a valid
/// proleptic Gregorian day (year 0000 is accepted, as ISO 8601 allows).
pub fn is_iso8601_date(t: &str) -> bool {
    parse_calendar_date(t.trim()).is_some()
}

/// Parses `YYYY-MM-DD` and validates the day against the month and leap year.
fn parse_calendar_date(d: &str) -> Option<(u32, u32, u32)> {
    let mut parts = d.split('-');
    let (y, m, day) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(y), Some(m), Some(day), None) => (y, m, day),
        _ => return None,
    };
    let y = parse_fixed_u32(y, 4)?;
    let m = parse_fixed_u32(m, 2)?;
    let day = parse_fixed_u32(day, 2)?;
    if day == 0 || day > days_in_month(y, m) {
        return None;
    }
    Some((y, m, day))
}

/// Exactly `width` ASCII digits parsed as an unsigned number.
fn parse_fixed_u32(s: &str, width: usize) -> Option<u32> {
    if s.len() != width || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

/// Number of days in a month; 0 for an invalid month.
fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn leap_year(year: u32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// ISO 8601 date-time in extended format: `YYYY-MM-DDThh:mm:ss` with an
/// optional fractional second (`.` or `,`) and an optional zone designator
/// (`Z`, `±hh`, `±hhmm` or `±hh:mm`). The `T` separator may be lowercase and a
/// leap second (`ss` = 60) is accepted.
pub fn is_iso8601_datetime(t: &str) -> bool {
    let t = t.trim();
    let (date, rest) = match t.split_once(|c: char| c == 'T' || c == 't') {
        Some(parts) => parts,
        None => return false,
    };
    if parse_calendar_date(date).is_none() {
        return false;
    }
    let (body, zone) = split_zone(rest);
    if zone.map_or(false, |z| !iso_zone_ok(z)) {
        return false;
    }
    let (hms, fraction) = match body.find(|c: char| c == '.' || c == ',') {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    fraction.map_or(true, fraction_ok) && parse_hms(hms)
}

/// RFC 3339 date-time: `YYYY-MM-DDThh:mm:ss[.frac](Z|±hh:mm)`. The date must
/// exist, the offset is mandatory and must be `Z` or use a colon, the fraction
/// may only use a dot, and a leap second (`ss` = 60) is accepted.
pub fn is_rfc3339(t: &str) -> bool {
    let t = t.trim();
    let (date, rest) = match t.split_once(|c: char| c == 'T' || c == 't') {
        Some(parts) => parts,
        None => return false,
    };
    if parse_calendar_date(date).is_none() {
        return false;
    }
    let (body, zone) = split_zone(rest);
    let zone = match zone {
        Some(z) => z,
        None => return false,
    };
    if !rfc3339_zone_ok(zone) {
        return false;
    }
    let (hms, fraction) = match body.split_once('.') {
        Some((hms, f)) => (hms, Some(f)),
        None => (body, None),
    };
    fraction.map_or(true, fraction_ok) && parse_hms(hms)
}

/// Splits a trailing zone designator off a time string. The designator is
/// `Z`/`z` or an offset starting at the last `+`/`-`.
fn split_zone(s: &str) -> (&str, Option<&str>) {
    if s.as_bytes()
        .last()
        .map_or(false, |b| *b == b'Z' || *b == b'z')
    {
        // The last byte is ASCII, so both slices end on character boundaries.
        return (&s[..s.len() - 1], Some(&s[s.len() - 1..]));
    }
    match s.rfind(|c: char| c == '+' || c == '-') {
        Some(i) => (&s[..i], Some(&s[i..])),
        None => (s, None),
    }
}

/// Zone designator accepted by ISO 8601: `Z` or `±hh`, `±hhmm`, `±hh:mm`.
fn iso_zone_ok(z: &str) -> bool {
    z.eq_ignore_ascii_case("Z") || matches!(offset_parts(z), Some((h, m, _)) if h <= 23 && m <= 59)
}

/// Zone designator accepted by RFC 3339: `Z` or `±hh:mm` (colon mandatory).
fn rfc3339_zone_ok(z: &str) -> bool {
    z.eq_ignore_ascii_case("Z")
        || matches!(offset_parts(z), Some((h, m, true)) if h <= 23 && m <= 59)
}

/// Parses an offset designator `±hh`, `±hhmm` or `±hh:mm` into hour, minute
/// and whether the colon form was used.
fn offset_parts(z: &str) -> Option<(u32, u32, bool)> {
    let b = z.as_bytes();
    let rest = match b.first() {
        Some(&b'+') | Some(&b'-') => &b[1..],
        _ => return None,
    };
    let (h, m, colon) = match rest.len() {
        2 => (rest, &b"00"[..], false),
        4 => (&rest[..2], &rest[2..], false),
        5 if rest.get(2) == Some(&b':') => (&rest[..2], &rest[3..], true),
        _ => return None,
    };
    match (two_digit_value(h), two_digit_value(m)) {
        (Some(h), Some(m)) => Some((h, m, colon)),
        _ => None,
    }
}

/// Value of exactly two ASCII digits.
fn two_digit_value(x: &[u8]) -> Option<u32> {
    match x {
        [a, b] if a.is_ascii_digit() && b.is_ascii_digit() => {
            Some(u32::from(*a - b'0') * 10 + u32::from(*b - b'0'))
        }
        _ => None,
    }
}

/// A non-empty run of ASCII digits.
fn fraction_ok(fraction: &str) -> bool {
    !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit())
}

/// `hh:mm:ss` with every field two digits and in range; a leap second
/// (`ss` = 60) is accepted.
fn parse_hms(s: &str) -> bool {
    let mut parts = s.split(':');
    let (h, m, sec) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), Some(sec), None) => (h, m, sec),
        _ => return false,
    };
    match (
        parse_fixed_u32(h, 2),
        parse_fixed_u32(m, 2),
        parse_fixed_u32(sec, 2),
    ) {
        (Some(h), Some(m), Some(sec)) => h <= 23 && m <= 59 && sec <= 60,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Language, country and color codes
// ---------------------------------------------------------------------------

/// ISO 639 language code in its two- or three-letter lowercase form (`ja`,
/// `jpn`). Membership in the registry is not checked.
pub fn is_iso639_language(t: &str) -> bool {
    let t = t.trim();
    (2..=3).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_lowercase())
}

/// ISO 3166-1 alpha-2 country code: exactly two uppercase ASCII letters.
/// Membership in the registry is not checked.
pub fn is_iso3166_country(t: &str) -> bool {
    let t = t.trim();
    t.len() == 2 && t.bytes().all(|b| b.is_ascii_uppercase())
}

/// CSS hexadecimal color: `#rgb`, `#rrggbb` or `#rrggbbaa` (letters may be
/// upper or lower case).
pub fn is_color_hex(t: &str) -> bool {
    let t = t.trim();
    match t.strip_prefix('#') {
        Some(digits) => {
            matches!(digits.len(), 3 | 6 | 8) && digits.bytes().all(|b| b.is_ascii_hexdigit())
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Numeric identifiers
// ---------------------------------------------------------------------------

/// Payment card number: 12 to 19 digits (spaces and hyphens between digits
/// are ignored) with a valid Luhn check digit.
pub fn is_credit_card_number(t: &str) -> bool {
    match compact_digits(t) {
        Some(digits) => (12..=19).contains(&digits.len()) && luhn_valid(&digits),
        None => false,
    }
}

/// IMEI: exactly 15 digits (separators allowed) with a valid Luhn check
/// digit.
pub fn is_imei(t: &str) -> bool {
    match compact_digits(t) {
        Some(digits) => digits.len() == 15 && luhn_valid(&digits),
        None => false,
    }
}

/// ASCII digits of `t` with spaces and hyphens removed; `None` when any other
/// character is present or no digit remains.
fn compact_digits(t: &str) -> Option<String> {
    let t = t.trim();
    let mut digits = String::with_capacity(t.len());
    for c in t.chars() {
        match c {
            '0'..='9' => digits.push(c),
            ' ' | '-' => {}
            _ => return None,
        }
    }
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

/// Luhn (mod-10) check over a string of ASCII digits.
fn luhn_valid(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut count = 0usize;
    let mut double = false;
    for c in digits.chars().rev() {
        let mut d = match c.to_digit(10) {
            Some(d) => d,
            None => return false,
        };
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        count += 1;
        double = !double;
    }
    count >= 2 && sum % 10 == 0
}

/// Japanese My Number (national ID number): 12 digits whose final digit matches the
/// check digit from the corresponding ordinance. Weights are 2..=7 counted
/// from the right of the 11-digit body; a remainder of 0 or 1 yields a check
/// digit of 0. Spaces and hyphens are ignored.
pub fn is_my_number_jp(t: &str) -> bool {
    let digits = match compact_digits(t) {
        Some(digits) => digits,
        None => return false,
    };
    if digits.len() != 12 {
        return false;
    }
    let mut sum = 0u32;
    for (n, c) in digits.chars().rev().skip(1).enumerate() {
        let d = match c.to_digit(10) {
            Some(d) => d,
            None => return false,
        };
        sum += d * (((n as u32) % 6) + 2);
    }
    let expected = match 11 - sum % 11 {
        x if x >= 10 => 0,
        x => x,
    };
    digits.chars().last().and_then(|c| c.to_digit(10)) == Some(expected)
}

// ---------------------------------------------------------------------------
// VIN, Japanese postal codes and UUID URNs
// ---------------------------------------------------------------------------

/// VIN (ISO 3779): exactly 17 characters, digits or uppercase letters other
/// than `I`, `O` and `Q` (excluded to avoid confusion with 1 and 0).
pub fn is_vin(t: &str) -> bool {
    let t = t.trim();
    t.len() == 17
        && t.bytes().all(|b| {
            b.is_ascii_digit() || (b.is_ascii_uppercase() && !matches!(b, b'I' | b'O' | b'Q'))
        })
}

/// Japanese postal code: seven digits, optionally written as `ddd-dddd`.
pub fn is_postal_code_jp(t: &str) -> bool {
    let t = t.trim();
    match t.split_once('-') {
        Some((head, tail)) => {
            head.len() == 3
                && tail.len() == 4
                && head.bytes().all(|b| b.is_ascii_digit())
                && tail.bytes().all(|b| b.is_ascii_digit())
        }
        None => t.len() == 7 && t.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// UUID URN (RFC 8141): `urn:uuid:` followed by a canonical 8-4-4-4-12 UUID.
/// The `urn` scheme and `uuid` namespace identifier are case-insensitive, as
/// is the hexadecimal UUID text.
pub fn is_uuid_urn(t: &str) -> bool {
    let t = t.trim();
    match t.get(..9) {
        Some(prefix) if prefix.eq_ignore_ascii_case("urn:uuid:") => canonical_uuid(&t[9..]),
        _ => false,
    }
}

/// Canonical 8-4-4-4-12 UUID text (case-insensitive).
fn canonical_uuid(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, &c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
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

    fn scalar(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn email_domain_and_mapped_ipv6() -> rusqlite::Result<()> {
        let db = setup()?;

        for ok in [
            "a@b.co",
            "user.name+tag@example.co.jp",
            "first.last@sub.example.org",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_email_rfc('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "",
            "plain",
            "@example.com",
            "user@",
            ".user@example.com",
            "user.@example.com",
            "user..name@example.com",
            "user name@example.com",
            "user@-example.com",
            "user@example",
            "user@example..com",
            "user@example.com.",
            "user@[192.0.2.1]",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_email_rfc('{bad}')"))?,
                0,
                "{bad}"
            );
        }
        let long_local = format!("{}@example.com", "a".repeat(65));
        assert_eq!(
            scalar(&db, &format!("SELECT is_email_rfc('{long_local}')"))?,
            0
        );

        for ok in [
            "example.com",
            "localhost",
            "a-b.c-d.example",
            "xn--p1ai.com",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_domain_name('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        let long_label = format!("{}.com", "a".repeat(64));
        for bad in [
            "",
            "-bad.com",
            "bad-.com",
            "a..b",
            "a_b.com",
            "例え.jp",
            "example.com.",
            long_label.as_str(),
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_domain_name('{bad}')"))?,
                0,
                "{bad}"
            );
        }

        for ok in [
            "::ffff:192.0.2.128",
            "::FFFF:192.0.2.128",
            "0:0:0:0:0:ffff:192.0.2.128",
            "::ffff:c000:280",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_ipv4_mapped_ipv6('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "",
            "::1",
            "2001:db8::1",
            "192.0.2.1",
            "::ffff:192.0.2.999",
            "::ffff:192.0.2.128%eth0",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_ipv4_mapped_ipv6('{bad}')"))?,
                0,
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn iso_dates_and_rfc3339() -> rusqlite::Result<()> {
        let db = setup()?;

        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2024-02-29')")?, 1);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2000-02-29')")?, 1);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('1900-02-29')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2023-02-29')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2024-13-01')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2024-04-31')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2024-1-01')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('2024-01-00')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('20240101')")?, 0);
        assert_eq!(scalar(&db, "SELECT is_iso8601_date('')")?, 0);

        for ok in [
            "2024-02-29T12:34:56",
            "2024-02-29t12:34:56.789",
            "2024-02-29T12:34:56,5Z",
            "2024-02-29T12:34:56+09:00",
            "2024-02-29T12:34:56+0900",
            "2024-02-29T12:34:56-05",
            "2024-12-31T23:59:60Z",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso8601_datetime('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "2024-02-29 12:34:56",
            "2024-02-29T12:34",
            "2024-02-29T24:00:00",
            "2024-02-29T12:60:00",
            "2024-02-29T12:34:61",
            "2023-02-29T12:34:56",
            "2024-02-29T12:34:56+09:0",
            "2024-02-29T12:34:56+24:00",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso8601_datetime('{bad}')"))?,
                0,
                "{bad}"
            );
        }

        for ok in [
            "2024-02-29T12:34:56Z",
            "2024-02-29t12:34:56z",
            "2024-02-29T12:34:56.789+09:00",
            "2024-02-29T23:59:60Z",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_rfc3339('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "",
            "2024-02-29T12:34:56",
            "2024-02-29T12:34:56+0900",
            "2024-02-29T12:34:56+09",
            "2024-02-29T12:34:56,5Z",
            "2024-02-30T12:00:00Z",
            "2024-02-29T12:34:56+24:00",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_rfc3339('{bad}')"))?,
                0,
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn language_country_and_colors() -> rusqlite::Result<()> {
        let db = setup()?;

        for ok in ["ja", "en", "jpn", "xyz"] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso639_language('{ok}')"))?,
                1
            );
        }
        for bad in ["JA", "e", "engl", "j1", ""] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso639_language('{bad}')"))?,
                0
            );
        }

        for ok in ["JP", "US", "ZZ"] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso3166_country('{ok}')"))?,
                1
            );
        }
        for bad in ["Jp", "J", "JPN", "1P", ""] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_iso3166_country('{bad}')"))?,
                0
            );
        }

        for ok in ["#fff", "#ffffff", "#FF000080", "#0aF"] {
            assert_eq!(scalar(&db, &format!("SELECT is_color_hex('{ok}')"))?, 1);
        }
        for bad in ["fff", "#ff", "#ffff", "#ggg", "#1234567", ""] {
            assert_eq!(scalar(&db, &format!("SELECT is_color_hex('{bad}')"))?, 0);
        }
        Ok(())
    }

    #[test]
    fn card_imei_and_my_number() -> rusqlite::Result<()> {
        let db = setup()?;

        for ok in [
            "4111111111111111",
            "4111 1111 1111 1111",
            "4111-1111-1111-1111",
            "5500000000000004",
            "340000000000009",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_credit_card_number('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "",
            "4111111111111112",
            "41111111111",
            "41111111111111111111",
            "411111111111111a",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_credit_card_number('{bad}')"))?,
                0,
                "{bad}"
            );
        }

        for ok in ["490154203237518", "35-209900-176148-1"] {
            assert_eq!(scalar(&db, &format!("SELECT is_imei('{ok}')"))?, 1, "{ok}");
        }
        for bad in [
            "490154203237519",
            "49015420323751",
            "4901542032375188",
            "abc",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_imei('{bad}')"))?,
                0,
                "{bad}"
            );
        }

        // The last two examples hit the remainder 1 and remainder 0 branches,
        // where the ordinance maps the check digit to 0.
        for ok in [
            "123456789018",
            "987654321093",
            "314159265352",
            "123456789000",
            "100000633520",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_my_number_jp('{ok}')"))?,
                1,
                "{ok}"
            );
        }
        for bad in [
            "123456789019",
            "12345678901",
            "1234567890188",
            "12345678901a",
        ] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_my_number_jp('{bad}')"))?,
                0,
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn vin_postal_and_uuid_urn() -> rusqlite::Result<()> {
        let db = setup()?;

        assert_eq!(scalar(&db, "SELECT is_vin('1M8GDM9AXKP042788')")?, 1);
        for bad in [
            "1M8GDM9AXKP04278",
            "1M8GDM9AXKP0427888",
            "1M8GDM9AXKP04278I",
            "1M8GDM9AXKP04278O",
            "1M8GDM9AXKP04278Q",
            "1m8gdm9axkp042788",
        ] {
            assert_eq!(scalar(&db, &format!("SELECT is_vin('{bad}')"))?, 0, "{bad}");
        }

        for ok in ["123-4567", "1234567", "000-0000"] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_postal_code_jp('{ok}')"))?,
                1
            );
        }
        for bad in ["123-456", "12345678", "123-45678", "abc-defg", ""] {
            assert_eq!(
                scalar(&db, &format!("SELECT is_postal_code_jp('{bad}')"))?,
                0
            );
        }

        for ok in [
            "urn:uuid:550e8400-e29b-41d4-a716-446655440000",
            "URN:UUID:550e8400-e29b-41d4-a716-446655440000",
            "urn:uuid:550E8400-E29B-41D4-A716-446655440000",
        ] {
            assert_eq!(scalar(&db, &format!("SELECT is_uuid_urn('{ok}')"))?, 1);
        }
        for bad in [
            "urn:uuid:550e8400e29b41d4a716446655440000",
            "urn:isbn:550e8400-e29b-41d4-a716-446655440000",
            "uuid:550e8400-e29b-41d4-a716-446655440000",
            "urn:uuid:",
            "",
        ] {
            assert_eq!(scalar(&db, &format!("SELECT is_uuid_urn('{bad}')"))?, 0);
        }
        Ok(())
    }
}
