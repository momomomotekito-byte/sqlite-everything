//! Scalar list statistics: mean, geometric and harmonic means, root mean
//! square, sum of squares, quantiles, z-scores and min-max normalization,
//! plus median, median absolute deviation, mode, sample variance/stddev and
//! Tukey outliers.
//!
//! Lists are passed as comma-separated strings, e.g. '1,2,3'. Entries that
//! are empty, unparseable or non-finite (NaN/Inf) are skipped. A NULL
//! argument yields NULL, and a list with no usable entry yields NULL.
//!
//! `list_geomean` and `list_harmonic` only consider strictly positive entries
//! (the historical behaviour); they return NULL when no positive entry exists.

use crate::util::{flags, opt_s};
use rusqlite::{functions::Context, Connection, Result};
use std::fmt::Write as _;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("list_mean", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| mean(&v)))
    })?;
    db.create_scalar_function("list_geomean", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| geomean(&v)))
    })?;
    db.create_scalar_function("list_harmonic", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| harmonic(&v)))
    })?;
    db.create_scalar_function("list_rms", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| rms(&v)))
    })?;
    db.create_scalar_function("list_sum_squares", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| sum_squares(&v)))
    })?;
    db.create_scalar_function("list_quantile", 2, flags(), |ctx| {
        let v = match list_arg(ctx, 0)? {
            Some(v) => v,
            None => return Ok(None),
        };
        let p = match num_arg(ctx, 1)? {
            Some(p) => p,
            None => return Ok(None),
        };
        Ok(quantile(v, p))
    })?;
    db.create_scalar_function("zscore", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(x), Some(mean), Some(sd)) => Ok(zscore(x, mean, sd)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("normalize_minmax", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(x), Some(min), Some(max)) => Ok(normalize_minmax(x, min, max)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("list_median", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(median))
    })?;
    db.create_scalar_function("list_mad", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(mad))
    })?;
    db.create_scalar_function("list_mode", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(mode))
    })?;
    db.create_scalar_function("list_variance", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| variance(&v)))
    })?;
    db.create_scalar_function("list_stddev", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(|v| stddev(&v)))
    })?;
    db.create_scalar_function("list_outliers", 1, flags(), |ctx| {
        Ok(list_arg(ctx, 0)?.and_then(outliers))
    })?;
    Ok(())
}

/// TEXT list argument. NULL stays NULL; a non-TEXT value is an error.
fn list_arg(ctx: &Context<'_>, i: usize) -> Result<Option<Vec<f64>>> {
    Ok(opt_s(ctx, i)?.map(|text| parse_list(&text)))
}

/// REAL argument. NULL stays NULL; a non-numeric value is an error.
fn num_arg(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    ctx.get::<Option<f64>>(i)
}

/// Parse a comma-separated list, trimming whitespace and skipping entries
/// that are empty, invalid or non-finite. Callers can therefore assume every
/// returned value is finite.
fn parse_list(text: &str) -> Vec<f64> {
    // Exact capacity from the comma count: a single allocation, no regrowth.
    // (',' is ASCII, so counting bytes equals counting separators.)
    let mut out = Vec::with_capacity(text.bytes().filter(|&b| b == b',').count() + 1);
    for part in text.split(',') {
        if let Ok(x) = part.trim().parse::<f64>() {
            if x.is_finite() {
                out.push(x);
            }
        }
    }
    out
}

/// Arithmetic mean. Uses a compensated sum and falls back to a scaled sum
/// when the values are large enough to overflow.
fn mean(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut sum = 0.0f64;
    let mut compensation = 0.0f64;
    for &x in v {
        let y = x - compensation;
        let t = sum + y;
        compensation = (t - sum) - y;
        sum = t;
    }
    let count = v.len() as f64;
    let result = sum / count;
    if result.is_finite() {
        return Some(result);
    }
    // Overflow: divide by the largest magnitude first, then rescale.
    let scale = v.iter().fold(0.0f64, |acc, x| acc.max(x.abs()));
    if scale == 0.0 || !scale.is_finite() {
        return Some(result);
    }
    let scaled: f64 = v.iter().map(|x| x / scale).sum();
    Some(scaled / count * scale)
}

