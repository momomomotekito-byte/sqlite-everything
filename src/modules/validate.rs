//! Core validation predicates.
//!
//! Each SQL function takes one argument and returns 1 for a valid value and 0
//! otherwise. Surrounding whitespace is ignored. NULL or non-TEXT input is
//! reported as an ordinary SQLite error (never a panic); `is_port` is the
//! exception: it accepts integers, reals and numeric text, and returns 0 for
//! NULL.
//!
//! The predicates are parsed by hand instead of with regular expressions, so
//! there is no per-call regex compilation and no unwrap/expect/indexing on any
//! input, however long or malformed.

use crate::util::{flags, s};
use rusqlite::{Connection, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("is_email", 1, flags(), |ctx| {
        Ok(i64::from(is_email(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_url", 1, flags(), |ctx| {
        Ok(i64::from(is_url(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_ip", 1, flags(), |ctx| Ok(i64::from(is_ip(&s(ctx, 0)?))))?;
    db.create_scalar_function("is_hex", 1, flags(), |ctx| {
        Ok(i64::from(is_hex(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_uuid", 1, flags(), |ctx| {
        Ok(i64::from(is_uuid(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("luhn", 1, flags(), |ctx| Ok(i64::from(luhn(&s(ctx, 0)?))))?;
    db.create_scalar_function("is_ipv4", 1, flags(), |ctx| {
        Ok(i64::from(is_ipv4(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_ipv6", 1, flags(), |ctx| {
        Ok(i64::from(is_ipv6(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_domain", 1, flags(), |ctx| {
        Ok(i64::from(is_domain(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_json", 1, flags(), |ctx| {
        Ok(i64::from(is_json(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("is_port", 1, flags(), |ctx| {
        let ok = match ctx.get::<Option<f64>>(0) {
            Ok(Some(x)) => x.fract() == 0.0 && (1.0..=65535.0).contains(&x),
            _ => match ctx.get::<Option<String>>(0) {
                Ok(Some(text)) => text.trim().parse::<i64>().map_or(false, is_port),
                _ => false,
            },
        };
        Ok(i64::from(ok))
    })?;
    Ok(())
}

/// Practical e-mail check: exactly one `@`, an RFC 5322 dot-atom local part
/// and a DNS domain (or an address literal such as `[192.0.2.1]`).
pub fn is_email(t: &str) -> bool {
    let t = t.trim();
    // 254 is the RFC 5321 limit for a full address; bail out before scanning.
    if t.len() > 254 {
        return false;
    }
    let (local, domain) = match t.rsplit_once('@') {
        Some(parts) => parts,
        None => return false,
    };
    if local.is_empty()
        || domain.is_empty()
        || local.contains('@')
        || domain.contains('@')
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
    {
        return false;
    }
    if !local.chars().all(is_atext) {
        return false;
    }
    if let Some(inner) = domain.strip_prefix('[').and_then(|d| d.strip_suffix(']')) {
        return is_address_literal(inner);
    }
    is_domain(domain)
}

/// RFC 5322 `atext` plus the dot that joins atoms.
fn is_atext(c: char) -> bool {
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
                | '.'
        )
}

/// Contents of an e-mail address literal: an IP address or `IPv6:<addr>`.
fn is_address_literal(inner: &str) -> bool {
    if inner.parse::<IpAddr>().is_ok() {
        return true;
    }
    match inner.split_once(':') {
        Some((tag, rest)) if tag.eq_ignore_ascii_case("IPv6") => rest.parse::<Ipv6Addr>().is_ok(),
        _ => false,
    }
}

/// HTTP(S) URL with a non-empty host and an optional valid port.
pub fn is_url(t: &str) -> bool {
    let t = t.trim();
    let (scheme, rest) = match t.split_once("://") {
        Some(parts) => parts,
        None => return false,
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    if rest.is_empty() || rest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    // Authority ends at the first path, query or fragment delimiter.
    let authority = rest
        .split(|c| c == '/' || c == '?' || c == '#')
        .next()
        .unwrap_or(rest);
    if authority.is_empty() {
        return false;
    }
    // Drop any userinfo ("user:pass@").
    let host_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };
    if host_port.is_empty() {
        return false;
    }
    if let Some(after) = host_port.strip_prefix('[') {
        // Bracketed IPv6 literal, with an optional port after the `]`.
        let (host, tail) = match after.split_once(']') {
            Some(parts) => parts,
            None => return false,
        };
        if host.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        return match tail.strip_prefix(':') {
            Some(port) => is_port_str(port),
            None => tail.is_empty(),
        };
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };
    if port.map_or(false, |p| !is_port_str(p)) {
        return false;
    }
    is_hostname(host)
}

/// Decimal TCP/UDP port in 1..=65535.
fn is_port_str(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 5
        && t.chars().all(|c| c.is_ascii_digit())
        && t.parse::<u16>().map_or(false, |n| n != 0)
}

/// Any IPv4 or IPv6 address; IPv6 scope/zone suffixes (`fe80::1%eth0`) are
/// accepted.
pub fn is_ip(t: &str) -> bool {
    parse_ip(t).is_some()
}

/// Dotted-quad IPv4 address.
pub fn is_ipv4(t: &str) -> bool {
    t.trim().parse::<Ipv4Addr>().is_ok()
}

/// IPv6 address, optionally with a scope/zone suffix.
pub fn is_ipv6(t: &str) -> bool {
    matches!(parse_ip(t), Some(IpAddr::V6(_)))
}

fn parse_ip(t: &str) -> Option<IpAddr> {
    let t = t.trim();
    if let Ok(addr) = t.parse::<IpAddr>() {
        return Some(addr);
    }
    // std does not parse scope ids, so split one off and parse the address.
    let (addr, zone) = t.split_once('%')?;
    if zone.is_empty()
        || !zone
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return None;
    }
    addr.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
}

/// Non-empty string of hexadecimal digits (upper, lower or mixed case). Odd
/// lengths are accepted: `abc` is a valid hexadecimal numeral.
pub fn is_hex(t: &str) -> bool {
    let t = t.trim();
    !t.is_empty() && t.chars().all(|c| c.is_ascii_hexdigit())
}

/// Canonical 8-4-4-4-12 UUID text (case-insensitive).
pub fn is_uuid(t: &str) -> bool {
    let t = t.trim();
    let bytes = t.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Luhn check-digit validation for card and account numbers. ASCII digits are
/// counted from the right; spaces and hyphens between digits are ignored and
/// any other character makes the value invalid. At least two digits are
/// required.
pub fn luhn(t: &str) -> bool {
    let t = t.trim();
    if t.is_empty()
        || !t.as_bytes().first().map_or(false, u8::is_ascii_digit)
        || !t.as_bytes().last().map_or(false, u8::is_ascii_digit)
    {
        return false;
    }
    let mut sum: u64 = 0;
    let mut digits = 0usize;
    let mut double = false;
    for c in t.chars().rev() {
        match c.to_digit(10) {
            Some(d) => {
                let mut d = u64::from(d);
                if double {
                    d *= 2;
                    if d > 9 {
                        d -= 9;
                    }
                }
                sum += d;
                digits += 1;
                double = !double;
            }
            None if c == ' ' || c == '-' => {}
            None => return false,
        }
    }
    digits >= 2 && sum % 10 == 0
}

/// DNS domain name: at least two labels, each a valid host label, and an
/// alphabetic top-level label of two or more characters.
pub fn is_domain(t: &str) -> bool {
    let t = t.trim();
    if !is_hostname(t) {
        return false;
    }
    let mut labels = 0usize;
    let mut last = "";
    for label in t.split('.') {
        labels += 1;
        last = label;
    }
    labels >= 2 && last.len() >= 2 && last.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_hostname(t: &str) -> bool {
    !t.is_empty() && t.len() <= 253 && !t.ends_with('.') && t.split('.').all(is_label)
}

fn is_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Well-formed JSON text (any top-level value).
pub fn is_json(t: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(t).is_ok()
}

/// Whether `n` is a usable TCP/UDP port number (1..=65535).
pub fn is_port(n: i64) -> bool {
    (1..=65535).contains(&n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_accepts_valid_and_rejects_malformed() {
        for ok in [
            "a@b.com",
            "a+b@example.co.jp",
            "user.name@sub.example.org",
            "A@B.COM",
            "x@[192.168.1.1]",
            "x@[IPv6:::1]",
        ] {
            assert!(is_email(ok), "expected valid: {ok}");
        }
        for bad in [
            "",
            "a@b",
            "@b.com",
            "a@.com",
            "a@b..com",
            "a b@c.com",
            "a@@b.com",
            ".a@b.com",
            "a.@b.com",
            "a@b.com.",
            "a@[not-an-ip]",
        ] {
            assert!(!is_email(bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn url_requires_http_scheme_and_host() {
        for ok in [
            "http://example.com",
            "https://example.com/path?q=1#frag",
            "HTTP://EXAMPLE.COM",
            "http://[::1]:8080/",
            "http://user:pass@example.com:443/x",
            "http://localhost",
        ] {
            assert!(is_url(ok), "expected valid: {ok}");
        }
        for bad in [
            "",
            "example.com",
            "ftp://example.com",
            "http://",
            "http:///path",
            "http://exa mple.com",
            "http://:80",
            "http://example.com:70000",
            "http://[::1",
        ] {
            assert!(!is_url(bad), "expected invalid: {bad}");
        }
    }

    #[test]
    fn ip_families_and_zone_ids() {
        assert!(is_ip("1.2.3.4"));
        assert!(is_ip(" 2001:db8::1 "));
        assert!(is_ip("fe80::1%eth0"));
        assert!(is_ipv6("fe80::1%eth0"));
        assert!(is_ipv4("192.168.0.1"));
        assert!(!is_ipv4("fe80::1%eth0"));
        assert!(!is_ipv4("::1"));
        assert!(!is_ipv6("1.2.3.4"));
        assert!(!is_ipv6("fe80::1%"));
        assert!(!is_ip("1.2.3.4%eth0"));
        assert!(!is_ip("1.2.3.256"));
        assert!(!is_ip(""));
    }

    #[test]
    fn hex_uuid_and_luhn_edges() {
        assert!(is_hex("deadBEEF"));
        assert!(is_hex("abc")); // odd length is still a hexadecimal numeral
        assert!(is_hex(" 0A "));
        assert!(!is_hex(""));
        assert!(!is_hex("0x12"));
        assert!(!is_hex("12 34"));

        assert!(is_uuid("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_uuid("550E8400-E29B-41D4-A716-446655440000"));
        assert!(!is_uuid("550e8400e29b41d4a716446655440000")); // no hyphens
        assert!(!is_uuid("550e8400-e29b-41d4-a716-44665544000")); // 35 chars
        assert!(!is_uuid("550e8400-e29b-41d4-a716-4466554400000")); // 37 chars
        assert!(!is_uuid("550e8400e-29b-41d4-a716-446655440000")); // hyphen moved

        assert!(luhn("4111 1111 1111 1111"));
        assert!(luhn("4111-1111-1111-1111"));
        assert!(luhn("79927398713"));
        assert!(!luhn("79927398710"));
        assert!(!luhn("1"));
        assert!(!luhn(""));
        assert!(!luhn("4111-1111-1111-111a"));
        assert!(!luhn("-4111111111111111"));
    }

    #[test]
    fn domain_port_and_json() {
        assert!(is_domain("example.com"));
        assert!(is_domain("sub.example.co.jp"));
        assert!(is_domain("xn--p1ai.com"));
        assert!(!is_domain("localhost"));
        assert!(!is_domain("example"));
        assert!(!is_domain("-bad.com"));
        assert!(!is_domain("bad-.com"));
        assert!(!is_domain("example..com"));
        assert!(!is_domain("example.123"));
        assert!(!is_domain("例え.jp"));

        assert!(is_port(1));
        assert!(is_port(65535));
        assert!(!is_port(0));
        assert!(!is_port(65536));
        assert!(!is_port(-1));

        assert!(is_json(r#"{"a": [1, true, null]}"#));
        assert!(is_json("[]"));
        assert!(!is_json(""));
        assert!(!is_json("{"));
        assert!(!is_json("{'a': 1}"));
    }

    #[test]
    fn long_inputs_stay_linear_and_panic_free() {
        let hex = "ab".repeat(500_000);
        assert!(is_hex(&hex));
        assert!(!is_uuid(&hex));
        assert!(!is_email(&format!("{}@example.com", "a".repeat(300))));
        let url = format!("https://example.com/{}", "a".repeat(100_000));
        assert!(is_url(&url));
        assert!(luhn(&"9".repeat(100_000)));
    }

    #[test]
    fn sql_registration_smoke() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        let scalar =
            |sql: &str| -> rusqlite::Result<i64> { db.query_row(sql, [], |row| row.get(0)) };
        assert_eq!(scalar("SELECT is_email('a@b.com')")?, 1);
        assert_eq!(scalar("SELECT is_url('https://example.com')")?, 1);
        assert_eq!(scalar("SELECT is_ip('::1')")?, 1);
        assert_eq!(scalar("SELECT is_hex('abc')")?, 1);
        assert_eq!(
            scalar("SELECT is_uuid('550e8400-e29b-41d4-a716-446655440000')")?,
            1
        );
        assert_eq!(scalar("SELECT luhn('4111111111111111')")?, 1);
        assert_eq!(scalar("SELECT is_ipv4('1.2.3.4')")?, 1);
        assert_eq!(scalar("SELECT is_ipv6('::1')")?, 1);
        assert_eq!(scalar("SELECT is_domain('example.com')")?, 1);
        assert_eq!(scalar("SELECT is_json('{}')")?, 1);
        assert_eq!(scalar("SELECT is_port(443)")?, 1);
        assert_eq!(scalar("SELECT is_port('443')")?, 1);
        assert_eq!(scalar("SELECT is_port(NULL)")?, 0);
        Ok(())
    }
}
