//! 発展的なグラフアルゴリズム（JSON エッジリスト）。
//!
//! 頂点番号は `0..n-1`。`n` は INTEGER 引数で、`n < 1` や範囲外の頂点を含む
//! エッジ、JSON として不正なエッジは NULL を返す。空のエッジ配列 `[]` は許容
//! する。エッジは JSON 文字列として受け取る:
//!
//! - 重みなしペア: `[[u,v],...]`
//! - 重み付き/容量トリプル: `[[u,v,w],...]`
//!
//! 関数一覧:
//!
//! - `graph_scc(n, edges)`: 有向グラフの強連結成分（Tarjan）。各成分は頂点
//!   昇順、成分は最小頂点昇順。孤立点も含めて全頂点を出力する。
//! - `graph_bridges(n, edges)`: 無向グラフ（多重辺は区別）の橋
//!   `[[u,v],...]`。各辺は `u <= v` に正規化し昇順。
//! - `graph_articulation_points(n, edges)`: 無向グラフの関節点の昇順配列。
//! - `graph_bellman_ford(n, edges, src)`: 重み付き有向グラフの単一始点最短
//!   距離。到達不能は `null`、負閉路があれば NULL（SQL の NULL）。
//! - `graph_floyd_warshall(n, edges)`: 重み付き有向グラフの全点対最短距離
//!   （2 次元配列、到達不能は `null`）。
//! - `graph_mst(n, edges)`: 無向重み付きグラフの最小全域木
//!   `{"weight":..,"edges":[[u,v,w],...]}`。非連結なら最小全域森。
//! - `graph_max_flow(n, edges, s, t)`: 有向容量グラフの最大フロー
//!   （Edmonds-Karp）。容量は非負整数。
//! - `graph_bipartite_match(n_left, n_right, edges)`: 二部グラフ
//!   `[[l,r],...]` の最大マッチング数（Kuhn）。`n_left`/`n_right` は 0 以上。
//! - `graph_betweenness(n, edges)`: 無向・重みなしの媒介中心性（Brandes）。
//!   無向グラフなので各最短経路の二重カウントを 2 で割る。
//! - `graph_closeness(n, edges)`: 近接中心性。到達可能数 `k`（自分を含む）、
//!   距離和 `d` として `(k-1)/d`。到達不能点がある場合は
//!   `(k-1)/(n-1)` を掛けて薄める。
//! - `graph_diameter(n, edges)`: 無向・重みなしで、連結成分内の最長最短
//!   距離（成分間は無視）。
//! - `graph_coloring(n, edges)`: 次数降順（同次数は頂点番号昇順）の貪欲彩色。
//!   返り値は頂点ごとの色番号（0 始まり）。
//! - `graph_transitive_closure(n, edges)`: 有向グラフの到達可能性を表す
//!   2 次元 0/1 配列（反射的閉包を含む、つまり `i -> i` は常に 1）。

use std::collections::VecDeque;

use rusqlite::Connection;
use serde_json::Value;

use crate::util::{flags, int, s};

