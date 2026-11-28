//! Multi-segment ANN architecture (tenancy buckets 9a/9b): one
//! hot segment (brute-force, absorbs new writes) plus N immutable frozen
//! segments (`usearch`-backed, mmap-eligible). [`crate::ann`]'s
//! `AnnBacking::Segments` is the live default path for every space; see
//! `docs/manual/architecture/vector-internals.md` for the design this
//! implements.
//!
//! Corrected read path (the blueprint's §5.3, replacing the rejected
//! per-segment-concat design): gather candidates per segment, resolve each
//! candidate's canonical source to its **newest** segment (an update in a
//! later segment supersedes an older one — this is what makes the design
//! correct under multiple segments, where the single-generation path never
//! had to consider it), then exact-rerank the deduped set from canonical
//! vectors.
//!
//! **Bucket 9b, fully landed:** `HotSegment::push` absorbs a single bind
//! incrementally (`ann::VectorEngine::incrementally_absorb_bind`), without
//! rebuilding the whole space from canonical bindings; `SegmentSet`'s
//! tombstone set (below) removes a source from search results independent
//! of a rebind, without touching any segment's physical index; and
//! `FrozenSegment::build`/`open` persist/reopen a frozen segment via
//! `usearch`'s mmap `.view()` under the store's data directory when one is
//! configured (`ann::VectorEngine::with_segments_dir`), falling back to
//! `build_in_memory` for a pure in-memory store. A tombstoned source is
//! simply absent from `search`'s resolved candidates, never from a
//! segment's own entries.
//!
//! **Reopen:** every persisted segment carries its entries in a
//! sidecar, so a cache miss (restart, tenant eviction) reopens the space's
//! whole directory ([`open_space_dir`]) and [`SegmentSet::reconcile`]s it
//! against the current bindings: an entry stays live only if it is its
//! source's current binding, and only bindings no segment covers are
//! decoded again.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use rushdb_types::occurrence::Similarity;
#[cfg(test)]
use std::collections::HashMap;

use crate::{Candidates, ScoredSource, SourceRef, VectorError};

/// On-disk schema version of a frozen segment's manifest. Bump and
/// rebuild-on-mismatch on any incompatible change, the same discipline
/// `ann::AnnManifest::format_version` already applies.
const SEGMENT_FORMAT_VERSION: u8 = 2;

/// One canonical vector admitted to a segment: its storage slot, the source
/// it projects, and the value hash recorded at bind time. Mirrors
/// `ann::AnnEntry`; kept separate because segments have their own identity
/// (position within ONE segment, not a single generation's slot order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentEntry {
    pub slot: u64,
    pub source: SourceRef,
    pub value_hash: u64,
}

/// Durable description of a frozen segment's persisted provider file.
/// Reused only when `input_fingerprint` matches the canonical bindings it
/// was built from; otherwise the segment is a cache miss and must be
/// rebuilt, never treated as data loss (the canonical vectors are the
/// source of truth).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SegmentManifest {
    pub format_version: u8,
    pub input_fingerprint: String,
    pub entries: usize,
    pub dims: u32,
    /// The scalar of the graph's own copy of each vector. Absent in a
    /// segment built before 3.0.14, which is F16: it opens and searches as
    /// it was built until it is rebuilt.
    #[serde(default)]
    pub scalar: GraphScalar,
}

/// The scalar of a segment graph's copy of each vector. Candidates are
/// reranked exactly against the canonical f32 vectors, so the scalar decides
/// which candidates are gathered, never a returned score.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum GraphScalar {
    /// Two bytes per dimension: every segment built before 3.0.16, and new
    /// ones when configured.
    #[default]
    F16,
    /// One byte per dimension: new segments by default since 3.0.16.
    I8,
}

/// The scalar new segments are built with unless the engine is configured
/// otherwise ([`crate::VectorEngine::with_graph_scalar`]). On 100,000 text embeddings of
/// 1,536 dimensions an I8 graph walked [`GraphScalar::breadth`] wide kept
/// at least F16's recall@10 at every ef from 16 to 256 (0.98 against 0.98
/// at ef 128) with half the graph memory and a 28% faster walk at ef 128.
/// Segments keep opening with the scalar they were built with, whatever
/// new ones are built with.
pub(crate) const NEW_GRAPH_SCALAR: GraphScalar = GraphScalar::I8;

impl GraphScalar {
    /// Bytes per dimension of the graph's copy of a vector.
    fn bytes_per_dimension(self) -> usize {
        match self {
            Self::F16 => 2,
            Self::I8 => 1,
        }
    }

    fn usearch(self) -> usearch::ScalarKind {
        match self {
            Self::F16 => usearch::ScalarKind::F16,
            Self::I8 => usearch::ScalarKind::I8,
        }
    }

    /// How many candidates a search of breadth `ef` for `k` gathers: an
    /// I8 graph walks at least 16 candidates and a quarter wider, so a
    /// requested `ef` keeps at least the recall it had on an F16 graph:
    /// small breadths lose the most to 8-bit distances (an eighth wider was
    /// 0.822 against 0.853 at ef 16, two candidates more).
    pub(crate) fn breadth(self, k: usize, ef: usize) -> usize {
        match self {
            Self::F16 => k.max(ef),
            Self::I8 => k.max(ef.saturating_add(16).max(ef.saturating_add(ef.div_ceil(4)))),
        }
    }
}

/// How a search walks a frozen segment's graph under an owner set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraphWalk {
    /// `usearch`'s filtered search: a distance to every node reached.
    Usearch,
    /// The base-layer walk that measures only admitted nodes
    /// ([`crate::filtered_walk`]).
    Filtered,
}

/// Fingerprints a segment's entries the same way as
/// `ann::generation_fingerprint`, so a frozen segment's reconciliation
/// check is defined identically to the single-generation path's.
pub(crate) fn segment_fingerprint(entries: &[SegmentEntry]) -> String {
    let mut hash = blake3::Hasher::new();
    for entry in entries {
        hash.update(&entry.slot.to_be_bytes());
        hash.update(&entry.value_hash.to_be_bytes());
        hash.update(&[entry.source.kind.as_byte()]);
        hash.update(&entry.source.owner_ord.to_be_bytes());
        hash.update(&entry.source.pid.to_be_bytes());
        hash.update(&entry.source.elem.to_be_bytes());
    }
    hash.finalize().to_hex().to_string()
}

/// Absorbs new writes. Exact brute-force scan, no graph — kept small by the
/// caller's freeze threshold, so a flat SIMD-friendly scan is cheap and a
/// provider graph would be pure overhead for few entries.
#[derive(Clone)]
pub(crate) struct HotSegment {
    entries: Vec<SegmentEntry>,
    vectors: Vec<Vec<f32>>,
}

