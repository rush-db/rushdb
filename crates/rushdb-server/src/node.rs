//! Embedded database node shared by protocol executors and transports.
//! All engines use one store and every write flows through deterministic
//! commit batches.
//!
//! Where code goes:
//! - this file: `Node`, its tenant handles (`lmpg`, `vector_engine`,
//!   `tx_coordinator`, `scope`) and the request-path plumbing;
//! - `node/bootstrap.rs`: booting a node from its configuration;
//! - `node/settings.rs`: the settings the request path reads;
//! - `node/scan_stats.rs`: property scan statistics and value domains;
//! - `node/hex.rs`: record ids in hex and type names;
//! - one file per area (`catalog`, `queries`, `policy_gate`, `records`,
//!   `vectors`, `retention`, `backup`, ...), and `*_tests.rs` beside them.

mod adapters;
mod backup;
mod catalog;
mod facets;
pub(crate) use facets::only_label;
mod fusion;
mod hybrid;
pub(crate) use hybrid::HybridError;
mod indexes;
mod ingest;
mod key_join;
mod long_text;
mod metrics;
mod observability;
mod paths;
pub(crate) use paths::PathError;
mod policy_gate;
mod queries;
mod records;
mod relationship_reads;
mod relationship_updates;
mod resident_catalog;
mod resident_metrics;
mod writer_holds;
pub(crate) use records::UnlabeledUpsert;
mod relationships;
mod residency;
mod retention;
pub(crate) mod scope;
mod suggestions;
mod transactions;
mod usage;
pub use usage::UsageError;
mod vector_index_meta;
mod vector_mode;
mod vectors;
pub(crate) mod working_set;

mod bootstrap;
mod hex;
mod scan_stats;
mod settings;
pub(crate) use settings::disk_guard_refused;
#[cfg(test)]
pub(crate) fn settings_disk_guard_rejections() -> u64 {
    settings::DISK_GUARD_REJECTIONS.load(std::sync::atomic::Ordering::Relaxed)
}

pub use hex::hex_simple;
use hex::{bytes_from_hex, dashed_from_hex, logical_type_name, schema_json_type, type_name_str};
pub(crate) use scan_stats::ValueDomainIndex;
use scan_stats::{paginate_entries, PropertyScanStats};

use scope::RequestScope;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rushdb_lmpg::import;
use rushdb_lmpg::reader::try_access as access;
use rushdb_query::SearchRequest;
use rushdb_types::ids::{OwnerKind, RecordId, RelationshipId, TenantId};
use rushdb_types::keys::{key, P_FAMILY_SIG};

type PropertyMetadata =
    BTreeMap<String, Vec<(u64, String, String, rushdb_types::model::LogicalType)>>;

type PropertyAggregate = (String, u64);
type RelationshipAggregate = (u64, BTreeMap<String, PropertyAggregate>);

const MAX_CURSOR_PAGE_SIZE: u64 = 10_000;
/// Node-wide cap for serialized cursor request state retained alongside pinned
/// read views. The view itself is owned by storage and is bounded separately.
const MAX_RESIDENT_CURSOR_BYTES: usize = 64 * 1024 * 1024;
/// A Protocol v1 cursor holds a storage read view.  It is deliberately kept
/// server-local: its opaque id has no meaning after a process restart.
struct ResultCursor {
    tenant: TenantId,
    /// Policy generation captured when the cursor was created. A context-bound
    /// continuation must use the same generation or fail closed.
    policy_generation: u64,
    /// Ephemeral retention-consumer identity. Cursors die with the process,
    /// so this registration is intentionally not persisted with metadata.
    retention_consumer: String,
    view: Arc<rushdb_storage::ReadView>,
    search: SearchRequest,
    next_offset: u64,
    /// Total matches at cursor creation. The view is pinned, so the total
    /// is invariant across pages: continuations reuse it instead of
    /// re-scanning the match set for a count on every page.
    total: u64,
    expires_at: Instant,
    /// Shared logical-cache reservation for the serialized request state.
    /// Dropping the cursor releases this charge automatically.
    _reservation: Option<rushdb_storage::resources::ByteReservation>,
}

fn cursor_resident_bytes(cursor: &ResultCursor) -> usize {
    // SearchRequest is the variable-sized part of a cursor. Include a fixed
    // allowance for the cursor metadata and map/allocator overhead; the pinned
    // read view is accounted by storage's snapshot budget.
    serde_json::to_vec(&cursor.search).map_or(256, |bytes| bytes.len().saturating_add(256))
}

