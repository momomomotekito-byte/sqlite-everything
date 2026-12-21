"""sqlite-everything の JSON 関数群の統合テスト。

Usage:
  python test/test_json.py [path-to-sqlite_everything.dll]

検証対象: json_get, json_has, json_type_of, json_format, json_keys,
json_values, json_array_len, json_set_path, json_remove_path, json_merge,
json_flatten、および SQLite 組み込みの json_extract / json_each との併用。

期待値は Python の json モジュールで独立に計算する（SQL の出力を期待値に
しない）。ロードした DLL に関数が登録されていない場合はそのアサーションを
skip し、最後に `passed: N, skipped: M, failed: K` を出力する。失敗が
1 件でもあれば exit 1。
"""
import json
import os
import sqlite3
import sys

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("SX_DLL", DEFAULT_DLL)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

passed = 0
skipped = 0
failed = []


# --- 実行・集計のヘルパー -----------------------------------------------------


def query(sql):
    """1 行 1 列のクエリを実行して値を返す。"""
    return con.execute(sql).fetchone()[0]


def has_function(name):
    """スカラー関数またはテーブル関数が DLL / SQLite に存在するか。"""
    try:
        rows = con.execute(
            "select count(*) from pragma_function_list where name = ?"
            " union all"
            " select count(*) from pragma_module_list where name = ?",
            (name, name),
        ).fetchall()
        return any(row[0] for row in rows)
    except sqlite3.OperationalError:
        # pragma が使えない古い SQLite では呼び出し時のエラーで判断する。
        return True


def lit(text):
    """SQL の文字列リテラルにする（シングルクォートを二重化）。"""
    return "'" + text.replace("'", "''") + "'"


def check_value(label, got, expected):
    """1 アサーションを判定して集計する。"""
    global passed
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))


def check(sql, expected, label, fn=None, parse=False):
    """SQL を実行して 1 アサーション。

    fn が未登録なら skip。parse=True なら結果を JSON として読み、
    Python オブジェクト同士で比較する（キー順や空白に依存しない）。
    """
    global skipped
    if fn and not has_function(fn):
        skipped += 1
        print(f"SKIP {label}: {fn} はこのビルドに登録されていません")
        return
    try:
        got = query(sql)
    except sqlite3.OperationalError as exc:
        msg = str(exc).lower()
        if "no such function" in msg or "no such table" in msg or "no such module" in msg:
            skipped += 1
            print(f"SKIP {label}: {exc}")
            return
        failed.append((label, expected, f"ERROR: {exc}"))
        return
    actual = json.loads(got) if parse and got is not None else got
    check_value(label, actual, expected)


# --- Python 側の参照実装（期待値を独立に計算する） ----------------------------

MISSING = object()


def path_tokens(path):
    """JSON Pointer またはドット記法をトークン列にする。"""
    if path == "":
        return []
    if path.startswith("/"):
        return [t.replace("~1", "/").replace("~0", "~") for t in path[1:].split("/")]
    return path.split(".")


def resolve(doc, path):
    """パスをたどって値を返す。存在しなければ MISSING。"""
    cur = doc
    for tok in path_tokens(path):
        if isinstance(cur, dict):
            if tok not in cur:
                return MISSING
            cur = cur[tok]
        elif isinstance(cur, list):
            if not (tok.isascii() and tok.isdigit()) or int(tok) >= len(cur):
                return MISSING
            cur = cur[int(tok)]
        else:
            return MISSING
    return cur


def compact(value):
    """コンパクトな JSON 表現（キーはソート順、非 ASCII はそのまま）。"""
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def plain(value):
    """文字列は生のまま、それ以外はコンパクトな JSON 表現。"""
    return value if isinstance(value, str) else compact(value)


def type_name(value):
    """JSON の型名。"""
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, str):
        return "string"
    if isinstance(value, list):
        return "array"
    return "object"


def parse_index(tok):
    """配列インデックスとして有効なら int、そうでなければ None。"""
    if not tok or not (tok.isascii() and tok.isdigit()):
        return None
    if len(tok) > 1 and tok.startswith("0"):
        return None
    return int(tok)


def is_index(tok):
    return tok == "-" or parse_index(tok) is not None


