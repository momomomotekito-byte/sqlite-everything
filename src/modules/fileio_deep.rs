//! Deeper file system helpers (feature `file_io`).
//!
//! Meant to be enabled together with the `file_io` feature and, exactly like
//! it, **never for untrusted SQL**: every statement gains read/write access
//! to the file system of the SQLite process, including recursive directory
//! walks.
//!
//! Paths are TEXT arguments. A single read, write or listing is capped at
//! 64 MiB, and the directory listings stop after 10000 entries. I/O failures
//! yield NULL (or 0 from `mkdir_p`) instead of aborting the statement, and
//! nothing here panics.

use crate::util::{flags, int, s};
use rusqlite::{functions::Context, Connection, Result};
use std::{
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
};

/// Upper bound for a single read, write or listing (64 MiB).
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound for the number of entries in a listing.
const MAX_ENTRIES: usize = 10_000;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("glob_dir", 1, flags(), |ctx| Ok(glob_dir(&s(&ctx, 0)?)))?;
    db.create_scalar_function("walk_dir", 1, flags(), |ctx| Ok(walk_dir(&s(&ctx, 0)?)))?;
    db.create_scalar_function("mkdir_p", 1, flags(), |ctx| Ok(mkdir_p(&s(&ctx, 0)?)))?;
    db.create_scalar_function("copy_file", 2, flags(), |ctx| {
        Ok(copy_file(&s(&ctx, 0)?, &s(&ctx, 1)?))
    })?;
    db.create_scalar_function("move_file", 2, flags(), |ctx| {
        Ok(move_file(&s(&ctx, 0)?, &s(&ctx, 1)?))
    })?;
    db.create_scalar_function("read_lines", 1, flags(), |ctx| Ok(read_lines(&s(&ctx, 0)?)))?;
    db.create_scalar_function("write_lines", 2, flags(), |ctx| {
        Ok(write_lines(&s(&ctx, 0)?, &content(&ctx, 1)?))
    })?;
    db.create_scalar_function("file_ext_list", 1, flags(), |ctx| {
        Ok(file_ext_list(&s(&ctx, 0)?))
    })?;
    Ok(())
}

/// Content argument as text: TEXT directly, INTEGER as its decimal text
/// (like `write_file`), so numbers need no explicit cast.
fn content(ctx: &Context<'_>, i: usize) -> Result<String> {
    match ctx.get::<Option<String>>(i) {
        Ok(Some(text)) => Ok(text),
        // NULL or a numeric value: `int` reports the error for NULL.
        _ => Ok(int(ctx, i)?.to_string()),
    }
}

/// Both `/` and `\` separate path components, on every platform.
fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Whether a component contains a glob wildcard (`*` or `?`).
fn has_wild(component: &str) -> bool {
    component.contains('*') || component.contains('?')
}

/// Splits a pattern into its root prefix and non-empty components. The
/// prefix keeps the pattern's spelling: `""` (relative), `"/"`, `"C:/"` (or
/// `"C:"` when drive-relative) or `"\\server\share"` for UNC paths.
fn pattern_root(p: &str) -> (String, Vec<String>) {
    let bytes = p.as_bytes();
    // Drive prefix: "C:" or "C:\".
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let mut end = 2;
        while end < bytes.len() && is_sep(bytes[end] as char) {
            end += 1;
        }
        return (p[..end].to_string(), components(&p[end..]));
    }
    let lead = bytes.iter().take_while(|b| is_sep(**b as char)).count();
    let end = match lead {
        0 => 0,
        // A single separator is the root.
        1 => 1,
        // "///x" is the root followed by "x".
        n if n > 2 => 1,
        // "\\server\share" is the root of a UNC path.
        _ => {
            let after = &p[lead..];
            let server_end = after.find(is_sep).map_or(after.len(), |i| i);
            let share = after[server_end..].trim_start_matches(is_sep);
            let share_end = share.find(is_sep).map_or(share.len(), |i| i);
            lead + server_end + (after[server_end..].len() - share.len()) + share_end
        }
    };
    (p[..end].to_string(), components(&p[end..]))
}

/// Non-empty components of `rest`, split on either separator.
fn components(rest: &str) -> Vec<String> {
    rest.split(is_sep)
        .filter(|seg| !seg.is_empty())
        .map(str::to_string)
        .collect()
}

