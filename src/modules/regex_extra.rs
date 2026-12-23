//! Extra regular-expression helpers: counting, full-match checks, capture
//! extraction as JSON (first match and every match), match positions,
//! splitting, validation and escaping, plus the `regex_find_all(pattern,
//! text)` table-valued function.
//!
//! ```sql
//! select regex_count('a1b22', '\d+');                 -- 2
//! select regex_full_match('2024-05', '\d{4}-\d{2}');  -- 1
//! select regex_captures('2024-05', '(?P<year>\d{4})-(?P<month>\d{2})');
//! select regex_captures_all('a1b2', '([a-z])(\d)');   -- [["a1","a","1"],["b2","b","2"]]
//! select regex_positions('a1b22', '\d+');             -- 1:2|3:5
//! select * from regex_find_all('\d+', 'a12b345');
//! ```
//!
//! Invalid patterns never raise an error: the scalar functions return NULL
//! and the table-valued function returns no rows. Patterns (valid and invalid
//! alike) go through a small bounded compile cache, so repeating the same
//! pattern stays cheap.

use crate::util::{flags, int, s};
use regex::Regex;
use regex_automata::dfa::{dense, Automaton};
use regex_automata::util::prefilter::Prefilter;
use regex_automata::{Input, MatchKind, Span};
use rusqlite::vtab::{
    Context as VTabContext, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig,
    VTabConnection, VTabCursor,
};
use rusqlite::{ffi, Result};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::{c_int, CStr};
use std::sync::{Arc, Mutex, OnceLock};

/// Upper bound for each map of the regex cache.
const CACHE_CAP: usize = 64;

/// Memory cap for one cached dense DFA. Bigger automata are dropped and the
/// `Regex` engine (cached anyway) stays in charge.
const DFA_SIZE_LIMIT: usize = 1 << 20;

/// Maximum repetitions kept when a counted repetition becomes a literal: a
/// shorter prefix is still required and filters stay small.
const LITERAL_REPEAT_CAP: u32 = 8;

/// Dense DFA over one pattern. Only used to answer `is_match` questions,
/// never to report match positions.
type Dfa = dense::DFA<Vec<u32>>;

/// A literal string that every match of a pattern must contain.
///
/// Conservative by construction: [`required_literal`] only returns one when
/// its presence is provable, because a wrong literal would turn into false
/// negatives (silently missing matches).
struct RequiredLiteral {
    needle: Box<str>,
    /// SIMD-accelerated single-needle searcher (memchr/memmem); `None` when
    /// it cannot be built and the plain substring search is used instead.
    finder: Option<Prefilter>,
}

impl RequiredLiteral {
    fn new(needle: String) -> Self {
        let finder = Prefilter::new(MatchKind::LeftmostFirst, &[needle.as_bytes()]);
        Self {
            needle: needle.into_boxed_str(),
            finder,
        }
    }

    fn is_present(&self, text: &str) -> bool {
        match &self.finder {
            Some(finder) => finder
                .find(text.as_bytes(), Span::from(0..text.len()))
                .is_some(),
            None => text.contains(self.needle.as_ref()),
        }
    }
}

/// One compiled pattern plus its `is_match`-only accelerators.
struct CachedRegex {
    re: Regex,
    /// Literal every match must contain; when it is absent from the text the
    /// pattern cannot match at all.
    literal: Option<RequiredLiteral>,
    /// `true` when the pattern is exactly one literal: `contains` decides
    /// `is_match` and `full_match` is plain equality.
    literal_exact: bool,
    /// Built on first use; `None` when the build fails (size limit...).
    dfa: OnceLock<Option<Dfa>>,
}

impl CachedRegex {
    fn new(re: Regex) -> Self {
        let literal = required_literal(re.as_str());
        let literal_exact = literal.is_some() && is_literal_pattern(re.as_str());
        Self {
            re,
            literal,
            literal_exact,
            dfa: OnceLock::new(),
        }
    }

    fn re(&self) -> &Regex {
        &self.re
    }

    /// Conservative `is_match`: `false` guarantees that the pattern matches
    /// nowhere in `text`.
    ///
    /// With a required literal, its presence alone decides: absent means no
    /// match, present is left to the `Regex` engine, which re-checks with its
    /// own literal prefilter (a full DFA scan here would only duplicate it,
    /// and can be far slower for anchored patterns). Without a literal, the
    /// dense DFA runs the existence check and stops at the first match.
    fn may_match(&self, text: &str) -> bool {
        match &self.literal {
            // The literal alone decides absence; when it is present the
            // `Regex` engine's own prefilter handles the rest (a full DFA
            // scan would only duplicate it, and can be far slower for
            // anchored patterns).
            Some(literal) => literal.is_present(text),
            None => match self.dfa() {
                Some(dfa) => dfa_is_match(dfa, text).map_or(true, |matched| matched),
                None => true,
            },
        }
    }

    fn dfa(&self) -> Option<&Dfa> {
        self.dfa
            .get_or_init(|| build_dfa(self.re.as_str()))
            .as_ref()
    }
}

/// `^(?:pattern)$` plus its own DFA: an exact whole-input test.
struct AnchoredRegex {
    re: Regex,
    dfa: OnceLock<Option<Dfa>>,
}

impl AnchoredRegex {
    fn dfa(&self) -> Option<&Dfa> {
        self.dfa
            .get_or_init(|| build_dfa(self.re.as_str()))
            .as_ref()
    }
}

/// Build the dense DFA for `pattern`, bounded by [`DFA_SIZE_LIMIT`].
fn build_dfa(pattern: &str) -> Option<Dfa> {
    let mut builder = dense::Builder::new();
    builder.configure(dense::Config::new().dfa_size_limit(Some(DFA_SIZE_LIMIT)));
    builder.build(pattern).ok()
}

/// `is_match` through the DFA: `Some(answer)`, or `None` on a search error
/// (never expected; callers fall back to the `Regex` engine).
fn dfa_is_match(dfa: &Dfa, text: &str) -> Option<bool> {
    dfa.try_search_fwd(&Input::new(text.as_bytes()).earliest(true))
        .ok()
        .map(|found| found.is_some())
}

// ---------------------------------------------------------------------------
// Required-literal extraction
// ---------------------------------------------------------------------------