def set_ref(doc, path, raw):
    """json_set_path の参照実装。失敗時は None（NULL 相当）。"""
    try:
        value = json.loads(raw)
    except json.JSONDecodeError:
        value = raw
    toks = path_tokens(path)
    if not toks:
        return value

    def walk(cur, toks):
        tok, rest = toks[0], toks[1:]
        if not isinstance(cur, (dict, list)):
            cur = [] if is_index(tok) else {}
        if isinstance(cur, dict):
            if not rest:
                cur[tok] = value
            else:
                cur[tok] = walk(cur.get(tok), rest)
            return cur
        idx = len(cur) if tok == "-" else parse_index(tok)
        if idx is None or idx > len(cur):
            raise ValueError("範囲外のインデックス")
        if idx == len(cur):
            cur.append(None)
        if not rest:
            cur[idx] = value
        else:
            cur[idx] = walk(cur[idx], rest)
        return cur

    try:
        return walk(doc, toks)
    except ValueError:
        return None


def remove_ref(doc, path):
    """json_remove_path の参照実装。失敗時は None（NULL 相当）。"""
    toks = path_tokens(path)
    if not toks:
        return None

    def step(cur, tok):
        if isinstance(cur, dict):
            return cur.get(tok, MISSING)
        if isinstance(cur, list):
            idx = parse_index(tok)
            if idx is not None and idx < len(cur):
                return cur[idx]
        return MISSING

    cur = doc
    for tok in toks[:-1]:
        cur = step(cur, tok)
        if cur is MISSING:
            return doc  # 存在しないパスはドキュメントを変えない
    last = toks[-1]
    if isinstance(cur, dict):
        cur.pop(last, None)
    elif isinstance(cur, list):
        if last != "-":
            idx = parse_index(last)
            if idx is None:
                return None
            if idx < len(cur):
                del cur[idx]
    return doc


def merge_ref(a, b):
    """json_merge の参照実装（浅いマージ、右側優先）。"""
    if isinstance(a, dict) and isinstance(b, dict):
        return {**a, **b}
    return None


def flatten_ref(value, path=""):
    """json_flatten の参照実装。オブジェクトのキーはソート順で展開する。"""
    if isinstance(value, dict) and value:
        out = []
        for key in sorted(value):
            child = f"{path}.{key}" if path else key
            out.extend(flatten_ref(value[key], child))
        return out
    if isinstance(value, list) and value:
        out = []
        for i, child in enumerate(value):
            out.extend(flatten_ref(child, f"{path}[{i}]"))
        return out
    text = plain(value)
    return [f"{path}={text}" if path else text]


# --- テストデータ -------------------------------------------------------------

