//! Locale-aware money formatting and parsing, currency metadata, compact
//! notation, English amount words and step rounding.
//!
//! Only `std` and `rusqlite` are used. Every helper is registered as a
//! deterministic SQLite scalar function by [`register`].

use crate::util::{flags, num, s};

/// Register all locale money functions on a connection.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("money_fmt_locale", 3, flags(), |ctx| {
        Ok(money_fmt_locale(num(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("money_parse_locale", 2, flags(), |ctx| {
        Ok(money_parse_locale(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("currency_decimals", 1, flags(), |ctx| {
        Ok(currency_decimals(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("currency_name", 1, flags(), |ctx| {
        Ok(currency_name(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("money_words", 2, flags(), |ctx| {
        Ok(money_words(num(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("money_compact", 1, flags(), |ctx| {
        Ok(money_compact(num(ctx, 0)?))
    })?;
    db.create_scalar_function("money_round_to", 2, flags(), |ctx| {
        Ok(money_round_to(num(ctx, 0)?, num(ctx, 1)?))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Locale formatting and parsing
// ---------------------------------------------------------------------------

/// Separators and symbol placement of a supported locale.
struct LocaleStyle {
    /// Thousands separator.
    group: char,
    /// Decimal separator.
    decimal: char,
    /// The currency symbol follows the amount (with a space) instead of
    /// leading it.
    suffix: bool,
}

/// Style for `locale`.
///
/// Only the language part matters, so `de_AT` and `de-DE` behave like
/// `de_DE`; unknown or empty locales fall back to `en_US`.
fn locale_style(locale: &str) -> LocaleStyle {
    let lang: String = locale
        .trim()
        .chars()
        .take_while(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    match lang.as_str() {
        // French normally groups with a narrow no-break space; a plain space
        // is used here so the output stays easy to read, compare and copy.
        "de" => LocaleStyle {
            group: '.',
            decimal: ',',
            suffix: true,
        },
        "fr" => LocaleStyle {
            group: ' ',
            decimal: ',',
            suffix: true,
        },
        "ja" => LocaleStyle {
            group: ',',
            decimal: '.',
            suffix: false,
        },
        _ => LocaleStyle {
            group: ',',
            decimal: '.',
            suffix: false,
        },
    }
}

/// Common currency symbol for an upper-case ISO code, if there is one.
fn symbol(code: &str) -> Option<&'static str> {
    Some(match code {
        "USD" => "$",
        "EUR" => "€",
        "GBP" => "£",
        "JPY" => "¥",
        "CNY" => "¥",
        "KRW" => "₩",
        "INR" => "₹",
        "RUB" => "₽",
        "BRL" => "R$",
        "BTC" | "XBT" => "₿",
        "TRY" => "₺",
        "NGN" => "₦",
        "PHP" => "₱",
        "THB" => "฿",
        "VND" => "₫",
        "UAH" => "₴",
        "ILS" => "₪",
        _ => return None,
    })
}

/// Format `amount` in `code` using the separators and symbol placement of
/// `locale`.
///
/// Supported locales are `en_US`, `de_DE`, `fr_FR` and `ja_JP` (only the
/// language part is looked at, and unknown locales behave like `en_US`).
/// The number of decimals follows [`currency_decimals`], e.g.
/// `money_fmt_locale(1234.56, 'EUR', 'de_DE')` -> `1.234,56 €`.
/// Non-finite amounts render as `NaN`, `inf` or `-inf`.
pub fn money_fmt_locale(amount: f64, code: &str, locale: &str) -> String {
    if !amount.is_finite() {
        return non_finite(amount);
    }
    let upper = code.trim().to_ascii_uppercase();
    let style = locale_style(locale);
    let decimals = currency_decimals(&upper).clamp(0, 8) as u32;
    let units = to_units(amount, decimals);
    let factor = pow10(decimals);
    let whole = units / factor;
    let fraction = units % factor;
    let mut number = group_digits(whole, style.group);
    if decimals > 0 {
        number.push(style.decimal);
        number.push_str(&format!("{:0width$}", fraction, width = decimals as usize));
    }
    let body = match symbol(&upper) {
        Some(sym) if style.suffix => format!("{} {}", number, sym),
        Some(sym) => format!("{}{}", sym, number),
        None => {
            if upper.is_empty() {
                number
            } else {
                // No known symbol: keep the ISO code after the amount, where
                // it never runs into the digits.
                format!("{} {}", number, upper)
            }
        }
    };
    if amount < 0.0 && units != 0 {
        format!("-{}", body)
    } else {
        body
    }
}

/// Parse a money string written with `locale` separators.
///
/// Currency symbols, whitespace and the locale grouping separator are
/// removed, the locale decimal separator becomes `.`, and a value wrapped in
/// parentheses or carrying a Unicode minus sign is negative. Text that is
/// not numeric yields `0.0` (the function never fails).
pub fn money_parse_locale(text: &str, locale: &str) -> f64 {
    let style = locale_style(locale);
    let trimmed = text.trim();
    let (body, paren_negative) = match trimmed.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        Some(inner) => (inner, true),
        None => (trimmed, false),
    };
    let mut cleaned = String::with_capacity(body.len());
    for c in body.chars() {
        if c.is_whitespace() || is_currency_symbol(c) {
            continue;
        }
        if c == style.group {
            continue;
        }
        if c == style.decimal {
            cleaned.push('.');
            continue;
        }
        match c {
            // Minus signs: ASCII, U+2212, en dash and em dash.
            '-' | '−' | '–' | '—' => cleaned.push('-'),
            '+' => {}
            _ => cleaned.push(c),
        }
    }
    // Some locales write the sign after the amount ("1.234,56-").
    if cleaned.ends_with('-') {
        cleaned.truncate(cleaned.len() - 1);
        cleaned.insert(0, '-');
    }
    if cleaned.is_empty() || cleaned == "-" {
        return 0.0;
    }
    match cleaned.parse::<f64>() {
        Ok(v) if v.is_finite() => {
            if paren_negative && v > 0.0 {
                -v
            } else {
                v
            }
        }
        _ => 0.0,
    }
}

/// True for characters commonly used as currency symbols.
fn is_currency_symbol(c: char) -> bool {
    matches!(
        c,
        '$' | '€'
            | '¥'
            | '£'
            | '₿'
            | '￥'
            | '₹'
            | '₽'
            | '₩'
            | '₪'
            | '₫'
            | '₴'
            | '₦'
            | '₱'
            | '฿'
            | '₡'
            | '₲'
            | '₵'
            | '₸'
            | '₺'
            | '₼'
            | '₾'
            | '¢'
            | '¤'
    )
}

// ---------------------------------------------------------------------------
// Currency metadata
// ---------------------------------------------------------------------------

/// Number of minor-unit digits for a currency code.
///
/// Zero for yen-like currencies, three for dinar-like ones, four for
/// `CLF`/`UYW`, eight for Bitcoin, and two for everything else (including
/// unknown codes): `JPY` -> 0, `USD` -> 2, `BHD` -> 3, `BTC` -> 8.
pub fn currency_decimals(code: &str) -> i64 {
    match code.trim().to_ascii_uppercase().as_str() {
        // Currencies without a minor unit.
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "PYG" | "XAF" | "XOF" | "XPF" | "BIF" | "DJF"
        | "GNF" | "KMF" | "RWF" | "UGX" | "VUV" => 0,
        // Three minor digits.
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        // Four minor digits.
        "CLF" | "UYW" => 4,
        // Crypto amounts are commonly quoted in the smallest unit.
        "BTC" | "XBT" => 8,
        // Everything else, including unknown codes.
        _ => 2,
    }
}

/// English name of a currency code: `USD` -> `US Dollar`,
/// `JPY` -> `Japanese Yen`, `EUR` -> `Euro`.
///
/// Lookup is case-insensitive and unknown codes are returned in upper case.
pub fn currency_name(code: &str) -> String {
    let upper = code.trim().to_ascii_uppercase();
    match upper.as_str() {
        "USD" => "US Dollar".to_string(),
        "EUR" => "Euro".to_string(),
        "JPY" => "Japanese Yen".to_string(),
        "GBP" => "British Pound".to_string(),
        "CNY" => "Chinese Yuan".to_string(),
        "KRW" => "South Korean Won".to_string(),
        "INR" => "Indian Rupee".to_string(),
        "CHF" => "Swiss Franc".to_string(),
        "CAD" => "Canadian Dollar".to_string(),
        "AUD" => "Australian Dollar".to_string(),
        "NZD" => "New Zealand Dollar".to_string(),
        "HKD" => "Hong Kong Dollar".to_string(),
        "SGD" => "Singapore Dollar".to_string(),
        "TWD" => "New Taiwan Dollar".to_string(),
        "THB" => "Thai Baht".to_string(),
        "VND" => "Vietnamese Dong".to_string(),
        "IDR" => "Indonesian Rupiah".to_string(),
        "MYR" => "Malaysian Ringgit".to_string(),
        "PHP" => "Philippine Peso".to_string(),
        "BRL" => "Brazilian Real".to_string(),
        "MXN" => "Mexican Peso".to_string(),
        "ZAR" => "South African Rand".to_string(),
        "SEK" => "Swedish Krona".to_string(),
        "NOK" => "Norwegian Krone".to_string(),
        "DKK" => "Danish Krone".to_string(),
        "PLN" => "Polish Zloty".to_string(),
        "CZK" => "Czech Koruna".to_string(),
        "HUF" => "Hungarian Forint".to_string(),
        "TRY" => "Turkish Lira".to_string(),
        "RUB" => "Russian Ruble".to_string(),
        "ILS" => "Israeli Shekel".to_string(),
        "AED" => "UAE Dirham".to_string(),
        "SAR" => "Saudi Riyal".to_string(),
        "QAR" => "Qatari Riyal".to_string(),
        "KWD" => "Kuwaiti Dinar".to_string(),
        "BHD" => "Bahraini Dinar".to_string(),
        "OMR" => "Omani Rial".to_string(),
        "JOD" => "Jordanian Dinar".to_string(),
        "IQD" => "Iraqi Dinar".to_string(),
        "LYD" => "Libyan Dinar".to_string(),
        "TND" => "Tunisian Dinar".to_string(),
        "PKR" => "Pakistani Rupee".to_string(),
        "BDT" => "Bangladeshi Taka".to_string(),
        "LKR" => "Sri Lankan Rupee".to_string(),
        "NPR" => "Nepalese Rupee".to_string(),
        "KES" => "Kenyan Shilling".to_string(),
        "NGN" => "Nigerian Naira".to_string(),
        "GHS" => "Ghanaian Cedi".to_string(),
        "EGP" => "Egyptian Pound".to_string(),
        "MAD" => "Moroccan Dirham".to_string(),
        "CLP" => "Chilean Peso".to_string(),
        "COP" => "Colombian Peso".to_string(),
        "PEN" => "Peruvian Sol".to_string(),
        "ARS" => "Argentine Peso".to_string(),
        "UYU" => "Uruguayan Peso".to_string(),
        "BTC" => "Bitcoin".to_string(),
        "ETH" => "Ether".to_string(),
        "XAU" => "Gold (troy ounce)".to_string(),
        // Clone instead of moving `upper` out of the borrowed match scrutinee.
        _ => upper.clone(),
    }
}

// ---------------------------------------------------------------------------
// English words
// ---------------------------------------------------------------------------

/// Number words from zero to nineteen.
const ONES: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];

/// Tens words indexed by the tens digit.
const TENS: [&str; 10] = [
    "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

/// Scale words for groups of three digits, up to the `u128` range.
const SCALES: [&str; 13] = [
    "",
    "thousand",
    "million",
    "billion",
    "trillion",
    "quadrillion",
    "quintillion",
    "sextillion",
    "septillion",
    "octillion",
    "nonillion",
    "decillion",
    "undecillion",
];

/// Element of `table` at `index`, or `""` when out of range (never panics).
fn word_at(table: &[&'static str], index: usize) -> &'static str {
    table.get(index).copied().unwrap_or("")
}

/// Words for `n` below one hundred, e.g. 34 -> `thirty-four`.
fn below_hundred(n: usize) -> String {
    if n < 20 {
        return word_at(&ONES, n).to_string();
    }
    let tens = word_at(&TENS, n / 10);
    let ones = n % 10;
    if ones == 0 {
        tens.to_string()
    } else {
        format!("{}-{}", tens, word_at(&ONES, ones))
    }
}

/// Words for `n` below one thousand, e.g. 234 -> `two hundred thirty-four`.
fn below_thousand(n: u128) -> String {
    let hundreds = (n / 100) as usize;
    let rest = (n % 100) as usize;
    let mut out = String::new();
    if hundreds > 0 {
        out.push_str(word_at(&ONES, hundreds));
        out.push_str(" hundred");
    }
    if rest > 0 {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&below_hundred(rest));
    }
    out
}

/// English words for a non-negative integer, e.g. 1234 ->
/// `one thousand two hundred thirty-four`.
fn number_words(n: u128) -> String {
    if n == 0 {
        return "zero".to_string();
    }
    let mut groups: Vec<u128> = Vec::new();
    let mut rest = n;
    while rest > 0 {
        groups.push(rest % 1000);
        rest /= 1000;
    }
    let mut out = String::new();
    for (idx, group) in groups.iter().enumerate().rev() {
        if *group == 0 {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&below_thousand(*group));
        let scale = word_at(&SCALES, idx);
        if !scale.is_empty() {
            out.push(' ');
            out.push_str(scale);
        }
    }
    out
}

/// Major and minor unit words for a currency:
/// `(major singular, major plural, minor singular, minor plural)`.
fn unit_names(code: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match code {
        "USD" | "CAD" | "AUD" | "NZD" | "HKD" | "SGD" | "TWD" => {
            ("dollar", "dollars", "cent", "cents")
        }
        "EUR" => ("euro", "euros", "cent", "cents"),
        "GBP" => ("pound", "pounds", "penny", "pence"),
        "JPY" => ("yen", "yen", "", ""),
        "KRW" => ("won", "won", "", ""),
        "CNY" => ("yuan", "yuan", "fen", "fen"),
        "INR" => ("rupee", "rupees", "paisa", "paise"),
        "CHF" => ("franc", "francs", "rappen", "rappen"),
        "MXN" => ("peso", "pesos", "centavo", "centavos"),
        "BRL" => ("real", "reais", "centavo", "centavos"),
        "BTC" | "XBT" => ("bitcoin", "bitcoins", "satoshi", "satoshis"),
        "BHD" | "KWD" | "OMR" | "JOD" | "IQD" | "LYD" | "TND" => {
            ("dinar", "dinars", "fils", "fils")
        }
        _ => ("unit", "units", "cent", "cents"),
    }
}

/// Spell an amount in English words with its currency unit, e.g.
/// `money_words(1234.56, 'USD')` ->
/// `one thousand two hundred thirty-four dollars and fifty-six cents`.
///
/// Decimals follow [`currency_decimals`], so JPY gets no minor part and BHD
/// uses fils. Non-finite amounts render as `NaN`, `inf` or `-inf`.
pub fn money_words(amount: f64, code: &str) -> String {
    if !amount.is_finite() {
        return non_finite(amount);
    }
    let upper = code.trim().to_ascii_uppercase();
    let decimals = currency_decimals(&upper).clamp(0, 8) as u32;
    let units = to_units(amount, decimals);
    let factor = pow10(decimals);
    let major = units / factor;
    let minor = units % factor;
    let (major_one, major_many, minor_one, minor_many) = unit_names(&upper);
    let mut out = String::new();
    if amount < 0.0 && units != 0 {
        out.push_str("minus ");
    }
    if major > 0 || minor == 0 {
        out.push_str(&number_words(major));
        out.push(' ');
        out.push_str(if major == 1 { major_one } else { major_many });
    }
    if minor > 0 {
        if !out.is_empty() {
            out.push_str(" and ");
        }
        out.push_str(&number_words(minor));
        out.push(' ');
        out.push_str(if minor == 1 { minor_one } else { minor_many });
    }
    out
}

// ---------------------------------------------------------------------------
// Compact notation and step rounding
// ---------------------------------------------------------------------------

/// Short human form with a K/M/B/T suffix and at most one decimal:
/// `1234567` -> `1.2M`, `1234` -> `1.2K`, `12` -> `12`.
///
/// A rounded value that reaches 1000 is promoted to the next suffix
/// (`999999` -> `1M`). Non-finite amounts render as `NaN`, `inf` or `-inf`.
pub fn money_compact(amount: f64) -> String {
    if !amount.is_finite() {
        return non_finite(amount);
    }
    const SUFFIXES: [&str; 7] = ["", "K", "M", "B", "T", "P", "E"];
    let sign = if amount < 0.0 { "-" } else { "" };
    let mut value = amount.abs();
    let mut idx = 0usize;
    while value >= 1000.0 && idx + 1 < SUFFIXES.len() {
        value /= 1000.0;
        idx += 1;
    }
    let mut rounded = round_half(value, 1);
    if rounded >= 1000.0 && idx + 1 < SUFFIXES.len() {
        rounded /= 1000.0;
        idx += 1;
    }
    format!(
        "{}{}{}",
        sign,
        trim_one_decimal(rounded),
        word_at(&SUFFIXES, idx)
    )
}

/// `1.0` -> `1`, `1.25` -> `1.3` (one decimal, trailing zero removed).
fn trim_one_decimal(value: f64) -> String {
    let mut text = format!("{:.1}", value);
    if text.ends_with(".0") {
        text.truncate(text.len() - 2);
    }
    text
}

/// Round half away from zero to `decimals` digits, tolerating binary noise.
fn round_half(value: f64, decimals: i32) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let factor = 10f64.powi(decimals.clamp(0, 10));
    let scaled = value * factor;
    if !scaled.is_finite() {
        // The scaling overflowed; the value is already far beyond the
        // precision of `decimals`.
        return value;
    }
    let frac = scaled.fract().abs();
    let tol = (scaled.abs() * f64::EPSILON).clamp(1e-9, 1e-6);
    let nudged = if (frac - 0.5).abs() <= tol {
        scaled + scaled.signum() * tol
    } else {
        scaled
    };
    nudged.round() / factor
}

/// Number of decimal places in the shortest text form of a finite value.
fn decimal_places(value: f64) -> i32 {
    let text = format!("{}", value.abs());
    match text.split_once('.') {
        Some((_, frac)) => frac.trim_end_matches('0').len().min(10) as i32,
        None => 0,
    }
}

/// Round `amount` to the nearest multiple of `step`, half away from zero:
/// `money_round_to(1.23, 0.05)` -> `1.25`.
///
/// A zero, negative-magnitude or non-finite `step` returns `amount`
/// unchanged, as do non-finite amounts.
pub fn money_round_to(amount: f64, step: f64) -> f64 {
    if !amount.is_finite() || !step.is_finite() || step == 0.0 {
        return amount;
    }
    let step = step.abs();
    let quotient = amount / step;
    if !quotient.is_finite() {
        return amount;
    }
    // Nudge quotients that binary floating point put a hair below a half
    // (0.35 / 0.1 = 3.4999...) so decimal steps round as a human expects.
    let frac = quotient.fract().abs();
    let tol = (quotient.abs() * f64::EPSILON).clamp(1e-9, 1e-6);
    let nudged = if (frac - 0.5).abs() <= tol {
        quotient + quotient.signum() * tol
    } else {
        quotient
    };
    let rounded = nudged.round() * step;
    if !rounded.is_finite() {
        return amount;
    }
    // Snap away binary noise (2.3000000000000003 -> 2.3) by re-rounding to
    // the decimal places the step itself has.
    round_half(rounded, decimal_places(step))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// `10^decimals` for `decimals <= 38` (10^38 still fits in `u128`).
fn pow10(decimals: u32) -> u128 {
    10u128.pow(decimals.min(38))
}

/// Amount in minor units as an unsigned integer, rounding half away from
/// zero. Values too large for `u128` saturate at `u128::MAX`.
fn to_units(amount: f64, decimals: u32) -> u128 {
    let decimals = decimals.min(8);
    let factor = pow10(decimals) as f64;
    let scaled = amount.abs() * factor;
    if !scaled.is_finite() {
        return u128::MAX;
    }
    // Nudge values a hair below a half so that e.g. 1.005 rounds to 1.01
    // instead of 1.00 with binary floating point.
    let frac = scaled.fract();
    let tol = (scaled * f64::EPSILON).clamp(1e-9, 1e-6);
    let nudged = if (frac - 0.5).abs() <= tol {
        scaled + tol
    } else {
        scaled
    };
    // Saturating cast: out-of-range values clamp instead of wrapping.
    nudged.round() as u128
}

/// Insert `sep` between groups of three digits.
fn group_digits(value: u128, sep: char) -> String {
    let digits = value.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// Shared rendering for non-finite amounts.
fn non_finite(amount: f64) -> String {
    if amount.is_nan() {
        "NaN".to_string()
    } else if amount > 0.0 {
        "inf".to_string()
    } else {
        "-inf".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn real(db: &Connection, sql: &str) -> rusqlite::Result<f64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn integer(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn formats_amounts_per_locale() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT money_fmt_locale(1234.56, 'EUR', 'de_DE')")?,
            "1.234,56 €"
        );
        assert_eq!(
            text(&db, "SELECT money_fmt_locale(1234.56, 'USD', 'en_US')")?,
            "$1,234.56"
        );
        assert_eq!(
            text(&db, "SELECT money_fmt_locale(1234.56, 'JPY', 'ja_JP')")?,
            "¥1,235"
        );
        assert_eq!(
            text(&db, "SELECT money_fmt_locale(-1234.5, 'EUR', 'fr_FR')")?,
            "-1 234,50 €"
        );
        // An unknown code has no symbol and is shown after the amount.
        assert_eq!(
            text(&db, "SELECT money_fmt_locale(1234.5, 'chf', 'de_DE')")?,
            "1.234,50 CHF"
        );
        Ok(())
    }

    #[test]
    fn parses_locale_separators() -> rusqlite::Result<()> {
        let db = setup()?;
        let v = real(&db, "SELECT money_parse_locale('1.234,56 €', 'de_DE')")?;
        assert!((v - 1234.56).abs() < 1e-9, "de_DE parsed {v}");
        let v = real(&db, "SELECT money_parse_locale('$1,234.56', 'en_US')")?;
        assert!((v - 1234.56).abs() < 1e-9, "en_US parsed {v}");
        let v = real(&db, "SELECT money_parse_locale('1 234,56 €', 'fr_FR')")?;
        assert!((v - 1234.56).abs() < 1e-9, "fr_FR parsed {v}");
        // Parentheses mean negative, and unparseable text falls back to 0.
        let v = real(&db, "SELECT money_parse_locale('(1.234,56)', 'de_DE')")?;
        assert!((v + 1234.56).abs() < 1e-9, "parens parsed {v}");
        let v = real(&db, "SELECT money_parse_locale('not money', 'en_US')")?;
        assert_eq!(v, 0.0);
        Ok(())
    }

    #[test]
    fn currency_metadata_tables() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(integer(&db, "SELECT currency_decimals('JPY')")?, 0);
        assert_eq!(integer(&db, "SELECT currency_decimals('usd')")?, 2);
        assert_eq!(integer(&db, "SELECT currency_decimals('BHD')")?, 3);
        assert_eq!(integer(&db, "SELECT currency_decimals('BTC')")?, 8);
        assert_eq!(integer(&db, "SELECT currency_decimals('ZZZ')")?, 2);
        assert_eq!(text(&db, "SELECT currency_name('USD')")?, "US Dollar");
        assert_eq!(text(&db, "SELECT currency_name('jpy')")?, "Japanese Yen");
        assert_eq!(text(&db, "SELECT currency_name('EUR')")?, "Euro");
        assert_eq!(text(&db, "SELECT currency_name('XYZ')")?, "XYZ");
        Ok(())
    }

    #[test]
    fn spells_amounts_in_words() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT money_words(1234.56, 'USD')")?,
            "one thousand two hundred thirty-four dollars and fifty-six cents"
        );
        assert_eq!(text(&db, "SELECT money_words(1, 'USD')")?, "one dollar");
        assert_eq!(text(&db, "SELECT money_words(0.01, 'USD')")?, "one cent");
        assert_eq!(text(&db, "SELECT money_words(0, 'EUR')")?, "zero euros");
        assert_eq!(
            text(&db, "SELECT money_words(1234, 'JPY')")?,
            "one thousand two hundred thirty-four yen"
        );
        assert_eq!(
            text(&db, "SELECT money_words(-12.5, 'USD')")?,
            "minus twelve dollars and fifty cents"
        );
        Ok(())
    }

    #[test]
    fn compacts_and_rounds_to_steps() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(text(&db, "SELECT money_compact(1234567)")?, "1.2M");
        assert_eq!(text(&db, "SELECT money_compact(1234)")?, "1.2K");
        assert_eq!(text(&db, "SELECT money_compact(12)")?, "12");
        assert_eq!(text(&db, "SELECT money_compact(-1500)")?, "-1.5K");
        assert_eq!(text(&db, "SELECT money_compact(999999)")?, "1M");
        let v = real(&db, "SELECT money_round_to(1.23, 0.05)")?;
        assert!((v - 1.25).abs() < 1e-9, "1.23 -> {v}");
        let v = real(&db, "SELECT money_round_to(1.22, 0.05)")?;
        assert!((v - 1.2).abs() < 1e-9, "1.22 -> {v}");
        let v = real(&db, "SELECT money_round_to(2.3, 0.1)")?;
        assert!((v - 2.3).abs() < 1e-9, "2.3 -> {v}");
        let v = real(&db, "SELECT money_round_to(-1.23, 0.05)")?;
        assert!((v + 1.25).abs() < 1e-9, "-1.23 -> {v}");
        // A zero step leaves the amount unchanged.
        let v = real(&db, "SELECT money_round_to(1.23, 0)")?;
        assert!((v - 1.23).abs() < 1e-9);
        Ok(())
    }
}
