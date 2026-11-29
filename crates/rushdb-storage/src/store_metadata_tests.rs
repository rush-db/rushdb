//! An aborted outcome and a receipt sweep are commits of their own: they
//! take the next commit index, reach the WAL, survive a restart and
//! replicate, so a follower stays aligned with its leader.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use rushdb_types::command::{CommitBatch, IsolationMode, Mutation, COMMAND_VERSION};
use rushdb_types::ids::TenantId;
use uuid::Uuid;

use crate::{resources, CommitOutcome, OutcomeKind, StorageError, Store};

const WINDOW_SECONDS: u64 = 60;

fn dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rushdb-store-meta-{name}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A durable store in `dir` with a 60 s window and the receipt clock `now`.
fn open(dir: &std::path::Path, now: &Arc<AtomicU64>) -> Store {
    let store = Store::open_with_resources(
        &dir.join("rushdb.redb"),
        resources::StorageResources {
            idempotency_window_seconds: WINDOW_SECONDS,
            ..Default::default()
        },
    )
    .unwrap();
    store.set_expander(Arc::new(Box::new(|_, batch, txn| {
        txn.put(format!("u/{}", batch.transaction_id).into_bytes(), vec![1]);
        Ok(())
    })));
    let clock = Arc::clone(now);
    store.set_receipt_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    store
}

fn batch(commit_key: Uuid, body: &str, mutations: Vec<Mutation>) -> CommitBatch {
    CommitBatch {
        command_version: COMMAND_VERSION,
        tenant: TenantId::single(),
        transaction_id: body.to_owned(),
        commit_key,
        start_index: 0,
        isolation: IsolationMode::ReadCommitted,
        preconditions: vec![],
        mutations,
    }
}

fn commit(store: &Store, commit_key: Uuid, body: &str) -> CommitOutcome<String> {
    store
        .commit(commit_key, |_, _| {
            Ok((batch(commit_key, body, vec![]), body.to_owned()))
        })
        .unwrap()
}

fn abort(store: &Store, commit_key: Uuid) -> CommitOutcome<String> {
    store
        .commit(commit_key, |_, _| {
            Err::<(CommitBatch, String), _>("no".into())
        })
        .unwrap()
}

/// Apply the leader's log records the follower has not seen yet, as the
/// follower loop does, asserting each lands at the leader's LSN.
fn ship(leader: &Store, follower: &Store) {
    for (lsn, command) in leader
        .try_log_commands_from(follower.committed_version() + 1)
        .unwrap()
    {
        let batch = rushdb_types::command_codec::decode(&command).unwrap();
        assert_eq!(
            follower.apply_replicated_batch(&batch).unwrap(),
            lsn,
            "the follower's commit index is the leader's LSN"
        );
    }
}

fn aborted(store: &Store, commit_key: Uuid) -> bool {
    matches!(
        store.try_outcome_for(commit_key).unwrap(),
        Some(OutcomeKind::Aborted)
    )
}

