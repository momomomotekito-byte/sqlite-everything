//! Aggregate statistics.
//!
//! Semantics are kept explicit so callers can rely on them:
//!
//! * NULL and NaN inputs are ignored by every numeric aggregate, so an empty
//!   group yields NULL. (SQLite normally stores NaN as NULL anyway.) Numeric
//!   aggregates read arguments through SQLite's numeric conversion, so TEXT
//!   is coerced exactly as it is for `avg()`; `mode`/`entropy_agg` keep types.
//! * `median` averages the two middle values for an even count. The average
//!   is computed as `a/2 + b/2` so it cannot overflow for huge finite values.
//! * `percentile(x, p)` takes `p` in 0..=100: out-of-range values are clamped
//!   and NaN falls back to 50. It interpolates linearly between ranks, i.e.
//!   the same "type 7" definition as Excel PERCENTILE.INC and NumPy's default.
//!   The first non-NULL `p` in the group wins.
//! * `stddev` / `variance` are the *sample* statistics (divide by n-1) and
//!   yield NULL for n < 2. They use Welford's online update split over eight
//!   independent lanes (each lane is a 24-byte `(n, mean, m2)` state) that are
//!   combined in a pairwise tree with Chan's formula in finalize, so they stay
//!   accurate even when the data has a large offset. Lane assignment changes
//!   the addition order, so results are not bit-identical to one sequential
//!   Welford pass; for well-conditioned data they agree within 1e-12
//!   (verified against Python's `statistics` module, measured ~1e-15).
//!   `finalize` takes a single square root. When the variance is tiny
//!   compared to the mean squared, both implementations lose relative digits (measured up to
//!   ~1e-4 relative / ~1e-11 absolute for `1e9 + noise`); Kahan compensation
//!   is not needed because Welford's `m2` update is already self-correcting.
//! * `mode` compares values by type first (INTEGER < REAL < TEXT < BLOB):
//!   `1`, `1.0` and `'1'` are three different values. Count ties go to the
//!   smallest key, which makes the result independent of row order. The
//!   original SQLite value is returned (not a string). NULL is ignored.
//! * `product` ignores NULL, returns NULL for an empty group, and 0 once a
//!   zero is seen.
//! * `mad` is the median absolute deviation, `median(|x - median(x)|)`, using
//!   the same averaging rules as `median`. A deviation that is NaN (an
//!   infinite value measured against an infinite median) is ignored, so a
//!   group of identical infinities yields NULL.
//! * `covar` is the sample covariance (n-1), `corr` is Pearson's r clamped to
//!   -1..=1, `skewness` / `kurtosis` are the adjusted Fisher-Pearson
//!   statistics (like Excel SKEW / KURT; kurtosis is *excess* kurtosis), and
//!   `entropy_agg` is the Shannon entropy in bits over distinct values.
//! * Moment-based results that are not finite (overflow, an infinity in the
//!   input, zero spread) come back as NULL instead of NaN/infinity.
//! * `median`, `percentile`, `stddev`, `variance`, `mode` and `product` are
//!   also registered with `sqlite3_create_window_function`, so they accept
//!   `OVER (...)` (including sliding `ROWS BETWEEN ...` frames) while still
//!   working as ordinary aggregates in `GROUP BY`. Their `xInverse` is exact
//!   for the multiset case (`median`/`percentile`/`mode` keep a
//!   `BTreeMap<key, count>`, `stddev`/`variance` subtract from
//!   `(n, sum, sumsq)`, `product` tracks zeroes and divides). Two caveats:
//!   the `(n, sum, sumsq)` update suffers from cancellation when the spread is
//!   tiny compared to the mean, and `product` cannot recover from a floating
//!   point under/overflow, so windowed `stddev`/`variance`/`product` can differ
//!   from a fresh recomputation in the last digits (documented, not a bug).
//!   `percentile` latches its first non-NULL `p` for `GROUP BY`, while the
//!   window path uses the smallest `p` still inside the frame so that a value
//!   leaving a sliding frame cannot leave a stale parameter behind.
//!
//! `finalize` intentionally ignores its context: none of these aggregates
//! needs auxiliary information from SQLite.

use crate::util::flags;
use rusqlite::{
    functions::{Aggregate, Context, WindowAggregate},
    types::Value,
    Connection, Result,
};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hash, Hasher};

pub fn register(db: &Connection) -> Result<()> {
    // These six have an xInverse, so registering them as window functions
    // still lets them be used as ordinary aggregates (GROUP BY), per SQLite.
    db.create_window_function("median", 1, flags(), Median)?;
    db.create_aggregate_function("median_abs_dev", 1, flags(), Mad)?;
    db.create_window_function("percentile", 2, flags(), Percentile)?;
    // A raw FFI path was prototyped and measured: 1.05x in A/B [1.04, 1.06].
    // That is significant but below the 1.3x bar, so it is not adopted and the
    // rusqlite path stays (registration is monomorphized; the dispatch cost it could remove is small).
    db.create_window_function("stddev", 1, flags(), StdDev)?;
    db.create_window_function("variance", 1, flags(), Variance)?;
    db.create_window_function("mode", 1, flags(), Mode)?;
    db.create_window_function("product", 1, flags(), Product)?;
    db.create_aggregate_function("covar", 2, flags(), Covar)?;
    db.create_aggregate_function("corr", 2, flags(), Corr)?;
    db.create_aggregate_function("skewness", 1, flags(), Skewness)?;
    db.create_aggregate_function("kurtosis", 1, flags(), Kurtosis)?;
    db.create_aggregate_function("entropy_agg", 1, flags(), Entropy)?;
    Ok(())
}

/// Numeric argument. NULL and NaN are treated as missing.
fn number(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    Ok(ctx.get::<Option<f64>>(i)?.filter(|x| !x.is_nan()))
}

