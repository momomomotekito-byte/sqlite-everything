"""text_segment モジュール (Unicode セグメンテーション) のテスト.

使い方:
    python test\\text_segment.py <sqlite_everything.dll のパス>

期待値はすべてこのファイルに直接書いた固定値で、拡張の出力からは作らない.
grapheme は UAX #29 の拡張書記素クラスタ, word は unicode_words,
sentence は unicode_sentences の結果に基づく.
"""

import os
import sqlite3
import sys

FUNCS = [
    "grapheme_count",
    "grapheme_list",
    "grapheme_reverse",
    "word_list",
    "word_count_unicode",
    "sentence_list",
    "sentence_count_unicode",
]


class Harness:
    def __init__(self):
        self.total = 0
        self.failures = []

    def eq(self, label, got, want):
        self.total += 1
        if got != want:
            self.failures.append((label, want, got))


def connect(dll_path):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll_path)
    con.enable_load_extension(False)
    return con


# (入力, grapheme_count, grapheme_list, grapheme_reverse)
GRAPHEME_CASES = [
    # 空文字.
    ("", 0, "", ""),
    # 日本語: 各かなは 1 クラスタ.
    ("かきくけこ", 5, "か|き|く|け|こ", "こけくきか"),
    # 結合濁点 (か + U+3099) は 1 クラスタ.
    ("か\u3099", 1, "か\u3099", "か\u3099"),
    # 合成済み濁点 (が).
    ("が", 1, "が", "が"),
    # 逆順でも濁点が基底文字から離れない.
    ("か\u3099き", 2, "か\u3099|き", "きか\u3099"),
    # 絵文字 ZWJ シーケンス.
    ("👨‍👩‍👧‍👦", 1, "👨‍👩‍👧‍👦", "👨‍👩‍👧‍👦"),
    # 肌色修飾子.
    ("👍🏽", 1, "👍🏽", "👍🏽"),
    # 国旗 (地域指示子のペア) は 2 文字で 1 クラスタ.
    ("🇯🇵", 1, "🇯🇵", "🇯🇵"),
    ("🇯🇵🇺🇸", 2, "🇯🇵|🇺🇸", "🇺🇸🇯🇵"),
    # CRLF は 1 クラスタ.
    ("\r\n", 1, "\r\n", "\r\n"),
    # 基底文字 + 結合文字.
    ("a\u0301", 1, "a\u0301", "a\u0301"),
    ("e\u0301\u0302", 1, "e\u0301\u0302", "e\u0301\u0302"),
    # 単独の結合文字 / ZWJ.
    ("\u0301", 1, "\u0301", "\u0301"),
    ("\u200d", 1, "\u200d", "\u200d"),
    # 分解されたハングル (字母 + 母音).
    ("\u1100\u1161", 1, "\u1100\u1161", "\u1100\u1161"),
    # 異体字セレクタ.
    ("❤️", 1, "❤️", "❤️"),
    # '|' は区切りと区別できない (規約: エスケープしない).
    ("a|b", 3, "a|||b", "b|a"),
    # ASCII.
    ("abc", 3, "a|b|c", "cba"),
]

# (入力, word_count_unicode, word_list)
WORD_CASES = [
    ("", 0, ""),
    ("Hello, world!", 2, "Hello|world"),
    ("hello,world", 2, "hello|world"),
    ("don't stop", 2, "don't|stop"),
    ("a\tb\nc", 3, "a|b|c"),
    ("3.14 and 42", 3, "3.14|and|42"),
    ("e-mail: a@b.com", 4, "e|mail|a|b.com"),
    # 日本語: 空白が無くても語境界で分割される.
    ("日本語", 3, "日|本|語"),
    ("こんにちは、世界！", 7, "こ|ん|に|ち|は|世|界"),
    # ひらがなは 1 文字ずつが語境界になる (UAX #29).
    ("かきくけこ", 5, "か|き|く|け|こ"),
]

# (入力, sentence_count_unicode, sentence_list)
SENTENCE_CASES = [
    ("", 0, ""),
    ("Hello. World! Are you ok?", 3, "Hello.|World!|Are you ok?"),
    ("こんにちは。さようなら。", 2, "こんにちは。|さようなら。"),
    ("終わり", 1, "終わり"),
    ("One two", 1, "One two"),
    ("A. B. C.", 3, "A.|B.|C."),
    ("...", 0, ""),
    ("  Hi.  Bye.  ", 2, "Hi.|Bye."),
    ("Mr. Smith went home. He slept.", 3, "Mr.|Smith went home.|He slept."),
]


def run(con, sql, params=()):
    return con.execute(sql, params).fetchone()[0]


