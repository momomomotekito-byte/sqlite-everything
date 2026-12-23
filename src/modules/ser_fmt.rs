//! CBOR (RFC 8949) and MessagePack conversions between JSON text and the
//! compact binary encodings.
//!
//! ```sql
//! SELECT cbor_to_json(json_to_cbor('{"a":[1,true,null]}'));
//! SELECT msgpack_to_json(json_to_msgpack('{"a":[1,true,null]}'));
//! ```
//!
//! Encoding rules:
//!
//! - integers are written as integers, every other number as a 64-bit float
//! - JSON objects become maps with text keys
//! - on decoding, byte strings become base64 TEXT (JSON has no byte type);
//!   use `base64_decode` to get the bytes back
//! - CBOR tags are skipped and their payload is decoded; CBOR maps with
//!   non-text keys turn the key into its JSON text (`1` -> `"1"`)
//! - MessagePack extension values are rejected
//!
//! Malformed input, NULL, inputs nested deeper than 128 levels and
//! MessagePack extensions yield NULL instead of an error.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use rusqlite::functions::Context;
use serde_json::{Number, Value};

use crate::util::flags;

/// Maximum nesting depth, matching `serde_json`'s recursion limit.
const MAX_DEPTH: usize = 128;
/// Largest accepted input document.
const MAX_INPUT: usize = 16 << 20;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("json_to_cbor", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| {
            let value: Value = serde_json::from_str(&doc).ok()?;
            let mut out = Vec::new();
            cbor_encode(&value, &mut out);
            Some(out)
        }))
    })?;
    db.create_scalar_function("cbor_to_json", 1, flags(), |ctx| {
        Ok(blob(ctx, 0).and_then(|data| {
            let mut reader = Cbor {
                data: &data,
                pos: 0,
                depth: 0,
            };
            let value = reader.value()?;
            if reader.pos != reader.data.len() {
                return None;
            }
            serde_json::to_string(&value).ok()
        }))
    })?;
    db.create_scalar_function("json_to_msgpack", 1, flags(), |ctx| {
        Ok(text(ctx, 0).and_then(|doc| {
            let value: Value = serde_json::from_str(&doc).ok()?;
            let mut out = Vec::new();
            msgpack_encode(&value, &mut out);
            Some(out)
        }))
    })?;
    db.create_scalar_function("msgpack_to_json", 1, flags(), |ctx| {
        Ok(blob(ctx, 0).and_then(|data| {
            let mut reader = Msgpack {
                data: &data,
                pos: 0,
                depth: 0,
            };
            let value = reader.value()?;
            if reader.pos != reader.data.len() {
                return None;
            }
            serde_json::to_string(&value).ok()
        }))
    })?;
    Ok(())
}

/// JSON text argument: text as-is, scalars rendered as JSON, NULL as `null`.
fn text(ctx: &Context<'_>, i: usize) -> Option<String> {
    match ctx.get_raw(i) {
        rusqlite::types::ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
        rusqlite::types::ValueRef::Integer(n) => Some(n.to_string()),
        rusqlite::types::ValueRef::Real(r) => Some(r.to_string()),
        rusqlite::types::ValueRef::Null | rusqlite::types::ValueRef::Blob(_) => None,
    }
}

/// BLOB argument; TEXT is accepted as its UTF-8 bytes.
fn blob(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    let value = ctx.get_raw(i);
    let bytes = match value {
        rusqlite::types::ValueRef::Blob(b) => b.to_vec(),
        rusqlite::types::ValueRef::Text(t) => t.to_vec(),
        _ => return None,
    };
    (bytes.len() <= MAX_INPUT).then_some(bytes)
}

// ---------------------------------------------------------------------------
// CBOR
// ---------------------------------------------------------------------------

