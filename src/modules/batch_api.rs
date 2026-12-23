//! Batch API: apply one text function to many values inside a single SQL call.
//!
//! Every scalar UDF call pays a fixed boundary cost (argument decoding, the
//! trampoline, result copying). When a function is called once per value that
//! cost dominates for short inputs. The functions here take a whole list of
//! values and run the named function over every element in one call, so the
//! fixed cost is paid once and amortized over N inputs (1/N per element).
//!
//! The name is resolved to an [`Op`] once per call and results are written
//! straight into the output buffer, so a batch of N values costs one boundary
//! crossing plus N body runs, without a temporary `String` per element.
//!
//! Entry points:
//!
//! | function | shape |
//! |---|---|
//! | `batch_apply(name, list)` | unary over `\|`-separated values |
//! | `batch_apply_sep(name, list, sep)` | unary with a custom separator |
//! | `batch_apply_args(name, list, args_json)` | unary/binary/ternary with constant extra arguments |
//! | `batch_zip_apply(name, list_a, list_b)` | binary over two lists, elementwise |
//! | `batch_count(name, list)` | number of values a unary function converts |
//! | `batch_map_json(name, array)` | unary over a JSON array of scalars |
//! | `batch_map_object(name, object)` | unary over the values of a JSON object |
//! | `batch_median(list)`, `batch_percentile(list, p)`, `batch_stddev(list)` | statistics over one list |
//! | `batch_supported()`, `batch_ops()` | name discovery |
//!
//! `batch_zip_apply` pairs elements up to the shorter list, except that a
//! one-element list is broadcast over the other side. `batch_apply_args`
//! reads a JSON array of scalars; each element is appended to the element
//! being processed (so `batch_apply_args('split_part', l, '[",", 2]')` is
//! `split_part(x, ',', 2)` for every `x`).
//!
//! Unknown names, unreadable arguments and malformed JSON yield SQL NULL.
//! Elements that cannot be converted are skipped by the mapping functions
//! (a value cannot contain the separator it is split on) and the JSON mapping
//! functions emit `null` for them instead. The statistics functions return
//! NULL unless every element is a number.

use crate::modules::text;
use crate::util::{flags, s};
use regex::Regex;
use rusqlite::functions::Context;
use std::cell::RefCell;
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Regex cache
// ---------------------------------------------------------------------------

thread_local! {
    /// Compiled patterns, shared by every call on this thread.
    static REGEX_CACHE: RefCell<HashMap<String, Regex>> = RefCell::new(HashMap::new());
}

/// Runs `f` with a compiled regex for `pattern`, caching the compilation.
///
/// `None` for an invalid pattern. The cache is bounded: it is cleared when
/// it grows past 64 patterns, like the one in the text module.
fn with_regex<R>(pattern: &str, f: impl FnOnce(&Regex) -> R) -> Option<R> {
    REGEX_CACHE.with(|cache| {
        if cache.borrow().contains_key(pattern) {
            let map = cache.borrow();
            return map.get(pattern).map(f);
        }
        let re = Regex::new(pattern).ok()?;
        let mut map = cache.borrow_mut();
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(pattern.to_string(), re);
        map.get(pattern).map(f)
    })
}

// ---------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------

/// A function the batch entry points can call, together with its arity.
///
/// One table drives everything: `batch_supported()` / `batch_ops()` list it,
/// `from_name` resolves it once per call and `call` runs it per element.
#[derive(Clone, Copy)]
enum Op {
    // one argument
    Slugify,
    NormalizeWs,
    Lower,
    Upper,
    Reverse,
    TitleCase,
    SnakeCase,
    CamelCase,
    StripHtml,
    Sha256,
    Base64Encode,
    HexEncode,
    WordCount,
    Unaccent,
    Casefold,
    Soundex,
    EscapeLike,
    Trim,
    LTrim,
    RTrim,
    CharCount,
    ByteLen,
    Fnv1a64,
    Crc32,
    Capitalize,
    SwapCase,
    // two arguments
    Levenshtein,
    Jaro,
    StartsWithCi,
    EndsWithCi,
    RegexMatch,
    Pct,
    SafeDiv,
    Gcd,
    Lcm,
    // three arguments
    SplitPart,
    PadLeft,
    PadRight,
    Clamp,
}

/// Every dispatched function, grouped by arity and in listing order.
const OPS: &[Op] = &[
    Op::Slugify,
    Op::NormalizeWs,
    Op::Lower,
    Op::Upper,
    Op::Reverse,
    Op::TitleCase,
    Op::SnakeCase,
    Op::CamelCase,
    Op::StripHtml,
    Op::Sha256,
    Op::Base64Encode,
    Op::HexEncode,
    Op::WordCount,
    Op::Unaccent,
    Op::Casefold,
    Op::Soundex,
    Op::EscapeLike,
    Op::Trim,
    Op::LTrim,
    Op::RTrim,
    Op::CharCount,
    Op::ByteLen,
    Op::Fnv1a64,
    Op::Crc32,
    Op::Capitalize,
    Op::SwapCase,
    Op::Levenshtein,
    Op::Jaro,
    Op::StartsWithCi,
    Op::EndsWithCi,
    Op::RegexMatch,
    Op::Pct,
    Op::SafeDiv,
    Op::Gcd,
    Op::Lcm,
    Op::SplitPart,
    Op::PadLeft,
    Op::PadRight,
    Op::Clamp,
];

