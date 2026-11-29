//! ANN projection over canonical vector segments, derived and fully
//! rebuildable. The default backing is `crate::segment::SegmentSet`
//! (`AnnBacking::Segments`): a space's `usearch`-backed segments (a hot
//! segment plus frozen, tier-merged ones, persisted when the store is),
//! reconciled with the canonical bindings when a space is loaded. The optional
//! `turbovec` feature keeps its own `AnnProvider`-backed path
//! (`AnnBacking::Provider`) for high-dimensional spaces, since its
//! quantized index predates, and does not fit, `segment::Segment`'s
//! `usearch`-specific shape. Search is filter-aware with exact rerank;
//! insufficient ANN candidates fall back to exact scoring under the same
//! pinned view. Canonical storage corruption is an error, not an empty
//! generation.

/// Entry count at which background maintenance freezes a space's hot
/// segment (brute-force scanned) into a frozen one, and the base size of the
/// merge tiers.
pub(crate) const HOT_SEGMENT_FREEZE_THRESHOLD: usize = 256;

/// The absorb path freezes the hot segment itself only past this size, a
/// backstop for maintenance falling behind; normally freezing and merging
/// run off the write path.
const HOT_SEGMENT_BACKSTOP: usize = 4 * HOT_SEGMENT_FREEZE_THRESHOLD;

/// Largest segment one build step writes when a space is (re)built from
/// its bindings: the budget usually bounds the chunk first; this
/// bounds how long one step holds the space's build gate.
const MAX_BUILD_CHUNK: usize = 256_000;

/// Most bindings a search indexes itself when the persisted segments do not
/// cover the space (seconds of work); a larger rest is built in the
/// background while searches answer exactly (VEC-4).
const INLINE_BUILD_MAX: usize = 10_000;

/// ANN searches answered exactly because the ANN budget could not admit the
/// space's index (a legitimate degradation, exported as
/// `rushdb_ann_exact_fallbacks_total`).
static ANN_EXACT_FALLBACKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Cumulative [`ANN_EXACT_FALLBACKS`] of this process.
#[must_use]
pub fn ann_exact_fallbacks_total() -> u64 {
    ANN_EXACT_FALLBACKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// `(prev_ci, ci)` of a space's binding set: the commit that last
/// changed its bindings and the one before. `(0, 0)` for a space never bound.
pub(crate) fn space_version<R: TryRead>(
    r: &R,
    t: TenantId,
    space_id: u64,
) -> Result<(u64, u64), VectorError> {
    match r.get(&rushdb_types::keys::emb_space_version_key(t, space_id))? {
        None => Ok((0, 0)),
        Some(raw) => rushdb_types::keys::parse_emb_space_version(&raw)
            .ok_or(VectorError::Storage(StorageError::CorruptLog)),
    }
}

use rushdb_lmpg::reader::TryRead;
use rushdb_storage::{ReadView, StorageError};
use rushdb_types::ids::TenantId;
use rushdb_types::keys::emb_vector_key;
use rushdb_types::occurrence::BindingStatus;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::search::{Candidates, FallbackReason, SearchPath};
use crate::segment::GraphScalar;
use crate::{ScoredSource, SourceRef, VectorEngine, VectorError};

/// A rebuildable ANN projection of one Space's canonical vector segments.
#[derive(Debug, Clone)]
pub struct AnnGeneration {
    /// Space this generation was built for.
    pub space_id: u64,
    /// Reserved pivot vectors; currently always empty for the HNSW provider.
    pub pivots: Vec<Vec<f32>>,
    /// assignment list: (slot index into pivot posting)
    pub assignments: Vec<(u64, usize)>,
    /// One entry per canonical vector, in slot order.
    pub entries: Vec<AnnEntry>,
}

/// Durable description of a rebuildable ANN generation. The provider graph is
/// deliberately not serialized yet; `providerState` exposes that distinction
/// to callers after restart.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnManifest {
    /// On-disk schema version of this manifest.
    pub format_version: u8,
    /// Commit index the generation was built from.
    pub source_commit_index: u64,
    /// Fingerprint of the input entries, compared for freshness.
    pub input_fingerprint: String,
    /// Number of entries in the generation.
    pub entries: usize,
    /// Name of the ANN provider that built the generation.
    pub provider: String,
}

/// One canonical vector admitted to a generation: its storage slot, the
/// source it projects, and the value hash recorded at bind time.
#[derive(Debug, Clone)]
pub struct AnnEntry {
    /// Vector-segment slot in the space's canonical storage.
    pub slot: u64,
    /// Canonical source this vector projects.
    pub source: SourceRef,
    /// Pivot assignment; currently always zero for the HNSW provider.
    pub pivot: usize,
    /// Hash of the source value at bind time.
    pub value_hash: u64,
}

/// A space's assembled generation, backing and their reservation.
type Assembled = (
    AnnGeneration,
    AnnBacking,
    Option<rushdb_storage::resources::ByteReservation>,
);

/// One engine's cached ANN generations by space. Also the vector cache's
/// [`Evictor`](rushdb_storage::resources::Evictor): when a commit or a
/// request is short at the root, the least recently used generation no
/// search holds is dropped (its segment files stay for the next miss to
/// reopen).
#[derive(Default)]
pub(crate) struct AnnCache(Mutex<HashMap<u64, Arc<CachedAnn>>>);

impl std::ops::Deref for AnnCache {
    type Target = Mutex<HashMap<u64, Arc<CachedAnn>>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AnnCache {
    /// The idle generation used least recently, with its stamp.
    fn oldest_idle(cache: &HashMap<u64, Arc<CachedAnn>>) -> Option<(u64, u64)> {
        cache
            .iter()
            .filter(|(_, cached)| Arc::strong_count(cached) == 1)
            .map(|(id, cached)| {
                (
                    cached.last_use.load(std::sync::atomic::Ordering::Relaxed),
                    *id,
                )
            })
            .min()
    }
}

impl rushdb_storage::resources::Evictor for AnnCache {
    fn oldest_use(&self) -> Option<u64> {
        Self::oldest_idle(&*self.0.try_lock().ok()?).map(|(stamp, _)| stamp)
    }

    fn evict_oldest(&self) -> usize {
        let Ok(mut cache) = self.0.try_lock() else {
            return 0;
        };
        let Some((_, id)) = Self::oldest_idle(&cache) else {
            return 0;
        };
        cache.remove(&id).map_or(0, |cached| {
            cached
                .reservation
                .as_ref()
                .map_or(0, rushdb_storage::resources::ByteReservation::bytes)
        })
    }
}

pub(crate) struct CachedAnn {
    /// The space version (commit that last changed its bindings) this
    /// generation reflects. Current iff it equals the version row at the
    /// reader's view: an O(1) check that no other space's or tenant's commit
    /// can disturb.
    pub space_version: u64,
    pub dims: usize,
    pub generation: AnnGeneration,
    pub backing: AnnBacking,
    /// Shared logical-cache reservation held for the lifetime of this cached
    /// generation. The estimate includes provider overhead headroom so a
    /// rebuild cannot allocate an unaccounted corpus-sized spike.
    pub reservation: Option<rushdb_storage::resources::ByteReservation>,
    /// Use-clock stamp of the last search that took this generation from
    /// the cache: the least recently used one gives way first when a commit
    /// or a request needs the room (revamp 8).
    pub last_use: std::sync::atomic::AtomicU64,
}

impl CachedAnn {
    /// A generation just admitted, stamped as used now.
    pub(crate) fn new(
        space_version: u64,
        dims: usize,
        generation: AnnGeneration,
        backing: AnnBacking,
        reservation: Option<rushdb_storage::resources::ByteReservation>,
    ) -> Self {
        Self {
            space_version,
            dims,
            generation,
            backing,
            reservation,
            last_use: std::sync::atomic::AtomicU64::new(rushdb_storage::resources::next_use()),
        }
    }
}

/// What actually answers a gather for one cached generation.
/// `Segments` — `crate::segment::SegmentSet` — is the live default path. `Provider` only remains for
/// `turbovec`: its `AnnProvider` impl predates, and does not fit,
/// `segment::Segment`'s shape (a `usearch`-specific mmap-eligible frozen
/// tier), so the high-dimensional quantized path keeps its own mechanism
/// rather than being forced into one it doesn't need yet.
pub(crate) enum AnnBacking {
    /// Shared via `Arc` (not owned outright) so an incremental bind can
    /// mutate the same segment set a reader already holds through a
    /// cached generation snapshot — see
    /// `VectorEngine::incrementally_absorb_bind`.
    Segments(Arc<crate::segment::SegmentSet>),
    #[cfg(feature = "turbovec")]
    Provider(Box<dyn AnnProvider>),
}

impl AnnBacking {
    fn name(&self) -> &'static str {
        match self {
            AnnBacking::Segments(_) => "usearch",
            #[cfg(feature = "turbovec")]
            AnnBacking::Provider(provider) => provider.name(),
        }
    }
}

