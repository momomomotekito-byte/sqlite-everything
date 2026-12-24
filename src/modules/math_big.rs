//! Arbitrary-precision integer arithmetic over signed decimal strings.
//!
//! Every function accepts and returns plain base-10 text with an optional
//! leading sign, so arbitrarily large integers survive a round trip through
//! SQLite without ever touching floating point. Magnitudes are stored
//! little-endian as `u32` limbs in base 10^9: decimal conversion stays cheap
//! and every intermediate product fits in `u64`.
//!
//! Inputs and results are capped at 10,000 decimal digits; longer values
//! return SQL NULL, as does malformed input (empty text, a bare sign, or
//! non-digit characters). Division and modulo truncate toward zero and the
//! remainder keeps the dividend's sign, matching Rust and C.
//!
//! `big_is_prime` is probabilistic: after trial division it runs 20 rounds
//! of Miller-Rabin with the first 20 prime bases, so in principle a composite
//! could pass (none is known to at practical sizes). Numbers above 1,000
//! digits return NULL there because modular exponentiation on them would be
//! far too slow.

use crate::util::{flags, int, s};
use rusqlite::{functions::Context, types::ValueRef, Connection, Result};
use std::cmp::Ordering;

/// Base of the internal limb representation.
const BASE: u64 = 1_000_000_000;

/// Decimal digits per limb.
const LIMB_DIGITS: usize = 9;

/// Maximum decimal digits accepted on input or produced on output.
const MAX_DIGITS: usize = 10_000;

/// Largest exponent accepted by `big_pow`.
const MAX_POW_EXP: i64 = 10_000;

/// Largest argument accepted by `big_factorial`.
const MAX_FACTORIAL: i64 = 1_000;

/// Largest input `big_is_prime` runs Miller-Rabin on.
const MAX_PRIME_DIGITS: usize = 1_000;

/// Prime bases for the Miller-Rabin rounds.
const MR_BASES: [u32; 20] = [
    2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71,
];

