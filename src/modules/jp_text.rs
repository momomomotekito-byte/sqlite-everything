//! 日本語テキストの変換・数え上げ用 SQL 関数群。
//!
//! - `hiragana_to_katakana(x)` / `katakana_to_hiragana(x)`: 仮名の相互変換。
//! - `zenkaku_to_hankaku(x)` / `hankaku_to_zenkaku(x)`: 全角・半角変換。
//! - `hankaku_kana_to_zenkaku(x)`: 半角カナから全角カナ（濁点・半濁点を合成）。
//! - `to_romaji(x)`: ひらがな・カタカナからヘボン式ローマ字（簡易）。
//! - `kanji_number_to_int(x)` / `int_to_kanji_number(n)`: 漢数字の相互変換。
//! - `era_to_year(era, y)` / `year_to_era(y)`: 元号と西暦の変換。
//! - `kana_row(x)`: 1 文字の仮名が属する行。
//! - `dakuten_remove(x)`: 濁点・半濁点を外す。
//! - `kana_mora_count(x)`: モーラ数。
//!
//! TEXT 引数は NULL のとき NULL を返す。

use rusqlite::Connection;

use crate::util::{flags, opt_s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("hiragana_to_katakana", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| hiragana_to_katakana(&t)))
    })?;
    db.create_scalar_function("katakana_to_hiragana", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| katakana_to_hiragana(&t)))
    })?;
    db.create_scalar_function("zenkaku_to_hankaku", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| zenkaku_to_hankaku(&t)))
    })?;
    db.create_scalar_function("hankaku_to_zenkaku", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| hankaku_to_zenkaku(&t)))
    })?;
    db.create_scalar_function("hankaku_kana_to_zenkaku", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| half_kana_to_zenkaku(&t)))
    })?;
    db.create_scalar_function("to_romaji", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| to_romaji(&t)))
    })?;
    db.create_scalar_function("kanji_number_to_int", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|t| kanji_number_to_int(&t)))
    })?;
    db.create_scalar_function("int_to_kanji_number", 1, flags(), |ctx| {
        Ok(ctx.get::<Option<i64>>(0)?.map(int_to_kanji_number))
    })?;
    db.create_scalar_function("era_to_year", 2, flags(), |ctx| {
        let era = opt_s(ctx, 0)?;
        let year = ctx.get::<Option<i64>>(1)?;
        Ok(match (era, year) {
            (Some(e), Some(y)) => era_to_year(&e, y),
            _ => None,
        })
    })?;
    db.create_scalar_function("year_to_era", 1, flags(), |ctx| {
        Ok(ctx.get::<Option<i64>>(0)?.and_then(year_to_era))
    })?;
    db.create_scalar_function("kana_row", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|t| kana_row(&t)))
    })?;
    db.create_scalar_function("dakuten_remove", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| dakuten_remove(&t)))
    })?;
    db.create_scalar_function("kana_mora_count", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.map(|t| kana_mora_count(&t)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// かな変換
// ---------------------------------------------------------------------------

/// ひらがな (U+3041..=U+3096) をカタカナへ。長音・句読点はそのまま。
fn hiragana_to_katakana(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{3041}'..='\u{3096}' => char::from_u32(c as u32 + 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

/// カタカナ (U+30A1..=U+30F6) をひらがなへ。
fn katakana_to_hiragana(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{30A1}'..='\u{30F6}' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 全角・半角
// ---------------------------------------------------------------------------

/// 全角カタカナ 1 文字を半角カナへ（濁音は 2 文字）。
fn katakana_to_half(c: char) -> Option<&'static str> {
    Some(match c {
        'ァ' => "ｱ",
        'ィ' => "ｲ",
        'ゥ' => "ｳ",
        'ェ' => "ｴ",
        'ォ' => "ｵ",
        'カ' => "ｶ",
        'キ' => "ｷ",
        'ク' => "ｸ",
        'ケ' => "ｹ",
        'コ' => "ｺ",
        'サ' => "ｻ",
        'シ' => "ｼ",
        'ス' => "ｽ",
        'セ' => "ｾ",
        'ソ' => "ｿ",
        'タ' => "ﾀ",
        'チ' => "ﾁ",
        'ツ' => "ﾂ",
        'テ' => "ﾃ",
        'ト' => "ﾄ",
        'ナ' => "ﾅ",
        'ニ' => "ﾆ",
        'ヌ' => "ﾇ",
        'ネ' => "ﾈ",
        'ノ' => "ﾉ",
        'ハ' => "ﾊ",
        'ヒ' => "ﾋ",
        'フ' => "ﾌ",
        'ヘ' => "ﾍ",
        'ホ' => "ﾎ",
        'マ' => "ﾏ",
        'ミ' => "ﾐ",
        'ム' => "ﾑ",
        'メ' => "ﾒ",
        'モ' => "ﾓ",
        'ヤ' => "ﾔ",
        'ユ' => "ﾕ",
        'ヨ' => "ﾖ",
        'ラ' => "ﾗ",
        'リ' => "ﾘ",
        'ル' => "ﾙ",
        'レ' => "ﾚ",
        'ロ' => "ﾛ",
        'ワ' => "ﾜ",
        'ヲ' => "ｦ",
        'ン' => "ﾝ",
        'ガ' => "ｶﾞ",
        'ギ' => "ｷﾞ",
        'グ' => "ｸﾞ",
        'ゲ' => "ｹﾞ",
        'ゴ' => "ｺﾞ",
        'ザ' => "ｻﾞ",
        'ジ' => "ｼﾞ",
        'ズ' => "ｽﾞ",
        'ゼ' => "ｾﾞ",
        'ゾ' => "ｿﾞ",
        'ダ' => "ﾀﾞ",
        'ヂ' => "ﾁﾞ",
        'ヅ' => "ﾂﾞ",
        'デ' => "ﾃﾞ",
        'ド' => "ﾄﾞ",
        'バ' => "ﾊﾞ",
        'ビ' => "ﾋﾞ",
        'ブ' => "ﾌﾞ",
        'ベ' => "ﾍﾞ",
        'ボ' => "ﾎﾞ",
        'パ' => "ﾊﾟ",
        'ピ' => "ﾋﾟ",
        'プ' => "ﾌﾟ",
        'ペ' => "ﾍﾟ",
        'ポ' => "ﾎﾟ",
        'ヴ' => "ｳﾞ",
        'ッ' => "ｯ",
        'ャ' => "ｬ",
        'ュ' => "ｭ",
        'ョ' => "ｮ",
        'ヮ' => "ﾜ",
        'ー' => "ｰ",
        '゛' => "ﾞ",
        '゜' => "ﾟ",
        '。' => "｡",
        '、' => "､",
        '・' => "･",
        '「' => "｢",
        '」' => "｣",
        _ => return None,
    })
}

/// 半角カナ 1 文字を全角カナへ。
fn half_kana_to_full(c: char) -> Option<char> {
    Some(match c {
        'ｱ' => 'ア',
        'ｲ' => 'イ',
        'ｳ' => 'ウ',
        'ｴ' => 'エ',
        'ｵ' => 'オ',
        'ｶ' => 'カ',
        'ｷ' => 'キ',
        'ｸ' => 'ク',
        'ｹ' => 'ケ',
        'ｺ' => 'コ',
        'ｻ' => 'サ',
        'ｼ' => 'シ',
        'ｽ' => 'ス',
        'ｾ' => 'セ',
        'ｿ' => 'ソ',
        'ﾀ' => 'タ',
        'ﾁ' => 'チ',
        'ﾂ' => 'ツ',
        'ﾃ' => 'テ',
        'ﾄ' => 'ト',
        'ﾅ' => 'ナ',
        'ﾆ' => 'ニ',
        'ﾇ' => 'ヌ',
        'ﾈ' => 'ネ',
        'ﾉ' => 'ノ',
        'ﾊ' => 'ハ',
        'ﾋ' => 'ヒ',
        'ﾌ' => 'フ',
        'ﾍ' => 'ヘ',
        'ﾎ' => 'ホ',
        'ﾏ' => 'マ',
        'ﾐ' => 'ミ',
        'ﾑ' => 'ム',
        'ﾒ' => 'メ',
        'ﾓ' => 'モ',
        'ﾔ' => 'ヤ',
        'ﾕ' => 'ユ',
        'ﾖ' => 'ヨ',
        'ﾗ' => 'ラ',
        'ﾘ' => 'リ',
        'ﾙ' => 'ル',
        'ﾚ' => 'レ',
        'ﾛ' => 'ロ',
        'ﾜ' => 'ワ',
        'ｦ' => 'ヲ',
        'ﾝ' => 'ン',
        'ｯ' => 'ッ',
        'ｬ' => 'ャ',
        'ｭ' => 'ュ',
        'ｮ' => 'ョ',
        'ｰ' => 'ー',
        'ﾞ' => '゛',
        'ﾟ' => '゜',
        '｡' => '。',
        '､' => '、',
        '･' => '・',
        '｢' => '「',
        '｣' => '」',
        _ => return None,
    })
}

/// 全角カナと濁点・半濁点マークから合成した全角カナ。
fn compose_dakuten(base: char, mark: char) -> Option<char> {
    let code = base as u32;
    match mark {
        'ﾞ' => match base {
            'カ'..='コ' | 'サ'..='ソ' | 'タ'..='ト' | 'ハ'..='ホ' => {
                char::from_u32(code + 1)
            }
            'ウ' => Some('ヴ'),
            'ワ' => Some('ヷ'),
            'ヰ' => Some('ヸ'),
            'ヱ' => Some('ヹ'),
            'ヲ' => Some('ヺ'),
            _ => None,
        },
        'ﾟ' => match base {
            'ハ'..='ホ' => char::from_u32(code + 2),
            _ => None,
        },
        _ => None,
    }
}

/// 半角カナ（濁点・半濁点を合成）を全角カナへ。ASCII は変更しない。
fn half_kana_to_zenkaku(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let Some(base) = half_kana_to_full(c) else {
            out.push(c);
            continue;
        };
        let mut composed = base;
        if let Some(&next) = chars.peek() {
            if let Some(k) = compose_dakuten(base, next) {
                composed = k;
                chars.next();
            }
        }
        out.push(composed);
    }
    out
}

/// 全角 ASCII・全角スペース・全角カナを半角へ。
fn zenkaku_to_hankaku(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\u{3000}' => out.push(' '),
            '\u{FF01}'..='\u{FF5E}' => {
                out.push(char::from_u32(c as u32 - 0xFEE0).unwrap_or(c));
            }
            _ => match katakana_to_half(c) {
                Some(half) => out.push_str(half),
                None => out.push(c),
            },
        }
    }
    out
}

