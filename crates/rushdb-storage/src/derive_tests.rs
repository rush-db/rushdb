//! Apply-time derivation at the storage layer, with a test deriver
//! that keeps one counter row per base key prefix.

use super::*;
use rushdb_types::command::Mutation;

const COUNT_PREFIX: &[u8] = b"count/";

/// Counts live `base/<group>/…` keys per group in `count/<group>`: a
/// read-before-write derivation, like presence and dictionary refcounts.
struct CountingDeriver;

fn group_of(key: &[u8]) -> Option<&[u8]> {
    let rest = key.strip_prefix(b"base/")?;
    let end = rest.iter().position(|byte| *byte == b'/')?;
    Some(&rest[..end])
}

impl Deriver for CountingDeriver {
    fn derive(
        &self,
        _ci: u64,
        ops: &[Op],
        before: &dyn DeriveRead,
    ) -> Result<Vec<Op>, StorageError> {
        let mut seen: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut deltas: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
        for op in ops {
            let (key, live) = match op {
                Op::Put(key, _) | Op::Set(key, _) => (key, true),
                Op::Del(key) | Op::Purge(key) => (key, false),
            };
            let Some(group) = group_of(key) else {
                continue;
            };
            let existed = match seen.get(key) {
                Some(state) => state.is_some(),
                None => before.get(key)?.is_some(),
            };
            seen.insert(key.clone(), live.then(Vec::new));
            let delta = i64::from(live) - i64::from(existed);
            if delta != 0 {
                let mut counter = COUNT_PREFIX.to_vec();
                counter.extend_from_slice(group);
                *deltas.entry(counter).or_default() += delta;
            }
        }
        let mut out = Vec::new();
        for (counter, delta) in deltas {
            let current = before.get(&counter)?.map_or(0, |raw| {
                i64::from_be_bytes(raw.as_slice().try_into().unwrap_or([0; 8]))
            });
            out.push(Op::Put(counter, (current + delta).to_be_bytes().to_vec()));
        }
        Ok(out)
    }

    fn is_derived_key(&self, key: &[u8]) -> bool {
        key.starts_with(COUNT_PREFIX)
    }

    fn prefix_reaches_derived(&self, prefix: &[u8]) -> bool {
        COUNT_PREFIX.starts_with(prefix) || prefix.starts_with(COUNT_PREFIX)
    }
}

fn put_expander() -> Arc<ExpandFn> {
    Arc::new(Box::new(|_ci, batch, txn| {
        for mutation in &batch.mutations {
            match mutation {
                Mutation::PutRawKey { key, value } => txn.put(key.clone(), value.clone()),
                Mutation::DeleteRawKey { key } => txn.del(key.clone()),
                _ => {}
            }
        }
        Ok(())
    }))
}

fn raw_batch(commit_key: Uuid, puts: &[Vec<u8>], deletes: &[Vec<u8>]) -> CommitBatch {
    let mut mutations: Vec<Mutation> = puts
        .iter()
        .map(|key| Mutation::PutRawKey {
            key: key.clone(),
            value: vec![1],
        })
        .collect();
    mutations.extend(
        deletes
            .iter()
            .map(|key| Mutation::DeleteRawKey { key: key.clone() }),
    );
    CommitBatch {
        command_version: rushdb_types::command::COMMAND_VERSION,
        tenant: TenantId::from_ordinal(1),
        transaction_id: format!("derive-{commit_key}"),
        commit_key,
        start_index: 0,
        isolation: rushdb_types::command::IsolationMode::Snapshot,
        preconditions: vec![],
        mutations,
    }
}

fn commit(store: &Store, puts: &[Vec<u8>], deletes: &[Vec<u8>]) -> u64 {
    let commit_key = Uuid::new_v4();
    let batch = raw_batch(commit_key, puts, deletes);
    match store
        .commit(commit_key, |_, _| Ok((batch.clone(), ())))
        .expect("commit")
    {
        CommitOutcome::Committed { commit_index, .. } => commit_index,
        CommitOutcome::Conflicted(reason) => panic!("unexpected conflict: {reason}"),
    }
}

