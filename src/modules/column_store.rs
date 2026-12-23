//! Column-oriented virtual table: each column of a row lives in its own
//! shadow table.
//!
//! `col_store` is a writable virtual table with the schema
//! `col_store(rowid INTEGER PRIMARY KEY, cols TEXT)`. A row is not stored as a
//! single record: the column count is kept in
//! `{table}_meta(rowid INTEGER PRIMARY KEY, ncols INTEGER)` and every column
//! value is kept in `{table}_c{index}(rowid INTEGER PRIMARY KEY, v BLOB)`,
//! one shadow table per column position (at most 64), where `{table}` is the
//! name of the virtual table. All values are written as TEXT. Reading a row
//! joins the per-column tables back together with `|`, so a scan only pays
//! for the columns a row actually has.
//!
//! `cols` is written as `v1|v2|v3`: missing columns read back as empty strings
//! and columns beyond the 64th are truncated. `col_store_get(blob_text, index)`
//! extracts one 0-based column from an already joined value.
//!
//! The module is registered under the name `col_store` and is not eponymous,
//! so it must be instantiated explicitly (feature `column_store`):
//!
//! ```sql
//! create virtual table col_store using col_store;
//! insert into col_store(cols) values ('a|b|c');
//! select rowid, cols, col_store_get(cols, 1) from col_store;
//! ```

use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{c_int, CStr};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};
use rusqlite::vtab::{
    ConflictMode, Context, CreateVTab, Filters, IndexConstraintOp, IndexInfo, Inserts, Module,
    UpdateVTab, Updates, VTab, VTabConfig, VTabConnection, VTabCursor, VTabKind,
};
use rusqlite::{ffi, params, Connection, Error, OptionalExtension, Result};

use crate::util::{int_like, int_like_ref};

/// Module name; also the SQL name used by `CREATE VIRTUAL TABLE`.
const MODULE_NAME: &CStr = c"col_store";
/// Suffix of the shadow table holding one `(rowid, ncols)` entry per row.
const META_SUFFIX: &str = "meta";
/// Legacy fixed-name meta table shared by every instance in old databases.
const LEGACY_META_TABLE: &str = "col_store_meta";
/// Upper bound on the number of columns per row.
const MAX_COLUMNS: usize = 64;
/// Schema reported to SQLite. The `rowid` column mirrors `xRowid`.
const SCHEMA: &CStr = c"CREATE TABLE x(rowid INTEGER PRIMARY KEY, cols TEXT)";

/// Column number of the declared `rowid` column in [`SCHEMA`].
const ROWID_COLUMN: c_int = 0;

/// `idxNum` for the full scan (no constraint is consumed).
const PLAN_FULL_SCAN: c_int = 0;
/// `idxNum` for a point lookup by `rowid` (equality constraint).
const PLAN_SEEK: c_int = 1;
/// `idxNum` for a full scan with the LIMIT consumed (argv 1 = row count).
const PLAN_LIMIT: c_int = 2;

/// Register the `col_store` module and its helper scalar function on `db`.
pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<ColStoreTab> = Module::update_module();
    db.create_module(MODULE_NAME, &MODULE, None)?;
    db.create_scalar_function(
        "col_store_get",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            // Argument 0 is the joined value, argument 1 is the column index.
            let index = ctx.get::<Option<i64>>(1)?.unwrap_or(0);
            let text = text_of(ctx.get_raw(0));
            Ok(column_at(&text, index))
        },
    )?;
    Ok(())
}

/// Convert a raw SQLite value into text, decoding blobs lossily.
fn text_of(value: ValueRef<'_>) -> Cow<'_, str> {
    match value {
        ValueRef::Null => Cow::Borrowed(""),
        ValueRef::Integer(i) => Cow::Owned(i.to_string()),
        ValueRef::Real(f) => Cow::Owned(f.to_string()),
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes),
        ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes),
    }
}