/// Longest literal that is guaranteed to appear in every match of `pattern`.
///
/// Conservative: returns `None` whenever requiredness cannot be proven
/// (alternation of different literals, optional repetition, case-insensitive
/// flags, classes, look-around contents, exotic syntax...). A literal that is
/// not actually required would silently hide matches, so uncertainty always
/// bails out.
fn required_literal(pattern: &str) -> Option<RequiredLiteral> {
    let mut scan = LiteralScan::new(pattern);
    let literal = scan.alt();
    if scan.bail || scan.pos < pattern.len() {
        return None;
    }
    literal
        .filter(|literal| !literal.is_empty())
        .map(RequiredLiteral::new)
}

/// Whether `pattern` is exactly one literal string: no groups, classes,
/// anchors, alternation or repetition. Then `str::contains` alone decides
/// whether the pattern matches.
fn is_literal_pattern(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                match bytes.get(i) {
                    Some(b'x') => {
                        i += 1;
                        if bytes.get(i) == Some(&b'{') {
                            i += 1;
                            let start = i;
                            while i < bytes.len() && bytes[i] != b'}' {
                                i += 1;
                            }
                            if i == start || i >= bytes.len() {
                                return false;
                            }
                            i += 1;
                        } else {
                            let mut digits = 0;
                            while digits < 2
                                && bytes.get(i).map_or(false, |b| b.is_ascii_hexdigit())
                            {
                                i += 1;
                                digits += 1;
                            }
                            if digits != 2 {
                                return false;
                            }
                        }
                    }
                    Some(b'u') | Some(b'U') => {
                        i += 1;
                        if bytes.get(i) != Some(&b'{') {
                            return false;
                        }
                        i += 1;
                        let start = i;
                        while i < bytes.len() && bytes[i] != b'}' {
                            i += 1;
                        }
                        if i == start || i >= bytes.len() {
                            return false;
                        }
                        i += 1;
                    }
                    Some(b'n') | Some(b'r') | Some(b't') | Some(b'f') | Some(b'a') | Some(b'v') => {
                        i += 1;
                    }
                    Some(byte) if !byte.is_ascii_alphanumeric() => i += 1,
                    _ => return false,
                }
            }
            b'.' | b'+' | b'*' | b'?' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'|' | b'^'
            | b'$' => return false,
            _ => i += 1,
        }
    }
    true
}

/// What one parsed atom contributes to the required-literal analysis.
enum Piece {
    /// Consumes exactly this literal text.
    Literal(String),
    /// Consumes something; the payload (if any) is required in every match.
    Consumed(Option<String>),
    /// Zero-width assertion or flag group: consumes nothing.
    Zero,
    /// End of the current sequence (`|`, `)` or end of pattern).
    End,
}

/// Repetition bounds that matter for requiredness (only the minimum).
struct Repeat {
    min: u32,
}

/// Recursive-descent scanner extracting a required literal from a pattern.
///
/// It does not need to fully understand the pattern: whenever a construct is
/// not obviously safe it sets `bail`, and the extraction returns `None`.
struct LiteralScan<'a> {
    pat: &'a str,
    pos: usize,
    bail: bool,
}

