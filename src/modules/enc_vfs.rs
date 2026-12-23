//! Encrypted VFS (`enc`): page-level encryption for SQLite database files.
//!
//! This implements the v1 design in `docs/design/encryption.md` on top of the
//! primitives in [`crate::modules::enc_crypto`]:
//!
//! * a 4096-byte page with a 96-byte reserved trailer (IV + HMAC tag + file
//!   header), AES-256-CTR for confidentiality and HMAC-SHA256 for integrity;
//! * the header lives in the reserve of page 1 and carries the PBKDF2 salt;
//! * rollback journals, sub-journals and temporary files are encrypted with a
//!   CTR stream cipher behind a 64-byte plaintext prefix;
//! * WAL is supported: the `-wal` file is a stream file encrypted like the
//!   rollback journal, and the `-shm` shared-memory methods are delegated to
//!   the wrapped VFS (`xShmMap`/`xShmLock`/`xShmBarrier`/`xShmUnmap`).
//!
//! The VFS is registered as `enc` (non-default) and wraps the platform default
//! VFS. The key is taken from the `key=` URI parameter
//! (`file:db.sqlite?vfs=enc&key=secret`) with `SQLITE_ENC_KEY` as fallback.

use std::collections::HashMap;
use std::ffi::CStr;
use std::fs;
use std::io::{Read, Write};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use hmac::{Hmac, KeyInit, Mac};
use rusqlite::ffi::{
    self, sqlite3_file, sqlite3_int64, sqlite3_io_methods, sqlite3_vfs, SQLITE_OK,
};
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags};
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::modules::enc_crypto;

type Aes256Ctr = ctr::Ctr128BE<aes::Aes256>;
type HmacSha256 = Hmac<Sha256>;

// ---------------------------------------------------------------------------
// Format constants
// ---------------------------------------------------------------------------

/// Physical/logical page size (v1 is fixed at 4096).
const PAGE_SIZE: usize = 4096;
/// Bytes of each page reserved for the codec (IV, tag, header).
const RESERVE: usize = 96;
/// Encrypted payload length: exactly 250 AES blocks.
const PAYLOAD: usize = PAGE_SIZE - RESERVE; // 4000
/// Offset of the 48-byte file header inside the reserve (page 1 only).
const HEADER_OFF: usize = PAYLOAD; // 4000
const HEADER_LEN: usize = 48;
/// Offset of the 16-byte CTR IV inside the reserve.
const IV_OFF: usize = HEADER_OFF + HEADER_LEN; // 4048
/// Offset of the 32-byte HMAC tag inside the reserve.
const TAG_OFF: usize = IV_OFF + 16; // 4064

// Header layout (48 bytes, little endian):
//   [0..8]   magic "SQE1ENCR"
//   [8..10]  format version
//   [10..12] flags (bit 0: 16-byte tags)
//   [12]     KDF id (1 = PBKDF2-HMAC-SHA256, 2 = Argon2id)
//   [13]     cipher id (1 = AES-256-CTR)
//   [16..20] KDF iterations (PBKDF2 block count or Argon2 passes)
//   [20..36] 16-byte KDF salt
//   [36..40] Argon2id memory cost in KiB (0 for PBKDF2)
//   [44..48] CRC32 of bytes [0..44]

const MAGIC: &[u8; 8] = b"SQE1ENCR";
const FORMAT_VERSION: u16 = 1;
const KDF_ID_PBKDF2_SHA256: u8 = 1;
const KDF_ID_ARGON2ID: u8 = 2;
const CIPHER_ID_AES256_CTR: u8 = 1;
/// Lower bound accepted from (and applied to) the header iteration count.
const MIN_ITERATIONS: u32 = 100_000;
/// Upper bound for the header iteration count. Values above this are clamped
/// so a malicious header cannot make opening a file arbitrarily slow.
const MAX_ITERATIONS: u32 = 1_000_000;
/// Argon2id memory-cost bounds in KiB (8 MiB ..= 1 GiB), clamped on load so a
/// malicious header cannot exhaust memory or make opening arbitrarily slow.
const MIN_ARGON2_MEMORY_KIB: u32 = 8 * 1024;
const MAX_ARGON2_MEMORY_KIB: u32 = 1024 * 1024;
/// Argon2id pass-count bounds.
const MIN_ARGON2_ITERATIONS: u32 = 1;
const MAX_ARGON2_ITERATIONS: u32 = 10;
/// Argon2id parameters written into new headers (64 MiB, 3 passes).
const DEFAULT_ARGON2_MEMORY_KIB: u32 = 64 * 1024;
const DEFAULT_ARGON2_ITERATIONS: u32 = 3;

/// Plaintext prefix of an encrypted stream file (journal/temp).
const STREAM_PREFIX: usize = 64;
const STREAM_MAGIC: &[u8; 8] = b"SQE1JRNL";
const STREAM_NONCE_OFF: usize = 12;
const STREAM_NONCE_LEN: usize = 16;
/// Domain-separation salt for journal/temp stream keys.
const STREAM_KDF_SALT: &[u8] = b"SQE1 stream key v1";

/// Name the VFS is registered under.
static VFS_NAME: &[u8] = b"enc\0";

/// `SQLITE_FCNTL_PAGE_SIZE` (value 17). The bundled bindgen output omits it,
/// so mirror the stable public value from `sqlite3.h`.
const SQLITE_FCNTL_PAGE_SIZE: c_int = 17;

// ---------------------------------------------------------------------------
// Key sources and keyring
// ---------------------------------------------------------------------------

/// How the user supplied the key: a passphrase or a raw 64-byte master key.
#[derive(Clone)]
enum KeySource {
    Passphrase(Vec<u8>),
    Raw([u8; enc_crypto::MASTER_KEY_LEN]),
}

impl Drop for KeySource {
    fn drop(&mut self) {
        // Wipe the key material. `zeroize` uses volatile writes so the
        // compiler cannot elide the wipe as a dead store.
        match self {
            KeySource::Passphrase(bytes) => bytes.zeroize(),
            KeySource::Raw(key) => key.zeroize(),
        }
    }
}

/// Clamps the KDF cost parameters from a header into their safe ranges.
///
/// A tiny value would weaken the KDF and a huge one turns opening a file into a
/// denial of service, so both ends are bounded. PBKDF2 ignores the memory cost
/// (it is always stored as 0).
fn clamp_kdf_params(kdf_id: u8, iterations: u32, memory_kib: u32) -> (u32, u32) {
    if kdf_id == KDF_ID_ARGON2ID {
        (
            iterations.clamp(MIN_ARGON2_ITERATIONS, MAX_ARGON2_ITERATIONS),
            memory_kib.clamp(MIN_ARGON2_MEMORY_KIB, MAX_ARGON2_MEMORY_KIB),
        )
    } else {
        (iterations.clamp(MIN_ITERATIONS, MAX_ITERATIONS), 0)
    }
}

impl KeySource {
    /// Derives the 64-byte master key for the given KDF id and cost
    /// parameters. `iterations`/`memory_kib` come from the file header for
    /// database pages (already clamped) and are fixed constants for the
    /// journal/temp stream key, which has no header of its own.
    fn derive(
        &self,
        salt: &[u8],
        kdf_id: u8,
        iterations: u32,
        memory_kib: u32,
    ) -> [u8; enc_crypto::MASTER_KEY_LEN] {
        match self {
            KeySource::Passphrase(pass) => {
                let (iterations, memory_kib) =
                    clamp_kdf_params(kdf_id, iterations, memory_kib);
                if kdf_id == KDF_ID_ARGON2ID {
                    enc_crypto::derive_key_argon2(pass, salt, memory_kib, iterations)
                } else {
                    let mut key = Zeroizing::new([0u8; enc_crypto::MASTER_KEY_LEN]);
                    pbkdf2_hmac_sha256(pass, salt, iterations, &mut key[..]);
                    *key
                }
            }
            KeySource::Raw(key) => *key,
        }
    }
}

/// PBKDF2-HMAC-SHA256 (RFC 8018) writing exactly `out.len()` bytes.
///
/// This mirrors `enc_crypto::pbkdf2_hmac_sha256` but takes the iteration count
/// as an argument, so the count stored in a file header can actually be used.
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

struct KeyRing {
    entries: HashMap<String, KeySource>,
    last: Option<KeySource>,
}

fn keyring() -> &'static Mutex<KeyRing> {
    static KEYRING: OnceLock<Mutex<KeyRing>> = OnceLock::new();
    KEYRING.get_or_init(|| {
        Mutex::new(KeyRing {
            entries: HashMap::new(),
            last: None,
        })
    })
}

fn keyring_insert(path: &str, source: KeySource) {
    let mut ring = match keyring().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    ring.entries.insert(normalize_path(path), source.clone());
    ring.last = Some(source);
}

/// Key source for a stream file (journal/temp/sub-journal).
///
/// The environment variable is only consulted when the keyring is completely
/// empty. Once any database has registered a key, the keyring is authoritative:
/// silently using `SQLITE_ENC_KEY` for a file that belongs to a different
/// database would encrypt it with the wrong key (and make recovery garbage).
fn stream_key_source(path: &str) -> Option<KeySource> {
    let ring = match keyring().lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if ring.entries.is_empty() {
        return env_key().map(|text| parse_key(&text));
    }
    lookup_in_ring(&ring, path)
}

/// Finds the key for a file. Journal/sub-journal names are the main database
/// path plus a suffix, so a longest-prefix match is used, but only when the
/// remainder is a real path boundary (a separator or a known SQLite suffix).
/// This keeps `db` from matching `db2` or `db-evil`.
///
/// The "most recently used key" fallback exists for anonymous temporary files,
/// which have no relationship to any database path. It is only applied when a
/// single database is known: with several databases open there is no way to
/// tell which one a random temp name belongs to, and guessing would silently
/// encrypt a file with the wrong key.
fn lookup_in_ring(ring: &KeyRing, path: &str) -> Option<KeySource> {
    let needle = normalize_path(path);
    if let Some(source) = ring.entries.get(&needle) {
        return Some(source.clone());
    }
    let mut best: Option<(&String, &KeySource)> = None;
    for (name, source) in &ring.entries {
        let Some(rest) = needle.strip_prefix(name.as_str()) else {
            continue;
        };
        if !is_key_suffix(rest) {
            continue;
        }
        if best.is_none_or(|(current, _)| name.len() > current.len()) {
            best = Some((name, source));
        }
    }
    if let Some((_, source)) = best {
        return Some(source.clone());
    }
    if ring.entries.len() == 1 {
        ring.last.clone()
    } else {
        None
    }
}

/// Whether `rest` (what follows a candidate database path) can be part of the
/// same database family: nothing, a path separator, or one of SQLite's
/// sidecar suffixes (`-journal`, `-wal`, `-shm`, `-mj*`).
fn is_key_suffix(rest: &str) -> bool {
    if rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/') {
        return true;
    }
    let rest = rest.to_ascii_lowercase();
    matches!(rest.as_str(), "-journal" | "-wal" | "-shm") || rest.starts_with("-mj")
}

fn normalize_path(path: &str) -> String {
    // Windows paths are case-insensitive and accept both separators, so fold
    // them to one canonical form. Unix paths are case-sensitive and use `/`
    // only: lowercasing them would make `DB` and `db` share a key (and a
    // keyring entry), which is wrong there.
    #[cfg(windows)]
    {
        path.replace('/', "\\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string()
    }
}

fn env_key() -> Option<String> {
    std::env::var("SQLITE_ENC_KEY").ok()
}

/// Parses `key=`. A 128-hex-digit value (optionally prefixed with `hex:`) is a
/// raw 64-byte master key; anything else is a UTF-8 passphrase.
fn parse_key(text: &str) -> KeySource {
    let trimmed = text.trim();
    let candidate = trimmed
        .strip_prefix("hex:")
        .or_else(|| trimmed.strip_prefix("HEX:"))
        .unwrap_or(trimmed);
    if let Some(key) = decode_raw_key(candidate) {
        return KeySource::Raw(key);
    }
    KeySource::Passphrase(trimmed.as_bytes().to_vec())
}

fn decode_raw_key(text: &str) -> Option<[u8; enc_crypto::MASTER_KEY_LEN]> {
    if text.len() != enc_crypto::MASTER_KEY_LEN * 2 {
        return None;
    }
    let bytes = hex::decode(text).ok()?;
    bytes.try_into().ok()
}

// ---------------------------------------------------------------------------
// Per-file state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// SQLite database file: paged authenticated encryption.
    MainDb,
    /// Journal / sub-journal / temporary file: CTR stream with a prefix.
    Stream,
}

struct StreamState {
    nonce: [u8; STREAM_NONCE_LEN],
    prefix_ready: bool,
    /// Highest logical offset whose bytes are covered by the current nonce's
    /// keystream. Everything below this watermark is valid ciphertext.
    written_end: u64,
    /// Set when a shrinking truncate invalidated ciphertext that used to live
    /// past the new end. The keystream below the old end was already spent, so
    /// the next write must re-key before touching those offsets again.
    rekey_pending: bool,
}

struct State {
    key_source: Option<KeySource>,
    key: Option<[u8; enc_crypto::MASTER_KEY_LEN]>,
    salt: Option<[u8; 16]>,
    header: [u8; HEADER_LEN],
    header_ready: bool,
    stream: Option<StreamState>,
    /// Set when a stream re-key could not publish its new prefix. The on-disk
    /// nonce and the one in memory may then disagree, so every later stream
    /// operation fails instead of silently returning garbage.
    stream_poisoned: bool,
}

