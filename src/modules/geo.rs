use crate::util::{flags, int, num, s};
use rusqlite::{Connection, Result};
use std::fmt::Write as _;

/// Mean Earth radius in meters (IUGG mean radius).
const R_EARTH: f64 = 6_371_000.0;

/// Geohash base32 alphabet (the de-facto standard "geo" alphabet).
const BASE32: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// Degrees -> radians factor: one multiply instead of a per-call conversion.
const DEG2RAD: f64 = std::f64::consts::PI / 180.0;
/// Half of [`DEG2RAD`]: folds the `/ 2` of the haversine half-angles in.
const HALF_DEG2RAD: f64 = 0.5 * DEG2RAD;
const TWO_R_EARTH: f64 = 2.0 * R_EARTH;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("haversine", 4, flags(), |ctx| {
        let lat1 = num(ctx, 0)?;
        let lon1 = num(ctx, 1)?;
        let lat2 = num(ctx, 2)?;
        let lon2 = num(ctx, 3)?;
        Ok(haversine(lat1, lon1, lat2, lon2))
    })?;
    db.create_scalar_function("haversine_km", 4, flags(), |ctx| {
        let lat1 = num(ctx, 0)?;
        let lon1 = num(ctx, 1)?;
        let lat2 = num(ctx, 2)?;
        let lon2 = num(ctx, 3)?;
        Ok(haversine_km(lat1, lon1, lat2, lon2))
    })?;
    db.create_scalar_function("bearing", 4, flags(), |ctx| {
        let lat1 = num(ctx, 0)?;
        let lon1 = num(ctx, 1)?;
        let lat2 = num(ctx, 2)?;
        let lon2 = num(ctx, 3)?;
        Ok(bearing(lat1, lon1, lat2, lon2))
    })?;
    db.create_scalar_function("geohash", 3, flags(), |ctx| {
        let lat = num(ctx, 0)?;
        let lon = num(ctx, 1)?;
        let prec = int(ctx, 2)?.clamp(1, 12) as usize;
        Ok(geohash(lat, lon, prec))
    })?;
    db.create_scalar_function("geohash_decode", 1, flags(), |ctx| {
        Ok(geohash_decode(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("midpoint", 4, flags(), |ctx| {
        let lat1 = num(ctx, 0)?;
        let lon1 = num(ctx, 1)?;
        let lat2 = num(ctx, 2)?;
        let lon2 = num(ctx, 3)?;
        Ok(midpoint(lat1, lon1, lat2, lon2))
    })?;
    db.create_scalar_function("dms_to_decimal", 1, flags(), |ctx| {
        Ok(dms_to_decimal(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("decimal_to_dms", 1, flags(), |ctx| {
        Ok(decimal_to_dms(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("antipode", 2, flags(), |ctx| {
        let lat = num(ctx, 0)?;
        let lon = num(ctx, 1)?;
        Ok(antipode(lat, lon))
    })?;
    Ok(())
}

#[inline]
fn rad(d: f64) -> f64 {
    d * DEG2RAD
}

/// Clamp a latitude to the valid range. NaN is preserved (all comparisons
/// against NaN are false), which the callers turn into a NaN result rather
/// than a panic.
#[inline]
fn clamp_lat(lat: f64) -> f64 {
    if lat < -90.0 {
        -90.0
    } else if lat > 90.0 {
        90.0
    } else {
        lat
    }
}

/// Clamp a longitude to the valid range. Values outside it are still handled
/// correctly by the trig formulas (they are periodic), the clamp only keeps
/// the inputs meaningful. NaN is preserved like in [`clamp_lat`].
#[inline]
fn clamp_lon(lon: f64) -> f64 {
    if lon < -180.0 {
        -180.0
    } else if lon > 180.0 {
        180.0
    } else {
        lon
    }
}

/// Wrap a longitude into [-180, 180).
///
/// Callers only pass sums of two angles in [-180, 180] (i.e. values in
/// [-360, 360]), so two branches replace the generic `rem_euclid` and its
/// `fmod` call.
#[inline]
fn norm_lon(lon: f64) -> f64 {
    if !lon.is_finite() {
        return lon;
    }
    let mut w = lon;
    if w >= 180.0 {
        w -= 360.0;
    }
    if w < -180.0 {
        w += 360.0;
    }
    // Normalize -0.0 to 0.0; adding zero is exact for every other value.
    w + 0.0
}

/// Great-circle distance in meters between two points (haversine formula).
///
/// The central angle is clamped to the asin domain: for antipodal points the
/// floating-point `a` can exceed 1 by a rounding error, which would otherwise
/// make `asin` return NaN.
pub fn haversine(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let lat1 = clamp_lat(lat1);
    let lat2 = clamp_lat(lat2);
    // One degree->radian multiply per difference instead of two conversions
    // plus a subtraction; the half-angle factor is folded into the constant.
    let dlat = (lat2 - lat1) * HALF_DEG2RAD;
    let dlon = (clamp_lon(lon2) - clamp_lon(lon1)) * HALF_DEG2RAD;
    let sin_dlat = dlat.sin();
    let sin_dlon = dlon.sin();
    let cos_phi1 = rad(lat1).cos();
    let cos_phi2 = rad(lat2).cos();
    let a = sin_dlat * sin_dlat + cos_phi1 * cos_phi2 * sin_dlon * sin_dlon;
    // Clamp to the asin domain; NaN passes through unchanged.
    let a = if a < 0.0 {
        0.0
    } else if a > 1.0 {
        1.0
    } else {
        a
    };
    TWO_R_EARTH * a.sqrt().asin()
}

/// Great-circle distance in kilometers (see [`haversine`]).
pub fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    haversine(lat1, lon1, lat2, lon2) / 1000.0
}

/// Initial bearing in degrees from point 1 to point 2, normalized to 0..360.
///
/// `atan2(0, 0)` is defined as 0, so identical points yield 0 instead of a
/// division-by-zero. A NaN input yields 0 as well.
pub fn bearing(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = rad(clamp_lat(lat1));
    let phi2 = rad(clamp_lat(lat2));
    let dlon = rad(clamp_lon(lon2) - clamp_lon(lon1));
    // One range reduction per angle: sin_cos shares it, six libm calls
    // become three.
    let (sin_phi1, cos_phi1) = phi1.sin_cos();
    let (sin_phi2, cos_phi2) = phi2.sin_cos();
    let (sin_dlon, cos_dlon) = dlon.sin_cos();
    let y = sin_dlon * cos_phi2;
    let x = cos_phi1 * sin_phi2 - sin_phi1 * cos_phi2 * cos_dlon;
    let deg = y.atan2(x).to_degrees();
    // atan2 is in [-180, 180], so branches replace the fmod of `% 360`; they
    // also cover NaN and -0.0 (both fall into the last arm -> 0.0).
    if deg < 0.0 {
        let d = deg + 360.0;
        // A tiny negative deg rounds up to exactly 360: wrap it to 0.
        if d >= 360.0 {
            0.0
        } else {
            d
        }
    } else if deg > 0.0 {
        deg
    } else {
        0.0
    }
}

/// Spread the low 30 bits of `x` so that bit j moves to position 2j.
#[inline]
fn spread_bits(mut x: u64) -> u64 {
    x &= 0x0000_0000_FFFF_FFFF;
    x = (x | (x << 16)) & 0x0000_FFFF_0000_FFFF;
    x = (x | (x << 8)) & 0x00FF_00FF_00FF_00FF;
    x = (x | (x << 4)) & 0x0F0F_0F0F_0F0F_0F0F;
    x = (x | (x << 2)) & 0x3333_3333_3333_3333;
    x = (x | (x << 1)) & 0x5555_5555_5555_5555;
    x
}

/// Inverse of [`spread_bits`]: keep the bits at even positions, packed.
#[inline]
fn compact_bits(mut x: u64) -> u64 {
    x &= 0x5555_5555_5555_5555;
    x = (x | (x >> 1)) & 0x3333_3333_3333_3333;
    x = (x | (x >> 2)) & 0x0F0F_0F0F_0F0F_0F0F;
    x = (x | (x >> 4)) & 0x00FF_00FF_00FF_00FF;
    x = (x | (x >> 8)) & 0x0000_FFFF_0000_FFFF;
    x = (x | (x >> 16)) & 0x0000_0000_FFFF_FFFF;
    x
}

/// Exact cell index of `v` for a `k`-bit binary subdivision of [min, max].
///
/// Matches the classic midpoint binary search (`v >= mid` picks the upper
/// half) bit for bit: the floating-point estimate is off by at most one, so
/// it is corrected against the exactly representable dyadic boundary.
/// NaN maps to 0, exactly like the all-lower branch of the binary search.
#[inline]
fn quantize(v: f64, min: f64, max: f64, k: u32) -> u64 {
    let n = (1u64 << k) as f64;
    let span = max - min;
    let step = span / n;
    let max_i = (1u64 << k) - 1;
    // `as i64` saturates; NaN becomes 0 (same as "always lower").
    let mut i = (((v - min) / span) * n).floor() as i64;
    if i < 0 {
        i = 0;
    } else if i as u64 > max_i {
        i = max_i as i64;
    }
    if i > 0 && v < min + i as f64 * step {
        i -= 1;
    }
    if (i as u64) < max_i && v >= min + (i + 1) as f64 * step {
        i += 1;
    }
    i as u64
}

/// Geohash-encode a coordinate with `prec` characters (capped at 12, i.e.
/// about 3.7 cm of latitude resolution).
pub fn geohash(lat: f64, lon: f64, prec: usize) -> String {
    let prec = prec.min(12);
    if prec == 0 {
        return String::new();
    }
    let lat = clamp_lat(lat);
    let lon = clamp_lon(lon);
    let bits = (prec * 5) as u32;
    let lon_bits = (bits + 1) / 2;
    let lat_bits = bits / 2;
    // Both indices are exact, so the interleaved code equals the bit-by-bit
    // search; the whole string is then a few shifts and table lookups
    // instead of 5*prec branchy halving steps.
    let lon_idx = quantize(lon, -180.0, 180.0, lon_bits);
    let lat_idx = quantize(lat, -90.0, 90.0, lat_bits);
    let (lon_shift, lat_shift) = if bits % 2 == 1 { (0, 1) } else { (1, 0) };
    let code = (spread_bits(lon_idx) << lon_shift) | (spread_bits(lat_idx) << lat_shift);
    let mut out = String::with_capacity(prec);
    for i in 0..prec {
        let idx = ((code >> (bits - 5 * (i as u32 + 1))) & 31) as usize;
        out.push(BASE32[idx] as char);
    }
    out
}

const INVALID: u8 = 0xFF;

/// Base32 decode table, filled at compile time (0xFF = invalid byte).
const fn base32_decode_table() -> [u8; 128] {
    let mut t = [INVALID; 128];
    let mut i = 0;
    while i < 32 {
        let c = BASE32[i];
        t[c as usize] = i as u8;
        if c >= b'a' && c <= b'z' {
            t[(c - b'a' + b'A') as usize] = i as u8;
        }
        i += 1;
    }
    t
}

static DECODE32: [u8; 128] = base32_decode_table();

#[inline]
fn base32_index(b: u8) -> Option<u8> {
    if b < 128 {
        let v = DECODE32[b as usize];
        if v != INVALID {
            return Some(v);
        }
    }
    None
}

/// Decode a geohash to the center of its cell as `"lat,lon"`.
///
/// Returns `None` for an empty string or any character outside the base32
/// alphabet. Uppercase input is accepted.
pub fn geohash_decode(hash: &str) -> Option<String> {
    let hash = hash.trim();
    if hash.is_empty() {
        return None;
    }
    let bytes = hash.as_bytes();
    // Fast path: up to 60 bits (12 chars) via bit arithmetic and exact bounds.
    let fast = bytes.len().min(12);
    let mut code = 0u64;
    for &b in &bytes[..fast] {
        code = (code << 5) | base32_index(b)? as u64;
    }
    let bits = 5 * fast as u32;
    let lon_bits = (bits + 1) / 2;
    let lat_bits = bits / 2;
    let (lon_shift, lat_shift) = if bits % 2 == 1 { (0, 1) } else { (1, 0) };
    let lon_step = 360.0 / (1u64 << lon_bits) as f64;
    let lat_step = 180.0 / (1u64 << lat_bits) as f64;
    let mut lon_min = -180.0 + compact_bits(code >> lon_shift) as f64 * lon_step;
    let mut lon_max = lon_min + lon_step;
    let mut lat_min = -90.0 + compact_bits(code >> lat_shift) as f64 * lat_step;
    let mut lat_max = lat_min + lat_step;
    // Slow path: extra characters keep halving the cell exactly like the
    // classic iterative decoder (all bounds stay dyadic and exact).
    let mut even = bits % 2 == 0;
    for &b in &bytes[fast..] {
        let idx = base32_index(b)?;
        for shift in (0..5).rev() {
            let on = (idx >> shift) & 1 == 1;
            if even {
                let mid = (lon_min + lon_max) / 2.0;
                if on {
                    lon_min = mid;
                } else {
                    lon_max = mid;
                }
            } else {
                let mid = (lat_min + lat_max) / 2.0;
                if on {
                    lat_min = mid;
                } else {
                    lat_max = mid;
                }
            }
            even = !even;
        }
    }
    let lat = (lat_min + lat_max) / 2.0;
    let lon = (lon_min + lon_max) / 2.0;
    Some(format!("{},{}", lat, lon))
}

/// Great-circle midpoint of two points as `"lat,lon"`.
///
/// Works across the antimeridian. For exactly antipodal points the midpoint
/// is undefined; an arbitrary (but finite) point on the great circle is
/// returned.
pub fn midpoint(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> String {
    let phi1 = rad(clamp_lat(lat1));
    let phi2 = rad(clamp_lat(lat2));
    let lambda1 = rad(clamp_lon(lon1));
    let dlon = rad(clamp_lon(lon2)) - lambda1;
    let (sin_phi1, cos_phi1) = phi1.sin_cos();
    let (sin_phi2, cos_phi2) = phi2.sin_cos();
    let (sin_dlon, cos_dlon) = dlon.sin_cos();
    let bx = cos_phi2 * cos_dlon;
    let by = cos_phi2 * sin_dlon;
    let x = cos_phi1 + bx;
    // |x| and |by| are bounded by 2, so a plain sqrt cannot overflow here
    // (unlike the scaling hypot, which is much slower).
    let lat = (sin_phi1 + sin_phi2)
        .atan2((x * x + by * by).sqrt())
        .to_degrees();
    let lon = norm_lon((lambda1 + by.atan2(x)).to_degrees());
    format!("{},{}", lat, lon)
}

/// Parse a degrees/minutes/seconds coordinate into decimal degrees.
///
/// Accepted forms include `"35d41m23s"`, `"35°41'23\"N"`, `"-35 41 23"` and
/// a plain `"35.5"`. Uppercase `N`/`S`/`E`/`W` set the direction (lowercase
/// letters are treated as unit markers only, so `"35d41m23s"` stays positive).
pub fn dms_to_decimal(dms: &str) -> Option<f64> {
    let mut sign = if dms.contains('S') || dms.contains('W') {
        -1.0
    } else {
        1.0
    };
    let is_sep = |c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+');
    // Stream the tokens instead of collecting them into a Vec.
    let mut it = dms
        .split(is_sep)
        .filter(|tok| !tok.is_empty() && *tok != "-" && *tok != "+" && *tok != ".");
    let deg = it.next()?.parse::<f64>().ok()?;
    if deg < 0.0 {
        sign = -1.0;
    }
    let mut min = 0.0;
    let mut sec = 0.0;
    if let Some(tok) = it.next() {
        min = tok.parse::<f64>().ok()?.abs();
    }
    if let Some(tok) = it.next() {
        sec = tok.parse::<f64>().ok()?.abs();
    }
    // Trailing tokens were parsed too (and could fail) via the old Vec: keep it.
    for tok in it {
        tok.parse::<f64>().ok()?;
    }
    Some(sign * (deg.abs() + min / 60.0 + sec / 3600.0))
}

/// One component of [`decimal_to_dms`], e.g. `35°41'22.9"N`, appended to `out`.
fn push_dms_component(out: &mut String, v: f64, pos: char, neg: char) {
    let hemi = if v < 0.0 { neg } else { pos };
    let a = v.abs();
    let mut deg = a.floor();
    let rem = (a - deg) * 60.0;
    let mut min = rem.floor();
    // Seconds rounded to one decimal; carry into minutes/degrees.
    let mut sec = ((rem - min) * 600.0).round() / 10.0;
    if sec >= 60.0 {
        sec = 0.0;
        min += 1.0;
    }
    if min >= 60.0 {
        min = 0.0;
        deg += 1.0;
    }
    // Writing into a String cannot fail; the Result is intentionally ignored.
    let _ = write!(out, "{:.0}°{:.0}'{:.1}\"{}", deg, min, sec, hemi);
}

/// Format `"lat,lon"` in decimal degrees as `"35°41'22.9\"N,139°46'1.6\"E"`.
///
/// Returns `None` when the input is not two finite comma-separated numbers.
pub fn decimal_to_dms(latlon: &str) -> Option<String> {
    let mut it = latlon.split(',').map(|p| p.trim().parse::<f64>().ok());
    let lat = it.next().flatten().filter(|v| v.is_finite())?;
    let lon = it.next().flatten().filter(|v| v.is_finite())?;
    // One allocation for the whole result instead of three format! buffers.
    let mut out = String::with_capacity(32);
    push_dms_component(&mut out, lat, 'N', 'S');
    out.push(',');
    push_dms_component(&mut out, lon, 'E', 'W');
    Some(out)
}

/// Antipodal point as `"lat,lon"`: the point diametrically opposite.
///
/// Latitude is flipped (after clamping) and longitude rotated by 180 degrees
/// into [-180, 180). Outputs are normalized so zero never prints as `-0`.
pub fn antipode(lat: f64, lon: f64) -> String {
    let lat = clamp_lat(lat);
    let lon = clamp_lon(lon);
    let alat = -lat + 0.0;
    let alon = if lon >= 0.0 { lon - 180.0 } else { lon + 180.0 } + 0.0;
    format!("{},{}", alat, alon)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    /// Parse a `"lat,lon"` string produced by midpoint/geohash_decode.
    fn pair(s: &str) -> (f64, f64) {
        let mut it = s.split(',').map(|p| p.parse::<f64>().unwrap());
        (it.next().unwrap(), it.next().unwrap())
    }

    #[test]
    fn haversine_is_meters_and_survives_antipodes() {
        // Same point -> 0.
        assert_eq!(haversine(35.0, 139.0, 35.0, 139.0), 0.0);
        // One degree of longitude on the equator: R * pi / 180.
        let one_deg = R_EARTH * std::f64::consts::PI / 180.0;
        assert!(close(haversine(0.0, 0.0, 0.0, 1.0), one_deg, 1e-6));
        // SQLite INTEGER arguments arrive as REAL through `num()`; in Rust
        // the literals must be floats (there is no int -> f64 coercion).
        assert!(close(haversine(0.0, 0.0, 0.0, 2.0), 2.0 * one_deg, 1e-6));
        // Antipodal points: half of the circumference, no NaN from asin(>1).
        let half = std::f64::consts::PI * R_EARTH;
        let d = haversine(45.0, 10.0, -45.0, -170.0);
        assert!(d.is_finite());
        assert!(close(d, half, 1.0));
        // Crossing the antimeridian is just 2 degrees on the equator.
        assert!(close(
            haversine(0.0, 179.0, 0.0, -179.0),
            2.0 * one_deg,
            1e-3
        ));
        // High latitude stays finite.
        assert!(haversine(89.9, 0.0, 89.9, 180.0).is_finite());
        // Kilometers variant.
        assert!(close(
            haversine_km(0.0, 0.0, 0.0, 1.0),
            one_deg / 1000.0,
            1e-9
        ));
    }

    #[test]
    fn haversine_edge_cases() {
        let half = std::f64::consts::PI * R_EARTH;
        // Antipodes across the poles still give half the circumference.
        assert!(close(haversine(90.0, 0.0, -90.0, 0.0), half, 1.0));
        // Both points on the same pole -> zero distance.
        assert!(close(haversine(90.0, 0.0, 90.0, 123.0), 0.0, 1e-9));
        // Out-of-range inputs are clamped to the valid domain.
        assert_eq!(haversine(100.0, 0.0, 90.0, 0.0), 0.0);
        // NaN input propagates NaN instead of panicking.
        assert!(haversine(f64::NAN, 0.0, 0.0, 0.0).is_nan());
    }

    #[test]
    fn bearing_is_normalized_compass() {
        assert!(close(bearing(0.0, 0.0, 1.0, 0.0), 0.0, 1e-9)); // north
        assert!(close(bearing(0.0, 0.0, 0.0, 1.0), 90.0, 1e-9)); // east
        assert!(close(bearing(0.0, 0.0, -1.0, 0.0), 180.0, 1e-9)); // south
        assert!(close(bearing(0.0, 0.0, 0.0, -1.0), 270.0, 1e-9)); // west

        // Identical points: atan2(0, 0) is 0, no division by zero.
        assert_eq!(bearing(10.0, 20.0, 10.0, 20.0), 0.0);
        // Antimeridian crossing still points east.
        assert!(close(bearing(0.0, 179.0, 0.0, -179.0), 90.0, 1e-9));
        // Always in 0..360.
        for (lat1, lat2) in [(-80.0, 70.0), (10.0, -10.0), (0.0, 0.0)] {
            let b = bearing(lat1, -170.0, lat2, 160.0);
            assert!((0.0..360.0).contains(&b), "bearing out of range: {}", b);
        }
    }

    #[test]
    fn bearing_stays_in_range_for_degenerate_angles() {
        // Tiny angles where `deg + 360.0` rounds up to exactly 360.
        let cases = [
            (0.0, 0.0, 0.0, -1e-300),
            (1e-300, 0.0, 0.0, -1e-300),
            (-90.0, -180.0, -89.999_999_9, -180.0),
            (0.0, 179.999_999_999_999_97, 0.0, -179.999_999_999_999_97),
        ];
        for (a, b, c, d) in cases {
            let v = bearing(a, b, c, d);
            assert!((0.0..360.0).contains(&v), "bearing({a},{b},{c},{d}) = {v}");
        }
    }

    #[test]
    fn geohash_known_values_and_roundtrip() {
        // (0, 0) starts at "s000..." (equator / prime meridian cell).
        assert_eq!(geohash(0.0, 0.0, 5), "s0000");
        // Length and alphabet.
        let h = geohash(35.6812, 139.7671, 12);
        assert_eq!(h.len(), 12);
        assert!(h
            .chars()
            .all(|c| "0123456789bcdefghjkmnpqrstuvwxyz".contains(c)));
        // Both sides of the antimeridian are different cells.
        assert_ne!(geohash(0.0, 179.9, 6), geohash(0.0, -179.9, 6));
        // Degenerate precision is allowed and returns an empty string.
        assert_eq!(geohash(-33.8688, 151.2093, 0), "");
        // Domain corner (90, 180) stays finite and does not loop forever.
        assert_eq!(geohash(90.0, 180.0, 6).len(), 6);
        // Decode returns the cell center, so a roundtrip is close.
        let (lat, lon) = pair(&geohash_decode(&h).unwrap());
        assert!(close(lat, 35.6812, 1e-4));
        assert!(close(lon, 139.7671, 1e-4));
        // "s0000" is the cell just north-east of (0, 0).
        let (lat, lon) = pair(&geohash_decode("s0000").unwrap());
        assert!(lat > 0.0 && lat < 0.1);
        assert!(lon > 0.0 && lon < 0.1);
        // Invalid input -> NULL.
        assert_eq!(geohash_decode("hello!"), None);
        assert_eq!(geohash_decode(""), None);
    }

    #[test]
    fn geohash_edges_and_boundaries() {
        // Cell boundaries belong to the upper cell (`>=` tie-break).
        assert_eq!(geohash(0.0, 0.0, 1), "s");
        assert_eq!(geohash(-0.0, -0.0, 5), geohash(0.0, 0.0, 5));
        // Poles and the antimeridian corners.
        assert_eq!(geohash(90.0, 180.0, 12), "z".repeat(12));
        assert_eq!(geohash(-90.0, -180.0, 12), "0".repeat(12));
        // NaN follows the all-lower branch, like the old binary search.
        assert_eq!(geohash(f64::NAN, f64::NAN, 5), "00000");
        // Roundtrip holds for negative coordinates and near the antimeridian.
        for (lat, lon) in [
            (-33.8688, -151.2093),
            (-89.9, 179.9),
            (89.9, -179.9),
            (0.0, -179.999),
            (-0.000_001, 0.000_001),
        ] {
            let h = geohash(lat, lon, 12);
            let (dlat, dlon) = pair(&geohash_decode(&h).unwrap());
            assert!(close(dlat, lat, 1e-6), "lat {lat} -> {dlat}");
            assert!(close(dlon, lon, 1e-6), "lon {lon} -> {dlon}");
        }
    }

    #[test]
    fn geohash_decode_edge_cases() {
        // Uppercase and surrounding whitespace are accepted.
        assert_eq!(geohash_decode("  S0000 "), geohash_decode("s0000"));
        // More than 12 characters still decode (the cell keeps subdividing).
        let long = "z".repeat(100);
        let (lat, lon) = pair(&geohash_decode(&long).expect("long hash"));
        assert!(lat > 89.9 && lon > 179.9, "long hash -> {lat},{lon}");
        // Non-ASCII and invalid characters -> NULL.
        assert_eq!(geohash_decode("é"), None);
        assert_eq!(geohash_decode("s0000!"), None);
    }

    #[test]
    fn midpoint_handles_antimeridian_and_antipodes() {
        let (lat, lon) = pair(&midpoint(0.0, 0.0, 0.0, 90.0));
        assert!(close(lat, 0.0, 1e-9));
        assert!(close(lon, 45.0, 1e-9));
        // Across the antimeridian the midpoint sits at +-180.
        let (lat, lon) = pair(&midpoint(0.0, 179.0, 0.0, -179.0));
        assert!(close(lat, 0.0, 1e-9));
        assert!(close(lon.abs(), 180.0, 1e-9));
        // Antipodal points are undefined but must stay finite.
        let m = midpoint(10.0, 20.0, -10.0, -160.0);
        assert!(!m.contains("NaN"));
    }

    #[test]
    fn midpoint_edges() {
        // Identical points, including negative coordinates.
        let (lat, lon) = pair(&midpoint(-10.0, -20.0, -10.0, -20.0));
        assert!(close(lat, -10.0, 1e-9) && close(lon, -20.0, 1e-9));
        // Exactly antipodal on the equator: finite and within +-180.
        let (_, lon) = pair(&midpoint(0.0, 0.0, 0.0, 180.0));
        assert!((-180.0..=180.0).contains(&lon));
        // Both points at a pole.
        let (lat, _) = pair(&midpoint(90.0, 0.0, 90.0, 90.0));
        assert!(lat.is_finite());
    }

    #[test]
    fn dms_parsing_and_formatting() {
        // Unit markers only -> positive.
        let v = dms_to_decimal("35d41m23s").unwrap();
        assert!(close(v, 35.0 + 41.0 / 60.0 + 23.0 / 3600.0, 1e-9));
        // Symbols and hemisphere letters.
        assert!(close(
            dms_to_decimal("35°41'23\"N").unwrap(),
            35.6897222222,
            1e-6
        ));
        assert!(close(
            dms_to_decimal("139°46'1.6\"W").unwrap(),
            -139.7671111111,
            1e-6
        ));
        // Degrees only, negative.
        assert!(close(dms_to_decimal("-35.5").unwrap(), -35.5, 1e-12));
        // No numbers -> NULL.
        assert_eq!(dms_to_decimal("north"), None);
        // Decimal -> DMS.
        assert_eq!(
            decimal_to_dms("35.6897,139.7671").unwrap(),
            "35°41'22.9\"N,139°46'1.6\"E"
        );
        assert_eq!(
            decimal_to_dms("-33.8688,151.2093").unwrap(),
            "33°52'7.7\"S,151°12'33.5\"E"
        );
        assert_eq!(decimal_to_dms("0,0").unwrap(), "0°0'0.0\"N,0°0'0.0\"E");
        assert_eq!(decimal_to_dms("not a coordinate"), None);
        // Roundtrip within the one-decimal-seconds resolution (~3 m).
        let back = dms_to_decimal(&decimal_to_dms("35.6897,139.7671").unwrap()).unwrap();
        assert!(close(back, 35.6897, 1e-5));
    }

    #[test]
    fn dms_edges() {
        // Southern/western hemispheres.
        assert!(close(dms_to_decimal("45 30 0 S").unwrap(), -45.5, 1e-12));
        // A bad token after the first three still yields NULL (old Vec rule).
        assert_eq!(dms_to_decimal("1 2 3 4-5"), None);
        // Empty input -> NULL.
        assert_eq!(dms_to_decimal(""), None);
        // Negative zero formats without a sign.
        assert_eq!(
            decimal_to_dms("-0,-0").as_deref(),
            Some("0°0'0.0\"N,0°0'0.0\"E")
        );
    }

    #[test]
    fn antipode_flips_and_wraps() {
        assert_eq!(antipode(0.0, 0.0), "0,-180");
        assert_eq!(antipode(0.0, 180.0), "0,0");
        assert_eq!(antipode(90.0, 100.0), "-90,-80");
        assert_eq!(antipode(-90.0, -100.0), "90,80");
        // Across the antimeridian.
        assert_eq!(antipode(0.0, 179.0), "0,-1");
        assert_eq!(antipode(0.0, -179.0), "0,1");
        // Integer-valued inputs behave like SQLite INTEGER arguments.
        assert_eq!(antipode(35.0, 139.0), "-35,-41");
        // Out-of-range inputs are clamped.
        assert_eq!(antipode(100.0, 200.0), "-90,0");
        // NaN propagates rather than panicking.
        assert!(antipode(f64::NAN, 0.0).starts_with("NaN"));
    }
}
