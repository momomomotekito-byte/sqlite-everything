//! Lexical path helpers. Nothing here touches the filesystem.
//!
//! Both `/` and `\` are separators on every platform, so a Windows path stored
//! in a database behaves the same when queried from Linux (and vice versa).
//! Roots are a leading separator, a drive (`C:`), or a UNC share
//! (`\\server\share`). Returned paths keep the separator style of their input;
//! [`path_join`] falls back to the platform separator only when neither
//! argument contains one.
//!
//! Hidden files (`.bashrc`) have no extension, `archive.tar.gz` has extension
//! `gz` and stem `archive.tar`, and a trailing dot gives an empty extension.
//! NULL and non-TEXT arguments yield NULL.

use crate::util::flags;
use rusqlite::{functions::Context, Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("path_ext", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|p| ext(&p)))
    })?;
    db.create_scalar_function("path_stem", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|p| stem(&p)))
    })?;
    db.create_scalar_function("path_filename", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|p| filename(&p).map(str::to_string)))
    })?;
    db.create_scalar_function("path_dir", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|p| dir(&p)))
    })?;
    db.create_scalar_function("path_join", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(a), Some(b)) => Some(join(&a, &b)),
            _ => None,
        })
    })?;
    db.create_scalar_function("path_is_absolute", 1, flags(), |ctx| {
        Ok(text(ctx, 0).map(|p| is_absolute(&p)))
    })?;
    db.create_scalar_function("path_normalize", 1, flags(), |ctx| {
        Ok(text(ctx, 0).map(|p| normalize(&p)))
    })?;
    db.create_scalar_function("path_parts", 1, flags(), |ctx| {
        Ok(text(ctx, 0).map(|p| parts(&p)))
    })?;
    db.create_scalar_function("path_with_ext", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(p), Some(e)) => Some(with_ext(&p, &e)),
            _ => None,
        })
    })?;
    db.create_scalar_function("path_common_prefix", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(a), Some(b)) => Some(common_prefix(&a, &b)),
            _ => None,
        })
    })?;
    Ok(())
}

/// Reads a TEXT argument, mapping NULL and non-text values to `None`.
fn text(ctx: &Context<'_>, i: usize) -> Option<String> {
    ctx.get::<Option<String>>(i).ok().flatten()
}

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

fn sep_byte(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// A path split into its root prefix and the rest.
struct Parsed<'a> {
    /// Root text without trailing separators: `""`, `"/"`, `"C:"`, `"\\srv\\shr"`.
    prefix: &'a str,
    /// Whether the path starts at a root (separator, drive root or UNC share).
    rooted: bool,
    /// Everything after the root; never starts with a separator.
    rest: &'a str,
}

/// Splits `p` into root and remainder, recognizing both separator characters.
fn parse(p: &str) -> Parsed<'_> {
    let bytes = p.as_bytes();
    // Drive prefix: "C:" (drive-relative) or "C:\..." (drive root).
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &p[2..];
        let trimmed = rest.trim_start_matches(is_sep);
        return Parsed {
            prefix: &p[..2],
            rooted: trimmed.len() != rest.len(),
            rest: trimmed,
        };
    }
    let lead = bytes.iter().take_while(|b| sep_byte(**b)).count();
    match lead {
        0 => Parsed {
            prefix: "",
            rooted: false,
            rest: p,
        },
        1 => Parsed {
            prefix: &p[..1],
            rooted: true,
            rest: &p[1..],
        },
        2 => {
            // A UNC share: "\\server\share" (either separator spelling).
            let after = &p[2..];
            let server_end = after.find(is_sep).unwrap_or(after.len());
            if server_end == after.len() {
                return Parsed {
                    prefix: p,
                    rooted: true,
                    rest: "",
                };
            }
            let share = after[server_end..].trim_start_matches(is_sep);
            let share_start = after.len() - share.len();
            let share_end = share_start + share.find(is_sep).unwrap_or(share.len());
            let mut prefix_end = 2 + share_end;
            while prefix_end > 2 && sep_byte(p.as_bytes()[prefix_end - 1]) {
                prefix_end -= 1;
            }
            Parsed {
                prefix: &p[..prefix_end],
                rooted: true,
                rest: p[prefix_end..].trim_start_matches(is_sep),
            }
        }
        _ => Parsed {
            // "///x" is just a root followed by "x".
            prefix: &p[..1],
            rooted: true,
            rest: &p[lead..],
        },
    }
}

/// Final component, with `.` skipped and `..` (or nothing) rejected.
fn filename(p: &str) -> Option<&str> {
    let pa = parse(p);
    let mut last = None;
    for seg in pa.rest.split(is_sep) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        last = Some(seg);
    }
    match last {
        Some("..") | None => None,
        Some(name) => Some(name),
    }
}

