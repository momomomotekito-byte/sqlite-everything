//! Extra parsers for small textual formats: key/value lists, URL queries,
//! cookies, HTTP header lines, logfmt lines, byte sizes and booleans.
//!
//! Structured parsers return compact JSON. Object parsers map keys to string
//! values; the list helpers (parse_argv, parse_tsv, parse_jsonl) return JSON
//! arrays. parse_http_header returns "name|value" instead. Malformed or
//! missing input yields NULL rather than an error, so the functions are safe
//! to apply to untrusted columns.
//!
//! Duplicate keys: every object-returning parser keeps the last occurrence
//! (a plain map insert), never an array. Percent-decoded values are decoded
//! lossily (invalid UTF-8 becomes U+FFFD).
//!
//! Scalar functions: parse_kv, parse_query, parse_cookie, parse_http_header,
//! parse_logfmt, parse_bytes, parse_size_human, parse_bool.
//! Collection helpers: parse_headers, parse_env, parse_argv, parse_tsv,
//! parse_jsonl.

use crate::util::flags;
use percent_encoding::percent_decode_str;
use rusqlite::{functions::Context, types::Value as SqlValue, Connection, Result};
use serde_json::{Map, Value};
use std::borrow::Cow;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("parse_kv", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_kv(&text)))
    })?;
    db.create_scalar_function("parse_query", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_query(&text)))
    })?;
    db.create_scalar_function("parse_cookie", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_cookie(&text)))
    })?;
    db.create_scalar_function("parse_http_header", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_http_header(&text)))
    })?;
    db.create_scalar_function("parse_logfmt", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_logfmt(&text)))
    })?;
    db.create_scalar_function("parse_bytes", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_bytes(&text)))
    })?;
    db.create_scalar_function("parse_size_human", 1, flags(), |ctx| {
        Ok(int_arg(ctx).and_then(parse_size_human))
    })?;
    db.create_scalar_function("parse_bool", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_bool(&text)))
    })?;
    db.create_scalar_function("parse_headers", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_headers(&text)))
    })?;
    db.create_scalar_function("parse_env", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_env(&text)))
    })?;
    db.create_scalar_function("parse_argv", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_argv(&text)))
    })?;
    db.create_scalar_function("parse_tsv", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_tsv(&text)))
    })?;
    db.create_scalar_function("parse_jsonl", 1, flags(), |ctx| {
        Ok(text_arg(ctx).and_then(|text| parse_jsonl(&text)))
    })?;
    Ok(())
}

/// Reads the first argument as text: TEXT is used as-is, INTEGER and REAL
/// are converted to their text form. NULL and BLOB yield NULL output.
fn text_arg(ctx: &Context<'_>) -> Option<String> {
    match ctx.get::<Option<SqlValue>>(0).ok()? {
        Some(SqlValue::Text(text)) => Some(text),
        Some(SqlValue::Integer(n)) => Some(n.to_string()),
        Some(SqlValue::Real(x)) => Some(x.to_string()),
        Some(SqlValue::Blob(_)) | Some(SqlValue::Null) | None => None,
    }
}

/// Reads the first argument as an integer: INTEGER as-is, integral TEXT is
/// parsed and REAL is truncated when it fits into i64. NULL, BLOB and
/// non-numeric text yield NULL.
fn int_arg(ctx: &Context<'_>) -> Option<i64> {
    match ctx.get::<Option<SqlValue>>(0).ok()? {
        Some(SqlValue::Integer(n)) => Some(n),
        Some(SqlValue::Real(x)) if x.is_finite() && x >= i64::MIN as f64 && x < i64::MAX as f64 => {
            Some(x as i64)
        }
        Some(SqlValue::Text(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Serializes an object map into compact JSON text. `Map` is serialized
/// directly (it is already a JSON object) instead of wrapping it in a
/// `Value::Object` first.
fn to_json(map: Map<String, Value>) -> Option<String> {
    serde_json::to_string(&map).ok()
}

/// Parses "a=1;b=2" or "a=1&b=2" into a JSON object with string values.
/// Entries without '=' become keys with an empty value and empty keys are
/// skipped. Surrounding whitespace of keys and values is trimmed. Duplicate
/// keys keep the last value. Returns NULL when nothing could be parsed.
fn parse_kv(text: &str) -> Option<String> {
    let mut map = Map::new();
    for entry in text.split(|c| c == ';' || c == '&') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (key, value) = match entry.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (entry, ""),
        };
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_string(), Value::String(value.to_string()));
    }
    if map.is_empty() {
        None
    } else {
        to_json(map)
    }
}

/// Parses a URL query string into a JSON object. A leading '?' and any
/// fragment after '#' are ignored, and a full URL is accepted as well (a URL
/// without '?' has no query). Keys and values are percent-decoded and '+'
/// becomes a space; '&' is the only separator. Pairs without '=' get an
/// empty value, empty keys are skipped and duplicate keys keep the last
/// value. An empty query yields "{}".
fn parse_query(text: &str) -> Option<String> {
    let without_fragment = match text.split_once('#') {
        Some((head, _)) => head,
        None => text,
    };
    let query = match without_fragment.split_once('?') {
        Some((_, rest)) => rest,
        None if without_fragment.contains("://") => "",
        None => without_fragment,
    };
    let mut map = Map::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = decode_component(raw_key);
        if key.is_empty() {
            continue;
        }
        map.insert(key, Value::String(decode_component(raw_value)));
    }
    to_json(map)
}

