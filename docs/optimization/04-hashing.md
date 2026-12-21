# 04. Design for 5x on hashing / encoding

- Status: design proposal (not implemented)
- Target modules: `src/modules/crypto.rs`, `src/modules/crypto_more.rs`, `src/modules/hash_extra.rs`
- Related material: `docs/PERFORMANCE.md` (current measurements), `tools/bench_compare.py` (benchmark against sqlean)
- **All speedups and speeds in the body are estimates.** At implementation time always gate on actual measurements (§7).

**Overview.** This document asks where 5x is achievable in the hash and encoding functions. The key move is to separate two levels: the pure-function level (the hash/encode loop itself) and the SQL level (the whole `select sha256(?)` call). At the SQL level, the ~2.8 µs call overhead caps any improvement at about 1.1-1.5x no matter how fast the pure function becomes, so "5x" is judged only by pure-function benchmarks. With that definition, 5x is realistic for SHA-NI (SHA-256/SHA-1), hardware CRC32, SSE2 Adler-32, and SIMD base64/hex on large inputs; it is structurally impossible for MD5 (single message), SHA3/Keccak, BLAKE2b, SHA-512, BLAKE3, FNV, and for 440-byte SQL-level inputs in general.

---

## 1. Current state

### 1.1 Inventory of the target functions

| File | Function | Current implementation | Prospect of 5x for the pure function |
|---|---|---|---|
| `crypto.rs` | `sha256` | `sha2` crate (`Sha256::digest`) + own hex | Conditionally yes (SHA-NI) |
| `crypto.rs` | `sha512` / `sha384` | `sha2` crate | No (ceiling ~1.4x) |
| `crypto.rs` | `blake3` | `blake3` crate | No (the crate is already SIMD) |
| `crypto.rs` | `hmac_sha256` / `hmac_sha512` | `hmac` + `sha2` | Yes on the sha256 side |
| `crypto.rs` | `pbkdf2_sha256` / `hkdf_sha256` | Own HMAC loop | Only for inputs with many iterations |
| `crypto.rs` | `hex_encode` / `hex_decode` | Own (byte-by-byte table lookup) | Yes for large inputs (SIMD) |
| `crypto.rs` | `base64_encode` / `base64_decode` / `base64url_*` | `base64` crate | Yes for large inputs (SIMD) |
| `crypto.rs` | `url_encode` / `url_decode` / `html_escape` | Own scalar | At most 2-3x |
| `crypto.rs` | `constant_time_eq` | u64 fold | Out of scope (short) |
| `crypto_more.rs` | `md5` | Own scalar (fully unrolled) | No (serial dependency, §5) |
| `crypto_more.rs` | `sha1` / `hmac_sha1` | Own scalar (streaming) | Conditionally yes (SHA-NI) |
| `crypto_more.rs` | `sha3_256` / `keccak256` | Own Keccak-f (fully unrolled) | No (ceiling ~1.8x) |
| `crypto_more.rs` | `blake2b_256` | Own scalar | No (2-3x is the ceiling) |
| `hash_extra.rs` | `crc32` | slicing-by-8 | Yes (hardware CRC) |
| `hash_extra.rs` | `adler32` | Scalar (in 5552-byte units) | Yes (SIMD) |
| `hash_extra.rs` | `fnv1a_32` / `fnv1_32` / `fnv1a_64` | Byte by byte | No (~1.4x) |
| `hash_extra.rs` | `djb2` / `djb2_xor` / `sdbm` | Byte by byte | 2-4x via algebraic transformation |
| `hash_extra.rs` | `murmur3_32` / `xxhash32` | Scalar | 1.2-2x |
| `hash_extra.rs` | `crc16_ccitt` / `crc8` | 1-byte table lookup | 1.5-2.5x |
| `hash_extra.rs` | `checksum_xor` | u64 chunks | 2-3x |

### 1.2 Current state against sqlean (from `docs/PERFORMANCE.md`)

| case | Current | Note |
|---|---:|---|
| sha256 | **1.57x** | The only one clearly above the noise band |
| md5 | 0.92x | Within the noise band but losing |
| sha1 | 0.94x | Same |
| base64 (enc/dec) | 0.82x | Same |
| blake3 | 1.01x | Even |

- The benchmark input is `TEXT` in `tools/bench_compare.py` = **440 bytes** (55 characters × 8). Only `base64_decode` uses a 16-byte input.
- Following `PERFORMANCE.md`, **anything below ~1.3x is noise**. The 0.8-0.9x for md5/sha1/base64 is not necessarily significant, but they are certainly worth improving.

