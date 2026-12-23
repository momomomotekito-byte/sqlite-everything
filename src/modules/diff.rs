//! Diffing helpers for text.
//!
//! Character level: `common_prefix`, `common_suffix`, `diff_chars` and
//! `lcs_length`.
//! Line level (LCS based): `diff_summary`, `unified_diff`, `similarity_ratio`
//! and `patch_lines`.
//! Word level: `diff_words` and `similarity_tokens`.
//!
//! Line diffs split on `\n`; an empty input has zero lines, so a trailing
//! newline is represented by one final empty segment. Very large inputs fall
//! back to a prefix/suffix diff so the LCS work stays bounded.
//!
//! The LCS core is bit-parallel (Hyyrö's algorithm): a DP row is an `m`-bit
//! vector held in `u64` words, so advancing one symbol costs `O(m / 64)` word
//! operations instead of `O(m)` table cells. The edit script is rebuilt from
//! those bit rows with exactly the tie-breaking of the classic backtracking
//! DP (match on equality, otherwise delete when `dp[i+1][j] >= dp[i][j+1]`),
//! so every function keeps its previous output byte for byte.
//!
//! Everything is `char` based (never byte offsets), so multi-byte UTF-8 input
//! cannot panic on a slice boundary.

use crate::util::{flags, s};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// Upper bound on LCS table cells before falling back to a coarse diff.
///
/// Keeps the worst case bounded: the bit-parallel rows need at most
/// `n * ceil(m / 64)` words, i.e. `MAX_CELLS / 64` words for balanced inputs
/// plus one word per row.
const MAX_CELLS: u128 = 4_000_000;

/// Context lines kept around each change in `unified_diff`.
const CONTEXT: usize = 3;

