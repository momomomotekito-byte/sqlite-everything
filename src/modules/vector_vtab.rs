//! Vector index virtual table backed by a shadow table.
//!
//! `vec_index` is a writable virtual table for dense embeddings. Embeddings
//! are stored as little-endian `f32` blobs in a per-table shadow table named
//! `<virtual table>_data(vec_id INTEGER PRIMARY KEY, embedding BLOB)`, so
//! several `vec_index` instances can coexist in one database. The virtual
//! table exposes three columns:
//!
//! | column      | type    | meaning                                   |
//! |-------------|---------|-------------------------------------------|
//! | `vec_id`    | INTEGER | primary key, also used as the rowid        |
//! | `embedding` | BLOB    | packed `f32` values (little endian)        |
//! | `dim`       | INTEGER | derived dimension, `length(embedding) / 4` |
//!
//! Every scan reads all shadow rows, i.e. the table is the base for a
//! brute-force KNN search. The `embedding MATCH ?` operator is not forwarded
//! to the virtual table, so ranking is expressed with ordinary SQL: register
//! a distance function over blobs and use `WHERE` / `ORDER BY` / `LIMIT` as
//! usual. `WHERE vec_id = ?` (or `rowid = ?`) is served as a primary-key
//! point lookup, so a single-row query does not materialize the whole table.
//!
//! The module is registered under the name `vec_index` and is not
//! eponymous, so it must be instantiated explicitly:
//!
//! ```sql
//! create virtual table vec_index using vec_index;
//! ```

use std::borrow::Cow;
use std::ffi::{c_int, CStr};

use rusqlite::vtab::{
    ConflictMode, Context, CreateVTab, Filters, IndexConstraintOp, IndexInfo, Inserts, Module,
    UpdateVTab, Updates, VTab, VTabConnection, VTabCursor, VTabKind,
};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{ffi, Connection, Error, OptionalExtension, Result};

use crate::util::{int_like, int_like_ref};

/// Module name, also the name of the virtual table in the examples.
const MODULE_NAME: &CStr = c"vec_index";
/// Suffix of the per-table shadow table that actually stores the rows.
const SHADOW_SUFFIX: &str = "data";
/// Legacy fixed shadow-table name, used only to migrate old databases.
const LEGACY_SHADOW_TABLE: &str = "vec_index_data";
/// Schema reported to SQLite. `dim` is computed, never stored.
const SCHEMA: &CStr = c"CREATE TABLE x(vec_id INTEGER PRIMARY KEY, embedding BLOB, dim INTEGER)";

/// Column number of `vec_id`, matching the order in [`SCHEMA`].
const VEC_ID_COLUMN: c_int = 0;
/// Pseudo column SQLite reports for constraints on the rowid.
const ROWID_COLUMN: c_int = -1;

/// `idxNum` for the full scan (no consumed constraint).
const PLAN_FULL_SCAN: c_int = 0;
/// `idxNum` for a point lookup by `vec_id` (or rowid) equality.
const PLAN_SEEK: c_int = 1;
/// `idxNum` for a full scan with the LIMIT consumed (argv 1 = row count).
const PLAN_LIMIT: c_int = 2;

/// Register the `vec_index` module on `db`.
pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<VecIndexTab> = Module::update_module();
    db.create_module(MODULE_NAME, &MODULE, None)
}

