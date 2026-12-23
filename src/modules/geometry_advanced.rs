//! Advanced planar geometry helpers.
//!
//! Points are JSON arrays `[x, y]`, point sequences are `[[x, y], ...]`.
//! Malformed input and empty sequences yield NULL. Floating-point
//! comparisons use an absolute tolerance of `1e-9`.
//!
//! - `convex_hull(points)`: convex hull as JSON (Andrew's monotone chain,
//!   counter-clockwise, collinear and duplicate points removed).
//! - `segments_intersect(p1, p2, p3, p4)`: 1 when the segments touch or cross.
//! - `polygon_contains_point(point, polygon)`: 1 inside or on the boundary.
//! - `closest_pair(points)`: `{"distance":..,"pair":[[x,y],[x,y]]}`.
//! - `line_intersection(p1, p2, p3, p4)`: `[x, y]`, NULL when parallel.
//! - `point_line_distance(point, a, b)`: distance to the infinite line `a-b`.
//! - `polygon_signed_area(polygon)`: signed shoelace area (positive counter-clockwise).
//! - `polygon_centroid_weighted(polygon)`: `[x, y]`, NULL when the area is zero.
//! - `rotate_point(point, radians, origin)`: rotation around `origin`.
//! - `circle_from_three_points(p1, p2, p3)`: `{"cx":..,"cy":..,"r":..}`.
//! - `triangle_area(p1, p2, p3)`: triangle area.
//! - `polygon_is_convex(polygon)`: 1 for a simple convex polygon.

use rusqlite::functions::Context;
use rusqlite::Connection;
use serde_json::{Number, Value};

use crate::util::{flags, num, s};

/// Absolute tolerance for floating-point comparisons.
const EPS: f64 = 1e-9;