/// Registers every `big_` scalar function on `db`.
pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("big_add", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?.and_then(|(a, b)| a.add(&b).into_string()))
    })?;
    db.create_scalar_function("big_sub", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?.and_then(|(a, b)| a.sub(&b).into_string()))
    })?;
    db.create_scalar_function("big_mul", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?.and_then(|(a, b)| a.mul(&b).into_string()))
    })?;
    db.create_scalar_function("big_div", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?
            .and_then(|(a, b)| a.div(&b))
            .and_then(Big::into_string))
    })?;
    db.create_scalar_function("big_mod", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?
            .and_then(|(a, b)| a.rem(&b))
            .and_then(Big::into_string))
    })?;
    db.create_scalar_function("big_cmp", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?.map(|(a, b)| a.cmp(&b)))
    })?;
    db.create_scalar_function("big_pow", 2, flags(), |ctx| {
        let base = arg_big(ctx, 0)?;
        let exp = int_arg(ctx, 1)?;
        Ok(match (base, exp) {
            (Some(base), Some(exp)) if (0..=MAX_POW_EXP).contains(&exp) => {
                base.pow(exp as u32).into_string()
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("big_gcd", 2, flags(), |ctx| {
        Ok(bin_args(ctx, 0, 1)?
            .map(|(a, b)| a.gcd(&b))
            .and_then(Big::into_string))
    })?;
    db.create_scalar_function("big_factorial", 1, flags(), |ctx| {
        Ok(match int_arg(ctx, 0)? {
            Some(n) if (0..=MAX_FACTORIAL).contains(&n) => Big::factorial(n as u32).into_string(),
            _ => None,
        })
    })?;
    db.create_scalar_function("big_is_prime", 1, flags(), |ctx| {
        Ok(arg_big(ctx, 0)?.and_then(|n| n.is_prime()))
    })?;
    Ok(())
}

/// Parse the TEXT argument at `i` as a signed decimal integer.
///
/// NULL propagates as `None`, malformed text yields `None` too, and other
/// storage classes are a type error (as with [`s`]).
fn arg_big(ctx: &Context<'_>, i: usize) -> Result<Option<Big>> {
    if matches!(ctx.get_raw(i), ValueRef::Null) {
        return Ok(None);
    }
    Ok(Big::parse(&s(ctx, i)?))
}

/// Parse the two TEXT arguments at `i` and `j`.
fn bin_args(ctx: &Context<'_>, i: usize, j: usize) -> Result<Option<(Big, Big)>> {
    Ok(match (arg_big(ctx, i)?, arg_big(ctx, j)?) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    })
}

/// INTEGER argument that propagates NULL instead of raising.
fn int_arg(ctx: &Context<'_>, i: usize) -> Result<Option<i64>> {
    if matches!(ctx.get_raw(i), ValueRef::Null) {
        return Ok(None);
    }
    int(ctx, i).map(Some)
}

/// Arbitrary-precision signed integer: a sign flag plus a little-endian
/// magnitude in base 10^9. Zero is the empty magnitude with a cleared sign,
/// so every operation relies on one normalized representation.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Big {
    neg: bool,
    mag: Vec<u32>,
}

impl Big {
    fn zero() -> Self {
        Big {
            neg: false,
            mag: Vec::new(),
        }
    }

    fn one() -> Self {
        Big {
            neg: false,
            mag: vec![1],
        }
    }

    fn from_u64(value: u64) -> Self {
        let mut mag = Vec::new();
        let mut v = value;
        while v > 0 {
            mag.push((v % BASE) as u32);
            v /= BASE;
        }
        Big { neg: false, mag }
    }

    /// Parse an optional sign followed by ASCII digits. Leading zeros are
    /// fine; more than [`MAX_DIGITS`] digits or any other character yields
    /// `None`.
    fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        let (neg, digits) = match t.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, t.strip_prefix('+').unwrap_or(t)),
        };
        if digits.is_empty() || digits.len() > MAX_DIGITS {
            return None;
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let bytes = digits.as_bytes();
        let mut mag = Vec::with_capacity(digits.len() / LIMB_DIGITS + 1);
        let mut end = bytes.len();
        while end > 0 {
            let start = end.saturating_sub(LIMB_DIGITS);
            let mut limb = 0u32;
            for &b in &bytes[start..end] {
                limb = limb * 10 + u32::from(b - b'0');
            }
            mag.push(limb);
            end = start;
        }
        let mut n = Big { neg, mag };
        n.normalize();
        Some(n)
    }

    /// Drop high zero limbs and clear the sign of zero.
    fn normalize(&mut self) {
        while self.mag.last() == Some(&0) {
            self.mag.pop();
        }
        if self.mag.is_empty() {
            self.neg = false;
        }
    }

    fn is_zero(&self) -> bool {
        self.mag.is_empty()
    }

    /// Number of decimal digits in the magnitude (at least 1).
    fn digits(&self) -> usize {
        match self.mag.last() {
            Some(top) => (self.mag.len() - 1) * LIMB_DIGITS + top.to_string().len(),
            None => 1,
        }
    }

    /// Decimal rendering, or `None` when the digit cap would be exceeded.
    fn into_string(self) -> Option<String> {
        if self.digits() > MAX_DIGITS {
            None
        } else {
            Some(self.render())
        }
    }

    /// Decimal text with a leading `-` for negative values.
    fn render(&self) -> String {
        let mut out = String::new();
        if self.neg {
            out.push('-');
        }
        match self.mag.split_last() {
            Some((top, rest)) => {
                out.push_str(&top.to_string());
                for limb in rest.iter().rev() {
                    out.push_str(&format!("{:09}", limb));
                }
            }
            None => out.push('0'),
        }
        out
    }

    fn negated(&self) -> Self {
        if self.is_zero() {
            self.clone()
        } else {
            Big {
                neg: !self.neg,
                mag: self.mag.clone(),
            }
        }
    }

    fn add(&self, other: &Big) -> Self {
        if self.neg == other.neg {
            let mut r = Big {
                neg: self.neg,
                mag: add_mag(&self.mag, &other.mag),
            };
            r.normalize();
            r
        } else {
            // Opposite signs: subtract the smaller magnitude from the larger.
            match cmp_mag(&self.mag, &other.mag) {
                Ordering::Equal => Big::zero(),
                Ordering::Greater => {
                    let mut r = Big {
                        neg: self.neg,
                        mag: sub_mag(&self.mag, &other.mag),
                    };
                    r.normalize();
                    r
                }
                Ordering::Less => {
                    let mut r = Big {
                        neg: other.neg,
                        mag: sub_mag(&other.mag, &self.mag),
                    };
                    r.normalize();
                    r
                }
            }
        }
    }

    fn sub(&self, other: &Big) -> Self {
        self.add(&other.negated())
    }

    fn mul(&self, other: &Big) -> Self {
        let mut r = Big {
            neg: self.neg != other.neg,
            mag: mul_mag(&self.mag, &other.mag),
        };
        r.normalize();
        r
    }

    /// Truncating division; `None` when the divisor is zero.
    fn div(&self, other: &Big) -> Option<Self> {
        if other.is_zero() {
            return None;
        }
        let (quotient, _) = div_rem_mag(&self.mag, &other.mag);
        let mut r = Big {
            neg: self.neg != other.neg,
            mag: quotient,
        };
        r.normalize();
        Some(r)
    }

    /// Remainder of truncating division (sign of the dividend); `None` when
    /// the divisor is zero.
    fn rem(&self, other: &Big) -> Option<Self> {
        if other.is_zero() {
            return None;
        }
        let (_, remainder) = div_rem_mag(&self.mag, &other.mag);
        let mut r = Big {
            neg: self.neg,
            mag: remainder,
        };
        r.normalize();
        Some(r)
    }

    /// Non-negative remainder for a positive modulus.
    fn rem_pos(&self, modulus: &Big) -> Self {
        let (_, mut remainder) = div_rem_mag(&self.mag, &modulus.mag);
        if self.neg && !remainder.is_empty() {
            remainder = sub_mag(&modulus.mag, &remainder);
        }
        let mut r = Big {
            neg: false,
            mag: remainder,
        };
        r.normalize();
        r
    }

    /// Three-way comparison: -1, 0 or 1.
    fn cmp(&self, other: &Big) -> i64 {
        let ord = match (self.neg, other.neg) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => cmp_mag(&self.mag, &other.mag),
            (true, true) => cmp_mag(&other.mag, &self.mag),
        };
        match ord {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        }
    }

    fn pow(&self, exp: u32) -> Self {
        let mut result = Big::one();
        let mut base = self.clone();
        let mut e = exp;
        while e > 0 {
            if e & 1 == 1 {
                result = result.mul(&base);
            }
            e >>= 1;
            if e > 0 {
                base = base.mul(&base);
            }
        }
        result
    }

    fn gcd(&self, other: &Big) -> Self {
        let mut a = Big {
            neg: false,
            mag: self.mag.clone(),
        };
        let mut b = Big {
            neg: false,
            mag: other.mag.clone(),
        };
        while !b.is_zero() {
            let r = a.rem_pos(&b);
            a = b;
            b = r;
        }
        a
    }

    fn factorial(n: u32) -> Self {
        let mut acc = Big {
            neg: false,
            mag: vec![1],
        };
        let mut k = 2u32;
        // Pair consecutive factors once the accumulator is large enough that
        // halving limb passes beats the extra u64 division: k*(k+1) <= 1_000_001
        // fits in u64. Small n stays on single-factor passes.
        while k <= n {
            let pair = if acc.mag.len() > 2 && k + 1 <= n {
                let p = u64::from(k) * u64::from(k + 1);
                k += 2;
                p
            } else {
                let p = u64::from(k);
                k += 1;
                p
            };
            mul_small_mag_in_place(&mut acc.mag, pair);
        }
        acc.normalize();
        acc
    }

    /// The value as a `u128`, or `None` when it does not fit.
    fn to_u128(&self) -> Option<u128> {
        let mut v = 0u128;
        for &limb in self.mag.iter().rev() {
            v = v
                .checked_mul(u128::from(BASE))?
                .checked_add(u128::from(limb))?;
        }
        Some(v)
    }

    /// Primality as 0/1, or `None` when the input is too large to test.
    fn is_prime(&self) -> Option<i64> {
        if self.neg {
            return Some(0);
        }
        if self.is_zero() || matches!(self.mag.as_slice(), [1]) {
            return Some(0);
        }
        // Only 2 is an even prime.
        if self.mag.first().is_some_and(|low| low % 2 == 0) {
            return Some(i64::from(matches!(self.mag.as_slice(), [2])));
        }
        // Trial division by the primes below 1000; this also filters most
        // inputs before the expensive test.
        for p in small_primes() {
            let (_, r) = div_rem_small(&self.mag, u64::from(p));
            if r == 0 {
                return Some(i64::from(matches!(self.mag.as_slice(), [q] if *q == p)));
            }
        }
        if self.digits() > MAX_PRIME_DIGITS {
            return None;
        }
        let prime = match self.to_u128() {
            Some(n) => is_prime_u128(n),
            None => self.is_prime_mr(),
        };
        Some(i64::from(prime))
    }

    /// Miller-Rabin with the module's prime bases. Probabilistic: a
    /// composite can pass every round, though none is known to pass this
    /// base set at practical sizes.
    fn is_prime_mr(&self) -> bool {
        let one = Big::one();
        let n_minus_1 = self.sub(&one);
        let bits = to_bits(&n_minus_1.mag);
        let s = bits.iter().take_while(|&&bit| !bit).count();
        let d_bits = &bits[s..];
        'witness: for &a in &MR_BASES {
            let mut x = pow_mod_big(&Big::from_u64(u64::from(a)), d_bits, self);
            if x == one || x == n_minus_1 {
                continue;
            }
            for _ in 1..s {
                x = x.mul(&x).rem_pos(self);
                if x == n_minus_1 {
                    continue 'witness;
                }
            }
            return false;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Magnitude helpers (base 10^9, little-endian, normalized)
// ---------------------------------------------------------------------------

fn cmp_mag(a: &[u32], b: &[u32]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    Ordering::Equal
}

fn add_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut out = Vec::with_capacity(long.len() + 1);
    let mut carry = 0u64;
    for (i, &limb) in long.iter().enumerate() {
        let mut cur = u64::from(limb) + carry;
        if let Some(&x) = short.get(i) {
            cur += u64::from(x);
        }
        out.push((cur % BASE) as u32);
        carry = cur / BASE;
    }
    if carry > 0 {
        out.push(carry as u32);
    }
    out
}

