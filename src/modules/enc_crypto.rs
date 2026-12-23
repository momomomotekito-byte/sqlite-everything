//! Authenticated page encryption for the encrypted VFS: key derivation,
//! AES-256-CTR and page MACs.
//!
//! A 64-byte master key is derived from a passphrase with PBKDF2-HMAC-SHA256
//! (100_000 iterations): the first 32 bytes are the AES-256 key, the last 32
//! bytes are the HMAC-SHA256 key.
//!
//! A page is encrypted with AES-256-CTR. The initial counter block is derived
//! from the page number alone: the big-endian `u32` page number occupies the
//! most significant 32 bits of the 128-bit counter, so every page owns
//! 2^96 counter blocks and pages can never share keystream. The HMAC tag
//! (truncated to 16 bytes, covering the page number and the ciphertext) is
//! prepended to the ciphertext, giving `tag || ciphertext`; decryption
//! verifies the tag in constant time before touching the ciphertext.

use aes::cipher::{KeyIvInit, StreamCipher};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{
    functions::{Context, FunctionFlags},
    types::{Value, ValueRef},
    Connection, Result,
};
use sha2::Sha256;
#[cfg(feature = "loadable")]
use std::os::raw::{c_char, c_int};

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
type HmacSha256 = Hmac<Sha256>;

/// PBKDF2 iteration count for [`derive_key`].
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// Length of a derived master key (32-byte AES key + 32-byte MAC key).
pub const MASTER_KEY_LEN: usize = 64;
/// AES-256 key length.
const AES_KEY_LEN: usize = 32;
/// Truncated HMAC tag length prepended to every ciphertext.
const TAG_LEN: usize = 16;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("enc_derive_key", 2, flags(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        Ok(hex::encode(derive_key(passphrase, salt)))
    })?;
    db.create_scalar_function("enc_encrypt_page", 3, flags(), |ctx| {
        let key = key_arg(ctx, 0)?;
        let page_no = page_arg(ctx, 1)?;
        let plaintext = bytes_arg(ctx, 2)?;
        Ok(hex::encode(encrypt_page(&key, page_no, plaintext)))
    })?;
    db.create_scalar_function("enc_decrypt_page", 3, flags(), |ctx| {
        let key = key_arg(ctx, 0)?;
        let page_no = page_arg(ctx, 1)?;
        let data_hex = text_arg(ctx, 2)?;
        let Ok(data) = hex::decode(data_hex.trim()) else {
            return Ok(None);
        };
        Ok(decrypt_page(&key, page_no, &data).map(|plaintext| {
            match String::from_utf8(plaintext) {
                Ok(text) => Value::Text(text),
                Err(e) => Value::Blob(e.into_bytes()),
            }
        }))
    })?;
    Ok(())
}

/// Extension entry point that registers this module's SQL functions on an
/// already open connection:
/// `select load_extension(dll, 'sqlite_everything_enc_crypto_init')`.
///
/// `lib.rs::init` does not call [`register`], so this gives tests (and hosts)
/// a way to install the `enc_*` scalars without a separate build.
#[cfg(feature = "loadable")]
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_crypto_init(
    db: *mut rusqlite::ffi::sqlite3,
    pz_err_msg: *mut *mut c_char,
    p_api: *mut rusqlite::ffi::sqlite3_api_routines,
) -> c_int {
    unsafe {
        Connection::extension_init2(db, pz_err_msg, p_api, |db| {
            register(&db)?;
            Ok(false)
        })
    }
}

/// PBKDF2-HMAC-SHA256 with [`PBKDF2_ITERATIONS`] iterations, producing the
/// 64-byte master key (AES key in `[..32]`, MAC key in `[32..]`).
pub fn derive_key(passphrase: &[u8], salt: &[u8]) -> [u8; MASTER_KEY_LEN] {
    let mut key = [0u8; MASTER_KEY_LEN];
    pbkdf2_hmac_sha256(passphrase, salt, PBKDF2_ITERATIONS, &mut key);
    key
}

/// Encrypt one page and authenticate the ciphertext.
///
/// Returns `tag || ciphertext`, where `tag` is the first 16 bytes of
/// HMAC-SHA256(MAC key, page_no || ciphertext).
pub fn encrypt_page(key: &[u8; MASTER_KEY_LEN], page_no: u32, plaintext: &[u8]) -> Vec<u8> {
    let (aes_key, mac_key) = split_key(key);
    let ciphertext = ctr_xor(aes_key, &page_iv(page_no), plaintext);
    let tag = page_tag(mac_key, page_no, &ciphertext);
    let mut out = Vec::with_capacity(TAG_LEN + ciphertext.len());
    out.extend_from_slice(&tag[..TAG_LEN]);
    out.extend_from_slice(&ciphertext);
    out
}

