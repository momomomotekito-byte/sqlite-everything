//! `csv_file(filename)` virtual table: expose one CSV file as a read-only
//! table, plus the `csv_file_column_names(filename)` scalar helper.
//!
//! ```sql
//! create virtual table t using csv_file('data.csv');
//! select * from t;
//! ```
//!
//! The first record of the file is the header and defines the table schema
//! (every column is TEXT). Remaining records are parsed according to
//! RFC 4180: quoted fields may contain commas, line breaks and `""` escaped
//! quotes, and both LF and CRLF line endings are accepted.
//!
//! Rows are not kept as `Vec<Vec<String>>`: the file lives in one `String`
//! and every field is just a `(start, end)` range into it. A field whose
//! decoded value is not a contiguous slice of the file (escaped quotes, or
//! text after a closing quote) is decoded once into a small tail appended
//! after the file text, so reading a field is always one slice.

use crate::util::{flags, s};
use rusqlite::functions::FunctionFlags;
use rusqlite::vtab::{
    Context, CreateVTab, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig,
    VTabConnection, VTabCursor, VTabKind,
};
use rusqlite::{ffi, Connection, Error, Result};
use std::borrow::Cow;
use std::ffi::{c_int, CStr, CString};
use std::fs;
use std::path::Path;
use std::sync::Arc;

const MODULE_NAME: &CStr = c"csv_file";

/// Upper bound on the file size we are willing to load into memory.
const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// Register the `csv_file` module and its scalar helpers on `db`.
pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<CsvFileTab> = Module::read_only_module();
    db.create_module(MODULE_NAME, &MODULE, None::<()>)?;
    // DIRECTONLY like the virtual table (which sets it): reading an arbitrary
    // local file must not be reachable from a crafted database's view/trigger.
    db.create_scalar_function(
        "csv_file_column_names",
        1,
        flags() | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let filename = s(ctx, 0)?;
            column_names_of(&filename)
        },
    )
}

/// Parsed file contents shared between the virtual table and its cursors.
///
/// `text` holds the whole file (plus the decoded tail described above), and
/// `fields` holds one span per field, row-major with exactly `n_col` spans
/// per row. This is roughly 8 bytes of bookkeeping per field instead of a
/// `String` header plus a heap allocation per field.
struct CsvData {
    text: String,
    fields: Vec<Span>,
    n_col: usize,
}

impl CsvData {
    /// Number of data rows (the header record is not included).
    fn row_count(&self) -> usize {
        if self.n_col == 0 {
            0
        } else {
            self.fields.len() / self.n_col
        }
    }

    /// The decoded text of column `col` in row `row`, if it exists.
    fn field(&self, row: usize, col: usize) -> Option<&str> {
        if col >= self.n_col {
            return None;
        }
        let index = row.checked_mul(self.n_col)?.checked_add(col)?;
        self.fields.get(index).map(|span| slice(&self.text, *span))
    }
}

/// An instance of the `csv_file` virtual table.
#[repr(C)]
struct CsvFileTab {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab,
    /// Immutable rows, cheaply shared with every cursor.
    data: Arc<CsvData>,
}

// The base struct contains SQLite-owned raw pointers; SQLite serialises
// access to a virtual table, so moving it between threads is sound.
unsafe impl Send for CsvFileTab {}

unsafe impl VTab for CsvFileTab {
    type Aux = ();
    type Cursor<'a> = CsvFileCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        _database_name: &str,
        _table_name: &str,
        args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        // This module reads arbitrary local files on behalf of SQL. Mark it
        // DIRECTONLY so untrusted schema (views, triggers) cannot reach it.
        db.config(VTabConfig::DirectOnly)?;

        let raw = args
            .first()
            .copied()
            .ok_or_else(|| Error::ModuleError("csv_file: missing file name argument".to_owned()))?;
        let filename = filename_arg(raw);
        if filename.is_empty() {
            return Err(Error::ModuleError(
                "csv_file: empty file name argument".to_owned(),
            ));
        }

