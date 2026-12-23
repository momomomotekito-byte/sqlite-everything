//! Approximate nearest-neighbour search over an IVF (inverted file) index.
//!
//! `ann_build(vectors, clusters)` builds an index from
//! `'id:a,b,c;id2:a,b,c'` (comma-separated f64 components, ';' between
//! entries). Malformed entries, empty ids, duplicate ids (first wins) and
//! vectors whose dimension differs from the first valid vector are skipped;
//! text with no usable entry is NULL. `clusters` is clamped to 1..256 and to
//! the number of vectors. k-means is deterministic: k-means++ seeding from a
//! fixed splitmix64 seed, then Lloyd iterations with Elkan's triangle-
//! inequality pruning (at most 10 iterations, stopping early when the
//! centroids stop moving). An empty cluster is re-seeded from the point
//! farthest from its centroid.
//!
//! `ann_query(index, query, k)` visits clusters in increasing order of the
//! distance lower bound `max(0, d(query, centroid) - radius)`, where the
//! radius is the largest member distance of the cluster, and stops as soon as
//! the current k-th distance is below the next lower bound (so nothing that
//! could enter the top-k is ever skipped). `ann_query_n(index, query, k,
//! nprobe)` visits the `nprobe` nearest centroid clusters instead, skipping
//! only clusters whose lower bound already exceeds the k-th distance. Both
//! rank the candidates by exact L2 distance and return
//! `'id1:dist1|id2:dist2'` (`k` is clamped to 1..1000, `nprobe` to
//! 1..clusters). Invalid indexes, unparseable queries and dimension
//! mismatches are NULL.
//!
//! `ann_recall(index, vectors, k)` queries every vector with the default
//! probe budget and averages the fraction of the exact brute-force top-k ids
//! that the approximate search found (0..1).
//!
//! `ann_size` is the number of entries, `ann_dim` the vector dimension,
//! `ann_centroids` formats the centroids as `'c1|c2|...'` (each `'a,b,c'`),
//! `ann_stats` summarises the index as
//! `'dim:..,clusters:..,entries:..,min:..,max:..,avg:..'` (cluster sizes) and
//! `ann_is_valid` is 1 for a well-formed index, 0 otherwise (NULL input
//! stays NULL).
//!
//! Serialized index (BLOB, every integer and float little-endian):
//!
//! ```text
//! magic     4 bytes   b"ANIV"
//! version   1 byte    1
//! dim       u32       vector dimension
//! clusters  u32       number of centroids (1..256)
//! centroids clusters * dim * f32   centroid components
//! per cluster:
//!   count   u32       number of entries in this cluster
//!   per entry:
//!     id_len u32      id length in bytes
//!     id     id_len bytes (UTF-8)
//!     vector dim * f32   components
//! ```
//!
//! Parsing rejects an unknown magic or version, zero dim or clusters,
//! truncated or oversized data, non-finite components, invalid UTF-8 ids,
//! duplicate ids and trailing bytes.
//!
//! Distance computations run in f32: a portable kernel everywhere, plus an
//! AVX2+FMA kernel on x86_64 selected at runtime when the CPU supports it.
//! The kernels differ only in f32 summation order; the serialized format is
//! unaffected.
//!
//! Parsed indexes are cached per thread (LRU over the exact BLOB bytes) so
//! repeated queries against the same index skip parsing; the cache is an
//! implementation detail and never changes the result of a function.

use crate::util::{flags, int, s};
use rusqlite::{functions::Context, Connection, Result};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

/// Serialization magic: "ANN inverted-file index".
const MAGIC: &[u8; 4] = b"ANIV";
/// Serialization version.
const VERSION: u8 = 1;
/// Upper bound on the number of clusters.
const MAX_CLUSTERS: usize = 256;
/// Upper bound on k.
const MAX_K: usize = 1000;
/// Maximum k-means iterations. Elkan's pruning keeps each iteration cheap, and
/// ten iterations already land within ~0.1% of the converged inertia.
const MAX_ITER: usize = 10;
/// k-means++ seeding seed: fixed so the same input always builds the same index.
const KMEANS_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
/// Minimum number of clusters probed per query.
const PROBE: usize = 3;
/// Parsed indexes kept per thread.
const CACHE_ENTRIES: usize = 4;
/// Upper bound on the bytes of cached index BLOBs per thread.
const CACHE_MAX_BYTES: usize = 64 << 20;

pub fn register(db: &Connection) -> Result<()> {
    db.create_scalar_function("ann_build", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), int_arg(ctx, 1)) {
            (Some(text), Some(clusters)) => build(&text, clusters),
            _ => None,
        })
    })?;
    db.create_scalar_function("ann_query", 3, flags(), |ctx| {
        Ok(
            match (blob_arg(ctx, 0), text_arg(ctx, 1), int_arg(ctx, 2)) {
                (Some(bytes), Some(query), Some(k)) => run_query(bytes, &query, k),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("ann_query_n", 4, flags(), |ctx| {
        Ok(
            match (
                blob_arg(ctx, 0),
                text_arg(ctx, 1),
                int_arg(ctx, 2),
                int_arg(ctx, 3),
            ) {
                (Some(bytes), Some(query), Some(k), Some(nprobe)) => {
                    run_query_n(bytes, &query, k, nprobe)
                }
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("ann_size", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0)
            .and_then(parse_cached)
            .map(|index| i64::try_from(index.entry_count()).unwrap_or(i64::MAX)))
    })?;
    db.create_scalar_function("ann_dim", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0)
            .and_then(parse_cached)
            .map(|index| i64::try_from(index.dim).unwrap_or(i64::MAX)))
    })?;
    db.create_scalar_function("ann_centroids", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0)
            .and_then(parse_cached)
            .map(|index| centroids_text(&index)))
    })?;
    db.create_scalar_function("ann_stats", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0)
            .and_then(parse_cached)
            .map(|index| stats_text(&index)))
    })?;
    db.create_scalar_function("ann_recall", 3, flags(), |ctx| {
        Ok(
            match (blob_arg(ctx, 0), text_arg(ctx, 1), int_arg(ctx, 2)) {
                (Some(bytes), Some(text), Some(k)) => parse_cached(bytes).and_then(|index| {
                    let queries = parse_entries(&text)?;
                    recall(&index, &queries, clamp_k(k))
                }),
                _ => None,
            },
        )
    })?;
    db.create_scalar_function("ann_is_valid", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0).map(|bytes| i64::from(parse_cached(bytes).is_some())))
    })?;
    Ok(())
}

/// TEXT argument; NULL or a non-text value yields None.
fn text_arg(ctx: &Context<'_>, i: usize) -> Option<String> {
    s(ctx, i).ok()
}

/// INTEGER argument; NULL or a non-integer value yields None.
fn int_arg(ctx: &Context<'_>, i: usize) -> Option<i64> {
    int(ctx, i).ok()
}

/// BLOB argument borrowed from SQLite; NULL or a non-BLOB value yields None.
fn blob_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a [u8]> {
    ctx.get_raw(i).as_blob_or_null().ok().flatten()
}

/// Clamp k to 1..1000.
fn clamp_k(k: i64) -> usize {
    usize::try_from(k.clamp(1, MAX_K as i64)).unwrap_or(1)
}

/// Clamp the requested cluster count to 1..256 and to the number of points.
fn cluster_count(requested: i64, points: usize) -> usize {
    let requested = usize::try_from(requested.clamp(1, MAX_CLUSTERS as i64)).unwrap_or(1);
    requested.min(points.max(1))
}

/// One input vector: a string id and its f32 components.
struct Entry {
    id: String,
    vector: Vec<f32>,
}

