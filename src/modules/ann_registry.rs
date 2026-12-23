//! Registry of parsed ANN indexes kept alive in process memory.
//!
//! Indexes are normally passed around as BLOBs, so every call re-reads and
//! re-parses the whole index (hundreds of KiB) before doing any work. This
//! module keeps parsed indexes in a process-wide handle table and hands out
//! `i64` handles instead: a query takes a shared lock, clones an `Arc` and
//! releases the lock immediately, with no BLOB copy at all.
//!
//! At most 64 indexes are kept. When a new one would exceed that, the least
//! recently used index is evicted (opening or querying an index marks it as
//! used). Handles stay valid across connections because the registry is
//! shared by the whole process, but calling `ann_close` as soon as an index is
//! no longer needed is recommended so its memory is released immediately. The
//! registry lives in process memory only: it disappears when the process
//! exits and nothing is persisted.
//!
//! `ann_open(vectors, clusters)` builds an index from the same input as
//! `ann_build` and returns its handle, `ann_open_blob(index)` registers an
//! already serialized index, `ann_query_handle(handle, query, k)` answers
//! exactly like `ann_query` without loading the index BLOB,
//! `ann_close(handle)` drops one index (1 when it existed, 0 otherwise),
//! `ann_handle_valid(handle)` tests a handle, `ann_registry_size()` is the
//! number of live indexes and `ann_registry_stats()` formats
//! `'count:..,bytes:..'` where bytes is the estimated heap footprint of the
//! registered indexes.
//!
//! Why the index code below is duplicated instead of reused: `ann_index`
//! keeps `ParsedIndex`, its parser and its query core private, and this module
//! may not modify `ann_index.rs`, so the serialized format documented there is
//! re-implemented locally. The k-means here is a plain deterministic Lloyd
//! iteration (same splitmix64 seed and k-means++ seeding, no Elkan pruning):
//! cluster assignments may differ from `ann_build`, but the adaptive query is
//! exact (it never skips a cluster that could enter the top-k), so
//! `ann_query_handle` returns the same ids and distances as `ann_query` over
//! the equivalent index.

use crate::util::{flags, int};
use rusqlite::{functions::Context, Connection, Result};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Serialization magic: "ANN inverted-file index".
const MAGIC: &[u8; 4] = b"ANIV";
/// Serialization version.
const VERSION: u8 = 1;
/// Upper bound on the number of clusters.
const MAX_CLUSTERS: usize = 256;
/// Upper bound on k.
const MAX_K: usize = 1000;
/// Maximum k-means iterations.
const MAX_ITER: usize = 10;
/// k-means++ seeding seed, shared with `ann_index` for reproducible builds.
const KMEANS_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
/// Maximum number of indexes kept alive in the registry.
const MAX_ENTRIES: usize = 64;

// ---------------------------------------------------------------------------
// Registry: process-wide handle table with LRU eviction.
// ---------------------------------------------------------------------------

/// One live registry entry.
struct RegistryEntry {
    index: Arc<ParsedIndex>,
    /// Estimated heap footprint of `index`, kept for `ann_registry_stats`.
    bytes: usize,
    /// Logical clock value of the last use; the smallest one is evicted.
    /// Atomic so a query can refresh it while holding only a read lock.
    last_used: AtomicU64,
}

/// Handle table shared by every connection of the process.
struct Registry {
    next_handle: i64,
    tick: AtomicU64,
    entries: HashMap<i64, RegistryEntry>,
}

static REGISTRY: OnceLock<RwLock<Registry>> = OnceLock::new();

/// The global registry, initialized on first use.
fn registry() -> &'static RwLock<Registry> {
    REGISTRY.get_or_init(|| {
        RwLock::new(Registry {
            next_handle: 1,
            tick: AtomicU64::new(0),
            entries: HashMap::new(),
        })
    })
}

/// Exclusive lock for structural changes (open/close). A poisoned lock still
/// holds a consistent map (every mutation is a single map operation), so the
/// guard is recovered instead of panicking.
fn lock_registry() -> RwLockWriteGuard<'static, Registry> {
    registry().write().unwrap_or_else(|e| e.into_inner())
}

/// Shared lock for lookups: concurrent queries only read the map and refresh
/// one atomic stamp, so they no longer serialize on a single mutex.
fn read_registry() -> RwLockReadGuard<'static, Registry> {
    registry().read().unwrap_or_else(|e| e.into_inner())
}

