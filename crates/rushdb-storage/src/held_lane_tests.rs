//! `Store::with_tenant_commits_held`: the tenant's other commits wait for
//! the holder, the holder's own commits pass, other tenants keep committing.

use super::*;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

fn tenant_batch(tenant: TenantId, commit_key: Uuid) -> CommitBatch {
    CommitBatch {
        command_version: rushdb_types::command::COMMAND_VERSION,
        tenant,
        transaction_id: "held-lane-test".into(),
        commit_key,
        start_index: 0,
        isolation: rushdb_types::command::IsolationMode::ReadCommitted,
        preconditions: vec![],
        mutations: vec![],
    }
}

fn store() -> Arc<Store> {
    store_waiting(resources::StorageResources::default().held_commits_wait_ms)
}

fn store_waiting(held_commits_wait_ms: u64) -> Arc<Store> {
    let store = Arc::new(
        Store::new_with_resources(resources::StorageResources {
            held_commits_wait_ms,
            ..resources::StorageResources::default()
        })
        .unwrap(),
    );
    store.set_expander(Arc::new(Box::new(|ci, batch, txn| {
        txn.put(format!("{:?}/{ci}", batch.tenant).into_bytes(), vec![1]);
        Ok(())
    })));
    store
}

fn try_commit(store: &Store, tenant: TenantId) -> Result<CommitOutcome<()>, StorageError> {
    let key = Uuid::new_v4();
    store.commit_for_tenant(&tenant, key, |_, _| Ok((tenant_batch(tenant, key), ())))
}

fn commit(store: &Store, tenant: TenantId) -> u64 {
    match try_commit(store, tenant).unwrap() {
        CommitOutcome::Committed { commit_index, .. } => commit_index,
        CommitOutcome::Conflicted(reason) => panic!("{reason}"),
    }
}

#[test]
fn a_held_tenant_commits_only_through_its_holder() {
    let store = store();
    let held = TenantId::from_ordinal(7);
    let other = TenantId::from_ordinal(8);
    let blocked_done = Arc::new(AtomicBool::new(false));
    let waiter = store
        .with_tenant_commits_held(&held, || {
            let waiter = {
                let (store, done) = (Arc::clone(&store), Arc::clone(&blocked_done));
                std::thread::spawn(move || {
                    let ci = commit(&store, held);
                    done.store(true, Ordering::SeqCst);
                    ci
                })
            };
            // The holder's own commit passes (no self-deadlock), and so does
            // another tenant's.
            let own = commit(&store, held);
            let others = commit(&store, other);
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                !blocked_done.load(Ordering::SeqCst),
                "another writer of the held tenant waits for the holder"
            );
            assert!(own > 0 && others > own);
            waiter
        })
        .unwrap();
    let after = waiter.join().unwrap();
    assert!(blocked_done.load(Ordering::SeqCst));
    assert_eq!(
        after,
        store.committed_version(),
        "it committed after the hold"
    );
    // The lane is released: the thread commits as usual again.
    commit(&store, held);
}

#[test]
fn a_writer_waits_for_a_hold_at_most_the_configured_time() {
    let store = store_waiting(100);
    let held = TenantId::from_ordinal(7);
    let (refused, waited) = store
        .with_tenant_commits_held(&held, || {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let result = try_commit(&store, held);
                (result, started.elapsed())
            })
            .join()
            .unwrap()
        })
        .unwrap();
    let error = refused.expect_err("the writer gives up while the hold lasts");
    assert!(
        matches!(&error, StorageError::ResourceExhausted(message)
            if message.contains("held-commits-wait-ms") && message.contains("retry")),
        "{error}"
    );
    assert!(waited >= Duration::from_millis(100), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    // Nothing of the refused commit was written; the tenant commits again.
    let before = store.committed_version();
    assert_eq!(commit(&store, held), before + 1);
}