/// Parse 'a,b,c' into finite f32 components. Empty or unparseable entries are
/// skipped; a component that overflows f32 invalidates the whole vector.
fn parse_f32_vec(text: &str) -> Option<Vec<f32>> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let x = match part.trim().parse::<f64>() {
            Ok(x) if x.is_finite() => x,
            // Unparseable and non-finite components are skipped.
            _ => continue,
        };
        let y = x as f32;
        if !y.is_finite() {
            return None;
        }
        out.push(y);
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Strict variant for query vectors: every component must parse to a finite
/// f32. The lenient build parser would accept `'1,,2'` as `[1, 2]`, silently
/// answering a query the caller never wrote.
fn parse_query_f32_vec(text: &str) -> Option<Vec<f32>> {
    let mut out = Vec::new();
    for part in text.split(',') {
        let x = part.trim().parse::<f64>().ok()?;
        if !x.is_finite() {
            return None;
        }
        let y = x as f32;
        if !y.is_finite() {
            return None;
        }
        out.push(y);
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Parse 'id:a,b,c;id2:a,b,c' into entries.
///
/// Malformed entries, empty ids, duplicate ids (first wins) and vectors whose
/// dimension differs from the first valid vector are skipped.
fn parse_entries(text: &str) -> Option<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dim: Option<usize> = None;
    for part in text.split(';') {
        let part = part.trim();
        let (id, vector_text) = match part.split_once(':') {
            Some(pair) => pair,
            None => continue,
        };
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        let vector = match parse_f32_vec(vector_text) {
            Some(v) => v,
            None => continue,
        };
        match dim {
            None => dim = Some(vector.len()),
            Some(d) if d != vector.len() => continue,
            _ => {}
        }
        if !seen.insert(id.to_string()) {
            continue;
        }
        entries.push(Entry {
            id: id.to_string(),
            vector,
        });
    }
    if entries.is_empty() {
        None
    } else {
        Some(entries)
    }
}

/// One stored entry: its id lives in `ParsedIndex::ids` and its vector in
/// `ParsedIndex::vectors`.
struct StoredEntry {
    id_start: u32,
    id_len: u32,
}

/// Parsed index in a flat, cache-friendly layout.
///
/// Centroids and vectors are contiguous f32 arrays, ids are one byte buffer,
/// and entries are grouped by cluster through `offsets` (cluster c owns
/// `offsets[c]..offsets[c + 1]`).
struct ParsedIndex {
    dim: usize,
    cluster_count: usize,
    centroids: Vec<f32>,
    offsets: Vec<u32>,
    entries: Vec<StoredEntry>,
    ids: Vec<u8>,
    vectors: Vec<f32>,
    /// Largest distance from each centroid to a member, inflated by a tiny
    /// epsilon so f32 rounding can never make the triangle-inequality lower
    /// bound unsound. Derived from the entries, not serialized.
    radii: Vec<f32>,
    /// Largest of `radii`: one subtraction then bounds every remaining
    /// cluster at once. Derived from `radii`, not serialized.
    max_radius: f32,
}

impl ParsedIndex {
    /// Total number of indexed entries.
    fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Raw id bytes of an entry (empty for an out-of-range entry).
    fn id_bytes(&self, entry: u32) -> &[u8] {
        match self.entries.get(entry as usize) {
            Some(e) => {
                let start = e.id_start as usize;
                self.ids
                    .get(start..start.saturating_add(e.id_len as usize))
                    .unwrap_or(&[])
            }
            None => &[],
        }
    }

    /// Id of an entry as text (parsing rejected invalid UTF-8, so this is
    /// always valid for an entry that came from `parse_index`).
    fn id(&self, entry: u32) -> &str {
        std::str::from_utf8(self.id_bytes(entry)).unwrap_or("")
    }

    /// Components of a centroid (empty when out of range).
    fn centroid(&self, cluster: usize) -> &[f32] {
        let start = cluster.saturating_mul(self.dim);
        self.centroids
            .get(start..start.saturating_add(self.dim))
            .unwrap_or(&[])
    }

    /// Entry range of a cluster.
    fn cluster_range(&self, cluster: usize) -> (usize, usize) {
        let start = self.offsets.get(cluster).copied().unwrap_or(0) as usize;
        let end = self.offsets.get(cluster + 1).copied().unwrap_or(0) as usize;
        if start <= end {
            (start, end)
        } else {
            (0, 0)
        }
    }
}

/// Cursor over the serialized index with bounds-checked reads.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Bytes left after the cursor.
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    /// Take the next `n` bytes, or None when they are not available.
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    /// Next byte.
    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    /// Next little-endian u32.
    fn u32(&mut self) -> Option<u32> {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(self.take(4)?);
        Some(u32::from_le_bytes(raw))
    }

    /// Next little-endian f32.
    fn f32(&mut self) -> Option<f32> {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(self.take(4)?);
        Some(f32::from_le_bytes(raw))
    }
}

