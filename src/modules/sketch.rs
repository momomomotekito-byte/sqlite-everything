//! 近似スケッチ（Bloom / Count-Min / HyperLogLog / Reservoir / MinHash）。
//!
//! 各スケッチの状態は SQLite の BLOB として受け渡し、1 バイトも失わずに
//! 往復できる独自の小さなリトルエンディアン形式で保存する。すべてのハッシュは
//! blake3 を基にした 64bit 値（blake3 の先頭 8 バイトを u64 とみなす）で、
//! ドメイン番号を前置して独立なハッシュ系列を作る。乱数も同じ仕組みで
//! 決定的に導出するため、同じ入力からは常に同じ結果になる。
//!
//! # BLOB 形式
//!
//! * Bloom: `b"SQBLM"` + version(1) + hashes(1) + bits(u32 LE) + ビット配列。
//!   `bits` は 8..=1_000_000 を 8 の倍数に切り上げた値。
//! * Count-Min: `b"SQCM"` + width(u32 LE) + depth(1) + カウンタ(u32 LE × width*depth)。
//! * HyperLogLog: `b"SQHL"` + precision(1) + レジスタ(2^precision バイト)。
//!
//! 不正な BLOB（magic 不一致・長さ不足・パラメータ不正）は SQL では NULL を
//! 返し、決してパニックしない。
//!
//! # SQL 関数
//!
//! * `bloom_create(bits, hashes)` -> 空の Bloom フィルタ BLOB。
//! * `bloom_add(filter, value)` -> value を追加した Bloom フィルタ BLOB。
//! * `bloom_contains(filter, value)` -> 0/1（必ず含む場合は 1、偽陽性あり）。
//! * `bloom_union(a, b)` -> パラメータが同じならビット OR、違えば NULL。
//! * `count_min_create(width, depth)` -> 空の Count-Min スケッチ BLOB。
//! * `count_min_add(sketch, value, delta)` -> 各行のカウンタへ加算した BLOB。
//! * `count_min_estimate(sketch, value)` -> 各行の最小値（真の度数以上）。
//! * `hyperloglog_create(precision)` -> 空の HyperLogLog BLOB。
//! * `hyperloglog_add(sketch, value)` -> レジスタ更新後の BLOB。
//! * `hyperloglog_estimate(sketch)` -> 基数の概算（INTEGER）。
//! * `reservoir_sample(values, k, seed)` -> JSON 配列から k 個をリザーバサンプリング。
//! * `minhash_jaccard(a, b, k)` -> JSON 配列 2 つの Jaccard 推定（REAL）。
//!
//! `count_min_add` の `delta` は 1..=1000 で省略不可（範囲外は SQL エラー）。

use rusqlite::{functions::Context, types::ValueRef, Connection, Result};

use crate::util::{err, flags};

/// Bloom フィルタの magic。
const BLOOM_MAGIC: &[u8; 5] = b"SQBLM";
/// Bloom フィルタの形式バージョン。
const BLOOM_VERSION: u8 = 1;
/// magic(5) + version(1) + hashes(1) + bits(u32)。
const BLOOM_HEADER: usize = 11;
/// Bloom フィルタの最大ビット数。
const BLOOM_MAX_BITS: i64 = 1_000_000;

/// Count-Min スケッチの magic。
const COUNT_MIN_MAGIC: &[u8; 4] = b"SQCM";
/// magic(4) + width(u32) + depth(1)。
const COUNT_MIN_HEADER: usize = 9;

/// HyperLogLog の magic。
const HLL_MAGIC: &[u8; 4] = b"SQHL";
/// magic(4) + precision(1)。
const HLL_HEADER: usize = 5;

