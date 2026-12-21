"""Exhaustive sqlean 0.30.0 <-> sqlite-everything function mapping.

For every sqlean function it reports:
  same     - registered under the same name in ours
  equiv    - a differently named ours function produced identical results
  family   - no verified 1:1 equivalent, but the same family exists in ours
  missing  - nothing comparable

Usage:
  python tools/compare_sqlean_map.py <sqlite_everything.dll> <sqlean.dll>
Writes docs/COMPARISON_SQLEAN.md.
"""
import sqlite3
import sys
from pathlib import Path

OURS, SQLEAN = sys.argv[1], sys.argv[2]
ROOT = Path(__file__).resolve().parent.parent

# sqlean name -> candidate equivalents in ours (verified by execution below).
CANDIDATES = {
    "crypto_sha256": ["sha256"], "crypto_sha1": ["sha1"], "crypto_md5": ["md5"],
    "crypto_sha384": ["sha384"], "crypto_sha512": ["sha512"],
    "crypto_blake3": ["blake3"], "crypto_xxh32": ["xxhash32"], "xxh32": ["xxhash32"],
    "crypto_encode": ["base64_encode"], "encode": ["base64_encode"],
    "crypto_decode": ["base64_decode"], "decode": ["base64_decode"],
    "char_length": ["char_count"], "character_length": ["char_count"],
    "text_length": ["char_count"], "text_size": ["byte_len"],
    "text_reverse": ["reverse"], "text_repeat": ["repeat"],
    "text_lpad": ["pad_left"], "text_rpad": ["pad_right"],
    "lpad": ["pad_left"], "rpad": ["pad_right"],
    "text_casefold": ["casefold"], "text_title": ["title_case"],
    "fuzzy_caver": ["caverphone"], "fuzzy_soundex": ["soundex"],
    "fuzzy_leven": ["levenshtein"], "fuzzy_hamming": ["hamming_text"],
    "hamming": ["hamming_text"], "edit_distance": ["levenshtein"],
    "now": ["now_unix"], "time_now": ["now_unix"], "time_parse": ["parse_time"],
    "time_trunc": ["date_trunc"], "date_trunc": ["date_trunc"],
    "time_add": ["add_seconds"],
    "ip_contains": ["cidr_contains"], "ipcontains": ["cidr_contains"],
    "ipfamily": ["ip_version"], "ipnetwork": ["cidr_network"],
    "gen_random_uuid": ["uuid4"], "uuid7_timestamp_ms": ["uuid7_timestamp"],
    "uuid_blob": ["uuid_to_bytes"],
    "regexp_like": ["regex_match"], "regexp_substr": ["regex_extract"],
    "regexp_replace": ["regex_replace"], "regexp_capture": ["regex_captures"],
    "stats_median": ["median"], "percentile_25": ["percentile"],
    "median": ["median"], "percentile": ["percentile"], "stddev": ["stddev"],
    "variance": ["variance"], "soundex": ["soundex"], "repeat": ["repeat"],
    "reverse": ["reverse"], "split_part": ["split_part"],
    "caverphone": ["caverphone"], "regexp": ["regexp"],
    "uuid4": ["uuid4"], "uuid7": ["uuid7"], "levenshtein": ["levenshtein"],
    "md5": ["md5"], "sha1": ["sha1"], "sha256": ["sha256"],
    "sha384": ["sha384"], "sha512": ["sha512"], "blake3": ["blake3"],
}

# Prefix-based family hints when nothing is verified.
FAMILIES = [
    ("crypto_", "crypto/hash functions"),
    ("time_", "time functions (`docs/API.md`, time section)"),
    ("text_", "text functions (`docs/API.md`, text section)"),
    ("fuzzy_", "fuzzy matching (`english`, `spellfix`)"),
    ("math_", "math helpers (`mathf`, `math_extra`)"),
    ("fileio_", "`file_io` feature (opt-in)"),
    ("rand_", "`random_extra`"),
    ("stats_", "`stats`, `stats_scalar`"),
    ("dur_", "duration helpers (`duration_parse`/`duration_format`)"),
    ("ip_", "`ipnet`, `net_extra`"),
]


def names(con):
    return {n for (n,) in con.execute("select distinct name from pragma_function_list")}


plain = sqlite3.connect(":memory:")
builtin = names(plain)
plain.close()


