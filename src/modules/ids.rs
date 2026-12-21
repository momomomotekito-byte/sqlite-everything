//! Identifier generators (UUIDv4, UUIDv7, ULID, NanoID) plus helpers to
//! inspect and convert them.
//!
//! Entropy deliberately avoids OS randomness: BLAKE3 is fed with the current
//! time, a process-wide atomic counter, the output address and a block index.
//! The counter guarantees that two ids produced by this process never see the
//! same hash input, and UUIDv7 / ULID stay monotonic even within a single
//! millisecond. UUIDv4 only needs 122 random bits, so it uses a cheaper
//! counter + clock splitmix64 mix instead of a full BLAKE3 block.

use crate::util::{err, flags, int, s};
use rusqlite::{
    functions::{Context, FunctionFlags},
    Connection, Result,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// 48-bit mask for millisecond timestamps (UUIDv7 / ULID).
const MASK48: u64 = (1 << 48) - 1;
/// 80-bit mask for the ULID random component.
const MASK80: u128 = (1 << 80) - 1;

/// Process-wide entropy counter: every hash block consumes a fresh value.
static COUNTER: AtomicU64 = AtomicU64::new(0);
/// Last UUIDv7 state packed as `(unix_ms << 12) | sequence`.
static UUID7_STATE: AtomicU64 = AtomicU64::new(0);
/// Last ULID state: `(unix_ms, 80-bit random component)`.
static ULID_STATE: Mutex<(u64, u128)> = Mutex::new((0, 0));

pub fn register(db: &Connection) -> Result<()> {
    // Random generators must NOT be flagged deterministic: SQLite would then
    // be allowed to constant-fold them and return one id for every row.
    let rand_flags = FunctionFlags::SQLITE_UTF8;
    db.create_scalar_function("uuid4", 0, rand_flags, |_ctx| Ok(uuid4()))?;
    db.create_scalar_function("uuid7", 0, rand_flags, |_ctx| Ok(uuid7()))?;
    db.create_scalar_function("ulid", 0, rand_flags, |_ctx| Ok(ulid()))?;
    db.create_scalar_function("nanoid", 1, rand_flags, |ctx| {
        Ok(nanoid(nanoid_len(int(ctx, 0)?)))
    })?;

    // Deterministic inspectors / converters.
    db.create_scalar_function("uuid_version", 1, flags(), |ctx| {
        uuid_version(&s(ctx, 0)?)
            .map(|v| v as i64)
            .ok_or_else(|| err("expected a UUID"))
    })?;
    db.create_scalar_function("uuid7_timestamp", 1, flags(), |ctx| {
        uuid7_timestamp(&s(ctx, 0)?)
            .map(|ms| ms as i64)
            .ok_or_else(|| err("expected a UUIDv7"))
    })?;
    db.create_scalar_function("ulid_timestamp", 1, flags(), |ctx| {
        ulid_timestamp(&s(ctx, 0)?)
            .map(|ms| ms as i64)
            .ok_or_else(|| err("expected a ULID"))
    })?;
    db.create_scalar_function("uuid_to_bytes", 1, flags(), |ctx| {
        uuid_to_bytes(&s(ctx, 0)?)
            .map(|b| b.to_vec())
            .ok_or_else(|| err("expected a UUID"))
    })?;
    db.create_scalar_function("bytes_to_uuid", 1, flags(), |ctx| {
        bytes_to_uuid(&blob(ctx, 0)?).ok_or_else(|| err("expected exactly 16 bytes"))
    })?;
    Ok(())
}

/// Clamp the SQL `n` argument: negative/zero become 1, giant values 128.
fn nanoid_len(n: i64) -> usize {
    n.clamp(1, 128) as usize
}

/// Current UNIX time in nanoseconds (0 if the clock is before the epoch).
fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Current UNIX time in milliseconds, truncated to the 48 bits used by
/// UUIDv7 and ULID (wraps in year 10889).
fn now_ms() -> u64 {
    (now_nanos() / 1_000_000) as u64 & MASK48
}

/// Fill `out` with BLAKE3-derived bytes. One hash covers up to 32 bytes; the
/// hasher input mixes the current time, a fresh counter value, the output
/// address and a block index, so blocks and calls never repeat.
fn fill_entropy(out: &mut [u8]) {
    let t = now_nanos();
    let addr = out.as_ptr() as u64;
    let mut pos = 0usize;
    let mut block = 0u64;
    while pos < out.len() {
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&(t as u64).to_le_bytes());
        hasher.update(&((t >> 64) as u64).to_le_bytes());
        hasher.update(&counter.to_le_bytes());
        hasher.update(&addr.to_le_bytes());
        hasher.update(&block.to_le_bytes());
        let digest = hasher.finalize();
        let digest = digest.as_bytes();
        let take = (out.len() - pos).min(digest.len());
        // `take` always fits both buffers; `if let` keeps the path panic-free.
        if let (Some(dst), Some(src)) = (out.get_mut(pos..pos + take), digest.get(..take)) {
            dst.copy_from_slice(src);
        }
        pos += take;
        block = block.wrapping_add(1);
    }
}

