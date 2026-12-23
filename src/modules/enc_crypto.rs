//! Authenticated page encryption for the encrypted VFS: key derivation,
//! AES-256-CTR and page MACs.
//!
//! A 64-byte master key is derived from a passphrase with PBKDF2-HMAC-SHA256
//! (100_000 iterations): the first 32 bytes are the AES-256 key, the last 32
//! bytes are the HMAC-SHA256 key.
//!
//! A page is encrypted with AES-256-CTR under a fresh 16-byte random IV. The
//! stored form is `iv(16) || tag(16) || ciphertext`, where the HMAC-SHA256 tag
//! (truncated to 16 bytes) covers the page number, the IV and the ciphertext.
//! Because the IV is random per call, re-encrypting the same page never reuses
//! the CTR keystream, and the authenticated IV prevents an attacker from
//! swapping it. Decryption reads the IV from the input and verifies the tag in
//! constant time before touching the ciphertext.

use aes::cipher::{KeyIvInit, StreamCipher};
use argon2::{Algorithm, Argon2, Params, Version};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::{
    functions::{Context, FunctionFlags},
    types::{Value, ValueRef},
    Connection, Result,
};
use sha2::Sha256;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
#[cfg(feature = "loadable")]
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use zeroize::Zeroizing;

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
type HmacSha256 = Hmac<Sha256>;

/// PBKDF2 iteration count for [`derive_key`].
pub const PBKDF2_ITERATIONS: u32 = 100_000;
/// Length of a derived master key (32-byte AES key + 32-byte MAC key).
pub const MASTER_KEY_LEN: usize = 64;
/// AES-256 key length.
const AES_KEY_LEN: usize = 32;
/// Truncated HMAC tag length prepended to every page ciphertext.
const TAG_LEN: usize = 16;
/// Random per-page AES-CTR IV length (same size as a counter block).
const PAGE_IV_LEN: usize = IV_LEN;
/// Fixed overhead of an encrypted page: `iv || tag`.
const PAGE_OVERHEAD: usize = PAGE_IV_LEN + TAG_LEN;

// ---------------------------------------------------------------------------
// Generic authenticated encryption (`enc_seal` / `enc_open`)
// ---------------------------------------------------------------------------

/// Magic prefix of a sealed value: `SQES1`.
const SEAL_MAGIC: &[u8; 5] = b"SQES1";
/// Format version of a sealed value.
const SEAL_VERSION: u8 = 1;
/// Random salt length (feeds PBKDF2).
const SALT_LEN: usize = 16;
/// AES-CTR initial counter length.
const IV_LEN: usize = 16;
/// Full HMAC-SHA256 tag stored in a sealed value.
const SEAL_TAG_LEN: usize = 32;
/// `magic(5) | version(1) | salt(16) | iv(16) | tag(32)`.
const SEAL_HEADER_LEN: usize = 5 + 1 + SALT_LEN + IV_LEN + SEAL_TAG_LEN;

// ---------------------------------------------------------------------------
// Streaming file encryption (`enc_file_encrypt` / `enc_file_decrypt`)
// ---------------------------------------------------------------------------

/// Magic prefix of an encrypted file: `SQEF1`.
const FILE_MAGIC: &[u8; 5] = b"SQEF1";
/// Format version of an encrypted file.
const FILE_VERSION: u8 = 1;
/// `magic(5) | version(1) | salt(16) | base_iv(16)`.
const FILE_HEADER_LEN: usize = 5 + 1 + SALT_LEN + IV_LEN;
/// Per-chunk HMAC-SHA256 tag length.
const FILE_TAG_LEN: usize = 32;
/// Plaintext bytes per chunk.
const FILE_CHUNK_LEN: usize = 64 * 1024;
/// AES blocks consumed by one full chunk.
const FILE_CHUNK_BLOCKS: u128 = (FILE_CHUNK_LEN / 16) as u128;

