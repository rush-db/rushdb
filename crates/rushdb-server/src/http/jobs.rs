//! Background jobs the HTTP server starts: the transaction reaper, history GC, compaction, the memory watchdog, the WAL archiver, storage statistics, and the index builder and applier.

use crate::node::Node;
use crate::retention::{over_rss_limit, RetentionPolicy};

/// Expires idle transactions, one sweep per step.
pub(super) struct TransactionReaper;

impl crate::jobs::Job<Node> for TransactionReaper {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        node.reap_expired_transactions();
        Ok(crate::jobs::Progress::Idle)
    }
}

/// The jobs [`spawn_background_jobs`] starts; `None` leaves one out.
#[derive(Default)]
pub(crate) struct BackgroundJobs {
    /// Expire idle transactions this often.
    pub(crate) transaction_reaper: Option<std::time::Duration>,
    /// Apply pending text and structural index changes at least this often
    /// (a write also wakes it), lingering at most this long per step.
    pub(crate) index_applier: Option<std::time::Duration>,
    /// Look for pending index builds at least this often (declaring or
    /// dropping an index also wakes it).
    pub(crate) index_builder: Option<std::time::Duration>,
    /// Refresh the durable byte accounting this often, the first time one
    /// period after start.
    pub(crate) storage_stats: Option<std::time::Duration>,
    pub(crate) compaction: Option<Compaction>,
    pub(crate) memory_watchdog: Option<MemoryWatchdog>,
    pub(crate) history_gc: Option<HistoryGc>,
    pub(crate) wal_archiver: Option<WalArchiver>,
}

/// The background jobs moved onto the job framework so far, started and
/// attached to the node (so `/metrics` and `/ready` report them). Steps run
/// on the node's maintenance pool, one at a time per job, and no loop holds
/// the node between steps.
pub(crate) fn spawn_background_jobs(
    node: &std::sync::Weak<Node>,
    set: BackgroundJobs,
) -> std::sync::Arc<crate::jobs::Jobs<Node>> {
    use crate::jobs::{Policy, Wake};
    let periodic = |period| Wake {
        period,
        notify: None,
        delay_first: false,
    };
    let mut jobs = crate::jobs::Jobs::default();
    let strong = node.upgrade();
    if let Some(period) = set.transaction_reaper {
        jobs.register(
            "transaction-reaper",
            TransactionReaper,
            periodic(period),
            Policy::default(),
        );
    }
    if let Some(period) = set.index_applier {
        let wake = Wake {
            notify: strong.as_ref().map(|node| node.index_apply_wake()),
            ..periodic(period)
        };
        jobs.register(
            "index-applier",
            IndexApplier { period },
            wake,
            Policy::default(),
        );
    }
    if let Some(period) = set.index_builder {
        let wake = Wake {
            notify: strong.as_ref().map(|node| node.index_build_wake()),
            ..periodic(period)
        };
        jobs.register("index-builder", IndexBuilder, wake, Policy::default());
    }
    if let Some(period) = set.storage_stats {
        // Startup already pays the open, replay and rebuild cost: the first
        // storage walk waits a period.
        let wake = Wake {
            delay_first: true,
            ..periodic(period)
        };
        jobs.register(
            "storage-stats",
            StorageStats { period },
            wake,
            Policy::default(),
        );
    }
    if let Some(compaction) = set.compaction {
        let wake = periodic(compaction.period);
        jobs.register("compaction", compaction, wake, Policy::default());
    }
    if let Some(watchdog) = set.memory_watchdog {
        let wake = periodic(watchdog.period);
        jobs.register("memory-watchdog", watchdog, wake, Policy::default());
    }
    // GC and archiving retried once a period after a failure, as before,
    // and reported in their metrics, not by `/ready`.
    let per_period = |period| Policy {
        backoff: period,
        max_backoff: period,
        failing_limit: None,
    };
    if let Some(gc) = set.history_gc {
        let (wake, policy) = (periodic(gc.period), per_period(gc.period));
        jobs.register("history-gc", gc, wake, policy);
    }
    if let Some(archiver) = set.wal_archiver {
        let (wake, policy) = (periodic(archiver.period), per_period(archiver.period));
        jobs.register("wal-archiver", archiver, wake, policy);
    }
    let jobs = std::sync::Arc::new(jobs);
    if let Some(strong) = strong {
        let pool: std::sync::Arc<dyn crate::jobs::Offload> =
            std::sync::Arc::new(strong.maintenance_work().clone());
        jobs.start(node, &pool);
        strong.attach_jobs(&jobs);
    }
    jobs
}

