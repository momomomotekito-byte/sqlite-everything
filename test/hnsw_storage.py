"""hnsw_index のストレージ/永続化まわりの回帰テスト。

仮想テーブル `hnsw_index` は 1 ノード 1 行の `{name}_nodes`、有向リンクの
`{name}_edges`、メタ情報の `{name}_meta` という 3 つの通常テーブルに
グラフを永続化する。ここではファイル DB を使い、次の 7 シナリオを検証する:

1. 複数の hnsw_index テーブルが共存し、片方の変更が他方に影響しない
2. 再接続後にノード数・KNN 結果・次元が復元される
3. 旧固定名 (hnsw_nodes 等) からの移行
4. 2 コネクション間の可視性 (PRAGMA data_version によるキャッシュ無効化)
5. トランザクションのロールバックで行・KNN が元に戻る
6. DROP TABLE でシャドウテーブルが残らない
7. 削除 -> 同一 id の再挿入で旧リンクが残らない

使い方:
  python test/hnsw_storage.py [path-to-sqlite_everything.dll]
"""
import os
import sqlite3
import struct
import sys
import tempfile
import traceback

DIM = 4
DEFAULT_DLL = os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else DEFAULT_DLL
if not os.path.exists(DLL):
    sys.exit(f"DLL が見つかりません: {DLL}")


# --------------------------------------------------------------------------
# ヘルパー
# --------------------------------------------------------------------------
def blob(values):
    """f32 のリストを little-endian の BLOB にする。"""
    return struct.pack(f"<{len(values)}f", *values)


def qtext(values):
    """MATCH 引数用の数値リスト文字列。"""
    return "[" + ",".join(f"{float(v):.6f}" for v in values) + "]"


def connect(path):
    """ファイル DB を開き、この拡張をロードする。"""
    con = sqlite3.connect(path)
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)
    return con


def insert(con, table, rows):
    """(vec_id, vector) の列を挿入する。"""
    con.executemany(
        f"insert into {table}(vec_id, embedding) values (?, ?)",
        [(vec_id, blob(vec)) for vec_id, vec in rows],
    )


def ids(con, table):
    return [r[0] for r in con.execute(f"select vec_id from {table} order by vec_id")]


def count(con, table):
    return con.execute(f"select count(*) from {table}").fetchone()[0]


def knn(con, table, query, k=5):
    """KNN の vec_id を近い順に返す。"""
    rows = con.execute(
        f"select vec_id from {table} "
        f"where embedding match ? order by distance limit ?",
        (qtext(query), k),
    ).fetchall()
    return [r[0] for r in rows]


def table_names(con):
    return {
        r[0]
        for r in con.execute("select name from sqlite_master where type = 'table'")
    }


def edges_touching(con, table, node_id):
    return con.execute(
        f"select count(*) from {table}_edges where src = ? or dst = ?",
        (node_id, node_id),
    ).fetchone()[0]


# --------------------------------------------------------------------------
# シナリオ 1: 複数の hnsw_index テーブルが共存する
# --------------------------------------------------------------------------
def scenario_multi_table(path):
    con = connect(path)
    try:
        con.execute("create virtual table h1 using hnsw_index")
        con.execute("create virtual table h2 using hnsw_index")
        insert(con, "h1", [
            (1, [0.0, 0.0, 0.0, 0.0]),
            (2, [10.0, 0.0, 0.0, 0.0]),
            (3, [20.0, 0.0, 0.0, 0.0]),
        ])
        insert(con, "h2", [
            (101, [0.0, 1.0, 0.0, 0.0]),
            (102, [10.0, 1.0, 0.0, 0.0]),
        ])
        con.commit()

        names = table_names(con)
        for expected in ("h1_nodes", "h1_edges", "h1_meta",
                         "h2_nodes", "h2_edges", "h2_meta"):
            assert expected in names, f"シャドウテーブル {expected} が無い: {sorted(names)}"

        assert ids(con, "h1") == [1, 2, 3]
        assert ids(con, "h2") == [101, 102]

        # h1 の削除・追加が h2 に漏れないこと。
        con.execute("delete from h1 where vec_id = 2")
        insert(con, "h1", [(4, [30.0, 0.0, 0.0, 0.0])])
        insert(con, "h2", [(103, [20.0, 1.0, 0.0, 0.0])])
        con.commit()

        assert ids(con, "h1") == [1, 3, 4], ids(con, "h1")
        assert ids(con, "h2") == [101, 102, 103], ids(con, "h2")
        assert count(con, "h1_nodes") == 3
        assert count(con, "h2_nodes") == 3
        assert con.execute("select count(*) from h1_edges where src = 2 or dst = 2").fetchone()[0] == 0

        # KNN も互いの空間に混ざらないこと。
        assert knn(con, "h1", [31.0, 0.0, 0.0, 0.0], 1) == [4]
        assert knn(con, "h2", [21.0, 1.0, 0.0, 0.0], 1) == [103]
        return "h1(4行)/h2(3行) が独立、シャドウ h1_*/h2_* を確認"
    finally:
        con.close()


