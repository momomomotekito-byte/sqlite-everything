//! Vector helpers for dense numeric vectors stored as text.
//!
//! A vector is a comma-separated list of finite floats, e.g. '1.5,2,3'.
//! Entries that are empty, unparseable or non-finite (NaN/Inf) are skipped,
//! so a vector with no usable entry is NULL. Binary operations require both
//! vectors to have the same dimension and return NULL otherwise. Operations
//! that are undefined for a zero vector (normalization, cosine similarity)
//! also return NULL.
//!
//! `vec_topk` takes a query vector and ';'-separated candidates of the form
//! 'id:a,b,c;id2:a,b,c' and returns the best `k` candidates as
//! 'id:score|id:score', ordered by descending cosine similarity.
//! `vec_topk_l2` is the same ranked search ordered by ascending Euclidean
//! distance ('id:distance|id:distance').
//!
//! `vec_quantize` maps every component (clamped to 0..1) onto `levels`
//! integer steps, i.e. round(x * (levels - 1)) in 0..levels-1.

use crate::util::{flags, num, s};
use rusqlite::{functions::Context, Connection, Result};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fmt::Write as _;

/// Below this magnitude squaring a component can underflow to zero, so the
/// overflow-safe scaled formulations are used instead of the direct ones.
const TINY_SCALE: f64 = 1e-150;

// ---------------------------------------------------------------------------
// AVX2 + FMA kernels (x86_64)
//
// These are the hot inner loops of the distance functions behind `vec_topk` /
// `vec_topk_l2`. The CPU is probed once per process; when AVX2 and FMA are
// both available the vectorized kernel runs, otherwise the portable scalar
// implementation is kept. The scalar code is also the reference the vector
// code is tested against, so both paths agree to within rounding error.
// ---------------------------------------------------------------------------

/// Whether the CPU supports both AVX2 and FMA. Probed once per process.
#[cfg(target_arch = "x86_64")]
fn avx2_fma_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma")
    })
}