/// One step of an LCS edit script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// Register every diff function on the connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("common_prefix", 2, flags(), |ctx| {
        Ok(common_prefix(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("common_suffix", 2, flags(), |ctx| {
        Ok(common_suffix(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("diff_summary", 2, flags(), |ctx| {
        Ok(diff_summary(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("unified_diff", 2, flags(), |ctx| {
        Ok(unified_diff(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("similarity_ratio", 2, flags(), |ctx| {
        Ok(similarity_ratio(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("diff_chars", 2, flags(), |ctx| {
        Ok(diff_chars(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("lcs_length", 2, flags(), |ctx| {
        Ok(lcs_length(&s(ctx, 0)?, &s(ctx, 1)?) as i64)
    })?;
    db.create_scalar_function("diff_words", 2, flags(), |ctx| {
        Ok(diff_words(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("patch_lines", 2, flags(), |ctx| {
        Ok(patch_lines(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("similarity_tokens", 2, flags(), |ctx| {
        Ok(similarity_tokens(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// Longest common prefix of `a` and `b`, compared per character.
pub fn common_prefix(a: &str, b: &str) -> String {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect()
}

/// Longest common suffix of `a` and `b`, compared per character.
pub fn common_suffix(a: &str, b: &str) -> String {
    let mut chars: Vec<char> = a
        .chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x)
        .collect();
    chars.reverse();
    chars.into_iter().collect()
}

/// Split text into lines on `\n`; an empty string has no lines.
///
/// A trailing newline therefore produces one final empty line, which keeps
/// `"x"` and `"x\n"` distinguishable.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

/// Number of `u64` words needed to hold `len` bits.
fn words(len: usize) -> usize {
    len / 64 + usize::from(!len.is_multiple_of(64))
}

/// One bit-parallel LCS step, `v = (v + u) | (v - u)` with `u = v & mask`,
/// propagating the addition carry and the subtraction borrow between words.
///
/// `u` is always a subset of `v`, so the subtraction never borrows past the
/// top word; the addition's final carry is discarded, which is fine because
/// carries only propagate upwards and bits past the string length are unused.
fn step_row(v: &mut [u64], mask: &[u64]) {
    let mut carry = 0u64;
    let mut borrow = 0u64;
    for (word, m) in v.iter_mut().zip(mask.iter()) {
        let u = *word & *m;
        let (s1, c1) = word.overflowing_add(u);
        let (s2, c2) = s1.overflowing_add(carry);
        carry = u64::from(c1 | c2);
        let (d1, b1) = word.overflowing_sub(u);
        let (d2, b2) = d1.overflowing_sub(borrow);
        borrow = u64::from(b1 | b2);
        *word = s2 | d2;
    }
}

/// Number of one bits in `row` below bit `j`.
fn ones_below(row: &[u64], j: usize) -> usize {
    let full = j / 64;
    let rem = j % 64;
    let mut ones: usize = row[..full].iter().map(|w| w.count_ones() as usize).sum();
    if rem != 0 {
        ones += (row[full] & ((1u64 << rem) - 1)).count_ones() as usize;
    }
    ones
}

/// Number of zero bits in `row` below bit `j`.
///
/// With `row` being a bit-parallel LCS row over the bit-vector side `y`, this
/// equals `LCS(x_prefix, y[..j])`, the classic DP cell value.
fn zeros_below(row: &[u64], j: usize) -> usize {
    j - ones_below(row, j)
}

/// 1 when bit `k` of `row` is zero, else 0.
fn zero_bit(row: &[u64], k: usize) -> usize {
    1 - ((row[k / 64] >> (k % 64)) & 1) as usize
}

/// Dense ids and match masks for the symbols of `symbols`.
///
/// Every distinct symbol gets an id in first-seen order, `pos_ids[k]` is the
/// id of `symbols[k]`, and the flat mask table holds one `w`-word bit vector
/// per id: bit `j` of id `k` is set when `bits[j]` is the `k`-th distinct
/// symbol. With `reversed` the bits are placed from the end of `bits`
/// instead, matching the reversed rows used by [`lcs_ops`]. Keeping the masks
/// in one flat buffer avoids a heap allocation per distinct symbol.
fn dense_masks<'t, T: Eq + Hash>(
    symbols: &'t [T],
    bits: &'t [T],
    w: usize,
    reversed: bool,
) -> (HashMap<&'t T, u32>, Vec<u64>, Vec<u32>) {
    let mut ids: HashMap<&T, u32> = HashMap::with_capacity(symbols.len());
    let mut pos_ids: Vec<u32> = Vec::with_capacity(symbols.len());
    let mut data: Vec<u64> = Vec::new();
    for x in symbols {
        let next = ids.len();
        let id = *ids.entry(x).or_insert(next as u32);
        if id as usize == next {
            data.resize(data.len() + w, 0);
        }
        pos_ids.push(id);
    }
    for (j, x) in bits.iter().enumerate() {
        if let Some(&id) = ids.get(x) {
            let k = if reversed { bits.len() - 1 - j } else { j };
            data[id as usize * w + k / 64] |= 1u64 << (k % 64);
        }
    }
    (ids, data, pos_ids)
}

/// Backtracked LCS edit script over two slices, bit-parallel.
///
/// Returns `(op, index)` pairs in output order. The index refers to `a` for
/// equal and delete steps and to `b` for insert steps.
///
/// The script is identical to the one produced by the quadratic DP
/// backtracker: at every position an equal pair is matched, otherwise a
/// deletion is taken when `dp[i+1][j] >= dp[i][j+1]` and an insertion
/// otherwise.
fn lcs_ops<T: Eq + Hash>(a: &[T], b: &[T]) -> Vec<(Op, usize)> {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        let mut ops = Vec::with_capacity(n.saturating_add(m));
        for i in 0..n {
            ops.push((Op::Delete, i));
        }
        for j in 0..m {
            ops.push((Op::Insert, j));
        }
        return ops;
    }
    if (n as u128 + 1) * (m as u128 + 1) > MAX_CELLS {
        return coarse_ops(a, b);
    }
    // The backtracking walk always matches an equal prefix first, so peeling
    // it off cannot change the script.
    let mut prefix = 0usize;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut ops = Vec::with_capacity(n.saturating_add(m));
    for i in 0..prefix {
        ops.push((Op::Equal, i));
    }
    let a = &a[prefix..];
    let b = &b[prefix..];
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        for i in 0..n {
            ops.push((Op::Delete, prefix + i));
        }
        for j in 0..m {
            ops.push((Op::Insert, prefix + j));
        }
        return ops;
    }

    // Prefix-DP rows of the reversed inputs: row r is the bit vector after
    // reading reverse(a)[..r], with bit c telling whether
    // LCS(reverse(a)[..r], reverse(b)[..c]) grows at c. The walk below reads
    // rows from high index to low index, so all of them are kept; under
    // MAX_CELLS that is at most MAX_CELLS / 64 words (plus one word per row).
    let w = words(m);
    // Masks are indexed like the reversed rows below: bit k belongs to
    // b[m - 1 - k]. `pos_ids` caches the id per symbol of `a` so the row loop
    // below needs no further hashing.
    let (_, data, pos_ids) = dense_masks(a, b, w, true);
    let mut rows = vec![0u64; (n + 1) * w];
    for word in rows[..w].iter_mut() {
        *word = u64::MAX;
    }
    let mut v = vec![u64::MAX; w];
    for k in 0..n {
        let id = pos_ids[n - 1 - k] as usize;
        step_row(&mut v, &data[id * w..(id + 1) * w]);
        rows[(k + 1) * w..(k + 2) * w].copy_from_slice(&v);
    }

    // Walk the DP graph from (0, 0) exactly like the quadratic backtracker.
    // In the reversed view x = n - i, y = m - j and dp[i][j] equals the
    // number of zero bits of row x below y.
    let mut x = n;
    let mut y = m;
    let mut p = zeros_below(&rows[(x - 1) * w..x * w], y); // dp[i + 1][j]
    let mut q = zeros_below(&rows[x * w..(x + 1) * w], y - 1); // dp[i][j + 1]
    let mut i = 0usize;
    let mut j = 0usize;
    while i < n && j < m {
        if a[i] == b[j] {
            ops.push((Op::Equal, prefix + i));
            let p_old = p;
            x -= 1;
            y -= 1;
            i += 1;
            j += 1;
            if i < n && j < m {
                let row = &rows[x * w..(x + 1) * w];
                q = p_old - zero_bit(row, y) - zero_bit(row, y - 1);
                p = zeros_below(&rows[(x - 1) * w..x * w], y);
            }
        } else if p >= q {
            ops.push((Op::Delete, prefix + i));
            let p_old = p;
            x -= 1;
            i += 1;
            if i < n && j < m {
                q = p_old - zero_bit(&rows[x * w..(x + 1) * w], y - 1);
                p = zeros_below(&rows[(x - 1) * w..x * w], y);
            }
        } else {
            ops.push((Op::Insert, prefix + j));
            let p_old = p;
            let q_old = q;
            y -= 1;
            j += 1;
            if i < n && j < m {
                p = p_old - zero_bit(&rows[(x - 1) * w..x * w], y);
                q = q_old - zero_bit(&rows[x * w..(x + 1) * w], y - 1);
            }
        }
    }
    while i < n {
        ops.push((Op::Delete, prefix + i));
        i += 1;
    }
    while j < m {
        ops.push((Op::Insert, prefix + j));
        j += 1;
    }
    ops
}

/// Linear-time fallback for oversized inputs: the shared prefix and suffix are
/// kept, everything between them becomes one delete block and one insert block.
fn coarse_ops<T: PartialEq>(a: &[T], b: &[T]) -> Vec<(Op, usize)> {
    let n = a.len();
    let m = b.len();
    let mut prefix = 0usize;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < n - prefix && suffix < m - prefix && a[n - 1 - suffix] == b[m - 1 - suffix] {
        suffix += 1;
    }
    let mut ops = Vec::with_capacity(n.saturating_add(m));
    for i in 0..prefix {
        ops.push((Op::Equal, i));
    }
    for i in prefix..n - suffix {
        ops.push((Op::Delete, i));
    }
    for j in prefix..m - suffix {
        ops.push((Op::Insert, j));
    }
    for k in 0..suffix {
        ops.push((Op::Equal, n - suffix + k));
    }
    ops
}

/// LCS length using bit-parallel rows, so memory is `O(min(n, m) / 64)`.
///
/// Uses the same `MAX_CELLS` fallback as [`lcs_ops`], counting the equal
/// prefix/suffix steps of [`coarse_ops`], so the two stay consistent.
fn lcs_len<T: Eq + Hash>(a: &[T], b: &[T]) -> usize {
    let n = a.len();
    let m = b.len();
    if n == 0 || m == 0 {
        return 0;
    }
    if (n as u128 + 1) * (m as u128 + 1) > MAX_CELLS {
        return coarse_ops(a, b)
            .iter()
            .filter(|(op, _)| *op == Op::Equal)
            .count();
    }
    // An equal prefix or suffix can always be part of an LCS, so removing
    // them cannot change the length.
    let mut prefix = 0usize;
    while prefix < n && prefix < m && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < n - prefix && suffix < m - prefix && a[n - 1 - suffix] == b[m - 1 - suffix] {
        suffix += 1;
    }
    let a = &a[prefix..n - suffix];
    let b = &b[prefix..m - suffix];
    if a.is_empty() || b.is_empty() {
        return prefix + suffix;
    }
    // Put the shorter side in the bit vector so the row is as short as
    // possible; the LCS length is symmetric.
    let (rows, bits) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let w = words(bits.len());
    let (ids, data, _) = dense_masks(bits, bits, w, false);
    let mut v = vec![u64::MAX; w];
    for x in rows {
        if let Some(&id) = ids.get(x) {
            let id = id as usize;
            step_row(&mut v, &data[id * w..(id + 1) * w]);
        }
    }
    prefix + suffix + bits.len() - ones_below(&v, bits.len())
}

/// Per-line summary like `+2 -1`: added lines and removed lines.
pub fn diff_summary(a: &str, b: &str) -> String {
    let la = split_lines(a);
    let lb = split_lines(b);
    let lcs = lcs_len(&la, &lb);
    format!(
        "+{} -{}",
        lb.len().saturating_sub(lcs),
        la.len().saturating_sub(lcs)
    )
}

/// Unified-diff body without headers.
///
/// Unchanged lines within `CONTEXT` lines of a change keep a leading space,
/// removed lines get `-`, added lines get `+`, and everything is joined with
/// `\n`. Identical inputs produce an empty string.
pub fn unified_diff(a: &str, b: &str) -> String {
    let la = split_lines(a);
    let lb = split_lines(b);
    let ops = lcs_ops(&la, &lb);
    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, (op, _))| *op != Op::Equal)
        .map(|(i, _)| i)
        .collect();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &change in &changes {
        let lo = change.saturating_sub(CONTEXT);
        let hi = (change + CONTEXT + 1).min(ops.len());
        match ranges.last_mut() {
            Some((_, end)) if lo <= *end => *end = (*end).max(hi),
            _ => ranges.push((lo, hi)),
        }
    }
    let mut out: Vec<String> = Vec::new();
    for (lo, hi) in ranges {
        for (op, idx) in &ops[lo..hi] {
            match op {
                Op::Equal => out.push(format!(" {}", la[*idx])),
                Op::Delete => out.push(format!("-{}", la[*idx])),
                Op::Insert => out.push(format!("+{}", lb[*idx])),
            }
        }
    }
    out.join("\n")
}

/// Line similarity in `0..=1`: LCS length divided by the longer line count.
/// Two empty strings are considered identical and score `1.0`.
pub fn similarity_ratio(a: &str, b: &str) -> f64 {
    let la = split_lines(a);
    let lb = split_lines(b);
    let longest = la.len().max(lb.len());
    if longest == 0 {
        return 1.0;
    }
    lcs_len(&la, &lb) as f64 / longest as f64
}

/// Compact character diff: equal text stays as is, removed runs become
/// `[-...-]` and added runs become `[+...+]`.
pub fn diff_chars(a: &str, b: &str) -> String {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    let ops = lcs_ops(&ca, &cb);
    let mut out = String::new();
    let mut removed = String::new();
    let mut added = String::new();
    for (op, idx) in ops {
        match op {
            Op::Equal => {
                flush_changes(&mut out, &mut removed, &mut added);
                out.push(ca[idx]);
            }
            Op::Delete => removed.push(ca[idx]),
            Op::Insert => added.push(cb[idx]),
        }
    }
    flush_changes(&mut out, &mut removed, &mut added);
    out
}

/// Append pending removed/added runs to `out` and reset them.
fn flush_changes(out: &mut String, removed: &mut String, added: &mut String) {
    if !removed.is_empty() {
        out.push_str("[-");
        out.push_str(removed);
        out.push_str("-]");
        removed.clear();
    }
    if !added.is_empty() {
        out.push_str("[+");
        out.push_str(added);
        out.push_str("+]");
        added.clear();
    }
}

/// Longest common subsequence length, compared per character.
pub fn lcs_length(a: &str, b: &str) -> usize {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    lcs_len(&ca, &cb)
}

/// Word-level diff in the same marker style as `diff_chars`: unchanged text
/// is kept verbatim, removed word runs become `[-...-]` and added word runs
/// become `[+...+]`.
///
/// Tokens are runs of alphanumeric characters and runs of everything else, so
/// whitespace and punctuation are preserved exactly.
pub fn diff_words(a: &str, b: &str) -> String {
    let ta = word_tokens(a);
    let tb = word_tokens(b);
    let ops = lcs_ops(&ta, &tb);
    let mut out = String::new();
    let mut removed = String::new();
    let mut added = String::new();
    for (op, idx) in ops {
        match op {
            Op::Equal => {
                flush_changes(&mut out, &mut removed, &mut added);
                out.push_str(ta[idx]);
            }
            Op::Delete => removed.push_str(ta[idx]),
            Op::Insert => added.push_str(tb[idx]),
        }
    }
    flush_changes(&mut out, &mut removed, &mut added);
    out
}

/// Split into alternating runs of alphanumeric and non-alphanumeric chars.
///
/// Every slice lies on a `char` boundary and concatenating the tokens
/// reproduces `text` exactly.
fn word_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0usize;
    let mut prev_word: Option<bool> = None;
    for (i, c) in text.char_indices() {
        let is_word = c.is_alphanumeric();
        if let Some(prev) = prev_word {
            if prev != is_word {
                tokens.push(&text[start..i]);
                start = i;
            }
        }
        prev_word = Some(is_word);
    }
    if start < text.len() {
        tokens.push(&text[start..]);
    }
    tokens
}

/// Changed lines only, as a `-old` / `+new` patch body without context.
/// Identical inputs produce an empty string.
pub fn patch_lines(a: &str, b: &str) -> String {
    let la = split_lines(a);
    let lb = split_lines(b);
    let mut out: Vec<String> = Vec::new();
    for (op, idx) in lcs_ops(&la, &lb) {
        match op {
            Op::Equal => {}
            Op::Delete => out.push(format!("-{}", la[idx])),
            Op::Insert => out.push(format!("+{}", lb[idx])),
        }
    }
    out.join("\n")
}

/// Jaccard similarity of the lowercased word sets, in `0..=1`.
///
/// Two texts without any words are considered identical and score `1.0`.
pub fn similarity_tokens(a: &str, b: &str) -> f64 {
    let sa = word_set(a);
    let sb = word_set(b);
    if sa.is_empty() && sb.is_empty() {
        return 1.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    inter / union
}

/// Lowercased alphanumeric word tokens of `text` as a set.
fn word_set(text: &str) -> HashSet<String> {
    word_tokens(text)
        .into_iter()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| t.to_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        common_prefix, common_suffix, diff_chars, diff_summary, diff_words, lcs_len, lcs_length,
        lcs_ops, patch_lines, register, similarity_ratio, similarity_tokens, unified_diff,
    };
    use rusqlite::{Connection, Params};

    fn conn() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text<P: Params>(db: &Connection, sql: &str, params: P) -> rusqlite::Result<String> {
        db.query_row(sql, params, |row| row.get(0))
    }

    fn real<P: Params>(db: &Connection, sql: &str, params: P) -> rusqlite::Result<f64> {
        db.query_row(sql, params, |row| row.get(0))
    }

    fn number<P: Params>(db: &Connection, sql: &str, params: P) -> rusqlite::Result<i64> {
        db.query_row(sql, params, |row| row.get(0))
    }

    /// Deterministic xorshift64 PRNG so the property tests are reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// The original quadratic DP implementations, kept as the reference the
    /// bit-parallel code is checked against.
    mod reference {
        use super::super::{coarse_ops, Op, MAX_CELLS};

        pub fn lcs_ops<T: PartialEq>(a: &[T], b: &[T]) -> Vec<(Op, usize)> {
            let n = a.len();
            let m = b.len();
            if n == 0 || m == 0 {
                let mut ops = Vec::with_capacity(n.saturating_add(m));
                for i in 0..n {
                    ops.push((Op::Delete, i));
                }
                for j in 0..m {
                    ops.push((Op::Insert, j));
                }
                return ops;
            }
            if (n as u128 + 1) * (m as u128 + 1) > MAX_CELLS {
                return coarse_ops(a, b);
            }
            let width = m + 1;
            let mut dp = vec![0u32; (n + 1) * width];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    dp[i * width + j] = if a[i] == b[j] {
                        dp[(i + 1) * width + j + 1] + 1
                    } else {
                        dp[(i + 1) * width + j].max(dp[i * width + j + 1])
                    };
                }
            }
            let mut ops = Vec::with_capacity(n.saturating_add(m));
            let (mut i, mut j) = (0usize, 0usize);
            while i < n && j < m {
                if a[i] == b[j] {
                    ops.push((Op::Equal, i));
                    i += 1;
                    j += 1;
                } else if dp[(i + 1) * width + j] >= dp[i * width + j + 1] {
                    ops.push((Op::Delete, i));
                    i += 1;
                } else {
                    ops.push((Op::Insert, j));
                    j += 1;
                }
            }
            while i < n {
                ops.push((Op::Delete, i));
                i += 1;
            }
            while j < m {
                ops.push((Op::Insert, j));
                j += 1;
            }
            ops
        }

        pub fn lcs_len<T: PartialEq>(a: &[T], b: &[T]) -> usize {
            let (rows, cols) = if a.len() >= b.len() { (a, b) } else { (b, a) };
            let n = rows.len();
            let m = cols.len();
            if m == 0 {
                return 0;
            }
            if (n as u128 + 1) * (m as u128 + 1) > MAX_CELLS {
                return coarse_ops(rows, cols)
                    .iter()
                    .filter(|(op, _)| *op == Op::Equal)
                    .count();
            }
            let mut prev = vec![0u32; m + 1];
            let mut cur = vec![0u32; m + 1];
            for i in 1..=n {
                for j in 1..=m {
                    cur[j] = if rows[i - 1] == cols[j - 1] {
                        prev[j - 1] + 1
                    } else {
                        prev[j].max(cur[j - 1])
                    };
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            prev[m] as usize
        }
    }

    fn random_chars(rng: &mut Rng, len: usize, alphabet: &[char]) -> Vec<char> {
        (0..len)
            .map(|_| alphabet[rng.below(alphabet.len())])
            .collect()
    }

    #[test]
    fn bit_parallel_matches_reference_dp() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let alphabet: Vec<char> = "ab日é🙂xyz".chars().collect();
        for _ in 0..10_000 {
            let n = rng.below(32);
            let m = rng.below(32);
            let a = random_chars(&mut rng, n, &alphabet);
            let b = random_chars(&mut rng, m, &alphabet);
            assert_eq!(
                lcs_ops(&a, &b),
                reference::lcs_ops(&a, &b),
                "ops {a:?} {b:?}"
            );
            assert_eq!(
                lcs_len(&a, &b),
                reference::lcs_len(&a, &b),
                "len {a:?} {b:?}"
            );
        }
    }

    #[test]
    fn bit_parallel_matches_reference_on_lines() {
        let mut rng = Rng(0xdead_beef_cafe_f00d);
        let pool = ["alpha", "beta", "gamma", "delta", "", "日本語"];
        for _ in 0..2_000 {
            let n = rng.below(24);
            let m = rng.below(24);
            let a: Vec<&str> = (0..n).map(|_| pool[rng.below(pool.len())]).collect();
            let b: Vec<&str> = (0..m).map(|_| pool[rng.below(pool.len())]).collect();
            assert_eq!(
                lcs_ops(&a, &b),
                reference::lcs_ops(&a, &b),
                "ops {a:?} {b:?}"
            );
            assert_eq!(
                lcs_len(&a, &b),
                reference::lcs_len(&a, &b),
                "len {a:?} {b:?}"
            );
        }
    }

    #[test]
    fn bit_parallel_crosses_word_boundaries() {
        let mut rng = Rng(0x0123_4567_89ab_cdef);
        for &m in &[63usize, 64, 65, 127, 128, 129, 130] {
            for _ in 0..40 {
                let n = rng.below(100);
                let a = random_chars(&mut rng, n, &['a', 'b', 'c', 'd']);
                let b = random_chars(&mut rng, m, &['a', 'b', 'c', 'd']);
                assert_eq!(lcs_ops(&a, &b), reference::lcs_ops(&a, &b));
                assert_eq!(lcs_len(&a, &b), reference::lcs_len(&a, &b));
            }
        }
    }

    #[test]
    fn common_prefix_and_suffix() -> rusqlite::Result<()> {
        let db = conn()?;
        assert_eq!(
            text(&db, "select common_prefix('foobar', 'foobaz')", ())?,
            "fooba"
        );
        assert_eq!(text(&db, "select common_prefix('abc', 'xyz')", ())?, "");
        assert_eq!(
            text(&db, "select common_suffix('running', 'swimming')", ())?,
            "ning"
        );
        assert_eq!(text(&db, "select common_suffix('abc', 'xyz')", ())?, "");
        // Multi-byte input must be compared per char, not per byte.
        assert_eq!(
            text(&db, "select common_prefix('あいうえお', 'あいうかき')", ())?,
            "あいう"
        );
        assert_eq!(
            text(&db, "select common_suffix('あいうえお', 'さしすせお')", ())?,
            "お"
        );
        Ok(())
    }

    #[test]
    fn summary_and_similarity() -> rusqlite::Result<()> {
        let db = conn()?;
        let a = "one\ntwo\nthree";
        let b = "one\nthree\nfour";
        assert_eq!(text(&db, "select diff_summary(?1, ?2)", (a, b))?, "+1 -1");
        assert_eq!(text(&db, "select diff_summary(?1, ?1)", (a,))?, "+0 -0");
        assert_eq!(real(&db, "select similarity_ratio(?1, ?1)", (a,))?, 1.0);
        let ratio = real(&db, "select similarity_ratio(?1, ?2)", (a, b))?;
        assert!((ratio - 2.0 / 3.0).abs() < 1e-9);
        assert!((0.0..=1.0).contains(&ratio));
        Ok(())
    }

    #[test]
    fn unified_body_with_context() -> rusqlite::Result<()> {
        let db = conn()?;
        let a = "one\ntwo\nthree";
        let b = "one\nthree\nfour";
        assert_eq!(
            text(&db, "select unified_diff(?1, ?2)", (a, b))?,
            " one\n-two\n three\n+four"
        );
        assert_eq!(text(&db, "select unified_diff(?1, ?1)", (a,))?, "");
        assert_eq!(text(&db, "select unified_diff('', 'x')", ())?, "+x");
        // A trailing newline is one extra empty line, not a silent no-op.
        assert_eq!(
            text(&db, "select unified_diff('x', 'x' || char(10))", ())?,
            " x\n+"
        );
        Ok(())
    }

    #[test]
    fn char_diff_markers() -> rusqlite::Result<()> {
        let db = conn()?;
        assert_eq!(
            text(&db, "select diff_chars('cat', 'cut')", ())?,
            "c[-a-][+u+]t"
        );
        assert_eq!(text(&db, "select diff_chars('abc', 'abc')", ())?, "abc");
        assert_eq!(
            text(&db, "select diff_chars('hello', 'hepllo')", ())?,
            "he[+p+]llo"
        );
        assert_eq!(
            text(&db, "select diff_chars('日本語', '日本人')", ())?,
            "日本[-語-][+人+]"
        );
        let null: rusqlite::Result<String> =
            db.query_row("select diff_chars(null, 'x')", (), |row| row.get(0));
        assert!(null.is_err());
        Ok(())
    }

    #[test]
    fn lcs_and_token_similarity() -> rusqlite::Result<()> {
        let db = conn()?;
        assert_eq!(number(&db, "select lcs_length('abcde', 'ace')", ())?, 3);
        assert_eq!(number(&db, "select lcs_length('', 'abc')", ())?, 0);
        assert_eq!(number(&db, "select lcs_length('日本語', '日語')", ())?, 2);
        assert_eq!(
            real(
                &db,
                "select similarity_tokens('the quick fox', 'the slow fox')",
                ()
            )?,
            0.5
        );
        assert_eq!(
            real(&db, "select similarity_tokens('a b', 'c d')", ())?,
            0.0
        );
        assert_eq!(real(&db, "select similarity_tokens('', '')", ())?, 1.0);
        Ok(())
    }

    #[test]
    fn word_diff_and_patch_lines() -> rusqlite::Result<()> {
        let db = conn()?;
        assert_eq!(
            text(
                &db,
                "select diff_words('the quick brown fox', 'the slow brown fox')",
                ()
            )?,
            "the [-quick-][+slow+] brown fox"
        );
        assert_eq!(
            text(&db, "select diff_words('a,b', 'a,c')", ())?,
            "a,[-b-][+c+]"
        );
        assert_eq!(
            text(
                &db,
                "select patch_lines('a' || char(10) || 'b' || char(10) || 'c', \
                 'a' || char(10) || 'x' || char(10) || 'c')",
                ()
            )?,
            "-b\n+x"
        );
        assert_eq!(text(&db, "select patch_lines('same', 'same')", ())?, "");
        Ok(())
    }

    #[test]
    fn large_inputs_fall_back_to_prefix_suffix() -> rusqlite::Result<()> {
        let db = conn()?;
        // 2001 lines each: (2002)^2 cells exceeds MAX_CELLS, forcing the
        // linear fallback instead of the quadratic table.
        let a: String = (0..2001)
            .map(|i| {
                if i == 0 {
                    format!("line {i}")
                } else {
                    format!("\nline {i}")
                }
            })
            .collect();
        let b = a.replace("line 1000", "changed 1000");
        assert_eq!(text(&db, "select diff_summary(?1, ?2)", (&a, &b))?, "+1 -1");
        let ratio = real(&db, "select similarity_ratio(?1, ?2)", (&a, &b))?;
        assert!((ratio - 2000.0 / 2001.0).abs() < 1e-12);
        let unified = text(&db, "select unified_diff(?1, ?2)", (&a, &b))?;
        assert!(unified.contains("-line 1000"));
        assert!(unified.contains("+changed 1000"));
        Ok(())
    }

    #[test]
    fn utf8_and_empty_inputs() -> rusqlite::Result<()> {
        let db = conn()?;
        assert_eq!(text(&db, "select diff_summary('', '')", ())?, "+0 -0");
        assert_eq!(text(&db, "select unified_diff('', '')", ())?, "");
        assert_eq!(text(&db, "select diff_words('', '')", ())?, "");
        assert_eq!(text(&db, "select patch_lines('', '')", ())?, "");
        assert_eq!(real(&db, "select similarity_ratio('', '')", ())?, 1.0);
        assert_eq!(real(&db, "select similarity_tokens('', '')", ())?, 1.0);
        assert_eq!(common_prefix("", ""), "");
        assert_eq!(common_suffix("héllo", "hallo"), "llo");
        assert_eq!(lcs_length("", ""), 0);
        assert_eq!(diff_chars("", ""), "");
        assert_eq!(diff_summary("", ""), "+0 -0");
        assert_eq!(similarity_ratio("", ""), 1.0);
        assert_eq!(similarity_tokens("", ""), 1.0);
        assert_eq!(patch_lines("", ""), "");
        assert_eq!(diff_words("", ""), "");
        assert_eq!(unified_diff("", ""), "");
        Ok(())
    }
}
