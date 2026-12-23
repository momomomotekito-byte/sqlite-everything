//! Compressing VFS (`comp`): transparent page-level compression.
//!
//! This is the Rust equivalent of SQLite's `ZIPVFS`/CEROD idea:
//!
//! * the logical file is split into 4096-byte pages;
//! * every page is zlib-compressed on its own and stored as a self-describing
//!   record: a 40-byte header (magic, page number, original length, stored
//!   length, capacity, CRC32, flags) followed by the payload;
//! * a record never exceeds `4096 + 40` bytes, so one page is always one
//!   bounded slot, but the slot is written at its *actual* length instead of
//!   padded to the maximum. Padding every page would make the file larger than
//!   the plain database and defeat the purpose;
//! * pages are located through an in-memory page map that is rebuilt by
//!   scanning the records when the file is opened (records are appended in
//!   order and a later record for the same page supersedes an earlier one);
//! * rewrites reuse the existing record when the new payload fits in its
//!   capacity, otherwise a new record is appended. `xTruncate` compacts the
//!   file so deleted pages do not linger;
//! * the CRC32 covers the page number and the original length as well as the
//!   data, so a page cannot be swapped with another one unnoticed.
//!
//! The VFS is registered as `comp` (non-default) and wraps the platform
//! default VFS. Only main database files are compressed: journals and
//! temporary files are passed through untouched, which keeps SQLite's
//! rollback and hot-journal recovery byte-exact. WAL is refused: the file
//! methods omit `xShmMap`, so SQLite refuses the switch before it rewrites the
//! database header.
//!
//! Usage: `file:db.sqlite?vfs=comp`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::Mutex;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::ffi::{
    self, sqlite3_file, sqlite3_int64, sqlite3_io_methods, sqlite3_vfs, SQLITE_OK,
};
use rusqlite::Connection;

// ---------------------------------------------------------------------------
// Format constants
// ---------------------------------------------------------------------------

/// Logical page size handled by the codec.
const PAGE: usize = 4096;
/// Size of the per-page record header.
const HDR_LEN: usize = 40;

const MAGIC: &[u8; 8] = b"SQCMP001";
/// Header flag: payload is zlib-compressed.
const FLAG_ZLIB: u32 = 0x1;

/// Name the VFS is registered under.
static VFS_NAME: &[u8] = b"comp\0";

// ---------------------------------------------------------------------------
// CRC32 (IEEE 802.3, the polynomial used by zlib)
// ---------------------------------------------------------------------------

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = crc32_table();

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc = CRC32_TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

