//! Distribution-shape aggregates: histogram, empirical CDF, Gini
//! coefficient, trimmed and winsorized means, interquartile range, median
//! absolute deviation, and a combined skewness/kurtosis aggregate.
//!
//! Semantics are kept explicit so callers can rely on them:
//!
//! * NULL, NaN and infinite inputs are ignored by every aggregate, so an
//!   empty group yields NULL. Every statistic here describes the shape of a
//!   finite sample, so infinities carry no information. Derived results that
//!   are not finite also come back as NULL instead of NaN/infinity.
//! * `histogram(x, bucket_width)` buckets values into half-open intervals
//!   `[lo, hi)` anchored at the minimum: `lo = min + k * bucket_width`.
//!   `bucket_width` must be positive and finite; the first non-NULL width in
//!   the group wins, and a missing or invalid width yields NULL. Only
//!   non-empty buckets are emitted, ascending, as
//!   `lo-hi:count|lo-hi:count|...`.
//! * `ecdf(x)` emits one `value:cumulative_proportion` pair per distinct
//!   value, ascending, joined with '|'. A proportion is the number of values
//!   up to that point divided by the total, so the final proportion is 1.
//! * `gini(x)` is the Gini coefficient. It is only meaningful for
//!   non-negative data; the result is clamped to 0..=1 and NULL when the mean
//!   is not positive.
//! * `trimmed_mean(x, pct)` drops `floor(n * pct / 100)` values from each end
//!   before averaging, while `winsorized_mean(x, pct)` replaces the same
//!   extremes with their nearest remaining neighbour. `pct` is clamped to
//!   0..=50; a missing `pct` yields NULL, as does a trimmed mean that leaves
//!   no values.
//! * `iqr(x)` is Q3 - Q1 using the same linear-interpolation ("type 7")
//!   quantiles as `percentile`. `mad(x)` is the median absolute deviation
//!   around the median, unscaled (no 1.4826 factor).
//! * `skew_kurt(x)` returns "skew:kurt" with the adjusted Fisher-Pearson
//!   skewness and the adjusted excess kurtosis (the same definitions as the
//!   `skewness` and `kurtosis` aggregates). It needs at least four values and
//!   yields NULL when either statistic is undefined.
//!
//! `finalize` intentionally ignores its context: none of these aggregates
//! needs auxiliary information from SQLite.

use crate::util::flags;
use rusqlite::{
    functions::{Aggregate, Context},
    Connection, Result,
};
use std::cmp::Ordering;
use std::fmt::Write as _;

pub fn register(db: &Connection) -> Result<()> {
    db.create_aggregate_function("histogram", 2, flags(), Histogram)?;
    db.create_aggregate_function("ecdf", 1, flags(), Ecdf)?;
    db.create_aggregate_function("gini", 1, flags(), Gini)?;
    db.create_aggregate_function("trimmed_mean", 2, flags(), TrimmedMean)?;
    db.create_aggregate_function("winsorized_mean", 2, flags(), WinsorizedMean)?;
    db.create_aggregate_function("iqr", 1, flags(), Iqr)?;
    db.create_aggregate_function("mad", 1, flags(), Mad)?;
    db.create_aggregate_function("skew_kurt", 1, flags(), SkewKurt)?;
    Ok(())
}

/// Numeric argument. NULL, NaN and infinities are treated as missing.
fn number(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    Ok(ctx.get::<Option<f64>>(i)?.filter(|x| x.is_finite()))
}

/// Sort in place; total order so even NaN cannot break the ordering.
fn sort_values(values: &mut [f64]) {
    // `total_cmp` is a total order whose equal keys are bit-identical, so an
    // unstable sort produces exactly the same sequence as a stable one -
    // and it is faster, especially when many values are equal.
    values.sort_unstable_by(f64::total_cmp);
}

/// Format a number for a composite TEXT result, normalizing -0 to 0.
fn fmt_num(x: f64) -> String {
    if x == 0.0 {
        "0".to_string()
    } else {
        x.to_string()
    }
}

