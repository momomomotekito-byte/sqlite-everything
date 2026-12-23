//! List helpers that treat a delimited string as an array.
//!
//! A list is a plain string such as 'a,b,c', split on a separator that
//! defaults to ','. Elements are used verbatim (no trimming or unquoting)
//! and an empty input string is an empty list. An empty separator yields
//! the whole string as a single element.
//!
//! Every function is registered twice: once with the default separator and
//! once with an explicit separator argument:
//!
//! | default form | explicit form |
//! |---|---|
//! | list_len(list) | list_len(list, sep) |
//! | list_get(list, index) | list_get(list, sep, index) |
//! | list_contains(list, value) | list_contains(list, sep, value) |
//! | list_index(list, value) | list_index(list, sep, value) |
//! | list_unique(list) | list_unique(list, sep) |
//! | list_sort(list) | list_sort(list, sep) |
//! | list_reverse(list) | list_reverse(list, sep) |
//! | list_slice(list, start, end) | list_slice(list, sep, start, end) |
//! | list_flatten(list) | list_flatten(list, sep, inner_sep) |
//! | list_sum(list) | list_sum(list, sep) |
//! | list_min(list) | list_min(list, sep) |
//! | list_max(list) | list_max(list, sep) |
//! | list_avg(list) | list_avg(list, sep) |
//! | list_intersect(a, b) | list_intersect(a, b, sep) |
//!
//! Indexes may be negative, counting from the end. list_get returns NULL for
//! an out-of-range index and list_index returns -1 when the value is absent.
//! list_slice is half-open like Python: `end` is exclusive, negative indexes
//! count from the end and both bounds are clamped to the list length.
//!
//! For list_flatten, `sep` separates the elements of each inner list (and of
//! the result) while `inner_sep` separates the inner lists in the input:
//! list_flatten('1,2;3,4', ',', ';') returns '1,2,3,4'. The one-argument
//! form uses sep ',' and inner_sep '|'.
//!
//! Arguments follow SQLite's dynamic typing: text arguments accept TEXT,
//! INTEGER, REAL and UTF-8 BLOBs, and index arguments accept INTEGER, REAL
//! (truncated toward zero, like CAST(x AS INTEGER)) and numeric TEXT. NULL is
//! reported as an error, matching the other modules.
//!
//! The numeric functions parse each element as a number after trimming
//! surrounding whitespace. A non-numeric element is an error. list_sum of an
//! empty list is 0; list_min, list_max and list_avg return NULL for an empty
//! list. list_sum, list_min and list_max keep an INTEGER result when every
//! element is an integer, while list_avg always returns REAL. list_intersect
//! keeps the elements of `a` that also occur in `b`, in `a` order and without
//! duplicates.

use crate::util::{err, flags};
use rusqlite::{functions::Context, types::Value};
use std::collections::HashSet;

/// Separator used when the caller does not pass one.
const DEFAULT_SEP: &str = ",";

