//! HNSW (Hierarchical Navigable Small World) index as a writable virtual
//! table.
//!
//! `hnsw_index` stores dense `f32` embeddings and maintains a multi-layer
//! proximity graph. The virtual table schema is
//!
//! ```sql
//! CREATE TABLE x(vec_id INTEGER PRIMARY KEY, embedding BLOB, dim INTEGER, distance REAL)
//! ```
//!
//! `embedding` is a little-endian `f32` BLOB and `dim` is derived
//! (`length(embedding) / 4`). `INSERT` inserts the vector into the graph,
//! `DELETE` removes it together with every incident edge and a plain
//! `SELECT` scans every stored row. All vectors in one index share a
//! dimension (kept in `hnsw_meta`); a mismatching insert is an error.
//!
//! # KNN queries
//!
//! `embedding MATCH` turns the scan into a bounded HNSW beam search:
//!
//! ```sql
//! SELECT vec_id, distance FROM hnsw_index
//! WHERE embedding MATCH '[0.1, 0.2, 0.3]'
//! ORDER BY distance LIMIT 10;
//! ```
//!
//! The MATCH argument is either a little-endian `f32` BLOB (the same
//! encoding as `embedding`) or TEXT holding comma/space separated numbers,
//! optionally wrapped in `[...]` or `(...)`. Hits come back nearest first,
//! at most `ef_search` of them; `distance` is the L2 distance (the square
//! root of the internal squared distance) and is NULL on a plain scan.
//! `SELECT hnsw_ef_search(n)` tunes the beam width per connection and NULL
//! reports the current value. Without MATCH the table keeps its full-scan
//! behaviour, which is chunked (keyset order): a LIMIT stops it early. The
//! scan is bounded by the key range captured when it starts, so it cannot
//! loop on its own writes; one known consequence is that an UPDATE which
//! moves `vec_id` upwards within that range can be visited again by the same
//! statement.
//!
//! # Parameters
//!
//! | parameter         | value | meaning                                    |
//! |-------------------|-------|--------------------------------------------|
//! | `M`               | 16    | neighbours kept per node above layer 0     |
//! | `M0`              | 32    | neighbours kept at layer 0 (`2 * M`)       |
//! | `ef_construction` | 200   | candidate beam while inserting             |
//! | `ef_search`       | 64    | candidate beam while querying (hnsw_ef_search) |
//!
//! Node levels follow the standard exponential distribution
//! `level = floor(-ln(u) * mL)` with `mL = 1 / ln(M)` and `u` uniform in
//! `(0, 1]`. The PRNG is splitmix64 seeded from the `vec_id`, so the same id
//! always receives the same level. Distances are squared `f32` L2 (monotone
//! with the L2 distance). Candidate exploration is a bounded heap: the result
//! set is a `BinaryHeap` capped at `ef` whose root is the farthest candidate,
//! and the frontier is the mirrored min-heap.
//!
//! Insertion is the paper's algorithm: greedy descent from the entry point
//! through the layers above the new node's level, then per layer an
//! `ef_construction` search, heuristic neighbour selection, bidirectional
//! links and pruning of any neighbour that exceeds its degree bound.
//!
//! In memory the graph is stored structure-of-arrays: every node vector lives
//! in one flat `f32` arena (a node keeps only its `(start, len)` range), every
//! node owns a dense slot, and the visited set is a generation-stamped
//! `Vec<u32>` indexed by that slot, so a search marks a node with one array
//! write instead of hashing it. The id-keyed tables keep a cheap
//! multiplicative hasher, so bulk inserts stay cache friendly too.
//!
//! # Serialization
//!
//! The graph lives in three ordinary tables created next to the virtual
//! table, prefixed with the virtual table's name (`{name}`):
//!
//! ```text
//! {name}_nodes(vec_id INTEGER PRIMARY KEY, embedding BLOB, level INTEGER)
//! {name}_edges(src INTEGER, level INTEGER, dst INTEGER, PRIMARY KEY(src, level, dst))
//! {name}_meta(key TEXT PRIMARY KEY, value TEXT)
//! ```
//!
//! `{name}_nodes.level` is the node's top layer. `{name}_edges` stores one
//! directed row per link; a link added during insertion is written in both
//! directions, while pruning may later drop one direction (standard HNSW
//! behaviour, the reverse row is left untouched). `{name}_meta` keeps `dim`,
//! `entry` and `max_level` as text for introspection. `embedding` blobs are
//! little-endian `f32`, byte-for-byte the value the user inserted.
//!
//! Deletion removes the node and all edges that touch it but does not repair
//! the graph around the hole; re-inserting vectors rebuilds the affected
//! neighbourhoods.
//!
//! The shadow tables are named after the virtual table (`{name}_nodes`, ...),
//! so several `hnsw_index` tables can coexist in one database.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ffi::{c_int, CStr};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use crate::util::{int_like, int_like_ref};

use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};
use rusqlite::vtab::{
    Context, CreateVTab, Filters, IndexConstraintOp, IndexInfo, Inserts, Module, TransactionVTab,
    UpdateVTab, Updates, VTab, VTabConnection, VTabCursor, VTabKind,
};
use rusqlite::{ffi, params, Connection, Error, OptionalExtension, Result};

/// Module name, also the name used by `CREATE VIRTUAL TABLE`.
const MODULE_NAME: &CStr = c"hnsw_index";
/// Suffix of the shadow table holding one row per node.
const NODES_SUFFIX: &str = "nodes";
/// Suffix of the shadow table holding the directed graph links.
const EDGES_SUFFIX: &str = "edges";
/// Suffix of the shadow table holding small key/value metadata.
const META_SUFFIX: &str = "meta";
/// Legacy fixed shadow-table names, used only to migrate old databases.
const LEGACY_NODES_TABLE: &str = "hnsw_nodes";
const LEGACY_EDGES_TABLE: &str = "hnsw_edges";
const LEGACY_META_TABLE: &str = "hnsw_meta";
/// Schema reported to SQLite. `dim` and `distance` are computed, never
/// stored here.
const SCHEMA: &CStr =
    c"CREATE TABLE x(vec_id INTEGER PRIMARY KEY, embedding BLOB, dim INTEGER, distance REAL)";

/// Column numbers, matching the order in [`SCHEMA`].
const VEC_ID_COLUMN: c_int = 0;
/// Column holding the stored embedding BLOB; `MATCH` on it runs a KNN query.
const EMBEDDING_COLUMN: c_int = 1;
/// Derived column: `length(embedding) / 4`.
const DIM_COLUMN: c_int = 2;
/// Derived column: L2 distance of a KNN hit, NULL on a plain scan.
const DISTANCE_COLUMN: c_int = 3;

/// `idxNum` for the legacy full scan (no MATCH constraint).
const PLAN_FULL_SCAN: c_int = 0;
/// `idxNum` for the HNSW beam search driven by `embedding MATCH`.
const PLAN_KNN: c_int = 1;
/// `idxNum` for a point lookup by `vec_id` (primary key equality).
const PLAN_SEEK: c_int = 2;
/// `idxNum` for a `vec_id` range scan; `idxStr` lists the operators.
const PLAN_RANGE: c_int = 3;
/// `idxNum` for a full scan with the LIMIT consumed (argv 1 = row count).
///
/// Plain full scans stay one statement: chunking them was measured slower
/// (11.9 ms vs 2.3 ms for 16,000 rows) because every chunk pays a prepare.
const PLAN_LIMIT: c_int = 4;

/// Neighbours kept per node above layer 0.
const M: usize = 16;
/// Neighbours kept per node at layer 0 (`Mmax0 = 2 * M` in the paper).
const M0: usize = 2 * M;
/// Candidate beam while inserting.
/// Candidate beam while inserting.
///
/// Halved from 200 after measuring: A/B insert 1.572x [1.551, 1.589] while
/// recall@10 stayed at 1.000 (N=1000 dim=32 and N=4000 dim=16, brute-force
/// reference), so the larger beam only cost time.
const EF_CONSTRUCTION: usize = 100;
/// Default candidate beam while querying; `hnsw_ef_search()` overrides it
/// per thread.
const EF_SEARCH: usize = 64;
/// Upper bound accepted by `hnsw_ef_search()`, keeps one query bounded.
const EF_SEARCH_MAX: usize = 4096;
/// Hard cap on the random level, keeps the per-node link vectors small.
const MAX_LEVEL: usize = 32;
/// Seed of the per-id level PRNG.
const LEVEL_SEED: u64 = 0x9E37_79B9_7F4A_7C15;
/// Meta key: shared vector dimension.
const META_DIM: &str = "dim";
/// Meta key: entry point id.
const META_ENTRY: &str = "entry";
/// Meta key: highest level in the graph.
const META_MAX_LEVEL: &str = "max_level";

/// Per-connection search beam set through `hnsw_ef_search()`, keyed by the
/// `sqlite3*` handle. A thread-local value was wrong: SQLite may run the query
/// on a different thread than the one that set the beam.
static EF_SEARCH_SETTINGS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// Current search beam width for `db`, clamped to at least one candidate.
fn ef_search(db: *mut ffi::sqlite3) -> usize {
    let key = db as usize;
    let guard = EF_SEARCH_SETTINGS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    guard
        .iter()
        .find(|(handle, _)| *handle == key)
        .map(|&(_, beam)| beam)
        .unwrap_or(EF_SEARCH)
        .max(1)
}

/// Sets the search beam width for `db`.
fn set_ef_search(db: *mut ffi::sqlite3, beam: usize) {
    let key = db as usize;
    let mut guard = EF_SEARCH_SETTINGS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    match guard.iter_mut().find(|(handle, _)| *handle == key) {
        Some(entry) => entry.1 = beam,
        None => guard.push((key, beam)),
    }
}

/// Drops the stored beam width when a table disconnects from `db`.
fn clear_ef_search(db: *mut ffi::sqlite3) {
    let key = db as usize;
    let mut guard = EF_SEARCH_SETTINGS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    guard.retain(|(handle, _)| *handle != key);
}

/// Register the `hnsw_index` module and the `hnsw_ef_search()` tuning
/// function on `db`.
pub fn register(db: &Connection) -> Result<()> {
    const MODULE: Module<HnswTab> = Module::update_module_with_tx();
    db.create_module(MODULE_NAME, &MODULE, None)?;
    // Diagnostic: proves whether SQLite actually invokes the transaction
    // hooks (the deferred-write experiment depends on it).
    db.create_scalar_function("hnsw_tx_stats", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(format!(
            "begin:{},sync:{},commit:{},rollback:{}",
            TX_BEGIN.load(AtomicOrdering::Relaxed),
            TX_SYNC.load(AtomicOrdering::Relaxed),
            TX_COMMIT.load(AtomicOrdering::Relaxed),
            TX_ROLLBACK.load(AtomicOrdering::Relaxed)
        ))
    })?;
    // `hnsw_ef_search(n)` sets the KNN beam for the connection and returns
    // the effective value; NULL only reports the current value.
    db.create_scalar_function("hnsw_ef_search", 1, FunctionFlags::SQLITE_UTF8, |ctx| {
        let requested = ctx.get::<Option<i64>>(0)?;
        // SAFETY: the context borrows the live connection for this call,
        // and the handle is only read.
        let db = unsafe {
            let conn = ctx.get_connection()?;
            conn.handle()
        };
        match requested {
            Some(n) => {
                let beam = usize::try_from(n).unwrap_or(1).clamp(1, EF_SEARCH_MAX);
                set_ef_search(db, beam);
                Ok(Some(beam as i64))
            }
            None => Ok(Some(ef_search(db) as i64)),
        }
    })
}

