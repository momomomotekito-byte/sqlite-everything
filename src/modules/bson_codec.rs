//! BSON (Binary JSON) conversions between JSON text and the BSON document
//! format used by MongoDB.
//!
//! ```sql
//! SELECT bson_to_json(json_to_bson('{"a":[1,true,null],"b":{"c":"日本語"}}'));
//! ```
//!
//! `json_to_bson(text)` takes a JSON **object** and returns its BSON document
//! as a BLOB. `bson_to_json(blob)` takes a BSON document and returns compact
//! JSON text. Anything that is not a JSON object / a BSON document, malformed
//! input, input longer than 16 MiB or nesting deeper than 128 levels yields
//! NULL instead of an error.
//!
//! # JSON representation of BSON types
//!
//! JSON has no types for the BSON-specific values, so they use the MongoDB
//! extended-JSON style single-key objects below. On the way in, an object that
//! is exactly one of these shapes is converted to the BSON type; any other
//! object (including one with these keys plus other keys) stays a document.
//! On the way out, the same shapes are produced, so JSON -> BSON -> JSON is
//! lossless for them.
//!
//! | BSON type       | JSON representation                                              |
//! |-----------------|------------------------------------------------------------------|
//! | ObjectId        | `{"$oid": "<24 hex digits>"}`                                    |
//! | DateTime        | `{"$date": "<RFC 3339>"}` (or `{"$date": <milliseconds>}`)        |
//! | Binary          | `{"$binary": {"base64": "<base64>", "subType": "<2 hex digits>"}}`|
//! | Decimal128      | `{"$numberDecimal": "<decimal string>"}`                          |
//! | RegularExpression| `{"$regularExpression": {"pattern": "...", "options": "..."}}`  |
//! | Timestamp       | `{"$timestamp": {"t": <seconds>, "i": <increment>}}`              |
//! | JavaScript code | `{"$code": "<code>"}`                                            |
//! | Code with scope | `{"$code": "<code>", "$scope": { ... }}`                          |
//! | Symbol          | `{"$symbol": "<text>"}`                                           |
//! | MinKey / MaxKey | `{"$minKey": 1}` / `{"$maxKey": 1}`                               |
//! | Undefined       | `{"$undefined": true}`                                           |
//! | NaN / Infinity  | `{"$numberDouble": "NaN" / "Infinity" / "-Infinity"}`            |
//!
//! `{"$numberInt": "12"}` and `{"$numberLong": "12"}` are also accepted as
//! Int32 / Int64. Ordinary JSON numbers become BSON Int32 when they fit,
//! Int64 when they fit that, and Double otherwise (a Double that is finite
//! comes back as an ordinary JSON number). DbPointer, a deprecated type with
//! no public fields, is rendered as `{"$dbPointer": "<debug text>"}` and is
//! not reconstructed.
//!
//! BSON document keys are C strings, so a JSON key containing a NUL byte
//! makes the conversion fail (NULL).

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bson::raw::{RawArray, RawBsonRef, RawDocument};
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, DateTime, Decimal128, Document, JavaScriptCodeWithScope, Regex, Timestamp};
use rusqlite::functions::Context;
use rusqlite::types::ValueRef;
use serde_json::{Map, Number, Value};

use crate::util::flags;

/// Maximum nesting depth for documents and arrays (the top-level document
/// counts as level 1).
const MAX_DEPTH: usize = 128;
/// Largest accepted JSON text or BSON document.
const MAX_INPUT: usize = 16 << 20;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("json_to_bson", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|json| json_to_bson(&json)))
    })?;
    db.create_scalar_function("bson_to_json", 1, flags(), |ctx| {
        Ok(bytes(ctx, 0).and_then(|blob| bson_to_json(&blob)))
    })?;
    Ok(())
}

