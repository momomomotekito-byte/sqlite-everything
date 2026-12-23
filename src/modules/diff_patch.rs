//! Unified-diff generation and patch application.
//!
//! `diff_unified` renders a standard unified diff (`---`/`+++` headers plus
//! `@@` hunks) and the `patch_*` family inspects and applies such patches:
//! `patch_apply` applies a patch forward, `diff_apply_reverse` applies it
//! backward, `patch_stats`, `patch_hunks` and `patch_files` summarize it and
//! `patch_is_valid` reports whether it parses.
//!
//! Lines are split on `\n` and a trailing `\r` is ignored, so patches with
//! CRLF line endings work too. Hunk headers use the usual
//! `@@ -a,b +c,d @@` form where the counts default to 1. A hunk body must
//! agree with the counts in its header. Malformed patches, and hunks whose
//! context does not match the input, produce `NULL` instead of an error.

use crate::util::{flags, int, s};

/// Context lines used by `diff_unified` when the argument is omitted.
const DEFAULT_CONTEXT: usize = 3;

/// Upper bound on LCS table cells before `diff_unified` falls back to a
/// coarse prefix/suffix diff. 4M cells of `u32` is 16 MiB of memory.
const MAX_CELLS: u128 = 4_000_000;

/// One step of an LCS edit script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// One hunk of a unified diff.
struct Hunk<'a> {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    /// Marker (`' '`, `'-'` or `'+'`) and content of each body line.
    lines: Vec<(char, &'a str)>,
}

