//! Measurement, not a gate: write throughput of concurrent writers on one
//! tenant with commits deriving ahead of the publisher (`derive-ahead`) and
//! without, on a durable store, plus how the publisher used the results.
//! Run with
//! `cargo test -p rushdb-lmpg --release --test derive_ahead_measurement -- --ignored --nocapture`
//! and `DERIVE_AHEAD_WRITERS` (default 8), `DERIVE_AHEAD_BATCHES` (per
//! writer, default 100), `DERIVE_AHEAD_ROWS` (records per batch, default
//! 500) and `DERIVE_AHEAD_SHAPE` (`flat`: five scalar fields; `nested`: a
//! record with two related child records, default `flat`).

use std::sync::Arc;
use std::time::Instant;

use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, Lmpg};
use rushdb_storage::resources::StorageResources;
use rushdb_types::ids::TenantId;
use serde_json::json;

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn fields(writer: usize, row: usize) -> Vec<(String, FieldChange)> {
    vec![
        ("n".into(), FieldChange::Set(json!(row))),
        ("writer".into(), FieldChange::Set(json!(writer))),
        ("bucket".into(), FieldChange::Set(json!(row % 17))),
        (
            "name".into(),
            FieldChange::Set(json!(format!("w{writer}-r{row}"))),
        ),
        (
            "score".into(),
            FieldChange::Set(json!(
                f64::from(u32::try_from(row).unwrap_or(u32::MAX)) * 0.5
            )),
        ),
    ]
}

/// One batch of `rows` records (flat) or `rows` parents with two children
/// each (nested).
fn batch(eng: &Lmpg, writer: usize, at: usize, rows: usize, nested: bool) -> rushdb_lmpg::BatchTx {
    let mut batch = eng.begin_batch();
    for row in at * rows..(at + 1) * rows {
        let parent = *uuid::Uuid::now_v7().as_bytes();
        batch.ops.push(BatchOp::CreateRecord {
            label: "Row".into(),
            explicit_id: Some(parent),
            fields: fields(writer, row),
        });
        if nested {
            for child in 0..2 {
                let id = *uuid::Uuid::now_v7().as_bytes();
                batch.ops.push(BatchOp::CreateRecord {
                    label: "Item".into(),
                    explicit_id: Some(id),
                    fields: vec![
                        ("i".into(), FieldChange::Set(json!(child))),
                        (
                            "sku".into(),
                            FieldChange::Set(json!(format!("s{}", row % 101))),
                        ),
                    ],
                });
                batch.ops.push(BatchOp::CreateRelationshipById {
                    rel_type: "HAS".into(),
                    source_id: parent,
                    target_id: id,
                    fields: vec![],
                });
            }
        }
    }
    batch
}

/// Records per second and the publisher's use of derivations ahead.
#[expect(clippy::cast_precision_loss, reason = "a rate for printing")]
fn run(ahead: bool, writers: usize, batches: usize, rows: usize, nested: bool) -> f64 {
    let dir = rushdb_storage::TempPath::dir("derive-ahead-measure");
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(
        rushdb_lmpg::open_store_with_resources(
            &dir.join("rushdb.redb"),
            StorageResources {
                derive_ahead: ahead,
                ..StorageResources::default()
            },
        )
        .unwrap(),
    );
    let eng = Arc::new(Lmpg::new(Arc::clone(&store), TenantId::from_ordinal(9)));
    let started = Instant::now();
    let threads: Vec<_> = (0..writers)
        .map(|writer| {
            let eng = Arc::clone(&eng);
            std::thread::spawn(move || {
                for at in 0..batches {
                    eng.run_batch(batch(&eng, writer, at, rows, nested))
                        .unwrap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let took = started.elapsed().as_secs_f64();
    let records = writers * batches * rows * if nested { 3 } else { 1 };
    let counts = store.derive_ahead_counts();
    println!(
        "derive-ahead {:<3}  {records} records in {took:.2} s = {:.0} records/s  \
         (used {} stale {} late {})",
        if ahead { "on" } else { "off" },
        records as f64 / took,
        counts.used,
        counts.stale,
        counts.late
    );
    drop(eng);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
    records as f64 / took
}

#[test]
#[expect(clippy::cast_precision_loss, reason = "a mean of a few rates")]
#[ignore = "measurement: prints write throughput with and without deriving ahead"]
fn write_throughput_with_and_without_deriving_ahead() {
    let writers = env("DERIVE_AHEAD_WRITERS", 8);
    let batches = env("DERIVE_AHEAD_BATCHES", 100);
    let rows = env("DERIVE_AHEAD_ROWS", 500);
    let nested = std::env::var("DERIVE_AHEAD_SHAPE").is_ok_and(|shape| shape == "nested");
    println!("{writers} writers x {batches} batches x {rows} rows, nested {nested}");
    // A B B A, so a drift over the run does not favour either side.
    let mut on = Vec::new();
    let mut off = Vec::new();
    for ahead in [false, true, true, false] {
        let rate = run(ahead, writers, batches, rows, nested);
        if ahead {
            on.push(rate);
        } else {
            off.push(rate);
        }
    }
    let mean = |rates: &[f64]| rates.iter().sum::<f64>() / rates.len() as f64;
    println!(
        "mean on/off = {:.2} ({:.0} vs {:.0} records/s)",
        mean(&on) / mean(&off),
        mean(&on),
        mean(&off)
    );
}