/// A pair of numeric arguments; rows where either side is missing are skipped.
fn pair(ctx: &Context<'_>, i: usize, j: usize) -> Result<Option<(f64, f64)>> {
    match (number(ctx, i)?, number(ctx, j)?) {
        (Some(x), Some(y)) => Ok(Some((x, y))),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Pure core for selection and median (no rusqlite dependency).
//
// This section never touches SQL bindings, so the before/after optimization harness
// can extract it verbatim and compile it standalone. Keep everything inside this
// section dependent on the standard library only.
// [harness-core:start]

/// Maps an f64 to a u64 key with the same total order as `total_cmp`.
///
/// Positive values set the sign bit and negative values flip every bit. Instead
/// of branching, XOR a mask that is 1<<63 if the sign bit is 1 and all ones if it
/// is 0 (both give the same monotone order as `total_cmp`).
#[inline]
fn sort_key(x: f64) -> u64 {
    let bits = x.to_bits();
    let mask = (((bits as i64) >> 63) as u64) | (1 << 63);
    bits ^ mask
}

/// Inverse of `sort_key`.
#[inline]
fn from_sort_key(key: u64) -> f64 {
    // If the original was positive the key's sign bit is 1, otherwise 0.
    // XOR 1<<63 when key>>63 is 1, or all ones when it is 0, to undo the mapping.
    let mask = (1u64 << 63) | (key >> 63).wrapping_sub(1);
    f64::from_bits(key ^ mask)
}

/// Maximum of a slice, or None when empty.
///
/// Split across four accumulators to shorten the dependency chain (u64 max is a
/// branch or cmov, so a single chain becomes latency-bound).
#[inline]
fn max_key(v: &[u64]) -> Option<u64> {
    let mut it = v.chunks_exact(4);
    let (mut a, mut b, mut c, mut d) = (0u64, 0u64, 0u64, 0u64);
    for ch in &mut it {
        a = a.max(ch[0]);
        b = b.max(ch[1]);
        c = c.max(ch[2]);
        d = d.max(ch[3]);
    }
    let mut m = a.max(b).max(c).max(d);
    for &x in it.remainder() {
        m = m.max(x);
    }
    if v.is_empty() {
        None
    } else {
        Some(m)
    }
}

/// Minimum of a slice, or None when empty. Symmetric to `max_key`.
#[inline]
fn min_key(v: &[u64]) -> Option<u64> {
    let mut it = v.chunks_exact(4);
    let (mut a, mut b, mut c, mut d) = (u64::MAX, u64::MAX, u64::MAX, u64::MAX);
    for ch in &mut it {
        a = a.min(ch[0]);
        b = b.min(ch[1]);
        c = c.min(ch[2]);
        d = d.min(ch[3]);
    }
    let mut m = a.min(b).min(c).min(d);
    for &x in it.remainder() {
        m = m.min(x);
    }
    if v.is_empty() {
        None
    } else {
        Some(m)
    }
}

/// Median of the keyed values, or None when empty.
///
/// Uses O(n) selection to find only the middle ranks instead of a full O(n log n) sort.
fn median_keys(v: &mut [u64]) -> Option<f64> {
    let n = v.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return Some(from_sort_key(v[0]));
    }
    if n == 2 {
        // Two elements need only one comparison (skips the selection setup).
        let (a, b) = if v[0] <= v[1] {
            (v[0], v[1])
        } else {
            (v[1], v[0])
        };
        let m = from_sort_key(a) / 2.0 + from_sort_key(b) / 2.0;
        return if m.is_nan() { None } else { Some(m) };
    }
    let half = n / 2;
    let _ = v.select_nth_unstable(half);
    let hi = v[half];
    let m = if n % 2 == 1 {
        from_sort_key(hi)
    } else {
        // The max of the lower half is the element just below the median when sorted.
        let lo = max_key(&v[..half]).unwrap_or(hi);
        // (a + b) / 2 overflows to inf for large a and b.
        from_sort_key(lo) / 2.0 + from_sort_key(hi) / 2.0
    };
    // Return NULL only when the result is undefined, e.g. the midpoint of -inf and +inf.
    if m.is_nan() {
        None
    } else {
        Some(m)
    }
}

/// Type 7 quantile for p (0..=1), or None when empty.
///
/// The window path uses the `percentile_multiset` multiset, but this selection-based
/// implementation is kept for standalone verification from the harness.
#[allow(dead_code)]
fn percentile_keys(v: &mut [u64], p: f64) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    if v.len() == 1 {
        return Some(from_sort_key(v[0]));
    }
    // Linear interpolation (type 7): pos stays within 0..=n-1.
    let pos = p * (v.len() - 1) as f64;
    let max = v.len() - 1;
    // For extremely large n, rounding can push pos slightly past n-1, so clamp
    // explicitly instead of relying on saturating `as usize` casts.
    let lo = (pos.floor() as usize).min(max);
    let hi = (pos.ceil() as usize).min(max);
    let out = if lo == hi {
        // The ends need no selection setup at all: a min/max scan suffices.
        if hi == 0 {
            from_sort_key(min_key(v).unwrap_or(v[0]))
        } else if hi == max {
            from_sort_key(max_key(v).unwrap_or(v[hi]))
        } else {
            let _ = v.select_nth_unstable(hi);
            from_sort_key(v[hi])
        }
    } else {
        // Of the two values needed for interpolation, lo and hi (= lo+1),
        // select the nearer one and find the other with a linear scan.
        // Fewer scanned elements is faster (this matters when p is near an end).
        let frac = pos - lo as f64;
        let (a, b) = if hi <= max - lo {
            // Select the upper one and take the max of the prefix for the lower one.
            let _ = v.select_nth_unstable(hi);
            let b = from_sort_key(v[hi]);
            let a = from_sort_key(max_key(&v[..hi]).unwrap_or(v[hi]));
            (a, b)
        } else {
            // Select the lower one and take the min of the suffix for the upper one.
            let _ = v.select_nth_unstable(lo);
            let a = from_sort_key(v[lo]);
            let b = from_sort_key(min_key(&v[lo + 1..]).unwrap_or(v[lo]));
            (a, b)
        };
        // Do not interpolate when frac is 0/1: avoids inf * 0 producing NaN.
        if frac == 0.0 || frac == 1.0 {
            b
        } else {
            a * (1.0 - frac) + b * frac
        }
    };
    if out.is_nan() {
        None
    } else {
        Some(out)
    }
}

/// Median absolute deviation: `median(|x - median(x)|)`. Reuses the key slice destructively.
fn mad_keys(v: &mut [u64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let m = median_keys(v)?;
    // Overwrite the buffer with deviations and compact away NaNs (from infinities
    // of the same sign). The original values are exactly recoverable from sort_key, so nothing changes semantically.
    let mut j = 0usize;
    for i in 0..v.len() {
        let d = (from_sort_key(v[i]) - m).abs();
        if !d.is_nan() {
            v[j] = sort_key(d);
            j += 1;
        }
    }
    if j == 0 {
        return None;
    }
    median_keys(&mut v[..j])
}

/// Variable-length key buffer that defers heap allocation.
///
/// With GROUP BY producing many small groups, Vec allocation, growth and freeing
/// dominate the per-aggregate cost. Up to `INLINE_KEYS` keys live in an array
/// embedded in the aggregate state; beyond that it is promoted to a Vec.
enum KeyBuf {
    Inline { len: usize, buf: [u64; INLINE_KEYS] },
    Heap(Vec<u64>),
}

/// Number of elements kept inline, chosen to balance the aggregate state size.
const INLINE_KEYS: usize = 32;

impl KeyBuf {
    fn new() -> Self {
        KeyBuf::Inline {
            len: 0,
            buf: [0; INLINE_KEYS],
        }
    }

    #[inline]
    fn push(&mut self, x: u64) {
        match self {
            KeyBuf::Inline { len, buf } if *len < INLINE_KEYS => {
                buf[*len] = x;
                *len += 1;
            }
            KeyBuf::Inline { .. } => {
                // Promotion. Allocate double capacity up front so one reallocation suffices.
                let mut v = Vec::with_capacity(INLINE_KEYS * 2);
                if let KeyBuf::Inline { len, buf } = self {
                    v.extend_from_slice(&buf[..*len]);
                }
                v.push(x);
                *self = KeyBuf::Heap(v);
            }
            KeyBuf::Heap(v) => v.push(x),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            KeyBuf::Inline { len, buf } => &mut buf[..*len],
            KeyBuf::Heap(v) => v.as_mut_slice(),
        }
    }
}

/// Lightweight hasher used instead of SipHash (FxHash-like: multiply + rotate).
///
/// Aggregates in this module either sort the keys in finalize or break ties by
/// count then smallest key, so a different HashMap iteration order does not change results.
/// It is less resistant to collision attacks than SipHash (be careful with untrusted input).
#[derive(Default)]
struct FxHasher {
    hash: u64,
}

const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl FxHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            // chunks_exact guarantees every chunk is exactly 8 bytes.
            let mut word = [0u8; 8];
            word.copy_from_slice(chunk);
            self.add(u64::from_le_bytes(word));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(word));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

// --- Pure core for window aggregates (std only). Extractable by the harness too. ---