impl<'a> LiteralScan<'a> {
    fn new(pat: &'a str) -> Self {
        Self {
            pat,
            pos: 0,
            bail: false,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.pat.as_bytes().get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.pat.get(self.pos..)?.chars().next()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    /// Skip to just past `close`; bail when it is missing.
    fn skip_until(&mut self, close: u8) {
        while let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == close {
                return;
            }
        }
        self.bail = true;
    }

    /// `alt := seq ('|' seq)*`; keeps the common prefix of the branches.
    fn alt(&mut self) -> Option<String> {
        let mut common = self.seq();
        while !self.bail && self.eat(b'|') {
            let branch = self.seq();
            common = match (common, branch) {
                (Some(left), Some(right)) => {
                    let prefix: String = left
                        .chars()
                        .zip(right.chars())
                        .take_while(|(a, b)| a == b)
                        .map(|(a, _)| a)
                        .collect();
                    if prefix.is_empty() {
                        None
                    } else {
                        Some(prefix)
                    }
                }
                _ => None,
            };
        }
        common
    }

    /// `seq := piece*`; the best required literal of the whole sequence.
    fn seq(&mut self) -> Option<String> {
        let mut best: Option<String> = None;
        let mut run = String::new();
        while !self.bail {
            let piece = self.piece();
            let repeat = self.repeat();
            match piece {
                Piece::End => break,
                Piece::Zero => {
                    if repeat.is_some() {
                        self.bail = true;
                    }
                }
                Piece::Literal(literal) => match repeat {
                    None => run.push_str(&literal),
                    Some(repeat) => {
                        flush_run(&mut run, &mut best);
                        if repeat.min >= 1 {
                            consider(&mut best, Some(repeat_literal(&literal, repeat.min)));
                        }
                    }
                },
                Piece::Consumed(required) => {
                    flush_run(&mut run, &mut best);
                    if repeat.map_or(true, |repeat| repeat.min >= 1) {
                        consider(&mut best, required);
                    }
                }
            }
        }
        flush_run(&mut run, &mut best);
        best
    }

    /// One atom, consuming its syntax; quantifiers are handled by [`seq`].
    fn piece(&mut self) -> Piece {
        let byte = match self.peek() {
            Some(byte) => byte,
            None => return Piece::End,
        };
        match byte {
            b'|' | b')' => Piece::End,
            b'(' => self.group(),
            b'[' => {
                self.class();
                Piece::Consumed(None)
            }
            b'.' => {
                self.pos += 1;
                Piece::Consumed(None)
            }
            b'^' | b'$' => {
                self.pos += 1;
                Piece::Zero
            }
            b'\\' => self.escape(),
            // A stray operator means the pattern is odd; never guess.
            b'*' | b'+' | b'?' | b'{' | b'}' => {
                self.bail = true;
                self.pos += 1;
                Piece::Consumed(None)
            }
            _ => match self.next_char() {
                Some(ch) => Piece::Literal(ch.to_string()),
                None => Piece::End,
            },
        }
    }

    /// Optional repetition suffix (`?`, `*`, `+`, `{n,m}`, plus lazy `?`).
    fn repeat(&mut self) -> Option<Repeat> {
        let repeat = match self.peek()? {
            b'?' => {
                self.pos += 1;
                Repeat { min: 0 }
            }
            b'*' => {
                self.pos += 1;
                Repeat { min: 0 }
            }
            b'+' => {
                self.pos += 1;
                Repeat { min: 1 }
            }
            b'{' => match self.counted() {
                Some(repeat) => repeat,
                None => {
                    self.bail = true;
                    return None;
                }
            },
            _ => return None,
        };
        self.eat(b'?');
        Some(repeat)
    }

    /// `{n}`, `{n,}` or `{n,m}`; `None` when it is not a clean repetition.
    fn counted(&mut self) -> Option<Repeat> {
        let start = self.pos;
        self.pos += 1; // '{'
        let mut min: u32 = 0;
        let mut digits = 0usize;
        while let Some(byte) = self.peek() {
            if !byte.is_ascii_digit() {
                break;
            }
            min = min
                .saturating_mul(10)
                .saturating_add(u32::from(byte - b'0'));
            self.pos += 1;
            digits += 1;
        }
        if digits == 0 {
            self.pos = start;
            return None;
        }
        if self.eat(b',') {
            while self.peek().map_or(false, |byte| byte.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if !self.eat(b'}') {
            self.pos = start;
            return None;
        }
        Some(Repeat { min })
    }

    /// One escape sequence.
    fn escape(&mut self) -> Piece {
        self.pos += 1; // '\\'
        let byte = match self.peek() {
            Some(byte) => byte,
            None => {
                self.bail = true;
                return Piece::Consumed(None);
            }
        };
        match byte {
            b'd' | b'D' | b's' | b'S' | b'w' | b'W' => {
                self.pos += 1;
                Piece::Consumed(None)
            }
            b'p' | b'P' => {
                self.pos += 1;
                if self.eat(b'{') {
                    self.skip_until(b'}');
                } else if self.next_char().is_none() {
                    // Single-letter shorthand (`\pL`): the letter belongs to
                    // the property, and a missing one is not trusted.
                    self.bail = true;
                }
                Piece::Consumed(None)
            }
            b'b' | b'B' | b'A' | b'z' => {
                self.pos += 1;
                Piece::Zero
            }
            b'x' => self.hex_escape(),
            b'u' | b'U' => {
                self.pos += 1;
                if self.eat(b'{') {
                    match self.braced_char() {
                        Some(ch) => Piece::Literal(ch.to_string()),
                        None => Piece::Consumed(None),
                    }
                } else {
                    self.bail = true;
                    Piece::Consumed(None)
                }
            }
            b'n' => {
                self.pos += 1;
                Piece::Literal("\n".to_string())
            }
            b'r' => {
                self.pos += 1;
                Piece::Literal("\r".to_string())
            }
            b't' => {
                self.pos += 1;
                Piece::Literal("\t".to_string())
            }
            b'f' => {
                self.pos += 1;
                Piece::Literal("\u{0C}".to_string())
            }
            b'a' => {
                self.pos += 1;
                Piece::Literal("\u{07}".to_string())
            }
            b'v' => {
                self.pos += 1;
                Piece::Literal("\u{0B}".to_string())
            }
            // Backreferences or octal escapes: not proof-friendly.
            b'0'..=b'9' | b'k' | b'g' => {
                self.bail = true;
                self.pos += 1;
                Piece::Consumed(None)
            }
            _ if !byte.is_ascii_alphanumeric() => match self.next_char() {
                Some(ch) => Piece::Literal(ch.to_string()),
                None => Piece::End,
            },
            _ => {
                self.bail = true;
                self.pos += 1;
                Piece::Consumed(None)
            }
        }
    }

    /// `\xNN` (ASCII only: high bytes change meaning under `(?-u:...)`) or
    /// `\x{...}`.
    fn hex_escape(&mut self) -> Piece {
        self.pos += 1; // 'x'
        if self.eat(b'{') {
            return match self.braced_char() {
                Some(ch) => Piece::Literal(ch.to_string()),
                None => Piece::Consumed(None),
            };
        }
        let mut value: u32 = 0;
        for _ in 0..2 {
            match self.peek().filter(|byte| byte.is_ascii_hexdigit()) {
                Some(byte) => {
                    value = value * 16 + u32::from(hex_value(byte));
                    self.pos += 1;
                }
                None => {
                    self.bail = true;
                    return Piece::Consumed(None);
                }
            }
        }
        if value > 0x7F {
            self.bail = true;
            return Piece::Consumed(None);
        }
        match char::from_u32(value) {
            Some(ch) => Piece::Literal(ch.to_string()),
            None => Piece::Consumed(None),
        }
    }

    /// Hex digits up to `}` (the `{` is already consumed), as a char.
    fn braced_char(&mut self) -> Option<char> {
        let mut value: u32 = 0;
        let mut digits = 0usize;
        loop {
            match self.peek() {
                None => {
                    self.bail = true;
                    return None;
                }
                Some(b'}') => {
                    self.pos += 1;
                    if digits == 0 {
                        self.bail = true;
                        return None;
                    }
                    return match char::from_u32(value) {
                        Some(ch) => Some(ch),
                        None => {
                            self.bail = true;
                            None
                        }
                    };
                }
                Some(byte) => match char::from(byte).to_digit(16) {
                    Some(digit) => {
                        value = value.saturating_mul(16).saturating_add(digit);
                        self.pos += 1;
                        digits += 1;
                    }
                    None => {
                        self.bail = true;
                        self.skip_until(b'}');
                        return None;
                    }
                },
            }
        }
    }

    /// Skip a `[...]` class; it can never contribute a required literal.
    fn class(&mut self) {
        self.pos += 1; // '['
        self.eat(b'^');
        self.eat(b']'); // a leading ']' is a literal member
        loop {
            match self.peek() {
                None => {
                    self.bail = true;
                    return;
                }
                Some(b']') => {
                    self.pos += 1;
                    return;
                }
                Some(b'\\') => self.class_escape(),
                Some(b'[') => {
                    // POSIX bracket expression (`[[:alpha:]]`) or nested
                    // class set (`[a&&[b]]`); only the former can be skipped
                    // with confidence.
                    let close = match self.pat.as_bytes().get(self.pos + 1) {
                        Some(b':') => b':',
                        Some(b'.') => b'.',
                        Some(b'=') => b'=',
                        _ => {
                            self.bail = true;
                            return;
                        }
                    };
                    self.pos += 2;
                    loop {
                        match self.pat.as_bytes().get(self.pos) {
                            None => {
                                self.bail = true;
                                return;
                            }
                            Some(&byte)
                                if byte == close
                                    && self.pat.as_bytes().get(self.pos + 1) == Some(&b']') =>
                            {
                                self.pos += 2;
                                break;
                            }
                            Some(_) => self.pos += 1,
                        }
                    }
                }
                Some(_) => self.pos += 1,
            }
        }
    }

    /// Skip one escape inside a class (it can hide a `]`).
    fn class_escape(&mut self) {
        self.pos += 1; // '\\'
        match self.peek() {
            None => self.bail = true,
            Some(b'x') => {
                self.pos += 1;
                if self.eat(b'{') {
                    self.skip_until(b'}');
                } else {
                    for _ in 0..2 {
                        if self.peek().map_or(false, |byte| byte.is_ascii_hexdigit()) {
                            self.pos += 1;
                        } else {
                            self.bail = true;
                            return;
                        }
                    }
                }
            }
            Some(b'u') | Some(b'U') => {
                self.pos += 1;
                if self.eat(b'{') {
                    self.skip_until(b'}');
                } else {
                    self.bail = true;
                }
            }
            Some(b'p') | Some(b'P') => {
                self.pos += 1;
                if self.eat(b'{') {
                    self.skip_until(b'}');
                } else if self.next_char().is_none() {
                    self.bail = true;
                }
            }
            Some(_) => {
                let _ = self.next_char();
            }
        }
    }

    /// One `(...)` group.
    fn group(&mut self) -> Piece {
        self.pos += 1; // '('
        if !self.eat(b'?') {
            let required = self.alt();
            if !self.eat(b')') {
                self.bail = true;
            }
            return Piece::Consumed(required);
        }
        match self.peek() {
            Some(b':') => {
                self.pos += 1;
                let required = self.alt();
                if !self.eat(b')') {
                    self.bail = true;
                }
                Piece::Consumed(required)
            }
            // Look-around: zero-width, and its content is not part of the
            // match; a negative assertion would even invert a literal found
            // inside, so skip it entirely.
            Some(b'=') | Some(b'!') => {
                self.pos += 1;
                let _ = self.alt();
                if !self.eat(b')') {
                    self.bail = true;
                }
                Piece::Zero
            }
            Some(b'<') => match self.pat.as_bytes().get(self.pos + 1) {
                Some(b'=') | Some(b'!') => {
                    self.pos += 2;
                    let _ = self.alt();
                    if !self.eat(b')') {
                        self.bail = true;
                    }
                    Piece::Zero
                }
                _ => {
                    self.pos += 1; // '<'
                    self.skip_until(b'>');
                    let required = self.alt();
                    if !self.eat(b')') {
                        self.bail = true;
                    }
                    Piece::Consumed(required)
                }
            },
            Some(b'P') => {
                self.pos += 1;
                if !self.eat(b'<') {
                    self.bail = true;
                    return Piece::Consumed(None);
                }
                self.skip_until(b'>');
                let required = self.alt();
                if !self.eat(b')') {
                    self.bail = true;
                }
                Piece::Consumed(required)
            }
            _ => {
                // Flags: `(?ims)`, `(?i:...)`, `(?-i)`...
                let mut scoped = false;
                let mut changes_literals = false;
                loop {
                    match self.peek() {
                        Some(b':') => {
                            self.pos += 1;
                            scoped = true;
                            break;
                        }
                        Some(b')') => {
                            self.pos += 1;
                            break;
                        }
                        Some(byte) if byte.is_ascii_alphabetic() || byte == b'-' => {
                            if byte == b'i' || byte == b'x' {
                                changes_literals = true;
                            }
                            self.pos += 1;
                        }
                        _ => {
                            self.bail = true;
                            break;
                        }
                    }
                }
                if changes_literals {
                    // Case folding or whitespace mode changes what a literal
                    // means; stop trusting literals from here on.
                    self.bail = true;
                }
                if scoped {
                    let _ = self.alt();
                    if !self.eat(b')') {
                        self.bail = true;
                    }
                    Piece::Consumed(None)
                } else {
                    Piece::Zero
                }
            }
        }
    }
}

/// Record the longer of `best` and `candidate` (the first wins on ties).
fn consider(best: &mut Option<String>, candidate: Option<String>) {
    if let Some(candidate) = candidate {
        if !candidate.is_empty()
            && best
                .as_ref()
                .map_or(true, |current| candidate.len() > current.len())
        {
            *best = Some(candidate);
        }
    }
}

/// Move the pending literal run into the best-literal slot.
fn flush_run(run: &mut String, best: &mut Option<String>) {
    if !run.is_empty() {
        consider(best, Some(std::mem::take(run)));
    }
}

/// `literal` repeated `min` times, capped: a prefix is still required.
fn repeat_literal(literal: &str, min: u32) -> String {
    literal.repeat(min.min(LITERAL_REPEAT_CAP) as usize)
}

fn hex_value(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => byte - b'A' + 10,
    }
}

/// Compile caches for regular expressions. Values are `Arc<...>`: cloning an
/// `Arc` is cheap and keeps the compiled lazy-DFA cache shared, whereas
/// cloning a bare `Regex` resets its internal cache pool (measured ~70x
/// slower). Each map is capped, so hostile patterns cannot grow the cache
/// without bound. Invalid patterns are cached as `None` too. `anchored` holds
/// the `^(?:pattern)$` wrappers used by [`full_match`].
#[derive(Default)]
struct RegexCache {
    plain: HashMap<String, Option<Arc<CachedRegex>>>,
    anchored: HashMap<String, Option<Arc<AnchoredRegex>>>,
}

fn regex_cache() -> &'static Mutex<RegexCache> {
    static CACHE: OnceLock<Mutex<RegexCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(RegexCache::default()))
}

