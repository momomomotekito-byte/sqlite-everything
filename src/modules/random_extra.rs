//! Deterministic pseudo-random helpers driven by a text seed.
//!
//! Nothing in this module uses OS randomness: every value is derived from a
//! BLAKE3 hash of the seed text plus an incrementing counter, so the same
//! seed and arguments always produce the same result. Seeds are arbitrary
//! text (multi-byte UTF-8 included), and a different seed (a row id, a
//! timestamp, a UUID, ...) yields a different stream.
//!
//! Lists are comma separated. `rand_choice`, `rand_shuffle` and `sample` use
//! trimmed, non-empty items. `weighted_choice` reads entries of the form
//! `name:weight` and ignores malformed entries and weights <= 0.
//!
//! The string generators cap their payload at `MAX_GENERATED` so a huge
//! argument cannot exhaust memory. Invalid arguments surface as SQL errors,
//! never as panics.

use crate::util::{flags, int, num, s};

/// Upper bound for generated payloads (bytes before encoding).
const MAX_GENERATED: usize = 4096;

/// Counter-based deterministic generator: `blake3(seed || counter)`.
///
/// Each 32-byte digest feeds four 64-bit words, so the digest is only
/// recomputed when the current block is exhausted.
struct Rng {
    seed: Vec<u8>,
    counter: u64,
    block: [u8; 32],
    pos: usize,
}

impl Rng {
    fn new(seed: &str) -> Self {
        Rng {
            seed: seed.as_bytes().to_vec(),
            counter: 0,
            block: [0; 32],
            pos: 32, // empty: the first draw refills the block
        }
    }

