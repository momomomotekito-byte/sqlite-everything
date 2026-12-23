//! Minimal YAML, JSON and INI conversion helpers.
//!
//! The YAML reader supports a deliberately small subset: nested mappings and
//! sequences indented by an even number of spaces, "- " sequence items,
//! compact nested sequences ("- - a"), plain or quoted scalars (booleans,
//! null, numbers and strings) and full-line "#" comments.
//!
//! Beyond that subset it also understands:
//!
//! - anchors and aliases: `a: &name value` records an anchor while parsing
//!   and `b: *name` copies its value. A recursive alias (one that reaches an
//!   anchor still being defined) resolves to null instead of expanding, and
//!   an alias that would push the document past the depth limit is null too;
//!   alias expansion is budgeted, so an alias bomb returns NULL;
//! - single-line flow collections: `[a, b]` and `{a: 1}`, nested up to the
//!   depth limit. Multi-line flow collections are not supported;
//! - block scalars: `|` keeps the indented lines literally and `>` folds them
//!   into spaces. Chomping indicators such as `|-` and `>+` are accepted;
//! - tags such as `!!str`: the tag is ignored and the remaining text is
//!   parsed normally (`!!str 123` is the number 123, not a string);
//! - document start markers: a leading `---` is tolerated and only the first
//!   document is converted; a later `---` starts a second document that is
//!   ignored. The `...` end marker is not supported.
//!
//! Tab indentation, odd indentation, forward aliases (an alias before its
//! anchor) and anything else outside this subset make the function return
//! NULL instead of a guessed value. Block scalar bodies are read from the
//! same preprocessed lines as the rest of the document, so blank lines and
//! comment-only lines inside them are lost.
//!
//! Scalar typing follows the YAML 1.2 core schema: true/True/TRUE and
//! false/False/FALSE are booleans, null/Null/NULL/~ are null, and decimal
//! numbers are numbers. Integer tokens with a leading zero (e.g. "007") stay
//! strings so identifiers such as zip codes are not silently changed, and
//! yes/no/on/off are strings (YAML 1.2), not booleans (YAML 1.1).
//!
//! The `yaml_scalar_type` function classifies a piece of YAML text as
//! "string", "number", "boolean", "null", "mapping" or "sequence".
//!
//! The YAML writer is the inverse direction: it renders a serde_json value
//! with two-space indentation and quotes strings that would be ambiguous in
//! plain YAML.
//!
//! INI handling understands "[section]" headers and "key=value" pairs. Lines
//! starting with ";" or "#" are comments, an inline ";" comment is recognized
//! when preceded by whitespace, and entries that appear before any header
//! live in a section called "default". Repeated section headers are merged
//! and a repeated key keeps its last value.
//!
//! All SQL functions return NULL for NULL or non-TEXT arguments and for input
//! outside the supported subset; they never panic.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::functions::Context;
use serde_json::{Map, Value};

use crate::util::flags;

/// Maximum nesting depth accepted by the YAML reader. Deeper documents return
/// NULL instead of risking a stack overflow.
const MAX_DEPTH: usize = 128;

/// Upper bound on the total number of JSON nodes produced by alias expansion.
/// Anchors are cheap to define, but an alias bomb (each anchor aliasing the
/// previous one twice) grows exponentially, so expansion is budgeted.
const MAX_ALIAS_NODES: usize = 1_000_000;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("yaml_to_json", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| yaml_to_json(&doc)))
    })?;
    db.create_scalar_function("json_to_yaml", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| json_to_yaml(&doc)))
    })?;
    db.create_scalar_function("yaml_get", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(path)) => yaml_get(&doc, &path),
            _ => None,
        })
    })?;
    db.create_scalar_function("yaml_keys", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| yaml_keys(&doc)))
    })?;
    db.create_scalar_function("yaml_array_len", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(path)) => yaml_array_len(&doc, &path),
            _ => None,
        })
    })?;
    db.create_scalar_function("yaml_scalar_type", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).map(|doc| yaml_scalar_type(&doc).to_string()))
    })?;
    db.create_scalar_function("ini_parse", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| ini_parse(&doc)))
    })?;
    db.create_scalar_function("ini_to_json", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| ini_to_json(&doc)))
    })?;
    db.create_scalar_function("ini_get", 3, flags(), |ctx| {
        Ok(
            match (text_arg(ctx, 0), text_arg(ctx, 1), text_arg(ctx, 2)) {
                (Some(doc), Some(section), Some(key)) => ini_get(&doc, &section, &key),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("ini_keys", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| ini_keys(&doc)))
    })?;
    db.create_scalar_function("json_to_ini", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| json_to_ini(&doc)))
    })?;
    Ok(())
}

/// Reads a TEXT argument, mapping NULL and non-TEXT values to None.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    ctx.get::<Option<String>>(i).ok().flatten()
}

// ---------------------------------------------------------------------------
// YAML -> JSON
// ---------------------------------------------------------------------------

/// One meaningful YAML line: indentation width in spaces plus trimmed text.
struct Line<'a> {
    indent: usize,
    text: &'a str,
}

/// Splits the input into lines, dropping blank lines and full-line comments.
/// Returns None for constructs outside the supported subset. Only spaces
/// count as indentation; tabs are rejected outright.
fn yaml_lines(input: &str) -> Option<Vec<Line<'_>>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    // One allocation for real-world documents: a line needs at least a byte
    // plus its newline, so len/8 lines is a generous reserve. Only documents
    // made almost entirely of very short lines can outgrow it (the Vec then
    // doubles once), which keeps the common path free of any extra scan.
    let mut out: Vec<Line<'_>> = Vec::with_capacity(input.len() / 8 + 2);
    let mut started = false;
    for raw in input.lines() {
        // Indentation is ASCII spaces only, so count bytes instead of
        // decoding chars; a tab as the first non-space character is rejected.
        let bytes = raw.as_bytes();
        let mut indent = 0usize;
        while indent < bytes.len() && bytes[indent] == b' ' {
            indent += 1;
        }
        if bytes.get(indent) == Some(&b'\t') {
            return None; // tabs are not supported for indentation
        }
        // Trailing blanks are dropped by slicing, no copy is made.
        let mut end = bytes.len();
        while end > indent && (bytes[end - 1] == b' ' || bytes[end - 1] == b'\t') {
            end -= 1;
        }
        let content = &raw[indent..end];
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        if indent % 2 != 0 {
            return None; // indentation must be a multiple of two spaces
        }
        if indent == 0 {
            // Only top-level lines can be document markers or directives.
            let marker = match content.find('#') {
                Some(i) => content[..i].trim_end(),
                None => content,
            };
            if marker == "---" {
                if started || !out.is_empty() {
                    // Only the first document is converted; everything from
                    // the next "---" on belongs to later documents.
                    break;
                }
                started = true;
                continue;
            }
            if marker == "..." || marker.starts_with('%') {
                return None; // end markers and directives are unsupported
            }
        }
        // Expand compact nested sequence items: "- - a" is "-" followed by
        // "- a" at indent + 2, which the block parser already understands.
        let mut text = content;
        let mut level = indent;
        while let Some(after) = text.strip_prefix("- ") {
            if !is_seq_item(after) {
                break;
            }
            out.push(Line {
                indent: level,
                text: "-",
            });
            level += 2;
            text = after;
        }
        out.push(Line {
            indent: level,
            text,
        });
    }
    Some(out)
}

