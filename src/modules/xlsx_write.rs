//! Minimal XLSX (Office Open XML spreadsheet) writer functions.
//!
//! A generated workbook contains only the parts Excel needs:
//!
//! ```text
//! [Content_Types].xml
//! _rels/.rels
//! xl/workbook.xml
//! xl/_rels/workbook.xml.rels
//! xl/worksheets/sheet1.xml
//! ```
//!
//! Shared string tables are not used: every text cell is written inline
//! (`t="inlineStr"`), which keeps the package self-contained and makes
//! appending rows and setting cells cheap (no string table to renumber).
//!
//! Conventions used by every function in this module:
//! - Invalid JSON, rows that are not arrays of arrays, unknown sheet names,
//!   malformed cell references and malformed workbooks return NULL.
//! - SQL NULL and unsupported argument types return NULL as well.
//! - Archives with more than 10,000 entries are rejected (NULL).
//! - Existing workbooks are edited in place at the XML level: untouched
//!   entries are copied verbatim and untouched cells keep their original
//!   markup, so styles, formulas and shared strings survive an edit.
//! - No input can make these functions panic.
//!
//! Enabled by the `xlsx` Cargo feature.

use std::io::{Cursor, Read, Write};

use rusqlite::{functions::Context, types::Value, Result};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::util::{flags, s};

/// Upper bound for the number of entries in an archive.
const MAX_ENTRIES: usize = 10_000;
/// Excel's worksheet size limits (rows and columns).
const MAX_ROWS: usize = 1_048_576;
const MAX_COLS: usize = 16_384;
/// Maximum nesting depth accepted by the JSON parser.
const MAX_JSON_DEPTH: usize = 128;

const XML_DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const MAIN_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const DOC_REL_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PKG_REL_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES_NS: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const WORKSHEET_REL_TYPE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet";
const OFFICE_DOCUMENT_REL_TYPE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const SHEET_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";
const WORKBOOK_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml";
const STYLES_CONTENT_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml";
const STYLES_REL_TYPE: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles";