/// Requires `a >= b`.
fn sub_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(a.len());
    let mut borrow = 0i64;
    for (i, &limb) in a.iter().enumerate() {
        let mut cur = i64::from(limb) - borrow;
        if let Some(&x) = b.get(i) {
            cur -= i64::from(x);
        }
        if cur < 0 {
            cur += BASE as i64;
            borrow = 1;
        } else {
            borrow = 0;
        }
        out.push(cur as u32);
    }
    trim_u32(&mut out);
    out
}

fn mul_mag(a: &[u32], b: &[u32]) -> Vec<u32> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut acc = vec![0u32; a.len() + b.len()];
    for (i, &x) in a.iter().enumerate() {
        let mut carry = 0u64;
        for (j, &y) in b.iter().enumerate() {
            let cur = u64::from(acc[i + j]) + u64::from(x) * u64::from(y) + carry;
            acc[i + j] = (cur % BASE) as u32;
            carry = cur / BASE;
        }
        let mut k = i + b.len();
        while carry > 0 {
            if let Some(slot) = acc.get_mut(k) {
                let cur = u64::from(*slot) + carry;
                *slot = (cur % BASE) as u32;
                carry = cur / BASE;
                k += 1;
            } else {
                break;
            }
        }
    }
    let mut out = acc;
    trim_u32(&mut out);
    out
}

