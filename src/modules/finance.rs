//! Finance functions for SQLite: compound interest, future and present
//! value, NPV and IRR, loan payments and amortization, and effective/real
//! rate conversions.
//!
//! Rate conventions (the unit is part of each function's contract):
//! - `rate` without a `_pct` suffix is a decimal fraction: 0.05 = 5%.
//! - `*_pct` arguments are percentages: 5.0 = 5%.
//! - `effective_rate`, `real_return` and `cagr` return percentages;
//!   `irr` returns a decimal fraction.
//! - Undefined or invalid input returns NaN (SQLite's own numeric
//!   functions behave the same way, surfacing NaN as NULL) instead of
//!   raising an error.

use std::borrow::Cow;

use crate::util::{flags, int, num, s};

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("compound_interest", 3, flags(), |ctx| {
        Ok(compound_interest(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("future_value", 4, flags(), |ctx| {
        Ok(future_value(
            num(ctx, 0)?,
            num(ctx, 1)?,
            num(ctx, 2)?,
            int(ctx, 3)?,
        ))
    })?;
    db.create_scalar_function("present_value", 3, flags(), |ctx| {
        Ok(present_value(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("npv", 2, flags(), |ctx| Ok(npv(num(ctx, 0)?, &s(ctx, 1)?)))?;
    db.create_scalar_function("irr", 1, flags(), |ctx| Ok(irr(&s(ctx, 0)?)))?;
    db.create_scalar_function("loan_payment", 3, flags(), |ctx| {
        Ok(loan_payment(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("effective_rate", 2, flags(), |ctx| {
        Ok(effective_rate(num(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("real_return", 2, flags(), |ctx| {
        Ok(real_return(num(ctx, 0)?, num(ctx, 1)?))
    })?;
    db.create_scalar_function("rule_of_72", 1, flags(), |ctx| Ok(rule_of_72(num(ctx, 0)?)))?;
    db.create_scalar_function("cagr", 3, flags(), |ctx| {
        Ok(cagr(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("simple_interest", 3, flags(), |ctx| {
        Ok(simple_interest(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("discount_factor", 2, flags(), |ctx| {
        Ok(discount_factor(num(ctx, 0)?, num(ctx, 1)?))
    })?;
    db.create_scalar_function("amortization_interest", 4, flags(), |ctx| {
        Ok(amortization_interest(
            num(ctx, 0)?,
            num(ctx, 1)?,
            num(ctx, 2)?,
            int(ctx, 3)?,
        ))
    })?;
    db.create_scalar_function("break_even", 3, flags(), |ctx| {
        Ok(break_even(num(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    Ok(())
}

/// True when every value is a finite f64 (no NaN, no +/- infinity).
fn all_finite(values: &[f64]) -> bool {
    values.iter().all(|value| value.is_finite())
}

/// Compound interest: `principal * (1 + rate)^periods`.
///
/// `rate` is a decimal fraction per period (0.05 = 5%); `periods` may be
/// fractional. Returns NaN for non-finite input or a rate below -100%
/// (`1 + rate < 0`), which has no meaningful real value.
pub fn compound_interest(principal: f64, rate: f64, periods: f64) -> f64 {
    if !all_finite(&[principal, rate, periods]) || 1.0 + rate < 0.0 {
        return f64::NAN;
    }
    principal * (1.0 + rate).powf(periods)
}

/// Future value with `compounds_per_year` compoundings per year.
///
/// `rate` is the nominal annual rate as a decimal fraction (0.12 = 12%).
/// Returns NaN when `compounds_per_year` is not positive, an input is not
/// finite, or the periodic rate (`rate / compounds_per_year`) is below
/// -100%.
pub fn future_value(principal: f64, rate: f64, years: f64, compounds_per_year: i64) -> f64 {
    if compounds_per_year <= 0 || !all_finite(&[principal, rate, years]) {
        return f64::NAN;
    }
    let n = compounds_per_year as f64;
    let periodic = rate / n;
    if 1.0 + periodic < 0.0 {
        return f64::NAN;
    }
    principal * (1.0 + periodic).powf(n * years)
}

/// Discount factor `1 / (1 + rate)^years`: the multiplier that turns a
/// future amount into its present value.
///
/// `rate` is a decimal fraction per year (0.05 = 5%). Returns NaN for
/// non-finite input or a rate at or below -100%, where discounting is
/// undefined.
pub fn discount_factor(rate: f64, years: f64) -> f64 {
    if !all_finite(&[rate, years]) || rate <= -1.0 {
        return f64::NAN;
    }
    (-years * rate.ln_1p()).exp()
}

/// Present value of a future amount discounted at `rate` for `years`.
///
/// `rate` is a decimal fraction per year. Equivalent to
/// `future * discount_factor(rate, years)`. Returns NaN when
/// `discount_factor` does or when `future` is not finite.
pub fn present_value(future: f64, rate: f64, years: f64) -> f64 {
    if !future.is_finite() {
        return f64::NAN;
    }
    future * discount_factor(rate, years)
}

/// Parse a comma separated cashflow list such as "-100,30,30,30".
///
/// Empty fields are ignored. Returns `None` when a field is not a finite
/// number. Unicode minus signs (U+2212 and U+2011) are accepted as "-".
fn parse_cashflows(text: &str) -> Option<Vec<f64>> {
    // At most one flow per comma, so pre-size to avoid repeated regrowth.
    let mut flows = Vec::with_capacity(text.matches(',').count() + 1);
    for field in text.split(',') {
        let field = field.trim();
        if field.is_empty() {
            continue;
        }
        // Only pay for an allocation when a unicode minus must be rewritten;
        // ASCII fields parse straight from the borrowed slice.
        let cleaned: Cow<'_, str> = if field.contains('\u{2212}') || field.contains('\u{2011}') {
            Cow::Owned(field.replace(['\u{2212}', '\u{2011}'], "-"))
        } else {
            Cow::Borrowed(field)
        };
        let value: f64 = cleaned.as_ref().parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        flows.push(value);
    }
    Some(flows)
}

/// Net present value of already parsed cashflows, the first at time 0.
///
/// `rate` is a decimal fraction per period. Returns NaN for a non-finite
/// rate or a rate at or below -100% (the discount factor would be zero or
/// change sign).
fn npv_of(rate: f64, flows: &[f64]) -> f64 {
    if !rate.is_finite() || rate <= -1.0 {
        return f64::NAN;
    }
    let base = 1.0 + rate;
    let mut discount = 1.0;
    let mut total = 0.0;
    for flow in flows {
        total += flow / discount;
        discount *= base;
    }
    total
}

/// Net present value of comma separated `cashflows` discounted at `rate`.
///
/// The first cashflow is at time 0 and is not discounted; `rate` is a
/// decimal fraction per period. Returns NaN when parsing fails or the rate
/// is not a finite value above -100%. An empty list yields 0.
pub fn npv(rate: f64, cashflows: &str) -> f64 {
    match parse_cashflows(cashflows) {
        Some(flows) => npv_of(rate, &flows),
        None => f64::NAN,
    }
}

/// Internal rate of return of already parsed cashflows.
///
/// Uses bisection on [-0.99, 10]. Returns NaN when the cashflows do not
/// change sign (no root is bracketed), when the bracket does not actually
/// contain a root, or when the NPV overflows while bracketing.
fn irr_of(flows: &[f64]) -> f64 {
    let has_positive = flows.iter().any(|flow| *flow > 0.0);
    let has_negative = flows.iter().any(|flow| *flow < 0.0);
    if flows.len() < 2 || !has_positive || !has_negative {
        return f64::NAN;
    }
    let mut low = -0.99;
    let mut high = 10.0;
    let mut f_low = npv_of(low, flows);
    let f_high = npv_of(high, flows);
    if !f_low.is_finite() || !f_high.is_finite() {
        return f64::NAN;
    }
    if f_low == 0.0 {
        return low;
    }
    if f_high == 0.0 {
        return high;
    }
    // Compare signs instead of multiplying: the product can overflow to
    // infinity or underflow to zero and hide a same-sign bracket.
    if (f_low < 0.0) == (f_high < 0.0) {
        return f64::NAN;
    }
    for _ in 0..200 {
        let mid = 0.5 * (low + high);
        let f_mid = npv_of(mid, flows);
        if !f_mid.is_finite() {
            return f64::NAN;
        }
        if f_mid == 0.0 || high - low < 1e-12 {
            return mid;
        }
        if (f_mid < 0.0) == (f_low < 0.0) {
            low = mid;
            f_low = f_mid;
        } else {
            high = mid;
        }
    }
    0.5 * (low + high)
}

/// Internal rate of return of comma separated `cashflows`.
///
/// The result is a decimal fraction per period (0.05 = 5%). Returns NaN
/// when parsing fails or no rate in [-0.99, 10] brackets a root.
pub fn irr(cashflows: &str) -> f64 {
    match parse_cashflows(cashflows) {
        Some(flows) => irr_of(&flows),
        None => f64::NAN,
    }
}

/// Fixed monthly payment for a fully amortizing loan.
///
/// `annual_rate_pct` is the nominal annual interest rate in percent
/// (5.0 = 5%); it is converted to a monthly rate as `pct / 100 / 12` and the
/// loan has `years * 12` monthly payments. Returns NaN for a negative
/// principal, a non-positive term, a monthly rate at or below -100%, or
/// non-finite input.
pub fn loan_payment(principal: f64, annual_rate_pct: f64, years: f64) -> f64 {
    if principal < 0.0 || !all_finite(&[principal, annual_rate_pct, years]) {
        return f64::NAN;
    }
    let months = years * 12.0;
    // `years` is finite (checked above), so this is exactly "months <= 0".
    if months <= 0.0 {
        return f64::NAN;
    }
    let monthly_rate = annual_rate_pct / 100.0 / 12.0;
    if monthly_rate <= -1.0 {
        return f64::NAN;
    }
    if monthly_rate == 0.0 {
        return principal / months;
    }
    // P * r / (1 - (1 + r)^-n) is equivalent to the textbook
    // P * r * (1 + r)^n / ((1 + r)^n - 1) but cannot overflow for large
    // rates or long terms. exp_m1/ln_1p keep small rates accurate.
    let denominator = -(months * monthly_rate.ln_1p()).exp_m1();
    principal * monthly_rate / denominator
}

/// Effective annual rate in percent for a nominal rate in percent
/// compounded `compounds_per_year` times per year.
///
/// Returns NaN for a non-positive compounding count, a periodic rate at or
/// below -100% (`nominal_pct / compounds_per_year <= -100`), or non-finite
/// input.
pub fn effective_rate(nominal_pct: f64, compounds_per_year: i64) -> f64 {
    if compounds_per_year <= 0 || !nominal_pct.is_finite() {
        return f64::NAN;
    }
    let n = compounds_per_year as f64;
    let periodic = nominal_pct / 100.0 / n;
    if periodic <= -1.0 {
        return f64::NAN;
    }
    (n * periodic.ln_1p()).exp_m1() * 100.0
}

/// Real return in percent after inflation (both arguments in percent),
/// using Fisher's equation `(1 + nominal) / (1 + inflation) - 1`.
///
/// Rewritten as `(nominal - inflation) / (1 + inflation)` to avoid
/// cancellation when the two rates are close. Returns NaN when inflation is
/// at or below -100% (the price level would be zero or negative) or an
/// input is not finite.
pub fn real_return(nominal_pct: f64, inflation_pct: f64) -> f64 {
    if !all_finite(&[nominal_pct, inflation_pct]) {
        return f64::NAN;
    }
    let nominal = nominal_pct / 100.0;
    let inflation = inflation_pct / 100.0;
    if 1.0 + inflation <= 0.0 {
        return f64::NAN;
    }
    (nominal - inflation) / (1.0 + inflation) * 100.0
}

/// Years needed to double an investment at `rate_pct` percent, rule of 72:
/// `72 / rate_pct`.
///
/// Returns NaN for a non-positive or non-finite rate.
pub fn rule_of_72(rate_pct: f64) -> f64 {
    if !rate_pct.is_finite() || rate_pct <= 0.0 {
        return f64::NAN;
    }
    72.0 / rate_pct
}

/// Compound annual growth rate in percent:
/// `((end / begin)^(1 / years) - 1) * 100`.
///
/// `begin` must be positive, `end` non-negative and `years` positive.
/// Returns NaN otherwise or for non-finite input; `end = 0` gives -100%.
pub fn cagr(begin: f64, end: f64, years: f64) -> f64 {
    if !all_finite(&[begin, end, years]) || begin <= 0.0 || end < 0.0 || years <= 0.0 {
        return f64::NAN;
    }
    ((end / begin).ln() / years).exp_m1() * 100.0
}

/// Simple (non-compounding) interest earned:
/// `principal * rate_pct / 100 * years`.
///
/// `rate_pct` is the yearly rate in percent. Negative principal or years
/// are treated algebraically (a debt or a past period). Returns NaN for
/// non-finite input.
pub fn simple_interest(principal: f64, rate_pct: f64, years: f64) -> f64 {
    if !all_finite(&[principal, rate_pct, years]) {
        return f64::NAN;
    }
    principal * rate_pct / 100.0 * years
}

/// Cumulative interest paid after `months_paid` payments of a fully
/// amortizing loan.
///
/// `annual_rate_pct` is the nominal annual rate in percent and `years` the
/// term. `months_paid` counts monthly payments already made and is clamped
/// to the term. Returns 0 before the first payment, NaN for the same invalid
/// inputs as `loan_payment`, or NaN when the balance computation overflows.
pub fn amortization_interest(
    principal: f64,
    annual_rate_pct: f64,
    years: f64,
    months_paid: i64,
) -> f64 {
    let payment = loan_payment(principal, annual_rate_pct, years);
    if !payment.is_finite() {
        return f64::NAN;
    }
    let months = years * 12.0;
    let paid_months = (months_paid as f64).clamp(0.0, months);
    if paid_months <= 0.0 {
        return 0.0;
    }
    let monthly_rate = annual_rate_pct / 100.0 / 12.0;
    if monthly_rate == 0.0 {
        return 0.0;
    }
    // (1 + r)^k - 1 via exp_m1 for accuracy at small rates.
    let growth = (paid_months * monthly_rate.ln_1p()).exp_m1();
    let balance = principal * (1.0 + growth) - payment * growth / monthly_rate;
    let interest = payment * paid_months - (principal - balance);
    if interest.is_finite() {
        interest
    } else {
        f64::NAN
    }
}

/// Break-even quantity: `fixed / (price - variable)`.
///
/// `fixed` is the total fixed cost, `price` the unit price and `variable`
/// the unit variable cost. Returns NaN when the contribution margin
/// (`price - variable`) is not positive, because no break-even exists, or
/// for non-finite input.
pub fn break_even(fixed: f64, price: f64, variable: f64) -> f64 {
    if !all_finite(&[fixed, price, variable]) {
        return f64::NAN;
    }
    let margin = price - variable;
    if margin <= 0.0 {
        return f64::NAN;
    }
    fixed / margin
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory database");
        register(&conn).expect("register finance functions");
        conn
    }

    fn scalar(conn: &Connection, sql: &str) -> f64 {
        conn.query_row(sql, [], |row| row.get::<_, f64>(0))
            .expect("scalar query")
    }

    fn approx(actual: f64, expected: f64, tol: f64) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected} +/- {tol}, got {actual}"
        );
    }

    #[test]
    fn compounding_and_discounting() {
        let db = conn();
        approx(
            scalar(&db, "SELECT compound_interest(1000.0, 0.1, 2.0)"),
            1210.0,
            1e-9,
        );
        approx(
            scalar(&db, "SELECT compound_interest(1000.0, 0.0, 5.0)"),
            1000.0,
            1e-12,
        );
        approx(
            scalar(&db, "SELECT future_value(1000.0, 0.12, 1.0, 12)"),
            1126.825030,
            1e-6,
        );
        approx(
            scalar(&db, "SELECT present_value(1100.0, 0.1, 1.0)"),
            1000.0,
            1e-9,
        );
        approx(
            scalar(&db, "SELECT present_value(1000.0, 0.05, 10.0)"),
            613.9132535,
            1e-6,
        );
        // discount_factor is exactly the present-value multiplier.
        approx(
            scalar(&db, "SELECT discount_factor(0.1, 2.0)"),
            1.0 / 1.21,
            1e-12,
        );
        approx(
            scalar(&db, "SELECT present_value(1.0, 0.1, 2.0)"),
            scalar(&db, "SELECT discount_factor(0.1, 2.0)"),
            1e-12,
        );
    }

    #[test]
    fn npv_discounts_each_cashflow() {
        let db = conn();
        approx(
            scalar(&db, "SELECT npv(0.0, '-100,30,30,30')"),
            -10.0,
            1e-12,
        );
        let expected = -100.0 + 30.0 / 1.1 + 30.0 / 1.21 + 30.0 / 1.331;
        approx(
            scalar(&db, "SELECT npv(0.1, '-100,30,30,30')"),
            expected,
            1e-9,
        );
        // First cashflow is undiscounted.
        approx(scalar(&db, "SELECT npv(0.5, '100')"), 100.0, 1e-12);
        // Spaces, a trailing comma, and an empty field are tolerated.
        approx(
            scalar(&db, "SELECT npv(0.0, ' -100, 30 ,30,30,')"),
            -10.0,
            1e-12,
        );
        // Unicode minus signs (U+2212, U+2011) are accepted.
        approx(
            scalar(&db, "SELECT npv(0.0, '\u{2212}100,30,30,30')"),
            -10.0,
            1e-12,
        );
        approx(
            scalar(&db, "SELECT npv(0.0, '\u{2011}100,30,30,30')"),
            -10.0,
            1e-12,
        );
        // An empty list has zero present value.
        approx(scalar(&db, "SELECT npv(0.1, '')"), 0.0, 1e-12);
    }

    #[test]
    fn irr_finds_the_break_even_rate() {
        let db = conn();
        let rate = scalar(&db, "SELECT irr('-1000,500,500,500')");
        assert!(rate > 0.2 && rate < 0.25, "unexpected IRR: {rate}");
        let residual = scalar(&db, &format!("SELECT npv({rate}, '-1000,500,500,500')"));
        approx(residual, 0.0, 1e-6);
        // A single-sign cashflow has no IRR.
        assert!(irr("").is_nan());
    }

    #[test]
    fn loan_payment_amortizes_the_loan() {
        let db = conn();
        // Zero interest: the payment is simply principal / months.
        approx(
            scalar(&db, "SELECT loan_payment(120000.0, 0.0, 10.0)"),
            1000.0,
            1e-9,
        );
        let payment = scalar(&db, "SELECT loan_payment(1000000.0, 3.0, 30.0)");
        assert!(
            payment > 4215.0 && payment < 4217.0,
            "unexpected payment: {payment}"
        );
        // The payment must drive the balance to zero after 360 months.
        let monthly = 0.03f64 / 12.0;
        let growth = (1.0 + monthly).powi(360);
        let balance = 1_000_000.0 * growth - payment * (growth - 1.0) / monthly;
        approx(balance, 0.0, 1e-6);
    }

    #[test]
    fn amortization_interest_accumulates() {
        let db = conn();
        let principal = 1_000_000.0;
        let payment = scalar(&db, "SELECT loan_payment(1000000.0, 3.0, 30.0)");
        // The first payment's interest is the opening balance times the
        // monthly rate.
        let first = scalar(&db, "SELECT amortization_interest(1000000.0, 3.0, 30.0, 1)");
        approx(first, principal * 0.03 / 12.0, 1e-6);
        // After the full term, all interest over the loan has been paid.
        let at_end = scalar(
            &db,
            "SELECT amortization_interest(1000000.0, 3.0, 30.0, 360)",
        );
        approx(at_end, payment * 360.0 - principal, 1e-6);
        // Payments beyond the term are clamped to the term.
        approx(
            scalar(
                &db,
                "SELECT amortization_interest(1000000.0, 3.0, 30.0, 999)",
            ),
            at_end,
            1e-6,
        );
        // Halfway, the interest paid is between the first payment and the
        // total.
        let half = scalar(
            &db,
            "SELECT amortization_interest(1000000.0, 3.0, 30.0, 180)",
        );
        assert!(half > first && half < at_end);
        // Nothing paid yet, or a zero rate: no interest.
        approx(
            scalar(&db, "SELECT amortization_interest(1000000.0, 3.0, 30.0, 0)"),
            0.0,
            1e-12,
        );
        approx(
            scalar(&db, "SELECT amortization_interest(120000.0, 0.0, 10.0, 60)"),
            0.0,
            1e-12,
        );
    }

    #[test]
    fn rate_conversions() {
        let db = conn();
        approx(
            scalar(&db, "SELECT effective_rate(12.0, 12)"),
            12.68250301319698,
            1e-9,
        );
        approx(scalar(&db, "SELECT effective_rate(12.0, 1)"), 12.0, 1e-12);
        approx(
            scalar(&db, "SELECT real_return(5.0, 2.0)"),
            2.941176470588225,
            1e-9,
        );
        approx(scalar(&db, "SELECT real_return(10.0, 10.0)"), 0.0, 1e-12);
        approx(scalar(&db, "SELECT rule_of_72(8.0)"), 9.0, 1e-12);
        approx(scalar(&db, "SELECT rule_of_72(6.0)"), 12.0, 1e-12);
    }

    #[test]
    fn new_helpers() {
        let db = conn();
        // 100 -> 121 over two years is 10% per year.
        approx(scalar(&db, "SELECT cagr(100.0, 121.0, 2.0)"), 10.0, 1e-9);
        // A total loss is -100%.
        approx(scalar(&db, "SELECT cagr(100.0, 0.0, 2.0)"), -100.0, 1e-9);
        approx(
            scalar(&db, "SELECT simple_interest(1000.0, 5.0, 3.0)"),
            150.0,
            1e-12,
        );
        approx(
            scalar(&db, "SELECT break_even(1000.0, 25.0, 5.0)"),
            50.0,
            1e-12,
        );
    }

    #[test]
    fn extreme_rates_stay_finite() {
        // 1000% annual over 30 years overflowed the (1 + r)^n form.
        let payment = loan_payment(1_000_000.0, 1_000.0, 30.0);
        assert!(payment.is_finite() && payment > 0.0);
        // For a huge rate the payment approaches interest-only.
        approx(payment, 1_000_000.0 * 1_000.0 / 100.0 / 12.0, 1.0);
    }

    #[test]
    fn invalid_inputs_yield_nan() {
        assert!(future_value(1000.0, 0.1, 1.0, 0).is_nan());
        assert!(future_value(1000.0, 0.1, 1.0, -12).is_nan());
        assert!(effective_rate(12.0, 0).is_nan());
        assert!(irr("-100,-100").is_nan());
        assert!(irr("not,a,number").is_nan());
        assert!(irr("").is_nan());
        assert!(rule_of_72(0.0).is_nan());
        assert!(rule_of_72(-5.0).is_nan());
        assert!(real_return(5.0, -100.0).is_nan());
        assert!(real_return(5.0, -150.0).is_nan());
        assert!(loan_payment(1000.0, 5.0, 0.0).is_nan());
        assert!(loan_payment(-1000.0, 5.0, 10.0).is_nan());
        assert!(loan_payment(1000.0, -1300.0, 10.0).is_nan());
        // A rate at or below -100% cannot be discounted.
        assert!(present_value(1000.0, -1.0, 1.0).is_nan());
        assert!(discount_factor(-1.5, 1.0).is_nan());
        assert!(npv(-1.0, "-100,30").is_nan());
        assert!(npv(0.0, "1,not").is_nan());
        // Non-finite input is rejected.
        assert!(compound_interest(f64::INFINITY, 0.1, 1.0).is_nan());
        assert!(compound_interest(1000.0, f64::NAN, 1.0).is_nan());
        // Break-even needs a positive contribution margin.
        assert!(break_even(1000.0, 10.0, 10.0).is_nan());
        assert!(break_even(1000.0, 5.0, 10.0).is_nan());
        // CAGR needs a positive start and horizon.
        assert!(cagr(0.0, 100.0, 1.0).is_nan());
        assert!(cagr(-100.0, 200.0, 1.0).is_nan());
        assert!(cagr(100.0, 200.0, 0.0).is_nan());
    }
}