/// Archive reader over an owned in-memory buffer.
type MemArchive = ZipArchive<Cursor<Vec<u8>>>;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("xlsx_create", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|rows| create_from_rows(&rows)))
    })?;
    db.create_scalar_function("xlsx_create_sheets", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|sheets| create_from_sheets(&sheets)))
    })?;
    db.create_scalar_function("xlsx_create_dates", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|rows| create_from_dates(&rows)))
    })?;
    db.create_scalar_function("xlsx_append_row", 3, flags(), |ctx| {
        let workbook = bytes_arg(ctx, 0)?;
        let sheet = text_arg(ctx, 1);
        let fields = text_arg(ctx, 2);
        Ok(match (workbook, sheet, fields) {
            (Some(workbook), Some(sheet), Some(fields)) => append_row(workbook, &sheet, &fields),
            _ => None,
        })
    })?;
    db.create_scalar_function("xlsx_set_cell", 4, flags(), |ctx| {
        let workbook = bytes_arg(ctx, 0)?;
        let sheet = text_arg(ctx, 1);
        let cell = text_arg(ctx, 2);
        let value = cell_value(ctx, 3)?;
        Ok(match (workbook, sheet, cell, value) {
            (Some(workbook), Some(sheet), Some(cell), Some(value)) => {
                set_cell(workbook, &sheet, &cell, &value)
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("xlsx_set_row", 4, flags(), |ctx| {
        let workbook = bytes_arg(ctx, 0)?;
        let sheet = text_arg(ctx, 1);
        let row = int_arg(ctx, 2);
        let fields = text_arg(ctx, 3);
        Ok(match (workbook, sheet, row, fields) {
            (Some(workbook), Some(sheet), Some(row), Some(fields)) => {
                set_row(workbook, &sheet, row, &fields)
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("xlsx_write_to_file", 2, flags(), |ctx| {
        let workbook = bytes_arg(ctx, 0)?;
        let path = text_arg(ctx, 1);
        Ok(match (workbook, path) {
            (Some(workbook), Some(path)) => write_to_file(workbook, &path),
            _ => None,
        })
    })?;
    db.create_scalar_function("xlsx_validate", 1, flags(), |ctx| {
        Ok(bytes_arg(ctx, 0)?.map(|workbook| if is_valid_xlsx(&workbook) { 1 } else { 0 }))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

/// TEXT argument, or `None` for SQL NULL and non-text values.
///
/// The shared `s` helper raises an SQL error for those; this module turns any
/// such error into a NULL result as its contract requires.
fn text_arg(ctx: &Context<'_>, index: usize) -> Option<String> {
    s(ctx, index).ok()
}

/// BLOB (or TEXT, as raw bytes) argument. SQL NULL and unsupported types
/// yield `None`, which the callers turn into a NULL result.
fn bytes_arg(ctx: &Context<'_>, index: usize) -> Result<Option<Vec<u8>>> {
    match ctx.get::<Value>(index)? {
        Value::Null => Ok(None),
        Value::Text(text) => Ok(Some(text.into_bytes())),
        Value::Blob(blob) => Ok(Some(blob)),
        _ => Ok(None),
    }
}

/// INTEGER argument, or `None` for SQL NULL and non-integer values.
fn int_arg(ctx: &Context<'_>, index: usize) -> Option<i64> {
    ctx.get::<Option<i64>>(index).ok().flatten()
}

/// One cell value supplied to `xlsx_set_cell`.
enum CellValue {
    /// A number already formatted for `<v>`.
    Number(String),
    /// Text written as an inline string.
    Text(String),
}

/// SQL value argument for `xlsx_set_cell`: numbers stay numbers, text stays
/// text, NULL and unsupported types yield `None` (NULL result).
fn cell_value(ctx: &Context<'_>, index: usize) -> Result<Option<CellValue>> {
    match ctx.get::<Value>(index)? {
        Value::Null => Ok(None),
        Value::Integer(number) => Ok(Some(CellValue::Number(number.to_string()))),
        Value::Real(number) if number.is_finite() => {
            Ok(Some(CellValue::Number(format_number(number))))
        }
        Value::Text(text) => Ok(Some(CellValue::Text(text))),
        _ => Ok(None),
    }
}

/// Formats a finite REAL as an XML number literal.
fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value:?}")
    }
}

// ---------------------------------------------------------------------------
// minimal JSON parser
// ---------------------------------------------------------------------------

/// Minimal JSON value used for cell contents.
#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    /// The number literal exactly as written.
    Number(String),
    String(String),
    Array(Vec<Json>),
    /// Object entries in source order (duplicates kept).
    Object(Vec<(String, Json)>),
}

/// Parses one complete JSON document, rejecting trailing content.
fn parse_json(text: &str) -> Option<Json> {
    let mut parser = JsonParser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
    };
    parser.skip_ws();
    let value = parser.value()?;
    parser.skip_ws();
    if parser.pos == parser.bytes.len() {
        Some(value)
    } else {
        None
    }
}

struct JsonParser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl JsonParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Option<()> {
        if self.peek()? == byte {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn literal(&mut self, word: &str) -> Option<()> {
        if self.text[self.pos..].starts_with(word) {
            self.pos += word.len();
            Some(())
        } else {
            None
        }
    }

    fn value(&mut self) -> Option<Json> {
        match self.peek()? {
            b'n' => {
                self.literal("null")?;
                Some(Json::Null)
            }
            b't' => {
                self.literal("true")?;
                Some(Json::Bool(true))
            }
            b'f' => {
                self.literal("false")?;
                Some(Json::Bool(false))
            }
            b'"' => self.string().map(Json::String),
            b'[' => self.array(),
            b'{' => self.object(),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn array(&mut self) -> Option<Json> {
        self.expect(b'[')?;
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek()? == b']' {
            self.pos += 1;
            self.depth -= 1;
            return Some(Json::Array(items));
        }
        loop {
            self.skip_ws();
            items.push(self.value()?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        self.depth -= 1;
        Some(Json::Array(items))
    }

    fn object(&mut self) -> Option<Json> {
        self.expect(b'{')?;
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek()? == b'}' {
            self.pos += 1;
            self.depth -= 1;
            return Some(Json::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            self.expect(b':')?;
            self.skip_ws();
            entries.push((key, self.value()?));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        self.depth -= 1;
        Some(Json::Object(entries))
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while let Some(b'0'..=b'9') = self.peek() {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            let digits = self.pos;
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
            if self.pos == digits {
                return None;
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.pos += 1;
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            let digits = self.pos;
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
            if self.pos == digits {
                return None;
            }
        }
        self.text
            .get(start..self.pos)
            .map(|raw| Json::Number(raw.to_string()))
    }

    fn string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            match self.peek()? {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.pos += 1;
                    match self.peek()? {
                        b'"' => {
                            out.push('"');
                            self.pos += 1;
                        }
                        b'\\' => {
                            out.push('\\');
                            self.pos += 1;
                        }
                        b'/' => {
                            out.push('/');
                            self.pos += 1;
                        }
                        b'b' => {
                            out.push('\u{08}');
                            self.pos += 1;
                        }
                        b'f' => {
                            out.push('\u{0c}');
                            self.pos += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            self.pos += 1;
                        }
                        b'r' => {
                            out.push('\r');
                            self.pos += 1;
                        }
                        b't' => {
                            out.push('\t');
                            self.pos += 1;
                        }
                        b'u' => {
                            self.pos += 1;
                            let first = self.hex4()?;
                            let code = if (0xD800..=0xDBFF).contains(&first) {
                                // High surrogate: a low surrogate must follow.
                                self.expect(b'\\')?;
                                self.expect(b'u')?;
                                let second = self.hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return None;
                                }
                                0x1_0000
                                    + ((first as u32 - 0xD800) << 10)
                                    + (second as u32 - 0xDC00)
                            } else if (0xDC00..=0xDFFF).contains(&first) {
                                return None;
                            } else {
                                first as u32
                            };
                            out.push(char::from_u32(code)?);
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1f => return None,
                _ => {
                    let ch = self.text.get(self.pos..)?.chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Option<u16> {
        let end = self.pos.checked_add(4)?;
        let slice = self.bytes.get(self.pos..end)?;
        let mut value = 0u16;
        for &byte in slice {
            let digit = (byte as char).to_digit(16)? as u16;
            value = value * 16 + digit;
        }
        self.pos = end;
        Some(value)
    }
}

/// Serializes a value back to compact JSON (used for nested cell values).
fn compact_json(value: &Json) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Number(raw) => out.push_str(raw),
        Json::String(text) => json_escape_into(text, out),
        Json::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Json::Object(entries) => {
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                json_escape_into(key, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn json_escape_into(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Turns a JSON value into rows: an array whose items are all arrays.
fn rows_value(value: Json) -> Option<Vec<Vec<Json>>> {
    let items = match value {
        Json::Array(items) => items,
        _ => return None,
    };
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Json::Array(fields) => rows.push(fields),
            _ => return None,
        }
    }
    Some(rows)
}

/// Enforces Excel's row and column limits.
fn check_rows(rows: &[Vec<Json>]) -> Option<()> {
    if rows.len() > MAX_ROWS || rows.iter().any(|row| row.len() > MAX_COLS) {
        return None;
    }
    Some(())
}

// ---------------------------------------------------------------------------
// XML helpers
// ---------------------------------------------------------------------------

/// Escapes text for XML content and attribute values.
///
/// One pass over the input: runs between special characters are copied as
/// whole slices, characters that are not allowed in XML 1.0 are dropped.
fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (index, c) in text.char_indices() {
        let replacement = match c {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&apos;",
            c if !is_xml_char(c) => "",
            _ => continue,
        };
        out.push_str(&text[copied..index]);
        out.push_str(replacement);
        copied = index + c.len_utf8();
    }
    out.push_str(&text[copied..]);
    out
}

/// Whether `c` may appear in an XML 1.0 document.
fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r')
        || ((c as u32) >= 0x20 && (c as u32) != 0xFFFE && (c as u32) != 0xFFFF)
}

/// Decodes the five predefined XML entities plus numeric character
/// references. Unknown sequences are kept literally.
fn xml_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let after = &rest[index..];
        let named = ["&amp;", "&lt;", "&gt;", "&quot;", "&apos;"]
            .iter()
            .find(|entity| after.starts_with(*entity));
        if let Some(entity) = named {
            out.push_str(match *entity {
                "&amp;" => "&",
                "&lt;" => "<",
                "&gt;" => ">",
                "&quot;" => "\"",
                _ => "'",
            });
            rest = &after[entity.len()..];
        } else if let Some((decoded, length)) = numeric_entity(after) {
            out.push(decoded);
            rest = &after[length..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Decodes one `&#123;` / `&#x1F;` reference, returning the char and the
/// number of bytes consumed.
fn numeric_entity(text: &str) -> Option<(char, usize)> {
    let rest = text.strip_prefix("&#")?;
    let (digits, radix) =
        if let Some(hex) = rest.strip_prefix('x').or_else(|| rest.strip_prefix('X')) {
            (hex, 16)
        } else {
            (rest, 10)
        };
    let end = digits.find(';')?;
    let code = u32::from_str_radix(&digits[..end], radix).ok()?;
    Some((char::from_u32(code)?, 2 + end + 1))
}

/// One XML tag found by [`next_tag`].
struct Tag<'a> {
    start: usize,
    end: usize,
    text: &'a str,
    name: &'a str,
    closing: bool,
    self_closing: bool,
}

/// Finds the next element tag in `xml` starting at `from`.
///
/// Comments, CDATA sections, processing instructions and declarations are
/// skipped. Attribute values may contain `>`; the tag end respects quotes.
fn next_tag(xml: &str, from: usize) -> Option<Tag<'_>> {
    let bytes = xml.as_bytes();
    let mut pos = from;
    loop {
        let offset = xml.get(pos..)?.find('<')?;
        let start = pos + offset;
        match bytes.get(start + 1).copied()? {
            b'!' => {
                if xml[start..].starts_with("<!--") {
                    let end = xml[start + 4..].find("-->")?;
                    pos = start + 4 + end + 3;
                } else if xml[start..].starts_with("<![CDATA[") {
                    let end = xml[start + 9..].find("]]>")?;
                    pos = start + 9 + end + 3;
                } else {
                    let end = xml[start..].find('>')?;
                    pos = start + end + 1;
                }
                continue;
            }
            b'?' => {
                let end = xml[start..].find("?>")?;
                pos = start + end + 2;
                continue;
            }
            _ => {}
        }
        let end = tag_end(xml, start + 1)?;
        let text = &xml[start..end];
        let closing = text.starts_with("</");
        let self_closing = text.ends_with("/>");
        let name_start = start + if closing { 2 } else { 1 };
        let mut name_end = name_start;
        while let Some(&byte) = bytes.get(name_end) {
            if byte.is_ascii_whitespace() || byte == b'/' || byte == b'>' {
                break;
            }
            name_end += 1;
        }
        return Some(Tag {
            start,
            end,
            text,
            name: &xml[name_start..name_end],
            closing,
            self_closing,
        });
    }
}

/// Finds the `>` ending the tag whose body starts at `start`, honoring
/// quoted attribute values.
fn tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut quote: Option<u8> = None;
    let mut index = start;
    while let Some(&byte) = bytes.get(index) {
        match quote {
            Some(open) => {
                if byte == open {
                    quote = None;
                }
            }
            None => match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'>' => return Some(index + 1),
                _ => {}
            },
        }
        index += 1;
    }
    None
}

/// Text of every opening tag named `element`, in document order.
fn opening_tags<'a>(xml: &'a str, element: &str) -> Vec<&'a str> {
    let mut tags = Vec::new();
    let mut pos = 0;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if !tag.closing && tag.name == element {
            tags.push(&xml[tag.start..tag.end]);
        }
    }
    tags
}

/// Value of attribute `wanted` in an opening tag, entity-decoded.
fn attribute(tag: &str, wanted: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let mut index = 1; // skip '<'
    while let Some(&byte) = bytes.get(index) {
        if byte.is_ascii_whitespace() || byte == b'/' || byte == b'>' {
            break;
        }
        index += 1;
    }
    loop {
        while let Some(&byte) = bytes.get(index) {
            if byte.is_ascii_whitespace() {
                index += 1;
            } else {
                break;
            }
        }
        match bytes.get(index) {
            None | Some(b'/') | Some(b'>') => return None,
            _ => {}
        }
        let name_start = index;
        while let Some(&byte) = bytes.get(index) {
            if byte == b'=' || byte.is_ascii_whitespace() {
                break;
            }
            index += 1;
        }
        let name = tag.get(name_start..index)?;
        while let Some(&byte) = bytes.get(index) {
            if byte.is_ascii_whitespace() {
                index += 1;
            } else {
                break;
            }
        }
        if bytes.get(index) != Some(&b'=') {
            return None;
        }
        index += 1;
        while let Some(&byte) = bytes.get(index) {
            if byte.is_ascii_whitespace() {
                index += 1;
            } else {
                break;
            }
        }
        let quote = match bytes.get(index).copied() {
            Some(b'"') => b'"',
            Some(b'\'') => b'\'',
            _ => return None,
        };
        index += 1;
        let value_start = index;
        while let Some(&byte) = bytes.get(index) {
            if byte == quote {
                break;
            }
            index += 1;
        }
        let value = tag.get(value_start..index)?;
        index += 1; // closing quote
        if name == wanted {
            return Some(xml_unescape(value));
        }
    }
}

// ---------------------------------------------------------------------------
// cell references
// ---------------------------------------------------------------------------

/// `(row, column)` (1-based) to an "A1" style reference.
fn cell_reference(row: usize, col: usize) -> String {
    let mut letters = String::new();
    let mut n = col;
    while n > 0 {
        let rem = (n - 1) % 26;
        letters.insert(0, (b'A' + rem as u8) as char);
        n = (n - 1) / 26;
    }
    format!("{letters}{row}")
}

/// Parses an "A1" style reference (case-insensitive, `$` allowed) into
/// `(row, column)`, enforcing Excel's limits.
fn parse_cell_reference(text: &str) -> Option<(usize, usize)> {
    let mut col = 0usize;
    let mut row = 0usize;
    let mut seen_digit = false;
    for c in text.chars() {
        match c {
            '$' => {}
            'A'..='Z' | 'a'..='z' => {
                if seen_digit {
                    return None;
                }
                col = col
                    .checked_mul(26)?
                    .checked_add((c.to_ascii_uppercase() as u8 - b'A') as usize + 1)?;
                if col > MAX_COLS {
                    return None;
                }
            }
            '0'..='9' => {
                seen_digit = true;
                row = row
                    .checked_mul(10)?
                    .checked_add((c as u8 - b'0') as usize)?;
                if row > MAX_ROWS {
                    return None;
                }
            }
            _ => return None,
        }
    }
    if col == 0 || row == 0 {
        None
    } else {
        Some((row, col))
    }
}

// ---------------------------------------------------------------------------
// XML part generation
// ---------------------------------------------------------------------------

/// One sheet of a workbook being built.
struct SheetData {
    name: String,
    rows: Vec<Vec<Json>>,
}

fn content_types_xml(sheet_count: usize, with_styles: bool) -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!("<Types xmlns=\"{CONTENT_TYPES_NS}\">"));
    out.push_str(
        "<Default Extension=\"rels\" \
         ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>",
    );
    out.push_str("<Default Extension=\"xml\" ContentType=\"application/xml\"/>");
    out.push_str(&format!(
        "<Override PartName=\"/xl/workbook.xml\" ContentType=\"{WORKBOOK_CONTENT_TYPE}\"/>"
    ));
    if with_styles {
        out.push_str(&format!(
            "<Override PartName=\"/xl/styles.xml\" ContentType=\"{STYLES_CONTENT_TYPE}\"/>"
        ));
    }
    for index in 1..=sheet_count {
        out.push_str(&format!(
            "<Override PartName=\"/xl/worksheets/sheet{index}.xml\" \
             ContentType=\"{SHEET_CONTENT_TYPE}\"/>"
        ));
    }
    out.push_str("</Types>");
    out
}

fn root_rels_xml() -> String {
    format!(
        "{XML_DECL}<Relationships xmlns=\"{PKG_REL_NS}\">\
         <Relationship Id=\"rId1\" Type=\"{OFFICE_DOCUMENT_REL_TYPE}\" \
         Target=\"xl/workbook.xml\"/></Relationships>"
    )
}

fn workbook_xml(sheets: &[SheetData]) -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!(
        "<workbook xmlns=\"{MAIN_NS}\" xmlns:r=\"{DOC_REL_NS}\"><sheets>"
    ));
    for (index, sheet) in sheets.iter().enumerate() {
        out.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{}\" r:id=\"rId{}\"/>",
            xml_escape(&sheet.name),
            index + 1,
            index + 1
        ));
    }
    out.push_str("</sheets></workbook>");
    out
}

fn workbook_rels_xml(sheets: &[SheetData], with_styles: bool) -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!("<Relationships xmlns=\"{PKG_REL_NS}\">"));
    for index in 1..=sheets.len() {
        out.push_str(&format!(
            "<Relationship Id=\"rId{index}\" Type=\"{WORKSHEET_REL_TYPE}\" \
             Target=\"worksheets/sheet{index}.xml\"/>"
        ));
    }
    if with_styles {
        out.push_str(&format!(
            "<Relationship Id=\"rId{}\" Type=\"{STYLES_REL_TYPE}\" Target=\"styles.xml\"/>",
            sheets.len() + 1
        ));
    }
    out.push_str("</Relationships>");
    out
}

fn sheet_xml(rows: &[Vec<Json>]) -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!("<worksheet xmlns=\"{MAIN_NS}\"><sheetData>"));
    for (row_index, row) in rows.iter().enumerate() {
        let row_number = row_index + 1;
        let mut cells = String::new();
        for (col_index, value) in row.iter().enumerate() {
            cells.push_str(&cell_xml(&cell_reference(row_number, col_index + 1), value));
        }
        // Empty rows are skipped; the explicit `r` keeps later rows aligned.
        if !cells.is_empty() {
            out.push_str(&format!("<row r=\"{row_number}\">{cells}</row>"));
        }
    }
    out.push_str("</sheetData></worksheet>");
    out
}

/// One `<c>` element for a JSON value (empty for `null`).
fn cell_xml(reference: &str, value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::Bool(flag) => {
            let number = if *flag { 1 } else { 0 };
            format!("<c r=\"{reference}\" t=\"b\"><v>{number}</v></c>")
        }
        Json::Number(raw) => match raw.parse::<f64>() {
            // Excel cannot represent NaN or infinity.
            Ok(number) if number.is_finite() => {
                format!("<c r=\"{reference}\"><v>{raw}</v></c>")
            }
            _ => text_cell(reference, raw),
        },
        Json::String(text) => text_cell(reference, text),
        other => text_cell(reference, &compact_json(other)),
    }
}

fn text_cell(reference: &str, text: &str) -> String {
    format!(
        "<c r=\"{reference}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>",
        xml_escape(text)
    )
}

/// One `<row>` element holding `fields`.
fn render_row(row: usize, fields: &[Json]) -> String {
    let mut cells = String::new();
    for (index, value) in fields.iter().enumerate() {
        cells.push_str(&cell_xml(&cell_reference(row, index + 1), value));
    }
    format!("<row r=\"{row}\">{cells}</row>")
}

// ---------------------------------------------------------------------------
// dates and styles
// ---------------------------------------------------------------------------

/// 1970-01-01 expressed as an Excel serial number.
const EXCEL_EPOCH_OFFSET: i64 = 25_569;

/// Parses a strict `YYYY-MM-DD` string into a real calendar date within
/// Excel's 1900-01-01 ..= 9999-12-31 range.
fn parse_iso_date(text: &str) -> Option<(i64, u32, u32)> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let mut digits = [0u32; 8];
    for (slot, index) in digits.iter_mut().zip([0, 1, 2, 3, 5, 6, 8, 9]) {
        let byte = *bytes.get(index)?;
        if !byte.is_ascii_digit() {
            return None;
        }
        *slot = u32::from(byte - b'0');
    }
    let year = i64::from(digits[0] * 1000 + digits[1] * 100 + digits[2] * 10 + digits[3]);
    let month = digits[4] * 10 + digits[5];
    let day = digits[6] * 10 + digits[7];
    if !(1900..=9999).contains(&year) || !(1..=12).contains(&month) || day < 1 {
        return None;
    }
    if day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's civil calendar algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * i64::from(shifted_month) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Excel serial number for a validated date. Excel keeps the fictitious
/// leap day 1900-02-29, so dates before 1900-03-01 are shifted by one.
fn date_serial(year: i64, month: u32, day: u32) -> i64 {
    let serial = days_from_civil(year, month, day) + EXCEL_EPOCH_OFFSET;
    if year < 1900 || (year == 1900 && month < 3) {
        serial - 1
    } else {
        serial
    }
}

/// Serial number for a `"YYYY-MM-DD"` cell string, if it is a real date.
fn text_date_serial(text: &str) -> Option<i64> {
    parse_iso_date(text).map(|(year, month, day)| date_serial(year, month, day))
}

/// A numeric date cell: serial value plus style 1 (built-in date format).
fn date_cell(reference: &str, serial: i64) -> String {
    format!("<c r=\"{reference}\" s=\"1\"><v>{serial}</v></c>")
}

/// Like [`sheet_xml`], but `"YYYY-MM-DD"` strings become date serials with
/// the date style. Returns the XML and whether any date cell was written.
fn sheet_xml_dated(rows: &[Vec<Json>]) -> (String, bool) {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!("<worksheet xmlns=\"{MAIN_NS}\"><sheetData>"));
    let mut used_dates = false;
    for (row_index, row) in rows.iter().enumerate() {
        let row_number = row_index + 1;
        let mut cells = String::new();
        for (col_index, value) in row.iter().enumerate() {
            let reference = cell_reference(row_number, col_index + 1);
            match value {
                Json::String(text) => match text_date_serial(text) {
                    Some(serial) => {
                        used_dates = true;
                        cells.push_str(&date_cell(&reference, serial));
                    }
                    None => cells.push_str(&text_cell(&reference, text)),
                },
                other => cells.push_str(&cell_xml(&reference, other)),
            }
        }
        if !cells.is_empty() {
            out.push_str(&format!("<row r=\"{row_number}\">{cells}</row>"));
        }
    }
    out.push_str("</sheetData></worksheet>");
    (out, used_dates)
}