---

## 2. Defining "5x" and the ceiling

### 2.1 Separate the two levels

1. **Pure-function level**: the hash core + encoding (MB/s when the loop runs inside Rust)
2. **SQL level**: the whole `select sha256(?)` (including the Python/sqlite3/rusqlite call)

The goal of this design is 5x at the pure-function level. The next section shows that 5x at the SQL level is structurally impossible.

### 2.2 SQL-level ceiling (440-byte input)

From the values in `PERFORMANCE.md` (fixed cost ~2.8 µs, sha256 329,750 ops/s = 3.03 µs/op):

```
T_total = T_fixed + T_work
S_total = (T_fixed + T_work) / (T_fixed + T_work / S_pure)
```

With `T_fixed = 2.8 µs` and `T_work` swept over 0.25-1.5 µs:

| T_work (estimated) | S_pure = 5x | S_pure = ∞ |
|---:|---:|---:|
| 0.25 µs | 1.07x | 1.09x |
| 0.50 µs | 1.14x | 1.18x |
| 1.00 µs | 1.27x | 1.36x |
| 1.50 µs | 1.39x | 1.54x |

- This arithmetic is a rough estimate that depends on how `T_fixed` is defined, but **the conclusion that the SQL level is capped at 1.1-1.5x even with an infinitely fast pure function does not change**.
- So we accept the following:
  - **SQL-level pass line = no regression + 5-15% improvement**
  - **The 5x verdict is made with pure-function benchmarks**

### 2.3 Number of blocks processed for 440 B (one call)

| Function | Block structure | Count at 440 B |
|---|---|---:|
| md5 / sha1 / sha256 | 64B | 8 |
| sha512 / sha384 | 128B | 4 |
| blake2b | 128B | 4 |
| sha3 / keccak | 136B (rate) | 4 |
| blake3 | 1024B chunk | 1 |
| base64 encode | 3B → 4 chars | 588 chars output |

- At 440 B, blake3 has **1 chunk = SIMD parallelism of 1**, so even an AVX2 kernel would not speed it up (§4 option 6).
- md5/sha1/sha256 are a serial chain of 8 blocks. This is the part SIMD cannot help (§5).

---

## 3. Common foundation: runtime CPU detection and dispatch (details of option 8)

### 3.1 Why runtime detection

- The distributed binary is a single DLL. Building with `-C target-cpu=native` would cause **SIGILL** on older CPUs. The current `build.ps1` does not specify `target-cpu` (baseline), which is correct.
- Baseline: x86_64 = SSE2 required / aarch64 = NEON required / wasm32 = none.
- SHA-NI, AVX2, SSE4.2, and aarch64's sha2/crc are all **optional** → runtime detection is mandatory.

### 3.2 Detection macros

| Target | Macro | Feature names (candidates) |
|---|---|---|
| x86_64 | `std::arch::is_x86_feature_detected!` | `sse2`, `ssse3`, `sse4.1`, `sse4.2`, `avx2`, `sha`, `pclmulqdq` |
| aarch64 | `std::arch::is_aarch64_feature_detected!` | `neon`, `sha2`, `sha3`, `crc`, `pmull`, `aes` |
| wasm32 | None (scalar only) | — |

- Detection runs CPUID (+ XGETBV) once inside std and caches it. CPUID does not run on every hot-path call.
- **std includes the OS's YMM state-save support (XGETBV) in AVX2 detection**, so do not write CPUID yourself.
- `cfg!(target_feature = "...")` is a compile-time constant and is **not used for runtime dispatch**.
- Note: `is_aarch64_feature_detected!` has been stable since Rust 1.61 (confirm with the toolchain).

### 3.3 Dispatch strategy

Policy: **choose the implementation once per message**. Put the block loop, padding, and (if needed) hex output inside the `#[target_feature]` function so no function pointer is followed per block.

```rust
// Sketch of src/modules/simd/mod.rs (new)
type Sha256Fn = fn(&[u8]) -> [u8; 32];

fn sha256_impl() -> Sha256Fn {
    static IMPL: std::sync::OnceLock<Sha256Fn> = std::sync::OnceLock::new();
    *IMPL.get_or_init(|| {
        #[cfg(all(target_arch = "x86_64", not(force_scalar)))]
        {
            use std::arch::is_x86_feature_detected;
            if is_x86_feature_detected!("sha")
                && is_x86_feature_detected!("sse4.1")
                && is_x86_feature_detected!("ssse3")
            {
                return |data| unsafe { x86::sha256_ni(data) };
            }
        }
        scalar::sha256
    })
}
```

