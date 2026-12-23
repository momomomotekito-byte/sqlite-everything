//! Minimal TOML reader exposed as SQLite scalar functions.
//!
//! Supported subset: `[a]` / `[a.b]` table headers, bare and quoted keys
//! (`"a b" = 1`, `['x.y']`), inline tables (`point = { x = 1, y = 2 }`),
//! single-line arrays (`values = [1, 2]`), basic strings (`"..."` with the
//! standard escapes), literal strings (`'...'`), integers, floats, booleans
//! and `#` comments.
//!
//! Multi-line arrays (and multi-line inline tables) are not supported: the
//! reader is line oriented, and a value that continues on the next line has
//! no unambiguous end without carrying bracket state across lines and
//! deciding where indentation, comments and the next table start. Rejecting
//! such input (NULL) is safer than guessing. For the same reason multi-line
//! strings, arrays of tables (`[[a]]`), dotted keys (`a.b = 1`), date/time
//! values, hexadecimal/octal/binary integers and `inf`/`nan` floats (which
//! JSON cannot represent) are rejected.
//!
//! Invalid documents - duplicate keys, redefined tables, unterminated
//! strings, trailing garbage after a value - also yield NULL.
//!
//! Functions: `toml_to_json(toml)` returns the document as JSON;
//! `toml_get(toml, path)` follows a dot path such as `server.opts.retries`
//! (array elements use numeric tokens, `tags.0`); `toml_keys(toml)` returns
//! every leaf key in dot notation joined with `|`; `toml_sections(toml)`
//! returns the header list as `[a]|[a.b]`; `toml_array_len(toml, path)`
//! returns the length of the array at `path`.
//!
//! All functions return NULL for NULL or non-TEXT arguments.

use std::borrow::Cow;
use std::collections::HashSet;

use rusqlite::functions::Context;
use serde_json::{map::Entry, Map, Value};

use crate::util::{flags, s};

/// Maximum nesting depth for arrays and inline tables. Deeper values return
/// NULL instead of risking a stack overflow.
const MAX_DEPTH: usize = 128;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("toml_to_json", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| toml_to_json(&doc)))
    })?;
    db.create_scalar_function("toml_get", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(path)) => toml_get(&doc, &path),
            _ => None,
        })
    })?;
    db.create_scalar_function("toml_keys", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| toml_keys(&doc)))
    })?;
    db.create_scalar_function("toml_sections", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| toml_sections(&doc)))
    })?;
    db.create_scalar_function("toml_array_len", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(path)) => toml_array_len(&doc, &path),
            _ => None,
        })
    })?;
    Ok(())
}

/// Reads a TEXT argument through `util::s`, mapping NULL, non-TEXT values
/// and conversion errors to `None` so the SQL function returns NULL instead
/// of raising an error.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

// ---------------------------------------------------------------------------
// Document parsing
// ---------------------------------------------------------------------------

/// A parsed TOML document plus the bookkeeping needed to reject invalid
/// redefinitions.
struct Document {
    root: Map<String, Value>,
    /// Path of the table that receives the next key/value pair.
    current: Vec<String>,
    /// Paths explicitly declared by a `[header]` line.
    explicit: HashSet<String>,
    /// Paths assigned as inline tables; TOML does not allow a header to
    /// extend them later.
    closed: HashSet<String>,
    /// Header paths in document order.
    sections: Vec<String>,
}

impl Document {
    fn new() -> Self {
        Document {
            root: Map::new(),
            current: Vec::new(),
            explicit: HashSet::new(),
            closed: HashSet::new(),
            sections: Vec::new(),
        }
    }

