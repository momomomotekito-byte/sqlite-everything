//! English-language helpers: ordinal suffixes and words, pluralization,
//! spelling out numbers, word capitalization, syllable counting, readability
//! metrics (reading time and Flesch reading ease), acronyms, stopword removal
//! and sentence counting.
//!
//! Every helper is registered as a deterministic SQLite scalar function by
//! [`register`].

use crate::util::{flags, int, s};

/// Number words from zero to nineteen.
const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];

/// Tens words indexed by the tens digit.
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// Common English stopwords shared by [`acronym`] and [`remove_stopwords`].
const STOPWORDS: &[&str] = &[
    "a", "about", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "could", "did",
    "do", "does", "for", "from", "had", "has", "have", "he", "her", "him", "his", "how", "i", "if",
    "in", "into", "is", "it", "its", "may", "me", "might", "must", "my", "no", "not", "of", "on",
    "or", "our", "shall", "she", "should", "so", "than", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "those", "to", "us", "was", "we", "were", "what", "when",
    "where", "which", "who", "will", "with", "would", "you", "your",
];

/// `-f` words whose plural ends in `-ves` (`leaf` -> `leaves`).
const F_TO_VES: &[&str] = &[
    "calf", "elf", "half", "leaf", "loaf", "scarf", "self", "sheaf", "shelf", "thief", "wolf",
];

/// `-fe` words that keep a plain `-s` plural instead of `-ves`.
const FE_KEEP_S: &[&str] = &["cafe", "giraffe", "safe"];