/// MinHash のハッシュドメイン基点（Bloom などと重ならないようにする）。
const MINHASH_DOMAIN: u64 = 0x4D48_0000_0000_0000;
/// Reservoir の乱数ドメイン。
const RESERVOIR_DOMAIN: u64 = 0x5253_0000_0000_0000;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("bloom_create", 2, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0), int_arg(ctx, 1)) {
            (Some(bits), Some(hashes)) => bloom_create(bits, hashes),
            _ => None,
        })
    })?;
    db.create_scalar_function("bloom_add", 2, flags(), |ctx| {
        Ok(match (blob_arg(ctx, 0), value_arg(ctx, 1)) {
            (Some(filter), Some(value)) => bloom_add(filter, &value),
            _ => None,
        })
    })?;
    db.create_scalar_function("bloom_contains", 2, flags(), |ctx| {
        Ok(match (blob_arg(ctx, 0), value_arg(ctx, 1)) {
            (Some(filter), Some(value)) => bloom_contains(filter, &value).map(i64::from),
            _ => None,
        })
    })?;
    db.create_scalar_function("bloom_union", 2, flags(), |ctx| {
        Ok(match (blob_arg(ctx, 0), blob_arg(ctx, 1)) {
            (Some(a), Some(b)) => bloom_union(a, b),
            _ => None,
        })
    })?;
    db.create_scalar_function("count_min_create", 2, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0), int_arg(ctx, 1)) {
            (Some(width), Some(depth)) => count_min_create(width, depth),
            _ => None,
        })
    })?;
    db.create_scalar_function("count_min_add", 3, flags(), |ctx| {
        let delta = match crate::util::int(ctx, 2) {
            Ok(delta) if (1..=1000).contains(&delta) => delta as u32,
            Ok(_) => return Err(err("delta must be between 1 and 1000")),
            Err(error) => return Err(error),
        };
        Ok(match (blob_arg(ctx, 0), value_arg(ctx, 1)) {
            (Some(sketch), Some(value)) => count_min_add(sketch, &value, delta),
            _ => None,
        })
    })?;
    db.create_scalar_function("count_min_estimate", 2, flags(), |ctx| {
        Ok(match (blob_arg(ctx, 0), value_arg(ctx, 1)) {
            (Some(sketch), Some(value)) => count_min_estimate(sketch, &value).map(i64::from),
            _ => None,
        })
    })?;
    db.create_scalar_function("hyperloglog_create", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0).and_then(hyperloglog_create))
    })?;
    db.create_scalar_function("hyperloglog_add", 2, flags(), |ctx| {
        Ok(match (blob_arg(ctx, 0), value_arg(ctx, 1)) {
            (Some(sketch), Some(value)) => hyperloglog_add(sketch, &value),
            _ => None,
        })
    })?;
    db.create_scalar_function("hyperloglog_estimate", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0).and_then(hyperloglog_estimate))
    })?;
    db.create_scalar_function("reservoir_sample", 3, flags(), |ctx| {
        Ok(
            match (json_array_arg(ctx, 0), int_arg(ctx, 1), int_arg(ctx, 2)) {
                (Some(values), Some(k), Some(seed)) if k >= 0 => {
                    Some(reservoir_json(&values, k as usize, seed as u64))
                }
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("minhash_jaccard", 3, flags(), |ctx| {
        Ok(
            match (
                json_array_arg(ctx, 0),
                json_array_arg(ctx, 1),
                int_arg(ctx, 2),
            ) {
                (Some(a), Some(b), Some(k)) => minhash_jaccard(&a, &b, k),
                _ => None,
            },
        )
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 引数ヘルパ
// ---------------------------------------------------------------------------

/// INTEGER 引数。NULL や整数以外は None。
fn int_arg(ctx: &Context<'_>, i: usize) -> Option<i64> {
    ctx.get::<Option<i64>>(i).ok().flatten()
}

/// BLOB 引数を借りる。NULL や BLOB 以外は None。
fn blob_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a [u8]> {
    ctx.get_raw(i).as_blob_or_null().ok().flatten()
}

/// TEXT または BLOB 引数をバイト列として取り出す。NULL や数値は None。
fn value_arg(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    match ctx.get_raw(i) {
        ValueRef::Text(text) => Some(text.to_vec()),
        ValueRef::Blob(blob) => Some(blob.to_vec()),
        _ => None,
    }
}

/// JSON 配列の文字列引数。NULL・非 TEXT・非配列は None。
fn json_array_arg(ctx: &Context<'_>, i: usize) -> Option<Vec<serde_json::Value>> {
    let text = match ctx.get_raw(i) {
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?,
        _ => return None,
    };
    match serde_json::from_str::<serde_json::Value>(text).ok()? {
        serde_json::Value::Array(values) => Some(values),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// ハッシュ
// ---------------------------------------------------------------------------

/// ドメイン付き blake3 ハッシュの先頭 8 バイトを u64 として返す。
fn hash64(domain: u64, data: &[u8]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"SQSKETCH");
    hasher.update(&domain.to_le_bytes());
    hasher.update(data);
    let digest = hasher.finalize();
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest.as_bytes()[..8]);
    u64::from_le_bytes(head)
}

/// Reservoir 用の決定的な乱数。
fn rng_u64(seed: u64, counter: u64) -> u64 {
    let mut data = [0u8; 16];
    data[..8].copy_from_slice(&seed.to_le_bytes());
    data[8..].copy_from_slice(&counter.to_le_bytes());
    hash64(RESERVOIR_DOMAIN, &data)
}

// ---------------------------------------------------------------------------
// Bloom フィルタ
// ---------------------------------------------------------------------------

/// 検証済みの Bloom フィルタへのビュー。
struct BloomView<'a> {
    bits: u32,
    hashes: u8,
    data: &'a [u8],
}

/// BLOB を Bloom フィルタとして検証する。
fn bloom_parse(bytes: &[u8]) -> Option<BloomView<'_>> {
    if bytes.len() < BLOOM_HEADER || &bytes[..5] != BLOOM_MAGIC {
        return None;
    }
    if bytes[5] != BLOOM_VERSION {
        return None;
    }
    let hashes = bytes[6];
    if !(1..=16).contains(&hashes) {
        return None;
    }
    let bits = u32::from_le_bytes(bytes[7..11].try_into().ok()?);
    if bits < 8 || bits > BLOOM_MAX_BITS as u32 || bits % 8 != 0 {
        return None;
    }
    let data = &bytes[BLOOM_HEADER..];
    if data.len() != bits as usize / 8 {
        return None;
    }
    Some(BloomView { bits, hashes, data })
}

/// 空の Bloom フィルタ。`bits` は 8..=1_000_000 を 8 の倍数に切り上げる。
fn bloom_create(bits: i64, hashes: i64) -> Option<Vec<u8>> {
    if !(8..=BLOOM_MAX_BITS).contains(&bits) || !(1..=16).contains(&hashes) {
        return None;
    }
    let bits = ((bits as u32) + 7) & !7;
    let mut out = Vec::with_capacity(BLOOM_HEADER + bits as usize / 8);
    out.extend_from_slice(BLOOM_MAGIC);
    out.push(BLOOM_VERSION);
    out.push(hashes as u8);
    out.extend_from_slice(&bits.to_le_bytes());
    out.resize(BLOOM_HEADER + bits as usize / 8, 0);
    Some(out)
}

/// 1 要素ぶんの各ハッシュ位置。
fn bloom_positions<'a>(
    view: &'a BloomView<'_>,
    value: &'a [u8],
) -> impl Iterator<Item = usize> + 'a {
    let bits = u64::from(view.bits);
    (0..u64::from(view.hashes)).map(move |domain| (hash64(domain, value) % bits) as usize)
}

/// `value` を Bloom フィルタへ追加した新しい BLOB。
fn bloom_add(filter: &[u8], value: &[u8]) -> Option<Vec<u8>> {
    let view = bloom_parse(filter)?;
    let mut out = filter.to_vec();
    for bit in bloom_positions(&view, value) {
        out[BLOOM_HEADER + bit / 8] |= 1 << (bit % 8);
    }
    Some(out)
}

/// `value` が Bloom フィルタに含まれる可能性があるか（偽陽性あり）。
fn bloom_contains(filter: &[u8], value: &[u8]) -> Option<bool> {
    let view = bloom_parse(filter)?;
    let present =
        bloom_positions(&view, value).all(|bit| view.data[bit / 8] & (1 << (bit % 8)) != 0);
    Some(present)
}

/// 同じパラメータの Bloom フィルタ同士をビット OR で統合する。
fn bloom_union(a: &[u8], b: &[u8]) -> Option<Vec<u8>> {
    let left = bloom_parse(a)?;
    let right = bloom_parse(b)?;
    if left.bits != right.bits || left.hashes != right.hashes {
        return None;
    }
    let mut out = a.to_vec();
    for (slot, other) in out[BLOOM_HEADER..].iter_mut().zip(right.data) {
        *slot |= other;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Count-Min スケッチ
// ---------------------------------------------------------------------------

/// 検証済みの Count-Min スケッチへのビュー。
struct CountMinView<'a> {
    width: usize,
    depth: usize,
    counters: &'a [u8],
}

/// BLOB を Count-Min スケッチとして検証する。
fn count_min_parse(bytes: &[u8]) -> Option<CountMinView<'_>> {
    if bytes.len() < COUNT_MIN_HEADER || &bytes[..4] != COUNT_MIN_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let depth = bytes[8] as usize;
    if width == 0 || width > 100_000 || depth == 0 || depth > 32 {
        return None;
    }
    let counters = &bytes[COUNT_MIN_HEADER..];
    if counters.len() != width.checked_mul(depth)?.checked_mul(4)? {
        return None;
    }
    Some(CountMinView {
        width,
        depth,
        counters,
    })
}

/// 空の Count-Min スケッチ。
fn count_min_create(width: i64, depth: i64) -> Option<Vec<u8>> {
    if !(1..=100_000).contains(&width) || !(1..=32).contains(&depth) {
        return None;
    }
    let cells = (width as usize).checked_mul(depth as usize)?;
    let mut out = Vec::with_capacity(COUNT_MIN_HEADER + cells * 4);
    out.extend_from_slice(COUNT_MIN_MAGIC);
    out.extend_from_slice(&(width as u32).to_le_bytes());
    out.push(depth as u8);
    out.resize(COUNT_MIN_HEADER + cells * 4, 0);
    Some(out)
}

/// 行 `row` のハッシュ列。
fn count_min_index(view: &CountMinView<'_>, row: usize, value: &[u8]) -> usize {
    (hash64(row as u64, value) % view.width as u64) as usize
}

/// `value` の各カウンタへ `delta` を加算した新しい BLOB（飽和加算）。
fn count_min_add(sketch: &[u8], value: &[u8], delta: u32) -> Option<Vec<u8>> {
    let view = count_min_parse(sketch)?;
    let mut out = sketch.to_vec();
    for row in 0..view.depth {
        let index = count_min_index(&view, row, value);
        let offset = COUNT_MIN_HEADER + (row * view.width + index) * 4;
        let current = u32::from_le_bytes(out[offset..offset + 4].try_into().ok()?);
        let updated = current.saturating_add(delta);
        out[offset..offset + 4].copy_from_slice(&updated.to_le_bytes());
    }
    Some(out)
}

/// 各行の最小値（真の度数に対する上界）。
fn count_min_estimate(sketch: &[u8], value: &[u8]) -> Option<u32> {
    let view = count_min_parse(sketch)?;
    let mut minimum = u32::MAX;
    for row in 0..view.depth {
        let index = count_min_index(&view, row, value);
        let offset = (row * view.width + index) * 4;
        let current = u32::from_le_bytes(view.counters[offset..offset + 4].try_into().ok()?);
        minimum = minimum.min(current);
    }
    Some(minimum)
}

// ---------------------------------------------------------------------------
// HyperLogLog
// ---------------------------------------------------------------------------

/// 検証済みの HyperLogLog へのビュー。
struct HllView<'a> {
    precision: u8,
    registers: &'a [u8],
}

/// BLOB を HyperLogLog として検証する。
fn hll_parse(bytes: &[u8]) -> Option<HllView<'_>> {
    if bytes.len() < HLL_HEADER || &bytes[..4] != HLL_MAGIC {
        return None;
    }
    let precision = bytes[4];
    if !(4..=16).contains(&precision) {
        return None;
    }
    let registers = &bytes[HLL_HEADER..];
    if registers.len() != 1usize << precision {
        return None;
    }
    Some(HllView {
        precision,
        registers,
    })
}

