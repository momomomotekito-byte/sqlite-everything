#!/usr/bin/env python3
"""仮想テーブル (vtab) を総当りでファズする。

対象:
  hnsw_index, vec_index, col_store (書き込み可)
  csv_each, csv_file, sqlite_functions (読み取り専用 / eponymous)
  + ランダムな DDL/DML スクリプト (一時テーブル fzt)

使い方:
  python test/fuzz_vtabs.py <path-to-sqlite_everything.dll> [seed]

環境変数:
  FUZZ_SEED   乱数シード (argv の seed が優先)
  FUZZ_ROUNDS ラウンド数 (既定 3000)
  FUZZ_VERBOSE=1 で各ラウンドの SQL も表示

出力:
  シードごとの rounds / ok / rejected / panics / invariant_violations の集計と、
  不変条件違反があれば再現 SQL・パラメータ・再現コマンド。

終了コード: パニックまたは不変条件違反があれば 1。

不変条件 (毎ラウンド検査):
  * 文は「成功」か「sqlite3.Error」のどちらかである (その他の例外は違反)
  * プロセスがクラッシュしない (Rust パニックは
    sqlite3.OperationalError('unwinding panic') として捕捉し記録)
  * SELECT はコミット済みデータを変更しない
  * 失敗した書き込み文はデータを変更しない
  * 明示トランザクションの ROLLBACK でコミット済みスナップショットが戻る
  * コミット済みデータは再接続後も残る (ファイル DB)
  * PRAGMA integrity_check が毎回 'ok'
  * 読み取り専用 vtab はソースファイルを書き換えない
"""
import hashlib
import json
import os
import random
import sqlite3
import struct
import sys
import tempfile
import traceback

PANIC_MARKER = "unwinding panic"
I64_MIN = -(2 ** 63)
I64_MAX = 2 ** 63 - 1
DEFAULT_ROUNDS = 3000

DLL = None


# ---------------------------------------------------------------------------
# 入口
# ---------------------------------------------------------------------------
def load_extension(con, dll):
    con.enable_load_extension(True)
    con.load_extension(dll)
    con.enable_load_extension(False)


def connect(path, dll):
    con = sqlite3.connect(path, isolation_level=None, timeout=10.0)
    load_extension(con, dll)
    return con


def quote_ident(name):
    return '"' + name.replace('"', '""') + '"'


def quote_text(value):
    return "'" + value.replace("'", "''") + "'"


def truncate(text, limit=500):
    text = str(text)
    if len(text) <= limit:
        return text
    return text[:limit] + f"... <{len(text) - limit} 文字省略>"


def file_digest(path):
    try:
        with open(path, "rb") as handle:
            return hashlib.sha256(handle.read()).hexdigest()
    except OSError:
        return None


# ---------------------------------------------------------------------------
# 値生成
# ---------------------------------------------------------------------------
TEXTS = [
    "", "a", "0", "-1", "x|y", "a|b|c", "'", '"', "\\", "\x00", "\n", "\r\n",
    "  ", "%", "_", "%%", "sx_%", "日本", "🙂", "9223372036854775808",
    "nan", "inf", "-inf", "NULL", "rowid",
]
INT_EDGES = [
    I64_MIN, I64_MIN + 1, -2, -1, 0, 1, 2, 127, 128, 2 ** 31 - 1, 2 ** 31,
    2 ** 32, 2 ** 53, I64_MAX - 1, I64_MAX,
]
FLOATS = [0.0, -0.0, 1.5, -2.5, float("inf"), float("-inf"), float("nan"), 1e308]


def rand_int(rng):
    if rng.random() < 0.6:
        return rng.choice(INT_EDGES)
    return rng.randint(I64_MIN, I64_MAX)


def rand_id(rng):
    if rng.random() < 0.7:
        return rng.randint(0, 40)
    return rand_int(rng)


def rand_text(rng):
    roll = rng.random()
    if roll < 0.45:
        return rng.choice(TEXTS)
    if roll < 0.70:
        alphabet = "ab|,\n\r\"'\x00 01日本語🙂"
        return "".join(rng.choice(alphabet) for _ in range(rng.randint(0, 40)))
    if roll < 0.85:
        return "z" * rng.choice([100, 1000, 10000])
    return "column_%d" % rng.randint(0, 10 ** 6)


def rand_blob(rng, huge=True):
    roll = rng.random()
    if roll < 0.4:
        return rng.choice([b"", b"\x00", b"\x00\x00\x00\x00", b"\xff" * 4])
    if roll < 0.7:
        return bytes(rng.randrange(256) for _ in range(rng.randint(0, 64)))
    size = rng.choice([1024, 4096, 65536]) if huge else rng.randint(0, 64)
    return bytes(rng.randrange(256) for _ in range(size))


def f32_blob(rng, count):
    values = []
    for _ in range(count):
        roll = rng.random()
        if roll < 0.5:
            values.append(rng.choice([0.0, -0.0, 1.0, -1.0]))
        elif roll < 0.7:
            values.append(rng.choice([float("nan"), float("inf"), float("-inf")]))
        elif roll < 0.85:
            values.append(rng.choice([1e38, -1e38, 1e-45]))
        else:
            values.append(rng.uniform(-100.0, 100.0))
    return struct.pack(f"<{count}f", *values)


