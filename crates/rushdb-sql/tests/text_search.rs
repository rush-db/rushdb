//! `text_search` reads its hits a batch at a time at the statement's
//! snapshot, and stops at the request's deadline.

use std::collections::BTreeSet;
use std::sync::Arc;

use rushdb_lmpg::index::IndexStep;
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg, RecordRef};
use rushdb_sql::{execute_sql_with_parameters_budget_in_view_cancellable, Row, SqlError};
use rushdb_storage::{ReadView, Store};
use rushdb_textsearch::TextIndexes;
use rushdb_types::ids::TenantId;
use rushdb_types::index::{IndexKind, TextConsistency};
use serde_json::json;

/// 5,000 notes saying `graph n` under an `immediate` text index.
fn notes() -> (Lmpg, Arc<TextIndexes>) {
    let store = Arc::new(Store::new_in_memory());
    let lmpg = Lmpg::new(Arc::clone(&store), TenantId::single());
    lmpg.run_batch(BatchTx {
        ops: (0..5_000)
            .map(|n| BatchOp::CreateRecord {
                label: "Note".into(),
                explicit_id: None,
                fields: vec![("text".into(), FieldChange::Set(json!(format!("graph {n}"))))],
            })
            .collect(),
    })
    .unwrap();
    let def = lmpg
        .define_index(
            "notes",
            "Note",
            "text",
            IndexKind::Text {
                consistency: TextConsistency::Immediate,
            },
        )
        .unwrap();
    while lmpg.index_step(def.id, 1_000).unwrap() != IndexStep::Finished {}
    (lmpg, Arc::new(TextIndexes::new(store)))
}

fn sql(lmpg: &Lmpg, text: &Arc<TextIndexes>, statement: &str) -> Result<Vec<Row>, SqlError> {
    sql_at(
        lmpg,
        text,
        &Arc::new(lmpg.store.read_view().unwrap()),
        statement,
    )
}

fn sql_at(
    lmpg: &Lmpg,
    text: &Arc<TextIndexes>,
    view: &Arc<ReadView>,
    statement: &str,
) -> Result<Vec<Row>, SqlError> {
    execute_sql_with_parameters_budget_in_view_cancellable(
        lmpg,
        Arc::clone(view),
        statement,
        None,
        None,
        &|| false,
        Some(text),
    )
}

/// `n` records of `label` with the given text each.
fn create(lmpg: &Lmpg, label: &str, texts: &[&str]) -> Vec<RecordRef> {
    lmpg.run_batch(BatchTx {
        ops: texts
            .iter()
            .map(|text| BatchOp::CreateRecord {
                label: label.into(),
                explicit_id: None,
                fields: vec![("text".into(), FieldChange::Set(json!(text)))],
            })
            .collect(),
    })
    .unwrap()
    .created_records
}

/// An `eventual` text index on `Note(text)` over 20 notes saying `graph n`,
/// with every change applied; and the index's id.
fn eventual_notes() -> (Lmpg, Arc<TextIndexes>, u32) {
    let store = Arc::new(Store::new_in_memory());
    let lmpg = Lmpg::new(Arc::clone(&store), TenantId::single());
    let texts: Vec<String> = (0..20).map(|n| format!("graph {n}")).collect();
    create(
        &lmpg,
        "Note",
        &texts.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let def = lmpg
        .define_index(
            "notes",
            "Note",
            "text",
            IndexKind::Text {
                consistency: TextConsistency::Eventual,
            },
        )
        .unwrap();
    while lmpg.index_step(def.id, 1_000).unwrap() != IndexStep::Finished {}
    let text = Arc::new(TextIndexes::new(store));
    apply(&lmpg, &text, def.id);
    (lmpg, text, def.id)
}

fn apply(lmpg: &Lmpg, text: &TextIndexes, index: u32) {
    while text.apply(lmpg, index, 1_000).unwrap() > 0 {}
}

/// The `__id` of every note at `view`.
fn note_ids(lmpg: &Lmpg, text: &Arc<TextIndexes>, view: &Arc<ReadView>) -> BTreeSet<String> {
    sql_at(lmpg, text, view, "SELECT __id FROM note")
        .unwrap()
        .iter()
        .map(|row| row["__id"].as_str().unwrap().to_owned())
        .collect()
}

/// The best hits are records the snapshot does not hold: a limit still
/// returns that many of the others, from the plain table and from a join.
fn limits_skip_hits_without_a_record(lmpg: &Lmpg, text: &Arc<TextIndexes>, view: &Arc<ReadView>) {
    let visible = note_ids(lmpg, text, view);
    let search = "text_search('notes', 'graph', 1000)";
    for (statement, column) in [
        (format!("SELECT id FROM {search} LIMIT 3"), "id"),
        (format!("SELECT id FROM {search} LIMIT 3 OFFSET 2"), "id"),
        (
            format!("SELECT n.__id FROM {search} AS t JOIN note n ON n.__id = t.id LIMIT 3"),
            "__id",
        ),
        (
            format!(
                "SELECT n.__id FROM {search} AS t JOIN note n ON n.__id = t.id \
                 LIMIT 3 OFFSET 2"
            ),
            "__id",
        ),
    ] {
        let rows = sql_at(lmpg, text, view, &statement).unwrap();
        assert_eq!(rows.len(), 3, "{statement}: {rows:?}");
        for row in &rows {
            assert!(
                visible.contains(row[column].as_str().unwrap()),
                "{statement}: {row:?}"
            );
        }
    }
    let joined = format!("SELECT n.__id FROM {search} AS t JOIN note n ON n.__id = t.id");
    let plan = sql_at(lmpg, text, view, &format!("EXPLAIN {joined}"))
        .unwrap()
        .iter()
        .filter_map(|row| row["plan"].as_str().map(str::to_owned))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("TextJoinExec"), "{plan}");
    assert_eq!(
        sql_at(lmpg, text, view, &joined).unwrap().len(),
        visible.len()
    );
}