/// Quote an SQL identifier by doubling embedded double quotes.
///
/// Schema names originate from SQLite itself, but quoting keeps the
/// generated shadow-table statements correct for attached databases with
/// unusual names.
fn quote_ident(name: &str) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for ch in name.chars() {
        if ch == '"' {
            quoted.push('"');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Copy a borrowed SQLite value into an owned, bindable [`Value`].
fn value_ref_to_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(r) => Value::Real(r),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

/// A `vec_index` virtual table instance.
#[repr(C)]
struct VecIndexTab {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab,
    /// Connection owning this table; valid while the table lives.
    db: *mut ffi::sqlite3,
    /// Schema ("main", "temp", ...) holding the virtual table.
    database: String,
    /// Name of this virtual table; prefix of its shadow table.
    table: String,
    /// Legacy fixed-name shadow table is in use: the rename was refused
    /// (SQLite rejects schema changes during the prepare that runs xConnect).
    legacy: bool,
}

// The raw connection pointer is only used from the thread SQLite calls into.
unsafe impl Send for VecIndexTab {}

impl VecIndexTab {
    fn new(db: &mut VTabConnection, database_name: &str, table_name: &str) -> Self {
        Self {
            base: ffi::sqlite3_vtab::default(),
            db: unsafe { db.handle() },
            database: database_name.to_owned(),
            table: table_name.to_owned(),
            legacy: false,
        }
    }

    /// Fully qualified name of an arbitrary shadow table.
    fn shadow_of(&self, name: &str) -> String {
        format!("{}.{}", quote_ident(&self.database), quote_ident(name))
    }

    /// Name of this table's shadow table (`<table>_data`), or the legacy
    /// fixed name when the migration rename was refused.
    fn shadow_name(&self) -> String {
        if self.legacy {
            return LEGACY_SHADOW_TABLE.to_owned();
        }
        format!("{}_{}", self.table, SHADOW_SUFFIX)
    }

    /// Fully qualified shadow-table name.
    fn shadow(&self) -> String {
        self.shadow_of(&self.shadow_name())
    }

    /// Borrow the owning connection without taking ownership of the handle.
    fn connection(&self) -> Result<Connection> {
        unsafe { Connection::from_handle(self.db) }
    }

    /// Shared body of xCreate and xConnect.
    ///
    /// The shadow table is created with `IF NOT EXISTS` so connecting to an
    /// existing table is a no-op, while the first `CREATE VIRTUAL TABLE`
    /// initializes the storage.
    fn connect_create(
        db: &mut VTabConnection,
        database_name: &str,
        table_name: &str,
    ) -> Result<(Cow<'static, CStr>, Self)> {
        let mut vtab = Self::new(db, database_name, table_name);
        let conn = vtab.connection()?;
        vtab.legacy = vtab.migrate_legacy(&conn)?;
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {} (vec_id INTEGER PRIMARY KEY, embedding BLOB)",
            vtab.shadow()
        ))?;
        Ok((Cow::Borrowed(SCHEMA), vtab))
    }

    /// Renames the legacy fixed-name shadow table to this table's name.
    ///
    /// Older versions shared `vec_index_data` between every `vec_index`
    /// instance, so at most one index can have legacy storage. The rename
    /// runs only when that storage exists, this table has none yet, and there
    /// is at most one `vec_index` table in the schema; otherwise the legacy
    /// table is left untouched.
    ///
    /// Returns whether the legacy table is used in place: SQLite rejects
    /// schema changes while a statement is prepared (xConnect runs then), so
    /// the rename can fail and keeping the old name is transparent.
    fn migrate_legacy(&self, conn: &Connection) -> Result<bool> {
        let master = format!("{}.sqlite_master", quote_ident(&self.database));
        let exists = |name: &str| -> Result<bool> {
            Ok(conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {master} WHERE type = 'table' AND name = ?1)"
                ),
                [name],
                |row| row.get(0),
            )?)
        };
        if !exists(LEGACY_SHADOW_TABLE)? {
            return Ok(false);
        }
        if exists(&format!("{}_{}", self.table, SHADOW_SUFFIX))? {
            return Ok(false);
        }
        let indexes: i64 = conn.query_row(
            &format!(
                "SELECT count(*) FROM {master}
                 WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                   AND sql LIKE '%USING vec_index%'"
            ),
            [],
            |row| row.get(0),
        )?;
        if indexes > 1 {
            return Ok(false);
        }
        let renamed = conn.execute_batch(&format!(
            "ALTER TABLE {} RENAME TO {};",
            self.shadow_of(LEGACY_SHADOW_TABLE),
            quote_ident(&self.shadow_name())
        ));
        Ok(renamed.is_err())
    }
}

