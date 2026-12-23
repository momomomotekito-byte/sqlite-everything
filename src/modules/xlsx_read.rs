//! XLSX (SpreadsheetML) readers.
//!
//! An `.xlsx` file is a ZIP archive of XML parts. This module reads the
//! workbook part (`xl/workbook.xml`), its relationships
//! (`xl/_rels/workbook.xml.rels`), the worksheet parts
//! (`xl/worksheets/sheetN.xml`) and the shared string table
//! (`xl/sharedStrings.xml`) straight from an in-memory BLOB with a small tag
//! scanner instead of a full XML parser.
//!
//! Conventions shared by every function:
//! - The file is the first argument: a BLOB (TEXT is accepted and treated as
//!   raw bytes). SQL NULL yields NULL.
//! - Malformed ZIP or XML input, a missing entry, a missing sheet or a
//!   missing cell yields NULL. No input can make these functions panic.
//! - Archives are capped at 10,000 entries and every decompressed entry at
//!   64 MiB, so a tiny "zip bomb" cannot exhaust memory.
//! - Cell values are returned as TEXT: shared and inline strings are
//!   resolved, numbers keep the exact text written in the file, boolean
//!   cells become `TRUE`/`FALSE`, error cells keep their error text
//!   (`#DIV/0!`), and dates are NOT converted by `xlsx_get` (a date cell
//!   stays numeric, or keeps its ISO text when the cell type is `d`). Use
//!   `xlsx_cell_date` to turn a date-formatted serial number into ISO text.
//! - `xlsx_dimensions` returns `rows:cols`, the 1-based bottom-right corner
//!   of the used range: taken from `<dimension ref>` when present, from the
//!   largest cell otherwise. `A1:C10` gives `10:3`, an empty sheet `0:0`.
//! - `xlsx_row` joins column A up to the row's last cell with `|`; gaps are
//!   empty strings. It returns NULL when the row has no cells.
//! - `xlsx_to_json` returns an array of arrays: one array per non-empty
//!   row, in ascending row order, padded with empty strings up to that
//!   row's last cell. Every value is a JSON string. An empty sheet is `[]`.
//! - `xlsx_is_xlsx` returns 1 when the ZIP contains `xl/workbook.xml`, 0 for
//!   a readable ZIP without it, and NULL for non-ZIP input.
//! - `xlsx_cell_date` resolves the number format of a cell through
//!   `xl/styles.xml` and converts its Excel serial number to ISO text:
//!   `YYYY-MM-DD` for a date format, `HH:MM:SS` (with `.mmm` when needed) for
//!   a time format, and `YYYY-MM-DD HH:MM:SS` when the format has both. Cells
//!   stored as ISO text (`t="d"`) are returned as written. NULL when the cell
//!   is missing or is not date-formatted. The 1900 date system (including
//!   Excel's 1900 leap-year quirk) and the 1904 system
//!   (`<workbookPr date1904="1"/>`) are both handled.
//! - `xlsx_formula` returns the `<f>` expression of a cell, NULL without one.
//!   Shared formulas (`t="shared"`) are expanded: a member of the group
//!   without its own text gets the master formula with its relative
//!   references shifted to the cell's position.
//! - `xlsx_merged_cells` returns the merged ranges of a sheet, normalized and
//!   joined with `|` (`A1:B2|C3:D4`); a sheet without merges gives `""`.
//! - `xlsx_cell_type` returns the stored type of a cell: `n`, `s`,
//!   `inlineStr`, `str`, `b`, `e` or `d`.
//! - Cells outside Excel's limits (1,048,576 rows, 16,384 columns) are
//!   ignored.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use rusqlite::{functions::Context, types::Value};
use zip::ZipArchive;

use crate::util::{flags, int, s};

/// Upper bound for the decompressed size of a single entry (64 MiB).
const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;

/// Upper bound for the number of entries in an archive.
const MAX_ENTRIES: usize = 10_000;

/// Excel's row limit; larger rows are ignored.
const MAX_ROWS: u32 = 1_048_576;

/// Excel's column limit; larger columns are ignored.
const MAX_COLS: u32 = 16_384;

const WORKBOOK: &str = "xl/workbook.xml";
const WORKBOOK_RELS: &str = "xl/_rels/workbook.xml.rels";
const SHARED_STRINGS: &str = "xl/sharedStrings.xml";
const STYLES: &str = "xl/styles.xml";

