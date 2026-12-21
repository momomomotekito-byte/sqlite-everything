# bench_rigorous

- A: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll` (sha256 `56f02ca618dbaa20`)
- B: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-native-target\release\sqlite_everything.dll` (sha256 `80f989eb01571db7`)
- Environment: Python 3.14.7 / SQLite 3.50.4 / Windows-11-10.0.26300-SP0
- Settings: runs 7 / automatic iterations (target 50 ms per block) / warmup 30 / noise 1.3× / bootstrap 2000
- Run at: 2026-12-19 22:04:16
- ratio = B/A (time ratio). Greater than 1 means B is slower, i.e. A is faster.

## summary

| case | A median | B median | ratio | verdict |
|---|---:|---:|---:|---|
| sha256 | 3.16 µs | 3.28 µs | 1.02× | noise |
| md5 | 3.75 µs | 3.74 µs | 0.987× | noise |
| sha1 | 3.98 µs | 3.84 µs | 0.971× | noise |
| blake3 | 3.44 µs | 3.45 µs | 1× | noise |
| base64 enc | 3.16 µs | 3.18 µs | 1× | noise |
| base64 dec | 3.04 µs | 3.02 µs | 0.99× | noise |
| levenshtein | 2.77 µs | 3.13 µs | 1.04× | noise |
| soundex | 2.99 µs | 2.96 µs | 0.997× | noise |
| caverphone | 3.69 µs | 3.6 µs | 0.972× | noise |
| split_part | 3.12 µs | 3.1 µs | 0.993× | noise |
| reverse | 3.41 µs | 3.43 µs | 1× | noise |
| repeat | 2.71 µs | 2.75 µs | 1.01× | noise |
| regexp | 3.28 µs | 3.29 µs | 1× | noise |
| json pretty | 4.35 µs | 4.31 µs | 0.98× | noise |
| uuid4 | 2.16 µs | 2.2 µs | 1.02× | noise |
| median (10k rows) | 452 µs | 526 µs | 1.14× | noise |
| percentile (10k rows) | 568 µs | 620 µs | 1.12× | noise |
| stddev (10k rows) | 517 µs | 568 µs | 1.03× | noise |

## detail (per-op)

