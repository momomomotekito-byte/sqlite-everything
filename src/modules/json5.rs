//! JSON5 (https://json5.org) helpers built on a small self-contained parser
//! that covers the commonly used subset of the format.
//!
//! Supported syntax:
//!
//! - `//` line comments and `/* ... */` block comments
//! - trailing commas in objects and arrays
//! - single-quoted strings, with the JSON escapes plus `\'`, `\v`, `\0`,
//!   `\xXX` and `\uXXXX` (surrogate pairs are combined)
//! - unquoted object keys (Unicode letters and digits, `_` and `$`)
//! - hexadecimal numbers (`0x1F`), a leading `+`, and leading or trailing
//!   decimal points (`.5`, `5.`)
//! - `Infinity` and `NaN`, kept as the JSON strings `"Infinity"`,
//!   `"-Infinity"` and `"NaN"` because JSON numbers cannot hold them
//!
//! Deliberately not supported:
//!
//! - multi-line strings (a backslash before a line break). Silently joining
//!   lines hides mistakes, and `\n` expresses the same content without
//!   ambiguity, so a raw line break inside a string is rejected as well.
//! - unpaired surrogate escapes (`\uD800` without a low surrogate) and
//!   `\u{...}` code point escapes: Rust strings are valid UTF-8 and cannot
//!   represent lone surrogates.
//! - identifier escapes in unquoted keys (`\u0061`), unknown backslash
//!   escapes (`\q`), and `\0` followed by a digit.
//!
//! Malformed documents, NULL and non-text arguments yield NULL instead of an
//! error. `json5_parse` normalizes through serde_json, whose default map is a
//! BTreeMap, so object members come out sorted by key; `json5_keys` works on
//! the parser's ordered form and keeps document order.

use std::borrow::Cow;

use crate::util::{flags, s};
use rusqlite::functions::Context;
use serde_json::{Map, Number, Value};

/// Maximum nesting depth accepted, matching serde_json's default recursion
/// limit so hostile input cannot overflow the stack.
const MAX_DEPTH: usize = 128;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("json5_parse", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| parse_json5(&doc)))
    })?;
    db.create_scalar_function("json5_strip_comments", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| strip_comments(&doc)))
    })?;
    db.create_scalar_function("json5_has_trailing_comma", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| has_trailing_comma(&doc)))
    })?;
    db.create_scalar_function("json5_get", 2, flags(), |ctx| {
        Ok(match (text(ctx, 0), text(ctx, 1)) {
            (Some(doc), Some(pointer)) => get_json5(&doc, &pointer),
            _ => None,
        })
    })?;
    db.create_scalar_function("json5_keys", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| keys_json5(&doc)))
    })?;
    db.create_scalar_function("json5_array_len", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| array_len_json5(&doc)))
    })?;
    db.create_scalar_function("json5_pretty", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| pretty_json5(&doc)))
    })?;
    Ok(())
}

