//! CSV writing and reshaping helpers.
//!
//! Building CSV text from JSON values (a single row, many rows, or an array
//! of objects with a header row), appending one row to an existing document,
//! and re-parsing whole documents to normalize quoting, transpose rows and
//! columns, or pick columns by header name.

use crate::util::{flags, s};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt::Write as _;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("csv_write_row", 1, flags(), |ctx| {
        csv_write_row(&s(ctx, 0)?)
    })?;
    db.create_scalar_function("csv_write_rows", 1, flags(), |ctx| {
        csv_write_rows(&s(ctx, 0)?)
    })?;
    db.create_scalar_function("csv_write_table", 1, flags(), |ctx| {
        csv_write_table(&s(ctx, 0)?)
    })?;
    db.create_scalar_function("csv_append_row", 2, flags(), |ctx| {
        csv_append_row(&s(ctx, 0)?, &s(ctx, 1)?)
    })?;
    db.create_scalar_function("csv_normalize", 1, flags(), |ctx| {
        Ok(csv_normalize(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_transpose", 1, flags(), |ctx| {
        Ok(csv_transpose(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_select_columns", 2, flags(), |ctx| {
        Ok(csv_select_columns(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// Render a JSON array of fields as one CSV line (without a trailing
/// newline).
///
/// Strings are used as-is, `null` becomes an empty field, and numbers,
/// booleans, arrays and objects are rendered as their JSON text. A field is
/// quoted only when it contains a comma, a double quote, or a line break.
pub fn csv_write_row(fields: &str) -> rusqlite::Result<String> {
    let items = json_array(fields, "expected a JSON array of fields")?;
    let mut out = String::with_capacity(fields.len());
    write_json_record(&mut out, items.iter());
    Ok(out)
}

/// Render a JSON array of arrays as a multi-line CSV document.
///
/// Rows are joined with `\n` and no trailing newline is added. An empty
/// array yields an empty string.
pub fn csv_write_rows(rows: &str) -> rusqlite::Result<String> {
    let value: Value = serde_json::from_str(rows).map_err(json_error)?;
    let items = match value {
        Value::Array(items) => items,
        _ => return Err(invalid("csv_write_rows expects a JSON array of arrays")),
    };
    let mut out = String::with_capacity(rows.len());
    for (row_index, item) in items.iter().enumerate() {
        let fields = match item {
            Value::Array(fields) => fields,
            _ => return Err(invalid("csv_write_rows expects a JSON array of arrays")),
        };
        if row_index > 0 {
            out.push('\n');
        }
        write_json_record(&mut out, fields.iter());
    }
    Ok(out)
}

/// Render a JSON array of objects as a CSV table with a header row.
///
/// The header is taken from the first object and later objects contribute
/// their values in that same key order; keys absent from an object become
/// empty fields and keys not present in the first object are ignored. An
/// empty array yields an empty string.
pub fn csv_write_table(objects: &str) -> rusqlite::Result<String> {
    let value: Value = serde_json::from_str(objects).map_err(json_error)?;
    let items = match value {
        Value::Array(items) => items,
        _ => return Err(invalid("csv_write_table expects a JSON array of objects")),
    };
    let first = match items.first() {
        Some(Value::Object(map)) => map,
        Some(_) => return Err(invalid("csv_write_table expects JSON objects")),
        None => return Ok(String::new()),
    };
    // `serde_json` stores object keys in a sorted map, so recover the source
    // order from the raw text. A single key is trivially ordered, and the scan
    // stops at the end of the first object instead of walking the whole input.
    let mut headers: Vec<String> = if first.len() <= 1 {
        first.keys().cloned().collect()
    } else {
        first_object_keys(objects)
    };
    if headers.is_empty() {
        // Fallback for odd input: use whatever order the parsed map has.
        headers = first.keys().cloned().collect();
    }
    if headers.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::with_capacity(objects.len());
    write_fields(&mut out, headers.iter().map(String::as_str));
    for item in &items {
        let map = match item {
            Value::Object(map) => map,
            _ => return Err(invalid("csv_write_table expects JSON objects")),
        };
        out.push('\n');
        for (index, key) in headers.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            if let Some(value) = map.get(key) {
                push_json_value(&mut out, value);
            }
        }
    }
    Ok(out)
}

/// Append one row (a JSON array of fields) to an existing CSV text.
///
/// A separating newline is inserted when the input does not already end
/// with one; empty input yields just the new row.
pub fn csv_append_row(csv_text: &str, fields: &str) -> rusqlite::Result<String> {
    let items = json_array(fields, "expected a JSON array of fields")?;
    // Quoting can double every input byte and add two quotes per field, so
    // reserve that upper bound to keep the big prefix copy realloc-free.
    let mut out = String::with_capacity(csv_text.len() + fields.len() * 2 + 16);
    out.push_str(csv_text);
    if !csv_text.is_empty() && !csv_text.ends_with('\n') && !csv_text.ends_with('\r') {
        out.push('\n');
    }
    write_json_record(&mut out, items.iter());
    Ok(out)
}

/// Re-parse a whole CSV document and re-emit it with normalized quoting.
///
/// Every data row is padded with empty fields or truncated so that it has
/// exactly as many columns as the header. Rows are joined with `\n` and no
/// trailing newline is added; empty input yields an empty string.
pub fn csv_normalize(csv_text: &str) -> String {
    let mut records = parse_records(csv_text).into_iter();
    let header = match records.next() {
        Some(header) => header,
        None => return String::new(),
    };
    let width = header.len();
    let mut out = String::with_capacity(csv_text.len());
    write_fields(&mut out, header.iter().map(|field| field.as_ref()));
    for record in records {
        out.push('\n');
        write_fitted_record(&mut out, &record, width);
    }
    out
}

/// Swap rows and columns of a CSV document.
///
/// Ragged rows are padded with empty fields up to the widest row. The output
/// has one row per input column, joined with `\n`; empty input yields an
/// empty string.
pub fn csv_transpose(csv_text: &str) -> String {
    let records = parse_records(csv_text);
    let width = records.iter().map(|record| record.len()).max().unwrap_or(0);
    // The matrix holds borrowed fields only: no per-cell string clones.
    let matrix: Vec<Vec<&str>> = (0..width)
        .map(|column| {
            records
                .iter()
                .map(|record| match record.get(column) {
                    Some(field) => field.as_ref(),
                    None => "",
                })
                .collect()
        })
        .collect();
    let mut out = String::with_capacity(csv_text.len());
    for (index, row) in matrix.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        write_fields(&mut out, row.iter().copied());
    }
    out
}

/// Keep only the named columns of a CSV document.
///
/// `names` is a comma-separated list of header names, matched after
/// trimming; the output keeps the requested order. Unknown names are
/// skipped, and values missing from short rows become empty fields. Empty
/// input or no matching column yields an empty string.
pub fn csv_select_columns(csv_text: &str, names: &str) -> String {
    let mut records = parse_records(csv_text).into_iter();
    let header = match records.next() {
        Some(header) => header,
        None => return String::new(),
    };
    let indices: Vec<usize> = names
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter_map(|name| header.iter().position(|cell| cell.trim() == name))
        .collect();
    if indices.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(csv_text.len());
    write_selected(&mut out, &header, &indices);
    for record in records {
        out.push('\n');
        write_selected(&mut out, &record, &indices);
    }
    out
}

/// Parse a whole CSV document into records.
///
/// Quoted fields may contain commas and line breaks. LF, CRLF and a lone CR
/// all terminate a record outside quotes, a leading BOM is ignored, and a
/// trailing record terminator does not produce an extra empty record. An
/// unclosed quote runs to the end of the input.
///
/// Fields are borrowed from `text`; a string is allocated only for a field
/// that actually contains quotes (which have to be stripped or collapsed).
fn parse_records(text: &str) -> Vec<Vec<Cow<'_, str>>> {
    let text = match text.strip_prefix('\u{feff}') {
        Some(rest) => rest,
        None => text,
    };
    let bytes = text.as_bytes();
    let mut records: Vec<Vec<Cow<'_, str>>> = Vec::new();
    let mut fields: Vec<Cow<'_, str>> = Vec::new();
    let mut field_start = 0usize;
    let mut quoted = false;
    let mut has_quote = false;
    let mut started = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let byte = bytes[i];
        if quoted {
            started = true;
            if byte == b'"' {
                if bytes.get(i + 1).copied() == Some(b'"') {
                    i += 2;
                } else {
                    quoted = false;
                    i += 1;
                }
            } else {
                i += 1;
            }
        } else {
            match byte {
                b'"' => {
                    has_quote = true;
                    quoted = true;
                    started = true;
                    i += 1;
                }
                b',' => {
                    fields.push(field_from_span(text, field_start, i, has_quote));
                    has_quote = false;
                    i += 1;
                    field_start = i;
                    started = true;
                }
                b'\n' | b'\r' => {
                    fields.push(field_from_span(text, field_start, i, has_quote));
                    has_quote = false;
                    if byte == b'\r' && bytes.get(i + 1).copied() == Some(b'\n') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    records.push(std::mem::take(&mut fields));
                    field_start = i;
                    started = false;
                }
                _ => {
                    started = true;
                    i += 1;
                }
            }
        }
    }
    if started {
        fields.push(field_from_span(text, field_start, bytes.len(), has_quote));
        records.push(fields);
    }
    records
}

/// Build one field from its raw span in the document.
fn field_from_span(text: &str, start: usize, end: usize, has_quote: bool) -> Cow<'_, str> {
    let raw = text.get(start..end).unwrap_or("");
    if !has_quote {
        return Cow::Borrowed(raw);
    }
    // Fast path for the usual `"simple"` or `"multi\nline"` field: one outer
    // pair of quotes and no quote inside, so the body is just the inner slice.
    if raw.len() >= 2 {
        if let Some(inner) = raw
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        {
            if !inner.contains('"') {
                return Cow::Borrowed(inner);
            }
        }
    }
    Cow::Owned(unescape_field(raw))
}

/// Decode one raw CSV field: drop unescaped quotes and collapse `""`.
fn unescape_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    quoted = false;
                }
            } else {
                out.push(c);
            }
        } else if c == '"' {
            quoted = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Append one CSV field, quoting it only when it contains a comma, a quote,
/// or a line break; embedded quotes are doubled.
fn push_field(out: &mut String, field: &str) {
    if !field
        .bytes()
        .any(|byte| matches!(byte, b'"' | b',' | b'\n' | b'\r'))
    {
        out.push_str(field);
        return;
    }
    out.push('"');
    let mut start = 0usize;
    while let Some(offset) = field[start..].find('"') {
        let index = start + offset;
        out.push_str(&field[start..index]);
        out.push_str("\"\"");
        start = index + 1;
    }
    out.push_str(&field[start..]);
    out.push('"');
}

/// Append already-decoded fields as one CSV record.
fn write_fields<'a>(out: &mut String, fields: impl IntoIterator<Item = &'a str>) {
    let mut first = true;
    for field in fields {
        if !first {
            out.push(',');
        }
        first = false;
        push_field(out, field);
    }
}

