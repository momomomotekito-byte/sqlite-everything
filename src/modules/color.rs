//! Color helpers: conversions between hex, RGB, HSL and CMYK strings, WCAG
//! relative luminance and contrast ratios, alpha handling, and simple color
//! mixing, lightening, darkening and distance utilities.
//!
//! Hex colors are accepted as `#rgb`, `#rrggbb`, `rgb` or `rrggbb`
//! (case-insensitive, surrounding whitespace is ignored). Invalid hex input
//! yields NULL, and NULL arguments propagate as NULL.
//!
//! All functions are deterministic and side-effect free.

use crate::util::{flags, opt_s};
use rusqlite::functions::Context;

/// Numeric (INTEGER or REAL) argument, nullable.
fn num(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<f64>> {
    ctx.get(i)
}

/// Clamp a (possibly NaN or infinite) numeric channel into 0..=255.
///
/// NaN maps to 0, +/-infinity saturates to 0/255, and finite values are
/// rounded half away from zero before clamping.
fn channel(v: f64) -> u8 {
    if v.is_nan() {
        0
    } else {
        v.round().clamp(0.0, 255.0) as u8
    }
}

/// Read the three RGB channel arguments of a call.
///
/// Returns `None` (SQL NULL) when any argument is NULL. REAL arguments are
/// accepted and rounded, INTEGER arguments are exact.
fn rgb_args(ctx: &Context<'_>) -> rusqlite::Result<Option<(u8, u8, u8)>> {
    match (num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?) {
        (Some(r), Some(g), Some(b)) => Ok(Some((channel(r), channel(g), channel(b)))),
        _ => Ok(None),
    }
}

/// Parse `#rgb`, `#rrggbb`, `rgb` or `rrggbb` into its three channels.
fn parse_hex(text: &str) -> Option<(u8, u8, u8)> {
    let t = text.trim();
    let t = t.strip_prefix('#').unwrap_or(t);
    // Every character is checked to be an ASCII hex digit before slicing, so
    // the byte offsets below always land on char boundaries.
    if !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    match t.len() {
        3 => {
            let mut it = t.chars();
            let r = it.next()?.to_digit(16)? as u8 * 17;
            let g = it.next()?.to_digit(16)? as u8 * 17;
            let b = it.next()?.to_digit(16)? as u8 * 17;
            Some((r, g, b))
        }
        6 => {
            let r = u8::from_str_radix(&t[0..2], 16).ok()?;
            let g = u8::from_str_radix(&t[2..4], 16).ok()?;
            let b = u8::from_str_radix(&t[4..6], 16).ok()?;
            Some((r, g, b))
        }
        _ => None,
    }
}

/// Format channels as a lowercase `#rrggbb` string.
fn rgb_to_hex(r: u8, g: u8, b: u8) -> String {
    format!("#{:02x}{:02x}{:02x}", r, g, b)
}

/// Convert RGB to HSL. Hue is in degrees (0..360), saturation and lightness
/// are percentages (0..100).
fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let l = (max + min) / 2.0;
    let d = max - min;
    if d == 0.0 {
        return (0.0, 0.0, l * 100.0);
    }
    // l is strictly between 0 and 1 here (l == 0 or 1 implies d == 0), so
    // the denominator below can never be zero.
    let sat = d / (1.0 - (2.0 * l - 1.0).abs());
    let h = if max == rf {
        ((gf - bf) / d).rem_euclid(6.0)
    } else if max == gf {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    (h * 60.0, sat * 100.0, l * 100.0)
}

/// Convert HSL (hue in degrees, saturation/lightness as percentages) to RGB.
///
/// Hue wraps around 360 degrees, saturation and lightness are clamped to
/// 0..100, and non-finite inputs fall back to 0.
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (u8, u8, u8) {
    let h = if h.is_finite() {
        h.rem_euclid(360.0)
    } else {
        0.0
    };
    let s = if s.is_finite() {
        (s / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let l = if l.is_finite() {
        (l / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r1, g1, b1) = match hp.floor() as i64 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to_u8 = |v: f64| -> u8 { ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8 };
    (to_u8(r1), to_u8(g1), to_u8(b1))
}

/// Format HSL components with one decimal each.
///
/// A hue that rounds up to 360 is wrapped back to 0 so the output always
/// stays in 0..360, and -0.0 is normalized to 0.0.
fn format_hsl(h: f64, s: f64, l: f64) -> String {
    let h = (h * 10.0).round() / 10.0;
    let h = if h >= 360.0 || h == 0.0 { 0.0 } else { h };
    format!("{:.1},{:.1},{:.1}", h, s, l)
}

/// Linearize one sRGB channel as defined by WCAG 2.x.
fn linearize(c: u8) -> f64 {
    let c = c as f64 / 255.0;
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance of an RGB color (0..1).
fn luminance(r: u8, g: u8, b: u8) -> f64 {
    let lum = 0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b);
    lum.clamp(0.0, 1.0)
}

/// `"r,g,b"` for a valid hex color, NULL otherwise.
fn hex_to_rgb(hex: &str) -> Option<String> {
    parse_hex(hex).map(|(r, g, b)| format!("{},{},{}", r, g, b))
}

/// WCAG relative luminance (0..1) for a valid hex color, NULL otherwise.
fn hex_luminance(hex: &str) -> Option<f64> {
    let (r, g, b) = parse_hex(hex)?;
    Some(luminance(r, g, b))
}

/// WCAG contrast ratio (1..21) between two valid hex colors, NULL otherwise.
fn contrast_ratio(a: &str, b: &str) -> Option<f64> {
    let la = hex_luminance(a)?;
    let lb = hex_luminance(b)?;
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    // The ratio is mathematically within 1..=21; clamping removes the last
    // floating-point ulp so callers can rely on the documented range.
    Some(((hi + 0.05) / (lo + 0.05)).clamp(1.0, 21.0))
}

/// Blend two hex colors; `t` = 0 returns the first color, `t` = 1 the second.
fn mix_color(a: &str, b: &str, t: f64) -> Option<String> {
    let (r1, g1, b1) = parse_hex(a)?;
    let (r2, g2, b2) = parse_hex(b)?;
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let blend = |x: u8, y: u8| -> u8 {
        (x as f64 + (y as f64 - x as f64) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Some(rgb_to_hex(blend(r1, r2), blend(g1, g2), blend(b1, b2)))
}

/// Move a color's HSL lightness by `sign * amount` (amount 0..1), keeping
/// hue and saturation. Used by `lighten` (sign = 1) and `darken` (sign = -1).
fn adjust_lightness(hex: &str, amount: f64, sign: f64) -> Option<String> {
    let (r, g, b) = parse_hex(hex)?;
    let (h, sat, l) = rgb_to_hsl(r, g, b);
    let amount = if amount.is_finite() {
        amount.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let l = (l + sign * amount * 100.0).clamp(0.0, 100.0);
    let (r, g, b) = hsl_to_rgb(h, sat, l);
    Some(rgb_to_hex(r, g, b))
}

/// True when the text is a valid `#rgb` / `#rrggbb` / `rgb` / `rrggbb` color.
fn is_hex_color(text: &str) -> bool {
    parse_hex(text).is_some()
}

/// Convert RGB to CMYK percentages (0..100).
fn rgb_to_cmyk(r: u8, g: u8, b: u8) -> (f64, f64, f64, f64) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let k = 1.0 - rf.max(gf).max(bf);
    if k >= 1.0 {
        // Pure black: the chromatic components are undefined, report 0.
        return (0.0, 0.0, 0.0, 100.0);
    }
    let d = 1.0 - k;
    let c = (1.0 - rf - k) / d;
    let m = (1.0 - gf - k) / d;
    let y = (1.0 - bf - k) / d;
    (c * 100.0, m * 100.0, y * 100.0, k * 100.0)
}

/// Normalize a percentage argument (0..100) into 0..1.
fn pct(v: f64) -> f64 {
    if v.is_finite() {
        (v / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Convert CMYK percentages (0..100) to RGB.
///
/// Uses the multiplicative form, so `k = 100` yields black without any
/// division by zero.
fn cmyk_to_rgb(c: f64, m: f64, y: f64, k: f64) -> (u8, u8, u8) {
    let c = pct(c);
    let m = pct(m);
    let y = pct(y);
    let k = pct(k);
    let to_u8 = |v: f64| -> u8 { (v * 255.0).round().clamp(0.0, 255.0) as u8 };
    (
        to_u8((1.0 - c) * (1.0 - k)),
        to_u8((1.0 - m) * (1.0 - k)),
        to_u8((1.0 - y) * (1.0 - k)),
    )
}

/// Append an alpha channel to a hex color, producing `#rrggbbaa`.
///
/// `alpha` is 0..1 (clamped); NaN falls back to 0 (fully transparent).
fn hex_alpha(hex: &str, alpha: f64) -> Option<String> {
    let (r, g, b) = parse_hex(hex)?;
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let a = (a * 255.0).round() as u8;
    Some(format!("#{:02x}{:02x}{:02x}{:02x}", r, g, b, a))
}

/// Pick `#000000` or `#ffffff`, whichever has the higher WCAG contrast with
/// the given background color.
fn best_text_color(hex: &str) -> Option<&'static str> {
    let (r, g, b) = parse_hex(hex)?;
    let lum = luminance(r, g, b);
    let on_black = (lum + 0.05) / 0.05;
    let on_white = 1.05 / (lum + 0.05);
    Some(if on_black >= on_white {
        "#000000"
    } else {
        "#ffffff"
    })
}

/// Euclidean distance between two colors in sRGB space (0..~441.67).
fn color_distance(a: &str, b: &str) -> Option<f64> {
    let (r1, g1, b1) = parse_hex(a)?;
    let (r2, g2, b2) = parse_hex(b)?;
    let dr = r1 as f64 - r2 as f64;
    let dg = g1 as f64 - g2 as f64;
    let db = b1 as f64 - b2 as f64;
    Some((dr * dr + dg * dg + db * db).sqrt())
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("hex_to_rgb", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|hex| hex_to_rgb(&hex)))
    })?;
    db.create_scalar_function("rgb_to_hex", 3, flags(), |ctx| {
        Ok(rgb_args(ctx)?.map(|(r, g, b)| rgb_to_hex(r, g, b)))
    })?;
    db.create_scalar_function("rgb_to_hsl", 3, flags(), |ctx| {
        Ok(rgb_args(ctx)?.map(|(r, g, b)| {
            let (h, s, l) = rgb_to_hsl(r, g, b);
            format_hsl(h, s, l)
        }))
    })?;
    db.create_scalar_function("hsl_to_rgb", 3, flags(), |ctx| {
        Ok(match (num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?) {
            (Some(h), Some(s), Some(l)) => {
                let (r, g, b) = hsl_to_rgb(h, s, l);
                Some(rgb_to_hex(r, g, b))
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("hex_luminance", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|hex| hex_luminance(&hex)))
    })?;
    db.create_scalar_function("contrast_ratio", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => contrast_ratio(&a, &b),
            _ => None,
        })
    })?;
    db.create_scalar_function("mix_color", 3, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?, num(ctx, 2)?) {
            (Some(a), Some(b), Some(t)) => mix_color(&a, &b, t),
            _ => None,
        })
    })?;
    db.create_scalar_function("lighten", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, num(ctx, 1)?) {
            (Some(hex), Some(amount)) => adjust_lightness(&hex, amount, 1.0),
            _ => None,
        })
    })?;
    db.create_scalar_function("darken", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, num(ctx, 1)?) {
            (Some(hex), Some(amount)) => adjust_lightness(&hex, amount, -1.0),
            _ => None,
        })
    })?;
    db.create_scalar_function("is_hex_color", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|hex| is_hex_color(&hex)))
    })?;

    // Extended conversions and palette helpers.
    db.create_scalar_function("rgb_to_cmyk", 3, flags(), |ctx| {
        Ok(rgb_args(ctx)?.map(|(r, g, b)| {
            let (c, m, y, k) = rgb_to_cmyk(r, g, b);
            format!("{:.1},{:.1},{:.1},{:.1}", c, m, y, k)
        }))
    })?;
    db.create_scalar_function("cmyk_to_rgb", 4, flags(), |ctx| {
        Ok(
            match (num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?, num(ctx, 3)?) {
                (Some(c), Some(m), Some(y), Some(k)) => {
                    let (r, g, b) = cmyk_to_rgb(c, m, y, k);
                    Some(rgb_to_hex(r, g, b))
                }
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("hex_alpha", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, num(ctx, 1)?) {
            (Some(hex), Some(alpha)) => hex_alpha(&hex, alpha),
            _ => None,
        })
    })?;
    db.create_scalar_function("best_text_color", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|hex| best_text_color(&hex)))
    })?;
    db.create_scalar_function("color_distance", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => color_distance(&a, &b),
            _ => None,
        })
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn test_db() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    #[test]
    fn hex_rgb_conversion() -> rusqlite::Result<()> {
        let db = test_db()?;
        let rgb: String = db.query_row("SELECT hex_to_rgb('#ff8000')", [], |row| row.get(0))?;
        assert_eq!(rgb, "255,128,0");
        let rgb_no_hash: String =
            db.query_row("SELECT hex_to_rgb('00ff00')", [], |row| row.get(0))?;
        assert_eq!(rgb_no_hash, "0,255,0");
        // 3-digit shorthand, mixed case and surrounding whitespace
        let short: String = db.query_row("SELECT hex_to_rgb('  #F80  ')", [], |row| row.get(0))?;
        assert_eq!(short, "255,136,0");
        let hex: String = db.query_row("SELECT rgb_to_hex(255, 128, 0)", [], |row| row.get(0))?;
        assert_eq!(hex, "#ff8000");
        let clamped: String =
            db.query_row("SELECT rgb_to_hex(300, -5, 128)", [], |row| row.get(0))?;
        assert_eq!(clamped, "#ff0080");
        // REAL arguments are accepted and rounded
        let rounded: String =
            db.query_row("SELECT rgb_to_hex(127.6, 0.4, 255.5)", [], |row| row.get(0))?;
        assert_eq!(rounded, "#8000ff");
        Ok(())
    }

    #[test]
    fn hsl_conversion() -> rusqlite::Result<()> {
        let db = test_db()?;
        let hsl: String = db.query_row("SELECT rgb_to_hsl(255, 0, 0)", [], |row| row.get(0))?;
        assert_eq!(hsl, "0.0,100.0,50.0");
        let hex: String = db.query_row("SELECT hsl_to_rgb(120, 100, 50)", [], |row| row.get(0))?;
        assert_eq!(hex, "#00ff00");
        // hue wraps around, saturation/lightness are clamped
        let wrapped: String =
            db.query_row("SELECT hsl_to_rgb(-240, 100, 50)", [], |row| row.get(0))?;
        assert_eq!(wrapped, "#00ff00");
        let gray: String = db.query_row("SELECT hsl_to_rgb(0, 0, 50)", [], |row| row.get(0))?;
        assert_eq!(gray, "#808080");
        let white: String = db.query_row("SELECT hsl_to_rgb(0, 150, 150)", [], |row| row.get(0))?;
        assert_eq!(white, "#ffffff");
        Ok(())
    }

    #[test]
    fn luminance_and_contrast() -> rusqlite::Result<()> {
        let db = test_db()?;
        let white: f64 = db.query_row("SELECT hex_luminance('#ffffff')", [], |row| row.get(0))?;
        assert!((white - 1.0).abs() < 1e-9);
        let black: f64 = db.query_row("SELECT hex_luminance('#000000')", [], |row| row.get(0))?;
        assert!(black.abs() < 1e-9);
        let ratio: f64 =
            db.query_row("SELECT contrast_ratio('#000000', '#ffffff')", [], |row| {
                row.get(0)
            })?;
        assert!((ratio - 21.0).abs() < 1e-9);
        // pure red against black: (0.2126 + 0.05) / 0.05
        let red: f64 = db.query_row("SELECT contrast_ratio('#ff0000', '#000000')", [], |row| {
            row.get(0)
        })?;
        assert!((red - 5.252).abs() < 1e-9);
        let same: f64 = db.query_row("SELECT contrast_ratio('#123456', '#123456')", [], |row| {
            row.get(0)
        })?;
        assert!((same - 1.0).abs() < 1e-12);
        Ok(())
    }

    #[test]
    fn invalid_hex_is_null_or_false() -> rusqlite::Result<()> {
        let db = test_db()?;
        let rgb: Option<String> =
            db.query_row("SELECT hex_to_rgb('not-a-color')", [], |row| row.get(0))?;
        assert_eq!(rgb, None);
        let lum: Option<f64> =
            db.query_row("SELECT hex_luminance('#zzz')", [], |row| row.get(0))?;
        assert_eq!(lum, None);
        // too short / too long
        let short: Option<String> =
            db.query_row("SELECT hex_to_rgb('#ff00')", [], |row| row.get(0))?;
        assert_eq!(short, None);
        let long: Option<String> =
            db.query_row("SELECT hex_to_rgb('#ff000011')", [], |row| row.get(0))?;
        assert_eq!(long, None);
        let ok: bool = db.query_row("SELECT is_hex_color('#ff0000')", [], |row| row.get(0))?;
        assert!(ok);
        let ok_short: bool = db.query_row("SELECT is_hex_color('#abc')", [], |row| row.get(0))?;
        assert!(ok_short);
        let bad: bool = db.query_row("SELECT is_hex_color('ff00')", [], |row| row.get(0))?;
        assert!(!bad);
        Ok(())
    }

    #[test]
    fn null_arguments_propagate() -> rusqlite::Result<()> {
        let db = test_db()?;
        let rgb: Option<String> = db.query_row("SELECT hex_to_rgb(NULL)", [], |row| row.get(0))?;
        assert_eq!(rgb, None);
        let hex: Option<String> =
            db.query_row("SELECT rgb_to_hex(NULL, 0, 0)", [], |row| row.get(0))?;
        assert_eq!(hex, None);
        let flag: Option<bool> = db.query_row("SELECT is_hex_color(NULL)", [], |row| row.get(0))?;
        assert_eq!(flag, None);
        let ratio: Option<f64> =
            db.query_row("SELECT contrast_ratio('#ffffff', NULL)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(ratio, None);
        Ok(())
    }

    #[test]
    fn mix_lighten_darken() -> rusqlite::Result<()> {
        let db = test_db()?;
        let mix: String =
            db.query_row("SELECT mix_color('#ff0000', '#0000ff', 0.5)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(mix, "#800080");
        // t is clamped to 0..1
        let mix_hi: String =
            db.query_row("SELECT mix_color('#ff0000', '#0000ff', 2.0)", [], |row| {
                row.get(0)
            })?;
        assert_eq!(mix_hi, "#0000ff");
        let light: String = db.query_row("SELECT lighten('#000000', 1.0)", [], |row| row.get(0))?;
        assert_eq!(light, "#ffffff");
        let dark: String = db.query_row("SELECT darken('#ffffff', 1.0)", [], |row| row.get(0))?;
        assert_eq!(dark, "#000000");
        // amount is clamped to 0..1
        let capped: String =
            db.query_row("SELECT lighten('#000000', 5.0)", [], |row| row.get(0))?;
        assert_eq!(capped, "#ffffff");
        let noop: String = db.query_row("SELECT darken('#ffffff', 0.0)", [], |row| row.get(0))?;
        assert_eq!(noop, "#ffffff");
        Ok(())
    }

    #[test]
    fn cmyk_conversion() -> rusqlite::Result<()> {
        let db = test_db()?;
        let cmyk: String = db.query_row("SELECT rgb_to_cmyk(255, 0, 0)", [], |row| row.get(0))?;
        assert_eq!(cmyk, "0.0,100.0,100.0,0.0");
        let hex: String =
            db.query_row("SELECT cmyk_to_rgb(0, 100, 100, 0)", [], |row| row.get(0))?;
        assert_eq!(hex, "#ff0000");
        // k = 100 must not divide by zero
        let black: String =
            db.query_row("SELECT cmyk_to_rgb(0, 0, 0, 100)", [], |row| row.get(0))?;
        assert_eq!(black, "#000000");
        let black_cmyk: String =
            db.query_row("SELECT rgb_to_cmyk(0, 0, 0)", [], |row| row.get(0))?;
        assert_eq!(black_cmyk, "0.0,0.0,0.0,100.0");
        Ok(())
    }

    #[test]
    fn alpha_best_text_and_distance() -> rusqlite::Result<()> {
        let db = test_db()?;
        let rgba: String =
            db.query_row("SELECT hex_alpha('#ff0000', 0.5)", [], |row| row.get(0))?;
        assert_eq!(rgba, "#ff000080");
        let opaque: String =
            db.query_row("SELECT hex_alpha('00ff00', 1.0)", [], |row| row.get(0))?;
        assert_eq!(opaque, "#00ff00ff");
        let on_white: String =
            db.query_row("SELECT best_text_color('#ffffff')", [], |row| row.get(0))?;
        assert_eq!(on_white, "#000000");
        let on_black: String =
            db.query_row("SELECT best_text_color('#000000')", [], |row| row.get(0))?;
        assert_eq!(on_black, "#ffffff");
        let dist: f64 = db.query_row("SELECT color_distance('#000000', '#ffffff')", [], |row| {
            row.get(0)
        })?;
        assert!((dist - (3.0f64).sqrt() * 255.0).abs() < 1e-9);
        let same: f64 = db.query_row("SELECT color_distance('#abcdef', '#abcdef')", [], |row| {
            row.get(0)
        })?;
        assert!(same.abs() < 1e-12);
        Ok(())
    }
}
