//! Extra non-cryptographic checksums and hashes: CRC-32, Adler-32, FNV-1a
//! (32- and 64-bit), FNV-1 (32-bit), djb2, djb2-xor, sdbm, MurmurHash3
//! (x86, 32-bit), xxHash32, CRC-16/CCITT-FALSE, CRC-8 and a plain XOR
//! checksum.
//!
//! Every function takes a single argument and hashes its bytes: TEXT
//! contributes its UTF-8 bytes (so a multi-byte character contributes
//! exactly the bytes of its UTF-8 encoding, never its Unicode scalar value),
//! BLOB contributes its raw bytes, and INTEGER contributes its decimal ASCII
//! rendering (`crc32(123)` hashes the same bytes as `crc32('123')`). REAL and
//! NULL arguments are rejected with an SQL error.
//!
//! # Return-value convention
//!
//! SQLite integers are signed 64-bit, so each hash width has one documented
//! mapping:
//!
//! - 32-bit and narrower hashes (`crc32`, `adler32`, `fnv1a_32`, `fnv1_32`,
//!   `djb2`, `djb2_xor`, `sdbm`, `murmur3_32`, `xxhash32`, `crc16_ccitt`,
//!   `crc8`, `checksum_xor`) are zero-extended into i64 and therefore always
//!   non-negative (`0..=4_294_967_295`).
//! - `fnv1a_64` keeps all 64 bits: the u64 result is reinterpreted as a
//!   signed i64 (two's complement, identical bit pattern). The value may be
//!   negative; cast it back to u64 to recover the unsigned hash.
//!
//! The empty string is hashed as zero bytes and is never treated as NULL,
//! e.g. `crc32('') = 0`, `adler32('') = 1`, `fnv1a_32('') = 2166136261`.

use rusqlite::functions::Context;
use rusqlite::types::ValueRef;

use crate::util::{err, flags};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    register_u32(db, "crc32", crc32)?;
    register_u32(db, "adler32", adler32)?;
    register_u32(db, "fnv1a_32", fnv1a_32)?;
    register_u32(db, "fnv1_32", fnv1_32)?;
    register_u32(db, "djb2", djb2)?;
    register_u32(db, "djb2_xor", djb2_xor)?;
    register_u32(db, "sdbm", sdbm)?;
    register_u32(db, "murmur3_32", murmur3_32)?;
    register_u32(db, "xxhash32", xxhash32)?;
    register_u32(db, "crc16_ccitt", crc16_ccitt)?;
    register_u32(db, "crc8", crc8)?;
    register_u32(db, "checksum_xor", checksum_xor)?;
    db.create_scalar_function("fnv1a_64", 1, flags(), |ctx| {
        let mut buf = [0u8; I64_DECIMAL_MAX];
        Ok(u64_to_i64(fnv1a_64(bytes_arg(ctx, 0, &mut buf)?)))
    })?;
    Ok(())
}

/// Registers a one-argument function whose 32-bit result is zero-extended
/// into SQLite's i64.
fn register_u32(
    db: &rusqlite::Connection,
    name: &'static str,
    f: fn(&[u8]) -> u32,
) -> rusqlite::Result<()> {
    db.create_scalar_function(name, 1, flags(), move |ctx| {
        let mut buf = [0u8; I64_DECIMAL_MAX];
        Ok(u32_to_i64(f(bytes_arg(ctx, 0, &mut buf)?)))
    })
}

/// 32-bit hashes fit losslessly in i64, so they become non-negative values.
fn u32_to_i64(value: u32) -> i64 {
    i64::from(value)
}

/// 64-bit hashes keep every bit: reinterpret u64 as i64 (two's complement).
fn u64_to_i64(value: u64) -> i64 {
    value as i64
}

// ---------------------------------------------------------------------------
// argument handling
// ---------------------------------------------------------------------------

/// Longest decimal rendering of an i64, sign included:
/// "-9223372036854775808" is exactly 20 bytes.
const I64_DECIMAL_MAX: usize = 20;