        // A missing or unreadable file is reported at CREATE time instead of
        // silently producing an empty table: a typo in the path should fail
        // loudly rather than look like an empty CSV.
        let (text, parsed) = load_document(&filename, false)?;

        let header = header_names(&text, &parsed.header);
        let names = column_names(&header);

        let schema = CString::new(schema_sql(&names))
            .map_err(|_| Error::ModuleError("csv_file: header contains a NUL byte".to_owned()))?;
        // `Cow::Owned` keeps the schema alive for the duration of this call
        // without leaking it (`Box::leak` used to grow per connect); SQLite
        // copies the schema text during xConnect.
        Ok((
            Cow::Owned(schema),
            Self {
                base: ffi::sqlite3_vtab::default(),
                data: Arc::new(CsvData {
                    text,
                    fields: parsed.fields,
                    n_col: names.len(),
                }),
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        // A rowid equality is a point lookup: start the cursor there and stop
        // after that row, instead of stepping through every earlier row.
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
        let rows = self.data.row_count().max(1);
        info.set_estimated_cost(rows as f64);
        info.set_estimated_rows(i64::try_from(rows).unwrap_or(i64::MAX));
        Ok(true)
    }

    fn open(&self) -> Result<CsvFileCursor> {
        Ok(CsvFileCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            data: Arc::clone(&self.data),
            row: 0,
            end: 0,
        })
    }
}

/// A cursor over the parsed rows.
#[repr(C)]
struct CsvFileCursor {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab_cursor,
    /// Shared, immutable row storage.
    data: Arc<CsvData>,
    /// Index of the current row.
    row: usize,
    /// One past the last row this cursor may return (the table end, or the
    /// single row of a point lookup).
    end: usize,
}

/// `idxNum` for a forward full-table scan.
const PLAN_FULL_SCAN: c_int = 0;
/// `idxNum` for a `rowid = ?` point lookup.
const PLAN_SEEK: c_int = 1;
/// Column number SQLite reports for the rowid pseudo-column.
const ROWID_COLUMN: c_int = -1;

unsafe impl VTabCursor for CsvFileCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        self.row = 0;
        self.end = self.data.row_count();
        if idx_num == PLAN_SEEK {
            // Rowids are 1-based (`row + 1`), so rowid N is row N-1, and only
            // that row may be returned.
            let target = args
                .iter()
                .next()
                .and_then(|value| value.as_i64().ok())
                .and_then(|rowid| usize::try_from(rowid - 1).ok());
            match target {
                Some(target) if target < self.end => {
                    self.row = target;
                    self.end = target + 1;
                }
                _ => self.row = self.end,
            }
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.row += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.row >= self.end
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> Result<()> {
        let value = usize::try_from(i)
            .ok()
            .and_then(|col| self.data.field(self.row, col))
            .unwrap_or("");
        ctx.set_result(value)
    }

    fn rowid(&self) -> Result<i64> {
        Ok(i64::try_from(self.row.saturating_add(1)).unwrap_or(i64::MAX))
    }
}

impl CreateVTab for CsvFileTab {
    const KIND: VTabKind = VTabKind::Default;
}

// ---------------------------------------------------------------------------
// Parsing and naming helpers. Everything below this line only uses `std`, so
// it can be exercised on its own with a plain `rustc` harness.
// ---------------------------------------------------------------------------

/// Exact location of one decoded field inside the stored text.
///
/// Both ends are `u32`: the file is capped at 64 MiB and the decoded tail is
/// at most as large as the file, so offsets always fit comfortably.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    start: u32,
    end: u32,
}

impl Span {
    /// An empty field (reads as `""` at any valid offset).
    const EMPTY: Span = Span { start: 0, end: 0 };

    /// Record `start..end` as a span. Callers only pass offsets into text
    /// bounded by the 64 MiB file cap, so the cast cannot truncate.
    fn new(start: usize, end: usize) -> Span {
        Span {
            start: start as u32,
            end: end as u32,
        }
    }

