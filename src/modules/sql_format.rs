//! SQL text helpers: whitespace compaction, clause indentation, comment
//! stripping, keyword counting, identifier quoting, table-name extraction,
//! statement splitting, placeholder counting, CTE/alias listing and DDL
//! detection.
//!
//! Everything here is heuristic and built on a small scanner that understands
//! SQLite string literals ('...'), quoted identifiers ("...", `...`, [...])
//! and comments (-- and /* ... */), so text inside those fragments is kept
//! verbatim. Block comments do not nest, matching SQLite's tokenizer.

use crate::util::{flags, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("sql_compact", 1, flags(), |ctx| {
        Ok(sql_compact(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_indent", 1, flags(), |ctx| Ok(sql_indent(&s(ctx, 0)?)))?;
    db.create_scalar_function("sql_strip_comments", 1, flags(), |ctx| {
        Ok(sql_strip_comments(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_keyword_count", 1, flags(), |ctx| {
        Ok(sql_keyword_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_ident_quote", 1, flags(), |ctx| {
        Ok(sql_ident_quote(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_table_names", 1, flags(), |ctx| {
        Ok(sql_table_names(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_split_statements", 1, flags(), |ctx| {
        Ok(sql_split_statements(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_placeholder_count", 1, flags(), |ctx| {
        Ok(sql_placeholder_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_cte_names", 1, flags(), |ctx| {
        Ok(sql_cte_names(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_has_ddl", 1, flags(), |ctx| {
        Ok(sql_has_ddl(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sql_alias_list", 1, flags(), |ctx| {
        Ok(sql_alias_list(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Collapses every whitespace run outside quoted literals into one space.
///
/// Comments are treated as ordinary text here; only quoted fragments (string
/// literals and quoted identifiers) keep their internal whitespace.
pub fn sql_compact(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut pending_space = false;
    for (kind, text) in scan(sql) {
        if kind == Kind::Quoted {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push_str(text);
            continue;
        }
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x80 {
                if matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r') {
                    if !out.is_empty() {
                        pending_space = true;
                    }
                    i += 1;
                } else {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    // Copy the whole run of plain ASCII bytes at once.
                    let start = i;
                    i += 1;
                    while i < bytes.len()
                        && bytes[i] < 0x80
                        && !matches!(bytes[i], b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
                    {
                        i += 1;
                    }
                    out.push_str(&text[start..i]);
                }
            } else {
                let c = match text[i..].chars().next() {
                    Some(c) => c,
                    None => break,
                };
                if c.is_whitespace() {
                    if !out.is_empty() {
                        pending_space = true;
                    }
                } else {
                    if pending_space {
                        out.push(' ');
                        pending_space = false;
                    }
                    out.push(c);
                }
                i += c.len_utf8();
            }
        }
    }
    out
}

/// Removes `--` line comments and `/* ... */` block comments.
///
/// Quoted literals are preserved verbatim. A single space is inserted only
/// when removing a comment would otherwise fuse the surrounding tokens
/// (`a--x\nb` becomes `a b`, `'a'/*x*/'b'` becomes `'a' 'b'`); whitespace on
/// the far side of the removed comment is dropped in that case.
pub fn sql_strip_comments(sql: &str) -> String {
    let parts = scan(sql);
    let mut out = String::with_capacity(sql.len());
    // For every position, the index of the next non-comment fragment (or
    // parts.len()). Precomputed once so a run of comments is not rescanned
    // for each comment.
    let mut next_text: Vec<usize> = vec![parts.len(); parts.len() + 1];
    for idx in (0..parts.len()).rev() {
        next_text[idx] = if matches!(parts[idx].0, Kind::LineComment | Kind::BlockComment) {
            next_text[idx + 1]
        } else {
            idx
        };
    }
    // Set when a fused pair was separated by an inserted space: the next
    // fragment's own leading whitespace must not reintroduce a gap.
    let mut trim_next = false;
    // Last character written to `out` (avoids rescanning the whole output).
    let mut last: Option<char> = None;
    for idx in 0..parts.len() {
        let (kind, text) = parts[idx];
        match kind {
            Kind::LineComment | Kind::BlockComment => {
                let next = parts
                    .get(next_text[idx + 1])
                    .map(|part| part.1)
                    .unwrap_or("");
                if let Some(last_c) = last {
                    let first = next.chars().find(|c| !c.is_whitespace());
                    if !last_c.is_whitespace() {
                        if let Some(first) = first {
                            if separates_tokens(last_c) && separates_tokens(first) {
                                out.push(' ');
                                trim_next = true;
                                last = Some(' ');
                            }
                        }
                    }
                }
            }
            _ => {
                let piece = if trim_next {
                    trim_next = false;
                    text.trim_start()
                } else {
                    text
                };
                out.push_str(piece);
                if let Some(c) = piece.chars().last() {
                    last = Some(c);
                }
            }
        }
    }
    let len = out.trim_end().len();
    out.truncate(len);
    out
}

/// Formats SQL with one major clause per line.
///
/// A newline is inserted before SELECT, FROM, WHERE, JOIN (including variants
/// such as LEFT JOIN), ON, GROUP BY, ORDER BY, HAVING, LIMIT and UNION. Known
/// keywords are uppercased, and commas inside a SELECT list start an indented
/// continuation line.
pub fn sql_indent(sql: &str) -> String {
    let toks = tokenize(sql);
    let mut out = String::with_capacity(sql.len() + toks.len() + 16);
    let mut depth = 0i64;
    let mut select_depths: Vec<i64> = Vec::new();
    let mut prev: Option<&Tok> = None;
    let mut no_space = false;
    let mut i = 0usize;
    while i < toks.len() {
        match &toks[i] {
            Tok::LineComment(comment) => {
                push_space(&mut out);
                out.push_str(comment);
                out.push('\n');
                prev = Some(&toks[i]);
                no_space = false;
                i += 1;
                continue;
            }
            Tok::BlockComment(comment) => {
                push_space(&mut out);
                out.push_str(comment);
                prev = Some(&toks[i]);
                no_space = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        if let Some((kw, n)) = keyword_at(&toks, i) {
            match kw {
                Kw::Word(kw) => {
                    if is_major(kw) {
                        newline(&mut out);
                        if matches!(
                            kw,
                            "FROM"
                                | "WHERE"
                                | "GROUP BY"
                                | "HAVING"
                                | "ORDER BY"
                                | "LIMIT"
                                | "UNION"
                        ) && select_depths.last() == Some(&depth)
                        {
                            select_depths.pop();
                        }
                    } else {
                        push_space(&mut out);
                    }
                    if kw == "SELECT" {
                        select_depths.push(depth);
                    }
                    out.push_str(kw);
                }
                Kw::Join(span) => {
                    newline(&mut out);
                    for k in 0..span {
                        if k > 0 {
                            out.push(' ');
                        }
                        if let Tok::Word(word) = &toks[i + k] {
                            for c in word.chars() {
                                out.push(c.to_ascii_uppercase());
                            }
                        }
                    }
                }
            }
            prev = Some(&toks[i + n - 1]);
            no_space = false;
            i += n;
            continue;
        }
        match &toks[i] {
            Tok::Word(word) => {
                if !no_space {
                    push_space(&mut out);
                }
                out.push_str(word);
                no_space = false;
            }
            Tok::Str(text) | Tok::Ident(text) => {
                if !no_space {
                    push_space(&mut out);
                }
                out.push_str(text);
                no_space = false;
            }
            Tok::Op(op) => {
                let op: &str = op;
                let unary = (op == "-" || op == "+") && prev_allows_unary(prev);
                if !no_space {
                    push_space(&mut out);
                }
                out.push_str(op);
                no_space = unary;
            }
            Tok::Punct(c) => match c {
                ',' => {
                    out.push(',');
                    if select_depths.last() == Some(&depth) {
                        out.push('\n');
                        out.push_str("  ");
                        no_space = true;
                    } else {
                        no_space = false;
                    }
                }
                '(' => {
                    if space_before_open(prev) {
                        push_space(&mut out);
                    }
                    out.push('(');
                    depth += 1;
                    no_space = true;
                }
                ')' => {
                    out.push(')');
                    depth -= 1;
                    while select_depths.last().map_or(false, |d| *d > depth) {
                        select_depths.pop();
                    }
                    no_space = false;
                }
                '.' => {
                    out.push('.');
                    no_space = true;
                }
                ';' => {
                    out.push(';');
                    no_space = false;
                }
                ':' | '@' => {
                    if !no_space {
                        push_space(&mut out);
                    }
                    out.push(*c);
                    no_space = true;
                }
                _ => {
                    if !no_space {
                        push_space(&mut out);
                    }
                    out.push(*c);
                    no_space = false;
                }
            },
            Tok::LineComment(_) | Tok::BlockComment(_) => {}
        }
        prev = Some(&toks[i]);
        i += 1;
    }
    let len = out.trim_end().len();
    out.truncate(len);
    out
}

/// Counts occurrences of the major SQL keywords (the clauses that
/// [`sql_indent`] puts on their own line), ignoring quoted text and comments.
pub fn sql_keyword_count(sql: &str) -> i64 {
    let toks = tokenize(sql);
    let mut count = 0i64;
    let mut i = 0usize;
    while i < toks.len() {
        match keyword_at(&toks, i) {
            Some((kw, n)) => {
                let major = match kw {
                    Kw::Word(word) => is_major(word),
                    Kw::Join(_) => true,
                };
                if major {
                    count += 1;
                }
                i += n;
            }
            None => i += 1,
        }
    }
    count
}

/// Quotes `name` as an SQLite identifier, doubling embedded double quotes.
pub fn sql_ident_quote(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Extracts the table names that directly follow `FROM`, `JOIN`, `UPDATE` or
/// `INTO`, joined with `|`.
///
/// Quoted identifiers are unquoted, subqueries (`FROM (SELECT ...)`) are
/// skipped, schema-qualified names keep their dots (`main.users`), every table
/// of a comma-separated FROM list is collected (`FROM a, b`), and duplicates
/// are dropped while keeping first-occurrence order.
pub fn sql_table_names(sql: &str) -> String {
    let toks = tokenize(sql);
    let mut names: Vec<String> = Vec::new();
    let mut depth = 0i64;
    // One entry per active FROM clause: the parenthesis depth it started at.
    let mut from_depths: Vec<i64> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        match &toks[i] {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => {
                depth -= 1;
                while from_depths.last().map_or(false, |d| *d > depth) {
                    from_depths.pop();
                }
            }
            Tok::Punct(';') => from_depths.clear(),
            Tok::Punct(',') if from_depths.last() == Some(&depth) => {
                if let Some(j) = take_table_ref(&toks, i + 1, &mut names) {
                    i = j;
                    continue;
                }
            }
            Tok::Word(word) => {
                if word.eq_ignore_ascii_case("FROM") {
                    from_depths.push(depth);
                    if let Some(j) = take_table_ref(&toks, i + 1, &mut names) {
                        i = j;
                        continue;
                    }
                } else if word.eq_ignore_ascii_case("JOIN") || word.eq_ignore_ascii_case("INTO") {
                    if let Some(j) = take_table_ref(&toks, i + 1, &mut names) {
                        i = j;
                        continue;
                    }
                } else if word.eq_ignore_ascii_case("UPDATE") {
                    let mut j = i + 1;
                    // UPDATE OR REPLACE/ROLLBACK/ABORT/FAIL/IGNORE t
                    if matches!(toks.get(j), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("OR")) {
                        j += 2;
                    }
                    if let Some(k) = take_table_ref(&toks, j, &mut names) {
                        i = k;
                        continue;
                    }
                } else if from_depths.last() == Some(&depth)
                    && FROM_STOP.iter().any(|k| k.eq_ignore_ascii_case(word))
                {
                    from_depths.pop();
                }
            }
            _ => {}
        }
        i += 1;
    }
    names.join("|")
}

/// Splits SQL on top-level `;` and joins the statements with `|`.
///
/// Semicolons inside string literals, quoted identifiers and comments do not
/// split, empty and comment-only chunks are dropped, and each statement keeps
/// its original text (trimmed). Trigger bodies, which contain `;` between
/// `BEGIN` and `END`, are split too: this is a lexical splitter, not a parser.
pub fn sql_split_statements(sql: &str) -> String {
    let mut statements: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (kind, text) in scan(sql) {
        if kind != Kind::Code {
            cur.push_str(text);
            continue;
        }
        let mut rest = text;
        while let Some(pos) = rest.find(';') {
            cur.push_str(&rest[..pos]);
            rest = &rest[pos + 1..];
            flush_statement(&mut statements, &mut cur);
        }
        cur.push_str(rest);
    }
    flush_statement(&mut statements, &mut cur);
    statements.join("|")
}

/// Counts SQLite parameter placeholders (`?`, `?NNN`, `:name`, `@name`,
/// `$name`) outside literals and comments.
///
/// Occurrences are counted, not distinct parameter indexes, so `?1` twice
/// yields 2. A `$` inside an identifier (`a$b`) is not a placeholder.
pub fn sql_placeholder_count(sql: &str) -> i64 {
    let mut count = 0i64;
    for (kind, text) in scan(sql) {
        if kind != Kind::Code {
            continue;
        }
        let mut chars = text.chars().peekable();
        let mut prev: Option<char> = None;
        while let Some(c) = chars.next() {
            match c {
                '?' => {
                    count += 1;
                    while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                        let _ = chars.next();
                    }
                }
                ':' | '@' => {
                    if matches!(chars.peek(), Some(&n) if is_word_char(n)) {
                        count += 1;
                        while matches!(chars.peek(), Some(&n) if is_word_char(n)) {
                            let _ = chars.next();
                        }
                    }
                }
                '$' => {
                    let starts = prev.map_or(true, |p| !is_word_char(p));
                    if starts && matches!(chars.peek(), Some(&n) if is_word_char(n)) {
                        count += 1;
                        while matches!(chars.peek(), Some(&n) if is_word_char(n)) {
                            let _ = chars.next();
                        }
                    }
                }
                _ => {}
            }
            prev = Some(c);
        }
    }
    count
}

/// Lists the names defined by `WITH` clauses, joined with `|`.
///
/// Handles `WITH RECURSIVE`, column lists (`x(a, b)`), `AS MATERIALIZED` /
/// `AS NOT MATERIALIZED` and multiple CTEs; the bodies are skipped so nested
/// `WITH` clauses do not leak into the result.
pub fn sql_cte_names(sql: &str) -> String {
    let toks = tokenize(sql);
    let mut names: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        if !matches!(&toks[i], Tok::Word(word) if word.eq_ignore_ascii_case("WITH")) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if matches!(toks.get(j), Some(Tok::Word(word)) if word.eq_ignore_ascii_case("RECURSIVE")) {
            j += 1;
        }
        loop {
            let name = match toks.get(j).and_then(table_name) {
                Some(name) => name,
                None => break,
            };
            push_unique(&mut names, name);
            j += 1;
            // optional column list: name(a, b) AS (...)
            if matches!(toks.get(j), Some(Tok::Punct('('))) {
                j = match skip_parens(&toks, j) {
                    Some(k) => k,
                    None => break,
                };
            }
            if !matches!(toks.get(j), Some(Tok::Word(word)) if word.eq_ignore_ascii_case("AS")) {
                break;
            }
            j += 1;
            if matches!(toks.get(j), Some(Tok::Word(word)) if word.eq_ignore_ascii_case("NOT")) {
                j += 1;
            }
            if matches!(
                toks.get(j),
                Some(Tok::Word(word)) if word.eq_ignore_ascii_case("MATERIALIZED")
            ) {
                j += 1;
            }
            j = match skip_parens(&toks, j) {
                Some(k) => k,
                None => break,
            };
            if matches!(toks.get(j), Some(Tok::Punct(','))) {
                j += 1;
            } else {
                break;
            }
        }
        i = j.max(i + 1);
    }
    names.join("|")
}

/// Returns 1 when the SQL contains a DDL statement keyword, 0 otherwise.
///
/// Recognized: CREATE, ALTER, DROP, ATTACH, DETACH, REINDEX, VACUUM, ANALYZE
/// and TRUNCATE (other dialects). Keywords inside literals or comments are
/// ignored.
pub fn sql_has_ddl(sql: &str) -> i64 {
    const DDL: &[&str] = &[
        "ALTER", "ANALYZE", "ATTACH", "CREATE", "DETACH", "DROP", "REINDEX", "TRUNCATE", "VACUUM",
    ];
    let toks = tokenize(sql);
    let found = toks.iter().any(|tok| match word_upper(tok) {
        Some(kw) => DDL.contains(&kw.as_str()),
        None => false,
    });
    found as i64
}

/// Lists the explicit aliases declared with `AS`, joined with `|`.
///
/// `CAST(x AS type)` is skipped (the type is not an alias), as is `AS` before
/// a keyword (`CREATE VIEW v AS SELECT ...`) or a parenthesis (`x AS (...)`).
/// Quoted identifiers and string aliases (`AS 'x'`) are unquoted, and
/// duplicates are dropped.
pub fn sql_alias_list(sql: &str) -> String {
    let toks = tokenize(sql);
    let mut names: Vec<String> = Vec::new();
    let mut depth = 0i64;
    // Depths of the parentheses opened by CAST(, so its AS is not an alias.
    let mut cast_depths: Vec<i64> = Vec::new();
    for i in 0..toks.len() {
        match &toks[i] {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => {
                depth -= 1;
                while cast_depths.last().map_or(false, |d| *d > depth) {
                    cast_depths.pop();
                }
            }
            Tok::Word(word) => {
                if word.eq_ignore_ascii_case("CAST")
                    && matches!(toks.get(i + 1), Some(Tok::Punct('(')))
                {
                    cast_depths.push(depth + 1);
                } else if word.eq_ignore_ascii_case("AS") && cast_depths.is_empty() {
                    if let Some(alias) = toks.get(i + 1).and_then(alias_name) {
                        push_unique(&mut names, alias);
                    }
                }
            }
            _ => {}
        }
    }
    names.join("|")
}

/// Classification of a fragment returned by [`scan`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Quoted,
    LineComment,
    BlockComment,
}

/// Splits SQL into code, quoted and comment fragments.
///
/// Quoted fragments include their delimiters and are never split, so
/// whitespace, comment markers and quotes inside them stay intact.
fn scan(sql: &str) -> Vec<(Kind, &str)> {
    let bytes = sql.as_bytes();
    let mut parts: Vec<(Kind, &str)> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        // Every delimiter is ASCII, so byte positions are always char
        // boundaries where slices are taken: multibyte UTF-8 sequences are
        // simply skipped byte by byte.
        match bytes[i] {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                if start < i {
                    parts.push((Kind::Code, &sql[start..i]));
                }
                let end = match bytes[i..].iter().position(|&b| b == b'\n') {
                    Some(k) => i + k,
                    None => bytes.len(),
                };
                parts.push((Kind::LineComment, &sql[i..end]));
                i = end;
                start = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                if start < i {
                    parts.push((Kind::Code, &sql[start..i]));
                }
                let mut end = bytes.len();
                let mut j = i + 2;
                while j + 1 < bytes.len() {
                    if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                        end = j + 2;
                        break;
                    }
                    j += 1;
                }
                parts.push((Kind::BlockComment, &sql[i..end]));
                i = end;
                start = end;
            }
            b'\'' | b'"' | b'`' => {
                if start < i {
                    parts.push((Kind::Code, &sql[start..i]));
                }
                let end = quoted_end(sql, i, bytes[i] as char);
                parts.push((Kind::Quoted, &sql[i..end]));
                i = end;
                start = end;
            }
            b'[' => {
                if start < i {
                    parts.push((Kind::Code, &sql[start..i]));
                }
                let end = match bytes[i + 1..].iter().position(|&b| b == b']') {
                    Some(k) => i + 1 + k + 1,
                    None => bytes.len(),
                };
                parts.push((Kind::Quoted, &sql[i..end]));
                i = end;
                start = end;
            }
            _ => i += 1,
        }
    }
    if start < sql.len() {
        parts.push((Kind::Code, &sql[start..]));
    }
    parts
}

/// Returns the exclusive end offset of the quoted fragment starting at
/// `start`, honoring doubled-quote escapes (`''`, `""`, doubled backticks).
fn quoted_end(sql: &str, start: usize, quote: char) -> usize {
    let bytes = sql.as_bytes();
    // Callers only pass the ASCII quote characters ' " and `.
    let q = quote as u8;
    let mut i = start + quote.len_utf8();
    while i < bytes.len() {
        if bytes[i] == q {
            if bytes.get(i + 1) == Some(&q) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    sql.len()
}

/// A lexical token produced by [`tokenize`]. The payload borrows from the
/// input SQL so tokenizing does not allocate per token.
enum Tok<'a> {
    Word(&'a str),
    Str(&'a str),
    Ident(&'a str),
    Op(&'a str),
    Punct(char),
    LineComment(&'a str),
    BlockComment(&'a str),
}

/// Splits SQL into word, quoted, operator, punctuation and comment tokens.
fn tokenize(sql: &str) -> Vec<Tok<'_>> {
    let mut toks = Vec::new();
    for (kind, text) in scan(sql) {
        match kind {
            Kind::Code => tokenize_code(text, &mut toks),
            Kind::Quoted => match text.as_bytes().first().copied() {
                Some(b'"') | Some(b'`') | Some(b'[') => toks.push(Tok::Ident(text)),
                _ => toks.push(Tok::Str(text)),
            },
            Kind::LineComment => toks.push(Tok::LineComment(text)),
            Kind::BlockComment => toks.push(Tok::BlockComment(text)),
        }
    }
    toks
}

fn tokenize_code<'a>(code: &'a str, toks: &mut Vec<Tok<'a>>) {
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == 0x0b {
            i += 1;
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let next = bytes[i];
                if next.is_ascii_alphanumeric() || next == b'_' || next == b'$' {
                    i += 1;
                } else if next < 0x80 {
                    break;
                } else {
                    // Multibyte char: keep the original alphanumeric test.
                    match code[i..].chars().next() {
                        Some(c) if c.is_alphanumeric() => i += c.len_utf8(),
                        _ => break,
                    }
                }
            }
            toks.push(Tok::Word(&code[start..i]));
            continue;
        }
        if b < 0x80 {
            let c = b as char;
            if is_op_char(c) {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii() && is_op_char(bytes[i] as char) {
                    i += 1;
                }
                toks.push(Tok::Op(&code[start..i]));
            } else {
                toks.push(Tok::Punct(c));
                i += 1;
            }
            continue;
        }
        // Non-ASCII: decode one char and classify it like the char-based
        // tokenizer did (Unicode whitespace, letters, punctuation).
        let c = match code[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if c.is_alphanumeric() {
            let start = i;
            i += c.len_utf8();
            while i < bytes.len() {
                let next = bytes[i];
                if next.is_ascii_alphanumeric() || next == b'_' || next == b'$' {
                    i += 1;
                } else if next < 0x80 {
                    break;
                } else {
                    match code[i..].chars().next() {
                        Some(nc) if nc.is_alphanumeric() => i += nc.len_utf8(),
                        _ => break,
                    }
                }
            }
            toks.push(Tok::Word(&code[start..i]));
        } else {
            toks.push(Tok::Punct(c));
            i += c.len_utf8();
        }
    }
}

fn is_op_char(c: char) -> bool {
    matches!(
        c,
        '=' | '<' | '>' | '!' | '|' | '+' | '-' | '*' | '/' | '%' | '&' | '~' | '^'
    )
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Characters that can only be glued to another token by accident: when a
/// removed comment sat between two of them, a space must be re-inserted.
fn separates_tokens(c: char) -> bool {
    is_word_char(c) || matches!(c, '\'' | '"' | '`' | '[' | ']' | '?')
}

const JOIN_MODIFIERS: &[&str] = &[
    "NATURAL", "LEFT", "RIGHT", "FULL", "INNER", "OUTER", "CROSS",
];

/// Words that end a FROM clause's comma-separated table list.
const FROM_STOP: &[&str] = &[
    "EXCEPT",
    "GROUP",
    "HAVING",
    "INTERSECT",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "RETURNING",
    "SELECT",
    "SET",
    "UNION",
    "VALUES",
    "WHERE",
    "WINDOW",
];

/// SQL keywords recognized for uppercasing and counting.
///
/// Sorted by first byte (ordinal order): [`keyword_lookup`] relies on this to
/// narrow a lookup to the entries sharing the word's initial letter.
const KEYWORDS: &[&str] = &[
    "ALL",
    "AND",
    "AS",
    "ASC",
    "BETWEEN",
    "BY",
    "CASE",
    "CAST",
    "CHECK",
    "COLLATE",
    "CONFLICT",
    "CREATE",
    "CROSS",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "END",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "FALSE",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GLOB",
    "GROUP",
    "HAVING",
    "IF",
    "IGNORE",
    "IN",
    "INDEX",
    "INDEXED",
    "INNER",
    "INSERT",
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
    "NATURAL",
    "NO",
    "NOT",
    "NOTHING",
    "NOTNULL",
    "NULL",
    "OF",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRECEDING",
    "PRIMARY",
    "RAISE",
    "RANGE",
    "RECURSIVE",
    "REFERENCES",
    "REGEXP",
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
    "TO",
    "TRANSACTION",
    "TRUE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WITHOUT",
];

fn word_upper(tok: &Tok<'_>) -> Option<String> {
    match tok {
        Tok::Word(word) => Some(word.to_ascii_uppercase()),
        _ => None,
    }
}

fn is_keyword(word: &str) -> bool {
    keyword_lookup(word).is_some()
}

/// Case-insensitive lookup of a canonical uppercase keyword.
///
/// `KEYWORDS` is sorted by first byte, so the search is narrowed to the
/// entries sharing the word's initial letter before comparing.
fn keyword_lookup(word: &str) -> Option<&'static str> {
    let first = match word.as_bytes().first() {
        Some(&b) if b.is_ascii_alphabetic() => b.to_ascii_uppercase(),
        _ => return None,
    };
    let lo = KEYWORDS.partition_point(|k| k.as_bytes().first().map_or(false, |b| *b < first));
    KEYWORDS[lo..]
        .iter()
        .take_while(|k| k.as_bytes().first() == Some(&first))
        .find(|k| k.eq_ignore_ascii_case(word))
        .copied()
}

/// Result of [`keyword_at`]: a single-word keyword, or a multi-word JOIN
/// sequence spanning `Join(n)` tokens.
enum Kw {
    Word(&'static str),
    Join(usize),
}

/// Recognizes a keyword at `i`, combining multi-word forms such as
/// `GROUP BY` and `LEFT OUTER JOIN`.
///
/// Returns the normalized keyword and how many tokens it spans. Matching is
/// allocation-free: words are compared case-insensitively against the static
/// tables.
fn keyword_at(toks: &[Tok<'_>], i: usize) -> Option<(Kw, usize)> {
    let word = match toks.get(i)? {
        Tok::Word(word) => *word,
        _ => return None,
    };
    // Numbers, parameter names and non-ASCII identifiers are rejected
    // without touching the keyword table.
    let canon = keyword_lookup(word)?;
    if canon == "GROUP" || canon == "ORDER" {
        if matches!(toks.get(i + 1), Some(Tok::Word(next)) if next.eq_ignore_ascii_case("BY")) {
            let kw = if canon == "GROUP" {
                "GROUP BY"
            } else {
                "ORDER BY"
            };
            return Some((Kw::Word(kw), 2));
        }
        return Some((Kw::Word(canon), 1));
    }
    if JOIN_MODIFIERS.contains(&canon) {
        let mut j = i;
        while matches!(
            toks.get(j),
            Some(Tok::Word(w)) if JOIN_MODIFIERS.iter().any(|m| m.eq_ignore_ascii_case(w))
        ) {
            j += 1;
        }
        if matches!(toks.get(j), Some(Tok::Word(w)) if w.eq_ignore_ascii_case("JOIN")) {
            let span = j + 1 - i;
            return Some((Kw::Join(span), span));
        }
    }
    Some((Kw::Word(canon), 1))
}

/// Keywords that [`sql_indent`] puts on their own line.
fn is_major(kw: &str) -> bool {
    matches!(
        kw,
        "SELECT" | "FROM" | "WHERE" | "ON" | "GROUP BY" | "ORDER BY" | "HAVING" | "LIMIT" | "UNION"
    ) || kw.ends_with("JOIN")
}

fn table_name(tok: &Tok<'_>) -> Option<String> {
    match tok {
        Tok::Word(word) => Some((*word).to_string()),
        Tok::Ident(raw) => Some(unquote_ident(raw)),
        _ => None,
    }
}

/// Records the table reference starting at `i` (a possibly dotted name such
/// as `main.users`) and returns the index just past it.
fn take_table_ref(toks: &[Tok<'_>], i: usize, names: &mut Vec<String>) -> Option<usize> {
    let mut name = table_name(toks.get(i)?)?;
    let mut j = i + 1;
    while matches!(toks.get(j), Some(Tok::Punct('.'))) {
        match toks.get(j + 1).and_then(table_name) {
            Some(part) => {
                name.push('.');
                name.push_str(&part);
                j += 2;
            }
            None => break,
        }
    }
    push_unique(names, name);
    Some(j)
}

fn push_unique(names: &mut Vec<String>, name: String) {
    if !name.is_empty() && !names.contains(&name) {
        names.push(name);
    }
}

/// Returns the index just past the parenthesized group starting at `i`.
fn skip_parens(toks: &[Tok<'_>], i: usize) -> Option<usize> {
    if !matches!(toks.get(i), Some(Tok::Punct('('))) {
        return None;
    }
    let mut depth = 0i64;
    let mut j = i;
    while j < toks.len() {
        match &toks[j] {
            Tok::Punct('(') => depth += 1,
            Tok::Punct(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

/// Pushes the current statement (trimmed) unless it is empty or only comments.
fn flush_statement(statements: &mut Vec<String>, cur: &mut String) {
    let trimmed = cur.trim();
    if !trimmed.is_empty() && !sql_strip_comments(trimmed).trim().is_empty() {
        statements.push(trimmed.to_string());
    }
    cur.clear();
}

/// The name of an alias token: bare words (unless reserved), quoted
/// identifiers and string literals (`AS 'x'`).
fn alias_name(tok: &Tok<'_>) -> Option<String> {
    match tok {
        Tok::Word(word) => {
            if is_keyword(word) {
                None
            } else {
                Some((*word).to_string())
            }
        }
        Tok::Ident(raw) => Some(unquote_ident(raw)),
        Tok::Str(raw) => Some(unquote_str(raw)),
        _ => None,
    }
}

fn unquote_str(raw: &str) -> String {
    let body = raw.strip_prefix('\'').unwrap_or(raw);
    let body = body.strip_suffix('\'').unwrap_or(body);
    body.replace("''", "'")
}

/// Removes the delimiters of a quoted identifier and undoubles the quote.
fn unquote_ident(raw: &str) -> String {
    let open = match raw.chars().next() {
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

fn prev_allows_unary(prev: Option<&Tok<'_>>) -> bool {
    match prev {
        None => true,
        Some(Tok::Op(_))
        | Some(Tok::Punct('('))
        | Some(Tok::Punct(','))
        | Some(Tok::Punct(';')) => true,
        Some(Tok::Word(word)) => is_keyword(word),
        _ => false,
    }
}

fn space_before_open(prev: Option<&Tok<'_>>) -> bool {
    match prev {
        None => false,
        Some(Tok::Word(word)) => is_keyword(word),
        Some(Tok::Punct('(')) | Some(Tok::Punct('.')) => false,
        _ => true,
    }
}

fn push_space(out: &mut String) {
    if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
        out.push(' ');
    }
}

fn newline(out: &mut String) {
    while out.ends_with(' ') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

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
    fn compact_collapses_whitespace_but_keeps_literals() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_compact('SELECT   a,\n  b FROM t WHERE x = ''a   b''')"
            )?,
            Some("SELECT a, b FROM t WHERE x = 'a   b'".into())
        );
        assert_eq!(
            text_value(&db, "SELECT sql_compact('select   \"a   b\"   from t')")?,
            Some("select \"a   b\" from t".into())
        );
        assert_eq!(
            text_value(&db, "SELECT sql_compact('   ')")?,
            Some(String::new())
        );
        Ok(())
    }

    #[test]
    fn indent_breaks_major_clauses() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_indent('select a, b from t where x = 1 group by a order by b limit 2')"
            )?,
            Some("SELECT a,\n  b\nFROM t\nWHERE x = 1\nGROUP BY a\nORDER BY b\nLIMIT 2".into())
        );
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_indent('select * from t left join u on t.id = u.id')"
            )?,
            Some("SELECT *\nFROM t\nLEFT JOIN u\nON t.id = u.id".into())
        );
        Ok(())
    }

    #[test]
    fn strip_comments_keeps_literals() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_strip_comments('SELECT 1 -- one\nFROM t/* two */WHERE x = ''-- not''')"
            )?,
            Some("SELECT 1 \nFROM t WHERE x = '-- not'".into())
        );
        Ok(())
    }

    #[test]
    fn keyword_count_ignores_quoted_text() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            int_value(
                &db,
                "SELECT sql_keyword_count('select a from t where x group by y order by z')"
            )?,
            Some(5)
        );
        assert_eq!(
            int_value(
                &db,
                "SELECT sql_keyword_count('select ''from where'' as s from t -- from')"
            )?,
            Some(2)
        );
        assert_eq!(int_value(&db, "SELECT sql_keyword_count('')")?, Some(0));
        Ok(())
    }

    #[test]
    fn ident_quote_doubles_quotes() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(&db, "SELECT sql_ident_quote('plain')")?,
            Some("\"plain\"".into())
        );
        assert_eq!(
            text_value(&db, "SELECT sql_ident_quote('a\"b')")?,
            Some("\"a\"\"b\"".into())
        );
        Ok(())
    }

    #[test]
    fn table_names_follow_major_keywords() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_table_names('select * from t1 join t2 on t1.id = t2.id where x in (select y from t3)')"
            )?,
            Some("t1|t2|t3".into())
        );
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_table_names('insert into log select * from src')"
            )?,
            Some("log|src".into())
        );
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_table_names('select * from \"my table\" join [other] on 1')"
            )?,
            Some("my table|other".into())
        );
        Ok(())
    }

    #[test]
    fn compact_never_drops_significant_whitespace() {
        assert_eq!(sql_compact("1 e5"), "1 e5");
        assert_eq!(sql_compact("1e5"), "1e5");
        assert_eq!(
            sql_compact("  select   a  ,  b\tfrom t  "),
            "select a , b from t"
        );
        assert_eq!(
            sql_compact("select '日本語  テキスト'   from t"),
            "select '日本語  テキスト' from t"
        );
    }

    #[test]
    fn strip_comments_separates_adjacent_tokens() {
        assert_eq!(sql_strip_comments("a--x\nb"), "a b");
        assert_eq!(sql_strip_comments("'a'/*x*/'b'"), "'a' 'b'");
        assert_eq!(sql_strip_comments("1/*x*/e5"), "1 e5");
        assert_eq!(sql_strip_comments("x /* open"), "x");
        assert_eq!(
            sql_strip_comments("'/* not a comment */' y"),
            "'/* not a comment */' y"
        );
        // SQLite block comments do not nest: the first */ closes the comment.
        assert_eq!(sql_strip_comments("/* a /* b */ tail"), " tail");
        // A removed comment between word and whitespace keeps the whitespace.
        assert_eq!(
            sql_strip_comments("SELECT 1 -- one\nFROM t"),
            "SELECT 1 \nFROM t"
        );
    }

    #[test]
    fn indent_keeps_parens_and_literals_intact() {
        assert_eq!(
            sql_indent("select f(a, b), c from t where x in (1, 2)"),
            "SELECT f(a, b),\n  c\nFROM t\nWHERE x IN (1, 2)"
        );
        assert_eq!(sql_indent("select 'a\nb' from t"), "SELECT 'a\nb'\nFROM t");
        assert_eq!(
            sql_indent("select -1, -2 from t"),
            "SELECT -1,\n  -2\nFROM t"
        );
    }

    #[test]
    fn table_names_lists_and_qualifiers() {
        assert_eq!(
            sql_table_names("select * from a, b join \"c d\" on 1 where x in (select y from e, f)"),
            "a|b|c d|e|f"
        );
        assert_eq!(
            sql_table_names("update or replace main.t set x = 1"),
            "main.t"
        );
        assert_eq!(sql_table_names("select * from (select 1), [x y]"), "x y");
        assert_eq!(
            sql_table_names("insert into [log] select * from src"),
            "log|src"
        );
    }

    #[test]
    fn split_statements_respects_literals() {
        assert_eq!(
            sql_split_statements("select 1; select ';' as s; -- trailing"),
            "select 1|select ';' as s"
        );
        assert_eq!(sql_split_statements(";;"), "");
        assert_eq!(sql_split_statements("/* only */"), "");
    }

    #[test]
    fn placeholder_count_ignores_literals_and_comments() {
        assert_eq!(
            sql_placeholder_count("select ?, ?2, :name, @x, $1 from t where s = '? :y' -- ? @z"),
            5
        );
        assert_eq!(sql_placeholder_count("select a$b from t"), 0);
        assert_eq!(sql_placeholder_count("select : from t"), 0);
        // '$' is part of a parameter name, so :a$b is a single placeholder.
        assert_eq!(sql_placeholder_count("select :a$b, x"), 1);
    }

    #[test]
    fn cte_names_and_aliases() {
        assert_eq!(
            sql_cte_names(
                "with recursive x(n) as (select 1 union all select n+1 from x), \"y z\" as materialized (select 2) select * from x"
            ),
            "x|y z"
        );
        assert_eq!(sql_cte_names("select 1"), "");
        assert_eq!(
            sql_alias_list("select cast(a as int) as n, b as \"x y\" from t as u"),
            "n|x y|u"
        );
        assert_eq!(sql_alias_list("create view v as select 1 as one"), "one");
    }

    #[test]
    fn has_ddl_detects_schema_statements() {
        assert_eq!(sql_has_ddl("select 1"), 0);
        assert_eq!(sql_has_ddl("create table t(a)"), 1);
        assert_eq!(sql_has_ddl("select 'drop table t'"), 0);
        assert_eq!(sql_has_ddl("select 1; drop table t"), 1);
    }

    #[test]
    fn new_functions_are_registered() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text_value(&db, "SELECT sql_split_statements('select 1; select 2')")?,
            Some("select 1|select 2".into())
        );
        assert_eq!(
            int_value(&db, "SELECT sql_placeholder_count('select ? from t')")?,
            Some(1)
        );
        assert_eq!(
            text_value(
                &db,
                "SELECT sql_cte_names('with x as (select 1) select * from x')"
            )?,
            Some("x".into())
        );
        assert_eq!(
            int_value(&db, "SELECT sql_has_ddl('create table t(a)')")?,
            Some(1)
        );
        assert_eq!(
            text_value(&db, "SELECT sql_alias_list('select a as b from t as u')")?,
            Some("b|u".into())
        );
        Ok(())
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        let inputs = [
            "", " ", "'", "\"", "`", "[", "/*", "--", ";;", "select ?", "with", "cast(", "from",
            "from ,", "1e", "a\"\"b", "/* /* */",
        ];
        for sql in inputs {
            let _ = sql_compact(sql);
            let _ = sql_indent(sql);
            let _ = sql_strip_comments(sql);
            let _ = sql_keyword_count(sql);
            let _ = sql_ident_quote(sql);
            let _ = sql_table_names(sql);
            let _ = sql_split_statements(sql);
            let _ = sql_placeholder_count(sql);
            let _ = sql_cte_names(sql);
            let _ = sql_has_ddl(sql);
            let _ = sql_alias_list(sql);
        }
    }

    #[test]
    fn null_and_non_text_arguments_are_rejected() -> rusqlite::Result<()> {
        let db = setup()?;
        for sql in [
            "SELECT sql_compact(NULL)",
            "SELECT sql_compact(42)",
            "SELECT sql_indent(NULL)",
        ] {
            let res = db.query_row(sql, [], |row| row.get::<_, Option<String>>(0));
            assert!(res.is_err());
        }
        Ok(())
    }
}
