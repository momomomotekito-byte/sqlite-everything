//! File system I/O functions (feature `file_io`).
//!
//! **This feature is disabled by default and must not be enabled for
//! untrusted SQL.** The functions give SQL statements read and write access
//! to the file system of the SQLite process, so only build with `file_io`
//! when every statement is trusted.
//!
//! Paths are TEXT arguments. Content arguments accept TEXT or BLOB bytes;
//! INTEGER content is written as its decimal text. A single read or write is
//! capped at 64 MiB. I/O failures yield NULL (or 0 from the predicates and
//! `delete_file`) instead of aborting the statement, and nothing here panics.
//! As elsewhere in the extension the functions are registered through the
//! shared `flags()` helper; the file system can of course still change
//! between statements.

use crate::util::{flags, int, s};
use rusqlite::{
    functions::Context,
    types::{Value, ValueRef},
    Connection, Result,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    time::UNIX_EPOCH,
};

/// Upper bound for a single read or write (64 MiB).
const MAX_BYTES: usize = 64 * 1024 * 1024;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("read_file", 1, flags(), |ctx| Ok(read_file(&s(&ctx, 0)?)))?;
    db.create_scalar_function("write_file", 2, flags(), |ctx| {
        Ok(write_file(&s(&ctx, 0)?, &content(&ctx, 1)?))
    })?;
    db.create_scalar_function("append_file", 2, flags(), |ctx| {
        Ok(append_file(&s(&ctx, 0)?, &content(&ctx, 1)?))
    })?;
    db.create_scalar_function("file_exists", 1, flags(), |ctx| {
        Ok(file_exists(&s(&ctx, 0)?))
    })?;
    db.create_scalar_function("file_size", 1, flags(), |ctx| Ok(file_size(&s(&ctx, 0)?)))?;
    db.create_scalar_function("file_mtime", 1, flags(), |ctx| Ok(file_mtime(&s(&ctx, 0)?)))?;
    db.create_scalar_function("list_dir", 1, flags(), |ctx| Ok(list_dir(&s(&ctx, 0)?)))?;
    db.create_scalar_function("delete_file", 1, flags(), |ctx| {
        Ok(delete_file(&s(&ctx, 0)?))
    })?;
    // sqlean-compatible aliases, inside this opt-in feature only.
    db.create_scalar_function("readfile", 1, flags(), |ctx| Ok(read_file(&s(&ctx, 0)?)))?;
    db.create_scalar_function("writefile", 2, flags(), |ctx| {
        Ok(write_file(&s(&ctx, 0)?, &content(&ctx, 1)?))
    })?;
    db.create_scalar_function("mkdir", 1, flags(), |ctx| Ok(mkdir(&s(&ctx, 0)?)))?;
    db.create_scalar_function("mkdir", 2, flags(), |ctx| {
        let _mode = ctx.get::<Option<i64>>(1)?;
        Ok(mkdir(&s(&ctx, 0)?))
    })?;
    db.create_scalar_function("symlink", 2, flags(), |ctx| {
        Ok(symlink(&s(&ctx, 0)?, &s(&ctx, 1)?))
    })?;
    Ok(())
}

/// Creates `path` and missing parents; returns 1 on success, NULL on failure.
fn mkdir(path: &str) -> Option<i64> {
    std::fs::create_dir_all(path).ok().map(|()| 1)
}

/// Creates a symbolic link at `link` pointing to `target`; 1 or NULL.
fn symlink(target: &str, link: &str) -> Option<i64> {
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(target, link);
    #[cfg(not(windows))]
    let created = std::os::unix::fs::symlink(target, link);
    created.ok().map(|()| 1)
}

/// Content argument as bytes: TEXT or BLOB directly, INTEGER as its decimal
/// text (so `write_file(p, 42)` writes `"42"` without an explicit cast).
fn content(ctx: &Context<'_>, i: usize) -> Result<Vec<u8>> {
    match ctx.get_raw(i) {
        ValueRef::Text(text) => Ok(text.to_vec()),
        ValueRef::Blob(bytes) => Ok(bytes.to_vec()),
        // NULL or a numeric value: `int` reports the error for NULL.
        _ => Ok(int(ctx, i)?.to_string().into_bytes()),
    }
}