/// Shell-style match of one file name: `*` matches any run of characters,
/// `?` exactly one. Matching is case-sensitive.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = name.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut resume = 0usize;
    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = Some(pi);
            resume = ti;
            pi += 1;
        } else if let Some(sp) = star {
            // Let the last `*` swallow one more character and retry.
            pi = sp + 1;
            resume += 1;
            ti = resume;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

/// Joins a directory part and an entry name, keeping the directory's own
/// spelling and adding `sep` only when needed.
fn join_display(dir: &str, name: &str, sep: char) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with(is_sep) || dir.ends_with(':') {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// Joins `items` with `sep`, never exceeding `cap` bytes.
fn join_capped(items: &[String], sep: char, cap: usize) -> String {
    let mut out = String::new();
    for item in items {
        let extra = item.len() + if out.is_empty() { 0 } else { sep.len_utf8() };
        if out.len().saturating_add(extra) > cap {
            break;
        }
        if !out.is_empty() {
            out.push(sep);
        }
        out.push_str(item);
    }
    out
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

/// Expands a glob pattern: `*` matches any run of characters and `?` exactly
/// one, never crossing a separator. Matching is case-sensitive, and the walk
/// never goes deeper than the pattern's own components. Matches are sorted,
/// joined with `|` and capped at `MAX_ENTRIES` entries / `MAX_BYTES` bytes.
/// A pattern whose literal parent directory is missing yields NULL.
fn glob_dir(pattern: &str) -> Option<String> {
    if pattern.is_empty() {
        return None;
    }
    let (prefix, comps) = pattern_root(pattern);
    if comps.is_empty() {
        return None;
    }
    let sep = pattern
        .chars()
        .find(|c| is_sep(*c))
        .map_or(std::path::MAIN_SEPARATOR, |c| c);
    // Mirror `list_dir`: an unreadable literal parent is an I/O error.
    let parent = pattern.rfind(is_sep).map_or("", |i| &pattern[..i]);
    if !has_wild(parent) {
        let probe = if parent.is_empty() { "." } else { parent };
        if !Path::new(probe).is_dir() {
            return None;
        }
    }
    let mut dirs = vec![prefix];
    for (i, comp) in comps.iter().enumerate() {
        if dirs.is_empty() {
            break;
        }
        let last = i + 1 == comps.len();
        let mut next: Vec<String> = Vec::new();
        'dirs: for dir in &dirs {
            if has_wild(comp) {
                let read_from = if dir.is_empty() { "." } else { dir.as_str() };
                let entries = match fs::read_dir(read_from) {
                    Ok(entries) => entries,
                    Err(_) => continue,
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !wildcard_match(comp, &name) {
                        continue;
                    }
                    // Intermediate components must be directories.
                    if last || entry.path().is_dir() {
                        next.push(join_display(dir, &name, sep));
                        if next.len() >= MAX_ENTRIES {
                            break 'dirs;
                        }
                    }
                }
            } else {
                let candidate = join_display(dir, comp, sep);
                let keep = if last {
                    Path::new(&candidate).exists()
                } else {
                    Path::new(&candidate).is_dir()
                };
                if keep {
                    next.push(candidate);
                    if next.len() >= MAX_ENTRIES {
                        break 'dirs;
                    }
                }
            }
        }
        dirs = next;
    }
    dirs.sort();
    dirs.dedup();
    Some(join_capped(&dirs, '|', MAX_BYTES))
}

/// Every file below `path`, recursively, sorted and joined with `|`, capped
/// at `MAX_ENTRIES` entries / `MAX_BYTES` bytes. A file path is returned
/// as-is; a missing path yields NULL. Unreadable entries are skipped, and
/// symlinked directories are never descended, so cycles cannot loop.
fn walk_dir(path: &str) -> Option<String> {
    let root = Path::new(path);
    let meta = fs::metadata(root).ok()?;
    if meta.is_file() {
        return Some(path.to_string());
    }
    if !meta.is_dir() {
        return None;
    }
    let mut stack = vec![root.to_path_buf()];
    let mut files: Vec<String> = Vec::new();
    'walk: while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push(entry_path),
                Ok(kind) if kind.is_file() => {
                    files.push(entry_path.to_string_lossy().into_owned());
                    if files.len() >= MAX_ENTRIES {
                        break 'walk;
                    }
                }
                // Symlinked files are listed; symlinked directories are not
                // followed.
                Ok(kind) if kind.is_symlink() && entry_path.is_file() => {
                    files.push(entry_path.to_string_lossy().into_owned());
                    if files.len() >= MAX_ENTRIES {
                        break 'walk;
                    }
                }
                _ => {}
            }
        }
    }
    files.sort();
    Some(join_capped(&files, '|', MAX_BYTES))
}

/// Creates `path` and any missing parents: 1 when it exists afterwards
/// (created now or already present), 0 on failure (including an empty path).
fn mkdir_p(path: &str) -> i64 {
    if path.is_empty() {
        return 0;
    }
    if fs::create_dir_all(path).is_ok() {
        1
    } else {
        0
    }
}