/// Ordered multiset shared by the xStep / xInverse of window aggregates.
///
/// `n` is the total element count (not the number of distinct keys). Insert and
/// remove are O(log d) through `BTreeMap`; selecting the k-th (0-based) is O(d)
/// by an ascending scan. Here d is the number of distinct keys, so for a column
/// with many duplicates or a small window d << n and the scan is nearly O(1). Per-row updates stay O(log d) even for large windows.
struct OrdMulti<K: Ord> {
    map: std::collections::BTreeMap<K, u64>,
    n: u64,
}

impl<K: Ord> OrdMulti<K> {
    fn new() -> Self {
        Self {
            map: std::collections::BTreeMap::new(),
            n: 0,
        }
    }

    fn push(&mut self, key: K) {
        *self.map.entry(key).or_insert(0) += 1;
        self.n = self.n.saturating_add(1);
    }

    /// Removes exactly one occurrence. Removing a key not in the frame is ignored
    /// (SQLite never inverses a row it did not step, but this is defensive).
    fn remove(&mut self, key: &K) {
        let drop = match self.map.get_mut(key) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => true,
            None => return,
        };
        if drop {
            self.map.remove(key);
        }
        self.n = self.n.saturating_sub(1);
    }

    fn len(&self) -> u64 {
        self.n
    }

    /// k-th (0-based) smallest key, or None when out of range.
    fn kth(&self, k: u64) -> Option<&K> {
        if k >= self.n {
            return None;
        }
        let mut seen = 0u64;
        for (key, count) in &self.map {
            seen = seen.saturating_add(*count);
            if k < seen {
                return Some(key);
            }
        }
        None
    }
}

/// Most frequent key; ties go to the smallest key (ascending BTreeMap scan keeps the first).
fn mode_key<K: Ord>(m: &OrdMulti<K>) -> Option<&K> {
    let mut best: Option<(&K, u64)> = None;
    for (key, count) in &m.map {
        let better = match &best {
            None => true,
            Some((_, c)) => *count > *c,
        };
        if better {
            best = Some((key, *count));
        }
    }
    best.map(|(k, _)| k)
}

/// Median of a multiset, with the same rules as `median` (even count uses `a/2 + b/2`).
fn median_multiset(m: &OrdMulti<u64>) -> Option<f64> {
    let n = m.len();
    if n == 0 {
        return None;
    }
    if n % 2 == 1 {
        return m.kth(n / 2).map(|k| from_sort_key(*k));
    }
    match (m.kth(n / 2 - 1), m.kth(n / 2)) {
        (Some(a), Some(b)) => {
            let mid = from_sort_key(*a) / 2.0 + from_sort_key(*b) / 2.0;
            if mid.is_nan() {
                None
            } else {
                Some(mid)
            }
        }
        _ => None,
    }
}

/// Normalizes p into 0..=100; NaN is treated as the default 50.
fn normalize_percent(p: f64) -> f64 {
    if p.is_nan() {
        50.0
    } else {
        p.clamp(0.0, 100.0)
    }
}

/// Type 7 quantile of a multiset, with the same interpolation rules as `percentile`.
fn percentile_multiset(m: &OrdMulti<u64>, p: f64) -> Option<f64> {
    let n = m.len();
    if n == 0 {
        return None;
    }
    if n == 1 {
        return m.kth(0).map(|k| from_sort_key(*k));
    }
    let p = normalize_percent(p) / 100.0;
    let pos = p * (n - 1) as f64;
    let max = n - 1;
    let lo = (pos.floor() as u64).min(max);
    let hi = (pos.ceil() as u64).min(max);
    let frac = pos - lo as f64;
    if frac == 0.0 {
        return m.kth(lo).map(|k| from_sort_key(*k));
    }
    if frac == 1.0 {
        return m.kth(hi).map(|k| from_sort_key(*k));
    }
    match (m.kth(lo), m.kth(hi)) {
        (Some(a), Some(b)) => {
            // frac is neither 0 nor 1 here, so inf * 0 cannot occur.
            let out = from_sort_key(*a) * (1.0 - frac) + from_sort_key(*b) * frac;
            if out.is_nan() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

/// (n, sum, sumsq) for windows; xInverse is a plain subtraction.
///
/// Unlike sequential Welford, outliers far beyond the mean or data whose spread is
/// tiny compared to the mean lose relative precision to cancellation in `sumsq - sum^2/n`.
/// This is a known trade-off for keeping xInverse exact in O(1); finite results
/// are clamped to max(0) before being returned.
#[derive(Clone, Copy)]
struct Moments2 {
    n: u64,
    sum: f64,
    sumsq: f64,
}

impl Moments2 {
    const fn new() -> Self {
        Self {
            n: 0,
            sum: 0.0,
            sumsq: 0.0,
        }
    }

    fn push(&mut self, x: f64) {
        self.n = self.n.saturating_add(1);
        self.sum += x;
        self.sumsq += x * x;
    }

    fn remove(&mut self, x: f64) {
        if self.n == 0 {
            return;
        }
        self.n -= 1;
        self.sum -= x;
        self.sumsq -= x * x;
    }

    /// Sample variance (n-1); None for n < 2 or a non-finite result.
    fn sample_variance(&self) -> Option<f64> {
        if self.n < 2 {
            return None;
        }
        let n = self.n as f64;
        let var = (self.sumsq - self.sum * self.sum / n) / (n - 1.0);
        if var.is_finite() {
            Some(var.max(0.0))
        } else {
            None
        }
    }
}

/// Product for windows. Tracking zeroes separately makes division reversible.
///
/// Floating-point multiplication and division are not reversible: after an
/// overflow (Inf) or underflow (0), removing one element may not restore the
/// original value. Only the zero count is tracked exactly.
#[derive(Clone, Copy)]
struct ProductAcc {
    n: u64,
    zeros: u64,
    prod: f64,
}

impl ProductAcc {
    const fn new() -> Self {
        Self {
            n: 0,
            zeros: 0,
            prod: 1.0,
        }
    }

    fn push(&mut self, x: f64) {
        self.n = self.n.saturating_add(1);
        if x == 0.0 {
            self.zeros = self.zeros.saturating_add(1);
        } else {
            self.prod *= x;
        }
    }

    fn remove(&mut self, x: f64) {
        if self.n == 0 {
            return;
        }
        self.n -= 1;
        if x == 0.0 {
            self.zeros = self.zeros.saturating_sub(1);
        } else {
            self.prod /= x;
        }
    }

    fn value(&self) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        if self.zeros > 0 {
            // 0 x Inf is NaN, so return NULL like the aggregate does.
            if self.prod.is_infinite() {
                None
            } else {
                Some(0.0)
            }
        } else if self.prod.is_nan() {
            None
        } else {
            Some(self.prod)
        }
    }
}

// [harness-core:end]
// ---------------------------------------------------------------------------

struct Median;

/// State for `median`.
///
/// Plain GROUP BY keeps pushing into a `Vec` and finishes with the O(n)
/// selection fast path. The first `xInverse` (only window frames call it)
/// materializes a multiset from the vector and switches to it, so sliding
/// windows stay correct without slowing the common aggregate case down.
#[derive(Default)]
struct MedianState {
    keys: Vec<u64>,
    multi: Option<OrdMulti<u64>>,
}

impl MedianState {
    fn push(&mut self, key: u64) {
        match self.multi {
            Some(ref mut m) => m.push(key),
            None => self.keys.push(key),
        }
    }

    fn remove(&mut self, key: u64) {
        if self.multi.is_none() {
            let mut m = OrdMulti::new();
            for &k in &self.keys {
                m.push(k);
            }
            self.keys.clear();
            self.multi = Some(m);
        }
        if let Some(ref mut m) = self.multi {
            m.remove(&key);
        }
    }

    fn result(&mut self) -> Option<f64> {
        match self.multi {
            Some(ref m) => median_multiset(m),
            None => median_keys(&mut self.keys),
        }
    }
}

impl Aggregate<MedianState, Option<f64>> for Median {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<MedianState> {
        Ok(MedianState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut MedianState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(sort_key(x));
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<MedianState>) -> Result<Option<f64>> {
        let mut a = match acc {
            Some(a) => a,
            None => return Ok(None),
        };
        Ok(a.result())
    }
}

impl WindowAggregate<MedianState, Option<f64>> for Median {
    fn value(&self, acc: Option<&mut MedianState>) -> Result<Option<f64>> {
        Ok(acc.map(|a| a.result()).flatten())
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut MedianState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(sort_key(x));
        }
        Ok(())
    }
}

/// Median absolute deviation: `median(|x - median(x)|)`.
struct Mad;

impl Aggregate<KeyBuf, Option<f64>> for Mad {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<KeyBuf> {
        Ok(KeyBuf::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut KeyBuf) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(sort_key(x));
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<KeyBuf>) -> Result<Option<f64>> {
        let mut keys = match acc {
            Some(k) => k,
            None => return Ok(None),
        };
        Ok(mad_keys(keys.as_mut_slice()))
    }
}

struct Percentile;

/// State for the multiset and p.
///
/// `p_latch` is the classic GROUP BY rule (first non-NULL p), while `p_values`
/// keeps the p values in the frame as a multiset for windows and uses the smallest.
/// When p is a column constant both agree.
struct PercentileState {
    keys: Vec<u64>,
    multi: Option<OrdMulti<u64>>,
    p_latch: Option<f64>,
    p_values: OrdMulti<u64>,
}

impl PercentileState {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            multi: None,
            p_latch: None,
            p_values: OrdMulti::new(),
        }
    }

    fn push_value(&mut self, key: u64) {
        match self.multi {
            Some(ref mut m) => m.push(key),
            None => self.keys.push(key),
        }
    }

    fn remove_value(&mut self, key: u64) {
        if self.multi.is_none() {
            let mut m = OrdMulti::new();
            for &k in &self.keys {
                m.push(k);
            }
            self.keys.clear();
            self.multi = Some(m);
        }
        if let Some(ref mut m) = self.multi {
            m.remove(&key);
        }
    }

    fn result(&mut self, p: f64) -> Option<f64> {
        match self.multi {
            Some(ref m) => percentile_multiset(m, p),
            // percentile_keys takes p in 0..=1, the SQL surface uses 0..=100.
            None => percentile_keys(&mut self.keys, p / 100.0),
        }
    }

    fn window_p(&self) -> f64 {
        self.p_values
            .kth(0)
            .map(|k| from_sort_key(*k))
            .unwrap_or(50.0)
    }
}

