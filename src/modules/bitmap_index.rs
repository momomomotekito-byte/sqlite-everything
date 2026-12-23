//! Roaring-style containerized bitmaps.
//!
//! A bitmap is a BLOB of sorted 16-bit keyed containers. Each container holds
//! the 65,536 bit slots of one key and is stored in the smallest of three
//! shapes, exactly like a Roaring bitmap:
//!
//! - **array**: a sorted `u16` list, used while a container has at most 4096
//!   set bits;
//! - **bitmap**: 1024 little-endian `u64` words (8 KiB), used when it is dense;
//! - **run**: `(start, end)` inclusive `u16` pairs, used when the runs compress
//!   better than either of the above.
//!
//! Serialized layout: the two bytes `B2`, then for every container
//! `key: u16 LE`, `type: u8` (0 array, 1 bitmap, 2 run), `cardinality: u32 LE`,
//! then the payload (`u16` positions, `u64` words, or `(u16 start, u16 end)`
//! pairs). Keys are strictly increasing and containers are never empty.
//!
//! Boolean operations work container by container, so two sparse bitmaps cost
//! `popcount(a) + popcount(b)` steps instead of a full word scan (array/array
//! merges) and dense ones stay word-wide. `bitmap_rank`, `bitmap_select` and
//! `bitmap_next_set` sum per-container cardinalities, so the cached auxiliary
//! index of the earlier dense version is no longer needed.
//!
//! Novelty is not claimed: array/bitmap/run containers with per-container
//! popcounts are the Roaring design (Lemire et al., 2016), and rank/select on
//! bit vectors is classic (Jacobson, 1989). What is specific here is the SQL
//! surface: every operation is a scalar function over a BLOB, with no host API
//! and no persistent state.

use crate::util::{err, flags, int, s};
use rusqlite::{functions::Context, types::Value, Result};

/// Bit positions accepted by the builders (128 Mi bits).
const MAX_BITS: u64 = 1 << 27;
/// Bits per container.
const KEY_SPAN: usize = 1 << 16;
/// `u64` words per bitmap container.
const BITMAP_WORDS: usize = KEY_SPAN / 64;
/// Largest cardinality stored as an array container.
const ARRAY_MAX: u32 = 4096;
const MAGIC: [u8; 2] = *b"B2";

/// One container: the bits of a single 16-bit key.
#[derive(Clone)]
enum Container {
    Array(Vec<u16>),
    Bitmap(Box<[u64; BITMAP_WORDS]>),
    Run(Vec<(u16, u16)>),
}

impl Container {
    /// Number of set bits.
    fn card(&self) -> u32 {
        match self {
            Container::Array(v) => v.len() as u32,
            Container::Bitmap(w) => w.iter().map(|x| x.count_ones()).sum(),
            Container::Run(r) => r.iter().map(|&(a, b)| u32::from(b - a) + 1).sum(),
        }
    }

    fn contains(&self, low: u16) -> bool {
        match self {
            Container::Array(v) => v.binary_search(&low).is_ok(),
            Container::Bitmap(w) => w[low as usize / 64] & (1u64 << (low % 64)) != 0,
            Container::Run(r) => r.iter().any(|&(a, b)| a <= low && low <= b),
        }
    }

    /// Bits at or below `low`.
    fn rank_low(&self, low: u16) -> u32 {
        match self {
            Container::Array(v) => v.partition_point(|&x| x <= low) as u32,
            Container::Bitmap(w) => {
                let word = low as usize / 64;
                let mut total: u32 = w[..word].iter().map(|x| x.count_ones()).sum();
                let rem = low % 64;
                let mask = if rem == 63 {
                    u64::MAX
                } else {
                    (1u64 << (rem + 1)) - 1
                };
                total += (w[word] & mask).count_ones();
                total
            }
            Container::Run(r) => {
                let mut total = 0u32;
                for &(a, b) in r {
                    if a > low {
                        break;
                    }
                    total += if b <= low {
                        u32::from(b - a) + 1
                    } else {
                        u32::from(low - a) + 1
                    };
                }
                total
            }
        }
    }

