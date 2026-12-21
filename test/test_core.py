r"""Core integration tests for the sqlite-everything extension.

Usage:
    python test/test_core.py [path/to/sqlite_everything.dll]

The DLL path can also be set with the SQLITE_EVERYTHING_DLL environment
variable. Without either, the prebuilt release DLL is used:
    C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll

Every assertion is guarded by `pragma_function_list`: if the function is not
registered in this build the assertion is skipped instead of failing, so the
suite also works against slim/modular builds. Expected values are computed
independently in Python rather than copied from the extension output.

Exit status:
    0 - all executed assertions passed (skips are allowed)
    1 - at least one assertion failed

The final line of output is always:
    passed: N, skipped: M, failed: K
"""

import base64
import hashlib
import json
import math
import os
import re
import sqlite3
import statistics
import sys
import time
from decimal import Decimal

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)

EARTH_RADIUS_M = 6371000.0


# --- independent reference implementations ---------------------------------

def py_slugify(text):
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")


def py_levenshtein(a, b):
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(
                min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb))
            )
        prev = cur
    return prev[-1]


def py_jaro(s1, s2):
    if s1 == s2:
        return 1.0
    l1, l2 = len(s1), len(s2)
    if not l1 or not l2:
        return 0.0
    match_dist = max(l1, l2) // 2 - 1
    match_dist = max(match_dist, 0)
    m1 = [False] * l1
    m2 = [False] * l2
    matches = 0
    for i in range(l1):
        for j in range(max(0, i - match_dist), min(i + match_dist + 1, l2)):
            if not m2[j] and s1[i] == s2[j]:
                m1[i] = m2[j] = True
                matches += 1
                break
    if not matches:
        return 0.0
    transpositions = 0
    k = 0
    for i in range(l1):
        if m1[i]:
            while not m2[k]:
                k += 1
            if s1[i] != s2[k]:
                transpositions += 1
            k += 1
    transpositions //= 2
    return (
        matches / l1 + matches / l2 + (matches - transpositions) / matches
    ) / 3.0


def py_is_prime(n):
    if n < 2:
        return False
    if n % 2 == 0:
        return n == 2
    d = 3
    while d * d <= n:
        if n % d == 0:
            return False
        d += 2
    return True


def py_haversine(lat1, lon1, lat2, lon2):
    phi1, phi2 = math.radians(lat1), math.radians(lat2)
    dphi = math.radians(lat2 - lat1)
    dlambda = math.radians(lon2 - lon1)
    a = (
        math.sin(dphi / 2) ** 2
        + math.cos(phi1) * math.cos(phi2) * math.sin(dlambda / 2) ** 2
    )
    return 2 * EARTH_RADIUS_M * math.asin(math.sqrt(a))


def py_json_get(doc, path):
    value = json.loads(doc)
    for part in path.split("."):
        value = value[int(part)] if isinstance(value, list) else value[part]
    return value


def py_percentile(values, p):
    """Linear-interpolation percentile (same definition as numpy's default)."""
    xs = sorted(values)
    pos = (len(xs) - 1) * p / 100.0
    lo, hi = math.floor(pos), math.ceil(pos)
    if lo == hi:
        return xs[lo]
    return xs[lo] + (xs[hi] - xs[lo]) * (pos - lo)


def py_split_part(text, sep, index):
    parts = text.split(sep)
    return parts[index - 1] if index > 0 else parts[index]


def matches(got, expected):
    if isinstance(expected, float):
        return got is not None and math.isclose(
            float(got), expected, rel_tol=1e-9, abs_tol=1e-9
        )
    return got == expected


# --- assertion runner -------------------------------------------------------

