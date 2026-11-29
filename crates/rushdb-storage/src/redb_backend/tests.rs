use super::*;
use crate::backend::{StorageBackend, StorageReadView};
use crate::resources::ByteBudget;

#[test]
fn shard_path_parser_rejects_malformed_suffixes() {
    assert_eq!(
        shard_id_from_path(std::path::Path::new("rushdb.redb")).unwrap(),
        0
    );
    assert_eq!(
        shard_id_from_path(std::path::Path::new("rushdb-7.redb")).unwrap(),
        7
    );
    assert!(shard_id_from_path(std::path::Path::new("rushdb-main.redb")).is_err());
}

#[test]
fn malformed_last_applied_watermark_is_not_treated_as_zero() {
    let (dir, backend) = open_backend("corrupt-watermark");
    {
        let db = backend.db.read().unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut data = tx.open_table(DATA).unwrap();
            data.insert(LAST_APPLIED_KEY, &[0xff, 0x00][..]).unwrap();
        }
        tx.commit().unwrap();
    }
    let error = backend.load_watermark().unwrap_err();
    assert!(error.contains("corrupt last-applied watermark"));
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_gc_checkpoint_is_not_treated_as_zero() {
    let (dir, backend) = open_backend("corrupt-checkpoint");
    {
        let db = backend.db.read().unwrap();
        let tx = db.begin_write().unwrap();
        {
            let mut table = tx.open_table(CHECKPOINT_TABLE).unwrap();
            table.insert(CHECKPOINT_KEY, &[0xff, 0x00][..]).unwrap();
        }
        tx.commit().unwrap();
    }
    let Err(error) = RedbBackend::load(&backend) else {
        panic!("corrupt checkpoint must fail closed")
    };
    assert!(error.contains("corrupt GC checkpoint"));
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn compaction_reports_busy_while_a_read_transaction_is_open() {
    // redb refuses to compact while any read transaction is open, and a
    // view outlives the database lock it was opened under. The backend
    // reports that as busy at once, never waiting (a reader may need the
    // lock again before it lets go: a 2.3 s ingest stall, measured); the
    // store retries with its locks released.
    let (dir, backend) = open_backend("compact-busy");
    backend
        .apply(&[Op::Put(b"k".to_vec(), vec![7; 4096])], 1)
        .unwrap();
    let view = backend.read_view().unwrap();
    let started = std::time::Instant::now();
    assert_eq!(backend.compact().unwrap_err(), crate::backend::COMPACT_BUSY);
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
    // The reader can still write while compaction was refused.
    backend
        .apply(&[Op::Put(b"k2".to_vec(), b"v".to_vec())], 2)
        .unwrap();
    drop(view);
    backend.compact().unwrap();
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

fn open_backend(name: &str) -> (std::path::PathBuf, RedbBackend) {
    let dir = std::env::temp_dir().join(format!(
        "rushdb-expiry-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rushdb.redb");
    let budget = ByteBudget::new("test", 8 * 1024 * 1024).unwrap();
    let cache = budget.try_reserve(8 * 1024 * 1024).unwrap();
    let backend = RedbBackend::open(&path, cache).unwrap();
    (dir, backend)
}

#[test]
fn crash_before_first_checkpoint_needs_no_full_repair() {
    // A process that opens the store and dies before its first
    // checkpoint must leave allocator state behind (quick repair), or the
    // next open repairs the whole file (10.9 s at 2M records).
    const CHILD: &str = "RUSHDB_REDB_CRASH_PATH";
    if let Ok(path) = std::env::var(CHILD) {
        let budget = ByteBudget::new("test", 8 * 1024 * 1024).unwrap();
        let backend = RedbBackend::open(
            Path::new(&path),
            budget.try_reserve(8 * 1024 * 1024).unwrap(),
        )
        .unwrap();
        std::mem::forget(backend);
        std::process::abort();
    }
    let dir = crate::TempPath::dir("redb-crash");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rushdb.redb");
    // A first, clean open creates the file (the state after a clean stop).
    {
        let budget = ByteBudget::new("test", 8 * 1024 * 1024).unwrap();
        let backend =
            RedbBackend::open(&path, budget.try_reserve(8 * 1024 * 1024).unwrap()).unwrap();
        backend
            .apply(&[Op::Put(b"k".to_vec(), b"v".to_vec())], 1)
            .unwrap();
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "redb_backend::tests::crash_before_first_checkpoint_needs_no_full_repair",
            "--nocapture",
        ])
        .env(CHILD, &path)
        .status()
        .unwrap();
    assert!(!status.success(), "the child must crash");
    let repaired = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&repaired);
    let db = redb::Database::builder()
        .set_repair_callback(move |_| flag.store(true, Ordering::SeqCst))
        .open(&path)
        .unwrap();
    drop(db);
    assert!(
        !repaired.load(Ordering::SeqCst),
        "a crash between open and the first checkpoint must not force a full repair"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// What [`kill_after`] saw.
struct Killed {
    /// Progress points of the full repair the reopen ran (empty: none).
    repair: Vec<f64>,
    /// How long the reopen took.
    reopen: std::time::Duration,
    /// Every data row before the child ran, after the reopen, and after
    /// GC then ran to the end on the reopened store.
    data: [Vec<(Vec<u8>, Vec<u8>)>; 3],
    /// History expiry rows at the same three points.
    expiry: [usize; 3],
}

/// A store with `keys` keys of history to retire and free space to
/// compact, closed cleanly after a checkpoint; then a child process
/// opens it, runs `scenario` and is killed with SIGKILL.
fn kill_after(scenario: &str, keys: u32) -> Killed {
    let dir = crate::TempPath::dir(&format!("redb-kill-{scenario}"));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rushdb.redb");
    let open = |path: &Path| {
        let budget = ByteBudget::new("test", 8 * 1024 * 1024).unwrap();
        RedbBackend::open(path, budget.try_reserve(8 * 1024 * 1024).unwrap()).unwrap()
    };
    let before = {
        let backend = open(&path);
        let value = vec![7u8; 4096];
        for ci in 1..=40u64 {
            // Every commit rewrites the same keys (history to retire)
            // and the last ones delete most (free pages to compact).
            let ops: Vec<Op> = (0..keys)
                .map(|key| {
                    let key = key.to_be_bytes().to_vec();
                    if ci > 30 && key[3] % 8 != 0 {
                        Op::Del(key)
                    } else {
                        Op::Put(key, value.clone())
                    }
                })
                .collect();
            backend.apply(&ops, ci).unwrap();
        }
        assert!(backend.checkpoint(40).unwrap());
        (data_rows(&backend), expiry_rows(&backend))
    };
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "redb_backend::tests::kill_child", "--nocapture"])
        .env(KILL_PATH, &path)
        .env(KILL_SCENARIO, scenario)
        .status()
        .unwrap();
    assert!(!status.success(), "the child must be killed");
    let started = std::time::Instant::now();
    let reopened = open(&path);
    let reopen = started.elapsed();
    let killed = (data_rows(&reopened), expiry_rows(&reopened));
    reopened.retire_before(u64::MAX).unwrap();
    let swept = (data_rows(&reopened), expiry_rows(&reopened));
    let repair = reopened.open_repair.clone();
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
    Killed {
        repair,
        reopen,
        data: [before.0, killed.0, swept.0],
        expiry: [before.1, killed.1, swept.1],
    }
}

/// Asserts the reopen after `killed` ran no full repair, took no time
/// to speak of, lost no data row, and that GC then finished.
fn assert_reopened_cleanly(killed: &Killed) {
    assert_eq!(killed.repair, Vec::<f64>::new());
    assert!(
        killed.reopen < std::time::Duration::from_secs(5),
        "{:?}",
        killed.reopen
    );
    assert_eq!(killed.data[1], killed.data[0]);
    assert_eq!(killed.data[2], killed.data[0]);
    assert!(killed.expiry[0] > 0);
    assert_eq!(killed.expiry[2], 0);
}

const KILL_PATH: &str = "RUSHDB_REDB_KILL_PATH";
const KILL_SCENARIO: &str = "RUSHDB_REDB_KILL_SCENARIO";

/// The child of [`kill_after`]: a no-op unless it runs as one.
#[test]
fn kill_child() {
    let (Ok(path), Ok(scenario)) = (std::env::var(KILL_PATH), std::env::var(KILL_SCENARIO)) else {
        return;
    };
    let budget = ByteBudget::new("test", 8 * 1024 * 1024).unwrap();
    let mut backend = RedbBackend::open(
        Path::new(&path),
        budget.try_reserve(8 * 1024 * 1024).unwrap(),
    )
    .unwrap();
    backend.flush_bound = 64 * 1024;
    // One key per batch: `batches` GC batches, the walk left unfinished.
    let gc_batches = |batches: usize| {
        let mut cursor = None;
        for _ in 0..batches {
            cursor = backend.retire_before_batch(u64::MAX, cursor, 1).unwrap();
        }
    };
    match scenario.as_str() {
        "gc" => backend.retire_before(u64::MAX).unwrap(),
        "gc-one-batch" => gc_batches(1),
        // The last two buffered behind the last durable batch.
        "gc-mid-loop" => gc_batches(5 * GC_DURABLE_EVERY + 2),
        "compact" => backend.compact().unwrap(),
        "paced" => {
            // Rewrites of the surviving keys (32 KiB a commit), each
            // checkpointed as the flusher does once its bound is due;
            // the last one stays buffered.
            let value = vec![9u8; 4096];
            for ci in 41..=61u64 {
                let ops: Vec<Op> = (0..64u32)
                    .map(u32::to_be_bytes)
                    .filter(|key| key[3] % 8 == 0)
                    .map(|key| Op::Put(key.to_vec(), value.clone()))
                    .collect();
                let _ = backend.apply(&ops, ci);
                if backend.take_flush_due() {
                    let _ = backend.checkpoint(ci);
                }
            }
        }
        "compact-then-tick" => {
            // Checkpointed before: the tick after the compaction finds
            // nothing unsynced and the LSN unchanged (an idle store).
            backend.checkpoint(40).unwrap();
            backend.compact().unwrap();
            // No assert here: a panic would close redb cleanly on unwind.
            let _ = backend.checkpoint(40);
        }
        other => panic!("unknown scenario {other}"),
    }
    std::mem::forget(backend);
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &std::process::id().to_string()])
        .status();
    std::process::abort();
}