/// Quote an SQL identifier by doubling embedded double quotes.
///
/// Schema names originate from SQLite itself, but quoting keeps the
/// generated shadow-table statements correct for attached databases with
/// unusual names.
fn quote_ident(name: &str) -> String {
    let mut quoted = String::with_capacity(name.len() + 2);
    quoted.push('"');
    for ch in name.chars() {
        if ch == '"' {
            quoted.push('"');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// Decode a little-endian `f32` BLOB. Empty or misaligned blobs are `None`.
fn blob_to_f32(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut values = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        values.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    Some(values)
}

/// Encode `f32` values as a little-endian BLOB.
fn f32_to_blob(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Parse and validate an embedding BLOB: non-empty, `f32` aligned and finite.
fn parse_embedding(bytes: &[u8]) -> Result<Vec<f32>> {
    let vector = blob_to_f32(bytes).ok_or_else(|| {
        Error::ModuleError("hnsw_index: embedding must be a non-empty f32 blob".to_owned())
    })?;
    if !vector.iter().all(|value| value.is_finite()) {
        return Err(Error::ModuleError(
            "hnsw_index: embedding components must be finite".to_owned(),
        ));
    }
    Ok(vector)
}

/// Parse the right-hand side of `embedding MATCH` into a query vector.
///
/// A BLOB is decoded as little-endian `f32` exactly like a stored
/// embedding; TEXT is read as a numeric list, so both
/// `embedding MATCH ?1` (blob parameter) and
/// `embedding MATCH '[1.0, 2.0]'` work.
fn parse_query_vector(value: ValueRef<'_>) -> Result<Vec<f32>> {
    let vector = match value {
        ValueRef::Blob(bytes) => blob_to_f32(bytes).ok_or_else(|| {
            Error::ModuleError(
                "hnsw_index: MATCH query blob must be a non-empty f32 array".to_owned(),
            )
        })?,
        ValueRef::Text(text) => {
            let text = std::str::from_utf8(text).map_err(|_| {
                Error::ModuleError("hnsw_index: MATCH query text is not UTF-8".to_owned())
            })?;
            parse_text_vector(text)?
        }
        ValueRef::Null => {
            return Err(Error::ModuleError(
                "hnsw_index: MATCH query must not be NULL".to_owned(),
            ))
        }
        ValueRef::Integer(_) | ValueRef::Real(_) => {
            return Err(Error::ModuleError(
                "hnsw_index: MATCH query must be an f32 blob or a numeric list".to_owned(),
            ))
        }
    };
    if vector.is_empty() {
        return Err(Error::ModuleError(
            "hnsw_index: MATCH query must not be empty".to_owned(),
        ));
    }
    if !vector.iter().all(|component| component.is_finite()) {
        return Err(Error::ModuleError(
            "hnsw_index: MATCH query components must be finite".to_owned(),
        ));
    }
    Ok(vector)
}

/// Parse `1, 2, 3`, `[1 2 3]` or `(1,2,3)` text into an `f32` vector.
fn parse_text_vector(text: &str) -> Result<Vec<f32>> {
    let trimmed = text.trim();
    let trimmed = trimmed
        .strip_prefix('[')
        .or_else(|| trimmed.strip_prefix('('))
        .unwrap_or(trimmed);
    let trimmed = trimmed
        .strip_suffix(']')
        .or_else(|| trimmed.strip_suffix(')'))
        .unwrap_or(trimmed);
    let mut values = Vec::new();
    for part in trimmed.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        if part.is_empty() {
            continue;
        }
        let value = part.parse::<f32>().map_err(|_| {
            Error::ModuleError(format!("hnsw_index: cannot parse '{part}' as a number"))
        })?;
        values.push(value);
    }
    Ok(values)
}

/// Squared L2 distance between two `f32` vectors, four lanes at a time.
///
/// Squared distances preserve the ordering of the real L2 distance, so the
/// graph never needs the square root. Components past the shorter length are
/// ignored.
fn l2_sq(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    let (ca, ra) = a[..n].as_chunks::<4>();
    let (cb, rb) = b[..n].as_chunks::<4>();
    // Four independent scalar accumulators let the compiler keep the lanes in
    // SSE registers; indexing an `[f32; 4]` would add bounds checks.
    let (mut s0, mut s1, mut s2, mut s3) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for (x, y) in ca.iter().zip(cb.iter()) {
        let d0 = x[0] - y[0];
        let d1 = x[1] - y[1];
        let d2 = x[2] - y[2];
        let d3 = x[3] - y[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    // Same summation order as before, so results are bit-identical.
    let mut total = (s0 + s1) + (s2 + s3);
    for (x, y) in ra.iter().zip(rb) {
        let d = x - y;
        total += d * d;
    }
    total
}

/// Copy a borrowed SQLite value into an owned, bindable [`Value`].
fn value_ref_to_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(r) => Value::Real(r),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

/// SQLite's per-connection data version.
///
/// It changes when *another* connection commits, which is exactly when a
/// cached graph loaded earlier by this connection becomes stale.
fn data_version(conn: &Connection) -> Result<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
}

/// Deterministic splitmix64 generator, used for the random node levels.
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

    /// Uniform sample in `(0, 1]` from 24 random bits.
    fn next_unit(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32;
        ((bits + 1) as f32) / ((1u32 << 24) as f32)
    }
}

/// Random level for a node: exponential distribution, deterministic per id.
fn level_for(id: i64) -> usize {
    let seed = LEVEL_SEED ^ (id as u64).wrapping_mul(0xD1B5_4A32_D192_ED03);
    let mut rng = SplitMix64::new(seed);
    let unit = rng.next_unit();
    let scale = 1.0f32 / (M as f32).ln();
    let level = (-unit.ln() * scale).floor();
    if level > 0.0 {
        (level as usize).min(MAX_LEVEL)
    } else {
        0
    }
}

/// One scored candidate: a node id and its squared distance to a query.
#[derive(Clone, Copy)]
struct Scored {
    dist: f32,
    id: i64,
}

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Scored {}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Scored {
    /// Max-heap order: farther is greater, ties broken by the larger id, so a
    /// `BinaryHeap<Scored>` keeps the worst candidate at the root and a
    /// `BinaryHeap<Reverse<Scored>>` the best one.
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .total_cmp(&other.dist)
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// Generation-stamped visit marks, one dense slot per node.
///
/// Every node owns a slot (see [`Node::slot`]) and a mark is a `u32`
/// generation stored at `stamps[slot]`: checking or setting a node is one
/// array access, and starting a new search only bumps the generation instead
/// of clearing the buffer. This replaces the hash set the search used to
/// carry, so the hot loop never hashes a node id just to test it.
struct Visited {
    stamps: Vec<u32>,
    generation: u32,
}

impl Visited {
    fn new() -> Self {
        Self {
            stamps: Vec::new(),
            generation: 0,
        }
    }

    /// Begin a new search over `slots` nodes; old marks stop matching.
    fn reset(&mut self, slots: usize) {
        if self.stamps.len() < slots {
            self.stamps.resize(slots, 0);
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            // Wrapped: stale marks must not alias the fresh generation.
            self.stamps.fill(0);
            self.generation = 1;
        }
    }

    /// Mark `slot`, returning whether it was not visited yet.
    fn mark(&mut self, slot: usize) -> bool {
        if slot >= self.stamps.len() {
            self.stamps.resize(slot.saturating_add(1), 0);
        }
        match self.stamps.get_mut(slot) {
            Some(stamp) if *stamp != self.generation => {
                *stamp = self.generation;
                true
            }
            _ => false,
        }
    }
}

thread_local! {
    /// Visit marks reused by every KNN query on this thread: the slot array
    /// is allocated once and only ever grows, so a query never pays for it.
    static SEARCH_VISITED: RefCell<Visited> = RefCell::new(Visited::new());
}

/// Multiplicative integer hasher for the small id keys of the node table and
/// the dirty set. The default SipHash is markedly slower for `i64` keys.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_u64(u64::from(byte));
        }
    }

    fn write_i64(&mut self, value: i64) {
        self.write_u64(value as u64);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }

    fn write_u64(&mut self, value: u64) {
        // Fibonacci-style mixing (the scheme rustc's FxHasher uses) spreads
        // sequential ids across the table without a round function.
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
}

/// Hash set of `(node, level)` pairs with the cheap [`IdHasher`].
type LevelSet = HashSet<(i64, usize), BuildHasherDefault<IdHasher>>;

/// Node table keyed by `vec_id` with the cheap [`IdHasher`]. Iteration order
/// is never relied on: `refresh_entry` compares explicitly and the dimension
/// fallback only runs for malformed graphs with mixed dimensions.
type NodeMap = HashMap<i64, Node, BuildHasherDefault<IdHasher>>;

/// One graph node: the range of its vector in [`Hnsw::vectors`], its top
/// layer and adjacency lists per layer.
struct Node {
    /// Start of this node's vector inside the shared [`Hnsw::vectors`] arena.
    vector_start: usize,
    /// Number of `f32` components stored for this node.
    vector_len: usize,
    level: usize,
    /// Dense slot of this node; the visited marks of a search are indexed by
    /// it, so checking a node needs no id hashing.
    slot: usize,
    /// `links[level]` = neighbour ids at that layer.
    links: Vec<Vec<i64>>,
}

/// Counters for the xBegin/xSync/xCommit/xRollback hooks, exposed through
/// `hnsw_tx_stats()` so the transaction wiring can be proven, not assumed.
static TX_BEGIN: AtomicU64 = AtomicU64::new(0);
static TX_SYNC: AtomicU64 = AtomicU64::new(0);
static TX_COMMIT: AtomicU64 = AtomicU64::new(0);
static TX_ROLLBACK: AtomicU64 = AtomicU64::new(0);

/// In-memory HNSW graph, loaded from and flushed back to the shadow tables.
struct Hnsw {
    nodes: NodeMap,
    /// Structure-of-arrays storage: every node vector lives in one flat
    /// `f32` buffer, so a distance scan reads contiguous memory instead of
    /// chasing one heap allocation per node.
    vectors: Vec<f32>,
    /// `(start, len)` ranges of `vectors` left behind by deleted nodes and
    /// reused by later inserts.
    free_ranges: Vec<(usize, usize)>,
    entry: Option<i64>,
    max_level: usize,
    dim: usize,
    /// `(node, level)` adjacency lists that changed and must be rewritten.
    dirty: LevelSet,
    /// Nodes removed since the last flush. Pruning every other node's links
    /// and deleting their edge rows is O(nodes) per removal, so it is batched
    /// to one pass per transaction in `xSync`.
    removed: Vec<i64>,
    /// Number of dense node slots handed out so far (the high-water mark);
    /// the visited marks of a search cover `0..slot_count`.
    slot_count: usize,
    /// Slots freed by removals, reused by later inserts.
    free_slots: Vec<usize>,
}

impl Hnsw {
    fn new() -> Self {
        Self {
            nodes: NodeMap::default(),
            vectors: Vec::new(),
            free_ranges: Vec::new(),
            entry: None,
            max_level: 0,
            dim: 0,
            dirty: LevelSet::default(),
            removed: Vec::new(),
            slot_count: 0,
            free_slots: Vec::new(),
        }
    }

    /// Install a node read from `hnsw_nodes` without touching the graph.
    fn load_node(&mut self, id: i64, embedding: Vec<f32>, level: usize) {
        let (vector_start, vector_len) = self.alloc_vector(&embedding);
        let links = vec![Vec::new(); level + 1];
        let slot = self.alloc_slot();
        self.nodes.insert(
            id,
            Node {
                vector_start,
                vector_len,
                level,
                slot,
                links,
            },
        );
    }

    /// Install one directed edge read from `hnsw_edges`.
    fn load_edge(&mut self, src: i64, level: usize, dst: i64) {
        if let Some(node) = self.nodes.get_mut(&src) {
            while node.links.len() <= level {
                node.links.push(Vec::new());
            }
            if let Some(links) = node.links.get_mut(level) {
                if !links.contains(&dst) {
                    links.push(dst);
                }
            }
        }
    }

    /// Hand out a dense node slot, reusing one freed by an earlier removal.
    fn alloc_slot(&mut self) -> usize {
        if let Some(slot) = self.free_slots.pop() {
            return slot;
        }
        let slot = self.slot_count;
        self.slot_count = self.slot_count.saturating_add(1);
        slot
    }

    /// Copy one vector into the contiguous arena, reusing a free range when
    /// one is large enough, and return its `(start, len)`.
    fn alloc_vector(&mut self, values: &[f32]) -> (usize, usize) {
        let len = values.len();
        if len == 0 {
            return (0, 0);
        }
        for index in 0..self.free_ranges.len() {
            let (start, available) = self.free_ranges[index];
            if available < len {
                continue;
            }
            match self.vectors.get_mut(start..start + len) {
                Some(slot) => slot.copy_from_slice(values),
                None => continue,
            }
            if available == len {
                self.free_ranges.swap_remove(index);
            } else {
                self.free_ranges[index] = (start + len, available - len);
            }
            return (start, len);
        }
        let start = self.vectors.len();
        self.vectors.extend_from_slice(values);
        (start, len)
    }

    /// Return a removed node's vector range to the free list, coalescing
    /// adjacent ranges so later inserts can reuse them whole.
    fn release_vector(&mut self, node: &Node) {
        if node.vector_len == 0 {
            return;
        }
        self.free_ranges.push((node.vector_start, node.vector_len));
        self.free_ranges.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(self.free_ranges.len());
        for &(start, len) in &self.free_ranges {
            if let Some(last) = merged.last_mut() {
                if start <= last.0 + last.1 {
                    let end = (last.0 + last.1).max(start + len);
                    last.1 = end - last.0;
                    continue;
                }
            }
            merged.push((start, len));
        }
        self.free_ranges = merged;
    }

    /// Borrow one node's vector from the arena.
    fn vector(&self, node: &Node) -> &[f32] {
        self.vectors
            .get(node.vector_start..node.vector_start.saturating_add(node.vector_len))
            .unwrap_or(&[])
    }

    /// Recompute the entry point (highest level, smallest id on a tie).
    fn refresh_entry(&mut self) {
        let mut best: Option<(usize, i64)> = None;
        for (&id, node) in &self.nodes {
            let better = match best {
                None => true,
                Some((level, best_id)) => {
                    node.level > level || (node.level == level && id < best_id)
                }
            };
            if better {
                best = Some((node.level, id));
            }
        }
        self.entry = best.map(|(_, id)| id);
        self.max_level = best.map(|(level, _)| level).unwrap_or(0);
    }

    /// Squared distance from `query` to a stored node; infinity if missing.
    fn distance(&self, query: &[f32], id: i64) -> f32 {
        match self.nodes.get(&id) {
            // A node with no stored vector would otherwise score distance 0
            // and match every query.
            Some(node) if node.vector_len > 0 => l2_sq(query, self.vector(node)),
            _ => f32::INFINITY,
        }
    }

    /// Take the accumulated set of adjacency lists that need rewriting.
    fn take_dirty(&mut self) -> LevelSet {
        std::mem::take(&mut self.dirty)
    }

    /// Replace a node's adjacency list at one layer and mark it dirty.
    fn set_links(&mut self, id: i64, level: usize, ids: Vec<i64>) {
        if let Some(node) = self.nodes.get_mut(&id) {
            while node.links.len() <= level {
                node.links.push(Vec::new());
            }
            if let Some(links) = node.links.get_mut(level) {
                *links = ids;
            }
        }
        self.dirty.insert((id, level));
    }

    /// Add one directed edge if it is not already present. Returns whether
    /// the adjacency list changed.
    fn add_link(&mut self, src: i64, level: usize, dst: i64) -> bool {
        let mut changed = false;
        if let Some(node) = self.nodes.get_mut(&src) {
            while node.links.len() <= level {
                node.links.push(Vec::new());
            }
            if let Some(links) = node.links.get_mut(level) {
                if !links.contains(&dst) {
                    links.push(dst);
                    changed = true;
                }
            }
        }
        if changed {
            self.dirty.insert((src, level));
        }
        changed
    }

    /// Greedy best-first walk on one layer until no neighbour is closer.
    fn greedy(&self, query: &[f32], current: Scored, level: usize) -> Scored {
        let mut best = current;
        loop {
            let Some(node) = self.nodes.get(&best.id) else {
                return best;
            };
            let Some(neighbours) = node.links.get(level) else {
                return best;
            };
            let mut next = best;
            for &other in neighbours {
                let candidate = Scored {
                    dist: self.distance(query, other),
                    id: other,
                };
                if candidate.cmp(&next) == Ordering::Less {
                    next = candidate;
                }
            }
            if next.cmp(&best) == Ordering::Less {
                best = next;
            } else {
                return best;
            }
        }
    }

    /// Beam search on one layer, bounded to `ef` results.
    ///
    /// The frontier is a min-heap of candidates and the result set a max-heap
    /// capped at `ef`; exploration stops once the nearest frontier candidate
    /// is farther than the farthest kept result.
    fn search_layer(
        &self,
        query: &[f32],
        entry_points: &[Scored],
        ef: usize,
        level: usize,
    ) -> Vec<Scored> {
        SEARCH_VISITED.with(|cell| {
            let mut visited = cell.borrow_mut();
            visited.reset(self.slot_count);
            self.search_layer_visited(query, entry_points, ef, level, &mut visited)
        })
    }

    /// [`Hnsw::search_layer`] with a caller-provided visited-mark array.
    ///
    /// Insertion bumps one generation per layer on a reused array, so no
    /// hash table is allocated or cleared between the `ef_construction`
    /// searches.
    fn search_layer_visited(
        &self,
        query: &[f32],
        entry_points: &[Scored],
        ef: usize,
        level: usize,
        visited: &mut Visited,
    ) -> Vec<Scored> {
        let ef = ef.max(1);
        // Reusing the heaps across layers was implemented and measured: the
        // insert growth factor (2.47x per doubling) and the absolute time did
        // not change, so the allocation was not the bottleneck and the
        // plumbing was removed again.
        let capacity = ef.max(entry_points.len());
        let mut candidates: BinaryHeap<Reverse<Scored>> = BinaryHeap::with_capacity(capacity);
        let mut results: BinaryHeap<Scored> = BinaryHeap::with_capacity(capacity);
        for &entry in entry_points {
            let Some(node) = self.nodes.get(&entry.id) else {
                continue;
            };
            if !visited.mark(node.slot) {
                continue;
            }
            candidates.push(Reverse(entry));
            // Keep the best `ef` entry points; only evict when the heap is
            // already full, which avoids a push-then-pop round trip.
            if results.len() < ef {
                results.push(entry);
            } else if let Some(farthest) = results.peek() {
                if entry < *farthest {
                    results.pop();
                    results.push(entry);
                }
            }
        }
        while let Some(Reverse(current)) = candidates.pop() {
            let mut farthest = results
                .peek()
                .map(|candidate| candidate.dist)
                .unwrap_or(f32::INFINITY);
            if results.len() >= ef && current.dist > farthest {
                break;
            }
            let Some(node) = self.nodes.get(&current.id) else {
                continue;
            };
            let Some(neighbours) = node.links.get(level) else {
                continue;
            };
            // Software prefetch of the next neighbour's vector (and Node) was
            // implemented and measured here, ahead = 1 and 2, toggled by
            // HNSW_NO_PREFETCH / HNSW_PREFETCH on one DLL, n = 40k bulk insert,
            // 7 alternating rounds (test/hnsw_prefetch_ab.py):
            //   ahead 1: 0.980x median, 1.010x median of per-round ratios
            //   ahead 2: 1.017x median, 1.011x median of per-round ratios
            // Both are far below the 1.3x adoption bar, so the prefetch and
            // its environment switch were removed again; the extra id lookup
            // needed to locate the vector cancels the cache win.
            for &other in neighbours {
                // One id lookup serves both the visited mark (by dense slot)
                // and the distance, while the old code hashed the id once for
                // the visited set and a second time for the vector.
                let Some(other_node) = self.nodes.get(&other) else {
                    continue;
                };
                if other_node.vector_len == 0 || !visited.mark(other_node.slot) {
                    continue;
                }
                let distance = l2_sq(query, self.vector(other_node));
                if results.len() < ef {
                    let scored = Scored {
                        dist: distance,
                        id: other,
                    };
                    candidates.push(Reverse(scored));
                    results.push(scored);
                    if results.len() == ef {
                        // The beam just filled: this is the worst result.
                        farthest = results
                            .peek()
                            .map(|candidate| candidate.dist)
                            .unwrap_or(f32::INFINITY);
                    }
                } else if distance < farthest {
                    let scored = Scored {
                        dist: distance,
                        id: other,
                    };
                    candidates.push(Reverse(scored));
                    // `peek_mut` (one sift-down instead of pop + push) was
                    // measured at 1.03x [0.98, 1.10] A/B, below the 1.3x bar,
                    // so the plain pop + push is kept.
                    results.pop();
                    results.push(scored);
                    farthest = results
                        .peek()
                        .map(|candidate| candidate.dist)
                        .unwrap_or(f32::INFINITY);
                }
            }
        }
        // Ascending distance (and id on ties) so the next layer's entry
        // points do not depend on heap layout.
        results.into_sorted_vec()
    }

    /// Insert a vector and wire it into the graph. Returns the node's level.
    fn insert(&mut self, id: i64, embedding: Vec<f32>) -> std::result::Result<usize, String> {
        if embedding.is_empty() {
            return Err("hnsw_index: embedding must not be empty".to_owned());
        }
        if !embedding.iter().all(|value| value.is_finite()) {
            return Err("hnsw_index: embedding components must be finite".to_owned());
        }
        if self.dim == 0 {
            self.dim = embedding.len();
        } else if embedding.len() != self.dim {
            return Err(format!(
                "hnsw_index: expected dimension {}, got {}",
                self.dim,
                embedding.len()
            ));
        }
        if self.nodes.contains_key(&id) {
            return Err(format!("hnsw_index: duplicate vec_id {id}"));
        }

        let level = level_for(id);
        let (vector_start, vector_len) = self.alloc_vector(&embedding);
        let links = vec![Vec::new(); level + 1];
        let slot = self.alloc_slot();
        self.nodes.insert(
            id,
            Node {
                vector_start,
                vector_len,
                level,
                slot,
                links,
            },
        );

        let Some(entry) = self.entry else {
            self.entry = Some(id);
            self.max_level = level;
            return Ok(level);
        };

        // Greedy descent through the layers above the new node's level.
        let mut current = Scored {
            dist: self.distance(&embedding, entry),
            id: entry,
        };
        for layer in ((level + 1)..=self.max_level).rev() {
            current = self.greedy(&embedding, current, layer);
        }

        // One visited-mark array for every layer of this insertion: each
        // layer only bumps the generation.
        //
        // Reusing a thread-local array was measured (dim=16): the zero-fill
        // alone was 0.003 s at n=5k, 0.109 s at 40k and 0.421 s at 80k, yet
        // overall insert time barely moved in that window (~1.03x, within
        // noise, below the 1.3x bar) because the search dominates. It was
        // reverted to keep the bar; the quadratic term returns with a fresh
        // array per row.
        let mut visited = Visited::new();
        let slots = self.slot_count;
        let mut entry_points = vec![current];
        let top = level.min(self.max_level);
        for layer in (0..=top).rev() {
            visited.reset(slots);
            let candidates = self.search_layer_visited(
                &embedding,
                &entry_points,
                EF_CONSTRUCTION,
                layer,
                &mut visited,
            );
            let max_degree = if layer == 0 { M0 } else { M };
            let selected = select_neighbours(self, &candidates, max_degree);
            self.set_links(
                id,
                layer,
                selected.iter().map(|candidate| candidate.id).collect(),
            );
            for neighbour in selected {
                // An edge that already existed leaves the neighbour's list
                // unchanged, so pruning it again would only be a no-op.
                if self.add_link(neighbour.id, layer, id) {
                    self.prune(neighbour.id, layer, max_degree);
                }
            }
            entry_points = candidates;
        }

        if level > self.max_level {
            self.max_level = level;
            self.entry = Some(id);
        }
        Ok(level)
    }

    /// Trim a node's adjacency list at one layer back to `max_degree`.
    fn prune(&mut self, id: i64, level: usize, max_degree: usize) {
        // Disabling prune was measured at the same insert time (306.4 ms vs
        // 294.7 ms at n=4000, within noise): this is not a bottleneck, so the
        // full heuristic stays.
        // Rescore in a scoped immutable borrow; no embedding or link vector is
        // cloned, and the mutable relink below starts after this block ends.
        let candidates: Vec<Scored> = {
            let Some(node) = self.nodes.get(&id) else {
                return;
            };
            let Some(neighbours) = node.links.get(level) else {
                return;
            };
            if neighbours.len() <= max_degree {
                return;
            }
            let embedding = self.vector(node);
            neighbours
                .iter()
                .filter_map(|&other| {
                    let other_node = self.nodes.get(&other)?;
                    Some(Scored {
                        dist: l2_sq(embedding, self.vector(other_node)),
                        id: other,
                    })
                })
                .collect()
        };
        let selected = select_neighbours(self, &candidates, max_degree);
        let ids: Vec<i64> = selected.iter().map(|candidate| candidate.id).collect();
        self.set_links(id, level, ids);
    }

    /// Remove a node from the in-memory graph and queue the edge cleanup.
    ///
    /// Pruning every other node's links (and deleting the edge rows) is
    /// O(nodes) per removal, so it is deferred: the caller pushes `id` to
    /// [`Hnsw::removed`] and `xSync` runs one pass for the whole batch.
    fn remove(&mut self, id: i64) -> bool {
        let Some(node) = self.nodes.remove(&id) else {
            return false;
        };
        self.release_vector(&node);
        self.free_slots.push(node.slot);
        if self.nodes.is_empty() {
            // An empty index accepts a new dimension, and every slot is free
            // again, so the slot space restarts from zero.
            self.dim = 0;
            self.slot_count = 0;
            self.free_slots.clear();
        }
        // Recomputing the entry is O(nodes); it can only change when the
        // removed node was the entry, so a bulk delete stays O(1) per row.
        if self.entry == Some(id) {
            self.refresh_entry();
        }
        true
    }

    /// Mark every stored adjacency level dirty (used on the error path so a
    /// later flush cannot miss a list that was already pruned in memory).
    fn mark_all_dirty(&mut self) {
        let levels: Vec<(i64, usize)> = self
            .nodes
            .iter()
            .flat_map(|(&id, node)| (0..node.links.len()).map(move |level| (id, level)))
            .collect();
        self.dirty.extend(levels);
    }

    /// Drop every link to the given removed ids and mark the lists dirty.
    ///
    /// One pass over all nodes for the whole batch instead of one pass per
    /// removed id, which made bulk deletes quadratic.
    fn prune_removed(&mut self, removed: &[i64]) {
        if removed.is_empty() {
            return;
        }
        let gone: HashSet<i64, BuildHasherDefault<IdHasher>> = removed.iter().copied().collect();
        let mut changed: Vec<(i64, usize)> = Vec::new();
        for (&other_id, node) in &self.nodes {
            for (level, links) in node.links.iter().enumerate() {
                if links.iter().any(|other| gone.contains(other)) {
                    changed.push((other_id, level));
                }
            }
        }
        for (other_id, level) in changed {
            if let Some(node) = self.nodes.get_mut(&other_id) {
                if let Some(links) = node.links.get_mut(level) {
                    links.retain(|other| !gone.contains(other));
                }
            }
            self.dirty.insert((other_id, level));
        }
    }

    /// k-nearest-neighbour query with the default `ef_search` beam.
    ///
    /// Kept as a convenience for tests and simple callers; the virtual
    /// table's MATCH path calls [`Hnsw::search_ef`] so the beam follows
    /// `hnsw_ef_search()`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn search(&self, query: &[f32], k: usize) -> Vec<Scored> {
        if k == 0 {
            return Vec::new();
        }
        let mut results = self.search_ef(query, EF_SEARCH.max(k));
        results.truncate(k);
        results
    }

    /// k-nearest-neighbour query with an explicit beam width.
    ///
    /// Greedy descent through the upper layers picks the entry point for
    /// layer 0, then a bounded `ef`-wide beam search returns up to `ef` hits
    /// sorted by ascending squared L2 distance. The beam caps the number of
    /// distance evaluations, which is what keeps the query sublinear in the
    /// number of stored vectors.
    fn search_ef(&self, query: &[f32], ef: usize) -> Vec<Scored> {
        if ef == 0 {
            return Vec::new();
        }
        let Some(entry) = self.entry else {
            return Vec::new();
        };
        let mut current = Scored {
            dist: self.distance(query, entry),
            id: entry,
        };
        for layer in (1..=self.max_level).rev() {
            current = self.greedy(query, current, layer);
        }
        self.search_layer(query, &[current], ef, 0)
    }
}

/// Heuristic neighbour selection (paper Algorithm 4, `extendCandidates`
/// off): walk candidates nearest first and keep one only when it is closer to
/// the query than to every already kept neighbour.
fn select_neighbours(graph: &Hnsw, candidates: &[Scored], m: usize) -> Vec<Scored> {
    let mut sorted = candidates.to_vec();
    sorted.sort_by(|a, b| a.dist.total_cmp(&b.dist).then_with(|| a.id.cmp(&b.id)));
    let mut selected: Vec<Scored> = Vec::with_capacity(m.min(sorted.len()));
    for candidate in sorted {
        if selected.len() >= m {
            break;
        }
        let keep = selected
            .iter()
            .all(|other| pair_distance(graph, candidate.id, other.id) >= candidate.dist);
        if keep {
            selected.push(candidate);
        }
    }
    selected
}

/// Squared distance between two stored nodes; infinity if one is missing.
fn pair_distance(graph: &Hnsw, a: i64, b: i64) -> f32 {
    match (graph.nodes.get(&a), graph.nodes.get(&b)) {
        (Some(na), Some(nb)) => l2_sq(graph.vector(na), graph.vector(nb)),
        _ => f32::INFINITY,
    }
}

/// A `hnsw_index` virtual table instance.
#[repr(C)]
struct HnswTab {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab,
    /// Connection owning this table; valid while the table lives.
    db: *mut ffi::sqlite3,
    /// Schema ("main", "temp", ...) holding the virtual table.
    database: String,
    /// Name of this virtual table; prefix of its shadow tables.
    table: String,
    /// In-memory copy of the graph, dropped on every write.
    ///
    /// Reloading the whole graph from the shadow tables on every KNN query
    /// dominated the query cost (measured ~5 ms per query for 1,000 nodes),
    /// so the parsed graph is kept here and reused until xUpdate invalidates
    /// it. Interior mutability is needed because the vtab methods take `&self`.
    graph_cache: RefCell<Option<Arc<Hnsw>>>,
    /// `PRAGMA data_version` when the cache was filled. SQLite bumps it when
    /// another connection commits, which is the only way this cache can go
    /// stale (our own writes update it in place).
    cache_version: Cell<Option<i64>>,
    /// Legacy fixed-name shadow tables are in use: the rename that would
    /// migrate them was refused (SQLite rejects schema changes during the
    /// prepare that runs xConnect), so they are read and written in place.
    legacy: bool,
}

// SAFETY: the raw connection pointer is only dereferenced from the thread
// SQLite calls into, and SQLite serializes access to a connection, so
// sending the table instance across threads cannot race the connection.
unsafe impl Send for HnswTab {}

impl HnswTab {
    fn new(db: &mut VTabConnection, database_name: &str, table_name: &str) -> Self {
        Self {
            base: ffi::sqlite3_vtab::default(),
            // SAFETY: SQLite owns the connection for the whole virtual table
            // lifetime, and the pointer is only used while it is valid.
            db: unsafe { db.handle() },
            database: database_name.to_owned(),
            table: table_name.to_owned(),
            graph_cache: RefCell::new(None),
            cache_version: Cell::new(None),
            legacy: false,
        }
    }

    /// Fully qualified shadow-table name.
    fn shadow(&self, suffix: &str) -> String {
        if self.legacy {
            let legacy = match suffix {
                NODES_SUFFIX => LEGACY_NODES_TABLE,
                EDGES_SUFFIX => LEGACY_EDGES_TABLE,
                _ => LEGACY_META_TABLE,
            };
            return self.shadow_of(legacy);
        }
        self.shadow_of(&format!("{}_{}", self.table, suffix))
    }

    /// Fully qualified name of an arbitrary shadow table.
    fn shadow_of(&self, name: &str) -> String {
        format!("{}.{}", quote_ident(&self.database), quote_ident(name))
    }

    fn nodes_table(&self) -> String {
        self.shadow(NODES_SUFFIX)
    }

    fn edges_table(&self) -> String {
        self.shadow(EDGES_SUFFIX)
    }

    fn meta_table(&self) -> String {
        self.shadow(META_SUFFIX)
    }

    /// Borrow the owning connection without taking ownership of the handle.
    fn connection(&self) -> Result<Connection> {
        // SAFETY: `db` points at the live connection SQLite passed to
        // xConnect/xCreate; `from_handle` does not close it on drop, so the
        // borrow cannot outlive or close the owning handle.
        unsafe { Connection::from_handle(self.db) }
    }

    /// The graph, loading it from the shadow tables on first use.
    ///
    /// The returned `Arc` keeps the graph alive even if another statement
    /// invalidates the cache while a cursor is still reading it. The cache is
    /// dropped when `PRAGMA data_version` changed, i.e. another connection
    /// committed since it was filled; pending local writes win over that check
    /// because they are not yet in the shadow tables.
    fn cached_graph(&self) -> Result<Arc<Hnsw>> {
        let conn = self.connection()?;
        let version = data_version(&conn)?;
        let cached = self.graph_cache.borrow().as_ref().map(Arc::clone);
        if let Some(graph) = cached {
            let has_pending = !graph.dirty.is_empty() || !graph.removed.is_empty();
            if self.cache_version.get() == Some(version) || has_pending {
                return Ok(graph);
            }
            self.invalidate_graph();
        }
        let graph = Arc::new(self.load_graph(&conn)?);
        *self.graph_cache.borrow_mut() = Some(Arc::clone(&graph));
        self.cache_version.set(Some(version));
        Ok(graph)
    }

    /// Drop the cached graph after any write to the shadow tables.
    fn invalidate_graph(&self) {
        self.graph_cache.borrow_mut().take();
        self.cache_version.set(None);
    }

    /// Graph to mutate for a write.
    ///
    /// Reuses the cached copy when this is its only owner (no cursor holds a
    /// reference), so a run of inserts pays the shadow-table reload once, not
    /// once per row. When a cursor still owns a clone, the cache is dropped
    /// and the graph is reloaded (correct, just slower).
    fn graph_for_write(&self, conn: &Connection) -> Result<Hnsw> {
        let cached = self.graph_cache.borrow_mut().take();
        if let Some(arc) = cached {
            match Arc::try_unwrap(arc) {
                Ok(graph) => return Ok(graph),
                Err(arc) => {
                    // A cursor owns a clone. The dirty edge set and the queued
                    // removals live only in this Arc, so write them before the
                    // reload would otherwise lose them.
                    if let Err(err) = self.write_dirty(conn, &arc, &arc.dirty) {
                        *self.graph_cache.borrow_mut() = Some(arc);
                        return Err(err);
                    }
                    if !arc.removed.is_empty() {
                        if let Err(err) = self.delete_edges_of(conn, &arc.removed) {
                            *self.graph_cache.borrow_mut() = Some(arc);
                            return Err(err);
                        }
                    }
                    let mut graph = self.load_graph(conn)?;
                    // The reloaded graph still has the reverse links; prune
                    // them so they cannot come back with a reused id.
                    graph.prune_removed(&arc.removed);
                    return Ok(graph);
                }
            }
        }
        self.load_graph(conn)
    }

    /// Puts the graph back in the cache after a successful flush.
    fn cache_graph(&self, graph: Hnsw) {
        // Read the version before publishing the cache: if another connection
        // commits in between, the stale version makes the next read reload.
        let version = self
            .connection()
            .ok()
            .and_then(|conn| data_version(&conn).ok());
        *self.graph_cache.borrow_mut() = Some(Arc::new(graph));
        if let Some(version) = version {
            self.cache_version.set(Some(version));
        }
    }

    /// Shared body of xCreate and xConnect.
    ///
    /// Shadow tables are created with `IF NOT EXISTS` so connecting to an
    /// existing table is a no-op, while the first `CREATE VIRTUAL TABLE`
    /// initializes the storage. The names are prefixed with the virtual table
    /// name, so several `hnsw_index` tables can coexist in one database.
    fn connect_create(
        db: &mut VTabConnection,
        database_name: &str,
        table_name: &str,
    ) -> Result<(Cow<'static, CStr>, Self)> {
        let mut vtab = Self::new(db, database_name, table_name);
        let conn = vtab.connection()?;
        vtab.legacy = vtab.migrate_legacy(&conn)?;
        conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {} (vec_id INTEGER PRIMARY KEY, embedding BLOB, level INTEGER);
             CREATE TABLE IF NOT EXISTS {} (src INTEGER, level INTEGER, dst INTEGER, PRIMARY KEY (src, level, dst));
             CREATE TABLE IF NOT EXISTS {} (key TEXT PRIMARY KEY, value TEXT);",
            vtab.nodes_table(),
            vtab.edges_table(),
            vtab.meta_table()
        ))?;
        Ok((Cow::Borrowed(SCHEMA), vtab))
    }

    /// Renames the legacy fixed-name shadow tables to this table's names.
    ///
    /// Older versions shared `hnsw_nodes`/`hnsw_edges`/`hnsw_meta` between
    /// every `hnsw_index` instance, so at most one index can have legacy
    /// storage. The rename runs only when that storage exists, this table has
    /// none yet, and there is at most one `hnsw_index` table in the schema.
    ///
    /// Returns whether the legacy tables must be used in place: SQLite
    /// rejects schema changes while a statement is being prepared (which is
    /// when xConnect runs) on some versions, so the rename can fail. Keeping
    /// the old names in that case is transparent to every read and write.
    fn migrate_legacy(&self, conn: &Connection) -> Result<bool> {
        let exists = |name: &str| -> Result<bool> {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [name],
                |row| row.get(0),
            )
        };
        if !exists(LEGACY_NODES_TABLE)? {
            return Ok(false);
        }
        if exists(&format!("{}_{}", self.table, NODES_SUFFIX))? {
            return Ok(false);
        }
        let indexes: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
               AND sql LIKE '%USING hnsw_index%'",
            [],
            |row| row.get(0),
        )?;
        if indexes > 1 {
            return Ok(false);
        }
        for (legacy, suffix) in [
            (LEGACY_NODES_TABLE, NODES_SUFFIX),
            (LEGACY_EDGES_TABLE, EDGES_SUFFIX),
            (LEGACY_META_TABLE, META_SUFFIX),
        ] {
            if exists(legacy)? {
                let rename = conn.execute_batch(&format!(
                    "ALTER TABLE {} RENAME TO {};",
                    self.shadow_of(legacy),
                    quote_ident(&format!("{}_{}", self.table, suffix))
                ));
                if rename.is_err() {
                    // Cannot rename now: use the legacy names as they are.
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Materialize the whole graph from the shadow tables.
    fn load_graph(&self, conn: &Connection) -> Result<Hnsw> {
        let mut graph = Hnsw::new();
        {
            let mut stmt =
                conn.prepare(&format!("SELECT key, value FROM {}", self.meta_table()))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                let value: String = row.get(1)?;
                if key == META_DIM {
                    graph.dim = value.parse::<usize>().unwrap_or(0);
                }
            }
        }
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT vec_id, embedding, level FROM {} ORDER BY vec_id",
                self.nodes_table()
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let blob: Option<Vec<u8>> = row.get(1)?;
                let level: i64 = row.get(2)?;
                let embedding = blob.as_deref().and_then(blob_to_f32).unwrap_or_default();
                graph.load_node(id, embedding, usize::try_from(level.max(0)).unwrap_or(0));
            }
        }
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT src, level, dst FROM {} ORDER BY src, level, dst",
                self.edges_table()
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let src: i64 = row.get(0)?;
                let level: i64 = row.get(1)?;
                let dst: i64 = row.get(2)?;
                graph.load_edge(src, usize::try_from(level.max(0)).unwrap_or(0), dst);
            }
        }
        graph.refresh_entry();
        if graph.dim == 0 {
            let derived = graph
                .nodes
                .values()
                .map(|node| node.vector_len)
                .find(|&dim| dim > 0)
                .unwrap_or(0);
            graph.dim = derived;
        }
        Ok(graph)
    }

    /// Write one node row, deletions and the metadata immediately.
    ///
    /// Adjacency lists are not written here: they are deferred to `xSync`
    /// (see [`Self::flush_dirty_edges`]) so a batch of inserts pays one diff
    /// per touched level instead of one per row. Node rows stay immediate, so
    /// a node is always visible once its statement commits, whatever happens
    /// to the edge flush.
    fn flush(
        &self,
        conn: &Connection,
        graph: &Hnsw,
        inserted: Option<i64>,
        removed: &[i64],
    ) -> Result<()> {
        for &id in removed {
            conn.execute(
                &format!(
                    "DELETE FROM {} WHERE src = ?1 OR dst = ?1",
                    self.edges_table()
                ),
                [id],
            )?;
            conn.execute(
                &format!("DELETE FROM {} WHERE vec_id = ?1", self.nodes_table()),
                [id],
            )?;
        }
        if let Some(id) = inserted {
            let node = graph.nodes.get(&id).ok_or_else(|| {
                Error::ModuleError(format!("hnsw_index: inserted node {id} is missing"))
            })?;
            let embedding = f32_to_blob(graph.vector(node));
            let level = node.level as i64;
            conn.execute(
                &format!(
                    "INSERT INTO {} (vec_id, embedding, level) VALUES (?1, ?2, ?3)",
                    self.nodes_table()
                ),
                params![id, embedding, level],
            )?;
        }
        // Metadata deferral was measured at 1.11x A/B [1.05, 1.22]: below the
        // 1.3x bar, so the three rows are still written with each statement.
        self.write_meta(conn, graph)
    }

    /// Rewrite the given adjacency lists, comparing with what is stored so
    /// only real additions/removals cost a statement.
    ///
    /// Batching the reads and writes into multi-row statements was measured
    /// at 0.997x A/B (no gain), so the per-level statements are kept.
    fn write_dirty(&self, conn: &Connection, graph: &Hnsw, dirty: &LevelSet) -> Result<()> {
        if dirty.is_empty() {
            return Ok(());
        }
        // Deleting and re-inserting a whole adjacency list costs O(M) SQL
        // statements per dirty level; comparing with what is stored costs one
        // SELECT and then only the real diffs (usually one or two).
        let mut select_edges = conn.prepare(&format!(
            "SELECT dst FROM {} WHERE src = ?1 AND level = ?2",
            self.edges_table()
        ))?;
        let mut delete_edge = conn.prepare(&format!(
            "DELETE FROM {} WHERE src = ?1 AND level = ?2 AND dst = ?3",
            self.edges_table()
        ))?;
        let mut insert_edge = conn.prepare(&format!(
            "INSERT OR IGNORE INTO {} (src, level, dst) VALUES (?1, ?2, ?3)",
            self.edges_table()
        ))?;
        for &(src, level) in dirty {
            let level = level as i64;
            let links: Vec<i64> = graph
                .nodes
                .get(&src)
                .and_then(|node| node.links.get(level as usize))
                .cloned()
                .unwrap_or_default();
            let stored: Vec<i64> = select_edges
                .query_map(params![src, level], |row| row.get(0))?
                .collect::<Result<_>>()?;
            for &dst in &stored {
                if !links.contains(&dst) {
                    delete_edge.execute(params![src, level, dst])?;
                }
            }
            for dst in links {
                if !stored.contains(&dst) {
                    insert_edge.execute(params![src, level, dst])?;
                }
            }
        }
        Ok(())
    }

    /// Flush the deferred adjacency rewrites and removed-node cleanup; called
    /// from `xSync`, the hook where SQLite explicitly allows a vtab to write
    /// its shadow tables.
    ///
    /// Never drops changes silently: when a cursor still owns the cached graph
    /// the edges are written from that shared view and the work is kept for
    /// the next flush (rewriting is idempotent because of the stored diff).
    fn flush_pending(&self) -> Result<()> {
        let has_work = self
            .graph_cache
            .borrow()
            .as_ref()
            .is_some_and(|graph| !graph.dirty.is_empty() || !graph.removed.is_empty());
        if !has_work {
            return Ok(());
        }
        let conn = self.connection()?;
        let taken = self.graph_cache.borrow_mut().take();
        if let Some(cached) = taken {
            match Arc::try_unwrap(cached) {
                Ok(mut graph) => {
                    let removed = std::mem::take(&mut graph.removed);
                    let old_dirty = graph.take_dirty();
                    let result = (|| {
                        self.delete_edges_of(&conn, &removed)?;
                        graph.prune_removed(&removed);
                        // Everything taken above plus the levels pruned just
                        // now must be written: taking the set twice used to
                        // leave the first batch unwritten.
                        let mut dirty = old_dirty.clone();
                        dirty.extend(graph.take_dirty());
                        self.write_dirty(&conn, &graph, &dirty)
                    })();
                    if let Err(err) = result {
                        // Put the changes and the graph back so nothing is
                        // lost if the statement fails; every level is marked
                        // dirty so a later flush rewrites the pruned lists too.
                        graph.removed = removed;
                        graph.dirty = old_dirty;
                        graph.mark_all_dirty();
                        self.cache_graph(graph);
                        return Err(err);
                    }
                    self.write_meta(&conn, &graph)?;
                    self.cache_graph(graph);
                }
                Err(arc) => {
                    // Shared with a cursor: row deletions are idempotent and
                    // safe, but pruning needs exclusive access, so it waits.
                    if !arc.removed.is_empty() {
                        self.delete_edges_of(&conn, &arc.removed)?;
                    }
                    if let Err(err) = self.write_dirty(&conn, &arc, &arc.dirty) {
                        *self.graph_cache.borrow_mut() = Some(arc);
                        return Err(err);
                    }
                    self.write_meta(&conn, &arc)?;
                    *self.graph_cache.borrow_mut() = Some(arc);
                }
            }
        }
        Ok(())
    }

    /// Delete every edge row that touches one of the removed ids.
    ///
    /// Chunked so the number of SQL variables stays bounded; one scan per
    /// chunk instead of one scan per removed id.
    fn delete_edges_of(&self, conn: &Connection, removed: &[i64]) -> Result<()> {
        const CHUNK: usize = 400;
        for chunk in removed.chunks(CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "DELETE FROM {} WHERE src IN ({placeholders}) OR dst IN ({placeholders})",
                self.edges_table()
            );
            let mut stmt = conn.prepare(&sql)?;
            let ids = chunk.iter().copied();
            stmt.execute(rusqlite::params_from_iter(ids.clone().chain(ids)))?;
        }
        Ok(())
    }

    /// Persist `dim`, `entry` and `max_level` as text rows in `hnsw_meta`.
    fn write_meta(&self, conn: &Connection, graph: &Hnsw) -> Result<()> {
        let dim = graph.dim.to_string();
        let entry = graph.entry.map(|id| id.to_string()).unwrap_or_default();
        let max_level = graph.max_level.to_string();
        let mut stmt = conn.prepare(&format!(
            "INSERT OR REPLACE INTO {} (key, value) VALUES (?1, ?2)",
            self.meta_table()
        ))?;
        stmt.execute(params![META_DIM, dim])?;
        stmt.execute(params![META_ENTRY, entry])?;
        stmt.execute(params![META_MAX_LEVEL, max_level])?;
        Ok(())
    }
}

