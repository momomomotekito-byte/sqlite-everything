//! Full HTML5 parsing for SQL, backed by the `scraper` crate (html5ever).
//! Compiled with the `html_pro` Cargo feature.
//!
//! This module is the heavyweight counterpart of `html_dom.rs`.
//! `html_dom.rs` is a hand-written, forgiving string scanner without a DOM:
//! it recognizes tags by pattern matching and documents its own limitations
//! (no implied end tags, no namespaces, nested tables confuse row
//! extraction, ...). This module instead builds a real HTML5 document tree,
//! so CSS selector queries, attribute lookup, table structure and
//! re-serialization follow the HTML5 parsing algorithm.
//!
//! Function families:
//! - `html_pro_select*`: query the DOM with a CSS selector and return the
//!   matched texts, attribute values, match count or outer HTML, joined
//!   with `|`.
//! - `html_pro_text`, `html_pro_links`, `html_pro_meta`, `html_pro_tables`,
//!   `html_pro_clean`, `html_pro_parse_ok`: convenience extractors.
//!
//! Invalid input yields NULL, never an error: SQL NULL or non-text
//! arguments, CSS selectors that do not parse, and text arguments larger
//! than `MAX_INPUT_BYTES` (64 MiB). Multi-value results keep document order
//! and are joined with `|`, so a `|` inside a value is not escaped.
//! `html_pro_tables` returns hand-written JSON because the allowed
//! dependencies are std, rusqlite and scraper only.
//!
//! Parsing dominates the cost of every function here, so parsed documents
//! and compiled selectors are cached per thread (LRU): calling several
//! `html_pro_*` functions on the same HTML text pays for the parse once.

use std::cell::RefCell;

use crate::util::{flags, s};
use rusqlite::functions::Context;
use scraper::{ElementRef, Html, Node, Selector};

/// Upper bound for every text argument (64 MiB).
const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;

/// Parsed documents kept per thread, most recently used first.
const DOCUMENT_CACHE_CAPACITY: usize = 4;

/// Compiled selectors kept per thread, most recently used first.
const SELECTOR_CACHE_CAPACITY: usize = 32;

/// One cached parse, keyed by the exact input text.
struct CachedDocument {
    html: Box<str>,
    document: Html,
}

/// One cached selector, keyed by the exact CSS text.
struct CachedSelector {
    css: Box<str>,
    selector: Selector,
}

thread_local! {
    /// Parsed documents, most recently used first.
    static DOCUMENT_CACHE: RefCell<Vec<CachedDocument>> = const { RefCell::new(Vec::new()) };
    /// Compiled selectors, most recently used first.
    static SELECTOR_CACHE: RefCell<Vec<CachedSelector>> = const { RefCell::new(Vec::new()) };
}

