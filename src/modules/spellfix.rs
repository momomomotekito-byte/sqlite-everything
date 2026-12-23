//! Spelling helpers: weighted edit distance, dictionary suggestions,
//! similarity scores, phonetic codes (Caverphone 2.0, Metaphone, NYSIIS),
//! a normalized fuzzy ratio and character entropy.
//!
//! Every helper is exposed as a deterministic SQLite scalar function by
//! [`register`]. Only `std` and `rusqlite` are used, and all text handling is
//! char-based, so multi-byte input such as Japanese is never split.
//!
//! Performance: the phonetic encoders rewrite one reusable ASCII byte buffer
//! (plus a scratch buffer) instead of allocating a fresh `String` for every
//! rewrite rule, and the distance helpers keep a single DP row over the
//! shorter string, optionally abandoning rows that already exceed a cutoff.

use crate::util::{flags, int, s};
use std::collections::BTreeMap;

/// Register all spelling helpers on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("editdist_weighted", 5, flags(), |ctx| {
        Ok(editdist_weighted(
            &s(ctx, 0)?,
            &s(ctx, 1)?,
            int(ctx, 2)?,
            int(ctx, 3)?,
            int(ctx, 4)?,
        ))
    })?;
    db.create_scalar_function("spell_suggest", 3, flags(), |ctx| {
        Ok(spell_suggest(&s(ctx, 0)?, &s(ctx, 1)?, int(ctx, 2)?))
    })?;
    db.create_scalar_function("spell_score", 2, flags(), |ctx| {
        Ok(spell_score(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("caverphone", 1, flags(), |ctx| Ok(caverphone(&s(ctx, 0)?)))?;
    db.create_scalar_function("metaphone", 1, flags(), |ctx| Ok(metaphone(&s(ctx, 0)?)))?;
    db.create_scalar_function("nysiis", 1, flags(), |ctx| Ok(nysiis(&s(ctx, 0)?)))?;
    db.create_scalar_function("fuzzy_ratio", 2, flags(), |ctx| {
        Ok(fuzzy_ratio(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("text_entropy", 1, flags(), |ctx| {
        Ok(text_entropy(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Weighted Levenshtein distance between `a` and `b`, counted in characters.
///
/// `insert_cost` is paid for every character inserted into `a`,
/// `delete_cost` for every character deleted from `a`, and `replace_cost` for
/// every substitution; equal characters cost nothing. Costs may be negative,
/// and all arithmetic saturates instead of overflowing.
///
/// The DP row follows the shorter string, swapping `insert_cost` and
/// `delete_cost` when the strings are swapped (the transformation direction
/// flips with them), so memory is `O(min(len(a), len(b)))`. Pure-ASCII input
/// is compared byte by byte without collecting either string into a `Vec`.
pub fn editdist_weighted(
    a: &str,
    b: &str,
    insert_cost: i64,
    delete_cost: i64,
    replace_cost: i64,
) -> i64 {
    if a.is_ascii() && b.is_ascii() {
        editdist_dp(
            a.as_bytes(),
            b.as_bytes(),
            insert_cost,
            delete_cost,
            replace_cost,
        )
    } else {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        editdist_dp(&a, &b, insert_cost, delete_cost, replace_cost)
    }
}

/// Suggest spelling corrections for `word` from a comma-separated dictionary.
///
/// Candidates are ranked by edit distance (ascending) and then
/// lexicographically. Each result is `word:score`, where `score` is the
/// [`spell_score`] similarity formatted with four decimals; results are joined
/// with `|`. `max_results` is clamped to `1..=100`, blank entries are ignored
/// and duplicate dictionary words are reported once.
///
/// Only the best `max_results` candidates are kept (in a bounded heap), and
/// each distance computation stops as soon as it cannot beat the worst kept
/// candidate, so large dictionaries stay cheap.
pub fn spell_suggest(word: &str, dictionary: &str, max_results: i64) -> String {
    let limit = match usize::try_from(max_results.clamp(1, 100)) {
        Ok(limit) => limit,
        Err(_) => 1,
    };
    let mut entries: Vec<&str> = dictionary
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    entries.sort_unstable();
    entries.dedup();
    let word_len = char_len(word);
    // Max-heap of the best (distance, word) pairs: the root is the worst one
    // kept, which is exactly the cutoff for the bounded distance below.
    let mut best: std::collections::BinaryHeap<(usize, &str)> =
        std::collections::BinaryHeap::with_capacity(limit);
    for entry in entries {
        let cutoff = if best.len() >= limit {
            best.peek().map_or(usize::MAX, |worst| worst.0)
        } else {
            usize::MAX
        };
        // The character-count difference is a lower bound for Levenshtein.
        if word_len.abs_diff(char_len(entry)) > cutoff {
            continue;
        }
        let distance = editdist_bounded(word, entry, cutoff);
        if distance > cutoff {
            continue;
        }
        if best.len() < limit {
            best.push((distance, entry));
        } else if let Some(worst) = best.peek().copied() {
            if (distance, entry) < worst {
                best.pop();
                best.push((distance, entry));
            }
        }
    }
    let mut ranked: Vec<(usize, &str)> = best.into_vec();
    ranked.sort_unstable();
    let mut out = String::new();
    for (rank, &(distance, entry)) in ranked.iter().take(limit).enumerate() {
        if rank > 0 {
            out.push('|');
        }
        out.push_str(entry);
        out.push(':');
        let score = normalized_score(word_len, distance, char_len(entry));
        out.push_str(&format!("{:.4}", score));
    }
    out
}

/// Similarity between `word` and `candidate` in `0.0..=1.0`.
///
/// One minus the character Levenshtein distance divided by the longer length;
/// two empty strings are `1.0`.
pub fn spell_score(word: &str, candidate: &str) -> f64 {
    let distance = editdist_weighted(word, candidate, 1, 1, 1);
    let max_len = char_len(word).max(char_len(candidate));
    if max_len == 0 {
        return 1.0;
    }
    (1.0 - distance as f64 / max_len as f64).clamp(0.0, 1.0)
}

/// Normalized Levenshtein ratio in `0.0..=1.0`.
///
/// Identical to [`spell_score`]: `1 - distance / max length`, with `1.0` for
/// two empty strings.
pub fn fuzzy_ratio(a: &str, b: &str) -> f64 {
    spell_score(a, b)
}

/// Caverphone 2.0 phonetic code (also known as Caverphone Revisited).
///
/// Non-letters are dropped, the code is padded with `1`s and truncated to ten
/// characters, so empty or non-Latin input yields `"1111111111"`.
pub fn caverphone(word: &str) -> String {
    // Every rewrite below is length-preserving, so a small stack buffer covers
    // ordinary words; only very long input spills to the heap.
    let mut stack = [0u8; CV_STACK_CAP];
    let mut len = 0usize;
    let mut spill: Option<Vec<u8>> = None;
    for b in word.bytes() {
        if !b.is_ascii_alphabetic() {
            continue;
        }
        let c = b.to_ascii_lowercase();
        if let Some(v) = spill.as_mut() {
            v.push(c);
        } else if len < CV_STACK_CAP {
            stack[len] = c;
            len += 1;
        } else {
            let mut v = Vec::with_capacity(word.len() + 10);
            v.extend_from_slice(&stack[..len]);
            v.push(c);
            spill = Some(v);
        }
    }
    if let Some(mut v) = spill {
        let total = v.len();
        let n = caverphone_core(&mut v, total);
        caverphone_code(&v[..n])
    } else {
        let n = caverphone_core(&mut stack, len);
        caverphone_code(&stack[..n])
    }
}

/// Stack capacity for the Caverphone working buffer.
const CV_STACK_CAP: usize = 64;

const fn cv_build_map(pairs: &[(u8, u8)]) -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = i as u8;
        i += 1;
    }
    let mut k = 0;
    while k < pairs.len() {
        table[pairs[k].0 as usize] = pairs[k].1;
        k += 1;
    }
    table
}

// Consecutive 1:1 rewrites composed into one lookup table each.
const CV_MAP_CQXV: [u8; 256] =
    cv_build_map(&[(b'c', b'k'), (b'q', b'k'), (b'x', b'k'), (b'v', b'f')]);
const CV_MAP_D: [u8; 256] = cv_build_map(&[(b'd', b't')]);
const CV_MAP_B: [u8; 256] = cv_build_map(&[(b'b', b'p')]);
const CV_MAP_Z: [u8; 256] = cv_build_map(&[(b'z', b's')]);
const CV_MAP_VOWEL_J: [u8; 256] = cv_build_map(&[
    (b'a', b'3'),
    (b'e', b'3'),
    (b'i', b'3'),
    (b'o', b'3'),
    (b'u', b'3'),
    (b'j', b'y'),
]);
const CV_MAP_G: [u8; 256] = cv_build_map(&[(b'g', b'k')]);

/// Run the Caverphone 2.0 rewrite pipeline in place on `buf[..len]`.
///
/// Rules keep their specification order, but runs that do not interact are
/// fused: the seven duplicate-letter collapses become one pass, and each of
/// the `w`/`h`/`r`/`l` groups (context rule + suffix rule + plain map) becomes
/// one pass. Returns the final length.
fn caverphone_core(buf: &mut [u8], len: usize) -> usize {
    let mut len = len;
    if len == 0 {
        return 0;
    }
    if buf[len - 1] == b'e' {
        len -= 1;
    }
    if len == 0 {
        return 0;
    }
    {
        let b = &mut buf[..len];
        // Special start and end sequences.
        cv_prefix(b, b"cough", b"cou2f");
        cv_prefix(b, b"rough", b"rou2f");
        cv_prefix(b, b"tough", b"tou2f");
        cv_prefix(b, b"enough", b"enou2f");
        cv_prefix(b, b"trough", b"trou2f");
        cv_prefix(b, b"gn", b"2n");
        cv_suffix(b, b"mb", b"m2");
        // Letter rewrites, in the order the specification lists them.
        cv_replace(b, b"cq", b"2q");
        cv_replace(b, b"ci", b"si");
        cv_replace(b, b"ce", b"se");
        cv_replace(b, b"cy", b"sy");
        cv_replace(b, b"tch", b"2ch");
        cv_translate(b, &CV_MAP_CQXV); // c,q,x -> k and v -> f
        cv_replace(b, b"dg", b"2g");
        cv_replace(b, b"tio", b"sio");
        cv_replace(b, b"tia", b"sia");
        cv_translate(b, &CV_MAP_D);
        cv_replace(b, b"ph", b"fh");
        cv_translate(b, &CV_MAP_B);
        cv_replace(b, b"sh", b"s2");
        cv_translate(b, &CV_MAP_Z);
        // A leading vowel becomes a literal 'A'.
        if matches!(b[0], b'a' | b'e' | b'i' | b'o' | b'u') {
            b[0] = b'A';
        }
        cv_translate(b, &CV_MAP_VOWEL_J); // vowels -> 3, j -> y

        // y3->Y3 / y->A at the start, then y->3 everywhere else.
        for i in 0..b.len() {
            if b[i] == b'y' {
                if i == 0 {
                    if b.get(1) == Some(&b'3') {
                        b[0] = b'Y';
                    } else {
                        b[0] = b'A';
                    }
                } else {
                    b[i] = b'3';
                }
            }
        }
        cv_replace(b, b"3gh3", b"3kh3");
        cv_replace(b, b"gh", b"22");
        cv_translate(b, &CV_MAP_G);
    }
    len = cv_collapse_phonetic(buf, len);
    {
        let b = &mut buf[..len];
        // w3->W3, wh3->Wh3, suffix w->3, w->2 fused into one scan.
        for i in 0..b.len() {
            if b[i] == b'w' {
                if b.get(i + 1) == Some(&b'3')
                    || (b.get(i + 1) == Some(&b'h') && b.get(i + 2) == Some(&b'3'))
                {
                    b[i] = b'W';
                } else if i + 1 == b.len() {
                    b[i] = b'3';
                } else {
                    b[i] = b'2';
                }
            }
        }
        // prefix h->A, then h->2.
        for i in 0..b.len() {
            if b[i] == b'h' {
                b[i] = if i == 0 { b'A' } else { b'2' };
            }
        }
        // r3->R3, suffix r->3, r->2 (sees the 3 produced by w).
        for i in 0..b.len() {
            if b[i] == b'r' {
                if b.get(i + 1) == Some(&b'3') {
                    b[i] = b'R';
                } else if i + 1 == b.len() {
                    b[i] = b'3';
                } else {
                    b[i] = b'2';
                }
            }
        }
        // l3->L3, suffix l->3, l->2 (sees the 3 produced by r).
        for i in 0..b.len() {
            if b[i] == b'l' {
                if b.get(i + 1) == Some(&b'3') {
                    b[i] = b'L';
                } else if i + 1 == b.len() {
                    b[i] = b'3';
                } else {
                    b[i] = b'2';
                }
            }
        }
    }
    len = cv_remove_byte(buf, len, b'2');
    if len > 0 && buf[len - 1] == b'3' {
        buf[len - 1] = b'A';
    }
    cv_remove_byte(buf, len, b'3')
}

fn cv_translate(buf: &mut [u8], table: &[u8; 256]) {
    for b in buf.iter_mut() {
        *b = table[*b as usize];
    }
}

fn cv_prefix(buf: &mut [u8], from: &[u8], to: &[u8]) {
    if from.is_empty() || from.len() != to.len() || !buf.starts_with(from) {
        return;
    }
    buf[..to.len()].copy_from_slice(to);
}

fn cv_suffix(buf: &mut [u8], from: &[u8], to: &[u8]) {
    if from.is_empty() || from.len() != to.len() || !buf.ends_with(from) {
        return;
    }
    let at = buf.len() - from.len();
    buf[at..].copy_from_slice(to);
}

/// Replace every non-overlapping occurrence of the equal-length `from`.
fn cv_replace(buf: &mut [u8], from: &[u8], to: &[u8]) {
    let width = from.len();
    if width == 0 || width != to.len() {
        return;
    }
    if width == 1 {
        let needle = from[0];
        let replacement = to[0];
        for b in buf.iter_mut() {
            if *b == needle {
                *b = replacement;
            }
        }
        return;
    }
    let first = from[0];
    let mut i = 0usize;
    while i + width <= buf.len() {
        match buf[i..].iter().position(|&b| b == first) {
            Some(offset) => i += offset,
            None => break,
        }
        if i + width > buf.len() {
            break;
        }
        if &buf[i..i + width] == from {
            buf[i..i + width].copy_from_slice(to);
            i += width;
        } else {
            i += 1;
        }
    }
}

/// Collapse runs of s/t/p/k/f/m/n to one uppercase letter, in one pass.
fn cv_collapse_phonetic(buf: &mut [u8], len: usize) -> usize {
    let mut write = 0usize;
    let mut prev = 0u8;
    for read in 0..len {
        let c = buf[read];
        let upper = match c {
            b's' => b'S',
            b't' => b'T',
            b'p' => b'P',
            b'k' => b'K',
            b'f' => b'F',
            b'm' => b'M',
            b'n' => b'N',
            _ => 0,
        };
        if upper != 0 {
            if read == 0 || prev != c {
                buf[write] = upper;
                write += 1;
            }
        } else {
            buf[write] = c;
            write += 1;
        }
        prev = c;
    }
    write
}

fn cv_remove_byte(buf: &mut [u8], len: usize, target: u8) -> usize {
    let mut write = 0usize;
    for read in 0..len {
        let c = buf[read];
        if c != target {
            buf[write] = c;
            write += 1;
        }
    }
    write
}

/// Simplified Metaphone phonetic code, capped at four characters.
///
/// Implements the classic English rules: silent initial letters (`KN`,
/// `WR`, `GN`, `PN`, `AE`), `WH` -> `W`, initial `X` -> `S`, context-sensitive
/// `C`/`G`/`S`/`T`, `PH` -> `F`, `TH` -> `0`, `X` -> `KS`, dropped vowels
/// (except at the start) and collapsed duplicate letters. Non-letters are
/// ignored.
pub fn metaphone(word: &str) -> String {
    let mut letters: Vec<u8> = Vec::with_capacity(word.len());
    for b in word.bytes() {
        if b.is_ascii_alphabetic() {
            letters.push(b.to_ascii_uppercase());
        }
    }
    if letters.is_empty() {
        return String::new();
    }
    if letters.len() == 1 {
        return (letters[0] as char).to_string();
    }
    // Initial letter pairs that behave specially.
    match (letters[0], letters[1]) {
        (b'A', b'E') | (b'G', b'N') | (b'K', b'N') | (b'P', b'N') | (b'W', b'R') => {
            letters.remove(0);
        }
        (b'W', b'H') => {
            letters[1] = b'W';
            letters.remove(0);
        }
        (b'X', _) => {
            letters[0] = b'S';
        }
        _ => {}
    }
    let mut code = String::with_capacity(4);
    let mut n = 0usize;
    while code.len() < 4 && n < letters.len() {
        let current = letters[n];
        let previous = if n > 0 {
            letters.get(n - 1).copied()
        } else {
            None
        };
        let next = letters.get(n + 1).copied();
        let after_next = letters.get(n + 2).copied();
        let at_end = n + 1 == letters.len();
        if previous == Some(current) && current != b'C' {
            n += 1;
            continue;
        }
        match current {
            b'A' | b'E' | b'I' | b'O' | b'U' => {
                if n == 0 {
                    code.push(current as char);
                }
            }
            b'B' => {
                // Silent in a final "MB".
                if !(previous == Some(b'M') && at_end) {
                    code.push('B');
                }
            }
            b'C' => {
                if previous == Some(b'S')
                    && next.is_some_and(|c| matches!(c, b'E' | b'I' | b'Y'))
                    && !at_end
                {
                    // "SCI", "SCE", "SCY": the C is silent.
                } else if previous == Some(b'S') && next == Some(b'H') {
                    code.push('K'); // "SCH" -> K
                } else if region_matches(&letters, n, b"CIA") || next == Some(b'H') {
                    code.push('X');
                } else if next.is_some_and(|c| matches!(c, b'E' | b'I' | b'Y')) && !at_end {
                    code.push('S');
                } else {
                    code.push('K');
                }
            }
            b'D' => {
                if next == Some(b'G')
                    && after_next.is_some_and(|c| matches!(c, b'E' | b'I' | b'Y'))
                    && n + 2 < letters.len()
                {
                    code.push('J');
                    n += 2;
                } else {
                    code.push('T');
                }
            }
            b'G' => {
                let gh_silent = next == Some(b'H')
                    && (n + 2 == letters.len() || after_next.map_or(true, |c| !is_vowel(c)));
                if gh_silent {
                    // Silent "GH".
                } else if n > 0
                    && (region_matches(&letters, n, b"GN") || region_matches(&letters, n, b"GNED"))
                {
                    // Silent G in "GN"/"GNED" after the first letter.
                } else if next.is_some_and(|c| matches!(c, b'E' | b'I' | b'Y')) {
                    code.push('J');
                } else {
                    code.push('K');
                }
            }
            b'H' => {
                if !at_end
                    && previous.map_or(true, |c| !matches!(c, b'C' | b'S' | b'P' | b'T' | b'G'))
                    && next.is_some_and(is_vowel)
                {
                    code.push('H');
                }
            }
            b'F' | b'J' | b'L' | b'M' | b'N' | b'R' => code.push(current as char),
            b'K' => {
                if previous != Some(b'C') {
                    code.push('K');
                }
            }
            b'P' => {
                if next == Some(b'H') {
                    code.push('F');
                } else {
                    code.push('P');
                }
            }
            b'Q' => code.push('K'),
            b'S' => {
                if region_matches(&letters, n, b"SH")
                    || region_matches(&letters, n, b"SIO")
                    || region_matches(&letters, n, b"SIA")
                {
                    code.push('X');
                } else {
                    code.push('S');
                }
            }
            b'T' => {
                if region_matches(&letters, n, b"TIA") || region_matches(&letters, n, b"TIO") {
                    code.push('X');
                } else if region_matches(&letters, n, b"TCH") {
                    // Silent T in "TCH".
                } else if region_matches(&letters, n, b"TH") {
                    code.push('0');
                } else {
                    code.push('T');
                }
            }
            b'V' => code.push('F'),
            b'W' | b'Y' => {
                if next.is_some_and(is_vowel) {
                    code.push(current as char);
                }
            }
            b'X' => {
                code.push('K');
                code.push('S');
            }
            b'Z' => code.push('S'),
            _ => {}
        }
        n += 1;
    }
    code.truncate(4);
    code
}

/// Simplified NYSIIS phonetic code, capped at six characters.
///
/// Uses the classic NYSIIS rules: leading `MAC`/`KN`/`K`/`PH`/`PF`/`SCH`
/// transcoding, trailing `EE`/`IE`/`DT`/`RT`/`RD`/`NT`/`ND` handling, vowels
/// folded to `A`, `Q` -> `G`, `Z` -> `S`, `M` -> `N`, `K` -> `C` (or `NN`
/// before `N`), `EV` -> `AF`, `SCH` -> `SSS`, `PH` -> `FF`, contextual `H`/`W`
/// removal, and the final `S`/`AY`/`A` cleanup. Non-letters are ignored.
pub fn nysiis(word: &str) -> String {
    let mut text: Vec<u8> = Vec::with_capacity(word.len());
    for b in word.bytes() {
        if b.is_ascii_alphabetic() {
            text.push(b.to_ascii_uppercase());
        }
    }
    if text.is_empty() {
        return String::new();
    }
    // First characters.
    replace_prefix(&mut text, b"MAC", b"MCC");
    replace_prefix(&mut text, b"KN", b"NN");
    replace_prefix(&mut text, b"K", b"C");
    replace_prefix(&mut text, b"PH", b"FF");
    replace_prefix(&mut text, b"PF", b"FF");
    replace_prefix(&mut text, b"SCH", b"SSS");
    // Last characters.
    replace_suffix(&mut text, b"EE", b"Y");
    replace_suffix(&mut text, b"IE", b"Y");
    for suffix in [&b"DT"[..], &b"RT"[..], &b"RD"[..], &b"NT"[..], &b"ND"[..]] {
        replace_suffix(&mut text, suffix, b"D");
    }
    let mut key: Vec<u8> = Vec::with_capacity(text.len());
    if let Some(&first) = text.first() {
        key.push(first);
    }
    for i in 1..text.len() {
        let previous = text[i - 1];
        let current = text[i];
        let next = text.get(i + 1).copied().unwrap_or(b' ');
        let after_next = text.get(i + 2).copied().unwrap_or(b' ');
        if current == b'E' && next == b'V' {
            push_unique(&mut key, b'A');
            push_unique(&mut key, b'F');
        } else if is_vowel(current) {
            push_unique(&mut key, b'A');
        } else {
            match current {
                b'Q' => push_unique(&mut key, b'G'),
                b'Z' => push_unique(&mut key, b'S'),
                b'M' => push_unique(&mut key, b'N'),
                b'K' => {
                    if next == b'N' {
                        push_unique(&mut key, b'N');
                        push_unique(&mut key, b'N');
                    } else {
                        push_unique(&mut key, b'C');
                    }
                }
                b'S' if next == b'C' && after_next == b'H' => {
                    push_unique(&mut key, b'S');
                    push_unique(&mut key, b'S');
                    push_unique(&mut key, b'S');
                }
                b'P' if next == b'H' => {
                    push_unique(&mut key, b'F');
                    push_unique(&mut key, b'F');
                }
                b'H' if !is_vowel(previous) || !is_vowel(next) => {
                    push_unique(&mut key, previous);
                }
                b'W' if is_vowel(previous) => push_unique(&mut key, previous),
                c => push_unique(&mut key, c),
            }
        }
    }
    // Suffix cleanup: drop S, fold AY to Y, drop a final A.
    if key.len() > 1 && key.ends_with(b"S") {
        key.pop();
    }
    if key.len() > 2 && key.ends_with(b"AY") {
        key.pop();
        key.pop();
        key.push(b'Y');
    }
    if key.len() > 1 && key.ends_with(b"A") {
        key.pop();
    }
    // Final dedupe and six-character cap.
    let mut out: Vec<u8> = Vec::with_capacity(6);
    for &c in &key {
        if out.last() != Some(&c) {
            out.push(c);
        }
        if out.len() == 6 {
            break;
        }
    }
    let mut code = String::with_capacity(out.len());
    for b in out {
        code.push(b as char);
    }
    code
}

/// Shannon entropy of the character distribution of `value`, in bits.
///
/// Each character is one symbol regardless of its byte length, so
/// `text_entropy("日本語")` is `log2(3)`. Empty input is `0.0`.
pub fn text_entropy(value: &str) -> f64 {
    if value.is_ascii() {
        // ASCII: one counter per byte, no hashing at all.
        let mut counts = [0u32; 256];
        for &b in value.as_bytes() {
            counts[b as usize] += 1;
        }
        let total = value.len();
        if total == 0 {
            return 0.0;
        }
        let total = total as f64;
        return counts
            .iter()
            .filter(|&&count| count > 0)
            .map(|&count| {
                let p = count as f64 / total;
                -p * p.log2()
            })
            .sum();
    }
    let mut counts: BTreeMap<char, usize> = BTreeMap::new();
    let mut total = 0usize;
    for c in value.chars() {
        *counts.entry(c).or_insert(0) += 1;
        total += 1;
    }
    let total = total as f64;
    counts
        .values()
        .map(|&count| {
            let p = count as f64 / total;
            -p * p.log2()
        })
        .sum()
}

/// Character count without walking pure-ASCII text byte by byte.
fn char_len(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    }
}

/// `1 - distance / max_len`, clamped to `0.0..=1.0`; `1.0` when both are empty.
fn normalized_score(word_len: usize, distance: usize, candidate_len: usize) -> f64 {
    let max_len = word_len.max(candidate_len);
    if max_len == 0 {
        return 1.0;
    }
    (1.0 - distance as f64 / max_len as f64).clamp(0.0, 1.0)
}

/// Shared weighted-Levenshtein DP over two slices (bytes or chars).
fn editdist_dp<T: PartialEq>(
    a: &[T],
    b: &[T],
    insert_cost: i64,
    delete_cost: i64,
    replace_cost: i64,
) -> i64 {
    // Equal ends never need editing when every operation is non-negative, so
    // cut them off first. With negative costs, deleting and re-inserting an
    // equal character can be cheaper, so trimming would change the result.
    let (a, b) = if insert_cost >= 0 && delete_cost >= 0 && replace_cost >= 0 {
        let mut start = 0usize;
        while start < a.len() && start < b.len() && a[start] == b[start] {
            start += 1;
        }
        let mut end_a = a.len();
        let mut end_b = b.len();
        while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
            end_a -= 1;
            end_b -= 1;
        }
        (&a[start..end_a], &b[start..end_b])
    } else {
        (a, b)
    };
    // The DP row follows the shorter string.
    let (a, b, ins, del) = if a.len() >= b.len() {
        (a, b, insert_cost, delete_cost)
    } else {
        (b, a, delete_cost, insert_cost)
    };
    let len_a = match i64::try_from(a.len()) {
        Ok(len) => len,
        Err(_) => i64::MAX,
    };
    if b.is_empty() {
        return del.saturating_mul(len_a);
    }
    let mut prev: Vec<i64> = Vec::with_capacity(b.len() + 1);
    prev.push(0);
    for j in 1..=b.len() {
        let cost = prev[j - 1].saturating_add(ins);
        prev.push(cost);
    }
    let mut cur = vec![0i64; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = prev[0].saturating_add(del);
        let ai = &a[i - 1];
        for j in 1..=b.len() {
            let substitute =
                prev[j - 1].saturating_add(if ai == &b[j - 1] { 0 } else { replace_cost });
            let delete = prev[j].saturating_add(del);
            let insert = cur[j - 1].saturating_add(ins);
            cur[j] = substitute.min(delete).min(insert);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Unit-cost Levenshtein distance capped at `limit + 1`.
///
/// Returns the exact distance when it is at most `limit`, else `limit + 1`.
/// A row is abandoned as soon as every entry exceeds `limit`: any path to the
/// end passes through that row, so the final distance cannot be smaller.
fn editdist_bounded(a: &str, b: &str, limit: usize) -> usize {
    if a.is_ascii() && b.is_ascii() {
        bounded_dp(a.as_bytes(), b.as_bytes(), limit)
    } else {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        bounded_dp(&a, &b, limit)
    }
}

fn bounded_dp<T: PartialEq>(a: &[T], b: &[T], limit: usize) -> usize {
    let over = limit.saturating_add(1);
    // Unit costs are non-negative, so equal ends can be trimmed.
    let mut start = 0usize;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let mut end_a = a.len();
    let mut end_b = b.len();
    while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }
    let a = &a[start..end_a];
    let b = &b[start..end_b];
    if a.len().abs_diff(b.len()) > limit {
        return over;
    }
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    if b.is_empty() {
        return a.len().min(over);
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ai) in a.iter().enumerate() {
        cur[0] = i + 1;
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let substitute = prev[j - 1] + usize::from(ai != &b[j - 1]);
            let delete = prev[j] + 1;
            let insert = cur[j - 1] + 1;
            let value = substitute.min(delete).min(insert);
            cur[j] = value;
            row_min = row_min.min(value);
        }
        if row_min > limit {
            return over;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()].min(over)
}

/// ASCII vowels used by the phonetic algorithms (uppercase input).
fn is_vowel(c: u8) -> bool {
    matches!(c, b'A' | b'E' | b'I' | b'O' | b'U')
}

/// Replace `from` at the very start of `buf`, if present.
fn replace_prefix(buf: &mut Vec<u8>, from: &[u8], to: &[u8]) {
    if from.is_empty() || !buf.starts_with(from) {
        return;
    }
    if from.len() == to.len() {
        buf[..to.len()].copy_from_slice(to);
    } else if to.len() < from.len() {
        buf[..to.len()].copy_from_slice(to);
        buf.drain(to.len()..from.len());
    } else {
        let extra = to.len() - from.len();
        buf.resize(buf.len() + extra, 0);
        let end = buf.len() - extra;
        buf.copy_within(from.len()..end, to.len());
        buf[..to.len()].copy_from_slice(to);
    }
}

/// Replace `from` at the very end of `buf`, if present.
fn replace_suffix(buf: &mut Vec<u8>, from: &[u8], to: &[u8]) {
    if from.is_empty() || !buf.ends_with(from) {
        return;
    }
    let at = buf.len() - from.len();
    if from.len() == to.len() {
        buf[at..].copy_from_slice(to);
    } else {
        buf.truncate(at);
        buf.extend_from_slice(to);
    }
}

/// Push `c` unless it equals the last byte already in `buf`.
fn push_unique(buf: &mut Vec<u8>, c: u8) {
    if buf.last() != Some(&c) {
        buf.push(c);
    }
}

/// Pad with `1`s / truncate to the ten-character Caverphone code.
fn caverphone_code(buf: &[u8]) -> String {
    // Build the fixed-size code on the stack and allocate the String once.
    let mut out = [b'1'; 10];
    let n = buf.len().min(10);
    out[..n].copy_from_slice(&buf[..n]);
    match std::str::from_utf8(&out) {
        Ok(code) => code.to_string(),
        // Unreachable: the pipeline only emits ASCII, but never panic.
        Err(_) => String::from("1111111111"),
    }
}

/// Does `haystack` contain `pattern` starting at `index`?
fn region_matches(haystack: &[u8], index: usize, pattern: &[u8]) -> bool {
    match index.checked_add(pattern.len()) {
        Some(end) if end <= haystack.len() => &haystack[index..end] == pattern,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn text(conn: &Connection, sql: &str) -> rusqlite::Result<String> {
        conn.query_row(sql, [], |row| row.get(0))
    }

    fn integer(conn: &Connection, sql: &str) -> rusqlite::Result<i64> {
        conn.query_row(sql, [], |row| row.get(0))
    }

    fn real(conn: &Connection, sql: &str) -> rusqlite::Result<f64> {
        conn.query_row(sql, [], |row| row.get(0))
    }

    /// Straightforward full-matrix reference for the weighted distance.
    fn naive_weighted(a: &str, b: &str, insert: i64, delete: i64, replace: i64) -> i64 {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        let mut rows = vec![vec![0i64; b.len() + 1]; a.len() + 1];
        for (i, row) in rows.iter_mut().enumerate() {
            row[0] = (i as i64).saturating_mul(delete);
        }
        for j in 0..=b.len() {
            rows[0][j] = (j as i64).saturating_mul(insert);
        }
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                let substitute = rows[i - 1][j - 1].saturating_add(if a[i - 1] == b[j - 1] {
                    0
                } else {
                    replace
                });
                let deleted = rows[i - 1][j].saturating_add(delete);
                let inserted = rows[i][j - 1].saturating_add(insert);
                rows[i][j] = substitute.min(deleted).min(inserted);
            }
        }
        rows[a.len()][b.len()]
    }

    #[test]
    fn weighted_edit_distance_respects_costs() -> rusqlite::Result<()> {
        let conn = db()?;
        assert_eq!(
            integer(
                &conn,
                "select editdist_weighted('kitten', 'sitting', 1, 1, 1)"
            )?,
            3
        );
        assert_eq!(
            integer(
                &conn,
                "select editdist_weighted('kitten', 'sitting', 2, 1, 3)"
            )?,
            8
        );
        // Swapping the strings swaps insert/delete: same total.
        assert_eq!(
            integer(
                &conn,
                "select editdist_weighted('sitting', 'kitten', 1, 2, 3)"
            )?,
            8
        );
        assert_eq!(
            integer(&conn, "select editdist_weighted('日本語', '日本', 1, 1, 1)")?,
            1
        );
        assert_eq!(
            integer(&conn, "select editdist_weighted('ab', '', 5, 2, 7)")?,
            4
        );
        assert_eq!(
            integer(&conn, "select editdist_weighted('', '', 5, 2, 7)")?,
            0
        );
        Ok(())
    }

    #[test]
    fn weighted_edit_distance_matches_a_naive_matrix() {
        // Includes negative costs (which disable the equal-ends trimming) and
        // multi-byte text (which takes the char path).
        let corpus = [
            "",
            "a",
            "b",
            "ab",
            "ba",
            "abc",
            "cab",
            "aab",
            "日本語",
            "日本",
            "日a",
        ];
        let costs = [
            (1, 1, 1),
            (2, 1, 3),
            (1, 2, 3),
            (0, 0, 0),
            (-2, 1, 4),
            (3, -1, 2),
            (-1, -1, -1),
            (0, 5, 2),
        ];
        for &(insert, delete, replace) in &costs {
            for &left in &corpus {
                for &right in &corpus {
                    assert_eq!(
                        editdist_weighted(left, right, insert, delete, replace),
                        naive_weighted(left, right, insert, delete, replace),
                        "editdist_weighted({left:?}, {right:?}, {insert}, {delete}, {replace})"
                    );
                }
            }
        }
    }

    #[test]
    fn suggestions_are_ranked_capped_and_deduplicated() -> rusqlite::Result<()> {
        let conn = db()?;
        assert_eq!(
            text(
                &conn,
                "select spell_suggest('cat', 'cat,cats,cut,car,dog', 3)"
            )?,
            "cat:1.0000|car:0.6667|cats:0.7500"
        );
        // max_results is clamped to 1..=100.
        assert_eq!(
            text(&conn, "select spell_suggest('cat', 'cat,cats', 0)")?,
            "cat:1.0000"
        );
        assert_eq!(
            text(&conn, "select spell_suggest('cat', 'cat,dog', 1000)")?,
            "cat:1.0000|dog:0.0000"
        );
        // Entries are trimmed and duplicates are reported once; ties are
        // ordered lexicographically ("hello" before "help").
        assert_eq!(
            text(
                &conn,
                "select spell_suggest('helo', ' hello , help , hello ', 2)"
            )?,
            "hello:0.8000|help:0.7500"
        );
        Ok(())
    }

    #[test]
    fn suggestions_handle_edge_cases() {
        // Empty and whitespace-only dictionaries have nothing to suggest.
        assert_eq!(spell_suggest("cat", "", 3), "");
        assert_eq!(spell_suggest("", "", 3), "");
        assert_eq!(spell_suggest("cat", " , , ", 3), "");
        // max_results is clamped to 1..=100 (and negatives mean one result).
        assert_eq!(spell_suggest("cat", "cat,dog", 0), "cat:1.0000");
        assert_eq!(spell_suggest("cat", "cat,dog", -7), "cat:1.0000");
        assert_eq!(
            spell_suggest("cat", "cat,dog", i64::MAX),
            "cat:1.0000|dog:0.0000"
        );
        // Multi-byte words are compared per character, never per byte.
        // (Ties are ordered by UTF-8 byte order: 木 U+6728 < 本 U+672C.)
        assert_eq!(
            spell_suggest("日本", "日本語,日木", 2),
            "日木:0.5000|日本語:0.6667"
        );
        // The empty word ranks the shortest dictionary entries first.
        assert_eq!(spell_suggest("", "abcd,ab,a", 2), "a:0.0000|ab:0.0000");
    }

    #[test]
    fn suggestions_scale_to_large_dictionaries() {
        let mut words: Vec<String> = (0..5_000).map(|i| format!("word{:04}", i)).collect();
        words.push("helo".to_string());
        words.push("hello".to_string());
        let dictionary = words.join(",");
        let result = spell_suggest("hello", &dictionary, 3);
        let parts: Vec<&str> = result.split('|').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "hello:1.0000");
        // "helo" is one edit away, so it must come second.
        assert_eq!(parts[1], "helo:0.8000");
    }

    #[test]
    fn similarity_scores_are_normalized() -> rusqlite::Result<()> {
        let conn = db()?;
        let score = real(&conn, "select spell_score('kitten', 'sitting')")?;
        assert!((score - (1.0 - 3.0 / 7.0)).abs() < 1e-12);
        assert_eq!(real(&conn, "select spell_score('', '')")?, 1.0);
        assert_eq!(real(&conn, "select spell_score('abc', 'xyz')")?, 0.0);
        assert_eq!(real(&conn, "select fuzzy_ratio('abc', 'abc')")?, 1.0);
        assert_eq!(real(&conn, "select fuzzy_ratio('', '')")?, 1.0);
        assert_eq!(real(&conn, "select fuzzy_ratio('a', '')")?, 0.0);
        let ratio = real(&conn, "select fuzzy_ratio('martha', 'marhta')")?;
        assert!((ratio - (1.0 - 2.0 / 6.0)).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn phonetic_codes_match_known_values() -> rusqlite::Result<()> {
        let conn = db()?;
        // Caverphone 2.0 official examples.
        assert_eq!(text(&conn, "select caverphone('Stevenson')")?, "STFNSN1111");
        assert_eq!(text(&conn, "select caverphone('Peter')")?, "PTA1111111");
        assert_eq!(text(&conn, "select caverphone('able')")?, "APA1111111");
        assert_eq!(text(&conn, "select caverphone('social')")?, "SSA1111111");
        assert_eq!(text(&conn, "select caverphone('mbmb')")?, "MPM1111111");
        assert_eq!(text(&conn, "select caverphone('')")?, "1111111111");
        assert_eq!(text(&conn, "select caverphone('日本語')")?, "1111111111");
        // Metaphone.
        assert_eq!(text(&conn, "select metaphone('Knight')")?, "NT");
        assert_eq!(text(&conn, "select metaphone('Smith')")?, "SM0");
        assert_eq!(text(&conn, "select metaphone('Xavier')")?, "SFR");
        assert_eq!(text(&conn, "select metaphone('cat')")?, "KT");
        // NYSIIS.
        assert_eq!(text(&conn, "select nysiis('Bishop')")?, "BASAP");
        assert_eq!(text(&conn, "select nysiis('Knight')")?, "NAGT");
        assert_eq!(text(&conn, "select nysiis('Pfeister')")?, "FASTAR");
        assert_eq!(text(&conn, "select nysiis('Evans')")?, "EVAN");
        Ok(())
    }

    #[test]
    fn phonetic_codes_deepen_edge_cases() {
        // Empty, punctuation-only and non-Latin input.
        assert_eq!(caverphone(""), "1111111111");
        assert_eq!(caverphone("e"), "1111111111");
        assert_eq!(caverphone("123!?"), "1111111111");
        assert_eq!(caverphone("日本語"), "1111111111");
        // Case and non-letters do not change the code.
        assert_eq!(caverphone("Stevenson!"), caverphone("Stevenson"));
        assert_eq!(caverphone("STEVENSON"), caverphone("Stevenson"));
        assert_eq!(metaphone(""), "");
        assert_eq!(metaphone("1"), "");
        assert_eq!(metaphone("日本語"), "");
        assert_eq!(metaphone("a"), "A");
        assert_eq!(nysiis(""), "");
        assert_eq!(nysiis(" "), "");
        assert_eq!(nysiis("日本語"), "");
        // Every code stays within its documented cap.
        for word in ["Stevenson", "Xavier", "Pfeister", "Knight", "日本語", ""] {
            assert!(caverphone(word).chars().count() <= 10);
            assert!(metaphone(word).chars().count() <= 4);
            assert!(nysiis(word).chars().count() <= 6);
        }
    }

    #[test]
    fn entropy_is_measured_in_bits() -> rusqlite::Result<()> {
        let conn = db()?;
        assert_eq!(real(&conn, "select text_entropy('')")?, 0.0);
        assert_eq!(real(&conn, "select text_entropy('aaaa')")?, 0.0);
        assert_eq!(real(&conn, "select text_entropy('aabb')")?, 1.0);
        assert_eq!(real(&conn, "select text_entropy('abcd')")?, 2.0);
        let jp = real(&conn, "select text_entropy('日本語')")?;
        assert!((jp - (3.0f64).log2()).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn entropy_matches_the_character_histogram() {
        // The ASCII fast path and the generic path must agree exactly.
        for value in ["", "a", "ab", "aaab", "abcabcabc", "日本語abc", "éé日本語"] {
            let expected = {
                let mut counts: BTreeMap<char, usize> = BTreeMap::new();
                for c in value.chars() {
                    *counts.entry(c).or_insert(0) += 1;
                }
                let total = value.chars().count() as f64;
                if total == 0.0 {
                    0.0
                } else {
                    counts
                        .values()
                        .map(|&count| {
                            let p = count as f64 / total;
                            -p * p.log2()
                        })
                        .sum()
                }
            };
            assert!((text_entropy(value) - expected).abs() < 1e-12, "{value:?}");
        }
    }
}