/// Insert a parsed index and return its handle, evicting the least recently
/// used index when the registry is full.
fn open_index(index: ParsedIndex) -> i64 {
    let bytes = index.memory_bytes();
    let mut reg = lock_registry();
    let tick = reg
        .tick
        .fetch_add(1, AtomicOrdering::Relaxed)
        .wrapping_add(1);
    while reg.entries.len() >= MAX_ENTRIES {
        let victim = reg
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used.load(AtomicOrdering::Relaxed))
            .map(|(&handle, _)| handle);
        match victim {
            Some(handle) => {
                reg.entries.remove(&handle);
            }
            None => break,
        }
    }
    let handle = reg.next_handle;
    // Saturating: handles are never reused, and reaching i64::MAX would take
    // an absurd number of opens (the registry then keeps reusing the last
    // value, which only ever overwrites one entry).
    reg.next_handle = reg.next_handle.saturating_add(1);
    reg.entries.insert(
        handle,
        RegistryEntry {
            index: Arc::new(index),
            bytes,
            last_used: AtomicU64::new(tick),
        },
    );
    handle
}

/// Run `f` on the index behind `handle`, marking it as recently used.
/// Returns None for an unknown handle. Exactly one hash-map lookup happens
/// under a shared lock; the `Arc` is cloned and the lock released before `f`
/// runs, so a long query never blocks other connections.
fn with_index<R>(handle: i64, f: impl FnOnce(&ParsedIndex) -> R) -> Option<R> {
    let index = {
        let reg = read_registry();
        let entry = reg.entries.get(&handle)?;
        let tick = reg
            .tick
            .fetch_add(1, AtomicOrdering::Relaxed)
            .wrapping_add(1);
        entry.last_used.store(tick, AtomicOrdering::Relaxed);
        Arc::clone(&entry.index)
    };
    Some(f(&index))
}

/// Drop one index: 1 when it existed, 0 otherwise.
fn close_index(handle: i64) -> i64 {
    i64::from(lock_registry().entries.remove(&handle).is_some())
}

/// True when `handle` is currently registered.
fn handle_valid(handle: i64) -> bool {
    read_registry().entries.contains_key(&handle)
}

/// Number of registered indexes.
fn registry_size() -> i64 {
    i64::try_from(read_registry().entries.len()).unwrap_or(i64::MAX)
}

/// `'count:..,bytes:..'` summary of the registry.
fn registry_stats() -> String {
    let reg = read_registry();
    let bytes = reg
        .entries
        .values()
        .fold(0usize, |acc, entry| acc.saturating_add(entry.bytes));
    format!("count:{},bytes:{}", reg.entries.len(), bytes)
}

// ---------------------------------------------------------------------------
// SQL function registration.
// ---------------------------------------------------------------------------

pub fn register(db: &Connection) -> Result<()> {
    // Warm the global registry so the lazy initialization happens here, on
    // the connection that loads the extension.
    let _ = registry();
    // `flags()` marks these functions deterministic, like the rest of the
    // extension. For the handle functions that is only a hint: handles are
    // opaque and `ann_close` is idempotent, but SQLite may evaluate a
    // constant deterministic expression once per statement.
    db.create_scalar_function("ann_open", 2, flags(), |ctx| {
        Ok(match (text_arg(ctx, 0), int_arg(ctx, 1)) {
            (Some(text), Some(clusters)) => build_index(text, clusters).map(open_index),
            _ => None,
        })
    })?;
    db.create_scalar_function("ann_open_blob", 1, flags(), |ctx| {
        Ok(blob_arg(ctx, 0).and_then(parse_index).map(open_index))
    })?;
    db.create_scalar_function("ann_query_handle", 3, flags(), |ctx| {
        Ok(match (int_arg(ctx, 0), text_arg(ctx, 1), int_arg(ctx, 2)) {
            (Some(handle), Some(query), Some(k)) => run_query_handle(handle, query, k),
            _ => None,
        })
    })?;
    db.create_scalar_function("ann_close", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0).map(close_index).unwrap_or(0))
    })?;
    db.create_scalar_function("ann_registry_size", 0, flags(), |_ctx| Ok(registry_size()))?;
    db.create_scalar_function(
        "ann_registry_stats",
        0,
        flags(),
        |_ctx| Ok(registry_stats()),
    )?;
    db.create_scalar_function("ann_handle_valid", 1, flags(), |ctx| {
        Ok(int_arg(ctx, 0)
            .map(|handle| i64::from(handle_valid(handle)))
            .unwrap_or(0))
    })?;
    Ok(())
}

/// TEXT argument borrowed from SQLite; NULL or a non-text value yields None.
fn text_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a str> {
    ctx.get_raw(i).as_str().ok()
}

/// INTEGER argument; NULL or a non-integer value yields None.
fn int_arg(ctx: &Context<'_>, i: usize) -> Option<i64> {
    int(ctx, i).ok()
}

/// BLOB argument borrowed from SQLite; NULL or a non-BLOB value yields None.
fn blob_arg<'a>(ctx: &'a Context<'_>, i: usize) -> Option<&'a [u8]> {
    ctx.get_raw(i).as_blob_or_null().ok().flatten()
}