fn append_bounded_json_response(
    values: &mut Vec<serde_json::Value>,
    encoded_bytes: &mut usize,
    value: serde_json::Value,
    limit: usize,
) -> Result<(), String> {
    let bytes = encoded_len(&value).map_err(|error| format!("encode response row: {error}"))?;
    let next = encoded_bytes.saturating_add(bytes);
    if next > limit {
        return Err(format!(
            "response exceeds configured byte limit ({next} > {limit})"
        ));
    }
    *encoded_bytes = next;
    values.push(value);
    Ok(())
}

/// The length of `value`'s JSON encoding, counted without building it.
fn encoded_len(value: &serde_json::Value) -> serde_json::Result<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// Map a similarity metric string to the engine enum (cosine/dot/euclidean).
pub fn similarity_from_str(s: &str) -> Result<rushdb_types::occurrence::Similarity, String> {
    match s.to_ascii_lowercase().as_str() {
        "cosine" => Ok(rushdb_types::occurrence::Similarity::Cosine),
        "dot" => Ok(rushdb_types::occurrence::Similarity::Dot),
        "euclidean" | "l2" => Ok(rushdb_types::occurrence::Similarity::Euclidean),
        other => Err(format!(
            "unknown similarity metric `{other}` (cosine|dot|euclidean)"
        )),
    }
}

/// Validate a caller-supplied vector index name. The alias is an opaque
/// compatibility key and is never parsed, but a bounded, unparsed-safe charset
/// keeps it addressable and stops custom names from colliding with the engine's
/// derived `emb__...` form. `derived` is the alias this definition would get
/// without a name, which is allowed to use the reserved prefix.
fn validate_index_alias(name: &str, derived: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("vector index name must be 1..=64 bytes".into());
    }
    if name.starts_with("emb__") && name != derived {
        return Err("vector index name must not use the reserved `emb__` prefix".into());
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return Err("vector index name may contain only [A-Za-z0-9._:-]".into());
    }
    Ok(())
}

/// Normalize a vector index owner scope to `"record"` or `"relationship"`.
fn normalize_vector_owner(owner: Option<&str>) -> Result<&'static str, String> {
    match owner.map(str::to_ascii_lowercase).as_deref() {
        None | Some("record" | "node") => Ok("record"),
        Some("relationship" | "edge") => Ok("relationship"),
        Some(other) => Err(format!(
            "unknown vector index owner `{other}` (record|relationship)"
        )),
    }
}

/// Cached `(labels, per-label counts)` for one tenant at one commit index.
type CachedMetadata = std::sync::Arc<(Vec<String>, Vec<(String, u64)>)>;

/// Normalized property name -> declared type name (the property dictionary).
type PropertyTypeMap = std::collections::BTreeMap<String, String>;

