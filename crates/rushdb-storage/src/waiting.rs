//! Where a commit only waits, so the thread pool running it can lend its
//! slot out meanwhile.
//!
//! A write request holds a scheduler worker for its whole commit, including
//! the parts where it does nothing but wait: for its tenant's commit lock,
//! for admission, for the publish lock, and for its group to become
//! durable. Beside a bulk load those waits are most of a light write's
//! time, and a pool sized to the cores fills up with waiting requests while
//! queued ones starve. A pool that installs a [`Hook`] on its threads hears
//! when such a wait starts and ends ([`during`]) and can run another job in
//! the slot meanwhile.
//!
//! Only waits are wrapped, never the build or the expansion, so a pool that
//! lends slots still bounds the CPU work it runs. A committer that becomes
//! the publisher while waiting for its group publishes outside its slot;
//! publishing is serialized, so that adds at most one thread.

use std::cell::RefCell;
use std::sync::{Arc, LockResult, Mutex, MutexGuard};

/// Told when a thread it is installed on starts and stops waiting.
pub trait Hook: Send + Sync {
    /// The thread is about to wait.
    fn enter(&self);
    /// The wait is over. Must not block: the thread may hold locks that
    /// the jobs running in its lent slot need.
    fn exit(&self);
}

thread_local! {
    static HOOK: RefCell<Option<Arc<dyn Hook>>> = const { RefCell::new(None) };
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Install `hook` on the calling thread (`None` removes it).
pub fn install(hook: Option<Arc<dyn Hook>>) {
    HOOK.with(|slot| *slot.borrow_mut() = hook);
}

/// Ends a wait on drop, so a panic or an early return cannot keep the slot
/// lent.
struct Waiting(Option<Arc<dyn Hook>>);

impl Drop for Waiting {
    fn drop(&mut self) {
        DEPTH.with(|depth| depth.set(depth.get() - 1));
        if let Some(hook) = &self.0 {
            hook.exit();
        }
    }
}

/// Run `wait` as a wait: the calling thread's hook, if any, hears it start
/// and end. Nested waits are reported once, by the outermost.
pub fn during<R>(wait: impl FnOnce() -> R) -> R {
    let outermost = DEPTH.with(|depth| {
        depth.set(depth.get() + 1);
        depth.get() == 1
    });
    let hook = if outermost {
        HOOK.with(|slot| slot.borrow().clone())
    } else {
        None
    };
    if let Some(hook) = &hook {
        hook.enter();
    }
    let _waiting = Waiting(hook);
    wait()
}

/// What a request needs only until its commit waits to become durable,
/// such as a write's phase token: its memory is spent planning and
/// expanding, not waiting or answering.
pub type UntilDurable = Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>>;

thread_local! {
    static UNTIL_DURABLE: RefCell<Option<UntilDurable>> = const { RefCell::new(None) };
}

/// Release `slot`'s content when the calling thread's next commit starts
/// waiting to become durable ([`durable`]), replacing any slot held before.
pub fn hold_until_durable(slot: &UntilDurable) {
    UNTIL_DURABLE.with(|held| *held.borrow_mut() = Some(Arc::clone(slot)));
}

/// Stop releasing `slot` at a durable wait: its holder is done with it.
pub fn forget_until_durable(slot: &UntilDurable) {
    UNTIL_DURABLE.with(|held| {
        let mut held = held.borrow_mut();
        if held.as_ref().is_some_and(|mine| Arc::ptr_eq(mine, slot)) {
            *held = None;
        }
    });
}

/// [`during`] for a commit's durable wait, first releasing what the thread
/// holds until then ([`hold_until_durable`]).
pub(crate) fn durable<R>(wait: impl FnOnce() -> R) -> R {
    if let Some(slot) = UNTIL_DURABLE.with(|held| held.borrow_mut().take()) {
        let content = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(content);
    }
    during(wait)
}

/// Lock `mutex`, as a wait.
///
/// # Errors
/// As [`Mutex::lock`].
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> LockResult<MutexGuard<'_, T>> {
    during(|| mutex.lock())
}

impl crate::Store {
    /// [`Self::acquire_admission_now`], as a wait.
    pub(crate) fn acquire_admission(
        &self,
        lane: crate::fair_gate::Lane,
    ) -> Result<MutexGuard<'_, crate::SequencerState>, crate::StorageError> {
        during(|| self.acquire_admission_now(lane))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Count {
        entered: AtomicUsize,
        exited: AtomicUsize,
    }

    impl Hook for Count {
        fn enter(&self) {
            self.entered.fetch_add(1, Ordering::SeqCst);
        }
        fn exit(&self) {
            self.exited.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn a_durable_wait_releases_what_the_thread_holds_until_then() {
        let slot: UntilDurable = Arc::new(Mutex::new(Some(Box::new(7u8))));
        hold_until_durable(&slot);
        during(|| ());
        assert!(slot.lock().unwrap().is_some(), "a plain wait keeps it");
        durable(|| ());
        assert!(
            slot.lock().unwrap().is_none(),
            "the durable wait releases it"
        );
        // A forgotten slot is kept.
        let kept: UntilDurable = Arc::new(Mutex::new(Some(Box::new(8u8))));
        hold_until_durable(&kept);
        forget_until_durable(&kept);
        durable(|| ());
        assert!(kept.lock().unwrap().is_some());
    }

    #[test]
    fn the_outermost_wait_is_reported_once_and_ends_on_unwind() {
        let count = Arc::new(Count::default());
        install(Some(count.clone()));
        let value = during(|| during(|| 7));
        assert_eq!(value, 7);
        assert_eq!(count.entered.load(Ordering::SeqCst), 1);
        assert_eq!(count.exited.load(Ordering::SeqCst), 1);
        let unwound = std::panic::catch_unwind(|| during(|| panic!("in a wait")));
        assert!(unwound.is_err());
        assert_eq!(count.exited.load(Ordering::SeqCst), 2);
        // A wait after the unwind is outermost again.
        during(|| ());
        assert_eq!(count.entered.load(Ordering::SeqCst), 3);
        install(None);
        during(|| ());
        assert_eq!(count.entered.load(Ordering::SeqCst), 3);
    }
}
