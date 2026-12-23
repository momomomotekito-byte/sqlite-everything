//! 行列計算の SQL 関数群。
//!
//! 行列は JSON の 2 次元配列文字列（例 `'[[1,2],[3,4]]'`）で受け渡しし、
//! ベクトルは 1 次元配列文字列（例 `'[1,2,3]'`）で受け渡す。結果も同じ
//! JSON 形式で返す。
//!
//! - `mat_mul(a, b)`: 行列積。次元が合わなければ NULL。
//! - `mat_add(a, b)`: 同じ形の行列の和。
//! - `mat_scale(a, k)`: 各要素を `k` 倍。
//! - `mat_transpose(a)`: 転置。
//! - `mat_trace(a)`: トレース（正方行列のみ、それ以外は NULL）。
//! - `mat_det(a)`: 行列式（部分ピボット付きガウス消去、非正方は NULL）。
//! - `mat_inverse(a)`: 逆行列（ガウス・ジョルダン、特異行列は NULL）。
//! - `mat_solve(a, b)`: `A x = b` を解く（`b` は 1 次元配列）。
//! - `mat_rank(a)`: 数値ランク（許容誤差 `1e-9 * max_abs`）。
//! - `mat_identity(n)`: `n x n` の単位行列。
//! - `mat_outer(a, b)`: 1 次元ベクトル同士の外積。
//! - `mat_norm(a)`: フロベニウスノルム。
//! - `mat_pow(a, k)`: 正方行列の `k` 乗（繰り返し二乗法、負なら逆行列）。
//! - `mat_shape(a)`: `'rows x cols'`（例 `'2x3'`）。
//!
//! JSON の解析失敗・非数値要素・空行列・形の不一致はすべて NULL を返し、
//! パニックしない。

use rusqlite::types::Value;
use rusqlite::{functions::Context, Connection};

use crate::util::{flags, opt_s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("mat_mul", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => json_matrix2(parse_matrix(&a), parse_matrix(&b), mul),
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_add", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => json_matrix2(parse_matrix(&a), parse_matrix(&b), add),
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_scale", 2, flags(), |ctx| {
        let a = opt_s(ctx, 0)?;
        let k = ctx.get::<Option<f64>>(1)?;
        Ok(match (a, k) {
            (Some(a), Some(k)) if k.is_finite() => {
                parse_matrix(&a).and_then(|m| json_matrix(Some(scale(&m, k))))
            }
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_transpose", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| transpose(&m))
            .and_then(|m| json_matrix(Some(m))))
    })?;
    db.create_scalar_function("mat_trace", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| trace(&m))
            .and_then(finite))
    })?;
    db.create_scalar_function("mat_det", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| det(&m))
            .and_then(finite))
    })?;
    db.create_scalar_function("mat_inverse", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| inverse(&m))
            .and_then(|m| json_matrix(Some(m))))
    })?;
    db.create_scalar_function("mat_solve", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => parse_matrix(&a)
                .zip(parse_vector(&b))
                .and_then(|(a, b)| solve(&a, &b))
                .map(|x| vector_json(&x)),
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_rank", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| rank(&m)))
    })?;
    db.create_scalar_function("mat_identity", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)?.and_then(identity_json))
    })?;
    db.create_scalar_function("mat_outer", 2, flags(), |ctx| {
        Ok(match (opt_s(ctx, 0)?, opt_s(ctx, 1)?) {
            (Some(a), Some(b)) => parse_vector(&a)
                .zip(parse_vector(&b))
                .map(|(a, b)| to_json(&outer(&a, &b))),
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_norm", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?
            .and_then(|a| parse_matrix(&a))
            .and_then(|m| norm(&m))
            .and_then(finite))
    })?;
    db.create_scalar_function("mat_pow", 2, flags(), |ctx| {
        let a = opt_s(ctx, 0)?;
        let k = int_arg(ctx, 1)?;
        Ok(match (a, k) {
            (Some(a), Some(k)) => parse_matrix(&a)
                .and_then(|m| pow(&m, k))
                .and_then(|m| json_matrix(Some(m))),
            _ => None,
        })
    })?;
    db.create_scalar_function("mat_shape", 1, flags(), |ctx| {
        Ok(opt_s(ctx, 0)?.and_then(|a| shape(&a)))
    })?;
    Ok(())
}

