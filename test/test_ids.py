"""ID generator tests for sqlite-everything.

Loads the compiled extension into an in-memory SQLite database and checks the
identifier functions: uuid4(), uuid7(), ulid(), nanoid(n) plus, when the DLL
provides them, uuid_version(), uuid7_timestamp(), ulid_timestamp(),
uuid_to_bytes() and bytes_to_uuid().

Per generator this checks:
  * shape (length, alphabet, UUID version/variant bits)
  * cross-validation with Python's uuid module and a pure-Python ULID decoder
  * non-determinism (two calls inside one statement must differ)
  * uniqueness of 1000 generated ids

Functions missing from the loaded DLL are skipped, not failed.

Usage:
  python test/test_ids.py [path-to-sqlite_everything.dll]

DLL lookup order: argv[1], $SQLITE_EVERYTHING_DLL, $CARGO_TARGET_DIR/{release,debug},
<repo>/target/{release,debug}, then the prebuilt DLL used by this workspace.

Exit code: 0 when nothing failed, 1 otherwise.
"""
import os
import re
import sqlite3
import sys
import time
import uuid

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
# Prebuilt DLL for this workspace (its CARGO_TARGET_DIR lives outside the repo).
_WORKSPACE_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)


def find_dll(argv):
    """Resolve the extension DLL from the CLI, the environment or the build dirs."""
    if len(argv) > 1:
        return argv[1]
    env = os.environ.get("SQLITE_EVERYTHING_DLL")
    if env:
        return env
    candidates = []
    target = os.environ.get("CARGO_TARGET_DIR")
    if target:
        candidates += [
            os.path.join(target, "release", "sqlite_everything.dll"),
            os.path.join(target, "debug", "sqlite_everything.dll"),
        ]
    candidates += [
        os.path.join(ROOT, "target", "release", "sqlite_everything.dll"),
        os.path.join(ROOT, "target", "debug", "sqlite_everything.dll"),
        _WORKSPACE_DLL,
    ]
    for candidate in candidates:
        if os.path.exists(candidate):
            return candidate
    return candidates[0]


DLL = find_dll(sys.argv)
if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
try:
    con.load_extension(DLL)
except sqlite3.Error as exc:
    sys.exit(f"failed to load {DLL}: {exc}")
con.enable_load_extension(False)

# Functions actually provided by the loaded DLL.
AVAILABLE = {row[0] for row in con.execute("select name from pragma_function_list")}

# Fixed vectors so the inspector functions can be tested without the generators.
FIXED_UUID4 = "123e4567-e89b-42d3-a456-426614174000"
FIXED_UUID7 = "018f4f6e-1a2b-7c3d-8e4f-0123456789ab"
FIXED_ULID = "01ARZ3NDEKTSV4RRFFQ69G5FAV"

UUID_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"
NANOID_ALPHABET = "_-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
N_IDS = 1000

passed = 0
failed = []
skipped = []


def has(name):
    return name in AVAILABLE


def skip(name):
    if name not in skipped:
        skipped.append(name)


def check(cond, label):
    global passed
    if cond:
        passed += 1
    else:
        failed.append(label)


def check_eq(got, want, label):
    check(got == want, f"{label}: expected {want!r}, got {got!r}")


def check_error(sql, label):
    try:
        con.execute(sql).fetchone()
    except sqlite3.Error:
        check(True, label)
    else:
        check(False, f"{label}: expected an SQL error")


def q1(sql):
    return con.execute(sql).fetchone()[0]


def gen_many(expr, n=N_IDS):
    """Evaluate expr once per row of a recursive CTE (n rows)."""
    sql = (
        f"with recursive c(i) as (select 1 union all select i + 1 from c where i < {int(n)}) "
        f"select {expr} from c"
    )
    return [row[0] for row in con.execute(sql)]


def ulid_ms(text):
    """48-bit millisecond timestamp of a Crockford base32 ULID (pure Python)."""
    value = 0
    for ch in text:
        value = (value << 5) | CROCKFORD.index(ch)
    return value >> 80


def now_ms():
    return int(time.time() * 1000)


# --- uuid4 -------------------------------------------------------------------
def test_uuid4():
    if not has("uuid4"):
        skip("uuid4")
        return
    u = q1("select uuid4()")
    check(UUID_RE.match(u) is not None, f"uuid4: canonical shape ({u!r})")
    check(u[14] == "4", f"uuid4: version nibble is 4 ({u!r})")
    check(u[19] in "89ab", f"uuid4: RFC 4122 variant ({u!r})")
    parsed = uuid.UUID(u)
    check_eq(parsed.version, 4, "uuid4: python uuid version")
    check_eq(parsed.variant, uuid.RFC_4122, "uuid4: python uuid variant")
    check(q1("select uuid4() = uuid4()") == 0, "uuid4: non-deterministic (two calls differ)")
    ids = gen_many("uuid4()")
    check(len(ids) == N_IDS, f"uuid4: generated {N_IDS} ids")
    check(all(UUID_RE.match(x) for x in ids), f"uuid4: all {N_IDS} have canonical shape")
    check(all(uuid.UUID(x).version == 4 for x in ids), f"uuid4: all {N_IDS} parse as v4")
    check(len(set(ids)) == N_IDS, f"uuid4: {N_IDS} ids are unique")


