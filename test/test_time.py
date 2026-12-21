"""Time-related function checks for sqlite-everything.

Covers the timef, timezone, date_business and cron helpers. Expectations are
computed independently with Python's datetime / calendar modules, and every
check is skipped (not failed) when its function is not registered in the DLL.

Usage:
  python test/test_time.py [path-to-sqlite_everything.dll]

Environment:
  SQLITE_EVERYTHING_DLL   default DLL path when no argument is given

Exit code:
  1 when any assertion fails, 0 otherwise.
"""

import calendar
import datetime as dt
import os
import sqlite3
import sys

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
DLL = (
    sys.argv[1]
    if len(sys.argv) > 1
    else os.environ.get("SQLITE_EVERYTHING_DLL", DEFAULT_DLL)
)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
try:
    con.load_extension(DLL)
except sqlite3.Error as exc:
    sys.exit(f"failed to load {DLL}: {exc}")
con.enable_load_extension(False)

try:
    AVAILABLE = {row[0] for row in con.execute("select name from pragma_function_list")}
except sqlite3.Error:
    # Very old SQLite: assume everything is registered and let the calls decide.
    AVAILABLE = None

UTC = dt.timezone.utc
EPOCH = dt.datetime(1970, 1, 1, tzinfo=UTC)

passed = 0
skipped = []
failed = []


def has(fn):
    """Whether the DLL registered `fn` (unknown inventory counts as yes)."""
    return AVAILABLE is None or fn in AVAILABLE


def check(fn, sql, expected, label=None):
    """One assertion; skipped when `fn` is not available."""
    global passed
    label = label or sql
    if not has(fn):
        skipped.append((label, f"{fn} not available"))
        return
    if isinstance(expected, bool):
        expected = int(expected)
    try:
        row = con.execute(sql).fetchone()
        got = row[0] if row is not None else None
    except sqlite3.Error as exc:
        failed.append((label, expected, f"error: {exc}"))
        return
    if isinstance(expected, float):
        ok = isinstance(got, (int, float)) and abs(got - expected) < 1e-6
    else:
        ok = got == expected
    if ok:
        passed += 1
    else:
        failed.append((label, expected, got))


# --- expected-value helpers (pure Python, no SQLite) -------------------------

def ts(y, mo, d, h=0, mi=0, s=0):
    """Unix seconds for a UTC civil time."""
    return calendar.timegm((y, mo, d, h, mi, s, 0, 0, 0))


def utc(value):
    """UTC datetime for unix seconds (timedelta arithmetic, portable)."""
    return EPOCH + dt.timedelta(seconds=value)


def date_ts(day, h=0, mi=0, s=0):
    return ts(day.year, day.month, day.day, h, mi, s)


def fmt_offset(minutes):
    sign = "-" if minutes < 0 else "+"
    hours, mins = divmod(abs(minutes), 60)
    return f"{sign}{hours:02d}:{mins:02d}"