/// Register all English helpers on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("ordinal", 1, flags(), |ctx| Ok(ordinal(int(ctx, 0)?)))?;
    db.create_scalar_function("pluralize", 2, flags(), |ctx| {
        Ok(pluralize(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("number_to_words", 1, flags(), |ctx| {
        Ok(number_to_words(int(ctx, 0)?))
    })?;
    db.create_scalar_function("capitalize_words", 1, flags(), |ctx| {
        Ok(capitalize_words(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("syllable_count", 1, flags(), |ctx| {
        Ok(syllable_count(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("reading_time", 2, flags(), |ctx| {
        Ok(reading_time(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("flesch_reading_ease", 1, flags(), |ctx| {
        Ok(flesch_reading_ease(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ordinal_words", 1, flags(), |ctx| {
        Ok(ordinal_words(int(ctx, 0)?))
    })?;
    db.create_scalar_function("acronym", 1, flags(), |ctx| Ok(acronym(&s(ctx, 0)?)))?;
    db.create_scalar_function("remove_stopwords", 1, flags(), |ctx| {
        Ok(remove_stopwords(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("sentence_count", 1, flags(), |ctx| {
        Ok(sentence_count(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Ordinal form of `n`: `1st`, `2nd`, `3rd`, `11th`, `22nd`, `101st`.
///
/// Works for negative values too (`-1st`, `-11th`) and for `i64::MIN`,
/// because the suffix is derived from `unsigned_abs`.
pub fn ordinal(n: i64) -> String {
    let last_two = n.unsigned_abs() % 100;
    let suffix = if (11..=13).contains(&last_two) {
        "th"
    } else {
        match last_two % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{}{}", n, suffix)
}

/// Pluralize `word` for `n`: singular when `n == 1`, otherwise a simple
/// English plural (`-s`, `-es`, `-ies` or `-ves`).
///
/// Only the count `1` is singular (`0`, `-1` and `2` are plural). Common
/// irregular `-f`/`-fe` words are handled (`leaf` -> `leaves`,
/// `knife` -> `knives`, but `roof` -> `roofs`); other irregular plurals
/// (`person` -> `people`) are not.
pub fn pluralize(word: &str, n: i64) -> String {
    if n == 1 || word.is_empty() {
        return word.to_string();
    }
    let lower = word.to_lowercase();
    let count = word.chars().count();
    let mut rev = lower.chars().rev();
    let last = match rev.next() {
        Some(c) => c,
        None => return word.to_string(),
    };
    let prev = rev.next().unwrap_or(' ');
    // Match the case of the original ending so "CITY" -> "CITIES" while
    // "City" -> "Cities".
    let shouting = word
        .chars()
        .last()
        .map(|c| c.is_uppercase())
        .unwrap_or(false);
    let ending = |lowercase: &'static str, uppercase: &'static str| {
        if shouting {
            uppercase
        } else {
            lowercase
        }
    };

    // Consonant + y becomes -ies; vowel + y just takes -s ("city" -> "cities",
    // "day" -> "days"). A one-letter word is left alone ("y" -> "ys").
    if last == 'y' && count >= 2 && !matches!(prev, 'a' | 'e' | 'i' | 'o' | 'u') {
        let stem: String = word.chars().take(count - 1).collect();
        return format!("{}{}", stem, ending("ies", "IES"));
    }
    // -fe usually becomes -ves ("knife" -> "knives"), with a few exceptions.
    if lower.ends_with("fe") && count >= 3 && !FE_KEEP_S.contains(&lower.as_str()) {
        let stem: String = word.chars().take(count - 2).collect();
        return format!("{}{}", stem, ending("ves", "VES"));
    }
    // Only the listed -f words become -ves, so "roof" and "chief" stay regular.
    if last == 'f' && F_TO_VES.contains(&lower.as_str()) {
        let stem: String = word.chars().take(count - 1).collect();
        return format!("{}{}", stem, ending("ves", "VES"));
    }
    // Sibilant endings take -es ("box" -> "boxes", "church" -> "churches").
    if matches!(last, 's' | 'x' | 'z') || lower.ends_with("ch") || lower.ends_with("sh") {
        return format!("{}{}", word, ending("es", "ES"));
    }
    format!("{}{}", word, ending("s", "S"))
}

/// Spell `n` in English, e.g. `123` -> `one hundred twenty-three`.
///
/// Values outside `-999999..=999999` are returned as their decimal string.
pub fn number_to_words(n: i64) -> String {
    if !(-999_999..=999_999).contains(&n) {
        return n.to_string();
    }
    if n == 0 {
        return "zero".to_string();
    }
    let negative = n < 0;
    let magnitude = n.unsigned_abs() as u32;
    let thousands = magnitude / 1000;
    let rest = magnitude % 1000;
    let mut out = String::with_capacity(64);
    if negative {
        out.push_str("minus ");
    }
    if thousands > 0 {
        out.push_str(&below_thousand(thousands));
        out.push_str(" thousand");
    }
    if rest > 0 {
        if thousands > 0 {
            out.push(' ');
        }
        out.push_str(&below_thousand(rest));
    }
    out
}

/// Words for `n` below one hundred.
fn below_hundred(n: u32) -> String {
    if n < 20 {
        return word_at(&ONES, n).to_string();
    }
    let tens = word_at(&TENS, n / 10);
    let ones = n % 10;
    if ones == 0 {
        tens.to_string()
    } else {
        format!("{}-{}", tens, word_at(&ONES, ones))
    }
}

/// Words for `n` below one thousand.
fn below_thousand(n: u32) -> String {
    let hundreds = n / 100;
    let rest = n % 100;
    match (hundreds, rest) {
        (0, _) => below_hundred(rest),
        (_, 0) => format!("{} hundred", word_at(&ONES, hundreds)),
        _ => format!(
            "{} hundred {}",
            word_at(&ONES, hundreds),
            below_hundred(rest)
        ),
    }
}

/// Element of `table` at `index`, or `""` when the index is out of range.
///
/// Keeps the number-word tables free of any directly indexing panic path.
fn word_at(table: &[&'static str], index: u32) -> &'static str {
    table.get(index as usize).copied().unwrap_or("")
}

/// Uppercase the first character of every whitespace-separated word.
///
/// The remaining characters and the original whitespace are kept unchanged.
pub fn capitalize_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_whitespace() {
            out.push(c);
            at_word_start = true;
        } else if at_word_start {
            out.extend(c.to_uppercase());
            at_word_start = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Count syllables by grouping consecutive vowels.
///
/// `y` counts as a vowel, a silent trailing `e` is dropped (`make` -> 1)
/// unless it follows `l` (`table` -> 2), and any word with letters scores at
/// least 1.
pub fn syllable_count(word: &str) -> i64 {
    let mut count = 0i64;
    let mut in_vowel_group = false;
    for c in word.chars() {
        let vowel = matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y');
        if vowel {
            if !in_vowel_group {
                count += 1;
            }
            in_vowel_group = true;
        } else {
            in_vowel_group = false;
        }
    }
    let mut rev = word.chars().rev();
    let last = rev.next().map(|c| c.to_ascii_lowercase());
    let prev = rev.next().map(|c| c.to_ascii_lowercase());
    if count > 1 && last == Some('e') && prev != Some('l') {
        count -= 1;
    }
    if count == 0 && word.chars().any(char::is_alphabetic) {
        1
    } else {
        count
    }
}

/// Reading time in minutes for `text` at `wpm` words per minute.
///
/// The result is rounded up and never below 1. A non-positive `wpm` falls
/// back to 200 words per minute.
pub fn reading_time(text: &str, wpm: i64) -> i64 {
    let words = text.split_whitespace().count() as i64;
    let speed = if wpm > 0 { wpm } else { 200 };
    let extra = if words % speed == 0 { 0 } else { 1 };
    (words / speed + extra).max(1)
}

/// Flesch reading ease:
/// `206.835 - 1.015 * average sentence length - 84.6 * average syllables per word`.
///
/// Returns `0.0` when `text` contains no words. Very difficult text can
/// produce a negative score; that is the formula's normal behaviour, not an
/// error.
pub fn flesch_reading_ease(text: &str) -> f64 {
    let mut word_count = 0usize;
    let mut syllables = 0i64;
    for word in text
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_alphanumeric()))
    {
        word_count += 1;
        syllables += syllable_count(word);
    }
    if word_count == 0 {
        return 0.0;
    }
    let sentences = count_sentences(text).max(1) as f64;
    let word_count = word_count as f64;
    206.835 - 1.015 * (word_count / sentences) - 84.6 * (syllables as f64 / word_count)
}

/// Count sentences by their `.`, `!` and `?` terminators.
fn count_sentences(text: &str) -> usize {
    let mut count = 0usize;
    let mut has_content = false;
    for c in text.chars() {
        if c.is_alphanumeric() {
            has_content = true;
        } else if matches!(c, '.' | '!' | '?') && has_content {
            count += 1;
            has_content = false;
        }
    }
    if has_content {
        count += 1;
    }
    count
}

/// Sentence count as a SQLite-friendly integer: `One. Two!` -> 2.
///
/// This is the registered form of [`count_sentences`]; a trailing sentence
/// without punctuation still counts, and text with no letters or digits
/// counts as zero sentences.
pub fn sentence_count(text: &str) -> i64 {
    count_sentences(text) as i64
}

/// Ordinal words for `n`: `1` -> `first`, `21` -> `twenty-first`,
/// `100` -> `one hundredth`.
///
/// Uses the same range as [`number_to_words`]; values outside it keep their
/// decimal form with a `th` suffix (`1000000th`).
pub fn ordinal_words(n: i64) -> String {
    let words = number_to_words(n);
    let split = words
        .rfind(|c: char| c == ' ' || c == '-')
        .map(|i| i + 1)
        .unwrap_or(0);
    let (head, last) = words.split_at(split);
    let mut out = String::with_capacity(words.len() + 3);
    out.push_str(head);
    out.push_str(&ordinal_word(last));
    out
}

/// Ordinal form of one number word (`one` -> `first`, `twenty` -> `twentieth`).
fn ordinal_word(word: &str) -> String {
    let irregular = match word {
        "one" => Some("first"),
        "two" => Some("second"),
        "three" => Some("third"),
        "five" => Some("fifth"),
        "eight" => Some("eighth"),
        "nine" => Some("ninth"),
        "twelve" => Some("twelfth"),
        _ => None,
    };
    if let Some(irregular) = irregular {
        return irregular.to_string();
    }
    if let Some(stem) = word.strip_suffix('y') {
        return format!("{}ieth", stem);
    }
    format!("{}th", word)
}

/// Acronym from the significant words of `text`: `World Health Organization`
/// -> `WHO`.
///
/// Stopwords (articles, conjunctions, short prepositions, ...) are skipped and
/// the first letter of every remaining word is uppercased.
pub fn acronym(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        if word.is_empty() || STOPWORDS.iter().any(|w| word.eq_ignore_ascii_case(*w)) {
            continue;
        }
        if let Some(first) = word.chars().next() {
            out.extend(first.to_uppercase());
        }
    }
    out
}

/// Drop common English stopwords from `text` and collapse whitespace.
///
/// Matching is case-insensitive and ignores surrounding punctuation; kept
/// words are returned verbatim. Punctuation-only tokens are dropped.
pub fn remove_stopwords(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| {
            let cleaned = word.trim_matches(|c: char| !c.is_alphanumeric());
            !cleaned.is_empty() && !STOPWORDS.iter().any(|w| cleaned.eq_ignore_ascii_case(*w))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        super::register(&conn).expect("register english functions");
        conn
    }

    fn text(conn: &Connection, sql: &str) -> String {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("text result")
    }

    fn integer(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("integer result")
    }

    fn real(conn: &Connection, sql: &str) -> f64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("real result")
    }

    #[test]
    fn ordinal_suffixes() {
        let conn = db();
        let cases = [
            (0, "0th"),
            (1, "1st"),
            (2, "2nd"),
            (3, "3rd"),
            (4, "4th"),
            (11, "11th"),
            (12, "12th"),
            (13, "13th"),
            (21, "21st"),
            (22, "22nd"),
            (101, "101st"),
            (111, "111th"),
            (-1, "-1st"),
            (-11, "-11th"),
            (-21, "-21st"),
        ];
        for (n, expected) in cases {
            assert_eq!(text(&conn, &format!("select ordinal({})", n)), expected);
        }
    }

    #[test]
    fn pluralization() {
        let conn = db();
        assert_eq!(text(&conn, "select pluralize('cat', 1)"), "cat");
        assert_eq!(text(&conn, "select pluralize('cat', 0)"), "cats");
        assert_eq!(text(&conn, "select pluralize('cat', 5)"), "cats");
        assert_eq!(text(&conn, "select pluralize('box', 2)"), "boxes");
        assert_eq!(text(&conn, "select pluralize('church', 2)"), "churches");
        assert_eq!(text(&conn, "select pluralize('city', 2)"), "cities");
        assert_eq!(text(&conn, "select pluralize('day', 2)"), "days");
    }

    #[test]
    fn pluralization_handles_ves_and_edge_cases() {
        let conn = db();
        assert_eq!(text(&conn, "select pluralize('knife', 2)"), "knives");
        assert_eq!(text(&conn, "select pluralize('life', 2)"), "lives");
        assert_eq!(text(&conn, "select pluralize('wolf', 2)"), "wolves");
        assert_eq!(text(&conn, "select pluralize('leaf', 2)"), "leaves");
        assert_eq!(text(&conn, "select pluralize('safe', 2)"), "safes");
        assert_eq!(text(&conn, "select pluralize('giraffe', 2)"), "giraffes");
        assert_eq!(text(&conn, "select pluralize('roof', 2)"), "roofs");
        assert_eq!(text(&conn, "select pluralize('y', 2)"), "ys");
        assert_eq!(text(&conn, "select pluralize('CITY', 2)"), "CITIES");
        assert_eq!(text(&conn, "select pluralize('', 2)"), "");
    }

    #[test]
    fn numbers_in_words() {
        let conn = db();
        assert_eq!(text(&conn, "select number_to_words(0)"), "zero");
        assert_eq!(text(&conn, "select number_to_words(7)"), "seven");
        assert_eq!(text(&conn, "select number_to_words(13)"), "thirteen");
        assert_eq!(text(&conn, "select number_to_words(23)"), "twenty-three");
        assert_eq!(
            text(&conn, "select number_to_words(123)"),
            "one hundred twenty-three"
        );
        assert_eq!(text(&conn, "select number_to_words(1000)"), "one thousand");
        assert_eq!(
            text(&conn, "select number_to_words(1001)"),
            "one thousand one"
        );
        assert_eq!(
            text(&conn, "select number_to_words(-45)"),
            "minus forty-five"
        );
        assert_eq!(
            text(&conn, "select number_to_words(999999)"),
            "nine hundred ninety-nine thousand nine hundred ninety-nine"
        );
        assert_eq!(text(&conn, "select number_to_words(1000000)"), "1000000");
    }

    #[test]
    fn number_edges_do_not_panic() {
        use super::{number_to_words, ordinal, syllable_count};
        assert_eq!(ordinal(i64::MIN), format!("{}th", i64::MIN));
        assert_eq!(number_to_words(i64::MIN), i64::MIN.to_string());
        assert_eq!(number_to_words(i64::MAX), i64::MAX.to_string());
        assert_eq!(
            number_to_words(-999_999),
            "minus nine hundred ninety-nine thousand nine hundred ninety-nine"
        );
        assert_eq!(syllable_count(""), 0);
        assert_eq!(syllable_count("é"), 1);
    }

    #[test]
    fn capitalization_and_syllables() {
        let conn = db();
        assert_eq!(
            text(&conn, "select capitalize_words('hello world')"),
            "Hello World"
        );
        assert_eq!(
            text(&conn, "select capitalize_words('hello,  world!')"),
            "Hello,  World!"
        );
        assert_eq!(integer(&conn, "select syllable_count('banana')"), 3);
        assert_eq!(integer(&conn, "select syllable_count('make')"), 1);
        assert_eq!(integer(&conn, "select syllable_count('table')"), 2);
        assert_eq!(integer(&conn, "select syllable_count('rhythm')"), 1);
        assert_eq!(integer(&conn, "select syllable_count('queue')"), 1);
    }

    #[test]
    fn reading_metrics() {
        let conn = db();
        assert_eq!(
            integer(&conn, "select reading_time('one two three', 200)"),
            1
        );
        assert_eq!(integer(&conn, "select reading_time('', 200)"), 1);
        assert_eq!(integer(&conn, "select reading_time('one two three', 0)"), 1);
        let words = "word ".repeat(401);
        let minutes: i64 = conn
            .query_row("select reading_time(?1, 200)", [words], |row| row.get(0))
            .expect("reading_time result");
        assert_eq!(minutes, 3);

        let simple = real(
            &conn,
            "select flesch_reading_ease('The cat sat on the mat.')",
        );
        assert!(
            (simple - 116.145).abs() < 1e-9,
            "unexpected score: {}",
            simple
        );
        assert_eq!(real(&conn, "select flesch_reading_ease('')"), 0.0);
        let hard = real(
            &conn,
            "select flesch_reading_ease('Notwithstanding the aforementioned complications, the implementation proceeded.')",
        );
        assert!(hard < simple);
    }

    #[test]
    fn ordinal_words_are_irregular_where_expected() {
        let conn = db();
        let cases = [
            (0, "zeroth"),
            (1, "first"),
            (2, "second"),
            (3, "third"),
            (5, "fifth"),
            (8, "eighth"),
            (9, "ninth"),
            (12, "twelfth"),
            (20, "twentieth"),
            (21, "twenty-first"),
            (23, "twenty-third"),
            (100, "one hundredth"),
            (101, "one hundred first"),
            (1000, "one thousandth"),
            (-1, "minus first"),
            (-45, "minus forty-fifth"),
        ];
        for (n, expected) in cases {
            assert_eq!(
                text(&conn, &format!("select ordinal_words({})", n)),
                expected
            );
        }
    }

    #[test]
    fn acronyms_and_stopword_removal() {
        let conn = db();
        assert_eq!(
            text(&conn, "select acronym('World Health Organization')"),
            "WHO"
        );
        assert_eq!(
            text(&conn, "select acronym('Federal Bureau of Investigation')"),
            "FBI"
        );
        assert_eq!(
            text(&conn, "select acronym('Research and Development')"),
            "RD"
        );
        assert_eq!(text(&conn, "select acronym('')"), "");
        assert_eq!(
            text(
                &conn,
                "select remove_stopwords('The quick brown fox is in the garden')"
            ),
            "quick brown fox garden"
        );
        assert_eq!(
            text(&conn, "select remove_stopwords('To be or not to be')"),
            ""
        );
    }

    #[test]
    fn sentence_counting() {
        let conn = db();
        assert_eq!(
            integer(&conn, "select sentence_count('One. Two! Three?')"),
            3
        );
        assert_eq!(integer(&conn, "select sentence_count('No terminator')"), 1);
        assert_eq!(integer(&conn, "select sentence_count('...')"), 0);
        assert_eq!(integer(&conn, "select sentence_count('')"), 0);
    }
}