/// Reads a TEXT argument, turning NULL or non-text values into `None`.
fn text(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// Parsed JSON5 value. Objects keep their members as ordered pairs so
/// duplicate keys and document order survive until conversion.
enum Node {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    /// Converts to a serde_json value; duplicate object keys keep the last
    /// value, matching how JavaScript assignments behave.
    fn into_value(self) -> Value {
        match self {
            Node::Null => Value::Null,
            Node::Bool(b) => Value::Bool(b),
            Node::Number(n) => Value::Number(n),
            Node::String(text) => Value::String(text),
            Node::Array(items) => {
                Value::Array(items.into_iter().map(Node::into_value).collect())
            }
            Node::Object(pairs) => {
                let mut map = Map::new();
                for (key, value) in pairs {
                    map.insert(key, value.into_value());
                }
                Value::Object(map)
            }
        }
    }
}

/// Recursive-descent parser over a UTF-8 slice. `pos` is a byte offset kept on
/// char boundaries, so nothing is ever copied into a per-character buffer.
/// Every method returns `None` on malformed input; nothing here panics.
struct Parser<'a> {
    text: &'a str,
    pos: usize,
    /// Set while parsing when a comma is followed only by whitespace and the
    /// matching closing bracket, so `json5_has_trailing_comma` needs no
    /// second pass over the document.
    saw_trailing_comma: bool,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        Parser {
            text,
            pos: 0,
            saw_trailing_comma: false,
        }
    }

    /// Next character. ASCII is the common case, so it is read straight from
    /// the byte slice without UTF-8 decoding.
    fn peek(&self) -> Option<char> {
        match self.text.as_bytes().get(self.pos) {
            Some(&b) if b < 0x80 => Some(b as char),
            Some(_) => self.text[self.pos..].chars().next(),
            None => None,
        }
    }

    /// Character `offset` positions ahead, counted in characters.
    fn peek_at(&self, offset: usize) -> Option<char> {
        let bytes = self.text.as_bytes();
        let mut i = self.pos;
        let mut left = offset;
        loop {
            let b = *bytes.get(i)?;
            if left == 0 {
                return if b < 0x80 {
                    Some(b as char)
                } else {
                    self.text[i..].chars().next()
                };
            }
            i += if b < 0x80 {
                1
            } else {
                self.text[i..].chars().next()?.len_utf8()
            };
            left -= 1;
        }
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn eat(&mut self, expected: char) -> bool {
        match self.text.as_bytes().get(self.pos) {
            Some(&b) if b < 0x80 => {
                if expected.is_ascii() && b == expected as u8 {
                    self.pos += 1;
                    true
                } else {
                    false
                }
            }
            _ => match self.peek() {
                Some(c) if c == expected => {
                    self.pos += c.len_utf8();
                    true
                }
                _ => false,
            },
        }
    }

    /// Skips whitespace; JSON5 also treats a byte order mark as whitespace.
    /// ASCII whitespace is consumed byte-wise; anything else is decoded once.
    fn skip_ws(&mut self) {
        while let Some(&b) = self.text.as_bytes().get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
                continue;
            }
            if b < 0x80 {
                break;
            }
            let c = match self.text[self.pos..].chars().next() {
                Some(c) => c,
                None => break,
            };
            if c.is_whitespace() || c == '\u{FEFF}' {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
    }

    /// Consumes `word` exactly and reports whether it matched.
    fn eat_word(&mut self, word: &str) -> bool {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<Node> {
        if depth > MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            '{' => {
                self.pos += 1;
                self.parse_object(depth)
            }
            '[' => {
                self.pos += 1;
                self.parse_array(depth)
            }
            '"' | '\'' => Some(Node::String(self.parse_string()?)),
            't' => self.parse_keyword("true", Node::Bool(true)),
            'f' => self.parse_keyword("false", Node::Bool(false)),
            'n' => self.parse_keyword("null", Node::Null),
            '+' | '-' | '.' | '0'..='9' | 'I' | 'N' => self.parse_number(),
            _ => None,
        }
    }

    fn parse_keyword(&mut self, word: &str, node: Node) -> Option<Node> {
        if self.eat_word(word) {
            Some(node)
        } else {
            None
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<Node> {
        let mut pairs = Vec::new();
        loop {
            self.skip_ws();
            if self.eat('}') {
                return Some(Node::Object(pairs));
            }
            let key = match self.peek()? {
                '"' | '\'' => self.parse_string()?,
                _ => self.parse_identifier()?,
            };
            self.skip_ws();
            if !self.eat(':') {
                return None;
            }
            self.skip_ws();
            let value = self.parse_value(depth + 1)?;
            pairs.push((key, value));
            self.skip_ws();
            match self.peek()? {
                ',' => {
                    self.pos += 1;
                    // Look past spacing now: a comma followed only by
                    // whitespace and `}` is a trailing comma.
                    self.skip_ws();
                    if self.peek() == Some('}') {
                        self.saw_trailing_comma = true;
                    }
                }
                '}' => {
                    self.pos += 1;
                    return Some(Node::Object(pairs));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<Node> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.eat(']') {
                return Some(Node::Array(items));
            }
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.peek()? {
                ',' => {
                    self.pos += 1;
                    // Same single-pass trailing-comma note as in objects.
                    self.skip_ws();
                    if self.peek() == Some(']') {
                        self.saw_trailing_comma = true;
                    }
                }
                ']' => {
                    self.pos += 1;
                    return Some(Node::Array(items));
                }
                _ => return None,
            }
        }
    }

    /// Unquoted object key: an ECMAScript identifier without escapes.
    fn parse_identifier(&mut self) -> Option<String> {
        let first = self.peek()?;
        if !(first.is_alphabetic() || first == '_' || first == '$') {
            return None;
        }
        let start = self.pos;
        let bytes = self.text.as_bytes();
        loop {
            match bytes.get(self.pos) {
                Some(&b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' => self.pos += 1,
                Some(&b) if b < 0x80 => break,
                Some(_) => {
                    // Non-ASCII identifier characters (e.g. CJK text) are
                    // decoded one at a time.
                    let c = self.text[self.pos..].chars().next()?;
                    if c.is_alphanumeric() || c == '_' || c == '$' {
                        self.pos += c.len_utf8();
                    } else {
                        break;
                    }
                }
                None => break,
            }
        }
        Some(self.text[start..self.pos].to_string())
    }

    /// Single- or double-quoted string with JSON5 escapes. Plain runs are
    /// copied as slices; only escapes are decoded character by character.
    fn parse_string(&mut self) -> Option<String> {
        let quote = self.bump()?;
        let quote_byte = u8::try_from(quote).ok()?;
        let bytes = self.text.as_bytes();
        let rest = &self.text[self.pos..];
        let estimate = rest.find(quote).unwrap_or(rest.len());
        let mut out = String::with_capacity(estimate);
        let mut run = self.pos;
        const ONES: u64 = 0x0101_0101_0101_0101;
        const HIGH: u64 = 0x8080_8080_8080_8080;
        loop {
            // Scan the plain run 8 bytes at a time (SWAR, no unsafe): the
            // mask's lowest set bit marks the next delimiter, line break or
            // non-ASCII byte. Short tails fall through to the byte loop.
            while self.pos + 8 <= bytes.len() {
                let mut chunk = [0u8; 8];
                chunk.copy_from_slice(&bytes[self.pos..self.pos + 8]);
                let word = u64::from_le_bytes(chunk);
                let has = |target: u64| {
                    let v = word ^ (target * ONES);
                    v.wrapping_sub(ONES) & !v & HIGH
                };
                let mask = has(u64::from(quote_byte))
                    | has(u64::from(b'\\'))
                    | has(u64::from(b'\n'))
                    | has(u64::from(b'\r'))
                    | (word & HIGH);
                if mask == 0 {
                    self.pos += 8;
                } else {
                    self.pos += (mask.trailing_zeros() as usize) / 8;
                    break;
                }
            }
            while let Some(&b) = bytes.get(self.pos) {
                if b == quote_byte || b == b'\\' || b == b'\n' || b == b'\r' || b >= 0x80 {
                    break;
                }
                self.pos += 1;
            }
            let b = *bytes.get(self.pos)?;
            match b {
                b'\\' => {
                    out.push_str(&self.text[run..self.pos]);
                    self.pos += 1;
                    self.parse_escape(&mut out)?;
                    run = self.pos;
                }
                // Line terminators (LF, CR, LS, PS) must be escaped.
                b'\n' | b'\r' => return None,
                _ if b == quote_byte => {
                    out.push_str(&self.text[run..self.pos]);
                    self.pos += 1;
                    return Some(out);
                }
                _ => {
                    // Non-ASCII: only U+2028/U+2029 are line terminators.
                    let c = self.text[self.pos..].chars().next()?;
                    if c == '\u{2028}' || c == '\u{2029}' {
                        return None;
                    }
                    self.pos += c.len_utf8();
                }
            }
        }
    }

    fn parse_escape(&mut self, out: &mut String) -> Option<()> {
        let esc = self.bump()?;
        match esc {
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\u{000B}'),
            '0' => {
                // ES5 forbids `\0` directly before another digit.
                if matches!(self.peek(), Some('0'..='9')) {
                    return None;
                }
                out.push('\0');
            }
            'x' => out.push(self.parse_hex_char(2)?),
            'u' => {
                let unit = self.parse_hex_unit(4)?;
                if (0xD800..=0xDBFF).contains(&unit) {
                    // High surrogate: must be followed by an escaped low one.
                    if self.bump()? != '\\' || self.bump()? != 'u' {
                        return None;
                    }
                    let low = self.parse_hex_unit(4)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    let code = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                    out.push(char::from_u32(code)?);
                } else {
                    out.push(char::from_u32(unit)?);
                }
            }
            // This arm also covers `\` before a line break: multi-line
            // strings are not supported (see the module docs).
            _ => return None,
        }
        Some(())
    }

    fn parse_hex_unit(&mut self, digits: usize) -> Option<u32> {
        let mut value: u32 = 0;
        for _ in 0..digits {
            value = value * 16 + self.bump()?.to_digit(16)?;
        }
        Some(value)
    }

    fn parse_hex_char(&mut self, digits: usize) -> Option<char> {
        char::from_u32(self.parse_hex_unit(digits)?)
    }

    /// JSON5 number: optional sign, then hexadecimal, Infinity/NaN or a
    /// decimal with optional leading/trailing point and exponent.
    fn parse_number(&mut self) -> Option<Node> {
        let negative = match self.peek() {
            Some('-') => {
                self.pos += 1;
                true
            }
            Some('+') => {
                self.pos += 1;
                false
            }
            _ => false,
        };
        if self.eat_word("Infinity") {
            let text = if negative { "-Infinity" } else { "Infinity" };
            return Some(Node::String(text.to_string()));
        }
        if self.eat_word("NaN") {
            // NaN carries no meaningful sign in IEEE 754.
            return Some(Node::String("NaN".to_string()));
        }
        if self.peek() == Some('0') && matches!(self.peek_at(1), Some('x') | Some('X')) {
            self.pos += 2;
            return self.parse_hex_number(negative);
        }
        self.parse_decimal_number(negative)
    }

    fn parse_hex_number(&mut self, negative: bool) -> Option<Node> {
        let start = self.pos;
        let mut value: u128 = 0;
        while let Some(&b) = self.text.as_bytes().get(self.pos) {
            let digit = match b {
                b'0'..=b'9' => u32::from(b - b'0'),
                b'a'..=b'f' => u32::from(b - b'a') + 10,
                b'A'..=b'F' => u32::from(b - b'A') + 10,
                _ => break,
            };
            value = value.checked_mul(16)?.checked_add(u128::from(digit))?;
            self.pos += 1;
        }
        if self.pos == start {
            return None; // "0x" without digits
        }
        if value <= i128::MAX as u128 {
            let signed = if negative {
                -(value as i128)
            } else {
                value as i128
            };
            if let Ok(exact) = i64::try_from(signed) {
                return Some(Node::Number(Number::from(exact)));
            }
            return Number::from_f64(signed as f64).map(Node::Number);
        }
        // Beyond i128: approximate with f64 (precision may be lost).
        let approx = value as f64;
        Number::from_f64(if negative { -approx } else { approx }).map(Node::Number)
    }

    fn parse_decimal_number(&mut self, negative: bool) -> Option<Node> {
        let start = self.pos;
        let mut digits = 0usize;
        while matches!(self.peek(), Some('0'..='9')) {
            self.pos += 1;
            digits += 1;
        }
        if self.eat('.') {
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return None;
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('+') | Some('-')) {
                self.pos += 1;
            }
            let mut exp_digits = 0usize;
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
                exp_digits += 1;
            }
            if exp_digits == 0 {
                return None;
            }
        }
        // Fast path: a plain integer that fits u64 is converted exactly the
        // way serde_json converts it (see `parse_integer`/`parse_number` in
        // serde_json's deserializer), skipping the parser entirely.
        let raw = &self.text[start..self.pos];
        let digits_only = !raw.is_empty() && raw.as_bytes().iter().all(|b| b.is_ascii_digit());
        if digits_only && (raw.len() == 1 || raw.as_bytes().first() != Some(&b'0')) {
            if let Ok(significand) = raw.parse::<u64>() {
                let number = if negative {
                    let neg = (significand as i64).wrapping_neg();
                    if neg >= 0 {
                        Number::from_f64(-(significand as f64))?
                    } else {
                        Number::from(neg)
                    }
                } else {
                    Number::from(significand)
                };
                return Some(Node::Number(number));
            }
        }
        // Fast path: a strict JSON number can be parsed in place - sign
        // included, since it still sits in the source text - so neither a
        // normalized String nor a serde_json::Value is built. `Number` uses
        // exactly the number parser `serde_json::from_str::<Value>` uses.
        let literal_start = if negative {
            start.checked_sub(1)?
        } else {
            start
        };
        let literal = self.text.get(literal_start..self.pos)?;
        if let Ok(number) = literal.parse::<Number>() {
            return Some(Node::Number(number));
        }
        // Slow path: JSON5-only spellings (a leading or trailing decimal
        // point) are rewritten as strict JSON first.
        let normalized = normalize_number(raw, negative);
        normalized.parse::<Number>().ok().map(Node::Number)
    }
}

/// Rewrites a JSON5 numeric literal as strict JSON: adds the zero that JSON
/// requires around a bare decimal point (`-.5` -> `-0.5`, `5.` -> `5.0`,
/// `5.e2` -> `5.0e2`).
fn normalize_number(raw: &str, negative: bool) -> String {
    let (mantissa, exponent) = match raw.find(|c| c == 'e' || c == 'E') {
        Some(i) => (&raw[..i], &raw[i..]),
        None => (raw, ""),
    };
    let (int_part, frac_part) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], Some(&mantissa[i + 1..])),
        None => (mantissa, None),
    };
    let mut out = String::with_capacity(raw.len() + 3);
    if negative {
        out.push('-');
    }
    out.push_str(if int_part.is_empty() { "0" } else { int_part });
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(if frac.is_empty() { "0" } else { frac });
    }
    out.push_str(exponent);
    out
}