/// Percent-decodes one query component, treating '+' as a space. Invalid
/// UTF-8 is replaced with U+FFFD and malformed escapes are kept verbatim.
fn decode_component(raw: &str) -> String {
    // '+' becomes a space before percent decoding, so that "%2B" still
    // decodes to a literal '+' afterwards.
    let spaced: Cow<'_, str> = if raw.contains('+') {
        Cow::Owned(raw.replace('+', " "))
    } else {
        Cow::Borrowed(raw)
    };
    // No escape left: `into_owned` returns the rewritten buffer as-is (no
    // second copy) or copies the borrowed input once, which the caller needs
    // anyway. With escapes, the decode already produces an owned buffer.
    if !spaced.contains('%') {
        return spaced.into_owned();
    }
    percent_decode_str(&spaced).decode_utf8_lossy().into_owned()
}

/// Parses a Cookie header ("a=1; b=2") into a JSON object. One pair of
/// surrounding double quotes is removed from each value. Entries without
/// '=' become keys with an empty value and duplicate keys keep the last
/// value. Returns NULL when no cookie could be parsed.
fn parse_cookie(text: &str) -> Option<String> {
    let mut map = Map::new();
    for part in text.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = match part.split_once('=') {
            Some((key, value)) => (key.trim(), unquote(value.trim())),
            None => (part, ""),
        };
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_string(), Value::String(value.to_string()));
    }
    if map.is_empty() {
        None
    } else {
        to_json(map)
    }
}

/// Removes one pair of surrounding double quotes, if present.
fn unquote(value: &str) -> &str {
    match value
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
    {
        Some(inner) => inner,
        None => value,
    }
}

/// Splits an HTTP header line into "name|value". The name is trimmed and the
/// value has surrounding whitespace (including CR/LF) removed while inner
/// spacing is preserved. Returns NULL when the line has no colon or no name.
fn parse_http_header(line: &str) -> Option<String> {
    let (name, value) = line.split_once(':')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();
    let mut out = String::with_capacity(name.len() + 1 + value.len());
    out.push_str(name);
    out.push('|');
    out.push_str(value);
    Some(out)
}

/// Parses a logfmt line ("level=info msg=\"hello world\"") into a JSON
/// object with string values. Double-quoted values may contain spaces and
/// the escapes \" \\ \n \t \r; unknown escapes keep the backslash. Tokens
/// without '=' are skipped, duplicate keys keep the last value and an empty
/// or unparseable line yields NULL.
fn parse_logfmt(line: &str) -> Option<String> {
    let mut map = Map::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &line[key_start..i];
        if i >= bytes.len() || bytes[i] != b'=' {
            // Not a key=value token: skip it and continue with the rest.
            continue;
        }
        i += 1;
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut out = String::new();
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' if i + 1 < bytes.len() => {
                        let escaped = bytes[i + 1];
                        match escaped {
                            b'"' => {
                                out.push('"');
                                i += 2;
                            }
                            b'\\' => {
                                out.push('\\');
                                i += 2;
                            }
                            b'n' => {
                                out.push('\n');
                                i += 2;
                            }
                            b't' => {
                                out.push('\t');
                                i += 2;
                            }
                            b'r' => {
                                out.push('\r');
                                i += 2;
                            }
                            _ => {
                                out.push('\\');
                                i += 1;
                            }
                        }
                    }
                    b'"' => {
                        i += 1;
                        break;
                    }
                    b'\\' => {
                        // Trailing backslash at the end of the line: keep it.
                        out.push('\\');
                        i += 1;
                    }
                    _ => {
                        // Copy the run up to the next quote or escape at once.
                        // The delimiters are ASCII, so they never fall inside
                        // a multi-byte UTF-8 character and the slice is valid.
                        let start = i;
                        while i < bytes.len() && bytes[i] != b'\\' && bytes[i] != b'"' {
                            i += 1;
                        }
                        out.push_str(&line[start..i]);
                    }
                }
            }
            out
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            line[start..i].to_string()
        };
        if !key.is_empty() {
            map.insert(key.to_string(), Value::String(value));
        }
    }
    if map.is_empty() {
        None
    } else {
        to_json(map)
    }
}

/// Splits a size string into its numeric prefix and unit suffix. The prefix
/// may carry a sign, a decimal point and an exponent ("1e9", "1.5e3KB"), so
/// an 'e' only starts an exponent when digits follow it.
fn split_size(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    if i < len && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut seen_digit = false;
    while i < len && bytes[i].is_ascii_digit() {
        i += 1;
        seen_digit = true;
    }
    if i < len && bytes[i] == b'.' {
        i += 1;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
            seen_digit = true;
        }
    }
    if seen_digit && i < len && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < len && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < len && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }
    text.split_at(i)
}