pub fn register(db: &Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("graph_scc", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| scc(n, &edges)))
    })?;
    db.create_scalar_function("graph_bridges", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| bridges(n, &edges)))
    })?;
    db.create_scalar_function("graph_articulation_points", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| articulation_points(n, &edges)))
    })?;
    db.create_scalar_function("graph_bellman_ford", 3, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        let src = int(ctx, 2)?;
        Ok(parse_n(n).and_then(|n| {
            let src = usize::try_from(src).ok()?;
            bellman_ford(n, &edges, src)
        }))
    })?;
    db.create_scalar_function("graph_floyd_warshall", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| floyd_warshall(n, &edges)))
    })?;
    db.create_scalar_function("graph_mst", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| mst(n, &edges)))
    })?;
    db.create_scalar_function("graph_max_flow", 4, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        let source = int(ctx, 2)?;
        let sink = int(ctx, 3)?;
        Ok(parse_n(n).and_then(|n| {
            let source = usize::try_from(source).ok()?;
            let sink = usize::try_from(sink).ok()?;
            max_flow(n, &edges, source, sink)
        }))
    })?;
    db.create_scalar_function("graph_bipartite_match", 3, flags(), |ctx| {
        let left = int(ctx, 0)?;
        let right = int(ctx, 1)?;
        let edges = s(ctx, 2)?;
        Ok(parse_count(left).and_then(|left| {
            let right = parse_count(right)?;
            bipartite_match(left, right, &edges)
        }))
    })?;
    db.create_scalar_function("graph_betweenness", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| betweenness(n, &edges)))
    })?;
    db.create_scalar_function("graph_closeness", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| closeness(n, &edges)))
    })?;
    db.create_scalar_function("graph_diameter", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| diameter(n, &edges)))
    })?;
    db.create_scalar_function("graph_coloring", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| coloring(n, &edges)))
    })?;
    db.create_scalar_function("graph_transitive_closure", 2, flags(), |ctx| {
        let n = int(ctx, 0)?;
        let edges = s(ctx, 1)?;
        Ok(parse_n(n).and_then(|n| transitive_closure(n, &edges)))
    })?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 引数パース
// ---------------------------------------------------------------------------

/// 頂点数: 1 以上のみ有効。
fn parse_n(n: i64) -> Option<usize> {
    usize::try_from(n).ok().filter(|&n| n >= 1)
}

/// 二部グラフの片側頂点数: 0 以上。
fn parse_count(n: i64) -> Option<usize> {
    usize::try_from(n).ok()
}

/// JSON の 2 要素配列を `(u, v)` に分解し、`0..n` の範囲を検証する。
fn parse_pairs(n: usize, edges: &str) -> Option<Vec<(usize, usize)>> {
    let value: Value = serde_json::from_str(edges).ok()?;
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let pair = item.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let u = usize::try_from(pair[0].as_u64()?).ok()?;
        let v = usize::try_from(pair[1].as_u64()?).ok()?;
        if u >= n || v >= n {
            return None;
        }
        out.push((u, v));
    }
    Some(out)
}

/// JSON の 3 要素配列を `(u, v, w)` に分解する。重みは有限の数値。
fn parse_weighted(n: usize, edges: &str) -> Option<Vec<(usize, usize, f64)>> {
    let value: Value = serde_json::from_str(edges).ok()?;
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let triple = item.as_array()?;
        if triple.len() != 3 {
            return None;
        }
        let u = usize::try_from(triple[0].as_u64()?).ok()?;
        let v = usize::try_from(triple[1].as_u64()?).ok()?;
        let w = triple[2].as_f64()?;
        if u >= n || v >= n || !w.is_finite() {
            return None;
        }
        out.push((u, v, w));
    }
    Some(out)
}

/// JSON の 3 要素配列を `(u, v, cap)` に分解する。容量は非負整数。
fn parse_capacity(n: usize, edges: &str) -> Option<Vec<(usize, usize, i64)>> {
    let value: Value = serde_json::from_str(edges).ok()?;
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let triple = item.as_array()?;
        if triple.len() != 3 {
            return None;
        }
        let u = usize::try_from(triple[0].as_u64()?).ok()?;
        let v = usize::try_from(triple[1].as_u64()?).ok()?;
        let cap = triple[2].as_f64()?;
        if u >= n
            || v >= n
            || !cap.is_finite()
            || cap < 0.0
            || cap.fract() != 0.0
            || cap > i64::MAX as f64
        {
            return None;
        }
        out.push((u, v, cap as i64));
    }
    Some(out)
}

