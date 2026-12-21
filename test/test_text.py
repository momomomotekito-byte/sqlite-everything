"""Text-function integration tests for sqlite-everything.

Usage:
  python test/test_text.py [path-to-sqlite_everything.dll]

The DLL defaults to $SQLITE_EVERYTHING_DLL or the release build under the
opencode temp dir. Expected values are computed independently in Python
(re, unicodedata, collections.Counter and small reference implementations);
they are never copied out of the extension. Every assertion first checks
`pragma_function_list`, so a slim build that lacks a function counts it as
skipped instead of failing.

Exit code is 0 when nothing failed and 1 otherwise; the last line is always
``passed: N, skipped: M, failed: K``.
"""
import os
import re
import sqlite3
import sys
import unicodedata
from collections import Counter

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else os.environ.get(
    "SQLITE_EVERYTHING_DLL", DEFAULT_DLL
)
if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

AVAILABLE = {row[0] for row in con.execute("select name from pragma_function_list")}

passed = 0
skipped = []
failed = []


def require(name):
    """True when `name` is registered in the loaded build.

    Missing functions are counted as one skip (not a failure) so the same
    script works against slim modular builds.
    """
    if name in AVAILABLE:
        return True
    skipped.append(name)
    return False


def check(name, sql, expected, params=()):
    """Run one assertion against `name`; skip it when the function is absent."""
    global passed
    if not require(name):
        return
    got = con.execute(sql, params).fetchone()[0]
    if isinstance(expected, float):
        ok = got is not None and abs(got - expected) < 1e-9
    else:
        ok = got == expected
    if ok:
        passed += 1
    else:
        failed.append((name, sql, params, expected, got))


# --- independent Python references -----------------------------------------

_SOUNDEX_CODES = {}
for _letters, _digit in (
    ("BFPV", "1"),
    ("CGJKQSXZ", "2"),
    ("DT", "3"),
    ("L", "4"),
    ("MN", "5"),
    ("R", "6"),
):
    for _ch in _letters:
        _SOUNDEX_CODES[_ch] = _digit

_UNACCENT_SPECIAL = {
    "ß": "ss", "ẞ": "SS", "Æ": "AE", "æ": "ae", "Œ": "OE", "œ": "oe",
    "Þ": "TH", "þ": "th", "Ð": "D", "ð": "d", "Ø": "O", "ø": "o",
    "Ł": "L", "ł": "l", "Đ": "D", "đ": "d",
}


def ref_words(text):
    """Split on non-alphanumerics and lowercase, like the extension's words()."""
    words, cur = [], []
    for ch in text:
        if ch.isalnum():
            cur.append(ch)
        elif cur:
            words.append("".join(cur).lower())
            cur = []
    if cur:
        words.append("".join(cur).lower())
    return words


def ref_slugify(text):
    out, pending = [], False
    for ch in text:
        if ch.isalnum():
            if pending and out:
                out.append("-")
            pending = False
            out.append(ch.lower())
        elif out:
            pending = True
    return "".join(out)


def ref_title_case(text):
    out, at_start = [], True
    for ch in text:
        if ch.isspace():
            out.append(ch)
            at_start = True
        elif at_start and ch.isalnum():
            out.append(ch.upper())
            at_start = False
        else:
            out.append(ch)
    return "".join(out)


def ref_camel_case(text):
    words = ref_words(text)
    return "".join(
        word if i == 0 else word[:1].upper() + word[1:]
        for i, word in enumerate(words)
    )


def ref_snake_case(text):
    return "_".join(ref_words(text))


def ref_pad(text, width, fill, on_left):
    if width <= len(text) or not fill:
        return text
    padding = "".join(fill[i % len(fill)] for i in range(width - len(text)))
    return padding + text if on_left else text + padding


