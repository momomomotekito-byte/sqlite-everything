//! Extra binary-to-text encodings: Base36, Base62 (`0-9A-Za-z`), ZeroMQ Z85,
//! QR Base45 (RFC 9285) and Base2 (plain binary digits).
//!
//! Every function is deterministic. Encoders take TEXT and return TEXT;
//! decoders return TEXT, or NULL for malformed input (unknown characters,
//! impossible lengths, out-of-range values) and when the decoded bytes are not
//! valid UTF-8. `z85_encode` returns NULL when the input length is not a
//! multiple of four bytes, because Z85 works on 32-bit words. Base36 decoding
//! is case-insensitive; Base62 is case-sensitive.

use crate::util::{flags, s};

const BASE36_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const BASE62_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const Z85_ALPHABET: &[u8] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";
const BASE45_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:";

/// Marker stored in reverse lookup tables for characters outside an alphabet.
const INVALID: u8 = u8::MAX;

/// Build a 256-entry reverse lookup table for `alphabet`.
///
/// `lut[byte]` is the digit value, or [`INVALID`] when the byte is not part of
/// the alphabet. This turns the linear `position` scans into one array load.
/// Being a `const fn`, fixed alphabets can also be tabulated at compile time.
const fn reverse_lut(alphabet: &[u8]) -> [u8; 256] {
    let mut lut = [INVALID; 256];
    let mut i = 0usize;
    while i < alphabet.len() {
        lut[alphabet[i] as usize] = i as u8;
        i += 1;
    }
    lut
}

/// Turn the bytes an encoder produced into TEXT.
///
/// Every encoder in this module only ever writes ASCII alphabet bytes, so the
/// UTF-8 check always succeeds; the fallback keeps the helper panic-free.
fn ascii_to_string(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => String::new(),
    }
}

