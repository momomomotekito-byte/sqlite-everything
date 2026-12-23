//! SQL statement inspection helpers built on a small tokenizer.
//!
//! This module is not a complete SQL parser: it is a lightweight,
//! tokenizer-based heuristic. `sp_tokenize` splits the input into words,
//! quoted fragments, operators, punctuation and parameters while respecting
//! SQLite string literals ('...'), quoted identifiers ("...", `...`, [...]),
//! line comments (--) and block comments (/* ... */), so text inside those
//! fragments never leaks into the results. Every function below works on that
//! token stream and gives a best-effort answer for well-formed statements.
//!
//! Tokens borrow slices of the input SQL instead of owning strings, so one
//! tokenization allocates only the token vector itself.

use std::borrow::Cow;

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("sql2_select_columns", 1, flags(), |ctx| {
        Ok(sql2_select_columns(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_where_columns", 1, flags(), |ctx| {
        Ok(sql2_where_columns(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_param_names", 1, flags(), |ctx| {
        Ok(sql2_param_names(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_is_select", 1, flags(), |ctx| {
        Ok(sql2_is_select(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_is_dml", 1, flags(), |ctx| {
        Ok(sql2_is_dml(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_has_returning", 1, flags(), |ctx| {
        Ok(sql2_has_returning(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_insert_table", 1, flags(), |ctx| {
        Ok(sql2_insert_table(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_update_table", 1, flags(), |ctx| {
        Ok(sql2_update_table(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_join_tables", 1, flags(), |ctx| {
        Ok(sql2_join_tables(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_limit_value", 1, flags(), |ctx| {
        Ok(sql2_limit_value(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql2_statement_kinds", 1, flags(), |ctx| {
        Ok(sql2_statement_kinds(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Returns the expressions of the outermost SELECT list, joined with `|`.
///
/// `AS` aliases are removed and the expressions are normalized to single
/// spaces. Quoted identifiers lose their quotes, string literals keep them,
/// and `*` (also `t.*`) is kept as written. With `WITH`, the main SELECT after
/// the CTE definitions is used; a compound SELECT reports only its first arm.
pub fn sql2_select_columns(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    let (sel, depth) = match sp_first_select(&toks) {
        Some(found) => found,
        None => return String::new(),
    };
    // Byte ranges of the SELECT-list items inside `toks`, so no per-item
    // token vectors are allocated.
    let mut items: Vec<(usize, usize)> = Vec::with_capacity(8);
    let mut start = sel + 1;
    let mut d = depth;
    let mut j = start;
    while j < toks.len() {
        match toks[j] {
            SpTok::Punct('(') => d += 1,
            SpTok::Punct(')') => {
                if d == depth {
                    break;
                }
                d -= 1;
            }
            SpTok::Punct(';') if d == depth => break,
            SpTok::Punct(',') if d == depth => {
                items.push((start, j));
                start = j + 1;
            }
            SpTok::Word(word) if d == depth => {
                if SP_SELECT_BOUNDARY
                    .iter()
                    .any(|kw| kw.eq_ignore_ascii_case(word))
                {
                    break;
                }
            }
            _ => {}
        }
        j += 1;
    }
    items.push((start, j));

    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for (idx, &(start, end)) in items.iter().enumerate() {
        let item = &toks[start..end];
        let mut from = 0usize;
        if idx == 0 {
            if let Some(SpTok::Word(word)) = item.first() {
                if word.eq_ignore_ascii_case("DISTINCT") || word.eq_ignore_ascii_case("ALL") {
                    from = 1;
                }
            }
        }
        // Cut an explicit alias: only an AS at the item's own level counts,
        // so CAST(x AS type) is left intact.
        let mut cut = item.len();
        let mut level = 0i64;
        for (k, &tok) in item.iter().enumerate().skip(from) {
            match tok {
                SpTok::Punct('(') => level += 1,
                SpTok::Punct(')') => level -= 1,
                SpTok::Word(word) if level == 0 && word.eq_ignore_ascii_case("AS") => {
                    cut = k;
                    break;
                }
                _ => {}
            }
        }
        let text = sp_render(&item[from..cut]);
        if !text.is_empty() {
            out.push(text);
        }
    }
    out.join("|")
}

/// Returns the identifiers referenced in the WHERE clause, joined with `|`.
///
/// The clause ends at the next top-level keyword (GROUP BY, ORDER BY, LIMIT,
/// UNION, ...) or at the end of the statement. Keywords, numbers, string
/// literals, parameters and function names are skipped, as are subquery table
/// names (`FROM t`), aliases (`AS x`) and collation names (`COLLATE x`).
/// Dotted references stay qualified (`t.col`) and duplicates are dropped.
pub fn sql2_where_columns(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    let (start, depth) = match sp_first_keyword_at_depth(&toks, "WHERE") {
        Some(found) => found,
        None => return String::new(),
    };
    let mut names: Vec<String> = Vec::with_capacity(8);
    let mut d = depth;
    let mut j = start + 1;
    while j < toks.len() {
        match toks[j] {
            SpTok::Punct('(') => {
                d += 1;
                j += 1;
                continue;
            }
            SpTok::Punct(')') => {
                if d == depth {
                    break;
                }
                d -= 1;
                j += 1;
                continue;
            }
            SpTok::Punct(';') if d == depth => break,
            SpTok::Word(word) if d == depth => {
                if SP_WHERE_STOP.iter().any(|kw| kw.eq_ignore_ascii_case(word)) {
                    break;
                }
            }
            _ => {}
        }
        if let Some((name, next)) = sp_ident_path(&toks, j) {
            sp_push_unique(&mut names, &name);
            j = next;
        } else {
            j += 1;
        }
    }
    names.join("|")
}

/// Lists the parameter placeholders (`?`, `?NNN`, `:name`, `@name`, `$name`)
/// in order of appearance, joined with `|`, with duplicates removed.
pub fn sql2_param_names(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    let mut names: Vec<String> = Vec::with_capacity(4);
    for tok in &toks {
        if let SpTok::Param(name) = tok {
            sp_push_unique(&mut names, name);
        }
    }
    names.join("|")
}

/// Returns 1 when the statement is a SELECT (also `WITH ... SELECT`,
/// `EXPLAIN SELECT` or a parenthesized SELECT), 0 otherwise.
pub fn sql2_is_select(sql: &str) -> i64 {
    let toks = sp_tokenize(sql);
    sp_main_verb(&toks).map_or(false, |verb| verb.eq_ignore_ascii_case("SELECT")) as i64
}

/// Returns 1 for INSERT, UPDATE and DELETE statements (also `WITH ... INSERT`
/// and similar), 0 otherwise.
pub fn sql2_is_dml(sql: &str) -> i64 {
    let toks = sp_tokenize(sql);
    match sp_main_verb(&toks) {
        Some(verb) => {
            (verb.eq_ignore_ascii_case("INSERT")
                || verb.eq_ignore_ascii_case("UPDATE")
                || verb.eq_ignore_ascii_case("DELETE")) as i64
        }
        None => 0,
    }
}

/// Returns 1 when the statement mentions a RETURNING clause, 0 otherwise.
pub fn sql2_has_returning(sql: &str) -> i64 {
    let toks = sp_tokenize(sql);
    toks.iter().any(|tok| sp_word_is(Some(tok), "RETURNING")) as i64
}

/// Returns the table targeted by the first INSERT (`INSERT [OR ...] INTO t`),
/// schema-qualified and unquoted, or an empty string when there is none.
pub fn sql2_insert_table(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    for i in 0..toks.len() {
        if !sp_word_is(toks.get(i), "INSERT") {
            continue;
        }
        let mut j = i + 1;
        if sp_word_is(toks.get(j), "OR") {
            j += 2;
        }
        if sp_word_is(toks.get(j), "INTO") {
            j += 1;
        }
        if let Some((name, _)) = sp_table_ref(&toks, j) {
            return name;
        }
    }
    String::new()
}

/// Returns the table targeted by the first UPDATE (`UPDATE [OR ...] t`),
/// schema-qualified and unquoted, or an empty string when there is none.
///
/// The UPDATE of an upsert clause (`ON CONFLICT DO UPDATE SET ...`) names no
/// table and is skipped.
pub fn sql2_update_table(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    for i in 0..toks.len() {
        if !sp_word_is(toks.get(i), "UPDATE") {
            continue;
        }
        let mut j = i + 1;
        if sp_word_is(toks.get(j), "OR") {
            j += 2;
        }
        if let Some((name, _)) = sp_table_ref(&toks, j) {
            return name;
        }
    }
    String::new()
}

/// Returns the tables that follow explicit JOIN keywords (`JOIN t`,
/// `LEFT JOIN t`), joined with `|`, duplicates removed.
///
/// Comma-separated joins (`FROM a, b`) are not listed.
pub fn sql2_join_tables(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    let mut names: Vec<String> = Vec::with_capacity(4);
    let mut i = 0usize;
    while i < toks.len() {
        if sp_word_is(toks.get(i), "JOIN") {
            if let Some((name, next)) = sp_table_ref(&toks, i + 1) {
                sp_push_unique(&mut names, &name);
                i = next;
                continue;
            }
        }
        i += 1;
    }
    names.join("|")
}

/// Returns the numeric LIMIT value of the outermost LIMIT clause, or None
/// (SQL NULL) when the statement has no LIMIT or it is not a plain number.
///
/// A sign is honored, and in the `LIMIT offset, count` form the count (the
/// second number) is returned.
pub fn sql2_limit_value(sql: &str) -> Option<i64> {
    let toks = sp_tokenize(sql);
    let (pos, _) = sp_first_keyword_at_depth(&toks, "LIMIT")?;
    let mut j = pos + 1;
    let mut sign = 1i64;
    match toks.get(j).copied() {
        Some(SpTok::Op(op)) if op == "-" => {
            sign = -1;
            j += 1;
        }
        Some(SpTok::Op(op)) if op == "+" => j += 1,
        _ => {}
    }
    let word = match toks.get(j).copied() {
        Some(SpTok::Word(word)) => word,
        _ => return None,
    };
    let first = sp_parse_number(word)?.checked_mul(sign)?;
    if matches!(toks.get(j + 1), Some(SpTok::Punct(','))) {
        if let Some(SpTok::Word(next)) = toks.get(j + 2).copied() {
            if let Some(second) = sp_parse_number(next) {
                return Some(second);
            }
        }
    }
    Some(first)
}

/// Returns the leading verb of every statement, joined with `|`.
///
/// Statements are separated by top-level `;`, and empty or comment-only
/// statements are skipped. `WITH` and `EXPLAIN` prefixes are resolved like
/// [`sql2_is_select`], and every verb is uppercased.
pub fn sql2_statement_kinds(sql: &str) -> String {
    let toks = sp_tokenize(sql);
    let mut verbs: Vec<String> = Vec::with_capacity(4);
    let mut depth = 0i64;
    let mut start = 0usize;
    for i in 0..=toks.len() {
        let split = match toks.get(i) {
            Some(SpTok::Punct('(')) => {
                depth += 1;
                false
            }
            Some(SpTok::Punct(')')) => {
                depth = (depth - 1).max(0);
                false
            }
            Some(SpTok::Punct(';')) if depth == 0 => true,
            None => true,
            _ => false,
        };
        if split {
            if let Some(verb) = sp_main_verb(&toks[start..i]) {
                verbs.push(verb.to_ascii_uppercase());
            }
            start = i + 1;
        }
    }
    verbs.join("|")
}

/// A lexical token produced by `sp_tokenize`.
///
/// Every token borrows from the input SQL; only punctuation is stored
/// inline, so tokenizing performs no per-token string allocation.
#[derive(Clone, Copy, Debug)]
enum SpTok<'a> {
    Word(&'a str),
    Str(&'a str),
    Ident(&'a str),
    Op(&'a str),
    Punct(char),
    Param(&'a str),
}

fn sp_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn sp_op_char(c: char) -> bool {
    matches!(
        c,
        '=' | '<' | '>' | '!' | '|' | '+' | '-' | '*' | '/' | '%' | '&' | '~' | '^'
    )
}

/// Splits SQL into tokens, keeping quoted fragments and dropping comments.
fn sp_tokenize(sql: &str) -> Vec<SpTok<'_>> {
    // Roughly one token per three bytes for typical SQL; the vector grows
    // amortized for denser inputs.
    let mut toks: Vec<SpTok<'_>> = Vec::with_capacity(sql.len() / 3 + 4);
    let len = sql.len();
    let mut i = 0usize;
    while i < len {
        let c = match sql[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if c == '-' && sql[i..].starts_with("--") {
            i = match sql[i + 2..].find('\n') {
                Some(k) => i + 2 + k,
                None => len,
            };
        } else if c == '/' && sql[i..].starts_with("/*") {
            i = match sql[i + 2..].find("*/") {
                Some(k) => i + 2 + k + 2,
                None => len,
            };
        } else if c == '\'' || c == '"' || c == '`' {
            let (text, next) = sp_quoted(sql, i, c);
            if c == '\'' {
                toks.push(SpTok::Str(text));
            } else {
                toks.push(SpTok::Ident(text));
            }
            i = next;
        } else if c == '[' {
            let mut j = i + 1;
            while j < len {
                let n = match sql[j..].chars().next() {
                    Some(n) => n,
                    None => break,
                };
                j += n.len_utf8();
                if n == ']' {
                    break;
                }
            }
            toks.push(SpTok::Ident(&sql[i..j]));
            i = j;
        } else if c == '?' {
            let mut j = i + 1;
            while j < len && sql.as_bytes()[j].is_ascii_digit() {
                j += 1;
            }
            toks.push(SpTok::Param(&sql[i..j]));
            i = j;
        } else if (c == ':' || c == '@' || c == '$')
            && sql[i + c.len_utf8()..]
                .chars()
                .next()
                .map_or(false, sp_word_char)
        {
            let mut j = i + c.len_utf8();
            while j < len {
                let n = match sql[j..].chars().next() {
                    Some(n) => n,
                    None => break,
                };
                if !sp_word_char(n) {
                    break;
                }
                j += n.len_utf8();
            }
            toks.push(SpTok::Param(&sql[i..j]));
            i = j;
        } else if sp_word_char(c) {
            let mut j = i + c.len_utf8();
            while j < len {
                let n = match sql[j..].chars().next() {
                    Some(n) => n,
                    None => break,
                };
                if !sp_word_char(n) {
                    break;
                }
                j += n.len_utf8();
            }
            toks.push(SpTok::Word(&sql[i..j]));
            i = j;
        } else if sp_op_char(c) {
            let mut j = i + c.len_utf8();
            while j < len {
                let n = match sql[j..].chars().next() {
                    Some(n) => n,
                    None => break,
                };
                if !sp_op_char(n) {
                    break;
                }
                j += n.len_utf8();
            }
            toks.push(SpTok::Op(&sql[i..j]));
            i = j;
        } else {
            toks.push(SpTok::Punct(c));
            i += c.len_utf8();
        }
    }
    toks
}

/// Returns the quoted fragment starting at `start` (delimiters included,
/// doubled quotes kept) and the index just past it.
fn sp_quoted(sql: &str, start: usize, quote: char) -> (&str, usize) {
    let len = sql.len();
    let mut i = start + quote.len_utf8();
    while i < len {
        let c = match sql[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        i += c.len_utf8();
        if c == quote {
            if sql[i..].starts_with(quote) {
                i += quote.len_utf8();
            } else {
                break;
            }
        }
    }
    (&sql[start..i], i)
}

/// The text of a word token.
fn sp_word<'a>(tok: Option<&SpTok<'a>>) -> Option<&'a str> {
    match tok.copied() {
        Some(SpTok::Word(word)) => Some(word),
        _ => None,
    }
}

/// True when the token is a bare word equal to `keyword`, ignoring case.
fn sp_word_is(tok: Option<&SpTok<'_>>, keyword: &str) -> bool {
    matches!(tok, Some(SpTok::Word(word)) if word.eq_ignore_ascii_case(keyword))
}

/// Membership test of `word` in the sorted `SP_KEYWORDS` table.
///
/// The table is searched with a case-folding byte comparison, so no
/// uppercase copy of `word` is allocated.
fn sp_is_keyword(word: &str) -> bool {
    SP_KEYWORDS
        .binary_search_by(|kw| {
            let mut left = kw.bytes().map(|b| b.to_ascii_uppercase());
            let mut right = word.bytes().map(|b| b.to_ascii_uppercase());
            loop {
                match (left.next(), right.next()) {
                    (Some(a), Some(b)) if a == b => {}
                    (Some(a), Some(b)) => return a.cmp(&b),
                    (Some(_), None) => return std::cmp::Ordering::Greater,
                    (None, Some(_)) => return std::cmp::Ordering::Less,
                    (None, None) => return std::cmp::Ordering::Equal,
                }
            }
        })
        .is_ok()
}

/// A word that starts with a digit is treated as a numeric literal.
fn sp_is_number(word: &str) -> bool {
    word.chars().next().map_or(false, |c| c.is_ascii_digit())
}

fn sp_push_unique(names: &mut Vec<String>, name: &str) {
    if !name.is_empty() && !names.iter().any(|existing| existing.as_str() == name) {
        names.push(name.to_string());
    }
}

/// Removes the delimiters of a quoted identifier and undoubles the quote.
fn sp_unquote_ident(raw: &str) -> String {
    let mut chars = raw.chars();
    let open = match chars.next() {
        Some(c) => c,
        None => return String::new(),
    };
    let close = if open == '[' { ']' } else { open };
    let body = raw.strip_prefix(open).unwrap_or(raw);
    let body = body.strip_suffix(close).unwrap_or(body);
    if open == '[' {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len());
    let mut prev_open = false;
    for c in body.chars() {
        if c == open && prev_open {
            prev_open = false;
            continue;
        }
        out.push(c);
        prev_open = c == open;
    }
    out
}

/// Index and depth of the first SELECT: a SELECT at depth 0 wins, otherwise
/// the first nested one (e.g. for a fully parenthesized query).
fn sp_first_select(toks: &[SpTok<'_>]) -> Option<(usize, i64)> {
    let mut depth = 0i64;
    let mut fallback: Option<(usize, i64)> = None;
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            SpTok::Punct('(') => depth += 1,
            SpTok::Punct(')') => depth -= 1,
            SpTok::Word(word) if word.eq_ignore_ascii_case("SELECT") => {
                if depth == 0 {
                    return Some((i, depth));
                }
                if fallback.is_none() {
                    fallback = Some((i, depth));
                }
            }
            _ => {}
        }
    }
    fallback
}

/// Index and depth of the first `keyword`: a top-level occurrence wins,
/// otherwise the first nested one.
fn sp_first_keyword_at_depth(toks: &[SpTok<'_>], keyword: &str) -> Option<(usize, i64)> {
    let mut depth = 0i64;
    let mut fallback: Option<(usize, i64)> = None;
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            SpTok::Punct('(') => depth += 1,
            SpTok::Punct(')') => depth -= 1,
            SpTok::Word(word) if word.eq_ignore_ascii_case(keyword) => {
                if depth == 0 {
                    return Some((i, depth));
                }
                if fallback.is_none() {
                    fallback = Some((i, depth));
                }
            }
            _ => {}
        }
    }
    fallback
}

/// The main verb of the first statement, skipping EXPLAIN prefixes and the
/// CTE definitions of a WITH clause.
fn sp_main_verb<'a>(toks: &[SpTok<'a>]) -> Option<&'a str> {
    let mut i = 0usize;
    while matches!(
        toks.get(i),
        Some(SpTok::Punct('(')) | Some(SpTok::Punct(';'))
    ) {
        i += 1;
    }
    let first = sp_word(toks.get(i))?;
    if first.eq_ignore_ascii_case("EXPLAIN") {
        let mut j = i + 1;
        while matches!(
            sp_word(toks.get(j)),
            Some(w) if w.eq_ignore_ascii_case("QUERY") || w.eq_ignore_ascii_case("PLAN")
        ) {
            j += 1;
        }
        sp_main_verb(&toks[j..])
    } else if first.eq_ignore_ascii_case("WITH") {
        let mut depth = 0i64;
        for tok in &toks[i + 1..] {
            match *tok {
                SpTok::Punct('(') => depth += 1,
                SpTok::Punct(')') => depth -= 1,
                SpTok::Word(word) if depth == 0 => {
                    if ["SELECT", "INSERT", "UPDATE", "DELETE", "VALUES", "REPLACE"]
                        .iter()
                        .any(|kw| word.eq_ignore_ascii_case(kw))
                    {
                        return Some(word);
                    }
                }
                _ => {}
            }
        }
        None
    } else {
        Some(first)
    }
}

/// Reads a (possibly schema-qualified) table reference at `i` and returns its
/// dotted name plus the index just past it. Keyword words (SET, SELECT, ...)
/// are rejected so a stray word is not mistaken for a table.
fn sp_table_ref(toks: &[SpTok<'_>], i: usize) -> Option<(String, usize)> {
    let first = sp_table_part(toks.get(i)?)?;
    let mut name = String::with_capacity(first.len() + 8);
    name.push_str(&first);
    let mut j = i + 1;
    while matches!(toks.get(j), Some(SpTok::Punct('.'))) {
        match toks.get(j + 1).and_then(sp_table_part) {
            Some(part) => {
                name.push('.');
                name.push_str(&part);
                j += 2;
            }
            None => break,
        }
    }
    Some((name, j))
}

fn sp_table_part<'a>(tok: &SpTok<'a>) -> Option<Cow<'a, str>> {
    match *tok {
        SpTok::Word(word) if !sp_is_keyword(word) && !sp_is_number(word) => {
            Some(Cow::Borrowed(word))
        }
        SpTok::Ident(raw) => Some(Cow::Owned(sp_unquote_ident(raw))),
        _ => None,
    }
}

/// Reads an identifier path (`a`, `t.a`, `main.t.a`) at `i` when the token is
/// a plain identifier word worth collecting, returning it and the next index.
fn sp_ident_path(toks: &[SpTok<'_>], i: usize) -> Option<(String, usize)> {
    let word = sp_word(toks.get(i))?;
    if sp_is_keyword(word) || sp_is_number(word) {
        return None;
    }
    if matches!(toks.get(i + 1), Some(SpTok::Punct('('))) {
        return None;
    }
    // Blob literal prefix: X'AB'.
    if matches!(toks.get(i + 1), Some(SpTok::Str(_))) && word.eq_ignore_ascii_case("x") {
        return None;
    }
    if sp_after_table_keyword(toks, i)
        || sp_after_word(toks, i, "AS")
        || sp_after_word(toks, i, "COLLATE")
    {
        return None;
    }
    let mut name = String::with_capacity(word.len() + 8);
    name.push_str(word);
    let mut j = i + 1;
    while matches!(toks.get(j), Some(SpTok::Punct('.'))) {
        match toks.get(j + 1).copied() {
            Some(SpTok::Word(part)) => {
                name.push('.');
                name.push_str(part);
            }
            Some(SpTok::Ident(raw)) => {
                name.push('.');
                name.push_str(&sp_unquote_ident(raw));
            }
            _ => break,
        }
        j += 2;
    }
    if matches!(toks.get(j), Some(SpTok::Punct('('))) {
        return None; // function call such as foo.bar(x)
    }
    Some((name, j))
}

fn sp_after_table_keyword(toks: &[SpTok<'_>], i: usize) -> bool {
    i > 0
        && matches!(
            sp_word(toks.get(i - 1)),
            Some(w)
                if w.eq_ignore_ascii_case("FROM")
                    || w.eq_ignore_ascii_case("JOIN")
                    || w.eq_ignore_ascii_case("INTO")
                    || w.eq_ignore_ascii_case("UPDATE")
        )
}

fn sp_after_word(toks: &[SpTok<'_>], i: usize, keyword: &str) -> bool {
    i > 0 && sp_word_is(toks.get(i - 1), keyword)
}

/// Renders tokens as normalized SQL-ish text with single spaces.
fn sp_render(toks: &[SpTok<'_>]) -> String {
    let mut out = String::with_capacity(toks.len() * 4);
    let mut prev: Option<SpTok<'_>> = None;
    let mut prev_unary = false;
    for &tok in toks {
        let unary = matches!(tok, SpTok::Op(_))
            && (prev.is_none()
                || matches!(prev, Some(SpTok::Op(_)))
                || matches!(prev, Some(SpTok::Punct('(')))
                || matches!(prev, Some(SpTok::Punct(','))));
        let glue_before = match tok {
            SpTok::Punct(')') | SpTok::Punct(',') | SpTok::Punct('.') | SpTok::Punct(';') => true,
            SpTok::Punct('(') => match prev {
                // CAST( is written like a function call, unlike other
                // keyword-led parentheses such as IN ( or VALUES (.
                Some(SpTok::Word(word)) => {
                    !sp_is_keyword(word) || word.eq_ignore_ascii_case("CAST")
                }
                Some(SpTok::Punct('(')) | Some(SpTok::Punct('.')) | None => true,
                _ => false,
            },
            _ => prev_unary || matches!(prev, Some(SpTok::Punct('(')) | Some(SpTok::Punct('.'))),
        };
        if !out.is_empty() && !glue_before {
            out.push(' ');
        }
        match tok {
            SpTok::Word(text) | SpTok::Str(text) | SpTok::Op(text) | SpTok::Param(text) => {
                out.push_str(text)
            }
            SpTok::Ident(raw) => out.push_str(&sp_unquote_ident(raw)),
            SpTok::Punct(c) => out.push(c),
        }
        prev = Some(tok);
        prev_unary = unary;
    }
    out
}

/// Parses a numeric literal: decimal, hexadecimal (0x...) or a float that is
/// truncated, with `_` digit separators allowed.
fn sp_parse_number(word: &str) -> Option<i64> {
    // Only allocate when separators actually have to be removed.
    let cleaned: Cow<'_, str> = if word.contains('_') {
        Cow::Owned(word.chars().filter(|c| *c != '_').collect())
    } else {
        Cow::Borrowed(word)
    };
    if let Some(hex) = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok();
    }
    if cleaned.bytes().any(|b| b == b'.' || b == b'e' || b == b'E') {
        return cleaned.parse::<f64>().ok().map(|value| value as i64);
    }
    cleaned.parse::<i64>().ok()
}

/// Words that end the outermost SELECT list.
const SP_SELECT_BOUNDARY: &[&str] = &[
    "EXCEPT",
    "FROM",
    "GROUP",
    "HAVING",
    "INTERSECT",
    "INTO",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "RETURNING",
    "UNION",
    "VALUES",
    "WHERE",
    "WINDOW",
];

/// Words that end the WHERE clause.
const SP_WHERE_STOP: &[&str] = &[
    "EXCEPT",
    "GROUP",
    "HAVING",
    "INTERSECT",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "RETURNING",
    "UNION",
    "WINDOW",
];

/// SQL keywords recognized by the token-level heuristics.
///
/// Kept sorted: `sp_is_keyword` binary-searches it.
const SP_KEYWORDS: &[&str] = &[
    "ABORT",
    "ACTION",
    "ADD",
    "AFTER",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "AS",
    "ASC",
    "ATTACH",
    "AUTOINCREMENT",
    "BEFORE",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CURRENT",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "DATABASE",
    "DEFAULT",
    "DEFERRABLE",
    "DEFERRED",
    "DELETE",
    "DESC",
    "DETACH",
    "DISTINCT",
    "DO",
    "DROP",
    "EACH",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXCLUSIVE",
    "EXISTS",
    "EXPLAIN",
    "FAIL",
    "FALSE",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GENERATED",
    "GLOB",
    "GROUP",
    "GROUPS",
    "HAVING",
    "IF",
    "IGNORE",
    "IMMEDIATE",
    "IN",
    "INDEX",
    "INDEXED",
    "INITIALLY",
    "INNER",
    "INSERT",
    "INSTEAD",
    "INTERSECT",
    "INTO",
    "IS",
    "ISNULL",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MATERIALIZED",
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "NULLS",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OTHERS",
    "OUTER",
    "OVER",
    "PARTITION",
    "PLAN",
    "PRAGMA",
    "PRECEDING",
    "PRIMARY",
    "QUERY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "REPLACE",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TIES",
    "TO",
    "TRANSACTION",
    "TRIGGER",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "VIRTUAL",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text_value(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int_value(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn select_columns_returns_expressions() {
        assert_eq!(
            sql2_select_columns("select a, b as x, count(*) from t"),
            "a|b|count(*)"
        );
        assert_eq!(
            sql2_select_columns("select distinct a, t.* from t"),
            "a|t.*"
        );
        assert_eq!(
            sql2_select_columns("with c as (select z from t) select a, b from c"),
            "a|b"
        );
        assert_eq!(
            sql2_select_columns("select 'x, y' as s, f(a, b) from t"),
            "'x, y'|f(a, b)"
        );
        assert_eq!(sql2_select_columns("insert into t values (1)"), "");
        assert_eq!(
            sql2_select_columns("select cast(a as text) as x from t"),
            "cast(a as text)"
        );
    }

    #[test]
    fn where_columns_skips_keywords_and_table_names() {
        assert_eq!(
            sql2_where_columns("select * from t where a = 1 and b in (select c from u)"),
            "a|b|c"
        );
        assert_eq!(
            sql2_where_columns("select * from t where t.a = 'x' and lower(b) = 'y'"),
            "t.a|b"
        );
        assert_eq!(
            sql2_where_columns("select * from t where a = 1 order by b"),
            "a"
        );
        assert_eq!(sql2_where_columns("select 1"), "");
    }

    #[test]
    fn param_names_keep_order_and_dedupe() {
        assert_eq!(
            sql2_param_names("select ?1, :name, @x, $y, ?1, '?z' -- :c"),
            "?1|:name|@x|$y"
        );
        assert_eq!(sql2_param_names("select ?, ?"), "?");
        assert_eq!(sql2_param_names("select : from t"), "");
        assert_eq!(sql2_param_names("select a$b from t"), "");
    }

    #[test]
    fn statement_kind_detection() {
        assert_eq!(sql2_is_select("select 1"), 1);
        assert_eq!(
            sql2_is_select("  -- c\n with x as (select 1) select * from x"),
            1
        );
        assert_eq!(sql2_is_select("insert into t select 1"), 0);
        assert_eq!(sql2_is_select("explain query plan select 1"), 1);
        assert_eq!(sql2_is_dml("update t set a = 1"), 1);
        assert_eq!(sql2_is_dml("delete from t"), 1);
        assert_eq!(sql2_is_dml("insert into t values (1)"), 1);
        assert_eq!(sql2_is_dml("select 1"), 0);
        assert_eq!(
            sql2_has_returning("insert into t values (1) returning id"),
            1
        );
        assert_eq!(sql2_has_returning("select 'returning'"), 0);
        assert_eq!(sql2_has_returning("select 1 -- returning"), 0);
    }

    #[test]
    fn table_extraction() {
        assert_eq!(
            sql2_insert_table("insert into users (id) values (1)"),
            "users"
        );
        assert_eq!(
            sql2_insert_table("insert or replace into main.\"my table\" values (1)"),
            "main.my table"
        );
        assert_eq!(sql2_insert_table("select 1"), "");
        assert_eq!(
            sql2_update_table("update or ignore main.t set x = 1"),
            "main.t"
        );
        assert_eq!(
            sql2_update_table("insert into t values (1) on conflict do update set x = 1"),
            ""
        );
        assert_eq!(
            sql2_join_tables("select * from a join b on 1 left join c on 2, d"),
            "b|c"
        );
        assert_eq!(sql2_join_tables("select 1"), "");
    }

    #[test]
    fn limit_value_reads_outermost_number() {
        assert_eq!(sql2_limit_value("select * from t limit 10"), Some(10));
        assert_eq!(
            sql2_limit_value("select * from t limit 5 offset 2"),
            Some(5)
        );
        assert_eq!(
            sql2_limit_value("select * from (select 1 limit 3) limit 7"),
            Some(7)
        );
        assert_eq!(sql2_limit_value("select * from t limit -1"), Some(-1));
        assert_eq!(sql2_limit_value("select * from t limit 2, 8"), Some(8));
        assert_eq!(sql2_limit_value("select 1"), None);
        assert_eq!(sql2_limit_value("select * from t limit ?"), None);
    }

    #[test]
    fn quoted_identifiers_comments_and_multibyte() {
        assert_eq!(
            sql2_select_columns("select \"a\"\"b\", [c d], `e``f` from t"),
            "a\"b|c d|e`f"
        );
        assert_eq!(
            sql2_select_columns("select a /* c1 */, b -- c2\n from t"),
            "a|b"
        );
        assert_eq!(
            sql2_where_columns("select * from t where a = 1 -- b\n and c = 2"),
            "a|c"
        );
        assert_eq!(
            sql2_where_columns("select * from t where 名前 = 'x'"),
            "名前"
        );
        assert_eq!(
            sql2_where_columns("select * from t where t.\"列 名\" = 1"),
            "t.列 名"
        );
        assert_eq!(
            sql2_select_columns("select 名前, '日本 語' from t"),
            "名前|'日本 語'"
        );
    }

    #[test]
    fn empty_unterminated_and_multiple_statements() {
        assert_eq!(sql2_select_columns(""), "");
        assert_eq!(sql2_select_columns("select 'abc"), "'abc");
        assert_eq!(sql2_select_columns("select \"abc"), "abc");
        assert_eq!(sql2_param_names("select :name, @x"), ":name|@x");
        assert_eq!(sql2_select_columns("select a from t; select b from u"), "a");
        assert_eq!(sql2_is_select("select 1; insert into t values (1)"), 1);
        assert_eq!(sql2_is_select("insert into t values (1); select 1"), 0);
        assert_eq!(
            sql2_statement_kinds("select 1; insert into t values (1); update t set a = 1"),
            "SELECT|INSERT|UPDATE"
        );
        assert_eq!(sql2_statement_kinds(""), "");
        assert_eq!(sql2_statement_kinds(";; -- only\n"), "");
        assert_eq!(
            sql2_statement_kinds(
                "with x as (select 1) select * from x; explain query plan delete from t"
            ),
            "SELECT|DELETE"
        );
        assert_eq!(
            sql2_statement_kinds("select ';' as s; select 2"),
            "SELECT|SELECT"
        );
    }

    #[test]
    fn keyword_table_is_sorted_for_binary_search() {
        assert!(SP_KEYWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn functions_are_registered() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(&db, "SELECT sql2_select_columns('select a, b from t')")?,
            Some("a|b".into())
        );
        assert_eq!(
            text_value(&db, "SELECT sql2_join_tables('select * from a join b')")?,
            Some("b".into())
        );
        assert_eq!(
            int_value(&db, "SELECT sql2_limit_value('select * from t limit 4')")?,
            Some(4)
        );
        assert_eq!(int_value(&db, "SELECT sql2_limit_value('select 1')")?, None);
        assert_eq!(
            int_value(&db, "SELECT sql2_is_dml('delete from t')")?,
            Some(1)
        );
        assert_eq!(
            text_value(&db, "SELECT sql2_insert_table('insert into x values (1)')")?,
            Some("x".into())
        );
        assert_eq!(
            text_value(
                &db,
                "SELECT sql2_statement_kinds('select 1; insert into t values (1)')"
            )?,
            Some("SELECT|INSERT".into())
        );
        Ok(())
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        let inputs = [
            "",
            " ",
            "'",
            "\"",
            "`",
            "[",
            "/*",
            "--",
            ";;",
            "select",
            "select from",
            "with",
            "insert",
            "update",
            "join",
            "limit",
            "where",
            "select ?",
            "a.b.c",
            "select (",
            "select )",
            "insert into",
            "limit 1e",
            "? : @ $",
        ];
        for sql in inputs {
            let _ = sql2_select_columns(sql);
            let _ = sql2_where_columns(sql);
            let _ = sql2_param_names(sql);
            let _ = sql2_is_select(sql);
            let _ = sql2_is_dml(sql);
            let _ = sql2_has_returning(sql);
            let _ = sql2_insert_table(sql);
            let _ = sql2_update_table(sql);
            let _ = sql2_join_tables(sql);
            let _ = sql2_limit_value(sql);
            let _ = sql2_statement_kinds(sql);
        }
    }
}