impl Drop for State {
    fn drop(&mut self) {
        // Wipe the key material on close.
        if let Some(key) = self.key.as_mut() {
            key.zeroize();
        }
        if let Some(salt) = self.salt.as_mut() {
            salt.zeroize();
        }
        if let Some(stream) = self.stream.as_mut() {
            stream.nonce.zeroize();
        }
    }
}

/// Our `sqlite3_file`: SQLite's view (methods table) followed by a pointer to
/// the private state. The wrapped file lives in its own heap allocation.
#[repr(C)]
struct EncFile {
    base: sqlite3_file,
    inner: *mut Inner,
}

struct Inner {
    /// 8-byte aligned storage for the wrapped VFS's `sqlite3_file`. Only ever
    /// accessed through `base_file`, but it must stay alive while open.
    _storage: Box<[u64]>,
    base_file: *mut sqlite3_file,
    base_vfs: *mut sqlite3_vfs,
    kind: Kind,
    state: Mutex<State>,
}

impl Inner {
    fn base_methods(&self) -> &'static sqlite3_io_methods {
        // SAFETY: `base_file` was successfully opened by the wrapped VFS, and
        // the methods table it points at is owned by SQLite for the process
        // lifetime.
        unsafe { &*(*self.base_file).pMethods }
    }
}

// ---------------------------------------------------------------------------
// Low-level wrapped-VFS access
// ---------------------------------------------------------------------------

fn base_vfs(vfs: *mut sqlite3_vfs) -> *mut sqlite3_vfs {
    // SAFETY: `vfs` is the VFS instance registered by `register()`; its
    // pAppData is the wrapped default VFS, valid for the process lifetime.
    unsafe { (*vfs).pAppData as *mut sqlite3_vfs }
}

fn base_methods_of(base: *mut sqlite3_vfs) -> &'static sqlite3_vfs {
    // SAFETY: `base` is the wrapped default VFS; it lives for the process
    // lifetime and SQLite never mutates it after startup.
    unsafe { &*base }
}

fn base_read(inner: &Inner, buf: &mut [u8], offset: u64) -> c_int {
    let methods = inner.base_methods();
    match methods.xRead {
        // SAFETY: the buffer is valid for `len` bytes and the offset fits.
        Some(read) => unsafe {
            read(
                inner.base_file,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as c_int,
                offset as sqlite3_int64,
            )
        },
        None => ffi::SQLITE_IOERR_READ,
    }
}

fn base_write(inner: &Inner, buf: &[u8], offset: u64) -> c_int {
    let methods = inner.base_methods();
    match methods.xWrite {
        // SAFETY: the buffer is valid for `len` bytes and the offset fits.
        Some(write) => unsafe {
            write(
                inner.base_file,
                buf.as_ptr() as *const c_void,
                buf.len() as c_int,
                offset as sqlite3_int64,
            )
        },
        None => ffi::SQLITE_IOERR_WRITE,
    }
}

fn base_truncate(inner: &Inner, size: u64) -> c_int {
    let methods = inner.base_methods();
    match methods.xTruncate {
        // SAFETY: valid file handle and size.
        Some(truncate) => unsafe { truncate(inner.base_file, size as sqlite3_int64) },
        None => ffi::SQLITE_IOERR_TRUNCATE,
    }
}

fn base_file_size(inner: &Inner) -> Result<u64, c_int> {
    let methods = inner.base_methods();
    let mut size: sqlite3_int64 = 0;
    let rc = match methods.xFileSize {
        // SAFETY: `size` is a valid out pointer.
        Some(file_size) => unsafe { file_size(inner.base_file, &mut size) },
        None => ffi::SQLITE_IOERR_FSTAT,
    };
    if rc == SQLITE_OK {
        Ok(size as u64)
    } else {
        Err(rc)
    }
}

fn base_sync(inner: &Inner, flags: c_int) -> c_int {
    let methods = inner.base_methods();
    match methods.xSync {
        // SAFETY: valid file handle.
        Some(sync) => unsafe { sync(inner.base_file, flags) },
        None => ffi::SQLITE_IOERR_FSYNC,
    }
}

fn read_exact_at(inner: &Inner, buf: &mut [u8], offset: u64) -> Result<(), c_int> {
    let rc = base_read(inner, buf, offset);
    if rc == SQLITE_OK {
        Ok(())
    } else if rc == ffi::SQLITE_IOERR_SHORT_READ {
        Err(ffi::SQLITE_CORRUPT)
    } else {
        Err(rc)
    }
}

/// Fills `out` from the wrapped VFS's OS randomness source. Returns false when
/// no randomness is available (callers must then refuse to write).
fn random_bytes(inner: &Inner, out: &mut [u8]) -> bool {
    random_from_vfs(inner.base_vfs, out)
}

/// Fills `out` from a VFS's OS randomness source. Returns false when no
/// randomness is available (callers must then refuse to write).
fn random_from_vfs(base: *mut sqlite3_vfs, out: &mut [u8]) -> bool {
    if out.is_empty() {
        return true;
    }
    // xRandomness may return fewer bytes than requested, so keep asking until
    // the buffer is full. A non-positive return means no more randomness.
    let mut filled = 0usize;
    while filled < out.len() {
        let want = (out.len() - filled).min(c_int::MAX as usize);
        let got = match base_methods_of(base).xRandomness {
            // SAFETY: the tail slice is valid for `want` bytes.
            Some(randomness) => unsafe {
                randomness(
                    base,
                    want as c_int,
                    out[filled..].as_mut_ptr() as *mut c_char,
                )
            },
            None => return false,
        };
        if got <= 0 {
            return false;
        }
        filled += (got as usize).min(want);
    }
    true
}

// ---------------------------------------------------------------------------
// Crypto helpers
// ---------------------------------------------------------------------------

fn ctr_xor(key: &[u8; 32], iv: &[u8; 16], data: &mut [u8]) {
    let mut cipher = Aes256Ctr::new(key.into(), iv.into());
    cipher.apply_keystream(data);
}

fn ctr_xor_at(key: &[u8; 32], nonce: &[u8; 16], offset: u64, data: &mut [u8]) {
    let mut cipher = Aes256Ctr::new(key.into(), nonce.into());
    cipher.seek(offset);
    cipher.apply_keystream(data);
}

fn page_mac(
    mac_key: &[u8],
    page_no: u64,
    iv: &[u8; 16],
    ciphertext: &[u8],
    header: Option<&[u8]>,
) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(mac_key).expect("HMAC accepts any key length");
    mac.update(b"SQE1");
    mac.update(&page_no.to_le_bytes());
    mac.update(iv);
    mac.update(ciphertext);
    if let Some(header) = header {
        mac.update(header);
    }
    mac.finalize().into_bytes().into()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn build_header(salt: &[u8; 16]) -> [u8; HEADER_LEN] {
    // New files default to Argon2id (64 MiB, 3 passes).
    build_header_kdf(
        salt,
        KDF_ID_ARGON2ID,
        DEFAULT_ARGON2_ITERATIONS,
        DEFAULT_ARGON2_MEMORY_KIB,
    )
}

fn build_header_kdf(
    salt: &[u8; 16],
    kdf_id: u8,
    iterations: u32,
    memory_kib: u32,
) -> [u8; HEADER_LEN] {
    let mut header = [0u8; HEADER_LEN];
    header[..8].copy_from_slice(MAGIC);
    header[8..10].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[10..12].copy_from_slice(&0u16.to_le_bytes()); // no 16-byte tags
    header[12] = kdf_id;
    header[13] = CIPHER_ID_AES256_CTR;
    header[16..20].copy_from_slice(&iterations.to_le_bytes());
    header[20..36].copy_from_slice(salt);
    if kdf_id == KDF_ID_ARGON2ID {
        header[36..40].copy_from_slice(&memory_kib.to_le_bytes());
    }
    let crc = crc32(&header[..44]);
    header[44..48].copy_from_slice(&crc.to_le_bytes());
    header
}

// ---------------------------------------------------------------------------
// Main database: authenticated pages
// ---------------------------------------------------------------------------

fn read_main(inner: &Inner, state: &mut State, buf: &mut [u8], offset: u64) -> c_int {
    if buf.is_empty() {
        return SQLITE_OK;
    }
    let size = match base_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    if size % PAGE_SIZE as u64 != 0 {
        return ffi::SQLITE_CORRUPT;
    }
    let mut done = 0usize;
    let mut short = false;
    while done < buf.len() {
        let absolute = offset + done as u64;
        let page_index = absolute / PAGE_SIZE as u64;
        let page_offset = (absolute % PAGE_SIZE as u64) as usize;
        let n = (buf.len() - done).min(PAGE_SIZE - page_offset);
        if page_index * PAGE_SIZE as u64 >= size {
            buf[done..done + n].fill(0);
            done += n;
            short = true;
            continue;
        }
        let page = match read_page(inner, state, page_index + 1) {
            Ok(page) => page,
            Err(rc) => return rc,
        };
        buf[done..done + n].copy_from_slice(&page[page_offset..page_offset + n]);
        done += n;
    }
    if short {
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        SQLITE_OK
    }
}

fn read_page(inner: &Inner, state: &mut State, page_no: u64) -> Result<[u8; PAGE_SIZE], c_int> {
    let mut physical = [0u8; PAGE_SIZE];
    read_exact_at(inner, &mut physical, (page_no - 1) * PAGE_SIZE as u64)?;
    if page_no == 1 {
        load_header(state, &physical)?;
    }
    let key = state.key.as_ref().ok_or(ffi::SQLITE_AUTH)?;
    let iv: [u8; 16] = physical[IV_OFF..IV_OFF + 16]
        .try_into()
        .expect("16-byte IV slice");
    let header = if page_no == 1 {
        Some(&state.header[..])
    } else {
        None
    };
    let expected = page_mac(&key[32..], page_no, &iv, &physical[..PAYLOAD], header);
    // Constant-time comparison (the tag is still ciphertext at this point).
    if !constant_time_eq(&expected, &physical[TAG_OFF..TAG_OFF + 32]) {
        return Err(ffi::SQLITE_NOTADB);
    }
    // Decrypt in place: the reserve (IV, tag, header) is ours and SQLite never
    // looks at it, so the page can be handed back without an extra copy.
    ctr_xor(
        key[..32].try_into().expect("32-byte AES key"),
        &iv,
        &mut physical[..PAYLOAD],
    );
    if page_no == 1 {
        // The decrypted page must be a real SQLite database header using the
        // page size and reserve this codec requires.
        if &physical[..16] != b"SQLite format 3\0" {
            return Err(ffi::SQLITE_NOTADB);
        }
        let page_size = u16::from_be_bytes([physical[16], physical[17]]) as usize;
        if page_size != PAGE_SIZE || physical[20] as usize != RESERVE {
            return Err(ffi::SQLITE_NOTADB);
        }
        // Read/write versions 1 (rollback journal) and 2 (WAL) are both fine.
        if physical[18] > 2 || physical[19] > 2 {
            return Err(ffi::SQLITE_NOTADB);
        }
    }
    // The reserve belongs to the codec. Reads used to hand back zeros there, so
    // keep that contract: clear the IV/tag instead of leaking them to callers.
    physical[PAYLOAD..].fill(0);
    Ok(physical)
}

fn load_header(state: &mut State, physical: &[u8; PAGE_SIZE]) -> Result<(), c_int> {
    if state.header_ready {
        return Ok(());
    }
    let header: [u8; HEADER_LEN] = physical[HEADER_OFF..HEADER_OFF + HEADER_LEN]
        .try_into()
        .expect("48-byte header slice");
    if &header[..8] != MAGIC {
        return Err(ffi::SQLITE_NOTADB);
    }
    let version = u16::from_le_bytes([header[8], header[9]]);
    if version != FORMAT_VERSION {
        return Err(ffi::SQLITE_NOTADB);
    }
    let flags = u16::from_le_bytes([header[10], header[11]]);
    if flags & !1 != 0 {
        return Err(ffi::SQLITE_NOTADB);
    }
    if (header[12] != KDF_ID_PBKDF2_SHA256 && header[12] != KDF_ID_ARGON2ID)
        || header[13] != CIPHER_ID_AES256_CTR
    {
        return Err(ffi::SQLITE_NOTADB);
    }
    let stored_crc = u32::from_le_bytes([header[44], header[45], header[46], header[47]]);
    if crc32(&header[..44]) != stored_crc {
        return Err(ffi::SQLITE_NOTADB);
    }
    // Honor the cost stored in the header (so old files with a different cost
    // still open), but clamp it: a tiny value weakens the KDF and a huge one
    // turns opening a file into a denial of service. KDF 1 files keep their
    // PBKDF2 iteration count; KDF 2 files carry Argon2 passes and memory.
    let kdf_id = header[12];
    let raw_iterations = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    let raw_memory = u32::from_le_bytes([header[36], header[37], header[38], header[39]]);
    let (iterations, memory_kib) = clamp_kdf_params(kdf_id, raw_iterations, raw_memory);
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&header[20..36]);
    let source = state.key_source.as_ref().ok_or(ffi::SQLITE_AUTH)?;
    let key = source.derive(&salt, kdf_id, iterations, memory_kib);
    state.key = Some(key);
    state.salt = Some(salt);
    state.header = header;
    state.header_ready = true;
    Ok(())
}