/// Convert an owned SQLite value into text.
fn value_to_text(value: Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Text(text) => text,
        Value::Blob(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

/// Extract the 0-based `index`-th field of a `|`-joined value.
///
/// Out-of-range and negative indexes yield an empty string.
fn column_at(text: &str, index: i64) -> String {
    // `usize::try_from` rejects negative values and values that do not fit in
    // a usize, instead of truncating like `index as usize` would.
    match usize::try_from(index)
        .ok()
        .and_then(|index| text.split('|').nth(index))
    {
        Some(value) => value.to_owned(),
        None => String::new(),
    }
}

/// Split a `|`-joined value into at most [`MAX_COLUMNS`] columns.
fn split_columns(text: &str) -> Vec<String> {
    text.split('|')
        .take(MAX_COLUMNS)
        .map(str::to_owned)
        .collect()
}

/// Legacy fixed name of the shadow table holding column `index`.
fn legacy_column_table(index: usize) -> String {
    format!("col_store_c{index}")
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

/// A `col_store` virtual table instance.
#[repr(C)]
struct ColStoreTab {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab,
    /// Connection owning this table; valid while the table lives.
    db: *mut ffi::sqlite3,
    /// Schema ("main", "temp", ...) holding the virtual table.
    database: String,
    /// Name of this virtual table, used to prefix its shadow tables.
    table: String,
    /// Legacy fixed-name shadow tables are in use: the rename was refused
    /// (SQLite rejects schema changes during the prepare that runs xConnect).
    legacy: bool,
}

// The raw connection pointer is only used from the thread SQLite calls into.
unsafe impl Send for ColStoreTab {}

impl ColStoreTab {
    fn new(db: &mut VTabConnection, database_name: &str, table_name: &str) -> Self {
        Self {
            base: ffi::sqlite3_vtab::default(),
            db: unsafe { db.handle() },
            database: database_name.to_owned(),
            table: table_name.to_owned(),
            legacy: false,
        }
    }

    /// Fully qualified name of the shadow table with `suffix`.
    ///
    /// The virtual table name is part of the shadow name, so several
    /// `col_store` instances in one database never share storage.
    fn shadow(&self, suffix: &str) -> String {
        if self.legacy {
            return self.shadow_of(&format!("col_store_{suffix}"));
        }
        self.shadow_of(&format!("{}_{}", self.table, suffix))
    }

    /// Fully qualified name of an arbitrary shadow table.
    fn shadow_of(&self, name: &str) -> String {
        format!("{}.{}", quote_ident(&self.database), quote_ident(name))
    }

    /// Shadow table holding `(rowid, ncols)` for each row.
    fn meta_table(&self) -> String {
        self.shadow(META_SUFFIX)
    }

    /// Shadow table holding column `index`.
    fn column_table(&self, index: usize) -> String {
        self.shadow(&format!("c{index}"))
    }

    /// Borrow the owning connection without taking ownership of the handle.
    fn connection(&self) -> Result<Connection> {
        unsafe { Connection::from_handle(self.db) }
    }

    /// Shared body of xCreate and xConnect.
    ///
    /// Shadow tables are created with `IF NOT EXISTS` so connecting to an
    /// existing table is a no-op, while the first `CREATE VIRTUAL TABLE`
    /// initializes the storage. Every column position gets its own table up
    /// front, which keeps inserts and scans free of dynamic DDL.
    fn connect_create(
        db: &mut VTabConnection,
        database_name: &str,
        table_name: &str,
    ) -> Result<(Cow<'static, CStr>, Self)> {
        // xUpdate reports duplicate rowids as SQLITE_CONSTRAINT, so SQLite
        // must know the module supports constraint handling (this also makes
        // INSERT OR REPLACE reach xUpdate with the REPLACE conflict mode).
        db.config(VTabConfig::ConstraintSupport)?;
        let vtab = Self::new(db, database_name, table_name);
        let conn = vtab.connection()?;
        let mut vtab = vtab;
        vtab.legacy = vtab.migrate_legacy(&conn)?;
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {} (rowid INTEGER PRIMARY KEY, ncols INTEGER)",
            vtab.meta_table()
        ))?;
        for index in 0..MAX_COLUMNS {
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {} (rowid INTEGER PRIMARY KEY, v BLOB)",
                vtab.column_table(index)
            ))?;
        }
        Ok((Cow::Borrowed(SCHEMA), vtab))
    }

    /// Renames the legacy fixed-name shadow tables to this table's names.
    ///
    /// Older versions shared `col_store_meta`/`col_store_c{i}` between every
    /// `col_store` instance, so at most one virtual table can own that
    /// storage. The rename runs only when the legacy meta table exists, this
    /// table has no shadow tables yet, and there is at most one `col_store`
    /// table in the schema; otherwise the legacy tables are left untouched.
    fn migrate_legacy(&self, conn: &Connection) -> Result<bool> {
        let exists = |name: &str| -> Result<bool> {
            Ok(conn.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {}.sqlite_master WHERE type = 'table' AND name = ?1)",
                    quote_ident(&self.database)
                ),
                [name],
                |row| row.get(0),
            )?)
        };
        if !exists(LEGACY_META_TABLE)? {
            return Ok(false);
        }
        if exists(&format!("{}_{}", self.table, META_SUFFIX))? {
            return Ok(false);
        }
        let tables: i64 = conn.query_row(
            &format!(
                "SELECT count(*) FROM {}.sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
                   AND sql LIKE '%USING col_store%'",
                quote_ident(&self.database)
            ),
            [],
            |row| row.get(0),
        )?;
        if tables > 1 {
            return Ok(false);
        }
        for (legacy, suffix) in
            std::iter::once((LEGACY_META_TABLE.to_owned(), META_SUFFIX.to_owned())).chain(
                (0..MAX_COLUMNS).map(|index| (legacy_column_table(index), format!("c{index}"))),
            )
        {
            if exists(&legacy)? {
                let renamed = conn.execute_batch(&format!(
                    "ALTER TABLE {} RENAME TO {};",
                    self.shadow_of(&legacy),
                    quote_ident(&format!("{}_{}", self.table, suffix))
                ));
                if renamed.is_err() {
                    // Cannot rename now (statement being prepared): keep using
                    // the legacy names, which is transparent to every access.
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Store one row: the width goes into the meta table and every value into
    /// its own column table. Columns between the new and the old width are
    /// cleared so a shrinking update cannot leave stale values behind.
    fn store_row(&self, conn: &Connection, rowid: i64, text: &str) -> Result<()> {
        let columns = split_columns(text);
        let old_len: i64 = conn
            .query_row(
                &format!(
                    "SELECT COALESCE(ncols, 0) FROM {} WHERE rowid = ?1",
                    self.meta_table()
                ),
                [rowid],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        conn.execute(
            &format!(
                "INSERT OR REPLACE INTO {} (rowid, ncols) VALUES (?1, ?2)",
                self.meta_table()
            ),
            params![rowid, columns.len() as i64],
        )?;
        for (index, value) in columns.iter().enumerate() {
            conn.execute(
                &format!(
                    "INSERT OR REPLACE INTO {} (rowid, v) VALUES (?1, ?2)",
                    self.column_table(index)
                ),
                params![rowid, value.as_str()],
            )?;
        }
        let old_len = old_len.clamp(0, MAX_COLUMNS as i64) as usize;
        for index in columns.len()..old_len {
            conn.execute(
                &format!("DELETE FROM {} WHERE rowid = ?1", self.column_table(index)),
                [rowid],
            )?;
        }
        Ok(())
    }

    /// Remove one row from the meta table and from its column tables.
    fn remove_row(&self, conn: &Connection, rowid: i64) -> Result<()> {
        let ncols: i64 = conn
            .query_row(
                &format!(
                    "SELECT COALESCE(ncols, 0) FROM {} WHERE rowid = ?1",
                    self.meta_table()
                ),
                [rowid],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        conn.execute(
            &format!("DELETE FROM {} WHERE rowid = ?1", self.meta_table()),
            [rowid],
        )?;
        for index in 0..ncols.clamp(0, MAX_COLUMNS as i64) as usize {
            conn.execute(
                &format!("DELETE FROM {} WHERE rowid = ?1", self.column_table(index)),
                [rowid],
            )?;
        }
        Ok(())
    }
}

unsafe impl VTab for ColStoreTab {
    type Aux = ();
    type Cursor<'a> = ColStoreCursor;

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
        // A rowid equality is a point lookup: only that row is read, so the
        // constraint is consumed (omitted) and becomes xFilter argument 1.
        // Without it the old full scan is kept unchanged.
        for (position, constraint) in info.constraints().enumerate() {
            if constraint.column() == ROWID_COLUMN
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
                && constraint.is_usable()
            {
                let mut usage = info.constraint_usage(position);
                usage.set_argv_index(1);
                usage.set_omit(true);
                info.set_estimated_cost(1.0);
                info.set_estimated_rows(1);
                info.set_idx_num(PLAN_SEEK);
                return Ok(true);
            }
        }
        // Full scan: no constraint is consumed. SQLite still applies the
        // WHERE clause and ORDER BY to the rows returned by the cursor.
        // The LIMIT, if any, is consumed so the scan can stop after that many
        // rows instead of joining the whole table.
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
        Ok(ColStoreCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            rows: Vec::new(),
            position: 0,
        })
    }
}

impl CreateVTab for ColStoreTab {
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
        Self::connect_create(db, database_name, table_name)
    }

    fn destroy(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", self.meta_table()))?;
        for index in 0..MAX_COLUMNS {
            conn.execute_batch(&format!(
                "DROP TABLE IF EXISTS {}",
                self.column_table(index)
            ))?;
        }
        Ok(())
    }
}

impl UpdateVTab for ColStoreTab {
    fn delete(&mut self, arg: ValueRef<'_>) -> Result<()> {
        // xUpdate for DELETE passes the old rowid as the only argument.
        // Applications may bind it as REAL (Node binds every JS number that
        // way), so any integral numeric value is accepted.
        let rowid = int_like_ref(arg).ok_or_else(|| {
            Error::ModuleError("col_store: delete needs an integer rowid".to_owned())
        })?;
        let conn = self.connection()?;
        self.remove_row(&conn, rowid)
    }

    fn insert(&mut self, args: &Inserts<'_>) -> Result<i64> {
        // argv layout: [0] old rowid (NULL), [1] new rowid, [2] rowid column,
        // [3] cols.
        if args.len() < 4 {
            return Err(Error::ModuleError(
                "col_store: malformed insert arguments".to_owned(),
            ));
        }
        // Applications may bind ids as REAL (Node does for every number).
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_rowid: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        let cols: Option<String> = args.get(3)?;
        let conn = self.connection()?;
        let rowid = match column_rowid.or(requested_rowid) {
            Some(rowid) => {
                // A row with this rowid already exists: only an upsert
                // (`INSERT OR REPLACE`) may overwrite it. Every other conflict
                // mode must fail instead of silently replacing the row.
                let exists: bool = conn.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {} WHERE rowid = ?1)",
                        self.meta_table()
                    ),
                    [rowid],
                    |row| row.get(0),
                )?;
                if exists {
                    // SAFETY: SQLite owns the connection while xUpdate runs.
                    let conflict = unsafe { args.on_conflict(self.db) };
                    if conflict != ConflictMode::Replace {
                        return Err(Error::SqliteFailure(
                            ffi::Error::new(ffi::SQLITE_CONSTRAINT),
                            Some(format!("col_store: rowid {rowid} already exists")),
                        ));
                    }
                }
                rowid
            }
            None => {
                // Reserve a rowid through the meta table, then fill the row.
                conn.execute(
                    &format!("INSERT INTO {} (ncols) VALUES (0)", self.meta_table()),
                    [],
                )?;
                conn.last_insert_rowid()
            }
        };
        self.store_row(&conn, rowid, cols.as_deref().unwrap_or_default())?;
        Ok(rowid)
    }

    fn update(&mut self, args: &Updates<'_>) -> Result<()> {
        // argv layout: [0] old rowid, [1] new rowid, [2] rowid column,
        // [3] cols.
        if args.len() < 4 {
            return Err(Error::ModuleError(
                "col_store: malformed update arguments".to_owned(),
            ));
        }
        let old_rowid: i64 = args
            .get::<Option<Value>>(0)?
            .and_then(int_like)
            .ok_or_else(|| Error::ModuleError("col_store: rowid must be an integer".to_owned()))?;
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_rowid: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        // A changed rowid is reported in argv[1]; an assignment to the
        // declared rowid column lands in argv[2] instead. Prefer whichever
        // one actually differs from the old rowid.
        let new_rowid = match requested_rowid {
            Some(rowid) if rowid != old_rowid => rowid,
            _ => column_rowid.or(requested_rowid).unwrap_or(old_rowid),
        };
        let conn = self.connection()?;
        if new_rowid != old_rowid {
            // Move the row in the meta table and in every column table.
            conn.execute(
                &format!(
                    "UPDATE {} SET rowid = ?1 WHERE rowid = ?2",
                    self.meta_table()
                ),
                params![new_rowid, old_rowid],
            )?;
            for index in 0..MAX_COLUMNS {
                conn.execute(
                    &format!(
                        "UPDATE {} SET rowid = ?1 WHERE rowid = ?2",
                        self.column_table(index)
                    ),
                    params![new_rowid, old_rowid],
                )?;
            }
        }
        if args.no_change(3) {
            Ok(())
        } else {
            let cols: Option<String> = args.get(3)?;
            self.store_row(&conn, new_rowid, cols.as_deref().unwrap_or_default())
        }
    }
}