/// Clone of the cached value for `pattern`, if the cache knows it.
fn cache_lookup<T>(map: &HashMap<String, Option<Arc<T>>>, pattern: &str) -> Option<Option<Arc<T>>> {
    map.get(pattern).cloned()
}

fn cache_store<T>(map: &mut HashMap<String, Option<Arc<T>>>, pattern: &str, value: Option<Arc<T>>) {
    if map.len() >= CACHE_CAP {
        map.clear();
    }
    map.insert(pattern.to_string(), value);
}

/// Compile-once access to `pattern` (`None` when it is invalid).
fn cached_regex(pattern: &str) -> Option<Arc<CachedRegex>> {
    let cache = regex_cache();
    if let Ok(map) = cache.lock() {
        if let Some(hit) = cache_lookup(&map.plain, pattern) {
            return hit;
        }
    }
    let compiled = Regex::new(pattern)
        .ok()
        .map(|re| Arc::new(CachedRegex::new(re)));
    if let Ok(mut map) = cache.lock() {
        cache_store(&mut map.plain, pattern, compiled.clone());
    }
    compiled
}

/// Compile `pattern` anchored to the whole input. Used by [`full_match`]
/// (and [`full_match_fast`]) only, so it is not on the hot path.
fn anchored_regex(pattern: &str) -> Option<Arc<AnchoredRegex>> {
    let cache = regex_cache();
    if let Ok(map) = cache.lock() {
        if let Some(hit) = cache_lookup(&map.anchored, pattern) {
            return hit;
        }
    }
    let compiled = Regex::new(&format!("^(?:{})$", pattern)).ok().map(|re| {
        Arc::new(AnchoredRegex {
            re,
            dfa: OnceLock::new(),
        })
    });
    if let Ok(mut map) = cache.lock() {
        cache_store(&mut map.anchored, pattern, compiled.clone());
    }
    compiled
}