/// Register every `base_extra` scalar function on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("base36_encode", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(radix_encode(text.as_bytes(), BASE36_ALPHABET))
    })?;
    db.create_scalar_function("base36_decode", 1, flags(), |ctx| {
        Ok(base36_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base62_encode", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(radix_encode(text.as_bytes(), BASE62_ALPHABET))
    })?;
    db.create_scalar_function("base62_decode", 1, flags(), |ctx| {
        Ok(base62_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("z85_encode", 1, flags(), |ctx| Ok(z85_encode(&s(ctx, 0)?)))?;
    db.create_scalar_function("z85_decode", 1, flags(), |ctx| Ok(z85_decode(&s(ctx, 0)?)))?;
    db.create_scalar_function("base45_encode", 1, flags(), |ctx| {
        Ok(base45_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base45_decode", 1, flags(), |ctx| {
        Ok(base45_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base2_encode", 1, flags(), |ctx| {
        Ok(base2_encode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("base2_decode", 1, flags(), |ctx| {
        Ok(base2_decode(&s(ctx, 0)?))
    })?;
    Ok(())
}

// ---- shared big-integer radix helpers (Base36 / Base62) ----

/// High 64 bits of the 128-bit product `a * b`.
///
/// On 64-bit targets this lowers to a single widening multiply; even where the
/// compiler has to expand the `u128` product it stays cheaper than a hardware
/// division.
#[inline(always)]
fn mul_hi_u64(a: u64, b: u64) -> u64 {
    ((u128::from(a) * u128::from(b)) >> 64) as u64
}

/// High 32 bits of the 64-bit product `a * b`.
#[inline(always)]
fn mul_hi_u32(a: u32, b: u32) -> u32 {
    ((u64::from(a) * u64::from(b)) >> 32) as u32
}

/// Division by a fixed 32-bit divisor using a precomputed 64-bit reciprocal.
///
/// `reciprocal = floor(2^64 / divisor)`, so for any `n < divisor * 2^32` the
/// true quotient fits 32 bits and `mul_hi_u64(n, reciprocal)` is either that
/// quotient or one less. The remainder check corrects the rare miss, which
/// keeps [`FastDiv::div_rem`] exact without a hardware division in the loop.
struct FastDiv {
    divisor: u32,
    reciprocal: u64,
}

impl FastDiv {
    /// `divisor` must be at least 2.
    fn new(divisor: u32) -> Self {
        Self {
            divisor,
            reciprocal: ((1u128 << 64) / u128::from(divisor)) as u64,
        }
    }

    /// Exact quotient and remainder of `n / divisor` for `n < divisor * 2^32`.
    #[inline(always)]
    fn div_rem(&self, n: u64) -> (u32, u32) {
        let q = mul_hi_u64(n, self.reciprocal);
        let r = n - q * u64::from(self.divisor);
        if r >= u64::from(self.divisor) {
            ((q + 1) as u32, (r - u64::from(self.divisor)) as u32)
        } else {
            (q as u32, r as u32)
        }
    }
}

/// Division by a fixed 32-bit divisor using a precomputed 32-bit reciprocal.
///
/// `reciprocal = floor(2^32 / divisor)`; the same one-step correction as
/// [`FastDiv`] makes [`FastDiv32::div_rem`] exact for every `u32` numerator.
struct FastDiv32 {
    divisor: u32,
    reciprocal: u32,
}

impl FastDiv32 {
    /// `divisor` must be at least 2.
    fn new(divisor: u32) -> Self {
        Self {
            divisor,
            reciprocal: ((1u64 << 32) / u64::from(divisor)) as u32,
        }
    }

    /// Exact quotient and remainder of `n / divisor`.
    #[inline(always)]
    fn div_rem(&self, n: u32) -> (u32, u32) {
        let q = mul_hi_u32(n, self.reciprocal);
        let r = n - q * self.divisor;
        if r >= self.divisor {
            (q + 1, r - self.divisor)
        } else {
            (q, r)
        }
    }
}

/// Largest group of digits `k` whose place value `radix^k` still fits `u32`,
/// returned together with that place value.
///
/// Dividing by `radix^k` produces `k` output digits per pass over the limbs,
/// which cuts the number of passes by a factor of `k` (6 for Base36, 5 for
/// Base62) compared with one digit per pass. `radix` must be at least 2.
fn radix_group(radix: u32) -> (u32, u32) {
    let mut k = 1u32;
    let mut place = radix;
    while let Some(next) = place.checked_mul(radix) {
        place = next;
        k += 1;
    }
    (k, place)
}

/// Upper bound on the number of radix digits needed for `len` input bytes.
fn digit_capacity(len: usize, radix: u32) -> usize {
    // floor(log2(radix)) never exceeds log2(radix), so this never
    // underestimates. `radix >= 2` keeps the shift at least one.
    let bits = (31 - radix.leading_zeros()).max(1) as usize;
    len.saturating_mul(8) / bits + 1
}

/// Encode `data` as a big-endian base-`radix` number, where
/// `radix = alphabet.len()`.
///
/// Leading zero bytes are preserved as leading zero digits (`alphabet[0]`), so
/// the encoding is reversible. An empty input encodes to empty text.
///
/// The significant bytes are packed into big-endian 32-bit limbs once. Each
/// pass then divides the limb array by `radix^k` (the largest power that fits
/// `u32`) with reciprocal multiplication instead of hardware division, and
/// splits the 32-bit remainder into `k` digits. Digits are collected as values
/// in a `Vec<u8>` and mapped to ASCII exactly once at the end.
fn radix_encode(data: &[u8], alphabet: &[u8]) -> String {
    let radix = alphabet.len() as u32;
    // An alphabet needs at least two symbols; this keeps every helper total.
    if radix < 2 {
        return String::new();
    }
    let zeros = data.iter().take_while(|&&b| b == 0).count();
    if zeros == data.len() {
        return std::iter::repeat(alphabet[0] as char).take(zeros).collect();
    }
    let body = &data[zeros..];
    let mut limbs: Vec<u32> = Vec::with_capacity(body.len() / 4 + 1);
    let head = body.len() % 4;
    if head > 0 {
        let mut value = 0u32;
        for &b in &body[..head] {
            value = (value << 8) | u32::from(b);
        }
        limbs.push(value);
    }
    for chunk in body[head..].chunks_exact(4) {
        limbs.push(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    let (group, place) = radix_group(radix);
    let by_place = FastDiv::new(place);
    let by_radix = FastDiv32::new(radix);
    let mut digits: Vec<u8> = Vec::with_capacity(digit_capacity(body.len(), radix));
    let mut start = 0usize;
    while start < limbs.len() {
        // One pass over the live limbs: quotient back into the limbs, the
        // group remainder comes out of the final 64-bit division.
        let mut rem = 0u32;
        for limb in limbs[start..].iter_mut() {
            let acc = (u64::from(rem) << 32) | u64::from(*limb);
            let (quotient, remainder) = by_place.div_rem(acc);
            *limb = quotient;
            rem = remainder;
        }
        // Split the group remainder into digits, least significant first.
        let mut value = rem;
        for _ in 0..group {
            let (quotient, remainder) = by_radix.div_rem(value);
            digits.push(remainder as u8);
            value = quotient;
        }
        while start < limbs.len() && limbs[start] == 0 {
            start += 1;
        }
    }
    // The most significant group is zero-padded to `group` digits; drop the
    // padding. The number is non-zero, so at least one digit remains.
    while digits.last() == Some(&0) {
        digits.pop();
    }
    let mut out: Vec<u8> = Vec::with_capacity(zeros.saturating_add(digits.len()));
    out.resize(zeros, alphabet[0]);
    out.extend(digits.iter().rev().map(|&d| alphabet[usize::from(d)]));
    ascii_to_string(out)
}

/// Decode text produced by [`radix_encode`].
///
/// `fold_ascii_case` accepts uppercase spellings of lowercase alphabet
/// characters (Base36), while Base62 stays case-sensitive. Leading zero digits
/// become leading zero bytes. Returns `None` for characters outside `alphabet`
/// and when the decoded bytes are not valid UTF-8.
///
/// Digits are consumed in groups of `k` (the largest power `radix^k` that fits
/// `u32`) and accumulated into little-endian 32-bit limbs, so each group costs
/// one pass over a quarter of the decoded bytes instead of one pass per digit.
fn radix_decode(text: &str, alphabet: &[u8], fold_ascii_case: bool) -> Option<String> {
    let radix = alphabet.len() as u32;
    if radix < 2 {
        return None;
    }
    let mut lut = reverse_lut(alphabet);
    if fold_ascii_case {
        for &a in alphabet {
            lut[usize::from(a.to_ascii_uppercase())] = lut[usize::from(a)];
        }
    }
    let bytes = text.as_bytes();
    // Leading zero digits contribute nothing to the number; they are restored
    // as leading zero bytes below, so skip them in the accumulation.
    let zeros = bytes.iter().take_while(|&&b| b == alphabet[0]).count();
    let (group, _place) = radix_group(radix);
    // powers[j] = radix^j for every group size the loop can use.
    let mut powers = [0u32; 32];
    powers[0] = 1;
    let mut j = 1usize;
    while j < powers.len() {
        match powers[j - 1].checked_mul(radix) {
            Some(power) => powers[j] = power,
            None => break,
        }
        j += 1;
    }
    let mut limbs: Vec<u32> = Vec::with_capacity(text.len() / 4 + 1);
    let mut i = zeros;
    while i < bytes.len() {
        let take = (bytes.len() - i).min(group as usize);
        let mut chunk = 0u32;
        for &b in &bytes[i..i + take] {
            let digit = lut[usize::from(b)];
            if digit == INVALID {
                return None;
            }
            // `take` digits always fit: chunk < radix^take <= radix^group <= u32::MAX.
            chunk = chunk * radix + u32::from(digit);
        }
        // A 32-bit limb times radix^take plus the carry never overflows u64:
        // (2^32 - 1) * (2^32 - 1) + (2^32 - 2) < 2^64.
        let scale = u64::from(powers[take]);
        let mut carry = u64::from(chunk);
        for limb in limbs.iter_mut() {
            let acc = u64::from(*limb) * scale + carry;
            *limb = acc as u32;
            carry = acc >> 32;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
        i += take;
    }
    let mut decoded: Vec<u8> =
        Vec::with_capacity(zeros.saturating_add(limbs.len().saturating_mul(4)));
    decoded.resize(zeros, 0);
    if let Some(highest) = limbs.iter().rposition(|&l| l != 0) {
        let top = limbs[highest];
        let skip = (top.leading_zeros() / 8) as usize;
        decoded.extend_from_slice(&top.to_be_bytes()[skip..]);
        for &l in limbs[..highest].iter().rev() {
            decoded.extend_from_slice(&l.to_be_bytes());
        }
    }
    String::from_utf8(decoded).ok()
}

// ---- Base36 ----

/// Encode UTF-8 bytes as lowercase Base36 text.
pub fn base36_encode(input: &str) -> String {
    radix_encode(input.as_bytes(), BASE36_ALPHABET)
}

/// Decode Base36 text (case-insensitive, surrounding whitespace ignored).
pub fn base36_decode(input: &str) -> Option<String> {
    radix_decode(input.trim(), BASE36_ALPHABET, true)
}

// ---- Base62 ----

/// Encode UTF-8 bytes as Base62 text using the alphabet `0-9A-Za-z`.
pub fn base62_encode(input: &str) -> String {
    radix_encode(input.as_bytes(), BASE62_ALPHABET)
}

/// Decode Base62 text (case-sensitive, surrounding whitespace ignored).
pub fn base62_decode(input: &str) -> Option<String> {
    radix_decode(input.trim(), BASE62_ALPHABET, false)
}

// ---- Z85 (ZeroMQ RFC 32/Z85) ----

/// Reverse lookup table for the Z85 alphabet, built at compile time.
const Z85_LUT: [u8; 256] = reverse_lut(Z85_ALPHABET);

/// Encode UTF-8 bytes as ZeroMQ Z85 text.
///
/// Z85 encodes each 32-bit word as five characters, so the input length must
/// be a multiple of four bytes; `None` is returned otherwise. The five digits
/// of a word are extracted by repeated division by the constant 85 (a multiply
/// and shift after optimization) and the ASCII result is assembled in one
/// pre-sized `Vec<u8>`.
pub fn z85_encode(input: &str) -> Option<String> {
    let data = input.as_bytes();
    if data.len() % 4 != 0 {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(data.len().saturating_div(4).saturating_mul(5));
    for chunk in data.chunks_exact(4) {
        let mut value = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let d4 = (value % 85) as usize;
        value /= 85;
        let d3 = (value % 85) as usize;
        value /= 85;
        let d2 = (value % 85) as usize;
        value /= 85;
        let d1 = (value % 85) as usize;
        value /= 85;
        let d0 = value as usize;
        out.extend_from_slice(&[
            Z85_ALPHABET[d0],
            Z85_ALPHABET[d1],
            Z85_ALPHABET[d2],
            Z85_ALPHABET[d3],
            Z85_ALPHABET[d4],
        ]);
    }
    Some(ascii_to_string(out))
}

/// Decode ZeroMQ Z85 text (surrounding whitespace ignored).
///
/// Returns `None` for a length that is not a multiple of five, characters
/// outside the Z85 alphabet, values that overflow 32 bits and when the decoded
/// bytes are not valid UTF-8.
pub fn z85_decode(input: &str) -> Option<String> {
    let text = input.trim();
    if text.len() % 5 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 5 * 4);
    for chunk in text.as_bytes().chunks_exact(5) {
        // Five digits are below 85^5 < 2^33, so the u64 accumulator cannot
        // overflow; the final range check rejects values above u32::MAX.
        let mut value: u64 = 0;
        for &c in chunk {
            let digit = Z85_LUT[usize::from(c)];
            if digit == INVALID {
                return None;
            }
            value = value * 85 + u64::from(digit);
        }
        if value > u64::from(u32::MAX) {
            return None;
        }
        out.extend_from_slice(&(value as u32).to_be_bytes());
    }
    String::from_utf8(out).ok()
}

// ---- Base45 (RFC 9285, QR codes) ----

/// Reverse lookup table for the Base45 alphabet, built at compile time.
const BASE45_LUT: [u8; 256] = reverse_lut(BASE45_ALPHABET);

/// Encode UTF-8 bytes as QR Base45 text (RFC 9285).
///
/// Two bytes become three characters and a final lone byte becomes two
/// characters, least significant digit first. A byte pair is at most
/// `u16::MAX`, so the arithmetic stays in `u16`; `chunks_exact` keeps the pair
/// loop branch-free and the odd tail is handled once.
pub fn base45_encode(input: &str) -> String {
    let data = input.as_bytes();
    let mut out: Vec<u8> =
        Vec::with_capacity((data.len() / 2).saturating_mul(3) + (data.len() % 2) * 2);
    let mut pairs = data.chunks_exact(2);
    for pair in &mut pairs {
        let n = (u16::from(pair[0]) << 8) | u16::from(pair[1]);
        out.push(BASE45_ALPHABET[usize::from(n % 45)]);
        out.push(BASE45_ALPHABET[usize::from(n / 45 % 45)]);
        out.push(BASE45_ALPHABET[usize::from(n / 2025)]);
    }
    if let [last] = pairs.remainder() {
        let n = u16::from(*last);
        out.push(BASE45_ALPHABET[usize::from(n % 45)]);
        out.push(BASE45_ALPHABET[usize::from(n / 45)]);
    }
    ascii_to_string(out)
}

/// Decode QR Base45 text (RFC 9285).
///
/// The input is taken verbatim: the Base45 alphabet itself contains a space,
/// so surrounding whitespace must not be stripped. Returns `None` for
/// characters outside the alphabet, a dangling single character, groups whose
/// value does not fit one or two bytes, and when the decoded bytes are not
/// valid UTF-8.
pub fn base45_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 3 * 2 + 1);
    let mut groups = bytes.chunks_exact(3);
    for group in &mut groups {
        let c = BASE45_LUT[usize::from(group[0])];
        let d = BASE45_LUT[usize::from(group[1])];
        let e = BASE45_LUT[usize::from(group[2])];
        if c == INVALID || d == INVALID || e == INVALID {
            return None;
        }
        // At most 44 * 2025 + 44 * 45 + 44, so `u32` cannot overflow and the
        // range check is exactly the old `u16` checked arithmetic.
        let n = u32::from(e) * 2025 + u32::from(d) * 45 + u32::from(c);
        if n > u32::from(u16::MAX) {
            return None;
        }
        out.push((n >> 8) as u8);
        out.push((n & 0xFF) as u8);
    }
    match groups.remainder() {
        [] => {}
        [c, d] => {
            let c = BASE45_LUT[usize::from(*c)];
            let d = BASE45_LUT[usize::from(*d)];
            if c == INVALID || d == INVALID {
                return None;
            }
            let n = u16::from(d) * 45 + u16::from(c);
            if n > 255 {
                return None;
            }
            out.push(n as u8);
        }
        // A single dangling character cannot be decoded.
        _ => return None,
    }
    String::from_utf8(out).ok()
}

// ---- Base2 ----

/// The eight binary digits of every byte value.
const BYTE_BITS: [[u8; 8]; 256] = {
    let mut table = [[b'0'; 8]; 256];
    let mut value = 0usize;
    while value < 256 {
        let mut bit = 0usize;
        while bit < 8 {
            table[value][bit] = b'0' + (((value >> (7 - bit)) & 1) as u8);
            bit += 1;
        }
        value += 1;
    }
    table
};

/// Encode UTF-8 bytes as binary digits, eight bits per byte: `"A"` ->
/// `"01000001"`.
pub fn base2_encode(input: &str) -> String {
    let data = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(data.len().saturating_mul(8));
    for &b in data {
        out.extend_from_slice(&BYTE_BITS[usize::from(b)]);
    }
    ascii_to_string(out)
}

/// Decode binary digits back to text.
///
/// ASCII whitespace is ignored; the digit count must be a multiple of eight.
/// Returns `None` for other characters, incomplete bytes and when the decoded
/// bytes are not valid UTF-8.
pub fn base2_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() / 8);
    let mut i = 0usize;
    // Word fast path: eight binary digits in a row are one byte. The bytes are
    // read little-endian, so the arithmetic is host-independent. After
    // xoring out 0x30 each byte must be 0 or 1; multiplying by
    // 0x8040201008040201 gathers those bits into the top byte (each bit lands
    // on a distinct output position, so there are no carries).
    while i + 8 <= bytes.len() {
        let mut word_bytes = [0u8; 8];
        word_bytes.copy_from_slice(&bytes[i..i + 8]);
        let bits = u64::from_le_bytes(word_bytes) ^ 0x3030_3030_3030_3030;
        if bits & 0x0101_0101_0101_0101 != bits {
            break;
        }
        out.push((bits.wrapping_mul(0x8040_2010_0804_0201) >> 56) as u8);
        i += 8;
    }
    let mut byte = 0u8;
    let mut bits = 0u32;
    for &b in &bytes[i..] {
        if b.is_ascii_whitespace() {
            continue;
        }
        byte = (byte << 1)
            | match b {
                b'0' => 0,
                b'1' => 1,
                _ => return None,
            };
        bits += 1;
        if bits == 8 {
            out.push(byte);
            byte = 0;
            bits = 0;
        }
    }
    if bits != 0 {
        return None;
    }
    String::from_utf8(out).ok()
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

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn base36_round_trip_and_invalid_input() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select base36_encode('1')")?.as_deref(),
            Some("1d")
        );
        assert_eq!(
            text(&db, "select base36_encode('abc')")?.as_deref(),
            Some("3ssir")
        );
        assert_eq!(
            text(&db, "select base36_decode('3ssir')")?.as_deref(),
            Some("abc")
        );
        // Decoding is case-insensitive.
        assert_eq!(
            text(&db, "select base36_decode('3SSIR')")?.as_deref(),
            Some("abc")
        );
        // Characters outside the alphabet yield NULL.
        assert_eq!(text(&db, "select base36_decode('3ss!r')")?, None);
        // Arbitrary UTF-8 text survives a round trip.
        assert_eq!(
            text(&db, "select base36_decode(base36_encode('日本語'))")?.as_deref(),
            Some("日本語")
        );
        // Empty text round-trips to empty text.
        assert_eq!(
            text(&db, "select base36_decode(base36_encode(''))")?.as_deref(),
            Some("")
        );
        Ok(())
    }

    #[test]
    fn base62_round_trip_and_case_sensitivity() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select base62_encode('1')")?.as_deref(),
            Some("n")
        );
        assert_eq!(
            text(&db, "select base62_encode('a')")?.as_deref(),
            Some("1Z")
        );
        assert_eq!(
            text(&db, "select base62_decode('1Z')")?.as_deref(),
            Some("a")
        );
        // Base62 is case-sensitive: 'z' (61) and 'Z' (35) are different digits.
        assert_eq!(
            text(&db, "select base62_decode('z')")?.as_deref(),
            Some("=")
        );
        assert_eq!(
            text(&db, "select base62_decode('Z')")?.as_deref(),
            Some("#")
        );
        // Characters outside the alphabet yield NULL.
        assert_eq!(text(&db, "select base62_decode('a-b')")?, None);
        // Arbitrary UTF-8 text survives a round trip.
        assert_eq!(
            text(&db, "select base62_decode(base62_encode('こんにちは'))")?.as_deref(),
            Some("こんにちは")
        );
        Ok(())
    }

    #[test]
    fn z85_known_vector_and_length_rules() -> rusqlite::Result<()> {
        let db = db()?;
        // "Hell" is exactly one 32-bit word.
        assert_eq!(
            text(&db, "select z85_encode('Hell')")?.as_deref(),
            Some("nm=QN")
        );
        assert_eq!(
            text(&db, "select z85_decode('nm=QN')")?.as_deref(),
            Some("Hell")
        );
        // A remaining partial word cannot be encoded.
        assert_eq!(text(&db, "select z85_encode('Hello')")?, None);
        // A length that is not a multiple of five cannot be decoded.
        assert_eq!(text(&db, "select z85_decode('nm=QN!')")?, None);
        // Characters outside the alphabet are rejected.
        assert_eq!(text(&db, "select z85_decode('nm=Q\"')")?, None);
        // "Hello" decodes to bytes that are not valid UTF-8, so it is NULL.
        assert_eq!(text(&db, "select z85_decode('Hello')")?, None);
        // Eight bytes (two words) round-trip.
        assert_eq!(
            text(&db, "select z85_decode(z85_encode('abcdefgh'))")?.as_deref(),
            Some("abcdefgh")
        );
        Ok(())
    }

    #[test]
    fn base45_rfc9285_vectors() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select base45_encode('AB')")?.as_deref(),
            Some("BB8")
        );
        assert_eq!(
            text(&db, "select base45_decode('BB8')")?.as_deref(),
            Some("AB")
        );
        assert_eq!(
            text(&db, "select base45_encode('Hello!!')")?.as_deref(),
            Some("%69 VD92EX0")
        );
        assert_eq!(
            text(&db, "select base45_decode('%69 VD92EX0')")?.as_deref(),
            Some("Hello!!")
        );
        assert_eq!(
            text(&db, "select base45_encode('base-45')")?.as_deref(),
            Some("UJCLQE7W581")
        );
        assert_eq!(
            text(&db, "select base45_decode('UJCLQE7W581')")?.as_deref(),
            Some("base-45")
        );
        assert_eq!(
            text(&db, "select base45_encode('ietf!')")?.as_deref(),
            Some("QED8WEX0")
        );
        // A dangling single character is invalid.
        assert_eq!(text(&db, "select base45_decode('A')")?, None);
        // A three-character group must not exceed 0xFFFF.
        assert_eq!(text(&db, "select base45_decode(':::')")?, None);
        Ok(())
    }

    #[test]
    fn base2_round_trip_and_invalid_input() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select base2_encode('A')")?.as_deref(),
            Some("01000001")
        );
        assert_eq!(
            text(&db, "select base2_decode('01000001')")?.as_deref(),
            Some("A")
        );
        // Whitespace between digits is ignored.
        assert_eq!(
            text(&db, "select base2_decode('0100 0001')")?.as_deref(),
            Some("A")
        );
        // Incomplete bytes and non-binary digits yield NULL.
        assert_eq!(text(&db, "select base2_decode('0100000')")?, None);
        assert_eq!(text(&db, "select base2_decode('01000002')")?, None);
        // 0xFF is not valid UTF-8, so it is NULL rather than an error.
        assert_eq!(text(&db, "select base2_decode('11111111')")?, None);
        // Arbitrary UTF-8 text survives a round trip.
        assert_eq!(
            text(&db, "select base2_decode(base2_encode('日本語'))")?.as_deref(),
            Some("日本語")
        );
        Ok(())
    }

    #[test]
    fn radix_leading_zeros_empty_and_large_inputs() {
        // Empty text round-trips and encodes to nothing.
        assert_eq!(base36_encode(""), "");
        assert_eq!(base62_encode(""), "");
        assert_eq!(base36_decode("").as_deref(), Some(""));
        assert_eq!(base62_decode("").as_deref(), Some(""));
        // Leading NUL bytes become leading zero digits and survive decoding.
        for input in ["\0\0\0abc", "\0", "\0\0\0\0"] {
            let zeros = input.bytes().take_while(|&b| b == 0).count();
            let b36 = base36_encode(input);
            let b62 = base62_encode(input);
            assert!(b36.starts_with(&"0".repeat(zeros)), "base36 = {}", b36);
            assert!(b62.starts_with(&"0".repeat(zeros)), "base62 = {}", b62);
            assert_eq!(base36_decode(&b36).as_deref(), Some(input));
            assert_eq!(base62_decode(&b62).as_deref(), Some(input));
        }
        // Large multi-byte input survives both bases.
        let big: String = "0123456789abcdef日本語XYZ !?".repeat(200);
        assert_eq!(
            base36_decode(&base36_encode(&big)).as_deref(),
            Some(big.as_str())
        );
        assert_eq!(
            base62_decode(&base62_encode(&big)).as_deref(),
            Some(big.as_str())
        );
        // Unknown characters are rejected anywhere in the text.
        assert_eq!(base36_decode("3ssir!"), None);
        assert_eq!(base62_decode("1Z-"), None);
        assert_eq!(base62_decode("ab c"), None);
        // Base36 folds case; Base62 does not.
        assert_eq!(base36_decode("3SSIR").as_deref(), Some("abc"));
        assert_ne!(base62_decode("z"), base62_decode("Z"));
        // Surrounding whitespace is ignored.
        assert_eq!(base36_decode("  3ssir\t").as_deref(), Some("abc"));
        assert_eq!(base62_decode(" 1Z ").as_deref(), Some("a"));
    }

    #[test]
    fn z85_base45_base2_edge_cases() {
        // Empty input.
        assert_eq!(z85_encode(""), Some(String::new()));
        assert_eq!(z85_decode("").as_deref(), Some(""));
        assert_eq!(z85_decode("   ").as_deref(), Some(""));
        assert_eq!(base45_encode(""), "");
        assert_eq!(base45_decode("").as_deref(), Some(""));
        assert_eq!(base2_encode(""), "");
        assert_eq!(base2_decode("").as_deref(), Some(""));
        assert_eq!(base2_decode(" \t\r\n").as_deref(), Some(""));

        // z85: partial words and out-of-range words are rejected.
        assert_eq!(z85_encode("abc"), None);
        assert_eq!(z85_decode("nm=Q"), None);
        // 85^5 - 1 does not fit 32 bits.
        assert_eq!(z85_decode("#####"), None);

        // base45: dangling characters and overflowing groups are rejected.
        assert_eq!(base45_decode("A"), None);
        // Two space digits are 36 + 36 * 45 = 1656 > 255.
        assert_eq!(base45_decode("  "), None);
        assert_eq!(base45_decode(":::"), None);

        // base2: incomplete bytes and non-binary digits are rejected.
        assert_eq!(base2_decode("0100000"), None);
        assert_eq!(base2_decode("0100000 2"), None);
    }

    #[test]
    fn large_round_trips_for_linear_codecs() {
        // ASCII keeps the z85 input on whole 32-bit words.
        let ascii = "The quick brown fox jumps over the lazy dog 0123456789";
        let z85_input = &ascii[..ascii.len() - ascii.len() % 4];
        let z85 = z85_encode(z85_input);
        assert_eq!(
            z85.as_deref().and_then(z85_decode).as_deref(),
            Some(z85_input)
        );

        let text = "base2/base45 大入力テスト!".repeat(300);
        assert_eq!(
            base45_decode(&base45_encode(&text)).as_deref(),
            Some(text.as_str())
        );
        assert_eq!(
            base2_decode(&base2_encode(&text)).as_deref(),
            Some(text.as_str())
        );
    }
}
