"""ネットワーク/URL/IP 系 SQL 関数の検証テスト。

対象関数:
  ip_to_int, int_to_ip, cidr_contains, cidr_network, ip_is_private,
  ip_version, mac_normalize, url_host, url_port, url_path, url_query,
  url_origin, url_join, url_is_absolute, url_fragment, url_normalize,
  query_get

期待値は Python 標準ライブラリ（ipaddress / urllib.parse / posixpath）で
独立に計算する。DLL に登録されていない関数は skip し、最後に
"passed: N, skipped: M, failed: K" を表示する。失敗があれば exit 1。

Usage:
  python test/test_net.py [path-to-sqlite_everything.dll]

  DLL を省略した場合は環境変数 SQLITE_EVERYTHING_DLL、それも無ければ
  C:\\Users\\Administrator\\AppData\\Local\\Temp\\opencode\\sqlite-everything-target\\release\\sqlite_everything.dll
  を読み込む。
"""
import ipaddress
import os
import posixpath
import sqlite3
import sys
import urllib.parse

DEFAULT_DLL = (
    r"C:\Users\Administrator\AppData\Local\Temp\opencode"
    r"\sqlite-everything-target\release\sqlite_everything.dll"
)
DLL = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("SQLITE_EVERYTHING_DLL", DEFAULT_DLL)

if not os.path.exists(DLL):
    sys.exit(f"DLL not found: {DLL}")

con = sqlite3.connect(":memory:")
con.enable_load_extension(True)
con.load_extension(DLL)
con.enable_load_extension(False)

# pragma_function_list は SQLite 3.31+。古い SQLite では存在確認を諦めて全実行する。
try:
    AVAILABLE = {row[0] for row in con.execute("select name from pragma_function_list")}
except sqlite3.OperationalError:
    AVAILABLE = None

passed = 0
skipped = 0
failed = []


def has(fn):
    """DLL に関数 fn が登録されているか。"""
    return AVAILABLE is None or fn in AVAILABLE


def check(fn, sql, expected, params=(), label=None):
    """1 アサーション。fn が DLL に無ければ skip として数える。"""
    global passed, skipped
    label = label or sql
    if not has(fn):
        skipped += 1
        print(f"skip  {label}  [{fn} not registered]")
        return
    got = con.execute(sql, params).fetchone()[0]
    if got == expected:
        passed += 1
    else:
        failed.append((label, expected, got))
        print(f"FAIL  {label}: expected {expected!r}, got {got!r}")


# ---------------------------------------------------------------------------
# 期待値の独立計算（ipaddress）
# ---------------------------------------------------------------------------
def py_cidr_contains(cidr, addr):
    """アドレスが CIDR に含まれるか。アドレスファミリが違えば 0。"""
    net = ipaddress.ip_network(cidr, strict=False)
    ip = ipaddress.ip_address(addr)
    if net.version != ip.version:
        return 0
    return int(ip in net)


def py_is_private(addr):
    """IPv4 はそのまま、IPv4-mapped IPv6 は埋め込み IPv4 として判定。"""
    ip = ipaddress.ip_address(addr)
    if ip.version == 6 and ip.ipv4_mapped is not None:
        ip = ip.ipv4_mapped
    return int(ip.is_private)


# --- IP / CIDR --------------------------------------------------------------
check("ip_to_int", "select ip_to_int(?)", int(ipaddress.ip_address("192.168.1.1")), ("192.168.1.1",))
check("ip_to_int", "select ip_to_int(?)", int(ipaddress.ip_address("0.0.0.0")), ("0.0.0.0",))
check("ip_to_int", "select ip_to_int(?)", int(ipaddress.ip_address("255.255.255.255")), ("255.255.255.255",))

check("int_to_ip", "select int_to_ip(?)", str(ipaddress.ip_address(3232235777)), (3232235777,))
check("int_to_ip", "select int_to_ip(?)", str(ipaddress.ip_address(0)), (0,))
check("int_to_ip", "select int_to_ip(?)", str(ipaddress.ip_address(4294967295)), (4294967295,))

