//! Label-scoped schema changes: renaming a property of one label (values
//! with their types, indexes and rules follow, in one commit), removing a
//! property from one label, and required properties with defaults.

use std::sync::Arc;

use rushdb_lmpg::import::{coerce_change, ImportOptions};
use rushdb_lmpg::index::{self, IndexStep};
use rushdb_lmpg::plan::FieldChange;
use rushdb_lmpg::reconstruct::reconstruct_record;
use rushdb_lmpg::required::REQUIRED_CONFLICT;
use rushdb_lmpg::unique::UNIQUE_CONFLICT;
use rushdb_lmpg::{scrub, Lmpg, LmpgError, RecordRef};
use rushdb_storage::Store;
use rushdb_types::ids::TenantId;
use rushdb_types::index::IndexKind;
use serde_json::{json, Value};

const TENANT: TenantId = TenantId::from_ordinal(4141);

fn engine() -> Lmpg {
    Lmpg::new(Arc::new(Store::new_in_memory()), TENANT)
}

fn set(name: &str, value: Value) -> (String, FieldChange) {
    (name.into(), FieldChange::Set(value))
}

fn doc(eng: &Lmpg, record: RecordRef) -> Value {
    let view = eng.store.read_view().unwrap();
    reconstruct_record(&view, eng.tenant, record.ordinal)
        .unwrap()
        .unwrap()
}

fn assert_oracle(eng: &Lmpg) {
    let view = eng.store.read_view().unwrap();
    let violations = scrub::scrub(&view, eng.tenant).unwrap();
    assert!(violations.is_empty(), "{violations:?}");
}

fn build(eng: &Lmpg, id: u32) {
    while !matches!(
        eng.index_step(id, 100).unwrap(),
        IndexStep::Finished | IndexStep::Idle
    ) {}
}

fn refusal(result: Result<impl std::fmt::Debug, LmpgError>) -> String {
    result.expect_err("the write is refused").to_reason()
}

#[test]
fn rename_moves_one_labels_values_with_types_and_indexes() {
    let eng = engine();
    let when = coerce_change(
        "when",
        &json!("2024-05-06T07:08:09Z"),
        &ImportOptions::default(),
    )
    .unwrap()
    .unwrap();
    let mut members = Vec::new();
    for i in 0..30 {
        members.push(
            eng.create_record(
                "Member",
                None,
                vec![
                    set("code", json!(format!("m{i}"))),
                    set("year", json!(2000 + i % 5)),
                    ("joined".into(), when.clone()),
                ],
            )
            .unwrap(),
        );
    }
    let nameless = eng
        .create_record("Member", None, vec![set("year", json!(1999))])
        .unwrap();
    let other = eng
        .create_record("Team", None, vec![set("code", json!("t1"))])
        .unwrap();
    let ordered = eng
        .define_index("member_code", "Member", "code", IndexKind::Ordered)
        .unwrap();
    let unique = eng
        .define_index("member_code_unique", "Member", "code", IndexKind::Unique)
        .unwrap();
    build(&eng, ordered.id);
    build(&eng, unique.id);
    let joined_before = doc(&eng, members[0])["joined"].clone();
    let entries_before = index::entries(
        &eng.store.read_view().unwrap(),
        TENANT,
        ordered.id,
        &[],
        &[],
    )
    .unwrap()
    .len();
    assert_eq!(entries_before, 30);

    let version = eng.store.committed_version();
    let change = eng.rename_property("Member", "code", "sku").unwrap();
    assert_eq!((change.records, change.indexes), (30, 2));
    assert_eq!(
        eng.store.committed_version(),
        version + 1,
        "the rename is one commit"
    );

    let first = doc(&eng, members[0]);
    assert_eq!(first["sku"], json!("m0"));
    assert!(first.get("code").is_none(), "{first}");
    assert_eq!(first["year"], json!(2000));
    assert_eq!(
        first["joined"], joined_before,
        "other properties are untouched"
    );
    assert!(doc(&eng, nameless).get("sku").is_none());
    assert_eq!(
        doc(&eng, other)["code"],
        json!("t1"),
        "other labels keep the name"
    );

    let view = eng.store.read_view().unwrap();
    for id in [ordered.id, unique.id] {
        let def = index::by_id(&view, TENANT, id).unwrap().unwrap();
        assert_eq!(def.property, "sku");
    }
    assert_eq!(
        index::entries(&view, TENANT, ordered.id, &[], &[])
            .unwrap()
            .len(),
        30
    );
    drop(view);
    assert_oracle(&eng);

    // The unique index now guards the new name.
    let duplicate = eng.create_record("Member", None, vec![set("sku", json!("m3"))]);
    assert!(refusal(duplicate).contains(UNIQUE_CONFLICT));
    eng.create_record("Member", None, vec![set("code", json!("m3"))])
        .unwrap();

    // A typed value keeps its type under the new name.
    let change = eng.rename_property("Member", "joined", "since").unwrap();
    assert_eq!(change.indexes, 0);
    assert_eq!(doc(&eng, members[0])["since"], joined_before);
    assert_oracle(&eng);
}

#[test]
fn rename_refuses_a_taken_or_missing_name() {
    let eng = engine();
    eng.create_record("A", None, vec![set("x", json!(1)), set("y", json!(2))])
        .unwrap();
    let version = eng.store.committed_version();
    assert!(refusal(eng.rename_property("A", "x", "y")).contains("already exists"));
    assert!(matches!(
        eng.rename_property("A", "missing", "z"),
        Err(LmpgError::NotFound(_))
    ));
    assert!(eng.rename_property("A", "x", "x").is_err());
    assert_eq!(eng.store.committed_version(), version, "nothing committed");
}