/// Bytes the cached generations may hold together: the vector cache budget
/// (`vector-cache-bytes`) their reservations are charged to. A generation
/// over it is not cached, and the refusal is logged.
fn ann_cache_cap(store: &rushdb_storage::Store) -> usize {
    store
        .vector_cache_budget()
        .map_or(0, |budget| budget.snapshot().limit)
}

/// The in-memory LRU/eviction accounting (the cache's byte cap) must use
/// the same real measured size as the `ByteBudget` reservation:
/// otherwise eviction could believe there is room (formula-estimated sum
/// under budget) while the real, charged reservation is already exhausted.
pub(crate) fn cached_ann_bytes(cached: &CachedAnn) -> usize {
    measured_backing_bytes(&cached.backing, &cached.generation, cached.dims)
}

#[cfg(feature = "turbovec")]
fn generation_bytes(generation: &AnnGeneration, dims: usize) -> usize {
    generation
        .entries
        .len()
        .saturating_mul(
            dims.saturating_mul(std::mem::size_of::<f32>())
                .saturating_add(64),
        )
        .saturating_add(generation.pivots.iter().map(Vec::len).sum::<usize>() * 4)
}

/// Real, measured resident bytes for an already-built backing,
/// replacing `generation_bytes`'s pre-build formula estimate with the actual
/// footprint: `usearch::Index::memory_usage()` for every frozen segment (a
/// real introspection the provider exposes) plus the hot segment's own
/// owned `Vec` bytes. `turbovec`'s `Provider` has no such introspection on
/// `AnnProvider`, so it keeps the formula estimate — a narrower, documented
/// fallback, not the common path (`Segments` is the live default for every
/// space since Bucket 9b).
#[cfg_attr(
    not(feature = "turbovec"),
    expect(
        unused_variables,
        reason = "generation/dims only feed the turbovec formula-estimate fallback arm"
    )
)]
fn measured_backing_bytes(backing: &AnnBacking, generation: &AnnGeneration, dims: usize) -> usize {
    match backing {
        AnnBacking::Segments(set) => set.measured_bytes(),
        #[cfg(feature = "turbovec")]
        AnnBacking::Provider(_) => generation_bytes(generation, dims).saturating_mul(2),
    }
}

pub(crate) fn vector_cache_budget(
    store: &std::sync::Arc<rushdb_storage::Store>,
) -> Result<rushdb_storage::resources::ByteBudget, VectorError> {
    // A resident ANN build must be byte-accounted. With the vector cache
    // disabled (`resources.vector-cache-bytes: 0`) no ANN may be resident,
    // so this is a budget refusal: search answers exactly, as it does when
    // a build does not fit.
    store.vector_cache_budget().ok_or_else(|| {
        VectorError::AnnBudget("no vector cache budget (resources.vector-cache-bytes: 0)".into())
    })
}

/// Reserves the exact real footprint of an already-built `backing`:
/// used by every caller that builds the backing before reserving
/// (`admit_fresh_ann` and the incremental-absorb paths), where the real
/// number is already known and a formula estimate would just be wrong.
fn reserve_generation(
    store: &std::sync::Arc<rushdb_storage::Store>,
    backing: &AnnBacking,
    generation: &AnnGeneration,
    dims: usize,
) -> Result<Option<rushdb_storage::resources::ByteReservation>, VectorError> {
    let budget = vector_cache_budget(store)?;
    let bytes = measured_backing_bytes(backing, generation, dims);
    budget
        .try_reserve(bytes)
        .map(Some)
        .map_err(|error| VectorError::AnnBudget(error.to_string()))
}

/// Release a cache entry no successor shares segments with (an explicit
/// full rebuild, a cleared space): its segment files go once the last
/// in-flight reader drops them. Eviction keeps them: the next
/// miss reopens them.
pub(crate) fn retire_cached(entry: &CachedAnn) {
    #[allow(
        irrefutable_let_patterns,
        reason = "refutable only with --features turbovec, which adds AnnBacking::Provider"
    )]
    if let AnnBacking::Segments(set) = &entry.backing {
        set.supersede_all();
    }
}

/// Install a generation for `id`. `retire_old` only when the replaced one
/// shares no segment file with it (an explicit full rebuild); a reopened
/// generation maps the same files as the one it replaces.
fn replace_cached(
    cache: &mut HashMap<u64, Arc<CachedAnn>>,
    id: u64,
    entry: Arc<CachedAnn>,
    retire_old: bool,
    cap: usize,
) {
    if let Some(old) = cache.remove(&id) {
        if retire_old {
            retire_cached(&old);
        }
    }
    admit_ann(cache, id, entry, cap);
}

fn admit_ann(cache: &mut HashMap<u64, Arc<CachedAnn>>, id: u64, entry: Arc<CachedAnn>, cap: usize) {
    let bytes = cached_ann_bytes(&entry);
    while cache.len() >= crate::MAX_CACHED_ANN_GENERATIONS
        || cache
            .values()
            .map(|cached| cached_ann_bytes(cached))
            .sum::<usize>()
            .saturating_add(bytes)
            > cap
    {
        let Some(idle) = cache
            .iter()
            .find_map(|(id, cached)| (Arc::strong_count(cached) == 1).then_some(*id))
        else {
            break;
        };
        // Its files stay for the next miss to reopen.
        cache.remove(&idle);
    }
    let held: usize = cache.values().map(|cached| cached_ann_bytes(cached)).sum();
    if held.saturating_add(bytes) <= cap && cache.len() < crate::MAX_CACHED_ANN_GENERATIONS {
        cache.insert(id, entry);
    } else {
        // Every search of the space would assemble it again: say why.
        tracing::warn!(
            space = id,
            bytes,
            held,
            cap,
            generations = cache.len(),
            "ANN generation not cached: it does not fit the vector cache beside the generations in use"
        );
    }
}

/// ANN index abstraction. Each provider builds an index over canonical
/// vectors (in `entries` slot order) and answers approximate nearest
/// neighbours by gathering candidate entry indices for a query. Only
/// `turbovec` implements this now (the default path builds a
/// `segment::FrozenSegment` directly instead).
#[cfg(feature = "turbovec")]
pub(crate) trait AnnProvider: Send + Sync {
    /// Build an index over the given canonical vectors (one entry per vector).
    fn build(vectors: &[Vec<f32>]) -> Result<Self, String>
    where
        Self: Sized;

    /// Name of the provider, for observability/tests.
    fn name(&self) -> &'static str;

    /// Gather up to `k` candidate entry indices (approximate, best-first).
    /// `ef` is the beam-width hint: HNSW honours it; flat indexes ignore it.
    fn gather(&self, query: &[f32], k: usize, ef: usize) -> Vec<usize>;
}

/// `TurboQuant` provider (Google Research), gated behind the `turbovec`
/// feature. Data-oblivious 2-4 bit quantization with no training and SIMD
/// search; used only for high-dimensional spaces where its recall is strong.
#[cfg(feature = "turbovec")]
struct TurboProvider {
    index: turbovec::TurboQuantIndex,
}

#[cfg(feature = "turbovec")]
impl AnnProvider for TurboProvider {
    fn build(vectors: &[Vec<f32>]) -> Result<Self, String> {
        let dims = vectors.first().map_or(0, Vec::len);
        let bit_width = 4;
        let mut index = turbovec::TurboQuantIndex::new(dims, bit_width)
            .map_err(|e| format!("turbovec::new: {e}"))?;
        let mut flat = Vec::with_capacity(vectors.len() * dims);
        for v in vectors {
            flat.extend_from_slice(v);
        }
        index
            .add_2d(&flat, dims)
            .map_err(|e| format!("turbovec::add_2d: {e}"))?;
        index.prepare();
        Ok(TurboProvider { index })
    }

    fn name(&self) -> &'static str {
        "turbovec"
    }

    fn gather(&self, query: &[f32], k: usize, _ef: usize) -> Vec<usize> {
        self.index
            .search(query, k)
            .indices_for_query(0)
            .iter()
            .filter_map(|&i| usize::try_from(i).ok())
            .collect()
    }
}

/// Canonical-source identity for deduping `AnnGeneration.entries` by
/// source, mirroring `segment::source_key` (private to that module, so not
/// reused directly).
fn ann_source_key(source: SourceRef) -> (u8, u64, u64, u64) {
    (
        source.kind.as_byte(),
        source.owner_ord,
        source.pid,
        source.elem,
    )
}