/// Serialize the index; None when a length does not fit u32.
fn serialize(dim: usize, centroids: &[Vec<f32>], clusters: &[Vec<Entry>]) -> Option<Vec<u8>> {
    let dim32 = u32::try_from(dim).ok()?;
    let count32 = u32::try_from(centroids.len()).ok()?;
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC[..]);
    out.push(VERSION);
    out.extend_from_slice(&dim32.to_le_bytes());
    out.extend_from_slice(&count32.to_le_bytes());
    for centroid in centroids {
        for &x in centroid {
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
    for cluster in clusters {
        out.extend_from_slice(&u32::try_from(cluster.len()).ok()?.to_le_bytes());
        for entry in cluster {
            out.extend_from_slice(&u32::try_from(entry.id.len()).ok()?.to_le_bytes());
            out.extend_from_slice(entry.id.as_bytes());
            for &x in &entry.vector {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
    }
    Some(out)
}

/// Parse a serialized index; any structural problem yields None.
fn parse_index(bytes: &[u8]) -> Option<ParsedIndex> {
    let mut r = Reader::new(bytes);
    if r.take(4)? != &MAGIC[..] || r.u8()? != VERSION {
        return None;
    }
    let dim = r.u32()? as usize;
    let cluster_count = r.u32()? as usize;
    if dim == 0 || cluster_count == 0 || cluster_count > MAX_CLUSTERS {
        return None;
    }
    let centroid_values = cluster_count.checked_mul(dim)?;
    let centroid_bytes = centroid_values.checked_mul(4)?;
    if r.remaining() < centroid_bytes {
        return None;
    }
    let mut centroids: Vec<f32> = Vec::with_capacity(centroid_values);
    for _ in 0..centroid_values {
        let x = r.f32()?;
        if !x.is_finite() {
            return None;
        }
        centroids.push(x);
    }
    let per_entry = dim.checked_mul(4)?.checked_add(4)?;
    let mut offsets: Vec<u32> = Vec::with_capacity(cluster_count + 1);
    offsets.push(0);
    let mut entries: Vec<StoredEntry> = Vec::new();
    let mut ids: Vec<u8> = Vec::new();
    let mut vectors: Vec<f32> = Vec::new();
    let mut total = 0usize;
    for _ in 0..cluster_count {
        let count = r.u32()? as usize;
        // Every entry needs at least its id length and its vector, which
        // bounds the count before anything is allocated.
        if count > r.remaining() / per_entry {
            return None;
        }
        for _ in 0..count {
            let id_len = r.u32()? as usize;
            let id_bytes = r.take(id_len)?;
            std::str::from_utf8(id_bytes).ok()?;
            let id_start = u32::try_from(ids.len()).ok()?;
            let id_len32 = u32::try_from(id_len).ok()?;
            ids.extend_from_slice(id_bytes);
            for _ in 0..dim {
                let x = r.f32()?;
                if !x.is_finite() {
                    return None;
                }
                vectors.push(x);
            }
            entries.push(StoredEntry {
                id_start,
                id_len: id_len32,
            });
            total += 1;
        }
        offsets.push(u32::try_from(entries.len()).ok()?);
    }
    if r.remaining() != 0 || total == 0 {
        return None;
    }
    // Duplicate ids would make hit counts and recall ambiguous.
    let mut seen: HashSet<&str> = HashSet::with_capacity(entries.len());
    for entry in &entries {
        let start = entry.id_start as usize;
        let end = start.checked_add(entry.id_len as usize)?;
        let id = std::str::from_utf8(ids.get(start..end)?).ok()?;
        if !seen.insert(id) {
            return None;
        }
    }
    let mut radii = vec![0.0f32; cluster_count];
    for (cluster, radius) in radii.iter_mut().enumerate() {
        let start = offsets.get(cluster).copied().unwrap_or(0) as usize;
        let end = offsets.get(cluster + 1).copied().unwrap_or(0) as usize;
        let centroid = centroids
            .get(cluster * dim..(cluster + 1) * dim)
            .unwrap_or(&[]);
        let mut max = 0.0f32;
        for entry in start..end {
            let vector = vectors.get(entry * dim..(entry + 1) * dim).unwrap_or(&[]);
            let d = l2_sq_f32(centroid, vector).sqrt();
            if d > max {
                max = d;
            }
        }
        *radius = max * (1.0 + 1e-6) + 1e-6;
    }
    let mut max_radius = 0.0f32;
    for &radius in &radii {
        if radius > max_radius {
            max_radius = radius;
        }
    }
    Some(ParsedIndex {
        dim,
        cluster_count,
        centroids,
        offsets,
        entries,
        ids,
        vectors,
        radii,
        max_radius,
    })
}

/// Fast structural pre-check before a cache lookup or a full parse.
fn looks_like_index(bytes: &[u8]) -> bool {
    bytes.len() >= 9 && bytes.get(..4) == Some(&MAGIC[..]) && bytes.get(4) == Some(&VERSION)
}

/// Thread-local LRU of parsed indexes, keyed by the exact BLOB bytes.
///
/// Byte comparison is used instead of a hash key: the indexes are large
/// (hundreds of KiB), so hashing them with BLAKE3 or FNV would cost as much
/// as parsing, while `memcmp` runs at memory bandwidth and cannot collide.
struct IndexCache {
    entries: Vec<(Vec<u8>, Arc<ParsedIndex>)>,
    capacity: usize,
    max_bytes: usize,
    bytes: usize,
}

impl IndexCache {
    fn new(capacity: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
            max_bytes,
            bytes: 0,
        }
    }

    /// Look up `key`, promoting a hit to most-recently-used.
    fn get(&mut self, key: &[u8]) -> Option<Arc<ParsedIndex>> {
        let pos = self
            .entries
            .iter()
            .position(|(cached, _)| cached.as_slice() == key)?;
        if pos > 0 {
            let hit = self.entries.remove(pos);
            self.entries.insert(0, hit);
        }
        self.entries.first().map(|(_, index)| Arc::clone(index))
    }

    /// Insert (or refresh) an entry, evicting least-recently-used ones.
    fn put(&mut self, key: Vec<u8>, index: Arc<ParsedIndex>) {
        if self.capacity == 0 || key.len() > self.max_bytes {
            return;
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(cached, _)| cached.as_slice() == key.as_slice())
        {
            let (old, _) = self.entries.remove(pos);
            self.bytes = self.bytes.saturating_sub(old.len());
        }
        while self.entries.len() >= self.capacity
            || self.bytes.saturating_add(key.len()) > self.max_bytes
        {
            match self.entries.pop() {
                Some((old, _)) => self.bytes = self.bytes.saturating_sub(old.len()),
                None => break,
            }
        }
        self.bytes = self.bytes.saturating_add(key.len());
        self.entries.insert(0, (key, index));
    }
}

thread_local! {
    static INDEX_CACHE: RefCell<IndexCache> =
        RefCell::new(IndexCache::new(CACHE_ENTRIES, CACHE_MAX_BYTES));
}

/// Parse an index, reusing the thread-local cache when the same BLOB bytes
/// were parsed before.
fn parse_cached(bytes: &[u8]) -> Option<Arc<ParsedIndex>> {
    if !looks_like_index(bytes) {
        return None;
    }
    let hit = INDEX_CACHE
        .try_with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .and_then(|mut cache| cache.get(bytes))
        })
        .ok()
        .flatten();
    if let Some(index) = hit {
        return Some(index);
    }
    let parsed = Arc::new(parse_index(bytes)?);
    let key = bytes.to_vec();
    let stored = Arc::clone(&parsed);
    let _ = INDEX_CACHE.try_with(move |cell| {
        if let Ok(mut cache) = cell.try_borrow_mut() {
            cache.put(key, stored);
        }
    });
    Some(parsed)
}

/// Build a serialized IVF index from a text of vectors.
fn build(text: &str, clusters: i64) -> Option<Vec<u8>> {
    let entries = parse_entries(text)?;
    let dim = entries.first()?.vector.len();
    // Flat f32 SoA copy of every vector: the k-means core never converts to f64.
    let mut points: Vec<f32> = Vec::with_capacity(entries.len().saturating_mul(dim));
    for entry in &entries {
        points.extend_from_slice(&entry.vector);
    }
    let c = cluster_count(clusters, entries.len());
    let centroid_values = kmeans(&points, dim, c);
    if centroid_values.iter().any(|value| !value.is_finite()) {
        // Extreme finite inputs can overflow the f32 centroid sums. A
        // non-finite centroid would serialize into an index that parse_index
        // rejects, so ann_build returns NULL instead of a valid-looking BLOB.
        return None;
    }
    let centroids_f32: Vec<Vec<f32>> = centroid_values
        .chunks_exact(dim)
        .map(|centroid| centroid.to_vec())
        .collect();
    // Assign against the final (f32) centroids so the serialized lists match
    // what a query will see.
    let mut lists: Vec<Vec<Entry>> = (0..centroids_f32.len()).map(|_| Vec::new()).collect();
    for (i, entry) in entries.into_iter().enumerate() {
        let point = points.get(i * dim..(i + 1) * dim).unwrap_or(&[]);
        let ci = nearest(&centroid_values, dim, point);
        if let Some(list) = lists.get_mut(ci) {
            list.push(entry);
        }
    }
    serialize(dim, &centroids_f32, &lists)
}

/// splitmix64: tiny deterministic PRNG. The fixed seed makes k-means++ pick
/// the same centroids for the same input on every platform.
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform f32 in [0, 1).
    fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) * (1.0 / 16_777_216.0)
    }
}

/// Squared Euclidean distance between two f32 slices.
///
/// On x86_64 this dispatches at runtime to an AVX2+FMA kernel when the CPU
/// supports it, and falls back to a portable scalar kernel everywhere else.
/// Both stay in f32 so the hot loops never convert to f64.
#[inline]
fn l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: the check above verified at runtime that the CPU
            // implements AVX2 and FMA, the features the kernel needs.
            return unsafe { l2_sq_f32_avx2(a, b) };
        }
    }
    l2_sq_f32_scalar(a, b)
}

/// True when the CPU supports AVX2 and FMA. std caches the CPUID result, and
/// the `OnceLock` keeps the combined answer to a single branch after the first
/// call.
#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_fma_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
    })
}

