//! Discover the functions this extension registers.
//!
//! ```sql
//! select * from sqlite_functions;          -- every function, one row per name
//! select * from sqlite_functions('sx_%');  -- name LIKE 'sx_%'
//! select sx_find('json%');                 -- 'json_get|json_has|...'
//! select sx_count_functions();            -- how many functions
//! ```
//!
//! The rows come from `pragma_function_list` compared against a baseline: a
//! fresh connection opened at first use already knows SQLite's built-ins and
//! auto-extensions (FTS, R-tree, ...), and anything beyond that set was added
//! by this extension. Comparing by name keeps the result correct no matter
//! which module registered first, including functions that override a built-in.

use rusqlite::functions::FunctionFlags;
use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection,
    VTabCursor,
};
use rusqlite::{ffi, Connection, Result};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::ffi::{c_int, CStr};
use std::sync::OnceLock;

const MODULE_NAME: &CStr = c"sqlite_functions";

/// One registered function, deduplicated by name.
#[derive(Clone, Debug)]
struct FuncRow {
    name: String,
    narg: i64,
    kind: String,
}

/// Every function name visible on `conn`.
fn all_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_function_list")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut names = HashSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

/// Names of the functions SQLite itself reports as built-ins.
fn builtin_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_function_list WHERE builtin = 1")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut names = HashSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

/// The baseline a loaded connection is compared against: the function names a
/// stock connection already has when this extension is loaded.
///
/// A fresh in-memory connection is opened once and its function list cached.
/// That captures core built-ins as well as SQLite's own auto-extensions (FTS,
/// R-tree, ...), which `builtin = 1` alone does not mark. If the fresh
/// connection cannot be read, fall back to this connection's built-in names.
fn baseline_names(conn: &Connection) -> Cow<'static, HashSet<String>> {
    static BASELINE: OnceLock<Option<HashSet<String>>> = OnceLock::new();
    let cached = BASELINE.get_or_init(|| all_names(&Connection::open_in_memory().ok()?).ok());
    match cached {
        Some(names) => Cow::Borrowed(names),
        None => Cow::Owned(builtin_names(conn).unwrap_or_default()),
    }
}

/// All functions registered on top of the baseline, one row per name (lowest
/// arity wins).
fn registered_functions(conn: &Connection) -> Result<Vec<FuncRow>> {
    let baseline = baseline_names(conn);
    let mut stmt =
        conn.prepare("SELECT name, narg, type FROM pragma_function_list ORDER BY name, narg")?;
    let mut rows = stmt.query([])?;
    let mut out: Vec<FuncRow> = Vec::new();
    while let Some(row) = rows.next()? {
        let next = FuncRow {
            name: row.get(0)?,
            narg: row.get(1)?,
            kind: row.get(2)?,
        };
        if baseline.contains(&next.name) {
            continue;
        }
        // Overloads share a name; keep the first (lowest narg) so that a plain
        // `count(*)` equals the number of distinct function names.
        if out.last().is_some_and(|last| last.name == next.name) {
            continue;
        }
        out.push(next);
    }
    Ok(out)
}

/// Registered function names matching a LIKE pattern, sorted.
///
/// Uses a name-only query so `sx_find` does not allocate `narg` and `type`
/// strings for every built-in row it discards.
fn find_names(conn: &Connection, pattern: &str) -> Result<Vec<String>> {
    let pattern = if pattern.is_empty() { "%" } else { pattern };
    let baseline = baseline_names(conn);
    let mut stmt = conn.prepare("SELECT name FROM pragma_function_list ORDER BY name")?;
    let mut rows = stmt.query([])?;
    let mut names: Vec<String> = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        if baseline.contains(&name) {
            continue;
        }
        if names.last().is_some_and(|last| *last == name) {
            continue;
        }
        if like_match(pattern, &name) {
            names.push(name);
        }
    }
    // `ORDER BY name` already gives a sorted, deduplicated result.
    Ok(names)
}

/// Pre-parsed LIKE pattern over ASCII bytes, reused across the 1,220 names in
/// `sx_find`. Non-ASCII names fall back to the general char-based `like_match`.
struct AsciiLike {
    tokens: Vec<u8>, // 0 = literal byte, 1 = '_', 2 = '%'
}

impl AsciiLike {
    fn new(pattern: &str) -> Option<Self> {
        if !pattern.is_ascii() {
            return None;
        }
        let tokens = pattern
            .as_bytes()
            .iter()
            .map(|&b| match b {
                b'_' => 1,
                b'%' => 2,
                _ => b.to_ascii_lowercase(),
            })
            .collect();
        Some(Self { tokens })
    }