/// The resident graph's frozen segments counted by the scalar they were
/// built with (`{"i8": n, "f16": m}`; empty for the provider).
fn graph_scalars(cached: &CachedAnn) -> BTreeMap<GraphScalar, usize> {
    match &cached.backing {
        AnnBacking::Segments(set) => set.scalar_counts(),
        #[cfg(feature = "turbovec")]
        AnnBacking::Provider(_) => BTreeMap::new(),
    }
}

/// Whether a space of `dims` is served by the `turbovec` provider instead of
/// segments (high-dimensional spaces, with the feature only).
fn wants_provider(dims: usize) -> bool {
    cfg!(feature = "turbovec") && dims >= 256 && dims.is_multiple_of(8)
}

/// Bytes a build of `n` vectors of `dims` holds before it is measured:
/// the per-vector index footprint ([`crate::segment::build_bytes_per_vector`])
/// for segments of `scalar`; the canonical f32 corpus plus graph headroom
/// for the provider, which decodes the corpus whole.
fn build_estimate(n: usize, dims: usize, scalar: GraphScalar) -> usize {
    let per_vector = if wants_provider(dims) {
        dims.saturating_mul(std::mem::size_of::<f32>())
            .saturating_add(64)
            .saturating_mul(2)
    } else {
        crate::segment::build_bytes_per_vector(u32::try_from(dims).unwrap_or(u32::MAX), scalar)
    };
    n.saturating_mul(per_vector)
}

impl VectorEngine {
    /// The directory a space's persisted segments live in, when a segments
    /// directory is configured (`None` for a pure in-memory store).
    fn space_dir(&self, space_id: u64) -> Option<std::path::PathBuf> {
        self.segments_dir
            .as_ref()
            .map(|dir| dir.join(format!("space-{space_id}")))
    }