/// Whether `re` matches the entire `text`.
///
/// The bounds of the leftmost match decide most cases. When that match starts
/// at 0 but stops early (`a|aa` on `"aa"` finds only `"a"`), an anchored retry
/// checks whether another branch covers the whole text. If the anchored form
/// cannot be compiled, the safe answer `false` is kept.
fn full_match(re: &Regex, text: &str) -> bool {
    match re.find(text) {
        Some(m) if m.start() == 0 && m.end() == text.len() => true,
        Some(m) if m.start() == 0 => {
            anchored_regex(re.as_str()).map_or(false, |anchored| anchored.re.is_match(text))
        }
        _ => false,
    }
}

/// [`full_match`] accelerated by the anchored DFA.
///
/// `^(?:pattern)$` matches exactly the texts [`full_match`] accepts, so once
/// it compiles the DFA (or the anchored `Regex`) decides directly; the
/// literal prefilter still rejects absent-literal texts before any scan.
fn full_match_fast(entry: &CachedRegex, text: &str) -> bool {
    if entry.literal_exact {
        return entry
            .literal
            .as_ref()
            .map_or(false, |literal| text == literal.needle.as_ref());
    }
    if let Some(literal) = &entry.literal {
        if !literal.is_present(text) {
            return false;
        }
    }
    match anchored_regex(entry.re.as_str()) {
        Some(anchored) => match anchored.dfa() {
            Some(dfa) => dfa_is_match(dfa, text).unwrap_or_else(|| anchored.re.is_match(text)),
            None => anchored.re.is_match(text),
        },
        None => full_match(entry.re(), text),
    }
}

/// Append `value` to `out` as a JSON string literal (quotes included).
///
/// Written by hand to keep this module's dependencies at std + rusqlite +
/// regex. Invalid UTF-8 cannot reach here (Rust strings are always valid), so
/// slicing `value` at ASCII byte positions always lands on char boundaries.
fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    let mut start = 0usize;
    for (i, &b) in value.as_bytes().iter().enumerate() {
        let escape: Option<&str> = match b {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            b'\n' => Some("\\n"),
            b'\r' => Some("\\r"),
            b'\t' => Some("\\t"),
            0x08 => Some("\\b"),
            0x0C => Some("\\f"),
            b if b < 0x20 => None,
            _ => continue,
        };
        out.push_str(&value[start..i]);
        match escape {
            Some(seq) => out.push_str(seq),
            None => {
                // Remaining control characters: \u00XX.
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
        start = i + 1;
    }
    out.push_str(&value[start..]);
    out.push('"');
}

/// JSON array describing the first match of `re` in `text`.
///
/// Layout: one object per named group in group order (`{"name":"value"}`,
/// with `null` when the group did not participate), followed by the
/// positional groups `"group0"`, `"group1"`, ... (empty string when a group
/// did not participate). Returns `None` when there is no match.
fn captures_json(re: &Regex, text: &str) -> Option<String> {
    let caps = re.captures(text)?;
    let mut out = String::with_capacity(32 + 8 * caps.len());
    out.push('[');
    let mut first = true;
    for (idx, name) in re.capture_names().enumerate() {
        if let Some(name) = name {
            if !first {
                out.push(',');
            }
            first = false;
            out.push('{');
            push_json_string(&mut out, name);
            out.push(':');
            match caps.get(idx) {
                Some(m) => push_json_string(&mut out, m.as_str()),
                None => out.push_str("null"),
            }
            out.push('}');
        }
    }
    for idx in 0..caps.len() {
        if !first {
            out.push(',');
        }
        first = false;
        push_json_string(&mut out, caps.get(idx).map_or("", |m| m.as_str()));
    }
    out.push(']');
    Some(out)
}

/// JSON array with one entry per match of `re` in `text`; each entry is the
/// array of capture values: index 0 is the whole match, later indexes are the
/// groups (`null` when a group did not participate). Zero-width matches are
/// included and the empty text yields `[[""]]`, exactly like the `regex`
/// crate's iterator.
fn captures_all_json(re: &Regex, text: &str) -> String {
    let mut out = String::with_capacity(16);
    out.push('[');
    let mut first = true;
    for caps in re.captures_iter(text) {
        if !first {
            out.push(',');
        }
        first = false;
        out.push('[');
        for idx in 0..caps.len() {
            if idx > 0 {
                out.push(',');
            }
            match caps.get(idx) {
                Some(m) => push_json_string(&mut out, m.as_str()),
                None => out.push_str("null"),
            }
        }
        out.push(']');
    }
    out.push(']');
    out
}

/// Append the decimal form of `n` without allocating (byte offsets can be
/// formatted millions of times in one call).
fn push_usize(out: &mut String, mut n: usize) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    // Digits are ASCII, so the slice is always valid UTF-8.
    out.push_str(std::str::from_utf8(&buf[i..]).unwrap_or(""));
}

/// All matches joined with `|` (`"m1|m2|..."`). Empty when nothing matches.
fn find_all_text(re: &Regex, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for m in re.find_iter(text) {
        if !first {
            out.push('|');
        }
        first = false;
        out.push_str(m.as_str());
    }
    out
}

/// All matches as `start:end` byte offsets joined with `|`.
fn positions(re: &Regex, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for m in re.find_iter(text) {
        if !first {
            out.push('|');
        }
        first = false;
        push_usize(&mut out, m.start());
        out.push(':');
        push_usize(&mut out, m.end());
    }
    out
}

