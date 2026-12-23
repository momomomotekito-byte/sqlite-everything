//! Fixed-width integer arrays stored in BLOBs.
//!
//! An array is a sequence of unsigned 32-bit integers. In a BLOB every
//! element is stored as exactly 4 bytes in little-endian order, so an array
//! of `n` elements occupies `4 * n` bytes.
//!
//! Functions taking an array argument accept either such a BLOB or a TEXT
//! list of comma-separated numbers ("1,2,3"); text is handy for writing
//! values by hand in SQL. A blob whose length is not a multiple of 4 and a
//! text element that is not a number are reported as SQL errors.
//!
//! Indexes are 0-based. An index that is negative or >= the array length is
//! out of range: read/write functions return NULL for it. Values written
//! into an array are clamped to the u32 range. No input can make these
//! functions panic.

use crate::util::{err, flags};
use rusqlite::{functions::Context, types::Value, Result};

/// Upper bound for the element count accepted by `blob_new` (4 MiB of data).
const MAX_ELEMENTS: i64 = 1_000_000;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    // ---- construction / inspection ----
    db.create_scalar_function("blob_new", 1, flags(), |ctx| {
        let n = int_arg(ctx, 0)?;
        if n < 0 {
            return Ok(Value::Blob(Vec::new()));
        }
        if n > MAX_ELEMENTS {
            return Err(err(&format!(
                "blob_new: n must be between 0 and {MAX_ELEMENTS}"
            )));
        }
        Ok(Value::Blob(vec![0u8; (n as usize).saturating_mul(4)]))
    })?;
    db.create_scalar_function("blob_len", 1, flags(), |ctx| {
        Ok(array_arg(ctx, 0)?.len() as i64)
    })?;

    // ---- element access ----
    db.create_scalar_function("blob_get", 2, flags(), |ctx| {
        let values = array_arg(ctx, 0)?;
        let index = int_arg(ctx, 1)?;
        Ok(
            match index_of(index, values.len()).and_then(|i| values.get(i)) {
                Some(value) => Value::Integer(i64::from(*value)),
                None => Value::Null,
            },
        )
    })?;
    db.create_scalar_function("blob_set", 3, flags(), |ctx| {
        let mut values = array_arg(ctx, 0)?;
        let index = int_arg(ctx, 1)?;
        let value = clamp_u32(int_arg(ctx, 2)?);
        match index_of(index, values.len()) {
            Some(i) => {
                if let Some(slot) = values.get_mut(i) {
                    *slot = value;
                }
                Ok(Value::Blob(array_to_blob(&values)))
            }
            None => Ok(Value::Null),
        }
    })?;
    db.create_scalar_function("blob_push", 2, flags(), |ctx| {
        let mut values = array_arg(ctx, 0)?;
        values.push(clamp_u32(int_arg(ctx, 1)?));
        Ok(Value::Blob(array_to_blob(&values)))
    })?;

    // ---- slicing / joining ----
    db.create_scalar_function("blob_slice", 3, flags(), |ctx| {
        let values = array_arg(ctx, 0)?;
        let start = int_arg(ctx, 1)?;
        let len = int_arg(ctx, 2)?;
        Ok(Value::Blob(array_to_blob(slice_values(
            &values, start, len,
        ))))
    })?;
    db.create_scalar_function("blob_concat", 2, flags(), |ctx| {
        let mut values = array_arg(ctx, 0)?;
        values.extend_from_slice(&array_arg(ctx, 1)?);
        Ok(Value::Blob(array_to_blob(&values)))
    })?;

    // ---- TEXT list conversions ----
    db.create_scalar_function("blob_from_list", 1, flags(), |ctx| {
        Ok(Value::Blob(array_to_blob(&array_arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("blob_to_list", 1, flags(), |ctx| {
        Ok(join_numbers(&array_arg(ctx, 0)?, ','))
    })?;
    db.create_scalar_function("blob_each", 1, flags(), |ctx| {
        Ok(join_numbers(&array_arg(ctx, 0)?, '|'))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

/// Array argument: a BLOB of 4-byte little-endian u32 elements, or a TEXT
/// list of comma-separated numbers.
fn array_arg(ctx: &Context<'_>, i: usize) -> Result<Vec<u32>> {
    match ctx.get::<Value>(i)? {
        Value::Blob(bytes) => blob_to_array(&bytes),
        Value::Text(text) => parse_list(&text),
        other => Err(err(&format!(
            "expected a blob or a text list, got {}",
            type_name(&other)
        ))),
    }
}

/// Integer argument: INTEGER, REAL (truncated toward zero) or numeric TEXT.
fn int_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    match ctx.get::<Value>(i)? {
        Value::Integer(n) => Ok(n),
        Value::Real(f) if f.is_finite() => Ok(f.trunc() as i64),
        Value::Text(t) => t
            .trim()
            .parse::<i64>()
            .map_err(|_| err(&format!("expected an integer argument, got {t:?}"))),
        other => Err(err(&format!(
            "expected an integer argument, got {}",
            type_name(&other)
        ))),
    }
}

// ---------------------------------------------------------------------------
// encoding / decoding
// ---------------------------------------------------------------------------

/// Converts a BLOB into u32 elements. The length must be a multiple of 4.
fn blob_to_array(bytes: &[u8]) -> Result<Vec<u32>> {
    if bytes.len() % 4 != 0 {
        return Err(err("blob length must be a multiple of 4 (u32 elements)"));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|chunk| match <[u8; 4]>::try_from(chunk) {
            Ok(word) => u32::from_le_bytes(word),
            // chunks_exact(4) always yields 4 bytes; this arm is unreachable.
            Err(_) => 0,
        })
        .collect())
}

/// Converts u32 elements into a BLOB of 4-byte little-endian words.
fn array_to_blob(values: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len().saturating_mul(4));
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Parses "1,2,3" into elements. Surrounding whitespace is ignored, an empty
/// string is an empty array, and every element is clamped to the u32 range.
fn parse_list(text: &str) -> Result<Vec<u32>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    trimmed
        .split(',')
        .map(|part| {
            let part = part.trim();
            part.parse::<i64>()
                .map(clamp_u32)
                .map_err(|_| err(&format!("invalid u32 element: {part:?}")))
        })
        .collect()
}

/// Clamps an integer to 0..=u32::MAX.
fn clamp_u32(n: i64) -> u32 {
    n.clamp(0, i64::from(u32::MAX)) as u32
}

/// Renders elements as decimal numbers joined by `sep`.
fn join_numbers(values: &[u32], sep: char) -> String {
    let mut out = String::new();
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            out.push(sep);
        }
        out.push_str(&value.to_string());
    }
    out
}

/// 0-based index into an array of `len` elements; None when out of range.
fn index_of(index: i64, len: usize) -> Option<usize> {
    match usize::try_from(index) {
        Ok(i) if i < len => Some(i),
        _ => None,
    }
}

/// Elements `start .. start + len`, clamped to the array bounds. `start` is
/// clamped to 0..=length and a negative or zero `len` yields an empty slice.
fn slice_values(values: &[u32], start: i64, len: i64) -> &[u32] {
    if len <= 0 {
        return &[];
    }
    let start = match usize::try_from(start.max(0)) {
        Ok(n) => n.min(values.len()),
        Err(_) => values.len(),
    };
    let len = match usize::try_from(len) {
        Ok(n) => n,
        Err(_) => usize::MAX,
    };
    let end = start.saturating_add(len).min(values.len());
    match values.get(start..end) {
        Some(slice) => slice,
        None => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn little_endian_layout_and_length() -> Result<()> {
        let db = db()?;
        // One element is exactly 4 bytes, least significant byte first.
        let bytes: Vec<u8> = db.query_row("select blob_from_list('258')", [], |r| r.get(0))?;
        assert_eq!(bytes, vec![0x02, 0x01, 0x00, 0x00]);
        let value: i64 = db.query_row("select blob_get(x'02010000', 0)", [], |r| r.get(0))?;
        assert_eq!(value, 258);
        // blob_len counts elements, not bytes.
        let len: i64 = db.query_row("select blob_len(blob_new(3))", [], |r| r.get(0))?;
        assert_eq!(len, 3);
        let bytes: Vec<u8> = db.query_row("select blob_new(3)", [], |r| r.get(0))?;
        assert_eq!(bytes, vec![0u8; 12]);
        // A negative count is an empty array.
        let len: i64 = db.query_row("select blob_len(blob_new(-3))", [], |r| r.get(0))?;
        assert_eq!(len, 0);
        Ok(())
    }

    #[test]
    fn get_set_push_and_bounds() -> Result<()> {
        let db = db()?;
        let value: i64 =
            db.query_row("select blob_get(blob_set(blob_new(3), 1, 7), 1)", [], |r| {
                r.get(0)
            })?;
        assert_eq!(value, 7);
        // Out-of-range reads and writes are NULL.
        let read: Option<i64> =
            db.query_row("select blob_get(blob_new(2), 5)", [], |r| r.get(0))?;
        assert_eq!(read, None);
        let read: Option<i64> =
            db.query_row("select blob_get(blob_new(2), -1)", [], |r| r.get(0))?;
        assert_eq!(read, None);
        let written: Option<Vec<u8>> =
            db.query_row("select blob_set(blob_new(2), 5, 1)", [], |r| r.get(0))?;
        assert_eq!(written, None);
        // Values are clamped to the u32 range.
        let low: i64 = db.query_row("select blob_get(blob_push(blob_new(0), -5), 0)", [], |r| {
            r.get(0)
        })?;
        assert_eq!(low, 0);
        let high: i64 = db.query_row(
            "select blob_get(blob_push(blob_new(0), 5000000000), 0)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(high, i64::from(u32::MAX));
        let set_low: i64 = db.query_row(
            "select blob_get(blob_set(blob_new(1), 0, -1), 0)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(set_low, 0);
        Ok(())
    }

    #[test]
    fn slice_and_concat() -> Result<()> {
        let db = db()?;
        let list = |sql: &str| -> Result<String> { db.query_row(sql, [], |r| r.get(0)) };
        assert_eq!(
            list("select blob_to_list(blob_slice(blob_from_list('1,2,3,4,5'), 1, 3))")?,
            "2,3,4"
        );
        // start is clamped and len counts elements.
        assert_eq!(
            list("select blob_to_list(blob_slice(blob_from_list('1,2,3'), 99, 2))")?,
            ""
        );
        assert_eq!(
            list("select blob_to_list(blob_slice(blob_from_list('1,2,3'), 1, 99))")?,
            "2,3"
        );
        // A negative len is empty; a negative start clamps to 0.
        assert_eq!(
            list("select blob_to_list(blob_slice(blob_from_list('1,2,3'), -5, -1))")?,
            ""
        );
        assert_eq!(
            list("select blob_to_list(blob_slice(blob_from_list('1,2,3'), -5, 2))")?,
            "1,2"
        );
        assert_eq!(
            list("select blob_to_list(blob_concat(blob_from_list('1,2'), blob_from_list('3')))")?,
            "1,2,3"
        );
        Ok(())
    }

    #[test]
    fn list_conversions_and_errors() -> Result<()> {
        let db = db()?;
        // TEXT lists are accepted wherever an array is expected.
        let len: i64 = db.query_row("select blob_len('7,8,9,10')", [], |r| r.get(0))?;
        assert_eq!(len, 4);
        let each: String =
            db.query_row("select blob_each(blob_from_list(' 4 , 5 '))", [], |r| {
                r.get(0)
            })?;
        assert_eq!(each, "4|5");
        // Whitespace-only text and an empty BLOB are empty arrays.
        let len: i64 = db.query_row("select blob_len('')", [], |r| r.get(0))?;
        assert_eq!(len, 0);
        let each: String = db.query_row("select blob_each(x'')", [], |r| r.get(0))?;
        assert_eq!(each, "");
        // Malformed input is an error, never a panic.
        assert!(db
            .query_row("select blob_len('1,x')", [], |r| r.get::<_, i64>(0))
            .is_err());
        assert!(db
            .query_row("select blob_len(x'0102')", [], |r| r.get::<_, i64>(0))
            .is_err());
        assert!(db
            .query_row("select blob_new(1000001)", [], |r| r.get::<_, Vec<u8>>(0))
            .is_err());
        Ok(())
    }
}
