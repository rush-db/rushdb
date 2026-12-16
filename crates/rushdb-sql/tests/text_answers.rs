//! A text join whose label columns the text index includes is answered by
//! the index: counts, groupings and top-k agree with the same statement
//! over an index that includes nothing (every hit's record read).

use std::sync::Arc;

use rushdb_lmpg::index::IndexStep;
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg};
use rushdb_sql::{execute_sql_with_parameters_budget_in_view_cancellable, Row};
use rushdb_storage::Store;
use rushdb_textsearch::TextIndexes;
use rushdb_types::ids::TenantId;
use rushdb_types::index::TextConsistency;
use serde_json::{json, Value};

const LOGS: i64 = 3_000;

/// Log `n`: body `error n` (odd: `warn n`), `service` a/b/c (none for every
/// 7th), `sev` n % 4, `ts` second `n` from 2025-09-23T00:00:00Z.
fn log(n: i64) -> Vec<(String, FieldChange)> {
    let word = if n % 2 == 0 { "error" } else { "warn" };
    let minutes = n / 60;
    let seconds = n % 60;
    let mut fields = vec![
        (
            "body".into(),
            FieldChange::Set(json!(format!("{word} {n}"))),
        ),
        ("sev".into(), FieldChange::Set(json!(n % 4))),
        (
            "ts".into(),
            FieldChange::Set(json!({
                "__datetime": format!("2025-09-23T00:{minutes:02}:{seconds:02}Z")
            })),
        ),
    ];
    if n % 7 != 0 {
        fields.push((
            "service".into(),
            FieldChange::Set(json!(["a", "b", "c"][usize::try_from(n % 3).unwrap()])),
        ));
    }
    fields
}

/// The logs under two `eventual` text indexes on `body`: `including`
/// (service, sev, ts) and `plain`, every change applied.
fn logs() -> (Lmpg, Arc<TextIndexes>) {
    let store = Arc::new(Store::new_in_memory());
    let lmpg = Lmpg::new(Arc::clone(&store), TenantId::single());
    lmpg.run_batch(BatchTx {
        ops: (0..LOGS)
            .map(|n| BatchOp::CreateRecord {
                label: "Log".into(),
                explicit_id: None,
                fields: log(n),
            })
            .collect(),
    })
    .unwrap();
    let text = Arc::new(TextIndexes::new(store));
    for (name, include) in [
        ("including", vec!["service", "sev", "ts"]),
        ("plain", vec![]),
    ] {
        let include: Vec<String> = include.into_iter().map(str::to_owned).collect();
        let def = lmpg
            .define_text_index(name, "Log", "body", TextConsistency::Eventual, &include)
            .unwrap();
        while lmpg.index_step(def.id, 10_000).unwrap() != IndexStep::Finished {}
        apply(&lmpg, &text);
    }
    (lmpg, text)
}

fn apply(lmpg: &Lmpg, text: &TextIndexes) {
    while text
        .apply_tenant(lmpg, std::time::Duration::from_secs(60))
        .unwrap()
        > 0
    {}
}

fn sql(lmpg: &Lmpg, text: &Arc<TextIndexes>, statement: &str) -> Vec<Row> {
    execute_sql_with_parameters_budget_in_view_cancellable(
        lmpg,
        Arc::new(lmpg.store.read_view().unwrap()),
        statement,
        None,
        None,
        &|| false,
        Some(text),
    )
    .unwrap_or_else(|error| panic!("{statement}: {error:?}"))
}

