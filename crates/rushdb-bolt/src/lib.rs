//! Bolt (Neo4j binary wire protocol) transport for the canonical protocol.
//!
//! A hand-rolled Bolt v5 server that maps Bolt messages onto the canonical
//! envelopes and executes them through `rushdb_protocol::EnvelopeHandler`
//! (the same surface gRPC and HTTP use). Cypher statements run through the
//! existing language layer — the engine already executes openCypher — so this
//! crate is a protocol translator, not a query engine.
//!
//! Supported: HELLO (basic auth: the boot token or a tenant-bound capability
//! as `credentials`, decided by [`EnvelopeHandler::authenticate`]), RUN/PULL
//! (read + write Cypher), BEGIN / COMMIT / ROLLBACK (cross-service
//! transactions), RESET / DISCARD, ROUTE, GOODBYE.
//!
//! Tenancy follows Neo4j's per-transaction database: the `db` a driver
//! sends in `BEGIN` (a transaction) or in an auto-commit `RUN` names the
//! tenant that transaction runs in, and the credential is authorized for it
//! again. HELLO's own `db` (or, when HELLO names none, the tenant a
//! capability is bound to) is the session's tenant for a `BEGIN`/`RUN` that
//! names none.
//!
//! With a [`BoltTls`] the listener speaks only TLS (`bolt+s://`,
//! `neo4j+s://`): the handshake comes before the Bolt magic, as Neo4j
//! drivers do it.

pub mod value;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Number, Value};

use rushdb_protocol::{
    EnvelopeHandler, ErrorCode, LanguageSet, Operation, Principal, ProtocolError, Query,
    RequestContext, RequestEnvelope, StatementLanguage, TransactionMutation, TransactionOperation,
};

/// The listener's certificate chain and private key, as PEM.
#[derive(Clone)]
pub struct BoltTls {
    /// PEM certificate chain.
    pub cert_pem: Vec<u8>,
    /// PEM private key (PKCS#8).
    pub key_pem: Vec<u8>,
}

/// rustls server configuration for `tls`, the same `ring` provider as the
/// other listeners.
fn tls_config(tls: &BoltTls) -> Result<Arc<rustls::ServerConfig>, String> {
    let certs = rustls_pemfile::certs(&mut tls.cert_pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("Bolt TLS: invalid certificate: {error}"))?;
    if certs.is_empty() {
        return Err("Bolt TLS: no certificate in the PEM".into());
    }
    let key = rustls_pemfile::private_key(&mut tls.key_pem.as_slice())
        .map_err(|error| format!("Bolt TLS: invalid private key: {error}"))?
        .ok_or_else(|| "Bolt TLS: no private key in the PEM".to_string())?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("Bolt TLS: {error}"))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|error| format!("Bolt TLS: {error}"))?;
    Ok(Arc::new(config))
}

/// A session's socket: plain, or wrapped in TLS. Timeouts and shutdown act
/// on the socket underneath either.
enum BoltStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl BoltStream {
    fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Tls(stream) => stream.get_ref(),
        }
    }
}

impl Read for BoltStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for BoltStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Magic bytes that begin every Bolt handshake.
const MAGIC: [u8; 4] = [0x60, 0x60, 0xB0, 0x17];
/// The Bolt version we negotiate (Bolt 5.0).
const VERSION_5_0: [u8; 4] = [0x00, 0x00, 0x00, 0x05];

// Bolt struct tags.
const HELLO: u8 = 0x01;
const GOODBYE: u8 = 0x02;
const RESET: u8 = 0x0F;
const RUN: u8 = 0x10;
const BEGIN: u8 = 0x11;
const COMMIT: u8 = 0x12;
const ROLLBACK: u8 = 0x13;
const DISCARD: u8 = 0x2F;
const PULL: u8 = 0x3F;
const ROUTE: u8 = 0x66;
const SUCCESS: u8 = 0x70;
const RECORD: u8 = 0x71;
const IGNORED: u8 = 0x7E;
const FAILURE: u8 = 0x7F;

const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING_ROWS: usize = 100_000;
const MAX_CONNECTIONS: usize = 1024;
const CONNECTION_IO_TIMEOUT: Duration = Duration::from_secs(60);
const AUTH_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

struct ConnectionPermit;

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn acquire_connection() -> Result<ConnectionPermit, String> {
    ACTIVE_CONNECTIONS
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |active| {
            (active < MAX_CONNECTIONS).then_some(active + 1)
        })
        .map(|_| ConnectionPermit)
        .map_err(|_| "bolt: connection limit reached".into())
}

/// Classifies a Cypher statement as a write exactly like Grafeo does
/// (`query_looks_like_mutation`), so read and write intents route to the
/// `Query::Statement` / `Mutation::Statement` envelopes respectively.
#[must_use]
pub fn looks_like_mutation(statement: &str) -> bool {
    // Invalid/unsupported syntax is sent through the mutation envelope so
    // the canonical frontend returns its structured parser error rather than
    // accidentally treating an unknown write as a read.
    rushdb_language::classify_cypher_mutation(statement).unwrap_or(true)
}

// ---- framing --------------------------------------------------------------

/// Read one full (de-chunked) Bolt message from the stream.
fn read_message<S: Read>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut payload = Vec::new();
    loop {
        let mut len = [0u8; 2];
        stream
            .read_exact(&mut len)
            .map_err(|e| format!("bolt: read chunk header: {e}"))?;
        let chunk_len = u16::from_be_bytes(len) as usize;
        if chunk_len == 0 {
            // Chunk terminator: message complete.
            if payload.is_empty() {
                return Err("bolt: empty message".into());
            }
            return Ok(payload);
        }
        if payload.len() + chunk_len > MAX_MESSAGE_BYTES {
            return Err("bolt: message too large".into());
        }
        let start = payload.len();
        payload.resize(start + chunk_len, 0);
        stream
            .read_exact(&mut payload[start..])
            .map_err(|e| format!("bolt: read chunk: {e}"))?;
    }
}

/// Write one Bolt message with chunk framing.
fn write_message<S: Write>(stream: &mut S, payload: &[u8]) -> Result<(), String> {
    let mut offset = 0;
    while offset < payload.len() {
        let chunk = payload.len() - offset;
        let chunk = chunk.min(usize::from(u16::MAX));
        let len = u16::try_from(chunk)
            .expect("chunk is clamped to u16::MAX")
            .to_be_bytes();
        stream.write_all(&len).map_err(|e| e.to_string())?;
        stream
            .write_all(&payload[offset..offset + chunk])
            .map_err(|e| e.to_string())?;
        offset += chunk;
    }
    stream.write_all(&[0x00, 0x00]).map_err(|e| e.to_string())
}

// ---- responses ------------------------------------------------------------

fn success(metadata: Map<String, Value>) -> Vec<u8> {
    let mut out = Vec::new();
    value::encode_struct(SUCCESS, vec![Value::Object(metadata)], &mut out);
    out
}