/// AVX2+FMA kernel: eight f32 lanes with four independent accumulators (32
/// elements per iteration), then an eight-lane remainder and a scalar tail.
///
/// # Safety
///
/// The CPU must support AVX2 and FMA (checked by `avx2_fma_available`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn l2_sq_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::{
        _mm256_add_ps, _mm256_fmadd_ps, _mm256_loadu_ps, _mm256_setzero_ps, _mm256_sub_ps,
    };
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        let d0 = _mm256_sub_ps(
            _mm256_loadu_ps(a.as_ptr().add(i)),
            _mm256_loadu_ps(b.as_ptr().add(i)),
        );
        acc0 = _mm256_fmadd_ps(d0, d0, acc0);
        let d1 = _mm256_sub_ps(
            _mm256_loadu_ps(a.as_ptr().add(i + 8)),
            _mm256_loadu_ps(b.as_ptr().add(i + 8)),
        );
        acc1 = _mm256_fmadd_ps(d1, d1, acc1);
        let d2 = _mm256_sub_ps(
            _mm256_loadu_ps(a.as_ptr().add(i + 16)),
            _mm256_loadu_ps(b.as_ptr().add(i + 16)),
        );
        acc2 = _mm256_fmadd_ps(d2, d2, acc2);
        let d3 = _mm256_sub_ps(
            _mm256_loadu_ps(a.as_ptr().add(i + 24)),
            _mm256_loadu_ps(b.as_ptr().add(i + 24)),
        );
        acc3 = _mm256_fmadd_ps(d3, d3, acc3);
        i += 32;
    }
    while i + 8 <= n {
        let d = _mm256_sub_ps(
            _mm256_loadu_ps(a.as_ptr().add(i)),
            _mm256_loadu_ps(b.as_ptr().add(i)),
        );
        acc0 = _mm256_fmadd_ps(d, d, acc0);
        i += 8;
    }
    let acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
    let mut total = hsum256(acc);
    while i < n {
        let d = a[i] - b[i];
        total += d * d;
        i += 1;
    }
    total
}

/// Horizontal sum of the eight f32 lanes: fold the upper half into the lower
/// one, then reduce pairwise (a short dependency chain, unlike eight serial
/// scalar adds).
///
/// # Safety
///
/// The CPU must support AVX2 and FMA.
#[cfg(target_arch = "x86_64")]
#[inline]
#[target_feature(enable = "avx2,fma")]
unsafe fn hsum256(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::{
        _mm256_castps256_ps128, _mm256_extractf128_ps, _mm_add_ps, _mm_add_ss, _mm_cvtss_f32,
        _mm_movehl_ps, _mm_shuffle_ps,
    };
    let hi = _mm256_extractf128_ps(v, 1);
    let lo = _mm256_castps256_ps128(v);
    let mut sum = _mm_add_ps(lo, hi);
    let high = _mm_movehl_ps(sum, sum);
    sum = _mm_add_ps(sum, high);
    sum = _mm_add_ss(sum, _mm_shuffle_ps(sum, sum, 0x55));
    _mm_cvtss_f32(sum)
}

/// Portable kernel: four independent f32 accumulators (unrolled by four).
fn l2_sq_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut acc0 = 0.0f32;
    let mut acc1 = 0.0f32;
    let mut acc2 = 0.0f32;
    let mut acc3 = 0.0f32;
    let mut chunks_a = a.chunks_exact(4);
    let mut chunks_b = b.chunks_exact(4);
    for (ca, cb) in chunks_a.by_ref().zip(chunks_b.by_ref()) {
        let d0 = ca[0] - cb[0];
        let d1 = ca[1] - cb[1];
        let d2 = ca[2] - cb[2];
        let d3 = ca[3] - cb[3];
        acc0 += d0 * d0;
        acc1 += d1 * d1;
        acc2 += d2 * d2;
        acc3 += d3 * d3;
    }
    for (x, y) in chunks_a.remainder().iter().zip(chunks_b.remainder()) {
        let d = x - y;
        acc0 += d * d;
    }
    (acc0 + acc1) + (acc2 + acc3)
}

/// k-means++ seeding: the first centroid is picked uniformly, each next one
/// with probability proportional to the squared distance to the nearest
/// chosen centroid. Deterministic for the fixed seed.
fn kmeans_plus_plus(points: &[f32], n: usize, dim: usize, c: usize) -> Vec<f32> {
    let mut rng = SplitMix64::new(KMEANS_SEED);
    let mut centroids: Vec<f32> = Vec::with_capacity(c * dim);
    let first = (rng.next_u64() % n as u64) as usize;
    centroids.extend_from_slice(&points[first * dim..(first + 1) * dim]);
    let mut best: Vec<f32> = vec![f32::INFINITY; n];
    for _ in 1..c {
        let last = centroids.len() - dim;
        let mut total = 0.0f64;
        for i in 0..n {
            let d = l2_sq_f32(&points[i * dim..(i + 1) * dim], &centroids[last..]);
            if d < best[i] {
                best[i] = d;
            }
            total += f64::from(best[i]);
        }
        let pick = if total > 0.0 {
            let target = f64::from(rng.next_f32()) * total;
            let mut acc = 0.0f64;
            let mut chosen = n - 1;
            for (i, &b) in best.iter().enumerate() {
                acc += f64::from(b);
                if acc > target {
                    chosen = i;
                    break;
                }
            }
            chosen
        } else {
            // All points coincide with the chosen centroids: any index is fine.
            (rng.next_u64() % n as u64) as usize
        };
        centroids.extend_from_slice(&points[pick * dim..(pick + 1) * dim]);
    }
    centroids
}