/// Uniqueness counter for temporary file names.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("enc_derive_key", 2, flags(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let salt = bytes_arg(ctx, 1)?;
        let key = Zeroizing::new(derive_key(passphrase, salt));
        Ok(hex::encode(&key[..]))
    })?;
    db.create_scalar_function("enc_encrypt_page", 3, flags_nondeterministic(), |ctx| {
        let key = Zeroizing::new(key_arg(ctx, 0)?);
        let page_no = page_arg(ctx, 1)?;
        let plaintext = bytes_arg(ctx, 2)?;
        Ok(match encrypt_page(&key, page_no, plaintext) {
            Some(sealed) => Value::Text(hex::encode(sealed)),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("enc_decrypt_page", 3, flags(), |ctx| {
        let key = Zeroizing::new(key_arg(ctx, 0)?);
        let page_no = page_arg(ctx, 1)?;
        let data_hex = text_arg(ctx, 2)?;
        let Ok(data) = hex::decode(data_hex.trim()) else {
            return Ok(None);
        };
        Ok(
            decrypt_page(&key, page_no, &data).map(|plaintext| {
                match String::from_utf8(plaintext) {
                    Ok(text) => Value::Text(text),
                    Err(e) => Value::Blob(e.into_bytes()),
                }
            }),
        )
    })?;
    db.create_scalar_function("enc_seal", 2, flags_nondeterministic(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let plaintext = bytes_arg(ctx, 1)?;
        Ok(match seal(passphrase, plaintext) {
            Some(sealed) => Value::Blob(sealed),
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("enc_open", 2, flags_nondeterministic(), |ctx| {
        let passphrase = bytes_arg(ctx, 0)?;
        let sealed = bytes_arg(ctx, 1)?;
        Ok(match open(passphrase, sealed) {
            Some(plaintext) => match String::from_utf8(plaintext) {
                Ok(text) => Value::Text(text),
                Err(e) => Value::Blob(e.into_bytes()),
            },
            None => Value::Null,
        })
    })?;
    db.create_scalar_function("enc_file_encrypt", 3, flags_nondeterministic(), |ctx| {
        let input = text_arg(ctx, 0)?;
        let out = text_arg(ctx, 1)?;
        let passphrase = bytes_arg(ctx, 2)?;
        Ok(
            match file_encrypt(Path::new(&input), Path::new(&out), passphrase) {
                Some(()) => Value::Integer(1),
                None => Value::Null,
            },
        )
    })?;
    db.create_scalar_function("enc_file_decrypt", 3, flags_nondeterministic(), |ctx| {
        let input = text_arg(ctx, 0)?;
        let out = text_arg(ctx, 1)?;
        let passphrase = bytes_arg(ctx, 2)?;
        Ok(
            match file_decrypt(Path::new(&input), Path::new(&out), passphrase) {
                Some(()) => Value::Integer(1),
                None => Value::Null,
            },
        )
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
    let mut key = Zeroizing::new([0u8; MASTER_KEY_LEN]);
    pbkdf2_hmac_sha256(passphrase, salt, PBKDF2_ITERATIONS, &mut key[..]);
    *key
}

/// Derives the same 64-byte master key with Argon2id (parallelism 1).
///
/// `memory_kib` is the Argon2 memory cost in KiB and `iterations` the number of
/// passes. Both are clamped to what Argon2 accepts, so a malformed call cannot
/// fail on the cost parameters. AES uses `[..32]` and the MAC `[32..]`, exactly
/// like [`derive_key`].
///
/// The salt must be at least Argon2's 8-byte minimum (the VFS always passes a
/// 16-byte salt). If the salt is too short the derivation fails and an
/// all-zero key is returned; callers must treat that as an error rather than
/// using it.
pub fn derive_key_argon2(
    passphrase: &[u8],
    salt: &[u8],
    memory_kib: u32,
    iterations: u32,
) -> [u8; MASTER_KEY_LEN] {
    let mut key = Zeroizing::new([0u8; MASTER_KEY_LEN]);
    // Parallelism is fixed at 1; memory needs at least 8 KiB per lane and the
    // pass count at least 1.
    let memory = memory_kib.max(Params::MIN_M_COST);
    let passes = iterations.max(Params::MIN_T_COST);
    let params = match Params::new(memory, passes, 1, Some(MASTER_KEY_LEN)) {
        Ok(params) => params,
        // Unreachable: the values above are the only constraints and they hold.
        Err(_) => return [0u8; MASTER_KEY_LEN],
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    if argon2
        .hash_password_into(passphrase, salt, &mut key[..])
        .is_err()
    {
        return [0u8; MASTER_KEY_LEN];
    }
    *key
}

// ---------------------------------------------------------------------------
// OS CSPRNG
// ---------------------------------------------------------------------------

/// Fills `out` from the OS CSPRNG. Returns `false` when no randomness source is
/// available; callers must then refuse to produce output.
pub(crate) fn fill_random(out: &mut [u8]) -> bool {
    if out.is_empty() {
        return true;
    }
    platform_random(out)
}

#[cfg(windows)]
fn platform_random(out: &mut [u8]) -> bool {
    #[link(name = "bcrypt")]
    extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut core::ffi::c_void,
            buffer: *mut u8,
            len: u32,
            flags: u32,
        ) -> i32;
    }
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG: let BCrypt pick its own RNG algorithm.
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let mut filled = 0usize;
    while filled < out.len() {
        let want = (out.len() - filled).min(u32::MAX as usize);
        // SAFETY: `out[filled..]` is a valid writable buffer of `want` bytes and
        // a null algorithm handle is allowed with the system-preferred RNG.
        let status = unsafe {
            BCryptGenRandom(
                core::ptr::null_mut(),
                out[filled..].as_mut_ptr(),
                want as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return false;
        }
        filled += want;
    }
    true
}

#[cfg(unix)]
fn platform_random(out: &mut [u8]) -> bool {
    match File::open("/dev/urandom") {
        Ok(mut source) => source.read_exact(out).is_ok(),
        Err(_) => false,
    }
}

#[cfg(not(any(windows, unix)))]
fn platform_random(_out: &mut [u8]) -> bool {
    false
}

// ---------------------------------------------------------------------------
// Sealed values
// ---------------------------------------------------------------------------

/// Encrypts `plaintext` into a self-describing sealed blob.
///
/// Layout: `SQES1 | version | salt(16) | iv(16) | tag(32) | ciphertext`.
/// The key is [`derive_key`] (64 bytes): AES-256-CTR uses its first half and
/// HMAC-SHA256 its second half over `magic | version | salt | iv | ciphertext`.
/// Returns `None` when the CSPRNG is unavailable.
pub fn seal(passphrase: &[u8], plaintext: &[u8]) -> Option<Vec<u8>> {
    let mut salt = [0u8; SALT_LEN];
    let mut iv = [0u8; IV_LEN];
    if !fill_random(&mut salt) || !fill_random(&mut iv) {
        return None;
    }
    let key = Zeroizing::new(derive_key(passphrase, &salt));
    let (aes_key, mac_key) = split_key(&key);
    let ciphertext = ctr_xor(aes_key, &iv, plaintext);
    let tag = seal_tag(mac_key, &salt, &iv, &ciphertext);
    let mut out = Vec::with_capacity(SEAL_HEADER_LEN + ciphertext.len());
    out.extend_from_slice(SEAL_MAGIC);
    out.push(SEAL_VERSION);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&tag);
    out.extend_from_slice(&ciphertext);
    Some(out)
}

/// Verifies and decrypts a blob produced by [`seal`].
///
/// Returns `None` for a malformed header, a wrong passphrase, or any
/// modification/truncation of the authenticated bytes.
pub fn open(passphrase: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < SEAL_HEADER_LEN {
        return None;
    }
    if &sealed[..SEAL_MAGIC.len()] != SEAL_MAGIC || sealed[SEAL_MAGIC.len()] != SEAL_VERSION {
        return None;
    }
    let salt = &sealed[6..6 + SALT_LEN];
    let iv: [u8; IV_LEN] = sealed[6 + SALT_LEN..6 + SALT_LEN + IV_LEN]
        .try_into()
        .ok()?;
    let tag = &sealed[SEAL_HEADER_LEN - SEAL_TAG_LEN..SEAL_HEADER_LEN];
    let ciphertext = &sealed[SEAL_HEADER_LEN..];
    let key = Zeroizing::new(derive_key(passphrase, salt));
    let (aes_key, mac_key) = split_key(&key);
    let mut mac = HmacSha256::new_from_slice(mac_key).ok()?;
    mac.update(SEAL_MAGIC);
    mac.update(&[SEAL_VERSION]);
    mac.update(salt);
    mac.update(&iv);
    mac.update(ciphertext);
    // Constant-time comparison of the full 32-byte tag.
    mac.verify_slice(tag).ok()?;
    Some(ctr_xor(aes_key, &iv, ciphertext))
}

fn seal_tag(mac_key: &[u8], salt: &[u8], iv: &[u8], ciphertext: &[u8]) -> [u8; SEAL_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key length");
    mac.update(SEAL_MAGIC);
    mac.update(&[SEAL_VERSION]);
    mac.update(salt);
    mac.update(iv);
    mac.update(ciphertext);
    mac.finalize().into_bytes().into()
}

// ---------------------------------------------------------------------------
// Streaming file encryption
// ---------------------------------------------------------------------------

/// Encrypts the file at `input` to `out` chunk by chunk.
///
/// Header: `SQEF1 | version | salt(16) | base_iv(16)`. Every data chunk is up to
/// [`FILE_CHUNK_LEN`] plaintext bytes, stored as `tag(32) | ciphertext`, and the
/// stream ends with an authenticated empty sentinel chunk. The chunk IV is
/// `base_iv` advanced by the chunk's starting AES block, so chunks never share
/// keystream. Output is written to a temporary file in `out`'s directory and
/// renamed into place only after every chunk succeeds; on failure the temporary
/// file is removed and `out` is left untouched. Returns `None` on any error.
pub fn file_encrypt(input: &Path, out: &Path, passphrase: &[u8]) -> Option<()> {
    let mut reader = File::open(input).ok()?;
    let mut salt = [0u8; SALT_LEN];
    let mut base_iv = [0u8; IV_LEN];
    if !fill_random(&mut salt) || !fill_random(&mut base_iv) {
        return None;
    }
    let key = Zeroizing::new(derive_key(passphrase, &salt));
    let (aes_key, mac_key) = split_key(&key);
    let (tmp, mut writer) = create_temp(out)?;
    let result = (|| -> Option<()> {
        writer.write_all(FILE_MAGIC).ok()?;
        writer.write_all(&[FILE_VERSION]).ok()?;
        writer.write_all(&salt).ok()?;
        writer.write_all(&base_iv).ok()?;
        let mut buf = vec![0u8; FILE_CHUNK_LEN];
        let mut index = 0u64;
        loop {
            let n = read_chunk(&mut reader, &mut buf).ok()?;
            if n == 0 {
                break;
            }
            let iv = chunk_iv(&base_iv, index);
            let ciphertext = ctr_xor(aes_key, &iv, &buf[..n]);
            let tag = chunk_tag(mac_key, &base_iv, index, &ciphertext);
            writer.write_all(&tag).ok()?;
            writer.write_all(&ciphertext).ok()?;
            index = index.checked_add(1)?;
        }
        // Sentinel: an authenticated empty chunk that fixes the stream length,
        // so removing whole trailing chunks is detected as well.
        let tag = chunk_tag(mac_key, &base_iv, index, &[]);
        writer.write_all(&tag).ok()?;
        writer.flush().ok()?;
        Some(())
    })();
    if result.is_none() {
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    drop(writer);
    if std::fs::rename(&tmp, out).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

/// Verifies and decrypts a file produced by [`file_encrypt`] into `out`.
///
/// Every chunk tag is verified before its plaintext is written to the temporary
/// file; `out` is only replaced after the whole stream validates. Returns
/// `None` for a bad header, wrong passphrase, tampering, or truncation.
pub fn file_decrypt(input: &Path, out: &Path, passphrase: &[u8]) -> Option<()> {
    let mut reader = File::open(input).ok()?;
    let total = reader.metadata().ok()?.len();
    if total < FILE_HEADER_LEN as u64 {
        return None;
    }
    let mut header = [0u8; FILE_HEADER_LEN];
    reader.read_exact(&mut header).ok()?;
    if &header[..FILE_MAGIC.len()] != FILE_MAGIC || header[FILE_MAGIC.len()] != FILE_VERSION {
        return None;
    }
    let salt = &header[6..6 + SALT_LEN];
    let base_iv: [u8; IV_LEN] = header[6 + SALT_LEN..FILE_HEADER_LEN].try_into().ok()?;
    let key = Zeroizing::new(derive_key(passphrase, salt));
    let (aes_key, mac_key) = split_key(&key);
    let (tmp, mut writer) = create_temp(out)?;
    let result = (|| -> Option<()> {
        let mut remaining = total - FILE_HEADER_LEN as u64;
        let mut index = 0u64;
        let mut saw_sentinel = false;
        while remaining > 0 {
            if remaining == FILE_TAG_LEN as u64 {
                // Sentinel chunk: empty ciphertext at the current index.
                let mut tag = [0u8; FILE_TAG_LEN];
                reader.read_exact(&mut tag).ok()?;
                if !verify_chunk_tag(mac_key, &base_iv, index, &tag, &[]) {
                    return None;
                }
                saw_sentinel = true;
                break;
            }
            if remaining <= (2 * FILE_TAG_LEN) as u64 {
                return None;
            }
            let ciphertext_len = if remaining > (FILE_CHUNK_LEN + 2 * FILE_TAG_LEN) as u64 {
                FILE_CHUNK_LEN
            } else {
                // The final data chunk is followed by the sentinel.
                (remaining - (2 * FILE_TAG_LEN) as u64) as usize
            };
            if ciphertext_len == 0 || ciphertext_len > FILE_CHUNK_LEN {
                return None;
            }
            let mut tag = [0u8; FILE_TAG_LEN];
            reader.read_exact(&mut tag).ok()?;
            let mut ciphertext = vec![0u8; ciphertext_len];
            reader.read_exact(&mut ciphertext).ok()?;
            if !verify_chunk_tag(mac_key, &base_iv, index, &tag, &ciphertext) {
                return None;
            }
            let iv = chunk_iv(&base_iv, index);
            let plaintext = ctr_xor(aes_key, &iv, &ciphertext);
            writer.write_all(&plaintext).ok()?;
            index = index.checked_add(1)?;
            remaining -= (FILE_TAG_LEN + ciphertext_len) as u64;
        }
        if !saw_sentinel {
            return None;
        }
        writer.flush().ok()?;
        Some(())
    })();
    if result.is_none() {
        drop(writer);
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    drop(writer);
    if std::fs::rename(&tmp, out).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    Some(())
}

/// Per-chunk IV: `base_iv` advanced by the chunk's starting AES block. This is
/// what "advance by chunk number" has to mean to avoid keystream reuse, since a
/// full chunk consumes [`FILE_CHUNK_BLOCKS`] counter blocks.
fn chunk_iv(base_iv: &[u8; IV_LEN], index: u64) -> [u8; IV_LEN] {
    let base = u128::from_be_bytes(*base_iv);
    let advance = FILE_CHUNK_BLOCKS.wrapping_mul(index as u128);
    base.wrapping_add(advance).to_be_bytes()
}

fn chunk_tag(
    mac_key: &[u8],
    base_iv: &[u8; IV_LEN],
    index: u64,
    ciphertext: &[u8],
) -> [u8; FILE_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key length");
    mac.update(base_iv);
    mac.update(&index.to_be_bytes());
    mac.update(ciphertext);
    mac.finalize().into_bytes().into()
}

fn verify_chunk_tag(
    mac_key: &[u8],
    base_iv: &[u8; IV_LEN],
    index: u64,
    tag: &[u8],
    ciphertext: &[u8],
) -> bool {
    let mut mac = match HmacSha256::new_from_slice(mac_key) {
        Ok(mac) => mac,
        Err(_) => return false,
    };
    mac.update(base_iv);
    mac.update(&index.to_be_bytes());
    mac.update(ciphertext);
    mac.verify_slice(tag).is_ok()
}

/// Reads until `buf` is full or EOF, returning the number of bytes read.
fn read_chunk(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Creates a unique temporary file next to `out` so the final rename stays on
/// one filesystem (and is atomic on POSIX).
///
/// On Unix the file is created with mode `0o600` (owner read/write only): the
/// temporary file of [`file_decrypt`] holds plaintext, so it must not be
/// readable by other users even before the final rename.
fn create_temp(out: &Path) -> Option<(PathBuf, File)> {
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let name = out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".to_string());
    for _ in 0..100 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{name}.tmp-{}-{counter}", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // The mode is subject to the process umask, which can only clear
            // bits, so the result is never more permissive than 0o600.
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Some((path, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Encrypt one page and authenticate the IV and ciphertext.
///
/// Returns `iv(16) || tag(16) || ciphertext`, where `iv` is a fresh random
/// AES-CTR IV and `tag` is the first 16 bytes of
/// HMAC-SHA256(MAC key, page_no || iv || ciphertext). Returns `None` when the
/// OS CSPRNG is unavailable (no IV, no output).
pub fn encrypt_page(key: &[u8; MASTER_KEY_LEN], page_no: u32, plaintext: &[u8]) -> Option<Vec<u8>> {
    let (aes_key, mac_key) = split_key(key);
    let mut iv = [0u8; PAGE_IV_LEN];
    if !fill_random(&mut iv) {
        return None;
    }
    let ciphertext = ctr_xor(aes_key, &iv, plaintext);
    let tag = page_tag(mac_key, page_no, &iv, &ciphertext);
    let mut out = Vec::with_capacity(PAGE_OVERHEAD + ciphertext.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&tag[..TAG_LEN]);
    out.extend_from_slice(&ciphertext);
    Some(out)
}

/// Verify and decrypt a page produced by [`encrypt_page`].
///
/// The IV is read from the input; returns `None` when the input is shorter than
/// the fixed overhead, the tag does not match (constant-time comparison), or
/// the page number/key is wrong.
pub fn decrypt_page(key: &[u8; MASTER_KEY_LEN], page_no: u32, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < PAGE_OVERHEAD {
        return None;
    }
    let (iv, rest) = data.split_at(PAGE_IV_LEN);
    let iv: [u8; PAGE_IV_LEN] = iv.try_into().ok()?;
    let (tag, ciphertext) = rest.split_at(TAG_LEN);
    let (aes_key, mac_key) = split_key(key);
    let mut mac = HmacSha256::new_from_slice(mac_key).ok()?;
    mac.update(&page_no.to_be_bytes());
    mac.update(&iv);
    mac.update(ciphertext);
    // `verify_slice` requires the full 32-byte output; the stored tag is the
    // left 16 bytes, compared in constant time by `verify_truncated_left`.
    if mac.verify_truncated_left(tag).is_err() {
        return None;
    }
    Some(ctr_xor(aes_key, &iv, ciphertext))
}

fn split_key(key: &[u8; MASTER_KEY_LEN]) -> (&[u8; AES_KEY_LEN], &[u8]) {
    // The array length is a compile-time constant, so both conversions hold.
    let aes_key = key[..AES_KEY_LEN].try_into().expect("32-byte AES key");
    (aes_key, &key[AES_KEY_LEN..])
}

fn ctr_xor(key: &[u8; AES_KEY_LEN], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let mut out = data.to_vec();
    let mut cipher = Aes256Ctr::new(key.into(), iv.into());
    cipher.apply_keystream(&mut out);
    out
}

fn page_tag(mac_key: &[u8], page_no: u32, iv: &[u8; PAGE_IV_LEN], ciphertext: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key length");
    // The page number and IV are authenticated as associated data, so a page
    // cannot be replayed as another page and the IV cannot be swapped even
    // though CTR itself ignores both.
    mac.update(&page_no.to_be_bytes());
    mac.update(iv);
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
///
/// The per-block intermediates `u` and `t` hold key material, so they are
/// wrapped in [`Zeroizing`] and wiped when the block finishes.
pub(crate) fn pbkdf2_hmac_sha256(passphrase: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    debug_assert!(iterations >= 1);
    for (block, chunk) in out.chunks_mut(32).enumerate() {
        let index = (block as u32) + 1;
        let mut mac = HmacSha256::new_from_slice(passphrase).expect("HMAC accepts any key length");
        mac.update(salt);
        mac.update(&index.to_be_bytes());
        let mut u: Zeroizing<[u8; 32]> = Zeroizing::new(mac.finalize().into_bytes().into());
        let mut t: Zeroizing<[u8; 32]> = Zeroizing::new(*u);
        for _ in 1..iterations {
            let mut mac =
                HmacSha256::new_from_slice(passphrase).expect("HMAC accepts any key length");
            mac.update(&u[..]);
            *u = mac.finalize().into_bytes().into();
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

/// Flags for functions that read the CSPRNG or the filesystem, so SQLite must
/// not treat them as deterministic.
fn flags_nondeterministic() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8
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
    // The hex text and the decoded bytes are key material: wipe them on drop.
    let text = Zeroizing::new(text_arg(ctx, i)?);
    let bytes = Zeroizing::new(
        hex::decode(text.trim()).map_err(|e| crate::util::err(&format!("invalid key hex: {e}")))?,
    );
    if bytes.len() != MASTER_KEY_LEN {
        return Err(crate::util::err(&format!(
            "key must be {MASTER_KEY_LEN} bytes, got {}",
            bytes.len()
        )));
    }
    let mut key = [0u8; MASTER_KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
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
    let key = Zeroizing::new(derive_key(passphrase, salt));
    unsafe { std::ptr::copy_nonoverlapping(key.as_ptr(), out, key.len()) };
    0
}

/// Argon2id variant of [`sqlite_everything_enc_derive_key`]: writes the 64-byte
/// derived key to `out`. Returns 0 on success, -1 on bad arguments (including a
/// salt shorter than Argon2's 8-byte minimum).
///
/// # Safety
/// `out` must point to at least 64 writable bytes; the input pointers must be
/// valid for their lengths (or null when the length is 0).
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_derive_key_argon2(
    passphrase: *const u8,
    passphrase_len: usize,
    salt: *const u8,
    salt_len: usize,
    memory_kib: u32,
    iterations: u32,
    out: *mut u8,
) -> i32 {
    if out.is_null() || salt_len < argon2::MIN_SALT_LEN {
        return -1;
    }
    let Some(passphrase) = (unsafe { borrowed(passphrase, passphrase_len) }) else {
        return -1;
    };
    let Some(salt) = (unsafe { borrowed(salt, salt_len) }) else {
        return -1;
    };
    let key = Zeroizing::new(derive_key_argon2(passphrase, salt, memory_kib, iterations));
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
    let key = Zeroizing::new(key);
    let Some(data) = (unsafe { borrowed(data, data_len) }) else {
        return -1;
    };
    match encrypt_page(&key, page_no, data) {
        Some(result) => unsafe { copy_out(&result, out, out_cap) },
        None => -1,
    }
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
    let key = Zeroizing::new(key);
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
        assert_eq!(
            key,
            derive_key(b"correct horse battery staple", b"page salt")
        );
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
                let sealed = encrypt_page(&key, page, &plaintext).unwrap();
                assert_eq!(sealed.len(), PAGE_OVERHEAD + len);
                assert_eq!(decrypt_page(&key, page, &sealed), Some(plaintext));
            }
        }
    }

    #[test]
    fn fresh_iv_makes_encryption_nondeterministic() {
        let key = derive_key(b"pass", b"salt");
        let plaintext = b"same page, encrypted twice";
        let a = encrypt_page(&key, 10, plaintext).unwrap();
        let b = encrypt_page(&key, 10, plaintext).unwrap();
        // A deterministic IV would reuse the CTR keystream; the IVs and the
        // ciphertexts must both differ.
        assert_ne!(&a[..PAGE_IV_LEN], &b[..PAGE_IV_LEN], "IV reused");
        assert_ne!(&a[PAGE_OVERHEAD..], &b[PAGE_OVERHEAD..], "keystream reused");
        assert_eq!(decrypt_page(&key, 10, &a), Some(plaintext.to_vec()));
        assert_eq!(decrypt_page(&key, 10, &b), Some(plaintext.to_vec()));
    }

    #[test]
    fn tampering_wrong_page_and_wrong_key_fail() {
        let key = derive_key(b"pass", b"salt");
        let plaintext = b"page data that must stay intact";
        let sealed = encrypt_page(&key, 42, plaintext).unwrap();
        for bit in 0..(sealed.len() * 8) {
            let mut bad = sealed.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(decrypt_page(&key, 42, &bad), None, "bit {bit}");
        }
        assert_eq!(decrypt_page(&key, 43, &sealed), None);
        let other = derive_key(b"other", b"salt");
        assert_eq!(decrypt_page(&other, 42, &sealed), None);
        assert_eq!(decrypt_page(&key, 42, &sealed[..PAGE_OVERHEAD - 1]), None);
    }

    #[cfg(unix)]
    #[test]
    fn temp_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "enc-crypto-perm-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, file) = create_temp(&dir.join("out")).unwrap();
        drop(file);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        // No group/other access, whatever the umask cleared.
        assert_eq!(mode & 0o077, 0, "mode {mode:o}");
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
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
            .query_row("select enc_decrypt_page(?1, 3, 'zz')", [&key_hex], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(malformed, None);
    }
}
