//! 時系列解析ヘルパー。
//!
//! 配列引数は JSON の数値配列（例 `'[1,2,3]'`）で渡す。結果が配列の関数は
//! コンパクトな JSON 文字列を返す。すべての関数は決定的で、NULL 引数、空配列、
//! 計算に必要な長さに満たない配列は NULL を返す。
//!
//! - `dtw_distance(a, b)`: 動的計画法 DTW 距離（コスト `|x-y|`、Sakoe-Chiba 制約なし）。
//! - `autocorrelation(values, lag)`: ラグ付き自己相関（全体平均を引いた Pearson）。
//! - `cross_correlation(a, b, lag)`: ラグ付き相互相関（各系列の全体平均を引き、重複区間で正規化）。
//! - `moving_average(values, window)`: 後方窓の単純移動平均（同長、窓が揃う前は null）。
//! - `seasonal_decompose(values, period)`: 周期移動平均による trend / seasonal / residual。
//! - `peak_detect(values, min_height[, min_distance])`: 局所最大のインデックス。
//! - `changepoint_mean(values)`: 2 区間の平均差を最大にする分割点。
//! - `hurst_exponent(values)`: R/S 解析による Hurst 指数。
//! - `detrend(values)`: 最小二乗直線を引いた残差。
//! - `zero_crossings(values)`: 符号変化の回数。
//! - `sample_entropy(values, m, r)`: サンプルエントロピー `-ln(A/B)`。
//! - `cumulative_sum(values)`: 累積和。

use rusqlite::{functions::Context, Connection};

use crate::util::{err, flags};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("dtw_distance", 2, flags(), |ctx| {
        Ok(match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(a), Some(b)) => dtw_distance(&a, &b),
            _ => None,
        })
    })?;
    db.create_scalar_function("autocorrelation", 2, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let lag = ctx.get::<Option<i64>>(1)?;
        Ok(match (values, lag) {
            (Some(values), Some(lag)) if lag >= 0 => autocorrelation(&values, lag as usize),
            _ => None,
        })
    })?;
    db.create_scalar_function("cross_correlation", 3, flags(), |ctx| {
        Ok(
            match (
                json_vec(ctx, 0)?,
                json_vec(ctx, 1)?,
                ctx.get::<Option<i64>>(2)?,
            ) {
                (Some(a), Some(b), Some(lag)) => cross_correlation(&a, &b, lag),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("moving_average", 2, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let window = ctx.get::<Option<i64>>(1)?;
        Ok(match (values, window) {
            (Some(values), Some(window)) if window >= 1 => moving_average(&values, window as usize),
            _ => None,
        })
    })?;
    db.create_scalar_function("seasonal_decompose", 2, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let period = ctx.get::<Option<i64>>(1)?;
        Ok(match (values, period) {
            (Some(values), Some(period)) if period >= 2 => {
                seasonal_decompose(&values, period as usize)
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("peak_detect", 2, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let min_height = ctx.get::<Option<f64>>(1)?;
        Ok(match values {
            Some(values) => peak_detect(&values, min_height, 1),
            None => None,
        })
    })?;
    db.create_scalar_function("peak_detect", 3, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let min_height = ctx.get::<Option<f64>>(1)?;
        let min_distance = ctx.get::<Option<i64>>(2)?;
        Ok(match (values, min_distance) {
            (Some(values), Some(min_distance)) => peak_detect(&values, min_height, min_distance),
            _ => None,
        })
    })?;
    db.create_scalar_function("changepoint_mean", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.as_deref().and_then(changepoint_mean))
    })?;
    db.create_scalar_function("hurst_exponent", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.as_deref().and_then(hurst_exponent))
    })?;
    db.create_scalar_function("detrend", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.as_deref().and_then(detrend))
    })?;
    db.create_scalar_function("zero_crossings", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.as_deref().and_then(zero_crossings))
    })?;
    db.create_scalar_function("sample_entropy", 3, flags(), |ctx| {
        let values = json_vec(ctx, 0)?;
        let m = ctx.get::<Option<i64>>(1)?;
        let r = ctx.get::<Option<f64>>(2)?;
        Ok(match (values, m, r) {
            (Some(values), Some(m), Some(r)) if m >= 1 => sample_entropy(&values, m as usize, r),
            _ => None,
        })
    })?;
    db.create_scalar_function("cumulative_sum", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.as_deref().and_then(cumulative_sum))
    })?;
    Ok(())
}