class Runner:
    def __init__(self, con):
        self.con = con
        self.passed = 0
        self.skipped = 0
        self.failed = 0
        self.failures = []
        self._functions = None

    def has_function(self, name):
        if self._functions is None:
            self._functions = {
                row[0]
                for row in self.con.execute(
                    "select distinct name from pragma_function_list"
                )
            }
        return name in self._functions

    def _skip_or_run(self, name, label):
        if not self.has_function(name):
            self.skipped += 1
            print(f"SKIP: {label} ({name} not registered in this build)")
            return None
        return label

    def _fetch(self, label, sql, expected, params):
        try:
            row = self.con.execute(sql, params).fetchone()
        except sqlite3.Error as exc:
            self.failed += 1
            self.failures.append((label, expected, f"sqlite error: {exc}"))
            return None
        return row[0] if row is not None else None

    def check(self, name, sql, expected, label=None, params=()):
        label = label or f"{name}: {sql}"
        if self._skip_or_run(name, label) is None:
            return
        got = self._fetch(label, sql, expected, params)
        if matches(got, expected):
            self.passed += 1
        else:
            self.failed += 1
            self.failures.append((label, expected, got))

    def check_pred(self, name, sql, predicate, label=None, params=()):
        label = label or f"{name}: {sql}"
        if self._skip_or_run(name, label) is None:
            return
        got = self._fetch(label, sql, "<predicate>", params)
        try:
            ok = bool(predicate(got))
        except Exception:  # a malformed value is a failure, not a crash
            ok = False
        if ok:
            self.passed += 1
        else:
            self.failed += 1
            self.failures.append((label, "<predicate>", got))

    def report(self):
        for label, expected, got in self.failures:
            print(f"FAIL: {label}")
            print(f"  expected: {expected!r}")
            print(f"  got:      {got!r}")
        print(
            f"passed: {self.passed}, skipped: {self.skipped}, "
            f"failed: {self.failed}"
        )
        return 0 if self.failed == 0 else 1


# --- tests ------------------------------------------------------------------