def ref_soundex(text):
    letters = [c.upper() for c in text if c.isascii() and c.isalpha()]
    if not letters:
        return ""

    def code(ch):
        return _SOUNDEX_CODES.get(ch, "0")

    out = [letters[0]]
    prev = code(letters[0])
    for ch in letters[1:]:
        digit = code(ch)
        if digit != "0" and digit != prev:
            out.append(digit)
            if len(out) == 4:
                break
        if ch not in "HW":  # H/W do not reset the previous code (Census rule)
            prev = digit
    return "".join(out).ljust(4, "0")


def py_levenshtein(a, b):
    if len(a) < len(b):
        a, b = b, a
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        cur = [i]
        for j, cb in enumerate(b, 1):
            cur.append(min(prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (ca != cb)))
        prev = cur
    return prev[-1]


def ref_similarity(a, b):
    longest = max(len(a), len(b))
    return 1.0 if longest == 0 else 1.0 - py_levenshtein(a, b) / longest


def ref_strip_html(text):
    """Independent implementation of the documented strip_html behaviour."""
    out, i, n = [], 0, len(text)
    while i < n:
        if text[i] != "<":
            out.append(text[i])
            i += 1
            continue
        nxt = text[i + 1] if i + 1 < n else ""
        if not (nxt.isascii() and nxt.isalpha()) and nxt not in ("/", "!", "?"):
            out.append("<")  # a stray '<' is literal text
            i += 1
            continue
        if text.startswith("<!--", i):
            end = text.find("-->", i + 4)
            i = n if end < 0 else end + 3
        elif text.startswith("<![CDATA[", i):
            end = text.find("]]>", i + 9)
            out.append(text[i + 9:] if end < 0 else text[i + 9:end])
            i = n if end < 0 else end + 3
        else:
            j, quote, closed = i + 1, None, False
            while j < n:
                ch = text[j]
                j += 1
                if quote:
                    if ch == quote:
                        quote = None
                elif ch in "\"'":
                    quote = ch
                elif ch == ">":
                    closed = True
                    break
            if closed:
                i = j
            else:
                out.append("<")
                i += 1
    return "".join(out)


def ref_regex_extract(text, pattern):
    match = re.search(pattern, text)
    if not match:
        return None
    first = match.group(1) if match.groups() else None
    return first if first is not None else match.group(0)


def ref_unaccent(text):
    out = []
    for ch in text:
        if ch in _UNACCENT_SPECIAL:
            out.append(_UNACCENT_SPECIAL[ch])
            continue
        decomposed = unicodedata.normalize("NFKD", ch)
        out.append("".join(c for c in decomposed if not unicodedata.combining(c)))
    return "".join(out)


def ref_escape_like(text):
    return re.sub(r"([\\%_])", r"\\\1", text)


def _ref_wrap_line(line, width):
    if len(line) <= width:
        return line
    indent = line[: len(line) - len(line.lstrip(" \t"))]
    out = [indent]
    cur_len, has_word = len(indent), False
    for word in line.split():
        if has_word and cur_len + 1 + len(word) > width:
            out.append("\n")
            cur_len, has_word = 0, False
        if has_word:
            out.append(" ")
            cur_len += 1
        out.append(word)
        cur_len += len(word)
        has_word = True
    return "".join(out)


def ref_wrap_text(text, width):
    if width == 0:
        return text
    return "\n".join(_ref_wrap_line(line, width) for line in text.split("\n"))


def ref_dedent(text):
    prefix = None
    for line in text.split("\n"):
        body = line[:-1] if line.endswith("\r") else line
        if not body.strip():
            continue
        ws = body[: len(body) - len(body.lstrip(" \t"))]
        if prefix is None:
            prefix = ws
        else:
            common = 0
            for a, b in zip(prefix, ws):
                if a != b:
                    break
                common += 1
            prefix = prefix[:common]
        if prefix == "":
            return text
    if not prefix:
        return text
    lines = []
    for line in text.split("\n"):
        cr = line.endswith("\r")
        body = line[:-1] if cr else line
        rest = body[len(prefix):] if body.startswith(prefix) else body
        lines.append(rest + ("\r" if cr else ""))
    return "\n".join(lines)