/// 半角 ASCII・半角スペース・半角カナを全角へ。
fn hankaku_to_zenkaku(text: &str) -> String {
    let ascii: String = text
        .chars()
        .map(|c| match c {
            ' ' => '\u{3000}',
            '\u{0021}'..='\u{007E}' => char::from_u32(c as u32 + 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect();
    half_kana_to_zenkaku(&ascii)
}

// ---------------------------------------------------------------------------
// ローマ字
// ---------------------------------------------------------------------------

/// 拗音などの 2 文字表記。
fn romaji_digraph(a: char, b: char) -> Option<&'static str> {
    Some(match (a, b) {
        ('き', 'ゃ') => "kya",
        ('き', 'ゅ') => "kyu",
        ('き', 'ょ') => "kyo",
        ('し', 'ゃ') => "sha",
        ('し', 'ゅ') => "shu",
        ('し', 'ょ') => "sho",
        ('ち', 'ゃ') => "cha",
        ('ち', 'ゅ') => "chu",
        ('ち', 'ょ') => "cho",
        ('に', 'ゃ') => "nya",
        ('に', 'ゅ') => "nyu",
        ('に', 'ょ') => "nyo",
        ('ひ', 'ゃ') => "hya",
        ('ひ', 'ゅ') => "hyu",
        ('ひ', 'ょ') => "hyo",
        ('み', 'ゃ') => "mya",
        ('み', 'ゅ') => "myu",
        ('み', 'ょ') => "myo",
        ('り', 'ゃ') => "rya",
        ('り', 'ゅ') => "ryu",
        ('り', 'ょ') => "ryo",
        ('ぎ', 'ゃ') => "gya",
        ('ぎ', 'ゅ') => "gyu",
        ('ぎ', 'ょ') => "gyo",
        ('じ', 'ゃ') => "ja",
        ('じ', 'ゅ') => "ju",
        ('じ', 'ょ') => "jo",
        ('び', 'ゃ') => "bya",
        ('び', 'ゅ') => "byu",
        ('び', 'ょ') => "byo",
        ('ぴ', 'ゃ') => "pya",
        ('ぴ', 'ゅ') => "pyu",
        ('ぴ', 'ょ') => "pyo",
        ('ぢ', 'ゃ') => "ja",
        ('ぢ', 'ゅ') => "ju",
        ('ぢ', 'ょ') => "jo",
        ('ふ', 'ぁ') => "fa",
        ('ふ', 'ぃ') => "fi",
        ('ふ', 'ぇ') => "fe",
        ('ふ', 'ぉ') => "fo",
        ('て', 'ぃ') => "ti",
        ('で', 'ぃ') => "di",
        _ => return None,
    })
}

/// 1 文字のローマ字表記。
fn romaji_single(c: char) -> Option<&'static str> {
    Some(match c {
        'あ' | 'ぁ' => "a",
        'い' | 'ぃ' => "i",
        'う' | 'ぅ' => "u",
        'え' | 'ぇ' => "e",
        'お' | 'ぉ' => "o",
        'か' => "ka",
        'き' => "ki",
        'く' => "ku",
        'け' => "ke",
        'こ' => "ko",
        'が' => "ga",
        'ぎ' => "gi",
        'ぐ' => "gu",
        'げ' => "ge",
        'ご' => "go",
        'さ' => "sa",
        'し' => "shi",
        'す' => "su",
        'せ' => "se",
        'そ' => "so",
        'ざ' => "za",
        'じ' => "ji",
        'ず' => "zu",
        'ぜ' => "ze",
        'ぞ' => "zo",
        'た' => "ta",
        'ち' => "chi",
        'つ' => "tsu",
        'て' => "te",
        'と' => "to",
        'だ' => "da",
        'ぢ' => "ji",
        'づ' => "zu",
        'で' => "de",
        'ど' => "do",
        'な' => "na",
        'に' => "ni",
        'ぬ' => "nu",
        'ね' => "ne",
        'の' => "no",
        'は' => "ha",
        'ひ' => "hi",
        'ふ' => "fu",
        'へ' => "he",
        'ほ' => "ho",
        'ば' => "ba",
        'び' => "bi",
        'ぶ' => "bu",
        'べ' => "be",
        'ぼ' => "bo",
        'ぱ' => "pa",
        'ぴ' => "pi",
        'ぷ' => "pu",
        'ぺ' => "pe",
        'ぽ' => "po",
        'ま' => "ma",
        'み' => "mi",
        'む' => "mu",
        'め' => "me",
        'も' => "mo",
        'や' | 'ゃ' => "ya",
        'ゆ' | 'ゅ' => "yu",
        'よ' | 'ょ' => "yo",
        'ら' => "ra",
        'り' => "ri",
        'る' => "ru",
        'れ' => "re",
        'ろ' => "ro",
        'わ' | 'ゎ' => "wa",
        'ゐ' => "i",
        'ゑ' => "e",
        'を' => "o",
        'ゔ' => "vu",
        _ => return None,
    })
}

/// 位置 `i` からのローマ字と消費文字数。
fn romaji_here(chars: &[char], i: usize) -> Option<(String, usize)> {
    let a = *chars.get(i)?;
    if let Some(&b) = chars.get(i + 1) {
        if let Some(r) = romaji_digraph(a, b) {
            return Some((r.to_string(), 2));
        }
    }
    romaji_single(a).map(|r| (r.to_string(), 1))
}

/// 位置 `i` からのローマ字（先読み用）。
fn romaji_at(chars: &[char], i: usize) -> Option<String> {
    romaji_here(chars, i).map(|(r, _)| r)
}

/// かなをヘボン式ローマ字へ（簡易）。変換できない文字はそのまま。
fn to_romaji(text: &str) -> String {
    // カタカナをひらがなへ寄せる（長音はそのまま）。
    let hira: Vec<char> = text
        .chars()
        .map(|c| match c {
            '\u{30A1}'..='\u{30F6}' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
            _ => c,
        })
        .collect();
    let mut out = String::new();
    let mut last_vowel: Option<char> = None;
    let mut i = 0;
    while i < hira.len() {
        match hira[i] {
            'っ' => {
                // 次の音の先頭子音を重ねる。
                if let Some(next) = romaji_at(&hira, i + 1) {
                    if let Some(first) = next.chars().next() {
                        if !"aiueo".contains(first) {
                            out.push(first);
                        }
                    }
                }
                i += 1;
            }
            'ー' => {
                if let Some(v) = last_vowel {
                    out.push(v);
                }
                i += 1;
            }
            'ん' => {
                out.push('n');
                // 母音・y の前は n' にする。
                if let Some(next) = romaji_at(&hira, i + 1) {
                    if matches!(next.chars().next(), Some('a' | 'i' | 'u' | 'e' | 'o' | 'y')) {
                        out.push('\'');
                    }
                }
                i += 1;
            }
            c => {
                if let Some((romaji, len)) = romaji_here(&hira, i) {
                    out.push_str(&romaji);
                    if let Some(v) = romaji.chars().rev().find(|c| "aiueo".contains(*c)) {
                        last_vowel = Some(v);
                    }
                    i += len;
                } else {
                    out.push(c);
                    i += 1;
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 漢数字
// ---------------------------------------------------------------------------

/// 漢数字 1 文字の数値。
fn kanji_digit(c: char) -> Option<i64> {
    Some(match c {
        '〇' | '零' => 0,
        '一' | '壱' => 1,
        '二' | '弐' => 2,
        '三' | '参' => 3,
        '四' | '肆' => 4,
        '五' | '伍' => 5,
        '六' | '陸' => 6,
        '七' | '漆' => 7,
        '八' | '捌' => 8,
        '九' | '玖' => 9,
        _ => return None,
    })
}

/// 十・百・千。
fn small_unit(c: char) -> Option<i64> {
    Some(match c {
        '十' | '拾' => 10,
        '百' => 100,
        '千' => 1000,
        _ => return None,
    })
}

/// 万・億・兆・京。
fn large_unit(c: char) -> Option<i64> {
    Some(match c {
        '万' => 10_000,
        '億' => 100_000_000,
        '兆' => 1_000_000_000_000,
        '京' => 10_000_000_000_000_000,
        _ => return None,
    })
}

/// 漢数字（アラビア数字混在可）を整数へ。無効なら NULL。
fn kanji_number_to_int(text: &str) -> Option<i64> {
    let mut total: i64 = 0;
    let mut section: i64 = 0; // 万千百十までの合計
    let mut number: i64 = 0; // 単位待ちの数字
    let mut saw = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '廿' => {
                section = section.saturating_add(20);
                saw = true;
            }
            '卅' => {
                section = section.saturating_add(30);
                saw = true;
            }
            _ => {
                if let Some(d) = c.to_digit(10) {
                    // 連続するアラビア数字をまとめる。
                    let mut n = i64::from(d);
                    while let Some(&next) = chars.peek() {
                        if let Some(nd) = next.to_digit(10) {
                            n = n.saturating_mul(10).saturating_add(i64::from(nd));
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    number = n;
                    saw = true;
                } else if let Some(d) = kanji_digit(c) {
                    number = d;
                    saw = true;
                } else if let Some(u) = small_unit(c) {
                    if number == 0 {
                        number = 1;
                    }
                    section = section.saturating_add(number.saturating_mul(u));
                    number = 0;
                    saw = true;
                } else {
                    let u = large_unit(c)?;
                    let value = section.saturating_add(number);
                    total = total.saturating_add(value.saturating_mul(u));
                    section = 0;
                    number = 0;
                    saw = true;
                }
            }
        }
    }
    if !saw {
        return None;
    }
    Some(total.saturating_add(section).saturating_add(number))
}

/// 0-9 の漢数字。
fn kanji_digit_char(d: u32) -> char {
    match d {
        1 => '一',
        2 => '二',
        3 => '三',
        4 => '四',
        5 => '五',
        6 => '六',
        7 => '七',
        8 => '八',
        9 => '九',
        _ => '〇',
    }
}

/// 1..=9999 を漢数字へ。
fn group_to_kanji(mut n: u32) -> String {
    let mut out = String::new();
    let places: [(u32, Option<char>); 4] = [
        (1000, Some('千')),
        (100, Some('百')),
        (10, Some('十')),
        (1, None),
    ];
    for (value, unit) in places {
        let d = n / value;
        n %= value;
        if d == 0 {
            continue;
        }
        match unit {
            Some(u) => {
                // 「一十」ではなく「十」。
                if d != 1 {
                    out.push(kanji_digit_char(d));
                }
                out.push(u);
            }
            None => out.push(kanji_digit_char(d)),
        }
    }
    out
}

/// 整数を漢数字へ。負数は半角 '-' を前置、0 は '零'。
fn int_to_kanji_number(value: i64) -> String {
    if value == 0 {
        return "零".to_string();
    }
    let v = value.unsigned_abs();
    let mut out = String::new();
    if value < 0 {
        out.push('-');
    }
    let units: [(u64, &str); 5] = [
        (10_000_000_000_000_000, "京"),
        (1_000_000_000_000, "兆"),
        (100_000_000, "億"),
        (10_000, "万"),
        (1, ""),
    ];
    for (unit, name) in units {
        let group = (v / unit) % 10_000;
        if group == 0 {
            continue;
        }
        out.push_str(&group_to_kanji(group as u32));
        out.push_str(name);
    }
    out
}

// ---------------------------------------------------------------------------
// 元号
// ---------------------------------------------------------------------------

/// 元号と年から西暦へ。未知の元号は NULL。
fn era_to_year(era: &str, year: i64) -> Option<i64> {
    let base = match era.trim() {
        "令和" => 2018,
        "平成" => 1988,
        "昭和" => 1925,
        "大正" => 1911,
        "明治" => 1867,
        _ => return None,
    };
    Some(base + year)
}

/// 西暦から元号へ（年単位の近似。改元日は考慮しない）。
fn year_to_era(year: i64) -> Option<String> {
    let (name, base) = if year >= 2019 {
        ("令和", 2018)
    } else if year >= 1989 {
        ("平成", 1988)
    } else if year >= 1926 {
        ("昭和", 1925)
    } else if year >= 1912 {
        ("大正", 1911)
    } else if year >= 1868 {
        ("明治", 1867)
    } else {
        return None;
    };
    Some(format!("{}{}", name, year - base))
}

// ---------------------------------------------------------------------------
// かな補助
// ---------------------------------------------------------------------------

/// 1 文字の仮名が属する行。仮名でなければ NULL。
fn kana_row(kana: &str) -> Option<String> {
    let c = kana.chars().next()?;
    // カタカナはひらがなへ寄せる。
    let c = match c {
        '\u{30A1}'..='\u{30F6}' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c,
    };
    let row = match c as u32 {
        0x3041..=0x304A | 0x3094 => "あ行",
        0x304B..=0x3054 => "か行",
        0x3055..=0x305E => "さ行",
        0x305F..=0x3069 => "た行",
        0x306A..=0x306E => "な行",
        0x306F..=0x307D => "は行",
        0x307E..=0x3082 => "ま行",
        0x3083..=0x3088 => "や行",
        0x3089..=0x308D => "ら行",
        0x308E..=0x3093 => "わ行",
        // 長音は母音の行に含める。
        0x30FC => "あ行",
        _ => return None,
    };
    Some(row.to_string())
}

/// 濁点・半濁点を外す。
fn dakuten_remove(text: &str) -> String {
    text.chars()
        .filter_map(|c| {
            let base = match c {
                'が' => 'か',
                'ぎ' => 'き',
                'ぐ' => 'く',
                'げ' => 'け',
                'ご' => 'こ',
                'ざ' => 'さ',
                'じ' => 'し',
                'ず' => 'す',
                'ぜ' => 'せ',
                'ぞ' => 'そ',
                'だ' => 'た',
                'ぢ' => 'ち',
                'づ' => 'つ',
                'で' => 'て',
                'ど' => 'と',
                'ば' => 'は',
                'び' => 'ひ',
                'ぶ' => 'ふ',
                'べ' => 'へ',
                'ぼ' => 'ほ',
                'ぱ' => 'は',
                'ぴ' => 'ひ',
                'ぷ' => 'ふ',
                'ぺ' => 'へ',
                'ぽ' => 'ほ',
                'ゔ' => 'う',
                'ガ' => 'カ',
                'ギ' => 'キ',
                'グ' => 'ク',
                'ゲ' => 'ケ',
                'ゴ' => 'コ',
                'ザ' => 'サ',
                'ジ' => 'シ',
                'ズ' => 'ス',
                'ゼ' => 'セ',
                'ゾ' => 'ソ',
                'ダ' => 'タ',
                'ヂ' => 'チ',
                'ヅ' => 'ツ',
                'デ' => 'テ',
                'ド' => 'ト',
                'バ' => 'ハ',
                'ビ' => 'ヒ',
                'ブ' => 'フ',
                'ベ' => 'ヘ',
                'ボ' => 'ホ',
                'パ' => 'ハ',
                'ピ' => 'ヒ',
                'プ' => 'フ',
                'ペ' => 'ヘ',
                'ポ' => 'ホ',
                'ヴ' => 'ウ',
                'ヷ' => 'ワ',
                'ヸ' => 'ヰ',
                'ヹ' => 'ヱ',
                'ヺ' => 'ヲ',
                '゛' | '゜' | 'ﾞ' | 'ﾟ' => return None,
                other => other,
            };
            Some(base)
        })
        .collect()
}

/// モーラ数。小書きのゃゅょは前と合わせて 1、っ・ん・ー は 1。
fn kana_mora_count(text: &str) -> i64 {
    let mut count = 0i64;
    for c in text.chars() {
        let small = matches!(c, 'ゃ' | 'ゅ' | 'ょ' | 'ャ' | 'ュ' | 'ョ');
        if small && count > 0 {
            continue;
        }
        count += 1;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kana_conversion_round_trip() {
        let original = "あいうえおかきくけこゔ";
        let kata = hiragana_to_katakana(original);
        assert_eq!(kata, "アイウエオカキクケコヴ");
        assert_eq!(katakana_to_hiragana(&kata), original);
        // 長音・句読点はそのまま。
        assert_eq!(hiragana_to_katakana("あー、。"), "アー、。");
    }

    #[test]
    fn zenkaku_hankaku_round_trip() {
        let original = "ＡＢＣ　１２３　カタカナ";
        let half = zenkaku_to_hankaku(original);
        assert_eq!(half, "ABC 123 ｶﾀｶﾅ");
        assert_eq!(hankaku_to_zenkaku(&half), original);
    }

    #[test]
    fn hankaku_kana_composition() {
        assert_eq!(half_kana_to_zenkaku("ｶﾞﾊﾟ"), "ガパ");
        assert_eq!(half_kana_to_zenkaku("ABCｶﾞ"), "ABCガ");
        assert_eq!(half_kana_to_zenkaku("ｳﾞ"), "ヴ");
    }

    #[test]
    fn romaji_basics() {
        assert_eq!(to_romaji("きゃく"), "kyaku");
        assert_eq!(to_romaji("しちつふじ"), "shichitsufuji");
        assert_eq!(to_romaji("がっこう"), "gakkou");
        assert_eq!(to_romaji("おー"), "oo");
        assert_eq!(to_romaji("しんよう"), "shin'you");
        assert_eq!(to_romaji("カタカナ"), "katakana");
    }

    #[test]
    fn kanji_numbers() {
        assert_eq!(kanji_number_to_int("一万二千三百四十五"), Some(12345));
        assert_eq!(kanji_number_to_int("三百"), Some(300));
        assert_eq!(kanji_number_to_int("12万"), Some(120000));
        assert_eq!(kanji_number_to_int("十"), Some(10));
        assert_eq!(kanji_number_to_int("廿"), Some(20));
        assert_eq!(kanji_number_to_int("廿五"), Some(25));
        assert_eq!(kanji_number_to_int("壱万"), Some(10000));
        assert_eq!(kanji_number_to_int("abc"), None);
        assert_eq!(kanji_number_to_int(""), None);
    }

    #[test]
    fn int_to_kanji_and_back() {
        for n in [0i64, 1, 10, 100, 300, 12345, 100000, 1234567890, 10001] {
            let kanji = int_to_kanji_number(n);
            if n == 0 {
                assert_eq!(kanji, "零");
            }
            assert_eq!(kanji_number_to_int(&kanji), Some(n), "{kanji}");
        }
        assert_eq!(int_to_kanji_number(12345), "一万二千三百四十五");
        assert_eq!(int_to_kanji_number(10), "十");
        assert_eq!(int_to_kanji_number(100000), "十万");
        assert_eq!(int_to_kanji_number(-5), "-五");
    }

    #[test]
    fn era_conversions() {
        assert_eq!(era_to_year("令和", 3), Some(2021));
        assert_eq!(era_to_year("平成", 1), Some(1989));
        assert_eq!(era_to_year("昭和", 1), Some(1926));
        assert_eq!(era_to_year("未知", 1), None);
        assert_eq!(year_to_era(2021).as_deref(), Some("令和3"));
        assert_eq!(year_to_era(1989).as_deref(), Some("平成1"));
        // 明治は 1868 年開始なので、1900 年は明治 33 年。
        assert_eq!(year_to_era(1900).as_deref(), Some("明治33"));
        assert_eq!(year_to_era(1800), None);
    }

    #[test]
    fn kana_helpers() {
        assert_eq!(kana_row("あ").as_deref(), Some("あ行"));
        assert_eq!(kana_row("ガ").as_deref(), Some("か行"));
        assert_eq!(kana_row("ん").as_deref(), Some("わ行"));
        assert_eq!(kana_row("a"), None);
        assert_eq!(dakuten_remove("がぱヴ"), "かはウ");
        assert_eq!(kana_mora_count("きゃく"), 2);
        assert_eq!(kana_mora_count("がっこう"), 4);
        assert_eq!(kana_mora_count("しんぶん"), 4);
    }
}