impl Op {
    /// SQL-facing name, identical to the scalar function it mirrors.
    fn name(self) -> &'static str {
        match self {
            Op::Slugify => "slugify",
            Op::NormalizeWs => "normalize_ws",
            Op::Lower => "lower",
            Op::Upper => "upper",
            Op::Reverse => "reverse",
            Op::TitleCase => "title_case",
            Op::SnakeCase => "snake_case",
            Op::CamelCase => "camel_case",
            Op::StripHtml => "strip_html",
            Op::Sha256 => "sha256",
            Op::Base64Encode => "base64_encode",
            Op::HexEncode => "hex_encode",
            Op::WordCount => "word_count",
            Op::Unaccent => "unaccent",
            Op::Casefold => "casefold",
            Op::Soundex => "soundex",
            Op::EscapeLike => "escape_like",
            Op::Trim => "trim",
            Op::LTrim => "ltrim",
            Op::RTrim => "rtrim",
            Op::CharCount => "char_count",
            Op::ByteLen => "byte_len",
            Op::Fnv1a64 => "fnv1a_64",
            Op::Crc32 => "crc32",
            Op::Capitalize => "capitalize",
            Op::SwapCase => "swap_case",
            Op::Levenshtein => "levenshtein",
            Op::Jaro => "jaro",
            Op::StartsWithCi => "starts_with_ci",
            Op::EndsWithCi => "ends_with_ci",
            Op::RegexMatch => "regex_match",
            Op::Pct => "pct",
            Op::SafeDiv => "safe_div",
            Op::Gcd => "gcd",
            Op::Lcm => "lcm",
            Op::SplitPart => "split_part",
            Op::PadLeft => "pad_left",
            Op::PadRight => "pad_right",
            Op::Clamp => "clamp",
        }
    }

    /// Number of text arguments the function takes.
    fn arity(self) -> usize {
        match self {
            Op::Levenshtein
            | Op::Jaro
            | Op::StartsWithCi
            | Op::EndsWithCi
            | Op::RegexMatch
            | Op::Pct
            | Op::SafeDiv
            | Op::Gcd
            | Op::Lcm => 2,
            Op::SplitPart | Op::PadLeft | Op::PadRight | Op::Clamp => 3,
            _ => 1,
        }
    }

    /// Resolves a name to an operation in one linear scan (once per call).
    fn from_name(name: &str) -> Option<Op> {
        OPS.iter().copied().find(|op| op.name() == name)
    }

    /// Whether a one-argument operation always converts text successfully.
    ///
    /// Every unary entry currently does. A partial operation must not be
    /// listed in `matches!`, so `batch_count` falls back to actually running
    /// it.
    fn is_total(self) -> bool {
        matches!(
            self,
            Op::Slugify
                | Op::NormalizeWs
                | Op::Lower
                | Op::Upper
                | Op::Reverse
                | Op::TitleCase
                | Op::SnakeCase
                | Op::CamelCase
                | Op::StripHtml
                | Op::Sha256
                | Op::Base64Encode
                | Op::HexEncode
                | Op::WordCount
                | Op::Unaccent
                | Op::Casefold
                | Op::Soundex
                | Op::EscapeLike
                | Op::Trim
                | Op::LTrim
                | Op::RTrim
                | Op::CharCount
                | Op::ByteLen
                | Op::Fnv1a64
                | Op::Crc32
                | Op::Capitalize
                | Op::SwapCase
        )
    }

    /// Runs the operation on `args`, appending to `out`.
    ///
    /// Returns `false` when the arity does not match or the arguments cannot
    /// be converted; `out` may then hold a partial result, so callers roll it
    /// back to the mark taken before the call.
    fn call(self, args: &[&str], out: &mut String) -> bool {
        match args {
            [a] => self.call1(a, out),
            [a, b] => self.call2(a, b, out),
            [a, b, c] => self.call3(a, b, c, out),
            _ => false,
        }
    }

    fn call1(self, v: &str, out: &mut String) -> bool {
        match self {
            Op::Slugify => out.push_str(&text::slugify(v)),
            Op::NormalizeWs => out.push_str(&text::normalize_ws(v)),
            Op::Lower => push_lower(out, v),
            Op::Upper => push_upper(out, v),
            Op::Reverse => out.extend(v.chars().rev()),
            Op::TitleCase => out.push_str(&text::title_case(v)),
            Op::SnakeCase => out.push_str(&text::snake_case(v)),
            Op::CamelCase => out.push_str(&text::camel_case(v)),
            Op::StripHtml => out.push_str(&text::strip_html(v)),
            Op::Sha256 => sha256_into(v.as_bytes(), out),
            Op::Base64Encode => base64_encode_into(v.as_bytes(), out),
            Op::HexEncode => hex_encode_into(v.as_bytes(), out),
            Op::WordCount => push_display(out, v.split_whitespace().count()),
            Op::Unaccent => out.push_str(&text::unaccent(v)),
            Op::Casefold => out.push_str(&text::casefold(v)),
            Op::Soundex => out.push_str(&text::soundex(v)),
            Op::EscapeLike => out.push_str(&text::escape_like(v)),
            Op::Trim => out.push_str(v.trim()),
            Op::LTrim => out.push_str(v.trim_start()),
            Op::RTrim => out.push_str(v.trim_end()),
            Op::CharCount => push_display(out, v.chars().count()),
            Op::ByteLen => push_display(out, v.len()),
            Op::Fnv1a64 => push_hex_u64(out, fnv1a_64(v.as_bytes())),
            Op::Crc32 => push_hex_u32(out, crc32(v.as_bytes())),
            Op::Capitalize => {
                let mut chars = v.chars();
                if let Some(first) = chars.next() {
                    out.extend(first.to_uppercase());
                    out.push_str(chars.as_str());
                }
            }
            Op::SwapCase => {
                for c in v.chars() {
                    if c.is_uppercase() {
                        out.extend(c.to_lowercase());
                    } else if c.is_lowercase() {
                        out.extend(c.to_uppercase());
                    } else {
                        out.push(c);
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn call2(self, a: &str, b: &str, out: &mut String) -> bool {
        match self {
            Op::Levenshtein => push_display(out, text::levenshtein(a, b)),
            Op::Jaro => {
                let j = text::jaro(a, b);
                if j.is_nan() {
                    return false;
                }
                push_display(out, j);
            }
            Op::StartsWithCi => out.push(if text::starts_with_ci(a, b) { '1' } else { '0' }),
            Op::EndsWithCi => out.push(if text::ends_with_ci(a, b) { '1' } else { '0' }),
            Op::RegexMatch => match with_regex(b, |re| re.is_match(a)) {
                Some(true) => out.push('1'),
                Some(false) => out.push('0'),
                None => return false,
            },
            Op::Pct => match (parse_f64(a), parse_f64(b)) {
                (Some(part), Some(whole)) => match pct_f64(part, whole) {
                    Some(r) => push_display(out, r),
                    None => return false,
                },
                _ => return false,
            },
            Op::SafeDiv => match (parse_f64(a), parse_f64(b)) {
                (Some(x), Some(y)) => match safe_div_f64(x, y) {
                    Some(r) => push_display(out, r),
                    None => return false,
                },
                _ => return false,
            },
            Op::Gcd => match (parse_i64(a), parse_i64(b)) {
                (Some(x), Some(y)) => match gcd_i64(x, y) {
                    Some(g) => push_display(out, g),
                    None => return false,
                },
                _ => return false,
            },
            Op::Lcm => match (parse_i64(a), parse_i64(b)) {
                (Some(x), Some(y)) => match lcm_i64(x, y) {
                    Some(l) => push_display(out, l),
                    None => return false,
                },
                _ => return false,
            },
            _ => return false,
        }
        true
    }

    fn call3(self, a: &str, b: &str, c: &str, out: &mut String) -> bool {
        match self {
            Op::SplitPart => match parse_i64(c) {
                Some(n) => out.push_str(&text::split_part(a, b, n)),
                None => return false,
            },
            Op::PadLeft => match parse_usize(b) {
                Some(width) => out.push_str(&text::pad_left(a, width, c)),
                None => return false,
            },
            Op::PadRight => match parse_usize(b) {
                Some(width) => out.push_str(&text::pad_right(a, width, c)),
                None => return false,
            },
            Op::Clamp => match (parse_f64(a), parse_f64(b), parse_f64(c)) {
                (Some(x), Some(lo), Some(hi)) => match clamp_f64(x, lo, hi) {
                    Some(r) => push_display(out, r),
                    None => return false,
                },
                _ => return false,
            },
            _ => return false,
        }
        true
    }
}

/// Sorts the `|`-separated values by the key `op` produces for each of them.
///
/// Equal keys keep the input order (stable sort), so the result is
/// deterministic. `None` when the operation cannot be applied to a value.
fn sort_by_op(op: Op, list: &str) -> Option<String> {
    let mut keyed: Vec<(String, &str)> = Vec::with_capacity(list.split('|').count());
    for value in list.split('|') {
        let mut key = String::new();
        if !op.call(&[value], &mut key) {
            return None;
        }
        keyed.push((key, value));
    }
    keyed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::with_capacity(list.len());
    for (i, (_, value)) in keyed.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(value);
    }
    Some(out)
}

/// Registers the `batch_*` scalar functions on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("batch_apply", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(name), Some(list)) => apply_list(&name, &list, "|"),
            _ => None,
        })
    })?;
    db.create_scalar_function("batch_apply_sep", 3, flags(), |ctx| {
        Ok(
            match (text_arg(ctx, 0), text_arg(ctx, 1), text_arg(ctx, 2)) {
                (Some(name), Some(list), Some(sep)) => apply_list(&name, &list, &sep),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("batch_apply_args", 3, flags(), |ctx| {
        Ok(
            match (text_arg(ctx, 0), text_arg(ctx, 1), text_arg(ctx, 2)) {
                (Some(name), Some(list), Some(args)) => apply_args(&name, &list, &args),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("batch_zip_apply", 3, flags(), |ctx| {
        Ok(
            match (text_arg(ctx, 0), text_arg(ctx, 1), text_arg(ctx, 2)) {
                (Some(name), Some(a), Some(b)) => zip_apply(&name, &a, &b),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("batch_sort_by", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(name), Some(list)) => Op::from_name(&name)
                .filter(|op| op.arity() == 1)
                .and_then(|op| sort_by_op(op, &list)),
            _ => None,
        })
    })?;
    db.create_scalar_function("batch_count", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(name), Some(list)) => count_list(&name, &list, "|"),
            _ => None,
        })
    })?;
    db.create_scalar_function("batch_map_json", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(name), Some(doc)) => map_json(&name, &doc),
            _ => None,
        })
    })?;
    db.create_scalar_function("batch_map_object", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), text_arg(ctx, 1)) {
            (Some(name), Some(doc)) => map_json_object(&name, &doc),
            _ => None,
        })
    })?;
    db.create_scalar_function("batch_median", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|list| median_list(&list)))
    })?;
    db.create_scalar_function("batch_percentile", 2, flags(), |ctx| {
        let p = ctx.get::<Option<f64>>(1).ok().flatten();
        Ok(text_arg(ctx, 0).and_then(|list| percentile_list(&list, p)))
    })?;
    db.create_scalar_function("batch_stddev", 1, flags(), |ctx| {
        Ok(text_arg(ctx, 0).and_then(|list| stddev_list(&list)))
    })?;
    db.create_scalar_function("batch_supported", 0, flags(), |_ctx| {
        Ok(names_with_arity(1))
    })?;
    db.create_scalar_function("batch_ops", 0, flags(), |_ctx| {
        let mut out = String::new();
        for op in OPS {
            if !out.is_empty() {
                out.push('|');
            }
            out.push_str(op.name());
            out.push(':');
            out.push(match op.arity() {
                2 => '2',
                3 => '3',
                _ => '1',
            });
        }
        Ok(out)
    })?;
    Ok(())
}