unsafe impl VTab for VecIndexTab {
    type Aux = ();
    type Cursor<'a> = VecIndexCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        database_name: &str,
        table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        Self::connect_create(db, database_name, table_name)
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        // A `vec_id = ?` (or `rowid = ?`) equality is a primary-key lookup:
        // serve exactly that row instead of materializing the whole table.
        // Without it the module stays a brute-force scan.
        for (position, constraint) in info.constraints().enumerate() {
            if (constraint.column() == VEC_ID_COLUMN || constraint.column() == ROWID_COLUMN)
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
                && constraint.is_usable()
            {
                let mut usage = info.constraint_usage(position);
                usage.set_argv_index(1);
                // The cursor applies the equality; SQLite must not retest it.
                usage.set_omit(true);
                info.set_estimated_cost(1.0);
                info.set_estimated_rows(1);
                info.set_idx_num(PLAN_SEEK);
                return Ok(true);
            }
        }
        // Brute-force scan: no constraint is consumed. SQLite still applies
        // the WHERE clause and ORDER BY to the rows we return.
        // The LIMIT is consumed so the first chunk is only as large as needed.
        for (position, constraint) in info.constraints().enumerate() {
            if constraint.is_usable()
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LIMIT
            {
                let mut usage = info.constraint_usage(position);
                usage.set_argv_index(1);
                usage.set_omit(true);
                info.set_estimated_cost(100.0);
                info.set_estimated_rows(100);
                info.set_idx_num(PLAN_LIMIT);
                return Ok(true);
            }
        }
        info.set_estimated_cost(1_000.0);
        info.set_estimated_rows(1_000);
        info.set_idx_num(PLAN_FULL_SCAN);
        Ok(true)
    }

    fn open(&self) -> Result<Self::Cursor<'_>> {
        Ok(VecIndexCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            rows: Vec::new(),
            position: 0,
            scan: None,
        })
    }
}

impl CreateVTab for VecIndexTab {
    // Default (non-eponymous): CREATE VIRTUAL TABLE is required.
    const KIND: VTabKind = VTabKind::Default;

    fn create(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        database_name: &str,
        table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        // NOTE: SQLITE_VTAB_CONSTRAINT_SUPPORT cannot be enabled here: the
        // loadable-extension bindings truncate variadic arguments, so the
        // required third argument never reaches sqlite3_vtab_config(). xUpdate
        // therefore implements ON CONFLICT itself (see insert/update), which
        // works without that flag.
        Self::connect_create(db, database_name, table_name)
    }

    fn destroy(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", self.shadow()))?;
        Ok(())
    }
}

impl VecIndexTab {
    /// Error carrying `SQLITE_CONSTRAINT` for a duplicate key. `OR IGNORE`
    /// and `OR REPLACE` are handled in xUpdate before this is returned, so
    /// SQLite only sees it for aborting modes (`OR ABORT` and the default).
    fn constraint_error(message: &str) -> Error {
        Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_CONSTRAINT),
            Some(message.to_owned()),
        )
    }

    /// Reject embeddings that are not a whole number of `f32` values.
    fn check_embedding(embedding: &Option<Vec<u8>>) -> Result<()> {
        if let Some(bytes) = embedding {
            if bytes.len() % 4 != 0 {
                return Err(Error::ModuleError(format!(
                    "vec_index: embedding length {} is not a multiple of 4",
                    bytes.len()
                )));
            }
        }
        Ok(())
    }

    /// Whether `vec_id` already exists in this table's shadow table.
    fn row_exists(&self, conn: &Connection, vec_id: i64) -> Result<bool> {
        Ok(conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {} WHERE vec_id = ?1)", self.shadow()),
            [vec_id],
            |row| row.get(0),
        )?)
    }
}