/// Write a CBOR head: major type plus its argument in the shortest form.
fn cbor_head(major: u8, value: u64, out: &mut Vec<u8>) {
    let prefix = major << 5;
    if value < 24 {
        out.push(prefix | value as u8);
    } else if value <= u64::from(u8::MAX) {
        out.push(prefix | 24);
        out.push(value as u8);
    } else if value <= u64::from(u16::MAX) {
        out.push(prefix | 25);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= u64::from(u32::MAX) {
        out.push(prefix | 26);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(prefix | 27);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn cbor_encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(0xf6),
        Value::Bool(true) => out.push(0xf5),
        Value::Bool(false) => out.push(0xf4),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                if i >= 0 {
                    cbor_head(0, i as u64, out);
                } else {
                    cbor_head(1, (-1 - i) as u64, out);
                }
            } else if let Some(u) = number.as_u64() {
                cbor_head(0, u, out);
            } else {
                let f = number.as_f64().unwrap_or(f64::NAN);
                out.push(0xfb);
                out.extend_from_slice(&f.to_bits().to_be_bytes());
            }
        }
        Value::String(s) => {
            cbor_head(3, s.len() as u64, out);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            cbor_head(4, items.len() as u64, out);
            for item in items {
                cbor_encode(item, out);
            }
        }
        Value::Object(map) => {
            cbor_head(5, map.len() as u64, out);
            for (key, item) in map {
                cbor_head(3, key.len() as u64, out);
                out.extend_from_slice(key.as_bytes());
                cbor_encode(item, out);
            }
        }
    }
}

struct Cbor<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Cbor<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    /// Major type, the 5-bit info field and argument; a `None` argument means
    /// indefinite length.
    fn head(&mut self) -> Option<(u8, u8, Option<u64>)> {
        let b = self.byte()?;
        let major = b >> 5;
        let info = b & 0x1f;
        let arg = match info {
            0..=23 => Some(u64::from(info)),
            24 => Some(u64::from(self.byte()?)),
            25 => Some(u64::from(u16::from_be_bytes(
                self.take(2)?.try_into().ok()?,
            ))),
            26 => Some(u64::from(u32::from_be_bytes(
                self.take(4)?.try_into().ok()?,
            ))),
            27 => Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?)),
            31 => None,
            _ => return None,
        };
        Some((major, info, arg))
    }

    /// Concatenated chunks of an indefinite-length string.
    fn chunks(&mut self, major: u8) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            if self.data.get(self.pos) == Some(&0xff) {
                self.pos += 1;
                return Some(out);
            }
            let (chunk_major, _, len) = self.head()?;
            if chunk_major != major {
                return None;
            }
            out.extend_from_slice(self.take(usize::try_from(len?).ok()?)?);
        }
    }

    fn string(&mut self, len: Option<u64>) -> Option<Value> {
        let bytes = match len {
            Some(len) => self.take(usize::try_from(len).ok()?)?.to_vec(),
            None => self.chunks(3)?,
        };
        Some(Value::String(String::from_utf8(bytes).ok()?))
    }

    fn bytes(&mut self, len: Option<u64>) -> Option<Value> {
        let bytes = match len {
            Some(len) => self.take(usize::try_from(len).ok()?)?.to_vec(),
            None => self.chunks(2)?,
        };
        Some(Value::String(BASE64.encode(bytes)))
    }

    fn nested(&mut self) -> Option<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        Some(())
    }

    fn value(&mut self) -> Option<Value> {
        let (major, info, arg) = self.head()?;
        match major {
            0 => Some(Value::Number(Number::from(arg?))),
            1 => {
                let n = arg?;
                let value = -1i128 - i128::from(n);
                Some(Value::Number(Number::from(i64::try_from(value).ok()?)))
            }
            2 => self.bytes(arg),
            3 => self.string(arg),
            4 => {
                self.nested()?;
                let mut items = Vec::new();
                match arg {
                    Some(len) => {
                        for _ in 0..len {
                            items.push(self.value()?);
                        }
                    }
                    None => loop {
                        if self.data.get(self.pos) == Some(&0xff) {
                            self.pos += 1;
                            break;
                        }
                        items.push(self.value()?);
                    },
                }
                self.depth -= 1;
                Some(Value::Array(items))
            }
            5 => {
                self.nested()?;
                let mut map = serde_json::Map::new();
                let mut entry = |this: &mut Self| -> Option<()> {
                    let key = this.value()?;
                    let key = match key {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    let value = this.value()?;
                    map.insert(key, value);
                    Some(())
                };
                match arg {
                    Some(len) => {
                        for _ in 0..len {
                            entry(self)?;
                        }
                    }
                    None => loop {
                        if self.data.get(self.pos) == Some(&0xff) {
                            self.pos += 1;
                            break;
                        }
                        entry(self)?;
                    },
                }
                self.depth -= 1;
                Some(Value::Object(map))
            }
            6 => {
                // Tag: the payload is what matters for JSON.
                let _tag = arg?;
                self.nested()?;
                let value = self.value();
                self.depth -= 1;
                value
            }
            _ => match info {
                20 => Some(Value::Bool(false)),
                21 => Some(Value::Bool(true)),
                // null, undefined and every other simple value.
                22 | 23 => Some(Value::Null),
                // For major type 7 the argument is the float payload.
                25 => Some(float_value(f64::from(half_to_f32(
                    u16::try_from(arg?).ok()?,
                )))),
                26 => Some(float_value(f64::from(f32::from_bits(
                    u32::try_from(arg?).ok()?,
                )))),
                27 => Some(float_value(f64::from_bits(arg?))),
                _ => None,
            },
        }
    }
}