/// Extension of the final component: `None` when there is none (hidden files
/// included), `Some("")` for a trailing dot.
fn ext(p: &str) -> Option<String> {
    let name = filename(p)?;
    match name.rfind('.') {
        None | Some(0) => None,
        Some(i) => Some(name[i + 1..].to_string()),
    }
}

/// Final component without its extension (`.bashrc` keeps its leading dot).
fn stem(p: &str) -> Option<String> {
    let name = filename(p)?;
    match name.rfind('.') {
        Some(i) if i > 0 => Some(name[..i].to_string()),
        _ => Some(name.to_string()),
    }
}

/// Parent directory, mirroring `std::path::Path::parent` (empty text for a
/// single relative component, NULL when the path is only a root).
fn dir(p: &str) -> Option<String> {
    if p.is_empty() {
        return None;
    }
    let pa = parse(p);
    let mut end = p.len();
    while end > pa.prefix.len() && sep_byte(p.as_bytes()[end - 1]) {
        end -= 1;
    }
    if end <= pa.prefix.len() {
        return None;
    }
    match p[..end].rfind(is_sep) {
        Some(i) => {
            let mut cut = i.max(pa.prefix.len());
            while cut > pa.prefix.len() && sep_byte(p.as_bytes()[cut - 1]) {
                cut -= 1;
            }
            // "C:\a" has parent "C:\", not the drive-relative "C:".
            if cut == pa.prefix.len() && cut > 0 && p.as_bytes()[cut - 1] == b':' && cut < end {
                cut += 1;
            }
            Some(p[..cut].to_string())
        }
        None => Some(pa.prefix.to_string()),
    }
}

/// Joins two paths: a second argument that starts at a root replaces the
/// first, and an empty argument leaves the other untouched.
fn join(a: &str, b: &str) -> String {
    if b.is_empty() {
        return a.to_string();
    }
    if a.is_empty() {
        return b.to_string();
    }
    let pb = parse(b);
    if pb.rooted || !pb.prefix.is_empty() {
        return b.to_string();
    }
    let sep = sep_style(a)
        .or_else(|| sep_style(b))
        .unwrap_or(std::path::MAIN_SEPARATOR);
    let mut out = String::with_capacity(a.len() + b.len() + 1);
    let base = a.trim_end_matches(is_sep);
    if base.is_empty() {
        // `a` is only separators: keep one root separator.
        out.push(sep);
    } else {
        // Unify the style so the junction never mixes separators.
        out.extend(base.chars().map(|c| if is_sep(c) { sep } else { c }));
        out.push(sep);
    }
    out.extend(b.chars().map(|c| if is_sep(c) { sep } else { c }));
    out
}

/// First separator used by `s`, if any.
fn sep_style(s: &str) -> Option<char> {
    s.chars().find(|c| is_sep(*c))
}

/// Lexically folds `.` and `..`, keeping the root intact and preserving the
/// separator style. Empty input stays empty; a relative path that vanishes
/// becomes `.`.
fn normalize(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let pa = parse(p);
    let sep = sep_style(p).unwrap_or(std::path::MAIN_SEPARATOR);
    let mut segs: Vec<&str> = Vec::new();
    for seg in pa.rest.split(is_sep) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            // Pop the previous component when it can be cancelled; otherwise
            // keep climbing only for relative paths (a root stops the climb).
            let can_pop = matches!(segs.last(), Some(last) if *last != "..");
            if can_pop {
                segs.pop();
            } else if !pa.rooted {
                segs.push(seg);
            }
        } else {
            segs.push(seg);
        }
    }
    if segs.is_empty() {
        if pa.rooted {
            let mut root = pa.prefix.to_string();
            if !root.ends_with(is_sep) && root.ends_with(':') {
                root.push(sep);
            }
            return root;
        }
        if pa.prefix.is_empty() {
            return ".".to_string();
        }
        return pa.prefix.to_string();
    }
    build(pa.prefix, pa.rooted, &segs, sep)
}

/// Rebuilds a path from a root prefix and components with one separator style.
fn build(prefix: &str, rooted: bool, segs: &[&str], sep: char) -> String {
    let mut out = String::new();
    out.push_str(prefix);
    for (i, seg) in segs.iter().enumerate() {
        if i == 0 {
            // "C:foo" is drive-relative: no separator after the drive.
            if rooted && !prefix.ends_with(is_sep) {
                out.push(sep);
            }
        } else {
            out.push(sep);
        }
        out.push_str(seg);
    }
    out
}

/// Whether the path starts at a root. `C:foo` is drive-relative, not absolute.
fn is_absolute(p: &str) -> bool {
    parse(p).rooted
}

/// Non-empty components except `.`, joined with `|` (`..` is kept). A `|`
/// inside a component makes the result ambiguous.
fn parts(p: &str) -> String {
    kept(parse(p).rest).join("|")
}

