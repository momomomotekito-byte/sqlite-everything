//! Deeper geographic helpers: ellipsoidal distances, polygon predicates,
//! areas and centroids, bounding boxes, geohash neighbourhoods, destination
//! points and compass names.
//!
//! Everything is plain `std` math and deterministic. Malformed or
//! out-of-domain values (a broken polygon, an unknown geohash character, a
//! non-finite coordinate) are reported as NULL instead of raising an error.
//!
//! Polygons are written as `"lat,lon;lat,lon;..."` and are closed
//! implicitly (the first vertex is not repeated at the end). The
//! point-in-polygon test does not wrap across the antimeridian, while the
//! spherical area and centroid computations are coordinate-free and
//! therefore do.

use crate::util::{flags, num, s};

/// Mean Earth radius in meters (IUGG mean radius).
const R_EARTH: f64 = 6_371_000.0;

/// WGS84 semi-major axis in meters.
const WGS84_A: f64 = 6_378_137.0;

/// WGS84 flattening (`1 / 298.257223563`).
const WGS84_F: f64 = 1.0 / 298.257_223_563;

/// WGS84 semi-minor axis in meters.
const WGS84_B: f64 = WGS84_A * (1.0 - WGS84_F);

/// Geohash base32 alphabet (the de-facto standard "geo" alphabet).
const BASE32: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// Reverse lookup for [`BASE32`]: the alphabet index of every ASCII
/// character, or -1 when the character is not a geohash digit.
const BASE32_INDEX: [i8; 128] = {
    let mut table = [-1i8; 128];
    let mut i = 0;
    while i < BASE32.len() {
        table[BASE32[i] as usize] = i as i8;
        i += 1;
    }
    table
};