#[test]
fn a_limit_counts_hits_whose_records_were_deleted_out() {
    let (lmpg, text, id) = eventual_notes();
    // Two notes that outrank the rest, deleted after the index applied
    // them: the eventual index still holds them until its next apply.
    let best = create(&lmpg, "Note", &["graph graph graph"; 2]);
    apply(&lmpg, &text, id);
    for record in best {
        lmpg.delete_record(record).unwrap();
    }
    let view = Arc::new(lmpg.store.read_view().unwrap());
    assert_eq!(note_ids(&lmpg, &text, &view).len(), 20);
    limits_skip_hits_without_a_record(&lmpg, &text, &view);
}

#[test]
fn a_limit_counts_hits_committed_after_the_snapshot_out() {
    let (lmpg, text, id) = eventual_notes();
    let view = Arc::new(lmpg.store.read_view().unwrap());
    // Applied to the index after the snapshot was taken, and ranked first.
    create(&lmpg, "Note", &["graph graph graph"; 3]);
    apply(&lmpg, &text, id);
    assert_eq!(note_ids(&lmpg, &text, &view).len(), 20);
    limits_skip_hits_without_a_record(&lmpg, &text, &view);
}

#[test]
fn hits_of_another_label_join_nothing() {
    let (lmpg, text, _) = eventual_notes();
    create(&lmpg, "Memo", &["graph memo"; 5]);
    let rows = sql(
        &lmpg,
        &text,
        "SELECT m.__id FROM text_search('notes', 'graph', 1000) AS t \
         JOIN memo m ON m.__id = t.id",
    )
    .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

#[test]
fn text_search_returns_every_hit_with_its_record_id() {
    let (lmpg, text) = notes();
    let rows = sql(
        &lmpg,
        &text,
        "SELECT t.id, t.score FROM text_search('notes', 'graph', 1000000) AS t",
    )
    .unwrap();
    assert_eq!(rows.len(), 5_000);
    let ids: std::collections::BTreeSet<&str> =
        rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert_eq!(ids.len(), 5_000);
    assert!(ids.iter().all(|id| uuid::Uuid::parse_str(id).is_ok()));
    // The count and a limited read agree with it.
    let count = sql(
        &lmpg,
        &text,
        "SELECT count(*) AS n FROM text_search('notes', 'graph', 1000000)",
    )
    .unwrap();
    assert_eq!(count[0]["n"], json!(5_000));
    let limited = sql(
        &lmpg,
        &text,
        "SELECT id FROM text_search('notes', 'graph', 1000000) LIMIT 3",
    )
    .unwrap();
    assert_eq!(limited.len(), 3);
}

#[test]
fn text_search_stops_at_the_deadline() {
    let (lmpg, text) = notes();
    let lmpg = lmpg.with_request_limits(rushdb_lmpg::RequestLimits {
        deadline: Some(std::time::Instant::now()),
        ..Default::default()
    });
    for statement in [
        "SELECT t.id FROM text_search('notes', 'graph', 1000000) AS t",
        "SELECT n.text FROM text_search('notes', 'graph', 1000000) AS t \
         JOIN note n ON n.__id = t.id",
    ] {
        let error = sql(&lmpg, &text, statement).unwrap_err();
        assert!(
            matches!(error, SqlError::Cancelled),
            "{statement}: {error:?}"
        );
    }
}
