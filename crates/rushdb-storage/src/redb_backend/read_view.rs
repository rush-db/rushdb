//! Read views over a redb file, the live-read count, and the merged view over several shards.

use super::{
    current_value, decode_current, history_v2, read_error, Arc, AtomicU64, Bound, Ordering,
    ReadLimits, ScanDirection, ScanProjection, StorageError, DATA, GC_WATERMARK, HISTORY,
    HISTORY_BLOCK, LAST_APPLIED_KEY, META,
};

/// `ReadTransaction` owns its snapshot state (no borrowed Database lifetime in
/// redb 4.2). The database mutex is not retained while serving reads.
pub(crate) struct RedbReadView {
    pub(crate) tx: redb::ReadTransaction,
    /// The data table, opened once per view. Re-opening it on every point
    /// read was ~20% of a vector search's CPU (C9 follow-up).
    pub(crate) data: std::sync::OnceLock<redb::ReadOnlyTable<&'static [u8], &'static [u8]>>,
    /// Declared last so it is released after the transaction ends.
    pub(crate) _live: LiveRead,
}

/// Live redb read transactions of one backend. redb refuses to compact while
/// any read transaction is open ("A transaction is still in progress"), and a
/// read transaction outlives the database lock it was opened under, so the
/// exclusive lock alone does not keep readers out. Every `begin_read` is
/// counted (under the shared lock); under the exclusive lock no new one can
/// start, so a zero count there is final.
#[derive(Default)]
pub(super) struct LiveReads(AtomicU64);

impl LiveReads {
    pub(crate) fn enter(self: &Arc<Self>) -> LiveRead {
        self.0.fetch_add(1, Ordering::AcqRel);
        LiveRead(Arc::clone(self))
    }

    pub(crate) fn is_drained(&self) -> bool {
        self.0.load(Ordering::Acquire) == 0
    }
}

/// One counted read transaction; decrements [`LiveReads`] on drop.
pub(crate) struct LiveRead(Arc<LiveReads>);

impl Drop for LiveRead {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A read transaction with its [`LiveRead`]; fields drop in declaration
/// order, so the transaction ends before the count is released.
pub(super) struct CountedRead {
    pub(crate) tx: redb::ReadTransaction,
    pub(crate) live: LiveRead,
}

impl std::ops::Deref for CountedRead {
    type Target = redb::ReadTransaction;
    fn deref(&self) -> &redb::ReadTransaction {
        &self.tx
    }
}

impl RedbReadView {
    fn data_table(
        &self,
    ) -> Result<&redb::ReadOnlyTable<&'static [u8], &'static [u8]>, StorageError> {
        if let Some(table) = self.data.get() {
            return Ok(table);
        }
        let table = self.tx.open_table(DATA).map_err(read_error)?;
        // A racing reader may have set it first; either table is equivalent.
        let _ = self.data.set(table);
        self.data.get().ok_or(StorageError::CorruptLog)
    }