fn count(view: &ReadView, group: &str) -> i64 {
    let mut key = COUNT_PREFIX.to_vec();
    key.extend_from_slice(group.as_bytes());
    view.get(&key).unwrap().map_or(0, |raw| {
        i64::from_be_bytes(raw.as_slice().try_into().unwrap())
    })
}

fn base_key(group: &str, id: usize) -> Vec<u8> {
    format!("base/{group}/{id:06}").into_bytes()
}

fn durable_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rushdb-derive-{label}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn durable_store(dir: &std::path::Path) -> Store {
    let store = Store::open_with_deriver(
        &dir.join("rushdb.redb"),
        resources::StorageResources::default(),
        Some(Arc::new(CountingDeriver)),
    )
    .unwrap();
    store.set_expander(put_expander());
    store
}

#[test]
fn derived_ops_publish_atomically_with_base_at_the_same_ci() {
    let store = Store::new_in_memory();
    store.set_expander(put_expander());
    store.set_deriver(Arc::new(CountingDeriver));
    commit(
        &store,
        &[base_key("a", 1), base_key("a", 2), base_key("b", 1)],
        &[],
    );
    let after_first = store.read_view().unwrap();
    commit(&store, &[base_key("a", 3)], &[base_key("a", 1)]);
    let after_second = store.read_view().unwrap();
    assert_eq!((count(&after_first, "a"), count(&after_first, "b")), (2, 1));
    // Derived rows advance with their base at the same commit index, and a
    // view pinned before the second commit keeps the earlier counts.
    assert_eq!(
        (count(&after_second, "a"), count(&after_second, "b")),
        (2, 1)
    );
    commit(&store, &[], &[base_key("a", 2), base_key("a", 3)]);
    assert_eq!(count(&store.read_view().unwrap(), "a"), 0);
    assert_eq!(count(&after_first, "a"), 2, "pinned view is snapshot-exact");
}

#[test]
fn derived_counters_stay_exact_under_concurrent_grouped_commits() {
    let config = resources::StorageResources {
        max_group_delay_ms: 5,
        ..Default::default()
    };
    let store = Arc::new(Store::new_with_resources(config).unwrap());
    store.set_expander(put_expander());
    store.set_deriver(Arc::new(CountingDeriver));
    let threads = 16usize;
    let per_thread = 40usize;
    let handles: Vec<_> = (0..threads)
        .map(|thread| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                for i in 0..per_thread {
                    commit(&store, &[base_key("hot", thread * per_thread + i)], &[]);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(
        count(&store.read_view().unwrap(), "hot"),
        i64::try_from(threads * per_thread).unwrap()
    );
}

#[test]
fn wal_contains_base_ops_only_and_replay_rederives_identical_state() {
    let dir = durable_dir("replay");
    let mut expected = Vec::new();
    {
        let store = durable_store(&dir);
        for round in 0..20 {
            commit(&store, &[base_key("g", round), base_key("h", round)], &[]);
            if round % 3 == 0 {
                commit(&store, &[], &[base_key("h", round)]);
            }
        }
        let view = store.read_view().unwrap();
        expected.push(count(&view, "g"));
        expected.push(count(&view, "h"));
        let log = store.log.lock().unwrap();
        let records = log.as_ref().unwrap().read_from(1).unwrap();
        let mut assembler = wal::ChainAssembler::default();
        for (_, raw) in records {
            let wal::ChainFeed::Complete(header, body) = assembler.feed(&raw, 0).unwrap() else {
                continue;
            };
            let (_, ops, _) = wal::decode_logical_body(header, &body).unwrap();
            assert!(
                ops.iter().all(|op| !match op {
                    Op::Put(key, _) | Op::Set(key, _) | Op::Del(key) | Op::Purge(key) =>
                        key.starts_with(COUNT_PREFIX),
                }),
                "derived rows must never be logged"
            );
        }
    }
    // Recover from the WAL alone: a fresh materialization next to the same
    // log replays every commit and re-derives the counters.
    let replay_dir = durable_dir("replay-copy");
    let wal_from = dir.join("rushdb.redb.wal");
    let wal_to = replay_dir.join("rushdb.redb.wal");
    std::fs::create_dir_all(&wal_to).unwrap();
    for entry in std::fs::read_dir(&wal_from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), wal_to.join(entry.file_name())).unwrap();
    }
    let recovered = durable_store(&replay_dir);
    let view = recovered.read_view().unwrap();
    assert_eq!(vec![count(&view, "g"), count(&view, "h")], expected);
    drop(view);
    drop(recovered);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&replay_dir);
}

