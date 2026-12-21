//! Mustache-style text templates driven by a JSON object of variables.
//!
//! Placeholders are written either as `{{key}}` or as `${key}`; whitespace
//! inside the braces is ignored. Keys may walk into nested objects with dots,
//! so `{{user.name}}` reads `vars["user"]["name"]`. String values are inserted
//! verbatim, every other JSON value (numbers, booleans, null, arrays and
//! objects) is inserted in its compact JSON form. Keys that do not exist are
//! left in the text exactly as written.
//!
//! Only the first closing delimiter counts: `{{key}}` ends at the first `}}`
//! and `${key}` at the first `}`, so a closing delimiter split by whitespace
//! (`{{key} }`) is not recognized. Empty keys (`{{}}`, `${}`) are left
//! untouched, and a replacement value is never expanded a second time, even
//! when it contains placeholder syntax itself.
//!
//! A backslash escapes template syntax in literal text: `\{{`, `\${` and `\\`
//! are emitted as `{{`, `${` and `\`. `template_escape` produces such text.
//!
//! `template_render_strict` is the exception: it returns NULL as soon as one
//! placeholder cannot be resolved. Invalid JSON, a variables document that is
//! not an object, and NULL arguments also yield NULL instead of an error.
//! Non-text arguments are converted to text instead of failing.

use crate::util::flags;
use rusqlite::functions::Context;
use rusqlite::types::Value as SqlValue;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("template", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template(&text, &vars)))
    })?;
    db.create_scalar_function("template_has_var", 2, flags(), |ctx| {
        Ok(two_args(ctx).map(|(text, key)| template_has_var(&text, &key)))
    })?;
    db.create_scalar_function("template_vars", 1, flags(), |ctx| {
        Ok(arg_text(ctx, 0).map(|text| template_vars(&text)))
    })?;
    db.create_scalar_function("template_missing", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template_missing(&text, &vars)))
    })?;
    db.create_scalar_function("template_render_strict", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template_render_strict(&text, &vars)))
    })?;
    db.create_scalar_function("template_default", 3, flags(), |ctx| {
        let args = (arg_text(ctx, 0), arg_text(ctx, 1), arg_text(ctx, 2));
        Ok(match args {
            (Some(text), Some(vars), Some(defaults)) => template_default(&text, &vars, &defaults),
            _ => None,
        })
    })?;
    db.create_scalar_function("template_escape", 1, flags(), |ctx| {
        Ok(arg_text(ctx, 0).map(|text| template_escape(&text)))
    })?;
    db.create_scalar_function("template_strip", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template_strip(&text, &vars)))
    })?;
    db.create_scalar_function("template_section", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template_section(&text, &vars)))
    })?;
    db.create_scalar_function("template_invert", 2, flags(), |ctx| {
        Ok(two_args(ctx).and_then(|(text, vars)| template_invert(&text, &vars)))
    })?;
    Ok(())
}

/// Read argument `i` as text.
///
/// NULL and out-of-range arguments give `None`; every other SQLite type is
/// converted to text (integers and reals formatted, blobs read lossily as
/// UTF-8) instead of failing.
fn arg_text(ctx: &Context<'_>, i: usize) -> Option<String> {
    match ctx.get::<Option<SqlValue>>(i).ok()? {
        Some(SqlValue::Text(text)) => Some(text),
        Some(SqlValue::Integer(number)) => Some(number.to_string()),
        Some(SqlValue::Real(number)) => Some(number.to_string()),
        Some(SqlValue::Blob(bytes)) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Some(SqlValue::Null) | None => None,
    }
}

/// First two arguments as text, or `None` when either is NULL.
fn two_args(ctx: &Context<'_>) -> Option<(String, String)> {
    Some((arg_text(ctx, 0)?, arg_text(ctx, 1)?))
}

/// Replace every `{{key}}` and `${key}` placeholder in `text` with the value
/// found in the JSON object `vars_json`. Returns NULL when `vars_json` is not
/// a JSON object.
pub fn template(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    render(text, &vars, Missing::Keep)
}

