//! Roman numeral conversion and arithmetic.
//!
//! Values are limited to `1..=3999`, the range writable with the seven
//! standard symbols (`I V X L C D M`). Parsing accepts any sequence of
//! those symbols and applies the subtractive rule, while `is_roman` only
//! accepts the canonical spelling.
//!
//! `to_roman` reads its SQL argument as a REAL, but only finite, integral
//! values in range are converted; everything else yields NULL.

use crate::util::{flags, num, s};

/// Value/symbol pairs in descending order for canonical conversion.
const TABLE: &[(i64, &str)] = &[
    (1000, "M"),
    (900, "CM"),
    (500, "D"),
    (400, "CD"),
    (100, "C"),
    (90, "XC"),
    (50, "L"),
    (40, "XL"),
    (10, "X"),
    (9, "IX"),
    (5, "V"),
    (4, "IV"),
    (1, "I"),
];

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("to_roman", 1, flags(), |ctx| {
        Ok(real_to_roman_value(num(ctx, 0)?).and_then(to_roman))
    })?;
    db.create_scalar_function("from_roman", 1, flags(), |ctx| Ok(from_roman(&s(ctx, 0)?)))?;
    db.create_scalar_function("is_roman", 1, flags(), |ctx| {
        Ok(is_roman(&s(ctx, 0)?) as i64)
    })?;
    db.create_scalar_function("roman_add", 2, flags(), |ctx| {
        Ok(roman_add(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_sub", 2, flags(), |ctx| {
        Ok(roman_sub(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_compare", 2, flags(), |ctx| {
        Ok(roman_compare(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_max", 2, flags(), |ctx| {
        Ok(roman_max(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_min", 2, flags(), |ctx| {
        Ok(roman_min(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_mul", 2, flags(), |ctx| {
        Ok(roman_mul(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("roman_length", 1, flags(), |ctx| {
        Ok(roman_length(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Converts a SQLite REAL to an exact Roman-numeral value.
///
/// SQLite may pass an INTEGER here as well; `util::num` widens both numeric
/// storage classes to `f64`. Fractional, non-finite, and out-of-range values
/// are rejected instead of being truncated or saturated.
fn real_to_roman_value(n: f64) -> Option<i64> {
    if n.is_finite() && n.fract() == 0.0 && (1.0..=3999.0).contains(&n) {
        Some(n as i64)
    } else {
        None
    }
}

/// Converts `n` to a canonical Roman numeral, or `None` outside `1..=3999`.
pub fn to_roman(n: i64) -> Option<String> {
    if !(1..=3999).contains(&n) {
        return None;
    }
    let mut rest = n;
    // The longest canonical numeral is 3888 = MMMDCCCLXXXVIII (15 chars).
    let mut out = String::with_capacity(15);
    for &(value, symbol) in TABLE {
        while rest >= value {
            out.push_str(symbol);
            rest -= value;
        }
    }
    Some(out)
}

/// Numeric value of a single Roman symbol.
fn symbol_value(c: char) -> Option<i64> {
    match c {
        'I' => Some(1),
        'V' => Some(5),
        'X' => Some(10),
        'L' => Some(50),
        'C' => Some(100),
        'D' => Some(500),
        'M' => Some(1000),
        _ => None,
    }
}

/// Parses a Roman numeral with the subtractive rule.
///
/// Any sequence of the seven uppercase symbols is accepted (`IIII` parses as
/// 4, `IM` as 999, and `VX` as 5), but the total must land in `1..=3999`.
/// Returns `None` for empty input, unknown or lowercase characters, an
/// out-of-range total, or arithmetic overflow on an extremely long input.
pub fn from_roman(text: &str) -> Option<i64> {
    let mut chars = text.chars().peekable();
    let mut total = 0i64;
    let mut seen = false;
    while let Some(c) = chars.next() {
        seen = true;
        let value = symbol_value(c)?;
        let next = match chars.peek() {
            Some(&next) => symbol_value(next)?,
            None => 0,
        };
        total = if value < next {
            total.checked_sub(value)?
        } else {
            total.checked_add(value)?
        };
    }
    if seen && (1..=3999).contains(&total) {
        Some(total)
    } else {
        None
    }
}

/// True only for the canonical spelling of a numeral in `1..=3999`.
pub fn is_roman(text: &str) -> bool {
    from_roman(text)
        .and_then(to_roman)
        .map_or(false, |canonical| canonical == text)
}

/// Adds two Roman numerals, e.g. `IV + VI = X`.
pub fn roman_add(a: &str, b: &str) -> Option<String> {
    to_roman(from_roman(a)?.checked_add(from_roman(b)?)?)
}

/// Subtracts `b` from `a`, e.g. `X - IV = VI`.
///
/// Returns `None` when the result is zero or negative, when it exceeds
/// 3999, or when either operand is not a Roman numeral.
pub fn roman_sub(a: &str, b: &str) -> Option<String> {
    let diff = from_roman(a)?.checked_sub(from_roman(b)?)?;
    if diff <= 0 {
        return None;
    }
    to_roman(diff)
}

/// Compares two Roman numerals numerically and returns `-1`, `0`, or `1`.
///
/// Returns `None` if either operand cannot be parsed.
pub fn roman_compare(a: &str, b: &str) -> Option<i64> {
    let left = from_roman(a)?;
    let right = from_roman(b)?;
    Some(if left < right {
        -1
    } else if left > right {
        1
    } else {
        0
    })
}

/// Returns the canonical numeral for the larger of two values.
///
/// Returns `None` if either operand cannot be parsed.
pub fn roman_max(a: &str, b: &str) -> Option<String> {
    to_roman(from_roman(a)?.max(from_roman(b)?))
}

/// Returns the canonical numeral for the smaller of two values.
///
/// Returns `None` if either operand cannot be parsed.
pub fn roman_min(a: &str, b: &str) -> Option<String> {
    to_roman(from_roman(a)?.min(from_roman(b)?))
}

/// Multiplies two Roman numerals.
///
/// Returns `None` if either operand is invalid or the product is outside
/// `1..=3999`.
pub fn roman_mul(a: &str, b: &str) -> Option<String> {
    to_roman(from_roman(a)?.checked_mul(from_roman(b)?)?)
}

/// Returns the character count of a parseable Roman numeral.
///
/// Non-canonical spellings such as `IIII` are accepted because they parse;
/// empty or otherwise invalid input returns `None`.
pub fn roman_length(a: &str) -> Option<i64> {
    from_roman(a)?;
    i64::try_from(a.chars().count()).ok()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::{from_roman, real_to_roman_value, register, roman_add, to_roman};

    fn text_value(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int_value(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn to_roman_converts_and_rejects_out_of_range() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(text_value(&db, "SELECT to_roman(1)")?, Some("I".into()));
        assert_eq!(text_value(&db, "SELECT to_roman(4)")?, Some("IV".into()));
        assert_eq!(
            text_value(&db, "SELECT to_roman(944)")?,
            Some("CMXLIV".into())
        );
        assert_eq!(
            text_value(&db, "SELECT to_roman(1994)")?,
            Some("MCMXCIV".into())
        );
        assert_eq!(
            text_value(&db, "SELECT to_roman(3999)")?,
            Some("MMMCMXCIX".into())
        );
        assert_eq!(text_value(&db, "SELECT to_roman(0)")?, None);
        assert_eq!(text_value(&db, "SELECT to_roman(4000)")?, None);
        assert_eq!(text_value(&db, "SELECT to_roman(-7)")?, None);
        assert!(text_value(&db, "SELECT to_roman(NULL)").is_err());
        Ok(())
    }

    #[test]
    fn to_roman_reads_real_numbers_exactly() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(text_value(&db, "SELECT to_roman(4.0)")?, Some("IV".into()));
        assert_eq!(
            text_value(&db, "SELECT to_roman(3999.0)")?,
            Some("MMMCMXCIX".into())
        );
        assert_eq!(text_value(&db, "SELECT to_roman(4.5)")?, None);
        assert_eq!(text_value(&db, "SELECT to_roman(-0.0)")?, None);
        assert_eq!(text_value(&db, "SELECT to_roman(1e300)")?, None);
        assert_eq!(
            text_value(&db, "SELECT to_roman(9223372036854775807)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn from_roman_parses_subtractive_notation() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(int_value(&db, "SELECT from_roman('MCMXCIV')")?, Some(1994));
        assert_eq!(int_value(&db, "SELECT from_roman('IV')")?, Some(4));
        assert_eq!(int_value(&db, "SELECT from_roman('XLII')")?, Some(42));
        assert_eq!(
            int_value(&db, "SELECT from_roman('MMMCMXCIX')")?,
            Some(3999)
        );
        // Lenient parser: non-canonical but readable sequences still parse.
        assert_eq!(int_value(&db, "SELECT from_roman('IIII')")?, Some(4));
        assert_eq!(int_value(&db, "SELECT from_roman('IM')")?, Some(999));
        assert_eq!(int_value(&db, "SELECT from_roman('VX')")?, Some(5));
        assert_eq!(int_value(&db, "SELECT from_roman('')")?, None);
        assert_eq!(int_value(&db, "SELECT from_roman('ABC')")?, None);
        assert_eq!(int_value(&db, "SELECT from_roman('xiv')")?, None);
        assert_eq!(int_value(&db, "SELECT from_roman('MMMM')")?, None);
        Ok(())
    }

    #[test]
    fn is_roman_accepts_only_canonical_forms() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(int_value(&db, "SELECT is_roman('MCMXCIV')")?, Some(1));
        assert_eq!(int_value(&db, "SELECT is_roman('IX')")?, Some(1));
        assert_eq!(int_value(&db, "SELECT is_roman('IIII')")?, Some(0));
        assert_eq!(int_value(&db, "SELECT is_roman('IM')")?, Some(0));
        assert_eq!(int_value(&db, "SELECT is_roman('VX')")?, Some(0));
        assert_eq!(int_value(&db, "SELECT is_roman('')")?, Some(0));
        assert_eq!(int_value(&db, "SELECT is_roman('xiv')")?, Some(0));
        Ok(())
    }

    #[test]
    fn roman_arithmetic_handles_edges() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(
            text_value(&db, "SELECT roman_add('IV', 'VI')")?,
            Some("X".into())
        );
        assert_eq!(
            text_value(&db, "SELECT roman_add('M', 'CM')")?,
            Some("MCM".into())
        );
        assert_eq!(text_value(&db, "SELECT roman_add('MMM', 'M')")?, None);
        assert_eq!(text_value(&db, "SELECT roman_add('IV', 'nope')")?, None);
        assert_eq!(
            text_value(&db, "SELECT roman_sub('X', 'IV')")?,
            Some("VI".into())
        );
        assert_eq!(text_value(&db, "SELECT roman_sub('C', 'C')")?, None);
        assert_eq!(text_value(&db, "SELECT roman_sub('I', 'X')")?, None);
        Ok(())
    }

    #[test]
    fn roman_helpers_compare_select_multiply_and_measure() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        assert_eq!(
            int_value(&db, "SELECT roman_compare('IV', 'VI')")?,
            Some(-1)
        );
        assert_eq!(int_value(&db, "SELECT roman_compare('X', 'X')")?, Some(0));
        assert_eq!(int_value(&db, "SELECT roman_compare('M', 'D')")?, Some(1));
        assert_eq!(int_value(&db, "SELECT roman_compare('nope', 'I')")?, None);

        assert_eq!(
            text_value(&db, "SELECT roman_max('IV', 'IX')")?,
            Some("IX".into())
        );
        assert_eq!(
            text_value(&db, "SELECT roman_max('IIII', 'IV')")?,
            Some("IV".into())
        );
        assert_eq!(
            text_value(&db, "SELECT roman_min('M', 'D')")?,
            Some("D".into())
        );
        assert_eq!(text_value(&db, "SELECT roman_max('I', 'bad')")?, None);

        assert_eq!(
            text_value(&db, "SELECT roman_mul('IV', 'VI')")?,
            Some("XXIV".into())
        );
        assert_eq!(
            text_value(&db, "SELECT roman_mul('I', 'I')")?,
            Some("I".into())
        );
        assert_eq!(text_value(&db, "SELECT roman_mul('M', 'M')")?, None);

        assert_eq!(int_value(&db, "SELECT roman_length('MCMXCIV')")?, Some(7));
        assert_eq!(int_value(&db, "SELECT roman_length('IIII')")?, Some(4));
        assert_eq!(int_value(&db, "SELECT roman_length('')")?, None);
        assert_eq!(int_value(&db, "SELECT roman_length('ABC')")?, None);
        Ok(())
    }

    #[test]
    fn extreme_values_and_inputs_do_not_panic() {
        assert_eq!(to_roman(i64::MIN), None);
        assert_eq!(to_roman(i64::MAX), None);
        assert_eq!(real_to_roman_value(f64::NAN), None);
        assert_eq!(real_to_roman_value(f64::INFINITY), None);
        assert_eq!(real_to_roman_value(f64::NEG_INFINITY), None);
        assert_eq!(real_to_roman_value(4.0), Some(4));
        assert_eq!(from_roman(&"M".repeat(100_000)), None);
        assert_eq!(roman_add("MMMCMXCIX", "I"), None);
    }

    #[test]
    fn round_trip_holds_for_the_whole_range() -> rusqlite::Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        let bad = int_value(
            &db,
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3999) \
             SELECT count(*) FROM n \
             WHERE from_roman(to_roman(x)) IS NOT x OR is_roman(to_roman(x)) <> 1",
        )?;
        assert_eq!(bad, Some(0));
        let distinct = int_value(
            &db,
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3999) \
             SELECT count(DISTINCT to_roman(x)) FROM n",
        )?;
        assert_eq!(distinct, Some(3999));
        Ok(())
    }
}