/// Verify and decrypt a page produced by [`encrypt_page`].
///
/// Returns `None` when the input is shorter than the tag, the tag does not
/// match (constant-time comparison), or the page number/key is wrong.
pub fn decrypt_page(key: &[u8; MASTER_KEY_LEN], page_no: u32, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < TAG_LEN {
        return None;
    }
    let (tag, ciphertext) = data.split_at(TAG_LEN);
    let (aes_key, mac_key) = split_key(key);
    let mut mac = HmacSha256::new_from_slice(mac_key).ok()?;
    mac.update(&page_no.to_be_bytes());
    mac.update(ciphertext);
    // `verify_slice` requires the full 32-byte output; the stored tag is the
    // left 16 bytes, compared in constant time by `verify_truncated_left`.
    if mac.verify_truncated_left(tag).is_err() {
        return None;
    }
    Some(ctr_xor(aes_key, &page_iv(page_no), ciphertext))
}

fn split_key(key: &[u8; MASTER_KEY_LEN]) -> (&[u8; AES_KEY_LEN], &[u8]) {
    // The array length is a compile-time constant, so both conversions hold.
    let aes_key = key[..AES_KEY_LEN].try_into().expect("32-byte AES key");
    (aes_key, &key[AES_KEY_LEN..])
}

/// Initial 128-bit counter block for a page: the page number in big-endian
/// byte order at the most significant end, zero elsewhere.
fn page_iv(page_no: u32) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..4].copy_from_slice(&page_no.to_be_bytes());
    iv
}

fn ctr_xor(key: &[u8; AES_KEY_LEN], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut cipher = Aes256Ctr::new(key.into(), iv.into());
    cipher.apply_keystream(&mut out);
    out
}

fn page_tag(mac_key: &[u8], page_no: u32, ciphertext: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key length");
    // The page number is authenticated as associated data, so a page cannot
    // be replayed as another page even though CTR itself ignores it.
    mac.update(&page_no.to_be_bytes());
    mac.update(ciphertext);
    mac.finalize().into_bytes().into()
}

#[cfg(test)]
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// PBKDF2-HMAC-SHA256 (RFC 8018) writing exactly `out.len()` bytes.
fn pbkdf2_hmac_sha256(passphrase: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    debug_assert!(iterations >= 1);
    for (block, chunk) in out.chunks_mut(32).enumerate() {
        let index = (block as u32) + 1;
        let mut mac = HmacSha256::new_from_slice(passphrase).expect("HMAC accepts any key length");
        mac.update(salt);
        mac.update(&index.to_be_bytes());
        let mut u: [u8; 32] = mac.finalize().into_bytes().into();
        let mut t = u;
        for _ in 1..iterations {
            let mut mac =
                HmacSha256::new_from_slice(passphrase).expect("HMAC accepts any key length");
            mac.update(&u);
            u = mac.finalize().into_bytes().into();
            for (acc, byte) in t.iter_mut().zip(u.iter()) {
                *acc ^= *byte;
            }
        }
        let n = chunk.len();
        chunk.copy_from_slice(&t[..n]);
    }
}

fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
}

fn bytes_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<&'a [u8]> {
    match ctx.get_raw(i) {
        ValueRef::Text(text) => Ok(text),
        ValueRef::Blob(blob) => Ok(blob),
        _ => Err(crate::util::err("expected a text or blob argument")),
    }
}

fn text_arg(ctx: &Context<'_>, i: usize) -> Result<String> {
    ctx.get::<Option<String>>(i)?
        .ok_or_else(|| crate::util::err("expected a text argument"))
}

fn key_arg(ctx: &Context<'_>, i: usize) -> Result<[u8; MASTER_KEY_LEN]> {
    let text = text_arg(ctx, i)?;
    let bytes = hex::decode(text.trim())
        .map_err(|e| crate::util::err(&format!("invalid key hex: {e}")))?;
    bytes.try_into().map_err(|v: Vec<u8>| {
        crate::util::err(&format!(
            "key must be {MASTER_KEY_LEN} bytes, got {}",
            v.len()
        ))
    })
}

fn page_arg(ctx: &Context<'_>, i: usize) -> Result<u32> {
    let n = crate::util::int(ctx, i)?;
    u32::try_from(n).map_err(|_| crate::util::err("page number must fit in a u32"))
}