/// Horizontal sum of the four f64 lanes of `v`.
#[cfg(target_arch = "x86_64")]
#[inline]
fn hsum_pd(v: std::arch::x86_64::__m256d) -> f64 {
    use std::arch::x86_64::*;
    // SAFETY: only called from AVX2 kernels after runtime feature detection.
    // The intrinsics operate on registers only, never on memory.
    unsafe {
        let lo = _mm256_castpd256_pd128(v);
        let hi = _mm256_extractf128_pd(v, 1);
        let s = _mm_add_pd(lo, hi);
        let s = _mm_add_sd(s, _mm_unpackhi_pd(s, s));
        _mm_cvtsd_f64(s)
    }
}

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("vec_dim", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0).map(|v| i64::try_from(v.len()).unwrap_or(i64::MAX)))
    })?;
    db.create_scalar_function("vec_norm", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0).map(|v| norm(&v)))
    })?;
    db.create_scalar_function("vec_normalize", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0)
            .and_then(|v| normalize(&v))
            .map(|v| fmt_vec6(&v)))
    })?;
    db.create_scalar_function("vec_add", 2, flags(), |ctx| {
        Ok(pair_args(ctx)
            .map(|(a, b)| add(&a, &b))
            .and_then(finite_vec))
    })?;
    db.create_scalar_function("vec_sub", 2, flags(), |ctx| {
        Ok(pair_args(ctx)
            .map(|(a, b)| sub(&a, &b))
            .and_then(finite_vec))
    })?;
    db.create_scalar_function("vec_scale", 2, flags(), |ctx| {
        Ok(match (vec_arg(ctx, 0), num_arg(ctx, 1)) {
            (Some(v), Some(k)) => finite_vec(v.iter().map(|x| x * k).collect()),
            _ => None,
        })
    })?;
    db.create_scalar_function("vec_dot", 2, flags(), |ctx| {
        Ok(pair_args(ctx)
            .map(|(a, b)| dot(&a, &b))
            .filter(|x| !x.is_nan()))
    })?;
    db.create_scalar_function("vec_cosine", 2, flags(), |ctx| {
        Ok(pair_args(ctx).and_then(|(a, b)| cosine(&a, &b)))
    })?;
    db.create_scalar_function("vec_l2", 2, flags(), |ctx| {
        Ok(pair_args(ctx).map(|(a, b)| l2(&a, &b)))
    })?;
    db.create_scalar_function("vec_manhattan", 2, flags(), |ctx| {
        Ok(pair_args(ctx).map(|(a, b)| manhattan(&a, &b)))
    })?;
    db.create_scalar_function("vec_topk", 3, flags(), |ctx| {
        Ok(match (vec_arg(ctx, 0), text_arg(ctx, 1), num_arg(ctx, 2)) {
            (Some(query), Some(candidates), Some(k)) => {
                Some(topk(&query, &candidates, k.max(0.0) as usize))
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("vec_topk_l2", 3, flags(), |ctx| {
        Ok(match (vec_arg(ctx, 0), text_arg(ctx, 1), num_arg(ctx, 2)) {
            (Some(query), Some(candidates), Some(k)) => {
                Some(topk_l2(&query, &candidates, k.max(0.0) as usize))
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("vec_quantize", 2, flags(), |ctx| {
        Ok(match (vec_arg(ctx, 0), num_arg(ctx, 1)) {
            (Some(v), Some(levels)) => quantize(&v, levels),
            _ => None,
        })
    })?;
    Ok(())
}

/// TEXT argument; NULL or a non-text value yields None.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// Numeric argument; NULL, a non-numeric value or a non-finite value yields
/// None.
fn num_arg(ctx: &Context<'_>, i: usize) -> Option<f64> {
    num(ctx, i).ok().filter(|x| x.is_finite())
}

/// Parsed vector argument; an empty or unparseable vector yields None.
fn vec_arg(ctx: &Context<'_>, i: usize) -> Option<Vec<f64>> {
    text_arg(ctx, i).and_then(|text| parse_vec(&text))
}

/// Two parsed vectors of equal dimension.
fn pair_args(ctx: &Context<'_>) -> Option<(Vec<f64>, Vec<f64>)> {
    let a = vec_arg(ctx, 0)?;
    let b = vec_arg(ctx, 1)?;
    if a.len() == b.len() {
        Some((a, b))
    } else {
        None
    }
}

/// Parse 'a,b,c' into finite floats, skipping empty or invalid entries.
///
/// One pass over the text: split on ',', trim, parse once. The capacity guess
/// is capped so a huge, mostly-invalid string cannot trigger a huge
/// allocation up front.
fn parse_vec(text: &str) -> Option<Vec<f64>> {
    let mut v = Vec::with_capacity((text.len() / 4 + 1).min(1 << 16));
    for part in text.split(',') {
        match part.trim().parse::<f64>() {
            Ok(x) if x.is_finite() => v.push(x),
            _ => {}
        }
    }
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Largest magnitude, 0 for an empty slice.
fn max_abs(v: &[f64]) -> f64 {
    v.iter().fold(0.0f64, |acc, x| acc.max(x.abs()))
}

/// Largest magnitude and sum of squares in one fused pass, four independent
/// lanes each to help vectorization.
fn scale_and_sum_sq(v: &[f64]) -> (f64, f64) {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2 and FMA support was detected at runtime above.
            return unsafe { scale_and_sum_sq_avx2(v) };
        }
    }
    scale_and_sum_sq_scalar(v)
}

/// Portable fallback for [`scale_and_sum_sq`].
fn scale_and_sum_sq_scalar(v: &[f64]) -> (f64, f64) {
    let mut ss = [0.0f64; 4];
    let mut mx = [0.0f64; 4];
    let mut chunks = v.chunks_exact(4);
    for c in chunks.by_ref() {
        for i in 0..4 {
            ss[i] += c[i] * c[i];
            mx[i] = mx[i].max(c[i].abs());
        }
    }
    let mut scale = mx[0].max(mx[1]).max(mx[2].max(mx[3]));
    let mut total = (ss[0] + ss[1]) + (ss[2] + ss[3]);
    for &x in chunks.remainder() {
        total += x * x;
        scale = scale.max(x.abs());
    }
    (scale, total)
}

/// [`scale_and_sum_sq`] with AVX2 + FMA: two 4-lane accumulators for the sum
/// of squares and for the largest magnitude (8 elements per iteration), then
/// a scalar tail below 8.
///
/// # Safety
/// The CPU must support AVX2 and FMA; the caller checks this at runtime.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn scale_and_sum_sq_avx2(v: &[f64]) -> (f64, f64) {
    use std::arch::x86_64::*;
    let n = v.len();
    let sign = _mm256_set1_pd(-0.0);
    let mut ss0 = _mm256_setzero_pd();
    let mut ss1 = _mm256_setzero_pd();
    let mut mx0 = _mm256_setzero_pd();
    let mut mx1 = _mm256_setzero_pd();
    let mut i = 0;
    while i + 8 <= n {
        // SAFETY: i + 8 <= n == v.len(), so both loads are in bounds; loadu
        // accepts any alignment.
        unsafe {
            let x0 = _mm256_loadu_pd(v.as_ptr().add(i));
            ss0 = _mm256_fmadd_pd(x0, x0, ss0);
            mx0 = _mm256_max_pd(mx0, _mm256_andnot_pd(sign, x0));
            let x1 = _mm256_loadu_pd(v.as_ptr().add(i + 4));
            ss1 = _mm256_fmadd_pd(x1, x1, ss1);
            mx1 = _mm256_max_pd(mx1, _mm256_andnot_pd(sign, x1));
        }
        i += 8;
    }
    let mut total = hsum_pd(_mm256_add_pd(ss0, ss1));
    let mut lanes = [0.0f64; 4];
    // SAFETY: lanes has exactly four f64 slots, the width of an __m256d.
    unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), _mm256_max_pd(mx0, mx1)) };
    let mut scale = lanes[0].max(lanes[1]).max(lanes[2].max(lanes[3]));
    while i < n {
        // SAFETY: i < n == v.len().
        let x = unsafe { *v.get_unchecked(i) };
        total += x * x;
        scale = scale.max(x.abs());
        i += 1;
    }
    (scale, total)
}

/// L2 norm. The direct sum of squares is used when it is safe; otherwise the
/// vector is scaled by its largest magnitude first, so huge components cannot
/// overflow (the final multiplication may still yield infinity).
fn norm(v: &[f64]) -> f64 {
    let (scale, ss) = scale_and_sum_sq(v);
    if scale == 0.0 {
        return 0.0;
    }
    if scale >= TINY_SCALE && ss.is_finite() {
        return ss.sqrt();
    }
    let scaled: f64 = v
        .iter()
        .map(|x| {
            let t = x / scale;
            t * t
        })
        .sum();
    scale * scaled.sqrt()
}

/// Unit vector, or None for the zero vector. Scaling first keeps the
/// division from overflowing.
fn normalize(v: &[f64]) -> Option<Vec<f64>> {
    let (scale, ss) = scale_and_sum_sq(v);
    if scale == 0.0 {
        return None;
    }
    if scale >= TINY_SCALE && ss.is_finite() && ss > 0.0 {
        let inv = 1.0 / ss.sqrt();
        return Some(v.iter().map(|x| x * inv).collect());
    }
    let scaled: f64 = v
        .iter()
        .map(|x| {
            let t = x / scale;
            t * t
        })
        .sum();
    let n = scaled.sqrt();
    if n == 0.0 {
        return None;
    }
    Some(v.iter().map(|x| (x / scale) / n).collect())
}

/// Component-wise sum; both slices have the same length.
fn add(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b).map(|(x, y)| x + y).collect()
}

/// Component-wise difference; both slices have the same length.
fn sub(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b).map(|(x, y)| x - y).collect()
}

/// Dot product over the shorter length.
fn dot(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2 and FMA support was detected at runtime above.
            return unsafe { dot_avx2(a, b) };
        }
    }
    dot_scalar(a, b)
}

