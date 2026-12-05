//! Label-wide statements on the wire: a DML statement answers with its
//! count whatever the body limit, a long one finishes while small writes to
//! the same label keep committing, and the label schema operations
//! (rename, label-scoped delete, required properties) and count distinct.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::*;
use rushdb_protocol::{RequestContext, RequestEnvelope};
use serde_json::{json, Value};

fn execute(node: &Node, operation: &Value) -> Result<Value, ProtocolError> {
    ProtocolExecutor::new(node, None)
        .execute(RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: None,
            context: RequestContext::default(),
            operation: serde_json::from_value(operation.clone()).unwrap(),
        })
        .map(|envelope| serde_json::to_value(envelope.response).unwrap())
}

fn statement(language: &str, statement: &str) -> Value {
    json!({"kind": "mutate", "mutation": {"kind": "statement", "language": language,
        "statement": statement}})
}

fn mutate(mutation: &Value) -> Value {
    json!({"kind": "mutate", "mutation": mutation.clone()})
}

fn sql_rows(node: &Node, sql: &str) -> Vec<Value> {
    let response = execute(
        node,
        &json!({"kind": "query", "query": {"kind": "statement", "language": "sql",
            "statement": sql}}),
    )
    .unwrap();
    response["rows"].as_array().cloned().unwrap_or_default()
}

fn sql_count(node: &Node, sql: &str) -> u64 {
    sql_rows(node, sql)[0]["c"].as_u64().unwrap()
}

fn node(configure: impl FnOnce(&mut crate::ServerConfig)) -> Node {
    let mut config = super::tests::config(false);
    config.languages.sql = true;
    config.languages.mongodb = true;
    configure(&mut config);
    Node::bootstrap(&mut config).unwrap()
}

/// `count` `Member` records with `n`, a `city` of ten and a `year`.
fn load_members(node: &Node, count: usize) {
    for start in (0..count).step_by(1_000) {
        let documents: Vec<Value> = (start..count.min(start + 1_000))
            .map(|n| json!({"n": n, "city": format!("c{}", n % 10), "year": 2000 + n % 7}))
            .collect();
        let insert = json!({"insertMany": {"collection": "Member", "documents": documents}});
        execute(node, &statement("mongo", &insert.to_string())).unwrap();
    }
}