/// Continuous incremental GC (W5, D8): a background job drives bounded,
/// resumable `retire_before_batch` sweeps so history reclamation never
/// performs one monolithic redb txn. Each tick is a small write transaction
/// and a full sweep ends with a published per-shard checkpoint. The same tick
/// drives bounded per-commit metadata retention (command-log rows and outcome
/// payloads) so the durable file tracks live data instead of commit count.
pub(crate) struct HistoryGc {
    pub(crate) period: std::time::Duration,
    pub(crate) max_keys_per_tick: usize,
    pub(crate) retention: RetentionPolicy,
    pub(crate) keep_commits: u64,
    pub(crate) retention_bytes: Option<u64>,
}

impl HistoryGc {
    /// How long a step's history and receipt sweeps may each run.
    fn sweep_budget(&self) -> std::time::Duration {
        self.period / 5
    }

    /// One GC tick.
    fn tick(&self, node: &Node) -> Result<(), rushdb_storage::StorageError> {
        let tick_started = std::time::Instant::now();
        let _observe = scopeguard_tick(|| {
            node.observe_gc_tick(tick_started.elapsed().as_secs_f64());
        });
        // Pull the store off the node's store and run one GC tick,
        // expiring abandoned read leases so history can advance.
        let store = node.store();
        // Each step is timed (`rushdb_maintenance_step_seconds`), so a
        // long tick names the step that held the writer.
        let step = std::time::Instant::now();
        store.expire_read_pins(node.read_lease_ms());
        // Freeze and merge ANN segments off the write path.
        let step = node.observe_maintenance_step("read_pins", step);
        node.maintain_vector_segments();
        let step = node.observe_maintenance_step("vector_segments", step);
        // Records-per-tenant gauge source: label counters, so cheap
        // enough to refresh twice a minute.
        node.refresh_records_by_tenant(std::time::Duration::from_secs(30));
        // C5: a consumer that stopped acknowledging (dead backup job,
        // removed replica, disabled archiver) must not pin the WAL.
        node.expire_retention_consumers();
        // Read-pin expiry must happen before sampling this floor;
        // otherwise one abandoned view can delay metadata pruning for
        // an extra maintenance interval.
        //
        // Tenants are enumerated ONCE per tick (an O(tenants)
        // skip-scan) and shared by every per-tenant step below.
        let tenants = match node.durable_tenants() {
            Ok(tenants) => Some(tenants),
            Err(error) => {
                tracing::warn!(%error, "cannot enumerate tenants; protecting full history this tick");
                None
            }
        };
        let protected_floor = node.protected_retention_floor();
        // History reclamation in batches until the sweep completes or
        // a fifth of the tick period has passed.
        let step = node.observe_maintenance_step("housekeeping", step);
        let _swept = store.gc_tick_for(self.max_keys_per_tick, self.sweep_budget())?;
        let step = node.observe_maintenance_step("history_gc", step);
        // Retention runs after history GC so the sweep sees the newest
        // watermark. The commit floor is fixed for this tick; the loop
        // drains the bounded backlog. A byte target additionally prunes
        // the oldest command-log rows until the log fits.
        let floor = self.retention.capped_floor(
            store.committed_version(),
            self.keep_commits,
            self.retention_bytes
                .map(|max| store.log_byte_floor(max))
                .transpose()?,
            protected_floor,
        );
        // The caps are hard. Consumers the floor passed are
        // lost and must resync.
        node.enforce_retention_floor(floor);
        let mut pruned = 0usize;
        loop {
            if store.maintenance_aborted() {
                return Ok(());
            }
            let n = store.retire_commit_metadata_before(floor, self.max_keys_per_tick)?;
            pruned += n;
            if n == 0 {
                break;
            }
        }
        if pruned > 0 {
            tracing::debug!(pruned, "retention advanced past retired commits");
        }
        let step = node.observe_maintenance_step("retention", step);
        // Retry receipts past the idempotency window: batches of
        // `self.max_keys_per_tick` until the backlog is gone or a fifth
        // of the tick period has passed (SOAK-1: a fixed batch per
        // tick fell behind sustained writes).
        // A sweep is a commit, so a follower leaves it to the leader,
        // whose sweep commits it applies to its own receipts.
        if !node.is_following() {
            let swept =
                store.sweep_expired_receipts(self.max_keys_per_tick, self.sweep_budget())?;
            if swept > 0 {
                tracing::debug!(swept, "expired retry receipts removed");
            }
        }
        let step = node.observe_maintenance_step("receipts", step);
        // Reclaim embedding slots superseded below the history floor.
        // Their bytes were retained only so pinned views could read the
        // historical binding; once the floor passes that version they
        // are garbage. Best-effort: a failure must not stop GC.
        if let Some(tenants) = tenants.as_deref() {
            if let Err(error) = node.reclaim_vector_slots_for(tenants, store.gc_watermark()) {
                tracing::warn!(%error, "embedding-slot reclamation failed");
            }
        }
        let step = node.observe_maintenance_step("vector_slots", step);
        // SELF-HEAL: repair labels whose derived rows a read found
        // disagreeing with their base rows.
        node.heal_derived();
        let step = node.observe_maintenance_step("self_heal", step);
        // The periodic checkpoint is the only point at which redb's
        // materialization becomes durable (commits are WAL-fsynced and
        // applied to redb with `Durability::None`), and the sole
        // trigger for WAL segment reclamation (`truncate_log`, clamped to the retention cursor this tick's
        // sweep just advanced). A tick with nothing new to make
        // durable writes nothing to the store file.
        if let Err(error) = store.checkpoint() {
            tracing::warn!(%error, "durability checkpoint failed");
        }
        node.observe_maintenance_step("checkpoint", step);
        Ok(())
    }
}