/// Compensated arithmetic mean. Falls back to a magnitude-scaled sum when the
/// direct sum overflows. NULL for an empty slice or a non-finite result.
fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sum = 0.0f64;
    let mut compensation = 0.0f64;
    for &x in values {
        let y = x - compensation;
        let t = sum + y;
        compensation = (t - sum) - y;
        sum = t;
    }
    let direct = sum / values.len() as f64;
    if direct.is_finite() {
        return Some(direct);
    }
    // Overflow: divide by the largest magnitude first, then rescale.
    let scale = values.iter().fold(0.0f64, |acc, x| acc.max(x.abs()));
    if scale == 0.0 || !scale.is_finite() {
        return None;
    }
    let scaled: f64 = values.iter().map(|&x| x / scale).sum();
    let out = scaled / values.len() as f64 * scale;
    if out.is_finite() {
        Some(out)
    } else {
        None
    }
}

/// Median of an already sorted slice. The two middle values of an even count
/// are averaged as `a/2 + b/2` so huge finite values cannot overflow.
fn median_sorted(sorted: &[f64]) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let m = if n % 2 == 1 {
        sorted.get(n / 2).copied()?
    } else {
        let a = sorted.get(n / 2 - 1).copied()?;
        let b = sorted.get(n / 2).copied()?;
        a / 2.0 + b / 2.0
    };
    if m.is_nan() {
        None
    } else {
        Some(m)
    }
}

/// Linear-interpolation ("type 7") quantile of an already sorted slice.
/// `p` is a percentage and is clamped to 0..=100.
fn quantile_sorted(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() || p.is_nan() {
        return None;
    }
    let last = (sorted.len() - 1) as f64;
    let pos = (p.clamp(0.0, 100.0) / 100.0 * last).clamp(0.0, last);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    let a = sorted.get(lo).copied()?;
    let b = sorted.get(hi).copied()?;
    let out = a * (1.0 - frac) + b * frac;
    if out.is_nan() {
        None
    } else {
        Some(out)
    }
}

struct Histogram;

impl Aggregate<(Vec<f64>, Option<f64>), Option<String>> for Histogram {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<(Vec<f64>, Option<f64>)> {
        Ok((Vec::new(), None))
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut (Vec<f64>, Option<f64>)) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.0.push(x);
        }
        if acc.1.is_none() {
            acc.1 = number(ctx, 1)?;
        }
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<(Vec<f64>, Option<f64>)>,
    ) -> Result<Option<String>> {
        let (mut values, width) = match acc {
            Some(a) => a,
            None => return Ok(None),
        };
        let width = match width {
            Some(w) if w > 0.0 => w,
            _ => return Ok(None),
        };
        if values.is_empty() {
            return Ok(None);
        }
        sort_values(&mut values);
        let min = match values.first() {
            Some(&m) => m,
            None => return Ok(None),
        };
        // Sorted input makes the bucket index non-decreasing, so runs can be
        // counted directly - no map, no per-bucket lookup, ascending order for
        // free. The saturating float-to-int cast keeps the indices bounded by
        // the row count even when the value range is huge.
        let mut out = String::new();
        let mut flush = |idx: i64, count: u64| {
            if !out.is_empty() {
                out.push('|');
            }
            let lo = min + idx as f64 * width;
            let norm = |v: f64| if v == 0.0 { 0.0 } else { v };
            let _ = write!(out, "{}-{}:{}", norm(lo), norm(lo + width), count);
        };
        let mut current: Option<(i64, u64)> = None;
        for x in values {
            let idx = ((x - min) / width).floor() as i64;
            match current {
                Some((i, c)) if i == idx => current = Some((i, c + 1)),
                Some((i, c)) => {
                    flush(i, c);
                    current = Some((idx, 1));
                }
                None => current = Some((idx, 1)),
            }
        }
        if let Some((i, c)) = current {
            flush(i, c);
        }
        Ok(Some(out))
    }
}