#[test]
fn replay_without_a_deriver_fences_the_store_once_one_is_installed() {
    let dir = durable_dir("underived");
    {
        let store = durable_store(&dir);
        for round in 0..5 {
            commit(&store, &[base_key("g", round)], &[]);
        }
    }
    // Recover a copy from the WAL alone without a deriver: base rows are
    // applied but their derived rows are missing.
    let replay_dir = durable_dir("underived-copy");
    let wal_from = dir.join("rushdb.redb.wal");
    let wal_to = replay_dir.join("rushdb.redb.wal");
    std::fs::create_dir_all(&wal_to).unwrap();
    for entry in std::fs::read_dir(&wal_from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), wal_to.join(entry.file_name())).unwrap();
    }
    let store = Store::open_with_deriver(
        &replay_dir.join("rushdb.redb"),
        resources::StorageResources::default(),
        None,
    )
    .unwrap();
    store.health.check().unwrap();
    // Installing the deriver afterwards cannot repair the missing rows, so
    // the store refuses to serve until reopened with the deriver.
    store.set_deriver(Arc::new(CountingDeriver));
    assert!(store.health.check().is_err());
    drop(store);
    let recovered = durable_store(&replay_dir);
    assert_eq!(count(&recovered.read_view().unwrap(), "g"), 0);
    drop(recovered);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&replay_dir);
}

#[test]
fn a_derivation_ahead_is_stale_once_a_later_commit_writes_what_it_read() {
    // W3's check, against the conflict window: what a commit derived ahead
    // at a snapshot stays exact only while nothing published since (base
    // or derived rows) and no earlier member of its group wrote a key or
    // range it read.
    use crate::derive::ahead::Derived;
    let store = Store::new_in_memory();
    store.set_expander(put_expander());
    store.set_deriver(Arc::new(CountingDeriver));
    commit(&store, &[base_key("a", 1)], &[]);
    let snapshot = store.committed_version();
    let read = |points: &[Vec<u8>], prefixes: &[&[u8]]| {
        let mut reads = DependencySet::default();
        for key in points {
            reads.record(key.clone(), key.clone());
        }
        for prefix in prefixes {
            reads.record_prefix(prefix);
        }
        Derived::of_reads(snapshot, reads)
    };
    let none = std::iter::empty;
    assert!(store.unchanged(&read(&[base_key("a", 2)], &[]), none()));
    commit(&store, &[base_key("a", 2)], &[]);
    assert!(!store.unchanged(&read(&[base_key("a", 2)], &[]), none()));
    assert!(
        !store.unchanged(&read(&[], &[b"base/a/"]), none()),
        "a range read meets a key written inside it"
    );
    assert!(
        !store.unchanged(&read(&[b"count/a".to_vec()], &[]), none()),
        "derived rows written since count too"
    );
    assert!(store.unchanged(&read(&[base_key("b", 1)], &[b"base/c/"]), none()));
    let earlier = base_key("b", 1);
    assert!(
        !store.unchanged(
            &read(&[base_key("b", 1)], &[]),
            std::iter::once(earlier.as_slice())
        ),
        "an earlier member of the group wrote it"
    );
    let ahead_of_publication =
        Derived::of_reads(store.committed_version() + 1, DependencySet::default());
    assert!(!store.unchanged(&ahead_of_publication, none()));
}

#[test]
fn a_derivation_ahead_whose_range_the_window_evicted_is_stale() {
    let store = Store::new_in_memory();
    store.set_expander(put_expander());
    store.set_deriver(Arc::new(CountingDeriver));
    commit(&store, &[base_key("a", 1)], &[]);
    let snapshot = store.committed_version();
    commit(&store, &[base_key("a", 2)], &[]);
    store.conflicts.lock().unwrap().forget(snapshot + 1);
    let derived = crate::derive::ahead::Derived::of_reads(snapshot, DependencySet::default());
    assert!(
        !store.unchanged(&derived, std::iter::empty()),
        "nothing to check against means the publisher derives"
    );
}