/// Portable fallback for [`dot`]: four independent lanes, then a remainder.
fn dot_scalar(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 4];
    let mut ca = a.chunks_exact(4);
    let mut cb = b.chunks_exact(4);
    for (x, y) in ca.by_ref().zip(cb.by_ref()) {
        acc[0] += x[0] * y[0];
        acc[1] += x[1] * y[1];
        acc[2] += x[2] * y[2];
        acc[3] += x[3] * y[3];
    }
    let mut total = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        total += x * y;
    }
    total
}

/// [`dot`] with AVX2 + FMA: four 4-lane f64 accumulators (16 elements per
/// iteration), one optional 8-element block, then a scalar tail below 8.
///
/// # Safety
/// The CPU must support AVX2 and FMA; the caller checks this at runtime.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_avx2(a: &[f64], b: &[f64]) -> f64 {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let mut acc0 = _mm256_setzero_pd();
    let mut acc1 = _mm256_setzero_pd();
    let mut acc2 = _mm256_setzero_pd();
    let mut acc3 = _mm256_setzero_pd();
    let mut i = 0;
    while i + 16 <= n {
        // SAFETY: i + 16 <= n <= a.len() and n <= b.len(), so all four
        // 4-lane loads are in bounds; loadu accepts any alignment.
        unsafe {
            acc0 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i)),
                _mm256_loadu_pd(b.as_ptr().add(i)),
                acc0,
            );
            acc1 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 4)),
                _mm256_loadu_pd(b.as_ptr().add(i + 4)),
                acc1,
            );
            acc2 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 8)),
                _mm256_loadu_pd(b.as_ptr().add(i + 8)),
                acc2,
            );
            acc3 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 12)),
                _mm256_loadu_pd(b.as_ptr().add(i + 12)),
                acc3,
            );
        }
        i += 16;
    }
    if i + 8 <= n {
        // SAFETY: i + 8 <= n <= a.len() and n <= b.len().
        unsafe {
            acc0 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i)),
                _mm256_loadu_pd(b.as_ptr().add(i)),
                acc0,
            );
            acc1 = _mm256_fmadd_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 4)),
                _mm256_loadu_pd(b.as_ptr().add(i + 4)),
                acc1,
            );
        }
        i += 8;
    }
    let mut total = hsum_pd(_mm256_add_pd(
        _mm256_add_pd(acc0, acc1),
        _mm256_add_pd(acc2, acc3),
    ));
    while i < n {
        // SAFETY: i < n <= a.len() and i < n <= b.len().
        total += unsafe { *a.get_unchecked(i) * *b.get_unchecked(i) };
        i += 1;
    }
    total
}

/// Dot product and squared norm of `b` in one fused pass.
fn dot_sq(a: &[f64], b: &[f64]) -> (f64, f64) {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2 and FMA support was detected at runtime above.
            return unsafe { dot_sq_avx2(a, b) };
        }
    }
    dot_sq_scalar(a, b)
}