    /// Delete a dropped space's persisted segments. Its id is never
    /// reused, so nothing can want them back; a reader still holding a
    /// segment keeps its open file until it drops it (a missing file is
    /// expected then). A failure is logged and leaves only disk behind.
    pub(crate) fn remove_space_dir(&self, space_id: u64) {
        let Some(dir) = self.space_dir(space_id) else {
            return;
        };
        if let Err(error) = std::fs::remove_dir_all(&dir) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    space_id,
                    dir = %dir.display(),
                    %error,
                    "cannot remove a dropped vector space's segments"
                );
            }
        }
    }

    /// A fresh path for one of this space's segments, when a segments
    /// directory is configured. Unique across sets and engine instances (a
    /// superseded segment's file is deleted when its last reader drops it,
    /// which must never hit a newer segment that reused the name), and time-ordered (`uuid` v7), so a directory listing is the
    /// segments' creation order ([`crate::segment::open_space_dir`]).
    fn space_segment_path(&self, space_id: u64) -> Option<std::path::PathBuf> {
        self.space_dir(space_id)
            .map(|dir| dir.join(format!("seg-{}", uuid::Uuid::now_v7().simple())))
    }

    fn ann_manifest_key(&self, space_id: u64) -> String {
        format!(
            "{}{space_id}",
            rushdb_types::keys::ann_manifest_meta_prefix(self.tenant())
        )
    }

    fn generation_fingerprint(generation: &AnnGeneration) -> String {
        let mut hash = blake3::Hasher::new();
        for entry in &generation.entries {
            hash.update(&entry.slot.to_be_bytes());
            hash.update(&entry.value_hash.to_be_bytes());
            hash.update(&[entry.source.kind.as_byte()]);
            hash.update(&entry.source.owner_ord.to_be_bytes());
            hash.update(&entry.source.pid.to_be_bytes());
            hash.update(&entry.source.elem.to_be_bytes());
        }
        hash.finalize().to_hex().to_string()
    }

    /// Fingerprint the current ready bindings **without decoding any vector
    /// payloads**. Metadata callers (`list`, `stats`, `create`, inline-vector
    /// validation) must not materialize the whole corpus just to decide whether
    /// a manifest is current; the fingerprint is defined over binding metadata
    /// only, so this is identical to `generation_fingerprint` of the built
    /// generation but O(bindings) JSON parses instead of O(corpus) f32 decodes.
    fn generation_fingerprint_in_view(
        r: &impl TryRead,
        t: TenantId,
        space: &crate::EmbeddingSpace,
    ) -> Result<String, VectorError> {
        let bindings = load_ready_bindings(r, t, space.space_id)?;
        let mut hash = blake3::Hasher::new();
        for b in &bindings {
            hash.update(&b.vector_slot.to_be_bytes());
            hash.update(&b.source_hash.to_be_bytes());
            hash.update(&[b.owner_kind.as_byte()]);
            hash.update(&b.owner_ord.to_be_bytes());
            hash.update(&b.pid.to_be_bytes());
            hash.update(&b.elem.to_be_bytes());
        }
        Ok(hash.finalize().to_hex().to_string())
    }

    /// Report persistent-manifest freshness separately from the ephemeral
    /// provider cache. A restart therefore says `rebuildRequired` until the
    /// provider has been rebuilt, even when canonical bindings are current.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::Storage`] when `snap` belongs to another store
    /// or a manifest or vector segment is corrupt, and
    /// [`VectorError::Engine`] when the ANN cache mutex is poisoned.
    pub fn ann_lifecycle_in_view(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
    ) -> Result<serde_json::Value, VectorError> {
        self.validate_view(snap)?;
        let raw = snap.get(self.ann_manifest_key(space.space_id).as_bytes())?;
        let manifest: Option<AnnManifest> = raw
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|_| VectorError::Storage(StorageError::CorruptLog))
            })
            .transpose()?;
        let current_fingerprint = Self::generation_fingerprint_in_view(snap, self.tenant(), space)?;
        let manifest_current = manifest
            .as_ref()
            .is_some_and(|manifest| manifest.input_fingerprint == current_fingerprint);
        let cached = self
            .ann_cache
            .lock()
            .map_err(|_| VectorError::Engine("ANN cache mutex poisoned".into()))?
            .get(&space.space_id)
            .filter(|cached| {
                Self::generation_fingerprint(&cached.generation) == current_fingerprint
            })
            .cloned();
        Ok(serde_json::json!({
            "manifestState": if manifest_current { "current" } else { "rebuildRequired" },
            "providerState": if cached.is_some() { "memoryCached" } else { "rebuildRequired" },
            "manifest": manifest,
            "graphScalars": cached.as_deref().map(graph_scalars),
        }))
    }
    pub(super) fn current_ann(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
    ) -> Result<Arc<CachedAnn>, VectorError> {
        self.current_ann_within(snap, space, None)?
            .ok_or_else(|| VectorError::Engine("unbounded ANN assembly declined".into()))
    }

    /// [`Self::current_ann`], declining (`None`) instead of building inline
    /// when more than `inline` bindings are left after the persisted
    /// segments are reopened.
    pub(super) fn current_ann_within(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
        inline: Option<usize>,
    ) -> Result<Option<Arc<CachedAnn>>, VectorError> {
        let (_, version) = space_version(snap, self.tenant(), space.space_id)?;
        let cached = |engine: &Self| -> Result<Option<Arc<CachedAnn>>, VectorError> {
            Ok(engine
                .ann_cache
                .lock()
                .map_err(|_| VectorError::Engine("ANN cache mutex poisoned".into()))?
                .get(&space.space_id)
                .filter(|cached| cached.space_version == version)
                .inspect(|cached| {
                    let now = rushdb_storage::resources::next_use();
                    cached
                        .last_use
                        .store(now, std::sync::atomic::Ordering::Relaxed);
                })
                .cloned())
        };
        if let Some(cached) = cached(self)? {
            return Ok(Some(cached));
        }
        // A bounded search does not redo the background build's work: while
        // that build runs, or after the budget refused this version, it
        // would read every binding only to decline again.
        if inline.is_some() {
            let warmup = self
                .ann_warmups
                .lock()
                .map_err(|_| VectorError::Engine("ANN warm-up state poisoned".into()))?
                .get(&space.space_id)
                .copied();
            match warmup {
                Some(crate::search::Warmup::Building) => return Ok(None),
                Some(crate::search::Warmup::NotAdmitted { version: refused })
                    if refused == version =>
                {
                    return Err(VectorError::AnnBudget(
                        "the space's ANN graph does not fit the vector cache budget".into(),
                    ));
                }
                _ => {}
            }
        }
        // One assembly per space at a time: concurrent misses wait
        // for it instead of each decoding the corpus.
        let gate = Arc::clone(
            self.ann_builds
                .lock()
                .map_err(|_| VectorError::Engine("ANN build gate poisoned".into()))?
                .entry(space.space_id)
                .or_default(),
        );
        // A bounded search does not queue behind a running build either.
        let _building = match (gate.try_lock(), inline) {
            (Ok(guard), _) => guard,
            (Err(std::sync::TryLockError::WouldBlock), Some(_)) => return Ok(None),
            (Err(std::sync::TryLockError::WouldBlock), None) => gate
                .lock()
                .map_err(|_| VectorError::Engine("ANN build gate poisoned".into()))?,
            (Err(std::sync::TryLockError::Poisoned(_)), _) => {
                return Err(VectorError::Engine("ANN build gate poisoned".into()))
            }
        };
        if let Some(cached) = cached(self)? {
            return Ok(Some(cached));
        }
        let Some((generation, backing, reservation)) = self.assemble(snap, space, true, inline)?
        else {
            return Ok(None);
        };
        self.admit_fresh_ann(
            space.space_id,
            version,
            generation,
            backing,
            space.dims as usize,
            reservation,
        )
        .map(Some)
    }

    /// Builds a space's backing from its current bindings at `snap`
    ///. With `reopen`, the space's persisted segments are reopened
    /// and reconciled first, so only bindings no segment covers are decoded
    /// (after a restart or a tenant eviction, usually none or the unfrozen
    /// tail). Every decode is reserved before it happens: the rest is built
    /// in chunks sized to the free vector budget, each persisted as its own
    /// segment and released before the next, so a space far larger than the
    /// budget is still admitted when its segments are file-backed. A chunk
    /// that cannot be reserved is an `AnnBudget` refusal (the search answers
    /// exactly); the chunks already persisted are reopened by the next try.
    fn assemble(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
        reopen: bool,
        inline: Option<usize>,
    ) -> Result<Option<Assembled>, VectorError> {
        let tenant = self.tenant();
        let dims = space.dims as usize;
        let bindings = load_ready_segment_entries(snap, tenant, space.space_id)?;
        let generation = generation_of(space.space_id, &bindings);
        let budget = vector_cache_budget(&self.store)?;
        let refuse = |error: rushdb_storage::resources::ResourceError| {
            VectorError::AnnBudget(error.to_string())
        };
        let decode = |slot: u64| {
            snap.with_value(&emb_vector_key(tenant, space.space_id, slot), |raw| {
                crate::decode_vector(raw, space.dims)
            })?
        };
        #[cfg(feature = "turbovec")]
        if wants_provider(dims) {
            let mut reservation = budget
                .try_reserve(build_estimate(bindings.len(), dims, self.graph_scalar))
                .map_err(refuse)?;
            let vectors: Vec<Vec<f32>> = bindings
                .iter()
                .map(|entry| decode(entry.slot))
                .collect::<Result<_, _>>()?;
            if let Ok(provider) = TurboProvider::build(&vectors) {
                let backing = AnnBacking::Provider(Box::new(provider));
                reservation
                    .resize(measured_backing_bytes(&backing, &generation, dims))
                    .map_err(refuse)?;
                return Ok(Some((generation, backing, Some(reservation))));
            }
        }
        let mut reservation = budget.try_reserve(0).map_err(refuse)?;
        let (set, mut missing) = self.reopened(space, &bindings, reopen)?;
        // Declined: the reopened segments are dropped; the build reopens them.
        if inline.is_some_and(|inline| missing.len() > inline) {
            return Ok(None);
        }
        reservation.resize(set.measured_bytes()).map_err(refuse)?;
        if set.frozen_count() > 0 && missing.len() < HOT_SEGMENT_FREEZE_THRESHOLD {
            // A small tail next to reopened segments stays hot (f32,
            // exactly measured afterwards) until maintenance freezes it.
            let tail = missing.len().saturating_mul(
                dims.saturating_mul(std::mem::size_of::<f32>())
                    .saturating_add(64),
            );
            reservation
                .resize(set.measured_bytes().saturating_add(tail))
                .map_err(refuse)?;
            for entry in std::mem::take(&mut missing) {
                let vector = decode(entry.slot)?;
                set.push_to_hot(entry, vector);
            }
        }
        while !missing.is_empty() {
            let fits = budget.available() / build_estimate(1, dims, self.graph_scalar).max(1);
            let chunk = fits.min(missing.len()).min(MAX_BUILD_CHUNK);
            if chunk < HOT_SEGMENT_FREEZE_THRESHOLD.min(missing.len()) {
                return Err(VectorError::AnnBudget(format!(
                    "{} vectors left to index; the vector budget admits {fits} at a time",
                    missing.len()
                )));
            }
            let rest = missing.split_off(chunk);
            let estimate = build_estimate(missing.len(), dims, self.graph_scalar);
            reservation
                .resize(set.measured_bytes().saturating_add(estimate))
                .map_err(refuse)?;
            let entries = std::mem::replace(&mut missing, rest);
            let slots: Vec<u64> = entries.iter().map(|entry| entry.slot).collect();
            let vector_at = |i: usize| decode(slots[i]);
            let frozen = match self.space_segment_path(space.space_id) {
                Some(path) => crate::segment::FrozenSegment::build(
                    entries,
                    vector_at,
                    space.dims,
                    space.similarity,
                    self.graph_scalar,
                    &path,
                ),
                None => crate::segment::FrozenSegment::build_in_memory(
                    entries,
                    vector_at,
                    space.dims,
                    space.similarity,
                    self.graph_scalar,
                ),
            }?;
            set.push(Arc::new(crate::segment::Segment::Frozen(frozen)));
            reservation.resize(set.measured_bytes()).map_err(refuse)?;
        }
        let backing = AnnBacking::Segments(Arc::new(set));
        reservation
            .resize(measured_backing_bytes(&backing, &generation, dims))
            .map_err(refuse)?;
        Ok(Some((generation, backing, Some(reservation))))
    }

    /// The space's persisted segments (with `reopen`) reconciled against
    /// its current `bindings`, and the bindings none of them covers.
    fn reopened(
        &self,
        space: &crate::EmbeddingSpace,
        bindings: &[crate::segment::SegmentEntry],
        reopen: bool,
    ) -> Result<
        (
            crate::segment::SegmentSet,
            Vec<crate::segment::SegmentEntry>,
        ),
        VectorError,
    > {
        let set = crate::segment::SegmentSet::new();
        if let (true, Some(dir)) = (reopen, self.space_dir(space.space_id).as_deref()) {
            for segment in crate::segment::open_space_dir(dir, space.dims, space.similarity)? {
                set.push(Arc::new(crate::segment::Segment::Frozen(segment)));
            }
        }
        let missing = set.reconcile(bindings);
        if reopen {
            log_reopen(space.space_id, &set, bindings.len(), missing.len());
        }
        Ok((set, missing))
    }

    /// Shared tail of every "this space's generation was assembled" path:
    /// wrap it as a `CachedAnn` and admit it into the cache unless a newer
    /// generation already won the race. The replaced generation is not
    /// retired: a reopened one maps the same files.
    fn admit_fresh_ann(
        &self,
        space_id: u64,
        space_version: u64,
        generation: AnnGeneration,
        backing: AnnBacking,
        dims: usize,
        reservation: Option<rushdb_storage::resources::ByteReservation>,
    ) -> Result<Arc<CachedAnn>, VectorError> {
        let cached = Arc::new(CachedAnn::new(
            space_version,
            dims,
            generation,
            backing,
            reservation,
        ));
        let mut cache = self
            .ann_cache
            .lock()
            .map_err(|_| VectorError::Engine("ANN cache mutex poisoned".into()))?;
        if cache
            .get(&space_id)
            .is_none_or(|entry| entry.space_version <= space_version)
        {
            replace_cached(
                &mut cache,
                space_id,
                Arc::clone(&cached),
                false,
                ann_cache_cap(&self.store),
            );
        }
        Ok(cached)
    }

    /// Keeps a space's cached ANN generation current after a bind commit
    /// instead of leaving the next read to rebuild it. Best-effort: does
    /// nothing unless the commit's space version row chains onto the cached
    /// one (`prev_ci == cached.space_version` and `ci == commit_index`) —
    /// commits to other spaces or tenants never break the chain —
    /// and every absorbed bind is `Ready` at that commit. Skipping is always
    /// safe: the next read sees a different space version and rebuilds.
    ///
    /// Absorb only appends to the hot segment; freezing and merging happen
    /// in [`Self::maintain_segments`], off the write path.
    pub(crate) fn incrementally_absorb_binds(
        &self,
        space_id: u64,
        commit_index: u64,
        binds: Vec<(AnnEntry, Vec<f32>)>,
        dims: u32,
        similarity: rushdb_types::occurrence::Similarity,
    ) {
        if binds.is_empty() {
            return;
        }
        let Ok(view) = self.store.read_view() else {
            return;
        };
        let tenant = self.tenant();
        let Ok((prev, version)) = space_version(&view, tenant, space_id) else {
            return;
        };
        if version != commit_index {
            return;
        }
        // `expect_live_hash` binds may have been stored as stale/retired.
        let all_ready = binds.iter().all(|(entry, _)| {
            view.get(&rushdb_types::keys::emb_binding_key(
                tenant,
                space_id,
                entry.source.kind,
                entry.source.owner_ord,
                entry.source.pid,
                entry.source.elem,
            ))
            .ok()
            .flatten()
            .and_then(|raw| rushdb_types::occurrence::BindingValue::decode(&raw))
            .is_some_and(|binding| binding.status == BindingStatus::Ready)
        });
        drop(view);
        if !all_ready {
            return;
        }
        let Ok(mut cache) = self.ann_cache.lock() else {
            return;
        };
        let Some(cached) = cache.get(&space_id).cloned() else {
            return;
        };
        if cached.space_version != prev {
            return;
        }
        #[allow(
            irrefutable_let_patterns,
            reason = "refutable only with --features turbovec, which adds AnnBacking::Provider"
        )]
        let AnnBacking::Segments(set) = &cached.backing
        else {
            return;
        };
        // A fork, never the set an in-flight reader may be searching.
        let new_set = set.fork();
        let mut entries = cached.generation.entries.clone();
        for (entry, vector) in binds {
            let segment_entry = crate::segment::SegmentEntry {
                slot: entry.slot,
                source: entry.source,
                value_hash: entry.value_hash,
            };
            new_set.push_to_hot(segment_entry, vector);
            // `generation.entries` is a heuristic-only list (emptiness,
            // `requested` bound, selectivity sample): dedup by source so
            // rebinds cannot grow it without bound.
            entries.retain(|e| ann_source_key(e.source) != ann_source_key(entry.source));
            entries.push(entry);
        }
        // Backstop only: maintenance normally freezes at the threshold.
        if new_set.newest_hot_len() >= HOT_SEGMENT_BACKSTOP {
            let path = self.space_segment_path(space_id);
            let _ = new_set.freeze_newest_hot(dims, similarity, self.graph_scalar, path.as_deref());
        }
        let assignments = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.slot, i))
            .collect();
        let generation = AnnGeneration {
            space_id,
            pivots: vec![],
            assignments,
            entries,
        };
        let backing = AnnBacking::Segments(Arc::new(new_set));
        let Ok(reservation) = reserve_generation(&self.store, &backing, &generation, cached.dims)
        else {
            // Budget exhausted for the grown generation: keep the older
            // entry; the next read sees the newer version and rebuilds.
            return;
        };
        cache.insert(
            space_id,
            Arc::new(CachedAnn::new(
                commit_index,
                cached.dims,
                generation,
                backing,
                reservation,
            )),
        );
    }

    /// The retirement-side counterpart of [`Self::incrementally_absorb_binds`]:
    /// removes `retired` from the live map of the cached set. Same version
    /// chain. A commit that also marked bindings stale (`stale > 0`) is not
    /// absorbed: its stale sources are not reported, so the next read
    /// rebuilds.
    pub(crate) fn incrementally_absorb_retirements(
        &self,
        space_id: u64,
        commit_index: u64,
        retired: &[SourceRef],
        stale: usize,
    ) {
        if retired.is_empty() || stale > 0 {
            return;
        }
        let Ok(view) = self.store.read_view() else {
            return;
        };
        let Ok((prev, version)) = space_version(&view, self.tenant(), space_id) else {
            return;
        };
        drop(view);
        if version != commit_index {
            return;
        }
        let Ok(mut cache) = self.ann_cache.lock() else {
            return;
        };
        let Some(cached) = cache.get(&space_id).cloned() else {
            return;
        };
        if cached.space_version != prev {
            return;
        }
        #[allow(
            irrefutable_let_patterns,
            reason = "refutable only with --features turbovec, which adds AnnBacking::Provider"
        )]
        let AnnBacking::Segments(set) = &cached.backing
        else {
            return;
        };
        let new_set = set.fork();
        for &source in retired {
            new_set.tombstone(source);
        }
        let retired_keys: std::collections::HashSet<(u8, u64, u64, u64)> =
            retired.iter().map(|&s| ann_source_key(s)).collect();
        let mut entries = cached.generation.entries.clone();
        entries.retain(|e| !retired_keys.contains(&ann_source_key(e.source)));
        let assignments = entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.slot, i))
            .collect();
        let generation = AnnGeneration {
            space_id,
            pivots: vec![],
            assignments,
            entries,
        };
        let backing = AnnBacking::Segments(Arc::new(new_set));
        let Ok(reservation) = reserve_generation(&self.store, &backing, &generation, cached.dims)
        else {
            return;
        };
        cache.insert(
            space_id,
            Arc::new(CachedAnn::new(
                commit_index,
                cached.dims,
                generation,
                backing,
                reservation,
            )),
        );
    }

    /// Background segment maintenance for every cached space: freeze
    /// a hot segment that reached [`HOT_SEGMENT_FREEZE_THRESHOLD`], then run
    /// at most one size-tiered merge (reading the live entries' canonical
    /// vectors from a current snapshot). The work happens on a fork, outside
    /// the cache lock; it is published only if the cache entry is still the
    /// one it started from (`Arc::ptr_eq`), otherwise it is discarded and the
    /// next tick retries. Returns the number of spaces changed.
    ///
    /// # Errors
    /// Returns [`VectorError`] when the cache lock is poisoned or a snapshot
    /// cannot be opened; a failed build for one space is skipped.
    pub fn maintain_segments(&self) -> Result<usize, VectorError> {
        let spaces: Vec<(u64, Arc<CachedAnn>)> = self
            .ann_cache
            .lock()
            .map_err(|_| VectorError::Engine("ANN cache mutex poisoned".into()))?
            .iter()
            .map(|(id, cached)| (*id, Arc::clone(cached)))
            .collect();
        let mut changed = 0;
        for (space_id, cached) in spaces {
            // A shutting-down store waits for this pass: stop between spaces.
            if self.store.maintenance_aborted() {
                break;
            }
            #[allow(
                irrefutable_let_patterns,
                reason = "refutable only with --features turbovec, which adds AnnBacking::Provider"
            )]
            let AnnBacking::Segments(set) = &cached.backing
            else {
                continue;
            };
            let dims = u32::try_from(cached.dims).unwrap_or(u32::MAX);
            // ANN is only built for cosine spaces (others answer exactly).
            let similarity = rushdb_types::occurrence::Similarity::Cosine;
            let fork = set.fork();
            let started = std::time::Instant::now();
            let mut touched = fork
                .freeze_hot_at_least(
                    HOT_SEGMENT_FREEZE_THRESHOLD,
                    dims,
                    similarity,
                    self.graph_scalar,
                    self.space_segment_path(space_id).as_deref(),
                )
                .unwrap_or_else(|error| {
                    tracing::warn!(space_id, %error, "freezing the hot ANN segment failed");
                    false
                });
            let froze = touched;
            // What this pass froze, before it merges: a segment frozen and
            // merged away in the same pass is in neither `set` nor `fork`.
            let frozen = fork.fork();
            let mut merged = 0;
            let mergeable = self.store.vector_cache_budget().map_or(0, |budget| {
                budget.available() / build_estimate(1, cached.dims, self.graph_scalar).max(1)
            });
            let merge = (!self.store.maintenance_aborted())
                .then(|| fork.merge_candidates(HOT_SEGMENT_FREEZE_THRESHOLD, mergeable));
            if let Some(ids) = merge.flatten() {
                let ok = self.merge_into(&fork, space_id, &ids, dims, similarity)?;
                merged = if ok { ids.len() } else { 0 };
                touched |= ok;
            }
            if !touched {
                continue;
            }
            let backing = AnnBacking::Segments(Arc::new(fork));
            let reserved =
                reserve_generation(&self.store, &backing, &cached.generation, cached.dims);
            // One event per maintenance outcome.
            tracing::debug!(
                target: "rushdb_vector::maintain",
                space_id,
                froze,
                merged,
                elapsed_ms = started.elapsed().as_millis(),
                bytes = measured_backing_bytes(&backing, &cached.generation, cached.dims),
                reserved = reserved.is_ok(),
                "segment maintenance"
            );
            let discard = |backing: &AnnBacking| {
                // Only the segments this pass built, never ones `set` holds.
                frozen.supersede_absent_from(set);
                fork_set(backing).supersede_absent_from(set);
            };
            let Ok(reservation) = reserved else {
                discard(&backing);
                continue;
            };
            let mut cache = self
                .ann_cache
                .lock()
                .map_err(|_| VectorError::Engine("ANN cache mutex poisoned".into()))?;
            if cache
                .get(&space_id)
                .is_some_and(|current| Arc::ptr_eq(current, &cached))
            {
                // Merged-away segments go once their last reader drops.
                set.supersede_absent_from(fork_set(&backing));
                frozen.supersede_absent_from(fork_set(&backing));
                cache.insert(
                    space_id,
                    Arc::new(CachedAnn::new(
                        cached.space_version,
                        cached.dims,
                        cached.generation.clone(),
                        backing,
                        reservation,
                    )),
                );
                changed += 1;
            } else {
                // An absorb or rebuild won the race; drop this work (only
                // the segments it built, never ones the winner shares).
                drop(cache);
                discard(&backing);
            }
        }
        Ok(changed)
    }

    /// Merge the segments `ids` of `set` into one frozen segment of their
    /// live entries. `Ok(false)` when a live entry's vector is no longer
    /// readable (its slot was reclaimed) or the build fails: the merge waits
    /// for a rebuild instead.
    fn merge_into(
        &self,
        set: &crate::segment::SegmentSet,
        space_id: u64,
        ids: &[u64],
        dims: u32,
        similarity: rushdb_types::occurrence::Similarity,
    ) -> Result<bool, VectorError> {
        let entries = set.live_entries_in(ids);
        if entries.is_empty() {
            return Ok(set.replace_merged(ids, None));
        }
        // Reserved before decoding; released once the merged
        // segment is built (its retained size is charged with the set).
        let Some(_building) = self.store.vector_cache_budget().and_then(|budget| {
            budget
                .try_reserve(build_estimate(
                    entries.len(),
                    dims as usize,
                    self.graph_scalar,
                ))
                .ok()
        }) else {
            return Ok(false);
        };
        let view = self.store.read_view()?;
        let tenant = self.tenant();
        // A reclaimed slot fails the build: the merge waits for a rebuild.
        let slots: Vec<u64> = entries.iter().map(|entry| entry.slot).collect();
        let vectors = |i: usize| {
            view.with_value(
                &emb_vector_key(tenant, space_id, slots[i]),
                |raw| match raw {
                    Some(raw) => crate::decode_vector(Some(raw), dims),
                    None => Err(VectorError::Engine("merged vector slot reclaimed".into())),
                },
            )?
        };
        let merged = match self.space_segment_path(space_id) {
            Some(path) => crate::segment::FrozenSegment::build(
                entries,
                vectors,
                dims,
                similarity,
                self.graph_scalar,
                &path,
            ),
            None => crate::segment::FrozenSegment::build_in_memory(
                entries,
                vectors,
                dims,
                similarity,
                self.graph_scalar,
            ),
        };
        drop(view);
        let Ok(merged) = merged else {
            return Ok(false);
        };
        Ok(set.replace_merged(ids, Some(crate::segment::Segment::Frozen(merged))))
    }

    /// Rebuilds one generation from canonical segments in slot order.
    ///
    /// # Errors
    ///
    /// Returns an error string when the snapshot, alias lookup, provider
    /// build, manifest commit, or ANN cache lock fails.
    pub fn build_ann(&self, space_alias: &str) -> Result<AnnGeneration, String> {
        self.assemble_and_publish(space_alias, false)
    }

    /// Like [`Self::build_ann`], but reopens the space's persisted segments
    /// first and builds only the bindings none of them covers: a segment
    /// entry whose binding was retired, rebound or changed (slot and value
    /// hash compared) is dropped from it, so the generation is the same as a
    /// full rebuild's at the cost of the changed bindings alone. Used after
    /// a revalidation, which retires stale bindings and changes little else.
    ///
    /// # Errors
    ///
    /// The same as [`Self::build_ann`].
    pub fn refresh_ann(&self, space_alias: &str) -> Result<AnnGeneration, String> {
        self.assemble_and_publish(space_alias, true)
    }

    fn assemble_and_publish(
        &self,
        space_alias: &str,
        reopen: bool,
    ) -> Result<AnnGeneration, String> {
        let snap = self.snapshot().map_err(|e| e.to_string())?;
        let space = self
            .lookup_space_in_view(&snap, space_alias)
            .map_err(|e| e.to_string())?
            .ok_or("unknown alias")?;
        let source_commit_index = snap.commit_index();
        let (_, version) =
            space_version(&snap, self.tenant(), space.space_id).map_err(|e| e.to_string())?;
        let (generation, backing, reservation) = self
            .assemble(&snap, &space, reopen, None)
            .map_err(|error| match error {
                VectorError::AnnBudget(reason) => format!("ANN build memory budget: {reason}"),
                other => other.to_string(),
            })?
            .ok_or("an unbounded build declined")?;
        let manifest = AnnManifest {
            format_version: 1,
            source_commit_index,
            input_fingerprint: Self::generation_fingerprint(&generation),
            entries: generation.entries.len(),
            provider: backing.name().to_string(),
        };
        drop(snap);
        let manifest_key = self.ann_manifest_key(space.space_id);
        let manifest_bytes = serde_json::to_vec(&manifest).map_err(|e| e.to_string())?;
        let tenant = self.tenant();
        let store = self.store.clone();
        match store
            .commit_for_tenant(&tenant, uuid::Uuid::now_v7(), move |_ci, _txn| {
                let mut batch = crate::empty_batch(tenant);
                batch
                    .mutations
                    .push(rushdb_types::command::Mutation::SetMetaBlob {
                        key: manifest_key,
                        value: manifest_bytes,
                    });
                Ok((batch, ()))
            })
            .map_err(|e| e.to_string())?
        {
            rushdb_storage::CommitOutcome::Committed { .. } => {}
            rushdb_storage::CommitOutcome::Conflicted(error) => return Err(error),
        }
        let mut cache = self
            .ann_cache
            .lock()
            .map_err(|_| "ANN cache mutex poisoned".to_string())?;
        // A full build replaces the old generation's segment files; a
        // refresh reopened them, so retiring them would delete what the new
        // generation maps.
        replace_cached(
            &mut cache,
            space.space_id,
            Arc::new(CachedAnn::new(
                version,
                space.dims as usize,
                generation.clone(),
                backing,
                reservation,
            )),
            !reopen,
            ann_cache_cap(&self.store),
        );
        Ok(generation)
    }

    /// Filter-aware approximate search among `candidates` with exact
    /// rerank; falls back to exhaustive scan whenever the generation cannot
    /// answer confidently.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::Conflict`] for an unknown alias,
    /// [`VectorError::DimMismatch`] or [`VectorError::InvalidVector`] for a
    /// bad query, and [`VectorError::Storage`] when a cached generation's
    /// segments are corrupt.
    #[allow(clippy::too_many_arguments)]
    pub fn search_ann(
        &self,
        space_alias: &str,
        query: &[f32],
        k: usize,
        ef: usize,
        candidates: Candidates<'_>,
    ) -> Result<Vec<ScoredSource>, VectorError> {
        let snap = self.snapshot()?;
        let Some(space) = self.lookup_space_in_view(&snap, space_alias)? else {
            return Err(VectorError::Conflict("unknown alias".into()));
        };
        self.search_ann_in_view(&snap, &space, query, k, ef, candidates)
    }

    /// Approximate top-`k` search among `candidates` within a caller-owned
    /// view. The view must belong to this engine's store.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::Storage`] when `snap` belongs to another store
    /// or a cached generation's segments are corrupt,
    /// [`VectorError::DimMismatch`] or [`VectorError::InvalidVector`] for a
    /// bad query, and [`VectorError::Engine`] when the ANN cache mutex is
    /// poisoned.
    pub fn search_ann_in_view(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
        query: &[f32],
        k: usize,
        ef: usize,
        candidates: Candidates<'_>,
    ) -> Result<Vec<ScoredSource>, VectorError> {
        Ok(self
            .ann_in_view(
                snap,
                space,
                query,
                k,
                ef,
                candidates,
                None,
                crate::segment::GraphWalk::Usearch,
            )?
            .0)
    }

    /// [`Self::search_ann_in_view`] keeping only hits scoring at least
    /// `min_score`, and reporting which path answered: ANN, or exact search
    /// after one of the fallbacks below.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn ann_in_view(
        &self,
        snap: &ReadView,
        space: &crate::EmbeddingSpace,
        query: &[f32],
        k: usize,
        ef: usize,
        candidates: Candidates<'_>,
        min_score: Option<f32>,
        walk: crate::segment::GraphWalk,
    ) -> Result<(Vec<ScoredSource>, SearchPath), VectorError> {
        let exact =
            |reason: FallbackReason| -> Result<(Vec<ScoredSource>, SearchPath), VectorError> {
                Ok((
                    self.exact_in_view(snap, space, query, k, candidates, min_score)?,
                    SearchPath::ExactFallback(reason),
                ))
            };
        self.validate_view(snap)?;
        let tenant = self.tenant();
        if query.len() != space.dims as usize {
            return Err(VectorError::DimMismatch(space.dims, query.len()));
        }
        if query.iter().any(|v| !v.is_finite()) {
            return Err(VectorError::InvalidVector(
                "query components must be finite".into(),
            ));
        }
        if k == 0 {
            return Ok((Vec::new(), SearchPath::Ann));
        }
        // The built-in providers gather by cosine. Exact reranking cannot
        // recover candidates absent from that cosine neighborhood for
        // dot-product or Euclidean spaces, so qualify those metrics by using
        // the exact path until a metric-aware provider is available.
        if space.similarity != rushdb_types::occurrence::Similarity::Cosine {
            return exact(FallbackReason::Metric);
        }
        let mut profile = SearchProfile::start();
        // The ANN is a cache over the canonical vectors: when the budget
        // cannot admit a build, answer exactly instead of failing the query
        // (C9, cloud-capacity F10).
        // A search waits for the persisted segments to be reopened, not for
        // bindings no segment covers to be indexed: past a small tail that
        // build is the background warm-up's, and this search answers exactly.
        let cached = match self.current_ann_within(snap, space, Some(INLINE_BUILD_MAX)) {
            Ok(Some(cached)) => cached,
            Ok(None) => return exact(FallbackReason::Warming),
            Err(VectorError::AnnBudget(_)) => {
                ANN_EXACT_FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return exact(FallbackReason::Budget);
            }
            Err(error) => return Err(error),
        };
        profile.cache_resolved();
        let gen = &cached.generation;
        if gen.entries.is_empty() {
            return Ok((Vec::new(), SearchPath::Ann));
        }
        let requested = ef.max(k).min(gen.entries.len());

        // An owner set is filtered during the graph walk (`SegmentSet::search`),
        // so the gather is `requested` sources that all pass: no gather
        // inflation and no selectivity guess.
        let prepared = crate::kernel::PreparedQuery::new(query, space.similarity);
        let arena = self.arena(snap, space);
        let rerank =
            |source: SourceRef, slot: u64, value_hash: u64| -> Result<ScoredSource, VectorError> {
                let key = emb_vector_key(tenant, space.space_id, slot);
                let stored = |raw: Option<&[u8]>| raw.and_then(|raw| prepared.score_stored(raw));
                let score = crate::arena::score_slot(arena.as_deref(), &prepared, slot, || {
                    profile.time_get(|| snap.with_value(&key, stored))
                })?;
                Ok(ScoredSource {
                    source,
                    score,
                    value_hash,
                })
            };

        let (candidate_count, mut out) = match &cached.backing {
            AnnBacking::Segments(set) => set.search_walking(
                query,
                k,
                requested,
                space.similarity,
                candidates,
                walk,
                |entry| rerank(entry.source, entry.slot, entry.value_hash),
            )?,
            #[cfg(feature = "turbovec")]
            AnnBacking::Provider(provider) => {
                // turbovec has no filtered search, so its gather is
                // post-filtered. An owner set gives the exact selectivity
                // (owners over entries), and the gather is widened by its
                // inverse so about `requested` candidates survive; an
                // under-filled gather is answered exactly (`lowConfidence`).
                let gather = match candidates.owner_count() {
                    Some(owners) => {
                        let owners = usize::try_from(owners.max(1)).unwrap_or(usize::MAX);
                        requested
                            .saturating_mul(gen.entries.len())
                            .div_ceil(owners)
                            .clamp(requested, gen.entries.len())
                    }
                    None => requested,
                };
                let gathered: Vec<AnnEntry> = provider
                    .gather(query, gather, gather.max(ef))
                    .into_iter()
                    .filter_map(|idx| gen.entries.get(idx).cloned())
                    .filter(|entry| candidates.admits(entry.source))
                    .collect();
                let count = gathered.len();
                let scored: Vec<ScoredSource> = gathered
                    .iter()
                    .map(|e| rerank(e.source, e.slot, e.value_hash))
                    .collect::<Result<_, VectorError>>()?;
                (count, scored)
            }
        };

        if candidate_count < k.min(ef) {
            // degradation contract: not enough confidence -> exact scan
            return exact(FallbackReason::LowConfidence);
        }

        out.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        out.truncate(k);
        if let Some(min) = min_score {
            out.retain(|hit| hit.score >= min);
        }
        profile.emit(candidate_count);
        Ok((out, SearchPath::Ann))
    }
}

