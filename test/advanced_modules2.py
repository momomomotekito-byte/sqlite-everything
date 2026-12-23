#!/usr/bin/env python3
"""End-to-end tests for the second batch of advanced modules.

Usage:
    python test/advanced_modules2.py <path-to-sqlite_everything.dll>

Covers graph_advanced, sketch, time_series, string_algo, distributions,
number_theory, geometry_advanced and distance_metrics through SQL.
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


def check(name, sql, expected, *args, tol=1e-9):
    global PASSED
    try:
        got = one(sql, *args)
        if isinstance(expected, float):
            assert got is not None and abs(got - expected) < tol, f"got {got!r}"
        else:
            assert got == expected, f"got {got!r}, expected {expected!r}"
        PASSED += 1
        print("PASS  " + name)
    except Exception as exc:  # noqa: BLE001 - test harness
        FAILED.append((name, exc))
        print(f"FAIL  {name}: {exc}")


def check_json(name, sql, expected, *args):
    global PASSED
    try:
        got = json.loads(one(sql, *args))
        assert got == expected, f"got {got!r}, expected {expected!r}"
        PASSED += 1
        print("PASS  " + name)
    except Exception as exc:  # noqa: BLE001 - test harness
        FAILED.append((name, exc))
        print(f"FAIL  {name}: {exc}")


# graph_advanced -------------------------------------------------------------
check("graph_scc", "select graph_scc(3, '[[0,1],[1,2],[2,0]]')", "[[0,1,2]]")
check("graph_bridges", "select graph_bridges(3, '[[0,1],[1,2]]')", "[[0,1],[1,2]]")
check(
    "graph_articulation_points",
    "select graph_articulation_points(3, '[[0,1],[1,2]]')",
    "[1]",
)
check("graph_bellman_ford", "select graph_bellman_ford(3, '[[0,1,5],[1,2,2]]', 0)", "[0,5,7]")
check(
    "graph_floyd_warshall",
    "select graph_floyd_warshall(3, '[[0,1,5],[1,2,2]]')",
    "[[0,5,7],[null,0,2],[null,null,0]]",
)
check_json(
    "graph_mst",
    "select graph_mst(3, '[[0,1,1],[1,2,2],[0,2,3]]')",
    {"weight": 3, "edges": [[0, 1, 1], [1, 2, 2]]},
)
check("graph_max_flow", "select graph_max_flow(4, '[[0,1,1],[0,2,1],[1,3,1],[2,3,1]]', 0, 3)", 2)
check("graph_bipartite_match", "select graph_bipartite_match(2, 2, '[[0,0],[0,1],[1,0]]')", 2)
check("graph_betweenness", "select graph_betweenness(3, '[[0,1],[1,2]]')", "[0,1,0]")
check(
    "graph_closeness",
    "select json_extract(graph_closeness(3, '[[0,1],[1,2]]'), '$[1]')",
    1.0,
)
check("graph_diameter", "select graph_diameter(3, '[[0,1],[1,2]]')", 2)
check("graph_coloring", "select graph_coloring(3, '[[0,1],[1,2],[0,2]]')", "[0,1,2]")
check(
    "graph_transitive_closure",
    "select graph_transitive_closure(3, '[[0,1],[1,2]]')",
    "[[1,1,1],[0,1,1],[0,0,1]]",
)

# sketch ---------------------------------------------------------------------
check("bloom_magic", "select substr(hex(bloom_create(64, 3)), 1, 10)", "5351424C4D")
check("bloom_contains_hit", "select bloom_contains(bloom_add(bloom_create(64, 3), 'x'), 'x')", 1)
check("bloom_contains_miss", "select bloom_contains(bloom_create(64, 3), 'x')", 0)
check(
    "bloom_union",
    "select bloom_contains(bloom_union(bloom_add(bloom_create(64,3),'a'), bloom_add(bloom_create(64,3),'b')), 'b')",
    1,
)
check(
    "count_min_estimate",
    "select count_min_estimate(count_min_add(count_min_create(16, 3), 'x', 5), 'x')",
    5,
)
check(
    "hyperloglog",
    "select hyperloglog_estimate(hyperloglog_add(hyperloglog_add(hyperloglog_create(8), 'a'), 'b'))",
    2,
)
check("reservoir_sample", "select reservoir_sample('[1,2,3,4,5]', 2, 42)", "[1,2]")
check("minhash_jaccard", "select minhash_jaccard('[1,2,3]', '[1,2,3]', 8)", 1.0)

# time_series ----------------------------------------------------------------
check("dtw_distance", "select dtw_distance('[1,2,3]', '[1,2,3]')", 0.0)
check("autocorrelation", "select autocorrelation('[1,2,3,4]', 1)", 0.25)
check("cross_correlation", "select cross_correlation('[1,2,3]', '[1,2,3]', 0)", 1.0, tol=1e-9)
check("moving_average", "select moving_average('[1,2,3,4]', 2)", "[null,1.5,2.5,3.5]")
check_json(
    "seasonal_decompose",
    "select seasonal_decompose('[1,2,3,1,2,3,1,2,3]', 3)",
    {
        "trend": [None, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0, None],
        "seasonal": [-1.0, 0.0, 1.0],
        "residual": [None, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, None],
    },
)
check("peak_detect", "select peak_detect('[1,3,2,4,1]', 2, 1)", "[1,3]")
check("changepoint_mean", "select changepoint_mean('[1,1,1,5,5,5]')", 3)
check(
    "hurst_exponent",
    "select hurst_exponent(?) is not null",
    1,
    json.dumps([(i % 7) + i * 0.1 for i in range(64)]),
)
check("detrend", "select detrend('[1,2,3]')", "[0.0,0.0,0.0]")
check("zero_crossings", "select zero_crossings('[1,-1,1,-1]')", 3)
check("sample_entropy", "select sample_entropy('[1,2,1,2,1,2]', 2, 0.5)", 0.6931471805599453)
check("cumulative_sum", "select cumulative_sum('[1,2,3]')", "[1.0,3.0,6.0]")

# string_algo ----------------------------------------------------------------
check("kmp_find", "select kmp_find('hello world', 'world')", 6)
check("kmp_find_all", "select kmp_find_all('ababab', 'ab')", "[0,2,4]")
check("boyer_moore_find", "select boyer_moore_find('hello', 'll')", 2)
check("bwt", "select bwt('banana')", "nnbaaa")
check("bwt_inverse", "select bwt_inverse(bwt('banana'))", "abanan")
check("suffix_array", "select suffix_array('banana')", "[5,3,1,0,4,2]")
check("z_function", "select z_function('abacaba')", "[7,0,1,0,3,0,1]")
check(
    "longest_palindromic_substring",
    "select longest_palindromic_substring('abacaba')",
    "abacaba",
)
check("rle_encode", "select rle_encode('aaab')", "a3b1")
check("rle_decode", "select rle_decode('a3b1')", "aaab")
check("is_anagram", "select is_anagram('listen', 'silent')", 1)
check("anagram_signature", "select anagram_signature('hello')", "ehllo")
check("lcp_array", "select lcp_array('banana')", "[1,3,0,0,2]")

# distributions --------------------------------------------------------------
check("poisson_pmf", "select poisson_pmf(0, 1)", 0.36787944117144233)
check("poisson_cdf", "select poisson_cdf(0, 1)", 0.3678794411714422)
check("exponential_pdf", "select exponential_pdf(0, 1)", 1.0)
check("exponential_cdf", "select exponential_cdf(0, 1)", 0.0)
check("beta_cdf", "select beta_cdf(0.5, 1, 1)", 0.5)
check("beta_quantile", "select beta_quantile(0.5, 1, 1)", 0.5)
check("gamma_cdf", "select gamma_cdf(1, 1, 1)", 0.6321205588285578)
check("chi2_cdf", "select chi2_cdf(0, 1)", 0.0)
check("f_cdf", "select f_cdf(1, 1, 1)", 0.5)
check("lognormal_pdf", "select lognormal_pdf(1, 0, 1)", 0.39894228040143265)
check("weibull_pdf", "select weibull_pdf(1, 1, 1)", 0.36787944117144233)
check("uniform_pdf", "select uniform_pdf(0.5, 0, 1)", 1.0)
check("uniform_cdf", "select uniform_cdf(0.5, 0, 1)", 0.5)
check("cauchy_pdf", "select cauchy_pdf(0, 0, 1)", 0.3183098861837907)

# number_theory -------------------------------------------------------------
check("factorize", "select factorize(360)", "[[2,3],[3,2],[5,1]]")
check("is_prime_mr", "select is_prime_mr(97)", 1)
check("is_prime_mr_composite", "select is_prime_mr(561)", 0)
check("crt", "select crt('[2,3]', '[3,5]')", 8)
check("totient", "select totient(9)", 6)
check("divisors", "select divisors(12)", "[1,2,3,4,6,12]")
check("sigma_divisors", "select sigma_divisors(12)", 28)
check("mobius", "select mobius(30)", -1)
check("legendre_symbol", "select legendre_symbol(2, 7)", 1)
check("jacobi_symbol", "select jacobi_symbol(2, 15)", 1)
check("prime_count", "select prime_count(10)", 4)
check("next_prime", "select next_prime(10)", 11)
check("nth_prime", "select nth_prime(10)", 29)

# geometry_advanced ----------------------------------------------------------
check(
    "convex_hull",
    "select convex_hull('[[0,0],[1,0],[0,1],[1,1],[0.5,0.5]]')",
    "[[0.0,0.0],[1.0,0.0],[1.0,1.0],[0.0,1.0]]",
)
check("segments_intersect", "select segments_intersect('[0,0]','[1,1]','[0,1]','[1,0]')", 1)
check("polygon_contains_point", "select polygon_contains_point('[1,1]','[[0,0],[2,0],[2,2],[0,2]]')", 1)
check_json(
    "closest_pair",
    "select closest_pair('[[0,0],[1,0],[5,0]]')",
    {"distance": 1.0, "pair": [[0.0, 0.0], [1.0, 0.0]]},
)
check("line_intersection", "select line_intersection('[0,0]','[1,1]','[0,1]','[1,0]')", "[0.5,0.5]")
check("point_line_distance", "select point_line_distance('[0,0]','[0,1]','[1,1]')", 1.0)
check("polygon_signed_area", "select polygon_signed_area('[[0,0],[1,0],[1,1],[0,1]]')", 1.0)
check(
    "polygon_centroid_weighted",
    "select polygon_centroid_weighted('[[0,0],[2,0],[2,2],[0,2]]')",
    "[1.0,1.0]",
)
check(
    "rotate_point",
    "select json_extract(rotate_point('[1,0]', 1.5707963267948966, '[0,0]'), '$[1]')",
    1.0,
)
check_json(
    "circle_from_three_points",
    "select circle_from_three_points('[0,0]','[1,0]','[0,1]')",
    {"cx": 0.5, "cy": 0.5, "r": 0.7071067811865476},
)
check("triangle_area", "select triangle_area('[0,0]','[1,0]','[0,1]')", 0.5)
check("polygon_is_convex", "select polygon_is_convex('[[0,0],[1,0],[0.5,1]]')", 1)

# distance_metrics -----------------------------------------------------------
check("kl_divergence", "select kl_divergence('[1,0]','[1,0]')", 0.0)
check("js_divergence", "select js_divergence('[1,0]','[0,1]')", 1.0)
check("hellinger_distance", "select hellinger_distance('[1,0]','[0,1]')", 1.0)
check("wasserstein_1d", "select wasserstein_1d('[0]','[1]')", 1.0)
check("total_variation", "select total_variation('[1,0]','[0,1]')", 1.0)
check("bhattacharyya", "select bhattacharyya('[1,0]','[1,0]')", 0.0)
check("chi_square_distance", "select chi_square_distance('[1,0]','[1,0]')", 0.0)
check("canberra_distance", "select canberra_distance('[1,2]','[1,2]')", 0.0)
check("bray_curtis", "select bray_curtis('[1,2]','[1,2]')", 0.0)
check("cosine_distance", "select cosine_distance('[1,0]','[0,1]')", 1.0)
check_json(
    "tf_idf",
    "select tf_idf('[\"a b\",\"b c\"]')",
    [
        {"a": 1.4054651081081644, "b": 1.0},
        {"b": 1.0, "c": 1.4054651081081644},
    ],
)
check("term_frequency", "select term_frequency('[\"a\",\"b\",\"a\"]')", '{"a":2,"b":1}')
check("jaccard_distance", "select jaccard_distance('[1,2]','[1,2]')", 0.0)

print(f"\npassed: {PASSED}, failed: {len(FAILED)}")
sys.exit(1 if FAILED else 0)
