//! PostgreSQL wire-protocol adapter end-to-end tests.
use rushdb_protocol::LanguageSet;
use rushdb_server::{new_gateway, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use tokio_postgres::{Config, NoTls, SimpleQueryMessage};

/// A port nothing listens on right now: `--pgwire-port 0` disables pgwire, so
/// an enabled listener needs a concrete port.
fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

type Gateway = (
    rushdb_server::HttpRouter,
    u16,
    rushdb_server::PgWireServer,
    u16,
    rushdb_server::GrpcServer,
    u16,
    rushdb_server::BoltServer,
    u16,
);

/// [`new_gateway`] with pgwire on a [`free_port`], retried when a concurrent
/// test's ephemeral bind took that port in between.
fn gateway_on_free_port(config: &ServerConfig) -> Gateway {
    let mut last = String::new();
    for _ in 0..8 {
        match new_gateway(config.clone(), free_port()) {
            Ok(gateway) => return gateway,
            Err(error) if error.contains("in use") => last = error,
            Err(error) => panic!("gateway bootstrap: {error}"),
        }
    }
    panic!("gateway bootstrap: no free pgwire port: {last}")
}

fn start(multitenant: bool, capability_secret: Option<&[u8]>) -> u16 {
    start_gateway(multitenant, capability_secret, false).1
}

fn start_gateway(
    multitenant: bool,
    capability_secret: Option<&[u8]>,
    serve_http: bool,
) -> (u16, u16) {
    start_gateway_with(multitenant, capability_secret, serve_http, None)
}

/// A gateway whose listeners serve TLS from a fresh self-signed certificate:
/// `(HTTP port, pgwire port, the PEM files' directory)`.
fn start_tls_gateway(
    multitenant: bool,
    capability_secret: Option<&[u8]>,
) -> (u16, u16, rushdb_storage::TempPath) {
    let (cert, key, dir) = self_signed_pem();
    let (http_port, port) =
        start_gateway_with(multitenant, capability_secret, true, Some((cert, key)));
    (http_port, port, dir)
}

/// A self-signed certificate and its key, written as PEM files in a
/// directory that lives as long as the returned handle.
fn self_signed_pem() -> (
    std::path::PathBuf,
    std::path::PathBuf,
    rushdb_storage::TempPath,
) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let dir = rushdb_storage::TempPath::dir("pgwire-tls");
    std::fs::create_dir_all(&dir).unwrap();
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem()).unwrap();
    std::fs::write(&key_path, cert.key_pair.serialize_pem()).unwrap();
    (cert_path, key_path, dir)
}

fn start_gateway_with(
    multitenant: bool,
    capability_secret: Option<&[u8]>,
    serve_http: bool,
    tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
) -> (u16, u16) {
    let (tls_cert, tls_key) = tls.map_or((None, None), |(cert, key)| (Some(cert), Some(key)));
    let config = ServerConfig {
        port: 0,
        pgwire_port: 0,
        grpc_port: 0,
        bolt_port: 0,
        token: "pgwire-token".into(),
        data_dir: None,
        multitenant,
        capability_secret: capability_secret.map(<[u8]>::to_vec),
        raft: None,
        resources: rushdb_server::resource_config::ResourceConfig::default(),
        transactions: rushdb_server::resource_config::TransactionConfig::default(),
        languages: LanguageSet {
            sql: true,
            ..Default::default()
        },
        max_request_bytes: 64 * 1024 * 1024,
        listen_addr: "127.0.0.1".into(),
        tls_cert,
        tls_key,
        maintenance: false,
        allow_insecure_listen: false,
        require_index_warmup: false,
        request_timeout_ms: 0,
        max_concurrent_requests_per_tenant: 0,
        explicit_flags: std::collections::BTreeSet::new(),
    };
    let (mut http, http_port, mut pgwire, pgwire_port, grpc, grpc_port, bolt, bolt_port) =
        gateway_on_free_port(&config);
    if serve_http {
        std::thread::spawn(move || http.serve_forever());
    } else {
        drop(http);
    }
    std::thread::spawn(move || pgwire.serve_forever());
    let _ = (grpc, grpc_port, bolt, bolt_port);
    (http_port, pgwire_port)
}

fn start_gateway_timeout(request_timeout_ms: u64) -> (u16, u16) {
    let config = ServerConfig {
        port: 0,
        pgwire_port: 0,
        grpc_port: 0,
        bolt_port: 0,
        token: "pgwire-token".into(),
        data_dir: None,
        multitenant: false,
        capability_secret: None,
        raft: None,
        resources: rushdb_server::resource_config::ResourceConfig::default(),
        transactions: rushdb_server::resource_config::TransactionConfig::default(),
        languages: LanguageSet {
            sql: true,
            ..Default::default()
        },
        max_request_bytes: 64 * 1024 * 1024,
        listen_addr: "127.0.0.1".into(),
        tls_cert: None,
        tls_key: None,
        maintenance: false,
        allow_insecure_listen: false,
        require_index_warmup: false,
        request_timeout_ms,
        max_concurrent_requests_per_tenant: 0,
        explicit_flags: std::collections::BTreeSet::new(),
    };
    let (mut router, http_port, mut pg, pg_port, _grpc, _, _bolt, _) =
        gateway_on_free_port(&config);
    std::thread::spawn(move || router.serve_forever());
    std::thread::spawn(move || pg.serve_forever());
    std::thread::sleep(std::time::Duration::from_millis(60));
    (http_port, pg_port)
}