/// Separator between inner lists for the one-argument list_flatten.
const DEFAULT_INNER_SEP: &str = "|";

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    // list_len / list_len(list, sep)
    db.create_scalar_function("list_len", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(count_list(&list, DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_len", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(count_list(&list, &sep))
    })?;

    // list_get / list_get(list, sep, index)
    db.create_scalar_function("list_get", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_get(&split_list(&list, DEFAULT_SEP), int_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("list_get", 3, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(list_get(&split_list(&list, &sep), int_arg(ctx, 2)?))
    })?;

    // list_contains / list_contains(list, sep, value)
    db.create_scalar_function("list_contains", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let value = text_arg(ctx, 1)?;
        let found = split_list(&list, DEFAULT_SEP)
            .iter()
            .any(|item| *item == value.as_str());
        Ok(if found { 1 } else { 0 })
    })?;
    db.create_scalar_function("list_contains", 3, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        let value = text_arg(ctx, 2)?;
        let found = split_list(&list, &sep)
            .iter()
            .any(|item| *item == value.as_str());
        Ok(if found { 1 } else { 0 })
    })?;

    // list_index / list_index(list, sep, value)
    db.create_scalar_function("list_index", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let value = text_arg(ctx, 1)?;
        Ok(list_index(&split_list(&list, DEFAULT_SEP), &value))
    })?;
    db.create_scalar_function("list_index", 3, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        let value = text_arg(ctx, 2)?;
        Ok(list_index(&split_list(&list, &sep), &value))
    })?;

    // list_unique / list_unique(list, sep)
    db.create_scalar_function("list_unique", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_unique(&split_list(&list, DEFAULT_SEP), DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_unique", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(list_unique(&split_list(&list, &sep), &sep))
    })?;

    // list_sort / list_sort(list, sep)
    db.create_scalar_function("list_sort", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_sort(&split_list(&list, DEFAULT_SEP), DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_sort", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(list_sort(&split_list(&list, &sep), &sep))
    })?;

    // list_reverse / list_reverse(list, sep)
    db.create_scalar_function("list_reverse", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_reverse(&split_list(&list, DEFAULT_SEP), DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_reverse", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(list_reverse(&split_list(&list, &sep), &sep))
    })?;

    // list_slice / list_slice(list, sep, start, end)
    db.create_scalar_function("list_slice", 3, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_slice(
            &split_list(&list, DEFAULT_SEP),
            int_arg(ctx, 1)?,
            int_arg(ctx, 2)?,
            DEFAULT_SEP,
        ))
    })?;
    db.create_scalar_function("list_slice", 4, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        Ok(list_slice(
            &split_list(&list, &sep),
            int_arg(ctx, 2)?,
            int_arg(ctx, 3)?,
            &sep,
        ))
    })?;

    // list_flatten / list_flatten(list, sep, inner_sep)
    db.create_scalar_function("list_flatten", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        Ok(list_flatten(&list, DEFAULT_SEP, DEFAULT_INNER_SEP))
    })?;
    db.create_scalar_function("list_flatten", 3, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        let inner_sep = text_arg(ctx, 2)?;
        Ok(list_flatten(&list, &sep, &inner_sep))
    })?;

    // list_sum / list_sum(list, sep)
    db.create_scalar_function("list_sum", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        list_sum(&split_list(&list, DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_sum", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        list_sum(&split_list(&list, &sep))
    })?;

    // list_min / list_min(list, sep)
    db.create_scalar_function("list_min", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        list_extreme(&split_list(&list, DEFAULT_SEP), false)
    })?;
    db.create_scalar_function("list_min", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        list_extreme(&split_list(&list, &sep), false)
    })?;

    // list_max / list_max(list, sep)
    db.create_scalar_function("list_max", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        list_extreme(&split_list(&list, DEFAULT_SEP), true)
    })?;
    db.create_scalar_function("list_max", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        list_extreme(&split_list(&list, &sep), true)
    })?;

    // list_avg / list_avg(list, sep)
    db.create_scalar_function("list_avg", 1, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        list_avg(&split_list(&list, DEFAULT_SEP))
    })?;
    db.create_scalar_function("list_avg", 2, flags(), |ctx| {
        let list = text_arg(ctx, 0)?;
        let sep = text_arg(ctx, 1)?;
        list_avg(&split_list(&list, &sep))
    })?;

    // list_intersect(a, b) / list_intersect(a, b, sep)
    db.create_scalar_function("list_intersect", 2, flags(), |ctx| {
        let a = text_arg(ctx, 0)?;
        let b = text_arg(ctx, 1)?;
        Ok(list_intersect(
            &split_list(&a, DEFAULT_SEP),
            &split_list(&b, DEFAULT_SEP),
            DEFAULT_SEP,
        ))
    })?;
    db.create_scalar_function("list_intersect", 3, flags(), |ctx| {
        let a = text_arg(ctx, 0)?;
        let b = text_arg(ctx, 1)?;
        let sep = text_arg(ctx, 2)?;
        Ok(list_intersect(
            &split_list(&a, &sep),
            &split_list(&b, &sep),
            &sep,
        ))
    })?;

    Ok(())
}

/// Split `list` on `sep`.
///
/// An empty `list` yields an empty vector. An empty `sep` yields the whole
/// string as one element, because `str::split("")` would otherwise produce
/// leading and trailing empty elements.
fn split_list<'a>(list: &'a str, sep: &str) -> Vec<&'a str> {
    if list.is_empty() {
        return Vec::new();
    }
    if sep.is_empty() {
        return vec![list];
    }
    list.split(sep).collect()
}

/// Number of elements, without materializing them (list_len is often called
/// on huge lists just to get the size).
fn count_list(list: &str, sep: &str) -> i64 {
    if list.is_empty() {
        0
    } else if sep.is_empty() {
        1
    } else {
        list.split(sep).count() as i64
    }
}

/// TEXT-ish argument: accepts TEXT, INTEGER, REAL or a UTF-8 BLOB and
/// converts it to text, mirroring SQLite's dynamic typing. NULL is an error,
/// the same contract as `util::s` used by the other modules.
fn text_arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<String> {
    match ctx.get::<Option<Value>>(i)? {
        None => Err(err("expected a text argument")),
        Some(Value::Text(text)) => Ok(text),
        Some(Value::Integer(n)) => Ok(n.to_string()),
        Some(Value::Real(r)) => Ok(real_to_text(r)),
        Some(Value::Blob(bytes)) => {
            String::from_utf8(bytes).map_err(|_| err("blob argument is not valid UTF-8"))
        }
        Some(Value::Null) => Err(err("expected a text argument")),
    }
}