/// Append one JSON value as a CSV field.
fn push_json_value(out: &mut String, value: &Value) {
    match value {
        Value::String(text) => push_field(out, text),
        Value::Null => {}
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => {
            // `String` implements `fmt::Write`; formatting never fails.
            let _ = write!(out, "{number}");
        }
        other => {
            let text = other.to_string();
            push_field(out, &text);
        }
    }
}

/// Append a sequence of JSON values as one CSV record.
fn write_json_record<'a>(out: &mut String, values: impl IntoIterator<Item = &'a Value>) {
    let mut first = true;
    for value in values {
        if !first {
            out.push(',');
        }
        first = false;
        push_json_value(out, value);
    }
}

/// Append a record padded or truncated to exactly `width` fields.
fn write_fitted_record(out: &mut String, record: &[Cow<'_, str>], width: usize) {
    for index in 0..width {
        if index > 0 {
            out.push(',');
        }
        if let Some(field) = record.get(index) {
            push_field(out, field);
        }
    }
}

/// Append the fields at `indices` (missing ones become empty).
fn write_selected(out: &mut String, record: &[Cow<'_, str>], indices: &[usize]) {
    for (position, &index) in indices.iter().enumerate() {
        if position > 0 {
            out.push(',');
        }
        if let Some(field) = record.get(index) {
            push_field(out, field);
        }
    }
}

/// Parse a JSON array, or fail with `message` for any other JSON value.
fn json_array(text: &str, message: &str) -> rusqlite::Result<Vec<Value>> {
    match serde_json::from_str::<Value>(text).map_err(json_error)? {
        Value::Array(items) => Ok(items),
        _ => Err(invalid(message)),
    }
}

/// Wrap a JSON syntax error as a SQLite user-function error.
fn json_error(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(error))
}

/// Build a SQLite user-function error with a readable message.
fn invalid(message: &str) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        message.to_string(),
    )))
}

