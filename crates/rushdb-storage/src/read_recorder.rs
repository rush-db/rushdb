//! The reads one statement made, as keys and ranges, so its commit is
//! validated against what it read instead of against every later write to
//! its tenant (SQL DML, 3.0.16).
//!
//! A recording view ([`crate::ReadView::recording`]) reports every point
//! read and every scan's bounds here. Reads that cannot be described as
//! keys (a text index search, a resident layer's answer) never escape it:
//! resident layers miss on a recording view, so their answer is read from
//! storage, and an opaque read widens the set to the fallback prefix.

use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::{DependencySet, ScanBounds};

/// Recorded reads above this many collapse into the fallback prefix: the
/// set stays small and validation stays cheap, at the cost of conflicting
/// as widely as before.
const MAX_RECORDED_READS: usize = 65_536;

/// The reads of one statement. Shared by every view that records into it,
/// across the threads a statement runs on.
#[derive(Debug)]
pub struct ReadRecorder {
    /// What the set widens to when a read cannot be recorded as keys (the
    /// tenant's prefix; empty means the whole keyspace).
    fallback: Vec<u8>,
    state: Mutex<Recorded>,
    /// Planning reads (catalogs, statistics) are not recorded while set.
    planning: AtomicBool,
}

#[derive(Debug, Default)]
struct Recorded {
    deps: DependencySet,
    /// The fallback prefix is recorded: nothing narrower adds anything.
    widened: bool,
}

impl ReadRecorder {
    /// A recorder that widens to `fallback` (normally the tenant's key
    /// prefix) when a read cannot be recorded as keys.
    #[must_use]
    pub fn new(fallback: &[u8]) -> Self {
        Self {
            fallback: fallback.to_vec(),
            state: Mutex::new(Recorded::default()),
            planning: AtomicBool::new(false),
        }
    }

    /// Stop recording until the guard drops: for the reads a statement's
    /// planner makes (label and property catalogs, counts and statistics),
    /// which choose how rows are found but are not the rows. The rows are
    /// read again when the plan runs, recorded, so a later write that would
    /// change the answer still conflicts; a write that only moves a
    /// statistic (another label's count) does not. Opaque reads
    /// ([`Self::widen`]) widen even while planning.
    #[must_use]
    pub fn planning(&self) -> PlanningGuard<'_> {
        self.planning.store(true, Ordering::SeqCst);
        PlanningGuard(self)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, start: Vec<u8>, end: Vec<u8>) {
        if self.planning.load(Ordering::SeqCst) {
            return;
        }
        let mut state = self.state();
        if state.widened {
            return;
        }
        state.deps.record(start, end);
        if state.deps.ranges.len() > MAX_RECORDED_READS {
            Self::widen_locked(&self.fallback, &mut state);
        }
    }

    fn widen_locked(fallback: &[u8], state: &mut Recorded) {
        state.deps = DependencySet::default();
        state.deps.record_prefix(fallback);
        state.widened = true;
    }

    /// A read of one key.
    pub(crate) fn point(&self, key: &[u8]) {
        self.push(key.to_vec(), key.to_vec());
    }

    /// A scan over `bounds`: the whole range counts as read, however much of
    /// it the reader consumed, so a key inserted anywhere in it later is a
    /// conflict (no phantoms).
    pub(crate) fn scan(&self, bounds: &ScanBounds) {
        let start = match &bounds.start {
            Bound::Included(key) => key.clone(),
            Bound::Excluded(key) => successor(key),
            Bound::Unbounded => Vec::new(),
        };
        // An empty end means unbounded above (as `DependencySet` reads it).
        let end = match &bounds.end {
            Bound::Excluded(key) => key.clone(),
            Bound::Included(key) => successor(key),
            Bound::Unbounded => Vec::new(),
        };
        if self.planning.load(Ordering::SeqCst) {
            return;
        }
        if start.is_empty() && end.is_empty() {
            let mut state = self.state();
            state.deps.record_prefix(&[]);
            state.widened = true;
            return;
        }
        if start == end {
            // An empty range, which a zero-width pair would turn into a point
            // read of `start`: recording it is harmless but say nothing.
            return;
        }
        self.push(start, end);
    }

    /// A read this recorder cannot describe as keys: from now on every
    /// write under the fallback prefix conflicts.
    pub fn widen(&self) {
        let mut state = self.state();
        if !state.widened {
            Self::widen_locked(&self.fallback, &mut state);
        }
    }

    /// Whether a read widened the set to the fallback prefix.
    #[must_use]
    pub fn widened(&self) -> bool {
        self.state().widened
    }

    /// The reads recorded so far.
    #[must_use]
    pub fn dependencies(&self) -> DependencySet {
        self.state().deps.clone()
    }
}