struct Ecdf;

impl Aggregate<Vec<f64>, Option<String>> for Ecdf {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<String>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        if values.is_empty() {
            return Ok(None);
        }
        sort_values(&mut values);
        let n = values.len() as f64;
        // One pass over the sorted values, appending runs straight into the
        // result string instead of building and joining per-pair strings.
        let mut out = String::new();
        let mut append = |value: f64, count: usize| {
            if !out.is_empty() {
                out.push('|');
            }
            let norm = if value == 0.0 { 0.0 } else { value };
            let _ = write!(out, "{}:{}", norm, count as f64 / n);
        };
        // Index-based runs: `end` is the number of values <= values[start],
        // i.e. exactly the cumulative count the proportion needs.
        let mut start = 0usize;
        while start < values.len() {
            let value = values[start];
            let mut end = start + 1;
            while end < values.len() && values[end].total_cmp(&value) == Ordering::Equal {
                end += 1;
            }
            append(value, end);
            start = end;
        }
        Ok(Some(out))
    }
}

struct Gini;

impl Aggregate<Vec<f64>, Option<f64>> for Gini {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<f64>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        if values.is_empty() {
            return Ok(None);
        }
        sort_values(&mut values);
        // Scale first: the coefficient is scale-invariant, and this keeps the
        // weighted sum from overflowing. After sorting, the largest magnitude
        // is at one of the two ends, so no extra scan is needed.
        let first = match values.first() {
            Some(&v) => v,
            None => return Ok(None),
        };
        let last = match values.last() {
            Some(&v) => v,
            None => return Ok(None),
        };
        let scale = first.abs().max(last.abs());
        if !scale.is_finite() {
            return Ok(None);
        }
        if scale == 0.0 {
            return Ok(Some(0.0));
        }
        let n = values.len() as f64;
        let mut weighted = 0.0f64;
        let mut total = 0.0f64;
        // The (2i - n - 1) weights turn the pairwise-difference definition
        // into a single pass over the sorted values. The weight is updated
        // incrementally, which is exact for every representable row count.
        let mut weight = 1.0 - n;
        for x in values {
            let xs = x / scale;
            weighted += weight * xs;
            total += xs;
            weight += 2.0;
        }
        if total.is_nan() || total <= 0.0 {
            return Ok(None);
        }
        let g = weighted / (n * total);
        if g.is_finite() {
            Ok(Some(g.clamp(0.0, 1.0)))
        } else {
            Ok(None)
        }
    }
}

/// Aggregate state for the percentage-trimmed statistics: the collected
/// values plus the first non-NULL `pct`.
type PctState = (Vec<f64>, Option<f64>);

fn pct_step(ctx: &mut Context<'_>, acc: &mut PctState) -> Result<()> {
    if let Some(x) = number(ctx, 0)? {
        acc.0.push(x);
    }
    // pct is expected to be constant within the group; the first value wins
    // so the result does not depend on row order.
    if acc.1.is_none() {
        acc.1 = number(ctx, 1)?;
    }
    Ok(())
}

/// Sorted values plus the clamped percentage, or None when the group is
/// empty or `pct` is missing.
fn pct_finalize(acc: Option<PctState>) -> Option<(Vec<f64>, f64)> {
    let (mut values, pct) = acc?;
    let pct = pct?.clamp(0.0, 50.0);
    if values.is_empty() {
        return None;
    }
    sort_values(&mut values);
    Some((values, pct))
}

/// Number of values dropped (or clipped) on each side.
fn trim_count(n: usize, pct: f64) -> usize {
    ((n as f64) * pct / 100.0).floor() as usize
}

struct TrimmedMean;