/// Portable fallback for [`dot_sq`].
fn dot_sq_scalar(a: &[f64], b: &[f64]) -> (f64, f64) {
    let mut d = 0.0f64;
    let mut sq = 0.0f64;
    for (x, y) in a.iter().zip(b) {
        d += x * y;
        sq += y * y;
    }
    (d, sq)
}

/// [`dot_sq`] with AVX2 + FMA: two 4-lane accumulators per result (8 elements
/// per iteration), then a scalar tail below 8.
///
/// # Safety
/// The CPU must support AVX2 and FMA; the caller checks this at runtime.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_sq_avx2(a: &[f64], b: &[f64]) -> (f64, f64) {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let mut d0 = _mm256_setzero_pd();
    let mut d1 = _mm256_setzero_pd();
    let mut q0 = _mm256_setzero_pd();
    let mut q1 = _mm256_setzero_pd();
    let mut i = 0;
    while i + 8 <= n {
        // SAFETY: i + 8 <= n <= a.len() and n <= b.len(), so both loads are in
        // bounds; loadu accepts any alignment.
        unsafe {
            let x0 = _mm256_loadu_pd(a.as_ptr().add(i));
            let y0 = _mm256_loadu_pd(b.as_ptr().add(i));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            q0 = _mm256_fmadd_pd(y0, y0, q0);
            let x1 = _mm256_loadu_pd(a.as_ptr().add(i + 4));
            let y1 = _mm256_loadu_pd(b.as_ptr().add(i + 4));
            d1 = _mm256_fmadd_pd(x1, y1, d1);
            q1 = _mm256_fmadd_pd(y1, y1, q1);
        }
        i += 8;
    }
    let mut d = hsum_pd(_mm256_add_pd(d0, d1));
    let mut sq = hsum_pd(_mm256_add_pd(q0, q1));
    while i < n {
        // SAFETY: i < n <= a.len() and i < n <= b.len().
        unsafe {
            let x = *a.get_unchecked(i);
            let y = *b.get_unchecked(i);
            d += x * y;
            sq += y * y;
        }
        i += 1;
    }
    (d, sq)
}

/// Cosine similarity in -1..=1, or None when either vector is zero.
///
/// One combined pass computes the dot product and both squared norms; the
/// direct formula is used when it cannot overflow and extreme magnitudes
/// fall back to the scaled computation in [`cosine_scaled`].
fn cosine(a: &[f64], b: &[f64]) -> Option<f64> {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2 and FMA support was detected at runtime above.
            return unsafe { cosine_avx2(a, b) };
        }
    }
    cosine_scalar(a, b)
}

/// Portable fallback for [`cosine`].
fn cosine_scalar(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let (mut d, mut na, mut nb) = ([0.0f64; 4], [0.0f64; 4], [0.0f64; 4]);
    let mut ca = a.chunks_exact(4);
    let mut cb = b.chunks_exact(4);
    for (x, y) in ca.by_ref().zip(cb.by_ref()) {
        for i in 0..4 {
            d[i] += x[i] * y[i];
            na[i] += x[i] * x[i];
            nb[i] += y[i] * y[i];
        }
    }
    let mut dd = (d[0] + d[1]) + (d[2] + d[3]);
    let mut sa = (na[0] + na[1]) + (na[2] + na[3]);
    let mut sb = (nb[0] + nb[1]) + (nb[2] + nb[3]);
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        dd += x * y;
        sa += x * x;
        sb += y * y;
    }
    if dd.is_finite() && sa > 0.0 && sb > 0.0 && sa.is_finite() && sb.is_finite() {
        let denom = sa.sqrt() * sb.sqrt();
        if denom.is_finite() && denom > 0.0 {
            return Some((dd / denom).clamp(-1.0, 1.0));
        }
    }
    cosine_scaled(a, b)
}

