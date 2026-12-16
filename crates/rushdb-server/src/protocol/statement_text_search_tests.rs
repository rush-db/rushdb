//! Text indexes are searchable from every statement language, through the
//! node's one set of text indexes: SQL's `text_search` table function.

use super::*;
use rushdb_protocol::{RequestContext, RequestEnvelope, StatementLanguage};

fn run(node: &Node, operation: Operation) -> Result<Response, ProtocolError> {
    ProtocolExecutor::new(node, None)
        .execute(RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: None,
            context: RequestContext::default(),
            operation,
        })
        .map(|envelope| envelope.response)
}

fn mutate(node: &Node, language: StatementLanguage, statement: &str) {
    run(
        node,
        Operation::Mutate {
            mutation: Mutation::Statement {
                language,
                statement: statement.into(),
                parameters: None,
            },
        },
    )
    .unwrap();
}

/// Rows of a read statement.
fn rows(node: &Node, language: StatementLanguage, statement: &str) -> Vec<serde_json::Value> {
    match run(
        node,
        Operation::Query {
            query: Query::Statement {
                language,
                statement: statement.into(),
                parameters: None,
            },
        },
    ) {
        Ok(Response::Rows { rows, .. }) => rows,
        other => panic!("{language:?} `{statement}`: {other:?}"),
    }
}

/// Articles with `immediate` text indexes on `title` and on every string.
fn articles() -> Node {
    let mut cfg = super::tests::config(false);
    cfg.languages.sql = true;
    cfg.languages.mongodb = true;
    cfg.languages.cypher = true;
    cfg.languages.gql = true;
    let node = Node::bootstrap(&mut cfg).unwrap();
    for (title, body) in [
        ("Graph databases", "nodes and edges in a graph"),
        ("Cooking pasta", "boil water, add salt"),
        ("Database internals", "storage engines and a graph of pages"),
    ] {
        node.scope()
            .create_record(
                "Article",
                &serde_json::json!({ "title": title, "body": body }),
                &[],
                &serde_json::json!({}),
            )
            .unwrap();
    }
    mutate(
        &node,
        StatementLanguage::Sql,
        "CREATE INDEX titles ON Article(title) USING TEXT IMMEDIATE",
    );
    mutate(
        &node,
        StatementLanguage::Mongo,
        r#"{"createIndex": {"collection": "Article", "property": "*", "kind": "text", "name": "everything", "consistency": "immediate"}}"#,
    );
    while node.step_index_builds(std::time::Duration::from_secs(5)) > 0 {}
    node
}

fn titles(rows: &[serde_json::Value]) -> Vec<&str> {
    rows.iter()
        .map(|row| row["title"].as_str().unwrap())
        .collect()
}

#[test]
fn sql_text_search_joins_ranked_hits_to_records() {
    let node = articles();
    let found = rows(
        &node,
        StatementLanguage::Sql,
        "SELECT a.title, t.score FROM text_search('everything', 'graph', 10) AS t \
         JOIN article a ON a.__id = t.id ORDER BY t.score DESC, a.title",
    );
    assert_eq!(
        titles(&found),
        vec!["Graph databases", "Database internals"]
    );
    assert!(found[0]["score"].as_f64().unwrap() >= found[1]["score"].as_f64().unwrap());

    // A property index sees only that property (the other article mentions
    // "graph" in its body); the limit defaults to 10.
    let found = rows(
        &node,
        StatementLanguage::Sql,
        "SELECT a.title FROM text_search('titles', 'graph') AS t JOIN article a ON a.__id = t.id",
    );
    assert_eq!(titles(&found), vec!["Graph databases"]);

    // Options reach the index: every term, or the exact phrase.
    let all_terms = rows(
        &node,
        StatementLanguage::Sql,
        r#"SELECT count(*) AS n FROM text_search('everything', 'graph storage', 10, '{"allTerms": true}')"#,
    );
    assert_eq!(all_terms[0]["n"], 1);
    let phrase = rows(
        &node,
        StatementLanguage::Sql,
        r#"SELECT count(*) AS n FROM text_search('everything', 'edges nodes', 10, '{"phrase": true}')"#,
    );
    assert_eq!(phrase[0]["n"], 0);
}