fn yaml_to_json(input: &str) -> Option<String> {
    let value = parse_yaml(input)?;
    // Serialize straight into one String. The work stack keeps the writer
    // iterative, so depth is not limited by the call stack, and scalar
    // children are written inline: only open containers live on the stack.
    enum Task<'a> {
        Value(&'a Value),
        Array(std::slice::Iter<'a, Value>, bool),
        Object(serde_json::map::Iter<'a>, bool),
    }
    let mut out = String::with_capacity(input.len() + input.len() / 2 + 16);
    let mut stack: Vec<Task<'_>> = Vec::with_capacity(16);
    // Shared by every place that emits a JSON string (keys and values).
    // Escaping walks bytes and copies each plain run at once; multi-byte
    // UTF-8 never contains a byte below 0x80, so runs stay on char bounds.
    let escape = |out: &mut String, text: &str| {
        out.push('"');
        let mut plain = 0usize;
        for (i, &b) in text.as_bytes().iter().enumerate() {
            let escaped = match b {
                b'"' => "\\\"",
                b'\\' => "\\\\",
                b'\n' => "\\n",
                b'\r' => "\\r",
                b'\t' => "\\t",
                0x08 => "\\b",
                0x0c => "\\f",
                _ if b < 0x20 => "",
                _ => continue,
            };
            out.push_str(&text[plain..i]);
            if escaped.is_empty() {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0xf) as usize] as char);
            } else {
                out.push_str(escaped);
            }
            plain = i + 1;
        }
        out.push_str(&text[plain..]);
        out.push('"');
    };
    stack.push(Task::Value(&value));
    while let Some(task) = stack.pop() {
        match task {
            Task::Value(value) => match value {
                Value::Null => out.push_str("null"),
                Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                Value::Number(n) => {
                    let _ = write!(out, "{}", n);
                }
                Value::String(text) => escape(&mut out, text),
                Value::Array(items) => {
                    out.push('[');
                    stack.push(Task::Array(items.iter(), true));
                }
                Value::Object(map) => {
                    out.push('{');
                    stack.push(Task::Object(map.iter(), true));
                }
            },
            Task::Array(mut items, mut first) => loop {
                let item = match items.next() {
                    Some(item) => item,
                    None => {
                        out.push(']');
                        break;
                    }
                };
                if !first {
                    out.push(',');
                }
                first = false;
                match item {
                    Value::Null => out.push_str("null"),
                    Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                    Value::Number(n) => {
                        let _ = write!(out, "{}", n);
                    }
                    Value::String(text) => escape(&mut out, text),
                    other => {
                        stack.push(Task::Array(items, false));
                        stack.push(Task::Value(other));
                        break;
                    }
                }
            },
            Task::Object(mut entries, mut first) => loop {
                let (key, item) = match entries.next() {
                    Some(entry) => entry,
                    None => {
                        out.push('}');
                        break;
                    }
                };
                if !first {
                    out.push(',');
                }
                first = false;
                escape(&mut out, key);
                out.push(':');
                match item {
                    Value::Null => out.push_str("null"),
                    Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                    Value::Number(n) => {
                        let _ = write!(out, "{}", n);
                    }
                    Value::String(text) => escape(&mut out, text),
                    other => {
                        stack.push(Task::Object(entries, false));
                        stack.push(Task::Value(other));
                        break;
                    }
                }
            },
        }
    }
    Some(out)
}

/// One entry of the anchor table used while parsing a document.
enum AnchorEntry {
    /// The anchor name was seen but its value is still being parsed. An
    /// alias that reaches this entry is recursive.
    Resolving,
    /// A finished value plus measurements taken once, so resolving an alias
    /// stays O(1) instead of walking the value again.
    Value {
        value: Value,
        nodes: usize,
        depth: usize,
    },
}

/// Mutable parser state shared by the block and flow readers: the anchor
/// table and the remaining alias expansion budget.
struct YamlParser {
    anchors: BTreeMap<String, AnchorEntry>,
    alias_budget: usize,
}

impl YamlParser {
    fn new() -> Self {
        Self {
            anchors: BTreeMap::new(),
            alias_budget: MAX_ALIAS_NODES,
        }
    }

    /// Registers an anchor before its value is parsed, so a self-reference is
    /// recognized instead of recursing forever.
    fn begin_anchor(&mut self, name: &str) {
        self.anchors
            .insert(name.to_string(), AnchorEntry::Resolving);
    }

    /// Stores the finished value under `name` and returns it unchanged.
    fn bind_anchor(&mut self, name: &str, value: Value) -> Value {
        let (nodes, depth) = measure(&value);
        self.anchors.insert(
            name.to_string(),
            AnchorEntry::Value {
                value: value.clone(),
                nodes,
                depth,
            },
        );
        value
    }

    /// Resolves `*name`. A recursive alias, or one that would push the
    /// document past the nesting limit, becomes null; one that would exceed
    /// the expansion budget makes the whole document unsupported (None).
    fn resolve_alias(&mut self, name: &str, depth: usize) -> Option<Value> {
        match self.anchors.get(name)? {
            AnchorEntry::Resolving => Some(Value::Null),
            AnchorEntry::Value {
                value,
                nodes,
                depth: inner,
            } => {
                if depth.saturating_add(*inner) > MAX_DEPTH {
                    return Some(Value::Null);
                }
                if *nodes > self.alias_budget {
                    return None;
                }
                self.alias_budget -= *nodes;
                Some(value.clone())
            }
        }
    }
}

/// Counts the JSON nodes of `value` and its maximum container depth. The
/// recursion stops at the parser's own depth limit, so it cannot overflow.
fn measure(value: &Value) -> (usize, usize) {
    fn walk(value: &Value, depth: usize, nodes: &mut usize, max: &mut usize) {
        *nodes = nodes.saturating_add(1);
        if depth > *max {
            *max = depth;
        }
        if depth >= MAX_DEPTH {
            return; // defensive: parsed values never get this deep
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, nodes, max);
                }
            }
            Value::Object(map) => {
                for item in map.values() {
                    walk(item, depth + 1, nodes, max);
                }
            }
            _ => {}
        }
    }
    let mut nodes = 0usize;
    let mut depth = 0usize;
    walk(value, 0, &mut nodes, &mut depth);
    (nodes, depth)
}

/// Binds an anchor peeled from a node header to its finished value.
fn bind_header(anchor: Option<&str>, value: Value, parser: &mut YamlParser) -> Value {
    match anchor {
        Some(name) => parser.bind_anchor(name, value),
        None => value,
    }
}

/// Parses a YAML document into a JSON value.
fn parse_yaml(input: &str) -> Option<Value> {
    let lines = yaml_lines(input)?;
    if lines.is_empty() {
        return Some(Value::Null);
    }
    let base = lines.first()?.indent;
    let mut pos = 0usize;
    let mut parser = YamlParser::new();
    let value = parse_block(&lines, &mut pos, base, 0, &mut parser)?;
    if pos != lines.len() {
        return None; // trailing or inconsistently indented content
    }
    Some(value)
}

/// Parses one block whose first line is indented by exactly `indent`.
fn parse_block(
    lines: &[Line<'_>],
    pos: &mut usize,
    indent: usize,
    depth: usize,
    parser: &mut YamlParser,
) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    let line = lines.get(*pos)?;
    if line.indent != indent {
        return None;
    }
    if is_seq_item(line.text) {
        parse_seq(lines, pos, indent, depth, parser)
    } else if !starts_flow(line.text) && split_key_value(line.text).is_some() {
        parse_map(lines, pos, indent, depth, parser)
    } else {
        let header = split_header(line.text);
        let rest = strip_comment(header.rest).trim();
        if !rest.is_empty() && is_block_scalar(rest) {
            if let Some(name) = header.anchor {
                parser.begin_anchor(name);
            }
            *pos += 1;
            let value = block_scalar(lines, pos, indent, rest)?;
            return Some(bind_header(header.anchor, value, parser));
        }
        let value = parse_scalar(line.text, parser, depth)?;
        *pos += 1;
        Some(value)
    }
}

/// True when the text starts a flow collection. A line such as "{a: 1}"
/// contains a colon, so it must not be mistaken for a block mapping.
fn starts_flow(text: &str) -> bool {
    matches!(text.as_bytes().first(), Some(b'[' | b'{'))
}

/// True when the line starts a sequence item ("-" or "- ...").
fn is_seq_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