/// The history GC job alone, started (tests).
#[cfg(test)]
pub(crate) fn spawn_gc_worker(
    node: &std::sync::Weak<Node>,
    period: std::time::Duration,
    max_keys_per_tick: usize,
    retention: RetentionPolicy,
    keep_commits: u64,
    retention_bytes: Option<u64>,
) -> std::sync::Arc<crate::jobs::Jobs<Node>> {
    spawn_background_jobs(
        node,
        BackgroundJobs {
            history_gc: Some(HistoryGc {
                period,
                max_keys_per_tick,
                retention,
                keep_commits,
                retention_bytes,
            }),
            ..BackgroundJobs::default()
        },
    )
}

impl crate::jobs::Job<Node> for HistoryGc {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        if let Some(acknowledged) = node.store().replication_acknowledged_commit() {
            if let Err(error) = node.acknowledge_retention_consumer("replica", acknowledged) {
                tracing::error!(%error, "replication acknowledgement fell behind the retention cap");
            }
        }
        self.tick(node)
            .map(|()| crate::jobs::Progress::Idle)
            .map_err(|error| format!("incremental GC tick failed: {error}"))
    }
}

/// Optional idle-window compaction. Disabled unless
/// `RUSHDB_COMPACT_INTERVAL_SECONDS` is a positive integer; then a step
/// calls `Store::compact_if_needed` every `period` (the period is the rate
/// limit), which defers while commits are flowing (quiescence) and only
/// rewrites the file once it has grown by `compact.growth_percent` or enough
/// keys were purged. Compaction reclaims the copy-on-write high-water mark
/// that retention cannot, and is logged with before/after file size.
pub(crate) struct Compaction {
    pub(crate) period: std::time::Duration,
    pub(crate) quiesce: std::time::Duration,
    pub(crate) growth_percent: u32,
    pub(crate) max_file_bytes: Option<u64>,
    /// The file stays over the cap until an offline compaction, so the skip
    /// is reported once when it starts, not on every step.
    pub(crate) over_cap: std::sync::atomic::AtomicBool,
}

