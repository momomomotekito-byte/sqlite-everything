//! Semantic versioning helpers: parsing, precedence comparison, range checks
//! and version bumps.
//!
//! Registered functions:
//! - `semver_major`, `semver_minor`, `semver_patch`: numeric components
//!   (pre-release and build metadata are ignored)
//! - `semver_valid`: 1 when the input is a valid SemVer 2.0.0 version, else 0
//! - `semver_compare`: -1, 0 or 1 following the SemVer precedence rules
//! - `semver_satisfies`: 1 when the version matches the range, else 0
//! - `semver_bump`: increments major, minor or patch and resets the lower parts
//! - `semver_coerce`: extracts a version from loose text (`v1.2` -> `1.2.0`)
//! - `semver_diff_type`: which core component differs (`major`, `minor`,
//!   `patch` or `none`)
//! - `semver_max_satisfying`: highest version from a list matching a range
//! - `semver_range_valid`: 1 when the range syntax is understood, else 0
//! - `semver_sort_key`: fixed-width key whose string order equals SemVer
//!   precedence, so it can be used directly in `ORDER BY`

use crate::util::{flags, opt_s, s};
use std::cmp::Ordering;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("semver_major", 1, flags(), |ctx| {
        let raw = s(ctx, 0)?;
        let version = parse(&raw).ok_or_else(|| invalid_version(&raw))?;
        to_i64(version.major)
    })?;
    db.create_scalar_function("semver_minor", 1, flags(), |ctx| {
        let raw = s(ctx, 0)?;
        let version = parse(&raw).ok_or_else(|| invalid_version(&raw))?;
        to_i64(version.minor)
    })?;
    db.create_scalar_function("semver_patch", 1, flags(), |ctx| {
        let raw = s(ctx, 0)?;
        let version = parse(&raw).ok_or_else(|| invalid_version(&raw))?;
        to_i64(version.patch)
    })?;
    db.create_scalar_function("semver_valid", 1, flags(), |ctx| {
        let raw = s(ctx, 0)?;
        Ok(if parse(&raw).is_some() { 1i64 } else { 0 })
    })?;
    db.create_scalar_function("semver_compare", 2, flags(), |ctx| {
        let a_raw = s(ctx, 0)?;
        let b_raw = s(ctx, 1)?;
        let a = parse(&a_raw).ok_or_else(|| invalid_version(&a_raw))?;
        let b = parse(&b_raw).ok_or_else(|| invalid_version(&b_raw))?;
        Ok(match compare(&a, &b) {
            Ordering::Less => -1i64,
            Ordering::Equal => 0i64,
            Ordering::Greater => 1i64,
        })
    })?;
    db.create_scalar_function("semver_satisfies", 2, flags(), |ctx| {
        let version_raw = s(ctx, 0)?;
        let range_raw = s(ctx, 1)?;
        // Predicate style: malformed versions or ranges simply do not match.
        let matched = match (parse_loose(&version_raw), parse_range(&range_raw)) {
            (Some(version), Some(comparators)) => comparators
                .iter()
                .all(|comparator| comparator.matches(&version)),
            _ => false,
        };
        Ok(if matched { 1i64 } else { 0 })
    })?;
    db.create_scalar_function("semver_bump", 2, flags(), |ctx| {
        let version_raw = s(ctx, 0)?;
        let part_raw = s(ctx, 1)?;
        let part = part_raw.trim().to_ascii_lowercase();
        let version = parse(&version_raw).ok_or_else(|| invalid_version(&version_raw))?;
        let bumped = bump(&version, &part).ok_or_else(|| {
            if matches!(part.as_str(), "major" | "minor" | "patch") {
                crate::util::err("semver component overflow while bumping")
            } else {
                crate::util::err(&format!(
                    "invalid bump part: {part_raw} (expected major, minor or patch)"
                ))
            }
        })?;
        Ok(bumped.to_string())
    })?;
    db.create_scalar_function("semver_coerce", 1, flags(), |ctx| {
        let raw = match opt_s(ctx, 0)? {
            Some(raw) => raw,
            None => return Ok(None::<String>),
        };
        Ok(coerce(&raw))
    })?;
    db.create_scalar_function("semver_diff_type", 2, flags(), |ctx| {
        let a_raw = s(ctx, 0)?;
        let b_raw = s(ctx, 1)?;
        let a = parse(&a_raw).ok_or_else(|| invalid_version(&a_raw))?;
        let b = parse(&b_raw).ok_or_else(|| invalid_version(&b_raw))?;
        Ok(diff_type(&a, &b))
    })?;
    db.create_scalar_function("semver_max_satisfying", 2, flags(), |ctx| {
        let list = match opt_s(ctx, 0)? {
            Some(list) => list,
            None => return Ok(None::<String>),
        };
        let range = match opt_s(ctx, 1)? {
            Some(range) => range,
            None => return Ok(None::<String>),
        };
        Ok(max_satisfying(&list, &range))
    })?;
    db.create_scalar_function("semver_range_valid", 1, flags(), |ctx| {
        let raw = match opt_s(ctx, 0)? {
            Some(raw) => raw,
            None => return Ok(0i64),
        };
        Ok(if parse_range(&raw).is_some() { 1i64 } else { 0 })
    })?;
    db.create_scalar_function("semver_sort_key", 1, flags(), |ctx| {
        let raw = match opt_s(ctx, 0)? {
            Some(raw) => raw,
            None => return Ok(None::<String>),
        };
        Ok(parse(&raw).map(|version| sort_key(&version)))
    })?;
    Ok(())
}

