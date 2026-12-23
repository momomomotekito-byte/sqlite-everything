//! Bencode (BitTorrent) encoder/decoder exposed as SQLite scalar functions.
//!
//! `bencode_encode(json_text)` parses a JSON document and returns its bencode
//! form as a BLOB; `bencode_decode(blob)` parses a bencode value and returns
//! the equivalent JSON as TEXT. Both return NULL for NULL or wrongly typed
//! arguments and for invalid input.
//!
//! # JSON -> bencode conventions
//!
//! Bencode has only four kinds: byte strings, integers, lists and
//! dictionaries. JSON maps onto them as follows:
//!
//! - integer -> `i<n>e`. Only JSON numbers written as integer literals that
//!   fit in `i64` are accepted; `1.5`, `1.0`, `1e2` and values outside
//!   `[-2^63, 2^63-1]` make the whole call return NULL (bencode has no float).
//! - string -> `<len>:<utf-8 bytes>`.
//! - array -> `l...e`.
//! - object -> `d...e`, with keys emitted in ascending UTF-8 byte order and
//!   duplicate keys impossible (JSON objects have unique keys).
//! - boolean -> `i1e` for `true`, `i0e` for `false` (lossy: decodes back as
//!   the integers 1 and 0).
//! - **null -> `0:` (the empty byte string).** This is lossy: a decoded `0:`
//!   comes back as `""`, indistinguishable from an empty string. Bencode has
//!   no null value, so no encoding can round-trip it exactly.
//!
//! # bencode -> JSON conventions
//!
//! - integers -> JSON numbers (must fit `i64`, canonical form only).
//! - byte strings -> JSON strings. Bytes that are not valid UTF-8 are
//!   converted **lossily**: every maximal invalid sequence becomes U+FFFD
//!   (the Unicode replacement character), so arbitrary binary is not
//!   preserved. Valid UTF-8 is decoded exactly.
//! - lists -> JSON arrays, dictionaries -> JSON objects (so a bencode
//!   dictionary with colliding lossy keys would drop a member; canonical
//!   input cannot have duplicate keys, only lossy collisions).
//!
//! # Validity rules
//!
//! Decoding is strict: integers must be canonical (`i0e`, no leading zeros,
//! no `-0`, no empty digits), string lengths must have no leading zeros
//! (`0:` is the only zero), dictionary keys must be byte strings in strictly
//! increasing byte order, and no trailing bytes may follow the top-level
//! value. Any violation yields NULL.
//!
//! Nesting is limited to 128 levels and inputs (and the encoded output) to
//! 16 MiB; anything larger yields NULL instead of risking a stack overflow
//! or unbounded allocation. Decoding accepts exactly 128 nested containers.
//! Encoding is one level stricter (127) because the JSON text is first parsed
//! by serde_json, whose default recursion limit rejects 128 nested arrays or
//! objects before the bencode encoder ever sees them.

use rusqlite::{
    functions::Context,
    types::ValueRef,
};
use serde_json::Value;

use crate::util::flags;

/// Maximum nesting depth for lists and dictionaries.
const MAX_DEPTH: usize = 128;

/// Maximum size of an input argument and of the encoded output, in bytes.
const MAX_INPUT: usize = 16 * 1024 * 1024;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("bencode_encode", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|json| encode_json(&json)))
    })?;
    db.create_scalar_function("bencode_decode", 1, flags(), |ctx| {
        Ok(bytes_arg(ctx, 0).and_then(|data| decode_bytes(&data)))
    })?;
    Ok(())
}

/// TEXT argument as valid UTF-8; NULL, non-TEXT and invalid UTF-8 give None.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    match ctx.get_raw(i) {
        ValueRef::Text(t) => std::str::from_utf8(t).ok().map(str::to_owned),
        _ => None,
    }
}

/// BLOB argument, with TEXT accepted as its bytes; oversized input gives None.
fn bytes_arg(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    let bytes = match ctx.get_raw(i) {
        ValueRef::Blob(b) => b.to_vec(),
        ValueRef::Text(t) => t.to_vec(),
        _ => return None,
    };
    (bytes.len() <= MAX_INPUT).then_some(bytes)
}

// ---------------------------------------------------------------------------
// Encoding (JSON -> bencode)
// ---------------------------------------------------------------------------

/// Parses JSON text and returns its bencode bytes, or None when the document
/// is invalid, uses an unsupported value, or exceeds the size limit.
fn encode_json(json: &str) -> Option<Vec<u8>> {
    if json.len() > MAX_INPUT {
        return None;
    }
    let value: Value = serde_json::from_str(json).ok()?;
    let mut out = Vec::new();
    encode_value(&value, 0, &mut out)?;
    (out.len() <= MAX_INPUT).then_some(out)
}

