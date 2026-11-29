//! Booting a node from its configuration, and the build it reports.

use super::{residency, Arc, HashMap, Instant, Metrics, Node, TenantId};

impl Node {
    /// Boot a node from `cfg`: validate/apply the stored config, open or create
    /// the store, optionally start raft replication, and build the runtime
    /// state.
    ///
    /// # Errors
    ///
    /// Returns a message when the stored config is missing or invalid, resource
    /// or transaction limits are rejected, the raft cluster cannot start, or
    /// the store cannot be opened or created.
    ///
    /// # Panics
    ///
    /// Panics only if the fixed nonzero transport scheduler configuration is
    /// rejected, which indicates a programming error.
    #[expect(
        clippy::too_many_lines,
        reason = "single linear bootstrap: store, optional raft, engine caches, metrics, and transports"
    )]
    pub fn bootstrap(cfg: &mut crate::ServerConfig) -> Result<Self, String> {
        cfg.validate_boot_security()?;
        let boot_started = std::time::Instant::now();
        let mut boot_phases = Vec::with_capacity(4);
        let phase_started = std::time::Instant::now();
        // Resource limits must take effect before opening redb or allocating
        // caches. Read once so a concurrent file edit cannot change the config
        // between preflight and the opened Store.
        let stored_config = cfg
            .data_dir
            .as_deref()
            .map(crate::config::ConfigFile::load)
            .transpose()?
            .flatten();
        if let Some(file) = &stored_config {
            crate::config::validate_config(file, cfg)?;
        }
        let resources = cfg.resources.storage()?;
        cfg.transactions.validate(&cfg.resources)?;
        if cfg.raft.as_ref().is_some_and(|raft| raft.size == 0) {
            return Err("raft replication requires at least one node".into());
        }
        boot_phases.push(("config", phase_started.elapsed()));
        let multitenant = cfg.multitenant;
        let tenant = TenantId::single();
        let mut raft_runtime = None;
        let phase_started = std::time::Instant::now();
        crate::boot::set_phase("opening-storage");
        let store = Arc::new(match &cfg.data_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                rushdb_lmpg::open_store_with_resources(&dir.join("rushdb.redb"), resources)
                    .map_err(|e| format!("open redb store: {e}"))?
            }
            None => rushdb_storage::Store::new_with_resources(resources)
                .map_err(|e| format!("create memory store: {e}"))?,
        });
        boot_phases.push(("storage", phase_started.elapsed()));
        // A follower commits only its leader's records, from the first
        // moment: any commit of its own would take one of their indexes.
        store.set_following(cfg.resources.replica_of.is_some());
        match store.copy_on_write() {
            Some(rushdb_storage::CopyOnWrite::On { paths, reason }) => tracing::warn!(
                ?paths,
                %reason,
                "data files still copy on write: checkpoint fsyncs can stall every tenant for seconds"
            ),
            Some(rushdb_storage::CopyOnWrite::Off) => {
                tracing::info!("data directory has copy-on-write off");
            }
            Some(rushdb_storage::CopyOnWrite::NotApplicable) | None => {}
        }

        if let Some(dir) = &cfg.data_dir {
            if stored_config.is_none() {
                if store.committed_version() > 0 {
                    return Err("existing data directory has no config.yml; migrate it explicitly before reuse".into());
                }
                crate::config::write_config(dir, cfg)?;
            }
        }

        // Register deterministic command expansion for forward commits and
        // OpenRaft state-machine application.
        {
            let _wire = rushdb_lmpg::Lmpg::new(Arc::clone(&store), tenant);
        }
        crate::boot::set_phase("starting-engines");

        // Optional raft replication: boot an in-process OpenRaft cluster and
        // route local commits through the elected leader. This node's store is
        // registered as node 0's state machine, so every replicated batch is
        // applied here before the commit returns; the cluster runtime is kept
        // alive for the node's lifetime.
        if let Some(raft_cfg) = &cfg.raft {
            let phase_started = std::time::Instant::now();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            let cluster = runtime
                .block_on(rushdb_raft::OpenRaftCluster::new_with_local_store(
                    raft_cfg.size,
                    std::time::Duration::from_millis(50),
                    std::time::Duration::from_millis(200),
                    Some(Arc::clone(&store)),
                ))
                .map_err(|e| format!("raft bootstrap: {e}"))?;
            let cluster = std::sync::Arc::new(cluster);
            store.set_replicator(Some(std::sync::Arc::new(
                rushdb_raft::ClusterReplicator::new(cluster.clone(), runtime.handle().clone()),
            )));
            runtime
                .block_on(cluster.leader(std::time::Duration::from_secs(5)))
                .map_err(|e| format!("raft leader election: {e}"))?;
            // Keep the runtime owned by the node; dropping the node now also
            // shuts down the replication workers and releases their handles.
            raft_runtime = Some(runtime);
            boot_phases.push(("raft", phase_started.elapsed()));
        }

        let node = Node {
            store: Arc::clone(&store),
            base_tenant: tenant,
            multitenant,
            maintenance: cfg.maintenance,
            transactions: cfg.transactions,
            languages: cfg.languages,
            residency: residency::TenantResidency::new(
                std::time::Duration::from_secs(cfg.resources.tenant_idle_seconds),
                cfg.resources.tenant_resident_bytes.0,
                Arc::new(Instant::now),
            ),
            wal_archive_dir: cfg.resources.wal_archive_dir.clone(),
            metrics_per_tenant: (cfg.resources.metrics_tenant_limit > 0)
                .then_some(cfg.resources.metrics_tenant_limit),
            text: std::sync::Arc::new(rushdb_textsearch::TextIndexes::new(Arc::clone(&store))),
            metrics: Metrics::new(),
            bindings: vec![
                ("http".to_string(), cfg.port, cfg.tls_cert.is_some()),
                ("pgwire".to_string(), cfg.pgwire_port, false),
                ("grpc".to_string(), cfg.grpc_port, false),
                ("bolt".to_string(), cfg.bolt_port, false),
            ],
            max_request_bytes: cfg.max_request_bytes,
            cursors: std::sync::Mutex::new(HashMap::new()),
            cursor_bytes: std::sync::Mutex::new(0),
            storage_stats: std::sync::Mutex::new(None),
            records_by_tenant_cache: std::sync::Mutex::new(None),
            slow_call_threshold_ms: cfg.resources.logs_query_threshold_ms,
            bulk_share: crate::bulk_share::BulkShare::new(cfg.resources.tenant_bulk_concurrency),
            metrics_prefix: cfg.resources.metrics_prefix.clone(),
            metrics_filter: cfg.resources.metrics_filter.clone(),
            disk_space_threshold_percent: cfg.resources.disk_space_threshold_percent,
            request_timeout_ms: cfg.request_timeout_ms,
            data_dir: cfg.data_dir.clone(),
            advertised_address: cfg.resources.advertised_address.clone(),
            require_vector_index_name: cfg.resources.require_vector_index_name,
            vector_exact_max_pool: cfg.resources.vector_exact_max_pool,
            vector_default_ef: cfg.resources.vector_default_ef,
            vector_filtered_walk: cfg.resources.vector_filtered_walk,
            vector_graph_scalar: cfg.resources.vector_graph_scalar.into(),
            introspection_value_max_chars: cfg.resources.introspection_value_max_chars,
            heal_deferred: std::sync::Mutex::new(std::collections::BTreeSet::new()),
            heal_quiet: std::time::Duration::from_secs(cfg.resources.compact_quiesce_seconds),
            retention_persisted: std::sync::Mutex::new(None),
            retention_consumers: std::sync::Mutex::new(
                crate::retention::RetentionConsumers::with_lease(std::time::Duration::from_secs(
                    cfg.resources.retention_consumer_lease_seconds,
                )),
            ),
            raft_runtime,
            scheduler: {
                let (workers, queue_capacity) = cfg.resources.scheduler_shape();
                // RM-3: the scheduler is the single admission owner (no
                // separate Node-level tenant-slot gate). `0` means "no
                // configured per-tenant cap", which must mean "as unlimited
                // as the system allows" (the full queue), not a silently
                // different hardcoded default — a prior version of this
                // code capped at 64 here even when the operator asked for 0
                // (unlimited) at `Node::try_acquire_tenant_slot`, which this
                // consolidation also removes.
                let max_per_tenant = if cfg.max_concurrent_requests_per_tenant == 0 {
                    queue_capacity
                } else {
                    cfg.max_concurrent_requests_per_tenant
                };
                std::sync::Arc::new(
                    rushdb_engine::BoundedScheduler::new_with_tenant_limit(
                        workers,
                        queue_capacity,
                        max_per_tenant,
                    )
                    .expect("node scheduler configuration is valid"),
                )
            },
            following: std::sync::atomic::AtomicBool::new(cfg.resources.replica_of.is_some()),
            follower_stop_requested: std::sync::atomic::AtomicBool::new(false),
            maintenance_work: crate::lifecycle::MaintenanceWork::default(),
            index_build_wake: std::sync::Arc::default(),
            index_apply_wake: std::sync::Arc::default(),
            jobs: std::sync::OnceLock::new(),
        };
        // Rewrite rows earlier releases stored in an older form before any
        // reader sees them. A follower receives the leader's rewrites.
        if cfg.resources.replica_of.is_none() {
            let phase_started = std::time::Instant::now();
            crate::boot::set_phase("migrating");
            crate::migrations::run(&node.store)?;
            boot_phases.push(("migrations", phase_started.elapsed()));
        }
        node.restore_retention_consumers()?;
        // Labels found suspect before the restart stay answered from base
        // rows until their re-derive (SELF-HEAL).
        for tenant in node.durable_tenants()? {
            rushdb_lmpg::heal::load_suspects(&node.store, tenant).map_err(|e| e.to_string())?;
        }
        // Every durable commit feeds the latency histogram (C0: it was never
        // observed, so `rushdb_commit_latency_seconds` stayed empty).
        node.store
            .set_commit_observer(node.metrics.commit_observer());
        for (phase, elapsed) in boot_phases {
            node.metrics
                .observe_boot_phase(phase, elapsed.as_secs_f64());
        }
        node.metrics
            .observe_boot_phase("total", boot_started.elapsed().as_secs_f64());
        crate::boot::set_phase("ready");
        Ok(node)
    }

    /// Version/build identity, transport bindings, and configured limits for
    /// `Describe::BuildInfo`. Budgets are read live from the store so the
    /// reported limits match the running node.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "these casts narrow engine counters and sizes that are bounded by the process address space or clamped before conversion, so truncation cannot occur on supported 64-bit targets"
    )]
    pub fn build_info(&self) -> rushdb_protocol::BuildInfo {
        let mut limits = std::collections::BTreeMap::new();
        limits.insert(
            "maxRequestBytes".to_string(),
            self.max_request_bytes.min(u64::MAX as usize) as u64,
        );
        limits.insert(
            "txMaxStagedBytes".to_string(),
            self.transactions.max_staged_bytes.0.min(u64::MAX as usize) as u64,
        );
        limits.insert(
            "storageBudgetBytes".to_string(),
            self.store
                .resource_budget()
                .snapshot()
                .limit
                .min(u64::MAX as usize) as u64,
        );
        limits.insert(
            "transactionBudgetBytes".to_string(),
            self.store
                .transaction_budget()
                .snapshot()
                .limit
                .min(u64::MAX as usize) as u64,
        );
        rushdb_protocol::BuildInfo {
            engine: "rushdb-lmpg".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            build_revision: option_env!("RUSHDB_BUILD_REVISION").map(str::to_string),
            protocol_version: rushdb_protocol::PROTOCOL_VERSION,
            transports: self
                .bindings
                .iter()
                .map(|(transport, port, tls)| rushdb_protocol::TransportBinding {
                    transport: transport.clone(),
                    port: *port,
                    tls: *tls,
                })
                .collect(),
            limits,
            advertised_address: self.advertised_address.clone(),
        }
    }
}