/// A parsed SemVer 2.0.0 version. Build metadata is validated but not stored,
/// because it does not participate in precedence rules.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    /// Raw dot-separated pre-release identifiers (`None` when absent). Keeping
    /// the validated text as one string avoids one allocation per identifier.
    pre: Option<Box<str>>,
}

impl Version {
    fn core(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
            pre: None,
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Parses a strict SemVer 2.0.0 string. Surrounding whitespace is ignored.
fn parse(input: &str) -> Option<Version> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }
    // Build metadata follows '+', pre-release follows '-'. The build part may
    // contain '-' but the pre-release part may not contain '+', so split on
    // '+' first.
    let (core_and_pre, build) = match text.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (text, None),
    };
    if let Some(build) = build {
        if !valid_dot_identifiers(build, false) {
            return None;
        }
    }
    let (core, pre) = match core_and_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (core_and_pre, None),
    };
    let mut numbers = core.split('.');
    let major = parse_core_number(numbers.next()?)?;
    let minor = parse_core_number(numbers.next()?)?;
    let patch = parse_core_number(numbers.next()?)?;
    if numbers.next().is_some() {
        return None;
    }
    let pre = match pre {
        Some(pre) => {
            if !valid_dot_identifiers(pre, true) {
                return None;
            }
            Some(Box::<str>::from(pre))
        }
        None => None,
    };
    Some(Version {
        major,
        minor,
        patch,
        pre,
    })
}

/// Like [`parse`], but tolerates a leading `v`/`V` prefix. Used where loose
/// input is expected (range matching), while `semver_valid` stays strict.
fn parse_loose(input: &str) -> Option<Version> {
    let text = input.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    parse(text)
}

fn parse_core_number(text: &str) -> Option<u64> {
    if !is_numeric(text) {
        return None;
    }
    // No leading zeros, except for the number zero itself.
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    // Overflowing u64 is rejected instead of wrapping or panicking.
    text.parse::<u64>().ok()
}

