//! Extra time-ordered identifier helpers: KSUID, ObjectId, Snowflake, CUID2
//! and TSID, plus small inspectors for the timestamps they embed.
//!
//! No OS randomness is used anywhere: every "random" byte is produced by
//! BLAKE3 fed with the current time, a process-wide atomic counter, the output
//! address and a block index (see `fill_entropy`). The counter guarantees that
//! two ids produced by this process never hash the same input, even when they
//! are created inside a single clock tick.

use crate::util::{flags, int, s};
use rusqlite::functions::FunctionFlags;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Seconds since the KSUID epoch (2014-05-13T16:53:20Z).
const KSUID_EPOCH: u64 = 1_400_000_000;
/// 41-bit mask for the Snowflake millisecond field.
const MASK41: u64 = (1 << 41) - 1;
/// 42-bit mask for the TSID millisecond field.
const MASK42: u64 = (1 << 42) - 1;
/// 22-bit mask for the TSID random field.
const RAND22_MASK: u32 = (1 << 22) - 1;
/// 24-bit mask for the ObjectId counter.
const OBJECTID_COUNTER_MASK: u64 = 0x00ff_ffff;
/// Lowercase hex digits used by ObjectId.
const HEX: &[u8; 16] = b"0123456789abcdef";
/// Crockford base32 alphabet (no I, L, O or U).
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// Base62 alphabet: digits, then uppercase, then lowercase (KSUID order).
const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Process-wide entropy counter: every hash block consumes a fresh value.
static COUNTER: AtomicU64 = AtomicU64::new(0);
/// ObjectId per-process counter (only the low 24 bits are used).
static OBJECTID_COUNTER: AtomicU64 = AtomicU64::new(0);
/// Last TSID state: `(unix_ms, 22-bit random component)`.
static TSID_STATE: Mutex<(u64, u32)> = Mutex::new((0, 0));

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    // ID generators that embed the current clock or a process-wide counter are
    // non-deterministic: SQLite must not constant-fold or index them as if the
    // same arguments always produced the same value.
    let nd = FunctionFlags::SQLITE_UTF8;
    db.create_scalar_function("ksuid", 0, nd, |_ctx| Ok(ksuid()))?;
    db.create_scalar_function("objectid", 1, nd, |ctx| Ok(objectid(int(ctx, 0)?)))?;
    db.create_scalar_function("objectid_timestamp", 1, flags(), |ctx| {
        Ok(objectid_timestamp(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("snowflake", 2, nd, |ctx| {
        Ok(snowflake(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("snowflake_timestamp", 1, flags(), |ctx| {
        Ok(snowflake_timestamp(int(ctx, 0)?))
    })?;
    db.create_scalar_function("snowflake_worker", 1, flags(), |ctx| {
        Ok(snowflake_worker(int(ctx, 0)?))
    })?;
    db.create_scalar_function("snowflake_seq", 1, flags(), |ctx| {
        Ok(snowflake_seq(int(ctx, 0)?))
    })?;
    db.create_scalar_function("cuid2", 1, flags(), |ctx| Ok(cuid2(&s(ctx, 0)?)))?;
    db.create_scalar_function("tsid", 0, nd, |_ctx| Ok(tsid()))?;
    Ok(())
}

/// Current UNIX time in nanoseconds (0 if the clock is before the epoch).
fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Current UNIX time in milliseconds.
fn now_ms() -> u64 {
    (now_nanos() / 1_000_000) as u64
}

/// Current UNIX time in seconds.
fn now_secs() -> u64 {
    (now_nanos() / 1_000_000_000) as u64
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

fn entropy_array<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    fill_entropy(&mut out);
    out
}

fn entropy_u32() -> u32 {
    u32::from_le_bytes(entropy_array::<4>())
}

/// Append one byte as two lowercase hex digits.
fn push_hex(out: &mut String, b: u8) {
    if let (Some(hi), Some(lo)) = (HEX.get(usize::from(b >> 4)), HEX.get(usize::from(b & 0x0f))) {
        out.push(char::from(*hi));
        out.push(char::from(*lo));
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

/// Encode `bytes` as exactly `len` Base62 digits (zero padded on the left).
/// The input is treated as one big-endian integer and divided by 62
/// repeatedly; no indexing can panic.
fn base62_encode(bytes: &[u8], len: usize) -> String {
    let mut digits = vec![0u8; len];
    let mut buf = bytes.to_vec();
    for i in (0..len).rev() {
        let mut rem: u32 = 0;
        for b in buf.iter_mut() {
            let cur = (rem << 8) | u32::from(*b);
            *b = (cur / 62) as u8;
            rem = cur % 62;
        }
        if let Some(d) = digits.get_mut(i) {
            *d = rem as u8;
        }
    }
    digits
        .iter()
        .map(|d| BASE62.get(*d as usize).copied().unwrap_or(b'0') as char)
        .collect()
}

/// 27-character KSUID: 4-byte epoch seconds followed by 16 random bytes,
/// encoded as Base62. The epoch is 2014-05-13T16:53:20Z, as in the KSUID spec.
pub fn ksuid() -> String {
    let ts = (now_secs().saturating_sub(KSUID_EPOCH) & 0xffff_ffff) as u32;
    let mut payload = [0u8; 20];
    if let Some(dst) = payload.get_mut(..4) {
        dst.copy_from_slice(&ts.to_be_bytes());
    }
    if let Some(rest) = payload.get_mut(4..) {
        fill_entropy(rest);
    }
    base62_encode(&payload, 27)
}

/// 24-character lowercase hex ObjectId: 4-byte unix seconds, 5 random bytes
/// and a 3-byte per-process counter. `ts` is clamped to `0..=u32::MAX`.
pub fn objectid(ts: i64) -> String {
    let secs = ts.clamp(0, u32::MAX as i64) as u32;
    let mut out = String::with_capacity(24);
    for b in secs.to_be_bytes() {
        push_hex(&mut out, b);
    }
    let mut rand = [0u8; 5];
    fill_entropy(&mut rand);
    for b in rand {
        push_hex(&mut out, b);
    }
    let counter = (OBJECTID_COUNTER.fetch_add(1, Ordering::Relaxed) & OBJECTID_COUNTER_MASK) as u32;
    let counter_bytes = counter.to_be_bytes();
    for b in counter_bytes.iter().skip(1) {
        push_hex(&mut out, *b);
    }
    out
}

/// Unix seconds stored in the first 8 hex digits of an ObjectId. Returns 0
/// when the input does not start with 8 hex digits.
pub fn objectid_timestamp(oid: &str) -> i64 {
    let mut v: u32 = 0;
    let mut n = 0usize;
    for c in oid.trim().bytes() {
        if n == 8 {
            break;
        }
        match hex_val(c) {
            Some(d) => {
                v = (v << 4) | u32::from(d);
                n += 1;
            }
            None => return 0,
        }
    }
    if n == 8 {
        i64::from(v)
    } else {
        0
    }
}

/// 63-bit Snowflake id: 41-bit unix milliseconds, 10-bit worker and 12-bit
/// sequence. `worker` is clamped to `0..=1023` and `seq` to `0..=4095`.
/// The 41-bit millisecond field wraps in 2039; callers that need uniqueness
/// must vary `worker`/`seq` or the clock.
pub fn snowflake(worker: i64, seq: i64) -> i64 {
    let worker = worker.clamp(0, 1023) as u64;
    let seq = seq.clamp(0, 4095) as u64;
    let ms = now_ms() & MASK41;
    ((ms << 22) | (worker << 12) | seq) as i64
}

/// Unix milliseconds stored in a Snowflake id.
pub fn snowflake_timestamp(id: i64) -> i64 {
    (((id as u64) >> 22) & MASK41) as i64
}

/// Worker id (`0..=1023`) stored in a Snowflake id.
pub fn snowflake_worker(id: i64) -> i64 {
    (((id as u64) >> 12) & 0x3ff) as i64
}

/// Sequence number (`0..=4095`) stored in a Snowflake id.
pub fn snowflake_seq(id: i64) -> i64 {
    ((id as u64) & 0xfff) as i64
}

/// Deterministic 24-character CUID2-style id derived from `seed`: a leading
/// lowercase letter followed by 23 base36 characters.
pub fn cuid2(seed: &str) -> String {
    const LETTERS: &[u8; 26] = b"abcdefghijklmnopqrstuvwxyz";
    const BASE36: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"cuid2:");
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let bytes = digest.as_bytes();
    let mut out = String::with_capacity(24);
    let first = usize::from(bytes.first().copied().unwrap_or(0)) % LETTERS.len();
    out.push(char::from(LETTERS.get(first).copied().unwrap_or(b'a')));
    for i in 0..23usize {
        // The BLAKE3 digest has 32 bytes, always enough for 23 characters.
        let b = usize::from(bytes.get(i + 1).copied().unwrap_or(i as u8));
        out.push(char::from(
            BASE36.get(b % BASE36.len()).copied().unwrap_or(b'0'),
        ));
    }
    out
}

/// Next TSID `(unix_ms, 22-bit random)` pair. Within one millisecond the
/// random part increments so ids stay strictly monotonic; a backwards clock
/// never lowers the timestamp.
fn tsid_parts(now: u64) -> (u64, u32) {
    let mut state = TSID_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let (last_ms, last_rand) = *state;
    let ms = now.max(last_ms);
    let (ms, rand) = if ms == last_ms {
        match last_rand.checked_add(1).filter(|v| *v <= RAND22_MASK) {
            Some(v) => (ms, v),
            // 4M ids in the same millisecond: borrow the next one.
            None => (ms.wrapping_add(1) & MASK42, 0),
        }
    } else {
        (ms, entropy_u32() & RAND22_MASK)
    };
    *state = (ms, rand);
    (ms, rand)
}

/// 13-character uppercase Crockford base32 TSID: 42-bit unix milliseconds
/// followed by a 22-bit monotonic random component.
pub fn tsid() -> String {
    let (ms, rand) = tsid_parts(now_ms());
    let v = ((ms & MASK42) << 22) | u64::from(rand & RAND22_MASK);
    let mut out = String::with_capacity(13);
    for i in (0..13).rev() {
        let d = ((v >> (5 * i)) & 0x1f) as usize;
        out.push(char::from(CROCKFORD.get(d).copied().unwrap_or(b'0')));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn conn() -> rusqlite::Result<Connection> {
        let c = Connection::open_in_memory()?;
        register(&c)?;
        Ok(c)
    }

    #[test]
    fn ksuid_is_27_base62_chars() -> rusqlite::Result<()> {
        let db = conn()?;
        let id: String = db.query_row("select ksuid()", [], |r| r.get(0))?;
        assert_eq!(id.len(), 27, "ksuid: {id}");
        const ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        assert!(id.chars().all(|c| ALPHABET.contains(c)), "ksuid: {id}");
        assert_ne!(ksuid(), ksuid(), "two calls must differ");
        Ok(())
    }

    #[test]
    fn objectid_embeds_timestamp_and_is_hex() -> rusqlite::Result<()> {
        let db = conn()?;
        let id: String = db.query_row("select objectid(1700000000)", [], |r| r.get(0))?;
        assert_eq!(id.len(), 24, "objectid: {id}");
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "objectid: {id}");
        let ts: i64 = db.query_row("select objectid_timestamp(objectid(1700000000))", [], |r| {
            r.get(0)
        })?;
        assert_eq!(ts, 1_700_000_000);
        let bad: i64 = db.query_row("select objectid_timestamp('zzzz')", [], |r| r.get(0))?;
        assert_eq!(bad, 0);
        Ok(())
    }

    #[test]
    fn snowflake_parts_roundtrip_and_clamp() -> rusqlite::Result<()> {
        let db = conn()?;
        let (ts, worker, seq): (i64, i64, i64) = db.query_row(
            "select snowflake_timestamp(x), snowflake_worker(x), snowflake_seq(x) \
             from (select snowflake(5000, 9000) as x)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(worker, 1023, "worker must be clamped");
        assert_eq!(seq, 4095, "seq must be clamped");
        let now = now_ms() as i64;
        assert!((ts - now).abs() < 60_000, "timestamp {ts} vs now {now}");
        Ok(())
    }

    #[test]
    fn cuid2_is_deterministic_and_lowercase() -> rusqlite::Result<()> {
        let db = conn()?;
        let (a, same, other): (String, i64, String) = db.query_row(
            "select cuid2('seed'), cuid2('seed') = cuid2('seed'), cuid2('other')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(a.len(), 24, "cuid2: {a}");
        assert_eq!(same, 1, "cuid2 must be deterministic");
        assert_ne!(a, other, "different seeds must differ");
        assert!(
            a.chars()
                .next()
                .map(|c| c.is_ascii_lowercase())
                .unwrap_or(false),
            "cuid2 must start with a lowercase letter: {a}"
        );
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()),
            "cuid2 alphabet: {a}"
        );
        Ok(())
    }

    #[test]
    fn tsid_is_13_crockford_chars() -> rusqlite::Result<()> {
        let db = conn()?;
        let id: String = db.query_row("select tsid()", [], |r| r.get(0))?;
        assert_eq!(id.len(), 13, "tsid: {id}");
        const ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        assert!(id.chars().all(|c| ALPHABET.contains(c)), "tsid: {id}");
        let ms = (0..13).fold(0u64, |acc, i| {
            let d = ALPHABET.find(id.as_bytes().get(i).copied().unwrap_or(b'0') as char);
            (acc << 5) | d.unwrap_or(0) as u64
        }) >> 22;
        let now = now_ms() & MASK42;
        assert!(
            ms.abs_diff(now) < 60_000,
            "tsid timestamp {ms} vs now {now}"
        );
        Ok(())
    }
}