# --------------------------------------------------------------------------
# シナリオ 2: 再接続後の永続化
# --------------------------------------------------------------------------
def scenario_reopen(path):
    rows = [(i, [float(i), float(i % 3), 1.0, -1.0]) for i in range(8)]
    query = [3.4, 0.2, 1.0, -1.0]

    con = connect(path)
    try:
        con.execute("create virtual table h using hnsw_index")
        insert(con, "h", rows)
        con.commit()
        before_ids = ids(con, "h")
        before_knn = knn(con, "h", query, 4)
        before_dims = [r[0] for r in con.execute("select dim from h order by vec_id")]
        meta_dim = con.execute("select value from h_meta where key = 'dim'").fetchone()[0]
    finally:
        con.close()

    con = connect(path)
    try:
        after_ids = ids(con, "h")
        after_knn = knn(con, "h", query, 4)
        after_dims = [r[0] for r in con.execute("select dim from h order by vec_id")]
        meta_dim2 = con.execute("select value from h_meta where key = 'dim'").fetchone()[0]
        assert after_ids == before_ids, (before_ids, after_ids)
        assert after_knn == before_knn, (before_knn, after_knn)
        assert after_dims == before_dims == [DIM] * len(rows), (before_dims, after_dims)
        assert meta_dim == meta_dim2 == str(DIM), (meta_dim, meta_dim2)
        return f"再オープン後 {len(after_ids)} 行・KNN {after_knn}・dim {DIM} を復元"
    finally:
        con.close()


# --------------------------------------------------------------------------
# シナリオ 3: 旧固定名 (hnsw_nodes 等) からの移行
# --------------------------------------------------------------------------
def scenario_legacy_migration(path):
    rows = [(i, [float(i), 0.5, -0.5]) for i in range(1, 5)]
    con = connect(path)
    try:
        con.execute("create virtual table h using hnsw_index")
        insert(con, "h", rows)
        con.commit()
    finally:
        con.close()

    # 接続を閉じた状態で、素の sqlite3 を使って旧固定名へリネームする。
    raw = sqlite3.connect(path)
    try:
        for suffix in ("nodes", "edges", "meta"):
            raw.execute(f"alter table h_{suffix} rename to hnsw_{suffix}")
        raw.commit()
        raw_names = {
            r[0]
            for r in raw.execute("select name from sqlite_master where type = 'table'")
        }
        assert {"hnsw_nodes", "hnsw_edges", "hnsw_meta"} <= raw_names, sorted(raw_names)
        assert not ({"h_nodes", "h_edges", "h_meta"} & raw_names), sorted(raw_names)
    finally:
        raw.close()

    # 拡張をロードして再オープンすると xConnect が旧名を h_* に戻す。
    # 一部の SQLite (macOS) は prepare 中のスキーマ変更を拒否するので、その
    # 場合は旧名のまま透過的に読み書きする（どちらでもデータは失われない）。
    con = connect(path)
    try:
        # xConnect (遅延接続) を起こしてから移行結果を確認する。
        assert count(con, "h") == len(rows)
        names = table_names(con)
        migrated = {"h_nodes", "h_edges", "h_meta"} <= names
        in_place = {"hnsw_nodes", "hnsw_edges", "hnsw_meta"} <= names
        assert migrated or in_place, sorted(names)
        assert migrated != in_place, sorted(names)
        assert [r[0] for r in con.execute("select dim from h order by vec_id")] == [3] * len(rows)
        assert knn(con, "h", [3.0, 0.5, -0.5], 1) == [3]
        if migrated:
            return "hnsw_nodes/edges/meta -> h_nodes/edges/meta、4 行と dim=3 を移行"
        return "hnsw_nodes/edges/meta を in-place で継続使用、4 行と dim=3 を保持"
    finally:
        con.close()