/// 1 when `text` contains a `{{key}}` or `${key}` placeholder, else 0.
pub fn template_has_var(text: &str, key: &str) -> i64 {
    let key = key.trim();
    if var_spans(text).iter().any(|(_, _, k)| *k == key) {
        1
    } else {
        0
    }
}

/// All placeholder keys used in `text`, in order of first appearance and
/// without duplicates, joined with `|`.
pub fn template_vars(text: &str) -> String {
    unique_keys(var_spans(text).into_iter().map(|(_, _, key)| key)).join("|")
}

/// Placeholder keys used in `text` that `vars_json` does not define, joined
/// with `|`. Returns NULL when `vars_json` is not a JSON object.
pub fn template_missing(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    let missing = var_spans(text)
        .into_iter()
        .filter(|(_, _, key)| lookup(&vars, *key).is_none())
        .map(|(_, _, key)| key);
    Some(unique_keys(missing).join("|"))
}

/// Like `template`, but returns NULL when any placeholder is undefined.
pub fn template_render_strict(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    render(text, &vars, Missing::Fail)
}

/// Like `template`, but undefined keys are first filled in from the JSON
/// object `defaults_json` (recursively for nested objects). Values explicitly
/// present in `vars_json`, including `null`, win over defaults. Returns NULL
/// when either document is not a JSON object.
pub fn template_default(text: &str, vars_json: &str, defaults_json: &str) -> Option<String> {
    let mut vars = parse_vars(vars_json)?;
    let defaults = parse_vars(defaults_json)?;
    merge_defaults(&mut vars, &defaults);
    render(text, &vars, Missing::Keep)
}

/// Escape `text` so that `template` copies it verbatim again: backslashes are
/// doubled and `{{` / `${` are prefixed with a backslash.
pub fn template_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(ch) = rest.chars().next() {
        if ch == '\\' {
            out.push_str("\\\\");
            rest = &rest[1..];
        } else if rest.starts_with("{{") {
            out.push_str("\\{{");
            rest = &rest[2..];
        } else if rest.starts_with("${") {
            out.push_str("\\${");
            rest = &rest[2..];
        } else {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Like `template`, but placeholders whose key is undefined are removed
/// instead of being kept as written.
pub fn template_strip(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    render(text, &vars, Missing::Drop)
}

/// Expand Mustache-style sections and placeholders.
///
/// `{{#key}}body{{/key}}` renders `body` when `key` is truthy: arrays repeat
/// the body once per element (the element becomes the innermost scope),
/// objects and truthy scalars render it once. `{{^key}}body{{/key}}` renders
/// the body only when `key` is falsy or missing. Inside a body, `{{field}}`
/// first looks in the innermost scope and then falls back to the enclosing
/// ones; `{{.}}` is the current scope.
///
/// Falsy values are null, false, zero, an empty string and an empty array.
/// Every object (even an empty one) is truthy. Unmatched open or close tags
/// are copied literally, nested sections are supported up to a depth limit,
/// and expansion stops after 16 MiB of output so repeated sections stay
/// bounded. Returns NULL when `vars_json` is not a JSON object.
pub fn template_section(text: &str, vars_json: &str) -> Option<String> {
    expand_sections(text, vars_json, SectionMode::All)
}

/// Like `template_section`, but only `{{^key}}` (inverted) sections are
/// expanded; `{{#key}}` blocks are left in the text while their body is still
/// processed normally.
pub fn template_invert(text: &str, vars_json: &str) -> Option<String> {
    expand_sections(text, vars_json, SectionMode::InvertedOnly)
}

/// Parse `vars_json` and require a JSON object.
fn parse_vars(vars_json: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(vars_json).ok()?;
    if value.is_object() {
        Some(value)
    } else {
        None
    }
}

/// Resolve a possibly dotted key against nested JSON objects.
fn lookup<'a>(vars: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = vars;
    for part in key.split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

/// Resolve `key` against a stack of scopes, innermost first. `{{.}}` is the
/// innermost scope itself.
fn lookup_scoped<'a>(scopes: &[&'a Value], key: &str) -> Option<&'a Value> {
    if key == "." {
        return scopes.last().copied();
    }
    let first = key.split('.').next().unwrap_or("");
    for scope in scopes.iter().rev() {
        if let Some(mut current) = scope.get(first) {
            let mut found = true;
            for part in key.split('.').skip(1) {
                match current.get(part) {
                    Some(next) => current = next,
                    None => {
                        found = false;
                        break;
                    }
                }
            }
            if found {
                return Some(current);
            }
        }
    }
    None
}