    /// Parses a whole TOML document, or returns None for invalid or
    /// unsupported input.
    fn parse(input: &str) -> Option<Self> {
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        let mut doc = Document::new();
        for raw in input.lines() {
            let line = trim_ws(raw);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') {
                doc.open_header(line)?;
            } else {
                doc.assign(line)?;
            }
        }
        Some(doc)
    }

    /// Handles a `[a.b]` header line.
    fn open_header(&mut self, line: &str) -> Option<()> {
        if line.starts_with("[[") {
            return None; // arrays of tables are unsupported
        }
        let end = line.find(']')?;
        let inner = &line[1..end];
        let rest = trim_ws(&line[end + 1..]);
        if !rest.is_empty() && !rest.starts_with('#') {
            return None;
        }
        let path = header_path(inner)?;
        let dotted = path.join(".");
        if !self.closed.is_empty() {
            // Inline tables assigned earlier cannot be extended by a header.
            // Checking every dot-separated prefix of `dotted` avoids building
            // a fresh prefix String per path element.
            let mut start = 0usize;
            loop {
                let stop = match dotted[start..].find('.') {
                    Some(i) => start + i,
                    None => dotted.len(),
                };
                if self.closed.contains(&dotted[start..stop]) {
                    return None;
                }
                if stop == dotted.len() {
                    break;
                }
                start = stop + 1;
            }
        }
        if !self.explicit.insert(dotted.clone()) {
            return None; // a header may be declared only once
        }
        let mut table = &mut self.root;
        for part in &path {
            table = table
                .entry(part.clone())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()?;
        }
        self.current = path;
        self.sections.push(dotted);
        Some(())
    }

    /// Handles a `key = value` line.
    fn assign(&mut self, line: &str) -> Option<()> {
        let bytes = line.as_bytes();
        let mut pos = 0usize;
        skip_ws(bytes, &mut pos);
        let key = parse_key(line, &mut pos)?;
        skip_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        let value = parse_value(line, &mut pos, 0)?;
        skip_ws(bytes, &mut pos);
        if bytes.get(pos) == Some(&b'#') {
            pos = line.len(); // the rest of the line is a comment
        }
        if pos != line.len() {
            return None; // trailing text after the value
        }
        let table = table_at(&mut self.root, &self.current)?;
        match table.entry(key) {
            Entry::Occupied(_) => None, // duplicate key
            Entry::Vacant(slot) => {
                if value.is_object() {
                    // An inline table is a value: a later `[a.b]` header must
                    // not extend it.
                    let mut full = String::with_capacity(self.current.len() * 8);
                    for part in &self.current {
                        if !full.is_empty() {
                            full.push('.');
                        }
                        full.push_str(part);
                    }
                    if !full.is_empty() {
                        full.push('.');
                    }
                    full.push_str(slot.key());
                    self.closed.insert(full);
                }
                slot.insert(value);
                Some(())
            }
        }
    }
}

/// Walks `path` from `root` and returns the addressed table.
fn table_at<'a>(
    root: &'a mut Map<String, Value>,
    path: &[String],
) -> Option<&'a mut Map<String, Value>> {
    let mut table = root;
    for part in path {
        table = table.get_mut(part)?.as_object_mut()?;
    }
    Some(table)
}

/// Splits a `[a.b]` header body into its key path.
fn header_path(inner: &str) -> Option<Vec<String>> {
    let mut path = Vec::new();
    let mut pos = 0usize;
    loop {
        skip_ws(inner.as_bytes(), &mut pos);
        path.push(parse_key(inner, &mut pos)?);
        skip_ws(inner.as_bytes(), &mut pos);
        match inner.as_bytes().get(pos) {
            None => break,
            Some(b'.') => pos += 1,
            Some(_) => return None,
        }
    }
    if path.is_empty() {
        return None;
    }
    Some(path)
}

/// Trims the whitespace TOML allows around tokens (spaces and tabs).
fn trim_ws(text: &str) -> &str {
    text.trim_matches(|c| c == ' ' || c == '\t')
}

// ---------------------------------------------------------------------------
// Value parsing
// ---------------------------------------------------------------------------

/// Parses one value at `*pos` inside a line. `depth` bounds the nesting of
/// arrays and inline tables.
fn parse_value(text: &str, pos: &mut usize, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let bytes = text.as_bytes();
    skip_ws(bytes, pos);
    match bytes.get(*pos).copied()? {
        b'"' => parse_basic_string(text, pos).map(Value::String),
        b'\'' => parse_literal_string(text, pos).map(Value::String),
        b'[' => parse_array(text, pos, depth),
        b'{' => parse_inline_table(text, pos, depth),
        _ => parse_bare_value(text, pos),
    }
}

/// Skips spaces and tabs (the reader never sees newlines).
fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while matches!(bytes.get(*pos), Some(&b' ') | Some(&b'\t')) {
        *pos += 1;
    }
}