check("cidr_contains", "select cidr_contains(?, ?)", py_cidr_contains("10.0.0.0/8", "10.1.2.3"),
      ("10.0.0.0/8", "10.1.2.3"))
check("cidr_contains", "select cidr_contains(?, ?)", py_cidr_contains("10.0.0.0/8", "11.0.0.1"),
      ("10.0.0.0/8", "11.0.0.1"))
check("cidr_contains", "select cidr_contains(?, ?)", py_cidr_contains("2001:db8::/32", "2001:db8:1::1"),
      ("2001:db8::/32", "2001:db8:1::1"))
check("cidr_contains", "select cidr_contains(?, ?)", py_cidr_contains("10.0.0.0/8", "::1"),
      ("10.0.0.0/8", "::1"))

check("cidr_network", "select cidr_network(?)", str(ipaddress.ip_network("10.1.2.3/8", strict=False)),
      ("10.1.2.3/8",))
check("cidr_network", "select cidr_network(?)", str(ipaddress.ip_network("192.168.1.130/25", strict=False)),
      ("192.168.1.130/25",))
check("cidr_network", "select cidr_network(?)", str(ipaddress.ip_network("2001:db8::1/32", strict=False)),
      ("2001:db8::1/32",))

for addr in ("192.168.1.1", "10.0.0.1", "8.8.8.8", "127.0.0.1",
             "::1", "fc00::1", "fe80::1", "::ffff:192.168.1.1"):
    check("ip_is_private", "select ip_is_private(?)", py_is_private(addr), (addr,),
          label=f"ip_is_private({addr!r})")

check("ip_version", "select ip_version(?)", ipaddress.ip_address("1.2.3.4").version, ("1.2.3.4",))
check("ip_version", "select ip_version(?)", ipaddress.ip_address("2001:db8::1").version, ("2001:db8::1",))

# --- MAC --------------------------------------------------------------------
def py_mac(value):
    """独立計算: 区切り文字を除いた 12 桁の 16 進を大文字コロン区切りにする。"""
    digits = "".join(ch for ch in value if ch not in ":-. ")
    if len(digits) != 12 or any(ch not in "0123456789abcdefABCDEF" for ch in digits):
        return None
    return ":".join(digits[i:i + 2] for i in range(0, 12, 2)).upper()


for mac in ("aa:bb:cc:dd:ee:ff", "AA-BB-CC-DD-EE-FF", "aabb.ccdd.eeff", "aabbccddeeff",
            "aa:bb:cc"):
    check("mac_normalize", "select mac_normalize(?)", py_mac(mac), (mac,),
          label=f"mac_normalize({mac!r})")

# ---------------------------------------------------------------------------
# 期待値の独立計算（urllib.parse）
# ---------------------------------------------------------------------------
def py_url_host(url):
    return urllib.parse.urlsplit(url).hostname


def py_url_port(url):
    parts = urllib.parse.urlsplit(url)
    if parts.port is not None:
        return parts.port
    return {"http": 80, "https": 443}.get(parts.scheme)


def py_url_path(url):
    parts = urllib.parse.urlsplit(url)
    if not parts.path and parts.netloc:
        return "/"
    return parts.path


def py_url_query(url):
    return urllib.parse.urlsplit(url).query


def py_url_fragment(url):
    return urllib.parse.urlsplit(url).fragment


def py_url_origin(url):
    parts = urllib.parse.urlsplit(url)
    if not parts.scheme or not parts.hostname:
        return None
    host = parts.hostname
    if ":" in host:
        host = f"[{host}]"
    if parts.port is not None and parts.port != {"http": 80, "https": 443}.get(parts.scheme):
        host = f"{host}:{parts.port}"
    return f"{parts.scheme}://{host}"


def py_url_is_absolute(url):
    return int(bool(urllib.parse.urlsplit(url).scheme))


def py_url_join(base, relative):
    return urllib.parse.urljoin(base, relative)


