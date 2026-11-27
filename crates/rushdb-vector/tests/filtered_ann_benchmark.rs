//! Filtered-ANN benchmark (P15/vector-search planning evidence).
//!
//! The engine filters an owner set during the graph walk (usearch's filtered
//! search), so every gathered candidate passes; if fewer than `k.min(ef)` are
//! found it still falls back to the exact filtered scan over the owners.
//! This benchmark measures:
//!
//! - recall@10 of filtered ANN vs the exact filtered ground truth,
//! - latency of filtered ANN vs exact (does the filter negate the ANN win?),
//! - the inferred exact-fallback rate (ANN result identical to exact result),
//! - under correlated (spatially-clustered) and uncorrelated (uniform) filters,
//!   across selectivity and oversampling (ef).

use std::sync::Arc;
use std::time::Instant;

use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{reader::TryRead, Lmpg, RecordRef};
use rushdb_storage::Store;
use rushdb_types::ids::{OwnerKind, TenantId};
use rushdb_types::keys::{key, P_FAMILY_SIG};
use rushdb_vector::{Candidates, SourceRef, VectorEngine};

const DIMS: usize = 64;
const N_CATEGORIES: usize = 20;

#[expect(
    clippy::cast_precision_loss,
    reason = "synthetic benchmark generator deliberately maps a 31-bit integer state into [-0.5, 0.5) and only needs f32 resolution"
)]
fn make_rng(seed: u64) -> impl FnMut() -> f32 {
    let mut state = seed;
    move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as f32 / (1u64 << 31) as f32) - 0.5
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "ordinals are reduced modulo a small constant, so the result always fits a 32-bit usize"
)]
fn category_of_ord(ord: u64) -> usize {
    (ord as usize) % N_CATEGORIES
}

struct Fixture {
    vecs: VectorEngine,
    n_categories: usize,
    ords: Vec<u64>,
}

impl Fixture {
    fn build(n: usize, correlated: bool, seed: u64) -> Fixture {
        let store = Arc::new(Store::new_in_memory());
        let lmpg = Lmpg::new(store.clone(), TenantId::from_ordinal(71));
        let vecs = VectorEngine::new(Arc::new(Lmpg::new(store, TenantId::from_ordinal(71))));
        vecs.ensure_space("bench", u32::try_from(DIMS).unwrap())
            .unwrap();

        let mut centroids: Vec<Vec<f32>> = Vec::new();
        let mut rng = make_rng(seed);
        for _c in 0..N_CATEGORIES {
            let dir: Vec<f32> = (0..DIMS).map(|_| rng()).collect();
            let norm: f32 = dir.iter().map(|v| v * v).sum::<f32>().sqrt();
            centroids.push(dir.iter().map(|v| v / norm).collect::<Vec<_>>());
        }

        let mut rng = make_rng(seed ^ 0xABCD);
        let mut ords = Vec::with_capacity(n);
        for i in 0..n as u64 {
            let r: RecordRef = lmpg
                .create_record(
                    "V",
                    None,
                    vec![("seed".into(), FieldChange::Set(serde_json::json!(i)))],
                )
                .unwrap();
            let norm = rushdb_types::value::normalize_name("seed");
            let sig = key(
                lmpg.tenant,
                &[
                    P_FAMILY_SIG,
                    b"default",
                    &[OwnerKind::Record.as_byte()],
                    norm.as_bytes(),
                ],
            );
            let raw = lmpg.store.get(&sig).unwrap().expect("family signature");
            let pid = u64::from_be_bytes(raw[..8].try_into().unwrap());
            let src = SourceRef {
                kind: OwnerKind::Record,
                owner_ord: r.ordinal,
                pid,
                elem: 0,
            };
            ords.push(r.ordinal);
            let cat = category_of_ord(r.ordinal);
            let vector: Vec<f32> = if correlated {
                let mut v: Vec<f32> = (0..DIMS).map(|_| rng() * 0.08).collect();
                for d in 0..DIMS {
                    v[d] += centroids[cat][d];
                }
                v
            } else {
                (0..DIMS).map(|_| rng() * 2.0 - 1.0).collect()
            };
            vecs.bind("bench", src, &vector).unwrap();
        }
        // Past the inline build cap a search answers exactly while the graph
        // warms in the background; build it here so ANN modes walk it.
        vecs.build_ann("bench").unwrap();
        Fixture {
            vecs,
            n_categories: N_CATEGORIES,
            ords,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "selectivity is a fraction in [0,1] over a small category count, so the ceiling fits usize exactly"
    )]
    fn allowed_for_selectivity(&self, selectivity: f64) -> roaring::RoaringTreemap {
        let count = ((self.n_categories as f64) * selectivity).ceil() as usize;
        self.ords
            .iter()
            .copied()
            .filter(|ord| category_of_ord(*ord) < count.min(self.n_categories))
            .collect()
    }