- A `#[target_feature(enable = "...")]` function is an `unsafe fn`. The safe wrapper confines the unsafe call to one place by "storing the pointer only when the feature was detected".
- One indirect call (~a few ns) is negligible against processing 440 B (hundreds of ns to µs). For **tiny inputs like encoding functions**, though, a `OnceLock` load + branch is cheaper, so choose per function.
- `vzeroupper` when returning from AVX2 functions is inserted automatically by LLVM at function boundaries (the SSE-mixing penalty is accounted for in the design).

### 3.4 Forced fallback (test hook)

- Read the environment variable `SQLITE_EVERYTHING_SIMD=scalar|sse2|avx2|sha-ni` once at startup and force the level to that value **or below**.
- This lets the "scalar vs sse2" equality test run even on machines without AVX2.
- The reverse (forcing a higher ISA on an unsupported CPU) causes SIGILL and is not allowed. Verify higher ISAs on CI runners with the CPU or under QEMU (§7.3).

### 3.5 Safety rules

- Isolate `unsafe` in the new `src/modules/simd/`. Put a `debug_assert!` at the top of each `target_feature` function confirming detection.
- Hash inputs are not secret values, but `constant_time_eq`'s constant-time property must be preserved regardless of ISA (no early exit, OR reduction only).
- Every ISA implementation must produce **bit-identical output** (§7.1).

### 3.6 Code size

- Because of `[profile.release] lto = true, codegen-units = 1`, duplication per ISA simply adds up. Roughly 5-15 KB per hash across scalar + 2-3 variants (estimated).
- Put it inside the same module as the existing feature gates so SIMD code also disappears in the minimal `MODULAR_BUILDS` configuration (no new Cargo feature is needed).

---

## 4. Option catalog

> All speedups are estimates. `n/a` means "no effect for that input class".

### Option 1: SHA-256 / SHA-1 via SHA-NI (x86)

- **Target functions**: `sha256`, `sha1`, `hmac_sha256`, `hmac_sha1`, `pbkdf2_sha256`, `hkdf_sha256`
- **Mechanism**: Intel SHA extensions (`sha256rnds2`, `sha256msg1/2`, `sha1rnds4`, `sha1nexte`, `sha1msg1/2`). Keep the state in 4×128-bit registers and update one 64B block with 2 rounds × 16 instructions. The message schedule is generated by instructions too.
- **Expected speedup (estimated)**: sha256 5-8x / sha1 4-8x (≥4KiB). HMAC does two compressions, so 3-5x. PBKDF2 scales with the iteration count, 3-5x. Even at 440B, blocks dominate, so 3-5x.
- **CPU dependency**: x86_64 with `sha` + `sse4.1` + `ssse3` (Intel Ice Lake/Goldmont+, AMD Zen1+). Unsupported CPUs fall back to scalar.
- **Risks**: bugs in unsafe intrinsics (detectable with test vectors) / the `sha2` crate may already use SHA-NI (**measure first**) / mistakes in state register placement.
- **Implementation cost**: medium-large (SHA-256 ~250 lines, SHA-1 ~200 lines + tests).

### Option 2: Parallel multiple blocks with AVX2

- **Target functions**: `sha512` / `sha384` (message schedule, 4 words in parallel), `blake2b_256` (G function, 4 columns in parallel)
- **Mechanism**: the compression chain itself is serial through feed-forward, so only (a) the message schedule and (b) independent G functions within a round can be parallelized. SHA-512 computes `W[t]` 4 words at a time as vectors. BLAKE2b puts `v[0..4]`, `v[4..8]`, `v[8..12]`, `v[12..16]` into four `__m256i` and runs one round = 4 G's in one instruction group.
- **Expected speedup (estimated)**: sha512/sha384 1.15-1.4x / blake2b_256 2-3x. It does not reach 5x.
- **CPU dependency**: AVX2 (Haswell+). The same implementation is possible on aarch64 with NEON.
- **Risks**: SHA-512 gains little and only adds complexity (low priority). BLAKE2b has `vprolq` only in AVX-512, so on AVX2 rotation becomes shift+xor.
- **Implementation cost**: medium.