/// Cursor over a materialized full scan of the shadow tables.
///
/// Rows are copied into memory in `filter`, so no shadow statement stays
/// open while SQLite runs xUpdate for the same statement.
#[repr(C)]
struct ColStoreCursor {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab_cursor,
    /// Materialized rows: `(rowid, joined columns)`.
    rows: Vec<(i64, String)>,
    /// Current row index.
    position: usize,
}

impl ColStoreCursor {
    fn vtab(&self) -> Option<&ColStoreTab> {
        unsafe { (self.base.pVtab as *const ColStoreTab).as_ref() }
    }

    /// Materialize rows by joining the shadow tables, keeping the original
    /// full-scan behaviour (all columns of all rows in rowid order).
    ///
    /// With `limit` only that many metadata rows are read and only their
    /// column values are fetched (one `IN` query per column table and chunk),
    /// so a `LIMIT n` query is O(n), not O(table).
    fn scan_rows(&self, limit: Option<usize>) -> Result<Vec<(i64, String)>> {
        let mut rows = Vec::new();
        let Some(vtab) = self.vtab() else {
            return Ok(rows);
        };
        let conn = vtab.connection()?;
        let mut meta: Vec<(i64, usize)> = Vec::new();
        {
            let mut stmt = match limit {
                Some(_) => conn.prepare(&format!(
                    "SELECT rowid, ncols FROM {} ORDER BY rowid LIMIT ?1",
                    vtab.meta_table()
                ))?,
                None => conn.prepare(&format!(
                    "SELECT rowid, ncols FROM {} ORDER BY rowid",
                    vtab.meta_table()
                ))?,
            };
            let mut query = match limit {
                Some(limit) => stmt.query([limit as i64])?,
                None => stmt.query([])?,
            };
            while let Some(row) = query.next()? {
                let rowid: i64 = row.get(0)?;
                // A NULL width (corrupt or manually edited shadow table) is
                // treated as zero columns instead of failing the scan.
                let ncols: Option<i64> = row.get(1)?;
                meta.push((
                    rowid,
                    ncols.unwrap_or(0).clamp(0, MAX_COLUMNS as i64) as usize,
                ));
            }
        }
        let widest = match limit {
            // A limited scan only reads the columns it can return.
            Some(_) => meta.iter().map(|&(_, count)| count).max().unwrap_or(0),
            // Unlimited scans read every column table: limiting it to the
            // widest row was measured at 1.08x / 0.99x (noise), so it was
            // reverted.
            None => MAX_COLUMNS,
        };
        // Read each column table once and index it by rowid, instead of
        // running one query per row.
        let mut columns: Vec<HashMap<i64, String>> = (0..widest).map(|_| HashMap::new()).collect();
        let ids: Vec<i64> = meta.iter().map(|&(rowid, _)| rowid).collect();
        for (index, column) in columns.iter_mut().enumerate() {
            match limit {
                Some(_) => {
                    for chunk in ids.chunks(400) {
                        let placeholders = vec!["?"; chunk.len()].join(",");
                        let mut stmt = conn.prepare(&format!(
                            "SELECT rowid, v FROM {} WHERE rowid IN ({placeholders})",
                            vtab.column_table(index)
                        ))?;
                        let mut query =
                            stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
                        while let Some(row) = query.next()? {
                            let rowid: i64 = row.get(0)?;
                            let value: Option<Value> = row.get(1)?;
                            column.insert(rowid, value.map(value_to_text).unwrap_or_default());
                        }
                    }
                }
                None => {
                    let mut stmt = conn.prepare(&format!(
                        "SELECT rowid, v FROM {}",
                        vtab.column_table(index)
                    ))?;
                    let mut query = stmt.query([])?;
                    while let Some(row) = query.next()? {
                        let rowid: i64 = row.get(0)?;
                        let value: Option<Value> = row.get(1)?;
                        column.insert(rowid, value.map(value_to_text).unwrap_or_default());
                    }
                }
            }
        }
        for (rowid, count) in meta {
            let mut joined = String::new();
            for index in 0..count {
                if index > 0 {
                    joined.push('|');
                }
                if let Some(value) = columns.get(index).and_then(|c| c.get(&rowid)) {
                    joined.push_str(value);
                }
            }
            rows.push((rowid, joined));
        }
        Ok(rows)
    }

