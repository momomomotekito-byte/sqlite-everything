//! Deep vector helpers: compact encodings (f32 / int8 / bit-packed), binary
//! metrics, generic distance dispatch, centering, covariance and Pearson
//! correlation.
//!
//! Text vectors use the same `'a,b,c'` format as the `vector` module: entries
//! that are empty, unparseable or non-finite are skipped, and a vector with no
//! usable entry is NULL. Encoded vectors are BLOBs with four little-endian f32
//! bytes per component (`vec_f32_encode`), one i8 byte per component
//! (`vec_int8_encode`), or one bit per component, MSB first
//! (`vec_binary_pack`). `vec_f32_dot` consumes two f32-encoded BLOBs directly,
//! without a text round trip. Binary operations require two non-empty BLOBs of
//! the same length and return NULL otherwise. Invalid input of any kind yields
//! NULL instead of an error.
//!
//! The hot paths are written to stay close to the machine: f32 BLOBs are
//! processed four bytes at a time with `from_le_bytes`/`to_le_bytes`, i8 dot
//! products accumulate in i32 blocks that are widened into an i64 total,
//! Hamming distance XORs 64-bit words and uses `count_ones`, and metric names
//! are dispatched exactly once per call. Each text argument is parsed exactly
//! once as well; the parsed form is passed around instead of the text.

use std::fmt::Write as _;

use crate::util::{flags, s};
use rusqlite::{functions::Context, Connection, Result};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("vec_f32_encode", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0).and_then(|v| f32_encode(&v)))
    })?;
    db.create_scalar_function("vec_f32_decode", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0).and_then(|b| f32_decode(&b)))
    })?;
    db.create_scalar_function("vec_f32_dot", 2, flags(), |ctx| {
        Ok(blob_pair(ctx).and_then(|(a, b)| f32_dot(&a, &b)))
    })?;
    db.create_scalar_function("vec_int8_encode", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0).map(|v| int8_encode(&v)))
    })?;
    db.create_scalar_function("vec_int8_decode", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0).and_then(|b| int8_decode(&b)))
    })?;
    db.create_scalar_function("vec_int8_dot", 2, flags(), |ctx| {
        Ok(blob_pair(ctx).map(|(a, b)| int8_dot(&a, &b)))
    })?;
    db.create_scalar_function("vec_int8_l2", 2, flags(), |ctx| {
        Ok(blob_pair(ctx).map(|(a, b)| int8_l2(&a, &b)))
    })?;
    db.create_scalar_function("vec_binary_pack", 2, flags(), |ctx| {
        Ok(match (vec_arg(ctx, 0), num_arg(ctx, 1)) {
            (Some(v), Some(threshold)) => Some(binary_pack(&v, threshold)),
            _ => None,
        })
    })?;
    db.create_scalar_function("vec_binary_hamming", 2, flags(), |ctx| {
        Ok(blob_pair(ctx).map(|(a, b)| binary_hamming(&a, &b)))
    })?;
    db.create_scalar_function("vec_metric", 3, flags(), |ctx| {
        Ok(match (pair_args(ctx), text_arg(ctx, 2)) {
            (Some((a, b)), Some(name)) => metric(&a, &b, &name),
            _ => None,
        })
    })?;
    db.create_scalar_function("vec_center", 1, flags(), |ctx| {
        Ok(vec_arg(ctx, 0).and_then(|v| center(&v)))
    })?;
    db.create_scalar_function("vec_covariance", 2, flags(), |ctx| {
        Ok(pair_args(ctx).and_then(|(a, b)| covariance(&a, &b)))
    })?;
    db.create_scalar_function("vec_pearson", 2, flags(), |ctx| {
        Ok(pair_args(ctx).and_then(|(a, b)| pearson(&a, &b)))
    })?;
    Ok(())
}

/// TEXT argument; NULL or a non-text value yields None.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// BLOB argument; NULL or a non-BLOB value yields None.
fn blob_arg(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    ctx.get::<Option<Vec<u8>>>(i).ok().flatten()
}

