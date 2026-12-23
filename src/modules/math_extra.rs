//! Extra number-theory and positional-notation helpers: modular
//! exponentiation and inverse, binomial coefficients, permutations, base
//! conversion, decimal digit sums, digital roots, integer square roots, a
//! numeric sign function, and factorization-based helpers (divisor counts
//! and sums, prime factors, Euler's totient) plus Collatz step counting.
//!
//! Modular helpers return NULL for invalid domains (negative exponent,
//! non-positive modulus, or a non-coprime inverse). Combinatorial counts
//! saturate at i64::MAX instead of overflowing. to_base emits lowercase
//! letters for digits above 9; from_base accepts either case and returns
//! NULL for malformed or out-of-range input. Factor-based helpers work on
//! |n| and return 0 / an empty string for 0.

use std::fmt::Write as _;

use crate::util::{flags, int, num, s};

/// Registers every math_extra scalar function on `db`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("modpow", 3, flags(), |ctx| {
        Ok(modpow(int(ctx, 0)?, int(ctx, 1)?, int(ctx, 2)?))
    })?;
    db.create_scalar_function("modinv", 2, flags(), |ctx| {
        Ok(modinv(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("binomial", 2, flags(), |ctx| {
        Ok(binomial(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("permutations", 2, flags(), |ctx| {
        Ok(permutations(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("to_base", 2, flags(), |ctx| {
        Ok(to_base(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("from_base", 2, flags(), |ctx| {
        Ok(from_base(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("digit_sum", 1, flags(), |ctx| Ok(digit_sum(int(ctx, 0)?)))?;
    db.create_scalar_function("digital_root", 1, flags(), |ctx| {
        Ok(digital_root(int(ctx, 0)?))
    })?;
    // Never shadow SQLite's built-in sign(): re-registering a built-in while a
    // statement is active makes load_extension() fail with
    // "unable to delete/modify user-function due to active statements".
    // The function is exposed as `signum` only; hosts that lack `sign` can use it.
    db.create_scalar_function("signum", 1, flags(), |ctx| Ok(sign(num(ctx, 0)?)))?;
    db.create_scalar_function("isqrt", 1, flags(), |ctx| Ok(isqrt(int(ctx, 0)?)))?;
    db.create_scalar_function("divisor_count", 1, flags(), |ctx| {
        Ok(divisor_count(int(ctx, 0)?))
    })?;
    db.create_scalar_function("divisor_sum", 1, flags(), |ctx| {
        Ok(divisor_sum(int(ctx, 0)?))
    })?;
    db.create_scalar_function("prime_factors", 1, flags(), |ctx| {
        Ok(prime_factors(int(ctx, 0)?))
    })?;
    db.create_scalar_function("euler_totient", 1, flags(), |ctx| {
        Ok(euler_totient(int(ctx, 0)?))
    })?;
    db.create_scalar_function("collatz_steps", 1, flags(), |ctx| {
        Ok(collatz_steps(int(ctx, 0)?))
    })?;
    Ok(())
}

/// Square-and-multiply modular exponentiation on unsigned values.
/// Requires `m > 0`. For `m <= u32::MAX` every product of two residues
/// stays below 2^64, so the whole computation runs in native u64
/// arithmetic. Larger odd moduli use Montgomery multiplication (no
/// division in the loop); everything else falls back to u128, which cannot
/// overflow because `m <= u64::MAX` keeps every product below 2^128.
fn pow_mod(base: u128, exp: u64, m: u128) -> u128 {
    debug_assert!(m > 0);
    let mut base = base % m;
    let mut exp = exp;
    let mut acc: u128 = 1 % m;
    if m <= u32::MAX as u128 {
        let m = m as u64;
        let mut b = base as u64;
        let mut a = acc as u64;
        while exp > 0 {
            if exp & 1 == 1 {
                a = a * b % m;
            }
            exp >>= 1;
            if exp > 0 {
                b = b * b % m;
            }
        }
        return a as u128;
    }
    if m & 1 == 1 && m < (1u128 << 63) {
        return pow_mod_mont(base as u64, exp, m as u64) as u128;
    }
    while exp > 0 {
        if exp & 1 == 1 {
            acc = acc * base % m;
        }
        exp >>= 1;
        if exp > 0 {
            base = base * base % m;
        }
    }
    acc
}

/// `-n^{-1} mod 2^64` for odd `n`; Newton iteration doubles the number of
/// correct bits each step (`n` itself is correct modulo 2^3).
fn mont_inv(n: u64) -> u64 {
    let mut inv = n;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(n.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// Montgomery product `a * b * 2^-64 mod n` for odd `n < 2^63`.
#[inline]
fn mont_mul(a: u64, b: u64, n: u64, n_inv: u64) -> u64 {
    let t = a as u128 * b as u128;
    let m = (t as u64).wrapping_mul(n_inv);
    // The low 64 bits cancel by construction, so the sum fits u128 for
    // n < 2^63 and the upper half is the result (mod n).
    let u = ((t + (m as u128) * (n as u128)) >> 64) as u64;
    if u >= n {
        u - n
    } else {
        u
    }
}

/// Modular exponentiation with Montgomery multiplication; `m` is odd and
/// below 2^63, so `mont_mul` cannot overflow.
fn pow_mod_mont(base: u64, exp: u64, m: u64) -> u64 {
    let n_inv = mont_inv(m);
    let r = ((1u128 << 64) % m as u128) as u64;
    let mut base = ((base as u128 * r as u128) % m as u128) as u64;
    let mut acc = r % m;
    let mut exp = exp;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mont_mul(acc, base, m, n_inv);
        }
        exp >>= 1;
        if exp > 0 {
            base = mont_mul(base, base, m, n_inv);
        }
    }
    mont_mul(acc, 1, m, n_inv)
}

/// `(base ^ exp) mod m`. Returns None when `exp` is negative or `m` is not
/// positive.
fn modpow(base: i64, exp: i64, m: i64) -> Option<i64> {
    if exp < 0 || m <= 0 {
        return None;
    }
    let m = m as u128;
    // Normalize into [0, m) so negative bases behave like their residue.
    let b = if base >= 0 {
        base as u128 % m
    } else {
        (base as i128).rem_euclid(m as i128) as u128
    };
    Some(pow_mod(b, exp as u64, m) as i64)
}

/// Modular inverse of `a` modulo `m` via the extended Euclidean algorithm.
/// Returns None when `m` is not positive or `a` and `m` are not coprime.
fn modinv(a: i64, m: i64) -> Option<i64> {
    if m <= 0 {
        return None;
    }
    let m128 = m as i128;
    let mut t: i128 = 0;
    let mut new_t: i128 = 1;
    let mut r: i128 = m128;
    let mut new_r: i128 = (a as i128).rem_euclid(m128);
    while new_r != 0 {
        let q = r / new_r;
        let next_t = t - q * new_t;
        t = new_t;
        new_t = next_t;
        let next_r = r - q * new_r;
        r = new_r;
        new_r = next_r;
    }
    if r != 1 {
        return None;
    }
    // The Bezout coefficient lies in (-m, m); normalize it into [0, m).
    Some(t.rem_euclid(m128) as i64)
}

/// Binomial coefficient `C(n, k)`, saturating at i64::MAX. Returns 0 for
/// negative arguments or `k > n`.
fn binomial(n: i64, k: i64) -> i64 {
    if n < 0 || k < 0 || k > n {
        return 0;
    }
    let k = k.min(n - k) as u64;
    let n = n as u128;
    let mut acc: i128 = 1;
    for i in 0..k {
        let num = (n - i as u128) as i128;
        let den = (i + 1) as i128;
        match acc.checked_mul(num) {
            Some(v) => acc = v / den,
            None => return i64::MAX,
        }
        // C(n, i) is non-decreasing for i <= k <= n/2, so once the running
        // value passes i64::MAX the result can only saturate.
        if acc > i64::MAX as i128 {
            return i64::MAX;
        }
    }
    acc as i64
}

/// Number of k-permutations of n, saturating at i64::MAX. Returns 0 for
/// negative arguments or `k > n`.
fn permutations(n: i64, k: i64) -> i64 {
    if n < 0 || k < 0 || k > n {
        return 0;
    }
    let mut acc: i128 = 1;
    for i in 0..k {
        let factor = (n - i) as i128;
        match acc.checked_mul(factor) {
            Some(v) if v <= i64::MAX as i128 => acc = v,
            _ => return i64::MAX,
        }
    }
    acc as i64
}

/// Renders `n` in `base` (2..=36) with a leading `-` for negative values.
/// Returns None for an unsupported base.
fn to_base(n: i64, base: i64) -> Option<String> {
    if !(2..=36).contains(&base) {
        return None;
    }
    // std's decimal formatter is the fastest possible path for base 10.
    if base == 10 {
        return Some(n.to_string());
    }
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let base = base as u64;
    let neg = n < 0;
    let mut v = n.unsigned_abs();
    // 64 binary digits cover any i64 in any base >= 2, plus the sign.
    let mut buf = [0u8; 65];
    let mut i = buf.len();
    if base.is_power_of_two() {
        let shift = base.trailing_zeros();
        let mask = base - 1;
        loop {
            i -= 1;
            buf[i] = DIGITS[(v & mask) as usize];
            v >>= shift;
            if v == 0 {
                break;
            }
        }
    } else {
        loop {
            let q = v / base;
            i -= 1;
            buf[i] = DIGITS[(v - q * base) as usize];
            v = q;
            if v == 0 {
                break;
            }
        }
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    // Only ASCII digits and '-' are ever written, so this cannot fail.
    let digits = std::str::from_utf8(&buf[i..]).ok()?;
    let mut out = String::with_capacity(digits.len());
    out.push_str(digits);
    Some(out)
}

/// Parses `s` as a signed integer in `base` (2..=36), tolerating surrounding
/// whitespace. Returns None for an unsupported base, empty input, invalid
/// digits, or values outside the i64 range.
fn from_base(s: &str, base: i64) -> Option<i64> {
    if !(2..=36).contains(&base) {
        return None;
    }
    let t = s.trim();
    // std's decimal parser is hand-tuned; for base 10 it accepts exactly the
    // same inputs this function does (optional sign, digits, i64 range).
    if base == 10 {
        return t.parse().ok();
    }
    let bytes = t.as_bytes();
    let (neg, digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        Some(b'+') => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let base = base as u128;
    // A negative result may reach i64::MIN, one further than i64::MAX.
    let limit: u128 = if neg {
        i64::MAX as u128 + 1
    } else {
        i64::MAX as u128
    };
    let mut acc: u128 = 0;
    for &c in digits {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u128,
            b'a'..=b'z' => (c - b'a' + 10) as u128,
            b'A'..=b'Z' => (c - b'A' + 10) as u128,
            _ => return None,
        };
        if d >= base {
            return None;
        }
        // acc <= limit <= 2^63 here, so the product fits u128.
        acc = acc * base + d;
        if acc > limit {
            return None;
        }
    }
    let mag = acc as u64;
    Some(if neg {
        (mag as i64).wrapping_neg()
    } else {
        mag as i64
    })
}

/// Deterministic Miller-Rabin primality test for u64. The twelve witness
/// bases are exact below 3.3e24, well beyond u64::MAX, so no composite
/// value can slip through.
fn is_prime_u64(n: u64) -> bool {
    const WITNESSES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];
    if n < 2 {
        return false;
    }
    for &p in &WITNESSES {
        if n.is_multiple_of(p) {
            return n == p;
        }
    }
    let mut d = n - 1;
    let s = d.trailing_zeros();
    d >>= s;
    'witness: for &a in &WITNESSES {
        let mut x = pow_mod(a as u128, d, n as u128);
        if x == 1 || x == n as u128 - 1 {
            continue;
        }
        for _ in 1..s {
            x = x * x % n as u128;
            if x == n as u128 - 1 {
                continue 'witness;
            }
        }
        return false;
    }
    true
}

/// Deterministic 64-bit mixer, used as the pseudo-random source for
/// Pollard's rho so factorization stays reproducible.
fn splitmix64(z: u64) -> u64 {
    let z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn mul_mod_u64(a: u64, b: u64, m: u64) -> u64 {
    ((a as u128 * b as u128) % m as u128) as u64
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// One step of `x -> x^2 + c (mod n)`, computed in u128 so the addition
/// cannot wrap.
fn rho_step(x: u64, c: u64, n: u64) -> u64 {
    ((x as u128 * x as u128 + c as u128) % n as u128) as u64
}

/// Brent's variant of Pollard's rho: returns a non-trivial divisor of the
/// composite `n`, or `n` itself when every attempt failed (the caller then
/// falls back to trial division).
fn pollard_rho(n: u64) -> u64 {
    if n.is_multiple_of(2) {
        return 2;
    }
    if n.is_multiple_of(3) {
        return 3;
    }
    let mut seed = n;
    for _ in 0..32 {
        seed = splitmix64(seed);
        let c = seed % (n - 1) + 1;
        let mut y = seed % n;
        let mut r = 1u64;
        let mut g = 1u64;
        let mut x = 0u64;
        let mut ys = 0u64;
        let mut q = 1u64;
        while g == 1 && r < (1u64 << 32) {
            x = y;
            for _ in 0..r {
                y = rho_step(y, c, n);
            }
            let mut k = 0u64;
            while k < r && g == 1 {
                ys = y;
                let batch = (r - k).min(64);
                for _ in 0..batch {
                    y = rho_step(y, c, n);
                    q = mul_mod_u64(q, x.abs_diff(y), n);
                }
                g = gcd_u64(q, n);
                k += batch;
            }
            r <<= 1;
        }
        if g == n {
            // The batch overshot: re-walk one step at a time from the last
            // checkpoint to recover the factor.
            let mut guard = 0u64;
            loop {
                ys = rho_step(ys, c, n);
                g = gcd_u64(x.abs_diff(ys), n);
                if g > 1 {
                    break;
                }
                guard += 1;
                if guard > (1u64 << 32) {
                    g = n;
                    break;
                }
            }
        }
        if g != 1 && g != n {
            return g;
        }
    }
    n
}

/// Largest trial divisor before switching to Pollard's rho; small factors
/// are far cheaper to find by division.
const TRIAL_LIMIT: u64 = 4096;

/// Wheel steps between numbers coprime to 30, starting from 7.
const WHEEL: [u64; 8] = [4, 2, 4, 2, 4, 6, 2, 6];

/// Appends `p` while merging with the previous entry when equal, so the
/// common (no-rho) path never needs a later merge pass.
#[inline]
fn push_factor(out: &mut Vec<(u64, u32)>, p: u64) {
    match out.last_mut() {
        Some((q, e)) if *q == p => *e += 1,
        _ => out.push((p, 1)),
    }
}

/// Trial-divides `n` by the wheel candidates up to `limit` (or sqrt(n)),
/// pushing factors into `out`.
fn trial_into(mut n: u64, limit: u64, out: &mut Vec<(u64, u32)>) -> u64 {
    let mut d = 7u64;
    let mut w = 0usize;
    while d <= n / d && d <= limit {
        while n.is_multiple_of(d) {
            push_factor(out, d);
            n /= d;
        }
        d += WHEEL[w];
        w = (w + 1) & 7;
    }
    n
}

/// Pushes the prime factors of `n` with multiplicity (unordered after a rho
/// split) into `out`. Returns true when the order is no longer ascending,
/// i.e. when a caller must sort.
fn factor_into(mut n: u64, out: &mut Vec<(u64, u32)>) -> bool {
    if n < 2 {
        return false;
    }
    for p in [2u64, 3, 5] {
        while n.is_multiple_of(p) {
            push_factor(out, p);
            n /= p;
        }
    }
    n = trial_into(n, TRIAL_LIMIT, out);
    if n == 1 {
        return false;
    }
    // Below TRIAL_LIMIT^2 the trial loop can only have stopped because
    // d > sqrt(n): n is prime and Miller-Rabin would be redundant.
    if n < TRIAL_LIMIT * TRIAL_LIMIT || is_prime_u64(n) {
        out.push((n, 1));
        return false;
    }
    // n is composite with no factor below TRIAL_LIMIT: split it with
    // Pollard's rho, which finds large factors quickly.
    let d = pollard_rho(n);
    if d == n {
        // Rho failed: finish with unbounded trial division (always correct,
        // just slow).
        n = trial_into(n, u64::MAX, out);
        if n > 1 {
            out.push((n, 1));
        }
        return false;
    }
    let _ = factor_into(d, out);
    let _ = factor_into(n / d, out);
    true
}

/// Prime factorization of `n`. Returns ascending `(prime, exponent)` pairs;
/// `n < 2` yields an empty list.
///
/// Small factors come from wheel trial division; large cofactors are split
/// with Pollard's rho, so even a 62-bit semiprime factors in milliseconds
/// instead of the billions of divisions trial division alone would need.
fn factorize(n: u64) -> Vec<(u64, u32)> {
    let mut out: Vec<(u64, u32)> = Vec::new();
    if !factor_into(n, &mut out) {
        return out;
    }
    out.sort_unstable_by_key(|&(p, _)| p);
    // Merge equal primes in place, then drop the tail.
    let mut w = 0usize;
    for r in 1..out.len() {
        if out[w].0 == out[r].0 {
            out[w].1 += out[r].1;
        } else {
            w += 1;
            out[w] = out[r];
        }
    }
    out.truncate(w + 1);
    out
}

/// Number of positive divisors of |n| (0 for n = 0).
fn divisor_count(n: i64) -> i64 {
    if n == 0 {
        return 0;
    }
    let mut count: u128 = 1;
    for (_, e) in factorize(n.unsigned_abs()) {
        count *= e as u128 + 1;
        if count > i64::MAX as u128 {
            return i64::MAX;
        }
    }
    count as i64
}

/// Sum of the positive divisors of |n| (0 for n = 0), saturating at
/// i64::MAX.
fn divisor_sum(n: i64) -> i64 {
    if n == 0 {
        return 0;
    }
    let mut total: u128 = 1;
    for (p, e) in factorize(n.unsigned_abs()) {
        let p = p as u128;
        let term = match p.checked_pow(e + 1) {
            Some(pk) => (pk - 1) / (p - 1),
            None => return i64::MAX,
        };
        total = match total.checked_mul(term) {
            Some(v) => v,
            None => return i64::MAX,
        };
        if total > i64::MAX as u128 {
            return i64::MAX;
        }
    }
    total as i64
}

/// Comma-separated prime factors of |n| with multiplicity, e.g. "2,2,3".
/// Returns an empty string for n in {-1, 0, 1}.
fn prime_factors(n: i64) -> String {
    let mut out = String::new();
    for (p, e) in factorize(n.unsigned_abs()) {
        for _ in 0..e {
            if !out.is_empty() {
                out.push(',');
            }
            // Writing into a String cannot fail.
            let _ = write!(out, "{p}");
        }
    }
    out
}

/// Euler's totient phi(|n|): how many integers in 1..=|n| are coprime to
/// |n|. phi(0) = 0 and phi(1) = 1.
fn euler_totient(n: i64) -> i64 {
    if n == 0 {
        return 0;
    }
    let mut result = n.unsigned_abs() as u128;
    for (p, _) in factorize(n.unsigned_abs()) {
        let p = p as u128;
        // |n| is a multiple of p, so the division is exact.
        result = result / p * (p - 1);
    }
    result as i64
}

/// Number of Collatz steps needed to reach 1 from `n` (n = 1 is zero
/// steps). Returns None for n <= 0, or if the sequence fails to shrink
/// within a generous cap.
fn collatz_steps(n: i64) -> Option<i64> {
    if n <= 0 {
        return None;
    }
    let mut v = n as u128;
    let mut steps: i64 = 0;
    while v != 1 {
        if v & 1 == 0 {
            // Skip a whole run of halvings in one iteration.
            let shift = v.trailing_zeros();
            v >>= shift;
            steps += shift as i64;
        } else {
            v = v.checked_mul(3)?.checked_add(1)?;
            let shift = v.trailing_zeros();
            v >>= shift;
            steps += 1 + shift as i64;
        }
        if steps >= 1_000_000 {
            return None;
        }
    }
    Some(steps)
}

/// Sum of the decimal digits of |n|.
fn digit_sum(n: i64) -> i64 {
    let mut v = n.unsigned_abs();
    let mut sum: i64 = 0;
    while v > 0 {
        let q = v / 10;
        sum += (v - q * 10) as i64;
        v = q;
    }
    sum
}

/// Repeated digit sum until a single decimal digit remains (0 for 0).
fn digital_root(n: i64) -> i64 {
    if n == 0 {
        return 0;
    }
    1 + ((n.unsigned_abs() - 1) % 9) as i64
}

/// Floor integer square root; None for negative input. Guarantees
/// `isqrt(n)^2 <= n < (isqrt(n) + 1)^2`.
fn isqrt(n: i64) -> Option<i64> {
    if n < 0 {
        return None;
    }
    Some((n as u64).isqrt() as i64)
}

/// -1, 0 or 1 depending on the sign of `x`. The argument is read as REAL so
/// fractional values such as -0.5 keep their sign; -0.0 and NaN are zero.
fn sign(x: f64) -> i64 {
    if x < 0.0 {
        -1
    } else if x > 0.0 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::register;

    /// In-memory database with the math_extra functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    /// Evaluates a single integer-valued SELECT statement.
    fn scalar(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Evaluates a single text-valued SELECT statement.
    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn modpow_and_modinv_handle_domains() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT modpow(2, 10, 1000)")?, Some(24));
        assert_eq!(scalar(&db, "SELECT modpow(3, 0, 7)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT modpow(-2, 3, 5)")?, Some(2));
        assert_eq!(scalar(&db, "SELECT modpow(2, -1, 5)")?, None);
        assert_eq!(scalar(&db, "SELECT modpow(2, 3, 0)")?, None);
        assert_eq!(scalar(&db, "SELECT modinv(3, 11)")?, Some(4));
        assert_eq!(scalar(&db, "SELECT modinv(4, 6)")?, None);
        assert_eq!(scalar(&db, "SELECT modinv(1, 1)")?, Some(0));
        Ok(())
    }

    #[test]
    fn combinatorial_counts_match_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT binomial(5, 2)")?, Some(10));
        assert_eq!(scalar(&db, "SELECT binomial(10, 3)")?, Some(120));
        assert_eq!(scalar(&db, "SELECT binomial(0, 0)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT binomial(5, 6)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT permutations(5, 2)")?, Some(20));
        assert_eq!(scalar(&db, "SELECT permutations(10, 3)")?, Some(720));
        assert_eq!(scalar(&db, "SELECT permutations(3, 4)")?, Some(0));
        Ok(())
    }

    #[test]
    fn base_conversion_round_trips() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT to_base(255, 16)")?,
            Some("ff".to_string())
        );
        assert_eq!(
            text(&db, "SELECT to_base(-8, 2)")?,
            Some("-1000".to_string())
        );
        assert_eq!(text(&db, "SELECT to_base(0, 10)")?, Some("0".to_string()));
        assert_eq!(text(&db, "SELECT to_base(5, 1)")?, None);
        assert_eq!(scalar(&db, "SELECT from_base('ff', 16)")?, Some(255));
        assert_eq!(scalar(&db, "SELECT from_base('-1000', 2)")?, Some(-8));
        assert_eq!(scalar(&db, "SELECT from_base('zz', 10)")?, None);
        Ok(())
    }

    #[test]
    fn digit_and_sign_helpers() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT digit_sum(1234)")?, Some(10));
        assert_eq!(scalar(&db, "SELECT digit_sum(-987)")?, Some(24));
        assert_eq!(scalar(&db, "SELECT digital_root(9875)")?, Some(2));
        assert_eq!(scalar(&db, "SELECT digital_root(0)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT sign(-42)")?, Some(-1));
        assert_eq!(scalar(&db, "SELECT sign(0)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT sign(7)")?, Some(1));
        // REAL arguments keep their sign; -0.0 and NaN count as zero.
        assert_eq!(scalar(&db, "SELECT sign(-0.5)")?, Some(-1));
        assert_eq!(scalar(&db, "SELECT sign(2.5)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT sign(-0.0)")?, Some(0));
        Ok(())
    }

    #[test]
    fn edge_cases_stay_in_range() -> rusqlite::Result<()> {
        let db = setup()?;
        // m = 1 collapses every residue (including 0^0) to 0.
        assert_eq!(scalar(&db, "SELECT modpow(123, 45, 1)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT modpow(0, 0, 7)")?, Some(1));
        // i64::MIN survives every |n|-based helper.
        assert_eq!(
            scalar(&db, "SELECT digit_sum(-9223372036854775807 - 1)")?,
            Some(89)
        );
        let min_bin = format!("-1{}", "0".repeat(63));
        assert_eq!(
            text(&db, "SELECT to_base(-9223372036854775807 - 1, 2)")?,
            Some(min_bin)
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT from_base(to_base(-9223372036854775807 - 1, 36), 36)"
            )?,
            Some(i64::MIN)
        );
        assert_eq!(
            scalar(&db, "SELECT from_base('-8000000000000000', 16)")?,
            Some(i64::MIN)
        );
        // One past the positive limit is rejected.
        assert_eq!(
            scalar(&db, "SELECT from_base('8000000000000000', 16)")?,
            None
        );
        assert_eq!(scalar(&db, "SELECT from_base('  +FF  ', 16)")?, Some(255));
        assert_eq!(scalar(&db, "SELECT from_base('', 10)")?, None);
        Ok(())
    }

    #[test]
    fn combinatorial_helpers_saturate() -> rusqlite::Result<()> {
        let db = setup()?;
        // C(67, 33) and P(21, 20) exceed i64::MAX.
        assert_eq!(scalar(&db, "SELECT binomial(67, 33)")?, Some(i64::MAX));
        assert_eq!(scalar(&db, "SELECT permutations(21, 20)")?, Some(i64::MAX));
        assert_eq!(scalar(&db, "SELECT binomial(-1, 2)")?, Some(0));
        Ok(())
    }

    #[test]
    fn factor_helpers_match_reference_values() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT divisor_count(28)")?, Some(6));
        assert_eq!(scalar(&db, "SELECT divisor_sum(28)")?, Some(56));
        assert_eq!(scalar(&db, "SELECT divisor_count(1)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT divisor_count(0)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT divisor_sum(0)")?, Some(0));
        // sigma(2^62) = 2^63 - 1 exactly fills i64.
        assert_eq!(
            scalar(&db, "SELECT divisor_sum(4611686018427387904)")?,
            Some(i64::MAX)
        );
        assert_eq!(
            text(&db, "SELECT prime_factors(12)")?,
            Some("2,2,3".to_string())
        );
        assert_eq!(text(&db, "SELECT prime_factors(1)")?, Some(String::new()));
        assert_eq!(
            text(&db, "SELECT prime_factors(-18)")?,
            Some("2,3,3".to_string())
        );
        assert_eq!(scalar(&db, "SELECT euler_totient(36)")?, Some(12));
        assert_eq!(scalar(&db, "SELECT euler_totient(1)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT euler_totient(0)")?, Some(0));
        // M61 = 2^61 - 1 is prime; the Miller-Rabin shortcut must stop the
        // trial division long before its square root.
        assert_eq!(
            scalar(&db, "SELECT divisor_count(2305843009213693951)")?,
            Some(2)
        );
        assert_eq!(scalar(&db, "SELECT collatz_steps(27)")?, Some(111));
        assert_eq!(scalar(&db, "SELECT collatz_steps(1)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT collatz_steps(0)")?, None);
        Ok(())
    }

    #[test]
    fn modular_helpers_handle_extremes_and_non_coprime() -> rusqlite::Result<()> {
        let db = setup()?;
        // Powers of two against the largest i64 modulus.
        assert_eq!(
            scalar(&db, "SELECT modpow(2, 62, 9223372036854775807)")?,
            Some(1 << 62)
        );
        assert_eq!(
            scalar(&db, "SELECT modpow(2, 63, 9223372036854775807)")?,
            Some(1)
        );
        // m = 1 collapses everything, including 0^0.
        assert_eq!(scalar(&db, "SELECT modpow(5, 0, 1)")?, Some(0));
        // A negative base is normalized into [0, m): (-1)^odd mod 7 = 6.
        assert_eq!(
            scalar(&db, "SELECT modpow(-1, 9223372036854775807, 7)")?,
            Some(6)
        );
        // Non-coprime pairs have no inverse; m = 1 always yields 0.
        assert_eq!(scalar(&db, "SELECT modinv(6, 9)")?, None);
        assert_eq!(scalar(&db, "SELECT modinv(0, 5)")?, None);
        assert_eq!(scalar(&db, "SELECT modinv(0, 1)")?, Some(0));
        // i64::MIN and i64::MAX are coprime, so an inverse must exist.
        assert!(scalar(
            &db,
            "SELECT modinv(-9223372036854775807 - 1, 9223372036854775807)"
        )?
        .is_some());
        Ok(())
    }

    #[test]
    fn base_conversion_handles_both_ends() -> rusqlite::Result<()> {
        let db = setup()?;
        // Round trips at both i64 extremes for the smallest and largest base.
        assert_eq!(
            scalar(
                &db,
                "SELECT from_base(to_base(-9223372036854775807 - 1, 2), 2)"
            )?,
            Some(i64::MIN)
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT from_base(to_base(9223372036854775807, 36), 36)"
            )?,
            Some(i64::MAX)
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT from_base(to_base(-9223372036854775807 - 1, 36), 36)"
            )?,
            Some(i64::MIN)
        );
        // Uppercase digits are accepted and 'z' is the largest base-36 digit.
        assert_eq!(
            scalar(&db, "SELECT from_base('ZZ', 36)")?,
            Some(35 * 36 + 35)
        );
        assert_eq!(scalar(&db, "SELECT from_base('z', 36)")?, Some(35));
        // A digit equal to the base is rejected.
        assert_eq!(scalar(&db, "SELECT from_base('2', 2)")?, None);
        // i64::MIN is in range for a negative parse, one past MAX is not.
        assert_eq!(
            scalar(&db, "SELECT from_base('-9223372036854775808', 10)")?,
            Some(i64::MIN)
        );
        assert_eq!(
            scalar(&db, "SELECT from_base('9223372036854775808', 10)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn factor_helpers_handle_huge_and_extreme_inputs() -> rusqlite::Result<()> {
        let db = setup()?;
        // A 62-bit semiprime: trial division alone would need ~10^9 steps.
        assert_eq!(
            text(&db, "SELECT prime_factors(4611685975477714963)")?,
            Some("2147483629,2147483647".to_string())
        );
        // |i64::MIN| = 2^63: 63 prime factors, 64 divisors, sigma saturates
        // at i64::MAX, phi = 2^62.
        assert_eq!(
            scalar(
                &db,
                "SELECT length(prime_factors(-9223372036854775807 - 1))"
            )?,
            Some(125)
        );
        assert_eq!(
            scalar(&db, "SELECT divisor_count(-9223372036854775807 - 1)")?,
            Some(64)
        );
        assert_eq!(
            scalar(&db, "SELECT divisor_sum(-9223372036854775807 - 1)")?,
            Some(i64::MAX)
        );
        assert_eq!(
            scalar(&db, "SELECT euler_totient(-9223372036854775807 - 1)")?,
            Some(1 << 62)
        );
        // The largest i64 prime goes through Miller-Rabin.
        assert_eq!(
            scalar(&db, "SELECT divisor_count(9223372036854775783)")?,
            Some(2)
        );
        assert_eq!(
            text(&db, "SELECT prime_factors(9223372036854775783)")?,
            Some("9223372036854775783".to_string())
        );
        Ok(())
    }

    #[test]
    fn isqrt_floors_and_rejects_negatives() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(scalar(&db, "SELECT isqrt(0)")?, Some(0));
        assert_eq!(scalar(&db, "SELECT isqrt(1)")?, Some(1));
        assert_eq!(scalar(&db, "SELECT isqrt(15)")?, Some(3));
        assert_eq!(scalar(&db, "SELECT isqrt(16)")?, Some(4));
        assert_eq!(scalar(&db, "SELECT isqrt(17)")?, Some(4));
        assert_eq!(
            scalar(&db, "SELECT isqrt(9223372036854775807)")?,
            Some(3037000499)
        );
        assert_eq!(scalar(&db, "SELECT isqrt(-1)")?, None);
        assert_eq!(scalar(&db, "SELECT isqrt(-9223372036854775807 - 1)")?, None);
        Ok(())
    }

    #[test]
    fn collatz_handles_extremes() -> rusqlite::Result<()> {
        let db = setup()?;
        // A known long chain and the largest i64 input both terminate.
        assert_eq!(scalar(&db, "SELECT collatz_steps(837799)")?, Some(524));
        assert!(scalar(&db, "SELECT collatz_steps(9223372036854775807)")?.is_some());
        assert_eq!(scalar(&db, "SELECT collatz_steps(-5)")?, None);
        Ok(())
    }
}
