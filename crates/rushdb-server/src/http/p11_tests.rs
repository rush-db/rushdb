use axum::http::StatusCode;

use super::execute::bounded_response;
use super::jobs::{spawn_gc_worker, watchdog_compact};
use super::operator::backup_target;
use super::respond::{coded_error, request_route};
use super::*;
use crate::retention::RetentionPolicy;

#[test]
fn external_shutdown_stops_http_and_maintenance() {
    use std::io::{Read as _, Write as _};
    use std::time::Duration;

    let mut cfg = ServerConfig {
        port: 0,
        ..ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    let (mut router, port) = bind_router(cfg, Arc::clone(&node)).unwrap();
    let shutdown = router.shutdown_handle();
    let (finished, outcome) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || finished.send(router.serve_forever()).unwrap());
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    client
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    shutdown();
    outcome
        .recv_timeout(Duration::from_secs(8))
        .unwrap()
        .unwrap();
    worker.join().unwrap();
    assert!(node.store().maintenance_aborted());
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_worker_keeps_protected_wal_until_consumer_release() {
    let data_dir = rushdb_storage::TempPath::dir("http-retention");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    for index in 0..6 {
        node.scope()
            .import_json_document("Retention", &serde_json::json!({"index": index}))
            .unwrap();
    }
    // Retention's signal is the number of commits it retired (the
    // cursor that clamps WAL truncation); KeepNone wants all of them,
    // the consumer holds the floor at `protected`.
    let retired = || node.store().maintenance_counters().0;
    let protected = node.committed_version().saturating_sub(2);
    node.acknowledge_retention_consumer("test-protected", protected)
        .unwrap();
    let worker = spawn_gc_worker(
        &Arc::downgrade(&node),
        std::time::Duration::from_millis(1),
        512,
        // KeepNone is the soft target consumers hold back (a byte or
        // commit cap would be hard).
        RetentionPolicy::KeepNone,
        0,
        None,
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while retired() < protected - 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker did not retire the unprotected commits"
        );
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(retired(), protected - 1, "the consumer holds the floor");

    assert!(node.release_retention_consumer("test-protected"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while retired() < node.committed_version() - 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "retention did not resume after release"
        );
        tokio::task::yield_now().await;
    }
    worker.drain().await;
    drop(node);
    std::fs::remove_dir_all(data_dir).unwrap();
}

/// A long maintenance tick names the step that held the writer
///: every step of a tick is timed and exported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_maintenance_step_is_timed() {
    let data_dir = rushdb_storage::TempPath::dir("http-maintenance-steps");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    node.scope()
        .import_json_document("Doc", &serde_json::json!({"n": 1}))
        .unwrap();
    let worker = spawn_gc_worker(
        &Arc::downgrade(&node),
        std::time::Duration::from_millis(1),
        512,
        RetentionPolicy::KeepNone,
        0,
        None,
    );
    let steps = [
        "read_pins",
        "vector_segments",
        "housekeeping",
        "history_gc",
        "retention",
        "receipts",
        "vector_slots",
        "checkpoint",
    ];
    let observed = |step: &str| {
        let prefix = format!("rushdb_maintenance_step_seconds_count{{step=\"{step}\"}} ");
        node.metrics_render()
            .lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
            .and_then(|value| value.trim().parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while steps.iter().any(|step| observed(step) < 1.0) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "steps never observed: {:?}",
            steps
                .iter()
                .filter(|step| observed(step) < 1.0)
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    worker.drain().await;
    // SCALE-2: the import was materialized and the tick checkpointed,
    // each under its own writer holder.
    let rendered = node.metrics_render();
    for holder in ["materialize", "checkpoint"] {
        let prefix = format!("rushdb_writer_hold_seconds_count{{holder=\"{holder}\"}} ");
        let count = rendered
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .and_then(|value| value.trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        assert!(count >= 1.0, "no {holder} writer hold in:\n{rendered}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lagging_consumer_gets_resync_and_disk_stays_capped() {
    let data_dir = rushdb_storage::TempPath::dir("http-resync");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    // A consumer that stalls at the very beginning of history.
    node.acknowledge_retention_consumer("stalled-replica", 1)
        .unwrap();
    for index in 0..40 {
        node.scope()
            .import_json_document("Retention", &serde_json::json!({"index": index}))
            .unwrap();
    }
    // Keep 10 commits: a hard cap the stalled consumer cannot hold back.
    let worker = spawn_gc_worker(
        &Arc::downgrade(&node),
        std::time::Duration::from_millis(1),
        512,
        RetentionPolicy::Commits(10),
        0,
        None,
    );
    // Generous deadlines: the loops end as soon as the worker has done
    // its part, and a busy test runner can starve it for seconds.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let lost = node.retention_consumer_lost("stalled-replica");
        let retired = node.store().maintenance_counters().0;
        let cap_floor = node.committed_version() - 10;
        if lost && retired >= cap_floor - 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cap not enforced: lost={lost}, retired {retired} below {cap_floor}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    worker.drain().await;
    // The consumer no longer protects anything. Aborting the worker does
    // not stop a tick already running on a blocking thread, whose read
    // view may still be pinned for a moment: wait for that pin to drop
    // instead of sampling once.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while node.protected_retention_floor().is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "still protected: {:?}",
            node.protected_retention_floor()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    // Its stale acknowledgement is refused with the oldest retained LSN.
    let refused = node
        .acknowledge_retention_consumer("stalled-replica", 2)
        .unwrap_err();
    assert!(refused.oldest_available_lsn > 2);
    // Resyncing at the oldest retained LSN is accepted. A tick of the
    // aborted worker still running can retire one more commit after
    // the refusal; a consumer then resyncs at the LSN it is refused with
    // next, as a replica does.
    let mut oldest = refused.oldest_available_lsn;
    for attempt in 0.. {
        match node.acknowledge_retention_consumer("stalled-replica", oldest) {
            Ok(()) => break,
            Err(again) if attempt < 10 => {
                assert!(again.oldest_available_lsn > oldest, "refused at {oldest}");
                oldest = again.oldest_available_lsn;
            }
            Err(again) => panic!("never resynced: {again:?}"),
        }
    }
    drop(node);
    std::fs::remove_dir_all(data_dir).ok();
}

/// The default policy (2026-10-10, PostgreSQL rule): with no consumer and
/// no keep window, retention advances to the published commit (so every
/// closed WAL segment becomes reclaimable at the next checkpoint) even
/// though the 100K-commit hard cap would allow the history to stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_reader_the_default_policy_reclaims_the_wal() {
    let data_dir = rushdb_storage::TempPath::dir("http-keep-none");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    for index in 0..40 {
        node.scope()
            .import_json_document("Retention", &serde_json::json!({"index": index}))
            .unwrap();
    }
    let defaults = crate::retention::MaintenanceConfig::default();
    assert_eq!(defaults.keep_commits, 0);
    let worker = spawn_gc_worker(
        &Arc::downgrade(&node),
        std::time::Duration::from_millis(1),
        512,
        defaults.retention,
        defaults.keep_commits,
        None,
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let retired = node.store().maintenance_counters().0;
        if retired + 1 >= node.committed_version() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "history kept with no reader: retired {retired} of {}",
            node.committed_version()
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    worker.drain().await;
    drop(node);
    std::fs::remove_dir_all(data_dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_worker_zero_floor_protects_wal() {
    let data_dir = rushdb_storage::TempPath::dir("http-retention-zero");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    for index in 0..4 {
        node.scope()
            .import_json_document("Retention", &serde_json::json!({"index": index}))
            .unwrap();
    }
    node.acknowledge_retention_consumer("test-protected-zero", 0)
        .unwrap();
    let worker = spawn_gc_worker(
        &Arc::downgrade(&node),
        std::time::Duration::from_millis(1),
        512,
        // KeepNone is the soft target consumers hold back (a byte or
        // commit cap would be hard).
        RetentionPolicy::KeepNone,
        0,
        None,
    );
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(
        node.store().maintenance_counters().0,
        0,
        "a consumer at 0 holds every commit"
    );
    worker.drain().await;
    drop(node);
    std::fs::remove_dir_all(data_dir).unwrap();
}

#[test]
fn a_backup_is_written_inside_the_backups_folder_only() {
    let dir = rushdb_storage::TempPath::dir("backup-target");
    std::fs::create_dir_all(&dir).unwrap();
    let root = dir.join("backups").canonicalize().ok();
    assert!(root.is_none(), "created on first use");
    let named = backup_target(Some(&dir), "base-1").unwrap();
    let root = dir.join("backups").canonicalize().unwrap();
    assert_eq!(named, root.join("base-1"));
    let inside = root.join("base-2");
    assert_eq!(
        backup_target(Some(&dir), inside.to_str().unwrap()).unwrap(),
        inside
    );
    for out in [
        "/etc/rushdb",
        "../escape",
        "base/../../escape",
        "missing/base",
    ] {
        assert!(backup_target(Some(&dir), out).is_err(), "{out}");
    }
    assert!(backup_target(None, "base").is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bounded_response_rejects_oversized_and_accepts_small() {
    // A small value passes through as 200.
    let small = bounded_response(StatusCode::OK, br#"{"ok":true}"#.to_vec(), 64 * 1024 * 1024);
    assert_eq!(small.status(), StatusCode::OK);

    // A value larger than the output budget is rejected with 413 and an
    // explicit message (never a truncated 200). Use a tiny budget override
    // by constructing a large value against the real const is impractical,
    // so assert the guard is wired by checking the constant is enforced
    // through the same serialization path (unit-level: build a value whose
    // serialization exceeds the cap and confirm 413).
    // Construct a value larger than the budget cheaply.
    let big = serde_json::json!({
        "blob": "x".repeat(64 * 1024 * 1024 + 1),
    });
    let rejected = bounded_response(
        StatusCode::OK,
        big.to_string().into_bytes(),
        64 * 1024 * 1024,
    );
    assert_eq!(rejected.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn request_route_labels_operations_and_fails_closed() {
    // E4: one parse feeds auth (permission), observability (op kind)
    // and execution.
    let route =
        |body: &[u8]| request_route(crate::protocol_http::parse_envelope(body).ok().as_ref());
    let (permission, kind) = route(br#"{"protocolVersion":1,"operation":{"kind":"purgeTenant"}}"#);
    assert_eq!((permission, kind), ("write", "purgeTenant"));
    let (permission, kind) = route(
        br#"{"protocolVersion":1,"operation":{"kind":"describe","describe":{"kind":"buildInfo"}}}"#,
    );
    assert_eq!((permission, kind), ("read", "describe.buildInfo"));
    // Unparseable bodies fail closed on permission and are still
    // counted under an explicit label (never silently dropped).
    let (permission, kind) = route(b"not json");
    assert_eq!((permission, kind), ("write", "invalid"));
}

#[test]
fn watchdog_compaction_waits_for_quiescence() {
    let data_dir = rushdb_storage::TempPath::dir("http-watchdog");
    let mut cfg = crate::ServerConfig {
        data_dir: Some(data_dir.to_path_buf()),
        ..crate::ServerConfig::default()
    };
    let node = Node::bootstrap(&mut cfg).unwrap();
    node.scope()
        .create_record(
            "Doc",
            &serde_json::json!({ "n": 1 }),
            &[],
            &serde_json::json!({}),
        )
        .unwrap();
    let store = node.store();
    assert_eq!(
        watchdog_compact(&store, std::time::Duration::from_secs(600), None),
        Some(rushdb_storage::CompactOutcome::CommitsRecent),
        "commits just flowed: the watchdog must not rewrite the file"
    );
    assert!(matches!(
        watchdog_compact(&store, std::time::Duration::ZERO, None),
        Some(rushdb_storage::CompactOutcome::Compacted(_))
    ));
    drop(store);
    drop(node);
    let _ = std::fs::remove_dir_all(data_dir);
}

#[test]
fn read_lease_outlasts_transactions_and_request_timeouts() {
    let mut cfg = crate::ServerConfig::default();
    let node = Node::bootstrap(&mut cfg).unwrap();
    assert_eq!(node.read_lease_ms(), 65_000, "one-minute floor plus grace");
    let mut cfg = crate::ServerConfig {
        request_timeout_ms: 300_000,
        ..crate::ServerConfig::default()
    };
    cfg.transactions.max_age_seconds = 600;
    cfg.transactions.default_ttl_seconds = 600;
    let node = Node::bootstrap(&mut cfg).unwrap();
    assert_eq!(node.read_lease_ms(), 605_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declared_index_builds_without_waiting_for_a_tick() {
    let mut cfg = crate::ServerConfig::default();
    let node = Arc::new(Node::bootstrap(&mut cfg).unwrap());
    for n in 0..3_000 {
        node.scope()
            .create_record(
                "Doc",
                &serde_json::json!({ "n": n }),
                &[],
                &serde_json::json!({}),
            )
            .unwrap();
    }
    // The fallback tick is far away: once the startup pass (nothing
    // pending) is done, only the wake-up can start the build.
    let builder = spawn_background_jobs(
        &Arc::downgrade(&node),
        BackgroundJobs {
            index_builder: Some(std::time::Duration::from_secs(3_600)),
            ..BackgroundJobs::default()
        },
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    node.scope()
        .create_index(&rushdb_protocol::IndexDefinition {
            name: "by_n".into(),
            label: "Doc".into(),
            property: "n".into(),
            kind: "ordered".into(),
            consistency: None,
            dimensions: None,
            include: Vec::new(),
        })
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let view = node.store().read_view().unwrap();
        let state = node.scope().list_indexes_in_view(&view).unwrap()[0]["state"].clone();
        if state == "ready" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "index still {state}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    builder.drain().await;
}

#[test]
fn early_refusals_take_the_status_of_their_code() {
    use rushdb_protocol::{ErrorCode, ProtocolError};
    for (code, status) in [
        (ErrorCode::MissingScope, 403),
        (ErrorCode::ResourceExhausted, 429),
        (ErrorCode::Unavailable, 503),
        (ErrorCode::InvalidRequest, 400),
    ] {
        let response = coded_error(&ProtocolError::new(code, "x"));
        assert_eq!(response.status().as_u16(), status, "{code:?}");
    }
}
