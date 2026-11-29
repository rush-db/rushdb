//! The protocol endpoint: request bodies, response budgets and the stage clock.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::node::Node;
use crate::ApiError;

use super::respond::{
    coded_error, header, internal_error_response, principal, protocol_error, request_route,
    status_code,
};
use super::AppState;

#[expect(
    clippy::too_many_lines,
    reason = "single request pipeline: auth, scope checks, slot acquisition, blocking execution, slow-call logging, and response mapping read best as one linear flow"
)]
pub(super) async fn execute(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    let entered = std::time::Instant::now();
    // C7 (cloud-capacity F8): authenticate from the headers before reading a
    // single body byte, so an unauthenticated caller cannot make the server
    // buffer up to the body limit. Fine-grained (read/write) authorization
    // needs the parsed operation and runs after the body is read.
    let principal = match principal(&state, &headers) {
        Ok(principal) => principal,
        Err(error) => return coded_error(&error),
    };
    let scope = if state.node.multitenant() {
        let value = header(&headers, "x-rushdb-tenant").trim();
        if value.is_empty() {
            return coded_error(&rushdb_protocol::ProtocolError::new(
                rushdb_protocol::ErrorCode::MissingScope,
                "X-RushDB-Tenant is required in multitenant mode",
            ));
        }
        if value.len() > 1024 {
            return coded_error(&rushdb_protocol::ProtocolError::new(
                rushdb_protocol::ErrorCode::InvalidRequest,
                "X-RushDB-Tenant exceeds 1024 bytes",
            ));
        }
        Some(value.to_string())
    } else if !header(&headers, "x-rushdb-tenant").trim().is_empty() {
        // One keyspace: a scope is refused, as on gRPC and Bolt, rather
        // than silently served from the only tenant.
        return coded_error(&rushdb_protocol::ProtocolError::new(
            rushdb_protocol::ErrorCode::ScopeMismatch,
            "tenant scope must be omitted in single-tenant mode",
        ));
    } else {
        None
    };
    let Ok(_admitted) = Arc::clone(&state.inflight_requests).try_acquire_owned() else {
        return coded_error(&rushdb_protocol::ProtocolError::new(
            rushdb_protocol::ErrorCode::Unavailable,
            "server at request capacity; retry shortly",
        ));
    };
    // Reserve the declared body size from the node-wide in-flight budget
    // before reading it; a body without a declared length reserves the limit.
    let max_body = state.cfg.max_request_bytes;
    let declared = declared_length(&headers);
    if declared.is_some_and(|len| len > max_body) {
        return payload_too_large(max_body);
    }
    let Ok(_body_reservation) = state
        .inflight_bodies
        .try_reserve(declared.unwrap_or(max_body))
    else {
        return coded_error(&rushdb_protocol::ProtocolError::new(
            rushdb_protocol::ErrorCode::ResourceExhausted,
            "too many request bytes in flight; retry shortly",
        ));
    };
    let payload = match bounded_body(&headers, body, max_body).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let request = crate::protocol_http::parse_envelope(&payload);
    drop(payload);
    let parsed = std::time::Instant::now();
    let (permission, op_kind) = request_route(request.as_ref().ok());
    if !principal.allows(permission) {
        return coded_error(&crate::auth::forbidden(permission));
    }

    // A bulk request waits for its tenant's share before it takes a worker.
    let _bulk_permit = if op_kind.starts_with("ingest") {
        state
            .node
            .bulk_share()
            .acquire(scope.as_deref().unwrap_or_default())
            .await
    } else {
        None
    };
    let node = state.node.clone();
    let timeout_ms = state.cfg.request_timeout_ms;
    // Keep a stable label before the blocking task moves the request scope.
    let scope_label = scope.clone().unwrap_or_else(|| "-".to_string());
    let started = std::time::Instant::now();
    let marks = Arc::new(StageMarks::new(started));
    let task_marks = Arc::clone(&marks);
    // A client that goes away drops this handler's future, and with it the
    // guard, which cancels the work it started: nobody waits for the answer.
    let disconnected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _cancel_on_disconnect = CancelOnDrop(Arc::clone(&disconnected));
    let result = tokio::task::spawn_blocking(move || {
        task_marks.mark(StageMarks::BLOCKING);
        // Deadline-derived cancellation: long-running queries abort with a
        // structured Cancelled error instead of running to completion.
        let is_cancelled = move || {
            disconnected.load(std::sync::atomic::Ordering::Relaxed)
                || (timeout_ms > 0
                    && u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                        >= timeout_ms)
        };
        let tenant = node.schedule_key(scope.as_deref());
        let node_for_job = Arc::clone(&node);
        node.schedule_for_tenant(tenant, move || {
            task_marks.mark(StageMarks::SCHEDULED);
            let answer = request.and_then(|request| {
                crate::protocol_http::execute_cancellable(
                    &node_for_job,
                    scope,
                    request,
                    &is_cancelled,
                    (timeout_ms > 0).then_some(timeout_ms),
                )
            });
            task_marks.mark(StageMarks::EXECUTED);
            answer
        })
        .map_err(|error| {
            ApiError::Protocol(
                StatusCode::SERVICE_UNAVAILABLE.as_u16(),
                crate::protocol::scheduler_error_to_protocol_error(error),
            )
        })
        .and_then(std::convert::identity)
    })
    .await;
    let elapsed = started.elapsed();
    state.node.observe(op_kind, elapsed.as_secs_f64());
    marks.observe(&state.node, (entered, parsed), elapsed);
    // E4 stall observability: anything at or above the threshold gets a
    // warn line (op kind, scope, elapsed, rows touched, outcome) so benchmark
    // operators can tell slow from stuck without a second measurement channel.
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let slow_call_threshold_ms = state.node.slow_call_threshold_ms();
    if slow_call_threshold_ms > 0 && elapsed_ms >= slow_call_threshold_ms {
        let (ok, rows) = match &result {
            Ok(Ok(reply)) => (true, reply.rows),
            _ => (false, 0),
        };
        tracing::warn!(
            op = op_kind,
            scope = scope_label.as_str(),
            elapsed_ms,
            rows,
            ok,
            "slow protocol call"
        );
    }
    match result {
        Ok(Ok(reply)) => bounded_response(StatusCode::OK, reply.body, state.cfg.max_request_bytes),
        Ok(Err(ApiError::Protocol(status, error))) => protocol_error(status_code(status), &error),
        // SEC-5: engine/scheduler faults outside the protocol taxonomy are
        // internal. Log the detail and return a stable generic client message.
        Ok(Err(ApiError::Engine(message))) => {
            tracing::error!(detail = %message, "suppressing internal engine error detail");
            internal_error_response()
        }
        Err(error) => {
            tracing::error!(detail = %error, "suppressing internal request error detail");
            internal_error_response()
        }
    }
}