/// Splits "key: value" into its key and (trimmed) value. The colon must be
/// outside quotes and followed by a space or end the line, so plain scalars
/// like "http://x" or quoted keys containing ":" are handled correctly.
fn split_key_value(text: &str) -> Option<(&str, &str)> {
    if !text.as_bytes().contains(&b':') {
        return None; // nothing to split; avoids the quote scan below
    }
    // Fast path for unquoted lines: without quotes or escapes no colon can be
    // hidden, so plain substring searches are enough.
    if !text
        .as_bytes()
        .iter()
        .any(|&b| b == b'"' || b == b'\'' || b == b'\\')
    {
        let mut from = 0usize;
        while let Some(offset) = text[from..].find(':') {
            let i = from + offset;
            let key = text[..i].trim();
            if key.is_empty() {
                return None;
            }
            let rest = &text[i + 1..];
            if rest.is_empty() || rest.starts_with(' ') {
                return Some((key, rest.trim()));
            }
            from = i + 1;
        }
        return None;
    }
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if double => escaped = true,
            '"' if !single => double = !double,
            '\'' if !double => single = !single,
            ':' if !single && !double => {
                let key = text[..i].trim();
                if key.is_empty() {
                    return None;
                }
                let rest = &text[i + 1..];
                if !rest.is_empty() && !rest.starts_with(' ') {
                    continue; // part of a plain scalar such as "a:b"
                }
                return Some((key, rest.trim()));
            }
            _ => {}
        }
    }
    None
}

/// Classifies a YAML text as "string", "number", "boolean", "null",
/// "mapping" or "sequence". Block parsing uses it to dispatch a line, and it
/// is also exposed as the SQL function of the same name.
fn yaml_scalar_type(text: &str) -> &'static str {
    if is_seq_item(text) {
        return "sequence";
    }
    if split_key_value(text).is_some() {
        return "mapping";
    }
    match text {
        "true" | "True" | "TRUE" | "false" | "False" | "FALSE" => "boolean",
        "null" | "Null" | "NULL" | "~" => "null",
        _ => match text.as_bytes().first() {
            // Only these bytes can start a number; words stop right here.
            Some(&b)
                if b.is_ascii_digit()
                    || matches!(b, b'+' | b'-' | b'.' | b'i' | b'I' | b'n' | b'N') =>
            {
                if number(text).is_some() {
                    "number"
                } else {
                    "string"
                }
            }
            _ => "string",
        },
    }
}

fn parse_map(
    lines: &[Line<'_>],
    pos: &mut usize,
    indent: usize,
    depth: usize,
    parser: &mut YamlParser,
) -> Option<Value> {
    let mut map = Map::new();
    while let Some(line) = lines.get(*pos) {
        if line.indent != indent || is_seq_item(line.text) {
            break;
        }
        let (key, rest) = split_key_value(line.text)?;
        let key = parse_key(key)?;
        *pos += 1;
        let header = split_header(rest);
        let rest = strip_comment(header.rest).trim();
        if let Some(name) = header.anchor {
            parser.begin_anchor(name);
        }
        let value = if rest.is_empty() {
            match lines.get(*pos) {
                Some(next) if next.indent > indent => {
                    parse_block(lines, pos, next.indent, depth + 1, parser)?
                }
                // A sequence at the same indentation as its key is a value,
                // since a block cannot mix mappings and sequences.
                Some(next) if next.indent == indent && is_seq_item(next.text) => {
                    parse_seq(lines, pos, indent, depth + 1, parser)?
                }
                _ => Value::Null,
            }
        } else if is_block_scalar(rest) {
            block_scalar(lines, pos, indent, rest)?
        } else {
            parse_scalar(rest, parser, depth)?
        };
        let value = bind_header(header.anchor, value, parser);
        map.insert(key, value);
    }
    Some(Value::Object(map))
}

fn parse_seq(
    lines: &[Line<'_>],
    pos: &mut usize,
    indent: usize,
    depth: usize,
    parser: &mut YamlParser,
) -> Option<Value> {
    let mut items = Vec::new();
    while let Some(line) = lines.get(*pos) {
        if line.indent != indent || !is_seq_item(line.text) {
            break;
        }
        let rest = line.text.strip_prefix("- ").unwrap_or("");
        *pos += 1;
        if rest.is_empty() {
            let value = match lines.get(*pos) {
                Some(next) if next.indent > indent => {
                    parse_block(lines, pos, next.indent, depth + 1, parser)?
                }
                _ => Value::Null,
            };
            items.push(value);
            continue;
        }
        let header = split_header(rest);
        let rest = strip_comment(header.rest).trim();
        if let Some(name) = header.anchor {
            parser.begin_anchor(name);
        }
        let trimmed = rest.trim_start();
        if trimmed.starts_with("- ") || trimmed == "-" {
            // Compact nested sequence with irregular spacing: unsupported.
            return None;
        }
        let value = if rest.is_empty() {
            match lines.get(*pos) {
                Some(next) if next.indent > indent => {
                    parse_block(lines, pos, next.indent, depth + 1, parser)?
                }
                _ => Value::Null,
            }
        } else if is_block_scalar(rest) {
            block_scalar(lines, pos, indent, rest)?
        } else if !starts_flow(rest) && split_key_value(rest).is_some() {
            parse_item_map(lines, pos, indent, rest, depth, parser)?
        } else {
            parse_scalar(rest, parser, depth)?
        };
        items.push(bind_header(header.anchor, value, parser));
    }
    Some(Value::Array(items))
}

/// Parses the mapping that starts on a "- key: ..." sequence line. Further
/// keys of the same item follow at `indent + 2`.
fn parse_item_map(
    lines: &[Line<'_>],
    pos: &mut usize,
    indent: usize,
    first: &str,
    depth: usize,
    parser: &mut YamlParser,
) -> Option<Value> {
    let mut map = Map::new();
    let (key, value_text) = split_key_value(first)?;
    let key = parse_key(key)?;
    let header = split_header(value_text);
    let rest = strip_comment(header.rest).trim();
    if let Some(name) = header.anchor {
        parser.begin_anchor(name);
    }
    let value = if rest.is_empty() {
        match lines.get(*pos) {
            Some(next) if next.indent > indent + 2 => {
                parse_block(lines, pos, next.indent, depth + 1, parser)?
            }
            Some(next) if next.indent == indent + 2 && is_seq_item(next.text) => {
                parse_seq(lines, pos, indent + 2, depth + 1, parser)?
            }
            _ => Value::Null,
        }
    } else if is_block_scalar(rest) {
        block_scalar(lines, pos, indent + 2, rest)?
    } else {
        parse_scalar(rest, parser, depth)?
    };
    map.insert(key, bind_header(header.anchor, value, parser));
    while let Some(next) = lines.get(*pos) {
        if next.indent != indent + 2 || is_seq_item(next.text) {
            break;
        }
        let (k, v) = split_key_value(next.text)?;
        let k = parse_key(k)?;
        *pos += 1;
        let header = split_header(v);
        let rest = strip_comment(header.rest).trim();
        if let Some(name) = header.anchor {
            parser.begin_anchor(name);
        }
        let v = if rest.is_empty() {
            match lines.get(*pos) {
                Some(deep) if deep.indent > indent + 2 => {
                    parse_block(lines, pos, deep.indent, depth + 1, parser)?
                }
                Some(deep) if deep.indent == indent + 2 && is_seq_item(deep.text) => {
                    parse_seq(lines, pos, indent + 2, depth + 1, parser)?
                }
                _ => Value::Null,
            }
        } else if is_block_scalar(rest) {
            block_scalar(lines, pos, indent + 2, rest)?
        } else {
            parse_scalar(rest, parser, depth)?
        };
        map.insert(k, bind_header(header.anchor, v, parser));
    }
    Some(Value::Object(map))
}

/// Turns a mapping key into a plain string, unquoting it when needed.
fn parse_key(key: &str) -> Option<String> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    if key.len() >= 2 && key.starts_with('"') && key.ends_with('"') {
        unescape_quoted(&key[1..key.len() - 1])
    } else if key.len() >= 2 && key.starts_with('\'') && key.ends_with('\'') {
        Some(key[1..key.len() - 1].replace("''", "'"))
    } else {
        Some(key.to_string())
    }
}

/// Removes an unquoted trailing "# ..." comment from a value. A "#" only
/// starts a comment at the beginning of the text or after whitespace, and
/// escaped quotes inside double-quoted strings are respected.
fn strip_comment(text: &str) -> &str {
    if !text.contains('#') {
        return text; // without a '#' there can be no comment
    }
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    let mut prev_space = true;
    for (i, c) in text.char_indices() {
        if escaped {
            escaped = false;
            prev_space = false;
            continue;
        }
        match c {
            '\\' if double => escaped = true,
            '"' if !single => double = !double,
            '\'' if !double => single = !single,
            '#' if !single && !double && prev_space => return &text[..i],
            _ => {}
        }
        prev_space = c.is_whitespace();
    }
    text
}

/// The parts of a node header: an optional anchor, an ignored tag and the
/// remaining text. Tags are dropped because this reader has no type
/// repository; the value keeps its normal YAML 1.2 core-schema typing.
struct Header<'a> {
    anchor: Option<&'a str>,
    rest: &'a str,
}

/// Peels leading `&anchor` and `!tag` tokens off a node.
fn split_header(text: &str) -> Header<'_> {
    let mut rest = text.trim();
    let mut anchor = None;
    loop {
        if let Some(after) = rest.strip_prefix('&') {
            let (name, tail) = split_name(after);
            if name.is_empty() {
                break;
            }
            anchor = Some(name);
            rest = tail.trim_start();
        } else if let Some(after) = rest.strip_prefix('!') {
            let (_tag, tail) = split_tag(after);
            rest = tail.trim_start();
        } else {
            break;
        }
    }
    Header { anchor, rest }
}