impl UpdateVTab for VecIndexTab {
    fn delete(&mut self, arg: ValueRef<'_>) -> Result<()> {
        // xUpdate for DELETE passes the old rowid as the only argument.
        // Applications may bind it as REAL (Node binds every JS number that
        // way), so any integral numeric value is accepted.
        let vec_id = int_like_ref(arg).ok_or_else(|| {
            Error::ModuleError("vec_index: delete needs an integer rowid".to_owned())
        })?;
        let conn = self.connection()?;
        conn.execute(
            &format!("DELETE FROM {} WHERE vec_id = ?1", self.shadow()),
            [vec_id],
        )?;
        Ok(())
    }

    fn insert(&mut self, args: &Inserts<'_>) -> Result<i64> {
        // argv layout: [0] old rowid (NULL), [1] new rowid, [2] vec_id,
        // [3] embedding, [4] dim (derived, ignored).
        if args.len() < 5 {
            return Err(Error::ModuleError(
                "vec_index: malformed insert arguments".to_owned(),
            ));
        }
        // Applications may bind ids as REAL (Node does for every number).
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_id: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        let embedding: Option<Vec<u8>> = args.get(3)?;
        Self::check_embedding(&embedding)?;
        let conn = self.connection()?;
        match column_id.or(requested_rowid) {
            Some(vec_id) => {
                if self.row_exists(&conn, vec_id)? {
                    // A duplicate key is a constraint violation. REPLACE
                    // overwrites the old row, IGNORE skips it, and every
                    // aborting mode returns SQLITE_CONSTRAINT.
                    match unsafe { args.on_conflict(self.db) } {
                        ConflictMode::Replace => {
                            conn.execute(
                                &format!("DELETE FROM {} WHERE vec_id = ?1", self.shadow()),
                                [vec_id],
                            )?;
                        }
                        // OR IGNORE: skip the row and report success.
                        ConflictMode::Ignore => return Ok(vec_id),
                        _ => {
                            return Err(Self::constraint_error(
                                "vec_index: duplicate vec_id",
                            ))
                        }
                    }
                }
                conn.execute(
                    &format!(
                        "INSERT INTO {} (vec_id, embedding) VALUES (?1, ?2)",
                        self.shadow()
                    ),
                    rusqlite::params![vec_id, embedding],
                )?;
                Ok(vec_id)
            }
            None => {
                // Let SQLite assign the rowid and mirror it into vec_id.
                conn.execute(
                    &format!("INSERT INTO {} (embedding) VALUES (?1)", self.shadow()),
                    rusqlite::params![embedding],
                )?;
                Ok(conn.last_insert_rowid())
            }
        }
    }

