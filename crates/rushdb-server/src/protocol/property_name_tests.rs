//! Reserved names are the ones written with a leading `__`, not every name
//! whose normalized form starts with `__`: spreadsheet columns such as
//! `% Return Rate` or `$ VALUE` are ordinary properties, while `__Measure`
//! stays refused.

use super::*;
use rushdb_protocol::{CsvParseConfig, PropertyValuesMode, RequestContext, RequestEnvelope};
use serde_json::Value as Json;

fn try_execute(node: &Node, operation: Operation) -> Result<Response, ProtocolError> {
    ProtocolExecutor::new(node, None)
        .execute(RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: None,
            context: RequestContext {
                scope: None,
                deadline_ms: None,
                ..Default::default()
            },
            operation,
        })
        .map(|envelope| envelope.response)
}

fn ingest(label: &str, documents: serde_json::Value) -> Operation {
    Operation::Ingest {
        ingest: Ingest::Documents {
            label: Some(label.into()),
            documents,
            options: serde_json::json!({}),
        },
    }
}

fn records(
    node: &Node,
    predicate: serde_json::Value,
    order: Option<serde_json::Value>,
) -> Vec<Json> {
    match try_execute(
        node,
        Operation::Query {
            query: Query::Records {
                query: QueryDocument {
                    labels: vec!["Unit".into()],
                    predicate,
                    order,
                    ..QueryDocument::default()
                },
            },
        },
    )
    .unwrap()
    {
        Response::Records { records, .. } => records,
        other => panic!("expected records, got {other:?}"),
    }
}

#[test]
fn columns_led_by_punctuation_load_read_filter_and_sort() {
    let node = Node::bootstrap(&mut super::tests::config(false)).unwrap();
    let ingested = try_execute(
        &node,
        ingest(
            "Unit",
            serde_json::json!([
                { "% Return Rate": 0.25, "$ VALUE": 100, "% change": -3, "% marine": "yes" },
                { "% Return Rate": 0.5, "$ VALUE": 200, "% change": 4, "% marine": "no" }
            ]),
        ),
    )
    .unwrap();
    assert!(
        matches!(ingested, Response::Ingested { count: 2, .. }),
        "{ingested:?}"
    );

    let all = records(&node, serde_json::json!({}), None);
    assert_eq!(all.len(), 2);
    for record in &all {
        let properties = record["properties"].as_object().unwrap();
        for name in ["% Return Rate", "$ VALUE", "% change", "% marine"] {
            assert!(properties.contains_key(name), "{name} missing: {record}");
        }
    }

    let filtered = records(&node, serde_json::json!({ "% change": 4 }), None);
    assert_eq!(filtered.len(), 1, "{filtered:?}");
    assert_eq!(filtered[0]["properties"]["$ VALUE"], 200);

    let sorted = records(
        &node,
        serde_json::json!({}),
        Some(serde_json::json!({ "% Return Rate": "desc" })),
    );
    let rates: Vec<&Json> = sorted
        .iter()
        .map(|record| &record["properties"]["% Return Rate"])
        .collect();
    assert_eq!(rates, [&serde_json::json!(0.5), &serde_json::json!(0.25)]);
}

#[test]
fn csv_columns_led_by_punctuation_load() {
    let node = Node::bootstrap(&mut super::tests::config(false)).unwrap();
    let ingested = try_execute(
        &node,
        Operation::Ingest {
            ingest: Ingest::Csv {
                label: "Unit".into(),
                data: "% Return Rate,$ VALUE,% change\n0.25,100,-3\n".into(),
                parse_config: CsvParseConfig::default(),
                options: serde_json::json!({ "suggestTypes": true }),
                vectors: Vec::new(),
            },
        },
    )
    .unwrap();
    assert!(
        matches!(ingested, Response::Ingested { count: 1, .. }),
        "{ingested:?}"
    );
    let stored = records(&node, serde_json::json!({}), None);
    assert_eq!(
        stored[0]["properties"]["_%_Return_Rate"], 0.25,
        "{stored:?}"
    );
    assert_eq!(stored[0]["properties"]["_$_VALUE"], 100, "{stored:?}");
}

#[test]
fn a_column_written_with_two_underscores_is_refused_and_nothing_is_written() {
    let node = Node::bootstrap(&mut super::tests::config(false)).unwrap();
    let error = try_execute(
        &node,
        ingest(
            "Unit",
            serde_json::json!([
                { "% change": 1 },
                { "% change": 2, "__Measure": "x" }
            ]),
        ),
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    assert!(error.message.contains("__Measure"), "{error:?}");
    assert!(records(&node, serde_json::json!({}), None).is_empty());
}

#[test]
fn a_name_normalizing_to_a_system_field_is_refused() {
    let node = Node::bootstrap(&mut super::tests::config(false)).unwrap();
    for name in ["% id", "$ label"] {
        let error = try_execute(
            &node,
            ingest("Unit", serde_json::json!([{ "% change": 1, name: "x" }])),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
        assert!(error.message.contains(name), "{error:?}");
    }
    assert!(records(&node, serde_json::json!({}), None).is_empty());
}

#[test]
fn columns_led_by_punctuation_aggregate_group_and_list_values() {
    let node = Node::bootstrap(&mut super::tests::config(false)).unwrap();
    try_execute(
        &node,
        ingest(
            "Unit",
            serde_json::json!([
                { "% change": -3, "% marine": "yes" },
                { "% change": 4, "% marine": "no" },
                { "% change": 5, "% marine": "no" }
            ]),
        ),
    )
    .unwrap();
    let rows = |select: Json, group_by: Json| match try_execute(
        &node,
        serde_json::from_value(serde_json::json!({
            "kind": "query",
            "query": { "kind": "records", "query": {
                "labels": ["Unit"], "select": select, "groupBy": group_by
            }}
        }))
        .unwrap(),
    )
    .unwrap()
    {
        Response::Rows { rows, .. } => rows,
        other => panic!("expected rows, got {other:?}"),
    };

    let total = rows(
        serde_json::json!({ "total": { "$sum": "$record.% change" } }),
        serde_json::json!([]),
    );
    assert_eq!(total, [serde_json::json!({ "total": 6.0 })]);

    let groups = rows(
        serde_json::json!({ "n": { "$count": "*" } }),
        serde_json::json!(["$record.% marine"]),
    );
    let mut counts: Vec<(String, Json)> = groups
        .iter()
        .map(|row| {
            (
                row["% marine"].as_str().unwrap_or_default().to_owned(),
                row["n"].clone(),
            )
        })
        .collect();
    counts.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        counts,
        [
            ("no".to_owned(), serde_json::json!(2)),
            ("yes".to_owned(), serde_json::json!(1))
        ],
        "{groups:?}"
    );

    let Response::PropertyValues { values, .. } = try_execute(
        &node,
        Operation::Query {
            query: Query::PropertyValues {
                property: "% marine".into(),
                query: QueryDocument {
                    labels: vec!["Unit".into()],
                    ..QueryDocument::default()
                },
                mode: Some(PropertyValuesMode::Values),
                limit: None,
                search: None,
            },
        },
    )
    .unwrap() else {
        panic!("expected property values");
    };
    let mut values = values;
    values.sort_by_key(ToString::to_string);
    assert_eq!(values, [serde_json::json!("no"), serde_json::json!("yes")]);
}