/// Appends one bencode value. Returns None on depth overflow or a value
/// bencode cannot represent.
fn encode_value(value: &Value, depth: usize, out: &mut Vec<u8>) -> Option<()> {
    // `depth` counts ancestors: the (MAX_DEPTH + 1)-th nested level is refused.
    if depth >= MAX_DEPTH {
        return None;
    }
    match value {
        // Documented lossy convention: null becomes the empty byte string.
        Value::Null => encode_bytes(b"", out),
        Value::Bool(b) => {
            out.push(b'i');
            out.push(if *b { b'1' } else { b'0' });
            out.push(b'e');
        }
        Value::Number(n) => {
            // Only exact integer literals within i64; floats and huge values
            // have no bencode representation.
            let i = n.as_i64()?;
            out.push(b'i');
            out.extend_from_slice(i.to_string().as_bytes());
            out.push(b'e');
        }
        Value::String(s) => encode_bytes(s.as_bytes(), out),
        Value::Array(items) => {
            out.push(b'l');
            for item in items {
                encode_value(item, depth + 1, out)?;
            }
            out.push(b'e');
        }
        Value::Object(map) => {
            out.push(b'd');
            // Bencode requires dictionary keys in ascending byte order.
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            for (key, val) in entries {
                encode_bytes(key.as_bytes(), out);
                encode_value(val, depth + 1, out)?;
            }
            out.push(b'e');
        }
    }
    Some(())
}

/// Appends a bencode byte string: `<decimal length>:<bytes>`.
fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(bytes.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
}

// ---------------------------------------------------------------------------
// Decoding (bencode -> JSON)
// ---------------------------------------------------------------------------

/// Decodes one bencode value and returns compact JSON, or None when the input
/// is malformed or has trailing bytes.
fn decode_bytes(data: &[u8]) -> Option<String> {
    let mut parser = Parser { data, pos: 0 };
    let value = parser.value(0)?;
    if parser.pos != data.len() {
        return None;
    }
    serde_json::to_string(&value).ok()
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    /// Parses one value at the given nesting depth.
    fn value(&mut self, depth: usize) -> Option<Value> {
        // `depth` counts ancestors: the (MAX_DEPTH + 1)-th nested level is
        // refused, so exactly MAX_DEPTH nested containers are accepted.
        if depth >= MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            b'i' => self.integer(),
            b'l' => self.list(depth),
            b'd' => self.dictionary(depth),
            b'0'..=b'9' => self.string().map(Value::String),
            _ => None,
        }
    }

    /// `i<canonical integer>e`, range-checked to i64.
    fn integer(&mut self) -> Option<Value> {
        self.pos += 1; // consume 'i'
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'e' {
                break;
            }
            self.pos += 1;
        }
        if self.peek() != Some(b'e') {
            return None;
        }
        let text = std::str::from_utf8(&self.data[start..self.pos]).ok()?;
        self.pos += 1; // consume 'e'
        if !canonical_integer(text) {
            return None;
        }
        let n: i64 = text.parse().ok()?;
        Some(Value::Number(n.into()))
    }

    /// `<length>:<bytes>` as lossy UTF-8, with the raw bytes also available.
    fn raw_string(&mut self) -> Option<Vec<u8>> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b':' {
                break;
            }
            if !b.is_ascii_digit() {
                return None;
            }
            self.pos += 1;
        }
        if self.peek() != Some(b':') {
            return None;
        }
        let len_text = std::str::from_utf8(&self.data[start..self.pos]).ok()?;
        // No leading zeros: "0:" is the only length that may start with '0'.
        if len_text.len() > 1 && len_text.starts_with('0') {
            return None;
        }
        let len: usize = len_text.parse().ok()?;
        self.pos += 1; // consume ':'
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        let bytes = self.data[self.pos..end].to_vec();
        self.pos = end;
        Some(bytes)
    }

    fn string(&mut self) -> Option<String> {
        let bytes = self.raw_string()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn list(&mut self, depth: usize) -> Option<Value> {
        self.pos += 1; // consume 'l'
        let mut items = Vec::new();
        loop {
            match self.peek()? {
                b'e' => {
                    self.pos += 1;
                    return Some(Value::Array(items));
                }
                _ => items.push(self.value(depth + 1)?),
            }
        }
    }

    fn dictionary(&mut self, depth: usize) -> Option<Value> {
        self.pos += 1; // consume 'd'
        let mut map = serde_json::Map::new();
        let mut prev: Option<Vec<u8>> = None;
        loop {
            if self.peek()? == b'e' {
                self.pos += 1;
                return Some(Value::Object(map));
            }
            // Keys must be byte strings, in strictly increasing byte order.
            let key_bytes = self.raw_string()?;
            if let Some(prev) = &prev {
                if key_bytes.as_slice() <= prev.as_slice() {
                    return None;
                }
            }
            prev = Some(key_bytes.clone());
            let key = String::from_utf8_lossy(&key_bytes).into_owned();
            let val = self.value(depth + 1)?;
            map.insert(key, val);
        }
    }
}

/// True for the canonical bencode integer spelling: optional `-` followed by
/// digits, no leading zeros (except `0` itself), and never `-0`.
fn canonical_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if digits.len() > 1 && digits.starts_with('0') {
        return false;
    }
    text != "-0"
}
