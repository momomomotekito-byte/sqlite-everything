//! Window aggregate functions.
//!
//! Each function is registered with `sqlite3_create_window_function`
//! (through rusqlite), so it works both as a plain aggregate
//! (`SELECT fn(x) FROM t`) and as a window function
//! (`SELECT fn(x) OVER (...)`).
//!
//! Implementing `xInverse` is what lets SQLite keep a sliding window instead
//! of replaying every row: when the frame start moves forward, SQLite calls
//! `xInverse` for the rows that leave, oldest first (it advances the `start`
//! cursor). The one exception is a frame with an `EXCLUDE` clause: SQLite
//! then replays `xStep` for every row of the frame and calls `xFinal` for
//! each output row, so `xInverse` is never invoked and the accumulator is
//! rebuilt from scratch.
//!
//! Shared semantics:
//!
//! * NULL and NaN arguments are ignored, so an empty window yields NULL.
//! * Numeric arguments are read as f64, like `sum()` / `avg()`.
//! * NaN results (for example `+inf` and `-inf` meeting in a sum) are
//!   reported as NULL instead of leaking NaN into the result.

use crate::util::flags;
use rusqlite::{
    functions::{Aggregate, Context, WindowAggregate},
    Connection, Result,
};
use std::collections::BTreeMap;

pub fn register(db: &Connection) -> Result<()> {
    db.create_window_function("running_sum", 1, flags(), RunningSum)?;
    db.create_window_function("running_avg", 1, flags(), RunningAvg)?;
    db.create_window_function("running_min", 1, flags(), RunningMin)?;
    db.create_window_function("running_max", 1, flags(), RunningMax)?;
    db.create_window_function("ewma", 2, flags(), Ewma)?;
    Ok(())
}

/// Numeric argument. NULL and NaN are treated as missing.
fn number(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    Ok(ctx.get::<Option<f64>>(i)?.filter(|x| !x.is_nan()))
}

/// Sum and count of the numeric values currently in the window.
///
/// `xInverse` subtracts the leaving value, so a sliding window costs O(1)
/// per row. Subtraction can lose precision through cancellation (and an
/// infinity of the opposite sign poisons the sum); that is inherent to an
/// exact-inverse f64 accumulator and is why non-finite garbage is reported
/// as NULL rather than NaN.
#[derive(Clone, Copy, Default)]
struct SumCount {
    sum: f64,
    n: u64,
}

impl SumCount {
    fn push(&mut self, x: f64) {
        self.sum += x;
        self.n += 1;
    }

    fn remove(&mut self, x: f64) {
        if self.n == 0 {
            // Defensive: SQLite never removes a row that was not stepped,
            // but a stray inverse must not corrupt the sum.
            return;
        }
        self.sum -= x;
        self.n -= 1;
    }

    fn sum(&self) -> Option<f64> {
        if self.n == 0 || self.sum.is_nan() {
            None
        } else {
            Some(self.sum)
        }
    }

    fn avg(&self) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        let avg = self.sum / self.n as f64;
        if avg.is_nan() {
            None
        } else {
            Some(avg)
        }
    }
}

struct RunningSum;

impl Aggregate<SumCount, Option<f64>> for RunningSum {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<SumCount> {
        Ok(SumCount::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut SumCount) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<SumCount>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sum()))
    }
}

impl WindowAggregate<SumCount, Option<f64>> for RunningSum {
    fn value(&self, acc: Option<&mut SumCount>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sum()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut SumCount) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

struct RunningAvg;

impl Aggregate<SumCount, Option<f64>> for RunningAvg {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<SumCount> {
        Ok(SumCount::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut SumCount) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<SumCount>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.avg()))
    }
}

impl WindowAggregate<SumCount, Option<f64>> for RunningAvg {
    fn value(&self, acc: Option<&mut SumCount>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.avg()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut SumCount) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

/// Multiset of the numeric values currently in the window.
///
/// f64 has no total `Ord` usable as a map key (`total_cmp` is a method), so
/// values are stored under a `u64` whose integer order matches the numeric
/// order: negative values get every bit flipped, everything else only gets
/// the sign bit set (the standard IEEE-754 total-order transform). A plain
/// `BTreeMap` then has the window minimum as its first entry and the maximum
/// as its last. NaN never enters the map.
///
/// Counts, not a single extreme, are stored so that `xInverse` can drop one
/// copy of a duplicated value without losing the extreme: removing the last
/// copy is what finally removes the key.
#[derive(Default)]
struct RunningExtreme {
    counts: BTreeMap<u64, u64>,
}

const SIGN: u64 = 1 << 63;

fn order_key(x: f64) -> u64 {
    // Normalize -0.0 to +0.0 so that numerically equal values share a key.
    let x = if x == 0.0 { 0.0 } else { x };
    let bits = x.to_bits();
    if bits & SIGN != 0 {
        !bits
    } else {
        bits | SIGN
    }
}

fn from_order_key(k: u64) -> f64 {
    if k & SIGN != 0 {
        f64::from_bits(k & !SIGN)
    } else {
        f64::from_bits(!k)
    }
}

impl RunningExtreme {
    fn push(&mut self, x: f64) {
        *self.counts.entry(order_key(x)).or_insert(0) += 1;
    }