/// Numeric argument; NULL, a non-numeric value or a non-finite value yields
/// None.
fn num_arg(ctx: &Context<'_>, i: usize) -> Option<f64> {
    ctx.get::<Option<f64>>(i)
        .ok()
        .flatten()
        .filter(|x| x.is_finite())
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

/// Two non-empty BLOBs of equal length.
fn blob_pair(ctx: &Context<'_>) -> Option<(Vec<u8>, Vec<u8>)> {
    let a = blob_arg(ctx, 0)?;
    let b = blob_arg(ctx, 1)?;
    if !a.is_empty() && a.len() == b.len() {
        Some((a, b))
    } else {
        None
    }
}

/// Parse 'a,b,c' into finite floats, skipping empty or invalid entries.
///
/// The capacity hint uses the fact that a number needs at least a digit and a
/// separator, so this parses the text exactly once with no reallocation for
/// ordinary input.
fn parse_vec(text: &str) -> Option<Vec<f64>> {
    let mut v = Vec::with_capacity(text.len() / 4 + 1);
    for part in text.split(',') {
        if let Ok(x) = part.trim().parse::<f64>() {
            if x.is_finite() {
                v.push(x);
            }
        }
    }
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

/// Encode components as little-endian f32 bytes; None if a component
/// overflows the f32 range.
///
/// The output is allocated exactly once and filled four bytes at a time.
fn f32_encode(v: &[f64]) -> Option<Vec<u8>> {
    let len = v.len().checked_mul(4)?;
    let mut out = vec![0u8; len];
    for (chunk, &x) in out.as_chunks_mut::<4>().0.iter_mut().zip(v) {
        let y = x as f32;
        if !y.is_finite() {
            return None;
        }
        chunk.copy_from_slice(&y.to_le_bytes());
    }
    Some(out)
}

/// Decode little-endian f32 bytes; None for an empty BLOB, a length that is
/// not a multiple of four, or a non-finite component.
///
/// Each four-byte chunk is read with `from_le_bytes` and appended to a single
/// output string, so there is no per-component `String` and no join copy.
fn f32_decode(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = String::with_capacity(bytes.len() / 4 * 8);
    for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let x = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !x.is_finite() {
            return None;
        }
        if i > 0 {
            out.push(',');
        }
        fmt_f32(&mut out, x);
    }
    Some(out)
}

/// Dot product of two little-endian f32 BLOBs.
///
/// None for an empty BLOB, a length that is not a multiple of four, BLOBs of
/// different length, a non-finite component or a non-finite result.
fn f32_dot(a: &[u8], b: &[u8]) -> Option<f64> {
    if a.is_empty() || !a.len().is_multiple_of(4) || a.len() != b.len() {
        return None;
    }
    let mut sum = 0.0f64;
    for (ca, cb) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        let x = f32::from_le_bytes([ca[0], ca[1], ca[2], ca[3]]);
        let y = f32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        sum += f64::from(x) * f64::from(y);
    }
    if sum.is_finite() {
        Some(sum)
    } else {
        None
    }
}

/// Append an f32 with seven significant digits (the precision f32 can
/// represent), trimming trailing zeros.
fn fmt_f32(out: &mut String, x: f32) {
    if !x.is_finite() {
        let _ = write!(out, "{}", x);
        return;
    }
    if x == 0.0 {
        out.push('0');
        return;
    }
    let v = f64::from(x);
    let magnitude = v.abs().log10().floor() as i32;
    let scale = 10f64.powi(6 - magnitude);
    let rounded = (v * scale).round() / scale;
    let back = rounded as f32;
    if back.is_finite() {
        let _ = write!(out, "{}", back);
    } else {
        let _ = write!(out, "{}", x);
    }
}

/// Round to the nearest integer (half away from zero) and clamp to the i8
/// range.
fn int8_encode(v: &[f64]) -> Vec<u8> {
    v.iter()
        .map(|&x| x.round().clamp(-128.0, 127.0) as i8 as u8)
        .collect()
}

/// Decode i8 bytes as 'a,b,c'; None for an empty BLOB.
fn int8_decode(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(bytes.len().saturating_mul(4));
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{}", b as i8);
    }
    Some(out)
}

/// Number of i8 products summed in i32 before widening into the i64 total.
///
/// `1024 * 128 * 128` is far below `i32::MAX`, so a block can never overflow.
const INT8_BLOCK: usize = 1024;