impl HotSegment {
    pub(crate) fn new() -> Self {
        HotSegment {
            entries: Vec::new(),
            vectors: Vec::new(),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Real owned bytes: entry metadata plus every vector's payload
    /// — exact, not a formula estimate.
    pub(crate) fn measured_bytes(&self) -> usize {
        self.entries.len() * std::mem::size_of::<SegmentEntry>()
            + self
                .vectors
                .iter()
                .map(|v| v.len() * std::mem::size_of::<f32>())
                .sum::<usize>()
    }

    pub(crate) fn push(&mut self, entry: SegmentEntry, vector: Vec<f32>) {
        self.entries.push(entry);
        self.vectors.push(vector);
    }

    /// Brute-force top-`k`, scoring only the positions `admit` accepts.
    fn gather(
        &self,
        query: &[f32],
        k: usize,
        similarity: Similarity,
        admit: Option<&dyn Fn(usize) -> bool>,
    ) -> Vec<usize> {
        let prepared = crate::kernel::PreparedQuery::new(query, similarity);
        let mut scored: Vec<(f32, usize)> = self
            .vectors
            .iter()
            .enumerate()
            .filter(|(i, _)| admit.is_none_or(|admit| admit(*i)))
            .map(|(i, v)| (prepared.score(v), i))
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored.into_iter().take(k).map(|(_, i)| i).collect()
    }
}

impl Default for HotSegment {
    fn default() -> Self {
        Self::new()
    }
}

/// Immutable, `usearch`-backed segment. Its graph is either built fresh in
/// memory (`build`) or reopened via `usearch`'s mmap `.view()` (`open`), so
/// a large frozen segment need not be fully resident — the OS page cache
/// bounds RSS, matching the blueprint's memory model (§3.2).
pub(crate) struct FrozenSegment {
    entries: Vec<SegmentEntry>,
    // Read by `manifest()`, used for lifecycle reporting
    // (`ann_lifecycle_in_view`'s `manifestState`/`providerState` shape) and
    // this module's own tests — always populated regardless, so a disk
    // round-trip can validate it.
    manifest: SegmentManifest,
    /// Always a *view*: of `buffer` for an in-memory segment, of
    /// `file` for a persisted one. Building allocates a growable arena (2 ×
    /// 8 MiB minimum, mostly reserved and unused: 16.9 MB for a 5 MB
    /// 3K×768 index); viewing the serialized form holds exactly its bytes.
    /// Declared before `buffer`/`file` so it is dropped first.
    index: usearch::Index,
    /// Serialized index the in-memory view reads (owned, stable address).
    buffer: Option<Box<[u8]>>,
    /// The persisted file the view maps; deleted once superseded.
    file: Option<SegmentFile>,
}

/// A persisted segment file. Removed (with its sidecars) when the last
/// segment holding it drops after [`FrozenSegment::supersede`], so a
/// merged-away or replaced segment never lingers on disk. A
/// segment merely evicted from the cache keeps its file for reuse.
struct SegmentFile {
    path: PathBuf,
    superseded: std::sync::atomic::AtomicBool,
    /// Identity of the file this segment maps; a different file at the same
    /// path is never deleted by this guard.
    identity: Option<(u64, u64)>,
}

fn file_identity(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl SegmentFile {
    fn new(path: &Path) -> Self {
        SegmentFile {
            path: path.to_path_buf(),
            superseded: std::sync::atomic::AtomicBool::new(false),
            identity: file_identity(path),
        }
    }
}

impl Drop for SegmentFile {
    fn drop(&mut self) {
        let doomed = self.superseded.load(std::sync::atomic::Ordering::SeqCst)
            && file_identity(&self.path) == self.identity;
        if doomed {
            // The segment file goes first: a reader of the directory never
            // sees a segment without its sidecars.
            for path in [
                self.path.clone(),
                manifest_path_for(&self.path),
                entries_path_for(&self.path),
            ] {
                if let Err(error) = std::fs::remove_file(&path) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        eprintln!(
                            "rushdb: cannot remove superseded vector segment {}: {error}",
                            path.display()
                        );
                    }
                }
            }
        }
    }
}

/// The search breadth a segment's index is opened with: the least there is.
/// `usearch` walks `max(expansion_search, count)` candidates, so with this
/// floor a gather of `count = max(k, ef)` walks exactly that breadth — the
/// per-query `ef` decides the walk, never a value fixed when the index was
/// opened (which, mutated per query, raced between concurrent queries).
const SEARCH_EXPANSION_FLOOR: usize = 1;

fn usearch_options(
    dims: u32,
    similarity: Similarity,
    scalar: GraphScalar,
) -> usearch::IndexOptions {
    usearch::IndexOptions {
        dimensions: dims as usize,
        metric: match similarity {
            Similarity::Cosine => usearch::MetricKind::Cos,
            Similarity::Dot => usearch::MetricKind::IP,
            Similarity::Euclidean => usearch::MetricKind::L2sq,
        },
        // The graph's resident vectors (see `GraphScalar`). Candidates are
        // exactly reranked against the canonical f32 vectors, so
        // quantization can only affect which candidates are gathered, never
        // the returned scores.
        quantization: scalar.usearch(),
        connectivity: 0,
        expansion_add: 0,
        expansion_search: SEARCH_EXPANSION_FLOOR,
        multi: false,
    }
}

/// Vectors one part of a build reads and decodes. Parts run on the shared
/// thread budget; their size is a function of the build only.
const BUILD_PART_VECTORS: usize = 1024;
/// Vectors read ahead of the graph inserts at most: bounds a build's extra
/// memory to one chunk of decoded vectors.
const BUILD_CHUNK_VECTORS: usize = 8 * BUILD_PART_VECTORS;

/// Builds of at least this many vectors insert into the graph from several
/// threads (VEC-4). A 1M-vector space took ~20 minutes of one core.
pub(crate) const PARALLEL_INSERT_MIN: usize = 50_000;

/// Builds a `usearch` index over `len` vectors, `vector_at(i)` being the
/// vector of key `i`. Vectors are read and decoded in parts on the shared
/// thread budget ([`rushdb_storage::parallel`]), one bounded chunk ahead of
/// the inserts, so a caller decoding from storage never holds the f32
/// corpus.
///
/// Below [`PARALLEL_INSERT_MIN`] vectors the inserts run on one thread in
/// key order, so two builds of the same vectors are the same graph. A larger
/// build inserts its first chunk on one thread and the rest from as many
/// threads as the budget lends, each part adding its own decoded vectors.
/// Inserts from several threads link a slightly different, slightly worse
/// graph (recall@10 at ef 128 on clustered 384-d data: 0.996-0.999 against
/// 1.000); keys stay entry positions, and every candidate is reranked
/// against its canonical f32 vector, so only the gathered candidates can
/// differ, never a returned score.
fn build_index<V, F>(
    len: usize,
    vector_at: F,
    dims: u32,
    similarity: Similarity,
    scalar: GraphScalar,
) -> Result<usearch::Index, VectorError>
where
    V: AsRef<[f32]> + Send,
    F: Fn(usize) -> Result<V, VectorError> + Sync,
{
    build_index_with(
        len,
        vector_at,
        dims,
        similarity,
        scalar,
        PARALLEL_INSERT_MIN,
    )
}

fn build_index_with<V, F>(
    len: usize,
    vector_at: F,
    dims: u32,
    similarity: Similarity,
    scalar: GraphScalar,
    parallel_min: usize,
) -> Result<usearch::Index, VectorError>
where
    V: AsRef<[f32]> + Send,
    F: Fn(usize) -> Result<V, VectorError> + Sync,
{
    let engine = |e: &dyn std::fmt::Display| VectorError::Engine(e.to_string());
    let parallel = len >= parallel_min && rushdb_storage::parallel::budget() > 0;
    // Concurrent inserts are at most the parts the budget runs at once.
    let threads = if parallel {
        rushdb_storage::parallel::budget() + 1
    } else {
        1
    };
    let options = usearch_options(dims, similarity, scalar);
    let index = usearch::Index::new(&options).map_err(|e| engine(&e))?;
    index
        .reserve_capacity_and_threads(len.max(1), threads)
        .map_err(|e| engine(&e))?;
    let mut start = 0;
    while start < len {
        let end = (start + BUILD_CHUNK_VECTORS).min(len);
        let parts = (end - start).div_ceil(BUILD_PART_VECTORS);
        let part_range = |at: usize| {
            let from = start + at * BUILD_PART_VECTORS;
            from..(from + BUILD_PART_VECTORS).min(end)
        };
        if parallel && start > 0 {
            rushdb_storage::parallel::run_parts(parts, |at| {
                for key in part_range(at) {
                    let vector = vector_at(key)?;
                    index
                        .add(key as u64, vector.as_ref())
                        .map_err(|e| engine(&e))?;
                }
                Ok::<(), VectorError>(())
            })?;
        } else {
            let decoded = rushdb_storage::parallel::run_parts(parts, |at| {
                part_range(at)
                    .map(&vector_at)
                    .collect::<Result<Vec<V>, VectorError>>()
            })?;
            for (key, vector) in (start..).zip(decoded.into_iter().flatten()) {
                index
                    .add(key as u64, vector.as_ref())
                    .map_err(|e| engine(&e))?;
            }
        }
        start = end;
    }
    if index.size() != len {
        return Err(VectorError::Engine(format!(
            "segment build: {} vectors for {len} entries",
            index.size()
        )));
    }
    Ok(index)
}

/// Bytes [`build_index`] holds per vector of `dims` while building, and a
/// built segment's serialized size per vector: the graph's copy of the
/// vector in `scalar`, its links and the entry. Checked against real builds
/// by `build_bytes_estimate_covers_real_segments`.
pub(crate) fn build_bytes_per_vector(dims: u32, scalar: GraphScalar) -> usize {
    dims as usize * scalar.bytes_per_dimension() + 320
}

/// One persisted entry in the `.entries` sidecar: slot, owner kind, owner
/// ordinal, pid, element, value hash.
const ENTRY_RECORD_BYTES: usize = 8 + 1 + 8 + 8 + 8 + 8;
const ENTRIES_MAGIC: &[u8; 4] = b"RSE2";

fn encode_entries(entries: &[SegmentEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 8 + entries.len() * ENTRY_RECORD_BYTES);
    out.extend_from_slice(ENTRIES_MAGIC);
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for entry in entries {
        out.extend_from_slice(&entry.slot.to_le_bytes());
        out.push(entry.source.kind.as_byte());
        out.extend_from_slice(&entry.source.owner_ord.to_le_bytes());
        out.extend_from_slice(&entry.source.pid.to_le_bytes());
        out.extend_from_slice(&entry.source.elem.to_le_bytes());
        out.extend_from_slice(&entry.value_hash.to_le_bytes());
    }
    out
}

fn decode_entries(bytes: &[u8]) -> Option<Vec<SegmentEntry>> {
    let u64_at = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
    };
    if bytes.get(..4)? != ENTRIES_MAGIC {
        return None;
    }
    let len = usize::try_from(u64_at(4)?).ok()?;
    if bytes.len() != 12 + len.checked_mul(ENTRY_RECORD_BYTES)? {
        return None;
    }
    (0..len)
        .map(|i| {
            let at = 12 + i * ENTRY_RECORD_BYTES;
            Some(SegmentEntry {
                slot: u64_at(at)?,
                source: SourceRef {
                    kind: rushdb_types::ids::OwnerKind::from_byte(bytes[at + 8])?,
                    owner_ord: u64_at(at + 9)?,
                    pid: u64_at(at + 17)?,
                    elem: u64_at(at + 25)?,
                },
                value_hash: u64_at(at + 33)?,
            })
        })
        .collect()
}

impl FrozenSegment {
    /// Real resident bytes: the underlying `usearch` index's own
    /// measured memory usage (near-zero for an mmap-reopened, `.view()`d
    /// index, since the OS page cache backs it rather than the heap) plus
    /// this segment's own entry metadata.
    pub(crate) fn measured_bytes(&self) -> usize {
        self.entries.len() * std::mem::size_of::<SegmentEntry>()
            + self.index.memory_usage()
            + self.buffer.as_ref().map_or(0, |buffer| buffer.len())
    }

    /// Builds a fresh frozen segment from `entries`, `vector_at(i)` being
    /// the vector of `entries[i]`,
    /// resident in memory only — no disk persistence. Used directly by a
    /// pure in-memory store (no configured segments directory). The built
    /// graph is serialized and viewed, releasing the build arena.
    ///
    /// # Errors
    /// Returns [`VectorError::Engine`] when the `usearch` index cannot be
    /// built or serialized, and whatever `vector_at` returns.
    pub(crate) fn build_in_memory<V, F>(
        entries: Vec<SegmentEntry>,
        vector_at: F,
        dims: u32,
        similarity: Similarity,
        scalar: GraphScalar,
    ) -> Result<Self, VectorError>
    where
        V: AsRef<[f32]> + Send,
        F: Fn(usize) -> Result<V, VectorError> + Sync,
    {
        let built = build_index(entries.len(), vector_at, dims, similarity, scalar)?;
        let mut buffer = vec![0u8; built.serialized_length()].into_boxed_slice();
        built
            .save_to_buffer(&mut buffer)
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        drop(built);
        let index = usearch::Index::new(&usearch_options(dims, similarity, scalar))
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        // SAFETY: `buffer` is owned by the returned segment, never mutated,
        // and declared after `index`, so it outlives every use of the view.
        unsafe { index.view_from_buffer(&buffer) }
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        let manifest = SegmentManifest {
            format_version: SEGMENT_FORMAT_VERSION,
            input_fingerprint: segment_fingerprint(&entries),
            entries: entries.len(),
            dims,
            scalar,
        };
        Ok(FrozenSegment {
            entries,
            manifest,
            index,
            buffer: Some(buffer),
            file: None,
        })
    }

    /// Builds a fresh frozen segment from `entries`, `vector_at(i)` being
    /// the vector of `entries[i]`,
    /// persists it under `path` as `usearch`'s own single-file format plus
    /// two sidecars (`<path>.manifest.json`, `<path>.entries`), and returns a
    /// view of that file (the build arena is released).
    ///
    /// # Errors
    /// Returns [`VectorError::Engine`] when the `usearch` index cannot be
    /// built, persisted or reopened, and whatever `vector_at`
    /// returns.
    pub(crate) fn build<V, F>(
        entries: Vec<SegmentEntry>,
        vector_at: F,
        dims: u32,
        similarity: Similarity,
        scalar: GraphScalar,
        path: &Path,
    ) -> Result<Self, VectorError>
    where
        V: AsRef<[f32]> + Send,
        F: Fn(usize) -> Result<V, VectorError> + Sync,
    {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| VectorError::Engine(format!("segment directory create: {e}")))?;
        }
        let built = build_index(entries.len(), vector_at, dims, similarity, scalar)?;
        // Written aside and renamed into place, sidecars first: a reader of
        // the directory never sees a segment file without its sidecars.
        let staged = path.with_extension(format!("tmp-{}", uuid::Uuid::now_v7().simple()));
        built
            .save(&staged.to_string_lossy())
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        drop(built);
        let manifest = SegmentManifest {
            format_version: SEGMENT_FORMAT_VERSION,
            input_fingerprint: segment_fingerprint(&entries),
            entries: entries.len(),
            dims,
            scalar,
        };
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|e| VectorError::Engine(format!("segment manifest encode: {e}")))?;
        let staged_manifest = manifest_path_for(&staged);
        let staged_entries = entries_path_for(&staged);
        std::fs::write(&staged_manifest, manifest_bytes)
            .and_then(|()| std::fs::write(&staged_entries, encode_entries(&entries)))
            .map_err(|e| VectorError::Engine(format!("segment sidecar write: {e}")))?;
        std::fs::rename(&staged_entries, entries_path_for(path))
            .and_then(|()| std::fs::rename(&staged_manifest, manifest_path_for(path)))
            .and_then(|()| std::fs::rename(&staged, path))
            .map_err(|e| VectorError::Engine(format!("segment publish: {e}")))?;
        let index = usearch::Index::new(&usearch_options(dims, similarity, scalar))
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        index
            .view(&path.to_string_lossy())
            .map_err(|e| VectorError::Engine(e.to_string()))?;
        Ok(FrozenSegment {
            entries,
            manifest,
            index,
            buffer: None,
            file: Some(SegmentFile::new(path)),
        })
    }

    /// Mark this segment's file for deletion once the last holder drops it
    /// (a merge absorbed it, a rebuild replaced it, or it holds no live
    /// entry). No-op for an in-memory segment.
    pub(crate) fn supersede(&self) {
        if let Some(file) = &self.file {
            file.superseded
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Reopens a persisted frozen segment via `usearch`'s mmap `.view()`,
    /// with its entries read back from the `.entries` sidecar and checked
    /// against the manifest's fingerprint. A torn file, missing or
    /// mismatched sidecar, or another dimension is `Ok(None)`: the
    /// canonical vectors remain the source of truth, so the caller simply
    /// decodes what no segment covers.
    ///
    /// # Errors
    /// Returns [`VectorError::Engine`] only for an unexpected I/O failure
    /// reading a sidecar; a missing/corrupt/mismatched one is `Ok(None)`.
    pub(crate) fn open(
        path: &Path,
        dims: u32,
        similarity: Similarity,
    ) -> Result<Option<Self>, VectorError> {
        let read = |path: PathBuf| match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(VectorError::Engine(format!(
                "segment sidecar read {}: {e}",
                path.display()
            ))),
        };
        let (Some(manifest_bytes), Some(entry_bytes)) = (
            read(manifest_path_for(path))?,
            read(entries_path_for(path))?,
        ) else {
            return Ok(None);
        };
        let Ok(manifest) = serde_json::from_slice::<SegmentManifest>(&manifest_bytes) else {
            return Ok(None);
        };
        let Some(entries) = decode_entries(&entry_bytes) else {
            return Ok(None);
        };
        if manifest.format_version != SEGMENT_FORMAT_VERSION
            || manifest.dims != dims
            || manifest.entries != entries.len()
            || manifest.input_fingerprint != segment_fingerprint(&entries)
        {
            return Ok(None);
        }
        // As it was built: a segment from before 3.0.14 has an F16 graph.
        let options = usearch_options(dims, similarity, manifest.scalar);
        let Ok(index) = usearch::Index::new(&options) else {
            return Ok(None);
        };
        if index.view(&path.to_string_lossy()).is_err() || index.size() != entries.len() {
            return Ok(None);
        }
        Ok(Some(FrozenSegment {
            entries,
            manifest,
            index,
            buffer: None,
            file: Some(SegmentFile::new(path)),
        }))
    }

    /// Raw candidate gather, bypassing dedup/rerank — exposed at
    /// `pub(crate)` for `ann.rs`'s own recall-regression tests, which
    /// exercise the live `usearch` graph directly rather than duplicating
    /// an index-construction harness. With `admit`, the graph walk skips
    /// every position it rejects (usearch's filtered search), so all
    /// `k.max(ef)` results pass the filter however selective it is.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "keys are vector positions assigned by build() as `key as u64` from a usize index, so they always round-trip back"
    )]
    pub(crate) fn gather(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        admit: Option<&dyn Fn(usize) -> bool>,
    ) -> Vec<usize> {
        let breadth = self.manifest.scalar.breadth(k, ef);
        let found = match admit {
            None => self.index.search(query, breadth),
            Some(admit) => self
                .index
                .filtered_search(query, breadth, |key| admit(key as usize)),
        };
        found.map_or_default(|matches| matches.keys.into_iter().map(|key| key as usize).collect())
    }

    /// [`Self::gather`] with `walk`: [`GraphWalk::Filtered`] walks the base
    /// layer itself and measures only admitted positions
    /// ([`crate::filtered_walk`]).
    fn gather_walking(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        similarity: Similarity,
        admit: Option<&dyn Fn(usize) -> bool>,
        walk: GraphWalk,
    ) -> Vec<usize> {
        match (walk, admit) {
            (GraphWalk::Filtered, Some(admit)) => {
                let breadth = self.manifest.scalar.breadth(k, ef);
                let (found, stats) =
                    crate::filtered_walk::gather(&self.index, query, similarity, breadth, admit);
                tracing::debug!(
                    target: "rushdb_vector::search",
                    measured = stats.measured,
                    checked = stats.checked,
                    bridged = stats.bridged,
                    found = found.len(),
                    "filtered walk"
                );
                found
            }
            _ => self.gather(query, k, ef, admit),
        }
    }

    /// This segment's persisted manifest. Not yet surfaced by
    /// `ann_lifecycle_in_view` (which reports the space-level `AnnManifest`
    /// from the KV store, not per-segment provenance) — exercised today by
    /// this module's own tests; per-segment lifecycle reporting is a
    /// natural follow-on.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "per-segment lifecycle reporting not yet wired")
    )]
    pub(crate) fn manifest(&self) -> &SegmentManifest {
        &self.manifest
    }
}

