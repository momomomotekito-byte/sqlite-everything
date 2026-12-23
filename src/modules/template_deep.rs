//! Deeper template helpers built on the same placeholder syntax as the
//! `template` module: `{{key}}` (some functions also accept `${key}`) with
//! variables read from a JSON object.
//!
//! - `template_filter(text, vars)` renders `{{key|filter|...}}`. Filters are
//!   applied left to right and may be `upper`, `lower`, `trim`, `json`
//!   (compact JSON of the value), `len` (characters of a string, elements of
//!   an array, keys of an object, 0 for null, text length for numbers and
//!   booleans) and `default:"x"` (used when the key is missing or null).
//!   Unknown filters are ignored. A missing key without `default` keeps the
//!   placeholder as written. `${key}` is replaced without any filters.
//! - `template_loop(text, vars)` repeats `{{#key}}...{{/key}}` blocks.
//!   Arrays repeat the body once per element, any other truthy value renders
//!   it once with that value as scope, and falsy values render nothing.
//!   `{{.}}` is the current element, `{{.field}}` walks into it, and
//!   `{{field}}` looks in the innermost scope first, then in outer ones.
//!   Sections nest up to 64 levels deep.
//! - `template_if(text, vars)` renders `{{#key}}...{{/key}}` when the value
//!   is truthy and `{{^key}}...{{/key}}` when it is falsy or missing. null,
//!   false, 0, "" and [] are falsy, every object is truthy.
//! - `template_partial(text, partials, vars)` replaces `{{>name}}` with the
//!   template string stored under `name` in the JSON object `partials`.
//!   Partials may include other partials; expansion stops at depth 16 and
//!   keeps the tag literally. Missing or non-string partials are kept too.
//! - `template_escape_html(text)` HTML-escapes the text: `&` becomes
//!   `&amp;`, `<` `&lt;`, `>` `&gt;`, `"` `&quot;` and `'` `&#39;`. Braces are
//!   deliberately untouched, so `{{...}}` placeholders survive and the
//!   result can still be used as a template.
//! - `template_compile(text)` normalizes placeholders: the inside of every
//!   `{{...}}` and `${...}` tag is trimmed, whitespace runs collapse to one
//!   space, and spaces around `. | : # ^ / > < = &` are dropped, so
//!   `{{  key  }}` becomes `{{key}}` and `{{ key | upper }}` becomes
//!   `{{key|upper}}`. Text inside double quotes keeps its spaces. Literal
//!   text outside tags is left unchanged.
//!
//! Invalid JSON or a variables document that is not a JSON object yields
//! NULL; a NULL text argument is reported as an error.
//!
//! All scanning is done on bytes in a single pass per text: tags are located
//! by jumping to the next `{` or `$`, values are borrowed from the parsed
//! JSON document instead of being cloned, and sections write straight into
//! the output buffer.

use crate::util::{flags, s};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt::Write as _;

/// Register the deeper template functions on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("template_filter", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let vars = s(ctx, 1)?;
        Ok(template_filter(&text, &vars))
    })?;
    db.create_scalar_function("template_loop", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let vars = s(ctx, 1)?;
        Ok(template_loop(&text, &vars))
    })?;
    db.create_scalar_function("template_if", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let vars = s(ctx, 1)?;
        Ok(template_if(&text, &vars))
    })?;
    db.create_scalar_function("template_partial", 3, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let partials = s(ctx, 1)?;
        let vars = s(ctx, 2)?;
        Ok(template_partial(&text, &partials, &vars))
    })?;
    db.create_scalar_function("template_escape_html", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(template_escape_html(&text))
    })?;
    db.create_scalar_function("template_compile", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(template_compile(&text))
    })?;
    Ok(())
}

/// Maximum section nesting expanded by `template_loop` and `template_if`.
const MAX_SECTION_DEPTH: usize = 64;

/// Maximum partial nesting expanded by `template_partial`.
const MAX_PARTIAL_DEPTH: usize = 16;

/// Upper bound for produced text; repeated sections or partials could
/// otherwise grow combinatorially.
const MAX_TEMPLATE_OUTPUT: usize = 16 * 1024 * 1024;

/// One `{{...}}` or `${...}` tag found by `find_tag`.
struct Tag<'a> {
    /// Byte offset where the tag starts.
    start: usize,
    /// Byte offset just past the tag.
    end: usize,
    /// Text between the delimiters.
    inner: &'a str,
    /// True for `${...}`, false for `{{...}}`.
    dollar: bool,
}

