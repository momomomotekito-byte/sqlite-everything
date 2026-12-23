//! 確率分布の PDF / CDF を返すスカラー関数群。
//!
//! - `poisson_pmf(k, lambda)` / `poisson_cdf(k, lambda)`: ポアソン分布
//! - `exponential_pdf(x, lambda)` / `exponential_cdf(x, lambda)`: 指数分布
//! - `beta_cdf(x, a, b)` / `beta_quantile(p, a, b)`: ベータ分布（逆関数は二分法）
//! - `gamma_cdf(x, shape, rate)`: ガンマ分布
//! - `chi2_cdf(x, df)`: カイ二乗分布
//! - `f_cdf(x, d1, d2)`: F 分布
//! - `lognormal_pdf(x, mu, sigma)`: 対数正規分布
//! - `weibull_pdf(x, k, lambda)`: ワイブル分布
//! - `uniform_pdf(x, a, b)` / `uniform_cdf(x, a, b)`: 一様分布
//! - `cauchy_pdf(x, x0, gamma)`: コーシー分布
//!
//! 形状・尺度が 0 以下、非有限、または引数が数値でない場合は NULL を返す。
//! 台の外側（例: 指数分布で `x < 0`）は確率密度・確率とも 0 を返す。
//! 不完全ベータ・不完全ガンマは Numerical Recipes の
//! Lanczos 近似（`ln_gamma`）、`betacf`、`gser` / `gcf` を自前で実装している。

use rusqlite::functions::Context;
use rusqlite::types::ValueRef;
use rusqlite::Connection;

use crate::util::flags;

/// 数値引数を f64 として取り出す。NULL・TEXT・BLOB は `None`。
fn arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<f64>> {
    Ok(match ctx.get_raw(i) {
        ValueRef::Integer(v) => Some(v as f64),
        ValueRef::Real(v) => Some(v),
        _ => None,
    })
}