/// TEXT argument; anything else (including NULL) is rejected as NULL.
fn text(ctx: &Context<'_>, i: usize) -> Option<String> {
    match ctx.get_raw(i) {
        ValueRef::Text(t) => String::from_utf8(t.to_vec()).ok(),
        _ => None,
    }
}

/// BLOB argument; TEXT is accepted as its UTF-8 bytes.
fn bytes(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    match ctx.get_raw(i) {
        ValueRef::Blob(b) => Some(b.to_vec()),
        ValueRef::Text(t) => Some(t.to_vec()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// JSON parser
//
// serde_json's default recursion limit rejects the 128th nested container,
// while the documented limit here is 128 levels, so this small recursive
// descent parser enforces the limit exactly. The input is valid UTF-8
// (`&str`), which keeps string handling safe.
// ---------------------------------------------------------------------------

struct JsonParser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn parse(mut self) -> Option<Value> {
        let value = self.value(1)?;
        self.ws();
        (self.pos == self.data.len()).then_some(value)
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        self.ws();
        match self.peek()? {
            b'{' => {
                if depth > MAX_DEPTH {
                    return None;
                }
                self.object(depth)
            }
            b'[' => {
                if depth > MAX_DEPTH {
                    return None;
                }
                self.array(depth)
            }
            b'"' => self.string().map(Value::String),
            b't' => self.literal(b"true", Value::Bool(true)),
            b'f' => self.literal(b"false", Value::Bool(false)),
            b'n' => self.literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8], value: Value) -> Option<Value> {
        let end = self.pos.checked_add(word.len())?;
        if self.data.get(self.pos..end)? == word {
            self.pos = end;
            Some(value)
        } else {
            None
        }
    }

    fn object(&mut self, depth: usize) -> Option<Value> {
        self.pos += 1; // '{'
        let mut map = Map::new();
        self.ws();
        if self.eat(b'}') {
            return Some(Value::Object(map));
        }
        loop {
            self.ws();
            if self.peek()? != b'"' {
                return None;
            }
            let key = self.string()?;
            self.ws();
            if !self.eat(b':') {
                return None;
            }
            let value = self.value(depth + 1)?;
            map.insert(key, value);
            self.ws();
            match self.next()? {
                b',' => {}
                b'}' => return Some(Value::Object(map)),
                _ => return None,
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<Value> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.ws();
        if self.eat(b']') {
            return Some(Value::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.ws();
            match self.next()? {
                b',' => {}
                b']' => return Some(Value::Array(items)),
                _ => return None,
            }
        }
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.pos;
        self.eat(b'-');
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.eat(b'.') {
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.data[start..self.pos]).ok()?;
        parse_number(text).map(Value::Number)
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut value = 0;
        for _ in 0..4 {
            value = value * 16 + (self.next()? as char).to_digit(16)?;
        }
        Some(value)
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat(b'"') {
            return None;
        }
        let mut out = String::new();
        loop {
            // Copy the unescaped run up to the next quote, backslash or
            // control character.
            let start = self.pos;
            while let Some(byte) = self.peek() {
                if byte == b'"' || byte == b'\\' || byte < 0x20 {
                    break;
                }
                self.pos += 1;
            }
            out.push_str(std::str::from_utf8(&self.data[start..self.pos]).ok()?);
            match self.next()? {
                b'"' => return Some(out),
                b'\\' => match self.next()? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let mut code = self.hex4()?;
                        if (0xD800..0xDC00).contains(&code) {
                            // High surrogate: a low surrogate must follow.
                            if !self.eat(b'\\') || !self.eat(b'u') {
                                return None;
                            }
                            let low = self.hex4()?;
                            if !(0xDC00..0xE000).contains(&low) {
                                return None;
                            }
                            code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                        } else if (0xDC00..0xE000).contains(&code) {
                            return None;
                        }
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                },
                _ => return None, // raw control character
            }
        }
    }
}

/// JSON number text -> serde_json number (integers first, then floats).
fn parse_number(text: &str) -> Option<Number> {
    if let Ok(i) = text.parse::<i64>() {
        if i == 0 && text.starts_with('-') {
            return Number::from_f64(-0.0);
        }
        return Some(Number::from(i));
    }
    if let Ok(u) = text.parse::<u64>() {
        return Some(Number::from(u));
    }
    text.parse::<f64>().ok().and_then(Number::from_f64)
}

// ---------------------------------------------------------------------------
// JSON -> BSON
// ---------------------------------------------------------------------------

fn json_to_bson(json_text: &str) -> Option<Vec<u8>> {
    if json_text.len() > MAX_INPUT {
        return None;
    }
    let value = JsonParser::new(json_text.as_bytes()).parse()?;
    let Value::Object(map) = value else {
        return None;
    };
    let document = json_document(&map, 1)?;
    let mut out = Vec::new();
    document.to_writer(&mut out).ok()?;
    (out.len() <= MAX_INPUT).then_some(out)
}

fn json_document(map: &Map<String, Value>, depth: usize) -> Option<Document> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut out = Document::new();
    for (key, value) in map {
        // BSON keys are C strings: an interior NUL cannot be represented.
        if key.as_bytes().contains(&0) {
            return None;
        }
        out.insert(key.clone(), json_value(value, depth)?);
    }
    Some(out)
}

fn json_array(items: &[Value], depth: usize) -> Option<Vec<Bson>> {
    if depth > MAX_DEPTH {
        return None;
    }
    items.iter().map(|item| json_value(item, depth)).collect()
}

fn json_value(value: &Value, depth: usize) -> Option<Bson> {
    match value {
        Value::Null => Some(Bson::Null),
        Value::Bool(b) => Some(Bson::Boolean(*b)),
        Value::String(s) => Some(Bson::String(s.clone())),
        Value::Number(n) => Some(json_number(n)),
        Value::Array(items) => json_array(items, depth + 1).map(Bson::Array),
        Value::Object(map) => match extended_object(map, depth) {
            Extended::NotSpecial => json_document(map, depth + 1).map(Bson::Document),
            Extended::Special(bson) => bson,
        },
    }
}

fn json_number(number: &Number) -> Bson {
    if let Some(i) = number.as_i64() {
        if let Ok(i32v) = i32::try_from(i) {
            return Bson::Int32(i32v);
        }
        return Bson::Int64(i);
    }
    if let Some(u) = number.as_u64() {
        if let Ok(i64v) = i64::try_from(u) {
            return Bson::Int64(i64v);
        }
    }
    // Floats, and integers beyond i64, become doubles.
    Bson::Double(number.as_f64().unwrap_or(f64::NAN))
}

/// Result of looking at an object for an extended-JSON type marker.
enum Extended {
    /// An ordinary object.
    NotSpecial,
    /// A marker object: the parsed BSON, or `None` when the marker payload
    /// is malformed.
    Special(Option<Bson>),
}

fn as_str(value: Option<&Value>) -> Option<&str> {
    value?.as_str()
}

fn parse_u32(value: Option<&Value>) -> Option<u32> {
    match value? {
        Value::Number(n) => u32::try_from(n.as_u64()?).ok(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn extended_object(map: &Map<String, Value>, depth: usize) -> Extended {
    let (key, value) = match map.len() {
        1 => map.iter().next().unwrap(),
        2 if map.contains_key("$code") && map.contains_key("$scope") => {
            let code = match as_str(map.get("$code")) {
                Some(code) => code.to_string(),
                None => return Extended::Special(None),
            };
            let scope = match map.get("$scope") {
                Some(Value::Object(scope)) => json_document(scope, depth + 1),
                _ => None,
            };
            return Extended::Special(scope.map(|scope| {
                Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code, scope })
            }));
        }
        _ => return Extended::NotSpecial,
    };
    let parsed = match key.as_str() {
        "$oid" => as_str(Some(value))
            .and_then(|s| bson::oid::ObjectId::parse_str(s).ok())
            .map(Bson::ObjectId),
        "$date" => match value {
            Value::String(s) => DateTime::parse_rfc3339_str(s).ok(),
            Value::Number(n) => n.as_i64().map(DateTime::from_millis),
            _ => None,
        }
        .map(Bson::DateTime),
        "$binary" => parse_binary(value),
        "$numberDecimal" => as_str(Some(value))
            .and_then(|s| s.parse::<Decimal128>().ok())
            .map(Bson::Decimal128),
        "$numberInt" => as_str(Some(value))
            .and_then(|s| s.parse::<i32>().ok())
            .map(Bson::Int32),
        "$numberLong" => as_str(Some(value))
            .and_then(|s| s.parse::<i64>().ok())
            .map(Bson::Int64),
        "$numberDouble" => as_str(Some(value)).and_then(parse_double).map(Bson::Double),
        "$regularExpression" => parse_regex(value),
        "$timestamp" => parse_timestamp(value),
        "$code" => as_str(Some(value))
            .map(|s| Bson::JavaScriptCode(s.to_string())),
        "$symbol" => as_str(Some(value)).map(|s| Bson::Symbol(s.to_string())),
        "$minKey" => Some(Bson::MinKey),
        "$maxKey" => Some(Bson::MaxKey),
        "$undefined" => Some(Bson::Undefined),
        _ => return Extended::NotSpecial,
    };
    Extended::Special(parsed)
}

fn parse_binary(value: &Value) -> Option<Bson> {
    let Value::Object(inner) = value else {
        return None;
    };
    if inner.len() != 2 {
        return None;
    }
    let data = BASE64.decode(as_str(inner.get("base64"))?).ok()?;
    let subtype = as_str(inner.get("subType"))?;
    if subtype.len() != 2 {
        return None;
    }
    let subtype = u8::from_str_radix(subtype, 16).ok()?;
    Some(Bson::Binary(Binary {
        subtype: BinarySubtype::from(subtype),
        bytes: data,
    }))
}

fn parse_double(s: &str) -> Option<f64> {
    match s {
        "NaN" => Some(f64::NAN),
        "Infinity" | "Inf" => Some(f64::INFINITY),
        "-Infinity" | "-Inf" => Some(f64::NEG_INFINITY),
        _ => s.parse().ok(),
    }
}

fn parse_regex(value: &Value) -> Option<Bson> {
    let Value::Object(inner) = value else {
        return None;
    };
    if inner.len() != 2 {
        return None;
    }
    Some(Bson::RegularExpression(Regex {
        pattern: as_str(inner.get("pattern"))?.to_string(),
        options: as_str(inner.get("options"))?.to_string(),
    }))
}

fn parse_timestamp(value: &Value) -> Option<Bson> {
    let Value::Object(inner) = value else {
        return None;
    };
    if inner.len() != 2 {
        return None;
    }
    Some(Bson::Timestamp(Timestamp {
        time: parse_u32(inner.get("t"))?,
        increment: parse_u32(inner.get("i"))?,
    }))
}

// ---------------------------------------------------------------------------
// BSON -> JSON
// ---------------------------------------------------------------------------

fn bson_to_json(blob: &[u8]) -> Option<String> {
    if blob.len() < 5 || blob.len() > MAX_INPUT {
        return None;
    }
    // Validate the length prefix before the bson crate allocates from it,
    // and reject trailing bytes so truncated or padded input is NULL.
    let declared = i32::from_le_bytes(blob[..4].try_into().ok()?);
    if declared < 5 || declared as usize != blob.len() {
        return None;
    }
    // The raw API is used on purpose: deserializing into `Document` goes
    // through bson's extended-JSON serde layer, which would reinterpret an
    // ordinary field named "$oid" as an ObjectId marker.
    let document = RawDocument::from_bytes(blob).ok()?;
    let value = raw_document(document, 1)?;
    serde_json::to_string(&value).ok()
}

fn raw_document(document: &RawDocument, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut map = Map::new();
    for item in document.iter() {
        let (key, value) = item.ok()?;
        map.insert(key.to_string(), raw_value(value, depth)?);
    }
    Some(Value::Object(map))
}

fn raw_array(items: &RawArray, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut out = Vec::new();
    for item in items {
        out.push(raw_value(item.ok()?, depth)?);
    }
    Some(Value::Array(out))
}

fn object(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_string(), value);
    }
    Value::Object(map)
}

fn string_value(s: &str) -> Value {
    Value::String(s.to_string())
}

fn number(value: i64) -> Value {
    Value::Number(Number::from(value))
}

fn raw_value(value: RawBsonRef<'_>, depth: usize) -> Option<Value> {
    Some(match value {
        RawBsonRef::Double(f) => {
            if f.is_finite() {
                Number::from_f64(f).map_or(Value::Null, Value::Number)
            } else {
                let text = if f.is_nan() {
                    "NaN"
                } else if f > 0.0 {
                    "Infinity"
                } else {
                    "-Infinity"
                };
                object(vec![("$numberDouble", string_value(text))])
            }
        }
        RawBsonRef::String(s) => string_value(s),
        RawBsonRef::Array(items) => raw_array(items, depth + 1)?,
        RawBsonRef::Document(document) => raw_document(document, depth + 1)?,
        RawBsonRef::Boolean(b) => Value::Bool(b),
        RawBsonRef::Null => Value::Null,
        RawBsonRef::RegularExpression(regex) => object(vec![(
            "$regularExpression",
            object(vec![
                ("pattern", string_value(regex.pattern)),
                ("options", string_value(regex.options)),
            ]),
        )]),
        RawBsonRef::JavaScriptCode(code) => object(vec![("$code", string_value(code))]),
        RawBsonRef::JavaScriptCodeWithScope(code) => object(vec![
            ("$code", string_value(code.code)),
            ("$scope", raw_document(code.scope, depth + 1)?),
        ]),
        RawBsonRef::Int32(n) => number(i64::from(n)),
        RawBsonRef::Int64(n) => number(n),
        RawBsonRef::Timestamp(ts) => object(vec![(
            "$timestamp",
            object(vec![
                ("t", number(i64::from(ts.time))),
                ("i", number(i64::from(ts.increment))),
            ]),
        )]),
        RawBsonRef::Binary(binary) => {
            let subtype: u8 = binary.subtype.into();
            object(vec![(
                "$binary",
                object(vec![
                    ("base64", string_value(&BASE64.encode(binary.bytes))),
                    ("subType", string_value(&format!("{subtype:02x}"))),
                ]),
            )])
        }
        RawBsonRef::ObjectId(oid) => object(vec![("$oid", string_value(&oid.to_hex()))]),
        RawBsonRef::DateTime(date) => {
            let value = match date.try_to_rfc3339_string() {
                Ok(text) => string_value(&text),
                Err(_) => number(date.timestamp_millis()),
            };
            object(vec![("$date", value)])
        }
        RawBsonRef::Symbol(s) => object(vec![("$symbol", string_value(s))]),
        RawBsonRef::Decimal128(decimal) => {
            object(vec![("$numberDecimal", string_value(&decimal.to_string()))])
        }
        RawBsonRef::Undefined => object(vec![("$undefined", Value::Bool(true))]),
        RawBsonRef::MaxKey => object(vec![("$maxKey", number(1))]),
        RawBsonRef::MinKey => object(vec![("$minKey", number(1))]),
        // Deprecated and without public accessors: keep it visible as text.
        RawBsonRef::DbPointer(pointer) => {
            object(vec![("$dbPointer", string_value(&format!("{pointer:?}")))])
        }
    })
}