// SAFETY: `HnswTab` is `#[repr(C)]` with `sqlite3_vtab` as its first field,
// and every required VTab method is implemented.
unsafe impl VTab for HnswTab {
    type Aux = ();
    type Cursor<'a> = HnswCursor;

    fn connect(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        database_name: &str,
        table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        Self::connect_create(db, database_name, table_name)
    }

    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        // The first usable MATCH on the embedding column selects the KNN
        // plan; its right-hand side becomes xFilter argument 1.
        let mut match_constraint: Option<usize> = None;
        for (position, constraint) in info.constraints().enumerate() {
            if constraint.column() == EMBEDDING_COLUMN
                && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_MATCH
                && constraint.is_usable()
            {
                match_constraint = Some(position);
                break;
            }
        }
        match match_constraint {
            Some(position) => {
                {
                    let mut usage = info.constraint_usage(position);
                    usage.set_argv_index(1);
                    // The cursor applies the MATCH; SQLite must not retest it.
                    usage.set_omit(true);
                }
                // Hits leave the cursor sorted by ascending distance, so an
                // `ORDER BY distance` can be satisfied without a sort step.
                let order_by_distance = {
                    let mut order_bys = info.order_bys();
                    match (order_bys.next(), order_bys.next()) {
                        (Some(term), None) => {
                            term.column() == DISTANCE_COLUMN && !term.is_order_by_desc()
                        }
                        _ => false,
                    }
                };
                if order_by_distance {
                    info.set_order_by_consumed(true);
                }
                info.set_estimated_cost(EF_SEARCH as f64);
                info.set_estimated_rows(EF_SEARCH as i64);
                info.set_idx_num(PLAN_KNN);
                Ok(true)
            }
            None => {
                // `ORDER BY vec_id [DESC]` matches the natural (or reversed)
                // key order of every plan below, so SQLite can skip its sort.
                let descending = {
                    let mut order_bys = info.order_bys();
                    match (order_bys.next(), order_bys.next()) {
                        (Some(term), None) if term.column() == VEC_ID_COLUMN => {
                            Some(term.is_order_by_desc())
                        }
                        _ => None,
                    }
                };
                let descending = match descending {
                    Some(descending) => {
                        info.set_order_by_consumed(true);
                        descending
                    }
                    None => false,
                };
                // A vec_id equality is a primary-key lookup: serve exactly
                // that row instead of materializing the whole table (which
                // made `DELETE ... WHERE vec_id = ?` O(n) per row).
                for (position, constraint) in info.constraints().enumerate() {
                    if constraint.column() == VEC_ID_COLUMN
                        && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ
                        && constraint.is_usable()
                    {
                        let mut usage = info.constraint_usage(position);
                        usage.set_argv_index(1);
                        usage.set_omit(true);
                        info.set_estimated_cost(1.0);
                        info.set_estimated_rows(1);
                        info.set_idx_num(PLAN_SEEK);
                        return Ok(true);
                    }
                }
                // A vec_id range (`>`, `>=`, `<`, `<=`, BETWEEN gives two of
                // them) is served by an index scan over the primary key
                // instead of materializing the whole table.
                let mut ranges: Vec<(u8, usize)> = Vec::new();
                for (position, constraint) in info.constraints().enumerate() {
                    if constraint.column() != VEC_ID_COLUMN || !constraint.is_usable() {
                        continue;
                    }
                    let code = match constraint.operator() {
                        IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GT => 1,
                        IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_GE => 2,
                        IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LT => 3,
                        IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LE => 4,
                        _ => continue,
                    };
                    if ranges.len() == 2 {
                        break;
                    }
                    ranges.push((code, position));
                }
                if !ranges.is_empty() {
                    let mut codes = Vec::with_capacity(ranges.len() + 1);
                    for (index, (code, position)) in ranges.iter().enumerate() {
                        let mut usage = info.constraint_usage(*position);
                        usage.set_argv_index(index as c_int + 1);
                        usage.set_omit(true);
                        codes.push(code.to_string());
                    }
                    if descending {
                        // Code 5: the range is also ordered descending.
                        codes.push("5".to_owned());
                    }
                    info.set_idx_str(&codes.join(","))?;
                    info.set_estimated_cost(100.0);
                    info.set_estimated_rows(100);
                    info.set_idx_num(PLAN_RANGE);
                    return Ok(true);
                }
                // Full scan: no constraint is consumed. SQLite still applies
                // the WHERE clause to the rows the cursor returns.
                if descending {
                    // Code 5: return the scan in descending key order.
                    info.set_idx_str("5")?;
                }
                // A LIMIT is consumed so only that many rows are read.
                for (position, constraint) in info.constraints().enumerate() {
                    if constraint.is_usable()
                        && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_LIMIT
                    {
                        let mut usage = info.constraint_usage(position);
                        usage.set_argv_index(1);
                        usage.set_omit(true);
                        info.set_estimated_cost(100.0);
                        info.set_estimated_rows(100);
                        info.set_idx_num(PLAN_LIMIT);
                        return Ok(true);
                    }
                }
                info.set_estimated_cost(1_000.0);
                info.set_estimated_rows(1_000);
                info.set_idx_num(PLAN_FULL_SCAN);
                Ok(true)
            }
        }
    }

    fn open(&self) -> Result<Self::Cursor<'_>> {
        Ok(HnswCursor {
            base: ffi::sqlite3_vtab_cursor::default(),
            rows: Vec::new(),
            position: 0,
            scan: None,
        })
    }
}

