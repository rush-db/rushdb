//! A column bounded on both sides (`BETWEEN`, `>= AND <=`, `> AND <`) reaches
//! the index plan as one closed range: the ordered index is read between the
//! bounds, not from each bound to the end of the column.

use std::sync::Arc;

use rushdb_lmpg::index::IndexStep;
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg};
use rushdb_sql::execute_sql;
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use rushdb_types::index::IndexKind;
use serde_json::{json, Value};

const READINGS: i64 = 4_000;

#[test]
fn a_closed_range_reads_only_its_index_entries() {
    let lmpg = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::single());
    lmpg.run_batch(BatchTx {
        ops: (0..READINGS)
            .map(|n| BatchOp::CreateRecord {
                label: "Reading".into(),
                explicit_id: None,
                fields: vec![("n".into(), FieldChange::Set(json!(n)))],
            })
            .collect(),
    })
    .unwrap();
    let def = lmpg
        .define_index("reading_n", "Reading", "n", IndexKind::Ordered)
        .unwrap();
    while lmpg.index_step(def.id, 1_000).unwrap() != IndexStep::Finished {}
    // This binary runs one test, so the process-wide tally is this query's.
    rushdb_storage::read_accounting::enable(true);
    for (filter, expected) in [
        ("n BETWEEN 1000 AND 1039", 40),
        ("n >= 1000 AND n <= 1039", 40),
        ("n > 1000 AND n < 1039", 38),
        ("n >= 2000 AND n < 2010 AND n > 2004", 5),
    ] {
        let _ = rushdb_storage::read_accounting::take();
        let rows = execute_sql(
            &lmpg,
            &format!(r#"SELECT count(*) AS c FROM "Reading" WHERE {filter}"#),
        )
        .unwrap();
        let reads: u64 = rushdb_storage::read_accounting::take()
            .iter()
            .filter(|((_, family), _)| family == "index-entry")
            .map(|(_, count)| count)
            .sum();
        assert_eq!(
            rows[0].get("c").and_then(Value::as_i64),
            Some(expected),
            "{filter}"
        );
        // About two reads an entry and a few per scan (`>` and `<` are read
        // as `>=` and `<=`, the rows then checked exactly); each bound alone
        // covers a thousand entries or more.
        assert!(reads <= 2 * 50 + 16, "{filter}: {reads} index entries read");
    }
}