/// Parses a human-readable size into bytes. Decimal suffixes (KB, MB, GB,
/// TB, PB) use powers of 1000 while binary suffixes (KiB, MiB, GiB, TiB,
/// PiB) use powers of 1024; a bare number means bytes. Matching ignores
/// case and whitespace between number and unit, exponents are accepted
/// ("1e9"), and negative, non-finite or overflowing input returns NULL.
fn parse_bytes(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (number, unit) = split_size(text);
    let value: f64 = number.trim().parse().ok()?;
    // Match the unit by bytes, case-insensitively, without allocating a
    // lowercase copy. `| 0x20` is the ASCII lowercase of each byte and any
    // non-ASCII byte stays >= 0x80, so it can never equal a wanted letter.
    let unit = unit.trim().as_bytes();
    let multiplier = match unit.len() {
        0 => 1.0,
        1 => match unit[0] | 0x20 {
            b'b' => 1.0,
            b'k' => 1_000.0,
            b'm' => 1_000_000.0,
            b'g' => 1_000_000_000.0,
            b't' => 1_000_000_000_000.0,
            b'p' => 1_000_000_000_000_000.0,
            _ => return None,
        },
        2 => match (unit[0] | 0x20, unit[1] | 0x20) {
            (b'k', b'b') => 1_000.0,
            (b'm', b'b') => 1_000_000.0,
            (b'g', b'b') => 1_000_000_000.0,
            (b't', b'b') => 1_000_000_000_000.0,
            (b'p', b'b') => 1_000_000_000_000_000.0,
            (b'k', b'i') => 1024.0,
            (b'm', b'i') => 1024.0 * 1024.0,
            (b'g', b'i') => 1024.0 * 1024.0 * 1024.0,
            (b't', b'i') => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            (b'p', b'i') => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
            _ => return None,
        },
        3 => match (unit[0] | 0x20, unit[1] | 0x20, unit[2] | 0x20) {
            (b'k', b'i', b'b') => 1024.0,
            (b'm', b'i', b'b') => 1024.0 * 1024.0,
            (b'g', b'i', b'b') => 1024.0 * 1024.0 * 1024.0,
            (b't', b'i', b'b') => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            (b'p', b'i', b'b') => 1024.0 * 1024.0 * 1024.0 * 1024.0 * 1024.0,
            _ => return None,
        },
        4 if unit.eq_ignore_ascii_case(b"byte") => 1.0,
        5 if unit.eq_ignore_ascii_case(b"bytes") => 1.0,
        _ => return None,
    };
    let bytes = value * multiplier;
    if !bytes.is_finite() || bytes < 0.0 || bytes >= i64::MAX as f64 {
        return None;
    }
    Some(bytes.round() as i64)
}

/// Formats a byte count with binary (1024-based) units, e.g. 1572864 ->
/// "1.5 MB". At most two decimals are shown, trailing zeros are trimmed and
/// a value that rounds up to 1024 is promoted to the next unit (1048575 ->
/// "1 MB"). Negative input yields NULL.
fn parse_size_human(n: i64) -> Option<String> {
    if n < 0 {
        return None;
    }
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = n as f64;
    let mut unit = 0;
    while unit + 1 < UNITS.len() && (value * 100.0).round() / 100.0 >= 1024.0 {
        value /= 1024.0;
        unit += 1;
    }
    // "{:.2}" always contains a '.', so trimming trailing zeros stops at the
    // dot and never eats zeros of the integer part.
    let mut text = format!("{:.2}", value);
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text.reserve(1 + UNITS[unit].len());
    text.push(' ');
    text.push_str(UNITS[unit]);
    Some(text)
}

/// Normalizes common boolean spellings: true/t/1/yes/y/on -> 1,
/// false/f/0/no/n/off -> 0, anything else -> NULL. Matching ignores case and
/// surrounding whitespace.
fn parse_bool(text: &str) -> Option<i64> {
    // Match on the bytes directly: no lowercase copy is allocated and the
    // length decides everything except "true"/"false" up front.
    let t = text.trim().as_bytes();
    match t.len() {
        1 => match t[0] {
            b'1' | b't' | b'T' | b'y' | b'Y' => Some(1),
            b'0' | b'f' | b'F' | b'n' | b'N' => Some(0),
            _ => None,
        },
        2 => match (t[0] | 0x20, t[1] | 0x20) {
            (b'o', b'n') => Some(1),
            (b'n', b'o') => Some(0),
            _ => None,
        },
        3 => match (t[0] | 0x20, t[1] | 0x20, t[2] | 0x20) {
            (b'y', b'e', b's') => Some(1),
            (b'o', b'f', b'f') => Some(0),
            _ => None,
        },
        4 if t.eq_ignore_ascii_case(b"true") => Some(1),
        5 if t.eq_ignore_ascii_case(b"false") => Some(0),
        _ => None,
    }
}