/// Return the keys of the first JSON object in `text`, in source order.
///
/// `serde_json` stores objects in a sorted map by default, which would lose
/// the original key order; this small byte scanner recovers it from the raw
/// text. It stops at the end of the first object, so a huge document with a
/// small first object is not walked twice.
fn first_object_keys(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => skip_json_string(text, &mut i),
            b'{' => return object_keys(text, i),
            _ => i += 1,
        }
    }
    Vec::new()
}

/// Collect the keys of the object that starts at `text[start] == '{'`.
fn object_keys(text: &str, start: usize) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut keys: Vec<String> = Vec::new();
    let mut i = start + 1;
    loop {
        skip_ws(bytes, &mut i);
        let byte = match bytes.get(i).copied() {
            Some(byte) => byte,
            None => break,
        };
        match byte {
            b'}' => break,
            b',' => i += 1,
            b'"' => {
                let key = match read_json_string(text, &mut i) {
                    Some(key) => key,
                    None => break,
                };
                if !keys.contains(&key) {
                    keys.push(key);
                }
                skip_ws(bytes, &mut i);
                if bytes.get(i).copied() == Some(b':') {
                    i += 1;
                    i = skip_json_value(text, i);
                }
            }
            _ => break,
        }
    }
    keys
}

/// Advance past ASCII whitespace.
fn skip_ws(bytes: &[u8], i: &mut usize) {
    while let Some(&byte) = bytes.get(*i) {
        if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            *i += 1;
        } else {
            break;
        }
    }
}

