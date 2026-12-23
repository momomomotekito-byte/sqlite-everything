//! Advanced cryptographic building blocks (`enc_*`).
//!
//! These are the primitives an application needs around the encrypted VFS:
//! key derivation from a master secret ([`enc_hkdf`]), key wrapping for key
//! hierarchies ([`enc_kw_wrap`]), an authenticated-encryption helper for
//! application data ([`enc_aead_encrypt`]), secret sharing ([`enc_shamir_split`])
//! and the small utilities (CSPRNG hex, constant-time comparison, passphrase
//! strength, encrypted-file header inspection, secure erasure).
//!
//! Every function follows the same convention: TEXT arguments are read as
//! UTF-8, BLOB arguments as raw bytes, hex is lower-case, and malformed input
//! yields NULL instead of an error so a single bad row cannot abort a query.

use aes::cipher::{
    BlockDecrypt, BlockEncrypt, BlockSizeUser, KeyInit as _, KeyIvInit, StreamCipher,
};
use hmac::{Hmac, KeyInit as _, Mac};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Result};
use sha2::Sha256;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use zeroize::Zeroizing;

use super::enc_crypto::{derive_key_argon2, fill_random, pbkdf2_hmac_sha256};

type HmacSha256 = Hmac<Sha256>;
type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;

/// Output limit of the HKDF expand step: 255 blocks of 32 bytes (RFC 5869).
const HKDF_MAX_LEN: usize = 255 * 32;
/// Maximum number of random bytes [`enc_random`] returns in one call.
const RANDOM_MAX_LEN: usize = 4096;
/// Nonce length of the AEAD format.
const AEAD_NONCE_LEN: usize = 12;
/// HMAC-SHA256 tag length of the AEAD format.
const AEAD_TAG_LEN: usize = 32;
/// `magic(5) | version(1) | salt(16) | base_iv(16)` of an encrypted file.
const FILE_HEADER_LEN: usize = 5 + 1 + 16 + 16;

fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
}

/// Flags for functions that read the CSPRNG or the filesystem.
fn flags_nondeterministic() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn bytes_arg(ctx: &Context<'_>, i: usize) -> Result<Vec<u8>> {
    match ctx.get_raw(i) {
        ValueRef::Text(text) => Ok(text.to_vec()),
        ValueRef::Blob(blob) => Ok(blob.to_vec()),
        _ => Err(crate::util::err("expected a text or blob argument")),
    }
}

fn hex_arg(ctx: &Context<'_>, i: usize) -> Result<Vec<u8>> {
    let text = Zeroizing::new(bytes_arg(ctx, i)?);
    hex::decode(text.as_slice().trim_ascii())
        .map_err(|e| crate::util::err(&format!("invalid hex argument: {e}")))
}

fn text_arg(ctx: &Context<'_>, i: usize) -> Result<String> {
    ctx.get::<Option<String>>(i)?
        .ok_or_else(|| crate::util::err("expected a text argument"))
}

fn int_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    ctx.get::<Option<i64>>(i)?
        .ok_or_else(|| crate::util::err("expected an integer argument"))
}

/// Returns TEXT when the bytes are valid UTF-8, BLOB otherwise.
fn plaintext_value(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(text) => Value::Text(text),
        Err(e) => Value::Blob(e.into_bytes()),
    }
}

// ---------------------------------------------------------------------------
// Primitives
// ---------------------------------------------------------------------------

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn ctr_xor(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut cipher = Aes256Ctr::new(key.into(), iv.into());
    cipher.apply_keystream(&mut out);
    out
}

fn random_bytes(len: usize) -> Option<Vec<u8>> {
    let mut out = vec![0u8; len];
    if fill_random(&mut out) {
        Some(out)
    } else {
        None
    }
}