### Option 3: SIMD multi-buffer MD5

- **Target functions**: `md5` (later the same shape for `sha1` / `sha256`)
- **Mechanism**: put 8 messages in the 8×32-bit lanes of AVX2 and run each lane's a,b,c,d independently. Only usable for groups of messages of the same length.
- **Expected speedup (estimated)**: 4-6x with 8 in parallel. **But 1.0x for a single message**.
- **CPU dependency**: AVX2 (4-way with the SSE2 version).
- **Risks**: a SQL scalar function is 1 row = 1 message, so **it is unreachable from the current SQL API**. Using it would require separately designing an aggregate or TVF (`md5_batch`). It would probably just add code that is never used.
- **Implementation cost**: large. **On hold (§6)**.

### Option 4: SIMD base64 (AVX2 24-bit conversion)

- **Target functions**: `base64_encode`, `base64_decode`, `base64url_encode`, `base64url_decode`
- **Mechanism**: encoding expands 24B into eight 32-bit lanes, extracts the 6-bit fields with `maddubs`/`mulhi`, and maps them to the ASCII table with `pshufb`. Decoding is the inverse map (ASCII → 6 bits, with range checks to detect invalid characters) + `maddubs` to pack into 12B. Remainders are handled scalar.
- **Expected speedup (estimated)**: encode 3-6x (≥4KiB) / 2-3x at 440B. Decode 3-6x for large inputs, **1.0x for a 16B input** (dominated by call fixed cost).
- **CPU dependency**: SSSE3 (`pshufb`) required; AVX2 for 32B width. aarch64 has a similar implementation with NEON (`tbl`).
- **Risks**: not breaking the existing acceptance rules: whitespace skipping (`strip_ascii_ws`), optional padding (`PAD_INDIFFERENT`), invalid input → `NULL`. A property test with the `base64` crate as an oracle is mandatory.
- **Implementation cost**: medium (own code) / small (if adding the `base64-simd` crate is allowed; whether to add dependencies is up to project policy).

### Option 5: SIMD hex

- **Target functions**: `encode_hex` (every hash output in crypto.rs goes through it), `decode_hex`, the `hex::encode` calls in `crypto_more.rs`
- **Mechanism**: for encoding, read 16B, map high/low nibbles to `'0'-'9','a'-'f'` with `pshufb`, interleave with `punpcklbw`, and write 32B. For decoding, validate 32 ASCII characters into nibbles and pack into 16B with `maddubs` (weights 16,1).
- **Expected speedup (estimated)**: encode 4-8x (≥1KiB), **1.2-1.8x for 32B digests**. Decode 3-6x (large inputs). Since it is the common output path for every hash, the ripple effect is large.
- **CPU dependency**: SSSE3 (`pshufb`). The x86_64 baseline is SSE2, so detection is needed. aarch64 can implement it on the NEON baseline.
- **Risks**: `decode_hex` has the spec "skip ASCII whitespace; odd length or non-hex → `None`". Apply SIMD only to the **no-whitespace fast path** and fall back to the existing scalar code when whitespace exists (same result, just an extra branch). Add an output-equality test against the `hex` crate.
- **Implementation cost**: small-medium.

### Option 6: SIMD kernel for BLAKE3

- **Target functions**: `blake3`
- **Mechanism**: `blake3 1.8.9` already detects SSE2/SSE4.1/AVX2/AVX-512 at runtime and uses them internally. Writing our own kernel would only compete with the crate's latest optimization.
- **Expected speedup (estimated)**: 1.0x (with no extra work). At 440B there is 1 chunk, so SIMD parallelism is 1 and it would not speed up anyway.
- **CPU dependency**: n/a.
- **Risks**: low (not touching it is safest). If there is a loss such as 0.82x, the cause is the hex output or the caller, and option 5 fixes it.
- **Implementation cost**: investigation only (small). **Do not implement**.

### Option 7: ARM crypto instructions (aarch64)