def check_graphemes(con, h):
    for text, count, joined, reversed_ in GRAPHEME_CASES:
        label = f"grapheme {text!r}"
        h.eq(f"{label} count", run(con, "select grapheme_count(?)", (text,)), count)
        h.eq(f"{label} list", run(con, "select grapheme_list(?)", (text,)), joined)
        h.eq(f"{label} reverse", run(con, "select grapheme_reverse(?)", (text,)), reversed_)
        # 一貫性: 区切りが入力に無ければ list の要素数 = count.
        if "|" not in text:
            h.eq(f"{label} list/count", len(joined.split("|")) if joined else 0, count)
        # 逆順の 2 回適用は元に戻る.
        twice = run(con, "select grapheme_reverse(grapheme_reverse(?))", (text,))
        h.eq(f"{label} reverse twice", twice, text)


def check_words(con, h):
    for text, count, joined in WORD_CASES:
        label = f"word {text!r}"
        h.eq(f"{label} count", run(con, "select word_count_unicode(?)", (text,)), count)
        h.eq(f"{label} list", run(con, "select word_list(?)", (text,)), joined)
        h.eq(
            f"{label} list/count",
            len(joined.split("|")) if joined else 0,
            count,
        )
    # 既存 word_count (空白区切り) との違いを明示する.
    h.eq("word_count('hello,world') は空白区切り", run(con, "select word_count(?)", ("hello,world",)), 1)
    h.eq("word_count_unicode('hello,world') は語境界", run(con, "select word_count_unicode(?)", ("hello,world",)), 2)
    h.eq("word_count('日本語') は 1 トークン", run(con, "select word_count(?)", ("日本語",)), 1)
    h.eq("word_count_unicode('日本語') は 3 語", run(con, "select word_count_unicode(?)", ("日本語",)), 3)


def check_sentences(con, h):
    for text, count, joined in SENTENCE_CASES:
        label = f"sentence {text!r}"
        h.eq(f"{label} count", run(con, "select sentence_count_unicode(?)", (text,)), count)
        h.eq(f"{label} list", run(con, "select sentence_list(?)", (text,)), joined)
        h.eq(
            f"{label} list/count",
            len(joined.split("|")) if joined else 0,
            count,
        )


def check_long(con, h):
    # 日本語 10000 文字.
    jp = "あ" * 10000
    h.eq("long jp grapheme_count", run(con, "select grapheme_count(?)", (jp,)), 10000)
    h.eq("long jp grapheme_list 長さ", len(run(con, "select grapheme_list(?)", (jp,))), 10000 + 9999)
    h.eq("long jp reverse", run(con, "select grapheme_reverse(?)", (jp,)), jp)
    h.eq("long jp word_count", run(con, "select word_count_unicode(?)", (jp,)), 10000)
    h.eq("long jp sentence_count", run(con, "select sentence_count_unicode(?)", (jp,)), 1)

    # 英語の文 500 個.
    en = "Hello. " * 500
    h.eq("long en sentence_count", run(con, "select sentence_count_unicode(?)", (en,)), 500)
    h.eq("long en sentence_list", run(con, "select sentence_list(?)", (en,)), "|".join(["Hello."] * 500))
    h.eq("long en word_count", run(con, "select word_count_unicode(?)", (en,)), 500)
    h.eq("long en grapheme_count", run(con, "select grapheme_count(?)", (en,)), 7 * 500)

    # マルチバイト境界をまたぐ逆順でも壊れない.
    mixed = "a🇯🇵b"
    h.eq("mixed grapheme_reverse", run(con, "select grapheme_reverse(?)", (mixed,)), "b🇯🇵a")
    h.eq("mixed grapheme_count", run(con, "select grapheme_count(?)", (mixed,)), 3)


def check_null_and_types(con, h):
    for func in FUNCS:
        h.eq(f"{func}(NULL)", run(con, f"select {func}(NULL)"), None)
        for bad in (b"abc", b"", 5, 1.5):
            try:
                con.execute(f"select {func}(?)", (bad,)).fetchone()
                got = "no error"
            except sqlite3.Error:
                got = "error"
            h.eq(f"{func}({bad!r})", got, "error")
        # TEXT は通る.
        try:
            con.execute(f"select {func}('abc')").fetchone()
            got = "ok"
        except sqlite3.Error:
            got = "error"
        h.eq(f"{func}('abc')", got, "ok")


def main():
    if len(sys.argv) != 2:
        print("usage: python test\\text_segment.py <sqlite_everything.dll>")
        return 2
    dll = sys.argv[1]
    if not os.path.exists(dll):
        print(f"見つかりません: {dll}")
        return 2

    con = connect(dll)
    h = Harness()
    check_graphemes(con, h)
    check_words(con, h)
    check_sentences(con, h)
    check_long(con, h)
    check_null_and_types(con, h)

    for label, want, got in h.failures:
        print(f"FAIL {label}: want={want!r} got={got!r}")

    print()
    print(f"テスト件数: {h.total}")
    print(f"成功: {h.total - len(h.failures)}")
    print(f"失敗: {len(h.failures)}")
    print("PASS" if not h.failures else "FAIL")
    return 0 if not h.failures else 1


if __name__ == "__main__":
    sys.exit(main())