/// How much of a space its reopened segments cover (VEC-4: bindings no
/// persisted segment covers are rebuilt before the space answers by ANN).
fn log_reopen(space: u64, set: &crate::segment::SegmentSet, bindings: usize, uncovered: usize) {
    tracing::info!(
        target: "rushdb_vector::maintain",
        space,
        segments = set.frozen_count(),
        bindings,
        uncovered,
        "reopened the space's persisted segments"
    );
}

/// Whole-search timings (cache lookup, storage reads
/// during rerank, total), emitted as one `rushdb_vector::search` debug event
/// only when that target is enabled; otherwise every method is a no-op.
struct SearchProfile {
    started: Option<std::time::Instant>,
    cache: std::time::Duration,
    get: std::cell::Cell<std::time::Duration>,
}

impl SearchProfile {
    fn start() -> Self {
        Self {
            started: tracing::enabled!(target: "rushdb_vector::search", tracing::Level::DEBUG)
                .then(std::time::Instant::now),
            cache: std::time::Duration::ZERO,
            get: std::cell::Cell::new(std::time::Duration::ZERO),
        }
    }

    fn cache_resolved(&mut self) {
        if let Some(started) = self.started {
            self.cache = started.elapsed();
        }
    }

    fn time_get<T>(&self, read: impl FnOnce() -> T) -> T {
        let Some(_) = self.started else {
            return read();
        };
        let began = std::time::Instant::now();
        let value = read();
        self.get.set(self.get.get() + began.elapsed());
        value
    }