/// JSON 数値配列引数。NULL は NULL、壊れた JSON はエラー。
fn json_vec(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<Vec<f64>>> {
    let Some(text) = ctx.get::<Option<String>>(i)? else {
        return Ok(None);
    };
    match serde_json::from_str::<Vec<f64>>(&text) {
        Ok(values) => Ok(Some(values)),
        Err(_) => Err(err("expected a JSON array of numbers, e.g. '[1,2,3]'")),
    }
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

/// 2 数列の DTW 距離。コストは `|x-y|`、経路制約なし。
///
/// 空配列、非有限値を含む配列は NULL。計算量は `O(n*m)`、作業領域は `O(m)`。
fn dtw_distance(a: &[f64], b: &[f64]) -> Option<f64> {
    if a.is_empty() || b.is_empty() || !finite(a) || !finite(b) {
        return None;
    }
    let m = b.len();
    let mut prev = vec![f64::INFINITY; m];
    let mut curr = vec![f64::INFINITY; m];
    for (i, &ai) in a.iter().enumerate() {
        for j in 0..m {
            let cost = (ai - b[j]).abs();
            let best = if i == 0 && j == 0 {
                0.0
            } else if i == 0 {
                curr[j - 1]
            } else if j == 0 {
                prev[j]
            } else {
                prev[j].min(curr[j - 1]).min(prev[j - 1])
            };
            curr[j] = best + cost;
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    Some(prev[m - 1])
}

/// 自己相関。全体平均を引き、分母は全点の平方和、分子はラグ分の重複積和。
///
/// `lag` は `1..n-1`。範囲外、長さ 2 未満、分散 0 は NULL。
fn autocorrelation(values: &[f64], lag: usize) -> Option<f64> {
    let n = values.len();
    if n < 2 || lag == 0 || lag >= n || !finite(values) {
        return None;
    }
    let center = mean(values);
    let denom: f64 = values.iter().map(|v| (v - center).powi(2)).sum();
    if denom <= 0.0 || !denom.is_finite() {
        return None;
    }
    let numer: f64 = (lag..n)
        .map(|i| (values[i] - center) * (values[i - lag] - center))
        .sum();
    Some(numer / denom)
}

/// 相互相関。各系列の全体平均を引き、重複区間の平方和で正規化する。
///
/// 正の `lag` は `a[i]` と `b[i+lag]`、負の `lag` は `a[i]` と `b[i+lag]`
/// （`i+lag >= 0` の範囲）を対応させる。重複長が 2 未満、分散 0 は NULL。
fn cross_correlation(a: &[f64], b: &[f64], lag: i64) -> Option<f64> {
    if a.len() < 2 || b.len() < 2 || !finite(a) || !finite(b) {
        return None;
    }
    let n = a.len() as i128;
    let m = b.len() as i128;
    let lag = lag as i128;
    let start = (-lag).max(0);
    let end = n.min(m - lag);
    if end - start < 2 {
        return None;
    }
    let center_a = mean(a);
    let center_b = mean(b);
    let mut numer = 0.0;
    let mut sum_a = 0.0;
    let mut sum_b = 0.0;
    for i in start..end {
        let x = a[i as usize] - center_a;
        let y = b[(i + lag) as usize] - center_b;
        numer += x * y;
        sum_a += x * x;
        sum_b += y * y;
    }
    if sum_a <= 0.0 || sum_b <= 0.0 {
        return None;
    }
    Some(numer / (sum_a.sqrt() * sum_b.sqrt()))
}

/// 後方窓の単純移動平均。出力は入力と同じ長さで、窓が揃わない先頭は null。
///
/// 例: `[1,2,3,4]`, window 2 -> `[null,1.5,2.5,3.5]`。
/// `window <= 0` または `n < window` は NULL。
fn moving_average(values: &[f64], window: usize) -> Option<String> {
    if window == 0 || values.len() < window || !finite(values) {
        return None;
    }
    let mut out = Vec::with_capacity(values.len());
    let mut sum = 0.0;
    for (i, &value) in values.iter().enumerate() {
        sum += value;
        if i >= window {
            sum -= values[i - window];
        }
        if i + 1 >= window {
            out.push(Some(sum / window as f64));
        } else {
            out.push(None);
        }
    }
    Some(serde_json::json!(out).to_string())
}

/// 中心化移動平均。奇数周期は幅 `period`、偶数周期は端点 0.5 重みの 2×period。
fn centered_moving_average(values: &[f64], period: usize) -> Vec<Option<f64>> {
    let n = values.len();
    let mut out = vec![None; n];
    if period == 0 || n < period {
        return out;
    }
    let half = period / 2;
    if period % 2 == 1 {
        for i in half..n.saturating_sub(half) {
            let sum: f64 = values[i - half..=i + half].iter().sum();
            out[i] = Some(sum / period as f64);
        }
    } else {
        for i in half..n.saturating_sub(half) {
            let mut sum = 0.5 * values[i - half] + 0.5 * values[i + half];
            for value in &values[i - half + 1..i + half] {
                sum += value;
            }
            out[i] = Some(sum / period as f64);
        }
    }
    out
}

/// 周期分解。`trend` は中心化周期移動平均（範囲外は null）。
///
/// `seasonal` は位相ごとの平均偏差を並べた長さ `period` の配列で、合計が 0 に
/// なるよう正規化する。`residual[i] = values[i] - trend[i] - seasonal[i % period]`
/// で、`trend[i]` が null の位置の residual も null。
/// `period < 2`、`n < period`、trend が 1 点も取れない場合は NULL。
fn seasonal_decompose(values: &[f64], period: usize) -> Option<String> {
    let n = values.len();
    if period < 2 || n < period || !finite(values) {
        return None;
    }
    let trend = centered_moving_average(values, period);
    if trend.iter().all(Option::is_none) {
        return None;
    }
    let mut sums = vec![0.0; period];
    let mut counts = vec![0usize; period];
    for i in 0..n {
        if let Some(t) = trend[i] {
            sums[i % period] += values[i] - t;
            counts[i % period] += 1;
        }
    }
    let mut seasonal = vec![0.0; period];
    for phase in 0..period {
        if counts[phase] > 0 {
            seasonal[phase] = sums[phase] / counts[phase] as f64;
        }
    }
    let shift = seasonal.iter().sum::<f64>() / period as f64;
    for value in &mut seasonal {
        *value -= shift;
    }
    let residual: Vec<Option<f64>> = (0..n)
        .map(|i| trend[i].map(|t| values[i] - t - seasonal[i % period]))
        .collect();
    Some(
        serde_json::json!({
            "trend": trend,
            "seasonal": seasonal,
            "residual": residual,
        })
        .to_string(),
    )
}

/// 局所最大のインデックス。両隣より厳密に大きい点だけを候補にする。
///
/// `min_height` は候補の下限（`>=`、NULL は下限なし）。`min_distance` は
/// 採用する峰同士の最小インデックス距離で、1 未満は 1 とみなす。距離が近い
/// 候補は高い峰を優先し、同高なら小さいインデックスを優先する。返す配列は
/// インデックスの昇順。`n < 3` は NULL、候補なしは `[]`。
fn peak_detect(values: &[f64], min_height: Option<f64>, min_distance: i64) -> Option<String> {
    let n = values.len();
    if n < 3 || !finite(values) {
        return None;
    }
    let min_height = min_height.unwrap_or(f64::NEG_INFINITY);
    let distance = min_distance.max(1) as usize;
    let mut candidates: Vec<usize> = (1..n - 1)
        .filter(|&i| {
            values[i] > values[i - 1] && values[i] > values[i + 1] && values[i] >= min_height
        })
        .collect();
    candidates.sort_by(|&i, &j| {
        values[j]
            .partial_cmp(&values[i])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(i.cmp(&j))
    });
    let mut accepted: Vec<usize> = Vec::new();
    for i in candidates {
        if accepted.iter().all(|&j| i.abs_diff(j) >= distance) {
            accepted.push(i);
        }
    }
    accepted.sort_unstable();
    Some(serde_json::json!(accepted).to_string())
}

/// 2 区間の平均差の絶対値を最大にする分割点 `k`（`1..n-1`）。
///
/// 左は `[0,k)`、右は `[k,n)`。最大差が並ぶ場合は最小の `k`。`n < 2` は NULL。
fn changepoint_mean(values: &[f64]) -> Option<i64> {
    let n = values.len();
    if n < 2 || !finite(values) {
        return None;
    }
    let total: f64 = values.iter().sum();
    let mut prefix = 0.0;
    let mut best_k = 1usize;
    let mut best_diff = f64::NEG_INFINITY;
    for k in 1..n {
        prefix += values[k - 1];
        let left = prefix / k as f64;
        let right = (total - prefix) / (n - k) as f64;
        let diff = (left - right).abs();
        if diff > best_diff {
            best_diff = diff;
            best_k = k;
        }
    }
    Some(best_k as i64)
}

/// R/S 解析による Hurst 指数。
///
/// 区間サイズ `8,16,32,...`（`size*2 <= n`）で非重複チャンクに分け、各チャンクの
/// `R/S` を平均する。`R` は平均を引いた累積偏差の範囲、`S` は標本標準偏差。
/// `log(size)` に対する `log(平均 R/S)` の最小二乗傾きを返す。有効なサイズが
/// 2 未満、または `n < 32` は NULL。
fn hurst_exponent(values: &[f64]) -> Option<f64> {
    let n = values.len();
    if n < 32 || !finite(values) {
        return None;
    }
    let mut points: Vec<(f64, f64)> = Vec::new();
    let mut size = 8usize;
    while size <= n / 2 {
        let chunks = n / size;
        let mut ratios = Vec::new();
        for chunk in 0..chunks {
            let window = &values[chunk * size..(chunk + 1) * size];
            let center = mean(window);
            let mut cumulative = 0.0;
            let mut min = f64::INFINITY;
            let mut max = f64::NEG_INFINITY;
            let mut squares = 0.0;
            for &value in window {
                let deviation = value - center;
                cumulative += deviation;
                min = min.min(cumulative);
                max = max.max(cumulative);
                squares += deviation * deviation;
            }
            let stddev = (squares / (size as f64 - 1.0)).sqrt();
            let range = max - min;
            if stddev > 0.0 && range > 0.0 && range.is_finite() && stddev.is_finite() {
                ratios.push(range / stddev);
            }
        }
        if !ratios.is_empty() {
            let average = ratios.iter().sum::<f64>() / ratios.len() as f64;
            if average > 0.0 {
                points.push(((size as f64).ln(), average.ln()));
            }
        }
        size *= 2;
    }
    if points.len() < 2 {
        return None;
    }
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / points.len() as f64;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / points.len() as f64;
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for (x, y) in points {
        sxx += (x - mean_x).powi(2);
        sxy += (x - mean_x) * (y - mean_y);
    }
    if sxx <= 0.0 {
        return None;
    }
    Some(sxy / sxx)
}

/// 最小二乗直線 `y = a + b*x`（`x` は 0 始まりのインデックス）を引いた残差。
///
/// 長さ 2 未満は NULL。
fn detrend(values: &[f64]) -> Option<String> {
    let n = values.len();
    if n < 2 || !finite(values) {
        return None;
    }
    let mean_x = (n - 1) as f64 / 2.0;
    let mean_y = mean(values);
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for (i, &value) in values.iter().enumerate() {
        let dx = i as f64 - mean_x;
        sxx += dx * dx;
        sxy += dx * (value - mean_y);
    }
    if sxx <= 0.0 {
        return None;
    }
    let slope = sxy / sxx;
    let intercept = mean_y - slope * mean_x;
    let out: Vec<f64> = (0..n)
        .map(|i| values[i] - (intercept + slope * i as f64))
        .collect();
    Some(serde_json::json!(out).to_string())
}

/// 符号変化の回数。0 は無視し、直前の非ゼロ符号と比べる。
///
/// 例: `[1,0,-1]` -> 1、`[1,0,2]` -> 0。長さ 2 未満は NULL。
fn zero_crossings(values: &[f64]) -> Option<i64> {
    if values.len() < 2 || !finite(values) {
        return None;
    }
    let mut last_sign = 0i8;
    let mut count = 0i64;
    for &value in values {
        let sign = if value > 0.0 {
            1
        } else if value < 0.0 {
            -1
        } else {
            0
        };
        if sign == 0 {
            continue;
        }
        if last_sign != 0 && sign != last_sign {
            count += 1;
        }
        last_sign = sign;
    }
    Some(count)
}

/// サンプルエントロピー `-ln(A/B)`。
///
/// 長さ `m` のテンプレート同士（自分自身は除く）の Chebyshev 距離が `r` 以下の
/// ペア数を `B`、長さ `m+1` のそれを `A` とする。`m < 1`、`n <= m+1`、
/// `r < 0`、`A = 0` または `B = 0` は NULL。
fn sample_entropy(values: &[f64], m: usize, r: f64) -> Option<f64> {
    let n = values.len();
    if m < 1 || n <= m + 1 || r < 0.0 || !r.is_finite() || !finite(values) {
        return None;
    }
    let matches = |length: usize| -> usize {
        let limit = n - length;
        let mut count = 0usize;
        for i in 0..=limit {
            for j in i + 1..=limit {
                if (0..length).all(|k| (values[i + k] - values[j + k]).abs() <= r) {
                    count += 1;
                }
            }
        }
        count
    };
    let b = matches(m);
    let a = matches(m + 1);
    if a == 0 || b == 0 {
        return None;
    }
    Some(-((a as f64) / (b as f64)).ln())
}

/// 累積和。空配列は NULL。
fn cumulative_sum(values: &[f64]) -> Option<String> {
    if values.is_empty() || !finite(values) {
        return None;
    }
    let mut sum = 0.0;
    let out: Vec<f64> = values
        .iter()
        .map(|&value| {
            sum += value;
            sum
        })
        .collect();
    Some(serde_json::json!(out).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Option<f64>, b: f64) -> bool {
        a.is_some_and(|a| (a - b).abs() < 1e-12)
    }

    #[test]
    fn dtw_known_distances() {
        assert_eq!(dtw_distance(&[1.0, 2.0, 3.0], &[1.0, 2.0, 3.0]), Some(0.0));
        assert_eq!(dtw_distance(&[1.0, 2.0, 3.0], &[1.0, 3.0]), Some(1.0));
        assert_eq!(dtw_distance(&[], &[1.0]), None);
    }

    #[test]
    fn autocorrelation_known_values() {
        assert!(close(autocorrelation(&[1.0, 2.0, 3.0, 4.0], 1), 0.25));
        assert!(close(autocorrelation(&[1.0, 2.0, 3.0, 4.0], 2), -0.3));
        assert_eq!(autocorrelation(&[1.0, 2.0, 3.0, 4.0], 0), None);
        assert_eq!(autocorrelation(&[1.0, 2.0, 3.0, 4.0], 4), None);
        assert_eq!(autocorrelation(&[5.0, 5.0, 5.0], 1), None);
    }

    #[test]
    fn cross_correlation_known_values() {
        assert!(close(
            cross_correlation(&[1.0, 2.0, 3.0], &[1.0, 2.0, 3.0], 0),
            1.0
        ));
        assert!(close(
            cross_correlation(&[1.0, 2.0, 3.0], &[3.0, 2.0, 1.0], 0),
            -1.0
        ));
        assert_eq!(cross_correlation(&[1.0, 2.0], &[1.0, 2.0], 10), None);
    }

    #[test]
    fn moving_average_trailing_window() {
        assert_eq!(
            moving_average(&[1.0, 2.0, 3.0, 4.0], 2).as_deref(),
            Some("[null,1.5,2.5,3.5]")
        );
        assert_eq!(
            moving_average(&[1.0, 2.0, 3.0, 4.0], 1).as_deref(),
            Some("[1.0,2.0,3.0,4.0]")
        );
        assert_eq!(moving_average(&[1.0, 2.0], 3), None);
    }

    #[test]
    fn seasonal_decomposition_of_periodic_data() {
        let values = [1.0, 2.0, 3.0, 1.0, 2.0, 3.0, 1.0, 2.0, 3.0];
        let out = seasonal_decompose(&values, 3).expect("decomposition");
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let seasonal: Vec<f64> = value["seasonal"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_f64().unwrap())
            .collect();
        assert_eq!(seasonal, vec![-1.0, 0.0, 1.0]);
        assert!(value["trend"][0].is_null());
        assert!((value["trend"][1].as_f64().unwrap() - 2.0).abs() < 1e-12);
        assert!((value["residual"][4].as_f64().unwrap()).abs() < 1e-12);
    }

    #[test]
    fn peak_detection_honours_height_and_distance() {
        assert_eq!(
            peak_detect(&[0.0, 1.0, 0.0, 2.0, 0.0], None, 1).as_deref(),
            Some("[1,3]")
        );
        assert_eq!(
            peak_detect(&[0.0, 1.0, 0.0, 2.0, 0.0], Some(1.5), 1).as_deref(),
            Some("[3]")
        );
        assert_eq!(
            peak_detect(&[0.0, 3.0, 0.0, 2.0, 0.0], None, 3).as_deref(),
            Some("[1]")
        );
        assert_eq!(
            peak_detect(&[0.0, 2.0, 2.0, 0.0], None, 1).as_deref(),
            Some("[]")
        );
        assert_eq!(peak_detect(&[1.0, 2.0], None, 1), None);
    }

    #[test]
    fn changepoint_finds_largest_mean_shift() {
        assert_eq!(
            changepoint_mean(&[1.0, 1.0, 1.0, 10.0, 10.0, 10.0]),
            Some(3)
        );
        assert_eq!(changepoint_mean(&[10.0, 10.0, 1.0, 1.0]), Some(2));
        assert_eq!(changepoint_mean(&[1.0]), None);
    }

    #[test]
    fn hurst_is_high_for_a_trend() {
        let trend: Vec<f64> = (0..64).map(|i| i as f64).collect();
        let h = hurst_exponent(&trend).expect("hurst");
        assert!(h > 0.5, "hurst = {h}");
        assert_eq!(hurst_exponent(&[1.0, 2.0, 3.0]), None);
    }

    #[test]
    fn detrend_removes_a_line() {
        let out = detrend(&[1.0, 3.0, 5.0, 7.0]).expect("detrend");
        let values: Vec<f64> = serde_json::from_str(&out).unwrap();
        assert!(values.iter().all(|v| v.abs() < 1e-12));
        assert_eq!(detrend(&[1.0]), None);
    }

    #[test]
    fn zero_crossings_ignore_zeros() {
        assert_eq!(zero_crossings(&[1.0, -1.0, 1.0, -1.0]), Some(3));
        assert_eq!(zero_crossings(&[1.0, 0.0, -1.0]), Some(1));
        assert_eq!(zero_crossings(&[1.0, 0.0, 2.0]), Some(0));
        assert_eq!(zero_crossings(&[0.0, 0.0, 1.0]), Some(0));
        assert_eq!(zero_crossings(&[1.0]), None);
    }

    #[test]
    fn sample_entropy_known_value() {
        // [1,2,1,2]: m=1 の一致ペア B=2、m=2 の一致ペア A=1 -> -ln(1/2)=ln2。
        assert!(close(
            sample_entropy(&[1.0, 2.0, 1.0, 2.0], 1, 0.0),
            2.0f64.ln()
        ));
        assert_eq!(sample_entropy(&[1.0, 2.0, 3.0], 1, 0.1), None);
        assert_eq!(sample_entropy(&[1.0, 2.0, 1.0, 2.0], 0, 0.0), None);
        assert_eq!(sample_entropy(&[1.0, 2.0, 1.0, 2.0], 1, -1.0), None);
    }

    #[test]
    fn cumulative_sum_known_values() {
        assert_eq!(
            cumulative_sum(&[1.0, 2.0, 3.0, -1.0]).as_deref(),
            Some("[1.0,3.0,6.0,5.0]")
        );
        assert_eq!(cumulative_sum(&[]), None);
    }
}
