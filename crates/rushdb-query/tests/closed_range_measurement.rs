//! Measurement, not a gate: a 1% closed range (`$gte` with `$lt`) on a
//! property with a declared ordered index, and on one without, against the
//! forced scan. Each query takes a new range, so no owner set is reused. Run
//! with
//! `cargo test -p rushdb-query --release --test closed_range_measurement -- --ignored --nocapture`
//! and `CLOSED_RANGE_MEASUREMENT_RECORDS` (default 100,000).

use std::sync::Arc;
use std::time::Instant;

use rushdb_lmpg::index::IndexStep;
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg};
use rushdb_query::document::parse_document;
use rushdb_query::matching_ordinals;
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use rushdb_types::index::IndexKind;
use serde_json::json;

const QUERIES: usize = 40;

fn records() -> u64 {
    std::env::var("CLOSED_RANGE_MEASUREMENT_RECORDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000)
}

fn next(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// `records` records labelled `R`, each with `indexed` and `plain` drawn
/// uniformly from `0..records`; an ordered index on `indexed`.
fn tenant(records: u64) -> Lmpg {
    let lmpg = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::single());
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut created = 0;
    while created < records {
        let batch = (records - created).min(10_000);
        lmpg.run_batch(BatchTx {
            ops: (0..batch)
                .map(|_| BatchOp::CreateRecord {
                    label: "R".into(),
                    explicit_id: None,
                    fields: vec![
                        (
                            "indexed".into(),
                            FieldChange::Set(json!(next(&mut seed) % records)),
                        ),
                        (
                            "plain".into(),
                            FieldChange::Set(json!(next(&mut seed) % records)),
                        ),
                    ],
                })
                .collect(),
        })
        .unwrap();
        created += batch;
    }
    let def = lmpg
        .define_index("r_indexed", "R", "indexed", IndexKind::Ordered)
        .unwrap();
    while lmpg.index_step(def.id, 10_000).unwrap() != IndexStep::Finished {}
    lmpg
}

/// Median milliseconds and mean matches of `QUERIES` 1% ranges on `property`,
/// drawn from `seed`.
#[expect(
    clippy::cast_precision_loss,
    reason = "match counts and durations are reported approximately"
)]
fn latency(
    lmpg: &Lmpg,
    records: u64,
    property: &str,
    force_scan: bool,
    mut seed: u64,
) -> (f64, f64) {
    let width = records / 100;
    let mut times = Vec::with_capacity(QUERIES);
    let mut matched = 0usize;
    for _ in 0..QUERIES {
        let low = next(&mut seed) % (records - width);
        let mut parsed = parse_document(&json!({"labels": ["R"], "where": {
            property: {"$gte": low, "$lt": low + width}
        }}))
        .unwrap();
        parsed.search.force_scan = force_scan;
        let snap = Arc::new(lmpg.store.read_view().unwrap());
        let start = Instant::now();
        matched += matching_ordinals(lmpg, &parsed.search, &|| false, snap)
            .unwrap()
            .len();
        times.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    times.sort_by(f64::total_cmp);
    (times[QUERIES / 2], matched as f64 / QUERIES as f64)
}

#[test]
#[ignore = "measurement: prints 1% closed-range latency with and without an ordered index"]
fn closed_range_latency() {
    let records = records();
    let lmpg = tenant(records);
    for (name, property, force_scan) in [
        ("ordered index", "indexed", false),
        ("no index", "plain", false),
        ("forced scan", "indexed", true),
    ] {
        // One untimed round first, so every case starts warm, on other ranges
        // than the timed round: a repeated range is answered from the
        // resident owner sets.
        latency(&lmpg, records, property, force_scan, 0x9E37_79B9_7F4A_7C15);
        let (p50, matched) = latency(&lmpg, records, property, force_scan, 0x2545_F491_4F6C_DD1D);
        println!("{records} records, {name}: p50 {p50:.2} ms, {matched:.0} matches");
    }
}
