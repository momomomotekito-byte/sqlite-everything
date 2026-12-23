//! Text helpers: case conversion, slugging, padding, splitting, HTML
//! stripping, edit distances (Levenshtein / Jaro) and phonetic codes.
//!
//! Character-level work is done on Unicode scalar values (`char`), so
//! multi-byte text such as Japanese is never cut in the middle of a character.
//! Byte scans are only used where ASCII delimiters make them safe (HTML tags,
//! `LIKE` escaping, edit distances).

use crate::util::{err, flags};
use regex::Regex;
use rusqlite::{functions::Context, types::ValueRef, Connection, Result};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;

/// True when the pattern has no regex metacharacters, so plain substring
/// matching is equivalent (and much faster).
fn is_literal_pattern(p: &str) -> bool {
    !p.bytes().any(|b| {
        matches!(
            b,
            b'\\'
                | b'.'
                | b'^'
                | b'$'
                | b'*'
                | b'+'
                | b'?'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'|'
        )
    })
}

thread_local! {
    static REGEX_CACHE: RefCell<HashMap<String, Regex>> = RefCell::new(HashMap::new());
}

/// Runs `f` with a compiled regex, without cloning it.
///
/// `Regex: Clone` looks cheap but actually resets the internal lazy-DFA cache
/// pool, so every clone forces a rebuild (measured ~70x slower). Borrowing the
/// cached value and running inside the borrow avoids that entirely.
fn with_cached_regex<R>(pattern: &str, f: impl FnOnce(&Regex) -> R) -> Option<R> {
    REGEX_CACHE.with(|cache| {
        if cache.borrow().contains_key(pattern) {
            let map = cache.borrow();
            return map.get(pattern).map(f);
        }
        let re = Regex::new(pattern).ok()?;
        let mut map = cache.borrow_mut();
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(pattern.to_string(), re);
        map.get(pattern).map(f)
    })
}

/// Upper bound for a string produced by `repeat`.
const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// Upper bound for the width accepted by `pad_left` / `pad_right`.
const MAX_PAD_WIDTH: usize = 1_000_000;

// ---------------------------------------------------------------------------
// SWAR helpers: scan 8 bytes at a time with plain u64 arithmetic.
//
// This keeps the hot scans word-wide without `unsafe`, architecture-specific
// intrinsics or extra dependencies, so the same code runs on x86_64, aarch64
// and wasm32.
// ---------------------------------------------------------------------------

/// Per-byte splats used by the SWAR tricks below.
const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;

/// High bit set in every byte of `x` that is zero.
///
/// `x - 1` borrows across each zero byte and flips its high bit, `& !x` keeps
/// only bytes that were zero before and `& HI` keeps just the high bits. A
/// byte `0x01` right after a `0x00` can show a false positive, which is
/// harmless for the callers here: they only use the *lowest* set bit, and the
/// borrow that faked it started at a real zero below it.
#[inline]
fn zero_byte_mask(x: u64) -> u64 {
    x.wrapping_sub(LO) & !x & HI
}

/// Load 8 bytes at `i` as a little-endian word.
///
/// The slice pattern folds the bounds check into the match, so this cannot
/// panic; callers keep `i + 8 <= b.len()`, which lets the compiler turn it
/// into a single load.
#[inline]
fn load8(b: &[u8], i: usize) -> u64 {
    match b.get(i..i + 8) {
        Some(&[x0, x1, x2, x3, x4, x5, x6, x7]) => {
            u64::from_le_bytes([x0, x1, x2, x3, x4, x5, x6, x7])
        }
        _ => 0,
    }
}

/// First index `>= from` of `needle` in `hay`, or `None`.
///
/// 8 bytes per iteration instead of 1; the tail is a scalar scan.
fn find_byte(hay: &[u8], needle: u8, from: usize) -> Option<usize> {
    if from >= hay.len() {
        return None;
    }
    let splat = u64::from(needle) * LO;
    let mut i = from;
    while i + 8 <= hay.len() {
        let m = zero_byte_mask(load8(hay, i) ^ splat);
        if m != 0 {
            // Lowest set high bit = first matching byte of the word.
            return Some(i + ((m.trailing_zeros() as usize) >> 3));
        }
        i += 8;
    }
    hay.get(i..)
        .and_then(|tail| tail.iter().position(|&b| b == needle).map(|p| i + p))
}

/// First index `>= from` whose byte is `a`, `b` or `c`, together with it.
fn find_any3(hay: &[u8], a: u8, b: u8, c: u8, from: usize) -> Option<(usize, u8)> {
    if from >= hay.len() {
        return None;
    }
    let (sa, sb, sc) = (u64::from(a) * LO, u64::from(b) * LO, u64::from(c) * LO);
    let mut i = from;
    while i + 8 <= hay.len() {
        let w = load8(hay, i);
        // One mask per needle, OR-ed together: the lowest set bit of the
        // union is still a true match of at least one needle, because a
        // false positive always sits above a real zero of the same needle.
        let m = zero_byte_mask(w ^ sa) | zero_byte_mask(w ^ sb) | zero_byte_mask(w ^ sc);
        if m != 0 {
            let pos = i + ((m.trailing_zeros() as usize) >> 3);
            return hay.get(pos).map(|&x| (pos, x));
        }
        i += 8;
    }
    hay.get(i..).and_then(|tail| {
        tail.iter()
            .position(|&x| x == a || x == b || x == c)
            .map(|p| (i + p, tail[p]))
    })
}

/// Number of occurrences of `needle` in `hay`, 8 bytes per step.
///
/// Unlike [`zero_byte_mask`] this mask is exact: per byte `t = (x & 0x7f) +
/// 0x7f` cannot carry out of the byte, and `!(t | x | 0x7f)` has the high bit
/// set exactly when `x == 0` (a `0x01` after a `0x00` no longer fakes a hit).
fn count_byte(hay: &[u8], needle: u8) -> usize {
    const SEVEN: u64 = 0x7F7F_7F7F_7F7F_7F7F;
    let splat = u64::from(needle) * LO;
    let mut i = 0usize;
    let mut count = 0usize;
    while i + 8 <= hay.len() {
        let x = load8(hay, i) ^ splat;
        let t = (x & !HI).wrapping_add(SEVEN);
        count += (!(t | x | SEVEN) & HI).count_ones() as usize;
        i += 8;
    }
    count + hay[i..].iter().filter(|&&b| b == needle).count()
}