- **Target functions**: `sha256`, `sha1`, `hmac_*`, `crc32`, `sha3_256`, `keccak256`
- **Mechanism**: `sha256h/sha256h2/sha256su0/sha256su1`, `sha1c/h/m/p/su0/su1`, `crc32cx/cw`, and for SHA3 the ARMv8.2 `eor3/rax1/xar/bcax`. NEON is baseline in ARMv8, but the sha2/sha3/crc extensions are optional.
- **Expected speedup (estimated)**: sha256 3-6x / sha1 3-5x / crc32 5-15x / sha3 1.5-2.5x.
- **CPU dependency**: aarch64 + `sha2`/`sha3`/`crc` extensions (Apple M series, Graviton, Snapdragon, etc.).
- **Risks**: **cannot be verified** in the current environment (Windows x86_64). To avoid shipping untested code, CI (an aarch64 runner or QEMU) is a prerequisite. The status of `is_aarch64_feature_detected!` also needs checking.
- **Implementation cost**: medium-large + CI setup.

### Option 8: CPU detection and dispatch with std::arch

- **Target functions**: the foundation for all ISA optimizations (detailed in §3).
- **Mechanism**: implementation selection via `is_x86_feature_detected!` / `is_aarch64_feature_detected!` + `#[target_feature]` + `OnceLock`, with an environment variable for forced fallback.
- **Expected speedup (estimated)**: 1x by itself. But it is the prerequisite for "not crashing on unsupported CPUs" and "being able to test every ISA".
- **CPU dependency**: all.
- **Risks**: more unsafe / a test-matrix explosion (mitigated by forced fallback) / larger code size.
- **Implementation cost**: medium (do it first).

### Option 9: Hardware CRC-32

- **Target functions**: `crc32` (hash_extra)
- **Mechanism**: on x86, interleave three chains of the SSE4.2 `crc32` instruction (8B per instruction, latency 3) and combine them at the end with PCLMULQDQ polynomial folding. Or use PCLMUL folding + Barrett reduction from the start. aarch64 uses `crc32cx`.
- **Expected speedup (estimated)**: 4-15x for large inputs / 2-5x at 440B. Advancing 8B per instruction instead of slicing-by-8 is a big gain.
- **CPU dependency**: SSE4.2 (Nehalem+) + `pclmulqdq` (Westmere+). ARM needs the `crc` extension.
- **Risks**: preserving the initial value `0xFFFFFFFF` and the final XOR, and getting the combination logic right. Existing reference-value tests (`crc32('123456789') = 3421780262`) gate this.
- **Implementation cost**: medium.

### Option 10: SIMD Adler-32

- **Target functions**: `adler32` (hash_extra)
- **Mechanism**: `a` via the horizontal sum of `psadbw`, `b` accumulated with `maddubs` (weighted) + `madd`. Take `% 65521` every 5552 bytes (or a 32B multiple that is vector-safe). SSE2 alone is enough.
- **Expected speedup (estimated)**: 5-10x for large inputs / 2-4x at 440B.
- **CPU dependency**: **always available with SSE2, the x86_64 baseline** (no detection needed). aarch64 has the NEON baseline.
- **Risks**: low (pure arithmetic, with reference-value tests).
- **Implementation cost**: small-medium.

### Option 11: Algebraic transformation + partial SIMD for serial hashes (hash_extra)

- **Target functions**: `djb2`, `djb2_xor`, `sdbm`, `fnv1a_32/64`, `fnv1_32`, `xxhash32`, `murmur3_32`, `crc16_ccitt`, `checksum_xor`
- **Mechanism**:
  - `djb2`/`sdbm` follow the **affine recurrence** `h' = h*B + b` (B=33/65599), so k bytes can be expanded into `h*B^k + Σ b_i·B^(k-1-i) (mod 2^32)`. The inner product in the second half vectorizes with `maddubs`+`madd` (16-bit partial products). Expect 2-4x.
  - `fnv1a` does `h ^= b; h *= p`, with XOR before multiplication, so it is nonlinear. Preserving exact output makes expansion hard; only unrolling (~1.2-1.4x).
  - `xxhash32` packs its 4 independent lanes into one SSE register (`_mm_mullo_epi32` is SSE4.1).
  - `murmur3_32` only SIMD-izes the block k mixing (the hash chain is serial).
  - `crc16_ccitt` uses slicing-by-4 tables, and `checksum_xor` uses AVX2 at 32B per iteration.
- **Expected speedup (estimated)**: djb2/sdbm 2-4x / xxhash32 1.5-2x / murmur3 1.2-1.5x / crc16 1.5-2.5x / checksum_xor 2-3x / fnv 1.2-1.4x.
- **CPU dependency**: SSE2 (xxhash multiplication needs SSE4.1) / AVX2 (xor).
- **Risks**: low. But algebraic transformations **require exact-equality property tests**.
- **Implementation cost**: small-medium.