#[test]
fn delete_label_property_leaves_other_labels() {
    let eng = engine();
    let a = eng
        .create_record(
            "A",
            None,
            vec![set("legacy", json!(1)), set("keep", json!(2))],
        )
        .unwrap();
    let b = eng
        .create_record("B", None, vec![set("legacy", json!(3))])
        .unwrap();
    let change = eng.delete_label_property("A", "legacy").unwrap();
    assert_eq!(change.records, 1);
    assert!(doc(&eng, a).get("legacy").is_none());
    assert_eq!(doc(&eng, a)["keep"], json!(2));
    assert_eq!(doc(&eng, b)["legacy"], json!(3));
    assert_eq!(eng.delete_label_property("A", "legacy").unwrap().records, 0);
    assert_oracle(&eng);
}

#[test]
fn required_with_default_fills_existing_and_new_records() {
    let eng = engine();
    let old = eng
        .create_record("Member", None, vec![set("name", json!("a"))])
        .unwrap();
    let set_already = eng
        .create_record(
            "Member",
            None,
            vec![set("name", json!("b")), set("tier", json!("gold"))],
        )
        .unwrap();
    let other = eng
        .create_record("Team", None, vec![set("name", json!("t"))])
        .unwrap();
    let version = eng.store.committed_version();
    let declared = eng
        .declare_required("Member", "tier", Some(&json!("basic")))
        .unwrap();
    assert_eq!(declared.filled, 1);
    assert_eq!(declared.commit_index, version + 1, "one commit");
    assert_eq!(doc(&eng, old)["tier"], json!("basic"));
    assert_eq!(doc(&eng, set_already)["tier"], json!("gold"));
    assert!(doc(&eng, other).get("tier").is_none());

    // A write without the property gets the default, on both create paths.
    let created = eng
        .create_record("Member", None, vec![set("name", json!("c"))])
        .unwrap();
    assert_eq!(doc(&eng, created)["tier"], json!("basic"));
    let batch = eng
        .run_batch(rushdb_lmpg::BatchTx {
            ops: vec![rushdb_lmpg::BatchOp::CreateRecord {
                label: "Member".into(),
                explicit_id: None,
                fields: vec![set("name", json!("d"))],
            }],
        })
        .unwrap();
    assert_eq!(doc(&eng, batch.created_records[0])["tier"], json!("basic"));
    let given = eng
        .create_record(
            "Member",
            None,
            vec![set("name", json!("e")), set("tier", json!("silver"))],
        )
        .unwrap();
    assert_eq!(doc(&eng, given)["tier"], json!("silver"));

    // Null, removal and a retype into the label without it are refused.
    let null = eng.create_record(
        "Member",
        None,
        vec![("tier".into(), FieldChange::ExplicitNull)],
    );
    assert!(refusal(null).contains(REQUIRED_CONFLICT));
    let removed = eng.update_fields(old, vec![("tier".into(), FieldChange::Delete)]);
    assert!(refusal(removed).contains(REQUIRED_CONFLICT));
    let retyped = eng.retype_record(other, "Team", "Member");
    assert!(refusal(retyped).contains(REQUIRED_CONFLICT));
    assert_eq!(doc(&eng, old)["tier"], json!("basic"));

    // Dropping the rule lifts it.
    assert!(eng.drop_required("Member", "tier").unwrap());
    assert!(!eng.drop_required("Member", "tier").unwrap());
    eng.update_fields(old, vec![("tier".into(), FieldChange::Delete)])
        .unwrap();
    assert_oracle(&eng);
}

#[test]
fn required_without_default_refuses_a_record_that_lacks_it() {
    let eng = engine();
    eng.create_record("Member", None, vec![set("email", json!("a@x"))])
        .unwrap();
    let lacking = eng
        .create_record("Member", None, vec![set("name", json!("b"))])
        .unwrap();
    let version = eng.store.committed_version();
    let refused = refusal(eng.declare_required("Member", "email", None));
    assert!(refused.contains(REQUIRED_CONFLICT), "{refused}");
    assert_eq!(eng.store.committed_version(), version);
    eng.update_fields(lacking, vec![set("email", json!("b@x"))])
        .unwrap();
    assert_eq!(
        eng.declare_required("Member", "email", None)
            .unwrap()
            .filled,
        0
    );
    let missing = eng.create_record("Member", None, vec![set("name", json!("c"))]);
    assert!(refusal(missing).contains(REQUIRED_CONFLICT));
}

#[test]
fn a_rename_carries_the_required_rule() {
    let eng = engine();
    let record = eng
        .create_record("Member", None, vec![set("tier", json!("gold"))])
        .unwrap();
    eng.declare_required("Member", "tier", Some(&json!("basic")))
        .unwrap();
    eng.rename_property("Member", "tier", "level").unwrap();
    let rules =
        rushdb_lmpg::required::rules(&eng.store.read_view().unwrap(), TENANT, None).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].property, "level");
    assert_eq!(rules[0].default, Some(json!("basic")));
    assert_eq!(doc(&eng, record)["level"], json!("gold"));
    let created = eng.create_record("Member", None, vec![]).unwrap();
    assert_eq!(doc(&eng, created)["level"], json!("basic"));
}