/// Required TEXT argument; NULL or a non-text value yields `None`.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// The operation `name` if it is a one-argument function.
fn unary_op(name: &str) -> Option<Op> {
    match Op::from_name(name) {
        Some(op) if op.arity() == 1 => Some(op),
        _ => None,
    }
}

/// Names of the operations with `arity`, joined with `|`.
fn names_with_arity(arity: usize) -> String {
    let mut out = String::new();
    for op in OPS.iter().filter(|op| op.arity() == arity) {
        if !out.is_empty() {
            out.push('|');
        }
        out.push_str(op.name());
    }
    out
}

/// Applies the named one-argument function to one value.
///
/// `None` when `name` is not a one-argument function. Every listed function
/// is total on text, so a listed name always yields a result for a valid
/// string. Only the `supported_lists_every_name` test needs this form; the
/// entry points above write into their output buffer directly.
#[cfg(test)]
fn apply_one(name: &str, v: &str) -> Option<String> {
    let op = unary_op(name)?;
    let mut out = String::new();
    if op.call1(v, &mut out) {
        Some(out)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// List mapping
// ---------------------------------------------------------------------------

/// Splits `list` on `sep` and applies `name` to every element, joining the
/// results with `|`.
///
/// Fields follow `str::split` semantics: the empty string is one empty field,
/// so over N fields the output has N fields too (unless one is skipped).
/// Elements that cannot be converted are skipped; `batch_count` reports how
/// many did. `None` when the name is unknown, is not one-argument, or `sep`
/// is empty.
fn apply_list(name: &str, list: &str, sep: &str) -> Option<String> {
    if sep.is_empty() {
        return None;
    }
    let op = unary_op(name)?;
    let mut out = String::with_capacity(list.len().saturating_add(16));
    append_list(op, list, sep, &mut out);
    Some(out)
}

/// Appends every converted element of `list` to `out`, `|`-joined.
fn append_list(op: Op, list: &str, sep: &str, out: &mut String) {
    let mut first = true;
    for part in list.split(sep) {
        // Write the separator tentatively and roll it back together with any
        // partial result when the element does not convert.
        let mark = out.len();
        if !first {
            out.push('|');
        }
        if op.call1(part, out) {
            first = false;
        } else {
            out.truncate(mark);
        }
    }
}

/// Number of elements of `list` that `name` converts successfully.
///
/// Uses the same field semantics as [`apply_list`]: an empty list is one
/// empty field. Total operations count fields directly; anything else runs
/// into a reused scratch buffer. `None` for an unknown name, a non-unary name
/// or an empty separator.
fn count_list(name: &str, list: &str, sep: &str) -> Option<i64> {
    if sep.is_empty() {
        return None;
    }
    let op = unary_op(name)?;
    let n = if op.is_total() {
        list.split(sep).count()
    } else {
        let mut scratch = String::new();
        let mut n = 0usize;
        for part in list.split(sep) {
            scratch.clear();
            if op.call1(part, &mut scratch) {
                n += 1;
            }
        }
        n
    };
    i64::try_from(n).ok().or(Some(i64::MAX))
}

// ---------------------------------------------------------------------------
// Multi-argument mapping
// ---------------------------------------------------------------------------

/// Applies a binary function elementwise to two `|`-separated lists.
///
/// Pairs up to the shorter list, except that a one-element list is broadcast
/// over the other side (so `('pct', '1|2|3', '10')` is `10|20|30`). Elements
/// that cannot be converted are skipped. `None` when the name is unknown or
/// not binary.
fn zip_apply(name: &str, a: &str, b: &str) -> Option<String> {
    let op = Op::from_name(name)?;
    if op.arity() != 2 {
        return None;
    }
    let na = a.split('|').count();
    let nb = b.split('|').count();
    let mut out = String::with_capacity(a.len().max(b.len()).saturating_add(16));
    let mut first = true;
    if na == 1 && nb != 1 {
        if let Some(x) = a.split('|').next() {
            for y in b.split('|') {
                push_pair(op, x, y, &mut out, &mut first);
            }
        }
    } else if nb == 1 && na != 1 {
        if let Some(y) = b.split('|').next() {
            for x in a.split('|') {
                push_pair(op, x, y, &mut out, &mut first);
            }
        }
    } else {
        for (x, y) in a.split('|').zip(b.split('|')) {
            push_pair(op, x, y, &mut out, &mut first);
        }
    }
    Some(out)
}

/// Appends one converted pair to `out`, `|`-joined.
fn push_pair(op: Op, a: &str, b: &str, out: &mut String, first: &mut bool) {
    let mark = out.len();
    if !*first {
        out.push('|');
    }
    if op.call2(a, b, out) {
        *first = false;
    } else {
        out.truncate(mark);
    }
}

/// Applies `name` to every element of `list`, with constant extra arguments.
///
/// `args_doc` is a JSON array of scalars read like `batch_map_json` reads its
/// elements. The element being processed is always the first argument, so
/// `batch_apply_args('split_part', l, '["-", 2]')` calls
/// `split_part(x, '-', 2)`. An empty array is the plain unary form. `None`
/// when the name is unknown, the arity does not match, or `args_doc` is not a
/// JSON array of scalars.
fn apply_args(name: &str, list: &str, args_doc: &str) -> Option<String> {
    let op = Op::from_name(name)?;
    let extra = json_scalar_array(args_doc)?;
    if op.arity() != extra.len().checked_add(1)? {
        return None;
    }
    let mut out = String::with_capacity(list.len().saturating_add(16));
    // Reused for every element: one Vec for the whole batch.
    let mut args: Vec<&str> = Vec::with_capacity(op.arity());
    let mut first = true;
    for part in list.split('|') {
        args.clear();
        args.push(part);
        args.extend(extra.iter().map(String::as_str));
        let mark = out.len();
        if !first {
            out.push('|');
        }
        if op.call(&args, &mut out) {
            first = false;
        } else {
            out.truncate(mark);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// JSON mapping
// ---------------------------------------------------------------------------

/// Applies `name` to every element of a JSON array.
///
/// Elements are converted to text first: strings are decoded, numbers keep
/// their token text and `true`/`false`/`null` become their names. The result
/// is a JSON array of strings in the same order, with `null` for elements that
/// cannot be converted. `None` for an unknown non-unary name, malformed JSON
/// or an array containing objects or nested arrays.
///
/// The document is streamed: values and results go through two reused
/// buffers instead of a `Vec` of every element.
fn map_json(name: &str, doc: &str) -> Option<String> {
    let op = unary_op(name)?;
    let mut cur = JsonCursor::new(doc);
    cur.ws();
    if cur.take() != Some(b'[') {
        return None;
    }
    let mut out = String::with_capacity(doc.len().saturating_add(2));
    out.push('[');
    let mut value = String::new();
    let mut res = String::new();
    cur.ws();
    if cur.peek() == Some(b']') {
        cur.i += 1;
    } else {
        let mut first = true;
        loop {
            if !first {
                out.push(',');
            }
            first = false;
            cur.ws();
            value.clear();
            cur.value_into(&mut value)?;
            res.clear();
            if op.call1(&value, &mut res) {
                push_json_string(&mut out, &res);
            } else {
                out.push_str("null");
            }
            cur.ws();
            match cur.take()? {
                b',' => continue,
                b']' => break,
                _ => return None,
            }
        }
    }
    out.push(']');
    cur.ws();
    if cur.i == cur.b.len() {
        Some(out)
    } else {
        None
    }
}

/// Applies `name` to every value of a JSON object.
///
/// Keys are preserved (and re-escaped) in input order; values are read and
/// written exactly like [`map_json`] does for array elements, so the result
/// is an object whose values are all strings. `None` for an unknown non-unary
/// name, malformed JSON or a value that is an object or array.
fn map_json_object(name: &str, doc: &str) -> Option<String> {
    let op = unary_op(name)?;
    let mut cur = JsonCursor::new(doc);
    cur.ws();
    if cur.take() != Some(b'{') {
        return None;
    }
    let mut out = String::with_capacity(doc.len().saturating_add(2));
    out.push('{');
    let mut key = String::new();
    let mut value = String::new();
    let mut res = String::new();
    cur.ws();
    if cur.peek() == Some(b'}') {
        cur.i += 1;
    } else {
        let mut first = true;
        loop {
            cur.ws();
            key.clear();
            cur.string_into(&mut key)?;
            cur.ws();
            if cur.take() != Some(b':') {
                return None;
            }
            cur.ws();
            value.clear();
            cur.value_into(&mut value)?;
            if !first {
                out.push(',');
            }
            first = false;
            push_json_string(&mut out, &key);
            out.push(':');
            res.clear();
            if op.call1(&value, &mut res) {
                push_json_string(&mut out, &res);
            } else {
                out.push_str("null");
            }
            cur.ws();
            match cur.take()? {
                b',' => continue,
                b'}' => break,
                _ => return None,
            }
        }
    }
    out.push('}');
    cur.ws();
    if cur.i == cur.b.len() {
        Some(out)
    } else {
        None
    }
}

/// Appends `s` to `out` as a JSON string literal.
///
/// Plain runs are copied whole; only the characters JSON must escape are
/// handled one at a time.
fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    let mut start = 0usize;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        let escape: Option<&str> = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0x08 => Some("\\b"),
            0x0c => Some("\\f"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x00..=0x1f => None,
            _ => continue,
        };
        if start < i {
            if let Some(run) = s.get(start..i) {
                out.push_str(run);
            }
        }
        match escape {
            Some(e) => out.push_str(e),
            None => {
                out.push_str("\\u00");
                out.push(HEX_DIGITS[(b >> 4) as usize] as char);
                out.push(HEX_DIGITS[(b & 0x0f) as usize] as char);
            }
        }
        start = i + 1;
    }
    if let Some(tail) = s.get(start..) {
        out.push_str(tail);
    }
    out.push('"');
}

// ---------------------------------------------------------------------------
// Minimal JSON reader for scalar elements
// ---------------------------------------------------------------------------

/// Byte cursor over a JSON document that is already valid UTF-8.
struct JsonCursor<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> JsonCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            s,
            b: s.as_bytes(),
            i: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn take(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.i += 1;
        Some(c)
    }

    /// Skips RFC 8259 whitespace.
    fn ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    /// Consumes the literal `word`.
    fn lit(&mut self, word: &[u8]) -> Option<()> {
        let end = self.i.checked_add(word.len())?;
        if self.b.get(self.i..end)? == word {
            self.i = end;
            Some(())
        } else {
            None
        }
    }

    /// Consumes four hex digits.
    fn hex4(&mut self) -> Option<u16> {
        let end = self.i.checked_add(4)?;
        let chunk = self.b.get(self.i..end)?;
        let mut v = 0u16;
        for &c in chunk {
            v = (v << 4) | hex_digit(c)? as u16;
        }
        self.i = end;
        Some(v)
    }

    /// Decodes one escape sequence (the backslash was already consumed).
    fn escape_into(&mut self, out: &mut String) -> Option<()> {
        match self.take()? {
            b'"' => out.push('"'),
            b'\\' => out.push('\\'),
            b'/' => out.push('/'),
            b'b' => out.push('\u{8}'),
            b'f' => out.push('\u{c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let hi = self.hex4()?;
                let code = if (0xD800..=0xDBFF).contains(&hi) {
                    // A leading surrogate needs a trailing one.
                    if self.take() != Some(b'\\') || self.take() != Some(b'u') {
                        return None;
                    }
                    let lo = self.hex4()?;
                    if !(0xDC00..=0xDFFF).contains(&lo) {
                        return None;
                    }
                    0x1_0000 + ((hi as u32 - 0xD800) << 10) + (lo as u32 - 0xDC00)
                } else if (0xDC00..=0xDFFF).contains(&hi) {
                    return None;
                } else {
                    hi as u32
                };
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
        Some(())
    }

    /// Consumes a JSON string and appends its decoded value to `out`.
    ///
    /// Runs between escapes are copied as one slice, so plain text costs one
    /// `push_str` instead of one `push` per character.
    fn string_into(&mut self, out: &mut String) -> Option<()> {
        if self.take() != Some(b'"') {
            return None;
        }
        let mut start = self.i;
        loop {
            match self.b.get(self.i).copied()? {
                b'"' => {
                    out.push_str(self.s.get(start..self.i)?);
                    self.i += 1;
                    return Some(());
                }
                b'\\' => {
                    out.push_str(self.s.get(start..self.i)?);
                    self.i += 1;
                    self.escape_into(out)?;
                    start = self.i;
                }
                c if c < 0x20 => return None,
                _ => self.i += 1,
            }
        }
    }

    /// Consumes a JSON number and appends its token text to `out`.
    fn number_into(&mut self, out: &mut String) -> Option<()> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek()? {
            b'0' => self.i += 1,
            b'1'..=b'9' => {
                self.i += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        out.push_str(self.s.get(start..self.i)?);
        Some(())
    }

    /// Consumes one scalar value and appends its text form to `out`.
    fn value_into(&mut self, out: &mut String) -> Option<()> {
        match self.peek()? {
            b'"' => self.string_into(out),
            b't' => {
                self.lit(b"true")?;
                out.push_str("true");
                Some(())
            }
            b'f' => {
                self.lit(b"false")?;
                out.push_str("false");
                Some(())
            }
            b'n' => {
                self.lit(b"null")?;
                out.push_str("null");
                Some(())
            }
            b'-' | b'0'..=b'9' => self.number_into(out),
            _ => None,
        }
    }
}

/// One hex digit value.
fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Parses a JSON array of scalar values into their text forms.
///
/// Strings are decoded (including `\uXXXX` surrogate pairs), numbers keep
/// their token text and `true`/`false`/`null` become their literal names.
/// Nested arrays, objects and malformed documents yield `None`.
fn json_scalar_array(doc: &str) -> Option<Vec<String>> {
    let mut cur = JsonCursor::new(doc);
    cur.ws();
    if cur.take() != Some(b'[') {
        return None;
    }
    let mut out = Vec::new();
    cur.ws();
    if cur.peek() == Some(b']') {
        cur.i += 1;
    } else {
        loop {
            cur.ws();
            let mut v = String::new();
            cur.value_into(&mut v)?;
            out.push(v);
            cur.ws();
            match cur.take()? {
                b',' => continue,
                b']' => break,
                _ => return None,
            }
        }
    }
    cur.ws();
    if cur.i == cur.b.len() {
        Some(out)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Statistics over one list
// ---------------------------------------------------------------------------

/// Parses one list element as a number, rejecting NaN.
fn parse_number_strict(s: &str) -> Option<f64> {
    let x: f64 = s.trim().parse().ok()?;
    if x.is_nan() {
        None
    } else {
        Some(x)
    }
}

/// Orders `f64` exactly like `total_cmp` through an unsigned key.
fn sort_key(x: f64) -> u64 {
    let bits = x.to_bits();
    let mask = (((bits as i64) >> 63) as u64) | (1 << 63);
    bits ^ mask
}

/// Inverse of [`sort_key`].
fn from_sort_key(key: u64) -> f64 {
    let mask = (1u64 << 63) | (key >> 63).wrapping_sub(1);
    f64::from_bits(key ^ mask)
}

/// Every element of `list` as a sort key; `None` if one is not a number.
fn number_keys(list: &str) -> Option<Vec<u64>> {
    let n = list.split('|').count();
    let mut keys = Vec::with_capacity(n);
    for part in list.split('|') {
        keys.push(sort_key(parse_number_strict(part)?));
    }
    Some(keys)
}

/// Median of the values behind `v` (keys in `total_cmp` order): averages the
/// two middle values for an even count.
fn median_keys(v: &mut [u64]) -> Option<f64> {
    let n = v.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return Some(from_sort_key(v[0]));
    }
    if n == 2 {
        let (a, b) = if v[0] <= v[1] {
            (v[0], v[1])
        } else {
            (v[1], v[0])
        };
        let m = from_sort_key(a) / 2.0 + from_sort_key(b) / 2.0;
        return if m.is_nan() { None } else { Some(m) };
    }
    let half = n / 2;
    let _ = v.select_nth_unstable(half);
    let hi = v[half];
    let m = if n % 2 == 1 {
        from_sort_key(hi)
    } else {
        let lo = v[..half].iter().copied().max().unwrap_or(hi);
        // Halving each side avoids overflowing when both are huge.
        from_sort_key(lo) / 2.0 + from_sort_key(hi) / 2.0
    };
    if m.is_nan() {
        None
    } else {
        Some(m)
    }
}

/// Type-7 percentile of the values behind `v` (keys in `total_cmp` order)
/// for `p` in `0..=1`.
fn percentile_keys(v: &mut [u64], p: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    if v.len() == 1 {
        return Some(from_sort_key(v[0]));
    }
    let pos = p * (v.len() - 1) as f64;
    let max = v.len() - 1;
    // Clamp explicitly: a rounding error must never index past the end.
    let lo = (pos.floor() as usize).min(max);
    let hi = (pos.ceil() as usize).min(max);
    let out = if lo == hi {
        let _ = v.select_nth_unstable(hi);
        from_sort_key(v[hi])
    } else {
        let frac = pos - lo as f64;
        let (a, b) = if hi <= max - lo {
            let _ = v.select_nth_unstable(hi);
            let b = from_sort_key(v[hi]);
            let a = from_sort_key(v[..hi].iter().copied().max().unwrap_or(v[hi]));
            (a, b)
        } else {
            let _ = v.select_nth_unstable(lo);
            let a = from_sort_key(v[lo]);
            let b = from_sort_key(v[lo + 1..].iter().copied().min().unwrap_or(v[lo]));
            (a, b)
        };
        // Do not interpolate at the ends: inf * 0 would produce NaN.
        if frac == 0.0 || frac == 1.0 {
            b
        } else {
            a * (1.0 - frac) + b * frac
        }
    };
    if out.is_nan() {
        None
    } else {
        Some(out)
    }
}

/// Median of the numbers in `list` (same rules as the `median` aggregate).
fn median_list(list: &str) -> Option<f64> {
    let mut keys = number_keys(list)?;
    median_keys(&mut keys)
}

/// Type-7 percentile of the numbers in `list`.
///
/// `p` is in `0..=100` and is clamped; `None` or NaN means 50, matching the
/// `percentile` aggregate.
fn percentile_list(list: &str, p: Option<f64>) -> Option<f64> {
    let mut keys = number_keys(list)?;
    let p = match p {
        Some(v) if !v.is_nan() => v.clamp(0.0, 100.0),
        _ => 50.0,
    };
    percentile_keys(&mut keys, p / 100.0)
}

/// Sample standard deviation of the numbers in `list` (Welford, n-1).
///
/// One element has no sample deviation, so it yields `None` like the
/// `stddev` aggregate.
fn stddev_list(list: &str) -> Option<f64> {
    let mut n: u64 = 0;
    let mut mean = 0.0f64;
    let mut m2 = 0.0f64;
    for part in list.split('|') {
        let x = parse_number_strict(part)?;
        n += 1;
        let inv_n = 1.0 / n as f64;
        let delta = x - mean;
        mean += delta * inv_n;
        m2 += delta * (x - mean);
    }
    if n < 2 {
        return None;
    }
    let var = m2 / (n as f64 - 1.0);
    if var.is_finite() {
        Some(var.max(0.0).sqrt())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Numbers
// ---------------------------------------------------------------------------

/// Parses a text argument as an `f64`, rejecting NaN.
fn parse_f64(s: &str) -> Option<f64> {
    let x: f64 = s.trim().parse().ok()?;
    if x.is_nan() {
        None
    } else {
        Some(x)
    }
}

fn parse_i64(s: &str) -> Option<i64> {
    s.trim().parse().ok()
}

fn parse_usize(s: &str) -> Option<usize> {
    s.trim().parse().ok()
}

/// Appends the shortest round-trip text of `v` without a temporary string.
fn push_display<T: std::fmt::Display>(out: &mut String, v: T) {
    use std::fmt::Write as _;
    let _ = write!(out, "{v}");
}

fn pct_f64(part: f64, whole: f64) -> Option<f64> {
    if !part.is_finite() || !whole.is_finite() || whole == 0.0 {
        return None;
    }
    let r = part / whole * 100.0;
    if r.is_finite() {
        Some(r)
    } else {
        None
    }
}

fn safe_div_f64(a: f64, b: f64) -> Option<f64> {
    if !a.is_finite() || !b.is_finite() || b == 0.0 {
        return None;
    }
    let r = a / b;
    if r.is_finite() {
        Some(r)
    } else {
        None
    }
}

fn clamp_f64(x: f64, lo: f64, hi: f64) -> Option<f64> {
    if !x.is_finite() || !lo.is_finite() || !hi.is_finite() || lo > hi {
        return None;
    }
    Some(x.clamp(lo, hi))
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// GCD of `|a|` and `|b|`; `None` when the true GCD does not fit in `i64`.
fn gcd_i64(a: i64, b: i64) -> Option<i64> {
    i64::try_from(gcd_u64(a.unsigned_abs(), b.unsigned_abs())).ok()
}

/// LCM of `|a|` and `|b|`; `None` when it overflows `i64`.
fn lcm_i64(a: i64, b: i64) -> Option<i64> {
    let a = a.unsigned_abs();
    let b = b.unsigned_abs();
    if a == 0 || b == 0 {
        return Some(0);
    }
    let g = gcd_u64(a, b);
    let l = (a / g).checked_mul(b)?;
    i64::try_from(l).ok()
}

// ---------------------------------------------------------------------------
// Text transforms written straight into the output
// ---------------------------------------------------------------------------

/// Appends `v` lowercased (ASCII fast path, Unicode otherwise).
fn push_lower(out: &mut String, v: &str) {
    if v.is_ascii() {
        out.extend(v.bytes().map(|b| b.to_ascii_lowercase() as char));
    } else {
        out.extend(v.chars().flat_map(char::to_lowercase));
    }
}

/// Appends `v` uppercased (ASCII fast path, Unicode otherwise).
fn push_upper(out: &mut String, v: &str) {
    if v.is_ascii() {
        out.extend(v.bytes().map(|b| b.to_ascii_uppercase() as char));
    } else {
        out.extend(v.chars().flat_map(char::to_uppercase));
    }
}

// ---------------------------------------------------------------------------
// Hash and encoding helpers (std only, so this module needs no extra crates)
// ---------------------------------------------------------------------------

/// Lowercase hexadecimal digits.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Appends the lowercase hex encoding of `data` to `out`.
fn hex_encode_into(data: &[u8], out: &mut String) {
    out.reserve(data.len().saturating_mul(2));
    for &b in data {
        out.push(HEX_DIGITS[(b >> 4) as usize] as char);
        out.push(HEX_DIGITS[(b & 0x0f) as usize] as char);
    }
}

/// Appends `x` as 16 lowercase hex digits.
fn push_hex_u64(out: &mut String, x: u64) {
    for shift in (0..16).rev() {
        out.push(HEX_DIGITS[((x >> (shift * 4)) & 0xf) as usize] as char);
    }
}

/// Appends `x` as 8 lowercase hex digits.
fn push_hex_u32(out: &mut String, x: u32) {
    for shift in (0..8).rev() {
        out.push(HEX_DIGITS[((x >> (shift * 4)) & 0xf) as usize] as char);
    }
}

/// Standard base64 alphabet (RFC 4648 section 4).
const BASE64_DIGITS: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Appends the base64 encoding of `data` (with `=` padding) to `out`.
fn base64_encode_into(data: &[u8], out: &mut String) {
    out.reserve((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let Some(&b0) = chunk.first() else {
            continue;
        };
        let n = chunk.len();
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let triple = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(BASE64_DIGITS[(triple >> 18) as usize & 0x3f] as char);
        out.push(BASE64_DIGITS[(triple >> 12) as usize & 0x3f] as char);
        out.push(if n > 1 {
            BASE64_DIGITS[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if n > 2 {
            BASE64_DIGITS[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
}

/// FNV-1a 64-bit hash.
fn fnv1a_64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Nibble lookup table for the IEEE CRC-32 (reflected polynomial 0xEDB88320).
const CRC32_NIBBLE: [u32; 16] = [
    0x0000_0000,
    0x1db7_1064,
    0x3b6e_20c8,
    0x26d9_30ac,
    0x76dc_4190,
    0x6b6b_51f4,
    0x4db2_6158,
    0x5005_713c,
    0xedb8_8320,
    0xf00f_9344,
    0xd6d6_a3e8,
    0xcb61_b38c,
    0x9b64_c2b0,
    0x86d3_d2d4,
    0xa00a_e278,
    0xbdbd_f21c,
];

/// IEEE CRC-32 checksum.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        crc = (crc >> 4) ^ CRC32_NIBBLE[(crc & 0xf) as usize];
        crc = (crc >> 4) ^ CRC32_NIBBLE[(crc & 0xf) as usize];
    }
    !crc
}

/// SHA-256 round constants: first 32 bits of the fractional parts of the cube
/// roots of the first 64 primes.
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Compresses one 64-byte block into the state `h`.
fn sha256_block(h: &mut [u32; 8], w: &mut [u32; 64], block: &[u8]) {
    // Message schedule: the first 16 words are the block itself.
    for (slot, word) in w.iter_mut().zip(block.chunks_exact(4)) {
        if let [b0, b1, b2, b3] = word {
            *slot = u32::from_be_bytes([*b0, *b1, *b2, *b3]);
        }
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
        (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// Appends the SHA-256 digest of `data` as lowercase hex.
///
/// Complete blocks are compressed straight from the input; only the tail is
/// copied into a fixed stack buffer, so no `Vec` is allocated per element.
fn sha256_into(data: &[u8], out: &mut String) {
    // Initial hash values: first 32 bits of the fractional parts of the
    // square roots of the first 8 primes.
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut w = [0u32; 64];
    let mut blocks = data.chunks_exact(64);
    for block in &mut blocks {
        sha256_block(&mut h, &mut w, block);
    }
    let rem = blocks.remainder();
    // Pad to a multiple of 64 bytes: 0x80, zeros, then the bit length as a
    // 64-bit big-endian integer (one extra block when it does not fit).
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    if let Some(dst) = tail.get_mut(..rem.len()) {
        dst.copy_from_slice(rem);
    }
    if let Some(slot) = tail.get_mut(rem.len()) {
        *slot = 0x80;
    }
    let tail_len = if rem.len() < 56 { 64 } else { 128 };
    if let Some(slot) = tail.get_mut(tail_len - 8..tail_len) {
        slot.copy_from_slice(&bit_len.to_be_bytes());
    }
    if let Some(padded) = tail.get(..tail_len) {
        for block in padded.chunks_exact(64) {
            sha256_block(&mut h, &mut w, block);
        }
    }
    out.reserve(64);
    for word in h {
        for shift in (0..8).rev() {
            out.push(HEX_DIGITS[((word >> (shift * 4)) & 0xf) as usize] as char);
        }
    }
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

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn real(db: &Connection, sql: &str) -> rusqlite::Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn apply_maps_every_element_and_joins_with_pipes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT batch_apply('slugify', 'Hello World|Foo, Bar')")?.as_deref(),
            Some("hello-world|foo-bar")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('lower', 'ABC|DeF')")?.as_deref(),
            Some("abc|def")
        );
        // Empty fields keep their position in the output.
        assert_eq!(
            text(&db, "SELECT batch_apply('upper', 'a||b')")?.as_deref(),
            Some("A||B")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('upper', 'a|')")?.as_deref(),
            Some("A|")
        );
        // The empty string is one empty field, like `str::split`.
        assert_eq!(
            text(&db, "SELECT batch_apply('lower', '')")?.as_deref(),
            Some("")
        );
        // Unknown names, wrong arities and NULL arguments are invalid.
        assert_eq!(text(&db, "SELECT batch_apply('nope', 'a|b')")?, None);
        assert_eq!(text(&db, "SELECT batch_apply('levenshtein', 'a|b')")?, None);
        assert_eq!(text(&db, "SELECT batch_apply(NULL, 'a')")?, None);
        assert_eq!(text(&db, "SELECT batch_apply('lower', NULL)")?, None);
        Ok(())
    }

    #[test]
    fn apply_sep_takes_a_custom_separator() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT batch_apply_sep('reverse', 'ab,cd,ef', ',')")?.as_deref(),
            Some("ba|dc|fe")
        );
        // Multi-byte separators work too.
        assert_eq!(
            text(&db, "SELECT batch_apply_sep('upper', 'a、b', '、')")?.as_deref(),
            Some("A|B")
        );
        assert_eq!(
            text(
                &db,
                "SELECT batch_apply_sep('lower', 'X' || char(10) || 'Y', char(10))"
            )?
            .as_deref(),
            Some("x|y")
        );
        // An empty separator cannot be split on.
        assert_eq!(
            text(&db, "SELECT batch_apply_sep('lower', 'ab', '')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn apply_args_supplies_constant_arguments() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_apply_args('split_part', 'a-b-c|d-e-f', '["-", 2]')"#
            )?
            .as_deref(),
            Some("b|e")
        );
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_apply_args('pad_left', 'a|bb', '[5, "0"]')"#
            )?
            .as_deref(),
            Some("0000a|000bb")
        );
        assert_eq!(
            text(
                &db,
                "SELECT batch_apply_args('clamp', '5|-3|12', '[0, 10]')"
            )?
            .as_deref(),
            Some("5|0|10")
        );
        // No extra arguments means the plain unary form.
        assert_eq!(
            text(&db, "SELECT batch_apply_args('lower', 'AB|Cd', '[]')")?.as_deref(),
            Some("ab|cd")
        );
        // Wrong arity, an unknown name or malformed argument JSON is invalid.
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_apply_args('split_part', 'a-b', '["-"]')"#
            )?,
            None
        );
        assert_eq!(
            text(&db, "SELECT batch_apply_args('lower', 'a', '[1]')")?,
            None
        );
        assert_eq!(
            text(&db, "SELECT batch_apply_args('lower', 'a', '{')")?,
            None
        );
        assert_eq!(
            text(&db, r#"SELECT batch_apply_args('nope', 'a', '[]')"#)?,
            None
        );
        Ok(())
    }

    #[test]
    fn zip_apply_pairs_and_broadcasts() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                "SELECT batch_zip_apply('levenshtein', 'kitten|sitting', 'sitting|kitten')"
            )?
            .as_deref(),
            Some("3|3")
        );
        // A single element broadcasts over the other side.
        assert_eq!(
            text(
                &db,
                "SELECT batch_zip_apply('levenshtein', 'abc', 'abc|abd|xyz')"
            )?
            .as_deref(),
            Some("0|1|3")
        );
        assert_eq!(
            text(
                &db,
                "SELECT batch_zip_apply('starts_with_ci', 'FooBar|baz', 'foo|B')"
            )?
            .as_deref(),
            Some("1|0")
        );
        assert_eq!(
            text(&db, "SELECT batch_zip_apply('pct', '1|2|3', '10')")?.as_deref(),
            Some("10|20|30")
        );
        assert_eq!(
            text(&db, "SELECT batch_zip_apply('gcd', '12|15', '8|5')")?.as_deref(),
            Some("4|5")
        );
        // Numeric failures are skipped.
        assert_eq!(
            text(&db, "SELECT batch_zip_apply('pct', '1|x', '2|0')")?.as_deref(),
            Some("50")
        );
        // Arity mismatches and unknown names are invalid.
        assert_eq!(
            text(&db, "SELECT batch_zip_apply('lower', 'a', 'b')")?,
            None
        );
        assert_eq!(text(&db, "SELECT batch_zip_apply('nope', 'a', 'b')")?, None);
        Ok(())
    }

    #[test]
    fn regex_match_runs_per_element() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_apply_args('regex_match', 'abc|123|a1', '["^[a-z]+$"]')"#
            )?
            .as_deref(),
            Some("1|0|0")
        );
        assert_eq!(
            text(
                &db,
                "SELECT batch_zip_apply('regex_match', 'abc|123', '^[a-z]+$|^[a-z]+$')"
            )?
            .as_deref(),
            Some("1|0")
        );
        // An invalid pattern is skipped like any other failed conversion.
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_apply_args('regex_match', 'abc', '["("]')"#
            )?
            .as_deref(),
            Some("")
        );
        Ok(())
    }

    #[test]
    fn count_reports_converted_elements() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT batch_count('slugify', 'a|b|c')")?, Some(3));
        assert_eq!(int(&db, "SELECT batch_count('slugify', 'a||c')")?, Some(3));
        // An empty list is one empty field.
        assert_eq!(int(&db, "SELECT batch_count('slugify', '')")?, Some(1));
        assert_eq!(int(&db, "SELECT batch_count('nope', 'a|b')")?, None);
        assert_eq!(int(&db, "SELECT batch_count('levenshtein', 'a|b')")?, None);
        assert_eq!(int(&db, "SELECT batch_count('lower', NULL)")?, None);
        Ok(())
    }

    #[test]
    fn map_json_applies_to_every_array_element() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, r#"SELECT batch_map_json('upper', '["ab","cd"]')"#)?.as_deref(),
            Some(r#"["AB","CD"]"#)
        );
        // Scalars are stringified and string escapes round-trip.
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_map_json('lower', '["A\"B", 7, true, null]')"#
            )?
            .as_deref(),
            Some(r#"["a\"b","7","true","null"]"#)
        );
        assert_eq!(
            text(&db, "SELECT batch_map_json('lower', '[]')")?.as_deref(),
            Some("[]")
        );
        // Nested containers and malformed documents are invalid.
        assert_eq!(
            text(&db, r#"SELECT batch_map_json('lower', '[["x"]]')"#)?,
            None
        );
        assert_eq!(text(&db, "SELECT batch_map_json('lower', '[1,]')")?, None);
        assert_eq!(text(&db, "SELECT batch_map_json('lower', '{}')")?, None);
        Ok(())
    }

    #[test]
    fn map_object_transforms_values_and_keeps_keys() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(
                &db,
                r#"SELECT batch_map_object('upper', '{"a":"x","b":1}')"#
            )?
            .as_deref(),
            Some(r#"{"a":"X","b":"1"}"#)
        );
        assert_eq!(
            text(&db, "SELECT batch_map_object('lower', '{}')")?.as_deref(),
            Some("{}")
        );
        assert_eq!(
            text(&db, r#"SELECT batch_map_object('lower', '{"k":"A\"B"}')"#)?.as_deref(),
            Some(r#"{"k":"a\"b"}"#)
        );
        // Non-scalar values and malformed documents are invalid.
        assert_eq!(
            text(&db, r#"SELECT batch_map_object('lower', '{"k":[1]}')"#)?,
            None
        );
        assert_eq!(text(&db, "SELECT batch_map_object('lower', '[]')")?, None);
        assert_eq!(
            text(&db, r#"SELECT batch_map_object('lower', '{"k":1,}')"#)?,
            None
        );
        Ok(())
    }

    #[test]
    fn list_statistics_match_the_aggregates() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(real(&db, "SELECT batch_median('3|1|2')")?, Some(2.0));
        assert_eq!(real(&db, "SELECT batch_median('1|2|3|4')")?, Some(2.5));
        assert_eq!(
            real(&db, "SELECT batch_percentile('0|10|20|30', 25)")?,
            Some(7.5)
        );
        // p is clamped, and NULL means 50.
        assert_eq!(
            real(&db, "SELECT batch_percentile('0|10', 150)")?,
            Some(10.0)
        );
        assert_eq!(
            real(&db, "SELECT batch_percentile('0|10', NULL)")?,
            Some(5.0)
        );
        let sd = real(&db, "SELECT batch_stddev('1|2|3|4|5')")?.unwrap_or(f64::NAN);
        assert!((sd - 2.5f64.sqrt()).abs() < 1e-12);
        // One value has no sample deviation; bad lists are NULL.
        assert_eq!(real(&db, "SELECT batch_stddev('5')")?, None);
        assert_eq!(real(&db, "SELECT batch_median('1|x|3')")?, None);
        assert_eq!(real(&db, "SELECT batch_median('')")?, None);
        Ok(())
    }

    #[test]
    fn extra_unary_transforms() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT batch_apply('trim', '  a b  ')")?.as_deref(),
            Some("a b")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('ltrim', ' x | y')")?.as_deref(),
            Some("x | y")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('rtrim', ' x | y ')")?.as_deref(),
            Some(" x | y")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('char_count', 'abc|日本')")?.as_deref(),
            Some("3|2")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('byte_len', 'abc|日本')")?.as_deref(),
            Some("3|6")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('capitalize', 'hello WORLD|ÉCOLE')")?.as_deref(),
            Some("Hello WORLD|ÉCOLE")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('swap_case', 'aBc|Дом')")?.as_deref(),
            Some("AbC|дОМ")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('fnv1a_64', 'a')")?.as_deref(),
            Some("af63dc4c8601ec8c")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('crc32', 'abc')")?.as_deref(),
            Some("352441c2")
        );
        Ok(())
    }

    #[test]
    fn hashes_and_encodings_match_known_vectors() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT batch_apply('sha256', 'abc')")?.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('sha256', '')")?.as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        // Exactly one block of padding, and a length that needs two.
        assert_eq!(
            text(&db, "SELECT batch_apply('sha256', 'abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq')")?.as_deref(),
            Some("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('sha256', 'abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu')")?.as_deref(),
            Some("cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('base64_encode', 'hello')")?.as_deref(),
            Some("aGVsbG8=")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('base64_encode', 'ab')")?.as_deref(),
            Some("YWI=")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('hex_encode', 'abc')")?.as_deref(),
            Some("616263")
        );
        Ok(())
    }

    #[test]
    fn text_helpers_are_reused() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT batch_apply('snake_case', 'Hello, World!')")?.as_deref(),
            Some("hello_world")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('word_count', 'one two  three')")?.as_deref(),
            Some("3")
        );
        assert_eq!(
            text(&db, "SELECT batch_apply('strip_html', '<b>hi</b>')")?.as_deref(),
            Some("hi")
        );
        Ok(())
    }

    #[test]
    fn supported_lists_every_name() -> rusqlite::Result<()> {
        let db = setup()?;
        let listed = text(&db, "SELECT batch_supported()")?;
        let expected = names_with_arity(1);
        assert_eq!(listed.as_deref(), Some(expected.as_str()));
        for op in OPS.iter().copied().filter(|op| op.arity() == 1) {
            assert!(
                apply_one(op.name(), "Hello World").is_some(),
                "batch_supported lists {} but the dispatcher does not handle it",
                op.name()
            );
        }
        assert!(apply_one("not_a_function", "x").is_none());
        // Names are unique across arities.
        for (i, a) in OPS.iter().enumerate() {
            for b in &OPS[i + 1..] {
                assert_ne!(a.name(), b.name());
            }
        }
        Ok(())
    }

    #[test]
    fn ops_reports_every_name_and_arity() -> rusqlite::Result<()> {
        let db = setup()?;
        let listed = text(&db, "SELECT batch_ops()")?.unwrap_or_default();
        for op in OPS {
            assert!(
                listed.contains(&format!("{}:{}", op.name(), op.arity())),
                "batch_ops misses {}",
                op.name()
            );
        }
        Ok(())
    }
}