/// Split `text` on `re` and join the parts with `|`. Empty parts are kept,
/// so `",a"` split on `","` gives `"|a"`.
fn split_join(re: &Regex, text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for part in re.split(text) {
        if !first {
            out.push('|');
        }
        first = false;
        out.push_str(part);
    }
    out
}

/// The `n`-th capture group of the first match: `0` is the whole match,
/// positive values count from the left, negative values from the right
/// (`-1` is the last group). Non-participating and out-of-range groups are
/// `None`.
///
/// The index is validated against the compiled pattern before matching, so an
/// out-of-range `n` never scans the text, and `n = 0` uses a plain find
/// instead of the capture engine.
fn nth_capture(re: &Regex, text: &str, n: i64) -> Option<String> {
    let len = i64::try_from(re.captures_len()).ok()?;
    let idx = if n < 0 { len.checked_add(n)? } else { n };
    if idx < 0 || idx >= len {
        return None;
    }
    let idx = usize::try_from(idx).ok()?;
    if idx == 0 {
        return re.find(text).map(|m| m.as_str().to_string());
    }
    let caps = re.captures(text)?;
    caps.get(idx).map(|m| m.as_str().to_string())
}

/// Walks non-overlapping matches with exactly the semantics of the `regex`
/// crate's `find_iter` (including its handling of empty matches) while keeping
/// its position in plain fields. The table-valued function can therefore be
/// parked between rows and stops as soon as SQLite stops asking for rows,
/// instead of materialising every match up front.
struct MatchSpans {
    pos: usize,
    last_end: Option<usize>,
}

impl MatchSpans {
    fn new() -> Self {
        Self {
            pos: 0,
            last_end: None,
        }
    }

    /// The next match as `(start, end)` byte offsets.
    fn next(&mut self, re: &Regex, text: &str) -> Option<(usize, usize)> {
        loop {
            if self.pos > text.len() {
                return None;
            }
            let m = re.find_at(text, self.pos)?;
            let (start, end) = (m.start(), m.end());
            if start == end && self.last_end == Some(end) {
                // Same rule as the regex crate: an empty match touching the
                // previous match is dropped and the search moves one byte on.
                // `find_at` accepts a start that is not a char boundary, and
                // at the end of the text there is nothing left to find.
                if end >= text.len() {
                    return None;
                }
                self.pos = end + 1;
                continue;
            }
            self.pos = end;
            self.last_end = Some(end);
            return Some((start, end));
        }
    }
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    // Arguments are (text, pattern) for every two-argument function.
    db.create_scalar_function("regex_count", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| {
            if entry.may_match(&text) {
                let count = entry.re().find_iter(&text).count();
                i64::try_from(count).map_or(i64::MAX, |n| n)
            } else {
                0
            }
        }))
    })?;
    db.create_scalar_function("regex_full_match", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| full_match_fast(&entry, &text) as i64))
    })?;
    db.create_scalar_function("regex_captures", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).and_then(|entry| {
            if entry.may_match(&text) {
                captures_json(entry.re(), &text)
            } else {
                None
            }
        }))
    })?;
    db.create_scalar_function("regex_find_all_text", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| {
            if entry.may_match(&text) {
                find_all_text(entry.re(), &text)
            } else {
                String::new()
            }
        }))
    })?;
    db.create_scalar_function("regex_positions", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| {
            if entry.may_match(&text) {
                positions(entry.re(), &text)
            } else {
                String::new()
            }
        }))
    })?;
    db.create_scalar_function("regex_is_valid", 1, flags(), |ctx| {
        let pattern = s(ctx, 0)?;
        Ok(cached_regex(&pattern).is_some() as i64)
    })?;
    db.create_scalar_function("regex_split", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| {
            if entry.may_match(&text) {
                split_join(entry.re(), &text)
            } else {
                text
            }
        }))
    })?;
    db.create_scalar_function("regex_escape", 1, flags(), |ctx| {
        Ok(regex::escape(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("regex_nth_capture", 3, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        let n = int(ctx, 2)?;
        Ok(cached_regex(&pattern).and_then(|entry| {
            if entry.may_match(&text) {
                nth_capture(entry.re(), &text, n)
            } else {
                None
            }
        }))
    })?;
    db.create_scalar_function("regex_captures_all", 2, flags(), |ctx| {
        let text = s(ctx, 0)?;
        let pattern = s(ctx, 1)?;
        Ok(cached_regex(&pattern).map(|entry| {
            if entry.may_match(&text) {
                captures_all_json(entry.re(), &text)
            } else {
                "[]".to_string()
            }
        }))
    })?;

    // Table-valued function: one row per match.
    const MODULE: Module<FindAllTab> = Module::eponymous_only_module();
    db.create_module(c"regex_find_all", &MODULE, None::<()>)?;
    Ok(())
}

/// Virtual table behind `regex_find_all(pattern, text)`.
#[repr(C)]
struct FindAllTab {
    base: ffi::sqlite3_vtab,
}

unsafe impl Send for FindAllTab {}

unsafe impl VTab for FindAllTab {
    type Aux = ();
    type Cursor<'a> = FindAllCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        _database_name: &str,
        _table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        Ok((
            Cow::Borrowed(c"CREATE TABLE x(match, start, end, pattern hidden, text hidden)"),
            Self {
                base: ffi::sqlite3_vtab::default(),
            },
        ))
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num: c_int = 0;
        // Only the hidden `pattern` (3) and `text` (4) columns can be
        // constrained; the first usable equality constraint per column wins.
        let mut pattern_arg: Option<usize> = None;
        let mut text_arg: Option<usize> = None;
        for (i, constraint) in info.constraints().enumerate() {
            if !constraint.is_usable()
                || constraint.operator() != IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
            {
                continue;
            }
            match constraint.column() {
                3 if pattern_arg.is_none() => pattern_arg = Some(i),
                4 if text_arg.is_none() => text_arg = Some(i),
                _ => {}
            }
        }
        // Arguments are consumed in column order (pattern, then text) so the
        // cursor can read them positionally regardless of the query order.
        let mut argv: c_int = 1;
        if let Some(i) = pattern_arg {
            idx_num |= 1;
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(argv);
            usage.set_omit(true);
            argv += 1;
        }
        if let Some(i) = text_arg {
            idx_num |= 2;
            let mut usage = info.constraint_usage(i);
            usage.set_argv_index(argv);
            usage.set_omit(true);
        }
        info.set_idx_num(idx_num);
        info.set_estimated_cost(10.0);
        info.set_estimated_rows(100);
        Ok(true)
    }

    fn open(&self) -> Result<FindAllCursor> {
        Ok(FindAllCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            text: String::new(),
            re: None,
            spans: MatchSpans::new(),
            current: None,
            rowid: 0,
        })
    }
}