    /// Position of the `n`-th set bit (0-based), if any.
    fn select_low(&self, n: u32) -> Option<u16> {
        match self {
            Container::Array(v) => v.get(n as usize).copied(),
            Container::Bitmap(w) => {
                let mut left = n;
                for (i, &word) in w.iter().enumerate() {
                    let c = word.count_ones();
                    if left < c {
                        let mut x = word;
                        for _ in 0..left {
                            x &= x - 1;
                        }
                        return Some((i * 64) as u16 + x.trailing_zeros() as u16);
                    }
                    left -= c;
                }
                None
            }
            Container::Run(r) => {
                let mut left = n;
                for &(a, b) in r {
                    let len = u32::from(b - a) + 1;
                    if left < len {
                        return Some(a + left as u16);
                    }
                    left -= len;
                }
                None
            }
        }
    }

    /// First set bit strictly above `low`.
    fn next_low(&self, low: u16) -> Option<u16> {
        match self {
            Container::Array(v) => {
                let idx = v.partition_point(|&x| x <= low);
                v.get(idx).copied()
            }
            Container::Bitmap(w) => {
                let word = low as usize / 64;
                let rem = low % 64;
                let mask = if rem == 63 { 0 } else { u64::MAX << (rem + 1) };
                let x = w[word] & mask;
                if x != 0 {
                    return Some((word * 64) as u16 + x.trailing_zeros() as u16);
                }
                for (i, &word) in w.iter().enumerate().skip(word + 1) {
                    if word != 0 {
                        return Some((i * 64) as u16 + word.trailing_zeros() as u16);
                    }
                }
                None
            }
            Container::Run(r) => {
                for &(a, b) in r {
                    if b <= low {
                        continue;
                    }
                    let start = if a > low { a } else { low + 1 };
                    if start <= b {
                        return Some(start);
                    }
                }
                None
            }
        }
    }

    /// Appends "key*65536 + low" positions to `out`, separated by `|`.
    fn push_positions(&self, key: u16, first: &mut bool, out: &mut String) {
        let base = u64::from(key) * KEY_SPAN as u64;
        let mut push = |pos: u64| {
            if !*first {
                out.push('|');
            }
            *first = false;
            out.push_str(&(base + pos).to_string());
        };
        match self {
            Container::Array(v) => v.iter().for_each(|&x| push(u64::from(x))),
            Container::Bitmap(w) => {
                for (i, &word) in w.iter().enumerate() {
                    let mut x = word;
                    while x != 0 {
                        push((i * 64) as u64 + u64::from(x.trailing_zeros()));
                        x &= x - 1;
                    }
                }
            }
            Container::Run(r) => {
                for &(a, b) in r {
                    for x in a..=b {
                        push(u64::from(x));
                    }
                }
            }
        }
    }
}

/// Normalizes a container to its smallest representation.
fn normalize(c: Container) -> Option<Container> {
    let card = c.card();
    if card == 0 {
        return None;
    }
    let words: Box<[u64; BITMAP_WORDS]> = match &c {
        Container::Bitmap(w) => w.clone(),
        other => {
            let mut w = Box::new([0u64; BITMAP_WORDS]);
            match other {
                Container::Array(v) => {
                    for &x in v {
                        w[x as usize / 64] |= 1u64 << (x % 64);
                    }
                }
                Container::Run(r) => {
                    for &(a, b) in r {
                        for x in a..=b {
                            w[x as usize / 64] |= 1u64 << (x % 64);
                        }
                    }
                }
                Container::Bitmap(_) => {}
            }
            w
        }
    };
    // Runs: count them on the dense form.
    let runs = run_encoding(&words);
    let run_bytes = runs.len() * 4;
    if run_bytes < 8192 && run_bytes < card as usize * 2 {
        return Some(Container::Run(runs));
    }
    if card <= ARRAY_MAX {
        let mut v = Vec::with_capacity(card as usize);
        for (i, &word) in words.iter().enumerate() {
            let mut x = word;
            while x != 0 {
                v.push((i * 64) as u16 + x.trailing_zeros() as u16);
                x &= x - 1;
            }
        }
        Some(Container::Array(v))
    } else {
        Some(Container::Bitmap(words))
    }
}