fn write_main(inner: &Inner, state: &mut State, data: &[u8], offset: u64) -> c_int {
    if data.is_empty() {
        return SQLITE_OK;
    }
    let mut size = match base_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    if size % PAGE_SIZE as u64 != 0 {
        return ffi::SQLITE_CORRUPT;
    }
    let mut done = 0usize;
    while done < data.len() {
        let absolute = offset + done as u64;
        let page_index = absolute / PAGE_SIZE as u64;
        let page_offset = (absolute % PAGE_SIZE as u64) as usize;
        let n = (data.len() - done).min(PAGE_SIZE - page_offset);
        let page_no = page_index + 1;
        // SQLite may write pages out of order. A write past EOF extends the
        // file, so seal the skipped pages first: a raw hole would have no page
        // MAC and could never be read back.
        while (size / PAGE_SIZE as u64) < page_index {
            let missing = (size / PAGE_SIZE as u64) + 1;
            // A hole at page 1 must be a real, empty SQLite page: sealing an
            // all-zero page would hide the database header and salt forever.
            let filler = if missing == 1 {
                empty_db_page()
            } else {
                [0u8; PAGE_SIZE]
            };
            if let Err(rc) = seal_and_write(inner, state, missing, &filler) {
                return rc;
            }
            size += PAGE_SIZE as u64;
        }
        let mut page = if page_offset == 0 && n == PAGE_SIZE {
            // A write that covers the whole page replaces every byte SQLite
            // can see, so the old page does not have to be read, verified and
            // decrypted first. The reserve (IV/tag/header) is regenerated by
            // `seal_and_write`, and `ensure_key_for_write` loads the header
            // from page 1 when this is the first write of the session.
            [0u8; PAGE_SIZE]
        } else if (page_index * PAGE_SIZE as u64) < size {
            match read_page(inner, state, page_no) {
                Ok(page) => page,
                Err(rc) => return rc,
            }
        } else {
            [0u8; PAGE_SIZE]
        };
        // Only the payload belongs to SQLite; the reserve is ours.
        if page_offset < PAYLOAD {
            let copy = n.min(PAYLOAD - page_offset);
            page[page_offset..page_offset + copy].copy_from_slice(&data[done..done + copy]);
        }
        if let Err(rc) = seal_and_write(inner, state, page_no, &page) {
            return rc;
        }
        // The seal may have extended the file. Keep the local view in sync so
        // the next page of this same xWrite does not see a stale EOF and seal
        // the page we just wrote with zeros.
        size = size.max((page_index + 1) * PAGE_SIZE as u64);
        done += n;
    }
    SQLITE_OK
}

fn ensure_key_for_write(inner: &Inner, state: &mut State) -> Result<(), c_int> {
    if state.key.is_some() {
        return Ok(());
    }
    let size = base_file_size(inner)?;
    if size >= PAGE_SIZE as u64 {
        let mut page1 = [0u8; PAGE_SIZE];
        read_exact_at(inner, &mut page1, 0)?;
        load_header(state, &page1)
    } else {
        let source = state.key_source.as_ref().ok_or(ffi::SQLITE_AUTH)?;
        let mut salt = [0u8; 16];
        if !random_bytes(inner, &mut salt) {
            return Err(ffi::SQLITE_IOERR_WRITE);
        }
        let key = source.derive(
            &salt,
            KDF_ID_ARGON2ID,
            DEFAULT_ARGON2_ITERATIONS,
            DEFAULT_ARGON2_MEMORY_KIB,
        );
        state.salt = Some(salt);
        state.header = build_header(&salt);
        state.header_ready = true;
        state.key = Some(key);
        Ok(())
    }
}

fn seal_and_write(
    inner: &Inner,
    state: &mut State,
    page_no: u64,
    page: &[u8; PAGE_SIZE],
) -> Result<(), c_int> {
    ensure_key_for_write(inner, state)?;
    let key = state.key.as_ref().ok_or(ffi::SQLITE_AUTH)?;
    let mut iv = [0u8; 16];
    if !random_bytes(inner, &mut iv) {
        return Err(ffi::SQLITE_IOERR_WRITE);
    }
    let mut physical = [0u8; PAGE_SIZE];
    physical[..PAYLOAD].copy_from_slice(&page[..PAYLOAD]);
    ctr_xor(
        key[..32].try_into().expect("32-byte AES key"),
        &iv,
        &mut physical[..PAYLOAD],
    );
    if page_no == 1 {
        physical[HEADER_OFF..HEADER_OFF + HEADER_LEN].copy_from_slice(&state.header);
    }
    physical[IV_OFF..IV_OFF + 16].copy_from_slice(&iv);
    let header = if page_no == 1 {
        Some(&state.header[..])
    } else {
        None
    };
    let tag = page_mac(&key[32..], page_no, &iv, &physical[..PAYLOAD], header);
    physical[TAG_OFF..TAG_OFF + 32].copy_from_slice(&tag);
    let rc = base_write(inner, &physical, (page_no - 1) * PAGE_SIZE as u64);
    if rc == SQLITE_OK {
        Ok(())
    } else {
        Err(rc)
    }
}

/// A valid, empty SQLite database page 1 that already carries the 96-byte
/// reserve this codec needs.
///
/// SQLite only learns about a non-zero reserve from the database header (or
/// from an explicit `SQLITE_FCNTL_RESERVE_BYTES` request). Seeding a new file
/// with this page makes the reserve effective from the very first connection,
/// without the application having to request it.
fn empty_db_page() -> [u8; PAGE_SIZE] {
    let mut page = [0u8; PAGE_SIZE];
    page[..16].copy_from_slice(b"SQLite format 3\0");
    page[16..18].copy_from_slice(&(PAGE_SIZE as u16).to_be_bytes());
    page[18] = 1; // legacy write version
    page[19] = 1; // legacy read version
    page[20] = RESERVE as u8;
    page[21] = 64; // maximum embedded payload fraction
    page[22] = 32; // minimum embedded payload fraction
    page[23] = 32; // leaf payload fraction
    page[24..28].copy_from_slice(&1u32.to_be_bytes()); // file change counter
    page[28..32].copy_from_slice(&1u32.to_be_bytes()); // database size in pages
    page[44..48].copy_from_slice(&4u32.to_be_bytes()); // schema format number
    page[56..60].copy_from_slice(&1u32.to_be_bytes()); // UTF-8 text encoding
    page[92..96].copy_from_slice(&1u32.to_be_bytes()); // version-valid-for
                                                       // B-tree header of page 1: empty leaf table page.
    page[100] = 0x0D;
    page[105..107].copy_from_slice(&((PAGE_SIZE - RESERVE) as u16).to_be_bytes());
    page
}

