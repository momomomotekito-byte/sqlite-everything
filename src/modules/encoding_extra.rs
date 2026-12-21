//! Extra encodings: Base32 and Base32hex (RFC 4648), Base58 (Bitcoin
//! alphabet), ASCII85 (btoa), quoted-printable (RFC 2045), binary integers,
//! ROT13/ROT47 and repeating-key XOR with hex helpers.
//!
//! Every function is deterministic and returns NULL for malformed input
//! instead of raising an error. All arguments are TEXT; decoders return TEXT,
//! or NULL when the decoded bytes are not valid UTF-8.

use crate::util::{flags, int, s};

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const BASE32HEX_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Sentinel stored in the 256-entry decode tables for bytes that are not part
/// of the alphabet.
const INVALID: u8 = 0xFF;

/// Decode table for RFC 4648 Base32 (case-insensitive).
const BASE32_TABLE: [u8; 256] = {
    let mut table = [INVALID; 256];
    let mut i = 0usize;
    while i < 26 {
        table[b'A' as usize + i] = i as u8;
        table[b'a' as usize + i] = i as u8;
        i += 1;
    }
    let mut d = 0usize;
    while d < 6 {
        table[b'2' as usize + d] = 26 + d as u8;
        d += 1;
    }
    table
};

/// Decode table for RFC 4648 Base32hex (case-insensitive).
const BASE32HEX_TABLE: [u8; 256] = {
    let mut table = [INVALID; 256];
    let mut i = 0usize;
    while i < 10 {
        table[b'0' as usize + i] = i as u8;
        i += 1;
    }
    let mut v = 0usize;
    while v < 22 {
        table[b'A' as usize + v] = 10 + v as u8;
        table[b'a' as usize + v] = 10 + v as u8;
        v += 1;
    }
    table
};

/// Decode table for the Bitcoin Base58 alphabet.
const BASE58_TABLE: [u8; 256] = {
    let mut table = [INVALID; 256];
    let mut i = 0usize;
    while i < 58 {
        table[BASE58_ALPHABET[i] as usize] = i as u8;
        i += 1;
    }
    table
};

/// Byte-wise ROT13 table; every non-letter maps to itself.
const ROT13_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        table[i] = match i as u8 {
            b'a'..=b'z' => (i as u8 - b'a' + 13) % 26 + b'a',
            b'A'..=b'Z' => (i as u8 - b'A' + 13) % 26 + b'A',
            other => other,
        };
        i += 1;
    }
    table
};