/// Dot product of i8 vectors, accumulated in i32 blocks and saturated in i64.
///
/// Products of two i8 values fit in i32, so the inner accumulator stays exact;
/// only the final widening can saturate, which matches the old per-element
/// saturating i64 accumulation for every vector that fits in memory.
fn int8_dot(a: &[u8], b: &[u8]) -> i64 {
    let len = a.len().min(b.len());
    let a = &a[..len];
    let b = &b[..len];
    let mut total = 0i64;
    let (ca, rem_a) = a.as_chunks::<INT8_BLOCK>();
    let (cb, rem_b) = b.as_chunks::<INT8_BLOCK>();
    for (ba, bb) in ca.iter().zip(cb) {
        let mut acc = 0i32;
        for (&x, &y) in ba.iter().zip(bb) {
            acc += i32::from(x as i8) * i32::from(y as i8);
        }
        total = total.saturating_add(i64::from(acc));
    }
    let mut acc = 0i32;
    for (&x, &y) in rem_a.iter().zip(rem_b) {
        acc += i32::from(x as i8) * i32::from(y as i8);
    }
    total.saturating_add(i64::from(acc))
}

/// Euclidean distance between i8 vectors.
fn int8_l2(a: &[u8], b: &[u8]) -> f64 {
    let sum: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = f64::from(x as i8) - f64::from(y as i8);
            d * d
        })
        .sum();
    sum.sqrt()
}

/// Pack `x > threshold` into bits, MSB first, zero-padding the last byte.
///
/// Values are collected into 64-bit words, so 64 bits are written at once.
fn binary_pack(v: &[f64], threshold: f64) -> Vec<u8> {
    let mut out = vec![0u8; v.len().div_ceil(8)];
    for (block, chunk) in v.chunks(64).enumerate() {
        let mut word = 0u64;
        for &x in chunk {
            word = (word << 1) | u64::from(x > threshold);
        }
        // A short final chunk only fills the top bits of its word.
        word <<= 64 - chunk.len();
        let bytes = word.to_be_bytes();
        if let Some(dst) = out.get_mut(block * 8..) {
            for (byte, &bits) in dst.iter_mut().zip(bytes.iter()) {
                *byte = bits;
            }
        }
    }
    out
}

/// Number of differing bits between two equal-length BLOBs.
///
/// Full words are XORed as u64 and counted with `popcount`; the tail bytes are
/// counted one by one. Shorter input is truncated first, preserving the old
/// zip semantics.
fn binary_hamming(a: &[u8], b: &[u8]) -> i64 {
    let len = a.len().min(b.len());
    let a = &a[..len];
    let b = &b[..len];
    let mut total = 0u128;
    let (ca, rem_a) = a.as_chunks::<8>();
    let (cb, rem_b) = b.as_chunks::<8>();
    for (wa, wb) in ca.iter().zip(cb) {
        let xa = u64::from_le_bytes([wa[0], wa[1], wa[2], wa[3], wa[4], wa[5], wa[6], wa[7]]);
        let xb = u64::from_le_bytes([wb[0], wb[1], wb[2], wb[3], wb[4], wb[5], wb[6], wb[7]]);
        total += u128::from((xa ^ xb).count_ones());
    }
    for (&x, &y) in rem_a.iter().zip(rem_b) {
        total += u128::from((x ^ y).count_ones());
    }
    i64::try_from(total).unwrap_or(i64::MAX)
}

/// Metric names understood by [`metric`], resolved once per call.
#[derive(Clone, Copy)]
enum Metric {
    L2,
    Cosine,
    Dot,
    Manhattan,
    Chebyshev,
}

impl Metric {
    /// Case-insensitive lookup; surrounding whitespace is ignored.
    fn parse(name: &str) -> Option<Metric> {
        let name = name.trim();
        if name.eq_ignore_ascii_case("l2") {
            Some(Metric::L2)
        } else if name.eq_ignore_ascii_case("cosine") {
            Some(Metric::Cosine)
        } else if name.eq_ignore_ascii_case("dot") {
            Some(Metric::Dot)
        } else if name.eq_ignore_ascii_case("manhattan") {
            Some(Metric::Manhattan)
        } else if name.eq_ignore_ascii_case("chebyshev") {
            Some(Metric::Chebyshev)
        } else {
            None
        }
    }

    /// Run the selected kernel; non-finite results become None.
    fn eval(self, a: &[f64], b: &[f64]) -> Option<f64> {
        let value = match self {
            Metric::Cosine => return cosine(a, b),
            Metric::L2 => l2(a, b),
            Metric::Dot => dot(a, b),
            Metric::Manhattan => manhattan(a, b),
            Metric::Chebyshev => chebyshev(a, b),
        };
        if value.is_finite() {
            Some(value)
        } else {
            None
        }
    }
}