/// Replaces the extension of the final component. `ext` is used verbatim after
/// stripping one leading dot; an empty `ext` removes the extension. Paths
/// without a final component are returned unchanged.
fn with_ext(p: &str, ext: &str) -> String {
    let pa = parse(p);
    let trimmed = p.trim_end_matches(is_sep);
    let start = match trimmed.rfind(is_sep) {
        Some(i) => i + 1,
        None => pa.prefix.len(),
    };
    // A component that lies inside the root (e.g. the share of a UNC path),
    // or no component at all, means there is nothing to rename.
    if start < pa.prefix.len() || trimmed.len() <= start {
        return p.to_string();
    }
    let name = &trimmed[start..];
    if name == "." || name == ".." {
        return p.to_string();
    }
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    let stem = match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    };
    let mut out = String::with_capacity(trimmed.len() + ext.len() + 1);
    out.push_str(&trimmed[..start]);
    out.push_str(stem);
    if !ext.is_empty() {
        out.push('.');
        out.push_str(ext);
    }
    out
}

/// Longest common prefix that ends on a component boundary. The root (drive,
/// UNC share, `/`) is compared case-insensitively; components are compared
/// case-sensitively.
fn common_prefix(a: &str, b: &str) -> String {
    let pa = parse(a);
    let pb = parse(b);
    if root_key(&pa) != root_key(&pb) {
        return String::new();
    }
    let sa = kept(pa.rest);
    let sb = kept(pb.rest);
    let mut n = 0;
    while n < sa.len() && n < sb.len() && sa[n] == sb[n] {
        n += 1;
    }
    if n == 0 {
        return pa.prefix.to_string();
    }
    let sep = sep_style(a)
        .or_else(|| sep_style(b))
        .unwrap_or(std::path::MAIN_SEPARATOR);
    build(pa.prefix, pa.rooted, &sa[..n], sep)
}

/// Components that carry meaning: skips empty ones and `.`.
fn kept(s: &str) -> Vec<&str> {
    s.split(is_sep)
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect()
}

