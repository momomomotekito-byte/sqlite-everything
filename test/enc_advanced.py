#!/usr/bin/env python3
"""End-to-end tests for the advanced `enc_*` functions.

Usage:
    python test/enc_advanced.py <path-to-sqlite_everything.dll>

Covers HKDF and AES key wrap against their RFC vectors, AEAD round trips and
tamper rejection, Shamir secret sharing, CSPRNG output, constant-time
comparison, Argon2id/PBKDF2, passphrase strength, encrypted-file header
inspection and secure erasure.
"""

import json
import os
import sqlite3
import sys
import tempfile

DLL = sys.argv[1]
CON = sqlite3.connect(":memory:")
CON.enable_load_extension(True)
CON.load_extension(DLL)
CON.enable_load_extension(False)

PASSED = 0
FAILED = []


def scalar(sql, *args):
    return CON.execute(sql, args).fetchone()[0]


def check(name, sql, expected, *args):
    global PASSED
    try:
        got = scalar(sql, *args)
        assert got == expected, f"got {got!r}, expected {expected!r}"
        PASSED += 1
        print("PASS  " + name)
    except Exception as exc:  # noqa: BLE001 - test harness
        FAILED.append((name, exc))
        print(f"FAIL  {name}: {exc}")


# ---------------------------------------------------------------------------
# HKDF-SHA256 (RFC 5869 test case 1)
# ---------------------------------------------------------------------------
check(
    "hkdf_rfc5869_case1",
    "select enc_hkdf(x'0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', "
    "x'000102030405060708090a0b0c', x'f0f1f2f3f4f5f6f7f8f9', 42)",
    "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865",
)
check(
    "hkdf_empty_salt_is_zero_salt",
    "select enc_hkdf('ikm', '', 'info', 32)",
    scalar("select enc_hkdf('ikm', x'0000000000000000000000000000000000000000000000000000000000000000', 'info', 32)"),
)
check("hkdf_length", "select length(enc_hkdf('k', 's', 'i', 100))", 200)
check("hkdf_rejects_zero_length", "select enc_hkdf('k', 's', 'i', 0)", None)
check("hkdf_rejects_over_255_blocks", "select enc_hkdf('k', 's', 'i', 8161)", None)

# ---------------------------------------------------------------------------
# AES key wrap (RFC 3394 section 4.1)
# ---------------------------------------------------------------------------
KW_KEK = "000102030405060708090A0B0C0D0E0F"
KW_KEY = "00112233445566778899AABBCCDDEEFF"
KW_OUT = "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"
check("kw_wrap_rfc3394", "select enc_kw_wrap(?, ?)", KW_OUT, KW_KEK, KW_KEY)
check("kw_unwrap_rfc3394", "select enc_kw_unwrap(?, ?)", KW_KEY.lower(), KW_KEK, KW_OUT)
check("kw_unwrap_rejects_bad_kek", "select enc_kw_unwrap(?, ?)", None, "11" * 16, KW_OUT)
check("kw_wrap_short_key", "select enc_kw_wrap(?, '0011')", None, KW_KEK)
check("kw_wrap_bad_kek_len", "select enc_kw_wrap('0011', ?)", None, KW_KEY)

# ---------------------------------------------------------------------------
# AEAD (AES-256-CTR + HMAC-SHA256)
# ---------------------------------------------------------------------------
check(
    "aead_roundtrip",
    "select enc_aead_decrypt('app-key', enc_aead_encrypt('app-key', 'hello aead', 'hdr'), 'hdr')",
    "hello aead",
)
check(
    "aead_rejects_wrong_aad",
    "select enc_aead_decrypt('app-key', enc_aead_encrypt('app-key', 'hello', 'hdr'), 'other')",
    None,
)
check(
    "aead_rejects_wrong_key",
    "select enc_aead_decrypt('wrong', enc_aead_encrypt('app-key', 'hello', ''), '')",
    None,
)
check(
    "aead_rejects_short_input",
    "select enc_aead_decrypt('k', '0011', '')",
    None,
)
_sealed = scalar("select enc_aead_encrypt('k', 'payload', '')")
_tampered = _sealed[:40] + ("%02x" % ((int(_sealed[40:42], 16) ^ 1))) + _sealed[42:]
check("aead_rejects_tampered", "select enc_aead_decrypt('k', ?, '')", None, _tampered)
check(
    "aead_two_calls_differ",
    "select enc_aead_encrypt('k', 'x', '') = enc_aead_encrypt('k', 'x', '')",
    0,
)