fn entropy(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    fill_entropy(&mut out);
    out
}

fn entropy_array<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    fill_entropy(&mut out);
    out
}

fn entropy_u64() -> u64 {
    u64::from_le_bytes(entropy_array::<8>())
}

fn set(b: &mut [u8; 16], i: usize, v: u8) {
    if let Some(x) = b.get_mut(i) {
        *x = v;
    }
}

/// One splitmix64 step: a bijective 64-bit mixer.
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// 128 bits of UUIDv4 entropy: the high half is a bijection of a fresh
/// counter value, so two calls in this process never collide; the low half
/// mixes the current time.
fn uuid4_entropy() -> [u8; 16] {
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = now_nanos() as u64;
    let hi = splitmix64(c);
    let lo = splitmix64(hi ^ t);
    let mut out = [0u8; 16];
    // Two exactly-8-byte chunks, so `copy_from_slice` cannot panic.
    for (dst, word) in out.chunks_exact_mut(8).zip([hi, lo]) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    out
}

pub fn uuid4() -> String {
    let mut b = uuid4_entropy();
    if let Some(x) = b.get_mut(6) {
        *x = (*x & 0x0f) | 0x40; // version 4
    }
    if let Some(x) = b.get_mut(8) {
        *x = (*x & 0x3f) | 0x80; // RFC 4122/9562 variant
    }
    fmt_uuid(&b)
}

/// Next UUIDv7 `(unix_ms, 12-bit sequence)` pair. Within one millisecond the
/// sequence increments, so ids stay strictly monotonic; across milliseconds
/// the timestamp dominates. A clock that jumps backwards never lowers the
/// timestamp.
fn uuid7_parts() -> (u64, u16) {
    let now = now_ms();
    loop {
        let prev = UUID7_STATE.load(Ordering::Relaxed);
        let prev_ms = prev >> 12;
        let prev_seq = (prev & 0x0fff) as u16;
        let (ms, seq) = if now > prev_ms {
            (now, (entropy_u64() & 0x0fff) as u16)
        } else if prev_seq < 0x0fff {
            (prev_ms, prev_seq + 1)
        } else {
            // 4096 ids in the same millisecond: borrow the next one.
            (prev_ms.saturating_add(1) & MASK48, 0)
        };
        let next = (ms << 12) | seq as u64;
        if UUID7_STATE
            .compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return (ms, seq);
        }
    }
}

pub fn uuid7() -> String {
    let (ms, seq) = uuid7_parts();
    let mut b = entropy_array::<16>();
    set(&mut b, 0, (ms >> 40) as u8);
    set(&mut b, 1, (ms >> 32) as u8);
    set(&mut b, 2, (ms >> 24) as u8);
    set(&mut b, 3, (ms >> 16) as u8);
    set(&mut b, 4, (ms >> 8) as u8);
    set(&mut b, 5, ms as u8);
    set(&mut b, 6, 0x70 | (((seq >> 8) as u8) & 0x0f)); // version 7 + seq high
    set(&mut b, 7, seq as u8);
    if let Some(x) = b.get_mut(8) {
        *x = (*x & 0x3f) | 0x80; // RFC 9562 variant
    }
    fmt_uuid(&b)
}

/// Hex digit pairs for every byte value, built at compile time.
const fn hex_pairs() -> [[u8; 2]; 256] {
    let digits = *b"0123456789abcdef";
    let mut table = [[0u8; 2]; 256];
    let mut i = 0usize;
    while i < 256 {
        table[i] = [digits[i >> 4], digits[i & 0x0f]];
        i += 1;
    }
    table
}