/// Parses a comment-free JSON5 document, requiring the whole input to be
/// consumed.
fn parse_document(text: &str) -> Option<Node> {
    let mut parser = Parser::new(text);
    parser.skip_ws();
    let node = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos == parser.text.len() {
        Some(node)
    } else {
        None
    }
}

/// Removes `//` and `/* */` comments while copying string literals verbatim,
/// so a `//` inside a string survives. A line comment is dropped up to (but
/// not including) its line break; a block comment becomes a single space, or
/// one newline per line break it contained, so tokens stay separated and line
/// numbers stay stable. Unterminated strings or block comments are NULL.
fn strip_comments(text: &str) -> Option<String> {
    // Byte scanning is safe for UTF-8 here: every delimiter looked for is
    // ASCII, and ASCII bytes never occur inside a multi-byte sequence.
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'"' | b'\'') => {
                out.push(char::from(quote));
                i += 1;
                loop {
                    // Copy the whole run up to the next quote or backslash.
                    let start = i;
                    while i < bytes.len() && bytes[i] != quote && bytes[i] != b'\\' {
                        i += 1;
                    }
                    out.push_str(&text[start..i]);
                    match bytes.get(i) {
                        Some(&b'\\') => {
                            out.push('\\');
                            i += 1;
                            let c = text.get(i..)?.chars().next()?;
                            out.push(c);
                            i += c.len_utf8();
                        }
                        Some(_) => {
                            // Closing quote.
                            out.push(char::from(quote));
                            i += 1;
                            break;
                        }
                        None => return None,
                    }
                }
            }
            b'/' => match bytes.get(i + 1) {
                Some(b'/') => {
                    i += 2;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'\n' | b'\r' => break,
                            // U+2028/U+2029 (E2 80 A8/A9) also end a line.
                            0xE2 if bytes.get(i + 1) == Some(&0x80)
                                && matches!(bytes.get(i + 2), Some(&0xA8) | Some(&0xA9)) =>
                            {
                                break
                            }
                            _ => i += 1,
                        }
                    }
                }
                Some(b'*') => {
                    i += 2;
                    let mut newlines = 0usize;
                    loop {
                        let b = *bytes.get(i)?;
                        if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            i += 2;
                            break;
                        }
                        if b == b'\n' {
                            newlines += 1;
                        }
                        i += 1;
                    }
                    if newlines == 0 {
                        out.push(' ');
                    } else {
                        for _ in 0..newlines {
                            out.push('\n');
                        }
                    }
                }
                _ => {
                    out.push('/');
                    i += 1;
                }
            },
            _ => {
                // Copy a run of ordinary text at once.
                let start = i;
                while i < bytes.len() && !matches!(bytes[i], b'"' | b'\'' | b'/') {
                    i += 1;
                }
                out.push_str(&text[start..i]);
            }
        }
    }
    Some(out)
}

