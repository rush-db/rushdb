//! A relationship staged with resolved endpoints (`BatchOp::CreateRelationship`)
//! commits only while each endpoint is the record at that ordinal.

use std::sync::Arc;

use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::{BatchOp, BatchTx, Lmpg};
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use serde_json::json;

fn link(eng: &Lmpg, source: rushdb_lmpg::RecordRef, target: rushdb_lmpg::RecordRef) -> bool {
    eng.run_batch(BatchTx {
        ops: vec![BatchOp::CreateRelationship {
            rel_type: "KNOWS".into(),
            source,
            target,
            fields: Vec::new(),
        }],
    })
    .is_ok()
}

#[test]
fn a_relationship_to_a_replaced_record_is_refused() {
    let eng = Lmpg::new(Arc::new(Store::new_in_memory()), TenantId::single());
    let a = eng
        .create_record("P", None, vec![("n".into(), FieldChange::Set(json!(1)))])
        .unwrap();
    let b = eng
        .create_record("P", None, vec![("n".into(), FieldChange::Set(json!(2)))])
        .unwrap();
    assert!(link(&eng, a, b));
    // `b` is deleted and created again under its id: a new ordinal.
    eng.delete_record(b).unwrap();
    let again = eng
        .create_record(
            "P",
            Some(b.record_id),
            vec![("n".into(), FieldChange::Set(json!(3)))],
        )
        .unwrap();
    assert_ne!(again.ordinal, b.ordinal);
    assert!(!link(&eng, a, b), "the old ordinal is refused");
    assert!(link(&eng, a, again));
}
