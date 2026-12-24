#!/usr/bin/env python3
"""Verified Cascade Repair (sx_autoheal / sx_autoheal_report / sx_heal_stats)."""
import json
import sqlite3
import sys


def main(dll):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)

    cases = [
        (b"bad\xffutf8", "utf8", "bad\ufffdutf8", ["utf8_replace_invalid"]),
        (b'{"a":1,}', "json", '{"a":1}', ["json_strip_trailing_comma"]),
        (b"{'a':1}", "json", '{"a":1}', ["json_single_to_double_quotes"]),
        (b'{"a":[1,2', "json", '{"a":[1,2]}', ["json_close_unbalanced_brackets"]),
        (b'{"a":1} TRASH', "json", '{"a":1}', ["json_trim_trailing_garbage"]),
        (b'{"a": 1, "b": [2,3]}', "json", '{"a": 1, "b": [2,3]}', []),
        (b"{}", "json", "{}", []),
        (b"[]", "json", "[]", []),
        (b"\xef\xbb\xbfa\r\nb\rc", "auto", "a\nb\nc", ["strip_bom", "normalize_newlines"]),
        (b"YWJjZA", "base64", "YWJjZA==", ["base64_add_padding"]),
        (b"YWJj ZA==", "base64", "YWJjZA==", ["base64_strip_whitespace"]),
        (b"@@@@@", "json", "@@@@@", []),
        (b"plain ascii text", "auto", "plain ascii text", []),
    ]
    for raw, kind, expect, expect_steps in cases:
        got = con.execute("select sx_autoheal(?,?)", (raw, kind)).fetchone()[0]
        assert got == expect, (raw, kind, got, expect)
        rep = json.loads(con.execute("select sx_autoheal_report(?,?)", (raw, kind)).fetchone()[0])
        assert rep["steps"] == expect_steps, (raw, kind, rep["steps"], expect_steps)
        assert rep["before"] == len(raw)
        assert rep["after"] == len(got.encode("utf-8"))

    assert con.execute("select sx_autoheal(NULL,'auto')").fetchone()[0] is None
    assert con.execute("select sx_autoheal_report(NULL,'auto')").fetchone()[0] is None
    assert con.execute("select sx_autoheal(123,'auto')").fetchone()[0] == "123"

    stats = json.loads(con.execute("select sx_heal_stats()").fetchone()[0])
    assert stats["calls"] >= len(cases) * 2
    assert stats["json_trailing_comma"] >= 1

    for bad in ("'bogus'", "''", "NULL", "9999999999"):
        try:
            con.execute(f"select sx_autoheal('abc',{bad})").fetchone()
        except sqlite3.Error:
            pass
        else:
            raise AssertionError(f"invalid kind accepted: {bad}")

    # Extreme inputs must never crash the process.
    extremes = [b"", b"\x00", b"\xff" * 64, b'{"' * 200, b"[" * 500,
                b"'" * 500, b"," * 500, b"a" * 20000]
    for raw in extremes:
        for kind in ("auto", "utf8", "json", "base64", "newlines"):
            con.execute("select sx_autoheal(?,?)", (raw, kind)).fetchone()
            json.loads(con.execute("select sx_autoheal_report(?,?)", (raw, kind)).fetchone()[0])

    print("self_heal: OK")
    con.close()


if __name__ == "__main__":
    main(sys.argv[1])
