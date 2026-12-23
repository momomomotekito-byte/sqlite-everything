//! Redaction of personal data in text and JSON.
//!
//! Registers six scalar functions on the connection:
//!
//! * `redact_text(text[, style])` - replaces every detected PII span.
//! * `redact_json(doc[, style])` - walks a JSON tree and redacts string
//!   values only; object keys are left untouched.
//! * `pii_find(text)` - JSON array of `{"type", "start", "end"}` objects.
//! * `pii_types(text)` - the detected type names joined with `|`, in order
//!   of first appearance.
//!
//! Styles are `mask` (the default) and `token`. `mask` keeps a hint of the
//! original (`a***@example.com`, `****-****-****-1234`) while `token` swaps
//! the span for a tag such as `[EMAIL]` or `[PHONE]`.
//!
//! Detectors cover e-mail addresses, phone numbers (international and
//! Japanese domestic), Luhn-valid card numbers, IPv4 and IPv6 addresses,
//! URL userinfo, JSON Web Tokens, AWS-style access key ids, PEM private-key
//! headers and MyNumber-shaped 12 digit runs.
//!
//! `start`/`end` in `pii_find` count Unicode scalar values (the same unit as
//! a Python string slice), so `text[start:end]` is the detected span.
//!
//! NULL propagates as NULL; a non-text argument is an error.

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::{functions::Context, Connection, Result};
use serde_json::{json, Value};

use crate::util::{err, flags};

/// Registers the redact scalar functions on the connection.
pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("redact_text", 1, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        Ok(text.map(|t| redact(&t, Style::Mask)))
    })?;
    db.create_scalar_function("redact_text", 2, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        let style = style_arg(ctx, 1);
        Ok(text.map(|t| redact(&t, style)))
    })?;
    db.create_scalar_function("redact_json", 1, flags(), |ctx| {
        let doc = text_arg(ctx, 0)?;
        doc.map(|d| redact_json(&d, Style::Mask)).transpose()
    })?;
    db.create_scalar_function("redact_json", 2, flags(), |ctx| {
        let doc = text_arg(ctx, 0)?;
        let style = style_arg(ctx, 1);
        doc.map(|d| redact_json(&d, style)).transpose()
    })?;
    db.create_scalar_function("pii_find", 1, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        Ok(text.map(|t| pii_find(&t)))
    })?;
    db.create_scalar_function("pii_types", 1, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        Ok(text.map(|t| pii_types(&t)))
    })?;
    Ok(())
}

/// TEXT argument: NULL stays NULL, anything non-text is an error.
fn text_arg(ctx: &Context<'_>, i: usize) -> Result<Option<String>> {
    ctx.get::<Option<String>>(i)
        .map_err(|_| err("expected a text argument"))
}

/// Optional `style` argument; unknown values fall back to `mask`.
fn style_arg(ctx: &Context<'_>, i: usize) -> Style {
    match ctx.get::<Option<String>>(i) {
        Ok(Some(s)) if s.eq_ignore_ascii_case("token") => Style::Token,
        _ => Style::Mask,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Mask,
    Token,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Email,
    Phone,
    CreditCard,
    Ipv4,
    Ipv6,
    UrlUserinfo,
    Jwt,
    AwsKey,
    PrivateKey,
    MyNumber,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Email => "email",
            Kind::Phone => "phone",
            Kind::CreditCard => "credit_card",
            Kind::Ipv4 => "ipv4",
            Kind::Ipv6 => "ipv6",
            Kind::UrlUserinfo => "url_userinfo",
            Kind::Jwt => "jwt",
            Kind::AwsKey => "aws_key",
            Kind::PrivateKey => "private_key",
            Kind::MyNumber => "mynumber",
        }
    }

    /// Larger wins when two detections overlap.
    fn priority(self) -> u8 {
        match self {
            Kind::PrivateKey => 90,
            Kind::Jwt => 80,
            Kind::UrlUserinfo => 70,
            Kind::AwsKey => 60,
            Kind::Email => 50,
            Kind::CreditCard => 40,
            Kind::Ipv6 => 35,
            Kind::Ipv4 => 30,
            Kind::Phone => 20,
            Kind::MyNumber => 10,
        }
    }

    fn token(self) -> String {
        format!("[{}]", self.name().to_ascii_uppercase())
    }
}

#[derive(Clone, Copy, Debug)]
struct Hit {
    start: usize,
    end: usize,
    kind: Kind,
}

// --- public behaviour -------------------------------------------------------

