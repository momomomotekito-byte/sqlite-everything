//! Terminal and presentation helpers: ANSI colors, ASCII tables, progress
//! bars, sparklines, bar charts and human-readable sizes.
//!
//! Every function is a pure transformation built only on `std` and
//! `rusqlite`. Widths are measured in terminal cells: East Asian wide
//! characters count as two, combining marks as zero, everything else as one.

use crate::util::{flags, int, num, s};
use rusqlite::{functions::Context, types::Value, Result};

/// Upper bound for bar widths so hostile input cannot allocate huge strings.
const MAX_BAR_WIDTH: usize = 1000;

/// Block characters used by `sparkline`, from lowest to highest.
const SPARK_BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Units for `human_bytes` (1024-based).
const BYTE_UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];

/// Units for `human_count` (1000-based); the first unit is empty.
const COUNT_UNITS: [&str; 6] = ["", "K", "M", "B", "T", "P"];

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("ansi_color", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let requested = ansi_code_arg(ctx, 1)?;
        match resolve_sgr(&requested) {
            Some(code) => Ok(ansi_color(&text, &code)),
            None => Err(crate::util::err("unknown ANSI code or color name")),
        }
    })?;
    db.create_scalar_function("ansi_256", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let n = int(ctx, 1)?;
        if !(0..=255).contains(&n) {
            return Err(crate::util::err(
                "ansi_256 expects a color index in 0..=255",
            ));
        }
        Ok(ansi_256(&text, n as u8))
    })?;
    db.create_scalar_function("ansi_clean", 1, flags(), |ctx| Ok(ansi_clean(&s(ctx, 0)?)))?;
    db.create_scalar_function("table_render", 2, flags(), |ctx| {
        table_render(&s(ctx, 0)?, &s(ctx, 1)?)
    })?;
    db.create_scalar_function("progress_bar", 3, flags(), |ctx| {
        let value = num(ctx, 0)?;
        let max = num(ctx, 1)?;
        let width = int(ctx, 2)?;
        let width = usize::try_from(width.max(0)).map_or(MAX_BAR_WIDTH, |w| w.min(MAX_BAR_WIDTH));
        Ok(progress_bar(value, max, width))
    })?;
    db.create_scalar_function("sparkline", 1, flags(), |ctx| Ok(sparkline(&s(ctx, 0)?)))?;
    db.create_scalar_function("bar_chart", 2, flags(), |ctx| {
        let numbers = s(ctx, 0)?;
        let width = int(ctx, 1)?;
        let width = usize::try_from(width.max(0)).map_or(0, |w| w.min(200));
        Ok(bar_chart(&numbers, width))
    })?;
    db.create_scalar_function("human_bytes", 1, flags(), |ctx| {
        let n = num(ctx, 0)?;
        if !n.is_finite() {
            return Err(crate::util::err("expected a finite number"));
        }
        Ok(human_bytes(n))
    })?;
    db.create_scalar_function("human_count", 1, flags(), |ctx| {
        let n = num(ctx, 0)?;
        if !n.is_finite() {
            return Err(crate::util::err("expected a finite number"));
        }
        Ok(human_count(n))
    })?;
    db.create_scalar_function("colorize_status", 1, flags(), |ctx| {
        Ok(colorize_status(int(ctx, 0)?))
    })?;
    Ok(())
}

/// Reads the code argument of `ansi_color` as text.
///
/// SQLite passes `31` as INTEGER and `'red'` as TEXT, so both storage classes
/// (and REAL, for expressions such as `30 + 1.0`) are accepted here.
fn ansi_code_arg(ctx: &Context<'_>, i: usize) -> Result<String> {
    match ctx.get::<Value>(i)? {
        Value::Text(text) => Ok(text),
        Value::Integer(code) => Ok(code.to_string()),
        Value::Real(code) => Ok(format!("{code}")),
        _ => Err(crate::util::err("expected an ANSI code or color name")),
    }
}