/// [`cosine`] with AVX2 + FMA: two 4-lane accumulators for each of the dot
/// product and both squared norms (8 elements per iteration), then a scalar
/// tail below 8.
///
/// # Safety
/// The CPU must support AVX2 and FMA; the caller checks this at runtime.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn cosine_avx2(a: &[f64], b: &[f64]) -> Option<f64> {
    use std::arch::x86_64::*;
    if a.len() != b.len() {
        return None;
    }
    let n = a.len();
    let mut d0 = _mm256_setzero_pd();
    let mut d1 = _mm256_setzero_pd();
    let mut na0 = _mm256_setzero_pd();
    let mut na1 = _mm256_setzero_pd();
    let mut nb0 = _mm256_setzero_pd();
    let mut nb1 = _mm256_setzero_pd();
    let mut i = 0;
    while i + 8 <= n {
        // SAFETY: i + 8 <= n == a.len() == b.len(), so both loads are in
        // bounds; loadu accepts any alignment.
        unsafe {
            let x0 = _mm256_loadu_pd(a.as_ptr().add(i));
            let y0 = _mm256_loadu_pd(b.as_ptr().add(i));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            na0 = _mm256_fmadd_pd(x0, x0, na0);
            nb0 = _mm256_fmadd_pd(y0, y0, nb0);
            let x1 = _mm256_loadu_pd(a.as_ptr().add(i + 4));
            let y1 = _mm256_loadu_pd(b.as_ptr().add(i + 4));
            d1 = _mm256_fmadd_pd(x1, y1, d1);
            na1 = _mm256_fmadd_pd(x1, x1, na1);
            nb1 = _mm256_fmadd_pd(y1, y1, nb1);
        }
        i += 8;
    }
    let mut dd = hsum_pd(_mm256_add_pd(d0, d1));
    let mut sa = hsum_pd(_mm256_add_pd(na0, na1));
    let mut sb = hsum_pd(_mm256_add_pd(nb0, nb1));
    while i < n {
        // SAFETY: i < n == a.len() == b.len().
        unsafe {
            let x = *a.get_unchecked(i);
            let y = *b.get_unchecked(i);
            dd += x * y;
            sa += x * x;
            sb += y * y;
        }
        i += 1;
    }
    if dd.is_finite() && sa > 0.0 && sb > 0.0 && sa.is_finite() && sb.is_finite() {
        let denom = sa.sqrt() * sb.sqrt();
        if denom.is_finite() && denom > 0.0 {
            return Some((dd / denom).clamp(-1.0, 1.0));
        }
    }
    cosine_scaled(a, b)
}

/// [`cosine`] with the norm of `a` already known (used by `vec_topk` so the
/// query norm is computed once instead of once per candidate). The dot
/// product and the squared norm of `b` come from one fused pass.
fn cosine_with_norm(a: &[f64], b: &[f64], norm_a: f64) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    if norm_a > 0.0 && norm_a.is_finite() {
        let (d, nb) = dot_sq(a, b);
        if d.is_finite() && nb.is_finite() {
            let denom = norm_a * nb.sqrt();
            if denom.is_finite() && denom > 0.0 {
                return Some((d / denom).clamp(-1.0, 1.0));
            }
        }
    }
    cosine_scaled(a, b)
}

/// Overflow-safe cosine: both vectors are scaled by the largest shared
/// magnitude so the intermediate products cannot overflow.
fn cosine_scaled(a: &[f64], b: &[f64]) -> Option<f64> {
    let scale = max_abs(a).max(max_abs(b));
    if scale == 0.0 {
        return None;
    }
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        let x = x / scale;
        let y = y / scale;
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom == 0.0 {
        return None;
    }
    Some((dot / denom).clamp(-1.0, 1.0))
}

/// Euclidean distance. The direct sum of squared differences is used when it
/// is safe; degenerate cases fall back to an accumulation with hypot so the
/// result cannot overflow and tiny differences cannot underflow.
fn l2(a: &[f64], b: &[f64]) -> f64 {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2 and FMA support was detected at runtime above.
            return unsafe { l2_avx2(a, b) };
        }
    }
    l2_scalar(a, b)
}

/// Portable fallback for [`l2`].
fn l2_scalar(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 4];
    let mut ca = a.chunks_exact(4);
    let mut cb = b.chunks_exact(4);
    for (x, y) in ca.by_ref().zip(cb.by_ref()) {
        let d0 = x[0] - y[0];
        let d1 = x[1] - y[1];
        let d2 = x[2] - y[2];
        let d3 = x[3] - y[3];
        acc[0] += d0 * d0;
        acc[1] += d1 * d1;
        acc[2] += d2 * d2;
        acc[3] += d3 * d3;
    }
    let mut ss = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        let d = x - y;
        ss += d * d;
    }
    if ss.is_finite() && (ss > 0.0 || a.iter().zip(b).all(|(x, y)| x == y)) {
        return ss.sqrt();
    }
    a.iter().zip(b).fold(0.0f64, |acc, (x, y)| acc.hypot(x - y))
}