/// Splits an anchor or alias name from what follows it. Names end at
/// whitespace or at a flow indicator, as in the YAML grammar.
fn split_name(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, ',' | '[' | ']' | '{' | '}'))
        .unwrap_or(text.len());
    (&text[..end], &text[end..])
}

/// Splits a tag token from what follows it.
fn split_tag(text: &str) -> (&str, &str) {
    match text.find(char::is_whitespace) {
        Some(i) => (&text[..i], &text[i..]),
        None => (text, ""),
    }
}

/// True when `text` is a block scalar header: "|" or ">" with optional
/// chomping ("+", "-") and indentation indicators.
fn is_block_scalar(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some('|') | Some('>') => chars.all(|c| matches!(c, '+' | '-' | '1'..='9')),
        _ => false,
    }
}

/// Reads the indented lines that follow a "|" (literal) or ">" (folded)
/// header. `pos` points at the first content line and is advanced past it.
fn block_scalar(lines: &[Line<'_>], pos: &mut usize, indent: usize, header: &str) -> Option<Value> {
    let literal = header.starts_with('|');
    let strip = header.contains('-');
    let mut out = String::new();
    let mut base: Option<usize> = None;
    while let Some(line) = lines.get(*pos) {
        if line.indent <= indent {
            break;
        }
        let base = *base.get_or_insert(line.indent);
        if line.indent < base {
            break;
        }
        if !out.is_empty() {
            // Folded scalars keep a line break only before a more indented
            // line; literal scalars keep every line break.
            if literal || line.indent > base {
                out.push('\n');
            } else {
                out.push(' ');
            }
        }
        for _ in base..line.indent {
            out.push(' ');
        }
        out.push_str(line.text);
        *pos += 1;
    }
    // Default ("clip") and keep ("+") end with one newline; strip ("-") does
    // not. Blank lines were already dropped by the line preprocessor.
    if !strip && !out.is_empty() {
        out.push('\n');
    }
    Some(Value::String(out))
}

fn parse_scalar(text: &str, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    let text = strip_comment(text).trim();
    if text.is_empty() {
        return Some(Value::Null);
    }
    // Only '&' and '!' can start a header that shortens the text, so the
    // common scalar skips the header scan entirely.
    if matches!(text.as_bytes().first(), Some(b'&' | b'!')) {
        let header = split_header(text);
        if header.anchor.is_some() || header.rest.len() != text.len() {
            if let Some(name) = header.anchor {
                parser.begin_anchor(name);
            }
            let value = parse_scalar_core(header.rest, parser, depth)?;
            return Some(bind_header(header.anchor, value, parser));
        }
    }
    parse_scalar_core(text, parser, depth)
}

/// Parses one scalar, alias or flow collection after headers were removed.
fn parse_scalar_core(text: &str, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    let text = text.trim();
    if text.is_empty() {
        return Some(Value::Null);
    }
    if text == "[]" {
        return Some(Value::Array(Vec::new()));
    }
    if text == "{}" {
        return Some(Value::Object(Map::new()));
    }
    if let Some(body) = text.strip_prefix('"') {
        let body = body.strip_suffix('"')?;
        return unescape_quoted(body).map(Value::String);
    }
    if let Some(body) = text.strip_prefix('\'') {
        let body = body.strip_suffix('\'')?;
        return Some(Value::String(body.replace("''", "'")));
    }
    if starts_flow(text) {
        return parse_flow_document(text, parser, depth);
    }
    if let Some(after) = text.strip_prefix('*') {
        let (name, tail) = split_name(after);
        if name.is_empty() || !tail.trim().is_empty() {
            return None;
        }
        return parser.resolve_alias(name, depth);
    }
    // Valid headers were peeled by split_header; anything left here is an
    // incomplete anchor, tag or block scalar.
    if text.starts_with('&')
        || text.starts_with('!')
        || text.starts_with('|')
        || text.starts_with('>')
    {
        return None;
    }
    Some(typed_scalar(text))
}

/// Parses a complete single-line flow collection and requires that it ends
/// the text.
fn parse_flow_document(text: &str, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    let mut pos = 0usize;
    let value = flow_value(text, &mut pos, parser, depth)?;
    skip_flow_ws(text, &mut pos);
    if pos != text.len() {
        return None;
    }
    Some(value)
}

fn skip_flow_ws(text: &str, pos: &mut usize) {
    while let Some(b' ' | b'\t' | b'\r' | b'\n') = text.as_bytes().get(*pos) {
        *pos += 1;
    }
}

/// Parses one flow node: a collection, a quoted or plain scalar, a tagged
/// node, an anchored node or an alias.
fn flow_value(text: &str, pos: &mut usize, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    skip_flow_ws(text, pos);
    match text.as_bytes().get(*pos)? {
        b'[' => {
            *pos += 1;
            flow_seq(text, pos, parser, depth)
        }
        b'{' => {
            *pos += 1;
            flow_map(text, pos, parser, depth)
        }
        b'"' | b'\'' => flow_quoted(text, pos),
        b'&' => {
            let (name, tail) = split_name(&text[*pos + 1..]);
            if name.is_empty() {
                return None;
            }
            *pos = text.len() - tail.len();
            parser.begin_anchor(name);
            let value = flow_value(text, pos, parser, depth)?;
            Some(parser.bind_anchor(name, value))
        }
        b'!' => {
            let (_tag, tail) = split_tag(&text[*pos + 1..]);
            *pos = text.len() - tail.len();
            if text.as_bytes().get(*pos).is_none() {
                return Some(Value::Null);
            }
            flow_value(text, pos, parser, depth)
        }
        b'*' => {
            let (name, tail) = split_name(&text[*pos + 1..]);
            if name.is_empty() {
                return None;
            }
            *pos = text.len() - tail.len();
            parser.resolve_alias(name, depth)
        }
        _ => flow_plain(text, pos),
    }
}

/// Parses a quoted flow scalar and advances past the closing quote.
fn flow_quoted(text: &str, pos: &mut usize) -> Option<Value> {
    let quote = *text.as_bytes().get(*pos)?;
    let start = *pos + 1;
    let mut i = start;
    let mut escaped = false;
    while i < text.len() {
        let b = text.as_bytes()[i];
        if quote == b'\'' && b == b'\'' && text.as_bytes().get(i + 1) == Some(&b'\'') {
            i += 2; // '' is an escaped quote in a single-quoted scalar
            continue;
        }
        if quote == b'"' {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                let body = &text[start..i];
                *pos = i + 1;
                return unescape_quoted(body).map(Value::String);
            }
        } else if b == quote {
            let body = &text[start..i];
            *pos = i + 1;
            return Some(Value::String(body.replace("''", "'")));
        }
        i += 1;
    }
    None
}

