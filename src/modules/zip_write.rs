//! Zip archive writer helpers for in-memory archives.
//!
//! The archive argument is a BLOB (TEXT is accepted and treated as raw bytes
//! too). Mutating functions rebuild the archive and copy untouched entries
//! verbatim, so their compression method, metadata and even entries with a
//! compression method this build cannot decode survive unchanged.
//!
//! Conventions used by every function in this module:
//! - Malformed archives, malformed entry lists, missing entries and limit
//!   violations return NULL.
//! - SQL NULL and unsupported argument types return NULL as well.
//! - Archives with more than 10,000 entries are rejected (NULL).
//! - `zip_create` entries use `name:content`, separated by `|`. The first
//!   unescaped `:` splits name and content; `\:` and `\|` are escapes. A
//!   backslash before any other character is kept literally. Duplicate names
//!   keep the last content at the first position.
//! - `zip_add` replaces an entry with the same name (or appends it),
//!   `zip_remove` drops every entry with that name and `zip_rename` refuses to
//!   overwrite an existing different name.
//! - No input can make these functions panic.

use std::io::{Cursor, Write};

use rusqlite::{functions::Context, types::Value, Connection, Result};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::util::{flags, s};

/// Upper bound for the number of entries in an archive.
const MAX_ENTRIES: usize = 10_000;