/// File contents as TEXT, or as BLOB when the bytes are not valid UTF-8.
/// Missing, unreadable or oversized files yield NULL.
fn read_file(path: &str) -> Value {
    match read_capped(path) {
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Value::Text(text),
            Err(e) => Value::Blob(e.into_bytes()),
        },
        None => Value::Null,
    }
}

/// Reads at most `MAX_BYTES` from `path`; `None` on error or when the file is
/// larger than the cap (one extra byte is read to detect that).
fn read_capped(path: &str) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    let mut reader = file.take(MAX_BYTES as u64 + 1);
    reader.read_to_end(&mut buf).ok()?;
    if buf.len() > MAX_BYTES {
        None
    } else {
        Some(buf)
    }
}

/// Writes `content` to `path`, replacing it. Returns the bytes written, or
/// NULL on failure or when `content` exceeds `MAX_BYTES`.
fn write_file(path: &str, content: &[u8]) -> Option<i64> {
    if content.len() > MAX_BYTES {
        return None;
    }
    fs::write(path, content).ok()?;
    i64::try_from(content.len()).ok()
}

/// Appends `content` to `path` (creating it when missing). Returns the bytes
/// appended, or NULL on failure or when the cap would be exceeded.
fn append_file(path: &str, content: &[u8]) -> Option<i64> {
    if content.len() > MAX_BYTES {
        return None;
    }
    let existing = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if existing.saturating_add(content.len() as u64) > MAX_BYTES as u64 {
        return None;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    file.write_all(content).ok()?;
    i64::try_from(content.len()).ok()
}

/// 1 when the path exists (file or directory), 0 otherwise.
fn file_exists(path: &str) -> i64 {
    if Path::new(path).exists() {
        1
    } else {
        0
    }
}

/// File size in bytes, or NULL when the path does not exist.
fn file_size(path: &str) -> Option<i64> {
    i64::try_from(fs::metadata(path).ok()?.len()).ok()
}

/// Last modification time in unix seconds, or NULL when unavailable.
fn file_mtime(path: &str) -> Option<i64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(secs).ok()
}

/// Entry names of a directory joined with `|`, sorted. NULL when the
/// directory cannot be read; the result stops growing at `MAX_BYTES`.
fn list_dir(path: &str) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut out = String::new();
    for name in names {
        let sep = if out.is_empty() { 0 } else { 1 };
        if out.len().saturating_add(name.len()).saturating_add(sep) > MAX_BYTES {
            break;
        }
        if sep == 1 {
            out.push('|');
        }
        out.push_str(&name);
    }
    Some(out)
}