/// Turn a JSON value into replacement text: strings stay raw, everything
/// else is rendered as compact JSON.
#[allow(dead_code)]
fn value_to_text(value: &Value) -> String {
    let mut out = String::new();
    push_value(&mut out, value);
    out
}

/// Append the replacement text for `value` without allocating a temporary
/// string for the JSON form.
fn push_value(out: &mut String, value: &Value) {
    match value.as_str() {
        Some(text) => out.push_str(text),
        // Writing into a String cannot fail.
        None => {
            let _ = write!(out, "{}", value);
        }
    }
}

/// Append `text` with backslash escapes resolved
/// (`\\` -> `\`, `\{{` -> `{{`, `\${` -> `${`).
fn push_unescaped(out: &mut String, text: &str) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut last = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        match bytes[i + 1] {
            b'\\' => {
                out.push_str(&text[last..i]);
                out.push('\\');
                i += 2;
                last = i;
            }
            b'{' if bytes.get(i + 2) == Some(&b'{') => {
                out.push_str(&text[last..i]);
                out.push_str("{{");
                i += 3;
                last = i;
            }
            b'$' if bytes.get(i + 2) == Some(&b'{') => {
                out.push_str(&text[last..i]);
                out.push_str("${");
                i += 3;
                last = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&text[last..]);
}

/// Length of the escape sequence starting at the backslash at `i`.
fn skip_escape(bytes: &[u8], i: usize) -> usize {
    match bytes.get(i + 1).copied() {
        Some(b'\\') => i + 2,
        Some(b'{') if bytes.get(i + 2).copied() == Some(b'{') => i + 3,
        Some(b'$') if bytes.get(i + 2).copied() == Some(b'{') => i + 3,
        _ => i + 1,
    }
}

/// Byte spans `(start, end, key)` of every non-empty placeholder in `text`.
fn var_spans(text: &str) -> Vec<(usize, usize, &str)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0;
    // Once no `}}` is left after an opener, no later `{{` can be closed
    // either; remembering that keeps the scan linear on inputs like "{{{{".
    let mut no_double_close = false;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_escape(bytes, i);
            continue;
        }
        let close = if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            if no_double_close {
                i += 1;
                continue;
            }
            "}}"
        } else if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            "}"
        } else {
            i += 1;
            continue;
        };
        match text[i + 2..].find(close) {
            Some(offset) => {
                let key_start = i + 2;
                let key_end = key_start + offset;
                let key = text[key_start..key_end].trim();
                if !key.is_empty() {
                    spans.push((i, key_end + close.len(), key));
                }
                i = key_end + close.len();
            }
            None => {
                if close == "}}" {
                    no_double_close = true;
                    i += 1;
                } else {
                    // No single `}` remains, so no tag can ever be closed.
                    break;
                }
            }
        }
    }
    spans
}

/// Keep the first occurrence of every key while preserving order.
fn unique_keys<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen: HashSet<&'a str> = HashSet::new();
    let mut out: Vec<&'a str> = Vec::new();
    for key in keys {
        if seen.insert(key) {
            out.push(key);
        }
    }
    out
}

/// How `render` treats placeholders that cannot be resolved.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    Keep,
    Drop,
    Fail,
}

