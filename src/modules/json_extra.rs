//! Extra JSON helpers: key/value listing, array length, element access,
//! pointer-based set and remove, shallow and deep object merge, dotted
//! flattening, leaf path walking, recursive key sorting, numeric summation
//! and a simplified RFC 6902 patch.
//!
//! Paths accept both JSON Pointer syntax (`/a/b/0`) and dot notation
//! (`a.b.0`). Dot notation is split on dots only; pointer syntax additionally
//! unescapes `~1` to `/` and `~0` to `~`, so keys that contain dots or slashes
//! are addressable with a pointer. Malformed JSON, unusable paths and non-text
//! arguments yield NULL instead of an error, so the functions stay safe inside
//! larger SQL expressions.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::util::{flags, s};
use rusqlite::{functions::Context, types::Value as SqlValue, Connection, Result};
use serde_json::{map::Entry, Map, Value};

/// Registers the json_extra scalar functions on the connection.
pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("json_keys", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| keys(&doc)))
    })?;
    db.create_scalar_function("json_values", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| values(&doc)))
    })?;
    db.create_scalar_function("json_array_len", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| array_len(&doc)))
    })?;
    db.create_scalar_function("json_array_at", 2, flags(), |ctx| {
        let doc = text_arg(ctx, 0);
        let index = ctx.get::<Option<i64>>(1).ok().flatten();
        Ok(match (doc, index) {
            (Some(doc), Some(index)) => array_at(&doc, index),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_set_path", 3, flags(), |ctx| {
        Ok(
            match (text_arg(ctx, 0), text_arg(ctx, 1), text_arg(ctx, 2)) {
                (Some(doc), Some(ptr), Some(value)) => set(&doc, &ptr, &value),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("json_remove_path", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(ptr)) => remove(&doc, &ptr),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_merge", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(a), Some(b)) => merge(&a, &b),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_flatten", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| flatten(&doc)))
    })?;
    db.create_scalar_function("json_deep_merge", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(a), Some(b)) => merge_deep(&a, &b),
            _ => None,
        })
    })?;
    db.create_scalar_function("json_sort_keys", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| sort_keys(&doc)))
    })?;
    db.create_scalar_function("json_sum_values", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| sum_values(&doc)))
    })?;
    db.create_scalar_function("json_walk_paths", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|doc| walk_paths(&doc)))
    })?;
    db.create_scalar_function("json_patch_apply", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(doc), Some(patch)) => patch_apply(&doc, &patch),
            _ => None,
        })
    })?;
    Ok(())
}

/// Reads a TEXT argument, turning NULL or non-text values into `None`.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// Appends `n` in decimal without going through the formatting machinery.
fn push_usize(out: &mut String, mut n: usize) {
    let mut buf = [0u8; 20];
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    for &digit in &buf[pos..] {
        out.push(digit as char);
    }
}

