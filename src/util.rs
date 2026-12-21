use rusqlite::{
    functions::{Context, FunctionFlags},
    Result,
};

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