/// IEEE 754 binary16 -> f32.
fn half_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0f32 } else { 1.0f32 };
    let exponent = (bits >> 10) & 0x1f;
    let mantissa = bits & 0x3ff;
    match exponent {
        0 => sign * (mantissa as f32) * 2f32.powi(-24),
        31 => {
            if mantissa == 0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * (1.0 + f32::from(mantissa) / 1024.0) * 2f32.powi(i32::from(exponent) - 15),
    }
}

/// A float as a JSON value; non-finite numbers become NULL.
fn float_value(f: f64) -> Value {
    Number::from_f64(f).map_or(Value::Null, Value::Number)
}

// ---------------------------------------------------------------------------
// MessagePack
// ---------------------------------------------------------------------------

fn msgpack_encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.push(0xc0),
        Value::Bool(true) => out.push(0xc3),
        Value::Bool(false) => out.push(0xc2),
        Value::Number(number) => {
            if let Some(i) = number.as_i64() {
                msgpack_int(i, out);
            } else if let Some(u) = number.as_u64() {
                msgpack_uint(u, out);
            } else {
                out.push(0xcb);
                out.extend_from_slice(&number.as_f64().unwrap_or(f64::NAN).to_bits().to_be_bytes());
            }
        }
        Value::String(s) => {
            let len = s.len();
            if len < 32 {
                out.push(0xa0 | len as u8);
            } else if len <= usize::from(u8::MAX) {
                out.push(0xd9);
                out.push(len as u8);
            } else if len <= usize::from(u16::MAX) {
                out.push(0xda);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xdb);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            let len = items.len();
            if len < 16 {
                out.push(0x90 | len as u8);
            } else if len <= usize::from(u16::MAX) {
                out.push(0xdc);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xdd);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            for item in items {
                msgpack_encode(item, out);
            }
        }
        Value::Object(map) => {
            let len = map.len();
            if len < 16 {
                out.push(0x80 | len as u8);
            } else if len <= usize::from(u16::MAX) {
                out.push(0xde);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            } else {
                out.push(0xdf);
                out.extend_from_slice(&(len as u32).to_be_bytes());
            }
            for (key, item) in map {
                msgpack_encode(&Value::String(key.clone()), out);
                msgpack_encode(item, out);
            }
        }
    }
}