/// Parses an unquoted flow scalar, stopping at a flow separator.
fn flow_plain(text: &str, pos: &mut usize) -> Option<Value> {
    let start = *pos;
    while let Some(&b) = text.as_bytes().get(*pos) {
        if matches!(b, b',' | b']' | b'}') {
            break;
        }
        *pos += 1;
    }
    let token = text[start..*pos].trim();
    if token.is_empty() {
        return None;
    }
    Some(typed_scalar(token))
}

fn flow_seq(text: &str, pos: &mut usize, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    let mut items = Vec::new();
    loop {
        skip_flow_ws(text, pos);
        match text.as_bytes().get(*pos)? {
            b']' => {
                *pos += 1;
                return Some(Value::Array(items));
            }
            _ => {
                items.push(flow_value(text, pos, parser, depth + 1)?);
                skip_flow_ws(text, pos);
                match text.as_bytes().get(*pos)? {
                    b',' => *pos += 1,
                    b']' => {
                        *pos += 1;
                        return Some(Value::Array(items));
                    }
                    _ => return None,
                }
            }
        }
    }
}

fn flow_map(text: &str, pos: &mut usize, parser: &mut YamlParser, depth: usize) -> Option<Value> {
    let mut map = Map::new();
    loop {
        skip_flow_ws(text, pos);
        match text.as_bytes().get(*pos)? {
            b'}' => {
                *pos += 1;
                return Some(Value::Object(map));
            }
            _ => {
                let key = flow_key(text, pos)?;
                skip_flow_ws(text, pos);
                if text.as_bytes().get(*pos) != Some(&b':') {
                    return None;
                }
                *pos += 1;
                skip_flow_ws(text, pos);
                let value = match text.as_bytes().get(*pos)? {
                    b',' | b'}' => Value::Null,
                    _ => flow_value(text, pos, parser, depth + 1)?,
                };
                map.insert(key, value);
                skip_flow_ws(text, pos);
                match text.as_bytes().get(*pos)? {
                    b',' => *pos += 1,
                    b'}' => {
                        *pos += 1;
                        return Some(Value::Object(map));
                    }
                    _ => return None,
                }
            }
        }
    }
}

/// Parses a flow mapping key as a plain string.
fn flow_key(text: &str, pos: &mut usize) -> Option<String> {
    skip_flow_ws(text, pos);
    match text.as_bytes().get(*pos)? {
        b'"' | b'\'' => match flow_quoted(text, pos)? {
            Value::String(key) => Some(key),
            _ => None,
        },
        b'[' | b'{' => None, // complex keys cannot become JSON object keys
        _ => {
            let start = *pos;
            while let Some(&b) = text.as_bytes().get(*pos) {
                if matches!(b, b':' | b',' | b']' | b'}') {
                    break;
                }
                *pos += 1;
            }
            let key = text[start..*pos].trim();
            if key.is_empty() {
                return None;
            }
            parse_key(key)
        }
    }
}

/// Types a plain scalar with the supported YAML 1.2 core schema subset.
/// Also reused by `ini_to_json`.
fn typed_scalar(text: &str) -> Value {
    // First-byte dispatch: ordinary strings never reach the number parser.
    match text.as_bytes().first().copied() {
        Some(b't' | b'T') if matches!(text, "true" | "True" | "TRUE") => Value::Bool(true),
        Some(b'f' | b'F') if matches!(text, "false" | "False" | "FALSE") => Value::Bool(false),
        Some(b'n' | b'N') if matches!(text, "null" | "Null" | "NULL") => Value::Null,
        Some(b'~') if text == "~" => Value::Null,
        _ => number(text).unwrap_or_else(|| Value::String(text.to_string())),
    }
}

/// Parses a decimal integer or float. Integer tokens with a leading zero are
/// deliberately left as strings (see the module docs).
fn number(text: &str) -> Option<Value> {
    // No numeric grammar starts with any other byte, so most words are
    // rejected before a single parser runs.
    let first = *text.as_bytes().first()?;
    if !first.is_ascii_digit() && !matches!(first, b'+' | b'-' | b'.' | b'i' | b'I' | b'n' | b'N') {
        return None;
    }
    let digits = if first == b'+' || first == b'-' {
        &text[1..]
    } else {
        text
    };
    if let Some(rest) = digits.strip_prefix('0') {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    // Only an optional sign followed by digits can be an integer token.
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(i) = text.parse::<i64>() {
            return Some(Value::from(i));
        }
        if let Ok(u) = text.parse::<u64>() {
            return Some(Value::from(u));
        }
    }
    if let Ok(f) = text.parse::<f64>() {
        if f.is_finite() {
            return serde_json::Number::from_f64(f).map(Value::Number);
        }
    }
    None
}

/// Resolves the escape sequences of a double-quoted YAML string.
fn unescape_quoted(body: &str) -> Option<String> {
    if !body.contains('\\') {
        return Some(body.to_string()); // nothing to unescape
    }
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '0' => out.push('\0'),
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'v' => out.push('\u{b}'),
            'f' => out.push('\u{c}'),
            'r' => out.push('\r'),
            'e' => out.push('\u{1b}'),
            ' ' => out.push(' '),
            '"' => out.push('"'),
            '/' => out.push('/'),
            '\\' => out.push('\\'),
            'N' => out.push('\u{85}'),
            '_' => out.push('\u{a0}'),
            'L' => out.push('\u{2028}'),
            'P' => out.push('\u{2029}'),
            'x' => out.push(hex_char(&mut chars, 2)?),
            'u' => {
                let code = hex_code(&mut chars, 4)?;
                if (0xD800..=0xDBFF).contains(&code) {
                    // High surrogate: combine with the following \uXXXX.
                    if chars.next()? != '\\' || chars.next()? != 'u' {
                        return None;
                    }
                    let low = hex_code(&mut chars, 4)?;
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return None;
                    }
                    let full = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    out.push(char::from_u32(full)?);
                } else {
                    out.push(char::from_u32(code)?);
                }
            }
            'U' => out.push(char::from_u32(hex_code(&mut chars, 8)?)?),
            _ => return None,
        }
    }
    Some(out)
}

/// Reads `n` hexadecimal digits and returns their value.
fn hex_code(chars: &mut std::str::Chars<'_>, n: usize) -> Option<u32> {
    let mut code = 0u32;
    for _ in 0..n {
        code = code * 16 + chars.next()?.to_digit(16)?;
    }
    Some(code)
}

/// Reads `n` hexadecimal digits and converts them to a char.
fn hex_char(chars: &mut std::str::Chars<'_>, n: usize) -> Option<char> {
    char::from_u32(hex_code(chars, n)?)
}

// ---------------------------------------------------------------------------
// JSON -> YAML
// ---------------------------------------------------------------------------

fn json_to_yaml(input: &str) -> Option<String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let value: Value = serde_json::from_str(input).ok()?;
    let rendered = render_yaml(&value, 0);
    Some(rendered.trim_end_matches('\n').to_string())
}