DOC = {
    "active": True,
    "count": 3,
    "label": "日本語テキスト",
    "meta": {"depth": [10, 20], "owner": "me"},
    "name": "sx",
    "note": None,
    "price": 1.5,
    "tags": ["a", "b", "c"],
}
DOC_TEXT = json.dumps(DOC, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
doc = lit(DOC_TEXT)


def fresh():
    """DOC のディープコピー（参照実装は破壊的に変更するため）。"""
    return json.loads(DOC_TEXT)


# --- json_get ----------------------------------------------------------------

check(
    f"select json_get({doc}, 'meta.depth.1')",
    plain(resolve(DOC, "meta.depth.1")),
    "json_get がドット記法で配列要素を返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, '/meta/owner')",
    plain(resolve(DOC, "/meta/owner")),
    "json_get が JSON Pointer 記法でメンバーを返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, 'tags')",
    plain(resolve(DOC, "tags")),
    "json_get は非文字列をコンパクト JSON で返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, 'note')",
    plain(resolve(DOC, "note")),
    "json_get は JSON null をテキスト null で返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, '')",
    plain(DOC),
    "json_get は空パスでドキュメント全体を返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, 'label')",
    resolve(DOC, "label"),
    "json_get は文字列をクォートなしで返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, 'missing')",
    None,
    "json_get は存在しないパスで NULL を返す",
    fn="json_get",
)
check(
    f"select json_get({doc}, 'meta.depth.9')",
    None,
    "json_get は範囲外インデックスで NULL を返す",
    fn="json_get",
)

# --- json_has ----------------------------------------------------------------

check(
    f"select json_has({doc}, 'meta.depth.0')",
    1,
    "json_has は存在するパスで 1",
    fn="json_has",
)
check(
    f"select json_has({doc}, 'meta.depth.5')",
    0,
    "json_has は存在しないパスで 0",
    fn="json_has",
)
check(
    f"select json_has({doc}, 'note')",
    1,
    "json_has は JSON null の値を存在扱いする",
    fn="json_has",
)
check(
    f"select json_has({lit('{bad')}, 'a')",
    None,
    "json_has は不正 JSON で NULL を返す",
    fn="json_has",
)

# --- json_type_of ------------------------------------------------------------

for path, what in [
    ("meta", "オブジェクト"),
    ("tags", "配列"),
    ("meta.owner", "文字列"),
    ("count", "数値"),
    ("active", "真偽値"),
    ("note", "null"),
]:
    check(
        f"select json_type_of({doc}, '{path}')",
        type_name(resolve(DOC, path)),
        f"json_type_of が {path} を{what}と報告する",
        fn="json_type_of",
    )
check(
    f"select json_type_of({doc}, 'nope')",
    None,
    "json_type_of は存在しないパスで NULL を返す",
    fn="json_type_of",
)

# --- json_format -------------------------------------------------------------

if has_function("json_format"):
    formatted = query(f"select json_format({doc})")
    check_value("json_format がドキュメントを保持する", json.loads(formatted), DOC)
    check_value("json_format が複数行で整形する", "\n" in formatted, True)
    check(
        f"select json_format({lit('{bad')})",
        None,
        "json_format は不正 JSON で NULL を返す",
    )
else:
    skipped += 3
    print("SKIP json_format の 3 件: json_format はこのビルドに登録されていません")

# --- json_keys ---------------------------------------------------------------

check(
    f"select json_keys({doc})",
    "|".join(sorted(DOC)),
    "json_keys がオブジェクトのキーを | で連結する",
    fn="json_keys",
)
check(
    "select json_keys('[7,8,9]')",
    "|".join(str(i) for i in range(3)),
    "json_keys が配列インデックスを列挙する",
    fn="json_keys",
)
check(
    "select json_keys('42')",
    None,
    "json_keys はスカラで NULL を返す",
    fn="json_keys",
)

# --- json_values -------------------------------------------------------------

check(
    f"select json_values({doc})",
    "|".join(plain(DOC[key]) for key in sorted(DOC)),
    "json_values がトップレベルの値を | で連結する",
    fn="json_values",
)
values_doc = json.loads('[true,[1,2]]')
check(
    "select json_values('[true,[1,2]]')",
    "|".join(plain(v) for v in values_doc),
    "json_values は文字列以外をコンパクト JSON にする",
    fn="json_values",
)
check(
    "select json_values('5')",
    plain(5),
    "json_values はスカラを 1 要素として返す",
    fn="json_values",
)

# --- json_array_len ----------------------------------------------------------

check(
    "select json_array_len('[7,8,9]')",
    len([7, 8, 9]),
    "json_array_len が配列の要素数を返す",
    fn="json_array_len",
)
check(
    f"select json_array_len({doc})",
    None,
    "json_array_len はオブジェクトで NULL を返す",
    fn="json_array_len",
)
check(
    "select json_array_len('[]')",
    0,
    "json_array_len は空配列で 0 を返す",
    fn="json_array_len",
)

# --- json_set_path -----------------------------------------------------------

check(
    f"select json_set_path({doc}, 'count', '9')",
    set_ref(fresh(), "count", "9"),
    "json_set_path が既存メンバーを置き換える",
    fn="json_set_path",
    parse=True,
)
check(
    f"select json_set_path({doc}, 'meta.owner', '\"you\"')",
    set_ref(fresh(), "meta.owner", '"you"'),
    "json_set_path が JSON 文字列値を解釈する",
    fn="json_set_path",
    parse=True,
)
check(
    f"select json_set_path({lit('{\"a\":1}')}, 'fresh.deep', '[1,2]')",
    set_ref({"a": 1}, "fresh.deep", "[1,2]"),
    "json_set_path が途中のコンテナを生成する",
    fn="json_set_path",
    parse=True,
)
check(
    f"select json_set_path({lit('[\"x\"]')}, '-', '\"y\"')",
    set_ref(["x"], "-", '"y"'),
    "json_set_path が - で配列末尾に追加する",
    fn="json_set_path",
    parse=True,
)
check(
    f"select json_set_path({lit('[\"x\"]')}, '5', '9')",
    None,
    "json_set_path は範囲外インデックスで NULL を返す",
    fn="json_set_path",
)

# --- json_remove_path --------------------------------------------------------

check(
    f"select json_remove_path({doc}, 'meta.owner')",
    remove_ref(fresh(), "meta.owner"),
    "json_remove_path がオブジェクトのメンバーを削除する",
    fn="json_remove_path",
    parse=True,
)
array_doc = [10, 20, 30]
check(
    f"select json_remove_path({lit(json.dumps(array_doc))}, '1')",
    remove_ref(list(array_doc), "1"),
    "json_remove_path が配列要素を削除する",
    fn="json_remove_path",
    parse=True,
)
check(
    f"select json_remove_path({lit('{\"a\":1}')}, 'zzz')",
    remove_ref({"a": 1}, "zzz"),
    "json_remove_path は存在しないパスでドキュメントを変えない",
    fn="json_remove_path",
    parse=True,
)
check(
    f"select json_remove_path({lit('[1,2]')}, 'x')",
    None,
    "json_remove_path は配列への非数値トークンで NULL を返す",
    fn="json_remove_path",
)

# --- json_merge --------------------------------------------------------------

left, right = {"a": 1, "b": 2}, {"b": 3, "c": 4}
check(
    f"select json_merge({lit(json.dumps(left))}, {lit(json.dumps(right))})",
    merge_ref(left, right),
    "json_merge が重複キーで右側を優先する",
    fn="json_merge",
    parse=True,
)
check(
    f"select json_merge('[1]', '{{}}')",
    None,
    "json_merge はオブジェクト同士でなければ NULL を返す",
    fn="json_merge",
)

# --- json_flatten ------------------------------------------------------------

check(
    f"select json_flatten({doc})",
    "|".join(flatten_ref(DOC)),
    "json_flatten がネストを path=value に展開する",
    fn="json_flatten",
)
check(
    f"select json_flatten({lit('{\"empty\":{}}')})",
    "|".join(flatten_ref({"empty": {}})),
    "json_flatten は空コンテナをリーフとして残す",
    fn="json_flatten",
)
check(
    f"select json_flatten({lit('[1,{\"x\":true}]')})",
    "|".join(flatten_ref([1, {"x": True}])),
    "json_flatten が配列を [i] 記法で展開する",
    fn="json_flatten",
)

# --- SQLite 組み込み json_extract / json_each との併用 ------------------------

check(
    f"select json_extract(json_set_path('{{}}', 'b', '2'), '$.b')",
    json.loads(compact(set_ref({}, "b", "2")))["b"],
    "json_extract が json_set_path の結果を読み戻す",
    fn="json_extract",
)
check(
    f"select json_get(json_format({doc}), 'meta.depth.0')",
    plain(resolve(DOC, "meta.depth.0")),
    "json_get が json_format の整形出力を再パースする",
    fn="json_get",
)
check(
    "select count(*) from json_each('[1,2,3]')",
    len([1, 2, 3]),
    "json_each が配列要素を列挙する",
    fn="json_each",
)
check(
    "select sum(value) from json_each('[1,2,3]')",
    sum([1, 2, 3]),
    "json_each の value を集約できる",
    fn="json_each",
)
pair_doc = {"a": 1, "b": 2}
check(
    f"select group_concat(key || '=' || value, '|') from json_each({lit(json.dumps(pair_doc))})",
    "|".join(f"{k}={v}" for k, v in pair_doc.items()),
    "json_each がオブジェクトの key と value を公開する",
    fn="json_each",
)

# --- 集計 --------------------------------------------------------------------

print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
for label, expected, got in failed:
    print(f"FAIL {label}\n  expected: {expected!r}\n  got:      {got!r}")
if failed:
    sys.exit(1)
