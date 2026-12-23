//! Additional cryptographic hashes: MD5, SHA-1, SHA3-256, Keccak-256,
//! SHA-384, BLAKE2b-256 and HMAC-SHA1.
//!
//! Every function accepts TEXT or BLOB input (NULL raises an SQL error) and
//! returns lowercase hex TEXT of fixed width. SHA-384 is delegated to the
//! `sha2` crate (already a dependency); the other algorithms are implemented
//! from scratch here with `wrapping_add` / `rotate_left` / `rotate_right` only,
//! so no input can panic or overflow.
//!
//! Inputs are hashed in place, 64-byte block by 64-byte block, and only the
//! trailing one or two blocks are padded in a stack buffer, so hashing never
//! allocates a copy of the message. The compression rounds are fully unrolled
//! with constant message-schedule indices. Keccak-f[1600] is shared by
//! `sha3_256` (SHA-3 padding, domain byte `0x06`) and `keccak256` (the original
//! Keccak padding used by Ethereum, `0x01`) and works on the 5x5 lane state
//! unrolled into local variables.

use crate::util::{err, flags};
use rusqlite::functions::Context;
use rusqlite::types::ValueRef;
use sha2::{Digest, Sha384};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("md5", 1, flags(), |ctx| Ok(hex::encode(md5(arg(ctx, 0)?))))?;
    db.create_scalar_function("sha1", 1, flags(), |ctx| {
        Ok(hex::encode(sha1(arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("sha3_256", 1, flags(), |ctx| {
        Ok(hex::encode(keccak_256(arg(ctx, 0)?, 0x06)))
    })?;
    db.create_scalar_function("keccak256", 1, flags(), |ctx| {
        Ok(hex::encode(keccak_256(arg(ctx, 0)?, 0x01)))
    })?;
    db.create_scalar_function("sha384", 1, flags(), |ctx| {
        Ok(hex::encode(Sha384::digest(arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("blake2b_256", 1, flags(), |ctx| {
        Ok(hex::encode(blake2b_256(arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("hmac_sha1", 2, flags(), |ctx| {
        Ok(hex::encode(hmac_sha1(arg(ctx, 0)?, arg(ctx, 1)?)))
    })?;
    Ok(())
}

/// TEXT or BLOB argument, required. NULL (and any other storage class)
/// raises an SQL error, matching the shared [`crate::util::s`] convention.
/// Returning a borrowed slice avoids copying the value into a `String`.
fn arg<'a>(ctx: &'a Context<'_>, i: usize) -> rusqlite::Result<&'a [u8]> {
    match ctx.get_raw(i) {
        ValueRef::Text(text) => Ok(text),
        ValueRef::Blob(blob) => Ok(blob),
        _ => Err(err("expected a text or blob argument")),
    }
}

// --- pure hash core begin ---

// ---------------------------------------------------------------------------
// Merkle-Damgard padding (MD5 / SHA-1)
// ---------------------------------------------------------------------------

/// Feeds `data` to `compress` block by block and appends the Merkle-Damgard
/// padding (`0x80`, zeros, 64-bit bit length) to the final one or two blocks.
/// MD5 stores the length little-endian, SHA-1 big-endian. The message itself
/// is never copied: only the padded tail lives in a 128-byte stack buffer.
fn md_blocks<F: FnMut(&[u8; 64])>(data: &[u8], little_endian_length: bool, mut compress: F) {
    let mut chunks = data.chunks_exact(64);
    for block in &mut chunks {
        if let Ok(block) = <&[u8; 64]>::try_from(block) {
            compress(block);
        }
    }
    let remainder = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    // 0x80 plus the 8-byte length fits in one block only below 56 bytes.
    let tail_len = if remainder.len() < 56 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let length_bytes = if little_endian_length {
        bit_len.to_le_bytes()
    } else {
        bit_len.to_be_bytes()
    };
    tail[tail_len - 8..tail_len].copy_from_slice(&length_bytes);
    for block in tail[..tail_len].chunks_exact(64) {
        if let Ok(block) = <&[u8; 64]>::try_from(block) {
            compress(block);
        }
    }
}

// ---------------------------------------------------------------------------
// MD5 (RFC 1321)
// ---------------------------------------------------------------------------

/// Additive per-step constants `K[i] = floor(2^32 * abs(sin(i + 1)))`.
const MD5_K: [u32; 64] = [
    0xd76a_a478,
    0xe8c7_b756,
    0x2420_70db,
    0xc1bd_ceee,
    0xf57c_0faf,
    0x4787_c62a,
    0xa830_4613,
    0xfd46_9501,
    0x6980_98d8,
    0x8b44_f7af,
    0xffff_5bb1,
    0x895c_d7be,
    0x6b90_1122,
    0xfd98_7193,
    0xa679_438e,
    0x49b4_0821,
    0xf61e_2562,
    0xc040_b340,
    0x265e_5a51,
    0xe9b6_c7aa,
    0xd62f_105d,
    0x0244_1453,
    0xd8a1_e681,
    0xe7d3_fbc8,
    0x21e1_cde6,
    0xc337_07d6,
    0xf4d5_0d87,
    0x455a_14ed,
    0xa9e3_e905,
    0xfcef_a3f8,
    0x676f_02d9,
    0x8d2a_4c8a,
    0xfffa_3942,
    0x8771_f681,
    0x6d9d_6122,
    0xfde5_380c,
    0xa4be_ea44,
    0x4bde_cfa9,
    0xf6bb_4b60,
    0xbebf_bc70,
    0x289b_7ec6,
    0xeaa1_27fa,
    0xd4ef_3085,
    0x0488_1d05,
    0xd9d4_d039,
    0xe6db_99e5,
    0x1fa2_7cf8,
    0xc4ac_5665,
    0xf429_2244,
    0x432a_ff97,
    0xab94_23a7,
    0xfc93_a039,
    0x655b_59c3,
    0x8f0c_cc92,
    0xffef_f47d,
    0x8584_5dd1,
    0x6fa8_7e4f,
    0xfe2c_e6e0,
    0xa301_4314,
    0x4e08_11a1,
    0xf753_7e82,
    0xbd3a_f235,
    0x2ad7_d2bb,
    0xeb86_d391,
];

/// Message-word index used by each of the 64 MD5 steps (RFC 1321 round
/// order: the index permutation of rounds F, G, H and I).
const MD5_M_ORDER: [usize; 64] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 1, 6, 11, 0, 5, 10, 15, 4, 9, 14, 3, 8,
    13, 2, 7, 12, 5, 8, 11, 14, 1, 4, 7, 10, 13, 0, 3, 6, 9, 12, 15, 2, 0, 7, 14, 5, 12, 3, 10, 1,
    8, 15, 6, 13, 4, 11, 2, 9,
];

/// One MD5 block: the 64 steps are fully unrolled. The four classic macros
/// each update one register and rotate the roles by one, so every index is a
/// constant and no branch is evaluated per step.
fn md5_compress(h: &mut [u32; 4], block: &[u8; 64]) {
    let mut m = [0u32; 16];
    for (word, chunk) in m.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    // Each step is `a = b + rol(a + K[i] + m[order[i]] + f(b, c, d), s)`.
    // `a`, `K[i]` and the message word are ready long before `f` is, so they
    // are added first and `f` last: the serial `a` chain then sees only one
    // add after `f` (the textbook `a + f + m` order puts two there). Folding
    // the constant and message word directly into the step also removes the
    // 64-entry `mk` scratch array (64 stores + 64 reloads per block).
    let mut a = h[0];
    let mut b = h[1];
    let mut c = h[2];
    let mut d = h[3];

    macro_rules! ff {
        ($a:ident, $b:ident, $c:ident, $d:ident, $i:expr, $s:expr) => {{
            $a = $a
                .wrapping_add(MD5_K[$i])
                .wrapping_add(m[MD5_M_ORDER[$i]])
                .wrapping_add($d ^ ($b & ($c ^ $d)))
                .rotate_left($s)
                .wrapping_add($b);
        }};
    }
    macro_rules! gg {
        ($a:ident, $b:ident, $c:ident, $d:ident, $i:expr, $s:expr) => {{
            $a = $a
                .wrapping_add(MD5_K[$i])
                .wrapping_add(m[MD5_M_ORDER[$i]])
                .wrapping_add($c ^ ($d & ($b ^ $c)))
                .rotate_left($s)
                .wrapping_add($b);
        }};
    }
    macro_rules! hh {
        ($a:ident, $b:ident, $c:ident, $d:ident, $i:expr, $s:expr) => {{
            $a = $a
                .wrapping_add(MD5_K[$i])
                .wrapping_add(m[MD5_M_ORDER[$i]])
                .wrapping_add($b ^ $c ^ $d)
                .rotate_left($s)
                .wrapping_add($b);
        }};
    }
    macro_rules! ii {
        ($a:ident, $b:ident, $c:ident, $d:ident, $i:expr, $s:expr) => {{
            $a = $a
                .wrapping_add(MD5_K[$i])
                .wrapping_add(m[MD5_M_ORDER[$i]])
                .wrapping_add($c ^ ($b | !$d))
                .rotate_left($s)
                .wrapping_add($b);
        }};
    }

    ff!(a, b, c, d, 0, 7);
    ff!(d, a, b, c, 1, 12);
    ff!(c, d, a, b, 2, 17);
    ff!(b, c, d, a, 3, 22);
    ff!(a, b, c, d, 4, 7);
    ff!(d, a, b, c, 5, 12);
    ff!(c, d, a, b, 6, 17);
    ff!(b, c, d, a, 7, 22);
    ff!(a, b, c, d, 8, 7);
    ff!(d, a, b, c, 9, 12);
    ff!(c, d, a, b, 10, 17);
    ff!(b, c, d, a, 11, 22);
    ff!(a, b, c, d, 12, 7);
    ff!(d, a, b, c, 13, 12);
    ff!(c, d, a, b, 14, 17);
    ff!(b, c, d, a, 15, 22);
    gg!(a, b, c, d, 16, 5);
    gg!(d, a, b, c, 17, 9);
    gg!(c, d, a, b, 18, 14);
    gg!(b, c, d, a, 19, 20);
    gg!(a, b, c, d, 20, 5);
    gg!(d, a, b, c, 21, 9);
    gg!(c, d, a, b, 22, 14);
    gg!(b, c, d, a, 23, 20);
    gg!(a, b, c, d, 24, 5);
    gg!(d, a, b, c, 25, 9);
    gg!(c, d, a, b, 26, 14);
    gg!(b, c, d, a, 27, 20);
    gg!(a, b, c, d, 28, 5);
    gg!(d, a, b, c, 29, 9);
    gg!(c, d, a, b, 30, 14);
    gg!(b, c, d, a, 31, 20);
    hh!(a, b, c, d, 32, 4);
    hh!(d, a, b, c, 33, 11);
    hh!(c, d, a, b, 34, 16);
    hh!(b, c, d, a, 35, 23);
    hh!(a, b, c, d, 36, 4);
    hh!(d, a, b, c, 37, 11);
    hh!(c, d, a, b, 38, 16);
    hh!(b, c, d, a, 39, 23);
    hh!(a, b, c, d, 40, 4);
    hh!(d, a, b, c, 41, 11);
    hh!(c, d, a, b, 42, 16);
    hh!(b, c, d, a, 43, 23);
    hh!(a, b, c, d, 44, 4);
    hh!(d, a, b, c, 45, 11);
    hh!(c, d, a, b, 46, 16);
    hh!(b, c, d, a, 47, 23);
    ii!(a, b, c, d, 48, 6);
    ii!(d, a, b, c, 49, 10);
    ii!(c, d, a, b, 50, 15);
    ii!(b, c, d, a, 51, 21);
    ii!(a, b, c, d, 52, 6);
    ii!(d, a, b, c, 53, 10);
    ii!(c, d, a, b, 54, 15);
    ii!(b, c, d, a, 55, 21);
    ii!(a, b, c, d, 56, 6);
    ii!(d, a, b, c, 57, 10);
    ii!(c, d, a, b, 58, 15);
    ii!(b, c, d, a, 59, 21);
    ii!(a, b, c, d, 60, 6);
    ii!(d, a, b, c, 61, 10);
    ii!(c, d, a, b, 62, 15);
    ii!(b, c, d, a, 63, 21);

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
}

/// MD5 digest of `data` (16 bytes, RFC 1321).
pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    let mut h: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    md_blocks(data, true, |block| md5_compress(&mut h, block));
    let mut out = [0u8; 16];
    for (chunk, word) in out.chunks_exact_mut(4).zip(h.iter()) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// SHA-1 (FIPS 180)
// ---------------------------------------------------------------------------

/// Streaming SHA-1 state. HMAC feeds the ipad block, the message and the
/// opad block straight in, so no concatenated copy is ever allocated.
struct Sha1 {
    h: [u32; 5],
    len: u64,
    buf: [u8; 64],
    fill: usize,
}

impl Sha1 {
    fn new() -> Self {
        Sha1 {
            h: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            len: 0,
            buf: [0u8; 64],
            fill: 0,
        }
    }

    fn update(&mut self, data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        let mut data = data;
        if self.fill > 0 {
            let take = (64 - self.fill).min(data.len());
            self.buf[self.fill..self.fill + take].copy_from_slice(&data[..take]);
            self.fill += take;
            data = &data[take..];
            if self.fill < 64 {
                return;
            }
            sha1_compress(&mut self.h, &self.buf);
            self.fill = 0;
        }
        let mut chunks = data.chunks_exact(64);
        for block in &mut chunks {
            if let Ok(block) = <&[u8; 64]>::try_from(block) {
                sha1_compress(&mut self.h, block);
            }
        }
        let remainder = chunks.remainder();
        self.buf[..remainder.len()].copy_from_slice(remainder);
        self.fill = remainder.len();
    }

    fn finalize(mut self) -> [u8; 20] {
        let bit_len = self.len.wrapping_mul(8);
        self.buf[self.fill] = 0x80;
        if self.fill >= 56 {
            for byte in &mut self.buf[self.fill + 1..] {
                *byte = 0;
            }
            sha1_compress(&mut self.h, &self.buf);
            self.buf = [0u8; 64];
        } else {
            for byte in &mut self.buf[self.fill + 1..56] {
                *byte = 0;
            }
        }
        self.buf[56..].copy_from_slice(&bit_len.to_be_bytes());
        sha1_compress(&mut self.h, &self.buf);
        let mut out = [0u8; 20];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.h.iter()) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// SHA-1 digest of `data` (20 bytes).
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(data);
    hasher.finalize()
}

/// One SHA-1 block: 80 unrolled rounds. The message schedule is computed one
/// round (16 words) ahead, so its xor/rotate latency overlaps the current
/// round instead of stalling it.
fn sha1_compress(h: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 16];
    for (word, chunk) in w.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let mut a = h[0];
    let mut b = h[1];
    let mut c = h[2];
    let mut d = h[3];
    let mut e = h[4];

    macro_rules! sha1_round {
        ($i:expr, $f:expr, $k:expr) => {{
            let word = w[$i & 15];
            // The rolling window already holds w[i]; prepare w[i+16] now so
            // the dependency chain of the schedule is hidden by this round.
            if $i < 64 {
                w[$i & 15] = (w[($i + 13) & 15] ^ w[($i + 8) & 15] ^ w[($i + 2) & 15] ^ w[$i & 15])
                    .rotate_left(1);
            }
            let temp = a
                .rotate_left(5)
                .wrapping_add($f)
                .wrapping_add(e)
                .wrapping_add($k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }};
    }

    sha1_round!(0, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(1, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(2, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(3, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(4, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(5, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(6, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(7, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(8, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(9, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(10, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(11, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(12, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(13, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(14, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(15, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(16, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(17, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(18, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(19, d ^ (b & (c ^ d)), 0x5a82_7999);
    sha1_round!(20, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(21, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(22, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(23, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(24, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(25, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(26, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(27, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(28, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(29, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(30, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(31, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(32, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(33, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(34, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(35, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(36, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(37, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(38, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(39, b ^ c ^ d, 0x6ed9_eba1);
    sha1_round!(40, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(41, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(42, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(43, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(44, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(45, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(46, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(47, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(48, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(49, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(50, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(51, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(52, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(53, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(54, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(55, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(56, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(57, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(58, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(59, (b & c) | (d & (b | c)), 0x8f1b_bcdc);
    sha1_round!(60, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(61, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(62, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(63, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(64, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(65, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(66, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(67, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(68, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(69, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(70, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(71, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(72, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(73, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(74, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(75, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(76, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(77, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(78, b ^ c ^ d, 0xca62_c1d6);
    sha1_round!(79, b ^ c ^ d, 0xca62_c1d6);

    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
}

// ---------------------------------------------------------------------------
// Keccak-f[1600], SHA3-256 and Keccak-256
// ---------------------------------------------------------------------------

/// SHA3-256 / Keccak-256 sponge rate in bytes (1088-bit rate).
const KECCAK_RATE: usize = 136;

/// Iota round constants for Keccak-f[1600].
const KECCAK_ROUND_CONSTANTS: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

/// The 24-round Keccak-f[1600] permutation. Each round is fully unrolled on
/// the 5x5 lane state: theta, the fused rho+pi and chi all use constant
/// indices, so the `% 5` arithmetic and the temporary `b` array disappear.
fn keccak_f1600(state: &mut [u64; 25]) {
    for &rc in KECCAK_ROUND_CONSTANTS.iter() {
        // Theta: column parities and their mixing into every lane.
        let c0 = state[0] ^ state[5] ^ state[10] ^ state[15] ^ state[20];
        let c1 = state[1] ^ state[6] ^ state[11] ^ state[16] ^ state[21];
        let c2 = state[2] ^ state[7] ^ state[12] ^ state[17] ^ state[22];
        let c3 = state[3] ^ state[8] ^ state[13] ^ state[18] ^ state[23];
        let c4 = state[4] ^ state[9] ^ state[14] ^ state[19] ^ state[24];
        let d0 = c4 ^ c1.rotate_left(1);
        let d1 = c0 ^ c2.rotate_left(1);
        let d2 = c1 ^ c3.rotate_left(1);
        let d3 = c2 ^ c4.rotate_left(1);
        let d4 = c3 ^ c0.rotate_left(1);

        // Rho (lane rotation) fused with pi (lane permutation).
        let b0 = state[0] ^ d0;
        let b1 = (state[6] ^ d1).rotate_left(44);
        let b2 = (state[12] ^ d2).rotate_left(43);
        let b3 = (state[18] ^ d3).rotate_left(21);
        let b4 = (state[24] ^ d4).rotate_left(14);
        let b5 = (state[3] ^ d3).rotate_left(28);
        let b6 = (state[9] ^ d4).rotate_left(20);
        let b7 = (state[10] ^ d0).rotate_left(3);
        let b8 = (state[16] ^ d1).rotate_left(45);
        let b9 = (state[22] ^ d2).rotate_left(61);
        let b10 = (state[1] ^ d1).rotate_left(1);
        let b11 = (state[7] ^ d2).rotate_left(6);
        let b12 = (state[13] ^ d3).rotate_left(25);
        let b13 = (state[19] ^ d4).rotate_left(8);
        let b14 = (state[20] ^ d0).rotate_left(18);
        let b15 = (state[4] ^ d4).rotate_left(27);
        let b16 = (state[5] ^ d0).rotate_left(36);
        let b17 = (state[11] ^ d1).rotate_left(10);
        let b18 = (state[17] ^ d2).rotate_left(15);
        let b19 = (state[23] ^ d3).rotate_left(56);
        let b20 = (state[2] ^ d2).rotate_left(62);
        let b21 = (state[8] ^ d3).rotate_left(55);
        let b22 = (state[14] ^ d4).rotate_left(39);
        let b23 = (state[15] ^ d0).rotate_left(41);
        let b24 = (state[21] ^ d1).rotate_left(2);

        // Chi (the only non-linear step) plus iota on lane 0.
        state[0] = b0 ^ (!b1 & b2) ^ rc;
        state[1] = b1 ^ (!b2 & b3);
        state[2] = b2 ^ (!b3 & b4);
        state[3] = b3 ^ (!b4 & b0);
        state[4] = b4 ^ (!b0 & b1);
        state[5] = b5 ^ (!b6 & b7);
        state[6] = b6 ^ (!b7 & b8);
        state[7] = b7 ^ (!b8 & b9);
        state[8] = b8 ^ (!b9 & b5);
        state[9] = b9 ^ (!b5 & b6);
        state[10] = b10 ^ (!b11 & b12);
        state[11] = b11 ^ (!b12 & b13);
        state[12] = b12 ^ (!b13 & b14);
        state[13] = b13 ^ (!b14 & b10);
        state[14] = b14 ^ (!b10 & b11);
        state[15] = b15 ^ (!b16 & b17);
        state[16] = b16 ^ (!b17 & b18);
        state[17] = b17 ^ (!b18 & b19);
        state[18] = b18 ^ (!b19 & b15);
        state[19] = b19 ^ (!b15 & b16);
        state[20] = b20 ^ (!b21 & b22);
        state[21] = b21 ^ (!b22 & b23);
        state[22] = b22 ^ (!b23 & b24);
        state[23] = b23 ^ (!b24 & b20);
        state[24] = b24 ^ (!b20 & b21);
    }
}

/// Absorbs one rate-sized block into the sponge state.
fn keccak_absorb(state: &mut [u64; 25], block: &[u8]) {
    for (lane, chunk) in state
        .iter_mut()
        .take(KECCAK_RATE / 8)
        .zip(block.chunks_exact(8))
    {
        *lane ^= u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
    }
}

/// Sponge construction with a 1088-bit rate (136 bytes) and a 256-bit
/// output. `domain` is the first padding byte: `0x06` for SHA-3, `0x01` for
/// the original Keccak used by Ethereum.
fn keccak_256(data: &[u8], domain: u8) -> [u8; 32] {
    let mut state = [0u64; 25];
    let mut chunks = data.chunks_exact(KECCAK_RATE);
    for block in &mut chunks {
        keccak_absorb(&mut state, block);
        keccak_f1600(&mut state);
    }
    // pad10*1 in a single stack block: domain byte, zeros, final 0x80 bit.
    let remainder = chunks.remainder();
    let mut tail = [0u8; KECCAK_RATE];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = domain;
    tail[KECCAK_RATE - 1] |= 0x80;
    keccak_absorb(&mut state, &tail);
    keccak_f1600(&mut state);
    let mut out = [0u8; 32];
    for (chunk, lane) in out.chunks_exact_mut(8).zip(state.iter()) {
        chunk.copy_from_slice(&lane.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// BLAKE2b-256 (RFC 7693)
// ---------------------------------------------------------------------------

/// BLAKE2b initialization vector (the SHA-512 initial values).
const BLAKE2B_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

/// Message schedule permutations (10 rows, reused for rounds 10 and 11).
const BLAKE2B_SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

/// The BLAKE2b mixing function `G` on four lanes of the working vector.
#[inline(always)]
fn blake2b_mix(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

/// The BLAKE2b compression function `F`. `t` is the number of message bytes
/// processed so far (including this block); `last` marks the final block.
fn blake2b_compress(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for (word, chunk) in m.iter_mut().zip(block.chunks_exact(8)) {
        *word = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
    }
    let mut v = [0u64; 16];
    v[..8].copy_from_slice(&h[..]);
    v[8..].copy_from_slice(&BLAKE2B_IV);
    v[12] ^= t as u64;
    v[13] ^= (t >> 64) as u64;
    if last {
        v[14] = !v[14];
    }
    for round in 0..12 {
        let sigma = &BLAKE2B_SIGMA[round % 10];
        blake2b_mix(&mut v, 0, 4, 8, 12, m[sigma[0]], m[sigma[1]]);
        blake2b_mix(&mut v, 1, 5, 9, 13, m[sigma[2]], m[sigma[3]]);
        blake2b_mix(&mut v, 2, 6, 10, 14, m[sigma[4]], m[sigma[5]]);
        blake2b_mix(&mut v, 3, 7, 11, 15, m[sigma[6]], m[sigma[7]]);
        blake2b_mix(&mut v, 0, 5, 10, 15, m[sigma[8]], m[sigma[9]]);
        blake2b_mix(&mut v, 1, 6, 11, 12, m[sigma[10]], m[sigma[11]]);
        blake2b_mix(&mut v, 2, 7, 8, 13, m[sigma[12]], m[sigma[13]]);
        blake2b_mix(&mut v, 3, 4, 9, 14, m[sigma[14]], m[sigma[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// BLAKE2b with a 32-byte digest, unkeyed (RFC 7693).
fn blake2b_256(data: &[u8]) -> [u8; 32] {
    let mut h = BLAKE2B_IV;
    // Parameter block: digest length 32, key length 0, fanout 1, depth 1.
    h[0] ^= 0x0101_0000 ^ 32;
    let mut counter: u128 = 0;
    let mut offset = 0usize;
    // Every block except the last (which may be a full block) is compressed
    // without the finalization flag.
    while offset + 128 < data.len() {
        counter = counter.wrapping_add(128);
        let mut block = [0u8; 128];
        block.copy_from_slice(&data[offset..offset + 128]);
        blake2b_compress(&mut h, &block, counter, false);
        offset += 128;
    }
    let remainder = &data[offset..];
    counter = counter.wrapping_add(remainder.len() as u128);
    let mut block = [0u8; 128];
    block[..remainder.len()].copy_from_slice(remainder);
    blake2b_compress(&mut h, &block, counter, true);
    let mut out = [0u8; 32];
    for (i, chunk) in out.chunks_exact_mut(8).enumerate() {
        chunk.copy_from_slice(&h[i].to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// HMAC-SHA1 (RFC 2104 / RFC 2202)
// ---------------------------------------------------------------------------

/// HMAC-SHA1 with the standard 64-byte SHA-1 block size. Any key length is
/// valid; keys longer than the block are hashed first. Both pads are
/// prepared once and fed to the streaming SHA-1 together with the message,
/// so the message is hashed in place with no intermediate allocation.
fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    const BLOCK_SIZE: usize = 64;
    let mut block_key = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let digest = sha1(key);
        block_key[..digest.len()].copy_from_slice(&digest);
    } else {
        block_key[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0u8; BLOCK_SIZE];
    let mut outer_pad = [0u8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        inner_pad[i] = block_key[i] ^ 0x36;
        outer_pad[i] = block_key[i] ^ 0x5c;
    }
    let mut inner = Sha1::new();
    inner.update(&inner_pad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha1::new();
    outer.update(&outer_pad);
    outer.update(&inner_digest);
    outer.finalize()
}

// --- pure hash core end ---

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    /// In-memory database with the crypto_more functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single-value SELECT statement as TEXT.
    fn text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn md5_matches_rfc1321() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT md5('')")?,
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            text(&db, "SELECT md5('abc')")?,
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            text(&db, "SELECT md5('message digest')")?,
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            text(
                &db,
                "SELECT md5('The quick brown fox jumps over the lazy dog')"
            )?,
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        Ok(())
    }

    #[test]
    fn sha1_matches_fips180() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT sha1('')")?,
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            text(&db, "SELECT sha1('abc')")?,
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            text(
                &db,
                "SELECT sha1('abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq')"
            )?,
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        Ok(())
    }

    #[test]
    fn sha3_256_matches_fips202() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT sha3_256('')")?,
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a"
        );
        assert_eq!(
            text(&db, "SELECT sha3_256('abc')")?,
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        Ok(())
    }

    #[test]
    fn keccak256_differs_from_sha3_256_by_padding() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT keccak256('')")?,
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
        assert_eq!(
            text(&db, "SELECT keccak256('abc')")?,
            "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"
        );
        // Same input, same permutation: only the domain byte differs.
        let same: i64 = db.query_row("SELECT sha3_256('abc') = keccak256('abc')", [], |row| {
            row.get(0)
        })?;
        assert_eq!(same, 0);
        Ok(())
    }

    #[test]
    fn sha384_matches_fips180() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT sha384('')")?,
            "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b"
        );
        assert_eq!(
            text(&db, "SELECT sha384('abc')")?,
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        Ok(())
    }

    #[test]
    fn blake2b_256_matches_reference() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT blake2b_256('')")?,
            "0e5751c026e543b2e8ab2eb06099daa1d1e5df47778f7787faab45cdf12fe3a8"
        );
        assert_eq!(
            text(&db, "SELECT blake2b_256('abc')")?,
            "bddd813c634239723171ef3fee98579b94964e3bb1cb3e427262c8c068d52319"
        );
        // A full 128-byte final block exercises the streaming path: it must
        // not collapse into the one-byte digest.
        let long: i64 = db.query_row(
            "SELECT blake2b_256(printf('%128c', 'x')) = blake2b_256('x')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(long, 0);
        Ok(())
    }

    #[test]
    fn hmac_sha1_matches_rfc2202() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                "SELECT hmac_sha1('Jefe', 'what do ya want for nothing?')"
            )?,
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // Keys longer than the 64-byte block are hashed first.
        let long_key = "a".repeat(80);
        assert_eq!(
            hmac_sha1(long_key.as_bytes(), b"message"),
            hmac_sha1(&sha1(long_key.as_bytes()), b"message")
        );
        Ok(())
    }

    #[test]
    fn long_inputs_match_reference() {
        let long = vec![b'a'; 1000];
        assert_eq!(
            hex::encode(sha1(&long)),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
        assert_eq!(hex::encode(md5(&long)), "cabe45dcc9ae5b66ba86600cca6b8ba8");
        assert_eq!(
            hex::encode(keccak_256(&long, 0x06)),
            "8f3934e6f7a15698fe0f396b95d8c4440929a8fa6eae140171c068b4549fbf81"
        );
        assert_eq!(
            hex::encode(blake2b_256(&long)),
            "e00b0ddbf1e2cdaf5c898e1a5e8826ea3a2c339bcf2a478da2e5fca9ff126672"
        );
        assert_eq!(
            hex::encode(hmac_sha1(b"key", b"msg")),
            "102900b72b7bf1031eec76b4804b66052376896b"
        );
        // Lengths around the 56-byte padding threshold and the block edge.
        let vectors: [(usize, &str, &str); 6] = [
            (
                55,
                "c1c8bbdc22796e28c0e15163d20899b65621d65a",
                "ef1772b6dff9a122358552954ad0df65",
            ),
            (
                56,
                "c2db330f6083854c99d4b5bfb6e8f29f201be699",
                "3b0c8ac703f828b04c6c197006d17218",
            ),
            (
                57,
                "f08f24908d682555111be7ff6f004e78283d989a",
                "652b906d60af96844ebd21b674f35e93",
            ),
            (
                63,
                "03f09f5b158a7a8cdad920bddc29b81c18a551f5",
                "b06521f39153d618550606be297466d5",
            ),
            (
                64,
                "0098ba824b5c16427bd7a1122a5a442a25ec644d",
                "014842d480b571495a4a0363793f7367",
            ),
            (
                65,
                "11655326c708d70319be2610e8a57d9a5b959d3b",
                "c743a45e0d2e6a95cb859adae0248435",
            ),
        ];
        for (len, sha1_hex, md5_hex) in vectors {
            let data = vec![b'a'; len];
            assert_eq!(hex::encode(sha1(&data)), sha1_hex, "sha1 of {len} bytes");
            assert_eq!(hex::encode(md5(&data)), md5_hex, "md5 of {len} bytes");
        }
    }

    #[test]
    fn blob_and_text_inputs_agree() -> rusqlite::Result<()> {
        let db = setup()?;
        for func in [
            "md5",
            "sha1",
            "sha3_256",
            "keccak256",
            "sha384",
            "blake2b_256",
        ] {
            for (blob, text_value) in [("x'616263'", "'abc'"), ("x''", "''")] {
                let same: i64 = db.query_row(
                    &format!("SELECT {func}({blob}) = {func}({text_value})"),
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(same, 1, "{func} differs for {blob} vs {text_value}");
            }
        }
        let same: i64 = db.query_row(
            "SELECT hmac_sha1(x'6b6579', x'6d7367') = hmac_sha1('key', 'msg')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(same, 1);
        Ok(())
    }

    #[test]
    fn null_input_is_rejected() -> rusqlite::Result<()> {
        let db = setup()?;
        assert!(db
            .query_row("SELECT md5(NULL)", [], |row| row.get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("SELECT hmac_sha1('key', NULL)", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }
}