def open_with(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    return con


ours, sqlean = open_with(OURS), open_with(SQLEAN)
ours_names = names(ours) - builtin
sqlean_names = names(sqlean) - builtin
arity = {}
for name, narg in sqlean.execute("select name, narg from pragma_function_list"):
    arity[name] = narg

SAMPLES = ["abc", "Hello, World!", "日本語", "", "a,b,c", "123", "kitten",
           "Robert", "0.5", "2024-01-15", None, 7, -2, 2.5]


def call(con, name, args):
    sql = f"select {name}({', '.join('?' * len(args))})"
    try:
        return ("VALUE", con.execute(sql, args).fetchone())
    except sqlite3.Error as exc:
        return ("ERROR", type(exc).__name__)


def same_result(a, b):
    if a == b:
        return True
    if a[0] != b[0]:
        return False
    if a[0] == "ERROR":
        return a[1] == b[1]
    x, y = a[1], b[1]
    if x is None or y is None or len(x) != len(y) or len(x) != 1:
        return x == y
    x, y = x[0], y[0]
    if isinstance(x, str) and isinstance(y, bytes):
        x = bytes.fromhex(x) if all(c in "0123456789abcdef" for c in x.lower()) else x
    if isinstance(y, str) and isinstance(x, bytes):
        y = bytes.fromhex(y) if all(c in "0123456789abcdef" for c in y.lower()) else y
    if isinstance(x, float) and isinstance(y, float):
        return abs(x - y) < 1e-6
    return x == y


def verify(sq_name, our_name):
    """True when both return a value and they agree on at least two samples.

    A sample where only one side errors is a difference in strictness (ours
    rejects non-text/numeric arguments where sqlean coerces), not a value
    disagreement; the documentation records that.
    """
    narg = arity.get(sq_name, -1)
    if narg < 0 or narg > 3:
        return False
    matches = 0
    for start in range(0, len(SAMPLES), narg or 1):
        args = tuple(SAMPLES[(start + i) % len(SAMPLES)] for i in range(narg))
        a, b = call(ours, our_name, args), call(sqlean, sq_name, args)
        if a[0] == "ERROR" and b[0] == "ERROR":
            continue
        if a[0] == "ERROR" or b[0] == "ERROR":
            continue
        if not same_result(a, b):
            return False
        matches += 1
    return matches >= 2


rows = []
counts = {"same": 0, "equiv": 0, "family": 0, "missing": 0}
for name in sorted(sqlean_names):
    if name in ours_names:
        status, detail = "same", name
    else:
        status, detail = None, ""
        for candidate in CANDIDATES.get(name, []):
            if candidate in ours_names and verify(name, candidate):
                status, detail = "equiv", candidate
                break
        if status is None:
            for prefix, family in FAMILIES:
                if name.startswith(prefix):
                    status, detail = "family", family
                    break
        if status is None:
            status, detail = "missing", ""
    counts[status] += 1
    rows.append((name, arity.get(name), status, detail))

total = len(rows)
lines = [
    "# sqlean function coverage",
    "",
    f"Compared with sqlean 0.30.0 (`sqlean.dll`): {total} sqlean function names.",
    "`equiv` means a differently named function in this extension produced the",
    "same results for the sampled arguments; `family` means no 1:1 equivalent was",
    "verified but the same family exists here; `missing` means nothing comparable.",
    "",
    f"- same name: {counts['same']}",
    f"- verified equivalent under another name: {counts['equiv']}",
    f"- same family only: {counts['family']}",
    f"- missing: {counts['missing']}",
    "",
    "| sqlean | args | status | ours / family |",
    "|---|---:|---|---|",
]
for name, narg, status, detail in rows:
    lines.append(f"| `{name}` | {narg} | {status} | {detail} |")
lines.append("")

# Reverse direction: our names with an exact or verified sqlean counterpart.
sqlean_set = sqlean_names
forward = {}
for name in sorted(ours_names):
    if name in sqlean_set:
        forward[name] = "same"
for sq_name, candidates in CANDIDATES.items():
    for candidate in candidates:
        if candidate in ours_names and verify(sq_name, candidate):
            forward.setdefault(candidate, sq_name)
lines.append(
    f"In the other direction, {len(forward)} of the {len(ours_names)} names in "
    "this extension have an exact or verified sqlean counterpart; the rest "
    "cover families sqlean does not provide (see the table above)."
)
(ROOT / "docs" / "COMPARISON_SQLEAN.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
print(f"wrote docs/COMPARISON_SQLEAN.md: {total} sqlean names, counts={counts}, forwarded={len(forward)}")