/// Replace placeholders once. `Fail` aborts with `None`, `Drop` removes the
/// placeholder, `Keep` leaves it as written.
fn render(text: &str, vars: &Value, missing: Missing) -> Option<String> {
    let spans = var_spans(text);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end, key) in spans {
        push_unescaped(&mut out, &text[last..start]);
        match lookup(vars, key) {
            Some(value) => push_value(&mut out, value),
            None => match missing {
                Missing::Keep => out.push_str(&text[start..end]),
                Missing::Drop => {}
                Missing::Fail => return None,
            },
        }
        last = end;
    }
    push_unescaped(&mut out, &text[last..]);
    Some(out)
}

/// Recursively fill object keys of `target` that are absent from `defaults`.
fn merge_defaults(target: &mut Value, defaults: &Value) {
    if let (Some(target), Some(defaults)) = (target.as_object_mut(), defaults.as_object()) {
        for (key, default) in defaults {
            match target.get_mut(key.as_str()) {
                Some(value) => merge_defaults(value, default),
                None => {
                    target.insert(key.clone(), default.clone());
                }
            }
        }
    }
}

/// Maximum section nesting expanded by `template_section`; deeper open tags
/// are copied literally instead of recursing further.
const MAX_SECTION_DEPTH: usize = 64;

/// Upper bound for text produced by section expansion. Sections can repeat
/// their body once per array element, so a small template could otherwise
/// explode combinatorially.
const MAX_SECTION_OUTPUT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionMode {
    /// Expand both `{{#key}}` and `{{^key}}` blocks.
    All,
    /// Expand only inverted `{{^key}}` blocks.
    InvertedOnly,
}

fn expand_sections(text: &str, vars_json: &str, mode: SectionMode) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    let matches = match_sections(text);
    let mut scopes = vec![&vars];
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    expand_into(
        text,
        &mut pos,
        &mut scopes,
        &matches,
        mode,
        0,
        None,
        &mut out,
    );
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn expand_into<'a>(
    text: &'a str,
    pos: &mut usize,
    scopes: &mut Vec<&'a Value>,
    matches: &HashMap<usize, (usize, usize)>,
    mode: SectionMode,
    depth: usize,
    stop_at: Option<usize>,
    out: &mut String,
) {
    while *pos < text.len() {
        if out.len() >= MAX_SECTION_OUTPUT {
            return;
        }
        let tag = match next_tag(text, *pos) {
            Some(tag) => tag,
            None => {
                push_unescaped(out, &text[*pos..]);
                *pos = text.len();
                return;
            }
        };
        match tag {
            Tag::Var { start, end, key } => {
                push_unescaped(out, &text[*pos..start]);
                match lookup_scoped(scopes, key) {
                    Some(value) => push_value(out, value),
                    None => out.push_str(&text[start..end]),
                }
                *pos = end;
            }
            Tag::Close { start, end, .. } => {
                push_unescaped(out, &text[*pos..start]);
                *pos = end;
                if stop_at == Some(start) {
                    return;
                }
                out.push_str(&text[start..end]);
            }
            Tag::Open {
                start,
                end,
                key,
                inverted,
            } => {
                push_unescaped(out, &text[*pos..start]);
                let wanted = mode == SectionMode::All || inverted;
                match matches.get(&start) {
                    Some(&(close_start, after)) if wanted && depth < MAX_SECTION_DEPTH => {
                        let value = lookup_scoped(scopes, key);
                        let truthy = value.map(is_truthy).unwrap_or(false);
                        if inverted {
                            if !truthy {
                                let mut body = end;
                                expand_into(
                                    text,
                                    &mut body,
                                    scopes,
                                    matches,
                                    mode,
                                    depth + 1,
                                    Some(close_start),
                                    out,
                                );
                            }
                        } else if truthy {
                            if let Some(items) = value.and_then(|value| value.as_array()) {
                                for item in items {
                                    scopes.push(item);
                                    let mut body = end;
                                    expand_into(
                                        text,
                                        &mut body,
                                        scopes,
                                        matches,
                                        mode,
                                        depth + 1,
                                        Some(close_start),
                                        out,
                                    );
                                    scopes.pop();
                                }
                            } else if let Some(value) = value {
                                scopes.push(value);
                                let mut body = end;
                                expand_into(
                                    text,
                                    &mut body,
                                    scopes,
                                    matches,
                                    mode,
                                    depth + 1,
                                    Some(close_start),
                                    out,
                                );
                                scopes.pop();
                            }
                        }
                        *pos = after;
                    }
                    _ => {
                        // Unmatched, disabled by the mode, or too deep: keep
                        // the tag and keep scanning the body at this level.
                        out.push_str(&text[start..end]);
                        *pos = end;
                    }
                }
            }
        }
    }
}