impl Aggregate<PctState, Option<f64>> for TrimmedMean {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<PctState> {
        Ok((Vec::new(), None))
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut PctState) -> Result<()> {
        pct_step(ctx, acc)
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<PctState>) -> Result<Option<f64>> {
        let (values, pct) = match pct_finalize(acc) {
            Some(v) => v,
            None => return Ok(None),
        };
        let n = values.len();
        let k = trim_count(n, pct);
        // pct <= 50 guarantees k <= n / 2, but get() keeps this panic-free
        // even if that ever changes.
        match values.get(k..n - k) {
            Some(middle) => Ok(mean(middle)),
            None => Ok(None),
        }
    }
}

struct WinsorizedMean;

impl Aggregate<PctState, Option<f64>> for WinsorizedMean {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<PctState> {
        Ok((Vec::new(), None))
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut PctState) -> Result<()> {
        pct_step(ctx, acc)
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<PctState>) -> Result<Option<f64>> {
        let (mut values, pct) = match pct_finalize(acc) {
            Some(v) => v,
            None => return Ok(None),
        };
        let n = values.len();
        let k = trim_count(n, pct);
        let a = match values.get(k) {
            Some(&v) => v,
            None => return Ok(None),
        };
        let upper = match n.checked_sub(1).and_then(|m| m.checked_sub(k)) {
            Some(i) => i,
            None => return Ok(None),
        };
        let b = match values.get(upper) {
            Some(&v) => v,
            None => return Ok(None),
        };
        // Clamp the extremes to the nearest kept value. With pct = 50 the two
        // bounds can cross for an even count; ordering them makes the result
        // the median in that case.
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        // Clamp in place: the sorted buffer is no longer needed afterwards,
        // so no second vector is allocated.
        for x in values.iter_mut() {
            *x = x.max(lo).min(hi);
        }
        Ok(mean(&values))
    }
}

struct Iqr;

impl Aggregate<Vec<f64>, Option<f64>> for Iqr {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<f64>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        sort_values(&mut values);
        let q1 = match quantile_sorted(&values, 25.0) {
            Some(q) => q,
            None => return Ok(None),
        };
        let q3 = match quantile_sorted(&values, 75.0) {
            Some(q) => q,
            None => return Ok(None),
        };
        let out = q3 - q1;
        Ok(if out.is_finite() { Some(out) } else { None })
    }
}

struct Mad;

impl Aggregate<Vec<f64>, Option<f64>> for Mad {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<f64>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        if values.is_empty() {
            return Ok(None);
        }
        sort_values(&mut values);
        let med = match median_sorted(&values) {
            Some(m) => m,
            None => return Ok(None),
        };
        // Reuse the same buffer for the deviations instead of collecting a
        // second vector.
        for x in values.iter_mut() {
            *x = (*x - med).abs();
        }
        // The deviations form a V (falling up to the median, rising after
        // it), which is a worst case for a general sort. Selecting the middle
        // element is linear and yields exactly the same median value.
        let n = values.len();
        let mid = n / 2;
        let (lower, middle, _) = values.select_nth_unstable_by(mid, f64::total_cmp);
        let hi = *middle;
        let m = if n % 2 == 1 {
            hi
        } else {
            let lo = lower.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            lo / 2.0 + hi / 2.0
        };
        Ok(if m.is_finite() { Some(m) } else { None })
    }
}

struct SkewKurt;

