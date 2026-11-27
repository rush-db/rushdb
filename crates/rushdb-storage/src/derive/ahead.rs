//! Deriving ahead of the publisher (W3).
//!
//! The publisher derives each commit's derived rows against the state just
//! before it, one commit after another, inside the serial section that
//! also appends the WAL and applies the group. A commit that waits behind a
//! busy publisher can do most of that work on its own thread instead: it
//! runs [`Deriver::prepare`] against a snapshot pinned at the latest
//! published commit, through a recorder that keeps every key and range the
//! deriver read. When the publisher reaches the commit, it checks those
//! reads against every key written since the snapshot (the conflict window
//! for published commits, the group's own ops for the earlier members of
//! its group). If none of them was written, the prepared result is exactly
//! what deriving against the current state would have computed so far, and
//! [`Deriver::finish`] completes it against the true state before the
//! commit. Otherwise, or when anything is uncertain (the window no longer
//! holds the range, a read left the commit's tenant, the deriver declined),
//! the publisher derives the commit itself, as it always did.
//!
//! The slot never makes the publisher wait: a commit whose derivation is
//! still running when the publisher reaches it is derived by the publisher,
//! and the late result is dropped.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rushdb_types::ids::TenantId;
use rushdb_types::keys::{parse_tenant, tenant_prefix};

use super::{DeriveRead, Deriver, Prepared};
use crate::dependency_set::DependencySet;
use crate::{Op, StorageError, Store};

/// Environment switch that turns deriving ahead off (`off`), for the
/// reference run of the test suite (the `derive-ahead` resource is the
/// operator's switch).
pub const ENV_SWITCH: &str = "RUSHDB_DERIVE_AHEAD";

fn enabled_by_env() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var(ENV_SWITCH).map_or(true, |value| !value.eq_ignore_ascii_case("off"))
    })
}

/// Base ops a commit needs before deriving it ahead pays for the snapshot
/// and the recorded reads; smaller commits wait for the publisher.
const MIN_OPS: usize = 8;

/// Reads one prepared result may record. Past this the reads cost more to
/// keep and check than deriving at publication; the result is dropped.
const MAX_READS: usize = 1 << 20;

/// One commit's derivation ahead of publication.
pub(crate) struct Derived {
    /// The published commit the snapshot was pinned at.
    snapshot: u64,
    reads: DependencySet,
    prepared: Prepared,
}

#[cfg(test)]
impl Derived {
    /// A prepared result that read `reads` at `snapshot`.
    pub(crate) fn of_reads(snapshot: u64, reads: DependencySet) -> Self {
        Self {
            snapshot,
            reads,
            prepared: Box::new(()),
        }
    }
}

#[derive(Default)]
enum Slot {
    /// Nobody derived ahead.
    #[default]
    Idle,
    /// The committer is deriving ahead.
    Running,
    Ready(Derived),
    /// The publisher reached the commit; a result arriving now is dropped.
    Taken,
}

/// Where a pending commit's derivation ahead is left for the publisher.
#[derive(Default)]
pub(crate) struct Ahead(Mutex<Slot>);

impl Ahead {
    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Claim the slot for the committer: `false` when the publisher
    /// already reached the commit.
    fn begin(&self) -> bool {
        let mut slot = self.slot();
        if matches!(*slot, Slot::Idle) {
            *slot = Slot::Running;
            true
        } else {
            false
        }
    }

    fn complete(&self, derived: Option<Derived>) {
        let mut slot = self.slot();
        if matches!(*slot, Slot::Running) {
            *slot = derived.map_or(Slot::Taken, Slot::Ready);
        }
    }

    /// The publisher's side: the prepared result if it is ready, and
    /// whether one was still being computed.
    fn take(&self) -> (Option<Derived>, bool) {
        match std::mem::replace(&mut *self.slot(), Slot::Taken) {
            Slot::Ready(derived) => (Some(derived), false),
            Slot::Running => (None, true),
            Slot::Idle | Slot::Taken => (None, false),
        }
    }
}

/// How the publisher derived commits that had a derivation ahead.
#[derive(Debug, Default)]
pub(crate) struct Stats {
    used: AtomicU64,
    stale: AtomicU64,
    late: AtomicU64,
}

/// Counts of derivations ahead since the store opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AheadCounts {
    /// Prepared results the publisher completed.
    pub used: u64,
    /// Prepared results dropped because a commit in between wrote what
    /// they read (or that could no longer be checked).
    pub stale: u64,
    /// Commits the publisher reached while their derivation ahead was
    /// still running.
    pub late: u64,
}

/// A [`DeriveRead`] that records every read and notes one it cannot
/// check against the conflict window.
struct Recorder<'a> {
    inner: &'a dyn DeriveRead,
    tenant: [u8; rushdb_types::keys::TENANT_PREFIX_LEN],
    tenant_end: Vec<u8>,
    state: Mutex<Recorded>,
}

