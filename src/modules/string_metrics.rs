//! String metrics: Shannon entropy, Hamming distances (hex nibbles and
//! characters), token-based similarity (Jaccard, cosine, Dice, overlap),
//! term frequencies, character histograms, a crude compressibility estimate,
//! character diversity, an edit-distance ratio and SimHash/MinHash sketches.
//!
//! All functions are deterministic scalar functions. Token-oriented
//! functions split on Unicode whitespace and keep tokens verbatim (no case
//! folding), so results are predictable across platforms.

use crate::util::{flags, num, s};
use rusqlite::{Connection, Result};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hash, Hasher};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("entropy_bits", 1, flags(), |ctx| {
        Ok(entropy_bits(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("hamming_hex", 2, flags(), |ctx| {
        Ok(hamming_hex(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("hamming_text", 2, flags(), |ctx| {
        Ok(hamming_text(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("jaccard_tokens", 2, flags(), |ctx| {
        Ok(jaccard_tokens(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("dice_coefficient", 2, flags(), |ctx| {
        Ok(dice_coefficient(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("cosine_tokens", 2, flags(), |ctx| {
        Ok(cosine_tokens(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("levenshtein_ratio", 2, flags(), |ctx| {
        Ok(levenshtein_ratio(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("tf_most_common", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let n = count_arg(num(ctx, 1)?);
        Ok(tf_most_common(&text, n))
    })?;
    db.create_scalar_function("char_frequency", 1, flags(), |ctx| {
        Ok(char_frequency(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("compression_estimate", 1, flags(), |ctx| {
        Ok(compression_estimate(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("unique_ratio", 1, flags(), |ctx| {
        Ok(unique_ratio(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("simhash", 1, flags(), |ctx| Ok(simhash(&s(ctx, 0)?)))?;
    db.create_scalar_function("minhash_signature", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let n = count_arg(num(ctx, 1)?);
        Ok(minhash_signature(&text, n))
    })?;
    db.create_scalar_function("token_overlap_ratio", 2, flags(), |ctx| {
        Ok(token_overlap_ratio(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    Ok(())
}

/// Numeric SQL argument converted to a count. Truncates toward zero, maps
/// NaN to 0 and saturates at the `i64` bounds (Rust float-to-int cast rules).
fn count_arg(value: f64) -> i64 {
    value as i64
}

// ---------------------------------------------------------------------------
// Fast hashing for the short-lived token tables
// ---------------------------------------------------------------------------

/// Multiplier of the FxHash family (the constant rustc uses for its own
/// hash maps).
const FAST_HASH_MULTIPLIER: u64 = 0x517C_C1B7_2722_0A95;

/// FxHash-style 64-bit hasher: rotate, xor one word, multiply. Unlike the
/// default SipHash it is not collision resistant, which is fine here: these
/// tables only ever hold the tokens of a single call and are dropped
/// immediately after.
#[derive(Default, Clone, Copy)]
struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FAST_HASH_MULTIPLIER);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            if let Ok(word) = <[u8; 8]>::try_from(chunk) {
                self.add(u64::from_le_bytes(word));
            }
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            // `word` is wider than `rest`, so the slice lengths match.
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.add(value as u64);
    }

    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.add(value as u64);
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(value as u64);
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }
}

/// `HashMap`/`HashSet` specialized on [`FastHasher`].
type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;
type FastSet<K> = HashSet<K, BuildHasherDefault<FastHasher>>;

/// Per-symbol Shannon entropy in bits and the number of symbols, computed
/// once. Empty input yields `(0.0, 0)`.
fn entropy_and_len(text: &str) -> (f64, usize) {
    if text.is_empty() {
        return (0.0, 0);
    }
    // ASCII (the common case): one byte per symbol, so a stack histogram
    // replaces the collect-sort-count pipeline entirely.
    if text.is_ascii() {
        let mut counts = [0u32; 256];
        for &byte in text.as_bytes() {
            counts[byte as usize] += 1;
        }
        let total = text.len();
        let n = total as f64;
        let mut entropy = 0.0;
        for &count in counts.iter() {
            if count > 0 {
                let p = count as f64 / n;
                entropy -= p * p.log2();
            }
        }
        return (entropy, total);
    }
    // Mixed input: ASCII stays in the histogram, only the non-ASCII scalars
    // are collected and sorted for run-length counting. ASCII scalars sort
    // before every non-ASCII one, so the summation order matches the old
    // all-chars sort and the result is bit-for-bit identical.
    let mut ascii_counts = [0u32; 256];
    // Each non-ASCII scalar is at least two UTF-8 bytes.
    let mut wide: Vec<char> = Vec::with_capacity(text.len() / 2);
    let mut total = 0usize;
    for c in text.chars() {
        total += 1;
        if (c as u32) < 128 {
            ascii_counts[c as usize] += 1;
        } else {
            wide.push(c);
        }
    }
    wide.sort_unstable();
    let n = total as f64;
    let mut entropy = 0.0;
    for &count in ascii_counts.iter() {
        if count > 0 {
            let p = count as f64 / n;
            entropy -= p * p.log2();
        }
    }
    let mut i = 0;
    while i < wide.len() {
        let mut j = i + 1;
        while j < wide.len() && wide[j] == wide[i] {
            j += 1;
        }
        let p = (j - i) as f64 / n;
        entropy -= p * p.log2();
        i = j;
    }
    (entropy, total)
}

/// Per-symbol Shannon entropy in bits (normalized per character, not the
/// total). Empty input yields 0.
fn shannon_entropy(text: &str) -> f64 {
    entropy_and_len(text).0
}

/// Total Shannon entropy in bits: the per-symbol entropy times the number
/// of symbols. Empty input yields 0.
pub fn entropy_bits(text: &str) -> f64 {
    let (entropy, symbols) = entropy_and_len(text);
    entropy * symbols as f64
}

/// Nibble value of each ASCII hex digit; `0xFF` marks every other byte.
const HEX_NIBBLE: [u8; 256] = {
    let mut table = [0xFFu8; 256];
    let mut digit = 0usize;
    while digit < 10 {
        table[b'0' as usize + digit] = digit as u8;
        digit += 1;
    }
    let mut letter = 0usize;
    while letter < 6 {
        table[b'a' as usize + letter] = 10 + letter as u8;
        table[b'A' as usize + letter] = 10 + letter as u8;
        letter += 1;
    }
    table
};

/// Number of differing bits between two hex strings. Digits are compared as
/// nibbles (half-bytes), which is equivalent to byte comparison for
/// even-length inputs. Non-hex characters are ignored entirely. When the
/// digit counts differ, only the common prefix is compared and the length
/// difference (in nibbles) is added as a penalty; an odd number of digits is
/// therefore handled like any other length mismatch.
pub fn hamming_hex(a: &str, b: &str) -> i64 {
    let (ba, bb) = (a.as_bytes(), b.as_bytes());
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut diff: i64 = 0;
    let mut length_penalty: i64 = 0;
    // Both strings are walked once, nibble by nibble, with no allocation.
    // Every non-hex byte (including UTF-8 continuation bytes) is skipped, so
    // multibyte characters contribute nothing, exactly like `char::to_digit`.
    loop {
        while ia < ba.len() && HEX_NIBBLE[ba[ia] as usize] == 0xFF {
            ia += 1;
        }
        while ib < bb.len() && HEX_NIBBLE[bb[ib] as usize] == 0xFF {
            ib += 1;
        }
        match (ia < ba.len(), ib < bb.len()) {
            (true, true) => {
                diff +=
                    (HEX_NIBBLE[ba[ia] as usize] ^ HEX_NIBBLE[bb[ib] as usize]).count_ones() as i64;
                ia += 1;
                ib += 1;
            }
            (true, false) => {
                ia += 1;
                length_penalty += 1;
            }
            (false, true) => {
                ib += 1;
                length_penalty += 1;
            }
            (false, false) => break,
        }
    }
    diff + length_penalty
}

/// Number of differing characters between two strings. Characters are
/// compared over the common prefix (Unicode scalar values, not bytes) and
/// the length difference is added as a penalty, so the result is always at
/// least the difference in character counts.
pub fn hamming_text(a: &str, b: &str) -> i64 {
    // ASCII (the common case): characters are bytes, so eight bytes can be
    // compared at once. A byte of the xor is non-zero exactly when the
    // characters differ, and `(x & 0x7f..) + 0x7f..` flags those bytes
    // without the false positives of the classic zero-byte mask.
    if a.is_ascii() && b.is_ascii() {
        let (ba, bb) = (a.as_bytes(), b.as_bytes());
        let common = ba.len().min(bb.len());
        let mut mismatches = 0usize;
        let mut i = 0;
        while i + 8 <= common {
            let mut wa = [0u8; 8];
            let mut wb = [0u8; 8];
            wa.copy_from_slice(&ba[i..i + 8]);
            wb.copy_from_slice(&bb[i..i + 8]);
            let x = u64::from_le_bytes(wa) ^ u64::from_le_bytes(wb);
            let nonzero = ((x & 0x7F7F_7F7F_7F7F_7F7F) + 0x7F7F_7F7F_7F7F_7F7F) | x;
            mismatches += (nonzero & 0x8080_8080_8080_8080).count_ones() as usize;
            i += 8;
        }
        while i < common {
            mismatches += usize::from(ba[i] != bb[i]);
            i += 1;
        }
        return (mismatches + ba.len().abs_diff(bb.len())) as i64;
    }
    // Non-ASCII: the std char iterators vectorize well, a branchy fused
    // merge loop does not (measured).
    let mismatches = a.chars().zip(b.chars()).filter(|(x, y)| x != y).count() as i64;
    let la = a.chars().count() as i64;
    let lb = b.chars().count() as i64;
    mismatches + (la - lb).abs()
}

/// Whitespace tokens of `text`, collected in one pass (callers never scan the
/// same text twice). ASCII text - the common case - goes through the
/// byte-oriented splitter; `\x0B` is the one ASCII whitespace scalar that only
/// the Unicode splitter recognizes, so texts containing it (and every
/// non-ASCII text) keep the Unicode path.
fn split_tokens(text: &str) -> Vec<&str> {
    if text.is_ascii() && !text.as_bytes().contains(&0x0B) {
        text.split_ascii_whitespace().collect()
    } else {
        text.split_whitespace().collect()
    }
}

/// Token counts of both inputs in one table: `(count_a, count_b)` per
/// distinct whitespace token. A single table instead of two halves the
/// hashing work, and Dice and cosine share it.
fn token_pairs<'a>(a: &'a str, b: &'a str) -> FastMap<&'a str, (usize, usize)> {
    let mut tokens: Vec<&str> = split_tokens(a);
    let split = tokens.len();
    tokens.extend(split_tokens(b));
    let mut pairs: FastMap<&str, (usize, usize)> =
        FastMap::with_capacity_and_hasher(tokens.len(), BuildHasherDefault::default());
    for &token in &tokens[..split] {
        pairs.entry(token).or_insert((0, 0)).0 += 1;
    }
    for &token in &tokens[split..] {
        pairs.entry(token).or_insert((0, 0)).1 += 1;
    }
    pairs
}

/// Distinct token counts of both inputs and the size of their intersection,
/// from one flags table (bit 0: seen in the first list, bit 1: seen in the
/// second): `(|A|, |B|, |A ∩ B|)`. The longer token list is inserted first so
/// the scanning loop that counts the intersection runs over the smaller side.
fn token_set_sizes(a: &str, b: &str) -> (usize, usize, usize) {
    let ta = split_tokens(a);
    let tb = split_tokens(b);
    let (first, second) = if ta.len() >= tb.len() {
        (ta, tb)
    } else {
        (tb, ta)
    };
    let mut seen: FastMap<&str, u8> =
        FastMap::with_capacity_and_hasher(first.len(), BuildHasherDefault::default());
    for token in first {
        *seen.entry(token).or_insert(0) |= 1;
    }
    let len_first = seen.len();
    let mut len_second = 0usize;
    let mut intersection = 0usize;
    for token in second {
        let mask = seen.entry(token).or_insert(0);
        if *mask & 2 == 0 {
            *mask |= 2;
            len_second += 1;
            if *mask & 1 != 0 {
                intersection += 1;
            }
        }
    }
    (len_first, len_second, intersection)
}

/// Jaccard similarity of the whitespace-separated token sets.
/// Two empty inputs are considered identical (1.0); one empty input is 0.0.
pub fn jaccard_tokens(a: &str, b: &str) -> f64 {
    // Inclusion-exclusion: |A ∪ B| = |A| + |B| - |A ∩ B|, so the union needs
    // no second pass over the table.
    let (len_a, len_b, intersection) = token_set_sizes(a, b);
    let union = len_a + len_b - intersection;
    if union == 0 {
        return 1.0;
    }
    intersection as f64 / union as f64
}

/// Overlap coefficient of the whitespace token sets,
/// `|A ∩ B| / min(|A|, |B|)`: how much of the smaller set is contained in the
/// larger one (1.0 when one set contains the other). Two empty inputs are
/// considered identical (1.0); one empty input is 0.0.
pub fn token_overlap_ratio(a: &str, b: &str) -> f64 {
    let (len_a, len_b, intersection) = token_set_sizes(a, b);
    let smaller = len_a.min(len_b);
    if smaller == 0 {
        return if len_a == len_b { 1.0 } else { 0.0 };
    }
    intersection as f64 / smaller as f64
}

/// Sørensen-Dice coefficient over whitespace token multisets:
/// `2 * sum(min(count_a, count_b)) / (total_a + total_b)`.
/// Two empty inputs are considered identical (1.0); one empty input is 0.0.
pub fn dice_coefficient(a: &str, b: &str) -> f64 {
    // Identical inputs always score exactly 1.0; skip tokenizing them.
    if a == b {
        return 1.0;
    }
    let ta = split_tokens(a);
    let tb = split_tokens(b);
    let total = ta.len() + tb.len();
    if total == 0 {
        return 1.0;
    }
    // Only the smaller side is counted; the larger side consumes those counts
    // one occurrence at a time, which sums min(count_a, count_b) exactly
    // without a second table or a final pass over the pairs.
    let (counted, scanned) = if ta.len() <= tb.len() {
        (ta, tb)
    } else {
        (tb, ta)
    };
    let mut counts: FastMap<&str, usize> =
        FastMap::with_capacity_and_hasher(counted.len(), BuildHasherDefault::default());
    for token in counted {
        *counts.entry(token).or_insert(0) += 1;
    }
    let mut overlap = 0usize;
    for token in scanned {
        if let Some(count) = counts.get_mut(token) {
            if *count > 0 {
                *count -= 1;
                overlap += 1;
            }
        }
    }
    2.0 * overlap as f64 / total as f64
}

/// Cosine similarity of the whitespace-token frequency vectors.
/// Returns 0.0 when either vector is empty (zero magnitude); the result is
/// clamped to [-1, 1] to absorb floating-point rounding.
pub fn cosine_tokens(a: &str, b: &str) -> f64 {
    let pairs = token_pairs(a, b);
    // One pass over the shared table yields the dot product and both norms.
    let mut dot = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;
    for &(x, y) in pairs.values() {
        let x = x as f64;
        let y = y as f64;
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    // An empty token list has zero magnitude: return 0.0 instead of 0/0.
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    (dot / (norm_a.sqrt() * norm_b.sqrt())).clamp(-1.0, 1.0)
}

/// The `n` most frequent whitespace tokens as `word:count|word2:count2`.
/// Ties are broken by token in ascending order, so the output is
/// deterministic. `n <= 0` yields "". Tokens are emitted verbatim, so a
/// token containing ':' or '|' makes the output ambiguous.
pub fn tf_most_common(text: &str, n: i64) -> String {
    if n <= 0 {
        return String::new();
    }
    // One pass over the text: collect first (exact map capacity), then count.
    let tokens = split_tokens(text);
    let mut counts: FastMap<&str, usize> =
        FastMap::with_capacity_and_hasher(tokens.len(), BuildHasherDefault::default());
    for token in tokens {
        *counts.entry(token).or_insert(0) += 1;
    }
    let mut items: Vec<(&str, usize)> = counts.into_iter().collect();
    let limit = usize::try_from(n).unwrap_or(usize::MAX).min(items.len());
    if limit == 0 {
        return String::new();
    }
    // Rank: count descending, then token ascending (a total order, so the
    // unstable algorithms below are deterministic).
    let rank = |a: &(&str, usize), b: &(&str, usize)| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0));
    if limit < items.len() {
        // Top-k selection is O(items); only the k survivors get sorted.
        items.select_nth_unstable_by(limit, rank);
        items.truncate(limit);
    }
    items.sort_unstable_by(rank);
    let mut out = String::new();
    for (i, (token, count)) in items.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(token);
        out.push(':');
        push_count(&mut out, *count as u64);
    }
    out
}

/// Two decimal digits per entry, indexed by the value 0..=99.
const DIGIT_PAIRS: [u8; 200] = {
    let mut table = [0u8; 200];
    let mut value = 0usize;
    while value < 100 {
        table[2 * value] = b'0' + (value / 10) as u8;
        table[2 * value + 1] = b'0' + (value % 10) as u8;
        value += 1;
    }
    table
};

/// Appends a decimal integer without allocating. Two digits are peeled off
/// per division (the classic itoa trick), halving the division chain that
/// dominates for full-width 64-bit values.
fn push_count(out: &mut String, count: u64) {
    // 20 digits cover every u64.
    let mut buffer = [0u8; 20];
    let mut value = count;
    let mut index = buffer.len();
    while value >= 100 {
        let pair = (value % 100) as usize;
        value /= 100;
        index -= 2;
        buffer[index] = DIGIT_PAIRS[2 * pair];
        buffer[index + 1] = DIGIT_PAIRS[2 * pair + 1];
    }
    if value >= 10 {
        let pair = value as usize;
        index -= 2;
        buffer[index] = DIGIT_PAIRS[2 * pair];
        buffer[index + 1] = DIGIT_PAIRS[2 * pair + 1];
    } else {
        index -= 1;
        buffer[index] = b'0' + value as u8;
    }
    // Only ASCII digits were written, so the slice is always valid UTF-8.
    if let Ok(digits) = std::str::from_utf8(&buffer[index..]) {
        out.push_str(digits);
    }
}

/// Character counts as a JSON object with one entry per distinct character,
/// ordered by count descending and then character ascending. Keys are escaped
/// like serde_json, so quotes, backslashes and control characters stay valid
/// JSON. Empty input yields "{}".
pub fn char_frequency(text: &str) -> String {
    let mut pairs: Vec<(char, usize)> = Vec::new();
    if text.is_ascii() {
        // ASCII: a fixed histogram instead of collecting and sorting chars.
        let mut counts = [0usize; 128];
        for &byte in text.as_bytes() {
            counts[byte as usize] += 1;
        }
        pairs.extend(
            counts
                .iter()
                .enumerate()
                .filter(|&(_, &count)| count > 0)
                .map(|(byte, &count)| (byte as u8 as char, count)),
        );
    } else {
        let mut chars: Vec<char> = text.chars().collect();
        chars.sort_unstable();
        for c in chars {
            if let Some((last, count)) = pairs.last_mut() {
                if *last == c {
                    *count += 1;
                    continue;
                }
            }
            pairs.push((c, 1));
        }
    }
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = String::from("{");
    for (i, &(c, count)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_json_key(&mut out, c);
        out.push(':');
        push_count(&mut out, count as u64);
    }
    out.push('}');
    out
}

/// Appends `c` as a JSON object key. Quote, backslash and C0 controls go
/// through serde_json itself so the bytes are exactly its escaping; the
/// common case writes the character between quotes directly.
fn push_json_key(out: &mut String, c: char) {
    if c == '"' || c == '\\' || (c as u32) < 0x20 {
        out.push_str(&serde_json::Value::from(c.to_string()).to_string());
    } else {
        out.push('"');
        out.push(c);
        out.push('"');
    }
}

/// Crude compressibility estimate in 0..1: the per-symbol entropy divided
/// by 8 (the entropy of uniform bytes). Lower means more compressible.
pub fn compression_estimate(text: &str) -> f64 {
    (shannon_entropy(text) / 8.0).clamp(0.0, 1.0)
}

/// Distinct characters divided by total characters; 0.0 for empty input.
pub fn unique_ratio(text: &str) -> f64 {
    // ASCII: a 256-slot table instead of a hashed set.
    if text.is_ascii() {
        if text.is_empty() {
            return 0.0;
        }
        let mut seen = [false; 256];
        let mut distinct = 0usize;
        for &byte in text.as_bytes() {
            let slot = &mut seen[byte as usize];
            if !*slot {
                *slot = true;
                distinct += 1;
            }
        }
        return distinct as f64 / text.len() as f64;
    }
    let mut total = 0usize;
    let mut distinct: FastSet<char> = FastSet::default();
    for c in text.chars() {
        total += 1;
        distinct.insert(c);
    }
    if total == 0 {
        0.0
    } else {
        distinct.len() as f64 / total as f64
    }
}

/// Edit distance (Levenshtein) between two symbol slices, capped at `cap`.
/// Common prefixes and suffixes are trimmed first (matching them never costs
/// an edit). Small remainders use a single DP row with an early cutoff; large
/// ones use Myers' bit-parallel algorithm, which is far faster there.
///
/// Generic over the symbol so ASCII text can go through `u8` (no `Vec<char>`
/// conversion and four times less memory per cell) while Unicode keeps
/// `char`.
fn edit_distance<T: Copy + Eq + Hash>(a: &[T], b: &[T], cap: usize) -> usize {
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut a = &a[start..];
    let mut b = &b[start..];
    while let (Some(x), Some(y)) = (a.last(), b.last()) {
        if x != y {
            break;
        }
        a = &a[..a.len() - 1];
        b = &b[..b.len() - 1];
    }
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    // Rows over the longer string, columns over the shorter one.
    let (rows, cols) = if a.len() < b.len() { (b, a) } else { (a, b) };
    // For small grids the plain DP has less setup overhead; the bit-parallel
    // algorithm wins as soon as the grid grows.
    if rows.len().saturating_mul(cols.len()) <= 4096 {
        edit_distance_dp(rows, cols, cap)
    } else {
        edit_distance_myers(cols, rows)
    }
}

/// One DP row with an early cutoff. The row minimum never decreases and the
/// final distance can never exceed `cap` (= longest input), so a row minimum
/// reaching `cap` means the answer is exactly `cap`.
fn edit_distance_dp<T: Copy + Eq>(rows: &[T], cols: &[T], cap: usize) -> usize {
    let mut prev: Vec<usize> = (0..=cols.len()).collect();
    let mut cur = vec![0usize; cols.len() + 1];
    for (i, &ca) in rows.iter().enumerate() {
        cur[0] = i + 1;
        let mut row_min = cur[0];
        for (j, &cb) in cols.iter().enumerate() {
            let cost = usize::from(ca != cb);
            let value = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
            cur[j + 1] = value;
            row_min = row_min.min(value);
        }
        if row_min >= cap {
            return cap;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[cols.len()]
}

/// Myers' bit-parallel edit distance: O(text length * ceil(m / 64)) word
/// operations for a pattern of `m` scalars. Exact (the same Levenshtein
/// distance as the DP), but with enough setup that the caller only uses it
/// for grids where it pays off.
fn edit_distance_myers<T: Copy + Eq + Hash>(pattern: &[T], text: &[T]) -> usize {
    let m = pattern.len();
    if m == 0 {
        return text.len();
    }
    let words = (m + 63) / 64;
    // Eq masks: one bitvector per distinct pattern scalar, packed flat so a
    // single allocation backs all of them.
    let mut slot_of: FastMap<T, usize> =
        FastMap::with_capacity_and_hasher(pattern.len(), BuildHasherDefault::default());
    let mut eq_masks: Vec<u64> = Vec::new();
    for (i, &c) in pattern.iter().enumerate() {
        let next = slot_of.len();
        let slot = *slot_of.entry(c).or_insert(next);
        if slot == next {
            eq_masks.resize(eq_masks.len() + words, 0);
        }
        eq_masks[slot * words + i / 64] |= 1u64 << (i % 64);
    }
    let zero = vec![0u64; words];
    let mut pv = vec![u64::MAX; words];
    let mut mv = vec![0u64; words];
    let mut xv = vec![0u64; words];
    let mut ph = vec![0u64; words];
    let mut mh = vec![0u64; words];
    let mut score = m as isize;
    let last_word = words - 1;
    let last_bit = 1u64 << ((m - 1) % 64);
    for &c in text {
        let eq = match slot_of.get(&c) {
            Some(&slot) => &eq_masks[slot * words..(slot + 1) * words],
            None => &zero,
        };
        // The addition propagates a carry from the low word to the high one.
        let mut carry = 0u64;
        for w in 0..words {
            let e = eq[w];
            xv[w] = e | mv[w];
            let (sum, overflow1) = (e & pv[w]).overflowing_add(pv[w]);
            let (sum, overflow2) = sum.overflowing_add(carry);
            let xh = (sum ^ pv[w]) | e;
            carry = u64::from(overflow1 || overflow2);
            ph[w] = mv[w] | !(xh | pv[w]);
            mh[w] = pv[w] & xh;
        }
        if ph[last_word] & last_bit != 0 {
            score += 1;
        }
        if mh[last_word] & last_bit != 0 {
            score -= 1;
        }
        // Shift left by one across all words; ph enters a 1 at bit 0.
        let mut ph_carry = 1u64;
        let mut mh_carry = 0u64;
        for w in 0..words {
            let (p, m) = (ph[w], mh[w]);
            ph[w] = (p << 1) | ph_carry;
            mh[w] = (m << 1) | mh_carry;
            ph_carry = p >> 63;
            mh_carry = m >> 63;
        }
        for w in 0..words {
            pv[w] = mh[w] | !(xv[w] | ph[w]);
            mv[w] = ph[w] & xv[w];
        }
    }
    // The score is the running edit distance and is non-negative at the end.
    score as usize
}

/// Normalized Levenshtein similarity: `1 - distance / max(len(a), len(b))`
/// in 0..1. Two empty strings are identical (1.0).
pub fn levenshtein_ratio(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    // ASCII (the common case): bytes are characters, so measure directly on
    // them instead of allocating two `Vec<char>`.
    if a.is_ascii() && b.is_ascii() {
        let (a, b) = (a.as_bytes(), b.as_bytes());
        let max_len = a.len().max(b.len());
        return 1.0 - edit_distance(a, b, max_len) as f64 / max_len as f64;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let max_len = a.len().max(b.len());
    if max_len == 0 {
        return 1.0;
    }
    1.0 - edit_distance(&a, &b, max_len) as f64 / max_len as f64
}

/// FNV-1a 64-bit offset basis and prime.
const FNV_OFFSET: u64 = 0xCBF2_9CE4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01B3;
/// Multiplier that spreads a seed into a distinct per-seed offset.
const FNV_SEED_MIX: u64 = 0x9E37_79B9_7F4A_7C15;

/// FNV-1a over `bytes`, starting from an arbitrary offset basis.
fn fnv1a_64_from(bytes: &[u8], offset: u64) -> u64 {
    let mut hash = offset;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// FNV-1a, 64-bit variant.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_from(bytes, FNV_OFFSET)
}

/// 64-bit SimHash of the whitespace tokens (FNV-1a per token), returned as
/// the signed i64 reinterpretation of the bit pattern. Order-independent;
/// empty input yields 0. A bit whose weight is exactly 0 resolves to 0, so
/// the result is deterministic. Intended for near-duplicate detection, not
/// for cryptographic use.
pub fn simhash(text: &str) -> i64 {
    let mut hashes: Vec<u64> = text
        .split_whitespace()
        .map(|token| fnv1a_64(token.as_bytes()))
        .collect();
    let total = hashes.len() as i64;
    if total == 0 {
        return 0;
    }
    // Identical tokens have identical hashes, so grouping equal hashes and
    // weighting them by multiplicity is exactly equivalent to the naive
    // per-token loop, while touching each bit only once per distinct hash.
    hashes.sort_unstable();
    // Start from "every bit unset" (-total) and add 2 per set occurrence:
    // weight = 2 * set_count - total.
    let mut weights = [-total; 64];
    let mut i = 0;
    while i < hashes.len() {
        let hash = hashes[i];
        let mut j = i + 1;
        while j < hashes.len() && hashes[j] == hash {
            j += 1;
        }
        let multiplicity = (j - i) as i64;
        let mut bits = hash;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            weights[bit] += 2 * multiplicity;
            bits &= bits - 1;
        }
        i = j;
    }
    let mut out: u64 = 0;
    for (bit, &weight) in weights.iter().enumerate() {
        if weight > 0 {
            out |= 1u64 << bit;
        }
    }
    out as i64
}

/// MinHash signature as `h0|h1|...`, one minimum hash of the whitespace
/// tokens per seed. Each distinct token is hashed once and every seed is
/// derived from that single hash, so the byte walk does not repeat per seed.
/// `n` is clamped to 1..=256; `n <= 0` or empty input yields
/// "". Order-independent and duplicate-insensitive.
pub fn minhash_signature(text: &str, n: i64) -> String {
    if n <= 0 {
        return String::new();
    }
    let n = n.min(256) as usize;
    // Deduplicate with a hash set (no sort) and hash each distinct token once.
    let mut seen: FastSet<&str> =
        FastSet::with_capacity_and_hasher(16, BuildHasherDefault::default());
    let mut bases: Vec<u64> = Vec::new();
    for token in split_tokens(text) {
        if seen.insert(token) {
            bases.push(fnv1a_64(token.as_bytes()));
        }
    }
    if bases.is_empty() {
        return String::new();
    }
    // Hoist the per-seed offsets out of the token loop.
    let mut offsets = [0u64; 256];
    for (seed, offset) in offsets.iter_mut().enumerate() {
        *offset = (seed as u64).wrapping_mul(FNV_SEED_MIX);
    }
    let mut mins = [u64::MAX; 256];
    for (min, &offset) in mins.iter_mut().zip(offsets.iter()).take(n) {
        let mut best = u64::MAX;
        for &base in &bases {
            let hash = seed_hash(base, offset);
            if hash < best {
                best = hash;
            }
        }
        *min = best;
    }
    let mut out = String::with_capacity(n * 21);
    for (i, &min) in mins.iter().take(n).enumerate() {
        if i > 0 {
            out.push('|');
        }
        push_count(&mut out, min);
    }
    out
}

/// Derives the per-seed hash from a base hash already computed for the token:
/// the seed offset is XORed in, then one odd multiply spreads it so the
/// seeded functions behave like independent permutations for MinHash.
#[inline]
fn seed_hash(base: u64, offset: u64) -> u64 {
    (base ^ offset).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    #[test]
    fn entropy_and_compression_estimate() -> Result<()> {
        let db = setup()?;
        let e: f64 = db.query_row("SELECT entropy_bits('aabb')", [], |row| row.get(0))?;
        assert!((e - 4.0).abs() < 1e-9);
        let e0: f64 = db.query_row("SELECT entropy_bits('')", [], |row| row.get(0))?;
        assert_eq!(e0, 0.0);
        let c: f64 = db.query_row("SELECT compression_estimate('aaaa')", [], |row| row.get(0))?;
        assert_eq!(c, 0.0);
        let c2: f64 = db.query_row("SELECT compression_estimate('ab')", [], |row| row.get(0))?;
        assert!((c2 - 0.125).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn hamming_and_token_similarity() -> Result<()> {
        let db = setup()?;
        let h: i64 = db.query_row("SELECT hamming_hex('ff', '00')", [], |row| row.get(0))?;
        assert_eq!(h, 8);
        let h2: i64 = db.query_row("SELECT hamming_hex('ff', 'fff')", [], |row| row.get(0))?;
        assert_eq!(h2, 1);
        let j: f64 = db.query_row("SELECT jaccard_tokens('a b c', 'b c d')", [], |row| {
            row.get(0)
        })?;
        assert!((j - 0.5).abs() < 1e-9);
        let j0: f64 = db.query_row("SELECT jaccard_tokens('', '')", [], |row| row.get(0))?;
        assert_eq!(j0, 1.0);
        let cos: f64 = db.query_row("SELECT cosine_tokens('a b', 'b a')", [], |row| row.get(0))?;
        assert!((cos - 1.0).abs() < 1e-9);
        let cos0: f64 = db.query_row("SELECT cosine_tokens('a', 'b')", [], |row| row.get(0))?;
        assert_eq!(cos0, 0.0);
        Ok(())
    }

    #[test]
    fn hamming_hex_handles_odd_lengths_and_non_hex() -> Result<()> {
        let db = setup()?;
        // Odd length: one extra nibble is a one-bit penalty.
        let odd: i64 = db.query_row("SELECT hamming_hex('abc', 'ab')", [], |row| row.get(0))?;
        assert_eq!(odd, 1);
        // Non-hex characters are ignored entirely.
        let junk: i64 = db.query_row("SELECT hamming_hex('zz', 'zz')", [], |row| row.get(0))?;
        assert_eq!(junk, 0);
        let junk_vs_empty: i64 =
            db.query_row("SELECT hamming_hex('zz', '')", [], |row| row.get(0))?;
        assert_eq!(junk_vs_empty, 0);
        let empty: i64 = db.query_row("SELECT hamming_hex('', '')", [], |row| row.get(0))?;
        assert_eq!(empty, 0);
        Ok(())
    }

    #[test]
    fn term_frequency_and_char_frequency() -> Result<()> {
        let db = setup()?;
        let tf: String = db.query_row("SELECT tf_most_common('b a b c b a', 2)", [], |row| {
            row.get(0)
        })?;
        assert_eq!(tf, "b:3|a:2");
        let tf0: String = db.query_row("SELECT tf_most_common('a', 0)", [], |row| row.get(0))?;
        assert_eq!(tf0, "");
        // n arrives as REAL from SQLite and is truncated toward zero.
        let tf_real: String =
            db.query_row("SELECT tf_most_common('b a b c b a', 2.5)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(tf_real, "b:3|a:2");
        // Equal counts are ordered by token, deterministically.
        let tf_tie: String =
            db.query_row("SELECT tf_most_common('b a', 2)", [], |row| row.get(0))?;
        assert_eq!(tf_tie, "a:1|b:1");
        let cf: String = db.query_row("SELECT char_frequency('aba')", [], |row| row.get(0))?;
        assert_eq!(cf, "{\"a\":2,\"b\":1}");
        // Count-descending order is honored even when it differs from
        // character order.
        let cf_order: String =
            db.query_row("SELECT char_frequency('bba')", [], |row| row.get(0))?;
        assert_eq!(cf_order, "{\"b\":2,\"a\":1}");
        // Keys are JSON-escaped.
        let cf_quote: String =
            db.query_row(r#"SELECT char_frequency('a"b')"#, [], |row| row.get(0))?;
        assert_eq!(cf_quote, "{\"\\\"\":1,\"a\":1,\"b\":1}");
        let cf_unicode: String =
            db.query_row("SELECT char_frequency('ああい')", [], |row| row.get(0))?;
        assert_eq!(cf_unicode, "{\"あ\":2,\"い\":1}");
        let cf0: String = db.query_row("SELECT char_frequency('')", [], |row| row.get(0))?;
        assert_eq!(cf0, "{}");
        Ok(())
    }

    #[test]
    fn unique_ratio_counts_distinct_chars() -> Result<()> {
        let db = setup()?;
        let r: f64 = db.query_row("SELECT unique_ratio('aabb')", [], |row| row.get(0))?;
        assert!((r - 0.5).abs() < 1e-9);
        let r1: f64 = db.query_row("SELECT unique_ratio('abc')", [], |row| row.get(0))?;
        assert!((r1 - 1.0).abs() < 1e-9);
        let r0: f64 = db.query_row("SELECT unique_ratio('')", [], |row| row.get(0))?;
        assert_eq!(r0, 0.0);
        Ok(())
    }

    #[test]
    fn empty_inputs_never_divide_by_zero() -> Result<()> {
        let db = setup()?;
        let j: f64 = db.query_row("SELECT jaccard_tokens('', 'x')", [], |row| row.get(0))?;
        assert_eq!(j, 0.0);
        let d: f64 = db.query_row("SELECT dice_coefficient('', 'x')", [], |row| row.get(0))?;
        assert_eq!(d, 0.0);
        let d0: f64 = db.query_row("SELECT dice_coefficient('', '')", [], |row| row.get(0))?;
        assert_eq!(d0, 1.0);
        let c: f64 = db.query_row("SELECT cosine_tokens('', '')", [], |row| row.get(0))?;
        assert_eq!(c, 0.0);
        let l: f64 = db.query_row("SELECT levenshtein_ratio('', '')", [], |row| row.get(0))?;
        assert_eq!(l, 1.0);
        let e: f64 = db.query_row("SELECT entropy_bits('')", [], |row| row.get(0))?;
        assert_eq!(e, 0.0);
        Ok(())
    }

    #[test]
    fn dice_and_levenshtein_ratio() -> Result<()> {
        let db = setup()?;
        // Multiset Dice: overlap min(a:2,b:1 / a:1,b:2) = 2, total = 6.
        let d: f64 = db.query_row("SELECT dice_coefficient('a b a', 'a b b')", [], |row| {
            row.get(0)
        })?;
        assert!((d - 2.0 / 3.0).abs() < 1e-9);
        let r: f64 = db.query_row("SELECT levenshtein_ratio('kitten', 'sitting')", [], |row| {
            row.get(0)
        })?;
        assert!((r - (1.0 - 3.0 / 7.0)).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn hamming_text_counts_characters_not_bytes() -> Result<()> {
        let db = setup()?;
        let h: i64 = db.query_row("SELECT hamming_text('abc', 'abd')", [], |row| row.get(0))?;
        assert_eq!(h, 1);
        let h2: i64 = db.query_row("SELECT hamming_text('ab', 'abcd')", [], |row| row.get(0))?;
        assert_eq!(h2, 2);
        // 'い' and 'う' differ in all three UTF-8 bytes but are one character.
        let h3: i64 = db.query_row("SELECT hamming_text('あい', 'あう')", [], |row| {
            row.get(0)
        })?;
        assert_eq!(h3, 1);
        Ok(())
    }

    #[test]
    fn token_overlap_ratio_uses_the_smaller_set() -> Result<()> {
        let db = setup()?;
        let o: f64 = db.query_row("SELECT token_overlap_ratio('a b c', 'b c d')", [], |row| {
            row.get(0)
        })?;
        assert!((o - 2.0 / 3.0).abs() < 1e-9);
        // A fully contained smaller set scores 1.0.
        let contained: f64 =
            db.query_row("SELECT token_overlap_ratio('a b', 'a b c d')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(contained, 1.0);
        // Empty conventions match the other set metrics.
        let both_empty: f64 =
            db.query_row("SELECT token_overlap_ratio('', '')", [], |row| row.get(0))?;
        assert_eq!(both_empty, 1.0);
        let one_empty: f64 =
            db.query_row("SELECT token_overlap_ratio('', 'x')", [], |row| row.get(0))?;
        assert_eq!(one_empty, 0.0);
        Ok(())
    }

    #[test]
    fn simhash_and_minhash_are_deterministic() -> Result<()> {
        let db = setup()?;
        let h1: i64 = db.query_row("SELECT simhash('a b c')", [], |row| row.get(0))?;
        let h2: i64 = db.query_row("SELECT simhash('a b c')", [], |row| row.get(0))?;
        assert_eq!(h1, h2);
        // Token order does not matter.
        let h3: i64 = db.query_row("SELECT simhash('c b a')", [], |row| row.get(0))?;
        assert_eq!(h1, h3);
        let h0: i64 = db.query_row("SELECT simhash('')", [], |row| row.get(0))?;
        assert_eq!(h0, 0);
        let m1: String = db.query_row("SELECT minhash_signature('a b c', 3.0)", [], |row| {
            row.get(0)
        })?;
        assert_eq!(m1.split('|').count(), 3);
        let m2: String =
            db.query_row("SELECT minhash_signature('c b a', 3)", [], |row| row.get(0))?;
        assert_eq!(m1, m2);
        let m0: String = db.query_row("SELECT minhash_signature('a b c', -1)", [], |row| {
            row.get(0)
        })?;
        assert_eq!(m0, "");
        let me: String = db.query_row("SELECT minhash_signature('', 3)", [], |row| row.get(0))?;
        assert_eq!(me, "");
        Ok(())
    }

    #[test]
    fn null_arguments_are_reported_as_errors() -> Result<()> {
        let db = setup()?;
        assert!(db
            .query_row("SELECT entropy_bits(NULL)", [], |row| row.get::<_, f64>(0))
            .is_err());
        assert!(db
            .query_row("SELECT tf_most_common('a', NULL)", [], |row| row
                .get::<_, String>(0))
            .is_err());
        assert!(db
            .query_row("SELECT minhash_signature('a', NULL)", [], |row| row
                .get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn multibyte_and_boundary_inputs() -> Result<()> {
        let db = setup()?;
        // Entropy counts Unicode scalars, not bytes: 'ああいい' has the same
        // distribution as 'aabb' (bit-for-bit, multibyte or not).
        let e_ascii: f64 = db.query_row("SELECT entropy_bits('aabb')", [], |row| row.get(0))?;
        let e_wide: f64 =
            db.query_row("SELECT entropy_bits('ああいい')", [], |row| row.get(0))?;
        assert_eq!(e_ascii, e_wide);
        let e_one: f64 = db.query_row("SELECT entropy_bits('あああ')", [], |row| row.get(0))?;
        assert_eq!(e_one, 0.0);
        // Mixed ASCII + multibyte text.
        let e_mixed: f64 = db.query_row("SELECT entropy_bits('aあaあ')", [], |row| row.get(0))?;
        assert_eq!(e_mixed, 4.0);

        // Uppercase hex is accepted, multibyte junk is ignored, and the odd
        // nibble counts as a one-bit length penalty.
        let h: i64 = db.query_row("SELECT hamming_hex('FFa', 'ffA0')", [], |row| row.get(0))?;
        assert_eq!(h, 1);
        let h_junk: i64 = db.query_row("SELECT hamming_hex('あ1', '1')", [], |row| row.get(0))?;
        assert_eq!(h_junk, 0);
        let h_empty: i64 = db.query_row("SELECT hamming_text('', '')", [], |row| row.get(0))?;
        assert_eq!(h_empty, 0);

        // Token functions treat whitespace-only input as empty.
        let j: f64 = db.query_row("SELECT jaccard_tokens('   ', '')", [], |row| row.get(0))?;
        assert_eq!(j, 1.0);
        let c: f64 = db.query_row("SELECT cosine_tokens('   ', '  ')", [], |row| row.get(0))?;
        assert_eq!(c, 0.0);
        let d: f64 = db.query_row("SELECT dice_coefficient('   ', '')", [], |row| row.get(0))?;
        assert_eq!(d, 1.0);

        // tf_most_common: n beyond the distinct count, n = 1 and n <= 0.
        let tf_all: String =
            db.query_row("SELECT tf_most_common('b a b', 100)", [], |row| row.get(0))?;
        assert_eq!(tf_all, "b:2|a:1");
        let tf_one: String =
            db.query_row("SELECT tf_most_common('b a', 1)", [], |row| row.get(0))?;
        assert_eq!(tf_one, "a:1");
        let tf_neg: String =
            db.query_row("SELECT tf_most_common('a b', -5)", [], |row| row.get(0))?;
        assert_eq!(tf_neg, "");

        // Levenshtein trims equal prefixes/suffixes but still measures the
        // middle: 'あいう' vs 'あいえ' differ in exactly one scalar.
        let l: f64 = db.query_row(
            "SELECT levenshtein_ratio('あいう', 'あいえ')",
            [],
            |row| row.get(0),
        )?;
        assert!((l - (1.0 - 1.0 / 3.0)).abs() < 1e-12);
        let l_same: f64 =
            db.query_row("SELECT levenshtein_ratio('abcdef', 'abcdef')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(l_same, 1.0);

        // MinHash ignores duplicates (a minimum cannot change) and clamps n.
        let m_dup: String =
            db.query_row("SELECT minhash_signature('a a b', 5)", [], |row| row.get(0))?;
        let m_set: String =
            db.query_row("SELECT minhash_signature('b a', 5)", [], |row| row.get(0))?;
        assert_eq!(m_dup, m_set);
        let m_clamped: String =
            db.query_row("SELECT minhash_signature('a b c', 300)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(m_clamped.split('|').count(), 256);
        let m_zero: String =
            db.query_row("SELECT minhash_signature('a b c', 0)", [], |row| row.get(0))?;
        assert_eq!(m_zero, "");

        // SimHash is order-independent even with repeated tokens.
        let s1: i64 = db.query_row("SELECT simhash('a b a c')", [], |row| row.get(0))?;
        let s2: i64 = db.query_row("SELECT simhash('c a b a')", [], |row| row.get(0))?;
        assert_eq!(s1, s2);

        // unique_ratio counts scalars, not bytes.
        let u: f64 = db.query_row("SELECT unique_ratio('ああい')", [], |row| row.get(0))?;
        assert!((u - 2.0 / 3.0).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn myers_edit_distance_matches_dp() {
        fn reference(a: &[char], b: &[char]) -> usize {
            let mut prev: Vec<usize> = (0..=b.len()).collect();
            let mut cur = vec![0usize; b.len() + 1];
            for (i, &ca) in a.iter().enumerate() {
                cur[0] = i + 1;
                for (j, &cb) in b.iter().enumerate() {
                    let cost = usize::from(ca != cb);
                    cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
                }
                std::mem::swap(&mut prev, &mut cur);
            }
            prev[b.len()]
        }
        let alphabet = ['a', 'b', 'あ', '漢', ' ', '😀'];
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let next = |state: &mut u64| {
            *state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (*state >> 33) as usize
        };
        // Random multibyte cases, mostly longer than one 64-bit word.
        for _ in 0..200 {
            let la = next(&mut state) % 140;
            let lb = next(&mut state) % 140;
            let a: Vec<char> = (0..la)
                .map(|_| alphabet[next(&mut state) % alphabet.len()])
                .collect();
            let b: Vec<char> = (0..lb)
                .map(|_| alphabet[next(&mut state) % alphabet.len()])
                .collect();
            assert_eq!(reference(&a, &b), edit_distance_myers(&a, &b));
        }
        // Exact word boundaries and the DP/Myers dispatcher.
        for &len in &[1usize, 63, 64, 65, 128, 129] {
            let a: Vec<char> = (0..len).map(|i| (b'a' + (i % 5) as u8) as char).collect();
            let b: Vec<char> = (0..len + 3)
                .map(|i| (b'a' + (i % 7) as u8) as char)
                .collect();
            assert_eq!(reference(&a, &b), edit_distance_myers(&a, &b));
            let cap = a.len().max(b.len());
            assert_eq!(reference(&a, &b), edit_distance(&a, &b, cap));
        }
    }
}