/// INTEGER 引数（REAL の整数値や数値文字列も受け付ける）。NULL は `None`。
fn int_arg(ctx: &Context<'_>, i: usize) -> rusqlite::Result<Option<i64>> {
    Ok(match ctx.get::<Value>(i)? {
        Value::Null => None,
        Value::Integer(v) => Some(v),
        Value::Real(v)
            if v.is_finite()
                && v.fract() == 0.0
                && v >= i64::MIN as f64
                && v <= i64::MAX as f64 =>
        {
            Some(v as i64)
        }
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    })
}

fn finite(v: f64) -> Option<f64> {
    v.is_finite().then_some(v)
}

/// 2 次元配列 JSON を行列として解析する。空・不揃い・非数値は `None`。
fn parse_matrix(text: &str) -> Option<Vec<Vec<f64>>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let rows = value.as_array()?;
    if rows.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut width = None;
    for row in rows {
        let row = row.as_array()?;
        if row.is_empty() {
            return None;
        }
        if let Some(w) = width {
            if w != row.len() {
                return None;
            }
        } else {
            width = Some(row.len());
        }
        let mut cells = Vec::with_capacity(row.len());
        for cell in row {
            let n = cell.as_f64()?;
            if !n.is_finite() {
                return None;
            }
            cells.push(n);
        }
        out.push(cells);
    }
    Some(out)
}

/// 1 次元配列 JSON をベクトルとして解析する。空・非数値は `None`。
fn parse_vector(text: &str) -> Option<Vec<f64>> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let items = value.as_array()?;
    if items.is_empty() {
        return None;
    }
    items
        .iter()
        .map(|item| item.as_f64().filter(|n| n.is_finite()))
        .collect()
}

fn is_square(m: &[Vec<f64>]) -> bool {
    !m.is_empty() && m.iter().all(|row| row.len() == m.len())
}

fn max_abs(m: &[Vec<f64>]) -> f64 {
    m.iter().flatten().fold(0.0f64, |acc, v| acc.max(v.abs()))
}

