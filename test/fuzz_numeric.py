"""Fuzz numeric / date / statistics SQL functions with extreme inputs.

Feeds NaN/Inf/huge/negative/empty/boundary values (bound as ``?`` parameters so
floating-point specials survive) into every numeric, temporal and statistical
function the loaded build provides, looking for Rust panics or a crash.

A Rust panic surfaces as ``sqlite3.OperationalError('unwinding panic')``, so it
is recorded instead of killing the run. Every case is written to a small log
file with ``flush()`` *before* it runs, so if the process aborts the offending
function and arguments can still be recovered from the last logged line.

Usage:
  python test/fuzz_numeric.py <path-to-sqlite_everything.dll> [rounds]

Environment:
  FUZZ_SEED   integer seed for reproducible runs (default 12345)
"""
import math
import os
import random
import sqlite3
import sys
import tempfile
import threading

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join("target", "release", "sqlite_everything.dll")
ROUNDS = int(sys.argv[2]) if len(sys.argv) > 2 else 5000
SEED = int(os.environ.get("FUZZ_SEED", "12345"))
CASE_TIMEOUT = 5.0       # seconds per query before we treat it as a hang
MAX_TIMEOUTS = 5        # give up after this many suspicious hangs
I64_MIN = -(2 ** 63)
I64_MAX = 2 ** 63 - 1

LOG_PATH = os.path.join(tempfile.gettempdir(), "fuzz_numeric_last.log")


def connect():
    con = sqlite3.connect(":memory:", check_same_thread=False)
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    return con


CON = connect()

# ---------------------------------------------------------------------------
# Functions to hit: (name, argument count). Arities were confirmed against
# pragma_function_list of the built DLL; anything missing in a given build is
# skipped at startup.
# ---------------------------------------------------------------------------
CASES = [
    # number theory / integer math
    ("gcd", 2), ("lcm", 2), ("factorial", 1), ("binomial", 2), ("is_prime", 1),
    ("prime_factors", 1), ("permutations", 2), ("isqrt", 1), ("int_pow", 2),
    ("next_pow2", 1), ("is_pow2", 1), ("divisor_count", 1), ("divisor_sum", 1),
    ("euler_totient", 1), ("modpow", 3), ("modinv", 2), ("fib", 1),
    ("collatz_steps", 1), ("digit_sum", 1), ("digital_root", 1),
    ("bit_count", 1), ("signum", 1), ("sign", 1),
    # floating point helpers / rounding
    ("clamp", 3), ("safe_div", 2), ("pct", 2), ("round", 2),
    ("normalize_minmax", 3), ("zscore", 3), ("ewma", 2),
    ("ieee754_bits", 1), ("ieee754_exponent", 1), ("ieee754_from_bits", 1),
    ("ieee754_is_subnormal", 1), ("ieee754_mantissa", 1), ("ieee754_next", 1),
    ("ieee754_prev", 1), ("ieee754_sign", 1), ("ieee754_ulp", 1),
    ("ieee754_from_parts", 3), ("ieee754_to_blob", 1),
    # base conversion
    ("to_base", 2), ("from_base", 2), ("to_roman", 1), ("from_roman", 1),
    # statistics
    ("percentile", 2), ("median", 1), ("median_abs_dev", 1), ("stddev", 1),
    ("variance", 1), ("skewness", 1), ("kurtosis", 1), ("mode", 1),
    ("corr", 2), ("covar", 2), ("product", 1),
    ("list_quantile", 2), ("list_median", 1), ("list_stddev", 1),
    ("list_variance", 1), ("list_mad", 1), ("running_percentile", 2),
    ("running_median", 1), ("running_iqr", 1), ("batch_median", 1),
    ("batch_percentile", 2), ("batch_stddev", 1), ("cume_dist_x", 1),
    ("percent_rank_x", 1), ("rank_x", 1), ("ntile_x", 2), ("dense_rank_x", 1),
    # finance
    ("cagr", 3), ("irr", 1), ("npv", 2), ("present_value", 3),
    ("future_value", 4), ("compound_interest", 3), ("effective_rate", 2),
    ("discount_factor", 2), ("rule_of_72", 1), ("break_even", 3),
    ("loan_payment", 3), ("amortization_interest", 4), ("simple_interest", 3),
    ("real_return", 2),
    # money
    ("money_parse", 1), ("money_fmt", 2), ("money_round", 2),
    ("money_to_cents", 1), ("money_from_cents", 1), ("money_allocate", 2),
    ("money_split", 2),
    # date / time (second-based timestamps)
    ("add_days", 2), ("add_months", 2), ("add_seconds", 2),
    ("date_in_offset", 2), ("date_trunc", 2), ("day_of_week", 1),
    ("days_between", 2), ("days_in_month", 1), ("epoch_day", 1),
    ("hours_between", 2), ("seconds_between", 2), ("to_millis", 1),
    ("to_seconds", 1), ("parse_time", 1), ("timestamp_diff_human", 2),
    ("time_bucket", 2), ("time_bucket_ms", 2), ("iso_week", 1),
    ("week_number", 1), ("quarter_of_year", 1), ("now_unix", 0),
    # 64-bit wrappers
    ("uint64_add", 2), ("uint64_div", 2), ("uint64_mul", 2),
    ("uint64_sub", 2), ("uint64_from_hex", 1), ("i64_to_uint64", 1),
    ("uint64_to_i64", 1),
]