/// `--pgwire-port 0` with `sql` enabled binds no PostgreSQL wire listener (as
/// port 0 disables gRPC and Bolt), and SQL keeps working over HTTP.
#[test]
fn pgwire_port_zero_disables_the_listener_and_http_sql_still_works() {
    let config = ServerConfig {
        port: 0,
        pgwire_port: 0,
        grpc_port: 0,
        bolt_port: 0,
        token: "pgwire-token".into(),
        data_dir: None,
        multitenant: false,
        capability_secret: None,
        raft: None,
        resources: rushdb_server::resource_config::ResourceConfig::default(),
        transactions: rushdb_server::resource_config::TransactionConfig::default(),
        languages: LanguageSet {
            sql: true,
            ..Default::default()
        },
        max_request_bytes: 64 * 1024 * 1024,
        listen_addr: "127.0.0.1".into(),
        tls_cert: None,
        tls_key: None,
        maintenance: false,
        allow_insecure_listen: false,
        require_index_warmup: false,
        request_timeout_ms: 0,
        max_concurrent_requests_per_tenant: 0,
        explicit_flags: std::collections::BTreeSet::new(),
    };
    let (mut http, http_port, mut pgwire, pgwire_port, _grpc, grpc_port, _bolt, bolt_port) =
        new_gateway(config, 0).expect("gateway bootstrap");
    assert_eq!(
        (pgwire_port, grpc_port, bolt_port),
        (0, 0, 0),
        "port 0 must disable pgwire, gRPC and Bolt"
    );
    // A disabled server has no listener: serving returns at once.
    pgwire
        .serve_forever()
        .expect("disabled pgwire serves nothing");
    std::thread::spawn(move || http.serve_forever());

    put_record(
        http_port,
        None,
        "Person",
        &serde_json::json!({ "name": "Ada" }),
    );
    let body = serde_json::json!({
        "protocolVersion": 1,
        "context": {},
        "operation": {
            "kind": "query",
            "query": {
                "kind": "statement",
                "language": "sql",
                "statement": "SELECT name FROM Person"
            }
        }
    })
    .to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    let request = format!(
        "POST /protocol/v1/execute HTTP/1.1\r\nHost: localhost\r\nX-RushDB-Token: pgwire-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("Ada"), "{response}");
}

fn put_record(http_port: u16, scope: Option<&str>, label: &str, properties: &serde_json::Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    put_record_over(&mut stream, scope, label, properties);
}

/// `put_record` over HTTPS, trusting the test's self-signed certificate.
fn put_record_tls(
    http_port: u16,
    scope: Option<&str>,
    label: &str,
    properties: &serde_json::Value,
) {
    let tcp = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    let connection =
        rustls::ClientConnection::new(tls_client::sync_config(), "localhost".try_into().unwrap())
            .unwrap();
    let mut stream = rustls::StreamOwned::new(connection, tcp);
    put_record_over(&mut stream, scope, label, properties);
}

fn put_record_over<S: Read + Write>(
    stream: &mut S,
    scope: Option<&str>,
    label: &str,
    properties: &serde_json::Value,
) {
    let body = serde_json::json!({
        "protocolVersion": 1,
        "context": { "scope": scope },
        "operation": {
            "kind": "mutate",
            "mutation": {
                "kind": "putRecord",
                "mode": "create",
                "label": label,
                "properties": properties,
                "options": {}
            }
        }
    })
    .to_string();
    let scope_header = scope.map_or_default(|scope| format!("X-RushDB-Tenant: {scope}\r\n"));
    let request = format!(
        "POST /protocol/v1/execute HTTP/1.1\r\nHost: localhost\r\nX-RushDB-Token: pgwire-token\r\nContent-Type: application/json\r\n{scope_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

async fn connect(
    port: u16,
    database: &str,
    password: &str,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let mut config = Config::new();
    config
        .host("127.0.0.1")
        .port(port)
        .user("rushdb")
        .dbname(database)
        .password(password);
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

#[tokio::test]
async fn standard_client_runs_simple_and_extended_queries() {
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "name": "alpha", "position": 7, "active": true }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();

    let messages = client.simple_query("SELECT 1;").await.unwrap();
    let row = messages
        .iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(row),
            _ => None,
        })
        .unwrap();
    assert_eq!(row.get(0), Some("1"));

    // Columns come back in select-list order, not sorted by name.
    let messages = client
        .simple_query("SELECT position, name, active FROM NOTE")
        .await
        .unwrap();
    let row = messages
        .iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(row),
            _ => None,
        })
        .unwrap();
    let names: Vec<&str> = row
        .columns()
        .iter()
        .map(tokio_postgres::SimpleColumn::name)
        .collect();
    assert_eq!(names, ["position", "name", "active"]);
    assert_eq!(row.get(1), Some("alpha"));

    let rows = client.query("SELECT version()", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].get::<_, String>(0).starts_with("RushDB pgwire"));

    let rows = client.query("SELECT name FROM NOTE", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>("name"), "alpha");

    let rows = client
        .query(
            "SELECT name FROM NOTE WHERE position > $1 AND active = $2",
            &[&6_i64, &true],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>("name"), "alpha");

    let statement = client
        .prepare("SELECT position, active FROM NOTE WHERE position > $1")
        .await
        .unwrap();
    assert_eq!(statement.params(), &[tokio_postgres::types::Type::INT8]);
    assert_eq!(statement.columns().len(), 2);
    let rows = client.query(&statement, &[&100_i64]).await.unwrap();
    assert!(rows.is_empty());

    let rows = client.query(&statement, &[&6_i64]).await.unwrap();
    assert_eq!(rows[0].get::<_, i64>("position"), 7);
    assert!(rows[0].get::<_, bool>("active"));
}