/// Index of the nearest centroid (L2); ties keep the lowest index.
fn nearest(centroids: &[f32], dim: usize, point: &[f32]) -> usize {
    let mut best = 0usize;
    let mut best_d = f32::INFINITY;
    if dim == 0 {
        return 0;
    }
    for (i, centroid) in centroids.chunks_exact(dim).enumerate() {
        let d = l2_sq_f32(centroid, point);
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

/// Deterministic k-means over flat f32 points (`n = points.len() / dim`),
/// returning the final centroids as a flat `c * dim` array.
///
/// k-means++ seeding, then Lloyd iterations where Elkan's triangle inequality
/// prunes most distance computations: per point it keeps an upper bound and a
/// lower bound per centroid. An empty cluster is re-seeded from the point
/// farthest from its centroid. Stops after MAX_ITER iterations or once the
/// centroids stop changing.
fn kmeans(points: &[f32], dim: usize, clusters: usize) -> Vec<f32> {
    let n = if dim == 0 { 0 } else { points.len() / dim };
    if n == 0 {
        return Vec::new();
    }
    let c = clusters.clamp(1, MAX_CLUSTERS).min(n);
    let mut centroids = kmeans_plus_plus(points, n, dim, c);
    let mut assign = vec![0usize; n];
    // Bounds are plain distances (not squared), so moving a centroid by `m`
    // shifts them by exactly `m`.
    let mut upper = vec![f32::INFINITY; n];
    let mut lower = vec![0.0f32; n * c];
    let mut bounds_ready = false;
    let mut centroid_dists = vec![0.0f32; c * c];
    let mut sums = vec![0.0f32; c * dim];
    let mut counts = vec![0usize; c];
    let mut moves = vec![0.0f32; c];
    for _ in 0..MAX_ITER {
        // Pairwise centroid distances for the triangle inequality.
        for a in 0..c {
            for b in (a + 1)..c {
                let d = l2_sq_f32(
                    &centroids[a * dim..(a + 1) * dim],
                    &centroids[b * dim..(b + 1) * dim],
                )
                .sqrt();
                centroid_dists[a * c + b] = d;
                centroid_dists[b * c + a] = d;
            }
        }
        if bounds_ready {
            // Elkan assignment.
            for i in 0..n {
                let p = &points[i * dim..(i + 1) * dim];
                let mut a = assign[i];
                // Re-anchor the upper bound to the exact distance of the
                // current centroid: after a move it is only an estimate, and a
                // loose bound would let a farther centroid replace the nearest
                // one (the old assignment is never re-evaluated).
                let anchor = l2_sq_f32(p, &centroids[a * dim..(a + 1) * dim]).sqrt();
                let mut u = if anchor < upper[i] { anchor } else { upper[i] };
                lower[i * c + a] = u;
                let base = i * c;
                // Only centroids whose lower bound is below u can matter; a
                // bitmask over 64 clusters per word skips the rest branch-free.
                let mut word_start = 0usize;
                while word_start < c {
                    let word_end = (word_start + 64).min(c);
                    let mut mask = 0u64;
                    for j in word_start..word_end {
                        if lower[base + j] < u {
                            mask |= 1u64 << (j - word_start);
                        }
                    }
                    while mask != 0 {
                        let bit = mask.trailing_zeros() as usize;
                        mask &= mask - 1;
                        let j = word_start + bit;
                        if j == a {
                            continue;
                        }
                        if u <= lower[base + j] {
                            continue;
                        }
                        let cdist = centroid_dists[a * c + j];
                        if cdist >= 2.0 * u {
                            let half = cdist * 0.5;
                            if half > lower[base + j] {
                                lower[base + j] = half;
                            }
                            continue;
                        }
                        let d = l2_sq_f32(p, &centroids[j * dim..(j + 1) * dim]).sqrt();
                        lower[base + j] = d;
                        if d < u {
                            u = d;
                            a = j;
                        }
                    }
                    word_start = word_end;
                }
                // d(x, j) >= d(a, j) - d(x, a) tightens every lower bound.
                for j in 0..c {
                    let lb = centroid_dists[a * c + j] - u;
                    if lb > lower[base + j] {
                        lower[base + j] = if lb > 0.0 { lb } else { 0.0 };
                    }
                }
                assign[i] = a;
                upper[i] = u;
            }
        } else {
            // Full assignment; also initializes every bound.
            for i in 0..n {
                let p = &points[i * dim..(i + 1) * dim];
                let mut best = 0usize;
                let mut best_d = f32::INFINITY;
                for j in 0..c {
                    let d = l2_sq_f32(p, &centroids[j * dim..(j + 1) * dim]);
                    lower[i * c + j] = d.sqrt();
                    if d < best_d {
                        best_d = d;
                        best = j;
                    }
                }
                assign[i] = best;
                upper[i] = best_d.sqrt();
            }
            bounds_ready = true;
        }
        for sum in sums.iter_mut() {
            *sum = 0.0;
        }
        for count in counts.iter_mut() {
            *count = 0;
        }
        for (i, &a) in assign.iter().enumerate() {
            counts[a] += 1;
            let p = &points[i * dim..(i + 1) * dim];
            for (sum, &x) in sums[a * dim..(a + 1) * dim].iter_mut().zip(p.iter()) {
                *sum += x;
            }
        }
        let mut next = centroids.clone();
        for j in 0..c {
            if counts[j] > 0 {
                let inv = 1.0 / counts[j] as f32;
                for d in 0..dim {
                    next[j * dim + d] = sums[j * dim + d] * inv;
                }
            }
            moves[j] = l2_sq_f32(
                &centroids[j * dim..(j + 1) * dim],
                &next[j * dim..(j + 1) * dim],
            )
            .sqrt();
        }
        let reseeded = reseed_empty(points, dim, &assign, &mut next, &mut counts);
        if next == centroids {
            break;
        }
        centroids = next;
        if reseeded {
            // A re-seeded centroid moved more than `moves` recorded.
            bounds_ready = false;
        } else {
            for i in 0..n {
                upper[i] += moves[assign[i]];
                for j in 0..c {
                    let l = lower[i * c + j] - moves[j];
                    lower[i * c + j] = if l > 0.0 { l } else { 0.0 };
                }
            }
        }
    }
    centroids
}

/// Give every empty cluster the point farthest from its current centroid
/// (ties: lowest index), never emptying a cluster that has a single member.
/// Returns true when at least one cluster was re-seeded.
fn reseed_empty(
    points: &[f32],
    dim: usize,
    assign: &[usize],
    centroids: &mut [f32],
    counts: &mut [usize],
) -> bool {
    let n = if dim == 0 { 0 } else { points.len() / dim };
    let mut used = vec![false; n];
    let mut changed = false;
    for j in 0..counts.len() {
        if counts[j] != 0 {
            continue;
        }
        let mut best: Option<(usize, f32)> = None;
        for i in 0..n {
            if used[i] {
                continue;
            }
            let a = assign[i];
            if a >= counts.len() || counts[a] < 2 {
                continue;
            }
            let d = l2_sq_f32(
                &points[i * dim..(i + 1) * dim],
                &centroids[a * dim..(a + 1) * dim],
            );
            let better = match best {
                None => true,
                Some((bi, bd)) => d > bd || (d == bd && i < bi),
            };
            if better {
                best = Some((i, d));
            }
        }
        if let Some((i, _)) = best {
            used[i] = true;
            let a = assign[i];
            counts[a] = counts[a].saturating_sub(1);
            counts[j] = 1;
            centroids[j * dim..(j + 1) * dim].copy_from_slice(&points[i * dim..(i + 1) * dim]);
            changed = true;
        }
    }
    changed
}

/// Total order of two scored entries: distance, then id bytes, then position.
#[inline]
fn key_cmp(index: &ParsedIndex, a: (f32, u32), b: (f32, u32)) -> Ordering {
    a.0.total_cmp(&b.0)
        .then_with(|| index.id_bytes(a.1).cmp(index.id_bytes(b.1)))
        .then_with(|| a.1.cmp(&b.1))
}

/// Bounded max-heap of the k best (smallest) scored entries, keyed by the f32
/// squared distance (ids only break ties).
struct TopK {
    items: Vec<(f32, u32)>,
    k: usize,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self {
            items: Vec::with_capacity(k.min(MAX_K)),
            k,
        }
    }

    fn push(&mut self, index: &ParsedIndex, dist: f32, entry: u32) {
        if self.k == 0 {
            return;
        }
        if self.items.len() < self.k {
            self.items.push((dist, entry));
            self.sift_up(index, self.items.len() - 1);
        } else if let Some(&worst) = self.items.first() {
            // Fast path: equal distances are the only case that needs the
            // (id-aware) full key comparison.
            let better = dist < worst.0
                || (dist == worst.0 && key_cmp(index, (dist, entry), worst) == Ordering::Less);
            if better {
                if let Some(slot) = self.items.first_mut() {
                    *slot = (dist, entry);
                }
                self.sift_down(index, 0);
            }
        }
    }

    /// True once k entries are held (the heap root is then the k-th best).
    fn is_full(&self) -> bool {
        self.items.len() >= self.k
    }

    /// Current k-th best squared distance (infinity while not full).
    fn threshold(&self) -> f32 {
        self.items.first().map(|x| x.0).unwrap_or(f32::INFINITY)
    }

    fn sift_up(&mut self, index: &ParsedIndex, mut i: usize) {
        while i > 0 {
            let parent = (i - 1) / 2;
            let child = self.items[i];
            let above = self.items[parent];
            if key_cmp(index, child, above) == Ordering::Greater {
                self.items.swap(i, parent);
                i = parent;
            } else {
                break;
            }
        }
    }

    fn sift_down(&mut self, index: &ParsedIndex, mut i: usize) {
        let n = self.items.len();
        loop {
            let left = 2 * i + 1;
            let right = left + 1;
            let mut largest = i;
            if left < n && key_cmp(index, self.items[largest], self.items[left]) == Ordering::Less {
                largest = left;
            }
            if right < n && key_cmp(index, self.items[largest], self.items[right]) == Ordering::Less
            {
                largest = right;
            }
            if largest == i {
                break;
            }
            self.items.swap(i, largest);
            i = largest;
        }
    }

    /// Drain the heap in ascending (best-first) order.
    fn into_sorted(mut self, index: &ParsedIndex) -> Vec<(u32, f32)> {
        self.items.sort_by(|a, b| key_cmp(index, *a, *b));
        self.items.into_iter().map(|(d, e)| (e, d)).collect()
    }
}

/// Less-than on (distance, cluster) with a total order on f32.
fn probe_less(a: (f32, u32), b: (f32, u32)) -> bool {
    a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)) == Ordering::Less
}

