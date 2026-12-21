# bench_rigorous

- A: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll` (sha256 `1ca5dcfcd6be0644`)
- B: `C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\sqlean\sqlean.dll` (sha256 `14b107018e5dfe4a`)
- Environment: Python 3.14.7 / SQLite 3.50.4 / Windows-11-10.0.26300-SP0
- Settings: runs 7 / automatic iterations (target 50 ms per block) / warmup 30 / noise 1.3× / bootstrap 2000
- Run at: 2026-12-19 20:10:23
- ratio = B/A (time ratio). Greater than 1 means B is slower, i.e. A is faster.

## summary

| case | A median | B median | ratio | verdict |
|---|---:|---:|---:|---|
| sha256 | 3.27 µs | 4.91 µs | 1.49× | A faster |
| levenshtein | 3.14 µs | 2.83 µs | 0.923× | noise |
| regexp | 3.73 µs | 6.51 µs | 1.75× | A faster |
| median (10k rows) | 535 µs | 1.35 ms | 2.52× | A faster |
| percentile (10k rows) | 595 µs | 1.39 ms | 2.33× | A faster |

## detail (per-op)

| case | side | iters | median | min | mean | stddev | 95% CI |
|---|---:|---:|---:|---:|---:|---:|---|
| sha256 | A | 10917 | 3.27 µs | 3.12 µs | 3.32 µs | 169 ns | [3.19 µs, 3.45 µs] |
| sha256 | B | 10917 | 4.91 µs | 4.72 µs | 5 µs | 291 ns | [4.81 µs, 5.17 µs] |
| sha256 | B/A | 10917 | 1.49× | 1.36× | 1.51× | 0.134× | [1.43×, 1.5×] |
| levenshtein | A | 17605 | 3.14 µs | 1.96 µs | 2.99 µs | 458 ns | [3.06 µs, 3.19 µs] |
| levenshtein | B | 17605 | 2.83 µs | 2.75 µs | 2.87 µs | 130 ns | [2.77 µs, 3.02 µs] |
| levenshtein | B/A | 17605 | 0.923× | 0.868× | 0.989× | 0.205× | [0.879×, 0.983×] |
| regexp | A | 8960 | 3.73 µs | 2.8 µs | 3.58 µs | 357 ns | [3.48 µs, 3.78 µs] |
| regexp | B | 8960 | 6.51 µs | 6.16 µs | 6.41 µs | 217 ns | [6.18 µs, 6.57 µs] |
| regexp | B/A | 8960 | 1.75× | 1.62× | 1.81× | 0.24× | [1.7×, 1.77×] |
| median (10k rows) | A | 31 | 535 µs | 435 µs | 535 µs | 94.6 µs | [440 µs, 637 µs] |
| median (10k rows) | B | 31 | 1.35 ms | 1.3 ms | 1.36 ms | 39.3 µs | [1.33 ms, 1.39 ms] |
| median (10k rows) | B/A | 31 | 2.52× | 2.12× | 2.61× | 0.456× | [2.13×, 3.16×] |
| percentile (10k rows) | A | 37 | 595 µs | 503 µs | 584 µs | 44.6 µs | [550 µs, 610 µs] |
| percentile (10k rows) | B | 37 | 1.39 ms | 1.34 ms | 1.4 ms | 44.5 µs | [1.36 ms, 1.44 ms] |
| percentile (10k rows) | B/A | 37 | 2.33× | 2.09× | 2.41× | 0.249× | [2.25×, 2.53×] |