/// A planar point.
type Point = (f64, f64);

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("convex_hull", 1, flags(), |ctx| {
        Ok(parse_points(&s(ctx, 0)?).map(|p| points_json(&convex_hull(&p))))
    })?;
    db.create_scalar_function("segments_intersect", 4, flags(), |ctx| {
        Ok(points4(ctx)?.map(|(a, b, c, d)| {
            if segments_intersect(a, b, c, d) {
                1i64
            } else {
                0i64
            }
        }))
    })?;
    db.create_scalar_function("polygon_contains_point", 2, flags(), |ctx| {
        let point = parse_point(&s(ctx, 0)?);
        let polygon = parse_points(&s(ctx, 1)?);
        Ok(match (point, polygon) {
            (Some(p), Some(poly)) => Some(if point_in_polygon(p, &poly) {
                1i64
            } else {
                0i64
            }),
            _ => None,
        })
    })?;
    db.create_scalar_function("closest_pair", 1, flags(), |ctx| {
        Ok(parse_points(&s(ctx, 0)?)
            .and_then(|p| closest_pair(&p))
            .map(|(d, a, b)| {
                format!(
                    "{{\"distance\":{},\"pair\":[{},{}]}}",
                    num_json(d),
                    point_json(a),
                    point_json(b)
                )
            }))
    })?;
    db.create_scalar_function("line_intersection", 4, flags(), |ctx| {
        Ok(points4(ctx)?
            .and_then(|(a, b, c, d)| line_intersection(a, b, c, d))
            .map(point_json))
    })?;
    db.create_scalar_function("point_line_distance", 3, flags(), |ctx| {
        let (p, a, b) = match (
            parse_point(&s(ctx, 0)?),
            parse_point(&s(ctx, 1)?),
            parse_point(&s(ctx, 2)?),
        ) {
            (Some(p), Some(a), Some(b)) => (p, a, b),
            _ => return Ok(None),
        };
        Ok(Some(point_line_distance(p, a, b)))
    })?;
    db.create_scalar_function("polygon_signed_area", 1, flags(), |ctx| {
        Ok(parse_points(&s(ctx, 0)?).map(|p| polygon_area(&p)))
    })?;
    db.create_scalar_function("polygon_centroid_weighted", 1, flags(), |ctx| {
        Ok(parse_points(&s(ctx, 0)?)
            .and_then(|p| polygon_centroid(&p))
            .map(point_json))
    })?;
    db.create_scalar_function("rotate_point", 3, flags(), |ctx| {
        let point = parse_point(&s(ctx, 0)?);
        let radians = num(ctx, 1)?;
        let origin = parse_point(&s(ctx, 2)?);
        Ok(match (point, origin) {
            (Some(p), Some(o)) => Some(point_json(rotate_point(p, radians, o))),
            _ => None,
        })
    })?;
    db.create_scalar_function("circle_from_three_points", 3, flags(), |ctx| {
        let (a, b, c) = match (
            parse_point(&s(ctx, 0)?),
            parse_point(&s(ctx, 1)?),
            parse_point(&s(ctx, 2)?),
        ) {
            (Some(a), Some(b), Some(c)) => (a, b, c),
            _ => return Ok(None),
        };
        Ok(circle_from_three_points(a, b, c).map(|(cx, cy, r)| {
            format!(
                "{{\"cx\":{},\"cy\":{},\"r\":{}}}",
                num_json(cx),
                num_json(cy),
                num_json(r)
            )
        }))
    })?;
    db.create_scalar_function("triangle_area", 3, flags(), |ctx| {
        let (a, b, c) = match (
            parse_point(&s(ctx, 0)?),
            parse_point(&s(ctx, 1)?),
            parse_point(&s(ctx, 2)?),
        ) {
            (Some(a), Some(b), Some(c)) => (a, b, c),
            _ => return Ok(None),
        };
        Ok(Some(triangle_area(a, b, c)))
    })?;
    db.create_scalar_function("polygon_is_convex", 1, flags(), |ctx| {
        Ok(parse_points(&s(ctx, 0)?).map(|p| if polygon_is_convex(&p) { 1i64 } else { 0i64 }))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// JSON input / output
// ---------------------------------------------------------------------------

/// Parses one `[x, y]` array with two finite numbers.
fn parse_point(text: &str) -> Option<Point> {
    let value: Value = serde_json::from_str(text).ok()?;
    point_from_value(&value)
}

fn point_from_value(value: &Value) -> Option<Point> {
    let items = value.as_array()?;
    if items.len() != 2 {
        return None;
    }
    let x = items[0].as_f64()?;
    let y = items[1].as_f64()?;
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((x, y))
}

/// Parses a non-empty JSON array of points.
fn parse_points(text: &str) -> Option<Vec<Point>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let items = value.as_array()?;
    if items.is_empty() {
        return None;
    }
    items.iter().map(point_from_value).collect()
}

/// Four point arguments, or NULL as soon as one is malformed.
fn points4(ctx: &Context<'_>) -> rusqlite::Result<Option<(Point, Point, Point, Point)>> {
    let mut out = [(0.0, 0.0); 4];
    for (i, slot) in out.iter_mut().enumerate() {
        match parse_point(&s(ctx, i)?) {
            Some(p) => *slot = p,
            None => return Ok(None),
        }
    }
    Ok(Some((out[0], out[1], out[2], out[3])))
}

fn num_json(value: f64) -> String {
    Number::from_f64(value)
        .map(|n| n.to_string())
        .unwrap_or_else(|| "null".to_owned())
}

fn point_json(point: Point) -> String {
    format!("[{},{}]", num_json(point.0), num_json(point.1))
}

fn points_json(points: &[Point]) -> String {
    format!(
        "[{}]",
        points
            .iter()
            .map(|&p| point_json(p))
            .collect::<Vec<_>>()
            .join(",")
    )
}

// ---------------------------------------------------------------------------
// Basic vector helpers
// ---------------------------------------------------------------------------

/// 2D cross product of `a - o` and `b - o`.
fn cross(o: Point, a: Point, b: Point) -> f64 {
    (a.0 - o.0) * (b.1 - o.1) - (a.1 - o.1) * (b.0 - o.0)
}

fn dist(a: Point, b: Point) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn lex_less(a: Point, b: Point) -> bool {
    a.0 < b.0 || (a.0 == b.0 && a.1 < b.1)
}

/// Orders a pair lexicographically so equal pairs compare equal.
fn order_pair(a: Point, b: Point) -> (Point, Point) {
    if lex_less(b, a) {
        (b, a)
    } else {
        (a, b)
    }
}

/// Lexicographic order on canonical (already ordered) pairs.
fn pair_lex_less(a: Point, b: Point, c: Point, d: Point) -> bool {
    if lex_less(a, c) {
        true
    } else if lex_less(c, a) {
        false
    } else {
        lex_less(b, d)
    }
}

// ---------------------------------------------------------------------------
// 1. Convex hull
// ---------------------------------------------------------------------------

/// Convex hull with Andrew's monotone chain.
///
/// The points are sorted and deduplicated, then the lower and upper chains
/// are built while dropping non-left turns (collinear points included).
/// The result is counter-clockwise and starts at the lexicographically
/// smallest vertex.
fn convex_hull(points: &[Point]) -> Vec<Point> {
    let mut pts = points.to_vec();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    pts.dedup_by(|a, b| (a.0 - b.0).abs() <= EPS && (a.1 - b.1).abs() <= EPS);
    if pts.len() <= 2 {
        return pts;
    }
    let mut lower: Vec<Point> = Vec::with_capacity(pts.len());
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= EPS {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::with_capacity(pts.len());
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= EPS {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

// ---------------------------------------------------------------------------
// 2. Segment intersection
// ---------------------------------------------------------------------------

/// Is `p` inside the bounding box of `a-b` (used once collinearity is known)?
fn in_box(a: Point, b: Point, p: Point) -> bool {
    p.0 >= a.0.min(b.0) - EPS
        && p.0 <= a.0.max(b.0) + EPS
        && p.1 >= a.1.min(b.1) - EPS
        && p.1 <= a.1.max(b.1) + EPS
}

/// Whether segments `a-b` and `c-d` share at least one point.
fn segments_intersect(a: Point, b: Point, c: Point, d: Point) -> bool {
    let o1 = cross(a, b, c);
    let o2 = cross(a, b, d);
    let o3 = cross(c, d, a);
    let o4 = cross(c, d, b);
    let opposite = |x: f64, y: f64| (x > EPS && y < -EPS) || (x < -EPS && y > EPS);
    if opposite(o1, o2) && opposite(o3, o4) {
        return true;
    }
    (o1.abs() <= EPS && in_box(a, b, c))
        || (o2.abs() <= EPS && in_box(a, b, d))
        || (o3.abs() <= EPS && in_box(c, d, a))
        || (o4.abs() <= EPS && in_box(c, d, b))
}

// ---------------------------------------------------------------------------
// 3. Point in polygon
// ---------------------------------------------------------------------------

fn point_on_segment(p: Point, a: Point, b: Point) -> bool {
    cross(a, b, p).abs() <= EPS && in_box(a, b, p)
}

/// Ray casting towards +x; the boundary counts as inside.
fn point_in_polygon(p: Point, polygon: &[Point]) -> bool {
    let n = polygon.len();
    if n < 3 {
        return false;
    }
    for i in 0..n {
        if point_on_segment(p, polygon[i], polygon[(i + 1) % n]) {
            return true;
        }
    }
    let mut inside = false;
    for i in 0..n {
        let a = polygon[i];
        let b = polygon[(i + 1) % n];
        if (a.1 > p.1) != (b.1 > p.1) {
            let x = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
            if p.0 < x {
                inside = !inside;
            }
        }
    }
    inside
}

// ---------------------------------------------------------------------------
// 4. Closest pair
// ---------------------------------------------------------------------------

/// Whether `(d, a, b)` beats `(bd, c, e)`: smaller distance, or an equal
/// distance with a lexicographically smaller pair.
fn better(d: f64, a: Point, b: Point, bd: f64, c: Point, e: Point) -> bool {
    if d < bd - EPS {
        true
    } else if (d - bd).abs() <= EPS {
        pair_lex_less(a, b, c, e)
    } else {
        false
    }
}

fn brute_closest(pts: &[Point]) -> Option<(f64, Point, Point)> {
    let mut best: Option<(f64, Point, Point)> = None;
    for i in 0..pts.len() {
        for j in (i + 1)..pts.len() {
            let (a, b) = order_pair(pts[i], pts[j]);
            let d = dist(a, b);
            if best.is_none_or(|(bd, bp, bq)| better(d, a, b, bd, bp, bq)) {
                best = Some((d, a, b));
            }
        }
    }
    best
}

/// Divide and conquer on points sorted by x, with a y-sorted strip.
fn closest_rec(pts: &[Point]) -> Option<(f64, Point, Point)> {
    let n = pts.len();
    if n < 2 {
        return None;
    }
    if n <= 3 {
        return brute_closest(pts);
    }
    let mid = n / 2;
    let mid_x = pts[mid].0;
    let left = closest_rec(&pts[..mid]);
    let right = closest_rec(&pts[mid..]);
    let mut best = match (left, right) {
        (Some(l), Some(r)) => {
            if better(r.0, r.1, r.2, l.0, l.1, l.2) {
                Some(r)
            } else {
                Some(l)
            }
        }
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    };
    let bd = best.map_or(f64::INFINITY, |b| b.0);
    let mut strip: Vec<Point> = pts
        .iter()
        .copied()
        .filter(|p| (p.0 - mid_x).abs() <= bd + EPS)
        .collect();
    strip.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0)));
    for i in 0..strip.len() {
        for j in (i + 1)..strip.len() {
            let dy = strip[j].1 - strip[i].1;
            if dy > bd + EPS {
                break;
            }
            let (a, b) = order_pair(strip[i], strip[j]);
            let d = dist(a, b);
            if best.is_none_or(|(bd, bp, bq)| better(d, a, b, bd, bp, bq)) {
                best = Some((d, a, b));
            }
        }
    }
    best
}

/// Closest pair of distinct points (O(n log n)), ties broken lexicographically.
fn closest_pair(points: &[Point]) -> Option<(f64, Point, Point)> {
    if points.len() < 2 {
        return None;
    }
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    closest_rec(&sorted)
}

// ---------------------------------------------------------------------------
// 5. Line intersection
// ---------------------------------------------------------------------------

/// Intersection of the infinite lines `a-b` and `c-d`; NULL when parallel.
fn line_intersection(a: Point, b: Point, c: Point, d: Point) -> Option<Point> {
    let (d1x, d1y) = (b.0 - a.0, b.1 - a.1);
    let (d2x, d2y) = (d.0 - c.0, d.1 - c.1);
    let denom = d1x * d2y - d1y * d2x;
    if denom.abs() <= EPS {
        return None;
    }
    let t = ((c.0 - a.0) * d2y - (c.1 - a.1) * d2x) / denom;
    Some((a.0 + t * d1x, a.1 + t * d1y))
}

// ---------------------------------------------------------------------------
// 6. Point-line distance
// ---------------------------------------------------------------------------

/// Distance from `p` to the infinite line through `a` and `b`.
fn point_line_distance(p: Point, a: Point, b: Point) -> f64 {
    let length = dist(a, b);
    let area2 = cross(a, b, p).abs();
    if length <= EPS {
        dist(p, a)
    } else {
        area2 / length
    }
}

// ---------------------------------------------------------------------------
// 7-8. Polygon area and centroid
// ---------------------------------------------------------------------------

/// Shoelace cross sum: twice the signed area.
fn shoelace(polygon: &[Point]) -> f64 {
    let n = polygon.len();
    let mut sum = 0.0;
    for i in 0..n {
        let a = polygon[i];
        let b = polygon[(i + 1) % n];
        sum += a.0 * b.1 - b.0 * a.1;
    }
    sum
}

/// Signed area: positive for counter-clockwise rings, negative for clockwise.
fn polygon_area(polygon: &[Point]) -> f64 {
    shoelace(polygon) / 2.0
}

/// Area-weighted centroid; NULL for a zero-area ring.
fn polygon_centroid(polygon: &[Point]) -> Option<Point> {
    let n = polygon.len();
    if n < 3 {
        return None;
    }
    let mut cross_sum = 0.0;
    let mut cx = 0.0;
    let mut cy = 0.0;
    for i in 0..n {
        let a = polygon[i];
        let b = polygon[(i + 1) % n];
        let term = a.0 * b.1 - b.0 * a.1;
        cross_sum += term;
        cx += (a.0 + b.0) * term;
        cy += (a.1 + b.1) * term;
    }
    if cross_sum.abs() <= EPS {
        return None;
    }
    // 6 * A == 3 * cross_sum.
    Some((cx / (3.0 * cross_sum), cy / (3.0 * cross_sum)))
}

// ---------------------------------------------------------------------------
// 9. Rotation
// ---------------------------------------------------------------------------

/// Rotates `p` by `radians` around `origin` (counter-clockwise).
fn rotate_point(p: Point, radians: f64, origin: Point) -> Point {
    let (sin, cos) = radians.sin_cos();
    let dx = p.0 - origin.0;
    let dy = p.1 - origin.1;
    (
        origin.0 + dx * cos - dy * sin,
        origin.1 + dx * sin + dy * cos,
    )
}

// ---------------------------------------------------------------------------
// 10. Circle through three points
// ---------------------------------------------------------------------------

/// Circumcircle `(cx, cy, r)`; NULL when the three points are collinear.
fn circle_from_three_points(a: Point, b: Point, c: Point) -> Option<(f64, f64, f64)> {
    let (x1, y1) = a;
    let (x2, y2) = b;
    let (x3, y3) = c;
    let s1 = x1 * x1 + y1 * y1;
    let s2 = x2 * x2 + y2 * y2;
    let s3 = x3 * x3 + y3 * y3;
    let d = 2.0 * (x1 * (y2 - y3) + x2 * (y3 - y1) + x3 * (y1 - y2));
    if d.abs() <= EPS {
        return None;
    }
    let cx = (s1 * (y2 - y3) + s2 * (y3 - y1) + s3 * (y1 - y2)) / d;
    let cy = (s1 * (x3 - x2) + s2 * (x1 - x3) + s3 * (x2 - x1)) / d;
    Some((cx, cy, dist((cx, cy), a)))
}

// ---------------------------------------------------------------------------
// 11. Triangle area
// ---------------------------------------------------------------------------

/// Area of the triangle `a, b, c` (always non-negative).
fn triangle_area(a: Point, b: Point, c: Point) -> f64 {
    cross(a, b, c).abs() / 2.0
}

// ---------------------------------------------------------------------------
// 12. Convexity test
// ---------------------------------------------------------------------------

/// Whether `polygon` is a simple convex ring with at least three vertices.
///
/// Consecutive duplicates are dropped first; then non-adjacent edges must not
/// intersect and every turn must have the same orientation.
fn polygon_is_convex(polygon: &[Point]) -> bool {
    let mut pts: Vec<Point> = Vec::with_capacity(polygon.len());
    for &p in polygon {
        if pts.last().is_none_or(|&q| dist(q, p) > EPS) {
            pts.push(p);
        }
    }
    while pts.len() > 1 && dist(pts[0], pts[pts.len() - 1]) <= EPS {
        pts.pop();
    }
    let n = pts.len();
    if n < 3 {
        return false;
    }
    for i in 0..n {
        for j in (i + 1)..n {
            if j == i + 1 || (i == 0 && j == n - 1) {
                continue;
            }
            if segments_intersect(pts[i], pts[(i + 1) % n], pts[j], pts[(j + 1) % n]) {
                return false;
            }
        }
    }
    let mut sign = 0i8;
    for i in 0..n {
        let turn = cross(pts[i], pts[(i + 1) % n], pts[(i + 2) % n]);
        if turn.abs() <= EPS {
            continue;
        }
        let current = if turn > 0.0 { 1 } else { -1 };
        if sign == 0 {
            sign = current;
        } else if sign != current {
            return false;
        }
    }
    sign != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(x: f64, y: f64) -> Point {
        (x, y)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-9
    }

    fn same(a: Point, b: Point) -> bool {
        close(a.0, b.0) && close(a.1, b.1)
    }

    #[test]
    fn convex_hull_of_square_drops_inside_duplicate_and_collinear() {
        let points = [
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(2.0, 2.0),
            p(0.0, 2.0),
            p(1.0, 1.0), // interior
            p(1.0, 0.0), // on an edge
            p(0.0, 0.0), // duplicate
        ];
        let hull = convex_hull(&points);
        let expected = [p(0.0, 0.0), p(2.0, 0.0), p(2.0, 2.0), p(0.0, 2.0)];
        assert_eq!(hull.len(), expected.len());
        for (got, want) in hull.iter().zip(expected.iter()) {
            assert!(same(*got, *want), "got {got:?}, want {want:?}");
        }
        // Counter-clockwise: the signed area is positive.
        assert!(polygon_area(&hull) > 0.0);
    }

    #[test]
    fn convex_hull_small_inputs() {
        assert_eq!(convex_hull(&[p(1.0, 2.0)]), vec![p(1.0, 2.0)]);
        assert_eq!(
            convex_hull(&[p(1.0, 0.0), p(0.0, 0.0)]),
            vec![p(0.0, 0.0), p(1.0, 0.0)]
        );
        // All points collinear: the two extremes remain.
        let hull = convex_hull(&[p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)]);
        assert_eq!(hull, vec![p(0.0, 0.0), p(2.0, 2.0)]);
    }

    #[test]
    fn segments_intersect_cases() {
        // Proper crossing.
        assert!(segments_intersect(
            p(0.0, 0.0),
            p(2.0, 2.0),
            p(0.0, 2.0),
            p(2.0, 0.0)
        ));
        // Shared endpoint.
        assert!(segments_intersect(
            p(0.0, 0.0),
            p(1.0, 1.0),
            p(1.0, 1.0),
            p(2.0, 0.0)
        ));
        // T-junction: an endpoint lies on the other segment.
        assert!(segments_intersect(
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(1.0, 0.0),
            p(1.0, 1.0)
        ));
        // Collinear overlap.
        assert!(segments_intersect(
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(1.0, 0.0),
            p(3.0, 0.0)
        ));
        // Disjoint, including parallel and collinear-but-separated.
        assert!(!segments_intersect(
            p(0.0, 0.0),
            p(1.0, 0.0),
            p(2.0, 1.0),
            p(2.0, 2.0)
        ));
        assert!(!segments_intersect(
            p(0.0, 0.0),
            p(1.0, 0.0),
            p(2.0, 0.0),
            p(3.0, 0.0)
        ));
    }

    #[test]
    fn point_in_polygon_inside_outside_boundary() {
        let square = [p(0.0, 0.0), p(2.0, 0.0), p(2.0, 2.0), p(0.0, 2.0)];
        assert!(point_in_polygon(p(1.0, 1.0), &square));
        assert!(!point_in_polygon(p(3.0, 3.0), &square));
        assert!(!point_in_polygon(p(-0.5, 1.0), &square));
        // Boundary: edge midpoint and a vertex both count.
        assert!(point_in_polygon(p(0.0, 1.0), &square));
        assert!(point_in_polygon(p(0.0, 0.0), &square));
        // Concave polygon: the notch is outside.
        let arrow = [
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(1.0, 1.0),
            p(2.0, 2.0),
            p(0.0, 2.0),
        ];
        assert!(!point_in_polygon(p(1.5, 1.0), &arrow));
        assert!(point_in_polygon(p(0.5, 1.0), &arrow));
        // Fewer than three vertices is never inside.
        assert!(!point_in_polygon(p(0.0, 0.0), &[p(0.0, 0.0), p(1.0, 1.0)]));
    }

    #[test]
    fn closest_pair_finds_minimum_and_breaks_ties_lexicographically() {
        let (d, a, b) = closest_pair(&[p(0.0, 0.0), p(3.0, 0.0), p(1.0, 0.0)]).unwrap();
        assert!(close(d, 1.0));
        assert!(same(a, p(0.0, 0.0)) && same(b, p(1.0, 0.0)));
        // sqrt(2) twice: the lexicographically first pair wins.
        let (d, a, b) = closest_pair(&[p(2.0, 2.0), p(1.0, 1.0), p(0.0, 0.0)]).unwrap();
        assert!(close(d, 2.0f64.sqrt()));
        assert!(same(a, p(0.0, 0.0)) && same(b, p(1.0, 1.0)));
        // A grid: neighbouring columns are distance 1 apart.
        let grid: Vec<Point> = (0..4)
            .flat_map(|i| (0..4).map(move |j| p(f64::from(i), f64::from(j))))
            .collect();
        let (d, _, _) = closest_pair(&grid).unwrap();
        assert!(close(d, 1.0));
        // Fewer than two points -> NULL.
        assert!(closest_pair(&[p(1.0, 1.0)]).is_none());
        assert!(closest_pair(&[]).is_none());
    }

    #[test]
    fn line_intersection_crossing_parallel_and_vertical() {
        let hit = line_intersection(p(0.0, 0.0), p(2.0, 2.0), p(0.0, 2.0), p(2.0, 0.0)).unwrap();
        assert!(same(hit, p(1.0, 1.0)));
        // Parallel -> NULL.
        assert!(line_intersection(p(0.0, 0.0), p(1.0, 1.0), p(0.0, 1.0), p(1.0, 2.0)).is_none());
        // Vertical and horizontal.
        let hit = line_intersection(p(0.0, -1.0), p(0.0, 1.0), p(-1.0, 1.0), p(1.0, 1.0)).unwrap();
        assert!(same(hit, p(0.0, 1.0)));
    }

    #[test]
    fn point_line_distance_examples() {
        assert!(close(
            point_line_distance(p(0.0, 1.0), p(0.0, 0.0), p(2.0, 0.0)),
            1.0
        ));
        // Distance to the diagonal y = x.
        let expect = 1.0 / 2.0f64.sqrt();
        assert!(close(
            point_line_distance(p(0.0, 1.0), p(0.0, 0.0), p(1.0, 1.0)),
            expect
        ));
        // Degenerate line: distance to the single point.
        assert!(close(
            point_line_distance(p(3.0, 4.0), p(0.0, 0.0), p(0.0, 0.0)),
            5.0
        ));
        // A point on the line has distance 0.
        assert!(close(
            point_line_distance(p(1.0, 1.0), p(0.0, 0.0), p(2.0, 2.0)),
            0.0
        ));
    }

    #[test]
    fn polygon_area_is_signed() {
        let square = [p(0.0, 0.0), p(1.0, 0.0), p(1.0, 1.0), p(0.0, 1.0)];
        assert!(close(polygon_area(&square), 1.0));
        let reversed: Vec<Point> = square.iter().rev().copied().collect();
        assert!(close(polygon_area(&reversed), -1.0));
        assert!(close(
            polygon_area(&[p(0.0, 0.0), p(2.0, 0.0), p(0.0, 2.0)]),
            2.0
        ));
        // Degenerate ring has zero area.
        assert!(close(
            polygon_area(&[p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)]),
            0.0
        ));
    }

    #[test]
    fn polygon_centroid_examples() {
        let square = [p(0.0, 0.0), p(1.0, 0.0), p(1.0, 1.0), p(0.0, 1.0)];
        let c = polygon_centroid(&square).unwrap();
        assert!(same(c, p(0.5, 0.5)));
        // Orientation does not matter for the centroid.
        let reversed: Vec<Point> = square.iter().rev().copied().collect();
        assert!(same(polygon_centroid(&reversed).unwrap(), p(0.5, 0.5)));
        // Triangle: mean of the vertices.
        let c = polygon_centroid(&[p(0.0, 0.0), p(2.0, 0.0), p(0.0, 2.0)]).unwrap();
        assert!(same(c, p(2.0 / 3.0, 2.0 / 3.0)));
        // Zero area -> NULL.
        assert!(polygon_centroid(&[p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)]).is_none());
        assert!(polygon_centroid(&[p(0.0, 0.0), p(1.0, 1.0)]).is_none());
    }

    #[test]
    fn rotate_point_quarter_turns() {
        let q = std::f64::consts::FRAC_PI_2;
        assert!(same(rotate_point(p(1.0, 0.0), q, p(0.0, 0.0)), p(0.0, 1.0)));
        // Around a non-origin pivot.
        assert!(same(rotate_point(p(2.0, 1.0), q, p(1.0, 1.0)), p(1.0, 2.0)));
        // Full turn is the identity.
        let full = std::f64::consts::TAU;
        assert!(same(
            rotate_point(p(3.0, -4.0), full, p(1.0, 2.0)),
            p(3.0, -4.0)
        ));
        // The origin itself is fixed.
        assert!(same(rotate_point(p(5.0, 5.0), q, p(5.0, 5.0)), p(5.0, 5.0)));
    }

    #[test]
    fn circle_from_three_points_examples() {
        let (cx, cy, r) = circle_from_three_points(p(1.0, 0.0), p(0.0, 1.0), p(-1.0, 0.0)).unwrap();
        assert!(close(cx, 0.0) && close(cy, 0.0) && close(r, 1.0));
        // Right triangle on the unit square: hypotenuse midpoint, r = sqrt(2)/2.
        let (cx, cy, r) = circle_from_three_points(p(0.0, 0.0), p(2.0, 0.0), p(0.0, 2.0)).unwrap();
        assert!(close(cx, 1.0) && close(cy, 1.0) && close(r, 2.0f64.sqrt()));
        // Collinear -> NULL.
        assert!(circle_from_three_points(p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)).is_none());
    }

    #[test]
    fn triangle_area_examples() {
        assert!(close(
            triangle_area(p(0.0, 0.0), p(2.0, 0.0), p(0.0, 2.0)),
            2.0
        ));
        // Orientation independent.
        assert!(close(
            triangle_area(p(0.0, 0.0), p(0.0, 2.0), p(2.0, 0.0)),
            2.0
        ));
        // Collinear -> 0.
        assert!(close(
            triangle_area(p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)),
            0.0
        ));
    }

    #[test]
    fn polygon_is_convex_examples() {
        assert!(polygon_is_convex(&[
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(2.0, 2.0),
            p(0.0, 2.0)
        ]));
        // A triangle is convex, clockwise too.
        assert!(polygon_is_convex(&[p(0.0, 0.0), p(1.0, 0.0), p(0.0, 1.0)]));
        assert!(polygon_is_convex(&[p(0.0, 1.0), p(1.0, 0.0), p(0.0, 0.0)]));
        // Collinear vertex on an edge is still convex.
        assert!(polygon_is_convex(&[
            p(0.0, 0.0),
            p(1.0, 0.0),
            p(2.0, 0.0),
            p(2.0, 2.0),
            p(0.0, 2.0)
        ]));
        // Concave arrow.
        assert!(!polygon_is_convex(&[
            p(0.0, 0.0),
            p(2.0, 0.0),
            p(1.0, 1.0),
            p(2.0, 2.0),
            p(0.0, 2.0)
        ]));
        // Self-intersecting bow tie.
        assert!(!polygon_is_convex(&[
            p(0.0, 0.0),
            p(2.0, 2.0),
            p(2.0, 0.0),
            p(0.0, 2.0)
        ]));
        // Degenerate: too few vertices or all collinear.
        assert!(!polygon_is_convex(&[p(0.0, 0.0), p(1.0, 1.0)]));
        assert!(!polygon_is_convex(&[p(0.0, 0.0), p(1.0, 1.0), p(2.0, 2.0)]));
    }

    #[test]
    fn json_parsing_accepts_only_well_formed_points() {
        assert_eq!(parse_point("[1,2]"), Some(p(1.0, 2.0)));
        assert_eq!(parse_point("[1.5,-2]"), Some(p(1.5, -2.0)));
        assert_eq!(parse_point("[1]"), None);
        assert_eq!(parse_point("[1,2,3]"), None);
        assert_eq!(parse_point("[]"), None);
        assert_eq!(parse_point("{}"), None);
        assert_eq!(parse_point("nope"), None);
        assert_eq!(
            parse_points("[[0,0],[1,1]]"),
            Some(vec![p(0.0, 0.0), p(1.0, 1.0)])
        );
        assert_eq!(parse_points("[]"), None);
        assert_eq!(parse_points("[[0,0],[1]]"), None);
        // Non-array elements are rejected too.
        assert_eq!(parse_points("[1,2]"), None);
    }
}
