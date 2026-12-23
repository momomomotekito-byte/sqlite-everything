//! 文字列アルゴリズム集（検索・変換・構造解析）。
//!
//! すべての文字列は UTF-8 として受け取り、**位置はバイトではなく文字
//! (char) 単位**で数えます（例: `kmp_find('あいう', 'い')` は 1）。
//!
//! - `kmp_find(haystack, needle)`: KMP 法で最初の出現位置（0 始まり）。
//! - `kmp_find_all(haystack, needle)`: 重複しない全出現位置の JSON 配列。
//! - `boyer_moore_find(haystack, needle)`: Boyer-Moore-Horspool で最初の位置。
//! - `bwt(text)`: Burrows-Wheeler 変換（回転ソート法、行末に番号は付けない）。
//! - `bwt_inverse(text)`: BWT の逆変換（回転同値類の代表として辞書順最小の回転）。
//! - `suffix_array(text)`: 接尾辞配列（インデックスの昇順の JSON 配列）。
//! - `z_function(text)`: Z 配列（`z[0] = n`）の JSON 配列。
//! - `longest_palindromic_substring(text)`: 最長の回文部分文字列。
//! - `rle_encode(text)`: ランレングス符号化（`'aaab'` → `'a3b1'`）。
//! - `rle_decode(text)`: ランレングス復号（不正入力は NULL）。
//! - `is_anagram(a, b)`: 空白・大文字小文字を無視してアナグラムなら 1。
//! - `anagram_signature(text)`: 小文字化・空白除去・文字ソートした正規形。
//! - `lcp_array(text)`: 接尾辞配列の隣接要素間の最長共通接頭辞長（長さ n-1）。
//!
//! # 空文字列の仕様
//!
//! | 関数 | 空入力の結果 |
//! |---|---|
//! | `kmp_find(x, '')` / `boyer_moore_find(x, '')` | `0`（空の needle は先頭で一致） |
//! | `kmp_find_all(x, '')` | `[]`（無限個になるため空配列） |
//! | `bwt('')`, `bwt_inverse('')`, `rle_encode('')`, `rle_decode('')`, `longest_palindromic_substring('')`, `anagram_signature('')` | `''` |
//! | `suffix_array('')`, `z_function('')`, `lcp_array('')` | `[]` |
//! | `is_anagram('', '')` | `1` |
//!
//! needle が haystack より長い場合は `-1`（または `[]`）。NULL 引数は
//! NULL を返し、TEXT 以外の引数はテキスト系と同じく SQL エラーになります。
//!
//! # BWT について
//!
//! 行末の番号（primary index）を付けない古典的な回転ソート法なので、
//! BWT は回転に対して不変（`bwt(s)` と `bwt(rotate(s))` は同じ）です。
//! そのため `bwt_inverse` は完全な逆写像ではなく、回転同値類の代表として
//! **辞書順最小の回転**を返します。`bwt(bwt_inverse(x)) = x` は常に成り立ち、
//! `bwt_inverse(bwt(s)) = s` は `s` 自身が最小回転のときに成り立ちます。

use rusqlite::Connection;