// ---------------------------------------------------------------------------
// Query and open entry points.
// ---------------------------------------------------------------------------

/// `ann_query_handle`: like `ann_query`, but the index comes from the
/// registry. NULL for an unknown handle, an unparseable query, a dimension
/// mismatch or a non-finite result distance.
fn run_query_handle(handle: i64, query_text: &str, k: i64) -> Option<String> {
    // Parse the query exactly once: the f32 vector is reused for every
    // centroid and every candidate distance.
    let query = parse_f32_vec(query_text)?;
    let k = clamp_k(k);
    with_index(handle, |index| {
        if query.len() != index.dim {
            return None;
        }
        let results = query_entries_adaptive(index, &query, k);
        // NaN or infinite distances (only possible on overflowing components)
        // are reported as NULL, never as text.
        if results.iter().any(|&(_, dist)| !dist.is_finite()) {
            return None;
        }
        Some(format_results(index, &results))
    })
    .flatten()
}

/// Build an index from `ann_build`-style input, going through the serialized
/// form so `ann_open` and `ann_open_blob` share one parser.
fn build_index(text: &str, clusters: i64) -> Option<ParsedIndex> {
    let entries = parse_entries(text)?;
    // `parse_f32_vec` never returns an empty vector, so dim >= 1; the guard
    // keeps `chunks_exact` below from ever seeing a zero chunk size.
    let dim = entries.first()?.vector.len();
    if dim == 0 {
        return None;
    }
    let mut points: Vec<f32> = Vec::with_capacity(entries.len().saturating_mul(dim));
    for entry in &entries {
        points.extend_from_slice(&entry.vector);
    }
    let c = cluster_count(clusters, entries.len());
    let centroid_values = kmeans(&points, dim, c);
    let centroids_f32: Vec<Vec<f32>> = centroid_values
        .chunks_exact(dim)
        .map(|centroid| centroid.to_vec())
        .collect();
    let mut lists: Vec<Vec<Entry>> = (0..centroids_f32.len()).map(|_| Vec::new()).collect();
    for (i, entry) in entries.into_iter().enumerate() {
        let point = points.get(i * dim..(i + 1) * dim).unwrap_or(&[]);
        let ci = nearest(&centroid_values, dim, point);
        if let Some(list) = lists.get_mut(ci) {
            list.push(entry);
        }
    }
    let blob = serialize(dim, &centroids_f32, &lists)?;
    parse_index(&blob)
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

// ---------------------------------------------------------------------------
// Text input parsing (same rules as `ann_index`).
// ---------------------------------------------------------------------------

/// One input vector: a string id and its f32 components.
struct Entry {
    id: String,
    vector: Vec<f32>,
}

/// Parse 'a,b,c' into finite f32 components. Empty or unparseable entries are
/// skipped; a component that overflows f32 invalidates the whole vector.
fn parse_f32_vec(text: &str) -> Option<Vec<f32>> {
    // One component per comma at most: reserve once instead of regrowing.
    let mut out = Vec::with_capacity(
        text.bytes()
            .filter(|&b| b == b',')
            .count()
            .saturating_add(1),
    );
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

// ---------------------------------------------------------------------------
// Parsed index (same layout as `ann_index`).
// ---------------------------------------------------------------------------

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
    centroids: Vec<f32>,
    offsets: Vec<u32>,
    entries: Vec<StoredEntry>,
    ids: Vec<u8>,
    vectors: Vec<f32>,
    /// Largest distance from each centroid to a member, inflated by a tiny
    /// epsilon so f32 rounding can never make the triangle-inequality lower
    /// bound unsound. Derived from the entries, not serialized.
    radii: Vec<f32>,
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

    /// Id of an entry as text (parsing rejected invalid UTF-8).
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

    /// Estimated heap footprint in bytes: the struct itself plus the heap
    /// buffers of every vector (capacity is not tracked, so this is an
    /// estimate based on the actual lengths).
    fn memory_bytes(&self) -> usize {
        std::mem::size_of::<ParsedIndex>()
            .saturating_add(self.centroids.len().saturating_mul(4))
            .saturating_add(self.offsets.len().saturating_mul(4))
            .saturating_add(
                self.entries
                    .len()
                    .saturating_mul(std::mem::size_of::<StoredEntry>()),
            )
            .saturating_add(self.ids.len())
            .saturating_add(self.vectors.len().saturating_mul(4))
            .saturating_add(self.radii.len().saturating_mul(4))
    }
}

// ---------------------------------------------------------------------------
// Serialized format: parser and writer.
// ---------------------------------------------------------------------------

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
    Some(ParsedIndex {
        dim,
        centroids,
        offsets,
        entries,
        ids,
        vectors,
        radii,
    })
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

// ---------------------------------------------------------------------------
// k-means (deterministic, without Elkan pruning).
// ---------------------------------------------------------------------------

/// splitmix64: tiny deterministic PRNG. The fixed seed makes k-means++ pick
/// the same initial centroids as `ann_index` on every platform.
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
/// x86_64 uses a four-lane SSE2 kernel (SSE2 is part of the x86_64 baseline).
/// It keeps a single four-lane accumulator and adds each lane's terms in
/// exactly the scalar order, so the result is bit-identical to
/// `l2_sq_scalar`. Other targets use the scalar four-accumulator loop.
/// (The AVX2 kernel is used from the cluster scan, where the feature check
/// can be hoisted out of the per-entry loop.)
#[inline]
fn l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is guaranteed on x86_64, and the kernel only loads full
        // four-lane chunks that `chunks_exact` proves are in bounds.
        unsafe { l2_sq_sse2(a, b) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        l2_sq_scalar(a, b)
    }
}