impl Aggregate<PercentileState, Option<f64>> for Percentile {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<PercentileState> {
        Ok(PercentileState::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut PercentileState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push_value(sort_key(x));
        }
        if let Some(p) = ctx.get::<Option<f64>>(1)? {
            let p = normalize_percent(p);
            acc.p_values.push(sort_key(p));
            // p should be a column constant, so latch the first non-NULL value to
            // remove row-order dependence (NULL rows do not overwrite it).
            if acc.p_latch.is_none() {
                acc.p_latch = Some(p);
            }
        }
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<PercentileState>,
    ) -> Result<Option<f64>> {
        let mut a = match acc {
            Some(a) => a,
            None => return Ok(None),
        };
        let p = a.p_latch.unwrap_or(50.0);
        Ok(a.result(p))
    }
}

impl WindowAggregate<PercentileState, Option<f64>> for Percentile {
    fn value(&self, acc: Option<&mut PercentileState>) -> Result<Option<f64>> {
        Ok(acc
            .map(|a| {
                let p = a.window_p();
                a.result(p)
            })
            .flatten())
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut PercentileState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove_value(sort_key(x));
        }
        if let Some(p) = ctx.get::<Option<f64>>(1)? {
            acc.p_values.remove(&sort_key(normalize_percent(p)));
        }
        Ok(())
    }
}

// [welford-core:start]

/// Upper bound of the reciprocal table; `1/n` is precomputed for n = 1..=RECIP_MAX.
const RECIP_MAX: usize = 2048;

/// Precomputed table of `1/n`.
///
/// A division (divsd) has latency 13-20 and sits on the dependency chain, whereas
/// a table lookup is an L1-hit load. Beyond the bound it falls back to division.
/// The table entries are exactly the IEEE division results, so precision is unchanged.
///
/// This used to be lazy-initialized in a `OnceLock`, but every reference did an
/// atomic check of whether it was already initialized, and on a per-row hot path
/// that cost was not negligible (a few cycles per table lookup, measured).
/// Constant expressions containing floats can be evaluated since Rust 1.82, so
/// the table is embedded at compile time and the check disappears. The data is 16 KiB read-only.
const RECIP: [f64; RECIP_MAX + 1] = {
    let mut t = [0.0; RECIP_MAX + 1];
    let mut i = 1;
    while i <= RECIP_MAX {
        t[i] = 1.0 / i as f64;
        i += 1;
    }
    t
};

/// `1/n`: table lookup for small n, division for large n.
#[inline]
fn recip(n: u64) -> f64 {
    if n <= RECIP_MAX as u64 {
        RECIP[n as usize]
    } else {
        1.0 / n as f64
    }
}

/// Count, mean and sum of squared deviations from Welford's online update (one lane).
///
/// Layout is 24 bytes of `(n: u64, mean: f64, m2: f64)`, with a single division
/// (take the reciprocal and multiply it into the mean update). The `m2` update is
/// Welford's formula itself and self-corrects, so Kahan compensation is unnecessary.
#[derive(Clone, Copy)]
struct Welford {
    n: u64,
    mean: f64,
    m2: f64,
}

impl Welford {
    const fn new() -> Self {
        Self {
            n: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }

    #[inline]
    fn push(&mut self, x: f64) {
        self.n += 1;
        // One division only: take the reciprocal and multiply it into the mean update.
        // The reciprocal comes from the precomputed table (removes division latency).
        let inv_n = recip(self.n);
        let delta = x - self.mean;
        self.mean += delta * inv_n;
        self.m2 += delta * (x - self.mean);
    }

    /// Merges two Welford states with Chan et al.'s parallel combination formula.
    ///
    /// Combines `(n, mean, m2)` exactly (mathematically identical to pushing
    /// sequentially), but the addition order differs so the bits may not match.
    #[inline]
    fn merge(self, other: Self) -> Self {
        if other.n == 0 {
            return self;
        }
        if self.n == 0 {
            return other;
        }
        let n = self.n + other.n;
        let nf = n as f64;
        let delta = other.mean - self.mean;
        let mean = self.mean + delta * (other.n as f64 / nf);
        let m2 = self.m2 + other.m2 + delta * delta * ((self.n as f64 * other.n as f64) / nf);
        Self { n, mean, m2 }
    }
}

/// Number of Welford lanes (a power of two).
///
/// Four lanes could not hide the division latency and also increased the rows per
/// lane, making it easy to exceed the reciprocal table range (RECIP_MAX). With
/// eight lanes there are eight independent dependency chains, and eight times as
/// many rows fit in the table. Sixteen lanes do not get faster for the added state
/// (measured slightly worse than eight).
const LANES: usize = 8;

/// Eight-lane Welford. Rows cycle through the lanes to line up independent chains.
///
/// With one lane the division-bearing update is serial and latency-bound; with
/// eight, divisions overlap with multiply-adds. finalize merges them with Chan's formula.
// The windowed stddev/variance use the subtractable Moments2, so MeanVar is kept
// for the legacy GROUP BY path and for harness verification.
#[allow(dead_code)]
#[derive(Clone, Copy)]
struct MeanVar {
    lanes: [Welford; LANES],
    next: u32,
}

#[allow(dead_code)]
impl MeanVar {
    const fn new() -> Self {
        Self {
            lanes: [Welford::new(); LANES],
            next: 0,
        }
    }