    fn is_empty(self) -> bool {
        self.start == self.end
    }

    fn range(self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// Result of one parsing pass over a CSV document.
struct ParsedCsv {
    /// Spans of the header record (empty when the file has no record).
    header: Vec<Span>,
    /// Data fields, row-major and normalised to exactly `n_col` per row.
    fields: Vec<Span>,
    /// Decoded text of fields that are not a contiguous slice of the file.
    /// Its spans are absolute offsets assuming it is appended to the file.
    tail: String,
}

/// Borrow one decoded field from the stored text.
fn slice(text: &str, span: Span) -> &str {
    // Spans are built from the text itself; `get` only guards the invariant.
    text.get(span.range()).unwrap_or("")
}

/// One in every byte: the low bit used by the word-at-a-time zero detection.
const WORD_ONES: u64 = 0x0101_0101_0101_0101;
/// The high bit of every byte.
const WORD_HIGHS: u64 = 0x8080_8080_8080_8080;

/// High bits set for every byte of `word` that equals `needle`.
///
/// This is the classic SWAR zero-byte test applied to `word ^ needle`. Borrows
/// only ever propagate towards more significant bytes, so the lowest marked
/// byte is always a real match - which is exactly what the scanners below rely
/// on when they take the first match.
#[inline]
fn byte_match_mask(word: u64, needle: u8) -> u64 {
    let x = word ^ (WORD_ONES * u64::from(needle));
    x.wrapping_sub(WORD_ONES) & !x & WORD_HIGHS
}

/// First index at or after `from` whose byte is one of `needles`, or
/// `bytes.len()` when none is left.
///
/// Eight bytes are tested per step with [`byte_match_mask`]; a scalar loop
/// finishes the tail (and short inputs). All needles are ASCII, so a match is
/// always a UTF-8 character boundary.
#[inline]
fn scan_special<const N: usize>(bytes: &[u8], from: usize, needles: [u8; N]) -> usize {
    let mut i = from;
    // Short scalar lead-in: runs between separators are often a byte or two
    // (heavily quoted text), and those should not pay for a word load.
    let lead_end = (i + 4).min(bytes.len());
    while i < lead_end {
        if needles.contains(&bytes[i]) {
            return i;
        }
        i += 1;
    }
    while i + 8 <= bytes.len() {
        let mut chunk = [0u8; 8];
        chunk.copy_from_slice(&bytes[i..i + 8]);
        let word = u64::from_le_bytes(chunk);
        let mut mask = 0u64;
        for &needle in &needles {
            mask |= byte_match_mask(word, needle);
        }
        if mask != 0 {
            // Words are loaded little-endian, so the first byte in memory is
            // the least significant byte of the word on every platform.
            return i + (mask.trailing_zeros() as usize) / 8;
        }
        i += 8;
    }
    while i < bytes.len() && !needles.contains(&bytes[i]) {
        i += 1;
    }
    i
}

/// Accumulates decoded field text that cannot be represented as a range of
/// the file, appending it after the file text.
struct FieldSink<'a> {
    text: &'a str,
    /// Offset at which the tail is appended (the file length).
    base: usize,
    tail: String,
}

impl FieldSink<'_> {
    /// Record one field spanning `start..end` of the input.
    ///
    /// `quoted` is the original parser's "this field has been quoted" flag,
    /// `open` is the index just after the opening quote and, once `closed`,
    /// `close` is the index of the closing quote.
    fn push(
        &mut self,
        record: &mut Vec<Span>,
        start: usize,
        end: usize,
        quoted: bool,
        open: usize,
        closed: bool,
        close: usize,
    ) {
        if !quoted {
            record.push(Span::new(start, end));
            return;
        }
        let content_end = if closed { close } else { end };
        let content = &self.text[open..content_end];
        let remainder = if closed {
            &self.text[close + 1..end]
        } else {
            ""
        };
        if remainder.is_empty() && !content.contains('"') {
            // Common case: the decoded field is exactly the quoted section.
            record.push(Span::new(open, content_end));
            return;
        }
        // Escaped quotes and/or trailing text: decode once into the tail.
        let tail_start = self.tail.len();
        let mut rest = content;
        while let Some(pos) = rest.find('"') {
            self.tail.push_str(&rest[..pos]);
            self.tail.push('"');
            // Inside quotes every remaining quote is the first half of an
            // escaped `""`, so skipping two bytes stays on a char boundary.
            rest = rest.get(pos + 2..).unwrap_or("");
        }
        self.tail.push_str(rest);
        self.tail.push_str(remainder);
        record.push(Span::new(
            self.base + tail_start,
            self.base + self.tail.len(),
        ));
    }
}