    /// Read exactly one row for a `rowid` equality: its meta row gives the
    /// width, then only the columns of that row are fetched. A missing rowid
    /// yields no rows.
    fn seek_rows(&self, args: &Filters<'_>) -> Result<Vec<(i64, String)>> {
        let Some(vtab) = self.vtab() else {
            return Ok(Vec::new());
        };
        let Some(raw) = args.iter().next() else {
            return Ok(Vec::new());
        };
        let conn = vtab.connection()?;
        // Bind the value as SQLite gave it: the meta table's INTEGER PRIMARY
        // KEY applies the same affinity as SQLite's own rowid comparison.
        let found: Option<(i64, Option<i64>)> = conn
            .query_row(
                &format!(
                    "SELECT rowid, ncols FROM {} WHERE rowid = ?1",
                    vtab.meta_table()
                ),
                params![raw],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((rowid, ncols)) = found else {
            return Ok(Vec::new());
        };
        let count = ncols.unwrap_or(0).clamp(0, MAX_COLUMNS as i64) as usize;
        let mut joined = String::new();
        for index in 0..count {
            if index > 0 {
                joined.push('|');
            }
            let value: Option<Option<Value>> = conn
                .query_row(
                    &format!(
                        "SELECT v FROM {} WHERE rowid = ?1",
                        vtab.column_table(index)
                    ),
                    params![rowid],
                    |row| row.get(0),
                )
                .optional()?;
            // NULL and a missing column both read as an empty field, exactly
            // like the full scan.
            if let Some(Some(value)) = value {
                joined.push_str(&value_to_text(value));
            }
        }
        Ok(vec![(rowid, joined)])
    }
}

unsafe impl VTabCursor for ColStoreCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        self.rows = match idx_num {
            PLAN_SEEK => self.seek_rows(args)?,
            PLAN_LIMIT => {
                let limit = args
                    .iter()
                    .next()
                    .and_then(|value| value.as_i64().ok())
                    .and_then(|n| usize::try_from(n).ok());
                self.scan_rows(limit)?
            }
            _ => self.scan_rows(None)?,
        };
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> Result<()> {
        let Some((rowid, joined)) = self.rows.get(self.position) else {
            return Ok(());
        };
        match i {
            0 => ctx.set_result(*rowid),
            1 => ctx.set_result(joined.as_str()),
            _ => Ok(()),
        }
    }