/// Embedded database node: one store plus the per-tenant engine instances,
/// metrics, request-scope state, and maintenance caches shared by every
/// transport adapter.
pub struct Node {
    store: Arc<rushdb_storage::Store>,
    base_tenant: TenantId,
    /// When true, a request scope (`X-RushDB-Tenant` / pgwire `database`) is
    /// required and selects the tenant keyspace via the full SHA-256 of the
    /// scope value — collision-free, so no discriminator property is ever
    /// stored on records. `false` is single-tenant mode: no scope, one
    /// fixed keyspace.
    multitenant: bool,
    maintenance: bool,
    transactions: crate::resource_config::TransactionConfig,
    languages: rushdb_protocol::LanguageSet,
    /// Per-tenant in-memory handles, admitted on demand and evicted when
    /// idle.
    residency: residency::TenantResidency,
    /// Emit per-tenant metric series (bounded by `metrics_tenant_limit`).
    metrics_per_tenant: Option<usize>,
    /// WAL archive directory: base backups register there so archive
    /// retention keeps what they need.
    wal_archive_dir: Option<std::path::PathBuf>,
    /// Declared text indexes of every tenant.
    text: std::sync::Arc<rushdb_textsearch::TextIndexes>,
    metrics: Metrics,
    bindings: Vec<(String, u16, bool)>,
    max_request_bytes: usize,
    cursors: std::sync::Mutex<HashMap<String, ResultCursor>>,
    cursor_bytes: std::sync::Mutex<usize>,
    /// Last computed [`rushdb_storage::StorageStatistics`] and when. Refreshed
    /// at most once per scrape interval so `/metrics` never scans per scrape.
    storage_stats:
        std::sync::Mutex<Option<(std::time::Instant, rushdb_storage::StorageStatistics)>>,
    /// Cached per-tenant record-header counts and when. Refreshed off the
    /// request path (the count scans the whole keyspace).
    records_by_tenant_cache:
        std::sync::Mutex<Option<(std::time::Instant, std::collections::BTreeMap<u64, u64>)>>,
    /// Slow-call log threshold in milliseconds; 0 disables the log.
    slow_call_threshold_ms: u64,
    /// Per-tenant share of concurrent bulk requests.
    bulk_share: crate::bulk_share::BulkShare,
    /// Prefix applied to exported Prometheus metric names.
    metrics_prefix: Option<String>,
    /// Only export metric families whose name contains this substring.
    metrics_filter: Option<String>,
    /// Readiness fails below this free-disk percentage; 0 disables the guard.
    disk_space_threshold_percent: u8,
    /// Server-side request deadline in milliseconds (0 = none), applied to
    /// every transport by the protocol executor.
    request_timeout_ms: u64,
    /// Data directory the disk guard inspects (absent for memory stores).
    data_dir: Option<std::path::PathBuf>,
    /// Address advertised in build info; `None` echoes the bind address.
    advertised_address: Option<String>,
    /// Require an explicit index name on vector writes and searches (no
    /// derived `emb__...` alias fallback).
    require_vector_index_name: bool,
    /// See `resources.vector-exact-max-pool`.
    vector_exact_max_pool: crate::resource_config::ExactPool,
    /// See `resources.vector-default-ef`.
    vector_default_ef: usize,
    /// See `resources.vector-filtered-walk`.
    vector_filtered_walk: crate::resource_config::SwitchArg,
    /// See `resources.vector-graph-scalar`.
    vector_graph_scalar: rushdb_vector::GraphScalar,
    /// See `resources.introspection-value-max-chars`.
    introspection_value_max_chars: usize,
    /// Acknowledged floors for active transaction/replica/backup/index
    /// consumers. Slow consumers protect history from retention pruning.
    retention_consumers: std::sync::Mutex<crate::retention::RetentionConsumers>,
    /// The registry as last persisted, and when (unix ms): a persist is a
    /// commit, so it is skipped until the registry has moved enough
    /// (`Node::persist_retention_consumers`).
    retention_persisted: std::sync::Mutex<
        Option<(
            u64,
            std::collections::BTreeMap<String, crate::retention::ConsumerLease>,
        )>,
    >,
    /// Suspect labels too large to re-derive while writes flow, already
    /// logged (SELF-HEAL).
    heal_deferred: std::sync::Mutex<std::collections::BTreeSet<(TenantId, String)>>,
    /// How long the store must be quiet before a large re-derive runs
    /// (`compact-quiesce-seconds`, as for compaction).
    heal_quiet: std::time::Duration,
    /// Owns the optional Raft runtime so it shuts down with the node instead
    /// of being leaked after bootstrap.
    raft_runtime: Option<tokio::runtime::Runtime>,
    /// Bounded blocking executor shared by network transports; embedded
    /// callers use the scheduler owned by `rushdb_engine::Engine` instead.
    scheduler: std::sync::Arc<rushdb_engine::BoundedScheduler>,
    /// `true` while a `--replica-of` task is polling/applying (streaming
    /// replication); writes are rejected meanwhile. Only the task clears it (never
    /// `request_promotion` directly), so a stale batch can never still be
    /// mid-apply once writes are admitted.
    following: std::sync::atomic::AtomicBool,
    /// Operator request (`promote`) the task observes at its next poll.
    follower_stop_requested: std::sync::atomic::AtomicBool,
    /// Maintenance closures on the blocking pool; shutdown drains them before
    /// the final checkpoint.
    maintenance_work: crate::lifecycle::MaintenanceWork,
    /// Wakes the index builder when an index is declared or dropped.
    index_build_wake: std::sync::Arc<tokio::sync::Notify>,
    /// Wakes the text and structural appliers after a write, so an
    /// `eventual` index takes it in milliseconds rather than at the next
    /// tick.
    index_apply_wake: std::sync::Arc<tokio::sync::Notify>,
    /// The background jobs on the job framework, once the server started
    /// them (reported by `/metrics` and `/ready`).
    jobs: std::sync::OnceLock<std::sync::Arc<crate::jobs::Jobs<Node>>>,
}

impl Drop for Node {
    fn drop(&mut self) {
        // The replicator owns the OpenRaft cluster, whose state-machine list
        // includes this store. Clear that back-edge before stopping the
        // runtime or the store remains in a strong cycle and redb cannot be
        // reopened in the same process.
        self.store.set_replicator(None);
        if let Some(runtime) = self.raft_runtime.take() {
            // OpenRaft tasks retain the store/backend while they wind down.
            // Waiting here is required before a same-process reopen; the
            // background-only shutdown path can return while redb still holds
            // its process lock.
            runtime.shutdown_timeout(std::time::Duration::from_secs(5));
        }
    }
}

use metrics::{disk_free_percent, Metrics};

/// Bounded number of distinct sample values surfaced by `describe_properties`.
const SCHEMA_SAMPLE_CAP: usize = 10;

