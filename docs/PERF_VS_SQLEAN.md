# bench_rigorous

- A: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll` (sha256 `8f68dda452caa3c1`)
- B: `C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\sqlean\sqlean.dll` (sha256 `14b107018e5dfe4a`)
- Environment: Python 3.14.7 / SQLite 3.50.4 / Windows-11-10.0.26300-SP0
- Settings: runs 7 / automatic iterations (target 50 ms per block) / warmup 30 / noise 1.3× / bootstrap 2000
- Run at: 2026-12-19 19:06:54
- ratio = B/A (time ratio). Greater than 1 means B is slower, i.e. A is faster.

## summary

| case | A median | B median | ratio | verdict |
|---|---:|---:|---:|---|
| sha256 | 3.35 µs | 4.91 µs | 1.44× | A faster |
| md5 | 3.83 µs | 3.4 µs | 0.879× | noise |
| sha1 | 4.02 µs | 3.67 µs | 0.913× | noise |
| blake3 | 3.16 µs | 3.31 µs | 1.07× | noise |
| base64 enc | 3.29 µs | 3.06 µs | 0.952× | noise |
| base64 dec | 3.03 µs | 2.73 µs | 0.888× | noise |
| levenshtein | 3.63 µs | 2.73 µs | 0.753× | B faster |
| soundex | 3.66 µs | 2.92 µs | 0.799× | noise |
| caverphone | 3.4 µs | 2.84 µs | 0.837× | noise |
| split_part | 3.06 µs | 2.45 µs | 0.816× | noise |
| reverse | 3.71 µs | 3.12 µs | 0.849× | noise |
| repeat | 2.69 µs | 2.28 µs | 0.848× | noise |
| regexp | 3.44 µs | 6.06 µs | 1.76× | A faster |
| json pretty | 3.92 µs | 3.44 µs | 0.871× | noise |
| uuid4 | 2.91 µs | 2.37 µs | 0.8× | noise |
| median (10k rows) | 485 µs | 1.32 ms | 2.74× | A faster |
| percentile (10k rows) | 563 µs | 1.41 ms | 2.55× | A faster |
| stddev (10k rows) | 419 µs | 398 µs | 0.908× | noise |

## detail (per-op)

| case | side | iters | median | min | mean | stddev | 95% CI |
|---|---:|---:|---:|---:|---:|---:|---|
| sha256 | A | 10040 | 3.35 µs | 3.3 µs | 3.38 µs | 73 ns | [3.31 µs, 3.45 µs] |
| sha256 | B | 10040 | 4.91 µs | 4.77 µs | 4.92 µs | 170 ns | [4.77 µs, 4.99 µs] |
| sha256 | B/A | 10040 | 1.44× | 1.36× | 1.46× | 0.0726× | [1.42×, 1.51×] |
| md5 | A | 12315 | 3.83 µs | 3.67 µs | 3.88 µs | 171 ns | [3.76 µs, 3.99 µs] |
| md5 | B | 12315 | 3.4 µs | 3.22 µs | 3.4 µs | 154 ns | [3.23 µs, 3.58 µs] |
| md5 | B/A | 12315 | 0.879× | 0.793× | 0.879× | 0.0503× | [0.845×, 0.903×] |
| sha1 | A | 13586 | 4.02 µs | 3.65 µs | 3.97 µs | 210 ns | [3.81 µs, 4.2 µs] |
| sha1 | B | 13586 | 3.67 µs | 3.37 µs | 3.63 µs | 159 ns | [3.52 µs, 3.78 µs] |
| sha1 | B/A | 13586 | 0.913× | 0.843× | 0.916× | 0.0469× | [0.886×, 0.966×] |
| blake3 | A | 14970 | 3.16 µs | 3.05 µs | 3.15 µs | 76 ns | [3.06 µs, 3.21 µs] |
| blake3 | B | 14970 | 3.31 µs | 3.27 µs | 3.32 µs | 47 ns | [3.28 µs, 3.36 µs] |
| blake3 | B/A | 14970 | 1.07× | 1.02× | 1.06× | 0.0282× | [1.02×, 1.08×] |
| base64 enc | A | 14124 | 3.29 µs | 3.06 µs | 3.26 µs | 152 ns | [3.13 µs, 3.43 µs] |
| base64 enc | B | 14124 | 3.06 µs | 2.58 µs | 3.02 µs | 215 ns | [2.98 µs, 3.15 µs] |
| base64 enc | B/A | 14124 | 0.952× | 0.776× | 0.929× | 0.0704× | [0.92×, 0.975×] |
| base64 dec | A | 17123 | 3.03 µs | 2.94 µs | 3.04 µs | 55 ns | [3.01 µs, 3.09 µs] |
| base64 dec | B | 17123 | 2.73 µs | 2.65 µs | 2.74 µs | 97 ns | [2.66 µs, 2.8 µs] |
| base64 dec | B/A | 17123 | 0.888× | 0.856× | 0.903× | 0.0475× | [0.867×, 0.931×] |
| levenshtein | A | 14619 | 3.63 µs | 3.44 µs | 3.62 µs | 113 ns | [3.5 µs, 3.7 µs] |
| levenshtein | B | 14619 | 2.73 µs | 1.46 µs | 2.49 µs | 538 ns | [2.02 µs, 2.84 µs] |
| levenshtein | B/A | 14619 | 0.753× | 0.426× | 0.687× | 0.143× | [0.546×, 0.782×] |
| soundex | A | 14792 | 3.66 µs | 3.42 µs | 3.63 µs | 157 ns | [3.45 µs, 3.74 µs] |
| soundex | B | 14792 | 2.92 µs | 2.73 µs | 2.93 µs | 138 ns | [2.82 µs, 3.03 µs] |
| soundex | B/A | 14792 | 0.799× | 0.754× | 0.806× | 0.0353× | [0.79×, 0.847×] |
| caverphone | A | 14285 | 3.4 µs | 3.34 µs | 3.41 µs | 55 ns | [3.38 µs, 3.41 µs] |
| caverphone | B | 14285 | 2.84 µs | 2.7 µs | 2.86 µs | 128 ns | [2.78 µs, 2.92 µs] |
| caverphone | B/A | 14285 | 0.837× | 0.794× | 0.839× | 0.0396× | [0.807×, 0.865×] |
| split_part | A | 15337 | 3.06 µs | 2.24 µs | 2.92 µs | 325 ns | [2.85 µs, 3.09 µs] |
| split_part | B | 15337 | 2.45 µs | 2.38 µs | 2.46 µs | 58 ns | [2.39 µs, 2.52 µs] |
| split_part | B/A | 15337 | 0.816× | 0.774× | 0.852× | 0.112× | [0.789×, 0.866×] |
| reverse | A | 13020 | 3.71 µs | 3.58 µs | 3.78 µs | 154 ns | [3.71 µs, 3.84 µs] |
| reverse | B | 13020 | 3.12 µs | 3 µs | 3.19 µs | 211 ns | [3.06 µs, 3.28 µs] |
| reverse | B/A | 13020 | 0.849× | 0.738× | 0.846× | 0.0605× | [0.832×, 0.858×] |
| repeat | A | 18796 | 2.69 µs | 2.56 µs | 2.67 µs | 82 ns | [2.57 µs, 2.74 µs] |
| repeat | B | 18796 | 2.28 µs | 1.74 µs | 2.24 µs | 257 ns | [2.2 µs, 2.32 µs] |
| repeat | B/A | 18796 | 0.848× | 0.628× | 0.843× | 0.113× | [0.803×, 0.903×] |
| regexp | A | 8650 | 3.44 µs | 3.33 µs | 3.52 µs | 158 ns | [3.4 µs, 3.71 µs] |
| regexp | B | 8650 | 6.06 µs | 5.92 µs | 6.05 µs | 126 ns | [5.92 µs, 6.12 µs] |
| regexp | B/A | 8650 | 1.76× | 1.58× | 1.72× | 0.0801× | [1.63×, 1.78×] |
| json pretty | A | 12562 | 3.92 µs | 3.87 µs | 3.92 µs | 52 ns | [3.88 µs, 3.96 µs] |
| json pretty | B | 12562 | 3.44 µs | 3.34 µs | 3.43 µs | 62 ns | [3.37 µs, 3.49 µs] |
| json pretty | B/A | 12562 | 0.871× | 0.857× | 0.876× | 0.0173× | [0.863×, 0.89×] |
| uuid4 | A | 16891 | 2.91 µs | 2.81 µs | 2.95 µs | 115 ns | [2.87 µs, 3.08 µs] |
| uuid4 | B | 16891 | 2.37 µs | 2.23 µs | 2.37 µs | 88 ns | [2.3 µs, 2.45 µs] |
| uuid4 | B/A | 16891 | 0.8× | 0.76× | 0.803× | 0.0305× | [0.775×, 0.828×] |
| median (10k rows) | A | 37 | 485 µs | 355 µs | 457 µs | 73.3 µs | [388 µs, 498 µs] |
| median (10k rows) | B | 37 | 1.32 ms | 1.26 ms | 1.31 ms | 35 µs | [1.28 ms, 1.33 ms] |
| median (10k rows) | B/A | 37 | 2.74× | 2.3× | 2.93× | 0.464× | [2.64×, 3.42×] |
| percentile (10k rows) | A | 35 | 563 µs | 499 µs | 605 µs | 83.4 µs | [550 µs, 689 µs] |
| percentile (10k rows) | B | 35 | 1.41 ms | 1.31 ms | 1.39 ms | 44.3 µs | [1.36 ms, 1.43 ms] |
| percentile (10k rows) | B/A | 35 | 2.55× | 1.95× | 2.34× | 0.3× | [1.98×, 2.57×] |
| stddev (10k rows) | A | 76 | 419 µs | 392 µs | 441 µs | 49.7 µs | [402 µs, 496 µs] |
| stddev (10k rows) | B | 76 | 398 µs | 367 µs | 407 µs | 43 µs | [368 µs, 459 µs] |
| stddev (10k rows) | B/A | 76 | 0.908× | 0.878× | 0.924× | 0.0425× | [0.884×, 0.96×] |