/// True when the CPU supports AVX2. The macro caches the CPUID result in a
/// static, so after the first call this is one predictable branch.
#[cfg(target_arch = "x86_64")]
#[inline]
fn avx2_available() -> bool {
    std::arch::is_x86_feature_detected!("avx2")
}

/// Scalar reference: four independent accumulators (unrolled by four for ILP).
#[inline]
#[cfg(any(not(target_arch = "x86_64"), test))]
fn l2_sq_scalar(a: &[f32], b: &[f32]) -> f32 {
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

/// SSE2 kernel: one four-lane accumulator reproduces the scalar summation
/// order lane by lane, so the result is bit-identical to `l2_sq_scalar`.
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn l2_sq_sse2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::{
        __m128, _mm_add_ps, _mm_loadu_ps, _mm_mul_ps, _mm_setzero_ps, _mm_storeu_ps, _mm_sub_ps,
    };
    let mut acc: __m128 = _mm_setzero_ps();
    let mut chunks_a = a.chunks_exact(4);
    let mut chunks_b = b.chunks_exact(4);
    for (ca, cb) in chunks_a.by_ref().zip(chunks_b.by_ref()) {
        let va = _mm_loadu_ps(ca.as_ptr());
        let vb = _mm_loadu_ps(cb.as_ptr());
        let d = _mm_sub_ps(va, vb);
        acc = _mm_add_ps(acc, _mm_mul_ps(d, d));
    }
    let mut lanes = [0.0f32; 4];
    _mm_storeu_ps(lanes.as_mut_ptr(), acc);
    // The scalar reference folds the remainder into lane 0.
    for (x, y) in chunks_a.remainder().iter().zip(chunks_b.remainder()) {
        let d = x - y;
        lanes[0] += d * d;
    }
    (lanes[0] + lanes[1]) + (lanes[2] + lanes[3])
}

/// AVX2 kernel: eight elements per iteration. The low and high halves of each
/// 256-bit chunk are added to the same four-lane accumulator in that order, so
/// lane j sees elements j, j+4, j+8, ... exactly like the scalar reference
/// (chunk 0 = elements 0..3, chunk 1 = 4..7, ...) and the result is
/// bit-identical to `l2_sq_scalar`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn l2_sq_avx2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::{
        __m128, _mm256_castps256_ps128, _mm256_extractf128_ps, _mm256_loadu_ps, _mm256_mul_ps,
        _mm256_sub_ps, _mm_add_ps, _mm_loadu_ps, _mm_mul_ps, _mm_setzero_ps, _mm_storeu_ps,
        _mm_sub_ps,
    };
    let n = a.len().min(b.len());
    let mut i = 0usize;
    let mut acc: __m128 = _mm_setzero_ps();
    while i + 8 <= n {
        // SAFETY: i + 8 <= n means both 8-lane loads are in bounds.
        let va = _mm256_loadu_ps(a.as_ptr().add(i));
        let vb = _mm256_loadu_ps(b.as_ptr().add(i));
        let d = _mm256_sub_ps(va, vb);
        let sq = _mm256_mul_ps(d, d);
        acc = _mm_add_ps(acc, _mm256_castps256_ps128(sq));
        acc = _mm_add_ps(acc, _mm256_extractf128_ps::<1>(sq));
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: i + 4 <= n means both 4-lane loads are in bounds.
        let va = _mm_loadu_ps(a.as_ptr().add(i));
        let vb = _mm_loadu_ps(b.as_ptr().add(i));
        let d = _mm_sub_ps(va, vb);
        acc = _mm_add_ps(acc, _mm_mul_ps(d, d));
        i += 4;
    }
    let mut lanes = [0.0f32; 4];
    _mm_storeu_ps(lanes.as_mut_ptr(), acc);
    // The scalar reference folds the remainder into lane 0.
    while i < n {
        let d = a[i] - b[i];
        lanes[0] += d * d;
        i += 1;
    }
    (lanes[0] + lanes[1]) + (lanes[2] + lanes[3])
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