use crate::util::{flags, s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("kmp_find", 2, flags(), |ctx| {
        Ok(kmp_first(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("kmp_find_all", 2, flags(), |ctx| {
        Ok(json_usize(&kmp_all(&s(ctx, 0)?, &s(ctx, 1)?)))
    })?;
    db.create_scalar_function("boyer_moore_find", 2, flags(), |ctx| {
        Ok(boyer_moore_first(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("bwt", 1, flags(), |ctx| Ok(bwt(&s(ctx, 0)?)))?;
    db.create_scalar_function("bwt_inverse", 1, flags(), |ctx| {
        Ok(bwt_inverse(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("suffix_array", 1, flags(), |ctx| {
        Ok(json_usize(&suffix_array(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("z_function", 1, flags(), |ctx| {
        Ok(json_usize(&z_function(&s(ctx, 0)?)))
    })?;
    db.create_scalar_function("longest_palindromic_substring", 1, flags(), |ctx| {
        Ok(longest_palindromic_substring(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("rle_encode", 1, flags(), |ctx| Ok(rle_encode(&s(ctx, 0)?)))?;
    db.create_scalar_function("rle_decode", 1, flags(), |ctx| Ok(rle_decode(&s(ctx, 0)?)))?;
    db.create_scalar_function("is_anagram", 2, flags(), |ctx| {
        Ok(i64::from(is_anagram(&s(ctx, 0)?, &s(ctx, 1)?)))
    })?;
    db.create_scalar_function("anagram_signature", 1, flags(), |ctx| {
        Ok(anagram_signature(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("lcp_array", 1, flags(), |ctx| {
        Ok(json_usize(&lcp_array(&s(ctx, 0)?)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 共通ヘルパ
// ---------------------------------------------------------------------------

/// 文字単位で扱うための分解。
fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

/// 文字スライスを UTF-8 文字列へ戻す。
fn collect_chars(slice: &[char]) -> String {
    slice.iter().collect()
}

/// `usize` の配列を JSON 配列へ。
fn json_usize(values: &[usize]) -> String {
    serde_json::to_string(values).unwrap_or_else(|_| "[]".to_owned())
}

// ---------------------------------------------------------------------------
// KMP
// ---------------------------------------------------------------------------

/// KMP の失敗関数（各位置で一致しうる最長の真の接頭辞長）。
fn kmp_table(needle: &[char]) -> Vec<usize> {
    let mut table = vec![0usize; needle.len()];
    let mut k = 0usize;
    for i in 1..needle.len() {
        while k > 0 && needle[i] != needle[k] {
            k = table[k - 1];
        }
        if needle[i] == needle[k] {
            k += 1;
        }
        table[i] = k;
    }
    table
}

/// 重複を許す全一致位置（文字単位、0 始まり）。
fn kmp_matches(haystack: &[char], needle: &[char]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let table = kmp_table(needle);
    let mut hits = Vec::new();
    let mut k = 0usize;
    for (i, &c) in haystack.iter().enumerate() {
        while k > 0 && c != needle[k] {
            k = table[k - 1];
        }
        if c == needle[k] {
            k += 1;
        }
        if k == needle.len() {
            hits.push(i + 1 - needle.len());
            k = table[k - 1];
        }
    }
    hits
}

/// KMP で最初の出現位置。空 needle は 0、見つからなければ -1。
fn kmp_first(haystack: &str, needle: &str) -> i64 {
    let h = chars(haystack);
    let n = chars(needle);
    if n.is_empty() {
        return 0;
    }
    kmp_matches(&h, &n).first().map(|&p| p as i64).unwrap_or(-1)
}

/// KMP で重複しない全出現位置。空 needle は空配列。
fn kmp_all(haystack: &str, needle: &str) -> Vec<usize> {
    let h = chars(haystack);
    let n = chars(needle);
    if n.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut next_free = 0usize;
    for position in kmp_matches(&h, &n) {
        if position >= next_free {
            out.push(position);
            next_free = position + n.len();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Boyer-Moore-Horspool
// ---------------------------------------------------------------------------

/// BMH で最初の一致位置（文字単位）。空 needle は `Some(0)`。
fn bmh_find(haystack: &[char], needle: &[char]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let m = needle.len();
    if m > haystack.len() {
        return None;
    }
    // 不一致時に何文字ずらすか（最後の 1 文字を除いた範囲で決める）。
    let mut skip = std::collections::HashMap::new();
    for (i, &c) in needle[..m - 1].iter().enumerate() {
        skip.insert(c, m - 1 - i);
    }
    let mut i = 0usize;
    while i + m <= haystack.len() {
        let mut j = m;
        while j > 0 && haystack[i + j - 1] == needle[j - 1] {
            j -= 1;
        }
        if j == 0 {
            return Some(i);
        }
        let last = haystack[i + m - 1];
        i += skip.get(&last).copied().unwrap_or(m);
    }
    None
}

/// BMH で最初の出現位置。空 needle は 0、見つからなければ -1。
fn boyer_moore_first(haystack: &str, needle: &str) -> i64 {
    let h = chars(haystack);
    let n = chars(needle);
    bmh_find(&h, &n).map(|p| p as i64).unwrap_or(-1)
}

// ---------------------------------------------------------------------------
// Burrows-Wheeler 変換
// ---------------------------------------------------------------------------

/// 回転ソート法による BWT（最終列のみ、番号なし）。
fn bwt(text: &str) -> String {
    let data = chars(text);
    let n = data.len();
    if n == 0 {
        return String::new();
    }
    let mut rotations: Vec<usize> = (0..n).collect();
    rotations.sort_by(|&a, &b| {
        (0..n)
            .map(|k| data[(a + k) % n])
            .cmp((0..n).map(|k| data[(b + k) % n]))
    });
    rotations
        .iter()
        .map(|&start| data[(start + n - 1) % n])
        .collect()
}

/// BWT の逆変換。回転同値類の代表として辞書順最小の回転を返す。
fn bwt_inverse(text: &str) -> String {
    let last = chars(text);
    let n = last.len();
    if n == 0 {
        return String::new();
    }
    // L からソート済み回転行列を 1 列ずつ復元する。
    let mut rows: Vec<Vec<char>> = vec![Vec::new(); n];
    for _ in 0..n {
        for (i, row) in rows.iter_mut().enumerate() {
            row.insert(0, last[i]);
        }
        rows.sort();
    }
    // 行列は辞書順にソート済みなので先頭行が最小回転。
    rows.into_iter()
        .next()
        .map(|row| collect_chars(&row))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 接尾辞配列・LCP 配列
// ---------------------------------------------------------------------------

/// 接尾辞配列（文字インデックス、昇順）。
fn suffix_array(text: &str) -> Vec<usize> {
    let data = chars(text);
    let n = data.len();
    let mut sa: Vec<usize> = (0..n).collect();
    sa.sort_by(|&a, &b| data[a..].cmp(&data[b..]));
    sa
}

/// 接尾辞配列の隣接要素間の LCP 長（長さ n-1）。
fn lcp_array(text: &str) -> Vec<usize> {
    let data = chars(text);
    let sa = suffix_array(text);
    if sa.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(sa.len() - 1);
    for pair in sa.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let mut l = 0usize;
        while a + l < data.len() && b + l < data.len() && data[a + l] == data[b + l] {
            l += 1;
        }
        out.push(l);
    }
    out
}

// ---------------------------------------------------------------------------
// Z 配列
// ---------------------------------------------------------------------------

/// Z 配列（`z[i]` = text と text[i..] の最長共通接頭辞長、`z[0] = n`）。
fn z_function(text: &str) -> Vec<usize> {
    let data = chars(text);
    let n = data.len();
    if n == 0 {
        return Vec::new();
    }
    let mut z = vec![0usize; n];
    z[0] = n;
    let (mut left, mut right) = (0usize, 0usize);
    for i in 1..n {
        if i < right {
            z[i] = (right - i).min(z[i - left]);
        }
        while i + z[i] < n && data[z[i]] == data[i + z[i]] {
            z[i] += 1;
        }
        if i + z[i] > right {
            left = i;
            right = i + z[i];
        }
    }
    z
}

// ---------------------------------------------------------------------------
// 最長回文部分文字列
// ---------------------------------------------------------------------------

/// [lo, hi] を中心に広げた最長回文の `(開始位置, 長さ)`。
fn expand_center(data: &[char], center_l: usize, center_r: usize) -> (usize, usize) {
    let mut lo = center_l as isize;
    let mut hi = center_r as isize;
    while lo >= 0 && (hi as usize) < data.len() && data[lo as usize] == data[hi as usize] {
        lo -= 1;
        hi += 1;
    }
    let start = (lo + 1) as usize;
    let len = (hi - lo - 1) as usize;
    (start, len)
}

/// 最長の回文部分文字列（同長なら最も左）。空文字列は空文字列。
fn longest_palindromic_substring(text: &str) -> String {
    let data = chars(text);
    let n = data.len();
    if n == 0 {
        return String::new();
    }
    let mut best = (0usize, 1usize);
    for i in 0..n {
        for (l, r) in [(i, i), (i, i + 1)] {
            if r >= n {
                continue;
            }
            let (start, len) = expand_center(&data, l, r);
            if len > best.1 {
                best = (start, len);
            }
        }
    }
    collect_chars(&data[best.0..best.0 + best.1])
}

// ---------------------------------------------------------------------------
// ランレングス符号化
// ---------------------------------------------------------------------------

/// 復号結果の上限（悪意ある入力によるメモリ枯渇を防ぐ）。
const RLE_DECODE_LIMIT: usize = 16 * 1024 * 1024;

/// ランレングス符号化。各ランに必ず個数を付ける（`'aaab'` → `'a3b1'`）。
///
/// 個数は文字数（`char` 単位）で、`'あああ'` は `'あ3'` になる。
fn rle_encode(text: &str) -> String {
    let data = chars(text);
    let mut out = String::new();
    let mut i = 0usize;
    while i < data.len() {
        let c = data[i];
        let mut j = i + 1;
        while j < data.len() && data[j] == c {
            j += 1;
        }
        out.push(c);
        out.push_str(&(j - i).to_string());
        i = j;
    }
    out
}

/// ランレングス復号。文字の直後に 1 個以上の ASCII 数字が必要。
///
/// 不正な入力（数字なし・個数 0・桁あふれ・上限超過）は `None`（SQL では NULL）。
/// 元テキストに数字が含まれる場合、符号化と復号は一意にならない点に注意。
fn rle_decode(text: &str) -> Option<String> {
    let data = chars(text);
    let mut out = String::new();
    let mut produced = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let c = data[i];
        i += 1;
        let start = i;
        while i < data.len() && data[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let digits: String = data[start..i].iter().collect();
        let count: usize = digits.parse().ok()?;
        if count == 0 {
            return None;
        }
        produced = produced.checked_add(count)?;
        if produced > RLE_DECODE_LIMIT {
            return None;
        }
        for _ in 0..count {
            out.push(c);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// アナグラム
// ---------------------------------------------------------------------------

/// 空白を除いて小文字化した文字の並び。
fn normalized_letters(text: &str) -> Vec<char> {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 空白・大文字小文字を無視してアナグラムか。
fn is_anagram(a: &str, b: &str) -> bool {
    let mut left = normalized_letters(a);
    let mut right = normalized_letters(b);
    left.sort_unstable();
    right.sort_unstable();
    left == right
}

/// アナグラムの正規形（小文字化・空白除去・文字ソート）。
fn anagram_signature(text: &str) -> String {
    let mut letters = normalized_letters(text);
    letters.sort_unstable();
    collect_chars(&letters)
}

// ===========================================================================
// 単体テスト（純粋関数のみ。Connection や register は呼ばない）
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kmp_known_examples() {
        assert_eq!(kmp_first("banana", "ana"), 1);
        assert_eq!(kmp_first("banana", "xyz"), -1);
        assert_eq!(kmp_first("banana", ""), 0);
        assert_eq!(kmp_first("abc", "abcd"), -1);
        // 文字単位（バイトではない）。
        assert_eq!(kmp_first("あいうえお", "いう"), 1);
        assert_eq!(kmp_all("aaaa", "aa"), vec![0, 2]);
        assert_eq!(kmp_all("banana", "ana"), vec![1]);
        assert_eq!(kmp_all("banana", ""), Vec::<usize>::new());
        assert_eq!(kmp_all("ああああ", "ああ"), vec![0, 2]);
    }

    #[test]
    fn boyer_moore_known_examples() {
        assert_eq!(boyer_moore_first("banana", "ana"), 1);
        assert_eq!(boyer_moore_first("HERE IS A SIMPLE EXAMPLE", "EXAMPLE"), 17);
        assert_eq!(boyer_moore_first("banana", "xyz"), -1);
        assert_eq!(boyer_moore_first("banana", ""), 0);
        assert_eq!(boyer_moore_first("あいうえお", "えお"), 3);
    }

    #[test]
    fn bwt_known_examples() {
        assert_eq!(bwt("banana"), "nnbaaa");
        assert_eq!(bwt(""), "");
        assert_eq!(bwt("a"), "a");
        // BWT は回転不変。
        assert_eq!(bwt("ananab"), bwt("banana"));
    }

    #[test]
    fn bwt_inverse_round_trip() {
        assert_eq!(bwt_inverse(""), "");
        // 最小回転は完全に往復する。
        assert_eq!(bwt_inverse(&bwt("abanan")), "abanan");
        // 一般には回転同値類の代表（辞書順最小）を返す。
        assert_eq!(bwt_inverse("nnbaaa"), "abanan");
        assert_eq!(bwt(&bwt_inverse("nnbaaa")), "nnbaaa");
        for text in ["mississippi", "abcd", "aaaa", "あいうあい"] {
            assert_eq!(bwt(&bwt_inverse(&bwt(text))), bwt(text), "{text}");
        }
    }

    #[test]
    fn suffix_array_and_lcp() {
        assert_eq!(suffix_array("banana"), vec![5, 3, 1, 0, 4, 2]);
        assert_eq!(suffix_array(""), Vec::<usize>::new());
        assert_eq!(suffix_array("a"), vec![0]);
        assert_eq!(lcp_array("banana"), vec![1, 3, 0, 0, 2]);
        assert_eq!(lcp_array(""), Vec::<usize>::new());
        assert_eq!(lcp_array("a"), Vec::<usize>::new());
    }

    #[test]
    fn z_known_examples() {
        assert_eq!(z_function("abacaba"), vec![7, 0, 1, 0, 3, 0, 1]);
        assert_eq!(z_function("aaaa"), vec![4, 3, 2, 1]);
        assert_eq!(z_function(""), Vec::<usize>::new());
        assert_eq!(z_function("abc"), vec![3, 0, 0]);
    }

    #[test]
    fn palindrome_known_examples() {
        assert_eq!(longest_palindromic_substring("babad"), "bab");
        assert_eq!(longest_palindromic_substring("cbbd"), "bb");
        assert_eq!(longest_palindromic_substring("あいういあx"), "あいういあ");
        assert_eq!(longest_palindromic_substring(""), "");
        assert_eq!(longest_palindromic_substring("abc"), "a");
    }

    #[test]
    fn rle_round_trip() {
        assert_eq!(rle_encode("aaab"), "a3b1");
        assert_eq!(rle_encode(""), "");
        assert_eq!(rle_encode("あああ"), "あ3");
        assert_eq!(rle_decode("a3b1"), Some("aaab".to_owned()));
        assert_eq!(rle_decode(""), Some(String::new()));
        assert_eq!(rle_decode("あ3"), Some("あああ".to_owned()));
        for text in ["aaab", "abcd", "ああいいう", "xxxxyyyyyzz"] {
            assert_eq!(
                rle_decode(&rle_encode(text)),
                Some(text.to_owned()),
                "{text}"
            );
        }
        assert_eq!(rle_decode("a"), None);
        assert_eq!(rle_decode("a0"), None);
        assert_eq!(rle_decode("3a"), None);
        assert_eq!(rle_decode("a99999999999999999999999"), None);
    }

    #[test]
    fn anagram_examples() {
        assert!(is_anagram("Listen", "Silent"));
        assert!(is_anagram("Dormitory", "dirty room"));
        assert!(is_anagram("", ""));
        assert!(!is_anagram("abc", "abd"));
        assert_eq!(anagram_signature("Hello World"), "dehllloorw");
        assert_eq!(anagram_signature(""), "");
        assert_eq!(anagram_signature("Banana"), "aaabnn");
    }

    #[test]
    fn json_arrays_are_valid() {
        assert_eq!(json_usize(&[5, 3, 1, 0, 4, 2]), "[5,3,1,0,4,2]");
        assert_eq!(json_usize(&[]), "[]");
    }
}
