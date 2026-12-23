//! sqlean-compatible hash functions (xxHash family).
//!
//! Scalar functions: `xxh32`, `xxh64`, `xxh3_64`, `xxh3_128`.
//! Aggregate functions: `xxh32_agg`, `xxh64_agg`, `xxh3_64_agg`,
//! `xxh3_128_agg` (they hash the concatenation of every argument in the
//! group, skipping NULLs, like sqlean).
//!
//! Arguments are converted the same way sqlean does it: BLOB stays raw
//! bytes, TEXT stays UTF-8 bytes, INTEGER/REAL use SQLite's text
//! representation (`%!.15g` for REAL), and NULL yields NULL (or is skipped
//! by the aggregates).
//!
//! Return values are BLOBs holding the big-endian digest (4, 8, 8 or 16
//! bytes), exactly like sqlean.

use std::hash::Hasher;

use rusqlite::functions::{Aggregate, Context};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Result};
use twox_hash::{XxHash3_128, XxHash3_64, XxHash32, XxHash64};

use crate::util::flags;

// ---------------------------------------------------------------------
// SQLite's REAL -> TEXT conversion (`sqlite3_snprintf("%!.15g")`).
//
// SQLite formats a REAL argument before handing it to the extension, so
// matching its exact digits is what makes the hashes equal to sqlean's.
// The decimal decoding below is a port of SQLite's `sqlite3FpDecode`
// (double-double / Dekker algorithm), and the formatting follows the
// `%!.15g` rules of SQLite's printf.
// ---------------------------------------------------------------------

/// Dekker-style double-double multiply-accumulate used by SQLite.
fn dekker_mul2(x: &mut [f64; 2], y: f64, yy: f64) {
    const MASK: u64 = 0xffff_ffff_fc00_0000;
    let hx = f64::from_bits(x[0].to_bits() & MASK);
    let tx = x[0] - hx;
    let hy = f64::from_bits(y.to_bits() & MASK);
    let ty = y - hy;
    let p = hx * hy;
    let q = hx * ty + tx * hy;
    let c = p + q;
    let mut cc = p - c + q + tx * ty;
    cc = x[0] * yy + x[1] * y + cc;
    x[0] = c + cc;
    x[1] = c - x[0];
    x[1] += cc;
}

