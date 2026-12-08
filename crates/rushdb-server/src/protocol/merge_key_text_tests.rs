//! Merge keys are compared and stored exactly as sent: a property named in
//! `mergeBy` is never type-suggested, so two different strings are two
//! records even when they write the same instant or time. A key stored typed
//! by an earlier release still matches its canonical text.

use super::transaction_reference_tests::run;
use super::*;
use serde_json::{json, Value};

fn node() -> Node {
    Node::bootstrap(&mut super::tests::config(false)).unwrap()
}

const IDS: [&str; 4] = [
    "2024-05-01T00:00:00Z",
    "2024-05-01T00:00:00.000Z",
    "10:30",
    "10:30:00",
];

fn ingest(node: &Node, label: &str, documents: &Value, options: &Value) {
    run(
        node,
        &json!({"kind": "ingest", "ingest": {"kind": "documents", "label": label,
            "documents": documents, "options": options}}),
    )
    .unwrap_or_else(|error| panic!("ingest {documents}: {error:?}"));
}

fn upsert() -> Value {
    json!({"mergeBy": ["external_id"], "mergeStrategy": "rewrite"})
}

fn records(node: &Node, query: &Value) -> Vec<Value> {
    let response = run(
        node,
        &json!({"kind": "query", "query": {"kind": "records", "query": query}}),
    )
    .unwrap();
    response["records"].as_array().cloned().unwrap_or_default()
}

/// `external_id` → `(properties, propertyTypes)` of every record of `label`.
fn by_id(node: &Node, label: &str) -> std::collections::BTreeMap<String, (Value, Value)> {
    records(node, &json!({"labels": [label]}))
        .into_iter()
        .map(|record| {
            (
                record["properties"]["external_id"]
                    .as_str()
                    .unwrap_or_else(|| panic!("external_id is not text: {record}"))
                    .to_owned(),
                (
                    record["properties"].clone(),
                    record["propertyTypes"].clone(),
                ),
            )
        })
        .collect()
}

fn assert_kept(node: &Node, label: &str, expected: &[(&str, i64)]) {
    let stored = by_id(node, label);
    assert_eq!(stored.len(), expected.len(), "{stored:?}");
    for (id, n) in expected {
        let (properties, types) = stored
            .get(*id)
            .unwrap_or_else(|| panic!("no record keyed {id}: {stored:?}"));
        assert_eq!(properties["n"], json!(n), "{id}: {properties}");
        assert_eq!(types["external_id"], "string", "{id}: {types}");
        assert_eq!(types["created"], "datetime", "{id}: {types}");
    }
}

#[test]
fn distinct_text_keys_are_distinct_records_one_request_per_document() {
    let node = node();
    for (n, id) in IDS.iter().enumerate() {
        ingest(
            &node,
            "F",
            &json!({"external_id": id, "n": n, "created": "2024-05-01T08:00:00Z"}),
            &upsert(),
        );
    }
    assert_kept(
        &node,
        "F",
        &[(IDS[0], 0), (IDS[1], 1), (IDS[2], 2), (IDS[3], 3)],
    );

    // Resending every key updates its own record.
    for (n, id) in IDS.iter().enumerate() {
        ingest(
            &node,
            "F",
            &json!({"external_id": id, "n": n + 10, "created": "2024-05-01T08:00:00Z"}),
            &upsert(),
        );
    }
    assert_kept(
        &node,
        "F",
        &[(IDS[0], 10), (IDS[1], 11), (IDS[2], 12), (IDS[3], 13)],
    );

    // A filter on the key compares text with text.
    for id in ["10:30", "10:30:00"] {
        let found = records(
            &node,
            &json!({"labels": ["F"], "predicate": {"external_id": {"$in": [id]}}}),
        );
        assert_eq!(found.len(), 1, "{id}: {found:?}");
        assert_eq!(found[0]["properties"]["external_id"], id);
        let found = records(
            &node,
            &json!({"labels": ["F"], "predicate": {"external_id": id}}),
        );
        assert_eq!(found.len(), 1, "{id}: {found:?}");
    }
}

#[test]
fn distinct_text_keys_are_distinct_records_in_one_request() {
    let node = node();
    let documents: Vec<Value> = IDS
        .iter()
        .enumerate()
        .map(|(n, id)| json!({"external_id": id, "n": n, "created": "2024-05-01T08:00:00Z"}))
        // A repeated key in the same request updates the record it made.
        .chain(std::iter::once(
            json!({"external_id": IDS[2], "n": 7, "created": "2024-05-01T08:00:00Z"}),
        ))
        .collect();
    ingest(&node, "F", &Value::Array(documents), &upsert());
    assert_kept(
        &node,
        "F",
        &[(IDS[0], 0), (IDS[1], 1), (IDS[2], 7), (IDS[3], 3)],
    );
}

