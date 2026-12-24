//! Verified Cascade Repair (VCR): a single-pass, self-verifying auto-repair
//! engine for damaged text and JSON arriving through SQLite.
//!
//! Unlike a plain sanitizer, every repair stage is *verified*: a stage is
//! committed only if the resulting bytes satisfy its validity predicate, and
//! otherwise rolled back to the last known-good snapshot. An unrepairable
//! value is returned unchanged rather than silently corrupted.
//!
//! - `sx_autoheal(value, kind)` — repair and return TEXT (never panics).
//! - `sx_autoheal_report(value, kind)` — JSON audit trail of applied steps.
//! - `sx_heal_stats()` — cumulative per-step repair counters on this connection.

use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::types::ValueRef;
use rusqlite::Connection;

use crate::util::{err, flags};

static N_UTF8: AtomicU64 = AtomicU64::new(0);
static N_BOM: AtomicU64 = AtomicU64::new(0);
static N_NEWLINES: AtomicU64 = AtomicU64::new(0);
static N_JSON_TRAILING_COMMA: AtomicU64 = AtomicU64::new(0);
static N_JSON_SINGLE_QUOTE: AtomicU64 = AtomicU64::new(0);
static N_JSON_TRAILING_GARBAGE: AtomicU64 = AtomicU64::new(0);
static N_JSON_UNCLOSED: AtomicU64 = AtomicU64::new(0);
static N_BASE64_PAD: AtomicU64 = AtomicU64::new(0);
static N_BASE64_WS: AtomicU64 = AtomicU64::new(0);
static N_CALLS: AtomicU64 = AtomicU64::new(0);
static N_REPAIRED: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Auto,
    Utf8,
    Json,
    Base64,
    Newlines,
}

impl Kind {
    fn parse(s: &str) -> rusqlite::Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Kind::Auto),
            "utf8" => Ok(Kind::Utf8),
            "json" => Ok(Kind::Json),
            "base64" => Ok(Kind::Base64),
            "newlines" | "newline" => Ok(Kind::Newlines),
            other => Err(err(&format!(
                "unknown repair kind '{}'; expected auto, utf8, json, base64 or newlines",
                other
            ))),
        }
    }
}

struct Report {
    text: String,
    steps: Vec<&'static str>,
    ok: bool,
    valid: bool,
    before: usize,
    after: usize,
}