/// 二部グラフのエッジ: 左は `0..n_left`、右は `0..n_right`。
fn parse_bipartite(n_left: usize, n_right: usize, edges: &str) -> Option<Vec<(usize, usize)>> {
    let value: Value = serde_json::from_str(edges).ok()?;
    let items = value.as_array()?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let pair = item.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let l = usize::try_from(pair[0].as_u64()?).ok()?;
        let r = usize::try_from(pair[1].as_u64()?).ok()?;
        if l >= n_left || r >= n_right {
            return None;
        }
        out.push((l, r));
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 共通ヘルパ
// ---------------------------------------------------------------------------

/// 数値を JSON 値に変換する。整数値は INTEGER として出力する。
fn num_value(x: f64) -> Value {
    if x.is_finite() && x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_992.0 {
        Value::from(x as i64)
    } else {
        Value::from(x)
    }
}

/// 無向の単純グラフ隣接リスト（自己ループ除去、重複除去、昇順）。
fn undirected_adj(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
    let mut adj = vec![Vec::new(); n];
    for &(u, v) in edges {
        if u == v {
            continue;
        }
        adj[u].push(v);
        adj[v].push(u);
    }
    for neighbours in adj.iter_mut() {
        neighbours.sort_unstable();
        neighbours.dedup();
    }
    adj
}

/// 単一始点 BFS。到達不能は `None`。
fn bfs(adj: &[Vec<usize>], source: usize) -> Vec<Option<usize>> {
    let mut dist = vec![None; adj.len()];
    dist[source] = Some(0);
    let mut queue = VecDeque::new();
    queue.push_back(source);
    while let Some(v) = queue.pop_front() {
        let next = dist[v].unwrap() + 1;
        for &w in &adj[v] {
            if dist[w].is_none() {
                dist[w] = Some(next);
                queue.push_back(w);
            }
        }
    }
    dist
}

/// 素集合データ構造（union-find）。
struct Dsu {
    parent: Vec<usize>,
    rank: Vec<u32>,
}

impl Dsu {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, x: usize) -> usize {
        let mut root = x;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        let mut current = x;
        while self.parent[current] != current {
            let next = self.parent[current];
            self.parent[current] = root;
            current = next;
        }
        root
    }

    fn union(&mut self, a: usize, b: usize) -> bool {
        let (mut a, mut b) = (self.find(a), self.find(b));
        if a == b {
            return false;
        }
        if self.rank[a] < self.rank[b] {
            std::mem::swap(&mut a, &mut b);
        }
        self.parent[b] = a;
        if self.rank[a] == self.rank[b] {
            self.rank[a] += 1;
        }
        true
    }
}

// ---------------------------------------------------------------------------
// 1. 強連結成分（Tarjan、反復版）
// ---------------------------------------------------------------------------