/// One precomputed hex digit pair per byte value.
static HEX_PAIRS: [[u8; 2]; 256] = hex_pairs();

fn fmt_uuid(b: &[u8; 16]) -> String {
    // Canonical 8-4-4-4-12 layout in one pass: a hyphen before bytes 4, 6, 8
    // and 10, two hex-table digits per byte, tracked by output position.
    let mut buf = [0u8; 36];
    let mut pos = 0usize;
    for (i, x) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            if let Some(dst) = buf.get_mut(pos) {
                *dst = b'-';
            }
            pos += 1;
        }
        // Every byte value has a table entry; the fallback is unreachable.
        let pair = HEX_PAIRS.get(*x as usize).copied().unwrap_or([b'0', b'0']);
        if let Some(dst) = buf.get_mut(pos..pos + 2) {
            dst.copy_from_slice(&pair);
        }
        pos += 2;
    }
    // `buf` only holds ASCII hex digits and hyphens, so UTF-8 validation always
    // succeeds; the exact-size Vec keeps this to a single allocation.
    String::from_utf8(buf.to_vec()).unwrap_or_default()
}

fn random80() -> u128 {
    let mut v = 0u128;
    for x in entropy_array::<10>() {
        v = (v << 8) | x as u128;
    }
    v
}

/// Monotonic ULID suffix: inside the same millisecond the 80-bit random part
/// is incremented (a 2^80 wrap borrows the next millisecond); on a new
/// millisecond it is fresh. A backwards clock is ignored.
fn ulid_parts(now: u64) -> (u64, u128) {
    let mut state = ULID_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let (last_ms, last) = *state;
    let ms = now.max(last_ms);
    let (ms, rnd) = if ms == last_ms {
        match last.checked_add(1).filter(|v| *v <= MASK80) {
            Some(v) => (ms, v),
            None => (ms.saturating_add(1) & MASK48, random80()),
        }
    } else {
        (ms, random80())
    };
    *state = (ms, rnd);
    (ms, rnd)
}

/// Encode `(unix_ms, random80)` as a 26-character Crockford base32 ULID.
fn encode_ulid(ms: u64, rnd: u128) -> String {
    const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let v = (((ms & MASK48) as u128) << 80) | (rnd & MASK80);
    let mut out = String::with_capacity(26);
    for i in (0..26).rev() {
        let d = ((v >> (5 * i)) & 0x1f) as usize;
        out.push(CROCKFORD.get(d).copied().unwrap_or(b'0') as char);
    }
    out
}

pub fn ulid() -> String {
    let (ms, rnd) = ulid_parts(now_ms());
    encode_ulid(ms, rnd)
}

pub fn nanoid(n: usize) -> String {
    const ALPHABET: &[u8] = b"_-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    entropy(n)
        .iter()
        .map(|b| ALPHABET.get((*b as usize) & 63).copied().unwrap_or(b'_') as char)
        .collect()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parse a UUID from canonical `8-4-4-4-12`, plain 32 hex digits, an optional
/// `urn:uuid:` prefix or `{...}` braces. Case-insensitive; returns `None` on
/// any malformed input (never panics).
fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let mut s = text.trim();
    if let Some(rest) = s
        .strip_prefix("urn:uuid:")
        .or_else(|| s.strip_prefix("URN:UUID:"))
    {
        s = rest;
    }
    if let Some(inner) = s.strip_prefix('{').and_then(|x| x.strip_suffix('}')) {
        s = inner;
    }
    let mut out = [0u8; 16];
    let mut idx = 0usize;
    let mut digits = 0usize;
    let mut hi = 0u8;
    let mut half = false;
    for &c in s.as_bytes() {
        if c == b'-' {
            // Hyphens are only allowed between byte groups.
            if half || !matches!(digits, 8 | 12 | 16 | 20) {
                return None;
            }
            continue;
        }
        let v = hex_val(c)?;
        if half {
            *out.get_mut(idx)? = (hi << 4) | v;
            idx += 1;
            half = false;
        } else {
            hi = v;
            half = true;
        }
        digits += 1;
    }
    if half || idx != 16 {
        None
    } else {
        Some(out)
    }
}

fn uuid_version_of(b: &[u8; 16]) -> u8 {
    b.get(6).map(|x| *x >> 4).unwrap_or(0)
}