/// Argument bytes without copying: TEXT and BLOB borrow SQLite's own buffer,
/// while INTEGER is rendered as decimal ASCII into `buf`.
fn bytes_arg<'a>(
    ctx: &'a Context<'_>,
    i: usize,
    buf: &'a mut [u8; I64_DECIMAL_MAX],
) -> rusqlite::Result<&'a [u8]> {
    // SQLite enforces the declared arity, but this check keeps `get_raw`
    // (which would index out of range) provably safe.
    if i >= ctx.len() {
        return Err(err("missing argument"));
    }
    match ctx.get_raw(i) {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => Ok(bytes),
        ValueRef::Integer(value) => Ok(i64_to_decimal(value, buf)),
        ValueRef::Null => Err(err("expected a text, blob or integer argument, got null")),
        ValueRef::Real(_) => Err(err("expected a text, blob or integer argument, got real")),
    }
}

/// Renders `value` as decimal ASCII in the tail of `buf` and returns that
/// tail. `unsigned_abs` keeps i64::MIN representable: its magnitude needs 19
/// digits plus the sign, which fits `I64_DECIMAL_MAX` exactly.
fn i64_to_decimal(value: i64, buf: &mut [u8; I64_DECIMAL_MAX]) -> &[u8] {
    let mut magnitude = value.unsigned_abs();
    let negative = value < 0;
    let mut index = buf.len();
    loop {
        // At most 19 digits plus one sign fit, so index never underflows.
        index -= 1;
        buf[index] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        index -= 1;
        buf[index] = b'-';
    }
    &buf[index..]
}

// ---------------------------------------------------------------------------
// CRC-32 (slicing-by-8)
// ---------------------------------------------------------------------------

/// CRC-32 slicing-by-8 tables, generated at compile time (reflected
/// polynomial `0xEDB88320`). Table 0 is the classic byte table; table `k`
/// holds the contribution of a byte `k` positions further into the input,
/// so one iteration folds eight input bytes instead of one.
static CRC32_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            // Branchless: mask is all ones when the low bit is set.
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let previous = tables[k - 1][i];
            tables[k][i] = (previous >> 8) ^ tables[0][(previous & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    tables
};

/// CRC-32 (IEEE 802.3, reflected polynomial 0xEDB88320).
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        // chunks_exact(8) yields exactly 8 bytes; the Err arm is unreachable.
        let bytes = match <[u8; 8]>::try_from(chunk) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        // Fold the first four bytes into the running CRC, then let the
        // eight tables mix all eight bytes at once.
        let word = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) ^ crc;
        crc = CRC32_TABLES[7][(word & 0xFF) as usize]
            ^ CRC32_TABLES[6][((word >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((word >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][(word >> 24) as usize]
            ^ CRC32_TABLES[3][bytes[4] as usize]
            ^ CRC32_TABLES[2][bytes[5] as usize]
            ^ CRC32_TABLES[1][bytes[6] as usize]
            ^ CRC32_TABLES[0][bytes[7] as usize];
    }
    for &byte in chunks.remainder() {
        // Masked to 0..=255, so the lookup is always in bounds.
        let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLES[0][index];
    }
    !crc
}

// ---------------------------------------------------------------------------
// Adler-32
// ---------------------------------------------------------------------------

/// Adler-32 checksum (modulo 65521).
fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    // Largest chunk for which `b` cannot overflow u32 (same bound as zlib).
    const NMAX: usize = 5552;

    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(NMAX) {
        for &byte in chunk {
            // Wrapping keeps debug builds panic-free; NMAX guarantees that
            // neither value actually wraps (proved for 65521 / 5552).
            a = a.wrapping_add(u32::from(byte));
            b = b.wrapping_add(a);
        }
        a %= MOD_ADLER;
        b %= MOD_ADLER;
    }
    (b << 16) | a
}

// ---------------------------------------------------------------------------
// FNV family
// ---------------------------------------------------------------------------

/// FNV-1a, 32-bit variant.
fn fnv1a_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for &byte in data {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// FNV-1, 32-bit variant (multiply first, then XOR; FNV-1a is the reverse).
fn fnv1_32(data: &[u8]) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for &byte in data {
        hash = hash.wrapping_mul(0x0100_0193);
        hash ^= u32::from(byte);
    }
    hash
}

/// FNV-1a, 64-bit variant.
fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

// ---------------------------------------------------------------------------
// djb2 / sdbm
// ---------------------------------------------------------------------------

/// djb2 hash (32-bit arithmetic, seed 5381).
fn djb2(data: &[u8]) -> u32 {
    let mut hash: u32 = 5381;
    for &byte in data {
        hash = hash.wrapping_mul(33).wrapping_add(u32::from(byte));
    }
    hash
}

/// djb2 XOR variant: `hash = hash * 33 ^ byte` (seed 5381).
fn djb2_xor(data: &[u8]) -> u32 {
    let mut hash: u32 = 5381;
    for &byte in data {
        hash = hash.wrapping_mul(33) ^ u32::from(byte);
    }
    hash
}

/// sdbm hash (32-bit arithmetic: `hash = byte + hash * 65599`).
fn sdbm(data: &[u8]) -> u32 {
    let mut hash: u32 = 0;
    for &byte in data {
        hash = u32::from(byte)
            .wrapping_add(hash << 6)
            .wrapping_add(hash << 16)
            .wrapping_sub(hash);
    }
    hash
}

// ---------------------------------------------------------------------------
// MurmurHash3 (x86, 32-bit)
// ---------------------------------------------------------------------------

/// MurmurHash3, x86 32-bit variant, seed 0.
///
/// The message is consumed in 4-byte little-endian blocks with a 1..=3 byte
/// tail, followed by the standard avalanche finalizer (which mixes in the
/// message length).
fn murmur3_32(data: &[u8]) -> u32 {
    const C1: u32 = 0xCC9E_2D51;
    const C2: u32 = 0x1B87_3593;

    let mut hash: u32 = 0;

    let mut blocks = data.chunks_exact(4);
    for block in blocks.by_ref() {
        // chunks_exact(4) yields exactly 4 bytes; try_from avoids indexing.
        let bytes = match <[u8; 4]>::try_from(block) {
            Ok(bytes) => bytes,
            Err(_) => continue, // unreachable
        };
        let mut k = u32::from_le_bytes(bytes);
        k = k.wrapping_mul(C1);
        k = k.rotate_left(15);
        k = k.wrapping_mul(C2);
        hash ^= k;
        hash = hash.rotate_left(13);
        hash = hash.wrapping_mul(5).wrapping_add(0xE654_6B64);
    }

    // Tail: 0..=3 bytes, assembled little-endian by folding in reverse so the
    // shift amount is always the constant 8 (no shift-overflow path).
    let tail = blocks.remainder();
    if !tail.is_empty() {
        let mut k = 0u32;
        for &byte in tail.iter().rev() {
            k = (k << 8) | u32::from(byte);
        }
        k = k.wrapping_mul(C1);
        k = k.rotate_left(15);
        k = k.wrapping_mul(C2);
        hash ^= k;
    }

    // Final avalanche, including the message length (truncated to 32 bits,
    // as in the reference implementation).
    hash ^= data.len() as u32;
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85EB_CA6B);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xC2B2_AE35);
    hash ^= hash >> 16;
    hash
}