    fn is_match(&self, text: &str) -> bool {
        let t = text.as_bytes();
        let p = &self.tokens;
        let (mut pi, mut ti) = (0usize, 0usize);
        let mut star: Option<usize> = None;
        let mut mark = 0usize;
        while ti < t.len() {
            if pi < p.len() && (p[pi] == 1 || p[pi] == t[ti].to_ascii_lowercase()) {
                pi += 1;
                ti += 1;
            } else if pi < p.len() && p[pi] == 2 {
                star = Some(pi);
                pi += 1;
                mark = ti;
            } else if let Some(s) = star {
                pi = s + 1;
                mark += 1;
                ti = mark;
            } else {
                return false;
            }
        }
        while pi < p.len() && p[pi] == 2 {
            pi += 1;
        }
        pi == p.len()
    }
}

/// `name -> "name: kind(narg)"` for every function registered by this
/// extension. Built once on first `sx_help(name)` call so lookups are O(1)
/// instead of preparing a `pragma_function_list` query on every call.
static HELP_SIGNATURES: OnceLock<HashMap<String, String>> = OnceLock::new();

fn help_signatures(conn: &Connection) -> Result<&'static HashMap<String, String>> {
    if let Some(m) = HELP_SIGNATURES.get() {
        return Ok(m);
    }
    let mut map = HashMap::with_capacity(1280);
    for row in registered_functions(conn)? {
        map.insert(
            row.name.clone(),
            format!("{}: {}({})", row.name, row.kind, row.narg),
        );
    }
    let _ = HELP_SIGNATURES.set(map);
    Ok(HELP_SIGNATURES.get().unwrap())
}

/// Cached list of function names registered by this extension, sorted and
/// deduplicated.
///
/// The set of functions a loaded DLL registers is fixed at load time; scanning
/// `pragma_function_list` on every `sx_find` call costs ~1.7 ms for 1,220
/// functions. Building the list once on first use reduces `sx_find` to a
/// single linear pass over the cached names (microseconds).
static EXT_NAMES: OnceLock<Vec<String>> = OnceLock::new();

fn extension_names(conn: &Connection) -> Result<&'static [String]> {
    if let Some(names) = EXT_NAMES.get() {
        return Ok(names);
    }
    let names = find_names(conn, "%")?;
    let _ = EXT_NAMES.set(names);
    Ok(EXT_NAMES.get().map(Vec::as_slice).unwrap_or(&[]))
}

/// Number of distinct registered function names.
fn count_names(conn: &Connection) -> Result<i64> {
    Ok(extension_names(conn)?.len() as i64)
}

pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<CatalogTab> = Module::eponymous_only_module();
    db.create_module(MODULE_NAME, &MODULE, None::<()>)?;

    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("sx_find", 1, flags.clone(), |ctx| {
        let pattern: String = ctx.get(0)?;
        let pat = if pattern.is_empty() { "%" } else { &pattern };
        // SAFETY: the context belongs to a live SQLite call, so its database
        // handle is valid; `ConnectionRef` only borrows it for this call.
        let conn = unsafe { ctx.get_connection()? };
        let names = extension_names(&conn)?;
        let compiled = AsciiLike::new(pat);
        let mut out: Vec<&str> = Vec::new();
        for name in names {
            let ok = match &compiled {
                Some(lp) => lp.is_match(name),
                None => like_match(pat, name),
            };
            if ok {
                out.push(name.as_str());
            }
        }
        Ok(out.join("|"))
    })?;
    // Two-argument form: the second argument selects the output format —
    // `'json'`/`'array'` for a JSON array, or any literal separator such as
    // `char(10)` for one name per line.
    db.create_scalar_function("sx_find", 2, flags.clone(), |ctx| {
        let pattern: String = ctx.get(0)?;
        let format: String = ctx.get(1)?;
        let pat = if pattern.is_empty() { "%" } else { &pattern };
        // SAFETY: the context belongs to a live SQLite call, so its database
        // handle is valid; `ConnectionRef` only borrows it for this call.
        let conn = unsafe { ctx.get_connection()? };
        let names = extension_names(&conn)?;
        let compiled = AsciiLike::new(pat);
        let mut out: Vec<&str> = Vec::new();
        for name in names {
            let ok = match &compiled {
                Some(lp) => lp.is_match(name),
                None => like_match(pat, name),
            };
            if ok {
                out.push(name.as_str());
            }
        }
        if format.eq_ignore_ascii_case("json") || format.eq_ignore_ascii_case("array") {
            let mut s = String::from("[");
            for (i, n) in out.iter().enumerate() {
                if i != 0 {
                    s.push(',');
                }
                s.push('"');
                s.push_str(n);
                s.push('"');
            }
            s.push(']');
            Ok(s)
        } else {
            Ok(out.join(&format))
        }
    })?;
    // One-line signature for a registered function: `name: kind(narg)`.
    // `sx_help()` with no arguments is registered in `lib.rs` and prints the
    // category cheat sheet; this overload handles a single function name.
    db.create_scalar_function("sx_help", 1, flags, |ctx| {
        let target: String = ctx.get(0)?;
        let conn = unsafe { ctx.get_connection()? };
        Ok(help_signatures(&conn)?
            .get(&target)
            .cloned()
            .unwrap_or_default())
    })?;
    db.create_scalar_function("sx_count_functions", 0, flags, |ctx| {
        // SAFETY: same as above: the context is live for this call.
        let conn = unsafe { ctx.get_connection()? };
        count_names(&conn)
    })?;
    Ok(())
}

