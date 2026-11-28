//! The redb backend: one store file per physical shard, holding current
//! values and their MVCC history.
//!
//! Where code goes:
//! - this file: the tables, `apply`, `RedbBackend` (open, shard, lock,
//!   load, apply, compact, stats) and the `StorageBackend` impl;
//! - `redb_backend/history.rs`: current-value rows and the history chain;
//! - `redb_backend/read_view.rs`: read views, live reads, merged views;
//! - `redb_backend/holds.rs`: writer-hold counters and the timed guard;
//! - `redb_backend/gc.rs`: history reclamation and checkpoints;
//! - `redb_online_compact.rs`: online compaction;
//! - `redb_backend/tests.rs`: the module's tests.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

#[path = "redb_online_compact.rs"]
mod online_compact;
pub(crate) use online_compact::{copy_path as compact_copy_path, CatchUp};
#[cfg(test)]
pub(crate) use online_compact::{AFTER_COPY, CATCH_UPS};

mod gc;
mod history;
mod holds;
mod read_view;

use history::{
    append_history, current_value, decode_current, drop_history_indexed, encode_current,
    prune_history,
};
use holds::{TimedDbGuard, WriterHold, WriterHoldCounters};
pub(crate) use read_view::*;

use crate::backend::CommitOps;
use crate::history_v2;
use crate::{
    Op, ReadLimits, ScanDirection, ScanProjection, StorageError, StorageStatistics, VersionEntry,
    LAST_APPLIED_KEY,
};

const DATA: TableDefinition<&[u8], &[u8]> = TableDefinition::new("rushdb.data.v1");
const HISTORY: TableDefinition<&[u8], &[u8]> = TableDefinition::new("rushdb.history.v1");
/// Sealed, append-only history blocks (P05 append-friendly segments). The
/// `HISTORY` row is the head (newest versions); older versions are sealed here
/// and linked by `prev`, so a hot-key append rewrites only the head.
const HISTORY_BLOCK: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("rushdb.history_block.v1");
/// Expiry-ordered secondary index over [`HISTORY`]: one row per retained
/// version, keyed `to_ci_be || data_key`, value empty. Lets GC range straight
/// to the expired versions instead of decoding every key's version list.
const HISTORY_EXPIRY: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("rushdb.history_expiry.v1");
/// Expiry rows carry no payload; the key alone identifies the version.
const EMPTY_VALUE: &[u8] = &[];
const META: TableDefinition<&str, u64> = TableDefinition::new("rushdb.meta.v1");
const CHECKPOINT_TABLE: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("rushdb.checkpoint.v1");
const GC_WATERMARK: &str = "gc_watermark";
const CHECKPOINT_KEY: &[u8] = b"checkpoint";

/// Data rows carry the commit index that wrote the current version as an
/// 8-byte big-endian header in front of the value. This was a separate
/// `created` table keyed by every data key, which duplicated every key on disk
/// (~0.9 GB plus as much B-tree slack at 200K records), cost a second B-tree
/// write per op, and a second lookup per snapshot read (C10, cloud-capacity
/// F1/F4).
const VERSION_HEADER: usize = 8;

/// Shared per-op MVCC application against an open redb write transaction.
fn apply_in_txn<'a>(
    tx: &redb::WriteTransaction,
    ops: impl Iterator<Item = &'a Op>,
    commit_index: u64,
) -> Result<(), String> {
    let mut data = tx.open_table(DATA).map_err(|e| e.to_string())?;
    let mut history = tx.open_table(HISTORY).map_err(|e| e.to_string())?;
    let mut blocks = tx.open_table(HISTORY_BLOCK).map_err(|e| e.to_string())?;
    let mut expiry = tx.open_table(HISTORY_EXPIRY).map_err(|e| e.to_string())?;
    let mut tables = MvccTables {
        data: &mut data,
        history: &mut history,
        blocks: &mut blocks,
        expiry: &mut expiry,
    };
    let mut usage = crate::usage::UsageBytes::default();
    for op in ops {
        apply_op(&mut tables, op, commit_index, &mut usage)?;
    }
    let rows = usage.rows(|key| {
        tables
            .data
            .get(key)
            .map_err(|e| e.to_string())?
            .map(|row| {
                current_value(row.value())
                    .map(<[u8]>::to_vec)
                    .map_err(|e| e.to_string())
            })
            .transpose()
    })?;
    for (key, value) in rows {
        let op = match value {
            Some(value) => Op::Put(key, value),
            None => Op::Del(key),
        };
        apply_op(
            &mut tables,
            &op,
            commit_index,
            &mut crate::usage::UsageBytes::default(),
        )?;
    }
    Ok(())
}