    /// Queries uniformly over the space (not anchored to any allowed centroid),
    /// so the true nearest neighbours span categories and the filter removes a
    /// real fraction of them. This is the hard, realistic case.
    fn queries(count: usize, seed: u64) -> Vec<Vec<f32>> {
        let mut rng = make_rng(seed ^ 0x1357);
        (0..count)
            .map(|_| (0..DIMS).map(|_| rng() * 2.0 - 1.0).collect())
            .collect()
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "benchmark latency is reported per query and only needs f64 precision for printing"
)]
fn run_exact(
    vecs: &VectorEngine,
    queries: &[Vec<f32>],
    k: usize,
    allowed: &roaring::RoaringTreemap,
) -> (Vec<Vec<u64>>, f64) {
    let snap = vecs.snapshot().unwrap();
    let space = vecs.lookup_space_in_view(&snap, "bench").unwrap().unwrap();
    let candidates = Candidates::Owners {
        kind: OwnerKind::Record,
        ords: allowed,
    };
    let mut all = Vec::with_capacity(queries.len());
    let t = Instant::now();
    for q in queries {
        let hits = vecs
            .search_exact_in_view(&snap, &space, q, k, candidates)
            .unwrap();
        all.push(hits.into_iter().map(|h| h.source.owner_ord).collect());
    }
    (all, t.elapsed().as_secs_f64() / queries.len() as f64)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "benchmark latency is reported per query and only needs f64 precision for printing"
)]
fn run_ann(
    vecs: &VectorEngine,
    queries: &[Vec<f32>],
    k: usize,
    ef: usize,
    allowed: &roaring::RoaringTreemap,
) -> (Vec<Vec<u64>>, f64) {
    let snap = vecs.snapshot().unwrap();
    let space = vecs.lookup_space_in_view(&snap, "bench").unwrap().unwrap();
    let candidates = Candidates::Owners {
        kind: OwnerKind::Record,
        ords: allowed,
    };
    let mut all = Vec::with_capacity(queries.len());
    let t = Instant::now();
    for q in queries {
        let hits = vecs
            .search_ann_in_view(&snap, &space, q, k, ef, candidates)
            .unwrap();
        all.push(hits.into_iter().map(|h| h.source.owner_ord).collect());
    }
    (all, t.elapsed().as_secs_f64() / queries.len() as f64)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "recall is a hit/total ratio over benchmark result sets and only needs f64 precision for printing"
)]
fn recall(a: &[u64], b: &[u64]) -> f64 {
    let set: std::collections::HashSet<u64> = b.iter().copied().collect();
    let hit = a.iter().filter(|v| set.contains(v)).count();
    hit as f64 / a.len().max(1) as f64
}

/// Opt-in benchmark (runs ~4 min in release): `RUSHDB_FILTERED_ANN_BENCH=1
/// cargo test -p rushdb-vector --test filtered_ann_benchmark --release -- --ignored`.
#[test]
#[ignore = "long-running ANN benchmark; run explicitly with RUSHDB_FILTERED_ANN_BENCH=1"]
#[expect(
    clippy::cast_precision_loss,
    reason = "benchmark ratios over query counts only need f64 precision for printed metrics"
)]
fn filtered_ann_recall_latency_and_fallback() {
    const N: usize = 80_000;
    const QUERIES: usize = 60;
    const K: usize = 10;

    if std::env::var("RUSHDB_FILTERED_ANN_BENCH").ok().as_deref() != Some("1") {
        eprintln!("skipping; set RUSHDB_FILTERED_ANN_BENCH=1 to run");
        return;
    }

    for correlated in [false, true] {
        let label = if correlated {
            "CORRELATED (filter clusters spatially)"
        } else {
            "UNCORRELATED (filter uniform over space)"
        };
        println!("\n\n========== {label} ==========");
        let fixture = Fixture::build(N, correlated, 0x00C0_FFEE);
        let vecs = &fixture.vecs;
        let queries = Fixture::queries(QUERIES, 7);

        println!(
            "\n{:<12} {:<8} {:>8} {:>8} {:>12} {:>12} {:>14}",
            "selectivity", "ef", "recall", "ann_ms", "exact_ms", "fallback", "note"
        );

        for selectivity in [0.02f64, 0.05, 0.10, 0.25, 0.50, 1.00] {
            let allowed = fixture.allowed_for_selectivity(selectivity);
            let (exact, exact_ms) = run_exact(vecs, &queries, K, &allowed);

            for ef in [K, K * 4, K * 16, K * 64, 2000] {
                let (ann, ann_ms) = run_ann(vecs, &queries, K, ef, &allowed);
                let mut total_recall = 0.0;
                let mut identical = 0usize;
                for (a, e) in ann.iter().zip(exact.iter()) {
                    total_recall += recall(a, e);
                    if a == e {
                        identical += 1;
                    }
                }
                let r = total_recall / ann.len() as f64;
                let fb = identical as f64 / ann.len() as f64;
                let speedup = if ann_ms > 0.0 { exact_ms / ann_ms } else { 0.0 };
                let note = if fb >= 0.95 {
                    "≈exact-scan fallback"
                } else if speedup < 1.0 {
                    "slower than exact"
                } else {
                    "true ANN win"
                };
                println!(
                    "{:<12.0} {:<8} {:>8.2} {:>8.4} {:>12.4} {:>12.0}% {:>14}",
                    selectivity * 100.0,
                    ef,
                    r,
                    ann_ms * 1000.0,
                    exact_ms * 1000.0,
                    fb * 100.0,
                    note,
                );
            }
        }
    }
}