/// Lower bound of [`Node::read_lease_ms`].
const READ_LEASE_FLOOR_MS: u64 = 60_000;
/// Slack past the longest legitimate reader before its lease expires.
const READ_LEASE_GRACE_MS: u64 = 5_000;

impl Node {
    /// The node's text indexes, the one searcher every query surface uses.
    pub(crate) fn text_indexes(&self) -> &std::sync::Arc<rushdb_textsearch::TextIndexes> {
        &self.text
    }

    /// The shared storage engine. Used by background maintenance (GC worker).
    pub(crate) fn store(&self) -> Arc<rushdb_storage::Store> {
        self.store.clone()
    }

    /// Current committed commit index. Public for offline backup tooling.
    #[must_use]
    pub fn committed_version(&self) -> u64 {
        self.store.committed_version()
    }

    /// The store's resident layers. Public for tests that compare resident
    /// answers with storage's.
    #[must_use]
    pub fn residents(&self) -> Arc<rushdb_storage::resident::Residents> {
        Arc::clone(self.store.residents())
    }

    /// `true` while `--replica-of` is polling/applying;
    /// writes are rejected until [`Self::request_promotion`] stops it.
    #[must_use]
    pub fn is_following(&self) -> bool {
        self.following.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Tracker every background maintenance closure is spawned through.
    pub(crate) fn maintenance_work(&self) -> &crate::lifecycle::MaintenanceWork {
        &self.maintenance_work
    }

    /// The index builder's wake-up signal (the `index-builder` job).
    pub(crate) fn index_build_wake(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.index_build_wake)
    }

    /// Report `jobs` (started for this node) in `/metrics` and `/ready`; the
    /// first set started wins.
    pub(crate) fn attach_jobs(&self, jobs: &std::sync::Arc<crate::jobs::Jobs<Node>>) {
        let _ = self.jobs.set(std::sync::Arc::clone(jobs));
    }

    /// The background jobs started for this node, if any.
    pub(crate) fn jobs(&self) -> Option<&std::sync::Arc<crate::jobs::Jobs<Node>>> {
        self.jobs.get()
    }