/// SQLite's `sqlite3FpDecode`: sign, significant decimal digits and the
/// decimal-point position (`iDP`).
fn fp_decode(r_in: f64, i_round_in: i32, mx_round: i32) -> (char, Vec<u8>, i32) {
    let mut r = r_in;
    let sign;
    if r < 0.0 {
        sign = '-';
        r = -r;
    } else if r == 0.0 {
        return ('+', vec![b'0'], 1);
    } else {
        sign = '+';
    }

    // Scale r into [1e17, 1e19) with a double-double computation.
    let mut rr = [r, 0.0];
    let mut exp: i32 = 0;
    if rr[0] > 9.223_372_036_854_774_784e18 {
        while rr[0] > 9.223_372_036_854_774_784e118 {
            exp += 100;
            dekker_mul2(&mut rr, 1.0e-100, -1.999_189_980_260_288_361_96e-117);
        }
        while rr[0] > 9.223_372_036_854_774_784e28 {
            exp += 10;
            dekker_mul2(&mut rr, 1.0e-10, -3.643_219_731_549_774_157_9e-27);
        }
        while rr[0] > 9.223_372_036_854_774_784e18 {
            exp += 1;
            dekker_mul2(&mut rr, 1.0e-01, -5.551_115_123_125_782_702_1e-18);
        }
    } else {
        while rr[0] < 9.223_372_036_854_774_784e-83 {
            exp -= 100;
            dekker_mul2(&mut rr, 1.0e+100, -1.590_289_110_975_991_804_6e+83);
        }
        while rr[0] < 9.223_372_036_854_774_784e7 {
            exp -= 10;
            dekker_mul2(&mut rr, 1.0e+10, 0.0);
        }
        while rr[0] < 9.223_372_036_854_774_778e17 {
            exp -= 1;
            dekker_mul2(&mut rr, 1.0e+01, 0.0);
        }
    }
    let v = if rr[1] < 0.0 {
        (rr[0] as u64) - ((-rr[1]) as u64)
    } else {
        (rr[0] as u64) + (rr[1] as u64)
    };

    // Extract the significant digits, right-aligned in a 24-byte buffer.
    let text = v.to_string();
    let mut buf = [b'0'; 24];
    let start = buf.len() - text.len();
    buf[start..].copy_from_slice(text.as_bytes());
    // `i` is one position left of the first digit, like SQLite's index.
    let mut i = start as i32 - 1;
    let mut n = text.len() as i32;
    let mut i_dp = n + exp;

    let mut i_round = i_round_in;
    if i_round <= 0 {
        i_round = i_dp - i_round;
        if i_round == 0 && buf[(i + 1) as usize] >= b'5' {
            i_round = 1;
            buf[i as usize] = b'0';
            i -= 1;
            n += 1;
            i_dp += 1;
        }
    }
    if i_round > 0 && (i_round < n || n > mx_round) {
        if i_round > mx_round {
            i_round = mx_round;
        }
        n = i_round;
        if buf[(i + 1 + i_round) as usize] >= b'5' {
            let mut j = i_round - 1;
            loop {
                buf[(i + 1 + j) as usize] += 1;
                if buf[(i + 1 + j) as usize] <= b'9' {
                    break;
                }
                buf[(i + 1 + j) as usize] = b'0';
                if j == 0 {
                    buf[i as usize] = b'1';
                    i -= 1;
                    n += 1;
                    i_dp += 1;
                    break;
                }
                j -= 1;
            }
        }
    }
    while n > 1 && buf[(i + n) as usize] == b'0' {
        n -= 1;
    }
    let digits = buf[(i + 1) as usize..(i + 1 + n) as usize].to_vec();
    (sign, digits, i_dp)
}

/// Render a REAL exactly like SQLite does when converting it to TEXT
/// (`sqlite3_snprintf("%!.15g")`).
fn real_text(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value < 0.0 { "-Inf" } else { "Inf" }.to_string();
    }
    let (sign, digits, i_dp) = fp_decode(value, 15, 26);
    let mut out = String::new();
    if sign == '-' {
        out.push('-');
    }
    let exp = i_dp - 1;
    if exp < -4 || exp > 14 {
        // Exponential notation with at least one fractional digit.
        out.push(digits[0] as char);
        out.push('.');
        if digits.len() > 1 {
            for &d in &digits[1..] {
                out.push(d as char);
            }
        } else {
            out.push('0');
        }
        out.push('e');
        out.push(if exp < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exp.unsigned_abs()));
    } else if i_dp <= 0 {
        out.push_str("0.");
        for _ in 0..(-i_dp) {
            out.push('0');
        }
        for &d in &digits {
            out.push(d as char);
        }
    } else {
        for k in 0..i_dp as usize {
            out.push(match digits.get(k) {
                Some(&d) => d as char,
                None => '0',
            });
        }
        out.push('.');
        if (i_dp as usize) < digits.len() {
            for &d in &digits[i_dp as usize..] {
                out.push(d as char);
            }
        } else {
            out.push('0');
        }
    }
    out
}

/// Bytes of argument `i` as sqlean hashes them; `None` for NULL.
fn arg_bytes(ctx: &Context<'_>, i: usize) -> Option<Vec<u8>> {
    match ctx.get_raw(i) {
        ValueRef::Null => None,
        ValueRef::Blob(b) => Some(b.to_vec()),
        ValueRef::Text(t) => Some(t.to_vec()),
        ValueRef::Integer(n) => Some(n.to_string().into_bytes()),
        ValueRef::Real(f) => Some(real_text(f).into_bytes()),
    }
}

