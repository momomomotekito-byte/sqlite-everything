use rusqlite::{
    functions::{Context, FunctionFlags},
    types::{Value, ValueRef},
    Result,
};

/// An integer from any SQLite value by numeric affinity.
///
/// Virtual tables receive values as the application bound them: Node's
/// `better-sqlite3` binds every JavaScript number as REAL, so a `vec_id` of 4
/// arrives as `4.0`. Text is parsed when it looks numeric, like SQLite's own
/// INTEGER affinity.
pub fn int_like(value: Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(i),
        Value::Real(r) if r.is_finite() && r.fract() == 0.0 => Some(r as i64),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

/// [`int_like`] for a borrowed value (xUpdate's delete argument).
pub fn int_like_ref(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(r) if r.is_finite() && r.fract() == 0.0 => Some(r as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse().ok(),
        _ => None,
    }
}

/// Common flags for all deterministic scalar functions.
pub fn flags() -> FunctionFlags {
    FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC
}

pub fn err(msg: &str) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(Box::new(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        msg.to_string(),
    )))
}

/// TEXT argument, required.
pub fn s(ctx: &Context<'_>, i: usize) -> Result<String> {
    ctx.get::<Option<String>>(i)?
        .ok_or_else(|| err("expected a text argument"))
}

/// TEXT argument, nullable.
#[allow(dead_code)]
pub fn opt_s(ctx: &Context<'_>, i: usize) -> Result<Option<String>> {
    ctx.get(i)
}

/// INTEGER argument, required.
pub fn int(ctx: &Context<'_>, i: usize) -> Result<i64> {
    ctx.get::<Option<i64>>(i)?
        .ok_or_else(|| err("expected an integer argument"))
}

/// REAL (or INTEGER) argument, required.
pub fn num(ctx: &Context<'_>, i: usize) -> Result<f64> {
    ctx.get::<Option<f64>>(i)?
        .ok_or_else(|| err("expected a numeric argument"))
}
