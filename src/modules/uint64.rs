//! Unsigned 64-bit integer helpers.
//!
//! SQLite's INTEGER is a signed 64-bit value, so the upper half of the
//! unsigned 64-bit range cannot be represented as a number. Unsigned 64-bit
//! values are therefore handled as an 8-byte big-endian BLOB (the same layout
//! as `u64::to_be_bytes`), and INTEGER is only used where the result is
//! guaranteed to fit in signed SQLite space.
//!
//! All value arguments go through one shared helper that accepts:
//! - an 8-byte big-endian BLOB,
//! - an INTEGER (its two's-complement bit pattern, so `-1` means `2^64 - 1`),
//! - a non-negative REAL (truncated toward zero),
//! - hexadecimal TEXT (optional `0x` prefix and `_` separators).
//!
//! Invalid input raises an SQL error; no input can make these functions panic.

use crate::util::{err, flags};
use rusqlite::{functions::Context, types::Value, Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    // ---- conversions between hex text and the 8-byte BLOB form ----
    db.create_scalar_function("uint64_from_hex", 1, flags(), |ctx| {
        Ok(Some(u64_arg(ctx, 0)?.to_be_bytes().to_vec()))
    })?;
    db.create_scalar_function("uint64_to_hex", 1, flags(), |ctx| {
        Ok(format!("{:016x}", u64_arg(ctx, 0)?))
    })?;

    // ---- wrapping arithmetic: overflow wraps modulo 2^64 ----
    db.create_scalar_function("uint64_add", 2, flags(), |ctx| {
        let a = u64_arg(ctx, 0)?;
        let b = u64_arg(ctx, 1)?;
        Ok(Some(a.wrapping_add(b).to_be_bytes().to_vec()))
    })?;
    db.create_scalar_function("uint64_sub", 2, flags(), |ctx| {
        let a = u64_arg(ctx, 0)?;
        let b = u64_arg(ctx, 1)?;
        Ok(Some(a.wrapping_sub(b).to_be_bytes().to_vec()))
    })?;
    db.create_scalar_function("uint64_mul", 2, flags(), |ctx| {
        let a = u64_arg(ctx, 0)?;
        let b = u64_arg(ctx, 1)?;
        Ok(Some(a.wrapping_mul(b).to_be_bytes().to_vec()))
    })?;

    // ---- comparison (unsigned, unlike SQLite's signed INTEGER order) ----
    db.create_scalar_function("uint64_cmp", 2, flags(), |ctx| {
        let a = u64_arg(ctx, 0)?;
        let b = u64_arg(ctx, 1)?;
        Ok(if a < b {
            -1i64
        } else if a > b {
            1
        } else {
            0
        })
    })?;

    // ---- reinterpretation between SQLite's signed view and the raw bits ----
    db.create_scalar_function("uint64_to_i64", 1, flags(), |ctx| {
        Ok(u64_arg(ctx, 0)? as i64)
    })?;
    db.create_scalar_function("i64_to_uint64", 1, flags(), |ctx| {
        Ok(Some(u64_arg(ctx, 0)?.to_be_bytes().to_vec()))
    })?;

    // ---- division: dividing by zero has no unsigned answer, so NULL ----
    db.create_scalar_function("uint64_div", 2, flags(), |ctx| {
        let a = u64_arg(ctx, 0)?;
        let b = u64_arg(ctx, 1)?;
        Ok(if b == 0 {
            None
        } else {
            Some((a / b).to_be_bytes().to_vec())
        })
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

/// Reads argument `i` as an unsigned 64-bit value.
///
/// BLOB must be exactly 8 bytes (big-endian). TEXT is hexadecimal, not
/// decimal. NULL and unsupported types raise an error.
fn u64_arg(ctx: &Context<'_>, i: usize) -> Result<u64> {
    match ctx.get::<Value>(i)? {
        Value::Blob(bytes) => blob_to_u64(&bytes),
        Value::Integer(n) => Ok(n as u64),
        Value::Real(r) => real_to_u64(r),
        Value::Text(text) => parse_hex_u64(&text),
        Value::Null => Err(err("expected a blob, number or hex text, got null")),
    }
}

/// 8-byte big-endian BLOB -> u64.
fn blob_to_u64(bytes: &[u8]) -> Result<u64> {
    let arr: [u8; 8] = bytes.try_into().map_err(|_| {
        err(&format!(
            "expected an 8-byte big-endian blob, got {} bytes",
            bytes.len()
        ))
    })?;
    Ok(u64::from_be_bytes(arr))
}

/// Non-negative finite REAL -> u64 (truncated toward zero).
///
/// `u64::MAX` is not exactly representable as f64, so values that round up to
/// 2^64 are rejected; pass such values as BLOB or hex TEXT instead.
fn real_to_u64(r: f64) -> Result<u64> {
    const TWO_POW_64: f64 = 18_446_744_073_709_551_616.0;
    if !r.is_finite() || r < 0.0 || r >= TWO_POW_64 {
        return Err(err("expected a real in [0, 2^64)"));
    }
    Ok(r.trunc() as u64)
}

/// Hexadecimal TEXT -> u64.
///
/// Accepts an optional `0x` / `0X` prefix, `_` separators and any letter
/// case. An empty string, a non-hex digit or a value above `u64::MAX` is an
/// error.
fn parse_hex_u64(text: &str) -> Result<u64> {
    let trimmed = text.trim();
    let digits = if let Some(rest) = trimmed.strip_prefix("0x") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("0X") {
        rest
    } else {
        trimmed
    };
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() {
        return Err(err("expected hexadecimal text"));
    }
    u64::from_str_radix(&cleaned, 16)
        .map_err(|_| err(&format!("invalid unsigned 64-bit hex value: {text:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn one<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> Result<T> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn hex_text_round_trips_as_an_8_byte_blob() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(uint64_from_hex('deadbeefcafebabe'))"
            )?,
            "deadbeefcafebabe"
        );
        // Prefix, separators and short input are accepted; output is padded.
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(uint64_from_hex('0x1_2'))")?,
            "0000000000000012"
        );
        assert_eq!(
            one::<Vec<u8>>(&db, "select uint64_from_hex(1)")?,
            vec![0, 0, 0, 0, 0, 0, 0, 1]
        );
        assert_eq!(
            one::<String>(&db, "select typeof(uint64_from_hex('1'))")?,
            "blob"
        );
        assert_eq!(one::<i64>(&db, "select length(uint64_from_hex('1'))")?, 8);
        // Invalid hex raises an SQL error instead of returning garbage.
        assert!(db
            .query_row("select uint64_from_hex('zz')", [], |row| row
                .get::<_, Vec<u8>>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn arithmetic_wraps_modulo_2_pow_64() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(uint64_add('ffffffffffffffff', 1))"
            )?,
            "0000000000000000"
        );
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(uint64_sub(0, 1))")?,
            "ffffffffffffffff"
        );
        // 2^32 * 2^32 = 2^64, which wraps to zero.
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(uint64_mul('100000000', '100000000'))"
            )?,
            "0000000000000000"
        );
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(uint64_mul('ffffffff', 'ffffffff'))"
            )?,
            "fffffffe00000001"
        );
        Ok(())
    }

    #[test]
    fn comparison_is_unsigned_and_conversions_reinterpret_bits() -> Result<()> {
        let db = db()?;
        // Signed SQLite would call 0xffff... -1; unsigned it is the maximum.
        assert_eq!(
            one::<i64>(&db, "select uint64_cmp('ffffffffffffffff', 1)")?,
            1
        );
        assert_eq!(
            one::<i64>(
                &db,
                "select uint64_cmp('8000000000000000', '7fffffffffffffff')"
            )?,
            1
        );
        assert_eq!(one::<i64>(&db, "select uint64_cmp(42, '2a')")?, 0);
        assert_eq!(one::<i64>(&db, "select uint64_cmp(1, 2)")?, -1);

        // Values >= 2^63 become negative integers and survive the round trip.
        assert_eq!(
            one::<i64>(&db, "select uint64_to_i64('8000000000000000')")?,
            i64::MIN
        );
        assert_eq!(
            one::<i64>(&db, "select uint64_to_i64('ffffffffffffffff')")?,
            -1
        );
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(i64_to_uint64(-1))")?,
            "ffffffffffffffff"
        );
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(i64_to_uint64(9223372036854775807))"
            )?,
            "7fffffffffffffff"
        );
        Ok(())
    }

    #[test]
    fn division_by_zero_returns_null() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<String>(
                &db,
                "select uint64_to_hex(uint64_div('ffffffffffffffff', 2))"
            )?,
            "7fffffffffffffff"
        );
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(uint64_div(10, 4))")?,
            "0000000000000002"
        );
        assert_eq!(one::<i64>(&db, "select uint64_div(1, 0) is null")?, 1);
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(uint64_div(0, 5))")?,
            "0000000000000000"
        );
        Ok(())
    }

    #[test]
    fn argument_forms_are_interchangeable_and_validated() -> Result<()> {
        let db = db()?;
        // The same value as BLOB, INTEGER, REAL and hex TEXT.
        assert_eq!(
            one::<i64>(&db, "select uint64_cmp(x'0000000000000002', 2)")?,
            0
        );
        assert_eq!(one::<i64>(&db, "select uint64_cmp(2.9, '2')")?, 0);
        assert_eq!(
            one::<String>(&db, "select uint64_to_hex(x'ffffffffffffffff')")?,
            "ffffffffffffffff"
        );
        // A BLOB must be exactly 8 bytes, and a negative REAL has no
        // unsigned meaning.
        assert!(db
            .query_row("select uint64_to_hex(x'01')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("select uint64_to_hex(-1.5)", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }
}