/// Deletes a file: 1 when it was removed, 0 when it did not exist or the
/// removal failed (permissions, directory, ...).
fn delete_file(path: &str) -> i64 {
    if fs::remove_file(path).is_ok() {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Maps an `std::io` error into a `rusqlite` error so tests can use `?`.
    fn io<T>(result: std::io::Result<T>) -> Result<T> {
        result.map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
    }

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn temp_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("sx_fileio_{}_{}_{}", std::process::id(), n, tag))
    }

    /// Best-effort cleanup of a temporary file or directory tree.
    fn cleanup(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn write_read_and_append_roundtrip() -> Result<()> {
        let db = db()?;
        let path = temp_path("roundtrip");
        let p = path.to_string_lossy().into_owned();

        let written: Option<i64> = db.query_row(
            "select write_file(?1, ?2)",
            params![p.as_str(), "hello"],
            |r| r.get(0),
        )?;
        assert_eq!(written, Some(5));

        let read: Option<String> =
            db.query_row("select read_file(?1)", params![p.as_str()], |r| r.get(0))?;
        assert_eq!(read.as_deref(), Some("hello"));

        let suffix = " 世界";
        let appended: Option<i64> = db.query_row(
            "select append_file(?1, ?2)",
            params![p.as_str(), suffix],
            |r| r.get(0),
        )?;
        assert_eq!(appended, Some(suffix.len() as i64));

        let read: Option<String> =
            db.query_row("select read_file(?1)", params![p.as_str()], |r| r.get(0))?;
        assert_eq!(read.as_deref(), Some("hello 世界"));

        // INTEGER content is written as its decimal text.
        let written: Option<i64> =
            db.query_row("select write_file(?1, 42)", params![p.as_str()], |r| {
                r.get(0)
            })?;
        assert_eq!(written, Some(2));
        let read: Option<String> =
            db.query_row("select read_file(?1)", params![p.as_str()], |r| r.get(0))?;
        assert_eq!(read.as_deref(), Some("42"));

        cleanup(&path);
        Ok(())
    }

    #[test]
    fn non_utf8_content_reads_back_as_blob() -> Result<()> {
        let db = db()?;
        let path = temp_path("binary");
        let p = path.to_string_lossy().into_owned();
        let raw: Vec<u8> = vec![0xff, 0xfe, 0x00, 0x41, 0x80];
        io(fs::write(&path, &raw))?;

        let read: Option<Vec<u8>> =
            db.query_row("select read_file(?1)", params![p.as_str()], |r| r.get(0))?;
        assert_eq!(read.as_deref(), Some(raw.as_slice()));

        cleanup(&path);
        Ok(())
    }

    #[test]
    fn exists_size_mtime_and_delete_track_the_file() -> Result<()> {
        let db = db()?;
        let path = temp_path("meta");
        let p = path.to_string_lossy().into_owned();

        let probe = |sql: &str| -> Result<Option<i64>> {
            db.query_row(sql, params![p.as_str()], |r| r.get(0))
        };

        // Nothing exists yet.
        assert_eq!(probe("select file_exists(?1)")?, Some(0));
        assert_eq!(probe("select file_size(?1)")?, None);
        assert_eq!(probe("select file_mtime(?1)")?, None);
        let read: Option<String> =
            db.query_row("select read_file(?1)", params![p.as_str()], |r| r.get(0))?;
        assert_eq!(read, None);

        let written: Option<i64> = db.query_row(
            "select write_file(?1, ?2)",
            params![p.as_str(), "abc"],
            |r| r.get(0),
        )?;
        assert_eq!(written, Some(3));
        assert_eq!(probe("select file_exists(?1)")?, Some(1));
        assert_eq!(probe("select file_size(?1)")?, Some(3));
        assert!(matches!(probe("select file_mtime(?1)")?, Some(t) if t > 0));

        // Writing into a missing directory fails with NULL.
        let missing = temp_path("no_dir").join("file.txt");
        let m = missing.to_string_lossy().into_owned();
        let written: Option<i64> =
            db.query_row("select write_file(?1, ?2)", params![m.as_str(), "x"], |r| {
                r.get(0)
            })?;
        assert_eq!(written, None);

        assert_eq!(probe("select delete_file(?1)")?, Some(1));
        assert_eq!(probe("select delete_file(?1)")?, Some(0));
        assert_eq!(probe("select file_exists(?1)")?, Some(0));

        cleanup(&path);
        Ok(())
    }

    #[test]
    fn list_dir_is_sorted_and_missing_dir_is_null() -> Result<()> {
        let db = db()?;
        let dir = temp_path("listdir");
        io(fs::create_dir(&dir))?;
        for name in ["b.txt", "a.txt", "c.txt"] {
            io(fs::write(dir.join(name), b"x"))?;
        }
        let d = dir.to_string_lossy().into_owned();
        let listed: Option<String> =
            db.query_row("select list_dir(?1)", params![d.as_str()], |r| r.get(0))?;
        assert_eq!(listed.as_deref(), Some("a.txt|b.txt|c.txt"));

        let missing = temp_path("missing_dir");
        let m = missing.to_string_lossy().into_owned();
        let listed: Option<String> =
            db.query_row("select list_dir(?1)", params![m.as_str()], |r| r.get(0))?;
        assert_eq!(listed, None);

        cleanup(&dir);
        Ok(())
    }
}