#[test]
fn sql_text_search_reports_bad_calls() {
    let node = articles();
    for (statement, expected) in [
        (
            "SELECT * FROM text_search('missing', 'graph')",
            "unknown text index `missing`",
        ),
        (
            "SELECT * FROM text_search('titles')",
            "takes 2 to 4 arguments",
        ),
        (
            "SELECT * FROM text_search('titles', 'graph', -1)",
            "must not be negative",
        ),
        (
            r#"SELECT * FROM text_search('titles', 'graph', 5, '{"fuzzy": true}')"#,
            "unknown text_search option `fuzzy`",
        ),
    ] {
        let error = run(
            &node,
            Operation::Query {
                query: Query::Statement {
                    language: StatementLanguage::Sql,
                    statement: statement.into(),
                    parameters: None,
                },
            },
        )
        .expect_err(statement);
        assert!(error.message.contains(expected), "{statement}: {error:?}");
    }
}

#[test]
fn cypher_and_gql_filter_and_rank_with_text_functions() {
    let node = articles();
    for language in [StatementLanguage::Cypher, StatementLanguage::Gql] {
        // A boolean filter on a property index.
        let found = rows(
            &node,
            language,
            "MATCH (a:Article) WHERE text_match(a.title, 'graph') RETURN a.title AS title",
        );
        assert_eq!(titles(&found), vec!["Graph databases"], "{language:?}");
        // Ranked top-k on the whole-record index: `*` names it.
        let ranked = rows(
            &node,
            language,
            "MATCH (a:Article) RETURN a.title AS title, text_score(a.`*`, 'graph') AS score \
             ORDER BY text_score(a.`*`, 'graph') DESC LIMIT 2",
        );
        assert_eq!(
            titles(&ranked),
            vec!["Graph databases", "Database internals"],
            "{language:?}: {ranked:?}"
        );
        assert!(ranked[0]["score"].as_f64().unwrap() > 0.0, "{language:?}");
    }
}

#[test]
fn a_text_function_needs_an_index_and_a_parsable_query() {
    let node = articles();
    // `body` has no index of its own (only the `*` one covers it).
    for (statement, expected) in [
        (
            "MATCH (a:Article) WHERE text_match(a.body, 'graph') RETURN a.title AS title",
            "needs a text index on 'body'",
        ),
        (
            "MATCH (a:Article) WHERE text_match(a.title, 'title:(') RETURN a",
            "text search failed",
        ),
    ] {
        let error = run(
            &node,
            Operation::Query {
                query: Query::Statement {
                    language: StatementLanguage::Cypher,
                    statement: statement.into(),
                    parameters: None,
                },
            },
        )
        .expect_err(statement);
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
        assert!(error.message.contains(expected), "{statement}: {error:?}");
    }
}

/// One `immediate` text index on `Doc`, for Mongo's one-per-collection rule.
fn documents() -> Node {
    let node = articles();
    for (title, year) in [
        ("graph basics", 2019),
        ("graph graph graph", 2022),
        ("cooking", 2023),
    ] {
        node.scope()
            .create_record(
                "Doc",
                &serde_json::json!({ "title": title, "year": year }),
                &[],
                &serde_json::json!({}),
            )
            .unwrap();
    }
    mutate(
        &node,
        StatementLanguage::Mongo,
        r#"{"createIndex": {"collection": "Doc", "property": "title", "kind": "text", "name": "doc_titles", "consistency": "immediate"}}"#,
    );
    while node.step_index_builds(std::time::Duration::from_secs(5)) > 0 {}
    node
}