/// 数値を JSON として短く整形する（整数は小数点なし、`-0` は `0`）。
fn fmt_num(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn to_json(m: &[Vec<f64>]) -> String {
    let rows: Vec<String> = m
        .iter()
        .map(|row| {
            let cells: Vec<String> = row.iter().map(|v| fmt_num(*v)).collect();
            format!("[{}]", cells.join(","))
        })
        .collect();
    format!("[{}]", rows.join(","))
}

fn vector_json(v: &[f64]) -> String {
    let cells: Vec<String> = v.iter().map(|x| fmt_num(*x)).collect();
    format!("[{}]", cells.join(","))
}

/// 有限値のみを含む行列だけを JSON にする（オーバーフローした inf/NaN は NULL）。
fn json_matrix(m: Option<Vec<Vec<f64>>>) -> Option<String> {
    m.filter(|m| m.iter().flatten().all(|v| v.is_finite()))
        .map(|m| to_json(&m))
}

/// 2 つの行列をまとめる演算の型。
type MatrixOp = fn(&[Vec<f64>], &[Vec<f64>]) -> Option<Vec<Vec<f64>>>;

/// 2 つの解析済み行列を `f` でまとめ、有限値なら JSON にする。
fn json_matrix2(a: Option<Vec<Vec<f64>>>, b: Option<Vec<Vec<f64>>>, f: MatrixOp) -> Option<String> {
    json_matrix(f(&a?, &b?))
}

fn identity(n: usize) -> Vec<Vec<f64>> {
    (0..n)
        .map(|i| (0..n).map(|j| if i == j { 1.0 } else { 0.0 }).collect())
        .collect()
}

fn identity_json(n: i64) -> Option<String> {
    // 巨大な n でメモリを食い尽くさないよう上限を設ける。
    if !(0..=1000).contains(&n) {
        return None;
    }
    Some(to_json(&identity(n as usize)))
}

// ---------------------------------------------------------------------------
// 基本演算（解析済みの行列を受ける）
// ---------------------------------------------------------------------------

fn mul(a: &[Vec<f64>], b: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    if a.is_empty() || b.is_empty() || a[0].len() != b.len() {
        return None;
    }
    let inner = b.len();
    let cols = b[0].len();
    let mut out = vec![vec![0.0; cols]; a.len()];
    for (i, row) in a.iter().enumerate() {
        if row.len() != inner {
            return None;
        }
        for (k, &v) in row.iter().enumerate() {
            if v == 0.0 {
                continue;
            }
            for (j, &bv) in b[k].iter().enumerate() {
                out[i][j] += v * bv;
            }
        }
    }
    Some(out)
}

fn add(a: &[Vec<f64>], b: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    if a.len() != b.len() {
        return None;
    }
    a.iter()
        .zip(b)
        .map(|(ra, rb)| {
            if ra.len() != rb.len() {
                return None;
            }
            Some(ra.iter().zip(rb).map(|(x, y)| x + y).collect())
        })
        .collect()
}

fn scale(a: &[Vec<f64>], k: f64) -> Vec<Vec<f64>> {
    a.iter()
        .map(|row| row.iter().map(|v| v * k).collect())
        .collect()
}

fn transpose(a: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    let cols = a.first()?.len();
    let mut out = vec![Vec::with_capacity(a.len()); cols];
    for row in a {
        if row.len() != cols {
            return None;
        }
        for (j, &v) in row.iter().enumerate() {
            out[j].push(v);
        }
    }
    Some(out)
}

fn trace(m: &[Vec<f64>]) -> Option<f64> {
    if !is_square(m) {
        return None;
    }
    Some((0..m.len()).map(|i| m[i][i]).sum())
}

fn norm(m: &[Vec<f64>]) -> Option<f64> {
    Some(m.iter().flatten().map(|v| v * v).sum::<f64>().sqrt())
}

fn shape(text: &str) -> Option<String> {
    let m = parse_matrix(text)?;
    Some(format!("{}x{}", m.len(), m[0].len()))
}

fn outer(a: &[f64], b: &[f64]) -> Vec<Vec<f64>> {
    a.iter()
        .map(|&x| b.iter().map(|&y| x * y).collect())
        .collect()
}

// ---------------------------------------------------------------------------
// 分解系
// ---------------------------------------------------------------------------

fn det(m: &[Vec<f64>]) -> Option<f64> {
    if !is_square(m) {
        return None;
    }
    let n = m.len();
    let mut a = m.to_vec();
    let mut det = 1.0;
    for col in 0..n {
        let mut pivot = col;
        for r in col + 1..n {
            if a[r][col].abs() > a[pivot][col].abs() {
                pivot = r;
            }
        }
        if a[pivot][col] == 0.0 {
            return Some(0.0);
        }
        if pivot != col {
            a.swap(pivot, col);
            det = -det;
        }
        let p = a[col][col];
        det *= p;
        for r in col + 1..n {
            let factor = a[r][col] / p;
            if factor == 0.0 {
                continue;
            }
            for c in col..n {
                a[r][c] -= factor * a[col][c];
            }
        }
    }
    Some(det)
}

fn inverse(m: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    if !is_square(m) {
        return None;
    }
    let n = m.len();
    let magnitude = max_abs(m);
    if magnitude == 0.0 {
        return None;
    }
    let eps = magnitude * 1e-12;
    // [A | I] を作り、ガウス・ジョルダンで左半分を単位行列にする。
    let mut a: Vec<Vec<f64>> = m
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut r = row.clone();
            r.extend((0..n).map(|j| if i == j { 1.0 } else { 0.0 }));
            r
        })
        .collect();
    for col in 0..n {
        let mut pivot = col;
        for r in col + 1..n {
            if a[r][col].abs() > a[pivot][col].abs() {
                pivot = r;
            }
        }
        if a[pivot][col].abs() <= eps {
            return None;
        }
        if pivot != col {
            a.swap(pivot, col);
        }
        let p = a[col][col];
        for cell in a[col].iter_mut() {
            *cell /= p;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = a[r][col];
            if factor == 0.0 {
                continue;
            }
            for c in 0..2 * n {
                a[r][c] -= factor * a[col][c];
            }
        }
    }
    Some(a.into_iter().map(|row| row[n..].to_vec()).collect())
}