/// 形状・尺度などの正のパラメータとして妥当か（有限かつ 0 より大きい）。
fn positive(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("poisson_pmf", 2, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?) {
            (Some(k), Some(lambda)) => poisson_pmf(k, lambda),
            _ => None,
        })
    })?;
    db.create_scalar_function("poisson_cdf", 2, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?) {
            (Some(k), Some(lambda)) => poisson_cdf(k, lambda),
            _ => None,
        })
    })?;
    db.create_scalar_function("exponential_pdf", 2, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?) {
            (Some(x), Some(lambda)) => exponential_pdf(x, lambda),
            _ => None,
        })
    })?;
    db.create_scalar_function("exponential_cdf", 2, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?) {
            (Some(x), Some(lambda)) => exponential_cdf(x, lambda),
            _ => None,
        })
    })?;
    db.create_scalar_function("beta_cdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(a), Some(b)) => beta_cdf(x, a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("beta_quantile", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(p), Some(a), Some(b)) => beta_quantile(p, a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("gamma_cdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(shape), Some(rate)) => gamma_cdf(x, shape, rate),
            _ => None,
        })
    })?;
    db.create_scalar_function("chi2_cdf", 2, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?) {
            (Some(x), Some(df)) => chi2_cdf(x, df),
            _ => None,
        })
    })?;
    db.create_scalar_function("f_cdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(d1), Some(d2)) => f_cdf(x, d1, d2),
            _ => None,
        })
    })?;
    db.create_scalar_function("lognormal_pdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(mu), Some(sigma)) => lognormal_pdf(x, mu, sigma),
            _ => None,
        })
    })?;
    db.create_scalar_function("weibull_pdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(k), Some(lambda)) => weibull_pdf(x, k, lambda),
            _ => None,
        })
    })?;
    db.create_scalar_function("uniform_pdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(a), Some(b)) => uniform_pdf(x, a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("uniform_cdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(a), Some(b)) => uniform_cdf(x, a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("cauchy_pdf", 3, flags(), |ctx| {
        Ok(match (arg(ctx, 0)?, arg(ctx, 1)?, arg(ctx, 2)?) {
            (Some(x), Some(x0), Some(gamma)) => cauchy_pdf(x, x0, gamma),
            _ => None,
        })
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 特殊関数（Numerical Recipes）
// ---------------------------------------------------------------------------

/// ガンマ関数の対数（Lanczos 近似, g = 5, n = 6）。
fn ln_gamma(xx: f64) -> f64 {
    const COF: [f64; 6] = [
        76.18009172947146,
        -86.50532032941677,
        24.01409824083091,
        -1.231739572450155,
        0.1208650973866179e-2,
        -0.5395239384953e-5,
    ];
    let x = xx;
    let mut y = xx;
    let tmp0 = x + 5.5;
    let tmp = tmp0 - (x + 0.5) * tmp0.ln();
    let mut ser = 1.000000000190015;
    for c in COF {
        y += 1.0;
        ser += c / y;
    }
    -tmp + (2.5066282746310005 * ser / x).ln()
}

/// 不完全ベータ関数の連分数（Numerical Recipes `betacf`）。
fn betacf(a: f64, b: f64, x: f64) -> f64 {
    const MAXIT: usize = 200;
    const EPS: f64 = 1e-14;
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

/// 正則化不完全ベータ関数 I_x(a, b)（Numerical Recipes `betai`）。
fn betai(a: f64, b: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let bt = (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        bt * betacf(a, b, x) / a
    } else {
        1.0 - bt * betacf(b, a, 1.0 - x) / b
    }
}

/// 正則化不完全ガンマ P(a, x) の級数展開（Numerical Recipes `gser`）。
fn gser(a: f64, x: f64) -> f64 {
    const MAXIT: usize = 200;
    const EPS: f64 = 1e-14;
    let gln = ln_gamma(a);
    let mut ap = a;
    let mut sum = 1.0 / a;
    let mut del = sum;
    for _ in 1..=MAXIT {
        ap += 1.0;
        del *= x / ap;
        sum += del;
        if del.abs() < sum.abs() * EPS {
            break;
        }
    }
    sum * (-x + a * x.ln() - gln).exp()
}

/// 正則化不完全ガンマ Q(a, x) の連分数（Numerical Recipes `gcf`）。
fn gcf(a: f64, x: f64) -> f64 {
    const MAXIT: usize = 200;
    const EPS: f64 = 1e-14;
    const FPMIN: f64 = 1e-300;
    let gln = ln_gamma(a);
    let mut b = x + 1.0 - a;
    let mut c = 1.0 / FPMIN;
    let mut d = 1.0 / b;
    let mut h = d;
    for i in 1..=MAXIT {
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
    (-x + a * x.ln() - gln).exp() * h
}

/// 正則化下側不完全ガンマ P(a, x)。`a > 0`, `x >= 0` を仮定する。
fn gammp(a: f64, x: f64) -> f64 {
    if x == 0.0 {
        return 0.0;
    }
    if x < a + 1.0 {
        gser(a, x)
    } else {
        1.0 - gcf(a, x)
    }
}

/// 正則化上側不完全ガンマ Q(a, x)。`a > 0`, `x >= 0` を仮定する。
fn gammq(a: f64, x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    if x < a + 1.0 {
        1.0 - gser(a, x)
    } else {
        gcf(a, x)
    }
}

// ---------------------------------------------------------------------------
// 分布
// ---------------------------------------------------------------------------

fn poisson_pmf(k: f64, lambda: f64) -> Option<f64> {
    if k < 0.0 || k.fract() != 0.0 || !positive(lambda) {
        return None;
    }
    Some((-lambda + k * lambda.ln() - ln_gamma(k + 1.0)).exp())
}

fn poisson_cdf(k: f64, lambda: f64) -> Option<f64> {
    if k < 0.0 || k.fract() != 0.0 || !positive(lambda) {
        return None;
    }
    // 整数 k では P(X <= k) = Q(k + 1, lambda)。
    Some(gammq(k + 1.0, lambda))
}

fn exponential_pdf(x: f64, lambda: f64) -> Option<f64> {
    if x.is_nan() || !positive(lambda) {
        return None;
    }
    if x < 0.0 {
        return Some(0.0);
    }
    Some(lambda * (-lambda * x).exp())
}

fn exponential_cdf(x: f64, lambda: f64) -> Option<f64> {
    if x.is_nan() || !positive(lambda) {
        return None;
    }
    if x < 0.0 {
        return Some(0.0);
    }
    Some(1.0 - (-lambda * x).exp())
}

fn beta_cdf(x: f64, a: f64, b: f64) -> Option<f64> {
    if x.is_nan() || !positive(a) || !positive(b) {
        return None;
    }
    Some(betai(a, b, x))
}

fn beta_quantile(p: f64, a: f64, b: f64) -> Option<f64> {
    if !(0.0..=1.0).contains(&p) || !positive(a) || !positive(b) {
        return None;
    }
    if p == 0.0 {
        return Some(0.0);
    }
    if p == 1.0 {
        return Some(1.0);
    }
    // beta_cdf は単調増加なので二分法で逆関数を求める。
    let (mut lo, mut hi) = (0.0f64, 1.0f64);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        if betai(a, b, mid) < p {
            lo = mid;
        } else {
            hi = mid;
        }
        if hi - lo < 1e-15 {
            break;
        }
    }
    Some(0.5 * (lo + hi))
}

fn gamma_cdf(x: f64, shape: f64, rate: f64) -> Option<f64> {
    if x.is_nan() || !positive(shape) || !positive(rate) {
        return None;
    }
    if x <= 0.0 {
        return Some(0.0);
    }
    Some(gammp(shape, rate * x))
}

fn chi2_cdf(x: f64, df: f64) -> Option<f64> {
    if x.is_nan() || !positive(df) {
        return None;
    }
    if x <= 0.0 {
        return Some(0.0);
    }
    Some(gammp(0.5 * df, 0.5 * x))
}

fn f_cdf(x: f64, d1: f64, d2: f64) -> Option<f64> {
    if x.is_nan() || !positive(d1) || !positive(d2) {
        return None;
    }
    if x <= 0.0 {
        return Some(0.0);
    }
    if !x.is_finite() {
        return Some(1.0);
    }
    let z = d1 * x / (d1 * x + d2);
    Some(betai(0.5 * d1, 0.5 * d2, z))
}

fn lognormal_pdf(x: f64, mu: f64, sigma: f64) -> Option<f64> {
    if x.is_nan() || !mu.is_finite() || !positive(sigma) {
        return None;
    }
    if x <= 0.0 || !x.is_finite() {
        return Some(0.0);
    }
    let z = (x.ln() - mu) / sigma;
    Some((-0.5 * z * z).exp() / (x * sigma * 2.5066282746310005))
}

fn weibull_pdf(x: f64, k: f64, lambda: f64) -> Option<f64> {
    if x.is_nan() || !positive(k) || !positive(lambda) {
        return None;
    }
    if x < 0.0 {
        return Some(0.0);
    }
    if x == 0.0 {
        return Some(if k == 1.0 {
            1.0 / lambda
        } else if k > 1.0 {
            0.0
        } else {
            f64::INFINITY
        });
    }
    let z = x / lambda;
    Some((k / lambda) * z.powf(k - 1.0) * (-z.powf(k)).exp())
}

fn uniform_pdf(x: f64, a: f64, b: f64) -> Option<f64> {
    if x.is_nan() || !a.is_finite() || !b.is_finite() || a >= b {
        return None;
    }
    if x < a || x > b {
        return Some(0.0);
    }
    Some(1.0 / (b - a))
}

fn uniform_cdf(x: f64, a: f64, b: f64) -> Option<f64> {
    if x.is_nan() || !a.is_finite() || !b.is_finite() || a >= b {
        return None;
    }
    if x <= a {
        return Some(0.0);
    }
    if x >= b {
        return Some(1.0);
    }
    Some((x - a) / (b - a))
}

fn cauchy_pdf(x: f64, x0: f64, gamma: f64) -> Option<f64> {
    if x.is_nan() || !x0.is_finite() || !positive(gamma) {
        return None;
    }
    let z = (x - x0) / gamma;
    Some(1.0 / (std::f64::consts::PI * gamma * (1.0 + z * z)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 純粋関数の結果を許容誤差つきで比較する。
    fn close(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("expected a value, got NULL");
        assert!(
            (actual - expected).abs() < 1e-9,
            "actual = {actual}, expected = {expected}"
        );
    }

    #[test]
    fn ln_gamma_matches_factorials() {
        close(Some(ln_gamma(5.0)), 24.0f64.ln());
        close(Some(ln_gamma(0.5)), std::f64::consts::PI.sqrt().ln());
    }

    #[test]
    fn poisson_values() {
        close(poisson_pmf(0.0, 1.0), (-1.0f64).exp());
        close(poisson_cdf(0.0, 1.0), (-1.0f64).exp());
        // lambda = 2 の CDF(2) = e^-2 (1 + 2 + 2) = 5 e^-2
        close(poisson_cdf(2.0, 2.0), 5.0 * (-2.0f64).exp());
        assert_eq!(poisson_pmf(-1.0, 1.0), None);
        assert_eq!(poisson_pmf(1.5, 1.0), None);
        assert_eq!(poisson_pmf(0.0, 0.0), None);
    }

    #[test]
    fn exponential_values() {
        close(exponential_cdf(1.0, 1.0), 1.0 - (-1.0f64).exp());
        close(exponential_pdf(0.0, 2.0), 2.0);
        close(exponential_cdf(-1.0, 1.0), 0.0);
        assert_eq!(exponential_cdf(1.0, 0.0), None);
    }

    #[test]
    fn beta_values() {
        close(beta_cdf(0.5, 1.0, 1.0), 0.5);
        // I_x(1, b) = 1 - (1 - x)^b
        close(beta_cdf(0.25, 1.0, 2.0), 1.0 - 0.75 * 0.75);
        close(beta_quantile(0.5, 1.0, 1.0), 0.5);
        // I_x(2, 2) = 3x^2 - 2x^3 の逆関数
        close(beta_quantile(0.5, 2.0, 2.0), 0.5);
        assert_eq!(beta_cdf(0.5, 0.0, 1.0), None);
        assert_eq!(beta_quantile(1.5, 1.0, 1.0), None);
    }

    #[test]
    fn gamma_values() {
        // shape = 1 は指数分布
        close(gamma_cdf(2.0, 1.0, 1.0), 1.0 - (-2.0f64).exp());
        close(gamma_cdf(0.0, 3.0, 2.0), 0.0);
        assert_eq!(gamma_cdf(1.0, 0.0, 1.0), None);
        assert_eq!(gamma_cdf(1.0, 1.0, 0.0), None);
    }

    #[test]
    fn chi2_and_f_values() {
        close(chi2_cdf(0.0, 1.0), 0.0);
        // chi2(df = 2) は平均 2 の指数分布
        close(chi2_cdf(2.0, 2.0), 1.0 - (-1.0f64).exp());
        close(f_cdf(1.0, 1.0, 1.0), 0.5);
        assert_eq!(chi2_cdf(1.0, 0.0), None);
        assert_eq!(f_cdf(1.0, 1.0, -1.0), None);
    }

    #[test]
    fn continuous_pdf_values() {
        close(lognormal_pdf(1.0, 0.0, 1.0), 1.0 / 2.5066282746310005);
        close(weibull_pdf(1.0, 1.0, 1.0), (-1.0f64).exp());
        close(uniform_pdf(0.5, 0.0, 1.0), 1.0);
        close(uniform_pdf(2.0, 0.0, 1.0), 0.0);
        close(uniform_cdf(0.25, 0.0, 1.0), 0.25);
        close(cauchy_pdf(0.0, 0.0, 1.0), 1.0 / std::f64::consts::PI);
        assert_eq!(uniform_pdf(0.5, 1.0, 1.0), None);
        assert_eq!(cauchy_pdf(0.0, 0.0, 0.0), None);
    }
}