/// Bounded max-heap of the nearest `cap` centroids.
struct ProbeHeap {
    items: Vec<(f32, u32)>,
    cap: usize,
}

impl ProbeHeap {
    fn new(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap.min(MAX_CLUSTERS)),
            cap,
        }
    }

    fn push(&mut self, dist: f32, cluster: u32) {
        if self.cap == 0 {
            return;
        }
        if self.items.len() < self.cap {
            self.items.push((dist, cluster));
            self.sift_up(self.items.len() - 1);
        } else if let Some(&worst) = self.items.first() {
            if probe_less((dist, cluster), worst) {
                if let Some(slot) = self.items.first_mut() {
                    *slot = (dist, cluster);
                }
                self.sift_down(0);
            }
        }
    }

    fn sift_up(&mut self, mut i: usize) {
        while i > 0 {
            let parent = (i - 1) / 2;
            if probe_less(self.items[parent], self.items[i]) {
                self.items.swap(i, parent);
                i = parent;
            } else {
                break;
            }
        }
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.items.len();
        loop {
            let left = 2 * i + 1;
            let right = left + 1;
            let mut largest = i;
            if left < n && probe_less(self.items[largest], self.items[left]) {
                largest = left;
            }
            if right < n && probe_less(self.items[largest], self.items[right]) {
                largest = right;
            }
            if largest == i {
                break;
            }
            self.items.swap(i, largest);
            i = largest;
        }
    }

    /// Drain in ascending distance order as (cluster, distance).
    fn into_sorted(mut self) -> Vec<(u32, f32)> {
        self.items
            .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.items.into_iter().map(|(d, c)| (c, d)).collect()
    }
}

/// Default probe budget used by `ann_recall`: enough clusters for a good
/// chance of containing the true neighbours (at least 4k candidates' worth and
/// half of the clusters on flat data), never fewer than `PROBE`, never more
/// than the cluster count.
fn default_probe(index: &ParsedIndex, k: usize) -> usize {
    let clusters = index.cluster_count;
    let by_k = k.saturating_mul(4);
    let half = (clusters + 1) / 2;
    by_k.max(half).max(PROBE).min(clusters)
}

/// Scan one cluster's entries into the top-k heap.
fn scan_cluster(index: &ParsedIndex, query: &[f32], cluster: usize, top: &mut TopK) {
    let (start, end) = index.cluster_range(cluster);
    let base = start.saturating_mul(index.dim);
    let stop = end.saturating_mul(index.dim);
    let slice = index.vectors.get(base..stop).unwrap_or(&[]);
    scan_vectors(index, query, slice, start, top);
}

/// Scan a contiguous run of vectors into the top-k heap. The AVX2 dispatch
/// happens once per run (not once per vector) and the kernel processes two
/// vectors per step, sharing the query loads.
fn scan_vectors(index: &ParsedIndex, query: &[f32], slice: &[f32], start: usize, top: &mut TopK) {
    let dim = index.dim;
    if dim == 0 {
        return;
    }
    let count = slice.len() / dim;
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_fma_available() {
            // SAFETY: AVX2+FMA was checked above, dim > 0, and the slice holds
            // exactly count * dim components.
            unsafe { scan_vectors_avx2(index, query, slice, start, count, top) };
            return;
        }
    }
    for (i, vector) in slice.chunks_exact(dim).enumerate() {
        top.push(index, l2_sq_f32(query, vector), (start + i) as u32);
    }
}

/// AVX2 body of `scan_vectors`.
///
/// # Safety
///
/// The CPU must support AVX2 and FMA, `index.dim` must be non-zero and
/// `slice` must hold at least `count * index.dim` components.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn scan_vectors_avx2(
    index: &ParsedIndex,
    query: &[f32],
    slice: &[f32],
    start: usize,
    count: usize,
    top: &mut TopK,
) {
    let dim = index.dim;
    for i in 0..count {
        let vector = slice.get_unchecked(i * dim..(i + 1) * dim);
        top.push(index, l2_sq_f32_avx2(query, vector), (start + i) as u32);
    }
}

/// Conservative `lower > k-th distance` test.
///
/// `threshold_sq` is a squared f32 distance while `lower` is a plain distance,
/// so the comparison happens in f64 after a square root, with a small margin
/// that absorbs f32 rounding in either direction. Returning true only when the
/// strict inequality provably holds keeps every prune exact: no entry that
/// could enter the top-k is ever discarded.
#[inline]
fn bound_exceeds(lower: f32, threshold_sq: f32) -> bool {
    if !(lower > 0.0) {
        return false;
    }
    let kth = f64::from(threshold_sq).sqrt();
    f64::from(lower) > kth * (1.0 + 1e-6) + 1e-6
}

/// Run one IVF query over the nearest `nprobe` centroid clusters; returns
/// (entry, squared L2) sorted best-first. A cluster is skipped when its
/// triangle-inequality lower bound already exceeds the k-th distance, and the
/// scan stops as soon as even the most optimistic remaining cluster cannot
/// compete.
fn query_entries(index: &ParsedIndex, query: &[f32], k: usize, nprobe: usize) -> Vec<(u32, f32)> {
    if index.dim == 0 || query.len() != index.dim || k == 0 || index.entry_count() == 0 {
        return Vec::new();
    }
    let clusters = index.cluster_count;
    let nprobe = nprobe.clamp(1, clusters);
    let mut top = TopK::new(k);
    if nprobe >= clusters {
        // Everything is scanned anyway: skip centroid ranking entirely.
        scan_vectors(index, query, &index.vectors, 0, &mut top);
        return top.into_sorted(index);
    }
    let mut probes = ProbeHeap::new(nprobe);
    for cluster in 0..clusters {
        probes.push(
            l2_sq_f32(query, index.centroid(cluster)).sqrt(),
            cluster as u32,
        );
    }
    // Selected clusters come back sorted by centroid distance, so the current
    // `d` bounds every remaining centroid (selected and unselected alike).
    for &(cluster, d) in &probes.into_sorted() {
        if top.is_full() {
            let threshold = top.threshold();
            // Reuse the largest cluster radius: no member of a remaining
            // cluster is closer than `d - max_radius`, so this can stop the
            // whole scan, not just one cluster.
            if d > index.max_radius && bound_exceeds(d - index.max_radius, threshold) {
                break;
            }
            let radius = index.radii.get(cluster as usize).copied().unwrap_or(0.0);
            let lb = d - radius;
            if lb > 0.0 && bound_exceeds(lb, threshold) {
                continue;
            }
        }
        scan_cluster(index, query, cluster as usize, &mut top);
    }
    top.into_sorted(index)
}