/// Runs `(start, end)` of the dense words.
fn run_encoding(words: &[u64; BITMAP_WORDS]) -> Vec<(u16, u16)> {
    let mut runs = Vec::new();
    let mut start: Option<u16> = None;
    let mut prev: Option<u16> = None;
    for (i, &word) in words.iter().enumerate() {
        let mut x = word;
        while x != 0 {
            let bit = (i * 64) as u16 + x.trailing_zeros() as u16;
            match prev {
                Some(p) if bit == p + 1 => {}
                Some(p) => {
                    if let Some(s) = start {
                        runs.push((s, p));
                    }
                    start = Some(bit);
                }
                None => start = Some(bit),
            }
            prev = Some(bit);
            x &= x - 1;
        }
    }
    if let (Some(s), Some(p)) = (start, prev) {
        runs.push((s, p));
    }
    runs
}

fn container_words(c: &Container) -> Box<[u64; BITMAP_WORDS]> {
    match c {
        Container::Bitmap(w) => w.clone(),
        Container::Array(v) => {
            let mut w = Box::new([0u64; BITMAP_WORDS]);
            for &x in v {
                w[x as usize / 64] |= 1u64 << (x % 64);
            }
            w
        }
        Container::Run(r) => {
            let mut w = Box::new([0u64; BITMAP_WORDS]);
            for &(a, b) in r {
                for x in a..=b {
                    w[x as usize / 64] |= 1u64 << (x % 64);
                }
            }
            w
        }
    }
}

fn serialize(entries: &[(u16, Container)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    for (key, c) in entries {
        let tag: u8 = match c {
            Container::Array(_) => 0,
            Container::Bitmap(_) => 1,
            Container::Run(_) => 2,
        };
        out.extend_from_slice(&key.to_le_bytes());
        out.push(tag);
        // For run containers the count field is the number of runs; the
        // cardinality is derived from the runs when parsing.
        let count = match c {
            Container::Run(r) => r.len() as u32,
            _ => c.card(),
        };
        out.extend_from_slice(&count.to_le_bytes());
        match c {
            Container::Array(v) => v
                .iter()
                .for_each(|x| out.extend_from_slice(&x.to_le_bytes())),
            Container::Bitmap(w) => {
                // Only the non-zero prefix is stored: the tail is implied.
                let words = w.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
                out.extend_from_slice(&(words as u32).to_le_bytes());
                w[..words]
                    .iter()
                    .for_each(|x| out.extend_from_slice(&x.to_le_bytes()));
            }
            Container::Run(r) => r.iter().for_each(|(a, b)| {
                out.extend_from_slice(&a.to_le_bytes());
                out.extend_from_slice(&b.to_le_bytes());
            }),
        }
    }
    out
}

fn read_u16(bytes: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*bytes.get(i)?, *bytes.get(i + 1)?]))
}

fn read_u32(bytes: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *bytes.get(i)?,
        *bytes.get(i + 1)?,
        *bytes.get(i + 2)?,
        *bytes.get(i + 3)?,
    ]))
}

fn read_u64(bytes: &[u8], i: usize) -> Option<u64> {
    let chunk = bytes.get(i..i + 8)?;
    let mut word = [0u8; 8];
    word.copy_from_slice(chunk);
    Some(u64::from_le_bytes(word))
}