// ---------------------------------------------------------------------------
// xxHash32
// ---------------------------------------------------------------------------

/// xxHash32, seed 0: the fast member of the xxHash family.
///
/// Full 16-byte stripes are consumed by four independent lanes, the
/// remainder is folded in as 4-byte words and single bytes, and the final
/// avalanche mixes the result together with the message length.
fn xxhash32(data: &[u8]) -> u32 {
    const PRIME1: u32 = 0x9E37_79B1;
    const PRIME2: u32 = 0x85EB_CA77;
    const PRIME3: u32 = 0xC2B2_AE3D;
    const PRIME4: u32 = 0x27D4_EB2F;
    const PRIME5: u32 = 0x1656_67B1;

    /// One lane update: `acc = (acc + lane * PRIME2).rotate_left(13) * PRIME1`.
    fn round(acc: u32, lane: u32) -> u32 {
        acc.wrapping_add(lane.wrapping_mul(0x85EB_CA77))
            .rotate_left(13)
            .wrapping_mul(0x9E37_79B1)
    }

    let mut hash: u32;
    let rest: &[u8];
    if data.len() >= 16 {
        let mut v1 = PRIME1.wrapping_add(PRIME2);
        let mut v2 = PRIME2;
        let mut v3 = 0u32;
        let mut v4 = 0u32.wrapping_sub(PRIME1);
        let mut stripes = data.chunks_exact(16);
        for stripe in &mut stripes {
            let bytes = match <[u8; 16]>::try_from(stripe) {
                Ok(bytes) => bytes,
                Err(_) => continue, // unreachable
            };
            v1 = round(
                v1,
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            );
            v2 = round(
                v2,
                u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            );
            v3 = round(
                v3,
                u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            );
            v4 = round(
                v4,
                u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
            );
        }
        hash = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        rest = stripes.remainder();
    } else {
        hash = PRIME5;
        rest = data;
    }
    hash = hash.wrapping_add(data.len() as u32);

    let mut words = rest.chunks_exact(4);
    for word in &mut words {
        let bytes = match <[u8; 4]>::try_from(word) {
            Ok(bytes) => bytes,
            Err(_) => continue, // unreachable
        };
        hash = hash.wrapping_add(u32::from_le_bytes(bytes).wrapping_mul(PRIME3));
        hash = hash.rotate_left(17).wrapping_mul(PRIME4);
    }
    for &byte in words.remainder() {
        hash = hash.wrapping_add(u32::from(byte).wrapping_mul(PRIME5));
        hash = hash.rotate_left(11).wrapping_mul(PRIME1);
    }

    // Final avalanche.
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(PRIME2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(PRIME3);
    hash ^= hash >> 16;
    hash
}

// ---------------------------------------------------------------------------
// CRC-16 / CRC-8
// ---------------------------------------------------------------------------

/// CRC-16/CCITT-FALSE table (polynomial 0x1021, non-reflected).
static CRC16_TABLE: [u16; 256] = {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc >> 15).wrapping_neg();
            crc = (crc << 1) ^ (0x1021 & mask);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-16/CCITT-FALSE: polynomial 0x1021, init 0xFFFF, no reflection,
/// no final XOR.
fn crc16_ccitt(data: &[u8]) -> u32 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        let index = ((crc >> 8) as u8 ^ byte) as usize;
        crc = (crc << 8) ^ CRC16_TABLE[index];
    }
    u32::from(crc)
}

