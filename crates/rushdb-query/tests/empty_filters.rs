//! A filter whose values no record holds is answered from the value
//! dictionary: it matches nothing without walking the label, however many
//! records the label has. (Alone in its test binary: the walk counter is
//! process-wide.)

use std::sync::Arc;

use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::Lmpg;
use rushdb_query::document::parse_document;
use rushdb_query::{aggregate, find_records};
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use serde_json::json;

#[test]
fn a_filter_on_absent_values_does_not_walk_the_label() {
    let lmpg = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::from_ordinal(72));
    let mut batch = lmpg.begin_batch();
    let records = usize::try_from(rushdb_query::UNINDEXED_WALK_THRESHOLD).unwrap() * 2;
    for i in 0..records {
        batch.ops.push(rushdb_lmpg::BatchOp::CreateRecord {
            label: "items".into(),
            explicit_id: None,
            fields: vec![
                ("doc_id".into(), FieldChange::Set(json!(i))),
                ("tenant".into(), FieldChange::Set(json!(i % 1000))),
            ],
        });
    }
    lmpg.run_batch(batch).unwrap();
    for predicate in [
        json!({"tenant": {"$in": [-1]}}),
        json!({"tenant": -1}),
        json!({"tenant": {"$in": [-1, 5000]}}),
    ] {
        // As a plain read and with a projection, as a client sends it.
        for document in [
            json!({"labels": ["items"], "where": predicate, "limit": 100_000}),
            json!({"labels": ["items"], "where": predicate,
                "select": {"doc_id": "$record.doc_id"}, "limit": 100_000}),
        ] {
            let before = rushdb_query::unindexed_walks_total();
            let query = parse_document(&document).unwrap();
            let rows = match &query.aggregate {
                Some(agg) => aggregate(&lmpg, agg).unwrap().len(),
                None => find_records(&lmpg, &query.search).unwrap().records.len(),
            };
            assert_eq!(rows, 0, "{document}");
            assert_eq!(
                rushdb_query::unindexed_walks_total(),
                before,
                "{document} walked the label"
            );
        }
    }
}