#[repr(C)]
struct FindAllCursor {
    base: ffi::sqlite3_vtab_cursor,
    /// Haystack owned by the cursor; the `match` column is a slice of it, so
    /// no per-row `String` is allocated.
    text: String,
    re: Option<Arc<CachedRegex>>,
    spans: MatchSpans,
    current: Option<(usize, usize)>,
    rowid: i64,
}

impl FindAllCursor {
    fn advance(&mut self) {
        self.rowid = self.rowid.saturating_add(1);
        self.current = match self.re.as_ref() {
            Some(entry) => self.spans.next(entry.re(), &self.text),
            None => None,
        };
    }
}

/// `usize` byte offset as the INTEGER SQLite sees.
fn offset_to_i64(offset: usize) -> i64 {
    i64::try_from(offset).unwrap_or(i64::MAX)
}

unsafe impl VTabCursor for FindAllCursor {
    fn filter(
        &mut self,
        idx_num: c_int,
        _idx_str: Option<&CStr>,
        args: &Filters<'_>,
    ) -> Result<()> {
        let mut pattern = String::new();
        let mut text = String::new();
        let mut arg = 0usize;
        for bit in 0..2 {
            if idx_num & (1 << bit) != 0 {
                let value = args.get::<Option<String>>(arg)?;
                arg += 1;
                if let Some(value) = value {
                    if bit == 0 {
                        pattern = value;
                    } else {
                        text = value;
                    }
                }
            }
        }
        self.re = cached_regex(&pattern).filter(|entry| entry.may_match(&text));
        self.text = text;
        self.spans = MatchSpans::new();
        self.current = None;
        self.rowid = 0;
        self.advance();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.advance();
        Ok(())
    }

    fn eof(&self) -> bool {
        self.current.is_none()
    }