#[test]
fn an_aborted_outcome_is_its_own_commit_and_survives_a_restart() {
    let dir = dir("abort");
    let now = Arc::new(AtomicU64::new(1_000_000));
    let key = Uuid::now_v7();
    {
        let store = open(&dir, &now);
        assert!(matches!(
            commit(&store, Uuid::now_v7(), "a"),
            CommitOutcome::Committed {
                commit_index: 1,
                ..
            }
        ));
        assert!(matches!(abort(&store, key), CommitOutcome::Conflicted(_)));
        // The outcome took index 2; the next data commit gets 3.
        assert_eq!(store.committed_version(), 2);
        assert!(matches!(
            commit(&store, Uuid::now_v7(), "b"),
            CommitOutcome::Committed {
                commit_index: 3,
                ..
            }
        ));
        // Recording it again (a second abort under the key) adds nothing.
        store.record_aborted_outcome(key).unwrap();
        assert_eq!(store.committed_version(), 3);
        // Dropped without waiting for materialization: the WAL has it.
    }
    let store = open(&dir, &now);
    assert_eq!(store.committed_version(), 3);
    assert!(aborted(&store, key));
    assert!(matches!(
        commit(&store, key, "retry"),
        CommitOutcome::Conflicted(_)
    ));
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_follower_applying_the_log_stays_aligned_across_aborts_and_sweeps() {
    let (leader_dir, follower_dir) = (dir("leader"), dir("follower"));
    let now = Arc::new(AtomicU64::new(1_000_000));
    let leader = open(&leader_dir, &now);
    let follower = open(&follower_dir, &now);
    let kept = Uuid::now_v7();
    let rejected = Uuid::now_v7();
    for index in 0..4 {
        commit(&leader, Uuid::now_v7(), &format!("old-{index}"));
    }
    abort(&leader, rejected);
    ship(&leader, &follower);
    now.fetch_add(WINDOW_SECONDS * 1000 + 1, Ordering::SeqCst);
    commit(&leader, kept, "kept");
    ship(&leader, &follower);
    // Four expired commits and the expired abort go, in one commit.
    assert_eq!(leader.sweep_receipts(100).unwrap(), 5);
    let leader_version = leader.committed_version();
    assert_eq!(leader_version, 4 + 1 + 1 + 1);
    ship(&leader, &follower);
    assert_eq!(follower.committed_version(), leader_version);
    // The follower holds the same receipts: the kept commit's, and none of
    // the swept ones, the abort included.
    for store in [&leader, &follower] {
        store.wait_materialized().unwrap();
        assert_eq!(store.storage_stats().unwrap().receipt_keys, 2);
        assert!(!aborted(store, rejected));
        assert!(matches!(
            store.try_outcome_for(kept).unwrap(),
            Some(OutcomeKind::Committed(6))
        ));
    }
    drop((leader, follower));
    std::fs::remove_dir_all(leader_dir).unwrap();
    std::fs::remove_dir_all(follower_dir).unwrap();
}

#[test]
fn a_replicated_abort_is_on_record_on_the_follower() {
    let (leader_dir, follower_dir) = (dir("leader-abort"), dir("follower-abort"));
    let now = Arc::new(AtomicU64::new(1_000_000));
    let leader = open(&leader_dir, &now);
    let follower = open(&follower_dir, &now);
    let key = Uuid::now_v7();
    abort(&leader, key);
    ship(&leader, &follower);
    assert_eq!(follower.committed_version(), 1);
    assert!(aborted(&follower, key));
    // A failover: the former follower refuses the key as the leader did.
    assert!(matches!(
        commit(&follower, key, "retry"),
        CommitOutcome::Conflicted(_)
    ));
    drop((leader, follower));
    std::fs::remove_dir_all(leader_dir).unwrap();
    std::fs::remove_dir_all(follower_dir).unwrap();
}

#[test]
fn store_metadata_comes_only_from_the_store_and_only_in_format_2() {
    let dir = dir("refused");
    let now = Arc::new(AtomicU64::new(1_000_000));
    let store = open(&dir, &now);
    let record = Mutation::RecordAbortedOutcome {
        commit_key: Uuid::now_v7(),
        created_ms: 1,
    };
    let key = Uuid::now_v7();
    let planned = store.commit(key, |_, _| {
        Ok((batch(key, "x", vec![record.clone()]), String::new()))
    });
    assert!(matches!(planned, Err(StorageError::Builder(_))));
    let mut old = batch(Uuid::nil(), "", vec![record]);
    old.command_version = 1;
    assert!(matches!(
        store.apply_replicated_batch(&old),
        Err(StorageError::UnsupportedCommandVersion(1))
    ));
    assert_eq!(store.committed_version(), 0);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_receipt_sweep_reaches_every_shard() {
    let dir = dir("shards");
    let now = Arc::new(AtomicU64::new(1_000_000));
    let store = Store::open_with_resources(
        &dir.join("rushdb.redb"),
        resources::StorageResources {
            idempotency_window_seconds: WINDOW_SECONDS,
            shard_count: 2,
            experimental_multi_shard: true,
            ..Default::default()
        },
    )
    .unwrap();
    store.set_expander(Arc::new(Box::new(|_, batch, txn| {
        txn.put(format!("u/{}", batch.transaction_id).into_bytes(), vec![1]);
        Ok(())
    })));
    let clock = Arc::clone(&now);
    store.set_receipt_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    // Two tenants on different shards, three commits each, and an abort.
    let tenants: Vec<TenantId> =
        (1..64)
            .map(TenantId::from_ordinal)
            .fold(Vec::new(), |mut picked, tenant| {
                let shard = resources::physical_shard_for(Some(&tenant), 2);
                if !picked
                    .iter()
                    .any(|other| resources::physical_shard_for(Some(other), 2) == shard)
                {
                    picked.push(tenant);
                }
                picked
            });
    assert_eq!(tenants.len(), 2);
    for (index, tenant) in tenants.iter().enumerate() {
        for n in 0..3 {
            let key = Uuid::now_v7();
            let body = format!("t{index}-{n}");
            let mut planned = batch(key, &body, vec![]);
            planned.tenant = *tenant;
            store
                .commit_for_tenant(tenant, key, move |_, _| Ok((planned, body)))
                .unwrap();
        }
    }
    abort(&store, Uuid::now_v7());
    let rows = |store: &Store| {
        store.wait_materialized().unwrap();
        store.storage_stats().unwrap().receipt_keys
    };
    assert_eq!(rows(&store), 2 * 7);
    now.fetch_add(WINDOW_SECONDS * 1000 + 1, Ordering::SeqCst);
    assert_eq!(store.sweep_receipts(100).unwrap(), 7);
    assert_eq!(rows(&store), 0, "every shard's receipts are gone");
    assert_eq!(store.sweep_receipts(100).unwrap(), 0);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_followers_store_refuses_local_commits_and_applies_its_leaders() {
    let (leader_dir, follower_dir) = (dir("fence-leader"), dir("fence-follower"));
    let now = Arc::new(AtomicU64::new(1_000_000));
    let leader = open(&leader_dir, &now);
    let follower = open(&follower_dir, &now);
    follower.set_following(true);
    commit(&leader, Uuid::now_v7(), "a");
    abort(&leader, Uuid::now_v7());
    let key = Uuid::now_v7();
    assert!(matches!(
        follower.commit(key, |_, _| Ok((batch(key, "local", vec![]), String::new()))),
        Err(StorageError::Following)
    ));
    assert!(matches!(
        follower.record_aborted_outcome(Uuid::now_v7()),
        Err(StorageError::Following)
    ));
    assert_eq!(follower.committed_version(), 0);
    ship(&leader, &follower);
    assert_eq!(follower.committed_version(), 2);
    // Promoted: local commits again.
    follower.set_following(false);
    assert!(matches!(
        commit(&follower, Uuid::now_v7(), "b"),
        CommitOutcome::Committed {
            commit_index: 3,
            ..
        }
    ));
    drop((leader, follower));
    std::fs::remove_dir_all(leader_dir).unwrap();
    std::fs::remove_dir_all(follower_dir).unwrap();
}