/// 空の HyperLogLog（precision は 4..=16）。
fn hyperloglog_create(precision: i64) -> Option<Vec<u8>> {
    if !(4..=16).contains(&precision) {
        return None;
    }
    let registers = 1usize << precision;
    let mut out = Vec::with_capacity(HLL_HEADER + registers);
    out.extend_from_slice(HLL_MAGIC);
    out.push(precision as u8);
    out.resize(HLL_HEADER + registers, 0);
    Some(out)
}

/// `value` を追加した新しい BLOB。
fn hyperloglog_add(sketch: &[u8], value: &[u8]) -> Option<Vec<u8>> {
    let view = hll_parse(sketch)?;
    let precision = u32::from(view.precision);
    let hash = hash64(0, value);
    let index = (hash >> (64 - precision)) as usize;
    // 残り 64-p ビットの先頭ゼロ数 + 1（レジスタの表現範囲に収める）。
    let remainder = hash << precision;
    let max_rank = 64 - precision + 1;
    let rank = if remainder == 0 {
        max_rank
    } else {
        (remainder.leading_zeros() + 1).min(max_rank)
    };
    let mut out = sketch.to_vec();
    let slot = HLL_HEADER + index;
    if u32::from(out[slot]) < rank {
        out[slot] = rank as u8;
    }
    Some(out)
}