def py_url_normalize(url):
    """RFC 3986 の構文ベース正規化を独立実装（urllib.parse + posixpath）。"""
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    netloc = ""
    if parts.netloc:
        host = (parts.hostname or "").lower()
        if ":" in host:
            host = f"[{host}]"
        port = parts.port
        if port == {"http": 80, "https": 443}.get(scheme):
            port = None
        netloc = host if port is None else f"{host}:{port}"
    path = posixpath.normpath(parts.path) if parts.path else ""
    if netloc and not path:
        path = "/"
    return urllib.parse.urlunsplit((scheme, netloc, path, parts.query, parts.fragment))


def py_query_get(url, key):
    query = urllib.parse.urlsplit(url).query
    values = urllib.parse.parse_qs(query, keep_blank_values=True).get(key)
    return values[0] if values else None


# --- URL 部品 ---------------------------------------------------------------
URL = "https://user:pass@Example.com:8443/a/b?x=1&y=2#frag"
check("url_host", "select url_host(?)", py_url_host(URL), (URL,))
check("url_host", "select url_host(?)", py_url_host("http://[::1]:8080/x"), ("http://[::1]:8080/x",))

for url in ("https://example.com/a", "http://example.com/a",
            "https://example.com:8443/a", "ftp://example.com/a"):
    check("url_port", "select url_port(?)", py_url_port(url), (url,), label=f"url_port({url!r})")

for url in ("https://example.com/a/b?x=1", "https://example.com"):
    check("url_path", "select url_path(?)", py_url_path(url), (url,), label=f"url_path({url!r})")

for url in ("https://example.com/a?x=1&y=2", "https://example.com/a", "https://example.com/a?x=1#frag"):
    check("url_query", "select url_query(?)", py_url_query(url), (url,), label=f"url_query({url!r})")

for url in ("https://example.com/a?x=1#section", "https://example.com/a"):
    check("url_fragment", "select url_fragment(?)", py_url_fragment(url), (url,),
          label=f"url_fragment({url!r})")

for url in ("https://example.com/a/b", "https://example.com:8443/a", "https://example.com:443/a",
            "http://user:pass@Example.com:80/x", "http://[::1]:8080/x", "/relative"):
    check("url_origin", "select url_origin(?)", py_url_origin(url), (url,), label=f"url_origin({url!r})")

BASE = "https://example.com/a/b"
for relative in ("/x", "x", "../c", "http://other.com/y", "//cdn.example.com/z", "?q=1", "#frag", ""):
    check("url_join", "select url_join(?, ?)", py_url_join(BASE, relative), (BASE, relative),
          label=f"url_join({BASE!r}, {relative!r})")

for url in ("https://example.com/a", "/a/b", "a/b", "mailto:a@b"):
    check("url_is_absolute", "select url_is_absolute(?)", py_url_is_absolute(url), (url,),
          label=f"url_is_absolute({url!r})")

for url in ("HTTP://Example.COM:80/a/./b/../c", "https://example.com",
            "https://example.com:8443/", "https://example.com/a/../b?q=1#f"):
    check("url_normalize", "select url_normalize(?)", py_url_normalize(url), (url,),
          label=f"url_normalize({url!r})")

# --- クエリ文字列 -----------------------------------------------------------
QUERY_CASES = (
    ("https://example.com/?a=1&b=hello%20world", "b"),
    ("https://example.com/?q=a+b", "q"),
    ("https://example.com/?flag", "flag"),
    ("https://example.com/?a=1", "z"),
    ("https://example.com/?a=1&a=2", "a"),
    ("https://example.com/?a%20b=1", "a b"),
)
for url, key in QUERY_CASES:
    check("query_get", "select query_get(?, ?)", py_query_get(url, key), (url, key),
          label=f"query_get({url!r}, {key!r})")

# ---------------------------------------------------------------------------
# 集計
# ---------------------------------------------------------------------------
print(f"passed: {passed}, skipped: {skipped}, failed: {len(failed)}")
if failed:
    for label, expected, got in failed:
        print(f"  - {label}: expected {expected!r}, got {got!r}")
    sys.exit(1)