/// Register every `html_pro` scalar function on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("html_pro_select", 2, flags(), |ctx| {
        Ok(match (bounded_arg(ctx, 0), bounded_arg(ctx, 1)) {
            (Some(html), Some(css)) => html_pro_select(&html, &css),
            _ => None,
        })
    })?;
    db.create_scalar_function("html_pro_select_attr", 3, flags(), |ctx| {
        Ok(
            match (
                bounded_arg(ctx, 0),
                bounded_arg(ctx, 1),
                bounded_arg(ctx, 2),
            ) {
                (Some(html), Some(css), Some(attr)) => html_pro_select_attr(&html, &css, &attr),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("html_pro_select_count", 2, flags(), |ctx| {
        Ok(match (bounded_arg(ctx, 0), bounded_arg(ctx, 1)) {
            (Some(html), Some(css)) => html_pro_select_count(&html, &css),
            _ => None,
        })
    })?;
    db.create_scalar_function("html_pro_select_html", 2, flags(), |ctx| {
        Ok(match (bounded_arg(ctx, 0), bounded_arg(ctx, 1)) {
            (Some(html), Some(css)) => html_pro_select_html(&html, &css),
            _ => None,
        })
    })?;
    db.create_scalar_function("html_pro_text", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_text(&html)))
    })?;
    db.create_scalar_function("html_pro_links", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_links(&html)))
    })?;
    db.create_scalar_function("html_pro_meta", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_meta(&html)))
    })?;
    db.create_scalar_function("html_pro_tables", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_tables(&html)))
    })?;
    db.create_scalar_function("html_pro_parse_ok", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_parse_ok(&html)))
    })?;
    db.create_scalar_function("html_pro_clean", 1, flags(), |ctx| {
        Ok(bounded_arg(ctx, 0).map(|html| html_pro_clean(&html)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-thread parse and selector caches
// ---------------------------------------------------------------------------

/// Run `f` with the parsed document for `html`, parsing only on a cache miss.
///
/// The per-thread cache keeps the `DOCUMENT_CACHE_CAPACITY` most recently
/// used documents and compares keys by exact text equality. `f` must not call
/// back into `with_document`: the cache stays borrowed while it runs.
fn with_document<R>(html: &str, f: impl FnOnce(&Html) -> R) -> R {
    DOCUMENT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let index = match cache.iter().position(|entry| entry.html.as_ref() == html) {
            Some(index) => {
                if index > 0 {
                    let entry = cache.remove(index);
                    cache.insert(0, entry);
                }
                0
            }
            None => {
                if cache.len() >= DOCUMENT_CACHE_CAPACITY {
                    cache.pop();
                }
                cache.insert(
                    0,
                    CachedDocument {
                        html: Box::from(html),
                        document: Html::parse_document(html),
                    },
                );
                0
            }
        };
        f(&cache[index].document)
    })
}

/// Compile a CSS selector, or `None` when it is invalid.
///
/// Successful parses are cached per thread, keyed by the exact CSS text.
fn parse_selector(css: &str) -> Option<Selector> {
    SELECTOR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(index) = cache.iter().position(|entry| entry.css.as_ref() == css) {
            if index > 0 {
                let entry = cache.remove(index);
                cache.insert(0, entry);
            }
            return Some(cache[0].selector.clone());
        }
        let selector = Selector::parse(css).ok()?;
        if cache.len() >= SELECTOR_CACHE_CAPACITY {
            cache.pop();
        }
        cache.insert(
            0,
            CachedSelector {
                css: Box::from(css),
                selector: selector.clone(),
            },
        );
        Some(selector)
    })
}

// ---------------------------------------------------------------------------
// CSS selection
// ---------------------------------------------------------------------------

/// Whitespace-collapsed text of every element matching `css`, joined with
/// `|` in document order. Elements without text contribute an empty part.
/// Returns `None` when `css` is not a valid selector.
pub fn html_pro_select(html: &str, css: &str) -> Option<String> {
    let selector = parse_selector(css)?;
    Some(with_document(html, |document| {
        let mut out = String::new();
        for (index, element) in document.select(&selector).enumerate() {
            if index > 0 {
                out.push('|');
            }
            let mut state = CollapseState::new();
            for text in element.text() {
                state.push(&mut out, text);
            }
        }
        out
    }))
}

/// Value of attribute `attr` (matched ASCII case-insensitively, as HTML
/// lowercases attribute names) for every element matching `css`, joined with
/// `|`. Elements without the attribute are skipped; empty values are kept.
/// Returns `None` when `css` is invalid or `attr` is empty.
pub fn html_pro_select_attr(html: &str, css: &str, attr: &str) -> Option<String> {
    if attr.is_empty() {
        return None;
    }
    let attr = attr.to_ascii_lowercase();
    let selector = parse_selector(css)?;
    Some(with_document(html, |document| {
        let mut out = String::new();
        let mut first = true;
        for element in document.select(&selector) {
            if let Some(value) = element.value().attr(&attr) {
                if !first {
                    out.push('|');
                }
                first = false;
                out.push_str(value);
            }
        }
        out
    }))
}

/// Number of elements matching `css`, or `None` when `css` is invalid.
pub fn html_pro_select_count(html: &str, css: &str) -> Option<i64> {
    let selector = parse_selector(css)?;
    let count = with_document(html, |document| document.select(&selector).count());
    Some(i64::try_from(count).unwrap_or(i64::MAX))
}

