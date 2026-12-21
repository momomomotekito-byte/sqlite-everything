"""Math function tests for sqlite-everything.

Usage:
  python test/test_math.py [path-to-sqlite_everything.dll]

Loads the built extension into an in-memory SQLite database and checks the
decimal, integer and number-theory helpers against independent Python
references (math, fractions, decimal). Functions that the loaded build does
not provide are skipped. Exits 1 when any check fails.
"""
import math
import os
import re
import sqlite3
import sys
from decimal import Decimal, ROUND_HALF_UP, getcontext
from fractions import Fraction

# Wide context so the exact decimal references keep every digit before the
# extension's own half-away-from-zero rounding is applied at the output scale.
getcontext().prec = 60

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
I64_MIN = -(2 ** 63)
I64_MAX = 2 ** 63 - 1
DLL_NAME = "sqlite_everything.dll"


def find_dll():
    """Locate the extension: CLI argument, env var, cargo target dir, target/."""
    if len(sys.argv) > 1:
        return sys.argv[1]
    env = os.environ.get("SQLITE_EVERYTHING_DLL")
    if env:
        return env
    target_dir = os.environ.get("CARGO_TARGET_DIR")
    config = os.path.join(REPO, ".cargo", "config.toml")
    if not target_dir and os.path.exists(config):
        with open(config, encoding="utf-8") as fh:
            for line in fh:
                match = re.match(r'\s*target-dir\s*=\s*"([^"]+)"', line)
                if match:
                    target_dir = match.group(1)
                    break
    candidates = []
    if target_dir:
        candidates += [os.path.join(target_dir, p, DLL_NAME) for p in ("release", "debug")]
    candidates += [os.path.join(REPO, "target", p, DLL_NAME) for p in ("release", "debug")]
    for path in candidates:
        if os.path.exists(path):
            return path
    sys.exit("DLL not found; pass it as the first argument: python test/test_math.py <dll>")


DLL = find_dll()
con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

try:
    FUNCS = {row[0].lower() for row in con.execute("pragma function_list")}
except sqlite3.DatabaseError:
    FUNCS = None

stats = {"passed": 0, "skipped": 0, "failed": 0}
failures = []


def check(fn, sql, expected, approx=None):
    """Run one assertion; skip it when the loaded build lacks ``fn``."""
    if FUNCS is not None and fn.lower() not in FUNCS:
        stats["skipped"] += 1
        return
    try:
        got = con.execute(sql).fetchone()[0]
    except sqlite3.OperationalError as exc:
        if FUNCS is None and "no such function" in str(exc).lower():
            stats["skipped"] += 1
            return
        stats["failed"] += 1
        failures.append((sql, expected, f"error: {exc}"))
        return
    if expected is None or got is None:
        ok = got == expected
    elif approx is not None:
        ok = abs(got - expected) <= approx * max(1.0, abs(expected))
    else:
        ok = got == expected
    if ok:
        stats["passed"] += 1
    else:
        stats["failed"] += 1
        failures.append((sql, expected, got))


# --- independent references -------------------------------------------------

def is_prime_ref(n):
    """Deterministic Miller-Rabin with the proven 64-bit witness set."""
    if n < 2:
        return False
    for p in (2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37):
        if n % p == 0:
            return n == p
    d, s = n - 1, 0
    while d % 2 == 0:
        d //= 2
        s += 1
    for a in (2, 325, 9375, 28178, 450775, 9780504, 1795265022):
        a %= n
        if a == 0:
            continue
        x = pow(a, d, n)
        if x in (1, n - 1):
            continue
        for _ in range(s - 1):
            x = x * x % n
            if x == n - 1:
                break
        else:
            return False
    return True