fn is_numeric(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// Validates a dot-separated identifier list (pre-release or build metadata).
/// For pre-release identifiers, numeric ones must not have leading zeros.
fn valid_dot_identifiers(text: &str, prerelease: bool) -> bool {
    if text.is_empty() {
        return false;
    }
    text.split('.').all(|id| {
        !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && (!prerelease || !is_numeric(id) || id.len() == 1 || !id.starts_with('0'))
    })
}

/// SemVer precedence: major, then minor, then patch, then pre-release.
fn compare(a: &Version, b: &Version) -> Ordering {
    a.major
        .cmp(&b.major)
        .then_with(|| a.minor.cmp(&b.minor))
        .then_with(|| a.patch.cmp(&b.patch))
        .then_with(|| compare_pre(a.pre.as_deref(), b.pre.as_deref()))
}

fn compare_pre(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        // A version without a pre-release has a higher precedence.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => {
            let mut a_ids = a.split('.');
            let mut b_ids = b.split('.');
            loop {
                match (a_ids.next(), b_ids.next()) {
                    (Some(x), Some(y)) => {
                        let ord = compare_identifier(x, y);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    // A larger set of identifiers has higher precedence when
                    // all shared identifiers are equal.
                    (Some(_), None) => return Ordering::Greater,
                    (None, Some(_)) => return Ordering::Less,
                    (None, None) => return Ordering::Equal,
                }
            }
        }
    }
}

