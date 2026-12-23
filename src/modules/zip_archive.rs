//! Zip archive helpers for in-memory archives.
//!
//! Every function takes the archive as a BLOB (TEXT is accepted and treated as
//! raw bytes too) and, where an entry is addressed, its name as TEXT.
//!
//! Conventions used by every function in this module:
//! - Malformed archives, missing entries and limit violations return NULL.
//! - Entry contents are returned as TEXT when the bytes are valid UTF-8 and as
//!   BLOB otherwise.
//! - Archives with more than 10,000 entries are rejected (NULL).
//! - Decompressed content is capped at 64 MiB per entry, so a tiny "zip bomb"
//!   cannot exhaust memory; an entry that would expand beyond the cap yields
//!   NULL.
//! - A NULL or an unsupported argument type raises an SQL error; no input can
//!   make these functions panic.

use std::fmt::Write as _;
use std::io::{Cursor, Read};

use rusqlite::{functions::Context, types::Value, Connection, Result};
use zip::ZipArchive;

use crate::util::{flags, s};

/// Upper bound for the decompressed size of a single entry (64 MiB).
const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound for the number of entries in an archive.
const MAX_ENTRIES: usize = 10_000;

/// Archive reader over an owned in-memory buffer.
type MemArchive = ZipArchive<Cursor<Vec<u8>>>;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("zip_list", 1, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        Ok(match bytes {
            Some(b) => list_entries(b),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_has", 2, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let name = s(ctx, 1)?;
        Ok(match bytes {
            Some(b) => has_entry(b, &name),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_read", 2, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let name = s(ctx, 1)?;
        Ok(match bytes {
            Some(b) => read_entry(b, &name),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_size", 2, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let name = s(ctx, 1)?;
        Ok(match bytes {
            Some(b) => entry_size(b, &name),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_count", 1, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        Ok(match bytes {
            Some(b) => count_entries(b),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_extract_all", 1, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        Ok(match bytes {
            Some(b) => extract_all(b),
            None => None,
        })
    })?;
    db.create_scalar_function("zip_comment", 1, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        Ok(match bytes {
            Some(b) => archive_comment(b),
            None => None,
        })
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

/// BLOB (or TEXT, as raw bytes) argument. SQL NULL yields `None`, which the
/// callers turn into a NULL result.
fn blob_arg(ctx: &Context<'_>, i: usize) -> Result<Option<Vec<u8>>> {
    match ctx.get::<Value>(i)? {
        Value::Null => Ok(None),
        Value::Text(t) => Ok(Some(t.into_bytes())),
        Value::Blob(b) => Ok(Some(b)),
        other => Err(crate::util::err(&format!(
            "expected a text or blob argument, got {}",
            type_name(&other)
        ))),
    }
}

/// Converts bytes to SQLite: TEXT when valid UTF-8, BLOB otherwise.
fn bytes_to_value(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(t) => Value::Text(t),
        Err(e) => Value::Blob(e.into_bytes()),
    }
}

// ---------------------------------------------------------------------------
// archive helpers
// ---------------------------------------------------------------------------

/// Parses the archive and enforces the entry-count limit.
fn open_archive(bytes: Vec<u8>) -> Option<MemArchive> {
    match ZipArchive::new(Cursor::new(bytes)) {
        Ok(archive) if archive.len() <= MAX_ENTRIES => Some(archive),
        _ => None,
    }
}

/// Capacity for an output that joins every entry name with `|`: the raw name
/// bytes from the central directory plus one separator per entry. The raw
/// names are read without decoding, so this sizing pass is cheap even for
/// archives with thousands of entries.
fn joined_capacity(archive: &MemArchive) -> usize {
    let mut cap = archive.len().saturating_sub(1);
    for raw in archive.file_names_raw() {
        cap = cap.saturating_add(raw.len());
    }
    cap
}

/// `zip_list`: all entry names joined with `|`.
fn list_entries(bytes: Vec<u8>) -> Option<String> {
    let archive = open_archive(bytes)?;
    // The central directory is walked once for the names and appended straight
    // into the output: no intermediate `Vec<String>` and no second copy from
    // `join`. The capacity comes from the raw names, so no reallocation happens
    // for the common (UTF-8) case.
    let mut out = String::with_capacity(joined_capacity(&archive));
    for (i, name) in archive.file_names().enumerate() {
        let name = name.ok()?;
        if i > 0 {
            out.push('|');
        }
        out.push_str(&name);
    }
    Some(out)
}

/// `zip_has`: 1 when an entry with that name exists, 0 otherwise.
fn has_entry(bytes: Vec<u8>, name: &str) -> Option<i64> {
    let archive = open_archive(bytes)?;
    Some(if archive.index_for_name(name).is_some() {
        1
    } else {
        0
    })
}

/// `zip_count`: number of entries.
fn count_entries(bytes: Vec<u8>) -> Option<i64> {
    let archive = open_archive(bytes)?;
    i64::try_from(archive.len()).ok()
}

/// `zip_size`: uncompressed size of one entry, from the archive metadata.
fn entry_size(bytes: Vec<u8>, name: &str) -> Option<i64> {
    let mut archive = open_archive(bytes)?;
    let file = archive.by_name(name).ok()?;
    i64::try_from(file.size()).ok()
}

/// `zip_read`: one entry's decompressed content (TEXT if UTF-8, else BLOB).
fn read_entry(bytes: Vec<u8>, name: &str) -> Option<Value> {
    let mut archive = open_archive(bytes)?;
    let file = archive.by_name(name).ok()?;
    // Reject large entries before allocating anything. The actual read is
    // limited as well, because the declared size may lie.
    if file.size() > MAX_ENTRY_BYTES as u64 {
        return None;
    }
    // The declared size is already bounded by the cap above, so the buffer can
    // be allocated once instead of growing (and copying) through read_to_end.
    let mut out = Vec::with_capacity(file.size() as usize);
    let mut limited = file.take(MAX_ENTRY_BYTES as u64 + 1);
    if limited.read_to_end(&mut out).is_err() || out.len() > MAX_ENTRY_BYTES {
        return None;
    }
    Some(bytes_to_value(out))
}

/// `zip_extract_all`: `name:size` pairs joined with `|`, without the content.
fn extract_all(bytes: Vec<u8>) -> Option<String> {
    let mut archive = open_archive(bytes)?;
    // Name bytes plus one `:` per entry; the size digits are covered by the
    // per-entry separator slack.
    let mut out = String::with_capacity(joined_capacity(&archive) + archive.len());
    for i in 0..archive.len() {
        let file = match archive.by_index(i) {
            Ok(f) => f,
            Err(_) => return None,
        };
        let name = match file.name() {
            Ok(n) => n,
            Err(_) => return None,
        };
        if i > 0 {
            out.push('|');
        }
        out.push_str(&name);
        out.push(':');
        // Writing into a String cannot fail.
        let _ = write!(out, "{}", file.size());
    }
    Some(out)
}

/// `zip_comment`: the archive-level comment (TEXT if UTF-8, else BLOB). An
/// archive without a comment yields an empty TEXT.
fn archive_comment(bytes: Vec<u8>) -> Option<Value> {
    let archive = open_archive(bytes)?;
    Some(bytes_to_value(archive.comment().to_vec()))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rusqlite::{params, Connection};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    /// Builds an in-memory archive with text, binary and nested entries.
    fn sample_zip() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("a.txt", stored)?;
            writer.write_all(b"hello")?;
            writer.start_file("b.bin", stored)?;
            writer.write_all(&[0x00, 0xff, 0xfe])?;
            // Deflated by default, exercising the decompression path.
            writer.start_file("dir/c.txt", SimpleFileOptions::default())?;
            writer.write_all("日本語".as_bytes())?;
            writer.finish()?;
        }
        Ok(cursor.into_inner())
    }

    fn empty_zip() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
        let writer = ZipWriter::new(Cursor::new(Vec::new()));
        Ok(writer.finish()?.into_inner())
    }

    #[test]
    fn list_count_and_has() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_zip()?;
        let db = db()?;

        let list: String = db.query_row("select zip_list(?1)", params![blob.as_slice()], |r| {
            r.get(0)
        })?;
        assert_eq!(list, "a.txt|b.bin|dir/c.txt");

        let count: i64 = db.query_row("select zip_count(?1)", params![blob.as_slice()], |r| {
            r.get(0)
        })?;
        assert_eq!(count, 3);

        let has: i64 = db.query_row(
            "select zip_has(?1, 'a.txt')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(has, 1);
        let missing: i64 = db.query_row(
            "select zip_has(?1, 'nope')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(missing, 0);

        let empty = empty_zip()?;
        let empty_list: String =
            db.query_row("select zip_list(?1)", params![empty.as_slice()], |r| {
                r.get(0)
            })?;
        assert_eq!(empty_list, "");
        let empty_count: i64 =
            db.query_row("select zip_count(?1)", params![empty.as_slice()], |r| {
                r.get(0)
            })?;
        assert_eq!(empty_count, 0);
        Ok(())
    }

    #[test]
    fn read_returns_text_or_blob() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_zip()?;
        let db = db()?;

        let text: String = db.query_row(
            "select zip_read(?1, 'a.txt')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(text, "hello");

        let jp: String = db.query_row(
            "select zip_read(?1, 'dir/c.txt')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(jp, "日本語");

        // Non-UTF-8 content comes back as a BLOB with the exact same bytes.
        let (hex, ty): (String, String) = db.query_row(
            "select hex(zip_read(?1, 'b.bin')), typeof(zip_read(?1, 'b.bin'))",
            params![blob.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(hex, "00FFFE");
        assert_eq!(ty, "blob");

        let missing: i64 = db.query_row(
            "select zip_read(?1, 'nope') is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(missing, 1);
        Ok(())
    }

    #[test]
    fn sizes_and_extract_all() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_zip()?;
        let db = db()?;

        let size: i64 = db.query_row(
            "select zip_size(?1, 'a.txt')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(size, 5);
        let jp_size: i64 = db.query_row(
            "select zip_size(?1, 'dir/c.txt')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(jp_size, 9); // "日本語" is 9 bytes in UTF-8

        let missing: i64 = db.query_row(
            "select zip_size(?1, 'nope') is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(missing, 1);

        let all: String = db.query_row(
            "select zip_extract_all(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(all, "a.txt:5|b.bin:3|dir/c.txt:9");
        Ok(())
    }

    #[test]
    fn comment_returns_text_or_blob() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;

        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            writer.set_comment("built by sqlite-everything")?;
            writer.finish()?;
        }
        let blob = cursor.into_inner();
        let text: String =
            db.query_row("select zip_comment(?1)", params![blob.as_slice()], |r| {
                r.get(0)
            })?;
        assert_eq!(text, "built by sqlite-everything");

        // No comment: empty TEXT rather than NULL.
        let plain = sample_zip()?;
        let (empty, ty): (String, String) = db.query_row(
            "select zip_comment(?1), typeof(zip_comment(?1))",
            params![plain.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(empty, "");
        assert_eq!(ty, "text");

        // Raw non-UTF-8 comment comes back as a BLOB with the exact bytes.
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            writer.set_raw_comment(Box::new([0x00, 0xff]))?;
            writer.finish()?;
        }
        let blob = cursor.into_inner();
        let (hex, ty): (String, String) = db.query_row(
            "select hex(zip_comment(?1)), typeof(zip_comment(?1))",
            params![blob.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(hex, "00FF");
        assert_eq!(ty, "blob");
        Ok(())
    }

    #[test]
    fn invalid_input_returns_null() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let garbage: &[u8] = &[0xde, 0xad, 0xbe, 0xef];

        let nulls: (i64, i64, i64, i64, i64, i64) = db.query_row(
            "select zip_list(?1) is null, zip_count(?1) is null, \
             zip_has(?1, 'x') is null, zip_read(?1, 'x') is null, \
             zip_size(?1, 'x') is null, zip_extract_all(?1) is null",
            params![garbage],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;
        assert_eq!(nulls, (1, 1, 1, 1, 1, 1));

        // SQL NULL in, NULL out.
        let null_in: i64 = db.query_row("select zip_list(null) is null", [], |r| r.get(0))?;
        assert_eq!(null_in, 1);
        Ok(())
    }

    #[test]
    fn read_cap_rejects_oversized_entry() -> std::result::Result<(), Box<dyn std::error::Error>> {
        // A highly compressible entry just over the cap: tiny in the archive,
        // huge when decompressed. It must be rejected without allocating it.
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            writer.start_file("bomb.bin", SimpleFileOptions::default())?;
            let chunk = vec![0u8; 1024 * 1024];
            for _ in 0..=MAX_ENTRY_BYTES / chunk.len() {
                writer.write_all(&chunk)?;
            }
            writer.finish()?;
        }
        let blob = cursor.into_inner();
        let db = db()?;
        let read: i64 = db.query_row(
            "select zip_read(?1, 'bomb.bin') is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(read, 1);
        // Metadata access is still cheap and correct.
        let size: i64 = db.query_row(
            "select zip_size(?1, 'bomb.bin')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(size as usize, MAX_ENTRY_BYTES + 1024 * 1024);
        Ok(())
    }
}