/// Read one JSON string literal (with escapes) and decode it.
fn read_json_string(text: &str, i: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    if bytes.get(*i).copied() != Some(b'"') {
        return None;
    }
    let start = *i;
    skip_json_string(text, i);
    let end = *i;
    if end < start + 2 || bytes.get(end - 1).copied() != Some(b'"') {
        return None;
    }
    serde_json::from_str::<String>(&text[start..end]).ok()
}

/// Advance `i` past one JSON string literal (no decoding).
fn skip_json_string(text: &str, i: &mut usize) {
    let bytes = text.as_bytes();
    *i += 1;
    while let Some(&byte) = bytes.get(*i) {
        *i += 1;
        match byte {
            b'\\' => *i += 1,
            b'"' => return,
            _ => {}
        }
    }
}

/// Advance past one JSON value starting at `i` and return the new position.
fn skip_json_value(text: &str, mut i: usize) -> usize {
    let bytes = text.as_bytes();
    skip_ws(bytes, &mut i);
    match bytes.get(i).copied() {
        None => i,
        Some(b'"') => {
            skip_json_string(text, &mut i);
            i
        }
        Some(b'{') | Some(b'[') => skip_container(text, i),
        Some(_) => {
            while let Some(&byte) = bytes.get(i) {
                if matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r') {
                    break;
                }
                i += 1;
            }
            i
        }
    }
}