fn ignored() -> Vec<u8> {
    let mut out = Vec::new();
    value::encode_struct(IGNORED, Vec::new(), &mut out);
    out
}

/// Whether an encoded response is a FAILURE: a one-field struct is the
/// tiny-struct marker followed by its tag.
fn is_failure(message: &[u8]) -> bool {
    message.get(1) == Some(&FAILURE)
}

fn failure(code: &str, message: &str) -> Vec<u8> {
    let mut meta = Map::new();
    meta.insert("code".into(), Value::String(code.to_string()));
    meta.insert("message".into(), Value::String(message.to_string()));
    let mut out = Vec::new();
    value::encode_struct(FAILURE, vec![Value::Object(meta)], &mut out);
    out
}

fn record(values: Vec<Value>) -> Vec<u8> {
    let mut out = Vec::new();
    value::encode_struct(RECORD, vec![Value::Array(values)], &mut out);
    out
}

/// Neo4j-style error code for a protocol error.
fn neo_code(error: &ProtocolError) -> &'static str {
    // Shared error taxonomy: the same ErrorCode maps to the same Neo4j-style
    // status code on every adapter. Add below — do not reorder.
    match error.code {
        ErrorCode::UnsupportedVersion | ErrorCode::PayloadTooLarge => {
            "Neo.ClientError.Request.Invalid"
        }
        ErrorCode::ProtocolViolation
        | ErrorCode::InvalidRequest
        | ErrorCode::LanguageDisabled
        | ErrorCode::Unsupported => "Neo.ClientError.Statement.SyntaxError",
        // Logged in, but the credential does not grant the operation.
        ErrorCode::Unauthorized if error.message.starts_with(FORBIDDEN_PREFIX) => {
            "Neo.ClientError.Security.Forbidden"
        }
        ErrorCode::Unauthorized | ErrorCode::MissingScope | ErrorCode::ScopeMismatch => {
            "Neo.ClientError.Security.Unauthorized"
        }
        ErrorCode::NotFound => "Neo.ClientError.Statement.EntityNotFound",
        // A write of a value a unique index already holds, as Neo4j names it.
        ErrorCode::Conflict if error.message.contains("unique constraint conflict") => {
            "Neo.ClientError.Schema.ConstraintValidationFailed"
        }
        ErrorCode::Conflict => "Neo.ClientError.Constraint.UniqueConstraintViolation",
        ErrorCode::WriteConflict => "Neo.TransientError.Transaction.DeadlockDetected",
        ErrorCode::Cancelled => "Neo.ClientError.Transaction.TransactionTerminated",
        ErrorCode::ResourceExhausted | ErrorCode::Unavailable => {
            "Neo.TransientError.General.DatabaseUnavailable"
        }
        ErrorCode::ExecutionFailed => "Neo.DatabaseError.Execution.Failed",
    }
}

// ---- per-connection state machine ------------------------------------------

/// How a permission refusal starts (shared wording with the server).
const FORBIDDEN_PREFIX: &str = "the session's credential does not grant ";

struct Connection {
    stream: BoltStream,
    handler: Arc<dyn EnvelopeHandler>,
    /// The credential HELLO presented: a `BEGIN` or `RUN` naming another
    /// tenant is authorized with it again, by the server's one rule.
    credential: String,
    /// What HELLO logged in as; `None` until it succeeds, and no operation
    /// is dispatched before.
    session: Option<Target>,
    /// Pending RUN result (buffered rows + column order).
    pending: Option<PendingResult>,
    /// Cross-service transaction opened by BEGIN.
    transaction: Option<OpenTransaction>,
    /// Set by a FAILURE: until RESET, every message but GOODBYE is IGNORED.
    failed: bool,
    /// Server identity used in routing metadata.
    address: String,
}

/// Who an operation runs as, and in which tenant.
#[derive(Clone)]
struct Target {
    principal: Principal,
    /// The tenant scope; `None` names no tenant.
    scope: Option<String>,
}

/// A transaction BEGIN opened: every statement, COMMIT and ROLLBACK in it
/// runs as the tenant and principal BEGIN resolved.
struct OpenTransaction {
    id: String,
    target: Target,
}

/// The tenant a Bolt `db` names: `None` for none, empty, or `neo4j` (the
/// default database drivers may name).
fn requested_tenant(db: Option<&Value>) -> Option<String> {
    db.and_then(Value::as_str)
        .filter(|db| !db.is_empty() && !db.eq_ignore_ascii_case("neo4j"))
        .map(str::to_string)
}

/// The `db` of a BEGIN/RUN/ROUTE `extra` map.
fn extra_tenant(extra: Option<&Value>) -> Option<String> {
    requested_tenant(
        extra
            .and_then(Value::as_object)
            .and_then(|extra| extra.get("db")),
    )
}

struct PendingResult {
    /// The tenant the RUN ran in, reported as `db` in the final summary.
    db: Option<String>,
    fields: Vec<String>,
    rows: Vec<Map<String, Value>>,
    /// Bolt query type of the RUN (`r`, `w` or `rw`), reported again in the
    /// final PULL/DISCARD summary, where drivers read it.
    query_type: &'static str,
    /// Whether the RUN changed data, reported as `stats` in the final summary.
    contains_updates: bool,
}

impl PendingResult {
    /// Metadata of the PULL/DISCARD SUCCESS: `type` and, once the result is
    /// exhausted after a write, `stats`. The engine reports how many
    /// operations a write applied, not their kinds, so the only counter is
    /// `contains-updates`.
    fn summary(&self, has_more: bool) -> Map<String, Value> {
        let mut meta = Map::new();
        meta.insert("type".into(), Value::String(self.query_type.into()));
        if !has_more && self.contains_updates {
            let mut stats = Map::new();
            stats.insert("contains-updates".into(), Value::Bool(true));
            meta.insert("stats".into(), Value::Object(stats));
        }
        meta.insert("has_more".into(), Value::Bool(has_more));
        meta
    }
}

enum MessageResponse {
    Buffered(Vec<Vec<u8>>),
    StreamPull(Vec<Value>),
}

fn pull_window(fields: &[Value]) -> Result<usize, String> {
    if fields.len() > 1 {
        return Err("bolt: PULL/DISCARD accepts at most one metadata map".to_string());
    }
    let Some(first) = fields.first() else {
        return Ok(usize::MAX);
    };
    let Some(meta) = first.as_object() else {
        return Err("bolt: PULL/DISCARD metadata must be a map".to_string());
    };
    let Some(raw) = meta.get("n") else {
        return Ok(usize::MAX);
    };
    let n = raw
        .as_i64()
        .ok_or_else(|| "bolt: PULL/DISCARD `n` must be an integer".to_string())?;
    // Bolt uses -1 to request all remaining rows. Other negative windows are
    // malformed and must fail closed.
    if n == -1 {
        return Ok(usize::MAX);
    }
    let n = usize::try_from(n)
        .map_err(|_| "bolt: PULL/DISCARD `n` must be non-negative or -1".to_string())?;
    Ok(n)
}