fn parse(bytes: &[u8]) -> Result<Vec<(u16, Container)>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() < 2 || bytes.get(..2) != Some(&MAGIC[..]) {
        return Err(err("invalid bitmap blob header"));
    }
    let mut i = 2usize;
    let mut out: Vec<(u16, Container)> = Vec::new();
    while i < bytes.len() {
        let key = read_u16(bytes, i).ok_or_else(|| err("truncated bitmap container"))?;
        i += 2;
        let tag = *bytes
            .get(i)
            .ok_or_else(|| err("truncated bitmap container"))?;
        i += 1;
        let card = read_u32(bytes, i).ok_or_else(|| err("truncated bitmap container"))?;
        i += 4;
        if let Some((prev, _)) = out.last() {
            if key <= *prev {
                return Err(err("bitmap container keys must be strictly increasing"));
            }
        }
        let c = match tag {
            0 => {
                let n = card as usize;
                if n > ARRAY_MAX as usize || i + n * 2 > bytes.len() {
                    return Err(err("invalid array container"));
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(read_u16(bytes, i).ok_or_else(|| err("truncated array container"))?);
                    i += 2;
                }
                if v.windows(2).any(|w| w[0] >= w[1]) {
                    return Err(err("array container must be sorted and unique"));
                }
                Container::Array(v)
            }
            1 => {
                let words =
                    read_u32(bytes, i).ok_or_else(|| err("truncated bitmap container"))? as usize;
                i += 4;
                if words > BITMAP_WORDS || i + words * 8 > bytes.len() {
                    return Err(err("truncated bitmap container"));
                }
                let mut w = Box::new([0u64; BITMAP_WORDS]);
                for slot in w.iter_mut().take(words) {
                    *slot = read_u64(bytes, i).ok_or_else(|| err("truncated bitmap container"))?;
                    i += 8;
                }
                let actual: u32 = w.iter().map(|x| x.count_ones()).sum();
                if actual != card {
                    return Err(err("bitmap container cardinality mismatch"));
                }
                Container::Bitmap(w)
            }
            2 => {
                let n = card as usize;
                if i + n * 4 > bytes.len() {
                    return Err(err("truncated run container"));
                }
                let mut r = Vec::with_capacity(n);
                let mut prev_end: Option<u16> = None;
                for _ in 0..n {
                    let a = read_u16(bytes, i).ok_or_else(|| err("truncated run"))?;
                    let b = read_u16(bytes, i + 2).ok_or_else(|| err("truncated run"))?;
                    i += 4;
                    if a > b || prev_end.is_some_and(|p| a <= p) {
                        return Err(err("invalid run container"));
                    }
                    prev_end = Some(b);
                    r.push((a, b));
                }
                Container::Run(r)
            }
            _ => return Err(err("unknown bitmap container type")),
        };
        if c.card() == 0 {
            return Err(err("empty bitmap container"));
        }
        out.push((key, c));
    }
    Ok(out)
}

fn bitmap_arg(ctx: &Context<'_>, i: usize) -> Result<Vec<(u16, Container)>> {
    let bytes = match ctx.get::<Option<Vec<u8>>>(i)? {
        Some(bytes) => bytes,
        None => return Err(err("expected a bitmap blob argument")),
    };
    parse(&bytes)
}

fn to_i64(x: u64) -> i64 {
    i64::try_from(x).unwrap_or(i64::MAX)
}

/// Parses a comma-separated list of bit positions.
fn parse_positions(text: &str) -> Result<Vec<u64>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut positions = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        let value: i64 = part
            .parse()
            .map_err(|_| err(&format!("invalid bit position: {part:?}")))?;
        if value < 0 {
            return Err(err(&format!(
                "bit positions must be non-negative, got {value}"
            )));
        }
        let value = value as u64;
        if value >= MAX_BITS {
            return Err(err(&format!(
                "bit position {value} exceeds the maximum of {}",
                MAX_BITS - 1
            )));
        }
        positions.push(value);
    }
    Ok(positions)
}

