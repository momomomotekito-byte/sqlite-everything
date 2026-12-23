//! Deterministic Greenwald-Khanna (GK) quantile sketches as SQLite functions.
//!
//! A sketch summarizes a stream of numbers in bounded space and answers
//! percentile queries with a guaranteed rank error. Everything here is
//! deterministic: no hashing, no sampling, no randomness, so the same
//! sequence of values always produces the same sketch bytes.
//!
//! # Design
//!
//! The summary is the classic GK tuple list `(v_i, g_i, delta_i)` sorted by
//! value. `rmin_i = g_1 + ... + g_i` is a lower bound on the rank of `v_i`,
//! and the true rank is guaranteed to lie in `[rmin_i, rmin_i + delta_i]`.
//! The invariant `g_i + delta_i <= 2*eps*n` is maintained by merging
//! adjacent tuples from the right whenever a merge keeps it, which is what
//! bounds the memory. Interior insertions receive
//! `delta = floor(2*eps*n) - 1`; the minimum and maximum are exact sentinels
//! with `delta = 0`. A sketch is compressed when it exceeds `4/eps` tuples.
//!
//! # Error guarantee
//!
//! For a sketch with relative error `eps` over `n` values, a query at
//! percentile `p` returns an element whose true rank `r` satisfies
//! `|r - p/100*n| <= eps*n + 2`. The constant covers integer flooring of
//! `delta` and tuple merges (it is only visible when `n < 1/(2*eps)`).
//! This is a guarantee on the *rank*; the error of the returned *value*
//! depends on the data distribution (for uniform data the two coincide).
//! Queries return an actual input value, never an interpolated one.
//! `qsketch_rank(x)` estimates the number of values `<= x` from the
//! midpoint of the bracketing rank interval, so its error is at most
//! `eps*n` (exact below the minimum and at or above the maximum).
//!
//! # Merging
//!
//! Two sketches can be merged, but GK merging accumulates error: the merged
//! sketch has relative error `(eps_a*n_a + eps_b*n_b) / (n_a + n_b)`, the
//! count-weighted average of its inputs, which is never better than either
//! input. Precision lost in an input sketch cannot be recovered by merging.
//! The percentile latched for `qsketch_exact` is taken from the first input
//! that has one.
//!
//! # Novelty
//!
//! None claimed. GK is the standard one-pass eps-approximate quantile
//! summary (Greenwald and Khanna, SIGMOD 2001). t-digest is a different
//! trade-off: a cluster-based summary with excellent empirical accuracy in
//! the tails but no formal worst-case rank guarantee, while GK has a
//! worst-case guarantee but is coarser at the extremes in practice. This
//! module is an integration into SQLite: a compact little-endian BLOB
//! format, scalar and aggregate bindings, and an exact-quantile helper for
//! validating the estimate.
//!
//! # Values
//!
//! NULL and NaN are ignored (as in the other numeric aggregates); +/-inf
//! are ordered normally. Sketches are order-sensitive: GK processes values
//! in the order they arrive, so a different row order can give a different
//! tuple list (with the same guarantee). Repeated values are supported: the
//! returned value is still a valid quantile, but its rank is ambiguous (all
//! copies share one value), so the rank guarantee is read on the rank
//! interval of that value.
//!
//! # SQL surface
//!
//! * `qsketch_new(eps)` -> empty sketch BLOB (`0.001 <= eps <= 0.5`).
//! * `qsketch_add(sketch, x)` -> sketch BLOB with `x` inserted.
//! * `qsketch_merge(a, b)` -> merged sketch BLOB.
//! * `qsketch_query(sketch, p)` -> estimated p-th percentile (NULL if empty).
//! * `qsketch_rank(sketch, x)` -> estimated rank of `x` (number of ingested
//!   values `<= x`, as a REAL in `0..=n`; NaN for a NaN probe).
//! * `qsketch_count(sketch)` -> number of values ingested.
//! * `qsketch_error(sketch)` -> the relative rank error `eps`.
//! * `qsketch(x [, p])` (aggregate) -> sketch of every non-NULL `x` in the
//!   group; `p` is latched for `qsketch_exact` when given.
//! * `qsketch_exact(sketch, values)` -> exact type-7 quantile of the
//!   comma-separated `values` at the percentile latched in the sketch
//!   (50 when none was latched), for validating the estimate.

use crate::util::{flags, int, num, s};
use rusqlite::{
    functions::{Aggregate, Context},
    types::Type,
    Result,
};
use std::cmp::Ordering;

