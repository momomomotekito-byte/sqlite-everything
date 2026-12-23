//! 整数論ヘルパー。
//!
//! 引数 `n` は SQLite の INTEGER として受け取り、内部では `i64` で扱う。
//! 各関数の定義域と端の扱いは次の通り。
//!
//! - `factorize(n)`: 素因数分解を `[[p,e],...]`（昇順）の JSON で返す。
//!   `n < 2`（0・1・負数）は `[]`。
//! - `is_prime_mr(n)`: Miller-Rabin の決定的基底集合で判定し 1/0 を返す。
//!   `n < 2` は 0。
//! - `crt(residues, moduli)`: 中国人剰余定理。JSON 配列同士を受け取り、
//!   互いに素でなくても一般解を求める。空配列は 0（法 1）。長さ不一致・
//!   法が 0 以下・不正な JSON・解なし・最小公倍数が `i64` を超える場合は NULL。
//!   解は最小公倍数を法とする最小非負代表。
//! - `totient(n)`: オイラーの φ。`n <= 0` は 0 と定義する（φ(0)=0）。
//! - `divisors(n)`: 約数の昇順配列を JSON で返す。`n < 1` は `[]`。
//! - `sigma_divisors(n)`: 約数の総和。`n < 1` は 0。`i64` を超える場合は NULL。
//! - `mobius(n)`: メビウス関数 (-1/0/1)。`n <= 0` は 0。
//! - `legendre_symbol(a, p)`: ルジャンドル記号 (-1/0/1)。`p` が 3 以上の
//!   奇数でない場合は NULL（`p` は奇素数を仮定）。
//! - `jacobi_symbol(a, n)`: ヤコビ記号 (-1/0/1)。`n` が正の奇数でない場合は NULL。
//! - `prime_count(n)`: `n` 以下の素数の個数。`n < 2` は 0、`n > 10^7` は NULL。
//! - `next_prime(n)`: `n` より大きい最小の素数。`n < 2` は 2。
//!   一定個数を探索しても見つからない、または `i64` を超える場合は NULL。
//! - `nth_prime(n)`: `n` 番目（1 始まり）の素数。`n` が 1..=1_000_000 の
//!   範囲外なら NULL。
//!
//! 大きな入力による無限ループを避けるため、素因数分解は Pollard の rho と
//! Miller-Rabin を用い、rho の試行回数に上限を設けている（超過は NULL）。

use crate::util::{flags, int, s};

/// Miller-Rabin の決定的基底集合。u64 全体で決定的であることが知られている。
const MR_BASES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];

/// `prime_count` が篩で扱う上限。
const PRIME_COUNT_MAX: i64 = 10_000_000;

/// `nth_prime` が受け付ける最大の順位。
const NTH_PRIME_MAX: i64 = 1_000_000;

/// `next_prime` が探索する候補数の上限（この範囲に必ず素数がある）。
const NEXT_PRIME_WINDOW: u64 = 10_000;