/// Minimal styles part: two cell formats, index 0 (default) and index 1
/// (built-in date format, `numFmtId` 14).
fn styles_xml() -> String {
    let mut out = String::from(XML_DECL);
    out.push_str(&format!(
        "<styleSheet xmlns=\"{MAIN_NS}\">\
         <fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts>\
         <fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill>\
         <fill><patternFill patternType=\"gray125\"/></fill></fills>\
         <borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders>\
         <cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>\
         <cellXfs count=\"2\">\
         <xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>\
         <xf numFmtId=\"14\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\" applyNumberFormat=\"1\"/>\
         </cellXfs>\
         <cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>\
         </styleSheet>"
    ));
    out
}

// ---------------------------------------------------------------------------
// archive helpers
// ---------------------------------------------------------------------------

fn open_archive(bytes: Vec<u8>) -> Option<MemArchive> {
    match ZipArchive::new(Cursor::new(bytes)) {
        Ok(archive) if archive.len() <= MAX_ENTRIES => Some(archive),
        _ => None,
    }
}

/// Whether `bytes` is a readable zip archive within the entry-count limit.
fn is_archive(bytes: &[u8]) -> bool {
    match ZipArchive::new(Cursor::new(bytes)) {
        Ok(archive) => archive.len() <= MAX_ENTRIES,
        Err(_) => false,
    }
}

