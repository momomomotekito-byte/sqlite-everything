//! CSV table-valued function: `select * from csv_each('a,b' || char(10) || '1,2')`.
//!
//! Emits one row per field with its logical row and column numbers. RFC 4180
//! quoting (commas, newlines and `""` inside quotes) is honoured.

use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection,
    VTabCursor,
};
use rusqlite::{ffi, Connection, Result};
use std::borrow::Cow;
use std::ffi::{c_int, CStr};

const MODULE_NAME: &CStr = c"csv_each";

pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<CsvTab> = Module::eponymous_only_module();
    db.create_module(MODULE_NAME, &MODULE, None::<()>)
}

// Column numbers.
const COL_ROW: c_int = 0;
const COL_COL: c_int = 1;
const COL_VALUE: c_int = 2;
const COL_TEXT: c_int = 3; // hidden argument

#[repr(C)]
struct CsvTab {
    base: ffi::sqlite3_vtab,
}

unsafe impl Send for CsvTab {}

unsafe impl VTab for CsvTab {
    type Aux = ();
    type Cursor<'a> = CsvCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        _database_name: &str,
        _table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        Ok((
            Cow::Borrowed(c"CREATE TABLE x(row_no, col_no, value, text hidden)"),
            Self {
                base: ffi::sqlite3_vtab::default(),
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num: c_int = 0;
        let mut chosen: Option<(usize, c_int)> = None;
        let mut limit_position: Option<usize> = None;
        for (i, constraint) in info.constraints().enumerate() {
            if constraint.column() == COL_TEXT
                && constraint.is_usable()
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                chosen = Some((i, 1));
            } else if constraint.is_usable()
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LIMIT
            {
                limit_position = Some(i);
            }
        }
        let mut argv = 1;
        if let Some((i, argv_index)) = chosen {
            idx_num |= 1;
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(argv_index);
            usage.set_omit(true);
            argv += 1;
        }
        if let Some(i) = limit_position {
            // Consumed: the parse stops at the limit, so SQLite must not apply
            // it a second time.
            idx_num |= 2;
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(argv);
            usage.set_omit(true);
        }
        info.set_idx_num(idx_num);
        info.set_estimated_cost(10.0);
        info.set_estimated_rows(100);
        Ok(true)
    }

    fn open(&self) -> Result<CsvCursor> {
        Ok(CsvCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            rows: Vec::new(),
            i: 0,
        })
    }
}

#[repr(C)]
struct CsvCursor {
    base: ffi::sqlite3_vtab_cursor,
    rows: Vec<(i64, i64, String)>,
    i: usize,
}

unsafe impl VTabCursor for CsvCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        let text = if idx_num & 1 != 0 {
            // Any SQL value is accepted: text as-is, numbers rendered, blobs
            // decoded lossily (an INTEGER used to fail with InvalidColumnType).
            match args.get::<Option<rusqlite::types::Value>>(0)? {
                Some(rusqlite::types::Value::Text(text)) => text,
                Some(rusqlite::types::Value::Integer(n)) => n.to_string(),
                Some(rusqlite::types::Value::Real(r)) => r.to_string(),
                Some(rusqlite::types::Value::Blob(b)) => String::from_utf8_lossy(&b).into_owned(),
                Some(rusqlite::types::Value::Null) | None => String::new(),
            }
        } else {
            String::new()
        };
        // The LIMIT was consumed in best_index, so it arrives as an argument.
        let limit = if idx_num & 2 != 0 {
            let position = usize::from(idx_num & 1 != 0);
            args.iter()
                .nth(position)
                .and_then(|value| value.as_i64().ok())
                .and_then(|n| usize::try_from(n).ok())
        } else {
            None
        };
        self.rows = match limit {
            Some(limit) => parse_csv_limited(&text, limit),
            None => parse_csv(&text),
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
        match self.rows.get(self.i) {
            Some((r, c, v)) => match i {
                COL_ROW => ctx.set_result(r),
                COL_COL => ctx.set_result(c),
                COL_VALUE => ctx.set_result(v),
                _ => ctx.set_result(None::<String>),
            },
            None => ctx.set_result(None::<String>),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i as i64 + 1)
    }
}

/// Parse CSV text into (row_no, col_no, value) triples. Row/column numbers are
/// 1-based. Handles quoted fields with commas, newlines and doubled quotes.
pub fn parse_csv(text: &str) -> Vec<(i64, i64, String)> {
    parse_csv_limited(text, usize::MAX)
}

/// [`parse_csv`] that stops after `limit` fields.
///
/// The virtual table consumes the LIMIT constraint, so a `LIMIT n` query only
/// parses the fields it can return instead of the whole document.
pub fn parse_csv_limited(text: &str, limit: usize) -> Vec<(i64, i64, String)> {
    let mut out = Vec::new();
    if limit == 0 {
        return out;
    }
    let mut row: i64 = 1;
    let mut col: i64 = 1;
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    let mut any = false;
    while let Some(c) = chars.next() {
        any = true;
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
        } else {
            match c {
                '"' if field.is_empty() => in_quotes = true,
                ',' => {
                    out.push((row, col, std::mem::take(&mut field)));
                    if out.len() >= limit {
                        return out;
                    }
                    col += 1;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push((row, col, std::mem::take(&mut field)));
                    if out.len() >= limit {
                        return out;
                    }
                    row += 1;
                    col = 1;
                }
                '\n' => {
                    out.push((row, col, std::mem::take(&mut field)));
                    if out.len() >= limit {
                        return out;
                    }
                    row += 1;
                    col = 1;
                }
                _ => field.push(c),
            }
        }
    }
    if any && (!field.is_empty() || col > 1) {
        out.push((row, col, field));
    }
    out
}
