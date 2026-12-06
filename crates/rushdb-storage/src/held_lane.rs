//! Holding one tenant's commits (`Store::with_tenant_commits_held`): the
//! fallback that lets a long statement which lost its optimistic commit to
//! concurrent writes finish.
//!
//! A hold is a per-tenant flag, not the tenant's commit lock: the holder's
//! own commits take the lock as usual, and every other commit of the tenant
//! (autocommit and transaction) waits for the flag to clear before taking
//! it, for at most `held-commits-wait-ms`, then fails with a retryable
//! `resource exhausted` error. The hold itself is not bounded: the statement
//! it serves runs to its end.

use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{CommitPhase, StorageError, Store, TenantId};

/// A store (by address) and one of its tenants' commit lanes.
type HeldLane = (usize, Option<TenantId>);

/// Lanes some thread holds, of every store in the process.
static HOLDS: Mutex<Vec<HeldLane>> = Mutex::new(Vec::new());
/// Signalled when a hold ends.
static HOLD_ENDED: Condvar = Condvar::new();
/// `HOLDS.len()`, read without the lock: a commit with no hold anywhere
/// never takes it.
static ACTIVE_HOLDS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The lanes this thread holds through [`Store::with_tenant_commits_held`].
    static HELD_LANES: RefCell<Vec<HeldLane>> = const { RefCell::new(Vec::new()) };
}

impl Store {
    /// Run `work` while holding `tenant`'s commits: until it returns, no
    /// other thread's commit to the tenant starts (each waits, at most
    /// `held-commits-wait-ms`), and every commit enqueued before is published
    /// first, so a read view taken inside `work` is the tenant's latest state.
    /// Commits `work` makes on this thread proceed. A commit that was already
    /// waiting for the tenant's lock when the hold began may still land once;
    /// a caller re-runs its statement to absorb it.
    ///
    /// This is how a long statement that lost its optimistic commit to
    /// concurrent writes finishes: its re-run cannot be invalidated by new
    /// writes, while other tenants keep committing. Other writers of the
    /// tenant wait for it, so it is a fallback, not the first attempt.
    ///
    /// # Errors
    /// Returns [`StorageError`] if the store is fenced, or
    /// [`StorageError::ResourceExhausted`] if another thread held the tenant
    /// for longer than `held-commits-wait-ms`.
    pub fn with_tenant_commits_held<R>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce() -> R,
    ) -> Result<R, StorageError> {
        /// Ends the hold when `work` returns or unwinds.
        struct Held(HeldLane);
        impl Drop for Held {
            fn drop(&mut self) {
                HELD_LANES.with(|lanes| lanes.borrow_mut().retain(|lane| *lane != self.0));
                let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(at) = holds.iter().position(|lane| *lane == self.0) {
                    holds.swap_remove(at);
                    ACTIVE_HOLDS.fetch_sub(1, Ordering::SeqCst);
                }
                drop(holds);
                HOLD_ENDED.notify_all();
            }
        }
        self.check_health()?;
        if self.holds_tenant_commits(Some(tenant)) {
            return Ok(work()); // already held by this thread
        }
        let lane = self.lane(Some(tenant));
        let mut holds = self.wait_while_held(lane)?;
        holds.push(lane);
        ACTIVE_HOLDS.fetch_add(1, Ordering::SeqCst);
        drop(holds);
        HELD_LANES.with(|lanes| lanes.borrow_mut().push(lane));
        let _held = Held(lane);
        // Commits that took the tenant's lock before the flag was set are
        // enqueued once it is free: publish them, so `work` reads them.
        let tenant_lock = self.tenant_lock(Some(tenant))?;
        drop(self.health.guard(crate::waiting::lock(&tenant_lock))?);
        {
            let _publish = self.health.guard(self.publish_lock.lock())?;
            self.drain_and_publish();
        }
        Ok(work())
    }

    fn lane(&self, tenant: Option<&TenantId>) -> HeldLane {
        (std::ptr::from_ref(self) as usize, tenant.copied())
    }

    fn holds_tenant_commits(&self, tenant: Option<&TenantId>) -> bool {
        let lane = self.lane(tenant);
        HELD_LANES.with(|lanes| lanes.borrow().contains(&lane))
    }

    /// Wait until no other thread holds `lane`, for at most
    /// `held-commits-wait-ms` (`0`: without a limit); returns the registry
    /// of holds, locked.
    fn wait_while_held(
        &self,
        lane: HeldLane,
    ) -> Result<MutexGuard<'static, Vec<HeldLane>>, StorageError> {
        let holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
        let held = |holds: &mut Vec<HeldLane>| holds.contains(&lane);
        let limit = self.resource_config.held_commits_wait_ms;
        if limit == 0 {
            return Ok(
                crate::waiting::during(|| HOLD_ENDED.wait_while(holds, held))
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
        let (holds, waited) = crate::waiting::during(|| {
            HOLD_ENDED.wait_timeout_while(holds, Duration::from_millis(limit), held)
        })
        .unwrap_or_else(PoisonError::into_inner);
        if waited.timed_out() && holds.contains(&lane) {
            return Err(StorageError::ResourceExhausted(format!(
                "another statement has held this tenant's writes for {limit} ms \
                 (held-commits-wait-ms) while it runs again after a write conflict; \
                 nothing was written, retry the request"
            )));
        }
        Ok(holds)
    }

    /// The guard of `tenant`'s commit `lock` for one commit, taken once no
    /// other thread holds the tenant's commits
    /// ([`Self::with_tenant_commits_held`]).
    pub(super) fn tenant_commit_guard<'l>(
        &self,
        tenant: Option<&TenantId>,
        lock: &'l Mutex<()>,
    ) -> Result<MutexGuard<'l, ()>, StorageError> {
        let started = std::time::Instant::now();
        if ACTIVE_HOLDS.load(Ordering::SeqCst) > 0 && !self.holds_tenant_commits(tenant) {
            drop(self.wait_while_held(self.lane(tenant))?);
        }
        let guard = self.health.guard(crate::waiting::lock(lock))?;
        self.observe_phase(CommitPhase::TenantLockWait, started);
        Ok(guard)
    }
}
