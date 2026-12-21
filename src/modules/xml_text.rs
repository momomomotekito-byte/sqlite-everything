//! XML text helpers for SQL: escaping and unescaping entities, extracting the
//! text of every occurrence of a tag, checking whether a tag exists, reading
//! the first value of an attribute, listing the distinct start tags of a
//! document, plus the root element name, CDATA contents, comment stripping and
//! a shallow well-formedness check.
//!
//! Everything here is a small, case-sensitive string scanner rather than a
//! full XML parser: it expects well-formed markup and never raises on bad
//! input, it just returns whatever it could find. Comments, CDATA sections,
//! processing instructions and declarations are skipped while looking for
//! tags. This module backs the `xml_text` feature.

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("xml_escape", 1, flags(), |ctx| Ok(xml_escape(&s(ctx, 0)?)))?;
    db.create_scalar_function("xml_unescape", 1, flags(), |ctx| {
        Ok(xml_unescape(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("xml_tag_text", 2, flags(), |ctx| {
        Ok(xml_tag_text(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("xml_first_tag_text", 2, flags(), |ctx| {
        Ok(xml_first_tag_text(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("xml_has_tag", 2, flags(), |ctx| {
        Ok(xml_has_tag(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("xml_attr", 2, flags(), |ctx| {
        Ok(xml_attr(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("xml_tags", 1, flags(), |ctx| Ok(xml_tags(&s(ctx, 0)?)))?;
    db.create_scalar_function("xml_root", 1, flags(), |ctx| Ok(xml_root(&s(ctx, 0)?)))?;
    db.create_scalar_function("xml_cdata", 1, flags(), |ctx| Ok(xml_cdata(&s(ctx, 0)?)))?;
    db.create_scalar_function("xml_strip_comments", 1, flags(), |ctx| {
        Ok(xml_strip_comments(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("xml_well_formed", 1, flags(), |ctx| {
        Ok(xml_well_formed(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Escape the five XML special characters (`& < > " '`).
pub fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Reverse of [`xml_escape`]. Named XML entities and numeric character
/// references (`&#65;` and `&#x41;`) are decoded; unknown references and
/// references outside the XML 1.0 character range are left untouched.
pub fn xml_unescape(text: &str) -> String {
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

/// Decode one entity body (the text between `&` and `;`).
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
    char::from_u32(code).filter(|c| is_xml_char(*c))
}

/// Characters allowed by the XML 1.0 `Char` production.
fn is_xml_char(c: char) -> bool {
    matches!(
        c as u32,
        0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF
    )
}

/// Collect the inner text of every `<tag>...</tag>` pair and join the pieces
/// with `|`. Matching is case sensitive and nested tags of the same name are
/// balanced by depth, so `<i>a<i>b</i>c</i>` yields `a<i>b</i>c`. Comments,
/// CDATA sections and processing instructions are not treated as tags.
pub fn xml_tag_text(xml: &str, tag: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut pos = 0usize;
    while let Some((part, next)) = next_tag_text(xml, tag, pos) {
        parts.push(part);
        pos = next;
    }
    parts.join("|")
}

/// Inner text of the first `<tag>...</tag>` pair, or NULL when there is none.
/// Uses the same matching rules as [`xml_tag_text`].
pub fn xml_first_tag_text(xml: &str, tag: &str) -> Option<String> {
    next_tag_text(xml, tag, 0).map(|(part, _)| part.to_string())
}

/// Return 1 when a start tag named `tag` exists, 0 otherwise (case sensitive).
pub fn xml_has_tag(xml: &str, tag: &str) -> i64 {
    if tag.is_empty() {
        return 0;
    }
    match find_start_tag(xml, tag, 0) {
        Some(_) => 1,
        None => 0,
    }
}

/// Value of the first `attr="value"` (or `attr='value'`) occurrence, or NULL
/// when the attribute is absent. Only attributes of start tags are considered
/// (text, comments, CDATA and processing instructions are ignored). The value
/// is returned verbatim, without entity decoding.
pub fn xml_attr(xml: &str, attr: &str) -> Option<String> {
    if attr.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    while let Some(rel) = xml.get(pos..)?.find('<') {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = xml.get(lt + 1..)?;
        if after.starts_with('/') || after.starts_with('!') || after.starts_with('?') {
            pos = lt + 1;
            continue;
        }
        let gt = match find_tag_end(after) {
            Some(i) => i,
            None => {
                pos = lt + 1;
                continue;
            }
        };
        let body = match xml.get(lt + 1..lt + 1 + gt) {
            Some(b) => b,
            None => return None,
        };
        if let Some(value) = attr_in_tag(body, attr) {
            return Some(value);
        }
        pos = lt + 1 + gt + 1;
    }
    None
}

/// First quoted attribute value named `attr` in a start-tag body (the text
/// between `<` and `>`).
fn attr_in_tag(body: &str, attr: &str) -> Option<String> {
    let name_end = body
        .find(|c: char| c.is_whitespace() || c == '/')
        .unwrap_or(body.len());
    let mut rest = body.get(name_end..)?;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            return None;
        }
        let an_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        if an_end == 0 {
            // Unexpected character (for example a stray quote): skip it.
            rest = rest.get(1..)?;
            continue;
        }
        let name = rest.get(..an_end)?;
        rest = rest.get(an_end..)?;
        rest = rest.trim_start();
        let after_eq = match rest.strip_prefix('=') {
            Some(r) => r,
            None => continue,
        };
        rest = after_eq.trim_start();
        let quote = match rest.chars().next() {
            Some(q @ ('"' | '\'')) => q,
            _ => continue,
        };
        rest = rest.get(quote.len_utf8()..)?;
        let end = match rest.find(quote) {
            Some(i) => i,
            None => return None,
        };
        let value = rest.get(..end)?;
        if name == attr {
            return Some(value.to_string());
        }
        rest = rest.get(end + quote.len_utf8()..)?;
    }
}

/// Distinct start tag names in document order, joined with `|`. Closing tags,
/// comments, processing instructions, CDATA sections and declarations are
/// skipped; names are kept as written (including any namespace prefix).
pub fn xml_tags(xml: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml.get(pos..).and_then(|rest| rest.find('<')) {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = match xml.get(lt + 1..) {
            Some(a) => a,
            None => break,
        };
        if after.starts_with('/') {
            pos = match after.find('>') {
                Some(i) => lt + 1 + i + 1,
                None => break,
            };
            continue;
        }
        let name_end = after
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(after.len());
        let name = &after[..name_end];
        if !name.is_empty() && !seen.contains(&name) {
            seen.push(name);
        }
        pos = lt + 1 + name_end;
    }
    seen.join("|")
}

/// Name of the root element (the first start tag, skipping comments,
/// processing instructions, declarations and CDATA), or NULL when the
/// document has no element. Namespace prefixes are kept as written.
pub fn xml_root(xml: &str) -> Option<String> {
    let mut pos = 0usize;
    while let Some(rel) = xml.get(pos..)?.find('<') {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = xml.get(lt + 1..)?;
        if after.starts_with('/') || after.starts_with('!') || after.starts_with('?') {
            pos = lt + 1;
            continue;
        }
        let name_end = after
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/' || c == '<')
            .unwrap_or(after.len());
        let name = &after[..name_end];
        if !name.is_empty() {
            return Some(name.to_string());
        }
        pos = lt + 1;
    }
    None
}

/// Contents of every CDATA section joined with `|`. Empty sections are kept,
/// so two empty sections produce `|`. An unterminated section runs to the end
/// of the input.
pub fn xml_cdata(xml: &str) -> String {
    const OPEN: &str = "![CDATA[";
    let mut parts: Vec<&str> = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml.get(pos..).and_then(|rest| rest.find('<')) {
        let lt = pos + rel;
        let after = match xml.get(lt + 1..) {
            Some(a) => a,
            None => break,
        };
        if after.starts_with(OPEN) {
            let start = lt + 1 + OPEN.len();
            let rest = match xml.get(start..) {
                Some(r) => r,
                None => break,
            };
            match rest.find("]]>") {
                Some(i) => {
                    parts.push(&rest[..i]);
                    pos = start + i + 3;
                }
                None => {
                    parts.push(rest);
                    break;
                }
            }
            continue;
        }
        pos = match skip_special(xml, lt) {
            Some(next) => next,
            None => lt + 1,
        };
    }
    parts.join("|")
}

/// Remove `<!-- ... -->` comments, leaving every other byte untouched
/// (including comment-like text inside CDATA sections). An unterminated
/// comment removes the rest of the input.
pub fn xml_strip_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut copied = 0usize;
    let mut scan = 0usize;
    while let Some(rel) = xml.get(scan..).and_then(|rest| rest.find('<')) {
        let lt = scan + rel;
        let after = &xml[lt + 1..];
        if after.starts_with("!--") {
            out.push_str(&xml[copied..lt]);
            copied = match after.find("-->") {
                Some(i) => lt + 1 + i + 3,
                None => xml.len(),
            };
            scan = copied;
        } else if after.starts_with("![CDATA[") || after.starts_with('?') || after.starts_with('!')
        {
            scan = match skip_special(xml, lt) {
                Some(next) => next,
                None => lt + 1,
            };
        } else {
            scan = lt + 1;
        }
    }
    out.push_str(&xml[copied..]);
    out
}

/// Shallow well-formedness check: 1 when start and end tags are balanced and
/// the document has exactly one top-level element, 0 otherwise.
///
/// This is deliberately not a validating parser. Limitations: text content is
/// not checked (entities, a stray `&` or non-whitespace text outside the root
/// element), attribute syntax and duplicate attributes are not validated,
/// namespace bindings are not resolved, and a DOCTYPE internal subset is only
/// skipped, not checked. Comments, CDATA, processing instructions and
/// declarations are skipped. Tag names are case sensitive.
pub fn xml_well_formed(xml: &str) -> i64 {
    let mut stack: Vec<&str> = Vec::new();
    let mut roots = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = xml.get(pos..).and_then(|rest| rest.find('<')) {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = match xml.get(lt + 1..) {
            Some(a) => a,
            None => return 0,
        };
        if let Some(close_body) = after.strip_prefix('/') {
            let name_end = close_body
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(close_body.len());
            let name = &close_body[..name_end];
            if name.is_empty() || stack.pop() != Some(name) {
                return 0;
            }
            let gt = match after.find('>') {
                Some(i) => i,
                None => return 0,
            };
            pos = lt + 1 + gt + 1;
            if stack.is_empty() {
                roots += 1;
            }
        } else if after.starts_with('!') || after.starts_with('?') {
            pos = lt + 1;
        } else {
            let name_end = after
                .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                .unwrap_or(after.len());
            let name = &after[..name_end];
            if name.is_empty() {
                return 0;
            }
            if stack.is_empty() && roots > 0 {
                return 0;
            }
            let gt = match find_tag_end(after) {
                Some(i) => i,
                None => return 0,
            };
            let self_closing = after[..gt].trim_end().ends_with('/');
            if self_closing {
                if stack.is_empty() {
                    roots += 1;
                }
            } else {
                stack.push(name);
            }
            pos = lt + 1 + gt + 1;
        }
    }
    if !stack.is_empty() || roots != 1 {
        return 0;
    }
    1
}

/// Locate the next start tag named `tag` at or after `from`.
/// Returns `(tag_start, name_end, content_start, self_closing)` where
/// `content_start` is the index just past the closing `>`.
fn find_start_tag(xml: &str, tag: &str, from: usize) -> Option<(usize, usize, usize, bool)> {
    if tag.is_empty() || from > xml.len() {
        return None;
    }
    let open = format!("<{}", tag);
    let mut pos = from;
    while let Some(rel) = xml.get(pos..)?.find('<') {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = xml.get(lt..)?;
        if after.starts_with(&open) {
            let name_end = lt + open.len();
            let tail = xml.get(name_end..)?;
            let boundary =
                matches!(tail.chars().next(), Some(c) if c == '>' || c == '/' || c.is_whitespace());
            if boundary {
                if let Some(gt_rel) = find_tag_end(tail) {
                    let self_closing = tail[..gt_rel].trim_end().ends_with('/');
                    return Some((lt, name_end, name_end + gt_rel + 1, self_closing));
                }
            }
        }
        pos = lt + 1;
    }
    None
}

/// Locate the next `</tag>` at or after `from`.
/// Returns `(tag_start, index just past the closing '>')`. Whitespace before
/// the closing `>` is accepted.
fn find_close_tag(xml: &str, tag: &str, from: usize) -> Option<(usize, usize)> {
    if tag.is_empty() || from > xml.len() {
        return None;
    }
    let close = format!("</{}", tag);
    let mut pos = from;
    while let Some(rel) = xml.get(pos..)?.find('<') {
        let lt = pos + rel;
        if let Some(next) = skip_special(xml, lt) {
            pos = next;
            continue;
        }
        let after = xml.get(lt..)?;
        if after.starts_with(&close) {
            let tail = xml.get(lt + close.len()..)?;
            let boundary = matches!(tail.chars().next(), Some(c) if c == '>' || c.is_whitespace());
            if boundary {
                if let Some(gt) = tail.find('>') {
                    return Some((lt, lt + close.len() + gt + 1));
                }
            }
        }
        pos = lt + 1;
    }
    None
}

/// Inner text and end position of the first non-self-closing `<tag>...</tag>`
/// at or after `from`. Nested same-name tags are balanced by depth.
fn next_tag_text<'a>(xml: &'a str, tag: &str, from: usize) -> Option<(&'a str, usize)> {
    if tag.is_empty() {
        return None;
    }
    let mut pos = from;
    while let Some((_, _, content_start, self_closing)) = find_start_tag(xml, tag, pos) {
        if self_closing {
            pos = content_start;
            continue;
        }
        let mut depth = 1usize;
        let mut cursor = content_start;
        let mut close_span: Option<(usize, usize)> = None;
        while depth > 0 {
            let next_open = find_start_tag(xml, tag, cursor);
            let next_close = find_close_tag(xml, tag, cursor);
            match (next_open, next_close) {
                (_, None) => break,
                (None, Some((close_start, after))) => {
                    depth -= 1;
                    cursor = after;
                    if depth == 0 {
                        close_span = Some((close_start, after));
                    }
                }
                (
                    Some((open_start, _, open_content, open_self_closing)),
                    Some((close_start, after)),
                ) => {
                    if open_start < close_start {
                        if !open_self_closing {
                            depth += 1;
                        }
                        cursor = open_content;
                    } else {
                        depth -= 1;
                        cursor = after;
                        if depth == 0 {
                            close_span = Some((close_start, after));
                        }
                    }
                }
            }
        }
        if let Some((close_start, close_end)) = close_span {
            let inner = xml.get(content_start..close_start)?;
            return Some((inner, close_end));
        }
        return None;
    }
    None
}

/// If `lt` points at a comment, CDATA section, processing instruction or
/// declaration, return the index just past it; otherwise `None`.
fn skip_special(xml: &str, lt: usize) -> Option<usize> {
    let after = xml.get(lt + 1..)?;
    if after.starts_with("!--") {
        return Some(match after.find("-->") {
            Some(i) => lt + 1 + i + 3,
            None => xml.len(),
        });
    }
    if after.starts_with("![CDATA[") {
        return Some(match after.find("]]>") {
            Some(i) => lt + 1 + i + 3,
            None => xml.len(),
        });
    }
    if after.starts_with('?') {
        return Some(match after.find("?>") {
            Some(i) => lt + 1 + i + 2,
            None => xml.len(),
        });
    }
    if after.starts_with('!') {
        return Some(match skip_declaration(&after[1..]) {
            Some(end) => lt + 2 + end,
            None => xml.len(),
        });
    }
    None
}

/// Scan a `<!...>` declaration body (everything after `<!`) and return the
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn one<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> rusqlite::Result<T> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn escape_and_unescape_roundtrip() -> rusqlite::Result<()> {
        let db = setup()?;
        let escaped: String = one(&db, "SELECT xml_escape('<a href=\"x\">&</a>')")?;
        assert_eq!(escaped, "&lt;a href=&quot;x&quot;&gt;&amp;&lt;/a&gt;");
        let back: String = db.query_row("SELECT xml_unescape(?1)", params![escaped], |row| {
            row.get(0)
        })?;
        assert_eq!(back, "<a href=\"x\">&</a>");
        Ok(())
    }

    #[test]
    fn unescape_numeric_references() -> rusqlite::Result<()> {
        let db = setup()?;
        let decoded: String = one(&db, "SELECT xml_unescape('&#65;&#x41;&apos;')")?;
        assert_eq!(decoded, "AA'");
        let kept: String = one(&db, "SELECT xml_unescape('&unknown; x')")?;
        assert_eq!(kept, "&unknown; x");
        Ok(())
    }

    #[test]
    fn unescape_keeps_out_of_range_references() -> rusqlite::Result<()> {
        let db = setup()?;
        let out: String = one(
            &db,
            "SELECT xml_unescape('&#x110000;|&#xD800;|&#0;|&#x1F600;|&#99999999999999999999;|&#+65;')",
        )?;
        assert_eq!(
            out,
            "&#x110000;|&#xD800;|&#0;|😀|&#99999999999999999999;|&#+65;"
        );
        Ok(())
    }

    #[test]
    fn extract_tag_text() -> rusqlite::Result<()> {
        let db = setup()?;
        let joined: String = one(&db, "SELECT xml_tag_text('<r><i>a</i><i>b</i></r>', 'i')")?;
        assert_eq!(joined, "a|b");
        let nested: String = one(&db, "SELECT xml_tag_text('<i>x<i>y</i>z</i>', 'i')")?;
        assert_eq!(nested, "x<i>y</i>z");
        let case: String = one(&db, "SELECT xml_tag_text('<Item>a</Item>', 'item')")?;
        assert_eq!(case, "");
        Ok(())
    }

    #[test]
    fn tag_text_skips_comments_cdata_and_quoted_gt() -> rusqlite::Result<()> {
        let db = setup()?;
        let got: String = one(
            &db,
            r#"SELECT xml_tag_text('<i a="x>y">a<!-- <i> --><![CDATA[</i>]]>b</i>', 'i')"#,
        )?;
        assert_eq!(got, r#"a<!-- <i> --><![CDATA[</i>]]>b"#);
        let spaced: String = one(&db, "SELECT xml_tag_text('<i>x</i >', 'i')")?;
        assert_eq!(spaced, "x");
        Ok(())
    }

    #[test]
    fn detect_tags_and_attributes() -> rusqlite::Result<()> {
        let db = setup()?;
        let hit: i64 = one(&db, "SELECT xml_has_tag('<r><a>1</a></r>', 'a')")?;
        assert_eq!(hit, 1);
        let miss: i64 = one(&db, "SELECT xml_has_tag('<r><ab/></r>', 'a')")?;
        assert_eq!(miss, 0);
        let dq: String = one(&db, "SELECT xml_attr('<a href=\"x\" id=''y''>', 'href')")?;
        assert_eq!(dq, "x");
        let sq: String = one(&db, "SELECT xml_attr('<a id=''y''>', 'id')")?;
        assert_eq!(sq, "y");
        let absent: i64 = one(&db, "SELECT xml_attr('<a>', 'id') IS NULL")?;
        assert_eq!(absent, 1);
        Ok(())
    }

    #[test]
    fn has_tag_ignores_comments_and_cdata() -> rusqlite::Result<()> {
        let db = setup()?;
        let commented: i64 = one(&db, "SELECT xml_has_tag('<r><!-- <a> --></r>', 'a')")?;
        assert_eq!(commented, 0);
        let cdata: i64 = one(&db, "SELECT xml_has_tag('<r><![CDATA[<a>]]></r>', 'a')")?;
        assert_eq!(cdata, 0);
        let real: i64 = one(&db, "SELECT xml_has_tag('<r><a/></r>', 'a')")?;
        assert_eq!(real, 1);
        Ok(())
    }

    #[test]
    fn attr_only_matches_inside_start_tags() -> rusqlite::Result<()> {
        let db = setup()?;
        let real: String = one(
            &db,
            r#"SELECT xml_attr('<a title=" href=''fake''" href="x>y">', 'href')"#,
        )?;
        assert_eq!(real, "x>y");
        let bare: i64 = one(&db, "SELECT xml_attr('href=\"x\"', 'href') IS NULL")?;
        assert_eq!(bare, 1);
        let commented: i64 = one(
            &db,
            "SELECT xml_attr('<!-- <a href=\"x\"> -->', 'href') IS NULL",
        )?;
        assert_eq!(commented, 1);
        Ok(())
    }

    #[test]
    fn list_unique_tags() -> rusqlite::Result<()> {
        let db = setup()?;
        let tags: String = one(&db, "SELECT xml_tags('<a><b x=\"1\">t</b><a><c/></a>')")?;
        assert_eq!(tags, "a|b|c");
        let plain: String = one(&db, "SELECT xml_tags('plain text')")?;
        assert_eq!(plain, "");
        Ok(())
    }

    #[test]
    fn new_helpers() -> rusqlite::Result<()> {
        let db = setup()?;
        let root: Option<String> = one(
            &db,
            "SELECT xml_root('<!-- c --><?pi x?><root a=\"1\"><child/></root>')",
        )?;
        assert_eq!(root.as_deref(), Some("root"));
        let no_root: Option<String> = one(&db, "SELECT xml_root('plain')")?;
        assert_eq!(no_root, None);
        let cdata: String = one(
            &db,
            "SELECT xml_cdata('<a><![CDATA[x<y]]>z<![CDATA[w]]></a>')",
        )?;
        assert_eq!(cdata, "x<y|w");
        let stripped: String = one(
            &db,
            "SELECT xml_strip_comments('a<!-- x -->b<![CDATA[<!--keep-->]]>c')",
        )?;
        assert_eq!(stripped, "ab<![CDATA[<!--keep-->]]>c");
        let first: Option<String> = one(&db, "SELECT xml_first_tag_text('<a>1</a><a>2</a>', 'a')")?;
        assert_eq!(first.as_deref(), Some("1"));
        let none: Option<String> = one(&db, "SELECT xml_first_tag_text('<a/>', 'a')")?;
        assert_eq!(none, None);
        Ok(())
    }

    #[test]
    fn well_formed_smoke() -> rusqlite::Result<()> {
        let db = setup()?;
        let good: i64 = one(
            &db,
            "SELECT xml_well_formed('<?xml version=\"1.0\"?><a><b/><c>x</c></a>')",
        )?;
        assert_eq!(good, 1);
        let mismatch: i64 = one(&db, "SELECT xml_well_formed('<a><b></a>')")?;
        assert_eq!(mismatch, 0);
        let two_roots: i64 = one(&db, "SELECT xml_well_formed('<a/><b/>')")?;
        assert_eq!(two_roots, 0);
        let text: i64 = one(&db, "SELECT xml_well_formed('plain text')")?;
        assert_eq!(text, 0);
        let commented: i64 = one(&db, "SELECT xml_well_formed('<a><!-- </a> --></a>')")?;
        assert_eq!(commented, 1);
        Ok(())
    }

    #[test]
    fn null_and_non_text_arguments_error() -> rusqlite::Result<()> {
        let db = setup()?;
        assert!(db
            .query_row("SELECT xml_escape(NULL)", [], |row| row.get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("SELECT xml_tags(42)", [], |row| row.get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn empty_inputs_are_safe() -> rusqlite::Result<()> {
        let db = setup()?;
        let esc: String = one(&db, "SELECT xml_escape('')")?;
        assert_eq!(esc, "");
        let tags: String = one(&db, "SELECT xml_tags('')")?;
        assert_eq!(tags, "");
        let text: String = one(&db, "SELECT xml_tag_text('', 'a')")?;
        assert_eq!(text, "");
        let attr: Option<String> = one(&db, "SELECT xml_attr('<a>', '')")?;
        assert_eq!(attr, None);
        let root: Option<String> = one(&db, "SELECT xml_root('')")?;
        assert_eq!(root, None);
        Ok(())
    }
}