/// Archive reader over an owned in-memory buffer.
type MemArchive = ZipArchive<Cursor<Vec<u8>>>;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("xlsx_sheets", 1, flags(), |ctx| {
        Ok(match blob_arg(ctx, 0)? {
            Some(bytes) => sheets_names(bytes),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_sheet_names_count", 1, flags(), |ctx| {
        Ok(match blob_arg(ctx, 0)? {
            Some(bytes) => sheet_names_count(bytes),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_dimensions", 1, flags(), |ctx| {
        Ok(match blob_arg(ctx, 0)? {
            Some(bytes) => dimensions(bytes),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_get", 3, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let reference = s(ctx, 2)?;
        Ok(match bytes {
            Some(bytes) => get_cell(bytes, &sheet, &reference),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_row", 3, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let row = int(ctx, 2)?;
        Ok(match bytes {
            Some(bytes) => u32::try_from(row)
                .ok()
                .and_then(|row| row_value(bytes, &sheet, row)),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_cell_ref", 4, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let row = int(ctx, 2)?;
        let col = int(ctx, 3)?;
        Ok(match bytes {
            Some(bytes) => match (u32::try_from(row).ok(), u32::try_from(col).ok()) {
                (Some(row), Some(col)) => cell_ref_value(bytes, &sheet, row, col),
                _ => None,
            },
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_shared_strings", 1, flags(), |ctx| {
        Ok(match blob_arg(ctx, 0)? {
            Some(bytes) => shared_strings_text(bytes),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_to_json", 2, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        Ok(match bytes {
            Some(bytes) => sheet_json(bytes, &sheet),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_is_xlsx", 1, flags(), |ctx| {
        Ok(match blob_arg(ctx, 0)? {
            Some(bytes) => is_xlsx(bytes),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_cell_date", 3, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let reference = s(ctx, 2)?;
        Ok(match bytes {
            Some(bytes) => cell_date(bytes, &sheet, &reference),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_cell_type", 3, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let reference = s(ctx, 2)?;
        Ok(match bytes {
            Some(bytes) => cell_type(bytes, &sheet, &reference),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_formula", 3, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        let reference = s(ctx, 2)?;
        Ok(match bytes {
            Some(bytes) => cell_formula(bytes, &sheet, &reference),
            None => None,
        })
    })?;
    db.create_scalar_function("xlsx_merged_cells", 2, flags(), |ctx| {
        let bytes = blob_arg(ctx, 0)?;
        let sheet = s(ctx, 1)?;
        Ok(match bytes {
            Some(bytes) => merged_cells_text(bytes, &sheet),
            None => None,
        })
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

/// BLOB (or TEXT, as raw bytes) argument. SQL NULL yields `None`, which the
/// callers turn into a NULL result.
fn blob_arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<Vec<u8>>> {
    match ctx.get::<Value>(i)? {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text.into_bytes())),
        Value::Blob(bytes) => Ok(Some(bytes)),
        other => Err(crate::util::err(&format!(
            "expected a text or blob argument, got {}",
            type_name(&other)
        ))),
    }
}

// ---------------------------------------------------------------------------
// archive helpers
// ---------------------------------------------------------------------------

/// Parses the archive and enforces the entry-count limit.
fn open_archive(bytes: Vec<u8>) -> Option<MemArchive> {
    match ZipArchive::new(Cursor::new(bytes)) {
        Ok(archive) if archive.len() <= MAX_ENTRIES => Some(archive),
        _ => None,
    }
}

/// Opens the archive and requires the workbook part, i.e. a real xlsx.
fn open_xlsx(bytes: Vec<u8>) -> Option<MemArchive> {
    let archive = open_archive(bytes)?;
    if archive.index_for_name(WORKBOOK).is_some() {
        Some(archive)
    } else {
        None
    }
}

/// Reads one entry, capped so that a lie about the size cannot exhaust
/// memory.
fn entry_bytes(archive: &mut MemArchive, name: &str) -> Option<Vec<u8>> {
    let file = archive.by_name(name).ok()?;
    if file.size() > MAX_ENTRY_BYTES as u64 {
        return None;
    }
    let mut out = Vec::new();
    let mut limited = file.take(MAX_ENTRY_BYTES as u64 + 1);
    if limited.read_to_end(&mut out).is_err() || out.len() > MAX_ENTRY_BYTES {
        return None;
    }
    Some(out)
}

/// Reads one XML entry as text.
fn entry_text(archive: &mut MemArchive, name: &str) -> Option<String> {
    decode_xml(entry_bytes(archive, name)?)
}

/// Decodes an XML part: UTF-8 (with or without BOM) or UTF-16 with a BOM.
fn decode_xml(bytes: Vec<u8>) -> Option<String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(bytes.get(3..)?.to_vec()).ok();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return utf16_to_string(bytes.get(2..)?, true);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return utf16_to_string(bytes.get(2..)?, false);
    }
    String::from_utf8(bytes).ok()
}

fn utf16_to_string(bytes: &[u8], little_endian: bool) -> Option<String> {
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            let arr: [u8; 2] = pair.try_into().unwrap_or([0, 0]);
            if little_endian {
                u16::from_le_bytes(arr)
            } else {
                u16::from_be_bytes(arr)
            }
        })
        .collect();
    String::from_utf16(&units).ok()
}

// ---------------------------------------------------------------------------
// workbook helpers
// ---------------------------------------------------------------------------

/// One `<sheet>` entry of the workbook part.
struct WorkbookSheet {
    name: String,
    /// The `r:id` relationship pointing at the worksheet part.
    rel_id: Option<String>,
}

fn workbook_sheets(archive: &mut MemArchive) -> Option<Vec<WorkbookSheet>> {
    let xml = entry_text(archive, WORKBOOK)?;
    parse_workbook(&xml)
}

/// Collects the `<sheet>` elements in document order. Returns `None` when the
/// document has no `<workbook>` root, i.e. it is not a workbook part.
fn parse_workbook(xml: &str) -> Option<Vec<WorkbookSheet>> {
    let mut sheets = Vec::new();
    let mut root_seen = false;
    let mut pos = 0usize;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if tag.closing {
            continue;
        }
        if tag.name == "workbook" || tag.name.ends_with(":workbook") {
            root_seen = true;
        }
        if tag.name == "sheet" {
            if let Some(name) = tag.attr("name") {
                sheets.push(WorkbookSheet {
                    name: name.to_string(),
                    rel_id: tag.attr("r:id").map(str::to_string),
                });
            }
        }
    }
    if root_seen {
        Some(sheets)
    } else {
        None
    }
}

/// `Id -> Target` pairs of a relationships part.
fn parse_relationships(xml: &str) -> Vec<(String, String)> {
    let mut rels = Vec::new();
    let mut pos = 0usize;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if tag.closing || tag.name != "Relationship" || tag.attr("TargetMode") == Some("External") {
            continue;
        }
        if let (Some(id), Some(target)) = (tag.attr("Id"), tag.attr("Target")) {
            rels.push((id.to_string(), target.to_string()));
        }
    }
    rels
}

/// Turns a relationship target into an archive path. Targets are relative to
/// the `xl/` directory of the workbook part.
fn resolve_target(target: &str) -> String {
    let normalized = target.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    if trimmed.starts_with("xl/") {
        trimmed.to_string()
    } else {
        format!("xl/{trimmed}")
    }
}

/// Archive path of a worksheet by sheet name: the workbook relationship when
/// it exists, `xl/worksheets/sheetN.xml` (N = position) otherwise.
fn sheet_path(archive: &mut MemArchive, sheet: &str) -> Option<String> {
    let sheets = workbook_sheets(archive)?;
    let index = sheets
        .iter()
        .position(|entry| entry.name.as_str() == sheet)?;
    if let Some(rel_id) = sheets.get(index).and_then(|entry| entry.rel_id.as_deref()) {
        if let Some(rels) = entry_text(archive, WORKBOOK_RELS) {
            if let Some(target) = parse_relationships(&rels)
                .into_iter()
                .find(|(id, _)| id.as_str() == rel_id)
                .map(|(_, target)| target)
            {
                let path = resolve_target(&target);
                if archive.index_for_name(&path).is_some() {
                    return Some(path);
                }
            }
        }
    }
    let fallback = format!("xl/worksheets/sheet{}.xml", index + 1);
    if archive.index_for_name(&fallback).is_some() {
        Some(fallback)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// worksheet parsing
// ---------------------------------------------------------------------------

/// A `<c>` element being read.
#[derive(Default)]
struct Pending {
    row: u32,
    col: u32,
    /// The `t` attribute ("n" when absent).
    kind: String,
    /// The `s` attribute: index into the style table's `cellXfs`.
    style: u32,
    /// Raw text of `<v>`.
    value: Option<String>,
    value_start: Option<usize>,
    /// Concatenated `<t>` text of an inline string.
    inline: String,
    in_is: bool,
    text_start: Option<usize>,
    /// Formula text of `<f>` as written.
    formula: Option<String>,
    formula_start: Option<usize>,
    /// `si` of a shared formula (`<f t="shared" si="..."/>`).
    shared_formula: Option<u32>,
}

impl Pending {
    /// Text value of the cell. Shared strings are looked up, inline strings
    /// and booleans are rendered, and every other type keeps the stored text.
    fn resolve(&self, shared: &[String]) -> String {
        match self.kind.as_str() {
            "s" => self
                .value
                .as_deref()
                .and_then(|raw| raw.trim().parse::<usize>().ok())
                .and_then(|index| shared.get(index).cloned())
                .unwrap_or_default(),
            "inlineStr" => self.inline.clone(),
            "b" => match self.value.as_deref().map(str::trim) {
                Some("1") | Some("true") | Some("TRUE") => "TRUE".to_string(),
                Some("0") | Some("false") | Some("FALSE") => "FALSE".to_string(),
                Some(other) => other.to_string(),
                None => String::new(),
            },
            // "str" (formula result), "e" (error), "d" (ISO date), "n" and
            // unknown types all carry their final text in <v>.
            _ => match &self.value {
                Some(value) => value.clone(),
                None => self.inline.clone(),
            },
        }
    }

    /// Materializes the cell: resolved text plus the metadata the date,
    /// formula and type readers need.
    fn into_cell(self, shared: &[String]) -> Cell {
        let value = self.resolve(shared);
        Cell {
            value,
            kind: self.kind,
            style: self.style,
            formula: self.formula,
            shared_formula: self.shared_formula,
        }
    }
}

/// One worksheet cell: its text value and the metadata needed by the
/// date/formula/type readers.
#[derive(Default, Clone)]
struct Cell {
    /// Resolved text value (what `xlsx_get` returns).
    value: String,
    /// The stored cell type (`n` when the `t` attribute is absent).
    kind: String,
    /// The `s` attribute: index into the style table's `cellXfs`.
    style: u32,
    /// Formula text, already expanded for shared formulas.
    formula: Option<String>,
    /// `si` of a shared formula group this cell belongs to.
    shared_formula: Option<u32>,
}

/// Cells of one worksheet plus its declared dimension and merged ranges.
#[derive(Default)]
struct SheetData {
    cells: BTreeMap<(u32, u32), Cell>,
    merged: Vec<String>,
    dimension: Option<(u32, u32)>,
    max_row: u32,
    max_col: u32,
}

impl SheetData {
    fn insert(&mut self, row: u32, col: u32, cell: Cell) {
        if row == 0 || col == 0 || row > MAX_ROWS || col > MAX_COLS {
            return;
        }
        self.max_row = self.max_row.max(row);
        self.max_col = self.max_col.max(col);
        self.cells.insert((row, col), cell);
    }

    /// Bottom-right corner of the used range.
    fn corner(&self) -> (u32, u32) {
        match self.dimension {
            Some((row, col)) => (row, col),
            None => (self.max_row, self.max_col),
        }
    }

    /// `v1|v2|...` from column A to the row's last cell, NULL without cells.
    fn row(&self, row: u32) -> Option<String> {
        if row == 0 {
            return None;
        }
        // The map is ordered by (row, column), so one range visit reads only
        // this row instead of scanning every cell of the sheet.
        let mut values: Vec<String> = Vec::new();
        for (&(_, col), cell) in self.cells.range((row, 1)..=(row, MAX_COLS)) {
            let index = match (col as usize).checked_sub(1) {
                Some(index) => index,
                None => continue,
            };
            while values.len() < index {
                values.push(String::new());
            }
            values.push(cell.value.clone());
        }
        if values.is_empty() {
            None
        } else {
            Some(values.join("|"))
        }
    }

    /// JSON array of arrays; see the module docs for the exact shape.
    fn to_json(&self) -> String {
        let mut rows: Vec<String> = Vec::new();
        let mut current: Option<u32> = None;
        let mut cells: Vec<(u32, &str)> = Vec::new();
        for (&(row, col), cell) in &self.cells {
            if current != Some(row) {
                if !cells.is_empty() {
                    rows.push(render_json_row(&cells));
                    cells.clear();
                }
                current = Some(row);
            }
            cells.push((col, cell.value.as_str()));
        }
        if !cells.is_empty() {
            rows.push(render_json_row(&cells));
        }
        format!("[{}]", rows.join(","))
    }
}

fn load_sheet(archive: &mut MemArchive, sheet: &str) -> Option<SheetData> {
    let path = sheet_path(archive, sheet)?;
    let xml = entry_text(archive, &path)?;
    let shared = shared_table(archive);
    parse_sheet(&xml, &shared)
}

/// Shared string table of the archive (empty when the part is absent).
fn shared_table(archive: &mut MemArchive) -> Vec<String> {
    entry_text(archive, SHARED_STRINGS)
        .and_then(|xml| parse_shared_strings(&xml))
        .unwrap_or_default()
}

/// Parses a worksheet part. Returns `None` when the document has no
/// `<worksheet>` root.
fn parse_sheet(xml: &str, shared: &[String]) -> Option<SheetData> {
    let mut data = SheetData::default();
    let mut root_seen = false;
    let mut pos = 0usize;
    let mut current_row = 0u32;
    let mut next_col = 1u32;
    let mut pending: Option<Pending> = None;

    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if !tag.closing && (tag.name == "worksheet" || tag.name.ends_with(":worksheet")) {
            root_seen = true;
        }
        if tag.closing {
            match tag.name {
                "c" => {
                    if let Some(cell) = pending.take() {
                        data.insert(cell.row, cell.col, cell.into_cell(shared));
                    }
                }
                "f" => {
                    if let Some(cell) = pending.as_mut() {
                        if let Some(start) = cell.formula_start.take() {
                            if let Some(raw) = xml.get(start..tag.start) {
                                cell.formula = Some(unescape(raw));
                            }
                        }
                    }
                }
                "v" => {
                    if let Some(cell) = pending.as_mut() {
                        if let Some(start) = cell.value_start.take() {
                            if let Some(raw) = xml.get(start..tag.start) {
                                cell.value = Some(unescape(raw));
                            }
                        }
                    }
                }
                "t" => {
                    if let Some(cell) = pending.as_mut() {
                        if let Some(start) = cell.text_start.take() {
                            if let Some(raw) = xml.get(start..tag.start) {
                                cell.inline.push_str(&unescape(raw));
                            }
                        }
                    }
                }
                "is" => {
                    if let Some(cell) = pending.as_mut() {
                        cell.in_is = false;
                        cell.text_start = None;
                    }
                }
                _ => {}
            }
            continue;
        }
        match tag.name {
            "dimension" => {
                if let Some(reference) = tag.attr("ref") {
                    if let Some(corner) = dimension_corner(reference) {
                        data.dimension = Some(corner);
                    }
                }
            }
            "row" => {
                current_row = match tag.attr("r").and_then(|raw| raw.parse::<u32>().ok()) {
                    Some(row) => row,
                    None => current_row.saturating_add(1).max(1),
                };
                next_col = 1;
            }
            "c" => {
                let (row, col) = tag
                    .attr("r")
                    .and_then(parse_ref)
                    .unwrap_or((current_row.max(1), next_col.max(1)));
                next_col = col.saturating_add(1);
                let cell = Pending {
                    row,
                    col,
                    kind: tag.attr("t").unwrap_or("n").to_string(),
                    style: tag.attr("s").and_then(parse_u32).unwrap_or(0),
                    ..Pending::default()
                };
                if tag.self_closing {
                    data.insert(cell.row, cell.col, cell.into_cell(shared));
                } else {
                    pending = Some(cell);
                }
            }
            "f" => {
                if let Some(cell) = pending.as_mut() {
                    if !tag.self_closing {
                        cell.formula_start = Some(tag.end);
                    }
                    if tag.attr("t") == Some("shared") {
                        cell.shared_formula = tag.attr("si").and_then(parse_u32);
                    }
                }
            }
            name if local_name(name) == "mergeCell" => {
                if let Some(reference) = tag.attr("ref").and_then(normalize_range) {
                    data.merged.push(reference);
                }
            }
            "v" => {
                if let Some(cell) = pending.as_mut() {
                    cell.value_start = Some(tag.end);
                }
            }
            "is" => {
                if let Some(cell) = pending.as_mut() {
                    cell.in_is = true;
                }
            }
            "t" => {
                if let Some(cell) = pending.as_mut() {
                    if cell.in_is && !tag.self_closing {
                        cell.text_start = Some(tag.end);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(cell) = pending.take() {
        data.insert(cell.row, cell.col, cell.into_cell(shared));
    }
    resolve_shared_formulas(&mut data);
    if root_seen {
        Some(data)
    } else {
        None
    }
}

/// Bottom-right corner of a `<dimension ref="A1:C3">` reference.
fn dimension_corner(reference: &str) -> Option<(u32, u32)> {
    parse_ref(reference.rsplit(':').next()?.trim())
}

/// `A1` for `(1, 1)`; the inverse of [`parse_ref`].
fn cell_name((row, col): (u32, u32)) -> String {
    format!("{}{}", column_letters(col), row)
}

/// Normalizes a range reference (`a1:b2` -> `A1:B2`). A single reference
/// stays single (`A1`); unparseable parts yield `None`.
fn normalize_range(reference: &str) -> Option<String> {
    let reference = reference.trim();
    match reference.split_once(':') {
        Some((start, end)) => Some(format!(
            "{}:{}",
            cell_name(parse_ref(start.trim())?),
            cell_name(parse_ref(end.trim())?)
        )),
        None => Some(cell_name(parse_ref(reference)?)),
    }
}

/// Expands shared formulas: the first cell of a `t="shared"` group that
/// carries the formula text is the master, and every other member gets the
/// master formula with its relative references shifted to its own position.
fn resolve_shared_formulas(data: &mut SheetData) {
    let mut masters: BTreeMap<u32, (u32, u32, String)> = BTreeMap::new();
    for (&(row, col), cell) in &data.cells {
        if let (Some(si), Some(text)) = (cell.shared_formula, cell.formula.as_deref()) {
            if !text.is_empty() {
                masters.entry(si).or_insert((row, col, text.to_string()));
            }
        }
    }
    if masters.is_empty() {
        return;
    }
    for (&(row, col), cell) in data.cells.iter_mut() {
        let si = match cell.shared_formula {
            Some(si) => si,
            None => continue,
        };
        if cell.formula.as_deref().map_or(true, str::is_empty) {
            if let Some((base_row, base_col, master)) = masters.get(&si) {
                cell.formula = Some(translate_formula(
                    master,
                    i64::from(*base_row),
                    i64::from(*base_col),
                    i64::from(row),
                    i64::from(col),
                ));
            }
        }
    }
}

/// Shifts the relative A1-style references of `formula` from the master cell
/// `(base_row, base_col)` to `(row, col)`. Absolute parts (`$A$1`), sheet
/// names, string literals and function names are left alone.
fn translate_formula(formula: &str, base_row: i64, base_col: i64, row: i64, col: i64) -> String {
    let dr = row - base_row;
    let dc = col - base_col;
    if dr == 0 && dc == 0 {
        return formula.to_string();
    }
    let mut out = String::with_capacity(formula.len());
    let mut index = 0usize;
    let mut in_string = false;
    let mut in_sheet = false;
    let mut previous: Option<char> = None;
    while index < formula.len() {
        let rest = match formula.get(index..) {
            Some(rest) => rest,
            None => break,
        };
        let c = match rest.chars().next() {
            Some(c) => c,
            None => break,
        };
        match c {
            '"' if !in_sheet => {
                in_string = !in_string;
                out.push(c);
                index += 1;
                previous = Some(c);
                continue;
            }
            '\'' if !in_string => {
                in_sheet = !in_sheet;
                out.push(c);
                index += 1;
                previous = Some(c);
                continue;
            }
            _ => {}
        }
        if !in_string
            && !in_sheet
            && (c == '$' || c.is_ascii_alphabetic())
            && !is_ident_char(previous)
        {
            if let Some((consumed, shifted)) = shift_reference(rest, dr, dc) {
                out.push_str(&shifted);
                previous = rest.get(..consumed).and_then(|text| text.chars().last());
                index += consumed;
                continue;
            }
        }
        out.push(c);
        index += c.len_utf8();
        previous = Some(c);
    }
    out
}

/// True for characters that continue an identifier, so that a reference is
/// only recognized at a token boundary (`LOG10` is not `L` + `OG10`).
fn is_ident_char(c: Option<char>) -> bool {
    match c {
        Some(c) => c.is_ascii_alphanumeric() || c == '_' || c == '.',
        None => false,
    }
}

/// Parses one A1-style reference at the start of `text` and shifts its
/// relative parts. Returns the number of bytes consumed and the new text.
fn shift_reference(text: &str, dr: i64, dc: i64) -> Option<(usize, String)> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let col_absolute = bytes.get(i) == Some(&b'$');
    if col_absolute {
        i += 1;
    }
    let letters_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    let letters = text.get(letters_start..i)?;
    if letters.is_empty() || letters.len() > 3 {
        return None;
    }
    let row_absolute = bytes.get(i) == Some(&b'$');
    if row_absolute {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    let digits = text.get(digits_start..i)?;
    // Boundaries: not part of a longer identifier, not a function name, and
    // not a sheet name (`S1!A1`).
    match bytes.get(i) {
        Some(&next) if next.is_ascii_alphanumeric() || next == b'_' || next == b'.' => return None,
        Some(&b'(') | Some(&b'!') => return None,
        _ => {}
    }
    let mut col: u32 = 0;
    for b in letters.bytes() {
        col = col
            .checked_mul(26)?
            .checked_add(u32::from(b.to_ascii_uppercase() - b'A' + 1))?;
    }
    let row: u32 = digits.parse().ok()?;
    if col == 0 || row == 0 {
        return None;
    }
    let new_col = if col_absolute {
        i64::from(col)
    } else {
        i64::from(col) + dc
    };
    let new_row = if row_absolute {
        i64::from(row)
    } else {
        i64::from(row) + dr
    };
    if new_col < 1 || new_row < 1 || new_col > i64::from(MAX_COLS) || new_row > i64::from(MAX_ROWS)
    {
        return None;
    }
    let mut shifted = String::new();
    if col_absolute {
        shifted.push('$');
    }
    shifted.push_str(&column_letters(new_col as u32));
    if row_absolute {
        shifted.push('$');
    }
    shifted.push_str(&new_row.to_string());
    Some((i, shifted))
}

/// Shared strings of a `<sst>` document. Phonetic runs (`<rPh>`) are skipped;
/// rich-text runs (`<r>`) are concatenated. Returns `None` without an `<sst>`
/// root.
fn parse_shared_strings(xml: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut root_seen = false;
    let mut current: Option<String> = None;
    let mut text_start: Option<usize> = None;
    let mut phonetic_depth = 0usize;
    let mut pos = 0usize;

    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if tag.closing {
            match tag.name {
                "si" => {
                    if let Some(item) = current.take() {
                        out.push(item);
                    }
                    phonetic_depth = 0;
                    text_start = None;
                }
                "rPh" => phonetic_depth = phonetic_depth.saturating_sub(1),
                "t" => {
                    if let Some(start) = text_start.take() {
                        if let (Some(item), Some(raw)) =
                            (current.as_mut(), xml.get(start..tag.start))
                        {
                            item.push_str(&unescape(raw));
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if tag.name == "sst" || tag.name.ends_with(":sst") {
            root_seen = true;
        }
        match tag.name {
            "si" => current = Some(String::new()),
            "rPh" => phonetic_depth += 1,
            "t" if phonetic_depth == 0 && !tag.self_closing => text_start = Some(tag.end),
            _ => {}
        }
    }
    if root_seen {
        Some(out)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// SQL function bodies
// ---------------------------------------------------------------------------

fn sheets_names(bytes: Vec<u8>) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    let sheets = workbook_sheets(&mut archive)?;
    let names: Vec<&str> = sheets.iter().map(|sheet| sheet.name.as_str()).collect();
    Some(names.join("|"))
}

fn sheet_names_count(bytes: Vec<u8>) -> Option<i64> {
    let mut archive = open_xlsx(bytes)?;
    let sheets = workbook_sheets(&mut archive)?;
    i64::try_from(sheets.len()).ok()
}

fn dimensions(bytes: Vec<u8>) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    let sheets = workbook_sheets(&mut archive)?;
    let first = sheets.first()?;
    let path = sheet_path(&mut archive, first.name.as_str())?;
    let xml = entry_text(&mut archive, &path)?;
    let shared = shared_table(&mut archive);
    let data = parse_sheet(&xml, &shared)?;
    let (rows, cols) = data.corner();
    Some(format!("{rows}:{cols}"))
}

fn get_cell(bytes: Vec<u8>, sheet: &str, reference: &str) -> Option<String> {
    let (row, col) = parse_ref(reference)?;
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    data.cells.get(&(row, col)).map(|cell| cell.value.clone())
}

fn row_value(bytes: Vec<u8>, sheet: &str, row: u32) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    data.row(row)
}

fn cell_ref_value(bytes: Vec<u8>, sheet: &str, row: u32, col: u32) -> Option<String> {
    if row == 0 || col == 0 {
        return None;
    }
    let reference = format!("{}{}", column_letters(col), row);
    get_cell(bytes, sheet, &reference)
}

fn sheet_json(bytes: Vec<u8>, sheet: &str) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    Some(data.to_json())
}

fn shared_strings_text(bytes: Vec<u8>) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    Some(match entry_text(&mut archive, SHARED_STRINGS) {
        Some(xml) => parse_shared_strings(&xml)?.join("|"),
        None => String::new(),
    })
}

fn is_xlsx(bytes: Vec<u8>) -> Option<i64> {
    let archive = open_archive(bytes)?;
    Some(if archive.index_for_name(WORKBOOK).is_some() {
        1
    } else {
        0
    })
}

fn cell_date(bytes: Vec<u8>, sheet: &str, reference: &str) -> Option<String> {
    let (row, col) = parse_ref(reference)?;
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    let cell = data.cells.get(&(row, col))?;
    // A `t="d"` cell already stores ISO text.
    if cell.kind == "d" {
        return Some(cell.value.clone());
    }
    if cell.kind != "n" {
        return None;
    }
    let serial = cell.value.trim().parse::<f64>().ok()?;
    let styles = style_table(&mut archive);
    let kind = styles.date_kind(cell.style)?;
    let date1904 = date_1904(&mut archive);
    format_excel_date(serial, kind, date1904)
}

fn cell_type(bytes: Vec<u8>, sheet: &str, reference: &str) -> Option<String> {
    let (row, col) = parse_ref(reference)?;
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    let kind = &data.cells.get(&(row, col))?.kind;
    Some(if kind.is_empty() {
        "n".to_string()
    } else {
        kind.clone()
    })
}

fn cell_formula(bytes: Vec<u8>, sheet: &str, reference: &str) -> Option<String> {
    let (row, col) = parse_ref(reference)?;
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    data.cells.get(&(row, col))?.formula.clone()
}

fn merged_cells_text(bytes: Vec<u8>, sheet: &str) -> Option<String> {
    let mut archive = open_xlsx(bytes)?;
    let data = load_sheet(&mut archive, sheet)?;
    Some(data.merged.join("|"))
}

// ---------------------------------------------------------------------------
// styles and dates
// ---------------------------------------------------------------------------

/// The date/time shape a number format asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DateKind {
    Date,
    Time,
    DateTime,
}

/// The style-related parts of `xl/styles.xml`.
#[derive(Default)]
struct StyleTable {
    /// Custom `numFmtId -> formatCode` pairs.
    formats: BTreeMap<u32, String>,
    /// `cellXfs` order: style index -> numFmtId.
    xf_formats: Vec<u32>,
}

impl StyleTable {
    fn num_fmt(&self, style: u32) -> Option<u32> {
        self.xf_formats.get(style as usize).copied()
    }

    fn format_code(&self, id: u32) -> Option<&str> {
        self.formats.get(&id).map(String::as_str)
    }

    /// Date/time shape of a cell style, or `None` for ordinary numbers.
    fn date_kind(&self, style: u32) -> Option<DateKind> {
        let id = self.num_fmt(style)?;
        classify_num_fmt(id, self.format_code(id))
    }
}

/// Style table of the archive (empty when the part is absent).
fn style_table(archive: &mut MemArchive) -> StyleTable {
    match entry_text(archive, STYLES) {
        Some(xml) => parse_styles(&xml),
        None => StyleTable::default(),
    }
}

/// Collects `<numFmt>` definitions and the `<xf>` order of `<cellXfs>`.
/// `<cellStyleXfs>` is deliberately ignored: cells index `cellXfs` only.
fn parse_styles(xml: &str) -> StyleTable {
    let mut table = StyleTable::default();
    let mut in_num_fmts = false;
    let mut in_cell_xfs = false;
    let mut pos = 0usize;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if tag.closing {
            match local_name(tag.name) {
                "numFmts" => in_num_fmts = false,
                "cellXfs" => in_cell_xfs = false,
                _ => {}
            }
            continue;
        }
        match local_name(tag.name) {
            "numFmts" => in_num_fmts = !tag.self_closing,
            "cellXfs" => in_cell_xfs = !tag.self_closing,
            "numFmt" if in_num_fmts => {
                if let (Some(id), Some(code)) = (
                    tag.attr("numFmtId").and_then(parse_u32),
                    tag.attr("formatCode"),
                ) {
                    table.formats.insert(id, code.to_string());
                }
            }
            "xf" if in_cell_xfs => {
                table
                    .xf_formats
                    .push(tag.attr("numFmtId").and_then(parse_u32).unwrap_or(0));
            }
            _ => {}
        }
    }
    table
}

/// Local part of a possibly namespace-prefixed tag name.
fn local_name(name: &str) -> &str {
    match name.rsplit_once(':') {
        Some((_, local)) => local,
        None => name,
    }
}

/// Unsigned integer attribute.
fn parse_u32(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok()
}

/// True when `xl/workbook.xml` declares the 1904 date system.
fn date_1904(archive: &mut MemArchive) -> bool {
    let xml = match entry_text(archive, WORKBOOK) {
        Some(xml) => xml,
        None => return false,
    };
    let mut pos = 0usize;
    while let Some(tag) = next_tag(&xml, pos) {
        pos = tag.end;
        if tag.closing {
            continue;
        }
        if local_name(tag.name) == "workbookPr" {
            if let Some(raw) = tag.attr("date1904") {
                let raw = raw.trim();
                return raw == "1" || raw.eq_ignore_ascii_case("true");
            }
        }
    }
    false
}

/// Date/time shape of a number format id, using the custom format code when
/// one is defined and Excel's builtin ids otherwise.
fn classify_num_fmt(id: u32, code: Option<&str>) -> Option<DateKind> {
    match code {
        Some(code) => classify_format_code(code),
        None => builtin_date_kind(id),
    }
}

/// Excel's builtin number formats that mean date and/or time (ECMA-376
/// 18.8.30). The locale-specific ranges (27-36, 50-58) are dates and times.
fn builtin_date_kind(id: u32) -> Option<DateKind> {
    match id {
        14..=17 | 27..=31 | 36 | 50..=58 => Some(DateKind::Date),
        18..=21 | 32..=33 | 35 | 45..=47 => Some(DateKind::Time),
        22 | 34 => Some(DateKind::DateTime),
        _ => None,
    }
}

/// Classifies a `formatCode` string as date, time, both or neither. Quoted
/// literals, escapes, padding and bracket sections (colors, conditions,
/// currencies) are ignored, while elapsed-time brackets (`[h]`, `[mm]`,
/// `[ss]`) count as time.
fn classify_format_code(code: &str) -> Option<DateKind> {
    let stripped = strip_format_code(code);
    let has_ampm = stripped.contains("am/pm") || stripped.contains("a/p");
    let has_year = stripped.contains('y');
    let has_day = stripped.contains('d');
    let has_hour = stripped.contains('h') || has_ampm;
    let has_second = stripped.contains('s');
    let has_month_or_minute = stripped.contains('m');
    let date = has_year || has_day || (has_month_or_minute && !has_hour && !has_second);
    let time = has_hour || has_second;
    match (date, time) {
        (true, true) => Some(DateKind::DateTime),
        (true, false) => Some(DateKind::Date),
        (false, true) => Some(DateKind::Time),
        (false, false) => None,
    }
}

/// Lowercases a format code while removing everything that is literal text
/// rather than a date/time token.
fn strip_format_code(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                for literal in chars.by_ref() {
                    if literal == '"' {
                        break;
                    }
                }
            }
            '\\' | '_' | '*' => {
                chars.next();
            }
            '[' => {
                let mut section = String::new();
                for inner in chars.by_ref() {
                    if inner == ']' {
                        break;
                    }
                    section.push(inner);
                }
                let lower = section.to_ascii_lowercase();
                if !lower.is_empty() && lower.chars().all(|c| c == 'h' || c == 'm' || c == 's') {
                    out.push_str(&lower);
                }
            }
            other => out.push(other.to_ascii_lowercase()),
        }
    }
    out
}

/// Converts an Excel serial number to ISO text, honoring the cell's date
/// shape and the workbook's date system. Returns `None` for negative,
/// non-finite or out-of-range serials.
fn format_excel_date(serial: f64, kind: DateKind, date1904: bool) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 || serial > 3_000_000.0 {
        return None;
    }
    let total_ms = (serial * 86_400_000.0).round() as i64;
    let mut days = total_ms / 86_400_000;
    let mut rest = total_ms % 86_400_000;
    if rest < 0 {
        days -= 1;
        rest += 86_400_000;
    }
    let seconds = rest / 1000;
    let millis = rest % 1000;
    let hour = seconds / 3600;
    let minute = (seconds % 3600) / 60;
    let second = seconds % 60;
    let unix_days = if date1904 {
        days - 24_107
    } else if days < 60 {
        // Excel's 1900 leap-year bug: serial 60 is the nonexistent
        // 1900-02-29, so earlier serials are one day off the usual epoch.
        days + 1 - 25_569
    } else {
        days - 25_569
    };
    let (year, month, day) = civil_from_days(unix_days);
    if !(0..=9999).contains(&year) {
        return None;
    }
    let date = format!("{year:04}-{month:02}-{day:02}");
    let time = if millis == 0 {
        format!("{hour:02}:{minute:02}:{second:02}")
    } else {
        format!("{hour:02}:{minute:02}:{second:02}.{millis:03}")
    };
    match kind {
        DateKind::Date => Some(date),
        DateKind::Time => Some(time),
        DateKind::DateTime => Some(format!("{date} {time}")),
    }
}

/// Days since 1970-01-01 -> `(year, month, day)`. Howard Hinnant's
/// `civil_from_days`, branch-free and exact for the whole proleptic
/// Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (y + i64::from(m <= 2), m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// cell reference helpers
// ---------------------------------------------------------------------------

/// `"B3"` (optionally with `$`) -> `(row = 3, col = 2)`. Both parts are
/// required and must be non-zero.
fn parse_ref(reference: &str) -> Option<(u32, u32)> {
    let mut col: u64 = 0;
    let mut row: u64 = 0;
    let mut letters = false;
    let mut digits = false;
    for c in reference.chars() {
        match c {
            '$' => {}
            'A'..='Z' | 'a'..='z' if !digits => {
                letters = true;
                let digit = u64::from(c.to_ascii_uppercase() as u8 - b'A' + 1);
                col = col.checked_mul(26)?.checked_add(digit)?;
            }
            '0'..='9' => {
                digits = true;
                row = row
                    .checked_mul(10)?
                    .checked_add(u64::from(c as u8 - b'0'))?;
            }
            _ => return None,
        }
    }
    if !letters || !digits || col == 0 || row == 0 {
        return None;
    }
    Some((u32::try_from(row).ok()?, u32::try_from(col).ok()?))
}

/// `2 -> "B"`, `27 -> "AA"` (1-based column index to letters).
fn column_letters(col: u32) -> String {
    let mut n = col;
    let mut out = Vec::new();
    while n > 0 {
        let rem = ((n - 1) % 26) as u8;
        out.push(b'A' + rem);
        n = (n - 1) / 26;
    }
    out.reverse();
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_json_row(cells: &[(u32, &str)]) -> String {
    let width = cells
        .iter()
        .map(|(col, _)| *col as usize)
        .max()
        .unwrap_or(0);
    let mut values: Vec<&str> = vec![""; width];
    for (col, value) in cells {
        if let Some(index) = (*col as usize).checked_sub(1) {
            if let Some(slot) = values.get_mut(index) {
                *slot = *value;
            }
        }
    }
    let encoded: Vec<String> = values.iter().map(|value| json_string(value)).collect();
    format!("[{}]", encoded.join(","))
}

// ---------------------------------------------------------------------------
// XML scanner
// ---------------------------------------------------------------------------

/// A start or end tag produced by the scanner.
struct Tag<'a> {
    name: &'a str,
    attrs: Vec<(&'a str, String)>,
    /// Byte offset of the opening `<`.
    start: usize,
    /// Byte offset just past the closing `>`.
    end: usize,
    self_closing: bool,
    closing: bool,
}

impl<'a> Tag<'a> {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Next tag at or after `from`, skipping comments, CDATA, processing
/// instructions and declarations. Attribute values are entity-decoded.
fn next_tag<'a>(xml: &'a str, from: usize) -> Option<Tag<'a>> {
    let mut pos = from;
    loop {
        let rest = xml.get(pos..)?;
        let lt = pos + rest.find('<')?;
        let after = xml.get(lt + 1..)?;
        if after.starts_with("!--") {
            pos = match after.find("-->") {
                Some(i) => lt + 1 + i + 3,
                None => return None,
            };
            continue;
        }
        if after.starts_with("![CDATA[") {
            pos = match after.find("]]>") {
                Some(i) => lt + 1 + i + 3,
                None => return None,
            };
            continue;
        }
        if after.starts_with('?') {
            pos = match after.find("?>") {
                Some(i) => lt + 1 + i + 2,
                None => return None,
            };
            continue;
        }
        if after.starts_with('!') {
            pos = match skip_declaration(after.get(1..)?) {
                Some(end) => lt + 2 + end,
                None => return None,
            };
            continue;
        }
        return parse_tag(xml, lt);
    }
}

/// Parses the tag starting at the `<` at `lt`.
fn parse_tag<'a>(xml: &'a str, lt: usize) -> Option<Tag<'a>> {
    let after = xml.get(lt + 1..)?;
    let gt = find_tag_end(after)?;
    let body = after.get(..gt)?;
    let end = lt + 1 + gt + 1;
    let closing = body.starts_with('/');
    let body = if closing { body.get(1..)? } else { body };
    let trimmed = body.trim_end();
    let self_closing = !closing && trimmed.ends_with('/');
    let body = if self_closing {
        trimmed.get(..trimmed.len() - 1)?
    } else {
        body
    };
    let name_end = body.find(|c: char| c.is_whitespace()).unwrap_or(body.len());
    let name = body.get(..name_end)?;
    if name.is_empty() {
        return None;
    }
    let attrs = parse_attrs(body.get(name_end..)?);
    Some(Tag {
        name,
        attrs,
        start: lt,
        end,
        self_closing,
        closing,
    })
}

/// Parses `name="value"` pairs of a start-tag body.
fn parse_attrs(mut rest: &str) -> Vec<(&str, String)> {
    let mut attrs = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        if name_end == 0 {
            // A stray `=` or quote: skip one character to guarantee progress.
            rest = rest.get(1..).unwrap_or("");
            continue;
        }
        let name = &rest[..name_end];
        rest = &rest[name_end..];
        rest = rest.trim_start();
        let after_eq = match rest.strip_prefix('=') {
            Some(after) => after,
            None => continue,
        };
        rest = after_eq.trim_start();
        let quote = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => q,
            _ => continue,
        };
        rest = &rest[quote.len_utf8()..];
        let value_end = match rest.find(quote) {
            Some(i) => i,
            None => break,
        };
        let raw = &rest[..value_end];
        attrs.push((name, unescape(raw)));
        rest = &rest[value_end + quote.len_utf8()..];
    }
    attrs
}

/// Index of the first `>` in `s` outside a quoted attribute value.
fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '>' => return Some(i),
                _ => {}
            },
        }
    }
    None
}

/// Scans a `<!...>` declaration body (everything after `<!`) and returns the
/// length consumed up to and including its closing `>`. Quotes and the
/// bracketed internal subset of a DOCTYPE are respected.
fn skip_declaration(body: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut brackets = 0usize;
    for (i, c) in body.char_indices() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '[' => brackets += 1,
                ']' => brackets = brackets.saturating_sub(1),
                '>' if brackets == 0 => return Some(i + 1),
                _ => {}
            },
        }
    }
    None
}

/// Decodes XML entities and numeric character references.
fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        match tail.find(';') {
            Some(semi) => match decode_entity(&tail[1..semi]) {
                Some(c) => {
                    out.push(c);
                    rest = &tail[semi + 1..];
                }
                None => {
                    out.push('&');
                    rest = &tail[1..];
                }
            },
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decodes one entity body (the text between `&` and `;`).
fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ => {}
    }
    let digits = entity.strip_prefix('#')?;
    let code = match digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        Some(hex) => {
            if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        }
        None => {
            if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            digits.parse::<u32>().ok()?
        }
    };
    char::from_u32(code)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use rusqlite::{params, Connection};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    const WORKBOOK_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sheet1" sheetId="1" r:id="rId1"/>
    <sheet name="Sheet2" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;

    const RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#;

    const SHARED_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3" uniqueCount="3">
  <si><t>alpha</t></si>
  <si><r><t>be</t></r><r><t>ta</t></r></si>
  <si><t xml:space="preserve">a &amp; b</t></si>
</sst>"#;

    const SHEET1_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:C3"/>
  <sheetData>
    <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>inline</t></is></c><c r="C1"><v>42</v></c></row>
    <row r="2"><c r="A2"><v>3.5</v></c><c r="C2" t="s"><v>2</v></c></row>
    <row r="3"><c r="B3" t="str"><v>formula</v></c></row>
  </sheetData>
</worksheet>"#;

    const SHEET2_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="2"><c r="B2"><v>7</v></c></row>
  </sheetData>
</worksheet>"#;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    /// Builds an in-memory ZIP from `(entry name, entry text)` pairs.
    fn build_xlsx(
        parts: &[(&str, &str)],
    ) -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            for &(name, content) in parts {
                writer.start_file(name, options)?;
                writer.write_all(content.as_bytes())?;
            }
            writer.finish()?;
        }
        Ok(cursor.into_inner())
    }

    fn sample_xlsx() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
        build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_XML),
            ("xl/_rels/workbook.xml.rels", RELS_XML),
            ("xl/sharedStrings.xml", SHARED_XML),
            ("xl/worksheets/sheet1.xml", SHEET1_XML),
            ("xl/worksheets/sheet2.xml", SHEET2_XML),
        ])
    }

    #[test]
    fn lists_sheets_and_counts() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_xlsx()?;
        let db = db()?;
        let sheets: String =
            db.query_row("select xlsx_sheets(?1)", params![blob.as_slice()], |r| {
                r.get(0)
            })?;
        assert_eq!(sheets, "Sheet1|Sheet2");
        let count: i64 = db.query_row(
            "select xlsx_sheet_names_count(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(count, 2);
        Ok(())
    }

    #[test]
    fn reads_cells_of_every_kind() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_xlsx()?;
        let db = db()?;
        let get = |sheet: &str, cell: &str| -> rusqlite::Result<String> {
            db.query_row(
                "select xlsx_get(?1, ?2, ?3)",
                params![blob.as_slice(), sheet, cell],
                |r| r.get(0),
            )
        };
        assert_eq!(get("Sheet1", "A1")?, "alpha");
        assert_eq!(get("Sheet1", "B1")?, "inline");
        assert_eq!(get("Sheet1", "C1")?, "42");
        assert_eq!(get("Sheet1", "A2")?, "3.5");
        assert_eq!(get("Sheet1", "C2")?, "a & b");
        assert_eq!(get("Sheet1", "B3")?, "formula");
        assert_eq!(get("Sheet2", "B2")?, "7");
        // Lowercase and absolute references are accepted too.
        assert_eq!(get("Sheet1", "b3")?, "formula");
        assert_eq!(get("Sheet1", "$B$3")?, "formula");
        let missing: i64 = db.query_row(
            "select xlsx_get(?1, 'Sheet1', 'Z9') is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(missing, 1);
        let no_sheet: i64 = db.query_row(
            "select xlsx_get(?1, 'Nope', 'A1') is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(no_sheet, 1);
        Ok(())
    }

    #[test]
    fn rows_dimensions_and_cell_refs() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_xlsx()?;
        let db = db()?;
        let row: String = db.query_row(
            "select xlsx_row(?1, 'Sheet1', 2)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(row, "3.5||a & b");
        let dimensions: String = db.query_row(
            "select xlsx_dimensions(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(dimensions, "3:3");
        let cell: String = db.query_row(
            "select xlsx_cell_ref(?1, 'Sheet1', 3, 2)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(cell, "formula");
        let missing_row: i64 = db.query_row(
            "select xlsx_row(?1, 'Sheet1', 99) is null",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(missing_row, 1);
        Ok(())
    }

    #[test]
    fn shared_strings_and_json() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_xlsx()?;
        let db = db()?;
        let shared: String = db.query_row(
            "select xlsx_shared_strings(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(shared, "alpha|beta|a & b");
        let json: String = db.query_row(
            "select xlsx_to_json(?1, 'Sheet1')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(
            json,
            r#"[["alpha","inline","42"],["3.5","","a & b"],["","formula"]]"#
        );
        Ok(())
    }

    #[test]
    fn detects_xlsx_and_handles_invalid_input(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = sample_xlsx()?;
        let db = db()?;
        let yes: i64 = db.query_row("select xlsx_is_xlsx(?1)", params![blob.as_slice()], |r| {
            r.get(0)
        })?;
        assert_eq!(yes, 1);

        // A readable ZIP without xl/workbook.xml is not an xlsx.
        let plain_zip = build_xlsx(&[("a.txt", "hello")])?;
        let no: i64 = db.query_row(
            "select xlsx_is_xlsx(?1)",
            params![plain_zip.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(no, 0);

        // Garbage bytes: every reader yields NULL.
        let garbage: &[u8] = &[0xde, 0xad, 0xbe, 0xef];
        let nulls: (i64, i64, i64, i64) = db.query_row(
            r#"select xlsx_sheets(?1) is null, xlsx_dimensions(?1) is null,
                      xlsx_get(?1, 'Sheet1', 'A1') is null, xlsx_is_xlsx(?1) is null"#,
            params![garbage],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(nulls, (1, 1, 1, 1));

        // SQL NULL in, NULL out.
        let null_in: i64 = db.query_row("select xlsx_sheets(null) is null", [], |r| r.get(0))?;
        assert_eq!(null_in, 1);
        Ok(())
    }

    #[test]
    fn dimension_falls_back_to_cells() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let sheet = r#"<worksheet><sheetData><row r="2"><c r="B2"><v>7</v></c><c r="D2"><v>9</v></c></row></sheetData></worksheet>"#;
        let blob = build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_XML),
            ("xl/worksheets/sheet1.xml", sheet),
        ])?;
        let db = db()?;
        let dimensions: String = db.query_row(
            "select xlsx_dimensions(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(dimensions, "2:4");
        // No sharedStrings.xml: the table is empty but the sheet still reads.
        let shared: String = db.query_row(
            "select xlsx_shared_strings(?1)",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(shared, "");
        Ok(())
    }

    #[test]
    fn json_escapes_strings() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>a "q" \ b&#10;c</t></is></c></row></sheetData></worksheet>"#;
        let blob = build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_XML),
            ("xl/worksheets/sheet1.xml", sheet),
        ])?;
        let db = db()?;
        let json: String = db.query_row(
            "select xlsx_to_json(?1, 'Sheet1')",
            params![blob.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(json, r#"[["a \"q\" \\ b\nc"]]"#);
        Ok(())
    }

    const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <numFmts count="2">
    <numFmt numFmtId="164" formatCode="yyyy-mm-dd"/>
    <numFmt numFmtId="165" formatCode="h:mm:ss"/>
  </numFmts>
  <cellStyleXfs count="1"><xf numFmtId="0"/></cellStyleXfs>
  <cellXfs count="5">
    <xf numFmtId="0"/>
    <xf numFmtId="164" applyNumberFormat="1"/>
    <xf numFmtId="165"/>
    <xf numFmtId="22"/>
    <xf numFmtId="14"/>
  </cellXfs>
</styleSheet>"#;

    const SHEET_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:M4"/>
  <sheetData>
    <row r="1">
      <c r="A1" s="1"><v>45292</v></c>
      <c r="B1" s="3"><v>45292.5</v></c>
      <c r="C1" s="2"><v>0.75</v></c>
      <c r="D1" s="4"><v>1</v></c>
      <c r="E1"><v>45292</v></c>
      <c r="F1" t="d"><v>2024-01-01T12:00:00</v></c>
      <c r="G1" t="b"><v>1</v></c>
      <c r="H1" t="b"><v>0</v></c>
      <c r="I1" t="e"><v>#DIV/0!</v></c>
      <c r="J1" t="str"><v>string result</v></c>
      <c r="K1" t="n"><v>2.5</v></c>
      <c r="L1" t="inlineStr"><is><t>inline</t></is></c>
      <c r="M1" t="s"><v>0</v></c>
    </row>
    <row r="2">
      <c r="A2"><f>SUM(A1:A2)</f><v>3</v></c>
      <c r="B2" t="str"><f>CONCAT("x","y")</f><v>xy</v></c>
      <c r="C2"><f t="shared" si="0" ref="C2:C4">A1+1</f><v>2</v></c>
      <c r="D2"><f>IF(A1&gt;0,"yes","no")</f><v>yes</v></c>
    </row>
    <row r="3">
      <c r="C3"><f t="shared" si="0"/><v>3</v></c>
    </row>
    <row r="4">
      <c r="C4"><f t="shared" si="0"/><v>4</v></c>
    </row>
  </sheetData>
  <mergeCells count="2"><mergeCell ref="A1:B2"/><mergeCell ref="D4:E5"/></mergeCells>
</worksheet>"#;

    const WORKBOOK_1904_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <workbookPr date1904="1"/>
  <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;

    fn typed_xlsx() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
        build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_XML),
            ("xl/_rels/workbook.xml.rels", RELS_XML),
            ("xl/sharedStrings.xml", SHARED_XML),
            ("xl/styles.xml", STYLES_XML),
            ("xl/worksheets/sheet1.xml", SHEET_TYPES_XML),
            ("xl/worksheets/sheet2.xml", SHEET2_XML),
        ])
    }

    #[test]
    fn resolves_date_cells_through_styles() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = typed_xlsx()?;
        let db = db()?;
        let date = |cell: &str| -> rusqlite::Result<Option<String>> {
            db.query_row(
                "select xlsx_cell_date(?1, 'Sheet1', ?2)",
                params![blob.as_slice(), cell],
                |r| r.get(0),
            )
        };
        assert_eq!(date("A1")?.as_deref(), Some("2024-01-01"));
        assert_eq!(date("B1")?.as_deref(), Some("2024-01-01 12:00:00"));
        assert_eq!(date("C1")?.as_deref(), Some("18:00:00"));
        assert_eq!(date("D1")?.as_deref(), Some("1900-01-01"));
        assert_eq!(date("F1")?.as_deref(), Some("2024-01-01T12:00:00"));
        // No style, boolean, shared string, missing cell: not dates.
        assert_eq!(date("E1")?, None);
        assert_eq!(date("G1")?, None);
        assert_eq!(date("M1")?, None);
        assert_eq!(date("Z9")?, None);

        // Without styles.xml the number format is unknown.
        let bare = build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_XML),
            ("xl/worksheets/sheet1.xml", SHEET1_XML),
        ])?;
        let no_style: Option<String> = db.query_row(
            "select xlsx_cell_date(?1, 'Sheet1', 'A1')",
            params![bare.as_slice()],
            |r| r.get(0),
        )?;
        assert_eq!(no_style, None);
        Ok(())
    }

    #[test]
    fn honors_the_1904_date_system() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let sheet = r#"<worksheet><sheetData><row r="1"><c r="A1" s="1"><v>0</v></c><c r="B1" s="1"><v>24107</v></c></row></sheetData></worksheet>"#;
        let blob = build_xlsx(&[
            ("xl/workbook.xml", WORKBOOK_1904_XML),
            ("xl/styles.xml", STYLES_XML),
            ("xl/worksheets/sheet1.xml", sheet),
        ])?;
        let db = db()?;
        let date = |cell: &str| -> rusqlite::Result<String> {
            db.query_row(
                "select xlsx_cell_date(?1, 'Sheet1', ?2)",
                params![blob.as_slice(), cell],
                |r| r.get(0),
            )
        };
        assert_eq!(date("A1")?, "1904-01-01");
        assert_eq!(date("B1")?, "1970-01-01");
        Ok(())
    }

    #[test]
    fn reads_formulas_and_expands_shared_ones(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = typed_xlsx()?;
        let db = db()?;
        let formula = |cell: &str| -> rusqlite::Result<Option<String>> {
            db.query_row(
                "select xlsx_formula(?1, 'Sheet1', ?2)",
                params![blob.as_slice(), cell],
                |r| r.get(0),
            )
        };
        assert_eq!(formula("A2")?.as_deref(), Some("SUM(A1:A2)"));
        assert_eq!(formula("B2")?.as_deref(), Some("CONCAT(\"x\",\"y\")"));
        assert_eq!(formula("C2")?.as_deref(), Some("A1+1"));
        assert_eq!(formula("C3")?.as_deref(), Some("A2+1"));
        assert_eq!(formula("C4")?.as_deref(), Some("A3+1"));
        assert_eq!(formula("D2")?.as_deref(), Some("IF(A1>0,\"yes\",\"no\")"));
        assert_eq!(formula("A1")?, None);
        assert_eq!(formula("Z9")?, None);
        Ok(())
    }

    #[test]
    fn lists_merged_cells() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = typed_xlsx()?;
        let db = db()?;
        let merged = |sheet: &str| -> rusqlite::Result<Option<String>> {
            db.query_row(
                "select xlsx_merged_cells(?1, ?2)",
                params![blob.as_slice(), sheet],
                |r| r.get(0),
            )
        };
        assert_eq!(merged("Sheet1")?.as_deref(), Some("A1:B2|D4:E5"));
        assert_eq!(merged("Sheet2")?.as_deref(), Some(""));
        assert_eq!(merged("Nope")?, None);
        Ok(())
    }

    #[test]
    fn reports_cell_types_and_values() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = typed_xlsx()?;
        let db = db()?;
        let get = |cell: &str| -> rusqlite::Result<String> {
            db.query_row(
                "select xlsx_get(?1, 'Sheet1', ?2)",
                params![blob.as_slice(), cell],
                |r| r.get(0),
            )
        };
        let kind = |cell: &str| -> rusqlite::Result<Option<String>> {
            db.query_row(
                "select xlsx_cell_type(?1, 'Sheet1', ?2)",
                params![blob.as_slice(), cell],
                |r| r.get(0),
            )
        };
        assert_eq!(get("G1")?, "TRUE");
        assert_eq!(get("H1")?, "FALSE");
        assert_eq!(get("I1")?, "#DIV/0!");
        assert_eq!(get("J1")?, "string result");
        assert_eq!(get("K1")?, "2.5");
        assert_eq!(kind("A1")?.as_deref(), Some("n"));
        assert_eq!(kind("F1")?.as_deref(), Some("d"));
        assert_eq!(kind("G1")?.as_deref(), Some("b"));
        assert_eq!(kind("I1")?.as_deref(), Some("e"));
        assert_eq!(kind("J1")?.as_deref(), Some("str"));
        assert_eq!(kind("L1")?.as_deref(), Some("inlineStr"));
        assert_eq!(kind("M1")?.as_deref(), Some("s"));
        assert_eq!(kind("Z9")?, None);
        Ok(())
    }

    #[test]
    fn column_letters_and_refs_round_trip() {
        for (col, letters) in [
            (1, "A"),
            (26, "Z"),
            (27, "AA"),
            (52, "AZ"),
            (53, "BA"),
            (702, "ZZ"),
            (703, "AAA"),
            (16384, "XFD"),
        ] {
            assert_eq!(column_letters(col), letters);
            assert_eq!(parse_ref(&format!("{letters}7")), Some((7, col)));
        }
        assert_eq!(column_letters(0), "");
        assert_eq!(parse_ref("A0"), None);
        assert_eq!(parse_ref("1A"), None);
        assert_eq!(parse_ref("$AA$12"), Some((12, 27)));
        assert_eq!(normalize_range("a1:b2").as_deref(), Some("A1:B2"));
        assert_eq!(normalize_range("$C$3").as_deref(), Some("C3"));
        assert_eq!(normalize_range("nope"), None);
    }

    #[test]
    fn converts_excel_serials() {
        assert_eq!(
            format_excel_date(45292.0, DateKind::Date, false).as_deref(),
            Some("2024-01-01")
        );
        assert_eq!(
            format_excel_date(45292.5, DateKind::DateTime, false).as_deref(),
            Some("2024-01-01 12:00:00")
        );
        assert_eq!(
            format_excel_date(0.75, DateKind::Time, false).as_deref(),
            Some("18:00:00")
        );
        // 1900 leap-year quirk: 59 and 60 both map to 1900-02-28.
        assert_eq!(
            format_excel_date(1.0, DateKind::Date, false).as_deref(),
            Some("1900-01-01")
        );
        assert_eq!(
            format_excel_date(59.0, DateKind::Date, false).as_deref(),
            Some("1900-02-28")
        );
        assert_eq!(
            format_excel_date(60.0, DateKind::Date, false).as_deref(),
            Some("1900-02-28")
        );
        assert_eq!(
            format_excel_date(61.0, DateKind::Date, false).as_deref(),
            Some("1900-03-01")
        );
        assert_eq!(
            format_excel_date(25569.0, DateKind::Date, false).as_deref(),
            Some("1970-01-01")
        );
        assert_eq!(
            format_excel_date(0.0, DateKind::Date, false).as_deref(),
            Some("1899-12-31")
        );
        assert_eq!(
            format_excel_date(0.0, DateKind::Date, true).as_deref(),
            Some("1904-01-01")
        );
        assert_eq!(
            format_excel_date(24107.0, DateKind::Date, true).as_deref(),
            Some("1970-01-01")
        );
        // Fractional seconds are kept as milliseconds.
        assert_eq!(
            format_excel_date(0.5 + 1.0 / 86_400.0, DateKind::Time, false).as_deref(),
            Some("12:00:01")
        );
        assert_eq!(
            format_excel_date(0.5 / 86_400.0, DateKind::Time, false).as_deref(),
            Some("00:00:00.500")
        );
        assert_eq!(format_excel_date(-1.0, DateKind::Date, false), None);
        assert_eq!(format_excel_date(f64::NAN, DateKind::Date, false), None);
        assert_eq!(format_excel_date(1.0e9, DateKind::Date, false), None);
    }

    #[test]
    fn classifies_number_formats() {
        assert_eq!(classify_format_code("yyyy-mm-dd"), Some(DateKind::Date));
        assert_eq!(
            classify_format_code("m/d/yy h:mm"),
            Some(DateKind::DateTime)
        );
        assert_eq!(classify_format_code("h:mm:ss"), Some(DateKind::Time));
        assert_eq!(classify_format_code("mm:ss"), Some(DateKind::Time));
        assert_eq!(classify_format_code("[h]:mm:ss"), Some(DateKind::Time));
        assert_eq!(classify_format_code("General"), None);
        assert_eq!(classify_format_code("0.00"), None);
        assert_eq!(classify_format_code("\"yyyy\"0.00"), None);
        assert_eq!(
            classify_format_code("yyyy\"年\"m\"月\"d\"日\""),
            Some(DateKind::Date)
        );
        assert_eq!(
            classify_format_code("[$-409]d-mmm-yy"),
            Some(DateKind::Date)
        );
        assert_eq!(classify_format_code("0 \"days\""), None);
        assert_eq!(classify_format_code("h:mm AM/PM"), Some(DateKind::Time));
        assert_eq!(
            classify_format_code("mm/dd/yyyy hh:mm:ss.000"),
            Some(DateKind::DateTime)
        );
        assert_eq!(builtin_date_kind(14), Some(DateKind::Date));
        assert_eq!(builtin_date_kind(18), Some(DateKind::Time));
        assert_eq!(builtin_date_kind(22), Some(DateKind::DateTime));
        assert_eq!(builtin_date_kind(45), Some(DateKind::Time));
        assert_eq!(builtin_date_kind(49), None);
    }

    #[test]
    fn translates_shared_formula_references() {
        assert_eq!(translate_formula("A1+B2", 1, 1, 2, 2), "B2+C3");
        assert_eq!(
            translate_formula("$A$1+A$1+$A1", 1, 1, 2, 2),
            "$A$1+B$1+$A2"
        );
        assert_eq!(translate_formula("SUM(A1:A3)", 1, 1, 3, 2), "SUM(B3:B5)");
        assert_eq!(translate_formula("\"A1\"&A1", 1, 1, 2, 1), "\"A1\"&A2");
        assert_eq!(translate_formula("LOG10(A1)", 1, 1, 2, 1), "LOG10(A2)");
        assert_eq!(translate_formula("'S1'!A1", 1, 1, 2, 2), "'S1'!B2");
        assert_eq!(translate_formula("A1", 1, 1, 1, 1), "A1");
    }

    /// Exercises the parsing layer without SQLite: the same workbook through
    /// the internal readers used by the SQL functions.
    #[test]
    fn parses_dates_formulas_merges_and_types_directly(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let blob = typed_xlsx()?;
        let mut archive =
            open_xlsx(blob.clone()).ok_or_else(|| std::io::Error::other("archive should open"))?;
        let data = load_sheet(&mut archive, "Sheet1")
            .ok_or_else(|| std::io::Error::other("sheet should load"))?;
        let cell = |reference: &str| -> Option<&Cell> {
            let (row, col) = parse_ref(reference)?;
            data.cells.get(&(row, col))
        };
        assert_eq!(cell("A1").map(|c| c.value.as_str()), Some("45292"));
        assert_eq!(cell("A1").map(|c| c.style), Some(1));
        assert_eq!(cell("G1").map(|c| c.value.as_str()), Some("TRUE"));
        assert_eq!(cell("H1").map(|c| c.value.as_str()), Some("FALSE"));
        assert_eq!(cell("I1").map(|c| c.value.as_str()), Some("#DIV/0!"));
        assert_eq!(cell("C3").and_then(|c| c.formula.as_deref()), Some("A2+1"));
        assert_eq!(data.merged.join("|"), "A1:B2|D4:E5");
        assert_eq!(
            cell_date(blob.clone(), "Sheet1", "A1").as_deref(),
            Some("2024-01-01")
        );
        assert_eq!(
            cell_date(blob.clone(), "Sheet1", "B1").as_deref(),
            Some("2024-01-01 12:00:00")
        );
        assert_eq!(
            cell_date(blob.clone(), "Sheet1", "C1").as_deref(),
            Some("18:00:00")
        );
        assert_eq!(
            cell_formula(blob.clone(), "Sheet1", "C4").as_deref(),
            Some("A3+1")
        );
        assert_eq!(cell_formula(blob.clone(), "Sheet1", "A1"), None);
        assert_eq!(
            merged_cells_text(blob.clone(), "Sheet1").as_deref(),
            Some("A1:B2|D4:E5")
        );
        assert_eq!(
            merged_cells_text(blob.clone(), "Sheet2").as_deref(),
            Some("")
        );
        assert_eq!(
            cell_type(blob.clone(), "Sheet1", "M1").as_deref(),
            Some("s")
        );
        assert_eq!(cell_type(blob.clone(), "Sheet1", "Z9"), None);
        Ok(())
    }
}