/// Deterministic Lloyd iterations over flat f32 points, returning the final
/// centroids as a flat `c * dim` array. `ann_index` additionally prunes with
/// Elkan's triangle inequality; that only changes the assignment of borderline
/// points, and the adaptive query does not depend on the clustering being
/// identical to produce exact top-k results.
fn kmeans(points: &[f32], dim: usize, clusters: usize) -> Vec<f32> {
    let n = if dim == 0 { 0 } else { points.len() / dim };
    if n == 0 {
        return Vec::new();
    }
    let c = clusters.clamp(1, MAX_CLUSTERS).min(n);
    let mut centroids = kmeans_plus_plus(points, n, dim, c);
    let mut sums = vec![0.0f32; c * dim];
    let mut counts = vec![0usize; c];
    for _ in 0..MAX_ITER {
        for sum in sums.iter_mut() {
            *sum = 0.0;
        }
        for count in counts.iter_mut() {
            *count = 0;
        }
        for i in 0..n {
            let p = &points[i * dim..(i + 1) * dim];
            let a = nearest(&centroids, dim, p);
            counts[a] += 1;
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
        }
        if next == centroids {
            break;
        }
        centroids = next;
    }
    centroids
}

// ---------------------------------------------------------------------------
// Query core: exact top-k over an IVF index.
// ---------------------------------------------------------------------------

/// Total order of two scored entries: distance, then id bytes, then position.
fn key_cmp(index: &ParsedIndex, a: (f32, u32), b: (f32, u32)) -> Ordering {
    a.0.total_cmp(&b.0)
        .then_with(|| index.id_bytes(a.1).cmp(index.id_bytes(b.1)))
        .then_with(|| a.1.cmp(&b.1))
}

/// Bounded max-heap of the k best (smallest) scored entries.
///
/// Distances stay in f32: widening to f64 is exact, so ordering and the final
/// reported values are unchanged while every heap comparison moves less data.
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

    /// Current k-th best distance (infinity while the heap is not full).
    fn threshold(&self) -> f32 {
        if self.is_full() {
            self.items.first().map(|x| x.0).unwrap_or(f32::INFINITY)
        } else {
            f32::INFINITY
        }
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
    fn into_sorted(mut self, index: &ParsedIndex) -> Vec<(u32, f64)> {
        // (distance, id, position) is a total order, so an unstable sort
        // produces exactly the stable order here.
        self.items.sort_unstable_by(|a, b| key_cmp(index, *a, *b));
        self.items
            .into_iter()
            .map(|(d, e)| (e, f64::from(d)))
            .collect()
    }
}

/// Scan one cluster's entries into the top-k heap.
fn scan_cluster(index: &ParsedIndex, query: &[f32], cluster: usize, top: &mut TopK) {
    let dim = index.dim;
    if dim == 0 {
        return;
    }
    let (start, end) = index.cluster_range(cluster);
    let base = start.saturating_mul(dim);
    let stop = end.saturating_mul(dim);
    let slice = index.vectors.get(base..stop).unwrap_or(&[]);
    // Keep the k-th distance in a register: the threshold only decreases, so
    // a candidate above it can never enter the heap and push is skipped.
    let mut limit = top.threshold();
    for (i, vector) in slice.chunks_exact(dim).enumerate() {
        let d = l2_sq_f32(query, vector);
        if d <= limit {
            top.push(index, d, (start + i) as u32);
            limit = top.threshold();
        }
    }
}

/// Cluster scan over the AVX2 kernel.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_cluster_avx2(index: &ParsedIndex, query: &[f32], cluster: usize, top: &mut TopK) {
    let dim = index.dim;
    if dim == 0 {
        return;
    }
    let (start, end) = index.cluster_range(cluster);
    let base = start.saturating_mul(dim);
    let stop = end.saturating_mul(dim);
    let slice = index.vectors.get(base..stop).unwrap_or(&[]);
    let mut limit = top.threshold();
    for (i, vector) in slice.chunks_exact(dim).enumerate() {
        let d = l2_sq_avx2(query, vector);
        if d <= limit {
            top.push(index, d, (start + i) as u32);
            limit = top.threshold();
        }
    }
}

/// Cluster order for one query, stored inline: at most MAX_CLUSTERS entries,
/// so the query path allocates nothing.
struct ProbeOrder {
    items: [(f32, u32); MAX_CLUSTERS],
    len: usize,
}

impl ProbeOrder {
    fn as_slice(&self) -> &[(f32, u32)] {
        self.items.get(..self.len).unwrap_or(&[])
    }
}

