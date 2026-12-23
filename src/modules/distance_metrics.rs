//! 距離・発散メトリクス関数。
//!
//! 配列引数は JSON 配列のテキストで渡す。確率ベクトル（分布）を取る関数は
//! 0 以上の値のみを受け付け、合計で正規化してから計算する。合計が 0、
//! 負値を含む、長さが一致しない、JSON として不正、のいずれかなら NULL。
//!
//! 分布の発散・距離:
//! - `kl_divergence(p, q)`      : 正規化後の KL(P||Q)。`q_i = 0` かつ
//!   `p_i > 0` は NULL（無限大）。
//! - `js_divergence(p, q)`      : Jensen-Shannon 発散（底 2、ビット）。
//! - `hellinger_distance(p, q)`: Hellinger 距離（0..1）。
//! - `total_variation(p, q)`    : 全変動距離 `0.5 * Σ|p - q|`。
//! - `bhattacharyya(p, q)`      : Bhattacharyya 距離 `-ln(Σ√(pq))`。
//! - `chi_square_distance(p, q)`: `Σ (p - q)² / q`（`q = 0` はスキップ）。
//!
//! 数値ベクトルの距離:
//! - `wasserstein_1d(a, b)`     : 一次元 Earth Mover Distance（離散・等加重、
//!   累積分布の差の L1）。
//! - `canberra_distance(a, b)`  : `Σ |x - y| / (|x| + |y|)`（両方 0 は 0）。
//! - `bray_curtis(a, b)`        : `Σ|x - y| / Σ|x + y|`（分母 0 は NULL）。
//! - `cosine_distance(a, b)`    : `1 - cos`。ゼロベクトルは NULL。
//!
//! テキスト・集合:
//! - `tf_idf(docs)`            : 文書（文字列）の JSON 配列から TF-IDF を計算し、
//!   文書ごとに `{"term": score, ...}` の配列を返す。スムーズ化
//!   `idf = ln((1 + N) / (1 + df)) + 1`。
//! - `term_frequency(tokens)`  : トークンの JSON 配列から `{"term": count, ...}`
//!   を頻度降順・同数は語彙順で返す。
//! - `jaccard_distance(a, b)`  : 集合（JSON 配列）の `1 - |A∩B| / |A∪B|`。

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::functions::Context;
use rusqlite::Connection;

use crate::util::flags;

// ---------------------------------------------------------------------------
// 引数パース
// ---------------------------------------------------------------------------

/// JSON 数値配列を `Vec<f64>` に。要素が数値でなければ `None`。
fn parse_numbers(text: &str) -> Option<Vec<f64>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let array = value.as_array()?;
    array
        .iter()
        .map(|item| item.as_f64())
        .collect::<Option<Vec<f64>>>()
}

/// JSON 文字列配列を `Vec<String>` に。
fn parse_strings(text: &str) -> Option<Vec<String>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let array = value.as_array()?;
    array
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
}

/// 0 以上の値のみを許し、合計で正規化した確率ベクトル。
fn normalize(values: &[f64]) -> Option<Vec<f64>> {
    if values.is_empty() || values.iter().any(|v| !v.is_finite() || *v < 0.0) {
        return None;
    }
    let sum: f64 = values.iter().sum();
    if sum <= 0.0 {
        return None;
    }
    Some(values.iter().map(|v| v / sum).collect())
}

/// 長さの一致した 2 つの確率ベクトルに正規化。
fn prob_pair(p: &[f64], q: &[f64]) -> Option<(Vec<f64>, Vec<f64>)> {
    if p.len() != q.len() {
        return None;
    }
    Some((normalize(p)?, normalize(q)?))
}

/// 長さの一致した 2 つの数値ベクトル（正規化なし）。
fn vec_pair<'a>(a: &'a [f64], b: &'a [f64]) -> Option<(&'a [f64], &'a [f64])> {
    if a.is_empty() || a.len() != b.len() {
        return None;
    }
    Some((a, b))
}

// ---------------------------------------------------------------------------
// 発散・距離（純粋関数）
// ---------------------------------------------------------------------------

/// 正規化済み分布の KL ダイバージェンス（自然対数）。
fn kl_raw(p: &[f64], q: &[f64]) -> Option<f64> {
    let mut total = 0.0;
    for (&pi, &qi) in p.iter().zip(q.iter()) {
        if pi == 0.0 {
            continue;
        }
        if qi <= 0.0 {
            return None;
        }
        total += pi * (pi / qi).ln();
    }
    Some(total)
}

fn kl_divergence(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    kl_raw(&p, &q)
}

