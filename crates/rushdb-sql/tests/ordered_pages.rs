//! `ORDER BY col LIMIT k` over one label reads an ordered page: the records
//! in order from the column's ordered index, stopping at `k`, instead of
//! every match. The rows are those a full sort keeps.

use std::sync::Arc;

use rushdb_lmpg::index::IndexStep;
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg};
use rushdb_sql::execute_sql;
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use rushdb_types::index::IndexKind;
use serde_json::{json, Value};

const EVENTS: i64 = 3_000;

/// Event `n`: `service` a, b or c in turn, `ts` = n / 3 (three events per
/// value: ties), `body` a long text; every 10th event has no `ts`.
/// Ordered indexes on `ts` and `service`.
fn events() -> Lmpg {
    let lmpg = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::single());
    lmpg.run_batch(BatchTx {
        ops: (0..EVENTS)
            .map(|n| {
                let mut fields = vec![
                    (
                        "service".into(),
                        FieldChange::Set(json!(["a", "b", "c"][usize::try_from(n % 3).unwrap()])),
                    ),
                    (
                        "body".into(),
                        FieldChange::Set(json!(format!("event {n} {}", "x".repeat(100)))),
                    ),
                ];
                if n % 10 != 0 {
                    fields.push(("ts".into(), FieldChange::Set(json!(n / 3))));
                }
                BatchOp::CreateRecord {
                    label: "Event".into(),
                    explicit_id: None,
                    fields,
                }
            })
            .collect(),
    })
    .unwrap();
    for (name, property) in [("event_ts", "ts"), ("event_service", "service")] {
        let def = lmpg
            .define_index(name, "Event", property, IndexKind::Ordered)
            .unwrap();
        while lmpg.index_step(def.id, 1_000).unwrap() != IndexStep::Finished {}
    }
    lmpg
}

fn plan(lmpg: &Lmpg, sql: &str) -> String {
    execute_sql(lmpg, &format!("EXPLAIN {sql}"))
        .unwrap()
        .iter()
        .rev()
        .find_map(|row| row.get("plan").and_then(Value::as_str).map(str::to_owned))
        .unwrap()
}

/// The `ts` of the events `keep` accepts, sorted, first `limit`.
fn expected(keep: impl Fn(i64, &str) -> bool, descending: bool, limit: usize) -> Vec<i64> {
    let mut ts: Vec<i64> = (0..EVENTS)
        .filter(|n| n % 10 != 0)
        .filter(|&n| keep(n / 3, ["a", "b", "c"][usize::try_from(n % 3).unwrap()]))
        .map(|n| n / 3)
        .collect();
    ts.sort_unstable();
    if descending {
        ts.reverse();
    }
    ts.truncate(limit);
    ts
}

fn ts_of(rows: &[serde_json::Map<String, Value>]) -> Vec<i64> {
    rows.iter().map(|row| row["ts"].as_i64().unwrap()).collect()
}

#[test]
fn a_top_k_reads_an_ordered_page() {
    let lmpg = events();
    for (filter, keep, descending, limit) in [
        (
            "service = 'a' AND ts BETWEEN 100 AND 800",
            Box::new(|ts: i64, service: &str| service == "a" && (100..=800).contains(&ts))
                as Box<dyn Fn(i64, &str) -> bool>,
            true,
            10,
        ),
        (
            "service = 'b' AND ts >= 50",
            Box::new(|ts: i64, service: &str| service == "b" && ts >= 50),
            false,
            25,
        ),
        // Strict bounds are read inclusive by the engine: the rows at the
        // bound are dropped by the filter and the page reads on.
        (
            "ts > 990 AND ts < 999",
            Box::new(|ts: i64, _: &str| ts > 990 && ts < 999),
            false,
            12,
        ),
        (
            "ts > 990 AND ts < 999",
            Box::new(|ts: i64, _: &str| ts > 990 && ts < 999),
            true,
            12,
        ),
        // Fewer matches than the limit.
        (
            "service = 'c' AND ts BETWEEN 10 AND 12",
            Box::new(|ts: i64, service: &str| service == "c" && (10..=12).contains(&ts)),
            true,
            100,
        ),
    ] {
        let order = if descending { "DESC" } else { "ASC" };
        let sql = format!(
            "SELECT ts, service FROM event WHERE {filter} ORDER BY ts {order} LIMIT {limit}"
        );
        let plan = plan(&lmpg, &sql);
        assert!(plan.contains("OrderedScanExec: label=Event"), "{plan}");
        let rows = execute_sql(&lmpg, &sql).unwrap();
        assert_eq!(ts_of(&rows), expected(&keep, descending, limit), "{sql}");
        // With the wide column too (read for the rows kept only).
        let wide = sql.replacen("SELECT ts, service", "SELECT ts, service, body", 1);
        assert_eq!(
            ts_of(&execute_sql(&lmpg, &wide).unwrap()),
            expected(&keep, descending, limit),
            "{wide}"
        );
    }
}

#[test]
fn a_top_k_the_engine_would_order_differently_scans() {
    let lmpg = events();
    // No condition on `ts`: its missing values sort first in SQL's
    // descending order and last in the engine's.
    let sql = "SELECT ts FROM event WHERE service = 'a' ORDER BY ts DESC LIMIT 5";
    assert!(!plan(&lmpg, sql).contains("OrderedScanExec"));
    let rows = execute_sql(&lmpg, sql).unwrap();
    assert!(rows.iter().all(|row| row["ts"].is_null()), "{rows:?}");
    // A conjunct the engine cannot state stays for the rows alone.
    let sql = "SELECT ts FROM event WHERE ts >= 5 AND body LIKE '%event 1%' ORDER BY ts LIMIT 5";
    assert!(!plan(&lmpg, sql).contains("OrderedScanExec"));
    assert_eq!(execute_sql(&lmpg, sql).unwrap().len(), 5);
}