### Option 12: Short-input specialized path and micro-optimizations of non-hash encoders

- **Target functions**: ≤1 block inputs to `md5`, `sha1`, `sha256`, `blake2b_256`, `keccak_256`, plus `url_encode`, `html_escape`
- **Mechanism**: for ≤55B (MD5/SHA-1) or ≤63B (SHA-256), build the padded single block on the stack and compress once. Skip streaming-state initialization and the loop. For `url_encode`, turn the second-pass branch into a pshufb classification; for `html_escape`, do a 32B SIMD scan.
- **Expected speedup (estimated)**: 1.05-1.2x (nearly meaningless at 440B, aimed at many small values).
- **CPU dependency**: none (pure code cleanup) / SSSE3 (html).
- **Risks**: low.
- **Implementation cost**: small.

---

## 5. Functions where 5x is hard / impossible (honest assessment)

| Function | Realistic pure-function ceiling (estimated) | Reason |
|---|---|---|
| `md5` (single message) | **1.2-1.4x** | The 64-step rotation of a,b,c,d is inherently serial. SIMD only helps "multiple messages" and does nothing for one SQL call |
| `sha3_256` / `keccak256` | **1.3-1.8x** | No widely available dedicated instructions on x86. 24 rounds × serial. Even AVX-512 gains little from packing 25 lanes |
| `blake2b_256` | **2-3x** | A serial chain of 128B blocks. Parallelism only up to 4 G functions |
| `blake3` (440B) | **1.0-1.1x** | The crate is already SIMD + 1 chunk means parallelism 1 |
| `sha384` / `sha512` | **1.2-1.4x** | x86 SHA-NI is for 32-bit SHA-2 only. AVX2 helps the schedule only |
| `fnv1a_32/64`, `fnv1_32` | **1.2-1.4x** | Nonlinear serial `xor → mul` dependency |
| `murmur3_32` | **1.2-1.5x** | Serial hash chain |
| `crc8` | **1.5-2x** | Serial byte-by-byte table lookup |
| `base64_decode` (16B input benchmark) | **~1.0x** | At 16B the SIMD ramp-up and fixed cost dominate |
| hex output of a 32B digest | **1.2-1.8x** | 64 characters is too short to amortize SIMD setup |
| **All functions with a 440B input (SQL level)** | **1.1-1.4x** | As in §2.2, the ~2.8 µs call fixed cost dominates |

Notes:

- "5x" is realistic only for **SHA-NI / SHA1-NI / hardware CRC32 / SIMD Adler-32 / SIMD base64 and hex (large inputs)**.
- md5 loses to sqlean, but **5x is structurally impossible**. Being honest means resetting the goal to 1.2x.
- For blake3, "keeping the status quo is optimal". State explicitly that it will not be touched.

---

## 6. Priority

| Priority | Option | Pure-function effect (estimated) | Cost | Reason |
|---|---|---|---:|---|
| **P0** | Option 8: dispatch foundation | 1x (prerequisite) | Medium | Every option depends on it. Forced fallback ensures testability |
| **P0** | Pure-function benchmark harness | Measurement | Small | As in §2, 5x cannot be judged from SQL benchmarks |
| **P0** | Option 5: hex SIMD | 4-8x (large) / 1.2-1.8x (32B) | Small-medium | The common output path for every hash. Largest ripple effect |
| **P1** | Option 1: SHA-NI | 5-8x | Medium-large | Applies at once to sha256/sha1/HMAC/PBKDF2. The biggest win |
| **P1** | Option 9: hardware CRC32 | 4-15x | Medium | Hardware reliably exceeds 5x |
| **P1** | Option 10: Adler-32 SIMD | 5-10x | Small-medium | Can be written with only the SSE2 baseline (no detection) |
| **P2** | Option 4: base64 SIMD | 3-6x (large) | Medium | Recovers the 0.82x. The 16B decode does not improve |
| **P2** | Option 2: BLAKE2b AVX2 / SHA-512 schedule | 2-3x / 1.2-1.4x | Medium | Only BLAKE2b is worth it |
| **P2** | Option 11: partial SIMD for serial hashes | 1.2-4x | Small-medium | Many functions, but each gain is small |
| **P3** | Option 7: ARM crypto | 3-15x | Medium-large | After aarch64 CI is in place |
| **P3** | Option 12: short-input specialization | 1.05-1.2x | Small | Meaningless at 440B. For many small values |
| **On hold** | Option 3: MD5 multi-buffer | 4-6x (only with 8 messages) | Large | Unusable from the current SQL API. After designing an aggregate/TVF |
| **Rejected** | Option 6: own BLAKE3 kernel | 1.0x | Small | The crate is already optimized |