/// Normalise one finished record into the flat field list.
///
/// The first record becomes the header and fixes the column count. Later
/// records are padded with empty fields or truncated to that width, exactly
/// like the old `resize` + `truncate` pair.
fn finish_record(
    record: &mut Vec<Span>,
    header: &mut Vec<Span>,
    header_done: &mut bool,
    n_col: &mut usize,
    fields: &mut Vec<Span>,
) {
    if !*header_done {
        header.extend_from_slice(record);
        record.clear();
        // No usable header (empty file or blank names): one generic column.
        *n_col = if header.iter().all(|span| span.is_empty()) {
            1
        } else {
            header.len()
        };
        *header_done = true;
        return;
    }
    let width = *n_col;
    let take = record.len().min(width);
    fields.extend_from_slice(&record[..take]);
    fields.resize(fields.len() + (width - take), Span::EMPTY);
    record.clear();
}

/// Parse one CSV document into exact field spans.
///
/// A single byte pass: separators are ASCII and runs between them are skipped
/// word-at-a-time. When `header_only` is set, parsing stops right after the
/// header record (all `csv_file_column_names` needs).
fn parse_document(text: &str, header_only: bool) -> ParsedCsv {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut sink = FieldSink {
        text,
        base: len,
        tail: String::new(),
    };
    let mut record: Vec<Span> = Vec::new();
    let mut header: Vec<Span> = Vec::new();
    let mut header_done = false;
    let mut n_col = 0usize;
    let mut fields: Vec<Span> = Vec::new();

    // A leading UTF-8 BOM is not part of the first field. It stays inside the
    // stored text so spans keep pointing into the untouched file contents.
    let mut i = text
        .strip_prefix('\u{feff}')
        .map_or(0, |rest| len - rest.len());
    let mut field_start = i;

    let mut quoted_field = false;
    let mut in_quotes = false;
    let mut open = 0usize;
    let mut closed = false;
    let mut close = 0usize;
    let mut field_len = 0usize;

    while i < len {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    // Escaped quote: it decodes to one quote.
                    field_len += 1;
                    i += 2;
                } else {
                    in_quotes = false;
                    closed = true;
                    close = i;
                    i += 1;
                }
            } else {
                let next = scan_special(bytes, i + 1, [b'"']);
                field_len += next - i;
                i = next;
            }
            continue;
        }
        match b {
            b'"' if field_len == 0 && !quoted_field => {
                // Opening quote at the start of the field.
                in_quotes = true;
                quoted_field = true;
                open = i + 1;
                i += 1;
            }
            b',' => {
                sink.push(
                    &mut record,
                    field_start,
                    i,
                    quoted_field,
                    open,
                    closed,
                    close,
                );
                quoted_field = false;
                closed = false;
                field_len = 0;
                i += 1;
                field_start = i;
            }
            b'\r' | b'\n' => {
                sink.push(
                    &mut record,
                    field_start,
                    i,
                    quoted_field,
                    open,
                    closed,
                    close,
                );
                // A blank line (a single empty unquoted field) is not a
                // record; `""` is a real one-field record.
                let blank = !quoted_field && record.len() == 1 && record[0].is_empty();
                if blank {
                    record.clear();
                } else {
                    finish_record(
                        &mut record,
                        &mut header,
                        &mut header_done,
                        &mut n_col,
                        &mut fields,
                    );
                    if header_only && header_done {
                        break;
                    }
                }
                quoted_field = false;
                closed = false;
                field_len = 0;
                i += 1;
                if b == b'\r' && bytes.get(i) == Some(&b'\n') {
                    i += 1;
                }
                field_start = i;
            }
            _ => {
                let next = scan_special(bytes, i + 1, [b'"', b',', b'\r', b'\n']);
                field_len += next - i;
                i = next;
            }
        }
    }
    if !record.is_empty() || field_len > 0 || quoted_field {
        sink.push(
            &mut record,
            field_start,
            len,
            quoted_field,
            open,
            closed,
            close,
        );
        finish_record(
            &mut record,
            &mut header,
            &mut header_done,
            &mut n_col,
            &mut fields,
        );
    }
    ParsedCsv {
        header,
        fields,
        tail: sink.tail,
    }
}

