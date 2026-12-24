//! Original text and analysis helpers.
//!
//! - `utf8_sanitize(x)`: returns TEXT with every invalid UTF-8 sequence
//!   replaced by U+FFFD; `x` may be TEXT or BLOB.
//! - `mime_type(path)`: MIME type from the file extension
//!   (`application/octet-stream` when unknown).
//! - `ip_to_cidr_merge(list)`: merges a comma/pipe separated list of CIDR
//!   blocks (or bare addresses) into the smallest set covering the same
//!   addresses, per address family, joined by `|`.
//!
//! NULL and non-text arguments raise an SQL error, like the text family.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rusqlite::types::ValueRef;
use rusqlite::Connection;

use crate::util::{err, flags, s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("utf8_sanitize", 1, flags(), |ctx| {
        let bytes = match ctx.get_raw(0) {
            ValueRef::Text(t) => t.to_vec(),
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                return Err(err(&format!(
                    "expected a text or blob argument, got {:?}",
                    other.data_type()
                )))
            }
        };
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })?;
    db.create_scalar_function("mime_type", 1, flags(), |ctx| Ok(mime_type(&s(ctx, 0)?)))?;
    db.create_scalar_function("ip_to_cidr_merge", 1, flags(), |ctx| {
        Ok(ip_to_cidr_merge(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("csv_to_sql", 2, flags(), |ctx| {
        Ok(csv_to_sql(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("sql_lint", 1, flags(), |ctx| Ok(sql_lint(&s(ctx, 0)?)))?;
    db.create_scalar_function("diff3_merge", 3, flags(), |ctx| {
        Ok(diff3_merge(&s(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("color_blind_simulate", 2, flags(), |ctx| {
        Ok(color_blind_simulate(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// MIME type for a path, from its extension (case-insensitive).
fn mime_type(path: &str) -> &'static str {
    let extension = path
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "md" | "markdown" => "text/markdown",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "ini" => "text/plain",
        "sql" => "application/sql",
        "db" | "sqlite" | "sqlite3" => "application/vnd.sqlite3",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "mkv" => "video/x-matroska",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "xz" => "application/x-xz",
        "bz2" => "application/x-bzip2",
        "zst" => "application/zstd",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "epub" => "application/epub+zip",
        "jar" => "application/java-archive",
        "whl" => "application/zip",
        "exe" | "dll" => "application/vnd.microsoft.portable-executable",
        "so" => "application/x-sharedlib",
        "dylib" => "application/x-mach-binary",
        "sh" => "application/x-sh",
        "py" => "text/x-python",
        "rs" => "text/x-rust",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "c" => "text/x-c",
        "h" => "text/x-c-header",
        "cpp" | "cc" | "hpp" => "text/x-c++",
        "ics" => "text/calendar",
        "vcf" => "text/vcard",
        "rss" => "application/rss+xml",
        "atom" => "application/atom+xml",
        _ => "application/octet-stream",
    }
}

/// Parses `addr` or `addr/prefix` into `(address, prefix_length)`.
fn parse_block(token: &str) -> Option<(IpAddr, u8)> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    match token.split_once('/') {
        Some((addr, prefix)) => {
            let ip: IpAddr = addr.parse().ok()?;
            let prefix: u8 = prefix.parse().ok()?;
            let full = if ip.is_ipv4() { 32 } else { 128 };
            (prefix <= full).then_some((ip, prefix))
        }
        None => {
            let ip: IpAddr = token.parse().ok()?;
            Some((ip, if ip.is_ipv4() { 32 } else { 128 }))
        }
    }
}

/// Inclusive range of one address family.
fn range(ip: IpAddr, prefix: u8) -> (u128, u128) {
    let bits = if ip.is_ipv4() { 32u32 } else { 128 };
    let value: u128 = match ip {
        IpAddr::V4(v4) => u128::from(u32::from(v4)),
        IpAddr::V6(v6) => u128::from(v6),
    };
    let host_bits = bits - u32::from(prefix);
    let size = if host_bits == 0 {
        1u128
    } else if host_bits >= 128 {
        u128::MAX
    } else {
        1u128 << host_bits
    };
    let start = value & !(size - 1);
    (start, start.saturating_add(size - 1))
}

/// Smallest list of prefixes covering `[start, end]` in `bits`-wide space.
fn range_to_prefixes(mut start: u128, end: u128, bits: u32, out: &mut Vec<(u128, u8)>) {
    if bits == 128 && start == 0 && end == u128::MAX {
        // The full IPv6 space is ::/0; [0, 2^128) cannot be held in a u128.
        out.push((0, 0));
        return;
    }
    loop {
        let max_size: u128 = if bits == 128 {
            1u128 << 127
        } else {
            1u128 << bits
        };
        let alignment = if start == 0 {
            max_size
        } else {
            (start & start.wrapping_neg()).min(max_size)
        };
        let remaining = end.saturating_sub(start).saturating_add(1);
        let mut size = alignment;
        while size > remaining {
            size >>= 1;
        }
        let prefix = bits - size.trailing_zeros();
        out.push((start, prefix as u8));
        match start.checked_add(size) {
            Some(next) if next <= end => start = next,
            _ => break,
        }
    }
}

/// Merges a CIDR list into the smallest covering set.
fn ip_to_cidr_merge(list: &str) -> String {
    let mut v4: Vec<(u128, u128)> = Vec::new();
    let mut v6: Vec<(u128, u128)> = Vec::new();
    for token in list.split([',', '|', ' ']) {
        if token.trim().is_empty() {
            continue;
        }
        let Some((ip, prefix)) = parse_block(token) else {
            continue;
        };
        let (start, end) = range(ip, prefix);
        if ip.is_ipv4() {
            v4.push((start, end));
        } else {
            v6.push((start, end));
        }
    }
    let mut merged: Vec<(u128, u8, bool)> = Vec::new();
    for (ranges, bits, is_v4) in [(v4, 32u32, true), (v6, 128u32, false)] {
        if ranges.is_empty() {
            continue;
        }
        let mut ranges = ranges;
        ranges.sort_unstable();
        let mut prefixes = Vec::new();
        let mut current = ranges[0];
        for (start, end) in ranges.into_iter().skip(1) {
            if start <= current.1.saturating_add(1) {
                current.1 = current.1.max(end);
            } else {
                range_to_prefixes(current.0, current.1, bits, &mut prefixes);
                current = (start, end);
            }
        }
        range_to_prefixes(current.0, current.1, bits, &mut prefixes);
        merged.extend(
            prefixes
                .into_iter()
                .map(|(value, prefix)| (value, prefix, is_v4)),
        );
    }
    merged
        .iter()
        .map(|&(value, prefix, is_v4)| {
            if is_v4 {
                format!("{}/{}", Ipv4Addr::from(value as u32), prefix)
            } else {
                format!("{}/{}", Ipv6Addr::from(value), prefix)
            }
        })
        .collect::<Vec<_>>()
        .join("|")
}

// ---------------------------------------------------------------------------
// CSV -> SQL
// ---------------------------------------------------------------------------

/// Parses RFC 4180 CSV (quoted fields, doubled quotes, CRLF or LF).
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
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
                ',' => row.push(std::mem::take(&mut field)),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                _ => field.push(c),
            }
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_value(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// CREATE TABLE + INSERT statements for a CSV document (header row required).
///
/// Column types are inferred (INTEGER when every non-empty value is an
/// integer, REAL when all are numeric, TEXT otherwise) and an empty cell
/// becomes NULL.
fn csv_to_sql(text: &str, table: &str) -> Option<String> {
    let mut rows = parse_csv(text);
    if rows.is_empty() || rows[0].is_empty() {
        return None;
    }
    let header = rows.remove(0);
    let width = header.len();
    let mut types = vec!["TEXT"; width];
    for (i, kind) in types.iter_mut().enumerate() {
        let (mut all_int, mut all_num, mut seen) = (true, true, false);
        for row in &rows {
            let value = row.get(i).map(String::as_str).unwrap_or("");
            if value.is_empty() {
                continue;
            }
            seen = true;
            if value.parse::<i64>().is_err() {
                all_int = false;
            }
            if value.parse::<f64>().is_err() {
                all_num = false;
            }
        }
        *kind = if seen && all_int {
            "INTEGER"
        } else if seen && all_num {
            "REAL"
        } else {
            "TEXT"
        };
    }
    let mut out = format!(
        "CREATE TABLE {} ({});\n",
        quote_ident(table),
        header
            .iter()
            .zip(types.iter())
            .map(|(h, t)| format!("{} {}", quote_ident(h), t))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for row in &rows {
        let values: Vec<String> = (0..width)
            .map(|i| match row.get(i) {
                Some(v) if !v.is_empty() => quote_value(v),
                _ => "NULL".to_owned(),
            })
            .collect();
        out.push_str(&format!(
            "INSERT INTO {} VALUES ({});\n",
            quote_ident(table),
            values.join(", ")
        ));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// SQL lint
// ---------------------------------------------------------------------------

/// Heuristic SQL lint: a JSON array of `{rule, message, offset}` findings.
fn sql_lint(text: &str) -> String {
    let upper = text.to_ascii_uppercase();
    let mut findings: Vec<String> = Vec::new();
    let mut report = |rule: &str, message: &str, offset: usize| {
        findings.push(format!(
            "{{\"rule\":\"{rule}\",\"message\":\"{message}\",\"offset\":{offset}}}"
        ));
    };
    if let Some(p) = upper.find("SELECT *") {
        report(
            "select_star",
            "SELECT * reads every column; list the columns you need",
            p,
        );
    }
    for (needle, rule, message) in [
        ("= NULL", "eq_null", "compare with NULL using IS NULL"),
        ("<> NULL", "ne_null", "compare with NULL using IS NOT NULL"),
        ("!= NULL", "ne_null", "compare with NULL using IS NOT NULL"),
        (
            " OR 1=1",
            "tautology",
            "a constant true condition disables indexes and filters",
        ),
    ] {
        if let Some(p) = upper.find(needle) {
            report(rule, message, p);
        }
    }
    for (keyword, rule) in [
        ("UPDATE ", "update_without_where"),
        ("DELETE FROM", "delete_without_where"),
    ] {
        if let Some(start) = upper.find(keyword) {
            let tail = &upper[start..];
            let end = tail.find(';').unwrap_or(tail.len());
            if !tail[..end].contains("WHERE") {
                report(rule, "statement without WHERE affects every row", start);
            }
        }
    }
    if let Some(p) = upper.find("LIKE '%") {
        report("like_prefix", "a leading % prevents index use", p);
    }
    // Implicit cross join: a comma in the FROM clause before WHERE.
    if let Some(from) = upper.find(" FROM ") {
        let tail = &upper[from..];
        let end = tail
            .find(" WHERE ")
            .or_else(|| tail.find(';'))
            .unwrap_or(tail.len());
        if let Some(comma) = tail[..end].find(", ") {
            report(
                "implicit_cross_join",
                "comma join; prefer an explicit JOIN",
                from + comma,
            );
        }
    }
    format!("[{}]", findings.join(","))
}

// ---------------------------------------------------------------------------
// Three-way merge
// ---------------------------------------------------------------------------

/// Largest line count accepted by [`diff3_merge`] (the LCS table is O(n*m)).
const MERGE_MAX_LINES: usize = 2000;

/// Changed regions between `base` and `other`: `(base_start, base_end, lines)`.
fn diff_hunks(base: &[&str], other: &[&str]) -> Vec<(usize, usize, Vec<String>)> {
    let (n_full, m_full) = (base.len(), other.len());
    // Matching prefix/suffix lines cannot be part of any LCS-based hunk;
    // trimming them shrinks the DP table from O(n*m) to O(delta^2) on
    // mostly-unchanged inputs without changing the resulting hunks.
    let mut prefix = 0usize;
    while prefix < n_full && prefix < m_full && base[prefix] == other[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < n_full - prefix
        && suffix < m_full - prefix
        && base[n_full - 1 - suffix] == other[m_full - 1 - suffix]
    {
        suffix += 1;
    }
    let base = &base[prefix..n_full - suffix];
    let other = &other[prefix..m_full - suffix];
    let (n, m) = (base.len(), other.len());
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if base[i] == other[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    let mut current: Option<(usize, usize, Vec<String>)> = None;
    while i < n || j < m {
        if i < n && j < m && base[i] == other[j] {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            i += 1;
            j += 1;
        } else if j < m && (i == n || table[i][j + 1] >= table[i + 1][j]) {
            let hunk = current.get_or_insert((prefix + i, prefix + i, Vec::new()));
            hunk.1 = prefix + i;
            hunk.2.push(other[j].to_string());
            j += 1;
        } else {
            let hunk = current.get_or_insert((prefix + i, prefix + i, Vec::new()));
            hunk.1 = prefix + i + 1;
            i += 1;
        }
    }
    if let Some(hunk) = current.take() {
        hunks.push(hunk);
    }
    hunks
}

/// One side's text over the base range `[start, end)`.
fn side_text(
    hunks: &[(usize, usize, Vec<String>)],
    base: &[&str],
    start: usize,
    end: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = start;
    for (s, e, replacement) in hunks {
        if *e < start || *s >= end {
            continue;
        }
        let s = (*s).max(start);
        let e = (*e).min(end);
        if s > pos {
            out.extend(base[pos..s].iter().map(|line| (*line).to_string()));
        }
        out.extend(replacement.iter().cloned());
        pos = e.max(pos);
    }
    if pos < end {
        out.extend(base[pos..end].iter().map(|line| (*line).to_string()));
    }
    out
}

/// Line-based three-way merge; NULL when both sides changed the same region
/// differently.
fn diff3_merge(ours: &str, base: &str, theirs: &str) -> Option<String> {
    let base_lines: Vec<&str> = base.lines().collect();
    let ours_lines: Vec<&str> = ours.lines().collect();
    let theirs_lines: Vec<&str> = theirs.lines().collect();
    if [base_lines.len(), ours_lines.len(), theirs_lines.len()]
        .iter()
        .any(|&count| count > MERGE_MAX_LINES)
    {
        return None;
    }
    let ours_hunks = diff_hunks(&base_lines, &ours_lines);
    let theirs_hunks = diff_hunks(&base_lines, &theirs_lines);
    let mut all: Vec<(usize, usize, u8)> = ours_hunks
        .iter()
        .map(|(s, e, _)| (*s, *e, 0u8))
        .chain(theirs_hunks.iter().map(|(s, e, _)| (*s, *e, 1u8)))
        .collect();
    all.sort_unstable();
    let mut out: Vec<String> = Vec::new();
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < all.len() {
        let (group_start, mut group_end) = (all[i].0, all[i].1);
        let mut j = i + 1;
        while j < all.len() && all[j].0 <= group_end {
            group_end = group_end.max(all[j].1);
            j += 1;
        }
        out.extend(
            base_lines[pos..group_start]
                .iter()
                .map(|line| (*line).to_string()),
        );
        let base_part: Vec<String> = base_lines[group_start..group_end]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        let ours_part = side_text(&ours_hunks, &base_lines, group_start, group_end);
        let theirs_part = side_text(&theirs_hunks, &base_lines, group_start, group_end);
        if ours_part == theirs_part {
            out.extend(ours_part);
        } else if ours_part == base_part {
            out.extend(theirs_part);
        } else if theirs_part == base_part {
            out.extend(ours_part);
        } else {
            return None;
        }
        pos = group_end;
        i = j;
    }
    out.extend(base_lines[pos..].iter().map(|line| (*line).to_string()));
    Some(out.join("\n"))
}

// ---------------------------------------------------------------------------
// Colour-vision deficiency simulation
// ---------------------------------------------------------------------------

/// Machado et al. (2009) matrices at full severity, applied in linear RGB.
const PROTANOPIA: [[f64; 3]; 3] = [
    [0.152286, 1.052583, -0.204868],
    [0.114503, 0.786281, 0.099216],
    [-0.003882, -0.048116, 1.051998],
];
const DEUTERANOPIA: [[f64; 3]; 3] = [
    [0.367322, 0.860646, -0.227968],
    [0.280085, 0.672501, 0.047413],
    [-0.011820, 0.042940, 0.968881],
];
const TRITANOPIA: [[f64; 3]; 3] = [
    [1.255528, -0.076749, -0.178779],
    [-0.078411, 0.930809, 0.147602],
    [0.004733, 0.691367, 0.303900],
];

/// Simulates protanopia, deuteranopia or tritanopia for `#RRGGBB`.
fn color_blind_simulate(hex: &str, kind: &str) -> Option<String> {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| {
        u8::from_str_radix(&hex[range], 16)
            .ok()
            .map(|v| f64::from(v) / 255.0)
    };
    let (r, g, b) = (channel(0..2)?, channel(2..4)?, channel(4..6)?);
    let to_linear = |c: f64| {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let matrix = match kind.trim().to_ascii_lowercase().as_str() {
        "protanopia" | "protan" => PROTANOPIA,
        "deuteranopia" | "deutan" => DEUTERANOPIA,
        "tritanopia" | "tritan" => TRITANOPIA,
        _ => return None,
    };
    let (lr, lg, lb) = (to_linear(r), to_linear(g), to_linear(b));
    let apply = |row: &[f64; 3]| row[0] * lr + row[1] * lg + row[2] * lb;
    let to_srgb = |c: f64| {
        let c = c.clamp(0.0, 1.0);
        if c <= 0.0031308 {
            12.92 * c
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        }
    };
    let out: Vec<u8> = [apply(&matrix[0]), apply(&matrix[1]), apply(&matrix[2])]
        .iter()
        .map(|&c| (to_srgb(c) * 255.0).round() as u8)
        .collect();
    Some(format!("#{:02X}{:02X}{:02X}", out[0], out[1], out[2]))
}