#[test]
fn a_kill_between_paced_checkpoints_reopens_without_a_full_repair() {
    let killed = kill_after("paced", 64);
    assert_eq!(killed.repair, Vec::<f64>::new());
    assert!(
        killed.reopen < std::time::Duration::from_secs(5),
        "{:?}",
        killed.reopen
    );
    // The paced checkpoints made the child's rewrites durable.
    assert_ne!(killed.data[1], killed.data[0]);
    assert_eq!(killed.data[2], killed.data[1]);
    assert_eq!(killed.expiry[2], 0);
}

#[test]
fn a_shard_asks_for_one_checkpoint_per_bound_of_buffered_writes() {
    let (dir, mut backend) = open_backend("paced-flush");
    backend.flush_bound = 64 * 1024;
    let put = |backend: &RedbBackend, ci: u64| {
        backend
            .apply(
                &[Op::Put(ci.to_be_bytes().to_vec(), vec![1u8; 40 * 1024])],
                ci,
            )
            .unwrap();
    };
    put(&backend, 1);
    assert!(!backend.take_flush_due(), "below the bound");
    put(&backend, 2);
    assert!(backend.take_flush_due());
    assert!(!backend.take_flush_due(), "handed out once");
    put(&backend, 3);
    assert!(!backend.take_flush_due(), "claimed until a durable commit");
    assert!(backend.checkpoint(3).unwrap());
    assert!(!backend.take_flush_due(), "the checkpoint wrote it out");
    put(&backend, 4);
    put(&backend, 5);
    assert!(backend.take_flush_due());
    // The GC batch that completes a sweep is durable: it counts too.
    backend.retire_before(5).unwrap();
    put(&backend, 6);
    assert!(!backend.take_flush_due());
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_kill_right_after_a_gc_pass_reopens_without_a_full_repair() {
    let killed = kill_after("gc", 64);
    assert_reopened_cleanly(&killed);
    // The pass's last batch is durable: nothing is left to redo.
    assert_eq!(killed.expiry[1], 0);
}

#[test]
fn a_kill_right_after_a_buffered_gc_batch_rolls_it_back_and_gc_redoes_it() {
    let killed = kill_after("gc-one-batch", 64);
    assert_reopened_cleanly(&killed);
    assert_eq!(killed.expiry[1], killed.expiry[0]);
}

#[test]
fn a_kill_in_the_middle_of_a_gc_pass_keeps_its_durable_batches() {
    // Every `GC_DURABLE_EVERY`-th batch is durable: the reopen keeps what
    // those reclaimed and the next pass redoes the buffered tail.
    let killed = kill_after("gc-mid-loop", 64);
    assert_reopened_cleanly(&killed);
    assert!(
        killed.expiry[1] < killed.expiry[0] && killed.expiry[1] > 0,
        "{:?}",
        killed.expiry
    );
}

/// redb's allocated pages (freed pages not yet reusable included)
/// before and after sweeping a long history backlog: with a checkpoint
/// after every `per_tick` one-key batches (the maintenance cadence), or
/// with none at all (`None`).
fn pages_around_a_sweep(name: &str, per_tick: Option<usize>) -> (u64, u64) {
    let (dir, backend) = open_backend(name);
    let pages = |backend: &RedbBackend| {
        let db = backend.db.read().unwrap();
        let tx = db.begin_write().unwrap();
        let pages = tx.stats().unwrap().allocated_pages();
        tx.abort().unwrap();
        pages
    };
    let value = vec![3u8; 1024];
    for ci in 1..=30u64 {
        let ops: Vec<Op> = (0..400u32)
            .map(|key| Op::Put(key.to_be_bytes().to_vec(), value.clone()))
            .collect();
        backend.apply(&ops, ci).unwrap();
    }
    assert!(backend.checkpoint(30).unwrap());
    let before = pages(&backend);
    let mut cursor = None;
    loop {
        for _ in 0..per_tick.unwrap_or(usize::MAX) {
            cursor = backend.retire_before_batch(u64::MAX, cursor, 1).unwrap();
            if cursor.is_none() {
                break;
            }
        }
        if per_tick.is_some() {
            backend.checkpoint(30).unwrap();
        }
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(expiry_rows(&backend), 0);
    let after = pages(&backend);
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
    (before, after)
}

#[test]
fn a_long_gc_backlog_reuses_the_pages_it_frees() {
    // redb reuses no page a buffered commit freed until a durable one:
    // the maintenance checkpoints, or every `GC_DURABLE_EVERY`-th batch
    // when none comes, keep a long sweep from growing the file.
    let (before, ticked) = pages_around_a_sweep("gc-growth-ticked", Some(8));
    let (_, unticked) = pages_around_a_sweep("gc-growth-unticked", None);
    assert!(ticked < before / 4, "{before} -> {ticked}");
    // Without checkpoints, freed pages still come back about as soon.
    assert!(
        unticked <= 2 * ticked,
        "ticked {ticked}, unticked {unticked}"
    );
}

#[test]
fn a_kill_after_a_compaction_and_the_next_tick_reopens_without_a_full_repair() {
    assert_eq!(
        kill_after("compact-then-tick", 64).repair,
        Vec::<f64>::new()
    );
}

#[test]
fn a_new_store_opens_without_reporting_a_repair() {
    let (dir, backend) = open_backend("new-store");
    assert_eq!(backend.open_repair, Vec::<f64>::new());
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_full_repair_reports_its_progress() {
    // redb compaction commits without allocator state: a kill before the
    // next checkpoint forces the full repair, which reports its progress.
    let progress = kill_after("compact", 64).repair;
    assert!(progress.len() >= 3, "{progress:?}");
    assert_eq!(progress.first().copied(), Some(0.0));
    assert!(
        progress.windows(2).all(|pair| pair[0] <= pair[1]),
        "{progress:?}"
    );
    assert!(
        progress.last().is_some_and(|last| *last >= 0.6),
        "{progress:?}"
    );
}

#[test]
fn backend_mutex_durations_are_measured() {
    // RM-7: wait/hold durations are recorded and surfaced.
    let (dir, backend) = open_backend("mutex-metrics");
    backend
        .apply(&[Op::Put(b"k".to_vec(), b"v".to_vec())], 1)
        .unwrap();
    assert!(backend.mutex_hold_ns.load(Ordering::Relaxed) > 0);
    assert!(backend.mutex_hold_max_ns.load(Ordering::Relaxed) > 0);
    let times = crate::backend::StorageBackend::lock_times(&backend);
    // Cumulative hold is always at least the single maximum hold.
    assert!(times.hold_ns >= times.hold_max_ns && times.hold_max_ns > 0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_history_gc_batch_ends_at_its_hold_bound() {
    // SCALE-2: a batch stops after its time bound even when keys remain,
    // and resumes from where it stopped.
    let (dir, backend) = open_backend("gc-hold-bound");
    for ci in 1..=4u64 {
        let ops: Vec<Op> = (0..8u8)
            .map(|key| Op::Put(vec![key], ci.to_be_bytes().to_vec()))
            .collect();
        backend.apply(&ops, ci).unwrap();
    }
    let cursor = backend
        .retire_before_batch_within(4, None, 512, std::time::Duration::ZERO)
        .unwrap();
    assert!(
        cursor.is_some(),
        "a zero bound must end the batch after one key"
    );
    let mut batches = 1;
    let mut cursor = cursor;
    while cursor.is_some() {
        cursor = backend
            .retire_before_batch_within(4, cursor, 512, std::time::Duration::ZERO)
            .unwrap();
        batches += 1;
    }
    // One key per batch: the 8 keys' expired versions, plus the batch
    // that finds none left.
    assert_eq!(batches, 9);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn every_writer_hold_is_counted_under_its_holder() {
    // SCALE-2: each write transaction is attributed to what held the
    // writer, so the longest holds can be told apart.
    let (dir, backend) = open_backend("writer-holds");
    backend
        .apply(&[Op::Put(b"k".to_vec(), b"v".to_vec())], 1)
        .unwrap();
    backend
        .apply_many(&[CommitOps {
            ci: 2,
            base: &[Op::Put(b"k".to_vec(), b"w".to_vec())],
            derived: &[],
        }])
        .unwrap();
    backend.checkpoint(2).unwrap();
    backend.retire_before_batch(1, None, 16).unwrap();
    let holds: std::collections::HashMap<&str, crate::WriterHolds> =
        crate::backend::StorageBackend::writer_holds(&backend)
            .into_iter()
            .map(|(holder, holds)| (holder.label(), holds))
            .collect();
    let count = |label: &str| holds[label].counts.iter().sum::<u64>();
    assert_eq!(count("materialize"), 2);
    assert_eq!(count("checkpoint"), 1);
    assert_eq!(count("history_gc"), 1);
    assert_eq!(count("pause"), 0);
    assert!(holds["checkpoint"].sum_seconds > 0.0);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn read_view_does_not_wait_for_an_open_write_transaction() {
    // C1 / F3: the publisher holds the backend lock for its whole write
    // transaction (page-miss I/O included). Readers must not queue behind
    // it — redb serves them from MVCC.
    let (dir, backend) = open_backend("reader-vs-writer");
    backend
        .apply(&[Op::Put(b"k".to_vec(), b"before".to_vec())], 1)
        .unwrap();
    let backend = Arc::new(backend);
    let (opened_tx, opened_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer = {
        let backend = Arc::clone(&backend);
        std::thread::spawn(move || {
            let db = backend.lock_db().unwrap();
            let tx = db.begin_write().unwrap();
            opened_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            tx.commit().unwrap();
        })
    };
    opened_rx.recv().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    {
        let backend = Arc::clone(&backend);
        std::thread::spawn(move || {
            let view = backend.read_view().unwrap();
            let value = view
                .read_value(
                    b"k",
                    0,
                    true,
                    ReadLimits::default(),
                    ScanProjection::KeyValue,
                )
                .unwrap();
            done_tx.send(value).unwrap();
        });
    }
    let seen = done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("read_view blocked behind an open write transaction");
    assert_eq!(
        seen.as_deref(),
        Some(&b"before"[..]),
        "reader must observe the pre-transaction snapshot"
    );
    release_tx.send(()).unwrap();
    writer.join().unwrap();
    drop(backend);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn injected_backend_faults_surface_as_errors() {
    // RM-8: injected apply/retire/compact faults fail loudly and are
    // consumed (the following operation succeeds).
    let (dir, backend) = open_backend("fault-inject");
    backend.fail_next_apply.store(true, Ordering::SeqCst);
    assert!(backend
        .apply(&[Op::Put(b"k".to_vec(), b"v".to_vec())], 1)
        .is_err());
    backend
        .apply(&[Op::Put(b"k".to_vec(), b"v".to_vec())], 1)
        .unwrap();
    backend.fail_next_retire.store(true, Ordering::SeqCst);
    assert!(backend.retire_before(1).is_err());
    backend.fail_next_compact.store(true, Ordering::SeqCst);
    assert!(backend.compact().is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

fn data_rows(backend: &RedbBackend) -> Vec<(Vec<u8>, Vec<u8>)> {
    let db = backend.db.read().unwrap();
    let tx = db.begin_read().unwrap();
    let table = tx.open_table(DATA).unwrap();
    table
        .iter()
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.value().to_vec(), value.value().to_vec())
        })
        .collect()
}

fn expiry_rows(backend: &RedbBackend) -> usize {
    let db = backend.db.read().unwrap();
    let tx = db.begin_read().unwrap();
    let table = tx.open_table(HISTORY_EXPIRY).unwrap();
    table.iter().unwrap().count()
}

fn history_rows(backend: &RedbBackend) -> usize {
    let db = backend.db.read().unwrap();
    let tx = db.begin_read().unwrap();
    let table = tx.open_table(HISTORY).unwrap();
    table.iter().unwrap().count()
}

fn block_rows(backend: &RedbBackend) -> usize {
    let db = backend.db.read().unwrap();
    let tx = db.begin_read().unwrap();
    let table = tx.open_table(HISTORY_BLOCK).unwrap();
    table.iter().unwrap().count()
}

#[test]
fn history_chain_appends_across_sealed_blocks() {
    let (dir, backend) = open_backend("chain");
    let n = history_v2::BLOCK_SIZE as u64 * 2 + 5;
    backend
        .apply(&[Op::Put(b"k".to_vec(), b"v0".to_vec())], 1)
        .unwrap();
    for i in 2..=n {
        backend
            .apply(&[Op::Put(b"k".to_vec(), format!("v{i}").into_bytes())], i)
            .unwrap();
    }
    assert_eq!(history_rows(&backend), 1, "one head row per key");
    assert!(block_rows(&backend) >= 1, "oldest versions are sealed");

    // Reads resolve versions across the head and the sealed chain.
    let view = backend.read_view().unwrap();
    let at = |ci| {
        view.read_value(
            b"k",
            ci,
            false,
            ReadLimits::default(),
            ScanProjection::KeyValue,
        )
        .unwrap()
    };
    // Values are `v0` at ci 1, then `v{i}` at ci i.
    assert_eq!(at(n), Some(format!("v{n}").into_bytes()), "current");
    assert_eq!(at(1), Some(b"v0".to_vec()), "oldest (sealed)");
    assert_eq!(at(2), Some(b"v2".to_vec()), "in the head");
    assert_eq!(at(3), Some(b"v3".to_vec()));
    drop(view);

    // GC at the head watermark reclaims the whole chain.
    assert_eq!(backend.retire_before_batch(n, None, 100).unwrap(), None);
    assert_eq!(history_rows(&backend), 0);
    assert_eq!(block_rows(&backend), 0);
    assert_eq!(expiry_rows(&backend), 0);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn gc_skips_unexpired_history_entirely() {
    let (dir, backend) = open_backend("skip");
    for i in 0..5u64 {
        let key = format!("k{i}").into_bytes();
        backend
            .apply(&[Op::Put(key.clone(), b"v1".to_vec())], 2 * i + 1)
            .unwrap();
        backend
            .apply(&[Op::Put(key, b"v2".to_vec())], 2 * i + 2)
            .unwrap();
    }
    assert_eq!(history_rows(&backend), 5);

    // Nothing has expired at watermark 0: the expiry range is empty, so a
    // one-key batch finishes immediately instead of walking every history
    // key (the pre-index behavior).
    assert_eq!(backend.retire_before_batch(0, None, 1).unwrap(), None);
    assert_eq!(history_rows(&backend), 5, "nothing reclaimed");

    // A real watermark still reclaims everything, bounded by max_keys.
    let mut cursor = None;
    let mut batches = 0;
    while let Some(next) = backend.retire_before_batch(10, cursor, 1).unwrap() {
        cursor = Some(next);
        batches += 1;
        assert!(batches <= 10, "bounded batches must terminate");
    }
    assert!(batches >= 5, "one key per batch, got {batches}");
    assert_eq!(history_rows(&backend), 0);
    assert_eq!(expiry_rows(&backend), 0);
    std::fs::remove_dir_all(dir).ok();
}
