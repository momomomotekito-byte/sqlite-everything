#!/usr/bin/env python3
"""End-to-end tests for the advanced (non-encryption) modules.

Usage:
    python test/advanced_modules.py <path-to-sqlite_everything.dll>

Covers unit_convert, identifiers, jp_text, stats_tests and matrix through SQL.
"""

import json
import sqlite3
import sys

DLL = sys.argv[1]
CON = sqlite3.connect(":memory:")
CON.enable_load_extension(True)
CON.load_extension(DLL)
CON.enable_load_extension(False)

PASSED = 0
FAILED = []


def one(sql, *args):
    return CON.execute(sql, args).fetchone()[0]


def check(name, sql, expected, *args):
    global PASSED
    try:
        got = one(sql, *args)
        if isinstance(expected, float):
            assert got is not None and abs(got - expected) < 1e-9, f"got {got!r}"
        else:
            assert got == expected, f"got {got!r}, expected {expected!r}"
        PASSED += 1
        print("PASS  " + name)
    except Exception as exc:  # noqa: BLE001 - test harness
        FAILED.append((name, exc))
        print(f"FAIL  {name}: {exc}")


# unit_convert ---------------------------------------------------------------
check("km_to_m", "select unit_convert(1, 'km', 'm')", 1000.0)
check("mile_to_km", "select unit_convert(1, 'mi', 'km')", 1.609344)
check("celsius_to_fahrenheit", "select unit_convert(100, 'C', 'F')", 212.0)
check("fahrenheit_to_celsius", "select unit_convert(32, 'F', 'C')", 0.0)
check("celsius_to_kelvin", "select unit_convert(0, 'C', 'K')", 273.15)
check("case_insensitive", "select unit_convert(1, 'KM', 'M')", 1000.0)
check("incompatible_units", "select unit_convert(1, 'km', 'kg')", None)
check("unknown_unit", "select unit_convert(1, 'parsec', 'm')", None)
check("convertible_yes", "select unit_convertible('m', 'ft')", 1)
check("convertible_no", "select unit_convertible('m', 's')", 0)
check("unit_kind", "select unit_kind('mbar')", None)
check("unit_kind_length", "select unit_kind('ft')", "length")
check("unit_factor", "select unit_factor('km', 'm')", 1000.0)
check("unit_factor_temperature", "select unit_factor('C', 'F')", None)
check(
    "unit_list_count",
    "select json_array_length(unit_list('length'))",
    10,
)

# identifiers ---------------------------------------------------------------
check("isbn10_check", "select isbn10_check_digit('030640615')", "2")
check("isbn13_check", "select isbn13_check_digit('978030640615')", "7")
check("isbn10_to_13", "select isbn10_to_13('0306406152')", "9780306406157")
check("isbn13_to_10", "select isbn13_to_10('9780306406157')", "0306406152")
check("isbn13_to_10_979", "select isbn13_to_10('9790306406151')", None)
check("ean13_check", "select ean13_check_digit('400638133393')", "1")
check("upca_check", "select upca_check_digit('03600029145')", "2")
check("upca_valid", "select upca_valid('036000291452')", 1)
check("imei_check", "select imei_check_digit('49015420323751')", "8")
check("vin_check", "select vin_check_digit('1M8GDM9AXKP042788')", "X")
check("iban_check_digits", "select iban_check_digits('DE89370400440532013000')", "89")
check("corporate_number", "select corporate_number_valid('7000012050002')", 1)
check("corporate_number_bad", "select corporate_number_valid('7000012050003')", 0)
check("postal_normalize", "select jp_postal_normalize('123-4567')", "1234567")
check("postal_normalize_fullwidth", "select jp_postal_normalize('123\u20104567')", "1234567")