/// 48-bit millisecond timestamp stored in the first 6 bytes of a UUIDv7.
fn uuid7_ms(b: &[u8; 16]) -> u64 {
    b.iter().take(6).fold(0u64, |acc, x| (acc << 8) | *x as u64)
}

fn crockford_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'H' => Some(c - b'A' + 10),
        b'J' | b'K' => Some(c - b'J' + 18),
        b'M' | b'N' => Some(c - b'M' + 20),
        b'P'..=b'T' => Some(c - b'P' + 22),
        b'V'..=b'Z' => Some(c - b'V' + 27),
        b'a'..=b'h' => Some(c - b'a' + 10),
        b'j' | b'k' => Some(c - b'j' + 18),
        b'm' | b'n' => Some(c - b'm' + 20),
        b'p'..=b't' => Some(c - b'p' + 22),
        b'v'..=b'z' => Some(c - b'v' + 27),
        // Common lenient aliases.
        b'I' | b'i' | b'L' | b'l' => Some(1),
        b'O' | b'o' => Some(0),
        _ => None,
    }
}

/// Decode a 26-character Crockford base32 ULID into `(unix_ms, random80)`.
/// The first character must be `0-7` because the value is 128 bits, not 130.
fn parse_ulid(text: &str) -> Option<(u64, u128)> {
    let text = text.trim();
    if text.len() != 26 {
        return None;
    }
    let mut chars = text.bytes();
    let first = crockford_val(chars.next()?)?;
    if first > 7 {
        return None;
    }
    let mut v = first as u128;
    for c in chars {
        v = (v << 5) | crockford_val(c)? as u128;
    }
    Some(((v >> 80) as u64, v & MASK80))
}

/// BLOB argument.
fn blob(ctx: &Context<'_>, i: usize) -> Result<Vec<u8>> {
    ctx.get::<Option<Vec<u8>>>(i)?
        .ok_or_else(|| err("expected a blob argument"))
}

/// Version nibble of a UUID (4 for random, 7 for time-ordered), or `None` if
/// the text is not a UUID.
pub fn uuid_version(text: &str) -> Option<u8> {
    parse_uuid(text).map(|b| uuid_version_of(&b))
}

/// 48-bit unix-ms timestamp of a UUIDv7, or `None` if `text` is not one.
pub fn uuid7_timestamp(text: &str) -> Option<u64> {
    let b = parse_uuid(text)?;
    if uuid_version_of(&b) != 7 {
        return None;
    }
    Some(uuid7_ms(&b))
}

/// 48-bit unix-ms timestamp of a ULID, or `None` if `text` is not one.
pub fn ulid_timestamp(text: &str) -> Option<u64> {
    parse_ulid(text).map(|(ms, _)| ms)
}

/// 16 raw bytes of a UUID, or `None` if the text is not a UUID.
pub fn uuid_to_bytes(text: &str) -> Option<[u8; 16]> {
    parse_uuid(text)
}

