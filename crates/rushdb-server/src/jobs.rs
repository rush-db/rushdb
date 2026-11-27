//! Background jobs: one framework for the work the server runs beside
//! requests (stability revamp item 6).
//!
//! Every background worker is a registered [`Job`]: a name, the sources
//! that wake it (a period, an explicit notify), and a `step` that does one
//! bounded piece of work. The framework owns what each hand-written loop
//! used to own on its own:
//! - **errors**: a failed (or panicked) step is counted and retried with
//!   exponential backoff; a job never ends on its first error;
//! - **lifecycle**: [`Jobs::stop`] lets a running step finish and then ends
//!   every loop ([`Jobs::drain`] waits for them); a step is never aborted;
//! - **state**: per-job last success, step time, steps, failures and
//!   consecutive failures and how long the current run of failures has
//!   lasted ([`Jobs::snapshot`]), and the jobs failing for longer than their
//!   limit ([`Jobs::failing`]), for metrics and `/ready`;
//! - **stepping**: tests run a job's step by hand ([`Jobs::step`]) instead of
//!   waiting on its tick.
//!
//! A job's context (the node) is held weakly: a loop ends when the context
//! is gone, as the hand-written loops did.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

/// What a step left to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// Nothing pending: wait for the next wake.
    Idle,
    /// More is pending: step again at once (after yielding).
    More,
}

/// One background job over a context `C`.
pub(crate) trait Job<C>: Send + Sync + 'static {
    /// One bounded piece of work. Blocking is fine: steps run off the async
    /// workers ([`Offload`]).
    ///
    /// # Errors
    /// Why the step failed; the framework counts it and retries.
    fn step(&self, cx: &C) -> Result<Progress, String>;
}

/// What wakes a job.
#[derive(Clone)]
pub(crate) struct Wake {
    /// Wake at least this often.
    pub(crate) period: Duration,
    /// Wake when notified (a write the job serves, a declared index).
    pub(crate) notify: Option<Arc<Notify>>,
    /// The first periodic wake comes one period after start instead of at
    /// once (work startup must not add to).
    pub(crate) delay_first: bool,
}

/// How a job's failures are handled and reported.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Policy {
    /// The first retry waits this long; each consecutive failure doubles it.
    pub(crate) backoff: Duration,
    /// Retries never wait longer than this.
    pub(crate) max_backoff: Duration,
    /// A job failing for at least this long is reported by
    /// [`Jobs::failing`] (and so by `/ready`). `None`: its failures are
    /// reported in its metrics only.
    pub(crate) failing_limit: Option<Duration>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(30),
            failing_limit: Some(Duration::from_mins(1)),
        }
    }
}

impl Policy {
    /// The wait before the retry after `failures` consecutive failures.
    fn retry_after(&self, failures: u64) -> Duration {
        let doublings = u32::try_from(failures.saturating_sub(1).min(16)).unwrap_or(16);
        self.backoff
            .saturating_mul(1u32 << doublings)
            .min(self.max_backoff)
    }
}

/// Where steps run: a blocking pool off the async workers.
pub(crate) trait Offload: Send + Sync + 'static {
    fn run(&self, work: Box<dyn FnOnce() + Send>) -> JoinHandle<()>;
}

impl Offload for crate::lifecycle::MaintenanceWork {
    fn run(&self, work: Box<dyn FnOnce() + Send>) -> JoinHandle<()> {
        self.spawn(work)
    }
}

/// Tokio's blocking pool (tests, and contexts without a maintenance pool).
pub(crate) struct Blocking;

impl Offload for Blocking {
    fn run(&self, work: Box<dyn FnOnce() + Send>) -> JoinHandle<()> {
        tokio::task::spawn_blocking(work)
    }
}

/// A job's counters, shared by its loop and its readers.
#[derive(Default)]
struct State {
    steps: AtomicU64,
    failures: AtomicU64,
    consecutive_failures: AtomicU64,
    /// Unix milliseconds of the last successful step (0: none yet).
    last_success_ms: AtomicU64,
    /// Microseconds the last step took.
    last_step_us: AtomicU64,
    /// When the current run of failures began.
    failing_since: Mutex<Option<Instant>>,
    last_error: Mutex<Option<String>>,
}

impl State {
    /// How long the current run of failures has lasted (`None`: the last
    /// step succeeded).
    fn failing_for(&self) -> Option<Duration> {
        self.failing_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|since| since.elapsed())
    }

    fn record(&self, outcome: &Result<Progress, String>, took: Duration) {
        self.steps.fetch_add(1, Ordering::Relaxed);
        self.last_step_us.store(
            u64::try_from(took.as_micros()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        let mut since = self
            .failing_since
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match outcome {
            Ok(_) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| {
                        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
                    });
                self.last_success_ms.store(now, Ordering::Relaxed);
                self.consecutive_failures.store(0, Ordering::Relaxed);
                *since = None;
            }
            Err(error) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
                since.get_or_insert_with(Instant::now);
                *self
                    .last_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error.clone());
            }
        }
    }
}