/// Read a CSV file and parse it, appending the decoded tail to the text.
fn load_document(filename: &str, header_only: bool) -> Result<(String, ParsedCsv)> {
    let mut text = read_text_file(filename)?;
    let parsed = parse_document(&text, header_only);
    // Tail spans were recorded as absolute offsets, so append it as-is.
    text.push_str(&parsed.tail);
    Ok((text, parsed))
}

/// Read `filename` as UTF-8 text, enforcing the 64 MiB cap.
///
/// Invalid UTF-8 sequences are replaced so a slightly malformed file still
/// yields usable rows. A UTF-8 BOM is left in the text; the parser skips it.
fn read_text_file(filename: &str) -> Result<String> {
    let path = Path::new(filename);
    let meta = fs::metadata(path).map_err(|err| {
        Error::ModuleError(format!("csv_file: cannot access '{filename}': {err}"))
    })?;
    if meta.len() > MAX_FILE_SIZE {
        return Err(Error::ModuleError(format!(
            "csv_file: '{filename}' is {} bytes, above the 64 MiB limit",
            meta.len()
        )));
    }
    let bytes = fs::read(path)
        .map_err(|err| Error::ModuleError(format!("csv_file: cannot read '{filename}': {err}")))?;
    // Re-check after reading in case the file grew since `metadata`.
    if bytes.len() as u64 > MAX_FILE_SIZE {
        return Err(Error::ModuleError(format!(
            "csv_file: '{filename}' is {} bytes, above the 64 MiB limit",
            bytes.len()
        )));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Decoded header fields.
fn header_names(text: &str, header: &[Span]) -> Vec<String> {
    header
        .iter()
        .map(|span| slice(text, *span).to_owned())
        .collect()
}

/// Column names of a CSV file, joined with `|`.
///
/// Uses the same header and de-duplication rules as the `csv_file` virtual
/// table, so the result always matches the table schema.
fn column_names_of(filename: &str) -> Result<String> {
    if filename.is_empty() {
        return Err(Error::ModuleError(
            "csv_file: empty file name argument".to_owned(),
        ));
    }
    let (text, parsed) = load_document(filename, true)?;
    let header = header_names(&text, &parsed.header);
    // `|` and `\` in a column name would make the joined list ambiguous, so
    // they are backslash-escaped (`a|b` -> `a\|b`, `a\b` -> `a\\b`).
    let names: Vec<String> = column_names(&header)
        .iter()
        .map(|name| name.replace('\\', "\\\\").replace('|', "\\|"))
        .collect();
    Ok(names.join("|"))
}

/// Extract the file name from one module argument.
///
/// SQLite hands module arguments over as raw SQL token text, so
/// `csv_file('data.csv')` arrives as `'data.csv'`. Both the bare form and
/// `filename = 'data.csv'` are accepted.
fn filename_arg(arg: &str) -> String {
    let arg = arg.trim();
    match arg.split_once('=') {
        Some((key, value)) if key.trim().eq_ignore_ascii_case("filename") => dequote(value.trim()),
        _ => dequote(arg),
    }
}

/// Remove SQL quoting from a string literal or quoted identifier.
///
/// Supports `'...'`, `"..."`, `` `...` `` and `[...]`, including the doubled
/// closing quote escape used by SQLite for the first three forms.
fn dequote(arg: &str) -> String {
    let arg = arg.trim();
    let Some(first) = arg.chars().next() else {
        return String::new();
    };
    let close = match first {
        '\'' => '\'',
        '"' => '"',
        '`' => '`',
        '[' => ']',
        _ => return arg.to_owned(),
    };
    if arg.len() < first.len_utf8() + close.len_utf8() || !arg.ends_with(close) {
        return arg.to_owned();
    }
    let inner = &arg[first.len_utf8()..arg.len() - close.len_utf8()];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == close && close != ']' && chars.peek() == Some(&close) {
            out.push(close);
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

/// Build `CREATE TABLE x("...", ...)` from the header names.
fn schema_sql(names: &[String]) -> String {
    let mut sql = String::from("CREATE TABLE x(");
    for (i, name) in names.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push('"');
        // A double quote inside an identifier is escaped by doubling it.
        sql.push_str(&name.replace('"', "\"\""));
        sql.push('"');
    }
    sql.push(')');
    sql
}

/// Turn the header record into unique, non-empty column names.
fn column_names(header: &[String]) -> Vec<String> {
    if header.iter().all(String::is_empty) {
        // No usable header (empty file or blank names): expose one generic
        // column instead of failing to create the table.
        return vec!["value".to_owned()];
    }
    let mut seen = std::collections::HashSet::with_capacity(header.len());
    let mut names = Vec::with_capacity(header.len());
    for (i, raw) in header.iter().enumerate() {
        let base = if raw.is_empty() {
            format!("column{}", i + 1)
        } else {
            raw.clone()
        };
        let mut name = base.clone();
        let mut suffix = 2;
        // SQLite compares column names case-insensitively and rejects
        // duplicates, so disambiguate them here.
        while !seen.insert(name.to_lowercase()) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        names.push(name);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Temporary CSV file that removes itself when the test ends, including
    /// on panic thanks to `Drop`.
    struct TempCsv(PathBuf);

    impl TempCsv {
        fn new(tag: &str, contents: &[u8]) -> Self {
            let mut path = std::env::temp_dir();
            path.push(format!(
                "sqlite_everything_csv_file_vtab_{}_{}.csv",
                tag,
                std::process::id()
            ));
            std::fs::write(&path, contents).expect("write temporary CSV file");
            Self(path)
        }

        /// The path as a SQL string literal (quotes doubled).
        fn sql_literal(&self) -> String {
            format!("'{}'", self.0.to_string_lossy().replace('\'', "''"))
        }
    }

    impl Drop for TempCsv {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn open_db() -> Connection {
        let db = Connection::open_in_memory().expect("open in-memory database");
        register(&db).expect("register csv_file module");
        db
    }

    fn create_table(db: &Connection, file: &TempCsv) -> Result<()> {
        db.execute_batch(&format!(
            "CREATE VIRTUAL TABLE t USING csv_file({})",
            file.sql_literal()
        ))
    }

    fn rows(db: &Connection, sql: &str, n_col: usize) -> Result<Vec<Vec<String>>> {
        let mut stmt = db.prepare(sql)?;
        let mapped = stmt.query_map([], |row| {
            (0..n_col)
                .map(|i| row.get::<_, String>(i))
                .collect::<Result<Vec<_>>>()
        })?;
        mapped.collect()
    }

    #[test]
    fn reads_header_and_rows() -> Result<()> {
        // UTF-8 BOM + CRLF line endings.
        let file = TempCsv::new("basic", b"\xef\xbb\xbfname,age\r\nAlice,30\r\nBob,41\r\n");
        let db = open_db();
        create_table(&db, &file)?;

        let stmt = db.prepare("SELECT * FROM t")?;
        let names: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
        assert_eq!(names, ["name", "age"]);

        assert_eq!(
            rows(&db, "SELECT * FROM t", 2)?,
            vec![
                vec!["Alice".to_owned(), "30".to_owned()],
                vec!["Bob".to_owned(), "41".to_owned()],
            ]
        );
        Ok(())
    }

    #[test]
    fn parses_rfc4180_quoting() -> Result<()> {
        let file = TempCsv::new(
            "quotes",
            b"a,b\r\n\"x,y\",\"he said \"\"hi\"\"\"\r\n\"multi\nline\",z\r\n",
        );
        let db = open_db();
        create_table(&db, &file)?;
        assert_eq!(
            rows(&db, "SELECT a, b FROM t", 2)?,
            vec![
                vec!["x,y".to_owned(), "he said \"hi\"".to_owned()],
                vec!["multi\nline".to_owned(), "z".to_owned()],
            ]
        );
        Ok(())
    }

    #[test]
    fn pads_and_truncates_to_header_width() -> Result<()> {
        let file = TempCsv::new("ragged", b"a,b,c\n1,2\n1,2,3,4\n");
        let db = open_db();
        create_table(&db, &file)?;
        assert_eq!(
            rows(&db, "SELECT * FROM t", 3)?,
            vec![
                vec!["1".to_owned(), "2".to_owned(), String::new()],
                vec!["1".to_owned(), "2".to_owned(), "3".to_owned()],
            ]
        );
        Ok(())
    }

    #[test]
    fn escapes_quotes_in_header() -> Result<()> {
        let file = TempCsv::new("header_quote", b"\"he\"\"llo\",x\n1,2\n");
        let db = open_db();
        create_table(&db, &file)?;
        let stmt = db.prepare("SELECT * FROM t")?;
        let names: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
        assert_eq!(names, ["he\"llo", "x"]);
        Ok(())
    }

    #[test]
    fn empty_file_falls_back_to_value_column() -> Result<()> {
        let file = TempCsv::new("empty", b"");
        let db = open_db();
        create_table(&db, &file)?;
        let stmt = db.prepare("SELECT * FROM t")?;
        let names: Vec<String> = stmt.column_names().into_iter().map(str::to_owned).collect();
        assert_eq!(names, ["value"]);
        let count: i64 = db.query_row("SELECT count(*) FROM t", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn missing_file_is_an_error() {
        let db = open_db();
        let path = std::env::temp_dir().join(format!(
            "sqlite_everything_csv_file_vtab_missing_{}.csv",
            std::process::id()
        ));
        // A stale file from an earlier run must not satisfy the path.
        let _ = std::fs::remove_file(&path);
        let literal = format!("'{}'", path.to_string_lossy().replace('\'', "''"));
        let err = db
            .execute_batch(&format!("CREATE VIRTUAL TABLE t USING csv_file({literal})"))
            .expect_err("creating a table over a missing file must fail");
        let message = err.to_string();
        assert!(message.contains("csv_file"), "unexpected error: {message}");
    }

    #[test]
    fn column_names_scalar_matches_table_schema() -> Result<()> {
        let file = TempCsv::new("scalar_names", b"a,b,a,,A\n1,2,3,4,5\n");
        let db = open_db();
        create_table(&db, &file)?;
        let expected: Vec<String> = db
            .prepare("SELECT * FROM t")?
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let literal = file.sql_literal();
        let scalar: String = db.query_row(
            &format!("SELECT csv_file_column_names({literal})"),
            [],
            |row| row.get(0),
        )?;
        assert_eq!(scalar, expected.join("|"));
        // `A` collides with `a` (case-insensitive), and `A_2` again with the
        // already used `a_2`, so the last column ends up as `A_3`.
        assert_eq!(scalar, "a|b|a_2|column4|A_3");
        Ok(())
    }
}