fn compare_identifier(a: &str, b: &str) -> Ordering {
    match (is_numeric(a), is_numeric(b)) {
        // Numeric identifiers compare numerically. Leading zeros are rejected
        // while parsing, so length followed by lexicographic order is enough,
        // even for identifiers that do not fit in u64.
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        // Numeric identifiers have lower precedence than alphanumeric ones.
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

enum Comparator {
    Gt(Version),
    Ge(Version),
    Lt(Version),
    Le(Version),
    Eq(Version),
}

impl Comparator {
    fn matches(&self, version: &Version) -> bool {
        match self {
            Comparator::Gt(bound) => compare(version, bound) == Ordering::Greater,
            Comparator::Ge(bound) => compare(version, bound) != Ordering::Less,
            Comparator::Lt(bound) => compare(version, bound) == Ordering::Less,
            Comparator::Le(bound) => compare(version, bound) != Ordering::Greater,
            Comparator::Eq(bound) => compare(version, bound) == Ordering::Equal,
        }
    }
}

/// A possibly incomplete version used inside ranges (`1`, `1.2`, `v1.2.3`).
struct PartialVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
    pre: Option<Box<str>>,
}

impl PartialVersion {
    fn is_full(&self) -> bool {
        self.minor.is_some() && self.patch.is_some()
    }

    fn lower(&self) -> Version {
        Version {
            major: self.major,
            minor: self.minor.unwrap_or(0),
            patch: self.patch.unwrap_or(0),
            // Pre-release identifiers only make sense on a complete version.
            pre: if self.is_full() {
                self.pre.clone()
            } else {
                None
            },
        }
    }

    /// Exclusive upper bound of the wildcard range implied by a partial
    /// version: `1` -> `2.0.0`, `1.2` -> `1.3.0`.
    fn next(&self) -> Version {
        match (self.minor, self.patch) {
            (None, _) => Version::core(self.major.saturating_add(1), 0, 0),
            (Some(minor), None) => Version::core(self.major, minor.saturating_add(1), 0),
            (Some(minor), Some(patch)) => Version {
                major: self.major,
                minor,
                patch,
                pre: self.pre.clone(),
            },
        }
    }
}

/// Parses a whitespace-separated AND range such as `>=1.2.0 <2.0.0`.
/// Also supports `^1.2.0`, `~1.2.0`, a bare exact version `1.2.3`, partial
/// versions (`1`, `1.2` meaning wildcards), and a `v` prefix on versions.
/// An operator may be separated from its version by whitespace (`>= 1.2.0`).
/// Pre-release versions are compared by plain SemVer precedence.
fn parse_range(input: &str) -> Option<Vec<Comparator>> {
    let mut out = Vec::with_capacity(2);
    let mut tokens = input.split_whitespace();
    while let Some(token) = tokens.next() {
        if is_bare_operator(token) {
            let next = tokens.next()?;
            push_comparator(&format!("{token}{next}"), &mut out)?;
        } else {
            push_comparator(token, &mut out)?;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn is_bare_operator(token: &str) -> bool {
    matches!(token, ">=" | "<=" | "==" | ">" | "<" | "=" | "^" | "~")
}

fn push_comparator(token: &str, out: &mut Vec<Comparator>) -> Option<()> {
    let (op, rest) = split_operator(token);
    let version = parse_partial(rest)?;
    let lower = version.lower();
    match op {
        "" | "=" | "==" => {
            if version.is_full() {
                out.push(Comparator::Eq(lower));
            } else {
                out.push(Comparator::Ge(lower));
                out.push(Comparator::Lt(version.next()));
            }
        }
        ">=" => out.push(Comparator::Ge(lower)),
        ">" => {
            if version.is_full() {
                out.push(Comparator::Gt(lower));
            } else {
                out.push(Comparator::Ge(version.next()));
            }
        }
        "<=" => {
            if version.is_full() {
                out.push(Comparator::Le(lower));
            } else {
                out.push(Comparator::Lt(version.next()));
            }
        }
        "<" => out.push(Comparator::Lt(lower)),
        "^" => {
            out.push(Comparator::Ge(lower));
            out.push(Comparator::Lt(caret_upper(&version)));
        }
        "~" => {
            out.push(Comparator::Ge(lower));
            out.push(Comparator::Lt(tilde_upper(&version)));
        }
        _ => return None,
    }
    Some(())
}

/// Parses `[v]MAJOR[.MINOR[.PATCH[-PRE]]]` for use inside ranges.
fn parse_partial(input: &str) -> Option<PartialVersion> {
    let text = input.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    let (core_and_pre, build) = match text.split_once('+') {
        Some((left, right)) => (left, Some(right)),
        None => (text, None),
    };
    if let Some(build) = build {
        if !valid_dot_identifiers(build, false) {
            return None;
        }
    }
    let (core, pre) = match core_and_pre.split_once('-') {
        Some((left, right)) => (left, Some(right)),
        None => (core_and_pre, None),
    };
    let mut numbers = core.split('.');
    let major = parse_core_number(numbers.next()?)?;
    let minor = match numbers.next() {
        Some(text) => Some(parse_core_number(text)?),
        None => None,
    };
    let patch = match numbers.next() {
        Some(text) => Some(parse_core_number(text)?),
        None => None,
    };
    if numbers.next().is_some() {
        return None;
    }
    let pre = match pre {
        Some(pre) => {
            if !valid_dot_identifiers(pre, true) {
                return None;
            }
            Some(Box::<str>::from(pre))
        }
        None => None,
    };
    // `1.2-alpha` is ambiguous; require a complete version for pre-release.
    if pre.is_some() && (minor.is_none() || patch.is_none()) {
        return None;
    }
    Some(PartialVersion {
        major,
        minor,
        patch,
        pre,
    })
}

fn split_operator(token: &str) -> (&str, &str) {
    // Two-character operators must be checked before one-character ones.
    for op in [">=", "<=", "==", ">", "<", "=", "^", "~"] {
        if let Some(rest) = token.strip_prefix(op) {
            return (op, rest);
        }
    }
    ("", token)
}

/// Upper bound for a caret range: the leftmost non-zero component is bumped.
fn caret_upper(version: &PartialVersion) -> Version {
    if version.major > 0 {
        Version::core(version.major.saturating_add(1), 0, 0)
    } else {
        match version.minor {
            // `^0` means `<1.0.0`.
            None => Version::core(1, 0, 0),
            Some(0) => match version.patch {
                // `^0.0` means `<0.1.0`.
                None => Version::core(0, 1, 0),
                Some(patch) => Version::core(0, 0, patch.saturating_add(1)),
            },
            Some(minor) => Version::core(0, minor.saturating_add(1), 0),
        }
    }
}

/// Upper bound for a tilde range: `~1` -> `2.0.0`, `~1.2`/`~1.2.3` -> `1.3.0`.
fn tilde_upper(version: &PartialVersion) -> Version {
    match version.minor {
        None => Version::core(version.major.saturating_add(1), 0, 0),
        Some(minor) => Version::core(version.major, minor.saturating_add(1), 0),
    }
}

/// Increments the requested component and resets the lower ones.
/// Pre-release and build metadata are dropped.
fn bump(version: &Version, part: &str) -> Option<Version> {
    match part {
        "major" => version.major.checked_add(1).map(|n| Version::core(n, 0, 0)),
        "minor" => version
            .minor
            .checked_add(1)
            .map(|n| Version::core(version.major, n, 0)),
        "patch" => version
            .patch
            .checked_add(1)
            .map(|n| Version::core(version.major, version.minor, n)),
        _ => None,
    }
}

/// Which core component differs between two versions (pre-release and build
/// metadata are ignored, matching the SemVer notion of a version core).
fn diff_type(a: &Version, b: &Version) -> &'static str {
    if a.major != b.major {
        "major"
    } else if a.minor != b.minor {
        "minor"
    } else if a.patch != b.patch {
        "patch"
    } else {
        "none"
    }
}

/// Extracts a version from loose text. A valid version is normalized (build
/// metadata dropped); otherwise the first one to three numeric components are
/// taken and missing components are filled with zeros.
fn coerce(input: &str) -> Option<String> {
    if let Some(version) = parse(input) {
        return Some(version.to_string());
    }
    let text = input.trim();
    let bytes = text.as_bytes();
    let start = bytes.iter().position(|b| b.is_ascii_digit())?;
    let mut parts = [0u64; 3];
    let mut count = 0usize;
    let mut i = start;
    while count < 3 && i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            break;
        }
        let begin = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        // Byte offsets are on ASCII digit boundaries, so slicing is safe.
        parts[count] = text[begin..i].parse::<u64>().ok()?;
        count += 1;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
        } else {
            break;
        }
    }
    if count == 0 {
        return None;
    }
    Some(format!("{}.{}.{}", parts[0], parts[1], parts[2]))
}