/// Adaptive IVF query: visits clusters in increasing lower-bound order and
/// stops as soon as the k-th distance is below the next lower bound. Every
/// skipped cluster is provably unable to enter the top-k, so the result
/// matches a full scan while touching as few clusters as possible.
fn query_entries_adaptive(index: &ParsedIndex, query: &[f32], k: usize) -> Vec<(u32, f32)> {
    if index.dim == 0 || query.len() != index.dim || k == 0 || index.entry_count() == 0 {
        return Vec::new();
    }
    let mut top = TopK::new(k);
    let mut order = probe_order(&index.centroids, index.dim, query, &index.radii);
    while let Some((lb, cluster)) = order.pop() {
        if top.is_full() && bound_exceeds(lb, top.threshold()) {
            break;
        }
        scan_cluster(index, query, cluster as usize, &mut top);
    }
    top.into_sorted(index)
}

/// Lazy min-heap of `(lower bound, cluster)` for one query.
///
/// The adaptive query pops the smallest lower bound first, so the centroid
/// list is never fully sorted: heapify is O(C) and each pop O(log C), and the
/// query stops as soon as the k-th distance beats the next lower bound.
struct ProbeOrder {
    items: Vec<(f32, u32)>,
}

impl ProbeOrder {
    fn new(items: Vec<(f32, u32)>) -> Self {
        let mut order = Self { items };
        let n = order.items.len();
        // Heapify bottom-up: O(C) instead of C pushes.
        if n > 1 {
            for i in (0..n / 2).rev() {
                order.sift_down(i);
            }
        }
        order
    }

    /// Less-than on (lower bound, cluster) with a total order on f32.
    fn less(a: (f32, u32), b: (f32, u32)) -> bool {
        a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)) == Ordering::Less
    }

    /// Remove and return the smallest item.
    fn pop(&mut self) -> Option<(f32, u32)> {
        let n = self.items.len();
        if n == 0 {
            return None;
        }
        self.items.swap(0, n - 1);
        let best = self.items.pop();
        if !self.items.is_empty() {
            self.sift_down(0);
        }
        best
    }

    fn sift_down(&mut self, mut i: usize) {
        let n = self.items.len();
        loop {
            let left = 2 * i + 1;
            let right = left + 1;
            let mut smallest = i;
            if left < n && Self::less(self.items[left], self.items[smallest]) {
                smallest = left;
            }
            if right < n && Self::less(self.items[right], self.items[smallest]) {
                smallest = right;
            }
            if smallest == i {
                break;
            }
            self.items.swap(i, smallest);
            i = smallest;
        }
    }
}

/// Cluster order for one query: a lazy min-heap on the distance lower bound
/// `max(0, d(query, centroid) - radius)`, ties by cluster index.
fn probe_order(centroids: &[f32], dim: usize, query: &[f32], radii: &[f32]) -> ProbeOrder {
    let items: Vec<(f32, u32)> = centroids
        .chunks_exact(dim)
        .enumerate()
        .map(|(cluster, centroid)| {
            let d = l2_sq_f32(query, centroid).sqrt();
            let radius = radii.get(cluster).copied().unwrap_or(0.0);
            let lb = d - radius;
            (if lb > 0.0 { lb } else { 0.0 }, cluster as u32)
        })
        .collect();
    ProbeOrder::new(items)
}

/// Brute-force top-k over every entry; same ordering as `query_entries`.
fn exact_topk(index: &ParsedIndex, query: &[f32], k: usize) -> Vec<(u32, f32)> {
    if index.dim == 0 || query.len() != index.dim || k == 0 {
        return Vec::new();
    }
    let mut top = TopK::new(k);
    scan_vectors(index, query, &index.vectors, 0, &mut top);
    top.into_sorted(index)
}

/// Format query results as 'id:dist|...'.
fn format_results(index: &ParsedIndex, results: &[(u32, f32)]) -> String {
    let mut out = String::with_capacity(results.len().saturating_mul(24));
    for (i, &(entry, dist)) in results.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(index.id(entry));
        out.push(':');
        // Take the square root in f64 exactly as before the f32 key change.
        out.push_str(&fmt_num(f64::from(dist).sqrt()));
    }
    out
}

/// ann_query: adaptive probing driven by the distance lower bound.
fn run_query(bytes: &[u8], query_text: &str, k: i64) -> Option<String> {
    let index = parse_cached(bytes)?;
    let query = parse_query_f32_vec(query_text)?;
    if query.len() != index.dim {
        return None;
    }
    let k = clamp_k(k);
    let results = query_entries_adaptive(&index, &query, k);
    Some(format_results(&index, &results))
}

/// ann_query_n: explicit probe count (clamped to 1..clusters).
fn run_query_n(bytes: &[u8], query_text: &str, k: i64, nprobe: i64) -> Option<String> {
    let index = parse_cached(bytes)?;
    let query = parse_query_f32_vec(query_text)?;
    if query.len() != index.dim {
        return None;
    }
    let k = clamp_k(k);
    let nprobe = usize::try_from(nprobe.clamp(1, MAX_CLUSTERS as i64)).unwrap_or(1);
    let results = query_entries(&index, &query, k, nprobe);
    Some(format_results(&index, &results))
}

/// Average fraction of the exact top-k ids that the IVF search found.
fn recall(index: &ParsedIndex, queries: &[Entry], k: usize) -> Option<f64> {
    let total = index.entry_count();
    if total == 0 {
        return None;
    }
    let k_eff = k.min(total);
    let nprobe = default_probe(index, k_eff);
    let mut sum = 0.0f64;
    let mut used = 0usize;
    for q in queries {
        if q.vector.len() != index.dim {
            continue;
        }
        let ann = query_entries(index, &q.vector, k_eff, nprobe);
        let exact = exact_topk(index, &q.vector, k_eff);
        let exact_ids: HashSet<&str> = exact.iter().map(|&(e, _)| index.id(e)).collect();
        let ann_ids: HashSet<&str> = ann.iter().map(|&(e, _)| index.id(e)).collect();
        let hits = ann_ids.intersection(&exact_ids).count();
        sum += hits as f64 / k_eff as f64;
        used += 1;
    }
    if used == 0 {
        None
    } else {
        Some(sum / used as f64)
    }
}

