//! HTML helpers for SQL: a small, forgiving scanner for titles, visible text,
//! start tags, attributes, links, meta tags, script/style removal, table rows,
//! image sources and a shallow tag-balance check.
//!
//! This module is NOT a complete DOM implementation and not a conforming HTML
//! parser; it is a simplified string scanner. It does handle quoted attribute
//! values (a `>` inside quotes does not end a tag), comments (`<!-- ... -->`),
//! CDATA sections, declarations such as `<!DOCTYPE html>` and processing
//! instructions. `<script>` and `<style>` contents are treated as raw text.
//!
//! Entity references are decoded (`&amp; &lt; &gt; &quot; &apos; &nbsp;` and
//! numeric references); unknown references are kept verbatim.
//!
//! Known limitations: implicit end tags (`<li>` without `</li>`) are not
//! inferred, `</script>` inside a JavaScript string ends the script early,
//! namespaces are not resolved, and nested tables confuse `html_table_rows`.
//!
//! `html_table_rows` returns rows separated by `:` and cells inside a row
//! separated by `|`, for example `a|b:c` for two rows. Empty cells are kept as
//! empty strings.

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("html_title", 1, flags(), |ctx| Ok(html_title(&s(ctx, 0)?)))?;
    db.create_scalar_function("html_text", 1, flags(), |ctx| Ok(html_text(&s(ctx, 0)?)))?;
    db.create_scalar_function("html_elements", 2, flags(), |ctx| {
        Ok(html_elements(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("html_attr", 3, flags(), |ctx| {
        Ok(html_attr(&s(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("html_links", 1, flags(), |ctx| Ok(html_links(&s(ctx, 0)?)))?;
    db.create_scalar_function("html_meta", 2, flags(), |ctx| {
        Ok(html_meta(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("html_strip_scripts", 1, flags(), |ctx| {
        Ok(html_strip_scripts(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("html_table_rows", 1, flags(), |ctx| {
        Ok(html_table_rows(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("html_img_srcs", 1, flags(), |ctx| {
        Ok(html_img_srcs(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("html_is_well_formed", 1, flags(), |ctx| {
        Ok(html_is_well_formed(&s(ctx, 0)?))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Scanner
// ---------------------------------------------------------------------------

/// One item produced while scanning HTML.
enum Item<'a> {
    /// Character data between tags (including CDATA contents).
    Text(&'a str),
    /// A start tag such as `<a href="x">`.
    Start(Tag<'a>),
    /// An end tag such as `</a>`; the name is returned as written.
    End(&'a str),
    /// A comment, declaration or processing instruction.
    Skipped,
}

/// A start tag split into its parts.
struct Tag<'a> {
    /// Element name as written (compare case-insensitively).
    name: &'a str,
    /// The whole tag, from `<` through the closing `>`.
    raw: &'a str,
    /// Everything after the name up to (not including) `>`.
    attrs: &'a str,
    /// Whether the tag ends with `/>`.
    self_closing: bool,
}

/// A minimal left-to-right HTML scanner.
struct Scanner<'a> {
    html: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(html: &'a str) -> Self {
        Scanner { html, pos: 0 }
    }

    /// Next item, or `None` at the end of the input.
    fn next(&mut self) -> Option<Item<'a>> {
        let html = self.html;
        if self.pos >= html.len() {
            return None;
        }
        let rest = html.get(self.pos..)?;
        let lt = match rest.find('<') {
            Some(rel) => self.pos + rel,
            None => {
                self.pos = html.len();
                return Some(Item::Text(rest));
            }
        };
        if lt > self.pos {
            let text = html.get(self.pos..lt)?;
            self.pos = lt;
            return Some(Item::Text(text));
        }
        match self.markup(lt) {
            Some(item) => Some(item),
            None => {
                // A lone `<` that does not open markup is literal text.
                self.pos = lt + 1;
                Some(Item::Text(html.get(lt..lt + 1)?))
            }
        }
    }

    /// Parse the markup that starts at `lt` (which points at `<`).
    /// Returns `None` when it is not markup after all.
    fn markup(&mut self, lt: usize) -> Option<Item<'a>> {
        let html = self.html;
        let len = html.len();
        let rest = html.get(lt..)?;
        if rest.starts_with("<!--") {
            self.pos = match rest.find("-->") {
                Some(i) => lt + i + 3,
                None => len,
            };
            return Some(Item::Skipped);
        }
        if rest.starts_with("<![CDATA[") {
            let start = lt + 9;
            let tail = html.get(start..)?;
            return match tail.find("]]>") {
                Some(i) => {
                    self.pos = start + i + 3;
                    html.get(start..start + i).map(Item::Text)
                }
                None => {
                    self.pos = len;
                    Some(Item::Text(tail))
                }
            };
        }
        if rest.starts_with("<!") {
            self.pos = match find_declaration_end(rest) {
                Some(i) => lt + i + 1,
                None => len,
            };
            return Some(Item::Skipped);
        }
        if rest.starts_with("<?") {
            self.pos = match find_tag_end(rest) {
                Some(i) => lt + i + 1,
                None => len,
            };
            return Some(Item::Skipped);
        }
        if let Some(after) = rest.strip_prefix("</") {
            let name_len = after
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(after.len());
            let name = after.get(..name_len)?;
            self.pos = match find_tag_end(rest) {
                Some(i) => lt + i + 1,
                None => len,
            };
            return Some(Item::End(name));
        }
        let mut chars = rest.chars();
        let _ = chars.next();
        match chars.next() {
            Some(c) if c.is_ascii_alphabetic() => {}
            _ => return None,
        }
        let gt = lt + find_tag_end(rest)?;
        let raw = html.get(lt..gt + 1)?;
        let body = html.get(lt + 1..gt)?;
        let name_len = body
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body.get(..name_len)?;
        if name.is_empty() {
            return None;
        }
        let attrs = body.get(name_len..)?;
        let self_closing = body.trim_end().ends_with('/');
        self.pos = gt + 1;
        Some(Item::Start(Tag {
            name,
            raw,
            attrs,
            self_closing,
        }))
    }

    /// Skip the contents of a raw-text element (`script`/`style`) up to its
    /// closing tag. The closing tag itself is left for the next call.
    fn skip_raw_text(&mut self, name: &str) {
        match find_close_tag(self.html, self.pos, name) {
            Some(at) => self.pos = at,
            None => self.pos = self.html.len(),
        }
    }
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

/// Index of the `>` that ends a declaration, respecting quotes and the
/// bracketed internal subset of a DOCTYPE.
fn find_declaration_end(s: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut brackets = 0usize;
    for (i, c) in s.char_indices() {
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
                '>' if brackets == 0 => return Some(i),
                _ => {}
            },
        }
    }
    None
}

/// ASCII case-insensitive search, returning a byte offset on a char boundary.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let n = needle.len();
    if n == 0 || haystack.len() < n {
        return None;
    }
    for (i, _) in haystack.char_indices() {
        if let Some(window) = haystack.get(i..i.saturating_add(n)) {
            if window.eq_ignore_ascii_case(needle) {
                return Some(i);
            }
        }
    }
    None
}

/// Position of the `</name` closing tag at or after `from`, where the name is
/// followed by `>`, `/` or whitespace.
fn find_close_tag(html: &str, from: usize, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let needle = format!("</{}", name);
    let mut from = from;
    while let Some(rest) = html.get(from..) {
        let rel = match find_ci(rest, &needle) {
            Some(rel) => rel,
            None => return None,
        };
        let at = from + rel + needle.len();
        match html.get(at..).and_then(|tail| tail.chars().next()) {
            Some(c) if c == '>' || c == '/' || c.is_whitespace() => return Some(from + rel),
            _ => from += rel + 1,
        }
    }
    None
}

/// Elements whose content is raw text rather than markup.
fn is_raw_text(name: &str) -> bool {
    name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style")
}

/// HTML void elements, which never have a closing tag.
fn is_void(name: &str) -> bool {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ];
    VOID.iter().any(|v| name.eq_ignore_ascii_case(v))
}

/// Elements rendered as blocks; used to insert word breaks in extracted text.
fn is_block(name: &str) -> bool {
    const BLOCK: &[&str] = &[
        "address",
        "article",
        "aside",
        "blockquote",
        "br",
        "dd",
        "div",
        "dl",
        "dt",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "li",
        "main",
        "nav",
        "ol",
        "p",
        "pre",
        "section",
        "table",
        "tbody",
        "td",
        "tfoot",
        "th",
        "thead",
        "tr",
        "ul",
    ];
    BLOCK.iter().any(|b| name.eq_ignore_ascii_case(b))
}

// ---------------------------------------------------------------------------
// Public scalar functions
// ---------------------------------------------------------------------------

/// Inner text of the first `<title>` element, whitespace-collapsed and with
/// entities decoded, or NULL when there is no title.
pub fn html_title(html: &str) -> Option<String> {
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(tag) = item {
            if !tag.self_closing && tag.name.eq_ignore_ascii_case("title") {
                let start = scanner.pos;
                let end = find_close_tag(html, start, "title").unwrap_or(html.len());
                let inner = html.get(start..end).unwrap_or("");
                return Some(collapse_ws(&decode_entities(inner)));
            }
            if !tag.self_closing && is_raw_text(tag.name) {
                scanner.skip_raw_text(tag.name);
            }
        }
    }
    None
}

/// Visible text: tags are dropped, the contents of `script`, `style` and
/// `title` are skipped, CDATA content is kept, entities are decoded and runs
/// of whitespace collapse into one space. Block elements act as word breaks;
/// inline elements do not.
pub fn html_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        match item {
            Item::Text(text) => out.push_str(text),
            Item::Start(tag) => {
                if is_block(tag.name) {
                    out.push(' ');
                }
                if !tag.self_closing
                    && (is_raw_text(tag.name) || tag.name.eq_ignore_ascii_case("title"))
                {
                    scanner.skip_raw_text(tag.name);
                }
            }
            Item::End(name) => {
                if is_block(name) {
                    out.push(' ');
                }
            }
            Item::Skipped => {}
        }
    }
    collapse_ws(&decode_entities(&out))
}

/// Every start tag named `tag` (case-insensitive) as raw text including its
/// attributes, joined with `|`. Empty when there is none or `tag` is empty.
pub fn html_elements(html: &str, tag: &str) -> String {
    if tag.is_empty() {
        return String::new();
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.name.eq_ignore_ascii_case(tag) {
                parts.push(t.raw);
            }
            if !t.self_closing && is_raw_text(t.name) {
                scanner.skip_raw_text(t.name);
            }
        }
    }
    parts.join("|")
}

/// Attribute value `attr` of the first `tag` element that carries it
/// (`tag` and `attr` match case-insensitively; the value is entity-decoded),
/// or NULL when no such attribute exists.
pub fn html_attr(html: &str, tag: &str, attr: &str) -> Option<String> {
    if tag.is_empty() || attr.is_empty() {
        return None;
    }
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.name.eq_ignore_ascii_case(tag) {
                if let Some(value) = attr_value(&t, attr) {
                    return Some(value);
                }
            }
            if !t.self_closing && is_raw_text(t.name) {
                scanner.skip_raw_text(t.name);
            }
        }
    }
    None
}

/// Distinct `href` values of `<a>` tags in document order, joined with `|`.
/// Empty href values are ignored.
pub fn html_links(html: &str) -> String {
    let mut links: Vec<String> = Vec::new();
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.name.eq_ignore_ascii_case("a") {
                if let Some(href) = attr_value(&t, "href") {
                    if !href.is_empty() && !links.contains(&href) {
                        links.push(href);
                    }
                }
            }
            if !t.self_closing && is_raw_text(t.name) {
                scanner.skip_raw_text(t.name);
            }
        }
    }
    links.join("|")
}

/// `content` of the first `<meta name="...">` whose `name` matches
/// (case-insensitive), entity-decoded, or NULL when there is none.
pub fn html_meta(html: &str, name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.name.eq_ignore_ascii_case("meta") {
                let attrs = parse_attrs(t.attrs);
                let matches = attrs
                    .iter()
                    .find(|(n, _)| n.as_str() == "name")
                    .map(|(_, v)| v.eq_ignore_ascii_case(name))
                    .unwrap_or(false);
                if matches {
                    if let Some((_, content)) = attrs.iter().find(|(n, _)| n.as_str() == "content")
                    {
                        return Some(decode_entities(content));
                    }
                }
            }
            if !t.self_closing && is_raw_text(t.name) {
                scanner.skip_raw_text(t.name);
            }
        }
    }
    None
}

/// Remove `<script>...</script>` and `<style>...</style>` elements, tags and
/// contents included. Everything else is left byte-for-byte intact. A
/// self-closing `<script/>` is not removed, and an unterminated script runs to
/// the end of the input.
pub fn html_strip_scripts(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut copied = 0usize;
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.self_closing || !is_raw_text(t.name) {
                continue;
            }
            let start = scanner.pos.saturating_sub(t.raw.len());
            scanner.skip_raw_text(t.name);
            // Consume the matching closing tag, if any.
            let _ = scanner.next();
            let end = scanner.pos;
            if start >= copied {
                out.push_str(html.get(copied..start).unwrap_or(""));
            }
            copied = end;
        }
    }
    out.push_str(html.get(copied..).unwrap_or(""));
    out
}

/// Table row texts: cells of one row are joined with `|`, rows with `:`.
/// Only `td` and `th` cells are collected; cell text is tag-stripped,
/// entity-decoded and whitespace-collapsed, and empty cells are kept.
pub fn html_table_rows(html: &str) -> String {
    let mut rows: Vec<String> = Vec::new();
    let mut cells: Vec<String> = Vec::new();
    let mut cell: Option<String> = None;
    let mut in_row = false;
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        match item {
            Item::Text(text) => {
                if let Some(buf) = cell.as_mut() {
                    buf.push_str(text);
                }
            }
            Item::Start(t) => {
                if t.name.eq_ignore_ascii_case("tr") && !t.self_closing {
                    finish_cell(&mut cell, &mut cells);
                    if in_row || !cells.is_empty() {
                        rows.push(cells.join("|"));
                        cells.clear();
                    }
                    in_row = true;
                } else if in_row
                    && (t.name.eq_ignore_ascii_case("td") || t.name.eq_ignore_ascii_case("th"))
                {
                    finish_cell(&mut cell, &mut cells);
                    cell = Some(String::new());
                } else if cell.is_some() && is_block(t.name) {
                    if let Some(buf) = cell.as_mut() {
                        buf.push(' ');
                    }
                }
                if !t.self_closing && is_raw_text(t.name) {
                    scanner.skip_raw_text(t.name);
                }
            }
            Item::End(name) => {
                if name.eq_ignore_ascii_case("tr") {
                    finish_cell(&mut cell, &mut cells);
                    if in_row || !cells.is_empty() {
                        rows.push(cells.join("|"));
                        cells.clear();
                    }
                    in_row = false;
                } else if name.eq_ignore_ascii_case("td") || name.eq_ignore_ascii_case("th") {
                    finish_cell(&mut cell, &mut cells);
                } else if cell.is_some() && is_block(name) {
                    if let Some(buf) = cell.as_mut() {
                        buf.push(' ');
                    }
                }
            }
            Item::Skipped => {}
        }
    }
    finish_cell(&mut cell, &mut cells);
    if in_row || !cells.is_empty() {
        rows.push(cells.join("|"));
    }
    rows.join(":")
}

/// Close an open cell, storing its normalized text.
fn finish_cell(cell: &mut Option<String>, cells: &mut Vec<String>) {
    if let Some(text) = cell.take() {
        cells.push(collapse_ws(&decode_entities(&text)));
    }
}

/// `src` values of `<img>` tags in document order, joined with `|`.
/// Empty values are ignored; duplicates are kept.
pub fn html_img_srcs(html: &str) -> String {
    let mut srcs: Vec<String> = Vec::new();
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        if let Item::Start(t) = item {
            if t.name.eq_ignore_ascii_case("img") {
                if let Some(src) = attr_value(&t, "src") {
                    if !src.is_empty() {
                        srcs.push(src);
                    }
                }
            }
            if !t.self_closing && is_raw_text(t.name) {
                scanner.skip_raw_text(t.name);
            }
        }
    }
    srcs.join("|")
}

/// Shallow well-formedness check: 1 when every start tag is closed by a
/// matching end tag (void and self-closing elements excepted), 0 otherwise.
///
/// Limitations: this is not a parser. HTML's optional end tags (`<li>`,
/// `<p>`, ...) are not inferred, so ordinary tag-soup HTML often yields 0;
/// attribute syntax is not validated and namespaces are not resolved. Tag
/// names are compared case-insensitively. An empty input is balanced (1).
pub fn html_is_well_formed(html: &str) -> i64 {
    let mut stack: Vec<&str> = Vec::new();
    let mut scanner = Scanner::new(html);
    while let Some(item) = scanner.next() {
        match item {
            Item::Start(t) => {
                if t.self_closing || is_void(t.name) {
                    continue;
                }
                stack.push(t.name);
                if is_raw_text(t.name) {
                    scanner.skip_raw_text(t.name);
                }
            }
            Item::End(name) => match stack.pop() {
                Some(open) if open.eq_ignore_ascii_case(name) => {}
                _ => return 0,
            },
            _ => {}
        }
    }
    if stack.is_empty() {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Attribute and entity helpers
// ---------------------------------------------------------------------------

/// Parse a start-tag attribute body into `(name, value)` pairs. Names are
/// lowercased; values are returned undecoded. Unquoted and valueless
/// attributes are accepted.
fn parse_attrs(attrs: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut rest = attrs;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() || rest.starts_with('/') {
            break;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        if name_end == 0 {
            // A stray character such as a quote: skip one char and retry.
            let mut chars = rest.char_indices();
            let _ = chars.next();
            rest = match chars.next() {
                Some((i, _)) => rest.get(i..).unwrap_or(""),
                None => "",
            };
            continue;
        }
        let name = match rest.get(..name_end) {
            Some(n) => n,
            None => break,
        };
        rest = rest.get(name_end..).unwrap_or("");
        rest = rest.trim_start();
        let mut value = String::new();
        if let Some(after_eq) = rest.strip_prefix('=') {
            rest = after_eq.trim_start();
            match rest.chars().next() {
                Some(q) if q == '"' || q == '\'' => {
                    let inner = rest.get(q.len_utf8()..).unwrap_or("");
                    match inner.find(q) {
                        Some(end) => {
                            value = inner.get(..end).unwrap_or("").to_string();
                            rest = inner.get(end + q.len_utf8()..).unwrap_or("");
                        }
                        None => {
                            value = inner.to_string();
                            rest = "";
                        }
                    }
                }
                Some(_) => {
                    let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
                    value = rest.get(..end).unwrap_or("").to_string();
                    rest = rest.get(end..).unwrap_or("");
                }
                None => {}
            }
        }
        out.push((name.to_ascii_lowercase(), value));
    }
    out
}

/// First value of attribute `attr` in a start tag, entity-decoded.
fn attr_value(tag: &Tag<'_>, attr: &str) -> Option<String> {
    parse_attrs(tag.attrs)
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(attr))
        .map(|(_, value)| decode_entities(&value))
}

/// Decode the common named entities and numeric character references.
/// Unknown references are kept verbatim.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let semi = match tail.find(';') {
            Some(i) => i,
            None => {
                out.push_str(tail);
                return out;
            }
        };
        match decode_entity(&tail[1..semi]) {
            Some(c) => out.push(c),
            None => out.push_str(&tail[..semi + 1]),
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Decode one entity body (the text between `&` and `;`).
fn decode_entity(body: &str) -> Option<char> {
    match body {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        "nbsp" => return Some(' '),
        _ => {}
    }
    let digits = body.strip_prefix('#')?;
    let code = match digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        Some(hex) => {
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        }
        None => {
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            digits.parse::<u32>().ok()?
        }
    };
    char::from_u32(code)
}

/// Collapse runs of whitespace into single spaces and trim the ends.
fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn one<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> rusqlite::Result<T> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn title_text_and_links() -> rusqlite::Result<()> {
        let db = setup()?;
        let title: Option<String> = one(
            &db,
            r#"SELECT html_title('<html><head><title> Hi &amp; bye </title></head></html>')"#,
        )?;
        assert_eq!(title.as_deref(), Some("Hi & bye"));
        let none: Option<String> = one(&db, "SELECT html_title('<p>no title</p>')")?;
        assert_eq!(none, None);
        let text: String = one(
            &db,
            r#"SELECT html_text('<p>a <b>b</b></p><p>c</p><script>if (a < b) {}</script>')"#,
        )?;
        assert_eq!(text, "a b c");
        let links: String = one(
            &db,
            r#"SELECT html_links('<a href="x">1</a><a href="y">2</a><a href="x">3</a>')"#,
        )?;
        assert_eq!(links, "x|y");
        Ok(())
    }

    #[test]
    fn elements_attributes_meta_and_images() -> rusqlite::Result<()> {
        let db = setup()?;
        let els: String = one(
            &db,
            r#"SELECT html_elements('<div id="a"><p>x</p><div class="b">y</div></div>', 'div')"#,
        )?;
        assert_eq!(els, r#"<div id="a">|<div class="b">"#);
        let attr: Option<String> = one(
            &db,
            r#"SELECT html_attr('<a href="1"><a href="2">', 'a', 'href')"#,
        )?;
        assert_eq!(attr.as_deref(), Some("1"));
        let missing: Option<String> = one(&db, r#"SELECT html_attr('<a>', 'a', 'href')"#)?;
        assert_eq!(missing, None);
        let meta: Option<String> = one(
            &db,
            r#"SELECT html_meta('<meta name="viewport" content="width=device-width"><meta name="x" content="y">', 'X')"#,
        )?;
        assert_eq!(meta.as_deref(), Some("y"));
        let imgs: String = one(
            &db,
            r#"SELECT html_img_srcs('<img src="a.png"><img alt="x" src="b.png">')"#,
        )?;
        assert_eq!(imgs, "a.png|b.png");
        Ok(())
    }

    #[test]
    fn scripts_tables_and_balance() -> rusqlite::Result<()> {
        let db = setup()?;
        let stripped: String = one(
            &db,
            "SELECT html_strip_scripts('<p>a</p><script>bad()</script><style>.x{}</style><p>b</p>')",
        )?;
        assert_eq!(stripped, "<p>a</p><p>b</p>");
        let rows: String = one(
            &db,
            "SELECT html_table_rows('<table><tr><td>a</td><th>b</th></tr><tr><td>c</td></tr></table>')",
        )?;
        assert_eq!(rows, "a|b:c");
        let good: i64 = one(&db, "SELECT html_is_well_formed('<div><p>x</p><br></div>')")?;
        assert_eq!(good, 1);
        let bad: i64 = one(&db, "SELECT html_is_well_formed('<div><p>x</div>')")?;
        assert_eq!(bad, 0);
        Ok(())
    }

    #[test]
    fn empty_and_unclosed_input_is_safe() -> rusqlite::Result<()> {
        let db = setup()?;
        let text: String = one(&db, "SELECT html_text('')")?;
        assert_eq!(text, "");
        let title: Option<String> = one(&db, "SELECT html_title('')")?;
        assert_eq!(title, None);
        let unclosed: String = one(&db, "SELECT html_text('<div')")?;
        assert_eq!(unclosed, "<div");
        let elements: String = one(&db, "SELECT html_elements('<a>', '')")?;
        assert_eq!(elements, "");
        let script: String = one(&db, "SELECT html_strip_scripts('a<script>b')")?;
        assert_eq!(script, "a");
        Ok(())
    }
}