/// Find the next `{{...}}` or `${...}` tag at or after `from`.
///
/// The scan works on the UTF-8 bytes and jumps to the next possible opener
/// (`{` or `$`) instead of testing every byte, so it never allocates and
/// stays linear on plain text.
///
/// `no_double_close` and `no_single_close` remember that no matching closing
/// delimiter exists anymore, which keeps scanning linear on inputs that only
/// contain openers.
fn find_tag<'a>(
    text: &'a str,
    from: usize,
    no_double_close: &mut bool,
    no_single_close: &mut bool,
) -> Option<Tag<'a>> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i + 1 < bytes.len() {
        let double = bytes[i] == b'{' && bytes[i + 1] == b'{';
        let single = bytes[i] == b'$' && bytes[i + 1] == b'{';
        if !double && !single {
            i += 1;
            continue;
        }
        if (double && *no_double_close) || (single && *no_single_close) {
            i += 1;
            continue;
        }
        let close = if double { "}}" } else { "}" };
        match text[i + 2..].find(close) {
            Some(offset) => {
                let inner_end = i + 2 + offset;
                return Some(Tag {
                    start: i,
                    end: inner_end + close.len(),
                    inner: &text[i + 2..inner_end],
                    dollar: !double,
                });
            }
            None => {
                if double {
                    *no_double_close = true;
                } else {
                    *no_single_close = true;
                }
                i += 1;
            }
        }
    }
    None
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
    if key == "." {
        return Some(vars);
    }
    match key.split_once('.') {
        None => vars.get(key),
        Some((first, rest)) => {
            let mut current = vars.get(first)?;
            for part in rest.split('.') {
                current = current.get(part)?;
            }
            Some(current)
        }
    }
}

/// Resolve `key` against a stack of scopes, innermost first.
///
/// `{{.}}` is the innermost scope itself and a leading dot (`{{.name}}`)
/// resolves against the innermost scope only.
fn lookup_scoped<'a>(scopes: &[&'a Value], key: &str) -> Option<&'a Value> {
    if key == "." {
        return scopes.last().copied();
    }
    if let Some(rest) = key.strip_prefix('.') {
        let mut current = scopes.last().copied()?;
        for part in rest.split('.') {
            current = current.get(part)?;
        }
        return Some(current);
    }
    let (first, rest) = match key.split_once('.') {
        Some((first, rest)) => (first, Some(rest)),
        None => (key, None),
    };
    for scope in scopes.iter().rev() {
        if let Some(mut current) = scope.get(first) {
            match rest {
                None => return Some(current),
                Some(rest) => {
                    let mut found = true;
                    for part in rest.split('.') {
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
        }
    }
    None
}

/// Append the replacement text for `value`: strings verbatim, everything
/// else as compact JSON.
fn push_value(out: &mut String, value: &Value) {
    match value.as_str() {
        Some(text) => out.push_str(text),
        // Writing into a String cannot fail.
        None => {
            let _ = write!(out, "{}", value);
        }
    }
}

/// Replacement text for `value` (see `push_value`).
fn value_text(value: &Value) -> String {
    let mut out = String::new();
    push_value(&mut out, value);
    out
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

/// Length reported by the `len` filter.
fn json_len(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::String(text) => text.chars().count() as u64,
        Value::Array(items) => items.len() as u64,
        Value::Object(map) => map.len() as u64,
        Value::Bool(_) | Value::Number(_) => value_text(value).chars().count() as u64,
    }
}

/// Render `{{key|filter|...}}` placeholders.
///
/// Returns NULL when `vars_json` is not a JSON object.
pub fn template_filter(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut no_double_close = false;
    let mut no_single_close = false;
    // Reused for every tag so the filter chain does not allocate per tag.
    let mut parts: Vec<&str> = Vec::new();
    while let Some(tag) = find_tag(text, pos, &mut no_double_close, &mut no_single_close) {
        out.push_str(&text[pos..tag.start]);
        if tag.dollar {
            let key = tag.inner.trim();
            match lookup(&vars, key) {
                Some(value) => push_value(&mut out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
        } else if !filter_tag(tag.inner, &vars, &mut out, &mut parts) {
            out.push_str(&text[tag.start..tag.end]);
        }
        pos = tag.end;
    }
    out.push_str(&text[pos..]);
    Some(out)
}

/// Apply the filter chain of one `{{...}}` tag, appending the result to
/// `out`. `parts` is scratch space reused across tags.
///
/// Returns false when the tag should be kept as written (empty key or a
/// missing value that no `default` filter filled in).
fn filter_tag<'a>(expr: &'a str, vars: &Value, out: &mut String, parts: &mut Vec<&'a str>) -> bool {
    // Fast path: a plain tag without a filter chain.
    if !expr.as_bytes().contains(&b'|') {
        let key = expr.trim();
        if key.is_empty() {
            return false;
        }
        return match lookup(vars, key) {
            Some(value) => {
                push_value(out, value);
                true
            }
            None => false,
        };
    }
    parts.clear();
    split_filters(expr, parts);
    let key = match parts.first() {
        Some(key) => key.trim(),
        None => return false,
    };
    if key.is_empty() {
        return false;
    }
    let specs = &parts[1..];
    // Only upper/lower/trim/json/len rewrite the value; when none of them is
    // present the JSON value can be borrowed and written directly.
    let rewrite = specs.iter().any(|spec| {
        let spec = spec.trim();
        if spec.is_empty() {
            return false;
        }
        let name = match spec.split_once(':') {
            Some((name, _)) => name.trim(),
            None => spec,
        };
        matches!(name, "upper" | "lower" | "trim" | "json" | "len")
    });
    if !rewrite {
        let value = lookup(vars, key);
        let mut default: Option<String> = None;
        for spec in specs {
            let spec = spec.trim();
            if spec.is_empty() {
                continue;
            }
            let (name, arg) = match spec.split_once(':') {
                Some((name, arg)) => (name.trim(), Some(arg.trim())),
                None => (spec, None),
            };
            if name != "default" || default.is_some() {
                continue;
            }
            let missing = match value {
                Some(value) => value.is_null(),
                None => true,
            };
            if missing {
                if let Some(arg) = arg {
                    default = Some(filter_arg(arg));
                }
            }
        }
        match value {
            Some(value) if !value.is_null() => push_value(out, value),
            Some(value) => match default {
                Some(default) => out.push_str(&default),
                None => push_value(out, value),
            },
            None => match default {
                Some(default) => out.push_str(&default),
                None => return false,
            },
        }
        return true;
    }
    // Rare path: a filter rewrites the value, so work on an owned copy.
    let mut value: Option<Value> = lookup(vars, key).cloned();
    for spec in specs {
        let spec = spec.trim();
        if spec.is_empty() {
            continue;
        }
        let (name, arg) = match spec.split_once(':') {
            Some((name, arg)) => (name.trim(), Some(arg.trim())),
            None => (spec, None),
        };
        match name {
            "upper" => value = value.map(|v| Value::String(value_text(&v).to_uppercase())),
            "lower" => value = value.map(|v| Value::String(value_text(&v).to_lowercase())),
            "trim" => value = value.map(|v| Value::String(value_text(&v).trim().to_string())),
            "json" => {
                value = value
                    .and_then(|v| serde_json::to_string(&v).ok())
                    .map(Value::String);
            }
            "len" => value = value.map(|v| Value::Number(json_len(&v).into())),
            "default" => {
                if value.as_ref().map_or(true, |v| v.is_null()) {
                    if let Some(arg) = arg {
                        value = Some(Value::String(filter_arg(arg)));
                    }
                }
            }
            _ => {}
        }
    }
    match value {
        Some(value) => {
            push_value(out, &value);
            true
        }
        None => false,
    }
}

/// Split a filter expression on `|`, ignoring pipes inside double quotes,
/// appending the segments to `parts`.
fn split_filters<'a>(expr: &'a str, parts: &mut Vec<&'a str>) {
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in expr.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '|' {
            parts.push(&expr[start..i]);
            start = i + 1;
        }
    }
    parts.push(&expr[start..]);
}

/// Value of a filter argument: a double-quoted string is unquoted and
/// `\"` / `\\` are resolved, anything else is taken verbatim.
fn filter_arg(arg: &str) -> String {
    let bytes = arg.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        let mut out = String::with_capacity(arg.len() - 2);
        let mut chars = arg[1..arg.len() - 1].chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        arg.to_string()
    }
}

