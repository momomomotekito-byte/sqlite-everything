//! Crypto, hashing, encoding, URL and HTML helpers.
//!
//! Conventions used by every function in this module:
//! - Hashing, encoding and decoding functions accept TEXT **or** BLOB input and
//!   read it through `Context::get_raw`, so the SQLite buffer is borrowed
//!   instead of copied.
//! - Hash and encoding functions return TEXT (lowercase hex / base64).
//! - Decoding functions return TEXT when the decoded bytes are valid UTF-8,
//!   BLOB otherwise, and NULL when the encoded input is malformed.
//! - `html_escape` is TEXT-only because it must validate UTF-8; `url_decode`
//!   returns raw bytes and therefore accepts BLOB as well.
//! - A NULL or an unsupported argument type raises an SQL error; no input can
//!   make these functions panic.

use std::borrow::Cow;

use crate::util::{err, flags, int};
use base64::engine::general_purpose::{
    STANDARD, STANDARD_PAD_INDIFFERENT, URL_SAFE_NO_PAD_INDIFFERENT,
};
#[cfg(target_arch = "x86_64")]
use base64::DecodeSliceError;
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{
    functions::Context,
    types::{Value, ValueRef},
    Connection, Result,
};
use sha2::block_api::{compress256, compress512};
use sha2::{Digest, Sha256, Sha512};

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

/// Upper bound for `pbkdf2_sha256`/`pbkdf2_sha512` iterations so a hostile
/// query cannot pin a CPU for minutes. 10M is far above typical OWASP
/// guidance (~600k).
const MAX_PBKDF2_ITERATIONS: i64 = 10_000_000;

/// RFC 5869 caps HKDF output at 255 blocks of HashLen bytes.
const MAX_HKDF_OUTPUT: i64 = 255 * 32;