/// Builds containers from positions (any order, duplicates allowed).
fn from_positions(mut positions: Vec<u64>) -> Vec<(u16, Container)> {
    if positions.is_empty() {
        return Vec::new();
    }
    positions.sort_unstable();
    positions.dedup();
    let mut out: Vec<(u16, Container)> = Vec::new();
    let mut current: Option<(u16, Vec<u16>)> = None;
    for pos in positions {
        let key = (pos >> 16) as u16;
        let low = pos as u16;
        match &mut current {
            Some((k, v)) if *k == key => v.push(low),
            _ => {
                if let Some((k, v)) = current.take() {
                    if let Some(c) = normalize(Container::Array(v)) {
                        out.push((k, c));
                    }
                }
                current = Some((key, vec![low]));
            }
        }
    }
    if let Some((k, v)) = current {
        if let Some(c) = normalize(Container::Array(v)) {
            out.push((k, c));
        }
    }
    out
}

fn positions_to_text(entries: &[(u16, Container)]) -> String {
    let mut out = String::new();
    let mut first = true;
    for (key, c) in entries {
        c.push_positions(*key, &mut first, &mut out);
    }
    out
}

#[derive(Clone, Copy)]
enum BinOp {
    And,
    Or,
    Xor,
    AndNot,
}

fn apply_word(op: BinOp, a: u64, b: u64) -> u64 {
    match op {
        BinOp::And => a & b,
        BinOp::Or => a | b,
        BinOp::Xor => a ^ b,
        BinOp::AndNot => a & !b,
    }
}

fn op_containers(op: BinOp, a: Option<&Container>, b: Option<&Container>) -> Option<Container> {
    // Array/array keeps the sparse merge: cost popcount(a) + popcount(b).
    if let (Some(Container::Array(x)), Some(Container::Array(y))) = (a, b) {
        let mut out = Vec::with_capacity(x.len() + y.len());
        let (mut i, mut j) = (0usize, 0usize);
        while i < x.len() || j < y.len() {
            match (x.get(i), y.get(j)) {
                (Some(&p), Some(&q)) if p == q => {
                    if matches!(op, BinOp::And | BinOp::Or) {
                        out.push(p);
                    }
                    i += 1;
                    j += 1;
                }
                (Some(&p), Some(&q)) if p < q => {
                    if matches!(op, BinOp::Or | BinOp::Xor | BinOp::AndNot) {
                        out.push(p);
                    }
                    i += 1;
                }
                (_, Some(&q)) => {
                    if matches!(op, BinOp::Or | BinOp::Xor) {
                        out.push(q);
                    }
                    j += 1;
                }
                (Some(&p), None) => {
                    if matches!(op, BinOp::Or | BinOp::Xor | BinOp::AndNot) {
                        out.push(p);
                    }
                    i += 1;
                }
                (None, None) => break,
            }
        }
        return normalize(Container::Array(out));
    }
    let wa = a
        .map(container_words)
        .unwrap_or_else(|| Box::new([0u64; BITMAP_WORDS]));
    let wb = b
        .map(container_words)
        .unwrap_or_else(|| Box::new([0u64; BITMAP_WORDS]));
    let mut out = Box::new([0u64; BITMAP_WORDS]);
    for i in 0..BITMAP_WORDS {
        out[i] = apply_word(op, wa[i], wb[i]);
    }
    normalize(Container::Bitmap(out))
}

fn binary_op(ctx: &Context<'_>, op: BinOp) -> Result<Value> {
    let left = bitmap_arg(ctx, 0)?;
    let right = bitmap_arg(ctx, 1)?;
    let mut out: Vec<(u16, Container)> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() || j < right.len() {
        let (ka, kb) = (left.get(i).map(|e| e.0), right.get(j).map(|e| e.0));
        let key = match (ka, kb) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let a = if ka == Some(key) {
            i += 1;
            left.get(i - 1).map(|e| &e.1)
        } else {
            None
        };
        let b = if kb == Some(key) {
            j += 1;
            right.get(j - 1).map(|e| &e.1)
        } else {
            None
        };
        if let Some(c) = op_containers(op, a, b) {
            out.push((key, c));
        }
    }
    Ok(Value::Blob(serialize(&out)))
}

