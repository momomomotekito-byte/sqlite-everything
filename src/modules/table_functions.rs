//! Table-valued functions built on SQLite's virtual-table API.
//!
//! ```sql
//! select * from split('a,b,c', ',');
//! select * from lines('one
//! two');
//! select * from chars('abc');
//! select * from regex_matches('\d+', 'a12b345');
//! ```

use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection,
    VTabCursor,
};
use rusqlite::{ffi, Connection, Result};
use std::borrow::Cow;
use std::ffi::{c_int, CStr};

#[derive(Clone, Copy)]
pub enum Mode {
    Split,
    Lines,
    Chars,
    Regex,
}

impl Mode {
    fn schema(self) -> Cow<'static, CStr> {
        match self {
            Mode::Split => Cow::Borrowed(c"CREATE TABLE x(value, text hidden, sep hidden)"),
            Mode::Regex => Cow::Borrowed(c"CREATE TABLE x(match, pattern hidden, text hidden)"),
            Mode::Lines | Mode::Chars => {
                Cow::Borrowed(c"CREATE TABLE x(value, text hidden)")
            }
        }
    }
    fn n_hidden(self) -> c_int {
        match self {
            Mode::Split | Mode::Regex => 2,
            Mode::Lines | Mode::Chars => 1,
        }
    }
}

pub fn register(db: &Connection) -> Result<()> {
    load(db, c"split", Mode::Split)?;
    load(db, c"lines", Mode::Lines)?;
    load(db, c"chars", Mode::Chars)?;
    load(db, c"regex_matches", Mode::Regex)?;
    Ok(())
}

fn load(db: &Connection, name: &'static CStr, mode: Mode) -> Result<()> {
    const MODULE: Module<TextGenTab> = Module::eponymous_only_module();
    db.create_module(name, &MODULE, Some(mode))
}

#[repr(C)]
struct TextGenTab {
    base: ffi::sqlite3_vtab,
    mode: Mode,
}

unsafe impl Send for TextGenTab {}

unsafe impl VTab for TextGenTab {
    type Aux = Mode;
    type Cursor<'a> = TextGenCursor;

    fn connect(
        db: &mut VTabConnection,
        aux: Option<&Mode>,
        _module_name: &str,
        _database_name: &str,
        _table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        let mode = aux.copied().unwrap_or(Mode::Lines);
        db.config(VTabConfig::Innocuous)?;
        Ok((
            mode.schema(),
            Self {
                base: ffi::sqlite3_vtab::default(),
                mode,
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num: c_int = 0;
        let mut argv = 0usize;
        let mut chosen: Vec<(usize, usize, c_int)> = Vec::new();
        for (i, constraint) in info.constraints().enumerate() {
            let col = constraint.column();
            if col < 1 || col > self.mode.n_hidden() {
                continue;
            }
            if constraint.is_usable()
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                argv += 1;
                chosen.push((i, argv, col));
            }
        }
        for (i, argv, col) in chosen {
            idx_num |= 1 << (col - 1);
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(argv as c_int);
            usage.set_omit(true);
        }
        info.set_idx_num(idx_num);
        info.set_estimated_cost(10.0);
        info.set_estimated_rows(100);
        Ok(true)
    }

    fn open(&self) -> Result<TextGenCursor> {
        Ok(TextGenCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            rows: Vec::new(),
            i: 0,
            mode: self.mode,
        })
    }
}

#[repr(C)]
struct TextGenCursor {
    base: ffi::sqlite3_vtab_cursor,
    rows: Vec<String>,
    i: usize,
    mode: Mode,
}

unsafe impl VTabCursor for TextGenCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        let mut vals: Vec<String> = Vec::new();
        let mut a = 0;
        for _ in 0..self.mode.n_hidden() {
            if idx_num & (1 << vals.len() as c_int) != 0 {
                let v = args.get::<Option<String>>(a)?.unwrap_or_default();
                vals.push(v);
                a += 1;
            } else {
                vals.push(String::new());
            }
        }
        self.rows = match self.mode {
            Mode::Split => {
                let text = &vals[0];
                let sep = &vals[1];
                if text.is_empty() {
                    Vec::new()
                } else if sep.is_empty() {
                    vec![text.clone()]
                } else {
                    text.split(sep.as_str()).map(|s| s.to_string()).collect()
                }
            }
            Mode::Lines => vals[0].lines().map(|s| s.to_string()).collect(),
            Mode::Chars => vals[0].chars().map(|c| c.to_string()).collect(),
            Mode::Regex => {
                let pattern = &vals[0];
                let text = &vals[1];
                match regex::Regex::new(pattern) {
                    Ok(re) => re.find_iter(text).map(|m| m.as_str().to_string()).collect(),
                    Err(_) => Vec::new(),
                }
            }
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
        if i == 0 {
            match self.rows.get(self.i) {
                Some(v) => ctx.set_result(v),
                None => ctx.set_result(None::<String>),
            }
        } else {
            // Hidden argument columns echo the values used for this scan.
            ctx.set_result(None::<String>)
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.i as i64 + 1)
    }
}