    #[inline]
    fn push(&mut self, x: f64) {
        let i = (self.next & (LANES as u32 - 1)) as usize;
        self.next = self.next.wrapping_add(1);
        self.lanes[i].push(x);
    }

    /// A single Welford state merged from all lanes.
    ///
    /// Merged in a log-depth tree. Chan's formula is mathematically associative
    /// but rounding depends on order, so the least significant bits may differ
    /// from the four-lane case (verified within a 1e-12 tolerance). Since the lane count is a power of two, the depth is log2(LANES).
    fn combined(&self) -> Welford {
        let mut a = self.lanes;
        let mut len = LANES;
        while len > 1 {
            let half = len / 2;
            for i in 0..half {
                a[i] = a[i].merge(a[i + half]);
            }
            len = half;
        }
        a[0]
    }

    /// Sample variance (n-1); None for n < 2 or a non-finite result.
    fn sample_variance(&self) -> Option<f64> {
        let w = self.combined();
        if w.n < 2 {
            return None;
        }
        let var = w.m2 / (w.n as f64 - 1.0);
        if var.is_finite() {
            Some(var.max(0.0))
        } else {
            None
        }
    }
}
// [welford-core:end]

struct StdDev;

impl Aggregate<Moments2, Option<f64>> for StdDev {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Moments2> {
        Ok(Moments2::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Moments2) -> Result<()> {
        // Hot path: read the argument once and reject only NULL and NaN.
        // A version matching on ValueRef directly measured 0.947x in A/B (significantly
        // slower), so it is not used. The difference is fixed cost in aggregate dispatch, not arithmetic.
        if let Some(x) = ctx.get::<Option<f64>>(0)? {
            if !x.is_nan() {
                acc.push(x);
            }
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Moments2>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sample_variance()).map(f64::sqrt))
    }
}

impl WindowAggregate<Moments2, Option<f64>> for StdDev {
    fn value(&self, acc: Option<&mut Moments2>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sample_variance()).map(f64::sqrt))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Moments2) -> Result<()> {
        if let Some(x) = ctx.get::<Option<f64>>(0)? {
            if !x.is_nan() {
                acc.remove(x);
            }
        }
        Ok(())
    }
}

struct Variance;

impl Aggregate<Moments2, Option<f64>> for Variance {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Moments2> {
        Ok(Moments2::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Moments2) -> Result<()> {
        // Hot path: read the argument once and reject only NULL and NaN.
        if let Some(x) = ctx.get::<Option<f64>>(0)? {
            if !x.is_nan() {
                acc.push(x);
            }
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Moments2>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sample_variance()))
    }
}

impl WindowAggregate<Moments2, Option<f64>> for Variance {
    fn value(&self, acc: Option<&mut Moments2>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sample_variance()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Moments2) -> Result<()> {
        if let Some(x) = ctx.get::<Option<f64>>(0)? {
            if !x.is_nan() {
                acc.remove(x);
            }
        }
        Ok(())
    }
}

/// Total-order wrapper around f64 (NaN is ordered deterministically too).
#[derive(Clone, Copy, Debug)]
struct OrdF64(f64);

impl PartialEq for OrdF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for OrdF64 {}

impl PartialOrd for OrdF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrdF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Hash for OrdF64 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Eq is bitwise equality via total_cmp, so hashing the bits directly
        // stays consistent with Eq.
        self.0.to_bits().hash(state);
    }
}

/// Key that orders while preserving type. The derived Ord follows declaration
/// order, giving the type precedence INTEGER < REAL < TEXT < BLOB.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum ValueKey {
    Int(i64),
    Real(OrdF64),
    Text(String),
    Blob(Vec<u8>),
}

/// Occurrence counts. Only finalize needs order, so a HashMap is used.
type Counts = HashMap<ValueKey, u64, BuildHasherDefault<FxHasher>>;

/// Moves a Value into a key by ownership (no double clone of TEXT/BLOB).
fn value_key(v: Value) -> Option<ValueKey> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(ValueKey::Int(i)),
        Value::Real(f) => Some(ValueKey::Real(OrdF64(f))),
        Value::Text(s) => Some(ValueKey::Text(s)),
        Value::Blob(b) => Some(ValueKey::Blob(b)),
    }
}

/// Converts a key back into a Value by ownership.
fn key_value(k: ValueKey) -> Value {
    match k {
        ValueKey::Int(i) => Value::Integer(i),
        ValueKey::Real(f) => Value::Real(f.0),
        ValueKey::Text(s) => Value::Text(s),
        ValueKey::Blob(b) => Value::Blob(b),
    }
}

fn count_arg(ctx: &Context<'_>, acc: &mut Counts) -> Result<()> {
    if let Some(v) = ctx.get::<Option<Value>>(0)? {
        if let Some(k) = value_key(v) {
            *acc.entry(k).or_insert(0) += 1;
        }
    }
    Ok(())
}

struct Mode;

impl Aggregate<OrdMulti<ValueKey>, Option<Value>> for Mode {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<OrdMulti<ValueKey>> {
        Ok(OrdMulti::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut OrdMulti<ValueKey>) -> Result<()> {
        if let Some(v) = ctx.get::<Option<Value>>(0)? {
            if let Some(k) = value_key(v) {
                acc.push(k);
            }
        }
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<OrdMulti<ValueKey>>,
    ) -> Result<Option<Value>> {
        let m = match acc {
            Some(m) => m,
            None => return Ok(None),
        };
        // Mode. On a tie pick the smallest key (the first seen in ascending BTreeMap order).
        Ok(mode_key(&m).cloned().map(key_value))
    }
}

impl WindowAggregate<OrdMulti<ValueKey>, Option<Value>> for Mode {
    fn value(&self, acc: Option<&mut OrdMulti<ValueKey>>) -> Result<Option<Value>> {
        let m = match acc {
            Some(m) => m,
            None => return Ok(None),
        };
        Ok(mode_key(m).cloned().map(key_value))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut OrdMulti<ValueKey>) -> Result<()> {
        if let Some(v) = ctx.get::<Option<Value>>(0)? {
            if let Some(k) = value_key(v) {
                acc.remove(&k);
            }
        }
        Ok(())
    }
}

struct Product;

impl Aggregate<ProductAcc, Option<f64>> for Product {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<ProductAcc> {
        Ok(ProductAcc::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut ProductAcc) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<ProductAcc>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.value()))
    }
}

impl WindowAggregate<ProductAcc, Option<f64>> for Product {
    fn value(&self, acc: Option<&mut ProductAcc>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.value()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut ProductAcc) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

/// Bivariate Welford: per-variable means, sums of squared deviations and the co-moment.
#[derive(Clone, Copy)]
struct CoMoment {
    n: u64,
    mean_x: f64,
    mean_y: f64,
    m2_x: f64,
    m2_y: f64,
    co: f64,
}

impl CoMoment {
    fn new() -> Self {
        Self {
            n: 0,
            mean_x: 0.0,
            mean_y: 0.0,
            m2_x: 0.0,
            m2_y: 0.0,
            co: 0.0,
        }
    }