/// Jensen-Shannon 発散（底 2 のビット）。
fn js_divergence(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    let m: Vec<f64> = p.iter().zip(q.iter()).map(|(a, b)| (a + b) / 2.0).collect();
    let value = 0.5 * kl_raw(&p, &m)? + 0.5 * kl_raw(&q, &m)?;
    Some(value.max(0.0) / std::f64::consts::LN_2)
}

/// Hellinger 距離 `√(1 - Σ√(pq))`。
fn hellinger_distance(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    let bc: f64 = p.iter().zip(q.iter()).map(|(a, b)| (a * b).sqrt()).sum();
    Some((1.0 - bc).max(0.0).sqrt())
}

/// 全変動距離 `0.5 * Σ|p - q|`。
fn total_variation(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    Some(
        0.5 * p
            .iter()
            .zip(q.iter())
            .map(|(a, b)| (a - b).abs())
            .sum::<f64>(),
    )
}

/// Bhattacharyya 距離 `-ln(Σ√(pq))`。
fn bhattacharyya(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    let bc: f64 = p.iter().zip(q.iter()).map(|(a, b)| (a * b).sqrt()).sum();
    if bc <= 0.0 {
        return None;
    }
    Some(-bc.ln())
}

/// カイ二乗距離 `Σ (p - q)² / q`（`q = 0` はスキップ）。
fn chi_square_distance(p: &[f64], q: &[f64]) -> Option<f64> {
    let (p, q) = prob_pair(p, q)?;
    let mut total = 0.0;
    for (a, b) in p.iter().zip(q.iter()) {
        if *b > 0.0 {
            total += (a - b) * (a - b) / b;
        }
    }
    Some(total)
}

/// 一次元 Earth Mover Distance（等加重、累積分布の差の L1）。
fn wasserstein_1d(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.is_empty() || b.is_empty() || a.iter().chain(b).any(|v| !v.is_finite()) {
        return None;
    }
    let mut points: Vec<f64> = a.iter().chain(b.iter()).copied().collect();
    points.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    points.dedup();
    let mut total = 0.0;
    for window in points.windows(2) {
        let (x0, x1) = (window[0], window[1]);
        let fa = a.iter().filter(|&&v| v <= x0).count() as f64 / a.len() as f64;
        let fb = b.iter().filter(|&&v| v <= x0).count() as f64 / b.len() as f64;
        total += (fa - fb).abs() * (x1 - x0);
    }
    Some(total)
}

/// Canberra 距離 `Σ |x - y| / (|x| + |y|)`（両方 0 の項は 0）。
fn canberra_distance(a: &[f64], b: &[f64]) -> Option<f64> {
    let (a, b) = vec_pair(a, b)?;
    let mut total = 0.0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let denominator = x.abs() + y.abs();
        if denominator > 0.0 {
            total += (x - y).abs() / denominator;
        }
    }
    Some(total)
}

/// Bray-Curtis 距離 `Σ|x - y| / Σ|x + y|`。
fn bray_curtis(a: &[f64], b: &[f64]) -> Option<f64> {
    let (a, b) = vec_pair(a, b)?;
    let numerator: f64 = a.iter().zip(b.iter()).map(|(x, y)| (x - y).abs()).sum();
    let denominator: f64 = a.iter().zip(b.iter()).map(|(x, y)| (x + y).abs()).sum();
    if denominator <= 0.0 {
        return None;
    }
    Some(numerator / denominator)
}

/// コサイン距離 `1 - (a·b) / (|a||b|)`。
fn cosine_distance(a: &[f64], b: &[f64]) -> Option<f64> {
    let (a, b) = vec_pair(a, b)?;
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return None;
    }
    Some(1.0 - dot / (na * nb))
}

// ---------------------------------------------------------------------------
// テキスト・集合
// ---------------------------------------------------------------------------

/// 文字列の JSON 配列を JSON オブジェクトのテキストへ（キー順は安定）。
fn object_to_json(entries: &[(String, f64)]) -> String {
    let body: Vec<String> = entries
        .iter()
        .map(|(key, value)| {
            format!(
                "{}:{}",
                serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()),
                serde_json::to_string(value).unwrap_or_else(|_| "0".to_owned())
            )
        })
        .collect();
    format!("{{{}}}", body.join(","))
}

