# bench_rigorous

- A: `C:\Users\Administrator\AppData\Local\Temp\opencode\sqlite-everything-target\release\sqlite_everything.dll` (sha256 `7a2e5e959315f5d7`)
- B: `C:\Users\Administrator\AppData\Local\Temp\opencode\extbench\sqlean\sqlean.dll` (sha256 `14b107018e5dfe4a`)
- Environment: Python 3.14.7 / SQLite 3.50.4 / Windows-11-10.0.26300-SP0
- Settings: runs 9 / automatic iterations (target 50 ms per block) / warmup 30 / noise 1.3× / bootstrap 2000
- Run at: 2026-12-20 09:45:52
- ratio = B/A (time ratio). Greater than 1 means B is slower, i.e. A is faster.

## summary

| case | A median | B median | ratio | verdict |
|---|---:|---:|---:|---|
| md5 | 1.68 µs | 1.5 µs | 0.893× | noise |
| sha1 | 1.61 µs | 1.45 µs | 0.9× | noise |
| base64 dec | 1.08 µs | 996 ns | 0.923× | noise |
| soundex | 1.06 µs | 977 ns | 0.923× | noise |
| caverphone | 1.39 µs | 1.21 µs | 0.875× | noise |
| split_part | 1.2 µs | 995 ns | 0.829× | noise |
| repeat | 967 ns | 842 ns | 0.869× | noise |
| stddev (10k rows) | 249 µs | 207 µs | 0.839× | noise |

## detail (per-op)

| case | side | iters | median | min | mean | stddev | 95% CI |
|---|---:|---:|---:|---:|---:|---:|---|
| md5 | A | 26315 | 1.68 µs | 1.65 µs | 1.68 µs | 18 ns | [1.65 µs, 1.7 µs] |
| md5 | B | 26315 | 1.5 µs | 1.47 µs | 1.56 µs | 172 ns | [1.48 µs, 1.54 µs] |
| md5 | B/A | 26315 | 0.893× | 0.886× | 0.932× | 0.102× | [0.888×, 0.923×] |
| sha1 | A | 29761 | 1.61 µs | 1.6 µs | 1.62 µs | 22 ns | [1.61 µs, 1.63 µs] |
| sha1 | B | 29761 | 1.45 µs | 1.44 µs | 1.46 µs | 14 ns | [1.45 µs, 1.47 µs] |
| sha1 | B/A | 29761 | 0.9× | 0.88× | 0.9× | 0.00943× | [0.895×, 0.907×] |
| base64 dec | A | 43859 | 1.08 µs | 1.07 µs | 1.08 µs | 6 ns | [1.07 µs, 1.09 µs] |
| base64 dec | B | 43859 | 996 ns | 984 ns | 999 ns | 11 ns | [990 ns, 1.01 µs] |
| base64 dec | B/A | 43859 | 0.923× | 0.906× | 0.924× | 0.0109× | [0.909×, 0.935×] |
| soundex | A | 44642 | 1.06 µs | 1.04 µs | 1.06 µs | 13 ns | [1.06 µs, 1.08 µs] |
| soundex | B | 44642 | 977 ns | 966 ns | 976 ns | 6 ns | [968 ns, 980 ns] |
| soundex | B/A | 44642 | 0.923× | 0.899× | 0.918× | 0.015× | [0.9×, 0.931×] |
| caverphone | A | 34246 | 1.39 µs | 1.36 µs | 1.38 µs | 11 ns | [1.38 µs, 1.4 µs] |
| caverphone | B | 34246 | 1.21 µs | 1.2 µs | 1.21 µs | 7 ns | [1.2 µs, 1.22 µs] |
| caverphone | B/A | 34246 | 0.875× | 0.864× | 0.876× | 0.00764× | [0.871×, 0.88×] |
| split_part | A | 39682 | 1.2 µs | 1.17 µs | 1.2 µs | 14 ns | [1.18 µs, 1.21 µs] |
| split_part | B | 39682 | 995 ns | 977 ns | 996 ns | 11 ns | [985 ns, 1.01 µs] |
| split_part | B/A | 39682 | 0.829× | 0.812× | 0.831× | 0.0116× | [0.825×, 0.844×] |
| repeat | A | 49999 | 967 ns | 949 ns | 969 ns | 13 ns | [957 ns, 978 ns] |
| repeat | B | 49999 | 842 ns | 834 ns | 846 ns | 13 ns | [836 ns, 857 ns] |
| repeat | B/A | 49999 | 0.869× | 0.86× | 0.873× | 0.0135× | [0.862×, 0.881×] |
| stddev (10k rows) | A | 201 | 249 µs | 243 µs | 249 µs | 2.42 µs | [246 µs, 251 µs] |
| stddev (10k rows) | B | 201 | 207 µs | 206 µs | 208 µs | 1.74 µs | [207 µs, 210 µs] |
| stddev (10k rows) | B/A | 201 | 0.839× | 0.825× | 0.837× | 0.00703× | [0.831×, 0.84×] |