/// Object keys (or array indices) joined with `|`.
fn keys(doc: &str) -> Option<String> {
    let value: Value = serde_json::from_str(doc).ok()?;
    match value {
        Value::Object(map) => {
            let capacity: usize = map.keys().map(|key| key.len() + 1).sum();
            let mut out = String::with_capacity(capacity);
            for (i, (key, _)) in map.into_iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                out.push_str(&key);
            }
            Some(out)
        }
        Value::Array(arr) => {
            let digits = arr
                .len()
                .checked_sub(1)
                .and_then(usize::checked_ilog10)
                .map_or(1, |d| d as usize + 1);
            let mut out = String::with_capacity(arr.len().saturating_mul(digits + 1));
            for i in 0..arr.len() {
                if i > 0 {
                    out.push('|');
                }
                push_usize(&mut out, i);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Top-level values stringified and joined with `|`.
fn values(doc: &str) -> Option<String> {
    let value: Value = serde_json::from_str(doc).ok()?;
    let mut out = String::with_capacity(doc.len());
    match value {
        Value::Object(map) => {
            for (i, (_, v)) in map.into_iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                push_plain(&mut out, v);
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.into_iter().enumerate() {
                if i > 0 {
                    out.push('|');
                }
                push_plain(&mut out, v);
            }
        }
        other => push_plain(&mut out, other),
    }
    Some(out)
}

/// Appends the json_values representation of an owned value: strings lose
/// their quotes, everything else keeps its compact JSON form.
fn push_plain(out: &mut String, value: Value) {
    match value {
        Value::String(s) => out.push_str(&s),
        other => {
            // Writing into a String cannot fail.
            let _ = write!(out, "{}", other);
        }
    }
}

/// Element count for arrays, NULL for every other JSON type.
fn array_len(doc: &str) -> Option<i64> {
    match serde_json::from_str::<Value>(doc).ok()? {
        Value::Array(arr) => i64::try_from(arr.len()).ok(),
        _ => None,
    }
}

/// Element at `index` of a top-level array, rendered like json_values.
/// Negative indices count from the end (`-1` is the last element). NULL for
/// non-arrays, out-of-range indices and malformed documents.
fn array_at(doc: &str, index: i64) -> Option<String> {
    let arr = match serde_json::from_str::<Value>(doc).ok()? {
        Value::Array(arr) => arr,
        _ => return None,
    };
    let len = i64::try_from(arr.len()).ok()?;
    let pos = if index < 0 {
        len.checked_add(index)?
    } else {
        index
    };
    if pos < 0 || pos >= len {
        return None;
    }
    let item = arr.get(usize::try_from(pos).ok()?)?;
    Some(match item {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// Renders a borrowed value the way json_values and json_flatten want it:
/// strings lose their quotes, everything else keeps its compact JSON form.
fn plain(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(s) => Cow::Borrowed(s),
        other => Cow::Owned(other.to_string()),
    }
}

/// Splits a path written as JSON Pointer or dot notation into unescaped
/// tokens. A leading `/` means pointer syntax and unescapes `~1`/`~0`;
/// otherwise dots separate literal keys, which are kept verbatim.
///
/// Tokens borrow from `ptr` whenever no unescaping is needed, so read-only
/// traversals allocate nothing for the common dot-notation path.
fn tokens(ptr: &str) -> Vec<Cow<'_, str>> {
    if ptr.is_empty() {
        return Vec::new();
    }
    match ptr.strip_prefix('/') {
        Some(rest) => rest.split('/').map(unescape_token).collect(),
        None => ptr.split('.').map(Cow::Borrowed).collect(),
    }
}

/// Decodes one JSON Pointer token. The `~1` replacement runs before `~0`
/// (RFC 6901 order), so `~01` decodes to `~1`; a `~` followed by anything
/// else is left untouched.
fn unescape_token(tok: &str) -> Cow<'_, str> {
    if !tok.contains('~') {
        return Cow::Borrowed(tok);
    }
    let mut out = tok.to_string();
    if out.contains("~1") {
        out = out.replace("~1", "/");
    }
    if out.contains("~0") {
        out = out.replace("~0", "~");
    }
    Cow::Owned(out)
}

/// Strict RFC 6901 array index: `0` or digits without a leading zero or sign.
fn parse_index(tok: &str) -> Option<usize> {
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if tok.len() > 1 && tok.starts_with('0') {
        return None;
    }
    tok.parse::<usize>().ok()
}

/// A token that can address an array element (an index or the `-` marker).
fn is_index(tok: &str) -> bool {
    tok == "-" || parse_index(tok).is_some()
}

/// Sets the value at `ptr`; `raw` is parsed as JSON and falls back to a string.
fn set(doc: &str, ptr: &str, raw: &str) -> Option<String> {
    let mut root: Value = serde_json::from_str(doc).ok()?;
    let value = match serde_json::from_str::<Value>(raw) {
        Ok(parsed) => parsed,
        Err(_) => Value::String(raw.to_string()),
    };
    let toks = tokens(ptr);
    if toks.is_empty() {
        root = value;
    } else if !set_at(&mut root, toks, value) {
        return None;
    }
    serde_json::to_string(&root).ok()
}

/// Walks `toks`, creating missing objects/arrays on the way, and stores
/// `value` at the final token. Returns false for an out-of-range index or a
/// non-numeric token aimed at an array.
///
/// Tokens are consumed, so pointer tokens that needed unescaping are moved
/// into the document instead of being cloned.
fn set_at(root: &mut Value, toks: Vec<Cow<'_, str>>, value: Value) -> bool {
    let mut cur = root;
    let mut iter = toks.into_iter().peekable();
    while let Some(tok) = iter.next() {
        let last = iter.peek().is_none();
        // A scalar on the path is replaced by a container matching the token.
        if !matches!(cur, Value::Object(_) | Value::Array(_)) {
            *cur = if is_index(tok.as_ref()) {
                Value::Array(Vec::new())
            } else {
                Value::Object(Map::new())
            };
        }
        match cur {
            Value::Object(map) => {
                if last {
                    // Overwriting an existing member needs no key allocation.
                    match map.get_mut(tok.as_ref()) {
                        Some(slot) => *slot = value,
                        None => {
                            map.insert(tok.into_owned(), value);
                        }
                    }
                    return true;
                }
                cur = map.entry(tok.into_owned()).or_insert(Value::Null);
            }
            Value::Array(arr) => {
                let idx = if tok.as_ref() == "-" {
                    arr.len()
                } else {
                    match parse_index(tok.as_ref()) {
                        Some(n) => n,
                        None => return false,
                    }
                };
                if idx > arr.len() {
                    return false;
                }
                if idx == arr.len() {
                    arr.push(Value::Null);
                }
                if last {
                    if let Some(slot) = arr.get_mut(idx) {
                        *slot = value;
                    }
                    return true;
                }
                match arr.get_mut(idx) {
                    Some(next) => cur = next,
                    None => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

/// Removes the value at `ptr`; missing paths leave the document unchanged.
fn remove(doc: &str, ptr: &str) -> Option<String> {
    let mut root: Value = serde_json::from_str(doc).ok()?;
    let toks = tokens(ptr);
    if toks.is_empty() {
        // Removing the whole document is not supported.
        return None;
    }
    if !remove_at(&mut root, toks) {
        return None;
    }
    serde_json::to_string(&root).ok()
}

/// Resolves every token but the last, then deletes the final member or
/// element. Returns false only when the last token cannot address an array.
///
/// Tokens are consumed and only borrowed, so the whole walk allocates nothing
/// beyond what `tokens` already produced.
fn remove_at(root: &mut Value, toks: Vec<Cow<'_, str>>) -> bool {
    let mut cur = root;
    let mut iter = toks.into_iter().peekable();
    while let Some(tok) = iter.next() {
        if iter.peek().is_none() {
            return match cur {
                Value::Object(map) => {
                    map.remove(tok.as_ref());
                    true
                }
                Value::Array(arr) => {
                    if tok.as_ref() == "-" {
                        return true;
                    }
                    match parse_index(tok.as_ref()) {
                        Some(idx) => {
                            if idx < arr.len() {
                                arr.remove(idx);
                            }
                            true
                        }
                        None => false,
                    }
                }
                _ => true,
            };
        }
        match step(cur, tok.as_ref()) {
            Some(next) => cur = next,
            // Path absent: leave the document unchanged.
            None => return true,
        }
    }
    false
}

/// Follows one token into an existing object member or array element.
fn step<'a>(cur: &'a mut Value, tok: &str) -> Option<&'a mut Value> {
    match cur {
        Value::Object(map) => map.get_mut(tok),
        Value::Array(arr) => arr.get_mut(parse_index(tok)?),
        _ => None,
    }
}

/// Shallow merge of two objects; members of `b` win on conflicts.
fn merge(a: &str, b: &str) -> Option<String> {
    let av: Value = serde_json::from_str(a).ok()?;
    let bv: Value = serde_json::from_str(b).ok()?;
    match (av, bv) {
        (Value::Object(mut left), Value::Object(right)) => {
            // Moves every member of `right` instead of cloning it.
            left.extend(right);
            serde_json::to_string(&left).ok()
        }
        _ => None,
    }
}

/// Recursive merge of two documents: objects are merged member by member,
/// every other value is taken from `b`.
fn merge_deep(a: &str, b: &str) -> Option<String> {
    let av: Value = serde_json::from_str(a).ok()?;
    let bv: Value = serde_json::from_str(b).ok()?;
    serde_json::to_string(&deep_merge(av, bv)).ok()
}

/// Merges owned values, moving members instead of cloning them. `entry`
/// hashes each key once, unlike a remove-then-insert pair.
fn deep_merge(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::Object(mut left), Value::Object(right)) => {
            for (key, value) in right {
                match left.entry(key) {
                    Entry::Occupied(mut slot) => {
                        let existing = std::mem::take(slot.get_mut());
                        *slot.into_mut() = deep_merge(existing, value);
                    }
                    Entry::Vacant(slot) => {
                        slot.insert(value);
                    }
                }
            }
            Value::Object(left)
        }
        (_, b) => b,
    }
}

/// One step of the explicit depth-first stack used by [`walk_leaves`].
enum Segment<'a> {
    Key(&'a str),
    Index(usize),
}

/// Visits every leaf of `root` in document order with its dotted path.
///
/// The traversal keeps a single path buffer: each stack entry stores the path
/// length of its parent plus the segment that reaches it, so no path string is
/// allocated per node. Empty containers are leaves. An explicit stack keeps
/// deeply nested input from overflowing the call stack.
fn walk_leaves<'a, F>(root: &'a Value, mut visit: F)
where
    F: FnMut(&str, &'a Value),
{
    let mut path = String::new();
    let mut stack: Vec<(&'a Value, usize, Segment<'a>)> = vec![(root, 0, Segment::Key(""))];
    while let Some((cur, base, segment)) = stack.pop() {
        path.truncate(base);
        match segment {
            Segment::Key(key) => {
                if !key.is_empty() {
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                }
            }
            Segment::Index(index) => {
                path.push('[');
                push_usize(&mut path, index);
                path.push(']');
            }
        }
        match cur {
            Value::Object(map) if !map.is_empty() => {
                let base = path.len();
                for (key, child) in map.iter().rev() {
                    stack.push((child, base, Segment::Key(key)));
                }
            }
            Value::Array(arr) if !arr.is_empty() => {
                let base = path.len();
                for (index, child) in arr.iter().enumerate().rev() {
                    stack.push((child, base, Segment::Index(index)));
                }
            }
            other => visit(&path, other),
        }
    }
}

/// Flattens nested documents into `path=value` entries joined with `|`.
fn flatten(doc: &str) -> Option<String> {
    let value: Value = serde_json::from_str(doc).ok()?;
    let mut out = Vec::new();
    walk_leaves(&value, |path, leaf| {
        let text = plain(leaf);
        if path.is_empty() {
            out.push(text.into_owned());
        } else {
            let mut entry = String::with_capacity(path.len() + 1 + text.len());
            entry.push_str(path);
            entry.push('=');
            entry.push_str(&text);
            out.push(entry);
        }
    });
    Some(out.join("|"))
}

/// Lists the path of every leaf, joined with `|`. A document that is a
/// scalar at the root is reported as `$`.
fn walk_paths(doc: &str) -> Option<String> {
    let value: Value = serde_json::from_str(doc).ok()?;
    let mut out = Vec::new();
    walk_leaves(&value, |path, _| {
        if path.is_empty() {
            out.push("$".to_string());
        } else {
            out.push(path.to_string());
        }
    });
    Some(out.join("|"))
}

/// Re-serialises the document with every object's keys in lexical order.
/// Deterministic even when serde_json keeps insertion order.
fn sort_keys(doc: &str) -> Option<String> {
    let mut value: Value = serde_json::from_str(doc).ok()?;
    sort_keys_in(&mut value);
    serde_json::to_string(&value).ok()
}

/// Recursively sorts object keys; arrays keep their element order.
///
/// serde_json's default map is already ordered, so the expensive
/// take-sort-rebuild step only runs when the keys are actually out of order
/// (for example with the `preserve_order` feature).
fn sort_keys_in(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for child in map.values_mut() {
                sort_keys_in(child);
            }
            let ordered = map
                .keys()
                .zip(map.keys().skip(1))
                .all(|(a, b)| a.as_str() <= b.as_str());
            if !ordered {
                let entries = std::mem::take(map);
                let mut entries: Vec<(String, Value)> = entries.into_iter().collect();
                entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                let mut sorted = Map::new();
                for (key, child) in entries {
                    sorted.insert(key, child);
                }
                *map = sorted;
            }
        }
        Value::Array(arr) => {
            for child in arr {
                sort_keys_in(child);
            }
        }
        _ => {}
    }
}

/// Sums every number nested anywhere in the document. Returns an INTEGER
/// when the total is a whole number, REAL otherwise; NULL for invalid JSON.
fn sum_values(doc: &str) -> Option<SqlValue> {
    let value: Value = serde_json::from_str(doc).ok()?;
    let mut total = 0.0_f64;
    let mut stack: Vec<&Value> = vec![&value];
    while let Some(cur) = stack.pop() {
        match cur {
            Value::Number(n) => {
                if let Some(f) = n.as_f64() {
                    total += f;
                }
            }
            Value::Array(arr) => stack.extend(arr.iter()),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    // Stay inside the range where f64 represents integers exactly.
    Some(
        if total.fract() == 0.0 && total.abs() <= 9_007_199_254_740_992.0 {
            SqlValue::Integer(total as i64)
        } else {
            SqlValue::Real(total)
        },
    )
}

/// Applies an RFC 6902 style patch array. Supported operations are `add`,
/// `remove`, `replace`, `test`, `move` and `copy`; the whole patch fails with
/// NULL as soon as one operation is invalid.
fn patch_apply(doc: &str, patch: &str) -> Option<String> {
    let mut root: Value = serde_json::from_str(doc).ok()?;
    let patch: Value = serde_json::from_str(patch).ok()?;
    let ops = match patch {
        Value::Array(ops) => ops,
        _ => return None,
    };
    for op in ops {
        apply_op(&mut root, op)?;
    }
    serde_json::to_string(&root).ok()
}

/// Applies one patch operation, returning `None` when it is malformed or
/// cannot be applied.
///
/// The operation is consumed: `value` is moved into the document instead of
/// being cloned out of the patch, and `move` takes the source subtree.
fn apply_op(root: &mut Value, mut op: Value) -> Option<()> {
    let obj = op.as_object_mut()?;
    let kind_value = obj.remove("op")?;
    let kind = kind_value.as_str()?;
    let path_value = obj.remove("path")?;
    let path = path_value.as_str()?;
    let toks = tokens(path);
    match kind {
        "add" => {
            let value = obj.remove("value")?;
            add_at(root, &toks, value).then_some(())
        }
        "remove" => (!toks.is_empty() && take_existing(root, &toks).is_some()).then_some(()),
        "replace" => {
            let value = obj.remove("value")?;
            replace_at(root, &toks, value).then_some(())
        }
        "test" => {
            let expected = obj.get("value")?;
            (get_at(&*root, &toks)? == expected).then_some(())
        }
        "copy" => {
            let from_value = obj.remove("from")?;
            let from = from_value.as_str()?;
            let value = get_at(&*root, &tokens(from))?.clone();
            add_at(root, &toks, value).then_some(())
        }
        "move" => {
            let from_value = obj.remove("from")?;
            let from = from_value.as_str()?;
            let from_toks = tokens(from);
            if from_toks == toks {
                // Moving onto itself is a no-op, but the source must exist.
                return get_at(&*root, &from_toks).map(|_| ());
            }
            if from_toks.is_empty() {
                return None;
            }
            let value = take_existing(root, &from_toks)?;
            add_at(root, &toks, value).then_some(())
        }
        _ => None,
    }
}

/// Resolves all tokens against existing data without creating anything.
fn get_at<'a>(root: &'a Value, toks: &[Cow<'_, str>]) -> Option<&'a Value> {
    let mut cur = root;
    for tok in toks {
        cur = match cur {
            Value::Object(map) => map.get(tok.as_ref())?,
            Value::Array(arr) => arr.get(parse_index(tok.as_ref())?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Resolves all tokens against existing data.
fn parent_mut<'a>(root: &'a mut Value, toks: &[Cow<'_, str>]) -> Option<&'a mut Value> {
    let mut cur = root;
    for tok in toks {
        cur = match cur {
            Value::Object(map) => map.get_mut(tok.as_ref())?,
            Value::Array(arr) => arr.get_mut(parse_index(tok.as_ref())?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Adds `value` at `toks`: objects insert or replace a member, arrays insert
/// at an index (`-` appends). The parent must already exist.
fn add_at(root: &mut Value, toks: &[Cow<'_, str>], value: Value) -> bool {
    let (last, parents) = match toks.split_last() {
        Some(parts) => parts,
        None => {
            *root = value;
            return true;
        }
    };
    let parent = match parent_mut(root, parents) {
        Some(parent) => parent,
        None => return false,
    };
    match parent {
        Value::Object(map) => {
            map.insert(last.as_ref().to_string(), value);
            true
        }
        Value::Array(arr) => {
            let idx = if last.as_ref() == "-" {
                arr.len()
            } else {
                match parse_index(last.as_ref()) {
                    Some(idx) => idx,
                    None => return false,
                }
            };
            if idx > arr.len() {
                return false;
            }
            arr.insert(idx, value);
            true
        }
        _ => false,
    }
}

/// Replaces an existing member or element; unlike [`add_at`] the target must
/// already be present.
fn replace_at(root: &mut Value, toks: &[Cow<'_, str>], value: Value) -> bool {
    let (last, parents) = match toks.split_last() {
        Some(parts) => parts,
        None => {
            *root = value;
            return true;
        }
    };
    let parent = match parent_mut(root, parents) {
        Some(parent) => parent,
        None => return false,
    };
    match parent {
        Value::Object(map) => match map.get_mut(last.as_ref()) {
            Some(slot) => {
                *slot = value;
                true
            }
            None => false,
        },
        Value::Array(arr) => match parse_index(last.as_ref()) {
            Some(idx) => match arr.get_mut(idx) {
                Some(slot) => {
                    *slot = value;
                    true
                }
                None => false,
            },
            None => false,
        },
        _ => false,
    }
}

/// Removes an existing member or element and returns it; a missing target is
/// an error. Used by `remove` and by `move`, which reuses the subtree instead
/// of cloning it.
fn take_existing(root: &mut Value, toks: &[Cow<'_, str>]) -> Option<Value> {
    let (last, parents) = toks.split_last()?;
    let parent = parent_mut(root, parents)?;
    match parent {
        Value::Object(map) => map.remove(last.as_ref()),
        Value::Array(arr) => match parse_index(last.as_ref()) {
            Some(idx) if idx < arr.len() => Some(arr.remove(idx)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;
    use serde_json::json;

    use super::register;

    /// In-memory database with the json_extra functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single-value SELECT statement returning TEXT or NULL.
    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Evaluates a single-value SELECT statement returning INTEGER or NULL.
    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Evaluates a single-value SELECT statement returning REAL or NULL.
    fn real(db: &Connection, sql: &str) -> rusqlite::Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn keys_lists_object_keys_and_array_indices() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json_keys('{"a":1,"b":2}')"#)?.as_deref(),
            Some("a|b")
        );
        assert_eq!(
            text(&db, r#"SELECT json_keys('[7,8,9]')"#)?.as_deref(),
            Some("0|1|2")
        );
        assert_eq!(text(&db, "SELECT json_keys('42')")?, None);
        assert_eq!(text(&db, "SELECT json_keys('{oops')")?, None);
        assert_eq!(text(&db, "SELECT json_keys(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn values_stringifies_top_level_entries() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json_values('{"a":1,"b":"two","c":null}')"#)?.as_deref(),
            Some("1|two|null")
        );
        assert_eq!(
            text(&db, r#"SELECT json_values('[true,[1,2]]')"#)?.as_deref(),
            Some("true|[1,2]")
        );
        assert_eq!(text(&db, "SELECT json_values('bad')")?, None);
        Ok(())
    }

    #[test]
    fn array_len_only_counts_arrays() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT json_array_len('[1,2,3]')")?, Some(3));
        assert_eq!(int(&db, "SELECT json_array_len('[]')")?, Some(0));
        assert_eq!(int(&db, r#"SELECT json_array_len('{"a":1}')"#)?, None);
        assert_eq!(int(&db, "SELECT json_array_len('nope')")?, None);
        Ok(())
    }

    #[test]
    fn array_at_supports_negative_indices() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT json_array_at('[10,20,30]', -1)")?.as_deref(),
            Some("30")
        );
        assert_eq!(
            text(&db, "SELECT json_array_at('[10,20,30]', -3)")?.as_deref(),
            Some("10")
        );
        assert_eq!(
            text(&db, "SELECT json_array_at('[10,20,30]', 1)")?.as_deref(),
            Some("20")
        );
        assert_eq!(
            text(&db, r#"SELECT json_array_at('["a",[1],null]', 1)"#)?.as_deref(),
            Some("[1]")
        );
        assert_eq!(text(&db, "SELECT json_array_at('[10,20,30]', 3)")?, None);
        assert_eq!(text(&db, "SELECT json_array_at('[10,20,30]', -4)")?, None);
        assert_eq!(text(&db, r#"SELECT json_array_at('{"0":1}', 0)"#)?, None);
        assert_eq!(text(&db, "SELECT json_array_at('oops', 0)")?, None);
        assert_eq!(text(&db, "SELECT json_array_at(NULL, 0)")?, None);
        assert_eq!(text(&db, "SELECT json_array_at('[1]', NULL)")?, None);
        Ok(())
    }

    #[test]
    fn set_accepts_pointer_and_dot_paths() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{"a":1}', 'a', '2')"#)?.as_deref(),
            Some(r#"{"a":2}"#)
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{}', '/x/y', '"hi"')"#)?.as_deref(),
            Some(r#"{"x":{"y":"hi"}}"#)
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '-', '3')"#)?.as_deref(),
            Some("[1,2,3]")
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{"a":1}', '', '[9]')"#)?.as_deref(),
            Some("[9]")
        );
        // Out-of-range index and malformed document both yield NULL.
        assert_eq!(text(&db, r#"SELECT json_set_path('[1]', '5', '9')"#)?, None);
        assert_eq!(
            text(&db, r#"SELECT json_set_path('nope', 'a', '1')"#)?,
            None
        );
        Ok(())
    }

    #[test]
    fn remove_deletes_members_and_elements() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json_remove_path('{"a":1,"b":2}', 'a')"#)?.as_deref(),
            Some(r#"{"b":2}"#)
        );
        assert_eq!(
            text(&db, r#"SELECT json_remove_path('[1,2,3]', '/1')"#)?.as_deref(),
            Some("[1,3]")
        );
        // Missing paths leave the document unchanged.
        assert_eq!(
            text(&db, r#"SELECT json_remove_path('{"a":1}', 'zz')"#)?.as_deref(),
            Some(r#"{"a":1}"#)
        );
        // Non-numeric index into an array is invalid.
        assert_eq!(text(&db, r#"SELECT json_remove_path('[1,2]', 'x')"#)?, None);
        Ok(())
    }

    #[test]
    fn merge_prefers_the_second_object() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json_merge('{"a":1,"b":2}', '{"b":3,"c":4}')"#
            )?
            .as_deref(),
            Some(r#"{"a":1,"b":3,"c":4}"#)
        );
        // Both sides must be objects.
        assert_eq!(text(&db, r#"SELECT json_merge('[1]', '{}')"#)?, None);
        assert_eq!(text(&db, r#"SELECT json_merge('{"a":1}', 'oops')"#)?, None);
        Ok(())
    }

    #[test]
    fn flatten_joins_leaf_paths() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT json_flatten('{"a":{"b":1,"c":[2,3]}}')"#)?.as_deref(),
            Some("a.b=1|a.c[0]=2|a.c[1]=3")
        );
        assert_eq!(
            text(&db, r#"SELECT json_flatten('{"empty":{}}')"#)?.as_deref(),
            Some("empty={}")
        );
        assert_eq!(
            text(&db, r#"SELECT json_flatten('[1,{"x":true}]')"#)?.as_deref(),
            Some("[0]=1|[1].x=true")
        );
        Ok(())
    }

    #[test]
    fn tokens_keep_dot_notation_literal_and_unescape_pointer() -> rusqlite::Result<()> {
        let db = setup()?;
        // Dot notation treats "~1" literally, it must not be unescaped.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{}', 'a~1b', '1')"#)?.as_deref(),
            Some(r#"{"a~1b":1}"#)
        );
        // Pointer syntax still unescapes ~1 to "/" and ~0 to "~".
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{}', '/a~1b', '1')"#)?.as_deref(),
            Some(r#"{"a/b":1}"#)
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{}', '/a~0b', '1')"#)?.as_deref(),
            Some(r#"{"a~b":1}"#)
        );
        // `~01` decodes to `~1`: the ~1 replacement runs before ~0.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{}', '/a~01b', '1')"#)?.as_deref(),
            Some(r#"{"a~1b":1}"#)
        );
        // A key that contains a dot is addressable through pointer syntax.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_remove_path('{"a.b":1,"a":{"b":2}}', '/a.b')"#
            )?
            .as_deref(),
            Some(r#"{"a":{"b":2}}"#)
        );
        // A key that contains a slash round-trips through ~1.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_remove_path('{"a/b":1,"a":{"b":2}}', '/a~1b')"#
            )?
            .as_deref(),
            Some(r#"{"a":{"b":2}}"#)
        );
        Ok(())
    }

    #[test]
    fn array_indices_are_strict() -> rusqlite::Result<()> {
        let db = setup()?;
        // Leading zeros and signs are not valid array indices.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '01', '9')"#)?,
            None
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '+1', '9')"#)?,
            None
        );
        assert_eq!(
            text(&db, r#"SELECT json_remove_path('[1,2]', '01')"#)?,
            None
        );
        // Negative indices are rejected too; json_array_at is the function
        // that interprets them.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '-1', '9')"#)?,
            None
        );
        assert_eq!(
            text(&db, r#"SELECT json_remove_path('[1,2]', '-1')"#)?,
            None
        );
        // Appending with "-" and writing at len are allowed.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '-', '3')"#)?.as_deref(),
            Some("[1,2,3]")
        );
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '2', '3')"#)?.as_deref(),
            Some("[1,2,3]")
        );
        // Beyond len is out of range.
        assert_eq!(
            text(&db, r#"SELECT json_set_path('[1,2]', '3', '9')"#)?,
            None
        );
        Ok(())
    }

    #[test]
    fn deep_merge_recurses_into_objects() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json_deep_merge('{"a":{"x":1,"y":2},"k":1}', '{"a":{"y":3,"z":4},"k":[1]}')"#
            )?
            .as_deref(),
            Some(r#"{"a":{"x":1,"y":3,"z":4},"k":[1]}"#)
        );
        // Non-object values from the right side win.
        assert_eq!(
            text(&db, r#"SELECT json_deep_merge('[1]', '{"b":2}')"#)?.as_deref(),
            Some(r#"{"b":2}"#)
        );
        assert_eq!(
            text(&db, r#"SELECT json_deep_merge('{"a":1}', 'oops')"#)?,
            None
        );
        Ok(())
    }

    #[test]
    fn sort_keys_orders_nested_objects() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json_sort_keys('{"b":{"z":1,"a":2},"a":[{"d":4,"c":3}]}')"#
            )?
            .as_deref(),
            Some(r#"{"a":[{"c":3,"d":4}],"b":{"a":2,"z":1}}"#)
        );
        // Scalars pass through unchanged.
        assert_eq!(
            text(&db, "SELECT json_sort_keys('42')")?.as_deref(),
            Some("42")
        );
        assert_eq!(text(&db, "SELECT json_sort_keys('oops')")?, None);
        Ok(())
    }

    #[test]
    fn sum_values_adds_every_number() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            int(
                &db,
                r#"SELECT json_sum_values('{"a":1,"b":[2,3,{"c":4}],"d":"x"}')"#
            )?,
            Some(10)
        );
        assert_eq!(int(&db, "SELECT json_sum_values('[]')")?, Some(0));
        assert_eq!(
            real(&db, r#"SELECT json_sum_values('{"a":0.5,"b":0.25}')"#)?,
            Some(0.75)
        );
        assert_eq!(text(&db, "SELECT json_sum_values('oops')")?, None);
        Ok(())
    }

    #[test]
    fn walk_paths_lists_leaf_paths() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json_walk_paths('{"a":{"b":1,"c":[2,3]},"d":[]}')"#
            )?
            .as_deref(),
            Some("a.b|a.c[0]|a.c[1]|d")
        );
        // A scalar root has no path components.
        assert_eq!(
            text(&db, "SELECT json_walk_paths('7')")?.as_deref(),
            Some("$")
        );
        assert_eq!(text(&db, "SELECT json_walk_paths('oops')")?, None);
        Ok(())
    }

    #[test]
    fn patch_apply_supports_core_operations() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT json_patch_apply('{"a":1,"b":[1,2]}', '[{"op":"replace","path":"/a","value":2},{"op":"add","path":"/b/1","value":9},{"op":"remove","path":"/b/0"},{"op":"test","path":"/a","value":2}]')"#
            )?
            .as_deref(),
            Some(r#"{"a":2,"b":[9,2]}"#)
        );
        // A failing test aborts the whole patch.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_patch_apply('{"a":1}', '[{"op":"test","path":"/a","value":2}]')"#
            )?,
            None
        );
        // Removing a missing member is an error, not a silent no-op.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_patch_apply('{}', '[{"op":"remove","path":"/x"}]')"#
            )?,
            None
        );
        // move and copy are supported too.
        assert_eq!(
            text(
                &db,
                r#"SELECT json_patch_apply('{"a":1,"b":2}', '[{"op":"move","from":"/a","path":"/c"},{"op":"copy","from":"/b","path":"/d"}]')"#
            )?
            .as_deref(),
            Some(r#"{"b":2,"c":1,"d":2}"#)
        );
        Ok(())
    }

    #[test]
    fn edge_cases_yield_null_instead_of_errors() -> rusqlite::Result<()> {
        let db = setup()?;
        for sql in [
            "SELECT json_keys('{')",
            "SELECT json_values('')",
            "SELECT json_flatten('nope')",
            "SELECT json_walk_paths('nope')",
            "SELECT json_set_path('{}', NULL, '1')",
            "SELECT json_set_path(NULL, 'a', '1')",
            "SELECT json_set_path('{}', 'a', NULL)",
            "SELECT json_remove_path('{}', '')",
            "SELECT json_remove_path('nope', 'a')",
            "SELECT json_merge('[]', '[]')",
            "SELECT json_patch_apply('{}', '{\"op\":\"add\"}')",
        ] {
            assert_eq!(text(&db, sql)?, None, "{}", sql);
        }
        // The empty path addresses the whole document for set ...
        assert_eq!(
            text(&db, r#"SELECT json_set_path('{"a":1}', '', '7')"#)?.as_deref(),
            Some("7")
        );
        Ok(())
    }

    #[test]
    fn deeply_nested_documents_are_walked_iteratively() -> rusqlite::Result<()> {
        let db = setup()?;
        // 60 rounds of {"k":[ ... ]} = 120 nesting levels, just below
        // serde_json's default recursion limit.
        let mut value = json!(0);
        for _ in 0..60 {
            value = json!({ "k": [value] });
        }
        let doc = value.to_string();
        let flat = text(&db, &format!("SELECT json_flatten('{}')", doc))?;
        assert!(flat.as_deref().is_some_and(|s| s.contains("k[0].k[0]")));
        let walked = text(&db, &format!("SELECT json_walk_paths('{}')", doc))?;
        assert!(walked
            .as_deref()
            .is_some_and(|s| s.starts_with("k[0].k[0]")));
        // Sorting, merging and summing also survive the full depth.
        assert!(text(&db, &format!("SELECT json_sort_keys('{}')", doc))?.is_some());
        assert!(text(
            &db,
            &format!("SELECT json_deep_merge('{}', '{}')", doc, doc)
        )?
        .is_some());
        assert_eq!(
            int(&db, &format!("SELECT json_sum_values('{}')", doc))?,
            Some(0)
        );
        Ok(())
    }
}
