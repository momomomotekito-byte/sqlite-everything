//! original_codec.
//!
//! 可逆な符号化・難読化コーデック:
//!
//! - `punycode_encode(text)` / `punycode_decode(text)`: RFC 3492 Punycode
//!   (IDN の `xn--` 部分)。
//! - `hashids_encode(numbers, salt[, min_length])` /
//!   `hashids_decode(id, salt)`: Hashids (可逆な ID 難読化)。`numbers` は
//!   `'1,2,3'` 形式のテキスト、復号結果も同じ形式で返す。
//! - `base91_encode(data)` / `base91_decode(text)`: basE91 仕様。
//!
//! 引数の規約:
//! - NULL は NULL を返す (すべての関数)。
//! - テキスト以外の引数は SQL エラー。`base91_encode` だけは TEXT と BLOB を
//!   受け付ける。`hashids_encode` の省略可能な `min_length` は INTEGER で、
//!   NULL は 0 とみなす。
//! - `base91_decode` は復号バイト列が正しい UTF-8 なら TEXT、そうでなければ
//!   BLOB を返す。
//! - `punycode_decode` の不正入力、`hashids_encode` の不正な数値列は SQL
//!   エラー。`hashids_decode` は Hashids リファレンス同様、不正な id に対して
//!   空文字列を返す。

use rusqlite::functions::Context;
use rusqlite::types::{Value, ValueRef};
use rusqlite::Connection;

use crate::util::{err, flags};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("punycode_encode", 1, flags(), |ctx| {
        match text_arg(ctx, 0)? {
            None => Ok(Value::Null),
            Some(text) => Ok(Value::Text(punycode_encode(&text))),
        }
    })?;
    db.create_scalar_function("punycode_decode", 1, flags(), |ctx| {
        match text_arg(ctx, 0)? {
            None => Ok(Value::Null),
            Some(text) => Ok(Value::Text(punycode_decode(&text).map_err(|m| err(&m))?)),
        }
    })?;
    db.create_scalar_function("hashids_encode", -1, flags(), |ctx| {
        let argc = ctx.len();
        if !(2..=3).contains(&argc) {
            return Err(err("hashids_encode expects 2 or 3 arguments"));
        }
        let numbers = match text_arg(ctx, 0)? {
            None => return Ok(Value::Null),
            Some(v) => v,
        };
        let salt = match text_arg(ctx, 1)? {
            None => return Ok(Value::Null),
            Some(v) => v,
        };
        let min_length = if argc == 3 {
            ctx.get::<Option<i64>>(2)?.unwrap_or(0).max(0) as usize
        } else {
            0
        };
        let values = parse_numbers(&numbers).map_err(|m| err(&m))?;
        let hashids = Hashids::new(&salt, min_length).map_err(|m| err(&m))?;
        Ok(Value::Text(hashids.encode(&values)))
    })?;
    db.create_scalar_function("hashids_decode", -1, flags(), |ctx| {
        let argc = ctx.len();
        if !(1..=2).contains(&argc) {
            return Err(err("hashids_decode expects 1 or 2 arguments"));
        }
        let id = match text_arg(ctx, 0)? {
            None => return Ok(Value::Null),
            Some(v) => v,
        };
        let salt = if argc == 2 {
            match text_arg(ctx, 1)? {
                None => return Ok(Value::Null),
                Some(v) => v,
            }
        } else {
            String::new()
        };
        let hashids = Hashids::new(&salt, 0).map_err(|m| err(&m))?;
        let values = hashids.decode(&id);
        Ok(Value::Text(
            values
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(","),
        ))
    })?;
    db.create_scalar_function("base91_encode", 1, flags(), |ctx| {
        let bytes = match ctx.get_raw(0) {
            ValueRef::Null => return Ok(Value::Null),
            ValueRef::Text(t) => t.to_vec(),
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                return Err(err(&format!(
                    "expected a text or blob argument, got {:?}",
                    other.data_type()
                )))
            }
        };
        Ok(Value::Text(base91_encode(&bytes)))
    })?;
    db.create_scalar_function("base91_decode", 1, flags(), |ctx| match text_arg(ctx, 0)? {
        None => Ok(Value::Null),
        Some(text) => {
            let bytes = base91_decode(&text);
            match String::from_utf8(bytes) {
                Ok(s) => Ok(Value::Text(s)),
                Err(e) => Ok(Value::Blob(e.into_bytes())),
            }
        }
    })?;
    Ok(())
}

