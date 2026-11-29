//! Response and authorization helpers shared by the endpoints.

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::AppState;

pub(super) async fn not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &serde_json::json!({"error":"route not found"}),
    )
}

/// The principal the request's credential grants (the boot token, or a
/// capability verified and bound to the requested tenant), checked from the
/// headers before the body is read. A refusal is the `unauthorized` protocol
/// error, saying whether the credential is missing or invalid, never echoing
/// it.
pub(super) fn principal(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<rushdb_protocol::Principal, rushdb_protocol::ProtocolError> {
    let token = presented_token(headers);
    if token.is_empty() {
        return Err(rushdb_protocol::ProtocolError::new(
            rushdb_protocol::ErrorCode::Unauthorized,
            "missing credential: send `Authorization: Bearer <token>` or `X-RushDB-Token`",
        ));
    }
    crate::auth::Credentials::from_config(&state.cfg)
        .authenticate(token, Some(header(headers, "x-rushdb-tenant")))
}

pub(super) fn presented_token(headers: &HeaderMap) -> &str {
    let token = header(headers, "x-rushdb-token");
    if token.is_empty() {
        header(headers, "authorization")
            .strip_prefix("Bearer ")
            .unwrap_or("")
    } else {
        token
    }
}

pub(super) fn authorized(state: &AppState, headers: &HeaderMap, permission: &str) -> bool {
    let requested = header(headers, "x-rushdb-tenant");
    crate::auth::Credentials::from_config(&state.cfg)
        .authenticate(presented_token(headers), Some(requested))
        .is_ok_and(|principal| principal.allows(permission))
}

pub(super) fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// The parsed envelope's route for auth + observability: the required
/// permission (fail-closed `write` when the body did not parse) and the
/// fine-grained operation kind for metrics/slow-call labels (`invalid` when
/// it did not).
pub(super) fn request_route(
    envelope: Option<&rushdb_protocol::RequestEnvelope>,
) -> (&'static str, &'static str) {
    match envelope {
        Some(envelope) => (
            rushdb_protocol::operation_permission(&envelope.operation),
            crate::protocol::operation_kind(&envelope.operation),
        ),
        None => ("write", "invalid"),
    }
}

/// A protocol error with the HTTP status its code maps to on every route.
pub(super) fn coded_error(error: &rushdb_protocol::ProtocolError) -> Response {
    protocol_error(
        status_code(crate::protocol_http::http_status(error.code)),
        error,
    )
}

pub(super) fn protocol_error(
    status: StatusCode,
    error: &rushdb_protocol::ProtocolError,
) -> Response {
    json(
        status,
        &serde_json::json!({"protocolVersion":rushdb_protocol::PROTOCOL_VERSION,"error":error}),
    )
}

/// Stable client-facing body for an internal fault whose detail was logged
/// server-side.
pub(super) fn internal_error_response() -> Response {
    protocol_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &rushdb_protocol::ProtocolError::new(
            rushdb_protocol::ErrorCode::ExecutionFailed,
            "internal execution error",
        ),
    )
}

pub(super) fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

pub(super) fn status_code(value: u16) -> StatusCode {
    StatusCode::from_u16(value).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}