/// Pollard の rho に与える 1 試行あたりの反復上限。
const RHO_BUDGET: u32 = 1_000_000;

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("factorize", 1, flags(), |ctx| Ok(factorize(int(ctx, 0)?)))?;
    db.create_scalar_function("is_prime_mr", 1, flags(), |ctx| {
        Ok(is_prime_mr(int(ctx, 0)?))
    })?;
    db.create_scalar_function("crt", 2, flags(), |ctx| {
        let residues: Option<Vec<i64>> = serde_json::from_str(&s(ctx, 0)?).ok();
        let moduli: Option<Vec<i64>> = serde_json::from_str(&s(ctx, 1)?).ok();
        Ok(match (residues, moduli) {
            (Some(residues), Some(moduli)) => crt(&residues, &moduli),
            _ => None,
        })
    })?;
    db.create_scalar_function("totient", 1, flags(), |ctx| Ok(totient(int(ctx, 0)?)))?;
    db.create_scalar_function("divisors", 1, flags(), |ctx| Ok(divisors(int(ctx, 0)?)))?;
    db.create_scalar_function("sigma_divisors", 1, flags(), |ctx| {
        Ok(sigma_divisors(int(ctx, 0)?))
    })?;
    db.create_scalar_function("mobius", 1, flags(), |ctx| Ok(mobius(int(ctx, 0)?)))?;
    db.create_scalar_function("legendre_symbol", 2, flags(), |ctx| {
        Ok(legendre_symbol(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("jacobi_symbol", 2, flags(), |ctx| {
        Ok(jacobi_symbol(int(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("prime_count", 1, flags(), |ctx| {
        Ok(prime_count(int(ctx, 0)?))
    })?;
    db.create_scalar_function("next_prime", 1, flags(), |ctx| Ok(next_prime(int(ctx, 0)?)))?;
    db.create_scalar_function("nth_prime", 1, flags(), |ctx| Ok(nth_prime(int(ctx, 0)?)))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 剰余演算の基本部品（u64 / i128）
// ---------------------------------------------------------------------------

/// `a * b mod m` を u128 経由で桁あふれなく計算する。
fn mul_mod(a: u64, b: u64, m: u64) -> u64 {
    ((a as u128 * b as u128) % m as u128) as u64
}

/// `base^exp mod m`。
fn pow_mod(mut base: u64, mut exp: u64, m: u64) -> u64 {
    let mut acc = 1u64 % m;
    base %= m;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = mul_mod(acc, base, m);
        }
        base = mul_mod(base, base, m);
        exp >>= 1;
    }
    acc
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Miller-Rabin による決定的素数判定（u64 全体で正しい）。
fn is_prime_u64(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    for &p in &MR_BASES {
        if n == p {
            return true;
        }
        if n.is_multiple_of(p) {
            return false;
        }
    }
    let mut d = n - 1;
    let mut s = 0u32;
    while d.is_multiple_of(2) {
        d /= 2;
        s += 1;
    }
    'witness: for &a in &MR_BASES {
        let mut x = pow_mod(a, d, n);
        if x == 1 || x == n - 1 {
            continue;
        }
        for _ in 1..s {
            x = mul_mod(x, x, n);
            if x == n - 1 {
                continue 'witness;
            }
        }
        return false;
    }
    true
}

/// Pollard の rho（Floyd 版）で `n` の自明でない約数を 1 つ返す。
///
/// 反復回数と `c` の試行に上限があり、尽きたら `None`。
fn pollard_rho(n: u64) -> Option<u64> {
    if n.is_multiple_of(2) {
        return Some(2);
    }
    let mut budget = RHO_BUDGET;
    for c in 1..=100u64 {
        let f = |v: u64| (mul_mod(v, v, n) + c) % n;
        let (mut x, mut y, mut d) = (2u64, 2u64, 1u64);
        while d == 1 {
            x = f(x);
            y = f(f(y));
            d = gcd_u64(x.abs_diff(y), n);
            budget = budget.saturating_sub(1);
            if budget == 0 {
                return None;
            }
        }
        if d != n {
            return Some(d);
        }
    }
    None
}

/// 素因数を再帰的に集める（重複あり・未整列）。
fn collect_factors(n: u64, out: &mut Vec<u64>) -> Option<()> {
    if n == 1 {
        return Some(());
    }
    if is_prime_u64(n) {
        out.push(n);
        return Some(());
    }
    let d = pollard_rho(n)?;
    collect_factors(d, out)?;
    collect_factors(n / d, out)
}

/// `n` の素因数分解を `(p, e)` の昇順で返す。`n = 1` は空。
fn factor_u64(n: u64) -> Option<Vec<(u64, u32)>> {
    let mut raw = Vec::new();
    collect_factors(n, &mut raw)?;
    raw.sort_unstable();
    let mut merged: Vec<(u64, u32)> = Vec::new();
    for p in raw {
        match merged.last_mut() {
            Some((q, e)) if *q == p => *e += 1,
            _ => merged.push((p, 1)),
        }
    }
    Some(merged)
}

// ---------------------------------------------------------------------------
// SQL 関数の実体（純粋関数）
// ---------------------------------------------------------------------------

fn factorize(n: i64) -> Option<String> {
    if n < 2 {
        return Some("[]".to_owned());
    }
    let factors = factor_u64(n as u64)?;
    serde_json::to_string(&factors).ok()
}

fn is_prime_mr(n: i64) -> i64 {
    if n < 2 {
        0
    } else if is_prime_u64(n as u64) {
        1
    } else {
        0
    }
}

fn gcd_i128(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.abs()
}

/// `a` の法 `m` における逆元（存在しなければ `None`）。
fn mod_inverse(a: i128, m: i128) -> Option<i128> {
    if m == 1 {
        return Some(0);
    }
    let (mut old_r, mut r) = (a.rem_euclid(m), m);
    let (mut old_s, mut s) = (1i128, 0i128);
    while r != 0 {
        let q = old_r / r;
        let t = old_r - q * r;
        old_r = r;
        r = t;
        let t = old_s - q * s;
        old_s = s;
        s = t;
    }
    if old_r != 1 {
        return None;
    }
    Some(old_s.rem_euclid(m))
}

/// 一般化された中国人剰余定理。最小公倍数を法とする最小非負解。
fn crt(residues: &[i64], moduli: &[i64]) -> Option<i64> {
    if residues.len() != moduli.len() {
        return None;
    }
    let mut x: i128 = 0;
    let mut m: i128 = 1;
    for (&r, &mi) in residues.iter().zip(moduli) {
        if mi <= 0 {
            return None;
        }
        let mi = mi as i128;
        let r = (r as i128).rem_euclid(mi);
        let g = gcd_i128(m, mi);
        if (r - x).rem_euclid(g) != 0 {
            return None;
        }
        let m_g = m / g;
        let mi_g = mi / g;
        if m > (i64::MAX as i128) / mi_g {
            return None;
        }
        let rhs = ((r - x) / g).rem_euclid(mi_g);
        let inv = mod_inverse(m_g.rem_euclid(mi_g), mi_g)?;
        let t = (rhs * inv).rem_euclid(mi_g);
        let next_m = m * mi_g;
        x = (x + m * t).rem_euclid(next_m);
        m = next_m;
    }
    Some(x as i64)
}

fn totient(n: i64) -> Option<i64> {
    if n <= 0 {
        return Some(0);
    }
    let factors = factor_u64(n as u64)?;
    let mut result = n as u64;
    for (p, _) in factors {
        result = result / p * (p - 1);
    }
    Some(result as i64)
}

fn divisors(n: i64) -> Option<String> {
    if n < 1 {
        return Some("[]".to_owned());
    }
    let factors = factor_u64(n as u64)?;
    let mut divs: Vec<u64> = vec![1];
    for (p, e) in factors {
        let base = divs.clone();
        let mut power = 1u64;
        for _ in 0..e {
            power *= p;
            for &d in &base {
                divs.push(d * power);
            }
        }
    }
    divs.sort_unstable();
    serde_json::to_string(&divs).ok()
}

fn sigma_divisors(n: i64) -> Option<i64> {
    if n < 1 {
        return Some(0);
    }
    let factors = factor_u64(n as u64)?;
    let mut total: i128 = 1;
    for (p, e) in factors {
        let p = p as i128;
        let mut term: i128 = 1;
        let mut power: i128 = 1;
        for _ in 0..e {
            power *= p;
            term += power;
        }
        total *= term;
        if total > i64::MAX as i128 {
            return None;
        }
    }
    Some(total as i64)
}

fn mobius(n: i64) -> Option<i64> {
    if n <= 0 {
        return Some(0);
    }
    let factors = factor_u64(n as u64)?;
    if factors.iter().any(|&(_, e)| e >= 2) {
        return Some(0);
    }
    Some(if factors.len() % 2 == 0 { 1 } else { -1 })
}

fn legendre_symbol(a: i64, p: i64) -> Option<i64> {
    if p <= 2 || p % 2 == 0 {
        return None;
    }
    let p = p as u64;
    let a = (a as i128).rem_euclid(p as i128) as u64;
    if a == 0 {
        return Some(0);
    }
    let r = pow_mod(a, (p - 1) / 2, p);
    Some(if r == 1 { 1 } else { -1 })
}

fn jacobi_symbol(mut a: i64, mut n: i64) -> Option<i64> {
    if n <= 0 || n % 2 == 0 {
        return None;
    }
    a = a.rem_euclid(n);
    let mut result = 1i64;
    while a != 0 {
        while a % 2 == 0 {
            a /= 2;
            let r = n % 8;
            if r == 3 || r == 5 {
                result = -result;
            }
        }
        std::mem::swap(&mut a, &mut n);
        if a % 4 == 3 && n % 4 == 3 {
            result = -result;
        }
        a %= n;
    }
    Some(if n == 1 { result } else { 0 })
}

/// エラトステネスの篩。`flags[i]` が `i` の素数判定。
fn sieve(limit: usize) -> Vec<bool> {
    let mut is_prime = vec![true; limit + 1];
    is_prime[0] = false;
    if limit >= 1 {
        is_prime[1] = false;
    }
    let mut i = 2usize;
    while i * i <= limit {
        if is_prime[i] {
            let mut j = i * i;
            while j <= limit {
                is_prime[j] = false;
                j += i;
            }
        }
        i += 1;
    }
    is_prime
}

fn prime_count(n: i64) -> Option<i64> {
    if n < 2 {
        return Some(0);
    }
    if n > PRIME_COUNT_MAX {
        return None;
    }
    Some(sieve(n as usize).iter().filter(|&&p| p).count() as i64)
}

fn next_prime(n: i64) -> Option<i64> {
    if n < 2 {
        return Some(2);
    }
    let start = n as u64 + 1;
    for offset in 0..NEXT_PRIME_WINDOW {
        let candidate = start.checked_add(offset)?;
        if candidate > i64::MAX as u64 {
            return None;
        }
        if is_prime_u64(candidate) {
            return Some(candidate as i64);
        }
    }
    None
}

fn nth_prime(n: i64) -> Option<i64> {
    if !(1..=NTH_PRIME_MAX).contains(&n) {
        return None;
    }
    let n = n as usize;
    // p_n < n(ln n + ln ln n) (n >= 6)。余裕を足して篩の上限とする。
    let bound = if n < 6 {
        15
    } else {
        let f = n as f64;
        (f * (f.ln() + f.ln().ln())).ceil() as usize + 10
    };
    let flags = sieve(bound);
    let mut count = 0usize;
    for (value, &prime) in flags.iter().enumerate() {
        if prime {
            count += 1;
            if count == n {
                return Some(value as i64);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// テスト: 純粋関数のみ（SQLite API は呼ばない）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factorize_known_values() {
        assert_eq!(factorize(360).as_deref(), Some("[[2,3],[3,2],[5,1]]"));
        assert_eq!(factorize(97).as_deref(), Some("[[97,1]]"));
        assert_eq!(factorize(2).as_deref(), Some("[[2,1]]"));
        assert_eq!(factorize(1).as_deref(), Some("[]"));
        assert_eq!(factorize(0).as_deref(), Some("[]"));
        assert_eq!(factorize(-12).as_deref(), Some("[]"));
        assert_eq!(factorize(i64::MIN).as_deref(), Some("[]"));
        // 内部の u64 経路は 2^63 も扱える。
        assert_eq!(factor_u64(1u64 << 63), Some(vec![(2, 63)]));
    }

    #[test]
    fn primality() {
        assert_eq!(is_prime_mr(2), 1);
        assert_eq!(is_prime_mr(97), 1);
        assert_eq!(is_prime_mr(1_000_000_007), 1);
        assert_eq!(is_prime_mr(1), 0);
        assert_eq!(is_prime_mr(0), 0);
        assert_eq!(is_prime_mr(-7), 0);
        assert_eq!(is_prime_mr(561), 0); // カーマイクル数
        assert_eq!(is_prime_mr(341_550_071_728_321), 0); // 強い擬素数
    }

    #[test]
    fn crt_general_solution() {
        assert_eq!(crt(&[2, 3], &[3, 5]), Some(8));
        // 互いに素でないが解あり: x ≡ 1 (mod 4), x ≡ 3 (mod 6) -> 9
        assert_eq!(crt(&[1, 3], &[4, 6]), Some(9));
        // 矛盾: x ≡ 1 (mod 2), x ≡ 0 (mod 4) は解なし
        assert_eq!(crt(&[1, 0], &[2, 4]), None);
        assert_eq!(crt(&[], &[]), Some(0));
        assert_eq!(crt(&[1], &[0]), None);
        assert_eq!(crt(&[1, 2], &[3]), None);
        // 負の剰余は法で正規化
        assert_eq!(crt(&[-25], &[7]), Some(3));
    }

    #[test]
    fn euler_totient() {
        assert_eq!(totient(9), Some(6));
        assert_eq!(totient(1), Some(1));
        assert_eq!(totient(360), Some(96));
        assert_eq!(totient(97), Some(96));
        assert_eq!(totient(0), Some(0));
        assert_eq!(totient(-5), Some(0));
    }

    #[test]
    fn divisor_helpers() {
        assert_eq!(divisors(12).as_deref(), Some("[1,2,3,4,6,12]"));
        assert_eq!(divisors(1).as_deref(), Some("[1]"));
        assert_eq!(divisors(0).as_deref(), Some("[]"));
        assert_eq!(divisors(-6).as_deref(), Some("[]"));
        assert_eq!(sigma_divisors(12), Some(28));
        assert_eq!(sigma_divisors(1), Some(1));
        assert_eq!(sigma_divisors(0), Some(0));
    }

    #[test]
    fn mobius_function() {
        assert_eq!(mobius(30), Some(-1));
        assert_eq!(mobius(6), Some(1));
        assert_eq!(mobius(12), Some(0));
        assert_eq!(mobius(1), Some(1));
        assert_eq!(mobius(0), Some(0));
        assert_eq!(mobius(-30), Some(0));
    }

    #[test]
    fn quadratic_symbols() {
        assert_eq!(legendre_symbol(2, 7), Some(1));
        assert_eq!(legendre_symbol(3, 7), Some(-1));
        assert_eq!(legendre_symbol(7, 7), Some(0));
        assert_eq!(legendre_symbol(-1, 5), Some(1));
        assert_eq!(legendre_symbol(1, 2), None);

        assert_eq!(jacobi_symbol(2, 15), Some(1));
        assert_eq!(jacobi_symbol(1001, 9907), Some(-1));
        assert_eq!(jacobi_symbol(1, 9), Some(1));
        assert_eq!(jacobi_symbol(0, 9), Some(0));
        assert_eq!(jacobi_symbol(3, 9), Some(0));
        assert_eq!(jacobi_symbol(3, 0), None);
        assert_eq!(jacobi_symbol(3, 8), None);
    }

    #[test]
    fn primes_by_counting() {
        assert_eq!(prime_count(0), Some(0));
        assert_eq!(prime_count(2), Some(1));
        assert_eq!(prime_count(10), Some(4));
        assert_eq!(prime_count(100), Some(25));
        assert_eq!(prime_count(1_000_000), Some(78_498));
        assert_eq!(prime_count(10_000_001), None);

        assert_eq!(next_prime(-5), Some(2));
        assert_eq!(next_prime(2), Some(3));
        assert_eq!(next_prime(90), Some(97));
        assert_eq!(next_prime(i64::MAX), None);

        assert_eq!(nth_prime(1), Some(2));
        assert_eq!(nth_prime(6), Some(13));
        assert_eq!(nth_prime(10), Some(29));
        assert_eq!(nth_prime(100_000), Some(1_299_709));
        assert_eq!(nth_prime(0), None);
        assert_eq!(nth_prime(1_000_001), None);
    }
}