// ---------------------------------------------------------------------------
// AVX2 helpers: x86 / x86_64 only, picked at run time.
//
// Why these can be faster than the SWAR code above: one 32-byte compare
// covers four SWAR words, and `movemask` packs the per-byte result into a
// single u32 whose lowest set bit is the first hit - no per-byte unpacking
// at all. Every entry point is guarded by `is_x86_feature_detected!("avx2")`
// and the SWAR/scalar code stays as the fallback; on wasm32 and aarch64 this
// module is not compiled at all.
// ---------------------------------------------------------------------------

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx2 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    /// Number of ASCII bytes at the start of `bytes[from..]`.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ascii_run_len(bytes: &[u8], from: usize) -> usize {
        let mut i = from;
        while i + 32 <= bytes.len() {
            // SAFETY: i + 32 <= bytes.len().
            let v = _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>());
            // movemask keeps the high bit of every byte; non-ASCII UTF-8
            // bytes are all >= 0x80, so the first set bit ends the run.
            let m = _mm256_movemask_epi8(v) as u32;
            if m != 0 {
                return i - from + m.trailing_zeros() as usize;
            }
            i += 32;
        }
        i - from + super::ascii_run_len_scalar(&bytes[i..])
    }

    /// Lowercase ASCII `A`-`Z` in place, 32 bytes per step.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ascii_lowercase(bytes: &mut [u8]) {
        let lo = _mm256_set1_epi8((b'A' - 1) as i8);
        let hi = _mm256_set1_epi8((b'Z' + 1) as i8);
        let case_bit = _mm256_set1_epi8(0x20);
        let mut i = 0usize;
        while i + 32 <= bytes.len() {
            // SAFETY: i + 32 <= bytes.len(), so load and store stay in bounds.
            let p = bytes.as_mut_ptr().add(i);
            let v = _mm256_loadu_si256(p.cast::<__m256i>());
            // (v > 'A'-1) & (v < 'Z'+1), i.e. 'A'..='Z'. Signed compares are
            // exact here: the range is 0x41..=0x5A and every byte >= 0x80 is
            // negative as i8, so it can never fall inside it.
            let upper = _mm256_and_si256(_mm256_cmpgt_epi8(v, lo), _mm256_cmpgt_epi8(hi, v));
            let out = _mm256_or_si256(v, _mm256_and_si256(upper, case_bit));
            _mm256_storeu_si256(p.cast::<__m256i>(), out);
            i += 32;
        }
        for byte in &mut bytes[i..] {
            *byte = byte.to_ascii_lowercase();
        }
    }

    /// [`escape_like`] with AVX2 scans, the whole string in one call.
    ///
    /// Both passes (count specials, then copy runs) scan 32 bytes at a time.
    /// Running the whole operation under one `target_feature` call is what
    /// makes it fast: dispatching per match costs more than the scan saves
    /// once the specials are dense.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn escape_like(s: &str) -> String {
        let bytes = s.as_bytes();
        let n = bytes.len();
        let (sa, sb, sc) = (
            _mm256_set1_epi8(b'\\' as i8),
            _mm256_set1_epi8(b'%' as i8),
            _mm256_set1_epi8(b'_' as i8),
        );
        let mut specials = 0usize;
        let mut i = 0usize;
        while i + 32 <= n {
            // SAFETY: i + 32 <= n.
            let v = _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>());
            let eq = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v, sa), _mm256_cmpeq_epi8(v, sb)),
                _mm256_cmpeq_epi8(v, sc),
            );
            specials += (_mm256_movemask_epi8(eq) as u32).count_ones() as usize;
            i += 32;
        }
        specials += bytes[i..]
            .iter()
            .filter(|&&x| x == b'\\' || x == b'%' || x == b'_')
            .count();
        let mut out = String::with_capacity(n + specials);
        let mut last = 0usize;
        let mut i = 0usize;
        while i + 32 <= n {
            // SAFETY: i + 32 <= n.
            let v = _mm256_loadu_si256(bytes.as_ptr().add(i).cast::<__m256i>());
            let eq = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v, sa), _mm256_cmpeq_epi8(v, sb)),
                _mm256_cmpeq_epi8(v, sc),
            );
            let mut m = _mm256_movemask_epi8(eq) as u32;
            // Specials are ASCII, so every `pos` is a char boundary and
            // `last` always follows one.
            while m != 0 {
                let pos = i + m.trailing_zeros() as usize;
                m &= m - 1; // clear the lowest set bit
                out.push_str(&s[last..pos]);
                out.push('\\');
                out.push(bytes[pos] as char);
                last = pos + 1;
            }
            i += 32;
        }
        // Tail (< 32 bytes): reuse the SWAR scanner.
        let mut p = i;
        while let Some((pos, c)) = super::find_any3(bytes, b'\\', b'%', b'_', p) {
            out.push_str(&s[last..pos]);
            out.push('\\');
            out.push(c as char);
            last = pos + 1;
            p = pos + 1;
        }
        out.push_str(&s[last..]);
        out
    }

    /// Byte length of the common prefix, rounded down to a char boundary.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn common_prefix_len(a: &str, b: &str) -> usize {
        let (ab, bb) = (a.as_bytes(), b.as_bytes());
        let max = ab.len().min(bb.len());
        let zero = _mm256_setzero_si256();
        let mut i = 0usize;
        while i + 32 <= max {
            // SAFETY: i + 32 <= max <= both lengths, so both loads are in bounds.
            let x = _mm256_xor_si256(
                _mm256_loadu_si256(ab.as_ptr().add(i).cast::<__m256i>()),
                _mm256_loadu_si256(bb.as_ptr().add(i).cast::<__m256i>()),
            );
            // 1 bit per equal byte; a 0 bit is the first difference.
            let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, zero)) as u32;
            if m != u32::MAX {
                i += (!m).trailing_zeros() as usize;
                // No char can straddle a differing byte, so rounding down to
                // a boundary of `a` keeps both slices valid.
                while i > 0 && !a.is_char_boundary(i) {
                    i -= 1;
                }
                return i;
            }
            i += 32;
        }
        // Tail: byte-wise, then the same boundary rounding as the SWAR path.
        while i < max && ab[i] == bb[i] {
            i += 1;
        }
        while i > 0 && !a.is_char_boundary(i) {
            i -= 1;
        }
        i
    }

    /// Byte length of the common suffix, rounded down to char boundaries.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn common_suffix_len(a: &str, b: &str) -> usize {
        let (ab, bb) = (a.as_bytes(), b.as_bytes());
        let max = ab.len().min(bb.len());
        let zero = _mm256_setzero_si256();
        let mut i = 0usize;
        while i + 32 <= max {
            // SAFETY: the window [len - i - 32, len - i) is inside both slices.
            let x = _mm256_xor_si256(
                _mm256_loadu_si256(ab.as_ptr().add(ab.len() - i - 32).cast::<__m256i>()),
                _mm256_loadu_si256(bb.as_ptr().add(bb.len() - i - 32).cast::<__m256i>()),
            );
            let m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(x, zero)) as u32;
            if m != u32::MAX {
                // Bytes after the highest differing one already match.
                i += (!m).leading_zeros() as usize;
                while i > 0
                    && (!a.is_char_boundary(a.len() - i) || !b.is_char_boundary(b.len() - i))
                {
                    i -= 1;
                }
                return i;
            }
            i += 32;
        }
        while i < max && ab[ab.len() - 1 - i] == bb[bb.len() - 1 - i] {
            i += 1;
        }
        while i > 0 && (!a.is_char_boundary(a.len() - i) || !b.is_char_boundary(b.len() - i)) {
            i -= 1;
        }
        i
    }

    /// Inclusive prefix minimum across the 8 i32 lanes (Hillis-Steele scan).
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn prefix_min8(v: __m256i) -> __m256i {
        // Lane shifts by 1, 2 then 4. `permutevar8x32` shifts across the
        // whole vector, including the 128-bit lane boundary that
        // `slli_si256` cannot cross.
        let idx1 = _mm256_setr_epi32(0, 0, 1, 2, 3, 4, 5, 6);
        let idx2 = _mm256_setr_epi32(0, 0, 0, 1, 2, 3, 4, 5);
        let idx4 = _mm256_setr_epi32(0, 0, 0, 0, 0, 1, 2, 3);
        let p1 = _mm256_min_epi32(v, _mm256_permutevar8x32_epi32(v, idx1));
        let p2 = _mm256_min_epi32(p1, _mm256_permutevar8x32_epi32(p1, idx2));
        _mm256_min_epi32(p2, _mm256_permutevar8x32_epi32(p2, idx4))
    }

    /// Smallest of the 8 i32 lanes.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn hmin8(v: __m256i) -> i32 {
        // Fold the two 128-bit halves, then reduce 4 lanes pairwise.
        let x = _mm_min_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
        let y = _mm_min_epi32(x, _mm_shuffle_epi32::<0xB1>(x));
        let z = _mm_min_epi32(y, _mm_shuffle_epi32::<0x4E>(y));
        _mm_cvtsi128_si32(z)
    }

    /// Levenshtein distance, 8 DP cells per AVX2 step.
    ///
    /// For one row, `base[j] = min(prev[j] + 1, prev[j-1] + cost_j)` is
    /// elementwise, and `cur[j] = min(base[j], cur[j-1] + 1)` unrolls to
    /// `cur[j] = j + min_{k<=j}(base[k] - k)`: a prefix minimum that a
    /// 3-step vector scan computes for 8 cells at once. That removes the
    /// serial `cur[j-1]` dependency which keeps the scalar loop at one
    /// cell per iteration.
    ///
    /// # Safety
    /// The caller must have checked `is_x86_feature_detected!("avx2")` and
    /// kept both lengths below `i32::MAX / 2`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn lev_dp(a: &[u8], b: &[u8], max: usize) -> usize {
        let too_far = max.saturating_add(1);
        // |len(a) - len(b)| is a lower bound on the distance.
        if a.len().abs_diff(b.len()) > max {
            return too_far;
        }
        // Same orientation as the scalar DP: rows over the longer string,
        // columns over the shorter one.
        let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
        let m = b.len();
        // One vector of slack so every 8-lane access at j <= m is in bounds.
        let padded = m + 8;
        let inf = i32::MAX / 4;
        let mut prev = vec![inf; padded];
        let mut cur = vec![inf; padded];
        for (j, p) in prev.iter_mut().take(m + 1).enumerate() {
            *p = j as i32;
        }
        let lane = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
        let ones = _mm256_set1_epi32(1);
        let bounded = max != usize::MAX;
        let max_i32 = max.min(i32::MAX as usize) as i32;
        for i in 1..=a.len() {
            cur[0] = i as i32;
            let ai = _mm256_set1_epi32(i32::from(a[i - 1]));
            // Prefix minimum of (base[k] - k) so far; base[0] - 0 = cur[0].
            let mut carry = cur[0];
            let mut row_min = _mm256_set1_epi32(cur[0]);
            let mut j = 1usize;
            while j <= m {
                // SAFETY: the buffers are `m + 8` long and j <= m, so the
                // windows [j-1, j+7) and [j, j+8) stay inside them.
                let up = _mm256_add_epi32(
                    _mm256_loadu_si256(prev.as_ptr().add(j).cast::<__m256i>()),
                    ones,
                );
                let diag_prev = _mm256_loadu_si256(prev.as_ptr().add(j - 1).cast::<__m256i>());
                // b[j-1..] as 8 i32 lanes. The full 16-byte load is only safe
                // when it fits, otherwise copy the remainder into a padded
                // buffer: padding lanes can only create padding cells, and a
                // padding cell is never smaller than the last real one.
                let bv = if j - 1 + 16 <= m {
                    _mm256_cvtepu8_epi32(_mm_loadu_si128(b.as_ptr().add(j - 1).cast::<__m128i>()))
                } else {
                    let mut tail = [0u8; 16];
                    let n = m - (j - 1);
                    tail[..n].copy_from_slice(&b[j - 1..m]);
                    _mm256_cvtepu8_epi32(_mm_loadu_si128(tail.as_ptr().cast::<__m128i>()))
                };
                let cost = _mm256_andnot_si256(_mm256_cmpeq_epi32(bv, ai), ones);
                let base = _mm256_min_epi32(up, _mm256_add_epi32(diag_prev, cost));
                let jv = _mm256_add_epi32(_mm256_set1_epi32(j as i32), lane);
                let local = prefix_min8(_mm256_sub_epi32(base, jv));
                let p = _mm256_min_epi32(local, _mm256_set1_epi32(carry));
                // The next block's floor only needs the running minimum: the
                // prefix minimum ends in the block's smallest lane, so
                // `carry.min(last)` equals the last lane of `p`. Keeping the
                // broadcast+min out of this chain (the extract feeds only the
                // next min) cuts the serial latency per block from ~16 cycles
                // to ~2.
                carry = carry.min(_mm256_extract_epi32::<7>(local));
                let cv = _mm256_add_epi32(p, jv);
                // SAFETY: j + 8 <= m + 8 = padded.
                _mm256_storeu_si256(cur.as_mut_ptr().add(j).cast::<__m256i>(), cv);
                row_min = _mm256_min_epi32(row_min, cv);
                j += 8;
            }
            // Keep the padding cells at INF: prefix minima only flow left to
            // right, so padding can never lower a real cell or the row min.
            for p in cur.iter_mut().skip(m + 1) {
                *p = inf;
            }
            if bounded && hmin8(row_min) > max_i32 {
                return too_far;
            }
            std::mem::swap(&mut prev, &mut cur);
        }
        // Non-negative by construction (a distance).
        prev[m] as usize
    }
}

/// Number of ASCII bytes at the start of `bytes[from..]`.
fn ascii_run_len(bytes: &[u8], from: usize) -> usize {
    if from >= bytes.len() {
        return 0;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if bytes.len() - from >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: the check above guarantees AVX2 support at run time.
            return unsafe { avx2::ascii_run_len(bytes, from) };
        }
    }
    ascii_run_len_scalar(&bytes[from..])
}

/// Scalar fallback of [`ascii_run_len`] on a slice starting at the position.
fn ascii_run_len_scalar(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .position(|&b| !b.is_ascii())
        .unwrap_or(bytes.len())
}

