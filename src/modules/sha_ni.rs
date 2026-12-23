//! SHA-256 accelerated with the x86 SHA extensions (SHA-NI).
//!
//! On x86_64 CPUs that report `sha`, `ssse3` and `sse4.1` at runtime, SHA-256
//! is computed with the SHA-NI instructions (`sha256rnds2`, `sha256msg1`,
//! `sha256msg2`). On every other CPU, and on non-x86 targets, the code falls
//! back to the pure-Rust `sha2` crate. Both paths return identical bytes, so
//! the SQL output is the same 64 lowercase hex characters everywhere.
//!
//! `sha1_hw` is provided too. SHA-NI does define SHA-1 instructions, but this
//! module only implements the SHA-256 hardware path, and the `sha2` crate has
//! no SHA-1, so `sha1_hw` runs a portable scalar SHA-1 (bit-identical on every
//! CPU; there is no hardware/fallback split that could diverge).

use crate::util::{flags, s};
use sha2::{Digest, Sha256};

/// SHA-256 round constants, K[0..64] (FIPS 180-4, section 4.2.2).
static K256: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 initial hash values (FIPS 180-4, section 5.3.3).
const SHA256_INIT: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Registers the SHA-NI helpers: `sha256_hw`, `sha1_hw` and
/// `sha256_ni_available`.
pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("sha256_hw", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(sha256_hw(text.as_bytes()))
    })?;
    db.create_scalar_function("sha1_hw", 1, flags(), |ctx| {
        let text = s(ctx, 0)?;
        Ok(sha1_hw(text.as_bytes()))
    })?;
    db.create_scalar_function("sha256_ni_available", 0, flags(), |_ctx| {
        Ok(sha256_ni_available())
    })?;
    Ok(())
}

/// Lowercase hex encoding of `bytes`.
fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// runtime CPU detection
// ---------------------------------------------------------------------------

/// True when the CPU supports SHA-NI plus the SSE features the intrinsics
/// need (SSSE3 for `pshufb`/`palignr`, SSE4.1 for `pblendw`). std caches the
/// CPUID result, so repeated calls are cheap.
#[cfg(target_arch = "x86_64")]
fn sha256_ni_supported() -> bool {
    std::arch::is_x86_feature_detected!("sha")
        && std::arch::is_x86_feature_detected!("ssse3")
        && std::arch::is_x86_feature_detected!("sse4.1")
}

#[cfg(not(target_arch = "x86_64"))]
fn sha256_ni_supported() -> bool {
    false
}