/// Parses a block of HTTP header lines into a JSON object. Each line is
/// "name: value"; names and values are trimmed, blank lines are skipped and
/// a line starting with space or tab is folded into the previous value.
/// Lines without a colon or a name are ignored, duplicate names keep the
/// last value. Returns NULL when no header could be parsed.
fn parse_headers(text: &str) -> Option<String> {
    let mut map = Map::new();
    // Borrowed from `text`: the map owns its keys, so keeping a second copy of
    // the last name here would be a wasted allocation per header line.
    let mut last_key: Option<&str> = None;
    for line in text.lines() {
        // Blank lines need no special case: an empty line has no colon and is
        // ignored below, and a whitespace-only line folds an empty
        // continuation, which is a no-op.
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(key) = last_key {
                if let Some(Value::String(prev)) = map.get_mut(key) {
                    let continuation = line.trim();
                    if !continuation.is_empty() {
                        if !prev.is_empty() {
                            prev.push(' ');
                        }
                        prev.push_str(continuation);
                    }
                }
            }
            continue;
        }
        let (name, value) = match line.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        map.insert(name.to_string(), Value::String(value.trim().to_string()));
        last_key = Some(name);
    }
    if map.is_empty() {
        None
    } else {
        to_json(map)
    }
}

/// Parses dotenv-style "KEY=VALUE" lines into a JSON object. Blank lines and
/// lines starting with '#' are skipped, a leading "export " is ignored and
/// one pair of surrounding single or double quotes is removed from values
/// (double-quoted values also unescape \n \t \r \" \\). Inline comments are
/// kept as part of unquoted values, duplicate keys keep the last value.
/// Returns NULL when no entry could be parsed.
fn parse_env(text: &str) -> Option<String> {
    let mut map = Map::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let (key, value) = match line.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_string(), Value::String(unquote_env(value.trim())));
    }
    if map.is_empty() {
        None
    } else {
        to_json(map)
    }
}

/// Removes one pair of surrounding quotes from an env value and expands
/// escapes inside double quotes.
fn unquote_env(value: &str) -> String {
    if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        inner.to_string()
    } else if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        unescape_double(inner)
    } else {
        value.to_string()
    }
}

/// Expands \n \t \r \" \\ inside a double-quoted string; unknown escapes
/// keep the backslash.
fn unescape_double(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Splits a command line into a JSON array of arguments, shell-style.
/// Whitespace separates arguments, single quotes are literal, double quotes
/// group text and a backslash escapes the next character (inside double
/// quotes only \" and \\ are special). Empty quotes produce an empty
/// argument, an unterminated quote consumes the rest and empty input yields
/// "[]".
fn parse_argv(text: &str) -> Option<String> {
    // Fast path: with no quotes or escapes every whitespace-separated run is
    // one argument, borrowed straight from the input.
    if !text
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'\'' | b'"' | b'\\'))
    {
        let args: Vec<&str> = text.split_whitespace().collect();
        return serde_json::to_string(&args).ok();
    }
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_arg = true;
                for n in chars.by_ref() {
                    if n == '\'' {
                        break;
                    }
                    current.push(n);
                }
            }
            '"' => {
                in_arg = true;
                while let Some(n) = chars.next() {
                    match n {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('"') => current.push('"'),
                            Some('\\') => current.push('\\'),
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                            }
                            None => current.push('\\'),
                        },
                        _ => current.push(n),
                    }
                }
            }
            '\\' => {
                in_arg = true;
                if let Some(n) = chars.next() {
                    current.push(n);
                }
            }
            c if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            _ => {
                in_arg = true;
                current.push(c);
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    serde_json::to_string(&args).ok()
}

/// Splits one TSV line into a JSON array. Fields are kept verbatim,
/// including empty ones; a trailing CR/LF is ignored and empty input yields
/// "[]".
fn parse_tsv(line: &str) -> Option<String> {
    let line = line.trim_end_matches(|c| c == '\r' || c == '\n');
    if line.is_empty() {
        return Some("[]".to_string());
    }
    // Borrow the fields: serializing &str directly avoids one String per
    // field, and a Vec<&str> serializes to the same JSON array.
    let fields: Vec<&str> = line.split('\t').collect();
    serde_json::to_string(&fields).ok()
}

/// Parses JSON Lines text into a JSON array, one element per non-blank
/// line. Blank lines are skipped, empty input yields "[]" and any invalid
/// line makes the whole result NULL (no silent data loss).
fn parse_jsonl(text: &str) -> Option<String> {
    let mut items = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).ok()?;
        items.push(value);
    }
    serde_json::to_string(&items).ok()
}