#[test]
fn every_write_path_keeps_a_merge_key_as_text() {
    let node = node();
    let put = |properties: Value, options: Value, label: Option<&str>| {
        let mut mutation = json!({"kind": "putRecord", "mode": "create",
            "properties": properties, "options": options});
        if let Some(label) = label {
            mutation["label"] = json!(label);
        }
        run(&node, &json!({"kind": "mutate", "mutation": mutation}))
            .unwrap_or_else(|error| panic!("{mutation}: {error:?}"))
    };
    let keyed = json!({"mergeBy": ["external_id"]});
    // A create, then an upsert of the same key and of its canonical twin.
    put(
        json!({"external_id": "10:30", "n": 1, "created": "2024-05-01T08:00:00Z"}),
        keyed.clone(),
        Some("P"),
    );
    put(
        json!({"external_id": "10:30", "n": 2, "created": "2024-05-01T08:00:00Z"}),
        keyed.clone(),
        Some("P"),
    );
    put(
        json!({"external_id": "10:30:00", "n": 3, "created": "2024-05-01T08:00:00Z"}),
        keyed.clone(),
        Some("P"),
    );
    assert_kept(&node, "P", &[("10:30", 2), ("10:30:00", 3)]);

    // The label-less upsert finds the text key and only that one.
    let updated = put(
        json!({"external_id": "10:30", "n": 4, "created": "2024-05-01T08:00:00Z"}),
        keyed.clone(),
        None,
    );
    assert_eq!(updated["record"]["properties"]["external_id"], "10:30");
    assert_kept(&node, "P", &[("10:30", 4), ("10:30:00", 3)]);

    // A transaction create keeps it as text too.
    let begun = run(
        &node,
        &json!({"kind": "transaction", "transaction": {"kind": "begin"}}),
    )
    .unwrap();
    let tx = begun["transactionId"].as_str().unwrap();
    run(
        &node,
        &json!({"kind": "transaction", "transaction": {"kind": "stage", "transactionId": tx,
            "mutation": {"kind": "createRecord", "label": "T", "options": keyed,
                "properties": {"external_id": "2024-05-01", "n": 1,
                    "created": "2024-05-01T08:00:00Z"}}}}),
    )
    .unwrap();
    run(
        &node,
        &json!({"kind": "transaction", "transaction": {"kind": "commit", "transactionId": tx}}),
    )
    .unwrap();
    assert_kept(&node, "T", &[("2024-05-01", 1)]);
}

#[test]
fn csv_merge_key_columns_stay_text_even_under_dynamic_typing() {
    let node = node();
    let data = "external_id,amount,created\n\
                00123,1,2024-05-01T08:00:00Z\n\
                0123,2,2024-05-01T08:00:00Z\n\
                2024-05-01,3,2024-05-01T08:00:00Z\n\
                10:30,4,2024-05-01T08:00:00Z\n";
    for (label, parse_config) in [("C", json!({})), ("D", json!({"dynamicTyping": true}))] {
        run(
            &node,
            &json!({"kind": "ingest", "ingest": {"kind": "csv", "label": label, "data": data,
                "parseConfig": parse_config, "options": {"mergeBy": ["external_id"]}}}),
        )
        .unwrap();
        let stored = by_id(&node, label);
        assert_eq!(
            stored.keys().cloned().collect::<Vec<_>>(),
            ["00123", "0123", "10:30", "2024-05-01"],
            "{label}"
        );
        for (id, (properties, types)) in &stored {
            assert_eq!(types["external_id"], "string", "{label} {id}");
            assert!(
                properties["amount"].is_number(),
                "{label} {id}: {properties}"
            );
            assert_eq!(types["created"], "datetime", "{label} {id}");
        }
    }
}

#[test]
fn a_key_stored_typed_by_an_earlier_release_matches_its_canonical_text() {
    let node = node();
    // Without `mergeBy` the key is typed, as every release before 3.0.18
    // typed a merge key.
    ingest(
        &node,
        "F",
        &json!([{"external_id": "2024-05-01T00:00:00Z", "n": 1},
            {"external_id": "10:30:00", "n": 2}]),
        &json!({}),
    );
    let before = records(&node, &json!({"labels": ["F"]}));
    assert!(
        before
            .iter()
            .all(|record| record["propertyTypes"]["external_id"] != "string"),
        "{before:?}"
    );

    // The canonical text finds the record and the rewrite stores it as text;
    // another spelling of the same instant is a record of its own.
    for (id, n) in [
        ("2024-05-01T00:00:00Z", 3),
        ("10:30:00", 4),
        ("2024-05-01T00:00:00.000Z", 5),
    ] {
        ingest(&node, "F", &json!({"external_id": id, "n": n}), &upsert());
    }
    let stored = by_id(&node, "F");
    assert_eq!(stored.len(), 3, "{stored:?}");
    for (id, n) in [
        ("2024-05-01T00:00:00Z", 3),
        ("10:30:00", 4),
        ("2024-05-01T00:00:00.000Z", 5),
    ] {
        let (properties, types) = &stored[id];
        assert_eq!(properties["n"], json!(n), "{id}");
        assert_eq!(types["external_id"], "string", "{id}");
    }
}

#[test]
fn the_all_keys_mode_still_types_every_property() {
    let node = node();
    for _ in 0..2 {
        ingest(
            &node,
            "A",
            &json!({"external_id": "10:30", "n": 1}),
            &json!({"mergeBy": []}),
        );
    }
    let stored = records(&node, &json!({"labels": ["A"]}));
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert_eq!(stored[0]["propertyTypes"]["external_id"], "localtime");
}