    fn remove(&mut self, x: f64) {
        let k = order_key(x);
        let last = match self.counts.get_mut(&k) {
            Some(c) => {
                *c -= 1;
                *c == 0
            }
            None => false,
        };
        if last {
            self.counts.remove(&k);
        }
    }

    fn min(&self) -> Option<f64> {
        self.counts.keys().next().map(|&k| from_order_key(k))
    }

    fn max(&self) -> Option<f64> {
        self.counts.keys().next_back().map(|&k| from_order_key(k))
    }
}

struct RunningMin;

impl Aggregate<RunningExtreme, Option<f64>> for RunningMin {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RunningExtreme> {
        Ok(RunningExtreme::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RunningExtreme) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RunningExtreme>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.min()))
    }
}

impl WindowAggregate<RunningExtreme, Option<f64>> for RunningMin {
    fn value(&self, acc: Option<&mut RunningExtreme>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.min()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RunningExtreme) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

struct RunningMax;

impl Aggregate<RunningExtreme, Option<f64>> for RunningMax {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RunningExtreme> {
        Ok(RunningExtreme::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RunningExtreme) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RunningExtreme>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.max()))
    }
}

impl WindowAggregate<RunningExtreme, Option<f64>> for RunningMax {
    fn value(&self, acc: Option<&mut RunningExtreme>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.max()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RunningExtreme) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

/// State of the exponentially weighted moving average.
///
/// With `s_0 = 0` and `s_i = a*x_i + (1-a)*s_{i-1}`, the value after n values
/// is `s_n = a * sum_j (1-a)^(n-j) * x_j`. The oldest value therefore has
/// weight `a * (1-a)^(n-1)`, so removing it is exact:
///
/// ```text
/// s -= a * (1-a)^(n-1) * x_oldest;  n -= 1
/// ```
///
/// That needs the oldest value to leave first, which is exactly what
/// SQLite's `xInverse` does (the start cursor moves forward), so no
/// recomputation is needed. EXCLUDE frames never call `xInverse`; SQLite
/// replays the steps instead. Repeated add/remove still accumulates rounding
/// error, which is inherent to subtracting the weight back out.
///
/// `alpha` is latched from the first row that supplies a non-NULL, non-NaN
/// value, clamped to 0..=1, and never changes afterwards, even when that row
/// leaves the window. Rows seen before alpha is known contribute nothing;
/// `pending` counts the leading rows still in the window that were skipped,
/// so `xInverse` can pop them without guessing which ones they were.
///
/// The accumulator starts at `0`, i.e. this is a zero-initialized EWMA: early
/// rows are damped toward zero. That convention is deliberate -- it is the only
/// one whose O(1) `xInverse` stays exact. Seeding with the first value would
/// make the result depend on the window's history, so a sliding frame and a
/// fresh frame over the same rows would disagree.
#[derive(Default)]
struct EwmaState {
    alpha: Option<f64>,
    s: f64,
    n: u64,
    pending: u64,
}

impl EwmaState {
    /// Latch alpha from the current row if it is not known yet.
    fn latch(&mut self, ctx: &Context<'_>) -> Result<()> {
        if self.alpha.is_none() {
            if let Some(a) = ctx.get::<Option<f64>>(1)? {
                if !a.is_nan() {
                    self.alpha = Some(a.clamp(0.0, 1.0));
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, x: f64) {
        let a = match self.alpha {
            Some(a) => a,
            None => return,
        };
        if a <= 0.0 {
            // The recurrence is a no-op; skip the arithmetic so that
            // 0 * inf cannot produce NaN.
        } else if a >= 1.0 {
            self.s = x;
        } else {
            self.s = a * x + (1.0 - a) * self.s;
        }
        self.n += 1;
    }

    fn remove(&mut self, x: f64) {
        let a = match self.alpha {
            Some(a) => a,
            None => return,
        };
        if self.n == 0 {
            return;
        }
        if a <= 0.0 {
            // Weight 0: nothing to subtract.
        } else if a >= 1.0 {
            // s is the newest value; removing the oldest only matters when
            // it is the only value left.
            if self.n == 1 {
                self.s = 0.0;
            }
        } else {
            let w = a * (1.0 - a).powf((self.n - 1) as f64);
            if w > 0.0 {
                self.s -= w * x;
            }
        }
        self.n -= 1;
    }

    fn value(&self) -> Option<f64> {
        if self.n == 0 || self.s.is_nan() {
            None
        } else {
            Some(self.s)
        }
    }
}

struct Ewma;

impl Aggregate<EwmaState, Option<f64>> for Ewma {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<EwmaState> {
        Ok(EwmaState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut EwmaState) -> Result<()> {
        acc.latch(ctx)?;
        if acc.alpha.is_none() {
            // No alpha yet: the row contributes nothing and is remembered
            // as pending so that inverse can drop it later.
            acc.pending += 1;
            return Ok(());
        }
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<EwmaState>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.value()))
    }
}

impl WindowAggregate<EwmaState, Option<f64>> for Ewma {
    fn value(&self, acc: Option<&mut EwmaState>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.value()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut EwmaState) -> Result<()> {
        if acc.pending > 0 {
            // This row was skipped because alpha was unknown; it is one of
            // the leading rows, so no value has to be removed.
            acc.pending -= 1;
            return Ok(());
        }
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5);",
        )?;
        Ok(db)
    }