#[cfg(test)]
mod tests {
    use super::register;
    use rusqlite::Connection;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn key_value_pairs() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "select parse_kv('a=1;b=2')")?.as_deref(),
            Some(r#"{"a":"1","b":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('x=1&y=hello world')")?.as_deref(),
            Some(r#"{"x":"1","y":"hello world"}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv(' a = 1 ; b = 2 ')")?.as_deref(),
            Some(r#"{"a":"1","b":"2"}"#)
        );
        assert_eq!(text(&db, "select parse_kv('')")?, None);
        assert_eq!(text(&db, "select parse_kv(null)")?, None);
        Ok(())
    }

    #[test]
    fn url_queries_are_decoded() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "select parse_query('?name=hello%20world&tag=a%26b')")?.as_deref(),
            Some(r#"{"name":"hello world","tag":"a&b"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('q=rust+sqlite')")?.as_deref(),
            Some(r#"{"q":"rust sqlite"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('https://x.test/p?a=1#frag')")?.as_deref(),
            Some(r#"{"a":"1"}"#)
        );
        assert_eq!(text(&db, "select parse_query('')")?.as_deref(), Some("{}"));
        Ok(())
    }

    #[test]
    fn cookie_header() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "select parse_cookie('a=1; b=2')")?.as_deref(),
            Some(r#"{"a":"1","b":"2"}"#)
        );
        assert_eq!(
            text(
                &db,
                "select parse_cookie('session=\"abc def\"; theme=dark')"
            )?
            .as_deref(),
            Some(r#"{"session":"abc def","theme":"dark"}"#)
        );
        assert_eq!(text(&db, "select parse_cookie('')")?, None);
        Ok(())
    }

    #[test]
    fn http_header_lines() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                "select parse_http_header('Content-Type: application/json')"
            )?
            .as_deref(),
            Some("Content-Type|application/json")
        );
        assert_eq!(
            text(&db, "select parse_http_header('X-Trace:  a:b:c ')")?.as_deref(),
            Some("X-Trace|a:b:c")
        );
        assert_eq!(
            text(&db, "select parse_http_header('no colon here')")?,
            None
        );
        assert_eq!(text(&db, "select parse_http_header(': value')")?, None);
        Ok(())
    }

    #[test]
    fn logfmt_lines() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"select parse_logfmt('level=info msg="hello world" user=alice')"#
            )?
            .as_deref(),
            Some(r#"{"level":"info","msg":"hello world","user":"alice"}"#)
        );
        assert_eq!(
            text(&db, r#"select parse_logfmt('quoted="a\"b" plain=x')"#)?.as_deref(),
            Some(r#"{"plain":"x","quoted":"a\"b"}"#)
        );
        assert_eq!(text(&db, "select parse_logfmt('')")?, None);
        assert_eq!(text(&db, "select parse_logfmt('just words')")?, None);
        Ok(())
    }

    #[test]
    fn byte_sizes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "select parse_bytes('10MB')")?, Some(10_000_000));
        assert_eq!(
            int(&db, "select parse_bytes('1.5GiB')")?,
            Some(1_610_612_736)
        );
        assert_eq!(int(&db, "select parse_bytes('512KB')")?, Some(512_000));
        assert_eq!(int(&db, "select parse_bytes('100')")?, Some(100));
        assert_eq!(int(&db, "select parse_bytes('nope')")?, None);
        assert_eq!(int(&db, "select parse_bytes('-5KB')")?, None);
        assert_eq!(
            text(&db, "select parse_size_human(1572864)")?.as_deref(),
            Some("1.5 MB")
        );
        assert_eq!(
            text(&db, "select parse_size_human(0)")?.as_deref(),
            Some("0 B")
        );
        assert_eq!(text(&db, "select parse_size_human(-1)")?, None);
        assert_eq!(text(&db, "select parse_size_human(null)")?, None);
        Ok(())
    }

    #[test]
    fn boolean_spellings() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "select parse_bool('YES')")?, Some(1));
        assert_eq!(int(&db, "select parse_bool('on')")?, Some(1));
        assert_eq!(int(&db, "select parse_bool('0')")?, Some(0));
        assert_eq!(int(&db, "select parse_bool('off')")?, Some(0));
        assert_eq!(int(&db, "select parse_bool(' maybe ')")?, None);
        assert_eq!(int(&db, "select parse_bool(null)")?, None);
        Ok(())
    }

    #[test]
    fn duplicate_keys_keep_the_last_value() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "select parse_query('a=1&a=2&b')")?.as_deref(),
            Some(r#"{"a":"2","b":""}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('k=v;k=w')")?.as_deref(),
            Some(r#"{"k":"w"}"#)
        );
        assert_eq!(
            text(&db, "select parse_cookie('a=1; a=2')")?.as_deref(),
            Some(r#"{"a":"2"}"#)
        );
        Ok(())
    }

    #[test]
    fn numeric_arguments_are_accepted() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "select parse_bool(1)")?, Some(1));
        assert_eq!(int(&db, "select parse_bool(0.0)")?, Some(0));
        assert_eq!(
            text(&db, "select parse_kv(42)")?.as_deref(),
            Some(r#"{"42":""}"#)
        );
        assert_eq!(
            text(&db, "select parse_size_human('1572864')")?.as_deref(),
            Some("1.5 MB")
        );
        Ok(())
    }

    #[test]
    fn byte_size_edge_cases() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "select parse_bytes('10 MB')")?, Some(10_000_000));
        assert_eq!(int(&db, "select parse_bytes('1e9')")?, Some(1_000_000_000));
        assert_eq!(int(&db, "select parse_bytes('1e3KB')")?, Some(1_000_000));
        assert_eq!(int(&db, "select parse_bytes('2GiB')")?, Some(2_147_483_648));
        assert_eq!(int(&db, "select parse_bytes('0.5kb')")?, Some(500));
        assert_eq!(
            int(&db, "select parse_bytes('999999999999999999999')")?,
            None
        );
        assert_eq!(int(&db, "select parse_bytes('10 ZB')")?, None);
        Ok(())
    }

    #[test]
    fn human_size_rounding() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "select parse_size_human(1048575)")?.as_deref(),
            Some("1 MB")
        );
        assert_eq!(
            text(&db, "select parse_size_human(1023)")?.as_deref(),
            Some("1023 B")
        );
        assert_eq!(
            text(&db, "select parse_size_human(1536)")?.as_deref(),
            Some("1.5 KB")
        );
        Ok(())
    }

    #[test]
    fn header_blocks() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                "select parse_headers('Content-Type: text/html\r\nX-Test:  a b \n folded')"
            )?
            .as_deref(),
            Some(r#"{"Content-Type":"text/html","X-Test":"a b folded"}"#)
        );
        assert_eq!(text(&db, "select parse_headers('')")?, None);
        Ok(())
    }

    #[test]
    fn env_files() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                "select parse_env('A=1\n# comment\nexport B = ''x y''\nC=plain')"
            )?
            .as_deref(),
            Some(r#"{"A":"1","B":"x y","C":"plain"}"#)
        );
        assert_eq!(
            text(&db, "select parse_env('K=\"a\\nb\"')")?.as_deref(),
            Some(r#"{"K":"a\nb"}"#)
        );
        assert_eq!(text(&db, "select parse_env('# only comment')")?, None);
        Ok(())
    }

    #[test]
    fn argv_tsv_jsonl() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"select parse_argv('a "b c" d\ e')"#)?.as_deref(),
            Some(r#"["a","b c","d e"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a ''b c''')")?.as_deref(),
            Some(r#"["a","b c"]"#)
        );
        assert_eq!(text(&db, "select parse_argv('')")?.as_deref(), Some("[]"));
        assert_eq!(
            text(&db, "select parse_tsv('a\tb\t')")?.as_deref(),
            Some(r#"["a","b",""]"#)
        );
        assert_eq!(
            text(&db, "select parse_jsonl('{\"a\":1}\n{\"b\":[2]}')")?.as_deref(),
            Some(r#"[{"a":1},{"b":[2]}]"#)
        );
        assert_eq!(text(&db, "select parse_jsonl('{oops}')")?, None);
        Ok(())
    }

    #[test]
    fn edge_cases() -> rusqlite::Result<()> {
        let db = setup()?;

        // key/value lists: duplicate keys, empty keys, '=' inside a value,
        // quoted values and a huge value.
        assert_eq!(
            text(&db, "select parse_kv('a=1;a=2;b=3')")?.as_deref(),
            Some(r#"{"a":"2","b":"3"}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('=x; a=1')")?.as_deref(),
            Some(r#"{"a":"1"}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('k=v=w')")?.as_deref(),
            Some(r#"{"k":"v=w"}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('a; b=')")?.as_deref(),
            Some(r#"{"a":"","b":""}"#)
        );
        assert_eq!(
            text(&db, "select parse_kv('k=\"a b\"')")?.as_deref(),
            Some(r#"{"k":"\"a b\""}"#)
        );
        let huge = "v".repeat(10_000);
        let expected = format!("{{\"k\":\"{huge}\"}}");
        assert_eq!(
            text(&db, &format!("select parse_kv('k={huge}')"))?.as_deref(),
            Some(expected.as_str())
        );

        // queries: '+' is a space, "%2B" stays '+', malformed escapes are
        // kept, invalid UTF-8 becomes U+FFFD, keys collide after decoding.
        assert_eq!(
            text(&db, "select parse_query('a=%2B+%20')")?.as_deref(),
            Some(r#"{"a":"+  "}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=%FF')")?.as_deref(),
            Some("{\"a\":\"\u{FFFD}\"}")
        );
        assert_eq!(
            text(&db, "select parse_query('a=%zz')")?.as_deref(),
            Some(r#"{"a":"%zz"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=%')")?.as_deref(),
            Some(r#"{"a":"%"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=1&a=2&b')")?.as_deref(),
            Some(r#"{"a":"2","b":""}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=x=y')")?.as_deref(),
            Some(r#"{"a":"x=y"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('https://x/p#f?q=1')")?.as_deref(),
            Some("{}")
        );
        assert_eq!(
            text(&db, "select parse_query('?=1&a=2')")?.as_deref(),
            Some(r#"{"a":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=1&%61=2')")?.as_deref(),
            Some(r#"{"a":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_query('a=日本語')")?.as_deref(),
            Some(r#"{"a":"日本語"}"#)
        );

        // cookies: quoted values, an unmatched quote, duplicates.
        assert_eq!(
            text(&db, "select parse_cookie('a=\"b c\"; d=e')")?.as_deref(),
            Some(r#"{"a":"b c","d":"e"}"#)
        );
        assert_eq!(
            text(&db, "select parse_cookie('a=\"unterminated')")?.as_deref(),
            Some(r#"{"a":"\"unterminated"}"#)
        );
        assert_eq!(
            text(&db, "select parse_cookie('a=\"x\"; a=y')")?.as_deref(),
            Some(r#"{"a":"y"}"#)
        );
        assert_eq!(
            text(&db, "select parse_cookie('k; =v; b=2')")?.as_deref(),
            Some(r#"{"b":"2","k":""}"#)
        );
        assert_eq!(
            text(&db, "select parse_cookie('a=\"\"')")?.as_deref(),
            Some(r#"{"a":""}"#)
        );

        // header lines: colon inside the value, empty name, empty value.
        assert_eq!(
            text(&db, "select parse_http_header('X: a:b:c')")?.as_deref(),
            Some("X|a:b:c")
        );
        assert_eq!(text(&db, "select parse_http_header(': v')")?, None);
        assert_eq!(
            text(&db, "select parse_http_header('A: ')")?.as_deref(),
            Some("A|")
        );
        assert_eq!(
            text(&db, "select parse_http_header('Ä: ö')")?.as_deref(),
            Some("Ä|ö")
        );

        // logfmt: escapes, unknown escapes, UTF-8 inside quotes, unterminated
        // quotes, a trailing backslash and duplicate keys.
        assert_eq!(
            text(&db, r#"select parse_logfmt('a="x\"y"')"#)?.as_deref(),
            Some(r#"{"a":"x\"y"}"#)
        );
        assert_eq!(
            text(&db, r#"select parse_logfmt('a="x\q"')"#)?.as_deref(),
            Some(r#"{"a":"x\\q"}"#)
        );
        assert_eq!(
            text(&db, r#"select parse_logfmt('k="a\nb"')"#)?.as_deref(),
            Some(r#"{"k":"a\nb"}"#)
        );
        assert_eq!(
            text(&db, "select parse_logfmt('msg=\"日本語\" x=1')")?.as_deref(),
            Some(r#"{"msg":"日本語","x":"1"}"#)
        );
        assert_eq!(
            text(&db, "select parse_logfmt('a=\"unterminated')")?.as_deref(),
            Some(r#"{"a":"unterminated"}"#)
        );
        assert_eq!(
            text(&db, r#"select parse_logfmt('a="trail\')"#)?.as_deref(),
            Some(r#"{"a":"trail\\"}"#)
        );
        assert_eq!(
            text(&db, "select parse_logfmt('a=1 a=2')")?.as_deref(),
            Some(r#"{"a":"2"}"#)
        );
        assert_eq!(text(&db, "select parse_logfmt('=x')")?, None);
        assert_eq!(
            text(&db, "select parse_logfmt('a==b')")?.as_deref(),
            Some(r#"{"a":"=b"}"#)
        );

        // byte sizes: exponents, binary and decimal suffixes, overflow,
        // negative values, non-finite values and unknown units.
        assert_eq!(int(&db, "select parse_bytes('1e3KB')")?, Some(1_000_000));
        assert_eq!(
            int(&db, "select parse_bytes('1.5GiB')")?,
            Some(1_610_612_736)
        );
        assert_eq!(int(&db, "select parse_bytes('2 bytes')")?, Some(2));
        assert_eq!(int(&db, "select parse_bytes('10 ZB')")?, None);
        assert_eq!(
            int(&db, "select parse_bytes('999999999999999999999')")?,
            None
        );
        assert_eq!(int(&db, "select parse_bytes('-5KB')")?, None);
        assert_eq!(int(&db, "select parse_bytes('1e-3KB')")?, Some(1));
        assert_eq!(int(&db, "select parse_bytes('10 mb')")?, Some(10_000_000));
        assert_eq!(int(&db, "select parse_bytes('1e309')")?, None);
        assert_eq!(int(&db, "select parse_bytes('0x10')")?, None);
        assert_eq!(int(&db, "select parse_bytes('10 MB ')")?, Some(10_000_000));
        assert_eq!(int(&db, "select parse_bytes(' 7 ')")?, Some(7));

        // human sizes: unit boundaries, promotion by rounding, max i64.
        assert_eq!(
            text(&db, "select parse_size_human(1024)")?.as_deref(),
            Some("1 KB")
        );
        assert_eq!(
            text(&db, "select parse_size_human(1048575)")?.as_deref(),
            Some("1 MB")
        );
        assert_eq!(
            text(&db, "select parse_size_human(1048576)")?.as_deref(),
            Some("1 MB")
        );
        assert_eq!(
            text(&db, "select parse_size_human(1000)")?.as_deref(),
            Some("1000 B")
        );
        assert_eq!(
            text(&db, "select parse_size_human(9223372036854775807)")?.as_deref(),
            Some("8192 PB")
        );

        // booleans: case-insensitive spellings and rejects.
        assert_eq!(int(&db, "select parse_bool('TRUE')")?, Some(1));
        assert_eq!(int(&db, "select parse_bool('False')")?, Some(0));
        assert_eq!(int(&db, "select parse_bool('y')")?, Some(1));
        assert_eq!(int(&db, "select parse_bool('n')")?, Some(0));
        assert_eq!(int(&db, "select parse_bool('2')")?, None);
        assert_eq!(int(&db, "select parse_bool('oui')")?, None);

        // header blocks: folding, duplicates, blank lines and CRLF.
        assert_eq!(
            text(&db, "select parse_headers('A: 1\nB: 2')")?.as_deref(),
            Some(r#"{"A":"1","B":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_headers('A: 1\n  more\nB: 2')")?.as_deref(),
            Some(r#"{"A":"1 more","B":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_headers('A: 1\nA: 2')")?.as_deref(),
            Some(r#"{"A":"2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_headers('A: 1\n\n  orphan')")?.as_deref(),
            Some(r#"{"A":"1 orphan"}"#)
        );
        assert_eq!(text(&db, "select parse_headers(': x')")?, None);
        assert_eq!(
            text(&db, "select parse_headers('A:\n B: 2')")?.as_deref(),
            Some(r#"{"A":"B: 2"}"#)
        );
        assert_eq!(
            text(&db, "select parse_headers('a: 1\nA: 2')")?.as_deref(),
            Some(r#"{"A":"2","a":"1"}"#)
        );

        // env files: export, quotes, escapes, inline comments, duplicates.
        assert_eq!(
            text(&db, "select parse_env('A=1\n# c\nexport B = 2\nC=x')")?.as_deref(),
            Some(r#"{"A":"1","B":"2","C":"x"}"#)
        );
        assert_eq!(
            text(&db, "select parse_env('K=\"a\\nb\"')")?.as_deref(),
            Some(r#"{"K":"a\nb"}"#)
        );
        assert_eq!(
            text(&db, "select parse_env('D=''x y''')")?.as_deref(),
            Some(r#"{"D":"x y"}"#)
        );
        assert_eq!(
            text(&db, "select parse_env('A=1 # comment')")?.as_deref(),
            Some(r#"{"A":"1 # comment"}"#)
        );
        assert_eq!(
            text(&db, "select parse_env('A=1\nA=2')")?.as_deref(),
            Some(r#"{"A":"2"}"#)
        );
        assert_eq!(text(&db, "select parse_env('=x')")?, None);
        assert_eq!(
            text(&db, "select parse_env('A=\"unterminated')")?.as_deref(),
            Some(r#"{"A":"\"unterminated"}"#)
        );

        // argv: quotes, escapes, empty quotes and a trailing backslash.
        assert_eq!(
            text(&db, "select parse_argv('a \"b c\" d')")?.as_deref(),
            Some(r#"["a","b c","d"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a ''b c''')")?.as_deref(),
            Some(r#"["a","b c"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a\\ b')")?.as_deref(),
            Some(r#"["a b"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('\"\"')")?.as_deref(),
            Some(r#"[""]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a\\')")?.as_deref(),
            Some(r#"["a"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a \"b')")?.as_deref(),
            Some(r#"["a","b"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('日本 語')")?.as_deref(),
            Some(r#"["日本","語"]"#)
        );
        assert_eq!(
            text(&db, "select parse_argv('a\\qb')")?.as_deref(),
            Some(r#"["aqb"]"#)
        );

        // TSV and JSON Lines.
        assert_eq!(
            text(&db, "select parse_tsv('a\tb\t')")?.as_deref(),
            Some(r#"["a","b",""]"#)
        );
        assert_eq!(
            text(&db, "select parse_tsv('a\t\tb')")?.as_deref(),
            Some(r#"["a","","b"]"#)
        );
        assert_eq!(text(&db, "select parse_tsv('')")?.as_deref(), Some("[]"));
        assert_eq!(
            text(&db, "select parse_tsv('\r\n')")?.as_deref(),
            Some("[]")
        );
        assert_eq!(text(&db, "select parse_jsonl('')")?.as_deref(), Some("[]"));
        assert_eq!(
            text(&db, "select parse_jsonl('{\"a\":1}\n{oops}\n{\"b\":2}')")?,
            None
        );
        assert_eq!(
            text(&db, "select parse_jsonl('{\"a\":1}\n\n{\"b\":[2]}')")?.as_deref(),
            Some(r#"[{"a":1},{"b":[2]}]"#)
        );
        Ok(())
    }
}