/// Canonical UUID text from exactly 16 bytes, or `None` for any other length.
pub fn bytes_to_uuid(bytes: &[u8]) -> Option<String> {
    let b: [u8; 16] = bytes.try_into().ok()?;
    Some(fmt_uuid(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CROCKFORD_CHARS: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    fn check_uuid_shape(u: &str, version: u8) {
        assert_eq!(u.len(), 36, "uuid length: {u}");
        let b = parse_uuid(u).expect("generated UUID must parse");
        assert_eq!(uuid_version_of(&b), version, "version: {u}");
        assert_eq!(b.get(8).map(|x| *x >> 6), Some(0b10), "variant: {u}");
        assert_eq!(fmt_uuid(&b), u, "canonical round-trip: {u}");
    }

    #[test]
    fn uuid4_shape_and_version() {
        for _ in 0..100 {
            check_uuid_shape(&uuid4(), 4);
        }
    }

    #[test]
    fn uuid7_is_unique_and_monotonic() {
        let mut prev = String::new();
        for _ in 0..1000 {
            let u = uuid7();
            check_uuid_shape(&u, 7);
            assert!(u > prev, "uuid7 must strictly increase: {prev} >= {u}");
            prev = u;
        }
    }

    #[test]
    fn version_and_timestamp_helpers() {
        let u4 = uuid4();
        assert_eq!(uuid_version(&u4), Some(4));
        let u7 = uuid7();
        assert_eq!(uuid_version(&u7), Some(7));
        let ms = uuid7_timestamp(&u7).expect("v7 timestamp");
        let now = now_ms();
        assert!(ms + 60_000 >= now, "timestamp too old: {ms} < {now}");
        assert!(ms <= now + 60_000, "timestamp too new: {ms} > {now}");
        assert_eq!(uuid_version("not-a-uuid"), None);
        assert_eq!(uuid7_timestamp(&u4), None);
    }

    #[test]
    fn ulid_shape_and_monotonic() {
        let mut prev = String::new();
        for _ in 0..1000 {
            let u = ulid();
            assert_eq!(u.len(), 26);
            assert!(
                u.chars().all(|c| CROCKFORD_CHARS.contains(c)),
                "alphabet: {u}"
            );
            assert!(u.as_bytes().first().map(|c| *c <= b'7').unwrap_or(false));
            assert!(u > prev, "ulid must strictly increase: {prev} >= {u}");
            prev = u;
        }
    }

    #[test]
    fn ulid_encodes_timestamp_and_roundtrips() {
        for ms in [0u64, 1, 1_700_000_000_000, MASK48] {
            let u = encode_ulid(ms, 0);
            assert_eq!(parse_ulid(&u), Some((ms, 0)));
            assert_eq!(ulid_timestamp(&u), Some(ms));
        }
        let max = encode_ulid(MASK48, MASK80);
        assert_eq!(max.as_bytes().first(), Some(&b'7'));
        assert_eq!(parse_ulid(&max), Some((MASK48, MASK80)));
        let lower = encode_ulid(12_345, 7).to_lowercase();
        assert_eq!(parse_ulid(&lower), Some((12_345, 7)));
        assert_eq!(parse_ulid("8ZZZZZZZZZZZZZZZZZZZZZZZZZ"), None);
        assert_eq!(parse_ulid("01ARZ3NDEKTSV4RRFFQ69G5FA"), None);
    }

    #[test]
    fn nanoid_length_alphabet_and_uniqueness() {
        const ALPHABET: &str = "_-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let mut seen = std::collections::HashSet::new();
        for n in [1usize, 5, 21, 128] {
            for _ in 0..20 {
                let id = nanoid(n);
                assert_eq!(id.len(), n);
                assert!(
                    id.chars().all(|c| ALPHABET.contains(c)),
                    "alphabet: {id}"
                );
                assert!(seen.insert(id), "nanoid collided");
            }
        }
        assert_eq!(nanoid(0), "");
        assert_eq!(nanoid_len(-5), 1);
        assert_eq!(nanoid_len(0), 1);
        assert_eq!(nanoid_len(i64::MAX), 128);
    }

    #[test]
    fn parse_uuid_accepts_canonical_and_rejects_junk() {
        let canonical = "018f4f6e-1a2b-7c3d-8e4f-0123456789ab";
        let b = parse_uuid(canonical).expect("canonical");
        assert_eq!(fmt_uuid(&b), canonical);
        assert_eq!(parse_uuid("018F4F6E1A2B7C3D8E4F0123456789AB"), Some(b));
        assert_eq!(parse_uuid(&format!("{{{canonical}}}")), Some(b));
        assert_eq!(parse_uuid(&format!("urn:uuid:{canonical}")), Some(b));
        for bad in [
            "",
            "xyz",
            "018f4f6e-1a2b-7c3d-8e4f-0123456789a",
            "018f4f6e1a2b7c3d8e4f0123456789abc",
            "018f-4f6e1a2b7c3d8e4f0123456789ab",
        ] {
            assert_eq!(parse_uuid(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn uuid_bytes_roundtrip() {
        let u = uuid4();
        let b = uuid_to_bytes(&u).expect("uuid bytes");
        assert_eq!(b.len(), 16);
        assert_eq!(bytes_to_uuid(&b).as_deref(), Some(u.as_str()));
        assert_eq!(bytes_to_uuid(&b[..15]), None);
        assert_eq!(bytes_to_uuid(&[]), None);
    }

    #[test]
    fn entropy_handles_edge_lengths() {
        assert!(entropy(0).is_empty());
        assert_eq!(entropy(1).len(), 1);
        assert_eq!(entropy(33).len(), 33);
        assert_ne!(entropy(32), entropy(32));
    }
}