/// CRC-8 table (polynomial 0x07).
static CRC8_TABLE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u8;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc >> 7).wrapping_neg();
            crc = (crc << 1) ^ (0x07 & mask);
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-8 (polynomial 0x07, init 0x00, no reflection, no final XOR;
/// the CRC-8/SMBUS parameters).
fn crc8(data: &[u8]) -> u32 {
    let mut crc: u8 = 0;
    for &byte in data {
        crc = CRC8_TABLE[(crc ^ byte) as usize];
    }
    u32::from(crc)
}

// ---------------------------------------------------------------------------
// XOR checksum
// ---------------------------------------------------------------------------

/// XOR of all bytes (0 for the empty string). Eight bytes are folded at a
/// time through a u64 accumulator, then its bytes are XORed together.
fn checksum_xor(data: &[u8]) -> u32 {
    let mut acc: u64 = 0;
    let mut chunks = data.chunks_exact(8);
    for chunk in &mut chunks {
        let bytes = match <[u8; 8]>::try_from(chunk) {
            Ok(bytes) => bytes,
            Err(_) => continue, // unreachable
        };
        acc ^= u64::from_le_bytes(bytes);
    }
    for &byte in chunks.remainder() {
        acc ^= u64::from(byte);
    }
    let mut folded = acc;
    folded ^= folded >> 32;
    folded ^= folded >> 16;
    folded ^= folded >> 8;
    (folded & 0xFF) as u32
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::{register, xxhash32};

    /// In-memory database with the hash_extra functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single-value SELECT statement.
    fn scalar(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn crc32_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT crc32('')")?, 0);
        assert_eq!(scalar(&db, "SELECT crc32('123456789')")?, 3_421_780_262);
        assert_eq!(scalar(&db, "SELECT crc32('hello')")?, 907_060_870);
        Ok(())
    }

    #[test]
    fn adler32_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT adler32('')")?, 1);
        assert_eq!(scalar(&db, "SELECT adler32('Wikipedia')")?, 300_286_872);
        assert_eq!(scalar(&db, "SELECT adler32('hello')")?, 103_547_413);
        Ok(())
    }

    #[test]
    fn fnv1a_32_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT fnv1a_32('')")?, 2_166_136_261);
        assert_eq!(scalar(&db, "SELECT fnv1a_32('a')")?, 3_826_002_220);
        assert_eq!(scalar(&db, "SELECT fnv1a_32('hello')")?, 1_335_831_723);
        Ok(())
    }

    #[test]
    fn fnv1a_64_keeps_all_64_bits() -> rusqlite::Result<()> {
        let db = setup()?;
        let empty = scalar(&db, "SELECT fnv1a_64('')")?;
        assert_eq!(empty as u64, 0xCBF2_9CE4_8422_2325);
        let a = scalar(&db, "SELECT fnv1a_64('a')")?;
        assert_eq!(a as u64, 12_638_187_200_555_641_996);
        let hello = scalar(&db, "SELECT fnv1a_64('hello')")?;
        assert_eq!(hello as u64, 11_831_194_018_420_276_491);
        Ok(())
    }

    #[test]
    fn djb2_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT djb2('')")?, 5381);
        assert_eq!(scalar(&db, "SELECT djb2('abc')")?, 193_485_963);
        assert_eq!(scalar(&db, "SELECT djb2('hello')")?, 261_238_937);
        Ok(())
    }

    #[test]
    fn sdbm_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT sdbm('')")?, 0);
        assert_eq!(scalar(&db, "SELECT sdbm('abc')")?, 807_794_786);
        assert_eq!(scalar(&db, "SELECT sdbm('hello')")?, 684_824_882);
        Ok(())
    }

    #[test]
    fn checksum_xor_xors_every_byte() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT checksum_xor('')")?, 0);
        assert_eq!(scalar(&db, "SELECT checksum_xor('abc')")?, 96);
        assert_eq!(scalar(&db, "SELECT checksum_xor('hello')")?, 98);
        Ok(())
    }

    #[test]
    fn murmur3_32_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT murmur3_32('')")?, 0);
        assert_eq!(scalar(&db, "SELECT murmur3_32('hello')")?, 613_153_351);
        assert_eq!(
            scalar(
                &db,
                "SELECT murmur3_32('The quick brown fox jumps over the lazy dog')"
            )?,
            776_992_547
        );
        Ok(())
    }

    #[test]
    fn xxhash32_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT xxhash32('')")?, 0x02CC_5D05);
        assert_eq!(scalar(&db, "SELECT xxhash32('abc')")?, 0x32D1_53FF);
        assert_eq!(
            scalar(&db, "SELECT xxhash32('message digest')")?,
            0x7C94_8494
        );
        // Prefixes of pi (Wuffs test vectors): lengths 15..=17 cross the
        // 16-byte stripe boundary, 63..=64 cover several stripes.
        const DIGITS: &str = "3.1415926535897932384626433832795028841971693993751058209749445923078164062862089986280348253421170";
        let cases: [(usize, u32); 9] = [
            (0, 0x02CC_5D05),
            (15, 0x27DA_F5DF),
            (16, 0xA724_DADF),
            (17, 0x82C2_43CD),
            (31, 0x6C44_06C8),
            (32, 0x2603_82A6),
            (63, 0x512A_214F),
            (64, 0xDA5B_F238),
            (99, 0x7E7B_D839),
        ];
        for (len, want) in cases {
            assert_eq!(xxhash32(&DIGITS.as_bytes()[..len]), want, "length {len}");
        }
        Ok(())
    }

    #[test]
    fn crc16_ccitt_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        // The CRC-16/CCITT-FALSE check value for "123456789" is 0x29B1.
        assert_eq!(scalar(&db, "SELECT crc16_ccitt('')")?, 65_535);
        assert_eq!(scalar(&db, "SELECT crc16_ccitt('123456789')")?, 0x29B1);
        assert_eq!(scalar(&db, "SELECT crc16_ccitt('hello')")?, 53_870);
        Ok(())
    }

    #[test]
    fn crc8_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        // The CRC-8/SMBUS check value for "123456789" is 0xF4.
        assert_eq!(scalar(&db, "SELECT crc8('')")?, 0);
        assert_eq!(scalar(&db, "SELECT crc8('123456789')")?, 0xF4);
        assert_eq!(scalar(&db, "SELECT crc8('hello')")?, 146);
        Ok(())
    }

    #[test]
    fn fnv1_32_differs_from_fnv1a_32() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT fnv1_32('')")?, 2_166_136_261);
        assert_eq!(scalar(&db, "SELECT fnv1_32('a')")?, 84_696_446);
        assert_eq!(scalar(&db, "SELECT fnv1_32('hello')")?, 3_069_866_343);
        // FNV-1 and FNV-1a must not collapse into the same function.
        assert_eq!(
            scalar(&db, "SELECT fnv1_32('hello') = fnv1a_32('hello')")?,
            0
        );
        Ok(())
    }

    #[test]
    fn djb2_xor_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT djb2_xor('')")?, 5381);
        assert_eq!(scalar(&db, "SELECT djb2_xor('abc')")?, 193_409_669);
        assert_eq!(scalar(&db, "SELECT djb2_xor('hello')")?, 178_056_679);
        Ok(())
    }

    #[test]
    fn multi_byte_text_is_hashed_as_utf8_bytes() -> rusqlite::Result<()> {
        let db = setup()?;
        // U+3042 (HIRAGANA LETTER A) is encoded as the three UTF-8 bytes E3 81 82.
        // Byte-wise XOR: E3 ^ 81 ^ 82 = 224 (a char-level XOR would differ).
        assert_eq!(scalar(&db, "SELECT checksum_xor('あ')")?, 224);
        // CRC-32 of those bytes (reference: zlib.crc32(b'\xE3\x81\x82')).
        assert_eq!(scalar(&db, "SELECT crc32('あ')")?, 1_976_302_829);
        Ok(())
    }

    #[test]
    fn blob_and_integer_inputs_are_accepted_as_bytes() -> rusqlite::Result<()> {
        let db = setup()?;
        // TEXT and BLOB carrying the same bytes hash identically.
        let from_text: i64 = db.query_row("SELECT crc32(?1)", ["hello"], |row| row.get(0))?;
        let from_blob: i64 = db.query_row("SELECT crc32(?1)", [&b"hello"[..]], |row| row.get(0))?;
        assert_eq!(from_text, from_blob);
        // INTEGER is hashed as its decimal ASCII rendering.
        let from_int: i64 = db.query_row("SELECT fnv1a_32(?1)", [12_345i64], |row| row.get(0))?;
        let from_digits: i64 = db.query_row("SELECT fnv1a_32(?1)", ["12345"], |row| row.get(0))?;
        assert_eq!(from_int, from_digits);
        // i64::MIN needs the full 20-byte decimal buffer.
        let min_int: i64 = db.query_row("SELECT fnv1a_32(?1)", [i64::MIN], |row| row.get(0))?;
        let min_text: i64 =
            db.query_row("SELECT fnv1a_32(?1)", ["-9223372036854775808"], |row| {
                row.get(0)
            })?;
        assert_eq!(min_int, min_text);
        Ok(())
    }

    #[test]
    fn long_input_matches_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        // 12352 bytes: crosses the 8-byte CRC-32 loop and the 5552-byte
        // Adler-32 chunk boundary. References from Python zlib.
        let ascii = "0123456789abcdef".repeat(772);
        let crc: i64 = db.query_row("SELECT crc32(?1)", [ascii.as_str()], |row| row.get(0))?;
        assert_eq!(crc, 2_333_316_906);
        let adler: i64 = db.query_row("SELECT adler32(?1)", [ascii.as_str()], |row| row.get(0))?;
        assert_eq!(adler, 1_656_305_740);

        // 10500 UTF-8 bytes of multi-byte text.
        let japanese = "あいうえお漢字".repeat(500);
        let crc: i64 = db.query_row("SELECT crc32(?1)", [japanese.as_str()], |row| row.get(0))?;
        assert_eq!(crc, 1_350_154_236);
        let adler: i64 =
            db.query_row("SELECT adler32(?1)", [japanese.as_str()], |row| row.get(0))?;
        assert_eq!(adler, 331_175_842);
        Ok(())
    }

    #[test]
    fn null_input_is_rejected() -> rusqlite::Result<()> {
        let db = setup()?;
        let result = db.query_row("SELECT crc32(NULL)", [], |row| row.get::<_, i64>(0));
        assert!(result.is_err());
        let result = db.query_row("SELECT xxhash32(NULL)", [], |row| row.get::<_, i64>(0));
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn real_input_is_rejected() -> rusqlite::Result<()> {
        let db = setup()?;
        let result = db.query_row("SELECT crc32(1.5)", [], |row| row.get::<_, i64>(0));
        assert!(result.is_err());
        Ok(())
    }
}