/// [`l2`] with AVX2 + FMA: four 4-lane f64 accumulators (16 elements per
/// iteration), one optional 8-element block, then a scalar tail below 8.
///
/// # Safety
/// The CPU must support AVX2 and FMA; the caller checks this at runtime.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn l2_avx2(a: &[f64], b: &[f64]) -> f64 {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc0 = _mm256_setzero_pd();
    let mut acc1 = _mm256_setzero_pd();
    let mut acc2 = _mm256_setzero_pd();
    let mut acc3 = _mm256_setzero_pd();
    let mut i = 0;
    while i + 16 <= n {
        // SAFETY: i + 16 <= n == a.len() == b.len(), so all four 4-lane
        // loads are in bounds; loadu accepts any alignment.
        unsafe {
            let d0 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i)),
                _mm256_loadu_pd(b.as_ptr().add(i)),
            );
            acc0 = _mm256_fmadd_pd(d0, d0, acc0);
            let d1 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 4)),
                _mm256_loadu_pd(b.as_ptr().add(i + 4)),
            );
            acc1 = _mm256_fmadd_pd(d1, d1, acc1);
            let d2 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 8)),
                _mm256_loadu_pd(b.as_ptr().add(i + 8)),
            );
            acc2 = _mm256_fmadd_pd(d2, d2, acc2);
            let d3 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 12)),
                _mm256_loadu_pd(b.as_ptr().add(i + 12)),
            );
            acc3 = _mm256_fmadd_pd(d3, d3, acc3);
        }
        i += 16;
    }
    if i + 8 <= n {
        // SAFETY: i + 8 <= n == a.len() == b.len().
        unsafe {
            let d0 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i)),
                _mm256_loadu_pd(b.as_ptr().add(i)),
            );
            acc0 = _mm256_fmadd_pd(d0, d0, acc0);
            let d1 = _mm256_sub_pd(
                _mm256_loadu_pd(a.as_ptr().add(i + 4)),
                _mm256_loadu_pd(b.as_ptr().add(i + 4)),
            );
            acc1 = _mm256_fmadd_pd(d1, d1, acc1);
        }
        i += 8;
    }
    let mut ss = hsum_pd(_mm256_add_pd(
        _mm256_add_pd(acc0, acc1),
        _mm256_add_pd(acc2, acc3),
    ));
    while i < n {
        // SAFETY: i < n == a.len() == b.len().
        let d = unsafe { *a.get_unchecked(i) - *b.get_unchecked(i) };
        ss += d * d;
        i += 1;
    }
    if ss.is_finite() && (ss > 0.0 || a.iter().zip(b).all(|(x, y)| x == y)) {
        return ss.sqrt();
    }
    a.iter().zip(b).fold(0.0f64, |acc, (x, y)| acc.hypot(x - y))
}

/// Manhattan (L1) distance.
fn manhattan(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc = [0.0f64; 4];
    let mut ca = a.chunks_exact(4);
    let mut cb = b.chunks_exact(4);
    for (x, y) in ca.by_ref().zip(cb.by_ref()) {
        acc[0] += (x[0] - y[0]).abs();
        acc[1] += (x[1] - y[1]).abs();
        acc[2] += (x[2] - y[2]).abs();
        acc[3] += (x[3] - y[3]).abs();
    }
    let mut total = (acc[0] + acc[1]) + (acc[2] + acc[3]);
    for (x, y) in ca.remainder().iter().zip(cb.remainder()) {
        total += (x - y).abs();
    }
    total
}

/// Format a vector result, or None when a component overflowed to infinity.
fn finite_vec(v: Vec<f64>) -> Option<String> {
    if v.iter().all(|x| x.is_finite()) {
        Some(fmt_vec(&v))
    } else {
        None
    }
}

/// Append one component compactly: at most six decimals, no trailing zeros
/// and no negative zero. Extreme magnitudes keep their exact value in
/// exponent form.
fn push_num(out: &mut String, x: f64) {
    if !x.is_finite() {
        let _ = write!(out, "{}", x);
    } else if x == 0.0 {
        out.push('0');
    } else if x.abs() >= 1e15 || x.abs() < 1e-6 {
        let _ = write!(out, "{:e}", x);
    } else {
        let r = (x * 1e6).round() / 1e6;
        let r = if r == 0.0 { 0.0 } else { r };
        let _ = write!(out, "{}", r);
    }
}

/// Format one component with [`push_num`].
fn fmt_num(x: f64) -> String {
    let mut out = String::with_capacity(24);
    push_num(&mut out, x);
    out
}

/// Join components with ',' using [`push_num`].
fn fmt_vec(v: &[f64]) -> String {
    let mut out = String::with_capacity(v.len() * 8 + 1);
    for (i, &x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        push_num(&mut out, x);
    }
    out
}

/// Join components with ',' using exactly six decimals (used by
/// `vec_normalize`, whose components are in -1..=1).
fn fmt_vec6(v: &[f64]) -> String {
    let mut out = String::with_capacity(v.len() * 9 + 1);
    for (i, &x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        // Round first so a value like -1e-9 does not print as "-0.000000".
        let r = (x * 1e6).round() / 1e6;
        let r = if r == 0.0 { 0.0 } else { r };
        let _ = write!(out, "{:.6}", r);
    }
    out
}

/// Metric used by [`ranked`].
#[derive(Clone, Copy)]
enum Metric {
    /// Cosine similarity, higher is better.
    Cosine,
    /// Euclidean distance, lower is better.
    L2,
}

/// One candidate during top-k selection.
struct Candidate {
    /// Value used for ordering; higher is always better.
    rank: f64,
    /// Value that is printed (the score or the distance).
    display: f64,
    /// Position in the input, used to keep ties in input order.
    index: usize,
    /// Candidate id.
    id: String,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reverse rank order: a lower rank is "greater" (worse), so the
        // max-heap keeps the worst candidate at the root. On a tie the later
        // input is worse, keeping the earliest entries.
        other
            .rank
            .total_cmp(&self.rank)
            .then_with(|| self.index.cmp(&other.index))
    }
}