#[tokio::test]
async fn standard_client_runs_atomic_sql_mutations() {
    let (http_port, port) = start_gateway(false, None, true);
    // Labels are schema-bearing record tables. Seed the label through the
    // canonical API, then exercise DML wholly through a standard pgwire client.
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "name": "seed", "position": 0 }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();

    // `execute` uses the extended Parse/Bind/Execute flow. The mutation is
    // committed by the same canonical SQL operation as native Protocol v1 and
    // comes back as a PostgreSQL CommandComplete tag with an affected count.
    assert_eq!(
        client
            .execute(
                "INSERT INTO NOTE (name, position) VALUES ($1, $2)",
                &[&"through-pgwire", &7_i64],
            )
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        client
            .execute(
                "UPDATE NOTE SET position = $1 WHERE name = $2",
                &[&8_i64, &"through-pgwire"],
            )
            .await
            .unwrap(),
        1
    );
    let rows = client
        .query(
            "SELECT position FROM NOTE WHERE name = $1",
            &[&"through-pgwire"],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, i64>("position"), 8);
    assert_eq!(
        client
            .execute("DELETE FROM NOTE WHERE name = $1", &[&"through-pgwire"])
            .await
            .unwrap(),
        1
    );

    // Index DDL is a mutation too, over both the simple and extended flows.
    let created = client
        .simple_query("CREATE INDEX note_position ON NOTE(position)")
        .await
        .unwrap();
    assert!(
        created
            .iter()
            .any(|message| matches!(message, SimpleQueryMessage::CommandComplete(_))),
        "{created:?}"
    );
    client
        .execute("DROP INDEX note_position", &[])
        .await
        .unwrap();
}

#[tokio::test]
async fn database_startup_parameter_isolates_tenants() {
    let (http_port, port) = start_gateway(true, None, true);
    put_record(
        http_port,
        Some("tenant-a"),
        "NOTE",
        &serde_json::json!({ "name": "alpha" }),
    );
    put_record(
        http_port,
        Some("tenant-b"),
        "NOTE",
        &serde_json::json!({ "name": "beta" }),
    );

    let tenant_a = connect(port, "tenant-a", "pgwire-token").await.unwrap();
    let tenant_b = connect(port, "tenant-b", "pgwire-token").await.unwrap();
    let a_rows = tenant_a.query("SELECT name FROM NOTE", &[]).await.unwrap();
    let b_rows = tenant_b.query("SELECT name FROM NOTE", &[]).await.unwrap();

    assert_eq!(a_rows.len(), 1);
    assert_eq!(b_rows.len(), 1);
    assert_eq!(a_rows[0].get::<_, String>("name"), "alpha");
    assert_eq!(b_rows[0].get::<_, String>("name"), "beta");
}

#[tokio::test]
async fn password_authentication_fails_closed() {
    let port = start(false, None);
    let error = connect(port, "rushdb", "wrong-token").await.unwrap_err();
    assert_eq!(
        error.as_db_error().map(|error| error.code().code()),
        Some("28P01")
    );
}

#[tokio::test]
async fn pgwire_query_with_deadline_config_still_succeeds_fast_queries() {
    // The pgwire path wires `request_timeout_ms` into the executor (the same
    // deadline cancellation the HTTP path uses, which is proven at the executor
    // level). A tight-but-nonzero deadline must not break normal fast queries —
    // deterministic, not a timing flake.
    let (http_port, pg_port) = start_gateway_timeout(500);
    put_record(http_port, None, "N", &serde_json::json!({ "v": 7 }));
    let client = connect(pg_port, "rushdb", "pgwire-token").await.unwrap();
    let rows = client.query("SELECT v FROM N", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, i64>("v"), 7);
}

#[tokio::test]
async fn transaction_blocks_run_reads_and_refuse_writes() {
    // JDBC with autocommit off opens a block around its reads. Each
    // statement reads its own snapshot (read committed); a write would
    // commit on its own, so it is refused inside a block.
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "name": "alpha" }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    for (open, close) in [
        ("BEGIN", "COMMIT"),
        (
            "START TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "ROLLBACK",
        ),
        ("BEGIN READ ONLY", "END"),
    ] {
        client.simple_query(open).await.unwrap();
        let rows = client.query("SELECT name FROM note", &[]).await.unwrap();
        assert_eq!(rows[0].get::<_, String>("name"), "alpha");
        let write = client
            .simple_query("INSERT INTO note (name) VALUES ('beta')")
            .await
            .unwrap_err();
        let code = db_code(&write);
        assert!(
            code.starts_with("0A000") || code.starts_with("25006"),
            "{open}: {code}"
        );
        client.simple_query(close).await.unwrap();
    }
    // The extended protocol opens and closes blocks the same way.
    client.execute("BEGIN", &[]).await.unwrap();
    client.execute("COMMIT", &[]).await.unwrap();
    // Outside a block the write commits.
    client
        .simple_query("INSERT INTO note (name) VALUES ('beta')")
        .await
        .unwrap();
    // A block cannot keep one snapshot, and savepoints are not offered.
    for statement in [
        "BEGIN ISOLATION LEVEL REPEATABLE READ",
        "START TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SAVEPOINT a",
    ] {
        let error = client.simple_query(statement).await.unwrap_err();
        let code = db_code(&error);
        assert!(
            code.starts_with("0A000") || code.starts_with("22023"),
            "{statement}: {code}"
        );
    }
}