fn redact(text: &str, style: Style) -> String {
    let hits = resolve(detect(text));
    if hits.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for hit in &hits {
        out.push_str(&text[last..hit.start]);
        out.push_str(&replacement(hit.kind, &text[hit.start..hit.end], style));
        last = hit.end;
    }
    out.push_str(&text[last..]);
    out
}

fn pii_find(text: &str) -> String {
    let hits = resolve(detect(text));
    let mut offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    offsets.push(text.len());
    let entries: Vec<Value> = hits
        .iter()
        .map(|hit| {
            let start = offsets.binary_search(&hit.start).unwrap_or(0);
            let end = offsets.binary_search(&hit.end).unwrap_or(0);
            json!({ "type": hit.kind.name(), "start": start, "end": end })
        })
        .collect();
    Value::Array(entries).to_string()
}

fn pii_types(text: &str) -> String {
    let mut seen: Vec<Kind> = Vec::new();
    for hit in resolve(detect(text)) {
        if !seen.contains(&hit.kind) {
            seen.push(hit.kind);
        }
    }
    seen.iter().map(|k| k.name()).collect::<Vec<_>>().join("|")
}

fn redact_json(doc: &str, style: Style) -> Result<String> {
    let value: Value =
        serde_json::from_str(doc).map_err(|e| err(&format!("invalid JSON document: {e}")))?;
    Ok(walk_json(&value, style).to_string())
}

fn walk_json(value: &Value, style: Style) -> Value {
    match value {
        Value::String(s) => Value::String(redact(s, style)),
        Value::Array(items) => Value::Array(items.iter().map(|v| walk_json(v, style)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), walk_json(v, style)))
                .collect(),
        ),
        other => other.clone(),
    }
}

// --- detection --------------------------------------------------------------

fn detect(text: &str) -> Vec<Hit> {
    let mut hits = Vec::new();
    for m in private_key_re().find_iter(text) {
        hits.push(Hit {
            start: m.start(),
            end: m.end(),
            kind: Kind::PrivateKey,
        });
    }
    for m in jwt_re().find_iter(text) {
        hits.push(Hit {
            start: m.start(),
            end: m.end(),
            kind: Kind::Jwt,
        });
    }
    for caps in url_re().captures_iter(text) {
        if let Some(m) = caps.get(1) {
            hits.push(Hit {
                start: m.start(),
                end: m.end(),
                kind: Kind::UrlUserinfo,
            });
        }
    }
    for m in aws_key_re().find_iter(text) {
        hits.push(Hit {
            start: m.start(),
            end: m.end(),
            kind: Kind::AwsKey,
        });
    }
    for m in email_re().find_iter(text) {
        hits.push(Hit {
            start: m.start(),
            end: m.end(),
            kind: Kind::Email,
        });
    }
    detect_ipv4(text, &mut hits);
    detect_ipv6(text, &mut hits);
    detect_number_runs(text, &mut hits);
    hits
}

/// Sorts by position and drops detections that overlap an earlier, stronger
/// one. The result is non-overlapping and in source order.
fn resolve(mut hits: Vec<Hit>) -> Vec<Hit> {
    hits.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then(b.kind.priority().cmp(&a.kind.priority()))
            .then((b.end - b.start).cmp(&(a.end - a.start)))
    });
    let mut out: Vec<Hit> = Vec::new();
    for hit in hits {
        match out.last() {
            Some(last) if hit.start < last.end => {}
            _ => out.push(hit),
        }
    }
    out
}

fn detect_ipv4(text: &str, out: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    for m in ipv4_re().find_iter(text) {
        let (start, end) = (m.start(), m.end());
        // Part of a longer dotted sequence ("1.2.3.4.5") is a version, not an IP.
        if start > 0 && bytes[start - 1] == b'.' {
            continue;
        }
        if end < bytes.len()
            && bytes[end] == b'.'
            && bytes.get(end + 1).is_some_and(|b| b.is_ascii_digit())
        {
            continue;
        }
        if valid_ipv4(m.as_str()) {
            out.push(Hit {
                start,
                end,
                kind: Kind::Ipv4,
            });
        }
    }
}

fn valid_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && (p.len() == 1 || !p.starts_with('0'))
                && p.parse::<u16>().is_ok_and(|v| v <= 255)
        })
}