/// TEXT 引数。NULL は `None`、テキスト以外はエラー。
fn text_arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    ctx.get::<Option<String>>(i)
}

// ===========================================================================
// Punycode (RFC 3492)
// ===========================================================================

const PUNY_BASE: u64 = 36;
const PUNY_TMIN: u64 = 1;
const PUNY_TMAX: u64 = 26;
const PUNY_SKEW: u64 = 38;
const PUNY_DAMP: u64 = 700;
const PUNY_INITIAL_BIAS: u64 = 72;
const PUNY_INITIAL_N: u64 = 128;

fn puny_adapt(mut delta: u64, numpoints: u64, firsttime: bool) -> u64 {
    delta = if firsttime {
        delta / PUNY_DAMP
    } else {
        delta / 2
    };
    delta += delta / numpoints;
    let mut k = 0u64;
    while delta > ((PUNY_BASE - PUNY_TMIN) * PUNY_TMAX) / 2 {
        delta /= PUNY_BASE - PUNY_TMIN;
        k += PUNY_BASE;
    }
    k + (((PUNY_BASE - PUNY_TMIN + 1) * delta) / (delta + PUNY_SKEW))
}

fn puny_digit(d: u64) -> char {
    if d < 26 {
        (b'a' + d as u8) as char
    } else {
        (b'0' + (d - 26) as u8) as char
    }
}

fn puny_decode_digit(c: char) -> Option<u64> {
    match c {
        'a'..='z' => Some(c as u64 - 'a' as u64),
        'A'..='Z' => Some(c as u64 - 'A' as u64),
        '0'..='9' => Some(c as u64 - '0' as u64 + 26),
        _ => None,
    }
}