/// Parses a double-quoted basic string with the standard TOML escapes.
fn parse_basic_string(text: &str, pos: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    // Three quotes start a multi-line string, which is unsupported.
    if bytes.get(*pos + 1) == Some(&b'"') && bytes.get(*pos + 2) == Some(&b'"') {
        return None;
    }
    let start = *pos + 1;
    let mut i = start;
    // Fast path: scan bytes until the closing quote; no String is built
    // until we know whether any escape needs handling.
    while let Some(&c) = bytes.get(i) {
        match c {
            b'"' => {
                *pos = i + 1;
                return Some(text[start..i].to_string());
            }
            b'\\' => break,
            c if (c < 0x20 && c != b'\t')
                || c == 0x7f
                || (c == 0xc2 && matches!(bytes.get(i + 1).copied(), Some(0x80..=0x9f))) =>
            {
                return None; // control characters must be escaped
            }
            _ => i += 1,
        }
    }
    // Slow path: copy the escape-free prefix, then decode escapes one by one.
    let mut out = String::with_capacity(i - start + 8);
    out.push_str(&text[start..i]);
    loop {
        let &c = bytes.get(i)?;
        i += 1;
        match c {
            b'"' => {
                *pos = i;
                return Some(out);
            }
            b'\\' => out.push(escape_char(text, &mut i)?),
            c if (c < 0x20 && c != b'\t')
                || c == 0x7f
                || (c == 0xc2 && matches!(bytes.get(i).copied(), Some(0x80..=0x9f))) =>
            {
                return None;
            }
            _ => {
                // Copy a whole UTF-8 scalar so multibyte text stays intact.
                let ch = text[i - 1..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8() - 1;
            }
        }
    }
}

/// Parses a single-quoted literal string (no escapes).
fn parse_literal_string(text: &str, pos: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    // Three quotes start a multi-line string, which is unsupported.
    if bytes.get(*pos + 1) == Some(&b'\'') && bytes.get(*pos + 2) == Some(&b'\'') {
        return None;
    }
    let start = *pos + 1;
    let mut i = start;
    while let Some(&c) = bytes.get(i) {
        match c {
            b'\'' => {
                *pos = i + 1;
                return Some(text[start..i].to_string());
            }
            c if (c < 0x20 && c != b'\t')
                || c == 0x7f
                || (c == 0xc2 && matches!(bytes.get(i + 1).copied(), Some(0x80..=0x9f))) =>
            {
                return None;
            }
            _ => i += 1,
        }
    }
    None // unterminated string
}

/// Resolves one backslash escape of a basic string.
fn escape_char(text: &str, pos: &mut usize) -> Option<char> {
    let c = text.as_bytes().get(*pos).copied()?;
    *pos += 1;
    Some(match c {
        b'b' => '\u{8}',
        b't' => '\t',
        b'n' => '\n',
        b'f' => '\u{c}',
        b'r' => '\r',
        b'"' => '"',
        b'\\' => '\\',
        b'u' => hex_char(text, pos, 4)?,
        b'U' => hex_char(text, pos, 8)?,
        _ => return None,
    })
}

/// Reads `digits` hexadecimal digits and converts them to a scalar value.
fn hex_char(text: &str, pos: &mut usize, digits: usize) -> Option<char> {
    let bytes = text.as_bytes();
    let mut code = 0u32;
    for _ in 0..digits {
        let d = match bytes.get(*pos).copied()? {
            b @ b'0'..=b'9' => u32::from(b - b'0'),
            b @ b'a'..=b'f' => u32::from(b - b'a') + 10,
            b @ b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => return None,
        };
        *pos += 1;
        code = code * 16 + d;
    }
    char::from_u32(code)
}

/// Parses a single-line array. A trailing comma is allowed, as in TOML.
fn parse_array(text: &str, pos: &mut usize, depth: usize) -> Option<Value> {
    let bytes = text.as_bytes();
    *pos += 1; // '['
               // Most TOML arrays are short; start with room for a few items and let
               // amortized growth handle the rest.
    let mut items = Vec::with_capacity(4);
    loop {
        skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b']') {
            *pos += 1;
            return Some(Value::Array(items));
        }
        items.push(parse_value(text, pos, depth + 1)?);
        skip_ws(bytes, pos);
        match bytes.get(*pos).copied() {
            Some(b',') => *pos += 1,
            Some(b']') => {
                *pos += 1;
                return Some(Value::Array(items));
            }
            _ => return None, // missing ']' or ',' (multi-line arrays land here)
        }
    }
}