def ref_ellipsis(text, n):
    if len(text) <= n:
        return text
    if n == 0:
        return ""
    return text[:n] + "…"


def ref_display_width(text):
    width = 0
    for ch in text:
        if unicodedata.combining(ch) or unicodedata.category(ch) in ("Mn", "Me"):
            continue
        width += 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1
    return width


def ref_to_fullwidth(text):
    out = []
    for ch in text:
        if ch == " ":
            out.append("\u3000")
        elif "!" <= ch <= "~":
            out.append(chr(ord(ch) + 0xFEE0))
        else:
            out.append(ch)
    return "".join(out)


def ref_to_halfwidth(text):
    out = []
    for ch in text:
        if ch == "\u3000":
            out.append(" ")
        elif "\uFF01" <= ch <= "\uFF5E":
            out.append(chr(ord(ch) - 0xFEE0))
        else:
            out.append(ch)
    return "".join(out)


def ref_tf_most_common(text, n):
    n = int(n)
    if n <= 0:
        return ""
    counts = Counter(text.split())
    items = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
    return "|".join(f"{token}:{count}" for token, count in items[:n])


# --- text.rs: slug, case helpers, padding, phonetics --------------------------

for sample in ("Hello, World!", "  --Hello__World--  ", "日本語 テスト", ""):
    check("slugify", "select slugify(?)", ref_slugify(sample), (sample,))

for sample in ("hello  world", "hello\tworld", "3 apples", ""):
    check("title_case", "select title_case(?)", ref_title_case(sample), (sample,))

for sample in ("hello world-test", "Hello World", ""):
    check("camel_case", "select camel_case(?)", ref_camel_case(sample), (sample,))

for sample in ("Hello World-test", "Hello, World!", ""):
    check("snake_case", "select snake_case(?)", ref_snake_case(sample), (sample,))

for sample in ("a b  c", "  ", "日本語 テスト"):
    check("word_count", "select word_count(?)", len(sample.split()), (sample,))

for sample in (
    "<b>hi</b> <i>x</i>",
    "a<!-- <b>ignored</b> -->b",
    "a < b",
    '<a title="1 > 0">x</a>',
    "<![CDATA[<keep>]]>",
):
    check("strip_html", "select strip_html(?)", ref_strip_html(sample), (sample,))

for text, width, fill in (("7", 3, "0"), ("ab", 5, "xy"), ("ab", 1, " "), ("ab", 5, "")):
    check(
        "pad_left",
        "select pad_left(?, ?, ?)",
        ref_pad(text, width, fill, True),
        (text, width, fill),
    )
for text, width, fill in (("7", 3, "0"), ("ab", 4, "日")):
    check(
        "pad_right",
        "select pad_right(?, ?, ?)",
        ref_pad(text, width, fill, False),
        (text, width, fill),
    )

for sample in ("Robert", "Rupert", "Ashcraft", "Tymczak", "Honeyman", "", "東京"):
    check("soundex", "select soundex(?)", ref_soundex(sample), (sample,))

for a, b in (("abc", "abc"), ("kitten", "sitting"), ("", "")):
    check("similarity", "select similarity(?, ?)", ref_similarity(a, b), (a, b))

# --- regex family -----------------------------------------------------------

for text, pattern in (("abc123", r"\d+"), ("abc", r"^\d+$")):
    check(
        "regex_match",
        "select regex_match(?, ?)",
        int(re.search(pattern, text) is not None),
        (text, pattern),
    )

for text, pattern in (("abc123", r"(\d+)"), ("hello", r"(x)"), ("a1b2", r"\d")):
    check(
        "regex_extract",
        "select regex_extract(?, ?)",
        ref_regex_extract(text, pattern),
        (text, pattern),
    )

for text, pattern, py_repl, sql_repl in (
    ("a1b2", r"\d", "#", "#"),
    ("hello world", r"(\w+) (\w+)", r"\2 \1", "$2 $1"),
):
    check(
        "regex_replace",
        "select regex_replace(?, ?, ?)",
        re.sub(pattern, py_repl, text),
        (text, pattern, sql_repl),
    )