/// Multiply a little-endian base-`BASE` magnitude by `factor` in place,
/// preserving any spare capacity (used by `Big::factorial`).
fn mul_small_mag_in_place(a: &mut Vec<u32>, factor: u64) {
    if a.is_empty() || factor == 0 {
        a.clear();
        return;
    }
    let mut carry = 0u64;
    for limb in a.iter_mut() {
        let cur = u64::from(*limb) * factor + carry;
        *limb = (cur % BASE) as u32;
        carry = cur / BASE;
    }
    while carry > 0 {
        a.push((carry % BASE) as u32);
        carry /= BASE;
    }
}

/// Divide by a small non-zero value; returns the normalized quotient and the
/// remainder.
fn div_rem_small(a: &[u32], divisor: u64) -> (Vec<u32>, u64) {
    let mut out = vec![0u32; a.len()];
    let mut rem = 0u64;
    for i in (0..a.len()).rev() {
        let cur = rem * BASE + u64::from(a[i]);
        out[i] = (cur / divisor) as u32;
        rem = cur % divisor;
    }
    trim_u32(&mut out);
    (out, rem)
}

/// Long division of magnitudes (Knuth's algorithm D in base 10^9). Returns
/// `(quotient, remainder)`, both normalized. A zero divisor yields empty
/// magnitudes; callers check for zero before calling.
fn div_rem_mag(u: &[u32], v: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let mut v: Vec<u64> = v.iter().map(|&x| u64::from(x)).collect();
    trim_u64(&mut v);
    if v.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut u: Vec<u64> = u.iter().map(|&x| u64::from(x)).collect();
    trim_u64(&mut u);
    if cmp_mag_u64(&u, &v) == Ordering::Less {
        return (Vec::new(), u.iter().map(|&x| x as u32).collect());
    }
    let n = v.len();
    if n == 1 {
        let d = v[0];
        let mut rem = 0u64;
        let mut q = vec![0u32; u.len()];
        for i in (0..u.len()).rev() {
            let cur = rem * BASE + u[i];
            q[i] = (cur / d) as u32;
            rem = cur % d;
        }
        trim_u32(&mut q);
        let mut rem_v = Vec::new();
        if rem != 0 {
            rem_v.push(rem as u32);
        }
        return (q, rem_v);
    }

    let m = u.len() - n;
    // Normalize so the top limb of the divisor is at least BASE / 2.
    let d = BASE / (v[n - 1] + 1);
    let mut vn = vec![0u64; n];
    let mut carry = 0u64;
    for i in 0..n {
        let cur = v[i] * d + carry;
        vn[i] = cur % BASE;
        carry = cur / BASE;
    }
    let mut un = vec![0u64; u.len() + 1];
    carry = 0;
    for i in 0..u.len() {
        let cur = u[i] * d + carry;
        un[i] = cur % BASE;
        carry = cur / BASE;
    }
    un[u.len()] = carry;

    let mut q = vec![0u32; m + 1];
    for j in (0..=m).rev() {
        // Estimate the next quotient digit.
        let num = un[j + n] * BASE + un[j + n - 1];
        let mut qhat = num / vn[n - 1];
        let mut rhat = num % vn[n - 1];
        while qhat >= BASE || qhat * vn[n - 2] > rhat * BASE + un[j + n - 2] {
            qhat -= 1;
            rhat += vn[n - 1];
            if rhat >= BASE {
                break;
            }
        }
        // Multiply the divisor by qhat and subtract from the window.
        let mut borrow = 0i64;
        let mut carry = 0u64;
        for i in 0..n {
            let p = qhat * vn[i] + carry;
            carry = p / BASE;
            let t = un[i + j] as i64 - borrow - (p % BASE) as i64;
            if t < 0 {
                un[i + j] = (t + BASE as i64) as u64;
                borrow = 1;
            } else {
                un[i + j] = t as u64;
                borrow = 0;
            }
        }
        let t = un[j + n] as i64 - borrow - carry as i64;
        if t < 0 {
            // qhat was one too large: add the divisor back.
            un[j + n] = (t + BASE as i64) as u64;
            qhat -= 1;
            let mut c = 0u64;
            for i in 0..n {
                let sum = un[i + j] + vn[i] + c;
                un[i + j] = sum % BASE;
                c = sum / BASE;
            }
            un[j + n] = (un[j + n] + c) % BASE;
        } else {
            un[j + n] = t as u64;
        }
        q[j] = qhat as u32;
    }
    trim_u32(&mut q);
    // Denormalize the remainder.
    let mut rem = vec![0u32; n];
    let mut carry = 0u64;
    for i in (0..n).rev() {
        let cur = un[i] + carry * BASE;
        rem[i] = (cur / d) as u32;
        carry = cur % d;
    }
    trim_u32(&mut rem);
    (q, rem)
}