/// 標準の HyperLogLog 推定（small range 補正と 2^64 補正込み）。
fn hyperloglog_estimate(sketch: &[u8]) -> Option<i64> {
    let view = hll_parse(sketch)?;
    let precision = u32::from(view.precision);
    let m = 1u64 << precision;
    let sum: f64 = view
        .registers
        .iter()
        .map(|&register| 2f64.powi(-i32::from(register)))
        .sum();
    let alpha = 0.7213 / (1.0 + 1.079 / m as f64);
    let mut estimate = alpha * (m as f64) * (m as f64) / sum;
    if estimate <= 2.5 * m as f64 {
        let zeros = view
            .registers
            .iter()
            .filter(|&&register| register == 0)
            .count();
        if zeros > 0 {
            estimate = (m as f64) * ((m as f64) / zeros as f64).ln();
        }
    }
    let two_pow_64 = 2f64.powi(64);
    if estimate > two_pow_64 / 30.0 {
        estimate = -two_pow_64 * (1.0 - estimate / two_pow_64).ln();
    }
    if !estimate.is_finite() {
        return None;
    }
    Some(estimate.round().max(0.0) as i64)
}

// ---------------------------------------------------------------------------
// Reservoir サンプリング
// ---------------------------------------------------------------------------

/// 決定的な乱数で `k` 個をリザーバサンプリングする。
fn reservoir_sample(values: &[serde_json::Value], k: usize, seed: u64) -> Vec<serde_json::Value> {
    let mut reservoir: Vec<serde_json::Value> = values.iter().take(k).cloned().collect();
    if k == 0 {
        return reservoir;
    }
    for (index, value) in values.iter().enumerate().skip(k) {
        let slot = (rng_u64(seed, index as u64) % (index as u64 + 1)) as usize;
        if slot < k {
            reservoir[slot] = value.clone();
        }
    }
    reservoir
}