    fn emit(&self, gathered: usize) {
        if let Some(started) = self.started {
            tracing::debug!(
                target: "rushdb_vector::search",
                cache_us = self.cache.as_micros(),
                rerank_get_us = self.get.get().as_micros(),
                total_us = started.elapsed().as_micros(),
                gathered,
                "ann search"
            );
        }
    }
}

/// Load the `Ready` bindings for one space in stable slot order. Metadata and
/// generation builders share this so both agree on the fingerprint input.
fn load_ready_bindings<R: TryRead>(
    r: &R,
    t: TenantId,
    space_id: u64,
) -> Result<Vec<rushdb_types::occurrence::EmbeddingBinding>, VectorError> {
    let mut bindings = Vec::new();
    crate::for_each_binding(r, t, space_id, &mut |binding| {
        if binding.status == BindingStatus::Ready {
            bindings.push(binding);
        }
        true
    })?;
    bindings.sort_by_key(|b| b.vector_slot);
    Ok(bindings)
}

/// `load_ready_bindings`, projected straight into `segment::SegmentEntry`s
/// with **no vector decode at all** — metadata only, same cost as the
/// fingerprint check. A cache miss reconciles reopened segments against it
/// and decodes only what they do not cover.
pub(crate) fn load_ready_segment_entries<R: TryRead>(
    r: &R,
    t: TenantId,
    space_id: u64,
) -> Result<Vec<crate::segment::SegmentEntry>, VectorError> {
    Ok(load_ready_bindings(r, t, space_id)?
        .into_iter()
        .map(|b| crate::segment::SegmentEntry {
            slot: b.vector_slot,
            source: SourceRef {
                kind: b.owner_kind,
                owner_ord: b.owner_ord,
                pid: b.pid,
                elem: b.elem,
            },
            value_hash: b.source_hash,
        })
        .collect())
}