fn msgpack_uint(value: u64, out: &mut Vec<u8>) {
    if value <= 0x7f {
        out.push(value as u8);
    } else if value <= u64::from(u8::MAX) {
        out.push(0xcc);
        out.push(value as u8);
    } else if value <= u64::from(u16::MAX) {
        out.push(0xcd);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= u64::from(u32::MAX) {
        out.push(0xce);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

fn msgpack_int(value: i64, out: &mut Vec<u8>) {
    if value >= 0 {
        msgpack_uint(value as u64, out);
    } else if value >= -32 {
        out.push(0xe0 | (value as i8 as u8 & 0x1f));
    } else if value >= i64::from(i8::MIN) {
        out.push(0xd0);
        out.push(value as i8 as u8);
    } else if value >= i64::from(i16::MIN) {
        out.push(0xd1);
        out.extend_from_slice(&(value as i16).to_be_bytes());
    } else if value >= i64::from(i32::MIN) {
        out.push(0xd2);
        out.extend_from_slice(&(value as i32).to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&value.to_be_bytes());
    }
}

struct Msgpack<'a> {
    data: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Msgpack<'_> {
    fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn be_u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    fn be_u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    fn be_u64(&mut self) -> Option<u64> {
        Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }

    fn string(&mut self, len: usize) -> Option<Value> {
        let bytes = self.take(len)?.to_vec();
        Some(Value::String(String::from_utf8(bytes).ok()?))
    }

    fn array(&mut self, len: usize) -> Option<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut items = Vec::with_capacity(len.min(1024));
        for _ in 0..len {
            items.push(self.value()?);
        }
        self.depth -= 1;
        Some(Value::Array(items))
    }

    fn map(&mut self, len: usize) -> Option<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let mut map = serde_json::Map::new();
        for _ in 0..len {
            let key = match self.value()? {
                Value::String(s) => s,
                other => other.to_string(),
            };
            map.insert(key, self.value()?);
        }
        self.depth -= 1;
        Some(Value::Object(map))
    }

    fn value(&mut self) -> Option<Value> {
        let tag = self.byte()?;
        match tag {
            0xc0 => Some(Value::Null),
            0xc2 => Some(Value::Bool(false)),
            0xc3 => Some(Value::Bool(true)),
            0x00..=0x7f => Some(Value::Number(Number::from(tag))),
            0xe0..=0xff => Some(Value::Number(Number::from(i64::from(tag as i8)))),
            0x80..=0x8f => self.map(usize::from(tag & 0x0f)),
            0x90..=0x9f => self.array(usize::from(tag & 0x0f)),
            0xa0..=0xbf => self.string(usize::from(tag & 0x1f)),
            0xc4 => {
                let len = usize::from(self.byte()?);
                Some(Value::String(BASE64.encode(self.take(len)?)))
            }
            0xc5 => {
                let len = usize::from(self.be_u16()?);
                Some(Value::String(BASE64.encode(self.take(len)?)))
            }
            0xc6 => {
                let len = usize::try_from(self.be_u32()?).ok()?;
                Some(Value::String(BASE64.encode(self.take(len)?)))
            }
            0xca => {
                let bits = self.be_u32()?;
                Some(float_value(f64::from(f32::from_bits(bits))))
            }
            0xcb => {
                let bits = self.be_u64()?;
                Number::from_f64(f64::from_bits(bits))
                    .map_or(Some(Value::Null), |n| Some(Value::Number(n)))
            }
            0xcc => Some(Value::Number(Number::from(self.byte()?))),
            0xcd => Some(Value::Number(Number::from(self.be_u16()?))),
            0xce => Some(Value::Number(Number::from(self.be_u32()?))),
            0xcf => Some(Value::Number(Number::from(self.be_u64()?))),
            0xd0 => Some(Value::Number(Number::from(i64::from(self.byte()? as i8)))),
            0xd1 => Some(Value::Number(Number::from(
                i64::from(self.be_u16()? as i16),
            ))),
            0xd2 => Some(Value::Number(Number::from(
                i64::from(self.be_u32()? as i32),
            ))),
            0xd3 => Some(Value::Number(Number::from(self.be_u64()? as i64))),
            0xd9 => {
                let len = usize::from(self.byte()?);
                self.string(len)
            }
            0xda => {
                let len = usize::from(self.be_u16()?);
                self.string(len)
            }
            0xdb => {
                let len = usize::try_from(self.be_u32()?).ok()?;
                self.string(len)
            }
            0xdc => {
                let len = usize::from(self.be_u16()?);
                self.array(len)
            }
            0xdd => {
                let len = usize::try_from(self.be_u32()?).ok()?;
                self.array(len)
            }
            0xde => {
                let len = usize::from(self.be_u16()?);
                self.map(len)
            }
            0xdf => {
                let len = usize::try_from(self.be_u32()?).ok()?;
                self.map(len)
            }
            // Ext types have no JSON representation.
            _ => None,
        }
    }
}