/// Comparable identity of a root, insensitive to separator spelling and case.
fn root_key(pa: &Parsed<'_>) -> (bool, String) {
    (
        pa.rooted,
        pa.prefix
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_ascii_lowercase(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory database");
        register(&db).expect("register path functions");
        db
    }

    fn text_of(db: &Connection, sql: &str) -> Option<String> {
        db.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    fn int_of(db: &Connection, sql: &str) -> Option<i64> {
        db.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    #[test]
    fn components_handle_mixed_separators_and_trailing_slashes() {
        let db = setup();
        let t = |sql: &str| text_of(&db, sql);

        assert_eq!(
            t(r"SELECT path_filename('a\b/c.txt')").as_deref(),
            Some("c.txt")
        );
        assert_eq!(t(r"SELECT path_dir('a\b/c.txt')").as_deref(), Some(r"a\b"));
        assert_eq!(t("SELECT path_filename('a/b/')").as_deref(), Some("b"));
        assert_eq!(t("SELECT path_dir('/a/b')").as_deref(), Some("/a"));
        assert_eq!(t("SELECT path_dir('a')").as_deref(), Some(""));
        assert_eq!(t("SELECT path_dir('/')"), None);
        assert_eq!(t("SELECT path_filename('')"), None);
        assert_eq!(t("SELECT path_filename('..')"), None);

        // Extensions: hidden files have none, multi-dot names and trailing
        // dots follow std::path.
        assert_eq!(
            t("SELECT path_ext('archive.tar.gz')").as_deref(),
            Some("gz")
        );
        assert_eq!(
            t("SELECT path_stem('archive.tar.gz')").as_deref(),
            Some("archive.tar")
        );
        assert_eq!(t("SELECT path_ext('.bashrc')"), None);
        assert_eq!(t("SELECT path_stem('.bashrc')").as_deref(), Some(".bashrc"));
        assert_eq!(t("SELECT path_ext('foo.')").as_deref(), Some(""));
        assert_eq!(t("SELECT path_stem('foo.')").as_deref(), Some("foo"));
    }

    #[test]
    fn roots_cover_drives_unc_and_relative_paths() {
        let db = setup();
        let t = |sql: &str| text_of(&db, sql);
        let b = |sql: &str| int_of(&db, sql);

        assert_eq!(b(r"SELECT path_is_absolute('C:\x')"), Some(1));
        assert_eq!(b(r"SELECT path_is_absolute('C:x')"), Some(0));
        assert_eq!(b("SELECT path_is_absolute('/x')"), Some(1));
        assert_eq!(b("SELECT path_is_absolute('x')"), Some(0));
        assert_eq!(b(r"SELECT path_is_absolute('\\server\share')"), Some(1));
        assert_eq!(b("SELECT path_is_absolute('')"), Some(0));
        assert_eq!(b("SELECT path_is_absolute('..')"), Some(0));

        assert_eq!(
            t(r"SELECT path_filename('C:\x\y.txt')").as_deref(),
            Some("y.txt")
        );
        assert_eq!(
            t(r"SELECT path_dir('C:\x\y.txt')").as_deref(),
            Some(r"C:\x")
        );
        assert_eq!(t(r"SELECT path_dir('C:\x')").as_deref(), Some(r"C:\"));
        assert_eq!(
            t(r"SELECT path_dir('\\server\share\f')").as_deref(),
            Some(r"\\server\share")
        );
        assert_eq!(t(r"SELECT path_dir('C:x')").as_deref(), Some("C:"));
    }

    #[test]
    fn normalize_folds_dots_and_protects_roots() {
        let db = setup();
        let t = |sql: &str| text_of(&db, sql);

        assert_eq!(
            t("SELECT path_normalize('a/./b/../c')").as_deref(),
            Some("a/c")
        );
        assert_eq!(
            t("SELECT path_normalize('/a/../../b')").as_deref(),
            Some("/b")
        );
        assert_eq!(
            t(r"SELECT path_normalize('C:\a\..\b')").as_deref(),
            Some(r"C:\b")
        );
        assert_eq!(
            t("SELECT path_normalize('//server/share/../x')").as_deref(),
            Some("//server/share/x")
        );
        assert_eq!(
            t("SELECT path_normalize('../a/../..')").as_deref(),
            Some("..")
        );
        assert_eq!(t("SELECT path_normalize('a/..')").as_deref(), Some("."));
        assert_eq!(t("SELECT path_normalize('')").as_deref(), Some(""));
        assert_eq!(
            t(r"SELECT path_normalize('a\b/./c')").as_deref(),
            Some(r"a\b\c")
        );
    }

    #[test]
    fn join_keeps_one_separator_style() {
        let db = setup();
        let t = |sql: &str| text_of(&db, sql);
        let native = std::path::MAIN_SEPARATOR.to_string();

        assert_eq!(t("SELECT path_join('a/b', 'c')").as_deref(), Some("a/b/c"));
        assert_eq!(
            t(r"SELECT path_join('a\b', 'c')").as_deref(),
            Some(r"a\b\c")
        );
        assert_eq!(t("SELECT path_join('a', '')").as_deref(), Some("a"));
        assert_eq!(t("SELECT path_join('', 'b')").as_deref(), Some("b"));
        assert_eq!(t("SELECT path_join('a', '/b')").as_deref(), Some("/b"));
        assert_eq!(t("SELECT path_join('a', 'b')"), Some(native));

        assert_eq!(
            t("SELECT path_with_ext('a/b.txt', 'md')").as_deref(),
            Some("a/b.md")
        );
        assert_eq!(
            t("SELECT path_with_ext('a/b', '.md')").as_deref(),
            Some("a/b.md")
        );
        assert_eq!(
            t("SELECT path_with_ext('a/.bashrc', 'md')").as_deref(),
            Some("a/.bashrc.md")
        );
        assert_eq!(
            t("SELECT path_with_ext('a/b.txt', '')").as_deref(),
            Some("a/b")
        );
        assert_eq!(t("SELECT path_with_ext('/', 'md')").as_deref(), Some("/"));
    }

    #[test]
    fn parts_common_prefix_and_nulls() {
        let db = setup();
        let t = |sql: &str| text_of(&db, sql);

        assert_eq!(
            t("SELECT path_parts('/a/./b/../c')").as_deref(),
            Some("a|b|..|c")
        );
        assert_eq!(t(r"SELECT path_parts('C:\a\b')").as_deref(), Some("a|b"));
        assert_eq!(t("SELECT path_parts('')").as_deref(), Some(""));

        assert_eq!(
            t("SELECT path_common_prefix('a/b/c', 'a/b/d')").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            t("SELECT path_common_prefix('/a/b', '/a/c')").as_deref(),
            Some("/a")
        );
        assert_eq!(
            t("SELECT path_common_prefix('a/b', 'a/bc')").as_deref(),
            Some("a")
        );
        assert_eq!(
            t(r"SELECT path_common_prefix('C:\a', 'D:\b')").as_deref(),
            Some("")
        );
        assert_eq!(
            t(r"SELECT path_common_prefix('C:\a', 'c:/b')").as_deref(),
            Some("C:")
        );

        // NULL and non-text arguments yield NULL instead of an error.
        assert_eq!(t("SELECT path_ext(NULL)"), None);
        assert_eq!(t("SELECT path_ext(7)"), None);
        assert_eq!(t("SELECT path_join(NULL, 'a')"), None);
        assert_eq!(t("SELECT path_with_ext('a.txt', NULL)"), None);
    }
}