/// Highest version of a comma/whitespace separated list that satisfies the
/// range. Invalid list entries are skipped; an invalid range yields NULL.
fn max_satisfying(list: &str, range: &str) -> Option<String> {
    let comparators = parse_range(range)?;
    let mut best: Option<Version> = None;
    for token in list.split(|c: char| c == ',' || c.is_whitespace()) {
        if token.is_empty() {
            continue;
        }
        if let Some(candidate) = parse_loose(token) {
            if comparators
                .iter()
                .all(|comparator| comparator.matches(&candidate))
                && best
                    .as_ref()
                    .is_none_or(|current| compare(&candidate, current) == Ordering::Greater)
            {
                best = Some(candidate);
            }
        }
    }
    best.map(|version| version.to_string())
}

/// Fixed-width, lexicographically sortable key for a version.
///
/// Core components are zero-padded to 20 digits (the width of `u64::MAX`).
/// Pre-release identifiers follow, each prefixed with `!` (below every allowed
/// identifier character) so that a shorter identifier list sorts first.
/// Numeric identifiers are encoded as `0` + zero-padded length + digits, which
/// reproduces numeric ordering for any length; alphanumeric identifiers as
/// `1` + text, so numeric identifiers sort before alphanumeric ones. A version
/// without a pre-release ends with `~`, which sorts after every pre-release.
fn sort_key(version: &Version) -> String {
    let mut key = format!(
        "{:020}.{:020}.{:020}",
        version.major, version.minor, version.patch
    );
    match &version.pre {
        None => key.push('~'),
        Some(pre) => {
            for id in pre.split('.') {
                key.push('!');
                if is_numeric(id) {
                    key.push('0');
                    key.push_str(&format!("{:020}{}", id.len(), id));
                } else {
                    key.push('1');
                    key.push_str(id);
                }
            }
        }
    }
    key
}

fn invalid_version(raw: &str) -> rusqlite::Error {
    crate::util::err(&format!("invalid semantic version: {raw}"))
}