#[tokio::test]
async fn jdbc_session_characteristics_are_answered() {
    // The PostgreSQL JDBC driver reads the isolation level of every pooled
    // connection (Metabase could not connect while this was refused) and
    // sets the session's characteristics before its queries.
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "name": "alpha" }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    let shown = |rows: Vec<tokio_postgres::Row>| rows[0].get::<_, String>(0);
    assert_eq!(
        shown(
            client
                .query("SHOW TRANSACTION ISOLATION LEVEL", &[])
                .await
                .unwrap()
        ),
        "read committed"
    );
    client
        .execute(
            "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        shown(
            client
                .query("SHOW transaction_isolation", &[])
                .await
                .unwrap()
        ),
        "read uncommitted"
    );
    let serializable = client
        .simple_query("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .await
        .unwrap_err();
    assert!(db_code(&serializable).starts_with("22023"));
    client
        .simple_query("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY")
        .await
        .unwrap();
    assert_eq!(
        shown(
            client
                .query("SHOW transaction_read_only", &[])
                .await
                .unwrap()
        ),
        "on"
    );
    let write = client
        .simple_query("INSERT INTO note (name) VALUES ('beta')")
        .await
        .unwrap_err();
    assert!(db_code(&write).starts_with("25006"), "{}", db_code(&write));
    client
        .simple_query("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE")
        .await
        .unwrap();
    client
        .simple_query("INSERT INTO note (name) VALUES ('beta')")
        .await
        .unwrap();
    // Catalog queries with the session's own functions bound.
    let schemas = client
        .query(
            "SELECT nspname, current_database() AS db FROM pg_catalog.pg_namespace \
             WHERE nspname = (pg_catalog.current_schemas(false))[1]",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(schemas[0].get::<_, String>("nspname"), "public");
    assert_eq!(schemas[0].get::<_, String>("db"), "rushdb");
    let tables = client
        .query(
            "SELECT relname FROM pg_class c JOIN pg_namespace n ON c.relnamespace = n.oid \
             WHERE n.nspname = 'public'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(tables[0].get::<_, String>("relname"), "NOTE");
}

#[tokio::test]
async fn session_settings_bound_the_sessions_own_statements() {
    // QRY-3: a filter without an index walks the label unless the session
    // refuses it, as CockroachDB's `disallow_full_table_scans` does.
    let (http_port, port) = start_gateway(false, None, true);
    for v in 0..3 {
        put_record(http_port, None, "N", &serde_json::json!({ "v": v }));
    }
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    let count = "SELECT count(*) AS c FROM n WHERE v = 1";
    assert_eq!(client.query(count, &[]).await.unwrap().len(), 1);

    client
        .simple_query("SET disallow_full_table_scans = on")
        .await
        .unwrap();
    for error in [
        client.simple_query(count).await.unwrap_err(),
        client.query(count, &[]).await.unwrap_err(),
    ] {
        let error = error.as_db_error().expect("a database error");
        assert_eq!(error.code().code(), "42601", "{error}");
        assert!(
            error.message().contains("declare an ordered index"),
            "{error}"
        );
    }
    // A label within `large_full_scan_rows` still walks.
    client
        .query("SET large_full_scan_rows = 3", &[])
        .await
        .unwrap();
    assert_eq!(client.query(count, &[]).await.unwrap().len(), 1);

    client
        .simple_query("SET statement_timeout = '30s'")
        .await
        .unwrap();
    let shown = client.query("SHOW statement_timeout", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>("statement_timeout"), "30000ms");
    let error = client
        .simple_query("SET work_mem = 'plenty'")
        .await
        .unwrap_err();
    assert_eq!(error.as_db_error().unwrap().code().code(), "22023");

    client.simple_query("RESET ALL").await.unwrap();
    assert_eq!(client.query(count, &[]).await.unwrap().len(), 1);
    let messages = client
        .simple_query("SHOW disallow_full_table_scans")
        .await
        .unwrap();
    let SimpleQueryMessage::Row(row) = &messages[1] else {
        panic!("expected a row, got {messages:?}");
    };
    assert_eq!(row.get("disallow_full_table_scans"), Some("off"));
}

fn db_code(error: &tokio_postgres::Error) -> String {
    error.as_db_error().map_or_else(
        || error.to_string(),
        |error| format!("{}: {}", error.code().code(), error.message()),
    )
}

#[tokio::test]
async fn session_functions_combine_with_other_expressions() {
    // PGW-1: only the exact `SELECT current_database()` used to work.
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "name": "alpha" }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    let sql = "SELECT current_database(), current_user, name FROM note \
               WHERE current_schema() = 'public'";
    let rows = client.query(sql, &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>("current_database"), "rushdb");
    assert_eq!(rows[0].get::<_, String>("current_user"), "rushdb");
    assert_eq!(rows[0].get::<_, String>("name"), "alpha");
    let messages = client
        .simple_query("SELECT current_database(), current_user")
        .await
        .unwrap();
    let Some(SimpleQueryMessage::Row(row)) = messages.get(1) else {
        panic!("expected a row, got {messages:?}");
    };
    assert_eq!(row.get("current_database"), Some("rushdb"));
    assert_eq!(row.get("current_user"), Some("rushdb"));
}

#[tokio::test]
async fn the_options_startup_parameter_sets_session_settings() {
    // libpq's `options` (psql's PGOPTIONS) carries `-c name=value` pairs.
    let port = start(false, None);
    let session = |options: &'static str| async move {
        let mut config = Config::new();
        config
            .host("127.0.0.1")
            .port(port)
            .user("rushdb")
            .dbname("rushdb")
            .password("pgwire-token")
            .options(options);
        let (client, connection) = config.connect(NoTls).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        Ok::<_, tokio_postgres::Error>(client)
    };
    let client = session("-c statement_timeout=1500 --work-mem=64MB")
        .await
        .unwrap();
    let shown = client.query("SHOW statement_timeout", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "1500");
    let shown = client.query("SHOW work_mem", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "64MB");
    // The value bounds the session's statements: a malformed one fails each.
    let client = session("-c statement_timeout=soon").await.unwrap();
    let error = client.query("SELECT 1", &[]).await.unwrap_err();
    assert!(db_code(&error).starts_with("22023"), "{}", db_code(&error));
    // Other options (a hosted service's `endpoint=…`, a server flag) are
    // skipped: the connection goes ahead with the settings around them.
    let client = session("endpoint=ep-123 -f s -c statement_timeout=2500")
        .await
        .unwrap();
    let shown = client.query("SHOW statement_timeout", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "2500");
}