// ---------------------------------------------------------------------------
// C ABI bridge
//
// `lib.rs::init` (outside this file) does not call `enc_crypto::register` yet,
// so `test/enc_crypto.py` cannot exercise the SQL wrappers through the DLL.
// These exports expose the same pure functions with a plain C ABI so the test
// can still validate the compiled library. They are thin wrappers: no logic
// lives here.
// ---------------------------------------------------------------------------

/// Writes the 64-byte derived key to `out`. Returns 0 on success, -1 on bad
/// arguments.
///
/// # Safety
/// `out` must point to at least 64 writable bytes; the input pointers must be
/// valid for their lengths (or null when the length is 0).
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_derive_key(
    passphrase: *const u8,
    passphrase_len: usize,
    salt: *const u8,
    salt_len: usize,
    out: *mut u8,
) -> i32 {
    if out.is_null() {
        return -1;
    }
    let Some(passphrase) = (unsafe { borrowed(passphrase, passphrase_len) }) else {
        return -1;
    };
    let Some(salt) = (unsafe { borrowed(salt, salt_len) }) else {
        return -1;
    };
    let key = derive_key(passphrase, salt);
    unsafe { std::ptr::copy_nonoverlapping(key.as_ptr(), out, key.len()) };
    0
}

/// Encrypts a page into `out`. Returns the number of bytes written, or -1 when
/// the output buffer is too small or an argument is invalid.
///
/// # Safety
/// `key` must point to 64 readable bytes; `data`/`out` must be valid for their
/// lengths (or null when the length is 0).
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_encrypt_page(
    key: *const u8,
    page_no: u32,
    data: *const u8,
    data_len: usize,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    let Some(key) = (unsafe { borrowed(key, MASTER_KEY_LEN) }) else {
        return -1;
    };
    let Ok(key) = <[u8; MASTER_KEY_LEN]>::try_from(key) else {
        return -1;
    };
    let Some(data) = (unsafe { borrowed(data, data_len) }) else {
        return -1;
    };
    let result = encrypt_page(&key, page_no, data);
    unsafe { copy_out(&result, out, out_cap) }
}

/// Verifies and decrypts a page into `out`. Returns the plaintext length, or
/// -1 on authentication failure, short input, or bad arguments.
///
/// # Safety
/// Same contract as [`sqlite_everything_enc_encrypt_page`].
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_decrypt_page(
    key: *const u8,
    page_no: u32,
    data: *const u8,
    data_len: usize,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    let Some(key) = (unsafe { borrowed(key, MASTER_KEY_LEN) }) else {
        return -1;
    };
    let Ok(key) = <[u8; MASTER_KEY_LEN]>::try_from(key) else {
        return -1;
    };
    let Some(data) = (unsafe { borrowed(data, data_len) }) else {
        return -1;
    };
    match decrypt_page(&key, page_no, data) {
        Some(plaintext) => unsafe { copy_out(&plaintext, out, out_cap) },
        None => -1,
    }
}

/// Raw AES-256-CTR XOR with an explicit 16-byte IV (test hook for known-answer
/// vectors). Returns the number of bytes written, or -1.
///
/// # Safety
/// `key` must point to 32 readable bytes and `iv` to 16; `data`/`out` must be
/// valid for their lengths (or null when the length is 0).
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_ctr_raw(
    key: *const u8,
    iv: *const u8,
    data: *const u8,
    data_len: usize,
    out: *mut u8,
    out_cap: usize,
) -> isize {
    let Some(key) = (unsafe { borrowed(key, AES_KEY_LEN) }) else {
        return -1;
    };
    let Ok(key) = <[u8; AES_KEY_LEN]>::try_from(key) else {
        return -1;
    };
    let Some(iv) = (unsafe { borrowed(iv, 16) }) else {
        return -1;
    };
    let Ok(iv) = <[u8; 16]>::try_from(iv) else {
        return -1;
    };
    let Some(data) = (unsafe { borrowed(data, data_len) }) else {
        return -1;
    };
    let result = ctr_xor(&key, &iv, data);
    unsafe { copy_out(&result, out, out_cap) }
}

/// # Safety
/// `ptr` must be valid for `len` bytes when non-null; `len == 0` is allowed
/// with a null pointer.
unsafe fn borrowed<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        Some(&[])
    } else if ptr.is_null() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(ptr, len) })
    }
}

