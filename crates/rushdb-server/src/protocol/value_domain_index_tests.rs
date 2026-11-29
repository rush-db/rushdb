use super::*;
use rushdb_lmpg::plan::FieldChange;

#[test]
fn value_domain_index_matches_scan_and_falls_back_for_arrays() {
    use rushdb_protocol::PropertyValuesMode;
    let mut cfg = crate::ServerConfig::default();
    let node = Node::bootstrap(&mut cfg).unwrap();
    let lmpg = node.scope().lmpg();
    let set = |k: &str, v: serde_json::Value| (k.to_string(), FieldChange::Set(v));
    lmpg.create_record(
        "P",
        None,
        vec![
            set("n", serde_json::json!(1)),
            set("s", serde_json::json!("a")),
            set("arr", serde_json::json!([1, 2])),
        ],
    )
    .unwrap();
    lmpg.create_record(
        "P",
        None,
        vec![
            set("n", serde_json::json!(2)),
            set("s", serde_json::json!("b")),
        ],
    )
    .unwrap();
    lmpg.create_record(
        "P",
        None,
        vec![
            set("n", serde_json::json!(2.5)),
            set("s", serde_json::json!("a")),
        ],
    )
    .unwrap();
    lmpg.create_record(
        "P",
        None,
        vec![("nv".to_string(), FieldChange::ExplicitNull)],
    )
    .unwrap();

    let call = |property: &str, mode: PropertyValuesMode, labels: Vec<String>| {
        let Response::PropertyValues {
            distinct_count,
            min,
            max,
            ..
        } = ProtocolExecutor::new(&node, None)
            .execute(RequestEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: None,
                context: rushdb_protocol::RequestContext::default(),
                operation: Operation::Query {
                    query: Query::PropertyValues {
                        property: property.to_string(),
                        query: QueryDocument {
                            labels,
                            ..Default::default()
                        },
                        mode: Some(mode),
                        limit: None,
                        search: None,
                    },
                },
            })
            .unwrap()
            .response
        else {
            panic!("expected propertyValues response")
        };
        (
            distinct_count.unwrap_or(0),
            min.and_then(|v| v.as_f64()),
            max.and_then(|v| v.as_f64()),
        )
    };
    for property in ["n", "s", "arr", "nv"] {
        for mode in [PropertyValuesMode::Count, PropertyValuesMode::Range] {
            let indexed = call(property, mode, Vec::new());
            let scanned = call(property, mode, vec!["P".to_string()]);
            assert_eq!(indexed, scanned, "{property} {mode:?}");
        }
    }
    assert_eq!(call("n", PropertyValuesMode::Count, Vec::new()).0, 3);
    assert_eq!(
        call("n", PropertyValuesMode::Range, Vec::new()),
        (3, Some(1.0), Some(2.5))
    );
    assert_eq!(call("nv", PropertyValuesMode::Count, Vec::new()).0, 1);
    // An array counts its elements, as the value dictionary does.
    assert_eq!(call("arr", PropertyValuesMode::Count, Vec::new()).0, 2);
}

#[test]
fn values_mode_returns_values_of_a_mixed_case_property() {
    use rushdb_protocol::PropertyValuesMode;
    let mut cfg = crate::ServerConfig::default();
    let node = Node::bootstrap(&mut cfg).unwrap();
    let lmpg = node.scope().lmpg();
    for grade in ["K", "9", "K"] {
        lmpg.create_record(
            "School",
            None,
            vec![(
                "Low Grade".to_string(),
                FieldChange::Set(serde_json::json!(grade)),
            )],
        )
        .unwrap();
    }
    let values = |property: &str, labels: Vec<String>| {
        let Response::PropertyValues {
            values,
            distinct_count,
            ..
        } = ProtocolExecutor::new(&node, None)
            .execute(RequestEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: None,
                context: rushdb_protocol::RequestContext::default(),
                operation: Operation::Query {
                    query: Query::PropertyValues {
                        property: property.to_string(),
                        query: QueryDocument {
                            labels,
                            ..Default::default()
                        },
                        mode: Some(PropertyValuesMode::Values),
                        limit: None,
                        search: None,
                    },
                },
            })
            .unwrap()
            .response
        else {
            panic!("expected propertyValues response")
        };
        let mut values: Vec<String> = values
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        values.sort();
        (values, distinct_count)
    };
    let expected = (vec!["9".to_string(), "K".to_string()], Some(2));
    assert_eq!(values("Low Grade", Vec::new()), expected);
    assert_eq!(values("Low Grade", vec!["School".to_string()]), expected);
    assert_eq!(values("low_grade", vec!["School".to_string()]), expected);
}

#[test]
fn values_mode_renders_datetimes_by_their_own_definition() {
    use rushdb_protocol::PropertyValuesMode;
    let mut cfg = crate::ServerConfig::default();
    let node = Node::bootstrap(&mut cfg).unwrap();
    let run = |operation: Operation| {
        ProtocolExecutor::new(&node, None)
            .execute(RequestEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request_id: None,
                context: rushdb_protocol::RequestContext::default(),
                operation,
            })
            .unwrap()
            .response
    };
    // The same name is a string on one label (not a parseable datetime)
    // and a datetime on another, the first definition being the string.
    for (label, created) in [("Comment", "2010-07-19 19:15:52.0"), ("Vote", "2010-07-19")] {
        run(Operation::Ingest {
            ingest: rushdb_protocol::Ingest::Documents {
                label: Some(label.to_string()),
                documents: serde_json::json!([{ "CreationDate": created }]),
                options: serde_json::json!({ "suggestTypes": true }),
            },
        });
    }
    let Response::PropertyValues { values, .. } = run(Operation::Query {
        query: Query::PropertyValues {
            property: "CreationDate".to_string(),
            query: QueryDocument {
                labels: vec!["Vote".to_string()],
                ..Default::default()
            },
            mode: Some(PropertyValuesMode::Values),
            limit: None,
            search: None,
        },
    }) else {
        panic!("expected propertyValues response")
    };
    assert_eq!(values, vec![serde_json::json!("2010-07-19")]);
}

#[test]
fn values_range_preserves_large_integer_ordering() {
    let low = serde_json::Value::Number(9_007_199_254_740_992i64.into());
    let high = serde_json::Value::Number(9_007_199_254_740_993i64.into());
    let (min, max) = values_range(&[high.clone(), low.clone()]);
    assert_eq!(min, Some(low));
    assert_eq!(max, Some(high));
}