fn scc(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let mut adj = vec![Vec::new(); n];
    for &(u, v) in &edges {
        adj[u].push(v);
    }

    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut components: Vec<Vec<usize>> = Vec::new();
    let mut next_index = 0usize;

    for start in 0..n {
        if index[start] != usize::MAX {
            continue;
        }
        index[start] = next_index;
        low[start] = next_index;
        next_index += 1;
        stack.push(start);
        on_stack[start] = true;

        let mut call: Vec<(usize, usize)> = vec![(start, 0)];
        while let Some(&(v, pos)) = call.last() {
            if pos < adj[v].len() {
                let w = adj[v][pos];
                call.last_mut().unwrap().1 += 1;
                if index[w] == usize::MAX {
                    index[w] = next_index;
                    low[w] = next_index;
                    next_index += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                call.pop();
                if let Some(&(parent, _)) = call.last() {
                    low[parent] = low[parent].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut component = Vec::new();
                    loop {
                        let w = stack.pop().unwrap();
                        on_stack[w] = false;
                        component.push(w);
                        if w == v {
                            break;
                        }
                    }
                    component.sort_unstable();
                    components.push(component);
                }
            }
        }
    }

    components.sort_by_key(|component| component[0]);
    Some(serde_json::json!(components).to_string())
}

// ---------------------------------------------------------------------------
// 2. 橋
// ---------------------------------------------------------------------------

fn bridges(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    for (id, &(u, v)) in edges.iter().enumerate() {
        if u == v {
            continue;
        }
        adj[u].push((v, id));
        adj[v].push((u, id));
    }

    let mut tin = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut timer = 0usize;
    let mut found: Vec<(usize, usize)> = Vec::new();

    for root in 0..n {
        if tin[root] != usize::MAX {
            continue;
        }
        tin[root] = timer;
        low[root] = timer;
        timer += 1;
        // (頂点, 入ってきた辺 ID, 次に見る隣接位置)
        let mut call: Vec<(usize, usize, usize)> = vec![(root, usize::MAX, 0)];
        while let Some(&(v, parent_edge, pos)) = call.last() {
            if pos < adj[v].len() {
                let (w, edge_id) = adj[v][pos];
                call.last_mut().unwrap().2 += 1;
                if edge_id == parent_edge {
                    continue;
                }
                if tin[w] == usize::MAX {
                    tin[w] = timer;
                    low[w] = timer;
                    timer += 1;
                    call.push((w, edge_id, 0));
                } else {
                    low[v] = low[v].min(tin[w]);
                }
            } else {
                call.pop();
                if let Some(&(parent, _, _)) = call.last() {
                    low[parent] = low[parent].min(low[v]);
                    if low[v] > tin[parent] {
                        let (a, b) = edges[parent_edge];
                        found.push((a.min(b), a.max(b)));
                    }
                }
            }
        }
    }

    found.sort_unstable();
    found.dedup();
    Some(serde_json::json!(found).to_string())
}

// ---------------------------------------------------------------------------
// 3. 関節点
// ---------------------------------------------------------------------------

fn articulation_points(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let mut adj = vec![Vec::new(); n];
    for &(u, v) in &edges {
        if u == v {
            continue;
        }
        adj[u].push(v);
        adj[v].push(u);
    }

    let mut tin = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut is_ap = vec![false; n];
    let mut timer = 0usize;

    for root in 0..n {
        if tin[root] != usize::MAX {
            continue;
        }
        tin[root] = timer;
        low[root] = timer;
        timer += 1;
        let mut root_children = 0usize;
        let mut call: Vec<(usize, usize, usize)> = vec![(root, usize::MAX, 0)];
        while let Some(&(v, parent, pos)) = call.last() {
            if pos < adj[v].len() {
                let w = adj[v][pos];
                call.last_mut().unwrap().2 += 1;
                if w == parent {
                    continue;
                }
                if tin[w] == usize::MAX {
                    if v == root {
                        root_children += 1;
                    }
                    tin[w] = timer;
                    low[w] = timer;
                    timer += 1;
                    call.push((w, v, 0));
                } else {
                    low[v] = low[v].min(tin[w]);
                }
            } else {
                call.pop();
                if let Some(&(p, _, _)) = call.last() {
                    low[p] = low[p].min(low[v]);
                    if p != root && low[v] >= tin[p] {
                        is_ap[p] = true;
                    }
                }
            }
        }
        if root_children > 1 {
            is_ap[root] = true;
        }
    }

    let out: Vec<usize> = (0..n).filter(|&v| is_ap[v]).collect();
    Some(serde_json::json!(out).to_string())
}

// ---------------------------------------------------------------------------
// 4. Bellman-Ford
// ---------------------------------------------------------------------------

fn bellman_ford(n: usize, edges: &str, src: usize) -> Option<String> {
    if n < 1 || src >= n {
        return None;
    }
    let edges = parse_weighted(n, edges)?;
    let mut dist = vec![f64::INFINITY; n];
    dist[src] = 0.0;

    for _ in 0..n.saturating_sub(1) {
        let mut changed = false;
        for &(u, v, w) in &edges {
            if dist[u].is_finite() && dist[u] + w < dist[v] {
                dist[v] = dist[u] + w;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    // 負閉路（始点から到達可能）があれば全体を NULL にする。
    for &(u, v, w) in &edges {
        if dist[u].is_finite() && dist[u] + w < dist[v] {
            return None;
        }
    }

    let out: Vec<Value> = dist
        .iter()
        .map(|&d| {
            if d.is_finite() {
                num_value(d)
            } else {
                Value::Null
            }
        })
        .collect();
    Some(Value::Array(out).to_string())
}

// ---------------------------------------------------------------------------
// 5. Floyd-Warshall
// ---------------------------------------------------------------------------

fn floyd_warshall(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_weighted(n, edges)?;
    // Flat n*n matrix: one allocation instead of n, and a contiguous inner loop.
    let mut dist = vec![f64::INFINITY; n * n];
    for i in 0..n {
        dist[i * n + i] = 0.0;
    }
    for &(u, v, w) in &edges {
        let idx = u * n + v;
        if w < dist[idx] {
            dist[idx] = w;
        }
    }

    for k in 0..n {
        let (head, tail) = dist.split_at_mut(k * n);
        let (k_row, tail_after) = tail.split_at_mut(n);
        for row in head
            .chunks_exact_mut(n)
            .chain(tail_after.chunks_exact_mut(n))
        {
            let dik = row[k];
            if !dik.is_finite() {
                continue;
            }
            for j in 0..n {
                let candidate = dik + k_row[j];
                if candidate < row[j] {
                    row[j] = candidate;
                }
            }
        }
        // For i == k, the original algorithm reads `dist[k][j]` fresh on each
        // j, so updates to row k feed back into the sum when dist[k][k] < 0.
        for j in 0..n {
            let dik = k_row[k];
            if !dik.is_finite() {
                break;
            }
            let candidate = dik + k_row[j];
            if candidate < k_row[j] {
                k_row[j] = candidate;
            }
        }
    }

    let out: Vec<Value> = dist
        .chunks_exact(n)
        .map(|row| {
            Value::Array(
                row.iter()
                    .map(|&d| {
                        if d.is_finite() {
                            num_value(d)
                        } else {
                            Value::Null
                        }
                    })
                    .collect(),
            )
        })
        .collect();
    Some(Value::Array(out).to_string())
}

// ---------------------------------------------------------------------------
// 6. 最小全域木（Kruskal）
// ---------------------------------------------------------------------------

fn mst(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_weighted(n, edges)?;
    let mut sorted = edges;
    sorted.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));

    let mut dsu = Dsu::new(n);
    let mut total = 0.0;
    let mut chosen: Vec<Value> = Vec::new();
    for (u, v, w) in sorted {
        if u == v {
            continue;
        }
        if dsu.union(u, v) {
            total += w;
            chosen.push(serde_json::json!([u, v, num_value(w)]));
        }
    }

    Some(serde_json::json!({ "weight": num_value(total), "edges": chosen }).to_string())
}

// ---------------------------------------------------------------------------
// 7. 最大フロー（Edmonds-Karp）
// ---------------------------------------------------------------------------

fn max_flow(n: usize, edges: &str, source: usize, sink: usize) -> Option<i64> {
    if n < 1 || source >= n || sink >= n {
        return None;
    }
    let edges = parse_capacity(n, edges)?;
    if source == sink {
        return Some(0);
    }

    let mut capacity = vec![vec![0i64; n]; n];
    for (u, v, cap) in edges {
        capacity[u][v] = capacity[u][v].saturating_add(cap);
    }

    let mut flow = 0i64;
    loop {
        let mut parent = vec![usize::MAX; n];
        parent[source] = source;
        let mut queue = VecDeque::new();
        queue.push_back(source);
        while let Some(v) = queue.pop_front() {
            if v == sink {
                break;
            }
            for w in 0..n {
                if parent[w] == usize::MAX && capacity[v][w] > 0 {
                    parent[w] = v;
                    queue.push_back(w);
                }
            }
        }
        if parent[sink] == usize::MAX {
            break;
        }

        let mut bottleneck = i64::MAX;
        let mut v = sink;
        while v != source {
            let u = parent[v];
            bottleneck = bottleneck.min(capacity[u][v]);
            v = u;
        }
        let mut v = sink;
        while v != source {
            let u = parent[v];
            capacity[u][v] -= bottleneck;
            capacity[v][u] += bottleneck;
            v = u;
        }
        flow = flow.saturating_add(bottleneck);
    }
    Some(flow)
}

// ---------------------------------------------------------------------------
// 8. 二部マッチング（Kuhn）
// ---------------------------------------------------------------------------

fn augment(left: usize, adj: &[Vec<usize>], seen: &mut [bool], match_right: &mut [usize]) -> bool {
    for &right in &adj[left] {
        if seen[right] {
            continue;
        }
        seen[right] = true;
        if match_right[right] == usize::MAX || augment(match_right[right], adj, seen, match_right) {
            match_right[right] = left;
            return true;
        }
    }
    false
}

fn bipartite_match(n_left: usize, n_right: usize, edges: &str) -> Option<i64> {
    let edges = parse_bipartite(n_left, n_right, edges)?;
    let mut adj = vec![Vec::new(); n_left];
    for (l, r) in edges {
        adj[l].push(r);
    }
    for neighbours in adj.iter_mut() {
        neighbours.sort_unstable();
        neighbours.dedup();
    }

    let mut match_right = vec![usize::MAX; n_right];
    let mut matched = 0i64;
    for left in 0..n_left {
        let mut seen = vec![false; n_right];
        if augment(left, &adj, &mut seen, &mut match_right) {
            matched += 1;
        }
    }
    Some(matched)
}

// ---------------------------------------------------------------------------
// 9. 媒介中心性（Brandes）
// ---------------------------------------------------------------------------

fn betweenness(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let adj = undirected_adj(n, &edges);

    let mut centrality = vec![0.0f64; n];
    for source in 0..n {
        let mut stack: Vec<usize> = Vec::new();
        let mut predecessors: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut sigma = vec![0.0f64; n];
        sigma[source] = 1.0;
        let mut dist = vec![-1i64; n];
        dist[source] = 0;
        let mut queue = VecDeque::new();
        queue.push_back(source);

        while let Some(v) = queue.pop_front() {
            stack.push(v);
            for &w in &adj[v] {
                if dist[w] < 0 {
                    dist[w] = dist[v] + 1;
                    queue.push_back(w);
                }
                if dist[w] == dist[v] + 1 {
                    sigma[w] += sigma[v];
                    predecessors[w].push(v);
                }
            }
        }

        let mut delta = vec![0.0f64; n];
        while let Some(w) = stack.pop() {
            for &v in &predecessors[w] {
                if sigma[w] != 0.0 {
                    delta[v] += sigma[v] / sigma[w] * (1.0 + delta[w]);
                }
            }
            if w != source {
                centrality[w] += delta[w];
            }
        }
    }

    // 無向グラフなので、各最短経路が両端から 2 回数えられる。
    for value in centrality.iter_mut() {
        *value /= 2.0;
    }
    let out: Vec<Value> = centrality.iter().map(|&x| num_value(x)).collect();
    Some(Value::Array(out).to_string())
}

// ---------------------------------------------------------------------------
// 10. 近接中心性
// ---------------------------------------------------------------------------

fn closeness(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let adj = undirected_adj(n, &edges);

    let mut out: Vec<Value> = Vec::with_capacity(n);
    for source in 0..n {
        let dist = bfs(&adj, source);
        let mut reachable = 0usize;
        let mut sum = 0.0f64;
        for d in dist.into_iter().flatten() {
            reachable += 1;
            sum += d as f64;
        }
        let value = if reachable <= 1 || sum == 0.0 {
            0.0
        } else {
            let base = (reachable as f64 - 1.0) / sum;
            if reachable == n {
                base
            } else {
                // 到達不能点がある分だけ (k-1)/(n-1) で薄める。
                base * ((reachable as f64 - 1.0) / (n as f64 - 1.0))
            }
        };
        out.push(num_value(value));
    }
    Some(Value::Array(out).to_string())
}

// ---------------------------------------------------------------------------
// 11. 直径
// ---------------------------------------------------------------------------

fn diameter(n: usize, edges: &str) -> Option<i64> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let adj = undirected_adj(n, &edges);
    let mut best = 0usize;
    for source in 0..n {
        for d in bfs(&adj, source).into_iter().flatten() {
            best = best.max(d);
        }
    }
    Some(best as i64)
}

// ---------------------------------------------------------------------------
// 12. 貪欲彩色
// ---------------------------------------------------------------------------

fn coloring(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    let adj = undirected_adj(n, &edges);

    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| adj[b].len().cmp(&adj[a].len()).then(a.cmp(&b)));

    let mut color = vec![usize::MAX; n];
    for v in order {
        let mut used = vec![false; n + 1];
        for &w in &adj[v] {
            if color[w] != usize::MAX {
                used[color[w]] = true;
            }
        }
        let c = (0..=n).find(|&c| !used[c]).unwrap();
        color[v] = c;
    }
    Some(serde_json::json!(color).to_string())
}

