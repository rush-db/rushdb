//! History reclamation (`retire_before*`) and checkpoints.

use super::{
    current_value, history_v2, now_ms, prune_history, Bound, Ordering, ReadableTable, RedbBackend,
    CHECKPOINT_KEY, CHECKPOINT_TABLE, DATA, GC_DURABLE_EVERY, GC_WATERMARK, HISTORY, HISTORY_BLOCK,
    HISTORY_EXPIRY, HISTORY_GC_BATCH_MAX_HOLD, LAST_APPLIED_KEY, META,
};

impl RedbBackend {
    pub(crate) fn retire_before(&self, watermark: u64) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_next_retire.swap(false, Ordering::SeqCst) {
            return Err("injected backend retire failure".into());
        }
        // Drive the bounded, resumable GC to completion. Each call processes a
        // bounded number of history keys in its own redb transaction, so the
        // durable reclamation is incremental rather than one monolithic txn.
        let mut cursor: Option<Vec<u8>> = None;
        loop {
            cursor = self.retire_before_batch(watermark, cursor, 128)?;
            if cursor.is_none() {
                return Ok(());
            }
        }
    }

    /// Reclaim a bounded batch of history superseded before `watermark`.
    ///
    /// Walks the expiry index, whose keys are `to_ci_be || data_key`, so
    /// the range bounded by `to_ci <= watermark` contains exactly the expired
    /// versions. Unexpired history keys are never visited, and each batch is one
    /// redb write transaction. `cursor` resumes after the last expiry key
    /// (exclusive). Returns the next key to resume from, or `None` when no
    /// expired version remains.
    pub(crate) fn retire_before_batch(
        &self,
        watermark: u64,
        cursor: Option<Vec<u8>>,
        max_keys: usize,
    ) -> Result<Option<Vec<u8>>, String> {
        self.retire_before_batch_within(watermark, cursor, max_keys, HISTORY_GC_BATCH_MAX_HOLD)
    }

    /// [`Self::retire_before_batch`], ending the batch after `max_hold` of
    /// work as well as after `max_keys` keys (at least one key per batch).
    pub(super) fn retire_before_batch_within(
        &self,
        watermark: u64,
        cursor: Option<Vec<u8>>,
        max_keys: usize,
        max_hold: std::time::Duration,
    ) -> Result<Option<Vec<u8>>, String> {
        let started = std::time::Instant::now();
        let db = self.lock_db()?;
        let mut tx = db.begin_write().map_err(|e| e.to_string())?;
        let _hold = self.writer_hold(crate::WriterHolder::HistoryGc);
        {
            let mut history = tx.open_table(HISTORY).map_err(|e| e.to_string())?;
            let mut blocks = tx.open_table(HISTORY_BLOCK).map_err(|e| e.to_string())?;
            let mut expiry = tx.open_table(HISTORY_EXPIRY).map_err(|e| e.to_string())?;
            let upper_bound = history_v2::expiry_upper_bound(watermark);
            let mut resume = cursor;
            let mut processed = 0usize;
            let mut next: Option<Vec<u8>> = None;
            loop {
                let lower: Bound<&[u8]> = match resume.as_deref() {
                    Some(k) => Bound::Excluded(k),
                    None => Bound::Unbounded,
                };
                let upper: Bound<&[u8]> = match upper_bound.as_deref() {
                    Some(k) => Bound::Excluded(k),
                    None => Bound::Unbounded,
                };
                // Confine the range guards to this block so `expiry` is free to
                // mutate below (redb guards borrow the table).
                let next_key = {
                    let mut range = expiry
                        .range::<&[u8]>((lower, upper))
                        .map_err(|e| e.to_string())?;
                    range
                        .next()
                        .transpose()
                        .map_err(|e| e.to_string())?
                        .map(|(key, _value)| key.value().to_vec())
                };
                let Some(expiry_key) = next_key else {
                    break;
                };
                let data_key = history_v2::expiry_data_key(&expiry_key)
                    .ok_or("corrupt expiry key")?
                    .to_vec();
                // Reclaim every expired version for this data key at once (a
                // sibling version may expire in the same window), removing
                // each sibling's expiry row in one chain rebuild.
                prune_history(&mut history, &mut blocks, &mut expiry, &data_key, watermark)?;
                // Orphan expiry row (history already gone) or the current row:
                // removing is idempotent.
                expiry
                    .remove(expiry_key.as_slice())
                    .map_err(|e| e.to_string())?;
                processed += 1;
                resume = Some(expiry_key.clone());
                if processed >= max_keys || started.elapsed() >= max_hold {
                    next = Some(expiry_key);
                    break;
                }
            }
            let completed = next.is_none();
            drop(expiry);
            drop(blocks);
            drop(history);
            if completed {
                // Completed the full walk: advance the durable GC watermark and
                // publish a checkpoint from the SAME transaction (the LSN read
                // here is the shard's durable watermark, consistent with the
                // reclaimed history).
                let data = tx.open_table(DATA).map_err(|e| e.to_string())?;
                let durable_lsn = match data.get(LAST_APPLIED_KEY).map_err(|e| e.to_string())? {
                    Some(row) => current_value(row.value())
                        .map_err(|e| e.to_string())
                        .and_then(crate::wal::decode_last_applied)
                        .map_err(|error| format!("corrupt last-applied watermark: {error}"))?,
                    None => 0,
                };
                drop(data);
                let mut meta = tx.open_table(META).map_err(|e| e.to_string())?;
                meta.insert(GC_WATERMARK, &watermark)
                    .map_err(|e| e.to_string())?;
                let checkpoint = crate::wal::Checkpoint {
                    shard_id: self.shard_id,
                    durable_lsn,
                    gc_watermark: watermark,
                    published_at_ms: now_ms(),
                };
                let encoded = crate::wal::encode_checkpoint(&checkpoint);
                drop(meta);
                let mut cp = tx.open_table(CHECKPOINT_TABLE).map_err(|e| e.to_string())?;
                cp.insert(CHECKPOINT_KEY, encoded.as_slice())
                    .map_err(|e| e.to_string())?;
            }
            // The batch that completes the walk publishes a checkpoint, so it
            // is durable and saves the allocator state (a kill right after it
            // reopens without redb's full repair). Other batches are buffered
            // like materialization writes: a kill rolls back to the last
            // durable commit and the next pass reclaims them again. Every
            // `GC_DURABLE_EVERY`-th batch is durable as well, so freed pages
            // are reused about as soon as with every batch durable.
            let buffered = !completed
                && self.gc_batches_buffered.fetch_add(1, Ordering::SeqCst) + 1 < GC_DURABLE_EVERY;
            if buffered {
                tx.set_durability(redb::Durability::None)
                    .map_err(|e| e.to_string())?;
                // Inside the write transaction, as in `apply_many`.
                self.unsynced.store(true, Ordering::SeqCst);
            } else {
                tx.set_quick_repair(true);
                self.reset_buffered();
            }
            tx.commit().map_err(|e| e.to_string())?;
            if !buffered {
                self.gc_batches_buffered.store(0, Ordering::SeqCst);
            }
            Ok(next)
        }
    }

    /// Force an fsync of every buffered materialization write and durably
    /// record `durable_lsn` as this shard's checkpoint. Under log-first the WAL
    /// is the durable truth; this is what advances the recoverable
    /// materialization and allows WAL segments at or below `durable_lsn` to be
    /// truncated.
    ///
    /// Skipped (returns `false`) when no buffered write landed since the
    /// last checkpoint and `durable_lsn` is unchanged: an idle store then
    /// writes nothing per maintenance tick.
    pub(crate) fn checkpoint(&self, durable_lsn: u64) -> Result<bool, String> {
        let repair_due = self.quick_repair_due.swap(false, Ordering::SeqCst);
        if !self.unsynced.swap(false, Ordering::SeqCst)
            && !repair_due
            && self.checkpointed_lsn.load(Ordering::SeqCst) == durable_lsn
        {
            return Ok(false);
        }
        let written = self.write_checkpoint(durable_lsn);
        if written.is_ok() {
            self.checkpointed_lsn.store(durable_lsn, Ordering::SeqCst);
            self.gc_batches_buffered.store(0, Ordering::SeqCst);
        } else {
            self.unsynced.store(true, Ordering::SeqCst);
            self.quick_repair_due.fetch_or(repair_due, Ordering::SeqCst);
        }
        written.map(|()| true)
    }

    pub(super) fn write_checkpoint(&self, durable_lsn: u64) -> Result<(), String> {
        let db = self.lock_db()?;
        let mut tx = db.begin_write().map_err(|e| e.to_string())?;
        let _hold = self.writer_hold(crate::WriterHolder::Checkpoint);
        #[cfg(test)]
        if std::env::var("RUSHDB_TEST_KILL_AT").as_deref() == Ok("checkpoint") {
            // Killed while this checkpoint writes out and syncs.
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_micros(300));
                crate::kill_point::kill();
            });
        }
        tx.set_durability(redb::Durability::Immediate)
            .map_err(|e| e.to_string())?;
        // Quick repair: persist the allocator state with every durable
        // checkpoint. Crash recovery rolls back to the last durable commit, so
        // reopening after a kill is O(1) instead of a full checksum and
        // allocator walk of the file (9 s at 9 GB measured; cloud-capacity
        // F5). The cost is paid once per checkpoint, not per commit.
        tx.set_quick_repair(true);
        {
            let meta = tx.open_table(META).map_err(|e| e.to_string())?;
            let gc_watermark = meta
                .get(GC_WATERMARK)
                .map_err(|e| e.to_string())?
                .map_or(0, |value| value.value());
            drop(meta);
            let checkpoint = crate::wal::Checkpoint {
                shard_id: self.shard_id,
                durable_lsn,
                gc_watermark,
                published_at_ms: now_ms(),
            };
            let encoded = crate::wal::encode_checkpoint(&checkpoint);
            let mut table = tx.open_table(CHECKPOINT_TABLE).map_err(|e| e.to_string())?;
            table
                .insert(CHECKPOINT_KEY, encoded.as_slice())
                .map_err(|e| e.to_string())?;
        }
        self.reset_buffered();
        tx.commit().map_err(|e| e.to_string())
    }
}
