//! Graph algorithms over compact edge-list strings.
//!
//! An edge list is a comma separated list of `from-to` pairs such as
//! `'a-b,a-c,b-d'`. Each pair is a directed edge `from -> to`; functions that
//! need an undirected view simply treat every pair as two edges, and
//! `graph_undirected` returns that expanded form explicitly
//! (`'a-b,b-a,...'`). Endpoints are trimmed and node names must not contain
//! `,` or `-`. Empty segments are ignored, but a segment without `-`, or with
//! an empty endpoint, makes the whole input invalid and the function
//! returns NULL.
//!
//! `graph_dijkstra` takes weighted edges instead: `'a-b:2,b-c:3'` is the
//! undirected edge between `a` and `b` with weight 2. Weights must be finite
//! and non-negative.

use crate::util::{flags, int, s};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};

/// Indexed graph: `names[i]` is node `i`'s name, sorted so that an index also
/// encodes the name order used for deterministic tie-breaking, and `adj[i]`
/// holds the sorted, deduplicated neighbour indices of node `i`.
struct Graph<'a> {
    names: Vec<&'a str>,
    index: HashMap<&'a str, u32>,
    adj: Vec<Vec<u32>>,
}

/// Indexed weighted graph: `adj[i]` holds `(neighbour, weight)` pairs sorted
/// by neighbour, one entry per edge (the smallest weight wins).
struct Weighted<'a> {
    names: Vec<&'a str>,
    index: HashMap<&'a str, u32>,
    adj: Vec<Vec<(u32, f64)>>,
}