#[tokio::test]
async fn client_parameters_are_accepted_and_shown() {
    // PGW-1: Metabase (JDBC) sends `SET application_name` on every
    // connection; refusing it refused the connection.
    let port = start(false, None);
    let mut config = Config::new();
    config
        .host("127.0.0.1")
        .port(port)
        .user("rushdb")
        .dbname("rushdb")
        .password("pgwire-token")
        .application_name("startup-name");
    let (client, connection) = config.connect(NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let shown = client.query("SHOW application_name", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "startup-name");
    for sql in [
        "SET application_name = 'Metabase v0.57.4 [8f0c]'",
        "SET extra_float_digits = 3",
        "SET DateStyle = 'ISO'",
        "SET TIME ZONE 'UTC'",
        "SET client_encoding = 'UTF8'",
        "SET search_path = public",
    ] {
        client.simple_query(sql).await.unwrap();
    }
    client
        .execute("SET application_name = 'extended'", &[])
        .await
        .unwrap();
    let shown = client.query("SHOW application_name", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "extended");
    let shown = client.query("SHOW extra_float_digits", &[]).await.unwrap();
    assert_eq!(shown[0].get::<_, String>(0), "3");
    // A setting nothing honours is refused as unsupported, not as a write.
    for sql in ["SET enable_seqscan = off", "RESET enable_seqscan"] {
        for error in [
            client.simple_query(sql).await.unwrap_err(),
            client.execute(sql, &[]).await.unwrap_err(),
        ] {
            let error = db_code(&error);
            assert!(error.starts_with("0A000"), "{sql}: {error}");
            assert!(!error.contains("mutate.statement"), "{error}");
        }
    }
}

#[tokio::test]
async fn statement_errors_carry_postgres_sqlstates() {
    let (http_port, port) = start_gateway(false, None, true);
    for price in [
        serde_json::json!(30),
        serde_json::json!("40"),
        serde_json::json!("cheap"),
    ] {
        put_record(
            http_port,
            None,
            "ITEM",
            &serde_json::json!({ "price": price }),
        );
    }
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    for (sql, code, says) in [
        // SQL-1: an unknown column was a bare XX000 "internal execution error".
        ("SELECT nosuchcol FROM item", "42703", "nosuchcol"),
        ("SELECT nosuchfn(price) FROM item", "42883", "nosuchfn"),
        ("SELECT * FROM itme", "42P01", "Did you mean 'ITEM'"),
        // PGW-1: not "send writes as mutate.statement".
        (
            "PREPARE q(text) AS SELECT price FROM item WHERE price = $1",
            "0A000",
            "PREPARE",
        ),
        ("LISTEN changes", "0A000", "notifications"),
        ("CREATE TABLE foo (id int)", "0A000", "record labels"),
        // CAT-4: a mixed text/number column compared with a number.
        (
            "SELECT price FROM item WHERE price > 30",
            "22P02",
            "TRY_CAST",
        ),
    ] {
        for error in [
            client.simple_query(sql).await.unwrap_err(),
            client.query(sql, &[]).await.unwrap_err(),
        ] {
            let error = db_code(&error);
            assert!(error.starts_with(code), "{sql}: {error}");
            assert!(error.contains(says), "{sql}: {error}");
            assert!(!error.contains("mutate.statement"), "{sql}: {error}");
        }
    }
    // PGW-1: UNION ALL used to panic inside DataFusion (503).
    let sql = "SELECT count(*) AS n FROM item UNION ALL SELECT count(*) AS n FROM item";
    let rows = client.query(sql, &[]).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.get::<_, i64>("n") == 3));
    let messages = client.simple_query(sql).await.unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| matches!(message, SimpleQueryMessage::Row(_)))
            .count(),
        2
    );
}

