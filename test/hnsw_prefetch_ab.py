"""HNSW 一括 INSERT のソフトウェアプリフェッチ A/B 計測。

同一の DLL を読み込んだまま、環境変数で探索ホットループの

  * ``HNSW_NO_PREFETCH``  … 設定されていれば先読みなし (距離 0)
  * ``HNSW_PREFETCH``     … 先読み距離 1 / 2

を切り替え、n = 40,000 行の一括 INSERT を交互 7 ラウンドで比較する。
設定は DLL 側で 1 回の探索ごとに読まれるので、プロセスを分けずに
同じ接続生成コスト・同じ行データで測れる。

結果: ahead 1 は 0.980x、ahead 2 は 1.017x (中央値比) で 1.3x の採用基準に
届かず、hnsw_index.rs 側のプリフェッチは撤回された。現在の DLL では
3 設定が同じコードを走るため差は出ないが、再計測用のハーネスとして残す。

出力は各設定の中央値と、先読みなしを基準にした高速化倍率
(中央値の比と、ラウンド毎の比の中央値の両方)。

使い方:
  python test/hnsw_prefetch_ab.py [path-to-sqlite_everything.dll] [--n N] [--rounds R]
"""
import os
import random
import sqlite3
import statistics
import struct
import sys
import time

DIM = 16
CONFIGS = (
    # (表示名, HNSW_NO_PREFETCH, HNSW_PREFETCH)
    ("off", "1", None),
    ("ahead1", None, "1"),
    ("ahead2", None, "2"),
)


def parse_args(argv):
    dll = None
    n = 40_000
    rounds = 7
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--n":
            i += 1
            n = int(argv[i])
        elif arg == "--rounds":
            i += 1
            rounds = int(argv[i])
        elif dll is None:
            dll = arg
        else:
            sys.exit(f"不明な引数: {arg}")
        i += 1
    if dll is None:
        dll = os.path.join(
            os.environ.get("CARGO_TARGET_DIR", "target"),
            "release",
            "sqlite_everything.dll",
        )
    return dll, n, rounds


def make_rows(n, seed=1):
    rng = random.Random(seed)
    return [
        (i, struct.pack(f"<{DIM}f", *[rng.uniform(-1.0, 1.0) for _ in range(DIM)]))
        for i in range(n)
    ]


def set_config(no_prefetch, prefetch):
    """環境変数を 1 設定に切り替える (None は未設定に戻す)。"""
    for name, value in (("HNSW_NO_PREFETCH", no_prefetch), ("HNSW_PREFETCH", prefetch)):
        if value is None:
            os.environ.pop(name, None)
        else:
            os.environ[name] = value


def measure(dll, rows):
    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)
    con.execute("create virtual table h using hnsw_index")
    t0 = time.perf_counter()
    con.executemany("insert into h(vec_id, embedding) values (?, ?)", rows)
    con.commit()
    dt = time.perf_counter() - t0
    con.close()
    return dt


def probe(dll, rows):
    """切り替えが効いていることの簡易確認: 各設定で小さく 1 回ずつ挿入する。

    既定では実行しない (measure の前に呼ぶとページキャッシュを温めてしまう)。
    ``python -c "..."`` 等から明示的に呼ぶためのフックとして残す。
    """
    for name, no_prefetch, prefetch in CONFIGS:
        set_config(no_prefetch, prefetch)
        print(f"probe {name:>6}: {measure(dll, rows[:2000]):.3f} s (n=2000)")


def main():
    dll, n, rounds = parse_args(sys.argv[1:])
    if not os.path.exists(dll):
        sys.exit(f"DLL が見つかりません: {dll}")
    print(f"DLL    : {dll}")
    print(f"n      : {n}  dim: {DIM}  rounds: {rounds}")
    print()

    rows = make_rows(n)
    samples = {name: [] for name, _, _ in CONFIGS}
    saved = {k: os.environ.get(k) for k in ("HNSW_NO_PREFETCH", "HNSW_PREFETCH")}
    try:
        for round_index in range(rounds):
            order = CONFIGS if round_index % 2 == 0 else CONFIGS[::-1]
            line = []
            for name, no_prefetch, prefetch in order:
                set_config(no_prefetch, prefetch)
                dt = measure(dll, rows)
                samples[name].append(dt)
                line.append(f"{name}={dt:.3f}s")
            print(f"round {round_index + 1}: " + "  ".join(line))
    finally:
        for name, value in saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value

    medians = {name: statistics.median(values) for name, values in samples.items()}
    print()
    print(f"{'config':>7} | {'median s':>9}")
    print("-" * 20)
    for name, _, _ in CONFIGS:
        print(f"{name:>7} | {medians[name]:>9.3f}")

    base = medians["off"]
    print()
    for name, _, _ in CONFIGS:
        if name == "off":
            continue
        paired = statistics.median(
            off / ahead for off, ahead in zip(samples["off"], samples[name])
        )
        print(
            f"speedup {name:>6}: 中央値比 {base / medians[name]:.3f}x"
            f"  ラウンド毎比の中央値 {paired:.3f}x"
        )


if __name__ == "__main__":
    main()
