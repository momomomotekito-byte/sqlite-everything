//! Ranking and order-statistic window aggregates.
//!
//! Every function is registered with `sqlite3_create_window_function`
//! (through rusqlite), so each one works both as a plain aggregate
//! (`SELECT fn(x) FROM t`) and as a window function
//! (`SELECT fn(x) OVER (ORDER BY x)`).  `xInverse` is implemented for all of
//! them, so SQLite can keep a sliding frame instead of replaying it.
//!
//! Shared semantics:
//!
//! * NULL and NaN arguments are ignored.  A frame with no usable value
//!   yields NULL for the functions that return an optional value and the
//!   neutral element (1 or 0) for the functions that return a plain number.
//! * Numeric arguments are read as f64, like `sum()` / `avg()`.
//!
//! Ranking functions:
//!
//! * `rank_x`, `dense_rank_x`, `percent_rank_x` and `cume_dist_x` rank the
//!   value of the row currently being returned inside the current frame.
//!   With the default frame (`RANGE UNBOUNDED PRECEDING AND CURRENT ROW`)
//!   and `ORDER BY x` they are the usual running ranks.  `rank_x` leaves
//!   gaps after ties (1, 1, 3), `dense_rank_x` does not (1, 1, 2),
//!   `percent_rank_x` is `(rank - 1) / (n - 1)` (0 when n <= 1) and
//!   `cume_dist_x` is the fraction of frame values less than or equal to the
//!   current one.  A row whose value is NULL/NaN has rank 1.
//!   Unlike SQL's built-in window functions these only see the current
//!   frame: for a frame that is still growing, `percent_rank_x` and
//!   `cume_dist_x` are running values that reach the built-in values at the
//!   last row instead of matching them on every row.
//! * `ntile_x(x, buckets)` assigns rows round-robin to `buckets` buckets
//!   (clamped to 1..=1000) by their 1-based position among the non-NULL
//!   values of the partition.  SQL's `ntile()` needs the final partition
//!   size, which a streaming aggregate cannot know, so buckets are
//!   interleaved instead of contiguous; each bucket still receives the same
//!   number of rows (give or take one) and the assignment of a row never
//!   changes because of later rows.
//!
//! Order statistics:
//!
//! * `running_count` counts the non-NULL values in the frame,
//!   `running_range` is `max - min`, `running_median`,
//!   `running_percentile` and `running_iqr` summarize the distribution.
//! * `running_percentile(x, p)` takes `p` in 0..=100 (clamped, NaN -> 50)
//!   and interpolates linearly between ranks ("type 7", the same definition
//!   as Excel PERCENTILE.INC and NumPy's default).  The first non-NULL `p`
//!   wins and is kept for the rest of the partition, like `ewma()`'s alpha.
//! * `running_iqr` is `percentile(75) - percentile(25)`, also type 7.
//!
//! The multiset is hybrid: a sorted buffer while the frame is tiny, which is
//! cheaper than any tree, promoted to an order-statistic treap once it grows
//! past `SMALL_MAX`.  The sorted buffer keeps its first entries inline, so a
//! one-row frame never touches the heap, and the treap only reserves storage
//! once it is actually promoted.  Treap nodes are keyed by an order-preserving
//! u64 encoding of the f64 (the IEEE-754 total order) and carry counts instead
//! of a single extreme, plus subtree totals: `xInverse` can then drop one copy
//! of a duplicated value without losing the others, and the k-th smallest
//! value, the number of values below a key and the number of distinct values
//! below a key are all O(log n) instead of a full walk of the map.  `-0.0` is
//! normalized to `0.0` so numerically equal values share a key.
//!
//! Per-call overhead stays flat: the row queue is an inline ring buffer that
//! spills only for long frames, rank lookups binary-search the sorted buffer
//! once it spills, and single-entry frames take O(1) branches.

use crate::util::flags;
use rusqlite::{
    functions::{Aggregate, Context, WindowAggregate},
    Connection, Result,
};

pub fn register(db: &Connection) -> Result<()> {
    db.create_window_function("rank_x", 1, flags(), RankX)?;
    db.create_window_function("dense_rank_x", 1, flags(), DenseRankX)?;
    db.create_window_function("percent_rank_x", 1, flags(), PercentRankX)?;
    db.create_window_function("cume_dist_x", 1, flags(), CumeDistX)?;
    db.create_window_function("ntile_x", 2, flags(), NtileX)?;
    db.create_window_function("running_count", 1, flags(), RunningCount)?;
    db.create_window_function("running_range", 1, flags(), RunningRange)?;
    db.create_window_function("running_median", 1, flags(), RunningMedian)?;
    db.create_window_function("running_percentile", 2, flags(), RunningPercentile)?;
    db.create_window_function("running_iqr", 1, flags(), RunningIqr)?;
    Ok(())
}

/// Numeric argument. NULL and NaN are treated as missing.
fn number(ctx: &Context<'_>, i: usize) -> Result<Option<f64>> {
    Ok(ctx.get::<Option<f64>>(i)?.filter(|x| !x.is_nan()))
}

/// Clamp a percentile to 0..=100. NaN falls back to the median.
fn normalize_percent(p: f64) -> f64 {
    if p.is_nan() {
        50.0
    } else {
        p.clamp(0.0, 100.0)
    }
}

const SIGN: u64 = 1 << 63;

/// Map an f64 to a u64 whose integer order is the IEEE-754 total order.
///
/// Negative values get every bit flipped, everything else only gets the
/// sign bit set. `-0.0` is normalized to `0.0` so numerically equal values
/// share a key. NaN never reaches this function (it is filtered out).
#[inline]
fn order_key(x: f64) -> u64 {
    let x = if x == 0.0 { 0.0 } else { x };
    let bits = x.to_bits();
    if bits & SIGN != 0 {
        !bits
    } else {
        bits | SIGN
    }
}

#[inline]
fn from_order_key(k: u64) -> f64 {
    if k & SIGN != 0 {
        f64::from_bits(k & !SIGN)
    } else {
        f64::from_bits(!k)
    }
}

