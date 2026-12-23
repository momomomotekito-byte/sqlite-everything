//! 単位変換ヘルパー。
//!
//! - `unit_convert(value, from, to)`: `value` を `from` から `to` へ変換する。
//! - `unit_convertible(from, to)`: 変換可能なら 1、不可なら 0。
//! - `unit_kind(unit)`: 単位の種類（'length', 'mass', ...）。未知は NULL。
//! - `unit_factor(from, to)`: 係数（`value * factor`）。温度は NULL。
//! - `unit_list(kind)`: その種類の単位名の JSON 配列。未知の種類は NULL。
//!
//! 単位名は大文字小文字を区別せず、前後の空白も無視する。長さ・質量などの
//! 比例単位は SI 基準値で換算し、温度（C, F, K）だけはアフィン変換する。
//! 未知の単位や異種単位の変換は NULL を返し、`value` が NULL なら NULL を
//! 返す。単位名の引数が NULL の場合は SQL エラーになる（テキスト引数と
//! 同じ扱い）。
//!
//! すべて決定的で副作用のない関数。

use rusqlite::Connection;

use crate::util::{flags, s};

/// 1 種類の単位群。`factor` は SI 基準単位に対する倍率。
///
/// 温度の単位はアフィン変換なので倍率は持たず、`0.0` をプレースホルダとして
/// 登録する（変換は [`convert`] が種類で分岐する）。
struct UnitTable {
    kind: &'static str,
    units: &'static [(&'static str, f64)],
}

/// SI 基準値による単位表。
const UNIT_TABLE: &[UnitTable] = &[
    UnitTable {
        kind: "length",
        units: &[
            ("m", 1.0),
            ("km", 1000.0),
            ("cm", 0.01),
            ("mm", 0.001),
            ("um", 1e-6),
            ("mi", 1609.344),
            ("yd", 0.9144),
            ("ft", 0.3048),
            ("in", 0.0254),
            ("nmi", 1852.0),
        ],
    },
    UnitTable {
        kind: "mass",
        units: &[
            ("kg", 1.0),
            ("g", 0.001),
            ("mg", 1e-6),
            ("t", 1000.0),
            ("lb", 0.45359237),
            ("oz", 0.028349523125),
            ("st", 6.35029318),
        ],
    },
    UnitTable {
        kind: "temperature",
        units: &[("c", 0.0), ("f", 0.0), ("k", 0.0)],
    },
    UnitTable {
        kind: "area",
        units: &[
            ("m2", 1.0),
            ("km2", 1e6),
            ("ha", 1e4),
            ("acre", 4046.8564224),
            ("ft2", 0.09290304),
            ("in2", 0.00064516),
        ],
    },
    UnitTable {
        kind: "volume",
        units: &[
            ("l", 1.0),
            ("ml", 0.001),
            ("m3", 1000.0),
            ("gal", 3.785411784),
            ("qt", 0.946352946),
            ("pt", 0.473176473),
            ("cup", 0.2365882365),
            ("floz", 0.0295735295625),
        ],
    },
    UnitTable {
        kind: "speed",
        units: &[
            ("m/s", 1.0),
            ("km/h", 0.2777777777777778),
            ("mph", 0.44704),
            ("knot", 0.5144444444444445),
        ],
    },
    UnitTable {
        kind: "pressure",
        units: &[
            ("pa", 1.0),
            ("kpa", 1000.0),
            ("bar", 100000.0),
            ("atm", 101325.0),
            ("psi", 6894.757293168),
            ("mmhg", 133.322387415),
        ],
    },
    UnitTable {
        kind: "energy",
        units: &[
            ("j", 1.0),
            ("kj", 1000.0),
            ("cal", 4.184),
            ("kcal", 4184.0),
            ("wh", 3600.0),
            ("kwh", 3600000.0),
            ("btu", 1055.05585262),
        ],
    },
    UnitTable {
        kind: "power",
        units: &[("w", 1.0), ("kw", 1000.0), ("hp", 745.6998715822702)],
    },
    UnitTable {
        kind: "data",
        units: &[
            ("b", 1.0),
            ("kb", 1000.0),
            ("mb", 1e6),
            ("gb", 1e9),
            ("tb", 1e12),
            ("kib", 1024.0),
            ("mib", 1048576.0),
            ("gib", 1073741824.0),
            ("tib", 1099511627776.0),
        ],
    },
    UnitTable {
        kind: "angle",
        units: &[
            ("rad", 1.0),
            ("deg", 0.017453292519943295),
            ("grad", 0.015707963267948967),
            ("turn", std::f64::consts::TAU),
        ],
    },
    UnitTable {
        kind: "time",
        units: &[
            ("s", 1.0),
            ("ms", 0.001),
            ("min", 60.0),
            ("h", 3600.0),
            ("day", 86400.0),
            ("week", 604800.0),
        ],
    },
];

/// 単位名を小文字化し、前後の空白を落とす。
fn normalize(unit: &str) -> String {
    unit.trim().to_ascii_lowercase()
}

/// 単位名から種類と SI 基準倍率を引く（温度の倍率は未使用）。
fn lookup(unit: &str) -> Option<(&'static str, f64)> {
    let unit = normalize(unit);
    UNIT_TABLE.iter().find_map(|table| {
        table
            .units
            .iter()
            .find(|(name, _)| *name == unit)
            .map(|&(_, factor)| (table.kind, factor))
    })
}