Implementation order: `P0 (foundation + hex) → P1 (SHA-NI, CRC32, Adler-32) → P2 → P3`.

---

## 7. Verification plan

### 7.1 Correctness

- **Keep all existing vectors**: RFC 1321 (MD5), FIPS 180 (SHA-1/256/384/512), FIPS 202 (SHA3/Keccak), RFC 2202 (HMAC-SHA1), RFC 7693 (BLAKE2b), RFC 5869 (HKDF).
- **New property tests**: for lengths `0..=2048` plus the boundaries `55,56,57,63,64,65,111,112,113,127,128,129,135,136,137,1000,4096`, compare "every forced ISA implementation == scalar".
- Encoding: roundtrip of random bytes + agreement on accept/reject with the `base64` crate as oracle (whitespace mixed in, padding present or not, invalid characters).
- `decode_hex`: whitespace mixed in, odd length, invalid characters, empty string.
- HMAC / PBKDF2 / HKDF: existing vectors + SIMD/scalar comparison (keep PBKDF2 runtime down by reducing the iteration count).
- `constant_time_eq`: identical results across ISAs + code review that there is no early exit.

### 7.2 Performance

- **Create pure-function benchmarks** (e.g. a `tools/bench_hash.py` that hits each function at lengths `{16, 64, 448, 4KiB, 64KiB, 1MiB}`). A self-written loop that avoids adding a dependency like `criterion` is fine.
- Re-measure the SQL level with the existing `tools/bench_compare.py`.
- Verdict: per `PERFORMANCE.md`, **anything below 1.3x is not judged (noise)**.
- Pass conditions for each option:
  1. The pure function reaches its target speedup (the table per option)
  2. No regression at the SQL level
  3. Bit-identical output

### 7.3 CI matrix

| Environment | What is verified |
|---|---|
| x86_64 Linux/Windows | scalar, sse2, sse4.1, avx2 (on supporting runners), sha-ni (on supporting runners) |
| aarch64 Linux | neon (baseline), sha2/crc (on supporting runners) |
| wasm32 | Build only (scalar) |

- Forced fallback (§3.4) always tests "lower ISAs" on any runner.
- "Higher ISAs" require a supporting CPU or QEMU. If unavailable, do not ship that ISA (leave it `unimplemented`).

---

## 8. Risks and open issues

| # | Item | Response |
|---|---|---|
| 1 | The `sha2` crate may already use SHA-NI automatically | **Benchmark the pure function first** (SHA-256: ~200MB/s = scalar, >1.5GB/s = SHA-NI). If already used, shrink option 1 to sha1 and HMAC |
| 2 | The internal implementation of `base64` crate 0.23 (SIMD or not) | Check with benchmarks, then SIMD-ize if needed |
| 3 | No aarch64 test environment | Do not implement option 7 until CI is in place |
| 4 | Whether adding dependencies (`base64-simd` etc.) is allowed | Own intrinsics are the first choice |
| 5 | Code size growth (LTO, codegen-units=1) | Limit variants to 2-3 levels and keep them inside feature gates |
| 6 | AVX-512 downclocking and power concerns | **Out of scope** (estimated benefit < risk) |
| 7 | Memory bandwidth (1MiB+) | Judge 5x with compute-bound 4KiB-256KiB |
| 8 | More unsafe | Isolate in `src/modules/simd/` + debug_assert + all-ISA equality tests |
| 9 | SQL-level improvement at 440B is small | Accept as a premise per §2.2 and put the KPI at the pure-function level |

---

## 9. Summary

- **5x is realistic for**: SHA-NI (sha256/sha1/HMAC/PBKDF2), hardware CRC32, SIMD Adler-32, SIMD base64/hex (large inputs). (All estimated.)
- **5x is impossible for**: md5 (single message), SHA3/Keccak, BLAKE2b, the SHA-512 family, BLAKE3, the FNV family, and SQL-level inputs of 440B in general.
- The best effect for the least investment is the order **P0 (dispatch + benchmark + hex SIMD) → SHA-NI**.
- Every ISA implementation falls back via runtime detection and produces bit-identical output. `target-cpu=native` is not used in distributed builds.