/// Renders one JSON value as YAML. Every emitted line, including the first,
/// is prefixed with `indent` spaces and terminated by a newline.
fn render_yaml(value: &Value, indent: usize) -> String {
    let pad = " ".repeat(indent);
    match value {
        Value::Null => format!("{}null\n", pad),
        Value::Bool(b) => format!("{}{}\n", pad, b),
        Value::Number(n) => format!("{}{}\n", pad, n),
        Value::String(s) => format!("{}{}\n", pad, yaml_string(s)),
        Value::Array(items) => {
            if items.is_empty() {
                return format!("{}[]\n", pad);
            }
            let mut out = String::new();
            let nested_pad = " ".repeat(indent + 2);
            for item in items {
                // A nested sequence cannot be written as "- - x" because the
                // reader treats compact nested sequences conservatively.
                if matches!(item, Value::Array(a) if !a.is_empty()) {
                    out.push_str(&pad);
                    out.push_str("-\n");
                    out.push_str(&render_yaml(item, indent + 2));
                    continue;
                }
                let child = render_yaml(item, indent + 2);
                let mut lines = child.lines();
                let first = lines.next().unwrap_or("");
                let first = first.strip_prefix(nested_pad.as_str()).unwrap_or(first);
                out.push_str(&pad);
                out.push_str("- ");
                out.push_str(first);
                out.push('\n');
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            out
        }
        Value::Object(map) => {
            if map.is_empty() {
                return format!("{}{{}}\n", pad);
            }
            let mut out = String::new();
            for (key, item) in map {
                let key = yaml_string(key);
                match item {
                    Value::Object(m) if !m.is_empty() => {
                        out.push_str(&pad);
                        out.push_str(&key);
                        out.push_str(":\n");
                        out.push_str(&render_yaml(item, indent + 2));
                    }
                    Value::Array(a) if !a.is_empty() => {
                        out.push_str(&pad);
                        out.push_str(&key);
                        out.push_str(":\n");
                        out.push_str(&render_yaml(item, indent + 2));
                    }
                    _ => {
                        let child = render_yaml(item, 0);
                        out.push_str(&pad);
                        out.push_str(&key);
                        out.push_str(": ");
                        out.push_str(child.trim_end_matches('\n'));
                        out.push('\n');
                    }
                }
            }
            out
        }
    }
}

/// Emits a string as a plain YAML scalar when that is unambiguous, and as a
/// double-quoted scalar otherwise.
fn yaml_string(text: &str) -> String {
    let reserved = matches!(
        text,
        "true"
            | "True"
            | "TRUE"
            | "false"
            | "False"
            | "FALSE"
            | "null"
            | "Null"
            | "NULL"
            | "~"
            | "yes"
            | "Yes"
            | "YES"
            | "no"
            | "No"
            | "NO"
            | "on"
            | "On"
            | "ON"
            | "off"
            | "Off"
            | "OFF"
            | "---"
            | "..."
    );
    let has_special = text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                ':' | '#'
                    | '"'
                    | '\''
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | ','
                    | '&'
                    | '*'
                    | '!'
                    | '|'
                    | '>'
                    | '@'
                    | '`'
                    | '%'
                    | '\\'
                    | '\u{85}'
                    | '\u{2028}'
                    | '\u{2029}'
            )
    });
    // "- x", "? x" and ":" start block indicators unless quoted.
    let indicator_start = match text.as_bytes().first() {
        Some(&b) if b == b'-' || b == b'?' || b == b':' => {
            text.len() == 1 || text.as_bytes().get(1) == Some(&b' ')
        }
        _ => false,
    };
    let plain = !text.is_empty()
        && text == text.trim()
        && !has_special
        && !reserved
        && !indicator_start
        && !looks_numeric(text);
    if plain {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\L"),
            '\u{2029}' => out.push_str("\\P"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// True for strings a YAML reader could mistake for a number.
fn looks_numeric(text: &str) -> bool {
    // Reject by first byte before running the float parser: no other byte can
    // start a decimal number or an inf/nan spelling.
    match text.as_bytes().first() {
        Some(b'0'..=b'9' | b'+' | b'-' | b'.' | b'i' | b'I' | b'n' | b'N') => {}
        _ => return false,
    }
    if text.parse::<f64>().is_ok() {
        return true;
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    match unsigned.as_bytes().first().copied() {
        Some(b'.') => {
            unsigned.eq_ignore_ascii_case(".inf") || unsigned.eq_ignore_ascii_case(".nan")
        }
        Some(b'0') => {
            if let Some(rest) = unsigned
                .strip_prefix("0x")
                .or_else(|| unsigned.strip_prefix("0X"))
            {
                return !rest.is_empty()
                    && rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'_');
            }
            if let Some(rest) = unsigned
                .strip_prefix("0o")
                .or_else(|| unsigned.strip_prefix("0O"))
            {
                return !rest.is_empty() && rest.bytes().all(|b| matches!(b, b'0'..=b'7' | b'_'));
            }
            false
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// INI
// ---------------------------------------------------------------------------

/// Parses an INI document into sections of key/value string pairs. Repeated
/// section headers are merged, a repeated key keeps its last value, and keys
/// before the first header go to "default".
fn parse_ini(ini: &str) -> Option<BTreeMap<String, BTreeMap<String, String>>> {
    let ini = ini.strip_prefix('\u{feff}').unwrap_or(ini);
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = String::from("default");
    for raw in ini.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let end = line.find(']')?;
            let name = line[1..end].trim();
            if name.is_empty() {
                return None;
            }
            let rest = line[end + 1..].trim();
            if !rest.is_empty() && !rest.starts_with(';') && !rest.starts_with('#') {
                return None;
            }
            current = name.to_string();
            continue;
        }
        let line = strip_ini_comment(line).trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let value = value.trim();
        // Insert straight into the section map; the section name is only
        // cloned when a section is first seen, not on every line.
        if let Some(entries) = sections.get_mut(&current) {
            entries.insert(key.to_string(), value.to_string());
        } else {
            let mut entries = BTreeMap::new();
            entries.insert(key.to_string(), value.to_string());
            sections.insert(current.clone(), entries);
        }
    }
    Some(sections)
}

/// Removes an inline ";" comment (one preceded by whitespace) that is not
/// inside a double-quoted string. Single quotes are not treated as quoting:
/// values such as "it's" are far more common than quoted ";" values.
fn strip_ini_comment(line: &str) -> &str {
    if !line.contains(';') {
        return line; // without a ';' there can be no comment
    }
    let mut double = false;
    let mut prev_space = true;
    for (i, c) in line.char_indices() {
        match c {
            '"' => double = !double,
            ';' if !double && prev_space => return &line[..i],
            _ => {}
        }
        prev_space = c.is_whitespace();
    }
    line
}

fn ini_parse(ini: &str) -> Option<String> {
    let sections = parse_ini(ini)?;
    let mut root = Map::new();
    for (name, entries) in sections {
        let mut map = Map::new();
        for (key, value) in entries {
            map.insert(key, Value::String(value));
        }
        root.insert(name, Value::Object(map));
    }
    serde_json::to_string(&Value::Object(root)).ok()
}

/// Like `ini_parse`, but values are typed with the same scalar rules as YAML:
/// "true" becomes a boolean, "42" a number, "~" null, and so on. `ini_parse`
/// always keeps values as strings.
fn ini_to_json(ini: &str) -> Option<String> {
    let sections = parse_ini(ini)?;
    let mut root = Map::new();
    for (name, entries) in sections {
        let mut map = Map::new();
        for (key, value) in entries {
            map.insert(key, typed_scalar(value.trim()));
        }
        root.insert(name, Value::Object(map));
    }
    serde_json::to_string(&Value::Object(root)).ok()
}

/// Renders an INI document as JSON text: object-valued top-level members
/// become sections and every other member is written before the sections
/// without a header (the "default" section).
fn json_to_ini(input: &str) -> Option<String> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let value: Value = serde_json::from_str(input).ok()?;
    let map = match value {
        Value::Object(map) => map,
        _ => return None,
    };
    let mut defaults = String::new();
    let mut sections = String::new();
    for (key, item) in &map {
        match item {
            Value::Object(entries) => {
                if !ini_section_name(key) {
                    return None;
                }
                sections.push('[');
                sections.push_str(key);
                sections.push_str("]\n");
                for (entry, value) in entries {
                    if !ini_key(entry) {
                        return None;
                    }
                    sections.push_str(entry);
                    sections.push('=');
                    sections.push_str(&ini_value(value));
                    sections.push('\n');
                }
            }
            _ => {
                if !ini_key(key) {
                    return None;
                }
                defaults.push_str(key);
                defaults.push('=');
                defaults.push_str(&ini_value(item));
                defaults.push('\n');
            }
        }
    }
    let mut out = String::with_capacity(defaults.len() + sections.len());
    out.push_str(&defaults);
    out.push_str(&sections);
    Some(out.trim_end_matches('\n').to_string())
}

/// True when `name` can be written as an INI section name and read back.
fn ini_section_name(name: &str) -> bool {
    name == name.trim()
        && !name.is_empty()
        && !name.contains(|c| matches!(c, '[' | ']' | '\n' | '\r'))
}

/// True when `key` can be written as an INI key and read back.
fn ini_key(key: &str) -> bool {
    key == key.trim()
        && !key.is_empty()
        && !key.starts_with(|c| matches!(c, '[' | ';' | '#'))
        && !key.contains(|c| matches!(c, '=' | '\n' | '\r'))
}

/// Renders a JSON value as an INI value. Strings are written verbatim except
/// for line breaks, which are escaped as "\n"/"\r"; other values use their
/// compact JSON form.
fn ini_value(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.as_str(),
        // Compact JSON never contains raw line breaks (strings escape them),
        // so non-string values need no replacement.
        other => return other.to_string(),
    };
    if !text.as_bytes().iter().any(|&b| b == b'\r' || b == b'\n') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

fn ini_get(ini: &str, section: &str, key: &str) -> Option<String> {
    let sections = parse_ini(ini)?;
    sections.get(section)?.get(key).cloned()
}

fn ini_keys(ini: &str) -> Option<String> {
    let sections = parse_ini(ini)?;
    let mut out = String::new();
    for (name, entries) in &sections {
        for key in entries.keys() {
            if !out.is_empty() {
                out.push('|');
            }
            out.push_str(name);
            out.push('.');
            out.push_str(key);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Path helpers shared by the yaml_get / yaml_array_len extensions
// ---------------------------------------------------------------------------

/// Looks up a dot path ("a.b.0") or a JSON Pointer ("/a/b/0").
fn lookup<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for token in path_tokens(path) {
        cur = match cur {
            Value::Object(map) => map.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn path_tokens(path: &str) -> Vec<String> {
    if path.is_empty() {
        Vec::new()
    } else if path.starts_with('/') {
        path.split('/')
            .skip(1)
            .map(|token| {
                if token.contains('~') {
                    token.replace("~1", "/").replace("~0", "~")
                } else {
                    token.to_string()
                }
            })
            .collect()
    } else {
        path.split('.').map(str::to_string).collect()
    }
}

/// Value at `path` in a YAML document; strings lose their quotes and every
/// other value keeps its compact JSON form.
fn yaml_get(doc: &str, path: &str) -> Option<String> {
    let value = parse_yaml(doc)?;
    let found = lookup(&value, path)?;
    Some(match found {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// Top-level keys (or array indices) of a YAML document joined with "|".
fn yaml_keys(doc: &str) -> Option<String> {
    let mut out = String::new();
    match parse_yaml(doc)? {
        Value::Object(map) => {
            for (i, key) in map.keys().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                out.push_str(key);
            }
            Some(out)
        }
        Value::Array(items) => {
            for i in 0..items.len() {
                if i > 0 {
                    out.push('|');
                }
                let _ = write!(out, "{}", i);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Number of elements in the array found at `path` ("", a dot path or a JSON
/// Pointer); NULL when the path is missing or does not point at an array.
fn yaml_array_len(doc: &str, path: &str) -> Option<i64> {
    let value = parse_yaml(doc)?;
    match lookup(&value, path)? {
        Value::Array(items) => Some(items.len() as i64),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single-value SELECT, keeping NULL as None.
    fn value(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Evaluates a single-value SELECT returning INTEGER or NULL.
    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn yaml_to_json_reads_nested_documents() -> rusqlite::Result<()> {
        let db = setup()?;
        let json = value(
            &db,
            "SELECT yaml_to_json('name: app
port: 8080
debug: true
ratio: 0.5
tags:
  - alpha
  - beta
people:
  - name: alice
    age: 30
  - name: bob
nested:
  host: localhost
  options:
    retries: 3
    note: \"hello world\"
missing: null
empty:')",
        )?;
        assert_eq!(
            json.as_deref(),
            Some(
                r#"{"debug":true,"empty":null,"missing":null,"name":"app","nested":{"host":"localhost","options":{"note":"hello world","retries":3}},"people":[{"age":30,"name":"alice"},{"name":"bob"}],"port":8080,"ratio":0.5,"tags":["alpha","beta"]}"#
            )
        );
        Ok(())
    }

    #[test]
    fn yaml_to_json_rejects_unsupported_input() -> rusqlite::Result<()> {
        let db = setup()?;
        // An unclosed flow collection is outside the supported subset.
        assert_eq!(value(&db, "SELECT yaml_to_json('a: [1, 2')")?, None);
        // Tab indentation is rejected.
        assert_eq!(value(&db, "SELECT yaml_to_json('a:\n\tb: 1')")?, None);
        // A bare scalar document is still valid.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('hello')")?,
            Some("\"hello\"".to_string())
        );
        Ok(())
    }

    #[test]
    fn json_to_yaml_writes_two_space_indentation() -> rusqlite::Result<()> {
        let db = setup()?;
        let yaml = value(
            &db,
            r#"SELECT json_to_yaml('{"name":"app","port":8080,"tags":["a","b"],"nested":{"x":true}}')"#,
        )?;
        assert_eq!(
            yaml.as_deref(),
            Some("name: app\nnested:\n  x: true\nport: 8080\ntags:\n  - a\n  - b")
        );
        Ok(())
    }

    #[test]
    fn yaml_and_json_round_trip() -> rusqlite::Result<()> {
        let db = setup()?;
        let original = r#"{"a":[1,2],"b":{"c":"d"}}"#;
        let sql = format!(
            "SELECT yaml_to_json(json_to_yaml('{}'))",
            original.replace('\'', "''")
        );
        assert_eq!(value(&db, &sql)?, Some(original.to_string()));
        Ok(())
    }

    #[test]
    fn ini_functions_parse_sections() -> rusqlite::Result<()> {
        let db = setup()?;
        let doc = "[db]\nhost = localhost\nport = 5432\n[app]\nname = demo";
        let sql_doc = doc.replace('\'', "''");
        assert_eq!(
            value(&db, &format!("SELECT ini_parse('{}')", sql_doc))?,
            Some(r#"{"app":{"name":"demo"},"db":{"host":"localhost","port":"5432"}}"#.to_string())
        );
        assert_eq!(
            value(&db, &format!("SELECT ini_get('{}', 'db', 'host')", sql_doc))?,
            Some("localhost".to_string())
        );
        assert_eq!(
            value(
                &db,
                &format!("SELECT ini_get('{}', 'nope', 'host')", sql_doc)
            )?,
            None
        );
        assert_eq!(
            value(&db, &format!("SELECT ini_keys('{}')", sql_doc))?,
            Some("app.name|db.host|db.port".to_string())
        );
        Ok(())
    }

    #[test]
    fn yaml_scalars_follow_the_core_schema() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(
                &db,
                "SELECT yaml_to_json('a: True\nb: FALSE\nc: Null\nd: 007\ne: ~\nf: 1.5')"
            )?
            .as_deref(),
            Some(r#"{"a":true,"b":false,"c":null,"d":"007","e":null,"f":1.5}"#)
        );
        // yes/no are strings in YAML 1.2.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: yes')")?.as_deref(),
            Some(r#"{"a":"yes"}"#)
        );
        Ok(())
    }

    #[test]
    fn yaml_quoted_values_keep_escaped_quotes_and_hashes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(&db, r#"SELECT yaml_to_json('a: "x \" # y" # comment')"#)?.as_deref(),
            Some(r#"{"a":"x \" # y"}"#)
        );
        // Escaped unicode, including a surrogate pair.
        assert_eq!(
            value(&db, r#"SELECT yaml_to_json('a: "\u00e9 \ud83d\ude00"')"#)?.as_deref(),
            Some("{\"a\":\"é 😀\"}")
        );
        Ok(())
    }

    #[test]
    fn yaml_rejects_documents_deeper_than_the_limit() -> rusqlite::Result<()> {
        let db = setup()?;
        let mut doc = String::new();
        for level in 0..500 {
            doc.push_str(&" ".repeat(level * 2));
            doc.push_str("a:\n");
        }
        doc.push_str(&" ".repeat(1000));
        doc.push('1');
        assert_eq!(
            value(&db, &format!("SELECT yaml_to_json('{}')", doc))?,
            None
        );
        Ok(())
    }

    #[test]
    fn yaml_get_keys_and_array_len_navigate_documents() -> rusqlite::Result<()> {
        let db = setup()?;
        let doc = "a:\n  b:\n    - 10\n    - 20\n  c: x";
        let sql_doc = doc.replace('\'', "''");
        assert_eq!(
            value(&db, &format!("SELECT yaml_get('{}', 'a.b.1')", sql_doc))?.as_deref(),
            Some("20")
        );
        assert_eq!(
            value(&db, &format!("SELECT yaml_get('{}', '/a/b/0')", sql_doc))?.as_deref(),
            Some("10")
        );
        assert_eq!(
            value(&db, &format!("SELECT yaml_get('{}', 'a.c')", sql_doc))?.as_deref(),
            Some("x")
        );
        assert_eq!(
            value(&db, &format!("SELECT yaml_get('{}', 'a.zz')", sql_doc))?,
            None
        );
        assert_eq!(
            value(&db, &format!("SELECT yaml_keys('{}')", sql_doc))?.as_deref(),
            Some("a")
        );
        assert_eq!(
            int(&db, &format!("SELECT yaml_array_len('{}', 'a.b')", sql_doc))?,
            Some(2)
        );
        assert_eq!(
            int(&db, &format!("SELECT yaml_array_len('{}', 'a')", sql_doc))?,
            None
        );
        Ok(())
    }

    #[test]
    fn json_to_ini_and_ini_to_json_convert_both_ways() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(
                &db,
                r#"SELECT json_to_ini('{"name":"app","db":{"host":"localhost","port":5432}}')"#
            )?
            .as_deref(),
            Some("name=app\n[db]\nhost=localhost\nport=5432")
        );
        assert_eq!(
            value(
                &db,
                "SELECT ini_to_json('[app]\nenabled = true\nratio = 0.5\n[db]\nport = 5432')"
            )?
            .as_deref(),
            Some(r#"{"app":{"enabled":true,"ratio":0.5},"db":{"port":5432}}"#)
        );
        // ini_parse keeps every value as text.
        assert_eq!(
            value(&db, "SELECT ini_parse('[db]\nport = 5432')")?.as_deref(),
            Some(r#"{"db":{"port":"5432"}}"#)
        );
        Ok(())
    }

    #[test]
    fn ini_handles_inline_comments_and_duplicate_keys() -> rusqlite::Result<()> {
        let db = setup()?;
        let doc = "; top\n[db] ; section\nhost = localhost ; inline\nhost = db2\nflag = a;b";
        let sql_doc = doc.replace('\'', "''");
        assert_eq!(
            value(&db, &format!("SELECT ini_get('{}', 'db', 'host')", sql_doc))?.as_deref(),
            Some("db2")
        );
        assert_eq!(
            value(&db, &format!("SELECT ini_get('{}', 'db', 'flag')", sql_doc))?.as_deref(),
            Some("a;b")
        );
        assert_eq!(
            value(&db, &format!("SELECT ini_parse('{}')", sql_doc))?.as_deref(),
            Some(r#"{"db":{"flag":"a;b","host":"db2"}}"#)
        );
        Ok(())
    }

    #[test]
    fn json_to_yaml_round_trips_nested_arrays() -> rusqlite::Result<()> {
        let db = setup()?;
        for original in [
            r#"[[1,2],[3]]"#,
            r#"[{"a":1},{"b":[2]}]"#,
            r#"{"e":[],"o":{}}"#,
        ] {
            let sql = format!(
                "SELECT yaml_to_json(json_to_yaml('{}'))",
                original.replace('\'', "''")
            );
            assert_eq!(value(&db, &sql)?.as_deref(), Some(original));
        }
        Ok(())
    }

    #[test]
    fn yaml_accepts_a_start_marker_and_compact_sequences() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(&db, "SELECT yaml_to_json('---\na: 1')")?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        assert_eq!(
            value(&db, "SELECT yaml_to_json('- - 1\n  - 2\n- 3')")?.as_deref(),
            Some("[[1,2],3]")
        );
        // A second document marker starts a second document, which is ignored.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: 1\n---\nb: 2')")?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        Ok(())
    }

    #[test]
    fn yaml_resolves_anchors_and_aliases() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(
                &db,
                "SELECT yaml_to_json('base: &b {x: 1, y: [2, 3]}\ncopy: *b')"
            )?
            .as_deref(),
            Some(r#"{"base":{"x":1,"y":[2,3]},"copy":{"x":1,"y":[2,3]}}"#)
        );
        // An anchor can be redefined; aliases see the latest definition.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: &x 1\nb: *x\nc: &x 2\nd: *x')")?.as_deref(),
            Some(r#"{"a":1,"b":1,"c":2,"d":2}"#)
        );
        // A recursive alias becomes null instead of recursing forever.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: &x [*x]')")?.as_deref(),
            Some(r#"{"a":[null]}"#)
        );
        // An alias before its anchor is unsupported.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: *later\nb: &later 1')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn yaml_reads_flow_collections_and_tags() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(
                &db,
                "SELECT yaml_to_json('a: [1, {b: 2}, [3]]\nc: {d: true, e: null}')"
            )?
            .as_deref(),
            Some(r#"{"a":[1,{"b":2},[3]],"c":{"d":true,"e":null}}"#)
        );
        assert_eq!(
            value(&db, r#"SELECT yaml_to_json('a: ["x, y", ''b]c'']')"#)?.as_deref(),
            Some(r#"{"a":["x, y","b]c"]}"#)
        );
        // Tags are ignored: the value keeps its normal typing.
        assert_eq!(
            value(&db, "SELECT yaml_to_json('a: !!str 123')")?.as_deref(),
            Some(r#"{"a":123}"#)
        );
        Ok(())
    }

    #[test]
    fn yaml_reads_block_scalars() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(
                &db,
                "SELECT yaml_to_json('literal: |\n  one\n  two\nfolded: >\n  a\n  b\nstrip: |-\n  x')"
            )?
            .as_deref(),
            Some(r#"{"folded":"a b\n","literal":"one\ntwo\n","strip":"x"}"#)
        );
        Ok(())
    }

    #[test]
    fn yaml_converts_only_the_first_document() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            value(&db, "SELECT yaml_to_json('---\na: 1\n---\nb: 2')")?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        Ok(())
    }

    #[test]
    fn null_and_non_text_arguments_yield_null() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(value(&db, "SELECT yaml_to_json(NULL)")?, None);
        assert_eq!(value(&db, "SELECT yaml_to_json(42)")?, None);
        assert_eq!(value(&db, "SELECT ini_get('a=1', NULL, 'a')")?, None);
        assert_eq!(value(&db, "SELECT json_to_ini(NULL)")?, None);
        Ok(())
    }
}
