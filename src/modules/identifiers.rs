//! 識別子（ISBN / EAN / UPC / IMEI / VIN / IBAN / マイナンバー / 法人番号 / 郵便番号）。
//!
//! 登録するスカラー関数:
//!
//! - `isbn10_check_digit(body9)` / `isbn10_valid(isbn)`
//! - `isbn13_check_digit(body12)` / `isbn13_valid(isbn)`
//! - `isbn10_to_13(isbn10)` / `isbn13_to_10(isbn13)`
//! - `ean13_check_digit(body12)` / `ean13_valid(code)`
//! - `upca_check_digit(body11)` / `upca_valid(code)`
//! - `imei_check_digit(body14)` / `imei_valid(imei)`
//! - `vin_check_digit(vin)` / `vin_valid(vin)`
//! - `iban_check_digits(iban)` / `iban_valid(iban)`
//! - `mynumber_valid(number)` / `corporate_number_valid(number)`
//! - `jp_postal_normalize(code)`
//!
//! チェック文字・チェック数字を返す関数は、無効な長さや文字なら NULL を返す。
//! 妥当性を返す関数は 0 / 1 を返す。ハイフン（ASCII の `-`、U+2010..U+2015、
//! 全角の U+30FC）と空白は共通ヘルパで除去する。

use rusqlite::Connection;