/// [`reservoir_sample`] の JSON 文字列出力。
fn reservoir_json(values: &[serde_json::Value], k: usize, seed: u64) -> String {
    serde_json::to_string(&reservoir_sample(values, k, seed)).unwrap_or_else(|_| "[]".to_owned())
}

// ---------------------------------------------------------------------------
// MinHash
// ---------------------------------------------------------------------------

/// JSON 値を MinHash 用の安定したバイト列へ変換する。
fn element_bytes(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// 集合（重複除去済み）の MinHash 署名を `k` 個作る。
fn minhash_signature(set: &[Vec<u8>], k: usize) -> Vec<u64> {
    (0..k)
        .map(|domain| {
            set.iter()
                .map(|element| hash64(MINHASH_DOMAIN + domain as u64, element))
                .min()
                .unwrap_or(u64::MAX)
        })
        .collect()
}

/// JSON 配列 2 つを集合とみなした Jaccard 推定。
fn minhash_jaccard(a: &[serde_json::Value], b: &[serde_json::Value], k: i64) -> Option<f64> {
    if !(1..=1024).contains(&k) {
        return None;
    }
    let k = k as usize;
    let mut left: Vec<Vec<u8>> = a.iter().map(element_bytes).collect();
    let mut right: Vec<Vec<u8>> = b.iter().map(element_bytes).collect();
    left.sort();
    left.dedup();
    right.sort();
    right.dedup();
    let signature_a = minhash_signature(&left, k);
    let signature_b = minhash_signature(&right, k);
    let matches = signature_a
        .iter()
        .zip(&signature_b)
        .filter(|(x, y)| x == y)
        .count();
    Some(matches as f64 / k as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bloom_with(values: &[&[u8]], bits: i64, hashes: i64) -> Vec<u8> {
        let mut filter = bloom_create(bits, hashes).expect("valid parameters");
        for value in values {
            filter = bloom_add(&filter, value).expect("valid filter");
        }
        filter
    }

    #[test]
    fn bloom_never_misses_an_added_element() {
        let values: [&[u8]; 4] = [b"alpha", b"beta", "日本語".as_bytes(), &[0, 255, 7]];
        let filter = bloom_with(&values, 1024, 7);
        for value in values {
            assert_eq!(bloom_contains(&filter, value), Some(true));
        }
        // 長さと magic が仕様どおり。
        assert_eq!(&filter[..5], &BLOOM_MAGIC[..]);
        assert_eq!(filter.len(), BLOOM_HEADER + 1024 / 8);
    }

    #[test]
    fn bloom_union_requires_matching_parameters() {
        let a = bloom_with(&[b"a"], 256, 3);
        let b = bloom_with(&[b"b"], 256, 3);
        let union = bloom_union(&a, &b).expect("same parameters");
        assert_eq!(bloom_contains(&union, b"a"), Some(true));
        assert_eq!(bloom_contains(&union, b"b"), Some(true));
        assert_eq!(bloom_union(&a, &bloom_with(&[b"b"], 512, 3)), None);
        assert_eq!(bloom_union(&a, &bloom_with(&[b"b"], 256, 4)), None);
    }

    #[test]
    fn bloom_rejects_broken_blobs() {
        assert_eq!(bloom_contains(b"", b"x"), None);
        assert_eq!(bloom_contains(b"SQBLM", b"x"), None);
        assert_eq!(bloom_add(b"XXXXX\x01\x01\x08\x00\x00\x00", b"x"), None);
        // ビット配列が短い。
        let mut filter = bloom_create(64, 4).expect("valid");
        filter.pop();
        assert_eq!(bloom_contains(&filter, b"x"), None);
    }

    #[test]
    fn hyperloglog_estimates_within_error() {
        let mut sketch = hyperloglog_create(14).expect("valid precision");
        let distinct = 5000u64;
        for value in 0..distinct {
            sketch = hyperloglog_add(&sketch, &value.to_le_bytes()).expect("valid sketch");
        }
        let estimate = hyperloglog_estimate(&sketch).expect("valid sketch") as f64;
        let error = (estimate - distinct as f64).abs() / distinct as f64;
        assert!(error < 0.20, "estimate {estimate} error {error}");
    }

    #[test]
    fn count_min_never_underestimates() {
        let mut sketch = count_min_create(512, 5).expect("valid parameters");
        for _ in 0..10 {
            sketch = count_min_add(&sketch, b"needle", 1).expect("valid sketch");
        }
        for _ in 0..3 {
            sketch = count_min_add(&sketch, b"other", 1).expect("valid sketch");
        }
        assert!(count_min_estimate(&sketch, b"needle").expect("valid") >= 10);
        assert!(count_min_estimate(&sketch, b"other").expect("valid") >= 3);
        assert_eq!(count_min_estimate(&sketch, b"absent"), Some(0));
        // delta を増やすと推定値も同じだけ増える（衝突がなければ）。
        let bumped = count_min_add(&sketch, b"needle", 5).expect("valid");
        assert!(
            count_min_estimate(&bumped, b"needle").expect("valid")
                >= count_min_estimate(&sketch, b"needle").expect("valid") + 5
        );
    }

    #[test]
    fn minhash_identical_sets_give_one() {
        let a: Vec<serde_json::Value> = (0..20).map(serde_json::Value::from).collect();
        let b = a.clone();
        assert_eq!(minhash_jaccard(&a, &b, 64), Some(1.0));
        let disjoint: Vec<serde_json::Value> = (100..120).map(serde_json::Value::from).collect();
        let estimate = minhash_jaccard(&a, &disjoint, 64).expect("valid");
        assert!(estimate < 0.2, "disjoint estimate {estimate}");
        assert_eq!(minhash_jaccard(&a, &b, 0), None);
    }

    #[test]
    fn reservoir_is_deterministic_and_bounded() {
        let values: Vec<serde_json::Value> = (0..100).map(serde_json::Value::from).collect();
        let first = reservoir_sample(&values, 10, 42);
        let second = reservoir_sample(&values, 10, 42);
        assert_eq!(first, second);
        assert_eq!(first.len(), 10);
        assert!(first.iter().all(|value| values.contains(value)));
        assert_eq!(reservoir_sample(&values, 0, 7).len(), 0);
        assert_eq!(reservoir_sample(&values, 1000, 7).len(), 100);
    }
}
