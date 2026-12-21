//! Custom collations: natural sort, Unicode case-insensitive and numeric.
//!
//! Use them with `COLLATE`:
//!
//! ```sql
//! select name from t order by name collate NATURAL;
//! select * from t where a = b collate UNICODE_NOCASE;
//! ```

use rusqlite::{Connection, Result};
use std::cmp::Ordering;

pub fn register(db: &Connection) -> Result<()> {
    db.create_collation("NATURAL", natural_cmp)?;
    db.create_collation("UNICODE_NOCASE", |a: &str, b: &str| {
        a.to_lowercase().cmp(&b.to_lowercase())
    })?;
    db.create_collation("NUMERIC", numeric_cmp)?;
    Ok(())
}

/// Compare strings treating runs of ASCII digits as numbers:
/// `file2` < `file10`, `a1b` < `a2a`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na: String = a[si..i].iter().collect();
            let nb: String = b[sj..j].iter().collect();
            let ta = na.trim_start_matches('0');
            let tb = nb.trim_start_matches('0');
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
            // Equal numeric value: keep the original run order stable.
            let ord2 = na.len().cmp(&nb.len());
            if ord2 != Ordering::Equal {
                return ord2;
            }
        } else {
            let ord = a[i].cmp(&b[j]);
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        }
    }
    a.len().cmp(&b.len())
}

/// Numeric comparison when both sides parse as numbers, otherwise text.
fn numeric_cmp(a: &str, b: &str) -> Ordering {
    match (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
        (Ok(x), Ok(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => a.cmp(b),
    }
}