fn trim_u32(v: &mut Vec<u32>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn trim_u64(v: &mut Vec<u64>) {
    while v.last() == Some(&0) {
        v.pop();
    }
}

fn cmp_mag_u64(a: &[u64], b: &[u64]) -> Ordering {
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i].cmp(&b[i]);
        }
    }
    Ordering::Equal
}

// ---------------------------------------------------------------------------
// Primality helpers
// ---------------------------------------------------------------------------

/// Primes below 1000, used for trial division.
fn small_primes() -> Vec<u32> {
    const LIMIT: usize = 1000;
    let mut sieve = vec![true; LIMIT];
    let mut primes = Vec::new();
    let mut i = 2usize;
    while i < LIMIT {
        if sieve[i] {
            primes.push(i as u32);
            let mut j = i * i;
            while j < LIMIT {
                sieve[j] = false;
                j += i;
            }
        }
        i += 1;
    }
    primes
}

/// Binary digits of a magnitude, least significant first.
fn to_bits(mag: &[u32]) -> Vec<bool> {
    let mut cur = mag.to_vec();
    trim_u32(&mut cur);
    let mut bits = Vec::new();
    while !cur.is_empty() {
        let (q, r) = div_rem_small(&cur, 2);
        bits.push(r == 1);
        cur = q;
    }
    bits
}