/// When a request's work reached each stage, as nanoseconds after it was
/// handed to the blocking pool (0: not reached), set from the worker
/// threads. Read once the answer is back, into
/// `rushdb_request_stage_seconds`.
pub(super) struct StageMarks {
    started: std::time::Instant,
    at: [std::sync::atomic::AtomicU64; 3],
}

impl StageMarks {
    /// A blocking worker picked the request up.
    const BLOCKING: usize = 0;
    /// Its tenant's scheduler ran it.
    const SCHEDULED: usize = 1;
    /// Its execution returned.
    const EXECUTED: usize = 2;

    fn new(started: std::time::Instant) -> Self {
        Self {
            started,
            at: Default::default(),
        }
    }

    fn mark(&self, stage: usize) {
        let nanos = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.at[stage].store(nanos.max(1), std::sync::atomic::Ordering::Release);
    }

    /// Observe each stage the request reached: reading and parsing its
    /// body, its tenant's bulk share (and the checks before the handoff),
    /// the blocking pool's queue, its tenant's scheduler queue, execution,
    /// and handing the answer back to the handler.
    fn observe(
        &self,
        node: &Node,
        (entered, parsed): (std::time::Instant, std::time::Instant),
        elapsed: std::time::Duration,
    ) {
        let secs = |nanos: u64| std::time::Duration::from_nanos(nanos).as_secs_f64();
        node.observe_stage("body", parsed.duration_since(entered).as_secs_f64());
        node.observe_stage(
            "admission",
            self.started.duration_since(parsed).as_secs_f64(),
        );
        let [blocking, scheduled, executed] = self
            .at
            .each_ref()
            .map(|at| at.load(std::sync::atomic::Ordering::Acquire));
        let total = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        let mut previous = 0u64;
        for (stage, at) in [
            ("blocking_queue", blocking),
            ("tenant_queue", scheduled),
            ("execute", executed),
            ("handoff", total),
        ] {
            if at == 0 {
                // Not reached (refused before it ran): the stages after it
                // did not happen either.
                break;
            }
            node.observe_stage(stage, secs(at.saturating_sub(previous)));
            previous = at;
        }
    }
}

/// P11: serialize a response value and reject it with an explicit error if it
/// exceeds the output budget. A successful response is NEVER silently
/// truncated; an oversized result returns 413 with a clear message.
pub(super) fn bounded_response(status: StatusCode, encoded: Vec<u8>, max_bytes: usize) -> Response {
    if encoded.len() > max_bytes {
        return protocol_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            &rushdb_protocol::ProtocolError::new(
                rushdb_protocol::ErrorCode::ExecutionFailed,
                format!("response exceeds the {max_bytes} byte output budget"),
            ),
        );
    }
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        encoded,
    )
        .into_response()
}

pub(super) fn payload_too_large(limit: usize) -> Response {
    coded_error(&rushdb_protocol::ProtocolError::new(
        rushdb_protocol::ErrorCode::PayloadTooLarge,
        format!("request body exceeds the {limit}-byte limit (server.body-limit)"),
    ))
}

/// The request's declared `Content-Length`, when it has one.
pub(super) fn declared_length(headers: &HeaderMap) -> Option<usize> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
}

/// The whole request body, at most `limit` bytes. A body that declares more,
/// or streams more, is refused with the `payload_too_large` envelope that
/// names the limit, and no handler reads an unbounded body.
pub(super) async fn bounded_body(
    headers: &HeaderMap,
    body: axum::body::Body,
    limit: usize,
) -> Result<axum::body::Bytes, Response> {
    if declared_length(headers).is_some_and(|len| len > limit) {
        return Err(payload_too_large(limit));
    }
    axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| payload_too_large(limit))
}

/// Sets its flag when dropped. Held by a request's async handler, so a
/// client disconnect (which drops the handler future) cancels the blocking
/// work the handler started.
pub(super) struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