impl CreateVTab for HnswTab {
    // Default (non-eponymous): CREATE VIRTUAL TABLE is required.
    const KIND: VTabKind = VTabKind::Default;

    fn create(
        db: &mut VTabConnection,
        _aux: Option<&()>,
        _module_name: &str,
        database_name: &str,
        table_name: &str,
        _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        Self::connect_create(db, database_name, table_name)
    }

    fn destroy(&self) -> Result<()> {
        clear_ef_search(self.db);
        let conn = self.connection()?;
        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS {};
             DROP TABLE IF EXISTS {};
             DROP TABLE IF EXISTS {};",
            self.edges_table(),
            self.nodes_table(),
            self.meta_table()
        ))?;
        Ok(())
    }
}

impl TransactionVTab for HnswTab {
    fn begin(&mut self) -> Result<()> {
        TX_BEGIN.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        TX_SYNC.fetch_add(1, AtomicOrdering::Relaxed);
        // SQLite allows a virtual table to write its shadow tables here (and
        // not in xCommit), so the deferred adjacency rewrites and removed-node
        // cleanup land in xSync.
        self.flush_pending()
    }

    fn commit(&mut self) -> Result<()> {
        TX_COMMIT.fetch_add(1, AtomicOrdering::Relaxed);
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        TX_ROLLBACK.fetch_add(1, AtomicOrdering::Relaxed);
        self.invalidate_graph();
        Ok(())
    }
}