# ---------------------------------------------------------------------------
# Shamir secret sharing
# ---------------------------------------------------------------------------
_shares = json.loads(scalar("select enc_shamir_split('master secret', 5, 3)"))
check("shamir_share_count", "select ?", 5, len(_shares))
check(
    "shamir_combine_threshold",
    "select enc_shamir_combine(?)",
    "master secret",
    json.dumps([_shares[0], _shares[2], _shares[4]]),
)
check(
    "shamir_combine_other_threshold",
    "select enc_shamir_combine(?)",
    "master secret",
    json.dumps([_shares[1], _shares[3], _shares[2]]),
)
check(
    "shamir_below_threshold_differs",
    "select enc_shamir_combine(?) = 'master secret'",
    0,
    json.dumps([_shares[0], _shares[1]]),
)
check("shamir_rejects_k_gt_n", "select enc_shamir_split('s', 2, 3)", None)
check("shamir_rejects_bad_json", "select enc_shamir_combine('not json')", None)

# ---------------------------------------------------------------------------
# CSPRNG and constant-time comparison
# ---------------------------------------------------------------------------
check("random_length", "select length(enc_random(16))", 32)
check("random_differs", "select enc_random(16) = enc_random(16)", 0)
check("random_rejects_zero", "select enc_random(0)", None)
check("ct_eq_equal", "select enc_ct_eq('abc', 'abc')", 1)
check("ct_eq_different", "select enc_ct_eq('abc', 'abd')", 0)
check("ct_eq_length", "select enc_ct_eq('a', 'ab')", 0)
check("ct_eq_blob", "select enc_ct_eq(x'00ff', x'00ff')", 1)

# ---------------------------------------------------------------------------
# KDFs
# ---------------------------------------------------------------------------
check(
    "pbkdf2_rfc7914_vector",
    "select enc_pbkdf2('password', 'salt', 1, 32)",
    "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
)
check(
    "pbkdf2_deterministic",
    "select enc_pbkdf2('p', 's', 10, 16) = enc_pbkdf2('p', 's', 10, 16)",
    1,
)
check("pbkdf2_length", "select length(enc_pbkdf2('p', 's', 10, 24))", 48)
check(
    "argon2id_deterministic",
    "select enc_argon2id('p', 'saltsalt', 64, 1, 32) = enc_argon2id('p', 'saltsalt', 64, 1, 32)",
    1,
)
check("argon2id_length", "select length(enc_argon2id('p', 'saltsalt', 64, 1, 16))", 32)
check("argon2id_short_salt", "select enc_argon2id('p', 'short', 64, 1, 16)", None)

# ---------------------------------------------------------------------------
# Passphrase strength
# ---------------------------------------------------------------------------
_weak = json.loads(scalar("select enc_passphrase_strength('aaaa')"))
_strong = json.loads(scalar("select enc_passphrase_strength('Tr0ub4dor&3-Correct-Horse')"))
check("strength_weak_level", "select ?", "weak", _weak["level"])
check("strength_weak_low_entropy", "select ?", 1, int(_weak["entropy_bits"] < 28))
check("strength_strong_level", "select ?", 1, int(_strong["entropy_bits"] >= 72))
check("strength_classes", "select ?", 4, _strong["classes"])
check("strength_has_note", "select ?", 1, int(bool(_weak["note"])))

# ---------------------------------------------------------------------------
# Encrypted-file header and secure erasure
# ---------------------------------------------------------------------------
with tempfile.TemporaryDirectory() as tmp:
    plain = os.path.join(tmp, "plain.txt")
    with open(plain, "w", encoding="utf-8") as fh:
        fh.write("header test payload")
    enc = os.path.join(tmp, "plain.txt.enc")
    check("file_encrypt", "select enc_file_encrypt(?, ?, 'pw')", 1, plain, enc)
    header = json.loads(scalar("select enc_file_header(?)", enc))
    check("header_format", "select ?", "SQEF1", header["format"])
    check("header_version", "select ?", 1, header["version"])
    check("header_salt_len", "select ?", 16, len(bytes.fromhex(header["salt_hex"])))
    check("header_iv_len", "select ?", 16, len(bytes.fromhex(header["base_iv_hex"])))
    check("header_file_size", "select ?", 1, int(header["file_size"] > 0))
    dec = os.path.join(tmp, "plain.out")
    check("file_decrypt", "select enc_file_decrypt(?, ?, 'pw')", 1, enc, dec)
    check("file_roundtrip", "select ?", "header test payload", open(dec, encoding="utf-8").read())
    check("header_rejects_plain_file", "select enc_file_header(?)", None, plain)
    check("header_missing_file", "select enc_file_header(?)", None, os.path.join(tmp, "nope"))
    check("shred_deletes", "select enc_shred(?)", 1, enc)
    check("shred_removed", "select ?", False, os.path.exists(enc))
    check("shred_missing_file", "select enc_shred(?)", None, os.path.join(tmp, "nope"))

print(f"\npassed: {PASSED}, failed: {len(FAILED)}")
sys.exit(1 if FAILED else 0)