/// 1 when SHA-NI is available on this CPU at runtime, 0 otherwise.
pub fn sha256_ni_available() -> i64 {
    if sha256_ni_supported() {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// SHA-256: public entry points
// ---------------------------------------------------------------------------

/// SHA-256 as 64 lowercase hex characters.
///
/// Uses SHA-NI when the CPU supports it and the `sha2` crate otherwise.
pub fn sha256_hw(data: impl AsRef<[u8]>) -> String {
    to_hex(&sha256_bytes_hw(data.as_ref()))
}

/// Raw 32-byte SHA-256 digest, with the same SHA-NI / `sha2` dispatch.
pub fn sha256_bytes_hw(data: &[u8]) -> [u8; 32] {
    #[cfg(target_arch = "x86_64")]
    {
        if sha256_ni_supported() {
            // SAFETY: `sha256_ni_supported` just verified at runtime that the
            // CPU implements SHA-NI, SSSE3 and SSE4.1.
            return unsafe { sha256_digest_ni(data) };
        }
    }
    sha256_digest_sha2(data)
}

/// SHA-256 via the `sha2` crate (portable fallback).
fn sha256_digest_sha2(data: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

// ---------------------------------------------------------------------------
// SHA-256: x86 SHA-NI implementation
// ---------------------------------------------------------------------------

/// Compresses one 64-byte block into `state` with the SHA extensions.
///
/// The state is kept in the register layout the instructions expect:
/// `state0 = ABEF` and `state1 = CDGH` (one 128-bit register each).
///
/// # Safety
///
/// - The CPU must support `sha`, `ssse3` and `sse4.1` (checked by the caller
///   with `sha256_ni_supported`).
/// - `block` must be at least 64 bytes long.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
unsafe fn sha256_compress_ni(state: &mut [u32; 8], block: &[u8]) {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi32, _mm_alignr_epi8, _mm_blend_epi16, _mm_loadu_si128,
        _mm_setzero_si128, _mm_sha256msg1_epu32, _mm_sha256msg2_epu32, _mm_sha256rnds2_epu32,
        _mm_shuffle_epi32, _mm_shuffle_epi8, _mm_storeu_si128,
    };

    debug_assert!(block.len() >= 64);

    // SAFETY: this function enables SHA-NI, SSE2, SSSE3 and SSE4.1 through its
    // target_feature attribute (the caller additionally checks them at
    // runtime), so every intrinsic below is legal on this CPU. All loads stay
    // inside `block` (>= 64 bytes) or `K256` (64 x u32), and both stores stay
    // inside `state` (8 x u32).
    unsafe {
        // pshufb mask that byte-swaps each 32-bit lane (big-endian -> native).
        let swap: [u8; 16] = [3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12];
        let mask = _mm_loadu_si128(swap.as_ptr() as *const __m128i);

        // Load ABCD / EFGH and rearrange into ABEF / CDGH.
        let abcd = _mm_loadu_si128(state.as_ptr() as *const __m128i);
        let efgh = _mm_loadu_si128(state.as_ptr().add(4) as *const __m128i);
        let cdab = _mm_shuffle_epi32::<0xB1>(abcd);
        let hgfe = _mm_shuffle_epi32::<0x1B>(efgh);
        let mut state0 = _mm_alignr_epi8::<8>(cdab, hgfe);
        let mut state1 = _mm_blend_epi16::<0xF0>(hgfe, cdab);
        let abef_saved = state0;
        let cdgh_saved = state1;

        // Message schedule registers holding W[4g..4g+4], cycled as g grows.
        let mut w = [_mm_setzero_si128(); 4];
        for g in 0..16usize {
            let idx = g & 3;
            if g < 4 {
                let m = _mm_loadu_si128(block.as_ptr().add(g * 16) as *const __m128i);
                w[idx] = _mm_shuffle_epi8(m, mask);
            }

            // Four rounds: two `sha256rnds2` calls (two rounds each).
            let k = _mm_loadu_si128(K256.as_ptr().add(g * 4) as *const __m128i);
            let mut msg = _mm_add_epi32(w[idx], k);
            state1 = _mm_sha256rnds2_epu32(state1, state0, msg);
            msg = _mm_shuffle_epi32::<0x0E>(msg);
            state0 = _mm_sha256rnds2_epu32(state0, state1, msg);

            // Message schedule for the next groups (W[4g+16..4g+20]).
            match g {
                1 | 2 => {
                    let t = (g + 3) & 3;
                    w[t] = _mm_sha256msg1_epu32(w[t], w[idx]);
                }
                3..=14 => {
                    let next = (g + 1) & 3;
                    let prev = (g + 3) & 3;
                    let tmp = _mm_alignr_epi8::<4>(w[idx], w[prev]);
                    w[next] = _mm_add_epi32(w[next], tmp);
                    w[next] = _mm_sha256msg2_epu32(w[next], w[idx]);
                    w[prev] = _mm_sha256msg1_epu32(w[prev], w[idx]);
                }
                _ => {}
            }
        }

        // Feed-forward, then convert ABEF / CDGH back into ABCD / EFGH.
        state0 = _mm_add_epi32(state0, abef_saved);
        state1 = _mm_add_epi32(state1, cdgh_saved);
        let abef = _mm_shuffle_epi32::<0x1B>(state0);
        let dchg = _mm_shuffle_epi32::<0xB1>(state1);
        let abcd_out = _mm_blend_epi16::<0xF0>(abef, dchg);
        let efgh_out = _mm_alignr_epi8::<8>(dchg, abef);
        _mm_storeu_si128(state.as_mut_ptr() as *mut __m128i, abcd_out);
        _mm_storeu_si128(state.as_mut_ptr().add(4) as *mut __m128i, efgh_out);
    }
}

/// Full SHA-256 over `data` with SHA-NI: block loop, padding and finalization.
///
/// # Safety
///
/// The CPU must support `sha`, `ssse3` and `sse4.1`; check with
/// `sha256_ni_supported` before calling.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
unsafe fn sha256_digest_ni(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_INIT;
    let mut blocks = data.chunks_exact(64);
    for block in &mut blocks {
        // SAFETY: this function has the required features enabled and `block`
        // is exactly 64 bytes.
        unsafe { sha256_compress_ni(&mut state, block) };
    }

    // Padding: 0x80, zeros, then the 64-bit big-endian bit length. One or two
    // extra blocks are enough because the remainder is at most 63 bytes.
    let rem = blocks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let total = if rem.len() < 56 { 64 } else { 128 };
    tail[total - 8..total].copy_from_slice(&bit_len.to_be_bytes());
    for block in tail[..total].chunks_exact(64) {
        // SAFETY: same as above (`block` is exactly 64 bytes).
        unsafe { sha256_compress_ni(&mut state, block) };
    }

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// SHA-1 (portable; see the module docs for why it is not hardware-backed)
// ---------------------------------------------------------------------------

/// SHA-1 as 40 lowercase hex characters.
///
/// Always computed by the scalar implementation below: SHA-NI has SHA-1
/// instructions, but they are not wired up in this module, and the `sha2`
/// crate does not implement SHA-1, so there is no fallback to reuse. The
/// output is bit-identical on every CPU.
pub fn sha1_hw(data: impl AsRef<[u8]>) -> String {
    to_hex(&sha1_digest(data.as_ref()))
}

/// Portable SHA-1 (FIPS 180-4), padding included.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];

    // Pad a copy: 0x80, zeros up to 56 mod 64, then the bit length.
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for block in padded.chunks_exact(64) {
        for i in 0..16 {
            let j = i * 4;
            w[i] = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha2_hex(data: &[u8]) -> String {
        to_hex(Sha256::digest(data).as_ref())
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hw(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hw(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn sha256_matches_sha2_across_block_boundaries() {
        // 55/56 and 63/64/65 straddle the padding and block boundaries.
        for len in [
            0usize, 1, 55, 56, 57, 63, 64, 65, 111, 112, 119, 120, 127, 128, 129, 1000, 4096,
            100_000,
        ] {
            let data: Vec<u8> = (0..len)
                .map(|i| i.wrapping_mul(31).wrapping_add(7) as u8)
                .collect();
            assert_eq!(
                sha256_bytes_hw(&data),
                sha256_digest_sha2(&data),
                "raw digest, len {len}"
            );
            assert_eq!(sha256_hw(&data), sha2_hex(&data), "hex, len {len}");
        }
    }

    #[test]
    fn sha256_ni_availability_is_consistent() {
        let available = sha256_ni_available();
        assert!(available == 0 || available == 1);
        assert_eq!(available == 1, sha256_ni_supported());
    }

    #[test]
    fn sha1_matches_fips_vectors() {
        assert_eq!(sha1_hw(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hw(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hw(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }
}