    fn column(db: &Connection, sql: &str) -> Result<Vec<Option<f64>>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    fn pairs(db: &Connection, sql: &str) -> Result<Vec<(Option<f64>, Option<f64>)>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    fn close(got: Option<f64>, want: f64) -> bool {
        got.map_or(false, |x| (x - want).abs() < 1e-9)
    }

    #[test]
    fn running_sum_and_avg_follow_the_frame() -> Result<()> {
        let db = setup()?;
        let sum = column(
            &db,
            "SELECT running_sum(x) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        assert_eq!(
            sum,
            vec![Some(1.0), Some(3.0), Some(5.0), Some(7.0), Some(9.0)]
        );
        // A frame with both boundaries moving: step happens before inverse.
        let centered = column(
            &db,
            "SELECT running_sum(x) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY id",
        )?;
        assert_eq!(
            centered,
            vec![Some(3.0), Some(6.0), Some(9.0), Some(12.0), Some(9.0)]
        );
        let avg = column(
            &db,
            "SELECT running_avg(x) OVER (ORDER BY id
                 ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        for (got, want) in avg.iter().zip([1.0, 1.5, 2.0, 3.0, 4.0]) {
            assert!(close(*got, want), "avg {:?} != {}", got, want);
        }
        // Without OVER it is an ordinary aggregate.
        let total: Option<f64> = db.query_row("SELECT running_sum(x) FROM t", [], |r| r.get(0))?;
        assert_eq!(total, Some(15.0));
        Ok(())
    }

    #[test]
    fn running_aggregates_ignore_null() -> Result<()> {
        let db = setup()?;
        db.execute_batch("INSERT INTO t VALUES (6, NULL), (7, 7);")?;
        let running = column(
            &db,
            "SELECT running_sum(x) OVER (ORDER BY id
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        assert_eq!(
            running,
            vec![
                Some(1.0),
                Some(3.0),
                Some(6.0),
                Some(10.0),
                Some(15.0),
                Some(15.0),
                Some(22.0)
            ]
        );
        // NULL rows are skipped on the way in and on the way out: the window
        // at id 6 is {5, NULL} and at id 7 it is {NULL, 7}.
        let sliding = column(
            &db,
            "SELECT running_sum(x) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        assert_eq!(
            sliding,
            vec![
                Some(1.0),
                Some(3.0),
                Some(5.0),
                Some(7.0),
                Some(9.0),
                Some(5.0),
                Some(7.0)
            ]
        );
        let null_only = column(
            &db,
            "SELECT running_avg(x) OVER (ORDER BY id
                 ROWS BETWEEN CURRENT ROW AND CURRENT ROW)
             FROM t WHERE id = 6",
        )?;
        assert_eq!(null_only, vec![None]);
        Ok(())
    }

    #[test]
    fn running_min_max_track_duplicates() -> Result<()> {
        let db = setup()?;
        db.execute_batch(
            "CREATE TABLE d(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO d VALUES (1, 3), (2, 1), (3, 1), (4, 2), (5, -5), (6, 1);",
        )?;
        let min = column(
            &db,
            "SELECT running_min(x) OVER (ORDER BY id
                 ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM d ORDER BY id",
        )?;
        assert_eq!(
            min,
            vec![
                Some(3.0),
                Some(1.0),
                Some(1.0),
                Some(1.0),
                Some(-5.0),
                Some(-5.0)
            ]
        );
        let max = column(
            &db,
            "SELECT running_max(x) OVER (ORDER BY id
                 ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM d ORDER BY id",
        )?;
        assert_eq!(
            max,
            vec![
                Some(3.0),
                Some(3.0),
                Some(3.0),
                Some(2.0),
                Some(2.0),
                Some(2.0)
            ]
        );
        // Cross-check against SQLite's own window min()/max() as an oracle.
        for (got, want) in pairs(
            &db,
            "SELECT running_min(x) OVER w, min(x) OVER w FROM d
             WINDOW w AS (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
             ORDER BY id",
        )? {
            assert_eq!(got, want);
        }
        for (got, want) in pairs(
            &db,
            "SELECT running_max(x) OVER w, max(x) OVER w FROM d
             WINDOW w AS (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
             ORDER BY id",
        )? {
            assert_eq!(got, want);
        }
        // The bit key must order negative values below positive ones and
        // round-trip every non-NaN value.
        for x in [
            -10.0,
            -1.5,
            -0.0,
            0.0,
            1.5,
            10.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(from_order_key(order_key(x)), x);
        }
        assert!(order_key(-1e300) < order_key(-1.0));
        assert!(order_key(-1.0) < order_key(0.0));
        assert!(order_key(0.0) < order_key(1.0));
        Ok(())
    }

    #[test]
    fn ewma_matches_recomputation() -> Result<()> {
        let db = setup()?;
        let xs = [1.0, 2.0, 3.0, 4.0, 5.0];
        let running = column(
            &db,
            "SELECT ewma(x, 0.5) OVER (ORDER BY id
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        let mut s = 0.0;
        for (i, &x) in xs.iter().enumerate() {
            s = 0.5 * x + 0.5 * s;
            assert!(
                close(running[i], s),
                "running {}: {:?} != {}",
                i,
                running[i],
                s
            );
        }
        // Sliding window: the exact inverse must equal a fresh recurrence.
        let sliding = column(
            &db,
            "SELECT ewma(x, 0.5) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        for i in 1..=xs.len() {
            let lo = i.saturating_sub(2);
            let mut s = 0.0;
            for &x in &xs[lo..i] {
                s = 0.5 * x + 0.5 * s;
            }
            assert!(
                close(sliding[i - 1], s),
                "sliding {}: {:?} != {}",
                i,
                sliding[i - 1],
                s
            );
        }
        // Both boundaries moving (step before inverse on each row).
        let centered = column(
            &db,
            "SELECT ewma(x, 0.5) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t ORDER BY id",
        )?;
        for i in 0..xs.len() {
            let lo = i.saturating_sub(1);
            let hi = (i + 2).min(xs.len());
            let mut s = 0.0;
            for &x in &xs[lo..hi] {
                s = 0.5 * x + 0.5 * s;
            }
            assert!(
                close(centered[i], s),
                "centered {}: {:?} != {}",
                i,
                centered[i],
                s
            );
        }
        Ok(())
    }

    #[test]
    fn ewma_latches_and_clamps_alpha() -> Result<()> {
        let db = setup()?;
        db.execute_batch(
            "CREATE TABLE e(id INTEGER PRIMARY KEY, x REAL, a REAL);
             INSERT INTO e VALUES (1, 10, 0.5), (2, 20, 100);",
        )?;
        let latched = column(
            &db,
            "SELECT ewma(x, a) OVER (ORDER BY id) FROM e ORDER BY id",
        )?;
        assert!(close(latched[0], 5.0));
        // alpha comes from the first row only, so the 100 on row 2 is ignored.
        assert!(close(latched[1], 12.5));
        // alpha > 1 clamps to 1: the EWMA is just the current value.
        let clamped = column(
            &db,
            "SELECT ewma(x, 2) OVER (ORDER BY id
                 ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM t ORDER BY id",
        )?;
        assert_eq!(
            clamped,
            vec![Some(1.0), Some(2.0), Some(3.0), Some(4.0), Some(5.0)]
        );
        // No usable alpha anywhere: nothing can be computed.
        let missing = column(
            &db,
            "SELECT ewma(x, NULL) OVER (ORDER BY id) FROM t ORDER BY id",
        )?;
        assert_eq!(missing, vec![None; 5]);
        Ok(())
    }
}
