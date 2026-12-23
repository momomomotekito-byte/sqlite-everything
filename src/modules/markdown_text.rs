//! Markdown helpers implemented without an external Markdown parser:
//! conversion to plain text, heading and link extraction, fenced code block
//! counting, word counting, heading line detection, HTML comment stripping,
//! table/task/front-matter extraction and GitHub-style anchors.

use crate::util::{flags, s};
use rusqlite::{Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("md_to_text", 1, flags(), |ctx| Ok(to_text(&s(ctx, 0)?)))?;
    db.create_scalar_function("md_headings", 1, flags(), |ctx| Ok(headings(&s(ctx, 0)?)))?;
    db.create_scalar_function("md_links", 1, flags(), |ctx| Ok(links(&s(ctx, 0)?)))?;
    db.create_scalar_function("md_code_blocks", 1, flags(), |ctx| {
        Ok(count_code_blocks(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("md_word_count", 1, flags(), |ctx| {
        Ok(word_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("md_is_heading", 1, flags(), |ctx| {
        Ok(is_heading(&s(ctx, 0)?) as i64)
    })?;
    db.create_scalar_function("md_strip_comments", 1, flags(), |ctx| {
        Ok(strip_comments(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("md_tables", 1, flags(), |ctx| Ok(tables(&s(ctx, 0)?)))?;
    db.create_scalar_function("md_tasks", 1, flags(), |ctx| Ok(tasks(&s(ctx, 0)?)))?;
    db.create_scalar_function("md_frontmatter", 1, flags(), |ctx| {
        Ok(frontmatter(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("md_headings_count", 1, flags(), |ctx| {
        Ok(headings_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("md_anchor", 1, flags(), |ctx| Ok(anchor(&s(ctx, 0)?)))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// HTML comments
// ---------------------------------------------------------------------------

/// Remove every `<!-- ... -->` comment. An unterminated comment drops the
/// remainder of the input.
pub fn strip_comments(md: &str) -> String {
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    loop {
        match rest.find("<!--") {
            Some(start) => {
                out.push_str(&rest[..start]);
                match rest[start + 4..].find("-->") {
                    Some(end) => rest = &rest[start + 4 + end + 3..],
                    None => return out,
                }
            }
            None => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Fenced code blocks
// ---------------------------------------------------------------------------

/// A fenced-code delimiter: at most three leading spaces, then a run of at
/// least three backticks or tildes. Returns the fence character, the run
/// length and the text that follows the run (an info string when opening,
/// only whitespace when closing).
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let bytes = line.as_bytes();
    let mut indent = 0usize;
    while indent < bytes.len() && bytes[indent] == b' ' {
        indent += 1;
    }
    if indent > 3 {
        return None;
    }
    let c = *bytes.get(indent)?;
    if c != b'`' && c != b'~' {
        return None;
    }
    let mut n = 1usize;
    while bytes.get(indent + n) == Some(&c) {
        n += 1;
    }
    if n < 3 {
        return None;
    }
    Some((c as char, n, &line[indent + n..]))
}

/// Run `f` on every line that is not inside a fenced code block. Fence lines
/// themselves are skipped as well.
fn for_each_line_outside_code<'a>(md: &'a str, mut f: impl FnMut(&'a str)) {
    let mut open: Option<(char, usize)> = None;
    for line in md.lines() {
        let parsed = fence(line);
        let mut is_fence_line = false;
        match open {
            None => {
                if let Some((c, n, _)) = parsed {
                    open = Some((c, n));
                    is_fence_line = true;
                }
            }
            Some((oc, on)) => {
                if let Some((c, n, rest)) = parsed {
                    if c == oc && n >= on && rest.trim().is_empty() {
                        open = None;
                        is_fence_line = true;
                    }
                }
            }
        }
        if !is_fence_line && open.is_none() {
            f(line);
        }
    }
}

fn lines_outside_code(md: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for_each_line_outside_code(md, |line| out.push(line));
    out
}

// ---------------------------------------------------------------------------
// Headings
// ---------------------------------------------------------------------------

/// True for an ATX heading line (`#` .. `######` followed by a space or end
/// of line). `#hashtag` and seven or more hashes are not headings.
pub fn is_heading(line: &str) -> bool {
    heading_parts(line).is_some()
}

/// Split an ATX heading into its level and trimmed title. A closing hash
/// sequence (`## Title ##`) is removed from the title.
fn heading_parts(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    let level = t.chars().take_while(|&c| c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &t[level..];
    if !(rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')) {
        return None;
    }
    let mut title = rest.trim();
    let without_closing = title.trim_end_matches('#');
    if without_closing.len() != title.len()
        && (without_closing.is_empty()
            || without_closing.ends_with(' ')
            || without_closing.ends_with('\t'))
    {
        title = without_closing.trim_end();
    }
    Some((level, title))
}

/// All headings as `h1:Title|h2:Sub` in document order. Headings inside
/// fenced code blocks are ignored.
pub fn headings(md: &str) -> String {
    let mut parts = Vec::new();
    for_each_line_outside_code(md, |line| {
        if let Some((level, title)) = heading_parts(line) {
            parts.push(format!("h{}:{}", level, title));
        }
    });
    parts.join("|")
}

/// Number of ATX headings outside fenced code blocks.
pub fn headings_count(md: &str) -> i64 {
    let mut n = 0i64;
    for_each_line_outside_code(md, |line| {
        if heading_parts(line).is_some() {
            n += 1;
        }
    });
    n
}

// ---------------------------------------------------------------------------
// Links and images
// ---------------------------------------------------------------------------

struct Inline<'a> {
    start: usize,
    end: usize,
    text: &'a str,
    url: &'a str,
    is_image: bool,
}

/// True when the byte at `pos` is preceded by an odd number of backslashes.
fn escaped_at(md: &str, pos: usize) -> bool {
    let bytes = md.as_bytes();
    let mut n = 0usize;
    let mut i = pos;
    while i > 0 && bytes[i - 1] == b'\\' {
        n += 1;
        i -= 1;
    }
    n % 2 == 1
}

/// Find the next unescaped `close` starting at byte offset `from`, honoring
/// nested `open`/`close` pairs.
fn find_closing(s: &str, from: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    let mut escaped = false;
    for (idx, ch) in s[from..].char_indices() {
        let pos = from + idx;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            if depth == 0 {
                return Some(pos);
            }
            depth -= 1;
        }
    }
    None
}

/// Reduce `(url "title")` or `(<url with spaces>)` to the bare URL.
fn split_url(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('<') {
        if let Some(end) = rest.find('>') {
            return &rest[..end];
        }
    }
    t.split_whitespace().next().unwrap_or("")
}

/// Scan inline links and images, returning them in document order. Escaped
/// `\[` / `\!` are not treated as openers.
fn scan_inline<'a>(md: &'a str) -> Vec<Inline<'a>> {
    let mut out = Vec::new();
    let bytes = md.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if (bytes[i] == b'!' || bytes[i] == b'[') && !escaped_at(md, i) {
            let is_image = bytes[i] == b'!';
            let bracket = if is_image { i + 1 } else { i };
            if bracket < bytes.len() && bytes[bracket] == b'[' {
                if let Some(close) = find_closing(md, bracket + 1, '[', ']') {
                    if md[close + 1..].starts_with('(') {
                        if let Some(end) = find_closing(md, close + 2, '(', ')') {
                            out.push(Inline {
                                start: i,
                                end: end + 1,
                                text: &md[bracket + 1..close],
                                url: split_url(&md[close + 2..end]),
                                is_image,
                            });
                            i = end + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// All regular links (images excluded) as `text:url|text2:url2`.
pub fn links(md: &str) -> String {
    scan_inline(md)
        .into_iter()
        .filter(|l| !l.is_image)
        .map(|l| format!("{}:{}", l.text, l.url))
        .collect::<Vec<_>>()
        .join("|")
}

/// Replace links and images with their text/alt text. Returns `None` when the
/// line contains no link, so the caller can keep the original buffer.
fn replace_links(line: &str) -> Option<String> {
    if !line.contains('[') {
        return None;
    }
    let found = scan_inline(line);
    if found.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(line.len());
    let mut pos = 0usize;
    for l in found {
        out.push_str(&line[pos..l.start]);
        out.push_str(l.text);
        pos = l.end;
    }
    out.push_str(&line[pos..]);
    Some(out)
}

// ---------------------------------------------------------------------------
// Code blocks and words
// ---------------------------------------------------------------------------

/// Number of complete fenced code blocks. A closing fence must use the same
/// character as the opener and be at least as long; an unterminated block is
/// not counted.
pub fn count_code_blocks(md: &str) -> i64 {
    let mut blocks = 0i64;
    let mut open: Option<(char, usize)> = None;
    for line in md.lines() {
        let parsed = fence(line);
        match open {
            None => {
                if let Some((c, n, _)) = parsed {
                    open = Some((c, n));
                }
            }
            Some((oc, on)) => {
                if let Some((c, n, rest)) = parsed {
                    if c == oc && n >= on && rest.trim().is_empty() {
                        open = None;
                        blocks += 1;
                    }
                }
            }
        }
    }
    blocks
}

/// Count words: runs of alphanumeric characters, punctuation excluded.
pub fn word_count(md: &str) -> i64 {
    // Every split segment is made of alphanumerics only, so "non-empty" and
    // "contains an alphanumeric" are the same test - and cheaper.
    md.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .count() as i64
}

// ---------------------------------------------------------------------------
// Inline helpers
// ---------------------------------------------------------------------------

/// Placeholder characters used to protect inline code spans while emphasis
/// markers are stripped.
const CODE_OPEN: char = '\u{2}';
const CODE_CLOSE: char = '\u{3}';

fn is_punctuation(c: char) -> bool {
    c.is_ascii_punctuation() || (!c.is_alphanumeric() && !c.is_whitespace())
}

/// CommonMark-style left/right flanking rules for an emphasis run.
fn delimiter_flags(prev: char, next: char, marker: char) -> (bool, bool) {
    let prev_ws = prev.is_whitespace();
    let next_ws = next.is_whitespace();
    let prev_punct = is_punctuation(prev);
    let next_punct = is_punctuation(next);
    let left = !next_ws && (!next_punct || prev_ws || prev_punct);
    let right = !prev_ws && (!prev_punct || next_ws || next_punct);
    if marker == '_' {
        (
            left && (!right || prev_punct),
            right && (!left || next_punct),
        )
    } else {
        (left, right)
    }
}

/// True when the character at byte offset `pos` is escaped by a backslash.
fn is_escaped(line: &str, pos: usize) -> bool {
    escaped_at(line, pos)
}

/// Remove paired emphasis delimiters of one kind (`*` or `_`) while keeping
/// the enclosed text. Runs are matched like CommonMark delimiters, so nested
/// emphasis (`***bold italic***`, `**bold *italic***`) is handled and
/// intraword underscores (`snake_case`) are left alone.
fn strip_delimiter(line: String, marker: char) -> String {
    struct Run {
        start: usize,
        len: usize,
        can_open: bool,
        can_close: bool,
        open_used: usize,
        close_used: usize,
    }
    impl Run {
        fn remaining(&self) -> usize {
            self.len - self.open_used - self.close_used
        }
    }

    // A marker needs at least one opener and one closer: with fewer than two
    // occurrences nothing can ever be paired, so skip the whole machinery.
    if line.matches(marker).take(2).count() < 2 {
        return line;
    }

    // The marker is ASCII, so runs can be located on bytes while the
    // neighbouring characters only need decoding at run boundaries.
    let marker_byte = marker as u8;
    let bytes = line.as_bytes();
    let mut runs: Vec<Run> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != marker_byte {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == marker_byte {
            i += 1;
        }
        let len = i - start;
        let prev = line[..start].chars().next_back().unwrap_or(' ');
        let next = line[start + len..].chars().next().unwrap_or(' ');
        let (mut can_open, mut can_close) = delimiter_flags(prev, next, marker);
        if is_escaped(&line, start) {
            can_open = false;
            can_close = false;
        }
        runs.push(Run {
            start,
            len,
            can_open,
            can_close,
            open_used: 0,
            close_used: 0,
        });
    }

    let mut stack: Vec<usize> = Vec::new();
    for r in 0..runs.len() {
        if runs[r].can_close {
            loop {
                if runs[r].remaining() == 0 {
                    break;
                }
                let o = match stack.last() {
                    Some(&x) => x,
                    None => break,
                };
                if runs[o].remaining() == 0 {
                    stack.pop();
                    continue;
                }
                let m = runs[o].remaining().min(runs[r].remaining());
                runs[o].open_used += m;
                runs[r].close_used += m;
                if runs[o].remaining() == 0 {
                    stack.pop();
                }
            }
        }
        if runs[r].can_open && runs[r].remaining() > 0 {
            stack.push(r);
        }
    }

    // A run loses its first `close_used` and its last `open_used` markers, so
    // the kept middle can be copied as slices instead of filtering per char.
    let mut out = String::with_capacity(line.len());
    let mut pos = 0usize;
    for run in &runs {
        let kept_start = run.start + run.close_used;
        let kept_end = run.start + run.len - run.open_used;
        out.push_str(&line[pos..run.start]);
        out.push_str(&line[kept_start..kept_end]);
        pos = run.start + run.len;
    }
    out.push_str(&line[pos..]);
    out
}

/// Remove paired emphasis markers, keeping the enclosed text.
fn remove_paired(line: String, marker: &str) -> String {
    match marker.chars().next() {
        Some(c) => strip_delimiter(line, c),
        None => line,
    }
}

/// Remove `_`/`__` emphasis without touching intraword underscores such as
/// `snake_case_names`.
fn strip_underscore_emphasis(line: String) -> String {
    strip_delimiter(line, '_')
}

/// Remove backslash escapes before ASCII punctuation (`\*` -> `*`).
fn unescape_markdown(line: &str) -> String {
    if !line.contains('\\') {
        return line.to_string();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'\\' {
            i += 1;
        }
        out.push_str(&line[start..i]);
    }
    out
}

/// CommonMark code-span normalization: a single leading and trailing space is
/// dropped when both are present and the content is not all spaces.
fn normalize_code_span(content: &str) -> String {
    if content.len() >= 2
        && content.starts_with(' ')
        && content.ends_with(' ')
        && !content.trim().is_empty()
    {
        content[1..content.len() - 1].to_string()
    } else {
        content.to_string()
    }
}

/// Replace inline code spans with placeholders and return their contents, so
/// emphasis markers inside code are left untouched.
fn protect_code_spans(line: &str) -> (String, Vec<String>) {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut spans: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            // Copy everything up to the next backtick in one slice.
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'`' {
                i += 1;
            }
            out.push_str(&line[start..i]);
            continue;
        }
        if escaped_at(line, i) {
            out.push('`');
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i] == b'`' {
            i += 1;
        }
        let n = i - start;
        let mut j = i;
        let mut close = None;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let s = j;
                while j < bytes.len() && bytes[j] == b'`' {
                    j += 1;
                }
                if j - s == n {
                    close = Some((s, j));
                    break;
                }
            } else {
                j += 1;
            }
        }
        match close {
            Some((s, e)) => {
                out.push(CODE_OPEN);
                out.push(CODE_CLOSE);
                spans.push(normalize_code_span(&line[i..s]));
                i = e;
            }
            None => {
                // No matching run: the backticks are literal.
                out.push_str(&line[start..i]);
            }
        }
    }
    (out, spans)
}

/// Put code-span contents back in place of their placeholders.
fn restore_code_spans(line: &str, spans: &[String]) -> String {
    if spans.is_empty() {
        return line.to_string();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut next = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == CODE_OPEN as u8 && next < spans.len() {
            out.push_str(&spans[next]);
            next += 1;
            i += 1;
            if i < bytes.len() && bytes[i] == CODE_CLOSE as u8 {
                i += 1;
            }
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != CODE_OPEN as u8 {
            i += 1;
        }
        out.push_str(&line[start..i]);
    }
    out
}

/// Inline formatting to plain text: links/images to their text, code spans
/// unwrapped, emphasis markers removed, escapes resolved.
fn inline_plain(line: &str) -> String {
    // Fast path: no inline Markdown character at all -> the line is already
    // plain text.
    if !line
        .bytes()
        .any(|b| matches!(b, b'\\' | b'`' | b'*' | b'_' | b'[' | b'!'))
    {
        return line.to_string();
    }
    let (protected, spans) = protect_code_spans(line);
    let linked = match replace_links(&protected) {
        Some(v) => v,
        None => protected,
    };
    let strong = remove_paired(linked, "*");
    let underscored = strip_underscore_emphasis(strong);
    let unescaped = if underscored.contains('\\') {
        unescape_markdown(&underscored)
    } else {
        underscored
    };
    if spans.is_empty() {
        return unescaped;
    }
    restore_code_spans(&unescaped, &spans)
}

// ---------------------------------------------------------------------------
// Markdown to plain text
// ---------------------------------------------------------------------------

fn is_horizontal_rule(line: &str) -> bool {
    let mut marker: Option<char> = None;
    let mut count = 0usize;
    for c in line.chars().filter(|c| !c.is_whitespace()) {
        match marker {
            None => {
                if c != '-' && c != '*' && c != '_' {
                    return false;
                }
                marker = Some(c);
                count = 1;
            }
            Some(m) => {
                if c != m {
                    return false;
                }
                count += 1;
            }
        }
    }
    count >= 3
}

/// Strip a leading bullet (`- `, `* `, `+ `) or ordered list marker (`1. `).
fn strip_list_marker(line: &str) -> Option<&str> {
    let first = line.chars().next()?;
    match first {
        '-' | '*' | '+' => {
            let rest = &line[1..];
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                Some(rest.trim_start())
            } else {
                None
            }
        }
        c if c.is_ascii_digit() => {
            let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
            let rest = &line[digits..];
            let after = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))?;
            if after.is_empty() || after.starts_with(' ') || after.starts_with('\t') {
                Some(after.trim_start())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Convert Markdown to plain text: heading, emphasis, link, image, code and
/// list markers are removed while the content is kept. Fenced code blocks
/// keep their body verbatim. A leading UTF-8 BOM is ignored.
pub fn to_text(md: &str) -> String {
    // Drop a leading BOM so fences/headings on the first line are recognized.
    let md = md.strip_prefix('\u{feff}').unwrap_or(md);
    // Only pay for comment stripping when a comment can exist at all.
    let stripped;
    let source: &str = if md.contains("<!--") {
        stripped = strip_comments(md);
        &stripped
    } else {
        md
    };

    let mut out = String::with_capacity(source.len());
    // Mirrors the old "skip blank lines that follow a blank line" filter.
    let mut last_blank = true;
    let mut open_fence: Option<(char, usize)> = None;
    for line in source.lines() {
        if let Some((oc, on)) = open_fence {
            match fence(line) {
                Some((c, n, rest)) if c == oc && n >= on && rest.trim().is_empty() => {
                    open_fence = None;
                }
                _ => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(line);
                    last_blank = line.trim().is_empty();
                }
            }
            continue;
        }
        if let Some((c, n, _)) = fence(line) {
            open_fence = Some((c, n));
            continue;
        }
        let mut content = line.trim();
        while let Some(rest) = content.strip_prefix('>') {
            content = rest.trim_start();
        }
        let plain = if content.is_empty() || is_horizontal_rule(content) {
            String::new()
        } else if let Some((_, title)) = heading_parts(content) {
            inline_plain(title)
        } else {
            inline_plain(strip_list_marker(content).unwrap_or(content))
        };
        if plain.trim().is_empty() && last_blank {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&plain);
        last_blank = plain.trim().is_empty();
    }
    // Equivalent to the previous join + trim, without building a Vec of lines.
    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_string()
    }
}

// ---------------------------------------------------------------------------
// Tables, tasks, front matter and anchors
// ---------------------------------------------------------------------------

/// Split a pipe-table row into trimmed cells. `\|` yields a literal pipe.
fn split_table_row(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for c in t.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    if escaped {
        cur.push('\\');
    }
    cells.push(cur.trim().to_string());
    cells
}

/// True when every cell is a Markdown table separator (`---`, `:--`, `--:`,
/// `:-:`).
fn is_table_separator(cells: &[String]) -> bool {
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let c = cell.trim();
            let c = c.strip_prefix(':').unwrap_or(c);
            let c = c.strip_suffix(':').unwrap_or(c);
            !c.is_empty() && c.chars().all(|x| x == '-')
        })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Pipe tables as JSON-ish objects, one line per data row, e.g.
/// `{"name":"Alice","age":"30"}`.
pub fn tables(md: &str) -> String {
    let lines = lines_outside_code(md);
    let mut rows: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i + 1 < lines.len() {
        if lines[i].contains('|') {
            let header = split_table_row(lines[i]);
            let separator = split_table_row(lines[i + 1]);
            if !header.is_empty()
                && header.len() == separator.len()
                && is_table_separator(&separator)
            {
                i += 2;
                while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                    let row = split_table_row(lines[i]);
                    let mut obj = String::from("{");
                    for (k, name) in header.iter().enumerate() {
                        if k > 0 {
                            obj.push(',');
                        }
                        let value = row.get(k).map(String::as_str).unwrap_or("");
                        obj.push('"');
                        obj.push_str(&json_escape(name));
                        obj.push_str("\":\"");
                        obj.push_str(&json_escape(value));
                        obj.push('"');
                    }
                    obj.push('}');
                    rows.push(obj);
                    i += 1;
                }
                continue;
            }
        }
        i += 1;
    }
    rows.join("\n")
}

/// Task list items as `- [x] done|- [ ] todo`.
pub fn tasks(md: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in lines_outside_code(md) {
        let mut rest = line.trim_start();
        while let Some(r) = rest.strip_prefix('>') {
            rest = r.trim_start();
        }
        let first = match rest.chars().next() {
            Some(c) => c,
            None => continue,
        };
        if first != '-' && first != '*' && first != '+' {
            continue;
        }
        let after = &rest[1..];
        let body = match after.strip_prefix(' ').or_else(|| after.strip_prefix('\t')) {
            Some(b) => b.trim_start(),
            None => continue,
        };
        let mut chars = body.chars();
        if chars.next() != Some('[') {
            continue;
        }
        let checked = match chars.next() {
            Some(' ') => false,
            Some('x') | Some('X') => true,
            _ => continue,
        };
        if chars.next() != Some(']') {
            continue;
        }
        let text = chars.as_str().trim();
        let mark = if checked { 'x' } else { ' ' };
        if text.is_empty() {
            out.push(format!("- [{}]", mark));
        } else {
            out.push(format!("- [{}] {}", mark, text));
        }
    }
    out.join("|")
}

/// Contents of a leading YAML front-matter block (`---` ... `---`), without
/// the fences. Returns an empty string when there is no terminated block.
pub fn frontmatter(md: &str) -> String {
    let md = md.strip_prefix('\u{feff}').unwrap_or(md);
    let mut lines = md.lines();
    let first = match lines.next() {
        Some(l) => l.trim_end(),
        None => return String::new(),
    };
    if first != "---" {
        return String::new();
    }
    let mut body: Vec<&str> = Vec::new();
    for line in lines {
        let t = line.trim_end();
        if t == "---" || t == "..." {
            return body.join("\n");
        }
        body.push(line);
    }
    String::new()
}

/// GitHub-style heading anchor: lowercased, punctuation dropped, whitespace
/// turned into hyphens, letters/digits/`_`/`-` kept.
pub fn anchor(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    // char::to_lowercase concatenated is exactly str::to_lowercase, without
    // the intermediate String allocation.
    for c in title.trim().chars().flat_map(|c| c.to_lowercase()) {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
        } else if c.is_whitespace() {
            out.push('-');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn call_str(sql: &str, input: &str) -> rusqlite::Result<String> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.query_row(sql, [input], |r| r.get(0))
    }

    fn call_i64(sql: &str, input: &str) -> rusqlite::Result<i64> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.query_row(sql, [input], |r| r.get(0))
    }

    #[test]
    fn md_to_text_converts_markdown() -> rusqlite::Result<()> {
        let input = "# Title\n\n**bold** and _italic_ [link](https://example.com) ![img](pic.png)\n\n- item one\n- item two";
        let v = call_str("SELECT md_to_text(?1)", input)?;
        assert_eq!(v, "Title\n\nbold and italic link img\n\nitem one\nitem two");
        Ok(())
    }

    #[test]
    fn md_to_text_keeps_code_block_bodies() -> rusqlite::Result<()> {
        let v = call_str(
            "SELECT md_to_text(?1)",
            "# Code\n\n```rust\nlet x = **1**;\n```\n",
        )?;
        assert_eq!(v, "Code\n\nlet x = **1**;");
        // CRLF line endings inside a fence keep the body verbatim.
        let v = call_str(
            "SELECT md_to_text(?1)",
            "# T\r\n```\r\ncode **x**\r\n```\r\n",
        )?;
        assert_eq!(v, "T\ncode **x**");
        Ok(())
    }

    #[test]
    fn md_to_text_handles_nested_emphasis_and_code_spans() -> rusqlite::Result<()> {
        let v = call_str(
            "SELECT md_to_text(?1)",
            "***bold italic*** and `a * b` and \\*literal\\*",
        )?;
        assert_eq!(v, "bold italic and a * b and *literal*");
        // Mixed fence characters inside a block are content, not delimiters.
        let v = call_str("SELECT md_to_text(?1)", "```\n~~~\n```")?;
        assert_eq!(v, "~~~");
        // Link syntax inside inline code is left alone.
        let v = call_str("SELECT md_to_text(?1)", "`[x](y)` and [z](w)")?;
        assert_eq!(v, "[x](y) and z");
        // Nested emphasis resolves from the inside out.
        let v = call_str("SELECT md_to_text(?1)", "**bold *italic* bold**")?;
        assert_eq!(v, "bold italic bold");
        let v = call_str("SELECT md_to_text(?1)", "__strong _em_ strong__")?;
        assert_eq!(v, "strong em strong");
        // Multi-backtick code spans keep their inner backticks.
        let v = call_str("SELECT md_to_text(?1)", "``a ` b``")?;
        assert_eq!(v, "a ` b");
        // Unterminated constructs are left alone.
        let v = call_str("SELECT md_to_text(?1)", "```\nunclosed **x**")?;
        assert_eq!(v, "unclosed **x**");
        let v = call_str("SELECT md_to_text(?1)", "`a * b")?;
        assert_eq!(v, "`a * b");
        Ok(())
    }

    #[test]
    fn md_to_text_handles_multibyte_text() -> rusqlite::Result<()> {
        let v = call_str(
            "SELECT md_to_text(?1)",
            "# 日本語の見出し **強調**\n\n[リンク](https://例.jp) と `コード*記号*`",
        )?;
        assert_eq!(v, "日本語の見出し 強調\n\nリンク と コード*記号*");
        Ok(())
    }

    #[test]
    fn md_to_text_handles_empty_and_crlf() -> rusqlite::Result<()> {
        assert_eq!(call_str("SELECT md_to_text(?1)", "")?, "");
        let v = call_str("SELECT md_to_text(?1)", "# Title\r\n\r\n- a\r\n- b\r\n")?;
        assert_eq!(v, "Title\n\na\nb");
        // A leading UTF-8 BOM does not hide the heading/fence on line 1.
        let v = call_str(
            "SELECT md_to_text(?1)",
            "\u{feff}# Title\r\n\r\n- a\r\n- b\r\n",
        )?;
        assert_eq!(v, "Title\n\na\nb");
        let v = call_str(
            "SELECT md_to_text(?1)",
            "\u{feff}```\n# not heading\n```\n# heading",
        )?;
        assert_eq!(v, "# not heading\nheading");
        Ok(())
    }

    #[test]
    fn md_to_text_scales_to_large_input() -> rusqlite::Result<()> {
        let big = "a *b* ".repeat(1000);
        let want = "a b ".repeat(1000);
        let v = call_str("SELECT md_to_text(?1)", &big)?;
        assert_eq!(v, want.trim_end());
        Ok(())
    }

    #[test]
    fn md_headings_lists_levels() -> rusqlite::Result<()> {
        let input = "# Main Title\nsome text\n## Sub Section\n### Deep ##\n#NoSpace";
        let v = call_str("SELECT md_headings(?1)", input)?;
        assert_eq!(v, "h1:Main Title|h2:Sub Section|h3:Deep");
        Ok(())
    }

    #[test]
    fn md_headings_handles_closing_hashes_and_code() -> rusqlite::Result<()> {
        let input = "## Title ##\r\n```\n# not a heading\n```\n###\r\n#NoSpace";
        let v = call_str("SELECT md_headings(?1)", input)?;
        assert_eq!(v, "h2:Title|h3:");
        Ok(())
    }

    #[test]
    fn md_links_extracts_text_and_url() -> rusqlite::Result<()> {
        let input = "See [Rust](https://rust-lang.org) and [SQLite](https://sqlite.org/page).";
        let v = call_str("SELECT md_links(?1)", input)?;
        assert_eq!(
            v,
            "Rust:https://rust-lang.org|SQLite:https://sqlite.org/page"
        );
        // Images are not links.
        let v = call_str("SELECT md_links(?1)", "![alt](img.png) and [x](y)")?;
        assert_eq!(v, "x:y");
        Ok(())
    }

    #[test]
    fn md_links_skips_images_titles_and_escapes() -> rusqlite::Result<()> {
        let input = "[a](https://x \"title\") ![b](i.png) [c](<u v>) \\[d](e)";
        let v = call_str("SELECT md_links(?1)", input)?;
        assert_eq!(v, "a:https://x|c:u v");
        Ok(())
    }

    #[test]
    fn md_code_blocks_counts_pairs() -> rusqlite::Result<()> {
        let v = call_i64(
            "SELECT md_code_blocks(?1)",
            "```\ncode\n```\n```\nmore\n```",
        )?;
        assert_eq!(v, 2);
        // An unclosed fence is not a complete block.
        let v = call_i64("SELECT md_code_blocks(?1)", "```\nunclosed")?;
        assert_eq!(v, 0);
        Ok(())
    }

    #[test]
    fn md_code_blocks_matches_fence_kind_and_length() -> rusqlite::Result<()> {
        // A ~~~ line inside a ``` block does not close it.
        assert_eq!(call_i64("SELECT md_code_blocks(?1)", "```\n~~~\n```")?, 1);
        assert_eq!(call_i64("SELECT md_code_blocks(?1)", "~~~\n```\n~~~")?, 1);
        // A longer closing fence is allowed.
        assert_eq!(call_i64("SELECT md_code_blocks(?1)", "```\n````")?, 1);
        assert_eq!(call_i64("SELECT md_code_blocks(?1)", "")?, 0);
        Ok(())
    }

    #[test]
    fn md_word_count_ignores_punctuation() -> rusqlite::Result<()> {
        let v = call_i64(
            "SELECT md_word_count(?1)",
            "Hello, **world**! This is -- markdown.",
        )?;
        assert_eq!(v, 5);
        let v = call_i64("SELECT md_word_count(?1)", "日本語 テスト")?;
        assert_eq!(v, 2);
        Ok(())
    }

    #[test]
    fn md_is_heading_detects_atx_headings() -> rusqlite::Result<()> {
        assert_eq!(call_i64("SELECT md_is_heading(?1)", "# Title")?, 1);
        assert_eq!(call_i64("SELECT md_is_heading(?1)", "## Sub")?, 1);
        assert_eq!(call_i64("SELECT md_is_heading(?1)", "plain text")?, 0);
        assert_eq!(call_i64("SELECT md_is_heading(?1)", "#hashtag")?, 0);
        assert_eq!(call_i64("SELECT md_is_heading(?1)", "####### seven")?, 0);
        Ok(())
    }

    #[test]
    fn md_strip_comments_removes_html_comments() -> rusqlite::Result<()> {
        let v = call_str(
            "SELECT md_strip_comments(?1)",
            "Hello <!-- hidden --> world",
        )?;
        assert_eq!(v, "Hello  world");
        let v = call_str("SELECT md_strip_comments(?1)", "a<!-- multi\nline -->b")?;
        assert_eq!(v, "ab");
        // Unterminated comments drop the remainder.
        let v = call_str("SELECT md_strip_comments(?1)", "a<!-- never closed")?;
        assert_eq!(v, "a");
        Ok(())
    }

    #[test]
    fn md_tables_extracts_rows_as_json_lines() -> rusqlite::Result<()> {
        let input = "| name | age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |";
        let v = call_str("SELECT md_tables(?1)", input)?;
        assert_eq!(
            v,
            "{\"name\":\"Alice\",\"age\":\"30\"}\n{\"name\":\"Bob\",\"age\":\"25\"}"
        );
        // Escaped pipes stay inside a cell.
        let v = call_str(
            "SELECT md_tables(?1)",
            "| a\\|b | c |\n| --- | --- |\n| 1 | 2 |",
        )?;
        assert_eq!(v, "{\"a|b\":\"1\",\"c\":\"2\"}");
        // Tables inside code blocks are ignored.
        let v = call_str("SELECT md_tables(?1)", "```\n| a | b |\n| - | - |\n```")?;
        assert_eq!(v, "");
        Ok(())
    }

    #[test]
    fn md_tasks_extracts_checkbox_items() -> rusqlite::Result<()> {
        let input = "- [x] done\n- [ ] todo\n- plain\n* [X] BIG\n> - [ ] quoted";
        let v = call_str("SELECT md_tasks(?1)", input)?;
        assert_eq!(v, "- [x] done|- [ ] todo|- [x] BIG|- [ ] quoted");
        Ok(())
    }

    #[test]
    fn md_frontmatter_returns_leading_block() -> rusqlite::Result<()> {
        assert_eq!(
            call_str(
                "SELECT md_frontmatter(?1)",
                "---\ntitle: X\nnum: 1\n---\n# Body"
            )?,
            "title: X\nnum: 1"
        );
        assert_eq!(
            call_str("SELECT md_frontmatter(?1)", "# No front matter")?,
            ""
        );
        assert_eq!(
            call_str("SELECT md_frontmatter(?1)", "---\nunterminated")?,
            ""
        );
        Ok(())
    }

    #[test]
    fn md_anchor_builds_github_slugs() -> rusqlite::Result<()> {
        assert_eq!(
            call_str("SELECT md_anchor(?1)", "Hello, World!")?,
            "hello-world"
        );
        assert_eq!(
            call_str("SELECT md_anchor(?1)", "日本語 見出し")?,
            "日本語-見出し"
        );
        assert_eq!(
            call_str("SELECT md_anchor(?1)", "Use `code` & _em_")?,
            "use-code--_em_"
        );
        Ok(())
    }

    #[test]
    fn md_headings_count_skips_code_blocks() -> rusqlite::Result<()> {
        let v = call_i64(
            "SELECT md_headings_count(?1)",
            "# a\n```\n# not\n```\n## b\n#hashtag",
        )?;
        assert_eq!(v, 2);
        Ok(())
    }
}