HUGE_DIGITS = "9" * 400
# Every value is bound as a ``?`` parameter, never spliced into SQL.
VALUES = [
    0, -0.0, 1, -1, 2, 0.5, -0.5,
    1e308, -1e308, 1e-308, -1e-308, 5e-324,
    float("inf"), float("-inf"), float("nan"),
    I64_MIN, I64_MAX, I64_MIN + 1, I64_MAX - 1, 1e18, -1e18,
    # numeric-looking text
    "0", "-0", "1e308", "-1e308", "inf", "-inf", "nan", "NaN", "Infinity",
    HUGE_DIGITS, "-" + HUGE_DIGITS, "9223372036854775808", "18446744073709551616",
    "",
    "   ",
    "abc",
    "null",
    "2024-02-29",
    "1970-01-01",
    "9999-12-31T23:59:59Z",
    "-9999-01-01T00:00:00Z",
    None,
    b"\x00\xff\x7f\x80",
]


def pick_args(rng, arity):
    """Random extreme arguments; sometimes force all of them to one value."""
    if arity and rng.random() < 0.25:
        value = rng.choice(VALUES)
        return [value] * arity
    return [rng.choice(VALUES) for _ in range(arity)]


def call(sql, args):
    """Run one query with a watchdog. Returns (status, message)."""
    global CON
    box = {}

    def work():
        try:
            CON.execute(sql, args).fetchall()
            box["status"] = "ok"
        except sqlite3.OperationalError as exc:
            text = str(exc)
            if "unwinding panic" in text or "panicked" in text:
                box["status"] = "panic"
            else:
                box["status"] = "rejected"
            box["message"] = text
        except sqlite3.Error as exc:
            box["status"] = "rejected"
            box["message"] = str(exc)
        except (OverflowError, ValueError) as exc:  # un-bindable Python value
            box["status"] = "rejected"
            box["message"] = f"bind: {exc}"

    thread = threading.Thread(target=work, daemon=True)
    thread.start()
    thread.join(CASE_TIMEOUT)
    if thread.is_alive():
        # Abandon the stuck thread and its connection; reopen for the next case.
        CON = connect()
        return "timeout", f">{CASE_TIMEOUT}s"
    return box.get("status", "rejected"), box.get("message", "")


def main():
    rng = random.Random(SEED)

    # Keep only functions this build actually provides, with matching arity.
    available = dict(CON.execute("select name, narg from pragma_function_list").fetchall())
    cases = [(fn, arity) for fn, arity in CASES if available.get(fn) == arity]
    if not cases:
        sys.exit("no fuzzable numeric functions found in this build")

    log = open(LOG_PATH, "w", encoding="utf-8")
    print(f"dll={DLL}")
    print(f"rounds={ROUNDS} seed={SEED} cases={len(cases)} watch_log={LOG_PATH}", flush=True)

    ok = rejected = 0
    panics = []      # (round, fn, args, message)
    timeouts = 0
    for n in range(1, ROUNDS + 1):
        fn, arity = rng.choice(cases)
        args = pick_args(rng, arity)
        placeholders = ", ".join("?" * arity)
        sql = f"select {fn}({placeholders})"

        # Flush BEFORE running: if the process dies, this is the last line.
        log.write(f"#{n} {sql} args={args!r}\n")
        log.flush()

        status, message = call(sql, args)
        if status == "ok":
            ok += 1
        elif status == "panic":
            panics.append((n, fn, args, message))
            print(f"PANIC #{n} {sql} args={args!r}: {message}", flush=True)
            log.write(f"PANIC #{n} {message}\n")
            log.flush()
        else:
            rejected += 1
            if status == "timeout":
                timeouts += 1
                print(f"TIMEOUT #{n} {sql} args={args!r} ({message})", flush=True)
                log.write(f"TIMEOUT #{n}\n")
                log.flush()
                if timeouts >= MAX_TIMEOUTS:
                    print("too many timeouts, stopping", flush=True)
                    break

        if n % 250 == 0:
            print(f"  {n}/{ROUNDS} ok={ok} rejected={rejected} panics={len(panics)}", flush=True)

    log.close()

    for n, fn, args, message in panics:
        placeholders = ", ".join("?" * len(args))
        print(f"REPRO #{n}: select {fn}({placeholders})  args={args!r}  -> {message}")

    if panics:
        print(f"パニック {len(panics)} 件")
    else:
        print("パニック 0")
    print(f"rounds={ROUNDS} ok={ok} rejected={rejected} panics={len(panics)}")
    sys.exit(1 if panics or timeouts else 0)


if __name__ == "__main__":
    main()