def rand_scalar(rng):
    roll = rng.random()
    if roll < 0.28:
        return rand_int(rng)
    if roll < 0.48:
        return rand_text(rng)
    if roll < 0.58:
        return None
    if roll < 0.68:
        return rng.choice(FLOATS)
    if roll < 0.85:
        return rand_blob(rng, huge=False)
    return rng.choice([b"", b"\x00", b"\x00\x00\x00\x00", "1", 1])


def rand_limit(rng):
    return rng.choice([0, 1, 2, 5, 10, 100, 1000, I64_MAX, -1, -100, rand_int(rng)])


def rand_embedding(rng, dim):
    roll = rng.random()
    if dim is not None and roll < 0.8:
        count = dim
    elif roll < 0.9:
        count = rng.choice([0, 1, 2, 3, 4, 8, 16, 64, 257])
    else:
        count = rng.choice([1, 2, 8])
    return f32_blob(rng, count)


def rand_match_query(rng, dim):
    roll = rng.random()
    if roll < 0.35 and dim:
        nums = [rng.uniform(-10, 10) for _ in range(dim)]
        body = ",".join(repr(float(n)) for n in nums)
        return rng.choice([f"[{body}]", f"({body})", body, " " + body.replace(",", " ")])
    if roll < 0.5:
        return rng.choice(["", "[]", "[0]", "[1,2,3,4]", "abc", "1,,2", "nan,inf"])
    if roll < 0.65:
        return rand_text(rng)
    if roll < 0.8:
        return rng.choice(["[" + ",".join(["1e400"] * 8) + "]",
                            "[" + ",".join(["nan"] * 4) + "]",
                            "[" + ",".join(["-inf"] * 4) + "]"])
    return f32_blob(rng, rng.choice([0, 1, 2, 4]))


# ---------------------------------------------------------------------------
# ケース (vtab ごと)
# ---------------------------------------------------------------------------
class Case:
    name = "base"
    writable = False

    def __init__(self, fuzzer):
        self.f = fuzzer
        self.path = os.path.join(fuzzer.root, self.name + ".db")
        self.con = fuzzer.connect(self.path)
        self.dim = None
        self.rows = 0
        self.setup()
        self.committed = self.snapshot()

    # --- フック ---------------------------------------------------------
    def setup(self):
        pass

    def snapshot(self, con=None):
        return None

    def post_success(self, kind):
        pass

    def final_verify(self):
        return []

    def close(self):
        try:
            self.con.close()
        except sqlite3.Error:
            pass

    # --- 生成 -----------------------------------------------------------
    def gen(self, rng):
        if self.writable and rng.random() < 0.12:
            return ("txn", None, None)
        if self.writable and rng.random() < 0.05:
            return ("cursor", None, None)
        return self.gen_simple(rng)

    def gen_simple(self, rng):
        raise NotImplementedError

    # --- 共通ヘルパ -----------------------------------------------------
    def maybe_drain(self, rng):
        """行数が増えすぎたら DELETE を強制する。"""
        if self.rows > 400 and rng.random() < 0.5:
            return rng.choice([
                "DELETE FROM t",
                "DELETE FROM t WHERE rowid % 2 = 0",
                "DELETE FROM t WHERE vec_id % 3 != 0",
            ])
        return None