/// Archive reader over an owned in-memory buffer.
type MemArchive = ZipArchive<Cursor<Vec<u8>>>;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("zip_create", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0)
            .and_then(|entries| parse_entries(&entries))
            .and_then(build_archive)
            .map(Value::Blob))
    })?;
    db.create_scalar_function("zip_add", 3, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        let name = text_arg(ctx, 1);
        let content = bytes_arg(ctx, 2)?;
        Ok(match (archive, name, content) {
            (Some(archive), Some(name), Some(content)) => {
                add_entry(archive, &name, &content).map(Value::Blob)
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("zip_remove", 2, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        let name = text_arg(ctx, 1);
        Ok(archive
            .and_then(|archive| name.and_then(|name| remove_entry(archive, &name)))
            .map(Value::Blob))
    })?;
    db.create_scalar_function("zip_rename", 3, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        let old_name = text_arg(ctx, 1);
        let new_name = text_arg(ctx, 2);
        Ok(match (archive, old_name, new_name) {
            (Some(archive), Some(old_name), Some(new_name)) => {
                rename_entry(archive, &old_name, &new_name).map(Value::Blob)
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("zip_entries_json", 1, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        Ok(archive.and_then(entries_json).map(Value::Text))
    })?;
    db.create_scalar_function("zip_compress_ratio", 1, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        Ok(archive.and_then(compress_ratio))
    })?;
    db.create_scalar_function("zip_write_to_file", 2, flags(), |ctx| {
        let archive = bytes_arg(ctx, 0)?;
        let path = text_arg(ctx, 1);
        Ok(match (archive, path) {
            (Some(archive), Some(path)) => write_to_file(archive, &path),
            _ => None,
        })
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

/// TEXT argument, or `None` for SQL NULL and non-text values.
///
/// The shared `s` helper raises an SQL error for those; this module turns any
/// such error into a NULL result as its contract requires.
fn text_arg(ctx: &Context<'_>, index: usize) -> Option<String> {
    s(ctx, index).ok()
}

/// BLOB (or TEXT, as raw bytes) argument. SQL NULL and unsupported types
/// yield `None`, which the callers turn into a NULL result.
fn bytes_arg(ctx: &Context<'_>, index: usize) -> Result<Option<Vec<u8>>> {
    match ctx.get::<Value>(index)? {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text.into_bytes())),
        Value::Blob(blob) => Ok(Some(blob)),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// entry-list parsing
// ---------------------------------------------------------------------------

/// Parses `name1:content1|name2:content2` into entries. An empty input is an
/// empty archive; a record without a `:` or with an empty name is invalid.
///
/// `\:` and `\|` are unescaped to the plain character exactly once; a
/// backslash before any other character (including another backslash) is kept
/// literally. Only the first unescaped `:` of a record splits name and
/// content, so later colons belong to the content.
fn parse_entries(input: &str) -> Option<Vec<(String, Vec<u8>)>> {
    if input.is_empty() {
        return Some(Vec::new());
    }
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut name = String::new();
    let mut content = String::new();
    let mut seen_colon = false;
    let mut record_started = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        // Unescape `\:` and `\|`; everything else stays as it is.
        let (ch, escaped) = if c == '\\' {
            match chars.peek() {
                Some(&next) if next == ':' || next == '|' => {
                    chars.next();
                    (next, true)
                }
                _ => ('\\', false),
            }
        } else {
            (c, false)
        };
        record_started = true;
        if ch == '|' && !escaped {
            push_entry(&mut entries, &mut name, &mut content, seen_colon)?;
            seen_colon = false;
            record_started = false;
        } else if ch == ':' && !escaped && !seen_colon {
            seen_colon = true;
        } else if seen_colon {
            content.push(ch);
        } else {
            name.push(ch);
        }
    }
    // A trailing separator leaves an empty record behind.
    if !record_started {
        return None;
    }
    push_entry(&mut entries, &mut name, &mut content, seen_colon)?;
    if entries.len() > MAX_ENTRIES {
        return None;
    }
    Some(entries)
}

/// Validates and stores the current record, then clears it. Duplicate names
/// keep the last content at the first position.
fn push_entry(
    entries: &mut Vec<(String, Vec<u8>)>,
    name: &mut String,
    content: &mut String,
    seen_colon: bool,
) -> Option<()> {
    if !seen_colon || name.is_empty() {
        return None;
    }
    let name = std::mem::take(name);
    let content = std::mem::take(content).into_bytes();
    match entries.iter_mut().find(|(existing, _)| *existing == name) {
        Some(existing) => existing.1 = content,
        None => entries.push((name, content)),
    }
    Some(())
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

/// Whether `bytes` is a readable archive within the entry-count limit.
fn is_archive(bytes: &[u8]) -> bool {
    match ZipArchive::new(Cursor::new(bytes)) {
        Ok(archive) => archive.len() <= MAX_ENTRIES,
        Err(_) => false,
    }
}

/// Builds a fresh archive from parsed entries.
fn build_archive(entries: Vec<(String, Vec<u8>)>) -> Option<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, content) in entries {
        writer.start_file(name, SimpleFileOptions::default()).ok()?;
        writer.write_all(&content).ok()?;
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

/// What to do with one source entry while rebuilding an archive.
enum EntryAction {
    /// Copy the entry unchanged (raw, without re-compressing).
    Keep,
    /// Copy the entry unchanged under a new name.
    Rename(String),
    /// Leave the entry out.
    Drop,
}

/// Rebuilds the archive, asking `decide` what to do with every entry.
fn rebuild(bytes: Vec<u8>, mut decide: impl FnMut(usize, &[u8]) -> EntryAction) -> Option<Vec<u8>> {
    let mut archive = open_archive(bytes)?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for index in 0..archive.len() {
        let file = archive.by_index(index).ok()?;
        let raw_name = file.name_raw().to_vec();
        match decide(index, &raw_name) {
            EntryAction::Keep => writer.raw_copy_file(file).ok()?,
            EntryAction::Rename(new_name) => writer.raw_copy_file_rename(file, new_name).ok()?,
            EntryAction::Drop => {}
        }
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

/// `zip_add`: appends an entry, replacing an existing entry with that name.
fn add_entry(bytes: Vec<u8>, name: &str, content: &[u8]) -> Option<Vec<u8>> {
    if name.is_empty() {
        return None;
    }
    let mut archive = open_archive(bytes)?;
    let at_capacity = archive.len() >= MAX_ENTRIES;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let mut replaced = false;
    for index in 0..archive.len() {
        let file = archive.by_index(index).ok()?;
        let raw_name = file.name_raw().to_vec();
        if raw_name.as_slice() == name.as_bytes() {
            if !replaced {
                replaced = true;
                drop(file);
                writer.start_file(name, SimpleFileOptions::default()).ok()?;
                writer.write_all(content).ok()?;
            }
            // Later duplicates of the same name are dropped.
        } else {
            writer.raw_copy_file(file).ok()?;
        }
    }
    if !replaced {
        if at_capacity {
            return None;
        }
        writer.start_file(name, SimpleFileOptions::default()).ok()?;
        writer.write_all(content).ok()?;
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

/// `zip_remove`: drops every entry with that name. Missing names yield NULL.
fn remove_entry(bytes: Vec<u8>, name: &str) -> Option<Vec<u8>> {
    let mut removed = false;
    let out = rebuild(bytes, |_index, raw_name| {
        if raw_name == name.as_bytes() {
            removed = true;
            EntryAction::Drop
        } else {
            EntryAction::Keep
        }
    })?;
    if removed {
        Some(out)
    } else {
        None
    }
}

/// `zip_rename`: renames the first entry with `old_name`. A missing old name
/// or an already existing `new_name` yields NULL.
fn rename_entry(bytes: Vec<u8>, old_name: &str, new_name: &str) -> Option<Vec<u8>> {
    if new_name.is_empty() {
        return None;
    }
    let mut renamed = false;
    let mut conflict = false;
    let out = rebuild(bytes, |_index, raw_name| {
        if raw_name == old_name.as_bytes() {
            if renamed {
                // Duplicate old names collapse into the renamed entry.
                EntryAction::Drop
            } else {
                renamed = true;
                EntryAction::Rename(new_name.to_string())
            }
        } else if raw_name == new_name.as_bytes() {
            conflict = true;
            EntryAction::Keep
        } else {
            EntryAction::Keep
        }
    })?;
    if renamed && !conflict {
        Some(out)
    } else {
        None
    }
}

/// `zip_entries_json`: `[{"name":"a.txt","size":5}, ...]`.
fn entries_json(bytes: Vec<u8>) -> Option<String> {
    let mut archive = open_archive(bytes)?;
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive.by_index(index).ok()?;
        let name = file.name().ok()?;
        entries.push(format!(
            "{{\"name\":\"{}\",\"size\":{}}}",
            json_escape(&name),
            file.size()
        ));
    }
    Some(format!("[{}]", entries.join(",")))
}

/// Escapes a string for use inside a JSON string literal.
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `zip_compress_ratio`: total uncompressed size divided by the archive size.
fn compress_ratio(bytes: Vec<u8>) -> Option<f64> {
    let archive_len = bytes.len();
    if archive_len == 0 {
        return None;
    }
    let mut archive = open_archive(bytes)?;
    let mut total: u64 = 0;
    for index in 0..archive.len() {
        let file = archive.by_index(index).ok()?;
        total = total.checked_add(file.size())?;
    }
    Some(total as f64 / archive_len as f64)
}

/// `zip_write_to_file`: writes the archive and returns the byte count. NULL
/// when the blob is not a valid archive or the write fails.
fn write_to_file(bytes: Vec<u8>, path: &str) -> Option<i64> {
    if path.is_empty() || !is_archive(&bytes) {
        return None;
    }
    std::fs::write(path, &bytes).ok()?;
    i64::try_from(bytes.len()).ok()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use rusqlite::{params, Connection};

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    /// Decodes every entry of an archive produced by the functions above.
    fn read_entries(
        blob: &[u8],
    ) -> std::result::Result<Vec<(String, Vec<u8>)>, Box<dyn std::error::Error>> {
        let mut archive = ZipArchive::new(Cursor::new(blob.to_vec()))?;
        let mut out = Vec::with_capacity(archive.len());
        for index in 0..archive.len() {
            let mut file = archive.by_index(index)?;
            let name = file.name()?.into_owned();
            let mut data = Vec::new();
            file.read_to_end(&mut data)?;
            out.push((name, data));
        }
        Ok(out)
    }

    #[test]
    fn create_parses_and_escapes_entries() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            "select zip_create('a.txt:hello|b.txt:wor\\|ld|c\\:d:x:y')",
            [],
            |row| row.get(0),
        )?;
        let entries = read_entries(&blob)?;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, "a.txt");
        assert_eq!(entries[0].1, b"hello".to_vec());
        assert_eq!(entries[1].0, "b.txt");
        assert_eq!(entries[1].1, b"wor|ld".to_vec());
        assert_eq!(entries[2].0, "c:d");
        assert_eq!(entries[2].1, b"x:y".to_vec());

        let json: String = db.query_row("select zip_entries_json(?1)", params![blob], |row| {
            row.get(0)
        })?;
        assert_eq!(
            json,
            r#"[{"name":"a.txt","size":5},{"name":"b.txt","size":6},{"name":"c:d","size":3}]"#
        );

        let malformed: i64 = db.query_row("select zip_create('no-colon') is null", [], |row| {
            row.get(0)
        })?;
        assert_eq!(malformed, 1);

        // A trailing separator leaves an empty record, which is invalid.
        let trailing: i64 =
            db.query_row("select zip_create('a:1|') is null", [], |row| row.get(0))?;
        assert_eq!(trailing, 1);

        // Escapes are decoded exactly once: `\\:` is a literal backslash
        // followed by the `:` that splits name and content.
        let backslash: Vec<u8> =
            db.query_row("select zip_create('a\\\\:b:c')", [], |row| row.get(0))?;
        let entries = read_entries(&backslash)?;
        assert_eq!(entries[0].0, "a\\:b");
        assert_eq!(entries[0].1, b"c".to_vec());

        // Duplicate names: the last content wins and only one entry remains.
        let dedup: Vec<u8> = db.query_row("select zip_create('a:1|a:22')", [], |row| row.get(0))?;
        assert_eq!(
            read_entries(&dedup)?,
            vec![("a".to_string(), b"22".to_vec())]
        );

        // An empty entry list is a valid, empty archive.
        let empty: String = db.query_row("select zip_entries_json(zip_create(''))", [], |row| {
            row.get(0)
        })?;
        assert_eq!(empty, "[]");
        Ok(())
    }

    #[test]
    fn add_appends_and_replaces() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row("select zip_create('a.txt:one')", [], |row| row.get(0))?;

        let replaced: Vec<u8> =
            db.query_row("select zip_add(?1, 'a.txt', 'two')", params![blob], |row| {
                row.get(0)
            })?;
        assert_eq!(
            read_entries(&replaced)?,
            vec![("a.txt".to_string(), b"two".to_vec())]
        );

        // BLOB content is stored byte for byte.
        let appended: Vec<u8> = db.query_row(
            "select zip_add(?1, 'b.bin', x'00ff')",
            params![replaced],
            |row| row.get(0),
        )?;
        assert_eq!(
            read_entries(&appended)?,
            vec![
                ("a.txt".to_string(), b"two".to_vec()),
                ("b.bin".to_string(), vec![0x00, 0xff]),
            ]
        );

        let invalid: i64 =
            db.query_row("select zip_add(x'deadbeef', 'a', 'b') is null", [], |row| {
                row.get(0)
            })?;
        assert_eq!(invalid, 1);
        Ok(())
    }

    #[test]
    fn remove_and_rename_entries() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> =
            db.query_row("select zip_create('a:1|b:2|c:3')", [], |row| row.get(0))?;

        let removed: Vec<u8> =
            db.query_row("select zip_remove(?1, 'b')", params![blob], |row| {
                row.get(0)
            })?;
        let names: Vec<String> = read_entries(&removed)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["a".to_string(), "c".to_string()]);

        let renamed: Vec<u8> =
            db.query_row("select zip_rename(?1, 'a', 'z')", params![removed], |row| {
                row.get(0)
            })?;
        let names: Vec<String> = read_entries(&renamed)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["z".to_string(), "c".to_string()]);

        let missing: i64 = db.query_row(
            "select zip_rename(?1, 'nope', 'x') is null",
            params![renamed],
            |row| row.get(0),
        )?;
        assert_eq!(missing, 1);

        let conflict: i64 = db.query_row(
            "select zip_rename(?1, 'z', 'c') is null",
            params![renamed],
            |row| row.get(0),
        )?;
        assert_eq!(conflict, 1);
        Ok(())
    }

    #[test]
    fn ratio_and_write_to_file() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let entries = format!("big.txt:{}", "a".repeat(2000));
        let blob: Vec<u8> =
            db.query_row("select zip_create(?1)", params![entries], |row| row.get(0))?;

        // Highly compressible input: expanded size is much larger than the zip.
        let ratio: f64 = db.query_row("select zip_compress_ratio(?1)", params![blob], |row| {
            row.get(0)
        })?;
        assert!(ratio > 1.0, "ratio was {ratio}");

        let path = std::env::temp_dir().join(format!(
            "sqlite_everything_zip_write_{}.zip",
            std::process::id()
        ));
        let path_text = path.to_string_lossy().into_owned();
        let written: i64 = db.query_row(
            "select zip_write_to_file(?1, ?2)",
            params![blob, path_text],
            |row| row.get(0),
        )?;
        assert_eq!(written as usize, blob.len());
        assert_eq!(std::fs::read(&path)?, blob);
        std::fs::remove_file(&path)?;

        let failed: i64 = db.query_row(
            "select zip_write_to_file(?1, '') is null",
            params![blob],
            |row| row.get(0),
        )?;
        assert_eq!(failed, 1);
        Ok(())
    }

    #[test]
    fn invalid_inputs_return_null() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let garbage: &[u8] = &[0xde, 0xad, 0xbe, 0xef];
        let nulls: (i64, i64, i64, i64, i64) = db.query_row(
            "select zip_add(?1, 'a', 'b') is null, zip_remove(?1, 'a') is null, \
             zip_rename(?1, 'a', 'b') is null, zip_entries_json(?1) is null, \
             zip_compress_ratio(?1) is null",
            params![garbage],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        assert_eq!(nulls, (1, 1, 1, 1, 1));

        // SQL NULL in, NULL out.
        let null_archive: i64 =
            db.query_row("select zip_entries_json(null) is null", [], |row| {
                row.get(0)
            })?;
        assert_eq!(null_archive, 1);
        Ok(())
    }
}