/// 文書集合の TF-IDF。文書ごとに `{"term": score, ...}` の JSON 配列。
fn tf_idf(docs: &str) -> Option<String> {
    let documents = parse_strings(docs)?;
    let tokenized: Vec<Vec<&str>> = documents
        .iter()
        .map(|doc| doc.split_whitespace().collect())
        .collect();
    let n = tokenized.len();
    let mut df: BTreeMap<&str, usize> = BTreeMap::new();
    for tokens in &tokenized {
        let unique: BTreeSet<&str> = tokens.iter().copied().collect();
        for term in unique {
            *df.entry(term).or_insert(0) += 1;
        }
    }
    let idf = |term: &str| -> f64 {
        let df = df.get(term).copied().unwrap_or(0) as f64;
        ((1.0 + n as f64) / (1.0 + df)).ln() + 1.0
    };
    let per_doc: Vec<String> = tokenized
        .iter()
        .map(|tokens| {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for token in tokens {
                *counts.entry(token).or_insert(0) += 1;
            }
            let entries: Vec<(String, f64)> = counts
                .into_iter()
                .map(|(term, count)| (term.to_owned(), count as f64 * idf(term)))
                .collect();
            object_to_json(&entries)
        })
        .collect();
    Some(format!("[{}]", per_doc.join(",")))
}

/// トークン頻度 `{"term": count, ...}`（頻度降順・同数は語彙順）。
fn term_frequency(tokens: &str) -> Option<String> {
    let tokens = parse_strings(tokens)?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for token in tokens {
        *counts.entry(token).or_insert(0) += 1;
    }
    let mut entries: Vec<(String, usize)> = counts.into_iter().collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let rendered: Vec<String> = entries
        .iter()
        .map(|(term, count)| {
            format!(
                "{}:{}",
                serde_json::to_string(term).unwrap_or_else(|_| "\"\"".to_owned()),
                count
            )
        })
        .collect();
    Some(format!("{{{}}}", rendered.join(",")))
}

/// JSON 配列を集合（要素の正規化文字列）として読む。
fn parse_set(text: &str) -> Option<BTreeSet<String>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let array = value.as_array()?;
    array
        .iter()
        .map(|item| serde_json::to_string(item).ok())
        .collect()
}

/// Jaccard 距離 `1 - |A∩B| / |A∪B|`（両方空集合なら 0）。
fn jaccard_distance(a: &str, b: &str) -> Option<f64> {
    let a = parse_set(a)?;
    let b = parse_set(b)?;
    let union = a.union(&b).count();
    if union == 0 {
        return Some(0.0);
    }
    let intersection = a.intersection(&b).count();
    Some(1.0 - intersection as f64 / union as f64)
}

// ---------------------------------------------------------------------------
// 登録
// ---------------------------------------------------------------------------

/// TEXT 引数（NULL は NULL のまま）。
fn opt_text(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    ctx.get::<Option<String>>(i)
}

/// 2 つの確率ベクトル引数。
fn prob_args(ctx: &Context<'_>) -> rusqlite::Result<Option<(Vec<f64>, Vec<f64>)>> {
    let (Some(p), Some(q)) = (opt_text(ctx, 0)?, opt_text(ctx, 1)?) else {
        return Ok(None);
    };
    let (Some(p), Some(q)) = (parse_numbers(&p), parse_numbers(&q)) else {
        return Ok(None);
    };
    Ok(prob_pair(&p, &q))
}