/// Lowercase ASCII letters in place: AVX2 when available, std otherwise.
fn ascii_lowercase(s: &mut str) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if s.len() >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was just checked, and the helper only
            // rewrites 'A'..='Z' to 'a'..='z'. In valid UTF-8 those bytes are
            // always standalone ASCII characters, so validity is preserved.
            unsafe { avx2::ascii_lowercase(s.as_bytes_mut()) };
            return;
        }
    }
    s.make_ascii_lowercase();
}

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("slugify", 1, flags(), |ctx| Ok(slugify(&text_arg(ctx, 0)?)))?;
    db.create_scalar_function("normalize_ws", 1, flags(), |ctx| {
        Ok(normalize_ws(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("title_case", 1, flags(), |ctx| {
        Ok(title_case(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("camel_case", 1, flags(), |ctx| {
        Ok(camel_case(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("snake_case", 1, flags(), |ctx| {
        Ok(snake_case(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("word_count", 1, flags(), |ctx| {
        let count = text_arg(ctx, 0)?.split_whitespace().count();
        Ok(i64::try_from(count).unwrap_or(i64::MAX))
    })?;
    db.create_scalar_function("reverse", 1, flags(), |ctx| Ok(reverse(&text_arg(ctx, 0)?)))?;
    db.create_scalar_function("truncate", 2, flags(), |ctx| {
        let n = int_arg(ctx, 1)?;
        Ok(truncate(&text_arg(ctx, 0)?, count_to_usize(n)))
    })?;
    db.create_scalar_function("strip_html", 1, flags(), |ctx| {
        Ok(strip_html(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("split_part", 3, flags(), |ctx| {
        Ok(split_part(
            &text_arg(ctx, 0)?,
            &text_arg(ctx, 1)?,
            int_arg(ctx, 2)?,
        ))
    })?;
    db.create_scalar_function("repeat", 2, flags(), |ctx| {
        repeat_checked(&text_arg(ctx, 0)?, int_arg(ctx, 1)?)
    })?;
    db.create_scalar_function("pad_left", 3, flags(), |ctx| {
        Ok(pad_left(
            &text_arg(ctx, 0)?,
            count_to_usize(int_arg(ctx, 1)?),
            &text_arg(ctx, 2)?,
        ))
    })?;
    db.create_scalar_function("pad_right", 3, flags(), |ctx| {
        Ok(pad_right(
            &text_arg(ctx, 0)?,
            count_to_usize(int_arg(ctx, 1)?),
            &text_arg(ctx, 2)?,
        ))
    })?;
    db.create_scalar_function("levenshtein", 2, flags(), |ctx| {
        Ok(levenshtein(&text_arg(ctx, 0)?, &text_arg(ctx, 1)?) as i64)
    })?;
    // Same name with a third argument: bounded distance. Returns max + 1 when
    // the real distance exceeds max, so callers can cheaply test "close enough".
    db.create_scalar_function("levenshtein", 3, flags(), |ctx| {
        let max = count_to_usize(int_arg(ctx, 2)?);
        let d = levenshtein_bounded(&text_arg(ctx, 0)?, &text_arg(ctx, 1)?, max);
        Ok(i64::try_from(d).unwrap_or(i64::MAX))
    })?;
    db.create_scalar_function("jaro", 2, flags(), |ctx| {
        Ok(jaro(&text_arg(ctx, 0)?, &text_arg(ctx, 1)?))
    })?;
    db.create_scalar_function("similarity", 2, flags(), |ctx| {
        let a = text_arg(ctx, 0)?;
        let b = text_arg(ctx, 1)?;
        let d = levenshtein(&a, &b) as f64;
        let m = a.chars().count().max(b.chars().count()) as f64;
        Ok(if m == 0.0 { 1.0 } else { 1.0 - d / m })
    })?;
    db.create_scalar_function("soundex", 1, flags(), |ctx| Ok(soundex(&text_arg(ctx, 0)?)))?;
    db.create_scalar_function("unaccent", 1, flags(), |ctx| {
        Ok(unaccent(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("casefold", 1, flags(), |ctx| {
        Ok(casefold(&text_arg(ctx, 0)?))
    })?;
    db.create_scalar_function("starts_with_ci", 2, flags(), |ctx| {
        Ok(starts_with_ci(&text_arg(ctx, 0)?, &text_arg(ctx, 1)?) as i64)
    })?;
    db.create_scalar_function("ends_with_ci", 2, flags(), |ctx| {
        Ok(ends_with_ci(&text_arg(ctx, 0)?, &text_arg(ctx, 1)?) as i64)
    })?;
    db.create_scalar_function("escape_like", 1, flags(), |ctx| {
        Ok(escape_like(&text_arg(ctx, 0)?))
    })?;

    // regex family
    db.create_scalar_function("regexp", 2, flags(), |ctx| {
        let pattern = text_arg(ctx, 0)?;
        let text = text_arg(ctx, 1)?;
        if is_literal_pattern(&pattern) {
            return Ok(text.contains(&*pattern));
        }
        Ok(with_cached_regex(&pattern, |r| r.is_match(&text)).unwrap_or(false))
    })?;
    db.create_scalar_function("regex_match", 2, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        let pattern = text_arg(ctx, 1)?;
        if is_literal_pattern(&pattern) {
            return Ok(text.contains(&*pattern));
        }
        Ok(with_cached_regex(&pattern, |r| r.is_match(&text)).unwrap_or(false))
    })?;
    db.create_scalar_function("regex_extract", 2, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        let pattern = text_arg(ctx, 1)?;
        if is_literal_pattern(&pattern) {
            return Ok(if text.contains(&*pattern) {
                Some(pattern.into_owned())
            } else {
                None
            });
        }
        Ok(with_cached_regex(&pattern, |r| {
            r.captures(&text).map(|c| {
                c.get(1)
                    .or_else(|| c.get(0))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default()
            })
        })
        .flatten())
    })?;
    db.create_scalar_function("regex_replace", 3, flags(), |ctx| {
        let text = text_arg(ctx, 0)?;
        let pattern = text_arg(ctx, 1)?;
        let repl = text_arg(ctx, 2)?;
        if is_literal_pattern(&pattern) {
            return Ok(text.replace(&*pattern, &*repl));
        }
        Ok(
            with_cached_regex(&pattern, |r| r.replace_all(&text, &*repl).to_string())
                .unwrap_or_else(|| text.into_owned()),
        )
    })?;
    Ok(())
}

/// Numeric argument that accepts both INTEGER and REAL, truncated toward zero.
///
/// SQLite expressions often produce REAL even when the value is a count
/// (`10 / 3.0`), so a plain `i64` read would reject perfectly reasonable input.
fn int_arg(ctx: &Context<'_>, i: usize) -> Result<i64> {
    // INTEGER fast path measured at 1.01x for split_part (below the 1.3x
    // adoption bar), so it is not kept; the f64 path stays the only one.
    let v = ctx
        .get::<Option<f64>>(i)?
        .ok_or_else(|| err("expected a numeric argument"))?;
    if !v.is_finite() {
        return Err(err("expected a finite numeric argument"));
    }
    Ok(v.trunc().clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

/// Read argument `i` as text.
///
/// TEXT is borrowed straight from SQLite instead of being copied into a fresh
/// `String` on every call, BLOB bytes are decoded as UTF-8 (invalid sequences
/// become U+FFFD) and INTEGER values are rendered in decimal - the same
/// coercions SQLite applies when a value is used where text is expected.
/// NULL stays a required-argument error, as documented for this family.
fn text_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Result<Cow<'a, str>> {
    match ctx.get_raw(i) {
        ValueRef::Text(t) => Ok(match std::str::from_utf8(t) {
            Ok(s) => Cow::Borrowed(s),
            // Invalid UTF-8 keeps the lossy semantics of the old copy.
            Err(_) => Cow::Owned(String::from_utf8_lossy(t).into_owned()),
        }),
        ValueRef::Blob(t) => Ok(String::from_utf8_lossy(t)),
        ValueRef::Integer(n) => Ok(Cow::Owned(n.to_string())),
        ValueRef::Null | ValueRef::Real(_) => Err(err("expected a text argument")),
    }
}

/// Saturating conversion of a (possibly negative) count to `usize`.
fn count_to_usize(n: i64) -> usize {
    usize::try_from(n.max(0)).unwrap_or(usize::MAX)
}

/// Turn text into a URL slug: lowercase, every run of non-alphanumeric
/// characters becomes a single `-`, and leading/trailing dashes are dropped.
///
/// Unicode letters and digits are kept, so non-Latin scripts stay readable
/// (`"Café au lait"` -> `"café-au-lait"`). Combining marks count as
/// separators; run [`unaccent`] first when ASCII output is wanted.
pub fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_dash = false;
    for c in s.chars() {
        // Fast path: ASCII avoids the Unicode lookup tables and lowercases 1:1.
        if c.is_ascii() {
            if c.is_ascii_alphanumeric() {
                if pending_dash && !out.is_empty() {
                    out.push('-');
                }
                pending_dash = false;
                out.push(c.to_ascii_lowercase());
            } else if !out.is_empty() {
                pending_dash = true;
            }
        } else if c.is_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.extend(c.to_lowercase());
        } else if !out.is_empty() {
            pending_dash = true;
        }
    }
    out
}

/// Collapse every run of whitespace into one space and trim both ends.
pub fn normalize_ws(s: &str) -> String {
    // Single pass into the result instead of collecting a Vec of words first.
    let mut out = String::with_capacity(s.len());
    let mut first = true;
    for word in s.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;
        out.push_str(word);
    }
    out
}

/// Uppercase the first letter of every word while keeping all other
/// characters and the original whitespace untouched.
pub fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_ascii() {
            // ASCII has no multi-char case mappings, so this is exact.
            if c.is_ascii_whitespace() {
                out.push(c);
                at_word_start = true;
            } else if at_word_start && c.is_ascii_alphanumeric() {
                out.push(c.to_ascii_uppercase());
                at_word_start = false;
            } else {
                out.push(c);
            }
        } else if c.is_whitespace() {
            out.push(c);
            at_word_start = true;
        } else if at_word_start && c.is_alphanumeric() {
            out.extend(c.to_uppercase());
            at_word_start = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Words of `s`: maximal runs of alphanumeric characters.
fn word_iter(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

/// Push `w` lowercased into `out`; with `upper_first` the first character is
/// uppercased *after* lowercasing, matching the original `words()` pipeline
/// for characters whose case mapping expands (`İ`).
fn push_lower_word(out: &mut String, w: &str, upper_first: bool) {
    if w.is_ascii() {
        let start = out.len();
        out.push_str(w);
        // Lowercase the freshly copied word in place: one memcpy plus the
        // AVX2/byte lowercase instead of one push per byte.
        ascii_lowercase(&mut out[start..]);
        if upper_first {
            // SAFETY: `w` is ASCII, so the byte at `start` (if any) is ASCII
            // and uppercasing it keeps the string valid UTF-8.
            if let Some(b) = unsafe { out.as_mut_vec() }.get_mut(start) {
                *b = b.to_ascii_uppercase();
            }
        }
        return;
    }
    let lower = w.to_lowercase();
    let mut it = lower.chars();
    if let Some(f) = it.next() {
        if upper_first {
            out.extend(f.to_uppercase());
        } else {
            out.push(f);
        }
        out.push_str(it.as_str());
    }
}

/// `"hello world"` -> `"helloWorld"`.
pub fn camel_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, w) in word_iter(s).enumerate() {
        push_lower_word(&mut out, w, i > 0);
    }
    out
}

/// `"Hello, World!"` -> `"hello_world"`.
pub fn snake_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, w) in word_iter(s).enumerate() {
        if i > 0 {
            out.push('_');
        }
        push_lower_word(&mut out, w, false);
    }
    out
}

/// Reverse the order of Unicode scalar values.
///
/// Combining marks and emoji sequences may be split apart; the `unicode`
/// module's `reverse_graphemes` is grapheme-safe.
pub fn reverse(s: &str) -> String {
    // Reserve the input size up front: `collect()` from `Rev<Chars>` cannot
    // know the length, so it would grow the buffer several times.
    let mut out = String::with_capacity(s.len());
    if s.is_ascii() {
        // ASCII is one byte per char: copy once and reverse the bytes in
        // place instead of decoding and pushing every byte as a char.
        // Measured ~4x on a 344-byte input; below ~24 bytes both are equal.
        // `is_ascii` bails out at the first non-ASCII byte, so mixed text
        // pays almost nothing for the check.
        out.push_str(s);
        // SAFETY: the buffer holds ASCII only, and reversing ASCII bytes
        // yields ASCII, which is valid UTF-8.
        unsafe { out.as_mut_vec().reverse() };
    } else {
        out.extend(s.chars().rev());
    }
    out
}

/// Byte offset of char #`n` (0-based), or `None` when there are fewer.
///
/// UTF-8 has exactly one lead byte per character and continuation bytes are
/// exactly the bytes with `b & 0xC0 == 0x80`, so characters are counted 8
/// bytes per step with SWAR and only the wanted word is scanned byte-wise.
fn char_offset(bytes: &[u8], n: usize) -> Option<usize> {
    let mut i = 0usize;
    let mut count = 0usize;
    while i + 8 <= bytes.len() {
        let w = load8(bytes, i);
        // In `t` a continuation byte becomes 0x00 and every other byte is one
        // of 0x40/0x80/0xC0/0xE0/0xF0 - never the 0x01 that makes
        // `zero_byte_mask` report a false positive - so the popcount is exact.
        let t = (w & 0xC0C0_C0C0_C0C0_C0C0) ^ 0x8080_8080_8080_8080;
        let chars = 8 - zero_byte_mask(t).count_ones() as usize;
        if count + chars > n {
            // The wanted character starts inside this word.
            for j in 0..8 {
                if bytes[i + j] & 0xC0 != 0x80 {
                    if count == n {
                        return Some(i + j);
                    }
                    count += 1;
                }
            }
        }
        count += chars;
        i += 8;
    }
    for (j, &b) in bytes[i..].iter().enumerate() {
        if b & 0xC0 != 0x80 {
            if count == n {
                return Some(i + j);
            }
            count += 1;
        }
    }
    None
}

/// Keep at most `n` characters (Unicode scalar values).
pub fn truncate(s: &str, n: usize) -> String {
    // Nothing to drop: the char count never exceeds the byte length, so
    // `n >= s.len()` keeps the whole string without any scan.
    if n >= s.len() {
        return s.to_string();
    }
    // ASCII fast path: the first `n` bytes are `n` characters, so the whole
    // char-by-char walk collapses into one word-wide is_ascii check.
    match s.as_bytes().get(..n) {
        Some(prefix) if prefix.is_ascii() => return s[..n].to_string(),
        _ => {}
    }
    // Mixed/non-ASCII: find the byte offset of the first dropped character
    // without decoding it, then copy the kept prefix in one go.
    match char_offset(s.as_bytes(), n) {
        Some(end) => s[..end].to_string(),
        None => s.to_string(),
    }
}

fn repeat_checked(s: &str, n: i64) -> Result<String> {
    if n <= 0 || s.is_empty() {
        return Ok(String::new());
    }
    let n = n as usize;
    let total = s.len().checked_mul(n).unwrap_or(usize::MAX);
    if total > MAX_TEXT_BYTES {
        return Err(err("repeat result would be too large"));
    }
    // A single ASCII byte is one memset. Measured across 16 B..1 MiB it beats
    // doubling at every size (1.2-1.5x in the 100 B..4 KiB range); above
    // MEMSET_MAX the page-fault cost of touching the fresh buffer makes
    // doubling (which writes the same pages but reads cached ones) win.
    if s.len() == 1 {
        let b = s.as_bytes()[0];
        if b.is_ascii() && total <= MEMSET_MAX {
            // SAFETY: the repeated byte is ASCII, hence valid UTF-8.
            return Ok(unsafe { String::from_utf8_unchecked(vec![b; total]) });
        }
    }
    // A stack-buffer fill for small results was implemented and measured:
    // 0.999x A/B [0.99, 1.01], no gain over doubling, so it was removed.
    // Any pattern (single char or not): chunk doubling. Every output byte is
    // written once, and the source is the already-written prefix, so it stays
    // in cache - the same lower bound as std's repeat, with no rescan of the
    // pattern.
    Ok(repeat_doubling(s, total))
}

/// Upper bound for the memset path of [`repeat_checked`].
const MEMSET_MAX: usize = 1 << 20;

/// Repeat `s` until the result is `total` bytes long by doubling the prefix.
fn repeat_doubling(s: &str, total: usize) -> String {
    let mut out = String::with_capacity(total);
    out.push_str(s);
    while out.len() < total {
        let have = out.len();
        let take = have.min(total - have);
        // SAFETY: `out` holds whole copies of `s`, so `have` and
        // `total - have` are multiples of `s.len()`: `take` ends on a char
        // boundary and the copied bytes are valid UTF-8.
        let v = unsafe { out.as_mut_vec() };
        v.extend_from_within(..take);
    }
    out
}

/// Remove HTML/XML tags while keeping the text content.
///
/// Comments are dropped, CDATA sections keep their content, `>` inside a
/// quoted attribute does not close a tag, nested tags are all removed, and a
/// `<` that does not start markup (`a < b`, `5 <3`) is left as literal text.
pub fn strip_html(s: &str) -> String {
    // Byte scanner: every markup byte is ASCII and UTF-8 continuation bytes
    // are never ASCII, so text can be copied as whole byte ranges. The old
    // version built a Vec<char> of the whole input (4x memory, one pass per
    // char); here plain text is a single memcpy and tags are skipped by index.
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n);
    let mut i = 0usize; // scan position; may sit inside a multi-byte char
    let mut text_start = 0usize; // start of the pending text run (a boundary)
    while i < n {
        // Jump to the next '<' 8 bytes at a time instead of 1: everything
        // skipped is text and is copied later as one memcpy run. '<' is ASCII,
        // so the hit is always on a char boundary even though `i` may not be.
        i = match find_byte(bytes, b'<', i) {
            Some(p) => p,
            None => break,
        };
        // Only treat '<' as markup when it plausibly opens a tag.
        let starts_tag = matches!(
            bytes.get(i + 1),
            Some(&c) if c.is_ascii_alphabetic() || c == b'/' || c == b'!' || c == b'?'
        );
        if !starts_tag {
            i += 1; // stays part of the pending text run
            continue;
        }
        if text_start < i {
            out.push_str(&s[text_start..i]);
        }
        if bytes[i..].starts_with(b"<!--") {
            // Comment: drop everything up to "-->" (or the end of input).
            i += 4;
            match s[i..].find("-->") {
                Some(p) => i += p + 3,
                None => i = n,
            }
        } else if bytes[i..].starts_with(b"<![CDATA[") {
            // CDATA: the wrapper is markup, the content is text.
            i += 9;
            match s[i..].find("]]>") {
                Some(p) => {
                    out.push_str(&s[i..i + p]);
                    i += p + 3;
                }
                None => {
                    out.push_str(&s[i..]);
                    i = n;
                }
            }
        } else {
            // Generic tag: skip to the first '>' outside quotes, again with a
            // word-at-a-time search for the interesting bytes instead of a
            // byte-by-byte state machine.
            let tag_start = i;
            i += 1;
            let mut quote: Option<u8> = None;
            let mut closed = false;
            while i < n {
                match quote {
                    Some(q) => match find_byte(bytes, q, i) {
                        Some(p) => {
                            i = p + 1;
                            quote = None;
                        }
                        None => i = n,
                    },
                    None => match find_any3(bytes, b'"', b'\'', b'>', i) {
                        Some((p, c)) => {
                            i = p + 1;
                            if c == b'>' {
                                closed = true;
                                break;
                            }
                            quote = Some(c);
                        }
                        None => i = n,
                    },
                }
            }
            if !closed {
                // It was not a tag after all: keep '<' and rescan the rest.
                out.push('<');
                i = tag_start + 1;
            }
        }
        // Every branch above ends on a char boundary: ASCII delimiters,
        // `find` results, or the end of input.
        text_start = i;
    }
    if text_start < n {
        out.push_str(&s[text_start..]);
    }
    out
}

/// Split on `sep` and return the `n`-th part.
///
/// `n` is 1-based; negative values count from the end (`-1` is the last part).
/// Out-of-range indexes and `n = 0` return an empty string. With an empty
/// separator the whole string is the only part.
pub fn split_part(s: &str, sep: &str, n: i64) -> String {
    if n == 0 {
        return String::new();
    }
    if sep.is_empty() {
        return if n == 1 || n == -1 {
            s.to_string()
        } else {
            String::new()
        };
    }
    // Single-byte separator (the common case): SWAR finds each delimiter and
    // the part is returned as one slice copy.
    if sep.len() == 1 {
        return split_part_byte(s, sep.as_bytes()[0], n);
    }
    // First and last part are the common cases: one search beats walking the
    // split iterator to index 0.
    if n == 1 {
        return match s.find(sep) {
            Some(p) => s[..p].to_string(),
            None => s.to_string(),
        };
    }
    if n == -1 {
        return match s.rfind(sep) {
            Some(p) => s[p + sep.len()..].to_string(),
            None => s.to_string(),
        };
    }
    // Walk the parts lazily instead of collecting them all: the first part for
    // a small `n`, or the last one via `rsplit`, no longer allocates a Vec of
    // every part. `unsigned_abs` keeps i64::MIN from overflowing.
    let part = if n > 0 {
        usize::try_from(n - 1)
            .ok()
            .and_then(|idx| s.split(sep).nth(idx))
    } else {
        usize::try_from(n.unsigned_abs() - 1)
            .ok()
            .and_then(|idx| s.rsplit(sep).nth(idx))
    };
    part.unwrap_or("").to_string()
}

/// [`split_part`] for a one-byte separator.
///
/// The old path built a `Split` iterator and advanced it `n` times, paying the
/// per-part overhead of the generic `Pattern` machinery. Here the delimiter
/// positions come from the SWAR [`find_byte`] (8 bytes per step) and only the
/// final part is materialised, so the cost is the scan plus one copy.
fn split_part_byte(s: &str, sep: u8, n: i64) -> String {
    let bytes = s.as_bytes();
    if n == 1 {
        return match find_byte(bytes, sep, 0) {
            Some(p) => s[..p].to_string(),
            None => s.to_string(),
        };
    }
    if n == -1 {
        // std's reverse search is already a memrchr.
        return match s.rfind(sep as char) {
            Some(p) => s[p + 1..].to_string(),
            None => s.to_string(),
        };
    }
    // A missing separator makes every index out of range. One std (memchr)
    // scan rules that out cheaply, instead of running the SWAR walk to the end
    // for each skipped part.
    if s.find(sep as char).is_none() {
        return String::new();
    }
    // 0-based index of the wanted part from the start.
    let mut idx = if n > 0 {
        match usize::try_from(n - 1) {
            Ok(v) => v,
            Err(_) => return String::new(),
        }
    } else {
        let from_end = match usize::try_from(n.unsigned_abs()) {
            Ok(v) => v,
            Err(_) => return String::new(),
        };
        let total = count_byte(bytes, sep) + 1;
        if from_end > total {
            return String::new();
        }
        total - from_end
    };
    let mut start = 0usize;
    while idx > 0 {
        match find_byte(bytes, sep, start) {
            Some(p) => {
                start = p + 1;
                idx -= 1;
            }
            None => return String::new(),
        }
    }
    match find_byte(bytes, sep, start) {
        Some(p) => s[start..p].to_string(),
        None => s[start..].to_string(),
    }
}

fn pad(s: &str, width: usize, fill: &str, on_left: bool) -> String {
    let width = width.min(MAX_PAD_WIDTH);
    // Count characters only up to `width`: a long string with a small width
    // stops early instead of walking the whole input. An ASCII window of
    // `width` bytes is exactly `width` characters (std's is_ascii is
    // word-wide), so the common case never decodes anything.
    let cur = match s.as_bytes().get(..width) {
        Some(win) if win.is_ascii() => width,
        _ if s.len() < width && s.is_ascii() => s.len(),
        _ => s.chars().take(width).count(),
    };
    if cur >= width {
        return s.to_string();
    }
    let missing = width - cur;
    // ASCII length is the char count: avoids a full char decode for the fill.
    let fill_chars = if fill.is_ascii() {
        fill.len()
    } else {
        fill.chars().count()
    };
    if fill_chars == 0 {
        // Nothing to pad with: leave the string unchanged.
        return s.to_string();
    }
    // Build the padding with one `repeat` plus the remainder. Measured: std's
    // repeat already runs at memcpy speed (it doubles internally), so a
    // hand-rolled doubling loop was ~5x slower and is not worth it.
    let full = missing / fill_chars;
    let rem = missing % fill_chars;
    let mut padding = fill.repeat(full);
    padding.extend(fill.chars().take(rem));
    let mut out = String::with_capacity(s.len() + padding.len());
    if on_left {
        out.push_str(&padding);
        out.push_str(s);
    } else {
        out.push_str(s);
        out.push_str(&padding);
    }
    out
}

/// Pad on the left to `width` characters, cycling through `fill`.
///
/// An empty `fill` leaves the string unchanged and widths above
/// `MAX_PAD_WIDTH` are clamped.
pub fn pad_left(s: &str, width: usize, fill: &str) -> String {
    pad(s, width, fill, true)
}

/// Pad on the right to `width` characters, cycling through `fill`.
///
/// An empty `fill` leaves the string unchanged and widths above
/// `MAX_PAD_WIDTH` are clamped.
pub fn pad_right(s: &str, width: usize, fill: &str) -> String {
    pad(s, width, fill, false)
}

/// Levenshtein edit distance counted in characters.
///
/// Common prefixes/suffixes are trimmed first and the shorter string is used
/// for the DP row, so memory is `O(min(len(a), len(b)))`. ASCII input runs on
/// bytes without building intermediate `Vec<char>`s.
pub fn levenshtein(a: &str, b: &str) -> usize {
    levenshtein_bounded(a, b, usize::MAX)
}

/// Levenshtein distance with an upper bound.
///
/// Returns the exact distance when it is `<= max`, and `max + 1` (saturated)
/// as soon as it is provably larger: the DP row stops as soon as every cell
/// exceeds `max`. `usize::MAX` means unbounded.
fn levenshtein_bounded(a: &str, b: &str, max: usize) -> usize {
    if a == b {
        return 0;
    }
    // Trim the common prefix/suffix on bytes, then back up to char
    // boundaries. UTF-8 is self-synchronising, so a matching byte prefix ends
    // on a boundary of both strings and the trimmed slices stay valid.
    let prefix = common_prefix_len(a, b);
    let a = &a[prefix..];
    let b = &b[prefix..];
    let suffix = common_suffix_len(a, b);
    let a = &a[..a.len() - suffix];
    let b = &b[..b.len() - suffix];
    if a.is_ascii() && b.is_ascii() {
        // ASCII chars are bytes: skip the Vec<char> conversion entirely.
        return lev_dp_bytes(a.as_bytes(), b.as_bytes(), max);
    }
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    lev_dp(&av, &bv, max)
}

/// Byte length of the common prefix, rounded down to a char boundary.
fn common_prefix_len(a: &str, b: &str) -> usize {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if a.len().min(b.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: the check above guarantees AVX2 support at run time.
            return unsafe { avx2::common_prefix_len(a, b) };
        }
    }
    common_prefix_len_swar(a, b)
}

/// SWAR fallback of [`common_prefix_len`].
fn common_prefix_len_swar(a: &str, b: &str) -> usize {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let max = ab.len().min(bb.len());
    let mut i = 0usize;
    // Compare 8 bytes per step: XOR is zero exactly where the bytes agree,
    // and the lowest set bit of a nonzero XOR is the first difference.
    while i + 8 <= max {
        let x = load8(ab, i) ^ load8(bb, i);
        if x != 0 {
            // No char can straddle a differing byte, so rounding down to a
            // boundary of `a` keeps both slices valid.
            i += (x.trailing_zeros() as usize) >> 3;
            while i > 0 && !a.is_char_boundary(i) {
                i -= 1;
            }
            return i;
        }
        i += 8;
    }
    while i < max && ab[i] == bb[i] {
        i += 1;
    }
    while i > 0 && !a.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Byte length of the common suffix, rounded down to char boundaries.
fn common_suffix_len(a: &str, b: &str) -> usize {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if a.len().min(b.len()) >= 32 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: the check above guarantees AVX2 support at run time.
            return unsafe { avx2::common_suffix_len(a, b) };
        }
    }
    common_suffix_len_swar(a, b)
}

/// SWAR fallback of [`common_suffix_len`].
fn common_suffix_len_swar(a: &str, b: &str) -> usize {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let max = ab.len().min(bb.len());
    let mut i = 0usize;
    // Compare 8-byte windows from the end: the highest set bit of the XOR is
    // the last differing byte of the window.
    while i + 8 <= max {
        let x = load8(ab, ab.len() - i - 8) ^ load8(bb, bb.len() - i - 8);
        if x != 0 {
            i += 7 - ((63 - x.leading_zeros() as usize) >> 3);
            while i > 0 && (!a.is_char_boundary(a.len() - i) || !b.is_char_boundary(b.len() - i)) {
                i -= 1;
            }
            return i;
        }
        i += 8;
    }
    while i < max && ab[ab.len() - 1 - i] == bb[bb.len() - 1 - i] {
        i += 1;
    }
    while i > 0 && (!a.is_char_boundary(a.len() - i) || !b.is_char_boundary(b.len() - i)) {
        i -= 1;
    }
    i
}

/// Above this many DP cells the AVX2 row DP is faster than the byte DP.
const LEV_U8_MAX_CELLS: usize = 512;

/// Branch-free minimum of three bytes.
///
/// Integer `min` already lowers to a select, but the sign-bit form makes the
/// absence of a branch explicit on every target: the mask is all ones when
/// `x < y` and zero otherwise, and XOR-select picks the smaller byte.
#[inline(always)]
fn min3(x: u8, y: u8, z: u8) -> u8 {
    let m = (((x as i16) - (y as i16)) >> 15) as u8;
    let xy = y ^ ((x ^ y) & m);
    let m = (((xy as i16) - (z as i16)) >> 15) as u8;
    z ^ ((xy ^ z) & m)
}

/// Edit distance for small ASCII grids: one row of `u8` cells on the stack.
///
/// With both sides at most 255 bytes every cell is at most `max(i, j) <= 255`,
/// so a byte per cell is exact. The row is a fixed 256-byte array, so a call
/// allocates nothing - the usual case for short words. `max` is still
/// honoured: once a whole row exceeds it no later row can come back down and
/// `max + 1` is returned.
fn lev_dp_u8(a: &[u8], b: &[u8], max: usize) -> usize {
    let too_far = max.saturating_add(1);
    // |len(a) - len(b)| is a lower bound on the distance.
    if a.len().abs_diff(b.len()) > max {
        return too_far;
    }
    // Rows over the longer string, columns over the shorter one.
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let m = b.len();
    // Defensive: `lev_dp_bytes` only enters within a byte, but keep the
    // function total (no indexing past the stack row) for any caller.
    if a.len() > u8::MAX as usize || m > u8::MAX as usize {
        return lev_dp(a, b, max);
    }
    if m == 0 {
        return if a.len() > max { too_far } else { a.len() };
    }
    let mut row = [0u8; 256];
    for (j, p) in row.iter_mut().take(m + 1).enumerate() {
        *p = j as u8;
    }
    let bounded = max != usize::MAX;
    let max_u8 = max.min(u8::MAX as usize) as u8;
    for (i, &ai) in a.iter().enumerate() {
        // cur[0] = i + 1; `diag` carries the old prev[j - 1] across the row.
        let mut diag = row[0];
        let mut left = (i + 1) as u8;
        row[0] = left;
        let mut row_min = left;
        for j in 1..=m {
            let up = row[j];
            let cost = u8::from(ai != b[j - 1]);
            // Saturating adds: a candidate that would be 256 can never be
            // the row minimum, because every cell is at most max(i, j) <= 255.
            let v = min3(
                up.saturating_add(1),
                left.saturating_add(1),
                diag.saturating_add(cost),
            );
            diag = up;
            row[j] = v;
            left = v;
            row_min = row_min.min(v);
        }
        if bounded && row_min > max_u8 {
            return too_far;
        }
    }
    row[m] as usize
}

/// ASCII edit distance: the byte DP for small grids, AVX2 when it pays off,
/// the scalar DP otherwise.
fn lev_dp_bytes(a: &[u8], b: &[u8], max: usize) -> usize {
    // A single byte row on the stack beats both other paths on small grids,
    // and a very narrow row (<= 8 columns) never fills an AVX2 vector, so the
    // vector DP's fixed per-row cost dominates there no matter the height.
    // Measured crossovers: 16x32 and 8x128 favour the byte DP, 24x24 and
    // 32x32 favour AVX2.
    if a.len().max(b.len()) <= u8::MAX as usize
        && (a.len().saturating_mul(b.len()) <= LEV_U8_MAX_CELLS || a.len().min(b.len()) <= 8)
    {
        return lev_dp_u8(a, b, max);
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        // One full 8-cell vector per row is the break-even point; the i32
        // lanes cap the lengths (real inputs are far below this).
        if b.len() >= 8
            && a.len() < (i32::MAX / 2) as usize
            && b.len() < (i32::MAX / 2) as usize
            && std::is_x86_feature_detected!("avx2")
        {
            // SAFETY: the check above guarantees AVX2 support and the length
            // guards keep every i32 accumulator far from overflow.
            return unsafe { avx2::lev_dp(a, b, max) };
        }
    }
    lev_dp(a, b, max)
}

/// Two-row edit-distance DP in `O(b.len())` memory.
///
/// `max` bounds the search: every cell of a row is at least the minimum of the
/// previous row, so once a whole row exceeds `max` no later row can come back
/// down and `max + 1` is returned.
fn lev_dp<T: Copy + Eq>(a: &[T], b: &[T], max: usize) -> usize {
    // Monomorphise the unbounded case without the row-minimum bookkeeping.
    if max == usize::MAX {
        lev_dp_impl::<T, false>(a, b, max)
    } else {
        lev_dp_impl::<T, true>(a, b, max)
    }
}

fn lev_dp_impl<T: Copy + Eq, const BOUNDED: bool>(a: &[T], b: &[T], max: usize) -> usize {
    let too_far = max.saturating_add(1);
    // |len(a) - len(b)| is a lower bound on the distance.
    if a.len().abs_diff(b.len()) > max {
        return too_far;
    }
    // Keep the DP row as short as possible.
    let (a, b) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let m = b.len();
    let mut prev: Vec<usize> = (0..=m).collect();
    let mut cur = vec![0usize; m + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let ai = a[i - 1];
        let mut left = i; // cur[j - 1]
        let mut row_min = i;
        for j in 1..=m {
            let cost = usize::from(ai != b[j - 1]);
            let v = (prev[j] + 1).min(left + 1).min(prev[j - 1] + cost);
            cur[j] = v;
            left = v;
            if BOUNDED && v < row_min {
                row_min = v;
            }
        }
        if BOUNDED && row_min > max {
            return too_far;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[m]
}

/// Jaro similarity in `0.0..=1.0`, counted in characters.
///
/// Two empty strings are `1.0`; one empty string is `0.0`.
pub fn jaro(a: &str, b: &str) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a.is_ascii() && b.is_ascii() {
        // ASCII chars are bytes: compare u8s and allocate nothing extra.
        return jaro_ascii(a.as_bytes(), b.as_bytes());
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    jaro_impl(&a, &b)
}

/// Position-mask (bitset) matching for ASCII inputs up to 64 bytes in `b`.
///
/// For every byte of `b` a 64-bit mask of its positions is precomputed. The
/// candidates for `a[i]` inside its window are then one AND
/// (`peq[ai] & !matched & window_mask`), and the greedy "first unmatched equal
/// position" is simply the lowest set bit, found with one `trailing_zeros`.
/// The scan it replaces walked the window once per character (O(n * window)).
///
/// `b` longer than 64 bytes cannot use a single u64; a multi-block version
/// was measured at only 1.1-1.2x because building the bigger mask table eats
/// the gain, so it falls back to the union-find path instead.
fn jaro_ascii(a: &[u8], b: &[u8]) -> f64 {
    // The 256-entry mask table costs ~2 KiB of stores, so for tiny inputs the
    // plain scan is still cheaper than building it.
    if b.len() > 64 || a.len().saturating_mul(b.len()) < 512 {
        return jaro_impl(a, b);
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    let mut peq = [0u64; 256];
    for (j, &bc) in b.iter().enumerate() {
        peq[bc as usize] |= 1u64 << j;
    }
    let mut matched = 0u64;
    let mut a_matched: Vec<u8> = Vec::with_capacity(a.len().min(b.len()));
    for (i, &ac) in a.iter().enumerate() {
        let lo = i.saturating_sub(window);
        let hi = (i + window + 1).min(b.len());
        if lo >= hi {
            continue;
        }
        let span = hi - lo;
        let win_mask = if span >= 64 {
            u64::MAX
        } else {
            ((1u64 << span) - 1) << lo
        };
        let candidates = peq[ac as usize] & !matched & win_mask;
        if candidates != 0 {
            matched |= 1u64 << candidates.trailing_zeros();
            a_matched.push(ac);
        }
    }
    let matches = a_matched.len();
    if matches == 0 {
        return 0.0;
    }
    // Transposition pass over the set bits: clear the lowest match each step
    // instead of rescanning `b` from the start.
    let mut transpositions = 0usize;
    let mut left = matched;
    for &ac in &a_matched {
        if left == 0 {
            break;
        }
        let j = left.trailing_zeros() as usize;
        left &= left - 1;
        if let Some(&bc) = b.get(j) {
            if ac != bc {
                transpositions += 1;
            }
        }
    }
    jaro_score(a.len(), b.len(), matches, transpositions)
}

/// Final Jaro formula from the match and transposition counts.
#[inline]
fn jaro_score(a_len: usize, b_len: usize, matches: usize, transpositions: usize) -> f64 {
    if matches == 0 {
        return 0.0;
    }
    let m = matches as f64;
    (m / a_len as f64 + m / b_len as f64 + (m - transpositions as f64 / 2.0) / m) / 3.0
}

fn jaro_impl<T: Copy + Eq>(a: &[T], b: &[T]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let window = (a.len().max(b.len()) / 2).saturating_sub(1);
    // Match flags as bytes: Vec<bool> is bit-packed and slower to index.
    let mut b_matched = vec![0u8; b.len()];
    // Matched chars of `a` in order replace a second flag array and drive the
    // transposition count directly.
    let mut a_matched: Vec<T> = Vec::with_capacity(a.len().min(b.len()));
    // Union-find over `b` for dense matching: once enough of `b` is matched,
    // `find_next` jumps straight over matched runs instead of re-checking the
    // whole window for every char. Sparse inputs keep the plain scan, which is
    // cheaper per candidate.
    let mut next: Vec<usize> = (0..=b.len()).collect();
    let mut dense = false;
    for (i, &ac) in a.iter().enumerate() {
        let lo = i.saturating_sub(window);
        let hi = (i + window + 1).min(b.len());
        if lo >= hi {
            continue;
        }
        if !dense && a_matched.len() >= b.len() / 4 {
            dense = true;
        }
        if dense {
            let mut j = find_next(&mut next, lo);
            while j < hi {
                if ac == b[j] {
                    b_matched[j] = 1;
                    a_matched.push(ac);
                    next[j] = j + 1;
                    break;
                }
                j = find_next(&mut next, j + 1);
            }
        } else {
            for j in lo..hi {
                if b_matched[j] == 0 && ac == b[j] {
                    b_matched[j] = 1;
                    a_matched.push(ac);
                    next[j] = j + 1;
                    break;
                }
            }
        }
    }
    let matches = a_matched.len();
    if matches == 0 {
        return 0.0;
    }
    let mut transpositions = 0usize;
    let mut k = 0usize;
    for &ac in &a_matched {
        while k < b.len() && b_matched[k] == 0 {
            k += 1;
        }
        if let Some(&bc) = b.get(k) {
            if ac != bc {
                transpositions += 1;
            }
            k += 1;
        }
    }
    jaro_score(a.len(), b.len(), matches, transpositions)
}

/// Union-find step for `jaro_impl`: smallest unmatched index `>= j`.
///
/// `next[k] == k` means `k` is still unmatched; matched positions point at
/// their successor. Path compression keeps the amortised cost near `O(1)`.
fn find_next(next: &mut [usize], mut j: usize) -> usize {
    while next[j] != j {
        let nj = next[next[j]];
        next[j] = nj;
        j = nj;
    }
    j
}

/// American Soundex code (first letter + three digits), e.g. `Robert` ->
/// `R163`.
///
/// Non-letters are ignored and `H`/`W` do not reset the previous code (the
/// Census rule). Input without ASCII letters yields an empty string.
pub fn soundex(s: &str) -> String {
    let bytes = s.as_bytes();
    // Peel the first letter out: it seeds the code and the loop then has no
    // `len == 0` test on every byte.
    let mut i = 0usize;
    let (first, first_t) = loop {
        match bytes.get(i) {
            Some(&b) => {
                let t = SOUNDEX_TABLE[b as usize];
                if t != SOUNDEX_SKIP {
                    break (b, t);
                }
                i += 1;
            }
            None => return String::new(),
        }
    };
    // Four output bytes on the stack: no String growth checks in the loop and
    // no allocation at all when the input has no ASCII letters. Bytes past
    // `len` stay '0', which is what the code is padded with.
    let mut buf = [b'0'; 4];
    buf[0] = first.to_ascii_uppercase();
    let mut len = 1usize;
    // The table's low 3 bits are the digit, bit 7 marks H/W (digit 0, keep).
    let mut prev = first_t & 7;
    i += 1;
    while i < bytes.len() {
        let t = SOUNDEX_TABLE[bytes[i] as usize];
        i += 1;
        if t == SOUNDEX_SKIP {
            continue;
        }
        let d = t & 7;
        if d != 0 && d != prev {
            buf[len] = b'0' + d;
            len += 1;
            if len == 4 {
                break;
            }
        }
        // H/W do not reset the previous code (Census rule).
        if t & 0x80 == 0 {
            prev = d;
        }
    }
    // `buf` holds one ASCII letter and digits only.
    match std::str::from_utf8(&buf) {
        Ok(code) => code.to_string(),
        // Unreachable: every byte written above is ASCII.
        Err(_) => String::new(),
    }
}

/// Table marker for bytes that are not ASCII letters (ignored by soundex).
const SOUNDEX_SKIP: u8 = 0xFF;

/// Table marker for `H`/`W`: digit 0, and the previous code is kept.
const SOUNDEX_HW: u8 = 0x80;

/// Soundex class of every byte: 0 for vowels (and `Y`), 1-6 for the consonant
/// groups, [`SOUNDEX_HW`] for `H`/`W` and [`SOUNDEX_SKIP`] for non-letters.
static SOUNDEX_TABLE: [u8; 256] = {
    let mut t = [SOUNDEX_SKIP; 256];
    let mut b = 0usize;
    while b < 256 {
        // Fold lowercase to uppercase; every other byte stays as it is and
        // fails the letter range check below.
        let u = if b >= b'a' as usize && b <= b'z' as usize {
            b - 32
        } else {
            b
        };
        if u >= b'A' as usize && u <= b'Z' as usize {
            t[b] = if u == b'H' as usize || u == b'W' as usize {
                SOUNDEX_HW
            } else {
                soundex_digit(u as u8 as char)
            };
        }
        b += 1;
    }
    t
};

/// Soundex digit of an uppercase ASCII letter: 0 for vowels, `Y`, `H` and `W`.
const fn soundex_digit(c: char) -> u8 {
    match c {
        'B' | 'F' | 'P' | 'V' => 1,
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => 2,
        'D' | 'T' => 3,
        'L' => 4,
        'M' | 'N' => 5,
        'R' => 6,
        _ => 0,
    }
}

/// Replace common accented Latin letters with their ASCII base letters.
///
/// Characters without a mapping are kept unchanged, and combining
/// diacritical marks (U+0300..U+036F) are dropped so decomposed input such as
/// `"e\u{301}"` also becomes `"e"`.
pub fn unaccent(s: &str) -> String {
    // Whole-ASCII fast path: no ASCII char folds, so the result is the input.
    // is_ascii is word-wide, and mixed text bails out at the first high byte.
    if s.is_ascii() {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            // No ASCII char has a folding, so skip the big match entirely.
            out.push(c);
            continue;
        }
        match accent_fold(c) {
            Some(repl) => out.push_str(repl),
            None => out.push(c),
        }
    }
    out
}

fn accent_fold(c: char) -> Option<&'static str> {
    Some(match c {
        '\u{0300}'..='\u{036F}' => "",
        'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' | 'Ā' | 'Ă' | 'Ą' => "A",
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'Æ' => "AE",
        'æ' => "ae",
        'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => "C",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'Ð' | 'Ď' | 'Đ' => "D",
        'ð' | 'ď' | 'đ' => "d",
        'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ' | 'Ė' | 'Ę' | 'Ě' => "E",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => "G",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'Ĥ' | 'Ħ' => "H",
        'ĥ' | 'ħ' => "h",
        'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī' | 'Ĭ' | 'Į' | 'İ' => "I",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'Ĵ' => "J",
        'ĵ' => "j",
        'Ķ' => "K",
        'ķ' => "k",
        'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => "L",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'Ñ' | 'Ń' | 'Ņ' | 'Ň' | 'ŉ' => "N",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' | 'Ō' | 'Ŏ' | 'Ő' => "O",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'Œ' => "OE",
        'œ' => "oe",
        'Ŕ' | 'Ŗ' | 'Ř' => "R",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'Ś' | 'Ŝ' | 'Ş' | 'Š' => "S",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' => "s",
        'ß' => "ss",
        'Ţ' | 'Ť' | 'Ŧ' => "T",
        'ţ' | 'ť' | 'ŧ' => "t",
        'Þ' => "TH",
        'þ' => "th",
        'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ' | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => "U",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'Ŵ' => "W",
        'ŵ' => "w",
        'Ý' | 'Ŷ' | 'Ÿ' => "Y",
        'ý' | 'ŷ' | 'ÿ' => "y",
        'Ź' | 'Ż' | 'Ž' => "Z",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

/// Unicode-aware case folding (lowercase plus common special cases such as
/// `ß` -> `ss`, final sigma -> `σ` and `ﬁ` -> `fi`).
pub fn casefold(s: &str) -> String {
    // Whole-ASCII fast path: no special case is ASCII, so this is just a
    // lowercase. Copy once and lowercase in place (AVX2 when available)
    // instead of decoding every char.
    if s.is_ascii() {
        let mut out = s.to_string();
        ascii_lowercase(&mut out);
        return out;
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // ASCII run: no special case is ASCII, so lowercase it in bulk. The
        // wide scan only pays off for long runs, so it is gated by a cheap
        // 8-byte SWAR lookahead; short runs stay byte-by-byte.
        if bytes[i].is_ascii() {
            let long = i + 8 <= bytes.len() && (load8(bytes, i) & HI) == 0;
            let run = if long {
                ascii_run_len(bytes, i)
            } else {
                ascii_run_len_scalar(&bytes[i..])
            };
            if long {
                let start = out.len();
                out.push_str(&s[i..i + run]);
                ascii_lowercase(&mut out[start..]);
            } else {
                for &b in &bytes[i..i + run] {
                    out.push(b.to_ascii_lowercase() as char);
                }
            }
            i += run;
            continue;
        }
        // `i` is on a char boundary and points at a non-ASCII lead byte.
        let c = match s[i..].chars().next() {
            Some(c) => c,
            None => break,
        };
        i += c.len_utf8();
        match c {
            'ß' | 'ẞ' => out.push_str("ss"),
            'ς' => out.push('σ'),
            'µ' => out.push('μ'),
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            'ﬅ' | 'ﬆ' => out.push_str("st"),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// Case-insensitive prefix test (uses [`casefold`]).
pub fn starts_with_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        // casefold() is plain ASCII lowercase for ASCII input.
        let (ab, bb) = (a.as_bytes(), b.as_bytes());
        return ab.len() >= bb.len() && ab[..bb.len()].eq_ignore_ascii_case(bb);
    }
    let folded_a = casefold(a);
    let folded_b = casefold(b);
    folded_a.starts_with(folded_b.as_str())
}

/// Case-insensitive suffix test (uses [`casefold`]).
pub fn ends_with_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        let (ab, bb) = (a.as_bytes(), b.as_bytes());
        return ab.len() >= bb.len() && ab[ab.len() - bb.len()..].eq_ignore_ascii_case(bb);
    }
    let folded_a = casefold(a);
    let folded_b = casefold(b);
    folded_a.ends_with(folded_b.as_str())
}

/// Escape `\`, `%` and `_` with a backslash so text can be used literally in
/// a `LIKE` pattern: `... LIKE '%' || escape_like(x) || '%' ESCAPE '\'`.
pub fn escape_like(s: &str) -> String {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        // One dispatch for the whole string: long inputs amortise it and the
        // AVX2 scan covers all 32 bytes of a block at once.
        if s.len() >= 64 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: the check above guarantees AVX2 support at run time.
            return unsafe { avx2::escape_like(s) };
        }
    }
    escape_like_swar(s)
}

/// SWAR fallback of [`escape_like`].
fn escape_like_swar(s: &str) -> String {
    // Only ASCII bytes can need escaping, so scan bytes and copy whole runs
    // between specials (multi-byte chars are never split: their bytes are all
    // >= 0x80 and can never equal an ASCII special). The word-at-a-time search
    // skips ordinary text 8 bytes per step.
    let bytes = s.as_bytes();
    let mut specials = 0usize;
    let mut p = 0usize;
    while let Some((pos, _)) = find_any3(bytes, b'\\', b'%', b'_', p) {
        specials += 1;
        p = pos + 1;
    }
    let mut out = String::with_capacity(s.len() + specials);
    let mut last = 0usize;
    let mut i = 0usize;
    while let Some((pos, c)) = find_any3(bytes, b'\\', b'%', b'_', i) {
        out.push_str(&s[last..pos]);
        out.push('\\');
        out.push(c as char);
        last = pos + 1;
        i = pos + 1;
    }
    out.push_str(&s[last..]);
    out
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn text(db: &Connection, sql: &str) -> Result<String> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn slugify_collapses_separators_and_keeps_unicode_letters() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("  --Hello__World--  "), "hello-world");
        assert_eq!(slugify("日本語 テスト"), "日本語-テスト");
        assert_eq!(slugify(""), "");
        assert_eq!(slugify("!!!"), "");
    }

    #[test]
    fn padding_never_panics_on_empty_fill_or_huge_width() {
        assert_eq!(pad_left("ab", 5, " "), "   ab");
        assert_eq!(pad_left("ab", 5, "xy"), "xyxab");
        assert_eq!(pad_left("ab", 1, " "), "ab");
        // Empty fill used to panic on f[0].
        assert_eq!(pad_left("ab", 5, ""), "ab");
        assert_eq!(pad_right("ab", 5, ""), "ab");
        assert_eq!(pad_right("ab", 4, "日"), "ab日日");
        // Width is clamped instead of trying to allocate usize::MAX chars.
        assert_eq!(
            pad_left("x", MAX_PAD_WIDTH + 1, " ").chars().count(),
            MAX_PAD_WIDTH
        );
        assert_eq!(pad_left("ab", usize::MAX, ""), "ab");
    }

    #[test]
    fn truncate_and_repeat_are_bounded() -> Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "select truncate('abcdef', 3)")?, "abc");
        assert_eq!(text(&db, "select truncate('abcdef', 0)")?, "");
        // Negative n used to wrap to a huge usize and return everything.
        assert_eq!(text(&db, "select truncate('abcdef', -5)")?, "");
        // REAL counts are accepted and truncated toward zero.
        assert_eq!(text(&db, "select truncate('abcdef', 3.9)")?, "abc");
        assert_eq!(text(&db, "select repeat('ab', 3)")?, "ababab");
        assert_eq!(text(&db, "select repeat('ab', -1)")?, "");
        assert!(db
            .query_row("select repeat('ab', 1000000000)", [], |r| r
                .get::<_, String>(0))
            .is_err());
        // truncate never splits a multi-byte character.
        assert_eq!(truncate("日本語テスト", 2), "日本");
        assert_eq!(truncate("日本語", 100), "日本語");
        Ok(())
    }

    #[test]
    fn split_part_handles_zero_negative_and_out_of_range() {
        assert_eq!(split_part("a,b,c", ",", 1), "a");
        assert_eq!(split_part("a,b,c", ",", -1), "c");
        assert_eq!(split_part("a,b,c", ",", -3), "a");
        assert_eq!(split_part("a,b,c", ",", 4), "");
        assert_eq!(split_part("a,b,c", ",", 0), "");
        assert_eq!(split_part("a,b,c", ",", i64::MAX), "");
        assert_eq!(split_part("a,b,c", ",", i64::MIN), "");
        assert_eq!(split_part("a,b,c", "", 1), "a,b,c");
        assert_eq!(split_part("a,b,c", "", 2), "");
    }

    #[test]
    fn strip_html_handles_nesting_quotes_comments_and_cdata() {
        assert_eq!(strip_html("<div><p>hi</p></div>"), "hi");
        assert_eq!(strip_html("a<!-- <b>ignored</b> -->b"), "ab");
        assert_eq!(strip_html("<a title=\"1 > 0\">x</a>"), "x");
        assert_eq!(strip_html("<a title='1 > 0'>x</a>"), "x");
        assert_eq!(strip_html("a < b"), "a < b");
        assert_eq!(strip_html("5 <3"), "5 <3");
        assert_eq!(strip_html("<![CDATA[<keep>]]>"), "<keep>");
        // An unclosed tag is not markup: it stays as text.
        assert_eq!(strip_html("unclosed <div"), "unclosed <div");
        assert_eq!(strip_html(""), "");
        // Multi-byte text around and inside markup is copied intact.
        assert_eq!(strip_html("<b>日本語</b> テスト"), "日本語 テスト");
        assert_eq!(strip_html("a < b 日本語 <i>x</i>"), "a < b 日本語 x");
        assert_eq!(strip_html("<a title=\"日本 > 語\">x</a>"), "x");
        assert_eq!(strip_html("<!-- 日本語 -->ok"), "ok");
        assert_eq!(strip_html("<![CDATA[日本語]]>"), "日本語");
    }

    #[test]
    fn casing_helpers() {
        assert_eq!(title_case("hello  world"), "Hello  World");
        assert_eq!(title_case("hello\tworld"), "Hello\tWorld");
        assert_eq!(title_case(""), "");
        assert_eq!(camel_case("hello world"), "helloWorld");
        assert_eq!(snake_case("Hello, World!"), "hello_world");
        assert_eq!(normalize_ws("  a\t b\n c "), "a b c");
        assert_eq!(reverse("日本語"), "語本日");
        assert_eq!(reverse(""), "");
    }

    #[test]
    fn distances_are_char_based() {
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("日本語", "日本"), 1);
        assert_eq!(levenshtein("abc", "abc"), 0);
        // Exercises the common prefix/suffix trimming path.
        assert_eq!(levenshtein("prefix-abc-suffix", "prefix-xyz-suffix"), 3);

        assert!((jaro("", "") - 1.0).abs() < 1e-12);
        assert_eq!(jaro("", "a"), 0.0);
        assert!((jaro("abc", "abc") - 1.0).abs() < 1e-12);
        assert!((jaro("martha", "marhta") - 0.944_444_444_444_444_5).abs() < 1e-12);
    }

    #[test]
    fn bounded_levenshtein_reports_max_plus_one() -> Result<()> {
        assert_eq!(levenshtein_bounded("kitten", "sitting", 0), 1);
        assert_eq!(levenshtein_bounded("kitten", "sitting", 2), 3);
        assert_eq!(levenshtein_bounded("kitten", "sitting", 3), 3);
        assert_eq!(levenshtein_bounded("kitten", "sitting", 10), 3);
        assert_eq!(levenshtein_bounded("abc", "abc", 0), 0);
        // The same function is reachable with a third SQL argument.
        let db = db()?;
        assert_eq!(
            db.query_row("select levenshtein('kitten', 'sitting', 10)", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        assert_eq!(
            db.query_row("select levenshtein('kitten', 'sitting', 2)", [], |r| r
                .get::<_, i64>(0))?,
            3
        );
        Ok(())
    }

    #[test]
    fn soundex_standard_examples() {
        assert_eq!(soundex("Robert"), "R163");
        assert_eq!(soundex("Rupert"), "R163");
        assert_eq!(soundex("Ashcraft"), "A261");
        assert_eq!(soundex("Tymczak"), "T522");
        assert_eq!(soundex("Honeyman"), "H555");
        assert_eq!(soundex(""), "");
        assert_eq!(soundex("東京"), "");
    }

    #[test]
    fn unaccent_and_casefold() {
        assert_eq!(unaccent("Crème brûlée"), "Creme brulee");
        assert_eq!(unaccent("e\u{301}"), "e");
        assert_eq!(unaccent("straße"), "strasse");
        assert_eq!(unaccent("日本語"), "日本語");
        assert_eq!(casefold("HELLO ß ẞ Σ ς"), "hello ss ss σ σ");
        assert_eq!(casefold("ﬁle"), "file");
    }

    #[test]
    fn ci_prefix_suffix_and_like_escaping() -> Result<()> {
        assert!(starts_with_ci("Hello World", "hello"));
        assert!(starts_with_ci("HELLO", ""));
        assert!(!starts_with_ci("Hello", "world"));
        assert!(ends_with_ci("Hello World", "WORLD"));
        assert!(ends_with_ci("Hello", ""));
        assert!(!ends_with_ci("Hello", "hello world"));
        assert_eq!(escape_like("100%_off\\now"), "100\\%\\_off\\\\now");

        let db = db()?;
        let matched: i64 = db.query_row(
            "select 'a%b' like '%' || escape_like('%') || '%' escape '\\'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(matched, 1);

        let new_fns: (String, String, i64, i64, String) = db.query_row(
            "select unaccent('café'), casefold('STRAßE'), starts_with_ci('Abc', 'a'), \
             ends_with_ci('Abc', 'C'), escape_like('50%')",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        assert_eq!(
            new_fns,
            (
                "cafe".to_string(),
                "strasse".to_string(),
                1,
                1,
                "50\\%".to_string()
            )
        );
        Ok(())
    }

    #[test]
    fn text_arguments_accept_integers_and_blobs() -> Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "select slugify(123)")?, "123");
        assert_eq!(text(&db, "select reverse(x'616263')")?, "cba");
        assert_eq!(text(&db, "select pad_left(7, 3, 0)")?, "007");
        // NULL is still a required-argument error.
        assert!(db
            .query_row("select slugify(null)", [], |r| r.get::<_, String>(0))
            .is_err());
        Ok(())
    }

    #[test]
    fn swar_scanners_match_scalar_semantics() {
        // Word boundary, tail and the 0x00 / 0x01 / 0x80 false-positive corner.
        assert_eq!(find_byte(b"", b'<', 0), None);
        assert_eq!(find_byte(b"abc", b'<', 0), None);
        assert_eq!(find_byte(b"abc", b'<', 3), None);
        assert_eq!(find_byte(b"abc", b'<', 4), None);
        assert_eq!(find_byte(b"a<b", b'<', 0), Some(1));
        assert_eq!(find_byte(b"a<b", b'<', 2), None);
        assert_eq!(find_byte(&[0x00, 0x01, 0x80], 0x01, 0), Some(1));
        assert_eq!(find_byte(&[0x01, 0x00, 0x01], 0x01, 0), Some(0));
        assert_eq!(
            find_byte(
                &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
                0x01,
                0
            ),
            Some(8)
        );
        assert_eq!(
            find_any3(b"xxxxxxxx>", b'"', b'\'', b'>', 0),
            Some((8, b'>'))
        );
        assert_eq!(
            find_any3(&[0x00, 0x01, 0x80], 0x80, 0x01, 0x00, 0),
            Some((0, 0x00))
        );
        assert_eq!(find_any3(b"", b'a', b'b', b'c', 0), None);
    }

    #[test]
    fn jaro_bitset_path_agrees_with_scalar() {
        // Long enough for the bitset path (>= 512 compared pairs, b <= 64).
        let a = "the quick brown fox jumps";
        let b = "the quick brown fix jumps";
        assert!((jaro(a, b) - jaro_impl(a.as_bytes(), b.as_bytes())).abs() < 1e-12);
        assert!((jaro(a, a) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn wide_paths_match_fallbacks() {
        // SplitMix64: the same cases on every run and every platform.
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next = move || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let pool = ['a', 'Z', 'é', '日', '😀', '\u{301}', ' ', '\n'];
        for _ in 0..2000 {
            let len = (next() % 96) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| (next() & 0xFF) as u8).collect();
            let from = (next() as usize) % (len + 1);
            assert_eq!(
                ascii_run_len(&bytes, from),
                if from >= len {
                    0
                } else {
                    ascii_run_len_scalar(&bytes[from..])
                }
            );

            let make = |next: &mut dyn FnMut() -> u64, cap: u64| -> String {
                let n = (next() % cap) as usize;
                (0..n)
                    .map(|_| pool[(next() % pool.len() as u64) as usize])
                    .collect()
            };
            let a = make(&mut next, 40);
            let b = make(&mut next, 40);
            assert_eq!(common_prefix_len(&a, &b), common_prefix_len_swar(&a, &b));
            assert_eq!(common_suffix_len(&a, &b), common_suffix_len_swar(&a, &b));
            assert_eq!(escape_like(&a), escape_like_swar(&a));

            let max = match next() % 4 {
                0 => usize::MAX,
                1 => 0,
                2 => 2,
                _ => 8,
            };
            assert_eq!(
                lev_dp_bytes(a.as_bytes(), b.as_bytes(), max),
                lev_dp(a.as_bytes(), b.as_bytes(), max)
            );

            let mut got = a.clone();
            let mut want = a.clone();
            ascii_lowercase(&mut got);
            want.make_ascii_lowercase();
            assert_eq!(got, want);
        }
    }
}