def trunc_expected(part, value):
    d = utc(value)
    if part == "second":
        return value
    if part == "minute":
        return value // 60 * 60
    if part == "hour":
        return value // 3600 * 3600
    if part == "day":
        return value // 86400 * 86400
    if part == "week":
        return date_ts(d.date() - dt.timedelta(days=d.weekday()))
    if part == "month":
        return ts(d.year, d.month, 1)
    if part == "quarter":
        return ts(d.year, (d.month - 1) // 3 * 3 + 1, 1)
    if part == "year":
        return ts(d.year, 1, 1)
    raise ValueError(part)


def add_months_expected(value, n):
    index = value.year * 12 + (value.month - 1) + n
    year, month0 = divmod(index, 12)
    month = month0 + 1
    day = min(value.day, calendar.monthrange(year, month)[1])
    return value.replace(year=year, month=month, day=day)


def next_weekday(day):
    day += dt.timedelta(days=1)
    while day.weekday() >= 5:
        day += dt.timedelta(days=1)
    return day


def prev_weekday(day):
    day -= dt.timedelta(days=1)
    while day.weekday() >= 5:
        day -= dt.timedelta(days=1)
    return day


def shift_business_days(day, n):
    if n == 0:
        return day
    step = 1 if n > 0 else -1
    remaining = abs(n)
    while remaining:
        day += dt.timedelta(days=step)
        if day.weekday() < 5:
            remaining -= 1
    return day


def count_weekdays(start, end):
    count = 0
    day = start
    while day <= end:
        if day.weekday() < 5:
            count += 1
        day += dt.timedelta(days=1)
    return count


def easter_expected(year):
    """Anonymous Gregorian algorithm, written independently of the Rust code."""
    a = year % 19
    b, c = divmod(year, 100)
    d, e = divmod(b, 4)
    f = (b + 8) // 25
    g = (b - f + 1) // 3
    h = (19 * a + b - d - g + 15) % 30
    i, k = divmod(c, 4)
    l = (32 + 2 * e + 2 * i - h - k) % 7
    m = (a + 11 * h + 22 * l) // 451
    month = (h + l - 7 * m + 114) // 31
    day = (h + l - 7 * m + 114) % 31 + 1
    return dt.date(year, month, day)


def next_weekday_midnight(after, weekday):
    """First 00:00 strictly after `after` on `weekday` (Monday=0)."""
    day = after.date() + dt.timedelta(days=1)
    while day.weekday() != weekday:
        day += dt.timedelta(days=1)
    return date_ts(day)


def prev_weekday_midnight(before, weekday):
    """Last 00:00 strictly before `before` on `weekday` (Monday=0)."""
    day = before.date() - dt.timedelta(days=1)
    while day.weekday() != weekday:
        day -= dt.timedelta(days=1)
    return date_ts(day)


# --- bucketing --------------------------------------------------------------

sample = ts(2024, 1, 2, 3, 4, 5)
for size in (60, 900, 3600, 86_400):
    check(
        "time_bucket",
        f"select time_bucket({size}, {sample})",
        sample // size * size,
        f"time_bucket floors to {size}s buckets",
    )
check("time_bucket", "select time_bucket(3600, -1)", -3600, "time_bucket floors negatives")
check("time_bucket", "select time_bucket(0, 123)", 123, "time_bucket(0) is a passthrough")
check(
    "time_bucket_ms",
    f"select time_bucket_ms(1000, {sample})",
    sample // 1000 * 1000,
    "time_bucket_ms floors milliseconds",
)

# --- date_trunc -------------------------------------------------------------

for part in ("second", "minute", "hour", "day", "week", "month", "quarter", "year"):
    # Two instants: a mid-quarter 2024 date and one second before the epoch.
    for value in (ts(2024, 5, 17, 10, 20, 30), -1):
        check(
            "date_trunc",
            f"select date_trunc('{part}', {value})",
            trunc_expected(part, value),
            f"date_trunc({part}) of {utc(value):%Y-%m-%d %H:%M:%S}",
        )
check("date_trunc", "select date_trunc('bogus', 123)", 123, "unknown unit passes through")

# --- parse_time / format_time ----------------------------------------------

check("parse_time", "select parse_time('2024-01-02T03:04:05Z')", ts(2024, 1, 2, 3, 4, 5))
check(
    "parse_time",
    "select parse_time('2024-01-02T12:04:05+09:00')",
    ts(2024, 1, 2, 12, 4, 5) - 9 * 3600,
    "parse_time honours the +09:00 offset",
)
check("parse_time", "select parse_time('2024-01-02 03:04:05')", ts(2024, 1, 2, 3, 4, 5))
check("parse_time", "select parse_time('2024-01-02')", ts(2024, 1, 2))
check("parse_time", "select parse_time('2024/01/02 03:04:05')", ts(2024, 1, 2, 3, 4, 5))
check("parse_time", "select parse_time('nope')", None, "parse_time rejects garbage")

leap = ts(2024, 2, 29, 23, 59, 58)
leap_dt = utc(leap)
check(
    "format_time",
    f"select format_time({leap}, '%Y-%m-%d %H:%M:%S')",
    leap_dt.strftime("%Y-%m-%d %H:%M:%S"),
)
check("format_time", f"select format_time({leap}, '%j')", leap_dt.strftime("%j"))
check("format_time", "select format_time(0, '%Q')", None, "invalid format yields NULL")
check(
    "format_time",
    "select format_time(9223372036854775807, '%Y')",
    None,
    "out-of-range timestamp yields NULL",
)

# --- weekday helpers --------------------------------------------------------

monday = dt.date(2024, 1, 1)
for offset in range(7):
    day = monday + dt.timedelta(days=offset)
    value = date_ts(day, 12)
    check(
        "day_of_week",
        f"select day_of_week({value})",
        day.isoweekday(),
        f"day_of_week({day}) is {day.isoweekday()}",
    )
    check(
        "is_weekend",
        f"select is_weekend({value})",
        int(day.weekday() >= 5),
        f"is_weekend({day})",
    )
check("day_of_week", "select day_of_week(9223372036854775807)", None)

# --- unit conversion / durations -------------------------------------------

for value in (-1500, -1000, -1, 0, 999, 1000, 123_456):
    check(
        "to_seconds",
        f"select to_seconds({value})",
        value // 1000,
        f"to_seconds({value}) floors",
    )
check("to_millis", "select to_millis(-1)", -1000)
check("to_millis", "select to_millis(123456789)", 123_456_789 * 1000)
check("to_millis", "select to_millis(9223372036854775807)", None, "to_millis detects overflow")

for text, expected in (
    ("1h30m", 3600 + 30 * 60),
    ("90", 90),
    ("1d 2h", 86_400 + 2 * 3600),
    ("-1h", -3600),
    ("1.5h", 5400),
    ("2w", 2 * 604_800),
):
    check("duration_parse", f"select duration_parse('{text}')", expected)

check("duration_format", "select duration_format(5400)", "1h30m")
check("duration_format", "select duration_format(0)", "0s")
check("duration_format", "select duration_format(-90)", "-1m30s")
check("duration_format", "select duration_format(90061)", "1d1h1m1s")
for value in (0, 59, 3600, 5400, 90_061, -90):
    check(
        "duration_parse",
        f"select duration_parse(duration_format({value}))",
        value,
        f"duration round-trip of {value}",
    )

# --- fixed-offset timezone helpers ------------------------------------------

for text, expected in (
    ("+09:00", 540),
    ("-05:30", -(5 * 60 + 30)),
    ("+0530", 330),
    ("Z", 0),
    ("UTC", 0),
    ("+14:00", 840),
    ("-12:00", -720),
):
    check("offset_parse", f"select offset_parse('{text}')", expected)
check("offset_parse", "select offset_parse('+14:01')", None, "offset_parse range-checks")
check("offset_parse", "select offset_parse('nope')", None, "offset_parse rejects garbage")

for minutes in (540, -330, 0, 330, -720, 840):
    check(
        "offset_format",
        f"select offset_format({minutes})",
        fmt_offset(minutes),
        f"offset_format({minutes})",
    )

instant = 1_700_000_000
for offset in (540, -330, 0):
    local = utc(instant).astimezone(dt.timezone(dt.timedelta(minutes=offset)))
    check(
        "format_in_offset",
        f"select format_in_offset({instant}, {offset}, '%Y-%m-%d %H:%M:%S')",
        local.strftime("%Y-%m-%d %H:%M:%S"),
        f"format_in_offset at {fmt_offset(offset)}",
    )
    check(
        "date_in_offset",
        f"select date_in_offset({instant}, {offset})",
        local.strftime("%Y-%m-%d"),
    )
    check(
        "time_in_offset",
        f"select time_in_offset({instant}, {offset})",
        local.strftime("%H:%M:%S"),
    )
check("format_in_offset", "select format_in_offset(0, 0, '%Q')", "", "invalid format yields ''")
check(
    "format_rfc3339_offset",
    "select format_rfc3339_offset(1700000000, 540, 3)",
    "2023-11-15T07:13:20.000+09:00",
)
check(
    "format_rfc3339_offset",
    "select format_rfc3339_offset(1700000000, -330, 0)",
    "2023-11-14T16:43:20-05:30",
)
check("offset_hours", "select offset_hours(330)", 5.5)
check("offset_hours", "select offset_hours(-90)", -1.5)
check("offset_from_name", "select offset_from_name('JST')", 540)
check("offset_from_name", "select offset_from_name('utc')", 0)
check("offset_from_name", "select offset_from_name('NOPE')", None)
check("offset_add", "select offset_add(540, -330)", 210)
check("offset_diff", "select offset_diff(540, -330)", 870)
check("offset_is_valid", "select offset_is_valid(840)", 1)
check("offset_is_valid", "select offset_is_valid(841)", 0)
check("convert_offset", "select convert_offset(1700000000, 540, -330)", 1_700_000_000)

# --- business-day / calendar helpers ---------------------------------------

for day in (
    dt.date(2024, 1, 1),  # Monday
    dt.date(2024, 1, 5),  # Friday
    dt.date(2024, 1, 6),  # Saturday
    dt.date(2024, 1, 7),  # Sunday
):
    check(
        "is_business_day",
        f"select is_business_day({date_ts(day, 12)})",
        int(day.weekday() < 5),
        f"is_business_day({day})",
    )

friday = dt.date(2024, 1, 5)
check(
    "next_business_day",
    f"select next_business_day({date_ts(friday, 12)})",
    date_ts(next_weekday(friday)),
    "next_business_day(Friday) is Monday 00:00",
)

start = dt.datetime(2024, 1, 5, 15, 30)  # Friday
shifted = shift_business_days(start.date(), 1)
check(
    "add_business_days",
    f"select add_business_days({date_ts(start.date(), 15, 30)}, 1)",
    date_ts(shifted, 15, 30),
    "add_business_days keeps the time of day",
)
check("add_business_days", "select add_business_days(1700000000, 0)", 1_700_000_000)

mon, fri = dt.date(2024, 1, 1), dt.date(2024, 1, 5)
check(
    "business_days_between",
    f"select business_days_between({date_ts(mon)}, {date_ts(fri)})",
    count_weekdays(mon, fri),
    "business_days_between counts inclusively",
)

for year in (1900, 2000, 2024, 2025, 2026):
    expected = easter_expected(year)
    assert expected.weekday() == 6, f"Python Easter for {year} is not a Sunday"
    check("easter_date", f"select easter_date({year})", expected.isoformat())
check("easter_date", "select easter_date(0)", None, "easter_date range-checks the year")

for day in (
    dt.date(2024, 12, 30),  # Monday, ISO week 2025-W01
    dt.date(2026, 12, 18),
    dt.date(2027, 1, 1),  # still 2026-W53
    dt.date(2021, 1, 1),  # 2020-W53
):
    iso = day.isocalendar()
    check(
        "iso_week",
        f"select iso_week({date_ts(day, 12)})",
        f"{iso.year:04d}-W{iso.week:02d}",
        f"iso_week({day})",
    )

for day in (
    dt.date(2024, 1, 15),
    dt.date(2024, 4, 1),
    dt.date(2026, 12, 18),
    dt.date(2023, 2, 10),
):
    value = date_ts(day, 12)
    check(
        "quarter_of_year",
        f"select quarter_of_year({value})",
        (day.month - 1) // 3 + 1,
        f"quarter_of_year({day})",
    )
    check(
        "fiscal_year",
        f"select fiscal_year({value}, 4)",
        day.year if day.month >= 4 else day.year - 1,
        f"fiscal_year({day}, April start)",
    )
    check(
        "is_leap_year_ts",
        f"select is_leap_year_ts({value})",
        int(calendar.isleap(day.year)),
        f"is_leap_year_ts({day})",
    )
check("fiscal_year", "select fiscal_year(0, 1)", 1970)
check("fiscal_year", "select fiscal_year(0, 13)", None)

check("days_in_month", f"select days_in_month({ts(2024, 2, 10)})", 29)
check("days_in_month", f"select days_in_month({ts(2023, 2, 10)})", 28)
check("start_of_quarter", f"select start_of_quarter({ts(2024, 5, 17, 10)})", ts(2024, 4, 1))
check("add_seconds", "select add_seconds(0, 90)", 90)
check("add_days", "select add_days(0, -1)", -86_400)
jan31 = dt.datetime(2024, 1, 31, 12)
check(
    "add_months",
    f"select add_months({ts(2024, 1, 31, 12)}, 1)",
    date_ts(add_months_expected(jan31, 1).date(), 12),
)
check(
    "add_months",
    f"select add_months({ts(2024, 1, 31, 12)}, 13)",
    date_ts(add_months_expected(jan31, 13).date(), 12),
)
check("add_months", "select add_months(0, 9223372036854775807)", None)

nsat = dt.date(2024, 1, 6)  # Saturday
listed = []
cursor = nsat
for _ in range(3):
    cursor = next_weekday(cursor)
    listed.append(cursor.isoformat())
check(
    "next_n_business_days",
    f"select next_n_business_days({date_ts(nsat)}, 3)",
    "|".join(listed),
)
check("next_n_business_days", f"select next_n_business_days({date_ts(nsat)}, 0)", "")
check("next_n_business_days", "select next_n_business_days(0, -1)", None)

# --- cron helpers -----------------------------------------------------------

check("cron_valid", "select cron_valid('*/15 9-17 * * 1-5')", 1)
check("cron_valid", "select cron_valid('0 0 1 1 0')", 1)
check("cron_valid", "select cron_valid('61 * * * *')", 0)
check("cron_valid", "select cron_valid('* * * *')", 0, "cron needs five fields")
check("cron_fields", "select cron_fields('0 0 1 1 0')", "min=0 hour=0 dom=1 mon=1 dow=0")
check("cron_fields", "select cron_fields('bad')", None)

cron_monday = ts(2024, 1, 1)  # Monday 00:00 UTC
check("cron_matches", f"select cron_matches('0 0 * * 1', {cron_monday})", 1)
check("cron_matches", f"select cron_matches('0 0 * * 0', {cron_monday})", 0)
check(
    "cron_matches",
    f"select cron_matches('0 0 * * *', {cron_monday + 30})",
    1,
    "seconds inside the matching minute are ignored",
)
check("cron_matches", f"select cron_matches('nonsense', {cron_monday})", 0)
check(
    "cron_matches_day",
    f"select cron_matches_day('0 0 15 * *', {ts(2024, 1, 15, 13, 45)})",
    1,
    "cron_matches_day ignores the time of day",
)
check(
    "cron_next",
    f"select cron_next('0 0 * * *', {cron_monday})",
    cron_monday + 86_400,
)
check(
    "cron_next",
    f"select cron_next('0 0 * * 1', {ts(2024, 1, 2, 12, 34)})",
    next_weekday_midnight(utc(ts(2024, 1, 2, 12, 34)), 0),
    "cron_next finds the following Monday",
)
check(
    "cron_prev",
    f"select cron_prev('0 0 * * 1', {cron_monday})",
    prev_weekday_midnight(utc(cron_monday), 0),
    "cron_prev finds the previous Monday",
)
check(
    "cron_next_n",
    f"select cron_next_n('0 0 * * *', {cron_monday}, 3)",
    "|".join(str(cron_monday + i * 86_400) for i in (1, 2, 3)),
)
check("cron_next", f"select cron_next('0 0 31 2 *', {cron_monday})", None, "impossible date")

# --- summary ---------------------------------------------------------------

for label, expected, got in failed:
    print(f"FAIL: {label}\n  expected: {expected!r}\n  got:      {got!r}")
for label, reason in skipped:
    print(f"SKIP: {label} ({reason})")
print(f"passed: {passed}, skipped: {len(skipped)}, failed: {len(failed)}")
sys.exit(1 if failed else 0)