/// Resolves a numeric SGR code or a color/style name to a `;`-joined code.
///
/// Numeric input is passed through (compound sequences such as `1;31` are
/// valid SGR), and names can be combined (`"bold red"` -> `1;31`). Unknown
/// names return `None`.
fn resolve_sgr(requested: &str) -> Option<String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return None;
    }
    let numeric = requested
        .split(';')
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    if numeric {
        return Some(requested.to_string());
    }
    let mut codes = Vec::new();
    for part in requested.split(|c: char| c == ';' || c == ',' || c == ' ') {
        if part.is_empty() {
            continue;
        }
        if part.chars().all(|c| c.is_ascii_digit()) {
            codes.push(part.to_string());
        } else {
            codes.push(sgr_name(part)?.to_string());
        }
    }
    if codes.is_empty() {
        None
    } else {
        Some(codes.join(";"))
    }
}

/// Maps a color or style name to its SGR code.
///
/// Matching is case-insensitive and `-` is treated like `_`, so both
/// `bright_red` and `Bright-Red` work.
fn sgr_name(name: &str) -> Option<&'static str> {
    let normalized = name.to_ascii_lowercase().replace('-', "_");
    Some(match normalized.as_str() {
        "reset" => "0",
        "bold" => "1",
        "dim" => "2",
        "italic" => "3",
        "underline" => "4",
        "blink" => "5",
        "reverse" => "7",
        "hidden" => "8",
        "strike" | "strikethrough" => "9",
        "black" => "30",
        "red" => "31",
        "green" => "32",
        "yellow" => "33",
        "blue" => "34",
        "magenta" => "35",
        "cyan" => "36",
        "white" => "37",
        "bright_black" | "gray" | "grey" => "90",
        "bright_red" => "91",
        "bright_green" => "92",
        "bright_yellow" => "93",
        "bright_blue" => "94",
        "bright_magenta" => "95",
        "bright_cyan" => "96",
        "bright_white" => "97",
        _ => return None,
    })
}

/// Wraps `text` in an SGR sequence: `ansi_color("hi", "31")` becomes
/// `"\u{1b}[31mhi\u{1b}[0m"`.
pub fn ansi_color(text: &str, code: &str) -> String {
    format!("\u{1b}[{code}m{text}\u{1b}[0m")
}

/// Wraps `text` in a 256-color foreground sequence (`38;5;n`).
pub fn ansi_256(text: &str, n: u8) -> String {
    format!("\u{1b}[38;5;{n}m{text}\u{1b}[0m")
}