/// Returns the comment-stripped document, borrowing the input when it cannot
/// contain a comment (no `/` at all), so plain JSON5 is never copied.
fn prepare(text: &str) -> Option<Cow<'_, str>> {
    if text.contains('/') {
        strip_comments(text).map(Cow::Owned)
    } else {
        Some(Cow::Borrowed(text))
    }
}

/// Parses JSON5 text and returns it as a compact strict-JSON document.
fn parse_json5(text: &str) -> Option<String> {
    let source = prepare(text)?;
    let node = parse_document(source.as_ref())?;
    serde_json::to_string(&node.into_value()).ok()
}

/// 1 when the document is valid JSON5 and some comma is followed only by
/// whitespace and then `}` or `]`; 0 when it is valid and has none.
fn has_trailing_comma(text: &str) -> Option<i64> {
    let source = prepare(text)?;
    // The parser records trailing commas while it validates (see
    // `Parser::saw_trailing_comma`), so a single pass suffices.
    let mut parser = Parser::new(source.as_ref());
    parser.skip_ws();
    parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.text.len() {
        return None;
    }
    Some(if parser.saw_trailing_comma { 1 } else { 0 })
}

/// Value at a JSON Pointer (RFC 6901) in a JSON5 document. Strings are
/// returned without quotes (like `json_get`); every other value keeps its
/// compact JSON form. A missing path is NULL, while a JSON null value is the
/// text `null`.
fn get_json5(text: &str, pointer: &str) -> Option<String> {
    let source = prepare(text)?;
    let root = parse_document(source.as_ref())?.into_value();
    let tokens = pointer_tokens(pointer)?;
    let value = value_at(&root, &tokens)?;
    Some(match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// Splits an RFC 6901 pointer; the empty string addresses the root and any
/// other pointer must start with `/`.
fn pointer_tokens(pointer: &str) -> Option<Vec<String>> {
    if pointer.is_empty() {
        return Some(Vec::new());
    }
    if !pointer.starts_with('/') {
        return None;
    }
    pointer.split('/').skip(1).map(unescape_token).collect()
}

/// Decodes one pointer token: `~1` -> `/` and `~0` -> `~`; any other `~`
/// sequence is invalid.
fn unescape_token(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '~' => match chars.next() {
                Some('0') => out.push('~'),
                Some('1') => out.push('/'),
                _ => return None,
            },
            other => out.push(other),
        }
    }
    Some(out)
}

