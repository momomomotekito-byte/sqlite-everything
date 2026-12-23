//! sqlean-compatible statistical aggregates (`sqlean_stats`).
//!
//! Reimplements, bit-for-bit, the aggregates of sqlean's `stats` extension
//! (0.30.0): `percentile_25/75/90/95/99`, `stddev_pop`, `stddev_samp`,
//! `var_pop` and `var_samp`.
//!
//! Semantics follow sqlean exactly:
//!
//! * Arguments are decoded like `arg_real`: only INTEGER, REAL and numeric
//!   TEXT are accepted; NULL, BLOB and non-numeric TEXT are skipped.
//! * Percentiles keep every accepted value, sort them, and interpolate with
//!   the "type 7" definition (Excel PERCENTILE.INC / NumPy default):
//!   `idx = p * (n - 1) / 100`, linear between the neighbouring ranks.
//! * Variance uses Welford's algorithm with sqlean's overflow-safe mean
//!   update. Infinite (or NaN) inputs are counted but kept out of the
//!   moments, which makes the result NULL. The population/sample variants
//!   divide `m2` by `n` / `n - 1`; the standard deviations take the square
//!   root. A non-finite result is returned as-is (SQLite turns NaN into NULL).

use crate::util::flags;
use rusqlite::{
    functions::{Aggregate, Context},
    types::ValueRef,
    Connection, Result,
};

pub fn register(db: &Connection) -> Result<()> {
    db.create_aggregate_function("percentile_25", 1, flags(), PercentileP::<25>)?;
    db.create_aggregate_function("percentile_75", 1, flags(), PercentileP::<75>)?;
    db.create_aggregate_function("percentile_90", 1, flags(), PercentileP::<90>)?;
    db.create_aggregate_function("percentile_95", 1, flags(), PercentileP::<95>)?;
    db.create_aggregate_function("percentile_99", 1, flags(), PercentileP::<99>)?;
    db.create_aggregate_function(
        "stddev_pop",
        1,
        flags(),
        VarAgg::<{ VarKind::StdDevPop as u8 }>,
    )?;
    db.create_aggregate_function(
        "stddev_samp",
        1,
        flags(),
        VarAgg::<{ VarKind::StdDevSamp as u8 }>,
    )?;
    db.create_aggregate_function("var_pop", 1, flags(), VarAgg::<{ VarKind::VarPop as u8 }>)?;
    db.create_aggregate_function("var_samp", 1, flags(), VarAgg::<{ VarKind::VarSamp as u8 }>)?;
    Ok(())
}

/// sqlean's `arg_real`: decode a numeric argument, or None for anything that
/// `sqlite3_value_numeric_type` would not turn into INTEGER/REAL.
fn arg_real(ctx: &Context<'_>, i: usize) -> Option<f64> {
    match ctx.get_raw(i) {
        ValueRef::Integer(v) => Some(v as f64),
        ValueRef::Real(v) => Some(v),
        ValueRef::Text(bytes) => {
            let text = std::str::from_utf8(bytes).ok()?;
            numeric_text(text)
        }
        // NULL and BLOB are skipped, as in sqlean.
        _ => None,
    }
}

/// Mirrors SQLite's numeric affinity for TEXT: leading/trailing whitespace is
/// allowed, the rest must be a complete decimal number. Non-numeric text stays
/// TEXT in SQLite and is therefore rejected here.
fn numeric_text(text: &str) -> Option<f64> {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() || !looks_numeric(trimmed) {
        return None;
    }
    trimmed.parse::<f64>().ok()
}

/// Validates SQLite's accepted decimal syntax (sign, digits, fraction, exponent).
fn looks_numeric(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let mut digits = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        digits += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let mut exp_digits = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            exp_digits += 1;
        }
        if exp_digits == 0 {
            return false;
        }
    }
    i == bytes.len()
}

// ---------------------------------------------------------------------------
// Percentiles
// ---------------------------------------------------------------------------

/// One percentile aggregate with a fixed percentage `P` (0..=100).
struct PercentileP<const P: i32>;