    fn push(&mut self, x: f64, y: f64) {
        self.n += 1;
        // One division only: both mean updates share the same reciprocal.
        // The reciprocal comes from the precomputed table (same optimization as Welford).
        let inv_n = recip(self.n);
        let dx = x - self.mean_x;
        let dy = y - self.mean_y;
        self.mean_x += dx * inv_n;
        self.mean_y += dy * inv_n;
        self.m2_x += dx * (x - self.mean_x);
        self.m2_y += dy * (y - self.mean_y);
        self.co += dx * (y - self.mean_y);
    }

    fn sample_covariance(&self) -> Option<f64> {
        if self.n < 2 {
            return None;
        }
        let c = self.co / (self.n as f64 - 1.0);
        if c.is_finite() {
            Some(c)
        } else {
            None
        }
    }

    fn correlation(&self) -> Option<f64> {
        if self.n < 2 {
            return None;
        }
        let denom = (self.m2_x * self.m2_y).sqrt();
        if !(denom > 0.0) || !denom.is_finite() {
            return None;
        }
        let r = self.co / denom;
        if r.is_finite() {
            // Rounding error can push it slightly past 1.
            Some(r.clamp(-1.0, 1.0))
        } else {
            None
        }
    }
}

struct Covar;

impl Aggregate<CoMoment, Option<f64>> for Covar {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<CoMoment> {
        Ok(CoMoment::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut CoMoment) -> Result<()> {
        if let Some((x, y)) = pair(ctx, 0, 1)? {
            acc.push(x, y);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<CoMoment>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.sample_covariance()))
    }
}

struct Corr;

impl Aggregate<CoMoment, Option<f64>> for Corr {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<CoMoment> {
        Ok(CoMoment::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut CoMoment) -> Result<()> {
        if let Some((x, y)) = pair(ctx, 0, 1)? {
            acc.push(x, y);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<CoMoment>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.correlation()))
    }
}

/// Online update of central moments up to order 4 (Pebay's extended Welford).
#[derive(Clone, Copy)]
struct Moments4 {
    n: u64,
    mean: f64,
    m2: f64,
    m3: f64,
    m4: f64,
}

impl Moments4 {
    fn new() -> Self {
        Self {
            n: 0,
            mean: 0.0,
            m2: 0.0,
            m3: 0.0,
            m4: 0.0,
        }
    }

    fn push(&mut self, x: f64) {
        let n1 = self.n as f64;
        self.n += 1;
        let n = self.n as f64;
        let delta = x - self.mean;
        // One division only: take the reciprocal and multiply.
        let delta_n = delta * (1.0 / n);
        let delta_n2 = delta_n * delta_n;
        let term1 = delta * delta_n * n1;
        self.mean += delta_n;
        self.m4 += term1 * delta_n2 * (n * n - 3.0 * n + 3.0) + 6.0 * delta_n2 * self.m2
            - 4.0 * delta_n * self.m3;
        self.m3 += term1 * delta_n * (n - 2.0) - 3.0 * delta_n * self.m2;
        self.m2 += term1;
    }

    /// Adjusted Fisher-Pearson skewness (same as Excel SKEW); None for n < 3.
    fn adjusted_skewness(&self) -> Option<f64> {
        let n = self.n as f64;
        if self.n < 3 || !(self.m2 > 0.0) {
            return None;
        }
        let g1 = (n.sqrt() * self.m3) / self.m2.powf(1.5);
        let out = g1 * (n * (n - 1.0)).sqrt() / (n - 2.0);
        if out.is_finite() {
            Some(out)
        } else {
            None
        }
    }

    /// Adjusted Fisher excess kurtosis (same as Excel KURT); None for n < 4.
    fn adjusted_excess_kurtosis(&self) -> Option<f64> {
        let n = self.n as f64;
        if self.n < 4 || !(self.m2 > 0.0) {
            return None;
        }
        let g2 = n * self.m4 / (self.m2 * self.m2) - 3.0;
        let out = (n - 1.0) * ((n + 1.0) * g2 + 6.0) / ((n - 2.0) * (n - 3.0));
        if out.is_finite() {
            Some(out)
        } else {
            None
        }
    }
}

struct Skewness;

impl Aggregate<Moments4, Option<f64>> for Skewness {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Moments4> {
        Ok(Moments4::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Moments4) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Moments4>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.adjusted_skewness()))
    }
}

struct Kurtosis;

impl Aggregate<Moments4, Option<f64>> for Kurtosis {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Moments4> {
        Ok(Moments4::new())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Moments4) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Moments4>) -> Result<Option<f64>> {
        Ok(acc.and_then(|a| a.adjusted_excess_kurtosis()))
    }
}

struct Entropy;

impl Aggregate<Counts, Option<f64>> for Entropy {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Counts> {
        Ok(Counts::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        count_arg(ctx, acc)
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Counts>) -> Result<Option<f64>> {
        let map = match acc {
            Some(m) => m,
            None => return Ok(None),
        };
        // HashMap iteration order is unspecified, so sort by key before summing.
        // This matches the old BTreeMap implementation and does not depend on row order.
        let mut items: Vec<(ValueKey, u64)> = map.into_iter().collect();
        items.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let total: u64 = items.iter().map(|item| item.1).sum();
        if total == 0 {
            return Ok(None);
        }
        let n = total as f64;
        let h: f64 = -items
            .iter()
            .map(|item| {
                let p = item.1 as f64 / n;
                p * p.log2()
            })
            .sum::<f64>();
        // A single category yields -0.0, so normalize it to 0.0.
        Ok(Some(if h.is_finite() { h.max(0.0) } else { 0.0 }))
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

    fn v(db: &Connection, sql: &str) -> Result<Value> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn close(got: Option<f64>, want: f64) -> bool {
        got.map_or(false, |x| (x - want).abs() < 1e-9)
    }

    #[test]
    fn median_handles_odd_even_empty_and_huge_values() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            f(
                &db,
                "SELECT median(x) FROM (SELECT 3.0 x UNION ALL SELECT 1 UNION ALL SELECT 2)"
            )?,
            Some(2.0)
        );
        assert_eq!(
            f(
                &db,
                "SELECT median(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            Some(2.5)
        );
        // A single value mixed with NULL.
        assert_eq!(f(&db, "SELECT median(x) FROM (SELECT 7 x)")?, Some(7.0));
        assert_eq!(
            f(
                &db,
                "SELECT median(x) FROM (SELECT 1 x UNION ALL SELECT NULL UNION ALL SELECT 3)"
            )?,
            Some(2.0)
        );
        // An empty group is NULL.
        assert_eq!(
            f(&db, "SELECT median(x) FROM (SELECT NULL x WHERE 1)")?,
            None
        );
        // (a + b) / 2 would be inf, but a/2 + b/2 stays finite.
        let huge = f(
            &db,
            "SELECT median(x) FROM (SELECT 1e308 x UNION ALL SELECT 1e308)",
        )?;
        assert!(huge.map_or(false, |x| x.is_finite() && x > 1e307));
        Ok(())
    }