/// Render a REAL the way SQLite casts it to TEXT: '1.0' instead of '1'.
fn real_to_text(r: f64) -> String {
    if r.is_finite() && r.fract() == 0.0 && r.abs() < 1e16 {
        format!("{r:.1}")
    } else {
        r.to_string()
    }
}

/// INTEGER-ish argument: accepts INTEGER, REAL (truncated toward zero, like
/// CAST(x AS INTEGER)) and numeric TEXT. NULL is an error.
fn int_arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<i64> {
    match ctx.get::<Option<Value>>(i)? {
        None => Err(err("expected an integer argument")),
        Some(Value::Integer(n)) => Ok(n),
        Some(Value::Real(r)) if r.is_finite() => Ok(r as i64),
        Some(Value::Text(text)) => {
            parse_index(&text).ok_or_else(|| err("expected an integer argument"))
        }
        _ => Err(err("expected an integer argument")),
    }
}

/// Parse an index from text: an integer, or a finite float truncated toward
/// zero (SQLite's CAST(... AS INTEGER) semantics).
fn parse_index(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(index) = text.parse::<i64>() {
        return Some(index);
    }
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(|value| value as i64)
}

/// A list element parsed as a number, keeping INTEGER vs REAL.
#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Real(f64),
}

impl Number {
    fn as_f64(self) -> f64 {
        match self {
            Number::Int(n) => n as f64,
            Number::Real(r) => r,
        }
    }

    fn into_value(self) -> Value {
        match self {
            Number::Int(n) => Value::Integer(n),
            Number::Real(r) => Value::Real(r),
        }
    }
}

/// Parse one element as a number (surrounding whitespace ignored). NaN is
/// rejected so that min/max stay total and deterministic.
fn parse_number(raw: &str) -> Option<Number> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(n) = text.parse::<i64>() {
        return Some(Number::Int(n));
    }
    match text.parse::<f64>() {
        Ok(r) if !r.is_nan() => Some(Number::Real(r)),
        _ => None,
    }
}

fn not_a_number(item: &str) -> rusqlite::Error {
    err(&format!("not a number: {item:?}"))
}

/// Sum of the elements. An empty list sums to INTEGER 0. The result is
/// INTEGER when every element is an integer and the total fits in i64,
/// otherwise REAL. i128 accumulation means intermediate totals never
/// overflow; only the final narrowing can.
fn list_sum(items: &[&str]) -> rusqlite::Result<Value> {
    let mut int_sum: i128 = 0;
    let mut real_sum = 0.0f64;
    let mut all_int = true;
    for item in items {
        match parse_number(item) {
            Some(Number::Int(n)) if all_int => int_sum += i128::from(n),
            Some(Number::Int(n)) => real_sum += n as f64,
            Some(Number::Real(r)) => {
                if all_int {
                    real_sum = int_sum as f64;
                    all_int = false;
                }
                real_sum += r;
            }
            None => return Err(not_a_number(item)),
        }
    }
    if all_int {
        match i64::try_from(int_sum) {
            Ok(n) => Ok(Value::Integer(n)),
            Err(_) => Ok(Value::Real(int_sum as f64)),
        }
    } else if real_sum.is_nan() {
        // e.g. 'inf,-inf': SQLite would turn the NaN into NULL silently.
        Err(err("sum is not a number"))
    } else {
        Ok(Value::Real(real_sum))
    }
}

/// Smallest (or largest) element, comparing numerically. Ties prefer the
/// INTEGER representation so list_min('1,1.0') stays 1.
fn list_extreme(items: &[&str], want_max: bool) -> rusqlite::Result<Option<Value>> {
    let mut best: Option<Number> = None;
    for item in items {
        let candidate = parse_number(item).ok_or_else(|| not_a_number(item))?;
        best = Some(match best {
            None => candidate,
            Some(current) => {
                let ordering = candidate.as_f64().partial_cmp(&current.as_f64());
                let replace = match (ordering, want_max) {
                    (Some(std::cmp::Ordering::Greater), true) => true,
                    (Some(std::cmp::Ordering::Less), false) => true,
                    (Some(std::cmp::Ordering::Equal), _) => {
                        matches!((current, candidate), (Number::Real(_), Number::Int(_)))
                    }
                    _ => false,
                };
                if replace {
                    candidate
                } else {
                    current
                }
            }
        });
    }
    Ok(best.map(Number::into_value))
}