/// Outer HTML of every element matching `css`, re-serialized by html5ever and
/// joined with `|` in document order. Returns `None` when `css` is invalid.
pub fn html_pro_select_html(html: &str, css: &str) -> Option<String> {
    let selector = parse_selector(css)?;
    Some(with_document(html, |document| {
        let mut out = String::new();
        for (index, element) in document.select(&selector).enumerate() {
            if index > 0 {
                out.push('|');
            }
            out.push_str(&element.html());
        }
        out
    }))
}

// ---------------------------------------------------------------------------
// Text and link/meta extraction
// ---------------------------------------------------------------------------

/// Visible text of `<body>`: `script`/`style` contents are removed, block
/// elements act as word breaks, and whitespace is collapsed.
pub fn html_pro_text(html: &str) -> String {
    let selector = match parse_selector("body") {
        Some(selector) => selector,
        None => return String::new(),
    };
    with_document(html, |document| match document.select(&selector).next() {
        Some(body) => visible_text(body),
        None => String::new(),
    })
}

/// `href` values of `<a href>` elements in document order, joined with `|`.
/// Empty href values are dropped; duplicates are kept.
pub fn html_pro_links(html: &str) -> String {
    with_document(html, |document| {
        let mut out = String::new();
        let mut first = true;
        // One pass over the element nodes in document order (the same node
        // order `Html::select` walks), writing the joined result directly.
        for element in document.tree.nodes().filter_map(ElementRef::wrap) {
            let value = element.value();
            if value.name() != "a" {
                continue;
            }
            let href = match value.attr("href") {
                Some(href) if !href.is_empty() => href,
                _ => continue,
            };
            if !first {
                out.push('|');
            }
            first = false;
            out.push_str(href);
        }
        out
    })
}