    /// The index appliers' wake-up signal (the `index-applier` job).
    pub(crate) fn index_apply_wake(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.index_apply_wake)
    }

    /// Request this follower stop replicating and accept local writes.
    /// Asynchronous — only the task clears [`Self::is_following`] once it
    /// actually stops, so poll it until `false` before treating promotion
    /// as complete; this rules out a write racing a still-mid-apply batch.
    pub fn request_promotion(&self) {
        self.follower_stop_requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Polled by the replication task itself; see [`Self::request_promotion`].
    pub(crate) fn follower_stop_requested(&self) -> bool {
        self.follower_stop_requested
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Called right before the task exits on a stop request; this allows writes, not `request_promotion`.
    pub(crate) fn finish_following(&self) {
        self.store.set_following(false);
        self.following
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// The per-tenant bulk share.
    pub(crate) fn bulk_share(&self) -> &crate::bulk_share::BulkShare {
        &self.bulk_share
    }

    /// Reclaim old MVCC versions and compact the redb backing file.
    ///
    /// # Errors
    ///
    /// Returns a message when the store cannot complete compaction.
    pub fn compact_now(&self) -> Result<u64, String> {
        self.store.compact().map_err(|e| e.to_string())
    }

    fn reap_idle_engines(&self) -> usize {
        self.residency.evict_idle().len()
    }

    /// Apply pending changes of every tenant's text indexes, within
    /// `budget`. Tenants without text indexes cost one catalog read. Returns
    /// the owners applied.
    pub(crate) fn apply_text_indexes(&self, budget: std::time::Duration) -> usize {
        // A follower commits only its leader's records; its text indexes
        // follow the leader's `IndexApplied` (`replication::decode_and_apply`).
        if self.is_following() {
            // A bulk build this node ran as leader stops here: release it.
            if let Err(error) = self.text.finish_bulks() {
                tracing::warn!(%error, "text applier cannot finish its bulk writer");
            }
            return 0;
        }
        let started = std::time::Instant::now();
        let tenants = match self.durable_tenants() {
            Ok(tenants) => tenants,
            Err(error) => {
                tracing::warn!(%error, "text applier cannot enumerate tenants");
                return 0;
            }
        };
        let mut applied = 0usize;
        for tenant in tenants {
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break;
            }
            let has_text = self
                .store
                .read_view()
                .map_err(|e| e.to_string())
                .and_then(|view| {
                    rushdb_lmpg::index::definitions(&view, tenant).map_err(|e| e.to_string())
                })
                .map(|defs| {
                    defs.iter()
                        .any(|def| matches!(def.kind, rushdb_types::index::IndexKind::Text { .. }))
                });
            match has_text {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(%error, %tenant, "text applier cannot read the catalog");
                    continue;
                }
            }
            let lmpg = rushdb_lmpg::Lmpg::new(Arc::clone(&self.store), tenant);
            match self.text.apply_tenant(&lmpg, remaining) {
                Ok(count) => applied = applied.saturating_add(count),
                Err(error) => tracing::warn!(%error, %tenant, "text apply failed"),
            }
        }
        applied
    }
    /// Node-wide sweep; does not require or inspect request tenant scope.
    pub(crate) fn reap_expired_transactions(&self) -> usize {
        self.reap_expired_transactions_as(rushdb_engine::OperationClass::Maintenance)
    }

    /// Execute expiry as an explicitly classified maintenance operation. This
    /// keeps background expiry publication separate from transport writes when
    /// the reaper is called from shutdown or maintenance scheduling.
    fn reap_expired_transactions_as(&self, operation: rushdb_engine::OperationClass) -> usize {
        debug_assert_eq!(operation, rushdb_engine::OperationClass::Maintenance);
        let coordinators = self.residency.coordinators();
        let expired: usize = coordinators
            .iter()
            .map(|coordinator| {
                if self.maintenance() {
                    coordinator.reap_expired_without_autocommit()
                } else {
                    coordinator.reap_expired()
                }
            })
            .sum();
        drop(coordinators);
        expired + self.reap_expired_cursors() + self.reap_idle_engines()
    }

    pub(crate) fn reap_expired_cursors(&self) -> usize {
        let now = Instant::now();
        let mut cursors = self
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut expired = 0usize;
        let mut reclaimed = 0usize;
        let mut released = Vec::new();
        cursors.retain(|_, cursor| {
            if cursor.expires_at > now {
                true
            } else {
                expired = expired.saturating_add(1);
                reclaimed = reclaimed.saturating_add(cursor_resident_bytes(cursor));
                released.push(cursor.retention_consumer.clone());
                false
            }
        });
        drop(cursors);
        for consumer in released {
            self.release_ephemeral_retention_consumer(&consumer);
        }
        if reclaimed > 0 {
            let mut cursor_bytes = self
                .cursor_bytes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *cursor_bytes = cursor_bytes.saturating_sub(reclaimed);
        }
        expired
    }
    /// True when the node requires a request scope selecting the tenant keyspace.
    pub fn multitenant(&self) -> bool {
        self.multitenant
    }

    pub(crate) fn max_response_bytes(&self) -> usize {
        self.max_request_bytes
    }

    pub(crate) fn base_tenant_id(&self) -> TenantId {
        self.base_tenant
    }

    /// Resolve a transport scope to its tenant ordinal. No scope is the
    /// node's base tenant. A scope the directory has never seen is registered
    /// on first use, except on a follower, which cannot commit and resolves it
    /// to [`TenantId::UNREGISTERED`] (owns no keys, so reads are empty).
    ///
    /// # Errors
    /// Returns the storage error when the directory cannot be read or the
    /// registration commit fails.
    pub(crate) fn resolve_scope(&self, scope: Option<&str>) -> Result<TenantId, String> {
        let Some(scope) = scope else {
            return Ok(self.base_tenant);
        };
        let digest = rushdb_types::ids::TenantScope::of(scope);
        if self.following.load(std::sync::atomic::Ordering::Acquire) {
            return self
                .store
                .resolve_tenant(&digest)
                .map(|tenant| tenant.unwrap_or(TenantId::UNREGISTERED))
                .map_err(|error| error.to_string());
        }
        rushdb_lmpg::tenancy::resolve_or_register(&self.store, &digest)
            .map_err(|error| format!("tenant directory: {error}"))
    }

    /// Scheduler fairness key for a transport scope: its resolved tenant, or
    /// the unregistered sentinel when resolution fails (the executor then
    /// reports the failure).
    pub(crate) fn schedule_key(&self, scope: Option<&str>) -> TenantId {
        self.resolve_scope(scope).unwrap_or(TenantId::UNREGISTERED)
    }

    /// True while maintenance mode is active (writes rejected, `/ready` 503).
    pub fn maintenance(&self) -> bool {
        self.maintenance
    }

    /// Convenience [`RequestScope`] resolving to the fixed base tenant.
    ///
    /// For single-tenant/embedded callers only — the production request path
    /// (transports → `ProtocolExecutor`) always constructs an explicit
    /// `RequestScope` from the transport-authenticated scope instead of this.
    /// Safe by construction, not by convention: in single-tenant mode a
    /// `RequestScope` always resolves to the same base tenant regardless of
    /// scope input, so there is no ambient/ordering hazard here — this is a
    /// pure, repeatable function of `self`, not state any earlier call could
    /// have left behind. In multitenant mode, callers that need a specific
    /// tenant must build their own `RequestScope::new(node, Some(scope))`.
    #[must_use]
    pub fn scope(&self) -> RequestScope<'_> {
        RequestScope::new(self, None)
    }

    /// Run a transport operation through the node-wide bounded scheduler.
    ///
    /// RM-3: this is the **single** admission owner for tenant concurrency.
    /// A prior version additionally gated on a separate Node-level
    /// `tenant_inflight` counter here, duplicating the scheduler's own
    /// per-tenant cap at every transport call site; the two were always
    /// configured from the same value and always checked together, so the
    /// duplicate added drift risk (see the scheduler-construction comment)
    /// without adding a distinct policy. Callers get one typed
    /// [`rushdb_engine::SchedulerError::QueueFull`] when the tenant is at
    /// capacity, not two different admission paths to keep in sync.
    pub(crate) fn schedule_for_tenant<R: Send + 'static>(
        &self,
        tenant: TenantId,
        job: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, rushdb_engine::SchedulerError> {
        self.scheduler.execute_for_tenant(tenant, job)
    }
}

