//! Extra text helpers: word wrapping, indentation, quoting and small
//! string cleanups useful for report and log style output.
//!
//! Every function is a deterministic scalar function registered without a
//! prefix. Widths and counts accept any numeric SQL value (INTEGER or REAL;
//! fractional values are truncated): negative values and NaN behave like
//! zero, and padding functions cap absurdly large values so they can never
//! panic or allocate without bound.

use crate::util::{flags, num, s};

/// Cap for width arguments that are turned into padding (`indent_text`,
/// `center_text`). Wrapping functions do not need it, since they never
/// allocate in proportion to the requested width.
const MAX_WIDTH: usize = 1_000_000;

/// Cap for the total padding bytes a single call may add. A huge SQL width
/// must not be able to exhaust memory.
const MAX_PADDING: usize = 8 * 1024 * 1024;

/// `true` for the characters treated as indentation.
fn is_indent(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Numeric SQL argument as a count: NaN and negative values become 0.
/// The `as usize` cast saturates, so huge values are harmless.
fn count_arg(n: f64) -> usize {
    if n.is_nan() || n <= 0.0 {
        return 0;
    }
    n as usize
}

/// Like [`count_arg`], but capped at [`MAX_WIDTH`] for padding functions.
fn width_arg(n: f64) -> usize {
    count_arg(n).min(MAX_WIDTH)
}

/// Applies `f` to every line of `text`, preserving `\n` and CRLF endings.
/// `f` receives the line without a trailing `\r` and appends to `out`; the
/// `\r` is re-added afterwards, so no per-line `String` is allocated.
fn map_lines(text: &str, mut f: impl FnMut(&str, &mut String)) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        match line.strip_suffix('\r') {
            Some(body) => {
                f(body, &mut out);
                out.push('\r');
            }
            None => f(line, &mut out),
        }
    }
    out
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("wrap_text", 2, flags(), |ctx| {
        Ok(wrap_text(&s(ctx, 0)?, count_arg(num(ctx, 1)?)))
    })?;
    db.create_scalar_function("wrap_hard", 2, flags(), |ctx| {
        Ok(wrap_hard(&s(ctx, 0)?, count_arg(num(ctx, 1)?)))
    })?;
    db.create_scalar_function("rewrap", 2, flags(), |ctx| {
        Ok(rewrap(&s(ctx, 0)?, count_arg(num(ctx, 1)?)))
    })?;
    db.create_scalar_function("indent_text", 2, flags(), |ctx| {
        Ok(indent_text(&s(ctx, 0)?, width_arg(num(ctx, 1)?)))
    })?;
    db.create_scalar_function("dedent_text", 1, flags(), |ctx| {
        Ok(dedent_text(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("center_text", 3, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let width = width_arg(num(ctx, 1)?);
        let fill = s(ctx, 2)?;
        Ok(center_text(&text, width, &fill))
    })?;
    db.create_scalar_function("quote_text", 1, flags(), |ctx| Ok(quote_text(&s(ctx, 0)?)))?;
    db.create_scalar_function("unquote_text", 1, flags(), |ctx| {
        Ok(unquote_text(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("common_prefix_lines", 2, flags(), |ctx| {
        Ok(common_prefix_lines(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("squish", 1, flags(), |ctx| Ok(squish(&s(ctx, 0)?)))?;
    db.create_scalar_function("ellipsis", 2, flags(), |ctx| {
        Ok(ellipsis(&s(ctx, 0)?, count_arg(num(ctx, 1)?)))
    })?;
    db.create_scalar_function("strip_prefix", 2, flags(), |ctx| {
        Ok(strip_prefix(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("strip_suffix", 2, flags(), |ctx| {
        Ok(strip_suffix(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// Wraps `text` at word boundaries so that no line is wider than `width`
/// characters. Existing newlines (including CRLF) are kept and every
/// original line is wrapped independently. Words longer than `width` are
/// left intact (use [`wrap_hard`] to break them), and a width of zero
/// disables wrapping. Wrapped lines collapse runs of whitespace between
/// words to a single space; lines that already fit are left untouched.
pub fn wrap_text(text: &str, width: usize) -> String {
    if width == 0 {
        return text.to_string();
    }
    map_lines(text, |line, out| wrap_line_into(line, width, out))
}

/// Wraps one line into `out`; lines that already fit are copied unchanged.
/// Leading indentation is kept on the first wrapped line only.
fn wrap_line_into(line: &str, width: usize, out: &mut String) {
    if line.chars().count() <= width {
        out.push_str(line);
        return;
    }
    let indent_len = line.len() - line.trim_start_matches(is_indent).len();
    // Indentation is ASCII whitespace, so this slice is always on a char
    // boundary.
    let indent = &line[..indent_len];
    out.push_str(indent);
    let mut cur_len = indent.chars().count();
    let mut has_word = false;
    for word in line.split_whitespace() {
        let wlen = word.chars().count();
        if has_word && cur_len + 1 + wlen > width {
            out.push('\n');
            cur_len = 0;
            has_word = false;
        }
        if has_word {
            out.push(' ');
            cur_len += 1;
        }
        out.push_str(word);
        cur_len += wlen;
        has_word = true;
    }
}

/// Like [`wrap_text`], but strict: words longer than `width` are broken so
/// that every wrapped line is at most `width` characters wide. The only
/// exception is leading indentation on the first line, which is kept even
/// when it is wider than `width`. Existing newlines (including CRLF) are
/// preserved and a width of zero disables wrapping.
pub fn wrap_hard(text: &str, width: usize) -> String {
    if width == 0 {
        return text.to_string();
    }
    map_lines(text, |line, out| wrap_line_hard_into(line, width, out))
}

fn wrap_line_hard_into(line: &str, width: usize, out: &mut String) {
    if width == 0 || line.chars().count() <= width {
        out.push_str(line);
        return;
    }
    let indent_len = line.len() - line.trim_start_matches(is_indent).len();
    let indent = &line[..indent_len];
    out.push_str(indent);
    let mut cur_len = indent.chars().count();
    let mut started = !indent.is_empty();
    for word in line.split_whitespace() {
        let wlen = word.chars().count();
        if started {
            if cur_len + 1 + wlen <= width {
                out.push(' ');
                out.push_str(word);
                cur_len += 1 + wlen;
                continue;
            }
            // No room for the whole word: fill the rest of this line with a
            // part of it, or break first when not even one character plus
            // the separating space fits.
            if cur_len + 2 <= width {
                out.push(' ');
                cur_len += 1;
            } else {
                out.push('\n');
                cur_len = 0;
                started = false;
            }
        }
        for c in word.chars() {
            if cur_len == width {
                out.push('\n');
                cur_len = 0;
            }
            out.push(c);
            cur_len += 1;
            started = true;
        }
    }
}

/// Re-flows `text` to `width` characters: every run of whitespace (including
/// existing newlines) becomes a single space, then the result is wrapped like
/// [`wrap_text`]. A width of zero only squishes the text.
pub fn rewrap(text: &str, width: usize) -> String {
    wrap_text(&squish(text), width)
}

/// Prefixes every non-empty line with `n` spaces. Empty lines (including
/// the empty line after a trailing newline) stay empty, and line endings are
/// preserved. The total added padding is capped so a huge `n` cannot
/// exhaust memory.
pub fn indent_text(text: &str, n: usize) -> String {
    if n == 0 || text.is_empty() {
        return text.to_string();
    }
    let lines = text
        .split('\n')
        .filter(|line| !line.strip_suffix('\r').unwrap_or(line).is_empty())
        .count();
    if lines == 0 {
        return text.to_string();
    }
    let n = n.min(MAX_PADDING / lines);
    if n == 0 {
        return text.to_string();
    }
    let pad = " ".repeat(n);
    map_lines(text, |line, out| {
        if !line.is_empty() {
            out.push_str(&pad);
        }
        out.push_str(line);
    })
}

/// Removes the longest common leading whitespace (spaces and tabs, matched
/// exactly) from all lines. Blank lines are ignored when measuring, and text
/// without any common indentation is returned unchanged. Because the prefix
/// is matched exactly, mixing tabs and spaces only removes what both have in
/// common instead of eating characters from either line.
pub fn dedent_text(text: &str) -> String {
    let mut prefix: Option<&str> = None;
    for line in text.split('\n') {
        let body = line.strip_suffix('\r').unwrap_or(line);
        if body.trim().is_empty() {
            continue;
        }
        let lead = body.len() - body.trim_start_matches(is_indent).len();
        let ws = &body[..lead];
        prefix = Some(match prefix {
            None => ws,
            Some(prev) => {
                let common = prev
                    .bytes()
                    .zip(ws.bytes())
                    .take_while(|(a, b)| a == b)
                    .count();
                // Both sides are ASCII whitespace, so `common` is a char
                // boundary in `prev`.
                &prev[..common]
            }
        });
        if prefix == Some("") {
            return text.to_string();
        }
    }
    let prefix = match prefix {
        Some(p) if !p.is_empty() => p,
        _ => return text.to_string(),
    };
    map_lines(text, |line, out| match line.strip_prefix(prefix) {
        Some(rest) => out.push_str(rest),
        None => out.push_str(line),
    })
}

/// Centers every line of `text` inside `width` characters, padding with
/// `fill` (spaces when `fill` is empty). Lines at least `width` wide are left
/// unchanged, empty lines stay empty, CRLF line endings are preserved, and
/// the padding is capped like in [`indent_text`]. An odd remainder goes to
/// the right side.
pub fn center_text(text: &str, width: usize, fill: &str) -> String {
    if width == 0 || text.is_empty() {
        return text.to_string();
    }
    let mut fill_chars: Vec<char> = fill.chars().collect();
    if fill_chars.is_empty() {
        fill_chars.push(' ');
    }
    let lines = text.split('\n').count();
    let width = width.min(MAX_PADDING / lines);
    map_lines(text, |line, out| {
        if line.is_empty() {
            return;
        }
        let len = line.chars().count();
        if len >= width {
            out.push_str(line);
            return;
        }
        let total = width - len;
        let left = total / 2;
        let right = total - left;
        out.extend(fill_chars.iter().copied().cycle().take(left));
        out.push_str(line);
        out.extend(fill_chars.iter().copied().cycle().take(right));
    })
}

/// Wraps `s` in double quotes, escaping embedded backslashes and double
/// quotes with a backslash: `he said "hi"` becomes `"he said \"hi\""`, and
/// `a\b` becomes `"a\\b"`, so [`unquote_text`] can restore the input.
pub fn quote_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '\\' || c == '"' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Removes one pair of matching surrounding quotes (`'` or `"`) and resolves
/// backslash escapes such as `\"`, `\'`, `\\`, `\n`, `\t` and `\r`. Unknown
/// escapes keep their escaped character, and a dangling backslash is kept.
pub fn unquote_text(s: &str) -> String {
    let body = strip_one_quote_pair(s);
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Returns `s` without one matching quote pair at both ends, if present.
fn strip_one_quote_pair(s: &str) -> &str {
    let first = match s.chars().next() {
        Some(c) => c,
        None => return s,
    };
    if (first == '"' || first == '\'') && s.len() >= 2 && s.ends_with(first) {
        // Both ends are one-byte ASCII quotes, so this slice stays on
        // character boundaries.
        return &s[1..s.len() - 1];
    }
    s
}

/// Longest common prefix of `a` and `b` measured in whole lines. The result
/// is the shared lines joined with newlines, without a trailing newline
/// unless the shared part itself ends with one.
pub fn common_prefix_lines(a: &str, b: &str) -> String {
    let mut out = String::with_capacity(a.len().min(b.len()));
    let mut first = true;
    for (x, y) in a.split('\n').zip(b.split('\n')) {
        if x != y {
            break;
        }
        if !first {
            out.push('\n');
        }
        out.push_str(x);
        first = false;
    }
    out
}

/// Collapses every run of whitespace to a single space and trims the ends.
pub fn squish(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Shortens `s` to `n` characters plus a trailing `…` when it is longer than
/// `n`; strings of `n` characters or fewer are returned as-is. With `n = 0`
/// the result is empty. Characters, never bytes, are counted.
pub fn ellipsis(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    if n == 0 {
        return String::new();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// Removes `prefix` from the start of `text` when present.
pub fn strip_prefix(text: &str, prefix: &str) -> String {
    text.strip_prefix(prefix).unwrap_or(text).to_string()
}

/// Removes `suffix` from the end of `text` when present.
pub fn strip_suffix(text: &str, suffix: &str) -> String {
    text.strip_suffix(suffix).unwrap_or(text).to_string()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn wrap_text_keeps_newlines_and_word_boundaries() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT wrap_text('the quick brown fox', 10)")?,
            "the quick\nbrown fox"
        );
        // Existing line breaks are kept and each line wraps on its own.
        assert_eq!(
            text(&db, "SELECT wrap_text('a b' || char(10) || 'c d', 3)")?,
            "a b\nc d"
        );
        // Overlong words are not broken and width zero disables wrapping.
        assert_eq!(
            text(&db, "SELECT wrap_text('abcdefgh ij', 4)")?,
            "abcdefgh\nij"
        );
        assert_eq!(text(&db, "SELECT wrap_text('a b c', 0)")?, "a b c");
        Ok(())
    }

    #[test]
    fn indent_and_dedent_respect_common_indentation() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(
                &db,
                "SELECT indent_text('a' || char(10) || char(10) || 'b', 2)"
            )?,
            "  a\n\n  b"
        );
        assert_eq!(
            text(&db, "SELECT dedent_text('    a' || char(10) || '  b')")?,
            "  a\nb"
        );
        // No common indentation means the text is unchanged.
        assert_eq!(
            text(&db, "SELECT dedent_text('a' || char(10) || '  b')")?,
            "a\n  b"
        );
        Ok(())
    }

    #[test]
    fn quoting_round_trips() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT quote_text('say \"hi\"')")?,
            "\"say \\\"hi\\\"\""
        );
        assert_eq!(
            text(&db, "SELECT unquote_text('\"say \\\"hi\\\"\"')")?,
            "say \"hi\""
        );
        assert_eq!(text(&db, "SELECT unquote_text('''abc''')")?, "abc");
        assert_eq!(text(&db, "SELECT unquote_text('plain')")?, "plain");
        Ok(())
    }

    #[test]
    fn common_prefix_lines_compares_whole_lines() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(
                &db,
                "SELECT common_prefix_lines('a' || char(10) || 'b' || char(10) || 'c', \
                 'a' || char(10) || 'b' || char(10) || 'd')"
            )?,
            "a\nb"
        );
        assert_eq!(
            text(
                &db,
                "SELECT common_prefix_lines('x' || char(10) || 'y', 'z')"
            )?,
            ""
        );
        Ok(())
    }

    #[test]
    fn squish_collapses_whitespace() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT squish('  a   b ' || char(9) || 'c  ')")?,
            "a b c"
        );
        assert_eq!(text(&db, "SELECT squish('')")?, "");
        Ok(())
    }

    #[test]
    fn ellipsis_only_truncates_long_strings() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "SELECT ellipsis('abcdef', 3)")?, "abc…");
        assert_eq!(text(&db, "SELECT ellipsis('abc', 3)")?, "abc");
        assert_eq!(text(&db, "SELECT ellipsis('abc', 10)")?, "abc");
        // Truncation counts characters, never UTF-8 bytes.
        assert_eq!(text(&db, "SELECT ellipsis('日本語テスト', 2)")?, "日本…");
        Ok(())
    }

    #[test]
    fn numeric_widths_accept_real_and_are_clamped() -> rusqlite::Result<()> {
        let db = db()?;
        // REAL widths are accepted; fractions are truncated.
        assert_eq!(text(&db, "SELECT wrap_text('one two', 3.9)")?, "one\ntwo");
        // Negative widths behave like zero (no wrapping, no panic).
        assert_eq!(text(&db, "SELECT wrap_text('a b', -2.5)")?, "a b");
        assert_eq!(text(&db, "SELECT ellipsis('abcdef', -1)")?, "");
        // Huge widths cannot allocate without bound.
        let out = text(&db, "SELECT indent_text('a', 1e18)")?;
        assert!(out.len() <= 8 * 1024 * 1024);
        assert!(out.ends_with('a'));
        assert_eq!(text(&db, "SELECT wrap_text('a b', 1e18)")?, "a b");
        Ok(())
    }

    #[test]
    fn quote_escapes_backslashes_for_round_trips() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT quote_text('a\\b \"c\"')")?,
            "\"a\\\\b \\\"c\\\"\""
        );
        assert_eq!(
            text(&db, "SELECT unquote_text(quote_text('a\\b \"c\"'))")?,
            "a\\b \"c\""
        );
        Ok(())
    }

    #[test]
    fn dedent_mixes_tabs_spaces_and_crlf() -> rusqlite::Result<()> {
        let db = db()?;
        // A tab and spaces share no exact prefix, so nothing is removed.
        assert_eq!(
            text(
                &db,
                "SELECT dedent_text('    a' || char(10) || char(9) || 'b')"
            )?,
            "    a\n\tb"
        );
        // CRLF endings survive.
        assert_eq!(
            text(&db, "SELECT dedent_text('  a' || char(13, 10) || '  b')")?,
            "a\r\nb"
        );
        Ok(())
    }

    #[test]
    fn wrap_text_preserves_crlf() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(
                &db,
                "SELECT wrap_text('one two' || char(13, 10) || 'three four', 3)"
            )?,
            "one\ntwo\r\nthree\nfour"
        );
        Ok(())
    }

    #[test]
    fn indent_text_preserves_crlf() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT indent_text('a' || char(13, 10) || 'b', 1)")?,
            " a\r\n b"
        );
        Ok(())
    }

    #[test]
    fn wrap_hard_breaks_long_words() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "SELECT wrap_hard('abcdefgh ij', 4)")?,
            "abcd\nefgh\nij"
        );
        assert_eq!(text(&db, "SELECT wrap_hard('abcd ef', 4)")?, "abcd\nef");
        Ok(())
    }

    #[test]
    fn rewrap_reflows_existing_lines() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(
                &db,
                "SELECT rewrap('  one   two' || char(10) || 'three ', 7)"
            )?,
            "one two\nthree"
        );
        Ok(())
    }

    #[test]
    fn center_text_pads_both_sides() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "SELECT center_text('ab', 6, '-')")?, "--ab--");
        assert_eq!(text(&db, "SELECT center_text('ab', 5, '-')")?, "-ab--");
        assert_eq!(text(&db, "SELECT center_text('abcdef', 3, '-')")?, "abcdef");
        // An empty fill means spaces.
        assert_eq!(text(&db, "SELECT center_text('a', 3, '')")?, " a ");
        // Empty lines stay empty.
        assert_eq!(
            text(
                &db,
                "SELECT center_text('a' || char(10) || char(10) || 'b', 3, '-')"
            )?,
            "-a-\n\n-b-"
        );
        Ok(())
    }

    #[test]
    fn strip_prefix_and_suffix_only_when_present() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "SELECT strip_prefix('foobar', 'foo')")?, "bar");
        assert_eq!(text(&db, "SELECT strip_prefix('foobar', 'bar')")?, "foobar");
        assert_eq!(text(&db, "SELECT strip_suffix('foobar', 'bar')")?, "foo");
        assert_eq!(text(&db, "SELECT strip_suffix('foobar', 'foo')")?, "foobar");
        Ok(())
    }

    #[test]
    fn common_prefix_lines_keeps_trailing_newline() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(
                &db,
                "SELECT common_prefix_lines('a' || char(10) || 'b' || char(10), \
                 'a' || char(10) || 'b' || char(10))"
            )?,
            "a\nb\n"
        );
        assert_eq!(
            text(
                &db,
                "SELECT common_prefix_lines('a' || char(10) || 'b', \
                 'a' || char(10) || 'b' || char(10))"
            )?,
            "a\nb"
        );
        Ok(())
    }

    #[test]
    fn ellipsis_with_zero_length_is_empty() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "SELECT ellipsis('abcdef', 0)")?, "");
        assert_eq!(text(&db, "SELECT ellipsis('', 0)")?, "");
        Ok(())
    }
}
