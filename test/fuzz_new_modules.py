"""新規モジュール群を攻撃するファザー.

対象モジュール:
    bson_codec : json_to_bson / bson_to_json
    bencode    : bencode_encode / bencode_decode
    ser_fmt    : json_to_cbor / cbor_to_json / json_to_msgpack / msgpack_to_json
    text_segment: grapheme_* / word_* / sentence_*
    catalog    : sx_find / sx_count_functions / sqlite_functions(?) 仮想テーブル
    comp_vfs   : 圧縮 DB ファイルのバイト列を破壊して comp VFS で開く

Rust 側のパニックは sqlite3.OperationalError('unwinding panic') として現れるので、
プロセスを落とさずに捕捉し、入力と一緒に記録する。

使い方:
    python test\\fuzz_new_modules.py <sqlite_everything.dll> [rounds]

環境変数:
    FUZZ_SEED  乱数シード。カンマ/空白区切りで複数指定すると
               rounds を各シードへ分割して個別に集計する（既定 12345）。
"""
import os
import random
import re
import sqlite3
import struct
import sys
import tempfile
import zlib

# ---------------------------------------------------------------------------
# 設定
# ---------------------------------------------------------------------------

DLL = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
    os.environ.get("CARGO_TARGET_DIR", "target"), "release", "sqlite_everything.dll"
)
ROUNDS = int(sys.argv[2]) if len(sys.argv) > 2 else 2000
DEFAULT_SEED = 12345

# 通常の ASCII に加えて、結合文字・ゼロ幅・双方向制御・代理対・絵文字・
# 全角・NUL など、セグメンテーション実装を壊しやすい文字を混ぜる。
UNICODE_ALPHABET = (
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
    " \t\r\n.,;:!?'\"-_/\\[]{}()<>|@#$%^&*+=~`"
    "あいうえお漢字日本語アイウエオ"
    "éàüßΩλЖひ"
    "\u0300\u0301\u0302\u0308\u3099\u309a"  # 結合文字
    "\u200b\u200c\u200d\u2060\ufeff"          # ゼロ幅・BOM
    "\u202a\u202b\u202c\u202d\u202e\u2066\u2067\u2068\u2069"  # 双方向制御
    "\u1100\u1161\u11a8"                      # ハングル字母
    "🚀🇯🇵👍🏽"                              # 絵文字 (有効な UTF-8)
    "\uff21\uff10\uff5e\u3000"                # 全角
    "\u0000\u0001\u0007\u001b\u007f"          # 制御文字
)

JSON_SEEDS = [
    "{}", "[]", "null", "true", "false", "0", "-1", "42", "1.5",
    '{"a":1}', '{"a":{"b":[1,2,3]}}', '{"a":[1,"two",3.5,null,true,false,[],{}]}',
    '"日本語"', '"emoji 🚀"', '{"名前":"山田太郎","都市":"東京都"}',
    '{"$oid":"507f1f77bcf86cd799439011"}',
    '{"$date":"2020-01-02T03:04:05.678Z"}',
    '{"$binary":{"base64":"AQID","subType":"04"}}',
    '{"$numberDecimal":"123.456"}',
    '{"$regularExpression":{"pattern":"^a.*z$","options":"im"}}',
    '{"$timestamp":{"t":1700000000,"i":7}}',
    '{"s":"quote:\\" backslash:\\\\ tab:\\t newline:\\n"}',
    '{"s":"a\\u0000b"}',
    '{"a":1,"b":[2,3],"c":{"d":"e"}}',
    "[[[[1]]]]",
    "-9223372036854775808",
    "9223372036854775807",
    "1e300",
    "-0.0",
    # 壊れた JSON
    "", "{", "}", "[1,]", "nul", "tru", "1 2", '"unterminated',
    '{"a":}', '{"a":01}', '{"a":"\\q"}', '{"a":"\\ud800"}',
    '{"a":1} trailing',
]