use crate::util::{flags, s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("isbn10_check_digit", 1, flags(), |ctx| {
        Ok(isbn10_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("isbn13_check_digit", 1, flags(), |ctx| {
        Ok(isbn13_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("isbn10_to_13", 1, flags(), |ctx| {
        Ok(isbn10_to_13(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("isbn13_to_10", 1, flags(), |ctx| {
        Ok(isbn13_to_10(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("ean13_check_digit", 1, flags(), |ctx| {
        Ok(ean13_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("upca_check_digit", 1, flags(), |ctx| {
        Ok(upca_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("upca_valid", 1, flags(), |ctx| {
        Ok(b(upca_valid(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("imei_check_digit", 1, flags(), |ctx| {
        Ok(imei_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("vin_check_digit", 1, flags(), |ctx| {
        Ok(vin_check_digit(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("iban_check_digits", 1, flags(), |ctx| {
        Ok(iban_check_digits(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("corporate_number_valid", 1, flags(), |ctx| {
        Ok(b(corporate_number_valid(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("jp_postal_normalize", 1, flags(), |ctx| {
        Ok(jp_postal_normalize(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// bool を SQLite の INTEGER (0/1) に変換する。
fn b(value: bool) -> i64 {
    i64::from(value)
}

/// ハイフン・空白を除去する。
///
/// ASCII の `-` と空白に加え、Unicode の各種ダッシュ U+2010..U+2015、全角の
/// 長音記号 U+30FC、および任意の空白文字を取り除く。
fn normalize(input: &str) -> String {
    input
        .chars()
        .filter(|&c| match c {
            '-' | ' ' | '\u{30FC}' => false,
            '\u{2010}'..='\u{2015}' => false,
            c => !c.is_whitespace(),
        })
        .collect()
}

/// 正規化して大文字化した ASCII 文字列。非 ASCII を含む場合は `None`。
fn normalized_ascii(input: &str) -> Option<String> {
    let text = normalize(input).to_ascii_uppercase();
    text.is_ascii().then_some(text)
}

/// 数字だけからなる固定長文字列を取り出す。
fn digits(text: &str, len: usize) -> Option<&str> {
    (text.len() == len && text.bytes().all(|byte| byte.is_ascii_digit())).then_some(text)
}

/// EAN-13 / ISBN-13 / UPC-A 共通の重み付きチェック数字。
fn mod10_check(body: &str, first_weight: u32) -> Option<String> {
    if !body.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut sum = 0u32;
    for (i, byte) in body.bytes().enumerate() {
        let digit = u32::from(byte - b'0');
        let weight = if i % 2 == 0 {
            first_weight
        } else {
            4 - first_weight
        };
        sum += digit * weight;
    }
    Some(((10 - sum % 10) % 10).to_string())
}

fn isbn10_check_digit(body9: &str) -> Option<String> {
    let text = normalized_ascii(body9)?;
    let body = digits(&text, 9)?;
    let sum: u32 = body
        .bytes()
        .enumerate()
        .map(|(i, byte)| u32::from(byte - b'0') * (10 - i as u32))
        .sum();
    let check = (11 - sum % 11) % 11;
    Some(if check == 10 {
        "X".to_string()
    } else {
        check.to_string()
    })
}

fn isbn10_valid(isbn: &str) -> bool {
    let Some(text) = normalized_ascii(isbn) else {
        return false;
    };
    if text.len() != 10 {
        return false;
    }
    let (body, last) = text.split_at(9);
    if !body.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    if !(last.as_bytes()[0].is_ascii_digit() || last == "X") {
        return false;
    }
    isbn10_check_digit(body).is_some_and(|check| check == last)
}

fn isbn13_check_digit(body12: &str) -> Option<String> {
    let text = normalized_ascii(body12)?;
    let body = digits(&text, 12)?;
    mod10_check(body, 1)
}

fn isbn13_valid(isbn: &str) -> bool {
    let Some(text) = normalized_ascii(isbn) else {
        return false;
    };
    if text.len() != 13 {
        return false;
    }
    let (body, last) = text.split_at(12);
    isbn13_check_digit(body).is_some_and(|check| check == last)
}

fn isbn10_to_13(isbn10: &str) -> Option<String> {
    let text = normalized_ascii(isbn10)?;
    if !isbn10_valid(&text) {
        return None;
    }
    let body = format!("978{}", &text[..9]);
    let check = isbn13_check_digit(&body)?;
    Some(format!("{body}{check}"))
}

fn isbn13_to_10(isbn13: &str) -> Option<String> {
    let text = normalized_ascii(isbn13)?;
    if !isbn13_valid(&text) || !text.starts_with("978") {
        return None;
    }
    let body = &text[3..12];
    let check = isbn10_check_digit(body)?;
    Some(format!("{body}{check}"))
}

fn ean13_check_digit(body12: &str) -> Option<String> {
    isbn13_check_digit(body12)
}

#[cfg(test)]
fn ean13_valid(code: &str) -> bool {
    isbn13_valid(code)
}

fn upca_check_digit(body11: &str) -> Option<String> {
    let text = normalized_ascii(body11)?;
    let body = digits(&text, 11)?;
    mod10_check(body, 3)
}

fn upca_valid(code: &str) -> bool {
    let Some(text) = normalized_ascii(code) else {
        return false;
    };
    if text.len() != 12 {
        return false;
    }
    let (body, last) = text.split_at(11);
    upca_check_digit(body).is_some_and(|check| check == last)
}

fn imei_check_digit(body14: &str) -> Option<String> {
    let text = normalized_ascii(body14)?;
    let body = digits(&text, 14)?;
    let mut sum = 0u32;
    for (i, byte) in body.bytes().enumerate() {
        let mut digit = u32::from(byte - b'0');
        if i % 2 == 1 {
            digit *= 2;
            if digit > 9 {
                digit -= 9;
            }
        }
        sum += digit;
    }
    Some(((10 - sum % 10) % 10).to_string())
}

#[cfg(test)]
fn imei_valid(imei: &str) -> bool {
    let Some(text) = normalized_ascii(imei) else {
        return false;
    };
    if text.len() != 15 {
        return false;
    }
    let (body, last) = text.split_at(14);
    imei_check_digit(body).is_some_and(|check| check == last)
}

/// VIN の 1 文字を数値に変換する（I, O, Q は不可）。
fn vin_value(c: char) -> Option<u32> {
    Some(match c {
        '0'..='9' => c as u32 - '0' as u32,
        'A' | 'J' => 1,
        'B' | 'K' | 'S' => 2,
        'C' | 'L' | 'T' => 3,
        'D' | 'M' | 'U' => 4,
        'E' | 'N' | 'V' => 5,
        'F' | 'W' => 6,
        'G' | 'P' | 'X' => 7,
        'H' | 'Y' => 8,
        'R' | 'Z' => 9,
        _ => return None,
    })
}

fn vin_check_digit(vin: &str) -> Option<String> {
    const WEIGHTS: [u32; 17] = [8, 7, 6, 5, 4, 3, 2, 10, 0, 9, 8, 7, 6, 5, 4, 3, 2];
    let text = normalized_ascii(vin)?;
    if text.len() != 17 {
        return None;
    }
    let mut sum = 0u32;
    for (c, weight) in text.chars().zip(WEIGHTS) {
        sum += vin_value(c)? * weight;
    }
    let check = sum % 11;
    Some(if check == 10 {
        "X".to_string()
    } else {
        check.to_string()
    })
}

#[cfg(test)]
fn vin_valid(vin: &str) -> bool {
    let Some(text) = normalized_ascii(vin) else {
        return false;
    };
    if text.len() != 17 {
        return false;
    }
    vin_check_digit(&text).is_some_and(|check| text.as_bytes()[8] == check.as_bytes()[0])
}

/// MOD-97 を 1 桁ずつ計算する（英字は A=10 .. Z=35）。
fn mod97(input: &str) -> Option<u32> {
    let mut remainder = 0u32;
    for c in input.chars() {
        let value = match c {
            '0'..='9' => c as u32 - '0' as u32,
            'A'..='Z' => c as u32 - 'A' as u32 + 10,
            _ => return None,
        };
        if value >= 10 {
            remainder = (remainder * 100 + value) % 97;
        } else {
            remainder = (remainder * 10 + value) % 97;
        }
    }
    Some(remainder)
}

fn iban_check_digits(iban: &str) -> Option<String> {
    let text = normalized_ascii(iban)?;
    if text.len() < 4 {
        return None;
    }
    let (country, bban) = text.split_at(2);
    if !country.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    let bban = &bban[2..];
    let remainder = mod97(&format!("{bban}{country}00"))?;
    Some(format!("{:02}", 98 - remainder))
}

#[cfg(test)]
fn iban_valid(iban: &str) -> bool {
    let Some(text) = normalized_ascii(iban) else {
        return false;
    };
    if text.len() < 8 {
        return false;
    }
    let bytes = text.as_bytes();
    if !(bytes[0].is_ascii_uppercase()
        && bytes[1].is_ascii_uppercase()
        && bytes[2].is_ascii_digit()
        && bytes[3].is_ascii_digit())
    {
        return false;
    }
    let rearranged = format!("{}{}", &text[4..], &text[..4]);
    mod97(&rearranged) == Some(1)
}

#[cfg(test)]
fn mynumber_valid(number: &str) -> bool {
    let Some(text) = normalized_ascii(number) else {
        return false;
    };
    let Some(body) = digits(&text, 12) else {
        return false;
    };
    let digits: Vec<u32> = body.bytes().map(|byte| u32::from(byte - b'0')).collect();
    let mut sum = 0u32;
    // 検査用数字を除く先頭 11 桁について、右から n 番目（1 始まり）の係数 q は
    // n<=6 で n+1、7<=n<=11 で n-5。12 桁目は検査用数字そのもの。
    for n in 1..=11usize {
        let digit = digits[11 - n];
        let q = if n <= 6 { n as u32 + 1 } else { n as u32 - 5 };
        sum += digit * q;
    }
    let remainder = sum % 11;
    let check = if remainder <= 1 { 0 } else { 11 - remainder };
    check == digits[11]
}

fn corporate_number_valid(number: &str) -> bool {
    let Some(text) = normalized_ascii(number) else {
        return false;
    };
    let Some(body) = digits(&text, 13) else {
        return false;
    };
    let digits: Vec<u32> = body.bytes().map(|byte| u32::from(byte - b'0')).collect();
    let mut sum = 0u32;
    // 先頭 1 桁が検査用数字。残り 12 桁を右から n=1..12 とし、
    // 奇数位置は 1、偶数位置は 2 を掛ける。
    for n in 1..=12usize {
        let digit = digits[13 - n];
        let weight = if n % 2 == 1 { 1 } else { 2 };
        sum += digit * weight;
    }
    let check = 9 - sum % 9;
    check == digits[0]
}

fn jp_postal_normalize(code: &str) -> Option<String> {
    let text = normalized_ascii(code)?;
    digits(&text, 7).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_digits() {
        assert_eq!(isbn10_check_digit("030640615").as_deref(), Some("2"));
        assert_eq!(isbn13_check_digit("978030640615").as_deref(), Some("7"));
        assert_eq!(ean13_check_digit("400638133393").as_deref(), Some("1"));
        assert_eq!(upca_check_digit("03600029145").as_deref(), Some("2"));
        assert_eq!(imei_check_digit("49015420323751").as_deref(), Some("8"));
        assert_eq!(vin_check_digit("1M8GDM9AXKP042788").as_deref(), Some("X"));
        assert_eq!(
            iban_check_digits("DE89370400440532013000").as_deref(),
            Some("89")
        );
        // 無効な長さは NULL。
        assert_eq!(isbn10_check_digit("123"), None);
        assert_eq!(imei_check_digit("123"), None);
    }

    #[test]
    fn valid_known_examples() {
        assert!(isbn10_valid("0306406152"));
        assert!(isbn13_valid("9780306406157"));
        assert!(ean13_valid("4006381333931"));
        assert!(upca_valid("036000291452"));
        assert!(imei_valid("490154203237518"));
        assert!(vin_valid("1M8GDM9AXKP042788"));
        assert!(iban_valid("DE89370400440532013000"));
        assert!(mynumber_valid("123456789018"));
        assert!(corporate_number_valid("7000012050002"));
    }

    #[test]
    fn invalid_examples() {
        assert!(!isbn10_valid("0306406153"));
        assert!(!isbn13_valid("9780306406158"));
        assert!(!ean13_valid("4006381333932"));
        assert!(!upca_valid("036000291453"));
        assert!(!imei_valid("490154203237519"));
        assert!(!vin_valid("1M8GDM9A9KP042788"));
        assert!(!iban_valid("DE89370400440532013001"));
        assert!(!mynumber_valid("123456789019"));
        assert!(!corporate_number_valid("7000012050003"));
    }

    #[test]
    fn conversions() {
        assert_eq!(isbn10_to_13("0306406152").as_deref(), Some("9780306406157"));
        assert_eq!(isbn13_to_10("9780306406157").as_deref(), Some("0306406152"));
        // 979 始まりは ISBN-10 に変換できない。
        assert_eq!(isbn13_to_10("9790306406151"), None);
        assert_eq!(isbn10_to_13("0306406153"), None);
    }

    #[test]
    fn normalization_and_postal() {
        // U+2011 (非区切りハイフン) と全角スペースを除去する。
        assert!(isbn10_valid("030640615\u{2011}2"));
        assert!(isbn13_valid("978\u{3000}0306406157"));
        assert_eq!(jp_postal_normalize("123-4567").as_deref(), Some("1234567"));
        assert_eq!(
            jp_postal_normalize("123\u{2010}4567").as_deref(),
            Some("1234567")
        );
        assert_eq!(jp_postal_normalize("12345678"), None);
        assert_eq!(jp_postal_normalize("123-456"), None);
    }
}