fn plan(lmpg: &Lmpg, text: &Arc<TextIndexes>, statement: &str) -> String {
    sql(lmpg, text, &format!("EXPLAIN {statement}"))
        .iter()
        .filter_map(|row| row.get("plan").and_then(Value::as_str).map(str::to_owned))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The rows as sorted JSON text.
fn sorted(rows: Vec<Row>) -> Vec<String> {
    let mut rows: Vec<String> = rows
        .into_iter()
        .map(|row| Value::Object(row).to_string())
        .collect();
    rows.sort();
    rows
}

/// `statement` with `{index}` read from `including` (in the index, when
/// `answered`) and from `plain` (every record), giving the same rows.
fn agrees(lmpg: &Lmpg, text: &Arc<TextIndexes>, statement: &str, answered: bool) -> Vec<String> {
    let including = statement.replace("{index}", "including");
    let plain = statement.replace("{index}", "plain");
    assert_eq!(
        plan(lmpg, text, &including).contains("TextAnswerExec"),
        answered,
        "{including}\n{}",
        plan(lmpg, text, &including)
    );
    assert!(
        !plan(lmpg, text, &plain).contains("TextAnswerExec"),
        "{plain}"
    );
    let rows = sorted(sql(lmpg, text, &including));
    assert_eq!(rows, sorted(sql(lmpg, text, &plain)), "{including}");
    rows
}

const JOIN: &str = "FROM text_search('{index}', 'error', 1000000) AS t JOIN log l ON l.__id = t.id";

#[test]
fn counts_and_groupings_are_answered_by_the_index() {
    let (lmpg, text) = logs();
    let count = agrees(&lmpg, &text, &format!("SELECT count(*) AS n {JOIN}"), true);
    assert_eq!(count, [json!({"n": LOGS / 2}).to_string()]);
    for statement in [
        format!("SELECT l.sev, count(*) AS n {JOIN} GROUP BY l.sev"),
        // The records without a service form a group of their own.
        format!("SELECT l.service, count(*) AS n {JOIN} GROUP BY l.service"),
        format!(
            "SELECT date_trunc('minute', l.ts) AS minute, count(*) AS n {JOIN} \
             GROUP BY minute ORDER BY minute"
        ),
        format!(
            "SELECT l.service, l.sev, count(*) AS n {JOIN} \
             WHERE l.ts >= '2025-09-23T00:10:00Z' AND l.ts < '2025-09-23T00:30:00Z' \
             GROUP BY l.service, l.sev ORDER BY n DESC LIMIT 20"
        ),
        format!("SELECT count(*) AS n {JOIN} WHERE l.service = 'b' AND l.sev IN (0, 2)"),
    ] {
        let rows = agrees(&lmpg, &text, &statement, true);
        assert!(!rows.is_empty(), "{statement}");
    }
}

#[test]
fn a_top_k_by_an_included_column_reads_its_rows_only() {
    let (lmpg, text) = logs();
    for order in ["DESC", "ASC"] {
        let statement = format!(
            "SELECT l.ts, l.service, l.body {JOIN} \
             WHERE l.service = 'a' AND l.ts BETWEEN '2025-09-23T00:05:00Z' AND '2025-09-23T00:20:00Z' \
             ORDER BY l.ts {order} LIMIT 7"
        );
        let rows = agrees(&lmpg, &text, &statement, true);
        assert_eq!(rows.len(), 7, "{statement}");
    }
}

#[test]
fn the_records_are_read_when_the_index_cannot_answer() {
    let (lmpg, text) = logs();
    for statement in [
        // A column the index does not include.
        format!("SELECT l.body, count(*) AS n {JOIN} GROUP BY l.body"),
        // A filter on one either.
        format!("SELECT count(*) AS n {JOIN} WHERE l.body = 'error 4'"),
        // A condition on an included column the index cannot state, alone
        // or beside one it can, and one over the joined row.
        format!("SELECT count(*) AS n {JOIN} WHERE l.sev % 2 = 0"),
        format!("SELECT l.service, count(*) AS n {JOIN} WHERE l.sev = 1 AND l.sev + 1 = 2 GROUP BY l.service"),
        format!("SELECT count(*) AS n {JOIN} WHERE l.sev = 1 OR t.score > 100"),
        // The order of a top-k without a condition on its column (SQL
        // puts the records without one first).
        format!("SELECT l.ts {JOIN} ORDER BY l.ts DESC LIMIT 3"),
        // The score.
        format!(
            "SELECT t.score, l.ts {JOIN} WHERE l.ts > '2025-09-23T00:01:00Z' ORDER BY l.ts LIMIT 3"
        ),
    ] {
        agrees(&lmpg, &text, &statement, false);
    }
    // A limit on the join (pushed into it) keeps its first rows only: a
    // count or a top-k over them is not one over every match.
    let page = "SELECT l.ts, l.service FROM text_search('{index}', 'error', 1000000) AS t \
                JOIN log l ON l.__id = t.id WHERE l.ts >= '2025-09-23T00:05:00Z' LIMIT 10";
    assert_eq!(
        agrees(
            &lmpg,
            &text,
            &format!("SELECT count(*) AS n FROM ({page}) s"),
            false
        ),
        [json!({"n": 10}).to_string()]
    );
    let top = format!("SELECT s.ts FROM ({page}) s ORDER BY s.ts DESC LIMIT 3");
    assert_eq!(agrees(&lmpg, &text, &top, false).len(), 3);
    // A call whose limit cuts its matches counts the hits it keeps.
    let cut = "SELECT count(*) AS n FROM text_search('{index}', 'error', 10) AS t \
               JOIN log l ON l.__id = t.id";
    assert_eq!(
        agrees(&lmpg, &text, cut, true),
        [json!({"n": 10}).to_string()]
    );
    // A write the index has not applied: the records answer.
    lmpg.run_batch(BatchTx {
        ops: vec![BatchOp::CreateRecord {
            label: "Log".into(),
            explicit_id: None,
            fields: log(LOGS),
        }],
    })
    .unwrap();
    let count = format!("SELECT count(*) AS n {JOIN}");
    assert_eq!(
        sorted(sql(&lmpg, &text, &count.replace("{index}", "including"))),
        [json!({"n": LOGS / 2}).to_string()]
    );
    apply(&lmpg, &text);
    assert_eq!(
        sorted(sql(&lmpg, &text, &count.replace("{index}", "including"))),
        [json!({"n": LOGS / 2 + 1}).to_string()]
    );
}
