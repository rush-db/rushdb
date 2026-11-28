//! Write admission: the fair, bounded wait for the sequencer, and the
//! in-flight overlay a writer expands against once admitted.

use super::{fair_gate, Arc, Ordering, OverlayView, SequencerState, StorageError, Store};

impl Store {
    /// Acquire the admission lock for a commit of `lane` (its tenant, or
    /// `None` for a store-wide commit), honoring the configured acquisition
    /// timeout. Waiting writers are admitted round robin across tenants and
    /// in arrival order within one ([`fair_gate`]). A bounded wait turns
    /// unbounded writer queueing into a retryable `resource exhausted`
    /// instead of an unbounded stall (config #4). A follower's store admits
    /// no local commit ([`Self::set_following`]).
    pub(super) fn acquire_admission_now(
        &self,
        lane: fair_gate::Lane,
    ) -> Result<std::sync::MutexGuard<'_, SequencerState>, StorageError> {
        if self.is_following() {
            return Err(StorageError::Following);
        }
        self.admit(lane)
    }

    /// [`Self::acquire_admission_now`] without the follower fence: the
    /// replicated path's admission.
    pub(super) fn admit(
        &self,
        lane: fair_gate::Lane,
    ) -> Result<std::sync::MutexGuard<'_, SequencerState>, StorageError> {
        self.check_health()?;
        let timeout_ms = self.resource_config().lock_acquisition_timeout_ms;
        if timeout_ms == 0 {
            // The turn is held until the mutex is acquired, so only the
            // admitted writer ever waits on the mutex itself.
            let _turn = self.admission_queue.enter(lane);
            return self.health.guard(self.admission_lock.lock());
        }
        let started = std::time::Instant::now();
        let deadline = started + std::time::Duration::from_millis(timeout_ms);
        let record_wait = || {
            let waited = started.elapsed();
            if waited > std::time::Duration::ZERO {
                self.admission_waits.fetch_add(1, Ordering::Relaxed);
                self.admission_wait_ms.fetch_add(
                    u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
            }
        };
        let timed_out = || {
            record_wait();
            StorageError::ResourceExhausted("admission lock acquisition timed out".into())
        };
        let Some(_turn) = self.admission_queue.enter_until(lane, Some(deadline)) else {
            return Err(timed_out());
        };
        // With the turn, the only contender is the writer still admitted.
        loop {
            match self.admission_lock.try_lock() {
                Ok(guard) => {
                    record_wait();
                    return Ok(guard);
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                    drop(poisoned);
                    self.health.fence();
                    return Err(StorageError::Unhealthy);
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(timed_out());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }

    /// Drop the in-flight prefix the published base now subsumes. Called at the
    /// top of every writer's admission critical section. It reads `published`
    /// once; if the publisher advances in between, the overlay just carries an
    /// already-published op redundantly until the next trim, which is harmless
    /// (the base holds the same value).
    pub(super) fn trim_sequencer(&self, state: &mut SequencerState) {
        let published = self.published.load(Ordering::SeqCst);
        while state
            .layers
            .front()
            .is_some_and(|layer| layer.ci() <= published)
        {
            state.layers.pop_front();
        }
    }

    /// Assemble the pending overlay (current committed base + in-flight writes)
    /// used to expand a command without waiting for its predecessors to
    /// publish. The base is the live committed view, opened here and dropped
    /// with the overlay, so no read pin outlives the commit. The caller must
    /// hold the admission guard that owns `state`.
    pub(super) fn sequencer_overlay(
        &self,
        state: &SequencerState,
    ) -> Result<Arc<OverlayView>, StorageError> {
        let base = Arc::new(self.read_view()?);
        Ok(Arc::new(OverlayView::with_layers(
            base,
            state.layers.iter().cloned().collect(),
        )))
    }
}