/// Pair every `{{#key}}` / `{{^key}}` open tag with its `{{/key}}` close tag
/// as `open_start -> (close_start, close_end)`.
///
/// Matching uses a stack and prefers the nearest open tag with the same key;
/// open tags above the match are dropped so pairs never overlap. Keys are
/// slices of `text`, so matching does not allocate.
fn match_sections(text: &str) -> HashMap<usize, (usize, usize)> {
    let mut matches = HashMap::new();
    let mut stack: Vec<(&str, usize)> = Vec::new();
    let mut pos = 0;
    let mut no_double_close = false;
    let mut no_single_close = false;
    while let Some(tag) = find_tag(text, pos, &mut no_double_close, &mut no_single_close) {
        pos = tag.end;
        if tag.dollar {
            continue;
        }
        let inner = tag.inner.trim();
        if let Some(key) = inner.strip_prefix('#').or_else(|| inner.strip_prefix('^')) {
            stack.push((key.trim(), tag.start));
        } else if let Some(key) = inner.strip_prefix('/') {
            let key = key.trim();
            if let Some(index) = stack.iter().rposition(|(open, _)| *open == key) {
                let open_start = stack[index].1;
                stack.truncate(index);
                matches.insert(open_start, (tag.start, tag.end));
            }
        }
    }
    matches
}

