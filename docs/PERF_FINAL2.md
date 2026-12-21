# bench_rigorous

- A: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll` (sha256 `9a9338d05d30647d`)
- B: `C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\sqlean\sqlean.dll` (sha256 `14b107018e5dfe4a`)
- Environment: Python 3.14.7 / SQLite 3.50.4 / Windows-11-10.0.26300-SP0
- Settings: runs 9 / automatic iterations (target 50 ms per block) / warmup 30 / noise 1.3× / bootstrap 2000
- Run at: 2026-12-20 10:53:19
- ratio = B/A (time ratio). Greater than 1 means B is slower, i.e. A is faster.

## summary

| case | A median | B median | ratio | verdict |
|---|---:|---:|---:|---|
| sha256 | 3.27 µs | 4.53 µs | 1.45× | A faster |
| md5 | 3.67 µs | 3.54 µs | 1.14× | noise |
| sha1 | 3.89 µs | 3.59 µs | 0.926× | noise |
| base64 dec | 3.09 µs | 2.89 µs | 0.926× | noise |
| soundex | 2.97 µs | 2.52 µs | 0.951× | noise |
| caverphone | 3.31 µs | 3.06 µs | 0.927× | noise |
| split_part | 3.14 µs | 2.92 µs | 0.891× | noise |
| repeat | 2.77 µs | 2.61 µs | 0.927× | noise |
| median (10k rows) | 551 µs | 1.38 ms | 2.53× | A faster |
| stddev (10k rows) | 554 µs | 489 µs | 0.858× | noise |

## detail (per-op)

| case | side | iters | median | min | mean | stddev | 95% CI |
|---|---:|---:|---:|---:|---:|---:|---|
| sha256 | A | 10040 | 3.27 µs | 2.94 µs | 3.22 µs | 181 ns | [3.04 µs, 3.42 µs] |
| sha256 | B | 10040 | 4.53 µs | 4.44 µs | 4.65 µs | 223 ns | [4.5 µs, 4.93 µs] |
| sha256 | B/A | 10040 | 1.45× | 1.35× | 1.44× | 0.0622× | [1.38×, 1.51×] |
| md5 | A | 13812 | 3.67 µs | 1.72 µs | 3.24 µs | 854 ns | [1.94 µs, 3.88 µs] |
| md5 | B | 13812 | 3.54 µs | 2.72 µs | 3.6 µs | 508 ns | [3.11 µs, 4.19 µs] |
| md5 | B/A | 13812 | 1.14× | 0.867× | 1.17× | 0.288× | [0.924×, 1.59×] |
| sha1 | A | 13089 | 3.89 µs | 3.79 µs | 3.91 µs | 97 ns | [3.83 µs, 4.01 µs] |
| sha1 | B | 13089 | 3.59 µs | 3.25 µs | 3.6 µs | 217 ns | [3.4 µs, 3.79 µs] |
| sha1 | B/A | 13089 | 0.926× | 0.818× | 0.919× | 0.063× | [0.874×, 0.96×] |
| base64 dec | A | 17361 | 3.09 µs | 2.95 µs | 3.1 µs | 112 ns | [2.97 µs, 3.21 µs] |
| base64 dec | B | 17361 | 2.89 µs | 2.63 µs | 2.85 µs | 173 ns | [2.68 µs, 2.97 µs] |
| base64 dec | B/A | 17361 | 0.926× | 0.822× | 0.922× | 0.0695× | [0.867×, 0.963×] |
| soundex | A | 16447 | 2.97 µs | 1.06 µs | 2.4 µs | 1.01 µs | [1.08 µs, 3.29 µs] |
| soundex | B | 16447 | 2.52 µs | 1.25 µs | 2.45 µs | 486 ns | [2.31 µs, 2.76 µs] |
| soundex | B/A | 16447 | 0.951× | 0.72× | 1.21× | 0.601× | [0.814×, 2.14×] |
| caverphone | A | 16556 | 3.31 µs | 3.01 µs | 3.3 µs | 131 ns | [3.22 µs, 3.4 µs] |
| caverphone | B | 16556 | 3.06 µs | 2.89 µs | 3.08 µs | 149 ns | [2.99 µs, 3.25 µs] |
| caverphone | B/A | 16556 | 0.927× | 0.86× | 0.937× | 0.0604× | [0.879×, 1.01×] |
| split_part | A | 16025 | 3.14 µs | 2.96 µs | 3.19 µs | 137 ns | [3.1 µs, 3.34 µs] |
| split_part | B | 16025 | 2.92 µs | 2.36 µs | 2.81 µs | 222 ns | [2.52 µs, 2.94 µs] |
| split_part | B/A | 16025 | 0.891× | 0.762× | 0.883× | 0.0669× | [0.808×, 0.936×] |
| repeat | A | 18796 | 2.77 µs | 2.66 µs | 2.81 µs | 110 ns | [2.72 µs, 2.97 µs] |
| repeat | B | 18796 | 2.61 µs | 2.35 µs | 2.58 µs | 106 ns | [2.49 µs, 2.64 µs] |
| repeat | B/A | 18796 | 0.927× | 0.788× | 0.92× | 0.0557× | [0.919×, 0.957×] |
| median (10k rows) | A | 34 | 551 µs | 405 µs | 542 µs | 76.1 µs | [453 µs, 617 µs] |
| median (10k rows) | B | 34 | 1.38 ms | 1.33 ms | 1.38 ms | 20.1 µs | [1.37 ms, 1.4 ms] |
| median (10k rows) | B/A | 34 | 2.53× | 2.14× | 2.6× | 0.426× | [2.22×, 3.1×] |
| stddev (10k rows) | A | 118 | 554 µs | 402 µs | 533 µs | 69.7 µs | [469 µs, 570 µs] |
| stddev (10k rows) | B | 118 | 489 µs | 431 µs | 482 µs | 24.2 µs | [463 µs, 492 µs] |
| stddev (10k rows) | B/A | 118 | 0.858× | 0.74× | 0.922× | 0.16× | [0.777×, 1.09×] |