/// Rank ';'-separated 'id:vector' candidates against the query.
///
/// Entries with a bad id, a bad vector, a different dimension, a zero vector
/// (cosine) or a non-finite distance are skipped. k=0 yields an empty string.
/// Ties keep the input order.
fn ranked(query: &[f64], candidates: &str, k: usize, metric: Metric) -> String {
    if k == 0 {
        return String::new();
    }
    // The query norm is only needed for cosine; computing it once here lets
    // every candidate reuse it. L2 skips it entirely.
    let query_norm = if matches!(metric, Metric::Cosine) {
        let n = norm(query);
        if n == 0.0 {
            return String::new();
        }
        n
    } else {
        0.0
    };
    let mut heap: BinaryHeap<Candidate> = BinaryHeap::with_capacity(k.min(1024));
    for (index, entry) in candidates.split(';').enumerate() {
        let Some((id, text)) = entry.trim().split_once(':') else {
            continue;
        };
        let Some(vector) = parse_vec(text) else {
            continue;
        };
        let scored = match metric {
            Metric::Cosine => {
                cosine_with_norm(query, &vector, query_norm).map(|score| (score, score))
            }
            Metric::L2 => {
                if vector.len() != query.len() {
                    None
                } else {
                    let distance = l2(query, &vector);
                    if distance.is_finite() {
                        Some((-distance, distance))
                    } else {
                        None
                    }
                }
            }
        };
        let Some((rank, display)) = scored else {
            continue;
        };
        let better = match heap.peek() {
            Some(worst) => rank > worst.rank || (rank == worst.rank && index < worst.index),
            None => true,
        };
        if heap.len() < k || better {
            if heap.len() == k {
                heap.pop();
            }
            heap.push(Candidate {
                rank,
                display,
                index,
                id: id.trim().to_string(),
            });
        }
    }
    let mut scored = heap.into_vec();
    scored.sort_by(|a, b| {
        b.rank
            .total_cmp(&a.rank)
            .then_with(|| a.index.cmp(&b.index))
    });
    let mut out = String::with_capacity(scored.len() * 16);
    for (i, candidate) in scored.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(&candidate.id);
        out.push(':');
        out.push_str(&fmt_num(candidate.display));
    }
    out
}

/// Rank candidates by cosine similarity against the query.
fn topk(query: &[f64], candidates: &str, k: usize) -> String {
    ranked(query, candidates, k, Metric::Cosine)
}

/// Rank candidates by Euclidean distance against the query (nearest first).
fn topk_l2(query: &[f64], candidates: &str, k: usize) -> String {
    ranked(query, candidates, k, Metric::L2)
}