impl Aggregate<Vec<f64>, Option<String>> for SkewKurt {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<String>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        let n_usize = values.len();
        // Adjusted skewness needs 3 values, adjusted kurtosis needs 4.
        if n_usize < 4 {
            return Ok(None);
        }
        // Scale to the largest magnitude first: the moment ratios below are
        // scale-invariant, and this avoids overflow.
        let scale = values.iter().fold(0.0f64, |acc, x| acc.max(x.abs()));
        if scale <= 0.0 || !scale.is_finite() {
            return Ok(None);
        }
        // Scale in place; the original values are not needed any more.
        for x in values.iter_mut() {
            *x /= scale;
        }
        let center = match mean(&values) {
            Some(m) => m,
            None => return Ok(None),
        };
        let mut m2 = 0.0f64;
        let mut m3 = 0.0f64;
        let mut m4 = 0.0f64;
        for &x in &values {
            let d = x - center;
            let d2 = d * d;
            m2 += d2;
            m3 += d2 * d;
            m4 += d2 * d2;
        }
        if m2 <= 0.0 || !m2.is_finite() || !m3.is_finite() || !m4.is_finite() {
            return Ok(None);
        }
        let n = n_usize as f64;
        // Adjusted Fisher-Pearson skewness (Excel SKEW).
        let g1 = n.sqrt() * m3 / m2.powf(1.5);
        let skew = g1 * (n * (n - 1.0)).sqrt() / (n - 2.0);
        // Adjusted excess kurtosis (Excel KURT).
        let g2 = n * m4 / (m2 * m2) - 3.0;
        let kurt = (n - 1.0) * ((n + 1.0) * g2 + 6.0) / ((n - 2.0) * (n - 3.0));
        if skew.is_finite() && kurt.is_finite() {
            Ok(Some(format!("{}:{}", fmt_num(skew), fmt_num(kurt))))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn f(db: &Connection, sql: &str) -> Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn t(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn close(got: Option<f64>, want: f64) -> bool {
        match got {
            Some(x) => (x - want).abs() < 1e-9,
            None => false,
        }
    }

    /// Split a "a:b" result into two numbers.
    fn pair(db: &Connection, sql: &str) -> Result<Option<(f64, f64)>> {
        let text = match t(db, sql)? {
            Some(s) => s,
            None => return Ok(None),
        };
        let mut parts = text.split(':');
        let first = match parts.next() {
            Some(p) => p,
            None => return Ok(None),
        };
        let second = match parts.next() {
            Some(p) => p,
            None => return Ok(None),
        };
        match (first.parse::<f64>(), second.parse::<f64>()) {
            (Ok(a), Ok(b)) => Ok(Some((a, b))),
            _ => Ok(None),
        }
    }

    #[test]
    fn histogram_counts_half_open_buckets() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 5) FROM (SELECT 0 x UNION ALL SELECT 1 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 11)"
            )?,
            Some("0-5:3|5-10:1|10-15:1".to_string())
        );
        // Buckets are anchored at the minimum, not at zero.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 2) FROM (SELECT -3 x UNION ALL SELECT 0 UNION ALL SELECT 1)"
            )?,
            Some("-3--1:1|-1-1:1|1-3:1".to_string())
        );
        // A non-positive width is rejected.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 0) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        // NULL values and an empty group.
        assert_eq!(t(&db, "SELECT histogram(x, 1) FROM (SELECT NULL x)")?, None);
        Ok(())
    }

    #[test]
    fn histogram_handles_single_repeated_and_negative_values() -> Result<()> {
        let db = setup()?;
        // A single value forms one bucket.
        assert_eq!(
            t(&db, "SELECT histogram(x, 2) FROM (SELECT 3 x)")?,
            Some("3-5:1".to_string())
        );
        // All values equal collapse into a single bucket.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 1) FROM (SELECT 7 x UNION ALL SELECT 7 UNION ALL SELECT 7)"
            )?,
            Some("7-8:3".to_string())
        );
        // A negative minimum anchors the buckets; empty buckets are skipped.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 10) FROM (SELECT -25 x UNION ALL SELECT -20 UNION ALL SELECT 0)"
            )?,
            Some("-25--15:2|-5-5:1".to_string())
        );
        // The first non-NULL width wins; infinities are ignored values.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, w) FROM (SELECT 1 x, NULL w UNION ALL SELECT 2, 3 UNION ALL SELECT 4, 5)"
            )?,
            Some("1-4:2|4-7:1".to_string())
        );
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 1) FROM (SELECT 1e999 x UNION ALL SELECT 1 UNION ALL SELECT 2)"
            )?,
            Some("1-2:1|2-3:1".to_string())
        );
        // A NULL, negative or infinite width yields NULL.
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, NULL) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, -1) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        assert_eq!(
            t(
                &db,
                "SELECT histogram(x, 1e999) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn ecdf_reports_distinct_values_with_cumulative_share() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            t(
                &db,
                "SELECT ecdf(x) FROM (SELECT 3 x UNION ALL SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 2)"
            )?,
            Some("1:0.5|2:0.75|3:1".to_string())
        );
        assert_eq!(t(&db, "SELECT ecdf(x) FROM (SELECT NULL x)")?, None);
        Ok(())
    }

    #[test]
    fn ecdf_handles_single_and_repeated_values() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            t(&db, "SELECT ecdf(x) FROM (SELECT 5 x)")?,
            Some("5:1".to_string())
        );
        assert_eq!(
            t(
                &db,
                "SELECT ecdf(x) FROM (SELECT 2 x UNION ALL SELECT 2 UNION ALL SELECT 2)"
            )?,
            Some("2:1".to_string())
        );
        assert_eq!(
            t(
                &db,
                "SELECT ecdf(x) FROM (SELECT -1 x UNION ALL SELECT -1 UNION ALL SELECT 3 UNION ALL SELECT 3)"
            )?,
            Some("-1:0.5|3:1".to_string())
        );
        Ok(())
    }

    #[test]
    fn gini_is_zero_for_equal_values_and_grows_with_inequality() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT gini(x) FROM (SELECT 5 x UNION ALL SELECT 5 UNION ALL SELECT 5)"
            )?,
            0.0
        ));
        assert!(close(
            f(
                &db,
                "SELECT gini(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            0.25
        ));
        assert!(close(
            f(
                &db,
                "SELECT gini(x) FROM (SELECT 0 x UNION ALL SELECT 0 UNION ALL SELECT 0 UNION ALL SELECT 0 UNION ALL SELECT 10)"
            )?,
            0.8
        ));
        assert_eq!(f(&db, "SELECT gini(x) FROM (SELECT NULL x)")?, None);
        Ok(())
    }

    #[test]
    fn gini_edge_cases() -> Result<()> {
        let db = setup()?;
        // A single value has no inequality.
        assert!(close(f(&db, "SELECT gini(x) FROM (SELECT 7 x)")?, 0.0));
        // All zeros: the mean is not positive but the coefficient is defined.
        assert!(close(
            f(&db, "SELECT gini(x) FROM (SELECT 0 x UNION ALL SELECT 0)")?,
            0.0
        ));
        // A non-positive total is not meaningful.
        assert_eq!(
            f(&db, "SELECT gini(x) FROM (SELECT -1 x UNION ALL SELECT -2)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn trimmed_mean_drops_extremes() -> Result<()> {
        let db = setup()?;
        let rows = "SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 100 UNION ALL SELECT 101 UNION ALL SELECT 102 UNION ALL SELECT 1000";
        // n = 6, pct = 20 -> one value dropped on each side.
        assert!(close(
            f(&db, &format!("SELECT trimmed_mean(x, 20) FROM ({})", rows))?,
            (2.0 + 100.0 + 101.0 + 102.0) / 4.0
        ));
        // pct = 0 is the plain mean.
        assert!(close(
            f(&db, &format!("SELECT trimmed_mean(x, 0) FROM ({})", rows))?,
            (1.0 + 2.0 + 100.0 + 101.0 + 102.0 + 1000.0) / 6.0
        ));
        // pct = 50 with an even count leaves nothing.
        assert_eq!(
            f(
                &db,
                "SELECT trimmed_mean(x, 50) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            None
        );
        // A missing pct yields NULL.
        assert_eq!(
            f(
                &db,
                "SELECT trimmed_mean(x, NULL) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn trimmed_and_winsorized_clamp_pct() -> Result<()> {
        let db = setup()?;
        // pct > 50 is clamped to 50: the trimmed mean of 4 values is empty.
        assert_eq!(
            f(
                &db,
                "SELECT trimmed_mean(x, 60) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            None
        );
        // ... while the winsorized mean collapses to the median.
        assert!(close(
            f(
                &db,
                "SELECT winsorized_mean(x, 60) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            2.5
        ));
        // A negative pct is clamped to 0, i.e. the plain mean.
        assert!(close(
            f(
                &db,
                "SELECT trimmed_mean(x, -5) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 100)"
            )?,
            103.0 / 3.0
        ));
        // A single value survives any pct.
        assert!(close(
            f(&db, "SELECT trimmed_mean(x, 50) FROM (SELECT 7 x)")?,
            7.0
        ));
        assert!(close(
            f(&db, "SELECT winsorized_mean(x, 50) FROM (SELECT 7 x)")?,
            7.0
        ));
        Ok(())
    }

    #[test]
    fn winsorized_mean_clips_extremes() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT winsorized_mean(x, 20) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 100 UNION ALL SELECT 101 UNION ALL SELECT 102 UNION ALL SELECT 1000)"
            )?,
            (2.0 + 2.0 + 100.0 + 101.0 + 102.0 + 102.0) / 6.0
        ));
        // pct = 0 is the plain mean.
        assert!(close(
            f(
                &db,
                "SELECT winsorized_mean(x, 0) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 100 UNION ALL SELECT 101 UNION ALL SELECT 102 UNION ALL SELECT 1000)"
            )?,
            (1.0 + 2.0 + 100.0 + 101.0 + 102.0 + 1000.0) / 6.0
        ));
        // pct = 50 collapses an even count to the median.
        assert!(close(
            f(
                &db,
                "SELECT winsorized_mean(x, 50) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            2.5
        ));
        Ok(())
    }

    #[test]
    fn iqr_and_mad_measure_spread() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT iqr(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            2.0
        ));
        assert!(close(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            1.0
        ));
        // n = 4: Q1 = 1.75, Q3 = 3.25 -> IQR = 1.5; MAD = 1.
        assert!(close(
            f(
                &db,
                "SELECT iqr(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            1.5
        ));
        assert!(close(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            1.0
        ));
        // A single value has zero spread.
        assert!(close(f(&db, "SELECT iqr(x) FROM (SELECT 7 x)")?, 0.0));
        assert_eq!(f(&db, "SELECT iqr(x) FROM (SELECT NULL x)")?, None);
        assert_eq!(f(&db, "SELECT mad(x) FROM (SELECT NULL x)")?, None);
        Ok(())
    }

    #[test]
    fn skew_kurt_combines_both_moments() -> Result<()> {
        let db = setup()?;
        match pair(
            &db,
            "SELECT skew_kurt(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)",
        )? {
            Some((skew, kurt)) => {
                assert!(skew.abs() < 1e-12);
                // Excel KURT(1,2,3,4,5) = -1.2
                assert!((kurt + 1.2).abs() < 1e-12);
            }
            None => return Err(crate::util::err("expected a skew:kurt pair")),
        }
        // Four symmetric values are the smallest valid input.
        match pair(
            &db,
            "SELECT skew_kurt(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)",
        )? {
            Some((skew, kurt)) => {
                assert!(skew.abs() < 1e-12);
                assert!((kurt + 1.2).abs() < 1e-12);
            }
            None => return Err(crate::util::err("expected a skew:kurt pair")),
        }
        // Fewer than four values, zero spread and an empty group are
        // undefined.
        assert_eq!(
            pair(
                &db,
                "SELECT skew_kurt(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3)"
            )?,
            None
        );
        assert_eq!(
            pair(
                &db,
                "SELECT skew_kurt(x) FROM (SELECT 5 x UNION ALL SELECT 5 UNION ALL SELECT 5 UNION ALL SELECT 5)"
            )?,
            None
        );
        assert_eq!(pair(&db, "SELECT skew_kurt(x) FROM (SELECT NULL x)")?, None);
        Ok(())
    }
}