#[test]
fn mongo_text_filters_scores_and_sorts() {
    let node = documents();
    let found = rows(
        &node,
        StatementLanguage::Mongo,
        r#"{"collection": "Doc", "filter": {"$text": {"$search": "graph"}},
            "projection": {"score": {"$meta": "textScore"}},
            "sort": {"score": {"$meta": "textScore"}}}"#,
    );
    assert_eq!(titles(&found), vec!["graph graph graph", "graph basics"]);
    let (best, next) = (
        found[0]["score"].as_f64().unwrap(),
        found[1]["score"].as_f64().unwrap(),
    );
    assert!(best > next && next > 0.0, "{found:?}");
    // Every field is still returned next to the projected score.
    assert_eq!(found[0]["year"], 2022);

    // The rest of the filter, skip and limit apply to the matches.
    let found = rows(
        &node,
        StatementLanguage::Mongo,
        r#"{"collection": "Doc", "filter": {"$text": {"$search": "graph"}, "year": {"$lt": 2020}}}"#,
    );
    assert_eq!(titles(&found), vec!["graph basics"]);
    let found = rows(
        &node,
        StatementLanguage::Mongo,
        r#"{"collection": "Doc", "filter": {"$text": {"$search": "graph"}},
            "sort": {"score": {"$meta": "textScore"}}, "skip": 1, "limit": 1}"#,
    );
    assert_eq!(titles(&found), vec!["graph basics"]);
    let unmatched = rows(
        &node,
        StatementLanguage::Mongo,
        r#"{"collection": "Doc", "filter": {"$text": {"$search": "nowhere"}}}"#,
    );
    assert!(unmatched.is_empty(), "{unmatched:?}");

    // A pipeline's first `$match` restricts what it groups.
    let counted = rows(
        &node,
        StatementLanguage::Mongo,
        r#"{"collection": "Doc", "aggregate": [
            {"$match": {"$text": {"$search": "graph"}}}, {"$count": "n"}]}"#,
    );
    assert_eq!(counted[0]["n"], 2, "{counted:?}");
}

#[test]
fn mongo_text_reports_what_it_cannot_answer() {
    let node = documents();
    for (statement, expected) in [
        (
            r#"{"collection": "Note", "filter": {"$text": {"$search": "graph"}}}"#,
            "requires a ready text index on `Note`",
        ),
        (
            r#"{"collection": "Article", "filter": {"$text": {"$search": "graph"}}}"#,
            "exactly one text index on `Article`",
        ),
        (
            r#"{"collection": "Doc", "filter": {"$text": {"$search": "graph", "$caseSensitive": true}}}"#,
            "`$text.$caseSensitive` is unsupported",
        ),
        (
            r#"{"collection": "Doc", "sort": {"score": {"$meta": "textScore"}}}"#,
            "requires a `$text` filter",
        ),
        (
            r#"{"collection": "Doc", "aggregate": [{"$limit": 5}, {"$match": {"$text": {"$search": "graph"}}}]}"#,
            "`$text` must be in the first `$match`",
        ),
    ] {
        let error = run(
            &node,
            Operation::Query {
                query: Query::Statement {
                    language: StatementLanguage::Mongo,
                    statement: statement.into(),
                    parameters: None,
                },
            },
        )
        .expect_err(statement);
        assert!(error.message.contains(expected), "{statement}: {error:?}");
    }
}

/// 1,500 articles titled `graph n`, `kind` a, b, c in turn (indexed),
/// under an `immediate` text index on `title`.
fn many_articles() -> Node {
    let mut cfg = super::tests::config(false);
    cfg.languages.sql = true;
    let node = Node::bootstrap(&mut cfg).unwrap();
    for n in 0..1_500 {
        let kind = ["a", "b", "c"][n % 3];
        node.scope()
            .create_record(
                "Article",
                &serde_json::json!({
                    "title": format!("graph {n}"),
                    "kind": kind,
                    "n": n,
                }),
                &[],
                &serde_json::json!({}),
            )
            .unwrap();
    }
    mutate(
        &node,
        StatementLanguage::Sql,
        "CREATE INDEX kinds ON Article(kind)",
    );
    mutate(
        &node,
        StatementLanguage::Sql,
        "CREATE INDEX titles ON Article(title) USING TEXT IMMEDIATE",
    );
    while node.step_index_builds(std::time::Duration::from_secs(5)) > 0 {}
    node
}