/// A job's state as read at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JobSnapshot {
    pub(crate) name: &'static str,
    pub(crate) steps: u64,
    pub(crate) failures: u64,
    pub(crate) consecutive_failures: u64,
    /// Unix milliseconds of the last successful step (0: none yet).
    pub(crate) last_success_ms: u64,
    pub(crate) last_step_us: u64,
    /// How long the current run of failures has lasted (`None`: the last
    /// step succeeded).
    pub(crate) failing_for: Option<Duration>,
    pub(crate) last_error: Option<String>,
}

struct Registered<C> {
    job: Arc<dyn Job<C>>,
    wake: Wake,
    policy: Policy,
    state: Arc<State>,
}

/// The registered jobs over one context, and their loops once started.
pub(crate) struct Jobs<C> {
    registered: BTreeMap<&'static str, Registered<C>>,
    stop: watch::Sender<bool>,
    loops: Mutex<Vec<JoinHandle<()>>>,
}

impl<C: Send + Sync + 'static> Default for Jobs<C> {
    fn default() -> Self {
        Self {
            registered: BTreeMap::new(),
            stop: watch::channel(false).0,
            loops: Mutex::new(Vec::new()),
        }
    }
}

impl<C: Send + Sync + 'static> Jobs<C> {
    /// Register `job` under `name` (names are unique; registering one again
    /// replaces it before [`Self::start`]).
    pub(crate) fn register(
        &mut self,
        name: &'static str,
        job: impl Job<C>,
        wake: Wake,
        policy: Policy,
    ) {
        self.registered.insert(
            name,
            Registered {
                job: Arc::new(job),
                wake,
                policy,
                state: Arc::default(),
            },
        );
    }

    /// Start one loop per job on the current runtime, stepping on `offload`.
    pub(crate) fn start(&self, cx: &Weak<C>, offload: &Arc<dyn Offload>) {
        let mut loops = self
            .loops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (&name, registered) in &self.registered {
            loops.push(tokio::spawn(run_loop(
                name,
                Arc::clone(&registered.job),
                registered.wake.clone(),
                registered.policy,
                Arc::clone(&registered.state),
                (Weak::clone(cx), Arc::clone(offload)),
                self.stop.subscribe(),
            )));
        }
    }

    /// Run job `name`'s step once on the calling thread, recorded as its
    /// loop records a step. `None`: no such job.
    pub(crate) fn step(&self, name: &str, cx: &C) -> Option<Result<Progress, String>> {
        let registered = self.registered.get(name)?;
        Some(guarded_step(&*registered.job, cx, &registered.state))
    }

    /// Ask every loop to end after its current step.
    pub(crate) fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Stop, then wait for every loop to end.
    pub(crate) async fn drain(&self) {
        self.stop();
        let loops = std::mem::take(
            &mut *self
                .loops
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for handle in loops {
            // A loop ends on its own; a join error is its panic, already
            // contained per step.
            let _ = handle.await;
        }
    }

    /// Whether every started loop has ended (stopped, or its context gone).
    pub(crate) fn finished(&self) -> bool {
        self.loops
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .all(JoinHandle::is_finished)
    }

    /// Every job's state, by name.
    pub(crate) fn snapshot(&self) -> Vec<JobSnapshot> {
        self.registered
            .iter()
            .map(|(&name, registered)| {
                let state = &registered.state;
                JobSnapshot {
                    name,
                    steps: state.steps.load(Ordering::Relaxed),
                    failures: state.failures.load(Ordering::Relaxed),
                    consecutive_failures: state.consecutive_failures.load(Ordering::Relaxed),
                    last_success_ms: state.last_success_ms.load(Ordering::Relaxed),
                    last_step_us: state.last_step_us.load(Ordering::Relaxed),
                    failing_for: state.failing_for(),
                    last_error: state
                        .last_error
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone(),
                }
            })
            .collect()
    }

    /// The jobs that have been failing for at least their limit (jobs
    /// without one are never listed).
    pub(crate) fn failing(&self) -> Vec<&'static str> {
        self.registered
            .iter()
            .filter(|(_, registered)| {
                registered
                    .state
                    .failing_for()
                    .zip(registered.policy.failing_limit)
                    .is_some_and(|(failing, limit)| failing >= limit)
            })
            .map(|(&name, _)| name)
            .collect()
    }
}