/// Mustache truthiness: null, false, zero, empty strings and empty arrays are
/// falsy; objects are always truthy.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(true),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(_) => true,
    }
}

/// One template tag found by `next_tag`.
#[derive(Clone, Copy)]
enum Tag<'a> {
    Var {
        start: usize,
        end: usize,
        key: &'a str,
    },
    Open {
        start: usize,
        end: usize,
        key: &'a str,
        inverted: bool,
    },
    Close {
        start: usize,
        end: usize,
        key: &'a str,
    },
}

impl<'a> Tag<'a> {
    fn end(&self) -> usize {
        match self {
            Tag::Var { end, .. } | Tag::Open { end, .. } | Tag::Close { end, .. } => *end,
        }
    }
}

/// Find the next variable, section-open or section-close tag at or after
/// `from`. Escaped tags are skipped.
fn next_tag(text: &str, from: usize) -> Option<Tag<'_>> {
    let bytes = text.as_bytes();
    let mut i = from;
    // See `var_spans`: keeps the scan linear when no `}}` remains.
    let mut no_double_close = false;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i = skip_escape(bytes, i);
            continue;
        }
        let (marker, close) = if bytes[i] == b'{' && bytes[i + 1] == b'{' {
            if no_double_close {
                i += 1;
                continue;
            }
            let marker = match bytes.get(i + 2).copied() {
                Some(b'#') => Some('#'),
                Some(b'^') => Some('^'),
                Some(b'/') => Some('/'),
                _ => None,
            };
            (marker, "}}")
        } else if bytes[i] == b'$' && bytes[i + 1] == b'{' {
            (None, "}")
        } else {
            i += 1;
            continue;
        };
        let key_start = i + 2 + if marker.is_some() { 1 } else { 0 };
        match text[key_start..].find(close) {
            Some(offset) => {
                let key_end = key_start + offset;
                let end = key_end + close.len();
                let key = text[key_start..key_end].trim();
                if !key.is_empty() {
                    return Some(match marker {
                        Some('#') => Tag::Open {
                            start: i,
                            end,
                            key,
                            inverted: false,
                        },
                        Some('^') => Tag::Open {
                            start: i,
                            end,
                            key,
                            inverted: true,
                        },
                        Some('/') => Tag::Close { start: i, end, key },
                        _ => Tag::Var { start: i, end, key },
                    });
                }
                i = end;
            }
            None => {
                if close == "}}" {
                    no_double_close = true;
                    i += 1;
                } else {
                    return None;
                }
            }
        }
    }
    None
}