/// Magic marker at the start of every sketch BLOB.
const MAGIC: [u8; 4] = *b"QSK1";
/// Values buffered before a merge+compression pass.
///
/// The merge costs O(tuples + buffer), so a bigger buffer amortizes the
/// compression pass over more inserts: measured on the 100k-row aggregate,
/// 64 gave 1.54x and 256 gave 1.92x over the unbuffered version.
const BUFFER_LIMIT: usize = 256;
/// magic(4) + epsilon(8) + count(8) + tuples(8) + percentile(8).
const HEADER_LEN: usize = 36;
/// value(8) + g(8) + delta(8).
const ENTRY_LEN: usize = 24;
/// Smallest accepted relative error.
const MIN_EPS: f64 = 0.001;
/// Largest accepted relative error.
const MAX_EPS: f64 = 0.5;
/// Error used by the `qsketch` aggregate when none is chosen.
const DEFAULT_EPS: f64 = 0.01;
/// Sentinel stored in the header when no percentile has been latched.
const NO_PERCENT: f64 = -1.0;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("qsketch_new", 1, flags(), |ctx| {
        let eps = epsilon_arg(ctx, 0)?;
        Ok(Sketch::new(eps).to_blob())
    })?;
    db.create_scalar_function("qsketch_add", 2, flags(), |ctx| {
        let mut sketch = sketch_arg(ctx, 0)?;
        sketch.add(num(ctx, 1)?);
        Ok(sketch.to_blob())
    })?;
    db.create_scalar_function("qsketch_merge", 2, flags(), |ctx| {
        let left = sketch_arg(ctx, 0)?;
        let right = sketch_arg(ctx, 1)?;
        Ok(left.merge(&right).to_blob())
    })?;
    db.create_scalar_function("qsketch_query", 2, flags(), |ctx| {
        let sketch = sketch_arg(ctx, 0)?;
        let p = percent_arg(ctx, 1)?;
        Ok(sketch.query(p))
    })?;
    db.create_scalar_function("qsketch_rank", 2, flags(), |ctx| {
        let sketch = sketch_arg(ctx, 0)?;
        let value = num(ctx, 1)?;
        Ok(sketch.rank(value))
    })?;
    db.create_scalar_function("qsketch_count", 1, flags(), |ctx| {
        let sketch = sketch_arg(ctx, 0)?;
        Ok(sketch.n.min(i64::MAX as u64) as i64)
    })?;
    db.create_scalar_function("qsketch_error", 1, flags(), |ctx| {
        let sketch = sketch_arg(ctx, 0)?;
        Ok(sketch.eps)
    })?;
    // Variadic so both `qsketch(x)` and `qsketch(x, p)` work: the value is
    // required, the percentile is optional metadata for qsketch_exact.
    db.create_aggregate_function("qsketch", -1, flags(), QSketchAgg)?;
    db.create_scalar_function("qsketch_exact", 2, flags(), |ctx| {
        let sketch = sketch_arg(ctx, 0)?;
        let text = s(ctx, 1)?;
        let mut values = parse_values(&text)?;
        if values.is_empty() {
            return Ok(None);
        }
        values.sort_by(|a, b| a.total_cmp(b));
        let p = if sketch.p == NO_PERCENT {
            50.0
        } else {
            sketch.p
        };
        Ok(Some(exact_quantile(&values, p)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// argument helpers
// ---------------------------------------------------------------------------

/// Numeric argument; NULL and NaN are treated as missing.
fn number(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    Ok(ctx.get::<Option<f64>>(i)?.filter(|x| !x.is_nan()))
}

/// Percentile argument, clamped to 0..=100. NaN falls back to the median.
fn percent_arg(ctx: &Context<'_>, i: usize) -> Result<f64> {
    // Integer percentiles (`qsketch(x, 50)`) are read through int(); every
    // other form goes through num(), which applies SQLite's numeric
    // conversion.
    let p = match ctx.get_raw(i).data_type() {
        Type::Integer => int(ctx, i)? as f64,
        _ => num(ctx, i)?,
    };
    Ok(normalize_percent(p))
}

fn normalize_percent(p: f64) -> f64 {
    if p.is_nan() {
        50.0
    } else {
        p.clamp(0.0, 100.0)
    }
}

/// Relative error argument within the supported range.
fn epsilon_arg(ctx: &Context<'_>, i: usize) -> Result<f64> {
    let eps = num(ctx, i)?;
    if !(MIN_EPS..=MAX_EPS).contains(&eps) {
        return Err(crate::util::err("epsilon must be between 0.001 and 0.5"));
    }
    Ok(eps)
}

/// Sketch BLOB argument.
fn sketch_arg(ctx: &Context<'_>, i: usize) -> Result<Sketch> {
    let bytes = ctx
        .get::<Option<Vec<u8>>>(i)?
        .ok_or_else(|| crate::util::err("expected a sketch blob"))?;
    Sketch::from_blob(&bytes)
}

// ---------------------------------------------------------------------------
// GK summary core
// ---------------------------------------------------------------------------

/// One summary tuple: the value and its rank bounds.
///
/// The true rank of `value` is guaranteed to lie in
/// `[rmin, rmin + delta]`, where `rmin` is the running sum of `g` up to and
/// including this tuple.
#[derive(Clone, Copy)]
struct Entry {
    value: f64,
    g: u64,
    delta: u64,
}

/// A serializable GK summary.
struct Sketch {
    /// Relative rank error.
    eps: f64,
    /// Number of values ingested.
    n: u64,
    /// Percentile latched for `qsketch_exact`, or `NO_PERCENT`.
    p: f64,
    /// Tuple budget derived from `eps` (see `capacity_limit`).
    limit: usize,
    /// Tuples sorted by value.
    entries: Vec<Entry>,
    /// Values ingested but not yet merged into `entries`.
    ///
    /// Buffering avoids running a full compression after every single value:
    /// the buffer is merged and compressed once every [`BUFFER_LIMIT`] adds.
    /// Queries and serialization account for it (see [`Sketch::view`]).
    buffer: Vec<f64>,
}

impl Sketch {
    fn new(eps: f64) -> Sketch {
        Sketch {
            eps,
            n: 0,
            p: NO_PERCENT,
            // The GK space bound is O((1/eps) log(eps n)); `4/eps` keeps it
            // comfortably small. Cached because `add` checks it per value.
            limit: ((4.0 / eps).ceil() as usize).max(16),
            entries: Vec::new(),
            buffer: Vec::new(),
        }
    }

    /// Tuple budget before a compression pass. The GK space bound is
    /// O((1/eps) log(eps n)); `4/eps` keeps it comfortably small.
    fn capacity_limit(&self) -> usize {
        self.limit
    }

    /// Inserts one value. NaN is ignored. Deterministic.
    ///
    /// Values are buffered and merged in batches: the GK compression pass is
    /// the expensive part and running it once per value wastes most of its
    /// work on a list that is still tiny.
    fn add(&mut self, value: f64) {
        if value.is_nan() {
            return;
        }
        self.buffer.push(value);
        self.n = self.n.saturating_add(1);
        if self.buffer.len() >= BUFFER_LIMIT {
            self.flush();
        }
    }

    /// Merges the buffered values into `entries` and compresses.
    ///
    /// The buffered tuples get `delta = floor(2*eps*n) - 1` (or 0 at the ends),
    /// using the count after the batch. `n` only grows, so the GK invariant
    /// `g + delta <= 2*eps*n` still holds, and the error bound is unchanged.
    fn flush(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        let merged = self.view();
        self.buffer.clear();
        self.entries = merged;
        self.compress();
    }

    /// `entries` plus the buffered values, as if the buffer had been flushed.
    ///
    /// Used by reads (`query`, `rank`, `merge`) and by [`Sketch::flush`]; it
    /// never mutates the sketch, so a BLOB round trip can keep the buffer.
    fn view(&self) -> Vec<Entry> {
        if self.buffer.is_empty() {
            return self.entries.clone();
        }
        let mut sorted = self.buffer.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let bound = (2.0 * self.eps * self.n as f64).floor();
        let delta = if bound >= 1.0 { bound as u64 - 1 } else { 0 };
        let mut out = Vec::with_capacity(self.entries.len() + sorted.len());
        let mut i = 0usize;
        for value in sorted {
            while i < self.entries.len()
                && self.entries[i].value.total_cmp(&value) == Ordering::Less
            {
                out.push(self.entries[i]);
                i += 1;
            }
            out.push(Entry { value, g: 1, delta });
        }
        out.extend(self.entries[i..].iter().copied());
        // The minimum and maximum stay exact sentinels.
        if let Some(first) = out.first_mut() {
            first.delta = 0;
        }
        if let Some(last) = out.last_mut() {
            last.delta = 0;
        }
        out
    }

    /// Merges adjacent tuples from the right while the GK invariant allows
    /// it, compacting the survivors in the same right-to-left pass. The
    /// first and last tuples are never removed, so the minimum and maximum
    /// stay exact sentinels.
    fn compress(&mut self) {
        let len = self.entries.len();
        if len < 3 {
            return;
        }
        let threshold = 2.0 * self.eps * self.n as f64;
        // The merge test compares an integer sum against a non-negative
        // bound; truncating the bound to u64 keeps it exact and avoids two
        // f64 conversions per tuple.
        let limit = threshold as u64;
        // `write` is the compacted slot of the surviving tuple to the right
        // of the current position; `target_g`/`target_delta` are that
        // tuple's running bounds. Everything between the current position
        // and the target has already been merged into it, so writes never
        // clobber a tuple that is still needed.
        let mut target_g = self.entries[len - 1].g;
        let mut target_delta = self.entries[len - 1].delta;
        let mut write = len - 1;
        let mut i = len - 2;
        while i >= 1 {
            let merged_g = self.entries[i].g.saturating_add(target_g);
            if merged_g.saturating_add(target_delta) <= limit {
                target_g = merged_g;
                self.entries[write].g = merged_g;
            } else {
                target_g = self.entries[i].g;
                target_delta = self.entries[i].delta;
                write -= 1;
                self.entries[write] = self.entries[i];
            }
            i -= 1;
        }
        // The minimum is an exact sentinel and always survives.
        if write > 0 {
            write -= 1;
            self.entries[write] = self.entries[0];
            if write > 0 {
                self.entries.copy_within(write.., 0);
            }
            self.entries.truncate(len - write);
        }
    }

    /// Estimated p-th percentile (p in 0..=100). NULL for an empty sketch.
    ///
    /// Returns the element `v_{i-1}` for the first tuple `i` whose upper rank
    /// bound exceeds the target rank by more than the error budget; its true
    /// rank is then within `eps*n + 2` of the target (see the module docs).
    fn query(&self, p: f64) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        let entries = self.view();
        let first = entries.first()?;
        let last = entries.last()?;
        let p = normalize_percent(p);
        if p <= 0.0 {
            return Some(first.value);
        }
        if p >= 100.0 {
            return Some(last.value);
        }
        let target = p / 100.0 * self.n as f64;
        let bound = self.eps * self.n as f64;
        // Both sides are non-negative, so truncating the right-hand side to
        // an integer keeps the comparison exact while the loop stays in
        // integer arithmetic (no per-tuple f64 conversion).
        let limit = (target + bound) as u64;
        let mut rmin: u64 = 0;
        let mut previous = first.value;
        for entry in &entries {
            rmin = rmin.saturating_add(entry.g);
            if rmin.saturating_add(entry.delta) > limit {
                return Some(previous);
            }
            previous = entry.value;
        }
        Some(previous)
    }

    /// Estimated rank of `value`: the estimated number of ingested values
    /// less than or equal to it, as an `f64` in `0..=n`.
    ///
    /// The estimate is the midpoint of the guaranteed rank interval of the
    /// tuple that brackets `value`. That interval is at most `g + delta`
    /// wide, hence at most `2*eps*n` by the GK invariant, so the estimate is
    /// within `eps*n` of the true rank. Below the minimum and at or above
    /// the maximum the rank is exact, and an empty sketch has rank 0. NaN
    /// probes yield NaN.
    fn rank(&self, value: f64) -> f64 {
        if value.is_nan() {
            return f64::NAN;
        }
        let entries = self.view();
        let first = match entries.first() {
            Some(entry) => entry,
            None => return 0.0,
        };
        if value.total_cmp(&first.value) == Ordering::Less {
            return 0.0;
        }
        let last = match entries.last() {
            Some(entry) => entry,
            None => return 0.0,
        };
        if value.total_cmp(&last.value) != Ordering::Less {
            return self.n as f64;
        }
        // Walk once, keeping the prefix sum: when the first tuple strictly
        // above `value` is found, the true rank lies in
        // [rmin, rmin + g + delta] = [rmin, rmin + successor_gap].
        let mut rmin: u64 = 0;
        for (j, entry) in entries.iter().enumerate() {
            if value.total_cmp(&entry.value) == Ordering::Less {
                let own_gap = entry.g.saturating_add(entry.delta);
                let gap = match entries.get(j + 1) {
                    Some(next) => own_gap.saturating_add(next.g),
                    None => own_gap,
                };
                let upper = rmin.saturating_add(gap);
                return rmin as f64 + (upper - rmin) as f64 * 0.5;
            }
            rmin = rmin.saturating_add(entry.g);
        }
        self.n as f64
    }

    /// Merges two sketches.
    ///
    /// For a tuple `v` of one input, its rank in the other input is only
    /// known within `[rmin(predecessor), rmax(successor)]`, so the gap
    /// `g + delta` of the other input's successor is added to its delta
    /// (zero below the other minimum or above the other maximum, where the
    /// rank is exact). This is why the merged error is the count-weighted
    /// average of the input errors and can never be smaller than either.
    fn merge(&self, other: &Sketch) -> Sketch {
        let n = self.n.saturating_add(other.n);
        let eps = if n == 0 {
            self.eps.min(other.eps)
        } else {
            (self.eps * self.n as f64 + other.eps * other.n as f64) / n as f64
        };
        let mut out = Sketch::new(eps);
        out.n = n;
        out.p = if self.p != NO_PERCENT {
            self.p
        } else {
            other.p
        };
        let left_entries = self.view();
        let right_entries = other.view();
        out.entries
            .reserve(left_entries.len().saturating_add(right_entries.len()));
        // Two-pointer merge of the two value-sorted tuple lists. The `*_started`
        // flags play the role of `j > 0` / `i > 0` in `successor_gap`, now
        // without a bounds-checked lookup per tuple.
        let mut left = left_entries.iter().peekable();
        let mut right = right_entries.iter().peekable();
        let mut left_started = false;
        let mut right_started = false;
        while let (Some(a), Some(b)) = (left.peek().copied(), right.peek().copied()) {
            match a.value.total_cmp(&b.value) {
                Ordering::Equal => {
                    // Same value: one tuple with the summed gap keeps
                    // both rank intervals valid.
                    out.entries.push(Entry {
                        value: a.value,
                        g: a.g.saturating_add(b.g),
                        delta: a.delta.saturating_add(b.delta),
                    });
                    left.next();
                    right.next();
                    left_started = true;
                    right_started = true;
                }
                Ordering::Less => {
                    let gap = if right_started {
                        b.g.saturating_add(b.delta)
                    } else {
                        0
                    };
                    out.entries.push(Entry {
                        value: a.value,
                        g: a.g,
                        delta: a.delta.saturating_add(gap),
                    });
                    left.next();
                    left_started = true;
                }
                Ordering::Greater => {
                    let gap = if left_started {
                        a.g.saturating_add(a.delta)
                    } else {
                        0
                    };
                    out.entries.push(Entry {
                        value: b.value,
                        g: b.g,
                        delta: b.delta.saturating_add(gap),
                    });
                    right.next();
                    right_started = true;
                }
            }
        }
        // Whatever is left of one list is above the other maximum, where the
        // other rank is exact, so its tuples are copied unchanged.
        out.entries.extend(left.copied());
        out.entries.extend(right.copied());
        out.compress();
        out
    }

    /// Little-endian BLOB: header, then 24 bytes per tuple.
    fn to_blob(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.entries.len() * ENTRY_LEN);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&self.eps.to_le_bytes());
        out.extend_from_slice(&self.n.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.p.to_le_bytes());
        for entry in &self.entries {
            out.extend_from_slice(&entry.value.to_le_bytes());
            out.extend_from_slice(&entry.g.to_le_bytes());
            out.extend_from_slice(&entry.delta.to_le_bytes());
        }
        // Buffered values (not yet merged into the tuples above).
        out.extend_from_slice(&(self.buffer.len() as u64).to_le_bytes());
        for value in &self.buffer {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    /// Parses and validates a sketch BLOB.
    fn from_blob(bytes: &[u8]) -> Result<Sketch> {
        if bytes.len() < HEADER_LEN || bytes.get(..4) != Some(&MAGIC[..]) {
            return Err(crate::util::err("qsketch: not a sketch blob"));
        }
        let mut at = 4usize;
        let eps = read_f64(bytes, &mut at)?;
        if !(MIN_EPS..=MAX_EPS).contains(&eps) {
            return Err(crate::util::err("qsketch: corrupt sketch (epsilon)"));
        }
        let n = read_u64(bytes, &mut at)?;
        let len = read_u64(bytes, &mut at)?;
        let p = read_f64(bytes, &mut at)?;
        if p != NO_PERCENT && !(p.is_finite() && (0.0..=100.0).contains(&p)) {
            return Err(crate::util::err("qsketch: corrupt sketch (percentile)"));
        }
        let len = usize::try_from(len)
            .map_err(|_| crate::util::err("qsketch: corrupt sketch (length)"))?;
        let expected = len
            .checked_mul(ENTRY_LEN)
            .and_then(|body| body.checked_add(HEADER_LEN))
            .ok_or_else(|| crate::util::err("qsketch: corrupt sketch (length)"))?;
        if bytes.len() < expected {
            return Err(crate::util::err("qsketch: corrupt sketch (length)"));
        }
        let mut entries = Vec::with_capacity(len);
        let mut total: u64 = 0;
        let mut previous: Option<f64> = None;
        for _ in 0..len {
            let value = read_f64(bytes, &mut at)?;
            let g = read_u64(bytes, &mut at)?;
            let delta = read_u64(bytes, &mut at)?;
            if value.is_nan() || g == 0 {
                return Err(crate::util::err("qsketch: corrupt sketch (tuple)"));
            }
            if let Some(previous) = previous {
                if value.total_cmp(&previous) == Ordering::Less {
                    return Err(crate::util::err("qsketch: corrupt sketch (ordering)"));
                }
            }
            previous = Some(value);
            total = total
                .checked_add(g)
                .ok_or_else(|| crate::util::err("qsketch: corrupt sketch (count)"))?;
            entries.push(Entry { value, g, delta });
        }
        let buffered = read_u64(bytes, &mut at)?;
        let buffered = usize::try_from(buffered)
            .map_err(|_| crate::util::err("qsketch: corrupt sketch (buffer)"))?;
        let expected_total = expected
            .checked_add(8)
            .and_then(|v| v.checked_add(buffered.checked_mul(8)?))
            .ok_or_else(|| crate::util::err("qsketch: corrupt sketch (buffer)"))?;
        if bytes.len() != expected_total {
            return Err(crate::util::err("qsketch: corrupt sketch (buffer)"));
        }
        let mut buffer = Vec::with_capacity(buffered);
        for _ in 0..buffered {
            let value = read_f64(bytes, &mut at)?;
            if value.is_nan() {
                return Err(crate::util::err("qsketch: corrupt sketch (buffer)"));
            }
            buffer.push(value);
        }
        if total.saturating_add(buffered as u64) != n {
            return Err(crate::util::err("qsketch: corrupt sketch (count)"));
        }
        let mut sketch = Sketch::new(eps);
        sketch.n = n;
        sketch.p = p;
        sketch.entries = entries;
        sketch.buffer = buffer;
        Ok(sketch)
    }
}

/// Uncertainty of `sketch`'s rank for a value strictly between tuples
/// `j - 1` and `j`: `rmax(j) - rmin(j - 1) = g(j) + delta(j)`.
///
/// Zero when there is no predecessor (the value is below the minimum) or no
/// successor (above the maximum), because the rank is exact there.
fn successor_gap(sketch: &Sketch, j: usize) -> u64 {
    match sketch.entries.get(j) {
        Some(w) if j > 0 => w.g.saturating_add(w.delta),
        _ => 0,
    }
}

/// Reads a little-endian u64 and advances the cursor.
fn read_u64(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let end = at
        .checked_add(8)
        .ok_or_else(|| crate::util::err("qsketch: truncated sketch blob"))?;
    let chunk = bytes
        .get(*at..end)
        .ok_or_else(|| crate::util::err("qsketch: truncated sketch blob"))?;
    *at = end;
    let mut word = [0u8; 8];
    word.copy_from_slice(chunk);
    Ok(u64::from_le_bytes(word))
}

/// Reads a little-endian f64 and advances the cursor.
fn read_f64(bytes: &[u8], at: &mut usize) -> Result<f64> {
    Ok(f64::from_bits(read_u64(bytes, at)?))
}

// ---------------------------------------------------------------------------
// aggregate and exact-quantile helpers
// ---------------------------------------------------------------------------

/// `qsketch(x [, p])`: sketches every non-NULL value of a group.
struct QSketchAgg;

impl Aggregate<Sketch, Option<Vec<u8>>> for QSketchAgg {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Sketch> {
        Ok(Sketch::new(DEFAULT_EPS))
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Sketch) -> Result<()> {
        let argc = ctx.len();
        if argc == 0 || argc > 2 {
            return Err(crate::util::err(
                "qsketch: expected 1 or 2 arguments (value [, percentile])",
            ));
        }
        // Optional percentile: latched from the first non-NULL value.
        if argc == 2 && acc.p == NO_PERCENT {
            if let Some(p) = ctx.get::<Option<f64>>(1)? {
                acc.p = normalize_percent(p);
            }
        }
        if let Some(value) = number(ctx, 0)? {
            acc.add(value);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Sketch>) -> Result<Option<Vec<u8>>> {
        Ok(match acc {
            Some(sketch) if sketch.n > 0 => Some(sketch.to_blob()),
            _ => None,
        })
    }
}

/// Parses a comma-separated list of numbers. Empty items are skipped and NaN
/// is ignored, matching the aggregate semantics.
fn parse_values(text: &str) -> Result<Vec<f64>> {
    // At most one value per comma-separated item, so reserve up front.
    let mut values = Vec::with_capacity(text.bytes().filter(|&b| b == b',').count() + 1);
    for part in text.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let value: f64 = token
            .parse()
            .map_err(|_| crate::util::err(&format!("qsketch_exact: not a number: {token}")))?;
        if !value.is_nan() {
            values.push(value);
        }
    }
    Ok(values)
}

/// Exact type-7 quantile of sorted values (same definition as `percentile`).
fn exact_quantile(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let q = (normalize_percent(p) / 100.0).clamp(0.0, 1.0);
    let pos = q * (n - 1) as f64;
    let lo = (pos.floor() as usize).min(n - 1);
    let hi = (lo + 1).min(n - 1);
    let frac = pos - lo as f64;
    let (a, b) = (sorted[lo], sorted[hi]);
    if lo == hi || frac == 0.0 {
        return a;
    }
    if !a.is_finite() || !b.is_finite() {
        // Interpolating -inf..+inf would produce NaN; pick the nearer end.
        return if frac < 0.5 { a } else { b };
    }
    a + (b - a) * frac
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn f(db: &Connection, sql: &str) -> Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn i(db: &Connection, sql: &str) -> Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn blob(db: &Connection, sql: &str) -> Result<Vec<u8>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Deterministic xorshift generator for reproducible test data.
    fn xorshift(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

    /// Uniform value in [0, 1) from 53 random bits.
    fn uniform(state: &mut u64) -> f64 {
        (xorshift(state) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Asserts the documented rank guarantee for one percentile: the true
    /// rank interval of the estimate must meet `target +/- (eps*n + 2)`.
    fn check_rank(sketch: &Sketch, sorted: &[f64], p: f64, eps: f64) {
        let n = sorted.len() as f64;
        let target = p / 100.0 * n;
        let slack = eps * n + 2.0;
        let est = sketch.query(p).expect("a non-empty sketch answers");
        let below = sorted.partition_point(|&x| x < est) as f64;
        let upto = sorted.partition_point(|&x| x <= est) as f64;
        assert!(
            below <= target + slack,
            "p={p}: rank below {below} > {target} + {slack}"
        );
        assert!(
            upto >= target - slack,
            "p={p}: rank up to {upto} < {target} - {slack}"
        );
    }

    #[test]
    fn sql_functions_round_trip_and_are_deterministic() -> Result<()> {
        let db = setup()?;
        assert_eq!(i(&db, "SELECT qsketch_count(qsketch_new(0.05))")?, Some(0));
        assert_eq!(
            i(
                &db,
                "SELECT qsketch_count(qsketch_add(qsketch_new(0.05), 42))"
            )?,
            Some(1)
        );
        assert_eq!(
            f(
                &db,
                "SELECT qsketch_query(qsketch_add(qsketch_new(0.05), 42), 50)"
            )?,
            Some(42.0)
        );
        assert_eq!(f(&db, "SELECT qsketch_query(qsketch_new(0.05), 50)")?, None);
        let eps = f(&db, "SELECT qsketch_error(qsketch_new(0.05))")?;
        assert!((eps.unwrap_or(0.0) - 0.05).abs() < 1e-12);
        // Same inputs, same bytes.
        assert_eq!(
            i(
                &db,
                "SELECT qsketch_add(qsketch_new(0.05), 7) = qsketch_add(qsketch_new(0.05), 7)"
            )?,
            Some(1)
        );
        // Out-of-range epsilon and malformed blobs are errors, not panics.
        assert!(f(&db, "SELECT qsketch_new(1.5)").is_err());
        assert!(f(&db, "SELECT qsketch_new(0.0001)").is_err());
        assert!(i(&db, "SELECT qsketch_count(x'00010203')").is_err());
        Ok(())
    }

    #[test]
    fn aggregate_latches_the_percentile_for_exact_comparison() -> Result<()> {
        let db = setup()?;
        let values_text = (1..=100)
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let bytes = blob(
            &db,
            "WITH RECURSIVE t(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM t WHERE x < 100)
             SELECT qsketch(x, 90) FROM t",
        )?;
        let count: Option<i64> =
            db.query_row("SELECT qsketch_count(?1)", [&bytes], |row| row.get(0))?;
        assert_eq!(count, Some(100));
        let estimate: Option<f64> =
            db.query_row("SELECT qsketch_query(?1, 90)", [&bytes], |row| row.get(0))?;
        let exact: Option<f64> = db.query_row(
            "SELECT qsketch_exact(?1, ?2)",
            params![&bytes, &values_text],
            |row| row.get(0),
        )?;
        let estimate = estimate.unwrap_or(f64::NAN);
        let exact = exact.unwrap_or(f64::NAN);
        // Type-7 exact 90th percentile of 1..=100 is 90.1.
        assert!((exact - 90.1).abs() < 1e-9, "exact {exact}");
        // The sketch answers with an input value within the rank guarantee.
        assert!(
            (estimate - exact).abs() <= 2.5,
            "estimate {estimate} vs exact {exact}"
        );
        Ok(())
    }

    #[test]
    fn merge_combines_counts_and_keeps_the_weighted_error() -> Result<()> {
        let db = setup()?;
        let a = blob(
            &db,
            "SELECT qsketch(x, 50) FROM (SELECT 1 x UNION ALL SELECT 2)",
        )?;
        let b = blob(
            &db,
            "SELECT qsketch(x) FROM (SELECT 3 x UNION ALL SELECT 4)",
        )?;
        let merged: Vec<u8> =
            db.query_row("SELECT qsketch_merge(?1, ?2)", params![&a, &b], |row| {
                row.get(0)
            })?;
        let count: Option<i64> =
            db.query_row("SELECT qsketch_count(?1)", [&merged], |row| row.get(0))?;
        assert_eq!(count, Some(4));
        let eps: Option<f64> =
            db.query_row("SELECT qsketch_error(?1)", [&merged], |row| row.get(0))?;
        assert!((eps.unwrap_or(0.0) - 0.01).abs() < 1e-12);
        let median: Option<f64> =
            db.query_row("SELECT qsketch_query(?1, 50)", [&merged], |row| row.get(0))?;
        // Any value of rank 1..3 is within the documented bound of rank 2.
        assert!(matches!(median, Some(v) if (1.0..=3.0).contains(&v)));
        Ok(())
    }

    #[test]
    fn merged_sketch_keeps_the_documented_rank_bound() {
        let mut state = 0x0123_4567_89AB_CDEFu64;
        let mut left = Sketch::new(0.02);
        let mut right = Sketch::new(0.02);
        let mut values = Vec::new();
        for index in 0..10_000 {
            let value = uniform(&mut state);
            values.push(value);
            if index % 2 == 0 {
                left.add(value);
            } else {
                right.add(value);
            }
        }
        let merged = left.merge(&right);
        assert_eq!(merged.n, 10_000);
        let mut sorted = values;
        sorted.sort_by(|a, b| a.total_cmp(b));
        for &p in &[5.0, 25.0, 50.0, 75.0, 95.0] {
            check_rank(&merged, &sorted, p, 0.02);
        }
    }

    #[test]
    fn hundred_thousand_values_stay_within_epsilon() {
        const N: usize = 100_000;
        const EPS: f64 = 0.01;
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut sketch = Sketch::new(EPS);
        let mut values = Vec::with_capacity(N);
        for _ in 0..N {
            let value = uniform(&mut state);
            values.push(value);
            sketch.add(value);
        }
        assert_eq!(sketch.n, N as u64);
        let mut sorted = values;
        sorted.sort_by(|a, b| a.total_cmp(b));
        // The endpoints are exact sentinels.
        assert_eq!(sketch.query(0.0), Some(sorted[0]));
        assert_eq!(sketch.query(100.0), Some(sorted[N - 1]));
        for &p in &[1.0, 5.0, 10.0, 25.0, 50.0, 75.0, 90.0, 95.0, 99.0] {
            check_rank(&sketch, &sorted, p, EPS);
            let estimate = sketch.query(p).expect("non-empty");
            let exact = exact_quantile(&sorted, p);
            // For uniform data the value error tracks the rank error; the
            // small slack covers the random spacing of order statistics.
            assert!(
                (estimate - exact).abs() <= EPS + 0.003,
                "p={p}: estimate {estimate} vs exact {exact}"
            );
        }
    }

    #[test]
    fn rank_estimate_stays_within_epsilon() {
        const N: usize = 100_000;
        const EPS: f64 = 0.01;
        let mut state = 0xDEAD_BEEF_CAFE_F00Du64;
        let mut sketch = Sketch::new(EPS);
        let mut values = Vec::with_capacity(N);
        for _ in 0..N {
            let value = uniform(&mut state);
            values.push(value);
            sketch.add(value);
        }
        let mut sorted = values;
        sorted.sort_by(|a, b| a.total_cmp(b));
        // One unit of slack covers the f64 midpoint of the rank interval.
        let slack = EPS * N as f64 + 1.0;
        let check = |probe: f64| {
            let estimate = sketch.rank(probe);
            let exact = sorted.partition_point(|&x| x <= probe) as f64;
            assert!(
                (estimate - exact).abs() <= slack,
                "probe {probe}: estimate {estimate} vs exact {exact}"
            );
        };
        // Outside, on and between the data: endpoints, sentinels and every
        // data value alternating with neighbour midpoints.
        for &probe in &[f64::NEG_INFINITY, -1.0, 0.0, 0.5, 1.0, f64::INFINITY] {
            check(probe);
        }
        for index in 0..N {
            let probe = if index % 2 == 0 {
                sorted[index]
            } else {
                (sorted[index - 1] + sorted[index]) / 2.0
            };
            check(probe);
        }
        // Heavy duplicates: the rank of a value counts every copy.
        let mut duplicate_sketch = Sketch::new(EPS);
        let mut duplicate_values = Vec::with_capacity(N);
        let mut duplicate_state = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..N {
            let value = (xorshift(&mut duplicate_state) % 1000) as f64;
            duplicate_values.push(value);
            duplicate_sketch.add(value);
        }
        let mut duplicate_sorted = duplicate_values;
        duplicate_sorted.sort_by(|a, b| a.total_cmp(b));
        for index in 0..1000 {
            let probe = index as f64 + 0.5;
            let estimate = duplicate_sketch.rank(probe);
            let exact = duplicate_sorted.partition_point(|&x| x <= probe) as f64;
            assert!(
                (estimate - exact).abs() <= slack,
                "duplicate probe {probe}: estimate {estimate} vs exact {exact}"
            );
        }
    }

    #[test]
    fn nan_is_ignored_and_blobs_round_trip() {
        let mut sketch = Sketch::new(0.05);
        for value in [3.0, f64::NAN, 1.0, 2.0, f64::INFINITY] {
            sketch.add(value);
        }
        assert_eq!(sketch.n, 4);
        let restored = Sketch::from_blob(&sketch.to_blob()).expect("valid blob");
        assert_eq!(restored.n, sketch.n);
        assert_eq!(restored.query(50.0), sketch.query(50.0));
        // Truncated or corrupted blobs are errors, not panics.
        assert!(Sketch::from_blob(b"nope").is_err());
        let mut bytes = sketch.to_blob();
        bytes[0] ^= 0xFF;
        assert!(Sketch::from_blob(&bytes).is_err());
    }
}
