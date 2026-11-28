//! How long writers hold the store: the hold counters and the timed database guard.

use super::{AtomicU64, Database, Ordering};

/// Per-holder writer-hold histograms: counts per bucket of
/// [`crate::WRITER_HOLD_BOUNDS`] (last slot: above every bound) and the
/// total nanoseconds held.
#[derive(Default)]
pub(super) struct WriterHoldCounters {
    counts: [[AtomicU64; crate::WRITER_HOLD_BOUNDS.len() + 1]; crate::WriterHolder::ALL.len()],
    sum_ns: [AtomicU64; crate::WriterHolder::ALL.len()],
}

impl WriterHoldCounters {
    fn record(&self, holder: crate::WriterHolder, held: std::time::Duration) {
        let seconds = held.as_secs_f64();
        let bucket = crate::WRITER_HOLD_BOUNDS
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(crate::WRITER_HOLD_BOUNDS.len());
        self.counts[holder.index()][bucket].fetch_add(1, Ordering::Relaxed);
        self.sum_ns[holder.index()].fetch_add(
            u64::try_from(held.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    pub(crate) fn snapshot(&self) -> Vec<(crate::WriterHolder, crate::WriterHolds)> {
        crate::WriterHolder::ALL
            .into_iter()
            .map(|holder| {
                let mut holds = crate::WriterHolds::default();
                for (count, counter) in holds.counts.iter_mut().zip(&self.counts[holder.index()]) {
                    *count = counter.load(Ordering::Relaxed);
                }
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "a metric sum; nanosecond precision past 2^53 is not needed"
                )]
                let seconds = self.sum_ns[holder.index()].load(Ordering::Relaxed) as f64 / 1e9;
                holds.sum_seconds = seconds;
                (holder, holds)
            })
            .collect()
    }
}

/// Times one write transaction from before `begin_write` until it drops,
/// after the commit or abort.
pub(super) struct WriterHold<'a> {
    pub(crate) counters: &'a WriterHoldCounters,
    pub(crate) holder: crate::WriterHolder,
    pub(crate) started: std::time::Instant,
}

impl Drop for WriterHold<'_> {
    fn drop(&mut self) {
        self.counters.record(self.holder, self.started.elapsed());
    }
}

/// A redb database-lock guard (shared or exclusive) that records wait/hold
/// durations on drop.
pub(super) struct TimedDbGuard<'a, G> {
    pub(crate) inner: G,
    pub(crate) held_at: std::time::Instant,
    pub(crate) hold_ns: &'a AtomicU64,
    pub(crate) hold_max_ns: &'a AtomicU64,
}

impl<G: std::ops::Deref<Target = Database>> std::ops::Deref for TimedDbGuard<'_, G> {
    type Target = Database;
    fn deref(&self) -> &Database {
        &self.inner
    }
}

impl<G: std::ops::DerefMut<Target = Database>> std::ops::DerefMut for TimedDbGuard<'_, G> {
    fn deref_mut(&mut self) -> &mut Database {
        &mut self.inner
    }
}

impl<G> Drop for TimedDbGuard<'_, G> {
    fn drop(&mut self) {
        let held = u64::try_from(self.held_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.hold_ns.fetch_add(held, Ordering::Relaxed);
        self.hold_max_ns.fetch_max(held, Ordering::Relaxed);
    }
}