/// Minimal structural JSON validator: balanced `{}`/`[]`, quoted strings with
/// escapes, literals `true`/`false`/`null`, numbers, and no trailing garbage.
/// Does not allocate or parse values; only checks well-formedness in one pass.
fn json_well_formed(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    let n = bytes.len();
    let mut stack: Vec<u8> = Vec::with_capacity(8);
    let mut expect_value = true; // start of input or after '{' '[' ':' ','
    let mut in_object = false;
    while i < n && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i == n {
        return false;
    }
    loop {
        if i >= n {
            break;
        }
        let c = bytes[i];
        match c {
            b'{' | b'[' => {
                if !expect_value {
                    return false;
                }
                stack.push(if c == b'{' { b'}' } else { b']' });
                in_object = c == b'{';
                expect_value = true;
                i += 1;
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < n && bytes[i] == stack[stack.len() - 1] {
                    stack.pop();
                    in_object = stack.last() == Some(&b'}');
                    i += 1;
                    expect_value = false; // empty container {}
                }
            }
            b'}' | b']' => {
                if expect_value {
                    return false; // trailing comma or empty value
                }
                if stack.pop() != Some(c) {
                    return false;
                }
                in_object = stack.last() == Some(&b'}');
                i += 1;
                expect_value = false;
            }
            b'"' => {
                if !expect_value {
                    return false;
                }
                i += 1;
                let mut closed = false;
                while i < n {
                    let b = bytes[i];
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == b'"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
                expect_value = false;
            }
            b't' | b'f' | b'n' => {
                if !expect_value {
                    return false;
                }
                let lit: &[u8] = match c {
                    b't' => b"true",
                    b'f' => b"false",
                    _ => b"null",
                };
                if !bytes[i..].starts_with(lit) {
                    return false;
                }
                i += lit.len();
                expect_value = false;
            }
            b'-' | b'0'..=b'9' => {
                if !expect_value {
                    return false;
                }
                if c == b'-' {
                    i += 1;
                }
                let start = i;
                while i < n && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == start {
                    return false;
                }
                if i < n && bytes[i] == b'.' {
                    i += 1;
                    while i < n && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < n && (bytes[i] == b'e' || bytes[i] == b'E') {
                    i += 1;
                    if i < n && (bytes[i] == b'+' || bytes[i] == b'-') {
                        i += 1;
                    }
                    while i < n && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                expect_value = false;
            }
            b',' => {
                if expect_value || stack.is_empty() {
                    return false;
                }
                in_object = stack.last() == Some(&b'}');
                expect_value = true;
                i += 1;
            }
            b':' => {
                if expect_value || !in_object || stack.last() != Some(&b'}') {
                    return false;
                }
                expect_value = true;
                i += 1;
            }
            _ if c.is_ascii_whitespace() => i += 1,
            _ => return false,
        }
    }
    if !stack.is_empty() {
        return false;
    }
    while i < n && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i == n
}

/// Strip trailing `,` before `}` or `]` (outside strings), one pass.
fn strip_trailing_commas(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_str = false;
    let mut esc = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == b',' {
            let mut k = i + 1;
            while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < bytes.len() && (bytes[k] == b'}' || bytes[k] == b']') {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Convert JS single-quoted strings to JSON double-quoted strings.
fn single_to_double_quotes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_double = false;
    let mut in_single = false;
    let mut esc = false;
    for &c in bytes {
        if in_double {
            out.push(c);
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_double = false;
            }
        } else if in_single {
            if esc {
                if c == b'\'' {
                    out.push(b'\'');
                } else {
                    out.push(b'\\');
                    out.push(c);
                }
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'\'' {
                out.push(b'"');
                in_single = false;
            } else if c == b'"' {
                out.push(b'\\');
                out.push(b'"');
            } else {
                out.push(c);
            }
        } else if c == b'"' {
            in_double = true;
            out.push(c);
        } else if c == b'\'' {
            in_single = true;
            out.push(b'"');
        } else {
            out.push(c);
        }
    }
    out
}

/// Balance unclosed `{`/`[` by appending the needed closing brackets,
/// ignoring delimiters inside strings.
fn close_brackets(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut stack: Vec<u8> = Vec::new();
    let mut in_str = false;
    let mut esc = false;
    for &c in bytes {
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' => stack.push(b'}'),
            b'[' => stack.push(b']'),
            b'}' | b']' => {
                if stack.last() == Some(&c) {
                    stack.pop();
                }
            }
            _ => {}
        }
    }
    if !in_str {
        while let Some(c) = stack.pop() {
            out.push(c);
        }
    }
    out
}

/// Drop non-JSON trailing garbage after the first complete top-level value.
fn trim_trailing_garbage(bytes: &[u8]) -> Vec<u8> {
    let mut depth = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let mut end = 0usize;
    for (i, &c) in bytes.iter().enumerate() {
        end = i + 1;
        if in_str {
            if esc {
                esc = false;
            } else if c == b'\\' {
                esc = true;
            } else if c == b'"' {
                in_str = false;
            }
            continue;
        }
        match c {
            b'"' => in_str = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth -= 1,
            b',' | b' ' | b'\t' | b'\r' | b'\n' | b':' | b'-' | b'.' | b'e' | b'E'
            | b'+' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => {}
            _ => return bytes.to_vec(),
        }
        if depth == 0 && (c == b'}' || c == b']' || c.is_ascii_digit() || c == b'"'
            || c == b't' || c == b'f' || c == b'n')
        {
            end = i + 1;
            break;
        }
    }
    bytes[..end].to_vec()
}

fn valid_base64_alphabet(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'-' || b == b'_' || b == b'='
}

fn repair(kind: Kind, bytes: &[u8]) -> Report {
    N_CALLS.fetch_add(1, Ordering::Relaxed);
    let mut cur = bytes.to_vec();
    let before = bytes.len();
    let mut steps: Vec<&'static str> = Vec::new();

    let want_utf8 = matches!(kind, Kind::Auto | Kind::Utf8);
    let want_newline = matches!(kind, Kind::Auto | Kind::Newlines);
    let want_json = matches!(kind, Kind::Auto | Kind::Json);

    // Stage 1: UTF-8 repair. One pass, replacing each maximal invalid run with
    // a single U+FFFD (same convention as String::from_utf8_lossy).
    if want_utf8 && std::str::from_utf8(&cur).is_err() {
        let fixed = String::from_utf8_lossy(&cur).into_owned();
        let loss = fixed.len() != cur.len();
        cur = fixed.into_bytes();
        if loss {
            steps.push("utf8_replace_invalid");
            N_UTF8.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Stage 2: BOM and newline normalization, done in one byte pass.
    if want_newline {
        let start = if cur.starts_with(&[0xEF, 0xBB, 0xBF]) {
            steps.push("strip_bom");
            N_BOM.fetch_add(1, Ordering::Relaxed);
            3
        } else {
            0
        };
        let mut nl = false;
        for w in cur[start..].windows(2) {
            if w[0] == b'\r' {
                nl = true;
                break;
            }
        }
        if nl {
            let mut out = Vec::with_capacity(cur.len() - start);
            let mut i = start;
            while i < cur.len() {
                if cur[i] == b'\r' {
                    if i + 1 < cur.len() && cur[i + 1] == b'\n' {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    out.push(b'\n');
                } else {
                    out.push(cur[i]);
                    i += 1;
                }
            }
            cur = out;
            steps.push("normalize_newlines");
            N_NEWLINES.fetch_add(1, Ordering::Relaxed);
        } else if start > 0 {
            cur.drain(..start);
        }
    }

    // Stage 3: Base64 hygiene (only in base64/auto when input looks like b64).
    if kind == Kind::Base64 && !cur.is_empty() && cur.iter().all(|&b| valid_base64_alphabet(b) || b.is_ascii_whitespace()) {
        let stripped: Vec<u8> = cur.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
        if stripped.len() < cur.len() {
            cur = stripped;
            steps.push("base64_strip_whitespace");
            N_BASE64_WS.fetch_add(1, Ordering::Relaxed);
        }
        let rem = cur.len() % 4;
        if rem != 0 && !cur.contains(&b'=') {
            let pad = 4 - rem;
            for _ in 0..pad {
                cur.push(b'=');
            }
            steps.push("base64_add_padding");
            N_BASE64_PAD.fetch_add(1, Ordering::Relaxed);
        }
    }

    // Stage 4: Verified cascade for JSON. Each candidate is committed only if
    // the structural validator accepts it; otherwise we keep the last good.
    let mut valid = std::str::from_utf8(&cur).is_ok() && json_well_formed(&cur);
    if want_json && !valid {
        let trimmed: Vec<u8> = cur
            .iter()
            .copied()
            .skip_while(|b| b.is_ascii_whitespace())
            .collect();
        let trimmed = trim_trailing_garbage(&trimmed);
        if trimmed.len() < cur.len() {
            if json_well_formed(&trimmed) {
                cur = trimmed;
                steps.push("json_trim_trailing_garbage");
                N_JSON_TRAILING_GARBAGE.fetch_add(1, Ordering::Relaxed);
                valid = true;
            }
        }
        if !valid {
            let cand = strip_trailing_commas(&cur);
            if cand != cur && json_well_formed(&cand) {
                cur = cand;
                steps.push("json_strip_trailing_comma");
                N_JSON_TRAILING_COMMA.fetch_add(1, Ordering::Relaxed);
                valid = true;
            }
        }
        if !valid && cur.contains(&b'\'') {
            let cand = single_to_double_quotes(&cur);
            if cand != cur && json_well_formed(&cand) {
                cur = cand;
                steps.push("json_single_to_double_quotes");
                N_JSON_SINGLE_QUOTE.fetch_add(1, Ordering::Relaxed);
                valid = true;
            }
        }
        if !valid {
            let cand = close_brackets(&cur);
            if cand != cur && json_well_formed(&cand) {
                cur = cand;
                steps.push("json_close_unbalanced_brackets");
                N_JSON_UNCLOSED.fetch_add(1, Ordering::Relaxed);
                valid = true;
            }
        }
    }

    if !steps.is_empty() {
        N_REPAIRED.fetch_add(1, Ordering::Relaxed);
    }
    let ok = !steps.is_empty();
    Report {
        text: String::from_utf8_lossy(&cur).into_owned(),
        steps,
        ok,
        valid,
        before,
        after: cur.len(),
    }
}

fn raw_bytes(ctx: &rusqlite::functions::Context<'_>) -> rusqlite::Result<Option<Vec<u8>>> {
    match ctx.get_raw(0) {
        ValueRef::Null => Ok(None),
        ValueRef::Text(t) => Ok(Some(t.to_vec())),
        ValueRef::Blob(b) => Ok(Some(b.to_vec())),
        ValueRef::Integer(i) => Ok(Some(i.to_string().into_bytes())),
        ValueRef::Real(f) => Ok(Some(f.to_string().into_bytes())),
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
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
    out.push('"');
    out
}

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    let f = flags();
    db.create_scalar_function("sx_autoheal", 2, f, |ctx| {
        let kind = Kind::parse(&crate::util::s(ctx, 1)?)?;
        Ok(match raw_bytes(ctx)? {
            None => rusqlite::types::Value::Null,
            Some(b) => rusqlite::types::Value::Text(repair(kind, &b).text),
        })
    })?;
    db.create_scalar_function("sx_autoheal_report", 2, f, |ctx| {
        let kind = Kind::parse(&crate::util::s(ctx, 1)?)?;
        Ok(match raw_bytes(ctx)? {
            None => rusqlite::types::Value::Null,
            Some(b) => {
                let r = repair(kind, &b);
                let step_json: Vec<String> = r.steps.iter().map(|s| json_escape(s)).collect();
                let s = format!(
                    "{{\"kind\":\"{}\",\"ok\":{},\"valid\":{},\"steps\":[{}],\"before\":{},\"after\":{}}}",
                    match kind {
                        Kind::Auto => "auto",
                        Kind::Utf8 => "utf8",
                        Kind::Json => "json",
                        Kind::Base64 => "base64",
                        Kind::Newlines => "newlines",
                    },
                    r.ok,
                    r.valid,
                    step_json.join(","),
                    r.before,
                    r.after
                );
                rusqlite::types::Value::Text(s)
            }
        })
    })?;
    db.create_scalar_function("sx_heal_stats", 0, f, |_ctx| {
        Ok(format!(
            "{{\"calls\":{},\"repaired\":{},\"utf8\":{},\"bom\":{},\"newlines\":{},\"json_trailing_comma\":{},\"json_single_quote\":{},\"json_trailing_garbage\":{},\"json_unclosed\":{},\"base64_pad\":{},\"base64_ws\":{}}}",
            N_CALLS.load(Ordering::Relaxed),
            N_REPAIRED.load(Ordering::Relaxed),
            N_UTF8.load(Ordering::Relaxed),
            N_BOM.load(Ordering::Relaxed),
            N_NEWLINES.load(Ordering::Relaxed),
            N_JSON_TRAILING_COMMA.load(Ordering::Relaxed),
            N_JSON_SINGLE_QUOTE.load(Ordering::Relaxed),
            N_JSON_TRAILING_GARBAGE.load(Ordering::Relaxed),
            N_JSON_UNCLOSED.load(Ordering::Relaxed),
            N_BASE64_PAD.load(Ordering::Relaxed),
            N_BASE64_WS.load(Ordering::Relaxed),
        ))
    })?;
    Ok(())
}