impl UpdateVTab for HnswTab {
    fn delete(&mut self, arg: ValueRef<'_>) -> Result<()> {
        // xUpdate for DELETE passes the old rowid as the only argument.
        // Applications may bind it as REAL (Node binds every JS number that
        // way), so any integral numeric value is accepted.
        let vec_id = int_like_ref(arg).ok_or_else(|| {
            Error::ModuleError("hnsw_index: delete needs an integer vec_id".to_owned())
        })?;
        let conn = self.connection()?;
        let mut graph = self.graph_for_write(&conn)?;
        let result = (|| -> Result<()> {
            if graph.remove(vec_id) {
                // The node row goes immediately so reads see the deletion; the
                // edge cleanup (O(nodes)) and the metadata write are batched
                // into xSync.
                graph.removed.push(vec_id);
                conn.execute(
                    &format!("DELETE FROM {} WHERE vec_id = ?1", self.nodes_table()),
                    [vec_id],
                )?;
            }
            Ok(())
        })();
        // Cache before reporting an error: dropping it would lose the edges
        // and removals still pending for xSync (F1 in the audit).
        self.cache_graph(graph);
        result
    }

    fn insert(&mut self, args: &Inserts<'_>) -> Result<i64> {
        // argv layout: [0] old rowid (NULL), [1] new rowid, [2] vec_id,
        // [3] embedding, [4] dim (derived, ignored), [5] distance (derived,
        // ignored).
        if args.len() < 6 {
            return Err(Error::ModuleError(
                "hnsw_index: malformed insert arguments".to_owned(),
            ));
        }
        // Applications may bind ids as REAL (Node does for every number), so
        // integral numerics are accepted like SQLite's INTEGER affinity.
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_id: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        let embedding: Option<Vec<u8>> = args.get(3)?;
        let bytes = embedding
            .ok_or_else(|| Error::ModuleError("hnsw_index: embedding is required".to_owned()))?;
        let vector = parse_embedding(&bytes)?;
        let conn = self.connection()?;
        let vec_id = match column_id.or(requested_rowid) {
            Some(id) => id,
            None => conn.query_row(
                &format!(
                    "SELECT COALESCE(MAX(vec_id), 0) + 1 FROM {}",
                    self.nodes_table()
                ),
                [],
                |row| row.get(0),
            )?,
        };
        // Reuse the cached graph when possible: a run of inserts then pays the
        // shadow-table reload once instead of once per row.
        let mut graph = self.graph_for_write(&conn)?;
        let result = (|| -> Result<i64> {
            // A delete of the same id earlier in this transaction must not
            // prune the fresh edges at xSync; cancel the queued removal, prune
            // the old reverse links now (the id exists again) and drop the
            // stale edge rows.
            if graph.removed.contains(&vec_id) {
                graph.removed.retain(|&id| id != vec_id);
                graph.prune_removed(&[vec_id]);
                conn.execute(
                    &format!(
                        "DELETE FROM {} WHERE src = ?1 OR dst = ?1",
                        self.edges_table()
                    ),
                    [vec_id],
                )?;
            }
            graph.insert(vec_id, vector).map_err(Error::ModuleError)?;
            self.flush(&conn, &graph, Some(vec_id), &[])?;
            // Deferring the edge writes to xSync was measured in one binary
            // (immediate vs deferred, 9 alternating rounds): 2.38x [2.23, 2.42]
            // faster inserts.
            Ok(vec_id)
        })();
        // Cache before reporting an error so pending work is not lost.
        self.cache_graph(graph);
        result
    }