impl RequestScope<'_> {
    /// Query plan introspection for `Describe::Explain`: the selected access
    /// path, residual filter, and a bounded scan estimate. Does not execute the
    /// query.
    ///
    /// # Errors
    ///
    /// Returns a message when the label catalog cannot be read for the current
    /// tenant.
    pub fn explain(
        &self,
        query: &rushdb_protocol::QueryDocument,
    ) -> Result<rushdb_protocol::ExplainPlan, String> {
        let snap = Arc::new(self.store.read_view().map_err(|e| e.to_string())?);
        self.explain_in_view(query, &snap)
    }

    /// Build a tenant-scoped engine handle bound to this node's store,
    /// authorizer and the request's bounds.
    #[must_use]
    pub fn lmpg(&self) -> rushdb_lmpg::Lmpg {
        rushdb_lmpg::Lmpg::new_with_authorizer(
            std::sync::Arc::clone(&self.store),
            self.tenant(),
            self.authorizer(),
        )
        .with_request_limits(self.request_limits())
    }

    fn vector_engine(&self) -> Result<std::sync::Arc<rushdb_vector::VectorEngine>, String> {
        let tenant = self.tenant();
        self.residency.vector(tenant, || {
            // The engine outlives this request and serves later ones, so its
            // handle carries the server's bounds only, not this request's.
            let engine =
                rushdb_vector::VectorEngine::new(Arc::new(rushdb_lmpg::Lmpg::new_with_authorizer(
                    std::sync::Arc::clone(&self.store),
                    tenant,
                    self.authorizer(),
                )))
                .with_graph_scalar(self.vector_graph_scalar);
            // A pure in-memory store (no data_dir) has nowhere to persist a
            // frozen ANN segment; segments then stay resident-only.
            match &self.data_dir {
                Some(dir) => engine.with_segments_dir(
                    dir.join("vector-segments")
                        .join(Self::tenant_dir_name(tenant)),
                ),
                None => engine,
            }
        })
    }

    /// Filesystem-safe, collision-free directory name for one tenant's
    /// on-disk ANN segments (`<data_dir>/vector-segments/<this>/space-<id>/`):
    /// the tenant ordinal in hex. Ordinals are never reused, so a purged
    /// tenant's directory can never be adopted by a new tenant.
    fn tenant_dir_name(tenant: TenantId) -> String {
        rushdb_types::keys::tenant_hex(tenant)
    }

    fn tx_coordinator(&self) -> Result<std::sync::Arc<rushdb_tx::TxCoordinator>, String> {
        let tenant = self.tenant();
        self.residency.tx(tenant, || {
            rushdb_tx::TxCoordinator::with_limits_and_max_ttl(
                Arc::clone(&self.store),
                tenant,
                self.transactions.ttl(),
                self.transactions.max_ttl(),
                Some(std::sync::Arc::new(rushdb_authz::ActiveAuthorizer::new(
                    Arc::clone(&self.store),
                    tenant,
                ))),
                self.transactions.limits(),
                self.transactions.max_staged_bytes_per_tenant.0,
            )
        })
    }

    fn existing_tx_coordinator(&self) -> Option<Arc<rushdb_tx::TxCoordinator>> {
        self.residency.existing_tx(self.tenant())
    }

    /// Engine authorizer bound to the persisted active policy (default-deny
    /// in `PolicyEnforced` mode). Evaluated live at every mutation/commit.
    #[must_use]
    pub fn authorizer(&self) -> Option<std::sync::Arc<dyn rushdb_lmpg::Authorizer>> {
        Some(std::sync::Arc::new(rushdb_authz::ActiveAuthorizer::new(
            std::sync::Arc::clone(&self.store),
            self.tenant(),
        )))
    }

    /// Apply the same pinned policy intersection to an aggregate request.
    pub(crate) fn authorize_aggregate_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        request: &rushdb_query::AggregateRequest,
    ) -> Result<rushdb_query::AggregateRequest, String> {
        let search = SearchRequest {
            labels: request.labels.clone(),
            where_: request.where_.clone(),
            related: request.related.clone(),
            pagination: rushdb_query::Pagination {
                skip: 0,
                limit: None,
            },
            ..SearchRequest::default()
        };
        let restricted = self.authorize_search_in_view(view, &search)?;
        if let Some(active) = rushdb_authz::load_active_policy_in_view(view, self.tenant())
            .map_err(|error| error.to_string())?
            .filter(|active| active.mode == rushdb_authz::AuthorizationMode::PolicyEnforced)
        {
            policy_gate::PolicyGate::new(&active.policy).aggregate(&restricted.labels, request)?;
        }
        Ok(rushdb_query::AggregateRequest {
            labels: restricted.labels,
            related: restricted.related,
            ..request.clone()
        })
    }

    /// Persist a policy (bumping the generation); returned JSON carries the
    /// new generation and fingerprint.
    ///
    /// # Errors
    ///
    /// Returns a message when the policy cannot be stored in the engine.
    pub fn security_put_policy(
        &self,
        policy: &rushdb_authz::DataAccessPolicy,
        mode: rushdb_authz::AuthorizationMode,
    ) -> Result<serde_json::Value, String> {
        self.security_put_policy_with_min_count(policy, mode, 0)
    }

    /// [`Self::security_put_policy`] with a small-count threshold for catalog
    /// reads: groups counted over fewer than `min_count` records are
    /// withheld. 0 is no threshold.
    ///
    /// # Errors
    ///
    /// Returns a message when the policy cannot be stored in the engine.
    pub fn security_put_policy_with_min_count(
        &self,
        policy: &rushdb_authz::DataAccessPolicy,
        mode: rushdb_authz::AuthorizationMode,
        min_count: u64,
    ) -> Result<serde_json::Value, String> {
        let ap = rushdb_authz::store_policy_with_min_count(&self.lmpg(), policy, mode, min_count)?;
        Ok(serde_json::json!({
            "generation": ap.generation,
            "mode": format!("{:?}", ap.mode),
            "fingerprint": ap.fingerprint,
            "minCount": ap.min_count,
        }))
    }

    /// Create the typed engine execution state for one already-admitted
    /// transport request. Network adapters still own identity and scope
    /// mapping; this boundary owns the resolved tenant, pinned view, operation
    /// class, and response working-byte budget.
    pub(crate) fn execution_context(
        &self,
        operation: rushdb_engine::OperationClass,
        deadline: Option<std::time::Duration>,
    ) -> Result<rushdb_engine::ExecutionContext, String> {
        rushdb_engine::ExecutionContext::new(
            &self.store,
            self.tenant(),
            operation,
            deadline,
            Some(self.max_response_bytes()),
        )
        .map_err(|error| error.to_string())
    }

    /// [`Self::purge_tenant`] polling `is_cancelled` between purge chunks so a
    /// long purge can be aborted mid-flight (E4 operator trust). Applied chunks
    /// stay applied; the purge is resumable.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    ///
    /// A poisoned tenant engine or transaction registry mutex is recovered.
    pub fn purge_tenant_with_cancel(&self, is_cancelled: &dyn Fn() -> bool) -> Result<u64, String> {
        let lmpg = self.lmpg();
        // tenant() enforces a present request scope in multi-tenant mode; the
        // authorizer bound to the Lmpg is the default-deny gate on mutation.
        let tenant = self.tenant();
        let commit_index = lmpg
            .purge_tenant_cancellable(is_cancelled)
            .map_err(|e| e.to_reason())?;
        // A purge invalidates every tenant-local derived projection and cache.
        // Remove handles even when an external Arc keeps an in-flight request
        // alive; subsequent requests must construct fresh engines.
        if let Err(error) = self.text.remove_tenant(tenant) {
            tracing::warn!(%error, %tenant, "cannot remove purged tenant's text indexes");
        }
        self.residency.remove(tenant);
        // On-disk ANN segments are a rebuildable cache keyed by tenant, not
        // canonical data — same purge boundary as the in-memory engine
        // handle just dropped above. Best-effort: a failure here wastes
        // disk space, never correctness (a stale file under a reused
        // tenant id would still be caught as a fingerprint mismatch).
        if let Some(dir) = &self.data_dir {
            let _ = std::fs::remove_dir_all(
                dir.join("vector-segments")
                    .join(Self::tenant_dir_name(tenant)),
            );
        }
        Ok(commit_index)
    }

    /// Drop every tenant-scoped key for the current request scope in one
    /// deterministic batch commit. Multi-tenant mode requires a request scope
    /// (enforced by `tenant()`); the global commit log/outcome keys survive.
    /// Returns the commit index of the purge.
    ///
    /// # Errors
    ///
    /// Returns a message when the purge batch cannot be committed (for example
    /// when the authorizer denies the mutation).
    pub fn purge_tenant(&self) -> Result<u64, String> {
        self.purge_tenant_with_cancel(&|| false)
    }

    /// Purge the current tenant through the caller-owned execution context.
    /// Deadline expiry is treated like transport cancellation between bounded
    /// purge chunks, while the context remains the authoritative request
    /// boundary for the protocol path.
    pub(crate) fn purge_tenant_with_execution_context(
        &self,
        execution_context: &mut rushdb_engine::ExecutionContext,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<u64, String> {
        execution_context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        let commit_index = self.purge_tenant_with_cancel(&|| {
            is_cancelled() || execution_context.check_deadline().is_err()
        })?;
        Ok(commit_index)
    }

    /// Consistent logical backup. The graph is pinned at the current commit
    /// index and exported as JSONL from a snapshot view while the server keeps
    /// serving writes. In multitenant protocol mode, an empty scope list means
    /// the current request scope and every listed scope must equal it.
    ///
    /// # Errors
    ///
    /// Returns a message when the read view cannot be created, no tenant scope
    /// is set in multitenant mode, the requested scopes do not match the
    /// current scope, or a tenant cannot be exported.
    pub fn backup(
        &self,
        request: &rushdb_protocol::BackupRequest,
    ) -> Result<(u64, Vec<rushdb_protocol::TenantBackup>), String> {
        let snap = self.store.read_view().map_err(|e| e.to_string())?;
        self.backup_in_view(request, &snap)
    }

    /// Export a logical backup from a caller-owned pinned snapshot.
    pub(crate) fn backup_in_view(
        &self,
        request: &rushdb_protocol::BackupRequest,
        snap: &rushdb_storage::ReadView,
    ) -> Result<(u64, Vec<rushdb_protocol::TenantBackup>), String> {
        let commit_index = snap.commit_index();

        // Determine which tenants to export.
        let tenants: Vec<(TenantId, Option<String>)> = if self.multitenant {
            let current = self
                .scope_value()
                .map(str::to_string)
                .ok_or("backup requires a tenant scope")?;
            if request.scopes.iter().any(|scope| scope != &current) {
                return Err("backup scopes must match the current tenant scope".into());
            }
            vec![(self.tenant(), Some(current))]
        } else {
            vec![(self.base_tenant, None)]
        };

        let mut out: Vec<rushdb_protocol::TenantBackup> = Vec::new();
        for (tenant, scope) in tenants {
            let (jsonl, records, relationships) = rushdb_backup::export_tenant_jsonl(snap, tenant)
                .map_err(|e| format!("backup tenant {tenant:?}: {e}"))?;
            out.push(rushdb_protocol::TenantBackup {
                scope,
                jsonl,
                records,
                relationships,
            });
        }
        Ok((commit_index, out))
    }

    /// Exact vector search over one space (DB primitive; embedding
    /// generation stays in the control plane). Returns scored record ids.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn vector_search(
        &self,
        alias: &str,
        vector: &[f32],
        k: usize,
    ) -> Result<Vec<(String, f32)>, String> {
        let tenant = self.tenant();
        let snap = Arc::new(self.store.read_view().map_err(|e| e.to_string())?);
        let vectors = self.vector_engine()?;
        let space = vectors
            .lookup_space_in_view(&snap, alias)
            .map_err(|e| e.to_string())?
            .ok_or("index space missing")?;
        let hits = vectors
            .search_exact_in_view(&snap, &space, vector, k, rushdb_vector::Candidates::All)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for h in hits {
            if h.source.kind != OwnerKind::Record {
                continue;
            }
            if let Some(hdr) = access::record_by_ord(&snap, tenant, h.source.owner_ord)
                .map_err(|e| e.to_string())?
            {
                out.push((crate::node::hex_simple(&hdr.record_id), h.score));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
#[path = "node_read_tests.rs"]
pub(crate) mod node_read_tests;

#[cfg(test)]
#[path = "node/transaction_reaper_tests.rs"]
mod transaction_reaper_tests;

#[cfg(test)]
#[path = "node/follower_alignment_tests.rs"]
mod follower_alignment_tests;

#[cfg(test)]
#[path = "node/backup_tests.rs"]
mod backup_tests;