# --- uuid7 -------------------------------------------------------------------
def test_uuid7():
    if not has("uuid7"):
        skip("uuid7")
        return
    u = q1("select uuid7()")
    check(UUID_RE.match(u) is not None, f"uuid7: canonical shape ({u!r})")
    check(u[14] == "7", f"uuid7: version nibble is 7 ({u!r})")
    check(u[19] in "89ab", f"uuid7: RFC 9562 variant ({u!r})")
    parsed = uuid.UUID(u)
    check_eq(parsed.version, 7, "uuid7: python uuid version")
    check_eq(parsed.variant, uuid.RFC_4122, "uuid7: python uuid variant")
    check(q1("select uuid7() = uuid7()") == 0, "uuid7: non-deterministic (two calls differ)")
    ids = gen_many("uuid7()")
    check(len(ids) == N_IDS, f"uuid7: generated {N_IDS} ids")
    check(all(UUID_RE.match(x) for x in ids), f"uuid7: all {N_IDS} have canonical shape")
    check(all(uuid.UUID(x).version == 7 for x in ids), f"uuid7: all {N_IDS} parse as v7")
    check(len(set(ids)) == N_IDS, f"uuid7: {N_IDS} ids are unique")
    check(ids == sorted(ids), "uuid7: time-ordered (sorted in generation order)")


# --- ulid --------------------------------------------------------------------
def test_ulid():
    if not has("ulid"):
        skip("ulid")
        return
    u = q1("select ulid()")
    check(len(u) == 26, f"ulid: 26 characters ({u!r})")
    check(set(u) <= set(CROCKFORD), f"ulid: Crockford alphabet only ({u!r})")
    check(u[0] in "01234567", f"ulid: first character in 0-7 ({u!r})")
    check(q1("select ulid() = ulid()") == 0, "ulid: non-deterministic (two calls differ)")
    ids = gen_many("ulid()")
    check(len(ids) == N_IDS, f"ulid: generated {N_IDS} ids")
    check(
        all(len(x) == 26 and set(x) <= set(CROCKFORD) and x[0] in "01234567" for x in ids),
        f"ulid: all {N_IDS} are 26 Crockford chars starting 0-7",
    )
    check(len(set(ids)) == N_IDS, f"ulid: {N_IDS} ids are unique")
    check(ids == sorted(ids), "ulid: time-ordered (sorted in generation order)")


# --- nanoid ------------------------------------------------------------------
def test_nanoid():
    if not has("nanoid"):
        skip("nanoid")
        return
    for n in (1, 10, 21, 64, 128):
        s = q1(f"select nanoid({n})")
        check(len(s) == n, f"nanoid({n}): length ({s!r})")
        check(set(s) <= set(NANOID_ALPHABET), f"nanoid({n}): alphabet ({s!r})")
    check(q1("select nanoid(21) = nanoid(21)") == 0, "nanoid: non-deterministic (two calls differ)")
    ids = gen_many("nanoid(21)")
    check(len(ids) == N_IDS, f"nanoid: generated {N_IDS} ids")
    check(
        all(len(x) == 21 and set(x) <= set(NANOID_ALPHABET) for x in ids),
        f"nanoid: all {N_IDS} are 21 alphabet characters",
    )
    check(len(set(ids)) == N_IDS, f"nanoid: {N_IDS} ids are unique")


# --- uuid_version ------------------------------------------------------------
def test_uuid_version():
    if not has("uuid_version"):
        skip("uuid_version")
        return
    check_eq(q1(f"select uuid_version('{FIXED_UUID4}')"), 4, "uuid_version: v4")
    check_eq(q1(f"select uuid_version('{FIXED_UUID7}')"), 7, "uuid_version: v7")
    check_eq(
        q1("select uuid_version('123e4567-e89b-12d3-a456-426614174000')"),
        1,
        "uuid_version: v1",
    )
    check_eq(
        q1(f"select uuid_version(upper('{FIXED_UUID4}'))"),
        4,
        "uuid_version: case-insensitive",
    )
    check_error("select uuid_version('not-a-uuid')", "uuid_version: rejects junk")
    if has("uuid4"):
        check_eq(q1("select uuid_version(uuid4())"), 4, "uuid_version: agrees with uuid4()")
    if has("uuid7"):
        check_eq(q1("select uuid_version(uuid7())"), 7, "uuid_version: agrees with uuid7()")