/// Copies `src` to `dst`, replacing `dst`: the number of bytes copied, or
/// NULL on failure or when `src` exceeds `MAX_BYTES`.
fn copy_file(src: &str, dst: &str) -> Option<i64> {
    let len = fs::metadata(src).ok()?.len();
    if len > MAX_BYTES as u64 {
        return None;
    }
    let copied = fs::copy(src, dst).ok()?;
    i64::try_from(copied).ok()
}

/// Moves `src` to `dst`: 1 on success, NULL on failure. Falls back to
/// copy + delete when a plain rename is impossible (e.g. another volume),
/// still honoring the `MAX_BYTES` cap.
fn move_file(src: &str, dst: &str) -> Option<i64> {
    if fs::rename(src, dst).is_ok() {
        return Some(1);
    }
    let len = fs::metadata(src).ok()?.len();
    if len > MAX_BYTES as u64 {
        return None;
    }
    fs::copy(src, dst).ok()?;
    fs::remove_file(src).ok()?;
    Some(1)
}

/// File text split into lines and rejoined with `\n` (CRLF becomes LF, a
/// trailing newline is dropped). NULL on I/O error, oversized file or
/// non-UTF-8 content.
fn read_lines(path: &str) -> Option<String> {
    let text = String::from_utf8(read_capped(path)?).ok()?;
    Some(text.lines().collect::<Vec<_>>().join("\n"))
}

/// Writes `text` line by line with `\n` terminators, replacing the file:
/// the number of bytes written, or NULL on failure or when `text` exceeds
/// `MAX_BYTES`.
fn write_lines(path: &str, text: &str) -> Option<i64> {
    if text.len() > MAX_BYTES {
        return None;
    }
    let file = File::create(path).ok()?;
    let mut writer = BufWriter::new(file);
    let mut written: usize = 0;
    for line in text.lines() {
        writer.write_all(line.as_bytes()).ok()?;
        writer.write_all(b"\n").ok()?;
        written = written.saturating_add(line.len() + 1);
    }
    writer.flush().ok()?;
    i64::try_from(written).ok()
}