#[tokio::test]
async fn create_unique_index_runs_as_a_write_and_refuses_duplicates() {
    // `CREATE UNIQUE INDEX` was refused as "not read-only": the write
    // classifier knew `CREATE INDEX` and `CREATE VECTOR INDEX` only.
    let (http_port, port) = start_gateway(false, None, true);
    put_record(http_port, None, "SKU", &serde_json::json!({ "code": "A" }));
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    client
        .simple_query("CREATE UNIQUE INDEX sku_code ON SKU (code)")
        .await
        .unwrap();
    client
        .simple_query("SET disallow_full_table_scans = on")
        .await
        .unwrap();
    // The index is built in the background; it serves the filter once ready.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match client
            .query("SELECT count(*) AS c FROM SKU WHERE code = 'A'", &[])
            .await
        {
            Ok(_) => break,
            Err(error) if std::time::Instant::now() < deadline => {
                assert!(
                    db_code(&error).contains("unindexed walk refused"),
                    "{error}"
                );
                tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                })
                .await
                .unwrap();
            }
            Err(error) => panic!("the index never served the filter: {}", db_code(&error)),
        }
    }
    let duplicate = client
        .simple_query("INSERT INTO SKU (code) VALUES ('A')")
        .await
        .unwrap_err();
    assert_eq!(
        duplicate.as_db_error().map(|error| error.code().code()),
        Some("23505"),
        "{}",
        db_code(&duplicate)
    );
}

#[tokio::test]
async fn create_index_on_a_lowercase_table_name_indexes_the_label() {
    // PGW-1: `SELECT … FROM note` reads label NOTE, but `CREATE INDEX … ON
    // note (v)` declared an index on a label `note` that no record has.
    let (http_port, port) = start_gateway(false, None, true);
    for v in 0..3 {
        put_record(http_port, None, "NOTE", &serde_json::json!({ "v": v }));
    }
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    client
        .simple_query("CREATE INDEX note_v ON note (v)")
        .await
        .unwrap();
    client
        .simple_query("SET disallow_full_table_scans = on")
        .await
        .unwrap();
    let count = "SELECT count(*) AS c FROM note WHERE v = 1";
    // The index is built in the background.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let rows = loop {
        match client.query(count, &[]).await {
            Ok(rows) => break rows,
            Err(error) if std::time::Instant::now() < deadline => {
                assert!(
                    db_code(&error).contains("unindexed walk refused"),
                    "{error}"
                );
                tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                })
                .await
                .unwrap();
            }
            Err(error) => panic!("the index never served the filter: {}", db_code(&error)),
        }
    };
    assert_eq!(rows[0].get::<_, i64>("c"), 1);
}