fn to_i64(value: u64) -> rusqlite::Result<i64> {
    if value > i64::MAX as u64 {
        return Err(crate::util::err(
            "semver component exceeds the SQLite integer range",
        ));
    }
    Ok(value as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn open() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn compare_pair(db: &Connection, a: &str, b: &str) -> rusqlite::Result<i64> {
        db.query_row("select semver_compare(?1, ?2)", [a, b], |row| row.get(0))
    }

    fn satisfies(db: &Connection, version: &str, range: &str) -> rusqlite::Result<i64> {
        db.query_row("select semver_satisfies(?1, ?2)", [version, range], |row| {
            row.get(0)
        })
    }

    #[test]
    fn parses_components() -> rusqlite::Result<()> {
        let db = open()?;
        let (major, minor, patch): (i64, i64, i64) = db.query_row(
            "select semver_major('1.2.3'), semver_minor('1.2.3'), semver_patch('1.2.3')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((major, minor, patch), (1, 2, 3));
        // Pre-release and build metadata are ignored.
        let patch: i64 = db.query_row("select semver_patch('1.2.3-rc.1+build.5')", [], |row| {
            row.get(0)
        })?;
        assert_eq!(patch, 3);
        Ok(())
    }

    #[test]
    fn validates_versions() -> rusqlite::Result<()> {
        let db = open()?;
        let ok: i64 = db.query_row("select semver_valid('1.2.3-alpha.1+build.7')", [], |row| {
            row.get(0)
        })?;
        assert_eq!(ok, 1);
        for bad in [
            "1.2",
            "01.2.3",
            "1.2.3-",
            "1.2.3-01",
            "not-a-version",
            "1.2.3.4",
            "1.2.3-alpha..1",
            "1.2.3-alpha_beta",
            // A `v` prefix is not part of SemVer 2.0.0 itself (ranges accept it).
            "v1.2.3",
        ] {
            let got: i64 = db.query_row("select semver_valid(?1)", [bad], |row| row.get(0))?;
            assert_eq!(got, 0, "expected {bad} to be invalid");
        }
        Ok(())
    }

    #[test]
    fn compares_versions() -> rusqlite::Result<()> {
        let db = open()?;
        let cases = [
            ("1.2.3", "1.2.4", -1),
            ("2.0.0", "1.9.9", 1),
            ("1.0.0", "1.0.0", 0),
            ("1.0.0-alpha", "1.0.0", -1),
            ("1.0.0-alpha.1", "1.0.0-alpha", 1),
            ("1.0.0-alpha.beta", "1.0.0-beta", -1),
        ];
        for (a, b, want) in cases {
            let got: i64 =
                db.query_row("select semver_compare(?1, ?2)", [a, b], |row| row.get(0))?;
            assert_eq!(got, want, "compare({a}, {b})");
        }
        Ok(())
    }

    #[test]
    fn checks_ranges() -> rusqlite::Result<()> {
        let db = open()?;
        let cases = [
            ("1.2.3", ">=1.2.0 <2.0.0", 1),
            ("2.0.0", ">=1.2.0 <2.0.0", 0),
            ("1.3.0", "^1.2.0", 1),
            ("2.0.0", "^1.2.0", 0),
            ("1.2.9", "~1.2.0", 1),
            ("1.3.0", "~1.2.0", 0),
            ("1.2.3", "1.2.3", 1),
            ("1.2.4", "1.2.3", 0),
            ("1.2.3", "not a range", 0),
        ];
        for (version, range, want) in cases {
            assert_eq!(
                satisfies(&db, version, range)?,
                want,
                "satisfies({version}, {range})"
            );
        }
        Ok(())
    }

    #[test]
    fn bumps_versions() -> rusqlite::Result<()> {
        let db = open()?;
        let cases = [
            ("1.2.3", "major", "2.0.0"),
            ("1.2.3", "minor", "1.3.0"),
            ("1.2.3", "patch", "1.2.4"),
            ("1.2.3-rc.1+build", "patch", "1.2.4"),
            // The part name is trimmed and case-insensitive.
            ("1.2.3", "  MAJOR ", "2.0.0"),
        ];
        for (version, part, want) in cases {
            let got: String =
                db.query_row("select semver_bump(?1, ?2)", [version, part], |row| {
                    row.get(0)
                })?;
            assert_eq!(got, want, "bump({version}, {part})");
        }
        Ok(())
    }

    #[test]
    fn prerelease_precedence_follows_spec() -> rusqlite::Result<()> {
        let db = open()?;
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in chain.windows(2) {
            assert_eq!(
                compare_pair(&db, pair[0], pair[1])?,
                -1,
                "{} < {}",
                pair[0],
                pair[1]
            );
            assert_eq!(
                compare_pair(&db, pair[1], pair[0])?,
                1,
                "{} > {}",
                pair[1],
                pair[0]
            );
        }
        Ok(())
    }

    #[test]
    fn build_metadata_is_ignored() -> rusqlite::Result<()> {
        let db = open()?;
        assert_eq!(compare_pair(&db, "1.2.3+build.1", "1.2.3+other")?, 0);
        assert_eq!(compare_pair(&db, "1.2.3-rc.1+build.1", "1.2.3-rc.1")?, 0);
        Ok(())
    }

    #[test]
    fn handles_numeric_limits() -> rusqlite::Result<()> {
        let db = open()?;
        let valid: i64 = db.query_row(
            "select semver_valid('18446744073709551615.0.0')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(valid, 1);
        // One past u64::MAX is rejected instead of wrapping.
        let overflow: i64 = db.query_row(
            "select semver_valid('18446744073709551616.0.0')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(overflow, 0);
        // u64::MAX parses but does not fit a SQLite INTEGER.
        assert!(db
            .query_row(
                "select semver_major('18446744073709551615.0.0')",
                [],
                |row| { row.get::<_, i64>(0) }
            )
            .is_err());
        assert!(db
            .query_row(
                "select semver_bump('18446744073709551615.0.0', 'major')",
                [],
                |row| row.get::<_, String>(0)
            )
            .is_err());
        // Leading zeros: rejected in core and pre-release, allowed in build.
        for (version, want) in [("01.2.3", 0), ("1.2.3-01", 0), ("1.2.3+01", 1)] {
            let got: i64 = db.query_row("select semver_valid(?1)", [version], |row| row.get(0))?;
            assert_eq!(got, want, "valid({version})");
        }
        // Arbitrarily large numeric pre-release identifiers compare numerically.
        let cmp: i64 = db.query_row(
            "select semver_compare('1.0.0-2', '1.0.0-99999999999999999999999999')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(cmp, -1);
        Ok(())
    }

    #[test]
    fn caret_and_tilde_zero_ranges() -> rusqlite::Result<()> {
        let db = open()?;
        let cases = [
            ("0.2.9", "^0.2.3", 1),
            ("0.3.0", "^0.2.3", 0),
            ("0.0.3", "^0.0.3", 1),
            ("0.0.4", "^0.0.3", 0),
            ("0.0.0", "^0.0.0", 1),
            ("0.0.9", "^0.0.0", 0),
            ("1.2.9", "~1.2.3", 1),
            ("1.3.0", "~1.2.3", 0),
            ("0.0.9", "~0.0.3", 1),
            ("0.1.0", "~0.0.3", 0),
        ];
        for (version, range, want) in cases {
            assert_eq!(
                satisfies(&db, version, range)?,
                want,
                "satisfies({version}, {range})"
            );
        }
        Ok(())
    }

    #[test]
    fn partial_versions_v_prefix_and_spacing() -> rusqlite::Result<()> {
        let db = open()?;
        let cases = [
            // `1.2` means 1.2.x and `1` means 1.x.
            ("1.2.5", "1.2", 1),
            ("1.3.0", "1.2", 0),
            ("1.9.9", "1", 1),
            ("2.0.0", "1", 0),
            // `v` prefix and spaces around operators.
            ("1.2.3", "v1.2.3", 1),
            ("1.2.3", "= v1.2.3", 1),
            ("v1.2.3", "^1.0.0", 1),
            ("1.5.0", ">= 1.2.0 < 2.0.0", 1),
            ("2.0.0", ">= 1.2.0 < 2.0.0", 0),
            // Caret/tilde on partial versions.
            ("1.2.5", "^1.2", 1),
            ("2.0.0", "^1.2", 0),
            ("1.2.5", "~1.2", 1),
            ("1.3.0", "~1.2", 0),
            // Partial versions with > / <=.
            ("1.3.0", ">1.2", 1),
            ("1.2.9", ">1.2", 0),
            ("1.2.9", "<=1.2", 1),
            ("1.3.0", "<=1.2", 0),
        ];
        for (version, range, want) in cases {
            assert_eq!(
                satisfies(&db, version, range)?,
                want,
                "satisfies({version}, {range})"
            );
        }
        Ok(())
    }

    #[test]
    fn extension_helpers() -> rusqlite::Result<()> {
        let db = open()?;
        // coerce
        let cases = [
            ("v1.2", Some("1.2.0")),
            ("release-1.2.3.4", Some("1.2.3")),
            ("1.2.3-rc.1+build", Some("1.2.3-rc.1")),
            ("no digits here", None),
        ];
        for (input, want) in cases {
            let got: Option<String> =
                db.query_row("select semver_coerce(?1)", [input], |row| row.get(0))?;
            assert_eq!(got.as_deref(), want, "coerce({input})");
        }
        // diff_type
        let cases = [
            ("1.2.3", "2.0.0", "major"),
            ("1.2.3", "1.3.0", "minor"),
            ("1.2.3", "1.2.4", "patch"),
            ("1.2.3+b1", "1.2.3+b2", "none"),
        ];
        for (a, b, want) in cases {
            let got: String =
                db.query_row("select semver_diff_type(?1, ?2)", [a, b], |row| row.get(0))?;
            assert_eq!(got, want, "diff_type({a}, {b})");
        }
        // range_valid
        assert_eq!(
            db.query_row("select semver_range_valid('>=1.2.0 <2.0.0')", [], |row| {
                row.get::<_, i64>(0)
            })?,
            1
        );
        assert_eq!(
            db.query_row("select semver_range_valid('>= nope')", [], |row| {
                row.get::<_, i64>(0)
            })?,
            0
        );
        assert_eq!(
            db.query_row("select semver_range_valid('')", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        // max_satisfying
        let got: Option<String> = db.query_row(
            "select semver_max_satisfying('1.0.0, 1.2.3, 2.0.0, 1.9.9', '>=1.0.0 <2.0.0')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(got.as_deref(), Some("1.9.9"));
        let none: Option<String> = db.query_row(
            "select semver_max_satisfying('1.0.0', '^2.0.0')",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(none, None);
        // sort_key orders exactly like SemVer precedence.
        let versions = [
            "1.0.0",
            "1.0.0-rc.1",
            "1.0.0-beta.11",
            "1.0.0-beta.2",
            "1.0.0-beta",
            "1.0.0-alpha.beta",
            "1.0.0-alpha.1",
            "1.0.0-alpha",
            "0.9.9",
            "1.0.1",
        ];
        let mut keyed = Vec::new();
        for version in versions {
            let key: String =
                db.query_row("select semver_sort_key(?1)", [version], |row| row.get(0))?;
            keyed.push((key, version));
        }
        keyed.sort();
        let order: Vec<&str> = keyed.iter().map(|(_, version)| *version).collect();
        assert_eq!(
            order,
            vec![
                "0.9.9",
                "1.0.0-alpha",
                "1.0.0-alpha.1",
                "1.0.0-alpha.beta",
                "1.0.0-beta",
                "1.0.0-beta.2",
                "1.0.0-beta.11",
                "1.0.0-rc.1",
                "1.0.0",
                "1.0.1"
            ]
        );
        let bad: Option<String> =
            db.query_row("select semver_sort_key('nope')", [], |row| row.get(0))?;
        assert_eq!(bad, None);
        Ok(())
    }
}