/// Distinct extensions of the files directly inside `dir`, sorted and
/// joined with `|`; NULL when the directory cannot be read. Extension-less
/// files are skipped, `archive.tar.gz` contributes `gz` and hidden files
/// (`.bashrc`) contribute nothing.
fn file_ext_list(dir: &str) -> Option<String> {
    let mut exts: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .extension()
                .map(|ext| ext.to_string_lossy().into_owned())
        })
        .filter(|ext| !ext.is_empty())
        .collect();
    exts.sort();
    exts.dedup();
    Some(join_capped(&exts, '|', MAX_BYTES))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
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

    /// Unique path below the system temporary directory.
    fn temp_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "sx_fileio_deep_{}_{}_{}",
            std::process::id(),
            n,
            tag
        ))
    }

    /// Best-effort cleanup of a temporary file or directory tree.
    fn cleanup(path: &Path) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_dir_all(path);
    }

    fn text_of(db: &Connection, sql: &str, p: &str) -> Option<String> {
        db.query_row(sql, params![p], |row| row.get(0)).expect(sql)
    }

    fn int_of(db: &Connection, sql: &str, p: &str) -> Option<i64> {
        db.query_row(sql, params![p], |row| row.get(0)).expect(sql)
    }

    #[test]
    fn mkdir_copy_and_move_roundtrip() -> Result<()> {
        let db = db()?;
        let dir = temp_path("dirs");
        let nested = dir.join("a").join("b");
        let n = nested.to_string_lossy().into_owned();

        assert_eq!(int_of(&db, "select mkdir_p(?1)", &n), Some(1));
        assert!(nested.is_dir());
        // Already existing: still 1. Empty path: 0.
        assert_eq!(int_of(&db, "select mkdir_p(?1)", &n), Some(1));
        assert_eq!(int_of(&db, "select mkdir_p(?1)", ""), Some(0));

        let src = dir.join("src.txt");
        let dst = dir.join("copy.txt");
        let moved = dir.join("moved.txt");
        io(fs::write(&src, b"hello"))?;
        let s = src.to_string_lossy().into_owned();
        let t = dst.to_string_lossy().into_owned();
        let m = moved.to_string_lossy().into_owned();

        let copied: Option<i64> =
            db.query_row("select copy_file(?1, ?2)", params![s, t], |r| r.get(0))?;
        assert_eq!(copied, Some(5));
        assert_eq!(io(fs::read(&dst))?, b"hello".to_vec());

        let moved_n: Option<i64> =
            db.query_row("select move_file(?1, ?2)", params![t, m], |r| r.get(0))?;
        assert_eq!(moved_n, Some(1));
        assert!(!dst.exists());
        assert_eq!(io(fs::read(&moved))?, b"hello".to_vec());

        // Missing sources are NULL, not errors.
        let missing = dir.join("missing.txt").to_string_lossy().into_owned();
        let copied: Option<i64> =
            db.query_row("select copy_file(?1, ?2)", params![missing, m], |r| {
                r.get(0)
            })?;
        assert_eq!(copied, None);

        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn glob_matches_one_component_and_walk_recurses() -> Result<()> {
        let db = db()?;
        let dir = temp_path("tree");
        io(fs::create_dir_all(dir.join("sub")))?;
        for name in ["b.csv", "a.csv", "c.txt"] {
            io(fs::write(dir.join(name), b"x"))?;
        }
        io(fs::write(dir.join("sub").join("d.csv"), b"x"))?;

        let expected_csv = [dir.join("a.csv"), dir.join("b.csv")]
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("|");
        let pattern = dir.join("*.csv").to_string_lossy().into_owned();
        assert_eq!(
            text_of(&db, "select glob_dir(?1)", &pattern).as_deref(),
            Some(expected_csv.as_str())
        );
        // `?` matches exactly one character, so the same two files match.
        let pattern = dir.join("?.csv").to_string_lossy().into_owned();
        assert_eq!(
            text_of(&db, "select glob_dir(?1)", &pattern).as_deref(),
            Some(expected_csv.as_str())
        );

        // walk_dir descends into subdirectories and is sorted.
        let mut expected_all: Vec<String> = ["a.csv", "b.csv", "c.txt"]
            .iter()
            .map(|name| dir.join(name).to_string_lossy().into_owned())
            .collect();
        expected_all.push(dir.join("sub").join("d.csv").to_string_lossy().into_owned());
        expected_all.sort();
        let expected_all = expected_all.join("|");
        let walked = text_of(&db, "select walk_dir(?1)", &dir.to_string_lossy());
        assert_eq!(walked.as_deref(), Some(expected_all.as_str()));

        // A missing directory is an I/O error for both.
        let missing = temp_path("no_such_dir");
        let missing_glob = missing.join("*.csv").to_string_lossy().into_owned();
        let missing_dir = missing.to_string_lossy().into_owned();
        assert_eq!(text_of(&db, "select glob_dir(?1)", &missing_glob), None);
        assert_eq!(text_of(&db, "select walk_dir(?1)", &missing_dir), None);

        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn line_roundtrip_normalizes_newlines() -> Result<()> {
        let db = db()?;
        let path = temp_path("lines.txt");
        let p = path.to_string_lossy().into_owned();

        let written: Option<i64> = db.query_row(
            "select write_lines(?1, ?2)",
            params![p.as_str(), "l1\nl2"],
            |r| r.get(0),
        )?;
        assert_eq!(written, Some(6));
        assert_eq!(io(fs::read_to_string(&path))?, "l1\nl2\n");

        assert_eq!(
            text_of(&db, "select read_lines(?1)", &p).as_deref(),
            Some("l1\nl2")
        );

        // CRLF on disk reads back as LF.
        io(fs::write(&path, b"a\r\nb\r\n"))?;
        assert_eq!(
            text_of(&db, "select read_lines(?1)", &p).as_deref(),
            Some("a\nb")
        );

        // INTEGER content is written as its decimal text.
        let written: Option<i64> =
            db.query_row("select write_lines(?1, 42)", params![p.as_str()], |r| {
                r.get(0)
            })?;
        assert_eq!(written, Some(3));

        // Missing files are NULL.
        let missing = temp_path("no_lines.txt").to_string_lossy().into_owned();
        assert_eq!(text_of(&db, "select read_lines(?1)", &missing), None);

        cleanup(&path);
        Ok(())
    }

    #[test]
    fn ext_list_is_distinct_and_sorted() -> Result<()> {
        let db = db()?;
        let dir = temp_path("exts");
        io(fs::create_dir(&dir))?;
        for name in ["a.txt", "b.txt", "c.csv", "d.md", "noext", ".hidden"] {
            io(fs::write(dir.join(name), b"x"))?;
        }
        // Directories are ignored even when their name has an extension.
        io(fs::create_dir(dir.join("dir.zip")))?;

        let d = dir.to_string_lossy().into_owned();
        assert_eq!(
            text_of(&db, "select file_ext_list(?1)", &d).as_deref(),
            Some("csv|md|txt")
        );

        let missing = temp_path("no_exts").to_string_lossy().into_owned();
        assert_eq!(text_of(&db, "select file_ext_list(?1)", &missing), None);

        cleanup(&dir);
        Ok(())
    }

    #[test]
    fn wildcard_matching_stays_within_a_component() {
        assert!(wildcard_match("*.csv", "a.csv"));
        assert!(wildcard_match("a?c", "abc"));
        assert!(!wildcard_match("a?c", "ac"));
        assert!(!wildcard_match("*.csv", "a.txt"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("a*b*c", "aXbYc"));
        assert!(!wildcard_match("a*b*c", "aXbY"));
    }
}
