//! IP address and CIDR helpers (ipnet feature).
//!
//! Scalar functions: ip_to_int, int_to_ip, cidr_contains, cidr_network,
//! cidr_broadcast, cidr_size, ip_is_private, ip_version, ip_is_loopback,
//! ip_in_range, cidr_overlaps, cidr_to_range, cidr_split, cidr_is_subnet.
//!
//! Malformed text yields NULL instead of an error, so the functions are safe
//! to apply to untrusted columns. A SQL NULL argument is still an error, as in
//! every other module of this extension (see `util::s`).
//!
//! The hot paths stay allocation-free: IPv4 text is parsed by hand into a
//! `u32`, CIDR text is parsed once, netmasks are plain bit operations, and
//! result strings are written once into a pre-sized buffer. Only IPv6 text
//! falls back to the standard library parser.

use crate::util::{flags, int, s};
use rusqlite::{Connection, Result};
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Register every IP helper on the connection.
pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("ip_to_int", 1, flags(), |ctx| Ok(ip_to_int(&s(ctx, 0)?)))?;
    db.create_scalar_function("int_to_ip", 1, flags(), |ctx| Ok(int_to_ip(int(ctx, 0)?)))?;
    db.create_scalar_function("cidr_contains", 2, flags(), |ctx| {
        Ok(cidr_contains(&s(ctx, 0)?, &s(ctx, 1)?).map(i64::from))
    })?;
    db.create_scalar_function("cidr_network", 1, flags(), |ctx| {
        Ok(cidr_network(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("cidr_broadcast", 1, flags(), |ctx| {
        Ok(cidr_broadcast(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("cidr_size", 1, flags(), |ctx| Ok(cidr_size(&s(ctx, 0)?)))?;
    db.create_scalar_function("ip_is_private", 1, flags(), |ctx| {
        Ok(ip_is_private(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ip_version", 1, flags(), |ctx| Ok(ip_version(&s(ctx, 0)?)))?;
    db.create_scalar_function("ip_is_loopback", 1, flags(), |ctx| {
        Ok(ip_is_loopback(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ip_in_range", 3, flags(), |ctx| {
        Ok(ip_in_range(&s(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?).map(i64::from))
    })?;
    db.create_scalar_function("cidr_overlaps", 2, flags(), |ctx| {
        Ok(cidr_overlaps(&s(ctx, 0)?, &s(ctx, 1)?).map(i64::from))
    })?;
    db.create_scalar_function("cidr_to_range", 1, flags(), |ctx| {
        Ok(cidr_to_range(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("cidr_split", 2, flags(), |ctx| {
        Ok(cidr_split(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("cidr_is_subnet", 2, flags(), |ctx| {
        Ok(cidr_is_subnet(&s(ctx, 0)?, &s(ctx, 1)?).map(i64::from))
    })?;
    Ok(())
}

/// IPv4 address to its 32-bit integer value; IPv6 yields NULL.
fn ip_to_int(value: &str) -> Option<i64> {
    match parse_ip(value)? {
        IpAddr::V4(addr) => Some(i64::from(u32::from(addr))),
        IpAddr::V6(_) => None,
    }
}

/// 32-bit integer to a dotted-quad IPv4 address; out of range yields NULL.
fn int_to_ip(value: i64) -> Option<String> {
    let raw = u32::try_from(value).ok()?;
    let mut out = String::with_capacity(15);
    push_v4(&mut out, raw);
    Some(out)
}

/// Whether `ip` falls inside `cidr` (1/0); mismatched families are 0.
fn cidr_contains(cidr: &str, ip: &str) -> Option<bool> {
    let (net, prefix) = parse_cidr(cidr)?;
    let addr = parse_ip(ip)?;
    match (net, addr) {
        (IpAddr::V4(net), IpAddr::V4(addr)) => {
            let mask = v4_mask(prefix);
            Some(u32::from(net) & mask == u32::from(addr) & mask)
        }
        (IpAddr::V6(net), IpAddr::V6(addr)) => {
            let mask = v6_mask(prefix);
            Some(u128::from(net) & mask == u128::from(addr) & mask)
        }
        _ => Some(false),
    }
}

/// Normalized network address with prefix, e.g. "10.1.2.3/8" -> "10.0.0.0/8".
fn cidr_network(cidr: &str) -> Option<String> {
    let (addr, prefix) = parse_cidr(cidr)?;
    let mut out = String::with_capacity(48);
    match addr {
        IpAddr::V4(addr) => push_v4(&mut out, u32::from(addr) & v4_mask(prefix)),
        IpAddr::V6(addr) => {
            let _ = write!(
                out,
                "{}",
                Ipv6Addr::from(u128::from(addr) & v6_mask(prefix))
            );
        }
    }
    out.push('/');
    push_u8_dec(&mut out, prefix);
    Some(out)
}

/// Last address in the range, e.g. "10.0.0.0/8" -> "10.255.255.255".
fn cidr_broadcast(cidr: &str) -> Option<String> {
    let (addr, prefix) = parse_cidr(cidr)?;
    Some(match addr {
        IpAddr::V4(addr) => {
            let mut out = String::with_capacity(15);
            push_v4(&mut out, u32::from(addr) | !v4_mask(prefix));
            out
        }
        IpAddr::V6(addr) => Ipv6Addr::from(u128::from(addr) | !v6_mask(prefix)).to_string(),
    })
}

/// Total number of addresses in the range (2^(bits - prefix)); NULL when the
/// count does not fit in a signed 64-bit integer. IPv4 /0 is 2^32, which fits;
/// IPv6 prefixes /0 to /65 do not fit.
fn cidr_size(cidr: &str) -> Option<i64> {
    let (addr, prefix) = parse_cidr(cidr)?;
    let host_bits = family_bits(addr) - u32::from(prefix);
    if host_bits >= 63 {
        return None;
    }
    Some(1i64 << host_bits)
}

/// Whether an address belongs to a private or special-use range (1/0).
///
/// IPv4: 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10 (CGNAT), 127.0.0.0/8,
/// 169.254.0.0/16, 172.16.0.0/12 and 192.168.0.0/16.
/// IPv6: ::/128, ::1/128, fc00::/7 (unique local) and fe80::/10 (link local);
/// IPv4-mapped addresses (::ffff:a.b.c.d) are classified as IPv4.
fn ip_is_private(value: &str) -> Option<i64> {
    let private = match parse_ip(value)? {
        IpAddr::V4(addr) => v4_is_private(addr),
        IpAddr::V6(addr) => v6_is_private(addr),
    };
    Some(i64::from(private))
}

/// Private/special-use check for an IPv4 address.
fn v4_is_private(addr: Ipv4Addr) -> bool {
    let raw = u32::from(addr);
    let a = raw >> 24;
    let b = (raw >> 16) & 0xff;
    a == 0
        || a == 10
        || (a == 100 && (b & 0xc0) == 64)
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 168)
}

/// Private/special-use check for an IPv6 address.
fn v6_is_private(addr: Ipv6Addr) -> bool {
    let raw = u128::from(addr);
    if raw <= 1 {
        // :: (unspecified) and ::1 (loopback).
        return true;
    }
    if let Some(v4) = mapped_v4(addr) {
        return v4_is_private(v4);
    }
    let first = (raw >> 112) as u16;
    (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// IPv4 address embedded in an IPv4-mapped IPv6 address (::ffff:a.b.c.d).
fn mapped_v4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let raw = u128::from(addr);
    if raw >> 32 == 0xffff {
        Some(Ipv4Addr::from((raw & 0xffff_ffff) as u32))
    } else {
        None
    }
}

/// 4 for IPv4, 6 for IPv6.
fn ip_version(value: &str) -> Option<i64> {
    Some(match parse_ip(value)? {
        IpAddr::V4(_) => 4,
        IpAddr::V6(_) => 6,
    })
}

/// Whether the address is a loopback address (127.0.0.0/8 or ::1).
fn ip_is_loopback(value: &str) -> Option<i64> {
    let loopback = match parse_ip(value)? {
        IpAddr::V4(addr) => u32::from(addr) >> 24 == 127,
        IpAddr::V6(addr) => u128::from(addr) == 1,
    };
    Some(i64::from(loopback))
}

/// Whether `ip` lies between `start` and `end` inclusive (1/0). An empty or
/// reversed range is 0, and mismatched address families are 0.
fn ip_in_range(ip: &str, start: &str, end: &str) -> Option<bool> {
    let ip = parse_ip(ip)?;
    let start = parse_ip(start)?;
    let end = parse_ip(end)?;
    match (ip, start, end) {
        (IpAddr::V4(ip), IpAddr::V4(start), IpAddr::V4(end)) => {
            let ip = u32::from(ip);
            Some(u32::from(start) <= ip && ip <= u32::from(end))
        }
        (IpAddr::V6(ip), IpAddr::V6(start), IpAddr::V6(end)) => {
            let ip = u128::from(ip);
            Some(u128::from(start) <= ip && ip <= u128::from(end))
        }
        _ => Some(false),
    }
}

/// Whether two CIDR ranges share at least one address (1/0); mismatched
/// families are 0.
fn cidr_overlaps(a: &str, b: &str) -> Option<bool> {
    let (a_addr, a_prefix) = parse_cidr(a)?;
    let (b_addr, b_prefix) = parse_cidr(b)?;
    match (a_addr, b_addr) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let a_mask = v4_mask(a_prefix);
            let b_mask = v4_mask(b_prefix);
            let a_start = u32::from(a) & a_mask;
            let a_end = a_start | !a_mask;
            let b_start = u32::from(b) & b_mask;
            let b_end = b_start | !b_mask;
            Some(a_start <= b_end && b_start <= a_end)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let a_mask = v6_mask(a_prefix);
            let b_mask = v6_mask(b_prefix);
            let a_start = u128::from(a) & a_mask;
            let a_end = a_start | !a_mask;
            let b_start = u128::from(b) & b_mask;
            let b_end = b_start | !b_mask;
            Some(a_start <= b_end && b_start <= a_end)
        }
        _ => Some(false),
    }
}

/// First and last address of a CIDR range, "start-end".
fn cidr_to_range(cidr: &str) -> Option<String> {
    let (addr, prefix) = parse_cidr(cidr)?;
    Some(match addr {
        IpAddr::V4(addr) => {
            let mask = v4_mask(prefix);
            let start = u32::from(addr) & mask;
            let mut out = String::with_capacity(31);
            push_v4(&mut out, start);
            out.push('-');
            push_v4(&mut out, start | !mask);
            out
        }
        IpAddr::V6(addr) => {
            let mask = v6_mask(prefix);
            let start = u128::from(addr) & mask;
            let mut out = String::with_capacity(79);
            let _ = write!(
                out,
                "{}-{}",
                Ipv6Addr::from(start),
                Ipv6Addr::from(start | !mask)
            );
            out
        }
    })
}

/// Split a CIDR block into subnets of `new_prefix`, joined by '|'. Returns
/// NULL when `new_prefix` is outside `prefix..=bits` or when more than 64
/// subnets would be produced (at most 64 are returned).
fn cidr_split(cidr: &str, new_prefix: i64) -> Option<String> {
    let (addr, prefix) = parse_cidr(cidr)?;
    let bits = family_bits(addr);
    if new_prefix < i64::from(prefix) || new_prefix > i64::from(bits) {
        return None;
    }
    let new_prefix = new_prefix as u8;
    let extra = u32::from(new_prefix) - u32::from(prefix);
    if extra > 6 {
        return None;
    }
    let count = 1u32 << extra;
    let host_bits = bits - u32::from(new_prefix);
    let step = if host_bits >= 128 {
        0
    } else {
        1u128 << host_bits
    };
    let base = match addr {
        IpAddr::V4(addr) => u128::from(u32::from(addr) & v4_mask(prefix)),
        IpAddr::V6(addr) => u128::from(addr) & v6_mask(prefix),
    };
    // Every part shares the same "/new_prefix" suffix, so build it once.
    let mut suffix = String::with_capacity(4);
    suffix.push('/');
    push_u8_dec(&mut suffix, new_prefix);
    let mut out = String::with_capacity(count as usize * 20);
    for i in 0..count {
        if i > 0 {
            out.push('|');
        }
        let value = base + u128::from(i) * step;
        match addr {
            IpAddr::V4(_) => push_v4(&mut out, (value & u128::from(u32::MAX)) as u32),
            IpAddr::V6(_) => {
                let _ = write!(out, "{}", Ipv6Addr::from(value));
            }
        }
        out.push_str(&suffix);
    }
    Some(out)
}

/// Whether every address of `cidr` is also inside `parent` (1/0), i.e. whether
/// `cidr` is a subnet of `parent`; mismatched families are 0.
fn cidr_is_subnet(cidr: &str, parent: &str) -> Option<bool> {
    let (addr, prefix) = parse_cidr(cidr)?;
    let (parent_addr, parent_prefix) = parse_cidr(parent)?;
    match (addr, parent_addr) {
        (IpAddr::V4(addr), IpAddr::V4(parent_addr)) => {
            let mask = v4_mask(prefix);
            let parent_mask = v4_mask(parent_prefix);
            let start = u32::from(addr) & mask;
            let end = start | !mask;
            let parent_start = u32::from(parent_addr) & parent_mask;
            let parent_end = parent_start | !parent_mask;
            Some(parent_start <= start && end <= parent_end)
        }
        (IpAddr::V6(addr), IpAddr::V6(parent_addr)) => {
            let mask = v6_mask(prefix);
            let parent_mask = v6_mask(parent_prefix);
            let start = u128::from(addr) & mask;
            let end = start | !mask;
            let parent_start = u128::from(parent_addr) & parent_mask;
            let parent_end = parent_start | !parent_mask;
            Some(parent_start <= start && end <= parent_end)
        }
        _ => Some(false),
    }
}

/// Parse a single IP address (IPv4 or IPv6), tolerating surrounding spaces.
///
/// IPv4 is the common case and gets a hand-written, allocation-free parser;
/// only strings containing ':' are handed to the standard library (IPv6).
fn parse_ip(value: &str) -> Option<IpAddr> {
    let value = trim_ws(value);
    if let Some(raw) = parse_v4(value) {
        return Some(IpAddr::V4(Ipv4Addr::from(raw)));
    }
    if value.as_bytes().contains(&b':') {
        return value.parse().ok();
    }
    None
}

/// Trim surrounding whitespace like `str::trim`, but skip the Unicode scan
/// when both edges are already ASCII non-whitespace (the common case).
/// An ASCII edge byte that is not ASCII whitespace can never be part of a
/// Unicode whitespace character, so the result is identical.
fn trim_ws(value: &str) -> &str {
    let clean = |edge: Option<&u8>| match edge {
        Some(&byte) => byte.is_ascii() && !byte.is_ascii_whitespace(),
        None => true,
    };
    if clean(value.as_bytes().first()) && clean(value.as_bytes().last()) {
        value
    } else {
        value.trim()
    }
}

/// Parse "address/prefix" into an address and a validated prefix length.
fn parse_cidr(value: &str) -> Option<(IpAddr, u8)> {
    let (addr, prefix) = value.split_once('/')?;
    let addr = parse_ip(addr)?;
    let prefix = parse_prefix(prefix, family_bits(addr))?;
    Some((addr, prefix))
}

/// Parse a decimal prefix length ("/8"), rejecting non-digits, empty text and
/// anything longer than `bits`. Digits are consumed one at a time, so an
/// over-long prefix bails out immediately instead of overflowing.
fn parse_prefix(text: &str, bits: u32) -> Option<u8> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut value: u32 = 0;
    for &byte in text.as_bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
        if value > bits {
            return None;
        }
    }
    Some(value as u8)
}

/// Hand-written dotted-quad parser: exactly four decimal octets 0..=255 with
/// no leading zeros, matching the standard library's rules. Returns the
/// address as a big-endian u32. A single pass over the bytes keeps the
/// accumulator chain short and avoids intermediate allocations.
fn parse_v4(value: &str) -> Option<u32> {
    let mut result: u32 = 0;
    let mut acc: u32 = 0;
    let mut digits: u32 = 0;
    let mut dots: u32 = 0;
    let mut first: u8 = 0;
    for &byte in value.as_bytes() {
        let digit = byte.wrapping_sub(b'0');
        if digit <= 9 {
            if digits == 0 {
                first = byte;
            }
            digits += 1;
            if digits > 3 {
                return None;
            }
            acc = acc * 10 + u32::from(digit);
            if acc > 255 {
                return None;
            }
        } else if byte == b'.' {
            if digits == 0 || (digits > 1 && first == b'0') {
                return None;
            }
            result = (result << 8) | acc;
            acc = 0;
            digits = 0;
            dots += 1;
            if dots > 3 {
                return None;
            }
        } else {
            return None;
        }
    }
    if digits == 0 || (digits > 1 && first == b'0') || dots != 3 {
        return None;
    }
    Some((result << 8) | acc)
}

/// Bit width of an address family (32 for IPv4, 128 for IPv6).
fn family_bits(addr: IpAddr) -> u32 {
    match addr {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    }
}

/// IPv4 netmask for a prefix length, clamped to 0..=32.
fn v4_mask(prefix: u8) -> u32 {
    let bits = prefix.min(32);
    if bits == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(bits))
    }
}

/// IPv6 netmask for a prefix length, clamped to 0..=128.
fn v6_mask(prefix: u8) -> u128 {
    let bits = prefix.min(128);
    if bits == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(bits))
    }
}

/// Append a decimal IPv4 dotted quad to `out`.
fn push_v4(out: &mut String, addr: u32) {
    let [a, b, c, d] = addr.to_be_bytes();
    push_u8_dec(out, a);
    out.push('.');
    push_u8_dec(out, b);
    out.push('.');
    push_u8_dec(out, c);
    out.push('.');
    push_u8_dec(out, d);
}

/// Append a decimal 0..=255 (three digits at most) to `out`.
fn push_u8_dec(out: &mut String, value: u8) {
    if value >= 100 {
        out.push(char::from(b'0' + value / 100));
    }
    if value >= 10 {
        out.push(char::from(b'0' + (value / 10) % 10));
    }
    out.push(char::from(b'0' + value % 10));
}

#[cfg(test)]
mod tests {
    use super::register;
    use rusqlite::Connection;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn query_i64(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get::<_, Option<i64>>(0))
    }

    fn query_text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get::<_, Option<String>>(0))
    }

    #[test]
    fn ip_integer_round_trip() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_i64(&db, "select ip_to_int('192.168.1.1')")?,
            Some(3_232_235_777)
        );
        assert_eq!(
            query_i64(&db, "select ip_to_int(' 192.168.1.1 ')")?,
            Some(3_232_235_777)
        );
        assert_eq!(query_i64(&db, "select ip_to_int('0.0.0.0')")?, Some(0));
        assert_eq!(
            query_i64(&db, "select ip_to_int('255.255.255.255')")?,
            Some(4_294_967_295)
        );
        assert_eq!(
            query_text(&db, "select int_to_ip(3232235777)")?,
            Some("192.168.1.1".to_string())
        );
        assert_eq!(
            query_text(&db, "select int_to_ip(0)")?,
            Some("0.0.0.0".to_string())
        );
        assert_eq!(
            query_text(&db, "select int_to_ip(255)")?,
            Some("0.0.0.255".to_string())
        );
        assert_eq!(query_i64(&db, "select ip_to_int('::1')")?, None);
        assert_eq!(query_i64(&db, "select ip_to_int('bogus')")?, None);
        assert_eq!(query_i64(&db, "select ip_to_int('192.168.01.1')")?, None);
        assert_eq!(query_text(&db, "select int_to_ip(4294967296)")?, None);
        assert_eq!(query_text(&db, "select int_to_ip(-1)")?, None);
        Ok(())
    }

    #[test]
    fn cidr_math() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_i64(&db, "select cidr_contains('10.0.0.0/8', '10.1.2.3')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('10.0.0.0/8', '11.0.0.1')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('0.0.0.0/0', '255.255.255.255')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('10.0.0.0/32', '10.0.0.1')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('10.0.0.0/8', '::1')")?,
            Some(0)
        );
        assert_eq!(
            query_text(&db, "select cidr_network('10.1.2.3/8')")?,
            Some("10.0.0.0/8".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_network('10.1.2.3/32')")?,
            Some("10.1.2.3/32".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_network('10.1.2.3/0')")?,
            Some("0.0.0.0/0".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_broadcast('10.0.0.0/8')")?,
            Some("10.255.255.255".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_broadcast('10.1.2.3/0')")?,
            Some("255.255.255.255".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_broadcast('10.0.0.0/32')")?,
            Some("10.0.0.0".to_string())
        );
        assert_eq!(
            query_i64(&db, "select cidr_size('10.0.0.0/8')")?,
            Some(16_777_216)
        );
        assert_eq!(
            query_i64(&db, "select cidr_size('0.0.0.0/0')")?,
            Some(4_294_967_296)
        );
        assert_eq!(
            query_i64(&db, "select cidr_size('192.168.1.0/30')")?,
            Some(4)
        );
        assert_eq!(
            query_i64(&db, "select cidr_size('192.168.1.0/32')")?,
            Some(1)
        );
        assert_eq!(query_text(&db, "select cidr_network('not-a-cidr')")?, None);
        assert_eq!(query_text(&db, "select cidr_network('10.0.0.0/33')")?, None);
        assert_eq!(query_text(&db, "select cidr_network('10.0.0.0/')")?, None);
        assert_eq!(query_text(&db, "select cidr_network('10.0.0.0/-1')")?, None);
        assert_eq!(
            query_text(&db, "select cidr_network('10.0.0.0/1/8')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn address_classification() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_i64(&db, "select ip_is_private('172.20.1.1')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('172.15.0.1')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('172.32.0.1')")?,
            Some(0)
        );
        assert_eq!(query_i64(&db, "select ip_is_private('10.0.0.1')")?, Some(1));
        assert_eq!(
            query_i64(&db, "select ip_is_private('100.64.0.1')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('100.127.255.255')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('100.128.0.0')")?,
            Some(0)
        );
        assert_eq!(query_i64(&db, "select ip_is_private('8.8.8.8')")?, Some(0));
        assert_eq!(query_i64(&db, "select ip_is_private('fc00::1')")?, Some(1));
        assert_eq!(query_i64(&db, "select ip_is_private('fe80::1')")?, Some(1));
        assert_eq!(query_i64(&db, "select ip_is_private('::1')")?, Some(1));
        assert_eq!(query_i64(&db, "select ip_is_private('::')")?, Some(1));
        assert_eq!(
            query_i64(&db, "select ip_is_private('::ffff:192.168.1.1')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('::ffff:8.8.8.8')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_private('2001:db8::1')")?,
            Some(0)
        );
        assert_eq!(query_i64(&db, "select ip_version('1.2.3.4')")?, Some(4));
        assert_eq!(query_i64(&db, "select ip_version('2001:db8::1')")?, Some(6));
        assert_eq!(
            query_i64(&db, "select ip_is_loopback('127.0.0.1')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_is_loopback('127.255.255.255')")?,
            Some(1)
        );
        assert_eq!(query_i64(&db, "select ip_is_loopback('::1')")?, Some(1));
        assert_eq!(query_i64(&db, "select ip_is_loopback('8.8.8.8')")?, Some(0));
        assert_eq!(query_i64(&db, "select ip_version('bogus')")?, None);
        assert_eq!(query_i64(&db, "select ip_is_private('bogus')")?, None);
        Ok(())
    }

    #[test]
    fn ipv6_cidr() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(&db, "select cidr_network('2001:db8::1/32')")?,
            Some("2001:db8::/32".to_string())
        );
        assert_eq!(
            query_i64(
                &db,
                "select cidr_contains('2001:db8::/32', '2001:db8:1::1')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('2001:db8::/32', '2001:db9::1')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('::/0', '2001:db8::1')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_contains('2001:db8::/128', '2001:db8::1')")?,
            Some(0)
        );
        assert_eq!(
            query_text(&db, "select cidr_network('::/0')")?,
            Some("::/0".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_broadcast('::/0')")?,
            Some("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".to_string())
        );
        assert_eq!(query_i64(&db, "select cidr_size('2001:db8::/64')")?, None);
        assert_eq!(query_i64(&db, "select cidr_size('::/0')")?, None);
        assert_eq!(query_i64(&db, "select cidr_size('::/65')")?, None);
        assert_eq!(
            query_i64(&db, "select cidr_size('::/66')")?,
            Some(4_611_686_018_427_387_904)
        );
        assert_eq!(query_i64(&db, "select cidr_size('::/128')")?, Some(1));
        assert_eq!(
            query_text(&db, "select cidr_network('2001:db8::1/129')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn range_and_overlap_helpers() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_i64(
                &db,
                "select ip_in_range('10.0.0.5', '10.0.0.0', '10.0.0.255')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(
                &db,
                "select ip_in_range('10.0.0.0', '10.0.0.0', '10.0.0.255')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(
                &db,
                "select ip_in_range('10.0.1.0', '10.0.0.0', '10.0.0.255')"
            )?,
            Some(0)
        );
        assert_eq!(
            query_i64(
                &db,
                "select ip_in_range('10.0.0.5', '10.0.0.255', '10.0.0.0')"
            )?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select ip_in_range('10.0.0.5', '::', '::ffff')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(
                &db,
                "select ip_in_range('2001:db8::5', '2001:db8::', '2001:db8::ff')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select ip_in_range('bad', '10.0.0.0', '10.0.0.1')")?,
            None
        );

        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/8', '10.1.0.0/16')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/8', '11.0.0.0/8')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/25', '10.0.0.128/25')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(
                &db,
                "select cidr_overlaps('192.168.0.0/16', '192.168.1.0/24')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/8', '::/0')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/8', '10.0.0.0/8')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(
                &db,
                "select cidr_overlaps('2001:db8::/32', '2001:db8:1::/48')"
            )?,
            Some(1)
        );
        assert_eq!(
            query_i64(
                &db,
                "select cidr_overlaps('2001:db8::/32', '2001:db9::/32')"
            )?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_overlaps('10.0.0.0/8', 'bad')")?,
            None
        );

        assert_eq!(
            query_text(&db, "select cidr_to_range('10.0.0.0/30')")?,
            Some("10.0.0.0-10.0.0.3".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_to_range('10.1.2.3/8')")?,
            Some("10.0.0.0-10.255.255.255".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_to_range('0.0.0.0/0')")?,
            Some("0.0.0.0-255.255.255.255".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_to_range('2001:db8::/126')")?,
            Some("2001:db8::-2001:db8::3".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_to_range('10.0.0.0/33')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn cidr_split_respects_limits() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_text(&db, "select cidr_split('10.0.0.0/24', 26)")?,
            Some("10.0.0.0/26|10.0.0.64/26|10.0.0.128/26|10.0.0.192/26".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_split('10.1.2.3/24', 24)")?,
            Some("10.1.2.0/24".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_split('2001:db8::/126', 128)")?,
            Some("2001:db8::/128|2001:db8::1/128|2001:db8::2/128|2001:db8::3/128".to_string())
        );
        // /0 works for both families (the IPv6 step collapses to zero).
        assert_eq!(
            query_text(&db, "select cidr_split('0.0.0.0/0', 0)")?,
            Some("0.0.0.0/0".to_string())
        );
        assert_eq!(
            query_text(&db, "select cidr_split('::/0', 0)")?,
            Some("::/0".to_string())
        );
        // 64 subnets are allowed, 128 are not.
        assert_eq!(
            query_i64(&db, "select cidr_split('10.0.0.0/24', 30) is not null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_split('10.0.0.0/24', 31) is null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_split('10.0.0.0/24', 23) is null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_split('10.0.0.0/24', -1) is null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_split('10.0.0.0/24', 33) is null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_split('bad', 26) is null")?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn subnet_helper() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.0.0.0/8', '10.0.0.0/0')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.0.0.0/8', '10.0.0.0/8')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.0.0.0/8', '10.1.0.0/16')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.1.2.3/32', '10.1.2.0/24')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.1.2.0/24', '10.1.2.3/32')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('2001:db8::/32', '::/0')")?,
            Some(1)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('10.0.0.0/8', '::/0')")?,
            Some(0)
        );
        assert_eq!(
            query_i64(&db, "select cidr_is_subnet('bad', '10.0.0.0/8') is null")?,
            Some(1)
        );
        assert_eq!(
            query_i64(
                &db,
                "select cidr_is_subnet('10.0.0.0/8', '10.0.0.0/33') is null"
            )?,
            Some(1)
        );
        Ok(())
    }
}