/// Per group of `base/<group>/<id>` keys: a counter (`count/<group>`), a
/// presence row while the group has a key (`presence/<group>`), and a
/// refcount per distinct value (`dict/<group>/<value>`), each row dropped
/// when it reaches zero: the shapes of the engine's derived families.
/// Count, dictionary and presence families per tenant and group, keyed
/// tenant first (`t1/base/a/000001` derives `t1/count/a`, `t1/dict/a/v1`
/// and `t1/presence/a`), so each tenant is a derive scope.
struct FamiliesDeriver;

const FAMILIES: [&[u8]; 3] = [b"count/", b"dict/", b"presence/"];

/// The tenant prefix of a families key (`t1/`).
fn family_scope(key: &[u8]) -> Option<&[u8]> {
    if key.first() != Some(&b't') {
        return None;
    }
    let slash = key.iter().position(|byte| *byte == b'/')?;
    Some(&key[..=slash])
}

/// The scope and group of a base key.
fn family_group(key: &[u8]) -> Option<(&[u8], &[u8])> {
    let scope = family_scope(key)?;
    let rest = key[scope.len()..].strip_prefix(b"base/")?;
    let end = rest.iter().position(|byte| *byte == b'/')?;
    Some((scope, &rest[..end]))
}

fn family_rows(key: &[u8], value: Option<&[u8]>) -> Vec<Vec<u8>> {
    let Some((scope, group)) = family_group(key) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(value) = value {
        rows.push([scope, b"count/", group].concat());
        rows.push([scope, b"dict/", group, b"/", value].concat());
    }
    rows
}

impl Deriver for FamiliesDeriver {
    fn derive(
        &self,
        _ci: u64,
        ops: &[Op],
        before: &dyn DeriveRead,
    ) -> Result<Vec<Op>, StorageError> {
        let mut seen: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut deltas: BTreeMap<Vec<u8>, i64> = BTreeMap::new();
        for op in ops {
            let (key, value) = match op {
                Op::Put(key, value) | Op::Set(key, value) => (key, Some(value.clone())),
                Op::Del(key) | Op::Purge(key) => (key, None),
            };
            if family_group(key).is_none() {
                continue;
            }
            let old = match seen.get(key) {
                Some(state) => state.clone(),
                None => before.get(key)?,
            };
            for row in family_rows(key, old.as_deref()) {
                *deltas.entry(row).or_default() -= 1;
            }
            for row in family_rows(key, value.as_deref()) {
                *deltas.entry(row).or_default() += 1;
            }
            seen.insert(key.clone(), value);
        }
        let read = |row: &[u8]| -> Result<i64, StorageError> {
            Ok(before.get(row)?.map_or(0, |raw| {
                i64::from_be_bytes(raw.as_slice().try_into().unwrap_or([0; 8]))
            }))
        };
        let mut out = Vec::new();
        for (row, delta) in deltas.into_iter().filter(|(_, delta)| *delta != 0) {
            let now = read(&row)? + delta;
            let scope = family_scope(&row).unwrap_or_default();
            if let Some(group) = row[scope.len()..].strip_prefix(b"count/") {
                let presence = [scope, b"presence/", group].concat();
                out.push(if now > 0 {
                    Op::Put(presence, vec![1])
                } else {
                    Op::Del(presence)
                });
            }
            out.push(if now > 0 {
                Op::Put(row, now.to_be_bytes().to_vec())
            } else {
                Op::Del(row)
            });
        }
        Ok(out)
    }

    fn is_derived_key(&self, key: &[u8]) -> bool {
        family_scope(key).is_some_and(|scope| {
            FAMILIES
                .iter()
                .any(|family| key[scope.len()..].starts_with(family))
        })
    }