fn read_all(reader: &mut impl Read) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    reader.read_to_end(&mut data).ok()?;
    Some(data)
}

/// Reads one entry by name, falling back to a case-insensitive match.
/// Returns the entry's actual name together with its content.
fn find_entry(archive: &mut MemArchive, wanted: &str) -> Option<(String, Vec<u8>)> {
    if let Ok(mut file) = archive.by_name(wanted) {
        let name = file.name().ok()?.into_owned();
        return Some((name, read_all(&mut file)?));
    }
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).ok()?;
        let name = match file.name() {
            Ok(name) => name.into_owned(),
            Err(_) => continue,
        };
        if name.eq_ignore_ascii_case(wanted) {
            return Some((name, read_all(&mut file)?));
        }
    }
    None
}

fn read_entry(archive: &mut MemArchive, name: &str) -> Option<Vec<u8>> {
    find_entry(archive, name).map(|(_, data)| data)
}

/// Reads a UTF-8 entry, returning its actual name and text.
fn read_text_entry(archive: &mut MemArchive, name: &str) -> Option<(String, String)> {
    let (actual, data) = find_entry(archive, name)?;
    let text = String::from_utf8(data).ok()?;
    Some((actual, text))
}

/// Builds a zip archive from `(name, content)` pairs in order.
fn build_zip(parts: &[(String, Vec<u8>)]) -> Option<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in parts {
        writer
            .start_file(name.as_str(), SimpleFileOptions::default())
            .ok()?;
        writer.write_all(data).ok()?;
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

/// Rebuilds an archive replacing the entry named `target` and dropping
/// duplicate entries with that name. Other entries are copied verbatim.
fn replace_entry(bytes: Vec<u8>, target: &str, content: &[u8]) -> Option<Vec<u8>> {
    let mut archive = open_archive(bytes)?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let mut replaced = false;
    for index in 0..archive.len() {
        let file = archive.by_index(index).ok()?;
        if file.name_raw() == target.as_bytes() {
            if replaced {
                continue;
            }
            replaced = true;
            drop(file);
            writer
                .start_file(target, SimpleFileOptions::default())
                .ok()?;
            writer.write_all(content).ok()?;
        } else {
            writer.raw_copy_file(file).ok()?;
        }
    }
    if !replaced {
        return None;
    }
    writer.finish().ok().map(|cursor| cursor.into_inner())
}

// ---------------------------------------------------------------------------
// package navigation
// ---------------------------------------------------------------------------

/// Resolves an OPC relationship target against its source directory,
/// removing `.` and `..` segments and any leading `/`.
fn resolve_target(base_dir: &str, target: &str) -> Option<String> {
    let combined = if let Some(absolute) = target.strip_prefix('/') {
        absolute.to_string()
    } else if base_dir.is_empty() {
        target.to_string()
    } else {
        format!("{base_dir}/{target}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in combined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn split_path(path: &str) -> (String, String) {
    match path.rsplit_once('/') {
        Some((dir, file)) => (dir.to_string(), file.to_string()),
        None => (String::new(), path.to_string()),
    }
}

/// Relationship file belonging to a part: `xl/workbook.xml` ->
/// `xl/_rels/workbook.xml.rels`.
fn rels_path_for(part_path: &str) -> String {
    let (dir, file) = split_path(part_path);
    if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    }
}

/// Locates the main workbook part through `_rels/.rels`.
fn workbook_entry(archive: &mut MemArchive) -> Option<(String, String)> {
    let root_rels = read_text_entry(archive, "_rels/.rels")?.1;
    let mut target = None;
    for tag in opening_tags(&root_rels, "Relationship") {
        if attribute(tag, "Type").is_some_and(|kind| kind.ends_with("/officeDocument")) {
            target = attribute(tag, "Target");
            if target.is_some() {
                break;
            }
        }
    }
    let path = resolve_target("", &target?)?;
    read_text_entry(archive, &path)
}

/// Relationship id of a sheet by name (exact match first, then
/// case-insensitive).
fn sheet_relationship(workbook: &str, sheet_name: &str) -> Option<String> {
    let tags = opening_tags(workbook, "sheet");
    for tag in &tags {
        if attribute(tag, "name").as_deref() == Some(sheet_name) {
            return attribute(tag, "r:id");
        }
    }
    let wanted = sheet_name.to_lowercase();
    for tag in &tags {
        if attribute(tag, "name").is_some_and(|name| name.to_lowercase() == wanted) {
            return attribute(tag, "r:id");
        }
    }
    None
}

/// Resolves a sheet name to its worksheet entry (actual entry name and XML).
fn sheet_entry(archive: &mut MemArchive, sheet_name: &str) -> Option<(String, String)> {
    let (workbook_path, workbook) = workbook_entry(archive)?;
    let (workbook_dir, _) = split_path(&workbook_path);
    let rels = read_text_entry(archive, &rels_path_for(&workbook_path))?.1;
    let relationship_id = sheet_relationship(&workbook, sheet_name)?;
    for tag in opening_tags(&rels, "Relationship") {
        if attribute(tag, "Id").as_deref() != Some(relationship_id.as_str()) {
            continue;
        }
        if !attribute(tag, "Type").is_some_and(|kind| kind.ends_with("/worksheet")) {
            continue;
        }
        let target = match attribute(tag, "Target") {
            Some(target) => target,
            None => continue,
        };
        let path = resolve_target(&workbook_dir, &target)?;
        return read_text_entry(archive, &path);
    }
    None
}

/// Structural check used by `xlsx_validate`: the package opens, the core
/// parts exist and at least one worksheet relationship points at a part that
/// is really inside the archive.
fn is_valid_xlsx(bytes: &[u8]) -> bool {
    let mut archive = match open_archive(bytes.to_vec()) {
        Some(archive) => archive,
        None => return false,
    };
    if read_entry(&mut archive, "[Content_Types].xml").is_none() {
        return false;
    }
    if read_entry(&mut archive, "_rels/.rels").is_none() {
        return false;
    }
    let (workbook_path, workbook) = match workbook_entry(&mut archive) {
        Some(pair) => pair,
        None => return false,
    };
    if opening_tags(&workbook, "sheet").is_empty() {
        return false;
    }
    let (workbook_dir, _) = split_path(&workbook_path);
    let rels = match read_text_entry(&mut archive, &rels_path_for(&workbook_path)) {
        Some((_, text)) => text,
        None => return false,
    };
    for tag in opening_tags(&rels, "Relationship") {
        if !attribute(tag, "Type").is_some_and(|kind| kind.ends_with("/worksheet")) {
            continue;
        }
        if let Some(target) = attribute(tag, "Target") {
            if let Some(path) = resolve_target(&workbook_dir, &target) {
                if find_entry(&mut archive, &path).is_some() {
                    return true;
                }
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// workbook creation
// ---------------------------------------------------------------------------

fn create_from_rows(text: &str) -> Option<Vec<u8>> {
    let rows = rows_value(parse_json(text)?)?;
    check_rows(&rows)?;
    build_workbook(&[SheetData {
        name: "Sheet1".to_string(),
        rows,
    }])
}

fn create_from_dates(text: &str) -> Option<Vec<u8>> {
    let rows = rows_value(parse_json(text)?)?;
    check_rows(&rows)?;
    build_workbook_dated(&[SheetData {
        name: "Sheet1".to_string(),
        rows,
    }])
}

fn create_from_sheets(text: &str) -> Option<Vec<u8>> {
    let entries = match parse_json(text)? {
        Json::Object(entries) => entries,
        _ => return None,
    };
    if entries.is_empty() {
        return None;
    }
    let mut sheets: Vec<SheetData> = Vec::with_capacity(entries.len());
    for (name, value) in entries {
        valid_sheet_name(&name)?;
        if sheets
            .iter()
            .any(|sheet| sheet.name.to_lowercase() == name.to_lowercase())
        {
            return None;
        }
        let rows = rows_value(value)?;
        check_rows(&rows)?;
        sheets.push(SheetData { name, rows });
    }
    build_workbook(&sheets)
}

/// Excel's sheet name rules (length, forbidden characters, uniqueness is
/// checked by the caller).
fn valid_sheet_name(name: &str) -> Option<()> {
    let length = name.chars().count();
    if length == 0 || length > 31 {
        return None;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\'))
    {
        return None;
    }
    if name.starts_with('\'') || name.ends_with('\'') {
        return None;
    }
    Some(())
}

fn build_workbook(sheets: &[SheetData]) -> Option<Vec<u8>> {
    build_workbook_inner(sheets, false)
}

/// Builds a workbook whose `"YYYY-MM-DD"` strings become date cells. The
/// styles part is emitted only when at least one date was written.
fn build_workbook_dated(sheets: &[SheetData]) -> Option<Vec<u8>> {
    build_workbook_inner(sheets, true)
}

fn build_workbook_inner(sheets: &[SheetData], dates: bool) -> Option<Vec<u8>> {
    if sheets.is_empty() {
        return None;
    }
    let mut worksheets = Vec::with_capacity(sheets.len());
    let mut any_date = false;
    for (index, sheet) in sheets.iter().enumerate() {
        let xml = if dates {
            let (xml, used_dates) = sheet_xml_dated(&sheet.rows);
            any_date |= used_dates;
            xml
        } else {
            sheet_xml(&sheet.rows)
        };
        worksheets.push((
            format!("xl/worksheets/sheet{}.xml", index + 1),
            xml.into_bytes(),
        ));
    }
    let with_styles = dates && any_date;
    let mut parts: Vec<(String, Vec<u8>)> =
        Vec::with_capacity(sheets.len() + if with_styles { 5 } else { 4 });
    parts.push((
        "[Content_Types].xml".to_string(),
        content_types_xml(sheets.len(), with_styles).into_bytes(),
    ));
    parts.push(("_rels/.rels".to_string(), root_rels_xml().into_bytes()));
    parts.push((
        "xl/workbook.xml".to_string(),
        workbook_xml(sheets).into_bytes(),
    ));
    parts.push((
        "xl/_rels/workbook.xml.rels".to_string(),
        workbook_rels_xml(sheets, with_styles).into_bytes(),
    ));
    if with_styles {
        parts.push(("xl/styles.xml".to_string(), styles_xml().into_bytes()));
    }
    parts.extend(worksheets);
    build_zip(&parts)
}

// ---------------------------------------------------------------------------
// editing existing workbooks
// ---------------------------------------------------------------------------

/// Layout of one worksheet XML document.
struct SheetLayout {
    rows: Vec<RowSpan>,
    cells: Vec<CellSpan>,
    /// Byte range of `<sheetData/>` when it is an empty element.
    sheet_data_empty: Option<(usize, usize)>,
    /// Byte offset of `</sheetData>` when it exists.
    sheet_data_end: Option<usize>,
}

struct RowSpan {
    index: usize,
    start: usize,
    end: usize,
    /// Start of `</row>` (equal to `end` for a self-closing row).
    close_start: usize,
    self_closing: bool,
}

struct CellSpan {
    row: usize,
    col: usize,
    start: usize,
    end: usize,
}

/// Finds the closing tag of `name` starting the search at `from`, returning
/// the position just after it.
fn find_closing(xml: &str, name: &str, from: usize) -> Option<usize> {
    let mut pos = from;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        if tag.closing && tag.name == name {
            return Some(tag.end);
        }
    }
    None
}

/// Scans a worksheet into row and cell spans. Returns `None` for documents
/// without a sheet data container or with rows left open.
fn scan_sheet(xml: &str) -> Option<SheetLayout> {
    let mut rows: Vec<RowSpan> = Vec::new();
    let mut cells: Vec<CellSpan> = Vec::new();
    let mut current_row: Option<usize> = None;
    let mut last_row_index = 0usize;
    let mut last_col = 0usize;
    let mut open_row: Option<usize> = None;
    let mut sheet_data_end = None;
    let mut sheet_data_empty = None;
    let mut pos = 0;
    while let Some(tag) = next_tag(xml, pos) {
        pos = tag.end;
        match tag.name {
            "sheetData" if !tag.closing => {
                if tag.self_closing {
                    sheet_data_empty = Some((tag.start, tag.end));
                }
            }
            "sheetData" if tag.closing => {
                sheet_data_end = Some(tag.start);
            }
            "row" if !tag.closing => {
                if open_row.is_some() {
                    return None; // rows never nest
                }
                let index = attribute(tag.text, "r")
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|&value| value >= 1)
                    .unwrap_or(last_row_index + 1);
                last_row_index = index;
                current_row = Some(index);
                last_col = 0;
                rows.push(RowSpan {
                    index,
                    start: tag.start,
                    end: tag.end,
                    close_start: tag.end,
                    self_closing: tag.self_closing,
                });
                if tag.self_closing {
                    current_row = None;
                } else {
                    open_row = Some(rows.len() - 1);
                }
            }
            "row" if tag.closing => {
                if let Some(row) = open_row.take() {
                    rows[row].close_start = tag.start;
                    rows[row].end = tag.end;
                }
                current_row = None;
            }
            "c" if !tag.closing => {
                let row_index = current_row?;
                let (row, col) =
                    match attribute(tag.text, "r").and_then(|value| parse_cell_reference(&value)) {
                        Some(position) => position,
                        None => (row_index, last_col + 1),
                    };
                last_col = col;
                let end = if tag.self_closing {
                    tag.end
                } else {
                    find_closing(xml, "c", tag.end)?
                };
                cells.push(CellSpan {
                    row,
                    col,
                    start: tag.start,
                    end,
                });
                pos = end;
            }
            _ => {}
        }
    }
    if open_row.is_some() {
        return None;
    }
    if sheet_data_end.is_none() && sheet_data_empty.is_none() {
        return None;
    }
    Some(SheetLayout {
        rows,
        cells,
        sheet_data_empty,
        sheet_data_end,
    })
}

/// Applies non-overlapping `(start, end, replacement)` edits to `text`.
fn splice(text: &str, edits: &[(usize, usize, String)]) -> Option<String> {
    let mut order: Vec<usize> = (0..edits.len()).collect();
    order.sort_by_key(|&index| edits[index].0);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0usize;
    for index in order {
        let (start, end, replacement) = &edits[index];
        if *start < pos || end < start || *end > text.len() {
            return None;
        }
        out.push_str(text.get(pos..*start)?);
        out.push_str(replacement);
        pos = *end;
    }
    out.push_str(text.get(pos..)?);
    Some(out)
}

/// Highest row number used by rows or cells.
fn highest_row(layout: &SheetLayout) -> usize {
    layout
        .rows
        .iter()
        .map(|row| row.index)
        .chain(layout.cells.iter().map(|cell| cell.row))
        .max()
        .unwrap_or(0)
}

/// `xlsx_append_row`: appends one row to the end of `sheet_name`.
///
/// `fields_json` is a JSON array; each item becomes one cell (numbers stay
/// numeric, strings become inline strings, `null` leaves the cell empty).
fn append_row(bytes: Vec<u8>, sheet_name: &str, fields_json: &str) -> Option<Vec<u8>> {
    let fields = match parse_json(fields_json)? {
        Json::Array(fields) => fields,
        _ => return None,
    };
    if fields.len() > MAX_COLS {
        return None;
    }
    let mut archive = open_archive(bytes.clone())?;
    let (entry_name, xml) = sheet_entry(&mut archive, sheet_name)?;
    drop(archive);
    let layout = scan_sheet(&xml)?;
    let next_row = highest_row(&layout).checked_add(1)?;
    if next_row > MAX_ROWS {
        return None;
    }
    let row_xml = render_row(next_row, &fields);
    let updated = if let Some((start, end)) = layout.sheet_data_empty {
        // `<sheetData/>` has to be expanded first.
        splice(
            &xml,
            &[(start, end, format!("<sheetData>{row_xml}</sheetData>"))],
        )?
    } else {
        let at = layout.sheet_data_end?;
        splice(&xml, &[(at, at, row_xml)])?
    };
    replace_entry(bytes, &entry_name, updated.as_bytes())
}

/// `xlsx_set_cell`: writes `value` into `cell` of `sheet_name`, replacing the
/// cell, inserting it into an existing row, or creating the row.
///
/// The SQL type of `value` decides the cell type: INTEGER/REAL become numeric
/// cells and TEXT becomes an inline string. NULL and BLOB yield a NULL
/// result, as do malformed cell references and unknown sheets.
fn set_cell(bytes: Vec<u8>, sheet_name: &str, cell: &str, value: &CellValue) -> Option<Vec<u8>> {
    let (row, col) = parse_cell_reference(cell)?;
    let mut archive = open_archive(bytes.clone())?;
    let (entry_name, xml) = sheet_entry(&mut archive, sheet_name)?;
    drop(archive);
    let layout = scan_sheet(&xml)?;
    let reference = cell_reference(row, col);
    let new_cell = match value {
        CellValue::Number(raw) => format!("<c r=\"{reference}\"><v>{raw}</v></c>"),
        CellValue::Text(text) => text_cell(&reference, text),
    };
    let updated = if let Some(existing) = layout
        .cells
        .iter()
        .find(|existing| existing.row == row && existing.col == col)
    {
        splice(&xml, &[(existing.start, existing.end, new_cell)])?
    } else if let Some(row_span) = layout.rows.iter().find(|span| span.index == row) {
        if row_span.self_closing {
            // `<row .../>` becomes `<row ...>cell</row>`.
            let row_text = xml.get(row_span.start..row_span.end)?;
            let open = row_text.strip_suffix("/>")?;
            splice(
                &xml,
                &[(
                    row_span.start,
                    row_span.end,
                    format!("{open}>{new_cell}</row>"),
                )],
            )?
        } else {
            // Insert in column order: before the first wider cell, else at
            // the end of the row.
            let insert_at = layout
                .cells
                .iter()
                .filter(|existing| existing.row == row && existing.col > col)
                .map(|existing| existing.start)
                .min()
                .unwrap_or(row_span.close_start);
            splice(&xml, &[(insert_at, insert_at, new_cell)])?
        }
    } else {
        // The row does not exist yet: insert a new row in row order.
        let row_xml = format!("<row r=\"{row}\">{new_cell}</row>");
        if let Some((start, end)) = layout.sheet_data_empty {
            splice(
                &xml,
                &[(start, end, format!("<sheetData>{row_xml}</sheetData>"))],
            )?
        } else {
            let insert_at = layout
                .rows
                .iter()
                .find(|span| span.index > row)
                .map(|span| span.start)
                .unwrap_or(layout.sheet_data_end?);
            splice(&xml, &[(insert_at, insert_at, row_xml)])?
        }
    };
    replace_entry(bytes, &entry_name, updated.as_bytes())
}

/// `xlsx_set_row`: replaces the whole row `row_number` of `sheet_name` with
/// `fields_json` (a JSON array, same cell rules as `xlsx_append_row`).
///
/// An existing row is replaced in place (keeping its position), a missing row
/// is inserted in row order. Invalid rows, sheets or JSON return NULL.
fn set_row(
    bytes: Vec<u8>,
    sheet_name: &str,
    row_number: i64,
    fields_json: &str,
) -> Option<Vec<u8>> {
    let row = usize::try_from(row_number).ok()?;
    if row == 0 || row > MAX_ROWS {
        return None;
    }
    let fields = match parse_json(fields_json)? {
        Json::Array(fields) => fields,
        _ => return None,
    };
    if fields.len() > MAX_COLS {
        return None;
    }
    let mut archive = open_archive(bytes.clone())?;
    let (entry_name, xml) = sheet_entry(&mut archive, sheet_name)?;
    drop(archive);
    let layout = scan_sheet(&xml)?;
    let row_xml = render_row(row, &fields);
    let updated = if let Some(span) = layout.rows.iter().find(|span| span.index == row) {
        splice(&xml, &[(span.start, span.end, row_xml)])?
    } else if let Some((start, end)) = layout.sheet_data_empty {
        splice(
            &xml,
            &[(start, end, format!("<sheetData>{row_xml}</sheetData>"))],
        )?
    } else {
        let insert_at = layout
            .rows
            .iter()
            .find(|span| span.index > row)
            .map(|span| span.start)
            .unwrap_or(layout.sheet_data_end?);
        splice(&xml, &[(insert_at, insert_at, row_xml)])?
    };
    replace_entry(bytes, &entry_name, updated.as_bytes())
}

/// `xlsx_write_to_file`: writes a readable zip blob to `path` and returns the
/// byte count. NULL when the path is empty, the blob is not an archive, or
/// the write fails.
fn write_to_file(bytes: Vec<u8>, path: &str) -> Option<i64> {
    if path.is_empty() || !is_archive(&bytes) {
        return None;
    }
    std::fs::write(path, &bytes).ok()?;
    i64::try_from(bytes.len()).ok()
}

#[cfg(test)]
mod tests {
    use rusqlite::{params, Connection};

    use super::*;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        // The reader module provides `xlsx_get`, used for round-trip checks.
        crate::modules::xlsx_read::register(&conn)?;
        Ok(conn)
    }

    /// Entry names of an archive, in archive order.
    fn entry_names(blob: &[u8]) -> std::result::Result<Vec<String>, Box<dyn std::error::Error>> {
        let mut archive = ZipArchive::new(Cursor::new(blob.to_vec()))?;
        let mut names = Vec::with_capacity(archive.len());
        for index in 0..archive.len() {
            let file = archive.by_index(index)?;
            names.push(file.name()?.into_owned());
        }
        Ok(names)
    }

    /// One entry decoded as UTF-8 text.
    fn entry(blob: &[u8], name: &str) -> std::result::Result<String, Box<dyn std::error::Error>> {
        let mut archive = ZipArchive::new(Cursor::new(blob.to_vec()))?;
        let mut file = archive.by_name(name)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        Ok(String::from_utf8(data)?)
    }

    #[test]
    fn create_writes_minimal_package() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            "select xlsx_create(?1)",
            params![r#"[["name","age"],["Alice & Bob",30],["",-1.5],[]]"#],
            |row| row.get(0),
        )?;
        assert_eq!(
            entry_names(&blob)?.join(","),
            "[Content_Types].xml,_rels/.rels,xl/workbook.xml,\
             xl/_rels/workbook.xml.rels,xl/worksheets/sheet1.xml"
        );
        let sheet = entry(&blob, "xl/worksheets/sheet1.xml")?;
        assert!(sheet
            .contains(r#"<c r="A1" t="inlineStr"><is><t xml:space="preserve">name</t></is></c>"#));
        assert!(sheet.contains(r#"<c r="B2"><v>30</v></c>"#));
        assert!(sheet.contains(
            r#"<c r="A2" t="inlineStr"><is><t xml:space="preserve">Alice &amp; Bob</t></is></c>"#
        ));
        assert!(sheet.contains(r#"<c r="B3"><v>-1.5</v></c>"#));
        // The empty row is skipped but the next row keeps its index.
        assert!(!sheet.contains(r#"<row r="4">"#));
        let workbook = entry(&blob, "xl/workbook.xml")?;
        assert!(workbook.contains(r#"<sheet name="Sheet1" sheetId="1" r:id="rId1"/>"#));
        let content_types = entry(&blob, "[Content_Types].xml")?;
        assert!(content_types.contains(
            r#"<Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>"#
        ));
        let valid: i64 =
            db.query_row("select xlsx_validate(?1)", params![blob], |row| row.get(0))?;
        assert_eq!(valid, 1);
        Ok(())
    }

    #[test]
    fn create_sheets_writes_one_part_per_sheet(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            "select xlsx_create_sheets(?1)",
            params![r#"{"Data": [["x", 1]], "Notes": [["y"]]}"#],
            |row| row.get(0),
        )?;
        let workbook = entry(&blob, "xl/workbook.xml")?;
        assert!(workbook.contains(r#"<sheet name="Data" sheetId="1" r:id="rId1"/>"#));
        assert!(workbook.contains(r#"<sheet name="Notes" sheetId="2" r:id="rId2"/>"#));
        let rels = entry(&blob, "xl/_rels/workbook.xml.rels")?;
        assert!(rels.contains(r#"Target="worksheets/sheet2.xml""#));
        let second = entry(&blob, "xl/worksheets/sheet2.xml")?;
        assert!(second
            .contains(r#"<c r="A1" t="inlineStr"><is><t xml:space="preserve">y</t></is></c>"#));
        let valid: i64 =
            db.query_row("select xlsx_validate(?1)", params![blob], |row| row.get(0))?;
        assert_eq!(valid, 1);

        // Names are validated: forbidden characters and duplicates fail.
        let bad_chars: Option<Vec<u8>> = db.query_row(
            "select xlsx_create_sheets(?1)",
            params![r#"{"a/b": []}"#],
            |row| row.get(0),
        )?;
        assert!(bad_chars.is_none());
        let duplicates: Option<Vec<u8>> = db.query_row(
            "select xlsx_create_sheets(?1)",
            params![r#"{"Data": [], "data": []}"#],
            |row| row.get(0),
        )?;
        assert!(duplicates.is_none());
        Ok(())
    }

    #[test]
    fn append_row_adds_a_row_at_the_end() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> =
            db.query_row(r#"select xlsx_create('[["a","b"]]')"#, [], |row| row.get(0))?;
        let appended: Vec<u8> = db.query_row(
            "select xlsx_append_row(?1, 'Sheet1', ?2)",
            params![blob, r#"["c", 2]"#],
            |row| row.get(0),
        )?;
        let sheet = entry(&appended, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(
            r#"<row r="2"><c r="A2" t="inlineStr"><is><t xml:space="preserve">c</t></is></c><c r="B2"><v>2</v></c></row>"#
        ));
        assert!(sheet.contains(r#"<row r="1">"#));
        let valid: i64 = db.query_row(
            "select xlsx_validate(?1)",
            params![appended.clone()],
            |row| row.get(0),
        )?;
        assert_eq!(valid, 1);

        let unknown: Option<Vec<u8>> = db.query_row(
            "select xlsx_append_row(?1, 'Nope', '[]')",
            params![appended.clone()],
            |row| row.get(0),
        )?;
        assert!(unknown.is_none());
        let malformed: Option<Vec<u8>> = db.query_row(
            "select xlsx_append_row(?1, 'Sheet1', '{\"a\":1}')",
            params![appended],
            |row| row.get(0),
        )?;
        assert!(malformed.is_none());
        Ok(())
    }

    #[test]
    fn set_cell_replaces_inserts_and_adds_rows(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> =
            db.query_row(r#"select xlsx_create('[["a","b"]]')"#, [], |row| row.get(0))?;
        // Replace an existing cell.
        let replaced: Vec<u8> = db.query_row(
            "select xlsx_set_cell(?1, 'Sheet1', 'B1', 42)",
            params![blob],
            |row| row.get(0),
        )?;
        let sheet = entry(&replaced, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(r#"<c r="B1"><v>42</v></c>"#));
        assert!(!sheet.contains(">b</t>"));
        // Insert a cell into an existing row, after the last cell.
        let widened: Vec<u8> = db.query_row(
            "select xlsx_set_cell(?1, 'Sheet1', 'C1', 'x')",
            params![replaced],
            |row| row.get(0),
        )?;
        let sheet = entry(&widened, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(r#"<c r="C1" t="inlineStr">"#));
        let b1 = sheet.find(r#"<c r="B1">"#).unwrap_or(usize::MAX);
        let c1 = sheet.find(r#"<c r="C1""#).unwrap_or(usize::MAX);
        assert!(b1 < c1);
        // Add rows out of order: 3 first, then 2 in between.
        let row3: Vec<u8> = db.query_row(
            "select xlsx_set_cell(?1, 'Sheet1', 'A3', 'z')",
            params![widened],
            |row| row.get(0),
        )?;
        let row2: Vec<u8> = db.query_row(
            "select xlsx_set_cell(?1, 'Sheet1', 'A2', '<&>')",
            params![row3],
            |row| row.get(0),
        )?;
        let sheet = entry(&row2, "xl/worksheets/sheet1.xml")?;
        let first = sheet.find(r#"<row r="1">"#).unwrap_or(usize::MAX);
        let second = sheet.find(r#"<row r="2">"#).unwrap_or(usize::MAX);
        let third = sheet.find(r#"<row r="3">"#).unwrap_or(usize::MAX);
        assert!(first < second && second < third);
        assert!(sheet.contains("&lt;&amp;&gt;"));
        let valid: i64 =
            db.query_row("select xlsx_validate(?1)", params![row2.clone()], |row| {
                row.get(0)
            })?;
        assert_eq!(valid, 1);

        // Invalid references and unknown sheets return NULL.
        let bad_ref: Option<Vec<u8>> = db.query_row(
            "select xlsx_set_cell(?1, 'Sheet1', 'nope', 1)",
            params![row2.clone()],
            |row| row.get(0),
        )?;
        assert!(bad_ref.is_none());
        let bad_sheet: Option<Vec<u8>> = db.query_row(
            "select xlsx_set_cell(?1, 'Nope', 'A1', 1)",
            params![row2],
            |row| row.get(0),
        )?;
        assert!(bad_sheet.is_none());
        Ok(())
    }

    #[test]
    fn validate_write_to_file_and_invalid_inputs(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> =
            db.query_row(r#"select xlsx_create('[["x"]]')"#, [], |row| row.get(0))?;
        let path = std::env::temp_dir().join(format!(
            "sqlite_everything_xlsx_write_{}.xlsx",
            std::process::id()
        ));
        let path_text = path.to_string_lossy().into_owned();
        let written: i64 = db.query_row(
            "select xlsx_write_to_file(?1, ?2)",
            params![blob.clone(), path_text],
            |row| row.get(0),
        )?;
        assert_eq!(written as usize, blob.len());
        assert_eq!(std::fs::read(&path)?, blob);
        std::fs::remove_file(&path)?;

        // A non-zip blob cannot be written; a broken zip is simply invalid.
        let not_zip: i64 = db.query_row(
            "select xlsx_write_to_file(x'deadbeef', 'should-not-exist.xlsx') is null",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(not_zip, 1);
        let garbage: i64 =
            db.query_row("select xlsx_validate(x'deadbeef')", [], |row| row.get(0))?;
        assert_eq!(garbage, 0);
        let null_in: i64 =
            db.query_row("select xlsx_validate(null) is null", [], |row| row.get(0))?;
        assert_eq!(null_in, 1);

        // Malformed JSON and wrong JSON shapes return NULL.
        let nulls: (i64, i64, i64, i64, i64) = db.query_row(
            "select xlsx_create('not json') is null, \
             xlsx_create('{\"a\":1}') is null, \
             xlsx_create('[1,2]') is null, \
             xlsx_create_sheets('[]') is null, \
             xlsx_create_sheets('[[]]') is null",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        assert_eq!(nulls, (1, 1, 1, 1, 1));
        Ok(())
    }

    #[test]
    fn column_references_convert() {
        assert_eq!(cell_reference(1, 1), "A1");
        assert_eq!(cell_reference(1, 26), "Z1");
        assert_eq!(cell_reference(1, 27), "AA1");
        assert_eq!(cell_reference(1, 52), "AZ1");
        assert_eq!(cell_reference(1, 53), "BA1");
        assert_eq!(cell_reference(1, 702), "ZZ1");
        assert_eq!(cell_reference(1, 703), "AAA1");
        assert_eq!(cell_reference(10, 16_384), "XFD10");
        // Letters and the parser are inverses of each other.
        for (row, col) in [(1, 1), (3, 27), (7, 702), (1_048_576, 16_384)] {
            assert_eq!(
                parse_cell_reference(&cell_reference(row, col)),
                Some((row, col))
            );
        }
    }

    #[test]
    fn xml_escape_is_one_pass_and_strips_invalid_chars() {
        assert_eq!(xml_escape(""), "");
        assert_eq!(xml_escape("plain text"), "plain text");
        assert_eq!(
            xml_escape("a&b<c>d\"e'f"),
            "a&amp;b&lt;c&gt;d&quot;e&apos;f"
        );
        assert_eq!(xml_escape("日本語 & é"), "日本語 &amp; é");
        // Control characters that XML 1.0 forbids are dropped, tab/newline
        // are kept.
        assert_eq!(xml_escape("x\u{0}y\u{1}z\t\n"), "xyz\t\n");
        assert_eq!(xml_escape("\u{fffe}\u{ffff}"), "");
    }

    #[test]
    fn zip_entries_stay_deflated() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            r#"select xlsx_create('[["compressed data compressed data compressed data"]]')"#,
            [],
            |row| row.get(0),
        )?;
        // The local file header stores the compression method as a u16 at
        // offset 8; 8 is "deflate".
        let method = blob
            .get(8..10)
            .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
            .map(u16::from_le_bytes);
        assert_eq!(method, Some(8));
        Ok(())
    }

    #[test]
    fn create_dates_writes_serials_with_date_style(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            "select xlsx_create_dates(?1)",
            params![
                r#"[
                    ["date", "note"],
                    ["2024-01-01", "x"],
                    ["1900-01-01", 2],
                    ["1900-03-01"],
                    ["2024-02-29"],
                    ["2023-02-29"],
                    ["not a date"]
                ]"#
            ],
            |row| row.get(0),
        )?;
        let sheet = entry(&blob, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(r#"<c r="A2" s="1"><v>45292</v></c>"#));
        assert!(sheet.contains(r#"<c r="A3" s="1"><v>1</v></c>"#));
        assert!(sheet.contains(r#"<c r="A4" s="1"><v>61</v></c>"#));
        assert!(sheet.contains(r#"<c r="A5" s="1"><v>45351</v></c>"#));
        // Plain numbers stay numeric without a style.
        assert!(sheet.contains(r#"<c r="B3"><v>2</v></c>"#));
        // 2023-02-29 does not exist and stays text.
        assert!(sheet.contains(r#"<c r="A6" t="inlineStr">"#));
        assert!(sheet.contains(r#"<c r="A7" t="inlineStr">"#));
        let styles = entry(&blob, "xl/styles.xml")?;
        assert!(styles.contains(r#"numFmtId="14""#));
        let content_types = entry(&blob, "[Content_Types].xml")?;
        assert!(content_types.contains(r#"PartName="/xl/styles.xml""#));
        let rels = entry(&blob, "xl/_rels/workbook.xml.rels")?;
        assert!(rels.contains(r#"Target="styles.xml""#));
        // Round trip through the reader module: the serial is read back.
        let valid: i64 =
            db.query_row("select xlsx_validate(?1)", params![blob.clone()], |row| {
                row.get(0)
            })?;
        assert_eq!(valid, 1);
        let read_back: String = db.query_row(
            "select xlsx_get(?1, 'Sheet1', 'A2')",
            params![blob],
            |row| row.get(0),
        )?;
        assert_eq!(read_back, "45292");

        // Without any date string no styles part is written.
        let plain: Vec<u8> =
            db.query_row(r#"select xlsx_create_dates('[["x", 1]]')"#, [], |row| {
                row.get(0)
            })?;
        assert!(!entry_names(&plain)?.contains(&"xl/styles.xml".to_string()));
        Ok(())
    }

    #[test]
    fn set_row_replaces_and_inserts_rows() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let db = db()?;
        let blob: Vec<u8> = db.query_row(
            r#"select xlsx_create('[["a","b"],["c","d"],["e","f"]]')"#,
            [],
            |row| row.get(0),
        )?;
        // Replace a whole existing row in place.
        let replaced: Vec<u8> = db.query_row(
            "select xlsx_set_row(?1, 'Sheet1', 2, '[\"new\", 42]')",
            params![blob],
            |row| row.get(0),
        )?;
        let sheet = entry(&replaced, "xl/worksheets/sheet1.xml")?;
        assert!(sheet.contains(
            r#"<row r="2"><c r="A2" t="inlineStr"><is><t xml:space="preserve">new</t></is></c><c r="B2"><v>42</v></c></row>"#
        ));
        assert!(!sheet.contains(">c</t>"));
        assert!(!sheet.contains(">d</t>"));
        assert!(sheet.contains(r#"<row r="1">"#));
        assert!(sheet.contains(r#"<row r="3">"#));
        // Insert a missing row in row order.
        let inserted: Vec<u8> = db.query_row(
            "select xlsx_set_row(?1, 'Sheet1', 4, '[\"tail\"]')",
            params![replaced.clone()],
            |row| row.get(0),
        )?;
        let sheet = entry(&inserted, "xl/worksheets/sheet1.xml")?;
        let second = sheet.find(r#"<row r="2">"#).unwrap_or(usize::MAX);
        let third = sheet.find(r#"<row r="3">"#).unwrap_or(usize::MAX);
        let fourth = sheet.find(r#"<row r="4">"#).unwrap_or(usize::MAX);
        assert!(second < third && third < fourth);
        let valid: i64 = db.query_row(
            "select xlsx_validate(?1)",
            params![inserted.clone()],
            |row| row.get(0),
        )?;
        assert_eq!(valid, 1);
        let read_back: String = db.query_row(
            "select xlsx_get(?1, 'Sheet1', 'B2')",
            params![inserted],
            |row| row.get(0),
        )?;
        assert_eq!(read_back, "42");

        // Out-of-range rows, unknown sheets and malformed fields are NULL.
        let bad: (i64, i64, i64, i64) = db.query_row(
            "select xlsx_set_row(?1, 'Sheet1', 0, '[]') is null, \
             xlsx_set_row(?1, 'Nope', 1, '[]') is null, \
             xlsx_set_row(?1, 'Sheet1', 1, '{\"a\":1}') is null, \
             xlsx_set_row(?1, 'Sheet1', 1.5, '[]') is null",
            params![replaced],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(bad, (1, 1, 1, 1));
        Ok(())
    }
}