    fn update(&mut self, args: &Updates<'_>) -> Result<()> {
        // argv layout: [0] old rowid, [1] new rowid, [2] vec_id,
        // [3] embedding, [4] dim (derived, ignored).
        if args.len() < 5 {
            return Err(Error::ModuleError(
                "vec_index: malformed update arguments".to_owned(),
            ));
        }
        let old_id: i64 = args
            .get::<Option<Value>>(0)?
            .and_then(int_like)
            .ok_or_else(|| Error::ModuleError("vec_index: vec_id must be an integer".to_owned()))?;
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_id: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        // A changed rowid is reported in argv[1]; an assignment to the
        // declared rowid column lands in argv[2] instead. Prefer whichever
        // one actually differs from the old rowid.
        let new_id = match requested_rowid {
            Some(rowid) if rowid != old_id => rowid,
            _ => column_id.or(requested_rowid).unwrap_or(old_id),
        };
        let conn = self.connection()?;
        // `dim` is derived from the embedding, so an explicit change is an
        // error. SQLite passes the old value for untouched columns; compare
        // against what is actually stored to tell the two apart.
        let stored_dim: Option<Option<i64>> = conn
            .query_row(
                &format!(
                    "SELECT length(embedding) / 4 FROM {} WHERE vec_id = ?1",
                    self.shadow()
                ),
                [old_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(stored_dim) = stored_dim {
            let dim_arg: Option<i64> = args.get(4)?;
            if dim_arg != stored_dim {
                return Err(Error::ModuleError(
                    "vec_index: dim is derived from embedding and cannot be updated".to_owned(),
                ));
            }
        }
        if new_id != old_id && self.row_exists(&conn, new_id)? {
            match unsafe { args.on_conflict(self.db) } {
                ConflictMode::Replace => {
                    conn.execute(
                        &format!("DELETE FROM {} WHERE vec_id = ?1", self.shadow()),
                        [new_id],
                    )?;
                }
                // OR IGNORE: leave the row untouched and report success.
                ConflictMode::Ignore => return Ok(()),
                _ => {
                    return Err(Self::constraint_error("vec_index: duplicate vec_id"))
                }
            }
        }
        if args.no_change(3) {
            // The UPDATE did not touch the embedding: keep the stored blob.
            conn.execute(
                &format!("UPDATE {} SET vec_id = ?1 WHERE vec_id = ?2", self.shadow()),
                rusqlite::params![new_id, old_id],
            )?;
        } else {
            let embedding: Option<Vec<u8>> = args.get(3)?;
            Self::check_embedding(&embedding)?;
            conn.execute(
                &format!(
                    "UPDATE {} SET vec_id = ?1, embedding = ?2 WHERE vec_id = ?3",
                    self.shadow()
                ),
                rusqlite::params![new_id, embedding, old_id],
            )?;
        }
        Ok(())
    }
}

/// Cursor over a chunked full scan of the shadow table or the rows of one
/// point lookup.
///
/// Rows are copied into memory per chunk, so no shadow statement stays open
/// while SQLite runs xUpdate for the same statement, and a LIMIT can stop the
/// scan without reading the whole table first.
#[repr(C)]
struct VecIndexCursor {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab_cursor,
    /// Materialized rows: `(vec_id, embedding)` (one chunk during a scan).
    rows: Vec<(i64, Option<Vec<u8>>)>,
    /// Current row index.
    position: usize,
    /// Set while a chunked full scan is in progress.
    scan: Option<ScanState>,
}

/// Rows fetched per statement during a full scan.
const SCAN_CHUNK: usize = 256;

/// Position of a chunked full scan.
struct ScanState {
    /// Last key handed out; the next chunk starts strictly after it.
    last: Option<i64>,
    /// Key bounds when the scan started (one statement), so the scan cannot
    /// loop on its own writes.
    lower: Option<i64>,
    upper: Option<i64>,
    /// Rows still allowed by a consumed LIMIT, if any.
    remaining: Option<usize>,
    exhausted: bool,
}

impl VecIndexCursor {
    fn vtab(&self) -> Option<&VecIndexTab> {
        unsafe { (self.base.pVtab as *const VecIndexTab).as_ref() }
    }

    /// One chunk of the full scan in key order.
    fn scan_chunk(
        &self,
        after: Option<i64>,
        lower: Option<i64>,
        upper: Option<i64>,
        limit: usize,
    ) -> Result<Vec<(i64, Option<Vec<u8>>)>> {
        let mut rows = Vec::new();
        let Some(vtab) = self.vtab() else {
            return Ok(rows);
        };
        let conn = vtab.connection()?;
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<Value> = Vec::new();
        if let Some(upper) = upper {
            binds.push(Value::Integer(upper));
            clauses.push(format!("vec_id <= ?{}", binds.len()));
        }
        if let Some(lower) = lower {
            binds.push(Value::Integer(lower));
            clauses.push(format!("vec_id >= ?{}", binds.len()));
        }
        if let Some(after) = after {
            binds.push(Value::Integer(after));
            clauses.push(format!("vec_id > ?{}", binds.len()));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT vec_id, embedding FROM {} {}ORDER BY vec_id LIMIT {limit}",
            vtab.shadow(),
            where_clause
        ))?;
        let mut query = stmt.query(rusqlite::params_from_iter(binds))?;
        while let Some(row) = query.next()? {
            rows.push((row.get(0)?, row.get(1)?));
        }
        Ok(rows)
    }

    /// One-row primary-key lookup for the [`PLAN_SEEK`] plan.
    fn seek_rows(&self, args: &Filters<'_>) -> Result<Vec<(i64, Option<Vec<u8>>)>> {
        let Some(vtab) = self.vtab() else {
            return Ok(Vec::new());
        };
        let Some(raw) = args.iter().next() else {
            return Err(Error::ModuleError(
                "vec_index: vec_id lookup argument is missing".to_owned(),
            ));
        };
        // Bind the value as given so SQLite applies its own affinity and NULL
        // rules to the comparison.
        let id = value_ref_to_value(raw);
        let conn = vtab.connection()?;
        let row = conn
            .query_row(
                &format!(
                    "SELECT vec_id, embedding FROM {} WHERE vec_id = ?1",
                    vtab.shadow()
                ),
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(row.into_iter().collect())
    }
}

unsafe impl VTabCursor for VecIndexCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        self.scan = None;
        let rows = match idx_num {
            PLAN_SEEK => self.seek_rows(args)?,
            _ => {
                // A consumed LIMIT bounds every chunk, so a small LIMIT reads
                // only that many rows in the first chunk. Without one, a
                // single statement is used: chunking a plain scan was measured
                // slower because every chunk pays a prepare.
                let remaining = if idx_num == PLAN_LIMIT {
                    args.iter()
                        .next()
                        .and_then(|value| value.as_i64().ok())
                        .and_then(|n| usize::try_from(n).ok())
                } else {
                    None
                };
                if remaining.is_none() {
                    self.scan_chunk(None, None, None, i64::MAX as usize)?
                } else {
                    let (lower, upper) = match self.vtab() {
                        Some(vtab) => {
                            let conn = vtab.connection()?;
                            // Two scalar subqueries: each uses the primary-key
                            // index, while `MIN(x), MAX(x)` in one select
                            // forces a full scan.
                            conn.query_row(
                                &format!(
                                    "SELECT (SELECT MIN(vec_id) FROM {}), (SELECT MAX(vec_id) FROM {})",
                                    vtab.shadow(),
                                    vtab.shadow()
                                ),
                                [],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )?
                        }
                        None => (None, None),
                    };
                    let chunk = remaining.unwrap_or(SCAN_CHUNK).min(SCAN_CHUNK);
                    let rows = self.scan_chunk(None, lower, upper, chunk)?;
                    let exhausted = rows.len() < chunk;
                    self.scan = Some(ScanState {
                        last: rows.last().map(|row| row.0),
                        lower,
                        upper,
                        remaining: remaining.map(|left| left.saturating_sub(rows.len())),
                        exhausted,
                    });
                    rows
                }
            }
        };
        self.rows = rows;
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        if self.position < self.rows.len() {
            return Ok(());
        }
        // Fetch the following chunk only when needed, so LIMIT stops the scan.
        let (last, lower, upper, chunk) = match self.scan.as_ref() {
            Some(state) if !state.exhausted && self.rows.len() > 0 => {
                let chunk = state.remaining.map_or(SCAN_CHUNK, |left| left.min(SCAN_CHUNK));
                if chunk == 0 {
                    return Ok(());
                }
                (state.last, state.lower, state.upper, chunk)
            }
            _ => return Ok(()),
        };
        let rows = self.scan_chunk(last, lower, upper, chunk)?;
        if let Some(state) = self.scan.as_mut() {
            if rows.len() < chunk {
                state.exhausted = true;
            }
            if let Some(left) = state.remaining.as_mut() {
                *left = left.saturating_sub(rows.len());
            }
            if let Some(row) = rows.last() {
                state.last = Some(row.0);
            }
        }
        self.rows = rows;
        self.position = 0;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> Result<()> {
        let Some((vec_id, embedding)) = self.rows.get(self.position) else {
            return Ok(());
        };
        match i {
            0 => ctx.set_result(*vec_id),
            1 => ctx.set_result(embedding.as_deref()),
            2 => ctx.set_result(embedding.as_ref().map(|b| (b.len() / 4) as i64)),
            _ => Ok(()),
        }
    }

    fn rowid(&self) -> Result<i64> {
        match self.rows.get(self.position) {
            Some((vec_id, _)) => Ok(*vec_id),
            None => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch("CREATE VIRTUAL TABLE vec_index USING vec_index;")?;
        Ok(db)
    }

    /// Pack f32 values the same way the table stores them.
    fn blob(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn insert(db: &Connection, vec_id: i64, values: &[f32]) -> Result<()> {
        db.execute(
            "INSERT INTO vec_index(vec_id, embedding) VALUES (?1, ?2)",
            rusqlite::params![vec_id, blob(values)],
        )?;
        Ok(())
    }

    fn count(db: &Connection) -> Result<i64> {
        db.query_row("SELECT count(*) FROM vec_index", [], |row| row.get(0))
    }

    #[test]
    fn insert_and_scan_two_rows() -> Result<()> {
        let db = open()?;
        insert(&db, 1, &[1.0, 0.0])?;
        insert(&db, 2, &[0.0, 1.0])?;
        assert_eq!(count(&db)?, 2);

        let mut stmt =
            db.prepare("SELECT vec_id, embedding, dim FROM vec_index ORDER BY vec_id")?;
        let collected = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>>>()?;

        assert_eq!(collected.len(), 2);
        assert_eq!(collected[0], (1, blob(&[1.0, 0.0]), 2));
        assert_eq!(collected[1], (2, blob(&[0.0, 1.0]), 2));
        Ok(())
    }

    #[test]
    fn update_embedding_keeps_two_rows() -> Result<()> {
        let db = open()?;
        insert(&db, 1, &[1.0, 2.0])?;
        insert(&db, 2, &[3.0, 4.0])?;
        assert_eq!(count(&db)?, 2);

        db.execute(
            "UPDATE vec_index SET embedding = ?1 WHERE vec_id = 1",
            [blob(&[5.0, 6.0, 7.0])],
        )?;
        assert_eq!(count(&db)?, 2);

        let (embedding, dim): (Vec<u8>, i64) = db.query_row(
            "SELECT embedding, dim FROM vec_index WHERE vec_id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(embedding, blob(&[5.0, 6.0, 7.0]));
        assert_eq!(dim, 3);
        Ok(())
    }

    #[test]
    fn delete_removes_one_row() -> Result<()> {
        let db = open()?;
        insert(&db, 10, &[1.0])?;
        insert(&db, 20, &[2.0])?;
        assert_eq!(count(&db)?, 2);

        db.execute("DELETE FROM vec_index WHERE vec_id = 10", [])?;
        assert_eq!(count(&db)?, 1);

        let remaining: i64 = db.query_row("SELECT vec_id FROM vec_index", [], |row| row.get(0))?;
        assert_eq!(remaining, 20);
        Ok(())
    }

    #[test]
    fn auto_assigned_vec_id_is_used_as_rowid() -> Result<()> {
        let db = open()?;
        db.execute(
            "INSERT INTO vec_index(embedding) VALUES (?1)",
            [blob(&[9.0])],
        )?;
        db.execute(
            "INSERT INTO vec_index(embedding) VALUES (?1)",
            [blob(&[8.0, 7.0])],
        )?;
        assert_eq!(count(&db)?, 2);

        let ids: Vec<i64> = {
            let mut stmt = db.prepare("SELECT vec_id FROM vec_index ORDER BY vec_id")?;
            // Collect inside the block so the mapped rows are dropped before
            // `stmt` (E0597 otherwise).
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>>>()?;
            ids
        };
        assert_eq!(ids.len(), 2);
        assert!(ids[0] > 0);
        assert!(ids[1] > ids[0]);
        Ok(())
    }
}
