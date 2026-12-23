//! CSV and TSV text helpers.
//!
//! Escaping single fields, parsing RFC 4180 style records, picking a field by
//! position, pairing a header line with a data line as a JSON object, counting
//! logical rows (newlines inside quoted fields do not start a new row),
//! flattening TSV values so they stay inside one cell, and whole-document
//! helpers (a JSON array of rows, header lookup, delimiter detection, quoting
//! every field, column extraction, and per-row column counts).

use crate::util::{flags, int, s};
use serde_json::Value;
use std::borrow::Cow;
use std::fmt::Write as _;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("csv_escape", 1, flags(), |ctx| {
        Ok(csv_escape(&s(ctx, 0)?).into_owned())
    })?;
    db.create_scalar_function("csv_parse_line", 1, flags(), |ctx| {
        Ok(csv_parse_line(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_field", 2, flags(), |ctx| {
        Ok(csv_field(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("csv_to_json", 2, flags(), |ctx| {
        Ok(csv_to_json(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("csv_row_count", 1, flags(), |ctx| {
        Ok(csv_row_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_header_index", 2, flags(), |ctx| {
        Ok(csv_header_index(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("csv_to_json_array", 1, flags(), |ctx| {
        Ok(csv_to_json_array(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_quote_all", 1, flags(), |ctx| {
        Ok(csv_quote_all(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_detect_delimiter", 1, flags(), |ctx| {
        Ok(csv_detect_delimiter(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_column", 2, flags(), |ctx| {
        Ok(csv_column(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("csv_columns_count", 1, flags(), |ctx| {
        Ok(csv_columns_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("tsv_escape", 1, flags(), |ctx| Ok(tsv_escape(&s(ctx, 0)?)))?;
    Ok(())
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
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_available() {
            // SAFETY: avx2_available() just checked that the CPU supports AVX2.
            return unsafe { scan_special_avx2(bytes, from, needles) };
        }
    }
    scan_special_swar(bytes, from, needles)
}

/// Whether the AVX2 path may run. `SQLITE_EVERYTHING_SIMD=scalar` forces the
/// portable path so both implementations can be compared on one machine.
#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_available() -> bool {
    use std::sync::OnceLock;
    static AVX2: OnceLock<bool> = OnceLock::new();
    *AVX2.get_or_init(|| {
        let forced_scalar = std::env::var("SQLITE_EVERYTHING_SIMD")
            .map(|v| v.eq_ignore_ascii_case("scalar"))
            .unwrap_or(false);
        !forced_scalar && std::is_x86_feature_detected!("avx2")
    })
}

/// AVX2 version of [`scan_special`]: 32 bytes per step, all needles compared
/// in parallel, one `movemask` per block.
///
/// # Safety
/// The caller must have checked `is_x86_feature_detected!("avx2")`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_special_avx2<const N: usize>(bytes: &[u8], from: usize, needles: [u8; N]) -> usize {
    use std::arch::x86_64::*;
    let n = bytes.len();
    let mut i = from;
    let ptr = bytes.as_ptr();
    while i + 32 <= n {
        // SAFETY: i + 32 <= n, so the unaligned 32-byte load stays in bounds.
        let block = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let mut hit = _mm256_setzero_si256();
        let mut k = 0;
        while k < N {
            let needle = _mm256_set1_epi8(needles[k] as i8);
            hit = _mm256_or_si256(hit, _mm256_cmpeq_epi8(block, needle));
            k += 1;
        }
        let mask = _mm256_movemask_epi8(hit) as u32;
        if mask != 0 {
            return i + mask.trailing_zeros() as usize;
        }
        i += 32;
    }
    scan_special_swar(bytes, i, needles)
}

/// Portable word-at-a-time version of [`scan_special`].
#[inline]
fn scan_special_swar<const N: usize>(bytes: &[u8], from: usize, needles: [u8; N]) -> usize {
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

/// Turn the pending field into a borrowed slice or the rewritten buffer.
///
/// `current` is `None` while the field is still an untouched slice of the
/// input; it only becomes `Some` once a quote forces us to rewrite it.
/// `candidate` is a closed quoted section (the inside of `"..."`) that can
/// still be borrowed if nothing follows it in the field.
#[inline]
fn finish_field<'a>(
    current: &mut Option<String>,
    candidate: &mut Option<(usize, usize)>,
    line: &'a str,
    field_start: usize,
    end: usize,
) -> Cow<'a, str> {
    let pending = &line[field_start..end];
    match (current.take(), candidate.take()) {
        (None, None) => Cow::Borrowed(pending),
        (Some(mut buf), None) => {
            buf.push_str(pending);
            Cow::Owned(buf)
        }
        (None, Some((start, stop))) if pending.is_empty() => Cow::Borrowed(&line[start..stop]),
        (None, Some((start, stop))) => {
            let mut buf = String::with_capacity(stop - start + pending.len());
            buf.push_str(&line[start..stop]);
            buf.push_str(pending);
            Cow::Owned(buf)
        }
        (Some(mut buf), Some((start, stop))) => {
            buf.push_str(&line[start..stop]);
            buf.push_str(pending);
            Cow::Owned(buf)
        }
    }
}

/// Split one CSV record into fields, honouring RFC 4180 quoting.
///
/// A leading UTF-8 BOM and a trailing record terminator (LF, CRLF, or a lone
/// CR left over from splitting on LF) are dropped, `""` inside a quoted field
/// becomes a literal quote, and quotes appearing mid-field are handled
/// leniently. An unclosed quote simply runs to the end of the input. An empty
/// line yields one empty field.
///
/// Works on raw bytes in a single pass: separators are ASCII, so UTF-8 text
/// can be copied as whole `&str` slices and multibyte characters never need
/// to be decoded. Fields that no quote touched are returned borrowed from the
/// input; only fields a quote rewrote are allocated.
fn parse_record(line: &str) -> Vec<Cow<'_, str>> {
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let bytes = line.as_bytes();

    // Count commas (an upper bound for the field count) and look for quotes.
    let mut commas = 0usize;
    let mut has_quote = false;
    for &b in bytes {
        if b == b',' {
            commas += 1;
        } else if b == b'"' {
            has_quote = true;
        }
    }

    // Fast path: without quotes a record is exactly a comma split.
    if !has_quote {
        let mut fields = Vec::with_capacity(commas + 1);
        fields.extend(line.split(',').map(Cow::Borrowed));
        return fields;
    }

    let mut fields: Vec<Cow<'_, str>> = Vec::with_capacity(commas + 1);
    // `current` holds a field a quote forced us to rewrite, `candidate` holds
    // the inside of a closed `"..."` section that can still be borrowed when
    // the field ends right there, and `field_start` is where the still
    // unaccounted input begins.
    let mut current: Option<String> = None;
    let mut candidate: Option<(usize, usize)> = None;
    let mut opened_borrow = false;
    let mut field_start = 0usize;
    let mut quoted = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if quoted {
                    if bytes.get(i + 1) == Some(&b'"') {
                        // Escaped quote: the field has to be rewritten.
                        let buf = current.get_or_insert_with(String::new);
                        if let Some((start, stop)) = candidate.take() {
                            buf.push_str(&line[start..stop]);
                        }
                        buf.push_str(&line[field_start..i]);
                        buf.push('"');
                        opened_borrow = false;
                        i += 2;
                    } else {
                        // Closing quote: keep the section borrowable when the
                        // field has not been rewritten yet.
                        if opened_borrow {
                            candidate = Some((field_start, i));
                        } else {
                            let buf = current.get_or_insert_with(String::new);
                            if let Some((start, stop)) = candidate.take() {
                                buf.push_str(&line[start..stop]);
                            }
                            buf.push_str(&line[field_start..i]);
                        }
                        quoted = false;
                        opened_borrow = false;
                        i += 1;
                    }
                } else {
                    if current.is_none() && candidate.is_none() && field_start == i {
                        // Opening quote at the start of the field: skip it and
                        // keep the content as a slice for now.
                        opened_borrow = true;
                    } else {
                        let buf = current.get_or_insert_with(String::new);
                        if let Some((start, stop)) = candidate.take() {
                            buf.push_str(&line[start..stop]);
                        }
                        buf.push_str(&line[field_start..i]);
                        opened_borrow = false;
                    }
                    quoted = true;
                    i += 1;
                }
                field_start = i;
            }
            b',' if !quoted => {
                fields.push(finish_field(
                    &mut current,
                    &mut candidate,
                    line,
                    field_start,
                    i,
                ));
                opened_borrow = false;
                i += 1;
                field_start = i;
            }
            _ => {
                i += 1;
                i = if quoted {
                    scan_special(bytes, i, [b'"'])
                } else {
                    scan_special(bytes, i, [b'"', b','])
                };
            }
        }
    }
    fields.push(finish_field(
        &mut current,
        &mut candidate,
        line,
        field_start,
        bytes.len(),
    ));
    fields
}

/// Split a whole CSV document into records.
///
/// Quoted fields may contain commas and line breaks. LF, CRLF and a lone CR
/// all terminate a record outside quotes, a leading BOM is ignored, and a
/// trailing record terminator does not produce an extra empty record. An
/// unclosed quote runs to the end of the input.
fn parse_records(text: &str) -> Vec<Vec<Cow<'_, str>>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bytes = text.as_bytes();

    // Fast path: without quotes every record is one line and every field is
    // a comma-separated slice.
    if scan_special(bytes, 0, [b'"']) == bytes.len() {
        let mut records: Vec<Vec<Cow<'_, str>>> = Vec::new();
        let mut start = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\n' || b == b'\r' {
                let end = i;
                if b == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
                records.push(text[start..end].split(',').map(Cow::Borrowed).collect());
                i += 1;
                start = i;
            } else {
                i = scan_special(bytes, i, [b'\n', b'\r']);
            }
        }
        if start < bytes.len() {
            records.push(text[start..].split(',').map(Cow::Borrowed).collect());
        }
        return records;
    }

    let mut records: Vec<Vec<Cow<'_, str>>> = Vec::new();
    let mut fields: Vec<Cow<'_, str>> = Vec::new();
    let mut current: Option<String> = None;
    let mut candidate: Option<(usize, usize)> = None;
    let mut opened_borrow = false;
    let mut quoted = false;
    let mut started = false;
    let mut field_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                started = true;
                if quoted {
                    if bytes.get(i + 1) == Some(&b'"') {
                        // Escaped quote: the field has to be rewritten.
                        let buf = current.get_or_insert_with(String::new);
                        if let Some((start, stop)) = candidate.take() {
                            buf.push_str(&text[start..stop]);
                        }
                        buf.push_str(&text[field_start..i]);
                        buf.push('"');
                        opened_borrow = false;
                        i += 2;
                    } else {
                        // Closing quote: keep the section borrowable when the
                        // field has not been rewritten yet.
                        if opened_borrow {
                            candidate = Some((field_start, i));
                        } else {
                            let buf = current.get_or_insert_with(String::new);
                            if let Some((start, stop)) = candidate.take() {
                                buf.push_str(&text[start..stop]);
                            }
                            buf.push_str(&text[field_start..i]);
                        }
                        quoted = false;
                        opened_borrow = false;
                        i += 1;
                    }
                } else {
                    if current.is_none() && candidate.is_none() && field_start == i {
                        // Opening quote at the start of the field: skip it and
                        // keep the content as a slice for now.
                        opened_borrow = true;
                    } else {
                        let buf = current.get_or_insert_with(String::new);
                        if let Some((start, stop)) = candidate.take() {
                            buf.push_str(&text[start..stop]);
                        }
                        buf.push_str(&text[field_start..i]);
                        opened_borrow = false;
                    }
                    quoted = true;
                    i += 1;
                }
                field_start = i;
            }
            b',' if !quoted => {
                started = true;
                fields.push(finish_field(
                    &mut current,
                    &mut candidate,
                    text,
                    field_start,
                    i,
                ));
                opened_borrow = false;
                i += 1;
                field_start = i;
            }
            b'\n' | b'\r' if !quoted => {
                let terminator = i;
                fields.push(finish_field(
                    &mut current,
                    &mut candidate,
                    text,
                    field_start,
                    terminator,
                ));
                records.push(std::mem::take(&mut fields));
                started = false;
                opened_borrow = false;
                i = terminator + 1;
                if bytes[terminator] == b'\r' && bytes.get(i) == Some(&b'\n') {
                    i += 1;
                }
                field_start = i;
            }
            _ => {
                started = true;
                i += 1;
                i = if quoted {
                    scan_special(bytes, i, [b'"'])
                } else {
                    scan_special(bytes, i, [b'"', b',', b'\n', b'\r'])
                };
            }
        }
    }
    if started {
        fields.push(finish_field(
            &mut current,
            &mut candidate,
            text,
            field_start,
            bytes.len(),
        ));
        records.push(fields);
    }
    records
}

/// Quote a field only when it contains a comma, a quote, or a line break;
/// embedded quotes are doubled.
///
/// Returns the input untouched (borrowed) when there is nothing to quote.
pub fn csv_escape(field: &str) -> Cow<'_, str> {
    let bytes = field.as_bytes();
    let first_special = scan_special(bytes, 0, [b'"', b',', b'\n', b'\r']);
    if first_special == bytes.len() {
        return Cow::Borrowed(field);
    }
    let mut out = String::with_capacity(field.len() + 2);
    out.push('"');
    out.push_str(&field[..first_special]);
    let mut rest = &field[first_special..];
    while let Some(pos) = rest.find('"') {
        out.push_str(&rest[..pos]);
        out.push_str("\"\"");
        rest = &rest[pos + 1..];
    }
    out.push_str(rest);
    out.push('"');
    Cow::Owned(out)
}

/// Parse one CSV line and return a JSON array of string fields.
///
/// The JSON is produced by `serde_json`, so quotes, backslashes and control
/// characters are escaped correctly.
pub fn csv_parse_line(line: &str) -> String {
    let fields = parse_record(line);
    match serde_json::to_string(&fields) {
        Ok(text) => text,
        // Unreachable for a vector of strings, but never panic: fall back to
        // the value-based serialisation, which cannot fail either.
        Err(_) => Value::Array(
            fields
                .into_iter()
                .map(|field| Value::String(field.into_owned()))
                .collect(),
        )
        .to_string(),
    }
}

/// Return the zero-based `n`-th field of a CSV line, or NULL when out of
/// range (including negative indexes).
pub fn csv_field(line: &str, n: i64) -> Option<String> {
    usize::try_from(n).ok().and_then(|index| {
        parse_record(line)
            .get(index)
            .map(|field| field.as_ref().to_string())
    })
}

/// Combine a header line and a data line into a JSON object.
///
/// Headers and values are paired by position. A header without a matching
/// value gets JSON null, extra values without a header are ignored, and a
/// duplicated header keeps the last value.
pub fn csv_to_json(header_line: &str, data_line: &str) -> String {
    let headers = parse_record(header_line);
    let mut values = parse_record(data_line).into_iter();
    let mut object = serde_json::Map::with_capacity(headers.len());
    for header in headers {
        let value = match values.next() {
            Some(text) => Value::String(text.into_owned()),
            None => Value::Null,
        };
        object.insert(header.into_owned(), value);
    }
    Value::Object(object).to_string()
}

/// Count logical CSV rows, ignoring newlines inside quoted fields.
///
/// Both LF and lone CR terminate a row; CRLF counts once. A final row without
/// a trailing newline is still counted, and an empty text (or a text that is
/// only a BOM) has zero rows.
pub fn csv_row_count(text: &str) -> i64 {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bytes = text.as_bytes();
    let mut rows = 0i64;
    let mut quoted = false;
    let mut open_record = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                open_record = true;
                if quoted {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    quoted = false;
                } else {
                    quoted = true;
                }
                i += 1;
            }
            b'\n' if !quoted => {
                rows = rows.saturating_add(1);
                open_record = false;
                i += 1;
            }
            b'\r' if !quoted => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    open_record = true;
                } else {
                    rows = rows.saturating_add(1);
                    open_record = false;
                }
                i += 1;
            }
            _ => {
                open_record = true;
                i += 1;
                i = if quoted {
                    scan_special(bytes, i, [b'"'])
                } else {
                    scan_special(bytes, i, [b'"', b'\n', b'\r'])
                };
            }
        }
    }
    if open_record {
        rows = rows.saturating_add(1);
    }
    rows
}

/// Zero-based position of `name` in a header line, or -1 when absent.
///
/// Header cells and `name` are trimmed before comparison; the first match
/// wins and a leading BOM is ignored.
pub fn csv_header_index(header: &str, name: &str) -> i64 {
    let needle = name.trim();
    match parse_record(header)
        .iter()
        .position(|cell| cell.trim() == needle)
    {
        Some(index) => index as i64,
        None => -1,
    }
}

/// Parse a whole CSV document into a JSON array of arrays of strings.
///
/// Quoted fields may span line breaks. Empty text yields `[]`, and a blank
/// line becomes a record with one empty field.
///
/// The JSON is written directly from the parsed records in one pass; the
/// escaping rules are exactly `serde_json`'s compact string escaping.
pub fn csv_to_json_array(csv_text: &str) -> String {
    let records = parse_records(csv_text);
    let mut out = String::with_capacity(csv_text.len() + records.len() * 2 + 2);
    out.push('[');
    for (record_index, record) in records.iter().enumerate() {
        if record_index > 0 {
            out.push(',');
        }
        out.push('[');
        for (field_index, field) in record.iter().enumerate() {
            if field_index > 0 {
                out.push(',');
            }
            push_json_string(&mut out, field.as_ref());
        }
        out.push(']');
    }
    out.push(']');
    out
}

/// Append `value` as a JSON string, escaping exactly like `serde_json`.
///
/// One pass over the bytes: runs between escapes are copied as whole slices,
/// and only ASCII bytes (`"`, `\` and the C0 controls) can need escaping, so
/// every slice boundary is a UTF-8 character boundary.
fn push_json_string(out: &mut String, value: &str) {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    out.push('"');
    let bytes = value.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let escaped = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x09 => "\\t",
            0x0a => "\\n",
            0x0c => "\\f",
            0x0d => "\\r",
            0x00..=0x1f => {
                out.push_str(&value[start..i]);
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xf) as usize] as char);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.push_str(&value[start..i]);
        out.push_str(escaped);
        start = i + 1;
    }
    out.push_str(&value[start..]);
    out.push('"');
}

/// Quote every field of one CSV record, doubling embedded quotes.
///
/// `a,"b,c"` becomes `"a","b,c"`; an empty line becomes `""` (one empty
/// field), so the result always round-trips through the record parser.
pub fn csv_quote_all(line: &str) -> String {
    let fields = parse_record(line);
    let mut out = String::with_capacity(line.len() + 3 * fields.len());
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push('"');
        let mut rest: &str = field;
        while let Some(pos) = rest.find('"') {
            out.push_str(&rest[..pos]);
            out.push_str("\"\"");
            rest = &rest[pos + 1..];
        }
        out.push_str(rest);
        out.push('"');
    }
    out
}

/// Guess the delimiter of a CSV line among `,`, `;`, tab and `|`.
///
/// Only characters outside quoted sections are counted. The most frequent
/// candidate wins; ties prefer the earlier candidate (comma first), and a
/// line without any candidate defaults to a comma.
pub fn csv_detect_delimiter(line: &str) -> String {
    const CANDIDATES: [char; 4] = [',', ';', '\t', '|'];
    let mut counts = [0usize; CANDIDATES.len()];
    let bytes = line.as_bytes();
    let mut quoted = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            if quoted && bytes.get(i + 1) == Some(&b'"') {
                i += 1;
            } else {
                quoted = !quoted;
            }
        } else if !quoted {
            match b {
                b',' => counts[0] = counts[0].saturating_add(1),
                b';' => counts[1] = counts[1].saturating_add(1),
                b'\t' => counts[2] = counts[2].saturating_add(1),
                b'|' => counts[3] = counts[3].saturating_add(1),
                _ => {}
            }
        }
        i += 1;
    }
    let mut best = 0usize;
    for index in 1..CANDIDATES.len() {
        if counts[index] > counts[best] {
            best = index;
        }
    }
    if counts[best] == 0 {
        ",".to_string()
    } else {
        CANDIDATES[best].to_string()
    }
}

/// Collect the `n`-th field of every CSV record, joined with `|`.
///
/// Records without an `n`-th field are skipped (ragged rows do not inject
/// empty entries), while a genuinely empty field is kept. A negative `n`
/// yields an empty string.
pub fn csv_column(text: &str, n: i64) -> String {
    let index = match usize::try_from(n) {
        Ok(index) => index,
        Err(_) => return String::new(),
    };
    let mut out = String::new();
    let mut first = true;
    for record in parse_records(text) {
        if let Some(field) = record.get(index) {
            if !first {
                out.push('|');
            }
            first = false;
            out.push_str(field);
        }
    }
    out
}

/// Number of fields in every CSV record, joined with `|`.
///
/// Records follow the same rules as [`csv_to_json_array`], so quoted line
/// breaks stay inside one record. Empty text yields an empty string, and a
/// blank line is a record with one (empty) field.
///
/// The document is scanned once without materialising any field: records end
/// at unquoted terminators and each unquoted comma adds a field.
pub fn csv_columns_count(csv_text: &str) -> String {
    let text = csv_text.strip_prefix('\u{feff}').unwrap_or(csv_text);
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut first = true;
    let mut fields = 1usize;
    let mut quoted = false;
    let mut started = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                started = true;
                if quoted {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    quoted = false;
                } else {
                    quoted = true;
                }
                i += 1;
            }
            b',' if !quoted => {
                started = true;
                fields += 1;
                i += 1;
            }
            b'\n' | b'\r' if !quoted => {
                let terminator = i;
                push_field_count(&mut out, &mut first, fields);
                fields = 1;
                started = false;
                i = terminator + 1;
                if bytes[terminator] == b'\r' && bytes.get(i) == Some(&b'\n') {
                    i += 1;
                }
            }
            _ => {
                started = true;
                i += 1;
                i = if quoted {
                    scan_special(bytes, i, [b'"'])
                } else {
                    scan_special(bytes, i, [b'"', b',', b'\n', b'\r'])
                };
            }
        }
    }
    if started {
        push_field_count(&mut out, &mut first, fields);
    }
    out
}