    fn column(&self, ctx: &mut VTabContext, i: c_int) -> Result<()> {
        match (self.current, i) {
            (Some((start, end)), 0) => ctx.set_result(&self.text[start..end]),
            (Some((start, _)), 1) => ctx.set_result(offset_to_i64(start)),
            (Some((_, end)), 2) => ctx.set_result(offset_to_i64(end)),
            _ => ctx.set_result(None::<String>),
        }?;
        Ok(())
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.rowid)
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::types::FromSql;
    use rusqlite::Connection;

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    /// Run a one-column, one-row query.
    fn one<T: FromSql>(db: &Connection, sql: &str) -> Result<T> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn count_and_full_match_handle_invalid_patterns() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<i64>>(&db, r"select regex_count('a1b22', '\d+')")?,
            Some(2)
        );
        // Alternation must be checked against the whole input, not only the
        // leftmost-first match.
        assert_eq!(
            one::<i64>(&db, r"select regex_full_match('aa', 'a|aa')")?,
            1
        );
        assert_eq!(
            one::<i64>(&db, r"select regex_full_match('xaa', 'a|aa')")?,
            0
        );
        assert_eq!(
            one::<Option<i64>>(&db, r"select regex_count('abc', '(')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn captures_render_json() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<String>>(
                &db,
                r"select regex_captures('2024-05', '(?P<year>\d{4})-(?P<month>\d{2})')"
            )?,
            Some(r#"[{"year":"2024"},{"month":"05"},"2024-05","2024","05"]"#.to_string())
        );
        // Non-participating named groups are null; positional ones are "".
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures('a', '(?P<a>a)(?P<b>b)?')")?,
            Some(r#"[{"a":"a"},{"b":null},"a","a",""]"#.to_string())
        );
        // Quotes and backslashes are escaped.
        assert_eq!(
            one::<Option<String>>(&db, r#"select regex_captures('a"b', '(a"b)')"#)?,
            Some(r#"["a\"b","a\"b"]"#.to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures('abc', '\d+')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn lists_positions_and_split() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_find_all_text('a1b22', '\d+')")?,
            Some("1|22".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('a1b22', '\d+')")?,
            Some("1:2|3:5".to_string())
        );
        // Offsets are byte offsets, not character offsets.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('あ1い', '\d')")?,
            Some("3:4".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_split('a,b,c', ',')")?,
            Some("a|b|c".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_split(',a', ',')")?,
            Some("|a".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_find_all_text('abc', '\d+')")?,
            Some(String::new())
        );
        Ok(())
    }

    #[test]
    fn validation_and_escaping() -> Result<()> {
        let db = db()?;
        assert_eq!(one::<i64>(&db, r"select regex_is_valid('[a-z]+')")?, 1);
        assert_eq!(one::<i64>(&db, r"select regex_is_valid('(')")?, 0);
        assert_eq!(
            one::<String>(&db, r"select regex_escape('a.b*c')")?,
            "a\\.b\\*c"
        );
        assert_eq!(
            one::<String>(&db, r"select regex_escape('日本.')")?,
            "日本\\."
        );
        Ok(())
    }

    #[test]
    fn nth_capture_indexes_groups() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_nth_capture('ab', '(a)(b)', 2)")?,
            Some("b".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_nth_capture('ab', '(a)(b)', -1)")?,
            Some("b".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_nth_capture('ab', '(a)(b)', 9)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn find_all_table_function_yields_positions() -> Result<()> {
        let db = db()?;
        let mut stmt =
            db.prepare(r"select match, start, end from regex_find_all('\d+', 'a12b345')")?;
        let rows: Vec<(String, i64, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            rows,
            vec![("12".to_string(), 1, 3), ("345".to_string(), 4, 7)]
        );
        // An invalid pattern yields no rows instead of an error.
        assert_eq!(
            one::<i64>(&db, r"select count(*) from regex_find_all('(', 'abc')")?,
            0
        );
        Ok(())
    }

    #[test]
    fn empty_patterns_and_zero_width_matches() -> Result<()> {
        let db = db()?;
        // Empty pattern matches at every char boundary (byte offsets).
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('abc', '')")?,
            Some("0:0|1:1|2:2|3:3".to_string())
        );
        // Multibyte text: boundaries are 0 and 3, never the middle byte.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('あ', '')")?,
            Some("0:0|3:3".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_find_all_text('abc', '')")?,
            Some("|a|b|c|".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_split('abc', '')")?,
            Some("|a|b|c|".to_string())
        );
        // a* must terminate and follow the regex crate's iterator semantics.
        assert_eq!(
            one::<Option<i64>>(&db, r"select regex_count('aaa', 'a*')")?,
            Some(1)
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('baa', 'a*')")?,
            Some("0:0|1:3".to_string())
        );
        // Empty pattern is valid and fully matches the empty string only.
        assert_eq!(one::<i64>(&db, r"select regex_full_match('', '')")?, 1);
        assert_eq!(one::<i64>(&db, r"select regex_full_match('x', '')")?, 0);
        Ok(())
    }

    #[test]
    fn unicode_classes_and_multibyte_boundaries() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<String>>(
                &db,
                r"select regex_find_all_text('あいう カナ', '\p{Hiragana}+')"
            )?,
            Some("あいう".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_positions('あ1い', '\d')")?,
            Some("3:4".to_string())
        );
        // Named groups work with multibyte values.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures('日-本', '(?P<a>.)-(?P<b>.)')")?,
            Some(r#"[{"a":"日"},{"b":"本"},"日-本","日","本"]"#.to_string())
        );
        Ok(())
    }

    #[test]
    fn captures_all_extracts_every_match() -> Result<()> {
        let db = db()?;
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures_all('a1b2', '([a-z])(\d)')")?,
            Some(r#"[["a1","a","1"],["b2","b","2"]]"#.to_string())
        );
        // Non-participating groups are null.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures_all('a ab', 'a(b)?')")?,
            Some(r#"[["a",null],["ab","b"]]"#.to_string())
        );
        // Zero-width matches are listed too.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures_all('あ', '')")?,
            Some(r#"[[""],[""]]"#.to_string())
        );
        // A valid pattern without matches gives an empty array; an invalid
        // pattern gives NULL like the other scalar functions.
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures_all('abc', '\d+')")?,
            Some("[]".to_string())
        );
        assert_eq!(
            one::<Option<String>>(&db, r"select regex_captures_all('abc', '(')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn find_all_table_function_handles_empty_matches_and_limit() -> Result<()> {
        let db = db()?;
        let mut stmt = db.prepare(r"select match, start, end from regex_find_all('a*', 'baa')")?;
        let rows: Vec<(String, i64, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rows, vec![(String::new(), 0, 0), ("aa".to_string(), 1, 3)]);
        // Empty pattern on multibyte text: one row per char boundary.
        let mut stmt = db.prepare(r"select start, end from regex_find_all('', 'あ')")?;
        let rows: Vec<(i64, i64)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rows, vec![(0, 0), (3, 3)]);
        // LIMIT stops the cursor early but must not change the rows kept.
        let mut stmt = db.prepare(r"select match from regex_find_all('\d', '12345') limit 2")?;
        let rows: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(rows, vec!["1".to_string(), "2".to_string()]);
        Ok(())
    }

    #[test]
    fn required_literal_is_conservative() {
        let lit = |pattern: &str| required_literal(pattern).map(|l| l.needle.to_string());
        assert_eq!(lit(r"\d+"), None);
        assert_eq!(lit(r"\w+"), None);
        assert_eq!(lit("a*"), None);
        assert_eq!(lit(r"ERROR\d+"), Some("ERROR".to_string()));
        assert_eq!(lit(r"(?:ab|cd)+"), None);
        assert_eq!(lit(r"(?:abc|abd)"), Some("ab".to_string()));
        assert_eq!(lit(r"(ab)+?x"), Some("ab".to_string()));
        assert_eq!(lit(r"a{3}"), Some("aaa".to_string()));
        assert_eq!(lit(r"(?i)error"), None);
        assert_eq!(lit(r"[[:alpha:]]+"), None);
        assert_eq!(lit(r"(?=abc)def"), Some("def".to_string()));
        assert_eq!(lit(r"a(?=x)b"), Some("ab".to_string()));
        assert_eq!(lit(r"dog$"), Some("dog".to_string()));
    }

    #[test]
    fn required_literal_never_hides_a_match() {
        let patterns = [
            r"\d+",
            r"\w+",
            r"ERROR\d+",
            r"^The",
            r"dog$",
            r"(?i)quick",
            r"a|b",
            r"(?:ab|cd)+",
            r"[[:alpha:]]+",
            r"(ab)+?x",
            r"a{3}",
            r"(?=abc)def",
            r"a(?=x)b",
            r"\p{Greek}+",
            r"(?m)^x",
            r"a\x41b",
            r"(?P<name>\d+)",
            r"[a&&b]",
            r"(?s).+",
            r"\bfoo\b",
            r"[\d&&[^5]]+",
        ];
        let texts = [
            "",
            "The quick brown fox 0123456789",
            "ERROR 42",
            "ERROR42",
            "dog",
            "DOG",
            "aaaaaaaaaaa",
            "abababx",
            "xyx",
            "aAb",
            "def",
            "axb",
            "αβγ",
            "x\ny",
            "あ1い",
            "😀abc",
        ];
        for pattern in patterns {
            let Ok(re) = Regex::new(pattern) else {
                continue;
            };
            let entry = CachedRegex::new(re.clone());
            for text in texts {
                if re.is_match(text) {
                    assert!(entry.may_match(text), "{pattern:?} matched {text:?}");
                }
            }
        }
    }

    #[test]
    fn full_match_fast_agrees() {
        let patterns = [r"a|aa", r"dog$", r"^The", r"(?m)a$", r"", r"\d+"];
        let texts = [
            "",
            "aa",
            "a",
            "dog",
            "xdog",
            "dogx",
            "The quick",
            "a\nb",
            "42",
        ];
        for pattern in patterns {
            let Ok(re) = Regex::new(pattern) else {
                continue;
            };
            let entry = CachedRegex::new(re.clone());
            for text in texts {
                assert_eq!(
                    full_match(&re, text),
                    full_match_fast(&entry, text),
                    "{pattern:?} {text:?}"
                );
            }
        }
    }

    #[test]
    fn literal_pattern_detection() {
        assert!(is_literal_pattern("abc"));
        assert!(is_literal_pattern(r"a\.b"));
        assert!(is_literal_pattern(r"\x41\n"));
        assert!(!is_literal_pattern(r"\d"));
        assert!(!is_literal_pattern("a+"));
        assert!(!is_literal_pattern("(a)"));
        assert!(!is_literal_pattern("a|b"));
    }
}