impl<const P: i32> Aggregate<Vec<f64>, Option<f64>> for PercentileP<P> {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Vec<f64>> {
        Ok(Vec::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Vec<f64>) -> Result<()> {
        if let Some(x) = arg_real(ctx, 0) {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Vec<f64>>) -> Result<Option<f64>> {
        let mut values = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        Ok(sample_percentile(&mut values, P as f64))
    }
}

/// sqlean's `sample_perc`: the p-th percentile with linear interpolation.
fn sample_percentile(values: &mut [f64], p: f64) -> Option<f64> {
    let n = values.len();
    if n == 0 {
        return None;
    }
    // compare_doubles from sqlean: no NaNs reach the sample.
    values.sort_by(|a, b| {
        if a > b {
            std::cmp::Ordering::Greater
        } else if a < b {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Equal
        }
    });
    // p is clamped to 0..=100 (it is a fixed constant here, always valid).
    let p = if p.is_nan() || p < 0.0 {
        0.0
    } else if p > 100.0 {
        100.0
    } else {
        p
    };
    // Multiply before dividing so whole ranks stay exact, as in sqlean.
    let idx = p * (n - 1) as f64 / 100.0;
    let lo = idx as usize;
    if lo >= n - 1 {
        return Some(values[n - 1]);
    }
    let frac = idx - lo as f64;
    let v1 = values[lo];
    let v2 = values[lo + 1];
    if frac == 0.0 {
        return Some(v1);
    }
    let diff = v2 - v1;
    let out = if diff.is_finite() {
        v1 + diff * frac
    } else {
        // The difference overflowed (or involves an infinity); weighting the
        // values separately does not.
        v1 * (1.0 - frac) + v2 * frac
    };
    // SQLite stores a NaN result as NULL.
    if out.is_nan() {
        None
    } else {
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// Variance / standard deviation
// ---------------------------------------------------------------------------

/// Variant of the variance aggregate.
#[derive(Clone, Copy)]
enum VarKind {
    VarPop = 0,
    VarSamp = 1,
    StdDevPop = 2,
    StdDevSamp = 3,
}

/// sqlean's `Variance`: moments of the finite values, plus a count of the
/// non-finite ones so they can invalidate the result without poisoning `m2`.
#[derive(Clone, Copy)]
struct VarianceState {
    n: i64,
    nonfinite: i64,
    mean: f64,
    m2: f64,
}

impl VarianceState {
    const fn new() -> Self {
        Self {
            n: 0,
            nonfinite: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }

    /// sqlean's `var_add`, including the overflow-safe mean update.
    fn add(&mut self, x: f64) {
        if !x.is_finite() {
            self.nonfinite += 1;
            return;
        }
        self.n += 1;
        let n = self.n as f64;
        let delta = x - self.mean;
        if delta.is_finite() {
            self.mean += delta / n;
        } else {
            // x - mean overflowed, but the mean itself does not.
            self.mean += x / n - self.mean / n;
        }
        // If delta overflowed, so does the true m2, and this gives +Inf.
        self.m2 += delta * (x - self.mean);
    }

    fn var_pop(&self) -> Option<f64> {
        if self.n < 1 || self.nonfinite > 0 {
            return None;
        }
        Some(self.m2 / self.n as f64)
    }

    fn var_samp(&self) -> Option<f64> {
        if self.n < 2 || self.nonfinite > 0 {
            return None;
        }
        Some(self.m2 / (self.n - 1) as f64)
    }
}

struct VarAgg<const KIND: u8>;

impl<const KIND: u8> Aggregate<VarianceState, Option<f64>> for VarAgg<KIND> {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<VarianceState> {
        Ok(VarianceState::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut VarianceState) -> Result<()> {
        if let Some(x) = arg_real(ctx, 0) {
            acc.add(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<VarianceState>) -> Result<Option<f64>> {
        let v = match acc {
            Some(v) => v,
            None => return Ok(None),
        };
        let out = match KIND {
            k if k == VarKind::VarPop as u8 => v.var_pop(),
            k if k == VarKind::VarSamp as u8 => v.var_samp(),
            k if k == VarKind::StdDevPop as u8 => v.var_pop().map(f64::sqrt),
            _ => v.var_samp().map(f64::sqrt),
        };
        // SQLite turns a NaN result into NULL; keep that explicit.
        Ok(out.filter(|x| !x.is_nan()))
    }
}
