//! Store metadata as commits (revamp 7): an aborted outcome and a receipt
//! sweep are commits of their own, published, logged and replicated like
//! any other, so every reader of the WAL (replay, online-compaction
//! catch-up, the archive, PITR, followers) sees them and no write goes
//! around the publisher. An abort's own writes never consume an index; its
//! terminal outcome is recorded as its own commit.
//!
//! A batch of store metadata holds only [`Mutation::RecordAbortedOutcome`]
//! and [`Mutation::SweepReceipts`]. The store expands it itself (the
//! installed expander never sees one), and it writes no receipt of its own.

use rushdb_types::command::{
    CommitBatch, IsolationMode, Mutation, COMMAND_VERSION, OLDEST_COMMAND_VERSION,
};

use super::{
    receipt, resources, wal_journal, BTreeMap, BTreeSet, Ordering, OutcomeStatus, SequencerState,
    StorageError, Store, TenantId, Txn, TxnBase, Uuid,
};

/// First command format with store-metadata mutations.
const STORE_METADATA_COMMAND_VERSION: u32 = OLDEST_COMMAND_VERSION + 1;

impl Store {
    /// Expand `batch` at `ci` into `txn` and stage its receipt with
    /// `payload`: the one dispatch between store metadata, which the store
    /// expands itself, and data batches, which go through the installed
    /// expander.
    ///
    /// # Errors
    /// Returns [`StorageError::CorruptLog`] when a data batch finds no
    /// expander, and [`StorageError::Builder`] when expansion fails.
    pub(crate) fn expand_batch(
        &self,
        ci: u64,
        batch: &CommitBatch,
        txn: &mut Txn<'_>,
        payload: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        if batch.is_store_metadata() {
            return self.expand_store_metadata(batch, txn);
        }
        let expander = self.health.guard(self.expander.read())?.clone();
        let Some(expand) = expander.as_ref() else {
            return Err(StorageError::CorruptLog);
        };
        expand(ci, batch, txn).map_err(StorageError::Builder)?;
        self.put_receipt(txn, batch.commit_key, OutcomeStatus::Committed, ci, payload);
        Ok(())
    }

    /// The rows of a batch of store metadata. They depend only on the
    /// batch and the state `txn` reads, never on this node's clock.
    fn expand_store_metadata(
        &self,
        batch: &CommitBatch,
        txn: &mut Txn<'_>,
    ) -> Result<(), StorageError> {
        if batch.command_version < STORE_METADATA_COMMAND_VERSION {
            return Err(StorageError::UnsupportedCommandVersion(
                batch.command_version,
            ));
        }
        for mutation in &batch.mutations {
            match mutation {
                Mutation::RecordAbortedOutcome {
                    commit_key,
                    created_ms,
                } => {
                    for (key, value) in
                        receipt::rows(*commit_key, OutcomeStatus::Aborted, 0, *created_ms, None)
                    {
                        txn.put(key, value);
                    }
                }
                Mutation::SweepReceipts {
                    cutoff_ms,
                    max_keys,
                    shard,
                } => {
                    let limit = usize::try_from(*max_keys).unwrap_or(usize::MAX);
                    for key in self.expired_receipt_rows(*shard, *cutoff_ms, limit)? {
                        let (created_ms, commit_key) = receipt::expiry_commit_key(&key)?;
                        let receipt_key = receipt::receipt_key(commit_key);
                        // A commit key reused after expiry has a newer
                        // receipt; only the receipt this index row describes
                        // goes.
                        if let Some(raw) = txn.get(&receipt_key)? {
                            if receipt::decode(&raw)?.created_ms == created_ms {
                                txn.purge(receipt_key);
                            }
                        }
                        txn.purge(key);
                    }
                }
                _ => {
                    return Err(StorageError::Builder(
                        "data mutation in a batch of store metadata".into(),
                    ))
                }
            }
        }
        Ok(())
    }

    /// The expiry index rows of physical shard `shard` created before
    /// `cutoff_ms`, oldest first, at most `limit`. Receipts live in the shard
    /// of the commit that wrote them, and a sweep's purge applies to its own
    /// shard only, so each shard is swept by a commit of its own. A receipt
    /// still in the pending overlay was created after any cutoff, so the
    /// shard's published state is enough.
    pub(crate) fn expired_receipt_rows(
        &self,
        shard: u32,
        cutoff_ms: u64,
        limit: usize,
    ) -> Result<Vec<Vec<u8>>, StorageError> {
        let Some(backend) = self.backend(shard as usize) else {
            return Ok(Vec::new());
        };
        let view = self.shard_read_view(shard as usize, backend.as_ref())?;
        let rows = view
            .current_range(
                receipt::RECEIPT_EXP_PREFIX,
                &receipt::expiry_key(cutoff_ms, Uuid::nil()),
                crate::ReadLimits::default(),
                crate::ScanProjection::Keys,
            )?
            .take(limit)
            .map(|row| row.map(|(key, _)| key))
            .collect();
        rows
    }