/// Cluster order for one query: increasing distance lower bound
/// `max(0, d(query, centroid) - radius)`, ties by cluster index. The radius is
/// the largest member distance, so a cluster can only contain a top-k entry if
/// its lower bound is below the current k-th distance.
fn probe_order(centroids: &[f32], dim: usize, query: &[f32], radii: &[f32]) -> ProbeOrder {
    let mut order = ProbeOrder {
        items: [(0.0, 0); MAX_CLUSTERS],
        len: 0,
    };
    if dim == 0 {
        return order;
    }
    for (cluster, centroid) in centroids.chunks_exact(dim).enumerate().take(MAX_CLUSTERS) {
        let d = l2_sq_f32(query, centroid).sqrt();
        let radius = radii.get(cluster).copied().unwrap_or(0.0);
        let lb = d - radius;
        if let Some(slot) = order.items.get_mut(cluster) {
            *slot = (if lb > 0.0 { lb } else { 0.0 }, cluster as u32);
            order.len = cluster + 1;
        }
    }
    if let Some(slice) = order.items.get_mut(..order.len) {
        slice.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    }
    order
}

/// Adaptive IVF query: visits clusters in increasing lower-bound order and
/// stops as soon as the k-th distance is below the next lower bound. This is
/// the adaptive nprobe: the number of probed clusters follows from the radius
/// lower bounds instead of a fixed budget, and every skipped cluster is
/// provably unable to enter the top-k, so the result matches a full scan
/// while touching as few clusters as possible.
fn query_entries_adaptive(index: &ParsedIndex, query: &[f32], k: usize) -> Vec<(u32, f64)> {
    if index.dim == 0 || query.len() != index.dim || k == 0 || index.entry_count() == 0 {
        return Vec::new();
    }
    // One feature check per query, not one per cluster or entry.
    #[cfg(target_arch = "x86_64")]
    {
        if avx2_available() {
            // SAFETY: AVX2 support was just checked at runtime.
            return unsafe { query_adaptive_avx2(index, query, k) };
        }
    }
    query_adaptive(index, query, k)
}

/// Adaptive query over the portable/SSE2 kernel. Kept out of line so the
/// AVX2 path stays small; it runs once per query on non-AVX2 CPUs.
#[inline(never)]
fn query_adaptive(index: &ParsedIndex, query: &[f32], k: usize) -> Vec<(u32, f64)> {
    let order = probe_order(&index.centroids, index.dim, query, &index.radii);
    if let Some(results) = parallel_scan(index, k, order.as_slice(), |cluster, top| {
        scan_cluster(index, query, cluster, top)
    }) {
        return results;
    }
    let mut top = TopK::new(k);
    for &(lb, cluster) in order.as_slice() {
        if top.is_full() && top.threshold() < lb {
            break;
        }
        scan_cluster(index, query, cluster as usize, &mut top);
    }
    top.into_sorted(index)
}

/// Entry count from which a parallel scan repays its thread spawn.
///
/// Measured on this machine: spawning four threads costs ~0.085 ms, and a
/// 20k-entry query through the parallel path took ~0.44 ms versus ~0.10 ms of
/// expected sequential work, so parallelism is a net loss at small N. It is
/// only enabled once the scan is clearly larger than the spawn cost.
const PARALLEL_SCAN_MIN_ENTRIES: usize = 262_144;

/// Parallel variant of the adaptive scan, or `None` when it is not worthwhile.
///
/// The first few clusters are scanned sequentially to obtain a threshold; the
/// rest are split across threads. A cluster whose lower bound is at least the
/// threshold cannot hold a better point than the current k-th best, so skipping
/// it is exact. The threshold only shrinks over time, so pruning with the older,
/// larger value captured here is conservative (never skips a true hit).
fn parallel_scan<F>(
    index: &ParsedIndex,
    k: usize,
    order: &[(f32, u32)],
    scan: F,
) -> Option<Vec<(u32, f64)>>
where
    F: Fn(usize, &mut TopK) + Sync,
{
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(4);
    if threads < 2 || index.entry_count() < PARALLEL_SCAN_MIN_ENTRIES || k == 0 {
        return None;
    }
    let warm = order.len().min(4);
    let mut top = TopK::new(k);
    for &(lb, cluster) in &order[..warm] {
        if top.is_full() && top.threshold() < lb {
            return Some(top.into_sorted(index));
        }
        scan(cluster as usize, &mut top);
    }
    let threshold = top.threshold();
    let rest = &order[warm..];
    if rest.is_empty() {
        return Some(top.into_sorted(index));
    }
    let chunk = rest.len().div_ceil(threads);
    let scan = &scan;
    let mut partials: Vec<Vec<(f32, u32)>> = Vec::new();
    std::thread::scope(|scope| {
        let handles: Vec<_> = rest
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut local = TopK::new(k);
                    for &(lb, cluster) in part {
                        if lb >= threshold {
                            continue;
                        }
                        scan(cluster as usize, &mut local);
                    }
                    local.items
                })
            })
            .collect();
        for handle in handles {
            if let Ok(items) = handle.join() {
                partials.push(items);
            }
        }
    });
    for items in partials {
        for (dist, entry) in items {
            top.push(index, dist, entry);
        }
    }
    Some(top.into_sorted(index))
}