/// Format centroids as 'c1|c2|...', each 'a,b,c'.
fn centroids_text(index: &ParsedIndex) -> String {
    index
        .centroids
        .chunks(index.dim.max(1))
        .map(|centroid| {
            centroid
                .iter()
                .map(|&x| fmt_num(f64::from(x)))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// Summary of the index: dimension, clusters, entries and cluster-size stats.
fn stats_text(index: &ParsedIndex) -> String {
    let mut min = usize::MAX;
    let mut max = 0usize;
    for cluster in 0..index.cluster_count {
        let (start, end) = index.cluster_range(cluster);
        let len = end.saturating_sub(start);
        min = min.min(len);
        max = max.max(len);
    }
    if index.cluster_count == 0 {
        min = 0;
    }
    let total = index.entry_count();
    let avg = if index.cluster_count == 0 {
        0.0
    } else {
        total as f64 / index.cluster_count as f64
    };
    format!(
        "dim:{},clusters:{},entries:{},min:{},max:{},avg:{}",
        index.dim,
        index.cluster_count,
        total,
        min,
        max,
        fmt_num(avg)
    )
}

/// Format one component compactly: at most six decimals, no trailing zeros
/// and no negative zero. Extreme magnitudes keep their exact value in
/// exponent form.
fn fmt_num(x: f64) -> String {
    if !x.is_finite() {
        return x.to_string();
    }
    if x == 0.0 {
        return "0".to_string();
    }
    if x.abs() >= 1e15 || x.abs() < 1e-6 {
        return format!("{:e}", x);
    }
    let r = (x * 1e6).round() / 1e6;
    let r = if r == 0.0 { 0.0 } else { r };
    r.to_string()
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn query_text(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn query_int(db: &Connection, sql: &str) -> Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn query_real(db: &Connection, sql: &str) -> Result<Option<f64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    #[test]
    fn build_reports_size_dim_centroids_and_validity() -> Result<()> {
        let db = setup()?;
        let build = "ann_build('a:0,0;b:10,0;c:10,10;d:0,10', 2)";
        assert_eq!(
            query_int(&db, &format!("SELECT ann_size({})", build))?,
            Some(4)
        );
        assert_eq!(
            query_int(&db, &format!("SELECT ann_dim({})", build))?,
            Some(2)
        );
        assert_eq!(
            query_int(&db, &format!("SELECT ann_is_valid({})", build))?,
            Some(1)
        );
        assert_eq!(
            query_text(&db, &format!("SELECT ann_centroids({})", build))?.as_deref(),
            Some("0,5|10,5")
        );
        // The header starts with the magic and the version byte.
        let hex = query_text(&db, "SELECT hex(ann_build('a:1,2', 1))")?.unwrap_or_default();
        assert!(hex.starts_with("414E495601"), "unexpected header: {}", hex);
        // clusters are clamped to 1..256 and to the number of vectors.
        assert_eq!(
            query_text(&db, "SELECT ann_centroids(ann_build('a:0,0;b:10,0', 0))")?.as_deref(),
            Some("5,0")
        );
        assert_eq!(
            query_text(
                &db,
                "SELECT ann_centroids(ann_build('a:0,0;b:10,0', 100000))"
            )?
            .unwrap_or_default()
            .split('|')
            .count(),
            2
        );
        Ok(())
    }

    #[test]
    fn query_returns_nearest_first_and_clamps_k() -> Result<()> {
        let db = setup()?;
        let build = "ann_build('a:0,0;b:10,0;c:10,10;d:0,10', 2)";
        let out =
            query_text(&db, &format!("SELECT ann_query({}, '0,6', 2)", build))?.unwrap_or_default();
        let ids: Vec<&str> = out.split('|').filter_map(|p| p.split(':').next()).collect();
        assert_eq!(ids, vec!["d", "a"]);
        let dists: Vec<f64> = out
            .split('|')
            .filter_map(|p| p.split_once(':'))
            .filter_map(|(_, d)| d.parse().ok())
            .collect();
        assert_eq!(dists.len(), 2);
        assert!(dists.windows(2).all(|w| w[0] <= w[1]));
        // k is clamped to 1..1000.
        let one =
            query_text(&db, &format!("SELECT ann_query({}, '0,6', 0)", build))?.unwrap_or_default();
        assert_eq!(one.split('|').count(), 1);
        let all = query_text(&db, &format!("SELECT ann_query({}, '0,6', 999999)", build))?
            .unwrap_or_default();
        assert_eq!(all.split('|').count(), 4);
        Ok(())
    }

    #[test]
    fn explicit_probe_count_and_stats() -> Result<()> {
        let db = setup()?;
        let build = "ann_build('a:0,0;b:10,0;c:10,10;d:0,10', 2)";
        let out = query_text(&db, &format!("SELECT ann_query_n({}, '0,6', 2, 1)", build))?
            .unwrap_or_default();
        assert_eq!(out.split('|').count(), 2);
        assert_eq!(
            query_text(&db, &format!("SELECT ann_stats({})", build))?.as_deref(),
            Some("dim:2,clusters:2,entries:4,min:2,max:2,avg:2")
        );
        assert_eq!(query_text(&db, "SELECT ann_stats(NULL)")?, None);
        Ok(())
    }

    #[test]
    fn recall_of_ivf_search_is_high_on_clustered_data() -> Result<()> {
        let db = setup()?;
        let vectors = (0..100)
            .map(|i| format!("p{}:{}", i, i))
            .collect::<Vec<_>>()
            .join(";");
        let sql = format!(
            "SELECT ann_recall(ann_build('{}', 10), '{}', 5)",
            vectors, vectors
        );
        let r = query_real(&db, &sql)?.unwrap_or(0.0);
        assert!(r >= 0.9, "recall was {}", r);
        assert!(r <= 1.0);
        Ok(())
    }

    #[test]
    fn build_skips_malformed_duplicate_and_mismatched_entries() -> Result<()> {
        let db = setup()?;
        assert_eq!(
            query_int(
                &db,
                "SELECT ann_size(ann_build('a:1,2;bad;b:3,4;c:1,2,3;a:9,9', 2))"
            )?,
            Some(2)
        );
        assert_eq!(
            query_int(&db, "SELECT ann_dim(ann_build('a:1,2;b:1,2,3', 2))")?,
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn invalid_inputs_yield_null() -> Result<()> {
        let db = setup()?;
        assert_eq!(query_text(&db, "SELECT ann_build(NULL, 3)")?, None);
        assert_eq!(query_text(&db, "SELECT ann_build('', 3)")?, None);
        assert_eq!(query_text(&db, "SELECT ann_build('no-vector', 3)")?, None);
        assert_eq!(query_text(&db, "SELECT ann_build('a:1,2', NULL)")?, None);
        assert_eq!(query_int(&db, "SELECT ann_size(x'0102')")?, None);
        assert_eq!(query_int(&db, "SELECT ann_dim(NULL)")?, None);
        assert_eq!(query_int(&db, "SELECT ann_is_valid(x'0102')")?, Some(0));
        assert_eq!(query_int(&db, "SELECT ann_is_valid(NULL)")?, None);
        assert_eq!(query_text(&db, "SELECT ann_query(x'00', '1,2', 3)")?, None);
        assert_eq!(
            query_text(&db, "SELECT ann_query(ann_build('a:1,2', 1), '1,2,3', 3)")?,
            None
        );
        assert_eq!(
            query_real(&db, "SELECT ann_recall(x'00', 'a:1,2', 3)")?,
            None
        );
        Ok(())
    }

    #[test]
    fn edge_cases_dim_zero_empty_single_point_huge_dim() -> Result<()> {
        let db = setup()?;
        // Zero-dimensional vectors are not usable entries.
        assert_eq!(query_text(&db, "SELECT ann_build('a:', 3)")?, None);
        assert_eq!(query_text(&db, "SELECT ann_build('a:;b:', 3)")?, None);
        // Empty text builds no index.
        assert_eq!(query_text(&db, "SELECT ann_build('', 3)")?, None);
        // A single point is its own cluster and survives k larger than n.
        let one = "ann_build('only:1,2,3', 5)";
        assert_eq!(
            query_int(&db, &format!("SELECT ann_size({})", one))?,
            Some(1)
        );
        assert_eq!(
            query_text(&db, &format!("SELECT ann_query({}, '1,2,3', 1000)", one))?.as_deref(),
            Some("only:0")
        );
        // Huge dimension round-trips through build/query.
        let huge = format!("big:{}", vec!["1"; 5000].join(","));
        let built = format!("ann_build('{}', 1)", huge);
        assert_eq!(
            query_int(&db, &format!("SELECT ann_dim({})", built))?,
            Some(5000)
        );
        assert_eq!(
            query_text(
                &db,
                &format!(
                    "SELECT ann_query({}, '{}', 1)",
                    built,
                    vec!["1"; 5000].join(",")
                )
            )?
            .as_deref(),
            Some("big:0")
        );
        Ok(())
    }
}