/// Append one column count, separated from the previous one by `|`.
///
/// Writing into a `String` cannot fail, so the `fmt` result is ignored.
fn push_field_count(out: &mut String, first: &mut bool, count: usize) {
    if !*first {
        out.push('|');
    }
    *first = false;
    let _ = write!(out, "{count}");
}

/// Flatten tabs and line breaks to spaces so a value stays in one TSV cell.
pub fn tsv_escape(field: &str) -> String {
    if !field.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r')) {
        return field.to_string();
    }
    let mut out = String::with_capacity(field.len());
    let mut rest = field;
    while let Some(pos) = rest.find(|c| matches!(c, '\t' | '\n' | '\r')) {
        out.push_str(&rest[..pos]);
        out.push(' ');
        rest = &rest[pos + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn json(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or(Value::Null)
    }

    #[test]
    fn avx2_and_swar_scanners_agree() {
        let data: Vec<u8> = (0..1000u32)
            .map(|i| match i % 13 {
                0 => b',',
                5 => b'\n',
                9 => b'"',
                _ => b'a' + (i % 26) as u8,
            })
            .collect();
        for from in 0..64 {
            assert_eq!(
                scan_special(&data, from, [b',', b'\n']),
                scan_special_swar(&data, from, [b',', b'\n'])
            );
            assert_eq!(
                scan_special(&data, from, [b'"']),
                scan_special_swar(&data, from, [b'"'])
            );
        }
    }

    #[test]
    fn csv_escape_quotes_only_when_needed() -> rusqlite::Result<()> {
        let conn = db()?;
        let plain: String = conn.query_row("SELECT csv_escape('plain')", [], |row| row.get(0))?;
        assert_eq!(plain, "plain");
        let comma: String = conn.query_row("SELECT csv_escape('a,b')", [], |row| row.get(0))?;
        assert_eq!(comma, "\"a,b\"");
        let quote: String = conn.query_row("SELECT csv_escape('d\"e')", [], |row| row.get(0))?;
        assert_eq!(quote, "\"d\"\"e\"");
        Ok(())
    }

    #[test]
    fn csv_escape_borrows_plain_fields() {
        let plain = String::from("plain");
        assert!(matches!(csv_escape(&plain), Cow::Borrowed(_)));
        assert!(matches!(csv_escape("a,b"), Cow::Owned(_)));
    }

    #[test]
    fn csv_parse_line_handles_quotes_and_commas() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String =
            conn.query_row(r#"SELECT csv_parse_line('a,"b,c","d""e"')"#, [], |row| {
                row.get(0)
            })?;
        assert_eq!(out, r#"["a","b,c","d\"e"]"#);
        let empty: String = conn.query_row("SELECT csv_parse_line('')", [], |row| row.get(0))?;
        assert_eq!(empty, r#"[""]"#);
        Ok(())
    }

    #[test]
    fn csv_parse_line_handles_crlf_bom_and_unclosed_quote() -> rusqlite::Result<()> {
        let conn = db()?;
        let crlf: String =
            conn.query_row("SELECT csv_parse_line(?1)", params!["a,b\r\n"], |row| {
                row.get(0)
            })?;
        assert_eq!(crlf, r#"["a","b"]"#);
        let bom: String =
            conn.query_row("SELECT csv_parse_line(?1)", params!["\u{feff}x,y"], |row| {
                row.get(0)
            })?;
        assert_eq!(bom, r#"["x","y"]"#);
        let unclosed: String =
            conn.query_row("SELECT csv_parse_line(?1)", params!["\"a,b"], |row| {
                row.get(0)
            })?;
        assert_eq!(unclosed, r#"["a,b"]"#);
        let quoted_newline: String =
            conn.query_row("SELECT csv_parse_line(?1)", params!["\"a\nb\",c"], |row| {
                row.get(0)
            })?;
        assert_eq!(quoted_newline, r#"["a\nb","c"]"#);
        Ok(())
    }

    #[test]
    fn csv_parse_line_edge_cases() -> rusqlite::Result<()> {
        let conn = db()?;
        let cases: &[(&str, &str)] = &[
            ("a,b,", r#"["a","b",""]"#),
            ("a,,b", r#"["a","","b"]"#),
            ("a;b", r#"["a;b"]"#),
            ("a,b\r", r#"["a","b"]"#),
            ("\u{feff}a,b\r\n", r#"["a","b"]"#),
            ("日本語,\"テスト,漢字\"", "[\"日本語\",\"テスト,漢字\"]"),
            ("\"未閉じ,改行\nあり", "[\"未閉じ,改行\\nあり\"]"),
            ("\"a\"\"b\",c", r#"["a\"b","c"]"#),
            ("\"\",", r#"["",""]"#),
        ];
        for &(input, expected) in cases {
            let out: String =
                conn.query_row("SELECT csv_parse_line(?1)", params![input], |row| {
                    row.get(0)
                })?;
            assert_eq!(out, expected, "input: {input:?}");
        }
        Ok(())
    }

    #[test]
    fn csv_parse_line_scales_to_large_input() -> rusqlite::Result<()> {
        let conn = db()?;
        let mut line = String::new();
        for i in 0..10_000 {
            line.push_str(&i.to_string());
            line.push(',');
        }
        line.push_str("end");
        let out: String =
            conn.query_row("SELECT csv_parse_line(?1)", params![line], |row| row.get(0))?;
        let items: Vec<String> = serde_json::from_str(&out).unwrap_or_default();
        assert_eq!(items.len(), 10_001);
        assert_eq!(items.first().map(String::as_str), Some("0"));
        assert_eq!(items.last().map(String::as_str), Some("end"));
        Ok(())
    }

    #[test]
    fn csv_field_returns_null_out_of_range() -> rusqlite::Result<()> {
        let conn = db()?;
        let second: String =
            conn.query_row("SELECT csv_field('a,b,c', 1)", [], |row| row.get(0))?;
        assert_eq!(second, "b");
        let missing: Option<String> =
            conn.query_row("SELECT csv_field('a,b,c', 9)", [], |row| row.get(0))?;
        assert_eq!(missing, None);
        let negative: Option<String> =
            conn.query_row("SELECT csv_field('a,b,c', -1)", [], |row| row.get(0))?;
        assert_eq!(negative, None);
        let huge: Option<String> =
            conn.query_row("SELECT csv_field('a,b', 9223372036854775807)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(huge, None);
        let multibyte: String =
            conn.query_row("SELECT csv_field('日本,語', 1)", [], |row| row.get(0))?;
        assert_eq!(multibyte, "語");
        Ok(())
    }

    #[test]
    fn csv_to_json_pairs_headers_with_values() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String =
            conn.query_row("SELECT csv_to_json('name,age', 'alice,30')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(
            json(&out),
            serde_json::json!({"name": "alice", "age": "30"})
        );
        let short: String =
            conn.query_row("SELECT csv_to_json('a,b', 'x')", [], |row| row.get(0))?;
        assert_eq!(json(&short), serde_json::json!({"a": "x", "b": null}));
        let duplicate: String =
            conn.query_row("SELECT csv_to_json('a,a', 'x,y')", [], |row| row.get(0))?;
        assert_eq!(json(&duplicate), serde_json::json!({"a": "y"}));
        Ok(())
    }

    #[test]
    fn csv_row_count_ignores_newlines_in_quotes() -> rusqlite::Result<()> {
        let conn = db()?;
        let text = "a,b\n\"x\ny\",z\n";
        let count: i64 =
            conn.query_row("SELECT csv_row_count(?1)", params![text], |row| row.get(0))?;
        assert_eq!(count, 2);
        let plain: i64 = conn.query_row("SELECT csv_row_count('one\ntwo\nthree')", [], |row| {
            row.get(0)
        })?;
        assert_eq!(plain, 3);
        let empty: i64 = conn.query_row("SELECT csv_row_count('')", [], |row| row.get(0))?;
        assert_eq!(empty, 0);
        let crlf: i64 =
            conn.query_row("SELECT csv_row_count(?1)", params!["a\r\nb\r\n"], |row| {
                row.get(0)
            })?;
        assert_eq!(crlf, 2);
        let bom_only: i64 =
            conn.query_row("SELECT csv_row_count(?1)", params!["\u{feff}"], |row| {
                row.get(0)
            })?;
        assert_eq!(bom_only, 0);
        Ok(())
    }

    #[test]
    fn csv_row_count_handles_cr_only_and_quoted_crlf() -> rusqlite::Result<()> {
        let conn = db()?;
        let cr: i64 = conn.query_row("SELECT csv_row_count(?1)", params!["a\rb\rc"], |row| {
            row.get(0)
        })?;
        assert_eq!(cr, 3);
        let quoted_crlf: i64 = conn.query_row(
            "SELECT csv_row_count(?1)",
            params!["\"a\r\nb\",c\r\n"],
            |row| row.get(0),
        )?;
        assert_eq!(quoted_crlf, 1);
        let multibyte: i64 =
            conn.query_row("SELECT csv_row_count(?1)", params!["日本\n語"], |row| {
                row.get(0)
            })?;
        assert_eq!(multibyte, 2);
        Ok(())
    }

    #[test]
    fn csv_header_index_finds_and_misses() -> rusqlite::Result<()> {
        let conn = db()?;
        let found: i64 = conn.query_row(
            "SELECT csv_header_index('name, age ,city', 'age')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(found, 1);
        let missing: i64 =
            conn.query_row("SELECT csv_header_index('name,age', 'email')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(missing, -1);
        let bom: i64 = conn.query_row(
            "SELECT csv_header_index(?1, 'id')",
            params!["\u{feff}id,name"],
            |row| row.get(0),
        )?;
        assert_eq!(bom, 0);
        Ok(())
    }

    #[test]
    fn csv_to_json_array_parses_whole_document() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_to_json_array(?1)",
            params!["a,b\n\"x\ny\",z\n"],
            |row| row.get(0),
        )?;
        assert_eq!(json(&out), serde_json::json!([["a", "b"], ["x\ny", "z"]]));
        let empty: String = conn.query_row("SELECT csv_to_json_array('')", [], |row| row.get(0))?;
        assert_eq!(json(&empty), serde_json::json!([]));
        let crlf_bom: String = conn.query_row(
            "SELECT csv_to_json_array(?1)",
            params!["\u{feff}a,b\r\n1,2\r\n"],
            |row| row.get(0),
        )?;
        assert_eq!(json(&crlf_bom), serde_json::json!([["a", "b"], ["1", "2"]]));
        let quoted_empty: String =
            conn.query_row("SELECT csv_to_json_array(?1)", params!["\"\""], |row| {
                row.get(0)
            })?;
        assert_eq!(json(&quoted_empty), serde_json::json!([[""]]));
        Ok(())
    }

    #[test]
    fn csv_to_json_array_handles_cr_and_multibyte() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_to_json_array(?1)",
            params!["名前,年齢\r太郎,20\r花子,19\r"],
            |row| row.get(0),
        )?;
        assert_eq!(
            json(&out),
            serde_json::json!([["名前", "年齢"], ["太郎", "20"], ["花子", "19"]])
        );
        let trailing_comma: String =
            conn.query_row("SELECT csv_to_json_array(?1)", params!["a,b,\n"], |row| {
                row.get(0)
            })?;
        assert_eq!(json(&trailing_comma), serde_json::json!([["a", "b", ""]]));
        Ok(())
    }

    #[test]
    fn csv_quote_all_quotes_every_field() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_quote_all(?1)",
            params![r#"a,"b,c","d""e""#],
            |row| row.get(0),
        )?;
        assert_eq!(out, r#""a","b,c","d""e""#);
        let empty: String = conn.query_row("SELECT csv_quote_all('')", [], |row| row.get(0))?;
        assert_eq!(empty, "\"\"");
        Ok(())
    }

    #[test]
    fn csv_detect_delimiter_counts_outside_quotes() -> rusqlite::Result<()> {
        let conn = db()?;
        let semicolon: String =
            conn.query_row("SELECT csv_detect_delimiter('a;b;c')", [], |row| row.get(0))?;
        assert_eq!(semicolon, ";");
        let tab: String = conn.query_row(
            "SELECT csv_detect_delimiter(?1)",
            params!["a\tb\tc"],
            |row| row.get(0),
        )?;
        assert_eq!(tab, "\t");
        let quoted: String = conn.query_row(
            "SELECT csv_detect_delimiter(?1)",
            params!["\"a;b\",c"],
            |row| row.get(0),
        )?;
        assert_eq!(quoted, ",");
        let none: String =
            conn.query_row("SELECT csv_detect_delimiter('plain')", [], |row| row.get(0))?;
        assert_eq!(none, ",");
        Ok(())
    }

    #[test]
    fn csv_column_extracts_column_across_rows() -> rusqlite::Result<()> {
        let conn = db()?;
        let names: String = conn.query_row(
            "SELECT csv_column(?1, 0)",
            params!["name,age\nAlice,30\nBob,25"],
            |row| row.get(0),
        )?;
        assert_eq!(names, "name|Alice|Bob");
        let ages: String = conn.query_row(
            "SELECT csv_column(?1, 1)",
            params!["name,age\nAlice,30\nBob"],
            |row| row.get(0),
        )?;
        assert_eq!(ages, "age|30");
        let empty_field: String =
            conn.query_row("SELECT csv_column(?1, 1)", params!["a,\nb,x"], |row| {
                row.get(0)
            })?;
        assert_eq!(empty_field, "|x");
        let negative: String =
            conn.query_row("SELECT csv_column('a,b', -1)", [], |row| row.get(0))?;
        assert_eq!(negative, "");
        Ok(())
    }

    #[test]
    fn csv_columns_count_reports_fields_per_row() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_columns_count(?1)",
            params!["a,b\n1,2,3\n\"x\ny\",z"],
            |row| row.get(0),
        )?;
        assert_eq!(out, "2|3|2");
        let empty: String = conn.query_row("SELECT csv_columns_count('')", [], |row| row.get(0))?;
        assert_eq!(empty, "");
        let blank_line: String =
            conn.query_row("SELECT csv_columns_count(?1)", params!["\n"], |row| {
                row.get(0)
            })?;
        assert_eq!(blank_line, "1");
        Ok(())
    }

    #[test]
    fn csv_escape_handles_newlines_and_multibyte() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String = conn.query_row(
            "SELECT csv_escape(?1)",
            params!["日本語,テスト"],
            |row| row.get(0),
        )?;
        assert_eq!(out, "\"日本語,テスト\"");
        let crlf: String =
            conn.query_row("SELECT csv_escape(?1)", params!["a\r\nb"], |row| row.get(0))?;
        assert_eq!(crlf, "\"a\r\nb\"");
        Ok(())
    }

    #[test]
    fn tsv_escape_flattens_tabs_and_newlines() -> rusqlite::Result<()> {
        let conn = db()?;
        let out: String =
            conn.query_row("SELECT tsv_escape(?1)", params!["a\tb\nc\rd"], |row| {
                row.get(0)
            })?;
        assert_eq!(out, "a b c d");
        Ok(())
    }
}