#[test]
fn bulk_dml_answers_with_its_count_under_a_small_body_limit() {
    // 64 KiB body limit; the statements below touch ~5,000 records, whose
    // planned writes are several times that.
    let node = node(|config| config.max_request_bytes = 64 * 1024);
    load_members(&node, 5_000);
    let updated = execute(
        &node,
        &statement(
            "sql",
            r#"UPDATE "Member" SET "year" = CAST("year" AS VARCHAR)"#,
        ),
    )
    .unwrap();
    assert_eq!(updated["affected"], json!(5_000), "{updated}");
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Member" WHERE "year" = '2003'"#
        ),
        (0..5_000).filter(|n| n % 7 == 3).count() as u64
    );
    let set = json!({"updateMany": {"collection": "Member", "filter": {},
        "update": {"$set": {"flag": true}}}});
    let updated = execute(&node, &statement("mongo", &set.to_string())).unwrap();
    assert_eq!(updated["affected"], json!(5_000));
    let deleted = execute(&node, &statement("sql", r#"DELETE FROM "Member""#)).unwrap();
    assert_eq!(deleted["affected"], json!(5_000));
}

#[test]
fn a_bulk_statement_finishes_while_small_writes_keep_committing() {
    let node = node(|_| {});
    load_members(&node, 20_000);
    let stop = AtomicBool::new(false);
    let probes = AtomicU64::new(0);
    std::thread::scope(|scope| {
        // A trickle of single-record writes to the label the statements
        // read, each committing while they run.
        let writer = scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let n = probes.fetch_add(1, Ordering::SeqCst);
                execute(
                    &node,
                    &mutate(
                        &json!({"kind": "putRecord", "mode": "create", "label": "Member",
                        "properties": {"probe": n}, "options": {}}),
                    ),
                )
                .unwrap();
            }
        });
        let set = json!({"updateMany": {"collection": "Member", "filter": {},
            "update": {"$set": {"tier": "basic"}}}});
        let mongo = execute(&node, &statement("mongo", &set.to_string()));
        let sql = execute(
            &node,
            &statement("sql", r#"UPDATE "Member" SET "year" = 1"#),
        );
        let during = probes.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        let (mongo, sql) = (mongo.unwrap(), sql.unwrap());
        assert!(mongo["affected"].as_u64().unwrap() >= 20_000, "{mongo}");
        assert!(sql["affected"].as_u64().unwrap() >= 20_000, "{sql}");
        assert!(during > 0, "the writer committed while the statements ran");
    });
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Member" WHERE "n" IS NOT NULL AND "tier" = 'basic' AND "year" = 1"#
        ),
        20_000,
        "every record of the statements' snapshots was written"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one label taken through every rename and delete route in turn"
)]
fn rename_and_label_scoped_delete_on_the_wire() {
    let node = node(|_| {});
    load_members(&node, 50);
    execute(
        &node,
        &mutate(
            &json!({"kind": "putRecord", "mode": "create", "label": "Team",
            "properties": {"city": "t", "year": 1}, "options": {}}),
        ),
    )
    .unwrap();
    execute(
        &node,
        &json!({"kind": "index", "index": {"kind": "create", "definition": {
            "name": "member_city", "label": "Member", "property": "city"}}}),
    )
    .unwrap();

    let renamed = execute(
        &node,
        &statement(
            "sql",
            r#"ALTER TABLE "Member" RENAME COLUMN "city" TO "town""#,
        ),
    )
    .unwrap();
    assert_eq!(renamed["affected"], json!(50));
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Member" WHERE "town" = 'c3'"#
        ),
        5
    );
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Team" WHERE "city" = 't'"#
        ),
        1,
        "another label keeps the name"
    );
    let indexes = execute(
        &node,
        &json!({"kind": "describe", "describe": {"kind": "indexes"}}),
    )
    .unwrap()
    .to_string();
    assert!(indexes.contains("\"town\""), "{indexes}");

    let renamed = execute(
        &node,
        &mutate(
            &json!({"kind": "renameProperty", "label": "Member", "from": "town",
            "to": "city"}),
        ),
    )
    .unwrap();
    assert_eq!(renamed["affected"], json!(50));
    let taken = execute(
        &node,
        &mutate(
            &json!({"kind": "renameProperty", "label": "Member", "from": "n",
            "to": "year"}),
        ),
    )
    .unwrap_err();
    assert_eq!(taken.code, ErrorCode::Conflict, "{taken:?}");

    let deleted = execute(
        &node,
        &mutate(&json!({"kind": "deleteProperty", "name": "year", "label": "Member"})),
    )
    .unwrap();
    assert_eq!(deleted["affected"], json!(50));
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Team" WHERE "year" = 1"#
        ),
        1
    );
    let missing = execute(
        &node,
        &mutate(&json!({"kind": "deleteProperty", "name": "year", "label": "Member"})),
    )
    .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound, "{missing:?}");

    let dropped = execute(
        &node,
        &statement("sql", r#"ALTER TABLE "Member" DROP COLUMN "city""#),
    )
    .unwrap();
    assert_eq!(dropped["affected"], json!(50));
    assert!(execute(
        &node,
        &statement(
            "sql",
            r#"ALTER TABLE "Member" DROP COLUMN IF EXISTS "city""#
        ),
    )
    .is_ok());

    let set = json!({"updateMany": {"collection": "Team", "filter": {},
        "update": {"$rename": {"city": "home"}}}});
    execute(&node, &statement("mongo", &set.to_string())).unwrap();
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Team" WHERE "home" = 't'"#
        ),
        1
    );
}