/// Dispatch on a metric name (case-insensitive); unknown names and
/// non-finite results are None.
fn metric(a: &[f64], b: &[f64], name: &str) -> Option<f64> {
    Metric::parse(name)?.eval(a, b)
}

/// Euclidean distance, accumulated with hypot so it cannot overflow.
fn l2(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).fold(0.0f64, |acc, (x, y)| acc.hypot(x - y))
}

/// Dot product.
fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Manhattan (L1) distance.
fn manhattan(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (x - y).abs()).sum()
}

/// Chebyshev (L-infinity) distance.
fn chebyshev(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0f64, f64::max)
}

/// Cosine similarity in -1..=1, or None when either vector is zero.
///
/// Both vectors are scaled by the largest shared magnitude so the
/// intermediate products cannot overflow.
fn cosine(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.len() != b.len() {
        return None;
    }
    let scale = a.iter().chain(b).fold(0.0f64, |acc, x| acc.max(x.abs()));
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
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    let value = dot / denom;
    if value.is_finite() {
        Some(value.clamp(-1.0, 1.0))
    } else {
        None
    }
}

/// Subtract the mean from every component and format the result.
fn center(v: &[f64]) -> Option<String> {
    if v.is_empty() {
        return None;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    let centered: Vec<f64> = v.iter().map(|x| x - mean).collect();
    if centered.iter().all(|x| x.is_finite()) {
        Some(fmt_vec(&centered))
    } else {
        None
    }
}

/// Population covariance (divides by n) of two equal-length vectors.
fn covariance(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let n = a.len() as f64;
    // One pass over both slices; each sum keeps its own left-to-right order,
    // so the result is bit-identical to two separate sums.
    let (mut sum_a, mut sum_b) = (0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        sum_a += x;
        sum_b += y;
    }
    let mean_a = sum_a / n;
    let mean_b = sum_b / n;
    let cov: f64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| (x - mean_a) * (y - mean_b))
        .sum::<f64>()
        / n;
    if cov.is_finite() {
        Some(cov)
    } else {
        None
    }
}

/// Pearson correlation in -1..=1, or None when either vector has zero
/// variance (or the computation does not stay finite).
fn pearson(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    let n = a.len() as f64;
    let (mut sum_a, mut sum_b) = (0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        sum_a += x;
        sum_b += y;
    }
    let mean_a = sum_a / n;
    let mean_b = sum_b / n;
    let (mut sab, mut saa, mut sbb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        let da = x - mean_a;
        let db = y - mean_b;
        sab += da * db;
        saa += da * da;
        sbb += db * db;
    }
    let denom = saa.sqrt() * sbb.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return None;
    }
    let r = sab / denom;
    if r.is_finite() {
        Some(r.clamp(-1.0, 1.0))
    } else {
        None
    }
}