/// HKDF-SHA256 (RFC 5869): extract then expand to `len` bytes.
fn hkdf_sha256(ikm: &[u8], salt: &[u8], info: &[u8], len: usize) -> Option<Vec<u8>> {
    if len == 0 || len > HKDF_MAX_LEN {
        return None;
    }
    // Extract: an absent salt is HashLen zero bytes.
    let prk = if salt.is_empty() {
        hmac_sha256(&[0u8; 32], ikm)
    } else {
        hmac_sha256(salt, ikm)
    };
    let mut out = Zeroizing::new(Vec::with_capacity(len));
    let mut block: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while out.len() < len {
        let mut msg = Zeroizing::new(block.clone());
        msg.extend_from_slice(info);
        msg.push(counter);
        block = hmac_sha256(&prk, &msg).to_vec();
        out.extend_from_slice(&block);
        counter = counter.wrapping_add(1);
    }
    out.truncate(len);
    Some(out.to_vec())
}

/// One AES block encryption through the cipher's block interface.
fn encrypt_block<C>(cipher: &C, block: &mut [u8; 16])
where
    C: BlockEncrypt + BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
{
    cipher.encrypt_block(block.into());
}

fn decrypt_block<C>(cipher: &C, block: &mut [u8; 16])
where
    C: BlockDecrypt + BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
{
    cipher.decrypt_block(block.into());
}

/// RFC 3394 AES key wrap with an already constructed cipher.
fn kw_wrap_with<C>(cipher: &C, key: &[u8]) -> Vec<u8>
where
    C: BlockEncrypt + BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
{
    let n = key.len() / 8;
    let mut a = [0xA6u8; 8];
    let (blocks, _) = key.as_chunks::<8>();
    let mut r: Vec<[u8; 8]> = blocks.to_vec();
    for j in 0..6u64 {
        for (i, block) in r.iter_mut().enumerate() {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(block);
            encrypt_block(cipher, &mut b);
            a.copy_from_slice(&b[..8]);
            block.copy_from_slice(&b[8..]);
            let t = (n as u64) * j + i as u64 + 1;
            let tb = t.to_be_bytes();
            for k in 0..8 {
                a[k] ^= tb[k];
            }
        }
    }
    let mut out = Vec::with_capacity(key.len() + 8);
    out.extend_from_slice(&a);
    for block in r {
        out.extend_from_slice(&block);
    }
    out
}

/// RFC 3394 AES key unwrap; `None` when the integrity check fails.
fn kw_unwrap_with<C>(cipher: &C, wrapped: &[u8]) -> Option<Vec<u8>>
where
    C: BlockEncrypt + BlockDecrypt + BlockSizeUser<BlockSize = aes::cipher::consts::U16>,
{
    if wrapped.len() < 24 || !wrapped.len().is_multiple_of(8) {
        return None;
    }
    let n = wrapped.len() / 8 - 1;
    let mut a: [u8; 8] = wrapped[..8].try_into().ok()?;
    let (blocks, _) = wrapped[8..].as_chunks::<8>();
    let mut r: Vec<[u8; 8]> = blocks.to_vec();
    for j in (0..6u64).rev() {
        for i in (0..n).rev() {
            let t = (n as u64) * j + i as u64 + 1;
            let tb = t.to_be_bytes();
            for k in 0..8 {
                a[k] ^= tb[k];
            }
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(&r[i]);
            decrypt_block(cipher, &mut b);
            a.copy_from_slice(&b[..8]);
            r[i].copy_from_slice(&b[8..]);
        }
    }
    // The default IV must come back, otherwise the key or data is wrong.
    if a != [0xA6u8; 8] {
        return None;
    }
    Some(r.concat())
}

fn kw_wrap(kek: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    if key.len() < 16 || !key.len().is_multiple_of(8) {
        return None;
    }
    match kek.len() {
        16 => Some(kw_wrap_with(&aes::Aes128::new_from_slice(kek).ok()?, key)),
        24 => Some(kw_wrap_with(&aes::Aes192::new_from_slice(kek).ok()?, key)),
        32 => Some(kw_wrap_with(&aes::Aes256::new_from_slice(kek).ok()?, key)),
        _ => None,
    }
}

fn kw_unwrap(kek: &[u8], wrapped: &[u8]) -> Option<Vec<u8>> {
    match kek.len() {
        16 => kw_unwrap_with(&aes::Aes128::new_from_slice(kek).ok()?, wrapped),
        24 => kw_unwrap_with(&aes::Aes192::new_from_slice(kek).ok()?, wrapped),
        32 => kw_unwrap_with(&aes::Aes256::new_from_slice(kek).ok()?, wrapped),
        _ => None,
    }
}