TEXT_SEEDS = [
    "", "abc", "かきくけこ", "か\u3099", "が", "👨\u200d👩\u200d👧\u200d👦",
    "👍🏽", "🇯🇵", "🇯🇵🇺🇸", "\r\n", "a\u0301", "e\u0301\u0302",
    "\u0301", "\u200d", "\u1100\u1161", "❤\ufe0f", "a|b",
    "Hello, world!", "don't stop", "a\tb\nc", "3.14 and 42",
    "e-mail: a@b.com", "日本語", "こんにちは、世界！",
    "Hello. World! Are you ok?", "こんにちは。さようなら。",
    "...", "Mr. Smith went home. He slept.",
    "\u0000\u0001", "\u202e\u202d", "x" * 64,
]

# バイナリデコーダの種。実行時にエンコーダからも有効な種を追加する。
BINARY_SEEDS = {
    "bson": [
        b"\x05\x00\x00\x00\x00",                 # 空ドキュメント
        b"\x10\x00\x00\x00\x10a\x00\x01\x00\x00\x00\x00",  # int32
    ],
    "bencode": [
        b"i0e", b"i-1e", b"0:", b"4:spam", b"le", b"de",
        b"li1ei2ei3ee", b"d1:ai2e1:bi1ee", b"9:\xe6\x97\xa5\xe6\x9c\xac\xe8\xaa\x9e",
        b"l" * 8 + b"e" * 8,
    ],
    "cbor": [
        bytes.fromhex("a26161016162820203"),
        bytes.fromhex("83010203"),
        bytes.fromhex("fb3ff199999999999a"),
        bytes.fromhex("6449455446"),
        bytes.fromhex("c11a514b67b0"),
    ],
    "msgpack": [
        bytes.fromhex("81a16101"),
        bytes.fromhex("920102"),
        bytes.fromhex("cb3ff8000000000000"),
        bytes.fromhex("c403010203"),
    ],
}

# (ラベル, SQL, 引数の種類) -> スカラー/テーブル値関数の呼び出し。
TEXT_CALLS = [
    ("grapheme_count", "select grapheme_count(?)", "text"),
    ("grapheme_list", "select grapheme_list(?)", "text"),
    ("grapheme_reverse", "select grapheme_reverse(?)", "text"),
    ("word_list", "select word_list(?)", "text"),
    ("word_count_unicode", "select word_count_unicode(?)", "text"),
    ("sentence_list", "select sentence_list(?)", "text"),
    ("sentence_count_unicode", "select sentence_count_unicode(?)", "text"),
    ("bencode_encode", "select bencode_encode(?)", "json"),
    ("json_to_bson", "select json_to_bson(?)", "json"),
    ("json_to_cbor", "select json_to_cbor(?)", "json"),
    ("json_to_msgpack", "select json_to_msgpack(?)", "json"),
    ("sx_find", "select sx_find(?)", "catalog"),
    ("sqlite_functions(?)", "select count(*) from sqlite_functions(?)", "catalog"),
    ("sqlite_functions where", "select count(*) from sqlite_functions where pattern = ?", "catalog"),
    ("sx_count_functions", "select sx_count_functions()", "noarg"),
]

BLOB_CALLS = [
    ("bson_to_json", "select bson_to_json(?)", "bson"),
    ("bencode_decode", "select bencode_decode(?)", "bencode"),
    ("cbor_to_json", "select cbor_to_json(?)", "cbor"),
    ("msgpack_to_json", "select msgpack_to_json(?)", "msgpack"),
]

CATALOG_SEEDS = [
    "%", "_", "%%", "_%", "sx_%", "json%", "%vtab%", "%_%",
    "zzz_no_such_function%", "no-match-at-all", "",
    "\\", "\\%", "a_b", "[abc]", "?",
]


# ---------------------------------------------------------------------------
# 入力生成
# ---------------------------------------------------------------------------

def unicode_hostile(rng, maxlen=64):
    length = rng.randrange(0, maxlen)
    return "".join(rng.choice(UNICODE_ALPHABET) for _ in range(length))