/// A rustls client for `tokio-postgres` that accepts the test's self-signed
/// certificate (the handshake is what is under test, not the CA).
mod tls_client {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};

    #[derive(Debug)]
    struct NoVerify;

    impl ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _end_entity: &rustls::pki_types::CertificateDer<'_>,
            _intermediates: &[rustls::pki_types::CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &rustls::pki_types::CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    pub struct Connector(tokio_rustls::TlsConnector);

    /// A client configuration that accepts any server certificate.
    pub fn sync_config() -> Arc<rustls::ClientConfig> {
        Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth(),
        )
    }

    impl Connector {
        pub fn new() -> Self {
            Self(tokio_rustls::TlsConnector::from(sync_config()))
        }
    }

    pub struct Connect(
        tokio_rustls::TlsConnector,
        rustls::pki_types::ServerName<'static>,
    );
    pub struct Stream<S>(tokio_rustls::client::TlsStream<S>);

    impl<S> MakeTlsConnect<S> for Connector
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = Stream<S>;
        type TlsConnect = Connect;
        type Error = std::io::Error;
        fn make_tls_connect(&mut self, domain: &str) -> Result<Connect, std::io::Error> {
            let name = rustls::pki_types::ServerName::try_from(domain.to_owned())
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
            Ok(Connect(self.0.clone(), name))
        }
    }

    impl<S> TlsConnect<S> for Connect
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        type Stream = Stream<S>;
        type Error = std::io::Error;
        type Future = Pin<Box<dyn Future<Output = Result<Stream<S>, std::io::Error>> + Send>>;
        fn connect(self, stream: S) -> Self::Future {
            Box::pin(async move { self.0.connect(self.1, stream).await.map(Stream) })
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream for Stream<S> {
        fn channel_binding(&self) -> ChannelBinding {
            ChannelBinding::none()
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Stream<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Stream<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }
}

async fn connect_tls(
    port: u16,
    database: &str,
    password: &str,
) -> Result<tokio_postgres::Client, tokio_postgres::Error> {
    let mut config = Config::new();
    config
        .host("localhost")
        .port(port)
        .user("rushdb")
        .dbname(database)
        .password(password)
        .ssl_mode(tokio_postgres::config::SslMode::Require);
    let (client, connection) = config.connect(tls_client::Connector::new()).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

#[tokio::test]
async fn tls_sessions_are_served_and_plaintext_is_refused() {
    let (_http_port, port, _dir) = start_tls_gateway(false, None);
    let client = connect_tls(port, "rushdb", "pgwire-token").await.unwrap();
    let rows = client.simple_query("SELECT 1").await.unwrap();
    assert!(rows
        .iter()
        .any(|message| matches!(message, SimpleQueryMessage::Row(_))));
    // A session that skipped TLS is refused before any password is sent.
    let error = connect(port, "rushdb", "pgwire-token").await.unwrap_err();
    assert!(db_code(&error).starts_with("28000"), "{error}");
}

#[tokio::test]
async fn capabilities_are_tenant_bound_passwords_over_tls() {
    let secret = b"pgwire-capability-secret";
    let (http_port, port, _dir) = start_tls_gateway(true, Some(secret));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let issue = |scope: &str, tenant: &str| {
        rushdb_server::capability::issue_for_tenant(secret, "svc", scope, Some(tenant), 60, now)
    };
    // The operator seeds both tenants (over HTTPS: a label is created by a
    // record write, which SQL DML does not do), and the boot token still
    // opens any tenant over pgwire.
    put_record_tls(
        http_port,
        Some("tenant-a"),
        "NOTE",
        &serde_json::json!({ "name": "alpha" }),
    );
    put_record_tls(
        http_port,
        Some("tenant-b"),
        "NOTE",
        &serde_json::json!({ "name": "beta" }),
    );
    let operator = connect_tls(port, "tenant-b", "pgwire-token").await.unwrap();
    assert_eq!(
        operator
            .query("SELECT name FROM NOTE", &[])
            .await
            .unwrap()
            .len(),
        1
    );

    // A read capability for tenant-a reads tenant-a and nothing else.
    let reader = connect_tls(port, "tenant-a", &issue("read", "tenant-a"))
        .await
        .unwrap();
    let rows = reader.query("SELECT name FROM NOTE", &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, String>("name"), "alpha");
    let error = reader
        .simple_query("INSERT INTO NOTE (name) VALUES ('gamma')")
        .await
        .unwrap_err();
    assert!(db_code(&error).starts_with("42501"), "{error}");
    let error = reader
        .simple_query("CREATE INDEX note_name ON NOTE (name)")
        .await
        .unwrap_err();
    assert!(db_code(&error).starts_with("42501"), "{error}");

    // The same capability cannot open another tenant.
    let error = connect_tls(port, "tenant-b", &issue("read", "tenant-a"))
        .await
        .unwrap_err();
    assert!(db_code(&error).starts_with("28P01"), "{error}");

    // Expired and tampered tokens are refused.
    let expired = rushdb_server::capability::issue_for_tenant(
        secret,
        "svc",
        "read",
        Some("tenant-a"),
        1,
        now - 100,
    );
    let error = connect_tls(port, "tenant-a", &expired).await.unwrap_err();
    assert!(db_code(&error).starts_with("28P01"), "{error}");
    let mut tampered = issue("read", "tenant-a");
    tampered.push('x');
    let error = connect_tls(port, "tenant-a", &tampered).await.unwrap_err();
    assert!(db_code(&error).starts_with("28P01"), "{error}");

    // A write capability writes.
    let writer = connect_tls(port, "tenant-a", &issue("read write", "tenant-a"))
        .await
        .unwrap();
    writer
        .simple_query("INSERT INTO NOTE (name) VALUES ('delta')")
        .await
        .unwrap();
    assert_eq!(
        writer
            .query("SELECT name FROM NOTE", &[])
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn a_capability_is_a_password_on_a_loopback_cleartext_listener_too() {
    // Without TLS the listener stays cleartext (loopback only, by the listen
    // guard); a capability still logs in, bound to its tenant.
    let secret = b"pgwire-capability-secret";
    let port = start(true, Some(secret));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let token = rushdb_server::capability::issue_for_tenant(
        secret,
        "reader",
        "read",
        Some("tenant-a"),
        60,
        now,
    );
    assert!(connect(port, "tenant-a", &token).await.is_ok());
    let rejected = connect(port, "tenant-b", &token).await.unwrap_err();
    assert!(db_code(&rejected).starts_with("28P01"), "{rejected}");
}

/// Install `policy` (enforced) as the single tenant's data-access policy.
fn put_policy(http_port: u16, policy: &serde_json::Value) {
    let body = serde_json::json!({
        "protocolVersion": 1,
        "operation": {
            "kind": "policy",
            "policy": { "kind": "put", "policy": policy, "enforced": true }
        }
    })
    .to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", http_port)).unwrap();
    let request = format!(
        "POST /protocol/v1/execute HTTP/1.1\r\nHost: localhost\r\nX-RushDB-Token: pgwire-token\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}

#[tokio::test]
async fn describing_a_statement_shows_only_what_the_policy_shows() {
    // SEC-2: Parse/Describe planned against the whole catalog, so a session
    // under an enforced policy learned hidden tables' and columns' names and
    // types from the RowDescription.
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "NOTE",
        &serde_json::json!({ "title": "t", "secret": "s" }),
    );
    put_record(
        http_port,
        None,
        "VAULT",
        &serde_json::json!({ "code": "c" }),
    );
    put_policy(
        http_port,
        &serde_json::json!({
            "allowedLabels": ["NOTE"],
            "visibleProperties": { "NOTE": ["title"] }
        }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    for (sql, code) in [
        ("SELECT code FROM vault", "42P01"),
        ("SELECT secret FROM note", "42703"),
    ] {
        let error = client.prepare(sql).await.unwrap_err();
        assert!(
            db_code(&error).starts_with(code),
            "{sql}: {}",
            db_code(&error)
        );
    }
    let statement = client.prepare("SELECT * FROM note").await.unwrap();
    let names: Vec<&str> = statement
        .columns()
        .iter()
        .map(tokio_postgres::Column::name)
        .collect();
    assert!(
        names.contains(&"title") && !names.contains(&"secret"),
        "{names:?}"
    );
    let error = client
        .prepare("UPDATE note SET title = $1")
        .await
        .unwrap_err();
    assert!(db_code(&error).starts_with("42501"), "{}", db_code(&error));
}

/// Typed values reach a PostgreSQL client as PostgreSQL's own types: a
/// date as `date`, a time of day as `time`, a local date-time as
/// `timestamp`, a datetime as `timestamptz` (in UTC), a duration as
/// `interval` and a point as `point`, in both the text and binary formats.
#[tokio::test]
async fn typed_values_are_postgresql_types() {
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "EVENT",
        &serde_json::json!({
            "day": "2024-05-01",
            "opens": "09:30:00.5",
            "local": "2024-05-01T09:30:00",
            "at": "2024-05-01T09:30:00+02:00",
            "lasts": "P1DT2H",
            "place": {"type": "Point", "coordinates": [13.4, 52.5]},
        }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    let sql = "SELECT day, opens, local, at, lasts, place FROM \"EVENT\"";
    let statement = client.prepare(sql).await.unwrap();
    let types: Vec<&str> = statement
        .columns()
        .iter()
        .map(|column| column.type_().name())
        .collect();
    assert_eq!(
        types,
        [
            "date",
            "time",
            "timestamp",
            "timestamptz",
            "interval",
            "point"
        ]
    );
    // Binary: the client decodes each into its own type.
    let row = client.query_one(&statement, &[]).await.unwrap();
    assert_eq!(
        row.get::<_, chrono::NaiveDate>("day"),
        chrono::NaiveDate::from_ymd_opt(2024, 5, 1).unwrap()
    );
    assert_eq!(
        row.get::<_, chrono::NaiveTime>("opens"),
        chrono::NaiveTime::from_hms_milli_opt(9, 30, 0, 500).unwrap()
    );
    assert_eq!(
        row.get::<_, chrono::NaiveDateTime>("local").to_string(),
        "2024-05-01 09:30:00"
    );
    assert_eq!(
        row.get::<_, chrono::DateTime<chrono::Utc>>("at")
            .to_rfc3339(),
        "2024-05-01T07:30:00+00:00"
    );
    // Text: PostgreSQL's own forms.
    let messages = client.simple_query(sql).await.unwrap();
    let row = messages
        .iter()
        .find_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(row),
            _ => None,
        })
        .unwrap();
    assert_eq!(row.get("day"), Some("2024-05-01"));
    assert_eq!(row.get("lasts"), Some("1 day 02:00:00"));
    assert_eq!(row.get("place"), Some("(13.4,52.5)"));
    assert_eq!(row.get("at"), Some("2024-05-01 07:30:00+00"));
    // The session's time zone writes timestamptz values at its offset, read
    // as PostgreSQL reads it: a number is hours east, text POSIX hours west.
    for (zone, expected) in [
        ("2", "2024-05-01 09:30:00+02"),
        ("'+02'", "2024-05-01 05:30:00-02"),
    ] {
        client
            .batch_execute(&format!("SET TIME ZONE {zone}"))
            .await
            .unwrap();
        let messages = client.simple_query(sql).await.unwrap();
        let at = messages.iter().find_map(|message| match message {
            SimpleQueryMessage::Row(row) => row.get("at").map(str::to_owned),
            _ => None,
        });
        assert_eq!(at.as_deref(), Some(expected), "{zone}");
    }
    // Binary parameters of these types bind as their values.
    let day = chrono::NaiveDate::from_ymd_opt(2024, 5, 1).unwrap();
    let rows = client
        .query(
            "SELECT count(*) AS c FROM \"EVENT\" WHERE day = $1",
            &[&day],
        )
        .await
        .unwrap();
    assert_eq!(rows[0].get::<_, i64>("c"), 1);
    let before = chrono::DateTime::parse_from_rfc3339("2024-05-01T07:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let rows = client
        .query(
            "SELECT count(*) AS c FROM \"EVENT\" WHERE at > $1",
            &[&before],
        )
        .await
        .unwrap();
    assert_eq!(rows[0].get::<_, i64>("c"), 1);
}

/// Dates and datetimes before year 1 (signed ISO 8601 years) read over the
/// wire as the dates they are, in both formats; a datetime one failed the
/// whole statement.
#[tokio::test]
async fn signed_years_read_as_their_dates() {
    let (http_port, port) = start_gateway(false, None, true);
    put_record(
        http_port,
        None,
        "ANCIENT",
        &serde_json::json!({
            "day": "-0043-03-15",
            "local": "-0043-03-15T12:00:00",
            "at": "-0043-03-15T12:00:00Z",
        }),
    );
    let client = connect(port, "rushdb", "pgwire-token").await.unwrap();
    let sql = "SELECT day, local, at FROM \"ANCIENT\"";
    let row = client.query_one(sql, &[]).await.unwrap();
    let ides = chrono::NaiveDate::from_ymd_opt(-43, 3, 15).unwrap();
    assert_eq!(row.get::<_, chrono::NaiveDate>("day"), ides);
    let noon = ides.and_hms_opt(12, 0, 0).unwrap();
    assert_eq!(row.get::<_, chrono::NaiveDateTime>("local"), noon);
    assert_eq!(
        row.get::<_, chrono::DateTime<chrono::Utc>>("at"),
        noon.and_utc()
    );
    let messages = client.simple_query(sql).await.unwrap();
    let text = messages
        .iter()
        .find_map(|message| match message {
            tokio_postgres::SimpleQueryMessage::Row(row) => Some(
                (0..3)
                    .map(|at| row.get(at).map(str::to_owned))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .unwrap();
    // Text writes the signed ISO 8601 year (PostgreSQL writes `0044 BC`).
    assert_eq!(
        text,
        [
            Some("-0043-03-15".to_owned()),
            Some("-0043-03-15 12:00:00".to_owned()),
            Some("-0043-03-15 12:00:00+00".to_owned()),
        ]
    );
}