/// Arithmetic mean, NULL for an empty list (0/0 would be NaN).
fn list_avg(items: &[&str]) -> rusqlite::Result<Option<f64>> {
    if items.is_empty() {
        return Ok(None);
    }
    let mut sum = 0.0f64;
    for item in items {
        sum += parse_number(item)
            .ok_or_else(|| not_a_number(item))?
            .as_f64();
    }
    if sum.is_nan() {
        return Err(err("average is not a number"));
    }
    Ok(Some(sum / items.len() as f64))
}

/// Elements of `a` that also occur in `b`, in `a` order, without duplicates.
fn list_intersect(a: &[&str], b: &[&str], sep: &str) -> String {
    let in_b: HashSet<&str> = b.iter().copied().collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for item in a {
        if in_b.contains(*item) && seen.insert(*item) {
            out.push(*item);
        }
    }
    out.join(sep)
}

/// Element at `index`, counting from the end when negative; out of range
/// yields NULL.
fn list_get(items: &[&str], index: i64) -> Option<String> {
    let len = items.len() as i64;
    let index = if index < 0 {
        len.saturating_add(index)
    } else {
        index
    };
    if index < 0 || index >= len {
        return None;
    }
    items.get(index as usize).map(|item| item.to_string())
}

/// Position of the first occurrence of `value`, or -1 when absent.
fn list_index(items: &[&str], value: &str) -> i64 {
    match items.iter().position(|item| *item == value) {
        Some(index) => index as i64,
        None => -1,
    }
}

/// Remove duplicates while keeping the first occurrence order.
fn list_unique(items: &[&str], sep: &str) -> String {
    let mut seen = HashSet::new();
    let mut out: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(*item) {
            out.push(item);
        }
    }
    out.join(sep)
}

/// Sort elements in ascending string order.
fn list_sort(items: &[&str], sep: &str) -> String {
    let mut out = items.to_vec();
    out.sort_unstable();
    out.join(sep)
}

/// Reverse the element order.
fn list_reverse(items: &[&str], sep: &str) -> String {
    let mut out = items.to_vec();
    out.reverse();
    out.join(sep)
}

/// Half-open range `start..end`, with Python-style negative indexes and
/// clamping to the list bounds.
fn list_slice(items: &[&str], start: i64, end: i64, sep: &str) -> String {
    let len = items.len() as i64;
    let resolve = |index: i64| -> i64 {
        let index = if index < 0 {
            len.saturating_add(index)
        } else {
            index
        };
        index.clamp(0, len)
    };
    let start = resolve(start);
    let end = resolve(end);
    if start >= end {
        return String::new();
    }
    match items.get(start as usize..end as usize) {
        Some(range) => range.join(sep),
        // Unreachable: both bounds are clamped to 0..=len above.
        None => String::new(),
    }
}