#[test]
fn sql_text_search_joined_on_id_fetches_hits_by_ordinal() {
    let node = many_articles();
    let join = "FROM text_search('titles', 'graph', 1000000) AS t \
                JOIN article a ON a.__id = t.id";
    let plan = rows(
        &node,
        StatementLanguage::Sql,
        &format!("EXPLAIN SELECT a.n {join}"),
    )
    .iter()
    .filter_map(|row| row["plan"].as_str().map(str::to_owned))
    .collect::<Vec<_>>()
    .join("\n");
    assert!(plan.contains("TextJoinExec: label Article"), "{plan}");

    // Every hit, each with its own record's id and a score.
    let all = rows(
        &node,
        StatementLanguage::Sql,
        &format!("SELECT t.id, a.__id AS record, t.score, a.n {join}"),
    );
    assert_eq!(all.len(), 1_500);
    for row in &all {
        assert_eq!(row["id"], row["record"], "{row}");
        assert!(
            row["score"].as_f64().is_some_and(|score| score > 0.0),
            "{row}"
        );
    }

    // A filter on an indexed column drops the other hits before any fetch;
    // one the index cannot answer is still checked per row.
    let counts = rows(
        &node,
        StatementLanguage::Sql,
        &format!("SELECT a.kind, count(*) AS c {join} GROUP BY a.kind ORDER BY a.kind"),
    );
    assert_eq!(
        counts,
        vec![
            serde_json::json!({"kind": "a", "c": 500}),
            serde_json::json!({"kind": "b", "c": 500}),
            serde_json::json!({"kind": "c", "c": 500}),
        ]
    );
    let filtered = rows(
        &node,
        StatementLanguage::Sql,
        &format!("SELECT a.n {join} WHERE a.kind = 'c' AND a.n >= 1000 ORDER BY a.n"),
    );
    let expected: Vec<serde_json::Value> = (1_000..1_500)
        .filter(|n| n % 3 == 2)
        .map(|n| serde_json::json!({ "n": n }))
        .collect();
    assert_eq!(filtered, expected);

    // A limit without an order caps the rows (#490).
    let limited = rows(
        &node,
        StatementLanguage::Sql,
        &format!("SELECT a.n {join} WHERE a.kind = 'b' LIMIT 7"),
    );
    assert_eq!(limited.len(), 7);
    assert!(limited
        .iter()
        .all(|row| row["n"].as_u64().unwrap() % 3 == 1));

    // A cut search keeps its own top-k: the filter applies to those hits.
    let top = |filter: &str| {
        rows(
            &node,
            StatementLanguage::Sql,
            &format!(
                "SELECT a.n FROM text_search('titles', 'graph', 10) AS t \
                 JOIN article a ON a.__id = t.id {filter} ORDER BY a.n"
            ),
        )
    };
    let unfiltered = top("");
    assert_eq!(unfiltered.len(), 10);
    let kept: Vec<serde_json::Value> = unfiltered
        .into_iter()
        .filter(|row| row["n"].as_u64().unwrap() % 3 == 0)
        .collect();
    assert_eq!(top("WHERE a.kind = 'a'"), kept);
}

#[test]
fn a_text_index_includes_columns_from_sql_and_mongo() {
    let node = many_articles();
    mutate(
        &node,
        StatementLanguage::Sql,
        "CREATE INDEX titled ON Article(title) USING TEXT IMMEDIATE INCLUDE (kind, n)",
    );
    mutate(
        &node,
        StatementLanguage::Mongo,
        r#"{"createIndex": {"collection": "Article", "property": "title", "kind": "text", "name": "titled_kinds", "include": ["kind"]}}"#,
    );
    let view = node.scope().lmpg().store.read_view().unwrap();
    let listed = node.scope().list_indexes_in_view(&view).unwrap();
    let include = |name: &str| {
        listed
            .iter()
            .find(|index| index["name"] == name)
            .map(|index| index["include"].clone())
            .unwrap()
    };
    assert_eq!(
        include("titled"),
        serde_json::json!([
            {"property": "kind", "type": "utf8"},
            {"property": "n", "type": "int64"},
        ])
    );
    assert_eq!(
        include("titled_kinds"),
        serde_json::json!([{"property": "kind", "type": "utf8"}])
    );
    // Only a text index includes columns, and only columns it can keep.
    for statement in [
        "CREATE INDEX kinds_n ON Article(kind) INCLUDE (n)",
        "CREATE INDEX titled_missing ON Article(title) USING TEXT INCLUDE (nothing)",
        "CREATE INDEX titled_empty ON Article(title) USING TEXT INCLUDE ()",
    ] {
        let failed = run(
            &node,
            Operation::Mutate {
                mutation: Mutation::Statement {
                    language: StatementLanguage::Sql,
                    statement: statement.into(),
                    parameters: None,
                },
            },
        );
        assert!(failed.is_err(), "{statement}: {failed:?}");
    }
}