/// Follows tokens through an object/array tree without cloning.
fn value_at<'a>(root: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    let mut cur = root;
    for token in tokens {
        cur = match cur {
            Value::Object(map) => map.get(token)?,
            Value::Array(items) => {
                if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                items.get(token.parse::<usize>().ok()?)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

/// Top-level object keys in document order (first position wins for
/// duplicates), or array indices, joined with `|` - the JSON5 counterpart of
/// `json_keys`. Scalars and malformed documents are NULL.
fn keys_json5(text: &str) -> Option<String> {
    let source = prepare(text)?;
    match parse_document(source.as_ref())? {
        Node::Object(pairs) => {
            let mut seen = std::collections::BTreeSet::new();
            // Borrow the keys instead of cloning every one of them.
            let keys: Vec<&str> = pairs
                .iter()
                .map(|(key, _)| key.as_str())
                .filter(|key| seen.insert(*key))
                .collect();
            Some(keys.join("|"))
        }
        Node::Array(items) => Some(
            (0..items.len())
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join("|"),
        ),
        _ => None,
    }
}

/// Number of elements in a top-level JSON5 array; NULL when the document is
/// malformed or its root is not an array.
fn array_len_json5(text: &str) -> Option<i64> {
    let source = prepare(text)?;
    match parse_document(source.as_ref())? {
        Node::Array(items) => i64::try_from(items.len()).ok(),
        _ => None,
    }
}

/// Parses JSON5 and renders it as indented strict JSON.
fn pretty_json5(text: &str) -> Option<String> {
    let source = prepare(text)?;
    let node = parse_document(source.as_ref())?;
    serde_json::to_string_pretty(&node.into_value()).ok()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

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
    fn parse_normalizes_the_json5_subset() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT json5_parse('{a: 1, b: [2, 3,],}')")?.as_deref(),
            Some(r#"{"a":1,"b":[2,3]}"#)
        );
        // Comments, single quotes and an unquoted key.
        assert_eq!(
            text(
                &db,
                "SELECT json5_parse('{msg: ''hi'', /* c */ n: 2 // tail
}')"
            )?
            .as_deref(),
            Some(r#"{"msg":"hi","n":2}"#)
        );
        // Hexadecimal, leading plus, leading/trailing decimal point.
        assert_eq!(
            text(&db, "SELECT json5_parse('[0x1F, +1.5, .5, 5.]')")?.as_deref(),
            Some("[31,1.5,0.5,5.0]")
        );
        // Infinity and NaN survive as strings; duplicate keys keep the last.
        assert_eq!(
            text(&db, "SELECT json5_parse('[Infinity, -Infinity, NaN]')")?.as_deref(),
            Some(r#"["Infinity","-Infinity","NaN"]"#)
        );
        assert_eq!(
            text(&db, "SELECT json5_parse('{a: 1, a: 2}')")?.as_deref(),
            Some(r#"{"a":2}"#)
        );
        // A BOM and CRLF line breaks are accepted like JSON5 requires.
        assert_eq!(
            text(&db, "SELECT json5_parse('\u{feff}{a: 1,\r\n b: 2}')")?.as_deref(),
            Some(r#"{"a":1,"b":2}"#)
        );
        // Hexadecimal numbers keep their sign.
        assert_eq!(
            text(&db, "SELECT json5_parse('[0xFF, -0x10]')")?.as_deref(),
            Some("[255,-16]")
        );
        // Malformed documents and non-text input are NULL.
        assert_eq!(text(&db, "SELECT json5_parse('{a: }')")?, None);
        assert_eq!(text(&db, "SELECT json5_parse('[1,,]')")?, None);
        assert_eq!(text(&db, "SELECT json5_parse('[1 2]')")?, None);
        assert_eq!(text(&db, "SELECT json5_parse('{a: 1} trailing')")?, None);
        assert_eq!(text(&db, "SELECT json5_parse('\"abc')")?, None);
        assert_eq!(text(&db, "SELECT json5_parse(NULL)")?, None);
        assert_eq!(text(&db, "SELECT json5_parse(42)")?, None);
        Ok(())
    }

    #[test]
    fn strip_comments_spares_string_literals() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json5_strip_comments('{a: "//x", b: ''/*y*/''}')"#
            )?
            .as_deref(),
            Some(r#"{a: "//x", b: '/*y*/'}"#)
        );
        assert_eq!(
            text(&db, "SELECT json5_strip_comments('a // b')")?.as_deref(),
            Some("a ")
        );
        assert_eq!(
            text(&db, "SELECT json5_strip_comments('a /* b */ c')")?.as_deref(),
            Some("a   c")
        );
        // A block comment keeps its line breaks, so line numbers survive.
        assert_eq!(
            text(&db, "SELECT json5_strip_comments('a /* x
y */ b')")?
            .as_deref(),
            Some("a \n b")
        );
        // An escaped quote does not end the string.
        assert_eq!(
            text(&db, r#"SELECT json5_strip_comments('"a\"b" // c')"#)?.as_deref(),
            Some(r#""a\"b" "#)
        );
        // U+2028 terminates a line comment like a newline.
        assert_eq!(
            text(&db, "SELECT json5_strip_comments('a // x\u{2028}b')")?.as_deref(),
            Some("a \u{2028}b")
        );
        // Unterminated strings or comments are NULL.
        assert_eq!(text(&db, "SELECT json5_strip_comments('\"abc')")?, None);
        assert_eq!(text(&db, "SELECT json5_strip_comments('/* abc')")?, None);
        assert_eq!(text(&db, "SELECT json5_strip_comments(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn trailing_comma_detection_ignores_strings_and_comments() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            int(&db, "SELECT json5_has_trailing_comma('[1, 2,]')")?,
            Some(1)
        );
        assert_eq!(
            int(&db, "SELECT json5_has_trailing_comma('{a: 1,}')")?,
            Some(1)
        );
        assert_eq!(
            int(&db, "SELECT json5_has_trailing_comma('[1, 2]')")?,
            Some(0)
        );
        assert_eq!(int(&db, "SELECT json5_has_trailing_comma('{}')")?, Some(0));
        // A comma inside a string is not a trailing comma.
        assert_eq!(
            int(&db, r#"SELECT json5_has_trailing_comma('["a,]"]')"#)?,
            Some(0)
        );
        // Comments vanish before the look-ahead; CRLF and a BOM are spacing.
        assert_eq!(
            int(&db, "SELECT json5_has_trailing_comma('[1, /* c */]')")?,
            Some(1)
        );
        assert_eq!(
            int(&db, "SELECT json5_has_trailing_comma('[1,\r\n\u{feff}]')")?,
            Some(1)
        );
        // Malformed documents are NULL.
        assert_eq!(int(&db, "SELECT json5_has_trailing_comma('[1,')")?, None);
        assert_eq!(int(&db, "SELECT json5_has_trailing_comma('oops')")?, None);
        assert_eq!(int(&db, "SELECT json5_has_trailing_comma(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn get_follows_json_pointers() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json5_get('{a: {b: [10, 20]}}', '/a/b/1')"#)?.as_deref(),
            Some("20")
        );
        // Strings come back raw; JSON null is the text "null".
        assert_eq!(
            text(&db, r#"SELECT json5_get('{a: ''raw''}', '/a')"#)?.as_deref(),
            Some("raw")
        );
        assert_eq!(
            text(&db, r#"SELECT json5_get('{a: null}', '/a')"#)?.as_deref(),
            Some("null")
        );
        // The empty pointer addresses the whole document.
        assert_eq!(
            text(&db, r#"SELECT json5_get('{a: 1}', '')"#)?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        // Pointer escaping: ~1 is a slash in a key.
        assert_eq!(
            text(&db, r#"SELECT json5_get('{"a/b": 7}', '/a~1b')"#)?.as_deref(),
            Some("7")
        );
        // Pointer escaping: ~0 is a tilde in a key.
        assert_eq!(
            text(&db, r#"SELECT json5_get('{"a~b": 1}', '/a~0b')"#)?.as_deref(),
            Some("1")
        );
        // Missing paths, bad pointers and malformed documents are NULL.
        assert_eq!(text(&db, r#"SELECT json5_get('[1, 2]', '/2')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json5_get('[1, 2]', '/-1')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json5_get('{a: 1}', '/b')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json5_get('{a: 1}', 'a')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json5_get('{a: 1}', '/a~2')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json5_get('{a: ', '/a')"#)?, None);
        Ok(())
    }

    #[test]
    fn keys_keep_document_order_and_drop_duplicates() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT json5_keys('{b: 1, a: 2}')")?.as_deref(),
            Some("b|a")
        );
        assert_eq!(
            text(&db, "SELECT json5_keys('{a: 1, a: 2}')")?.as_deref(),
            Some("a")
        );
        // Quoted and unquoted spellings of a key count as duplicates.
        assert_eq!(
            text(&db, "SELECT json5_keys('{a: 1, ''a'': 2, b: 3}')")?.as_deref(),
            Some("a|b")
        );
        assert_eq!(
            text(&db, "SELECT json5_keys('[7, 8]')")?.as_deref(),
            Some("0|1")
        );
        assert_eq!(
            text(&db, "SELECT json5_keys('{}')")?.as_deref(),
            Some("")
        );
        assert_eq!(text(&db, "SELECT json5_keys('42')")?, None);
        assert_eq!(text(&db, "SELECT json5_keys('{oops')")?, None);
        assert_eq!(text(&db, "SELECT json5_keys(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn strings_handle_unicode_and_escapes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json5_parse('"\u65e5\u672c"')"#)?.as_deref(),
            Some(r#""日本""#)
        );
        assert_eq!(
            text(&db, r#"SELECT json5_parse('"\uD83D\uDE00"')"#)?.as_deref(),
            Some(r#""😀""#)
        );
        // Unquoted keys may be Unicode identifiers.
        assert_eq!(
            text(&db, "SELECT json5_parse('{日本語: 1}')")?.as_deref(),
            Some(r#"{"日本語":1}"#)
        );
        // \x, \v and \0 decode like the other JSON5 escapes.
        assert_eq!(
            text(&db, r#"SELECT json5_parse('"\x41\v\0"')"#)?.as_deref(),
            Some(r#""A\u000b\u0000""#)
        );
        // An escaped single quote inside a double-quoted string.
        assert_eq!(
            text(&db, "SELECT json5_parse('\"it\\''s\"')")?.as_deref(),
            Some(r#""it's""#)
        );
        // A lone surrogate cannot be represented in UTF-8: NULL.
        assert_eq!(text(&db, r#"SELECT json5_parse('"\uD800"')"#)?, None);
        // Multi-line strings are rejected (see the module docs).
        assert_eq!(text(&db, "SELECT json5_parse('\"a\\\nb\"')")?, None);
        Ok(())
    }

    #[test]
    fn numbers_keep_serde_semantics() -> rusqlite::Result<()> {
        let db = setup()?;
        // A negative zero becomes a float, exactly like serde_json's parser.
        assert_eq!(
            text(&db, "SELECT json5_parse('-0')")?.as_deref(),
            Some("-0.0")
        );
        // Leading zeros are still rejected (a strict JSON rule).
        assert_eq!(text(&db, "SELECT json5_parse('[01]')")?, None);
        // u64/i64 extremes keep their exact integer form.
        assert_eq!(
            text(&db, "SELECT json5_parse('[18446744073709551615]')")?.as_deref(),
            Some("[18446744073709551615]")
        );
        assert_eq!(
            text(&db, "SELECT json5_parse('[-9223372036854775808]')")?.as_deref(),
            Some("[-9223372036854775808]")
        );
        // An out-of-range exponent is NULL, not Infinity.
        assert_eq!(text(&db, "SELECT json5_parse('[1e999]')")?, None);
        Ok(())
    }

    #[test]
    fn array_len_and_pretty_helpers() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT json5_array_len('[1, 2, 3]')")?, Some(3));
        assert_eq!(
            int(&db, "SELECT json5_array_len('[1, /* c */ 2,]')")?,
            Some(2)
        );
        assert_eq!(int(&db, "SELECT json5_array_len('[]')")?, Some(0));
        // Non-array roots, malformed documents and non-text input are NULL.
        assert_eq!(int(&db, "SELECT json5_array_len('{a: 1}')")?, None);
        assert_eq!(int(&db, "SELECT json5_array_len('[1,')")?, None);
        assert_eq!(int(&db, "SELECT json5_array_len(NULL)")?, None);
        // Pretty printing normalizes key order and indents with two spaces.
        assert_eq!(
            text(&db, "SELECT json5_pretty('{b: 2, a: [1]}')")?.as_deref(),
            Some("{\n  \"a\": [\n    1\n  ],\n  \"b\": 2\n}")
        );
        assert_eq!(
            text(&db, "SELECT json5_pretty('42')")?.as_deref(),
            Some("42")
        );
        assert_eq!(text(&db, "SELECT json5_pretty('[1,')")?, None);
        Ok(())
    }

    #[test]
    fn nesting_is_bounded() -> rusqlite::Result<()> {
        let db = setup()?;
        let shallow = format!("{}1{}", "[".repeat(50), "]".repeat(50));
        assert!(text(&db, &format!("SELECT json5_parse('{}')", shallow))?.is_some());
        // Exactly MAX_DEPTH levels are accepted, one more is rejected.
        let at_limit = format!("{}1{}", "[".repeat(128), "]".repeat(128));
        assert!(text(&db, &format!("SELECT json5_parse('{}')", at_limit))?.is_some());
        let over_limit = format!("{}1{}", "[".repeat(129), "]".repeat(129));
        assert_eq!(
            text(&db, &format!("SELECT json5_parse('{}')", over_limit))?,
            None
        );
        let deep = format!("{}1{}", "[".repeat(500), "]".repeat(500));
        assert_eq!(text(&db, &format!("SELECT json5_parse('{}')", deep))?, None);
        Ok(())
    }
}
