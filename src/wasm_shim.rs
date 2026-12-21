//! Host shims for standalone `wasm32-unknown-unknown` builds.
//!
//! `sqlite-wasm-rs` expects the embedding host to provide a few symbols. In a
//! standalone library build there is no JavaScript host, so we provide
//! deterministic, dependency-free implementations here:
//!
//! - a virtual millisecond clock (advanced by `sqlite_wasm_sleep`)
//! - a seeded PRNG (not cryptographic)
//! - UTC (offset 0) for local-time conversion
//!
//! This module is only compiled for wasm targets.

use std::sync::atomic::{AtomicU64, Ordering};

static CLOCK_MS: AtomicU64 = AtomicU64::new(0);
static RNG_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

fn splitmix64(state: &AtomicU64) -> u64 {
    let mut z = state
        .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[no_mangle]
pub extern "C" fn sqlite_wasm_sleep(us: u32) {
    // There is nothing to yield to in a single-threaded wasm library.
    // Advance the virtual clock instead of blocking.
    CLOCK_MS.fetch_add(u64::from(us / 1000).max(1), Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn sqlite_wasm_now_ms(out: *mut i64) -> i32 {
    if out.is_null() {
        return 1;
    }
    let v = CLOCK_MS.load(Ordering::Relaxed) as i64;
    // SAFETY: out was checked for null and points to a caller-provided i64.
    unsafe { *out = v };
    0
}

#[no_mangle]
pub extern "C" fn sqlite_wasm_random(buf: *mut u8, len: usize) -> i32 {
    if buf.is_null() {
        return if len == 0 { 0 } else { 1 };
    }
    // SAFETY: the caller guarantees buf is valid for len bytes.
    let slice = unsafe { std::slice::from_raw_parts_mut(buf, len) };
    let mut i = 0;
    while i < slice.len() {
        let word = splitmix64(&RNG_STATE).to_le_bytes();
        for b in word {
            if i == slice.len() {
                break;
            }
            slice[i] = b;
            i += 1;
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn sqlite_wasm_tz_offset(_unix_s: i64, out_s: *mut i32) -> i32 {
    if out_s.is_null() {
        return 1;
    }
    // SAFETY: out_s was checked for null.
    unsafe { *out_s = 0 }; // UTC
    0
}