# --------------------------------------------------------------------------
# シナリオ 4: 2 コネクション (data_version によるキャッシュ無効化)
# --------------------------------------------------------------------------
def scenario_two_connections(path):
    query = [100.0, 100.0, 100.0, 100.0]
    a = connect(path)
    b = connect(path)
    try:
        a.execute("create virtual table h using hnsw_index")
        insert(a, "h", [(i, [float(i), 0.0, 0.0, 0.0]) for i in range(5)])
        a.commit()

        # A の KNN で A 側のグラフキャッシュを埋める。
        first = knn(a, "h", query, 1)
        assert first == [4], first

        # B がクエリ位置そのものに新ノードを入れてコミットする。
        insert(b, "h", [(99, query)])
        b.commit()

        # A は data_version の変化でキャッシュを捨て、新ノードを見る。
        after = knn(a, "h", query, 1)
        assert after == [99], after
        assert count(a, "h") == 6
        return f"A の KNN: {first} -> {after} (B の挿入を反映)"
    finally:
        a.close()
        b.close()


# --------------------------------------------------------------------------
# シナリオ 5: トランザクションのロールバック
# --------------------------------------------------------------------------
def scenario_rollback(path):
    rows = [(i, [float(i), float((i * 7) % 5), 2.0, 0.0]) for i in range(20)]
    query = [7.3, 1.0, 2.0, 0.0]
    con = connect(path)
    try:
        con.execute("create virtual table h using hnsw_index")
        insert(con, "h", rows)
        con.commit()
        before_ids = ids(con, "h")
        before_knn = knn(con, "h", query, 5)
        before_edges = count(con, "h_edges")

        con.execute("begin")
        for vec_id in before_ids:
            con.execute("delete from h where vec_id = ?", (vec_id,))
        assert count(con, "h") == 0
        assert ids(con, "h") == []
        con.rollback()

        after_ids = ids(con, "h")
        after_knn = knn(con, "h", query, 5)
        after_edges = count(con, "h_edges")
        assert after_ids == before_ids, (before_ids, after_ids)
        assert after_knn == before_knn, (before_knn, after_knn)
        assert after_edges == before_edges, (before_edges, after_edges)
        return f"20 行削除を rollback 後、行・KNN・エッジ {after_edges} 本が復元"
    finally:
        con.close()


# --------------------------------------------------------------------------
# シナリオ 6: DROP TABLE でシャドウが残らない
# --------------------------------------------------------------------------
def scenario_drop_table(path):
    con = connect(path)
    try:
        con.execute("create virtual table h1 using hnsw_index")
        con.execute("create virtual table h2 using hnsw_index")
        insert(con, "h1", [(1, [1.0, 0.0]), (2, [2.0, 0.0])])
        insert(con, "h2", [(1, [0.0, 1.0])])
        con.commit()
        names = table_names(con)
        assert {"h1_nodes", "h1_edges", "h1_meta"} <= names

        con.execute("drop table h1")
        con.commit()
        names = table_names(con)
        leftovers = {"h1_nodes", "h1_edges", "h1_meta"} & names
        assert not leftovers, sorted(leftovers)
        # 他の hnsw_index テーブルのシャドウは残り、まだ使えること。
        assert {"h2_nodes", "h2_edges", "h2_meta"} <= names, sorted(names)
        assert ids(con, "h2") == [1]
        return "h1 のシャドウ 3 つが消え、h2 は残って使用可能"
    finally:
        con.close()