pub fn register(db: &rusqlite::Connection) -> rusqlite::Result<()> {
    db.create_scalar_function("graph_bfs", 2, flags(), |ctx| {
        Ok(bfs(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("graph_dfs", 2, flags(), |ctx| {
        Ok(dfs(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("graph_shortest_path", 3, flags(), |ctx| {
        Ok(shortest_path(&s(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("graph_dijkstra", 3, flags(), |ctx| {
        Ok(dijkstra(&s(ctx, 0)?, &s(ctx, 1)?, &s(ctx, 2)?))
    })?;
    db.create_scalar_function("graph_components", 1, flags(), |ctx| {
        Ok(components(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("graph_topo_sort", 1, flags(), |ctx| {
        Ok(topo_sort(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("graph_degree", 2, flags(), |ctx| {
        Ok(degree(&s(ctx, 0)?, &s(ctx, 1)?))
    })?;
    db.create_scalar_function("graph_has_cycle", 1, flags(), |ctx| {
        Ok(has_cycle(&s(ctx, 0)?))
    })?;
    db.create_scalar_function("graph_is_dag", 1, flags(), |ctx| Ok(is_dag(&s(ctx, 0)?)))?;
    db.create_scalar_function("graph_pagerank", 3, flags(), |ctx| {
        let edges = s(ctx, 0)?;
        let iterations = int(ctx, 1)?;
        match ctx.get::<Option<f64>>(2)? {
            Some(damping) => Ok(pagerank(&edges, iterations, damping)),
            None => Ok(None),
        }
    })?;
    db.create_scalar_function("graph_undirected", 1, flags(), |ctx| {
        Ok(undirected(&s(ctx, 0)?))
    })?;
    Ok(())
}

/// Split an edge list into `(from, to)` pairs without copying the endpoints.
///
/// Empty segments (stray commas) are ignored; a segment without `-` or with
/// an empty endpoint is a parse error.
fn parse_edges(edges: &str) -> Option<Vec<(&str, &str)>> {
    let mut pairs = Vec::new();
    for part in edges.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (from, to) = part.split_once('-')?;
        let from = from.trim();
        let to = to.trim();
        if from.is_empty() || to.is_empty() {
            return None;
        }
        pairs.push((from, to));
    }
    Some(pairs)
}

/// Build the directed adjacency list, keeping every endpoint as a node.
///
/// Node names are interned exactly once and sorted, so adjacency indices are
/// already in name order; neighbour lists are sorted and deduplicated to
/// match the old `BTreeSet` semantics.
fn directed_graph(edges: &str) -> Option<Graph<'_>> {
    let pairs = parse_edges(edges)?;
    let mut names: Vec<&str> = Vec::new();
    let mut index: HashMap<&str, u32> = HashMap::new();
    for &(a, b) in &pairs {
        for name in [a, b] {
            if !index.contains_key(name) {
                index.insert(name, names.len() as u32);
                names.push(name);
            }
        }
    }
    names.sort_unstable();
    index.clear();
    for (i, name) in names.iter().enumerate() {
        index.insert(*name, i as u32);
    }
    let mut adj: Vec<Vec<u32>> = vec![Vec::new(); names.len()];
    for &(a, b) in &pairs {
        let a = index[a] as usize;
        adj[a].push(index[b]);
    }
    for list in &mut adj {
        list.sort_unstable();
        list.dedup();
    }
    Some(Graph { names, index, adj })
}

/// Build the undirected adjacency list (each pair becomes two arcs).
fn undirected_graph(edges: &str) -> Option<Graph<'_>> {
    let mut graph = directed_graph(edges)?;
    let mut reverse: Vec<(u32, u32)> = Vec::new();
    for (node, list) in graph.adj.iter().enumerate() {
        for &nb in list {
            reverse.push((nb, node as u32));
        }
    }
    for (node, nb) in reverse {
        graph.adj[node as usize].push(nb);
    }
    for list in &mut graph.adj {
        list.sort_unstable();
        list.dedup();
    }
    Some(graph)
}

/// Breadth-first traversal from `start`; neighbours are visited in sorted
/// order. Returns `None` when `start` is not part of the graph.
fn bfs(edges: &str, start: &str) -> Option<String> {
    let graph = directed_graph(edges)?;
    let start = *graph.index.get(start)?;
    let n = graph.names.len();
    // A visited flag per node instead of a set of owned strings.
    let mut seen = vec![false; n];
    let mut queue: VecDeque<u32> = VecDeque::with_capacity(n);
    let mut order: Vec<u32> = Vec::with_capacity(n);
    seen[start as usize] = true;
    queue.push_back(start);
    while let Some(node) = queue.pop_front() {
        order.push(node);
        for &nb in &graph.adj[node as usize] {
            if !seen[nb as usize] {
                seen[nb as usize] = true;
                queue.push_back(nb);
            }
        }
    }
    let mut out = String::with_capacity(
        order
            .iter()
            .map(|&i| graph.names[i as usize].len() + 1)
            .sum(),
    );
    for (k, &node) in order.iter().enumerate() {
        if k > 0 {
            out.push('|');
        }
        out.push_str(graph.names[node as usize]);
    }
    Some(out)
}

/// Depth-first traversal from `start`; neighbours are visited in sorted
/// order. Returns `None` when `start` is not part of the graph.
fn dfs(edges: &str, start: &str) -> Option<String> {
    let graph = directed_graph(edges)?;
    let start = *graph.index.get(start)?;
    let n = graph.names.len();
    let mut seen = vec![false; n];
    let mut stack: Vec<u32> = Vec::with_capacity(n);
    let mut order: Vec<u32> = Vec::with_capacity(n);
    stack.push(start);
    while let Some(node) = stack.pop() {
        if seen[node as usize] {
            continue;
        }
        seen[node as usize] = true;
        order.push(node);
        // Reverse push so the smallest neighbour is popped first.
        for &nb in graph.adj[node as usize].iter().rev() {
            if !seen[nb as usize] {
                stack.push(nb);
            }
        }
    }
    let mut out = String::with_capacity(
        order
            .iter()
            .map(|&i| graph.names[i as usize].len() + 1)
            .sum(),
    );
    for (k, &node) in order.iter().enumerate() {
        if k > 0 {
            out.push('|');
        }
        out.push_str(graph.names[node as usize]);
    }
    Some(out)
}

/// Walk the parent array from `end` back to `start` and return the path in
/// forward order joined with `->`.
fn reconstruct(parent: &[u32], start: u32, end: u32, names: &[&str]) -> Option<String> {
    let mut path: Vec<u32> = vec![end];
    let mut cur = end;
    while cur != start {
        cur = *parent.get(cur as usize)?;
        path.push(cur);
    }
    path.reverse();
    let mut out = String::with_capacity(path.iter().map(|&i| names[i as usize].len() + 2).sum());
    for (k, &node) in path.iter().enumerate() {
        if k > 0 {
            out.push_str("->");
        }
        out.push_str(names[node as usize]);
    }
    Some(out)
}

/// Shortest path (fewest edges) between `start` and `end`, treating the edge
/// list as undirected. Returns `None` when either node is unknown or `end`
/// cannot be reached.
fn shortest_path(edges: &str, start: &str, end: &str) -> Option<String> {
    let graph = undirected_graph(edges)?;
    let start = *graph.index.get(start)?;
    let end = *graph.index.get(end)?;
    let n = graph.names.len();
    let mut parent = vec![u32::MAX; n];
    let mut seen = vec![false; n];
    let mut queue: VecDeque<u32> = VecDeque::with_capacity(n);
    seen[start as usize] = true;
    queue.push_back(start);
    while let Some(node) = queue.pop_front() {
        if node == end {
            break;
        }
        for &nb in &graph.adj[node as usize] {
            if !seen[nb as usize] {
                seen[nb as usize] = true;
                parent[nb as usize] = node;
                queue.push_back(nb);
            }
        }
    }
    if !seen[end as usize] {
        return None;
    }
    reconstruct(&parent, start, end, &graph.names)
}

/// Weighted adjacency list, parsed in a single pass over the input. When the
/// same edge appears more than once the smallest weight wins.
fn weighted_graph(edges: &str) -> Option<Weighted<'_>> {
    let mut raw: Vec<(&str, &str, f64)> = Vec::new();
    let mut names: Vec<&str> = Vec::new();
    let mut index: HashMap<&str, u32> = HashMap::new();
    for part in edges.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (edge, weight) = part.split_once(':')?;
        let weight: f64 = weight.trim().parse().ok()?;
        if !weight.is_finite() || weight < 0.0 {
            return None;
        }
        let (from, to) = edge.split_once('-')?;
        let from = from.trim();
        let to = to.trim();
        if from.is_empty() || to.is_empty() {
            return None;
        }
        for name in [from, to] {
            if !index.contains_key(name) {
                index.insert(name, names.len() as u32);
                names.push(name);
            }
        }
        raw.push((from, to, weight));
    }
    names.sort_unstable();
    index.clear();
    for (i, name) in names.iter().enumerate() {
        index.insert(*name, i as u32);
    }
    let mut adj: Vec<Vec<(u32, f64)>> = vec![Vec::new(); names.len()];
    for (from, to, weight) in raw {
        adj[index[from] as usize].push((index[to], weight));
    }
    for list in &mut adj {
        list.sort_unstable_by(|x, y| x.0.cmp(&y.0).then_with(|| x.1.total_cmp(&y.1)));
        list.dedup_by_key(|entry| entry.0);
    }
    Some(Weighted { names, index, adj })
}

/// Cheapest path between `start` and `end` on the weighted graph, returned as
/// `"a->b->c:distance"`. Ties are broken by node name, and `None` means
/// unknown node or no path.
fn dijkstra(edges: &str, start: &str, end: &str) -> Option<String> {
    let graph = weighted_graph(edges)?;
    let start = *graph.index.get(start)?;
    let end = *graph.index.get(end)?;
    let n = graph.names.len();
    let mut dist: Vec<Option<f64>> = vec![None; n];
    let mut parent = vec![u32::MAX; n];
    let mut visited = vec![false; n];
    dist[start as usize] = Some(0.0);
    // Min-heap keyed by `(distance bits, node)`: distances are non-negative
    // and never NaN, so IEEE-754 bit patterns sort like the values, and the
    // node index breaks ties by name (names are sorted by index).
    let mut heap: BinaryHeap<Reverse<(u64, u32)>> = BinaryHeap::new();
    heap.push(Reverse((0.0f64.to_bits(), start)));
    while let Some(Reverse((bits, node))) = heap.pop() {
        if visited[node as usize] {
            continue;
        }
        visited[node as usize] = true;
        let d = f64::from_bits(bits);
        if node == end {
            break;
        }
        for &(nb, weight) in &graph.adj[node as usize] {
            if visited[nb as usize] {
                continue;
            }
            let candidate = d + weight;
            if dist[nb as usize].map_or(true, |cur| candidate < cur) {
                dist[nb as usize] = Some(candidate);
                parent[nb as usize] = node;
                heap.push(Reverse((candidate.to_bits(), nb)));
            }
        }
    }
    let distance = dist[end as usize]?;
    let path = reconstruct(&parent, start, end, &graph.names)?;
    let mut out = String::with_capacity(path.len() + 25);
    out.push_str(&path);
    out.push(':');
    out.push_str(&fmt_num(distance));
    Some(out)
}

/// Connected components of the undirected graph, each component sorted and
/// components ordered by their smallest node: `"a,b,c|d,e"`.
fn components(edges: &str) -> Option<String> {
    let graph = undirected_graph(edges)?;
    let n = graph.names.len();
    let mut seen = vec![false; n];
    let mut out = String::with_capacity(graph.names.iter().map(|name| name.len() + 1).sum());
    let mut first = true;
    for start in 0..n {
        if seen[start] {
            continue;
        }
        let mut comp: Vec<u32> = Vec::new();
        let mut stack: Vec<u32> = Vec::new();
        stack.push(start as u32);
        while let Some(cur) = stack.pop() {
            if seen[cur as usize] {
                continue;
            }
            seen[cur as usize] = true;
            comp.push(cur);
            for &nb in &graph.adj[cur as usize] {
                if !seen[nb as usize] {
                    stack.push(nb);
                }
            }
        }
        comp.sort_unstable();
        if !first {
            out.push('|');
        }
        first = false;
        for (k, &node) in comp.iter().enumerate() {
            if k > 0 {
                out.push(',');
            }
            out.push_str(graph.names[node as usize]);
        }
    }
    Some(out)
}

/// Kahn's algorithm on the directed graph. `None` when a cycle exists; ties
/// are broken by node name so the order is deterministic.
fn topo_order(graph: &Graph<'_>) -> Option<Vec<u32>> {
    let n = graph.names.len();
    let mut indegree = vec![0usize; n];
    for list in &graph.adj {
        for &nb in list {
            indegree[nb as usize] = indegree[nb as usize].saturating_add(1);
        }
    }
    // `Reverse` turns the max-heap into a min-heap; indices are name-ordered.
    let mut ready: BinaryHeap<Reverse<u32>> = BinaryHeap::new();
    for (node, &d) in indegree.iter().enumerate() {
        if d == 0 {
            ready.push(Reverse(node as u32));
        }
    }
    let mut order: Vec<u32> = Vec::with_capacity(n);
    while let Some(Reverse(node)) = ready.pop() {
        for &nb in &graph.adj[node as usize] {
            let d = &mut indegree[nb as usize];
            *d = d.saturating_sub(1);
            if *d == 0 {
                ready.push(Reverse(nb));
            }
        }
        order.push(node);
    }
    if order.len() == n {
        Some(order)
    } else {
        None
    }
}

/// Topological order of the directed graph, or `None` when it has a cycle.
fn topo_sort(edges: &str) -> Option<String> {
    let graph = directed_graph(edges)?;
    let order = topo_order(&graph)?;
    let mut out = String::with_capacity(
        order
            .iter()
            .map(|&i| graph.names[i as usize].len() + 1)
            .sum(),
    );
    for (k, &node) in order.iter().enumerate() {
        if k > 0 {
            out.push('|');
        }
        out.push_str(graph.names[node as usize]);
    }
    Some(out)
}

/// `1` when the directed graph contains a cycle, `0` otherwise.
fn has_cycle(edges: &str) -> Option<i64> {
    let graph = directed_graph(edges)?;
    Some(if topo_order(&graph).is_some() { 0 } else { 1 })
}

/// `1` when the directed graph is a DAG (has no cycle), `0` otherwise.
fn is_dag(edges: &str) -> Option<i64> {
    let graph = directed_graph(edges)?;
    Some(if topo_order(&graph).is_some() { 1 } else { 0 })
}

/// Undirected degree of `node` (a self loop counts twice). Nodes that do not
/// appear in the edge list have degree 0.
fn degree(edges: &str, node: &str) -> Option<i64> {
    let mut count: i64 = 0;
    for part in edges.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (a, b) = part.split_once('-')?;
        let a = a.trim();
        let b = b.trim();
        if a.is_empty() || b.is_empty() {
            return None;
        }
        if a == node {
            count = count.saturating_add(1);
        }
        if b == node {
            count = count.saturating_add(1);
        }
    }
    Some(count)
}

/// PageRank of the directed graph: `iterations` is clamped to `1..=1000`,
/// `damping` to `0..=1`, and the result is ordered by node name.
fn pagerank(edges: &str, iterations: i64, damping: f64) -> Option<String> {
    if !damping.is_finite() {
        return None;
    }
    let graph = directed_graph(edges)?;
    let n = graph.names.len();
    if n == 0 {
        return Some(String::new());
    }
    let iterations = iterations.clamp(1, 1000);
    let damping = damping.clamp(0.0, 1.0);
    let nf = n as f64;
    // Double-buffered vectors: no per-iteration map rebuild or string clones.
    let mut rank = vec![1.0 / nf; n];
    let mut next = vec![0.0; n];
    for _ in 0..iterations {
        let base = (1.0 - damping) / nf;
        next.fill(base);
        for node in 0..n {
            let neighbours = &graph.adj[node];
            if neighbours.is_empty() {
                continue;
            }
            let share = rank[node] / neighbours.len() as f64;
            let add = damping * share;
            for &nb in neighbours {
                next[nb as usize] += add;
            }
        }
        std::mem::swap(&mut rank, &mut next);
    }
    let mut out = String::with_capacity(graph.names.iter().map(|name| name.len() + 12).sum());
    for (i, &score) in rank.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(graph.names[i]);
        out.push(':');
        out.push_str(&fmt_num(score));
    }
    Some(out)
}

/// Expand every edge in both directions: `'a-b,b-c'` -> `'a-b,b-a,b-c,c-b'`.
fn undirected(edges: &str) -> Option<String> {
    let pairs = parse_edges(edges)?;
    let mut out = String::with_capacity(edges.len().saturating_mul(2).saturating_add(pairs.len()));
    for (k, &(a, b)) in pairs.iter().enumerate() {
        if k > 0 {
            out.push(',');
        }
        out.push_str(a);
        out.push('-');
        out.push_str(b);
        out.push(',');
        out.push_str(b);
        out.push('-');
        out.push_str(a);
    }
    Some(out)
}

/// Render a float compactly: integral values as integers, others with at
/// most six decimals and no trailing zeros (`0.1 + 0.2` -> `"0.3"`).
fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        return format!("{}", v as i64);
    }
    let mut out = format!("{:.6}", v);
    while out.ends_with('0') {
        out.pop();
    }
    if out.ends_with('.') {
        out.pop();
    }
    if out == "-0" {
        out = "0".to_string();
    }
    out
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn db() -> rusqlite::Result<Connection> {
        let conn = Connection::open_in_memory()?;
        register(&conn)?;
        Ok(conn)
    }

    fn text(db: &Connection, sql: &str) -> rusqlite::Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn number(db: &Connection, sql: &str) -> rusqlite::Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn bfs_and_dfs_are_deterministic() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select graph_bfs('a-b,a-c,b-d', 'a')")?.as_deref(),
            Some("a|b|c|d")
        );
        assert_eq!(
            text(&db, "select graph_dfs('a-b,a-c,b-d', 'a')")?.as_deref(),
            Some("a|b|d|c")
        );
        // The traversal is directed: from b only d is reachable.
        assert_eq!(
            text(&db, "select graph_bfs('a-b,a-c,b-d', 'b')")?.as_deref(),
            Some("b|d")
        );
        // Unknown start node -> NULL.
        assert_eq!(text(&db, "select graph_bfs('a-b', 'x')")?, None);
        Ok(())
    }

    #[test]
    fn shortest_path_and_dijkstra() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select graph_shortest_path('a-b,b-c,c-d', 'a', 'd')")?.as_deref(),
            Some("a->b->c->d")
        );
        // Edges are treated as undirected, so the reverse direction works.
        assert_eq!(
            text(&db, "select graph_shortest_path('a-b,b-c', 'c', 'a')")?.as_deref(),
            Some("c->b->a")
        );
        assert_eq!(
            text(&db, "select graph_shortest_path('a-b,c-d', 'a', 'd')")?,
            None
        );
        assert_eq!(
            text(&db, "select graph_dijkstra('a-b:2,b-c:3,a-c:10', 'a', 'c')")?.as_deref(),
            Some("a->b->c:5")
        );
        // Weighted edges are undirected as well.
        assert_eq!(
            text(&db, "select graph_dijkstra('a-b:2,b-c:3', 'c', 'a')")?.as_deref(),
            Some("c->b->a:5")
        );
        assert_eq!(text(&db, "select graph_dijkstra('a-b:1', 'a', 'z')")?, None);
        Ok(())
    }

    #[test]
    fn components_topo_sort_and_cycles() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            text(&db, "select graph_components('b-a,d-c,a-e')")?.as_deref(),
            Some("a,b,e|c,d")
        );
        assert_eq!(
            text(&db, "select graph_topo_sort('b-c,a-c,c-d')")?.as_deref(),
            Some("a|b|c|d")
        );
        assert_eq!(text(&db, "select graph_topo_sort('a-b,b-a')")?, None);
        assert_eq!(
            number(&db, "select graph_has_cycle('a-b,b-c,c-a')")?,
            Some(1)
        );
        assert_eq!(number(&db, "select graph_has_cycle('a-b,b-c')")?, Some(0));
        assert_eq!(number(&db, "select graph_is_dag('a-b,b-c')")?, Some(1));
        assert_eq!(number(&db, "select graph_is_dag('a-b,b-a')")?, Some(0));
        assert_eq!(number(&db, "select graph_is_dag('a-')")?, None);
        Ok(())
    }

    #[test]
    fn degree_undirected_and_pagerank() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(
            number(&db, "select graph_degree('a-b,a-c,a-d', 'a')")?,
            Some(3)
        );
        assert_eq!(number(&db, "select graph_degree('a-b', 'z')")?, Some(0));
        assert_eq!(
            text(&db, "select graph_undirected('a-b,b-c')")?.as_deref(),
            Some("a-b,b-a,b-c,c-b")
        );
        // Symmetric two-node graph: ranks stay at 0.5 each.
        assert_eq!(
            text(&db, "select graph_pagerank('a-b,b-a', 10, 0.85)")?.as_deref(),
            Some("a:0.5|b:0.5")
        );
        Ok(())
    }

    #[test]
    fn malformed_input_returns_null() -> rusqlite::Result<()> {
        let db = db()?;
        assert_eq!(text(&db, "select graph_bfs('a-b,nope', 'a')")?, None);
        assert_eq!(number(&db, "select graph_has_cycle('a-')")?, None);
        assert_eq!(
            text(&db, "select graph_dijkstra('a-b:-1', 'a', 'b')")?,
            None
        );
        assert_eq!(
            text(&db, "select graph_dijkstra('a-b:oops', 'a', 'b')")?,
            None
        );
        Ok(())
    }
}