#[test]
fn required_properties_and_defaults_on_the_wire() {
    let node = node(|_| {});
    load_members(&node, 20);
    let added = execute(
        &node,
        &statement(
            "sql",
            r#"ALTER TABLE "Member" ADD COLUMN "tier" TEXT NOT NULL DEFAULT 'basic'"#,
        ),
    )
    .unwrap();
    assert_eq!(added["affected"], json!(20));
    execute(
        &node,
        &statement("sql", r#"INSERT INTO "Member" ("n") VALUES (100)"#),
    )
    .unwrap();
    execute(
        &node,
        &mutate(
            &json!({"kind": "putRecord", "mode": "create", "label": "Member",
            "properties": {"n": 101}, "options": {}}),
        ),
    )
    .unwrap();
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Member" WHERE "tier" = 'basic'"#
        ),
        22
    );
    let null = execute(
        &node,
        &statement(
            "sql",
            r#"INSERT INTO "Member" ("n", "tier") VALUES (102, NULL)"#,
        ),
    )
    .unwrap_err();
    assert!(null.message.contains("required property"), "{null:?}");
    let unset = json!({"updateMany": {"collection": "Member", "filter": {"n": 1},
        "update": {"$unset": {"tier": ""}}}});
    assert!(execute(&node, &statement("mongo", &unset.to_string())).is_err());

    // SET DEFAULT changes it; DROP NOT NULL lifts the rule.
    execute(
        &node,
        &statement(
            "sql",
            r#"ALTER TABLE "Member" ALTER COLUMN "tier" SET DEFAULT 'gold'"#,
        ),
    )
    .unwrap();
    execute(
        &node,
        &statement("sql", r#"INSERT INTO "Member" ("n") VALUES (103)"#),
    )
    .unwrap();
    assert_eq!(
        sql_count(
            &node,
            r#"SELECT COUNT(*) AS c FROM "Member" WHERE "tier" = 'gold'"#
        ),
        1
    );
    execute(
        &node,
        &statement(
            "sql",
            r#"ALTER TABLE "Member" ALTER COLUMN "tier" DROP NOT NULL"#,
        ),
    )
    .unwrap();
    execute(&node, &statement("mongo", &unset.to_string())).unwrap();

    // The native operations: without a default, a record lacking it refuses.
    let refused = execute(
        &node,
        &mutate(&json!({"kind": "requireProperty", "label": "Member", "property": "email"})),
    )
    .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict, "{refused:?}");
    let required = execute(
        &node,
        &mutate(
            &json!({"kind": "requireProperty", "label": "Member", "property": "email",
            "default": "none@example.com"}),
        ),
    )
    .unwrap();
    assert_eq!(required["affected"], json!(23));
    execute(
        &node,
        &mutate(&json!({"kind": "dropRequiredProperty", "label": "Member",
            "property": "email"})),
    )
    .unwrap();
    let again = execute(
        &node,
        &mutate(&json!({"kind": "dropRequiredProperty", "label": "Member",
            "property": "email"})),
    )
    .unwrap_err();
    assert_eq!(again.code, ErrorCode::NotFound, "{again:?}");
}

#[test]
fn count_distinct_runs_on_the_server() {
    let node = node(|_| {});
    load_members(&node, 100);
    execute(
        &node,
        &mutate(
            &json!({"kind": "putRecord", "mode": "create", "label": "Member",
            "properties": {"n": 1000, "city": null}, "options": {}}),
        ),
    )
    .unwrap();
    let query = |select: Value, group_by: Option<Value>| {
        let mut query = json!({"labels": ["Member"], "select": select});
        if let Some(group_by) = group_by {
            query["groupBy"] = group_by;
        }
        execute(
            &node,
            &json!({"kind": "query", "query": {"kind": "records", "query": query}}),
        )
        .unwrap()["rows"]
            .clone()
    };
    let rows = query(
        json!({"cities": {"$count": "$record.city", "$distinct": true},
            "all": {"$count": "$record.city"}}),
        None,
    );
    assert_eq!(rows[0]["cities"], json!(10), "{rows}");
    assert!(
        rows[0]["all"].as_u64().unwrap() >= 100,
        "a plain count keeps counting values: {rows}"
    );
    let rows = query(
        json!({"cities": {"$count": "$record.city", "$distinct": true}}),
        Some(json!(["$record.year"])),
    );
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 8, "seven years and the record without one");
    for row in rows {
        let expected = if row["year"].is_number() { 10 } else { 0 };
        assert_eq!(row["cities"], json!(expected), "{row}");
    }
    assert_eq!(
        sql_count(&node, r#"SELECT COUNT(DISTINCT "city") AS c FROM "Member""#),
        10
    );
}