fn truncate_main(inner: &Inner, state: &mut State, size: u64) -> c_int {
    if !size.is_multiple_of(PAGE_SIZE as u64) {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    // Growing would append bytes that carry no page MAC, which could never be
    // read back. SQLite only needs truncate to shrink a database, so refuse an
    // extension instead of silently creating an unauthenticated tail.
    match base_file_size(inner) {
        Ok(current) if size > current => return ffi::SQLITE_IOERR_TRUNCATE,
        Ok(_) => {}
        Err(rc) => return rc,
    }
    let rc = base_truncate(inner, size);
    if rc == SQLITE_OK && size == 0 {
        // The file (and therefore the salt) is gone; the next write starts a
        // fresh header and re-derives the key.
        state.header_ready = false;
        state.header = [0u8; HEADER_LEN];
        state.salt = None;
        state.key = None;
    }
    rc
}

// ---------------------------------------------------------------------------
// Stream files: journals, sub-journals and temporary databases
// ---------------------------------------------------------------------------

fn stream_state(state: &mut State) -> &mut StreamState {
    state.stream.get_or_insert(StreamState {
        nonce: [0u8; STREAM_NONCE_LEN],
        prefix_ready: false,
        written_end: 0,
        rekey_pending: false,
    })
}

fn ensure_stream_key(inner: &Inner, state: &mut State) -> Result<(), c_int> {
    if state.key.is_some() {
        return Ok(());
    }
    let key = match state.key_source.as_ref() {
        // The stream prefix carries no iteration count, so keep the historical
        // fixed cost: changing it would make existing hot journals unreadable.
        Some(source) => stream_key_for(source),
        None => anonymous_stream_key(inner)?,
    };
    state.key = Some(key);
    Ok(())
}

/// Derives (once per process) the key for stream files.
///
/// Every journal/sub-journal/temp file uses the same fixed salt and iteration
/// count, so PBKDF2 would otherwise be re-run at each xOpen -- and a single
/// transaction opens the rollback journal (and sometimes a sub-journal) several
/// times, which made the deliberately slow KDF dominate commits. The cache is
/// keyed by the passphrase the keyring already keeps in memory for the process
/// lifetime, and raw keys need no derivation at all.
fn stream_key_for(source: &KeySource) -> [u8; enc_crypto::MASTER_KEY_LEN] {
    let pass = match source {
        KeySource::Raw(key) => return *key,
        KeySource::Passphrase(pass) => pass,
    };
    static CACHE: OnceLock<Mutex<HashMap<Vec<u8>, [u8; enc_crypto::MASTER_KEY_LEN]>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut entries = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(key) = entries.get(pass.as_slice()) {
        return *key;
    }
    let key = source.derive(
        STREAM_KDF_SALT,
        KDF_ID_PBKDF2_SHA256,
        enc_crypto::PBKDF2_ITERATIONS,
        0,
    );
    entries.insert(pass.clone(), key);
    key
}

/// Process-wide random key for temporary files that cannot be attributed to a
/// database. It is shared (not regenerated per open) so that reopening the same
/// temp file yields the same key; the file never outlives the process.
fn anonymous_stream_key(inner: &Inner) -> Result<[u8; enc_crypto::MASTER_KEY_LEN], c_int> {
    static KEY: OnceLock<Mutex<Option<[u8; enc_crypto::MASTER_KEY_LEN]>>> = OnceLock::new();
    let slot = KEY.get_or_init(|| Mutex::new(None));
    let mut guard = match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(key) = *guard {
        return Ok(key);
    }
    let mut key = [0u8; enc_crypto::MASTER_KEY_LEN];
    if !random_bytes(inner, &mut key) {
        return Err(ffi::SQLITE_IOERR_WRITE);
    }
    *guard = Some(key);
    Ok(key)
}

fn write_stream_prefix(inner: &Inner, nonce: &[u8; STREAM_NONCE_LEN]) -> Result<(), c_int> {
    let mut prefix = [0u8; STREAM_PREFIX];
    prefix[..8].copy_from_slice(STREAM_MAGIC);
    prefix[8..10].copy_from_slice(&1u16.to_le_bytes());
    prefix[STREAM_NONCE_OFF..STREAM_NONCE_OFF + STREAM_NONCE_LEN].copy_from_slice(nonce);
    let rc = base_write(inner, &prefix, 0);
    if rc == SQLITE_OK {
        Ok(())
    } else {
        Err(rc)
    }
}

fn parse_stream_prefix(inner: &Inner, state: &mut State) -> Result<(), c_int> {
    let size = base_file_size(inner)?;
    if size < STREAM_PREFIX as u64 {
        return Err(ffi::SQLITE_NOTADB);
    }
    let mut prefix = [0u8; STREAM_PREFIX];
    read_exact_at(inner, &mut prefix, 0)?;
    if &prefix[..8] != STREAM_MAGIC {
        return Err(ffi::SQLITE_NOTADB);
    }
    let version = u16::from_le_bytes([prefix[8], prefix[9]]);
    if version != 1 {
        return Err(ffi::SQLITE_NOTADB);
    }
    let stream = stream_state(state);
    stream
        .nonce
        .copy_from_slice(&prefix[STREAM_NONCE_OFF..STREAM_NONCE_OFF + STREAM_NONCE_LEN]);
    stream.prefix_ready = true;
    // Everything already in the file was written under this nonce.
    stream.written_end = size - STREAM_PREFIX as u64;
    Ok(())
}

fn read_stream(inner: &Inner, state: &mut State, buf: &mut [u8], offset: u64) -> c_int {
    if state.stream_poisoned {
        return ffi::SQLITE_IOERR_READ;
    }
    if buf.is_empty() {
        return SQLITE_OK;
    }
    let size = match base_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    if size < STREAM_PREFIX as u64 {
        buf.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    if !stream_state(state).prefix_ready {
        if let Err(rc) = parse_stream_prefix(inner, state) {
            return rc;
        }
    }
    let logical = size - STREAM_PREFIX as u64;
    let available = if offset < logical {
        (buf.len() as u64).min(logical - offset) as usize
    } else {
        0
    };
    if available > 0 {
        let mut data = vec![0u8; available];
        if let Err(rc) = read_exact_at(inner, &mut data, offset + STREAM_PREFIX as u64) {
            return rc;
        }
        if let Err(rc) = ensure_stream_key(inner, state) {
            return rc;
        }
        let nonce = stream_state(state).nonce;
        let key = state.key.as_ref().expect("key set above");
        ctr_xor_at(
            key[..32].try_into().expect("32-byte AES key"),
            &nonce,
            offset,
            &mut data,
        );
        buf[..available].copy_from_slice(&data);
    }
    buf[available..].fill(0);
    if available < buf.len() {
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        SQLITE_OK
    }
}

/// Generates a fresh 16-byte stream nonce, or fails when no randomness exists.
fn random_nonce(inner: &Inner) -> Result<[u8; STREAM_NONCE_LEN], c_int> {
    let mut nonce = [0u8; STREAM_NONCE_LEN];
    if random_bytes(inner, &mut nonce) {
        Ok(nonce)
    } else {
        Err(ffi::SQLITE_IOERR_WRITE)
    }
}

/// Writes `[start, end)` as AES-CTR encrypted zeros under `nonce`.
///
/// Keeping holes as real ciphertext of zeros preserves the invariant that
/// every byte below `written_end` can be decrypted back to its plaintext, so a
/// later re-key never turns an untouched hole into garbage.
fn write_encrypted_zeros(
    inner: &Inner,
    key: &[u8; enc_crypto::MASTER_KEY_LEN],
    nonce: &[u8; STREAM_NONCE_LEN],
    start: u64,
    end: u64,
) -> Result<(), c_int> {
    const CHUNK: usize = 64 * 1024;
    let aes_key: &[u8; 32] = key[..32].try_into().expect("32-byte AES key");
    let mut pos = start;
    while pos < end {
        let n = ((end - pos) as usize).min(CHUNK);
        let mut buf = vec![0u8; n];
        ctr_xor_at(aes_key, nonce, pos, &mut buf);
        let rc = base_write(inner, &buf, pos + STREAM_PREFIX as u64);
        if rc != SQLITE_OK {
            return Err(rc);
        }
        pos += n as u64;
    }
    Ok(())
}

/// Re-encrypts the whole stream under a fresh nonce after an overlapping
/// (same-offset) rewrite, merging `data` at `offset` into the plaintext.
///
/// AES-CTR must never encrypt two different plaintexts at the same offset with
/// the same nonce; doing so would XOR the two plaintexts together. A rewrite
/// therefore cannot simply reuse the keystream: the existing content is
/// decrypted, the new bytes are merged in, and everything is written once
/// under a new nonce.
fn rekey_and_write(
    inner: &Inner,
    state: &mut State,
    key: &[u8; enc_crypto::MASTER_KEY_LEN],
    data: &[u8],
    offset: u64,
) -> c_int {
    const CHUNK: usize = 64 * 1024;
    let old_nonce = stream_state(state).nonce;
    let logical = stream_state(state).written_end;
    let write_end = offset + data.len() as u64;
    let end = write_end.max(logical);
    let new_nonce = match random_nonce(inner) {
        Ok(nonce) => nonce,
        Err(rc) => return rc,
    };
    let aes_key: &[u8; 32] = key[..32].try_into().expect("32-byte AES key");
    let mut pos = 0u64;
    while pos < logical {
        let n = ((logical - pos) as usize).min(CHUNK);
        let mut buf = vec![0u8; n];
        if let Err(rc) = read_exact_at(inner, &mut buf, pos + STREAM_PREFIX as u64) {
            return rc;
        }
        ctr_xor_at(aes_key, &old_nonce, pos, &mut buf);
        let lo = pos.max(offset);
        let hi = (pos + n as u64).min(write_end);
        if lo < hi {
            let src = (lo - offset) as usize;
            let dst = (lo - pos) as usize;
            let count = (hi - lo) as usize;
            buf[dst..dst + count].copy_from_slice(&data[src..src + count]);
        }
        ctr_xor_at(aes_key, &new_nonce, pos, &mut buf);
        let rc = base_write(inner, &buf, pos + STREAM_PREFIX as u64);
        if rc != SQLITE_OK {
            return rc;
        }
        pos += n as u64;
    }
    if end > logical {
        // The bytes past the old end are new. `offset` can be below the old end
        // (a rewrite), equal to it (a plain append) or, after a shrinking
        // truncate, above it (a gap that must stay decryptable zeros).
        let start = logical;
        if offset > start {
            if let Err(rc) = write_encrypted_zeros(inner, key, &new_nonce, start, offset) {
                return rc;
            }
            let mut buf = data.to_vec();
            ctr_xor_at(aes_key, &new_nonce, offset, &mut buf);
            let rc = base_write(inner, &buf, offset + STREAM_PREFIX as u64);
            if rc != SQLITE_OK {
                return rc;
            }
        } else {
            let src = (start - offset) as usize;
            let mut buf = data[src..].to_vec();
            ctr_xor_at(aes_key, &new_nonce, start, &mut buf);
            let rc = base_write(inner, &buf, start + STREAM_PREFIX as u64);
            if rc != SQLITE_OK {
                return rc;
            }
        }
    }
    // Publish the new nonce only after the data it belongs to was written.
    if let Err(rc) = write_stream_prefix(inner, &new_nonce) {
        // The body now mixes ciphertext from both nonces and the prefix still
        // names the old one. Nothing can be trusted any more: poison the stream
        // so later reads/writes fail loudly instead of returning garbage.
        state.stream = None;
        state.stream_poisoned = true;
        return rc;
    }
    let stream = stream_state(state);
    stream.nonce = new_nonce;
    stream.written_end = end;
    SQLITE_OK
}

fn write_stream(inner: &Inner, state: &mut State, data: &[u8], offset: u64) -> c_int {
    if state.stream_poisoned {
        return ffi::SQLITE_IOERR_WRITE;
    }
    if data.is_empty() {
        return SQLITE_OK;
    }
    let size = match base_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    // Decide on the prefix exactly once per opened file. An existing prefix is
    // always kept: replacing the nonce while old ciphertext remains would make
    // that ciphertext undecryptable (a truncated file resets the state and is
    // the only case where a new nonce is chosen).
    if !stream_state(state).prefix_ready {
        if size >= STREAM_PREFIX as u64 {
            if let Err(rc) = parse_stream_prefix(inner, state) {
                return rc;
            }
        } else {
            let nonce = match random_nonce(inner) {
                Ok(nonce) => nonce,
                Err(rc) => return rc,
            };
            if let Err(rc) = write_stream_prefix(inner, &nonce) {
                return rc;
            }
            let stream = stream_state(state);
            stream.nonce = nonce;
            stream.prefix_ready = true;
            stream.written_end = 0;
        }
    }
    if let Err(rc) = ensure_stream_key(inner, state) {
        return rc;
    }
    let key = *state.key.as_ref().expect("key set above");
    if stream_state(state).rekey_pending {
        // A shrinking truncate retired ciphertext whose keystream is already
        // spent. Re-key the surviving range before writing anywhere in it, and
        // keep the flag set until the re-key fully succeeds.
        let rc = rekey_and_write(inner, state, &key, data, offset);
        if rc == SQLITE_OK {
            if let Some(stream) = state.stream.as_mut() {
                stream.rekey_pending = false;
            }
        }
        return rc;
    }
    let nonce = stream_state(state).nonce;
    let watermark = stream_state(state).written_end;
    if offset < watermark {
        // Same-offset rewrite: never reuse the keystream. If the plaintext is
        // already identical there is nothing to protect and nothing to write,
        // so skip the (expensive) full re-encryption.
        let overlap = watermark.min(offset + data.len() as u64);
        if overlap > offset {
            let mut existing = vec![0u8; (overlap - offset) as usize];
            if let Err(rc) = read_exact_at(inner, &mut existing, offset + STREAM_PREFIX as u64) {
                return rc;
            }
            ctr_xor_at(
                key[..32].try_into().expect("32-byte AES key"),
                &nonce,
                offset,
                &mut existing,
            );
            if offset + data.len() as u64 <= watermark && existing == data {
                return SQLITE_OK;
            }
        }
        return rekey_and_write(inner, state, &key, data, offset);
    }
    if offset > watermark {
        if let Err(rc) = write_encrypted_zeros(inner, &key, &nonce, watermark, offset) {
            return rc;
        }
    }
    let mut buf = data.to_vec();
    ctr_xor_at(
        key[..32].try_into().expect("32-byte AES key"),
        &nonce,
        offset,
        &mut buf,
    );
    let rc = base_write(inner, &buf, offset + STREAM_PREFIX as u64);
    if rc == SQLITE_OK {
        stream_state(state).written_end = offset + data.len() as u64;
    }
    rc
}

fn truncate_stream(inner: &Inner, state: &mut State, size: u64) -> c_int {
    if state.stream_poisoned {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    if size == 0 {
        let rc = base_truncate(inner, 0);
        if rc == SQLITE_OK {
            state.stream = None;
            state.stream_poisoned = false;
        }
        return rc;
    }
    let physical = match base_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    if physical >= STREAM_PREFIX as u64 {
        if !stream_state(state).prefix_ready {
            if let Err(rc) = parse_stream_prefix(inner, state) {
                return rc;
            }
        }
    } else {
        let nonce = match random_nonce(inner) {
            Ok(nonce) => nonce,
            Err(rc) => return rc,
        };
        if let Err(rc) = write_stream_prefix(inner, &nonce) {
            return rc;
        }
        let stream = stream_state(state);
        stream.nonce = nonce;
        stream.prefix_ready = true;
        stream.written_end = 0;
    }
    if let Err(rc) = ensure_stream_key(inner, state) {
        return rc;
    }
    let key = *state.key.as_ref().expect("key set above");
    let nonce = stream_state(state).nonce;
    let written = stream_state(state).written_end;
    if size > written {
        // Extending after a shrinking truncate would write encrypted zeros at
        // offsets whose keystream the old nonce already spent, reusing it. The
        // stream has to be fully re-keyed first (which happens on the next
        // write); refuse the extension rather than corrupt the file.
        if stream_state(state).rekey_pending {
            return ffi::SQLITE_IOERR_TRUNCATE;
        }
        // Extending: materialize the new range as encrypted zeros so it stays
        // consistent with the keystream watermark.
        if let Err(rc) = write_encrypted_zeros(inner, &key, &nonce, written, size) {
            return rc;
        }
    }
    let rc = base_truncate(inner, size + STREAM_PREFIX as u64);
    if rc == SQLITE_OK {
        let stream = stream_state(state);
        if size < written {
            // Bytes past `size` are gone, but their keystream was already
            // used. A later write at those offsets must not reuse it.
            stream.rekey_pending = true;
        }
        stream.written_end = size;
    }
    rc
}

fn file_size_stream(inner: &Inner) -> Result<u64, c_int> {
    let size = base_file_size(inner)?;
    Ok(size.saturating_sub(STREAM_PREFIX as u64))
}

// ---------------------------------------------------------------------------
// Rekey: change the key of a main database file
// ---------------------------------------------------------------------------

/// Sidecar files that must not exist while a database is rekeyed. Their
/// contents are encrypted with the old key (or describe a WAL), so replacing
/// the database under them could corrupt a later recovery. `-shm` is included
/// for completeness.
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

/// The parts of an on-disk header that a rekey needs.
struct ParsedHeader {
    header: [u8; HEADER_LEN],
    salt: [u8; 16],
    kdf_id: u8,
    iterations: u32,
    memory_kib: u32,
}

/// Validates and extracts the 48-byte header from physical page 1.
fn parse_header(page1: &[u8; PAGE_SIZE]) -> Option<ParsedHeader> {
    let header: [u8; HEADER_LEN] = page1[HEADER_OFF..HEADER_OFF + HEADER_LEN].try_into().ok()?;
    if &header[..8] != MAGIC {
        return None;
    }
    if u16::from_le_bytes([header[8], header[9]]) != FORMAT_VERSION {
        return None;
    }
    if u16::from_le_bytes([header[10], header[11]]) & !1 != 0 {
        return None;
    }
    if (header[12] != KDF_ID_PBKDF2_SHA256 && header[12] != KDF_ID_ARGON2ID)
        || header[13] != CIPHER_ID_AES256_CTR
    {
        return None;
    }
    let stored_crc = u32::from_le_bytes([header[44], header[45], header[46], header[47]]);
    if crc32(&header[..44]) != stored_crc {
        return None;
    }
    // Clamp exactly like `load_header`, so the derived key matches what the VFS
    // would derive for this file.
    let kdf_id = header[12];
    let raw_iterations = u32::from_le_bytes([header[16], header[17], header[18], header[19]]);
    let raw_memory = u32::from_le_bytes([header[36], header[37], header[38], header[39]]);
    let (iterations, memory_kib) = clamp_kdf_params(kdf_id, raw_iterations, raw_memory);
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&header[20..36]);
    Some(ParsedHeader {
        header,
        salt,
        kdf_id,
        iterations,
        memory_kib,
    })
}

/// Verifies the MAC of one physical page and decrypts its payload.
fn unseal_page(
    physical: &[u8; PAGE_SIZE],
    key: &[u8; enc_crypto::MASTER_KEY_LEN],
    page_no: u64,
    header: Option<&[u8]>,
) -> Option<[u8; PAGE_SIZE]> {
    let iv: [u8; 16] = physical[IV_OFF..IV_OFF + 16].try_into().ok()?;
    let tag = &physical[TAG_OFF..TAG_OFF + 32];
    let ciphertext = &physical[..PAYLOAD];
    let expected = page_mac(&key[32..], page_no, &iv, ciphertext, header);
    if !constant_time_eq(&expected, tag) {
        return None;
    }
    let mut page = [0u8; PAGE_SIZE];
    page[..PAYLOAD].copy_from_slice(ciphertext);
    let aes_key: &[u8; 32] = key[..32].try_into().ok()?;
    ctr_xor(aes_key, &iv, &mut page[..PAYLOAD]);
    Some(page)
}

/// Encrypts and authenticates one page under `key`, writing the reserve
/// (header on page 1, fresh IV, tag).
fn seal_page(
    page: &[u8; PAGE_SIZE],
    key: &[u8; enc_crypto::MASTER_KEY_LEN],
    page_no: u64,
    header: Option<&[u8]>,
    iv: &[u8; 16],
) -> [u8; PAGE_SIZE] {
    let mut physical = [0u8; PAGE_SIZE];
    physical[..PAYLOAD].copy_from_slice(&page[..PAYLOAD]);
    let aes_key: &[u8; 32] = key[..32].try_into().expect("32-byte AES key");
    ctr_xor(aes_key, iv, &mut physical[..PAYLOAD]);
    if let Some(header) = header {
        physical[HEADER_OFF..HEADER_OFF + HEADER_LEN].copy_from_slice(header);
    }
    physical[IV_OFF..IV_OFF + 16].copy_from_slice(iv);
    let tag = page_mac(&key[32..], page_no, iv, &physical[..PAYLOAD], header);
    physical[TAG_OFF..TAG_OFF + 32].copy_from_slice(&tag);
    physical
}

/// The decrypted page 1 must be a real SQLite header for this codec.
fn valid_sqlite_page1(page: &[u8; PAGE_SIZE]) -> bool {
    if &page[..16] != b"SQLite format 3\0" {
        return false;
    }
    let page_size = u16::from_be_bytes([page[16], page[17]]) as usize;
    page_size == PAGE_SIZE && page[20] as usize == RESERVE && page[18] <= 1 && page[19] <= 1
}

/// Parses a `key=` string the same way the VFS does, rejecting empty input.
fn parse_key_entry(text: &str) -> Option<KeySource> {
    if text.trim().is_empty() {
        return None;
    }
    Some(parse_key(text))
}

/// Whether any SQLite sidecar (journal, WAL, shared memory, statement journal)
/// exists next to `path`.
fn sidecars_exist(path: &Path) -> bool {
    for suffix in SIDECARS {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        if Path::new(&name).exists() {
            return true;
        }
    }
    // Statement journals / super-journals are named `db-mj<random>`.
    if let (Some(dir), Some(base)) = (path.parent(), path.file_name()) {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let prefix = format!("{}-mj", base.to_string_lossy());
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    return true;
                }
            }
        }
    }
    false
}