# --- uuid7_timestamp ---------------------------------------------------------
def test_uuid7_timestamp():
    if not has("uuid7_timestamp"):
        skip("uuid7_timestamp")
        return
    expected = int(uuid.UUID(FIXED_UUID7).hex[:12], 16)
    check_eq(
        q1(f"select uuid7_timestamp('{FIXED_UUID7}')"),
        expected,
        "uuid7_timestamp: decodes the 48-bit millisecond field",
    )
    if has("uuid7"):
        u = q1("select uuid7()")
        ts = q1(f"select uuid7_timestamp('{u}')")
        check(abs(ts - now_ms()) < 120_000, f"uuid7_timestamp: near now ({ts})")
        check_eq(ts, int(uuid.UUID(u).hex[:12], 16), "uuid7_timestamp: matches python decoding")
    check_error(
        f"select uuid7_timestamp('{FIXED_UUID4}')", "uuid7_timestamp: rejects a v4 uuid"
    )
    check_error("select uuid7_timestamp('nope')", "uuid7_timestamp: rejects junk")


# --- ulid_timestamp ----------------------------------------------------------
def test_ulid_timestamp():
    if not has("ulid_timestamp"):
        skip("ulid_timestamp")
        return
    expected = ulid_ms(FIXED_ULID)
    check_eq(
        q1(f"select ulid_timestamp('{FIXED_ULID}')"),
        expected,
        "ulid_timestamp: decodes the 48-bit millisecond field",
    )
    check_eq(
        q1(f"select ulid_timestamp('{FIXED_ULID.lower()}')"),
        expected,
        "ulid_timestamp: lowercase accepted",
    )
    if has("ulid"):
        u = q1("select ulid()")
        ts = q1(f"select ulid_timestamp('{u}')")
        check(abs(ts - now_ms()) < 120_000, f"ulid_timestamp: near now ({ts})")
        check_eq(ts, ulid_ms(u), "ulid_timestamp: matches python decoding")
    bad_first = "8" + "0" * 25
    check_error(
        f"select ulid_timestamp('{bad_first}')", "ulid_timestamp: rejects first char 8"
    )
    check_error("select ulid_timestamp('short')", "ulid_timestamp: rejects short input")


# --- uuid_to_bytes / bytes_to_uuid ---------------------------------------------
def test_uuid_bytes():
    have_to = has("uuid_to_bytes")
    have_from = has("bytes_to_uuid")
    if not have_to:
        skip("uuid_to_bytes")
    if not have_from:
        skip("bytes_to_uuid")
    raw = uuid.UUID(FIXED_UUID4).bytes
    if have_to:
        check_eq(
            q1(f"select typeof(uuid_to_bytes('{FIXED_UUID4}'))"),
            "blob",
            "uuid_to_bytes: returns a blob",
        )
        check_eq(
            q1(f"select length(uuid_to_bytes('{FIXED_UUID4}'))"),
            16,
            "uuid_to_bytes: 16 bytes",
        )
        check_eq(
            q1(f"select hex(uuid_to_bytes('{FIXED_UUID4}'))"),
            raw.hex().upper(),
            "uuid_to_bytes: matches python uuid bytes",
        )
        check_error("select uuid_to_bytes('nope')", "uuid_to_bytes: rejects junk")
    if have_from:
        check_eq(
            q1(f"select bytes_to_uuid(x'{raw.hex()}')"),
            FIXED_UUID4,
            "bytes_to_uuid: 16 raw bytes",
        )
        check_eq(
            q1("select bytes_to_uuid(x'000102030405060708090a0b0c0d0e0f')"),
            "00010203-0405-0607-0809-0a0b0c0d0e0f",
            "bytes_to_uuid: canonical output",
        )
        check_error("select bytes_to_uuid(x'00')", "bytes_to_uuid: rejects 1 byte")
        check_error(
            "select bytes_to_uuid(x'000102030405060708090a0b0c0d0e')",
            "bytes_to_uuid: rejects 15 bytes",
        )
    if have_to and have_from:
        check_eq(
            q1(f"select bytes_to_uuid(uuid_to_bytes('{FIXED_UUID4}'))"),
            FIXED_UUID4,
            "uuid bytes: v4 round trip",
        )
        if has("uuid7"):
            u7 = q1("select uuid7()")
            check_eq(
                q1(f"select bytes_to_uuid(uuid_to_bytes('{u7}'))"),
                u7,
                "uuid bytes: v7 round trip",
            )


def main():
    test_uuid4()
    test_uuid7()
    test_ulid()
    test_nanoid()
    test_uuid_version()
    test_uuid7_timestamp()
    test_ulid_timestamp()
    test_uuid_bytes()

    print(f"passed: {passed}, skipped: {len(skipped)}, failed: {len(failed)}")
    for name in skipped:
        print(f"SKIP  {name}: not provided by the loaded DLL")
    for label in failed:
        print(f"FAIL  {label}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