/// Deterministic treap priority of a key (splitmix64 finalizer).
///
/// Hashing the key keeps the tree balanced without a random source or a
/// per-node seed, and the same key always gets the same priority.
#[inline]
fn priority(key: u64) -> u64 {
    let mut z = key.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One distinct value of the multiset.
#[derive(Clone, Copy, Default)]
struct Node {
    key: u64,
    /// Multiplicity of `key`.
    count: u64,
    /// Number of values in this subtree (sum of the counts).
    total: u64,
    /// Number of distinct keys in this subtree.
    size: u64,
    prio: u64,
    /// 1-based arena indices, 0 meaning "no child".
    left: u32,
    right: u32,
    parent: u32,
}

/// Arena-backed order-statistic treap.
///
/// Each node is one distinct key with its multiplicity; `total` and `size`
/// are subtree aggregates maintained on every structural change, which is
/// what makes the k-th smallest value and the rank of a key O(log n)
/// expected instead of a walk over every entry. Removed nodes are recycled
/// through `free`, so a sliding frame does not grow the arena without bound.
struct Tree {
    nodes: Vec<Node>,
    free: Vec<u32>,
    /// Reused stack for the iterative merge in `remove_key`.
    scratch: Vec<(u32, bool)>,
    root: u32,
}

impl Default for Tree {
    fn default() -> Self {
        Tree::new()
    }
}

impl Tree {
    fn new() -> Self {
        // Nothing is reserved up front: the treap is only built once a frame
        // outgrows the sorted buffer, and a one-row window never gets here.
        Tree {
            nodes: Vec::new(),
            free: Vec::new(),
            scratch: Vec::new(),
            root: 0,
        }
    }

    #[inline]
    fn node(&self, i: u32) -> Option<&Node> {
        if i == 0 {
            None
        } else {
            self.nodes.get((i as usize) - 1)
        }
    }

    #[inline]
    fn node_mut(&mut self, i: u32) -> Option<&mut Node> {
        if i == 0 {
            None
        } else {
            self.nodes.get_mut((i as usize) - 1)
        }
    }

    #[inline]
    fn total_of(&self, i: u32) -> u64 {
        self.node(i).map_or(0, |x| x.total)
    }

    #[inline]
    fn size_of(&self, i: u32) -> u64 {
        self.node(i).map_or(0, |x| x.size)
    }

    #[inline]
    fn prio_of(&self, i: u32) -> u64 {
        self.node(i).map_or(0, |x| x.prio)
    }

    #[inline]
    fn parts(&self, i: u32) -> Option<(u64, u32, u32, u64)> {
        self.node(i).map(|nd| (nd.key, nd.left, nd.right, nd.count))
    }

    /// Store a new key with `count` copies, reusing a freed slot when
    /// possible.
    fn alloc(&mut self, key: u64, count: u64) -> u32 {
        let node = Node {
            key,
            count,
            total: count,
            size: 1,
            prio: priority(key),
            left: 0,
            right: 0,
            parent: 0,
        };
        if let Some(i) = self.free.pop() {
            if let Some(slot) = self.nodes.get_mut((i as usize) - 1) {
                *slot = node;
                return i;
            }
        }
        self.nodes.push(node);
        self.nodes.len() as u32
    }

    /// Recompute the aggregates of one node from its children.
    #[inline]
    fn pull(&mut self, i: u32) {
        let (left, right, count) = match self.node(i) {
            Some(nd) => (nd.left, nd.right, nd.count),
            None => return,
        };
        let lt = self.total_of(left);
        let rt = self.total_of(right);
        let ls = self.size_of(left);
        let rs = self.size_of(right);
        if let Some(nd) = self.node_mut(i) {
            nd.total = count.saturating_add(lt).saturating_add(rt);
            nd.size = 1u64.saturating_add(ls).saturating_add(rs);
        }
    }

    fn rotate_left(&mut self, x: u32) -> u32 {
        let nx = match self.node(x) {
            Some(nd) => *nd,
            None => return x,
        };
        let y = nx.right;
        if y == 0 {
            return x;
        }
        let ny = match self.node(y) {
            Some(nd) => *nd,
            None => return x,
        };
        let b = ny.left;
        let g = nx.parent;
        let x_total = nx
            .count
            .saturating_add(self.total_of(nx.left))
            .saturating_add(self.total_of(b));
        let x_size = 1u64
            .saturating_add(self.size_of(nx.left))
            .saturating_add(self.size_of(b));
        let y_total = ny
            .count
            .saturating_add(x_total)
            .saturating_add(self.total_of(ny.right));
        let y_size = 1u64
            .saturating_add(x_size)
            .saturating_add(self.size_of(ny.right));
        if let Some(nd) = self.node_mut(x) {
            nd.right = b;
            nd.parent = y;
            nd.total = x_total;
            nd.size = x_size;
        }
        if let Some(nd) = self.node_mut(b) {
            nd.parent = x;
        }
        if let Some(nd) = self.node_mut(y) {
            nd.left = x;
            nd.parent = g;
            nd.total = y_total;
            nd.size = y_size;
        }
        if g == 0 {
            self.root = y;
        } else if let Some(nd) = self.node_mut(g) {
            if nd.left == x {
                nd.left = y;
            } else if nd.right == x {
                nd.right = y;
            }
        }
        y
    }

    fn rotate_right(&mut self, x: u32) -> u32 {
        let nx = match self.node(x) {
            Some(nd) => *nd,
            None => return x,
        };
        let y = nx.left;
        if y == 0 {
            return x;
        }
        let ny = match self.node(y) {
            Some(nd) => *nd,
            None => return x,
        };
        let b = ny.right;
        let g = nx.parent;
        let x_total = nx
            .count
            .saturating_add(self.total_of(nx.right))
            .saturating_add(self.total_of(b));
        let x_size = 1u64
            .saturating_add(self.size_of(nx.right))
            .saturating_add(self.size_of(b));
        let y_total = ny
            .count
            .saturating_add(x_total)
            .saturating_add(self.total_of(ny.left));
        let y_size = 1u64
            .saturating_add(x_size)
            .saturating_add(self.size_of(ny.left));
        if let Some(nd) = self.node_mut(x) {
            nd.left = b;
            nd.parent = y;
            nd.total = x_total;
            nd.size = x_size;
        }
        if let Some(nd) = self.node_mut(b) {
            nd.parent = x;
        }
        if let Some(nd) = self.node_mut(y) {
            nd.right = x;
            nd.parent = g;
            nd.total = y_total;
            nd.size = y_size;
        }
        if g == 0 {
            self.root = y;
        } else if let Some(nd) = self.node_mut(g) {
            if nd.left == x {
                nd.left = y;
            } else if nd.right == x {
                nd.right = y;
            }
        }
        y
    }

    /// Insert one value under `key`.
    fn push_key(&mut self, key: u64) {
        self.push_count(key, 1);
    }

    /// Insert `add` copies of `key` in one descent.
    fn push_count(&mut self, key: u64, add: u64) {
        if add == 0 {
            return;
        }
        let mut parent = 0;
        let mut cur = self.root;
        while cur != 0 {
            let (k, l, r, _) = match self.parts(cur) {
                Some(v) => v,
                None => return,
            };
            // Every node on the search path gains `add` values, whether the
            // key already exists or is inserted below: rotations recompute
            // the nodes they touch, the ones above keep this increment.
            if let Some(nd) = self.node_mut(cur) {
                nd.total = nd.total.saturating_add(add);
            }
            if key == k {
                if let Some(nd) = self.node_mut(cur) {
                    nd.count = nd.count.saturating_add(add);
                }
                return;
            }
            parent = cur;
            cur = if key < k { l } else { r };
        }
        let idx = self.alloc(key, add);
        if parent == 0 {
            self.root = idx;
        } else {
            let place_left = self.node(parent).map_or(false, |nd| key < nd.key);
            if let Some(nd) = self.node_mut(parent) {
                if place_left {
                    nd.left = idx;
                } else {
                    nd.right = idx;
                }
            }
        }
        if let Some(nd) = self.node_mut(idx) {
            nd.parent = parent;
        }
        // Rotate the new node up while it outranks its parent (max-heap).
        loop {
            let p = match self.node(idx) {
                Some(nd) => nd.parent,
                None => break,
            };
            if p == 0 || self.prio_of(idx) <= self.prio_of(p) {
                break;
            }
            let is_left = self.node(p).map_or(false, |nd| nd.left == idx);
            if is_left {
                self.rotate_right(p);
            } else {
                self.rotate_left(p);
            }
        }
        // Above the final position every subtree gained one distinct key;
        // the rotated nodes are already up to date.
        let mut i = self.node(idx).map_or(0, |nd| nd.parent);
        while i != 0 {
            if let Some(nd) = self.node_mut(i) {
                nd.size = nd.size.saturating_add(1);
            }
            i = self.node(i).map_or(0, |nd| nd.parent);
        }
    }

    /// Merge two subtrees where every key of `a` is below every key of `b`,
    /// restoring the heap order along the merge path.
    fn merge(&mut self, a: u32, b: u32) -> u32 {
        let mut a = a;
        let mut b = b;
        self.scratch.clear();
        while a != 0 && b != 0 {
            if self.prio_of(a) >= self.prio_of(b) {
                self.scratch.push((a, true));
                a = self.node(a).map_or(0, |nd| nd.right);
            } else {
                self.scratch.push((b, false));
                b = self.node(b).map_or(0, |nd| nd.left);
            }
        }
        let mut cur = if a != 0 { a } else { b };
        while let Some((node, from_left)) = self.scratch.pop() {
            if let Some(nd) = self.node_mut(node) {
                if from_left {
                    nd.right = cur;
                } else {
                    nd.left = cur;
                }
            }
            if let Some(nd) = self.node_mut(cur) {
                nd.parent = node;
            }
            self.pull(node);
            cur = node;
        }
        cur
    }

    /// Drop one copy of `key`; returns whether it was present.
    fn remove_key(&mut self, key: u64) -> bool {
        let mut cur = self.root;
        while cur != 0 {
            let (k, l, r, _) = match self.parts(cur) {
                Some(v) => v,
                None => return false,
            };
            if key == k {
                break;
            }
            cur = if key < k { l } else { r };
        }
        if cur == 0 {
            return false;
        }
        let count = self.node(cur).map_or(0, |nd| nd.count);
        if count > 1 {
            if let Some(nd) = self.node_mut(cur) {
                nd.count = count - 1;
            }
            let mut i = cur;
            while i != 0 {
                if let Some(nd) = self.node_mut(i) {
                    nd.total = nd.total.saturating_sub(1);
                }
                i = self.node(i).map_or(0, |nd| nd.parent);
            }
            return true;
        }
        let (left, right, parent) = match self.node(cur) {
            Some(nd) => (nd.left, nd.right, nd.parent),
            None => return false,
        };
        // Merge the children, then splice the result where `cur` was: this
        // is cheaper than rotating `cur` down to a leaf.
        let merged = self.merge(left, right);
        if parent == 0 {
            self.root = merged;
        } else if let Some(nd) = self.node_mut(parent) {
            if nd.left == cur {
                nd.left = merged;
            } else if nd.right == cur {
                nd.right = merged;
            }
        }
        if let Some(nd) = self.node_mut(merged) {
            nd.parent = parent;
        }
        self.free.push(cur);
        let mut i = parent;
        while i != 0 {
            if let Some(nd) = self.node_mut(i) {
                nd.total = nd.total.saturating_sub(1);
                nd.size = nd.size.saturating_sub(1);
            }
            i = self.node(i).map_or(0, |nd| nd.parent);
        }
        true
    }

    fn min(&self) -> Option<f64> {
        let mut cur = self.root;
        let mut key = None;
        while cur != 0 {
            match self.node(cur) {
                Some(nd) => {
                    key = Some(nd.key);
                    cur = nd.left;
                }
                None => break,
            }
        }
        key.map(from_order_key)
    }

    fn max(&self) -> Option<f64> {
        let mut cur = self.root;
        let mut key = None;
        while cur != 0 {
            match self.node(cur) {
                Some(nd) => {
                    key = Some(nd.key);
                    cur = nd.right;
                }
                None => break,
            }
        }
        key.map(from_order_key)
    }

    /// k-th smallest value, 0-based. The caller checks `k < n`.
    fn kth(&self, k: u64) -> Option<f64> {
        let mut k = k;
        let mut cur = self.root;
        while cur != 0 {
            let (key, l, r, count) = match self.parts(cur) {
                Some(v) => v,
                None => break,
            };
            let lt = self.total_of(l);
            if k < lt {
                cur = l;
            } else if k - lt < count {
                return Some(from_order_key(key));
            } else {
                k -= lt + count;
                cur = r;
            }
        }
        None
    }

    fn count_less(&self, key: u64) -> u64 {
        let mut acc = 0u64;
        let mut cur = self.root;
        while cur != 0 {
            let (k, l, r, count) = match self.parts(cur) {
                Some(v) => v,
                None => break,
            };
            if key <= k {
                cur = l;
            } else {
                acc = acc.saturating_add(self.total_of(l)).saturating_add(count);
                cur = r;
            }
        }
        acc
    }

    fn count_le(&self, key: u64) -> u64 {
        let mut acc = 0u64;
        let mut cur = self.root;
        while cur != 0 {
            let (k, l, r, count) = match self.parts(cur) {
                Some(v) => v,
                None => break,
            };
            if key < k {
                cur = l;
            } else if key > k {
                acc = acc.saturating_add(self.total_of(l)).saturating_add(count);
                cur = r;
            } else {
                return acc
                    .saturating_add(self.total_of(l))
                    .saturating_add(count);
            }
        }
        acc
    }

    fn distinct_less(&self, key: u64) -> u64 {
        let mut acc = 0u64;
        let mut cur = self.root;
        while cur != 0 {
            let (k, l, r, _) = match self.parts(cur) {
                Some(v) => v,
                None => break,
            };
            if key <= k {
                cur = l;
            } else {
                acc = acc.saturating_add(self.size_of(l)).saturating_add(1);
                cur = r;
            }
        }
        acc
    }
}

/// One distinct value of the sorted buffer.
#[derive(Clone, Copy, Default)]
struct Entry {
    /// Order-preserving encoding of the value.
    key: u64,
    /// Multiplicity of `key`.
    count: u64,
}

/// Number of distinct values the sorted buffer keeps inline.
///
/// Eight entries cover the overwhelmingly common short frames (including the
/// one-row window) without touching the heap; the state lives once per
/// partition, so the extra bytes are irrelevant next to the saved
/// allocation.
const SMALL_INLINE: usize = 8;

/// Sorted buffer of distinct values with inline storage.
///
/// The first `SMALL_INLINE` distinct values live in the inline array; only a
/// wider frame spills to a `Vec`.  The vector keeps its capacity once the
/// frame has grown, so a sliding frame oscillating around the limit
/// allocates at most once.
struct SmallBuf {
    inline: [Entry; SMALL_INLINE],
    len: usize,
    spill: Vec<Entry>,
}

impl Default for SmallBuf {
    fn default() -> Self {
        SmallBuf {
            inline: [Entry::default(); SMALL_INLINE],
            len: 0,
            spill: Vec::new(),
        }
    }
}

impl SmallBuf {
    /// The sorted entries, as a slice.
    #[inline]
    fn entries(&self) -> &[Entry] {
        if self.spill.is_empty() {
            self.inline.get(..self.len).unwrap_or(&[])
        } else {
            self.spill.get(..self.len).unwrap_or(&[])
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    fn clear(&mut self) {
        self.len = 0;
        self.spill.clear();
    }

    fn search(&self, key: u64) -> std::result::Result<usize, usize> {
        self.entries().binary_search_by_key(&key, |e| e.key)
    }

    /// Total multiplicity of the entries below `key` (or at-or-below it when
    /// `inclusive`).
    ///
    /// The inline window is at most `SMALL_INLINE` entries, where a single
    /// pass with an early exit (measured ~2x faster than search + rescan)
    /// is O(1) anyway; the spilled buffer binary-searches for the position
    /// and only sums the prefix that is actually below `key`.
    #[inline]
    fn count_below(&self, key: u64, inclusive: bool) -> u64 {
        let entries = self.entries();
        match entries {
            [] => 0,
            [one] => {
                let hit = if inclusive { one.key <= key } else { one.key < key };
                if hit {
                    one.count
                } else {
                    0
                }
            }
            _ if entries.len() <= SMALL_INLINE => {
                let mut acc = 0u64;
                for e in entries {
                    let hit = if inclusive { e.key <= key } else { e.key < key };
                    if !hit {
                        break;
                    }
                    acc = acc.saturating_add(e.count);
                }
                acc
            }
            _ => {
                let below = if inclusive {
                    entries.partition_point(|e| e.key <= key)
                } else {
                    entries.partition_point(|e| e.key < key)
                };
                entries
                    .iter()
                    .take(below)
                    .fold(0u64, |acc, e| acc.saturating_add(e.count))
            }
        }
    }

    fn insert(&mut self, at: usize, key: u64) {
        if self.spill.is_empty() && self.len < SMALL_INLINE {
            let mut i = self.len;
            while i > at {
                let src = self.inline.get(i - 1).copied();
                if let (Some(v), Some(dst)) = (src, self.inline.get_mut(i)) {
                    *dst = v;
                }
                i -= 1;
            }
            if let Some(slot) = self.inline.get_mut(at) {
                *slot = Entry { key, count: 1 };
            }
            self.len += 1;
            return;
        }
        if self.spill.is_empty() {
            let inline = self.inline.get(..self.len).unwrap_or(&[]);
            self.spill.extend_from_slice(inline);
        }
        self.spill.insert(at, Entry { key, count: 1 });
        self.len = self.spill.len();
    }

    fn get_mut(&mut self, i: usize) -> Option<&mut Entry> {
        if self.spill.is_empty() {
            self.inline.get_mut(i)
        } else {
            self.spill.get_mut(i)
        }
    }

    fn remove(&mut self, i: usize) {
        if self.spill.is_empty() {
            if i >= self.len {
                return;
            }
            let mut j = i;
            while j + 1 < self.len {
                let src = self.inline.get(j + 1).copied();
                if let (Some(v), Some(dst)) = (src, self.inline.get_mut(j)) {
                    *dst = v;
                }
                j += 1;
            }
            self.len -= 1;
        } else {
            self.spill.remove(i);
            self.len = self.spill.len();
        }
    }
}

/// Size at which the sorted buffer is promoted to the treap.
///
/// Below it a linear scan over a contiguous array beats a tree descent, and
/// insert/remove are a short memmove; above it the treap's O(log n) queries
/// win. 256 keeps the buffer at 4 KiB while covering the common small
/// sliding frames.
const SMALL_MAX: usize = 256;

/// Multiset of the non-NaN values in the current frame.
///
/// Keys are ordered like the values they encode, so the first entry is the
/// minimum, the last one the maximum, and the k-th smallest value can be
/// found from the counts. Small frames live in a sorted buffer, larger ones
/// in the treap; promotion happens once and never goes back, so a window
/// that oscillates around `SMALL_MAX` cannot thrash.
struct Counts {
    small: SmallBuf,
    tree: Tree,
    in_tree: bool,
    n: u64,
}

impl Default for Counts {
    fn default() -> Self {
        Counts {
            small: SmallBuf::default(),
            tree: Tree::default(),
            in_tree: false,
            n: 0,
        }
    }
}

impl Counts {
    fn push(&mut self, x: f64) {
        let key = order_key(x);
        self.n = self.n.saturating_add(1);
        if self.in_tree {
            self.tree.push_key(key);
            return;
        }
        match self.small.search(key) {
            Ok(i) => {
                if let Some(e) = self.small.get_mut(i) {
                    e.count = e.count.saturating_add(1);
                }
            }
            Err(i) => {
                if self.small.len() < SMALL_MAX {
                    self.small.insert(i, key);
                } else {
                    self.tree.nodes.reserve(self.small.len());
                    for e in self.small.entries() {
                        self.tree.push_count(e.key, e.count);
                    }
                    self.small.clear();
                    self.in_tree = true;
                    self.tree.push_key(key);
                }
            }
        }
    }

    /// Drop one copy of `x`. A stray removal of a value that is not in the
    /// multiset is ignored: SQLite never removes a row that was not stepped,
    /// but a defensive no-op keeps the counts consistent if it did.
    fn remove(&mut self, x: f64) {
        let key = order_key(x);
        if self.in_tree {
            if self.tree.remove_key(key) {
                self.n = self.n.saturating_sub(1);
            }
            return;
        }
        if let Ok(i) = self.small.search(key) {
            let mut drop = false;
            if let Some(e) = self.small.get_mut(i) {
                if e.count > 1 {
                    e.count -= 1;
                } else {
                    drop = true;
                }
            }
            if drop {
                self.small.remove(i);
            }
            self.n = self.n.saturating_sub(1);
        }
    }

    fn min(&self) -> Option<f64> {
        if self.in_tree {
            self.tree.min()
        } else {
            self.small.entries().first().map(|e| from_order_key(e.key))
        }
    }

    fn max(&self) -> Option<f64> {
        if self.in_tree {
            self.tree.max()
        } else {
            self.small.entries().last().map(|e| from_order_key(e.key))
        }
    }

    /// k-th smallest value, 0-based.
    fn kth(&self, k: u64) -> Option<f64> {
        if k >= self.n {
            return None;
        }
        if self.in_tree {
            return self.tree.kth(k);
        }
        let entries = self.small.entries();
        // One-row window (or an all-equal frame): O(1).
        if let [one] = entries {
            return Some(from_order_key(one.key));
        }
        let mut seen = 0u64;
        for e in entries {
            seen = seen.saturating_add(e.count);
            if k < seen {
                return Some(from_order_key(e.key));
            }
        }
        None
    }

    fn count_less(&self, x: f64) -> u64 {
        let key = order_key(x);
        if self.in_tree {
            self.tree.count_less(key)
        } else {
            self.small.count_below(key, false)
        }
    }

    fn count_le(&self, x: f64) -> u64 {
        let key = order_key(x);
        if self.in_tree {
            self.tree.count_le(key)
        } else {
            self.small.count_below(key, true)
        }
    }

    fn distinct_less(&self, x: f64) -> u64 {
        let key = order_key(x);
        if self.in_tree {
            self.tree.distinct_less(key)
        } else {
            self.small.entries().partition_point(|e| e.key < key) as u64
        }
    }

    fn range(&self) -> Option<f64> {
        match (self.min(), self.max()) {
            (Some(lo), Some(hi)) if lo == hi => Some(0.0),
            (Some(lo), Some(hi)) => {
                let r = hi - lo;
                if r.is_nan() {
                    None
                } else {
                    Some(r)
                }
            }
            _ => None,
        }
    }

    fn median(&self) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        if self.n % 2 == 1 {
            self.kth(self.n / 2)
        } else {
            match (self.kth(self.n / 2 - 1), self.kth(self.n / 2)) {
                (Some(a), Some(b)) => {
                    // a/2 + b/2 cannot overflow for huge finite values.
                    let m = a / 2.0 + b / 2.0;
                    if m.is_nan() {
                        None
                    } else {
                        Some(m)
                    }
                }
                _ => None,
            }
        }
    }

    fn percentile(&self, p: f64) -> Option<f64> {
        if self.n == 0 {
            return None;
        }
        let p = normalize_percent(p) / 100.0;
        // Linear interpolation between ranks (type 7): pos is in 0..=n-1.
        let pos = p * (self.n - 1) as f64;
        let lo = pos.floor() as u64;
        let hi = pos.ceil() as u64;
        let frac = pos - lo as f64;
        if frac == 0.0 {
            self.kth(lo)
        } else if frac == 1.0 {
            self.kth(hi)
        } else {
            match (self.kth(lo), self.kth(hi)) {
                (Some(a), Some(b)) => {
                    // Do not interpolate at frac 0/1: inf * 0 would be NaN.
                    let out = a * (1.0 - frac) + b * frac;
                    if out.is_nan() {
                        None
                    } else {
                        Some(out)
                    }
                }
                _ => None,
            }
        }
    }

    fn iqr(&self) -> Option<f64> {
        match (self.percentile(25.0), self.percentile(75.0)) {
            (Some(a), Some(b)) => {
                let r = b - a;
                if r.is_nan() {
                    None
                } else {
                    Some(r)
                }
            }
            _ => None,
        }
    }
}

/// Inline capacity of the stepped-row ring.
const RING_INLINE: usize = 8;

/// Heap part of the row ring: a power-of-two circular buffer.
struct RingHeap {
    buf: Vec<f64>,
    head: usize,
    mask: usize,
    len: usize,
}

impl RingHeap {
    #[inline]
    fn at(&self, pos: usize) -> Option<f64> {
        if pos >= self.len {
            return None;
        }
        self.buf.get((self.head + pos) & self.mask).copied()
    }

    #[inline]
    fn push_back(&mut self, x: f64) {
        if self.len > self.mask {
            self.grow();
        }
        let idx = (self.head + self.len) & self.mask;
        if let Some(slot) = self.buf.get_mut(idx) {
            *slot = x;
        }
        self.len += 1;
    }

    #[inline]
    fn drop_front(&mut self, k: usize) {
        let k = k.min(self.len);
        if k == 0 {
            return;
        }
        self.len -= k;
        if self.len == 0 {
            self.head = 0;
        } else {
            self.head = (self.head + k) & self.mask;
        }
    }

    #[cold]
    fn grow(&mut self) {
        let cap = self.mask + 1;
        let mut buf = vec![0.0; cap * 2];
        for i in 0..self.len {
            let v = self.buf.get((self.head + i) & self.mask).copied();
            if let (Some(slot), Some(v)) = (buf.get_mut(i), v) {
                *slot = v;
            }
        }
        self.buf = buf;
        self.head = 0;
        self.mask = cap * 2 - 1;
    }
}

/// Fixed-capacity inline ring of stepped rows.
///
/// The front is a moving start index, so a pop is O(1); the live rows are
/// `[head, head + len)` in a circular array of `RING_INLINE` slots.
struct Ring {
    buf: [f64; RING_INLINE],
    head: usize,
    len: usize,
}

impl Default for Ring {
    fn default() -> Self {
        Ring {
            buf: [0.0; RING_INLINE],
            head: 0,
            len: 0,
        }
    }
}

impl Ring {
    #[inline(always)]
    fn at(&self, pos: usize) -> Option<f64> {
        if pos >= self.len {
            return None;
        }
        self.buf.get((self.head + pos) & (RING_INLINE - 1)).copied()
    }

    #[inline(always)]
    fn push_back(&mut self, x: f64) {
        let idx = (self.head + self.len) & (RING_INLINE - 1);
        if let Some(slot) = self.buf.get_mut(idx) {
            *slot = x;
        }
        self.len += 1;
    }

    #[inline(always)]
    fn drop_front(&mut self, k: usize) {
        let k = k.min(self.len);
        if k == 0 {
            return;
        }
        self.len -= k;
        if self.len == 0 {
            self.head = 0;
        } else {
            self.head = (self.head + k) & (RING_INLINE - 1);
        }
    }

    fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }
}

/// FIFO of stepped rows that have not been returned yet.
///
/// `xValue` is called once per output row, in partition order, while
/// `xStep` is called once per row in the same order. Keeping the stepped
/// values that are still ahead of the output cursor lets `xValue` recover
/// the value of the row it is returning, even when the frame extends past
/// that row (a frame with FOLLOWING steps later rows first). `base` is the
/// partition index of the queue front, `out` the index of the next output
/// row and `last` the most recently stepped value, used as a fallback when
/// the current row has not been stepped yet (a frame that ends before it;
/// there is no argument context in `xValue`/`xFinal` to do better).
///
/// Rows live in a fixed-capacity inline ring first; a frame that queues more
/// than `RING_INLINE` rows moves them, once, to a doubling heap ring. While
/// `spill` is set the inline ring is empty and unused, so the common short
/// frame only ever touches the inline array.
///
/// A NULL is queued as NaN (real values are never NaN), which keeps the
/// queue at 8 bytes per row instead of 16.
struct Stepped {
    rows: Ring,
    spill: Option<RingHeap>,
    base: u64,
    out: u64,
    last: Option<f64>,
    /// Value of the most recently stepped row (None for NULL), cached so the
    /// common "the current row is the newest queued row" lookup skips the ring.
    newest: Option<f64>,
}

impl Default for Stepped {
    fn default() -> Self {
        Stepped {
            rows: Ring::default(),
            spill: None,
            base: 0,
            out: 0,
            last: None,
            newest: None,
        }
    }
}

impl Stepped {
    #[inline(always)]
    fn push(&mut self, v: Option<f64>) {
        self.newest = v;
        if let Some(x) = v {
            self.last = Some(x);
        }
        let x = match v {
            Some(x) => x,
            None => f64::NAN,
        };
        if let Some(h) = &mut self.spill {
            h.push_back(x);
        } else if self.rows.len < RING_INLINE {
            self.rows.push_back(x);
        } else {
            self.spill(x);
        }
    }

    /// Move the inline rows to a heap ring, then queue `x`.
    #[inline(never)]
    fn spill(&mut self, x: f64) {
        let mut heap = RingHeap {
            buf: vec![0.0; RING_INLINE * 2],
            head: 0,
            mask: RING_INLINE * 2 - 1,
            len: 0,
        };
        for i in 0..self.rows.len {
            if let Some(v) = self.rows.at(i) {
                heap.push_back(v);
            }
        }
        heap.push_back(x);
        self.rows.clear();
        self.spill = Some(heap);
    }

    #[inline(always)]
    fn next(&mut self) -> Option<f64> {
        let i = self.out;
        self.out = self.out.saturating_add(1);
        let len = match &self.spill {
            Some(h) => h.len,
            None => self.rows.len,
        };
        let pos = i.saturating_sub(self.base) as usize;
        let current = if i < self.base {
            self.last
        } else if pos + 1 == len {
            // The row being returned is the newest stepped row: its value is
            // already at hand, no ring lookup needed.
            self.newest
        } else {
            let raw = if pos < len {
                match &self.spill {
                    Some(h) => h.at(pos),
                    None => self.rows.at(pos),
                }
            } else {
                None
            };
            match raw {
                // The row is known: a NULL stays NULL, it must not inherit
                // the value of an earlier row.
                Some(v) if v.is_nan() => None,
                Some(v) => Some(v),
                // The row has not been stepped yet; there is no argument
                // context here, so the last stepped value is the best guess.
                None => self.last,
            }
        };
        // Drop the rows up to the new output cursor, oldest first. Each row
        // is dropped at most once over the whole partition, so this is O(1)
        // amortized even though one call can drop several rows.
        let want = self.out.saturating_sub(self.base);
        match &mut self.spill {
            Some(h) => {
                let drop = want.min(h.len as u64) as usize;
                h.drop_front(drop);
                self.base = self.base.saturating_add(drop as u64);
            }
            None => {
                let drop = want.min(self.rows.len as u64) as usize;
                self.rows.drop_front(drop);
                self.base = self.base.saturating_add(drop as u64);
            }
        }
        current
    }
}

/// Multiset of the frame plus the row order needed to rank the current row.
#[derive(Default)]
struct RankState {
    values: Counts,
    rows: Stepped,
    /// Most recently stepped value; the current row for frames that end at it.
    last: Option<f64>,
}

impl RankState {
    fn step_value(&mut self, x: f64) {
        self.values.push(x);
        self.rows.push(Some(x));
        self.last = Some(x);
    }

    fn skip(&mut self) {
        self.rows.push(None);
    }

    /// The current row's value, or None when the frame is empty.
    fn current(&self) -> Option<f64> {
        if self.values.n == 0 {
            None
        } else {
            self.last
        }
    }

    fn rank(&self, current: Option<f64>) -> i64 {
        match current {
            Some(x) => (self.values.count_less(x) + 1) as i64,
            None => 1,
        }
    }

    fn dense_rank(&self, current: Option<f64>) -> i64 {
        match current {
            Some(x) => (self.values.distinct_less(x) + 1) as i64,
            None => 1,
        }
    }

    fn percent_rank(&self, current: Option<f64>) -> f64 {
        let n = self.values.n;
        if n <= 1 {
            return 0.0;
        }
        let rank = self.rank(current) as f64;
        (rank - 1.0) / (n - 1) as f64
    }

    fn cume_dist(&self, current: Option<f64>) -> f64 {
        let n = self.values.n;
        if n == 0 {
            return 0.0;
        }
        match current {
            Some(x) => self.values.count_le(x) as f64 / n as f64,
            None => 0.0,
        }
    }
}

struct RankX;

impl Aggregate<RankState, i64> for RankX {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RankState> {
        Ok(RankState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        match number(ctx, 0)? {
            Some(x) => acc.step_value(x),
            None => acc.skip(),
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RankState>) -> Result<i64> {
        Ok(acc.as_ref().map_or(1, |a| a.rank(a.rows.last)))
    }
}

impl WindowAggregate<RankState, i64> for RankX {
    fn value(&self, acc: Option<&mut RankState>) -> Result<i64> {
        match acc {
            Some(a) => {
                let current = a.current();
                Ok(a.rank(current))
            }
            None => Ok(1),
        }
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.remove(x);
        }
        Ok(())
    }
}

struct DenseRankX;

impl Aggregate<RankState, i64> for DenseRankX {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RankState> {
        Ok(RankState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        match number(ctx, 0)? {
            Some(x) => acc.step_value(x),
            None => acc.skip(),
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RankState>) -> Result<i64> {
        Ok(acc.as_ref().map_or(1, |a| a.dense_rank(a.rows.last)))
    }
}

impl WindowAggregate<RankState, i64> for DenseRankX {
    fn value(&self, acc: Option<&mut RankState>) -> Result<i64> {
        match acc {
            Some(a) => {
                let current = a.current();
                Ok(a.dense_rank(current))
            }
            None => Ok(1),
        }
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.remove(x);
        }
        Ok(())
    }
}

struct PercentRankX;

impl Aggregate<RankState, f64> for PercentRankX {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RankState> {
        Ok(RankState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        match number(ctx, 0)? {
            Some(x) => acc.step_value(x),
            None => acc.skip(),
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RankState>) -> Result<f64> {
        Ok(acc.as_ref().map_or(0.0, |a| a.percent_rank(a.rows.last)))
    }
}

impl WindowAggregate<RankState, f64> for PercentRankX {
    fn value(&self, acc: Option<&mut RankState>) -> Result<f64> {
        match acc {
            Some(a) => {
                let current = a.current();
                Ok(a.percent_rank(current))
            }
            None => Ok(0.0),
        }
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.remove(x);
        }
        Ok(())
    }
}

struct CumeDistX;

impl Aggregate<RankState, f64> for CumeDistX {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<RankState> {
        Ok(RankState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        match number(ctx, 0)? {
            Some(x) => acc.step_value(x),
            None => acc.skip(),
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<RankState>) -> Result<f64> {
        Ok(acc.as_ref().map_or(0.0, |a| a.cume_dist(a.rows.last)))
    }
}

impl WindowAggregate<RankState, f64> for CumeDistX {
    fn value(&self, acc: Option<&mut RankState>) -> Result<f64> {
        match acc {
            Some(a) => {
                let current = a.current();
                Ok(a.cume_dist(current))
            }
            None => Ok(0.0),
        }
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut RankState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.remove(x);
        }
        Ok(())
    }
}

/// Position counter and (latched) bucket count for `ntile_x`.
#[derive(Default)]
struct NtileState {
    position: u64,
    /// Latched bucket count; 0 means "not seen yet".
    buckets: u64,
}

impl NtileState {
    #[inline]
    fn bucket(&self) -> i64 {
        let b = if self.buckets == 0 { 1 } else { self.buckets };
        // Integer modulo: exact round-robin, one division per row.
        (self.position.saturating_sub(1) % b) as i64 + 1
    }
}

struct NtileX;

impl Aggregate<NtileState, i64> for NtileX {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<NtileState> {
        Ok(NtileState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut NtileState) -> Result<()> {
        if acc.buckets == 0 {
            if let Some(b) = ctx.get::<Option<f64>>(1)? {
                if !b.is_nan() {
                    // Clamp first: the cast then saturates to 1..=1000.
                    acc.buckets = b.clamp(1.0, 1000.0) as u64;
                }
            }
        }
        if number(ctx, 0)?.is_some() {
            acc.position = acc.position.saturating_add(1);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<NtileState>) -> Result<i64> {
        Ok(acc.as_ref().map_or(1, NtileState::bucket))
    }
}

impl WindowAggregate<NtileState, i64> for NtileX {
    fn value(&self, acc: Option<&mut NtileState>) -> Result<i64> {
        Ok(acc.as_ref().map_or(1, |a| a.bucket()))
    }

    /// The bucket of a row depends only on its position in the partition,
    /// never on the frame contents, so leaving rows change nothing.
    fn inverse(&self, _ctx: &mut Context<'_>, _acc: &mut NtileState) -> Result<()> {
        Ok(())
    }
}

/// Number of non-NULL values in the frame.
#[derive(Default)]
struct CountState {
    n: u64,
}

struct RunningCount;

impl Aggregate<CountState, i64> for RunningCount {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<CountState> {
        Ok(CountState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut CountState) -> Result<()> {
        if number(ctx, 0)?.is_some() {
            acc.n = acc.n.saturating_add(1);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<CountState>) -> Result<i64> {
        Ok(acc.map_or(0, |a| a.n as i64))
    }
}

impl WindowAggregate<CountState, i64> for RunningCount {
    fn value(&self, acc: Option<&mut CountState>) -> Result<i64> {
        Ok(acc.map_or(0, |a| a.n as i64))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut CountState) -> Result<()> {
        if number(ctx, 0)?.is_some() {
            acc.n = acc.n.saturating_sub(1);
        }
        Ok(())
    }
}

struct RunningRange;

impl Aggregate<Counts, Option<f64>> for RunningRange {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Counts> {
        Ok(Counts::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(Counts::range))
    }
}

impl WindowAggregate<Counts, Option<f64>> for RunningRange {
    fn value(&self, acc: Option<&mut Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(|a| a.range()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

struct RunningMedian;

impl Aggregate<Counts, Option<f64>> for RunningMedian {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Counts> {
        Ok(Counts::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(Counts::median))
    }
}

impl WindowAggregate<Counts, Option<f64>> for RunningMedian {
    fn value(&self, acc: Option<&mut Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(|a| a.median()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

/// Multiset plus the latched percentile.
#[derive(Default)]
struct PercentileState {
    values: Counts,
    p: Option<f64>,
}

impl PercentileState {
    fn value(&self) -> Option<f64> {
        self.values.percentile(self.p.unwrap_or(50.0))
    }
}

struct RunningPercentile;

impl Aggregate<PercentileState, Option<f64>> for RunningPercentile {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<PercentileState> {
        Ok(PercentileState::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut PercentileState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.push(x);
        }
        // Latch the first usable p so the result does not depend on rows
        // that later leave the frame (same convention as `ewma`'s alpha).
        if acc.p.is_none() {
            if let Some(p) = ctx.get::<Option<f64>>(1)? {
                if !p.is_nan() {
                    acc.p = Some(p.clamp(0.0, 100.0));
                }
            }
        }
        Ok(())
    }

    fn finalize(
        &self,
        _ctx: &mut Context<'_>,
        acc: Option<PercentileState>,
    ) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(PercentileState::value))
    }
}

impl WindowAggregate<PercentileState, Option<f64>> for RunningPercentile {
    fn value(&self, acc: Option<&mut PercentileState>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(|a| a.value()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut PercentileState) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.values.remove(x);
        }
        Ok(())
    }
}

/// Interquartile range (P75 - P25, type 7) of the frame.
struct RunningIqr;

impl Aggregate<Counts, Option<f64>> for RunningIqr {
    fn init(&self, _ctx: &mut Context<'_>) -> Result<Counts> {
        Ok(Counts::default())
    }

    fn step(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.push(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut Context<'_>, acc: Option<Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(Counts::iqr))
    }
}

impl WindowAggregate<Counts, Option<f64>> for RunningIqr {
    fn value(&self, acc: Option<&mut Counts>) -> Result<Option<f64>> {
        Ok(acc.as_ref().and_then(|a| a.iqr()))
    }

    fn inverse(&self, ctx: &mut Context<'_>, acc: &mut Counts) -> Result<()> {
        if let Some(x) = number(ctx, 0)? {
            acc.remove(x);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO t VALUES (1, 1), (2, 1), (3, 2), (4, 4);",
        )?;
        Ok(db)
    }

    fn ints(db: &Connection, sql: &str) -> Result<Vec<Option<i64>>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    fn floats(db: &Connection, sql: &str) -> Result<Vec<Option<f64>>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    fn pairs(db: &Connection, sql: &str) -> Result<Vec<(Option<f64>, Option<f64>)>> {
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    fn close(got: Option<f64>, want: f64) -> bool {
        got.map_or(false, |x| (x - want).abs() < 1e-9)
    }

    fn assert_close(got: &[Option<f64>], want: &[f64]) {
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert!(close(*g, *w), "got {:?}, want {}", g, w);
        }
    }

    #[test]
    fn rank_family_on_the_default_frame() -> Result<()> {
        let db = setup()?;
        // rank_x / dense_rank_x agree with SQLite's built-ins on the
        // default RANGE UNBOUNDED PRECEDING frame.
        let mut stmt = db.prepare(
            "SELECT rank_x(x) OVER (ORDER BY x), rank() OVER (ORDER BY x),
                    dense_rank_x(x) OVER (ORDER BY x), dense_rank() OVER (ORDER BY x)
             FROM t ORDER BY x",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (our_rank, rank, our_dense, dense) = row?;
            assert_eq!(our_rank, rank);
            assert_eq!(our_dense, dense);
        }
        // percent_rank_x / cume_dist_x only see the current frame, so they
        // are running values here: 0, 0, 1, 1 and 1, 1, 1, 1. They reach the
        // built-in values at the last row.
        assert_eq!(
            floats(
                &db,
                "SELECT percent_rank_x(x) OVER (ORDER BY x) FROM t ORDER BY x"
            )?,
            vec![Some(0.0), Some(0.0), Some(1.0), Some(1.0)]
        );
        assert_eq!(
            floats(
                &db,
                "SELECT cume_dist_x(x) OVER (ORDER BY x) FROM t ORDER BY x"
            )?,
            vec![Some(1.0), Some(1.0), Some(1.0), Some(1.0)]
        );
        // A NULL row is skipped by the multiset but still gets a result:
        // there is no value to rank, so the rank is 1.
        db.execute_batch("INSERT INTO t VALUES (5, NULL);")?;
        assert_eq!(
            ints(
                &db,
                "SELECT rank_x(x) OVER (ORDER BY id) FROM t ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(3), Some(4), Some(1)]
        );
        Ok(())
    }

    #[test]
    fn rank_family_tracks_a_sliding_frame() -> Result<()> {
        let db = setup()?;
        db.execute_batch(
            "CREATE TABLE s(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO s VALUES (1, 30), (2, 10), (3, 40), (4, 20), (5, 50);",
        )?;
        // Frame {i-2 .. i}: 30 / 30,10 / 30,10,40 / 10,40,20 / 40,20,50.
        assert_eq!(
            ints(
                &db,
                "SELECT rank_x(x) OVER (ORDER BY id
                     ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM s ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(3), Some(2), Some(3)]
        );
        // Frame {i-1 .. i+1}: rows after the current one are stepped first,
        // so this checks that the current row is recovered in order.
        assert_eq!(
            ints(
                &db,
                "SELECT rank_x(x) OVER (ORDER BY id
                     ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM s ORDER BY id"
            )?,
            vec![Some(2), Some(1), Some(3), Some(1), Some(2)]
        );
        assert_eq!(
            ints(
                &db,
                "SELECT dense_rank_x(x) OVER (ORDER BY id
                     ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM s ORDER BY id"
            )?,
            vec![Some(2), Some(1), Some(3), Some(1), Some(2)]
        );
        // percent_rank / cume_dist over the {i-2 .. i} frame.
        assert_close(
            &floats(
                &db,
                "SELECT percent_rank_x(x) OVER (ORDER BY id
                     ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM s ORDER BY id",
            )?,
            &[0.0, 0.0, 1.0, 0.5, 1.0],
        );
        assert_close(
            &floats(
                &db,
                "SELECT cume_dist_x(x) OVER (ORDER BY id
                     ROWS BETWEEN 2 PRECEDING AND CURRENT ROW) FROM s ORDER BY id",
            )?,
            &[1.0, 0.5, 1.0, 2.0 / 3.0, 1.0],
        );
        Ok(())
    }

    #[test]
    fn running_count_and_range_match_builtin_aggregates() -> Result<()> {
        let db = setup()?;
        db.execute_batch("INSERT INTO t VALUES (5, NULL), (6, 3), (7, 5);")?;
        for (got, want) in pairs(
            &db,
            "SELECT running_count(x) OVER w, count(x) OVER w FROM t
             WINDOW w AS (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
             ORDER BY id",
        )? {
            assert_eq!(got, want);
        }
        for (got, want) in pairs(
            &db,
            "SELECT running_range(x) OVER w, max(x) OVER w - min(x) OVER w FROM t
             WINDOW w AS (ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW)
             ORDER BY id",
        )? {
            assert_eq!(got, want);
        }
        // Both frame boundaries move: inverse on both sides.
        for (got, want) in pairs(
            &db,
            "SELECT running_range(x) OVER w, max(x) OVER w - min(x) OVER w FROM t
             WINDOW w AS (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)
             ORDER BY id",
        )? {
            assert_eq!(got, want);
        }
        Ok(())
    }

    #[test]
    fn running_median_and_percentile_handle_inverse() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE m(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO m VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 100);",
        )?;
        let w = "OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)";
        assert_close(
            &floats(
                &db,
                &format!("SELECT running_median(x) {} FROM m ORDER BY id", w),
            )?,
            &[1.0, 1.5, 2.5, 3.5, 52.0],
        );
        assert_close(
            &floats(
                &db,
                &format!("SELECT running_percentile(x, 25) {} FROM m ORDER BY id", w),
            )?,
            &[1.0, 1.25, 2.25, 3.25, 28.0],
        );
        assert_close(
            &floats(
                &db,
                &format!("SELECT running_percentile(x, 75) {} FROM m ORDER BY id", w),
            )?,
            &[1.0, 1.75, 2.75, 3.75, 76.0],
        );
        // p is clamped to 0..=100; NULL p means the median.
        assert_close(
            &floats(
                &db,
                &format!("SELECT running_percentile(x, 150) {} FROM m ORDER BY id", w),
            )?,
            &[1.0, 2.0, 3.0, 4.0, 100.0],
        );
        assert_close(
            &floats(
                &db,
                &format!("SELECT running_percentile(x, -5) {} FROM m ORDER BY id", w),
            )?,
            &[1.0, 1.0, 2.0, 3.0, 4.0],
        );
        assert_close(
            &floats(
                &db,
                &format!(
                    "SELECT running_percentile(x, NULL) {} FROM m ORDER BY id",
                    w
                ),
            )?,
            &[1.0, 1.5, 2.5, 3.5, 52.0],
        );
        // The first p wins, later rows do not change it.
        assert_close(
            &floats(
                &db,
                "SELECT running_percentile(x, p) OVER (ORDER BY id) FROM
                     (SELECT 1 id, 10 x, 0 p UNION ALL SELECT 2, 20, 100)
                 ORDER BY id",
            )?,
            &[10.0, 10.0],
        );
        Ok(())
    }

    #[test]
    fn ntile_spreads_rows_over_buckets() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE n(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO n VALUES (1, 10), (2, 20), (3, 30), (4, 40),
                                  (5, 50), (6, 60), (7, 70);",
        )?;
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 3) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![
                Some(1),
                Some(2),
                Some(3),
                Some(1),
                Some(2),
                Some(3),
                Some(1)
            ]
        );
        // buckets are clamped to 1..=1000.
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 0) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![Some(1); 7]
        );
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 5000) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
                Some(7)
            ]
        );
        // NULL rows are ignored: they repeat the previous position.
        db.execute_batch("INSERT INTO n VALUES (8, NULL);")?;
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 2) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![
                Some(1),
                Some(2),
                Some(1),
                Some(2),
                Some(1),
                Some(2),
                Some(1),
                Some(1)
            ]
        );
        Ok(())
    }

    #[test]
    fn ntile_edge_cases() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE n(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO n VALUES (1, 10), (2, NULL), (3, 30), (4, NULL);",
        )?;
        // A NULL bucket argument means one bucket; a NULL x never advances
        // the position.
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, NULL) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(1), Some(1)]
        );
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 2) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(2), Some(2)]
        );
        // More buckets than rows: rows still get distinct buckets.
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(x, 1000) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(2), Some(2)]
        );
        // All x NULL: position never advances, every row is bucket 1.
        assert_eq!(
            ints(
                &db,
                "SELECT ntile_x(NULL, 5) OVER (ORDER BY id) FROM n ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(1), Some(1)]
        );
        Ok(())
    }

    #[test]
    fn degenerate_values_still_produce_sane_results() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE e(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO e VALUES (1, 7), (2, 7), (3, 7), (4, NULL), (5, 9);",
        )?;
        // All non-NULL values before row 5 are equal: rank 1, cume_dist 1.
        assert_eq!(
            ints(
                &db,
                "SELECT rank_x(x) OVER (ORDER BY id) FROM e ORDER BY id"
            )?,
            vec![Some(1), Some(1), Some(1), Some(1), Some(4)]
        );
        assert_eq!(
            floats(
                &db,
                "SELECT cume_dist_x(x) OVER (ORDER BY id) FROM e ORDER BY id"
            )?,
            vec![Some(1.0), Some(1.0), Some(1.0), Some(1.0), Some(1.0)]
        );
        assert_close(
            &floats(
                &db,
                "SELECT percent_rank_x(x) OVER (ORDER BY id) FROM e ORDER BY id",
            )?,
            &[0.0, 0.0, 0.0, 0.0, 1.0],
        );
        // NULL rows are ignored by the order statistics.
        assert_eq!(
            ints(
                &db,
                "SELECT running_count(x) OVER (ORDER BY id) FROM e ORDER BY id"
            )?,
            vec![Some(1), Some(2), Some(3), Some(3), Some(4)]
        );
        assert_close(
            &floats(
                &db,
                "SELECT running_median(x) OVER (ORDER BY id) FROM e ORDER BY id",
            )?,
            &[7.0, 7.0, 7.0, 7.0, 7.0],
        );
        assert_close(
            &floats(
                &db,
                "SELECT running_range(x) OVER (ORDER BY id) FROM e ORDER BY id",
            )?,
            &[0.0, 0.0, 0.0, 0.0, 2.0],
        );
        assert_close(
            &floats(
                &db,
                "SELECT running_iqr(x) OVER (ORDER BY id) FROM e ORDER BY id",
            )?,
            &[0.0, 0.0, 0.0, 0.0, 0.5],
        );
        // An empty frame yields NULL for the optional aggregates.
        assert_eq!(
            floats(
                &db,
                "SELECT running_median(x) OVER (ORDER BY id
                     ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING) FROM e ORDER BY id",
            )?,
            vec![None, Some(7.0), Some(7.0), Some(7.0), None]
        );
        assert_eq!(
            floats(
                &db,
                "SELECT running_iqr(x) OVER (ORDER BY id
                     ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING) FROM e ORDER BY id",
            )?,
            vec![None, Some(0.0), Some(0.0), Some(0.0), None]
        );
        Ok(())
    }

    #[test]
    fn percentile_extremes_and_clamping() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE m(x REAL);
             INSERT INTO m VALUES (1), (2), (3), (4);",
        )?;
        let p = |v: &str| {
            floats(
                &db,
                &format!("SELECT running_percentile(x, {}) FROM m", v),
            )
        };
        assert_eq!(p("0")?, vec![Some(1.0)]);
        assert_eq!(p("100")?, vec![Some(4.0)]);
        assert_eq!(p("50")?, vec![Some(2.5)]);
        assert_eq!(p("25")?, vec![Some(1.75)]);
        // NaN falls back to the median; infinities clamp to the ends.
        assert_eq!(normalize_percent(f64::NAN), 50.0);
        assert_eq!(p("1e999")?, vec![Some(4.0)]);
        assert_eq!(p("-1e999")?, vec![Some(1.0)]);
        // A single row has no spread, whatever p is.
        assert_eq!(
            floats(
                &db,
                "SELECT running_percentile(x, 100) FROM m WHERE x = 3",
            )?,
            vec![Some(3.0)]
        );
        assert_eq!(
            floats(
                &db,
                "SELECT running_iqr(x) FROM m WHERE x = 3",
            )?,
            vec![Some(0.0)]
        );
        // Duplicates collapse to the same value.
        db.execute_batch(
            "CREATE TABLE d(x REAL);
             INSERT INTO d VALUES (5), (5), (5), (5);",
        )?;
        assert_eq!(
            floats(&db, "SELECT running_median(x) FROM d")?,
            vec![Some(5.0)]
        );
        assert_eq!(floats(&db, "SELECT running_iqr(x) FROM d")?, vec![Some(0.0)]);
        Ok(())
    }

    #[test]
    fn inverse_matches_recomputation_on_a_sliding_frame() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch(
            "CREATE TABLE s(id INTEGER PRIMARY KEY, x REAL);
             INSERT INTO s VALUES (1, 5), (2, 1), (3, 4), (4, 2), (5, 8), (6, 3);",
        )?;
        let xs = [5.0, 1.0, 4.0, 2.0, 8.0, 3.0];
        let sorted = |v: &[f64]| {
            let mut w = v.to_vec();
            w.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            w
        };
        let pct = |v: &[f64], p: f64| -> f64 {
            let w = sorted(v);
            let pos = p / 100.0 * (w.len() - 1) as f64;
            let lo = pos.floor() as usize;
            let hi = pos.ceil() as usize;
            w[lo] * (1.0 - (pos - lo as f64)) + w[hi] * (pos - lo as f64)
        };
        let frame = |i: usize, back: usize, fwd: usize| {
            let lo = i.saturating_sub(back);
            let hi = (i + fwd + 1).min(xs.len());
            xs[lo..hi].to_vec()
        };
        // Median with both boundaries moving.
        let got = floats(
            &db,
            "SELECT running_median(x) OVER (ORDER BY id
                 ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING) FROM s ORDER BY id",
        )?;
        let want: Vec<f64> = (0..xs.len())
            .map(|i| {
                let w = sorted(&frame(i, 2, 1));
                if w.len() % 2 == 1 {
                    w[w.len() / 2]
                } else {
                    w[w.len() / 2 - 1] / 2.0 + w[w.len() / 2] / 2.0
                }
            })
            .collect();
        assert_close(&got, &want);
        // Percentile and IQR over the same frame.
        let got = floats(
            &db,
            "SELECT running_percentile(x, 25) OVER (ORDER BY id
                 ROWS BETWEEN 1 PRECEDING AND 2 FOLLOWING) FROM s ORDER BY id",
        )?;
        let want: Vec<f64> = (0..xs.len()).map(|i| pct(&frame(i, 1, 2), 25.0)).collect();
        assert_close(&got, &want);
        let got = floats(
            &db,
            "SELECT running_iqr(x) OVER (ORDER BY id
                 ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING) FROM s ORDER BY id",
        )?;
        let want: Vec<f64> = (0..xs.len())
            .map(|i| {
                let w = frame(i, 2, 2);
                pct(&w, 75.0) - pct(&w, 25.0)
            })
            .collect();
        assert_close(&got, &want);
        Ok(())
    }

    #[test]
    fn large_partition_stays_exact() -> Result<()> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        // 10_000 rows: past SMALL_MAX, so this exercises the treap.
        db.execute_batch(
            "CREATE TABLE big(x REAL);
             WITH RECURSIVE c(i) AS (
                 SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 10000
             )
             INSERT INTO big SELECT i FROM c;",
        )?;
        assert_eq!(
            floats(&db, "SELECT running_median(x) FROM big")?,
            vec![Some(5000.5)]
        );
        assert_eq!(
            floats(&db, "SELECT running_percentile(x, 0) FROM big")?,
            vec![Some(1.0)]
        );
        assert_eq!(
            floats(&db, "SELECT running_percentile(x, 100) FROM big")?,
            vec![Some(10000.0)]
        );
        assert_close(
            &floats(&db, "SELECT running_iqr(x) FROM big")?,
            &[4999.5],
        );
        assert_eq!(
            ints(
                &db,
                "SELECT rank_x(x) OVER (ORDER BY x) FROM big
                 ORDER BY x DESC LIMIT 1",
            )?,
            vec![Some(10000)]
        );
        assert_eq!(
            ints(
                &db,
                "SELECT dense_rank_x(x) OVER (ORDER BY x) FROM big
                 ORDER BY x DESC LIMIT 1",
            )?,
            vec![Some(10000)]
        );
        Ok(())
    }

    #[test]
    fn counts_match_a_sorted_model() {
        // Pure-Rust check of the hybrid multiset, crossing SMALL_MAX so the
        // promotion to the treap is exercised too.
        let mut counts = Counts::default();
        let mut model: Vec<f64> = Vec::new();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for i in 0..2000u64 {
            let x = ((next() % 1000) as f64) - 500.0;
            counts.push(x);
            let k = order_key(x);
            let at = model
                .binary_search_by(|y| order_key(*y).cmp(&k))
                .unwrap_or_else(|j| j);
            model.insert(at, x);
            if i % 3 == 2 {
                let y = model[(next() % model.len() as u64) as usize];
                counts.remove(y);
                let ky = order_key(y);
                if let Ok(j) = model.binary_search_by(|v| order_key(*v).cmp(&ky)) {
                    model.remove(j);
                }
            }
            assert_eq!(counts.n, model.len() as u64);
            assert_eq!(counts.min(), model.first().copied());
            assert_eq!(counts.max(), model.last().copied());
            for k in [0u64, model.len() as u64 / 2, model.len() as u64] {
                assert_eq!(counts.kth(k), model.get(k as usize).copied());
            }
            let probe = ((next() % 1000) as f64) - 500.0;
            let pk = order_key(probe);
            assert_eq!(
                counts.count_less(probe),
                model.iter().filter(|&&y| order_key(y) < pk).count() as u64
            );
            assert_eq!(
                counts.count_le(probe),
                model.iter().filter(|&&y| order_key(y) <= pk).count() as u64
            );
            let mut keys: Vec<u64> = model
                .iter()
                .map(|&y| order_key(y))
                .filter(|&y| y < pk)
                .collect();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(counts.distinct_less(probe), keys.len() as u64);
        }
    }
}