impl crate::jobs::Job<Node> for Compaction {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        let store = node.store();
        let before = store.storage_file_bytes();
        let outcome =
            store.compact_if_needed(self.quiesce, self.growth_percent, self.max_file_bytes);
        let too_large = matches!(
            outcome,
            Ok(rushdb_storage::CompactOutcome::FileTooLarge { .. })
        );
        let reported = self
            .over_cap
            .swap(too_large, std::sync::atomic::Ordering::Relaxed);
        match outcome {
            Ok(rushdb_storage::CompactOutcome::FileTooLarge {
                file_bytes,
                max_bytes,
            }) if !reported => {
                tracing::info!(
                    file_bytes,
                    max_bytes,
                    "automatic compaction skipped: the store file is over \
                     compact-max-file-bytes; run `rushdb serve --data-dir <dir> \
                     --compact` with the server stopped to reclaim space"
                );
            }
            Ok(rushdb_storage::CompactOutcome::Compacted(ci)) => {
                let after = store.storage_file_bytes();
                if let (Some(before), Some(after)) = (before, after) {
                    tracing::info!(
                        commit_index = ci,
                        before_bytes = before,
                        after_bytes = after,
                        "storage compaction complete"
                    );
                }
            }
            // Commits flowing, a pinned reader, or below the thresholds:
            // retry next period.
            Ok(deferred) => {
                tracing::debug!(reason = ?deferred, "compaction not run");
            }
            // Includes readers that outlived the backend's drain wait; the
            // next period retries.
            Err(error) => {
                tracing::info!(%error, "compaction deferred");
            }
        }
        Ok(crate::jobs::Progress::Idle)
    }
}

/// Optional RSS watchdog. When resident memory exceeds `rss_max_bytes`, log a
/// warning and reclaim: a bounded GC tick plus a compaction under the same
/// quiescence gate as the compaction job (never while commits flow).
/// This is a policy signal, never a hard allocation cap.
pub(crate) struct MemoryWatchdog {
    pub(crate) period: std::time::Duration,
    pub(crate) rss_max_bytes: u64,
    pub(crate) quiesce: std::time::Duration,
    pub(crate) max_file_bytes: Option<u64>,
}

impl crate::jobs::Job<Node> for MemoryWatchdog {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        let resident = crate::allocator::stats().map(|stats| stats.resident as u64);
        if !over_rss_limit(resident, self.rss_max_bytes) {
            return Ok(crate::jobs::Progress::Idle);
        }
        let store = node.store();
        tracing::warn!(
            resident_bytes = resident.unwrap_or(0),
            limit_bytes = self.rss_max_bytes,
            "resident memory over watchdog limit; reclaiming"
        );
        let released = store.expire_read_pins(node.read_lease_ms());
        if released > 0 {
            tracing::warn!(released, "watchdog expired read leases");
        }
        if let Err(error) = store.gc_tick(512) {
            tracing::warn!(%error, "watchdog history GC tick failed");
        }
        watchdog_compact(&store, self.quiesce, self.max_file_bytes);
        Ok(crate::jobs::Progress::Idle)
    }
}

/// The watchdog's compaction: any growth qualifies (memory pressure is the
/// trigger), but quiescence still applies, so it never rewrites the file
/// while commits are flowing.
pub(crate) fn watchdog_compact(
    store: &rushdb_storage::Store,
    quiesce: std::time::Duration,
    max_file_bytes: Option<u64>,
) -> Option<rushdb_storage::CompactOutcome> {
    match store.compact_if_needed(quiesce, 100, max_file_bytes) {
        Ok(outcome) => {
            tracing::debug!(?outcome, "watchdog compaction");
            Some(outcome)
        }
        Err(error) => {
            tracing::debug!(%error, "watchdog compaction deferred");
            None
        }
    }
}