/// A text index on `Article(title)` including `kind`, named `name`.
fn including_kind(name: &str) -> rushdb_protocol::IndexDefinition {
    rushdb_protocol::IndexDefinition {
        name: name.into(),
        label: "Article".into(),
        property: "title".into(),
        kind: "text".into(),
        consistency: None,
        dimensions: None,
        include: vec!["kind".into()],
    }
}

#[test]
fn included_columns_wait_for_every_replica_to_read_their_format() {
    let node = many_articles();
    // A replica of 3.0.20 reports no format; one of this release reports
    // the newest.
    let newest = rushdb_types::command::NEWEST_COMMAND_VERSION;
    crate::replication::build_wal_tail_response(&node, "old", 1, None).unwrap();
    crate::replication::build_wal_tail_response(&node, "new", 1, Some(newest)).unwrap();
    let refused = node
        .scope()
        .create_index(&including_kind("titled"))
        .unwrap_err();
    assert!(refused.contains("replica-old"), "{refused}");
    assert!(!refused.contains("replica-new"), "{refused}");
    // A plain text index does not need the newer format.
    let mut plain = including_kind("plain");
    plain.include.clear();
    node.scope().create_index(&plain).unwrap();
    // Once the old replica polls as upgraded, the index is declared.
    crate::replication::build_wal_tail_response(&node, "old", 1, Some(newest)).unwrap();
    node.scope()
        .create_index(&including_kind("titled"))
        .unwrap();
}

#[test]
fn a_single_node_declares_included_columns() {
    let node = many_articles();
    let described = node
        .scope()
        .create_index(&including_kind("titled"))
        .unwrap();
    assert_eq!(described["include"][0]["property"], "kind");
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The command format of every batch in the node's log.
fn formats(node: &Node) -> Vec<u32> {
    node.store()
        .try_log_commands_from(0)
        .unwrap()
        .iter()
        .map(|(_, command)| {
            rushdb_types::command_codec::decode(command)
                .unwrap()
                .command_version
        })
        .collect()
}

/// A store 3.0.20 wrote, with a text index on `Doc`, keeps writing commands
/// 3.0.20 reads (a follower still on it keeps following) until a text index
/// includes columns: that one batch takes the newer format.
#[test]
fn a_store_of_the_previous_release_writes_commands_it_reads() {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/upgrade/3.0.20/single");
    let dir = rushdb_storage::TempPath::dir("text-format-3.0.20");
    copy_dir(&fixture, &dir);
    let mut cfg = crate::ServerConfig {
        data_dir: Some(dir.to_path_buf()),
        ..Default::default()
    };
    cfg.languages.sql = true;
    let node = Node::bootstrap(&mut cfg).unwrap();
    let three = rushdb_types::command::COMMAND_VERSION;
    assert!(formats(&node).iter().all(|&format| format <= three));

    node.scope()
        .create_record(
            "Doc",
            &serde_json::json!({ "rank": 4, "body": "quick again" }),
            &[],
            &serde_json::json!({}),
        )
        .unwrap();
    let mut plain = including_kind("bodies");
    plain.label = "Doc".into();
    plain.property = "body".into();
    plain.include.clear();
    node.scope().create_index(&plain).unwrap();
    while node.step_index_builds(std::time::Duration::from_secs(5)) > 0 {}
    let hits = rows(
        &node,
        StatementLanguage::Sql,
        "SELECT d.rank FROM text_search('docs', 'quick', 10) AS t \
         JOIN doc d ON d.__id = t.id ORDER BY d.rank",
    );
    assert_eq!(hits.len(), 3, "{hits:?}");
    assert!(formats(&node).iter().all(|&format| format <= three));

    let mut ranked = plain.clone();
    ranked.name = "ranked_bodies".into();
    ranked.include = vec!["rank".into()];
    node.scope().create_index(&ranked).unwrap();
    let newer: Vec<u32> = formats(&node)
        .into_iter()
        .filter(|&format| format > three)
        .collect();
    assert_eq!(newer, [rushdb_types::command::NEWEST_COMMAND_VERSION]);
    drop(node);
    std::fs::remove_dir_all(&*dir).unwrap();
}