fn solve(a: &[Vec<f64>], b: &[f64]) -> Option<Vec<f64>> {
    if !is_square(a) || b.len() != a.len() {
        return None;
    }
    let n = a.len();
    let magnitude = max_abs(a);
    if magnitude == 0.0 {
        return None;
    }
    let eps = magnitude * 1e-12;
    let mut m: Vec<Vec<f64>> = a
        .iter()
        .zip(b)
        .map(|(row, &v)| {
            let mut r = row.clone();
            r.push(v);
            r
        })
        .collect();
    for col in 0..n {
        let mut pivot = col;
        for r in col + 1..n {
            if m[r][col].abs() > m[pivot][col].abs() {
                pivot = r;
            }
        }
        if m[pivot][col].abs() <= eps {
            return None;
        }
        if pivot != col {
            m.swap(pivot, col);
        }
        let p = m[col][col];
        for cell in &mut m[col][col..=n] {
            *cell /= p;
        }
        for r in 0..n {
            if r == col {
                continue;
            }
            let factor = m[r][col];
            if factor == 0.0 {
                continue;
            }
            for c in col..=n {
                m[r][c] -= factor * m[col][c];
            }
        }
    }
    Some(m.into_iter().map(|row| row[n]).collect())
}

fn rank(m: &[Vec<f64>]) -> Option<i64> {
    if m.is_empty() || m[0].is_empty() {
        return None;
    }
    let cols = m[0].len();
    if m.iter().any(|row| row.len() != cols) {
        return None;
    }
    let magnitude = max_abs(m);
    let eps = if magnitude == 0.0 {
        0.0
    } else {
        1e-9 * magnitude
    };
    let mut a = m.to_vec();
    let rows = a.len();
    let mut rank_count = 0;
    let mut col = 0;
    while rank_count < rows && col < cols {
        let mut pivot = rank_count;
        for r in rank_count + 1..rows {
            if a[r][col].abs() > a[pivot][col].abs() {
                pivot = r;
            }
        }
        if a[pivot][col].abs() <= eps {
            col += 1;
            continue;
        }
        a.swap(pivot, rank_count);
        let p = a[rank_count][col];
        for r in rank_count + 1..rows {
            let factor = a[r][col] / p;
            if factor == 0.0 {
                continue;
            }
            for c in col..cols {
                a[r][c] -= factor * a[rank_count][c];
            }
        }
        rank_count += 1;
        col += 1;
    }
    Some(rank_count as i64)
}

fn pow(m: &[Vec<f64>], k: i64) -> Option<Vec<Vec<f64>>> {
    if !is_square(m) {
        return None;
    }
    if k < 0 {
        let inverse = inverse(m)?;
        return pow(&inverse, k.checked_neg()?);
    }
    let mut result = identity(m.len());
    let mut base = m.to_vec();
    let mut e = k as u64;
    while e > 0 {
        if e & 1 == 1 {
            result = mul(&result, &base)?;
        }
        e >>= 1;
        if e > 0 {
            base = mul(&base, &base)?;
        }
    }
    Some(result)
}