/// Register every diff/patch function on the connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("patch_apply", 2, flags(), |ctx| {
        Ok(apply_patch_impl(&s(ctx, 0)?, &s(ctx, 1)?, false))
    })?;
    db.create_scalar_function("patch_stats", 1, flags(), |ctx| {
        Ok(patch_stats(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("patch_hunks", 1, flags(), |ctx| {
        Ok(count_hunks(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("diff_unified", -1, flags(), |ctx| {
        if ctx.len() < 2 {
            return Err(crate::util::err(
                "diff_unified requires at least 2 arguments (a, b [, context])",
            ));
        }
        let a = s(ctx, 0)?;
        let b = s(ctx, 1)?;
        let context = if ctx.len() >= 3 {
            match usize::try_from(int(ctx, 2)?.max(0)) {
                Ok(value) => value,
                Err(_) => usize::MAX,
            }
        } else {
            DEFAULT_CONTEXT
        };
        Ok(diff_unified(&a, &b, context))
    })?;
    db.create_scalar_function("diff_apply_reverse", 2, flags(), |ctx| {
        Ok(apply_patch_impl(&s(ctx, 0)?, &s(ctx, 1)?, true))
    })?;
    db.create_scalar_function("patch_files", 1, flags(), |ctx| {
        Ok(patch_files(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("patch_is_valid", 1, flags(), |ctx| {
        Ok(patch_is_valid(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Split text into lines on `\n`; an empty string has no lines.
///
/// A trailing newline therefore produces one final empty segment, which
/// keeps `"x"` and `"x\n"` distinguishable and lets a join reproduce the
/// input exactly.
fn split_line_refs(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

/// Drop a trailing carriage return from a line.
fn strip_cr(line: &str) -> &str {
    match line.strip_suffix('\r') {
        Some(rest) => rest,
        None => line,
    }
}

/// Parse `start` or `start,count` from a hunk header range.
fn parse_range(part: &str) -> Option<(usize, usize)> {
    match part.split_once(',') {
        Some((start, count)) => Some((start.trim().parse().ok()?, count.trim().parse().ok()?)),
        None => Some((part.trim().parse().ok()?, 1)),
    }
}

/// Parse `@@ -a,b +c,d @@` (counts optional, trailing section title allowed).
fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let (old_part, rest) = rest.split_once(" +")?;
    let new_part = match rest.split_once(' ') {
        Some((part, _)) => part,
        None => rest,
    };
    let new_part = new_part.trim_end_matches('@');
    let (old_start, old_count) = parse_range(old_part)?;
    let (new_start, new_count) = parse_range(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

/// Parse every hunk of a patch.
///
/// Lines outside hunks (file headers, git metadata, markers) are ignored.
/// `None` means a hunk header or body is malformed.
fn parse_hunks(patch: &str) -> Option<Vec<Hunk<'_>>> {
    let mut hunks = Vec::new();
    let mut lines = patch.split('\n');
    while let Some(raw) = lines.next() {
        let line = strip_cr(raw);
        if !line.starts_with("@@") {
            continue;
        }
        let (old_start, old_count, new_start, new_count) = parse_hunk_header(line)?;
        let mut body: Vec<(char, &str)> = Vec::new();
        let mut old_left = old_count;
        let mut new_left = new_count;
        while old_left > 0 || new_left > 0 {
            let raw = lines.next()?;
            let line = strip_cr(raw);
            if let Some(rest) = line.strip_prefix(' ') {
                old_left = old_left.checked_sub(1)?;
                new_left = new_left.checked_sub(1)?;
                body.push((' ', rest));
            } else if let Some(rest) = line.strip_prefix('-') {
                old_left = old_left.checked_sub(1)?;
                body.push(('-', rest));
            } else if let Some(rest) = line.strip_prefix('+') {
                new_left = new_left.checked_sub(1)?;
                body.push(('+', rest));
            } else if line.starts_with('\\') {
                // "\ No newline at end of file": a marker, not a line.
            } else if line.is_empty() {
                // Some tools strip the trailing space of empty context lines.
                old_left = old_left.checked_sub(1)?;
                new_left = new_left.checked_sub(1)?;
                body.push((' ', ""));
            } else {
                return None;
            }
        }
        hunks.push(Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            lines: body,
        });
    }
    Some(hunks)
}

/// Old-file lines of a hunk: context and removed lines.
fn old_side<'a>(hunk: &Hunk<'a>) -> Vec<&'a str> {
    hunk.lines
        .iter()
        .filter(|line| line.0 != '+')
        .map(|line| line.1)
        .collect()
}

/// New-file lines of a hunk: context and added lines.
fn new_side<'a>(hunk: &Hunk<'a>) -> Vec<&'a str> {
    hunk.lines
        .iter()
        .filter(|line| line.0 != '-')
        .map(|line| line.1)
        .collect()
}

/// Convert a hunk side start/count into a zero-based line index.
///
/// A zero count means "insert after `start` lines", so `start` itself is the
/// index; otherwise the range is 1-based and starts at `start - 1`.
fn position(start: usize, count: usize) -> Option<i64> {
    let zero_based = if count == 0 {
        start
    } else {
        start.checked_sub(1)?
    };
    i64::try_from(zero_based).ok()
}

/// Replace `matched` at `index` with `replacement`.
///
/// Returns `None` when the range is out of bounds or the existing lines
/// differ from `matched`.
fn replace_block(
    lines: &mut Vec<String>,
    index: i64,
    matched: &[&str],
    replacement: &[&str],
) -> Option<()> {
    let index = usize::try_from(index).ok()?;
    let end = index.checked_add(matched.len())?;
    if end > lines.len() {
        return None;
    }
    if !lines[index..end]
        .iter()
        .map(String::as_str)
        .eq(matched.iter().copied())
    {
        return None;
    }
    lines.splice(
        index..end,
        replacement.iter().map(|line| (*line).to_string()),
    );
    Some(())
}

/// Apply parsed hunks forward or backward to `original`.
fn apply_hunks(original: &str, hunks: &[Hunk<'_>], reverse: bool) -> Option<String> {
    let mut lines: Vec<String> = split_line_refs(original)
        .into_iter()
        .map(|line| line.to_string())
        .collect();
    if reverse {
        // Later hunks are reverted first, so earlier line numbers stay valid.
        for hunk in hunks.iter().rev() {
            let matched = new_side(hunk);
            let replacement = old_side(hunk);
            let index = position(hunk.new_start, hunk.new_count)?;
            replace_block(&mut lines, index, &matched, &replacement)?;
        }
    } else {
        let mut offset: i64 = 0;
        for hunk in hunks {
            let matched = old_side(hunk);
            let replacement = new_side(hunk);
            let base = position(hunk.old_start, hunk.old_count)?;
            let index = base.checked_add(offset)?;
            replace_block(&mut lines, index, &matched, &replacement)?;
            let delta = i64::try_from(hunk.new_count)
                .ok()?
                .checked_sub(i64::try_from(hunk.old_count).ok()?)?;
            offset = offset.checked_add(delta)?;
        }
    }
    Some(lines.join("\n"))
}

/// Shared body of `patch_apply` and `diff_apply_reverse`.
fn apply_patch_impl(original: &str, patch: &str, reverse: bool) -> Option<String> {
    let hunks = parse_hunks(patch)?;
    if hunks.is_empty() {
        // An empty patch is a no-op; anything else without hunks is garbage.
        return if patch.trim().is_empty() {
            Some(original.to_string())
        } else {
            None
        };
    }
    apply_hunks(original, &hunks, reverse)
}

/// `added:removed:hunks` summary of a patch.
fn patch_stats(patch: &str) -> Option<String> {
    let hunks = parse_hunks(patch)?;
    if hunks.is_empty() {
        return if patch.trim().is_empty() {
            Some("0:0:0".to_string())
        } else {
            None
        };
    }
    let mut added = 0usize;
    let mut removed = 0usize;
    for hunk in &hunks {
        for line in &hunk.lines {
            match line.0 {
                '+' => added = added.saturating_add(1),
                '-' => removed = removed.saturating_add(1),
                _ => {}
            }
        }
    }
    Some(format!("{}:{}:{}", added, removed, hunks.len()))
}

/// Number of well-formed `@@` hunk headers in the text.
fn count_hunks(patch: &str) -> i64 {
    let mut count: i64 = 0;
    for line in patch.split('\n') {
        if parse_hunk_header(strip_cr(line)).is_some() {
            count = count.saturating_add(1);
        }
    }
    count
}

/// `1` when the patch parses into at least one well-formed hunk, else `0`.
fn patch_is_valid(patch: &str) -> i64 {
    match parse_hunks(patch) {
        Some(hunks) if !hunks.is_empty() => 1,
        _ => 0,
    }
}

/// File name of a `---`/`+++` header, without a trailing timestamp.
fn header_name(rest: &str) -> &str {
    match rest.split_once('\t') {
        Some((name, _)) => name,
        None => rest,
    }
}

/// `old|new` file names from the first `---`/`+++` header pair.
///
/// Hunk bodies are skipped, so removed/added lines that happen to start with
/// `---`/`+++` are not mistaken for headers.
fn patch_files(patch: &str) -> Option<String> {
    let lines: Vec<&str> = patch.split('\n').map(strip_cr).collect();
    let mut old: Option<&str> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("@@") {
            if let Some((_, old_count, _, new_count)) = parse_hunk_header(line) {
                i += 1;
                let mut old_left = old_count;
                let mut new_left = new_count;
                while i < lines.len() && (old_left > 0 || new_left > 0) {
                    match lines[i].chars().next() {
                        Some(' ') => {
                            old_left = old_left.saturating_sub(1);
                            new_left = new_left.saturating_sub(1);
                        }
                        Some('-') => old_left = old_left.saturating_sub(1),
                        Some('+') => new_left = new_left.saturating_sub(1),
                        Some('\\') => {}
                        None => {
                            old_left = old_left.saturating_sub(1);
                            new_left = new_left.saturating_sub(1);
                        }
                        Some(_) => break,
                    }
                    i += 1;
                }
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            old = Some(header_name(rest));
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(name) = old {
                return Some(format!("{}|{}", name, header_name(rest)));
            }
        }
        i += 1;
    }
    None
}

/// `start` for a single line, `start,count` otherwise (GNU diff style).
fn range_text(start: usize, count: usize) -> String {
    if count == 1 {
        format!("{}", start)
    } else {
        format!("{},{}", start, count)
    }
}

/// Render a unified diff with `---`/`+++` headers.
///
/// `context` unchanged lines are kept around each change and nearby changes
/// share a hunk. Identical inputs produce an empty string.
fn diff_unified(a: &str, b: &str, context: usize) -> String {
    let old = split_line_refs(a);
    let new = split_line_refs(b);
    let ops = lcs_ops(&old, &new);
    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, (op, _))| *op != Op::Equal)
        .map(|(index, _)| index)
        .collect();
    if changes.is_empty() {
        return String::new();
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &change in &changes {
        let lo = change.saturating_sub(context);
        let hi = change
            .saturating_add(context)
            .saturating_add(1)
            .min(ops.len());
        match ranges.last_mut() {
            Some((_, end)) if lo <= *end => *end = (*end).max(hi),
            _ => ranges.push((lo, hi)),
        }
    }
    let mut out = String::from("--- a\n+++ b\n");
    let mut scanned = 0usize;
    let mut old_no = 0usize;
    let mut new_no = 0usize;
    for (lo, hi) in ranges {
        while scanned < lo {
            match ops[scanned].0 {
                Op::Equal => {
                    old_no += 1;
                    new_no += 1;
                }
                Op::Delete => old_no += 1,
                Op::Insert => new_no += 1,
            }
            scanned += 1;
        }
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for (op, _) in &ops[lo..hi] {
            match op {
                Op::Equal => {
                    old_count += 1;
                    new_count += 1;
                }
                Op::Delete => old_count += 1,
                Op::Insert => new_count += 1,
            }
        }
        let old_first = if old_count == 0 { old_no } else { old_no + 1 };
        let new_first = if new_count == 0 { new_no } else { new_no + 1 };
        out.push_str("@@ -");
        out.push_str(&range_text(old_first, old_count));
        out.push_str(" +");
        out.push_str(&range_text(new_first, new_count));
        out.push_str(" @@\n");
        for (op, index) in &ops[lo..hi] {
            match op {
                Op::Equal => {
                    out.push(' ');
                    out.push_str(old[*index]);
                    old_no += 1;
                    new_no += 1;
                }
                Op::Delete => {
                    out.push('-');
                    out.push_str(old[*index]);
                    old_no += 1;
                }
                Op::Insert => {
                    out.push('+');
                    out.push_str(new[*index]);
                    new_no += 1;
                }
            }
            out.push('\n');
        }
        scanned = hi;
    }
    out
}

/// Backtracked LCS edit script over two slices of lines.
///
/// Returns `(op, index)` pairs in output order. The index refers to `a` for
/// equal and delete steps and to `b` for insert steps. Very large inputs
/// fall back to a cheap prefix/suffix script so the table stays bounded.
fn lcs_ops(a: &[&str], b: &[&str]) -> Vec<(Op, usize)> {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        let mut ops = Vec::with_capacity(n.saturating_add(m));
        for i in 0..n {
            ops.push((Op::Delete, i));
        }
        for j in 0..m {
            ops.push((Op::Insert, j));
        }
        return ops;
    }
    if (n as u128 + 1) * (m as u128 + 1) > MAX_CELLS {
        return coarse_ops(a, b);
    }
    let width = m + 1;
    // `u32` is enough: the cell cap keeps the LCS length far below
    // `u32::MAX`, so no addition below can overflow.
    let mut dp = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * width + j] = if a[i] == b[j] {
                dp[(i + 1) * width + j + 1] + 1
            } else {
                dp[(i + 1) * width + j].max(dp[i * width + j + 1])
            };
        }
    }
    let mut ops = Vec::with_capacity(n.saturating_add(m));
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((Op::Equal, i));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * width + j] >= dp[i * width + j + 1] {
            ops.push((Op::Delete, i));
            i += 1;
        } else {
            ops.push((Op::Insert, j));
            j += 1;
        }
    }
    while i < n {
        ops.push((Op::Delete, i));
        i += 1;
    }
    while j < m {
        ops.push((Op::Insert, j));
        j += 1;
    }
    ops
}

/// Linear-time fallback for oversized inputs: the shared prefix and suffix
/// are kept and everything between them becomes one delete and one insert
/// block.
fn coarse_ops(a: &[&str], b: &[&str]) -> Vec<(Op, usize)> {
    let n = a.len();
    let m = b.len();
    let mut prefix = 0usize;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < n - prefix && suffix < m - prefix && a[n - 1 - suffix] == b[m - 1 - suffix] {
        suffix += 1;
    }
    let mut ops = Vec::with_capacity(n.saturating_add(m));
    for i in 0..prefix {
        ops.push((Op::Equal, i));
    }
    for i in prefix..n - suffix {
        ops.push((Op::Delete, i));
    }
    for j in prefix..m - suffix {
        ops.push((Op::Insert, j));
    }
    for k in 0..suffix {
        ops.push((Op::Equal, n - suffix + k));
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, Params};

    fn conn() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn opt_text<P: Params>(
        db: &Connection,
        sql: &str,
        params: P,
    ) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, params, |row| row.get(0))
    }

    fn text<P: Params>(db: &Connection, sql: &str, params: P) -> rusqlite::Result<String> {
        db.query_row(sql, params, |row| row.get(0))
    }

    fn number<P: Params>(db: &Connection, sql: &str, params: P) -> rusqlite::Result<i64> {
        db.query_row(sql, params, |row| row.get(0))
    }

    #[test]
    fn diff_unified_roundtrips_through_patch_apply() -> rusqlite::Result<()> {
        let db = conn()?;
        let before = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nl12";
        let after = "l1\nL2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nL12";
        let patch = text(&db, "select diff_unified(?1, ?2, 3)", (before, after))?;
        assert!(patch.starts_with("--- a\n+++ b\n@@ "));
        assert_eq!(number(&db, "select patch_hunks(?1)", (&patch,))?, 2);
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", (before, &patch))?.as_deref(),
            Some(after)
        );
        assert_eq!(
            opt_text(&db, "select diff_apply_reverse(?1, ?2)", (after, &patch))?.as_deref(),
            Some(before)
        );
        Ok(())
    }

    #[test]
    fn patch_apply_tracks_hunk_offsets() -> rusqlite::Result<()> {
        let db = conn()?;
        let original = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl";
        let patch = concat!(
            "--- x\n",
            "+++ x\n",
            "@@ -2,0 +3,2 @@\n",
            "+i1\n",
            "+i2\n",
            "@@ -8 +10 @@\n",
            "-h\n",
            "+H\n",
            "@@ -11 +13 @@\n",
            "-k\n",
            "+K\n",
        );
        let expected = "a\nb\ni1\ni2\nc\nd\ne\nf\ng\nH\ni\nj\nK\nl";
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", (original, patch))?.as_deref(),
            Some(expected)
        );
        // A hunk whose context does not match yields NULL, not an error.
        let wrong = "a\nb\nc\nd\ne\nf\ng\nX\ni\nj\nk\nl";
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", (wrong, patch))?,
            None
        );
        Ok(())
    }

    #[test]
    fn patch_metadata_and_validation() -> rusqlite::Result<()> {
        let db = conn()?;
        let patch = concat!(
            "--- old.txt\t2024-01-01 00:00:00\n",
            "+++ new.txt\t2024-01-01 00:00:00\n",
            "@@ -1,2 +1,2 @@\n",
            " keep\n",
            "-drop\n",
            "+add\n",
            "@@ -10,0 +11,1 @@\n",
            "+tail\n",
        );
        assert_eq!(
            opt_text(&db, "select patch_stats(?1)", (patch,))?.as_deref(),
            Some("2:1:2")
        );
        assert_eq!(number(&db, "select patch_hunks(?1)", (patch,))?, 2);
        assert_eq!(
            opt_text(&db, "select patch_files(?1)", (patch,))?.as_deref(),
            Some("old.txt|new.txt")
        );
        assert_eq!(number(&db, "select patch_is_valid(?1)", (patch,))?, 1);
        assert_eq!(number(&db, "select patch_is_valid('not a patch')", ())?, 0);
        assert_eq!(
            opt_text(&db, "select patch_stats('not a patch')", ())?,
            None
        );
        assert_eq!(
            opt_text(&db, "select patch_files('not a patch')", ())?,
            None
        );
        // Git style headers are found as well.
        let git = concat!(
            "diff --git a/x b/x\n",
            "index 123..456 100644\n",
            "--- a/x\n",
            "+++ b/x\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
        );
        assert_eq!(
            opt_text(&db, "select patch_files(?1)", (git,))?.as_deref(),
            Some("a/x|b/x")
        );
        Ok(())
    }

    #[test]
    fn reverse_apply_restores_the_original() -> rusqlite::Result<()> {
        let db = conn()?;
        let patch = concat!(
            "--- a\n",
            "+++ b\n",
            "@@ -1,2 +1,2 @@\n",
            "-hello\n",
            "+hi\n",
            " world\n",
        );
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", ("hello\nworld", patch))?.as_deref(),
            Some("hi\nworld")
        );
        assert_eq!(
            opt_text(
                &db,
                "select diff_apply_reverse(?1, ?2)",
                ("hi\nworld", patch)
            )?
            .as_deref(),
            Some("hello\nworld")
        );
        // The new side must match for a reverse apply.
        assert_eq!(
            opt_text(
                &db,
                "select diff_apply_reverse(?1, ?2)",
                ("hi\nthere", patch)
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn hunk_header_defaults_and_insert_at_start() -> rusqlite::Result<()> {
        let db = conn()?;
        // Missing counts default to 1.
        let patch = "--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", ("x", patch))?.as_deref(),
            Some("y")
        );
        // -0,0 inserts before the first line.
        let prepend = "--- a\n+++ b\n@@ -0,0 +1 @@\n+top\n";
        assert_eq!(
            opt_text(&db, "select patch_apply(?1, ?2)", ("body", prepend))?.as_deref(),
            Some("top\nbody")
        );
        assert_eq!(number(&db, "select patch_hunks(?1)", (prepend,))?, 1);
        Ok(())
    }

    #[test]
    fn edge_cases_return_null_only_when_invalid() -> rusqlite::Result<()> {
        let db = conn()?;
        // An empty patch is the identity.
        assert_eq!(
            opt_text(&db, "select patch_apply('abc', '')", ())?.as_deref(),
            Some("abc")
        );
        // Garbage is not a patch.
        assert_eq!(
            opt_text(&db, "select patch_apply('abc', 'nonsense')", ())?,
            None
        );
        // A hunk body that disagrees with its header is invalid.
        let broken = "@@ -1 +1 @@\n-x\n";
        assert_eq!(
            opt_text(&db, "select patch_apply('x', ?1)", (broken,))?,
            None
        );
        assert_eq!(number(&db, "select patch_is_valid(?1)", (broken,))?, 0);
        // Identical inputs produce no diff at all.
        assert_eq!(text(&db, "select diff_unified('same', 'same', 3)", ())?, "");
        // Files without a trailing newline round-trip.
        let patch = text(
            &db,
            "select diff_unified('x', 'x' || char(10) || 'y', 3)",
            (),
        )?;
        assert_eq!(
            opt_text(&db, "select patch_apply('x', ?1)", (&patch,))?.as_deref(),
            Some("x\ny")
        );
        // CRLF patches are accepted.
        let crlf = "--- a\r\n+++ b\r\n@@ -1 +1 @@\r\n-x\r\n+y\r\n";
        assert_eq!(
            opt_text(&db, "select patch_apply('x', ?1)", (crlf,))?.as_deref(),
            Some("y")
        );
        // Context 0 keeps only the changed lines.
        assert_eq!(
            text(
                &db,
                "select diff_unified('a' || char(10) || 'b', 'a' || char(10) || 'c', 0)",
                ()
            )?,
            "--- a\n+++ b\n@@ -2 +2 @@\n-b\n+c\n"
        );
        Ok(())
    }
}