/// Recording resumes when this drops ([`ReadRecorder::planning`]).
#[derive(Debug)]
pub struct PlanningGuard<'a>(&'a ReadRecorder);

impl Drop for PlanningGuard<'_> {
    fn drop(&mut self) {
        self.0.planning.store(false, Ordering::SeqCst);
    }
}

/// The smallest key after `key`.
fn successor(key: &[u8]) -> Vec<u8> {
    let mut next = Vec::with_capacity(key.len() + 1);
    next.extend_from_slice(key);
    next.push(0);
    next
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;
    use std::sync::Arc;

    use super::{ReadRecorder, MAX_RECORDED_READS};
    use crate::{ScanBounds, ScanProjection, Store};

    fn bounds(start: Bound<&[u8]>, end: Bound<&[u8]>) -> ScanBounds {
        ScanBounds {
            start: start.map(<[u8]>::to_vec),
            end: end.map(<[u8]>::to_vec),
        }
    }

    #[test]
    fn scan_bounds_become_half_open_ranges() {
        let recorder = ReadRecorder::new(b"t");
        recorder.scan(&bounds(Bound::Included(b"b"), Bound::Excluded(b"d")));
        recorder.scan(&bounds(Bound::Excluded(b"f"), Bound::Included(b"g")));
        let deps = recorder.dependencies();
        for (key, read) in [
            (&b"a"[..], false),
            (b"b", true),
            (b"c", true),
            (b"d", false),
            (b"f", false),
            (b"f\0", true),
            (b"g", true),
            (b"g\0", false),
        ] {
            assert_eq!(deps.intersects_key(key), read, "{key:?}");
        }
    }

    #[test]
    fn an_unbounded_end_reads_everything_after_the_start() {
        let recorder = ReadRecorder::new(b"t");
        recorder.scan(&bounds(Bound::Included(b"m"), Bound::Unbounded));
        let deps = recorder.dependencies();
        assert!(!deps.intersects_key(b"l"));
        assert!(deps.intersects_key(b"zzzz"));
        recorder.scan(&bounds(Bound::Unbounded, Bound::Unbounded));
        assert!(recorder.dependencies().intersects_key(b"a"));
    }

    #[test]
    fn an_empty_range_records_nothing() {
        let recorder = ReadRecorder::new(b"t");
        recorder.scan(&bounds(Bound::Included(b"k"), Bound::Excluded(b"k")));
        assert!(recorder.dependencies().is_empty());
    }

    #[test]
    fn planning_reads_are_not_recorded_but_opaque_ones_widen() {
        let recorder = ReadRecorder::new(b"t1");
        {
            let _planning = recorder.planning();
            recorder.point(b"t1-counter");
            assert!(recorder.dependencies().is_empty());
            recorder.widen();
        }
        assert!(recorder.widened());
        let deps = recorder.dependencies();
        assert!(deps.intersects_key(b"t1-anything"));
        assert!(!deps.intersects_key(b"t2-anything"));
        // Recording resumes after planning, and a widened set stays widened.
        recorder.point(b"t2-row");
        assert!(!recorder.dependencies().intersects_key(b"t2-row"));
    }

    #[test]
    fn too_many_reads_collapse_into_the_fallback_prefix() {
        let recorder = ReadRecorder::new(b"t1");
        for n in 0..=MAX_RECORDED_READS {
            recorder.point(format!("t1-{n}").as_bytes());
        }
        assert!(recorder.widened());
        let deps = recorder.dependencies();
        assert_eq!(deps.ranges.len(), 1);
        assert!(deps.intersects_key(b"t1-never-read"));
        assert!(!deps.intersects_key(b"t2-0"));
    }

    #[test]
    fn a_recording_view_reports_points_and_scans_and_its_children_too() {
        let store = Store::new_in_memory();
        let view = Arc::new(store.read_view().unwrap());
        assert!(!view.records_reads());
        let recorder = Arc::new(ReadRecorder::new(b""));
        let recording = view.recording(Arc::clone(&recorder));
        assert!(recording.records_reads());
        assert_eq!(recording.commit_index(), view.commit_index());
        recording.get(b"point").unwrap();
        let mut cursor = recording
            .scan(ScanBounds::prefix(b"range/"), ScanProjection::Keys)
            .unwrap();
        cursor.next_batch(16, 1 << 20).unwrap();
        recording
            .with_materialization_limit(1 << 20)
            .get(b"child")
            .unwrap();
        // The view it was made from records nothing.
        view.get(b"unrecorded").unwrap();
        let deps = recorder.dependencies();
        assert!(deps.intersects_key(b"point"));
        assert!(deps.intersects_key(b"range/x"));
        assert!(deps.intersects_key(b"child"));
        assert!(!deps.intersects_key(b"unrecorded"));
        assert!(!deps.intersects_key(b"range0"));
    }
}