    fn update(&mut self, args: &Updates<'_>) -> Result<()> {
        // argv layout: [0] old rowid, [1] new rowid, [2] vec_id,
        // [3] embedding, [4] dim (derived, ignored), [5] distance (derived,
        // ignored).
        if args.len() < 6 {
            return Err(Error::ModuleError(
                "hnsw_index: malformed update arguments".to_owned(),
            ));
        }
        let old_id: i64 = args
            .get::<Option<Value>>(0)?
            .and_then(int_like)
            .ok_or_else(|| {
                Error::ModuleError("hnsw_index: vec_id must be an integer".to_owned())
            })?;
        let requested_rowid: Option<i64> = args.get::<Option<Value>>(1)?.and_then(int_like);
        let column_id: Option<i64> = args.get::<Option<Value>>(2)?.and_then(int_like);
        let new_id = column_id.or(requested_rowid).unwrap_or(old_id);
        let embedding_unchanged = args.no_change(3);
        if new_id == old_id && embedding_unchanged {
            return Ok(());
        }
        let conn = self.connection()?;
        let embedding: Option<Vec<u8>> = if embedding_unchanged {
            conn.query_row(
                &format!(
                    "SELECT embedding FROM {} WHERE vec_id = ?1",
                    self.nodes_table()
                ),
                [old_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            args.get(3)?
        };
        let mut graph = self.graph_for_write(&conn)?;
        let result = (|| -> Result<()> {
            let removed = graph.remove(old_id);
            if removed {
                // Neighbour pruning for the old id is batched into xSync.
                graph.removed.push(old_id);
            }
            match embedding {
                Some(bytes) => {
                    let vector = parse_embedding(&bytes)?;
                    // Same-id update: cancel the queued removal of the old row
                    // so xSync does not prune the new edges, and prune the old
                    // reverse links now.
                    if graph.removed.contains(&new_id) {
                        graph.removed.retain(|&id| id != new_id);
                        graph.prune_removed(&[new_id]);
                        conn.execute(
                            &format!(
                                "DELETE FROM {} WHERE src = ?1 OR dst = ?1",
                                self.edges_table()
                            ),
                            [new_id],
                        )?;
                        // The row is rewritten below; drop the old one so the
                        // insert does not hit the primary key.
                        conn.execute(
                            &format!("DELETE FROM {} WHERE vec_id = ?1", self.nodes_table()),
                            [new_id],
                        )?;
                    }
                    graph.insert(new_id, vector).map_err(Error::ModuleError)?;
                    // A same-id update must not delete the row it just wrote.
                    let removed_ids: Vec<i64> = if removed && new_id != old_id {
                        vec![old_id]
                    } else {
                        Vec::new()
                    };
                    self.flush(&conn, &graph, Some(new_id), &removed_ids)?;
                }
                None => {
                    // An explicit NULL embedding used to delete the row
                    // silently; it is a type error instead (audit F14).
                    return Err(Error::ModuleError(
                        "hnsw_index: embedding must not be NULL".to_owned(),
                    ));
                }
            }
            Ok(())
        })();
        // Cache before reporting an error so pending work is not lost.
        self.cache_graph(graph);
        result
    }
}

/// One materialized row of a `hnsw_index` scan.
struct CursorRow {
    /// `vec_id`, also the rowid.
    id: i64,
    /// Raw embedding blob, exactly as stored.
    embedding: Option<Vec<u8>>,
    /// L2 distance for KNN hits; `None` on a full scan.
    distance: Option<f64>,
}

/// Cursor over either a chunked full scan of `hnsw_nodes` or the KNN hits of
/// one MATCH query.
///
/// Rows are copied into memory per chunk, so no shadow statement stays open
/// while SQLite runs xUpdate for the same statement, and a LIMIT can stop the
/// scan without the cursor having read the whole table first.
#[repr(C)]
struct HnswCursor {
    /// Base class. Must be first.
    base: ffi::sqlite3_vtab_cursor,
    /// Materialized result rows (one chunk during a full scan).
    rows: Vec<CursorRow>,
    /// Current row index.
    position: usize,
    /// Set while a chunked full scan is in progress.
    scan: Option<ScanState>,
}

/// Rows fetched per shadow-table statement during a full scan.
///
/// Measured at n=16000: 256 keeps `count(*)` at the old cost (4,602 us vs
/// 4,505 us) while `... limit 10` drops from 2,347 us to 81 us. Smaller
/// chunks make LIMIT faster but add per-chunk prepare cost; larger ones do
/// the opposite.
const SCAN_CHUNK: usize = 256;

/// Position of a chunked full scan.
struct ScanState {
    /// Last key handed out; the next chunk starts strictly after it (before
    /// it when descending).
    last: Option<i64>,
    /// Key bounds when the scan started, read in one statement. Both sides are
    /// pinned so a scan cannot loop on its own writes in either direction
    /// (descing scans walk towards smaller keys).
    lower: Option<i64>,
    upper: Option<i64>,
    descending: bool,
    /// Rows still allowed by the consumed LIMIT.
    remaining: usize,
    /// Size of the chunks (smaller than `SCAN_CHUNK` for a small LIMIT).
    chunk: usize,
    exhausted: bool,
}

impl HnswCursor {
    fn vtab(&self) -> Option<&HnswTab> {
        // SAFETY: SQLite sets `pVtab` to the table instance that created
        // this cursor and keeps that table alive for the cursor's lifetime,
        // so the cast back to `HnswTab` is valid while `self` is borrowed.
        unsafe { (self.base.pVtab as *const HnswTab).as_ref() }
    }

    /// One chunk of the full scan, ordered by `vec_id`.
    ///
    /// Starts strictly after `after` (before it when descending) and stays
    /// inside `[lower, upper]`, the bounds captured when the scan started, so
    /// the scan is a stable snapshot even while the same statement inserts or
    /// deletes rows.
    fn scan_chunk(
        &self,
        after: Option<i64>,
        lower: Option<i64>,
        upper: Option<i64>,
        descending: bool,
        limit: usize,
    ) -> Result<Vec<CursorRow>> {
        let mut rows = Vec::new();
        let Some(vtab) = self.vtab() else {
            return Ok(rows);
        };
        let conn = vtab.connection()?;
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<Value> = Vec::new();
        if let Some(upper) = upper {
            binds.push(Value::Integer(upper));
            clauses.push(format!("vec_id <= ?{}", binds.len()));
        }
        if let Some(lower) = lower {
            binds.push(Value::Integer(lower));
            clauses.push(format!("vec_id >= ?{}", binds.len()));
        }
        if let Some(after) = after {
            binds.push(Value::Integer(after));
            let op = if descending { "<" } else { ">" };
            clauses.push(format!("vec_id {op} ?{}", binds.len()));
        }
        let where_clause = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {} ", clauses.join(" AND "))
        };
        let direction = if descending { "DESC" } else { "ASC" };
        let mut stmt = conn.prepare(&format!(
            "SELECT vec_id, embedding FROM {} {}ORDER BY vec_id {direction} LIMIT {limit}",
            vtab.nodes_table(),
            where_clause
        ))?;
        let mut query = stmt.query(rusqlite::params_from_iter(binds))?;
        while let Some(row) = query.next()? {
            rows.push(CursorRow {
                id: row.get(0)?,
                embedding: row.get(1)?,
                distance: None,
            });
        }
        Ok(rows)
    }

    /// One row by primary key; only that row is read from the shadow table.
    fn seek_rows(&self, args: &Filters<'_>) -> Result<Vec<CursorRow>> {
        let Some(vtab) = self.vtab() else {
            return Ok(Vec::new());
        };
        let raw = args.iter().next().ok_or_else(|| {
            Error::ModuleError("hnsw_index: vec_id lookup argument is missing".to_owned())
        })?;
        // Bind the value as given so SQLite applies its own affinity and NULL
        // rules to the comparison.
        let id = value_ref_to_value(raw);
        let conn = vtab.connection()?;
        let row = conn
            .query_row(
                &format!(
                    "SELECT vec_id, embedding FROM {} WHERE vec_id = ?1",
                    vtab.nodes_table()
                ),
                [id],
                |row| {
                    Ok(CursorRow {
                        id: row.get(0)?,
                        embedding: row.get(1)?,
                        distance: None,
                    })
                },
            )
            .optional()?;
        Ok(row.into_iter().collect())
    }

    /// Rows matching the `vec_id` range recorded in `idxStr` (codes: 1 `>`,
    /// 2 `>=`, 3 `<`, 4 `<=`, in argv order), read through the primary key.
    fn range_rows(&self, idx_str: Option<&CStr>, args: &Filters<'_>) -> Result<Vec<CursorRow>> {
        let Some(vtab) = self.vtab() else {
            return Ok(Vec::new());
        };
        let spec = idx_str.map(|s| s.to_string_lossy()).unwrap_or_default();
        // A mismatch between the planned operators and the argv values would
        // silently return rows that do not satisfy every omitted constraint.
        let expected = spec
            .split(',')
            .filter(|code| matches!(code.parse::<u8>(), Ok(1..=4)))
            .count();
        if expected != args.iter().count() {
            return Err(Error::ModuleError(
                "hnsw_index: range plan argument mismatch".to_owned(),
            ));
        }
        let mut clauses: Vec<String> = Vec::new();
        let mut bounds: Vec<rusqlite::types::Value> = Vec::new();
        let mut descending = false;
        let mut args_iter = args.iter();
        for code in spec.split(',') {
            let code: u8 = code
                .parse()
                .map_err(|_| Error::ModuleError("hnsw_index: bad range plan".to_owned()))?;
            if code == 5 {
                descending = true;
                continue;
            }
            let Some(raw) = args_iter.next() else { break };
            let op = match code {
                1 => ">",
                2 => ">=",
                3 => "<",
                4 => "<=",
                _ => {
                    return Err(Error::ModuleError(
                        "hnsw_index: bad range operator".to_owned(),
                    ))
                }
            };
            // Bind the value as SQLite gave it to us (INTEGER/REAL/TEXT/NULL):
            // the comparison then follows SQLite's own affinity and NULL
            // rules instead of re-implementing them.
            bounds.push(value_ref_to_value(raw));
            clauses.push(format!("vec_id {op} ?{}", bounds.len()));
        }
        if clauses.is_empty() {
            return Ok(Vec::new());
        }
        let direction = if descending { "DESC" } else { "ASC" };
        let conn = vtab.connection()?;
        let sql = format!(
            "SELECT vec_id, embedding FROM {} WHERE {} ORDER BY vec_id {}",
            vtab.nodes_table(),
            clauses.join(" AND "),
            direction
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut query = stmt.query(rusqlite::params_from_iter(bounds))?;
        let mut rows = Vec::new();
        while let Some(row) = query.next()? {
            rows.push(CursorRow {
                id: row.get(0)?,
                embedding: row.get(1)?,
                distance: None,
            });
        }
        Ok(rows)
    }

    /// Run one KNN query: parse the MATCH argument, load the graph and keep
    /// the bounded beam-search hits. `distance` is the square root of the
    /// internal squared L2 distance.
    fn knn_rows(&self, args: &Filters<'_>) -> Result<Vec<CursorRow>> {
        let Some(vtab) = self.vtab() else {
            return Ok(Vec::new());
        };
        let raw = args.iter().next().ok_or_else(|| {
            Error::ModuleError("hnsw_index: MATCH query argument is missing".to_owned())
        })?;
        let query = parse_query_vector(raw)?;
        let graph = vtab.cached_graph()?;
        if graph.entry.is_none() {
            return Ok(Vec::new());
        }
        if graph.dim != 0 && query.len() != graph.dim {
            return Err(Error::ModuleError(format!(
                "hnsw_index: query dimension {} does not match index dimension {}",
                query.len(),
                graph.dim
            )));
        }
        let hits = graph.search_ef(&query, ef_search(vtab.db));
        let mut rows = Vec::with_capacity(hits.len());
        for hit in hits {
            let embedding = graph
                .nodes
                .get(&hit.id)
                .map(|node| f32_to_blob(graph.vector(node)));
            rows.push(CursorRow {
                id: hit.id,
                embedding,
                // l2_sq sums squares, so the value is already non-negative;
                // max() keeps sqrt total if the scoring ever changes.
                distance: Some(f64::from(hit.dist.max(0.0).sqrt())),
            });
        }
        Ok(rows)
    }
}

// SAFETY: `HnswCursor` is `#[repr(C)]` with `sqlite3_vtab_cursor` as its
// first field, and every required VTabCursor method is implemented.
unsafe impl VTabCursor for HnswCursor {
    fn filter(&mut self, idx_num: c_int, idx_str: Option<&CStr>, args: &Filters<'_>) -> Result<()> {
        self.scan = None;
        let rows = match idx_num {
            PLAN_KNN => self.knn_rows(args)?,
            PLAN_SEEK => self.seek_rows(args)?,
            PLAN_RANGE => self.range_rows(idx_str, args)?,
            _ => {
                let descending = idx_str.is_some_and(|s| s.to_string_lossy() == "5");
                if idx_num != PLAN_LIMIT {
                    // Plain full scan: one statement, as before. Chunking it
                    // was measured slower (per-chunk prepare dominates).
                    let mut rows =
                        self.scan_chunk(None, None, None, descending, i64::MAX as usize)?;
                    if descending {
                        rows.reverse();
                    }
                    rows
                } else {
                    let limit = args
                        .iter()
                        .next()
                        .and_then(|value| value.as_i64().ok())
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(SCAN_CHUNK);
                    let (lower, upper): (Option<i64>, Option<i64>) = match self.vtab() {
                        Some(vtab) => {
                            let conn = vtab.connection()?;
                            // One statement, so both bounds describe the same
                            // view. Scalar subqueries keep both ends on the
                            // primary-key index; `MIN(x), MAX(x)` in one select
                            // is a full scan.
                            conn.query_row(
                                &format!(
                                    "SELECT (SELECT MIN(vec_id) FROM {}), (SELECT MAX(vec_id) FROM {})",
                                    vtab.nodes_table(),
                                    vtab.nodes_table()
                                ),
                                [],
                                |row| Ok((row.get(0)?, row.get(1)?)),
                            )?
                        }
                        None => (None, None),
                    };
                    let chunk = limit.min(SCAN_CHUNK);
                    let rows = self.scan_chunk(None, lower, upper, descending, chunk)?;
                    let exhausted = rows.len() < chunk;
                    self.scan = Some(ScanState {
                        last: rows.last().map(|row| row.id),
                        lower,
                        upper,
                        descending,
                        remaining: limit.saturating_sub(rows.len()),
                        chunk,
                        exhausted,
                    });
                    rows
                }
            }
        };
        self.rows = rows;
        self.position = 0;
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.position += 1;
        if self.position < self.rows.len() {
            return Ok(());
        }
        // Fetch the following chunk only when needed, so LIMIT stops the scan.
        let (last, lower, upper, descending, chunk) = match self.scan.as_ref() {
            Some(state)
                if !state.exhausted && state.remaining > 0 && self.rows.len() == state.chunk =>
            {
                let chunk = state.chunk.min(state.remaining);
                (
                    state.last,
                    state.lower,
                    state.upper,
                    state.descending,
                    chunk,
                )
            }
            _ => return Ok(()),
        };
        let rows = self.scan_chunk(last, lower, upper, descending, chunk)?;
        if let Some(state) = self.scan.as_mut() {
            if rows.len() < chunk {
                state.exhausted = true;
            }
            state.remaining = state.remaining.saturating_sub(rows.len());
            if let Some(last) = rows.last() {
                state.last = Some(last.id);
            }
        }
        self.rows = rows;
        self.position = 0;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.position >= self.rows.len()
    }

    fn column(&self, ctx: &mut Context, i: c_int) -> Result<()> {
        let Some(row) = self.rows.get(self.position) else {
            return Ok(());
        };
        match i {
            VEC_ID_COLUMN => ctx.set_result(row.id),
            EMBEDDING_COLUMN => ctx.set_result(row.embedding.as_deref()),
            DIM_COLUMN => {
                ctx.set_result(row.embedding.as_ref().map(|bytes| (bytes.len() / 4) as i64))
            }
            DISTANCE_COLUMN => ctx.set_result(row.distance),
            _ => Ok(()),
        }
    }

    fn rowid(&self) -> Result<i64> {
        match self.rows.get(self.position) {
            Some(row) => Ok(row.id),
            None => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> Result<Connection> {
        let db = Connection::open_in_memory()?;
        register(&db)?;
        db.execute_batch("CREATE VIRTUAL TABLE hnsw_index USING hnsw_index;")?;
        Ok(db)
    }

    /// Pack f32 values the same way the table stores them.
    fn blob(values: &[f32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    fn insert(db: &Connection, id: i64, values: &[f32]) -> Result<()> {
        db.execute(
            "INSERT INTO hnsw_index(vec_id, embedding) VALUES (?1, ?2)",
            rusqlite::params![id, blob(values)],
        )?;
        Ok(())
    }

    fn count(db: &Connection, sql: &str) -> Result<i64> {
        db.query_row(sql, [], |row| row.get(0))
    }

    /// Build a throwaway vtab handle to reuse `load_graph` in unit tests.
    fn graph(db: &Connection) -> Result<Hnsw> {
        let tab = HnswTab {
            base: rusqlite::ffi::sqlite3_vtab::default(),
            // SAFETY: `db` outlives `tab`, and the handle is only read while
            // the borrow is alive.
            db: unsafe { db.handle() },
            database: "main".to_owned(),
            table: "hnsw_index".to_owned(),
            graph_cache: RefCell::new(None),
            cache_version: Cell::new(None),
            legacy: false,
        };
        tab.load_graph(db)
    }

    #[test]
    fn insert_and_select_roundtrip() -> Result<()> {
        let db = open()?;
        insert(&db, 1, &[1.0, 0.0])?;
        insert(&db, 2, &[0.0, 1.0])?;
        insert(&db, 3, &[1.0, 1.0])?;
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index")?, 3);
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index_nodes")?, 3);

        let rows: Vec<(i64, i64)> = {
            let mut stmt = db.prepare("SELECT vec_id, dim FROM hnsw_index ORDER BY vec_id")?;
            // Bind the collected rows so the MappedRows temporary is dropped
            // before `stmt`, otherwise it outlives the borrow at block end.
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>>>()?;
            rows
        };
        assert_eq!(rows, vec![(1, 2), (2, 2), (3, 2)]);

        let dim: String = db.query_row(
            "SELECT value FROM hnsw_index_meta WHERE key = 'dim'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(dim, "2");
        Ok(())
    }

    #[test]
    fn auto_assigned_ids_follow_max_plus_one() -> Result<()> {
        let db = open()?;
        db.execute(
            "INSERT INTO hnsw_index(embedding) VALUES (?1)",
            [blob(&[9.0])],
        )?;
        db.execute(
            "INSERT INTO hnsw_index(embedding) VALUES (?1)",
            [blob(&[8.0])],
        )?;
        let ids: Vec<i64> = {
            let mut stmt = db.prepare("SELECT vec_id FROM hnsw_index ORDER BY vec_id")?;
            // Bind the collected ids so the MappedRows temporary is dropped
            // before `stmt`, otherwise it outlives the borrow at block end.
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>>>()?;
            ids
        };
        assert_eq!(ids, vec![1, 2]);
        Ok(())
    }

    #[test]
    fn insert_links_neighbours_bidirectionally() -> Result<()> {
        let db = open()?;
        for id in 0..5 {
            insert(&db, id, &[id as f32, 0.0])?;
        }
        let edges = count(&db, "SELECT count(*) FROM hnsw_index_edges")?;
        let asymmetric = count(
            &db,
            "SELECT count(*) FROM hnsw_index_edges e
             WHERE NOT EXISTS (
                 SELECT 1 FROM hnsw_index_edges r
                 WHERE r.src = e.dst AND r.level = e.level AND r.dst = e.src
             )",
        )?;
        assert!(edges > 0);
        // Five nodes never exceed the degree bound, so no link was pruned.
        assert_eq!(asymmetric, 0);
        Ok(())
    }

    #[test]
    fn delete_removes_node_and_incident_edges() -> Result<()> {
        let db = open()?;
        for id in 0..4 {
            insert(&db, id, &[id as f32, 1.0])?;
        }
        db.execute("DELETE FROM hnsw_index WHERE vec_id = 2", [])?;
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index")?, 3);
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index_nodes")?, 3);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM hnsw_index_edges WHERE src = 2 OR dst = 2"
            )?,
            0
        );
        let entry: String = db.query_row(
            "SELECT value FROM hnsw_index_meta WHERE key = 'entry'",
            [],
            |row| row.get(0),
        )?;
        let exists = count(
            &db,
            &format!("SELECT count(*) FROM hnsw_index_nodes WHERE vec_id = {entry}"),
        )?;
        assert_eq!(exists, 1);
        Ok(())
    }

    #[test]
    fn dimension_mismatch_is_rejected() -> Result<()> {
        let db = open()?;
        insert(&db, 1, &[1.0, 2.0])?;
        let outcome = db.execute(
            "INSERT INTO hnsw_index(vec_id, embedding) VALUES (2, ?1)",
            [blob(&[1.0, 2.0, 3.0])],
        );
        assert!(outcome.is_err());
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index")?, 1);
        Ok(())
    }

    #[test]
    fn levels_follow_the_exponential_distribution() -> Result<()> {
        let db = open()?;
        for id in 0..200 {
            insert(&db, id, &[id as f32])?;
        }
        let max_level = count(&db, "SELECT max(level) FROM hnsw_index_nodes")?;
        let above_zero = count(&db, "SELECT count(*) FROM hnsw_index_nodes WHERE level > 0")?;
        assert!(max_level >= 1, "max_level = {max_level}");
        assert!(max_level <= MAX_LEVEL as i64, "max_level = {max_level}");
        // P(level > 0) = 1 / M = 1/16, so ~12 of 200; allow a wide range.
        assert!(above_zero >= 1, "above_zero = {above_zero}");
        assert!(above_zero < 60, "above_zero = {above_zero}");
        Ok(())
    }

    #[test]
    fn search_returns_the_nearest_neighbour() -> Result<()> {
        let db = open()?;
        for id in 0..4 {
            insert(&db, id, &[id as f32 * 10.0, 0.0])?;
        }
        let graph = graph(&db)?;
        let nearest = graph.search(&[21.0, 0.0], 1);
        assert_eq!(nearest.first().map(|hit| hit.id), Some(2));
        let two = graph.search(&[0.0, 0.0], 2);
        assert_eq!(two.len(), 2);
        assert_eq!(two.first().map(|hit| hit.id), Some(0));
        Ok(())
    }

    #[test]
    fn knn_match_matches_brute_force_top5() -> Result<()> {
        let db = open()?;
        // Deterministic 100 points in [0, 1)^2 from splitmix64, so the test
        // needs no rand dependency and every run builds the same graph.
        let mut rng = SplitMix64::new(0x5EED_1234);
        let mut points: Vec<(i64, Vec<f32>)> = Vec::new();
        for id in 0..100 {
            let x = rng.next_unit();
            let y = rng.next_unit();
            points.push((id, vec![x, y]));
            insert(&db, id, &[x, y])?;
        }
        // Off-grid query: exact ties between two stored points are unlikely.
        let query = [0.213f32, 0.687];
        let mut exact: Vec<(i64, f32)> = points
            .iter()
            .map(|(id, vector)| (*id, l2_sq(&query, vector)))
            .collect();
        exact.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        let expected: HashSet<i64> = exact.iter().take(5).map(|(id, _)| *id).collect();

        // Pin the default beam so the test does not depend on the order the
        // harness runs the ef_search test in.
        db.query_row("SELECT hnsw_ef_search(64)", [], |_row| Ok(()))?;
        // The MATCH path runs the bounded HNSW beam search.
        let mut stmt = db.prepare(
            "SELECT vec_id, distance FROM hnsw_index
             WHERE embedding MATCH ?1 ORDER BY distance LIMIT 5",
        )?;
        let hits: Vec<(i64, f64)> = stmt
            .query_map([blob(&query)], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(hits.len(), 5, "hits = {hits:?}");
        // ORDER BY distance was consumed by the vtab, so rows arrive sorted.
        assert!(
            hits.windows(2).all(|pair| pair[0].1 <= pair[1].1),
            "hits = {hits:?}"
        );
        // The returned distance is the square root of the internal f32 L2.
        for (id, distance) in &hits {
            let expected = f64::from(l2_sq(&query, &points[*id as usize].1).sqrt());
            assert!(
                (*distance - expected).abs() < 1e-6,
                "id {id}: distance {distance} != {expected}"
            );
        }
        let got: HashSet<i64> = hits.iter().map(|(id, _)| *id).collect();
        let recall = expected.intersection(&got).count() as f64 / 5.0;
        // Measured recall@5 = 1.0 on this point set with ef_search = 64.
        // The 0.8 bound leaves room for small graph changes without letting
        // the search silently degrade.
        assert!(recall >= 0.8, "recall@5 = {recall}");

        // Without MATCH the table keeps its full-scan behaviour and the
        // derived distance column is NULL.
        let legacy_distance: Option<f64> = db.query_row(
            "SELECT distance FROM hnsw_index WHERE vec_id = 0",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(legacy_distance, None);
        assert_eq!(count(&db, "SELECT count(*) FROM hnsw_index")?, 100);
        Ok(())
    }

    #[test]
    fn match_accepts_text_and_ef_search_tunes_the_beam() -> Result<()> {
        let db = open()?;
        for id in 0..4 {
            insert(&db, id, &[id as f32 * 10.0, 0.0])?;
        }
        let beam: i64 = db.query_row("SELECT hnsw_ef_search(8)", [], |row| row.get(0))?;
        assert_eq!(beam, 8);
        let current: i64 = db.query_row("SELECT hnsw_ef_search(NULL)", [], |row| row.get(0))?;
        assert_eq!(current, 8);
        // TEXT query: '[21, 0]' is parsed as a numeric list.
        let nearest: i64 = db.query_row(
            "SELECT vec_id FROM hnsw_index
             WHERE embedding MATCH '[21, 0]' ORDER BY distance LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(nearest, 2);
        // A query with the wrong dimension is rejected, not truncated.
        let mismatched = db.query_row(
            "SELECT count(*) FROM hnsw_index WHERE embedding MATCH '[1, 2, 3]'",
            [],
            |row| row.get::<_, i64>(0),
        );
        assert!(mismatched.is_err());
        db.query_row("SELECT hnsw_ef_search(64)", [], |_row| Ok(()))?;
        Ok(())
    }
}