def main():
    dll = (
        sys.argv[1]
        if len(sys.argv) > 1
        else os.environ.get("SQLITE_EVERYTHING_DLL", DEFAULT_DLL)
    )
    if not os.path.exists(dll):
        print(f"DLL not found: {dll}", file=sys.stderr)
        print("passed: 0, skipped: 0, failed: 1")
        return 1

    con = sqlite3.connect(":memory:")
    try:
        con.enable_load_extension(True)
        con.load_extension(dll)
    except sqlite3.Error as exc:
        print(f"failed to load {dll}: {exc}", file=sys.stderr)
        print("passed: 0, skipped: 0, failed: 1")
        return 1
    finally:
        con.enable_load_extension(False)

    r = Runner(con)

    # --- meta ---------------------------------------------------------------
    r.check_pred(
        "sx_version",
        "select sx_version()",
        lambda v: isinstance(v, str)
        and re.fullmatch(r"\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?", v) is not None,
        "sx_version() returns a semver-like string",
    )
    r.check_pred(
        "sx_help",
        "select sx_help()",
        lambda v: isinstance(v, str) and "sqlite-everything" in v,
        "sx_help() mentions the extension name",
    )

    # --- text ---------------------------------------------------------------
    sample = "  Hello,   World!\t "
    r.check("slugify", "select slugify(?)", py_slugify(sample), params=(sample,))
    r.check(
        "normalize_ws",
        "select normalize_ws(?)",
        " ".join(sample.split()),
        params=(sample,),
    )
    r.check("reverse", "select reverse('abc')", "abc"[::-1])
    r.check("reverse", "select reverse('hello world')", "hello world"[::-1])
    r.check("truncate", "select truncate('abcdef', 3)", "abcdef"[:3])
    r.check("truncate", "select truncate('あいうえお', 2)", "あいうえお"[:2])
    r.check(
        "split_part",
        "select split_part('a,b,c', ',', 2)",
        py_split_part("a,b,c", ",", 2),
    )
    r.check(
        "split_part",
        "select split_part('a,b,c', ',', -1)",
        py_split_part("a,b,c", ",", -1),
    )
    r.check(
        "levenshtein",
        "select levenshtein('kitten', 'sitting')",
        py_levenshtein("kitten", "sitting"),
    )
    r.check(
        "levenshtein",
        "select levenshtein('abc', 'abc')",
        py_levenshtein("abc", "abc"),
    )
    r.check("jaro", "select jaro('martha', 'marhta')", py_jaro("martha", "marhta"))
    r.check("jaro", "select jaro('abc', 'abc')", py_jaro("abc", "abc"))

    # --- crypto / encoding ---------------------------------------------------
    r.check(
        "sha256",
        "select sha256('abc')",
        hashlib.sha256(b"abc").hexdigest(),
    )
    r.check(
        "base64_encode",
        "select base64_encode('hi')",
        base64.b64encode(b"hi").decode("ascii"),
    )

    # --- time ----------------------------------------------------------------
    r.check_pred(
        "now_unix",
        "select now_unix()",
        lambda v: v is not None and abs(v - time.time()) < 60,
        "now_unix() is within 60s of time.time()",
    )
    ts = 1700000123
    r.check("time_bucket", "select time_bucket(3600, 1700000123)", ts - ts % 3600)

    # --- math ----------------------------------------------------------------
    r.check(
        "dec_add",
        "select dec_add('0.1', '0.2', 2)",
        str((Decimal("0.1") + Decimal("0.2")).quantize(Decimal("0.01"))),
    )
    r.check("gcd", "select gcd(12, 18)", math.gcd(12, 18))
    r.check("gcd", "select gcd(1071, 462)", math.gcd(1071, 462))
    r.check("is_prime", "select is_prime(97)", int(py_is_prime(97)))
    r.check("is_prime", "select is_prime(91)", int(py_is_prime(91)))

    # --- geo ------------------------------------------------------------------
    r.check(
        "haversine",
        "select haversine(0, 0, 0, 1)",
        py_haversine(0, 0, 0, 1),
    )
    r.check(
        "haversine",
        "select haversine(35.6812, 139.7671, 34.6937, 135.5023)",
        py_haversine(35.6812, 139.7671, 34.6937, 135.5023),
    )

    # --- ids ------------------------------------------------------------------
    uuid4_re = re.compile(
        r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}"
    )
    r.check_pred(
        "uuid4",
        "select uuid4()",
        lambda v: isinstance(v, str) and uuid4_re.fullmatch(v) is not None,
        "uuid4() matches the RFC 4122 v4 format",
    )
    r.check("uuid4", "select substr(uuid4(), 15, 1)", "4", "uuid4() version nibble")
    r.check_pred(
        "uuid4",
        "select substr(uuid4(), 20, 1)",
        lambda v: v in ("8", "9", "a", "b"),
        "uuid4() variant nibble",
    )

    # --- json -----------------------------------------------------------------
    doc = '{"a": {"b": [1, 2]}}'
    r.check(
        "json_get",
        "select json_get('{\"a\": {\"b\": [1, 2]}}', 'a.b.1')",
        str(py_json_get(doc, "a.b.1")),
    )
    r.check(
        "json_get",
        "select json_get('{\"a\": \"hi\"}', 'a')",
        py_json_get('{"a": "hi"}', "a"),
    )

    # --- path -----------------------------------------------------------------
    path = "a/b.txt"
    r.check("path_ext", "select path_ext('a/b.txt')", os.path.splitext(path)[1].lstrip("."))

    # --- validate -------------------------------------------------------------
    email_re = re.compile(r"[^@\s]+@[^@\s]+\.[^@\s]+")
    r.check("is_email", "select is_email('a@b.co')", int(bool(email_re.fullmatch("a@b.co"))))
    r.check(
        "is_email",
        "select is_email('not-an-email')",
        int(bool(email_re.fullmatch("not-an-email"))),
    )

    # --- aggregates -----------------------------------------------------------
    values = list(range(1, 11))
    con.execute("create table seq(x real)")
    con.executemany("insert into seq(x) values (?)", [(float(v),) for v in values])
    con.execute("create table modes(v)")
    con.executemany("insert into modes(v) values (?)", [(v,) for v in (1, 1, 2, 3)])

    r.check("median", "select median(x) from seq", statistics.median(values))
    r.check(
        "percentile",
        "select percentile(x, 50) from seq",
        py_percentile(values, 50),
    )
    r.check(
        "percentile",
        "select percentile(x, 90) from seq",
        py_percentile(values, 90),
    )
    r.check("mode", "select mode(v) from modes", statistics.mode([1, 1, 2, 3]))

    return r.report()


if __name__ == "__main__":
    sys.exit(main())