/// Expand `{{#key}}...{{/key}}` loops.
///
/// Returns NULL when `vars_json` is not a JSON object.
pub fn template_loop(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    let matches = match_sections(text);
    let mut scopes = Vec::with_capacity(8);
    scopes.push(&vars);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    expand_loop(text, &mut pos, &mut scopes, &matches, 0, None, &mut out);
    Some(out)
}

/// Walk `text` from `*pos`, expanding loop sections, and stop at `stop_at`
/// (the start offset of the closing tag of the enclosing section).
fn expand_loop<'a>(
    text: &'a str,
    pos: &mut usize,
    scopes: &mut Vec<&'a Value>,
    matches: &HashMap<usize, (usize, usize)>,
    depth: usize,
    stop_at: Option<usize>,
    out: &mut String,
) {
    let mut no_double_close = false;
    let mut no_single_close = false;
    while *pos < text.len() {
        if out.len() >= MAX_TEMPLATE_OUTPUT {
            return;
        }
        let tag = match find_tag(text, *pos, &mut no_double_close, &mut no_single_close) {
            Some(tag) => tag,
            None => {
                out.push_str(&text[*pos..]);
                *pos = text.len();
                return;
            }
        };
        out.push_str(&text[*pos..tag.start]);
        if tag.dollar {
            match lookup_scoped(scopes, tag.inner.trim()) {
                Some(value) => push_value(out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
            *pos = tag.end;
            continue;
        }
        let inner = tag.inner.trim();
        if let Some(key) = inner.strip_prefix('#') {
            let key = key.trim();
            match matches.get(&tag.start) {
                Some(&(close_start, after)) if depth < MAX_SECTION_DEPTH => {
                    if let Some(value) = lookup_scoped(scopes, key) {
                        if let Some(items) = value.as_array() {
                            for item in items {
                                scopes.push(item);
                                let mut body = tag.end;
                                expand_loop(
                                    text,
                                    &mut body,
                                    scopes,
                                    matches,
                                    depth + 1,
                                    Some(close_start),
                                    out,
                                );
                                scopes.pop();
                                if out.len() >= MAX_TEMPLATE_OUTPUT {
                                    break;
                                }
                            }
                        } else if is_truthy(value) {
                            scopes.push(value);
                            let mut body = tag.end;
                            expand_loop(
                                text,
                                &mut body,
                                scopes,
                                matches,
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
                    out.push_str(&text[tag.start..tag.end]);
                    *pos = tag.end;
                }
            }
        } else if inner.starts_with('/') {
            *pos = tag.end;
            if stop_at == Some(tag.start) {
                return;
            }
            out.push_str(&text[tag.start..tag.end]);
        } else {
            match lookup_scoped(scopes, inner) {
                Some(value) => push_value(out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
            *pos = tag.end;
        }
    }
}

/// Expand `{{#key}}` / `{{^key}}` conditionals.
///
/// Returns NULL when `vars_json` is not a JSON object.
pub fn template_if(text: &str, vars_json: &str) -> Option<String> {
    let vars = parse_vars(vars_json)?;
    let matches = match_sections(text);
    let mut scopes = Vec::with_capacity(8);
    scopes.push(&vars);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    expand_if(text, &mut pos, &mut scopes, &matches, 0, None, &mut out);
    Some(out)
}

/// Walk `text` from `*pos`, expanding conditional sections.
fn expand_if<'a>(
    text: &'a str,
    pos: &mut usize,
    scopes: &mut Vec<&'a Value>,
    matches: &HashMap<usize, (usize, usize)>,
    depth: usize,
    stop_at: Option<usize>,
    out: &mut String,
) {
    let mut no_double_close = false;
    let mut no_single_close = false;
    while *pos < text.len() {
        if out.len() >= MAX_TEMPLATE_OUTPUT {
            return;
        }
        let tag = match find_tag(text, *pos, &mut no_double_close, &mut no_single_close) {
            Some(tag) => tag,
            None => {
                out.push_str(&text[*pos..]);
                *pos = text.len();
                return;
            }
        };
        out.push_str(&text[*pos..tag.start]);
        if tag.dollar {
            match lookup_scoped(scopes, tag.inner.trim()) {
                Some(value) => push_value(out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
            *pos = tag.end;
            continue;
        }
        let inner = tag.inner.trim();
        if let Some(key) = inner.strip_prefix('#') {
            let key = key.trim();
            match matches.get(&tag.start) {
                Some(&(close_start, after)) if depth < MAX_SECTION_DEPTH => {
                    if let Some(value) = lookup_scoped(scopes, key) {
                        if is_truthy(value) {
                            scopes.push(value);
                            let mut body = tag.end;
                            expand_if(
                                text,
                                &mut body,
                                scopes,
                                matches,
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
                    out.push_str(&text[tag.start..tag.end]);
                    *pos = tag.end;
                }
            }
        } else if let Some(key) = inner.strip_prefix('^') {
            let key = key.trim();
            match matches.get(&tag.start) {
                Some(&(close_start, after)) if depth < MAX_SECTION_DEPTH => {
                    let truthy = lookup_scoped(scopes, key).map(is_truthy).unwrap_or(false);
                    if !truthy {
                        let mut body = tag.end;
                        expand_if(
                            text,
                            &mut body,
                            scopes,
                            matches,
                            depth + 1,
                            Some(close_start),
                            out,
                        );
                    }
                    *pos = after;
                }
                _ => {
                    out.push_str(&text[tag.start..tag.end]);
                    *pos = tag.end;
                }
            }
        } else if inner.starts_with('/') {
            *pos = tag.end;
            if stop_at == Some(tag.start) {
                return;
            }
            out.push_str(&text[tag.start..tag.end]);
        } else {
            match lookup_scoped(scopes, inner) {
                Some(value) => push_value(out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
            *pos = tag.end;
        }
    }
}

/// Expand `{{>name}}` partials.
///
/// Returns NULL when `partials_json` is not a JSON object or `vars_json` is
/// not a JSON object.
pub fn template_partial(text: &str, partials_json: &str, vars_json: &str) -> Option<String> {
    let partials: Value = serde_json::from_str(partials_json).ok()?;
    if !partials.is_object() {
        return None;
    }
    let vars = parse_vars(vars_json)?;
    let mut out = String::with_capacity(text.len());
    expand_partial(text, &partials, &vars, 0, &mut out);
    Some(out)
}

/// Append `text` to `out`, replacing `{{>name}}` with the matching partial
/// and `{{key}}` / `${key}` with variable values.
fn expand_partial(text: &str, partials: &Value, vars: &Value, depth: usize, out: &mut String) {
    let mut pos = 0;
    let mut no_double_close = false;
    let mut no_single_close = false;
    while let Some(tag) = find_tag(text, pos, &mut no_double_close, &mut no_single_close) {
        if out.len() >= MAX_TEMPLATE_OUTPUT {
            return;
        }
        out.push_str(&text[pos..tag.start]);
        if tag.dollar {
            match lookup(vars, tag.inner.trim()) {
                Some(value) => push_value(out, value),
                None => out.push_str(&text[tag.start..tag.end]),
            }
        } else {
            let inner = tag.inner.trim();
            if let Some(name) = inner.strip_prefix('>') {
                match partials.get(name.trim()).and_then(|value| value.as_str()) {
                    Some(partial) if depth < MAX_PARTIAL_DEPTH => {
                        expand_partial(partial, partials, vars, depth + 1, out);
                    }
                    _ => out.push_str(&text[tag.start..tag.end]),
                }
            } else {
                match lookup(vars, inner) {
                    Some(value) => push_value(out, value),
                    None => out.push_str(&text[tag.start..tag.end]),
                }
            }
        }
        pos = tag.end;
    }
    out.push_str(&text[pos..]);
}

/// HTML-escape `&`, `<`, `>`, `"` and `'`; braces are left alone.
pub fn template_escape_html(text: &str) -> String {
    // Text without escapable characters is copied in one go; only the tail
    // from the first escapable byte needs per-character work.
    let bytes = text.as_bytes();
    let start = match bytes
        .iter()
        .position(|&b| matches!(b, b'&' | b'<' | b'>' | b'"' | b'\''))
    {
        Some(first) => first,
        None => bytes.len(),
    };
    let mut out = String::with_capacity(text.len() + 16);
    out.push_str(&text[..start]);
    for ch in text[start..].chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Normalize placeholders for compact storage.
pub fn template_compile(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut no_double_close = false;
    let mut no_single_close = false;
    while let Some(tag) = find_tag(text, pos, &mut no_double_close, &mut no_single_close) {
        out.push_str(&text[pos..tag.start]);
        if tag.dollar {
            out.push_str("${");
            normalize_tag_inner(tag.inner, &mut out);
            out.push('}');
        } else {
            out.push_str("{{");
            normalize_tag_inner(tag.inner, &mut out);
            out.push_str("}}");
        }
        pos = tag.end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Trim the inside of a tag, collapse whitespace runs to one space and drop
/// spaces next to syntax characters, except inside double quotes; append the
/// result to `out`.
fn normalize_tag_inner(inner: &str, out: &mut String) {
    let trimmed = inner.trim();
    let start = out.len();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut pending_space = false;
    // Last character written by this tag, tracked so the check does not
    // rescan the whole output (which would make long tags quadratic).
    let mut last: Option<char> = None;
    for ch in trimmed.chars() {
        if in_quotes {
            out.push(ch);
            last = Some(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        let syntax = is_tag_syntax(ch);
        if pending_space && out.len() > start {
            let after_syntax = last.map_or(true, is_tag_syntax);
            if !syntax && !after_syntax {
                out.push(' ');
            }
        }
        pending_space = false;
        if ch == '"' {
            in_quotes = true;
        }
        out.push(ch);
        last = Some(ch);
    }
}

/// Characters whose surrounding whitespace is dropped by `template_compile`.
fn is_tag_syntax(ch: char) -> bool {
    matches!(
        ch,
        '.' | '|' | ':' | '#' | '^' | '/' | '>' | '<' | '=' | '&' | '"'
    )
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

    fn one<P: rusqlite::Params>(
        conn: &Connection,
        sql: &str,
        params: P,
    ) -> rusqlite::Result<Option<String>> {
        conn.query_row(sql, params, |row| row.get(0))
    }

    #[test]
    fn filter_chain_applies_left_to_right() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["{{ name | trim | upper }}", r#"{"name":"  ada  "}"#],
        )?;
        assert_eq!(out.as_deref(), Some("ADA"));
        let json = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["{{ user | json }}", r#"{"user":{"id":1}}"#],
        )?;
        assert_eq!(json.as_deref(), Some(r#"{"id":1}"#));
        let len = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["{{ tags | len }}", r#"{"tags":["a","b"]}"#],
        )?;
        assert_eq!(len.as_deref(), Some("2"));
        let dollar = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["Hi ${name}", r#"{"name":"x"}"#],
        )?;
        assert_eq!(dollar.as_deref(), Some("Hi x"));
        Ok(())
    }

    #[test]
    fn filter_default_covers_missing_and_null() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_filter(?1, ?2)",
            params![
                r#"{{a | default:"x"}}-{{b | default:"y"}}-{{c | default:"z"}}"#,
                r#"{"b":null,"c":""}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("x-y-"));
        Ok(())
    }

    #[test]
    fn loop_repeats_arrays_and_scopes_items() -> rusqlite::Result<()> {
        let conn = db()?;
        let objects = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![
                "{{#items}}<{{name}}:{{.n}}>{{/items}}",
                r#"{"items":[{"name":"a","n":1},{"name":"b","n":2}]}"#
            ],
        )?;
        assert_eq!(objects.as_deref(), Some("<a:1><b:2>"));
        let scalars = one(
            &conn,
            "select template_loop(?1, ?2)",
            params!["{{#nums}}{{.}},{{/nums}}", r#"{"nums":[1,2,3]}"#],
        )?;
        assert_eq!(scalars.as_deref(), Some("1,2,3,"));
        let nested = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![
                "{{#outer}}{{#inner}}{{.}}{{/inner}};{{/outer}}",
                r#"{"outer":[{"inner":[1,2]},{"inner":[3]}]}"#
            ],
        )?;
        assert_eq!(nested.as_deref(), Some("12;3;"));
        Ok(())
    }

    #[test]
    fn if_uses_truthiness() -> rusqlite::Result<()> {
        let conn = db()?;
        let text = concat!(
            "{{#a}}A{{/a}}{{^a}}!A{{/a}}",
            "{{#b}}B{{/b}}{{^b}}!B{{/b}}",
            "{{#c}}C{{/c}}{{^c}}!C{{/c}}",
            "{{#d}}D{{/d}}{{^d}}!D{{/d}}",
            "{{#e}}E{{/e}}{{^e}}!E{{/e}}"
        );
        let out = one(
            &conn,
            "select template_if(?1, ?2)",
            params![text, r#"{"a":1,"b":0,"c":"","d":[],"e":{}}"#],
        )?;
        assert_eq!(out.as_deref(), Some("A!B!C!DE"));
        Ok(())
    }

    #[test]
    fn partials_expand_recursively() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_partial(?1, ?2, ?3)",
            params![
                "{{>list}}|{{>missing}}",
                r#"{"row":"<li>{{name}}</li>","list":"{{>row}}{{>row}}"}"#,
                r#"{"name":"a"}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("<li>a</li><li>a</li>|{{>missing}}"));
        Ok(())
    }

    #[test]
    fn escape_html_leaves_braces_alone() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_escape_html(?1)",
            params![r#"<b>{{x}}</b> & "q" 'r'"#],
        )?;
        assert_eq!(
            out.as_deref(),
            Some("&lt;b&gt;{{x}}&lt;/b&gt; &amp; &quot;q&quot; &#39;r&#39;")
        );
        Ok(())
    }

    #[test]
    fn compile_normalizes_placeholder_whitespace() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_compile(?1)",
            params!["Hi  {{  name  }} {{ key | upper }} {{# items }}x{{/ items }} $ {bad} ${ k }"],
        )?;
        assert_eq!(
            out.as_deref(),
            Some("Hi  {{name}} {{key|upper}} {{#items}}x{{/items}} $ {bad} ${k}")
        );
        let quoted = one(
            &conn,
            "select template_compile(?1)",
            params![r#"{{ key | default : "a b" }}"#],
        )?;
        assert_eq!(quoted.as_deref(), Some(r#"{{key|default:"a b"}}"#));
        Ok(())
    }

    #[test]
    fn invalid_json_yields_null() -> rusqlite::Result<()> {
        let conn = db()?;
        let bad = one(&conn, "select template_filter('{{a}}', 'not json')", ())?;
        assert_eq!(bad, None);
        let not_object = one(&conn, "select template_loop('x', '[1]')", ())?;
        assert_eq!(not_object, None);
        let bad_partials = one(&conn, "select template_partial('x', '[1]', '{}')", ())?;
        assert_eq!(bad_partials, None);
        Ok(())
    }

    // --- deeper edge cases -------------------------------------------------

    #[test]
    fn nested_sections_expand_recursively() -> rusqlite::Result<()> {
        let conn = db()?;
        let nested = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![
                "{{#rows}}[{{#cells}}{{.}}|{{/cells}}]{{/rows}}",
                r#"{"rows":[{"cells":[1,2]},{"cells":[3]}]}"#
            ],
        )?;
        assert_eq!(nested.as_deref(), Some("[1|2|][3|]"));
        // The inner section shadows the outer one with the same key.
        let same_key = one(
            &conn,
            "select template_loop(?1, ?2)",
            params!["{{#a}}{{#a}}{{.}}{{/a}};{{/a}}", r#"{"a":[1,2]}"#],
        )?;
        assert_eq!(same_key.as_deref(), Some("12;12;"));
        Ok(())
    }

    #[test]
    fn undefined_keys_and_sections_keep_their_text() -> rusqlite::Result<()> {
        let conn = db()?;
        let filter = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["{{a.b.c}} {{a.b.c | upper}}", r#"{"a":null}"#],
        )?;
        assert_eq!(filter.as_deref(), Some("{{a.b.c}} {{a.b.c | upper}}"));
        let loop_out = one(
            &conn,
            "select template_loop(?1, ?2)",
            params!["x{{#missing}}y{{/missing}}z", "{}"],
        )?;
        assert_eq!(loop_out.as_deref(), Some("xz"));
        let if_out = one(
            &conn,
            "select template_if(?1, ?2)",
            params!["{{#missing}}a{{/missing}}{{^missing}}b{{/missing}}", "{}"],
        )?;
        assert_eq!(if_out.as_deref(), Some("b"));
        Ok(())
    }

    #[test]
    fn empty_keys_stay_literal() -> rusqlite::Result<()> {
        let conn = db()?;
        let filter = one(
            &conn,
            "select template_filter(?1, ?2)",
            params!["{{}} ${} {{ | upper }}", "{}"],
        )?;
        assert_eq!(filter.as_deref(), Some("{{}} ${} {{ | upper }}"));
        let loop_out = one(
            &conn,
            "select template_loop(?1, ?2)",
            params!["a{{}}b${}c", "{}"],
        )?;
        assert_eq!(loop_out.as_deref(), Some("a{{}}b${}c"));
        Ok(())
    }

    #[test]
    fn quoted_filter_arguments_keep_pipes_and_escapes() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_filter(?1, ?2)",
            params![
                r#"{{a | default:"x|y"}}/{{b | default:"q\"z"}}/{{c | default:"s\\t"}}"#,
                "{}"
            ],
        )?;
        assert_eq!(out.as_deref(), Some("x|y/q\"z/s\\t"));
        Ok(())
    }

    #[test]
    fn compile_keeps_quoted_spaces_and_handles_empty_tags() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_compile(?1)",
            params![r#"{{}} {{   }} ${  } "{{a}}""#],
        )?;
        assert_eq!(out.as_deref(), Some(r#"{{}} {{}} ${} "{{a}}""#));
        let quoted = one(
            &conn,
            "select template_compile(?1)",
            params![r#"{{ k | default : "a\"b" }}"#],
        )?;
        assert_eq!(quoted.as_deref(), Some(r#"{{k|default:"a\"b"}}"#));
        Ok(())
    }

    #[test]
    fn partials_respect_depth_and_value_types() -> rusqlite::Result<()> {
        let conn = db()?;
        // p0 -> p1 -> ... -> p15 -> p16; expansion stops before p16 at depth 16.
        let mut partials = String::from("{");
        for i in 0..16 {
            if i > 0 {
                partials.push(',');
            }
            partials.push_str("\"p");
            partials.push_str(&i.to_string());
            partials.push_str("\":\"{{>p");
            partials.push_str(&(i + 1).to_string());
            partials.push_str("}}\"");
        }
        partials.push_str(",\"p16\":\"x\"}");
        let out = one(
            &conn,
            "select template_partial('{{>p0}}', ?1, '{}')",
            params![partials],
        )?;
        assert_eq!(out.as_deref(), Some("{{>p16}}"));
        let typed = one(
            &conn,
            "select template_partial(?1, ?2, '{}')",
            params!["{{>n}}|{{>s}}", r#"{"n":1,"s":"ok"}"#],
        )?;
        assert_eq!(typed.as_deref(), Some("{{>n}}|ok"));
        Ok(())
    }

    #[test]
    fn huge_output_is_capped() -> rusqlite::Result<()> {
        let conn = db()?;
        let body = "x".repeat(4096);
        let text = format!("{{{{#items}}}}{}{{{{/items}}}}", body);
        let items = "1,".repeat(10_000);
        let vars = format!(r#"{{"items":[{}]}}"#, items.trim_end_matches(','));
        let out = one(&conn, "select template_loop(?1, ?2)", params![text, vars])?;
        let out = out.expect("template_loop returns text");
        let cap = 16 * 1024 * 1024;
        assert!(out.len() >= cap, "expected the cap, got {}", out.len());
        assert!(
            out.len() < cap + body.len() + 8,
            "expected to stop soon after the cap, got {}",
            out.len()
        );
        assert!(out.bytes().all(|b| b == b'x'));
        Ok(())
    }

    #[test]
    fn invalid_json_variants_yield_null() -> rusqlite::Result<()> {
        let conn = db()?;
        for bad in ["", "{}x", "null", "[1]", r#"{"a":}"#] {
            let out = one(&conn, "select template_filter('{{a}}', ?1)", params![bad])?;
            assert_eq!(out, None, "filter input {:?}", bad);
            let out = one(&conn, "select template_loop('x', ?1)", params![bad])?;
            assert_eq!(out, None, "loop input {:?}", bad);
            let out = one(&conn, "select template_if('x', ?1)", params![bad])?;
            assert_eq!(out, None, "if input {:?}", bad);
            let out = one(
                &conn,
                "select template_partial('x', '{}', ?1)",
                params![bad],
            )?;
            assert_eq!(out, None, "partial input {:?}", bad);
        }
        Ok(())
    }

    #[test]
    fn unclosed_openers_stay_literal() -> rusqlite::Result<()> {
        let conn = db()?;
        let braces = "{{".repeat(10_000);
        for sql in [
            "select template_filter(?1, '{}')",
            "select template_loop(?1, '{}')",
            "select template_if(?1, '{}')",
            "select template_compile(?1)",
        ] {
            let out = one(&conn, sql, params![braces])?;
            assert_eq!(out.as_deref(), Some(braces.as_str()), "{}", sql);
        }
        let dollars = "${".repeat(10_000);
        let out = one(&conn, "select template_compile(?1)", params![dollars])?;
        assert_eq!(out.as_deref(), Some(dollars.as_str()));
        Ok(())
    }

    #[test]
    fn unicode_keys_and_values_round_trip() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![
                "{{#項目}}{{名前}}🎉{{/項目}}",
                r#"{"項目":[{"名前":"あ"},{"名前":"い"}]}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("あ🎉い🎉"));
        Ok(())
    }

    #[test]
    fn deep_nesting_stops_at_the_depth_limit() -> rusqlite::Result<()> {
        let conn = db()?;
        let text = format!("{}x{}", "{{#a}}".repeat(100), "{{/a}}".repeat(100));
        let out = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![text, r#"{"a":1}"#],
        )?;
        let out = out.expect("template_loop returns text");
        assert!(out.contains('x'));
        assert!(out.contains("{{#a}}"), "depth limit should leave tags");
        let out = one(
            &conn,
            "select template_if(?1, ?2)",
            params![text, r#"{"a":1}"#],
        )?;
        let out = out.expect("template_if returns text");
        assert!(out.contains('x'));
        assert!(out.contains("{{#a}}"), "depth limit should leave tags");
        Ok(())
    }

    #[test]
    fn scopes_fall_back_to_enclosing_values() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_if(?1, ?2)",
            params![
                "{{#user}}{{name}}@{{company}}{{/user}}",
                r#"{"company":"ACME","user":{"name":"Ada"}}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("Ada@ACME"));
        let inverted = one(
            &conn,
            "select template_if(?1, ?2)",
            params![
                "{{^items}}empty{{/items}}{{#items}}{{.}}{{/items}}",
                r#"{"items":[]}"#
            ],
        )?;
        assert_eq!(inverted.as_deref(), Some("empty"));
        Ok(())
    }

    #[test]
    fn loop_renders_objects_once_and_skips_falsy_scalars() -> rusqlite::Result<()> {
        let conn = db()?;
        let out = one(
            &conn,
            "select template_loop(?1, ?2)",
            params![
                "{{#obj}}{{a}}{{/obj}}|{{#zero}}z{{/zero}}|{{#s}}s{{/s}}",
                r#"{"obj":{"a":1},"zero":0,"s":"x"}"#
            ],
        )?;
        assert_eq!(out.as_deref(), Some("1||s"));
        Ok(())
    }
}