/// 2 つの数値ベクトル引数（長さ一致必須）。
fn vec_args(ctx: &Context<'_>) -> rusqlite::Result<Option<(Vec<f64>, Vec<f64>)>> {
    let (Some(a), Some(b)) = (opt_text(ctx, 0)?, opt_text(ctx, 1)?) else {
        return Ok(None);
    };
    let (Some(a), Some(b)) = (parse_numbers(&a), parse_numbers(&b)) else {
        return Ok(None);
    };
    Ok(vec_pair(&a, &b).map(|(a, b)| (a.to_vec(), b.to_vec())))
}

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("kl_divergence", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| kl_divergence(&p, &q)))
    })?;
    db.create_scalar_function("js_divergence", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| js_divergence(&p, &q)))
    })?;
    db.create_scalar_function("hellinger_distance", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| hellinger_distance(&p, &q)))
    })?;
    db.create_scalar_function("total_variation", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| total_variation(&p, &q)))
    })?;
    db.create_scalar_function("bhattacharyya", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| bhattacharyya(&p, &q)))
    })?;
    db.create_scalar_function("chi_square_distance", 2, flags(), |ctx| {
        Ok(prob_args(ctx)?.and_then(|(p, q)| chi_square_distance(&p, &q)))
    })?;
    db.create_scalar_function("wasserstein_1d", 2, flags(), |ctx| {
        let (Some(a), Some(b)) = (opt_text(ctx, 0)?, opt_text(ctx, 1)?) else {
            return Ok(None);
        };
        let (Some(a), Some(b)) = (parse_numbers(&a), parse_numbers(&b)) else {
            return Ok(None);
        };
        Ok(wasserstein_1d(&a, &b))
    })?;
    db.create_scalar_function("canberra_distance", 2, flags(), |ctx| {
        Ok(vec_args(ctx)?.and_then(|(a, b)| canberra_distance(&a, &b)))
    })?;
    db.create_scalar_function("bray_curtis", 2, flags(), |ctx| {
        Ok(vec_args(ctx)?.and_then(|(a, b)| bray_curtis(&a, &b)))
    })?;
    db.create_scalar_function("cosine_distance", 2, flags(), |ctx| {
        Ok(vec_args(ctx)?.and_then(|(a, b)| cosine_distance(&a, &b)))
    })?;
    db.create_scalar_function("tf_idf", 1, flags(), |ctx| {
        let Some(docs) = opt_text(ctx, 0)? else {
            return Ok(None);
        };
        Ok(tf_idf(&docs))
    })?;
    db.create_scalar_function("term_frequency", 1, flags(), |ctx| {
        let Some(tokens) = opt_text(ctx, 0)? else {
            return Ok(None);
        };
        Ok(term_frequency(&tokens))
    })?;
    db.create_scalar_function("jaccard_distance", 2, flags(), |ctx| {
        let (Some(a), Some(b)) = (opt_text(ctx, 0)?, opt_text(ctx, 1)?) else {
            return Ok(None);
        };
        Ok(jaccard_distance(&a, &b))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// テスト（純粋関数のみ。SQLite の Connection / register は呼ばない）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Option<f64>, b: f64) -> bool {
        matches!(a, Some(v) if (v - b).abs() < 1e-9)
    }

    #[test]
    fn kl_zero_for_identical() {
        assert!(close(kl_divergence(&[0.3, 0.7], &[0.3, 0.7]), 0.0));
    }

    #[test]
    fn kl_known_value_and_infinite_case() {
        // 0.5*ln(0.5/0.25) + 0.5*ln(0.5/0.75)
        let expected = 0.5 * (0.5f64 / 0.25).ln() + 0.5 * (0.5f64 / 0.75).ln();
        assert!(close(kl_divergence(&[0.5, 0.5], &[0.25, 0.75]), expected));
        // q の台にない事象は NULL（無限大）。
        assert_eq!(kl_divergence(&[0.5, 0.5], &[1.0, 0.0]), None);
    }

    #[test]
    fn kl_normalizes_and_rejects_invalid() {
        assert!(close(kl_divergence(&[1.0, 1.0], &[2.0, 2.0]), 0.0));
        assert_eq!(kl_divergence(&[0.0, 0.0], &[1.0, 0.0]), None);
        assert_eq!(kl_divergence(&[-1.0, 2.0], &[1.0, 1.0]), None);
        assert_eq!(kl_divergence(&[1.0, 1.0], &[1.0]), None);
    }

    #[test]
    fn js_is_symmetric_and_bounded() {
        let p = [0.5, 0.5];
        let q = [0.25, 0.75];
        let forward = js_divergence(&p, &q).unwrap();
        let backward = js_divergence(&q, &p).unwrap();
        assert!((forward - backward).abs() < 1e-12);
        assert!((0.0..=1.0).contains(&forward));
        assert!(close(js_divergence(&p, &p), 0.0));
        // 交わりのない分布は 1 ビット。
        assert!(close(js_divergence(&[1.0, 0.0], &[0.0, 1.0]), 1.0));
    }

    #[test]
    fn hellinger_known_values() {
        assert!(close(hellinger_distance(&[0.5, 0.5], &[0.5, 0.5]), 0.0));
        // 完全に分離した分布は 1。
        assert!(close(hellinger_distance(&[1.0, 0.0], &[0.0, 1.0]), 1.0));
        // p=[0.5,0.5], q=[0.5,0.5] 以外の既知例: [1,0] vs [0.25,0.75]
        // Σ√(pq) = √0.25 = 0.5
        let expected = (1.0f64 - 0.5).sqrt();
        assert!(close(
            hellinger_distance(&[1.0, 0.0], &[0.25, 0.75]),
            expected
        ));
    }

    #[test]
    fn wasserstein_known_values() {
        assert!(close(wasserstein_1d(&[0.0, 0.0], &[1.0, 1.0]), 1.0));
        assert!(close(wasserstein_1d(&[0.0, 1.0], &[0.0, 1.0]), 0.0));
        // 片方を 1 だけずらすと平均移動量 0.5。
        assert!(close(wasserstein_1d(&[0.0, 0.0], &[0.0, 1.0]), 0.5));
    }

    #[test]
    fn total_variation_known_values() {
        assert!(close(total_variation(&[0.5, 0.5], &[0.5, 0.5]), 0.0));
        assert!(close(total_variation(&[1.0, 0.0], &[0.0, 1.0]), 1.0));
        // [0.75,0.25] vs [0.25,0.75] -> 0.5
        assert!(close(total_variation(&[0.75, 0.25], &[0.25, 0.75]), 0.5));
    }

    #[test]
    fn bhattacharyya_known_values() {
        assert!(close(bhattacharyya(&[0.5, 0.5], &[0.5, 0.5]), 0.0));
        // [1,0] vs [0,1] は交わり 0 -> BC=0 で距離無限大 -> None ではなく -ln(0)=∞。
        // 仕様上 BC=0 は表現できないので None を返す。
        assert_eq!(bhattacharyya(&[1.0, 0.0], &[0.0, 1.0]), None);
        // Σ√(pq) = √0.5 なので距離は -ln(√0.5)
        let expected = -0.5f64.sqrt().ln();
        assert!(close(bhattacharyya(&[0.5, 0.5], &[1.0, 0.0]), expected));
    }

    #[test]
    fn chi_square_known_values() {
        assert!(close(chi_square_distance(&[0.5, 0.5], &[0.5, 0.5]), 0.0));
        // (0.5-0.25)^2/0.25 + (0.5-0.75)^2/0.75 = 0.25 + 1/12
        let expected = 0.25 + 1.0 / 12.0;
        assert!(close(
            chi_square_distance(&[0.5, 0.5], &[0.25, 0.75]),
            expected
        ));
    }

    #[test]
    fn canberra_known_values() {
        assert!(close(canberra_distance(&[1.0, 2.0], &[1.0, 2.0]), 0.0));
        // |0-0|/(0+0) は 0、|1-0|/(1+0) = 1
        assert!(close(canberra_distance(&[0.0, 1.0], &[0.0, 0.0]), 1.0));
        // |3-1|/(3+1) + |∞ は避け、|0-4|/(0+4) = 0.5 + 1 = 1.5
        assert!(close(canberra_distance(&[3.0, 0.0], &[1.0, 4.0]), 1.5));
    }

    #[test]
    fn bray_curtis_known_values() {
        assert!(close(bray_curtis(&[1.0, 2.0], &[1.0, 2.0]), 0.0));
        // Σ|1-0| / Σ|1+0| = 1
        assert!(close(bray_curtis(&[1.0, 1.0], &[0.0, 0.0]), 1.0));
        assert_eq!(bray_curtis(&[0.0, 0.0], &[0.0, 0.0]), None);
    }

    #[test]
    fn cosine_known_values() {
        assert!(close(cosine_distance(&[1.0, 2.0], &[1.0, 2.0]), 0.0));
        assert!(close(cosine_distance(&[1.0, 0.0], &[0.0, 1.0]), 1.0));
        assert!(close(cosine_distance(&[1.0, 0.0], &[-1.0, 0.0]), 2.0));
        assert_eq!(cosine_distance(&[0.0, 0.0], &[1.0, 0.0]), None);
    }

    #[test]
    fn term_frequency_orders_by_count_then_term() {
        let out = term_frequency(r#"["b","a","b","c","a","b"]"#).unwrap();
        assert_eq!(out, r#"{"b":3,"a":2,"c":1}"#);
    }

    #[test]
    fn tf_idf_shape_and_weights() {
        let out = tf_idf(r#"["a b","a c"]"#).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        let docs = parsed.as_array().unwrap();
        assert_eq!(docs.len(), 2);
        // "a" は両文書に出るので idf が低く、"b" は片方だけなので高い。
        let a0 = docs[0]["a"].as_f64().unwrap();
        let b0 = docs[0]["b"].as_f64().unwrap();
        assert!(b0 > a0);
        // 単一文書だけの語は idf = ln((1+2)/(1+1)) + 1。
        let expected_b = ((1.0 + 2.0) / (1.0 + 1.0f64)).ln() + 1.0;
        assert!((b0 - expected_b).abs() < 1e-12);
    }

    #[test]
    fn jaccard_known_values() {
        assert!(close(jaccard_distance(r#"["a","b"]"#, r#"["b","a"]"#), 0.0));
        assert!(close(jaccard_distance(r#"["a"]"#, r#"["b"]"#), 1.0));
        // {a,b} と {b,c}: 交わり 1、和 3 -> 1 - 1/3
        assert!(close(
            jaccard_distance(r#"["a","b"]"#, r#"["b","c"]"#),
            2.0 / 3.0
        ));
        assert!(close(jaccard_distance("[]", "[]"), 0.0));
    }
}