    fn prefix_reaches_derived(&self, prefix: &[u8]) -> bool {
        match family_scope(prefix) {
            Some(scope) => {
                let rest = &prefix[scope.len()..];
                FAMILIES
                    .iter()
                    .any(|family| family.starts_with(rest) || rest.starts_with(family))
            }
            None => prefix.is_empty() || prefix[0] == b't',
        }
    }

    fn derive_scope<'k>(&self, key: &'k [u8]) -> Option<&'k [u8]> {
        family_scope(key)
    }
}

fn valued_batch(commit_key: Uuid, tenant: TenantId, ops: &[(Vec<u8>, Option<u8>)]) -> CommitBatch {
    CommitBatch {
        command_version: rushdb_types::command::COMMAND_VERSION,
        tenant,
        transaction_id: format!("families-{commit_key}"),
        commit_key,
        start_index: 0,
        isolation: rushdb_types::command::IsolationMode::Snapshot,
        preconditions: vec![],
        mutations: ops
            .iter()
            .map(|(key, value)| match value {
                Some(value) => Mutation::PutRawKey {
                    key: key.clone(),
                    value: vec![b'v', b'0' + value],
                },
                None => Mutation::DeleteRawKey { key: key.clone() },
            })
            .collect(),
    }
}

/// Every derived key the families workload can write.
fn family_keys(groups: &[(&str, &str)]) -> Vec<Vec<u8>> {
    let mut keys = Vec::new();
    for (tenant, group) in groups {
        keys.push(format!("{tenant}/count/{group}").into_bytes());
        keys.push(format!("{tenant}/presence/{group}").into_bytes());
        for value in 0..4u8 {
            keys.push(format!("{tenant}/dict/{group}/v{value}").into_bytes());
        }
    }
    keys
}

fn family_key(tenant: &str, group: &str, id: usize) -> Vec<u8> {
    format!("{tenant}/base/{group}/{id:06}").into_bytes()
}

/// One random commit of the families workload: mostly one tenant's group,
/// sometimes two tenants at once (several derive scopes in one commit) or
/// only store-wide keys (none).
fn family_writes(
    groups: &[(&str, &str)],
    next: &mut impl FnMut(u64) -> u64,
) -> (TenantId, Vec<(Vec<u8>, Option<u8>)>) {
    let write = |key: Vec<u8>, next: &mut dyn FnMut(u64) -> u64| {
        let value = (next(4) > 0).then(|| u8::try_from(next(4)).unwrap());
        (key, value)
    };
    let kind = next(10);
    if kind == 0 {
        let key = format!("sys/receipt/{:06}", next(5)).into_bytes();
        return (TenantId::from_ordinal(0), vec![write(key, next)]);
    }
    let group = usize::try_from(next(4)).unwrap();
    let (tenant, name) = groups[group];
    let mut writes: Vec<_> = (0..=next(6))
        .map(|_| {
            let id = usize::try_from(next(5)).unwrap();
            write(family_key(tenant, name, id), next)
        })
        .collect();
    if kind == 1 {
        let (other, other_name) = groups[(group + 2) % groups.len()];
        let id = usize::try_from(next(5)).unwrap();
        writes.push(write(family_key(other, other_name, id), next));
    }
    let ordinal = tenant[1..].parse().unwrap();
    (TenantId::from_ordinal(ordinal), writes)
}