/// Parses an inline table on one line. Per TOML 1.0 a trailing comma is not
/// allowed.
fn parse_inline_table(text: &str, pos: &mut usize, depth: usize) -> Option<Value> {
    let bytes = text.as_bytes();
    *pos += 1; // '{'
    let mut map = Map::new();
    loop {
        skip_ws(bytes, pos);
        if bytes.get(*pos) == Some(&b'}') {
            *pos += 1;
            return Some(Value::Object(map));
        }
        let key = parse_key(text, pos)?;
        skip_ws(bytes, pos);
        if bytes.get(*pos) != Some(&b'=') {
            return None;
        }
        *pos += 1;
        let value = parse_value(text, pos, depth + 1)?;
        match map.entry(key) {
            Entry::Occupied(_) => return None, // duplicate key in the inline table
            Entry::Vacant(slot) => {
                slot.insert(value);
            }
        }
        skip_ws(bytes, pos);
        match bytes.get(*pos).copied() {
            Some(b',') => {
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b'}') {
                    return None; // trailing comma
                }
            }
            Some(b'}') => {
                *pos += 1;
                return Some(Value::Object(map));
            }
            _ => return None,
        }
    }
}

/// Reads a bare key (ASCII letters, digits, `_`, `-`) at `*pos`.
fn parse_bare_key(text: &str, pos: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    let start = *pos;
    while let Some(&c) = bytes.get(*pos) {
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' {
            *pos += 1;
        } else {
            break;
        }
    }
    if *pos == start {
        return None;
    }
    Some(text[start..*pos].to_string())
}

/// Reads one key at `*pos`: bare, basic-quoted (`"..."`) or literal-quoted
/// (`'...'`).
fn parse_key(text: &str, pos: &mut usize) -> Option<String> {
    match text.as_bytes().get(*pos).copied()? {
        b'"' => parse_basic_string(text, pos),
        b'\'' => parse_literal_string(text, pos),
        _ => parse_bare_key(text, pos),
    }
}

/// Reads an unquoted token (up to a delimiter) and types it as a boolean or
/// number.
fn parse_bare_value(text: &str, pos: &mut usize) -> Option<Value> {
    let bytes = text.as_bytes();
    let start = *pos;
    while let Some(&c) = bytes.get(*pos) {
        if c.is_ascii_whitespace() || matches!(c, b'#' | b',' | b']' | b'}') {
            break;
        }
        *pos += 1;
    }
    if *pos == start {
        return None;
    }
    scalar_value(&text[start..*pos])
}

/// Types a bare TOML token: booleans and decimal integers/floats only.
fn scalar_value(token: &str) -> Option<Value> {
    match token {
        "true" => return Some(Value::Bool(true)),
        "false" => return Some(Value::Bool(false)),
        _ => {}
    }
    let bytes = token.as_bytes();
    // Underscores may only appear between digits.
    for (i, &c) in bytes.iter().enumerate() {
        if c != b'_' {
            continue;
        }
        let before = i.checked_sub(1).and_then(|j| bytes.get(j));
        let after = bytes.get(i + 1);
        if !matches!(before, Some(b) if b.is_ascii_digit())
            || !matches!(after, Some(b) if b.is_ascii_digit())
        {
            return None;
        }
    }
    // Only allocate when there is something to strip.
    let cleaned: Cow<'_, str> = if bytes.contains(&b'_') {
        Cow::Owned(token.chars().filter(|c| *c != '_').collect())
    } else {
        Cow::Borrowed(token)
    };
    let unsigned = cleaned
        .strip_prefix(|c| c == '+' || c == '-')
        .unwrap_or(&cleaned);
    if unsigned.is_empty() {
        return None;
    }
    // Classify once: floats are the only values with `.`/`e`/`E`, times
    // contain `:` and plain integers are all digits.
    let mut is_float = false;
    let mut all_digits = true;
    for &c in unsigned.as_bytes() {
        match c {
            b'0'..=b'9' => {}
            b'.' | b'e' | b'E' => is_float = true,
            b':' => return None, // time / date-time values are unsupported
            _ => all_digits = false,
        }
    }
    if unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("nan") {
        return None; // JSON numbers must be finite
    }
    if is_float {
        if !valid_float(cleaned.as_ref()) {
            return None;
        }
        let f = cleaned.parse::<f64>().ok()?;
        if !f.is_finite() {
            return None;
        }
        serde_json::Number::from_f64(f).map(Value::Number)
    } else {
        // Decimal integers only (no 0x/0o/0b prefixes); TOML forbids
        // leading zeros.
        if unsigned.len() > 1 && unsigned.starts_with('0') {
            return None;
        }
        if !all_digits {
            return None;
        }
        cleaned.parse::<i64>().ok().map(Value::from)
    }
}

