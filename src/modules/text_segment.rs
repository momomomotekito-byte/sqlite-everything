//! Unicode text segmentation (UAX #29) on top of `unicode-segmentation`.
//!
//! Grapheme clusters (user-perceived characters), words and sentences are
//! exposed both as counts and as lists. A list joins its segments with the
//! single ASCII separator `'|'`:
//!
//! * The separator is inserted only *between* segments, so a one-segment
//!   input yields a list identical to the input and an empty input yields `''`.
//! * A literal `'|'` inside the input stays inside its segment; the output is
//!   therefore not unambiguous when the input itself contains `'|'`. Pair a
//!   list with its matching count function when that matters.
//! * Segments are emitted verbatim (no escaping, no case folding), so
//!   concatenating a list after removing its separators gives back the
//!   segmented parts of the input (for sentences, see the whitespace note).
//!
//! Argument conventions match the rest of the text family:
//!
//! * NULL returns NULL.
//! * TEXT is accepted; BLOB, INTEGER and REAL raise an error.
//!
//! `grapheme_*` works on extended grapheme clusters (`graphemes(true)`), so a
//! base character plus combining marks, emoji ZWJ sequences, flags and CRLF
//! each stay one unit.

use rusqlite::functions::Context;
use rusqlite::Connection;
use unicode_segmentation::UnicodeSegmentation;

use crate::util::flags;

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("grapheme_count", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| count_i64(grapheme_count(&text))))
    })?;
    db.create_scalar_function("grapheme_list", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| grapheme_list(&text)))
    })?;
    db.create_scalar_function("grapheme_reverse", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| grapheme_reverse(&text)))
    })?;
    db.create_scalar_function("word_list", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| word_list(&text)))
    })?;
    db.create_scalar_function("word_count_unicode", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| count_i64(word_count_unicode(&text))))
    })?;
    db.create_scalar_function("sentence_list", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| sentence_list(&text)))
    })?;
    db.create_scalar_function("sentence_count_unicode", 1, flags(), |ctx| {
        Ok(opt_text(ctx, 0)?.map(|text| count_i64(sentence_count_unicode(&text))))
    })?;
    Ok(())
}

/// Text argument that preserves NULL and rejects every other non-TEXT value.
///
/// `Option<String>` maps SQL NULL to `None`; rusqlite's `String` conversion
/// only accepts TEXT, so BLOB/INTEGER/REAL come back as an error.
fn opt_text(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    ctx.get::<Option<String>>(i)
}

fn count_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Number of extended grapheme clusters.
pub fn grapheme_count(text: &str) -> usize {
    text.graphemes(true).count()
}

/// Grapheme clusters joined with `'|'`.
pub fn grapheme_list(text: &str) -> String {
    text.graphemes(true).collect::<Vec<_>>().join("|")
}

/// Reverses the *cluster* order, keeping each cluster's internal order.
///
/// Unlike a code-point reversal this never detaches a combining mark, so
/// `grapheme_reverse("か\u{3099}き")` gives `"きか\u{3099}"` (the dakuten stays
/// on its base character).
pub fn grapheme_reverse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for cluster in text.graphemes(true).rev() {
        out.push_str(cluster);
    }
    out
}

/// Unicode words joined with `'|'`.
///
/// Uses UAX #29 word boundaries and keeps only word-like segments, so
/// whitespace, punctuation and symbols are dropped (`"Hello, world!"` gives
/// `"Hello|world"`).
pub fn word_list(text: &str) -> String {
    text.unicode_words().collect::<Vec<_>>().join("|")
}

/// Number of Unicode words (same segmentation as [`word_list`]).
pub fn word_count_unicode(text: &str) -> usize {
    text.unicode_words().count()
}

/// Sentences joined with `'|'`.
///
/// Each sentence is trimmed of surrounding whitespace and empty segments are
/// dropped, so a trailing blank tail does not become an extra sentence.
pub fn sentence_list(text: &str) -> String {
    sentences(text).join("|")
}

/// Number of non-empty sentences (same segmentation as [`sentence_list`]).
pub fn sentence_count_unicode(text: &str) -> usize {
    sentences(text).len()
}

fn sentences(text: &str) -> Vec<&str> {
    text.unicode_sentences()
        .map(str::trim)
        .filter(|sentence| !sentence.is_empty())
        .collect()
}