/// The in-flight overlay keeps each commit's derived rows on its layer and
/// reuses them across commands and bases, deriving for a read under one
/// tenant only the commits writing under that tenant. Under random commits
/// of several tenants (new and repeated values, retypes, deletes, keys
/// reappearing, commits writing two tenants or only store-wide keys) every
/// derived read through a fresh layered overlay must equal both the
/// derivation of all staged writes at once and the published state, for
/// point reads and for ranges inside one tenant and across tenants and
/// base prefixes, with the layers shared between overlays at different
/// bases.
#[test]
fn layered_overlay_derives_each_commit_once_and_matches_the_published_state() {
    let dir = durable_dir("families");
    let store = Store::open_with_deriver(
        &dir.join("rushdb.redb"),
        resources::StorageResources::default(),
        Some(Arc::new(FamiliesDeriver)),
    )
    .unwrap();
    store.set_expander(put_expander());
    store.set_receipt_clock(Arc::new(|| 1_000));
    let groups = [("t1", "a"), ("t1", "b"), ("t2", "a"), ("t3", "a")];
    let derived_keys = family_keys(&groups);

    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = |bound: u64| xorshift_u64(&mut state) % bound;
    let first = commit(&store, &[family_key("t1", "a", 0)], &[]);
    let mut layers: Vec<Arc<overlay_view::CommitLayer>> = Vec::new();
    for step in 0..160 {
        let (tenant, writes) = family_writes(&groups, &mut next);
        let commit_key = Uuid::new_v4();
        let batch = valued_batch(commit_key, tenant, &writes);
        let ci = match store
            .commit(commit_key, |_, _| Ok((batch.clone(), ())))
            .expect("commit")
        {
            CommitOutcome::Committed { commit_index, .. } => commit_index,
            CommitOutcome::Conflicted(reason) => panic!("unexpected conflict: {reason}"),
        };
        let at_base = |base: u64| Arc::new(store.read_at(base).expect("base view"));
        let ops = store
            .expand_against_overlay(
                ci,
                &batch,
                &(),
                Arc::new(OverlayView::with_layers(at_base(first), layers.clone())),
            )
            .expect("layered expansion");
        layers.push(Arc::new(overlay_view::CommitLayer::new(ci, Arc::new(ops))));

        let published = store.read_at(ci).expect("published view");
        let picked = first + next(ci - first + 1);
        for base in [first, picked, ci - 1, ci] {
            // With the layers the base includes (a trim that raced the
            // publisher) and without them.
            for trimmed in [false, true] {
                let kept: Vec<_> = layers
                    .iter()
                    .filter(|layer| !trimmed || layer.ci() > base)
                    .cloned()
                    .collect();
                let layered = OverlayView::with_layers(at_base(base), kept.clone());
                let at_once = OverlayView::with_buffer(at_base(base), staged_of(&kept));
                let context = format!("step {step}, ci {ci}, base {base}, trimmed {trimmed}");
                assert_same_derived_reads(&layered, &at_once, &published, &derived_keys, &context);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every staged write of `layers`, newest winning, as one buffer.
fn staged_of(layers: &[Arc<overlay_view::CommitLayer>]) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
    let mut staged = BTreeMap::new();
    for layer in layers {
        for op in layer.ops().iter() {
            match op {
                Op::Put(key, value) | Op::Set(key, value) => {
                    staged.insert(key.clone(), Some(value.clone()));
                }
                Op::Del(key) | Op::Purge(key) => {
                    staged.insert(key.clone(), None);
                }
            }
        }
    }
    staged
}

/// The layered overlay's derived point reads and ranges against the
/// derivation of all staged writes at once and the published state.
fn assert_same_derived_reads(
    layered: &OverlayView,
    at_once: &OverlayView,
    published: &ReadView,
    derived_keys: &[Vec<u8>],
    context: &str,
) {
    let ranges: [(&[u8], &[u8]); 6] = [
        (b"t1/", b"t10"),
        (b"t1/count/", b"t1/count0"),
        (b"t1/dict/a/", b"t1/dict/b0"),
        (b"t2/base/", b"t2/presence0"),
        (b"t1/", b"t30"),
        (b"", b""),
    ];
    for key in derived_keys {
        let got = layered.get(key).unwrap();
        assert_eq!(
            got,
            at_once.get(key).unwrap(),
            "{context}: {key:?} vs at once"
        );
        assert_eq!(
            got,
            published.get(key).unwrap(),
            "{context}: {key:?} vs published"
        );
    }
    for (start, end) in ranges {
        let got = layered.range(start, end).unwrap();
        assert_eq!(
            got,
            at_once.range(start, end).unwrap(),
            "{context}: range vs at once"
        );
        // The unbounded range also holds rows only publication writes.
        if !end.is_empty() {
            assert_eq!(
                got,
                published.range(start, end).unwrap(),
                "{context}: range {start:?} vs published"
            );
        }
    }
    assert_eq!(
        layered.range_prefix(b"t1/presence/").unwrap(),
        published.range_prefix(b"t1/presence/").unwrap(),
        "{context}: presence prefix"
    );
}

fn xorshift_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}