#[derive(Default)]
struct Recorded {
    reads: DependencySet,
    /// A read outside the commit's tenant (its tenant-routed snapshot need
    /// not be current there), of a coordination row (the window omits
    /// those), or past [`MAX_READS`].
    unusable: bool,
}

impl<'a> Recorder<'a> {
    fn new(inner: &'a dyn DeriveRead, tenant: TenantId) -> Self {
        let tenant = tenant_prefix(tenant);
        Self {
            inner,
            tenant_end: crate::prefix_range(&tenant).1,
            tenant,
            state: Mutex::new(Recorded::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record(&self, start: &[u8], end: &[u8], inside: bool) {
        let mut state = self.state();
        if state.unusable {
            return;
        }
        if !inside || state.reads.ranges.len() >= MAX_READS {
            state.unusable = true;
            state.reads = DependencySet::default();
            return;
        }
        state.reads.record(start.to_vec(), end.to_vec());
    }

    fn point(&self, key: &[u8]) {
        let inside = key.starts_with(&self.tenant) && !crate::is_coordination_write(key);
        self.record(key, key, inside);
    }

    /// `[start, end)`, an empty `end` unbounded.
    fn range_read(&self, start: &[u8], end: &[u8]) {
        let inside =
            start >= self.tenant.as_slice() && !end.is_empty() && end <= self.tenant_end.as_slice();
        // A zero-width range reads nothing; recorded, it counts as a point
        // read, which is only conservative.
        self.record(start, end, inside);
    }

    fn finish(self) -> Option<DependencySet> {
        let state = self
            .state
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (!state.unusable).then_some(state.reads)
    }
}

impl DeriveRead for Recorder<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StorageError> {
        self.point(key);
        self.inner.get(key)
    }

    fn value_len(&self, key: &[u8]) -> Result<Option<usize>, StorageError> {
        self.point(key);
        self.inner.value_len(key)
    }

    fn range_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        let (start, end) = crate::prefix_range(prefix);
        self.range_read(&start, &end);
        self.inner.range_prefix(prefix)
    }

    fn range(&self, start: &[u8], end: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StorageError> {
        self.range_read(start, end);
        self.inner.range(start, end)
    }
}

/// The one tenant whose rows `ops` write, or `None` when they write none
/// or several.
fn tenant_of(ops: &[Op]) -> Option<TenantId> {
    let mut tenants = ops.iter().filter_map(|op| parse_tenant(op.key()));
    let first = tenants.next()?;
    tenants.all(|tenant| tenant == first).then_some(first)
}

impl Store {
    fn derives_ahead(&self) -> bool {
        self.resource_config.derive_ahead && enabled_by_env()
    }

    /// The committer's side: derive commit `ci` ahead into `slot` when the
    /// publisher is busy (the commit would wait anyway) and it is large
    /// enough to pay for it. Never fails: anything that goes wrong leaves
    /// the commit to the publisher.
    pub(crate) fn derive_ahead(&self, ci: u64, ops: &[Op], slot: &Ahead) {
        if ops.len() < MIN_OPS || !self.derives_ahead() || self.publish_lock.try_lock().is_ok() {
            return;
        }
        let (Some(deriver), Some(tenant)) = (self.deriver(), tenant_of(ops)) else {
            return;
        };
        if !slot.begin() {
            return;
        }
        let derived = (|| {
            // Everything published by now is in the view opened next; a
            // commit published while it opens may be too, and is checked
            // anyway. So the snapshot counts as no newer than this.
            let published = self.published.load(Ordering::SeqCst);
            let view = self.read_view_for_tenant(&tenant).ok()?;
            let recorder = Recorder::new(&view, tenant);
            let prepared = deriver.prepare(ci, ops, &recorder).ok()??;
            Some(Derived {
                snapshot: published.min(view.commit_index()),
                reads: recorder.finish()?,
                prepared,
            })
        })();
        slot.complete(derived);
    }

    /// Whether nothing written after `derived`'s snapshot meets what it
    /// read: the commits published since (the conflict window holds their
    /// base and derived keys) and `earlier`, the keys the earlier members
    /// of the commit's publish group write.
    pub(crate) fn unchanged<'k>(
        &self,
        derived: &Derived,
        earlier: impl Iterator<Item = &'k [u8]>,
    ) -> bool {
        let published = self.published.load(Ordering::SeqCst);
        if derived.snapshot > published {
            return false;
        }
        let Some(between) = self
            .health
            .cleanup(self.conflicts.lock())
            .keys_between(derived.snapshot, published)
        else {
            return false;
        };
        let reads = derived.reads.index();
        let mut earlier = earlier;
        !between
            .iter()
            .flat_map(|keys| keys.iter())
            .any(|key| reads.contains(key.as_slice()))
            && !earlier.any(|key| reads.contains(key))
    }

    /// The publisher's side: commit `ci`'s derived ops against `before`,
    /// from its derivation ahead when that is still exact, else derived
    /// here. `earlier` are the keys the earlier members of its group write.
    pub(crate) fn derive_published<'k>(
        &self,
        deriver: &Arc<dyn Deriver>,
        slot: &Ahead,
        ci: u64,
        ops: &[Op],
        earlier: impl Iterator<Item = &'k [u8]>,
        before: &dyn DeriveRead,
    ) -> Result<Vec<Op>, StorageError> {
        let (derived, late) = slot.take();
        if late {
            self.derive_ahead_stats.late.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(derived) = derived {
            if self.unchanged(&derived, earlier) {
                self.derive_ahead_stats.used.fetch_add(1, Ordering::Relaxed);
                return deriver.finish(derived.prepared, ci, ops, before);
            }
            self.derive_ahead_stats
                .stale
                .fetch_add(1, Ordering::Relaxed);
        }
        Self::derive_ops(Some(deriver), ci, ops, before)
    }

    /// How the publisher used derivations ahead since the store opened.
    #[must_use]
    pub fn derive_ahead_counts(&self) -> AheadCounts {
        let stats = &self.derive_ahead_stats;
        AheadCounts {
            used: stats.used.load(Ordering::Relaxed),
            stale: stats.stale.load(Ordering::Relaxed),
            late: stats.late.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::derive::MapRead;

    const T: TenantId = TenantId::from_ordinal(7);

    fn key(suffix: &[u8]) -> Vec<u8> {
        let mut key = tenant_prefix(T).to_vec();
        key.extend_from_slice(suffix);
        key
    }

    #[test]
    fn the_recorder_keeps_points_and_ranges_inside_the_tenant() {
        let rows = BTreeMap::from([(key(b"a"), b"1".to_vec()), (key(b"b/1"), b"2".to_vec())]);
        let map = MapRead(&rows);
        let recorder = Recorder::new(&map, T);
        assert_eq!(recorder.get(&key(b"a")).unwrap(), Some(b"1".to_vec()));
        assert_eq!(recorder.range_prefix(&key(b"b/")).unwrap().len(), 1);
        assert_eq!(recorder.value_len(&key(b"c")).unwrap(), None);
        let reads = recorder.finish().expect("every read is inside the tenant");
        let index = reads.index();
        assert!(index.contains(&key(b"a")));
        assert!(index.contains(&key(b"b/2")), "a later row under the prefix");
        assert!(index.contains(&key(b"c")), "an absent key read is a read");
        assert!(!index.contains(&key(b"d")));
    }

    #[test]
    fn a_read_outside_the_tenant_makes_the_result_unusable() {
        let rows = BTreeMap::new();
        let map = MapRead(&rows);
        let recorder = Recorder::new(&map, T);
        recorder.get(&key(b"a")).unwrap();
        recorder
            .get(&tenant_prefix(TenantId::from_ordinal(8)))
            .unwrap();
        assert!(recorder.finish().is_none());
        let unbounded = Recorder::new(&map, T);
        unbounded.range(&key(b"a"), &[]).unwrap();
        assert!(
            unbounded.finish().is_none(),
            "an unbounded end leaves the tenant"
        );
    }

    fn derived() -> Derived {
        Derived::of_reads(0, DependencySet::default())
    }

    #[test]
    fn a_publisher_that_comes_first_takes_the_slot_and_drops_the_late_result() {
        let slot = Ahead::default();
        assert!(slot.begin());
        let (ready, late) = slot.take();
        assert!(ready.is_none() && late);
        slot.complete(Some(derived()));
        assert!(matches!(slot.take(), (None, false)));
        assert!(!slot.begin(), "a taken slot is never claimed again");
    }

    #[test]
    fn a_result_completed_first_is_handed_to_the_publisher_once() {
        let slot = Ahead::default();
        assert!(slot.begin());
        slot.complete(Some(derived()));
        assert!(matches!(slot.take(), (Some(_), false)));
        assert!(matches!(slot.take(), (None, false)));
    }

    #[test]
    fn ops_of_one_tenant_name_it_and_mixed_ones_do_not() {
        let other = {
            let mut key = tenant_prefix(TenantId::from_ordinal(8)).to_vec();
            key.push(b'x');
            key
        };
        let one = [Op::Put(key(b"a"), vec![]), Op::Del(b"sys".to_vec())];
        assert_eq!(tenant_of(&one), Some(T));
        assert_eq!(
            tenant_of(&[Op::Put(key(b"a"), vec![]), Op::Del(other)]),
            None
        );
        assert_eq!(tenant_of(&[Op::Del(b"sys".to_vec())]), None);
    }
}