fn digest32(data: &[u8]) -> Vec<u8> {
    XxHash32::oneshot(0, data).to_be_bytes().to_vec()
}

fn digest64(data: &[u8]) -> Vec<u8> {
    XxHash64::oneshot(0, data).to_be_bytes().to_vec()
}

fn digest3_64(data: &[u8]) -> Vec<u8> {
    XxHash3_64::oneshot(data).to_be_bytes().to_vec()
}

fn digest3_128(data: &[u8]) -> Vec<u8> {
    XxHash3_128::oneshot(data).to_be_bytes().to_vec()
}

/// Aggregate over a streaming hasher.
macro_rules! streaming_agg {
    ($state:ty, $agg:ident, $finish:expr) => {
        struct $agg;

        impl Aggregate<(bool, $state), Option<Vec<u8>>> for $agg {
            fn init(&self, _ctx: &mut Context<'_>) -> Result<(bool, $state)> {
                // The flag tracks whether a non-NULL value was seen: a group
                // of only NULLs must yield NULL, not the hash of "".
                Ok((false, <$state>::default()))
            }

            fn step(&self, ctx: &mut Context<'_>, acc: &mut (bool, $state)) -> Result<()> {
                if let Some(bytes) = arg_bytes(ctx, 0) {
                    acc.0 = true;
                    acc.1.write(&bytes);
                }
                Ok(())
            }

            fn finalize(
                &self,
                _ctx: &mut Context<'_>,
                acc: Option<(bool, $state)>,
            ) -> Result<Option<Vec<u8>>> {
                Ok(acc
                    .filter(|(seen, _)| *seen)
                    .map(|(_, state)| $finish(&state).to_be_bytes().to_vec()))
            }
        }
    };
}

streaming_agg!(XxHash32, Xxh32Agg, |h: &XxHash32| h.finish_32());
streaming_agg!(XxHash64, Xxh64Agg, |h: &XxHash64| h.finish());
streaming_agg!(XxHash3_64, Xxh3_64Agg, |h: &XxHash3_64| h.finish());
streaming_agg!(XxHash3_128, Xxh3_128Agg, |h: &XxHash3_128| h
    .finish_128());

pub fn register(db: &Connection) -> Result<()> {
    // Scalar functions.
    db.create_scalar_function("xxh32", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest32(&d)))
    })?;
    db.create_scalar_function("xxh64", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest64(&d)))
    })?;
    db.create_scalar_function("xxh3_64", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest3_64(&d)))
    })?;
    db.create_scalar_function("xxh3_128", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest3_128(&d)))
    })?;

    // Aggregates.
    db.create_aggregate_function("xxh32_agg", 1, flags(), Xxh32Agg)?;
    db.create_aggregate_function("xxh64_agg", 1, flags(), Xxh64Agg)?;
    db.create_aggregate_function("xxh3_64_agg", 1, flags(), Xxh3_64Agg)?;
    db.create_aggregate_function("xxh3_128_agg", 1, flags(), Xxh3_128Agg)?;

    // sqlean also exposes every one of them under a `crypto_` prefix.
    db.create_scalar_function("crypto_xxh32", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest32(&d)))
    })?;
    db.create_scalar_function("crypto_xxh64", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest64(&d)))
    })?;
    db.create_scalar_function("crypto_xxh3_64", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest3_64(&d)))
    })?;
    db.create_scalar_function("crypto_xxh3_128", 1, flags(), |ctx| {
        Ok(arg_bytes(ctx, 0).map(|d| digest3_128(&d)))
    })?;
    db.create_aggregate_function("crypto_xxh32_agg", 1, flags(), Xxh32Agg)?;
    db.create_aggregate_function("crypto_xxh64_agg", 1, flags(), Xxh64Agg)?;
    db.create_aggregate_function("crypto_xxh3_64_agg", 1, flags(), Xxh3_64Agg)?;
    db.create_aggregate_function("crypto_xxh3_128_agg", 1, flags(), Xxh3_128Agg)?;

    Ok(())
}