/// `base^exp mod modulus` with `exp` given as bits (least significant first)
/// and a positive `modulus`.
fn pow_mod_big(base: &Big, exp_bits: &[bool], modulus: &Big) -> Big {
    let mut result = Big::one();
    let mut b = base.rem_pos(modulus);
    for &bit in exp_bits {
        if bit {
            result = result.mul(&b).rem_pos(modulus);
        }
        b = b.mul(&b).rem_pos(modulus);
    }
    result
}

fn add_mod_u128(a: u128, b: u128, m: u128) -> u128 {
    let (sum, overflow) = a.overflowing_add(b);
    if overflow || sum >= m {
        sum.wrapping_sub(m)
    } else {
        sum
    }
}

fn mul_mod_u128(a: u128, b: u128, m: u128) -> u128 {
    if m <= u128::from(u64::MAX) {
        return (a * b) % m;
    }
    // Double-and-add keeps every intermediate below the modulus.
    let mut result = 0u128;
    let mut a = a % m;
    let mut b = b;
    while b > 0 {
        if b & 1 == 1 {
            result = add_mod_u128(result, a, m);
        }
        b >>= 1;
        if b > 0 {
            a = add_mod_u128(a, a, m);
        }
    }
    result
}

fn pow_mod_u128(mut base: u128, mut exp: u128, modulus: u128) -> u128 {
    let mut acc = 1u128 % modulus;
    base %= modulus;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mul_mod_u128(acc, base, modulus);
        }
        exp >>= 1;
        if exp > 0 {
            base = mul_mod_u128(base, base, modulus);
        }
    }
    acc
}