# --------------------------------------------------------------------------
# シナリオ 7: 削除 -> 同一 id の再挿入で旧リンクが残らない
# --------------------------------------------------------------------------
def scenario_delete_reinsert(path):
    target = 5
    # クラスタ A に 0..29、クラスタ B に 30..39。target は A に置く。
    rows = []
    for i in range(30):
        rows.append((i, [0.1 * i, 0.0, 0.0, 0.0]))
    for i in range(30, 40):
        rows.append((i, [500.0 + i, 0.0, 0.0, 0.0]))
    con = connect(path)
    try:
        con.execute("create virtual table h using hnsw_index")
        insert(con, "h", rows)
        con.commit()

        old_rev = {
            (r[0], r[1])
            for r in con.execute(
                "select src, level from h_edges where dst = ?", (target,)
            )
        }

        # 削除してコミット: target に触れるエッジは 1 本も残らない。
        con.execute("delete from h where vec_id = ?", (target,))
        con.commit()
        assert edges_touching(con, "h", target) == 0

        # 同一 id を全く別の位置 (クラスタ B 付近) で再挿入する。
        insert(con, "h", [(target, [530.0, 0.0, 0.0, 0.0])])
        con.commit()

        node_ids = set(ids(con, "h"))
        assert len(node_ids) == 40
        new_rev = [
            (r[0], r[1])
            for r in con.execute(
                "select src, level from h_edges where dst = ?", (target,)
            )
        ]
        # 逆リンクの参照先は実在ノードでなければならない (宙ぶらりん禁止)。
        assert all(src in node_ids for src, _ in new_rev), new_rev
        # N=40 は次数上限に収まる規模なので、リンクは双方向のまま。
        # 旧挿入の片方向リンクが残っていれば、ここで引っかかる。
        for src, level in new_rev:
            reciprocal = con.execute(
                "select count(*) from h_edges where src = ? and level = ? and dst = ?",
                (target, level, src),
            ).fetchone()[0]
            assert reciprocal == 1, f"逆リンク欠落: src={src} level={level}"

        fwd = con.execute("select count(*) from h_edges where src = ?", (target,)).fetchone()[0]
        rev = len(new_rev)
        assert fwd == rev, f"src={fwd} と dst={rev} が非対称"

        # 新しい位置のクエリで target が最近傍になること。
        assert knn(con, "h", [530.0, 0.0, 0.0, 0.0], 1) == [target]
        return (
            f"削除後エッジ 0 本、再挿入後は双方向 {rev} 本 "
            f"(旧逆リンク {len(old_rev)} 本を引き継がず)"
        )
    finally:
        con.close()


# --------------------------------------------------------------------------
# 実行
# --------------------------------------------------------------------------
SCENARIOS = [
    ("1. 複数テーブル共存", scenario_multi_table),
    ("2. 再接続の永続化", scenario_reopen),
    ("3. 旧固定名からの移行", scenario_legacy_migration),
    ("4. 2 コネクション可視性", scenario_two_connections),
    ("5. トランザクション rollback", scenario_rollback),
    ("6. DROP TABLE の後始末", scenario_drop_table),
    ("7. 削除->同一 id 再挿入", scenario_delete_reinsert),
]


def main():
    results = []
    with tempfile.TemporaryDirectory() as tmp:
        for index, (name, func) in enumerate(SCENARIOS):
            db_path = os.path.join(tmp, f"scenario_{index}.db")
            try:
                detail = func(db_path)
                results.append((name, True, detail))
            except Exception as exc:  # noqa: BLE001 - 1 件の失敗で全体を続行
                results.append((name, False, f"{type(exc).__name__}: {exc}"))
                traceback.print_exc()

    name_width = max(len(r[0]) for r in results) + 2
    print()
    print(f"{'シナリオ'.ljust(name_width)} | 結果 | 詳細")
    print("-" * (name_width + 7) + "+------+" + "-" * 40)
    failures = 0
    for name, ok, detail in results:
        status = "PASS" if ok else "FAIL"
        if not ok:
            failures += 1
        print(f"{name.ljust(name_width)} | {status} | {detail}")
    print()
    print(f"合計 {len(results)} 件: PASS {len(results) - failures} / FAIL {failures}")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