/// CRC32 over `page_no || orig_len || data`, binding a payload to its page.
fn page_crc(page_no: u64, orig_len: u32, data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    crc = crc32_update(crc, &page_no.to_le_bytes());
    crc = crc32_update(crc, &orig_len.to_le_bytes());
    crc = crc32_update(crc, data);
    crc ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------------------
// Header codec
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Fields {
    page_no: u64,
    orig_len: u32,
    stored_len: u32,
    capacity: u32,
    crc: u32,
    flags: u32,
}

fn encode_header(fields: Fields) -> [u8; HDR_LEN] {
    let mut out = [0u8; HDR_LEN];
    out[0..8].copy_from_slice(MAGIC);
    out[8..16].copy_from_slice(&fields.page_no.to_le_bytes());
    out[16..20].copy_from_slice(&fields.orig_len.to_le_bytes());
    out[20..24].copy_from_slice(&fields.stored_len.to_le_bytes());
    out[24..28].copy_from_slice(&fields.capacity.to_le_bytes());
    out[28..32].copy_from_slice(&fields.crc.to_le_bytes());
    out[32..36].copy_from_slice(&fields.flags.to_le_bytes());
    out
}

fn parse_header(hdr: &[u8; HDR_LEN]) -> Option<Fields> {
    if &hdr[0..8] != MAGIC {
        return None;
    }
    Some(Fields {
        page_no: u64::from_le_bytes(hdr[8..16].try_into().ok()?),
        orig_len: u32::from_le_bytes(hdr[16..20].try_into().ok()?),
        stored_len: u32::from_le_bytes(hdr[20..24].try_into().ok()?),
        capacity: u32::from_le_bytes(hdr[24..28].try_into().ok()?),
        crc: u32::from_le_bytes(hdr[28..32].try_into().ok()?),
        flags: u32::from_le_bytes(hdr[32..36].try_into().ok()?),
    })
}

// ---------------------------------------------------------------------------
// zlib helpers
// ---------------------------------------------------------------------------

fn zlib_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

fn zlib_decompress(data: &[u8], expected: usize) -> Option<Vec<u8>> {
    // Cap the output at the expected size + 1: a corrupt header must not turn
    // a tiny record into a decompression bomb.
    let mut out = Vec::with_capacity(expected);
    ZlibDecoder::new(data)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;
    if out.len() == expected {
        Some(out)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// File handle
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Main database file: pages go through the compressor.
    MainDb,
    /// Journal/WAL/temp file: delegated 1:1 to the wrapped VFS.
    PassThrough,
}

/// One live page record.
struct PageEntry {
    offset: u64,
    capacity: u32,
    orig_len: u32,
}

/// Per-handle layout state.
struct State {
    map: BTreeMap<u64, PageEntry>,
    /// Logical (uncompressed) file size.
    logical: u64,
    /// End of the last valid record; appends go here.
    append: u64,
    /// Physical file size as of the last scan/update.
    physical: u64,
    /// The file has bytes past `append` (torn tail from a crash): truncate
    /// before appending so the next scan does not stop early.
    dirty_tail: bool,
}

impl State {
    fn logical_from_map(map: &BTreeMap<u64, PageEntry>) -> u64 {
        map.iter()
            .map(|(page, entry)| page * PAGE as u64 + entry.orig_len as u64)
            .max()
            .unwrap_or(0)
    }
}

/// Our `sqlite3_file`: SQLite's view (methods table) followed by a pointer to
/// the private state.
#[repr(C)]
struct CompFile {
    base: sqlite3_file,
    inner: *mut Inner,
}

struct Inner {
    /// 8-byte aligned storage for the wrapped VFS's `sqlite3_file`. Only ever
    /// accessed through `base_file`, but it must stay alive while open.
    _storage: Box<[u64]>,
    base_file: *mut sqlite3_file,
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

fn io_read(inner: &Inner, buf: &mut [u8], offset: u64) -> c_int {
    match inner.base_methods().xRead {
        // SAFETY: the buffer is valid for its length and the wrapped handle is
        // open; offset is a valid file position.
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

fn io_write(inner: &Inner, buf: &[u8], offset: u64) -> c_int {
    match inner.base_methods().xWrite {
        // SAFETY: the buffer is valid for its length and the wrapped handle is
        // open; offset is a valid file position.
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

/// Reads exactly `buf.len()` bytes or fails. A short read means the record is
/// shorter than its header claims, i.e. corruption.
fn io_read_exact(inner: &Inner, buf: &mut [u8], offset: u64) -> Result<(), c_int> {
    let rc = io_read(inner, buf, offset);
    if rc == SQLITE_OK {
        Ok(())
    } else if rc == ffi::SQLITE_IOERR_SHORT_READ {
        Err(ffi::SQLITE_CORRUPT)
    } else {
        Err(rc)
    }
}

fn io_truncate(inner: &Inner, size: u64) -> c_int {
    match inner.base_methods().xTruncate {
        // SAFETY: valid wrapped file handle.
        Some(truncate) => unsafe { truncate(inner.base_file, size as sqlite3_int64) },
        None => ffi::SQLITE_IOERR_TRUNCATE,
    }
}

fn io_file_size(inner: &Inner) -> Result<u64, c_int> {
    let mut size: sqlite3_int64 = 0;
    let rc = match inner.base_methods().xFileSize {
        // SAFETY: `size` is a valid out pointer and the handle is open.
        Some(file_size) => unsafe { file_size(inner.base_file, &mut size) },
        None => ffi::SQLITE_IOERR_FSTAT,
    };
    if rc == SQLITE_OK {
        Ok(size as u64)
    } else {
        Err(rc)
    }
}

fn io_sync(inner: &Inner, flags: c_int) -> c_int {
    match inner.base_methods().xSync {
        // SAFETY: valid wrapped file handle.
        Some(sync) => unsafe { sync(inner.base_file, flags) },
        None => ffi::SQLITE_IOERR_FSYNC,
    }
}

// ---------------------------------------------------------------------------
// Layout scan and page record codec
// ---------------------------------------------------------------------------

fn valid_fields(fields: Fields, physical: u64) -> bool {
    fields.page_no >= 1
        && fields.page_no <= physical
        && fields.orig_len >= 1
        && fields.orig_len as usize <= PAGE
        && fields.stored_len <= fields.capacity
        && fields.capacity as usize <= PAGE
}

/// Scans every record from the start and rebuilds the page map. A record that
/// does not parse ends the scan (torn tail after a crash); only a bad first
/// record is reported as `SQLITE_NOTADB`.
fn scan_layout(inner: &Inner) -> Result<State, c_int> {
    let physical = io_file_size(inner)?;
    let mut map: BTreeMap<u64, PageEntry> = BTreeMap::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; HDR_LEN];
    while pos + HDR_LEN as u64 <= physical {
        if io_read_exact(inner, &mut hdr, pos).is_err() {
            break;
        }
        let Some(fields) = parse_header(&hdr) else {
            if pos == 0 {
                return Err(ffi::SQLITE_NOTADB);
            }
            break;
        };
        if !valid_fields(fields, physical) {
            if pos == 0 {
                return Err(ffi::SQLITE_NOTADB);
            }
            break;
        }
        if pos + HDR_LEN as u64 + fields.capacity as u64 > physical {
            break;
        }
        map.insert(
            fields.page_no - 1,
            PageEntry {
                offset: pos,
                capacity: fields.capacity,
                orig_len: fields.orig_len,
            },
        );
        pos += HDR_LEN as u64 + fields.capacity as u64;
    }
    if physical > 0 && pos == 0 {
        return Err(ffi::SQLITE_NOTADB);
    }
    Ok(State {
        logical: State::logical_from_map(&map),
        map,
        append: pos,
        physical,
        dirty_tail: pos < physical,
    })
}

/// Re-scans when the physical size changed (another connection/process wrote).
fn refresh(inner: &Inner, state: &mut State) -> c_int {
    let physical = match io_file_size(inner) {
        Ok(size) => size,
        Err(rc) => return rc,
    };
    if physical == state.physical {
        return SQLITE_OK;
    }
    match scan_layout(inner) {
        Ok(fresh) => {
            *state = fresh;
            SQLITE_OK
        }
        Err(rc) => rc,
    }
}

/// Reads one logical page. Missing pages yield an empty (length 0) page; the
/// caller decides whether that is a hole or a legitimate sparse region.
fn read_page(inner: &Inner, state: &State, page_index: u64) -> Result<(usize, [u8; PAGE]), c_int> {
    let mut out = [0u8; PAGE];
    let Some(entry) = state.map.get(&page_index) else {
        return Ok((0, out));
    };
    let mut hdr = [0u8; HDR_LEN];
    io_read_exact(inner, &mut hdr, entry.offset)?;
    let fields = parse_header(&hdr).ok_or(ffi::SQLITE_CORRUPT)?;
    if fields.page_no != page_index + 1
        || fields.capacity != entry.capacity
        || !valid_fields(fields, state.physical)
    {
        return Err(ffi::SQLITE_CORRUPT);
    }
    let orig_len = fields.orig_len as usize;
    let stored_len = fields.stored_len as usize;
    let mut payload = [0u8; PAGE];
    io_read_exact(
        inner,
        &mut payload[..stored_len],
        entry.offset + HDR_LEN as u64,
    )?;
    if fields.flags & FLAG_ZLIB != 0 {
        let decoded =
            zlib_decompress(&payload[..stored_len], orig_len).ok_or(ffi::SQLITE_CORRUPT)?;
        out[..orig_len].copy_from_slice(&decoded);
    } else {
        if stored_len != orig_len {
            return Err(ffi::SQLITE_CORRUPT);
        }
        out[..orig_len].copy_from_slice(&payload[..orig_len]);
    }
    if page_crc(fields.page_no, fields.orig_len, &out[..orig_len]) != fields.crc {
        return Err(ffi::SQLITE_CORRUPT);
    }
    Ok((orig_len, out))
}

/// Encodes and writes one page, reusing the old record when the payload fits.
fn store_page(inner: &Inner, state: &mut State, page_index: u64, data: &[u8]) -> c_int {
    if data.is_empty() || data.len() > PAGE {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let orig_len = data.len() as u32;
    let crc = page_crc(page_index + 1, orig_len, data);
    let (flags, payload) = match zlib_compress(data) {
        Some(compressed) if compressed.len() < data.len() => (FLAG_ZLIB, compressed),
        _ => (0u32, data.to_vec()),
    };
    let stored_len = payload.len() as u32;

    if let Some(entry) = state.map.get_mut(&page_index) {
        if stored_len <= entry.capacity {
            let fields = Fields {
                page_no: page_index + 1,
                orig_len,
                stored_len,
                capacity: entry.capacity,
                crc,
                flags,
            };
            let hdr = encode_header(fields);
            let rc = io_write(inner, &hdr, entry.offset);
            if rc != SQLITE_OK {
                return rc;
            }
            let rc = io_write(inner, &payload, entry.offset + HDR_LEN as u64);
            if rc != SQLITE_OK {
                return rc;
            }
            entry.orig_len = orig_len;
            let end = page_index * PAGE as u64 + orig_len as u64;
            if end > state.logical {
                state.logical = end;
            }
            return SQLITE_OK;
        }
    }

    // Append a fresh record.
    if state.dirty_tail {
        let rc = io_truncate(inner, state.append);
        if rc != SQLITE_OK {
            return rc;
        }
        state.physical = state.append;
        state.dirty_tail = false;
    }
    let offset = state.append;
    let fields = Fields {
        page_no: page_index + 1,
        orig_len,
        stored_len,
        capacity: stored_len,
        crc,
        flags,
    };
    let hdr = encode_header(fields);
    let rc = io_write(inner, &hdr, offset);
    if rc != SQLITE_OK {
        return rc;
    }
    let rc = io_write(inner, &payload, offset + HDR_LEN as u64);
    if rc != SQLITE_OK {
        return rc;
    }
    state.append = offset + HDR_LEN as u64 + stored_len as u64;
    state.physical = state.append;
    state.map.insert(
        page_index,
        PageEntry {
            offset,
            capacity: stored_len,
            orig_len,
        },
    );
    let end = page_index * PAGE as u64 + orig_len as u64;
    if end > state.logical {
        state.logical = end;
    }
    SQLITE_OK
}

/// Rewrites the live records compactly at the start of the file and truncates
/// the rest. Called by `xTruncate` so deleted pages do not linger.
fn compact(inner: &Inner, state: &mut State) -> c_int {
    let entries: Vec<(u64, u64, u32, u32)> = state
        .map
        .iter()
        .map(|(page, entry)| (*page, entry.offset, entry.capacity, entry.orig_len))
        .collect();
    let mut write_off = 0u64;
    let mut new_map = BTreeMap::new();
    for (page, old_offset, capacity, orig_len) in entries {
        let len = HDR_LEN + capacity as usize;
        let mut buf = vec![0u8; len];
        // Safe to read ahead: the record currently at `old_offset` is never
        // overwritten by earlier writes, whose end is `write_off <= old_offset`.
        if let Err(rc) = io_read_exact(inner, &mut buf, old_offset) {
            return rc;
        }
        let rc = io_write(inner, &buf, write_off);
        if rc != SQLITE_OK {
            return rc;
        }
        new_map.insert(
            page,
            PageEntry {
                offset: write_off,
                capacity,
                orig_len,
            },
        );
        write_off += len as u64;
    }
    let rc = io_truncate(inner, write_off);
    if rc != SQLITE_OK {
        return rc;
    }
    state.map = new_map;
    state.append = write_off;
    state.physical = write_off;
    state.dirty_tail = false;
    SQLITE_OK
}

// ---------------------------------------------------------------------------
// Logical file operations
// ---------------------------------------------------------------------------

fn read_logical(inner: &Inner, state: &State, out: &mut [u8], offset: u64) -> c_int {
    let amt = out.len() as u64;
    if amt == 0 {
        return SQLITE_OK;
    }
    let logical = state.logical;
    if offset >= logical {
        out.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    let avail = amt.min(logical - offset);
    let mut done = 0u64;
    while done < avail {
        let pos = offset + done;
        let page_index = pos / PAGE as u64;
        let within = (pos % PAGE as u64) as usize;
        let take = ((PAGE - within) as u64).min(avail - done) as usize;
        match read_page(inner, state, page_index) {
            Ok((page_len, page)) => {
                if page_index * (PAGE as u64) < logical && page_len == 0 {
                    // A page inside the logical size must exist.
                    return ffi::SQLITE_CORRUPT;
                }
                let copy = take.min(page_len.saturating_sub(within));
                if copy > 0 {
                    out[done as usize..done as usize + copy]
                        .copy_from_slice(&page[within..within + copy]);
                }
                // Bytes past the stored page length stay zero (partial page).
            }
            Err(rc) => return rc,
        }
        done += take as u64;
    }
    if avail < amt {
        out[avail as usize..].fill(0);
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        SQLITE_OK
    }
}

fn write_logical(inner: &Inner, state: &mut State, data: &[u8], offset: u64) -> c_int {
    if data.is_empty() {
        return SQLITE_OK;
    }
    let old = state.logical;
    let write_end = offset + data.len() as u64;
    let new_end = old.max(write_end);
    // When writing past the end, start from the page containing the old end so
    // the gap is materialized as zero pages instead of a hole.
    let first = if offset > old {
        old / PAGE as u64
    } else {
        offset / PAGE as u64
    };
    let last = (new_end - 1) / PAGE as u64;
    for page_index in first..=last {
        let page_start = page_index * PAGE as u64;
        let mut page = match read_page(inner, state, page_index) {
            Ok((_, page)) => page,
            Err(rc) => return rc,
        };
        let dstart = offset.max(page_start);
        let dend = write_end.min(page_start + PAGE as u64);
        if dstart < dend {
            let from = (dstart - offset) as usize;
            let to = (dend - offset) as usize;
            let base = (dstart - page_start) as usize;
            page[base..base + (to - from)].copy_from_slice(&data[from..to]);
        }
        let valid = ((new_end - page_start) as usize).min(PAGE);
        let rc = store_page(inner, state, page_index, &page[..valid]);
        if rc != SQLITE_OK {
            return rc;
        }
    }
    state.logical = new_end;
    SQLITE_OK
}

fn truncate_logical(inner: &Inner, state: &mut State, size: u64) -> c_int {
    let old = state.logical;
    if size == old {
        return SQLITE_OK;
    }
    if size < old {
        state.map.retain(|page, _| page * (PAGE as u64) < size);
        if !size.is_multiple_of(PAGE as u64) {
            // The new last page is partial: rewrite it so its header records
            // the shorter length.
            let page_index = size / PAGE as u64;
            match read_page(inner, state, page_index) {
                Ok((_, page)) => {
                    let keep = (size - page_index * PAGE as u64) as usize;
                    let rc = store_page(inner, state, page_index, &page[..keep]);
                    if rc != SQLITE_OK {
                        return rc;
                    }
                }
                Err(rc) => return rc,
            }
        }
        let rc = compact(inner, state);
        if rc != SQLITE_OK {
            return rc;
        }
    } else {
        // Extending truncate: materialize the new pages as zeros.
        let first = old / PAGE as u64;
        let last = (size - 1) / PAGE as u64;
        for page_index in first..=last {
            let page_start = page_index * PAGE as u64;
            let mut page = match read_page(inner, state, page_index) {
                Ok((_, page)) => page,
                Err(rc) => return rc,
            };
            let valid = ((size - page_start) as usize).min(PAGE);
            page[valid..].fill(0);
            let rc = store_page(inner, state, page_index, &page[..valid]);
            if rc != SQLITE_OK {
                return rc;
            }
        }
    }
    state.logical = size;
    SQLITE_OK
}

// ---------------------------------------------------------------------------
// sqlite3_io_methods implementation
// ---------------------------------------------------------------------------

unsafe extern "C" fn comp_close(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return SQLITE_OK;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` was created by `comp_open`; `inner` may already be null if
    // an earlier failure path cleared it, so check before reconstructing the
    // box (closing a half-initialized handle must not double free).
    if unsafe { (*comp).inner.is_null() } {
        // SAFETY: `comp` is still valid memory owned by SQLite.
        unsafe { (*comp).base.pMethods = ptr::null() };
        return SQLITE_OK;
    }
    // SAFETY: `comp` was created by `comp_open` and is closed exactly once.
    let inner = unsafe { Box::from_raw((*comp).inner) };
    let rc = match inner.base_methods().xClose {
        // SAFETY: the wrapped file handle is still open.
        Some(close) => unsafe { close(inner.base_file) },
        None => SQLITE_OK,
    };
    drop(inner);
    // SAFETY: `comp` is still valid memory owned by SQLite.
    unsafe {
        (*comp).inner = ptr::null_mut();
        (*comp).base.pMethods = ptr::null();
    }
    rc
}

unsafe extern "C" fn comp_read(
    file: *mut sqlite3_file,
    buf: *mut c_void,
    amt: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if file.is_null() || buf.is_null() || amt < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_READ;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    // SAFETY: SQLite guarantees `buf` is writable for `amt` bytes.
    let out = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, amt as usize) };
    if inner.kind == Kind::PassThrough {
        return io_read(inner, out, offset as u64);
    }
    let state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    read_logical(inner, &state, out, offset as u64)
}

unsafe extern "C" fn comp_write(
    file: *mut sqlite3_file,
    buf: *const c_void,
    amt: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if file.is_null() || buf.is_null() || amt < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_WRITE;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    // SAFETY: SQLite guarantees `buf` is readable for `amt` bytes.
    let data = unsafe { std::slice::from_raw_parts(buf as *const u8, amt as usize) };
    if inner.kind == Kind::PassThrough {
        return io_write(inner, data, offset as u64);
    }
    let mut state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    write_logical(inner, &mut state, data, offset as u64)
}

unsafe extern "C" fn comp_truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    if file.is_null() || size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    if inner.kind == Kind::PassThrough {
        return io_truncate(inner, size as u64);
    }
    let mut state = match inner.state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    truncate_logical(inner, &mut state, size as u64)
}

unsafe extern "C" fn comp_sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_FSYNC;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_FSYNC;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    io_sync(inner, flags)
}

unsafe extern "C" fn comp_file_size(file: *mut sqlite3_file, size: *mut sqlite3_int64) -> c_int {
    if file.is_null() || size.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    let logical = if inner.kind == Kind::PassThrough {
        match io_file_size(inner) {
            Ok(value) => value,
            Err(rc) => return rc,
        }
    } else {
        let mut state = match inner.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let rc = refresh(inner, &mut state);
        if rc != SQLITE_OK {
            return rc;
        }
        state.logical
    };
    // SAFETY: `size` is a valid out pointer.
    unsafe { *size = logical as sqlite3_int64 };
    SQLITE_OK
}

unsafe extern "C" fn comp_lock(file: *mut sqlite3_file, lock: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_LOCK;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_LOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    let rc = match inner.base_methods().xLock {
        // SAFETY: valid wrapped file handle.
        Some(base_lock) => unsafe { base_lock(inner.base_file, lock) },
        None => ffi::SQLITE_NOTFOUND,
    };
    // Once a shared lock is held the file cannot change under us, so this is
    // the safe point to notice modifications made by another connection.
    if rc == SQLITE_OK && lock == ffi::SQLITE_LOCK_SHARED && inner.kind == Kind::MainDb {
        let mut state = match inner.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let refresh_rc = refresh(inner, &mut state);
        if refresh_rc != SQLITE_OK {
            return refresh_rc;
        }
    }
    rc
}

unsafe extern "C" fn comp_unlock(file: *mut sqlite3_file, lock: c_int) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR_UNLOCK;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_UNLOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    match inner.base_methods().xUnlock {
        // SAFETY: valid wrapped file handle.
        Some(base_unlock) => unsafe { base_unlock(inner.base_file, lock) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_check_reserved_lock(file: *mut sqlite3_file, out: *mut c_int) -> c_int {
    if file.is_null() || out.is_null() {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    match inner.base_methods().xCheckReservedLock {
        // SAFETY: valid wrapped file handle and out pointer.
        Some(check) => unsafe { check(inner.base_file, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_file_control(
    file: *mut sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_IOERR;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`, so check before dereferencing it.
    if unsafe { (*comp).inner.is_null() } {
        return ffi::SQLITE_IOERR;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    if op == ffi::SQLITE_FCNTL_SIZE_HINT {
        // Advisory only. Forwarding it would let the wrapped VFS grow the
        // physical file with holes that are not valid records.
        return SQLITE_OK;
    }
    match inner.base_methods().xFileControl {
        // SAFETY: valid wrapped file handle; `arg` is forwarded unchanged.
        Some(control) => unsafe { control(inner.base_file, op, arg) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_sector_size(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return 0;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`. 0 is returned on purpose: callers interpret it as a size.
    if unsafe { (*comp).inner.is_null() } {
        return 0;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    match inner.base_methods().xSectorSize {
        // SAFETY: valid wrapped file handle.
        Some(sector_size) => unsafe { sector_size(inner.base_file) },
        None => 0,
    }
}

unsafe extern "C" fn comp_device_characteristics(file: *mut sqlite3_file) -> c_int {
    if file.is_null() {
        return 0;
    }
    let comp = file as *mut CompFile;
    // SAFETY: `comp` is a handle SQLite owns; a half-initialized handle has a
    // null `inner`. 0 is returned on purpose: callers interpret it as a mask.
    if unsafe { (*comp).inner.is_null() } {
        return 0;
    }
    // SAFETY: `inner` is valid until xClose.
    let inner = unsafe { &*(*comp).inner };
    match inner.base_methods().xDeviceCharacteristics {
        // SAFETY: valid wrapped file handle.
        Some(characteristics) => unsafe { characteristics(inner.base_file) },
        None => 0,
    }
}

static COMP_IO_METHODS: sqlite3_io_methods = sqlite3_io_methods {
    iVersion: 3,
    xClose: Some(comp_close),
    xRead: Some(comp_read),
    xWrite: Some(comp_write),
    xTruncate: Some(comp_truncate),
    xSync: Some(comp_sync),
    xFileSize: Some(comp_file_size),
    xLock: Some(comp_lock),
    xUnlock: Some(comp_unlock),
    xCheckReservedLock: Some(comp_check_reserved_lock),
    xFileControl: Some(comp_file_control),
    xSectorSize: Some(comp_sector_size),
    xDeviceCharacteristics: Some(comp_device_characteristics),
    // No shared-memory methods: `sqlite3PagerWalSupported()` then reports
    // false and `PRAGMA journal_mode=WAL` is refused *before* it rewrites the
    // database header. Returning an error from xShmMap would be too late and
    // would leave the file stuck in WAL mode.
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    // No xFetch/xUnfetch: memory-mapped IO would bypass decompression.
    xFetch: None,
    xUnfetch: None,
};

// ---------------------------------------------------------------------------
// sqlite3_vfs implementation
// ---------------------------------------------------------------------------

unsafe extern "C" fn comp_open(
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
    if flags & ffi::SQLITE_OPEN_WAL != 0 {
        // WAL needs shared memory and a plain -wal file; refuse it.
        return ffi::SQLITE_CANTOPEN;
    }
    let kind = if flags & ffi::SQLITE_OPEN_MAIN_DB != 0 {
        Kind::MainDb
    } else {
        Kind::PassThrough
    };

    // SAFETY: `base` is the wrapped default VFS, valid for the process.
    let base_methods = unsafe { &*base };
    let base_size = base_methods.szOsFile as usize;
    let words = base_size.div_ceil(std::mem::size_of::<u64>());
    let storage = vec![0u64; words.max(1)].into_boxed_slice();
    let base_file = storage.as_ptr() as *mut sqlite3_file;
    let inner = Box::new(Inner {
        _storage: storage,
        base_file,
        kind,
        state: Mutex::new(State {
            map: BTreeMap::new(),
            logical: 0,
            append: 0,
            physical: 0,
            dirty_tail: false,
        }),
    });
    let inner = Box::into_raw(inner);
    let comp = file as *mut CompFile;
    // SAFETY: SQLite provides `szOsFile` bytes at `file`; we initialize them.
    unsafe {
        ptr::write(
            comp,
            CompFile {
                base: sqlite3_file {
                    pMethods: &COMP_IO_METHODS,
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
    if rc != SQLITE_OK {
        // SAFETY: undo the allocation above; the base handle was never opened.
        unsafe {
            drop(Box::from_raw(inner));
            (*comp).inner = ptr::null_mut();
            (*comp).base.pMethods = ptr::null();
        }
        return rc;
    }

    if kind == Kind::MainDb {
        // SAFETY: `inner` is valid and exclusively ours at this point.
        match scan_layout(&*inner) {
            Ok(state) => {
                let mut guard = match (*inner).state.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                *guard = state;
            }
            Err(scan_rc) => {
                // SAFETY: the wrapped handle is open; close it and undo the
                // allocation before returning the error.
                unsafe {
                    if let Some(close) = (*inner).base_methods().xClose {
                        close((*inner).base_file);
                    }
                    drop(Box::from_raw(inner));
                    (*comp).inner = ptr::null_mut();
                    (*comp).base.pMethods = ptr::null();
                }
                return scan_rc;
            }
        }
    }
    rc
}

unsafe extern "C" fn comp_delete(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xDelete {
        // SAFETY: delegated with the same arguments.
        Some(delete) => unsafe { delete(base, name, sync_dir) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_access(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xAccess {
        // SAFETY: delegated with the same arguments.
        Some(access) => unsafe { access(base, name, flags, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_full_pathname(
    vfs: *mut sqlite3_vfs,
    name: *const c_char,
    out_len: c_int,
    out: *mut c_char,
) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xFullPathname {
        // SAFETY: delegated with the same arguments.
        Some(full_pathname) => unsafe { full_pathname(base, name, out_len, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_randomness(vfs: *mut sqlite3_vfs, n: c_int, out: *mut c_char) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xRandomness {
        // SAFETY: delegated with the same arguments.
        Some(randomness) => unsafe { randomness(base, n, out) },
        None => 0,
    }
}

unsafe extern "C" fn comp_sleep(vfs: *mut sqlite3_vfs, micros: c_int) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xSleep {
        // SAFETY: delegated with the same arguments.
        Some(sleep) => unsafe { sleep(base, micros) },
        None => 0,
    }
}

unsafe extern "C" fn comp_current_time(vfs: *mut sqlite3_vfs, out: *mut f64) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xCurrentTime {
        // SAFETY: delegated with the same arguments.
        Some(current_time) => unsafe { current_time(base, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn comp_get_last_error(
    vfs: *mut sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xGetLastError {
        // SAFETY: delegated with the same arguments.
        Some(get_last_error) => unsafe { get_last_error(base, n, out) },
        None => 0,
    }
}

unsafe extern "C" fn comp_current_time_int64(
    vfs: *mut sqlite3_vfs,
    out: *mut sqlite3_int64,
) -> c_int {
    let base = base_vfs(vfs);
    match unsafe { &*base }.xCurrentTimeInt64 {
        // SAFETY: delegated with the same arguments.
        Some(current_time) => unsafe { current_time(base, out) },
        None => ffi::SQLITE_NOTFOUND,
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

fn make_vfs(base: *mut sqlite3_vfs) -> sqlite3_vfs {
    // SAFETY: zeroed is a valid starting point (all optional fields), then we
    // fill every field we rely on.
    let mut vfs: sqlite3_vfs = unsafe { std::mem::zeroed() };
    vfs.iVersion = 3;
    vfs.szOsFile = std::mem::size_of::<CompFile>() as c_int;
    // SAFETY: base is a valid VFS for the process lifetime.
    vfs.mxPathname = unsafe { (*base).mxPathname };
    vfs.zName = VFS_NAME.as_ptr() as *const c_char;
    vfs.pAppData = base as *mut c_void;
    vfs.xOpen = Some(comp_open);
    vfs.xDelete = Some(comp_delete);
    vfs.xAccess = Some(comp_access);
    vfs.xFullPathname = Some(comp_full_pathname);
    vfs.xRandomness = Some(comp_randomness);
    vfs.xSleep = Some(comp_sleep);
    vfs.xCurrentTime = Some(comp_current_time);
    vfs.xGetLastError = Some(comp_get_last_error);
    vfs.xCurrentTimeInt64 = Some(comp_current_time_int64);
    vfs
}

pub fn register(_db: &Connection) -> rusqlite::Result<()> {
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