/// Geometric mean of the strictly positive entries.
fn geomean(v: &[f64]) -> Option<f64> {
    let mut count = 0usize;
    let mut ln_sum = 0.0f64;
    for &x in v {
        if x > 0.0 {
            ln_sum += x.ln();
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    Some((ln_sum / count as f64).exp())
}

/// Harmonic mean of the strictly positive entries.
fn harmonic(v: &[f64]) -> Option<f64> {
    let mut count = 0usize;
    let mut min = f64::INFINITY;
    for &x in v {
        if x > 0.0 {
            count += 1;
            if x < min {
                min = x;
            }
        }
    }
    if count == 0 || !min.is_finite() {
        return None;
    }
    // Scale each reciprocal by 1/min so the sum cannot overflow.
    let mut scaled = 0.0f64;
    for &x in v {
        if x > 0.0 {
            scaled += min / x;
        }
    }
    if scaled == 0.0 {
        return None;
    }
    Some(count as f64 * min / scaled)
}

/// Root mean square, scaled by the largest magnitude to avoid overflow.
fn rms(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let scale = v.iter().fold(0.0f64, |acc, x| acc.max(x.abs()));
    if scale == 0.0 {
        return Some(0.0);
    }
    if !scale.is_finite() {
        return Some(f64::INFINITY);
    }
    let ss: f64 = v
        .iter()
        .map(|x| {
            let t = x / scale;
            t * t
        })
        .sum();
    Some(scale * (ss / v.len() as f64).sqrt())
}

/// Sum of squares, accumulated with compensation.
fn sum_squares(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut sum = 0.0f64;
    let mut compensation = 0.0f64;
    for &x in v {
        let y = x * x - compensation;
        let t = sum + y;
        if t.is_finite() {
            compensation = (t - sum) - y;
            sum = t;
        } else {
            // Overflow: compensation is meaningless once the sum is infinite.
            sum = t;
            compensation = 0.0;
        }
    }
    Some(sum)
}

/// Sort in place; total order so even NaN cannot break the ordering.
/// Unstable sort: no temporary buffer, and equal values are interchangeable.
fn sort_values(v: &mut [f64]) {
    v.sort_unstable_by(f64::total_cmp);
}

/// k-th smallest value (0-based) via quickselect; reorders `v` in O(n).
fn select_value(v: &mut [f64], k: usize) -> f64 {
    let (_, x, _) = v.select_nth_unstable_by(k, f64::total_cmp);
    *x
}

/// Linear-interpolation quantile (`p` in percent), reordering `v`.
/// Only the two order statistics around `pos` are selected, never a full sort.
fn quantile_in_place(v: &mut [f64], p: f64) -> Option<f64> {
    if v.is_empty() || p.is_nan() {
        return None;
    }
    let last = (v.len() - 1) as f64;
    let pos = (p.clamp(0.0, 100.0) / 100.0 * last).clamp(0.0, last);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    // Read the lower order statistic before the next quickselect reorders.
    let x_lo = select_value(v, lo);
    let x_hi = if hi == lo { x_lo } else { select_value(v, hi) };
    let frac = pos - lo as f64;
    Some(x_lo * (1.0 - frac) + x_hi * frac)
}

/// Linear-interpolation quantile, with `p` clamped to 0..100.
fn quantile(mut v: Vec<f64>, p: f64) -> Option<f64> {
    quantile_in_place(&mut v, p)
}

/// Median of a mutable slice, reordering it; for an even count, the mean of
/// the two middle values (each halved so the sum cannot overflow).
fn median_in_place(v: &mut [f64]) -> Option<f64> {
    let n = v.len();
    if n == 0 {
        return None;
    }
    if n % 2 == 1 {
        return Some(select_value(v, n / 2));
    }
    let a = select_value(v, n / 2 - 1);
    let b = select_value(v, n / 2);
    Some(a / 2.0 + b / 2.0)
}

/// Median; for an even count, the mean of the two middle values.
fn median(mut v: Vec<f64>) -> Option<f64> {
    median_in_place(&mut v)
}

/// Median absolute deviation: the median distance from the median. A robust
/// spread measure that does not blow up on a few extreme outliers.
fn mad(mut v: Vec<f64>) -> Option<f64> {
    let center = median_in_place(&mut v)?;
    for x in &mut v {
        *x = (*x - center).abs();
    }
    median_in_place(&mut v)
}

/// Most frequent value; ties go to the smallest value.
fn mode(mut v: Vec<f64>) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    sort_values(&mut v);
    let mut best = v[0];
    let mut best_count = 0usize;
    let mut run = v[0];
    let mut run_count = 0usize;
    for x in v {
        if x == run {
            run_count += 1;
        } else {
            if run_count > best_count {
                best = run;
                best_count = run_count;
            }
            run = x;
            run_count = 1;
        }
    }
    if run_count > best_count {
        best = run;
    }
    Some(best)
}

/// Sample standard deviation (n-1 denominator). NULL for fewer than two
/// values. Welford's algorithm on magnitude-scaled values keeps huge inputs
/// from overflowing into NaN.
fn stddev(v: &[f64]) -> Option<f64> {
    if v.len() < 2 {
        return None;
    }
    // One pass for the finiteness guard and the magnitude scale.
    let mut scale = 0.0f64;
    for &x in v {
        if !x.is_finite() {
            return None;
        }
        let a = x.abs();
        if a > scale {
            scale = a;
        }
    }
    if scale == 0.0 {
        return Some(0.0);
    }
    let mut mean = 0.0f64;
    let mut m2 = 0.0f64;
    for (i, &x) in v.iter().enumerate() {
        let x = x / scale;
        let n = (i + 1) as f64;
        let delta = x - mean;
        mean += delta / n;
        m2 += delta * (x - mean);
    }
    Some((m2 / (v.len() - 1) as f64).max(0.0).sqrt() * scale)
}

/// Sample variance (n-1 denominator), i.e. `stddev^2`.
fn variance(v: &[f64]) -> Option<f64> {
    stddev(v).map(|sd| sd * sd)
}

/// Values outside the Tukey fences (Q1 - 1.5*IQR, Q3 + 1.5*IQR), joined with
/// '|' in their original order. Needs at least four values; an empty string
/// means there are no outliers.
fn outliers(v: Vec<f64>) -> Option<String> {
    if v.len() < 4 {
        return None;
    }
    // Fences need only the two quartiles, so select them instead of sorting.
    let mut work = v.clone();
    let q1 = quantile_in_place(&mut work, 25.0)?;
    let q3 = quantile_in_place(&mut work, 75.0)?;
    let iqr = q3 - q1;
    let low = q1 - 1.5 * iqr;
    let high = q3 + 1.5 * iqr;
    // Write straight into one String: no Vec<String> or per-entry allocation.
    let mut out = String::new();
    let mut first = true;
    for x in v {
        if x < low || x > high {
            if !first {
                out.push('|');
            }
            first = false;
            let _ = write!(out, "{x}");
        }
    }
    Some(out)
}

/// Standard score. A zero spread yields 0 instead of dividing by zero.
fn zscore(x: f64, mean: f64, sd: f64) -> Option<f64> {
    if !x.is_finite() || !mean.is_finite() || !sd.is_finite() {
        return None;
    }
    if sd == 0.0 {
        return Some(0.0);
    }
    Some((x - mean) / sd)
}

/// Min-max normalization; a zero range yields 0 instead of dividing by zero.
fn normalize_minmax(x: f64, min: f64, max: f64) -> Option<f64> {
    if !x.is_finite() || !min.is_finite() || !max.is_finite() {
        return None;
    }
    if max == min {
        return Some(0.0);
    }
    Some((x - min) / (max - min))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn scalar(db: &Connection, sql: &str) -> Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn text(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn close(got: Option<f64>, want: f64) -> bool {
        match got {
            Some(v) => (v - want).abs() < 1e-9,
            None => false,
        }
    }

    #[test]
    fn list_mean_handles_empty_and_whitespace() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_mean('1,2,3,4')")?, Some(2.5));
        assert_eq!(scalar(&db, "SELECT list_mean(' 2 , 4 ')")?, Some(3.0));
        assert_eq!(scalar(&db, "SELECT list_mean('')")?, None);
        assert_eq!(scalar(&db, "SELECT list_mean('abc')")?, None);
        Ok(())
    }

    #[test]
    fn positive_only_means_ignore_non_positive() -> Result<()> {
        let db = setup()?;
        assert!(close(scalar(&db, "SELECT list_geomean('4,9,-1,0')")?, 6.0));
        assert!(close(
            scalar(&db, "SELECT list_harmonic('2,4')")?,
            8.0 / 3.0
        ));
        assert_eq!(scalar(&db, "SELECT list_geomean('-1,0')")?, None);
        assert_eq!(scalar(&db, "SELECT list_harmonic('-2')")?, None);
        Ok(())
    }

    #[test]
    fn rms_and_sum_of_squares() -> Result<()> {
        let db = setup()?;
        assert!(close(
            scalar(&db, "SELECT list_rms('3,4')")?,
            (12.5f64).sqrt()
        ));
        assert_eq!(scalar(&db, "SELECT list_sum_squares('1,2,3')")?, Some(14.0));
        assert_eq!(scalar(&db, "SELECT list_rms('')")?, None);
        assert_eq!(scalar(&db, "SELECT list_sum_squares('')")?, None);
        Ok(())
    }

    #[test]
    fn quantile_interpolates_and_clamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            scalar(&db, "SELECT list_quantile('0,10,20,30', 50)")?,
            Some(15.0)
        );
        assert_eq!(
            scalar(&db, "SELECT list_quantile('0,10,20,30', 0)")?,
            Some(0.0)
        );
        assert_eq!(
            scalar(&db, "SELECT list_quantile('0,10,20,30', 100)")?,
            Some(30.0)
        );
        assert_eq!(
            scalar(&db, "SELECT list_quantile('0,10,20,30', 150)")?,
            Some(30.0)
        );
        assert_eq!(
            scalar(&db, "SELECT list_quantile('0,10,20,30', -50)")?,
            Some(0.0)
        );
        assert_eq!(scalar(&db, "SELECT list_quantile('', 50)")?, None);
        Ok(())
    }

    #[test]
    fn zscore_and_minmax_guard_zero_spread() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT zscore(12, 10, 2)")?, Some(1.0));
        assert_eq!(scalar(&db, "SELECT zscore(5, 10, 0)")?, Some(0.0));
        assert_eq!(scalar(&db, "SELECT normalize_minmax(5, 0, 10)")?, Some(0.5));
        assert_eq!(scalar(&db, "SELECT normalize_minmax(5, 3, 3)")?, Some(0.0));
        Ok(())
    }

    #[test]
    fn invalid_and_non_finite_entries_are_skipped() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_mean('1, 2, x, 3')")?, Some(2.0));
        assert_eq!(
            scalar(&db, "SELECT list_mean('1, nan, inf, -inf, 3')")?,
            Some(2.0)
        );
        assert_eq!(scalar(&db, "SELECT list_mean(' , , ')")?, None);
        Ok(())
    }

    #[test]
    fn null_arguments_yield_null() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_mean(NULL)")?, None);
        assert_eq!(scalar(&db, "SELECT list_quantile('1,2,3', NULL)")?, None);
        assert_eq!(scalar(&db, "SELECT zscore(NULL, 0, 1)")?, None);
        assert_eq!(scalar(&db, "SELECT normalize_minmax(1, NULL, 2)")?, None);
        assert_eq!(text(&db, "SELECT list_outliers(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn single_element_lists() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_mean('-5')")?, Some(-5.0));
        assert_eq!(scalar(&db, "SELECT list_rms('-3')")?, Some(3.0));
        assert_eq!(scalar(&db, "SELECT list_sum_squares('-2')")?, Some(4.0));
        assert_eq!(scalar(&db, "SELECT list_quantile('7', 50)")?, Some(7.0));
        assert_eq!(scalar(&db, "SELECT list_harmonic('3')")?, Some(3.0));
        Ok(())
    }

    #[test]
    fn median_mode_and_dispersion() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_median('1,2,3,4')")?, Some(2.5));
        assert_eq!(scalar(&db, "SELECT list_median('3,1,2')")?, Some(2.0));
        assert_eq!(scalar(&db, "SELECT list_median('')")?, None);
        assert_eq!(scalar(&db, "SELECT list_mode('1,2,2,3')")?, Some(2.0));
        assert_eq!(scalar(&db, "SELECT list_mode('1,1,2,2')")?, Some(1.0));
        assert_eq!(scalar(&db, "SELECT list_mode('')")?, None);
        assert!(close(
            scalar(&db, "SELECT list_variance('1,2,3,4')")?,
            5.0 / 3.0
        ));
        assert!(close(
            scalar(&db, "SELECT list_stddev('1,2,3,4')")?,
            (5.0f64 / 3.0).sqrt()
        ));
        assert_eq!(scalar(&db, "SELECT list_variance('1')")?, None);
        assert_eq!(scalar(&db, "SELECT list_stddev('2,2,2')")?, Some(0.0));
        Ok(())
    }

    #[test]
    fn mad_is_median_distance_from_median() -> Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT list_mad('1,2,3,4,100')")?, Some(1.0));
        assert_eq!(scalar(&db, "SELECT list_mad('1,1,1,1')")?, Some(0.0));
        assert_eq!(scalar(&db, "SELECT list_mad('7')")?, Some(0.0));
        assert_eq!(scalar(&db, "SELECT list_mad('')")?, None);
        assert_eq!(scalar(&db, "SELECT list_mad(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn outliers_use_tukey_fences() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT list_outliers('1,2,3,4,100')")?,
            Some("100".to_string())
        );
        assert_eq!(
            text(&db, "SELECT list_outliers('1,2,3,4')")?,
            Some(String::new())
        );
        assert_eq!(
            text(&db, "SELECT list_outliers('100,1,2,3,4')")?,
            Some("100".to_string())
        );
        assert_eq!(text(&db, "SELECT list_outliers('1,2')")?, None);
        Ok(())
    }

    #[test]
    fn extreme_magnitudes_do_not_become_nan() -> Result<()> {
        let db = setup()?;
        assert!(close(
            scalar(&db, "SELECT list_mean('1e308,1e308')")?,
            1e308
        ));
        assert_eq!(scalar(&db, "SELECT list_mean('1e308,-1e308')")?, Some(0.0));
        assert!(close(scalar(&db, "SELECT list_rms('1e308,1e308')")?, 1e308));
        assert_eq!(
            scalar(&db, "SELECT list_sum_squares('1e200,1e200')")?,
            Some(f64::INFINITY)
        );
        assert!(close(
            scalar(&db, "SELECT list_stddev('1e308,-1e308')")?,
            2.0f64.sqrt() * 1e308
        ));
        Ok(())
    }

    #[test]
    fn quantile_rejects_nan_probability() {
        assert_eq!(quantile(vec![1.0, 2.0], f64::NAN), None);
    }
}