| case | side | iters | median | min | mean | stddev | 95% CI |
|---|---:|---:|---:|---:|---:|---:|---|
| sha256 | A | 14285 | 3.16 µs | 3.04 µs | 3.22 µs | 140 ns | [3.1 µs, 3.33 µs] |
| sha256 | B | 14285 | 3.28 µs | 2.98 µs | 3.27 µs | 165 ns | [3.19 µs, 3.36 µs] |
| sha256 | B/A | 14285 | 1.02× | 0.929× | 1.02× | 0.0496× | [0.978×, 1.06×] |
| md5 | A | 13888 | 3.75 µs | 3.22 µs | 3.71 µs | 240 ns | [3.66 µs, 3.86 µs] |
| md5 | B | 13888 | 3.74 µs | 2.7 µs | 3.62 µs | 421 ns | [3.65 µs, 3.82 µs] |
| md5 | B/A | 13888 | 0.987× | 0.839× | 0.974× | 0.0686× | [0.941×, 1.02×] |
| sha1 | A | 8680 | 3.98 µs | 3.69 µs | 3.99 µs | 158 ns | [3.94 µs, 4.11 µs] |
| sha1 | B | 8680 | 3.84 µs | 3.69 µs | 3.85 µs | 115 ns | [3.76 µs, 3.93 µs] |
| sha1 | B/A | 8680 | 0.971× | 0.885× | 0.967× | 0.0546× | [0.922×, 1.02×] |
| blake3 | A | 15923 | 3.44 µs | 3.26 µs | 3.41 µs | 104 ns | [3.31 µs, 3.5 µs] |
| blake3 | B | 15923 | 3.45 µs | 3.21 µs | 3.42 µs | 141 ns | [3.29 µs, 3.49 µs] |
| blake3 | B/A | 15923 | 1× | 0.984× | 1× | 0.0188× | [0.987×, 1.01×] |
| base64 enc | A | 17123 | 3.16 µs | 2.98 µs | 3.14 µs | 104 ns | [3.09 µs, 3.18 µs] |
| base64 enc | B | 17123 | 3.18 µs | 3.06 µs | 3.2 µs | 108 ns | [3.11 µs, 3.28 µs] |
| base64 enc | B/A | 17123 | 1× | 0.972× | 1.02× | 0.0571× | [0.978×, 1.04×] |
| base64 dec | A | 17857 | 3.04 µs | 2.86 µs | 2.99 µs | 79 ns | [2.89 µs, 3.04 µs] |
| base64 dec | B | 17857 | 3.02 µs | 2.82 µs | 3.03 µs | 130 ns | [2.94 µs, 3.17 µs] |
| base64 dec | B/A | 17857 | 0.99× | 0.979× | 1.01× | 0.0434× | [0.986×, 1.05×] |
| levenshtein | A | 1424 | 2.77 µs | 2.63 µs | 2.92 µs | 347 ns | [2.68 µs, 3.29 µs] |
| levenshtein | B | 1424 | 3.13 µs | 2.67 µs | 3.14 µs | 390 ns | [2.89 µs, 3.39 µs] |
| levenshtein | B/A | 1424 | 1.04× | 0.885× | 1.08× | 0.174× | [0.96×, 1.29×] |
| soundex | A | 18518 | 2.99 µs | 2.9 µs | 3 µs | 75 ns | [2.95 µs, 3.08 µs] |
| soundex | B | 18518 | 2.96 µs | 2.84 µs | 2.95 µs | 97 ns | [2.84 µs, 3.04 µs] |
| soundex | B/A | 18518 | 0.997× | 0.922× | 0.982× | 0.0507× | [0.923×, 1.01×] |
| caverphone | A | 15243 | 3.69 µs | 3.48 µs | 3.67 µs | 122 ns | [3.56 µs, 3.78 µs] |
| caverphone | B | 15243 | 3.6 µs | 3.52 µs | 3.62 µs | 81 ns | [3.55 µs, 3.68 µs] |
| caverphone | B/A | 15243 | 0.972× | 0.92× | 0.988× | 0.0444× | [0.965×, 1.02×] |
| split_part | A | 16778 | 3.12 µs | 2.89 µs | 3.07 µs | 158 ns | [2.9 µs, 3.19 µs] |
| split_part | B | 16778 | 3.1 µs | 3.01 µs | 3.08 µs | 56 ns | [3.01 µs, 3.1 µs] |
| split_part | B/A | 16778 | 0.993× | 0.938× | 1.01× | 0.0596× | [0.946×, 1.05×] |
| reverse | A | 15723 | 3.41 µs | 3.38 µs | 3.46 µs | 94 ns | [3.39 µs, 3.58 µs] |
| reverse | B | 15723 | 3.43 µs | 3.26 µs | 3.45 µs | 102 ns | [3.41 µs, 3.55 µs] |
| reverse | B/A | 15723 | 1× | 0.959× | 0.996× | 0.03× | [0.964×, 1.01×] |
| repeat | A | 18248 | 2.71 µs | 2.57 µs | 2.73 µs | 110 ns | [2.65 µs, 2.85 µs] |
| repeat | B | 18248 | 2.75 µs | 2.64 µs | 2.75 µs | 79 ns | [2.66 µs, 2.82 µs] |
| repeat | B/A | 18248 | 1.01× | 0.932× | 1.01× | 0.0477× | [0.969×, 1.05×] |
| regexp | A | 16233 | 3.28 µs | 3.04 µs | 3.26 µs | 206 ns | [3.05 µs, 3.51 µs] |
| regexp | B | 16233 | 3.29 µs | 3.08 µs | 3.3 µs | 130 ns | [3.23 µs, 3.44 µs] |
| regexp | B/A | 16233 | 1× | 0.951× | 1.01× | 0.0512× | [0.968×, 1.06×] |
| json pretty | A | 12135 | 4.35 µs | 4.03 µs | 4.35 µs | 175 ns | [4.28 µs, 4.51 µs] |
| json pretty | B | 12135 | 4.31 µs | 4.15 µs | 4.27 µs | 80 ns | [4.2 µs, 4.34 µs] |
| json pretty | B/A | 12135 | 0.98× | 0.927× | 0.984× | 0.0394× | [0.957×, 1.01×] |
| uuid4 | A | 22727 | 2.16 µs | 2.13 µs | 2.23 µs | 131 ns | [2.14 µs, 2.32 µs] |
| uuid4 | B | 22727 | 2.2 µs | 2.1 µs | 2.25 µs | 178 ns | [2.17 µs, 2.24 µs] |
| uuid4 | B/A | 22727 | 1.02× | 0.884× | 1.01× | 0.0817× | [0.942×, 1.05×] |
| median (10k rows) | A | 80 | 452 µs | 422 µs | 458 µs | 36.5 µs | [430 µs, 487 µs] |
| median (10k rows) | B | 80 | 526 µs | 482 µs | 522 µs | 28.9 µs | [494 µs, 550 µs] |
| median (10k rows) | B/A | 80 | 1.14× | 0.991× | 1.15× | 0.094× | [1.07×, 1.22×] |
| percentile (10k rows) | A | 72 | 568 µs | 491 µs | 576 µs | 51.6 µs | [541 µs, 623 µs] |
| percentile (10k rows) | B | 72 | 620 µs | 574 µs | 620 µs | 37.1 µs | [576 µs, 661 µs] |
| percentile (10k rows) | B/A | 72 | 1.12× | 0.93× | 1.08× | 0.0972× | [0.982×, 1.17×] |
| stddev (10k rows) | A | 87 | 517 µs | 467 µs | 521 µs | 32.1 µs | [510 µs, 545 µs] |
| stddev (10k rows) | B | 87 | 568 µs | 480 µs | 553 µs | 49.9 µs | [512 µs, 586 µs] |
| stddev (10k rows) | B/A | 87 | 1.03× | 0.935× | 1.06× | 0.134× | [0.99×, 1.11×] |