#[test]
fn a_text_index_follows_a_rename() {
    let node = node(|_| {});
    for (title, body) in [("graph basics", "x"), ("vector notes", "graph")] {
        execute(
            &node,
            &mutate(
                &json!({"kind": "putRecord", "mode": "create", "label": "Doc",
                "properties": {"title": title, "body": body}, "options": {}}),
            ),
        )
        .unwrap();
    }
    let index = json!({"createIndex": {"collection": "Doc", "property": "title",
        "kind": "text", "name": "doc_titles", "consistency": "eventual"}});
    execute(&node, &statement("mongo", &index.to_string())).unwrap();
    while node.step_index_builds(std::time::Duration::from_secs(5)) > 0 {}
    let search = |node: &Node| {
        node.apply_text_indexes(std::time::Duration::from_secs(5));
        let response = execute(
            node,
            &json!({"kind": "query", "query": {"kind": "text", "index": "doc_titles",
                "query": "graph"}}),
        )
        .unwrap();
        response["total"].as_u64().unwrap()
    };
    assert_eq!(search(&node), 1, "only the title is indexed");
    execute(
        &node,
        &mutate(
            &json!({"kind": "renameProperty", "label": "Doc", "from": "title",
            "to": "heading"}),
        ),
    )
    .unwrap();
    assert_eq!(search(&node), 1, "the index reads the renamed property");
    execute(
        &node,
        &mutate(
            &json!({"kind": "putRecord", "mode": "create", "label": "Doc",
            "properties": {"heading": "graph theory", "title": "unindexed graph"},
            "options": {}}),
        ),
    )
    .unwrap();
    assert_eq!(
        search(&node),
        2,
        "a new record is indexed by its new name only"
    );
}

#[test]
fn a_distinct_alias_count_counts_each_related_record_once_per_group() {
    let node = node(|_| {});
    let create = |label: &str, properties: Value| {
        let response = execute(
            &node,
            &mutate(
                &json!({"kind": "putRecord", "mode": "create", "label": label,
                "properties": properties, "options": {}}),
            ),
        )
        .unwrap();
        response["record"]["id"].as_str().unwrap().to_owned()
    };
    let (a, b) = (
        create("Team", json!({"name": "a"})),
        create("Team", json!({"name": "b"})),
    );
    let pairs: Vec<Value> = [&a, &a, &b, &a]
        .iter()
        .map(|team| json!({"sourceId": create("Member", json!({"year": 1})), "targetId": team}))
        .collect();
    execute(
        &node,
        &mutate(
            &json!({"kind": "linkRecordsPairs", "command": {"relationType": "IN",
            "pairs": pairs}}),
        ),
    )
    .unwrap();
    let rows = execute(
        &node,
        &json!({"kind": "query", "query": {"kind": "records", "query": {
            "labels": ["Member"], "predicate": {"Team": {"$alias": "$t"}},
            "select": {"teams": {"$count": "$t", "$distinct": true},
                "links": {"$count": "$t"}},
            "groupBy": ["$record.year"]}}}),
    )
    .unwrap()["rows"]
        .clone();
    assert_eq!(rows[0]["teams"], json!(2), "{rows}");
    assert_eq!(rows[0]["links"], json!(4), "{rows}");
}

#[test]
fn a_write_behind_a_held_tenant_gets_a_retryable_error_after_the_wait_limit() {
    let node = node(|config| config.resources.held_commits_wait_ms = 100);
    let lmpg = node.scope().lmpg();
    let refused = lmpg
        .with_writes_held(|| {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        execute(
                            &node,
                            &mutate(&json!({"kind": "putRecord", "mode": "create",
                                "label": "Member", "properties": {"n": 1}, "options": {}})),
                        )
                    })
                    .join()
                    .unwrap()
            })
        })
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ResourceExhausted, "{refused:?}");
    assert!(refused.retryable, "{refused:?}");
    assert!(
        refused.message.contains("held-commits-wait-ms"),
        "{refused:?}"
    );
    let records = execute(
        &node,
        &json!({"kind": "query", "query": {"kind": "records",
            "query": {"labels": ["Member"]}}}),
    )
    .unwrap();
    assert_eq!(records["total"], json!(0), "nothing was written: {records}");
}