/// The open MVCC tables of one redb write transaction.
struct MvccTables<'a, 't> {
    data: &'a mut redb::Table<'t, &'static [u8], &'static [u8]>,
    history: &'a mut redb::Table<'t, &'static [u8], &'static [u8]>,
    blocks: &'a mut redb::Table<'t, &'static [u8], &'static [u8]>,
    expiry: &'a mut redb::Table<'t, &'static [u8], &'static [u8]>,
}

/// Apply one op's MVCC transition, recording its byte change in `usage`.
fn apply_op(
    tables: &mut MvccTables<'_, '_>,
    op: &Op,
    commit_index: u64,
    usage: &mut crate::usage::UsageBytes,
) -> Result<(), String> {
    let MvccTables {
        data,
        history,
        blocks,
        expiry,
    } = tables;
    {
        let key = match op {
            Op::Put(key, _) | Op::Del(key) | Op::Set(key, _) | Op::Purge(key) => key,
        };
        // Purge is destructive: erase the key's current value, metadata and
        // retained history without appending a superseded version.
        if matches!(op, Op::Purge(_)) {
            let old = data.remove(key.as_slice()).map_err(|e| e.to_string())?;
            let old = old
                .map(|row| current_value(row.value()).map(<[u8]>::len))
                .transpose()
                .map_err(|e| e.to_string())?;
            usage.record(key, old, None);
            drop_history_indexed(history, blocks, expiry, key)?;
            return Ok(());
        }
        // Set overwrites internal bookkeeping without retaining a version:
        // insert the new value, advance the creation index, drop any history
        // already accumulated for the key (bounds hot-counter write cost).
        if let Op::Set(_, value) = op {
            let old = data
                .insert(
                    key.as_slice(),
                    encode_current(commit_index, value).as_slice(),
                )
                .map_err(|e| e.to_string())?;
            let old = old
                .map(|row| current_value(row.value()).map(<[u8]>::len))
                .transpose()
                .map_err(|e| e.to_string())?;
            usage.record(key, old, Some(value.len()));
            drop_history_indexed(history, blocks, expiry, key)?;
            return Ok(());
        }
        // Put/Del write the new state and take the superseded row from the
        // same B-tree descent: redb's `insert`/`remove` return the old value,
        // so a lookup before the write would walk the tree twice per op.
        let replaced = match op {
            Op::Put(_, value) => data.insert(
                key.as_slice(),
                encode_current(commit_index, value).as_slice(),
            ),
            Op::Del(_) => data.remove(key.as_slice()),
            Op::Purge(_) => unreachable!("purge is handled before version bookkeeping"),
            Op::Set(..) => unreachable!("set is handled before version bookkeeping"),
        }
        .map_err(|e| e.to_string())?;
        let previous = replaced
            .map(|row| {
                decode_current(row.value())
                    .map(|(from_ci, value)| (from_ci, value.to_vec()))
                    .map_err(|e| e.to_string())
            })
            .transpose()?;

        usage.record(
            key,
            previous.as_ref().map(|(_, value)| value.len()),
            match op {
                Op::Put(_, value) => Some(value.len()),
                _ => None,
            },
        );
        if let Some((from_ci, previous_value)) = previous {
            append_history(
                history,
                blocks,
                key,
                VersionEntry {
                    from_ci,
                    to_ci: commit_index,
                    value: Some(previous_value),
                },
            )?;
            expiry
                .insert(
                    history_v2::expiry_key(commit_index, key).as_slice(),
                    EMPTY_VALUE,
                )
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) struct RedbState {
    pub(crate) data: BTreeMap<Vec<u8>, Vec<u8>>,
    pub(crate) created: BTreeMap<Vec<u8>, u64>,
    pub(crate) history: BTreeMap<Vec<u8>, Vec<VersionEntry>>,
    pub(crate) gc_watermark: u64,
}

/// Crash-safe durable representation of the `RushDB` ordered keyspace.
///
/// redb owns page allocation, checksums, recovery, MVCC and fsync semantics.
/// `RushDB` only maps its logical key/value operations and historical metadata
/// onto redb tables in one ACID write transaction.
pub(crate) struct RedbBackend {
    /// redb is MVCC: read transactions never wait for the writer, and it
    /// serializes write transactions internally. Every read and write path
    /// therefore takes the **shared** guard; only physical compaction (which
    /// needs `&mut Database`) takes the exclusive one. A plain mutex here made
    /// every `read_view()` wait for the whole write transaction, page-miss I/O
    /// included (C1, cloud-capacity F3).
    db: RwLock<Database>,
    // Declared after db so the cache is destroyed before its charge releases.
    cache_reservation: crate::resources::ByteReservation,
    shard_id: u32,
    /// Set at shutdown so long maintenance scans (e.g. byte accounting) stop
    /// within a batch instead of delaying a clean close.
    abort: Arc<AtomicBool>,
    /// Cumulative nanoseconds spent waiting to acquire the redb database lock
    /// (RM-7 backend-lock measurement).
    mutex_wait_ns: AtomicU64,
    /// Cumulative nanoseconds the redb database lock was held (any mode).
    mutex_hold_ns: AtomicU64,
    /// Maximum single hold time of the redb database lock, in nanoseconds.
    mutex_hold_max_ns: AtomicU64,
    /// Write-transaction holds by holder.
    writer_holds: WriterHoldCounters,
    /// A materialization write committed with `Durability::None` since the
    /// last checkpoint.
    unsynced: AtomicBool,
    /// `durable_lsn` of the last checkpoint this handle wrote (`u64::MAX`
    /// before the first).
    checkpointed_lsn: AtomicU64,
    /// The newest durable commit saved no allocator state (a compaction
    /// step): the next checkpoint is written even with nothing unsynced, so
    /// a kill reopens without redb's full repair.
    quick_repair_due: AtomicBool,
    /// History-GC batches committed with `Durability::None` since the last
    /// durable commit of this handle (a durable GC batch or a checkpoint).
    gc_batches_buffered: AtomicUsize,
    /// Encoded op bytes applied with `Durability::None` since the last
    /// durable commit: what the next durable commit writes out and syncs
    /// while it holds the writer, in op terms (pages run larger).
    buffered_bytes: AtomicU64,
    /// `buffered_bytes` past which a checkpoint is due now
    /// ([`PACED_FLUSH_BYTES`]; tests lower it).
    flush_bound: u64,
    /// The checkpoint due at `flush_bound` was handed out (cleared by the
    /// next durable commit).
    flush_claimed: AtomicBool,
    /// Progress points of the full repair this open ran (empty: none ran).
    #[cfg(test)]
    open_repair: Vec<f64>,
    /// RM-8 fault injection: fail the next `apply`/`apply_many`.
    #[cfg(test)]
    fail_next_apply: AtomicBool,
    /// RM-8 fault injection: fail the next `retire_before`.
    #[cfg(test)]
    fail_next_retire: AtomicBool,
    /// RM-8 fault injection: fail the next `compact`.
    #[cfg(test)]
    fail_next_compact: AtomicBool,
    /// Read transactions open on the current file; an online compaction
    /// that swaps the file in starts a new count.
    live_reads: std::sync::Mutex<Arc<LiveReads>>,
    /// The file this backend reads and writes.
    path: std::path::PathBuf,
}

/// Longest work one history-GC batch does while holding the writer. Keys
/// with long version chains made a 512-key batch hold it for over a second
/// beside a bulk load, stalling every tenant's commits (SCALE-2, 2026-10-19:
/// 2 of 4,197 batches over 1 s, 14 over 0.25 s).
const HISTORY_GC_BATCH_MAX_HOLD: std::time::Duration = std::time::Duration::from_millis(100);

/// Every this many history-GC batches in a row, one is durable (see
/// `retire_before_batch_within`). redb reuses a page freed by a buffered
/// commit (a GC batch or a materialization write) only after the next
/// durable one: with durable commits only at checkpoints, a bulk load
/// beside GC grew the file and its checkpoints, and its writes ran up to
/// 17% slower than with every GC batch durable.
const GC_DURABLE_EVERY: usize = 4;

/// Buffered op bytes after which a shard's checkpoint runs at once instead
/// of at the next maintenance tick (PERF-2). A durable redb commit writes
/// out and syncs every page buffered since the previous one while it holds
/// the only writer: after a 50K-document nested load the first durable
/// commit (the GC batch that completes a sweep) held it for over 1 s and
/// the next commit waited that long. Each durable commit also has a fixed
/// cost (two syncs, 50-100 ms on a busy copy-on-write file system), so the
/// bound is not made small: at 4 MiB that load ran 56 checkpoints and
/// spent 8.6 s holding the writer in them; at 16 MiB, 21 checkpoints, 1.6 s,
/// and no hold over 0.5 s (2026-11-18, btrfs).
const PACED_FLUSH_BYTES: u64 = 16 << 20;

/// Wrap a backend error as a durable-storage failure.
fn read_error(error: impl std::fmt::Display) -> StorageError {
    StorageError::Durability(error.to_string())
}

/// Derive the physical shard id from the redb file name: the unsuffixed file
/// is shard 0, `rushdb-3.redb` is shard 3.
fn shard_id_from_path(path: &Path) -> Result<u32, String> {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "redb shard path has no valid UTF-8 file stem".to_string())?;
    match stem.rsplit_once('-') {
        Some((_, suffix)) => suffix.parse::<u32>().map_or_else(
            |_| {
                // Test and operator-created files may carry a random
                // hexadecimal suffix while still denoting the primary
                // unsuffixed shard. Only that explicit form is accepted;
                // arbitrary names must not silently become shard 0.
                if suffix.len() == 12 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                    Ok(0)
                } else {
                    Err(format!("invalid redb shard suffix `{suffix}`"))
                }
            },
            Ok,
        ),
        None => Ok(0),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl crate::backend::StorageBackend for RedbBackend {
    fn load(&self) -> Result<crate::backend::LoadedState, String> {
        Ok(RedbBackend::load(self)?.into())
    }

    fn apply(&self, ops: &[Op], commit_index: u64) -> Result<(), String> {
        self.apply(ops, commit_index)
    }

    fn load_watermark(&self) -> Result<(u64, u64), String> {
        // Read only LAST_APPLIED + GC_WATERMARK: startup must not
        // materialize the dataset to restore the durable LSN and GC floor.
        let tx = self.begin_read()?;
        let data = tx.open_table(DATA).map_err(|e| e.to_string())?;
        let lsn = match data.get(LAST_APPLIED_KEY).map_err(|e| e.to_string())? {
            Some(row) => current_value(row.value())
                .map_err(|e| e.to_string())
                .and_then(crate::wal::decode_last_applied)
                .map_err(|error| format!("corrupt last-applied watermark: {error}"))?,
            None => 0,
        };
        drop(data);
        let meta = tx.open_table(META).map_err(|e| e.to_string())?;
        let floor = meta
            .get(GC_WATERMARK)
            .map_err(|e| e.to_string())?
            .map_or(0, |v| v.value());
        Ok((lsn, floor))
    }

    fn apply_many(&self, batches: &[CommitOps<'_>]) -> Result<(), String> {
        self.apply_many(batches)
    }

    fn retire_before(&self, watermark: u64) -> Result<(), String> {
        self.retire_before(watermark)
    }

    fn retire_before_batch(
        &self,
        watermark: u64,
        cursor: Option<Vec<u8>>,
        max_keys: usize,
    ) -> Result<Option<Vec<u8>>, String> {
        self.retire_before_batch(watermark, cursor, max_keys)
    }

    fn begin_shutdown(&self) {
        self.begin_shutdown();
    }

    fn checkpoint(&self, durable_lsn: u64) -> Result<bool, String> {
        self.checkpoint(durable_lsn)
    }

    fn take_flush_due(&self) -> bool {
        self.take_flush_due()
    }

    fn compact(&self) -> Result<(), String> {
        self.compact()
    }

    fn compact_online(
        &self,
        catch_up: &mut CatchUp<'_>,
        abandon: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        RedbBackend::compact_online(self, catch_up, abandon)
    }

    fn while_writes_paused(&self, run: &mut dyn FnMut()) -> Result<(), String> {
        // redb runs one write transaction at a time: holding one open (and
        // aborting it) keeps every other writer out while readers continue.
        let db = self.lock_db()?;
        let paused = db.begin_write().map_err(|e| e.to_string())?;
        let _hold = self.writer_hold(crate::WriterHolder::Pause);
        run();
        paused.abort().map_err(|e| e.to_string())
    }

    fn storage_stats(&self) -> Result<StorageStatistics, String> {
        self.storage_stats()
    }

    fn read_view(&self) -> Result<Box<dyn crate::backend::StorageReadView>, StorageError> {
        Ok(Box::new(self.read_view()?))
    }

    fn lock_times(&self) -> crate::BackendLockTimes {
        crate::BackendLockTimes {
            wait_ns: self.mutex_wait_ns.load(Ordering::Relaxed),
            hold_ns: self.mutex_hold_ns.load(Ordering::Relaxed),
            hold_max_ns: self.mutex_hold_max_ns.load(Ordering::Relaxed),
        }
    }

    fn writer_holds(&self) -> Vec<(crate::WriterHolder, crate::WriterHolds)> {
        self.writer_holds.snapshot()
    }
}

impl From<RedbState> for crate::backend::LoadedState {
    fn from(state: RedbState) -> Self {
        crate::backend::LoadedState {
            data: state.data,
            created: state.created,
            history: state.history,
            gc_watermark: state.gc_watermark,
        }
    }
}

impl RedbBackend {
    pub(crate) fn read_view(&self) -> Result<RedbReadView, StorageError> {
        let CountedRead { tx, live } = self.begin_read().map_err(read_error)?;
        Ok(RedbReadView {
            data: std::sync::OnceLock::new(),
            tx,
            _live: live,
        })
    }

    /// Open a counted read transaction (see [`LiveReads`]). The shared
    /// database lock is released on return; the transaction keeps its
    /// snapshot.
    /// The read count of the current file.
    fn current_reads(&self) -> Arc<LiveReads> {
        Arc::clone(
            &self
                .live_reads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn begin_read(&self) -> Result<CountedRead, String> {
        // Under the shared lock: a file swap (exclusive) cannot slip
        // between the transaction and its count.
        let db = self.lock_db()?;
        let live = self.current_reads().enter();
        let tx = db.begin_read().map_err(|e| e.to_string())?;
        Ok(CountedRead { tx, live })
    }
    /// Open (or create) the redb file at `path` with a `cache_bytes` page
    /// cache, reporting a full repair when it was not closed cleanly; also
    /// the progress points of that repair (empty: none ran).
    fn build_database(path: &Path, cache_bytes: usize) -> Result<(Database, Vec<f64>), String> {
        let repair = Arc::new(std::sync::Mutex::new(Vec::new()));
        let db = {
            let (repair, file) = (Arc::clone(&repair), path.display().to_string());
            let file_bytes = std::fs::metadata(path).map_or(0, |meta| meta.len());
            Database::builder()
                .set_cache_size(cache_bytes)
                .set_repair_callback(move |session| {
                    // redb also runs the callback while it creates a new
                    // file: nothing to check and nothing to report.
                    if file_bytes == 0 {
                        return;
                    }
                    let progress = session.progress();
                    let mut seen = repair
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if seen.is_empty() {
                        tracing::warn!(
                            file,
                            file_bytes,
                            "storage file was not closed cleanly; checking all of it before opening"
                        );
                    } else {
                        tracing::info!(file, percent = progress * 100.0, "storage check");
                    }
                    seen.push(progress);
                    crate::open_repair::report(progress);
                })
                .create(path)
        };
        crate::open_repair::finish();
        let db = db.map_err(|e| e.to_string())?;
        let open_repair = std::mem::take(
            &mut *repair
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !open_repair.is_empty() {
            tracing::info!(path = %path.display(), "storage check finished");
        }
        Ok((db, open_repair))
    }

    pub(crate) fn open(
        path: &Path,
        cache: crate::resources::ByteReservation,
    ) -> Result<Self, String> {
        Self::open_as_shard(path, cache, shard_id_from_path(path)?)
    }

    /// [`Self::open`] for a file whose name does not carry its shard (an
    /// online compaction's copy).
    pub(crate) fn open_as_shard(
        path: &Path,
        cache: crate::resources::ByteReservation,
        shard_id: u32,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let (db, open_repair) = Self::build_database(path, cache.bytes())?;
        #[cfg(not(test))]
        let _ = &open_repair;
        let mut tx = db.begin_write().map_err(|e| e.to_string())?;
        // Quick repair on the first durable commit of this open: until
        // the first checkpoint it is the newest commit with allocator state,
        // and without it a crash between open and that checkpoint forced a
        // full repair of the whole file (10.9 s at 2M records / 7 GB).
        tx.set_quick_repair(true);
        tx.open_table(DATA).map_err(|e| e.to_string())?;
        tx.open_table(HISTORY).map_err(|e| e.to_string())?;
        tx.open_table(HISTORY_BLOCK).map_err(|e| e.to_string())?;
        tx.open_table(HISTORY_EXPIRY).map_err(|e| e.to_string())?;
        tx.open_table(META).map_err(|e| e.to_string())?;
        tx.open_table(CHECKPOINT_TABLE).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        let backend = Self {
            db: RwLock::new(db),
            cache_reservation: cache,
            shard_id,
            abort: Arc::new(AtomicBool::new(false)),
            mutex_wait_ns: AtomicU64::new(0),
            mutex_hold_ns: AtomicU64::new(0),
            mutex_hold_max_ns: AtomicU64::new(0),
            writer_holds: WriterHoldCounters::default(),
            unsynced: AtomicBool::new(false),
            checkpointed_lsn: AtomicU64::new(u64::MAX),
            quick_repair_due: AtomicBool::new(false),
            gc_batches_buffered: AtomicUsize::new(0),
            buffered_bytes: AtomicU64::new(0),
            flush_bound: PACED_FLUSH_BYTES,
            flush_claimed: AtomicBool::new(false),
            #[cfg(test)]
            open_repair,
            #[cfg(test)]
            fail_next_apply: AtomicBool::new(false),
            #[cfg(test)]
            fail_next_retire: AtomicBool::new(false),
            #[cfg(test)]
            fail_next_compact: AtomicBool::new(false),
            live_reads: std::sync::Mutex::default(),
            path: path.to_path_buf(),
        };
        Ok(backend)
    }

    /// Acquire the redb database lock in **shared** mode (every read and write
    /// transaction), recording wait and hold durations for the RM-7
    /// measurement. Hold time is recorded when the returned guard drops.
    fn lock_db(&self) -> Result<TimedDbGuard<'_, RwLockReadGuard<'_, Database>>, String> {
        let wait_start = std::time::Instant::now();
        let inner = self
            .db
            .read()
            .map_err(|_| "redb lock poisoned".to_string())?;
        Ok(self.timed(inner, wait_start))
    }

    /// Acquire the redb database lock in **exclusive** mode. Only physical
    /// compaction needs `&mut Database`; nothing else may use this.
    fn lock_db_exclusive(
        &self,
    ) -> Result<TimedDbGuard<'_, RwLockWriteGuard<'_, Database>>, String> {
        let wait_start = std::time::Instant::now();
        let inner = self
            .db
            .write()
            .map_err(|_| "redb lock poisoned".to_string())?;
        Ok(self.timed(inner, wait_start))
    }

    /// Start timing one write transaction of `holder`. Declared right after
    /// `begin_write` returns, so it covers the work and the commit (the
    /// holder's own hold), not the wait for another writer.
    fn writer_hold(&self, holder: crate::WriterHolder) -> WriterHold<'_> {
        WriterHold {
            counters: &self.writer_holds,
            holder,
            started: std::time::Instant::now(),
        }
    }

    fn timed<G>(&self, inner: G, wait_start: std::time::Instant) -> TimedDbGuard<'_, G> {
        let waited = u64::try_from(wait_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.mutex_wait_ns.fetch_add(waited, Ordering::Relaxed);
        TimedDbGuard {
            inner,
            held_at: std::time::Instant::now(),
            hold_ns: &self.mutex_hold_ns,
            hold_max_ns: &self.mutex_hold_max_ns,
        }
    }

    pub(crate) fn load(&self) -> Result<RedbState, String> {
        // A redb read transaction owns its snapshot independently of the
        // `Database` handle. Release the backend mutex before reconstructing
        // the full in-memory state so startup/recovery scans do not block
        // unrelated readers or writers for their entire duration.
        let tx = self.begin_read()?;

        let mut data = BTreeMap::new();
        let mut created = BTreeMap::new();
        {
            let table = tx.open_table(DATA).map_err(|e| e.to_string())?;
            for entry in table.iter().map_err(|e| e.to_string())? {
                let (key, row) = entry.map_err(|e| e.to_string())?;
                let (from_ci, value) = decode_current(row.value()).map_err(|e| e.to_string())?;
                data.insert(key.value().to_vec(), value.to_vec());
                created.insert(key.value().to_vec(), from_ci);
            }
        }
        let history = {
            let table = tx.open_table(HISTORY).map_err(|e| e.to_string())?;
            let blocks = tx.open_table(HISTORY_BLOCK).map_err(|e| e.to_string())?;
            let heads: Vec<Vec<u8>> = table
                .iter()
                .map_err(|e| e.to_string())?
                .map(|entry| {
                    entry
                        .map(|(key, _)| key.value().to_vec())
                        .map_err(|e| e.to_string())
                })
                .collect::<Result<_, _>>()?;
            let mut out = BTreeMap::new();
            for key in heads {
                let mut versions = Vec::new();
                let mut next: Option<u64> = None;
                loop {
                    let raw = match next {
                        None => table
                            .get(key.as_slice())
                            .map_err(|e| e.to_string())?
                            .map(|value| value.value().to_vec()),
                        Some(seq) => blocks
                            .get(history_v2::block_key(&key, seq).as_slice())
                            .map_err(|e| e.to_string())?
                            .map(|value| value.value().to_vec()),
                    };
                    let Some(raw) = raw else { break };
                    let (prev, block) = history_v2::decode_block(&raw)?;
                    versions.extend(block);
                    if prev == 0 {
                        break;
                    }
                    next = Some(prev);
                }
                out.insert(key, versions);
            }
            out
        };
        let gc_watermark = tx
            .open_table(META)
            .map_err(|e| e.to_string())?
            .get(GC_WATERMARK)
            .map_err(|e| e.to_string())?
            .map_or(0, |value| value.value());
        // A published checkpoint (framed, crc32-verified) carries the same
        // floor; take the max so a torn older row never rewinds the floor.
        let checkpoint_floor = tx
            .open_table(CHECKPOINT_TABLE)
            .map_err(|e| e.to_string())?
            .get(CHECKPOINT_KEY)
            .map_err(|e| e.to_string())?
            .map(|value| {
                crate::wal::decode_checkpoint(value.value())
                    .map(|checkpoint| checkpoint.gc_watermark)
                    .map_err(|error| format!("corrupt GC checkpoint: {error}"))
            })
            .transpose()?
            .unwrap_or(0);
        let gc_watermark = gc_watermark.max(checkpoint_floor);

        Ok(RedbState {
            data,
            created,
            history,
            gc_watermark,
        })
    }

    /// Apply a logical `RushDB` operation set and its MVCC metadata in one
    /// redb transaction.
    pub(crate) fn apply(&self, ops: &[Op], commit_index: u64) -> Result<(), String> {
        self.apply_many(&[CommitOps {
            ci: commit_index,
            base: ops,
            derived: &[],
        }])
    }

    /// Apply many commits' op-sets in ONE redb write transaction. Commit
    /// indices must be supplied in ascending order. Used by the group-commit
    /// publisher so N concurrent commits share one transaction.
    pub(crate) fn apply_many(&self, batches: &[CommitOps<'_>]) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_next_apply.swap(false, Ordering::SeqCst) {
            return Err("injected backend apply failure".into());
        }
        let db = self.lock_db()?;
        let mut tx = db.begin_write().map_err(|e| e.to_string())?;
        let _hold = self.writer_hold(crate::WriterHolder::Materialize);
        // Log-first: the WAL is the durable truth, so a redb commit is a
        // buffered materialization write. Durability is forced by the periodic
        // `checkpoint()`; recovery replays any WAL tail beyond the last
        // checkpoint.
        tx.set_durability(redb::Durability::None)
            .map_err(|e| e.to_string())?;
        let mut bytes = 0u64;
        for commit in batches {
            apply_in_txn(&tx, commit.ops(), commit.ci)?;
            bytes += commit
                .ops()
                .map(|op| u64::try_from(op.encoded_len()).unwrap_or(u64::MAX))
                .sum::<u64>();
        }
        // Marked inside the write transaction: redb runs one writer at a
        // time, so a checkpoint either begins after this commit (and makes
        // it durable) or sees the mark on its next tick.
        self.unsynced.store(true, Ordering::SeqCst);
        self.buffered_bytes.fetch_add(bytes, Ordering::SeqCst);
        tx.commit().map_err(|e| e.to_string())
    }

    /// See [`StorageBackend::take_flush_due`].
    pub(crate) fn take_flush_due(&self) -> bool {
        self.buffered_bytes.load(Ordering::SeqCst) >= self.flush_bound
            && !self.flush_claimed.swap(true, Ordering::SeqCst)
    }

    /// Called inside a durable write transaction: it writes out everything
    /// buffered so far. A later buffered commit cannot interleave (one
    /// writer); a failed commit leaves the count low, which only delays the
    /// next paced checkpoint to the maintenance tick.
    fn reset_buffered(&self) {
        self.buffered_bytes.store(0, Ordering::SeqCst);
        self.flush_claimed.store(false, Ordering::SeqCst);
    }

    /// Exact per-family key+value bytes from one read view. Excludes redb's
    /// copy-on-write slack; compare with the file length.
    ///
    /// The read transaction owns its snapshot, so the shard mutex is released
    /// immediately after it is opened: holding it for the whole scan would
    /// block every read and write for the scan's duration (minutes on a
    /// multi-GB store).
    pub(crate) fn storage_stats(&self) -> Result<StorageStatistics, String> {
        let tx = self.begin_read()?;
        // Counts and bytes come from redb's own B-tree metadata (`len`,
        // `stats().stored_bytes()`), not a row-by-row walk of the keyspace: a
        // full scan of a multi-GB file evicted the page cache and competed
        // with the writer (C2, cloud-capacity F2). Only the small receipt
        // family is ranged, to split it out of the data table.
        let mut stats = StorageStatistics::default();
        {
            let table = tx.open_table(DATA).map_err(|e| e.to_string())?;
            let (start, end) = crate::prefix_range(crate::receipt::RECEIPT_FAMILY);
            for row in table
                .range::<&[u8]>(start.as_slice()..end.as_slice())
                .map_err(|e| e.to_string())?
            {
                if self.abort.load(Ordering::Relaxed) {
                    return Err("maintenance cancelled".into());
                }
                let (key, value) = row.map_err(|e| e.to_string())?;
                stats.receipt_keys += 1;
                stats.receipt_bytes += (key.value().len() + value.value().len()) as u64;
            }
            let (keys, bytes) = table_size(&table)?;
            stats.data_keys = keys.saturating_sub(stats.receipt_keys);
            stats.data_bytes = bytes.saturating_sub(stats.receipt_bytes);
        }
        // Sealed history blocks and the expiry index exist solely because of
        // retained history; fold them into the history family so the
        // accounting stays complete (file >= data + history + log + payload).
        for definition in [HISTORY, HISTORY_BLOCK, HISTORY_EXPIRY] {
            let table = tx.open_table(definition).map_err(|e| e.to_string())?;
            let (keys, bytes) = table_size(&table)?;
            stats.history_keys += keys;
            stats.history_bytes += bytes;
        }
        Ok(stats)
    }

    /// Signal in-flight maintenance scans to stop within a batch (shutdown).
    pub(crate) fn begin_shutdown(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    pub(crate) fn compact(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_next_compact.swap(false, Ordering::SeqCst) {
            return Err("injected backend compact failure".into());
        }
        let mut db = self.lock_db_exclusive()?;
        // Never wait here: a reader may need this lock (or the store's
        // publish lock, held by the caller) before it lets go, so waiting
        // would stall it (a 2.3 s ingest stall, measured). The store
        // retries with every lock released.
        if !self.current_reads().is_drained() {
            return Err(crate::backend::COMPACT_BUSY.into());
        }
        // Each pass is one bounded step of redb's compaction; a shutdown
        // stops between steps (the file stays valid, just less compact).
        // redb's compaction commits durably without saving the allocator
        // state (no quick repair), so a kill now would cost a full repair at
        // the next open: the next checkpoint (tick or shutdown) writes one.
        self.quick_repair_due.store(true, Ordering::SeqCst);
        while !self.abort.load(Ordering::Relaxed) && db.compact().map_err(|e| e.to_string())? {}
        Ok(())
    }
}

/// Row count and stored key+value bytes of one table, from redb metadata.
fn table_size<T: ReadableTableMetadata>(table: &T) -> Result<(u64, u64), String> {
    let keys = table.len().map_err(|e| e.to_string())?;
    let bytes = table.stats().map_err(|e| e.to_string())?.stored_bytes();
    Ok((keys, bytes))
}

#[cfg(test)]
mod tests;