    /// The physical shard a commit of `batch` belongs to: a receipt sweep
    /// belongs to the shard it sweeps, any other commit to its tenant's.
    pub(crate) fn commit_shard(&self, batch: &CommitBatch) -> usize {
        batch
            .mutations
            .iter()
            .find_map(|mutation| match mutation {
                Mutation::SweepReceipts { shard, .. } => Some(*shard as usize),
                _ => None,
            })
            .filter(|shard| *shard < self.resource_config.shard_count)
            .unwrap_or_else(|| {
                resources::physical_shard_for(Some(&batch.tenant), self.resource_config.shard_count)
            })
    }

    /// Commit `mutations` (store metadata) as one commit at the next commit
    /// index, waiting until it is durable. With a replicator the batch goes
    /// through it, as every commit does; otherwise it is published under
    /// `admission`, taken here when the caller holds none. The caller must
    /// not hold the publish lock or the data lock, which publication takes.
    ///
    /// # Errors
    /// Returns [`StorageError`] if the publisher has failed, the store is
    /// shutting down, or replication or publication fails.
    pub(crate) fn commit_store_metadata(
        &self,
        mutations: Vec<Mutation>,
        admission: Option<std::sync::MutexGuard<'_, SequencerState>>,
    ) -> Result<(), StorageError> {
        let mut batch = CommitBatch {
            command_version: COMMAND_VERSION,
            tenant: TenantId::SYSTEM,
            transaction_id: String::new(),
            commit_key: Uuid::nil(),
            start_index: 0,
            isolation: IsolationMode::ReadCommitted,
            preconditions: Vec::new(),
            mutations,
        };
        debug_assert!(batch.is_store_metadata());
        if let Some(replicator) = self.replicator() {
            // Holding admission across the synchronous replication call
            // would deadlock the state-machine apply.
            drop(admission);
            return replicator
                .replicate(&batch, b"null")
                .map_err(StorageError::Builder);
        }
        let mut admission = match admission {
            Some(admission) => admission,
            None => self.acquire_admission(None)?,
        };
        self.check_publisher()?;
        // Expand against the pending overlay, as every local commit does, so
        // the sweep sees each lower-index commit's receipts.
        self.trim_sequencer(&mut admission);
        let overlay = self.sequencer_overlay(&admission)?;
        let ci = self.next_commit_index.load(Ordering::SeqCst);
        batch.start_index = ci.saturating_sub(1);
        let txn = Txn {
            base: TxnBase::Overlay(overlay),
            buffer: BTreeMap::new(),
            purge_keys: BTreeSet::default(),
            set_keys: BTreeSet::default(),
            watermark_keys: BTreeSet::default(),
            ids: &self.ids,
            undo: None,
            deps: None,
        };
        let ops = self.expand_commit_ops(ci, &batch, b"null", txn)?;
        let journal = wal_journal::encode(&batch, &ops);
        // Admission is held, so no other local writer moved the counter.
        self.next_commit_index.store(ci + 1, Ordering::SeqCst);
        let shard = self.commit_shard(&batch);
        self.enqueue_and_publish_prepared(ci, shard, ops, journal, None, Some(admission), None)
    }

    /// Record the terminal aborted outcome of `commit_key` as its own
    /// commit, so a retry under that key reports `aborted`, never false
    /// success. An outcome already on record is kept. `admission` is the
    /// caller's, when it holds it.
    ///
    /// # Errors
    /// Returns [`StorageError`] if the outcome cannot be read or committed.
    pub(crate) fn record_aborted_outcome_with(
        &self,
        commit_key: Uuid,
        admission: Option<std::sync::MutexGuard<'_, SequencerState>>,
    ) -> Result<(), StorageError> {
        self.check_health()?;
        let admission = match admission {
            Some(admission) => Some(admission),
            None if self.replicator().is_some() => None,
            None => Some(self.acquire_admission(None)?),
        };
        if self.lookup_outcome_checked(commit_key)?.is_some() {
            return Ok(());
        }
        self.commit_store_metadata(
            vec![Mutation::RecordAbortedOutcome {
                commit_key,
                created_ms: self.receipt_now(),
            }],
            admission,
        )
    }
}

#[cfg(test)]
#[path = "store_metadata_tests.rs"]
mod tests;