/// Format one component compactly: at most six decimals, no trailing zeros
/// and no negative zero. Extreme magnitudes keep their exact value in
/// exponent form.
fn fmt_num(x: f64) -> String {
    if !x.is_finite() {
        return x.to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    if x.abs() >= 1e15 || x.abs() < 1e-6 {
        return format!("{:e}", x);
    }
    let r = (x * 1e6).round() / 1e6;
    let r = if r == 0.0 { 0.0 } else { r };
    r.to_string()
}

/// Join components with ',' using [`fmt_num`].
fn fmt_vec(v: &[f64]) -> String {
    let mut out = String::with_capacity(v.len() * 8);
    for (i, &x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&fmt_num(x));
    }
    out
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
    fn f32_encoding_round_trips_and_rejects_bad_lengths() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT hex(vec_f32_encode('1.5,2,3'))")?.as_deref(),
            Some("0000C03F0000004000004040")
        );
        assert_eq!(
            text(&db, "SELECT vec_f32_decode(vec_f32_encode('1.5,2,3'))")?.as_deref(),
            Some("1.5,2,3")
        );
        assert_eq!(
            text(&db, "SELECT vec_f32_decode(vec_f32_encode('0.1,-2.25'))")?.as_deref(),
            Some("0.1,-2.25")
        );
        // A length that is not a multiple of four bytes is invalid.
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'0000')")?, None);
        // Overflowing the f32 range is invalid input, not silent infinity.
        assert_eq!(text(&db, "SELECT vec_f32_encode('1e300')")?, None);
        // NaN payloads decode to NULL.
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'0000C07F')")?, None);
        Ok(())
    }

    #[test]
    fn f32_chunk_boundaries_and_direct_dot() -> Result<()> {
        let db = setup()?;
        // Two components from eight bytes.
        assert_eq!(
            text(&db, "SELECT vec_f32_decode(x'0000803F00000040')")?.as_deref(),
            Some("1,2")
        );
        // 1, 3 and 5 bytes are all invalid; the empty BLOB too.
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'00')")?, None);
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'000000')")?, None);
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'0000803F00')")?, None);
        assert_eq!(text(&db, "SELECT vec_f32_decode(x'')")?, None);
        assert_eq!(
            real(
                &db,
                "SELECT vec_f32_dot(vec_f32_encode('1,2,3'), vec_f32_encode('4,5,6'))"
            )?,
            Some(32.0)
        );
        // Mismatched lengths, bad lengths, empty BLOBs and NaN all yield NULL.
        assert_eq!(
            real(&db, "SELECT vec_f32_dot(x'0000803F', x'0000803F0000803F')")?,
            None
        );
        assert_eq!(real(&db, "SELECT vec_f32_dot(x'0000', x'0000')")?, None);
        assert_eq!(real(&db, "SELECT vec_f32_dot(x'', x'')")?, None);
        assert_eq!(
            real(&db, "SELECT vec_f32_dot(x'0000C07F', x'0000803F')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn int8_encoding_rounds_and_clamps() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT hex(vec_int8_encode('1.4,-2.6,300,-300'))")?.as_deref(),
            Some("01FD7F80")
        );
        assert_eq!(
            text(&db, "SELECT vec_int8_decode(x'01FD7F80')")?.as_deref(),
            Some("1,-3,127,-128")
        );
        assert_eq!(text(&db, "SELECT vec_int8_decode(x'')")?, None);
        Ok(())
    }

    #[test]
    fn int8_dot_and_l2() -> Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT vec_int8_dot(x'0102', x'0304')")?, Some(11));
        assert_eq!(int(&db, "SELECT vec_int8_dot(x'01', x'0102')")?, None);
        assert_eq!(
            real(&db, "SELECT vec_int8_l2(x'0300', x'0004')")?,
            Some(5.0)
        );
        assert_eq!(real(&db, "SELECT vec_int8_l2(x'01', x'0102')")?, None);
        Ok(())
    }

    #[test]
    fn int8_dot_accumulates_beyond_i32_range() {
        let a = vec![127u8; 200_000];
        let b = vec![127u8; 200_000];
        let expected = 127i64 * 127 * 200_000;
        assert!(expected > i64::from(i32::MAX));
        assert_eq!(int8_dot(&a, &b), expected);
        // Unequal lengths keep zip semantics (the shorter input wins).
        assert_eq!(int8_dot(&a[..10], &b[..5]), 127 * 127 * 5);
    }

    #[test]
    fn binary_packing_is_msb_first() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT hex(vec_binary_pack('1,2,3,-1', 1.5))")?.as_deref(),
            Some("60")
        );
        assert_eq!(
            text(&db, "SELECT hex(vec_binary_pack('1,0,1,0,1,0,1,0,1', 0.5))")?.as_deref(),
            Some("AA80")
        );
        assert_eq!(
            int(&db, "SELECT vec_binary_hamming(x'FF', x'0F')")?,
            Some(4)
        );
        assert_eq!(int(&db, "SELECT vec_binary_hamming(x'FF', x'FFFF')")?, None);
        Ok(())
    }

    #[test]
    fn binary_ops_cross_word_boundaries() {
        // Nine bytes: one full u64 word plus a one-byte remainder.
        let a = [0xFFu8; 9];
        let mut b = [0u8; 9];
        b[8] = 0x0F;
        assert_eq!(binary_hamming(&a, &b), 8 * 8 + 4);
        // Unequal lengths are truncated to the shorter one.
        assert_eq!(binary_hamming(&a[..2], &b[..5]), 16);
        // 64 and 65 values: bit order stays MSB-first across the word edge.
        let v: Vec<f64> = (0..65)
            .map(|i| if i % 2 == 0 { 1.0 } else { 0.0 })
            .collect();
        let packed = binary_pack(&v, 0.5);
        assert_eq!(packed.len(), 9);
        assert_eq!(packed[0], 0xAA);
        assert_eq!(packed[8], 0x80);
        // Degenerate inputs stay empty rather than panicking.
        assert!(binary_pack(&[], 0.0).is_empty());
        assert_eq!(binary_hamming(&[], &[]), 0);
    }

    #[test]
    fn metric_dispatch_and_validation() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            real(&db, "SELECT vec_metric('0,0', '3,4', 'l2')")?,
            Some(5.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('1,0', '0,1', 'cosine')")?,
            Some(0.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('1,2,3', '4,5,6', 'dot')")?,
            Some(32.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('0,0', '3,-4', 'manhattan')")?,
            Some(7.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('0,0', '3,-4', 'chebyshev')")?,
            Some(4.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('1,2', '1,2', 'hamming')")?,
            None
        );
        assert_eq!(real(&db, "SELECT vec_metric('1,2', '1', 'l2')")?, None);
        assert_eq!(
            real(&db, "SELECT vec_metric('0,0', '1,0', 'cosine')")?,
            None
        );
        Ok(())
    }

    #[test]
    fn metric_names_ignore_case_and_padding() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            real(&db, "SELECT vec_metric('0,0', '3,4', 'L2')")?,
            Some(5.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('1,0', '0,1', ' CoSiNe ')")?,
            Some(0.0)
        );
        assert_eq!(
            real(&db, "SELECT vec_metric('1,2', '3,4', 'Manhattan')")?,
            Some(4.0)
        );
        assert_eq!(real(&db, "SELECT vec_metric('1,2', '1,2', '')")?, None);
        assert_eq!(real(&db, "SELECT vec_metric('1,2', '1,2', 'bogus')")?, None);
        Ok(())
    }

    #[test]
    fn centering_covariance_and_correlation() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT vec_center('1,2,3')")?.as_deref(),
            Some("-1,0,1")
        );
        assert_eq!(
            text(&db, "SELECT vec_center('2.5,2.5')")?.as_deref(),
            Some("0,0")
        );
        let cov = real(&db, "SELECT vec_covariance('1,2,3', '2,4,6')")?.unwrap_or(f64::NAN);
        assert!((cov - 4.0 / 3.0).abs() < 1e-12);
        assert_eq!(real(&db, "SELECT vec_covariance('1,2', '1')")?, None);
        let pos = real(&db, "SELECT vec_pearson('1,2,3', '2,4,6')")?.unwrap_or(f64::NAN);
        assert!((pos - 1.0).abs() < 1e-12);
        let neg = real(&db, "SELECT vec_pearson('1,2,3', '3,2,1')")?.unwrap_or(f64::NAN);
        assert!((neg + 1.0).abs() < 1e-12);
        assert_eq!(real(&db, "SELECT vec_pearson('1,1,1', '1,2,3')")?, None);
        Ok(())
    }

    #[test]
    fn null_and_non_text_inputs_yield_null() -> Result<()> {
        let db = setup()?;
        assert_eq!(text(&db, "SELECT vec_f32_encode(NULL)")?, None);
        assert_eq!(text(&db, "SELECT vec_center('')")?, None);
        assert_eq!(text(&db, "SELECT vec_center('abc')")?, None);
        assert_eq!(text(&db, "SELECT vec_f32_decode('not a blob')")?, None);
        assert_eq!(int(&db, "SELECT vec_int8_dot(NULL, x'01')")?, None);
        Ok(())
    }

    #[test]
    fn degenerate_dimensions_and_non_finite_values() -> Result<()> {
        let db = setup()?;
        // Dimension zero (empty text) is NULL everywhere.
        assert_eq!(real(&db, "SELECT vec_metric('', '', 'l2')")?, None);
        assert_eq!(text(&db, "SELECT vec_center('')")?, None);
        // NaN/Inf entries are skipped, so nothing usable remains.
        assert_eq!(
            real(&db, "SELECT vec_metric('NaN,Inf', '1,2', 'l2')")?,
            None
        );
        assert_eq!(
            text(&db, "SELECT vec_center('NaN,1')")?.as_deref(),
            Some("0")
        );
        // Empty BLOBs are NULL for every binary BLOB operation.
        assert_eq!(int(&db, "SELECT vec_int8_dot(x'', x'')")?, None);
        assert_eq!(int(&db, "SELECT vec_binary_hamming(x'', x'')")?, None);
        assert_eq!(real(&db, "SELECT vec_f32_dot(x'', x'')")?, None);
        Ok(())
    }
}