/// Removes ANSI escape sequences (SGR colors, cursor codes, OSC
/// hyperlinks/titles, ...) and keeps only the visible text.
///
/// The `text_wide` module already provides `ansi_strip`; this copy is kept
/// here under the SQL name `ansi_clean` so `terminal` stays self-contained
/// (`std` + `rusqlite` only) and does not depend on the `text_wide` feature.
/// The two names also stay distinct when both modules are registered.
pub fn ansi_clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            // CSI: ESC '[' parameters/intermediates, final byte 0x40..=0x7e.
            Some('[') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            // OSC: ESC ']' ... terminated by BEL or ST (ESC '\').
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        if chars.peek().copied() == Some('\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Two-character escape such as ESC 'M'.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Approximate terminal display width of one character.
///
/// Zero for control, combining and zero-width characters, two for East Asian
/// wide/fullwidth characters and emoji, one otherwise. The tables are a
/// compact approximation of Unicode East Asian Width, which is accurate
/// enough for aligning tables.
fn char_width(c: char) -> usize {
    let cp = c as u32;
    match cp {
        0x00..=0x1F | 0x7F..=0x9F => 0,
        0x0300..=0x036F
        | 0x0483..=0x0489
        | 0x0591..=0x05BD
        | 0x0610..=0x061A
        | 0x064B..=0x065F
        | 0x0670
        | 0x06D6..=0x06DC
        | 0x0E31
        | 0x0E34..=0x0E3A
        | 0x0E47..=0x0E4E
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x200B..=0x200F
        | 0x20D0..=0x20FF
        | 0x2060..=0x2064
        | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F
        | 0x1F3FB..=0x1F3FF
        | 0xE0100..=0xE01EF => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xA960..=0xA97F
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x16FE0..=0x16FFF
        | 0x17000..=0x18AFF
        | 0x1B000..=0x1B2FF
        | 0x1F000..=0x1FAFF
        | 0x20000..=0x2FFFD
        | 0x30000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Sum of the cell widths of every character in `s`.
fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Widest visual line of a (possibly multi-line, possibly colored) cell.
fn block_width(cell: &str) -> usize {
    cell.split('\n')
        .map(|line| display_width(&ansi_clean(line)))
        .fold(0, usize::max)
}

/// Renders a JSON array of arrays as an ASCII table with a header row.
///
/// `headers` is a comma-separated list; an empty string means no header row.
/// Column widths are measured in terminal cells after stripping ANSI escapes,
/// so CJK text and colored cells stay aligned. Cells may contain newlines and
/// are padded to the same height. Objects and nested arrays inside cells are
/// rendered as compact JSON.
pub fn table_render(rows_json: &str, headers: &str) -> Result<String> {
    let parsed = parse_json(rows_json)?;
    let raw_rows = match parsed {
        Json::Array(rows) => rows,
        _ => return Err(crate::util::err("rows must be a JSON array of arrays")),
    };
    let mut rows: Vec<Vec<String>> = Vec::with_capacity(raw_rows.len());
    for row in &raw_rows {
        match row {
            Json::Array(cells) => rows.push(cells.iter().map(json_cell).collect()),
            _ => return Err(crate::util::err("each row must be a JSON array")),
        }
    }
    let header_cells: Vec<String> = if headers.trim().is_empty() {
        Vec::new()
    } else {
        headers.split(',').map(|h| h.trim().to_string()).collect()
    };
    Ok(render_table(&header_cells, &rows))
}

/// Lays out already-stringified rows around the widest cell per column.
fn render_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let cols = headers
        .len()
        .max(rows.iter().map(Vec::len).fold(0, usize::max));
    if cols == 0 {
        return String::new();
    }
    let mut widths = vec![0usize; cols];
    for (i, header) in headers.iter().enumerate() {
        widths[i] = widths[i].max(block_width(header));
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            if i < cols {
                widths[i] = widths[i].max(block_width(cell));
            }
        }
    }
    let mut out = String::new();
    out.push_str(&border(&widths));
    if !headers.is_empty() {
        push_row(&mut out, headers, &widths);
        out.push_str(&border(&widths));
    }
    if !rows.is_empty() {
        for row in rows {
            let mut cells = Vec::with_capacity(cols);
            for i in 0..cols {
                cells.push(match row.get(i) {
                    Some(cell) => cell.clone(),
                    None => String::new(),
                });
            }
            push_row(&mut out, &cells, &widths);
        }
        out.push_str(&border(&widths));
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}

/// One `+---+---+` separator line, including its trailing newline.
fn border(widths: &[usize]) -> String {
    let mut out = String::from("+");
    for width in widths {
        out.push_str(&"-".repeat(width + 2));
        out.push('+');
    }
    out.push('\n');
    out
}

/// Appends one logical table row; cells with newlines span several lines.
fn push_row(out: &mut String, cells: &[String], widths: &[usize]) {
    let lines: Vec<Vec<&str>> = cells
        .iter()
        .map(|cell| cell.split('\n').collect())
        .collect();
    let height = lines.iter().map(Vec::len).fold(1, usize::max);
    for line_index in 0..height {
        out.push('|');
        for (col, width) in widths.iter().enumerate() {
            let text = match lines
                .get(col)
                .and_then(|cell_lines| cell_lines.get(line_index))
            {
                Some(text) => *text,
                None => "",
            };
            out.push(' ');
            out.push_str(text);
            let visible = display_width(&ansi_clean(text));
            out.push_str(&" ".repeat(width.saturating_sub(visible)));
            out.push(' ');
            out.push('|');
        }
        out.push('\n');
    }
}

/// A parsed JSON value; only the subset needed by `table_render`.
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Renders a JSON cell: strings are shown verbatim, null as an empty cell,
/// scalars via `Display`, and containers as compact JSON.
fn json_cell(value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => format!("{number}"),
        Json::Str(text) => text.clone(),
        other => json_compact(other),
    }
}

/// Serializes a value back to compact JSON (used for container cells).
fn json_compact(value: &Json) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Number(number) => out.push_str(&format!("{number}")),
        Json::Str(text) => write_json_string(text, out),
        Json::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Json::Object(pairs) => {
            out.push('{');
            for (i, (key, item)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(key, out);
                out.push(':');
                write_json(item, out);
            }
            out.push('}');
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Minimal recursive-descent JSON parser (std only, no external crates).
struct JsonParser<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            chars: input.chars().peekable(),
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.chars.peek().copied(), Some(c) if c.is_whitespace()) {
            self.chars.next();
        }
    }

    fn parse_value(&mut self) -> Result<Json> {
        self.skip_ws();
        match self.chars.peek().copied() {
            Some('"') => Ok(Json::Str(self.parse_string()?)),
            Some('[') => self.parse_array(),
            Some('{') => self.parse_object(),
            Some('t') => {
                self.expect_word("true")?;
                Ok(Json::Bool(true))
            }
            Some('f') => {
                self.expect_word("false")?;
                Ok(Json::Bool(false))
            }
            Some('n') => {
                self.expect_word("null")?;
                Ok(Json::Null)
            }
            Some(c) if c == '-' || c.is_ascii_digit() => self.parse_number(),
            _ => Err(crate::util::err("invalid JSON value")),
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        for expected in word.chars() {
            if self.chars.next() != Some(expected) {
                return Err(crate::util::err("invalid JSON literal"));
            }
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<String> {
        if self.chars.next() != Some('"') {
            return Err(crate::util::err("expected a JSON string"));
        }
        let mut out = String::new();
        loop {
            match self.chars.next() {
                None => return Err(crate::util::err("unterminated JSON string")),
                Some('"') => return Ok(out),
                Some('\\') => match self.chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('/') => out.push('/'),
                    Some('b') => out.push('\u{8}'),
                    Some('f') => out.push('\u{c}'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => {
                        let hi = self.hex4()?;
                        let cp = if (0xD800..=0xDBFF).contains(&hi) {
                            // High surrogate: combine with a following \uXXXX
                            // low half when possible, else use U+FFFD.
                            if self.chars.peek().copied() == Some('\\') {
                                self.chars.next();
                                if self.chars.peek().copied() == Some('u') {
                                    self.chars.next();
                                    let lo = self.hex4()?;
                                    if (0xDC00..=0xDFFF).contains(&lo) {
                                        0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                    } else {
                                        0xFFFD
                                    }
                                } else {
                                    0xFFFD
                                }
                            } else {
                                0xFFFD
                            }
                        } else if (0xDC00..=0xDFFF).contains(&hi) {
                            0xFFFD
                        } else {
                            hi
                        };
                        out.push(char::from_u32(cp).map_or('\u{FFFD}', |c| c));
                    }
                    _ => return Err(crate::util::err("invalid escape in JSON string")),
                },
                Some(c) => out.push(c),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32> {
        let mut value = 0u32;
        for _ in 0..4 {
            let digit = match self.chars.next() {
                Some(c) => match c.to_digit(16) {
                    Some(digit) => digit,
                    None => return Err(crate::util::err("invalid \\u escape")),
                },
                None => return Err(crate::util::err("truncated \\u escape")),
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<Json> {
        let mut token = String::new();
        while let Some(c) = self.chars.peek().copied() {
            if c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E') {
                token.push(c);
                self.chars.next();
            } else {
                break;
            }
        }
        match token.parse::<f64>() {
            Ok(number) if number.is_finite() => Ok(Json::Number(number)),
            _ => Err(crate::util::err("invalid JSON number")),
        }
    }

    fn parse_array(&mut self) -> Result<Json> {
        if self.chars.next() != Some('[') {
            return Err(crate::util::err("expected a JSON array"));
        }
        let mut items = Vec::new();
        self.skip_ws();
        if self.chars.peek().copied() == Some(']') {
            self.chars.next();
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.chars.next() {
                Some(',') => continue,
                Some(']') => return Ok(Json::Array(items)),
                _ => return Err(crate::util::err("expected ',' or ']' in JSON array")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Json> {
        if self.chars.next() != Some('{') {
            return Err(crate::util::err("expected a JSON object"));
        }
        let mut pairs = Vec::new();
        self.skip_ws();
        if self.chars.peek().copied() == Some('}') {
            self.chars.next();
            return Ok(Json::Object(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.chars.next() != Some(':') {
                return Err(crate::util::err("expected ':' in JSON object"));
            }
            let value = self.parse_value()?;
            pairs.push((key, value));
            self.skip_ws();
            match self.chars.next() {
                Some(',') => continue,
                Some('}') => return Ok(Json::Object(pairs)),
                _ => return Err(crate::util::err("expected ',' or '}' in JSON object")),
            }
        }
    }
}

/// Parses one complete JSON document and rejects trailing garbage.
fn parse_json(input: &str) -> Result<Json> {
    let mut parser = JsonParser::new(input);
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.chars.next().is_some() {
        return Err(crate::util::err("trailing characters after the JSON value"));
    }
    Ok(value)
}

/// Renders a filled progress bar: `progress_bar(50, 100, 8)` becomes
/// `"[####----] 50%"`.
///
/// The ratio is clamped to `0..=1`, so negative values and values above
/// `max` stay inside the bar. A non-positive or non-finite `max` renders as
/// 0%.
pub fn progress_bar(value: f64, max: f64, width: usize) -> String {
    let width = width.min(MAX_BAR_WIDTH);
    let ratio = if value.is_finite() && max.is_finite() && max > 0.0 && value > 0.0 {
        (value / max).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let filled = (((ratio * width as f64).round()) as usize).min(width);
    let percent = (ratio * 100.0).round() as i64;
    let mut bar = String::with_capacity(width);
    for i in 0..width {
        bar.push(if i < filled { '#' } else { '-' });
    }
    format!("[{bar}] {percent}%")
}

/// Parses a loose list of numbers.
///
/// Commas, spaces, brackets, quotes and every other non-numeric character act
/// as separators, so both `"1,2,3"` and `"[1, 2, 3]"` work. Non-finite and
/// unparsable tokens are skipped.
fn parse_number_list(raw: &str) -> Vec<f64> {
    raw.split(|c: char| {
        !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E')
    })
    .filter(|token| !token.is_empty())
    .filter_map(|token| token.parse::<f64>().ok())
    .filter(|value| value.is_finite())
    .collect()
}

/// Maps a number sequence to block characters (`▁` lowest, `█` highest).
///
/// Values are scaled between the smallest and largest number. A flat sequence
/// is drawn in the middle (`▄`) so it is not confused with a zero line.
/// Empty or unparsable input yields an empty string.
pub fn sparkline(numbers: &str) -> String {
    let values = parse_number_list(numbers);
    if values.is_empty() {
        return String::new();
    }
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let mut out = String::with_capacity(values.len() * 3);
    for value in values {
        let index = if max > min {
            (((value - min) / (max - min)) * 7.0).round() as usize
        } else {
            3
        };
        out.push(SPARK_BLOCKS[index.min(7)]);
    }
    out
}

/// Parses bar-chart entries separated by commas, semicolons or newlines.
///
/// Each entry is either `label=value` (or `label:value`) or a bare number,
/// which is labelled with its 1-based position. Entries whose value is not a
/// finite number are skipped.
fn parse_labeled_numbers(raw: &str) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for (position, entry) in raw
        .split(|c: char| c == ',' || c == ';' || c == '\n')
        .enumerate()
    {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (label, value_text) = match entry.find(|c: char| c == '=' || c == ':') {
            Some(at) => (entry[..at].trim().to_string(), entry[at + 1..].trim()),
            None => (format!("#{}", position + 1), entry),
        };
        match value_text.parse::<f64>() {
            Ok(value) if value.is_finite() => {
                let label = if label.is_empty() {
                    format!("#{}", position + 1)
                } else {
                    label
                };
                out.push((label, value));
            }
            _ => {}
        }
    }
    out
}

/// Draws a horizontal bar chart, one `label: ███ value` line per entry.
///
/// Bars are scaled to the largest value and capped at `width` cells
/// (`1..=200`). Positive values always get at least one block.
pub fn bar_chart(numbers: &str, width: usize) -> String {
    let width = width.clamp(1, 200);
    let entries = parse_labeled_numbers(numbers);
    if entries.is_empty() {
        return String::new();
    }
    let max = entries
        .iter()
        .map(|(_, value)| *value)
        .fold(0.0f64, f64::max);
    let mut lines = Vec::with_capacity(entries.len());
    for (label, value) in entries {
        let filled = if max > 0.0 && value > 0.0 {
            (((value / max) * width as f64).round() as usize).clamp(1, width)
        } else {
            0
        };
        let bar = "█".repeat(filled);
        lines.push(format!("{label}: {bar} {value}"));
    }
    lines.join("\n")
}

/// Formats a byte count with 1024-based units: `1536` -> `"1.5 KB"`.
pub fn human_bytes(n: f64) -> String {
    if !n.is_finite() {
        return format!("{n}");
    }
    human_scale(n, 1024.0, &BYTE_UNITS, true)
}

/// Formats a count with 1000-based units: `1234` -> `"1.2K"`.
pub fn human_count(n: f64) -> String {
    if !n.is_finite() {
        return format!("{n}");
    }
    human_scale(n, 1000.0, &COUNT_UNITS, false)
}

/// Scales `n` down by `base`, formats with at most one decimal place and
/// appends the matching unit.
fn human_scale(n: f64, base: f64, units: &[&str], space: bool) -> String {
    let negative = n < 0.0;
    let mut value = n.abs();
    let mut unit = 0usize;
    while value >= base && unit + 1 < units.len() {
        value /= base;
        unit += 1;
    }
    // Round at the precision we print, then promote if that rounding
    // overflows the unit (999.6 counts should read "1K", not "1000").
    loop {
        let rounded = if unit == 0 {
            value.round()
        } else {
            (value * 10.0).round() / 10.0
        };
        if rounded >= base && unit + 1 < units.len() {
            value /= base;
            unit += 1;
        } else {
            value = rounded;
            break;
        }
    }
    let body = if unit == 0 {
        format!("{value}")
    } else {
        let formatted = format!("{value:.1}");
        match formatted.strip_suffix(".0") {
            Some(trimmed) => trimmed.to_string(),
            None => formatted,
        }
    };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&body);
    match units.get(unit) {
        Some(unit_text) if !unit_text.is_empty() => {
            if space {
                out.push(' ');
            }
            out.push_str(unit_text);
        }
        _ => {}
    }
    out
}

/// Colors an HTTP status code by class: 2xx green, 3xx cyan, 4xx yellow,
/// 5xx red (1xx blue). Codes outside 100..=599 are returned unchanged.
pub fn colorize_status(code: i64) -> String {
    let color = match code {
        100..=199 => "34",
        200..=299 => "32",
        300..=399 => "36",
        400..=499 => "33",
        500..=599 => "31",
        _ => return code.to_string(),
    };
    format!("\u{1b}[{color}m{code}\u{1b}[0m")
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, Result};

    use super::*;

    fn open() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn text(db: &Connection, sql: &str) -> Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn ansi_colors_and_cleaning_round_trip() -> Result<()> {
        let db = open()?;
        assert_eq!(
            text(&db, "select ansi_color('hi', 31)")?,
            "\u{1b}[31mhi\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select ansi_color('hi', 'red')")?,
            "\u{1b}[31mhi\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select ansi_color('hi', 'bold')")?,
            "\u{1b}[1mhi\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select ansi_256('hi', 196)")?,
            "\u{1b}[38;5;196mhi\u{1b}[0m"
        );
        assert_eq!(text(&db, "select ansi_clean(ansi_color('hi', 31))")?, "hi");
        assert_eq!(text(&db, "select ansi_clean('plain')")?, "plain");
        // OSC hyperlink: ESC ] ... BEL
        assert_eq!(
            text(
                &db,
                "select ansi_clean('a' || char(27) || ']8;;http://x' || char(7) || 'b')"
            )?,
            "ab"
        );
        assert!(db
            .query_row("select ansi_color('hi', 'nope')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("select ansi_256('hi', 300)", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn table_renders_wide_characters_with_borders() -> Result<()> {
        let db = open()?;
        let out = text(
            &db,
            r#"select table_render('[["東京","x"],["ab","y"]]', '名前,値')"#,
        )?;
        assert_eq!(
            out,
            "+------+----+\n| 名前 | 値 |\n+------+----+\n| 東京 | x  |\n| ab   | y  |\n+------+----+"
        );
        // Malformed documents are normal SQL errors, never crashes.
        assert!(db
            .query_row("select table_render('not json', 'a')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("select table_render('[1,2]', 'a')", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn table_handles_multiline_cells() -> Result<()> {
        let db = open()?;
        let out = text(&db, r#"select table_render('[["a\nb", 1]]', 'h1,h2')"#)?;
        assert_eq!(
            out,
            "+----+----+\n| h1 | h2 |\n+----+----+\n| a  | 1  |\n| b  |    |\n+----+----+"
        );
        Ok(())
    }

    #[test]
    fn bars_sparklines_and_human_sizes() -> Result<()> {
        let db = open()?;
        assert_eq!(
            text(&db, "select progress_bar(50, 100, 8)")?,
            "[####----] 50%"
        );
        assert_eq!(
            text(&db, "select progress_bar(0, 100, 8)")?,
            "[--------] 0%"
        );
        assert_eq!(
            text(&db, "select progress_bar(100, 100, 8)")?,
            "[########] 100%"
        );
        // Out-of-range values stay inside the bar.
        assert_eq!(text(&db, "select progress_bar(-5, 100, 4)")?, "[----] 0%");
        assert_eq!(
            text(&db, "select progress_bar(150, 100, 4)")?,
            "[####] 100%"
        );
        assert_eq!(
            text(&db, "select sparkline('0,1,2,3,4,5,6,7')")?,
            "▁▂▃▄▅▆▇█"
        );
        assert_eq!(text(&db, "select sparkline('5,5,5')")?, "▄▄▄");
        assert_eq!(text(&db, "select sparkline('')")?, "");
        assert_eq!(text(&db, "select human_bytes(1536)")?, "1.5 KB");
        assert_eq!(text(&db, "select human_bytes(1024)")?, "1 KB");
        assert_eq!(text(&db, "select human_bytes(512)")?, "512 B");
        assert_eq!(text(&db, "select human_count(1234)")?, "1.2K");
        assert_eq!(text(&db, "select human_count(999)")?, "999");
        assert_eq!(text(&db, "select human_count(2500000)")?, "2.5M");
        Ok(())
    }

    #[test]
    fn bar_chart_scales_to_the_largest_value() -> Result<()> {
        let db = open()?;
        assert_eq!(
            text(&db, "select bar_chart('sales=4,costs=2', 4)")?,
            "sales: ████ 4\ncosts: ██ 2"
        );
        assert_eq!(text(&db, "select bar_chart('10', 5)")?, "#1: █████ 10");
        assert_eq!(text(&db, "select bar_chart('', 5)")?, "");
        Ok(())
    }

    #[test]
    fn status_codes_are_colored_by_class() -> Result<()> {
        let db = open()?;
        assert_eq!(
            text(&db, "select colorize_status(200)")?,
            "\u{1b}[32m200\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select colorize_status(301)")?,
            "\u{1b}[36m301\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select colorize_status(404)")?,
            "\u{1b}[33m404\u{1b}[0m"
        );
        assert_eq!(
            text(&db, "select colorize_status(500)")?,
            "\u{1b}[31m500\u{1b}[0m"
        );
        assert_eq!(text(&db, "select colorize_status(42)")?, "42");
        Ok(())
    }
}