    fn rowid(&self) -> Result<i64> {
        match self.rows.get(self.position) {
            Some((rowid, _)) => Ok(*rowid),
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
        db.execute_batch("CREATE VIRTUAL TABLE col_store USING col_store;")?;
        Ok(db)
    }

    fn count(db: &Connection) -> Result<i64> {
        db.query_row("SELECT count(*) FROM col_store", [], |row| row.get(0))
    }

    #[test]
    fn insert_and_scan_joins_columns() -> Result<()> {
        let db = open()?;
        db.execute("INSERT INTO col_store(cols) VALUES ('a|b|c')", [])?;
        db.execute("INSERT INTO col_store(rowid, cols) VALUES (7, 'x')", [])?;

        let rows: Vec<(i64, String)> = {
            let mut stmt = db.prepare("SELECT rowid, cols FROM col_store ORDER BY rowid")?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>>>()?;
            rows
        };
        assert_eq!(rows, vec![(1, "a|b|c".to_owned()), (7, "x".to_owned())]);
        Ok(())
    }

    #[test]
    fn scalar_get_extracts_one_column() -> Result<()> {
        let db = open()?;
        let second: String =
            db.query_row("SELECT col_store_get('a|b|c', 1)", [], |row| row.get(0))?;
        assert_eq!(second, "b");

        let missing: String =
            db.query_row("SELECT col_store_get('a|b', 9)", [], |row| row.get(0))?;
        assert_eq!(missing, "");

        // Blob input is decoded lossily, matching how shadow values are read.
        let from_blob: String =
            db.query_row("SELECT col_store_get(x'617c62', 1)", [], |row| row.get(0))?;
        assert_eq!(from_blob, "b");
        Ok(())
    }

    #[test]
    fn wide_rows_are_truncated_to_64_columns() -> Result<()> {
        let db = open()?;
        let wide = (0..70).map(|i| i.to_string()).collect::<Vec<_>>().join("|");
        db.execute("INSERT INTO col_store(rowid, cols) VALUES (1, ?1)", [&wide])?;

        let joined: String =
            db.query_row("SELECT cols FROM col_store WHERE rowid = 1", [], |row| {
                row.get(0)
            })?;
        assert_eq!(joined.split('|').count(), MAX_COLUMNS);
        assert_eq!(joined.split('|').next(), Some("0"));

        let last: String = db.query_row(
            "SELECT col_store_get(cols, 63) FROM col_store WHERE rowid = 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(last, "63");

        let beyond: String = db.query_row(
            "SELECT col_store_get(cols, 64) FROM col_store WHERE rowid = 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(beyond, "");
        Ok(())
    }

    #[test]
    fn update_replaces_columns_and_rowid() -> Result<()> {
        let db = open()?;
        db.execute("INSERT INTO col_store(rowid, cols) VALUES (1, 'a|b|c')", [])?;

        db.execute("UPDATE col_store SET cols = 'z' WHERE rowid = 1", [])?;
        let (rowid, joined): (i64, String) =
            db.query_row("SELECT rowid, cols FROM col_store", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(rowid, 1);
        assert_eq!(joined, "z");

        // The columns beyond the new width must be gone.
        let stale: String =
            db.query_row("SELECT col_store_get(cols, 2) FROM col_store", [], |row| {
                row.get(0)
            })?;
        assert_eq!(stale, "");

        db.execute("UPDATE col_store SET rowid = 5 WHERE rowid = 1", [])?;
        let moved: i64 = db.query_row("SELECT rowid FROM col_store", [], |row| row.get(0))?;
        assert_eq!(moved, 5);
        Ok(())
    }

    #[test]
    fn delete_removes_row_and_its_columns() -> Result<()> {
        let db = open()?;
        db.execute("INSERT INTO col_store(rowid, cols) VALUES (1, 'a|b')", [])?;
        db.execute("INSERT INTO col_store(rowid, cols) VALUES (2, 'c')", [])?;
        assert_eq!(count(&db)?, 2);

        db.execute("DELETE FROM col_store WHERE rowid = 1", [])?;
        assert_eq!(count(&db)?, 1);

        let remaining: (i64, String) =
            db.query_row("SELECT rowid, cols FROM col_store", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        assert_eq!(remaining, (2, "c".to_owned()));
        Ok(())
    }
}