/// Register every `encoding_extra` scalar function on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("base32_encode", 1, flags(), |ctx| {
        Ok(base32_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base32_decode", 1, flags(), |ctx| {
        Ok(base32_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base32hex_encode", 1, flags(), |ctx| {
        Ok(base32hex_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base32hex_decode", 1, flags(), |ctx| {
        Ok(base32hex_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base58_encode", 1, flags(), |ctx| {
        Ok(base58_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base58_decode", 1, flags(), |ctx| {
        Ok(base58_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ascii85_encode", 1, flags(), |ctx| {
        Ok(ascii85_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ascii85_decode", 1, flags(), |ctx| {
        Ok(ascii85_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("quoted_printable_encode", 1, flags(), |ctx| {
        Ok(quoted_printable_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("quoted_printable_decode", 1, flags(), |ctx| {
        Ok(quoted_printable_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("binary_encode", 1, flags(), |ctx| {
        Ok(binary_encode(int(ctx, 0)?))
    })?;
    db.create_scalar_function("binary_decode", 1, flags(), |ctx| {
        Ok(binary_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("rot13", 1, flags(), |ctx| Ok(rot13(&s(ctx, 0)?)))?;
    db.create_scalar_function("rot47", 1, flags(), |ctx| Ok(rot47(&s(ctx, 0)?)))?;
    db.create_scalar_function("xor_hex", 2, flags(), |ctx| {
        let data = s(ctx, 0)?;
        let key = s(ctx, 1)?;
        Ok(xor_apply(data.as_bytes(), key.as_bytes()).map(hex::encode))
    })?;
    db.create_scalar_function("xor_unhex", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let key = s(ctx, 1)?;
        let bytes = match hex::decode(text.trim()) {
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        Ok(xor_apply(&bytes, key.as_bytes()).and_then(|plain| String::from_utf8(plain).ok()))
    })?;
    Ok(())
}

/// Reference Base32 mapping, kept to cross-check [`BASE32_TABLE`] in tests.
#[cfg(test)]
fn base32_value(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some(u32::from(b - b'A')),
        b'a'..=b'z' => Some(u32::from(b - b'a')),
        b'2'..=b'7' => Some(u32::from(b - b'2') + 26),
        _ => None,
    }
}

/// Reference Base32hex mapping, kept to cross-check [`BASE32HEX_TABLE`].
#[cfg(test)]
fn base32hex_value(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'A'..=b'V' => Some(u32::from(b - b'A') + 10),
        b'a'..=b'v' => Some(u32::from(b - b'a') + 10),
        _ => None,
    }
}

/// Reference Base58 mapping, kept to cross-check [`BASE58_TABLE`].
#[cfg(test)]
fn base58_value(b: u8) -> Option<u32> {
    BASE58_ALPHABET
        .iter()
        .position(|&c| c == b)
        .map(|p| p as u32)
}

/// XOR `data` with `key`, repeating the key. An empty key is invalid.
fn xor_apply(data: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    if key.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(key.len()) {
        out.extend(chunk.iter().zip(key).map(|(&a, &b)| a ^ b));
    }
    Some(out)
}

/// Shared Base32 encoder; `alphabet` selects the standard or hex variant.
///
/// A bit buffer accumulates the input bytes and emits one 5-bit group at a
/// time, so no per-chunk scratch copy is needed and the output is written
/// straight into a pre-sized string.
fn base32_encode_with(input: &str, alphabet: &[u8; 32]) -> String {
    let data = input.as_bytes();
    let pad = match data.len() % 5 {
        1 => 6,
        2 => 4,
        3 => 3,
        4 => 1,
        _ => 0,
    };
    let mut out = String::with_capacity(data.len().saturating_add(4) / 5 * 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        // 8 new bits complete at most two pending 5-bit groups.
        while bits >= 5 {
            bits -= 5;
            out.push(alphabet[((buffer >> bits) & 0x1F) as usize] as char);
        }
    }
    if bits > 0 {
        // Zero-fill the final group.
        out.push(alphabet[((buffer << (5 - bits)) & 0x1F) as usize] as char);
    }
    for _ in 0..pad {
        out.push('=');
    }
    out
}

/// Shared Base32 decoder; `table` selects the standard or hex alphabet.
///
/// Returns `None` for unknown characters, impossible lengths, misplaced or
/// wrong padding, non-zero trailing bits (non-canonical input) and when the
/// decoded bytes are not valid UTF-8. ASCII whitespace is skipped on the fly,
/// without copying the input.
fn base32_decode_with(input: &str, table: &[u8; 256]) -> Option<String> {
    let mut out = Vec::with_capacity(input.len().saturating_mul(5) / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut data_len = 0usize;
    let mut pad = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            // '=' is only allowed at the end.
            return None;
        }
        let v = u32::from(table[usize::from(b)]);
        if v == u32::from(INVALID) {
            return None;
        }
        data_len += 1;
        buffer = (buffer << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1u32 << bits) - 1;
        }
    }
    match data_len % 8 {
        1 | 3 | 6 => return None,
        _ => {}
    }
    if pad > 0 && pad != (8 - data_len % 8) % 8 {
        return None;
    }
    // Leftover bits must be zero, otherwise the input is not canonical.
    if buffer != 0 {
        return None;
    }
    String::from_utf8(out).ok()
}

/// Encode UTF-8 bytes as RFC 4648 Base32 (uppercase, padded with `=`).
pub fn base32_encode(input: &str) -> String {
    base32_encode_with(input, BASE32_ALPHABET)
}

/// Decode RFC 4648 Base32 (case-insensitive, padding optional).
pub fn base32_decode(input: &str) -> Option<String> {
    base32_decode_with(input, &BASE32_TABLE)
}

/// Encode UTF-8 bytes as RFC 4648 Base32hex (uppercase, padded with `=`).
pub fn base32hex_encode(input: &str) -> String {
    base32_encode_with(input, BASE32HEX_ALPHABET)
}

/// Decode RFC 4648 Base32hex (case-insensitive, padding optional).
pub fn base32hex_decode(input: &str) -> Option<String> {
    base32_decode_with(input, &BASE32HEX_TABLE)
}

/// Encode UTF-8 bytes with the Bitcoin Base58 alphabet.
///
/// The byte string is a big-endian number divided two Base58 digits at a time
/// (58² = 3364) over `u16` limbs: `rem * 2¹⁶ + limb` stays below 2³², so the
/// inner loop is pure `u32` arithmetic and does half as many passes as a
/// byte-at-a-time division.
pub fn base58_encode(input: &str) -> String {
    const RADIX2: u32 = 58 * 58;
    let bytes = input.as_bytes();
    let zeros = bytes.iter().take_while(|&&b| b == 0).count();
    // All-zero input is just the leading-'1' prefix; skip the scratch copy.
    if zeros == bytes.len() {
        return "1".repeat(zeros);
    }
    let rest = &bytes[zeros..];
    // Big-endian u16 limbs of the number.
    let mut limbs: Vec<u16> = Vec::with_capacity(rest.len() / 2 + 1);
    let mut i = 0usize;
    if rest.len() % 2 == 1 {
        limbs.push(u16::from(rest[0]));
        i = 1;
    }
    while i < rest.len() {
        limbs.push((u16::from(rest[i]) << 8) | u16::from(rest[i + 1]));
        i += 2;
    }
    let mut groups: Vec<u16> = Vec::with_capacity(bytes.len().saturating_mul(138) / 200 + 1);
    let mut start = 0usize;
    while start < limbs.len() {
        let mut rem: u32 = 0;
        for limb in &mut limbs[start..] {
            let acc = (rem << 16) | u32::from(*limb);
            *limb = (acc / RADIX2) as u16;
            rem = acc % RADIX2;
        }
        groups.push(rem as u16);
        while start < limbs.len() && limbs[start] == 0 {
            start += 1;
        }
    }
    let mut out = String::with_capacity(zeros.saturating_add(groups.len() * 2));
    for _ in 0..zeros {
        out.push('1');
    }
    if let Some((&top, low)) = groups.split_last() {
        // The most significant group has no leading zero digits.
        if top >= 58 {
            out.push(BASE58_ALPHABET[usize::from(top / 58)] as char);
        }
        out.push(BASE58_ALPHABET[usize::from(top % 58)] as char);
        for &g in low.iter().rev() {
            out.push(BASE58_ALPHABET[usize::from(g / 58)] as char);
            out.push(BASE58_ALPHABET[usize::from(g % 58)] as char);
        }
    }
    out
}

/// Decode Bitcoin Base58 text.
///
/// Leading `1` characters become leading zero bytes. Returns `None` for
/// characters outside the alphabet or when the decoded bytes are not valid
/// UTF-8.
pub fn base58_decode(input: &str) -> Option<String> {
    const RADIX2: u32 = 58 * 58;
    let trimmed = input.trim();
    let ones = trimmed.bytes().take_while(|&b| b == b'1').count();
    let body = &trimmed.as_bytes()[ones..];
    // Big-endian u16 limbs, accumulated two Base58 digits at a time.
    let mut limbs: Vec<u16> = Vec::with_capacity(body.len() / 2 + 1);
    let mut idx = 0usize;
    if body.len() % 2 == 1 {
        // An odd-length body equals itself padded with a leading zero digit.
        let d = BASE58_TABLE[usize::from(body[0])];
        if d == INVALID {
            return None;
        }
        if d != 0 {
            limbs.push(u16::from(d));
        }
        idx = 1;
    }
    while idx < body.len() {
        let hi = BASE58_TABLE[usize::from(body[idx])];
        let lo = BASE58_TABLE[usize::from(body[idx + 1])];
        if hi == INVALID || lo == INVALID {
            return None;
        }
        let mut carry = u32::from(hi) * 58 + u32::from(lo);
        for limb in &mut limbs {
            let acc = u32::from(*limb) * RADIX2 + carry;
            *limb = acc as u16;
            carry = acc >> 16;
        }
        if carry > 0 {
            limbs.push(carry as u16);
        }
        idx += 2;
    }
    let mut bytes = Vec::with_capacity(ones + limbs.len() * 2);
    bytes.resize(ones, 0);
    if let Some((&top, low)) = limbs.split_last() {
        // The top limb may have a zero high byte; it is not a leading '1'.
        if top >> 8 != 0 {
            bytes.push((top >> 8) as u8);
        }
        bytes.push((top & 0xFF) as u8);
        for &limb in low.iter().rev() {
            bytes.push((limb >> 8) as u8);
            bytes.push((limb & 0xFF) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

/// Encode UTF-8 bytes as ASCII85 (btoa style, `z` for four zero bytes).
pub fn ascii85_encode(input: &str) -> String {
    let data = input.as_bytes();
    let mut out = String::with_capacity((data.len().saturating_mul(5) / 4).saturating_add(5));
    let mut digits = [0u8; 5];
    for chunk in data.chunks(4) {
        let mut block = [0u8; 4];
        block[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes(block);
        if chunk.len() == 4 && value == 0 {
            out.push('z');
            continue;
        }
        let mut v = value;
        for slot in digits.iter_mut().rev() {
            *slot = (v % 85) as u8 + 33;
            v /= 85;
        }
        // A partial group produces one character per input byte plus one.
        for &d in digits.iter().take(chunk.len() + 1) {
            out.push(d as char);
        }
    }
    out
}

/// Decode ASCII85 (btoa style, optional `<~`/`~>` delimiters).
///
/// Returns `None` for characters outside `!`..=`u`, a one-character final
/// group, values that overflow 32 bits, or when the decoded bytes are not
/// valid UTF-8.
pub fn ascii85_decode(input: &str) -> Option<String> {
    let mut text = input.trim();
    if let Some(rest) = text.strip_prefix("<~") {
        text = rest;
    }
    if let Some(rest) = text.strip_suffix("~>") {
        text = rest;
    }
    let mut out = Vec::with_capacity(text.len().saturating_mul(4) / 5);
    let mut group = [0u8; 5];
    let mut n = 0usize;
    for b in text.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'z' && n == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return None;
        }
        group[n] = b - 33;
        n += 1;
        if n == 5 {
            let mut value: u64 = 0;
            for &d in &group {
                value = value * 85 + u64::from(d);
            }
            if value > u64::from(u32::MAX) {
                return None;
            }
            out.extend_from_slice(&(value as u32).to_be_bytes());
            n = 0;
        }
    }
    if n == 1 {
        return None;
    }
    if n > 1 {
        for slot in group.iter_mut().skip(n) {
            *slot = 84;
        }
        let mut value: u64 = 0;
        for &d in &group {
            value = value * 85 + u64::from(d);
        }
        if value > u64::from(u32::MAX) {
            return None;
        }
        out.extend_from_slice(&(value as u32).to_be_bytes()[..n - 1]);
    }
    String::from_utf8(out).ok()
}

/// Append a soft line break if `token_len` more characters would not fit.
fn qp_reserve(out: &mut String, col: &mut usize, token_len: usize) {
    if *col + token_len > 75 {
        out.push_str("=\n");
        *col = 0;
    }
}

/// Append one literal printable byte.
fn qp_push_literal(out: &mut String, col: &mut usize, b: u8) {
    qp_reserve(out, col, 1);
    out.push(b as char);
    *col += 1;
}

/// Append one byte as `=XX`.
fn qp_push_encoded(out: &mut String, col: &mut usize, b: u8) {
    qp_reserve(out, col, 3);
    out.push('=');
    out.push(HEX_UPPER[usize::from(b >> 4)] as char);
    out.push(HEX_UPPER[usize::from(b & 0x0F)] as char);
    *col += 3;
}

/// Encode one line (without its line break) as quoted-printable.
fn qp_encode_line(line: &[u8], out: &mut String, col: &mut usize) {
    // Spaces and tabs at the end of a line must be encoded.
    let end = line
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map_or(0, |i| i + 1);
    for (i, &b) in line.iter().enumerate() {
        match b {
            b'=' => qp_push_encoded(out, col, b),
            b' ' | b'\t' if i >= end => qp_push_encoded(out, col, b),
            b' ' | b'\t' => qp_push_literal(out, col, b),
            0x21..=0x7E => qp_push_literal(out, col, b),
            _ => qp_push_encoded(out, col, b),
        }
    }
}

/// Encode text as quoted-printable (RFC 2045), wrapping with `=` soft breaks.
///
/// `\n` is kept as a hard line break (the encoder never emits `\r`).
pub fn quoted_printable_encode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut col = 0usize;
    let mut start = 0usize;
    for i in 0..=bytes.len() {
        if i == bytes.len() || bytes[i] == b'\n' {
            qp_encode_line(&bytes[start..i], &mut out, &mut col);
            if i < bytes.len() {
                out.push('\n');
                col = 0;
                start = i + 1;
            }
        }
    }
    out
}

/// Decode quoted-printable text.
///
/// Returns `None` for a dangling `=` or an invalid `=XX` escape, and when the
/// decoded bytes are not valid UTF-8.
pub fn quoted_printable_decode(input: &str) -> Option<String> {
    fn hex_value(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'A'..=b'F' => Some(b - b'A' + 10),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b != b'=' {
            out.push(b);
            i += 1;
            continue;
        }
        match bytes.get(i + 1).copied() {
            Some(b'\n') => i += 2,
            Some(b'\r') if bytes.get(i + 2) == Some(&b'\n') => i += 3,
            Some(hi) => {
                let lo = *bytes.get(i + 2)?;
                out.push((hex_value(hi)? << 4) | hex_value(lo)?);
                i += 3;
            }
            None => return None,
        }
    }
    String::from_utf8(out).ok()
}

/// Render a signed integer in base 2 (`-` prefix for negative values).
///
/// The magnitude is formatted as an unsigned value: `-5` becomes `-101`
/// (not the 64-bit two's complement form produced by `{:b}`).
pub fn binary_encode(n: i64) -> String {
    if n < 0 {
        format!("-{:b}", n.unsigned_abs())
    } else {
        format!("{:b}", n)
    }
}

/// Parse a binary integer produced by [`binary_encode`].
///
/// Returns `None` for empty input, non-binary digits or values outside `i64`.
pub fn binary_decode(input: &str) -> Option<i64> {
    let text = input.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc: i128 = 0;
    for b in digits.bytes() {
        let bit = match b {
            b'0' => 0,
            b'1' => 1,
            _ => return None,
        };
        acc = acc.checked_mul(2)?.checked_add(bit)?;
    }
    if negative {
        acc = -acc;
    }
    i64::try_from(acc).ok()
}

/// Apply ROT13 to ASCII letters and leave every other character untouched.
pub fn rot13(input: &str) -> String {
    let mut out = Vec::with_capacity(input.len());
    out.extend(input.bytes().map(|b| ROT13_TABLE[usize::from(b)]));
    // The table is the identity outside ASCII letters, so the bytes stay
    // valid UTF-8.
    String::from_utf8(out).unwrap_or_default()
}

/// Apply ROT47 to printable ASCII (`!`..=`~`) and leave everything else.
///
/// ROT47 is an involution: `rot47(rot47(x)) = x`.
pub fn rot47(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '!'..='~' => out.push((33 + (c as u8 - 33 + 47) % 94) as char),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn conn() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory database");
        register(&db).expect("register encoding_extra functions");
        db
    }

    fn text(db: &Connection, sql: &str) -> Option<String> {
        db.query_row(sql, [], |row| row.get::<_, Option<String>>(0))
            .expect("run query")
    }

    fn integer(db: &Connection, sql: &str) -> Option<i64> {
        db.query_row(sql, [], |row| row.get::<_, Option<i64>>(0))
            .expect("run query")
    }

    #[test]
    fn base32_round_trip_and_invalid_input() {
        let db = conn();
        assert_eq!(
            text(&db, "select base32_encode('foobar')").as_deref(),
            Some("MZXW6YTBOI======")
        );
        assert_eq!(
            text(&db, "select base32_decode('MZXW6YTBOI======')").as_deref(),
            Some("foobar")
        );
        // Decoding is case-insensitive and padding is optional.
        assert_eq!(
            text(&db, "select base32_decode('mzxw6ytboi')").as_deref(),
            Some("foobar")
        );
        // Unknown characters and impossible lengths yield NULL.
        assert_eq!(text(&db, "select base32_decode('MZXW6YTB0===')"), None);
        assert_eq!(text(&db, "select base32_decode('A')"), None);
        // Wrong padding and embedded padding are rejected.
        assert_eq!(text(&db, "select base32_decode('MZXW6==')"), None);
        assert_eq!(text(&db, "select base32_decode('MZ=W')"), None);
        // Non-canonical trailing bits are rejected; the canonical form works.
        assert_eq!(text(&db, "select base32_decode('MZ')"), None);
        assert_eq!(
            text(&db, "select base32_decode('MY')").as_deref(),
            Some("f")
        );
        // Empty text round-trips to empty text.
        assert_eq!(
            text(&db, "select base32_decode(base32_encode(''))").as_deref(),
            Some("")
        );
        // Multi-byte UTF-8 survives a round trip.
        assert_eq!(
            text(&db, "select base32_decode(base32_encode('日本語'))").as_deref(),
            Some("日本語")
        );
    }

    #[test]
    fn base32_handles_long_input_whitespace_and_padding() {
        let long = "Lorem ipsum 日本語 ".repeat(3000);
        let encoded = base32_encode(&long);
        assert_eq!(base32_decode(&encoded).as_deref(), Some(long.as_str()));
        // Whitespace anywhere is skipped.
        let spaced = format!("{} \n\t {}", &encoded[..40], &encoded[40..]);
        assert_eq!(base32_decode(&spaced).as_deref(), Some(long.as_str()));
        // Padding is optional but must be exactly right when present.
        assert_eq!(base32_decode("MY======").as_deref(), Some("f"));
        assert_eq!(base32_decode("MY====="), None);
        assert_eq!(base32_decode("MY="), None);
        // '=' may not be followed by data.
        assert_eq!(base32_decode(&format!("{}=A", &encoded[..7])), None);
        // Invalid characters anywhere reject the whole input.
        assert_eq!(
            base32_decode(&format!("{}0{}", &encoded[..10], &encoded[10..])),
            None
        );
    }

    #[test]
    fn base32hex_uses_extended_hex_alphabet() {
        let db = conn();
        assert_eq!(
            text(&db, "select base32hex_encode('foobar')").as_deref(),
            Some("CPNMUOJ1E8======")
        );
        assert_eq!(
            text(&db, "select base32hex_decode('CPNMUOJ1E8======')").as_deref(),
            Some("foobar")
        );
        assert_eq!(
            text(&db, "select base32hex_decode('cpnmuoj1e8')").as_deref(),
            Some("foobar")
        );
        // Characters outside the extended-hex alphabet are rejected.
        assert_eq!(text(&db, "select base32hex_decode('W')"), None);
    }

    #[test]
    fn base58_round_trip_and_invalid_input() {
        let db = conn();
        assert_eq!(
            text(&db, "select base58_encode('Hello World')").as_deref(),
            Some("JxF12TrwUP45BMd")
        );
        assert_eq!(
            text(&db, "select base58_decode('JxF12TrwUP45BMd')").as_deref(),
            Some("Hello World")
        );
        // Characters outside the Bitcoin alphabet yield NULL.
        assert_eq!(text(&db, "select base58_decode('0OIl')"), None);
        // Arbitrary UTF-8 text survives a round trip.
        assert_eq!(
            text(&db, "select base58_decode(base58_encode('こんにちは'))").as_deref(),
            Some("こんにちは")
        );
        // Leading zero bytes are preserved as leading '1' characters.
        let with_zeros = "\0\0abc";
        let encoded = base58_encode(with_zeros);
        assert_eq!(encoded, "11ZiCa");
        assert_eq!(base58_decode(&encoded).as_deref(), Some(with_zeros));
    }

    #[test]
    fn base58_long_input_round_trips() {
        let long = "abc\0def日本語".repeat(400);
        let encoded = base58_encode(&long);
        assert_eq!(base58_decode(&encoded).as_deref(), Some(long.as_str()));
        // Zero bytes at the start only add '1' characters.
        assert_eq!(
            base58_encode("\0\0ab"),
            format!("11{}", base58_encode("ab"))
        );
        assert_eq!(base58_decode("111"), Some("\0\0\0".to_string()));
        // The empty string is the empty number.
        assert_eq!(base58_encode(""), "");
        assert_eq!(base58_decode(""), Some(String::new()));
    }

    #[test]
    fn ascii85_known_vector_and_invalid_input() {
        let db = conn();
        assert_eq!(
            text(&db, "select ascii85_encode('hello')").as_deref(),
            Some("BOu!rDZ")
        );
        assert_eq!(
            text(&db, "select ascii85_decode('BOu!rDZ')").as_deref(),
            Some("hello")
        );
        // btoa delimiters and whitespace are accepted when decoding.
        assert_eq!(
            text(&db, "select ascii85_decode('<~BOu!rDZ~>')").as_deref(),
            Some("hello")
        );
        // Four zero bytes use the short form, and 'z' expands back.
        assert_eq!(ascii85_encode("\0\0\0\0"), "z");
        assert_eq!(ascii85_decode("z").as_deref(), Some("\0\0\0\0"));
        // A one-character final group and values above u32 are invalid.
        assert_eq!(text(&db, "select ascii85_decode('!')"), None);
        assert_eq!(text(&db, "select ascii85_decode('uuuuu')"), None);
    }

    #[test]
    fn quoted_printable_round_trip() {
        let db = conn();
        assert_eq!(
            text(&db, "select quoted_printable_encode('a=b')").as_deref(),
            Some("a=3Db")
        );
        let original = "日本語 = trailing  \nnext\tline";
        let encoded = quoted_printable_encode(original);
        assert_eq!(quoted_printable_decode(&encoded).as_deref(), Some(original));
        // Soft line breaks (both line endings) are removed when decoding.
        assert_eq!(
            quoted_printable_decode("abc=\ndef").as_deref(),
            Some("abcdef")
        );
        assert_eq!(
            quoted_printable_decode("abc=\r\ndef").as_deref(),
            Some("abcdef")
        );
        // Malformed escapes yield None.
        assert_eq!(quoted_printable_decode("bad=zz"), None);
        assert_eq!(quoted_printable_decode("lone="), None);
        // Encoded lines stay within the RFC 2045 limit and still round-trip.
        let long = "x".repeat(200);
        let wrapped = quoted_printable_encode(&long);
        assert!(wrapped.split('\n').all(|line| line.len() <= 76));
        assert_eq!(
            quoted_printable_decode(&wrapped).as_deref(),
            Some(long.as_str())
        );
    }

    #[test]
    fn binary_integer_round_trip() {
        let db = conn();
        assert_eq!(
            text(&db, "select binary_encode(10)").as_deref(),
            Some("1010")
        );
        assert_eq!(integer(&db, "select binary_decode('1010')"), Some(10));
        for n in [0i64, 1, -1, 42, -42, i64::MAX, i64::MIN] {
            assert_eq!(binary_decode(&binary_encode(n)), Some(n), "n = {}", n);
        }
        assert_eq!(binary_decode("102"), None);
        assert_eq!(binary_decode(""), None);
        assert_eq!(binary_decode("-"), None);
    }

    #[test]
    fn rot13_touches_only_letters() {
        let db = conn();
        assert_eq!(
            text(&db, "select rot13('Hello, World! 123')").as_deref(),
            Some("Uryyb, Jbeyq! 123")
        );
        assert_eq!(
            text(&db, "select rot13(rot13('abcXYZ'))").as_deref(),
            Some("abcXYZ")
        );
        // Non-ASCII characters are left untouched.
        assert_eq!(rot13("日本語"), "日本語");
    }

    #[test]
    fn rot47_touches_only_printable_ascii() {
        let db = conn();
        assert_eq!(
            text(&db, "select rot47('Hello, World!')").as_deref(),
            Some("w6==@[ (@C=5P")
        );
        // ROT47 is an involution.
        assert_eq!(rot47(&rot47("abc XYZ 123")), "abc XYZ 123");
        // Multibyte text and control characters are left untouched.
        assert_eq!(rot47("日本語\t\n"), "日本語\t\n");
        assert_eq!(rot47(""), "");
    }

    #[test]
    fn xor_hex_and_unhex_round_trip() {
        let db = conn();
        assert_eq!(
            text(&db, "select xor_hex('abc', 'k')").as_deref(),
            Some("0a0908")
        );
        assert_eq!(
            text(&db, "select xor_unhex('0a0908', 'k')").as_deref(),
            Some("abc")
        );
        // Invalid hex, invalid UTF-8 output and an empty key all yield NULL.
        assert_eq!(text(&db, "select xor_unhex('zz', 'k')"), None);
        assert_eq!(text(&db, "select xor_unhex('ff', 'k')"), None);
        assert_eq!(text(&db, "select xor_hex('abc', '')"), None);
        assert_eq!(text(&db, "select xor_unhex('0a', '')"), None);
        // A multi-byte key repeats over the input.
        assert_eq!(
            text(&db, "select xor_unhex(xor_hex('hello', 'key'), 'key')").as_deref(),
            Some("hello")
        );
        // Empty data with a valid key is empty text, not NULL.
        assert_eq!(text(&db, "select xor_hex('', 'k')").as_deref(), Some(""));
    }

    #[test]
    fn empty_input_edges() {
        assert_eq!(base32_encode(""), "");
        assert_eq!(base32_decode(""), Some(String::new()));
        assert_eq!(base58_encode(""), "");
        assert_eq!(base58_decode(""), Some(String::new()));
        assert_eq!(ascii85_encode(""), "");
        assert_eq!(ascii85_decode(""), Some(String::new()));
        assert_eq!(quoted_printable_encode(""), "");
        assert_eq!(quoted_printable_decode(""), Some(String::new()));
        assert_eq!(rot13(""), "");
        assert_eq!(rot47(""), "");
    }

    #[test]
    fn decode_tables_match_the_reference_mappings() {
        for b in 0..=255u8 {
            let from_table = |table: &[u8; 256]| match table[usize::from(b)] {
                INVALID => None,
                v => Some(u32::from(v)),
            };
            assert_eq!(from_table(&BASE32_TABLE), base32_value(b), "base32 {b}");
            assert_eq!(
                from_table(&BASE32HEX_TABLE),
                base32hex_value(b),
                "base32hex {b}"
            );
            assert_eq!(from_table(&BASE58_TABLE), base58_value(b), "base58 {b}");
        }
    }
}