class HnswCase(Case):
    name = "hnsw_index"
    writable = True

    def setup(self):
        self.con.execute("CREATE VIRTUAL TABLE t USING hnsw_index")

    def snapshot(self, con=None):
        con = con or self.con
        rows = con.execute(
            "SELECT vec_id, dim, hex(embedding) FROM t ORDER BY vec_id"
        ).fetchall()
        self.rows = len(rows)
        return tuple(rows)

    def post_success(self, kind):
        try:
            row = self.con.execute("SELECT dim FROM t LIMIT 1").fetchone()
            self.dim = row[0] if row else None
        except sqlite3.Error:
            self.dim = None

    def gen_simple(self, rng):
        drain = self.maybe_drain(rng)
        if drain:
            return ("dml", drain, ())
        roll = rng.random()
        if roll < 0.40:
            conflict = rng.choice(["", " OR REPLACE", " OR IGNORE", " OR FAIL",
                                   " OR ABORT", " OR ROLLBACK"])
            shape = rng.random()
            if shape < 0.55:
                return ("dml",
                        f"INSERT{conflict} INTO t(vec_id, embedding) VALUES (?, ?)",
                        (rand_scalar(rng), rand_embedding(rng, self.dim)))
            if shape < 0.7:
                return ("dml",
                        f"INSERT{conflict} INTO t(rowid, embedding) VALUES (?, ?)",
                        (rand_scalar(rng), rand_embedding(rng, self.dim)))
            if shape < 0.85:
                return ("dml", f"INSERT{conflict} INTO t(vec_id) VALUES (?)",
                        (rand_scalar(rng),))
            return ("dml",
                    f"INSERT{conflict} INTO t(vec_id, embedding, dim) VALUES (?, ?, ?)",
                    (rand_scalar(rng), rand_embedding(rng, self.dim), rand_scalar(rng)))
        if roll < 0.60:
            shape = rng.random()
            if shape < 0.5:
                return ("dml", "UPDATE t SET embedding = ? WHERE vec_id = ?",
                        (rand_embedding(rng, self.dim), rand_scalar(rng)))
            if shape < 0.7:
                return ("dml", "UPDATE t SET vec_id = ? WHERE vec_id = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            if shape < 0.85:
                return ("dml", "UPDATE t SET dim = ? WHERE vec_id = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            return ("dml", "UPDATE t SET embedding = ? WHERE rowid BETWEEN ? AND ?",
                    (rand_embedding(rng, self.dim), rand_id(rng), rand_id(rng)))
        if roll < 0.72:
            shape = rng.random()
            if shape < 0.5:
                return ("dml", "DELETE FROM t WHERE vec_id = ?", (rand_scalar(rng),))
            if shape < 0.7:
                return ("dml", "DELETE FROM t WHERE rowid IN (?, ?, ?)",
                        (rand_id(rng), rand_id(rng), rand_id(rng)))
            return ("dml", "DELETE FROM t", ())
        # SELECT
        shape = rng.random()
        if shape < 0.25:
            return ("select", "SELECT * FROM t LIMIT ? OFFSET ?",
                    (rand_limit(rng), rand_limit(rng)))
        if shape < 0.45:
            return ("select",
                    "SELECT vec_id, dim, distance FROM t ORDER BY vec_id DESC LIMIT ?",
                    (rand_limit(rng),))
        if shape < 0.65:
            return ("select",
                    "SELECT vec_id, distance FROM t WHERE embedding MATCH ? "
                    "ORDER BY distance LIMIT ?",
                    (rand_match_query(rng, self.dim), rand_limit(rng)))
        if shape < 0.78:
            return ("select",
                    "SELECT count(*), min(dim), max(dim), sum(distance) FROM t", ())
        if shape < 0.9:
            return ("select", "SELECT * FROM t WHERE vec_id = ?", (rand_scalar(rng),))
        return ("select",
                "SELECT * FROM t WHERE vec_id > ? AND vec_id < ? ORDER BY vec_id LIMIT ?",
                (rand_id(rng), rand_id(rng), rand_limit(rng)))


class VecCase(Case):
    name = "vec_index"
    writable = True

    def setup(self):
        self.con.execute("CREATE VIRTUAL TABLE t USING vec_index")

    def snapshot(self, con=None):
        con = con or self.con
        rows = con.execute(
            "SELECT vec_id, dim, hex(embedding) FROM t ORDER BY vec_id"
        ).fetchall()
        self.rows = len(rows)
        return tuple(rows)

    def post_success(self, kind):
        try:
            row = self.con.execute("SELECT dim FROM t LIMIT 1").fetchone()
            self.dim = row[0] if row else None
        except sqlite3.Error:
            self.dim = None

    def gen_simple(self, rng):
        drain = self.maybe_drain(rng)
        if drain:
            return ("dml", drain, ())
        roll = rng.random()
        if roll < 0.40:
            conflict = rng.choice(["", " OR REPLACE", " OR IGNORE", " OR FAIL"])
            shape = rng.random()
            if shape < 0.6:
                return ("dml",
                        f"INSERT{conflict} INTO t(vec_id, embedding) VALUES (?, ?)",
                        (rand_scalar(rng), rand_embedding(rng, self.dim)))
            if shape < 0.8:
                return ("dml", f"INSERT{conflict} INTO t(rowid, embedding) VALUES (?, ?)",
                        (rand_scalar(rng), rand_embedding(rng, self.dim)))
            return ("dml", f"INSERT{conflict} INTO t(vec_id) VALUES (?)",
                    (rand_scalar(rng),))
        if roll < 0.60:
            shape = rng.random()
            if shape < 0.5:
                return ("dml", "UPDATE t SET embedding = ? WHERE vec_id = ?",
                        (rand_embedding(rng, self.dim), rand_scalar(rng)))
            if shape < 0.7:
                return ("dml", "UPDATE t SET vec_id = ? WHERE vec_id = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            if shape < 0.85:
                return ("dml", "UPDATE t SET dim = ? WHERE vec_id = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            return ("dml", "UPDATE t SET embedding = ? WHERE rowid BETWEEN ? AND ?",
                    (rand_embedding(rng, self.dim), rand_id(rng), rand_id(rng)))
        if roll < 0.72:
            shape = rng.random()
            if shape < 0.5:
                return ("dml", "DELETE FROM t WHERE vec_id = ?", (rand_scalar(rng),))
            if shape < 0.7:
                return ("dml", "DELETE FROM t WHERE rowid IN (?, ?, ?)",
                        (rand_id(rng), rand_id(rng), rand_id(rng)))
            return ("dml", "DELETE FROM t", ())
        shape = rng.random()
        if shape < 0.25:
            return ("select", "SELECT * FROM t LIMIT ? OFFSET ?",
                    (rand_limit(rng), rand_limit(rng)))
        if shape < 0.5:
            return ("select", "SELECT vec_id, dim FROM t ORDER BY dim, vec_id LIMIT ?",
                    (rand_limit(rng),))
        if shape < 0.65:
            return ("select", "SELECT count(*), min(dim), max(dim) FROM t", ())
        if shape < 0.8:
            return ("select", "SELECT * FROM t WHERE vec_id = ?", (rand_scalar(rng),))
        return ("select",
                "SELECT * FROM t WHERE rowid > ? AND rowid < ? ORDER BY rowid LIMIT ?",
                (rand_id(rng), rand_id(rng), rand_limit(rng)))


class ColStoreCase(Case):
    name = "col_store"
    writable = True

    def setup(self):
        self.con.execute("CREATE VIRTUAL TABLE t USING col_store")

    def snapshot(self, con=None):
        con = con or self.con
        rows = con.execute("SELECT rowid, quote(cols) FROM t ORDER BY rowid").fetchall()
        self.rows = len(rows)
        return tuple(rows)

    def gen_simple(self, rng):
        drain = self.maybe_drain(rng)
        if drain:
            return ("dml", drain, ())
        roll = rng.random()
        if roll < 0.42:
            shape = rng.random()
            if shape < 0.6:
                return ("dml", "INSERT INTO t(rowid, cols) VALUES (?, ?)",
                        (rand_scalar(rng), rand_scalar(rng)))
            if shape < 0.8:
                return ("dml", "INSERT INTO t(cols) VALUES (?)", (rand_scalar(rng),))
            return ("dml", "INSERT OR REPLACE INTO t(rowid, cols) VALUES (?, ?)",
                    (rand_scalar(rng), rand_scalar(rng)))
        if roll < 0.62:
            shape = rng.random()
            if shape < 0.6:
                return ("dml", "UPDATE t SET cols = ? WHERE rowid = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            if shape < 0.8:
                return ("dml", "UPDATE t SET rowid = ? WHERE rowid = ?",
                        (rand_scalar(rng), rand_scalar(rng)))
            return ("dml", "UPDATE t SET cols = ? WHERE rowid BETWEEN ? AND ?",
                    (rand_scalar(rng), rand_id(rng), rand_id(rng)))
        if roll < 0.74:
            shape = rng.random()
            if shape < 0.6:
                return ("dml", "DELETE FROM t WHERE rowid = ?", (rand_scalar(rng),))
            if shape < 0.8:
                return ("dml", "DELETE FROM t WHERE rowid IN (?, ?)",
                        (rand_id(rng), rand_id(rng)))
            return ("dml", "DELETE FROM t", ())
        shape = rng.random()
        if shape < 0.3:
            return ("select", "SELECT * FROM t LIMIT ? OFFSET ?",
                    (rand_limit(rng), rand_limit(rng)))
        if shape < 0.55:
            return ("select", "SELECT rowid, length(cols) FROM t ORDER BY rowid DESC LIMIT ?",
                    (rand_limit(rng),))
        if shape < 0.75:
            return ("select", "SELECT cols FROM t WHERE rowid = ?", (rand_scalar(rng),))
        return ("select", "SELECT count(*), sum(length(cols)) FROM t", ())


class CsvEachCase(Case):
    name = "csv_each"

    def setup(self):
        self.con.execute("CREATE TABLE keep(k, v)")
        self.con.execute("INSERT INTO keep VALUES (1, 'x')")
        self.committed = self.snapshot()

    def snapshot(self, con=None):
        con = con or self.con
        return tuple(con.execute("SELECT k, v FROM keep ORDER BY k").fetchall())

    def rand_csv(self, rng):
        roll = rng.random()
        if roll < 0.55:
            rows = rng.randint(0, 6)
            cols = rng.randint(1, 5)
            lines = []
            for _ in range(rows):
                fields = []
                for _ in range(cols):
                    field = rng.choice([
                        "a", "", "1", "x y", "日本", "|", "%%", "_",
                        "q" * rng.choice([0, 1, 100]),
                    ])
                    if rng.random() < 0.25:
                        field = '"' + field.replace('"', '""') + '"'
                    fields.append(field)
                lines.append(",".join(fields))
            sep = rng.choice(["\n", "\r\n", "\n\n"])
            return sep.join(lines)
        if roll < 0.75:
            return rng.choice([
                "", '"', 'a"b,c', '"unterminated', 'a,b\n"x\ny",z',
                "a,b\r\n1,2\r\n", ",\n,", "\x00,\x00",
            ])
        if roll < 0.9:
            return rand_text(rng)
        return ",".join(["field"] * 2000)

    def gen_simple(self, rng):
        text = self.rand_csv(rng)
        roll = rng.random()
        if roll < 0.55:
            shape = rng.random()
            if shape < 0.35:
                return ("select",
                        "SELECT row_no, col_no, value FROM csv_each(?) LIMIT ? OFFSET ?",
                        (text, rand_limit(rng), rand_limit(rng)))
            if shape < 0.6:
                return ("select",
                        "SELECT count(*), max(row_no), max(col_no), sum(length(value)) "
                        "FROM csv_each(?)", (text,))
            if shape < 0.8:
                return ("select",
                        "SELECT * FROM csv_each(?) WHERE row_no = ? ORDER BY col_no DESC",
                        (text, rand_id(rng)))
            return ("select", "SELECT value FROM csv_each(?) ORDER BY value LIMIT ?",
                    (text, rand_limit(rng)))
        if roll < 0.7:
            return ("select", "SELECT * FROM csv_each(?)", (rng.choice([None, 1, 1.5, b"a,b"]),))
        if roll < 0.85:
            return ("select", "SELECT row_no, col_no FROM csv_each(?) LIMIT 3", ("a,b,c",))
        # 読み取り専用なので書き込みは拒否されるはず
        return ("dml", "INSERT INTO csv_each(row_no, col_no, value) VALUES (?, ?, ?)",
                (rand_scalar(rng), rand_scalar(rng), rand_scalar(rng)))


class CsvFileCase(Case):
    name = "csv_file"

    def setup(self):
        self.good = os.path.join(self.f.root, "good.csv")
        with open(self.good, "w", encoding="utf-8", newline="") as handle:
            handle.write("name,age\nAlice,30\nBob,25\n")
        self.weird = os.path.join(self.f.root, "weird.csv")
        with open(self.weird, "w", encoding="utf-8", newline="") as handle:
            handle.write('"a|b","c\\d",plain\n1,2,3\n"x\ny",2,3\n')
        self.ragged = os.path.join(self.f.root, "ragged.csv")
        with open(self.ragged, "w", encoding="utf-8", newline="") as handle:
            handle.write("a,b\n1\n2,3,4\n")
        self.empty = os.path.join(self.f.root, "empty.csv")
        with open(self.empty, "w", encoding="utf-8") as handle:
            handle.write("")
        self.digests = {
            path: file_digest(path)
            for path in (self.good, self.weird, self.ragged, self.empty)
        }
        self.con.execute(
            f"CREATE VIRTUAL TABLE t USING csv_file({quote_text(self.good)})"
        )
        self.columns = [row[1] for row in self.con.execute("PRAGMA table_info(t)")]

    def snapshot(self, con=None):
        return None

    def final_verify(self):
        problems = []
        for path, digest in self.digests.items():
            if file_digest(path) != digest:
                problems.append(("csv_file_source_modified", path))
        return problems

    def gen_simple(self, rng):
        column = quote_ident(rng.choice(self.columns)) if self.columns else "rowid"
        roll = rng.random()
        if roll < 0.5:
            shape = rng.random()
            if shape < 0.3:
                return ("select", "SELECT * FROM t LIMIT ? OFFSET ?",
                        (rand_limit(rng), rand_limit(rng)))
            if shape < 0.5:
                return ("select", f"SELECT * FROM t WHERE rowid = ?", (rand_id(rng),))
            if shape < 0.7:
                return ("select", f"SELECT {column} FROM t ORDER BY rowid DESC LIMIT ?",
                        (rand_limit(rng),))
            if shape < 0.85:
                return ("select", "SELECT count(*) FROM t", ())
            return ("select", "SELECT * FROM t WHERE rowid > ? AND rowid < ?",
                    (rand_id(rng), rand_id(rng)))
        if roll < 0.75:
            # 動的 DDL: 一時 csv_file を作って捨てる
            target = rng.choice([self.good, self.weird, self.ragged, self.empty,
                                 "", "no_such_file.csv", self.f.root])
            name = "fz%d" % rng.randint(0, 2)
            return ("script", [
                (f"DROP TABLE IF EXISTS {name}", ()),
                (f"CREATE VIRTUAL TABLE {name} USING csv_file({quote_text(target)})", ()),
                (f"SELECT * FROM {name} LIMIT 3", ()),
                (f"SELECT count(*) FROM {name}", ()),
                (f"DROP TABLE IF EXISTS {name}", ()),
            ], None)
        # 読み取り専用への書き込み
        shape = rng.random()
        if shape < 0.4:
            return ("dml", "INSERT INTO t DEFAULT VALUES", ())
        if shape < 0.7:
            return ("dml", f"UPDATE t SET {column} = ? WHERE rowid = ?",
                    (rand_scalar(rng), rand_id(rng)))
        return ("dml", "DELETE FROM t WHERE rowid = ?", (rand_id(rng),))


class SqliteFunctionsCase(Case):
    name = "sqlite_functions"

    def setup(self):
        self.con.execute("CREATE TABLE keep(k, v)")
        self.con.execute("INSERT INTO keep VALUES (1, 'x')")
        self.committed = self.snapshot()

    def snapshot(self, con=None):
        con = con or self.con
        return tuple(con.execute("SELECT k, v FROM keep ORDER BY k").fetchall())

    def gen_simple(self, rng):
        roll = rng.random()
        if roll < 0.55:
            shape = rng.random()
            if shape < 0.25:
                return ("select", "SELECT * FROM sqlite_functions LIMIT ? OFFSET ?",
                        (rand_limit(rng), rand_limit(rng)))
            if shape < 0.5:
                return ("select", "SELECT * FROM sqlite_functions(?) LIMIT ?",
                        (rand_text(rng), rand_limit(rng)))
            if shape < 0.75:
                return ("select",
                        "SELECT name, narg, type FROM sqlite_functions WHERE pattern = ? "
                        "ORDER BY name DESC LIMIT ?", (rand_text(rng), rand_limit(rng)))
            return ("select",
                    "SELECT count(*), count(DISTINCT name) FROM sqlite_functions(?)",
                    (rng.choice(["sx_%", "%", "_", "", "json%", "zzz%"]),))
        if roll < 0.7:
            return ("select", "SELECT * FROM sqlite_functions(?)",
                    (rng.choice([None, 1, 1.5, b"sx", "%%"]),))
        if roll < 0.85:
            return ("select", "SELECT name FROM sqlite_functions ORDER BY narg LIMIT 5", ())
        return ("dml", "INSERT INTO sqlite_functions(name, narg, type) VALUES (?, ?, ?)",
                (rand_scalar(rng), rand_scalar(rng), rand_scalar(rng)))


class DdlCase(Case):
    name = "ddl"

    def setup(self):
        self.csv_path = os.path.join(self.f.root, "ddl.csv")
        with open(self.csv_path, "w", encoding="utf-8", newline="") as handle:
            handle.write("a,b\n1,2\n")
        self.digest = file_digest(self.csv_path)

    def snapshot(self, con=None):
        return None

    def final_verify(self):
        if file_digest(self.csv_path) != self.digest:
            return [("ddl_csv_source_modified", self.csv_path)]
        return []

    def module_args(self, rng, module):
        if module == "csv_file":
            roll = rng.random()
            if roll < 0.4:
                return "(" + quote_text(self.csv_path) + ")"
            if roll < 0.6:
                return "('')"
            if roll < 0.8:
                return "('no_such_file.csv')"
            return "(NULL)"
        if module in ("hnsw_index", "vec_index", "col_store"):
            return rng.choice(["", "(1)", "('x')", "(1,2,3)", "(NULL)"])
        return rng.choice(["", "(1)", "('a')"])

    def gen_simple(self, rng):
        module = rng.choice(["hnsw_index", "vec_index", "col_store",
                             "csv_file", "csv_each", "sqlite_functions"])
        args = self.module_args(rng, module)
        stmts = [
            ("DROP TABLE IF EXISTS fzt", ()),
            (f"CREATE VIRTUAL TABLE fzt USING {module}{args}", ()),
        ]
        if module in ("hnsw_index", "vec_index"):
            stmts.append(("INSERT INTO fzt(vec_id, embedding) VALUES (?, ?)",
                          (rand_id(rng), f32_blob(rng, rng.choice([0, 1, 2, 4, 8])))))
            stmts.append(("SELECT vec_id, dim FROM fzt LIMIT 5", ()))
        elif module == "col_store":
            stmts.append(("INSERT INTO fzt(rowid, cols) VALUES (?, ?)",
                          (rand_id(rng), rand_text(rng))))
            stmts.append(("SELECT * FROM fzt LIMIT 5", ()))
        else:
            stmts.append(("SELECT * FROM fzt LIMIT 5", ()))
            stmts.append(("INSERT INTO fzt DEFAULT VALUES", ()))
        stmts.append(("DROP TABLE IF EXISTS fzt", ()))
        return ("script", stmts, None)


# ---------------------------------------------------------------------------
# 実行本体
# ---------------------------------------------------------------------------
class Fuzzer:
    def __init__(self, dll, seed, rounds, verbose=False):
        self.dll = dll
        self.seed = seed
        self.rounds = rounds
        self.verbose = verbose
        self.root = tempfile.mkdtemp(prefix="fuzz_vtabs_")
        self.cases = []
        self.stats = {}
        self.panics = []
        self.violations = []
        self.executed = 0
        for factory in (HnswCase, VecCase, ColStoreCase, CsvEachCase,
                        CsvFileCase, SqliteFunctionsCase, DdlCase):
            case = factory(self)
            self.cases.append(case)
            self.stats[case.name] = {
                "rounds": 0, "ok": 0, "rejected": 0, "panics": 0, "violations": 0,
            }

    def connect(self, path):
        return connect(path, self.dll)

    # --- 記録 -----------------------------------------------------------
    def record_panic(self, case, sql, params, exc):
        self.stats[case.name]["panics"] += 1
        entry = {
            "case": case.name, "kind": "panic", "sql": sql,
            "params": self.params_repr(params), "error": repr(exc),
        }
        self.panics.append(entry)
        self.violations.append(entry)

    def record_violation(self, case, kind, sql, params, detail):
        self.stats[case.name]["violations"] += 1
        self.violations.append({
            "case": case.name, "kind": kind, "sql": sql,
            "params": self.params_repr(params), "detail": detail,
        })

    @staticmethod
    def params_repr(params):
        if params is None:
            return "None"
        return truncate(repr(tuple(params)), 800)

    # --- 1 文の実行 -----------------------------------------------------
    def exec_statement(self, case, kind, sql, params, check_data=True):
        st = self.stats[case.name]
        st["rounds"] += 1
        self.executed += 1
        before = case.snapshot() if (check_data and case.writable) else None
        try:
            cursor = case.con.execute(sql, params)
            result = cursor.fetchall()
        except sqlite3.Error as exc:
            if PANIC_MARKER in str(exc):
                self.record_panic(case, sql, params, exc)
            else:
                st["rejected"] += 1
            if check_data and case.writable:
                after = case.snapshot()
                if after != before:
                    self.record_violation(
                        case, "error_mutated", sql, params,
                        f"失敗した文がデータを変更: {truncate(before)} -> {truncate(after)}",
                    )
            return ("panic" if PANIC_MARKER in str(exc) else "rejected", None)
        except Exception as exc:  # noqa: BLE001 - 想定外の例外は違反
            self.record_violation(case, "unexpected_exception", sql, params,
                                  f"{type(exc).__name__}: {exc}")
            return ("violation", None)

        st["ok"] += 1
        if check_data and case.writable:
            after = case.snapshot()
            if kind == "select":
                if after != before:
                    self.record_violation(
                        case, "select_mutated", sql, params,
                        f"SELECT がデータを変更: {truncate(before)} -> {truncate(after)}",
                    )
            else:
                case.committed = after
                case.post_success(kind)
        return ("ok", result)

    def check_integrity(self, case, sql, params):
        try:
            rows = case.con.execute("PRAGMA integrity_check").fetchall()
        except sqlite3.Error as exc:
            if PANIC_MARKER in str(exc):
                self.record_panic(case, "PRAGMA integrity_check", (), exc)
            else:
                self.record_violation(case, "integrity_check_error", sql, params,
                                      f"integrity_check が失敗: {exc}")
            return
        except Exception as exc:  # noqa: BLE001
            self.record_violation(case, "integrity_check_exception", sql, params,
                                  f"{type(exc).__name__}: {exc}")
            return
        if rows != [("ok",)]:
            self.record_violation(case, "integrity_check_failed", sql, params,
                                  truncate(rows, 500))

    # --- トランザクション ----------------------------------------------
    def run_transaction(self, case, rng):
        st = self.stats[case.name]
        st["rounds"] += 1
        self.executed += 1
        before = case.snapshot()
        try:
            case.con.execute("BEGIN")
        except sqlite3.Error as exc:
            st["rejected"] += 1
            if PANIC_MARKER in str(exc):
                self.record_panic(case, "BEGIN", (), exc)
            return
        for _ in range(rng.randint(1, 5)):
            kind, sql, params = case.gen_simple(rng)
            if kind != "dml" and kind != "select":
                continue
            self.exec_statement(case, kind, sql, params, check_data=False)
        commit = rng.random() < 0.5
        try:
            if case.con.in_transaction:
                case.con.execute("COMMIT" if commit else "ROLLBACK")
            else:
                # 文のエラーで SQLite が自動ロールバックした
                commit = False
        except sqlite3.Error as exc:
            if PANIC_MARKER in str(exc):
                self.record_panic(case, "COMMIT/ROLLBACK", (), exc)
            try:
                case.con.execute("ROLLBACK")
            except sqlite3.Error:
                pass
            commit = False
        after = case.snapshot()
        if commit:
            case.committed = after
            case.post_success("txn")
        elif after != before:
            self.record_violation(
                case, "rollback_lost_data", "BEGIN ... " + ("ROLLBACK",)[0],
                (), f"ROLLBACK 後にスナップショットが不一致: {truncate(before)} -> {truncate(after)}",
            )
        self.check_integrity(case, "BEGIN...ROLLBACK/COMMIT", ())

    # --- カーソルを開いたまま書き込み -----------------------------------
    def run_cursor_write(self, case, rng):
        st = self.stats[case.name]
        st["rounds"] += 1
        self.executed += 1
        before = case.snapshot()
        cursor = case.con.cursor()
        try:
            try:
                cursor.execute("SELECT * FROM t LIMIT 20")
                cursor.fetchmany(rng.randint(1, 5))
            except sqlite3.Error as exc:
                st["rejected"] += 1
                if PANIC_MARKER in str(exc):
                    self.record_panic(case, "SELECT * FROM t LIMIT 20", (), exc)
                return
            kind, sql, params = case.gen_simple(rng)
            outcome, _ = self.exec_statement(case, kind, sql, params, check_data=True)
            try:
                cursor.fetchmany(10)
                cursor.fetchall()
            except sqlite3.Error as exc:
                if PANIC_MARKER in str(exc):
                    self.record_panic(case, "open cursor fetch after write", (), exc)
                else:
                    st["rejected"] += 1
        finally:
            try:
                cursor.close()
            except sqlite3.Error:
                pass
        self.check_integrity(case, "cursor-open write", ())

    # --- 1 ラウンド ------------------------------------------------------
    def run_round(self, rng):
        case = rng.choice(self.cases)
        kind, sql, params = case.gen(rng)
        if self.verbose:
            print(f"[{self.executed}] {case.name}: {sql} {self.params_repr(params)}")
        if kind == "txn":
            self.run_transaction(case, rng)
        elif kind == "cursor":
            self.run_cursor_write(case, rng)
        elif kind == "script":
            for sub_sql, sub_params in sql:
                self.exec_statement(case, "ddl", sub_sql, sub_params, check_data=False)
            self.check_integrity(case, "ddl script", ())
        else:
            self.exec_statement(case, kind, sql, params)
            self.check_integrity(case, sql, params)

    # --- 終了時の耐久性チェック ----------------------------------------
    def final_checks(self):
        for case in self.cases:
            for kind, detail in case.final_verify():
                self.record_violation(case, kind, "(final)", (), detail)
            if not case.writable:
                continue
            try:
                con = self.connect(case.path)
            except sqlite3.Error as exc:
                self.record_violation(case, "reopen_failed", "(final)", (), repr(exc))
                continue
            try:
                saved = case.con
                case.con = con
                snap = case.snapshot()
                case.con = saved
            except sqlite3.Error as exc:
                self.record_violation(case, "reopen_read_failed", "(final)", (), repr(exc))
                continue
            finally:
                con.close()
            if snap != case.committed:
                self.record_violation(
                    case, "reopen_lost_data", "(final)", (),
                    f"再接続後のスナップショット不一致: {truncate(case.committed)} -> {truncate(snap)}",
                )

    def close(self):
        for case in self.cases:
            case.close()

    # --- メインループ ---------------------------------------------------
    def run(self):
        rng = random.Random(self.seed)
        try:
            for index in range(self.rounds):
                self.run_round(rng)
                if (index + 1) % 1000 == 0:
                    print(f"  ... {index + 1}/{self.rounds} ラウンド "
                          f"(ok={sum(s['ok'] for s in self.stats.values())}, "
                          f"rejected={sum(s['rejected'] for s in self.stats.values())}, "
                          f"panics={len(self.panics)}, "
                          f"violations={len(self.violations)})", flush=True)
            self.final_checks()
        finally:
            self.close()

    # --- レポート -------------------------------------------------------
    def report(self):
        totals = {key: sum(s[key] for s in self.stats.values())
                  for key in ("rounds", "ok", "rejected", "panics", "violations")}
        print()
        print(f"=== fuzz_vtabs 集計 (seed={self.seed}) ===")
        print(f"rounds={totals['rounds']} ok={totals['ok']} "
              f"rejected={totals['rejected']} panics={totals['panics']} "
              f"invariant_violations={len(self.violations)}")
        print()
        width = max(len(name) for name in self.stats) + 2
        print(f"{'vtab'.ljust(width)}| rounds | ok     | rejected | panics | violations")
        print("-" * (width + 1) + "+--------+--------+----------+--------+-----------")
        for name, st in self.stats.items():
            print(f"{name.ljust(width)}| {st['rounds']:6d} | {st['ok']:6d} | "
                  f"{st['rejected']:8d} | {st['panics']:6d} | {st['violations']:10d}")
        if self.violations:
            print()
            print(f"--- 違反 {len(self.violations)} 件 ---")
            for index, item in enumerate(self.violations, 1):
                print(f"[{index}] {item['case']} / {item['kind']}")
                print(f"    SQL   : {item['sql']}")
                print(f"    params: {item['params']}")
                if item.get("detail"):
                    print(f"    detail: {item['detail']}")
                if item.get("error"):
                    print(f"    error : {item['error']}")
            repro = os.path.join(tempfile.gettempdir(), f"fuzz_vtabs_repro_{self.seed}.jsonl")
            try:
                with open(repro, "w", encoding="utf-8") as handle:
                    for item in self.violations:
                        handle.write(json.dumps(item, ensure_ascii=False) + "\n")
                print()
                print(f"違反の詳細を書き出しました: {repro}")
            except OSError:
                pass
            print()
            print("再現: FUZZ_SEED=%d python test/fuzz_vtabs.py <DLL パス>" % self.seed)
        return 1 if (self.panics or self.violations) else 0


# ---------------------------------------------------------------------------
def main(argv):
    global DLL
    if len(argv) < 2:
        print(__doc__)
        return 2
    DLL = os.path.abspath(argv[1])
    if not os.path.exists(DLL):
        print(f"DLL が見つかりません: {DLL}")
        return 2
    seed_arg = argv[2] if len(argv) > 2 else os.environ.get("FUZZ_SEED")
    seed = int(seed_arg) if seed_arg is not None else random.SystemRandom().randrange(2 ** 31)
    rounds = int(os.environ.get("FUZZ_ROUNDS", DEFAULT_ROUNDS))
    verbose = os.environ.get("FUZZ_VERBOSE") == "1"

    print(f"DLL   : {DLL}")
    print(f"seed  : {seed}  (FUZZ_SEED={seed} で再現)")
    print(f"rounds: {rounds}")
    fuzzer = Fuzzer(DLL, seed, rounds, verbose)
    try:
        fuzzer.run()
    except KeyboardInterrupt:
        print("\n中断されました", file=sys.stderr)
    finally:
        pass
    return fuzzer.report()


if __name__ == "__main__":
    sys.exit(main(sys.argv))