/// AES-256-CTR + HMAC-SHA256 (encrypt-then-MAC) with associated data.
///
/// Output is `nonce(12) || ciphertext || tag(32)`; the two sub-keys are
/// derived from `key` with HKDF so one caller key is enough.
fn aead_encrypt(key: &[u8], plaintext: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    if key.is_empty() {
        return None;
    }
    let enc_key: [u8; 32] = hkdf_sha256(key, b"", b"sqe aead enc", 32)?
        .try_into()
        .ok()?;
    let mac_key = Zeroizing::new(hkdf_sha256(key, b"", b"sqe aead mac", 32)?);
    let nonce = random_bytes(AEAD_NONCE_LEN)?;
    let mut iv = [0u8; 16];
    iv[..AEAD_NONCE_LEN].copy_from_slice(&nonce);
    let ciphertext = ctr_xor(&enc_key, &iv, plaintext);
    let mut mac = HmacSha256::new_from_slice(&mac_key).expect("HMAC accepts any key length");
    mac.update(aad);
    mac.update(&nonce);
    mac.update(&ciphertext);
    let tag = mac.finalize().into_bytes();
    let mut out = Vec::with_capacity(AEAD_NONCE_LEN + ciphertext.len() + AEAD_TAG_LEN);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    out.extend_from_slice(&tag);
    Some(out)
}

fn aead_decrypt(key: &[u8], sealed: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    if key.is_empty() || sealed.len() < AEAD_NONCE_LEN + AEAD_TAG_LEN {
        return None;
    }
    let enc_key: [u8; 32] = hkdf_sha256(key, b"", b"sqe aead enc", 32)?
        .try_into()
        .ok()?;
    let mac_key = Zeroizing::new(hkdf_sha256(key, b"", b"sqe aead mac", 32)?);
    let (nonce, rest) = sealed.split_at(AEAD_NONCE_LEN);
    let (ciphertext, tag) = rest.split_at(rest.len() - AEAD_TAG_LEN);
    let mut mac = HmacSha256::new_from_slice(&mac_key).expect("HMAC accepts any key length");
    mac.update(aad);
    mac.update(nonce);
    mac.update(ciphertext);
    // Verify before decrypting: never release unauthenticated plaintext.
    mac.verify_slice(tag).ok()?;
    let mut iv = [0u8; 16];
    iv[..AEAD_NONCE_LEN].copy_from_slice(nonce);
    Some(ctr_xor(&enc_key, &iv, ciphertext))
}

// ---------------------------------------------------------------------------
// GF(256) for Shamir secret sharing (AES polynomial 0x11b)
// ---------------------------------------------------------------------------

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        let high = a & 0x80;
        a <<= 1;
        if high != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    product
}