/// A temporary path next to `path` (same directory, so the final rename stays
/// on one volume and is atomic).
fn temp_path(path: &Path, vfs: *mut sqlite3_vfs) -> Result<PathBuf, ()> {
    let mut random = [0u8; 8];
    if !random_from_vfs(vfs, &mut random) {
        return Err(());
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".rekey-{}-{}",
        std::process::id(),
        hex::encode(random)
    ));
    Ok(PathBuf::from(name))
}

/// Deletes the temporary file on every failure path.
struct TempGuard {
    path: PathBuf,
    armed: bool,
}

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
            // A failed copy may have left a journal/WAL behind; it belongs to
            // the temporary database and must not make a later attempt fail.
            for suffix in SIDECARS {
                let mut name = self.path.as_os_str().to_owned();
                name.push(suffix);
                let _ = fs::remove_file(PathBuf::from(name));
            }
        }
    }
}

/// Exclusive access to a database while it is being rekeyed.
///
/// * Windows: the database file itself is opened with `share_mode(0)`, so no
///   other process (SQLite included) can open it while the pages are read and
///   verified. The handle has to be released immediately before the final
///   rename: Windows refuses to replace a file that is still open, even with
///   `FILE_SHARE_DELETE` (verified on this platform).
/// * Unix: only an advisory lock file `<db>.rekey-lock` is created with
///   `create_new` (an existing one makes the rekey fail). It serializes rekeys
///   that honour it, but a normal SQLite connection does not check it, so it
///   does **not** exclude concurrent writers. That is a known limitation; a
///   real fix needs `flock`/`fcntl` on the database file and coordination with
///   SQLite's own locking protocol.
struct RekeyLock {
    #[cfg(windows)]
    file: fs::File,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl RekeyLock {
    fn acquire(path: &Path) -> Result<Self, ()> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let file = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .map_err(|_| ())?;
            Ok(Self { file })
        }
        #[cfg(not(windows))]
        {
            let mut name = path.as_os_str().to_owned();
            name.push(".rekey-lock");
            let lock_path = PathBuf::from(name);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
                .map_err(|_| ())?;
            Ok(Self { path: lock_path })
        }
    }

    /// A handle for reading the database. On Windows it duplicates the
    /// exclusive handle (sharing stays attached to the underlying file), on
    /// Unix it is an ordinary open.
    fn reader(&self) -> Result<fs::File, ()> {
        #[cfg(windows)]
        {
            self.file.try_clone().map_err(|_| ())
        }
        #[cfg(not(windows))]
        {
            fs::File::open(&self.path).map_err(|_| ())
        }
    }
}

impl Drop for RekeyLock {
    fn drop(&mut self) {
        // On Windows the exclusive handle is just closed; on Unix the advisory
        // lock file must be removed so a later rekey can start.
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Writes one sealed page with a fresh IV.
fn write_sealed(
    out: &mut fs::File,
    vfs: *mut sqlite3_vfs,
    page_no: u64,
    page: &[u8; PAGE_SIZE],
    key: &[u8; enc_crypto::MASTER_KEY_LEN],
    header: Option<&[u8]>,
) -> Result<(), ()> {
    let mut iv = [0u8; 16];
    if !random_from_vfs(vfs, &mut iv) {
        return Err(());
    }
    let physical = seal_page(page, key, page_no, header, &iv);
    out.write_all(&physical).map_err(|_| ())
}

/// Re-encrypts every page of the database at `path` from `old_text` to
/// `new_text`, replacing the file only after every page was verified and
/// rewritten. Returns `Err(())` (surfaced as SQL NULL) on any problem, leaving
/// the original file untouched.
fn rekey_inner(path_text: &str, old_text: &str, new_text: &str) -> Result<(), ()> {
    if path_text.is_empty() {
        return Err(());
    }
    let path = Path::new(path_text);
    if sidecars_exist(path) {
        return Err(());
    }
    // Serialize against other rekeys (and, on Windows, against every other
    // opener of the database). Re-check the sidecars after taking the lock: a
    // journal may have appeared in the window between the first check and now.
    let lock = RekeyLock::acquire(path)?;
    if sidecars_exist(path) {
        return Err(());
    }
    let size = fs::metadata(path).map_err(|_| ())?.len();
    if size == 0 || size % PAGE_SIZE as u64 != 0 {
        return Err(());
    }
    let pages = size / PAGE_SIZE as u64;

    // SAFETY: SQLite core is initialized when a SQL function runs; a null name
    // asks for the default VFS, which lives for the process lifetime.
    let vfs = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    if vfs.is_null() {
        return Err(());
    }

    let mut src = lock.reader()?;

    // Verify page 1 with the old key before creating anything.
    let mut page1_physical = [0u8; PAGE_SIZE];
    src.read_exact(&mut page1_physical).map_err(|_| ())?;
    let parsed = parse_header(&page1_physical).ok_or(())?;
    let old_source = parse_key_entry(old_text).ok_or(())?;
    let new_source = parse_key_entry(new_text).ok_or(())?;
    // `Zeroizing` wipes both derived keys when they go out of scope.
    let old_key = Zeroizing::new(old_source.derive(
        &parsed.salt,
        parsed.kdf_id,
        parsed.iterations,
        parsed.memory_kib,
    ));
    let page1 = unseal_page(&page1_physical, &old_key, 1, Some(&parsed.header)).ok_or(())?;
    if !valid_sqlite_page1(&page1) {
        return Err(());
    }

    // Fresh salt for the new header; keep the (clamped) KDF and its cost so a
    // rekey never weakens or changes the file's key-derivation scheme.
    let mut new_salt = [0u8; 16];
    if !random_from_vfs(vfs, &mut new_salt) {
        return Err(());
    }
    let new_header = build_header_kdf(
        &new_salt,
        parsed.kdf_id,
        parsed.iterations,
        parsed.memory_kib,
    );
    let new_key = Zeroizing::new(new_source.derive(
        &new_salt,
        parsed.kdf_id,
        parsed.iterations,
        parsed.memory_kib,
    ));

    let tmp = temp_path(path, vfs)?;
    let guard = TempGuard::new(tmp.clone());
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|_| ())?;

    write_sealed(&mut out, vfs, 1, &page1, &new_key, Some(&new_header))?;
    for page_no in 2..=pages {
        let mut physical = [0u8; PAGE_SIZE];
        src.read_exact(&mut physical).map_err(|_| ())?;
        let page = unseal_page(&physical, &old_key, page_no, None).ok_or(())?;
        write_sealed(&mut out, vfs, page_no, &page, &new_key, None)?;
    }
    drop(src);
    out.sync_all().map_err(|_| ())?;
    drop(out);
    // Atomic replace: a crash before this point leaves the original intact.
    //
    // Windows cannot replace a file that is still open, so the exclusive
    // handle has to go first; the remaining window only contains the rename.
    #[cfg(windows)]
    drop(lock);
    fs::rename(&tmp, path).map_err(|_| ())?;
    #[cfg(not(windows))]
    drop(lock);
    guard.disarm();
    Ok(())
}

/// Registers `enc_rekey(path, old_key, new_key)`: returns 1 on success and
/// NULL on any failure (wrong old key, tampering, truncation, plaintext
/// database, or a lingering journal/WAL). The database must not be open.
fn register_rekey(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "enc_rekey",
        3,
        // Not deterministic: it touches the filesystem and uses randomness.
        FunctionFlags::SQLITE_UTF8,
        |ctx| {
            let path = ctx.get::<Option<String>>(0)?;
            let old_key = ctx.get::<Option<String>>(1)?;
            let new_key = ctx.get::<Option<String>>(2)?;
            let (Some(path), Some(old_key), Some(new_key)) = (path, old_key, new_key) else {
                return Ok(None::<i64>);
            };
            Ok(rekey_inner(&path, &old_key, &new_key).ok().map(|()| 1))
        },
    )
}

// ---------------------------------------------------------------------------
// Online backup: copy one encrypted database into another encrypted database
// ---------------------------------------------------------------------------

/// Percent-encodes one URI component (a path or a `key=` value).
///
/// SQLite decodes `%XX` escapes in URI filenames, so every character that is
/// special to the URI syntax (`?`, `#`, `%`, `&`, `=`) and every non-ASCII byte
/// is escaped. This keeps a passphrase that contains such characters inside the
/// `key=` parameter instead of letting it change the URI structure.
fn uri_encode(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        let keep =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/' | b':');
        if keep {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Builds `file:<path>?vfs=enc&key=<key>`.
///
/// The result contains the passphrase, so it is wrapped in `Zeroizing`: the
/// buffer is wiped when the last reference goes out of scope.
fn enc_uri(path: &str, key: &str) -> Zeroizing<Vec<u8>> {
    // The URI path uses '/' even on Windows; SQLite accepts both but '/' is the
    // portable form and avoids any backslash escaping.
    let path = if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_string()
    };
    let text = format!("file:{}?vfs=enc&key={}", uri_encode(&path), uri_encode(key));
    Zeroizing::new(text.into_bytes())
}

/// Opens `path` through the `enc` VFS with `key` as the URI passphrase.
fn open_encrypted(path: &str, key: &str, flags: OpenFlags) -> Result<Connection, ()> {
    let uri = enc_uri(path, key);
    let text = std::str::from_utf8(uri.as_slice()).map_err(|_| ())?;
    Connection::open_with_flags(text, flags).map_err(|_| ())
}

/// Temporarily registers a key under a plain filesystem path, restoring the
/// previous entry on drop.
///
/// `enc_open` records keys under the URI it was given, but SQLite derives
/// journal names from the plain database path. A backup keeps two databases
/// open at once, so the "single database" fallback in `lookup_in_ring` cannot
/// attribute a journal to one of them: the alias must be explicit, and it must
/// not outlive the copy (a stale alias would make a later journal be encrypted
/// with the wrong key).
struct KeyringGuard {
    path: String,
    previous: Option<KeySource>,
}

impl KeyringGuard {
    fn insert(path: &str, source: KeySource) -> Self {
        let path = normalize_path(path);
        let mut ring = match keyring().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let previous = ring.entries.insert(path.clone(), source);
        Self { path, previous }
    }
}

impl Drop for KeyringGuard {
    fn drop(&mut self) {
        let mut ring = match keyring().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match self.previous.take() {
            Some(source) => {
                ring.entries.insert(self.path.clone(), source);
            }
            None => {
                ring.entries.remove(&self.path);
            }
        }
    }
}

/// A unique temporary path next to `path` (same directory, so the final rename
/// stays on one volume and is atomic).
fn backup_temp_path(path: &Path, vfs: *mut sqlite3_vfs) -> Result<PathBuf, ()> {
    let mut random = [0u8; 8];
    if !random_from_vfs(vfs, &mut random) {
        return Err(());
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".backup-{}-{}",
        std::process::id(),
        hex::encode(random)
    ));
    Ok(PathBuf::from(name))
}