fn discard_pending(pending: &mut PendingResult, window: usize) -> bool {
    let count = window.min(pending.rows.len());
    pending.rows.drain(..count);
    !pending.rows.is_empty()
}

impl Connection {
    /// Every envelope carries the target's scope in its context too: the
    /// executor requires the envelope scope to match the transport scope.
    fn execute(
        &self,
        target: &Target,
        mut envelope: RequestEnvelope,
    ) -> Result<Value, ProtocolError> {
        let permission = rushdb_protocol::operation_permission(&envelope.operation);
        if !target.principal.allows(permission) {
            return Err(ProtocolError::new(
                ErrorCode::Unauthorized,
                format!("{FORBIDDEN_PREFIX}`{permission}`"),
            ));
        }
        envelope.context.scope.clone_from(&target.scope);
        // Typed rows: Bolt sends temporal values, durations and points as
        // its own structures (`value::encode_value`).
        let response = self.handler.execute_typed(envelope, target.scope.clone())?;
        serde_json::to_value(response.response)
            .map_err(|e| ProtocolError::new(ErrorCode::ExecutionFailed, e.to_string()))
    }

    /// Who a `BEGIN`, auto-commit `RUN` or `ROUTE` naming `requested` runs
    /// as. Naming no tenant, or the session's, keeps the session; another
    /// tenant is authorized again with the HELLO credential, so a capability
    /// bound to one tenant is forbidden every other, while the boot token may
    /// name any.
    fn target(&self, requested: Option<String>) -> Result<Target, ProtocolError> {
        let session = self.session.as_ref().ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::Unauthorized,
                "HELLO authentication is required before this operation.",
            )
        })?;
        let Some(tenant) = requested else {
            return Ok(session.clone());
        };
        if session.scope.as_deref() == Some(tenant.as_str()) {
            return Ok(session.clone());
        }
        match self.handler.authenticate(&self.credential, Some(&tenant)) {
            Ok(principal) => Ok(Target {
                principal,
                scope: Some(tenant),
            }),
            Err(_) => Err(ProtocolError::new(
                ErrorCode::Unauthorized,
                format!("{FORBIDDEN_PREFIX}tenant `{tenant}`"),
            )),
        }
    }

    fn handle_decoded(&mut self, decoded: &Value) -> Result<MessageResponse, String> {
        let tag = value::struct_tag(decoded).ok_or("bolt: message is not a struct")?;
        let fields = value::struct_fields(decoded);
        if tag != HELLO && tag != GOODBYE && self.session.is_none() {
            return Ok(MessageResponse::Buffered(vec![failure(
                "Neo.ClientError.Security.Unauthorized",
                "HELLO authentication is required before this operation.",
            )]));
        }
        if self.failed && tag != RESET && tag != GOODBYE {
            return Ok(MessageResponse::Buffered(vec![ignored()]));
        }
        match tag {
            HELLO => Ok(MessageResponse::Buffered(self.handle_hello(&fields))),
            RUN => self.handle_run(&fields).map(MessageResponse::Buffered),
            PULL => Ok(MessageResponse::StreamPull(fields)),
            BEGIN => self.handle_begin(&fields).map(MessageResponse::Buffered),
            COMMIT => Ok(MessageResponse::Buffered(self.handle_commit())),
            ROLLBACK => Ok(MessageResponse::Buffered(self.handle_rollback())),
            RESET => {
                // RESET clears a failure and ends any open transaction, so a
                // later RUN auto-commits instead of staging into an abandoned one.
                self.failed = false;
                self.pending = None;
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = self.rollback(transaction) {
                        return Ok(MessageResponse::Buffered(vec![failure(
                            neo_code(&error),
                            &error.message,
                        )]));
                    }
                }
                Ok(MessageResponse::Buffered(vec![success(Map::new())]))
            }
            DISCARD => Ok(MessageResponse::Buffered(self.handle_discard(&fields))),
            ROUTE => Ok(MessageResponse::Buffered(self.handle_route(&fields))),
            GOODBYE => Ok(MessageResponse::Buffered(Vec::new())),
            other => Err(format!("bolt: unsupported message tag 0x{other:02x}")),
        }
    }

    fn handle_hello(&mut self, fields: &[Value]) -> Vec<Vec<u8>> {
        let meta = fields
            .first()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let scheme = meta
            .get("scheme")
            .and_then(Value::as_str)
            .unwrap_or("basic");
        // `scheme: "none"` presents no credential; it logs in only where
        // the server accepts an empty one.
        let credentials = match scheme {
            "none" => "",
            _ => meta
                .get("credentials")
                .and_then(Value::as_str)
                .unwrap_or(""),
        };
        // A `db` here selects the session's tenant (multitenant mode); a
        // single-tenant server refuses statements sent under one. Drivers
        // name none here: a capability then logs in to the tenant it is
        // bound to, and the boot token to none.
        let session = match requested_tenant(meta.get("db")) {
            Some(tenant) => {
                self.handler
                    .authenticate(credentials, Some(&tenant))
                    .map(|principal| Target {
                        principal,
                        scope: Some(tenant),
                    })
            }
            None => self
                .handler
                .authenticate_session(credentials)
                .map(|(principal, scope)| Target { principal, scope }),
        };
        let Ok(session) = session else {
            self.session = None;
            self.credential.clear();
            return vec![failure(
                "Neo.ClientError.Security.Unauthorized",
                "The client is unauthorized due to authentication failure.",
            )];
        };
        self.session = Some(session);
        self.credential = credentials.to_string();
        let mut resp = Map::new();
        resp.insert("server".into(), Value::String("RushDB/1.0".into()));
        resp.insert("connection_id".into(), Value::String("bolt-1".into()));
        let hints = Map::new();
        resp.insert("hints".into(), Value::Object(hints));
        vec![success(resp)]
    }

    fn run_envelope(
        &self,
        target: &Target,
        statement: &str,
        parameters: Option<Value>,
    ) -> Result<Value, ProtocolError> {
        let language = StatementLanguage::Cypher;
        let mutation = looks_like_mutation(statement);
        // Inside an open transaction a write is staged; its exact delta commits
        // or rolls back with the transaction. A read runs against committed
        // data, as reads in a transaction do on every other transport.
        if let (Some(transaction), true) = (&self.transaction, mutation) {
            let tx_id = &transaction.id;
            let envelope = RequestEnvelope {
                protocol_version: 1,
                request_id: None,
                context: RequestContext::default(),
                operation: Operation::Transaction {
                    transaction: TransactionOperation::Stage {
                        transaction_id: tx_id.clone(),
                        mutation: Box::new(TransactionMutation::Statement {
                            language,
                            statement: statement.to_string(),
                            parameters,
                        }),
                    },
                },
            };
            return self.execute(target, envelope);
        }
        if mutation {
            let envelope = RequestEnvelope {
                protocol_version: 1,
                request_id: None,
                context: RequestContext::default(),
                operation: Operation::Mutate {
                    mutation: rushdb_protocol::Mutation::Statement {
                        language,
                        statement: statement.to_string(),
                        parameters,
                    },
                },
            };
            self.execute(target, envelope)
        } else {
            let envelope = RequestEnvelope {
                protocol_version: 1,
                request_id: None,
                context: RequestContext::default(),
                operation: Operation::Query {
                    query: Query::Statement {
                        language,
                        statement: statement.to_string(),
                        parameters,
                    },
                },
            };
            self.execute(target, envelope)
        }
    }

    fn handle_run(&mut self, fields: &[Value]) -> Result<Vec<Vec<u8>>, String> {
        let statement = fields
            .first()
            .and_then(Value::as_str)
            .ok_or("bolt: RUN needs a statement string")?
            .to_string();
        let parameters = match fields
            .get(1)
            .cloned()
            .map(value::typed_parameter)
            .transpose()
        {
            Ok(parameters) => parameters,
            Err(message) => {
                return Ok(vec![failure(
                    "Neo.ClientError.Statement.TypeError",
                    &message,
                )]);
            }
        };
        // An auto-commit RUN runs in the tenant its `db` names; a RUN in a
        // transaction runs in the transaction's, and may not name another.
        let requested = extra_tenant(fields.get(2));
        let target = match &self.transaction {
            Some(transaction) => {
                if requested.is_some() && requested != transaction.target.scope {
                    return Ok(vec![failure(
                        "Neo.ClientError.Request.Invalid",
                        "a RUN inside a transaction cannot name another database",
                    )]);
                }
                Ok(transaction.target.clone())
            }
            None => self.target(requested),
        };
        let target = match target {
            Ok(target) => target,
            Err(error) => return Ok(vec![failure(neo_code(&error), &error.message)]),
        };
        let result = self.run_envelope(&target, &statement, parameters);
        match result {
            Ok(response) => {
                let rows = response
                    .get("rows")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if rows.len() > MAX_PENDING_ROWS {
                    return Ok(vec![failure(
                        "Neo.TransientError.General.DatabaseUnavailable",
                        "RUN result exceeds the bounded Bolt pending-result limit; use a smaller query page.",
                    )]);
                }
                let mut row_maps = Vec::with_capacity(rows.len());
                let mut fields_order: Vec<String> = Vec::new();
                for row in rows {
                    let obj = row.as_object().cloned().unwrap_or_default();
                    if fields_order.is_empty() {
                        fields_order = obj.keys().cloned().collect();
                    }
                    row_maps.push(obj);
                }
                let mut meta = Map::new();
                meta.insert(
                    "fields".into(),
                    Value::Array(
                        fields_order
                            .iter()
                            .map(|f| Value::String(f.clone()))
                            .collect(),
                    ),
                );
                let write = looks_like_mutation(&statement);
                let query_type = match (write, fields_order.is_empty()) {
                    (false, _) => "r",
                    (true, true) => "w",
                    (true, false) => "rw",
                };
                // An auto-commit write reports what it applied; a staged one
                // was refused unless it changes something.
                let contains_updates = write
                    && match response.get("kind").and_then(Value::as_str) {
                        Some("statementMutation") => response
                            .get("affected")
                            .and_then(Value::as_u64)
                            .is_some_and(|affected| affected > 0),
                        Some("transactionStaged") => true,
                        _ => false,
                    };
                meta.insert("type".into(), Value::String(query_type.into()));
                self.pending = Some(PendingResult {
                    db: target.scope,
                    fields: fields_order,
                    rows: row_maps,
                    query_type,
                    contains_updates,
                });
                Ok(vec![success(meta)])
            }
            Err(error) => {
                let code = neo_code(&error);
                Ok(vec![failure(code, &error.message)])
            }
        }
    }

    /// Stream a PULL response directly to the peer in bounded batches.
    ///
    /// The Bolt `n=-1` operation can legitimately return every pending row.
    /// Keeping the rows in `pending` is already bounded by `MAX_PENDING_ROWS`,
    /// but constructing a second vector containing every encoded response would
    /// unnecessarily double the peak memory. Each batch is encoded and written
    /// before the next one is drained.
    fn stream_pull(&mut self, fields: &[Value]) -> Result<(), String> {
        let Some(mut pending) = self.pending.take() else {
            self.failed = true;
            write_message(
                &mut self.stream,
                &failure(
                    "Neo.ClientError.Statement.ExecutionFailed",
                    "PULL with no pending RUN",
                ),
            )?;
            return Ok(());
        };
        let window = match pull_window(fields) {
            Ok(window) => window,
            Err(error) => {
                self.pending = Some(pending);
                self.failed = true;
                write_message(
                    &mut self.stream,
                    &failure("Neo.ClientError.Request.Invalid", &error),
                )?;
                return Ok(());
            }
        };
        let count = window.min(pending.rows.len());
        let fields_order = pending.fields.clone();
        // Borrow the requested prefix while encoding each record, then remove
        // it once the writes succeed. This preserves the protocol window
        // without allocating a second Vec containing the whole response.
        for row in pending.rows.iter().take(count) {
            let values = fields_order
                .iter()
                .map(|field| row.get(field).cloned().unwrap_or(Value::Null))
                .collect();
            write_message(&mut self.stream, &record(values))?;
        }
        pending.rows.drain(..count);
        let has_more = !pending.rows.is_empty();
        let mut meta = pending.summary(has_more);
        if let Some(db) = &pending.db {
            meta.insert("db".into(), Value::String(db.clone()));
        }
        if has_more {
            self.pending = Some(pending);
        }
        write_message(&mut self.stream, &success(meta))
    }

    fn handle_discard(&mut self, fields: &[Value]) -> Vec<Vec<u8>> {
        let Some(mut pending) = self.pending.take() else {
            return vec![failure(
                "Neo.ClientError.Statement.ExecutionFailed",
                "DISCARD with no pending RUN",
            )];
        };
        let window = match pull_window(fields) {
            Ok(window) => window,
            Err(error) => {
                self.pending = Some(pending);
                return vec![failure("Neo.ClientError.Request.Invalid", &error)];
            }
        };
        let has_more = discard_pending(&mut pending, window);
        let meta = pending.summary(has_more);
        if has_more {
            self.pending = Some(pending);
        }
        vec![success(meta)]
    }

    fn handle_begin(&mut self, fields: &[Value]) -> Result<Vec<Vec<u8>>, String> {
        // The whole transaction runs in the tenant BEGIN's `db` names.
        let target = match self.target(extra_tenant(fields.first())) {
            Ok(target) => target,
            Err(error) => return Ok(vec![failure(neo_code(&error), &error.message)]),
        };
        let envelope = RequestEnvelope {
            protocol_version: 1,
            request_id: None,
            context: RequestContext::default(),
            operation: Operation::Transaction {
                transaction: TransactionOperation::Begin {
                    ttl_ms: None,
                    autocommit: false,
                },
            },
        };
        match self.execute(&target, envelope) {
            Ok(response) => {
                let tx_id = response
                    .get("transactionId")
                    .or_else(|| response.get("transaction_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tx_id = tx_id.ok_or("bolt: BEGIN response missing transaction id")?;
                self.transaction = Some(OpenTransaction { id: tx_id, target });
                Ok(vec![success(Map::new())])
            }
            Err(error) => Ok(vec![failure(neo_code(&error), &error.message)]),
        }
    }

    fn handle_commit(&mut self) -> Vec<Vec<u8>> {
        let Some(transaction) = self.transaction.take() else {
            return vec![failure(
                "Neo.ClientError.Transaction.TransactionNotFound",
                "COMMIT with no open transaction",
            )];
        };
        let envelope = RequestEnvelope {
            protocol_version: 1,
            request_id: None,
            context: RequestContext::default(),
            operation: Operation::Transaction {
                transaction: TransactionOperation::Commit {
                    transaction_id: transaction.id,
                },
            },
        };
        match self.execute(&transaction.target, envelope) {
            Ok(_) => vec![success(Map::new())],
            Err(error) => vec![failure(neo_code(&error), &error.message)],
        }
    }

    fn handle_rollback(&mut self) -> Vec<Vec<u8>> {
        let Some(transaction) = self.transaction.take() else {
            return vec![failure(
                "Neo.ClientError.Transaction.TransactionNotFound",
                "ROLLBACK with no open transaction",
            )];
        };
        match self.rollback(transaction) {
            Ok(_) => vec![success(Map::new())],
            Err(error) => vec![failure(neo_code(&error), &error.message)],
        }
    }

    fn rollback(&self, transaction: OpenTransaction) -> Result<Value, ProtocolError> {
        self.execute(
            &transaction.target,
            RequestEnvelope {
                protocol_version: 1,
                request_id: None,
                context: RequestContext::default(),
                operation: Operation::Transaction {
                    transaction: TransactionOperation::Rollback {
                        transaction_id: transaction.id,
                    },
                },
            },
        )
    }

    fn handle_route(&mut self, fields: &[Value]) -> Vec<Vec<u8>> {
        // ROUTE's third field is the `extra` map (`{db, imp_user}`); the
        // table is for the tenant it names, authorized like a BEGIN.
        let target = match self.target(extra_tenant(fields.get(2))) {
            Ok(target) => target,
            Err(error) => return vec![failure(neo_code(&error), &error.message)],
        };
        // Single node: this server routes, reads and writes. Drivers reject a
        // table without routers and readers.
        let servers = ["ROUTE", "READ", "WRITE"]
            .into_iter()
            .map(|role| {
                let mut server = Map::new();
                server.insert(
                    "addresses".into(),
                    Value::Array(vec![Value::String(self.address.clone())]),
                );
                server.insert("role".into(), Value::String(role.into()));
                Value::Object(server)
            })
            .collect();
        // `rt` is the table itself: `ttl` (seconds), `db`, `servers`.
        let mut rt = Map::new();
        rt.insert("ttl".into(), Number::from(3000).into());
        if let Some(db) = target.scope {
            rt.insert("db".into(), Value::String(db));
        }
        rt.insert("servers".into(), Value::Array(servers));
        let mut meta = Map::new();
        meta.insert("rt".into(), Value::Object(rt));
        vec![success(meta)]
    }
}

// ---- server ---------------------------------------------------------------

/// Bolt transport server mirroring the gRPC/pgwire adapters.
pub struct BoltServer {
    handler: Option<Arc<dyn EnvelopeHandler>>,
    listener: Option<TcpListener>,
    /// With a certificate the listener speaks only TLS.
    tls: Option<Arc<rustls::ServerConfig>>,
    /// The `host:port` a `ROUTE` answer names; the bound address by default.
    advertised_address: Option<String>,
}

impl BoltServer {
    /// A server that does not bind (no bolt-port configured / cypher disabled).
    #[must_use]
    pub fn disabled() -> Self {
        BoltServer {
            handler: None,
            listener: None,
            tls: None,
            advertised_address: None,
        }
    }

    /// Whether this server was created disabled (nothing will be served).
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.listener.is_none()
    }

    /// Pre-bind the listener and return the bound port. With `tls` the
    /// listener speaks only TLS; `advertised_address` is what `ROUTE` names.
    ///
    /// # Errors
    ///
    /// Returns an error if the certificate is invalid, the address cannot be
    /// bound or its local address cannot be read.
    pub fn bind(
        handler: Arc<dyn EnvelopeHandler>,
        listen_addr: &str,
        port: u16,
        tls: Option<&BoltTls>,
        advertised_address: Option<String>,
    ) -> Result<(Self, u16), String> {
        let tls = tls.map(tls_config).transpose()?;
        let listener = TcpListener::bind((listen_addr, port)).map_err(|e| e.to_string())?;
        let bound = listener.local_addr().map_err(|e| e.to_string())?.port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("set bolt listener nonblocking: {e}"))?;
        Ok((
            BoltServer {
                handler: Some(handler),
                listener: Some(listener),
                tls,
                advertised_address,
            },
            bound,
        ))
    }

    /// Serve on the caller-owned thread, retaining and draining connection workers.
    ///
    /// Does nothing when the server was created with [`BoltServer::disabled`].
    ///
    /// # Errors
    /// Returns an error when a connection panics or exceeds the drain deadline.
    pub fn serve_forever(&mut self) -> Result<(), String> {
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        let Some(handler) = self.handler.take() else {
            return Ok(());
        };
        let tls = self.tls.take();
        let local_addr = self
            .advertised_address
            .take()
            .unwrap_or_else(|| listener.local_addr().map_or_default(|a| a.to_string()));
        let mut connections: Vec<(TcpStream, std::thread::JoinHandle<()>)> = Vec::new();
        while !handler.shutdown_requested() {
            // Reap completed sessions so an idle long-lived listener does not
            // retain one handle per historical connection.
            let mut index = 0;
            while index < connections.len() {
                if connections[index].1.is_finished() {
                    let (_, worker) = connections.swap_remove(index);
                    let _ = worker.join();
                } else {
                    index += 1;
                }
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if connections.len() >= 1024 {
                        // Bound the thread/socket ownership ledger. The client
                        // may reconnect after existing sessions finish.
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                        continue;
                    }
                    let Ok(control) = stream.try_clone() else {
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let handler = Arc::clone(&handler);
                    let tls = tls.clone();
                    let address = local_addr.clone();
                    connections.push((
                        control,
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, handler, address, tls);
                        }),
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        drop(listener);
        // Close blocked handshake/read/write calls before joining. Rust cannot
        // forcibly terminate a provider executing inside a connection thread.
        for (socket, _) in &connections {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut failed = false;
        for (_, worker) in connections {
            while !worker.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if worker.is_finished() {
                failed |= worker.join().is_err();
            } else {
                // The process lifecycle owner must treat an uncooperative
                // provider as a failed shutdown, never a clean close.
                failed = true;
            }
        }
        if failed {
            Err("Bolt connection shutdown incomplete".into())
        } else {
            Ok(())
        }
    }
}

/// Serve a single Bolt connection (handshake + message loop).
///
/// # Errors
///
/// Returns an error if the handshake or a response cannot be written to the
/// socket.
pub fn handle_connection(
    stream: TcpStream,
    handler: Arc<dyn EnvelopeHandler>,
    address: String,
    tls: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), String> {
    handle_connection_with_timeouts(
        stream,
        handler,
        address,
        tls,
        AUTH_IDLE_TIMEOUT,
        CONNECTION_IO_TIMEOUT,
    )
}

fn handle_connection_with_timeouts(
    stream: TcpStream,
    handler: Arc<dyn EnvelopeHandler>,
    address: String,
    tls: Option<Arc<rustls::ServerConfig>>,
    auth_idle_timeout: Duration,
    connection_io_timeout: Duration,
) -> Result<(), String> {
    let _permit = acquire_connection()?;
    stream
        .set_read_timeout(Some(auth_idle_timeout))
        .map_err(|error| format!("bolt: set read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(connection_io_timeout))
        .map_err(|error| format!("bolt: set write timeout: {error}"))?;
    // Direct TLS, as Neo4j drivers do it: the TLS handshake precedes the Bolt
    // magic. A plaintext handshake against a TLS listener fails the TLS
    // layer's first read and closes the connection.
    let mut stream = match tls {
        Some(config) => BoltStream::Tls(Box::new(rustls::StreamOwned::new(
            rustls::ServerConnection::new(config)
                .map_err(|error| format!("bolt: TLS session: {error}"))?,
            stream,
        ))),
        None => BoltStream::Plain(stream),
    };
    if !handshake(&mut stream)? {
        return Ok(());
    }
    let mut connection = Connection {
        stream,
        handler,
        credential: String::new(),
        session: None,
        pending: None,
        transaction: None,
        failed: false,
        address,
    };
    loop {
        // Stop accepting additional work once the owning service begins its
        // bounded drain. The current request, if any, has already been
        // written before the loop reaches this point.
        if connection.handler.shutdown_requested() {
            return Ok(());
        }
        let Ok(message) = read_message(&mut connection.stream) else {
            // connection closed / protocol error
            return Ok(());
        };
        let Ok(decoded) = value::decode(&message) else {
            connection.failed = true;
            write_message(
                &mut connection.stream,
                &failure("Neo.DatabaseError.General.UnknownError", "protocol error"),
            )?;
            continue;
        };
        let response = match connection.handle_decoded(&decoded) {
            Ok(response) => response,
            Err(_) => MessageResponse::Buffered(vec![failure(
                "Neo.DatabaseError.General.UnknownError",
                "protocol error",
            )]),
        };
        if connection.session.is_some() {
            connection
                .stream
                .socket()
                .set_read_timeout(Some(connection_io_timeout))
                .map_err(|error| format!("bolt: set read timeout: {error}"))?;
        }
        match response {
            MessageResponse::StreamPull(fields) => connection.stream_pull(&fields)?,
            MessageResponse::Buffered(responses) => {
                if responses.is_empty() {
                    // GOODBYE.
                    return Ok(());
                }
                for response in responses {
                    connection.failed |= is_failure(&response);
                    write_message(&mut connection.stream, &response)?;
                }
            }
        }
    }
}

/// Bolt handshake: verify magic, negotiate v5, and respond.
fn handshake<S: Read + Write>(stream: &mut S) -> Result<bool, String> {
    let mut header = [0u8; 20];
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("bolt: handshake read: {e}"))?;
    if header[0..4] != MAGIC {
        return Err("bolt: invalid handshake magic".into());
    }
    let mut accepted = false;
    for proposal in header[4..].as_chunks::<4>().0 {
        // Bolt 5.x proposals encode major version 5 in the final byte.
        if proposal[3] == 5 {
            accepted = true;
            break;
        }
    }
    if accepted {
        stream.write_all(&VERSION_5_0).map_err(|e| e.to_string())?;
        Ok(true)
    } else {
        stream.write_all(&[0u8; 4]).map_err(|e| e.to_string())?;
        Ok(false)
    }
}

/// Default language enablement for the Bolt transport: cypher must be enabled.
#[must_use]
pub fn requires_languages() -> LanguageSet {
    LanguageSet {
        cypher: true,
        ..Default::default()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    #[test]
    fn mutation_classifier_ignores_strings_and_comments() {
        assert!(looks_like_mutation("CREATE (n {name: 'read'})"));
        assert!(!looks_like_mutation(
            "MATCH (n) WHERE n.name = 'CREATE' RETURN n"
        ));
        assert!(!looks_like_mutation(
            "// CREATE is documentation\nMATCH (n) RETURN n"
        ));
        assert!(looks_like_mutation("MATCH (n) SET n.seen = true RETURN n"));
    }

    #[test]
    fn discard_obeys_bounded_window_and_reports_remaining_rows() {
        let mut pending = PendingResult {
            db: None,
            fields: vec!["x".into()],
            query_type: "r",
            contains_updates: false,
            rows: (0..3).map(|_| Map::new()).collect(),
        };
        assert!(discard_pending(&mut pending, 2));
        assert_eq!(pending.rows.len(), 1);
        assert!(!discard_pending(&mut pending, 10));
        assert!(pending.rows.is_empty());
    }

    #[test]
    fn pull_window_accepts_bolt_unbounded_window_and_rejects_other_negatives() {
        let malformed = Value::String("ten".into());
        let unbounded = Value::Number((-1).into());
        let negative = Value::Number((-2).into());
        assert!(pull_window(&[]).is_ok());
        assert!(pull_window(&[Value::String("metadata".into())]).is_err());
        assert!(pull_window(&[Value::Object(Map::new()), Value::Object(Map::new())]).is_err());
        assert!(pull_window(&[Value::Object(
            [("n".into(), malformed)].into_iter().collect(),
        )])
        .is_err());
        assert_eq!(
            pull_window(&[Value::Object(
                [("n".into(), unbounded)].into_iter().collect(),
            )])
            .unwrap(),
            usize::MAX
        );
        assert!(pull_window(&[Value::Object(
            [("n".into(), negative)].into_iter().collect(),
        )])
        .is_err());
        assert_eq!(
            pull_window(&[Value::Object(
                [("n".into(), Value::Number(50_000.into()))]
                    .into_iter()
                    .collect(),
            )])
            .unwrap(),
            50_000
        );
    }

    #[test]
    fn discard_accepts_finite_windows_larger_than_internal_pull_batch() {
        let mut pending = PendingResult {
            db: None,
            fields: vec!["x".into()],
            query_type: "r",
            contains_updates: false,
            rows: (0..10_001).map(|_| Map::new()).collect(),
        };
        let window = pull_window(&[Value::Object(
            [("n".into(), Value::Number(10_001.into()))]
                .into_iter()
                .collect(),
        )])
        .expect("finite Bolt window");
        assert!(!discard_pending(&mut pending, window));
        assert!(pending.rows.is_empty());
    }

    #[test]
    fn discard_unbounded_window_consumes_more_than_internal_pull_batch() {
        let mut pending = PendingResult {
            db: None,
            fields: vec!["x".into()],
            query_type: "r",
            contains_updates: false,
            rows: (0..10_001).map(|_| Map::new()).collect(),
        };
        assert!(!discard_pending(&mut pending, usize::MAX));
        assert!(pending.rows.is_empty());
    }

    #[test]
    fn pull_streams_finite_window_above_batch_without_materializing_responses() {
        pull_stream_boundary(10_001, 10_002, true);
        pull_stream_boundary(usize::MAX, 10_001, false);
    }

    fn pull_stream_boundary(window: usize, total_rows: usize, expect_remaining: bool) {
        struct NoopHandler;
        impl EnvelopeHandler for NoopHandler {
            fn authenticate(
                &self,
                credential: &str,
                _scope: Option<&str>,
            ) -> Result<Principal, ProtocolError> {
                if credential == "token" {
                    Ok(Principal::Operator)
                } else {
                    Err(ProtocolError::new(ErrorCode::Unauthorized, "invalid token"))
                }
            }
            fn execute(
                &self,
                _envelope: RequestEnvelope,
                _scope: Option<String>,
            ) -> Result<rushdb_protocol::ResponseEnvelope, ProtocolError> {
                Err(ProtocolError::new(ErrorCode::ExecutionFailed, "unused"))
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("local address");
        let client = TcpStream::connect(address).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let mut connection = Connection {
            stream: BoltStream::Plain(server),
            handler: Arc::new(NoopHandler),
            credential: "token".into(),
            session: Some(Target {
                principal: Principal::Operator,
                scope: None,
            }),
            pending: Some(PendingResult {
                db: None,
                fields: vec!["x".into()],
                query_type: "r",
                contains_updates: false,
                rows: (0..total_rows)
                    .map(|value| {
                        [("x".into(), Value::Number(value.into()))]
                            .into_iter()
                            .collect()
                    })
                    .collect(),
            }),
            transaction: None,
            failed: false,
            address: address.to_string(),
        };
        let raw_window = if window == usize::MAX {
            Value::Number((-1).into())
        } else {
            Value::Number(window.into())
        };
        let metadata = [("n".into(), raw_window)].into_iter().collect();
        connection
            .stream_pull(&[Value::Object(metadata)])
            .expect("stream pull");

        let mut client = client;
        for expected in 0..total_rows.min(window) {
            let message = read_message(&mut client).expect("record");
            let decoded = value::decode(&message).expect("decode record");
            assert_eq!(value::struct_tag(&decoded), Some(RECORD));
            let fields = value::struct_fields(&decoded);
            assert_eq!(
                fields[0].as_array().and_then(|values| values.first()),
                Some(&Value::Number(expected.into()))
            );
        }
        let success_message = read_message(&mut client).expect("success");
        let success = value::decode(&success_message).expect("decode success");
        assert_eq!(value::struct_tag(&success), Some(SUCCESS));
        let success_fields = value::struct_fields(&success);
        let metadata = success_fields[0].as_object().expect("metadata");
        assert_eq!(metadata["has_more"], Value::Bool(expect_remaining));
        assert_eq!(
            connection.pending.as_ref().map(|p| p.rows.len()),
            expect_remaining.then_some(total_rows - window.min(total_rows))
        );
    }

    #[test]
    fn bolt_error_taxonomy_is_complete_and_stable() {
        let cases: &[(ErrorCode, &str)] = &[
            (
                ErrorCode::UnsupportedVersion,
                "Neo.ClientError.Request.Invalid",
            ),
            (
                ErrorCode::ProtocolViolation,
                "Neo.ClientError.Statement.SyntaxError",
            ),
            (
                ErrorCode::InvalidRequest,
                "Neo.ClientError.Statement.SyntaxError",
            ),
            (
                ErrorCode::Unauthorized,
                "Neo.ClientError.Security.Unauthorized",
            ),
            (
                ErrorCode::MissingScope,
                "Neo.ClientError.Security.Unauthorized",
            ),
            (
                ErrorCode::ScopeMismatch,
                "Neo.ClientError.Security.Unauthorized",
            ),
            (
                ErrorCode::NotFound,
                "Neo.ClientError.Statement.EntityNotFound",
            ),
            (
                ErrorCode::Conflict,
                "Neo.ClientError.Constraint.UniqueConstraintViolation",
            ),
            (
                ErrorCode::WriteConflict,
                "Neo.TransientError.Transaction.DeadlockDetected",
            ),
            (
                ErrorCode::Cancelled,
                "Neo.ClientError.Transaction.TransactionTerminated",
            ),
            (
                ErrorCode::ResourceExhausted,
                "Neo.TransientError.General.DatabaseUnavailable",
            ),
            (
                ErrorCode::Unavailable,
                "Neo.TransientError.General.DatabaseUnavailable",
            ),
            (
                ErrorCode::ExecutionFailed,
                "Neo.DatabaseError.Execution.Failed",
            ),
            (
                ErrorCode::LanguageDisabled,
                "Neo.ClientError.Statement.SyntaxError",
            ),
            (
                ErrorCode::Unsupported,
                "Neo.ClientError.Statement.SyntaxError",
            ),
            (
                ErrorCode::PayloadTooLarge,
                "Neo.ClientError.Request.Invalid",
            ),
        ];
        for (code, expected) in cases {
            let err = ProtocolError::new(*code, "x");
            assert_eq!(neo_code(&err), *expected, "{code:?}");
        }
    }

    #[test]
    fn unauthenticated_idle_connection_is_closed_by_deadline() {
        struct NoopHandler;
        impl EnvelopeHandler for NoopHandler {
            fn authenticate(
                &self,
                credential: &str,
                _scope: Option<&str>,
            ) -> Result<Principal, ProtocolError> {
                if credential == "token" {
                    Ok(Principal::Operator)
                } else {
                    Err(ProtocolError::new(ErrorCode::Unauthorized, "invalid token"))
                }
            }
            fn execute(
                &self,
                _envelope: RequestEnvelope,
                _scope: Option<String>,
            ) -> Result<rushdb_protocol::ResponseEnvelope, ProtocolError> {
                Err(ProtocolError::new(ErrorCode::ExecutionFailed, "unused"))
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("local address");
        let client = TcpStream::connect(address).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let task = std::thread::spawn(move || {
            handle_connection_with_timeouts(
                server,
                Arc::new(NoopHandler),
                address.to_string(),
                None,
                Duration::from_millis(20),
                Duration::from_millis(20),
            )
            .expect("idle timeout closes connection cleanly");
        });

        let mut client = client;
        let mut handshake = Vec::from(MAGIC);
        handshake.extend_from_slice(&[0, 0, 0, 5]);
        handshake.extend_from_slice(&[0, 0, 0, 4]);
        handshake.extend_from_slice(&[0, 0, 0, 3]);
        handshake.extend_from_slice(&[0, 0, 0, 2]);
        client.write_all(&handshake).expect("handshake");
        let mut version = [0; 4];
        client.read_exact(&mut version).expect("version");
        assert_eq!(version, VERSION_5_0);
        task.join().expect("server thread");
    }

    #[test]
    fn authenticated_idle_connection_uses_the_normal_io_deadline() {
        struct NoopHandler;
        impl EnvelopeHandler for NoopHandler {
            fn authenticate(
                &self,
                credential: &str,
                _scope: Option<&str>,
            ) -> Result<Principal, ProtocolError> {
                if credential == "token" {
                    Ok(Principal::Operator)
                } else {
                    Err(ProtocolError::new(ErrorCode::Unauthorized, "invalid token"))
                }
            }
            fn execute(
                &self,
                _envelope: RequestEnvelope,
                _scope: Option<String>,
            ) -> Result<rushdb_protocol::ResponseEnvelope, ProtocolError> {
                Err(ProtocolError::new(ErrorCode::ExecutionFailed, "unused"))
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("local address");
        let client = TcpStream::connect(address).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let task = std::thread::spawn(move || {
            handle_connection_with_timeouts(
                server,
                Arc::new(NoopHandler),
                address.to_string(),
                None,
                Duration::from_secs(1),
                Duration::from_millis(20),
            )
            .expect("idle timeout closes connection cleanly");
        });

        let mut client = client;
        let mut handshake = Vec::from(MAGIC);
        handshake.extend_from_slice(&[0, 0, 0, 5]);
        handshake.extend_from_slice(&[0, 0, 0, 4]);
        handshake.extend_from_slice(&[0, 0, 0, 3]);
        handshake.extend_from_slice(&[0, 0, 0, 2]);
        client.write_all(&handshake).expect("handshake");
        let mut version = [0; 4];
        client.read_exact(&mut version).expect("version");

        let mut hello = Map::new();
        hello.insert("scheme".into(), Value::String("basic".into()));
        hello.insert("credentials".into(), Value::String("token".into()));
        let mut payload = Vec::new();
        value::encode_struct(HELLO, vec![Value::Object(hello)], &mut payload);
        write_message(&mut client, &payload).expect("hello");
        let response = read_message(&mut client).expect("hello response");
        assert_eq!(
            value::struct_tag(&value::decode(&response).expect("decode")),
            Some(SUCCESS)
        );
        task.join().expect("server thread");
    }

    #[test]
    fn active_session_closes_before_accepting_more_work_during_shutdown() {
        struct ShuttingDownHandler;
        impl EnvelopeHandler for ShuttingDownHandler {
            fn authenticate(
                &self,
                credential: &str,
                _scope: Option<&str>,
            ) -> Result<Principal, ProtocolError> {
                if credential == "token" {
                    Ok(Principal::Operator)
                } else {
                    Err(ProtocolError::new(ErrorCode::Unauthorized, "invalid token"))
                }
            }
            fn execute(
                &self,
                _envelope: RequestEnvelope,
                _scope: Option<String>,
            ) -> Result<rushdb_protocol::ResponseEnvelope, ProtocolError> {
                Err(ProtocolError::new(ErrorCode::ExecutionFailed, "unused"))
            }

            fn shutdown_requested(&self) -> bool {
                true
            }
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("local address");
        let client = TcpStream::connect(address).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let task = std::thread::spawn(move || {
            handle_connection_with_timeouts(
                server,
                Arc::new(ShuttingDownHandler),
                address.to_string(),
                None,
                Duration::from_secs(1),
                Duration::from_millis(20),
            )
            .expect("shutdown closes active session cleanly");
        });

        let mut client = client;
        let mut handshake = Vec::from(MAGIC);
        handshake.extend_from_slice(&[0, 0, 0, 5]);
        handshake.extend_from_slice(&[0, 0, 0, 4]);
        handshake.extend_from_slice(&[0, 0, 0, 3]);
        handshake.extend_from_slice(&[0, 0, 0, 2]);
        client.write_all(&handshake).expect("handshake");
        let mut version = [0; 4];
        client.read_exact(&mut version).expect("version");
        assert_eq!(version, VERSION_5_0);
        let mut buf = [0u8; 1];
        assert_eq!(client.read(&mut buf).expect("read close"), 0);
        task.join().expect("server thread");
    }

    #[test]
    fn listener_shutdown_closes_idle_connections_and_joins_workers() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Handler(Arc<AtomicBool>);
        impl EnvelopeHandler for Handler {
            fn authenticate(
                &self,
                credential: &str,
                _scope: Option<&str>,
            ) -> Result<Principal, ProtocolError> {
                if credential == "token" {
                    Ok(Principal::Operator)
                } else {
                    Err(ProtocolError::new(ErrorCode::Unauthorized, "invalid token"))
                }
            }
            fn execute(
                &self,
                _: RequestEnvelope,
                _: Option<String>,
            ) -> Result<rushdb_protocol::ResponseEnvelope, ProtocolError> {
                Err(ProtocolError::new(ErrorCode::ExecutionFailed, "unused"))
            }
            fn shutdown_requested(&self) -> bool {
                self.0.load(Ordering::Acquire)
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (mut server, port) = BoltServer::bind(
            Arc::new(Handler(Arc::clone(&stop))),
            "127.0.0.1",
            0,
            None,
            None,
        )
        .unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            done.send(server.serve_forever()).unwrap();
        });
        let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut handshake = Vec::from(MAGIC);
        handshake.extend_from_slice(&[0, 0, 0, 5]);
        handshake.extend_from_slice(&[0; 12]);
        client.write_all(&handshake).unwrap();
        let mut version = [0; 4];
        client.read_exact(&mut version).unwrap();
        // Receiving the handshake proves the worker owns this socket before
        // the stop signal; the client stays idle and never closes voluntarily.
        stop.store(true, Ordering::Release);
        finished
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
        assert_eq!(client.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn response_writer_times_out_when_peer_stops_reading() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("local address");
        let _client = TcpStream::connect(address).expect("connect");
        let (mut server, _) = listener.accept().expect("accept");
        server
            .set_write_timeout(Some(Duration::from_millis(20)))
            .expect("write timeout");

        // The client is intentionally kept unread. Once the kernel send
        // buffer fills, the framing writer must return the socket timeout
        // instead of retaining the connection forever during shutdown.
        let payload = vec![0u8; MAX_MESSAGE_BYTES];
        let error = write_message(&mut server, &payload).expect_err("slow reader timeout");
        assert!(
            error.contains("timed out")
                || error.contains("would block")
                || error.contains("temporarily unavailable"),
            "unexpected slow-reader error: {error}"
        );
    }
}