fn manifest_path_for(path: &Path) -> PathBuf {
    sidecar_path(path, ".manifest.json")
}

fn entries_path_for(path: &Path) -> PathBuf {
    sidecar_path(path, ".entries")
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Whether `name` is a published segment file (not a sidecar, not staged).
/// Segment names are `seg-<uuid v7>`, so their order is creation order.
pub(crate) fn is_segment_file_name(name: &str) -> bool {
    name.starts_with("seg-") && !name.contains('.')
}

/// Every persisted segment of one space, oldest first. A segment
/// file whose sidecars or view are invalid is derived garbage and is
/// deleted; the caller's reconcile decodes whatever it covered.
///
/// # Errors
/// Returns [`VectorError::Engine`] when the directory or a sidecar cannot
/// be read (other than not existing).
pub(crate) fn open_space_dir(
    dir: &Path,
    dims: u32,
    similarity: Similarity,
) -> Result<Vec<FrozenSegment>, VectorError> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(VectorError::Engine(format!(
                "segment directory read {}: {e}",
                dir.display()
            )))
        }
    };
    let mut names: Vec<String> = listing
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| is_segment_file_name(name))
        .collect();
    names.sort();
    let mut segments = Vec::with_capacity(names.len());
    for name in names {
        let path = dir.join(&name);
        match FrozenSegment::open(&path, dims, similarity)? {
            Some(segment) => segments.push(segment),
            None => {
                for doomed in [
                    path.clone(),
                    manifest_path_for(&path),
                    entries_path_for(&path),
                ] {
                    if let Err(error) = std::fs::remove_file(&doomed) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            eprintln!(
                                "rushdb: cannot remove invalid vector segment {}: {error}",
                                doomed.display()
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(segments)
}

/// Either tier a segment can be in. Immutable once constructed; a
/// [`SegmentSet`] swap replaces the whole `Vec`, never mutates a segment in
/// place.
pub(crate) enum Segment {
    Hot(HotSegment),
    Frozen(FrozenSegment),
}

impl Segment {
    pub(crate) fn entries(&self) -> &[SegmentEntry] {
        match self {
            Segment::Hot(hot) => &hot.entries,
            Segment::Frozen(frozen) => &frozen.entries,
        }
    }

    pub(crate) fn measured_bytes(&self) -> usize {
        match self {
            Segment::Hot(hot) => hot.measured_bytes(),
            Segment::Frozen(frozen) => frozen.measured_bytes(),
        }
    }

    fn gather(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        similarity: Similarity,
        admit: Option<&dyn Fn(usize) -> bool>,
        walk: GraphWalk,
    ) -> Vec<usize> {
        match self {
            Segment::Hot(hot) => hot.gather(query, k, similarity, admit),
            Segment::Frozen(frozen) => frozen.gather_walking(query, k, ef, similarity, admit, walk),
        }
    }
}

pub(crate) type SourceKey = (u8, u64, u64, u64);

pub(crate) fn source_key(source: SourceRef) -> SourceKey {
    (
        source.kind.as_byte(),
        source.owner_ord,
        source.pid,
        source.elem,
    )
}

/// Size-tiered merge: segments whose entry counts share a power-of-`MERGE_FACTOR`
/// band (above the hot freeze size) form a tier, and `MERGE_FACTOR` frozen
/// segments of one tier merge into one of the next (Lucene's
/// `TieredMergePolicy` in its simplest form). Segment count is therefore
/// logarithmic in the space size, not linear in its write history.
pub(crate) const MERGE_FACTOR: usize = 10;

/// One immutable state of a [`SegmentSet`]: the segments (oldest first),
/// their stable ids, and the live map. Swapped as a unit, so a reader always
/// sees segments and liveness that agree.
#[derive(Clone)]
struct SetState {
    segments: Arc<Vec<Arc<Segment>>>,
    ids: Arc<Vec<u64>>,
    /// Canonical source → `(segment id, entry index)` of its one live entry,
    /// maintained at mutation time: a rebind moves it, a retirement
    /// removes it, a merge re-points it. A candidate any segment gathers
    /// counts only if the live map points at it, so newest-wins, retirement
    /// and dead (superseded) entries are one check, with no per-query index.
    live: im::HashMap<SourceKey, (u64, usize)>,
    /// Live entries per segment id, kept with `live` so the merge policy
    /// can find mostly-dead segments without a scan.
    live_counts: im::HashMap<u64, usize>,
}

impl SetState {
    /// Point `key` at `(id, index)`, keeping per-segment counts.
    fn set_live(&mut self, key: SourceKey, id: u64, index: usize) {
        if let Some((old, _)) = self.live.insert(key, (id, index)) {
            self.dec(old);
        }
        *self.live_counts.entry(id).or_insert(0) += 1;
    }

    fn remove_live(&mut self, key: &SourceKey) {
        if let Some((old, _)) = self.live.remove(key) {
            self.dec(old);
        }
    }

    fn dec(&mut self, id: u64) {
        if let Some(count) = self.live_counts.get_mut(&id) {
            *count = count.saturating_sub(1);
        }
    }
}

/// Ordered, immutable snapshot of a space's segments behind a lock-free
/// `ArcSwap` lease: a reader never blocks on a concurrent freeze or merge,
/// and a writer never blocks a concurrent read. Writers (the absorb path and
/// the maintenance merge) [`Self::fork`] the set and publish the fork, so an
/// in-flight reader keeps exactly the state it started with.
pub(crate) struct SegmentSet {
    state: ArcSwap<SetState>,
    /// Monotonic id for segments and their on-disk files (`seg-<n>`).
    next_segment_id: std::sync::atomic::AtomicU64,
}

impl SegmentSet {
    pub(crate) fn new() -> Self {
        SegmentSet {
            state: ArcSwap::new(Arc::new(SetState {
                segments: Arc::new(Vec::new()),
                ids: Arc::new(Vec::new()),
                live: im::HashMap::new(),
                live_counts: im::HashMap::new(),
            })),
            next_segment_id: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// An independent copy of this set (O(1): segments are shared `Arc`s and
    /// the live map is persistent). Mutating the fork never affects a reader
    /// of the original.
    pub(crate) fn fork(&self) -> Self {
        SegmentSet {
            state: ArcSwap::new(self.state.load_full()),
            next_segment_id: std::sync::atomic::AtomicU64::new(self.peek_segment_id()),
        }
    }

    /// The next segment id this set would allocate.
    pub(crate) fn peek_segment_id(&self) -> u64 {
        self.next_segment_id
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Read-only snapshot of this set's current segments.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Arc<Vec<Arc<Segment>>> {
        Arc::clone(&self.state.load().segments)
    }

    /// Append a segment; every entry becomes the live one for its source
    /// (later entries win within the segment too).
    pub(crate) fn push(&self, segment: Arc<Segment>) {
        let id = self.alloc_segment_id();
        let mut state = (**self.state.load()).clone();
        for (index, entry) in segment.entries().iter().enumerate() {
            state.set_live(source_key(entry.source), id, index);
        }
        Arc::make_mut(&mut state.segments).push(segment);
        Arc::make_mut(&mut state.ids).push(id);
        self.state.store(Arc::new(state));
    }

    /// Appends one freshly bound entry to the newest hot segment (creating
    /// one if the newest segment is frozen or none exists) and makes it the
    /// source's live entry; the previous one becomes dead. The caller
    /// serializes writers (production holds the space's ANN-cache lock).
    pub(crate) fn push_to_hot(&self, entry: SegmentEntry, vector: Vec<f32>) {
        let mut state = (**self.state.load()).clone();
        let (mut hot, id) = match state.segments.last().map(Arc::as_ref) {
            Some(Segment::Hot(hot)) => {
                let hot = hot.clone();
                let id = *state.ids.last().expect("ids parallel segments");
                Arc::make_mut(&mut state.segments).pop();
                Arc::make_mut(&mut state.ids).pop();
                (hot, id)
            }
            _ => (HotSegment::new(), self.alloc_segment_id()),
        };
        state.set_live(source_key(entry.source), id, hot.len());
        hot.push(entry, vector);
        Arc::make_mut(&mut state.segments).push(Arc::new(Segment::Hot(hot)));
        Arc::make_mut(&mut state.ids).push(id);
        self.state.store(Arc::new(state));
    }

    /// Entry count of the newest segment when it is hot, else `0`.
    pub(crate) fn newest_hot_len(&self) -> usize {
        match self.state.load().segments.last().map(Arc::as_ref) {
            Some(Segment::Hot(hot)) => hot.len(),
            _ => 0,
        }
    }

    /// Next id for a segment or its on-disk file, advancing the counter.
    pub(crate) fn alloc_segment_id(&self) -> u64 {
        self.next_segment_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    /// Removes `source` from every future [`Self::search`] result: it has no
    /// live entry any more. Its physical entries stay in their segments
    /// until a merge drops them.
    pub(crate) fn tombstone(&self, source: SourceRef) {
        let key = source_key(source);
        if !self.state.load().live.contains_key(&key) {
            return;
        }
        let mut state = (**self.state.load()).clone();
        state.remove_live(&key);
        self.state.store(Arc::new(state));
    }

    /// Segment count (hot + frozen).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.state.load().segments.len()
    }

    /// Live (searchable) source count.
    #[cfg(test)]
    pub(crate) fn live_len(&self) -> usize {
        self.state.load().live.len()
    }

    /// Real resident bytes: each segment's measured footprint plus the live
    /// map.
    pub(crate) fn measured_bytes(&self) -> usize {
        let state = self.state.load();
        state
            .segments
            .iter()
            .map(|segment| segment.measured_bytes())
            .sum::<usize>()
            + state.live.len()
                * (std::mem::size_of::<SourceKey>() + std::mem::size_of::<(u64, usize)>())
                * 2
    }

    /// Freeze path: if the newest segment is a hot segment with at least
    /// `min_len` entries, build it into a frozen segment — persisted under
    /// `path` when given, resident only otherwise — and swap it in under the
    /// same id (its live entries stay valid). `Ok(false)` when there is
    /// nothing to freeze.
    ///
    /// # Errors
    /// Returns whatever [`FrozenSegment::build`] returns; the hot segment is
    /// left untouched on error.
    pub(crate) fn freeze_newest_hot(
        &self,
        dims: u32,
        similarity: Similarity,
        scalar: GraphScalar,
        path: Option<&Path>,
    ) -> Result<bool, VectorError> {
        self.freeze_hot_at_least(1, dims, similarity, scalar, path)
    }

    /// [`Self::freeze_newest_hot`] with a minimum size.
    ///
    /// # Errors
    /// See [`Self::freeze_newest_hot`].
    pub(crate) fn freeze_hot_at_least(
        &self,
        min_len: usize,
        dims: u32,
        similarity: Similarity,
        scalar: GraphScalar,
        path: Option<&Path>,
    ) -> Result<bool, VectorError> {
        let current = self.state.load_full();
        let Some(Segment::Hot(hot)) = current.segments.last().map(Arc::as_ref) else {
            return Ok(false);
        };
        if hot.len() == 0 || hot.len() < min_len {
            return Ok(false);
        }
        let vectors = |i: usize| Ok(&hot.vectors[i]);
        let frozen = match path {
            Some(path) => {
                FrozenSegment::build(hot.entries.clone(), vectors, dims, similarity, scalar, path)?
            }
            None => FrozenSegment::build_in_memory(
                hot.entries.clone(),
                vectors,
                dims,
                similarity,
                scalar,
            )?,
        };
        let mut state = (*current).clone();
        let segments = Arc::make_mut(&mut state.segments);
        segments.pop();
        segments.push(Arc::new(Segment::Frozen(frozen)));
        self.state.store(Arc::new(state));
        Ok(true)
    }

    /// The frozen segments to merge next, oldest first, or `None`:
    /// segments that are at least half dead (rebound or retired entries) go
    /// first, rewritten with only their live entries (Lucene's
    /// deletes-aware merging); otherwise up to [`MERGE_FACTOR`] segments of
    /// the lowest full size tier. A merge never builds more than
    /// `max_entries` live entries (the build budget): a tier too
    /// large to merge stays as it is.
    pub(crate) fn merge_candidates(
        &self,
        base_size: usize,
        max_entries: usize,
    ) -> Option<Vec<u64>> {
        let state = self.state.load();
        let mut dead_heavy = Vec::new();
        let mut tiers: std::collections::BTreeMap<u32, Vec<u64>> =
            std::collections::BTreeMap::new();
        for (segment, id) in state.segments.iter().zip(state.ids.iter()) {
            if let Segment::Frozen(frozen) = segment.as_ref() {
                let size = frozen.entries.len().max(1);
                let live = state.live_counts.get(id).copied().unwrap_or(0);
                if live * 2 <= size {
                    dead_heavy.push(*id);
                    continue;
                }
                let mut tier = 0u32;
                let mut bound = base_size.max(1) * MERGE_FACTOR;
                while live >= bound {
                    tier += 1;
                    bound = bound.saturating_mul(MERGE_FACTOR);
                }
                tiers.entry(tier).or_default().push(*id);
            }
        }
        let live_of = |id: &u64| state.live_counts.get(id).copied().unwrap_or(0);
        let mut budgeted = |ids: Vec<u64>| -> Vec<u64> {
            let mut total = 0usize;
            ids.into_iter()
                .take(MERGE_FACTOR)
                .take_while(|id| {
                    total = total.saturating_add(live_of(id));
                    total <= max_entries
                })
                .collect()
        };
        if !dead_heavy.is_empty() {
            let picked = budgeted(dead_heavy);
            return (!picked.is_empty()).then_some(picked);
        }
        tiers
            .into_values()
            .filter(|ids| ids.len() >= MERGE_FACTOR)
            .map(&mut budgeted)
            .find(|picked| picked.len() >= MERGE_FACTOR)
    }

    /// The live entries held by the segments `ids`, in segment order.
    pub(crate) fn live_entries_in(&self, ids: &[u64]) -> Vec<SegmentEntry> {
        let state = self.state.load();
        let mut out = Vec::new();
        for (segment, id) in state.segments.iter().zip(state.ids.iter()) {
            if !ids.contains(id) {
                continue;
            }
            for (index, entry) in segment.entries().iter().enumerate() {
                if state.live.get(&source_key(entry.source)) == Some(&(*id, index)) {
                    out.push(entry.clone());
                }
            }
        }
        out
    }

    /// Replace the segments `ids` (all still present) by `merged` (`None`
    /// when they hold no live entry), which
    /// holds exactly their live entries ([`Self::live_entries_in`]) in that
    /// order. Entries rebound or retired since are left to the live map, so
    /// a concurrent absorb is never undone. Whoever publishes the result
    /// supersedes the replaced segments ([`Self::supersede_absent_from`]);
    /// a discarded result must not delete files its source still uses.
    /// Returns `false` (and changes nothing) when a segment is gone.
    pub(crate) fn replace_merged(&self, ids: &[u64], merged: Option<Segment>) -> bool {
        let current = self.state.load_full();
        if !ids.iter().all(|id| current.ids.contains(id)) {
            return false;
        }
        let merged_id = self.alloc_segment_id();
        let mut state = (*current).clone();
        for (index, entry) in merged.iter().flat_map(Segment::entries).enumerate() {
            let key = source_key(entry.source);
            if state.live.get(&key).is_some_and(|(id, _)| ids.contains(id)) {
                state.set_live(key, merged_id, index);
            }
        }
        let mut segments = Vec::with_capacity(current.segments.len());
        let mut new_ids = Vec::with_capacity(current.ids.len());
        // `None`: every entry was dead, the segments simply go.
        let mut merged = merged.map(Arc::new);
        for (segment, id) in current.segments.iter().zip(current.ids.iter()) {
            if ids.contains(id) {
                if let Some(merged) = merged.take() {
                    segments.push(merged);
                    new_ids.push(merged_id);
                }
                continue;
            }
            segments.push(Arc::clone(segment));
            new_ids.push(*id);
        }
        for id in ids {
            state.live_counts.remove(id);
        }
        state.segments = Arc::new(segments);
        state.ids = Arc::new(new_ids);
        self.state.store(Arc::new(state));
        true
    }

    /// Reconcile reopened segments with the space's current bindings
    ///: `current` maps each source to its bound `(slot, value
    /// hash)`. An entry stays live only if it is its source's newest entry
    /// and matches the binding; segments left without a live entry are
    /// dropped and their files superseded. Returns the bindings no segment
    /// covers, which the caller decodes.
    pub(crate) fn reconcile(&self, current: &[SegmentEntry]) -> Vec<SegmentEntry> {
        let wanted: std::collections::HashMap<SourceKey, (u64, u64)> = current
            .iter()
            .map(|entry| (source_key(entry.source), (entry.slot, entry.value_hash)))
            .collect();
        let mut state = (**self.state.load()).clone();
        let outdated: Vec<SourceKey> = state
            .live
            .iter()
            .filter(|(key, (id, index))| {
                let entry = state
                    .ids
                    .iter()
                    .position(|candidate| candidate == id)
                    .and_then(|at| state.segments[at].entries().get(*index));
                entry.is_none_or(|entry| wanted.get(*key) != Some(&(entry.slot, entry.value_hash)))
            })
            .map(|(key, _)| *key)
            .collect();
        for key in &outdated {
            state.remove_live(key);
        }
        let mut segments = Vec::with_capacity(state.segments.len());
        let mut ids = Vec::with_capacity(state.ids.len());
        for (segment, id) in state.segments.iter().zip(state.ids.iter()) {
            if state.live_counts.get(id).copied().unwrap_or(0) == 0 {
                if let Segment::Frozen(frozen) = segment.as_ref() {
                    frozen.supersede();
                }
                state.live_counts.remove(id);
                continue;
            }
            segments.push(Arc::clone(segment));
            ids.push(*id);
        }
        state.segments = Arc::new(segments);
        state.ids = Arc::new(ids);
        let missing = current
            .iter()
            .filter(|entry| !state.live.contains_key(&source_key(entry.source)))
            .cloned()
            .collect();
        self.state.store(Arc::new(state));
        missing
    }

    /// Supersede every segment of this set that `kept` no longer holds:
    /// the publisher of a merge (or the discarder of a lost one) releases
    /// exactly the files nobody newer uses.
    pub(crate) fn supersede_absent_from(&self, kept: &SegmentSet) {
        let kept = kept.state.load();
        for segment in self.state.load().segments.iter() {
            if let Segment::Frozen(frozen) = segment.as_ref() {
                if !kept
                    .segments
                    .iter()
                    .any(|other| Arc::ptr_eq(other, segment))
                {
                    frozen.supersede();
                }
            }
        }
    }

    /// Frozen segment count.
    pub(crate) fn frozen_count(&self) -> usize {
        self.state
            .load()
            .segments
            .iter()
            .filter(|segment| matches!(segment.as_ref(), Segment::Frozen(_)))
            .count()
    }

    /// Frozen segments counted by the scalar they were built with.
    pub(crate) fn scalar_counts(&self) -> std::collections::BTreeMap<GraphScalar, usize> {
        let mut counts = std::collections::BTreeMap::new();
        for segment in self.state.load().segments.iter() {
            if let Segment::Frozen(frozen) = segment.as_ref() {
                *counts.entry(frozen.manifest.scalar).or_default() += 1;
            }
        }
        counts
    }

    /// Mark every persisted segment's file for deletion when its last holder
    /// drops (the whole set was replaced by a rebuild).
    pub(crate) fn supersede_all(&self) {
        for segment in self.state.load().segments.iter() {
            if let Segment::Frozen(frozen) = segment.as_ref() {
                frozen.supersede();
            }
        }
    }

    /// Per-segment gather, then a **global** merge across every segment
    /// (never a per-segment top-k concatenated). A gathered entry counts only
    /// if it is its source's live entry, so a superseded or retired vector
    /// can never surface, and reranking always uses the current one.
    ///
    /// An owner set ([`Candidates::Owners`]) is applied during each
    /// segment's gather together with liveness, so every gathered entry is a
    /// live candidate and a selective filter does not empty the gather. A
    /// point check ([`Candidates::Check`]) runs on the reranked entries in
    /// rank order and stops once `k` pass: the top `k` is the one checking
    /// every gathered entry first gives, with about `k` checks instead of
    /// one per gathered entry.
    ///
    /// Returns the deduped, filtered candidate count alongside the reranked
    /// top-`k` — the caller's degradation contract (fall back to an exact
    /// scan when ANN confidence is too low) is defined over that pre-rerank
    /// count, not the post-truncate result length. Under a point check the
    /// count stops at `k` once `k` pass (the contract only asks whether
    /// fewer than `k` do).
    ///
    /// # Errors
    /// Propagates whatever `rerank` returns for a resolved candidate.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "searches pass their walk to `search_walking`")
    )]
    pub(crate) fn search(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        similarity: Similarity,
        candidates: Candidates<'_>,
        rerank: impl Fn(&SegmentEntry) -> Result<ScoredSource, VectorError>,
    ) -> Result<(usize, Vec<ScoredSource>), VectorError> {
        self.search_walking(
            query,
            k,
            ef,
            similarity,
            candidates,
            GraphWalk::Usearch,
            rerank,
        )
    }

    /// [`Self::search`] walking each frozen graph with `walk`.
    ///
    /// # Errors
    /// As [`Self::search`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn search_walking(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        similarity: Similarity,
        candidates: Candidates<'_>,
        walk: GraphWalk,
        rerank: impl Fn(&SegmentEntry) -> Result<ScoredSource, VectorError>,
    ) -> Result<(usize, Vec<ScoredSource>), VectorError> {
        let state = self.state.load_full();
        if state.segments.is_empty() || k == 0 {
            return Ok((0, Vec::new()));
        }
        let gather_k = ef.max(k);
        let deferred = matches!(candidates, Candidates::Check(_));
        // Phase timings, emitted only when the
        // `rushdb_vector::search` debug target is enabled.
        let profile = tracing::enabled!(target: "rushdb_vector::search", tracing::Level::DEBUG);
        let mut profile_gather = [(0usize, 0usize, std::time::Duration::ZERO); 2];
        let mut resolved: Vec<&SegmentEntry> = Vec::new();
        for (segment, id) in state.segments.iter().zip(state.ids.iter()) {
            let started = profile.then(std::time::Instant::now);
            let live = |index: usize, entry: &SegmentEntry| {
                state.live.get(&source_key(entry.source)) == Some(&(*id, index))
            };
            let in_walk = |index: usize| {
                segment
                    .entries()
                    .get(index)
                    // The owner set rejects most positions of a selective
                    // filter and costs less than the live map's lookup.
                    .is_some_and(|entry| candidates.admits(entry.source) && live(index, entry))
            };
            let admit: Option<&dyn Fn(usize) -> bool> =
                matches!(candidates, Candidates::Owners { .. }).then_some(&in_walk);
            let gathered = segment.gather(query, gather_k, gather_k, similarity, admit, walk);
            if let Some(started) = started {
                let kind = usize::from(matches!(**segment, Segment::Frozen(_)));
                profile_gather[kind].0 += 1;
                profile_gather[kind].1 += segment.entries().len();
                profile_gather[kind].2 += started.elapsed();
            }
            for index in gathered {
                let Some(entry) = segment.entries().get(index) else {
                    continue;
                };
                if live(index, entry) && (deferred || candidates.admits(entry.source)) {
                    resolved.push(entry);
                }
            }
        }
        let mut candidate_count = resolved.len();
        let rerank_started = profile.then(std::time::Instant::now);
        let mut out: Vec<ScoredSource> = resolved
            .into_iter()
            .map(&rerank)
            .collect::<Result<_, _>>()?;
        if let Some(started) = rerank_started {
            let [hot, frozen] = profile_gather;
            tracing::debug!(
                target: "rushdb_vector::search",
                hot_segments = hot.0,
                hot_entries = hot.1,
                hot_gather_us = hot.2.as_micros(),
                frozen_segments = frozen.0,
                frozen_entries = frozen.1,
                frozen_gather_us = frozen.2.as_micros(),
                reranked = out.len(),
                rerank_us = started.elapsed().as_micros(),
                "segment search"
            );
        }
        // Deterministic order: score descending, then the canonical source
        // key.
        out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| source_key(a.source).cmp(&source_key(b.source)))
        });
        if deferred {
            let mut admitted = 0;
            out.retain(|hit| {
                if admitted < k && candidates.admits(hit.source) {
                    admitted += 1;
                    true
                } else {
                    false
                }
            });
            candidate_count = admitted;
        }
        out.truncate(k);
        Ok((candidate_count, out))
    }
}