# --- accent folding, case folding, CI prefix/suffix, LIKE escaping -----------

for sample in ("Crème brûlée", "straße", "日本語", "e\u0301"):
    check("unaccent", "select unaccent(?)", ref_unaccent(sample), (sample,))

for sample in ("HELLO ß ẞ Σ ς", "ﬁle", "MiXeD"):
    check("casefold", "select casefold(?)", sample.casefold(), (sample,))

for a, b in (("Hello World", "hello"), ("Hello", "world"), ("HELLO", "")):
    check(
        "starts_with_ci",
        "select starts_with_ci(?, ?)",
        int(a.casefold().startswith(b.casefold())),
        (a, b),
    )
for a, b in (("Hello World", "WORLD"), ("Hello", "hello world"), ("Hello", "")):
    check(
        "ends_with_ci",
        "select ends_with_ci(?, ?)",
        int(a.casefold().endswith(b.casefold())),
        (a, b),
    )

for sample in ("100%_off\\now", "plain", "%"):
    check("escape_like", "select escape_like(?)", ref_escape_like(sample), (sample,))

# --- text_extra.rs: wrapping, dedenting, whitespace and truncation -----------

for text, width in (
    ("the quick brown fox", 10),
    ("a b\nc d", 3),
    ("abcdefgh ij", 4),
    ("a b c", 0),
    ("    aaa bbb ccc", 7),
):
    check("wrap_text", "select wrap_text(?, ?)", ref_wrap_text(text, width), (text, width))

for text in ("    a\n  b", "a\n  b", "  a\r\n  b", "\t x\n\t y"):
    check("dedent_text", "select dedent_text(?)", ref_dedent(text), (text,))

for sample in ("  a   b \tc  ", "", "already fine"):
    check("squish", "select squish(?)", " ".join(sample.split()), (sample,))

for text, n in (
    ("abcdef", 3),
    ("abc", 3),
    ("日本語テスト", 2),
    ("abcdef", 0),
    ("abc", 10),
):
    check("ellipsis", "select ellipsis(?, ?)", ref_ellipsis(text, n), (text, n))

# --- unicode.rs: counts, display width, width folding ------------------------

for sample in ("aé日", "", "日本語"):
    check("char_count", "select char_count(?)", len(sample), (sample,))
    check("byte_len", "select byte_len(?)", len(sample.encode("utf-8")), (sample,))

for sample in ("abc", "日本", "e\u0301", "👍", "a👍b"):
    check(
        "display_width",
        "select display_width(?)",
        ref_display_width(sample),
        (sample,),
    )

for sample in ("A 1?", "hello", "日本語 abc"):
    check("to_fullwidth", "select to_fullwidth(?)", ref_to_fullwidth(sample), (sample,))
    full = ref_to_fullwidth(sample)
    check("to_halfwidth", "select to_halfwidth(?)", ref_to_halfwidth(full), (full,))
check("to_halfwidth", "select to_halfwidth(?)", "A 1?", ("Ａ　１？",))

# --- string_metrics.rs: term frequency ---------------------------------------

for text, n in (
    ("b a b c b a", 2),
    ("b a b c b a", 2.5),
    ("b a", 2),
    ("a", 0),
    ("", 3),
):
    check(
        "tf_most_common",
        "select tf_most_common(?, ?)",
        ref_tf_most_common(text, n),
        (text, n),
    )

# --- summary ----------------------------------------------------------------

for name, sql, params, expected, got in failed:
    print(f"FAIL [{name}] {sql}  params={params!r}")
    print(f"     expected: {expected!r}")
    print(f"     got:      {got!r}")
if skipped:
    print(f"skipped functions: {', '.join(sorted(set(skipped)))}")
print(f"passed: {passed}, skipped: {len(skipped)}, failed: {len(failed)}")
sys.exit(1 if failed else 0)
