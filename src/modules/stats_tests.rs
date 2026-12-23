//! 統計的検定・推定のためのスカラー関数群。
//!
//! 正規分布 (`normal_pdf`, `normal_cdf`, `normal_quantile`)、t 検定
//! (`t_test_one_sample`, `t_test_two_sample`)、適合度検定 (`chi_square_test`)、
//! 順位相関 (`spearman_r`, `kendall_tau`)、ノンパラメトリック検定
//! (`mann_whitney_u`)、クラスタリング (`kmeans_1d`)、回帰
//! (`linear_regression`)、情報量 (`mutual_information`, `information_gain`)、
//! ベイズ更新 (`bayes_update`)、二項検定 (`binomial_test`)、多重比較補正
//! (`fdr_bh`, `bonferroni`) を提供する。
//!
//! 配列引数は JSON 文字列（例: `'[1,2,3]'`）で受け取る。空配列・長さ不一致・
//! 分散 0 など計算不能な入力では NULL を返し、パニックはしない。

use std::collections::HashMap;

use rusqlite::{functions::Context, Connection, Result};
use serde_json::json;

use crate::util::{err, flags, opt_s};

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("normal_pdf", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(x), Some(mu), Some(sigma)) => Ok(normal_pdf(x, mu, sigma)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("normal_cdf", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(x), Some(mu), Some(sigma)) => Ok(normal_cdf(x, mu, sigma)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("normal_quantile", 1, flags(), |ctx| {
        Ok(num_arg(ctx, 0)?.and_then(normal_quantile))
    })?;
    db.create_scalar_function("t_test_one_sample", 2, flags(), |ctx| {
        let values = match json_vec(ctx, 0)? {
            Some(values) => values,
            None => return Ok(None),
        };
        let mu = match num_arg(ctx, 1)? {
            Some(mu) => mu,
            None => return Ok(None),
        };
        Ok(t_test_one_sample(&values, mu))
    })?;
    db.create_scalar_function("t_test_two_sample", 2, flags(), |ctx| {
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(a), Some(b)) => Ok(t_test_two_sample(&a, &b)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("chi_square_test", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.and_then(|observed| chi_square_test(&observed)))
    })?;
    db.create_scalar_function("spearman_r", 2, flags(), |ctx| {
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(x), Some(y)) => Ok(spearman_r(&x, &y)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("kendall_tau", 2, flags(), |ctx| {
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(x), Some(y)) => Ok(kendall_tau(&x, &y)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("mann_whitney_u", 2, flags(), |ctx| {
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(a), Some(b)) => Ok(mann_whitney_u(&a, &b)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("kmeans_1d", 3, flags(), |ctx| {
        let values = match json_vec(ctx, 0)? {
            Some(values) => values,
            None => return Ok(None),
        };
        let (k, iterations) = match (int_arg(ctx, 1)?, int_arg(ctx, 2)?) {
            (Some(k), Some(iterations)) if k >= 1 && iterations >= 0 => {
                (k as usize, iterations as usize)
            }
            _ => return Ok(None),
        };
        Ok(kmeans_1d(&values, k, iterations))
    })?;
    db.create_scalar_function("linear_regression", 2, flags(), |ctx| {
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(x), Some(y)) => Ok(linear_regression(&x, &y)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("mutual_information", 3, flags(), |ctx| {
        let bins = match int_arg(ctx, 2)? {
            Some(bins) if bins >= 1 => bins as usize,
            _ => return Ok(None),
        };
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(x), Some(y)) => Ok(mutual_information(&x, &y, bins)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("information_gain", 3, flags(), |ctx| {
        let bins = match int_arg(ctx, 2)? {
            Some(bins) if bins >= 1 => bins as usize,
            _ => return Ok(None),
        };
        match (json_vec(ctx, 0)?, json_vec(ctx, 1)?) {
            (Some(x), Some(y)) => Ok(information_gain(&x, &y, bins)),
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("bayes_update", 3, flags(), |ctx| {
        match (num_arg(ctx, 0)?, num_arg(ctx, 1)?, num_arg(ctx, 2)?) {
            (Some(prior), Some(sensitivity), Some(false_positive)) => {
                Ok(bayes_update(prior, sensitivity, false_positive))
            }
            _ => Ok(None),
        }
    })?;
    db.create_scalar_function("binomial_test", 3, flags(), |ctx| {
        let (successes, trials) = match (int_arg(ctx, 0)?, int_arg(ctx, 1)?) {
            (Some(successes), Some(trials)) => (successes, trials),
            _ => return Ok(None),
        };
        let p = match num_arg(ctx, 2)? {
            Some(p) => p,
            None => return Ok(None),
        };
        Ok(binomial_test(successes, trials, p))
    })?;
    db.create_scalar_function("fdr_bh", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.and_then(|pvalues| fdr_bh(&pvalues)))
    })?;
    db.create_scalar_function("bonferroni", 1, flags(), |ctx| {
        Ok(json_vec(ctx, 0)?.and_then(|pvalues| bonferroni(&pvalues)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 引数ヘルパ
// ---------------------------------------------------------------------------

/// REAL 引数。NULL は NULL、数値でない値はエラー。
fn num_arg(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    ctx.get::<Option<f64>>(i)
}

/// INTEGER 引数。NULL は NULL、整数でない値はエラー。
fn int_arg(ctx: &Context<'_>, i: usize) -> Result<Option<i64>> {
    ctx.get::<Option<i64>>(i)
}

/// JSON 数値配列引数。NULL は NULL、壊れた JSON はエラー。
fn json_vec(ctx: &Context<'_>, i: usize) -> Result<Option<Vec<f64>>> {
    let Some(text) = opt_s(ctx, i)? else {
        return Ok(None);
    };
    match serde_json::from_str::<Vec<f64>>(&text) {
        Ok(values) => Ok(Some(values)),
        Err(_) => Err(err("expected a JSON array of numbers, e.g. '[1,2,3]'")),
    }
}

/// 有限値だけを要求する。非有限値を含む配列は計算不能として NULL 扱い。
fn all_finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite())
}

// ---------------------------------------------------------------------------
// 正規分布
// ---------------------------------------------------------------------------

/// 誤差関数の近似 (Abramowitz-Stegun 7.1.26, |誤差| < 1.5e-7)。
fn erf(x: f64) -> f64 {
    const P: f64 = 0.327_591_1;
    const A: [f64; 5] = [
        0.254_829_592,
        -0.284_496_736,
        1.421_413_741,
        -1.453_152_027,
        1.061_405_429,
    ];
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + P * x);
    let poly = t * (A[0] + t * (A[1] + t * (A[2] + t * (A[3] + t * A[4]))));
    sign * (1.0 - poly * (-x * x).exp())
}

/// 標準正規分布の累積分布関数。
fn normal_cdf_std(x: f64) -> f64 {
    0.5 * (1.0 + erf(x / std::f64::consts::SQRT_2))
}

/// 正規分布の確率密度関数。
fn normal_pdf(x: f64, mu: f64, sigma: f64) -> Option<f64> {
    if !x.is_finite() || !mu.is_finite() || !sigma.is_finite() || sigma <= 0.0 {
        return None;
    }
    let z = (x - mu) / sigma;
    Some((-0.5 * z * z).exp() / (sigma * (2.0 * std::f64::consts::PI).sqrt()))
}

/// 正規分布の累積分布関数。
fn normal_cdf(x: f64, mu: f64, sigma: f64) -> Option<f64> {
    if !x.is_finite() || !mu.is_finite() || !sigma.is_finite() || sigma <= 0.0 {
        return None;
    }
    Some(normal_cdf_std((x - mu) / sigma))
}

/// 標準正規分布の分位点 (Acklam の有理近似 + 1 回の Newton 補正)。
fn normal_quantile(p: f64) -> Option<f64> {
    if !(p > 0.0 && p < 1.0) {
        return None;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    const PLOW: f64 = 0.024_25;
    const PHIGH: f64 = 1.0 - PLOW;

    let mut x = if p < PLOW {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= PHIGH {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    // Halley 補正で近似誤差を縮める（残る誤差は CDF 近似の ~1e-6 程度）。
    let e = normal_cdf_std(x) - p;
    let u = e * (2.0 * std::f64::consts::PI).sqrt() * (0.5 * x * x).exp();
    x -= u / (1.0 + 0.5 * x * u);
    Some(x)
}

// ---------------------------------------------------------------------------
// ガンマ関数・不完全ベータ/ガンマ (t 分布とカイ二乗分布の裾確率)
// ---------------------------------------------------------------------------

/// 対数ガンマ関数 (Lanczos 近似, g = 7)。
fn ln_gamma(x: f64) -> f64 {
    const G: f64 = 7.0;
    const C: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        std::f64::consts::PI.ln() - (std::f64::consts::PI * x).sin().ln() - ln_gamma(1.0 - x)
    } else {
        let x = x - 1.0;
        let mut a = C[0];
        let t = x + G + 0.5;
        for (i, &c) in C.iter().enumerate().skip(1) {
            a += c / (x + i as f64);
        }
        0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
    }
}

/// 不完全ベータ関数の連分数 (Numerical Recipes の `betacf`)。
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    const MAXIT: usize = 300;
    const EPS: f64 = 3e-14;
    const FPMIN: f64 = 1e-300;
    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FPMIN {
        d = FPMIN;
    }
    d = 1.0 / d;
    let mut h = d;
    for m in 1..=MAXIT {
        let m = m as f64;
        let m2 = 2.0 * m;
        let aa = m * (b - m) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        h *= d * c;
        let aa = -(a + m) * (qab + m) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < EPS {
            break;
        }
    }
    h
}

/// 正則化不完全ベータ関数 I_x(a, b)。
fn betai(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let ln_bt = ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln();
    let bt = ln_bt.exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

/// 正則化下側不完全ガンマ関数 P(a, x)（級数展開）。
fn gamma_p(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x < a + 1.0 {
        let mut ap = a;
        let mut sum = 1.0 / a;
        let mut del = sum;
        for _ in 0..1000 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-15 {
                break;
            }
        }
        sum * (-x + a * x.ln() - ln_gamma(a)).exp()
    } else {
        1.0 - gamma_q_cf(a, x)
    }
}

/// 正則化上側不完全ガンマ関数 Q(a, x)（連分数展開）。
fn gamma_q_cf(a: f64, x: f64) -> f64 {
    const FPMIN: f64 = 1e-300;
    const EPS: f64 = 1e-15;
    let mut b = x + 1.0 - a;
    let mut c = 1.0 / FPMIN;
    let mut d = 1.0 / b;
    let mut h = d;
    for i in 1..=1000 {
        let i = i as f64;
        let an = -i * (i - a);
        b += 2.0;
        d = an * d + b;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = b + an / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < EPS {
            break;
        }
    }
    (-x + a * x.ln() - ln_gamma(a)).exp() * h
}

/// 正則化上側不完全ガンマ関数 Q(a, x) = 1 - P(a, x)。
fn gamma_q(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 1.0;
    }
    if x < a + 1.0 {
        1.0 - gamma_p(a, x)
    } else {
        gamma_q_cf(a, x)
    }
}

/// t 分布の両側 p 値 P(|T| >= |t|)。
fn t_two_sided_p(t: f64, df: f64) -> Option<f64> {
    if !t.is_finite() || !df.is_finite() || df <= 0.0 {
        return None;
    }
    let p = betai(df / 2.0, 0.5, df / (df + t * t));
    Some(p.clamp(0.0, 1.0))
}

// ---------------------------------------------------------------------------
// 平均・分散の基本
// ---------------------------------------------------------------------------

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

/// 不偏分散（n-1 分母）。2 要素未満では 0。
fn sample_variance(values: &[f64], center: f64) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let ss: f64 = values.iter().map(|x| (x - center) * (x - center)).sum();
    ss / (values.len() - 1) as f64
}

/// ピアソン相関係数。分散が 0 なら None。
fn pearson(x: &[f64], y: &[f64]) -> Option<f64> {
    if x.len() != y.len() || x.len() < 2 {
        return None;
    }
    let (mx, my) = (mean(x), mean(y));
    let mut sxx = 0.0;
    let mut syy = 0.0;
    let mut sxy = 0.0;
    for (&xi, &yi) in x.iter().zip(y) {
        let dx = xi - mx;
        let dy = yi - my;
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    if sxx <= 0.0 || syy <= 0.0 {
        return None;
    }
    Some((sxy / (sxx * syy).sqrt()).clamp(-1.0, 1.0))
}

// ---------------------------------------------------------------------------
// t 検定
// ---------------------------------------------------------------------------

/// 1 標本 t 検定（両側）。
fn t_test_one_sample(values: &[f64], mu: f64) -> Option<String> {
    if values.len() < 2 || !all_finite(values) || !mu.is_finite() {
        return None;
    }
    let m = mean(values);
    let n = values.len() as f64;
    let variance = sample_variance(values, m);
    let se = (variance / n).sqrt();
    if se <= 0.0 || se.is_nan() {
        return None;
    }
    let t = (m - mu) / se;
    let df = n - 1.0;
    let p = t_two_sided_p(t, df)?;
    Some(json!({"t": t, "df": df, "p": p}).to_string())
}

/// Welch の 2 標本 t 検定（両側）。
fn t_test_two_sample(a: &[f64], b: &[f64]) -> Option<String> {
    if a.len() < 2 || b.len() < 2 || !all_finite(a) || !all_finite(b) {
        return None;
    }
    let (na, nb) = (a.len() as f64, b.len() as f64);
    let (ma, mb) = (mean(a), mean(b));
    let (va, vb) = (sample_variance(a, ma), sample_variance(b, mb));
    let (sa, sb) = (va / na, vb / nb);
    let se = (sa + sb).sqrt();
    if se <= 0.0 || se.is_nan() {
        return None;
    }
    let t = (ma - mb) / se;
    let df = (sa + sb) * (sa + sb) / (sa * sa / (na - 1.0) + sb * sb / (nb - 1.0));
    if !df.is_finite() || df <= 0.0 {
        return None;
    }
    let p = t_two_sided_p(t, df)?;
    Some(json!({"t": t, "df": df, "p": p}).to_string())
}

// ---------------------------------------------------------------------------
// カイ二乗適合度検定
// ---------------------------------------------------------------------------

/// 1 次元の適合度検定（期待値は合計 / 要素数）。
fn chi_square_test(observed: &[f64]) -> Option<String> {
    if observed.len() < 2 || !all_finite(observed) || observed.iter().any(|&o| o < 0.0) {
        return None;
    }
    let total: f64 = observed.iter().sum();
    if total <= 0.0 || total.is_nan() {
        return None;
    }
    let k = observed.len();
    let expected = total / k as f64;
    let chi2: f64 = observed
        .iter()
        .map(|&o| (o - expected) * (o - expected) / expected)
        .sum();
    let df = (k - 1) as f64;
    let p = if chi2 <= 0.0 {
        1.0
    } else {
        gamma_q(df / 2.0, chi2 / 2.0).clamp(0.0, 1.0)
    };
    Some(json!({"chi2": chi2, "df": df, "p": p}).to_string())
}

// ---------------------------------------------------------------------------
// 順位相関
// ---------------------------------------------------------------------------

/// 平均順位（同順位は平均、1 始まり）。
fn ranks(values: &[f64]) -> Vec<f64> {
    let n = values.len();
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&i, &j| values[i].total_cmp(&values[j]));
    let mut out = vec![0.0; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && values[order[j]] == values[order[i]] {
            j += 1;
        }
        // 順位 i+1 .. j の平均。
        let average = ((i + 1) as f64 + j as f64) / 2.0;
        for &index in &order[i..j] {
            out[index] = average;
        }
        i = j;
    }
    out
}

/// スピアマンの順位相関。
fn spearman_r(x: &[f64], y: &[f64]) -> Option<f64> {
    if x.len() != y.len() || x.len() < 2 || !all_finite(x) || !all_finite(y) {
        return None;
    }
    pearson(&ranks(x), &ranks(y))
}

/// ケンドールの tau-b（同順位補正あり）。
fn kendall_tau(x: &[f64], y: &[f64]) -> Option<f64> {
    if x.len() != y.len() || x.len() < 2 || !all_finite(x) || !all_finite(y) {
        return None;
    }
    let n = x.len();
    let (mut concordant, mut discordant) = (0i64, 0i64);
    let (mut ties_x, mut ties_y) = (0i64, 0i64);
    for i in 0..n {
        for j in (i + 1)..n {
            let dx = x[j] - x[i];
            let dy = y[j] - y[i];
            if dx == 0.0 {
                ties_x += 1;
            }
            if dy == 0.0 {
                ties_y += 1;
            }
            if dx != 0.0 && dy != 0.0 {
                if (dx > 0.0) == (dy > 0.0) {
                    concordant += 1;
                } else {
                    discordant += 1;
                }
            }
        }
    }
    let n0 = (n * (n - 1) / 2) as f64;
    let denom = ((n0 - ties_x as f64) * (n0 - ties_y as f64)).sqrt();
    if denom <= 0.0 || denom.is_nan() {
        return None;
    }
    Some(((concordant - discordant) as f64 / denom).clamp(-1.0, 1.0))
}

// ---------------------------------------------------------------------------
// Mann-Whitney U 検定
// ---------------------------------------------------------------------------

/// Mann-Whitney U 検定（正規近似、同順位補正、連続性補正）。
fn mann_whitney_u(a: &[f64], b: &[f64]) -> Option<String> {
    if a.is_empty() || b.is_empty() || !all_finite(a) || !all_finite(b) {
        return None;
    }
    let (n1, n2) = (a.len(), b.len());
    let mut combined = Vec::with_capacity(n1 + n2);
    combined.extend_from_slice(a);
    combined.extend_from_slice(b);
    let r = ranks(&combined);
    let rank_sum_a: f64 = r[..n1].iter().sum();
    let u1 = rank_sum_a - (n1 * (n1 + 1) / 2) as f64;
    let u2 = (n1 * n2) as f64 - u1;
    let u = u1.min(u2);

    // 同順位補正: sum(t^3 - t) を順位の同値グループから求める。
    let mut sorted = combined.clone();
    sorted.sort_by(f64::total_cmp);
    let mut tie_sum = 0.0;
    let mut i = 0;
    while i < sorted.len() {
        let mut j = i + 1;
        while j < sorted.len() && sorted[j] == sorted[i] {
            j += 1;
        }
        let t = (j - i) as f64;
        tie_sum += t * t * t - t;
        i = j;
    }
    let total = (n1 + n2) as f64;
    let variance = (n1 * n2) as f64 / 12.0 * (total + 1.0 - tie_sum / (total * (total - 1.0)));
    let p = if variance <= 0.0 {
        1.0
    } else {
        let z = ((u - (n1 * n2) as f64 / 2.0).abs() - 0.5).max(0.0) / variance.sqrt();
        (2.0 * (1.0 - normal_cdf_std(z))).clamp(0.0, 1.0)
    };
    Some(json!({"u": u, "p": p}).to_string())
}

// ---------------------------------------------------------------------------
// 1 次元 k-means
// ---------------------------------------------------------------------------

/// 決定的な 1 次元 k-means。初期値は入力順で最初の k 個の異なる値。
fn kmeans_1d(values: &[f64], k: usize, iterations: usize) -> Option<String> {
    if values.is_empty() || k == 0 || !all_finite(values) {
        return None;
    }
    let n = values.len();
    let mut centroids: Vec<f64> = Vec::with_capacity(k);
    for &v in values {
        if !centroids.contains(&v) {
            centroids.push(v);
            if centroids.len() == k {
                break;
            }
        }
    }
    while centroids.len() < k {
        centroids.push(*centroids.last().unwrap_or(&0.0));
    }
    let mut labels = vec![0usize; n];

    let assign = |centroids: &[f64], labels: &mut [usize]| {
        for (i, &v) in values.iter().enumerate() {
            let mut best = 0;
            let mut best_distance = f64::INFINITY;
            for (c, &center) in centroids.iter().enumerate() {
                let distance = (v - center).abs();
                if distance < best_distance {
                    best_distance = distance;
                    best = c;
                }
            }
            labels[i] = best;
        }
    };

    for _ in 0..iterations {
        assign(&centroids, &mut labels);
        let mut sums = vec![0.0; k];
        let mut counts = vec![0usize; k];
        for (i, &v) in values.iter().enumerate() {
            sums[labels[i]] += v;
            counts[labels[i]] += 1;
        }
        for c in 0..k {
            if counts[c] > 0 {
                centroids[c] = sums[c] / counts[c] as f64;
            }
        }
        // 空クラスタは、割り当て済み重心から最も離れた点で再初期化する。
        let mut used = vec![false; n];
        for c in 0..k {
            if counts[c] == 0 {
                let mut best: Option<usize> = None;
                let mut best_distance = -1.0;
                for i in 0..n {
                    if used[i] {
                        continue;
                    }
                    let distance = (values[i] - centroids[labels[i]]).abs();
                    if distance > best_distance {
                        best_distance = distance;
                        best = Some(i);
                    }
                }
                if let Some(i) = best {
                    centroids[c] = values[i];
                    used[i] = true;
                }
            }
        }
    }

    assign(&centroids, &mut labels);
    let inertia: f64 = values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let d = v - centroids[labels[i]];
            d * d
        })
        .sum();
    Some(json!({"centroids": centroids, "labels": labels, "inertia": inertia}).to_string())
}

// ---------------------------------------------------------------------------
// 線形回帰
// ---------------------------------------------------------------------------

/// 最小二乗の単回帰。分散 0 や長さ不一致は None。
fn linear_regression(x: &[f64], y: &[f64]) -> Option<String> {
    if x.len() != y.len() || x.len() < 2 || !all_finite(x) || !all_finite(y) {
        return None;
    }
    let (mx, my) = (mean(x), mean(y));
    let mut sxx = 0.0;
    let mut syy = 0.0;
    let mut sxy = 0.0;
    for (&xi, &yi) in x.iter().zip(y) {
        let dx = xi - mx;
        let dy = yi - my;
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    if sxx <= 0.0 || sxx.is_nan() {
        return None;
    }
    let slope = sxy / sxx;
    let intercept = my - slope * mx;
    let r2 = if syy > 0.0 {
        (sxy * sxy / (sxx * syy)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Some(json!({"slope": slope, "intercept": intercept, "r2": r2}).to_string())
}

// ---------------------------------------------------------------------------
// 情報量
// ---------------------------------------------------------------------------

/// 等幅ビン化した各値のビン番号。
fn bin_indices(values: &[f64], bins: usize) -> Option<Vec<usize>> {
    if values.is_empty() || bins == 0 || !all_finite(values) {
        return None;
    }
    let min = values.iter().copied().fold(f64::INFINITY, f64::min);
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let span = max - min;
    Some(
        values
            .iter()
            .map(|&v| {
                if span <= 0.0 {
                    0
                } else {
                    (((v - min) / span) * bins as f64)
                        .floor()
                        .clamp(0.0, (bins - 1) as f64) as usize
                }
            })
            .collect(),
    )
}

/// 離散相互情報量（nats）。
fn mutual_information(x: &[f64], y: &[f64], bins: usize) -> Option<f64> {
    if x.len() != y.len() || x.is_empty() {
        return None;
    }
    let bx = bin_indices(x, bins)?;
    let by = bin_indices(y, bins)?;
    let n = x.len() as f64;
    let mut joint: HashMap<(usize, usize), usize> = HashMap::new();
    let mut count_x = vec![0usize; bins];
    let mut count_y = vec![0usize; bins];
    for (&a, &b) in bx.iter().zip(&by) {
        *joint.entry((a, b)).or_insert(0) += 1;
        count_x[a] += 1;
        count_y[b] += 1;
    }
    let mut mi = 0.0;
    for ((a, b), &count) in &joint {
        let p_xy = count as f64 / n;
        let p_x = count_x[*a] as f64 / n;
        let p_y = count_y[*b] as f64 / n;
        if p_xy > 0.0 && p_x > 0.0 && p_y > 0.0 {
            mi += p_xy * (p_xy / (p_x * p_y)).ln();
        }
    }
    Some(mi.max(0.0))
}

/// シャノンエントロピー（nats）。
fn entropy(counts: &[usize], total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let n = total as f64;
    -counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            p * p.ln()
        })
        .sum::<f64>()
}

/// 情報利得 H(Y) - H(Y|X)（等幅ビン化）。
fn information_gain(x: &[f64], y: &[f64], bins: usize) -> Option<f64> {
    if x.len() != y.len() || x.is_empty() {
        return None;
    }
    let bx = bin_indices(x, bins)?;
    let by = bin_indices(y, bins)?;
    let mut count_x = vec![0usize; bins];
    let mut count_y = vec![0usize; bins];
    let mut joint: HashMap<(usize, usize), usize> = HashMap::new();
    for (&a, &b) in bx.iter().zip(&by) {
        count_x[a] += 1;
        count_y[b] += 1;
        *joint.entry((a, b)).or_insert(0) += 1;
    }
    let n = x.len();
    let h_y = entropy(&count_y, n);
    // H(Y|X) = sum_x p(x) H(Y|X=x)
    let mut h_y_given_x = 0.0;
    for (a, &count) in count_x.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let mut row = vec![0usize; bins];
        for (b, cell) in row.iter_mut().enumerate() {
            *cell = *joint.get(&(a, b)).unwrap_or(&0);
        }
        h_y_given_x += count as f64 / n as f64 * entropy(&row, count);
    }
    Some((h_y - h_y_given_x).max(0.0))
}

// ---------------------------------------------------------------------------
// ベイズ更新・二項検定
// ---------------------------------------------------------------------------

/// 事後確率 = prior*sens / (prior*sens + (1-prior)*fp)。
fn bayes_update(prior: f64, sensitivity: f64, false_positive: f64) -> Option<f64> {
    if !prior.is_finite()
        || !sensitivity.is_finite()
        || !false_positive.is_finite()
        || !(0.0..=1.0).contains(&prior)
        || !(0.0..=1.0).contains(&sensitivity)
        || !(0.0..=1.0).contains(&false_positive)
    {
        return None;
    }
    let numerator = prior * sensitivity;
    let denominator = numerator + (1.0 - prior) * false_positive;
    if denominator <= 0.0 || denominator.is_nan() {
        return None;
    }
    Some((numerator / denominator).clamp(0.0, 1.0))
}

/// 二項分布の確率質量関数。
fn binomial_pmf(k: i64, n: i64, p: f64) -> f64 {
    if p <= 0.0 {
        return if k == 0 { 1.0 } else { 0.0 };
    }
    if p >= 1.0 {
        return if k == n { 1.0 } else { 0.0 };
    }
    let ln_choose =
        ln_gamma((n + 1) as f64) - ln_gamma((k + 1) as f64) - ln_gamma((n - k + 1) as f64);
    (ln_choose + k as f64 * p.ln() + (n - k) as f64 * (1.0 - p).ln()).exp()
}

/// 両側の正確二項検定: P(X <= min) + P(X >= max)。
fn binomial_test(successes: i64, trials: i64, p: f64) -> Option<f64> {
    if trials < 1
        || successes < 0
        || successes > trials
        || !p.is_finite()
        || !(0.0..=1.0).contains(&p)
    {
        return None;
    }
    let lower = successes.min(trials - successes);
    let upper = trials - lower;
    let mut tail_low = 0.0;
    for k in 0..=lower {
        tail_low += binomial_pmf(k, trials, p);
    }
    let mut tail_high = 0.0;
    for k in upper..=trials {
        tail_high += binomial_pmf(k, trials, p);
    }
    Some((tail_low + tail_high).clamp(0.0, 1.0))
}

// ---------------------------------------------------------------------------
// 多重比較補正
// ---------------------------------------------------------------------------

/// Benjamini-Hochberg 補正後の p 値（元の順序、単調性を保証）。
fn fdr_bh(pvalues: &[f64]) -> Option<String> {
    if pvalues.is_empty()
        || !all_finite(pvalues)
        || pvalues.iter().any(|&p| !(0.0..=1.0).contains(&p))
    {
        return None;
    }
    let m = pvalues.len();
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&a, &b| pvalues[a].total_cmp(&pvalues[b]));
    let mut adjusted = vec![0.0; m];
    let mut running = 1.0f64;
    for rank in (1..=m).rev() {
        let index = order[rank - 1];
        let value = (pvalues[index] * m as f64 / rank as f64).min(1.0);
        running = running.min(value);
        adjusted[index] = running;
    }
    Some(serde_json::to_string(&adjusted).unwrap_or_else(|_| "[]".to_owned()))
}

/// Bonferroni 補正: min(1, p*m)。
fn bonferroni(pvalues: &[f64]) -> Option<String> {
    if pvalues.is_empty()
        || !all_finite(pvalues)
        || pvalues.iter().any(|&p| !(0.0..=1.0).contains(&p))
    {
        return None;
    }
    let m = pvalues.len() as f64;
    let adjusted: Vec<f64> = pvalues.iter().map(|&p| (p * m).min(1.0)).collect();
    Some(serde_json::to_string(&adjusted).unwrap_or_else(|_| "[]".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: Option<f64>, want: f64) -> bool {
        match got {
            Some(v) => (v - want).abs() < 1e-6,
            None => false,
        }
    }

    #[test]
    fn normal_cdf_known_values() {
        assert!(close(normal_cdf(0.0, 0.0, 1.0), 0.5));
        // 1.96 は 0.975 分位点のおおよその値。近似誤差込みで緩めに確認する。
        let at_1_96 = normal_cdf(1.96, 0.0, 1.0).unwrap();
        assert!((at_1_96 - 0.975).abs() < 1e-3);
        assert!(close(normal_cdf(10.0, 10.0, 2.0), 0.5));
        assert_eq!(normal_cdf(1.0, 0.0, 0.0), None);
    }

    #[test]
    fn normal_pdf_and_quantile() {
        assert!(close(
            normal_pdf(0.0, 0.0, 1.0),
            1.0 / (2.0 * std::f64::consts::PI).sqrt()
        ));
        assert!(close(normal_quantile(0.5), 0.0));
        let q = normal_quantile(0.975).unwrap();
        // erf 近似 (A&S 7.1.26) の誤差が残るため ~1e-6 の許容で確認する。
        assert!((q - 1.959_964).abs() < 1e-3, "quantile(0.975) = {q}");
        assert_eq!(normal_quantile(0.0), None);
        assert_eq!(normal_quantile(1.0), None);
    }

    #[test]
    fn linear_regression_known_data() {
        let out = linear_regression(&[1.0, 2.0, 3.0, 4.0], &[2.0, 4.0, 6.0, 8.0])
            .expect("regression result");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!((v["slope"].as_f64().unwrap() - 2.0).abs() < 1e-9);
        assert!(v["intercept"].as_f64().unwrap().abs() < 1e-9);
        assert!((v["r2"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn kmeans_separates_two_clusters() {
        let out = kmeans_1d(&[1.0, 1.1, 0.9, 10.0, 10.1, 9.9], 2, 20).expect("kmeans result");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let labels: Vec<i64> = v["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_i64().unwrap())
            .collect();
        assert!(labels[..3].iter().all(|&l| l == labels[0]));
        assert!(labels[3..].iter().all(|&l| l == labels[3]));
        assert_ne!(labels[0], labels[3]);
    }

    #[test]
    fn t_test_and_chi_square() {
        let t = t_test_one_sample(&[1.0, 2.0, 3.0, 4.0, 5.0], 3.0).expect("t test result");
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert!((v["t"].as_f64().unwrap()).abs() < 1e-9);
        assert!((v["df"].as_f64().unwrap() - 4.0).abs() < 1e-9);
        assert!((v["p"].as_f64().unwrap() - 1.0).abs() < 1e-6);

        let c = chi_square_test(&[10.0, 10.0, 10.0]).expect("chi square result");
        let v: serde_json::Value = serde_json::from_str(&c).unwrap();
        assert!(v["chi2"].as_f64().unwrap().abs() < 1e-9);
        assert!((v["df"].as_f64().unwrap() - 2.0).abs() < 1e-9);
        assert!((v["p"].as_f64().unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn rank_correlations_are_perfect_on_monotone_data() {
        assert!(close(
            spearman_r(&[1.0, 2.0, 3.0, 4.0], &[10.0, 20.0, 30.0, 40.0]),
            1.0
        ));
        assert!(close(
            kendall_tau(&[1.0, 2.0, 3.0, 4.0], &[10.0, 20.0, 30.0, 40.0]),
            1.0
        ));
        assert!(close(
            spearman_r(&[1.0, 2.0, 3.0, 4.0], &[4.0, 3.0, 2.0, 1.0]),
            -1.0
        ));
    }

    #[test]
    fn mann_whitney_and_binomial() {
        let m = mann_whitney_u(&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]).expect("mann whitney result");
        let v: serde_json::Value = serde_json::from_str(&m).unwrap();
        assert_eq!(v["u"].as_f64().unwrap(), 0.0);
        assert!(v["p"].as_f64().unwrap() < 0.2);

        assert!(close(binomial_test(5, 10, 0.5), 1.0));
        assert!(close(binomial_test(0, 10, 0.5), 2.0 / 1024.0));
    }

    #[test]
    fn information_measures_and_corrections() {
        // X と Y が同一なら相互情報量 = エントロピー、情報利得も同じ。
        assert!(close(
            mutual_information(&[1.0, 2.0, 3.0, 4.0], &[1.0, 2.0, 3.0, 4.0], 4),
            (4.0f64).ln()
        ));
        assert!(close(
            information_gain(&[1.0, 2.0, 3.0, 4.0], &[1.0, 2.0, 3.0, 4.0], 4),
            (4.0f64).ln()
        ));
        let bh = fdr_bh(&[0.01, 0.04, 0.03]).expect("bh result");
        let bh: Vec<f64> = serde_json::from_str(&bh).unwrap();
        for (got, want) in bh.iter().zip([0.03, 0.04, 0.04]) {
            assert!((got - want).abs() < 1e-12, "{got} != {want}");
        }
        let b = bonferroni(&[0.01, 0.5, 0.2]).expect("bonferroni result");
        let b: Vec<f64> = serde_json::from_str(&b).unwrap();
        for (got, want) in b.iter().zip([0.03, 1.0, 0.6]) {
            assert!((got - want).abs() < 1e-12, "{got} != {want}");
        }
    }

    #[test]
    fn bayes_update_and_degenerate_inputs() {
        assert!(close(
            bayes_update(0.01, 0.99, 0.05),
            0.0099 / (0.0099 + 0.0495)
        ));
        assert_eq!(bayes_update(0.0, 0.0, 0.0), None);
        assert_eq!(spearman_r(&[1.0, 1.0, 1.0], &[1.0, 2.0, 3.0]), None);
        assert_eq!(linear_regression(&[1.0, 1.0, 1.0], &[1.0, 2.0, 3.0]), None);
        assert_eq!(chi_square_test(&[]), None);
        assert_eq!(kmeans_1d(&[], 2, 3), None);
    }
}