impl Default for SegmentSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok<'a>(
        vectors: &'a [Vec<f32>],
    ) -> impl Fn(usize) -> Result<&'a Vec<f32>, VectorError> + Sync + 'a {
        |i| Ok(&vectors[i])
    }

    impl FrozenSegment {
        fn entries_for_test(&self) -> &[SegmentEntry] {
            &self.entries
        }
    }
    use rushdb_types::ids::OwnerKind;

    /// Two well-separated clusters, matching `ann_recall.rs`'s fixture shape,
    /// so an exact top-k is unambiguous.
    #[expect(
        clippy::cast_precision_loss,
        reason = "test fixture jitter is derived from a small grid index and only needs approximate f32 resolution"
    )]
    fn clustered(n: u64) -> Vec<Vec<f32>> {
        (0..n)
            .map(|i| {
                let jitter = ((i * 37) % 100) as f32 / 100.0 - 0.5;
                if i % 2 == 0 {
                    vec![0.9 + jitter * 0.05, 0.1 + jitter * 0.05]
                } else {
                    vec![0.1 + jitter * 0.05, 0.9 + jitter * 0.05]
                }
            })
            .collect()
    }

    fn source_for(ord: u64) -> SourceRef {
        SourceRef {
            kind: OwnerKind::Record,
            owner_ord: ord,
            pid: 1,
            elem: 0,
        }
    }

    fn value_hash_of(vector: &[f32]) -> u64 {
        let mut hash = blake3::Hasher::new();
        for v in vector {
            hash.update(&v.to_le_bytes());
        }
        let digest = hash.finalize();
        u64::from_le_bytes(digest.as_bytes()[..8].try_into().unwrap())
    }

    fn entries_for(
        vectors: &[Vec<f32>],
        slot_offset: u64,
        source_offset: u64,
    ) -> Vec<SegmentEntry> {
        vectors
            .iter()
            .enumerate()
            .map(|(i, v)| SegmentEntry {
                slot: slot_offset + i as u64,
                source: source_for(source_offset + i as u64),
                value_hash: value_hash_of(v),
            })
            .collect()
    }

    /// Canonical-vector lookup by slot, standing in for the store read a
    /// production rerank closure would do (`emb_vector_key` + decode).
    struct CanonicalStore(HashMap<u64, Vec<f32>>);

    impl CanonicalStore {
        fn new() -> Self {
            CanonicalStore(HashMap::new())
        }

        fn insert_all(&mut self, entries: &[SegmentEntry], vectors: &[Vec<f32>]) {
            for (entry, vector) in entries.iter().zip(vectors) {
                self.0.insert(entry.slot, vector.clone());
            }
        }

        #[expect(
            clippy::unnecessary_wraps,
            reason = "matches SegmentSet::search's rerank callback signature, which must return Result for real production rerank closures that read the canonical store"
        )]
        fn rerank(
            &self,
            query: &[f32],
            similarity: Similarity,
            entry: &SegmentEntry,
        ) -> Result<ScoredSource, VectorError> {
            let vector = self
                .0
                .get(&entry.slot)
                .expect("canonical vector for slot (test store is populated for every entry)");
            Ok(ScoredSource {
                source: entry.source,
                score: crate::score(query, vector, similarity),
                value_hash: entry.value_hash,
            })
        }
    }

    fn exact_top_k(vectors: &[Vec<f32>], query: &[f32], k: usize) -> Vec<usize> {
        let mut scored: Vec<(f32, usize)> = vectors
            .iter()
            .enumerate()
            .map(|(i, v)| (crate::score(query, v, Similarity::Cosine), i))
            .collect();
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        scored.into_iter().take(k).map(|(_, i)| i).collect()
    }

    #[test]
    fn single_frozen_segment_matches_exact_oracle() {
        // The 1-segment case must behave like today's single-generation path
        // (no behavior change) — recall parity against the exact oracle,
        // same discipline `ann_recall.rs` applies to `HnswProvider`.
        let dir = tempfile::tempdir().unwrap();
        let vectors = clustered(64);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);

        let frozen = FrozenSegment::build(
            entries,
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &dir.path().join("seg0"),
        )
        .unwrap();
        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(frozen)));

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert_eq!(approx.len(), 8);
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(overlap >= 7, "recall too low: {overlap}/8");
        assert_eq!(approx[0].source.owner_ord, exact[0] as u64);
    }

    #[test]
    fn concurrent_searches_with_different_ef_do_not_interfere() {
        // C9 (cloud-capacity F11): `ef` used to be applied by mutating the
        // shared index's expansion per query — a race between concurrent
        // queries. A query's result must depend only on its own (query, k,
        // ef), never on what other threads search concurrently: every
        // concurrent result must equal the same search run alone.
        let dir = tempfile::tempdir().unwrap();
        let vectors = clustered(64);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);
        let frozen = FrozenSegment::build(
            entries,
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &dir.path().join("seg0"),
        )
        .unwrap();
        let set = Arc::new(SegmentSet::new());
        set.push(Arc::new(Segment::Frozen(frozen)));
        let store = Arc::new(store);
        let search = |set: &SegmentSet, store: &CanonicalStore, worker: u8, ef: usize| {
            let query = [0.92_f32, 0.08 + f32::from(worker) * 0.01];
            let (_, hits) = set
                .search(
                    &query,
                    4,
                    ef,
                    Similarity::Cosine,
                    Candidates::All,
                    |entry| store.rerank(&query, Similarity::Cosine, entry),
                )
                .unwrap();
            hits.iter()
                .map(|hit| hit.source.owner_ord)
                .collect::<Vec<_>>()
        };
        let expected: Vec<(Vec<u64>, Vec<u64>)> = (0..8u8)
            .map(|worker| {
                (
                    search(&set, &store, worker, 4),
                    search(&set, &store, worker, 64),
                )
            })
            .collect();
        let expected = Arc::new(expected);
        let workers: Vec<_> = (0..8u8)
            .map(|worker| {
                let (set, store, expected) =
                    (Arc::clone(&set), Arc::clone(&store), Arc::clone(&expected));
                std::thread::spawn(move || {
                    for round in 0..50u8 {
                        let (narrow, wide) = &expected[usize::from(worker)];
                        if (worker + round) % 2 == 0 {
                            assert_eq!(&search(&set, &store, worker, 4), narrow);
                        } else {
                            assert_eq!(&search(&set, &store, worker, 64), wide);
                        }
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    /// A point check runs on reranked hits in rank order: the top `k` and
    /// the count the confidence rule reads are those of checking every
    /// gathered entry first (here every entry is gathered, so the reference
    /// is the brute-force ranking of the passing sources), with no more
    /// checks than it takes to find `k` passing hits.
    #[test]
    fn a_point_check_on_ranked_hits_returns_the_eagerly_checked_top_k() {
        let vectors = noise(60, 8, 11);
        let set = SegmentSet::new();
        for (part, range) in [(0usize, 0..30usize), (1, 30..60)] {
            let entries = entries_for(
                &vectors[range.clone()],
                range.start as u64,
                range.start as u64,
            );
            let frozen = FrozenSegment::build_in_memory(
                entries,
                ok(&vectors[range]),
                8,
                Similarity::Cosine,
                NEW_GRAPH_SCALAR,
            )
            .unwrap();
            set.push(Arc::new(Segment::Frozen(frozen)));
            assert_eq!(set.state.load().segments.len(), part + 1);
        }
        let mut store = CanonicalStore::new();
        store.insert_all(&entries_for(&vectors, 0, 0), &vectors);
        let query = noise(1, 8, 99).remove(0);
        let reference = |passes: &(dyn Fn(u64) -> bool + Sync), k: usize| {
            let mut hits: Vec<ScoredSource> = entries_for(&vectors, 0, 0)
                .iter()
                .filter(|entry| passes(entry.source.owner_ord))
                .map(|entry| store.rerank(&query, Similarity::Cosine, entry).unwrap())
                .collect();
            let passing = hits.len();
            hits.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap()
                    .then_with(|| source_key(a.source).cmp(&source_key(b.source)))
            });
            hits.truncate(k);
            (passing, hits)
        };
        let filters: [(&str, &(dyn Fn(u64) -> bool + Sync)); 3] = [
            ("every source", &|_| true),
            ("every third rejected", &|ord| ord % 3 != 0),
            ("four pass", &|ord| ord % 15 == 4),
        ];
        for (name, passes) in filters {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let check = |source: SourceRef| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                passes(source.owner_ord)
            };
            let k = 6;
            let (count, hits) = set
                .search(
                    &query,
                    k,
                    64,
                    Similarity::Cosine,
                    Candidates::Check(&check),
                    |entry| store.rerank(&query, Similarity::Cosine, entry),
                )
                .unwrap();
            let (passing, expected) = reference(passes, k);
            let ids = |hits: &[ScoredSource]| {
                hits.iter()
                    .map(|hit| (hit.source.owner_ord, hit.score.to_bits()))
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&hits), ids(&expected), "{name}");
            assert_eq!(count, passing.min(k), "{name}");
            // The confidence rule (`count < k`) decides as with every
            // gathered entry checked.
            assert_eq!(count < k, passing < k, "{name}");
            let calls = calls.into_inner();
            if passing >= k {
                assert!(calls < vectors.len(), "{name}: {calls} checks");
            }
        }
    }

    /// Pseudo-random unit-ish vectors (xorshift): no structure for the
    /// graph to exploit, so the walk breadth shows in what is visited.
    #[expect(clippy::cast_precision_loss, reason = "a test distribution")]
    fn noise(n: usize, dims: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                (0..dims)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5
                    })
                    .collect()
            })
            .collect()
    }

    /// Recall@10 of the filtered walk against the exact top 10 of the
    /// admitted vectors, at a breadth of `ef`, for owner sets admitting
    /// `percent` of the positions (a fixed hash, so uncorrelated with the
    /// query).
    #[expect(clippy::cast_precision_loss, reason = "a ratio of small test counts")]
    fn filtered_walk_recall(
        frozen: &FrozenSegment,
        vectors: &[Vec<f32>],
        queries: &[Vec<f32>],
        percent: u64,
        ef: usize,
    ) -> (f64, crate::filtered_walk::WalkStats) {
        let admitted =
            |at: usize| ((at as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) % 100 < percent;
        let mut found = 0usize;
        let mut stats = crate::filtered_walk::WalkStats::default();
        for query in queries {
            let mut want: Vec<(f32, usize)> = (0..vectors.len())
                .filter(|at| admitted(*at))
                .map(|at| (crate::score(query, &vectors[at], Similarity::Cosine), at))
                .collect();
            want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            want.truncate(10);
            let (keys, walked) = crate::filtered_walk::gather(
                &frozen.index,
                query,
                Similarity::Cosine,
                frozen.manifest.scalar.breadth(10, ef),
                &admitted,
            );
            assert!(
                keys.iter().all(|at| admitted(*at)),
                "{percent}%: a rejected key"
            );
            stats.measured += walked.measured;
            stats.checked += walked.checked;
            stats.bridged += walked.bridged;
            let mut got: Vec<(f32, usize)> = keys
                .into_iter()
                .map(|at| (crate::score(query, &vectors[at], Similarity::Cosine), at))
                .collect();
            got.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            got.truncate(10);
            found += got
                .iter()
                .filter(|hit| want.iter().any(|w| w.1 == hit.1))
                .count();
        }
        (found as f64 / (queries.len() * 10) as f64, stats)
    }

    /// The filtered walk finds the admitted neighbours of a query across
    /// middling selectivities, measures only admitted vectors, and checks
    /// each position against the filter at most once.
    #[test]
    fn a_filtered_walk_keeps_recall_measuring_only_admitted_vectors() {
        let vectors = noise(6_000, 16, 11);
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            16,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let queries = noise(30, 16, 123);
        for percent in [5, 10, 20, 40] {
            let (recall, stats) = filtered_walk_recall(&frozen, &vectors, &queries, percent, 64);
            assert!(recall >= 0.9, "{percent}%: recall@10 {recall}");
            assert!(
                stats.checked <= queries.len() * vectors.len(),
                "{percent}%: {} checks",
                stats.checked
            );
            // Each admitted position is measured at most once per query:
            // never more distances than an exact scan of them.
            let admitted = (0..vectors.len())
                .filter(|at| {
                    ((*at as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) % 100 < percent
                })
                .count();
            assert!(
                stats.measured <= queries.len() * admitted,
                "{percent}%: {} measured",
                stats.measured
            );
        }
    }

    /// An owner set admitting a few tight clusters apart from each other
    /// (a filter correlated with the vectors) is found in every cluster,
    /// not only in the one nearest the walk's unfiltered seeds.
    #[test]
    #[expect(clippy::cast_precision_loss, reason = "a ratio of small test counts")]
    fn a_filtered_walk_reaches_every_admitted_cluster() {
        const CLUSTERS: usize = 20;
        let centroids = noise(CLUSTERS, 16, 31);
        let vectors: Vec<Vec<f32>> = noise(8_000, 16, 37)
            .into_iter()
            .enumerate()
            .map(|(at, offset)| {
                let centroid = &centroids[at % CLUSTERS];
                centroid
                    .iter()
                    .zip(offset)
                    .map(|(c, o)| c + o * 0.1)
                    .collect()
            })
            .collect();
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            16,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let queries = noise(30, 16, 41);
        for clusters in [2, 4, 8] {
            let admitted = |at: usize| at % CLUSTERS < clusters;
            let mut found = 0usize;
            for query in &queries {
                let mut want: Vec<(f32, usize)> = (0..vectors.len())
                    .filter(|at| admitted(*at))
                    .map(|at| (crate::score(query, &vectors[at], Similarity::Cosine), at))
                    .collect();
                want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                want.truncate(10);
                let (keys, _) = crate::filtered_walk::gather(
                    &frozen.index,
                    query,
                    Similarity::Cosine,
                    frozen.manifest.scalar.breadth(10, 64),
                    &admitted,
                );
                assert!(keys.iter().all(|at| admitted(*at)));
                let mut got: Vec<(f32, usize)> = keys
                    .into_iter()
                    .map(|at| (crate::score(query, &vectors[at], Similarity::Cosine), at))
                    .collect();
                got.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
                got.truncate(10);
                found += got
                    .iter()
                    .filter(|hit| want.iter().any(|w| w.1 == hit.1))
                    .count();
            }
            let recall = found as f64 / (queries.len() * 10) as f64;
            assert!(recall >= 0.9, "{clusters} clusters: recall@10 {recall}");
        }
    }

    /// At the smallest breadth, on points around a circle where admitted
    /// positions lie ten apart, the walk still gathers each query's two
    /// nearest admitted points: seeding it must not cut the bridges the
    /// walk crosses rejected points by.
    #[test]
    #[expect(clippy::cast_precision_loss, reason = "angles of small test counts")]
    fn a_narrow_filtered_walk_still_bridges_to_the_nearest_admitted_points() {
        let vectors: Vec<Vec<f32>> = (0..1_000)
            .map(|i| {
                let angle = i as f32 * 6.2 / 1_000.0;
                vec![angle.cos(), angle.sin()]
            })
            .collect();
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let admitted = |at: usize| at.is_multiple_of(10) && !at.is_multiple_of(100);
        for step in 0..40 {
            let angle = step as f32 * 6.2 / 40.0 + 0.003;
            let query = vec![angle.cos(), angle.sin()];
            let mut want: Vec<(f32, usize)> = (0..vectors.len())
                .filter(|at| admitted(*at))
                .map(|at| (crate::score(&query, &vectors[at], Similarity::Cosine), at))
                .collect();
            want.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            want.truncate(2);
            let (keys, _) = crate::filtered_walk::gather(
                &frozen.index,
                &query,
                Similarity::Cosine,
                frozen.manifest.scalar.breadth(2, 2),
                &admitted,
            );
            let mut got: Vec<(f32, usize)> = keys
                .into_iter()
                .map(|at| (crate::score(&query, &vectors[at], Similarity::Cosine), at))
                .collect();
            got.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            got.truncate(2);
            assert_eq!(got, want, "query at {angle}");
        }
    }

    /// An owner set the graph barely reaches still returns only admitted
    /// positions, and an empty one returns none.
    #[test]
    fn a_filtered_walk_over_a_tiny_owner_set_returns_only_its_owners() {
        let vectors = noise(2_000, 8, 5);
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            8,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let query = noise(1, 8, 77).remove(0);
        let few = |at: usize| matches!(at, 3 | 1_234 | 1_999);
        let (keys, _) =
            crate::filtered_walk::gather(&frozen.index, &query, Similarity::Cosine, 10, &few);
        assert!(keys.len() <= 3);
        assert!(keys.iter().all(|at| few(*at)));
        let (none, stats) =
            crate::filtered_walk::gather(&frozen.index, &query, Similarity::Cosine, 10, &|_| false);
        assert!(none.is_empty());
        assert_eq!(stats.measured, 0);
        // Through `gather_walking`, a walk without an owner set is the
        // graph's own search.
        assert_eq!(
            frozen.gather_walking(&query, 4, 16, Similarity::Cosine, None, GraphWalk::Filtered),
            frozen.gather(&query, 4, 16, None)
        );
    }

    /// The per-query `ef` decides the graph walk: a smaller `ef` visits
    /// fewer nodes, a larger one more, each counted by the filter the walk
    /// consults for every candidate it considers.
    #[test]
    fn an_i8_graph_walks_at_least_16_and_a_quarter_wider() {
        for (ef, i8) in [
            (1, 17),
            (16, 32),
            (32, 48),
            (64, 80),
            (128, 160),
            (256, 320),
        ] {
            assert_eq!(GraphScalar::I8.breadth(1, ef), i8, "ef {ef}");
            assert_eq!(GraphScalar::F16.breadth(1, ef), ef, "ef {ef}");
        }
        // `k` above the breadth still gathers `k`.
        assert_eq!(GraphScalar::I8.breadth(500, 128), 500);
    }

    #[test]
    fn the_walk_follows_the_requested_ef() {
        let vectors = noise(4_000, 16, 7);
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            16,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let visited = |ef: usize| {
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let admit = |_: usize| {
                calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                true
            };
            let mut total = 0;
            for query in noise(20, 16, 99) {
                calls.store(0, std::sync::atomic::Ordering::Relaxed);
                let found = frozen.gather(&query, 10, ef, Some(&admit));
                assert_eq!(found.len(), NEW_GRAPH_SCALAR.breadth(10, ef));
                total += calls.load(std::sync::atomic::Ordering::Relaxed);
            }
            total
        };
        let (narrow, default, wide) = (visited(16), visited(128), visited(512));
        assert!(narrow < default, "ef 16 visited {narrow}, ef 128 {default}");
        assert!(default < wide, "ef 128 visited {default}, ef 512 {wide}");
    }

    /// The default `ef` (128) walks exactly what a search did when the
    /// breadth was fixed when the index was opened: 128 on an F16 graph,
    /// [`GraphScalar::breadth`]'s wider walk on an I8 one.
    #[test]
    fn the_default_ef_walks_as_the_fixed_breadth_did() {
        let vectors = noise(4_000, 16, 11);
        let frozen = FrozenSegment::build_in_memory(
            entries_for(&vectors, 0, 0),
            ok(&vectors),
            16,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let fixed = usearch::Index::new(&usearch::IndexOptions {
            expansion_search: 128,
            ..usearch_options(16, Similarity::Cosine, NEW_GRAPH_SCALAR)
        })
        .unwrap();
        let buffer = frozen.buffer.as_ref().unwrap();
        // SAFETY: `buffer` outlives `fixed`, which is dropped first.
        unsafe { fixed.view_from_buffer(buffer) }.unwrap();
        for query in noise(30, 16, 5) {
            for k in [1usize, 10, 128] {
                let old: Vec<usize> = fixed
                    .search(&query, NEW_GRAPH_SCALAR.breadth(k, 128))
                    .unwrap()
                    .keys
                    .into_iter()
                    .map(|key| usize::try_from(key).unwrap())
                    .collect();
                assert_eq!(frozen.gather(&query, k, 128, None), old, "k {k}");
            }
        }
        drop(fixed);
    }

    /// A segment persisted before 3.0.14 (an F16 graph, a manifest without
    /// `scalar`) reopens as F16 and gathers exactly what that graph gathers
    /// at the requested breadth; new segments record the default scalar.
    #[test]
    fn a_segment_built_before_3_0_14_opens_and_searches_as_f16() {
        let dims = 16u32;
        let vectors = noise(2_000, dims as usize, 31);
        let entries = entries_for(&vectors, 0, 0);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg-0.usearch");
        // Written as 3.0.13 wrote it.
        let old = usearch::Index::new(&usearch_options(dims, Similarity::Cosine, GraphScalar::F16))
            .unwrap();
        old.reserve(vectors.len()).unwrap();
        for (key, vector) in vectors.iter().enumerate() {
            old.add(key as u64, vector).unwrap();
        }
        old.save(&path.to_string_lossy()).unwrap();
        let mut manifest = serde_json::to_value(SegmentManifest {
            format_version: SEGMENT_FORMAT_VERSION,
            input_fingerprint: segment_fingerprint(&entries),
            entries: entries.len(),
            dims,
            scalar: GraphScalar::F16,
        })
        .unwrap();
        manifest.as_object_mut().unwrap().remove("scalar");
        std::fs::write(
            manifest_path_for(&path),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(entries_path_for(&path), encode_entries(&entries)).unwrap();

        let reopened = FrozenSegment::open(&path, dims, Similarity::Cosine)
            .unwrap()
            .expect("a pre-3.0.14 segment opens");
        assert_eq!(reopened.manifest().scalar, GraphScalar::F16);
        for query in noise(20, dims as usize, 77) {
            for (k, ef) in [(10usize, 16usize), (10, 128), (128, 64)] {
                let want: Vec<usize> = old
                    .search(&query, k.max(ef))
                    .unwrap()
                    .keys
                    .into_iter()
                    .map(|key| usize::try_from(key).unwrap())
                    .collect();
                assert_eq!(reopened.gather(&query, k, ef, None), want, "k {k} ef {ef}");
            }
        }
        drop(reopened);
        let rebuilt = FrozenSegment::build_in_memory(
            entries,
            ok(&vectors),
            dims,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        assert_eq!(rebuilt.manifest().scalar, NEW_GRAPH_SCALAR);
    }

    /// An index whose older segment is an F16 graph and whose newer one is
    /// I8 (a store built before 3.0.16 that keeps growing) answers from both:
    /// each segment is walked at its own scalar's breadth and the exact
    /// rerank merges them.
    #[test]
    fn an_index_of_f16_and_i8_segments_answers_from_both() {
        let dims = 16u32;
        let older = noise(2_000, dims as usize, 41);
        let newer = noise(2_000, dims as usize, 42);
        let older_entries = entries_for(&older, 0, 0);
        let newer_entries = entries_for(&newer, 2_000, 2_000);
        let mut store = CanonicalStore::new();
        store.insert_all(&older_entries, &older);
        store.insert_all(&newer_entries, &newer);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg-0.usearch");
        let f16 = usearch::Index::new(&usearch_options(dims, Similarity::Cosine, GraphScalar::F16))
            .unwrap();
        f16.reserve(older.len()).unwrap();
        for (key, vector) in older.iter().enumerate() {
            f16.add(key as u64, vector).unwrap();
        }
        f16.save(&path.to_string_lossy()).unwrap();
        drop(f16);
        let manifest = SegmentManifest {
            format_version: SEGMENT_FORMAT_VERSION,
            input_fingerprint: segment_fingerprint(&older_entries),
            entries: older_entries.len(),
            dims,
            scalar: GraphScalar::F16,
        };
        std::fs::write(
            manifest_path_for(&path),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(entries_path_for(&path), encode_entries(&older_entries)).unwrap();
        let old_segment = FrozenSegment::open(&path, dims, Similarity::Cosine)
            .unwrap()
            .expect("the F16 segment opens");
        assert_eq!(old_segment.manifest().scalar, GraphScalar::F16);
        let new_segment = FrozenSegment::build_in_memory(
            newer_entries,
            ok(&newer),
            dims,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        assert_eq!(new_segment.manifest().scalar, GraphScalar::I8);
        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(old_segment)));
        set.push(Arc::new(Segment::Frozen(new_segment)));

        let all: Vec<Vec<f32>> = older.iter().chain(&newer).cloned().collect();
        let (mut hits, mut from_older, mut from_newer) = (0usize, 0usize, 0usize);
        let queries = noise(40, dims as usize, 43);
        for query in &queries {
            let exact = exact_top_k(&all, query, 10);
            let (_, found) = set
                .search(
                    query,
                    10,
                    128,
                    Similarity::Cosine,
                    Candidates::All,
                    |entry| store.rerank(query, Similarity::Cosine, entry),
                )
                .unwrap();
            assert_eq!(found.len(), 10);
            for scored in &found {
                if scored.source.owner_ord < 2_000 {
                    from_older += 1;
                } else {
                    from_newer += 1;
                }
            }
            hits += exact
                .iter()
                .filter(|&&i| found.iter().any(|f| f.source.owner_ord == i as u64))
                .count();
        }
        let wanted = 10 * queries.len();
        assert!(hits * 100 >= wanted * 95, "recall@10 {hits}/{wanted}");
        assert!(
            from_older > 0 && from_newer > 0,
            "older {from_older}, newer {from_newer}"
        );
    }

    #[test]
    fn derived_segment_sets_keep_allocating_fresh_segment_ids() {
        // C9: a set derived from another (every incremental absorb) must
        // continue its id sequence; restarting at 0 made each freeze
        // overwrite the same `seg-0` file.
        let set = SegmentSet::new();
        for _ in 0..3 {
            set.alloc_segment_id();
        }
        let derived = set.fork();
        assert_eq!(derived.alloc_segment_id(), 3);
        assert_eq!(derived.alloc_segment_id(), 4);
        // The fork is independent of the original.
        assert_eq!(set.peek_segment_id(), 3);
    }

    #[test]
    fn in_memory_frozen_segment_matches_exact_oracle_with_no_disk_io() {
        // The in-memory store's shape: no path, no filesystem
        // interaction at all — the provider graph is resident only.
        let vectors = clustered(64);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);

        let frozen = FrozenSegment::build_in_memory(
            entries,
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        assert_eq!(frozen.manifest().entries, 64);
        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(frozen)));

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(overlap >= 7, "recall too low: {overlap}/8");
    }

    #[test]
    fn hot_plus_frozen_segments_merge_globally_against_full_corpus() {
        // Split one corpus across a frozen and a hot segment; recall must
        // hold against the oracle over the FULL corpus, not per segment —
        // this is exactly the "global merge, not per-segment concat" fix
        // the blueprint requires (rev. 1's rejected `flat_map().collect()`).
        let dir = tempfile::tempdir().unwrap();
        let vectors = clustered(64);
        let (frozen_vectors, hot_vectors) = vectors.split_at(32);
        let frozen_entries = entries_for(frozen_vectors, 0, 0);
        let hot_entries = entries_for(hot_vectors, 32, 32);

        let mut store = CanonicalStore::new();
        store.insert_all(&frozen_entries, frozen_vectors);
        store.insert_all(&hot_entries, hot_vectors);

        let frozen = FrozenSegment::build(
            frozen_entries,
            ok(frozen_vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &dir.path().join("seg0"),
        )
        .unwrap();
        let mut hot = HotSegment::new();
        for (entry, vector) in hot_entries.into_iter().zip(hot_vectors) {
            hot.push(entry, vector.clone());
        }

        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(frozen)));
        set.push(Arc::new(Segment::Hot(hot)));

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert_eq!(approx.len(), 8);
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(overlap >= 7, "cross-segment recall too low: {overlap}/8");
    }

    #[test]
    fn rebind_in_newer_segment_supersedes_older_segment() {
        // Same canonical source bound in an older (frozen) segment far from
        // the query, then rebound in a newer (hot) segment close to the
        // query. The newer vector must win — this is the dedup-by-source
        // correctness property the blueprint calls out: a per-segment
        // dense `id` cannot express this, identity must be the canonical
        // `SourceRef`.
        let dir = tempfile::tempdir().unwrap();
        let source = source_for(99);
        let far_vector = vec![-1.0_f32, -1.0];
        let near_vector = vec![1.0_f32, 0.0];

        // Filler so each segment has more than one entry, all far from the
        // query, so `source` is unambiguously the best candidate once (and
        // only once) its near vector is the one considered.
        let filler: Vec<Vec<f32>> = (0..8u8).map(|i| vec![-1.0 - f32::from(i), -1.0]).collect();

        let mut old_vectors = filler.clone();
        old_vectors.push(far_vector.clone());
        let old_entries_filler = entries_for(&filler, 0, 1000);
        let old_entry_source = SegmentEntry {
            slot: 100,
            source,
            value_hash: value_hash_of(&far_vector),
        };
        let mut old_entries = old_entries_filler;
        old_entries.push(old_entry_source);

        let mut new_vectors = filler.clone();
        new_vectors.push(near_vector.clone());
        let new_entries_filler = entries_for(&filler, 2000, 2000);
        let new_entry_source = SegmentEntry {
            slot: 101,
            source,
            value_hash: value_hash_of(&near_vector),
        };
        let mut new_entries = new_entries_filler;
        new_entries.push(new_entry_source);

        let mut store = CanonicalStore::new();
        store.insert_all(&old_entries, &old_vectors);
        store.insert_all(&new_entries, &new_vectors);

        let frozen = FrozenSegment::build(
            old_entries,
            ok(&old_vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &dir.path().join("old"),
        )
        .unwrap();
        let mut hot = HotSegment::new();
        for (entry, vector) in new_entries.into_iter().zip(new_vectors) {
            hot.push(entry, vector);
        }

        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(frozen)));
        set.push(Arc::new(Segment::Hot(hot)));

        let query = [1.0_f32, 0.0];
        let (_, results) = set
            .search(
                &query,
                1,
                16,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source.owner_ord, 99);
        assert!(
            results[0].score > 0.9,
            "expected the rebound (near) vector's score, got {}",
            results[0].score
        );
    }

    #[test]
    fn frozen_segment_persists_and_reopens_via_mmap_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg0");
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);

        let built = FrozenSegment::build(
            entries.clone(),
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &path,
        )
        .unwrap();
        let built_hit = built.gather(&[0.92, 0.08], 4, 16, None);
        assert!(!built_hit.is_empty());

        let reopened = FrozenSegment::open(&path, 2, Similarity::Cosine)
            .unwrap()
            .expect("a complete segment must reopen via mmap view");
        assert_eq!(
            segment_fingerprint(reopened.entries_for_test()),
            segment_fingerprint(&entries),
            "entries come back from the sidecar"
        );
        let reopened_hit = reopened.gather(&[0.92, 0.08], 4, 16, None);
        assert!(!reopened_hit.is_empty());
    }

    #[test]
    fn frozen_segment_is_a_cache_miss_not_an_error_on_a_tampered_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg0");
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);
        FrozenSegment::build(
            entries.clone(),
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &path,
        )
        .unwrap();

        // Entries that no longer match the manifest's fingerprint: the
        // segment is reused only when its sidecars agree.
        let sidecar = entries_path_for(&path);
        let mut bytes = std::fs::read(&sidecar).unwrap();
        bytes[12] ^= 0xff;
        std::fs::write(&sidecar, bytes).unwrap();
        assert!(FrozenSegment::open(&path, 2, Similarity::Cosine)
            .unwrap()
            .is_none());
        // Another dimension is a miss too.
        std::fs::write(&sidecar, encode_entries(&entries)).unwrap();
        assert!(FrozenSegment::open(&path, 3, Similarity::Cosine)
            .unwrap()
            .is_none());
        assert!(FrozenSegment::open(&path, 2, Similarity::Cosine)
            .unwrap()
            .is_some());
    }

    #[test]
    fn frozen_segment_open_of_missing_file_is_a_cache_miss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never-written");
        let reopened = FrozenSegment::open(&path, 2, Similarity::Cosine).unwrap();
        assert!(reopened.is_none());
    }

    #[test]
    fn freeze_newest_hot_persists_it_and_recall_survives_the_swap() {
        let dir = tempfile::tempdir().unwrap();
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);

        let set = SegmentSet::new();
        // No hot segment yet: a no-op, not an error.
        assert!(!set
            .freeze_newest_hot(
                2,
                Similarity::Cosine,
                NEW_GRAPH_SCALAR,
                Some(&dir.path().join("unused"))
            )
            .unwrap());

        let mut hot = HotSegment::new();
        for (entry, vector) in entries.into_iter().zip(vectors.clone()) {
            hot.push(entry, vector);
        }
        set.push(Arc::new(Segment::Hot(hot)));
        assert_eq!(set.len(), 1);

        let froze = set
            .freeze_newest_hot(
                2,
                Similarity::Cosine,
                NEW_GRAPH_SCALAR,
                Some(&dir.path().join("seg0")),
            )
            .unwrap();
        assert!(froze);
        // The hot segment is replaced in place by its frozen form; the next
        // absorbed bind starts a new hot segment.
        assert_eq!(set.len(), 1);

        // Freezing a set whose newest segment is frozen is a no-op.
        assert!(!set
            .freeze_newest_hot(
                2,
                Similarity::Cosine,
                NEW_GRAPH_SCALAR,
                Some(&dir.path().join("seg1"))
            )
            .unwrap());
        assert_eq!(set.len(), 1);

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(overlap >= 7, "recall too low after freeze: {overlap}/8");
    }

    #[test]
    fn frozen_segment_manifest_reflects_its_entries() {
        let dir = tempfile::tempdir().unwrap();
        let vectors = clustered(16);
        let entries = entries_for(&vectors, 0, 0);
        let frozen = FrozenSegment::build(
            entries,
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            &dir.path().join("seg0"),
        )
        .unwrap();
        assert_eq!(frozen.manifest().entries, 16);
        assert_eq!(frozen.manifest().dims, 2);
        assert_eq!(frozen.manifest().format_version, SEGMENT_FORMAT_VERSION);
    }

    #[test]
    fn push_to_hot_absorbs_incremental_binds_without_a_rebuild() {
        // The incremental write path: push one entry at a time (as a real
        // bind would), never constructing a HotSegment/FrozenSegment
        // directly. Recall must match a from-scratch build over the same
        // corpus.
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);

        let set = SegmentSet::new();
        assert_eq!(set.newest_hot_len(), 0);
        for (entry, vector) in entries.into_iter().zip(vectors.clone()) {
            set.push_to_hot(entry, vector);
        }
        assert_eq!(set.newest_hot_len(), 32);
        // No frozen segment yet: everything is still in one hot segment.
        assert_eq!(set.len(), 1);

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(overlap >= 7, "recall too low: {overlap}/8");
    }

    #[test]
    fn push_to_hot_rebind_resolves_to_the_newest_vector() {
        // Two incremental pushes for the SAME source (a rebind, absorbed
        // one bind at a time): the newer vector must win, exactly like
        // `rebind_in_newer_segment_supersedes_older_segment` but within a
        // single growing hot segment instead of across a frozen/hot pair.
        let source = source_for(7);
        let far_vector = vec![-1.0_f32, -1.0];
        let near_vector = vec![1.0_f32, 0.0];
        let filler: Vec<Vec<f32>> = (0..8u8).map(|i| vec![-1.0 - f32::from(i), -1.0]).collect();
        let mut store = CanonicalStore::new();

        let set = SegmentSet::new();
        for (entry, vector) in entries_for(&filler, 0, 100).into_iter().zip(&filler) {
            store.insert_all(std::slice::from_ref(&entry), std::slice::from_ref(vector));
            set.push_to_hot(entry, vector.clone());
        }
        let old_entry = SegmentEntry {
            slot: 900,
            source,
            value_hash: value_hash_of(&far_vector),
        };
        store.insert_all(
            std::slice::from_ref(&old_entry),
            std::slice::from_ref(&far_vector),
        );
        set.push_to_hot(old_entry, far_vector);

        let new_entry = SegmentEntry {
            slot: 901,
            source,
            value_hash: value_hash_of(&near_vector),
        };
        store.insert_all(
            std::slice::from_ref(&new_entry),
            std::slice::from_ref(&near_vector),
        );
        set.push_to_hot(new_entry, near_vector);

        let query = [1.0_f32, 0.0];
        let (_, results) = set
            .search(
                &query,
                1,
                16,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source.owner_ord, 7);
        assert!(
            results[0].score > 0.9,
            "expected the rebound (near) vector's score, got {}",
            results[0].score
        );
    }

    #[test]
    fn tombstoned_source_never_surfaces_independent_of_a_rebind() {
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);
        let removed_source = entries[0].source;

        let frozen = FrozenSegment::build_in_memory(
            entries,
            ok(&vectors),
            2,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let set = SegmentSet::new();
        set.push(Arc::new(Segment::Frozen(frozen)));

        let query = [0.92_f32, 0.08];
        let (before_count, before) = set
            .search(
                &query,
                32,
                32,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert!(before
            .iter()
            .any(|r| r.source.owner_ord == removed_source.owner_ord));

        set.tombstone(removed_source);
        let (after_count, after) = set
            .search(
                &query,
                32,
                32,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        assert!(
            !after
                .iter()
                .any(|r| r.source.owner_ord == removed_source.owner_ord),
            "tombstoned source must never surface again"
        );
        assert_eq!(
            after_count + 1,
            before_count,
            "the tombstoned source must drop out of the resolved candidate count too"
        );
    }

    #[test]
    fn freeze_newest_hot_without_a_path_builds_in_memory() {
        // A pure in-memory store has nowhere to persist a frozen segment:
        // `path: None` must still freeze (build_in_memory), not error or
        // silently skip.
        let vectors = clustered(32);
        let entries = entries_for(&vectors, 0, 0);
        let mut store = CanonicalStore::new();
        store.insert_all(&entries, &vectors);

        let set = SegmentSet::new();
        for (entry, vector) in entries.into_iter().zip(vectors.clone()) {
            set.push_to_hot(entry, vector);
        }
        let froze = set
            .freeze_newest_hot(2, Similarity::Cosine, NEW_GRAPH_SCALAR, None)
            .unwrap();
        assert!(froze);
        assert_eq!(set.len(), 1);

        let query = [0.92_f32, 0.08];
        let exact = exact_top_k(&vectors, &query, 8);
        let (_, approx) = set
            .search(
                &query,
                8,
                24,
                Similarity::Cosine,
                Candidates::All,
                |entry| store.rerank(&query, Similarity::Cosine, entry),
            )
            .unwrap();
        let overlap = exact
            .iter()
            .filter(|&&i| approx.iter().any(|a| a.source.owner_ord == i as u64))
            .count();
        assert!(
            overlap >= 7,
            "recall too low after in-memory freeze: {overlap}/8"
        );
    }

    #[test]
    fn merge_preserves_newest_wins_and_tombstones() {
        // Property test against an exact oracle: random binds,
        // rebinds and retirements spread over many small frozen segments,
        // then merges; after every merge the set must return exactly the
        // live sources an exhaustive scan of the canonical state returns.
        let mut rng = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        #[expect(clippy::cast_precision_loss, reason = "test vectors")]
        let vector = |next: &mut dyn FnMut() -> u64| -> Vec<f32> {
            (0..4)
                .map(|_| (next() % 1000) as f32 / 500.0 - 1.0)
                .collect()
        };
        let mut store = CanonicalStore::new();
        // Oracle: source ord → (slot, vector) of its live binding.
        let mut oracle: std::collections::BTreeMap<u64, (u64, Vec<f32>)> =
            std::collections::BTreeMap::new();
        let set = SegmentSet::new();
        let mut slot = 0u64;
        for round in 0..12 {
            // One frozen segment per round of 20 writes.
            for _ in 0..20 {
                let ord = next() % 60;
                if !oracle.is_empty() && next() % 7 == 0 {
                    let victim = *oracle
                        .keys()
                        .nth(usize::try_from(next()).unwrap() % oracle.len())
                        .unwrap();
                    oracle.remove(&victim);
                    set.tombstone(source_for(victim));
                    continue;
                }
                let v = vector(&mut next);
                let entry = SegmentEntry {
                    slot,
                    source: source_for(ord),
                    value_hash: value_hash_of(&v),
                };
                store.0.insert(slot, v.clone());
                oracle.insert(ord, (slot, v.clone()));
                set.push_to_hot(entry, v);
                slot += 1;
            }
            set.freeze_newest_hot(4, Similarity::Cosine, NEW_GRAPH_SCALAR, None)
                .unwrap();
            if round % 3 == 2 {
                // Merge every frozen segment's live entries into one.
                let ids: Vec<u64> = set.state.load().ids.iter().copied().collect();
                let entries = set.live_entries_in(&ids);
                let vectors: Vec<Vec<f32>> =
                    entries.iter().map(|e| store.0[&e.slot].clone()).collect();
                let merged = FrozenSegment::build_in_memory(
                    entries,
                    ok(&vectors),
                    4,
                    Similarity::Cosine,
                    NEW_GRAPH_SCALAR,
                )
                .unwrap();
                assert!(set.replace_merged(&ids, Some(Segment::Frozen(merged))));
                assert_eq!(set.len(), 1);
            }
            assert_eq!(set.live_len(), oracle.len(), "round {round}");
            for _ in 0..5 {
                let query = vector(&mut next);
                // ef covers everything, so the ANN gather is exhaustive and
                // any difference is a liveness bug, not recall.
                let (_, got) = set
                    .search(
                        &query,
                        10,
                        10_000,
                        Similarity::Cosine,
                        Candidates::All,
                        |entry| store.rerank(&query, Similarity::Cosine, entry),
                    )
                    .unwrap();
                let mut want: Vec<(f32, u64)> = oracle
                    .iter()
                    .map(|(ord, (_, v))| (crate::score(&query, v, Similarity::Cosine), *ord))
                    .collect();
                want.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(a.1.cmp(&b.1)));
                want.truncate(10);
                let got: Vec<u64> = got.iter().map(|hit| hit.source.owner_ord).collect();
                let want: Vec<u64> = want.into_iter().map(|(_, ord)| ord).collect();
                assert_eq!(got, want, "round {round}");
            }
        }
    }

    /// Recall@10 of `index` at a search breadth of 128, with candidates
    /// reranked exactly as segment searches rerank them.
    #[expect(clippy::cast_precision_loss, reason = "a ratio of small test counts")]
    fn recall_at_10(index: &usearch::Index, vectors: &[Vec<f32>], queries: &[Vec<f32>]) -> f64 {
        let mut found = 0usize;
        for query in queries {
            let mut candidates: Vec<(f32, usize)> = index
                .search(query, 128)
                .unwrap()
                .keys
                .into_iter()
                .map(|key| {
                    let at = usize::try_from(key).unwrap();
                    (crate::score(query, &vectors[at], Similarity::Cosine), at)
                })
                .collect();
            candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
            let exact = exact_top_k(vectors, query, 10);
            found += candidates
                .iter()
                .take(10)
                .filter(|(_, at)| exact.contains(at))
                .count();
        }
        found as f64 / (queries.len() * 10) as f64
    }

    #[test]
    fn a_parallel_build_holds_every_vector_and_keeps_recall() {
        // VEC-4: inserts from several threads (forced here on a small build)
        // index every key and lose next to no recall against one thread.
        rushdb_storage::parallel::set_threads(4);
        let vectors = noise(20_000, 32, 7);
        let queries = noise(50, 32, 99);
        let serial = build_index_with(
            vectors.len(),
            ok(&vectors),
            32,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            usize::MAX,
        )
        .unwrap();
        let parallel = build_index_with(
            vectors.len(),
            ok(&vectors),
            32,
            Similarity::Cosine,
            NEW_GRAPH_SCALAR,
            0,
        )
        .unwrap();
        assert_eq!(parallel.size(), vectors.len());
        for key in (0..vectors.len()).step_by(997) {
            assert!(parallel.contains(key as u64), "key {key}");
        }
        let (serial_recall, parallel_recall) = (
            recall_at_10(&serial, &vectors, &queries),
            recall_at_10(&parallel, &vectors, &queries),
        );
        assert!(
            parallel_recall >= serial_recall - 0.02,
            "recall@10 {parallel_recall} in parallel, {serial_recall} on one thread"
        );
        rushdb_storage::parallel::set_threads(0);
    }

    /// Build time of a large segment on one thread and in parallel (run in
    /// release: `cargo test -p rushdb-vector --release --lib
    /// large_build_time -- --ignored --nocapture`).
    #[test]
    #[ignore = "a timing probe for VEC-4; run in release"]
    fn large_build_time_on_one_thread_and_in_parallel() {
        let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        rushdb_storage::parallel::set_threads(threads);
        let vectors = noise(200_000, 128, 11);
        let queries = noise(100, 128, 12);
        let time = |parallel_min: usize| {
            let started = std::time::Instant::now();
            let index = build_index_with(
                vectors.len(),
                ok(&vectors),
                128,
                Similarity::Cosine,
                NEW_GRAPH_SCALAR,
                parallel_min,
            )
            .unwrap();
            (started.elapsed(), recall_at_10(&index, &vectors, &queries))
        };
        let (serial, serial_recall) = time(usize::MAX);
        let (parallel, parallel_recall) = time(PARALLEL_INSERT_MIN);
        println!(
            "200K x 128: one thread {serial:?} (recall@10 {serial_recall:.3}), \
             {threads} threads {parallel:?} (recall@10 {parallel_recall:.3})"
        );
        assert!(parallel < serial);
        rushdb_storage::parallel::set_threads(0);
    }
}