// ---------------------------------------------------------------------------
// 13. 推移閉包
// ---------------------------------------------------------------------------

fn transitive_closure(n: usize, edges: &str) -> Option<String> {
    if n < 1 {
        return None;
    }
    let edges = parse_pairs(n, edges)?;
    // Flat n*n bitset stored as bytes: one allocation instead of n, and the
    // inner loop reads a contiguous row with no bounds checks per element.
    let mut reach = vec![0u8; n * n];
    for i in 0..n {
        reach[i * n + i] = 1;
    }
    for (u, v) in edges {
        reach[u * n + v] = 1;
    }
    for k in 0..n {
        let (head, tail) = reach.split_at_mut(k * n);
        let (k_row, tail_after) = tail.split_at_mut(n);
        for row in head
            .chunks_exact_mut(n)
            .chain(tail_after.chunks_exact_mut(n))
        {
            if row[k] == 0 {
                continue;
            }
            for j in 0..n {
                row[j] |= k_row[j];
            }
        }
    }
    let out: Vec<&[u8]> = reach.chunks_exact(n).collect();
    Some(serde_json::json!(out).to_string())
}

// ---------------------------------------------------------------------------
// テスト（純粋関数のみ。Connection や register は呼ばない）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn parse(output: Option<String>) -> Value {
        serde_json::from_str(&output.expect("expected JSON output")).unwrap()
    }

    #[test]
    fn scc_cycle_is_one_component() {
        assert_eq!(parse(scc(3, "[[0,1],[1,2],[2,0]]")), json!([[0, 1, 2]]));
    }

    #[test]
    fn scc_separates_and_orders_components() {
        // 0 -> 1 -> 2 -> 1, 3 は孤立点。
        assert_eq!(
            parse(scc(4, "[[0,1],[1,2],[2,1]]")),
            json!([[0], [1, 2], [3]])
        );
    }

    #[test]
    fn scc_rejects_invalid_input() {
        assert!(scc(0, "[]").is_none());
        assert!(scc(3, "[[0,3]]").is_none());
        assert!(scc(3, "[[0]]").is_none());
    }

    #[test]
    fn bridges_of_triangle_is_empty() {
        assert_eq!(parse(bridges(3, "[[0,1],[1,2],[2,0]]")), json!([]));
    }

    #[test]
    fn bridges_of_path() {
        assert_eq!(parse(bridges(3, "[[0,1],[1,2]]")), json!([[0, 1], [1, 2]]));
    }

    #[test]
    fn bridges_treat_parallel_edges_as_not_bridges() {
        // 平行辺がある間は橋ではない。
        assert_eq!(parse(bridges(2, "[[0,1],[0,1]]")), json!([]));
    }

    #[test]
    fn articulation_points_of_path_and_triangle() {
        assert_eq!(parse(articulation_points(3, "[[0,1],[1,2]]")), json!([1]));
        assert_eq!(
            parse(articulation_points(3, "[[0,1],[1,2],[2,0]]")),
            json!([])
        );
    }

    #[test]
    fn bellman_ford_basic() {
        // 0 -> 1 (5), 1 -> 2 (-2), 0 -> 2 (4) => 0, 5, 3
        assert_eq!(
            parse(bellman_ford(3, "[[0,1,5],[1,2,-2],[0,2,4]]", 0)),
            json!([0, 5, 3])
        );
    }

    #[test]
    fn bellman_ford_unreachable_is_null() {
        assert_eq!(parse(bellman_ford(3, "[[0,1,1]]", 0)), json!([0, 1, null]));
    }

    #[test]
    fn bellman_ford_negative_cycle_is_null() {
        assert!(bellman_ford(2, "[[0,1,1],[1,0,-3]]", 0).is_none());
    }

    #[test]
    fn floyd_warshall_basic() {
        assert_eq!(
            parse(floyd_warshall(3, "[[0,1,1],[1,2,2]]")),
            json!([[0, 1, 3], [null, 0, 2], [null, null, 0]])
        );
    }

    #[test]
    fn mst_weight_and_edges() {
        let out = parse(mst(4, "[[0,1,1],[1,2,2],[0,2,3],[2,3,4],[0,3,10]]"));
        assert_eq!(out["weight"], json!(7));
        assert_eq!(out["edges"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn mst_of_disconnected_graph_is_forest() {
        // 0-1 (1), 2-3 (2)。非連結なので森。
        let out = parse(mst(4, "[[0,1,1],[2,3,2]]"));
        assert_eq!(out["weight"], json!(3));
        assert_eq!(out["edges"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn max_flow_classic() {
        let edges = "[[0,1,3],[0,2,2],[1,2,1],[1,3,2],[2,3,3]]";
        assert_eq!(max_flow(4, edges, 0, 3), Some(5));
    }

    #[test]
    fn max_flow_invalid_vertices() {
        assert!(max_flow(3, "[]", 0, 3).is_none());
    }

    #[test]
    fn bipartite_matching() {
        assert_eq!(bipartite_match(3, 3, "[[0,0],[0,1],[1,1],[2,2]]"), Some(3));
    }

    #[test]
    fn bipartite_matching_limits() {
        assert_eq!(bipartite_match(1, 1, "[[0,0]]"), Some(1));
        assert_eq!(bipartite_match(2, 1, "[[0,0],[1,0]]"), Some(1));
    }

    #[test]
    fn betweenness_of_path() {
        // 0-1-2: 中央の 1 だけが 0 と 2 の間に入る。
        let out = parse(betweenness(3, "[[0,1],[1,2]]"));
        assert_eq!(out, json!([0, 1, 0]));
    }

    #[test]
    fn closeness_of_path() {
        // 中央は (3-1)/(1+1) = 1、端は (2/3)。
        let out = parse(closeness(3, "[[0,1],[1,2]]"));
        assert_eq!(out[1], json!(1));
        let end = out[0].as_f64().unwrap();
        assert!((end - 2.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn closeness_dilutes_when_disconnected() {
        // 0-1 と孤立点 2: k=2, d=1, (k-1)/d * (k-1)/(n-1) = 1/2。
        let out = parse(closeness(3, "[[0,1]]"));
        let value = out[0].as_f64().unwrap();
        assert!((value - 0.5).abs() < 1e-12);
    }

    #[test]
    fn diameter_ignores_disconnected_components() {
        assert_eq!(diameter(3, "[[0,1],[1,2]]"), Some(2));
        assert_eq!(diameter(4, "[[0,1],[2,3]]"), Some(1));
        assert_eq!(diameter(1, "[]"), Some(0));
    }

    #[test]
    fn coloring_star_and_triangle() {
        // 星: 中心 0 が最初（次数 3）で色 0、葉はすべて色 1。
        assert_eq!(
            parse(coloring(4, "[[0,1],[0,2],[0,3]]")),
            json!([0, 1, 1, 1])
        );
        // 三角形: 3 色必要。
        let triangle = parse(coloring(3, "[[0,1],[1,2],[2,0]]"));
        let colors: Vec<u64> = triangle
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .collect();
        assert_eq!(
            colors
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
    }

    #[test]
    fn transitive_closure_of_chain() {
        assert_eq!(
            parse(transitive_closure(3, "[[0,1],[1,2]]")),
            json!([[1, 1, 1], [0, 1, 1], [0, 0, 1]])
        );
    }
}