/// True for a TOML decimal float: digits, an optional fraction with at least
/// one digit on each side, and an optional exponent.
fn valid_float(text: &str) -> bool {
    let body = text.strip_prefix(|c| c == '+' || c == '-').unwrap_or(text);
    let (mantissa, exponent) = match body.split_once(|c| c == 'e' || c == 'E') {
        Some((m, e)) => (m, Some(e)),
        None => (body, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    if int.is_empty() || !int.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if int.len() > 1 && int.starts_with('0') {
        return false; // leading zeros are invalid, as for integers
    }
    if let Some(frac) = frac {
        if frac.is_empty() || !frac.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    if let Some(exp) = exponent {
        let exp = exp.strip_prefix(|c| c == '+' || c == '-').unwrap_or(exp);
        if exp.is_empty() || !exp.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    frac.is_some() || exponent.is_some()
}

// ---------------------------------------------------------------------------
// SQL functions
// ---------------------------------------------------------------------------

fn toml_to_json(input: &str) -> Option<String> {
    let doc = Document::parse(input)?;
    serde_json::to_string(&Value::Object(doc.root)).ok()
}

fn toml_get(input: &str, path: &str) -> Option<String> {
    let doc = Document::parse(input)?;
    let root = Value::Object(doc.root);
    Some(match lookup(&root, path)? {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

fn toml_keys(input: &str) -> Option<String> {
    let doc = Document::parse(input)?;
    let mut keys = Vec::new();
    let mut prefix = String::new();
    collect_leaf_keys(&doc.root, &mut prefix, &mut keys);
    keys.sort();
    Some(keys.join("|"))
}

/// Appends every leaf path below `table` to `out`. An empty table is itself a
/// leaf (there is nothing below it).
fn collect_leaf_keys(table: &Map<String, Value>, prefix: &mut String, out: &mut Vec<String>) {
    for (key, value) in table {
        let len = prefix.len();
        if len > 0 {
            prefix.push('.');
        }
        prefix.push_str(key);
        match value {
            Value::Object(map) if !map.is_empty() => collect_leaf_keys(map, prefix, out),
            _ => out.push(prefix.clone()),
        }
        prefix.truncate(len);
    }
}

fn toml_sections(input: &str) -> Option<String> {
    let doc = Document::parse(input)?;
    let mut out = String::new();
    for (i, path) in doc.sections.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push('[');
        out.push_str(path);
        out.push(']');
    }
    Some(out)
}

fn toml_array_len(input: &str, path: &str) -> Option<i64> {
    let doc = Document::parse(input)?;
    let root = Value::Object(doc.root);
    match lookup(&root, path)? {
        Value::Array(items) => i64::try_from(items.len()).ok(),
        _ => None,
    }
}

/// Resolves a dot path inside a parsed document. Object members are looked up
/// by name and array elements by numeric index.
fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(value);
    }
    let mut cur = value;
    for token in path.split('.') {
        cur = match cur {
            Value::Object(map) => map.get(token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::Value;

    use super::register;

    const CONFIG: &str = r#"# demo
title = "demo"
mode = 'fast'
port = 8080
ratio = 0.5
debug = true
tags = ["a", "b"]

[server]
host = "localhost"
opts = { retries = 3, note = "hi" }
"#;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Runs a one-argument SELECT and returns the first column.
    fn text(db: &Connection, sql: &str, arg: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [arg], |row| row.get(0))
    }

    /// Runs a two-argument SELECT and returns the first column.
    fn text2(db: &Connection, sql: &str, a: &str, b: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, rusqlite::params![a, b], |row| row.get(0))
    }

    #[test]
    fn toml_to_json_reads_tables_arrays_and_scalars() -> rusqlite::Result<()> {
        let db = setup()?;
        let json = text(&db, "SELECT toml_to_json(?1)", CONFIG)?.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
        assert_eq!(parsed["title"], Value::String("demo".into()));
        assert_eq!(parsed["mode"], Value::String("fast".into()));
        assert_eq!(parsed["port"], Value::from(8080));
        assert_eq!(parsed["ratio"], Value::from(0.5));
        assert_eq!(parsed["debug"], Value::Bool(true));
        assert_eq!(parsed["tags"], serde_json::json!(["a", "b"]));
        assert_eq!(parsed["server"]["host"], Value::String("localhost".into()));
        assert_eq!(parsed["server"]["opts"]["retries"], Value::from(3));
        assert_eq!(parsed["server"]["opts"]["note"], Value::String("hi".into()));
        // Empty documents are valid TOML.
        assert_eq!(
            text(&db, "SELECT toml_to_json(?1)", "")?,
            Some("{}".to_string())
        );
        // A byte-order mark, CRLF line endings and quoted keys are accepted.
        let doc = "\u{feff}\"quoted key\" = 1\r\n[a.'b c']\r\nx = 2\r\n";
        let json = text(&db, "SELECT toml_to_json(?1)", doc)?.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
        assert_eq!(parsed["quoted key"], Value::from(1));
        assert_eq!(parsed["a"]["b c"]["x"], Value::from(2));
        Ok(())
    }

    #[test]
    fn toml_get_follows_dot_paths() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text2(&db, "SELECT toml_get(?1, ?2)", CONFIG, "server.host")?.as_deref(),
            Some("localhost")
        );
        // Non-string values are returned as JSON.
        assert_eq!(
            text2(
                &db,
                "SELECT toml_get(?1, ?2)",
                CONFIG,
                "server.opts.retries"
            )?
            .as_deref(),
            Some("3")
        );
        // Array elements are addressed by index.
        assert_eq!(
            text2(&db, "SELECT toml_get(?1, ?2)", CONFIG, "tags.1")?.as_deref(),
            Some("b")
        );
        assert_eq!(
            text2(&db, "SELECT toml_get(?1, ?2)", CONFIG, "tags")?.as_deref(),
            Some(r#"["a","b"]"#)
        );
        assert_eq!(
            text2(&db, "SELECT toml_get(?1, ?2)", CONFIG, "missing")?,
            None
        );
        Ok(())
    }

    #[test]
    fn toml_keys_lists_every_leaf() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT toml_keys(?1)", CONFIG)?.as_deref(),
            Some(
                "debug|mode|port|ratio|server.host|server.opts.note|server.opts.retries|tags|title"
            )
        );
        // Empty tables are leaves too.
        assert_eq!(
            text(&db, "SELECT toml_keys(?1)", "[a]\n[b]\nc = 1")?.as_deref(),
            Some("a|b.c")
        );
        assert_eq!(text(&db, "SELECT toml_keys(?1)", "")?.as_deref(), Some(""));
        Ok(())
    }

    #[test]
    fn toml_sections_lists_header_paths() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT toml_sections(?1)", CONFIG)?.as_deref(),
            Some("[server]")
        );
        let doc = "[alpha]\nx = 1\n[alpha.beta]\ny = 2\n[gamma]\n";
        assert_eq!(
            text(&db, "SELECT toml_sections(?1)", doc)?.as_deref(),
            Some("[alpha]|[alpha.beta]|[gamma]")
        );
        // A sub-table header followed by its parent header is valid TOML.
        assert_eq!(
            text(&db, "SELECT toml_sections(?1)", "[a.b]\nx = 1\n[a]\ny = 2")?.as_deref(),
            Some("[a.b]|[a]")
        );
        Ok(())
    }

    #[test]
    fn toml_array_len_counts_only_arrays() -> rusqlite::Result<()> {
        let db = setup()?;
        let len = |path: &str| -> rusqlite::Result<Option<i64>> {
            db.query_row(
                "SELECT toml_array_len(?1, ?2)",
                rusqlite::params![CONFIG, path],
                |row| row.get(0),
            )
        };
        assert_eq!(len("tags")?, Some(2));
        assert_eq!(len("server")?, None);
        assert_eq!(len("missing")?, None);
        assert_eq!(len("")?, None); // the root is a table, not an array
        let doc = "matrix = [[1, 2], [3]]\npoints = [{ x = 1 }, { x = 2 }]";
        let len2 = |path: &str| -> rusqlite::Result<Option<i64>> {
            db.query_row(
                "SELECT toml_array_len(?1, ?2)",
                rusqlite::params![doc, path],
                |row| row.get(0),
            )
        };
        assert_eq!(len2("matrix.0")?, Some(2));
        assert_eq!(
            text2(&db, "SELECT toml_get(?1, ?2)", doc, "points.1.x")?.as_deref(),
            Some("2")
        );
        Ok(())
    }

    #[test]
    fn strings_escapes_and_numbers_follow_toml_rules() -> rusqlite::Result<()> {
        let db = setup()?;
        let json = text(
            &db,
            "SELECT toml_to_json(?1)",
            r#"a = "line\nquote\" tab\t \u00e9""#,
        )?
        .unwrap_or_default();
        let parsed: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
        assert_eq!(parsed["a"], Value::String("line\nquote\" tab\t é".into()));
        let json = text(&db, "SELECT toml_to_json(?1)", r#"a = 'C:\path\n'"#)?.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&json).unwrap_or(Value::Null);
        assert_eq!(parsed["a"], Value::String(r#"C:\path\n"#.into()));
        assert_eq!(
            text(
                &db,
                "SELECT toml_to_json(?1)",
                "a = -12\nb = 1_000\nc = 1e3\nd = 3.14"
            )?
            .as_deref(),
            Some(r#"{"a":-12,"b":1000,"c":1000.0,"d":3.14}"#)
        );
        Ok(())
    }

    #[test]
    fn invalid_or_unsupported_toml_returns_null() -> rusqlite::Result<()> {
        let db = setup()?;
        let cases = [
            "a = [1,\n 2]",              // multi-line array
            "a = [{ b = 1 },\n]",        // multi-line array of tables
            "[[a]]\nx = 1",              // array of tables
            "a.b = 1",                   // dotted key
            "a = 1\na = 2",              // duplicate key
            "[a]\n[a]",                  // duplicate table
            "a = \"unterminated",        // unterminated string
            "a = \"bad \\q escape\"",    // unknown escape
            "a = 0x10",                  // hexadecimal integer
            "a = 1979-05-27",            // date
            "a = inf",                   // non-finite float
            "a = 1 2",                   // trailing text
            "a = {b = 1}\n[a.c]",        // extending an inline table
            "a = {b = 1,}",              // trailing comma in an inline table
            "a = [[[[[[[[[[1]]]]]]]]]]", // nested arrays are fine...
        ];
        // ...but the last case is valid, so only the others must be NULL.
        for doc in &cases[..cases.len() - 1] {
            assert_eq!(
                text(&db, "SELECT toml_to_json(?1)", doc)?,
                None,
                "expected NULL for {doc:?}"
            );
        }
        assert!(text(&db, "SELECT toml_to_json(?1)", cases[cases.len() - 1])?.is_some());
        Ok(())
    }

    #[test]
    fn null_and_non_text_arguments_yield_null() -> rusqlite::Result<()> {
        let db = setup()?;
        let none: Option<String> =
            db.query_row("SELECT toml_to_json(NULL)", [], |row| row.get(0))?;
        assert_eq!(none, None);
        let none: Option<String> = db.query_row("SELECT toml_to_json(42)", [], |row| row.get(0))?;
        assert_eq!(none, None);
        let none: Option<String> =
            db.query_row("SELECT toml_get(?1, NULL)", [CONFIG], |row| row.get(0))?;
        assert_eq!(none, None);
        let none: Option<i64> =
            db.query_row("SELECT toml_array_len(NULL, 'tags')", [], |row| row.get(0))?;
        assert_eq!(none, None);
        Ok(())
    }
}