/// The heuristic entry list of a generation over `bindings` (slot order):
/// emptiness, the `requested` bound and the selectivity sample read it.
fn generation_of(space_id: u64, bindings: &[crate::segment::SegmentEntry]) -> AnnGeneration {
    let entries: Vec<AnnEntry> = bindings
        .iter()
        .map(|entry| AnnEntry {
            slot: entry.slot,
            source: entry.source,
            pivot: 0,
            value_hash: entry.value_hash,
        })
        .collect();
    let assignments = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.slot, i))
        .collect();
    AnnGeneration {
        space_id,
        pivots: vec![],
        assignments,
        entries,
    }
}

/// The segment set of a backing this module just built (always segments).
fn fork_set(backing: &AnnBacking) -> &crate::segment::SegmentSet {
    #[allow(
        irrefutable_let_patterns,
        reason = "refutable only with --features turbovec, which adds AnnBacking::Provider"
    )]
    let AnnBacking::Segments(set) = backing
    else {
        unreachable!("maintenance only forks segment backings")
    };
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic synthetic vectors: `n` vectors of `dims` dims with a
    /// seeded offset so consecutive vectors are meaningfully distinct.
    #[expect(
        clippy::cast_precision_loss,
        reason = "synthetic test data maps small integers into unit-scale f32 jitter where full precision is irrelevant"
    )]
    fn synth(n: usize, dims: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut state = seed;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) as f32 / (1u64 << 31) as f32) - 0.5
        };
        (0..n)
            .map(|i| (0..dims).map(|_| next() + ((i % 3) as f32) * 0.1).collect())
            .collect()
    }

    /// Synthetic `segment::SegmentEntry`s matching `vectors`' length, for
    /// tests that build a `FrozenSegment` directly.
    fn synth_segment_entries(vectors: &[Vec<f32>]) -> Vec<crate::segment::SegmentEntry> {
        (0..vectors.len())
            .map(|i| crate::segment::SegmentEntry {
                slot: i as u64,
                source: SourceRef {
                    kind: rushdb_types::ids::OwnerKind::Record,
                    owner_ord: i as u64,
                    pid: 1,
                    elem: 0,
                },
                value_hash: i as u64,
            })
            .collect()
    }

    #[test]
    fn low_dim_spaces_never_use_the_provider() {
        // < 256 dims, or not a multiple of 8: always segments.
        for dims in [2, 128, 200, 255, 300] {
            assert!(!wants_provider(dims), "dims={dims}");
        }
    }

    /// Repeated-build regression (P15, carried over from the former
    /// `hnsw_rs` provider): many independent builds over the same clustered
    /// corpus must keep top-8 recall at or above 7/8. `hnsw_rs`'s internal
    /// topology invariant (no disconnected base-layer point) was specific to
    /// that library's own graph representation and had no `usearch`
    /// equivalent exposed through this crate's API; recall is the
    /// provider-agnostic property that actually matters, and is what this
    /// keeps testing.
    #[test]
    #[expect(
        clippy::cast_precision_loss,
        reason = "synthetic cluster labels and grid jitter are tiny integers mapped into f32 coordinates"
    )]
    fn repeated_builds_keep_recall_high() {
        // Two well-separated clusters so exact top-8 is well-defined.
        let n = 64usize;
        let vectors: Vec<Vec<f32>> = (0..n)
            .map(|i| {
                let cluster = (i % 2) as f32;
                let jitter = ((i * 37) % 100) as f32 / 100.0 - 0.5;
                if cluster == 0.0 {
                    vec![0.9 + jitter * 0.05, 0.1 + jitter * 0.05]
                } else {
                    vec![0.1 + jitter * 0.05, 0.9 + jitter * 0.05]
                }
            })
            .collect();
        let queries: Vec<Vec<f32>> = vec![
            vec![0.92, 0.08],
            vec![0.05, 0.95],
            vec![0.88, 0.12],
            vec![0.12, 0.88],
            vec![0.91, 0.09],
            vec![0.09, 0.91],
            vec![0.93, 0.07],
            vec![0.07, 0.93],
        ];

        let entries = synth_segment_entries(&vectors);
        let mut recall_failures = 0usize;
        let mut trials = 0usize;
        for _ in 0..600 {
            let provider = crate::segment::FrozenSegment::build_in_memory(
                entries.clone(),
                |i: usize| Ok(&vectors[i]),
                2,
                rushdb_types::occurrence::Similarity::Cosine,
                crate::segment::NEW_GRAPH_SCALAR,
            )
            .unwrap();

            for query in &queries {
                let exact = {
                    let mut scored: Vec<(f32, usize)> = vectors
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            (
                                crate::score(
                                    query,
                                    v,
                                    rushdb_types::occurrence::Similarity::Cosine,
                                ),
                                i,
                            )
                        })
                        .collect();
                    scored
                        .sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                    scored
                        .into_iter()
                        .take(8)
                        .map(|(_, i)| i)
                        .collect::<Vec<_>>()
                };
                let gathered: Vec<usize> = provider
                    .gather(query, 24, 24, None)
                    .into_iter()
                    .take(24)
                    .collect();
                let mut reranked: Vec<usize> = gathered;
                reranked.sort_by(|a, b| {
                    crate::score(
                        query,
                        &vectors[*b],
                        rushdb_types::occurrence::Similarity::Cosine,
                    )
                    .partial_cmp(&crate::score(
                        query,
                        &vectors[*a],
                        rushdb_types::occurrence::Similarity::Cosine,
                    ))
                    .unwrap_or(std::cmp::Ordering::Equal)
                });
                reranked.truncate(8);
                let overlap = reranked.iter().filter(|idx| exact.contains(idx)).count();
                trials += 1;
                if overlap < 7 {
                    recall_failures += 1;
                }
            }
        }
        assert_eq!(
            recall_failures, 0,
            "usearch top-8 recall dropped below 7/8 in {recall_failures}/{trials} trials"
        );
    }

    #[test]
    fn high_dim_spaces_use_the_provider_only_with_the_feature() {
        assert_eq!(wants_provider(512), cfg!(feature = "turbovec"));
    }

    /// The pre-build charge of a segment build must cover what the built
    /// segment really holds (the budget gates the build before any
    /// vector is decoded).
    #[test]
    fn build_bytes_estimate_covers_real_segments() {
        for (n, dims) in [(300usize, 16usize), (2_000, 128), (1_000, 768)] {
            let vectors = synth(n, dims, 5);
            let dims32 = u32::try_from(dims).unwrap();
            let built = crate::segment::FrozenSegment::build_in_memory(
                synth_segment_entries(&vectors),
                |i: usize| Ok(&vectors[i]),
                dims32,
                rushdb_types::occurrence::Similarity::Cosine,
                crate::segment::NEW_GRAPH_SCALAR,
            )
            .unwrap();
            let real = built.measured_bytes();
            let estimate = n * crate::segment::build_bytes_per_vector(
                dims32,
                crate::segment::NEW_GRAPH_SCALAR,
            );
            assert!(
                real <= estimate,
                "{n}x{dims}: built segment holds {real} B, estimate {estimate} B"
            );
            assert!(
                estimate <= real * 2,
                "{n}x{dims}: estimate {estimate} B is far above the real {real} B"
            );
        }
    }

    #[cfg(feature = "turbovec")]
    #[test]
    fn turbovec_recall_matches_exact_on_high_dim() {
        let dims = 512;
        let vectors = synth(64, dims, 42);
        let query = vectors[3].clone();
        let exact = {
            let mut scored: Vec<(f32, usize)> = vectors
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    (
                        crate::score(&query, v, rushdb_types::occurrence::Similarity::Cosine),
                        i,
                    )
                })
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            scored
        };

        let entries = synth_segment_entries(&vectors);
        let usearch_provider = crate::segment::FrozenSegment::build_in_memory(
            entries,
            |i: usize| Ok(&vectors[i]),
            u32::try_from(dims).unwrap(),
            rushdb_types::occurrence::Similarity::Cosine,
            crate::segment::NEW_GRAPH_SCALAR,
        )
        .unwrap();
        let turbo = TurboProvider::build(&vectors).unwrap();

        let h = usearch_provider.gather(&query, 8, 24, None);
        let t = turbo.gather(&query, 8, 24);

        // top-1 must agree between providers and exact scan
        assert_eq!(h[0], exact[0].1);
        assert_eq!(t[0], exact[0].1, "turbovec top-1 mismatch");

        // top-8 set overlap: turbovec should keep at least 6/8 of exact
        let overlap = t
            .iter()
            .filter(|idx| exact.iter().take(8).any(|(_, e)| e == *idx))
            .count();
        assert!(overlap >= 6, "turbovec top-8 recall too low: {overlap}/8");
    }
}