/// 温度を摂氏へ。
fn to_celsius(value: f64, unit: &str) -> Option<f64> {
    match unit {
        "c" => Some(value),
        "f" => Some((value - 32.0) * 5.0 / 9.0),
        "k" => Some(value - 273.15),
        _ => None,
    }
}

/// 摂氏から温度単位へ。
fn from_celsius(celsius: f64, unit: &str) -> Option<f64> {
    match unit {
        "c" => Some(celsius),
        "f" => Some(celsius * 9.0 / 5.0 + 32.0),
        "k" => Some(celsius + 273.15),
        _ => None,
    }
}

/// 単位変換。未知の単位・異種単位なら `None`。
fn convert(value: f64, from: &str, to: &str) -> Option<f64> {
    let from = normalize(from);
    let to = normalize(to);
    let (from_kind, from_factor) = lookup(&from)?;
    let (to_kind, to_factor) = lookup(&to)?;
    if from_kind != to_kind {
        return None;
    }
    if from_kind == "temperature" {
        from_celsius(to_celsius(value, &from)?, &to)
    } else {
        Some(value * from_factor / to_factor)
    }
}

/// 変換可能か（同じ種類の既知単位どうしなら真）。
fn convertible(from: &str, to: &str) -> bool {
    match (lookup(from), lookup(to)) {
        (Some((a, _)), Some((b, _))) => a == b,
        _ => false,
    }
}

/// `value * factor` の係数。異種単位・未知の単位・温度は `None`。
fn factor(from: &str, to: &str) -> Option<f64> {
    let (from_kind, from_factor) = lookup(from)?;
    let (to_kind, to_factor) = lookup(to)?;
    if from_kind != to_kind || from_kind == "temperature" {
        None
    } else {
        Some(from_factor / to_factor)
    }
}

/// 単位の種類。未知は `None`。
fn kind(unit: &str) -> Option<&'static str> {
    lookup(unit).map(|(kind, _)| kind)
}

/// 種類に属する単位名の JSON 配列。未知の種類は `None`。
fn list(kind: &str) -> Option<String> {
    let kind = normalize(kind);
    let table = UNIT_TABLE.iter().find(|table| table.kind == kind)?;
    let names: Vec<String> = table
        .units
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect();
    Some(format!("[{}]", names.join(",")))
}

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function(
        "unit_convert",
        3,
        flags(),
        |ctx| -> rusqlite::Result<Option<f64>> {
            let value: Option<f64> = ctx.get(0)?;
            match value {
                Some(value) => Ok(convert(value, &s(ctx, 1)?, &s(ctx, 2)?)),
                None => Ok(None),
            }
        },
    )?;
    db.create_scalar_function(
        "unit_convertible",
        2,
        flags(),
        |ctx| -> rusqlite::Result<i64> {
            Ok(if convertible(&s(ctx, 0)?, &s(ctx, 1)?) {
                1
            } else {
                0
            })
        },
    )?;
    db.create_scalar_function(
        "unit_kind",
        1,
        flags(),
        |ctx| -> rusqlite::Result<Option<&'static str>> { Ok(kind(&s(ctx, 0)?)) },
    )?;
    db.create_scalar_function(
        "unit_factor",
        2,
        flags(),
        |ctx| -> rusqlite::Result<Option<f64>> { Ok(factor(&s(ctx, 0)?, &s(ctx, 1)?)) },
    )?;
    db.create_scalar_function(
        "unit_list",
        1,
        flags(),
        |ctx| -> rusqlite::Result<Option<String>> { Ok(list(&s(ctx, 0)?)) },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() <= 1e-9 * expected.abs().max(1.0)
    }

    #[test]
    fn temperature_is_affine() {
        // C -> F: 100C = 212F, F -> C: 32F = 0C, C -> K: 0C = 273.15K
        assert!(close(convert(100.0, "c", "f").unwrap(), 212.0));
        assert!(close(convert(32.0, "f", "c").unwrap(), 0.0));
        assert!(close(convert(0.0, "c", "k").unwrap(), 273.15));
        assert!(close(convert(273.15, "k", "c").unwrap(), 0.0));
        // 大文字・空白も受け付ける
        assert!(close(convert(212.0, " F ", "C").unwrap(), 100.0));
        // 温度に倍率は無い
        assert!(factor("c", "f").is_none());
    }

    #[test]
    fn length_roundtrip() {
        let meters = convert(1.0, "mi", "m").unwrap();
        assert!(close(meters, 1609.344));
        let back = convert(meters, "m", "mi").unwrap();
        assert!(close(back, 1.0));
        // 係数は value * factor で変換値と一致する
        let via_factor = 3.0 * factor("km", "m").unwrap();
        assert!(close(via_factor, convert(3.0, "km", "m").unwrap()));
    }

    #[test]
    fn incompatible_units_are_none() {
        assert!(convert(1.0, "m", "kg").is_none());
        assert!(convert(1.0, "nope", "m").is_none());
        assert!(convert(1.0, "m", "nope").is_none());
        assert!(!convertible("m", "s"));
        assert!(convertible("m", "km"));
        assert!(convertible("c", "f"));
        assert!(factor("m", "kg").is_none());
    }

    #[test]
    fn kind_and_list() {
        assert_eq!(kind("KM"), Some("length"));
        assert_eq!(kind("f"), Some("temperature"));
        assert_eq!(kind("bogus"), None);
        assert_eq!(
            list("length").unwrap(),
            "[\"m\",\"km\",\"cm\",\"mm\",\"um\",\"mi\",\"yd\",\"ft\",\"in\",\"nmi\"]"
        );
        assert!(list("bogus").is_none());
    }
}
