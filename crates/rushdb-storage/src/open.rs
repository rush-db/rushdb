//! Opening a store: the in-memory constructor with its budgets and
//! publisher, and attaching the durable redb backends at a path.

use super::{
    adapter_budgets, backend, conflict_window, copy_on_write, derive, derived_health, fair_gate,
    health, layout, materialize, memory_backend, resident, resources, wal, Arc, AtomicBool,
    AtomicU64, BTreeMap, Condvar, Deriver, HashMap, IdAllocator, Mutex, Ordering, RwLock,
    SequencerState, StorageBackend, StorageError, Store, PHASE_FLOOR_TOKENS, PHASE_POOL_NAME,
    PHASE_TOKEN_BYTES,
};
use resources::BudgetClass;

impl Store {
    /// Create an in-memory store with an explicit resource configuration.
    ///
    /// # Errors
    /// Returns [`StorageError::InvalidConfiguration`] when `config` fails
    /// validation, or [`StorageError::ResourceExhausted`] when a byte budget
    /// cannot be created.
    #[expect(
        clippy::too_many_lines,
        reason = "one constructor initializes every field of the store, test hooks included"
    )]
    pub fn new_with_resources(config: resources::StorageResources) -> Result<Self, StorageError> {
        config
            .validate()
            .map_err(|e| StorageError::InvalidConfiguration(e.to_string()))?;
        let resources = resources::ByteBudget::new("store", config.managed_limit_bytes)
            .map_err(|e| StorageError::ResourceExhausted(e.to_string()))?;
        let transaction_resources = resources
            .child("transaction-staging", config.transaction_pool_bytes)
            .map_err(|e| StorageError::InvalidConfiguration(e.to_string()))?;
        // A zero-sized pool is disabled; otherwise it is capped by the root.
        // Request tokens and retained caches leave the last of the managed
        // budget to commits, which fail where a token waits (it falls back
        // to the floor below) and a cache only misses.
        // Both give way to the commit and request classes: a reservation of
        // those short at the root first evicts retained entries (revamp 8).
        let headroom = config.managed_limit_bytes / 16;
        let (request, retained) = (BudgetClass::Request, BudgetClass::Retained);
        let phase_resources = (config.phase_budget_bytes > 0)
            .then(|| {
                let bytes = config.phase_budget_bytes.min(config.managed_limit_bytes);
                resources.child_leaving(PHASE_POOL_NAME, bytes, headroom, request)
            })
            .transpose()
            .map_err(|e| StorageError::InvalidConfiguration(e.to_string()))?;
        // At most the tokens the phase pool itself holds.
        let floor_tokens = PHASE_FLOOR_TOKENS.min(config.phase_budget_bytes / PHASE_TOKEN_BYTES);
        let floor_bytes = floor_tokens * PHASE_TOKEN_BYTES;
        let phase_floor = match &phase_resources {
            Some(_) if floor_tokens > 0 => resources
                .child_leaving("query-phase-floor", floor_bytes, 0, request)
                .and_then(|floor| floor.try_reserve(floor_bytes))
                .ok()
                .map(|floor| {
                    let pool = resources::ByteBudget::new("query-phase-floor", floor.bytes())
                        .map_err(|e| StorageError::InvalidConfiguration(e.to_string()))?;
                    Ok::<_, StorageError>((floor, Arc::new(resources::FairAdmission::new(pool))))
                })
                .transpose()?,
            _ => None,
        };
        let retained_child = |name: &'static str, bytes: usize| {
            (bytes > 0)
                .then(|| {
                    let bytes = bytes.min(config.managed_limit_bytes);
                    resources.child_leaving(name, bytes, headroom, retained)
                })
                .transpose()
                .map_err(|e| StorageError::InvalidConfiguration(e.to_string()))
        };
        let logical_cache_resources = retained_child("logical-cache", config.logical_cache_bytes)?;
        let vector_cache = retained_child("vector-cache", config.vector_cache_bytes)?;
        let adapter_budgets =
            adapter_budgets::AdapterBudgets::new(vector_cache.clone(), phase_resources.as_ref())?;
        let residents = Arc::new(resident::Residents::new(
            &config,
            logical_cache_resources.clone(),
            retained_child("graph-cache", config.graph_cache_bytes)?,
            vector_cache,
            retained_child("column-cache", config.column_cache_bytes)?,
        ));
        // The in-memory store is a real `StorageBackend`. `Store` keeps
        // shared handles to the same maps for diagnostics/replay; the backend
        // owns the read view and the write path.
        let health = Arc::new(health::StoreHealth::default());
        let maintenance_abort = Arc::new(AtomicBool::new(false));
        let maps = memory_backend::MemoryMaps::new();
        let memory_backends: Box<[Option<Arc<dyn StorageBackend>>]> = (0..config.shard_count)
            .map(|_| {
                Some(Arc::new(memory_backend::MemoryBackend::new(
                    Arc::clone(&health),
                    memory_backend::MemoryMaps {
                        data: Arc::clone(&maps.data),
                        created: Arc::clone(&maps.created),
                        history: Arc::clone(&maps.history),
                    },
                    Arc::clone(&maintenance_abort),
                )) as Arc<dyn StorageBackend>)
            })
            .collect();
        let conflicts = conflict_window::ConflictWindow::charged_to(&resources);
        Ok(Store {
            resources,
            transaction_resources,
            logical_cache_resources,
            phase_admission: phase_resources
                .clone()
                .map(|budget| Arc::new(resources::FairAdmission::new(budget))),
            phase_floor,
            phase_resources,
            adapter_budgets,
            residents,
            derived_health: Arc::new(derived_health::DerivedHealth::default()),
            resource_config: config,
            data: Arc::clone(&maps.data),
            created: Arc::clone(&maps.created),
            history: Arc::clone(&maps.history),
            gc_watermark: AtomicU64::new(0),
            read_pins: Arc::new(Mutex::new(BTreeMap::new())),
            read_cancellations: Arc::new(Mutex::new(BTreeMap::new())),
            admission_lock: Mutex::new(SequencerState::default()),
            health,
            publisher_failure: Mutex::new(None),
            #[cfg(test)]
            fail_next_persist: std::sync::atomic::AtomicBool::new(false),
            tenant_locks: Mutex::new(HashMap::new()),
            publish_lock: Mutex::new(()),
            admission_queue: fair_gate::FairGate::default(),
            #[cfg(test)]
            after_conflict_prescan: Mutex::new(None),
            conflicts: Mutex::new(conflicts),
            pending: Mutex::new(BTreeMap::new()),
            pending_cv: Condvar::new(),
            next_commit_index: AtomicU64::new(1),
            published: AtomicU64::new(0),
            derive_ahead_stats: derive::ahead::Stats::default(),
            expander: RwLock::new(None),
            commit_observer: Arc::default(),
            deriver: RwLock::new(None),
            ids: IdAllocator::default(),
            underived_replay: std::sync::atomic::AtomicBool::new(false),
            durable: RwLock::new(memory_backends),
            log: Mutex::new(None),
            replicator: RwLock::new(None),
            following: AtomicBool::new(false),
            gc_cursor: Mutex::new(None),
            data_path: Mutex::new(None),
            copy_on_write: Mutex::new(None),
            maintenance_abort,
            log_rows_pruned: AtomicU64::new(0),
            receipts_swept: AtomicU64::new(0),
            receipt_clock: RwLock::new(Arc::new(wal::now_ms)),
            compactions: AtomicU64::new(0),
            group_commits: AtomicU64::new(0),
            admission_waits: AtomicU64::new(0),
            admission_wait_ms: AtomicU64::new(0),
            checkpoints: AtomicU64::new(0),
            checkpoint_wait_ms: AtomicU64::new(0),
            last_commit_ms: AtomicU64::new(0),
            last_compacted_file_bytes: AtomicU64::new(0),
            format_migrating: AtomicBool::new(false),
            purged_since_compaction: AtomicU64::new(0),
            wal_floor: AtomicU64::new(u64::MAX),
            wal_bytes_appended: AtomicU64::new(0),
            applied_bytes: AtomicU64::new(0),
            gaps: RwLock::new(Box::new([])),
            materializers: materialize::Materializers::default(),
            compacting: AtomicBool::new(false),
        })
    }

    /// Open a crash-safe redb-backed store. The materialized keyspace and
    /// MVCC metadata are restored before the store is returned.
    ///
    /// # Errors
    /// Returns [`StorageError`] if the resource configuration is invalid, the
    /// backend cannot be opened, or its durable watermark cannot be read.
    pub fn open(path: &std::path::Path) -> Result<Self, StorageError> {
        Self::open_with_resources(path, resources::StorageResources::default())
    }

    /// Open a redb-backed store with an explicit resource configuration.
    ///
    /// # Errors
    /// Returns [`StorageError`] if `config` is invalid, the shard backends
    /// cannot be opened, or their durable watermarks cannot be read.
    pub fn open_with_resources(
        path: &std::path::Path,
        config: resources::StorageResources,
    ) -> Result<Self, StorageError> {
        Self::open_with_deriver(path, config, None)
    }

    /// Open a redb-backed store with the apply-time deriver installed
    /// *before* WAL recovery, so replayed commits derive the same rows live
    /// publication would have.
    ///
    /// # Errors
    /// Returns [`StorageError`] if `config` is invalid, the shard backends
    /// cannot be opened, their watermarks cannot be read, or replay fails.
    pub fn open_with_deriver(
        path: &std::path::Path,
        config: resources::StorageResources,
        deriver: Option<Arc<dyn Deriver>>,
    ) -> Result<Self, StorageError> {
        let store = Self::new_with_resources(config)?;
        if let Some(deriver) = deriver {
            store.set_deriver(deriver);
        }
        store.attach_redb(path)?;
        Ok(store)
    }

    pub(super) fn attach_redb(&self, path: &std::path::Path) -> Result<(), StorageError> {
        self.check_health()?;
        let shard_count = self.resource_config.shard_count;
        let layout_info =
            layout::validate_layout(path, shard_count).map_err(StorageError::Durability)?;
        // Before any file is created, so the shard files and the WAL inherit
        // it (SCALE-2: checkpoint fsyncs on copy-on-write stall every tenant).
        if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|error| StorageError::Durability(error.to_string()))?;
        }
        copy_on_write::opt_out(path);
        let cache_pool = self
            .resources
            .child("redb-cache", self.resource_config.page_cache_bytes)
            .map_err(|e| StorageError::ResourceExhausted(e.to_string()))?;
        let mut backends: Vec<Option<Arc<dyn StorageBackend>>> = Vec::with_capacity(shard_count);
        for shard in 0..shard_count {
            // Shard 0 keeps the historical single-file name; shard N uses a
            // suffixed file. With shard_count == 1 the layout is unchanged.
            let shard_path = if shard == 0 {
                path.to_path_buf()
            } else {
                let mut os = path.as_os_str().to_os_string();
                os.push(format!("-{shard}"));
                std::path::PathBuf::from(os)
            };
            // Split the configured page cache across physical shards.
            let shard_cache_bytes = self.resource_config.page_cache_bytes / shard_count;
            let cache = cache_pool
                .child("shard", shard_cache_bytes)
                .and_then(|pool| pool.try_reserve(shard_cache_bytes))
                .map_err(|e| StorageError::ResourceExhausted(e.to_string()))?;
            let backend =
                backend::open_backend(&shard_path, cache).map_err(StorageError::Durability)?;
            backends.push(Some(backend));
        }
        // Each shard file holds its tenants' data plus the global
        // log/outcome/last-applied rows for commits routed to it. The durable
        // LSN and GC floor are read for the watermark; the data/created/history
        // maps are NOT materialized: a redb-backed store reads natively
        // and stays memory-bounded regardless of dataset size.
        let mut gc_watermark = 0u64;
        let mut commit_index = 0u64;
        let mut materialization: Vec<u64> = Vec::with_capacity(shard_count);
        for backend in backends.iter().flatten() {
            let (lsn, floor) = backend.load_watermark().map_err(StorageError::Durability)?;
            materialization.push(lsn);
            gc_watermark = gc_watermark.max(floor);
            commit_index = commit_index.max(lsn);
        }
        // Log-first: open the segmented WAL (the durable truth) and replay any
        // tail beyond each shard's materialization.
        let (log, recovered) = self.open_log_and_replay(path, &backends, &materialization)?;
        commit_index = commit_index.max(recovered);
        self.gc_watermark.store(gc_watermark, Ordering::SeqCst);
        self.next_commit_index
            .store(commit_index + 1, Ordering::SeqCst);
        self.published.store(commit_index, Ordering::SeqCst);
        *self.health.guard(self.log.lock())? = Some(log);
        *self.health.guard(self.durable.write())? = backends.into_boxed_slice();
        *self.health.guard(self.data_path.lock())? = Some(path.to_path_buf());
        *self.health.guard(self.copy_on_write.lock())? = Some(copy_on_write::opt_out(path));
        // Idle compaction measures growth from the file as opened, not from
        // zero: with a zero baseline every boot compacted the whole file
        // under the publish lock (27 min at 10M records, SCALE-1).
        self.last_compacted_file_bytes
            .store(self.storage_file_bytes().unwrap_or(0), Ordering::Relaxed);
        match &layout_info {
            None => {
                layout::create_manifest(path, shard_count).map_err(StorageError::Durability)?;
            }
            Some(info) => self
                .format_migrating
                .store(info.migrating, Ordering::SeqCst),
        }
        self.start_materializers()
    }
}