fn popcount(entries: &[(u16, Container)]) -> u64 {
    entries.iter().map(|(_, c)| u64::from(c.card())).sum()
}

fn rank(entries: &[(u16, Container)], pos: i64) -> u64 {
    if pos < 0 {
        return 0;
    }
    let key = (pos as u64 >> 16) as u16;
    let low = pos as u64 as u16;
    let mut total = 0u64;
    for (k, c) in entries {
        if *k < key {
            total += u64::from(c.card());
        } else if *k == key {
            total += u64::from(c.rank_low(low));
            break;
        } else {
            break;
        }
    }
    total
}

fn select(entries: &[(u16, Container)], n: i64) -> i64 {
    if n < 0 {
        return -1;
    }
    let mut left = n as u64;
    for (k, c) in entries {
        let card = u64::from(c.card());
        if left < card {
            return match c.select_low(u32::try_from(left).unwrap_or(u32::MAX)) {
                Some(low) => i64::from(*k) * KEY_SPAN as i64 + i64::from(low),
                None => -1,
            };
        }
        left -= card;
    }
    -1
}

fn contains(entries: &[(u16, Container)], pos: i64) -> i64 {
    if pos < 0 {
        return 0;
    }
    let key = (pos as u64 >> 16) as u16;
    let low = pos as u64 as u16;
    match entries.binary_search_by_key(&key, |e| e.0) {
        Ok(i) => i64::from(entries[i].1.contains(low)),
        Err(_) => 0,
    }
}

fn next_set(entries: &[(u16, Container)], pos: i64) -> i64 {
    // First position strictly after `pos`.
    let start = if pos < 0 { 0u64 } else { pos as u64 + 1 };
    let key = (start >> 16) as u16;
    let low = start as u16;
    for (k, c) in entries {
        if *k < key {
            continue;
        }
        // At or after `start`: within the start container honour `low`, later
        // containers start at bit 0. `next_low` is strict, so bit 0 needs
        // `select_low(0)`.
        let found = if *k == key && low != 0 {
            c.next_low(low)
        } else {
            c.select_low(0)
        };
        if let Some(found) = found {
            return i64::from(*k) * KEY_SPAN as i64 + i64::from(found);
        }
    }
    -1
}

fn range_bitmap(start: i64, end: i64) -> Result<Vec<u8>> {
    let start = start.max(0);
    if end <= start {
        return Ok(serialize(&[]));
    }
    let end = end as u64;
    let start = start as u64;
    if start >= MAX_BITS {
        return Ok(serialize(&[]));
    }
    let end = end.min(MAX_BITS);
    let mut out: Vec<(u16, Container)> = Vec::new();
    let first_key = (start >> 16) as u16;
    let last_key = ((end - 1) >> 16) as u16;
    for key in first_key..=last_key {
        let lo = if key == first_key { start as u16 } else { 0 };
        let hi = if key == last_key {
            (end - 1) as u16
        } else {
            u16::MAX
        };
        if let Some(c) = normalize(Container::Run(vec![(lo, hi)])) {
            out.push((key, c));
        }
        if key == u16::MAX {
            break;
        }
    }
    Ok(serialize(&out))
}