def deep_json(rng):
    depth = rng.choice([1, 2, 3, 8, 60, 127, 128, 129, 130, 500, 2000])
    if rng.random() < 0.5:
        return "[" * depth + "1" + "]" * depth
    return '{"a":' * depth + "1" + "}" * depth


def oversized_text(rng):
    size = rng.choice([1000, 8192, 65536, 1 << 20])
    unit = rng.choice(["a", "あ", "😀", "\u0301", "\u200d"])
    return unit * (size // max(1, len(unit)))


def mutate_text(rng, text):
    chars = list(text)
    for _ in range(rng.randrange(1, 5)):
        op = rng.randrange(6)
        if op == 0 and chars:  # 切り詰め
            del chars[rng.randrange(len(chars)):]
        elif op == 1:  # 挿入
            pos = rng.randrange(len(chars) + 1)
            chars[pos:pos] = [rng.choice(UNICODE_ALPHABET) for _ in range(rng.randrange(1, 6))]
        elif op == 2 and chars:  # 削除
            pos = rng.randrange(len(chars))
            del chars[pos:pos + rng.randrange(1, 6)]
        elif op == 3 and chars:  # 置換
            pos = rng.randrange(len(chars))
            chars[pos] = rng.choice(UNICODE_ALPHABET)
        elif op == 4:  # 複製
            chars += chars[: rng.randrange(len(chars) + 1)]
        else:  # 追記
            chars += list(unicode_hostile(rng, 16))
    return "".join(chars)


def hostile_text(rng):
    kind = rng.randrange(10)
    if kind == 0:
        seed = rng.choice(TEXT_SEEDS)
        return seed[: rng.randrange(len(seed) + 1)]
    if kind == 1:
        return mutate_text(rng, rng.choice(TEXT_SEEDS))
    if kind == 2:
        return unicode_hostile(rng, 128)
    if kind == 3:
        return rng.choice(UNICODE_ALPHABET) * rng.choice([0, 1, 2, 100, 1000])
    if kind == 4:
        return "".join(rng.choice(["\u0301", "\u200d", "\ufe0f", "\r\n", "\u3099"]) for _ in range(rng.randrange(0, 200)))
    if kind == 5:
        return deep_json(rng) if rng.random() < 0.5 else "[" * rng.choice([129, 500, 5000])
    if kind == 6:
        return oversized_text(rng)
    if kind == 7:
        return rng.choice(TEXT_SEEDS) + rng.choice(TEXT_SEEDS)
    if kind == 8:
        codepoints = []
        while len(codepoints) < rng.randrange(0, 80):
            point = rng.randrange(0, 0x110000)
            if 0xD800 <= point <= 0xDFFF:  # サロゲートは UTF-8 にできない
                continue
            codepoints.append(chr(point))
        return "".join(codepoints)
    return unicode_hostile(rng, 8) * rng.randrange(0, 40)


def hostile_json(rng):
    kind = rng.randrange(10)
    if kind == 0:
        return mutate_text(rng, rng.choice(JSON_SEEDS))
    if kind == 1:
        return deep_json(rng)
    if kind == 2:
        return oversized_text(rng)
    if kind == 3:
        return unicode_hostile(rng, 128)
    if kind == 4:
        return '"' + "".join(rng.choice(['\\u', '\\x', '"', '\\', 'a', '\u0000', '\u0301']) for _ in range(rng.randrange(0, 40)))
    if kind == 5:
        return "[" * rng.choice([128, 129, 1000, 10000])
    if kind == 6:
        return rng.choice(JSON_SEEDS) + rng.choice(JSON_SEEDS)
    if kind == 7:
        return '{"' + "a" * rng.choice([0, 1, 1000]) + '":' + rng.choice(JSON_SEEDS)
    if kind == 8:
        return '{"$' + rng.choice(["oid", "date", "binary", "numberDecimal", "regularExpression", "timestamp", "code"]) + '":' + rng.choice(JSON_SEEDS[6:])
    return "".join(rng.choice('{}[]",:0123456789abcdefnul true\\') for _ in range(rng.randrange(0, 100)))


def mutate_bytes(rng, data):
    buf = bytearray(data)
    for _ in range(rng.randrange(1, 5)):
        op = rng.randrange(8)
        if op == 0 and buf:  # 切り詰め
            del buf[rng.randrange(len(buf)):]
        elif op == 1 and buf:  # ビット反転
            pos = rng.randrange(len(buf))
            buf[pos] ^= 1 << rng.randrange(8)
        elif op == 2 and buf:  # 挿入
            pos = rng.randrange(len(buf))
            buf[pos:pos] = bytes(rng.randrange(256) for _ in range(rng.randrange(1, 8)))
        elif op == 3 and buf:  # 削除
            pos = rng.randrange(len(buf))
            del buf[pos:pos + rng.randrange(1, 8)]
        elif op == 4 and buf:  # バイト置換
            pos = rng.randrange(len(buf))
            buf[pos] = rng.randrange(256)
        elif op == 5:  # 追記
            buf += bytes(rng.randrange(256) for _ in range(rng.randrange(0, 32)))
        elif op == 6 and len(buf) >= 4:  # 長さフィールドを過大値へ
            pos = rng.randrange(0, min(len(buf) - 4, 32) + 1)
            struct.pack_into("<I", buf, pos, rng.choice([0, 0xFFFFFFFF, 0x7FFFFFFF, len(buf) + 1]))
        else:  # 別の種と混ぜる
            buf += bytes(rng.randrange(256) for _ in range(rng.randrange(0, 16)))
    return bytes(buf[: (1 << 20)])


def deep_binary(rng, kind):
    depth = rng.choice([1, 8, 127, 128, 129, 130, 500, 2000])
    if kind == "bson":
        payload = b"\x05\x00\x00\x00\x00"
        for _ in range(depth):
            element = rng.choice([b"\x03a\x00", b"\x04a\x00"])
            body = element + payload + b"\x00"
            payload = struct.pack("<i", len(body) + 4) + body
        return payload
    if kind == "bencode":
        if rng.random() < 0.5:
            return b"l" * depth + b"e" * depth
        return b"d1:a" * depth + b"i1e" + b"e" * depth
    if kind == "cbor":
        return b"\x81" * depth + b"\x01"
    return b"\x91" * depth + b"\x01"


def hostile_binary(rng, kind, seeds):
    choice = rng.randrange(10)
    if choice == 0:
        return mutate_bytes(rng, rng.choice(seeds))
    if choice == 1:
        return deep_binary(rng, kind)
    if choice == 2:
        return bytes(rng.randrange(256) for _ in range(rng.randrange(0, 64)))
    if choice == 3:  # 過大
        return bytes(rng.randrange(256) for _ in range(rng.choice([4096, 65536])))
    if choice == 4:  # 非 UTF-8
        return bytes([rng.choice([0x80, 0xC0, 0xE3, 0xF0, 0xFF])]) + bytes(rng.randrange(256) for _ in range(rng.randrange(0, 32)))
    if choice == 5:
        seed = rng.choice(seeds)
        return seed[: rng.randrange(len(seed) + 1)]
    if choice == 6:
        return rng.choice(seeds) + rng.choice(seeds)
    if choice == 7:
        base = rng.choice(seeds)
        return base + bytes(rng.randrange(256) for _ in range(rng.randrange(1, 16)))
    if choice == 8:
        return b"\x00" * rng.choice([1, 64, 4096])
    return mutate_bytes(rng, mutate_bytes(rng, rng.choice(seeds)))


# ---------------------------------------------------------------------------
# 実行
# ---------------------------------------------------------------------------

def is_panic(exc):
    message = str(exc).lower()
    return "unwinding panic" in message or "panicked" in message


def short(value, limit=80):
    if isinstance(value, (bytes, bytearray)):
        text = "bytes[" + str(len(value)) + "]=" + bytes(value[:limit // 2]).hex()
    else:
        text = "str[" + str(len(value)) + "]=" + ascii(value[:limit])
    return text if len(text) <= limit * 3 else text[: limit * 3] + "..."


def classify(con, sql, arg, has_arg):
    """1 回呼び出して (状態, メッセージ) を返す。状態は ok/rejected/panic。"""
    try:
        if has_arg:
            con.execute(sql, (arg,)).fetchall()
        else:
            con.execute(sql).fetchall()
        return "ok", None
    except sqlite3.OperationalError as exc:  # Error より先に判定
        if is_panic(exc):
            return "panic", str(exc)
        return "rejected", str(exc)
    except sqlite3.Error as exc:
        return "rejected", "%s: %s" % (type(exc).__name__, exc)
    except Exception as exc:  # noqa: BLE001 - 型エラー等も「拒否」として数える
        return "rejected", "%s: %s" % (type(exc).__name__, exc)


def make_valid_seeds(con):
    """エンコーダに通して、デコーダ用の現実的なバイナリ種を増やす。"""
    for label, sql, kind in (
        ("bson", "select json_to_bson(?)", "bson"),
        ("bencode", "select bencode_encode(?)", "bencode"),
        ("cbor", "select json_to_cbor(?)", "cbor"),
        ("msgpack", "select json_to_msgpack(?)", "msgpack"),
    ):
        for text in JSON_SEEDS[:18]:
            try:
                row = con.execute(sql, (text,)).fetchone()
            except sqlite3.Error:
                continue
            if row and isinstance(row[0], bytes):
                BINARY_SEEDS[kind].append(row[0])


def vfs_uri(path):
    return "file:" + os.path.abspath(path).replace("\\", "/") + "?vfs=comp"


def make_vfs_template(con, tmpdir):
    """comp VFS で小さな DB を作り、その生バイト列を返す。"""
    path = os.path.join(tmpdir, "template.db")
    handle = sqlite3.connect(vfs_uri(path), uri=True, timeout=10)
    try:
        handle.execute("create table t(id integer primary key, s text, b blob)")
        rows = [(i, "行-%04d " % i + "abcdefghij" * (i % 8), bytes(range(i % 64))) for i in range(400)]
        handle.executemany("insert into t values (?,?,?)", rows)
        handle.commit()
    finally:
        handle.close()
    with open(path, "rb") as stream:
        return stream.read()


def fuzz_vfs_round(rng, template, tmpdir):
    """テンプレートを破壊した DB を comp VFS で開き、状態を返す。"""
    data = mutate_bytes(rng, template)
    path = os.path.join(tmpdir, "fuzz.db")
    with open(path, "wb") as stream:
        stream.write(data)
    handle = None
    try:
        handle = sqlite3.connect(vfs_uri(path), uri=True, timeout=3)
        handle.execute("select count(*) from sqlite_master").fetchall()
        handle.execute("pragma integrity_check(1)").fetchall()
        return "ok", None
    except sqlite3.OperationalError as exc:
        if is_panic(exc):
            return "panic", str(exc)
        return "rejected", str(exc)
    except sqlite3.Error as exc:
        return "rejected", "%s: %s" % (type(exc).__name__, exc)
    except Exception as exc:  # noqa: BLE001
        return "rejected", "%s: %s" % (type(exc).__name__, exc)
    finally:
        if handle is not None:
            try:
                handle.close()
            except Exception:  # noqa: BLE001
                pass
        for suffix in ("", "-journal", "-wal", "-shm"):
            try:
                os.remove(path + suffix)
            except OSError:
                pass


def parse_seeds():
    raw = os.environ.get("FUZZ_SEED", str(DEFAULT_SEED))
    seeds = [int(part) for part in re.split(r"[,\s]+", raw.strip()) if part]
    return seeds or [DEFAULT_SEED]


def run_seed(seed, rounds, con, tmpdir, template):
    rng = random.Random(seed)
    stats = {"rounds": rounds, "ok": 0, "rejected": 0, "panics": 0}
    panics = []

    for round_index in range(rounds):
        roll = rng.random()
        if template is not None and roll < 0.12:
            # comp_vfs: 壊した DB ファイルを開く
            state, message = fuzz_vfs_round(rng, template, tmpdir)
            label = "comp_vfs(open)"
            arg = "mutated-db"
            has_arg = False
        elif roll < 0.58:
            label, sql, kind = rng.choice(TEXT_CALLS)
            has_arg = "?" in sql
            if kind == "noarg":
                arg = None
            elif kind == "text":
                arg = hostile_text(rng)
                if rng.random() < 0.05:  # 非 UTF-8 は BLOB として渡す
                    arg = bytes(rng.randrange(256) for _ in range(rng.randrange(0, 32)))
            elif kind == "catalog":
                arg = rng.choice(CATALOG_SEEDS) if rng.random() < 0.5 else hostile_text(rng)
            else:
                arg = hostile_json(rng)
                if rng.random() < 0.05:
                    arg = bytes(rng.randrange(256) for _ in range(rng.randrange(0, 32)))
            state, message = classify(con, sql, arg, has_arg)
        else:
            label, sql, kind = rng.choice(BLOB_CALLS)
            has_arg = True
            arg = hostile_binary(rng, kind, BINARY_SEEDS[kind])
            if rng.random() < 0.1:  # デコーダは TEXT も受け付ける
                arg = arg.decode("utf-8", "replace")
            state, message = classify(con, sql, arg, has_arg)

        stats[state] += 1
        if state == "panic":
            panics.append({
                "seed": seed,
                "round": round_index,
                "target": label,
                "arg": short(arg) if arg is not None else "(noarg)",
                "message": message,
            })
    return stats, panics


def main():
    if len(sys.argv) < 2 and not os.path.exists(DLL):
        print("使い方: python test\\fuzz_new_modules.py <sqlite_everything.dll> [rounds]")
        return 2
    if not os.path.exists(DLL):
        print("DLL が見つかりません: " + DLL)
        return 2

    con = sqlite3.connect(":memory:")
    con.enable_load_extension(True)
    con.load_extension(DLL)
    con.enable_load_extension(False)

    make_valid_seeds(con)

    seeds = parse_seeds()
    per_seed = [ROUNDS // len(seeds)] * len(seeds)
    for index in range(ROUNDS % len(seeds)):
        per_seed[index] += 1

    totals = {"rounds": 0, "ok": 0, "rejected": 0, "panics": 0}
    all_panics = []
    tmpdir = tempfile.mkdtemp(prefix="fuzz_new_modules_")
    template = None
    try:
        try:
            template = make_vfs_template(con, tmpdir)
        except sqlite3.Error as exc:
            print("comp VFS のテンプレート作成に失敗したため VFS ファズを省略: %s" % exc)

        for seed, rounds in zip(seeds, per_seed):
            stats, panics = run_seed(seed, rounds, con, tmpdir, template)
            print(
                "シード %d: rounds=%d ok=%d rejected=%d panics=%d"
                % (seed, stats["rounds"], stats["ok"], stats["rejected"], stats["panics"])
            )
            for key in totals:
                totals[key] += stats[key]
            all_panics.extend(panics)
    finally:
        con.close()
        import shutil
        shutil.rmtree(tmpdir, ignore_errors=True)

    print(
        "合計: rounds=%d ok=%d rejected=%d panics=%d"
        % (totals["rounds"], totals["ok"], totals["rejected"], totals["panics"])
    )
    for record in all_panics[:50]:
        print(
            "PANIC seed={seed} round={round} target={target} arg={arg} msg={message!r}".format(**record)
        )
    if len(all_panics) > 50:
        print("... 他 %d 件のパニック" % (len(all_panics) - 50))
    print("総パニック数: %d" % len(all_panics))
    return 1 if all_panics else 0


if __name__ == "__main__":
    sys.exit(main())