pub fn register(db: &Connection) -> Result<()> {
    // ---- hashes: TEXT/BLOB -> lowercase hex TEXT ----
    db.create_scalar_function("sha256", 1, flags(), |ctx| {
        Ok(encode_hex(Sha256::digest(bytes_arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("sha512", 1, flags(), |ctx| {
        Ok(encode_hex(Sha512::digest(bytes_arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("blake3", 1, flags(), |ctx| {
        Ok(encode_hex(blake3::hash(bytes_arg(ctx, 0)?).as_bytes()))
    })?;
    db.create_scalar_function("hmac_sha256", 2, flags(), |ctx| {
        let key = bytes_arg(ctx, 0)?;
        let msg = bytes_arg(ctx, 1)?;
        Ok(encode_hex(hmac_sha256(key, msg)?))
    })?;
    db.create_scalar_function("hmac_sha512", 2, flags(), |ctx| {
        let key = bytes_arg(ctx, 0)?;
        let msg = bytes_arg(ctx, 1)?;
        Ok(encode_hex(hmac_sha512(key, msg)?))
    })?;

    // ---- hex / base64 ----
    db.create_scalar_function("hex_encode", 1, flags(), |ctx| {
        Ok(encode_hex(bytes_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("hex_decode", 1, flags(), |ctx| {
        Ok(match decode_hex(bytes_arg(ctx, 0)?) {
            Some(bytes) => bytes_to_value(bytes),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("base64_encode", 1, flags(), |ctx| {
        Ok(encode_base64(bytes_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("base64_decode", 1, flags(), |ctx| {
        Ok(match decode_base64(bytes_arg(ctx, 0)?) {
            Some(bytes) => bytes_to_value(bytes),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("base64url_encode", 1, flags(), |ctx| {
        Ok(encode_base64url(bytes_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("base64url_decode", 1, flags(), |ctx| {
        Ok(match decode_base64url(bytes_arg(ctx, 0)?) {
            Some(bytes) => bytes_to_value(bytes),
            None => Value::Null,
        })
    })?;

    // ---- URL / HTML ----
    db.create_scalar_function("url_encode", 1, flags(), |ctx| {
        Ok(url_encode_bytes(bytes_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("url_decode", 1, flags(), |ctx| {
        // Invalid UTF-8 is preserved as a BLOB instead of being replaced by U+FFFD.
        Ok(bytes_to_value(url_decode_bytes(bytes_arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("html_escape", 1, flags(), |ctx| {
        Ok(html_escape(text_arg(ctx, 0)?))
    })?;

    // ---- security helpers ----
    db.create_scalar_function("constant_time_eq", 2, flags(), |ctx| {
        let a = bytes_arg(ctx, 0)?;
        let b = bytes_arg(ctx, 1)?;
        Ok(if constant_time_eq(a, b) { 1i64 } else { 0i64 })
    })?;
    db.create_scalar_function("pbkdf2_sha256", 3, flags(), |ctx| {
        let password = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let iterations = int(ctx, 2)?;
        if !(1..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
            return Err(err(&format!(
                "pbkdf2_sha256: iterations must be between 1 and {MAX_PBKDF2_ITERATIONS}"
            )));
        }
        Ok(encode_hex(pbkdf2_sha256(
            password,
            salt,
            iterations as u32,
        )?))
    })?;
    db.create_scalar_function("pbkdf2_sha512", 3, flags(), |ctx| {
        let password = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let iterations = int(ctx, 2)?;
        if !(1..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
            return Err(err(&format!(
                "pbkdf2_sha512: iterations must be between 1 and {MAX_PBKDF2_ITERATIONS}"
            )));
        }
        Ok(encode_hex(pbkdf2_sha512(
            password,
            salt,
            iterations as u32,
        )?))
    })?;
    db.create_scalar_function("hkdf_sha256", 4, flags(), |ctx| {
        let ikm = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let info = bytes_arg(ctx, 2)?;
        let length = int(ctx, 3)?;
        if !(0..=MAX_HKDF_OUTPUT).contains(&length) {
            return Err(err(&format!(
                "hkdf_sha256: length must be between 0 and {MAX_HKDF_OUTPUT}"
            )));
        }
        Ok(encode_hex(hkdf_sha256(ikm, salt, info, length as usize)?))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers (zero-copy: borrow straight from the SQLite value)
// ---------------------------------------------------------------------------

fn type_name(v: ValueRef<'_>) -> &'static str {
    match v {
        ValueRef::Null => "null",
        ValueRef::Integer(_) => "integer",
        ValueRef::Real(_) => "real",
        ValueRef::Text(_) => "text",
        ValueRef::Blob(_) => "blob",
    }
}

#[inline]
fn arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<ValueRef<'a>> {
    if i >= ctx.len() {
        return Err(err("missing argument"));
    }
    Ok(ctx.get_raw(i))
}

/// TEXT or BLOB argument as raw bytes, borrowed from SQLite. Binary data
/// should be passed as BLOB, but TEXT is accepted byte-for-byte as well.
#[inline]
fn bytes_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<&'a [u8]> {
    match arg(ctx, i)? {
        ValueRef::Text(t) => Ok(t),
        ValueRef::Blob(b) => Ok(b),
        other => Err(err(&format!(
            "expected a text or blob argument, got {}",
            type_name(other)
        ))),
    }
}

/// TEXT argument, required and valid UTF-8.
#[inline]
fn text_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<&'a str> {
    match arg(ctx, i)? {
        ValueRef::Text(t) => std::str::from_utf8(t).map_err(|_| err("expected valid UTF-8 text")),
        other => Err(err(&format!(
            "expected a text argument, got {}",
            type_name(other)
        ))),
    }
}

/// Converts decoded bytes to SQLite: TEXT when valid UTF-8, BLOB otherwise.
/// (No clone: `FromUtf8Error::into_bytes` gives the original buffer back.)
fn bytes_to_value(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(t) => Value::Text(t),
        Err(e) => Value::Blob(e.into_bytes()),
    }
}

// ---------------------------------------------------------------------------
// hashing / KDF
// ---------------------------------------------------------------------------

/// HMAC-SHA256. Any key length (including empty) is valid per RFC 2104.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).map_err(|e| err(&e.to_string()))?;
    mac.update(msg);
    Ok(mac.finalize().into_bytes().into())
}

/// HMAC-SHA512. Any key length (including empty) is valid per RFC 2104.
fn hmac_sha512(key: &[u8], msg: &[u8]) -> Result<[u8; 64]> {
    let mut mac = HmacSha512::new_from_slice(key).map_err(|e| err(&e.to_string()))?;
    mac.update(msg);
    Ok(mac.finalize().into_bytes().into())
}

/// HKDF-SHA256 (RFC 5869): extract-then-expand. `salt` may be empty (HMAC
/// zero-pads the key, which is exactly RFC's "salt not provided" default).
fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], length: usize) -> Result<Vec<u8>> {
    let prk = hmac_sha256(salt, ikm)?;
    let mut okm = Vec::with_capacity(length);
    let mut block: [u8; 32] = [0; 32];
    let mut block_len = 0usize;
    let mut counter: u8 = 1;
    while okm.len() < length {
        let mut mac = HmacSha256::new_from_slice(&prk).map_err(|e| err(&e.to_string()))?;
        mac.update(&block[..block_len]);
        mac.update(info);
        mac.update(&[counter]);
        block = mac.finalize().into_bytes().into();
        block_len = block.len();
        let take = (length - okm.len()).min(block.len());
        okm.extend_from_slice(&block[..take]);
        // At most 255 blocks are produced, so this never wraps in practice.
        counter = counter.wrapping_add(1);
    }
    Ok(okm)
}

/// Initial hash value of SHA-256 (FIPS 180-4, §5.3.3). The raw compression
/// function takes the state explicitly, so the IV is spelled out here.
const SHA256_IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Initial hash value of SHA-512 (FIPS 180-4, §5.3.5).
const SHA512_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

// `scrypt` is intentionally not implemented: it is a memory-hard KDF built on
// Salsa20/8 + ROMix, not a PBKDF2 variant, and would pull in the `scrypt` /
// `salsa20` crates (plus their dependencies) just for this module. PBKDF2
// stays dependency-free on top of the already-present `sha2`.

/// PBKDF2-HMAC-SHA256, dkLen = 32 (one block, block index 1).
///
/// The HMAC key schedule is absorbed once into `inner`/`outer` midstate
/// values (the states after the ipad/opad blocks), so every iteration after
/// the first is exactly two raw compressions on a fixed 64-byte block: no
/// HMAC object is rebuilt, no key schedule is re-cloned and no intermediate
/// digest is copied through a hasher buffer.
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> Result<[u8; 32]> {
    if iterations == 0 {
        return Err(err("pbkdf2_sha256: iterations must be >= 1"));
    }
    // U1 = PRF(P, S || INT(1)): its input length depends on the salt, so the
    // first PRF goes through the ordinary HMAC API.
    let mut mac = HmacSha256::new_from_slice(password).map_err(|e| err(&e.to_string()))?;
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let u1: [u8; 32] = mac.finalize().into_bytes().into();
    // U and T stay in the native word domain; bytes are only produced where
    // `compress256` consumes a block.
    let mut u = [0u32; 8];
    for (word, chunk) in u.iter_mut().zip(u1.chunks_exact(4)) {
        *word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let mut t = u;

    if iterations > 1 {
        // K0: the key reduced to one 64-byte block (hashed when longer).
        let mut key = [0u8; 64];
        if password.len() > 64 {
            key[..32].copy_from_slice(&Sha256::digest(password));
        } else {
            key[..password.len()].copy_from_slice(password);
        }
        // Absorb ipad/opad once; every iteration then starts from these.
        let mut inner = SHA256_IV;
        let mut outer = SHA256_IV;
        let mut pad = [0u8; 64];
        for (p, k) in pad.iter_mut().zip(key.iter()) {
            *p = k ^ 0x36;
        }
        compress256(&mut inner, &[pad]);
        for (p, k) in pad.iter_mut().zip(key.iter()) {
            *p = k ^ 0x5c;
        }
        compress256(&mut outer, &[pad]);

        // Uj = PRF(P, Uj-1) is always a 32-byte message, so the padding tail
        // is constant: 0x80, zeros, then the bit length (64 + 32) * 8 = 768.
        let mut block = [0u8; 64];
        block[32] = 0x80;
        block[56..].copy_from_slice(&768u64.to_be_bytes());
        for _ in 1..iterations {
            for (chunk, word) in block[..32].chunks_exact_mut(4).zip(u.iter()) {
                chunk.copy_from_slice(&word.to_be_bytes());
            }
            let mut state = inner;
            compress256(&mut state, &[block]);
            for (chunk, word) in block[..32].chunks_exact_mut(4).zip(state.iter()) {
                chunk.copy_from_slice(&word.to_be_bytes());
            }
            let mut state = outer;
            compress256(&mut state, &[block]);
            u = state;
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= *b;
            }
        }
    }
    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(t.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    Ok(out)
}

/// PBKDF2-HMAC-SHA512, dkLen = 64 (one block, block index 1).
///
/// Same structure as [`pbkdf2_sha256`] with 128-byte blocks: the ipad/opad
/// midstates are absorbed once and each iteration is two `compress512` calls.
fn pbkdf2_sha512(password: &[u8], salt: &[u8], iterations: u32) -> Result<[u8; 64]> {
    if iterations == 0 {
        return Err(err("pbkdf2_sha512: iterations must be >= 1"));
    }
    // U1 = PRF(P, S || INT(1)) through the ordinary HMAC API (salt-dependent
    // input length).
    let mut mac = HmacSha512::new_from_slice(password).map_err(|e| err(&e.to_string()))?;
    mac.update(salt);
    mac.update(&1u32.to_be_bytes());
    let u1: [u8; 64] = mac.finalize().into_bytes().into();
    // Same word-domain scheme as `pbkdf2_sha256`.
    let mut u = [0u64; 8];
    for (word, chunk) in u.iter_mut().zip(u1.chunks_exact(8)) {
        *word = u64::from_be_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
    }
    let mut t = u;

    if iterations > 1 {
        // K0: the key reduced to one 128-byte block (hashed when longer).
        let mut key = [0u8; 128];
        if password.len() > 128 {
            key[..64].copy_from_slice(&Sha512::digest(password));
        } else {
            key[..password.len()].copy_from_slice(password);
        }
        // Absorb ipad/opad once; every iteration then starts from these.
        let mut inner = SHA512_IV;
        let mut outer = SHA512_IV;
        let mut pad = [0u8; 128];
        for (p, k) in pad.iter_mut().zip(key.iter()) {
            *p = k ^ 0x36;
        }
        compress512(&mut inner, &[pad]);
        for (p, k) in pad.iter_mut().zip(key.iter()) {
            *p = k ^ 0x5c;
        }
        compress512(&mut outer, &[pad]);

        // Uj = PRF(P, Uj-1) is always a 64-byte message, so the padding tail
        // is constant: 0x80, zeros, then the bit length (128 + 64) * 8 = 1536.
        let mut block = [0u8; 128];
        block[64] = 0x80;
        block[120..].copy_from_slice(&1536u64.to_be_bytes());
        for _ in 1..iterations {
            for (chunk, word) in block[..64].chunks_exact_mut(8).zip(u.iter()) {
                chunk.copy_from_slice(&word.to_be_bytes());
            }
            let mut state = inner;
            compress512(&mut state, &[block]);
            for (chunk, word) in block[..64].chunks_exact_mut(8).zip(state.iter()) {
                chunk.copy_from_slice(&word.to_be_bytes());
            }
            let mut state = outer;
            compress512(&mut state, &[block]);
            u = state;
            for (a, b) in t.iter_mut().zip(u.iter()) {
                *a ^= *b;
            }
        }
    }
    let mut out = [0u8; 64];
    for (chunk, word) in out.chunks_exact_mut(8).zip(t.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    Ok(out)
}

/// Best-effort constant-time comparison (the length itself is not hidden).
/// Short inputs (digests are 32 bytes) use a plain byte fold; longer inputs
/// fold whole machine words, which measured ~14% faster at 4 KiB. On x86_64
/// with AVX2 the bulk is folded 32 bytes at a time with the same
/// no-early-exit property.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if a.len() >= 64 && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime and the lengths
            // are equal (checked above), which is the kernel's only
            // precondition.
            return unsafe { x86::constant_time_eq(a, b) };
        }
    }
    if a.len() < 64 {
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        return diff == 0;
    }
    let mut diff = 0u64;
    let mut a_chunks = a.chunks_exact(8);
    let mut b_chunks = b.chunks_exact(8);
    for (x, y) in a_chunks.by_ref().zip(b_chunks.by_ref()) {
        // chunks_exact(8) always yields 8 bytes; the default is unreachable.
        let x = u64::from_ne_bytes(x.try_into().unwrap_or_default());
        let y = u64::from_ne_bytes(y.try_into().unwrap_or_default());
        diff |= x ^ y;
    }
    let mut rest = 0u8;
    for (x, y) in a_chunks.remainder().iter().zip(b_chunks.remainder()) {
        rest |= x ^ y;
    }
    diff == 0 && rest == 0
}

// ---------------------------------------------------------------------------
// encodings
// ---------------------------------------------------------------------------

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 256-entry table mapping one byte to its two lowercase hex characters, so
/// encoding is a table lookup per byte instead of two nibble computations.
const fn hex_pair_table() -> [[u8; 2]; 256] {
    let mut table = [[0u8; 2]; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = [HEX_DIGITS[i >> 4], HEX_DIGITS[i & 0x0f]];
        i += 1;
    }
    table
}

const HEX_PAIRS: [[u8; 2]; 256] = hex_pair_table();

fn encode_hex(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime just above.
            return unsafe { x86::encode_hex(bytes) };
        }
    }
    encode_hex_scalar(bytes)
}

/// Portable fallback: one table lookup per byte.
fn encode_hex_scalar(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.extend_from_slice(&HEX_PAIRS[b as usize]);
    }
    // Every table entry is ASCII, so this conversion cannot fail.
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Single pass: ASCII whitespace is skipped, odd length and non-hex bytes are
/// rejected, and the output buffer is allocated once up front.
fn decode_hex(input: &[u8]) -> Option<Vec<u8>> {
    #[cfg(target_arch = "x86_64")]
    {
        if input.len() >= 32 && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime just above.
            return unsafe { x86::decode_hex(input) };
        }
    }
    decode_hex_scalar(input)
}

fn decode_hex_scalar(input: &[u8]) -> Option<Vec<u8>> {
    decode_hex_rest(input, Vec::with_capacity(input.len() / 2 + 1))
}

/// Scalar decoder shared by the fallback and the SIMD tail. `out` may already
/// hold decoded bytes and `input` must start on a pair boundary (an even
/// number of input bytes were consumed before it).
fn decode_hex_rest(input: &[u8], mut out: Vec<u8>) -> Option<Vec<u8>> {
    let mut high: Option<u8> = None;
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = hex_val(b)?;
        match high {
            Some(h) => {
                out.push((h << 4) | v);
                high = None;
            }
            None => high = Some(v),
        }
    }
    if high.is_some() {
        return None;
    }
    Some(out)
}

/// Removes ASCII whitespace without allocating when there is none.
fn strip_ascii_ws(input: &[u8]) -> Cow<'_, [u8]> {
    if has_ascii_ws(input) {
        Cow::Owned(
            input
                .iter()
                .copied()
                .filter(|b| !b.is_ascii_whitespace())
                .collect(),
        )
    } else {
        Cow::Borrowed(input)
    }
}

/// Whether `input` contains ASCII whitespace. On x86_64 with AVX2 the scan is
/// vectorized (32 bytes per step); the vector base64 decode path runs it on
/// every input, so its cost matters for large inputs.
fn has_ascii_ws(input: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        if input.len() >= 32 && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime just above.
            return unsafe { x86::has_ascii_ws(input) };
        }
    }
    input.iter().any(|b| b.is_ascii_whitespace())
}

/// Minimum input length for the AVX2 base64 kernels. Below these the setup
/// cost of the vector loop (constant loads, one allocation) outweighs its
/// throughput advantage over the scalar `base64` engines; both crossovers
/// were measured with the rustc benchmark harness used during development.
#[cfg(target_arch = "x86_64")]
const BASE64_ENCODE_SIMD_MIN: usize = 48;
#[cfg(target_arch = "x86_64")]
const BASE64_DECODE_SIMD_MIN: usize = 64;

/// RFC 4648 alphabets used by the scalar tail writer.
#[cfg(target_arch = "x86_64")]
const B64_STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
#[cfg(target_arch = "x86_64")]
const B64_URL_SAFE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Appends the encoding of `tail` - the bytes the AVX2 loop did not consume,
/// fewer than 24 - to `out`, which already holds whole 24-byte groups and has
/// spare capacity for the rest. Padding is written only for the final group:
/// `=` / `==` for the standard alphabet, nothing for the URL-safe one, exactly
/// like the `STANDARD` and `URL_SAFE_NO_PAD` engines.
#[cfg(target_arch = "x86_64")]
fn push_base64_tail(out: &mut String, tail: &[u8], url_safe: bool) {
    let table = if url_safe { B64_URL_SAFE } else { B64_STANDARD };
    let mut groups = tail.chunks_exact(3);
    for g in &mut groups {
        let n = u32::from(g[0]) << 16 | u32::from(g[1]) << 8 | u32::from(g[2]);
        out.push(table[(n >> 18) as usize & 0x3f] as char);
        out.push(table[(n >> 12) as usize & 0x3f] as char);
        out.push(table[(n >> 6) as usize & 0x3f] as char);
        out.push(table[n as usize & 0x3f] as char);
    }
    match groups.remainder() {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(table[(n >> 18) as usize & 0x3f] as char);
            out.push(table[(n >> 12) as usize & 0x3f] as char);
            if !url_safe {
                out.push_str("==");
            }
        }
        [a, b] => {
            let n = u32::from(*a) << 16 | u32::from(*b) << 8;
            out.push(table[(n >> 18) as usize & 0x3f] as char);
            out.push(table[(n >> 12) as usize & 0x3f] as char);
            out.push(table[(n >> 6) as usize & 0x3f] as char);
            if !url_safe {
                out.push('=');
            }
        }
        _ => {}
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= BASE64_ENCODE_SIMD_MIN && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime just above.
            let (mut out, used) = unsafe { x86::base64_encode_prefix(bytes, false) };
            // One allocation total: the kernel sized `out` for the complete
            // encoding (n/3*4 + 4 >= 4*ceil(n/3)), so this never reallocates.
            push_base64_tail(&mut out, &bytes[used..], false);
            return out;
        }
    }
    STANDARD.encode(bytes)
}

/// One base64 alphabet byte -> 6-bit value, or 0xFF when invalid.
#[cfg(target_arch = "x86_64")]
const fn b64_decode_table(url_safe: bool) -> [u8; 256] {
    let alphabet = if url_safe { B64_URL_SAFE } else { B64_STANDARD };
    let mut table = [0xFFu8; 256];
    let mut i = 0;
    while i < 64 {
        table[alphabet[i] as usize] = i as u8;
        i += 1;
    }
    table
}

#[cfg(target_arch = "x86_64")]
const B64_STANDARD_DECODE: [u8; 256] = b64_decode_table(false);
#[cfg(target_arch = "x86_64")]
const B64_URL_SAFE_DECODE: [u8; 256] = b64_decode_table(true);

// Nibble LUTs for the AVX2 decoder (Mula's pshufb technique): a byte is
// invalid iff `lut_hi[hi] & lut_lo[lo]` is nonzero. Each high nibble that can
// hold alphabet bytes owns one bit; `lut_lo` carries the bits of the high
// nibbles that have no alphabet byte for that low nibble. Bit 7 marks high
// nibbles outside 2..=7, which every low entry also carries, so they always
// fail. Standard and URL-safe alphabets differ only in the low table (the
// special characters live at different low nibbles).
#[cfg(target_arch = "x86_64")]
const B64_LUT_HI: [i8; 16] = [
    0x80u8 as i8,
    0x80u8 as i8,
    1,
    2,
    4,
    8,
    16,
    32,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
    0x80u8 as i8,
];
#[cfg(target_arch = "x86_64")]
const B64_LUT_LO: [i8; 16] = [
    0x95u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x83u8 as i8,
    0xAAu8 as i8,
    0xABu8 as i8,
    0xABu8 as i8,
    0xABu8 as i8,
    0xAAu8 as i8,
];
#[cfg(target_arch = "x86_64")]
const B64_LUT_LO_URL: [i8; 16] = [
    0x95u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x81u8 as i8,
    0x83u8 as i8,
    0xABu8 as i8,
    0xABu8 as i8,
    0xAAu8 as i8,
    0xABu8 as i8,
    0xA3u8 as i8,
];

/// `value = base[hi] + lo` for every alphabet byte except the irregular
/// ones. [`B64_MASK_HI`] selects the high nibbles whose values must come from
/// [`B64_SPECIAL`] / [`B64_SPECIAL_URL`] instead (indexed by the low nibble):
/// high nibble 2 always, plus high nibble 5 for the URL-safe alphabet where
/// '_' sits at low nibble 15 next to 'P'..'Z'.
#[cfg(target_arch = "x86_64")]
const B64_VALUE_BASE: [i8; 16] = [0, 0, 51, 52, -1, 15, 25, 41, 0, 0, 0, 0, 0, 0, 0, 0];
#[cfg(target_arch = "x86_64")]
const B64_MASK_HI: [i8; 16] = [0, 0, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
#[cfg(target_arch = "x86_64")]
const B64_MASK_HI_URL: [i8; 16] = [0, 0, -1, 0, 0, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
#[cfg(target_arch = "x86_64")]
const B64_SPECIAL: [i8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 62, 0, 0, 0, 63];
#[cfg(target_arch = "x86_64")]
const B64_SPECIAL_URL: [i8; 16] = [15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 0, 0, 62, 0, 63];

/// Decodes complete 4-character quanta made only of alphabet characters,
/// appending them to `out`. Returns how many input bytes were consumed.
///
/// The caller hands the rest - which then starts on a quantum boundary - to
/// the `base64` crate: a complete quantum has no padding and no trailing
/// bits, so decoding it here is exactly equivalent, while the crate keeps
/// ownership of the subtle acceptance rules (padding position, trailing
/// bits, a lone final character).
#[cfg(target_arch = "x86_64")]
fn decode_base64_quads(input: &[u8], out: &mut Vec<u8>, url_safe: bool) -> usize {
    let table = if url_safe {
        &B64_URL_SAFE_DECODE
    } else {
        &B64_STANDARD_DECODE
    };
    let mut i = 0usize;
    while i + 4 <= input.len() {
        let a = table[input[i] as usize];
        let b = table[input[i + 1] as usize];
        let c = table[input[i + 2] as usize];
        let d = table[input[i + 3] as usize];
        // Invalid entries are 0xFF, so any byte of a bad quantum sets a bit
        // above the 6-bit range.
        if a | b | c | d > 63 {
            break;
        }
        let n = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    i
}

/// Decodes the final quantum - at most the rest of a 32-character block - with
/// the crate's exact rules (padding position, trailing bits), appending the
/// result to `out`. Uses slice output so this never allocates: the crate's
/// conservative estimate for fewer than 32 characters is at most 24 bytes.
#[cfg(target_arch = "x86_64")]
fn decode_base64_final(rest: &[u8], out: &mut Vec<u8>, url_safe: bool) -> Option<()> {
    if rest.is_empty() {
        return Some(());
    }
    let mut buf = [0u8; 24];
    let decoded = if url_safe {
        URL_SAFE_NO_PAD_INDIFFERENT.decode_slice(rest, &mut buf)
    } else {
        STANDARD_PAD_INDIFFERENT.decode_slice(rest, &mut buf)
    };
    match decoded {
        Ok(n) => {
            out.extend_from_slice(&buf[..n]);
            Some(())
        }
        // Cannot happen for a final quantum (< 32 characters, estimate
        // <= 24), but if it ever did, keep the crate's answer instead of
        // guessing.
        Err(DecodeSliceError::OutputSliceTooSmall) => {
            let bytes = if url_safe {
                URL_SAFE_NO_PAD_INDIFFERENT.decode(rest)
            } else {
                STANDARD_PAD_INDIFFERENT.decode(rest)
            }
            .ok()?;
            out.extend_from_slice(&bytes);
            Some(())
        }
        Err(DecodeSliceError::DecodeError(_)) => None,
    }
}

fn decode_base64(input: &[u8]) -> Option<Vec<u8>> {
    // Padding is optional on input (padded and unpadded forms both accepted).
    #[cfg(target_arch = "x86_64")]
    {
        if input.len() >= BASE64_DECODE_SIMD_MIN && x86::avx2() {
            let cleaned = strip_ascii_ws(input);
            if cleaned.len() >= BASE64_DECODE_SIMD_MIN {
                // SAFETY: AVX2 support was verified at runtime just above.
                let (mut out, used) = unsafe { x86::base64_decode_prefix(&cleaned, false) };
                // The vector loop only consumes complete groups of alphabet
                // characters; complete quanta in the tail are decoded here and
                // the crate decides the rest, so padding and trailing-bit rules
                // are exactly the crate's.
                let quads = decode_base64_quads(&cleaned[used..], &mut out, false);
                decode_base64_final(&cleaned[used + quads..], &mut out, false)?;
                return Some(out);
            }
            // Whitespace shrank the input below the vector threshold.
            return STANDARD_PAD_INDIFFERENT.decode(&*cleaned).ok();
        }
    }
    // Short input: the engine rejects ASCII whitespace, so a successful
    // direct decode is final; only a failure can be due to ignorable
    // whitespace, in which case the stripped retry is exact.
    match STANDARD_PAD_INDIFFERENT.decode(input) {
        Ok(bytes) => Some(bytes),
        Err(_) => STANDARD_PAD_INDIFFERENT
            .decode(&*strip_ascii_ws(input))
            .ok(),
    }
}

fn encode_base64url(bytes: &[u8]) -> String {
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= BASE64_ENCODE_SIMD_MIN && x86::avx2() {
            // SAFETY: AVX2 support was verified at runtime just above.
            let (mut out, used) = unsafe { x86::base64_encode_prefix(bytes, true) };
            push_base64_tail(&mut out, &bytes[used..], true);
            return out;
        }
    }
    URL_SAFE_NO_PAD_INDIFFERENT.encode(bytes)
}

fn decode_base64url(input: &[u8]) -> Option<Vec<u8>> {
    #[cfg(target_arch = "x86_64")]
    {
        if input.len() >= BASE64_DECODE_SIMD_MIN && x86::avx2() {
            let cleaned = strip_ascii_ws(input);
            if cleaned.len() >= BASE64_DECODE_SIMD_MIN {
                // SAFETY: AVX2 support was verified at runtime just above.
                let (mut out, used) = unsafe { x86::base64_decode_prefix(&cleaned, true) };
                let quads = decode_base64_quads(&cleaned[used..], &mut out, true);
                decode_base64_final(&cleaned[used + quads..], &mut out, true)?;
                return Some(out);
            }
            return URL_SAFE_NO_PAD_INDIFFERENT.decode(&*cleaned).ok();
        }
    }
    // Same try-first strategy as `decode_base64`: the engine never accepts
    // whitespace, so only a failed direct decode needs the stripped retry.
    match URL_SAFE_NO_PAD_INDIFFERENT.decode(input) {
        Ok(bytes) => Some(bytes),
        Err(_) => URL_SAFE_NO_PAD_INDIFFERENT
            .decode(&*strip_ascii_ws(input))
            .ok(),
    }
}

/// RFC 3986: unreserved characters (`A-Z a-z 0-9 - . _ ~`) pass through and
/// every other byte becomes `%XX` (uppercase). Space is `%20`, never `+`.
const fn url_encode_table() -> [bool; 256] {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 256 {
        let b = i as u8;
        let unreserved = matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~'
        );
        table[i] = !unreserved;
        i += 1;
    }
    table
}

const URL_ENCODE_TABLE: [bool; 256] = url_encode_table();

fn url_encode_bytes(input: &[u8]) -> String {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut extra = 0usize;
    for &b in input {
        if URL_ENCODE_TABLE[b as usize] {
            extra += 2;
        }
    }
    if extra == 0 {
        // Only unreserved ASCII survived, which is valid UTF-8 by definition.
        return match std::str::from_utf8(input) {
            Ok(s) => s.to_owned(),
            Err(_) => String::new(),
        };
    }
    let mut out = Vec::with_capacity(input.len() + extra);
    for &b in input {
        if URL_ENCODE_TABLE[b as usize] {
            out.push(b'%');
            out.push(HEX_UPPER[(b >> 4) as usize]);
            out.push(HEX_UPPER[(b & 0x0f) as usize]);
        } else {
            out.push(b);
        }
    }
    // Escapes are ASCII and untouched bytes were valid UTF-8 spans.
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

/// Decodes `%XX` escapes to raw bytes in a single pass. `+` stays a literal
/// plus (RFC 3986); only `application/x-www-form-urlencoded` gives it the
/// "space" meaning. Invalid escapes are preserved verbatim.
fn url_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(h), Some(l)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// AVX2 kernels (x86_64 only)
// ---------------------------------------------------------------------------

/// AVX2-accelerated kernels for the encoders and `constant_time_eq`.
///
/// Every kernel is an `unsafe fn` carrying
/// `#[target_feature(enable = "avx2")]`, and the dispatchers above only call
/// them after [`avx2`] returned true, so the instructions can never run on a
/// CPU that would fault on them. Non-x86 targets do not compile this module
/// at all. Each kernel vectorizes the bulk and hands the tail to the scalar
/// code, so results are bit-for-bit identical to the scalar path (the
/// property tests at the bottom of the file check exactly that).
#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{
        decode_hex_rest, B64_LUT_HI, B64_LUT_LO, B64_LUT_LO_URL, B64_MASK_HI, B64_MASK_HI_URL,
        B64_SPECIAL, B64_SPECIAL_URL, B64_VALUE_BASE, HEX_PAIRS,
    };
    use std::arch::x86_64::*;

    /// Runtime AVX2 detection, cached after the first probe. Setting
    /// `SQLITE_EVERYTHING_SIMD=scalar` forces the portable paths (useful for
    /// benchmarking and for comparing both implementations on one machine).
    pub fn avx2() -> bool {
        static AVX2: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVX2.get_or_init(|| {
            let forced_scalar = std::env::var("SQLITE_EVERYTHING_SIMD")
                .map(|v| v.eq_ignore_ascii_case("scalar"))
                .unwrap_or(false);
            !forced_scalar && std::arch::is_x86_feature_detected!("avx2")
        })
    }

    /// `[lo, hi]` range test for ASCII bytes. Signed compares are exact here
    /// because every accepted byte is < 0x80; bytes >= 0x80 are negative and
    /// therefore fail both bounds.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn in_range(v: __m256i, lo: u8, hi: u8) -> __m256i {
        let ge = _mm256_cmpgt_epi8(v, _mm256_set1_epi8((lo - 1) as i8));
        let le = _mm256_cmpgt_epi8(_mm256_set1_epi8((hi + 1) as i8), v);
        _mm256_and_si256(ge, le)
    }

    /// Whether any byte is ASCII whitespace (`0x09..=0x0D` or space), 32
    /// bytes per step. Bytes >= 0x80 are negative in the signed compares used
    /// by [`in_range`], so they can never match either test.
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]).
    #[target_feature(enable = "avx2")]
    pub unsafe fn has_ascii_ws(input: &[u8]) -> bool {
        let n = input.len();
        let mut i = 0usize;
        unsafe {
            let space = _mm256_set1_epi8(b' ' as i8);
            while i + 32 <= n {
                // SAFETY: i + 32 <= n bounds the load.
                let v = _mm256_loadu_si256(input.as_ptr().add(i) as *const __m256i);
                let is_space = _mm256_cmpeq_epi8(v, space);
                let is_ctrl = in_range(v, 0x09, 0x0d);
                if _mm256_movemask_epi8(_mm256_or_si256(is_space, is_ctrl)) != 0 {
                    return true;
                }
                i += 32;
            }
        }
        input[i..].iter().any(|b| b.is_ascii_whitespace())
    }

    /// 32 input bytes -> 64 lowercase hex bytes per iteration.
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]).
    #[target_feature(enable = "avx2")]
    pub unsafe fn encode_hex(bytes: &[u8]) -> String {
        let n = bytes.len();
        let mut out: Vec<u8> = Vec::with_capacity(n * 2);
        let mut i = 0usize;
        unsafe {
            let lut_bytes = *b"0123456789abcdef0123456789abcdef";
            let lut = _mm256_loadu_si256(lut_bytes.as_ptr() as *const __m256i);
            let mask = _mm256_set1_epi8(0x0f);
            let dst = out.as_mut_ptr();
            while i + 32 <= n {
                // SAFETY: i + 32 <= n bounds both loads, and the two stores
                // cover out[i*2 ..= i*2 + 63], which is < 2n.
                let v = _mm256_loadu_si256(bytes.as_ptr().add(i) as *const __m256i);
                let lo = _mm256_and_si256(v, mask);
                let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), mask);
                // pshufb uses the low nibble as index, and 0..=15 is exactly
                // the nibble range, so no extra masking is needed.
                let ascii_lo = _mm256_shuffle_epi8(lut, lo);
                let ascii_hi = _mm256_shuffle_epi8(lut, hi);
                // unpack* interleaves per 128-bit lane, so the two halves are
                // reordered with permute2x128 before storing.
                let lo_pairs = _mm256_unpacklo_epi8(ascii_hi, ascii_lo);
                let hi_pairs = _mm256_unpackhi_epi8(ascii_hi, ascii_lo);
                let first = _mm256_permute2x128_si256(lo_pairs, hi_pairs, 0x20);
                let second = _mm256_permute2x128_si256(lo_pairs, hi_pairs, 0x31);
                _mm256_storeu_si256(dst.add(i * 2) as *mut __m256i, first);
                _mm256_storeu_si256(dst.add(i * 2 + 32) as *mut __m256i, second);
                i += 32;
            }
            // Everything below i * 2 is initialized and ASCII.
            out.set_len(i * 2);
        }
        for &b in &bytes[i..] {
            out.extend_from_slice(&HEX_PAIRS[b as usize]);
        }
        // SAFETY: every byte written above is an ASCII hex digit (the LUT and
        // HEX_PAIRS only contain '0'-'9' and 'a'-'f'), so this is valid UTF-8.
        unsafe { String::from_utf8_unchecked(out) }
    }

    /// 32 ASCII hex characters -> 16 bytes per iteration. A chunk containing
    /// anything else (whitespace included) stops the vector loop and the rest
    /// is handled by the scalar decoder, which keeps the original semantics
    /// (whitespace skipped, odd length and non-hex rejected).
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]).
    #[target_feature(enable = "avx2")]
    pub unsafe fn decode_hex(input: &[u8]) -> Option<Vec<u8>> {
        let n = input.len();
        let mut out = Vec::with_capacity(n / 2 + 1);
        let mut i = 0usize;
        let mut tmp = [0u8; 16];
        unsafe {
            while i + 32 <= n {
                // SAFETY: i + 32 <= n bounds the load.
                let v = _mm256_loadu_si256(input.as_ptr().add(i) as *const __m256i);
                let is_digit = in_range(v, b'0', b'9');
                let lower = _mm256_or_si256(v, _mm256_set1_epi8(0x20));
                let is_alpha = in_range(lower, b'a', b'f');
                let valid = _mm256_or_si256(is_digit, is_alpha);
                if _mm256_movemask_epi8(valid) != -1 {
                    break;
                }
                let digit_val = _mm256_sub_epi8(v, _mm256_set1_epi8(b'0' as i8));
                let alpha_val = _mm256_add_epi8(
                    _mm256_sub_epi8(lower, _mm256_set1_epi8(b'a' as i8)),
                    _mm256_set1_epi8(10),
                );
                let nib = _mm256_blendv_epi8(digit_val, alpha_val, is_alpha);
                // (high << 4) | low for each adjacent pair. maddubs cannot
                // saturate here: the largest sum is 15 * 16 + 15 = 255.
                let words = _mm256_maddubs_epi16(nib, _mm256_set1_epi16(0x0110));
                let packed = _mm256_packus_epi16(words, words);
                // packus is per lane: lane 0 holds pairs 0..8 and lane 1 holds
                // pairs 8..16, each duplicated; store the low 8 bytes of each.
                _mm_storel_epi64(
                    tmp.as_mut_ptr() as *mut __m128i,
                    _mm256_castsi256_si128(packed),
                );
                _mm_storel_epi64(
                    tmp.as_mut_ptr().add(8) as *mut __m128i,
                    _mm256_extracti128_si256(packed, 1),
                );
                out.extend_from_slice(&tmp);
                i += 32;
            }
        }
        // i is a multiple of 32, so the pair state is empty here and the
        // scalar remainder reproduces the exact original semantics.
        decode_hex_rest(&input[i..], out)
    }

    /// 32-byte XOR/OR folds with no early exit (constant-time in the same
    /// best-effort sense as the scalar version: every byte is always read).
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]) and
    /// `a.len() == b.len()`.
    #[target_feature(enable = "avx2")]
    pub unsafe fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        let mut acc = _mm256_setzero_si256();
        let mut i = 0usize;
        unsafe {
            while i + 32 <= a.len() {
                // SAFETY: i + 32 <= a.len() == b.len() bounds both loads.
                let x = _mm256_loadu_si256(a.as_ptr().add(i) as *const __m256i);
                let y = _mm256_loadu_si256(b.as_ptr().add(i) as *const __m256i);
                acc = _mm256_or_si256(acc, _mm256_xor_si256(x, y));
                i += 32;
            }
        }
        // One branch-free test of the accumulator, then the remainder.
        let mut equal = _mm256_testz_si256(acc, acc) == 1;
        let mut rest = 0u8;
        for (&x, &y) in a[i..].iter().zip(&b[i..]) {
            rest |= x ^ y;
        }
        equal &= rest == 0;
        equal
    }

    /// Encodes complete 24-byte groups to 32 base64 characters per iteration.
    /// Returns the encoded prefix and how many input bytes it consumed (a
    /// multiple of 24); the caller appends the remaining groups (fewer than
    /// 24 bytes) with the scalar tail writer, which writes padding only for
    /// the final group.
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]).
    #[target_feature(enable = "avx2")]
    pub unsafe fn base64_encode_prefix(input: &[u8], url_safe: bool) -> (String, usize) {
        let n = input.len();
        let mut out = String::with_capacity(n / 3 * 4 + 4);
        let mut i = 0usize;
        unsafe {
            // Gathers each 3-byte group into a dword as [b1, b0, b2, b1].
            // The high lane is loaded at byte 8 instead of 12 (four bytes
            // earlier, still fully inside the 24 consumed bytes), so its
            // indices are the low lane's shifted by 4.
            let gather = _mm256_setr_epi8(
                1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7, 10, 9, 11, 10, 5, 4, 6, 5, 8, 7, 9, 8, 11, 10,
                12, 11, 14, 13, 15, 14,
            );
            // SAFETY: `out` is an empty String, so its Vec exposes the whole
            // capacity as writable memory; the length is only updated below.
            let dst = out.as_mut_vec().as_mut_ptr();
            let mask_a = _mm256_set1_epi32(0x0fc0fc00u32 as i32);
            let mul_a = _mm256_set1_epi32(0x04000040);
            let mask_b = _mm256_set1_epi32(0x003f03f0);
            let mul_b = _mm256_set1_epi32(0x01000010);
            let c25 = _mm256_set1_epi8(25);
            let c51 = _mm256_set1_epi8(51);
            let (off62, off63) = if url_safe {
                (b'-' as i8 - 62, b'_' as i8 - 63)
            } else {
                (b'+' as i8 - 62, b'/' as i8 - 63)
            };
            // Offset LUT for the 6-bit -> ASCII step: index 0 for 0..=25
            // ('A'), 1 for 26..=51 ('a'), 2..=11 for 52..=61 ('0'), 12/13 for
            // the two alphabet-specific characters.
            let translate = _mm256_setr_epi8(
                65, 71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, off62, off63, 0, 0, 65, 71, -4, -4,
                -4, -4, -4, -4, -4, -4, -4, -4, off62, off63, 0, 0,
            );
            // Only 24 input bytes are consumed per iteration, as four 3-byte
            // groups per 128-bit lane. Since 24 is not a multiple of 16, the
            // second lane is loaded from byte 8 (overlapping the first by 4),
            // so every 3-byte group stays inside one lane and pshufb can
            // gather it, and both 16-byte loads stay within the consumed 24.
            while i + 24 <= n {
                // SAFETY: i + 24 <= n bounds both 16-byte loads; the store
                // writes 32 bytes at i/3*4 while the capacity is at least
                // n/3*4 + 4.
                let lo = _mm_loadu_si128(input.as_ptr().add(i) as *const __m128i);
                let hi = _mm_loadu_si128(input.as_ptr().add(i + 8) as *const __m128i);
                let v = _mm256_set_m128i(hi, lo);
                let g = _mm256_shuffle_epi8(v, gather);
                // Each dword is [b1, b0, b2, b1] = b1 | b0<<8 | b2<<16 | b1<<24.
                // mask_a keeps bits 10-15 (= b0>>2) and 22-27 (= b2>>6 |
                // (b1&15)<<2); mulhi moves them into bytes 0 and 2. mask_b
                // keeps bits 4-9 (= b1>>4 | (b0&3)<<4) and 16-21 (= b2&63);
                // mullo moves them into bytes 1 and 3. Result: [g0,g1,g2,g3].
                let t0 = _mm256_and_si256(g, mask_a);
                let t1 = _mm256_mulhi_epu16(t0, mul_a);
                let t2 = _mm256_and_si256(g, mask_b);
                let t3 = _mm256_mullo_epi16(t2, mul_b);
                let idx = _mm256_or_si256(t1, t3);
                // 6-bit -> ASCII: 0..=25 'A', 26..=51 'a', 52..=61 '0', then
                // the two special characters, all applied as one pshufb
                // offset.
                let t = _mm256_subs_epu8(idx, c51);
                let gt25 = _mm256_cmpgt_epi8(idx, c25);
                let k = _mm256_sub_epi8(t, gt25); // +1 where idx > 25
                let ascii = _mm256_add_epi8(idx, _mm256_shuffle_epi8(translate, k));
                _mm256_storeu_si256(dst.add(i / 3 * 4) as *mut __m256i, ascii);
                i += 24;
            }
            // SAFETY: 32 ASCII bytes were written for every 24 input bytes,
            // and ASCII is valid UTF-8, so the String invariant holds.
            out.as_mut_vec().set_len(i / 3 * 4);
        }
        (out, i)
    }

    /// Decodes complete 32-character groups to 24 bytes per iteration.
    /// Returns the decoded prefix and how many input characters it consumed
    /// (a multiple of 32). Any chunk outside the alphabet (padding included)
    /// stops the vector loop; the caller decodes the rest with the `base64`
    /// crate so acceptance rules (padding, trailing bits) stay exactly the
    /// crate's.
    ///
    /// Classification and value mapping use Mula's nibble-LUT technique:
    /// two `pshufb` lookups (high/low nibble) plus `testz` decide validity,
    /// and one more lookup plus an add yields the 6-bit value (with a single
    /// blend for the irregular characters). The previous scalar-ish
    /// vector code did five range tests, five comparisons and five blends per
    /// block; this is about a third of the vector work, which measured
    /// ~1.1x at 64 input bytes rising to ~1.9x at 64 KiB (rustc harness,
    /// median of 9 alternating rounds).
    ///
    /// SAFETY: the caller must have verified AVX2 support ([`avx2`]).
    #[target_feature(enable = "avx2")]
    pub unsafe fn base64_decode_prefix(input: &[u8], url_safe: bool) -> (Vec<u8>, usize) {
        let n = input.len();
        let mut out: Vec<u8> = Vec::with_capacity(n / 4 * 3 + 4);
        let mut written = 0usize;
        let mut i = 0usize;
        unsafe {
            let dst = out.as_mut_ptr();
            let nibbles = _mm256_set1_epi8(0x0f);
            // The tables are 16 bytes; broadcast them into both 128-bit lanes
            // so every pshufb sees the same table in each lane.
            let lut_hi =
                _mm256_broadcastsi128_si256(_mm_loadu_si128(B64_LUT_HI.as_ptr() as *const __m128i));
            let lut_lo = _mm256_broadcastsi128_si256(_mm_loadu_si128(
                (if url_safe {
                    &B64_LUT_LO_URL
                } else {
                    &B64_LUT_LO
                })
                .as_ptr() as *const __m128i,
            ));
            let value_base = _mm256_broadcastsi128_si256(_mm_loadu_si128(
                B64_VALUE_BASE.as_ptr() as *const __m128i
            ));
            let special = _mm256_broadcastsi128_si256(_mm_loadu_si128(
                (if url_safe {
                    &B64_SPECIAL_URL
                } else {
                    &B64_SPECIAL
                })
                .as_ptr() as *const __m128i,
            ));
            let mask_hi = _mm256_broadcastsi128_si256(_mm_loadu_si128(
                (if url_safe {
                    &B64_MASK_HI_URL
                } else {
                    &B64_MASK_HI
                })
                .as_ptr() as *const __m128i,
            ));
            // dword bytes are [b2, b1, b0, 0]; compact to 12 bytes per lane.
            let pack = _mm256_setr_epi8(
                2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1, 2, 1, 0, 6, 5, 4, 10, 9, 8,
                14, 13, 12, -1, -1, -1, -1,
            );
            while i + 32 <= n {
                // SAFETY: i + 32 <= n bounds the load.
                let v = _mm256_loadu_si256(input.as_ptr().add(i) as *const __m256i);
                let hi_nibbles = _mm256_and_si256(_mm256_srli_epi32(v, 4), nibbles);
                let lo_nibbles = _mm256_and_si256(v, nibbles);
                let hi = _mm256_shuffle_epi8(lut_hi, hi_nibbles);
                let lo = _mm256_shuffle_epi8(lut_lo, lo_nibbles);
                // A byte is outside the alphabet when its two LUT bits
                // intersect, so a nonzero AND means "stop before this block".
                if _mm256_testz_si256(lo, hi) == 0 {
                    break;
                }
                // 6-bit value: base by high nibble plus the low nibble, with
                // the irregular characters corrected by `special`.
                let mut val =
                    _mm256_add_epi8(_mm256_shuffle_epi8(value_base, hi_nibbles), lo_nibbles);
                val = _mm256_blendv_epi8(
                    val,
                    _mm256_shuffle_epi8(special, lo_nibbles),
                    _mm256_shuffle_epi8(mask_hi, hi_nibbles),
                );
                // Four 6-bit values -> one 24-bit value per dword. Neither
                // maddubs nor madd can saturate/overflow: 63*64+63 = 4095
                // and 4095*4096+4095 = 2^24 - 1.
                let w = _mm256_maddubs_epi16(val, _mm256_set1_epi16(0x0140));
                let d = _mm256_madd_epi16(w, _mm256_set1_epi32(0x00011000));
                // dword bytes are [b2, b1, b0, 0]; compact to 12 bytes per
                // lane and join both lanes as 6 dwords.
                let p = _mm256_shuffle_epi8(d, pack);
                let joined =
                    _mm256_permutevar8x32_epi32(p, _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 7, 7));
                // 24 bytes per step, written straight to the output: the
                // capacity reservation above guarantees the last 8-byte
                // store at written+16 stays inside the allocation.
                _mm_storeu_si128(
                    dst.add(written) as *mut __m128i,
                    _mm256_castsi256_si128(joined),
                );
                _mm_storel_epi64(
                    dst.add(written + 16) as *mut __m128i,
                    _mm256_extracti128_si256(joined, 1),
                );
                written += 24;
                i += 32;
            }
            out.set_len(written);
        }
        (out, i)
    }
}

// ---------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------

/// Escapes `& < > " '`. `&` is escaped too, so feeding already-escaped text
/// escapes it a second time (`&amp;` -> `&amp;amp;`); that is intentional:
/// the output is always safe to embed, and unescaping is the caller's job.
pub fn html_escape(s: &str) -> String {
    // Fast path: nothing to escape, one allocation and a memcpy.
    if !s
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        return s.to_owned();
    }
    // Escaping needed: the plain char loop measured faster than building a
    // byte buffer (which pays an extra UTF-8 validation pass).
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hmac256_hex(key: &[u8], msg: &[u8]) -> String {
        encode_hex(hmac_sha256(key, msg).unwrap_or_default())
    }

    fn hmac512_hex(key: &[u8], msg: &[u8]) -> String {
        // [u8; 64] has no Default impl, so spell the fallback out.
        encode_hex(hmac_sha512(key, msg).unwrap_or([0u8; 64]))
    }

    #[test]
    fn hmac_vectors_and_empty_key() {
        let msg = b"The quick brown fox jumps over the lazy dog";
        assert_eq!(
            hmac256_hex(b"key", msg),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        assert_eq!(
            hmac512_hex(b"key", msg),
            "b42af09057bac1e2d41708e48a902e09b5ff7f12ab428a4fe86653c73dd248fb82f948a549f7b791a5b41915ee4d1ec3935357e4e2317250d0372afa2ebeeb3a"
        );
        // RFC 2104 allows an empty key: it must neither error nor panic.
        assert_eq!(
            hmac256_hex(b"", b""),
            "b613679a0814d9ec772f95d778c35fc5ff1697c493715653c6c712144292c5ad"
        );
    }

    #[test]
    fn pbkdf2_sha256_vectors() {
        let h =
            |iters: u32| encode_hex(pbkdf2_sha256(b"password", b"salt", iters).unwrap_or_default());
        assert_eq!(
            h(1),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        assert_eq!(
            h(2),
            "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43"
        );
        assert_eq!(
            h(4096),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
        // Key exactly at, and one byte over, the 64-byte block boundary: the
        // longer one is hashed first (K0 = H(key)), the shorter one zero-padded.
        assert_eq!(
            encode_hex(pbkdf2_sha256(&[b'a'; 64], b"salt", 5).unwrap_or_default()),
            "14fd46b39ad621cad33b658d695e2354245a92bd3f57932d33b35ab45ec8bd1d"
        );
        assert_eq!(
            encode_hex(pbkdf2_sha256(&[b'a'; 65], b"salt", 5).unwrap_or_default()),
            "bb7132ae76454885f0a4ac4c0cba6d0c1f6eea24e2e44796e0c08dae3acc9610"
        );
        assert!(pbkdf2_sha256(b"password", b"salt", 0).is_err());
    }

    #[test]
    fn pbkdf2_sha512_vectors() {
        // Reference values from OpenSSL (`hashlib.pbkdf2_hmac("sha512", ...)`).
        let h = |iters: u32| {
            encode_hex(pbkdf2_sha512(b"password", b"salt", iters).unwrap_or([0u8; 64]))
        };
        assert_eq!(
            h(1),
            "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"
        );
        assert_eq!(
            h(2),
            "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53cf76cab2868a39b9f7840edce4fef5a82be67335c77a6068e04112754f27ccf4e"
        );
        assert_eq!(
            h(4096),
            "d197b1b33db0143e018b12f3d1d1479e6cdebdcc97c5c0f87f6902e072f457b5143f30602641b3d55cd335988cb36b84376060ecd532e039b742a239434af2d5"
        );
        assert!(pbkdf2_sha512(b"password", b"salt", 0).is_err());
    }

    #[test]
    fn pbkdf2_matches_plain_hmac_loop() {
        // The optimized block loop must agree with the textbook definition
        // (one HMAC per iteration) on edge cases: empty inputs, keys at and
        // beyond the block-size boundary, long salts.
        let naive256 = |password: &[u8], salt: &[u8], iterations: u32| {
            let mut msg = salt.to_vec();
            msg.extend_from_slice(&1u32.to_be_bytes());
            let mut u = hmac_sha256(password, &msg).unwrap_or_default();
            let mut t = u;
            for _ in 1..iterations {
                u = hmac_sha256(password, &u).unwrap_or_default();
                for (a, b) in t.iter_mut().zip(u.iter()) {
                    *a ^= *b;
                }
            }
            t
        };
        let naive512 = |password: &[u8], salt: &[u8], iterations: u32| {
            let mut msg = salt.to_vec();
            msg.extend_from_slice(&1u32.to_be_bytes());
            let mut u = hmac_sha512(password, &msg).unwrap_or([0u8; 64]);
            let mut t = u;
            for _ in 1..iterations {
                u = hmac_sha512(password, &u).unwrap_or([0u8; 64]);
                for (a, b) in t.iter_mut().zip(u.iter()) {
                    *a ^= *b;
                }
            }
            t
        };
        let long = [b'k'; 130];
        let cases: [(&[u8], &[u8], u32); 5] = [
            (b"", b"", 1),
            (b"password", b"salt", 3),
            (&long[..64], b"salt", 4),
            (&long, b"", 2),
            (b"pw", &long, 5),
        ];
        for &(password, salt, iterations) in &cases {
            assert_eq!(
                pbkdf2_sha256(password, salt, iterations).unwrap_or_default(),
                naive256(password, salt, iterations)
            );
            assert_eq!(
                pbkdf2_sha512(password, salt, iterations).unwrap_or([0u8; 64]),
                naive512(password, salt, iterations)
            );
        }
    }

    #[test]
    fn hkdf_rfc5869_vector() {
        // RFC 5869, Appendix A, Test Case 1 (SHA-256).
        let ikm = [0x0b; 22];
        let salt: Vec<u8> = (0x00..=0x0c).collect();
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        let okm = hkdf_sha256(&ikm, &salt, &info, 42).unwrap_or_default();
        assert_eq!(
            encode_hex(okm),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
        // Empty salt/info and a zero-length output are all legal.
        assert!(hkdf_sha256(b"", b"", b"", 0).unwrap_or_default().is_empty());
    }

    #[test]
    fn base64_and_hex_variants() {
        assert_eq!(encode_base64url(b"\xfb\xff"), "-_8");
        assert_eq!(decode_base64url(b"-_8"), Some(vec![0xfb, 0xff]));
        // Padded input is accepted even by the no-pad URL-safe engine.
        assert_eq!(decode_base64url(b"aGVsbG8="), Some(b"hello".to_vec()));
        assert_eq!(decode_base64url(b"+/8"), None);
        // Standard base64: padding is optional on input.
        assert_eq!(decode_base64(b"aGVsbG8"), Some(b"hello".to_vec()));
        assert_eq!(decode_base64(b"!!!"), None);
        // Hex: ASCII whitespace is ignored, odd length is invalid.
        assert_eq!(
            decode_hex(b" de ad be ef "),
            Some(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert_eq!(decode_hex(b"abc"), None);
        assert_eq!(decode_hex(b"zz"), None);
        assert_eq!(decode_hex(b""), Some(Vec::new()));
        assert_eq!(encode_hex(b"\x00\xff"), "00ff");
    }

    #[test]
    fn url_semantics() {
        // RFC 3986 unreserved characters survive untouched.
        assert_eq!(url_encode_bytes(b"AZaz09-._~"), "AZaz09-._~");
        assert_eq!(url_encode_bytes(b"a b"), "a%20b");
        assert_eq!(
            url_encode_bytes("https://example.com/あ い?q=1&x=#f".as_bytes()),
            "https%3A%2F%2Fexample.com%2F%E3%81%82%20%E3%81%84%3Fq%3D1%26x%3D%23f"
        );
        assert_eq!(
            url_decode_bytes("%E3%81%82".as_bytes()).as_slice(),
            "あ".as_bytes()
        );
        // '+' is a literal plus in RFC 3986, not a space.
        assert_eq!(url_decode_bytes(b"a+b%20c"), b"a+b c".to_vec());
        // Invalid escapes are preserved verbatim.
        assert_eq!(url_decode_bytes(b"%zz%4"), b"%zz%4".to_vec());
    }

    #[test]
    fn html_escaping() {
        assert_eq!(
            html_escape("<a href=\"x\">&'"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#39;"
        );
        // Double escaping of already-escaped input is intentional.
        assert_eq!(html_escape("&amp;"), "&amp;amp;");
        assert_eq!(html_escape("plain 日本語"), "plain 日本語");
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
        // Exercise the 8-byte chunk path plus its remainder.
        let a: Vec<u8> = (0..=255u8).cycle().take(1013).collect();
        assert!(constant_time_eq(&a, &a));
        let mut b = a.clone();
        b[1000] ^= 1;
        assert!(!constant_time_eq(&a, &b));
    }

    // ---- SIMD vs scalar property tests ------------------------------------

    /// Tiny xorshift64 PRNG so the property tests need no external crate.
    fn next_rand(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// Number of random cases compared between the AVX2 kernels and the
    /// scalar/oracle implementations.
    const PROPERTY_CASES: usize = 10_000;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_kernels_match_scalar_and_crate_on_random_inputs() {
        if !x86::avx2() {
            eprintln!("AVX2 not available on this CPU; SIMD comparison skipped");
            return;
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for case in 0..PROPERTY_CASES {
            // Lengths cluster around the 32-byte block boundary.
            let len = match case % 4 {
                0 => (next_rand(&mut state) % 8) as usize,
                1 => 24 + (next_rand(&mut state) % 48) as usize,
                _ => (next_rand(&mut state) % 400) as usize,
            };
            let data: Vec<u8> = (0..len).map(|_| next_rand(&mut state) as u8).collect();

            // hex encode: AVX2 kernel == scalar kernel.
            // SAFETY: AVX2 support was checked at the top of the test.
            let simd = unsafe { x86::encode_hex(&data) };
            assert_eq!(simd, encode_hex_scalar(&data), "hex encode, case {case}");

            // hex decode: valid hex in mixed case, whitespace and garbage.
            let mut text = Vec::new();
            for &b in &data {
                match next_rand(&mut state) % 8 {
                    0 => text.push(b' '),
                    1 => text.push(b'\n'),
                    2 => text.extend_from_slice(format!("{:02X}", b).as_bytes()),
                    3 => text.push((next_rand(&mut state) & 0xff) as u8),
                    _ => text.extend_from_slice(format!("{:02x}", b).as_bytes()),
                }
            }
            if next_rand(&mut state) % 5 == 0 && !text.is_empty() {
                text.pop(); // odd length
            }
            // SAFETY: AVX2 support was checked at the top of the test.
            let simd = unsafe { x86::decode_hex(&text) };
            assert_eq!(simd, decode_hex_scalar(&text), "hex decode, case {case}");

            // base64 encode: the crate is the oracle for every length.
            assert_eq!(
                encode_base64(&data),
                STANDARD.encode(&data),
                "base64 encode, case {case}"
            );
            assert_eq!(
                encode_base64url(&data),
                URL_SAFE_NO_PAD_INDIFFERENT.encode(&data),
                "base64url encode, case {case}"
            );

            // base64 decode: valid quads, padding, whitespace and junk.
            let mut b64 = Vec::new();
            for _ in 0..(next_rand(&mut state) % 12) {
                b64.extend_from_slice(
                    STANDARD
                        .encode(&[(next_rand(&mut state) & 0xff) as u8])
                        .as_bytes(),
                );
            }
            match next_rand(&mut state) % 4 {
                0 if !b64.is_empty() => {
                    b64.pop();
                }
                1 => b64.push(b'='),
                2 => b64.push(b' '),
                _ => {}
            }
            if next_rand(&mut state) % 6 == 0 && !b64.is_empty() {
                let pos = (next_rand(&mut state) as usize) % b64.len();
                let junk = b"!@#$%^&*()-_+/=\x00\xff";
                b64[pos] = junk[(next_rand(&mut state) as usize) % junk.len()];
            }
            if next_rand(&mut state) % 3 == 0 {
                // A clean encoding of the data (pure alphabet plus the final
                // padding) so the vectorized prefix path is exercised too.
                b64 = STANDARD.encode(&data).into_bytes();
                if next_rand(&mut state) % 4 == 0 {
                    // b64 is pure ASCII, so any byte position is a char
                    // boundary and insert() cannot panic.
                    let pos = (next_rand(&mut state) as usize) % (b64.len() + 1);
                    b64.insert(pos, b' ');
                }
            }
            if next_rand(&mut state) % 10 == 0 {
                // Occasionally pure garbage to exercise the rejection paths.
                let n = (next_rand(&mut state) % 64) as usize;
                b64 = (0..n).map(|_| next_rand(&mut state) as u8).collect();
            }
            // The SQL functions strip ASCII whitespace first, so the crate
            // oracle must see the same cleaned input.
            let cleaned = strip_ascii_ws(&b64);
            assert_eq!(
                decode_base64(&b64),
                STANDARD_PAD_INDIFFERENT.decode(&*cleaned).ok(),
                "base64 decode, case {case}"
            );
            assert_eq!(
                decode_base64url(&b64),
                URL_SAFE_NO_PAD_INDIFFERENT.decode(&*cleaned).ok(),
                "base64url decode, case {case}"
            );

            // constant_time_eq: dispatch == branchy reference, equal and not.
            let other: Vec<u8> = if next_rand(&mut state) % 2 == 0 {
                data.clone()
            } else {
                data.iter()
                    .map(|b| b ^ ((next_rand(&mut state) & 0xff) as u8))
                    .collect()
            };
            let expect = data.len() == other.len()
                && data
                    .iter()
                    .zip(&other)
                    .fold(0u8, |acc, (x, y)| acc | (x ^ y))
                    == 0;
            assert_eq!(
                constant_time_eq(&data, &other),
                expect,
                "ct_eq, case {case}"
            );
        }
    }

    /// Long inputs cross many vector blocks; the dispatched functions must
    /// still round-trip exactly.
    #[test]
    fn simd_dispatch_roundtrips_large_inputs() {
        let mut state = 0xdead_beef_1234_5678u64;
        let data: Vec<u8> = (0..100_000).map(|_| next_rand(&mut state) as u8).collect();
        let hex = encode_hex(&data);
        assert_eq!(hex, encode_hex_scalar(&data));
        assert_eq!(decode_hex(hex.as_bytes()), Some(data.clone()));
        let b64 = encode_base64(&data);
        assert_eq!(b64, STANDARD.encode(&data));
        assert_eq!(decode_base64(b64.as_bytes()), Some(data.clone()));
        let b64url = encode_base64url(&data);
        assert_eq!(b64url, URL_SAFE_NO_PAD_INDIFFERENT.encode(&data));
        assert_eq!(decode_base64url(b64url.as_bytes()), Some(data));
    }

    /// Manual throughput report (not part of the normal test run):
    /// `cargo test --release --lib avx2_speed_report -- --ignored --nocapture`
    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "manual throughput report; run with --release"]
    fn avx2_speed_report() {
        use std::hint::black_box;
        use std::time::{Duration, Instant};

        if !x86::avx2() {
            eprintln!("AVX2 not available; nothing to report");
            return;
        }
        fn mb_per_s(len: usize, mut f: impl FnMut()) -> f64 {
            let start = Instant::now();
            let mut reps = 0u64;
            while start.elapsed() < Duration::from_millis(120) {
                f();
                reps += 1;
            }
            (len as f64 * reps as f64) / start.elapsed().as_secs_f64() / 1e6
        }

        let data: Vec<u8> = (0..256 * 1024).map(|i| (i * 31 + 7) as u8).collect();
        println!(
            "\n{:<15} {:>8} {:>13} {:>13} {:>9}",
            "case", "bytes", "scalar MB/s", "avx2 MB/s", "speedup"
        );
        for len in [4 * 1024usize, 256 * 1024] {
            let d = &data[..len];
            let hex = encode_hex_scalar(d).into_bytes();
            let b64 = STANDARD.encode(d);
            let row = |name: &str, scalar: f64, simd: f64| {
                println!(
                    "{name:<15} {len:>8} {scalar:>13.1} {simd:>13.1} {:>8.2}x",
                    simd / scalar
                );
            };
            row(
                "hex_encode",
                mb_per_s(len, || {
                    black_box(encode_hex_scalar(black_box(d)));
                }),
                mb_per_s(len, || {
                    // SAFETY: AVX2 support was checked above.
                    black_box(unsafe { x86::encode_hex(black_box(d)) });
                }),
            );
            row(
                "hex_decode",
                mb_per_s(hex.len(), || {
                    black_box(decode_hex_scalar(black_box(&hex)));
                }),
                mb_per_s(hex.len(), || {
                    // SAFETY: AVX2 support was checked above.
                    black_box(unsafe { x86::decode_hex(black_box(&hex)) });
                }),
            );
            row(
                "base64_encode",
                mb_per_s(len, || {
                    black_box(STANDARD.encode(black_box(d)));
                }),
                mb_per_s(len, || {
                    black_box(encode_base64(black_box(d)));
                }),
            );
            row(
                "base64_decode",
                mb_per_s(len, || {
                    black_box(
                        STANDARD_PAD_INDIFFERENT
                            .decode(black_box(b64.as_bytes()))
                            .ok(),
                    );
                }),
                mb_per_s(len, || {
                    black_box(decode_base64(black_box(b64.as_bytes())));
                }),
            );
            let a: Vec<u8> = (0..len).map(|i| (i * 17 + 3) as u8).collect();
            let mut b = a.clone();
            b[len - 1] ^= 1;
            row(
                "ct_eq (equal)",
                mb_per_s(len, || {
                    black_box(constant_time_eq(black_box(&a), black_box(&a)));
                }),
                mb_per_s(len, || {
                    // SAFETY: AVX2 support was checked above; equal lengths.
                    black_box(unsafe { x86::constant_time_eq(black_box(&a), black_box(&a)) });
                }),
            );
            row(
                "ct_eq (differ)",
                mb_per_s(len, || {
                    black_box(constant_time_eq(black_box(&a), black_box(&b)));
                }),
                mb_per_s(len, || {
                    // SAFETY: AVX2 support was checked above; equal lengths.
                    black_box(unsafe { x86::constant_time_eq(black_box(&a), black_box(&b)) });
                }),
            );
        }
    }
}