// Column numbers.
const COL_NAME: c_int = 0;
const COL_NARG: c_int = 1;
const COL_TYPE: c_int = 2;
const COL_PATTERN: c_int = 3; // hidden argument

#[repr(C)]
struct CatalogTab {
    base: ffi::sqlite3_vtab,
    rows: Arc<Vec<FuncRow>>,
}

unsafe impl Send for CatalogTab {}

unsafe impl VTab for CatalogTab {
    type Aux = ();
    type Cursor<'a> = CatalogCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        _database_name: &str,
        _table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        // SAFETY: `db` is the live connection SQLite handed to this callback.
        // `from_handle` does not take ownership (the handle is not closed when
        // the temporary wrapper is dropped), and the wrapper lives only here.
        let handle = unsafe { db.handle() };
        let conn = unsafe { Connection::from_handle(handle)? };
        let rows = registered_functions(&conn)?;
        Ok((
            Cow::Borrowed(c"CREATE TABLE x(name, narg, type, pattern hidden)"),
            Self {
                base: ffi::sqlite3_vtab::default(),
                rows: Arc::new(rows),
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num: c_int = 0;
        let mut chosen: Option<usize> = None;
        for (i, constraint) in info.constraints().enumerate() {
            if constraint.column() == COL_PATTERN
                && constraint.is_usable()
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                chosen = Some(i);
            }
        }
        if let Some(i) = chosen {
            idx_num |= 1;
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(1);
            usage.set_omit(true);
        }
        info.set_idx_num(idx_num);
        info.set_estimated_cost(10.0);
        info.set_estimated_rows(100);
        Ok(true)
    }

    fn open(&self) -> Result<CatalogCursor> {
        Ok(CatalogCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            all: Arc::clone(&self.rows),
            rows: Vec::new(),
            i: 0,
        })
    }
}

#[repr(C)]
struct CatalogCursor {
    base: ffi::sqlite3_vtab_cursor,
    all: Arc<Vec<FuncRow>>,
    rows: Vec<usize>,
    i: usize,
}

unsafe impl VTabCursor for CatalogCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        let pattern = if idx_num & 1 != 0 {
            args.get::<Option<String>>(0)?.unwrap_or_default()
        } else {
            String::new()
        };
        let compiled = AsciiLike::new(&pattern);
        self.rows = if pattern.is_empty() {
            (0..self.all.len()).collect()
        } else {
            self.all
                .iter()
                .enumerate()
                .filter(|(_, row)| match &compiled {
                    Some(lp) => lp.is_match(&row.name),
                    None => like_match(&pattern, &row.name),
                })
                .map(|(idx, _)| idx)
                .collect()
        };
        self.i = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.i += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.i >= self.rows.len()
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> Result<()> {
        match self.rows.get(self.i).and_then(|&idx| self.all.get(idx)) {
            Some(row) => match i {
                COL_NAME => ctx.set_result(&row.name),
                COL_NARG => ctx.set_result(row.narg),
                COL_TYPE => ctx.set_result(&row.kind),
                // Hidden argument column: never echoed.
                _ => ctx.set_result(None::<String>),
            },
            None => ctx.set_result(None::<String>),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i as i64 + 1)
    }
}

/// ASCII case-insensitive SQL `LIKE` (`%` = any run, `_` = one character).
fn like_match(pattern: &str, text: &str) -> bool {
    fn fold(c: char) -> char {
        c.to_ascii_lowercase()
    }
    let p: Vec<char> = pattern.chars().map(fold).collect();
    let t: Vec<char> = text.chars().map(fold).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star = Some(pi);
            pi += 1;
            mark = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}