/// Continuously archive committed WAL segments into `dir`. Each step
/// writes the range since the durable watermark as append-only segments
/// until caught up, then applies the archive's retention.
pub(crate) struct WalArchiver {
    pub(crate) period: std::time::Duration,
    pub(crate) dir: std::path::PathBuf,
    pub(crate) retention: std::time::Duration,
    pub(crate) retention_bytes: Option<u64>,
}

impl crate::jobs::Job<Node> for WalArchiver {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        // A segment at a time until caught up, or the store shuts down.
        let mut archived = None;
        while !node.store().maintenance_aborted() {
            match node
                .archive_wal(&self.dir)
                .map_err(|error| format!("WAL archiving failed: {error}"))?
            {
                Some(lsn) => archived = Some(lsn),
                None => break,
            }
        }
        // Archive retention, after the new segment landed.
        let pruned = crate::archive::prune_archive(
            &self.dir,
            crate::retention::unix_ms(),
            self.retention,
            self.retention_bytes,
        )
        .map_err(|error| format!("WAL archiving failed: {error}"))?;
        if pruned.forced > 0 {
            tracing::warn!(
                segments = pruned.forced,
                "WAL archive byte cap removed segments inside the retention window"
            );
        }
        if let Some(lsn) = archived {
            // The archive watermark is durable before this acknowledgement.
            // Retention must therefore keep command metadata through the
            // covered LSN until an operator releases the consumer.
            match node.acknowledge_retention_consumer("wal-archive", lsn) {
                Ok(()) => tracing::debug!(lsn, "archived WAL segment"),
                // The archive has a gap: PITR across it is impossible until a
                // new base backup is taken.
                Err(error) => {
                    tracing::error!(%error, "WAL archive fell behind the retention cap");
                }
            }
        }
        Ok(crate::jobs::Progress::Idle)
    }
}

/// Refresh the cached durable byte accounting off the request path. The scan is
/// O(keyspace) — on a multi-GB store it takes tens of seconds — so it must never
/// run during a `/metrics` scrape. `/metrics` serves the last snapshot. (The
/// per-tenant record-count scan is not scheduled: it walks every key in the
/// tenant keyspace, which is prohibitively expensive on a large shared store.)
pub(super) struct StorageStats {
    period: std::time::Duration,
}

impl crate::jobs::Job<Node> for StorageStats {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        node.refresh_storage_stats(self.period);
        Ok(crate::jobs::Progress::Idle)
    }
}

/// Declared-index builder. Woken when an index is declared or dropped (and
/// every fallback period, which also resumes builds pending at startup), it
/// advances builds in bounded steps back to back until none is pending: a
/// build runs at the speed of the work, not of a maintenance tick. Each step
/// commits at most one batch, so writers interleave between steps.
pub(super) struct IndexBuilder;

impl crate::jobs::Job<Node> for IndexBuilder {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        Ok(match node.step_index_builds(INDEX_BUILD_STEP) {
            0 => crate::jobs::Progress::Idle,
            _ => crate::jobs::Progress::More,
        })
    }
}

/// Longest uninterrupted stretch of index building before the builder
/// yields (it resumes immediately while work remains).
pub(super) const INDEX_BUILD_STEP: std::time::Duration = std::time::Duration::from_millis(250);

/// Index applier: woken by a write (and every `period`), applies pending
/// changes of every tenant's text and structural indexes, lingering at most
/// `period`. Idempotent; a tenant without pending changes never commits, so
/// it converges freshness without a per-mutation cost.
pub(super) struct IndexApplier {
    period: std::time::Duration,
}

impl crate::jobs::Job<Node> for IndexApplier {
    fn step(&self, node: &Node) -> Result<crate::jobs::Progress, String> {
        node.apply_text_indexes(self.period);
        node.apply_structural_indexes(self.period);
        Ok(crate::jobs::Progress::Idle)
    }
}

/// Run `on_drop` when the returned guard is dropped (every exit of a
/// maintenance tick, including early returns, records its duration).
pub(super) fn scopeguard_tick(on_drop: impl FnOnce()) -> impl Drop {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(on_drop) = self.0.take() {
                on_drop();
            }
        }
    }
    Guard(Some(on_drop))
}