fn detect_ipv6(text: &str, out: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !is_hex(bytes[i]) && bytes[i] != b':' {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < bytes.len() && (is_hex(bytes[end]) || bytes[end] == b':') {
            end += 1;
        }
        let start = i;
        i = end;
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        // A single trailing colon belongs to the surrounding prose.
        while end > start && bytes[end - 1] == b':' && !(end >= start + 2 && bytes[end - 2] == b':')
        {
            end -= 1;
        }
        // IPv4-mapped forms ("::ffff:192.0.2.128"): the dotted tail is part of
        // the address, so consume it and validate the two halves together.
        let mut v4_end = end;
        if end < bytes.len() && bytes[end] == b'.' {
            let mut k = end;
            let mut octets = 0;
            while octets < 3 && k < bytes.len() && bytes[k] == b'.' {
                let mut d = k + 1;
                while d < bytes.len() && bytes[d].is_ascii_digit() {
                    d += 1;
                }
                if d == k + 1 || d - (k + 1) > 3 {
                    break;
                }
                k = d;
                octets += 1;
            }
            if octets == 3 {
                v4_end = k;
            }
        }
        if v4_end > end {
            let candidate = &text[start..v4_end];
            if let Some(colon) = candidate.rfind(':') {
                if valid_ipv4(&candidate[colon + 1..]) && valid_ipv6_prefix(&candidate[..colon + 1])
                {
                    out.push(Hit {
                        start,
                        end: v4_end,
                        kind: Kind::Ipv6,
                    });
                }
            }
        } else if end > start && valid_ipv6(&text[start..end]) {
            out.push(Hit {
                start,
                end,
                kind: Kind::Ipv6,
            });
        }
    }
}

/// Validates the IPv6 half of an IPv4-mapped address: `prefix` ends with `:`
/// and the embedded IPv4 address occupies two of the eight groups.
fn valid_ipv6_prefix(prefix: &str) -> bool {
    if prefix.len() > 45 || prefix.contains(":::") || prefix.matches("::").count() > 1 {
        return false;
    }
    let compressed = prefix.contains("::");
    let mut groups = 0usize;
    for part in prefix.split(':') {
        if part.is_empty() {
            if !compressed {
                return false;
            }
            continue;
        }
        if part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        groups += 1;
    }
    if compressed {
        groups + 2 <= 8
    } else {
        groups + 2 == 8
    }
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn valid_ipv6(s: &str) -> bool {
    if s.len() > 45 || s.contains(":::") {
        return false;
    }
    let colons = s.matches(':').count();
    if colons < 2 {
        return false;
    }
    let compressed = s.contains("::");
    if s.matches("::").count() > 1 {
        return false;
    }
    let mut groups = 0usize;
    for part in s.split(':') {
        if part.is_empty() {
            // Only the "::" shortcut may produce empty groups.
            if !compressed {
                return false;
            }
            continue;
        }
        if part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        groups += 1;
    }
    if compressed {
        groups <= 7
    } else {
        groups == 8
    }
}

/// Scans digit runs (digits plus `-`, space and parentheses) and classifies
/// them as card numbers, phone numbers or MyNumber-shaped runs.
fn detect_number_runs(text: &str, out: &mut Vec<Hit>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if !(c.is_ascii_digit() || c == b'+' || c == b'(') {
            i += 1;
            continue;
        }
        if i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'.')
        {
            i += 1;
            continue;
        }
        let start = i;
        let mut j = i;
        if bytes[j] == b'+' || bytes[j] == b'(' {
            j += 1;
        }
        while j < bytes.len() {
            let c = bytes[j];
            if c.is_ascii_digit() || c == b'-' || c == b' ' || c == b'(' || c == b')' {
                j += 1;
            } else {
                break;
            }
        }
        let mut end = j;
        while end > start && !bytes[end - 1].is_ascii_digit() {
            end -= 1;
        }
        if end <= start {
            i = start + 1;
            continue;
        }
        i = end;
        // A run that is the integer part of a decimal is not PII on its own.
        if end < bytes.len()
            && bytes[end] == b'.'
            && bytes.get(end + 1).is_some_and(|b| b.is_ascii_digit())
        {
            continue;
        }
        let slice = &text[start..end];
        let digits: String = slice.chars().filter(|c| c.is_ascii_digit()).collect();
        let n = digits.len();
        let plus = slice.starts_with('+');
        let groups = group_lengths(slice);
        let starts_zero = digits.starts_with('0');

        if !plus && (13..=19).contains(&n) && luhn(&digits) && has_variety(&digits) {
            out.push(Hit {
                start,
                end,
                kind: Kind::CreditCard,
            });
            continue;
        }
        if is_phone_like(n, plus, starts_zero, &groups) {
            out.push(Hit {
                start,
                end,
                kind: Kind::Phone,
            });
            continue;
        }
        if !plus
            && n == 12
            && (groups.len() == 1 || (groups.len() == 3 && groups.iter().all(|&g| g == 4)))
        {
            out.push(Hit {
                start,
                end,
                kind: Kind::MyNumber,
            });
        }
    }
}