/// 16-wind compass names, clockwise starting at north.
const COMPASS16: [&str; 16] = [
    "N", "NNE", "NE", "ENE", "E", "ESE", "SE", "SSE", "S", "SSW", "SW", "WSW", "W", "WNW", "NW",
    "NNW",
];

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("vincenty_distance", 4, flags(), |ctx| {
        let lat1 = num(ctx, 0)?;
        let lon1 = num(ctx, 1)?;
        let lat2 = num(ctx, 2)?;
        let lon2 = num(ctx, 3)?;
        if !all_finite(&[lat1, lon1, lat2, lon2]) {
            return Ok(None);
        }
        Ok(Some(vincenty_distance(lat1, lon1, lat2, lon2)))
    })?;
    db.create_scalar_function("point_in_polygon", 3, flags(), |ctx| {
        let lat = num(ctx, 0)?;
        let lon = num(ctx, 1)?;
        let polygon = s(ctx, 2)?;
        if !all_finite(&[lat, lon]) {
            return Ok(None);
        }
        Ok(point_in_polygon(lat, lon, &polygon))
    })?;
    db.create_scalar_function("polygon_area", 1, flags(), |ctx| {
        Ok(polygon_area(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("polygon_centroid", 1, flags(), |ctx| {
        Ok(polygon_centroid(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("bbox_of", 1, flags(), |ctx| Ok(bbox_of(&s(ctx, 0)?)))?;
    db.create_scalar_function("bbox_contains", 3, flags(), |ctx| {
        let bbox = s(ctx, 0)?;
        let lat = num(ctx, 1)?;
        let lon = num(ctx, 2)?;
        if !all_finite(&[lat, lon]) {
            return Ok(None);
        }
        Ok(bbox_contains(&bbox, lat, lon))
    })?;
    db.create_scalar_function("geohash_neighbors", 1, flags(), |ctx| {
        Ok(geohash_neighbors(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("geohash_precision", 1, flags(), |ctx| {
        Ok(geohash_precision(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("destination_point", 4, flags(), |ctx| {
        let lat = num(ctx, 0)?;
        let lon = num(ctx, 1)?;
        let bearing = num(ctx, 2)?;
        let distance = num(ctx, 3)?;
        Ok(destination_point(lat, lon, bearing, distance))
    })?;
    db.create_scalar_function("bearing_to_compass", 1, flags(), |ctx| {
        Ok(bearing_to_compass(num(ctx, 0)?))
    })?;
    db.create_scalar_function("latlon_validate", 2, flags(), |ctx| {
        Ok(latlon_validate(num(ctx, 0)?, num(ctx, 1)?))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// True when every value is finite (neither NaN nor infinite).
fn all_finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

/// Degrees to radians.
#[inline]
fn rad(deg: f64) -> f64 {
    deg.to_radians()
}

/// Wrap a longitude into `[-180, 180)`.
#[inline]
fn norm_lon(lon: f64) -> f64 {
    if lon.is_finite() {
        (lon + 180.0).rem_euclid(360.0) - 180.0
    } else {
        lon
    }
}

/// Index of a geohash character in [`BASE32`] (case insensitive), via the
/// reverse table instead of a linear alphabet scan.
#[inline]
fn base32_index(c: char) -> Option<usize> {
    let c = c.to_ascii_lowercase();
    if c.is_ascii() {
        let index = BASE32_INDEX[c as usize];
        if index >= 0 {
            return Some(index as usize);
        }
    }
    None
}

/// Spherical great-circle distance on the mean-radius sphere, used as the
/// fallback when Vincenty's iteration does not converge (antipodal points).
fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = rad(lat1);
    let phi2 = rad(lat2);
    let sin_dphi = ((phi2 - phi1) / 2.0).sin();
    let sin_dlam = (rad(norm_lon(lon2 - lon1)) / 2.0).sin();
    let a = sin_dphi * sin_dphi + phi1.cos() * phi2.cos() * sin_dlam * sin_dlam;
    2.0 * R_EARTH * a.clamp(0.0, 1.0).sqrt().asin()
}

// ---------------------------------------------------------------------------
// Distances
// ---------------------------------------------------------------------------

/// Geodesic distance in meters on the WGS84 ellipsoid (Vincenty's inverse
/// formula).
///
/// Vincenty has no solution for nearly antipodal points, so the iteration is
/// capped and a spherical haversine is returned when it fails to converge.
/// Coincident points yield exactly `0.0` and non-finite input yields NaN.
pub fn vincenty_distance(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    // The iteration would only propagate NaN and burn all 200 rounds.
    if !all_finite(&[lat1, lon1, lat2, lon2]) {
        return f64::NAN;
    }
    let a = WGS84_A;
    let f = WGS84_F;
    let b = WGS84_B;
    // Longitude difference normalized to [-pi, pi) so that e.g. 179 vs -179
    // is a short hop, not most of the globe.
    let l = rad(norm_lon(lon2 - lon1));
    // Coincident points: equal reduced latitudes and a zero longitude
    // difference make every term of the iteration vanish.
    if l == 0.0 && lat1 == lat2 {
        return 0.0;
    }
    let one_minus_f = 1.0 - f;
    // Reduced latitudes on the auxiliary sphere.
    let u1 = (one_minus_f * rad(lat1).tan()).atan();
    let u2 = (one_minus_f * rad(lat2).tan()).atan();
    let (sin_u1, cos_u1) = u1.sin_cos();
    let (sin_u2, cos_u2) = u2.sin_cos();
    // Products of the reduced-latitude terms: loop invariants.
    let cos_u1_cos_u2 = cos_u1 * cos_u2;
    let sin_u1_sin_u2 = sin_u1 * sin_u2;
    let two_sin_u1_sin_u2 = 2.0 * sin_u1_sin_u2;
    let sin_u1_cos_u2 = sin_u1 * cos_u2;
    let cos_u1_sin_u2 = cos_u1 * sin_u2;
    let f_over_16 = f / 16.0;

    let mut lambda = l;
    // sin/cos are recomputed only when lambda actually changed: the pair for
    // the next round is evaluated after the convergence test, so the last
    // (unused) one is never computed.
    let (mut sin_lambda, mut cos_lambda) = lambda.sin_cos();
    let mut sin_sigma = 0.0f64;
    let mut cos_sigma = 1.0f64;
    let mut sigma = 0.0f64;
    let mut cos_sq_alpha = 0.0f64;
    let mut cos2_sigma_m = 0.0f64;
    let mut converged = false;
    for _ in 0..200 {
        let t1 = cos_u2 * sin_lambda;
        let t2 = cos_u1_sin_u2 - sin_u1_cos_u2 * cos_lambda;
        sin_sigma = (t1 * t1 + t2 * t2).sqrt();
        if sin_sigma == 0.0 {
            // Coincident points (also covers a normalized zero difference).
            return 0.0;
        }
        cos_sigma = sin_u1_sin_u2 + cos_u1_cos_u2 * cos_lambda;
        sigma = sin_sigma.atan2(cos_sigma);
        let sin_alpha = cos_u1_cos_u2 * sin_lambda / sin_sigma;
        cos_sq_alpha = 1.0 - sin_alpha * sin_alpha;
        // Equatorial lines have cos^2(alpha) = 0; avoid dividing by zero.
        cos2_sigma_m = if cos_sq_alpha > 1e-12 {
            cos_sigma - two_sin_u1_sin_u2 / cos_sq_alpha
        } else {
            0.0
        };
        let c = f_over_16 * cos_sq_alpha * (4.0 + f * (4.0 - 3.0 * cos_sq_alpha));
        let lambda_prev = lambda;
        lambda = l
            + (1.0 - c)
                * f
                * sin_alpha
                * (sigma
                    + c * sin_sigma
                        * (cos2_sigma_m
                            + c * cos_sigma * (-1.0 + 2.0 * cos2_sigma_m * cos2_sigma_m)));
        // Strict absolute convergence on the lambda increment (radians).
        if (lambda - lambda_prev).abs() < 1e-12 {
            converged = true;
            break;
        }
        (sin_lambda, cos_lambda) = lambda.sin_cos();
    }
    if !converged {
        return haversine_m(lat1, lon1, lat2, lon2);
    }

    let u_sq = cos_sq_alpha * (a * a - b * b) / (b * b);
    let big_a = 1.0 + u_sq / 16384.0 * (4096.0 + u_sq * (-768.0 + u_sq * (320.0 - 175.0 * u_sq)));
    let big_b = u_sq / 1024.0 * (256.0 + u_sq * (-128.0 + u_sq * (74.0 - 47.0 * u_sq)));
    let delta_sigma = big_b
        * sin_sigma
        * (cos2_sigma_m
            + big_b / 4.0
                * (cos_sigma * (-1.0 + 2.0 * cos2_sigma_m * cos2_sigma_m)
                    - big_b / 6.0
                        * cos2_sigma_m
                        * (-3.0 + 4.0 * sin_sigma * sin_sigma)
                        * (-3.0 + 4.0 * cos2_sigma_m * cos2_sigma_m)));
    b * big_a * (sigma - delta_sigma)
}

/// Move `distance_m` meters from a point along a great circle.
///
/// `bearing_deg` is the initial bearing (0 = north, 90 = east) and is
/// normalized; a negative distance travels backwards. The result is
/// `"lat,lon"` with the longitude wrapped into `[-180, 180)`, or NULL for a
/// non-finite argument.
pub fn destination_point(lat: f64, lon: f64, bearing_deg: f64, distance_m: f64) -> Option<String> {
    if !all_finite(&[lat, lon, bearing_deg, distance_m]) {
        return None;
    }
    let delta = distance_m / R_EARTH;
    let theta = rad(bearing_deg);
    let phi1 = rad(lat);
    let lambda1 = rad(lon);
    let (sin_phi1, cos_phi1) = phi1.sin_cos();
    let (sin_delta, cos_delta) = delta.sin_cos();
    let (sin_theta, cos_theta) = theta.sin_cos();
    // asin is only defined on [-1, 1]; rounding may push the sum just past it.
    let sin_phi2 = (sin_phi1 * cos_delta + cos_phi1 * sin_delta * cos_theta).clamp(-1.0, 1.0);
    let phi2 = sin_phi2.asin();
    let lambda2 =
        lambda1 + (sin_theta * sin_delta * cos_phi1).atan2(cos_delta - sin_phi1 * sin_phi2);
    Some(format!(
        "{},{}",
        phi2.to_degrees(),
        norm_lon(lambda2.to_degrees())
    ))
}

// ---------------------------------------------------------------------------
// Polygons
// ---------------------------------------------------------------------------

/// Parse one finite number, rejecting NaN and the infinities.
#[inline]
fn parse_finite(text: &str) -> Option<f64> {
    let value = text.trim().parse::<f64>().ok()?;
    if value.is_finite() {
        Some(value)
    } else {
        None
    }
}

/// Parse `"lat,lon"` (exactly two finite numbers, no extra fields).
fn parse_pair(segment: &str) -> Option<(f64, f64)> {
    let mut parts = segment.split(',');
    let lat = parse_finite(parts.next()?)?;
    let lon = parse_finite(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((lat, lon))
}

/// A parsed polygon ring together with its bounding box.
struct Ring {
    pts: Vec<(f64, f64)>,
    min_lat: f64,
    min_lon: f64,
    max_lat: f64,
    max_lon: f64,
}

/// Parse `"lat1,lon1;lat2,lon2;..."` into a vertex list and its bounds.
///
/// Empty segments (a trailing `;`) are ignored. At least three vertices are
/// required and every segment must hold exactly two finite numbers. The
/// bounds are collected in the same pass so callers never re-read the
/// vertices for them.
fn parse_polygon(text: &str) -> Option<Ring> {
    let mut pts = Vec::new();
    let mut min_lat = f64::INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    for segment in text.split(';') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let (lat, lon) = parse_pair(segment)?;
        min_lat = min_lat.min(lat);
        min_lon = min_lon.min(lon);
        max_lat = max_lat.max(lat);
        max_lon = max_lon.max(lon);
        pts.push((lat, lon));
    }
    if pts.len() < 3 {
        return None;
    }
    Some(Ring {
        pts,
        min_lat,
        min_lon,
        max_lat,
        max_lon,
    })
}

/// Even-odd ray casting test for a point against a polygon.
///
/// Arguments are `lat, lon` and a `"lat1,lon1;lat2,lon2;..."` polygon. The
/// ring is closed implicitly. Returns 1 inside, 0 outside and NULL when the
/// polygon cannot be parsed. Points exactly on an edge are classified by the
/// usual even-odd rule (no special boundary handling), and polygons crossing
/// the antimeridian are not supported by this planar test.
pub fn point_in_polygon(lat: f64, lon: f64, polygon: &str) -> Option<i64> {
    let ring = parse_polygon(polygon)?;
    // The ring lies inside its bounding box, so a point outside the box is
    // outside the ring and the full ray cast can be skipped. NaN coordinates
    // fail every comparison and fall through to the cast, which reports
    // outside, exactly as before.
    if lat < ring.min_lat || lat > ring.max_lat || lon < ring.min_lon || lon > ring.max_lon {
        return Some(0);
    }
    let mut inside = false;
    let mut prev = *ring.pts.last()?;
    for &(yi, xi) in &ring.pts {
        let (yj, xj) = prev;
        // The y-test guarantees yi != yj, so the division is safe.
        if (yi > lat) != (yj > lat) && lon < (xj - xi) * (lat - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        prev = (yi, xi);
    }
    Some(inside as i64)
}

/// Unit vector on the sphere for a geodetic coordinate.
fn unit_vector(lat: f64, lon: f64) -> [f64; 3] {
    let phi = rad(lat);
    let lam = rad(lon);
    let (sin_phi, cos_phi) = phi.sin_cos();
    let (sin_lam, cos_lam) = lam.sin_cos();
    [cos_phi * cos_lam, cos_phi * sin_lam, sin_phi]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

/// Approximate area of a spherical polygon in square meters.
///
/// The polygon is fanned from its first vertex and the spherical excess of
/// every triangle is summed (van Oosterom & Strackee), then scaled by the
/// mean-radius sphere. This is accurate for simple polygons much smaller
/// than a hemisphere and an approximation otherwise; self-intersecting
/// rings have no well-defined area. Returns NULL for a malformed polygon.
pub fn polygon_area(polygon: &str) -> Option<f64> {
    let ring = parse_polygon(polygon)?;
    // Fan from the first vertex, streaming the triangle vertices instead of
    // materializing every unit vector. The previous triangle's `c` is the
    // next one's `b`, so `a . c` is carried over as `a . b` instead of being
    // recomputed (the dot product is symmetric bit for bit).
    let &(lat0, lon0) = ring.pts.first()?;
    let a = unit_vector(lat0, lon0);
    let mut rest = ring.pts.iter().skip(1);
    let &(lat_b, lon_b) = rest.next()?;
    let mut b = unit_vector(lat_b, lon_b);
    let mut ab = dot(a, b);
    let mut excess = 0.0;
    for &(lat_c, lon_c) in rest {
        let c = unit_vector(lat_c, lon_c);
        let bc = dot(b, c);
        let ca = dot(c, a);
        let numerator = dot(a, cross(b, c));
        let denominator = 1.0 + ab + bc + ca;
        excess += 2.0 * numerator.atan2(denominator);
        b = c;
        ab = ca;
    }
    Some(excess.abs() * R_EARTH * R_EARTH)
}

/// Centroid direction of a spherical polygon as `"lat,lon"`.
///
/// This is the vertex centroid on the sphere: the normalized sum of the
/// vertex unit vectors. It is coordinate-free, so polygons crossing the
/// antimeridian are handled like [`polygon_area`] handles them. Returns NULL
/// for a malformed polygon and when the vertices cancel out (e.g. a ring
/// symmetric about the sphere's centre), where no direction is defined. The
/// longitude of a centroid exactly on a pole is arbitrary but finite.
pub fn polygon_centroid(polygon: &str) -> Option<String> {
    let ring = parse_polygon(polygon)?;
    let mut x = 0.0;
    let mut y = 0.0;
    let mut z = 0.0;
    for &(lat, lon) in &ring.pts {
        let v = unit_vector(lat, lon);
        x += v[0];
        y += v[1];
        z += v[2];
    }
    let norm = (x * x + y * y + z * z).sqrt();
    // A NaN-free exact cancellation is the only way to get here with a
    // non-positive norm; the small epsilon also absorbs rounding.
    if norm.is_nan() || norm <= 1e-12 {
        return None;
    }
    let lat = (z / norm).clamp(-1.0, 1.0).asin().to_degrees();
    let lon = norm_lon(y.atan2(x).to_degrees());
    Some(format!("{},{}", lat, lon))
}

/// Bounding box of a polygon as `"minlat,minlon,maxlat,maxlon"`.
///
/// Returns NULL when the polygon cannot be parsed.
pub fn bbox_of(polygon: &str) -> Option<String> {
    let ring = parse_polygon(polygon)?;
    Some(format!(
        "{},{},{},{}",
        ring.min_lat, ring.min_lon, ring.max_lat, ring.max_lon
    ))
}

/// Test a point against a `"minlat,minlon,maxlat,maxlon"` box.
///
/// Bounds are inclusive. When `minlon > maxlon` the box is assumed to wrap
/// across the antimeridian (`"0,170,10,-170"` covers 170..180 and -180..-170).
/// Returns 1 inside, 0 outside, and NULL for a malformed box or when
/// `minlat > maxlat`.
pub fn bbox_contains(bbox: &str, lat: f64, lon: f64) -> Option<i64> {
    // Single streaming parse: no intermediate Vec for the four bounds.
    let mut parts = bbox.split(',');
    let min_lat = parse_finite(parts.next()?)?;
    let min_lon = parse_finite(parts.next()?)?;
    let max_lat = parse_finite(parts.next()?)?;
    let max_lon = parse_finite(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    if min_lat > max_lat {
        return None;
    }
    if lat < min_lat || lat > max_lat {
        return Some(0);
    }
    let inside_lon = if min_lon <= max_lon {
        lon >= min_lon && lon <= max_lon
    } else {
        lon >= min_lon || lon <= max_lon
    };
    Some(inside_lon as i64)
}

// ---------------------------------------------------------------------------
// Geohashes
// ---------------------------------------------------------------------------

/// Decode a geohash into its cell bounds `(lat_min, lat_max, lon_min, lon_max)`.
///
/// Returns NULL-equivalent `None` for an empty hash or an unknown character.
fn geohash_bounds(hash: &str) -> Option<(f64, f64, f64, f64)> {
    let hash = hash.trim();
    if hash.is_empty() {
        return None;
    }
    let (mut lat_min, mut lat_max) = (-90.0f64, 90.0f64);
    let (mut lon_min, mut lon_max) = (-180.0f64, 180.0f64);
    let mut even = true;
    for c in hash.chars() {
        let idx = base32_index(c)?;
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
    Some((lat_min, lat_max, lon_min, lon_max))
}

/// Spread the low 32 bits of `x` so that bit `j` lands at bit `2j`
/// (Morton-style bit dilation).
#[inline]
fn spread_bits(x: u64) -> u64 {
    let mut x = x & 0xffff_ffff;
    x = (x | (x << 16)) & 0x0000_ffff_0000_ffff;
    x = (x | (x << 8)) & 0x00ff_00ff_00ff_00ff;
    x = (x | (x << 4)) & 0x0f0f_0f0f_0f0f_0f0f;
    x = (x | (x << 2)) & 0x3333_3333_3333_3333;
    x = (x | (x << 1)) & 0x5555_5555_5555_5555;
    x
}

/// Inverse of [`spread_bits`]: gather the even bits of `x` into the low 32.
#[inline]
fn compress_bits(x: u64) -> u64 {
    let mut x = x & 0x5555_5555_5555_5555;
    x = (x | (x >> 1)) & 0x3333_3333_3333_3333;
    x = (x | (x >> 2)) & 0x0f0f_0f0f_0f0f_0f0f;
    x = (x | (x >> 4)) & 0x00ff_00ff_00ff_00ff;
    x = (x | (x >> 8)) & 0x0000_ffff_0000_ffff;
    x = (x | (x >> 16)) & 0x0000_0000_ffff_ffff;
    x
}

/// Bit-plane neighbours for hashes of at most 12 characters (60 bits).
///
/// The cell index is simply the base32 value of the hash; the longitude and
/// latitude planes are its even and odd bits, extracted with masks. One is
/// added to a plane with plain integer arithmetic, which is exact for every
/// cell of the grid.
fn geohash_neighbors_bits(hash: &str, prec: usize) -> Option<String> {
    let total = prec * 5;
    let lon_len = total / 2 + total % 2;
    let lat_len = total / 2;
    let mut value = 0u64;
    for c in hash.chars() {
        value = (value << 5) | base32_index(c)? as u64;
    }
    // Longitude bits occupy the even interleave positions when the hash has
    // an odd number of bits, the odd ones otherwise.
    let lon_shift = if total.is_multiple_of(2) { 1 } else { 0 };
    let lat_shift = 1 - lon_shift;
    let lon_mask = (1u64 << lon_len) - 1;
    let lat_mask = (1u64 << lat_len) - 1;
    let total_mask = (1u64 << total) - 1;
    let lon = compress_bits(value >> lon_shift);
    let lat = compress_bits(value >> lat_shift);
    // Latitude clamps at the poles, longitude wraps at the antimeridian.
    let north = if lat == lat_mask { lat } else { lat + 1 };
    let south = if lat == 0 { 0 } else { lat - 1 };
    let east = (lon + 1) & lon_mask;
    let west = lon.wrapping_sub(1) & lon_mask;
    let lats = [north, south, lat, lat, north, north, south, south];
    let lons = [lon, lon, east, west, east, west, east, west];
    let mut parts = Vec::with_capacity(8);
    for (&cell_lat, &cell_lon) in lats.iter().zip(&lons) {
        let cell = ((spread_bits(cell_lon) << lon_shift) | (spread_bits(cell_lat) << lat_shift))
            & total_mask;
        let mut text = String::with_capacity(prec);
        for group in 0..prec {
            let index = ((cell >> (5 * (prec - 1 - group))) & 31) as usize;
            text.push(*BASE32.get(index)? as char);
        }
        parts.push(text);
    }
    Some(parts.join(","))
}

/// Encode a coordinate as a geohash with `prec` characters.
fn geohash_encode(lat: f64, lon: f64, prec: usize) -> String {
    let lat = lat.clamp(-90.0, 90.0);
    let lon = norm_lon(lon);
    let (mut lat_min, mut lat_max) = (-90.0f64, 90.0f64);
    let (mut lon_min, mut lon_max) = (-180.0f64, 180.0f64);
    let mut even = true;
    let mut bit = 0u8;
    let mut ch = 0usize;
    let mut out = String::with_capacity(prec);
    while out.len() < prec {
        if even {
            let mid = (lon_min + lon_max) / 2.0;
            if lon >= mid {
                ch |= 1 << (4 - bit);
                lon_min = mid;
            } else {
                lon_max = mid;
            }
        } else {
            let mid = (lat_min + lat_max) / 2.0;
            if lat >= mid {
                ch |= 1 << (4 - bit);
                lat_min = mid;
            } else {
                lat_max = mid;
            }
        }
        even = !even;
        if bit < 4 {
            bit += 1;
        } else {
            out.push(BASE32[ch] as char);
            bit = 0;
            ch = 0;
        }
    }
    out
}

/// Neighbours for hashes longer than 60 bits, via floating-point cell
/// midpoints: past 12 characters an `f64` cannot resolve a cell anyway, so
/// this keeps the historical result for those exotic hashes.
fn geohash_neighbors_float(hash: &str) -> Option<String> {
    let (lat_min, lat_max, lon_min, lon_max) = geohash_bounds(hash)?;
    let dlat = lat_max - lat_min;
    let dlon = lon_max - lon_min;
    let lat = (lat_min + lat_max) / 2.0;
    let lon = (lon_min + lon_max) / 2.0;
    let prec = hash.chars().count();
    let cell = |dy: f64, dx: f64| geohash_encode(lat + dy * dlat, lon + dx * dlon, prec);
    Some(
        [
            cell(1.0, 0.0),   // n
            cell(-1.0, 0.0),  // s
            cell(0.0, 1.0),   // e
            cell(0.0, -1.0),  // w
            cell(1.0, 1.0),   // ne
            cell(1.0, -1.0),  // nw
            cell(-1.0, 1.0),  // se
            cell(-1.0, -1.0), // sw
        ]
        .join(","),
    )
}

/// The eight neighbouring geohash cells, in the order `"n,s,e,w,ne,nw,se,sw"`.
///
/// Cells are computed at the same precision as the input. Up to 12
/// characters (60 bits, the whole practical range) the arithmetic is exact
/// bit-plane integer math; longer hashes keep the historical
/// floating-point cell midpoints. Neighbours are clamped at the poles (the
/// north neighbour of a pole cell is itself) and wrap around the
/// antimeridian. Returns NULL for an invalid geohash.
pub fn geohash_neighbors(hash: &str) -> Option<String> {
    let hash = hash.trim();
    let prec = hash.chars().count();
    if prec == 0 {
        return None;
    }
    if prec <= 12 {
        geohash_neighbors_bits(hash, prec)
    } else {
        geohash_neighbors_float(hash)
    }
}

/// Number of characters (the zoom level) of a geohash.
///
/// Returns NULL for an empty string or a character outside the base32
/// alphabet.
pub fn geohash_precision(hash: &str) -> Option<i64> {
    let hash = hash.trim();
    if hash.is_empty() {
        return None;
    }
    // One pass: validate every character and count at the same time.
    let mut count = 0i64;
    for c in hash.chars() {
        base32_index(c)?;
        count += 1;
    }
    Some(count)
}

// ---------------------------------------------------------------------------
// Misc
// ---------------------------------------------------------------------------

/// 16-wind compass name for a bearing in degrees (e.g. `0` -> `"N"`,
/// `45` -> `"NE"`), or NULL for a non-finite bearing.
pub fn bearing_to_compass(deg: f64) -> Option<&'static str> {
    if !deg.is_finite() {
        return None;
    }
    let normalized = deg.rem_euclid(360.0);
    let index = ((normalized + 11.25) / 22.5).floor() as usize % 16;
    COMPASS16.get(index).copied()
}

/// 1 when `lat` is within `[-90, 90]` and `lon` within `[-180, 180]`
/// (inclusive), 0 otherwise.
pub fn latlon_validate(lat: f64, lon: f64) -> i64 {
    let ok = lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon);
    ok as i64
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn real(db: &Connection, sql: &str) -> rusqlite::Result<f64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn integer(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Parse a `"lat,lon"` result without panicking.
    fn split_pair(value: &str) -> (f64, f64) {
        let mut it = value.split(',');
        let lat = it
            .next()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(f64::NAN);
        let lon = it
            .next()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(f64::NAN);
        (lat, lon)
    }

    /// Center of a geohash cell, NaN when the hash is invalid.
    fn cell_center(hash: &str) -> (f64, f64) {
        match geohash_bounds(hash) {
            Some((lat_min, lat_max, lon_min, lon_max)) => {
                ((lat_min + lat_max) / 2.0, (lon_min + lon_max) / 2.0)
            }
            None => (f64::NAN, f64::NAN),
        }
    }

    #[test]
    fn vincenty_is_ellipsoidal_and_falls_back() -> rusqlite::Result<()> {
        let db = db()?;
        // Coincident points are exactly zero.
        assert_eq!(
            real(&db, "select vincenty_distance(35, 139, 35, 139)")?,
            0.0
        );
        // One degree of latitude is ~110.6 km at the equator but ~111.7 km
        // at the pole: the hallmark of an ellipsoid, unlike a sphere.
        let equator = real(&db, "select vincenty_distance(0, 0, 1, 0)")?;
        let pole = real(&db, "select vincenty_distance(89, 0, 90, 0)")?;
        assert!(
            (110_500.0..110_700.0).contains(&equator),
            "equator: {equator}"
        );
        assert!((111_600.0..111_800.0).contains(&pole), "pole: {pole}");
        // Symmetry and a plausible Tokyo -> Osaka distance (~400 km).
        let ab = real(
            &db,
            "select vincenty_distance(35.68, 139.77, 34.70, 135.50)",
        )?;
        let ba = real(
            &db,
            "select vincenty_distance(34.70, 135.50, 35.68, 139.77)",
        )?;
        assert!((ab - ba).abs() < 1e-3, "asymmetric: {ab} vs {ba}");
        assert!((390_000.0..410_000.0).contains(&ab), "tokyo-osaka: {ab}");
        // Antipodal points do not converge: the haversine fallback must
        // return a finite half-circumference instead of NaN.
        let antipodal = real(&db, "select vincenty_distance(0, 0, 0, 180)")?;
        assert!(antipodal.is_finite());
        assert!(
            (20_000_000.0..20_040_000.0).contains(&antipodal),
            "antipodal: {antipodal}"
        );
        Ok(())
    }

    #[test]
    fn polygon_predicates_and_bbox() -> rusqlite::Result<()> {
        let db = db()?;
        // Concave L-shape: the notch is outside.
        let l_shape = "0,0;0,2;1,2;1,1;2,1;2,0";
        assert_eq!(
            integer(
                &db,
                &format!("select point_in_polygon(0.5, 1.5, '{}')", l_shape)
            )?,
            1
        );
        assert_eq!(
            integer(
                &db,
                &format!("select point_in_polygon(1.5, 1.5, '{}')", l_shape)
            )?,
            0
        );
        assert_eq!(
            integer(
                &db,
                &format!("select point_in_polygon(3, 3, '{}')", l_shape)
            )?,
            0
        );
        // A one-degree square around Tokyo.
        let square = "35,139;35,140;36,140;36,139";
        assert_eq!(
            text(&db, &format!("select bbox_of('{}')", square))?,
            "35,139,36,140"
        );
        assert_eq!(
            integer(&db, "select bbox_contains('35,139,36,140', 35.5, 139.5)")?,
            1
        );
        assert_eq!(
            integer(&db, "select bbox_contains('35,139,36,140', 34.9, 139.5)")?,
            0
        );
        // A box wrapping across the antimeridian.
        assert_eq!(
            integer(&db, "select bbox_contains('0,170,10,-170', 5, 175)")?,
            1
        );
        assert_eq!(
            integer(&db, "select bbox_contains('0,170,10,-170', 5, -175)")?,
            1
        );
        assert_eq!(
            integer(&db, "select bbox_contains('0,170,10,-170', 5, 0)")?,
            0
        );
        // Spherical area of the square: ~1.0e10 m^2 at 35 degrees.
        let area = real(&db, &format!("select polygon_area('{}')", square))?;
        assert!((9.5e9..1.1e10).contains(&area), "area: {area}");
        // A degenerate ring (three points on the equator, i.e. on one great
        // circle) has zero spherical excess and therefore zero area.
        let degenerate = real(&db, "select polygon_area('0,0;0,1;0,2')")?;
        assert!(degenerate < 1.0, "degenerate: {degenerate}");
        // Malformed input is NULL, never an error.
        let none: Option<String> = db.query_row("select bbox_of('nope')", [], |row| row.get(0))?;
        assert_eq!(none, None);
        let none: Option<i64> =
            db.query_row("select point_in_polygon(0, 0, '0,0;1,1')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(none, None);
        let none: Option<i64> =
            db.query_row("select bbox_contains('0,0,1', 0, 0)", [], |row| row.get(0))?;
        assert_eq!(none, None);
        Ok(())
    }

    #[test]
    fn geohash_neighbors_and_precision() -> rusqlite::Result<()> {
        let db = db()?;
        let hash = "u4pruyd";
        assert_eq!(
            integer(&db, &format!("select geohash_precision('{}')", hash))?,
            7
        );
        let neighbors = text(&db, &format!("select geohash_neighbors('{}')", hash))?;
        let parts: Vec<&str> = neighbors.split(',').collect();
        assert_eq!(parts.len(), 8);
        assert!(parts.iter().all(|p| p.chars().count() == hash.len()));
        assert!(parts.iter().all(|p| geohash_bounds(p).is_some()));
        // All eight cells are distinct at a mid-latitude location.
        let mut unique = parts.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 8);
        // North is really north, east is really east.
        let (clat, clon) = cell_center(hash);
        let (nlat, _) = cell_center(parts[0]);
        let (slat, _) = cell_center(parts[1]);
        let (_, elon) = cell_center(parts[2]);
        let (_, wlon) = cell_center(parts[3]);
        assert!(nlat > clat);
        assert!(slat < clat);
        assert!(elon > clon);
        assert!(wlon < clon);
        // Invalid input is NULL.
        let none: Option<String> =
            db.query_row("select geohash_neighbors('not-a-geohash')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(none, None);
        let none: Option<i64> =
            db.query_row("select geohash_precision('')", [], |row| row.get(0))?;
        assert_eq!(none, None);
        Ok(())
    }

    #[test]
    fn destination_compass_and_validation() -> rusqlite::Result<()> {
        let db = db()?;
        // One degree of latitude (mean sphere) north of the origin.
        let p = text(&db, "select destination_point(0, 0, 0, 111194.93)")?;
        let (lat, lon) = split_pair(&p);
        assert!((lat - 1.0).abs() < 1e-2, "lat: {lat}");
        assert!(lon.abs() < 1e-9, "lon: {lon}");
        // East along the equator.
        let p = text(&db, "select destination_point(0, 0, 90, 111194.93)")?;
        let (lat, lon) = split_pair(&p);
        assert!(lat.abs() < 1e-9, "lat: {lat}");
        assert!((lon - 1.0).abs() < 1e-2, "lon: {lon}");
        // Zero distance is the identity.
        let p = text(&db, "select destination_point(12.3, 45.6, 123, 0)")?;
        let (lat, lon) = split_pair(&p);
        assert!((lat - 12.3).abs() < 1e-12, "lat: {lat}");
        assert!((lon - 45.6).abs() < 1e-12, "lon: {lon}");
        // Compass names cover the full circle and wrap.
        assert_eq!(text(&db, "select bearing_to_compass(0)")?, "N");
        assert_eq!(text(&db, "select bearing_to_compass(22.5)")?, "NNE");
        assert_eq!(text(&db, "select bearing_to_compass(45)")?, "NE");
        assert_eq!(text(&db, "select bearing_to_compass(90)")?, "E");
        assert_eq!(text(&db, "select bearing_to_compass(180)")?, "S");
        assert_eq!(text(&db, "select bearing_to_compass(270)")?, "W");
        assert_eq!(text(&db, "select bearing_to_compass(-90)")?, "W");
        assert_eq!(text(&db, "select bearing_to_compass(360)")?, "N");
        // Coordinate range validation.
        assert_eq!(integer(&db, "select latlon_validate(35.68, 139.77)")?, 1);
        assert_eq!(integer(&db, "select latlon_validate(-90, 180)")?, 1);
        assert_eq!(integer(&db, "select latlon_validate(90.1, 0)")?, 0);
        assert_eq!(integer(&db, "select latlon_validate(0, -180.1)")?, 0);
        // Non-finite values are rejected by the helpers (NULL in SQL).
        assert_eq!(destination_point(f64::NAN, 0.0, 0.0, 1.0), None);
        assert_eq!(bearing_to_compass(f64::INFINITY), None);
        Ok(())
    }

    #[test]
    fn centroid_handles_degenerate_antimeridian_and_poles() -> rusqlite::Result<()> {
        let db = db()?;
        // A square around Tokyo: the centroid is the middle. The latitude is
        // only second-order exact (the longitude spread shrinks the
        // horizontal component by cos of half the span), the longitude is
        // exact by symmetry.
        let c = text(
            &db,
            "select polygon_centroid('35,139;35,140;36,140;36,139')",
        )?;
        let (lat, lon) = split_pair(&c);
        assert!((lat - 35.5).abs() < 1e-2, "lat: {lat}");
        assert!((lon - 139.5).abs() < 1e-9, "lon: {lon}");
        // Across the antimeridian the centroid stays near 180, not near 0.
        let c = text(
            &db,
            "select polygon_centroid('0,179;0,-179;10,-179;10,179')",
        )?;
        let (lat, lon) = split_pair(&c);
        assert!((lat - 5.0).abs() < 1e-2, "lat: {lat}");
        assert!(lon.abs() > 179.0, "lon: {lon}");
        // A ring symmetric about the sphere's centre has no centroid.
        let none: Option<String> =
            db.query_row("select polygon_centroid('0,0;0,120;0,240')", [], |row| {
                row.get(0)
            })?;
        assert_eq!(none, None);
        // A degenerate (collinear) ring still has a direction.
        let c = text(&db, "select polygon_centroid('0,0;0,1;0,2')")?;
        let (lat, lon) = split_pair(&c);
        assert!(lat.abs() < 1e-12, "lat: {lat}");
        assert!((lon - 1.0).abs() < 1e-12, "lon: {lon}");
        // A ring around the north pole resolves to the pole.
        let c = text(&db, "select polygon_centroid('89,0;89,120;89,240')")?;
        let (lat, _) = split_pair(&c);
        assert!((lat - 90.0).abs() < 1e-9, "lat: {lat}");
        // Malformed polygons are NULL, never an error.
        let none: Option<String> =
            db.query_row("select polygon_centroid('0,0;1,1')", [], |row| row.get(0))?;
        assert_eq!(none, None);
        Ok(())
    }
}