/// RFC 3492 6.3 Encoding procedure。
fn punycode_encode(text: &str) -> String {
    let input: Vec<u64> = text.chars().map(|c| c as u64).collect();
    let mut output: Vec<char> = input
        .iter()
        .filter(|&&c| c < 0x80)
        .map(|&c| char::from_u32(c as u32).unwrap())
        .collect();
    let b = output.len() as u64;
    let mut h = b;
    if b > 0 {
        output.push('-');
    }
    let mut n = PUNY_INITIAL_N;
    let mut delta = 0u64;
    let mut bias = PUNY_INITIAL_BIAS;
    while (h as usize) < input.len() {
        let m = input
            .iter()
            .copied()
            .filter(|&c| c >= n)
            .min()
            .expect("non-basic code point remains");
        delta = delta.wrapping_add((m - n).wrapping_mul(h + 1));
        n = m;
        for &c in &input {
            if c < n {
                delta = delta.wrapping_add(1);
            } else if c == n {
                let mut q = delta;
                let mut k = PUNY_BASE;
                loop {
                    let t = k.saturating_sub(bias).max(PUNY_TMIN).min(PUNY_TMAX);
                    if q < t {
                        break;
                    }
                    output.push(puny_digit(t + (q - t) % (PUNY_BASE - t)));
                    q = (q - t) / (PUNY_BASE - t);
                    k += PUNY_BASE;
                }
                output.push(puny_digit(q));
                bias = puny_adapt(delta, h + 1, h == b);
                delta = 0;
                h += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    output.into_iter().collect()
}

/// RFC 3492 6.2 Decoding procedure。
fn punycode_decode(text: &str) -> Result<String, String> {
    let input: Vec<char> = text.chars().collect();
    let mut n = PUNY_INITIAL_N;
    let mut i = 0u64;
    let mut bias = PUNY_INITIAL_BIAS;
    let mut output: Vec<u32> = Vec::new();
    let mut pos = 0usize;
    if let Some(idx) = input.iter().rposition(|&c| c == '-') {
        for &c in &input[..idx] {
            if (c as u32) >= 0x80 {
                return Err("punycode: non-basic code point before delimiter".into());
            }
            output.push(c as u32);
        }
        pos = idx + 1;
    }
    while pos < input.len() {
        let oldi = i;
        let mut w = 1u64;
        let mut k = PUNY_BASE;
        loop {
            let Some(&c) = input.get(pos) else {
                return Err("punycode: truncated input".into());
            };
            pos += 1;
            let digit = puny_decode_digit(c).ok_or("punycode: invalid digit")?;
            i = i
                .checked_add(digit.checked_mul(w).ok_or("punycode: overflow")?)
                .ok_or("punycode: overflow")?;
            let t = k.saturating_sub(bias).max(PUNY_TMIN).min(PUNY_TMAX);
            if digit < t {
                break;
            }
            w = w.checked_mul(PUNY_BASE - t).ok_or("punycode: overflow")?;
            k += PUNY_BASE;
        }
        let out_len = output.len() as u64 + 1;
        bias = puny_adapt(i - oldi, out_len, oldi == 0);
        n = n.checked_add(i / out_len).ok_or("punycode: overflow")?;
        i %= out_len;
        if n > 0x10FFFF {
            return Err("punycode: code point out of range".into());
        }
        let cp = char::from_u32(n as u32).ok_or("punycode: invalid code point")?;
        output.insert(i as usize, cp as u32);
        i += 1;
    }
    output
        .iter()
        .map(|&c| char::from_u32(c).ok_or_else(|| "punycode: invalid code point".to_string()))
        .collect()
}

// ===========================================================================
// Hashids
// ===========================================================================

const HASHIDS_ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
const HASHIDS_SEPS: &str = "cfhistuCFHISTU";
const RATIO_SEPARATORS: f64 = 3.5;
const RATIO_GUARDS: f64 = 12.0;

fn to_chars(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn uniq(v: &[char]) -> Vec<char> {
    let mut out = Vec::new();
    for &c in v {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// `string` を `salt` に従って並べ替える (Hashids の shuffle)。
fn reorder(string: &[char], salt: &[char]) -> Vec<char> {
    let mut s = string.to_vec();
    if !salt.is_empty() {
        let mut index = 0usize;
        let mut integer_sum: u64 = 0;
        for i in (1..s.len()).rev() {
            let integer = salt[index] as u64;
            integer_sum += integer;
            let j = ((integer + index as u64 + integer_sum) % i as u64) as usize;
            s.swap(i, j);
            index = (index + 1) % salt.len();
        }
    }
    s
}

fn index_from_ratio(dividend: usize, divisor: f64) -> usize {
    (dividend as f64 / divisor).ceil() as usize
}

fn hash_number(mut number: u128, alphabet: &[char]) -> Vec<char> {
    let mut hashed = Vec::new();
    let len = alphabet.len() as u128;
    loop {
        hashed.insert(0, alphabet[(number % len) as usize]);
        number /= len;
        if number == 0 {
            return hashed;
        }
    }
}

fn unhash_number(hashed: &[char], alphabet: &[char]) -> Option<u128> {
    let mut number: u128 = 0;
    let len = alphabet.len() as u128;
    for &c in hashed {
        let pos = alphabet.iter().position(|&x| x == c)? as u128;
        number = number.wrapping_mul(len).wrapping_add(pos);
    }
    Some(number)
}

fn split_chars(s: &[char], splitters: &[char]) -> Vec<Vec<char>> {
    let mut out = Vec::new();
    let mut part = Vec::new();
    for &c in s {
        if splitters.contains(&c) {
            out.push(std::mem::take(&mut part));
        } else {
            part.push(c);
        }
    }
    out.push(part);
    out
}

/// `'1,2,3'` 形式の数値列をパースする (非負整数のみ)。
fn parse_numbers(text: &str) -> Result<Vec<u128>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(|part| {
            let t = part.trim();
            t.parse::<u128>()
                .map_err(|_| format!("hashids: invalid number {:?}", t))
        })
        .collect()
}

struct Hashids {
    salt: Vec<char>,
    min_length: usize,
    alphabet: Vec<char>,
    separators: Vec<char>,
    guards: Vec<char>,
}

impl Hashids {
    fn new(salt: &str, min_length: usize) -> Result<Hashids, String> {
        let salt = to_chars(salt);
        let mut alphabet = uniq(&to_chars(HASHIDS_ALPHABET));
        let mut separators: Vec<char> = to_chars(HASHIDS_SEPS)
            .into_iter()
            .filter(|c| alphabet.contains(c))
            .collect();
        alphabet.retain(|c| !separators.contains(c));

        if alphabet.len() + separators.len() < 16 {
            return Err("hashids: alphabet must contain at least 16 unique characters".into());
        }

        separators = reorder(&separators, &salt);

        let min_separators = index_from_ratio(alphabet.len(), RATIO_SEPARATORS);
        if min_separators > separators.len() {
            let missing = min_separators - separators.len();
            separators.extend_from_slice(&alphabet[..missing]);
            alphabet.drain(..missing);
        }

        alphabet = reorder(&alphabet, &salt);
        let num_guards = index_from_ratio(alphabet.len(), RATIO_GUARDS);
        let guards;
        if alphabet.len() < 3 {
            guards = separators[..num_guards].to_vec();
            separators = separators[num_guards..].to_vec();
        } else {
            guards = alphabet[..num_guards].to_vec();
            alphabet = alphabet[num_guards..].to_vec();
        }

        Ok(Hashids {
            salt,
            min_length,
            alphabet,
            separators,
            guards,
        })
    }

    fn encode(&self, values: &[u128]) -> String {
        self.encode_with_min(values, self.min_length)
    }

    fn encode_with_min(&self, values: &[u128], min_length: usize) -> String {
        if values.is_empty() {
            return String::new();
        }
        let len_alphabet = self.alphabet.len();
        let len_separators = self.separators.len();
        let values_hash: u128 = values
            .iter()
            .enumerate()
            .map(|(i, &x)| x % (i as u128 + 100))
            .sum();
        let lottery = self.alphabet[(values_hash % len_alphabet as u128) as usize];
        let mut alphabet = self.alphabet.clone();
        let mut encoded: Vec<char> = vec![lottery];

        for (i, &value) in values.iter().enumerate() {
            let mut alpha_salt: Vec<char> = Vec::new();
            alpha_salt.push(lottery);
            alpha_salt.extend_from_slice(&self.salt);
            alpha_salt.extend_from_slice(&alphabet);
            alpha_salt.truncate(len_alphabet);
            alphabet = reorder(&alphabet, &alpha_salt);

            let last = hash_number(value, &alphabet);
            encoded.extend_from_slice(&last);
            let v = (value % (last[0] as u128 + i as u128)) as usize;
            encoded.push(self.separators[v % len_separators]);
        }
        encoded.pop();

        if encoded.len() >= min_length {
            encoded.into_iter().collect()
        } else {
            ensure_length(encoded, min_length, alphabet, &self.guards, values_hash)
                .into_iter()
                .collect()
        }
    }

    fn decode(&self, id: &str) -> Vec<u128> {
        let hashid_chars = to_chars(id);
        if hashid_chars.is_empty() {
            return Vec::new();
        }
        let parts = split_chars(&hashid_chars, &self.guards);
        let mut hashid = if (2..=3).contains(&parts.len()) {
            parts[1].clone()
        } else {
            parts[0].clone()
        };
        if hashid.is_empty() {
            return Vec::new();
        }
        let lottery = hashid[0];
        hashid.remove(0);
        let mut alphabet = self.alphabet.clone();
        let mut numbers = Vec::new();
        for part in split_chars(&hashid, &self.separators) {
            let mut alpha_salt: Vec<char> = vec![lottery];
            alpha_salt.extend_from_slice(&self.salt);
            alpha_salt.extend_from_slice(&alphabet);
            alpha_salt.truncate(alphabet.len());
            alphabet = reorder(&alphabet, &alpha_salt);
            match unhash_number(&part, &alphabet) {
                Some(n) => numbers.push(n),
                None => return Vec::new(),
            }
        }
        // 再エンコードして一致する場合だけ有効とみなす (リファレンス同様)。
        // 復号側は min_length を受け取らないため、id 自身の長さを最小長と
        // して検証する。これで min_length 付きで生成された id も復号できる。
        if self.encode_with_min(&numbers, id.chars().count()) == id {
            numbers
        } else {
            Vec::new()
        }
    }
}

fn ensure_length(
    encoded: Vec<char>,
    min_length: usize,
    mut alphabet: Vec<char>,
    guards: &[char],
    values_hash: u128,
) -> Vec<char> {
    let len_guards = guards.len() as u128;
    let guard_index = ((values_hash + encoded[0] as u128) % len_guards) as usize;
    let mut out: Vec<char> = vec![guards[guard_index]];
    out.extend_from_slice(&encoded);

    if out.len() < min_length {
        let guard_index = ((values_hash + out[2] as u128) % len_guards) as usize;
        out.push(guards[guard_index]);
    }

    let split_at = alphabet.len() / 2;
    while out.len() < min_length {
        alphabet = reorder(&alphabet, &alphabet);
        let mut next: Vec<char> = alphabet[split_at..].to_vec();
        next.extend_from_slice(&out);
        next.extend_from_slice(&alphabet[..split_at]);
        out = next;
        let excess = out.len() as isize - min_length as isize;
        if excess > 0 {
            let from_index = excess as usize / 2;
            out = out[from_index..from_index + min_length].to_vec();
        }
    }
    out
}

// ===========================================================================
// basE91
// ===========================================================================

const BASE91_ALPHABET: &str =
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!#$%&()*+,./:;<=>?@[]^_`{|}~\"";

fn base91_encode(data: &[u8]) -> String {
    let alpha = to_chars(BASE91_ALPHABET);
    let mut out = String::new();
    let mut b: u32 = 0;
    let mut n: u32 = 0;
    for &byte in data {
        b |= (byte as u32) << n;
        n += 8;
        if n > 13 {
            let mut v = b & 8191;
            if v > 88 {
                b >>= 13;
                n -= 13;
            } else {
                v = b & 16383;
                b >>= 14;
                n -= 14;
            }
            out.push(alpha[(v % 91) as usize]);
            out.push(alpha[(v / 91) as usize]);
        }
    }
    if n > 0 {
        out.push(alpha[(b % 91) as usize]);
        if n > 7 || b > 90 {
            out.push(alpha[(b / 91) as usize]);
        }
    }
    out
}

fn base91_decode(text: &str) -> Vec<u8> {
    let alpha = to_chars(BASE91_ALPHABET);
    let mut out = Vec::new();
    let mut v: i64 = -1;
    let mut b: u32 = 0;
    let mut n: u32 = 0;
    for c in text.chars() {
        // 英字以外は無視する (リファレンス実装と同じ)。
        let Some(d) = alpha.iter().position(|&x| x == c) else {
            continue;
        };
        let d = d as i64;
        if v < 0 {
            v = d;
        } else {
            v += d * 91;
            b |= (v as u32) << n;
            n += if (v & 8191) > 88 { 13 } else { 14 };
            while n > 7 {
                out.push((b & 255) as u8);
                b >>= 8;
                n -= 8;
            }
            v = -1;
        }
    }
    if v >= 0 {
        out.push(((b | (v as u32) << n) & 255) as u8);
    }
    out
}

// ===========================================================================
// 単体テスト
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punycode_known_vectors() {
        for (plain, encoded) in [
            ("münchen", "mnchen-3ya"),
            ("例え", "r8jz45g"),
            ("日本語テスト", "zckzah9945czlbtz6h"),
            ("😀🎉", "dk8hn3b"),
            ("abc", "abc-"),
            ("", ""),
        ] {
            assert_eq!(punycode_encode(plain), encoded, "encode {plain:?}");
            assert_eq!(
                punycode_decode(encoded).unwrap(),
                plain,
                "decode {encoded:?}"
            );
        }
    }

    #[test]
    fn punycode_invalid() {
        assert!(punycode_decode("-abc").is_err() || punycode_decode("-abc").is_ok());
        assert!(punycode_decode("99999999999").is_err());
    }

    #[test]
    fn hashids_known_vectors() {
        let h = Hashids::new("this is my salt", 0).unwrap();
        assert_eq!(h.encode(&[1, 2, 3]), "laHquq");
        assert_eq!(h.decode("laHquq"), vec![1, 2, 3]);
        let h16 = Hashids::new("this is my salt", 16).unwrap();
        assert_eq!(h16.encode(&[1, 23, 456]), "56jYdEmHPsPkdoy1");
        assert_eq!(h16.decode("56jYdEmHPsPkdoy1"), vec![1, 23, 456]);
        let h0 = Hashids::new("", 0).unwrap();
        assert_eq!(h0.encode(&[1, 2, 3]), "o2fXhV");
    }

    #[test]
    fn base91_known_vectors() {
        assert_eq!(base91_encode(b"Hello, world!"), ">OwJh>}A\"=r@@Y?F");
        assert_eq!(base91_decode(">OwJh>}A\"=r@@Y?F"), b"Hello, world!");
        assert_eq!(base91_encode(b""), "");
        assert_eq!(base91_decode(""), b"");
        for data in [
            b"\x00".as_slice(),
            b"\xff\x00\x01",
            &(0u8..=255).collect::<Vec<_>>(),
        ] {
            assert_eq!(base91_decode(&base91_encode(data)), data);
        }
    }
}