/// Map every component (clamped to 0..1) onto `levels` integer steps.
///
/// `levels` must be in 2..=65536 after truncation; anything else yields None.
fn quantize(v: &[f64], levels: f64) -> Option<String> {
    let levels = levels.trunc();
    if !(2.0..=65536.0).contains(&levels) {
        return None;
    }
    let steps = levels - 1.0;
    let mut out = String::with_capacity(v.len() * 2 + 1);
    for (i, &x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let q = (x.clamp(0.0, 1.0) * steps).round() as i64;
        let _ = write!(out, "{}", q);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn real(db: &Connection, sql: &str) -> Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn dimensions_norms_and_basic_arithmetic() -> Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT vec_dim('1.5,2,3')")?, Some(3));
        assert_eq!(int(&db, "SELECT vec_dim('')")?, None);
        assert_eq!(real(&db, "SELECT vec_norm('3,4')")?, Some(5.0));
        assert_eq!(real(&db, "SELECT vec_norm('0,0')")?, Some(0.0));
        assert_eq!(
            text(&db, "SELECT vec_add('1,2', '3,4')")?.as_deref(),
            Some("4,6")
        );
        assert_eq!(
            text(&db, "SELECT vec_sub('5,7', '2,3')")?.as_deref(),
            Some("3,4")
        );
        assert_eq!(
            text(&db, "SELECT vec_scale('1,2', 0.5)")?.as_deref(),
            Some("0.5,1")
        );
        assert_eq!(real(&db, "SELECT vec_dot('1,2,3', '4,5,6')")?, Some(32.0));
        Ok(())
    }

    #[test]
    fn normalization_uses_six_decimals_and_zero_vector_is_null() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT vec_normalize('3,4')")?.as_deref(),
            Some("0.600000,0.800000")
        );
        assert_eq!(text(&db, "SELECT vec_normalize('0,0')")?, None);
        assert_eq!(real(&db, "SELECT vec_cosine('1,0', '1,0')")?, Some(1.0));
        assert_eq!(real(&db, "SELECT vec_cosine('1,0', '0,1')")?, Some(0.0));
        assert_eq!(real(&db, "SELECT vec_cosine('0,0', '1,0')")?, None);
        Ok(())
    }

    #[test]
    fn distances_and_dimension_mismatches() -> Result<()> {
        let db = setup()?;
        assert_eq!(real(&db, "SELECT vec_l2('0,0', '3,4')")?, Some(5.0));
        assert_eq!(real(&db, "SELECT vec_manhattan('0,0', '3,-4')")?, Some(7.0));
        assert_eq!(text(&db, "SELECT vec_add('1,2', '1')")?, None);
        assert_eq!(real(&db, "SELECT vec_dot('1,2', '1')")?, None);
        assert_eq!(real(&db, "SELECT vec_cosine('1,2', '1')")?, None);
        Ok(())
    }

    #[test]
    fn topk_orders_by_cosine_similarity() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', 'a:1,0;b:0,1;c:1,1', 2)")?.as_deref(),
            Some("a:1|c:0.707107")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', 'a:1,0;b:0,1;c:1,1', 10)")?.as_deref(),
            Some("a:1|c:0.707107|b:0")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', 'bad;x:1,0;y:0,0', 2)")?.as_deref(),
            Some("x:1")
        );
        Ok(())
    }

    #[test]
    fn topk_l2_orders_by_distance() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT vec_topk_l2('1,0', 'a:1,0;b:0,1;c:1,1', 2)")?.as_deref(),
            Some("a:0|c:1")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk_l2('1,0', 'a:1,0;b:0,1;c:1,1', 10)")?.as_deref(),
            Some("a:0|c:1|b:1.414214")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk_l2('1,0', 'bad;x:1,0;y:1', 2)")?.as_deref(),
            Some("x:0")
        );
        Ok(())
    }

    #[test]
    fn topk_edge_cases() -> Result<()> {
        let db = setup()?;
        // k = 0, zero query and no candidates all yield an empty string.
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', 'a:1,0', 0)")?.as_deref(),
            Some("")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk('0,0', 'a:1,0', 5)")?.as_deref(),
            Some("")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', '', 5)")?.as_deref(),
            Some("")
        );
        // Ties keep the input order.
        assert_eq!(
            text(&db, "SELECT vec_topk('1,0', 'a:1,0;b:1,0;c:1,0', 2)")?.as_deref(),
            Some("a:1|b:1")
        );
        assert_eq!(
            text(&db, "SELECT vec_topk_l2('1,0', 'a:1,0;b:1,0', 1)")?.as_deref(),
            Some("a:0")
        );
        Ok(())
    }

    #[test]
    fn quantize_validates_levels_and_clamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT vec_quantize('0,0.5,1', 3)")?.as_deref(),
            Some("0,1,2")
        );
        assert_eq!(
            text(&db, "SELECT vec_quantize('-1,0.5,2', 2)")?.as_deref(),
            Some("0,1,1")
        );
        assert_eq!(text(&db, "SELECT vec_quantize('1,2', 1)")?, None);
        assert_eq!(text(&db, "SELECT vec_quantize('1,2', 70000)")?, None);
        Ok(())
    }

    #[test]
    fn invalid_and_non_finite_entries_are_skipped() -> Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT vec_dim(' 1 , , 2 ')")?, Some(2));
        assert_eq!(int(&db, "SELECT vec_dim('1,NaN,inf,-inf,2')")?, Some(2));
        assert_eq!(int(&db, "SELECT vec_dim('NaN,inf')")?, None);
        assert_eq!(int(&db, "SELECT vec_dim('abc')")?, None);
        assert_eq!(real(&db, "SELECT vec_dot('1,2', '3')")?, None);
        Ok(())
    }

    #[test]
    fn huge_and_tiny_magnitudes_stay_overflow_safe() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            real(&db, "SELECT vec_cosine('1e308', '-1e308')")?,
            Some(-1.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_cosine('1e308,1e308', '1e308,1e308')")?,
            Some(1.0)
        );
        assert_eq!(
            text(&db, "SELECT vec_normalize('1e308,1e308')")?.as_deref(),
            Some("0.707107,0.707107")
        );
        assert_eq!(
            text(&db, "SELECT vec_normalize('1e-200,0')")?.as_deref(),
            Some("1.000000,0.000000")
        );
        assert_eq!(real(&db, "SELECT vec_l2('0', '1e-200')")?, Some(1e-200));
        assert_eq!(
            real(&db, "SELECT vec_norm('1e308,1e308')")?,
            Some(1e308 * 2.0f64.sqrt())
        );
        assert_eq!(text(&db, "SELECT vec_scale('1e308', 10)")?, None);
        Ok(())
    }

    #[test]
    fn negative_and_zero_components() -> Result<()> {
        let db = setup()?;
        assert_eq!(real(&db, "SELECT vec_norm('-3,-4')")?, Some(5.0));
        assert_eq!(real(&db, "SELECT vec_cosine('-1,0', '-1,0')")?, Some(1.0));
        assert_eq!(real(&db, "SELECT vec_cosine('-1,0', '1,0')")?, Some(-1.0));
        assert_eq!(
            text(&db, "SELECT vec_add('0,-0', '-0,0')")?.as_deref(),
            Some("0,0")
        );
        Ok(())
    }
}