    /// The current row of `key`, borrowed from its page guard: the value
    /// after the commit-index header, visited in place.
    fn visit_current(
        &self,
        key: &[u8],
        limits: ReadLimits,
        projection: ScanProjection,
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StorageError> {
        let Some(row) = self.data_table()?.get(key).map_err(read_error)? else {
            return Ok(false);
        };
        visit_projected(key, current_value(row.value())?, limits, projection, visit)?;
        Ok(true)
    }

    pub(crate) fn current_range(
        &self,
        start: &[u8],
        end: &[u8],
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<impl Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>, StorageError> {
        let data = self.data_table()?;
        let bounds = (
            Bound::Included(start),
            if end.is_empty() {
                Bound::Unbounded
            } else {
                Bound::Excluded(end)
            },
        );
        let range = data.range::<&[u8]>(bounds).map_err(read_error)?;
        Ok(range.map(move |entry| {
            let (key, value) = entry.map_err(read_error)?;
            if projection == ScanProjection::Keys {
                limits.check_item(key.value().len(), 0)?;
                return Ok((key.value().to_vec(), Vec::new()));
            }
            let value = current_value(value.value())?;
            limits.check_item(key.value().len(), value.len())?;
            Ok((key.value().to_vec(), value.to_vec()))
        }))
    }

    /// `ScanCursor`'s v2 native-iterator fast path (B7 follow-up): a real
    /// redb range cursor over `(lower, upper)`, one seek for the whole
    /// range instead of one per row. Mirrors [`Self::next_key`]'s bounds
    /// construction (arbitrary `Bound` pairs, not [`Self::current_range`]'s
    /// simplified convention) so it accepts `ScanCursor`'s bounds directly.
    pub(crate) fn native_range(
        &self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<impl Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>>, StorageError> {
        let data = self.data_table()?;
        let bounds = (
            lower.as_ref().map(Vec::as_slice),
            upper.as_ref().map(Vec::as_slice),
        );
        let range = data.range::<&[u8]>(bounds).map_err(read_error)?;
        Ok(range.map(move |entry| {
            let (key, value) = entry.map_err(read_error)?;
            if projection == ScanProjection::Keys {
                limits.check_item(key.value().len(), 0)?;
                return Ok((key.value().to_vec(), Vec::new()));
            }
            let value = current_value(value.value())?;
            limits.check_item(key.value().len(), value.len())?;
            Ok((key.value().to_vec(), value.to_vec()))
        }))
    }

    pub(crate) fn visible_ci(&self) -> Result<u64, StorageError> {
        let table = self.data_table()?;
        let value = table.get(LAST_APPLIED_KEY).map_err(read_error)?;
        match value {
            None => Ok(0),
            Some(row) => crate::wal::decode_last_applied(current_value(row.value())?)
                .map_err(|_| StorageError::CorruptLog),
        }
    }

    pub(crate) fn history_floor(&self) -> Result<u64, StorageError> {
        let table = self.tx.open_table(META).map_err(read_error)?;
        Ok(table
            .get(GC_WATERMARK)
            .map_err(read_error)?
            .map_or(0, |value| value.value()))
    }

    /// The version of `key` visible at `ci`: the current row when it is
    /// old enough (borrowed from its page guard), else the covering version
    /// from the history head or its sealed-block chain (visited from the
    /// decoded block).
    fn visit_at(
        &self,
        key: &[u8],
        ci: u64,
        limits: ReadLimits,
        projection: ScanProjection,
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StorageError> {
        if let Some(row) = self.data_table()?.get(key).map_err(read_error)? {
            let (from_ci, value) = decode_current(row.value())?;
            if from_ci <= ci {
                visit_projected(key, value, limits, projection, visit)?;
                return Ok(true);
            }
        }
        // Walk the head, then the sealed-block chain, for the version covering
        // `ci` (newest first; exactly one version can satisfy the range).
        let history = self.tx.open_table(HISTORY).map_err(read_error)?;
        let blocks = self.tx.open_table(HISTORY_BLOCK).map_err(read_error)?;
        let mut next: Option<u64> = None;
        loop {
            let raw = match next {
                None => history
                    .get(key)
                    .map_err(read_error)?
                    .map(|value| value.value().to_vec()),
                Some(seq) => blocks
                    .get(history_v2::block_key(key, seq).as_slice())
                    .map_err(read_error)?
                    .map(|value| value.value().to_vec()),
            };
            let Some(raw) = raw else {
                return Ok(false);
            };
            if raw.len() > limits.max_history_block_bytes {
                return Err(StorageError::ResourceExhausted(
                    "MVCC history block exceeds read limit".into(),
                ));
            }
            let (prev, versions) = history_v2::decode_block(&raw).map_err(read_error)?;
            if let Some(value) = versions
                .into_iter()
                .find(|v| v.from_ci <= ci && (v.to_ci == 0 || ci < v.to_ci))
                .and_then(|v| v.value)
            {
                visit_projected(key, &value, limits, projection, visit)?;
                return Ok(true);
            }
            if prev == 0 {
                return Ok(false);
            }
            next = Some(prev);
        }
    }

    pub(crate) fn next_key(
        &self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        include_history: bool,
        direction: ScanDirection,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let data = self.data_table()?;
        let bounds = (
            lower.as_ref().map(Vec::as_slice),
            upper.as_ref().map(Vec::as_slice),
        );
        let mut range = data.range::<&[u8]>(bounds).map_err(read_error)?;
        let current = match direction {
            ScanDirection::Forward => range.next(),
            ScanDirection::Reverse => range.next_back(),
        }
        .transpose()
        .map_err(read_error)?;
        if !include_history {
            return current
                .map(|(key, _)| {
                    limits.check_item(key.value().len(), 0)?;
                    Ok(key.value().to_vec())
                })
                .transpose();
        }
        let history = self.tx.open_table(HISTORY).map_err(read_error)?;
        let mut range = history.range::<&[u8]>(bounds).map_err(read_error)?;
        let old = match direction {
            ScanDirection::Forward => range.next(),
            ScanDirection::Reverse => range.next_back(),
        }
        .transpose()
        .map_err(read_error)?;
        let key = direction.first(
            current.as_ref().map(|(a, _)| a.value()),
            old.as_ref().map(|(b, _)| b.value()),
        );
        key.map(|key| {
            limits.check_item(key.len(), 0)?;
            Ok(key.to_vec())
        })
        .transpose()
    }
}

/// Count one row a range yields (`read_accounting`'s `row` op).
pub(super) fn count_range_row(row: &Result<(Vec<u8>, Vec<u8>), StorageError>) {
    if let Ok((key, _)) = row {
        crate::read_accounting::record("row", key);
    }
}

/// Hand a visible value to `visit` under the projection and item limit.
pub(super) fn visit_projected(
    key: &[u8],
    value: &[u8],
    limits: ReadLimits,
    projection: ScanProjection,
    visit: &mut dyn FnMut(&[u8]),
) -> Result<(), StorageError> {
    if projection == ScanProjection::Keys {
        visit(&[]);
    } else {
        limits.check_item(key.len(), value.len())?;
        visit(value);
    }
    Ok(())
}

impl crate::backend::StorageReadView for RedbReadView {
    fn visit_value(
        &self,
        key: &[u8],
        ci: u64,
        current: bool,
        limits: ReadLimits,
        projection: ScanProjection,
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StorageError> {
        crate::read_accounting::record("get", key);
        if current {
            self.visit_current(key, limits, projection, visit)
        } else {
            self.visit_at(key, ci, limits, projection, visit)
        }
    }

    fn next_key(
        &self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        include_history: bool,
        direction: ScanDirection,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        if let Bound::Included(key) | Bound::Excluded(key) = direction.from(lower, upper) {
            crate::read_accounting::record("seek", key);
        }
        RedbReadView::next_key(self, lower, upper, limits, include_history, direction)
    }

    fn current_range<'a>(
        &'a self,
        start: &[u8],
        end: &[u8],
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>> + 'a>, StorageError>
    {
        crate::read_accounting::record("scan", start);
        Ok(Box::new(
            RedbReadView::current_range(self, start, end, limits, projection)?
                .inspect(count_range_row),
        ))
    }

    fn native_range<'a>(
        &'a self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<
        Option<Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>> + 'a>>,
        StorageError,
    > {
        if let Bound::Included(key) | Bound::Excluded(key) = lower {
            crate::read_accounting::record("scan", key);
        }
        Ok(Some(Box::new(
            RedbReadView::native_range(self, lower, upper, limits, projection)?
                .inspect(count_range_row),
        )))
    }

    fn visible_ci(&self) -> Result<u64, StorageError> {
        RedbReadView::visible_ci(self)
    }

    fn history_floor(&self) -> Result<u64, StorageError> {
        RedbReadView::history_floor(self)
    }

    fn snapshot_pinned(&self) -> bool {
        true
    }
}

/// A native read view over every physical shard of one store.
///
/// Physical routing sends each key to exactly one shard, so point reads return
/// the first shard that holds the key and ordered reads merge the per-shard
/// iterators. This lets a multi-shard store serve reads straight from its
/// backend with no in-memory mirror. A single-shard store keeps the
/// optimized current-transaction read; a multi-shard store resolves each key at
/// the snapshot commit index.
pub(crate) struct MergedViews {
    views: Vec<Box<dyn crate::backend::StorageReadView>>,
}

impl MergedViews {
    pub(crate) fn new(views: Vec<Box<dyn crate::backend::StorageReadView>>) -> Self {
        Self { views }
    }

    pub(crate) fn is_single(&self) -> bool {
        self.views.len() == 1
    }

    /// True only when every shard's view is a physically pinned snapshot, so
    /// the `current` fast path is valid for the whole merged view.
    pub(crate) fn snapshot_pinned(&self) -> bool {
        self.views.iter().all(|view| view.snapshot_pinned())
    }

    /// Largest durable commit index across shards (the global watermark).
    pub(crate) fn visible_ci(&self) -> Result<u64, StorageError> {
        let mut visible = 0;
        for view in &self.views {
            visible = visible.max(view.visible_ci()?);
        }
        Ok(visible)
    }

    /// Highest GC floor across shards: a snapshot is serveable only where every
    /// shard still retains history.
    pub(crate) fn history_floor(&self) -> Result<u64, StorageError> {
        let mut floor = 0;
        for view in &self.views {
            floor = floor.max(view.history_floor()?);
        }
        Ok(floor)
    }

    /// Point read of the current value across shards.
    pub(crate) fn get_current(
        &self,
        key: &[u8],
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        for view in &self.views {
            if let Some(value) = view.read_value(key, 0, true, limits, projection)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// Point read at snapshot `ci`, borrowed: `visit` runs once, with the
    /// stored value bytes in place when the key is visible and `None`
    /// otherwise. `current` selects the single-shard current-table fast path
    /// when the snapshot is the latest commit.
    pub(crate) fn visit_value<R>(
        &self,
        key: &[u8],
        ci: u64,
        current: bool,
        limits: ReadLimits,
        projection: ScanProjection,
        visit: impl FnOnce(Option<&[u8]>) -> R,
    ) -> Result<R, StorageError> {
        let mut visit = Some(visit);
        let mut out = None;
        let mut found = |value: &[u8]| {
            if let Some(visit) = visit.take() {
                out = Some(visit(Some(value)));
            }
        };
        if self.is_single() {
            self.views[0].visit_value(key, ci, current, limits, projection, &mut found)?;
        } else {
            for view in &self.views {
                if view.visit_value(key, ci, false, limits, projection, &mut found)? {
                    break;
                }
            }
        }
        Ok(match (out, visit) {
            (Some(out), _) => out,
            (None, Some(visit)) => visit(None),
            (None, None) => unreachable!("a visited value always produces a result"),
        })
    }

    /// Point read at snapshot `ci` (no current-transaction fast path).
    pub(crate) fn get_at(
        &self,
        key: &[u8],
        ci: u64,
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        self.visit_value(key, ci, false, limits, projection, |value| {
            value.map(<[u8]>::to_vec)
        })
    }

    /// Smallest (`Forward`) or largest (`Reverse`) key across shards within
    /// `(lower, upper)`.
    pub(crate) fn next_key(
        &self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        current: bool,
        direction: ScanDirection,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        if self.is_single() {
            return self.views[0].next_key(lower, upper, limits, !current, direction);
        }
        let mut best: Option<Vec<u8>> = None;
        for view in &self.views {
            let key = view.next_key(lower, upper, limits, true, direction)?;
            best = direction.first(best, key);
        }
        Ok(best)
    }

    /// Ordered k-way merge of every shard's current range.
    pub(crate) fn current_range<'a>(
        &'a self,
        start: &[u8],
        end: &[u8],
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<MergeRanges<'a>, StorageError> {
        let mut sources = Vec::with_capacity(self.views.len());
        for view in &self.views {
            sources.push(view.current_range(start, end, limits, projection)?);
        }
        Ok(MergeRanges::new(sources))
    }

    /// `ScanCursor`'s v2 native-iterator fast path (B7 follow-up),
    /// `Bound`-based like [`StorageReadView::native_range`]: k-way merge of
    /// every shard's native cursor. `Ok(None)` when any shard lacks the
    /// fast path (falls back to seek-per-row for the whole merged view —
    /// a partial fast path would need a per-shard fallback inside the
    /// merge, not worth the complexity while every production backend
    /// either has it or is single-shard).
    pub(crate) fn native_range<'a>(
        &'a self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
        limits: ReadLimits,
        projection: ScanProjection,
    ) -> Result<Option<MergeRanges<'a>>, StorageError> {
        let mut sources = Vec::with_capacity(self.views.len());
        for view in &self.views {
            match view.native_range(lower, upper, limits, projection)? {
                Some(source) => sources.push(source),
                None => return Ok(None),
            }
        }
        Ok(Some(MergeRanges::new(sources)))
    }
}

/// One pending head of a [`MergeRanges`] source.
pub(super) enum MergeHead {
    Row(Vec<u8>, Vec<u8>),
    Error(StorageError),
    Done,
}

/// Lazy k-way merge of ordered per-shard ranges. Keys are unique to one shard,
/// so equal keys cannot occur: the merge emits the smallest pending key from
/// whichever shard owns it, one row at a time (no materialization).
pub(crate) struct MergeRanges<'a> {
    sources: Vec<Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>> + 'a>>,
    heads: Vec<MergeHead>,
}

impl<'a> MergeRanges<'a> {
    fn new(
        sources: Vec<Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>), StorageError>> + 'a>>,
    ) -> Self {
        let mut merge = Self {
            heads: (0..sources.len()).map(|_| MergeHead::Done).collect(),
            sources,
        };
        for index in 0..merge.sources.len() {
            merge.advance(index);
        }
        merge
    }

    fn advance(&mut self, index: usize) {
        self.heads[index] = match self.sources[index].next() {
            Some(Ok((key, value))) => MergeHead::Row(key, value),
            Some(Err(error)) => MergeHead::Error(error),
            None => MergeHead::Done,
        };
    }
}

impl Iterator for MergeRanges<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>), StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(index) = self
            .heads
            .iter()
            .position(|head| matches!(head, MergeHead::Error(_)))
        {
            if let MergeHead::Error(error) =
                std::mem::replace(&mut self.heads[index], MergeHead::Done)
            {
                return Some(Err(error));
            }
        }
        let mut best: Option<usize> = None;
        for (index, head) in self.heads.iter().enumerate() {
            if let MergeHead::Row(key, _) = head {
                let replace = match best {
                    None => true,
                    Some(best_index) => match &self.heads[best_index] {
                        MergeHead::Row(best_key, _) => key < best_key,
                        _ => true,
                    },
                };
                if replace {
                    best = Some(index);
                }
            }
        }
        let index = best?;
        let head = std::mem::replace(&mut self.heads[index], MergeHead::Done);
        self.advance(index);
        match head {
            MergeHead::Row(key, value) => Some(Ok((key, value))),
            _ => unreachable!("best index always holds a row"),
        }
    }
}