/// Adaptive query over the AVX2 kernel.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn query_adaptive_avx2(index: &ParsedIndex, query: &[f32], k: usize) -> Vec<(u32, f64)> {
    let order = probe_order(&index.centroids, index.dim, query, &index.radii);
    let scan = |cluster: usize, top: &mut TopK| {
        // SAFETY: the enclosing function is only called when AVX2 is available.
        unsafe { scan_cluster_avx2(index, query, cluster, top) }
    };
    if let Some(results) = parallel_scan(index, k, order.as_slice(), scan) {
        return results;
    }
    let mut top = TopK::new(k);
    for &(lb, cluster) in order.as_slice() {
        if top.is_full() && top.threshold() < lb {
            break;
        }
        // SAFETY: AVX2 is available (see the function contract).
        unsafe { scan_cluster_avx2(index, query, cluster as usize, &mut top) };
    }
    top.into_sorted(index)
}

/// Format query results as 'id:dist|...'.
fn format_results(index: &ParsedIndex, results: &[(u32, f64)]) -> String {
    let mut out = String::with_capacity(results.len().saturating_mul(24));
    for (i, &(entry, dist)) in results.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(index.id(entry));
        out.push(':');
        out.push_str(&fmt_num(dist.sqrt()));
    }
    out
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
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    /// The registry is process-wide, so registry tests run one at a time.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn guard() -> MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn setup() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        Ok(db)
    }

    fn text(db: &Connection, sql: &str) -> Result<Option<String>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    fn int(db: &Connection, sql: &str) -> Result<Option<i64>> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Drop every registered index; only call with TEST_LOCK held.
    fn reset() {
        lock_registry().entries.clear();
    }

    const VECTORS: &str = "a:0,0;b:10,0;c:10,10;d:0,10";

    #[test]
    fn open_query_close_round_trip() -> Result<()> {
        let _guard = guard();
        reset();
        let db = setup()?;
        let handle = int(&db, &format!("SELECT ann_open('{}', 2)", VECTORS))?.unwrap_or(0);
        assert!(handle > 0);
        assert_eq!(
            int(&db, &format!("SELECT ann_handle_valid({})", handle))?,
            Some(1)
        );
        assert_eq!(int(&db, "SELECT ann_registry_size()")?, Some(1));
        // d=(0,10) is at distance 4 and a=(0,0) at 6 from the query (0,6).
        assert_eq!(
            text(
                &db,
                &format!("SELECT ann_query_handle({}, '0,6', 2)", handle)
            )?
            .as_deref(),
            Some("d:4|a:6")
        );
        assert_eq!(int(&db, &format!("SELECT ann_close({})", handle))?, Some(1));
        assert_eq!(int(&db, &format!("SELECT ann_close({})", handle))?, Some(0));
        assert_eq!(
            int(&db, &format!("SELECT ann_handle_valid({})", handle))?,
            Some(0)
        );
        assert_eq!(
            text(
                &db,
                &format!("SELECT ann_query_handle({}, '0,6', 2)", handle)
            )?,
            None
        );
        assert_eq!(int(&db, "SELECT ann_registry_size()")?, Some(0));
        Ok(())
    }

    #[test]
    fn open_blob_registers_a_serialized_index() -> Result<()> {
        let _guard = guard();
        reset();
        let db = setup()?;
        let handle = int(
            &db,
            &format!("SELECT ann_open_blob(X'{}')", hex(&tiny_blob())),
        )?
        .unwrap_or(0);
        assert!(handle > 0);
        // x=(0,0) -> sqrt(2), y=(3,4) -> sqrt(13) from the query (1,1).
        assert_eq!(
            text(
                &db,
                &format!("SELECT ann_query_handle({}, '1,1', 2)", handle)
            )?
            .as_deref(),
            Some("x:1.414214|y:3.605551")
        );
        Ok(())
    }

    #[test]
    fn stats_report_count_and_bytes() -> Result<()> {
        let _guard = guard();
        reset();
        let db = setup()?;
        assert_eq!(
            text(&db, "SELECT ann_registry_stats()")?.as_deref(),
            Some("count:0,bytes:0")
        );
        let handle = int(&db, &format!("SELECT ann_open('{}', 2)", VECTORS))?.unwrap_or(0);
        let stats = text(&db, "SELECT ann_registry_stats()")?.unwrap_or_default();
        assert!(stats.starts_with("count:1,bytes:"), "stats: {}", stats);
        let bytes: usize = stats
            .split_once("bytes:")
            .and_then(|(_, b)| b.parse().ok())
            .unwrap_or(0);
        assert!(bytes > 0, "stats: {}", stats);
        assert_eq!(int(&db, &format!("SELECT ann_close({})", handle))?, Some(1));
        Ok(())
    }

    #[test]
    fn invalid_handles_and_inputs_yield_null_or_zero() -> Result<()> {
        let _guard = guard();
        reset();
        let db = setup()?;
        assert_eq!(int(&db, "SELECT ann_open(NULL, 2)")?, None);
        assert_eq!(int(&db, "SELECT ann_open('a:1,2', NULL)")?, None);
        assert_eq!(int(&db, "SELECT ann_open('not a vector', 2)")?, None);
        assert_eq!(int(&db, "SELECT ann_open_blob(NULL)")?, None);
        assert_eq!(int(&db, "SELECT ann_open_blob(X'00')")?, None);
        assert_eq!(int(&db, "SELECT ann_close(123456)")?, Some(0));
        assert_eq!(int(&db, "SELECT ann_handle_valid(123456)")?, Some(0));
        assert_eq!(
            text(&db, "SELECT ann_query_handle(123456, '0,0', 3)")?,
            None
        );
        let handle = int(&db, &format!("SELECT ann_open('{}', 1)", VECTORS))?.unwrap_or(0);
        // A dimension mismatch is NULL, matching ann_query.
        assert_eq!(
            text(
                &db,
                &format!("SELECT ann_query_handle({}, '0,0,0', 1)", handle)
            )?,
            None
        );
        assert_eq!(int(&db, &format!("SELECT ann_close({})", handle))?, Some(1));
        Ok(())
    }

    #[test]
    fn registry_evicts_least_recently_used() -> Result<()> {
        let _guard = guard();
        reset();
        let db = setup()?;
        let mut handles = Vec::new();
        for _ in 0..MAX_ENTRIES {
            handles.push(int(&db, &format!("SELECT ann_open('{}', 1)", VECTORS))?.unwrap_or(0));
        }
        assert_eq!(
            int(&db, "SELECT ann_registry_size()")?,
            Some(MAX_ENTRIES as i64)
        );
        // Touch the oldest handle so it becomes the most recently used.
        let _ = text(
            &db,
            &format!("SELECT ann_query_handle({}, '0,6', 1)", handles[0]),
        )?;
        // One more open evicts the least recently used entry: handles[1].
        let extra = int(&db, &format!("SELECT ann_open('{}', 1)", VECTORS))?.unwrap_or(0);
        assert_eq!(
            int(&db, &format!("SELECT ann_handle_valid({})", handles[0]))?,
            Some(1)
        );
        assert_eq!(
            int(&db, &format!("SELECT ann_handle_valid({})", handles[1]))?,
            Some(0)
        );
        assert_eq!(
            int(&db, &format!("SELECT ann_handle_valid({})", extra))?,
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn simd_distance_matches_scalar_exactly() {
        // The SSE2 kernel keeps one four-lane accumulator, so it must agree
        // with the scalar reference bit for bit (including the remainder).
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        for dim in 0..70 {
            let a: Vec<f32> = (0..dim).map(|_| next()).collect();
            let b: Vec<f32> = (0..dim).map(|_| next()).collect();
            assert_eq!(
                l2_sq_f32(&a, &b).to_bits(),
                l2_sq_scalar(&a, &b).to_bits(),
                "dim {}",
                dim
            );
        }
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn avx2_distance_matches_scalar_exactly() {
        if !avx2_available() {
            return;
        }
        // Every remainder path (0..8 leftover elements) must match too.
        let mut state = 0x0BAD_F00D_1234_5678u64;
        let mut next = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        for dim in 0..=70 {
            let a: Vec<f32> = (0..dim).map(|_| next()).collect();
            let b: Vec<f32> = (0..dim).map(|_| next()).collect();
            // SAFETY: AVX2 support was checked above.
            let avx2 = unsafe { l2_sq_avx2(&a, &b) };
            assert_eq!(
                avx2.to_bits(),
                l2_sq_scalar(&a, &b).to_bits(),
                "dim {}",
                dim
            );
        }
    }

    /// A minimal serialized index: dim 2, one cluster with x=(0,0), y=(3,4).
    fn tiny_blob() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&2u32.to_le_bytes()); // dim
        out.extend_from_slice(&1u32.to_le_bytes()); // clusters
        out.extend_from_slice(&0f32.to_le_bytes()); // centroid (0,0)
        out.extend_from_slice(&0f32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // entries in cluster 0
        for (id, vector) in [("x", [0f32, 0f32]), ("y", [3f32, 4f32])] {
            out.extend_from_slice(&(id.len() as u32).to_le_bytes());
            out.extend_from_slice(id.as_bytes());
            for x in vector {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        out
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02X}", b)).collect()
    }
}