/// Copies `src` (opened with `src_key`) into `dst` (written with `dst_key`)
/// using SQLite's online backup API. The destination is only replaced after the
/// whole copy succeeded, so a failure leaves an existing destination untouched.
fn backup_inner(src_text: &str, src_key: &str, dst_text: &str, dst_key: &str) -> Result<(), ()> {
    if src_text.is_empty() || dst_text.is_empty() {
        return Err(());
    }
    if src_key.trim().is_empty() || dst_key.trim().is_empty() {
        return Err(());
    }
    let src_path = Path::new(src_text);
    let dst_path = Path::new(dst_text);
    if !src_path.is_file() {
        return Err(());
    }
    if normalize_path(src_text) == normalize_path(dst_text) {
        return Err(());
    }
    // A journal/WAL next to either file means the on-disk state is not a
    // consistent snapshot. Refuse instead of copying a torn database (or
    // replacing one that still has recovery pending).
    if sidecars_exist(src_path) || sidecars_exist(dst_path) {
        return Err(());
    }
    // The source is opened read-only (no journal is ever created for it), but
    // the destination key is registered below for the temporary copy.
    let dst_source = parse_key_entry(dst_key).ok_or(())?;

    // Validate the source before touching the destination: a wrong key, a
    // tampered page or a plaintext database must leave no output behind.
    // Reading `sqlite_master` forces page 1 through authentication/decryption.
    let src = open_encrypted(
        src_text,
        src_key,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    src.query_row("select count(*) from sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .map_err(|_| ())?;

    // SAFETY: SQLite core is initialized (a SQL function is running) and a null
    // name asks for the default VFS, which lives for the process lifetime.
    let vfs = unsafe { ffi::sqlite3_vfs_find(ptr::null()) };
    if vfs.is_null() {
        return Err(());
    }
    let tmp = backup_temp_path(dst_path, vfs)?;
    let guard = TempGuard::new(tmp.clone());
    let tmp_text = tmp.to_str().ok_or(())?;
    // Journal files of the temporary database are named after this plain path.
    let _tmp_key = KeyringGuard::insert(tmp_text, dst_source);
    let dst = open_encrypted(
        tmp_text,
        dst_key,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI,
    )?;

    // SAFETY: both connections are open, so their `sqlite3*` handles are valid;
    // "main" is a valid schema name for each.
    let backup = unsafe {
        ffi::sqlite3_backup_init(
            dst.handle(),
            c"main".as_ptr(),
            src.handle(),
            c"main".as_ptr(),
        )
    };
    if backup.is_null() {
        return Err(());
    }
    let mut rc;
    let mut attempts = 0;
    loop {
        // SAFETY: `backup` was returned by `sqlite3_backup_init` and is live.
        rc = unsafe { ffi::sqlite3_backup_step(backup, -1) };
        if rc != ffi::SQLITE_BUSY && rc != ffi::SQLITE_LOCKED {
            break;
        }
        attempts += 1;
        if attempts >= 100 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // SAFETY: `backup` is live and is finished exactly once; the handle is
    // consumed by this call.
    let finish = unsafe { ffi::sqlite3_backup_finish(backup) };
    if rc != ffi::SQLITE_DONE || finish != SQLITE_OK {
        return Err(());
    }
    drop(dst);
    drop(src);
    // Atomic replace: the destination was never touched before this point.
    fs::rename(&tmp, dst_path).map_err(|_| ())?;
    guard.disarm();
    Ok(())
}

/// Registers `enc_backup(src_path, src_key, dst_path, dst_key)`: returns 1 on
/// success and NULL on any failure (wrong key, tampering, plaintext source,
/// missing source, or a lingering journal/WAL).
fn register_backup(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "enc_backup",
        4,
        // Not deterministic: it touches the filesystem and uses randomness.
        FunctionFlags::SQLITE_UTF8,
        |ctx| {
            let src_path = ctx.get::<Option<String>>(0)?;
            let src_key = Zeroizing::new(ctx.get::<Option<String>>(1)?);
            let dst_path = ctx.get::<Option<String>>(2)?;
            let dst_key = Zeroizing::new(ctx.get::<Option<String>>(3)?);
            let (Some(src_path), Some(dst_path)) = (src_path, dst_path) else {
                return Ok(None::<i64>);
            };
            let (Some(src_key), Some(dst_key)) = (src_key.as_deref(), dst_key.as_deref()) else {
                return Ok(None::<i64>);
            };
            Ok(backup_inner(&src_path, src_key, &dst_path, dst_key)
                .ok()
                .map(|()| 1))
        },
    )
}

// ---------------------------------------------------------------------------
// sqlite3_io_methods implementation
// ---------------------------------------------------------------------------

unsafe extern "C" fn enc_close(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return SQLITE_OK;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` was created by `enc_open`; `inner` may already be null if
    // an earlier failure path cleared it, so check before reconstructing the
    // box (closing a half-initialized handle must not double free).
    if unsafe { (*enc).inner.is_null() } {
        // SAFETY: `enc` is still valid memory owned by SQLite.
        unsafe { (*enc).base.pMethods = ptr::null() };
        return SQLITE_OK;
    }
    // SAFETY: `enc` was created by `enc_open` and is closed exactly once.
    let inner = unsafe { Box::from_raw((*enc).inner) };
    let rc = match inner.base_methods().xClose {
        // SAFETY: the wrapped file handle is still open.
        Some(close) => unsafe { close(inner.base_file) },
        None => SQLITE_OK,
    };
    drop(inner);
    // SAFETY: `enc` is still valid memory owned by SQLite.
    unsafe {
        (*enc).inner = ptr::null_mut();
        (*enc).base.pMethods = ptr::null();
    }
    rc
}

unsafe extern "C" fn enc_read(
    file: *mut sqlite3_file,
    buf: *mut c_void,
    amt: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if file.is_null() || buf.is_null() || amt < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_READ;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    let out = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, amt as usize) };
    let mut state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match inner.kind {
        Kind::MainDb => read_main(inner, &mut state, out, offset as u64),
        Kind::Stream => read_stream(inner, &mut state, out, offset as u64),
    }
}

unsafe extern "C" fn enc_write(
    file: *mut sqlite3_file,
    buf: *const c_void,
    amt: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if file.is_null() || buf.is_null() || amt < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_WRITE;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    let data = unsafe { std::slice::from_raw_parts(buf as *const u8, amt as usize) };
    let mut state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match inner.kind {
        Kind::MainDb => write_main(inner, &mut state, data, offset as u64),
        Kind::Stream => write_stream(inner, &mut state, data, offset as u64),
    }
}

unsafe extern "C" fn enc_truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    if file.is_null() || size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    let mut state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    match inner.kind {
        Kind::MainDb => truncate_main(inner, &mut state, size as u64),
        Kind::Stream => truncate_stream(inner, &mut state, size as u64),
    }
}

unsafe extern "C" fn enc_sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_FSYNC;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_FSYNC;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    base_sync(inner, flags)
}

unsafe extern "C" fn enc_file_size(file: *mut sqlite3_file, size: *mut sqlite3_int64) -> c_int {
    if file.is_null() || size.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    let result = match inner.kind {
        Kind::MainDb => base_file_size(inner),
        Kind::Stream => file_size_stream(inner),
    };
    match result {
        Ok(value) => {
            // SAFETY: `size` is a valid out pointer.
            unsafe { *size = value as sqlite3_int64 };
            SQLITE_OK
        }
        Err(rc) => rc,
    }
}

unsafe extern "C" fn enc_lock(file: *mut sqlite3_file, lock: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_LOCK;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_LOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    match inner.base_methods().xLock {
        // SAFETY: valid wrapped file handle.
        Some(base_lock) => unsafe { base_lock(inner.base_file, lock) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_unlock(file: *mut sqlite3_file, lock: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_UNLOCK;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_UNLOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    match inner.base_methods().xUnlock {
        // SAFETY: valid wrapped file handle.
        Some(base_unlock) => unsafe { base_unlock(inner.base_file, lock) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_check_reserved_lock(file: *mut sqlite3_file, out: *mut c_int) -> c_int {
    if file.is_null() || out.is_null() {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    match inner.base_methods().xCheckReservedLock {
        // SAFETY: valid wrapped file handle and out pointer.
        Some(check) => unsafe { check(inner.base_file, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_file_control(
    file: *mut sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `inner` is valid until xClose.
    if unsafe { (*enc).inner.is_null() } {
        return ffi::SQLITE_IOERR;
    }
    let inner = unsafe { &*(*enc).inner };
    if op == ffi::SQLITE_FCNTL_RESERVE_BYTES && inner.kind == Kind::MainDb {
        if !arg.is_null() {
            // SAFETY: SQLite passes a pointer to int for this opcode.
            unsafe { *(arg as *mut c_int) = RESERVE as c_int };
        }
        return SQLITE_OK;
    }
    if op == SQLITE_FCNTL_PAGE_SIZE {
        // The codec is fixed at 4096-byte pages.
        if !arg.is_null() {
            // SAFETY: SQLite passes a pointer to int for this opcode.
            unsafe { *(arg as *mut c_int) = PAGE_SIZE as c_int };
        }
        return SQLITE_OK;
    }
    if op == ffi::SQLITE_FCNTL_SIZE_HINT {
        // Deliberately ignored: preallocation extends the file with unwritten
        // holes, and a hole has no valid page MAC (nor a meaningful stream
        // keystream). The hint is advisory, so doing nothing is always safe.
        return SQLITE_OK;
    }
    match inner.base_methods().xFileControl {
        // SAFETY: valid wrapped file handle; `arg` is forwarded unchanged.
        Some(control) => unsafe { control(inner.base_file, op, arg) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_sector_size(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return 0;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it. 0 (not SQLITE_IOERR) is
    // returned on purpose: callers interpret the result as a sector size.
    if unsafe { (*enc).inner.is_null() } {
        return 0;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    match inner.base_methods().xSectorSize {
        // SAFETY: valid wrapped file handle.
        Some(sector_size) => unsafe { sector_size(inner.base_file) },
        None => 0,
    }
}

unsafe extern "C" fn enc_device_characteristics(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return 0;
    }
    let enc = file as *mut EncFile;
    // SAFETY: `enc` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it. 0 (not SQLITE_IOERR) is
    // returned on purpose: callers interpret the result as a capability mask.
    if unsafe { (*enc).inner.is_null() } {
        return 0;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*enc).inner };
    let base = match inner.base_methods().xDeviceCharacteristics {
        // SAFETY: valid wrapped file handle.
        Some(characteristics) => unsafe { characteristics(inner.base_file) },
        None => 0,
    };
    // We cannot guarantee atomic or power-safe overwrites; keep only the
    // advisory bits that do not weaken durability.
    base & (ffi::SQLITE_IOCAP_SEQUENTIAL | ffi::SQLITE_IOCAP_UNDELETABLE_WHEN_OPEN)
}

/// Inner state of one of our file handles.
///
/// # Safety
/// `file` must be a live handle created by [`enc_open`] (or null).
unsafe fn inner_of<'a>(file: *mut sqlite3_file) -> Option<&'a Inner> {
    if file.is_null() {
        return None;
    }
    let enc = file as *mut EncFile;
    // SAFETY: the caller guarantees a live handle; `inner` is set by
    // enc_open and freed only by enc_close.
    let inner = unsafe { (*enc).inner };
    if inner.is_null() {
        None
    } else {
        // SAFETY: non-null and alive until xClose.
        Some(unsafe { &*inner })
    }
}

unsafe extern "C" fn enc_shm_map(
    file: *mut sqlite3_file,
    page: c_int,
    page_size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    // SAFETY: `file` is a live handle created by enc_open; `inner` lives until
    // xClose and `base_file` is a valid handle of the base VFS.
    let inner = unsafe { inner_of(file) };
    let Some(inner) = inner else {
        return ffi::SQLITE_IOERR;
    };
    match inner.base_methods().xShmMap {
        Some(map) => unsafe { map(inner.base_file, page, page_size, extend, out) },
        None => ffi::SQLITE_READONLY,
    }
}

unsafe extern "C" fn enc_shm_lock(
    file: *mut sqlite3_file,
    offset: c_int,
    count: c_int,
    flags: c_int,
) -> c_int {
    // SAFETY: as in enc_shm_map.
    let inner = unsafe { inner_of(file) };
    let Some(inner) = inner else {
        return ffi::SQLITE_IOERR;
    };
    match inner.base_methods().xShmLock {
        Some(lock) => unsafe { lock(inner.base_file, offset, count, flags) },
        None => ffi::SQLITE_READONLY,
    }
}

unsafe extern "C" fn enc_shm_barrier(file: *mut sqlite3_file) {
    // SAFETY: as in enc_shm_map.
    let inner = unsafe { inner_of(file) };
    if let Some(inner) = inner {
        if let Some(barrier) = inner.base_methods().xShmBarrier {
            unsafe { barrier(inner.base_file) };
        }
    }
}

unsafe extern "C" fn enc_shm_unmap(file: *mut sqlite3_file, delete: c_int) -> c_int {
    // SAFETY: as in enc_shm_map.
    let inner = unsafe { inner_of(file) };
    let Some(inner) = inner else {
        return ffi::SQLITE_OK;
    };
    match inner.base_methods().xShmUnmap {
        Some(unmap) => unsafe { unmap(inner.base_file, delete) },
        None => ffi::SQLITE_OK,
    }
}

unsafe extern "C" fn enc_fetch(
    _file: *mut sqlite3_file,
    _offset: sqlite3_int64,
    _amt: c_int,
    out: *mut *mut c_void,
) -> c_int {
    if !out.is_null() {
        // SAFETY: `out` is a valid out pointer.
        unsafe { *out = ptr::null_mut() };
    }
    // Returning null disables mmap, so every page goes through xRead and is
    // decrypted.
    SQLITE_OK
}

unsafe extern "C" fn enc_unfetch(
    _file: *mut sqlite3_file,
    _offset: sqlite3_int64,
    _ptr: *mut c_void,
) -> c_int {
    SQLITE_OK
}

static ENC_IO_METHODS: sqlite3_io_methods = sqlite3_io_methods {
    iVersion: 3,
    xClose: Some(enc_close),
    xRead: Some(enc_read),
    xWrite: Some(enc_write),
    xTruncate: Some(enc_truncate),
    xSync: Some(enc_sync),
    xFileSize: Some(enc_file_size),
    xLock: Some(enc_lock),
    xUnlock: Some(enc_unlock),
    xCheckReservedLock: Some(enc_check_reserved_lock),
    xFileControl: Some(enc_file_control),
    xSectorSize: Some(enc_sector_size),
    xDeviceCharacteristics: Some(enc_device_characteristics),
    xShmMap: Some(enc_shm_map),
    xShmLock: Some(enc_shm_lock),
    xShmBarrier: Some(enc_shm_barrier),
    xShmUnmap: Some(enc_shm_unmap),
    xFetch: Some(enc_fetch),
    xUnfetch: Some(enc_unfetch),
};

// ---------------------------------------------------------------------------
// sqlite3_vfs implementation
// ---------------------------------------------------------------------------

unsafe extern "C" fn enc_open(
    vfs: *mut sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    if vfs.is_null() || file.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let base = base_vfs(vfs);
    if base.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let kind = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
        Kind::MainDb
    } else {
        Kind::Stream
    };
    if flags & ffi::SQLITE_OPEN_WAL != 0 {
        // The WAL is a stream file: it is encrypted like the rollback journal
        // and requires the database key (see the key source below).
    }
    let path = if name.is_null() {
        String::new()
    } else {
        // SAFETY: SQLite passes a valid C string (URI parameters live after
        // the first NUL).
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    };
    let key_source = if kind == Kind::MainDb {
        let mut text = None;
        if flags & ffi::SQLITE_OPEN_URI != 0 && !name.is_null() {
            // SAFETY: for URI database filenames SQLite guarantees the
            // double-NUL terminated parameter list that this function walks.
            let value = unsafe { ffi::sqlite3_uri_parameter(name, c"key".as_ptr()) };
            if !value.is_null() {
                // SAFETY: parameter value is a valid C string.
                text = Some(
                    unsafe { CStr::from_ptr(value) }
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        if text.is_none() {
            text = env_key();
        }
        let Some(text) = text else {
            return ffi::SQLITE_AUTH;
        };
        if text.is_empty() {
            return ffi::SQLITE_AUTH;
        }
        let source = parse_key(&text);
        keyring_insert(&path, source.clone());
        Some(source)
    } else {
        let source = stream_key_source(&path);
        // A rollback/sub/super journal belongs to a real database: without its
        // key we must fail instead of inventing a random one (which would make
        // recovery restore garbage). Temp files may use an anonymous key.
        let db_journal = flags
            & (ffi::SQLITE_OPEN_MAIN_JOURNAL
                | ffi::SQLITE_OPEN_SUBJOURNAL
                | ffi::SQLITE_OPEN_SUPER_JOURNAL
                | ffi::SQLITE_OPEN_WAL)
            != 0;
        if source.is_none() && db_journal {
            return ffi::SQLITE_AUTH;
        }
        source
    };

    // Allocate aligned storage for the wrapped file handle.
    let base_methods = base_methods_of(base);
    let base_size = base_methods.szOsFile as usize;
    let words = (base_size + std::mem::size_of::<u64>() - 1) / std::mem::size_of::<u64>();
    let storage = vec![0u64; words.max(1)].into_boxed_slice();
    let base_file = storage.as_ptr() as *mut sqlite3_file;
    let inner = Box::new(Inner {
        _storage: storage,
        base_file,
        base_vfs: base,
        kind,
        state: Mutex::new(State {
            key_source,
            key: None,
            salt: None,
            header: [0u8; HEADER_LEN],
            header_ready: false,
            stream: None,
            stream_poisoned: false,
        }),
    });
    let inner = Box::into_raw(inner);
    let enc = file as *mut EncFile;
    // SAFETY: SQLite provides `szOsFile` bytes at `file`; we initialize them.
    unsafe {
        ptr::write(
            enc,
            EncFile {
                base: sqlite3_file {
                    pMethods: &ENC_IO_METHODS,
                },
                inner,
            },
        );
    }
    let rc = match base_methods.xOpen {
        // SAFETY: the wrapped VFS opens `name` into storage we allocated with
        // its own szOsFile, and forwards SQLite's flags and out pointer.
        Some(open) => unsafe { open(base, name, (*inner).base_file, flags, out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc == SQLITE_OK && kind == Kind::MainDb {
        // Seed a brand-new database with an empty page 1 that declares the
        // reserve, so SQLite lays pages out with 96 bytes of codespace.
        let can_write =
            flags & ffi::SQLITE_OPEN_CREATE != 0 && flags & ffi::SQLITE_OPEN_READONLY == 0;
        if can_write && base_file_size(&*inner) == Ok(0) {
            let mut state = match (*inner).state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Err(init_rc) = seal_and_write(&*inner, &mut state, 1, &empty_db_page()) {
                // SAFETY: undo the allocation and close the wrapped handle.
                unsafe {
                    if let Some(close) = (*inner).base_methods().xClose {
                        close((*inner).base_file);
                    }
                    drop(Box::from_raw(inner));
                    (*enc).inner = ptr::null_mut();
                    (*enc).base.pMethods = ptr::null();
                }
                return init_rc;
            }
        }
    }
    if rc != SQLITE_OK {
        // SAFETY: undo the allocation above; the base handle was never opened.
        unsafe {
            drop(Box::from_raw(inner));
            (*enc).inner = ptr::null_mut();
            (*enc).base.pMethods = ptr::null();
        }
    }
    rc
}

unsafe extern "C" fn enc_delete(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xDelete {
        // SAFETY: delegated with the same arguments.
        Some(delete) => unsafe { delete(base, name, sync_dir) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_access(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xAccess {
        // SAFETY: delegated with the same arguments.
        Some(access) => unsafe { access(base, name, flags, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_full_pathname(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    out_len: c_int,
    out: *mut c_char,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xFullPathname {
        // SAFETY: delegated with the same arguments.
        Some(full_pathname) => unsafe { full_pathname(base, name, out_len, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_dlopen(vfs: *mut sqlite3_vfs, filename: *const c_char) -> *mut c_void {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xDlOpen {
        // SAFETY: delegated with the same arguments.
        Some(dlopen) => unsafe { dlopen(base, filename) },
        None => ptr::null_mut(),
    }
}

unsafe extern "C" fn enc_dlerror(vfs: *mut sqlite3_vfs, n: c_int, msg: *mut c_char) {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    if let Some(dlerror) = vfs_methods.xDlError {
        // SAFETY: delegated with the same arguments.
        unsafe { dlerror(base, n, msg) };
    }
}

unsafe extern "C" fn enc_dlsym(
    vfs: *mut sqlite3_vfs,
    handle: *mut c_void,
    symbol: *const c_char,
) -> Option<unsafe extern "C" fn(*mut sqlite3_vfs, *mut c_void, *const c_char)> {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xDlSym {
        // SAFETY: delegated with the same arguments.
        Some(dlsym) => unsafe { dlsym(base, handle, symbol) },
        None => None,
    }
}

unsafe extern "C" fn enc_dlclose(vfs: *mut sqlite3_vfs, handle: *mut c_void) {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    if let Some(dlclose) = vfs_methods.xDlClose {
        // SAFETY: delegated with the same arguments.
        unsafe { dlclose(base, handle) };
    }
}

unsafe extern "C" fn enc_randomness(vfs: *mut sqlite3_vfs, n: c_int, out: *mut c_char) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xRandomness {
        // SAFETY: delegated with the same arguments.
        Some(randomness) => unsafe { randomness(base, n, out) },
        None => 0,
    }
}

unsafe extern "C" fn enc_sleep(vfs: *mut sqlite3_vfs, micros: c_int) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xSleep {
        // SAFETY: delegated with the same arguments.
        Some(sleep) => unsafe { sleep(base, micros) },
        None => 0,
    }
}

unsafe extern "C" fn enc_current_time(vfs: *mut sqlite3_vfs, out: *mut f64) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xCurrentTime {
        // SAFETY: delegated with the same arguments.
        Some(current_time) => unsafe { current_time(base, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_get_last_error(
    vfs: *mut sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xGetLastError {
        // SAFETY: delegated with the same arguments.
        Some(get_last_error) => unsafe { get_last_error(base, n, out) },
        None => 0,
    }
}

unsafe extern "C" fn enc_current_time_int64(
    vfs: *mut sqlite3_vfs,
    out: *mut sqlite3_int64,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xCurrentTimeInt64 {
        // SAFETY: delegated with the same arguments.
        Some(current_time) => unsafe { current_time(base, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_set_system_call(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    call: ffi::sqlite3_syscall_ptr,
) -> c_int {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xSetSystemCall {
        // SAFETY: delegated with the same arguments.
        Some(set) => unsafe { set(base, name, call) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn enc_get_system_call(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
) -> ffi::sqlite3_syscall_ptr {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xGetSystemCall {
        // SAFETY: delegated with the same arguments.
        Some(get) => unsafe { get(base, name) },
        None => None,
    }
}

unsafe extern "C" fn enc_next_system_call(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
) -> *const c_char {
    let base = base_vfs(vfs);
    let vfs_methods = base_methods_of(base);
    match vfs_methods.xNextSystemCall {
        // SAFETY: delegated with the same arguments.
        Some(next) => unsafe { next(base, name) },
        None => ptr::null(),
    }
}

// ---------------------------------------------------------------------------
// Test-only hooks
// ---------------------------------------------------------------------------

/// Reads the plaintext prefix of a stream file and returns its nonce.
fn stream_nonce_on_disk(path: &str) -> Option<[u8; STREAM_NONCE_LEN]> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() < STREAM_PREFIX || &bytes[..8] != STREAM_MAGIC {
        return None;
    }
    bytes[STREAM_NONCE_OFF..STREAM_NONCE_OFF + STREAM_NONCE_LEN]
        .try_into()
        .ok()
}

/// Test-only: drives one `xWrite` that may span several pages of a main
/// database through the registered `enc` VFS, then reads the range back and
/// compares it with the input.
///
/// `truncate_to` < 0 skips the truncate. `verify_page1` != 0 additionally reads
/// page 1 and checks that it still carries a valid SQLite header. Returns 0 on
/// success or a SQLite result code.
///
/// # Safety
/// `path` must be a NUL-terminated string; `data` must be readable for
/// `data_len` bytes (or null when `data_len` is 0).
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_test_multipage_write(
    path: *const c_char,
    truncate_to: sqlite3_int64,
    offset: sqlite3_int64,
    data: *const u8,
    data_len: c_int,
    verify_page1: c_int,
) -> c_int {
    if path.is_null() || offset < 0 || data_len < 0 || (data_len > 0 && data.is_null()) {
        return ffi::SQLITE_MISUSE;
    }
    // SAFETY: SQLite core is initialized; the VFS we registered may still be
    // absent if the extension was not loaded through a connection.
    let vfs = unsafe { ffi::sqlite3_vfs_find(VFS_NAME.as_ptr() as *const c_char) };
    if vfs.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: `path` is a NUL-terminated string per the contract above.
    let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(text) => text,
        Err(_) => return ffi::SQLITE_MISUSE,
    };
    let Ok(name) = std::ffi::CString::new(path_str) else {
        return ffi::SQLITE_MISUSE;
    };
    let input: &[u8] = if data_len == 0 {
        &[]
    } else {
        // SAFETY: the caller guarantees `data` is readable for `data_len`.
        unsafe { std::slice::from_raw_parts(data, data_len as usize) }
    };

    // SAFETY: `vfs` is the live VFS instance registered by this module.
    let vfs_ref = unsafe { &*vfs };
    let words = (vfs_ref.szOsFile as usize).div_ceil(8);
    let storage = vec![0u64; words.max(1)];
    let file = storage.as_ptr() as *mut sqlite3_file;
    let mut out_flags: c_int = 0;
    let flags = ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_MAIN_DB;
    let rc = match vfs_ref.xOpen {
        // SAFETY: `file` points at `szOsFile` bytes of aligned storage.
        Some(open) => unsafe { open(vfs, name.as_ptr(), file, flags, &mut out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc != SQLITE_OK {
        return rc;
    }
    // SAFETY: xOpen succeeded, so the methods table is installed.
    let io = unsafe { &*(*file).pMethods };

    let mut result = SQLITE_OK;
    if truncate_to >= 0 {
        result = match io.xTruncate {
            // SAFETY: valid open file handle.
            Some(truncate) => unsafe { truncate(file, truncate_to) },
            None => ffi::SQLITE_IOERR_TRUNCATE,
        };
    }
    if result == SQLITE_OK && !input.is_empty() {
        result = match io.xWrite {
            // SAFETY: the buffer is valid for its length and the handle is open.
            Some(write) => unsafe {
                write(
                    file,
                    input.as_ptr() as *const c_void,
                    input.len() as c_int,
                    offset,
                )
            },
            None => ffi::SQLITE_IOERR_WRITE,
        };
    }
    let mut readback = vec![0u8; input.len()];
    if result == SQLITE_OK && !input.is_empty() {
        result = match io.xRead {
            // SAFETY: the buffer is valid for its length and the handle is open.
            Some(read) => unsafe {
                read(
                    file,
                    readback.as_mut_ptr() as *mut c_void,
                    readback.len() as c_int,
                    offset,
                )
            },
            None => ffi::SQLITE_IOERR_READ,
        };
    }
    if result == SQLITE_OK && readback != input {
        result = ffi::SQLITE_CORRUPT;
    }
    if result == SQLITE_OK && verify_page1 != 0 {
        let mut page1 = [0u8; PAGE_SIZE];
        result = match io.xRead {
            // SAFETY: `page1` is exactly one page and the handle is open.
            Some(read) => unsafe {
                read(
                    file,
                    page1.as_mut_ptr() as *mut c_void,
                    PAGE_SIZE as c_int,
                    0,
                )
            },
            None => ffi::SQLITE_IOERR_READ,
        };
        if result == SQLITE_OK
            && (&page1[..16] != b"SQLite format 3\0" || page1[20] as usize != RESERVE)
        {
            result = ffi::SQLITE_CORRUPT;
        }
    }
    if let Some(close) = io.xClose {
        // SAFETY: the handle is open and is closed exactly once here.
        unsafe { close(file) };
    }
    result
}

/// Test-only: writes a stream file, shrinks it, then writes again at the old
/// end. The nonce before and after the shrink are copied to `out_before` and
/// `out_after` (16 bytes each) so the caller can assert it was rotated.
///
/// # Safety
/// `path` must be a NUL-terminated string; both out pointers must be valid for
/// 16 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_test_stream_rekey(
    path: *const c_char,
    out_before: *mut u8,
    out_after: *mut u8,
) -> c_int {
    if path.is_null() || out_before.is_null() || out_after.is_null() {
        return ffi::SQLITE_MISUSE;
    }
    // SAFETY: SQLite core is initialized and `path` is NUL-terminated.
    let vfs = unsafe { ffi::sqlite3_vfs_find(VFS_NAME.as_ptr() as *const c_char) };
    if vfs.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: `path` is NUL-terminated per the contract above.
    let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(text) => text,
        Err(_) => return ffi::SQLITE_MISUSE,
    };
    let Ok(name) = std::ffi::CString::new(path_str) else {
        return ffi::SQLITE_MISUSE;
    };
    // SAFETY: `vfs` is the live VFS instance registered by this module.
    let vfs_ref = unsafe { &*vfs };
    let flags =
        ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_TEMP_JOURNAL;

    let words = (vfs_ref.szOsFile as usize).div_ceil(8);
    let storage = vec![0u64; words.max(1)];
    let file = storage.as_ptr() as *mut sqlite3_file;
    let mut out_flags: c_int = 0;
    let rc = match vfs_ref.xOpen {
        // SAFETY: `file` points at `szOsFile` bytes of aligned storage.
        Some(open) => unsafe { open(vfs, name.as_ptr(), file, flags, &mut out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc != SQLITE_OK {
        return rc;
    }
    // SAFETY: xOpen succeeded, so the methods table is installed.
    let io = unsafe { &*(*file).pMethods };
    let initial = vec![0x5Au8; 2 * PAGE_SIZE];
    let mut result = match io.xWrite {
        // SAFETY: the buffer is valid and the handle is open.
        Some(write) => unsafe {
            write(
                file,
                initial.as_ptr() as *const c_void,
                initial.len() as c_int,
                0,
            )
        },
        None => ffi::SQLITE_IOERR_WRITE,
    };
    if let Some(close) = io.xClose {
        // SAFETY: the handle is open and is closed exactly once here.
        unsafe { close(file) };
    }
    if result != SQLITE_OK {
        return result;
    }
    let Some(before) = stream_nonce_on_disk(path_str) else {
        return ffi::SQLITE_CORRUPT;
    };

    // Second session: shrink to one page, then write again at offset 4096.
    let storage = vec![0u64; words.max(1)];
    let file = storage.as_ptr() as *mut sqlite3_file;
    let rc = match vfs_ref.xOpen {
        // SAFETY: `file` points at `szOsFile` bytes of aligned storage.
        Some(open) => unsafe { open(vfs, name.as_ptr(), file, flags, &mut out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc != SQLITE_OK {
        return rc;
    }
    // SAFETY: xOpen succeeded, so the methods table is installed.
    let io = unsafe { &*(*file).pMethods };
    result = match io.xTruncate {
        // SAFETY: valid open file handle.
        Some(truncate) => unsafe { truncate(file, PAGE_SIZE as sqlite3_int64) },
        None => ffi::SQLITE_IOERR_TRUNCATE,
    };
    if result == SQLITE_OK {
        let tail = vec![0xA5u8; PAGE_SIZE];
        result = match io.xWrite {
            // SAFETY: the buffer is valid and the handle is open.
            Some(write) => unsafe {
                write(
                    file,
                    tail.as_ptr() as *const c_void,
                    tail.len() as c_int,
                    PAGE_SIZE as sqlite3_int64,
                )
            },
            None => ffi::SQLITE_IOERR_WRITE,
        };
    }
    if let Some(close) = io.xClose {
        // SAFETY: the handle is open and is closed exactly once here.
        unsafe { close(file) };
    }
    if result != SQLITE_OK {
        return result;
    }
    let Some(after) = stream_nonce_on_disk(path_str) else {
        return ffi::SQLITE_CORRUPT;
    };
    // SAFETY: the caller guarantees both out pointers are valid for 16 bytes.
    unsafe {
        ptr::copy_nonoverlapping(before.as_ptr(), out_before, STREAM_NONCE_LEN);
        ptr::copy_nonoverlapping(after.as_ptr(), out_after, STREAM_NONCE_LEN);
    }
    SQLITE_OK
}

/// Test-only: writes a two-page stream file, shrinks it to one page and then
/// asks to extend it back. Returns the result of the extension, which must be
/// `SQLITE_IOERR_TRUNCATE` (the old keystream was already spent).
///
/// # Safety
/// `path` must be a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_test_stream_shrink_extend(
    path: *const c_char,
) -> c_int {
    if path.is_null() {
        return ffi::SQLITE_MISUSE;
    }
    // SAFETY: SQLite core is initialized and `path` is NUL-terminated.
    let vfs = unsafe { ffi::sqlite3_vfs_find(VFS_NAME.as_ptr() as *const c_char) };
    if vfs.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: `path` is NUL-terminated per the contract above.
    let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(text) => text,
        Err(_) => return ffi::SQLITE_MISUSE,
    };
    let Ok(name) = std::ffi::CString::new(path_str) else {
        return ffi::SQLITE_MISUSE;
    };
    // SAFETY: `vfs` is the live VFS instance registered by this module.
    let vfs_ref = unsafe { &*vfs };
    let flags =
        ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE | ffi::SQLITE_OPEN_TEMP_JOURNAL;
    let words = (vfs_ref.szOsFile as usize).div_ceil(8);
    let storage = vec![0u64; words.max(1)];
    let file = storage.as_ptr() as *mut sqlite3_file;
    let mut out_flags: c_int = 0;
    let rc = match vfs_ref.xOpen {
        // SAFETY: `file` points at `szOsFile` bytes of aligned storage.
        Some(open) => unsafe { open(vfs, name.as_ptr(), file, flags, &mut out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc != SQLITE_OK {
        return rc;
    }
    // SAFETY: xOpen succeeded, so the methods table is installed.
    let io = unsafe { &*(*file).pMethods };
    let initial = vec![0x5Au8; 2 * PAGE_SIZE];
    let mut result = match io.xWrite {
        // SAFETY: the buffer is valid and the handle is open.
        Some(write) => unsafe {
            write(
                file,
                initial.as_ptr() as *const c_void,
                initial.len() as c_int,
                0,
            )
        },
        None => ffi::SQLITE_IOERR_WRITE,
    };
    if result == SQLITE_OK {
        result = match io.xTruncate {
            // SAFETY: valid open file handle.
            Some(truncate) => unsafe { truncate(file, PAGE_SIZE as sqlite3_int64) },
            None => ffi::SQLITE_IOERR_TRUNCATE,
        };
    }
    if result == SQLITE_OK {
        // Extending now would rewrite zeros with the already-spent nonce.
        result = match io.xTruncate {
            // SAFETY: valid open file handle.
            Some(truncate) => unsafe { truncate(file, (2 * PAGE_SIZE) as sqlite3_int64) },
            None => ffi::SQLITE_IOERR_TRUNCATE,
        };
    }
    if let Some(close) = io.xClose {
        // SAFETY: the handle is open and is closed exactly once here.
        unsafe { close(file) };
    }
    result
}

/// Test-only: opens `path` as a main journal through the `enc` VFS and closes
/// it again, returning the open result. Used to prove that `SQLITE_ENC_KEY` is
/// ignored while the keyring already holds keys.
///
/// # Safety
/// `path` must be a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn sqlite_everything_enc_test_open_journal(path: *const c_char) -> c_int {
    if path.is_null() {
        return ffi::SQLITE_MISUSE;
    }
    // SAFETY: SQLite core is initialized and `path` is NUL-terminated.
    let vfs = unsafe { ffi::sqlite3_vfs_find(VFS_NAME.as_ptr() as *const c_char) };
    if vfs.is_null() {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: `path` is NUL-terminated per the contract above.
    let path_str = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(text) => text,
        Err(_) => return ffi::SQLITE_MISUSE,
    };
    let Ok(name) = std::ffi::CString::new(path_str) else {
        return ffi::SQLITE_MISUSE;
    };
    // SAFETY: `vfs` is the live VFS instance registered by this module.
    let vfs_ref = unsafe { &*vfs };
    let flags = ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_MAIN_JOURNAL;
    let words = (vfs_ref.szOsFile as usize).div_ceil(8);
    let storage = vec![0u64; words.max(1)];
    let file = storage.as_ptr() as *mut sqlite3_file;
    let mut out_flags: c_int = 0;
    let rc = match vfs_ref.xOpen {
        // SAFETY: `file` points at `szOsFile` bytes of aligned storage.
        Some(open) => unsafe { open(vfs, name.as_ptr(), file, flags, &mut out_flags) },
        None => ffi::SQLITE_NOTFOUND,
    };
    if rc == SQLITE_OK {
        // SAFETY: xOpen succeeded, so the methods table is installed.
        if let Some(close) = unsafe { &*(*file).pMethods }.xClose {
            // SAFETY: the handle is open and is closed exactly once here.
            unsafe { close(file) };
        }
    }
    rc
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------
fn make_vfs(base: *mut sqlite3_vfs) -> sqlite3_vfs {
    // SAFETY: zeroed is a valid starting point (all-optional fields), then we
    // fill every field we rely on.
    let mut vfs: sqlite3_vfs = unsafe { std::mem::zeroed() };
    vfs.iVersion = 3;
    vfs.szOsFile = std::mem::size_of::<EncFile>() as c_int;
    // SAFETY: base is a valid VFS for the process lifetime.
    vfs.mxPathname = unsafe { (*base).mxPathname };
    vfs.zName = VFS_NAME.as_ptr() as *const c_char;
    vfs.pAppData = base as *mut c_void;
    vfs.xOpen = Some(enc_open);
    vfs.xDelete = Some(enc_delete);
    vfs.xAccess = Some(enc_access);
    vfs.xFullPathname = Some(enc_full_pathname);
    vfs.xDlOpen = Some(enc_dlopen);
    vfs.xDlError = Some(enc_dlerror);
    vfs.xDlSym = Some(enc_dlsym);
    vfs.xDlClose = Some(enc_dlclose);
    vfs.xRandomness = Some(enc_randomness);
    vfs.xSleep = Some(enc_sleep);
    vfs.xCurrentTime = Some(enc_current_time);
    vfs.xGetLastError = Some(enc_get_last_error);
    vfs.xCurrentTimeInt64 = Some(enc_current_time_int64);
    vfs.xSetSystemCall = Some(enc_set_system_call);
    vfs.xGetSystemCall = Some(enc_get_system_call);
    vfs.xNextSystemCall = Some(enc_next_system_call);
    vfs
}

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    register_rekey(db)?;
    register_backup(db)?;
    static REGISTER_LOCK: Mutex<()> = Mutex::new(());
    let _guard = match REGISTER_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    // SAFETY: SQLite VFS APIs are thread-safe; we hold our own lock to make
    // the find-then-register sequence atomic.
    unsafe {
        if !ffi::sqlite3_vfs_find(VFS_NAME.as_ptr() as *const c_char).is_null() {
            return Ok(());
        }
        let base = ffi::sqlite3_vfs_find(ptr::null());
        if base.is_null() {
            return Ok(());
        }
        let vfs = Box::into_raw(Box::new(make_vfs(base)));
        if ffi::sqlite3_vfs_register(vfs, 0) != SQLITE_OK {
            // SAFETY: registration failed, so nobody else owns the pointer.
            drop(Box::from_raw(vfs));
        }
    }
    Ok(())
}
