//! `define` / `undefine` / `eval`: user-defined functions written in SQL.
//!
//! ```sql
//! select define('sumn', ':n * (:n + 1) / 2');
//! select sumn(5);            -- 15
//! select eval('select 10 + 32');   -- 42
//! select undefine('sumn');
//! ```
//!
//! A definition is a single SQL expression (optionally followed by `from` /
//! `where`); its parameters (`?`, `?1`, `:name`, ...) are bound from the call
//! arguments in order of first appearance, like sqlean's define extension.
//!
//! Unlike sqlean's, definitions live in memory for the connection instead of
//! a `sqlean_define` table, so they are not reloaded on reconnect.
//! `define_free()` exists for compatibility and does nothing.
//!
//! `eval(sql[, separator])` runs SQL (several statements allowed) and joins
//! every result value with the separator (default one space).

use std::sync::Mutex;

use crate::util::err;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Result};

/// Flags for the side-effecting functions: not deterministic, and not
/// usable from schema objects (like sqlean's define/eval).
const SIDE_EFFECT: FunctionFlags =
    FunctionFlags::SQLITE_UTF8.union(FunctionFlags::SQLITE_DIRECTONLY);

/// Upper bound on the number of macros per connection.
const MAX_MACROS: usize = 256;
/// Upper bound on one macro body.
const MAX_BODY: usize = 64 << 10;

/// `(connection handle, lowercase name)` -> body, shared by all connections.
static MACROS: Mutex<Vec<(usize, String, String)>> = Mutex::new(Vec::new());

fn lock() -> std::sync::MutexGuard<'static, Vec<(usize, String, String)>> {
    MACROS.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn body_of(db: usize, name: &str) -> Option<String> {
    lock()
        .iter()
        .find(|(handle, n, _)| *handle == db && n == name)
        .map(|(_, _, body)| body.clone())
}

fn value_ref_to_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(r) => Value::Real(r),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

/// Splits SQL text on `;`, ignoring separators inside quotes and comments.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                current.push(c);
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    current.push(c);
                }
                '-' if chars.peek() == Some(&'-') => {
                    // Line comment: keep it, it ends at the newline.
                    current.push(c);
                }
                ';' => {
                    if !current.trim().is_empty() {
                        out.push(current.trim().to_owned());
                    }
                    current = String::new();
                }
                _ => current.push(c),
            },
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_owned());
    }
    out
}

/// Runs one statement and returns its values as text, row by row.
fn run_statement(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    if stmt.column_count() == 0 {
        stmt.raw_execute()?;
        return Ok(Vec::new());
    }
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        for i in 0..row.as_ref().column_count() {
            let value: Value = row.get(i)?;
            out.push(match value {
                Value::Null => "NULL".to_owned(),
                Value::Integer(n) => n.to_string(),
                Value::Real(r) => r.to_string(),
                Value::Text(t) => t,
                Value::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
            });
        }
    }
    Ok(out)
}

/// Compiles the body once per call and binds the arguments in order.
fn call_body(ctx: &mut Context<'_>, body: &str) -> Result<Value> {
    let conn = unsafe { ctx.get_connection() }?;
    let body = body.trim();
    let sql = if body.len() >= 6
        && (body[..6].eq_ignore_ascii_case("select") || body[..6].eq_ignore_ascii_case("pragma"))
    {
        body.to_owned()
    } else {
        format!("select {body}")
    };
    let mut stmt = conn.prepare(&sql)?;
    let argc = ctx.len();
    let params = stmt.parameter_count();
    let values: Vec<Value> = (0..argc)
        .map(|i| value_ref_to_value(ctx.get_raw(i)))
        .collect();
    if params > argc {
        return Err(err("wrong number of arguments to function"));
    }
    let mut query = stmt.query(rusqlite::params_from_iter(values.into_iter().take(params)))?;
    match query.next()? {
        Some(row) => row.get(0),
        None => Ok(Value::Null),
    }
}

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("define", 2, SIDE_EFFECT, |ctx| {
        let name = ctx.get::<String>(0)?.to_lowercase();
        let body = ctx.get::<String>(1)?;
        if body.len() > MAX_BODY {
            return Err(err("function body is too large"));
        }
        if split_statements(&body).len() > 1 {
            return Err(err("function body must be a single statement"));
        }
        let conn = unsafe { ctx.get_connection() }?;
        let db_handle = unsafe { conn.handle() } as usize;
        {
            let mut macros = lock();
            let per_db = macros
                .iter()
                .filter(|(handle, _, _)| *handle == db_handle)
                .count();
            match macros
                .iter_mut()
                .find(|(handle, n, _)| *handle == db_handle && *n == name)
            {
                Some(entry) => entry.2 = body,
                None if per_db >= MAX_MACROS => return Err(err("too many defined functions")),
                None => macros.push((db_handle, name.clone(), body)),
            }
        }
        let key = name.clone();
        conn.create_scalar_function(name.as_str(), -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
            let db = unsafe { ctx.get_connection() }?;
            let handle = unsafe { db.handle() } as usize;
            match body_of(handle, &key) {
                Some(body) => call_body(ctx, &body),
                None => Err(err("no such function")),
            }
        })?;
        Ok(None::<String>)
    })?;
    db.create_scalar_function("undefine", 1, SIDE_EFFECT, |ctx| {
        let name = ctx.get::<String>(0)?.to_lowercase();
        let conn = unsafe { ctx.get_connection() }?;
        let db_handle = unsafe { conn.handle() } as usize;
        lock().retain(|(handle, n, _)| !(*handle == db_handle && *n == name));
        // SQLite refuses to unregister a function while a statement is
        // running, so this call fails with SQLITE_BUSY; the map removal above
        // already makes later calls fail with "no such function", which is
        // the documented behaviour.
        let _ = conn.remove_function(name.as_str(), -1);
        Ok(None::<String>)
    })?;
    db.create_scalar_function("define_free", 0, SIDE_EFFECT, |_ctx| Ok(None::<String>))?;
    db.create_scalar_function("eval", 1, SIDE_EFFECT, |ctx| eval_sql(ctx, 0, None))?;
    db.create_scalar_function("eval", 2, SIDE_EFFECT, |ctx| {
        let separator = ctx.get::<String>(1)?;
        eval_sql(ctx, 0, Some(&separator))
    })?;
    Ok(())
}

fn eval_sql(ctx: &Context<'_>, sql_index: usize, separator: Option<&str>) -> Result<Value> {
    let sql = ctx.get::<String>(sql_index)?;
    let conn = unsafe { ctx.get_connection() }?;
    let mut values = Vec::new();
    for statement in split_statements(&sql) {
        values.extend(run_statement(&conn, &statement)?);
    }
    if values.is_empty() {
        return Ok(Value::Null);
    }
    Ok(Value::Text(values.join(separator.unwrap_or(" "))))
}