/// `<meta name="...">` entries as `name=content` pairs joined with `|` in
/// document order. Metas without `name` are ignored, a missing `content`
/// becomes an empty value, and `property`/`http-equiv` metas are not
/// reported.
pub fn html_pro_meta(html: &str) -> String {
    with_document(html, |document| {
        let mut out = String::new();
        let mut first = true;
        // One pass, as in `html_pro_links`.
        for element in document.tree.nodes().filter_map(ElementRef::wrap) {
            let value = element.value();
            if value.name() != "meta" {
                continue;
            }
            let name = match value.attr("name") {
                Some(name) if !name.is_empty() => name,
                _ => continue,
            };
            let content = value.attr("content").unwrap_or("");
            if !first {
                out.push('|');
            }
            first = false;
            out.push_str(name);
            out.push('=');
            out.push_str(content);
        }
        out
    })
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

/// Every `<table>` as a JSON array of `{"headers":[...],"rows":[[...]]}`
/// objects in document order.
///
/// The first row becomes `headers` when it contains at least one `<th>`;
/// every other row is a data row. Rows belonging to nested tables stay with
/// their own table. Cell text is whitespace-collapsed and script/style
/// contents are dropped.
pub fn html_pro_tables(html: &str) -> String {
    let table_selector = match parse_selector("table") {
        Some(selector) => selector,
        None => return String::from("[]"),
    };
    let row_selector = match parse_selector("tr") {
        Some(selector) => selector,
        None => return String::from("[]"),
    };
    with_document(html, |document| {
        let mut out = String::from("[");
        for (index, table) in document.select(&table_selector).enumerate() {
            if index > 0 {
                out.push(',');
            }
            let mut headers: Vec<String> = Vec::new();
            let mut rows: Vec<Vec<String>> = Vec::new();
            let mut first_row = true;
            for row in table.select(&row_selector) {
                if !belongs_to_table(row, table) {
                    continue;
                }
                let mut cells: Vec<String> = Vec::new();
                let mut has_th = false;
                for cell in row.child_elements() {
                    match cell.value().name() {
                        "th" => {
                            has_th = true;
                            cells.push(visible_text(cell));
                        }
                        "td" => cells.push(visible_text(cell)),
                        _ => {}
                    }
                }
                if first_row && has_th {
                    headers = cells;
                } else {
                    rows.push(cells);
                }
                first_row = false;
            }

            out.push_str("{\"headers\":");
            push_json_array(&mut out, &headers);
            out.push_str(",\"rows\":[");
            for (row_index, row) in rows.iter().enumerate() {
                if row_index > 0 {
                    out.push(',');
                }
                push_json_array(&mut out, row);
            }
            out.push_str("]}");
        }
        out.push(']');
        out
    })
}

/// Whether `row` belongs to `table` (its nearest ancestor table is it) rather
/// than to a table nested inside it.
fn belongs_to_table(row: ElementRef<'_>, table: ElementRef<'_>) -> bool {
    row.ancestors()
        .filter_map(ElementRef::wrap)
        .find(|element| element.value().name() == "table")
        .map_or(false, |element| element == table)
}

// ---------------------------------------------------------------------------
// Parse status and normalization
// ---------------------------------------------------------------------------

/// 1 for a non-empty document, 0 for an empty (or whitespace-only) one.
///
/// scraper/html5ever never fails: any input is parsed with error recovery
/// into some tree, so "parsed" is only meaningfully different from "not
/// parsed" for empty input.
pub fn html_pro_parse_ok(html: &str) -> i64 {
    if html.trim().is_empty() {
        0
    } else {
        1
    }
}

/// The document parsed and re-serialized by html5ever: normalized tag
/// nesting, implied `<html>`/`<head>`/`<body>` elements made explicit and
/// attributes re-quoted. Empty or whitespace-only input returns an empty
/// string.
pub fn html_pro_clean(html: &str) -> String {
    if html.trim().is_empty() {
        return String::new();
    }
    with_document(html, |document| document.html())
}

// ---------------------------------------------------------------------------
// Argument handling
// ---------------------------------------------------------------------------

/// TEXT argument as an owned string, or `None` for SQL NULL, non-text values
/// and inputs above `MAX_INPUT_BYTES`.
fn bounded_arg(ctx: &Context<'_>, index: usize) -> Option<String> {
    match s(ctx, index) {
        Ok(value) if value.len() <= MAX_INPUT_BYTES => Some(value),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// DOM text walk
// ---------------------------------------------------------------------------

/// One step of the iterative text walk.
enum Walk<'a> {
    /// Visit an element and its children.
    Element(ElementRef<'a>),
    /// Emit a text node.
    Text(&'a str),
    /// A word break (used around block elements).
    Space,
}

/// Push the children of `element` so that they pop in document order.
fn push_children<'a>(stack: &mut Vec<Walk<'a>>, element: ElementRef<'a>) {
    for child in element.children().rev() {
        match child.value() {
            Node::Text(text) => stack.push(Walk::Text(&**text)),
            Node::Element(_) => {
                if let Some(element) = ElementRef::wrap(child) {
                    stack.push(Walk::Element(element));
                }
            }
            _ => {}
        }
    }
}

/// Incremental whitespace collapser: appends text with runs of whitespace
/// turned into one space and both ends trimmed, exactly like
/// `split_whitespace().collect::<Vec<_>>().join(" ")` but without the
/// intermediate vector or string.
struct CollapseState {
    /// Whether a word has been written already.
    has_word: bool,
    /// Whether whitespace was seen after the last word.
    pending_space: bool,
}

impl CollapseState {
    const fn new() -> Self {
        CollapseState {
            has_word: false,
            pending_space: false,
        }
    }

    /// Append `text` to `out`, collapsing whitespace across calls as if all
    /// chunks were concatenated first.
    fn push(&mut self, out: &mut String, text: &str) {
        if text.is_empty() {
            return;
        }
        let leading = text.starts_with(char::is_whitespace);
        let trailing = text.ends_with(char::is_whitespace);
        let mut first_word = true;
        for word in text.split_whitespace() {
            let separated = if first_word {
                self.pending_space || leading
            } else {
                // `split_whitespace` only splits where whitespace was.
                true
            };
            if self.has_word && separated {
                out.push(' ');
            }
            out.push_str(word);
            self.has_word = true;
            first_word = false;
        }
        self.pending_space = trailing;
    }

    /// Record a word break (a block element boundary).
    fn word_break(&mut self) {
        self.pending_space = true;
    }
}

/// Visible text of `root`: `script`/`style` contents are dropped, block
/// elements act as word breaks, whitespace is collapsed and trimmed.
///
/// The text is written into the result string as it is walked (no
/// intermediate buffer), and the walk is iterative, so deeply nested
/// documents cannot overflow the native stack.
fn visible_text(root: ElementRef<'_>) -> String {
    let mut out = String::new();
    let mut state = CollapseState::new();
    let mut stack = vec![Walk::Element(root)];
    while let Some(item) = stack.pop() {
        match item {
            Walk::Text(text) => state.push(&mut out, text),
            Walk::Space => state.word_break(),
            Walk::Element(element) => {
                let name = element.value().name();
                if name == "script" || name == "style" {
                    // Raw-text elements hold code, not page text.
                    continue;
                }
                if is_block(name) {
                    stack.push(Walk::Space);
                }
                push_children(&mut stack, element);
            }
        }
    }
    out
}

/// Elements rendered as blocks; they become word breaks in extracted text.
fn is_block(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

/// Collapse runs of whitespace into one space and trim both ends.
#[allow(dead_code)] // `visible_text` now collapses while it writes.
fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut state = CollapseState::new();
    state.push(&mut out, text);
    out
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

/// Append `values` as a JSON array of string literals.
fn push_json_array(out: &mut String, values: &[String]) {
    out.push('[');
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&json_string(value));
    }
    out.push(']');
}

/// Encode `value` as a JSON string literal by hand.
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
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let code = c as u32;
                out.push_str("\\u00");
                out.push(HEX[(code >> 4) as usize] as char);
                out.push(HEX[(code & 0xF) as usize] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
    fn css_selection_text_attr_count_and_html() -> rusqlite::Result<()> {
        let db = setup()?;
        let html = r#"<ul><li><a href="/x">X</a></li><li><a href="/y">Y</a></li></ul>"#;

        let text: String =
            db.query_row("SELECT html_pro_select(?1, 'a')", [html], |row| row.get(0))?;
        assert_eq!(text, "X|Y");

        // Attribute names are matched case-insensitively.
        let attrs: String = db.query_row(
            "SELECT html_pro_select_attr(?1, 'a', 'HREF')",
            [html],
            |row| row.get(0),
        )?;
        assert_eq!(attrs, "/x|/y");

        let count: i64 = db.query_row("SELECT html_pro_select_count(?1, 'li')", [html], |row| {
            row.get(0)
        })?;
        assert_eq!(count, 2);

        let outer: String =
            db.query_row("SELECT html_pro_select_html(?1, 'a')", [html], |row| {
                row.get(0)
            })?;
        assert_eq!(outer, r#"<a href="/x">X</a>|<a href="/y">Y</a>"#);

        // An invalid selector yields NULL instead of an error.
        let invalid: Option<String> =
            db.query_row("SELECT html_pro_select(?1, 'p[')", [html], |row| row.get(0))?;
        assert_eq!(invalid, None);
        Ok(())
    }

    #[test]
    fn body_text_links_and_meta() -> rusqlite::Result<()> {
        let db = setup()?;
        let html = r#"<html><head><meta name="a" content="1"><meta name="b" content="2"><title>T</title></head><body><p>Hello <b>world</b></p><script>bad()</script><style>.x{}</style><p>second</p><a href="/l">L</a></body></html>"#;

        let text: String = db.query_row("SELECT html_pro_text(?1)", [html], |row| row.get(0))?;
        assert_eq!(text, "Hello world second L");

        let links: String = db.query_row("SELECT html_pro_links(?1)", [html], |row| row.get(0))?;
        assert_eq!(links, "/l");

        let meta: String = db.query_row("SELECT html_pro_meta(?1)", [html], |row| row.get(0))?;
        assert_eq!(meta, "a=1|b=2");
        Ok(())
    }

    #[test]
    fn tables_become_json() -> rusqlite::Result<()> {
        let db = setup()?;
        let html = r#"<table><tr><th>Name</th><th>Qty</th></tr><tr><td>apple</td><td>2</td></tr><tr><td>pear</td><td>1</td></tr></table>"#;
        let json: String = db.query_row("SELECT html_pro_tables(?1)", [html], |row| row.get(0))?;
        assert_eq!(
            json,
            r#"[{"headers":["Name","Qty"],"rows":[["apple","2"],["pear","1"]]}]"#
        );

        // Quotes inside cells are JSON-escaped.
        let quoted: String = db.query_row(
            "SELECT html_pro_tables(?1)",
            [r#"<table><tr><td>a"b</td></tr></table>"#],
            |row| row.get(0),
        )?;
        assert_eq!(quoted, r#"[{"headers":[],"rows":[["a\"b"]]}]"#);
        Ok(())
    }

    #[test]
    fn parse_ok_clean_and_null_handling() -> rusqlite::Result<()> {
        let db = setup()?;

        let ok: i64 = one(&db, "SELECT html_pro_parse_ok('<p>x')")?;
        assert_eq!(ok, 1);
        let empty: i64 = one(&db, "SELECT html_pro_parse_ok('')")?;
        assert_eq!(empty, 0);

        let clean: String = one(&db, "SELECT html_pro_clean('<p>x')")?;
        assert_eq!(clean, "<html><head></head><body><p>x</p></body></html>");
        let empty_clean: String = one(&db, "SELECT html_pro_clean('')")?;
        assert_eq!(empty_clean, "");

        let null_text: Option<String> = one(&db, "SELECT html_pro_text(NULL)")?;
        assert_eq!(null_text, None);
        let null_count: Option<i64> = one(&db, "SELECT html_pro_select_count(NULL, 'p')")?;
        assert_eq!(null_count, None);
        Ok(())
    }

    #[test]
    fn nested_tables_do_not_leak_rows() -> rusqlite::Result<()> {
        let db = setup()?;
        let html = r#"<table><tr><th>Outer</th></tr><tr><td><table><tr><th>Inner</th></tr><tr><td>i</td></tr></table></td></tr></table>"#;
        let json: String = db.query_row("SELECT html_pro_tables(?1)", [html], |row| row.get(0))?;
        assert_eq!(
            json,
            r#"[{"headers":["Outer"],"rows":[["Inner i"]]},{"headers":["Inner"],"rows":[["i"]]}]"#
        );
        Ok(())
    }

    #[test]
    fn cached_parse_and_selector_keep_results_identical() -> rusqlite::Result<()> {
        let db = setup()?;
        let html = "<div><p>one</p><p>two</p></div>";

        // The same input twice must give the same answer (second call hits
        // the document cache).
        let first: String = db.query_row("SELECT html_pro_text(?1)", [html], |row| row.get(0))?;
        let second: String = db.query_row("SELECT html_pro_text(?1)", [html], |row| row.get(0))?;
        assert_eq!(first, "one two");
        assert_eq!(first, second);

        // Repeating a selector reuses the compiled one.
        for _ in 0..3 {
            let selected: String =
                db.query_row("SELECT html_pro_select(?1, 'p')", [html], |row| row.get(0))?;
            assert_eq!(selected, "one|two");
        }

        // More distinct documents than the cache holds still behave.
        for index in 0..(DOCUMENT_CACHE_CAPACITY + 2) {
            let html = format!("<p>item {index}</p>");
            let text: String =
                db.query_row("SELECT html_pro_text(?1)", [html.as_str()], |row| {
                    row.get(0)
                })?;
            assert_eq!(text, format!("item {index}"));
        }
        Ok(())
    }

    #[test]
    fn collapse_matches_split_whitespace_join() {
        let cases = [
            "",
            " ",
            "a",
            " a ",
            "a  b",
            "a\n\tb",
            "a b c",
            "\u{a0}x\u{a0}",
            "日本語 テスト",
            "a",
        ];
        for case in cases {
            let expected = case.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(collapse_ws(case), expected);
        }
    }
}