/// One step, with a panic contained and counted as a failure.
fn guarded_step<C: 'static>(job: &dyn Job<C>, cx: &C, state: &State) -> Result<Progress, String> {
    let started = Instant::now();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.step(cx)))
        .unwrap_or_else(|_| Err("step panicked".to_owned()));
    state.record(&outcome, started.elapsed());
    outcome
}

async fn run_loop<C: Send + Sync + 'static>(
    name: &'static str,
    job: Arc<dyn Job<C>>,
    wake: Wake,
    policy: Policy,
    state: Arc<State>,
    (cx, offload): (Weak<C>, Arc<dyn Offload>),
    mut stop: watch::Receiver<bool>,
) {
    let mut interval = if wake.delay_first {
        tokio::time::interval_at(tokio::time::Instant::now() + wake.period, wake.period)
    } else {
        tokio::time::interval(wake.period)
    };
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let notified = || async {
        match &wake.notify {
            Some(notify) => notify.notified().await,
            None => std::future::pending().await,
        }
    };
    loop {
        // Wait for a wake (the first tick is immediate unless delayed).
        tokio::select! {
            () = notified() => {}
            _ = interval.tick() => {}
            // A closed channel: the jobs are gone.
            changed = stop.changed() => if changed.is_err() { return },
        }
        // Step while work remains, until stopped or the context is gone.
        loop {
            if *stop.borrow() {
                return;
            }
            let Some(cx) = cx.upgrade() else { return };
            let (job, step_state) = (Arc::clone(&job), Arc::clone(&state));
            let (sender, receiver) = tokio::sync::oneshot::channel();
            // The context is dropped on the pool thread, after the step:
            // the loop never holds it while waiting.
            drop(offload.run(Box::new(move || {
                let outcome = guarded_step(&*job, &cx, &step_state);
                drop(cx);
                let _ = sender.send(outcome);
            })));
            let outcome = receiver
                .await
                .unwrap_or_else(|_| Err("step did not run".to_owned()));
            match outcome {
                Ok(Progress::More) => tokio::task::yield_now().await,
                Ok(Progress::Idle) => break,
                Err(error) => {
                    let failures = state.consecutive_failures.load(Ordering::Relaxed);
                    // Logged on the first failure of a run, then every tenth,
                    // with how long the run has lasted for alerts to key on.
                    if failures == 1 || failures.is_multiple_of(10) {
                        let failing_s = state.failing_for().unwrap_or_default().as_secs();
                        tracing::error!(job = name, failures, failing_s, %error, "background job step failed; retrying");
                    }
                    tokio::select! {
                        () = tokio::time::sleep(policy.retry_after(failures)) => {}
                        changed = stop.changed() => if changed.is_err() { return },
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{Blocking, Job, Jobs, Offload, Policy, Progress, Wake};

    /// A job that fails while `broken` is set, else does `pending` steps of
    /// work and then idles.
    #[derive(Default)]
    struct Probe {
        broken: AtomicBool,
        panics: AtomicBool,
        pending: AtomicU64,
        done: AtomicU64,
    }

    struct ProbeJob;

    impl Job<Probe> for ProbeJob {
        fn step(&self, cx: &Probe) -> Result<Progress, String> {
            assert!(!cx.panics.load(Ordering::SeqCst), "injected");
            if cx.broken.load(Ordering::SeqCst) {
                return Err("injected".to_owned());
            }
            if cx.pending.load(Ordering::SeqCst) == 0 {
                return Ok(Progress::Idle);
            }
            cx.pending.fetch_sub(1, Ordering::SeqCst);
            cx.done.fetch_add(1, Ordering::SeqCst);
            Ok(Progress::More)
        }
    }

    fn fast() -> Policy {
        Policy {
            backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(4),
            failing_limit: Some(Duration::ZERO),
        }
    }

    fn jobs(notify: Option<Arc<tokio::sync::Notify>>) -> Jobs<Probe> {
        let mut jobs = Jobs::default();
        jobs.register(
            "probe",
            ProbeJob,
            Wake {
                period: Duration::from_hours(1),
                notify,
                delay_first: false,
            },
            fast(),
        );
        jobs
    }

    #[test]
    fn a_step_by_hand_is_recorded_like_a_loop_step() {
        let (jobs, probe) = (jobs(None), Probe::default());
        probe.pending.store(1, Ordering::SeqCst);
        assert_eq!(jobs.step("probe", &probe), Some(Ok(Progress::More)));
        assert_eq!(jobs.step("probe", &probe), Some(Ok(Progress::Idle)));
        assert_eq!(jobs.step("missing", &probe), None);
        let [state] = jobs.snapshot().try_into().unwrap();
        assert_eq!((state.steps, state.failures), (2, 0));
        assert!(state.last_success_ms > 0);
    }

    #[test]
    fn failures_and_panics_are_counted_reported_and_recovered_from() {
        let (jobs, probe) = (jobs(None), Probe::default());
        probe.broken.store(true, Ordering::SeqCst);
        assert!(jobs.step("probe", &probe).unwrap().is_err());
        probe.panics.store(true, Ordering::SeqCst);
        assert_eq!(
            jobs.step("probe", &probe),
            Some(Err("step panicked".to_owned()))
        );
        let [state] = jobs.snapshot().try_into().unwrap();
        assert_eq!((state.failures, state.consecutive_failures), (2, 2));
        assert!(state.failing_for.is_some());
        // Failing for its limit (zero here): `/ready` reports it.
        assert_eq!(jobs.failing(), vec!["probe"]);
        probe.panics.store(false, Ordering::SeqCst);
        probe.broken.store(false, Ordering::SeqCst);
        assert_eq!(jobs.step("probe", &probe), Some(Ok(Progress::Idle)));
        let [state] = jobs.snapshot().try_into().unwrap();
        assert_eq!((state.failures, state.consecutive_failures), (2, 0));
        assert_eq!(state.failing_for, None);
        assert!(jobs.failing().is_empty());
    }

    #[test]
    fn a_job_without_a_failing_limit_is_reported_in_its_state_only() {
        let mut jobs = Jobs::default();
        jobs.register(
            "probe",
            ProbeJob,
            Wake {
                period: Duration::from_hours(1),
                notify: None,
                delay_first: false,
            },
            Policy {
                failing_limit: None,
                ..fast()
            },
        );
        let probe = Probe::default();
        probe.broken.store(true, Ordering::SeqCst);
        assert!(jobs.step("probe", &probe).unwrap().is_err());
        let [state] = jobs.snapshot().try_into().unwrap();
        assert_eq!(state.consecutive_failures, 1);
        // Not in `/ready`, but in its state for metrics and alerts.
        assert!(state.failing_for.is_some());
        assert!(jobs.failing().is_empty());
    }

    #[test]
    fn backoff_doubles_per_failure_up_to_its_bound() {
        let policy = Policy {
            backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(1),
            failing_limit: Some(Duration::from_mins(1)),
        };
        let waits: Vec<u128> = (1..=6)
            .map(|failures| policy.retry_after(failures).as_millis())
            .collect();
        assert_eq!(waits, [100, 200, 400, 800, 1000, 1000]);
        assert_eq!(policy.retry_after(u64::MAX), Duration::from_secs(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_survives_failures_works_through_its_backlog_and_drains() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let jobs = jobs(Some(Arc::clone(&notify)));
        let probe = Arc::new(Probe::default());
        probe.broken.store(true, Ordering::SeqCst);
        let offload: Arc<dyn Offload> = Arc::new(Blocking);
        jobs.start(&Arc::downgrade(&probe), &offload);
        // The first tick steps at once: the job fails, and keeps retrying.
        wait_for(|| jobs.snapshot()[0].failures >= 3).await;
        // Repaired, with a backlog: the retry works through all of it.
        probe.pending.store(50, Ordering::SeqCst);
        probe.broken.store(false, Ordering::SeqCst);
        wait_for(|| probe.done.load(Ordering::SeqCst) == 50).await;
        // Idle now; a notify wakes it for new work.
        probe.pending.store(5, Ordering::SeqCst);
        notify.notify_one();
        wait_for(|| probe.done.load(Ordering::SeqCst) == 55).await;
        assert_eq!(jobs.snapshot()[0].consecutive_failures, 0);
        tokio::time::timeout(Duration::from_secs(10), jobs.drain())
            .await
            .expect("every loop ends once stopped");
        // A stopped job steps no more: its loop has ended, so new work and
        // a wake reach nothing.
        assert!(jobs.finished());
        probe.pending.store(1, Ordering::SeqCst);
        notify.notify_one();
        assert_eq!(probe.done.load(Ordering::SeqCst), 55);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_loop_ends_on_its_own_when_its_context_is_gone() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let jobs = jobs(Some(Arc::clone(&notify)));
        let probe = Arc::new(Probe::default());
        let offload: Arc<dyn Offload> = Arc::new(Blocking);
        jobs.start(&Arc::downgrade(&probe), &offload);
        wait_for(|| jobs.snapshot()[0].steps >= 1).await;
        drop(probe);
        // The next wake finds no context: the loop ends without a stop.
        notify.notify_one();
        wait_for(|| jobs.finished()).await;
    }

    /// Waits for a condition the loop reaches (the loop's own progress, not
    /// a timing assumption); fails after ten seconds.
    async fn wait_for(done: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("condition reached");
    }
}