fn cardinality_estimate(entries: &[(u16, Container)]) -> f64 {
    let card = popcount(entries) as f64;
    let max_bit = match entries.last() {
        Some((key, c)) => match c.select_low(c.card() - 1) {
            Some(low) => u64::from(*key) * KEY_SPAN as u64 + u64::from(low),
            None => return 0.0,
        },
        None => return 0.0,
    };
    let m = ((max_bit / 32 + 1) * 32) as f64;
    let zeros = m - card;
    if zeros <= 0.0 {
        return m;
    }
    (-m * (zeros / m).ln()).clamp(0.0, m)
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("bitmap_from_list", 1, flags(), |ctx| {
        let positions = parse_positions(&s(ctx, 0)?)?;
        Ok(Value::Blob(serialize(&from_positions(positions))))
    })?;
    db.create_scalar_function("bitmap_to_list", 1, flags(), |ctx| {
        Ok(positions_to_text(&bitmap_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("bitmap_and", 2, flags(), |ctx| binary_op(ctx, BinOp::And))?;
    db.create_scalar_function("bitmap_or", 2, flags(), |ctx| binary_op(ctx, BinOp::Or))?;
    db.create_scalar_function("bitmap_xor", 2, flags(), |ctx| binary_op(ctx, BinOp::Xor))?;
    db.create_scalar_function("bitmap_andnot", 2, flags(), |ctx| {
        binary_op(ctx, BinOp::AndNot)
    })?;
    db.create_scalar_function("bitmap_popcount", 1, flags(), |ctx| {
        Ok(to_i64(popcount(&bitmap_arg(ctx, 0)?)))
    })?;
    db.create_scalar_function("bitmap_rank", 2, flags(), |ctx| {
        let entries = bitmap_arg(ctx, 0)?;
        let pos = int(ctx, 1)?;
        Ok(to_i64(rank(&entries, pos)))
    })?;
    db.create_scalar_function("bitmap_select", 2, flags(), |ctx| {
        let entries = bitmap_arg(ctx, 0)?;
        let n = int(ctx, 1)?;
        Ok(select(&entries, n))
    })?;
    db.create_scalar_function("bitmap_contains", 2, flags(), |ctx| {
        let entries = bitmap_arg(ctx, 0)?;
        let pos = int(ctx, 1)?;
        Ok(contains(&entries, pos))
    })?;
    db.create_scalar_function("bitmap_next_set", 2, flags(), |ctx| {
        let entries = bitmap_arg(ctx, 0)?;
        let pos = int(ctx, 1)?;
        Ok(next_set(&entries, pos))
    })?;
    db.create_scalar_function("bitmap_from_range", 2, flags(), |ctx| {
        let start = int(ctx, 0)?;
        let end = int(ctx, 1)?;
        range_bitmap(start, end).map(Value::Blob)
    })?;
    db.create_scalar_function("bitmap_cardinality_estimate", 1, flags(), |ctx| {
        Ok(cardinality_estimate(&bitmap_arg(ctx, 0)?))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    #[test]
    fn containers_round_trip() -> rusqlite::Result<()> {
        let conn = db()?;
        let list: String = conn.query_row(
            "select bitmap_to_list(bitmap_from_list('1,5,9'))",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(list, "1|5|9");
        let dense: i64 = conn.query_row(
            "select bitmap_popcount(bitmap_from_range(0, 100000))",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(dense, 100000);
        Ok(())
    }

    #[test]
    fn rank_select_and_next() -> rusqlite::Result<()> {
        let conn = db()?;
        let rank: i64 = conn.query_row(
            "select bitmap_rank(bitmap_from_list('1,5,9'), 5)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(rank, 2);
        let sel: i64 = conn.query_row(
            "select bitmap_select(bitmap_from_list('1,5,9'), 2)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(sel, 9);
        let next: i64 = conn.query_row(
            "select bitmap_next_set(bitmap_from_list('1,5,9'), 5)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(next, 9);
        Ok(())
    }

    #[test]
    fn runs_compress_dense_ranges() {
        let c = normalize(Container::Run(vec![(0, 1000)])).expect("non-empty");
        assert!(matches!(c, Container::Run(_)));
    }
}
