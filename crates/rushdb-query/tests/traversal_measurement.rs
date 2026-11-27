//! Measurement, not a gate: 2- and 3-hop neighbourhood traversals from one
//! anchor record, on adjacency read from storage, on a resident graph, and on a resident graph while a writer commits a
//! relationship every few milliseconds (GRAPH-2), and the match alone
//! (traversal, no page assembly) on both. Run with
//! `cargo test -p rushdb-query --release --test traversal_measurement -- --ignored --nocapture`
//! and `TRAVERSAL_MEASUREMENT_RECORDS` (default 20,000; five relationships
//! per record) and `TRAVERSAL_MEASUREMENT_WRITE_MS` (default 10).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{Lmpg, RecordRef};
use rushdb_query::document::parse_document;
use rushdb_query::{find_records, matching_ordinals, SearchRequest};
use rushdb_storage::resources::StorageResources;
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use serde_json::json;

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn next(seed: &mut u64, bound: usize) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    usize::try_from(*seed % bound as u64).unwrap_or_default()
}

/// A tenant of `records` records with five random `K` relationships each.
fn graph(store: Store, records: usize) -> (Arc<Lmpg>, Vec<RecordRef>) {
    let lmpg = Arc::new(Lmpg::new(Arc::new(store), TenantId::single()));
    let refs: Vec<RecordRef> = (0..records)
        .map(|i| {
            lmpg.create_record(
                "P",
                None,
                vec![("node_id".into(), FieldChange::Set(json!(i)))],
            )
            .unwrap()
        })
        .collect();
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    for _ in 0..records * 5 {
        let (a, b) = (next(&mut seed, records), next(&mut seed, records));
        lmpg.create_relationship("K", refs[a], refs[b], vec![])
            .unwrap();
    }
    (lmpg, refs)
}

fn neighbourhood(anchor: usize, hops: u64) -> SearchRequest {
    parse_document(&json!({"labels": ["P"], "where": {"P": {
        "$relation": {"type": "K", "direction": "out", "hops": {"min": 1, "max": hops}},
        "node_id": anchor
    }}, "limit": 1000}))
    .unwrap()
    .search
}

/// p50 and p95 in milliseconds of `queries` traversals of `hops` from
/// random anchors, and the mean records each returned: the whole page, or
/// only the matching ordinals (traversal and match, no page assembly).
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a percentile's index and latencies in milliseconds for printing"
)]
fn latency_of(
    lmpg: &Lmpg,
    records: usize,
    hops: u64,
    queries: usize,
    page: bool,
) -> (f64, f64, f64) {
    let mut seed = 0x2545_F491_4F6C_DD1D_u64 ^ hops;
    let mut returned = 0;
    let mut took: Vec<Duration> = (0..queries)
        .map(|_| {
            let req = neighbourhood(next(&mut seed, records), hops);
            let started = Instant::now();
            returned += if page {
                find_records(lmpg, &req).unwrap().records.len()
            } else {
                let snap = Arc::new(lmpg.store.read_view().unwrap());
                matching_ordinals(lmpg, &req, &|| false, snap)
                    .unwrap()
                    .len()
            };
            started.elapsed()
        })
        .collect();
    took.sort_unstable();
    let at = |q: f64| took[((took.len() - 1) as f64 * q) as usize].as_secs_f64() * 1e3;
    (at(0.5), at(0.95), returned as f64 / queries as f64)
}

fn latency(lmpg: &Lmpg, records: usize, hops: u64, queries: usize) -> (f64, f64) {
    let (p50, p95, _) = latency_of(lmpg, records, hops, queries, true);
    (p50, p95)
}

/// Traverse until the graph of `K` is resident (builds are rented).
fn warm(lmpg: &Lmpg, records: usize) {
    for _ in 0..200 {
        latency(lmpg, records, 2, 20);
        lmpg.store.residents().wait_idle();
    }
}

#[test]
#[ignore = "measurement: prints traversal latency with and without a resident graph"]
fn traversal_latency_under_steady_writes() {
    let records = usize::try_from(env("TRAVERSAL_MEASUREMENT_RECORDS", 20_000)).unwrap();
    let write_every = Duration::from_millis(env("TRAVERSAL_MEASUREMENT_WRITE_MS", 10));
    // Adjacency, label members and index leaves all read from storage (no
    // graph and no owner-set layer); the planner's other layers as usual.
    let (storage, _) = graph(
        Store::new_with_resources(StorageResources {
            graph_cache_bytes: 0,
            owner_set_cache_bytes: 0,
            ..StorageResources::default()
        })
        .unwrap(),
        records,
    );
    let (resident, refs) = graph(Store::new_in_memory(), records);
    warm(&resident, records);
    println!("records {records}, relationships {}", records * 5);
    for hops in [2, 3] {
        let (p50, p95) = latency(&storage, records, hops, 400);
        println!("{hops}-hop storage          p50 {p50:.3} ms  p95 {p95:.3} ms");
        let (p50, p95) = latency(&resident, records, hops, 400);
        println!("{hops}-hop resident         p50 {p50:.3} ms  p95 {p95:.3} ms");
        for (name, lmpg) in [("storage", &storage), ("resident", &resident)] {
            let (p50, p95, rows) = latency_of(lmpg, records, hops, 400, false);
            println!(
                "{hops}-hop {name:<8} match  p50 {p50:.3} ms  p95 {p95:.3} ms  ({rows:.1} records)"
            );
        }
    }
    // One relationship commit every `write_every`, on the same tenant.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut seed = 0x1234_5678_9ABC_DEF0_u64;
            while !stop.load(Ordering::Relaxed) {
                let (a, b) = (next(&mut seed, records), next(&mut seed, records));
                resident
                    .create_relationship("K", refs[a], refs[b], vec![])
                    .unwrap();
                std::thread::sleep(write_every);
            }
        });
        // Let the first deltas and any rebuild settle.
        std::thread::sleep(Duration::from_secs(2));
        for hops in [2, 3] {
            let (p50, p95) = latency(&resident, records, hops, 400);
            println!("{hops}-hop resident+writes  p50 {p50:.3} ms  p95 {p95:.3} ms");
        }
        stop.store(true, Ordering::Relaxed);
    });
    let graph = resident
        .store
        .residents()
        .snapshots()
        .into_iter()
        .find(|layer| layer.layer == "graph")
        .unwrap_or_default();
    println!(
        "graph layer: hits {} based {} misses {} builds {} invalidations {}",
        graph.hits, graph.based, graph.misses, graph.builds, graph.invalidations
    );
}