fn group_lengths(slice: &str) -> Vec<usize> {
    slice
        .split(|c: char| !c.is_ascii_digit())
        .filter(|g| !g.is_empty())
        .map(|g| g.len())
        .collect()
}

fn is_phone_like(n: usize, plus: bool, starts_zero: bool, groups: &[usize]) -> bool {
    if !(7..=15).contains(&n) {
        return false;
    }
    // A single-digit group is only plausible as a country code at the front.
    if groups.len() > 1 && groups[1..].iter().any(|&g| g < 2) {
        return false;
    }
    if plus {
        return n >= 8;
    }
    if starts_zero {
        // Japanese domestic numbers: 10 digits (03-..., 0120-...) or 11 (090-...).
        return (10..=11).contains(&n);
    }
    // Other countries: require explicit grouping so random integers are safe.
    (10..=11).contains(&n) && groups.len() >= 3
}

fn luhn(digits: &str) -> bool {
    let mut sum = 0u32;
    let mut double = false;
    for c in digits.chars().rev() {
        let Some(mut d) = c.to_digit(10) else {
            return false;
        };
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum % 10 == 0
}

fn has_variety(digits: &str) -> bool {
    let mut chars = digits.chars();
    match chars.next() {
        Some(first) => chars.any(|c| c != first),
        None => false,
    }
}

// --- replacement ------------------------------------------------------------

fn replacement(kind: Kind, original: &str, style: Style) -> String {
    if style == Style::Token {
        return kind.token();
    }
    match kind {
        Kind::Email => mask_email(original),
        Kind::Phone | Kind::MyNumber => mask_digits(original, 4),
        Kind::CreditCard => mask_card(original),
        Kind::Ipv4 => {
            let first = original.split('.').next().unwrap_or("");
            format!("{first}.***.***.***")
        }
        Kind::Ipv6 => {
            let first = original.split(':').find(|g| !g.is_empty()).unwrap_or("");
            format!("{first}:****")
        }
        Kind::UrlUserinfo => {
            if original.contains(':') {
                "***:***".to_string()
            } else {
                "***".to_string()
            }
        }
        Kind::Jwt => format!("{}****", &original[..3.min(original.len())]),
        Kind::AwsKey => {
            let prefix: String = original.chars().take(4).collect();
            format!("{prefix}****************")
        }
        Kind::PrivateKey => "-----BEGIN **** PRIVATE KEY-----".to_string(),
    }
}

fn mask_email(original: &str) -> String {
    match original.split_once('@') {
        Some((local, domain)) => {
            let first = local.chars().next().map(String::from).unwrap_or_default();
            format!("{first}***@{domain}")
        }
        None => "***".to_string(),
    }
}

/// Masks every digit except the last `keep_last`.
fn mask_digits(original: &str, keep_last: usize) -> String {
    let total = original.chars().filter(|c| c.is_ascii_digit()).count();
    let mask_until = total.saturating_sub(keep_last);
    let mut seen = 0;
    let mut out = String::with_capacity(original.len());
    for c in original.chars() {
        if c.is_ascii_digit() {
            out.push(if seen < mask_until { '*' } else { c });
            seen += 1;
        } else {
            out.push(c);
        }
    }
    out
}

/// Masks all but the last four digits and regroups them from the right in
/// blocks of four (`****-****-****-1234`).
fn mask_card(original: &str) -> String {
    let digits: Vec<char> = original.chars().filter(|c| c.is_ascii_digit()).collect();
    let n = digits.len();
    let masked: String = digits
        .iter()
        .enumerate()
        .map(|(i, c)| if i + 4 < n { '*' } else { *c })
        .collect();
    let mut groups = Vec::new();
    let mut end = masked.len();
    while end > 0 {
        let start = end.saturating_sub(4);
        groups.push(&masked[start..end]);
        end = start;
    }
    groups.reverse();
    groups.join("-")
}

// --- compiled patterns ------------------------------------------------------

fn email_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"[A-Za-z0-9._%+\-]+@(?:[A-Za-z0-9](?:[A-Za-z0-9\-]*[A-Za-z0-9])?\.)+[A-Za-z]{2,}",
        )
        .unwrap()
    })
}

fn ipv4_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\d{1,3}(?:\.\d{1,3}){3}").unwrap())
}

fn jwt_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-]+").unwrap())
}

fn aws_key_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap())
}

fn url_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[A-Za-z][A-Za-z0-9+.\-]*://([^/\s@?#]+)@").unwrap())
}

fn private_key_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY[A-Z ]*-----").unwrap())
}