/// Mean latency (seconds) and the owners of each query's hits for one
/// search mode, and how many of the queries fell through to exact search.
#[expect(
    clippy::cast_precision_loss,
    reason = "benchmark latency is reported per query and only needs f64 precision for printing"
)]
fn run_mode(
    vecs: &VectorEngine,
    queries: &[Vec<f32>],
    k: usize,
    mode: rushdb_vector::search::SearchMode,
    allowed: &roaring::RoaringTreemap,
) -> (Vec<Vec<u64>>, f64, usize) {
    let snap = vecs.snapshot().unwrap();
    let space = vecs.lookup_space_in_view(&snap, "bench").unwrap().unwrap();
    let candidates = Candidates::Owners {
        kind: OwnerKind::Record,
        ords: allowed,
    };
    let mut all = Vec::with_capacity(queries.len());
    let mut fell_back = 0;
    let t = Instant::now();
    for q in queries {
        let outcome = vecs
            .search_in_view(&snap, &space, q, k, mode, candidates, None)
            .unwrap();
        if matches!(
            outcome.path,
            rushdb_vector::search::SearchPath::ExactFallback(_)
        ) {
            fell_back += 1;
        }
        all.push(
            outcome
                .hits
                .into_iter()
                .map(|h| h.source.owner_ord)
                .collect(),
        );
    }
    (
        all,
        t.elapsed().as_secs_f64() / queries.len() as f64,
        fell_back,
    )
}

/// L2 grid: recall@10 against exact and mean latency of the filtered walk
/// (`SearchMode::FilteredAnn`) beside usearch's filtered search
/// (`SearchMode::Ann`) and exact, per selectivity and `ef`, for filters
/// uncorrelated and correlated with the space. `RUSHDB_FILTERED_ANN_N` sets
/// the index size (default 80,000).
///
/// `RUSHDB_FILTERED_ANN_BENCH=1 cargo test -p rushdb-vector --test
/// filtered_ann_benchmark --release -- --ignored filtered_walk_grid --nocapture`
#[test]
#[ignore = "long-running ANN benchmark; run explicitly with RUSHDB_FILTERED_ANN_BENCH=1"]
#[expect(
    clippy::cast_precision_loss,
    reason = "benchmark ratios over query counts only need f64 precision for printed metrics"
)]
fn filtered_walk_grid() {
    use rushdb_vector::search::SearchMode;
    const QUERIES: usize = 100;
    const K: usize = 10;

    if std::env::var("RUSHDB_FILTERED_ANN_BENCH").ok().as_deref() != Some("1") {
        eprintln!("skipping; set RUSHDB_FILTERED_ANN_BENCH=1 to run");
        return;
    }
    let n: usize = std::env::var("RUSHDB_FILTERED_ANN_N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(80_000);
    let mean_recall = |got: &[Vec<u64>], want: &[Vec<u64>]| {
        got.iter().zip(want).map(|(a, e)| recall(a, e)).sum::<f64>() / got.len() as f64
    };
    for correlated in [false, true] {
        let fixture = Fixture::build(n, correlated, 0x00C0_FFEE);
        let vecs = &fixture.vecs;
        let queries = Fixture::queries(QUERIES, 7);
        // Build the graph before timing anything.
        let all: roaring::RoaringTreemap = fixture.ords.iter().copied().collect();
        let _ = run_mode(vecs, &queries[..1], K, SearchMode::Ann { ef: K }, &all);
        println!(
            "\n{} n={n}\n{:<6} {:<5} {:>9} {:>8} {:>8} {:>8} {:>8} {:>8} {:>6}",
            if correlated {
                "CORRELATED"
            } else {
                "UNCORRELATED"
            },
            "sel%",
            "ef",
            "exact_ms",
            "ann_r",
            "ann_ms",
            "walk_r",
            "walk_ms",
            "walk/ex",
            "fb"
        );
        for selectivity in [0.05f64, 0.10, 0.20, 0.40, 0.60] {
            let allowed = fixture.allowed_for_selectivity(selectivity);
            let (exact, exact_ms, _) = run_mode(vecs, &queries, K, SearchMode::Exact, &allowed);
            for ef in [64, 128, 256] {
                let (ann, ann_ms, _) =
                    run_mode(vecs, &queries, K, SearchMode::Ann { ef }, &allowed);
                let (walk, walk_ms, fell_back) =
                    run_mode(vecs, &queries, K, SearchMode::FilteredAnn { ef }, &allowed);
                println!(
                    "{:<6.0} {:<5} {:>9.3} {:>8.3} {:>8.3} {:>8.3} {:>8.3} {:>8.2} {:>6}",
                    selectivity * 100.0,
                    ef,
                    exact_ms * 1000.0,
                    mean_recall(&ann, &exact),
                    ann_ms * 1000.0,
                    mean_recall(&walk, &exact),
                    walk_ms * 1000.0,
                    walk_ms / exact_ms,
                    fell_back,
                );
            }
        }
    }
}