def fib_ref(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a


def digit_sum_ref(n):
    return sum(int(c) for c in str(abs(n)))


def digital_root_ref(n):
    return 0 if n == 0 else 1 + (abs(n) - 1) % 9


def to_base_ref(n, base):
    digits = "0123456789abcdefghijklmnopqrstuvwxyz"
    if not 2 <= base <= 36:
        return None
    if n == 0:
        return "0"
    out = []
    neg, n = n < 0, abs(n)
    while n:
        n, r = divmod(n, base)
        out.append(digits[r])
    return ("-" if neg else "") + "".join(reversed(out))


def from_base_ref(text, base):
    if not 2 <= base <= 36:
        return None
    try:
        value = int(text.strip(), base)
    except ValueError:
        return None
    return value if I64_MIN <= value <= I64_MAX else None


def modpow_ref(base, exp, modulus):
    if exp < 0 or modulus <= 0:
        return None
    return pow(base, exp, modulus)


def modinv_ref(a, m):
    if m <= 0:
        return None
    try:
        return pow(a, -1, m)
    except ValueError:
        return None


def binomial_ref(n, k):
    return math.comb(n, k) if n >= 0 and 0 <= k <= n else 0


def permutations_ref(n, k):
    return math.perm(n, k) if n >= 0 and 0 <= k <= n else 0


def int_pow_ref(base, exp):
    if exp < 0:
        return None
    value = base ** exp
    return value if I64_MIN <= value <= I64_MAX else None


def next_pow2_ref(n):
    if n <= 0:
        return 1
    p = 1
    while p < n:
        p <<= 1
    return p if p <= I64_MAX else None


def bit_count_ref(n):
    return bin(n & ((1 << 64) - 1)).count("1")


def sign_ref(x):
    return (x > 0) - (x < 0)


def dec_fmt(value, scale):
    """Render a Decimal at ``scale`` places, rounding half away from zero."""
    return format(value.quantize(Decimal(1).scaleb(-scale), rounding=ROUND_HALF_UP), "f")


def dec_add_ref(a, b, scale):
    return dec_fmt(Decimal(a) + Decimal(b), scale)


def dec_sub_ref(a, b, scale):
    return dec_fmt(Decimal(a) - Decimal(b), scale)


def dec_mul_ref(a, b, scale):
    return dec_fmt(Decimal(a) * Decimal(b), scale)


def round_half_away(fr):
    """Round a Fraction to the nearest integer, ties away from zero."""
    n, d = fr.numerator, fr.denominator
    q, r = divmod(abs(n), d)
    if 2 * r >= d:
        q += 1
    return -q if n < 0 else q


def dec_div_ref(a, b, scale):
    """Exact rational reference: Decimal division at finite precision rounds."""
    mantissa = round_half_away(Fraction(Decimal(a)) / Fraction(Decimal(b)) * 10 ** scale)
    digits = str(abs(mantissa)).rjust(scale + 1, "0")
    body = digits[:-scale] + "." + digits[-scale:] if scale else digits
    return ("-" if mantissa < 0 else "") + body


def dec_round_ref(x, scale):
    # The extension rounds the shortest round-trip decimal representation.
    return dec_fmt(Decimal(repr(x)), scale)


# --- decimal string arithmetic ----------------------------------------------

dec_cases = [
    ("dec_add", "dec_add('0.1', '0.2', 2)", dec_add_ref("0.1", "0.2", 2)),
    ("dec_add", "dec_add('0.19', '0.01', 1)", dec_add_ref("0.19", "0.01", 1)),
    # 0.25 at scale 1 is a tie: half away from zero gives 0.3 (not 0.2).
    ("dec_add", "dec_add('0.25', '0', 1)", dec_add_ref("0.25", "0", 1)),
    ("dec_add", "dec_add('-0.15', '0', 1)", dec_add_ref("-0.15", "0", 1)),
    ("dec_add", "dec_add('1e3', '1', 0)", dec_add_ref("1e3", "1", 0)),
    ("dec_add", "dec_add('.5', '.5', 0)", dec_add_ref(".5", ".5", 0)),
    ("dec_sub", "dec_sub('1.00', '0.30', 2)", dec_sub_ref("1.00", "0.30", 2)),
    ("dec_sub", "dec_sub('1', '0.005', 2)", dec_sub_ref("1", "0.005", 2)),
    ("dec_sub", "dec_sub('-2.5', '-1.5', 1)", dec_sub_ref("-2.5", "-1.5", 1)),
    ("dec_mul", "dec_mul('1.5', '2.0', 2)", dec_mul_ref("1.5", "2.0", 2)),
    ("dec_mul", "dec_mul('1.234', '5.678', 2)", dec_mul_ref("1.234", "5.678", 2)),
    ("dec_mul", "dec_mul('-2.5', '4', 1)", dec_mul_ref("-2.5", "4", 1)),
    ("dec_div", "dec_div('1', '3', 4)", dec_div_ref("1", "3", 4)),
    ("dec_div", "dec_div('2', '3', 2)", dec_div_ref("2", "3", 2)),
    ("dec_div", "dec_div('1', '7', 6)", dec_div_ref("1", "7", 6)),
    ("dec_div", "dec_div('1', '2', 0)", dec_div_ref("1", "2", 0)),
    ("dec_div", "dec_div('-1', '8', 3)", dec_div_ref("-1", "8", 3)),
    ("dec_div", "dec_div('-1', '2', 0)", dec_div_ref("-1", "2", 0)),
]
for _fn, _sql, _expected in dec_cases:
    check(_fn, f"select {_sql}", _expected)

# Invalid literals and division by zero return NULL.
check("dec_add", "select dec_add('abc', '1', 2)", None)
check("dec_add", "select dec_add('1e', '1', 2)", None)
check("dec_div", "select dec_div('1', '0', 2)", None)

# dec_round takes a REAL; shortest-repr parsing means 1.005 -> 1.01.
for _x, _scale in [(1.2345, 2), (1.005, 2), (-2.5, 0), (2.675, 2), (5, 2)]:
    check("dec_round", f"select dec_round({_x!r}, {_scale})", dec_round_ref(_x, _scale))
check("dec_round", "select dec_round(1e308 * 10, 2)", None)

# --- real-valued helpers ----------------------------------------------------

for _part, _whole in [(1, 4), (50, 200), (1, 3), (2.5, 10)]:
    check("pct", f"select pct({_part}, {_whole})", _part / _whole * 100.0, approx=1e-9)
check("pct", "select pct(1, 0)", None)

for _x, _lo, _hi in [(5, 0, 3), (-1, 0, 3), (2.5, 0, 3), (5, 0, 10)]:
    check("clamp", f"select clamp({_x}, {_lo}, {_hi})", min(max(_x, _lo), _hi), approx=1e-12)
check("clamp", "select clamp(5, 10, 0)", None)

for _a, _b in [(10, 4), (-7, 2), (1, 3)]:
    check("safe_div", f"select safe_div({_a}, {_b})", _a / _b, approx=1e-12)
check("safe_div", "select safe_div(1, 0)", None)

# --- integer number theory --------------------------------------------------

for _a, _b in [(12, 18), (-12, 18), (0, 0), (1071, 462)]:
    check("gcd", f"select gcd({_a}, {_b})", math.gcd(_a, _b))

for _a, _b in [(4, 6), (21, 6), (0, 7)]:
    check("lcm", f"select lcm({_a}, {_b})", math.lcm(_a, _b))
# lcm(i64::MAX, 2) overflows i64 -> NULL.
check("lcm", "select lcm(9223372036854775807, 2)", None)

for _n in [2, 97, 561, 1000000007, 3000000021, 2305843009213693951, 1, -7]:
    check("is_prime", f"select is_prime({_n})", 1 if is_prime_ref(_n) else 0)

for _n in [0, 5, 10, 20]:
    check("factorial", f"select factorial({_n})", math.factorial(_n))
check("factorial", "select factorial(21)", None)

for _n in [0, 1, 10, 50, 92]:
    check("fib", f"select fib({_n})", fib_ref(_n))
check("fib", "select fib(93)", None)

for _b, _e, _m in [(2, 10, 1000), (3, 0, 7), (-2, 3, 5), (123, 45, 1), (0, 0, 7)]:
    check("modpow", f"select modpow({_b}, {_e}, {_m})", modpow_ref(_b, _e, _m))
check("modpow", "select modpow(2, -1, 5)", None)
check("modpow", "select modpow(2, 3, 0)", None)

for _a, _m in [(3, 11), (4, 6), (1, 1), (17, 3120)]:
    check("modinv", f"select modinv({_a}, {_m})", modinv_ref(_a, _m))
check("modinv", "select modinv(3, 0)", None)

for _n, _k in [(5, 2), (10, 3), (0, 0), (5, 6), (-1, 2)]:
    check("binomial", f"select binomial({_n}, {_k})", binomial_ref(_n, _k))

for _n, _k in [(5, 2), (10, 3), (3, 4), (0, 0)]:
    check("permutations", f"select permutations({_n}, {_k})", permutations_ref(_n, _k))

# --- base conversion and digit helpers --------------------------------------

for _n, _base in [(255, 16), (-8, 2), (0, 10), (123456789, 36), (-1, 3)]:
    check("to_base", f"select to_base({_n}, {_base})", to_base_ref(_n, _base))
check("to_base", "select to_base(5, 1)", None)

for _s, _base in [("ff", 16), ("-1000", 2), ("zz", 10), ("  +FF  ", 16), ("", 10), ("101", 2)]:
    _literal = "'" + _s.replace("'", "''") + "'"
    check("from_base", f"select from_base({_literal}, {_base})", from_base_ref(_s, _base))

for _n in [1234, -987, 0]:
    check("digit_sum", f"select digit_sum({_n})", digit_sum_ref(_n))
for _n in [9875, 0, -9875, 1234]:
    check("digital_root", f"select digital_root({_n})", digital_root_ref(_n))

for _x in [-42, 0, 7, -0.5, 2.5, -0.0]:
    check("sign", f"select sign({_x!r})", sign_ref(_x))

# --- integer / bit helpers --------------------------------------------------

for _b, _e in [(2, 10), (-2, 63), (3, 5), (0, 0)]:
    check("int_pow", f"select int_pow({_b}, {_e})", int_pow_ref(_b, _e))
check("int_pow", "select int_pow(2, 63)", None)
check("int_pow", "select int_pow(2, -1)", None)

for _n in [64, 0, -8, 1, 6]:
    check("is_pow2", f"select is_pow2({_n})", 1 if _n > 0 and _n & (_n - 1) == 0 else 0)

for _n in [5, 0, 1, 8, 9]:
    check("next_pow2", f"select next_pow2({_n})", next_pow2_ref(_n))
# 2^62 + 1 rounds up to 2^63, which does not fit in i64 -> NULL.
check("next_pow2", "select next_pow2(4611686018427387905)", None)

for _n in [255, -1, 0, 5]:
    check("bit_count", f"select bit_count({_n})", bit_count_ref(_n))

# --- summary ----------------------------------------------------------------

print(f"DLL: {DLL}")
print(f"passed: {stats['passed']}, skipped: {stats['skipped']}, failed: {stats['failed']}")
for _sql, _expected, _got in failures:
    print(f"FAIL  {_sql}\n   expected: {_expected!r}\n   got:      {_got!r}")
sys.exit(1 if stats["failed"] else 0)