/// # Safety
/// `out` must be valid for `cap` writable bytes when non-null.
unsafe fn copy_out(src: &[u8], out: *mut u8, cap: usize) -> isize {
    if src.is_empty() {
        return 0;
    }
    if out.is_null() || cap < src.len() {
        return -1;
    }
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), out, src.len()) };
    src.len() as isize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_bytes(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }

    #[test]
    fn nist_sp_800_38a_ctr_aes256_known_answer() {
        // NIST SP 800-38A, F.5.5 CTR-AES256.Encrypt.
        let key: [u8; 32] =
            hex_bytes("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
                .try_into()
                .unwrap();
        let iv: [u8; 16] = hex_bytes("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff")
            .try_into()
            .unwrap();
        let plaintext = hex_bytes(
            "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710",
        );
        let expected = hex_bytes(
            "601ec313775789a5b7a7f504bbf3d228f443e3ca4d62b59aca84e990cacaf5c52b0930daa23de94ce87017ba2d84988ddfc9c58db67aada613c2dd08457941a6",
        );
        assert_eq!(ctr_xor(&key, &iv, &plaintext), expected);
    }

    #[test]
    fn rfc4231_hmac_sha256_case_2() {
        // RFC 4231, Test Case 2.
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn pbkdf2_matches_known_vectors() {
        // Well-known PBKDF2-HMAC-SHA256 vectors ("password"/"salt").
        let mut out = [0u8; 32];
        pbkdf2_hmac_sha256(b"password", b"salt", 1, &mut out);
        assert_eq!(
            hex::encode(out),
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );
        pbkdf2_hmac_sha256(b"password", b"salt", 4096, &mut out);
        assert_eq!(
            hex::encode(out),
            "c5e478d59288c841aa530db6845c4c8d962893a001ce4e11a4963873aa98134a"
        );
    }

    #[test]
    fn key_is_split_and_derivation_is_stable() {
        let key = derive_key(b"correct horse battery staple", b"page salt");
        assert_eq!(key, derive_key(b"correct horse battery staple", b"page salt"));
        assert_ne!(key, derive_key(b"correct horse battery staple", b"other"));
        let (aes_key, mac_key) = split_key(&key);
        assert_eq!(aes_key, &key[..32]);
        assert_eq!(mac_key, &key[32..]);
    }

    #[test]
    fn roundtrip_various_lengths() {
        let key = derive_key(b"pass", b"salt");
        for page in [0u32, 1, 7, u32::MAX] {
            for len in [0usize, 1, 15, 16, 17, 31, 4096, 65536] {
                let plaintext: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
                let sealed = encrypt_page(&key, page, &plaintext);
                assert_eq!(sealed.len(), TAG_LEN + len);
                assert_eq!(decrypt_page(&key, page, &sealed), Some(plaintext));
            }
        }
    }

    #[test]
    fn tampering_wrong_page_and_wrong_key_fail() {
        let key = derive_key(b"pass", b"salt");
        let plaintext = b"page data that must stay intact";
        let sealed = encrypt_page(&key, 42, plaintext);
        for bit in 0..(sealed.len() * 8) {
            let mut bad = sealed.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(decrypt_page(&key, 42, &bad), None, "bit {bit}");
        }
        assert_eq!(decrypt_page(&key, 43, &sealed), None);
        let other = derive_key(b"other", b"salt");
        assert_eq!(decrypt_page(&other, 42, &sealed), None);
        assert_eq!(decrypt_page(&key, 42, &sealed[..TAG_LEN - 1]), None);
    }

    #[test]
    fn sql_wrappers_roundtrip() {
        let db = Connection::open_in_memory().unwrap();
        register(&db).unwrap();
        let key_hex: String = db
            .query_row("select enc_derive_key('pass', 'salt')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(key_hex.len(), MASTER_KEY_LEN * 2);
        let sealed: String = db
            .query_row(
                "select enc_encrypt_page(?1, 3, 'hello page')",
                [&key_hex],
                |r| r.get(0),
            )
            .unwrap();
        let opened: String = db
            .query_row(
                "select enc_decrypt_page(?1, 3, ?2)",
                [&key_hex, &sealed],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(opened, "hello page");
        let wrong_page: Option<String> = db
            .query_row(
                "select enc_decrypt_page(?1, 4, ?2)",
                [&key_hex, &sealed],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(wrong_page, None);
        let malformed: Option<String> = db
            .query_row(
                "select enc_decrypt_page(?1, 3, 'zz')",
                [&key_hex],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(malformed, None);
    }
}
