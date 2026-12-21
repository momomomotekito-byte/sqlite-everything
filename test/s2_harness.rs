// Standalone harness: find_string_end_avx2 vs find_string_end_scalar.
#[cfg(target_arch = "x86_64")]
fn avx2_available() -> bool {
    std::is_x86_feature_detected!("avx2")
}

fn find_string_end(b: &[u8], from: usize) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_available() {
            // SAFETY: AVX2 availability was just checked.
            return unsafe { find_string_end_avx2(b, from) };
        }
    }
    find_string_end_scalar(b, from, false)
}

fn find_string_end_scalar(b: &[u8], from: usize, mut escaped: bool) -> usize {
    let mut i = from.min(b.len());
    while let Some(&c) = b.get(i) {
        if c < 0x20 {
            return i;
        }
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if c == b'"' {
            return i;
        }
        i += 1;
    }
    b.len()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_string_end_avx2(b: &[u8], from: usize) -> usize {
    use std::arch::x86_64::*;
    let len = b.len();
    let mut i = from.min(len);
    let quote = _mm256_set1_epi8(b'"' as i8);
    let escape = _mm256_set1_epi8(b'\\' as i8);
    let high = _mm256_set1_epi8(0xe0u8 as i8);
    let zero = _mm256_setzero_si256();
    const EVEN_BITS: u32 = 0x5555_5555;
    let mut prev_escaped: u32 = 0;
    while i + 32 <= len {
        let chunk = unsafe { _mm256_loadu_si256(b.as_ptr().add(i).cast::<__m256i>()) };
        let quotes = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, quote)) as u32;
        let backslashes = _mm256_movemask_epi8(_mm256_cmpeq_epi8(chunk, escape)) as u32;
        let controls =
            _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_and_si256(chunk, high), zero)) as u32;
        let follows_escape = (backslashes << 1) | prev_escaped;
        let _ = follows_escape;
        // Per-run parity: a quote right after an odd run of backslashes is
        // escaped. Runs are iterated with trailing_zeros (few per block).
        let mut escaped = if prev_escaped != 0 { quotes & 1 } else { 0 };
        let mut m = backslashes;
        let mut carry = if backslashes & 1 != 0 { prev_escaped } else { 0 };
        let mut last_parity = 0u32;
        while m != 0 {
            let start = m.trailing_zeros();
            let len = (!(backslashes >> start)).trailing_zeros();
            let parity = carry ^ (len & 1);
            let end = start + len;
            if parity != 0 && end < 32 {
                escaped |= quotes & (1u32 << end);
            }
            carry = 0;
            if end >= 32 {
                last_parity = parity;
                break;
            }
            m &= !((1u32 << end) - 1);
        }
        prev_escaped = last_parity;
        let bad = (quotes & !escaped) | controls;
        if bad != 0 {
            return i + bad.trailing_zeros() as usize;
        }
        i += 32;
    }
    find_string_end_scalar(b, i, prev_escaped != 0)
}

fn main() {
    {
        let mut escaped = String::new();
        let parts = ["\\\"", "\\\\", "\\n", "\\t", "ab"];
        let mut state: u64 = 5;
        for _ in 0..140 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            escaped.push_str(parts[(state >> 33) as usize % parts.len()]);
        }
        let mut s = String::from("\"");
        s.push_str(&escaped);
        s.push('"');
        let b = &s.as_bytes()[..41];
        eprintln!("target bytes: {:?}", std::str::from_utf8(b).unwrap_or(""));
        let a = find_string_end(b, 1);
        let c = find_string_end_scalar(b, 1, false);
        eprintln!("TARGET avx2={} scalar={}", a, c);
    }
    let probe = b"x\\\"y\"zzzzzzzzzzzzzzzzzzzzzzzzzzzz";
    println!("probe={:?} avx2={} scalar={}", std::str::from_utf8(probe).unwrap_or(""), find_string_end(probe, 0), find_string_end_scalar(probe, 0, false));
    // The escaped payload from the failing document.
    let mut escaped = String::new();
    let parts = ["\\\"", "\\\\", "\\n", "\\t", "ab"];
    let mut state: u64 = 5;
    for _ in 0..140 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        escaped.push_str(parts[(state >> 33) as usize % parts.len()]);
    }
    let mut s = String::from("\"");
    s.push_str(&escaped);
    s.push('"');
    let bytes = s.as_bytes();

    // Compare every prefix length and every starting offset (the string may
    // begin anywhere in the document).
    let mut mismatches = 0;
    for from in 1..40usize {
        for end in (from + 1)..=bytes.len() {
            let b = &bytes[..end];
            if b[b.len() - 1] != b'"' {
                continue;
            }
            let a = find_string_end(b, from);
            let c = find_string_end_scalar(b, from, false);
            if a != c {
                if mismatches < 5 {
                    let trailing = b[..a].iter().rev().take_while(|&&x| x == b'\\').count();
                    println!(
                        "mismatch from={} len={} avx2={} scalar={} byte_at_avx2={:?} trailing_bs={}",
                        from, b.len(), a, c, b.get(a), trailing
                    );
                }
                mismatches += 1;
            }
        }
    }
    println!("mismatches: {}", mismatches);
}