/// Advance past a balanced JSON object or array starting at `i`.
fn skip_container(text: &str, mut i: usize) -> usize {
    let bytes = text.as_bytes();
    let mut closers: Vec<u8> = Vec::new();
    loop {
        let byte = match bytes.get(i).copied() {
            Some(byte) => byte,
            None => return i,
        };
        match byte {
            b'"' => skip_json_string(text, &mut i),
            b'{' => {
                closers.push(b'}');
                i += 1;
            }
            b'[' => {
                closers.push(b']');
                i += 1;
            }
            b'}' | b']' => {
                if closers.last().copied() == Some(byte) {
                    closers.pop();
                }
                i += 1;
                if closers.is_empty() {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn csv_write_row_quotes_only_when_needed() -> rusqlite::Result<()> {
        let conn = db()?;
        let plain: String =
            conn.query_row(r#"SELECT csv_write_row('["a","b"]')"#, [], |row| row.get(0))?;
        assert_eq!(plain, "a,b");

        let mixed: String = conn.query_row(
            "SELECT csv_write_row(?1)",
            params![r#"["a,b","say \"hi\"","line\nbreak",null,3,true]"#],
            |row| row.get(0),
        )?;
        assert_eq!(mixed, "\"a,b\",\"say \"\"hi\"\"\",\"line\nbreak\",,3,true");
        assert!(!mixed.ends_with('\n'));

        let empty: String = conn.query_row("SELECT csv_write_row('[]')", [], |row| row.get(0))?;
        assert_eq!(empty, "");

        assert!(conn
            .query_row("SELECT csv_write_row('not json')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn csv_write_rows_joins_rows_with_newlines() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_write_rows(?1)",
            params![r#"[["a","b"],["c,d","e"],["x"]]"#],
            |row| row.get(0),
        )?;
        assert_eq!(out, "a,b\n\"c,d\",e\nx");

        let empty: String = conn.query_row("SELECT csv_write_rows('[]')", [], |row| row.get(0))?;
        assert_eq!(empty, "");
        Ok(())
    }

    #[test]
    fn csv_write_table_uses_first_object_key_order() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_write_table(?1)",
            params![r#"[{"b":1,"a":"x,y"},{"a":"z"},{"b":null,"c":true}]"#],
            |row| row.get(0),
        )?;
        // Header order follows the source order of the first object (b, a);
        // "c" is not part of the header and is ignored.
        assert_eq!(out, "b,a\n1,\"x,y\"\n,z\n,");

        let empty: String = conn.query_row("SELECT csv_write_table('[]')", [], |row| row.get(0))?;
        assert_eq!(empty, "");
        Ok(())
    }

    #[test]
    fn csv_append_row_keeps_existing_text() -> rusqlite::Result<()> {
        let conn = db()?;
        let added: String = conn.query_row(
            "SELECT csv_append_row(?1, ?2)",
            params!["a,b", r#"["1","2"]"#],
            |row| row.get(0),
        )?;
        assert_eq!(added, "a,b\n1,2");

        let after_newline: String = conn.query_row(
            "SELECT csv_append_row(?1, ?2)",
            params!["a,b\n", r#"["1,5","x"]"#],
            |row| row.get(0),
        )?;
        assert_eq!(after_newline, "a,b\n\"1,5\",x");

        let only_row: String = conn.query_row(
            "SELECT csv_append_row('', ?1)",
            params![r#"["x"]"#],
            |row| row.get(0),
        )?;
        assert_eq!(only_row, "x");
        Ok(())
    }

    #[test]
    fn csv_normalize_requotes_and_fits_header_width() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_normalize(?1)",
            params!["a,b,c\n1,2\n3,4,5,6\nx,\"y\nz\",\"q\"\n"],
            |row| row.get(0),
        )?;
        assert_eq!(out, "a,b,c\n1,2,\n3,4,5\nx,\"y\nz\",q");

        let empty: String = conn.query_row("SELECT csv_normalize('')", [], |row| row.get(0))?;
        assert_eq!(empty, "");
        Ok(())
    }

    #[test]
    fn csv_transpose_swaps_rows_and_columns() -> rusqlite::Result<()> {
        let conn = db()?;
        let square: String =
            conn.query_row("SELECT csv_transpose(?1)", params!["a,b,c\n1,2,3"], |row| {
                row.get(0)
            })?;
        assert_eq!(square, "a,1\nb,2\nc,3");

        let ragged: String =
            conn.query_row("SELECT csv_transpose(?1)", params!["a,b\n1"], |row| {
                row.get(0)
            })?;
        assert_eq!(ragged, "a,1\nb,");

        let empty: String = conn.query_row("SELECT csv_transpose('')", [], |row| row.get(0))?;
        assert_eq!(empty, "");
        Ok(())
    }

    #[test]
    fn csv_select_columns_picks_by_header_name() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_select_columns(?1, ?2)",
            params!["name,age,city\nAlice,30,Tokyo\nBob,25,Osaka", "city, name"],
            |row| row.get(0),
        )?;
        assert_eq!(out, "city,name\nTokyo,Alice\nOsaka,Bob");

        let unknown: String = conn.query_row(
            "SELECT csv_select_columns(?1, ?2)",
            params!["name,age\nAlice,30", "missing,age"],
            |row| row.get(0),
        )?;
        assert_eq!(unknown, "age\n30");

        let none: String =
            conn.query_row("SELECT csv_select_columns('a,b', 'zzz')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(none, "");
        Ok(())
    }

    #[test]
    fn csv_write_functions_cover_edge_cases() -> rusqlite::Result<()> {
        let conn = db()?;

        // Empty arrays produce empty documents for every writer.
        for sql in [
            "SELECT csv_write_row('[]')",
            "SELECT csv_write_rows('[]')",
            "SELECT csv_write_table('[]')",
        ] {
            let out: String = conn.query_row(sql, [], |row| row.get(0))?;
            assert_eq!(out, "", "{sql}");
        }

        // Nested values are rendered as JSON text and re-quoted as needed.
        let nested: String = conn.query_row(
            "SELECT csv_write_row(?1)",
            params![r#"["日本語","a,b",[1,2],{"k":"v"},null]"#],
            |row| row.get(0),
        )?;
        assert_eq!(
            nested,
            "日本語,\"a,b\",\"[1,2]\",\"{\"\"k\"\":\"\"v\"\"}\","
        );

        // Ragged rows are written as-is (no padding in csv_write_rows).
        let ragged: String = conn.query_row(
            "SELECT csv_write_rows(?1)",
            params![r#"[["a"],["b","c"]]"#],
            |row| row.get(0),
        )?;
        assert_eq!(ragged, "a\nb,c");

        // Invalid JSON is an error, never a panic.
        assert!(conn
            .query_row("SELECT csv_write_table('not json')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        assert!(conn
            .query_row("SELECT csv_write_rows('[1]')", [], |row| row
                .get::<_, String>(0))
            .is_err());

        // A single-key first object is trivially ordered.
        let single: String = conn.query_row(
            "SELECT csv_write_table(?1)",
            params![r#"[{"only":1},{"only":2}]"#],
            |row| row.get(0),
        )?;
        assert_eq!(single, "only\n1\n2");
        Ok(())
    }

    #[test]
    fn csv_normalize_and_transpose_handle_unicode_and_quotes() -> rusqlite::Result<()> {
        let conn = db()?;
        let normalized: String = conn.query_row(
            "SELECT csv_normalize(?1)",
            params!["名前,都市,\"メモ\"\n太郎,東京,\"a,b\"\n\"花,子\",大阪,\"改行\nあり\""],
            |row| row.get(0),
        )?;
        assert_eq!(
            normalized,
            "名前,都市,メモ\n太郎,東京,\"a,b\"\n\"花,子\",大阪,\"改行\nあり\""
        );

        let transposed: String = conn.query_row(
            "SELECT csv_transpose(?1)",
            params!["a,b\n\"x\ny\""],
            |row| row.get(0),
        )?;
        assert_eq!(transposed, "a,\"x\ny\"\nb,");
        Ok(())
    }
}