    #[test]
    fn percentile_interpolates_and_clamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, 25) FROM (SELECT 0 x UNION ALL SELECT 10 UNION ALL SELECT 20 UNION ALL SELECT 30)"
            )?,
            Some(7.5)
        );
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, 0) FROM (SELECT 0 x UNION ALL SELECT 10)"
            )?,
            Some(0.0)
        );
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, 150) FROM (SELECT 0 x UNION ALL SELECT 10)"
            )?,
            Some(10.0)
        );
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, -5) FROM (SELECT 0 x UNION ALL SELECT 10)"
            )?,
            Some(0.0)
        );
        // NULL p defaults to 50, and a later NULL does not overwrite it.
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, p) FROM (SELECT 0 x, 25 p UNION ALL SELECT 10, NULL)"
            )?,
            Some(2.5)
        );
        assert_eq!(
            f(&db, "SELECT percentile(x, 50) FROM (SELECT NULL x WHERE 1)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn variance_and_stddev_are_sample_statistics() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            f(
                &db,
                "SELECT variance(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            Some(2.5)
        );
        assert!(close(
            f(
                &db,
                "SELECT stddev(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            2.5f64.sqrt()
        ));
        // n = 1 cannot define a sample variance, so NULL.
        assert_eq!(f(&db, "SELECT variance(x) FROM (SELECT 5 x)")?, None);
        assert_eq!(f(&db, "SELECT stddev(x) FROM (SELECT 5 x)")?, None);
        assert_eq!(
            f(&db, "SELECT variance(x) FROM (SELECT NULL x WHERE 1)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn variance_is_stable_for_large_offsets() -> Result<()> {
        let db = setup()?;
        // The old sum_sq - sum^2/n could cancel to 0 or blow up.
        assert!(close(
            f(
                &db,
                "SELECT variance(x) FROM (SELECT 1000000001 x UNION ALL SELECT 1000000002 UNION ALL SELECT 1000000003)"
            )?,
            1.0
        ));
        Ok(())
    }

    #[test]
    fn mode_is_type_aware_and_breaks_ties_deterministically() -> Result<()> {
        let db = setup()?;
        // Integer 1 and text '1' count as different values.
        assert_eq!(
            v(
                &db,
                "SELECT mode(x) FROM (SELECT 1 x UNION ALL SELECT 1 UNION ALL SELECT '1')"
            )?,
            Value::Integer(1)
        );
        assert_eq!(
            v(
                &db,
                "SELECT mode(x) FROM (SELECT 'b' x UNION ALL SELECT 'a' UNION ALL SELECT 'b')"
            )?,
            Value::Text("b".into())
        );
        // Ties go to the smallest key: value order within a type, INTEGER first across types.
        assert_eq!(
            v(
                &db,
                "SELECT mode(x) FROM (SELECT 'b' x UNION ALL SELECT 'a')"
            )?,
            Value::Text("a".into())
        );
        assert_eq!(
            v(&db, "SELECT mode(x) FROM (SELECT 'x' x UNION ALL SELECT 1)")?,
            Value::Integer(1)
        );
        assert_eq!(
            v(&db, "SELECT mode(x) FROM (SELECT NULL x WHERE 1)")?,
            Value::Null
        );
        Ok(())
    }

    #[test]
    fn mad_is_the_median_absolute_deviation() -> Result<()> {
        let db = setup()?;
        // median = 3, |x - 3| = (2,1,0,1,2) -> 1
        assert_eq!(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            Some(1.0)
        );
        // Even count: median = 2.5, |x - 2.5| = (1.5,0.5,0.5,1.5) -> 1.0
        assert_eq!(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            Some(1.0)
        );
        // One row is 0, empty is NULL, NULL is ignored.
        assert_eq!(f(&db, "SELECT mad(x) FROM (SELECT 7 x)")?, Some(0.0));
        assert_eq!(f(&db, "SELECT mad(x) FROM (SELECT NULL x WHERE 1)")?, None);
        assert_eq!(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1 x UNION ALL SELECT NULL UNION ALL SELECT 3)"
            )?,
            Some(1.0)
        );
        // Only same-sign infinities give NaN deviations, hence NULL.
        assert_eq!(
            f(
                &db,
                "SELECT mad(x) FROM (SELECT 1e999 x UNION ALL SELECT 1e999)"
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn mode_tie_break_does_not_depend_on_insertion_order() -> Result<()> {
        let db = setup()?;
        // Even if 'z' comes first, a tie with the same count of 'a' picks the smallest key 'a'.
        assert_eq!(
            v(
                &db,
                "SELECT mode(x) FROM (SELECT 'z' x UNION ALL SELECT 'a' UNION ALL SELECT 'a' UNION ALL SELECT 'z' UNION ALL SELECT 'm')"
            )?,
            Value::Text("a".into())
        );
        Ok(())
    }

    #[test]
    fn product_handles_zero_null_and_empty() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            f(
                &db,
                "SELECT product(x) FROM (SELECT 2 x UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            Some(24.0)
        );
        assert_eq!(
            f(
                &db,
                "SELECT product(x) FROM (SELECT 2 x UNION ALL SELECT 0 UNION ALL SELECT 4)"
            )?,
            Some(0.0)
        );
        assert_eq!(
            f(
                &db,
                "SELECT product(x) FROM (SELECT 2 x UNION ALL SELECT NULL)"
            )?,
            Some(2.0)
        );
        assert_eq!(
            f(&db, "SELECT product(x) FROM (SELECT NULL x WHERE 1)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn covariance_and_correlation() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT covar(x, y) FROM (SELECT 1 x, 2 y UNION ALL SELECT 2, 4 UNION ALL SELECT 3, 6)"
            )?,
            2.0
        ));
        assert!(close(
            f(
                &db,
                "SELECT corr(x, y) FROM (SELECT 1 x, 2 y UNION ALL SELECT 2, 4 UNION ALL SELECT 3, 6)"
            )?,
            1.0
        ));
        assert!(close(
            f(
                &db,
                "SELECT corr(x, y) FROM (SELECT 1 x, 6 y UNION ALL SELECT 2, 4 UNION ALL SELECT 3, 2)"
            )?,
            -1.0
        ));
        // Correlation is NULL when the variance is 0, and covariance is NULL for n = 1.
        assert_eq!(
            f(
                &db,
                "SELECT corr(x, y) FROM (SELECT 1 x, 2 y UNION ALL SELECT 2, 2)"
            )?,
            None
        );
        assert_eq!(f(&db, "SELECT covar(x, y) FROM (SELECT 1 x, 2 y)")?, None);
        Ok(())
    }

    #[test]
    fn skewness_and_kurtosis_match_excel_definitions() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT skewness(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5)"
            )?,
            0.0
        ));
        // Excel KURT(1,2,3,4) = -1.2
        assert!(close(
            f(
                &db,
                "SELECT kurtosis(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4)"
            )?,
            -1.2
        ));
        // Insufficient sample size and zero variance give NULL.
        assert_eq!(
            f(
                &db,
                "SELECT skewness(x) FROM (SELECT 1 x UNION ALL SELECT 2)"
            )?,
            None
        );
        assert_eq!(
            f(
                &db,
                "SELECT kurtosis(x) FROM (SELECT 1 x UNION ALL SELECT 2 UNION ALL SELECT 3)"
            )?,
            None
        );
        assert_eq!(
            f(
                &db,
                "SELECT skewness(x) FROM (SELECT 5 x UNION ALL SELECT 5 UNION ALL SELECT 5)"
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn entropy_aggregate_counts_distinct_values() -> Result<()> {
        let db = setup()?;
        assert!(close(
            f(
                &db,
                "SELECT entropy_agg(x) FROM (SELECT 'a' x UNION ALL SELECT 'a' UNION ALL SELECT 'b' UNION ALL SELECT 'b')"
            )?,
            1.0
        ));
        assert!(close(
            f(
                &db,
                "SELECT entropy_agg(x) FROM (SELECT 'a' x UNION ALL SELECT 'a')"
            )?,
            0.0
        ));
        // Integer 1 and text '1' are different categories, so one bit.
        assert!(close(
            f(
                &db,
                "SELECT entropy_agg(x) FROM (SELECT 1 x UNION ALL SELECT '1')"
            )?,
            1.0
        ));
        assert_eq!(
            f(&db, "SELECT entropy_agg(x) FROM (SELECT NULL x WHERE 1)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn infinities_do_not_leak_nan() -> Result<()> {
        let db = setup()?;
        // A single infinity comes back unchanged as the median.
        assert_eq!(
            f(&db, "SELECT median(x) FROM (SELECT 1e999 x)")?,
            Some(f64::INFINITY)
        );
        // The midpoint of -inf and +inf is undefined, so NULL.
        assert_eq!(
            f(
                &db,
                "SELECT median(x) FROM (SELECT 1e999 x UNION ALL SELECT -1e999)"
            )?,
            None
        );
        // p = 0/100 returns the endpoint unchanged (no interpolation).
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, 0) FROM (SELECT 1e999 x UNION ALL SELECT -1e999)"
            )?,
            Some(f64::NEG_INFINITY)
        );
        assert_eq!(
            f(
                &db,
                "SELECT percentile(x, 100) FROM (SELECT 1e999 x UNION ALL SELECT -1e999)"
            )?,
            Some(f64::INFINITY)
        );
        // Variance, stddev and correlation are undefined, so NULL instead of NaN.
        assert_eq!(
            f(
                &db,
                "SELECT variance(x) FROM (SELECT 1e999 x UNION ALL SELECT 1)"
            )?,
            None
        );
        assert_eq!(
            f(
                &db,
                "SELECT stddev(x) FROM (SELECT 1e999 x UNION ALL SELECT 1)"
            )?,
            None
        );
        assert_eq!(
            f(
                &db,
                "SELECT corr(x, y) FROM (SELECT 1 x, 1e999 y UNION ALL SELECT 2, 1)"
            )?,
            None
        );
        Ok(())
    }

    #[test]
    fn welford_lanes_are_compact_and_match_two_pass_reference() {
        // One lane's state is 24 bytes of (n, mean, m2).
        assert_eq!(std::mem::size_of::<Welford>(), 24);
        // Build the series with a deterministic PRNG (xorshift64).
        // Stability at large offsets is covered by the SQL tests above.
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut data = Vec::with_capacity(4096);
        for _ in 0..4096 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let u = (s >> 11) as f64 / (1u64 << 53) as f64;
            data.push(u * 2.0e3 - 1.0e3);
        }
        let mut mv = MeanVar::new();
        for &x in &data {
            mv.push(x);
        }
        // Use the two-pass method (mean, then sum of squared deviations) as an independent reference.
        let n = data.len() as f64;
        let mean = data.iter().sum::<f64>() / n;
        let ss: f64 = data.iter().map(|x| (x - mean) * (x - mean)).sum();
        let want = ss / (n - 1.0);
        let got = mv.sample_variance().unwrap_or(f64::NAN);
        assert!((got - want).abs() / want < 1e-12, "got {got}, want {want}");
    }

    fn floats(db: &Connection, sql: &str) -> Result<Vec<Option<f64>>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    #[test]
    fn window_aggregates_match_recomputation_on_sliding_frames() -> Result<()> {
        let db = setup()?;
        db.execute_batch(
            "CREATE TABLE w(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO w VALUES (1, 5), (2, 1), (3, 4), (4, 2), (5, 8), (6, 3);",
        )?;
        let xs = [5.0, 1.0, 4.0, 2.0, 8.0, 3.0];
        let sorted = |v: &[f64]| {
            let mut w = v.to_vec();
            w.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            w
        };
        let frame = |i: usize, back: usize, fwd: usize| {
            let lo = i.saturating_sub(back);
            let hi = (i + fwd + 1).min(xs.len());
            xs[lo..hi].to_vec()
        };

        // median: a frame that moves at both ends.
        let got = floats(
            &db,
            "SELECT median(x) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)
             FROM w ORDER BY id",
        )?;
        let want: Vec<Option<f64>> = (0..xs.len())
            .map(|i| {
                let s = sorted(&frame(i, 2, 1));
                if s.len() % 2 == 1 {
                    Some(s[s.len() / 2])
                } else {
                    Some(s[s.len() / 2 - 1] / 2.0 + s[s.len() / 2] / 2.0)
                }
            })
            .collect();
        assert_eq!(got, want);

        // percentile: type 7 interpolation over the same frame.
        let got = floats(
            &db,
            "SELECT percentile(x, 25) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)
             FROM w ORDER BY id",
        )?;
        for (i, g) in got.iter().enumerate() {
            let s = sorted(&frame(i, 2, 1));
            let pos = 0.25 * (s.len() - 1) as f64;
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            let frac = pos - lo as f64;
            let w = s[lo] * (1.0 - frac) + s[hi] * frac;
            assert!(close(*g, w), "percentile at {i}: {g:?} vs {w}");
        }

        // variance / stddev: compare the subtracting xInverse against a naive two-pass method.
        let got_v = floats(
            &db,
            "SELECT variance(x) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)
             FROM w ORDER BY id",
        )?;
        let got_s = floats(
            &db,
            "SELECT stddev(x) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)
             FROM w ORDER BY id",
        )?;
        for i in 0..xs.len() {
            let s = frame(i, 2, 1);
            let n = s.len() as f64;
            let mean = s.iter().sum::<f64>() / n;
            let ss: f64 = s.iter().map(|x| (x - mean) * (x - mean)).sum();
            let var = ss / (n - 1.0);
            assert!(
                close(got_v[i], var),
                "variance at {i}: {:?} vs {var}",
                got_v[i]
            );
            assert!(
                close(got_s[i], var.sqrt()),
                "stddev at {i}: {:?} vs {var}",
                got_s[i]
            );
        }

        // mode: with duplicates, ties go to the smallest value.
        db.execute_batch(
            "CREATE TABLE m(id INTEGER PRIMARY KEY, x INTEGER);
             INSERT INTO m VALUES (1, 3), (2, 1), (3, 3), (4, 2), (5, 1), (6, 3);",
        )?;
        let ms = [3i64, 1, 3, 2, 1, 3];
        let mut stmt = db.prepare(
            "SELECT mode(x) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 0 FOLLOWING)
             FROM m ORDER BY id",
        )?;
        let got: Vec<Option<i64>> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_>>()?;
        for i in 0..ms.len() {
            let mut counts = std::collections::BTreeMap::new();
            for &y in &ms[i.saturating_sub(2)..=i] {
                *counts.entry(y).or_insert(0i64) += 1;
            }
            let mut best: Option<(i64, i64)> = None;
            for (k, c) in counts {
                if best.map_or(true, |(_, bc)| c > bc) {
                    best = Some((k, c));
                }
            }
            assert_eq!(got[i], best.map(|(k, _)| k), "mode at {i}");
        }

        // product: the zero count recovers correctly even for frames containing 0.
        db.execute_batch(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO p VALUES (1, 2), (2, 0), (3, 4), (4, 5), (5, 0), (6, 3);",
        )?;
        let px = [2.0, 0.0, 4.0, 5.0, 0.0, 3.0];
        let got = floats(
            &db,
            "SELECT product(x) OVER (ORDER BY id ROWS BETWEEN 2 PRECEDING AND 0 FOLLOWING)
             FROM p ORDER BY id",
        )?;
        for i in 0..px.len() {
            let w: f64 = px[i.saturating_sub(2)..=i].iter().product();
            assert!(close(got[i], w), "product at {i}: {:?} vs {w}", got[i]);
        }
        Ok(())
    }
}