// ---------------------------------------------------------------------------
// テスト
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn m(text: &str) -> Vec<Vec<f64>> {
        parse_matrix(text).unwrap()
    }

    fn approx(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn multiply_matrices() {
        let a = m("[[1,2],[3,4]]");
        let b = m("[[5,6],[7,8]]");
        assert_eq!(to_json(&mul(&a, &b).unwrap()), "[[19,22],[43,50]]");
        // 次元不一致は NULL。
        assert!(mul(&m("[[1,2]]"), &m("[[1,2]]")).is_none());
        // 非数値要素は NULL。
        assert!(parse_matrix("[[1,\"x\"]]").is_none());
        // 空行列は NULL。
        assert!(parse_matrix("[]").is_none());
        assert!(parse_matrix("[[],[]]").is_none());
    }

    #[test]
    fn inverse_and_determinant_2x2() {
        let a = m("[[4,7],[2,6]]");
        assert!(approx(det(&a).unwrap(), 10.0));
        let inv = inverse(&a).unwrap();
        assert!(approx(inv[0][0], 0.6));
        assert!(approx(inv[0][1], -0.7));
        assert!(approx(inv[1][0], -0.2));
        assert!(approx(inv[1][1], 0.4));
        // A * A^-1 は単位行列。
        let product = mul(&a, &inv).unwrap();
        for (i, row) in product.iter().enumerate() {
            for (j, &value) in row.iter().enumerate() {
                assert!(approx(value, if i == j { 1.0 } else { 0.0 }));
            }
        }
        // 特異行列は逆行列 NULL、行列式 0。
        let singular = m("[[1,2],[2,4]]");
        assert!(inverse(&singular).is_none());
        assert_eq!(det(&singular), Some(0.0));
        // 非正方は NULL。
        assert!(inverse(&m("[[1,2,3],[4,5,6]]")).is_none());
        assert!(det(&m("[[1,2,3],[4,5,6]]")).is_none());
    }

    #[test]
    fn solve_linear_system() {
        // 2x + y = 5, x - y = 1  ->  x = 2, y = 1
        let x = solve(&m("[[2,1],[1,-1]]"), &[5.0, 1.0]).unwrap();
        assert!(approx(x[0], 2.0));
        assert!(approx(x[1], 1.0));
        // 3x3: 単位行列なら b がそのまま解。
        let x = solve(&m("[[1,0,0],[0,1,0],[0,0,1]]"), &[3.0, 4.0, 5.0]).unwrap();
        assert_eq!(x, vec![3.0, 4.0, 5.0]);
        // 特異系は NULL。
        assert!(solve(&m("[[1,1],[1,1]]"), &[1.0, 2.0]).is_none());
        // b の長さが違えば NULL。
        assert!(solve(&m("[[1,0],[0,1]]"), &[1.0, 2.0, 3.0]).is_none());
    }

    #[test]
    fn power_is_idempotent() {
        let a = m("[[1,1],[0,1]]");
        // k = 0 は単位行列、k = 1 は元の行列。
        assert_eq!(pow(&a, 0).unwrap(), identity(2));
        assert_eq!(pow(&a, 1).unwrap(), a);
        // [[1,1],[0,1]]^3 = [[1,3],[0,1]]
        assert_eq!(pow(&a, 3).unwrap(), m("[[1,3],[0,1]]"));
        // 負の指数は逆行列の累乗。
        assert_eq!(pow(&a, -1).unwrap(), m("[[1,-1],[0,1]]"));
        // 非正方は NULL。
        assert!(pow(&m("[[1,2,3],[4,5,6]]"), 2).is_none());
    }

    #[test]
    fn rank_trace_shape_norm() {
        assert_eq!(rank(&m("[[1,2],[2,4]]")), Some(1));
        assert_eq!(rank(&m("[[1,2],[3,4]]")), Some(2));
        // 1e-9 * max_abs の許容誤差でほぼ従属な行は 1 ランク扱い。
        assert_eq!(rank(&m("[[1,1],[1,1.0000000001]]")), Some(1));
        assert!(approx(trace(&m("[[1,2],[3,4]]")).unwrap(), 5.0));
        assert!(trace(&m("[[1,2,3],[4,5,6]]")).is_none());
        assert_eq!(shape("[[1,2,3],[4,5,6]]").as_deref(), Some("2x3"));
        assert_eq!(shape("[1,2,3]"), None);
        assert!(approx(norm(&m("[[3,4]]")).unwrap(), 5.0));
    }

    #[test]
    fn identity_and_outer() {
        assert_eq!(identity_json(2).as_deref(), Some("[[1,0],[0,1]]"));
        assert!(identity_json(-1).is_none());
        assert_eq!(to_json(&outer(&[1.0, 2.0], &[3.0, 4.0])), "[[3,4],[6,8]]");
    }
}