    /// Hashes `seed || counter` into a fresh block of 32 bytes.
    fn refill(&mut self) {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.seed);
        hasher.update(&self.counter.to_le_bytes());
        self.counter = self.counter.wrapping_add(1);
        self.block = *hasher.finalize().as_bytes();
        self.pos = 0;
    }

    /// Next 64-bit word of the hash stream.
    fn next_u64(&mut self) -> u64 {
        if self.pos + 8 > self.block.len() {
            self.refill();
        }
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&self.block[self.pos..self.pos + 8]);
        self.pos += 8;
        u64::from_le_bytes(bytes)
    }

    /// Next 128-bit word, built from two 64-bit words.
    fn next_u128(&mut self) -> u128 {
        ((self.next_u64() as u128) << 64) | self.next_u64() as u128
    }

    /// Value in `0..bound` without modulo bias.
    ///
    /// Rejection sampling: values below `2^N % bound` are discarded so the
    /// remaining range is an exact multiple of `bound`. A zero bound yields 0
    /// instead of dividing by zero.
    fn below(&mut self, bound: u128) -> u128 {
        if bound <= 1 {
            return 0;
        }
        if bound == 1u128 << 64 {
            // The whole 64-bit range is valid; no rejection needed.
            return self.next_u64() as u128;
        }
        if bound <= u64::MAX as u128 {
            let bound = bound as u64;
            let threshold = bound.wrapping_neg() % bound; // 2^64 % bound
            loop {
                let x = self.next_u64();
                if x >= threshold {
                    return (x % bound) as u128;
                }
            }
        }
        let threshold = bound.wrapping_neg() % bound; // 2^128 % bound
        loop {
            let x = self.next_u128();
            if x >= threshold {
                return x % bound;
            }
        }
    }

    /// Integer in `lo..=hi`; `lo` and `hi` may be given in any order.
    fn range_i64(&mut self, lo: i64, hi: i64) -> i64 {
        let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
        // The span needs u128 so that i64::MIN..=i64::MAX (2^64 values) fits.
        let span = (hi as i128 - lo as i128 + 1) as u128;
        (lo as i128 + self.below(span) as i128) as i64
    }

    /// Float in `[0, 1)` with 53 bits of precision.
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("hash_rand", 1, flags(), |ctx| Ok(hash_rand(&s(ctx, 0)?)))?;
    db.create_scalar_function("rand_int", 3, flags(), |ctx| {
        Ok(rand_int(&s(ctx, 0)?, int(ctx, 1)?, int(ctx, 2)?))
    })?;
    db.create_scalar_function("rand_float", 1, flags(), |ctx| Ok(rand_float(&s(ctx, 0)?)))?;
    db.create_scalar_function("rand_choice", 2, flags(), |ctx| {
        Ok(rand_choice(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("rand_shuffle", 2, flags(), |ctx| {
        Ok(rand_shuffle(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("weighted_choice", 2, flags(), |ctx| {
        Ok(weighted_choice(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("dice", 2, flags(), |ctx| {
        Ok(dice(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("coin", 1, flags(), |ctx| Ok(coin(&s(ctx, 0)?)))?;
    db.create_scalar_function("rand_bool", 2, flags(), |ctx| {
        Ok(rand_bool(&s(ctx, 0)?, num(ctx, 1)?))
    })?;
    db.create_scalar_function("rand_normal", 3, flags(), |ctx| {
        Ok(rand_normal(&s(ctx, 0)?, num(ctx, 1)?, num(ctx, 2)?))
    })?;
    db.create_scalar_function("sample", 3, flags(), |ctx| {
        Ok(sample(&s(ctx, 0)?, &s(ctx, 1)?, int(ctx, 2)?))
    })?;
    db.create_scalar_function("rand_hex", 2, flags(), |ctx| {
        Ok(rand_hex(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    db.create_scalar_function("rand_password", 2, flags(), |ctx| {
        Ok(rand_password(&s(ctx, 0)?, int(ctx, 1)?))
    })?;
    Ok(())
}

/// Deterministic non-negative integer hash of the seed (`0..=i64::MAX`).
fn hash_rand(seed: &str) -> i64 {
    let mut rng = Rng::new(seed);
    (rng.next_u64() >> 1) as i64
}

/// Integer in `lo..=hi` (inclusive); swapped when `hi < lo`.
fn rand_int(seed: &str, lo: i64, hi: i64) -> i64 {
    let mut rng = Rng::new(seed);
    rng.range_i64(lo, hi)
}

/// Float in `[0, 1)`.
fn rand_float(seed: &str) -> f64 {
    let mut rng = Rng::new(seed);
    rng.unit()
}

/// Splits a comma separated list into trimmed, non-empty items.
fn list_items(list: &str) -> Vec<String> {
    list.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}

/// Picks one item from a comma separated list (empty string for no items).
fn rand_choice(seed: &str, list: &str) -> String {
    let items = list_items(list);
    if items.is_empty() {
        return String::new();
    }
    let mut rng = Rng::new(seed);
    let index = rng.below(items.len() as u128) as usize;
    items[index].clone()
}

/// Shuffles a comma separated list with Fisher-Yates over the hash stream.
fn rand_shuffle(seed: &str, list: &str) -> String {
    let mut items = list_items(list);
    let mut rng = Rng::new(seed);
    for i in (1..items.len()).rev() {
        let j = rng.below(i as u128 + 1) as usize;
        items.swap(i, j);
    }
    items.join(",")
}

/// Weighted pick from `name:weight` entries (empty string when no weight).
fn weighted_choice(seed: &str, items: &str) -> String {
    let mut parsed: Vec<(String, u128)> = Vec::new();
    let mut total: u128 = 0;
    for entry in items.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        // Split on the last colon so names may contain colons themselves.
        let (name, weight) = match entry.rsplit_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let name = name.trim();
        let weight = match weight.trim().parse::<i64>() {
            Ok(weight) if weight > 0 && !name.is_empty() => weight as u128,
            _ => continue,
        };
        // u128 cannot realistically overflow here, but skip the entry
        // instead of risking a debug-build panic if it ever would.
        let Some(new_total) = total.checked_add(weight) else {
            continue;
        };
        total = new_total;
        parsed.push((name.to_string(), weight));
    }
    if total == 0 {
        return String::new();
    }
    let mut rng = Rng::new(seed);
    let mut pick = rng.below(total);
    for (name, weight) in parsed {
        if pick < weight {
            return name;
        }
        pick -= weight;
    }
    // Unreachable because pick < total, but keeps the function panic-free.
    String::new()
}

/// Roll of a die with `sides` faces (`1..=sides`); non-positive sides act as 1.
fn dice(seed: &str, sides: i64) -> i64 {
    let sides = sides.max(1);
    let mut rng = Rng::new(seed);
    rng.range_i64(1, sides)
}

/// Fair coin flip: `"heads"` or `"tails"`.
fn coin(seed: &str) -> String {
    let mut rng = Rng::new(seed);
    if rng.next_u64() & 1 == 0 {
        "heads".to_string()
    } else {
        "tails".to_string()
    }
}

/// Clamps a requested length to `0..=MAX_GENERATED`.
fn clamp_len(n: i64) -> usize {
    n.clamp(0, MAX_GENERATED as i64) as usize
}

/// Fills `n` bytes from the hash stream, 8 bytes per draw.
fn take_bytes(rng: &mut Rng, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let word = rng.next_u64().to_le_bytes();
        let take = (n - out.len()).min(word.len());
        out.extend_from_slice(&word[..take]);
    }
    out
}

/// `1` with probability `p`, else `0`. `p` is clamped to `[0, 1]`; NaN acts as 0.
fn rand_bool(seed: &str, p: f64) -> i64 {
    let p = if p.is_nan() { 0.0 } else { p.clamp(0.0, 1.0) };
    let mut rng = Rng::new(seed);
    (rng.unit() < p) as i64
}

/// Normal deviate via Box-Muller. `sd` is used as a magnitude; a non-finite
/// or zero `sd` collapses the result to `mean`.
fn rand_normal(seed: &str, mean: f64, sd: f64) -> f64 {
    let mut rng = Rng::new(seed);
    // 1 - u lies in (0, 1], so ln() is always finite.
    let u1 = 1.0 - rng.unit();
    let u2 = rng.unit();
    let z = (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos();
    let sd = if sd.is_finite() { sd.abs() } else { 0.0 };
    mean + sd * z
}

/// Picks `k` distinct items from a comma separated list (partial Fisher-Yates).
fn sample(seed: &str, list: &str, k: i64) -> String {
    let mut items = list_items(list);
    let k = k.max(0).min(items.len() as i64) as usize;
    if k == 0 {
        return String::new();
    }
    let mut rng = Rng::new(seed);
    for i in 0..k {
        let j = i + rng.below((items.len() - i) as u128) as usize;
        items.swap(i, j);
    }
    items.truncate(k);
    items.join(",")
}

/// `n` random bytes as lowercase hex (2 characters per byte).
fn rand_hex(seed: &str, n: i64) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let n = clamp_len(n);
    let mut rng = Rng::new(seed);
    let mut out = String::with_capacity(n * 2);
    for byte in take_bytes(&mut rng, n) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Password-like string of `len` printable ASCII characters.
fn rand_password(seed: &str, len: i64) -> String {
    const CHARSET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%^&*()-_=+[]{};:,.?/";
    let len = clamp_len(len);
    let mut rng = Rng::new(seed);
    (0..len)
        .map(|_| CHARSET[rng.below(CHARSET.len() as u128) as usize] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::{register, MAX_GENERATED};

    /// In-memory database with the random_extra functions registered.
    fn setup() -> rusqlite::Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> rusqlite::Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn real(db: &Connection, sql: &str) -> rusqlite::Result<f64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn same_seed_gives_the_same_value() -> rusqlite::Result<()> {
        let db = setup()?;
        let calls = [
            "hash_rand('abc')",
            "rand_int('abc', 1, 100)",
            "rand_float('abc')",
            "rand_choice('abc', 'a,b,c')",
            "rand_shuffle('abc', 'a,b,c')",
            "weighted_choice('abc', 'a:1,b:3')",
            "dice('abc', 6)",
            "coin('abc')",
        ];
        for call in calls {
            let sql = format!("SELECT CAST({call} AS TEXT)");
            assert_eq!(
                text(&db, &sql)?,
                text(&db, &sql)?,
                "not deterministic: {call}"
            );
        }
        Ok(())
    }

    #[test]
    fn extended_generators_are_deterministic() -> rusqlite::Result<()> {
        let db = setup()?;
        let calls = [
            "rand_bool('abc', 0.5)",
            "rand_normal('abc', 0.0, 1.0)",
            "sample('abc', 'a,b,c,d,e', 3)",
            "rand_hex('abc', 8)",
            "rand_password('abc', 16)",
        ];
        for call in calls {
            let sql = format!("SELECT CAST({call} AS TEXT)");
            assert_eq!(
                text(&db, &sql)?,
                text(&db, &sql)?,
                "not deterministic: {call}"
            );
        }
        Ok(())
    }

    #[test]
    fn hash_rand_is_a_non_negative_integer() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(text(&db, "SELECT typeof(hash_rand('x'))")?, "integer");
        for seed in ["", "a", "long seed", "42"] {
            let value = int(&db, &format!("SELECT hash_rand('{seed}')"))?;
            assert!(value >= 0, "negative: {value}");
        }
        Ok(())
    }

    #[test]
    fn rand_int_respects_bounds_and_swaps_them() -> rusqlite::Result<()> {
        let db = setup()?;
        for seed in ["a", "b", "c", "d"] {
            let value = int(&db, &format!("SELECT rand_int('{seed}', -5, 10)"))?;
            assert!((-5..=10).contains(&value), "out of range: {value}");
        }
        // hi < lo is swapped instead of failing.
        assert_eq!(
            int(&db, "SELECT rand_int('s', 10, -5)")?,
            int(&db, "SELECT rand_int('s', -5, 10)")?
        );
        // A degenerate range collapses to the single value.
        assert_eq!(int(&db, "SELECT rand_int('s', 7, 7)")?, 7);
        Ok(())
    }

    #[test]
    fn rand_int_handles_the_full_i64_span() {
        // i64::MIN..=i64::MAX spans 2^64 values, which only fits in u128.
        for seed in ["", "a", "日本語", "42"] {
            let value = super::rand_int(seed, i64::MIN, i64::MAX);
            assert_eq!(value, super::rand_int(seed, i64::MIN, i64::MAX));
            assert_eq!(value, super::rand_int(seed, i64::MAX, i64::MIN));
        }
    }

    #[test]
    fn rand_float_stays_in_the_unit_interval() -> rusqlite::Result<()> {
        let db = setup()?;
        assert_eq!(text(&db, "SELECT typeof(rand_float('x'))")?, "real");
        for seed in ["", "a", "long seed with spaces", "日本語"] {
            let value = real(&db, &format!("SELECT rand_float('{seed}')"))?;
            assert!((0.0..1.0).contains(&value), "out of range: {value}");
        }
        Ok(())
    }

    #[test]
    fn choice_and_shuffle_keep_the_items() -> rusqlite::Result<()> {
        let db = setup()?;
        let picked = text(&db, "SELECT rand_choice('seed', 'red,green,blue')")?;
        assert!(["red", "green", "blue"].contains(&picked.as_str()));

        let shuffled = text(&db, "SELECT rand_shuffle('seed', 'a, b, c, d, e')")?;
        let mut parts: Vec<&str> = shuffled.split(',').collect();
        parts.sort_unstable();
        assert_eq!(parts, ["a", "b", "c", "d", "e"]);

        // Empty lists yield an empty string instead of an error.
        assert_eq!(text(&db, "SELECT rand_choice('seed', '')")?, "");
        assert_eq!(text(&db, "SELECT rand_shuffle('seed', '')")?, "");
        Ok(())
    }

    #[test]
    fn weighted_choice_follows_the_weights() -> rusqlite::Result<()> {
        let db = setup()?;
        // A single candidate is always returned.
        assert_eq!(text(&db, "SELECT weighted_choice('s', 'only:5')")?, "only");
        // Malformed entries and non-positive weights are ignored.
        assert_eq!(
            text(&db, "SELECT weighted_choice('s', 'a:0,b:-2,c:x,d')")?,
            ""
        );
        // The result always comes from the list.
        let picked = text(&db, "SELECT weighted_choice('s', 'a:1,b:3,c:2')")?;
        assert!(["a", "b", "c"].contains(&picked.as_str()));
        // Huge but valid weights still fit the u128 accumulator.
        let picked = text(
            &db,
            "SELECT weighted_choice('s', 'a:9223372036854775807,b:9223372036854775807')",
        )?;
        assert!(picked == "a" || picked == "b");
        Ok(())
    }

    #[test]
    fn dice_and_coin_stay_in_their_domains() -> rusqlite::Result<()> {
        let db = setup()?;
        for seed in ["1", "2", "3", "4", "5", "6"] {
            let roll = int(&db, &format!("SELECT dice('{seed}', 6)"))?;
            assert!((1..=6).contains(&roll), "out of range: {roll}");
            let flip = text(&db, &format!("SELECT coin('{seed}')"))?;
            assert!(flip == "heads" || flip == "tails", "unexpected: {flip}");
        }
        // Non-positive sides collapse to a single-sided die.
        assert_eq!(int(&db, "SELECT dice('s', 0)")?, 1);
        assert_eq!(int(&db, "SELECT dice('s', -3)")?, 1);
        Ok(())
    }

    #[test]
    fn rand_bool_is_a_coin_with_clamped_probability() -> rusqlite::Result<()> {
        let db = setup()?;
        for seed in ["", "a", "日本語", "42"] {
            assert_eq!(int(&db, &format!("SELECT rand_bool('{seed}', 0.0)"))?, 0);
            assert_eq!(int(&db, &format!("SELECT rand_bool('{seed}', 1.0)"))?, 1);
            let value = int(&db, &format!("SELECT rand_bool('{seed}', 0.5)"))?;
            assert!(value == 0 || value == 1, "not a boolean: {value}");
        }
        // Out-of-range p is clamped instead of failing.
        assert_eq!(int(&db, "SELECT rand_bool('x', -3.0)")?, 0);
        assert_eq!(int(&db, "SELECT rand_bool('x', 7.0)")?, 1);
        Ok(())
    }

    #[test]
    fn rand_normal_is_finite_and_parameterized() -> rusqlite::Result<()> {
        let db = setup()?;
        for seed in ["", "a", "日本語", "42"] {
            let value = real(&db, &format!("SELECT rand_normal('{seed}', 10.0, 2.0)"))?;
            assert!(value.is_finite(), "not finite: {value}");
        }
        // Zero spread collapses to the mean; the sign of sd does not matter.
        assert_eq!(real(&db, "SELECT rand_normal('s', 3.5, 0.0)")?, 3.5);
        assert_eq!(
            real(&db, "SELECT rand_normal('s', 1.0, -2.0)")?,
            real(&db, "SELECT rand_normal('s', 1.0, 2.0)")?
        );
        Ok(())
    }

    #[test]
    fn sample_returns_distinct_items_and_clamps_k() -> rusqlite::Result<()> {
        let db = setup()?;
        let picked = text(&db, "SELECT sample('seed', 'a,b,c,d,e', 3)")?;
        let parts: Vec<&str> = picked.split(',').collect();
        assert_eq!(parts.len(), 3);
        let mut unique = parts.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 3, "duplicates in {picked}");
        for part in parts {
            assert!(["a", "b", "c", "d", "e"].contains(&part));
        }
        // k is clamped to the list length; non-positive k is empty.
        assert_eq!(
            text(&db, "SELECT sample('s', 'a,b', 9)")?
                .split(',')
                .count(),
            2
        );
        assert_eq!(text(&db, "SELECT sample('s', 'a,b', 0)")?, "");
        assert_eq!(text(&db, "SELECT sample('s', 'a,b', -3)")?, "");
        assert_eq!(text(&db, "SELECT sample('s', '', 3)")?, "");
        Ok(())
    }

    #[test]
    fn hex_and_password_have_the_requested_shape() -> rusqlite::Result<()> {
        let db = setup()?;
        let hex = text(&db, "SELECT rand_hex('seed', 16)")?;
        assert_eq!(hex.len(), 32);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
        assert_eq!(text(&db, "SELECT rand_hex('seed', 0)")?, "");
        assert_eq!(text(&db, "SELECT rand_hex('seed', -5)")?, "");
        // Oversized requests are capped instead of allocating without bound.
        assert_eq!(
            text(&db, "SELECT rand_hex('seed', 1000000)")?.len(),
            MAX_GENERATED * 2
        );

        for len in [0i64, 1, 8, 64] {
            let password = text(&db, &format!("SELECT rand_password('seed', {len})"))?;
            assert_eq!(password.chars().count(), len as usize);
            assert!(password.chars().all(|c| c.is_ascii_graphic()));
        }
        assert_eq!(text(&db, "SELECT rand_password('seed', -1)")?, "");
        Ok(())
    }
}