# jp_text -------------------------------------------------------------------
check("hira_to_kata", "select hiragana_to_katakana('あいうえお')", "アイウエオ")
check("kata_to_hira", "select katakana_to_hiragana('カタカナ')", "かたかな")
check("zenkaku_to_hankaku_ascii", "select zenkaku_to_hankaku('ＡＢＣ１２３')", "ABC123")
check("hankaku_to_zenkaku_ascii", "select hankaku_to_zenkaku('ABC123')", "ＡＢＣ１２３")
check("hankaku_kana", "select hankaku_kana_to_zenkaku('ｶﾞﾊﾟ')", "ガパ")
check("romaji_basic", "select to_romaji('かきくけこ')", "kakikukeko")
check("romaji_digraph", "select to_romaji('しゃしん')", "shashin")
check("romaji_sokuon", "select to_romaji('がっこう')", "gakkou")
check("kanji_number", "select kanji_number_to_int('一万二千三百四十五')", 12345)
kanji = one("select int_to_kanji_number(12345)")
check("kanji_number_roundtrip", "select kanji_number_to_int(?)", 12345, kanji)
check("kanji_number_ten", "select int_to_kanji_number(10)", "十")
check("era_to_year", "select era_to_year('令和', 3)", 2021)
check("year_to_era", "select year_to_era(1989)", "平成1")
check("kana_row", "select kana_row('ガ')", "か行")
check("dakuten_remove", "select dakuten_remove('がぱヴ')", "かはウ")
check("mora_count", "select kana_mora_count('きょう')", 2)

# stats_tests ---------------------------------------------------------------
check("normal_cdf_half", "select normal_cdf(0, 0, 1)", 0.5)
check("normal_cdf_bad_sigma", "select normal_cdf(1, 0, 0)", None)
check("normal_pdf_peak", "select normal_pdf(0, 0, 1)", 0.3989422804014327)
_t = one("select t_test_one_sample('[1,2,3,4,5]', 3)")
_t = json.loads(_t)
check("t_test_stat", "select ?", 0.0, _t["t"])
check("t_test_df", "select ?", 4.0, _t["df"])
_reg = json.loads(one("select linear_regression('[1,2,3,4]', '[2,4,6,8]')"))
check("regression_slope", "select ?", 2.0, _reg["slope"])
check("regression_r2", "select ?", 1.0, _reg["r2"])
_km = json.loads(one("select kmeans_1d('[1,1.1,0.9,10,10.1,9.9]', 2, 20)"))
check("kmeans_labels", "select ?", 2, len(set(_km["labels"])))
check("kmeans_inertia_positive", "select ?", 1, int(_km["inertia"] < 1.0))
check("spearman_perfect", "select spearman_r('[1,2,3,4]', '[10,20,30,40]')", 1.0)
check("kendall_perfect", "select kendall_tau('[1,2,3,4]', '[10,20,30,40]')", 1.0)
check("spearman_reverse", "select spearman_r('[1,2,3,4]', '[4,3,2,1]')", -1.0)
check("binomial_extreme", "select binomial_test(5, 10, 0.5)", 1.0)
_bh = json.loads(one("select fdr_bh('[0.01,0.04,0.03]')"))
check("fdr_bh_first", "select ?", 0.03, _bh[0])
_bon = json.loads(one("select bonferroni('[0.01,0.5,0.2]')"))
check("bonferroni_mid", "select ?", 1.0, _bon[1])
check("bayes_update", "select bayes_update(0.01, 0.99, 0.05)", 0.0099 / (0.0099 + 0.0495))

# matrix --------------------------------------------------------------------
check("mat_mul", "select mat_mul('[[1,2],[3,4]]', '[[5,6],[7,8]]')", "[[19,22],[43,50]]")
check("mat_det", "select mat_det('[[1,2],[3,4]]')", -2.0)
_inv = json.loads(one("select mat_inverse('[[4,7],[2,6]]')"))
check(
    "mat_inverse",
    "select ?",
    True,
    all(
        abs(got - want) < 1e-12
        for got, want in zip(
            [v for row in _inv for v in row], [0.6, -0.7, -0.2, 0.4]
        )
    ),
)
check("mat_solve", "select mat_solve('[[2,1],[1,3]]', '[5,10]')", "[1,3]")
check("mat_transpose", "select mat_transpose('[[1,2,3],[4,5,6]]')", "[[1,4],[2,5],[3,6]]")
check("mat_rank", "select mat_rank('[[1,2],[2,4]]')", 1)
check("mat_trace", "select mat_trace('[[1,2],[3,4]]')", 5.0)
check("mat_identity", "select mat_identity(2)", "[[1,0],[0,1]]")
check("mat_shape", "select mat_shape('[[1,2,3],[4,5,6]]')", "2x3")
check("mat_singular_inverse", "select mat_inverse('[[1,2],[2,4]]')", None)
check("mat_mul_mismatch", "select mat_mul('[[1,2]]', '[[1,2]]')", None)

print(f"\npassed: {PASSED}, failed: {len(FAILED)}")
sys.exit(1 if FAILED else 0)