fn gf_pow(mut base: u8, mut exp: u8) -> u8 {
    let mut acc = 1u8;
    while exp != 0 {
        if exp & 1 != 0 {
            acc = gf_mul(acc, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    acc
}

fn gf_inv(a: u8) -> u8 {
    // Every non-zero element of GF(256) has order dividing 255.
    gf_pow(a, 254)
}

/// Splits `secret` into `n` shares with threshold `k`.
fn shamir_split(secret: &[u8], n: u8, k: u8) -> Option<Vec<(u8, Vec<u8>)>> {
    if secret.is_empty() || k == 0 || n < k {
        return None;
    }
    let mut shares: Vec<(u8, Vec<u8>)> = (1..=n).map(|x| (x, vec![0u8; secret.len()])).collect();
    let mut coeffs = Zeroizing::new(vec![0u8; k as usize]);
    for (idx, &value) in secret.iter().enumerate() {
        coeffs[0] = value;
        let rest = &mut coeffs[1..];
        if !fill_random(rest) {
            return None;
        }
        for (x, share) in shares.iter_mut() {
            // Horner evaluation of the polynomial at x.
            let mut y = 0u8;
            for &c in coeffs.iter().rev() {
                y = gf_mul(y, *x) ^ c;
            }
            share[idx] = y;
        }
    }
    Some(shares)
}

/// Reconstructs the secret from at least `k` shares (Lagrange at x = 0).
fn shamir_combine(shares: &[(u8, Vec<u8>)]) -> Option<Vec<u8>> {
    if shares.is_empty() {
        return None;
    }
    let len = shares[0].1.len();
    if shares.iter().any(|(x, y)| *x == 0 || y.len() != len) {
        return None;
    }
    let mut secret = vec![0u8; len];
    for (i, (xi, yi)) in shares.iter().enumerate() {
        let mut num = 1u8;
        let mut den = 1u8;
        for (j, (xj, _)) in shares.iter().enumerate() {
            if i == j {
                continue;
            }
            num = gf_mul(num, *xj);
            den = gf_mul(den, xi ^ xj);
        }
        if den == 0 {
            return None;
        }
        let weight = gf_mul(num, gf_inv(den));
        for (b, &yb) in secret.iter_mut().zip(yi.iter()) {
            *b ^= gf_mul(weight, yb);
        }
    }
    Some(secret)
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("enc_hkdf", 4, flags(), |ctx| {
        let ikm = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let info = bytes_arg(ctx, 2)?;
        let len = int_arg(ctx, 3)?;
        if len < 1 || len as usize > HKDF_MAX_LEN {
            return Ok(Value::Null);
        }
        Ok(match hkdf_sha256(&ikm, &salt, &info, len as usize) {
            Some(out) => Value::Text(hex::encode(out)),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_kw_wrap", 2, flags(), |ctx| {
        let kek = hex_arg(ctx, 0)?;
        let key = hex_arg(ctx, 1)?;
        Ok(match kw_wrap(&kek, &key) {
            Some(out) => Value::Text(hex::encode(out)),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_kw_unwrap", 2, flags(), |ctx| {
        let kek = hex_arg(ctx, 0)?;
        let wrapped = hex_arg(ctx, 1)?;
        Ok(match kw_unwrap(&kek, &wrapped) {
            Some(out) => Value::Text(hex::encode(out)),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_aead_encrypt", 3, flags_nondeterministic(), |ctx| {
        let key = bytes_arg(ctx, 0)?;
        let plaintext = bytes_arg(ctx, 1)?;
        let aad = bytes_arg(ctx, 2)?;
        Ok(match aead_encrypt(&key, &plaintext, &aad) {
            Some(out) => Value::Text(hex::encode(out)),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_aead_decrypt", 3, flags(), |ctx| {
        let key = bytes_arg(ctx, 0)?;
        let sealed = hex_arg(ctx, 1)?;
        let aad = bytes_arg(ctx, 2)?;
        Ok(match aead_decrypt(&key, &sealed, &aad) {
            Some(out) => plaintext_value(out),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_shamir_split", 3, flags_nondeterministic(), |ctx| {
        let secret = bytes_arg(ctx, 0)?;
        let n = int_arg(ctx, 1)?;
        let k = int_arg(ctx, 2)?;
        if !(1..=255).contains(&n) || !(1..=255).contains(&k) || k > n {
            return Ok(Value::Null);
        }
        Ok(match shamir_split(&secret, n as u8, k as u8) {
            Some(shares) => Value::Text(
                serde_json::to_string(
                    &shares
                        .iter()
                        .map(|(x, y)| format!("{}:{}", x, hex::encode(y)))
                        .collect::<Vec<_>>(),
                )
                .expect("serialising strings cannot fail"),
            ),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_shamir_combine", 1, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        let parsed: Option<Vec<String>> = serde_json::from_str(&text).ok();
        let Some(items) = parsed else {
            return Ok(Value::Null);
        };
        let mut shares = Vec::with_capacity(items.len());
        for item in &items {
            let Some((x, y)) = item.split_once(':') else {
                return Ok(Value::Null);
            };
            let (Ok(x), Ok(y)) = (x.parse::<u8>(), hex::decode(y)) else {
                return Ok(Value::Null);
            };
            shares.push((x, y));
        }
        Ok(match shamir_combine(&shares) {
            Some(secret) => plaintext_value(secret),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_random", 1, flags_nondeterministic(), |ctx| {
        let len = int_arg(ctx, 0)?;
        if len < 1 || len as usize > RANDOM_MAX_LEN {
            return Ok(Value::Null);
        }
        Ok(match random_bytes(len as usize) {
            Some(bytes) => Value::Text(hex::encode(bytes)),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_ct_eq", 2, flags(), |ctx| {
        let a = bytes_arg(ctx, 0)?;
        let b = bytes_arg(ctx, 1)?;
        // Compare without an early exit so the timing does not depend on where
        // the first difference is (the length is not treated as secret).
        let equal = if a.len() == b.len() {
            let diff = a
                .iter()
                .zip(b.iter())
                .fold(0u8, |acc, (x, y)| acc | (x ^ y));
            diff == 0
        } else {
            false
        };
        Ok(Value::Integer(equal as i64))
    })?;

    db.create_scalar_function("enc_argon2id", 5, flags_nondeterministic(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let memory_kib = int_arg(ctx, 2)?.clamp(8, 4 * 1024 * 1024) as u32;
        let iterations = int_arg(ctx, 3)?.clamp(1, 64) as u32;
        let len = int_arg(ctx, 4)?;
        if len < 1 || len as usize > 1024 || salt.len() < 8 {
            return Ok(Value::Null);
        }
        let key = Zeroizing::new(derive_key_argon2(
            &passphrase,
            &salt,
            memory_kib,
            iterations,
        ));
        Ok(Value::Text(hex::encode(&key[..len as usize])))
    })?;

    db.create_scalar_function("enc_pbkdf2", 4, flags_nondeterministic(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let iterations = int_arg(ctx, 2)?.clamp(1, 10_000_000) as u32;
        let len = int_arg(ctx, 3)?;
        if len < 1 || len as usize > 1024 {
            return Ok(Value::Null);
        }
        let mut out = Zeroizing::new(vec![0u8; len as usize]);
        pbkdf2_hmac_sha256(&passphrase, &salt, iterations, &mut out);
        Ok(Value::Text(hex::encode(&out[..])))
    })?;

    db.create_scalar_function("enc_passphrase_strength", 1, flags(), |ctx| {
        let pass = text_arg(ctx, 0)?;
        Ok(Value::Text(passphrase_strength(&pass)))
    })?;

    db.create_scalar_function("enc_file_header", 1, flags_nondeterministic(), |ctx| {
        let path = text_arg(ctx, 0)?;
        Ok(match file_header(Path::new(&path)) {
            Some(json) => Value::Text(json),
            None => Value::Null,
        })
    })?;

    db.create_scalar_function("enc_shred", 1, flags_nondeterministic(), |ctx| {
        let path = text_arg(ctx, 0)?;
        Ok(match shred(Path::new(&path)) {
            Some(()) => Value::Integer(1),
            None => Value::Null,
        })
    })?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Passphrase strength
// ---------------------------------------------------------------------------

/// A clearly-labelled entropy estimate, not a zxcvbn-style guess auditor.
fn passphrase_strength(pass: &str) -> String {
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut symbol = false;
    let mut other = false;
    for c in pass.chars() {
        if c.is_ascii_lowercase() {
            lower = true;
        } else if c.is_ascii_uppercase() {
            upper = true;
        } else if c.is_ascii_digit() {
            digit = true;
        } else if c.is_ascii() {
            symbol = true;
        } else {
            other = true;
        }
    }
    let mut classes = 0;
    let mut pool = 0u32;
    for (present, size) in [
        (lower, 26),
        (upper, 26),
        (digit, 10),
        (symbol, 32),
        (other, 100),
    ] {
        if present {
            classes += 1;
            pool += size;
        }
    }
    // Estimate: each character usually adds log2(pool) bits, but a repeat of
    // the previous character or a run of consecutive code points adds far
    // less. This is a heuristic, so the level is advisory only.
    let mut entropy = 0f64;
    let mut prev: Option<char> = None;
    for c in pass.chars() {
        let bits = match prev {
            Some(p) if p == c => 1.0,
            Some(p) if (c as i64 - p as i64).abs() == 1 => 1.5,
            _ => (pool.max(2) as f64).log2(),
        };
        entropy += bits;
        prev = Some(c);
    }
    let level = if entropy < 28.0 {
        "weak"
    } else if entropy < 48.0 {
        "fair"
    } else if entropy < 72.0 {
        "strong"
    } else {
        "very strong"
    };
    serde_json::json!({
        "length": pass.chars().count(),
        "classes": classes,
        "pool": pool,
        "entropy_bits": (entropy * 10.0).round() / 10.0,
        "level": level,
        "note": "heuristic estimate; it does not check for dictionary words",
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// Encrypted-file header and secure erasure
// ---------------------------------------------------------------------------

/// Reads the header of a file written by `enc_file_encrypt`.
fn file_header(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0u8; FILE_HEADER_LEN];
    file.read_exact(&mut head).ok()?;
    if &head[..5] != b"SQEF1" {
        return None;
    }
    let size = file.metadata().ok()?.len();
    Some(
        serde_json::json!({
            "format": "SQEF1",
            "version": head[5],
            "salt_hex": hex::encode(&head[6..22]),
            "base_iv_hex": hex::encode(&head[22..38]),
            "file_size": size,
        })
        .to_string(),
    )
}

/// Overwrites the file with zeros, syncs, then deletes it.
///
/// This defeats plain undelete on rotating media; on SSDs and copy-on-write
/// filesystems the overwrite may land elsewhere, so it is best effort only.
fn shred(path: &Path) -> Option<()> {
    let len = std::fs::metadata(path).ok()?.len();
    {
        let mut file = OpenOptions::new().write(true).open(path).ok()?;
        let zeros = [0u8; 8192];
        let mut left = len;
        while left > 0 {
            let n = left.min(zeros.len() as u64) as usize;
            file.write_all(&zeros[..n]).ok()?;
            left -= n as u64;
        }
        file.sync_all().ok()?;
    }
    std::fs::remove_file(path).ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hkdf_matches_rfc5869_case1() {
        let ikm = [0x0bu8; 22];
        let salt: Vec<u8> = (0..=12).collect();
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        let out = hkdf_sha256(&ikm, &salt, &info, 42).unwrap();
        assert_eq!(
            hex::encode(out),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
        );
    }

    #[test]
    fn key_wrap_matches_rfc3394() {
        let kek = hex::decode("000102030405060708090A0B0C0D0E0F").unwrap();
        let key = hex::decode("00112233445566778899AABBCCDDEEFF").unwrap();
        let wrapped = kw_wrap(&kek, &key).unwrap();
        assert_eq!(
            hex::encode(&wrapped),
            "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"
        );
        assert_eq!(kw_unwrap(&kek, &wrapped).unwrap(), key);
        let mut tampered = wrapped.clone();
        tampered[3] ^= 1;
        assert!(kw_unwrap(&kek, &tampered).is_none());
    }

    #[test]
    fn aead_roundtrip_and_tamper() {
        let key = b"application key";
        let sealed = aead_encrypt(key, b"hello aead", b"header").unwrap();
        assert_eq!(
            aead_decrypt(key, &sealed, b"header").unwrap(),
            b"hello aead"
        );
        assert!(aead_decrypt(key, &sealed, b"other").is_none());
        assert!(aead_decrypt(b"wrong", &sealed, b"header").is_none());
        let mut tampered = sealed.clone();
        tampered[20] ^= 1;
        assert!(aead_decrypt(key, &tampered, b"header").is_none());
    }

    #[test]
    fn shamir_reconstructs_from_any_threshold() {
        let secret = b"master secret";
        let shares = shamir_split(secret, 5, 3).unwrap();
        for combo in [[0, 1, 2], [0, 3, 4], [2, 3, 4]] {
            let subset: Vec<_> = combo.iter().map(|&i| shares[i].clone()).collect();
            assert_eq!(shamir_combine(&subset).unwrap(), secret);
        }
        let two: Vec<_> = shares[..2].to_vec();
        assert_ne!(shamir_combine(&two).unwrap(), secret);
    }

    #[test]
    fn gf_inverse_is_inverse() {
        for a in 1..=255u8 {
            assert_eq!(gf_mul(a, gf_inv(a)), 1, "a={a}");
        }
    }
}