/// Pair every section open tag with its matching close tag, as
/// `open_start -> (close_start, close_end)`. Matching is by key, nearest open
/// first, which mirrors the stack a Mustache parser keeps.
fn match_sections(text: &str) -> HashMap<usize, (usize, usize)> {
    let mut matches = HashMap::new();
    let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut pos = 0;
    while let Some(tag) = next_tag(text, pos) {
        match tag {
            Tag::Open { start, key, .. } => open.entry(key).or_default().push(start),
            Tag::Close { start, end, key } => {
                if let Some(open_start) = open.get_mut(key).and_then(|stack| stack.pop()) {
                    matches.insert(open_start, (start, end));
                }
            }
            Tag::Var { .. } => {}
        }
        pos = tag.end();
    }
    matches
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

    fn one<T: rusqlite::types::FromSql, P: rusqlite::Params>(
        conn: &Connection,
        sql: &str,
        params: P,
    ) -> rusqlite::Result<T> {
        conn.query_row(sql, params, |row| row.get(0))
    }

    #[test]
    fn replaces_both_placeholder_syntaxes() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = conn.query_row(
            "select template(?1, ?2)",
            params![
                "Hello {{name}}, ${place}!",
                r#"{"name":"World","place":"Earth"}"#
            ],
            |row| row.get(0),
        )?;
        assert_eq!(out.as_deref(), Some("Hello World, Earth!"));
        Ok(())
    }

    #[test]
    fn serializes_non_string_values() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = conn.query_row(
            "select template(?1, ?2)",
            params![
                "{{n}}|{{flag}}|{{list}}|{{obj}}|{{nothing}}",
                r#"{"n":42,"flag":true,"list":[1,2],"obj":{"x":1},"nothing":null}"#
            ],
            |row| row.get(0),
        )?;
        assert_eq!(out.as_deref(), Some(r#"42|true|[1,2]|{"x":1}|null"#));
        Ok(())
    }

    #[test]
    fn resolves_nested_keys_and_keeps_unknown_ones() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = conn.query_row(
            "select template(?1, ?2)",
            params![
                "{{ user.name }} ${a.b.c} {{unknown}} ${} {{}}",
                r#"{"user":{"name":"Ada"},"a":{"b":{"c":7}}}"#
            ],
            |row| row.get(0),
        )?;
        assert_eq!(out.as_deref(), Some("Ada 7 {{unknown}} ${} {{}}"));
        Ok(())
    }

    #[test]
    fn returns_null_for_invalid_input() -> rusqlite::Result<()> {
        let conn = db()?;
        let bad_json: Option<String> =
            conn.query_row("select template('{{a}}', 'not json')", [], |row| row.get(0))?;
        assert_eq!(bad_json, None);
        let not_object: Option<String> =
            conn.query_row("select template('{{a}}', '[1,2]')", [], |row| row.get(0))?;
        assert_eq!(not_object, None);
        let null_arg: Option<String> =
            conn.query_row("select template(NULL, '{}')", [], |row| row.get(0))?;
        assert_eq!(null_arg, None);
        Ok(())
    }

    #[test]
    fn has_var_detects_both_syntaxes() -> rusqlite::Result<()> {
        let conn = db()?;
        let check = |text: &str, key: &str| -> rusqlite::Result<i64> {
            conn.query_row(
                "select template_has_var(?1, ?2)",
                params![text, key],
                |row| row.get(0),
            )
        };
        assert_eq!(check("Hi {{name}}", "name")?, 1);
        assert_eq!(check("Hi ${name}", "name")?, 1);
        assert_eq!(check("Hi {{name}}", "other")?, 0);
        Ok(())
    }

    #[test]
    fn vars_lists_unique_keys_in_order() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = conn.query_row(
            "select template_vars('${b} {{a}} ${b} {{c.d}}')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(out.as_deref(), Some("b|a|c.d"));
        Ok(())
    }

    #[test]
    fn missing_reports_undefined_keys() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = conn.query_row(
            "select template_missing(?1, ?2)",
            params!["{{a}} ${b} {{a}} {{c.d}}", r#"{"b":1,"c":{"d":2}}"#],
            |row| row.get(0),
        )?;
        assert_eq!(out.as_deref(), Some("a"));
        let none_missing: Option<String> = conn.query_row(
            "select template_missing('{{a}}', '{\"a\":1}')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(none_missing.as_deref(), Some(""));
        Ok(())
    }

    #[test]
    fn strict_requires_every_key() -> rusqlite::Result<()> {
        let conn = db()?;
        let ok: Option<String> = conn.query_row(
            "select template_render_strict(?1, ?2)",
            params!["{{a}}-${b}", r#"{"a":"x","b":"y"}"#],
            |row| row.get(0),
        )?;
        assert_eq!(ok.as_deref(), Some("x-y"));
        let missing: Option<String> = conn.query_row(
            "select template_render_strict('{{a}} {{b}}', '{\"a\":1}')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(missing, None);
        Ok(())
    }

    #[test]
    fn values_are_not_expanded_twice() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = one(
            &conn,
            "select template(?1, ?2)",
            params!["{{a}}", r#"{"a":"{{b}}","b":"x"}"#],
        )?;
        assert_eq!(out.as_deref(), Some("{{b}}"));
        Ok(())
    }

    #[test]
    fn empty_keys_and_split_closers_stay_literal() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = one(
            &conn,
            "select template(?1, ?2)",
            params!["{{}} ${} {{a} }}", r#"{"a":1}"#],
        )?;
        assert_eq!(out.as_deref(), Some("{{}} ${} {{a} }}"));
        Ok(())
    }

    #[test]
    fn handles_utf8_keys_and_verbatim_strings() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = one(
            &conn,
            "select template(?1, ?2)",
            params!["こんにちは {{名前}}", r#"{"名前":"世界"}"#],
        )?;
        assert_eq!(out.as_deref(), Some("こんにちは 世界"));
        let verbatim: Option<String> = one(
            &conn,
            "select template('{{s}}', ?1)",
            params![r#"{"s":"a\"b\tc"}"#],
        )?;
        assert_eq!(verbatim.as_deref(), Some("a\"b\tc"));
        Ok(())
    }

    #[test]
    fn non_text_arguments_are_coerced() -> rusqlite::Result<()> {
        let conn = db()?;
        let number: Option<String> = one(&conn, "select template(42, '{}')", [])?;
        assert_eq!(number.as_deref(), Some("42"));
        let blob: Option<String> = one(&conn, "select template(x'6869', '{}')", [])?;
        assert_eq!(blob.as_deref(), Some("hi"));
        let null: Option<String> = one(&conn, "select template(NULL, '{}')", [])?;
        assert_eq!(null, None);
        Ok(())
    }

    #[test]
    fn long_unclosed_openers_terminate() -> rusqlite::Result<()> {
        let conn = db()?;
        let braces = "{{".repeat(10_000);
        let out: Option<String> = one(&conn, "select template(?1, '{}')", params![braces])?;
        assert_eq!(out.as_deref(), Some(braces.as_str()));
        let dollars = "${".repeat(10_000);
        let out: Option<String> = one(&conn, "select template(?1, '{}')", params![dollars])?;
        assert_eq!(out.as_deref(), Some(dollars.as_str()));
        Ok(())
    }

    #[test]
    fn escapes_round_trip() -> rusqlite::Result<()> {
        let conn = db()?;
        let input = r"a {{x}} ${y} \ b";
        let escaped: Option<String> = one(&conn, "select template_escape(?1)", params![input])?;
        let escaped = escaped.expect("template_escape returns text");
        assert_eq!(escaped, r"a \{{x}} \${y} \\ b");
        let round: Option<String> = one(
            &conn,
            "select template(?1, ?2)",
            params![escaped, r#"{"x":1,"y":2}"#],
        )?;
        assert_eq!(round.as_deref(), Some(input));
        Ok(())
    }

    #[test]
    fn escaped_tags_are_literal() -> rusqlite::Result<()> {
        let conn = db()?;
        let has: i64 = one(
            &conn,
            "select template_has_var(?1, ?2)",
            params![r"\{{a}}", "a"],
        )?;
        assert_eq!(has, 0);
        let strict: Option<String> = one(
            &conn,
            "select template_render_strict(?1, '{}')",
            params![r"\{{a}}"],
        )?;
        assert_eq!(strict.as_deref(), Some("{{a}}"));
        let missing: Option<String> = one(
            &conn,
            "select template_missing(?1, '{}')",
            params![r"\{{a}}"],
        )?;
        assert_eq!(missing.as_deref(), Some(""));
        Ok(())
    }

    #[test]
    fn default_fills_missing_keys_recursively() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = one(
            &conn,
            "select template_default(?1, ?2, ?3)",
            params![
                "{{a}}-{{b.c}}-{{b.e}}-{{d}}",
                r#"{"a":1,"b":{"c":2}}"#,
                r#"{"a":9,"b":{"c":8,"e":7},"d":4}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("1-2-7-4"));
        let bad_defaults: Option<String> =
            one(&conn, "select template_default('x', '{}', '[1]')", [])?;
        assert_eq!(bad_defaults, None);
        Ok(())
    }

    #[test]
    fn strip_removes_undefined_placeholders() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: Option<String> = one(
            &conn,
            "select template_strip(?1, ?2)",
            params!["{{a}}[{{b}}]${c}", r#"{"a":1,"c":3}"#],
        )?;
        assert_eq!(out.as_deref(), Some("1[]3"));
        Ok(())
    }

    #[test]
    fn sections_iterate_arrays_and_scope_items() -> rusqlite::Result<()> {
        let conn = db()?;
        let objects: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params![
                "{{#items}}<{{name}}>{{/items}}",
                r#"{"items":[{"name":"a"},{"name":"b"}]}"#
            ],
        )?;
        assert_eq!(objects.as_deref(), Some("<a><b>"));
        let scalars: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params!["{{#nums}}{{.}},{{/nums}}", r#"{"nums":[1,2,3]}"#],
        )?;
        assert_eq!(scalars.as_deref(), Some("1,2,3,"));
        let object_scope: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params![
                "{{#user}}{{name}}@{{company}}{{/user}}",
                r#"{"company":"ACME","user":{"name":"Ada"}}"#
            ],
        )?;
        assert_eq!(object_scope.as_deref(), Some("Ada@ACME"));
        Ok(())
    }

    #[test]
    fn inverted_sections_and_invert_mode() -> rusqlite::Result<()> {
        let conn = db()?;
        let empty: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params!["{{^items}}empty{{/items}}", r#"{"items":[]}"#],
        )?;
        assert_eq!(empty.as_deref(), Some("empty"));
        let full: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params!["{{^items}}empty{{/items}}", r#"{"items":[1]}"#],
        )?;
        assert_eq!(full.as_deref(), Some(""));
        let only_inverted: Option<String> = one(
            &conn,
            "select template_invert(?1, ?2)",
            params!["{{#a}}x{{/a}}{{^b}}y{{/b}}", r#"{"a":1,"b":0}"#],
        )?;
        assert_eq!(only_inverted.as_deref(), Some("{{#a}}x{{/a}}y"));
        Ok(())
    }

    #[test]
    fn sections_nest_and_keep_unmatched_tags() -> rusqlite::Result<()> {
        let conn = db()?;
        let nested: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params![
                "{{#a}}[{{#b}}{{c}}{{/b}}]{{/a}}",
                r#"{"a":{"b":{"c":"ok"}}}"#
            ],
        )?;
        assert_eq!(nested.as_deref(), Some("[ok]"));
        let unclosed: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params!["x{{#a}}y", r#"{"a":1}"#],
        )?;
        assert_eq!(unclosed.as_deref(), Some("x{{#a}}y"));
        let mismatched: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params!["{{#a}}y{{/b}}", r#"{"a":1}"#],
        )?;
        assert_eq!(mismatched.as_deref(), Some("{{#a}}y{{/b}}"));
        Ok(())
    }

    #[test]
    fn deep_sections_stop_at_the_depth_limit() -> rusqlite::Result<()> {
        let conn = db()?;
        let text = format!("{}x{}", "{{#a}}".repeat(100), "{{/a}}".repeat(100));
        let out: Option<String> = one(
            &conn,
            "select template_section(?1, ?2)",
            params![text, r#"{"a":1}"#],
        )?;
        let out = out.expect("template_section returns text");
        assert!(out.contains('x'));
        assert!(out.contains("{{#a}}"), "depth limit should leave tags");
        Ok(())
    }
}