/// Concatenate nested lists: `inner_sep` splits the input into inner lists,
/// `sep` splits each inner list and joins the flattened result.
fn list_flatten(list_of_lists: &str, sep: &str, inner_sep: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for inner in split_list(list_of_lists, inner_sep) {
        out.extend(split_list(inner, sep));
    }
    out.join(sep)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    /// In-memory database with the array_extra functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single-value SELECT statement.
    fn scalar<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> rusqlite::Result<T> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn len_and_get() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar::<i64>(&db, "SELECT list_len('a,b,c')")?, 3);
        assert_eq!(scalar::<i64>(&db, "SELECT list_len('', ',')")?, 0);
        assert_eq!(scalar::<i64>(&db, "SELECT list_len('a::b::c', '::')")?, 3);
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a,b,c', 0)")?,
            Some("a".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a,b,c', -1)")?,
            Some("c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a,b,c', 9)")?,
            None
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a|b|c', '|', 1)")?,
            Some("b".to_string())
        );
        Ok(())
    }

    #[test]
    fn contains_and_index() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar::<i64>(&db, "SELECT list_contains('a,b,c', ',', 'b')")?,
            1
        );
        assert_eq!(scalar::<i64>(&db, "SELECT list_contains('a,b,c', 'z')")?, 0);
        assert_eq!(scalar::<i64>(&db, "SELECT list_index('a,b,c', 'a')")?, 0);
        assert_eq!(
            scalar::<i64>(&db, "SELECT list_index('a,b,a', ',', 'a')")?,
            0
        );
        assert_eq!(scalar::<i64>(&db, "SELECT list_index('a,b,c', 'z')")?, -1);
        Ok(())
    }

    #[test]
    fn unique_sort_reverse() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_unique('b,a,b,c,a')")?,
            Some("b,a,c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_sort('b,c,a')")?,
            Some("a,b,c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_reverse('a,b,c')")?,
            Some("c,b,a".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_sort('b a', ' ')")?,
            Some("a b".to_string())
        );
        Ok(())
    }

    #[test]
    fn slice_is_half_open_with_negative_indexes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c,d', 1, 3)")?,
            Some("b,c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c,d', -2, 4)")?,
            Some("c,d".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c,d', 3, 1)")?,
            Some(String::new())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c,d', ',', 0, 2)")?,
            Some("a,b".to_string())
        );
        Ok(())
    }

    #[test]
    fn flatten_joins_nested_lists() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_flatten('1,2|3,4')")?,
            Some("1,2,3,4".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_flatten('1,2;3,4', ',', ';')")?,
            Some("1,2,3,4".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_flatten('')")?,
            Some(String::new())
        );
        Ok(())
    }

    #[test]
    fn numeric_aggregates() -> rusqlite::Result<()> {
        let db = setup()?;
        // INTEGER is preserved while every element is an integer.
        assert_eq!(scalar::<i64>(&db, "SELECT list_sum('1,2,3')")?, 6);
        assert_eq!(scalar::<i64>(&db, "SELECT list_sum('1;2;3', ';')")?, 6);
        assert_eq!(scalar::<i64>(&db, "SELECT list_sum('')")?, 0);
        // A REAL element promotes the result.
        assert_eq!(scalar::<f64>(&db, "SELECT list_sum('1,2.5')")?, 3.5);
        // Overflow of i64 falls back to REAL instead of wrapping/panicking.
        assert_eq!(
            scalar::<f64>(&db, "SELECT list_sum('9223372036854775807,1')")?,
            9_223_372_036_854_775_808.0
        );
        assert!(scalar::<i64>(&db, "SELECT list_sum('1,x')").is_err());

        assert_eq!(
            scalar::<Option<i64>>(&db, "SELECT list_min('3,1,2')")?,
            Some(1)
        );
        assert_eq!(
            scalar::<Option<f64>>(&db, "SELECT list_max('3,1,2.5')")?,
            Some(3.0)
        );
        assert_eq!(scalar::<Option<i64>>(&db, "SELECT list_min('')")?, None);
        assert_eq!(
            scalar::<Option<f64>>(&db, "SELECT list_avg('1,2,3,4')")?,
            Some(2.5)
        );
        assert_eq!(scalar::<Option<f64>>(&db, "SELECT list_avg('')")?, None);
        Ok(())
    }

    #[test]
    fn arguments_follow_dynamic_typing() -> rusqlite::Result<()> {
        let db = setup()?;
        // Non-text arguments are converted instead of rejected.
        assert_eq!(scalar::<i64>(&db, "SELECT list_len(12345)")?, 1);
        assert_eq!(scalar::<i64>(&db, "SELECT list_len(1.5)")?, 1);
        assert_eq!(scalar::<i64>(&db, "SELECT list_len(x'612c62')")?, 2);
        // Indexes accept numeric text and REAL (truncated toward zero).
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a,b,c', '1')")?,
            Some("b".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_get('a,b,c', -1.9)")?,
            Some("c".to_string())
        );
        assert_eq!(scalar::<i64>(&db, "SELECT list_contains('a,1', 1)")?, 1);
        // NULL is still a clean error, never a panic.
        assert!(scalar::<Option<i64>>(&db, "SELECT list_len(NULL)").is_err());
        assert!(scalar::<Option<String>>(&db, "SELECT list_get('a,b', NULL)").is_err());
        Ok(())
    }

    #[test]
    fn intersect_and_edge_cases() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_intersect('a,b,c,b', 'c,b')")?,
            Some("b,c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_intersect('a;b;c', 'b;c', ';')")?,
            Some("b;c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_intersect('', 'a')")?,
            Some(String::new())
        );
        // Empty separator: the whole string is one element.
        assert_eq!(scalar::<i64>(&db, "SELECT list_len('a,b', '')")?, 1);
        assert_eq!(scalar::<i64>(&db, "SELECT list_len('', '')")?, 0);
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_reverse('', '')")?,
            Some(String::new())
        );
        // Bounds are clamped, never indexed out of range.
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c', -99, 99)")?,
            Some("a,b,c".to_string())
        );
        assert_eq!(
            scalar::<Option<String>>(&db, "SELECT list_slice('a,b,c', 5, 9)")?,
            Some(String::new())
        );
        Ok(())
    }
}