/// Miller-Rabin for odd `n > 1000` that fits in a `u128`.
fn is_prime_u128(n: u128) -> bool {
    let mut d = n - 1;
    let mut r = 0u32;
    while d & 1 == 0 {
        d >>= 1;
        r += 1;
    }
    'witness: for &a in &MR_BASES {
        let a = u128::from(a);
        if a % n == 0 {
            continue;
        }
        let mut x = pow_mod_u128(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..r {
            x = mul_mod_u128(x, x, n);
            if x == n - 1 {
                continue 'witness;
            }
        }
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn add_and_sub_handle_signs_and_carries() -> rusqlite::Result<()> {
        let db = setup()?;
        // 21 nines + 1 crosses every limb of the magnitude.
        assert_eq!(
            text(&db, "SELECT big_add('999999999999999999999', '1')")?,
            Some("1000000000000000000000".into())
        );
        assert_eq!(text(&db, "SELECT big_add('-5', '3')")?, Some("-2".into()));
        assert_eq!(text(&db, "SELECT big_add('5', '-3')")?, Some("2".into()));
        assert_eq!(
            text(&db, "SELECT big_sub('1', '999999999')")?,
            Some("-999999998".into())
        );
        assert_eq!(text(&db, "SELECT big_sub('-1', '-1')")?, Some("0".into()));
        Ok(())
    }

    #[test]
    fn mul_div_and_mod_are_consistent() -> rusqlite::Result<()> {
        let db = setup()?;
        let product = "121932631124828532111263526900";
        assert_eq!(
            text(&db, "SELECT big_mul('12345678901234567890', '9876543210')")?,
            Some(product.into())
        );
        assert_eq!(
            text(
                &db,
                "SELECT big_div('121932631124828532111263526900', '12345678901234567890')"
            )?,
            Some("9876543210".into())
        );
        assert_eq!(
            text(
                &db,
                "SELECT big_mod('121932631124828532111263526900', '12345678901234567890')"
            )?,
            Some("0".into())
        );
        // 10^30 = 7 * q + 1, exercising a multi-limb divisor.
        assert_eq!(
            text(
                &db,
                "SELECT big_div('1000000000000000000000000000000', '7')"
            )?,
            Some("142857142857142857142857142857".into())
        );
        assert_eq!(
            text(
                &db,
                "SELECT big_mod('1000000000000000000000000000000', '7')"
            )?,
            Some("1".into())
        );
        // Truncating division keeps the C/Rust sign rules.
        assert_eq!(text(&db, "SELECT big_div('-7', '2')")?, Some("-3".into()));
        assert_eq!(text(&db, "SELECT big_mod('-7', '2')")?, Some("-1".into()));
        assert_eq!(text(&db, "SELECT big_div('7', '-2')")?, Some("-3".into()));
        assert_eq!(text(&db, "SELECT big_mod('7', '-2')")?, Some("1".into()));
        assert_eq!(text(&db, "SELECT big_div('1', '0')")?, None);
        assert_eq!(text(&db, "SELECT big_mod('1', '0')")?, None);
        Ok(())
    }

    #[test]
    fn comparison_pow_factorial_and_gcd() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT big_cmp('10', '9')")?, Some(1));
        assert_eq!(int(&db, "SELECT big_cmp('-10', '9')")?, Some(-1));
        assert_eq!(int(&db, "SELECT big_cmp('007', '7')")?, Some(0));
        assert_eq!(int(&db, "SELECT big_cmp('1', '2')")?, Some(-1));

        assert_eq!(text(&db, "SELECT big_pow('2', '10')")?, Some("1024".into()));
        assert_eq!(text(&db, "SELECT big_pow('-3', '3')")?, Some("-27".into()));
        assert_eq!(text(&db, "SELECT big_pow('0', '0')")?, Some("1".into()));
        assert_eq!(text(&db, "SELECT big_pow('2', '0')")?, Some("1".into()));
        assert_eq!(text(&db, "SELECT big_pow('2', '-1')")?, None);
        assert_eq!(text(&db, "SELECT big_pow('2', '10001')")?, None);

        assert_eq!(text(&db, "SELECT big_factorial(0)")?, Some("1".into()));
        assert_eq!(
            text(&db, "SELECT big_factorial(20)")?,
            Some("2432902008176640000".into())
        );
        assert_eq!(
            text(&db, "SELECT big_factorial(100)")?,
            Some(
                concat!(
                    "9332621544394415268169923885626670049071596826438162146859296389521759999322",
                    "9915608941463976156518286253697920827223758251185210916864000000000000000000",
                    "000000"
                )
                .into()
            )
        );
        assert_eq!(text(&db, "SELECT big_factorial(-1)")?, None);
        assert_eq!(text(&db, "SELECT big_factorial(1001)")?, None);

        assert_eq!(
            text(&db, "SELECT big_gcd('12345678901234567890', '9876543210')")?,
            Some("90".into())
        );
        assert_eq!(text(&db, "SELECT big_gcd('0', '0')")?, Some("0".into()));
        assert_eq!(text(&db, "SELECT big_gcd('-12', '18')")?, Some("6".into()));
        Ok(())
    }

    #[test]
    fn primality_covers_small_and_multi_limb_inputs() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(int(&db, "SELECT big_is_prime('2')")?, Some(1));
        assert_eq!(int(&db, "SELECT big_is_prime('4')")?, Some(0));
        assert_eq!(int(&db, "SELECT big_is_prime('1')")?, Some(0));
        assert_eq!(int(&db, "SELECT big_is_prime('-7')")?, Some(0));
        assert_eq!(int(&db, "SELECT big_is_prime('1000000007')")?, Some(1));
        // 2^61 - 1, the largest Mersenne prime that fits in i64.
        assert_eq!(
            int(&db, "SELECT big_is_prime('2305843009213693951')")?,
            Some(1)
        );
        // 2^127 - 1 is prime; it exercises the u128 path.
        assert_eq!(
            int(
                &db,
                "SELECT big_is_prime('170141183460469231731687303715884105727')"
            )?,
            Some(1)
        );
        // (2^127 - 1)^2 is composite.
        assert_eq!(
            int(
                &db,
                "SELECT big_is_prime('28948022309329048855892746252171976962977213799489202546401021394546514198529')"
            )?,
            Some(0)
        );
        // 2^521 - 1 is prime and does not fit in u128: the big path.
        assert_eq!(
            int(
                &db,
                "SELECT big_is_prime('6864797660130609714981900799081393217269435300143305409394463459185543183397656052122559640661454554977296311391480858037121987999716643812574028291115057151')"
            )?,
            Some(1)
        );
        // 2^521 + 1 is divisible by 3.
        assert_eq!(
            int(
                &db,
                "SELECT big_is_prime('6864797660130609714981900799081393217269435300143305409394463459185543183397656052122559640661454554977296311391480858037121987999716643812574028291115057153')"
            )?,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn invalid_input_and_limits_return_null() -> rusqlite::Result<()> {
        let db = setup()?;
        for bad in ["''", "'abc'", "'1.5'", "'-'", "'+ '", "'1e3'", "'--1'"] {
            let sql = format!("SELECT big_add({bad}, '1')");
            assert_eq!(text(&db, &sql)?, None, "input {bad} should yield NULL");
        }
        assert_eq!(text(&db, "SELECT big_add(NULL, '1')")?, None);
        // 10,001 digits is one past the cap.
        let long = "9".repeat(10_001);
        let sql = format!("SELECT big_add('{long}', '1')");
        assert_eq!(text(&db, &sql)?, None);
        // The result cap applies too: 10^10000 has 10,001 digits ...
        assert_eq!(text(&db, "SELECT big_pow('10', 10000)")?, None);
        // ... while 10^9999 sits exactly on it.
        assert_eq!(
            int(&db, "SELECT length(big_pow('10', 9999))")?,
            Some(10_000)
        );
        Ok(())
    }
}
