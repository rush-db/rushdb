//! Operator endpoints: health, readiness, metrics, replication (WAL tail, promotion), tenant usage and online base backups.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use super::execute::bounded_body;
use super::respond::{authorized, header, json};
use super::AppState;

pub(super) async fn health(State(state): State<AppState>) -> Response {
    // Reflect the gated LanguageSet so /health agrees with describe.capabilities:
    // only enabled statement languages are advertised (searchquery is always on).
    let mut languages: Vec<String> = state
        .cfg
        .languages
        .advertised()
        .iter()
        .map(|l| l.as_str().to_string())
        .collect();
    languages.push("searchQuery".to_string());
    languages.sort();
    let (state, http_status) = if state.cfg.maintenance {
        ("maintenance", StatusCode::SERVICE_UNAVAILABLE)
    } else {
        ("ok", StatusCode::OK)
    };
    json(
        http_status,
        &serde_json::json!({
            "status": state,
            "engine": "rushdb-lmpg",
            "protocolVersion": rushdb_protocol::PROTOCOL_VERSION,
            "queryLanguages": languages,
        }),
    )
}

/// Readiness probe (distinct from `/health` liveness): reports 200 only when
/// the store is serving and the configured data directory (if any) is still
/// writable, so orchestration can stop routing traffic before a node that can
/// no longer persist commits. In-memory nodes are ready once the store is open.
pub(super) async fn ready(State(state): State<AppState>) -> Response {
    if state.cfg.maintenance {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "maintenance",
                "reason": "maintenance mode",
            }),
        );
    }
    if state.node.store().maintenance_aborted() {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "store is shutting down",
            }),
        );
    }
    if let Some(error) = state.node.store().publisher_failure() {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "durable publisher failed",
                "error": error,
            }),
        );
    }
    // A physical compaction holds the database: every request waits on it.
    // `/health` stays a liveness probe; readiness says no traffic for now.
    if state.node.store().compacting() {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "storage compaction holds the database",
            }),
        );
    }
    let commit_index = state.node.store().committed_version();
    let data_dir = state.cfg.data_dir.clone();
    let mut writable = true;
    if let Some(dir) = &data_dir {
        writable = std::fs::write(dir.join(".rushdb-ready"), b"ok").is_ok();
        let _ = std::fs::remove_file(dir.join(".rushdb-ready"));
    }
    if !writable {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "data directory is not writable",
            }),
        );
    }
    // A background job failing for longer than its limit (it keeps
    // retrying): the node's maintenance is not keeping up.
    if let Some(failing) = state
        .node
        .jobs()
        .map(|jobs| jobs.failing())
        .filter(|failing| !failing.is_empty())
    {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "a background job keeps failing",
                "jobs": failing,
            }),
        );
    }
    if let Some((free, threshold)) = state.node.disk_space_short() {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "free disk below threshold",
                "diskFreePercent": free,
                "diskSpaceThresholdPercent": threshold,
            }),
        );
    }
    if state.cfg.require_index_warmup && !state.node.indexes_warmed() {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "status": "not_ready",
                "reason": "vector indexes are still warming",
                "commitIndex": commit_index,
            }),
        );
    }
    json(
        StatusCode::OK,
        &serde_json::json!({
            "status": "ready",
            "commitIndex": commit_index,
            "dataDir": data_dir.map(|d| d.display().to_string()),
        }),
    )
}

pub(super) async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers, "read") {
        return json(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({"error":"unauthorized"}),
        );
    }
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        {
            state
                .node
                .observe_inflight_body_bytes(state.inflight_bodies.snapshot().used);
            state.node.metrics_render()
        },
    )
        .into_response()
}

/// Streaming replication: internal node-to-node endpoint, not
/// part of the client-facing protocol surface. A follower polls this with
/// its own identity and resume LSN; see [`crate::replication`].
pub(super) async fn replication_wal_tail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !operator_token(&state, &headers) {
        return json(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({"error":"unauthorized"}),
        );
    }
    let follower_id = params.get("follower_id").map_or("", String::as_str);
    if follower_id.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"error":"follower_id is required"}),
        );
    }
    // No `since` starts at the first commit; a malformed one is refused, not
    // read as a resync from the beginning.
    let since: u64 = match params.get("since").map(|value| value.parse()) {
        None => 1,
        Some(Ok(since)) => since,
        Some(Err(_)) => {
            return json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({"error":"since must be a commit index"}),
            );
        }
    };
    // The newest command format the follower reads; a follower of a release
    // before 3.0.21 sends none (format 3).
    let command_format: Option<u32> = match params.get("command_format").map(|value| value.parse())
    {
        None => None,
        Some(Ok(format)) => Some(format),
        Some(Err(_)) => {
            return json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({"error":"command_format must be a number"}),
            );
        }
    };
    match crate::replication::build_wal_tail_response(
        &state.node,
        follower_id,
        since,
        command_format,
    ) {
        Ok(response) => json(
            StatusCode::OK,
            &serde_json::to_value(&response).unwrap_or(serde_json::Value::Null),
        ),
        Err(crate::replication::WalTailError::Resync(resync)) => json(
            StatusCode::CONFLICT,
            &serde_json::json!({"error": {
                "code": "resync_required",
                "message": resync.to_string(),
                "oldestAvailableLsn": resync.oldest_available_lsn,
            }}),
        ),
        Err(crate::replication::WalTailError::Read(error)) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({"error": error}),
        ),
    }
}

/// Streaming replication: stop following and start
/// accepting local writes. Asynchronous on the follower's side — the
/// replication task clears `is_following` itself once it actually stops
/// (see `Node::finish_following`'s doc comment for why), not this call —
/// so this endpoint requests it and waits up to a few seconds for that to
/// happen before responding, rather than returning a bare "accepted" that
/// leaves the caller unsure whether writes are actually safe yet. No
/// safeguard against a concurrently-reachable old leader (split-brain):
/// that is an operator decision this mechanism deliberately does not
/// make for them (this is not a consensus system).
/// Whether the request carries the boot (operator) token, in
/// `X-RushDB-Token` or as a bearer token.
pub(super) fn operator_token(state: &AppState, headers: &HeaderMap) -> bool {
    let token = header(headers, "x-rushdb-token");
    let token = if token.is_empty() {
        header(headers, "authorization")
            .strip_prefix("Bearer ")
            .unwrap_or("")
    } else {
        token
    };
    rushdb_protocol::constant_time_eq(token.as_bytes(), state.cfg.token.as_bytes())
}

/// Body of `POST /internal/usage`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UsageRequest {
    #[serde(default)]
    tenants: Vec<String>,
}

/// Usage of a list of tenants (operator only, USE-1): `{"tenants": [scope,
/// ...]}` in multitenant mode, `{}` in single-tenant mode. A cross-tenant
/// read, so it takes the operator token, never a request tenant scope.
pub(super) async fn tenant_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> Response {
    if !operator_token(&state, &headers) {
        return json(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({"error":"unauthorized"}),
        );
    }
    let body = match bounded_body(&headers, body, state.cfg.max_request_bytes).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let request: UsageRequest = if body.is_empty() {
        UsageRequest {
            tenants: Vec::new(),
        }
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(error) => {
                return json(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({ "error": error.to_string() }),
                )
            }
        }
    };
    let node = Arc::clone(&state.node);
    match tokio::task::spawn_blocking(move || node.tenant_usage(&request.tenants)).await {
        Ok(Ok(usage)) => json(StatusCode::OK, &usage),
        Ok(Err(crate::node::UsageError::Invalid(error))) => json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": error }),
        ),
        Ok(Err(crate::node::UsageError::Store(error))) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({ "error": error }),
        ),
        Err(error) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({ "error": error.to_string() }),
        ),
    }
}

/// Online physical base backup of the running server (operator only): the
/// store is checkpointed and copied into `out` on the server's own
/// filesystem while writes continue. `out` must not exist yet.
pub(super) async fn backup_base_online(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !operator_token(&state, &headers) {
        return json(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({"error":"unauthorized"}),
        );
    }
    let Some(out) = params.get("out").filter(|out| !out.is_empty()) else {
        return json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"error":"out is required"}),
        );
    };
    let out = match backup_target(state.cfg.data_dir.as_deref(), out) {
        Ok(out) => out,
        Err(error) => {
            return json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({ "error": error }),
            )
        }
    };
    let node = Arc::clone(&state.node);
    let result = node
        .maintenance_work()
        .clone()
        .spawn(move || node.backup_base_online(&out))
        .await;
    match result {
        Ok(Ok(manifest)) => json(
            StatusCode::OK,
            &serde_json::json!({
                "commitIndex": manifest.commit_index,
                "files": manifest.files.len(),
            }),
        ),
        Ok(Err(error)) => json(StatusCode::CONFLICT, &serde_json::json!({ "error": error })),
        Err(error) => json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({ "error": error.to_string() }),
        ),
    }
}

/// Where an online base backup named by `out` is written: inside the data
/// directory's `backups` folder (a name, or a path within it), never
/// anywhere else the server could write.
pub(super) fn backup_target(
    data_dir: Option<&std::path::Path>,
    out: &str,
) -> Result<std::path::PathBuf, String> {
    let data_dir = data_dir.ok_or("an in-memory server has no backups folder")?;
    let root = data_dir.join("backups");
    std::fs::create_dir_all(&root).map_err(|error| format!("backups folder: {error}"))?;
    let root = root
        .canonicalize()
        .map_err(|error| format!("backups folder: {error}"))?;
    let out = std::path::Path::new(out);
    if out
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("out must not contain `..`".into());
    }
    let target = if out.is_absolute() {
        out.to_path_buf()
    } else {
        root.join(out)
    };
    let parent = target
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        .ok_or("out's folder must exist")?;
    if !parent.starts_with(&root) || target.file_name().is_none() {
        return Err(format!(
            "out must be inside the backups folder `{}`",
            root.display()
        ));
    }
    Ok(parent.join(target.file_name().unwrap_or_default()))
}

pub(super) async fn replication_promote(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if !operator_token(&state, &headers) {
        return json(
            StatusCode::UNAUTHORIZED,
            &serde_json::json!({"error":"unauthorized"}),
        );
    }
    if !state.node.is_following() {
        return json(
            StatusCode::OK,
            &serde_json::json!({"promoted": true, "already_writable": true}),
        );
    }
    state.node.request_promotion();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while state.node.is_following() {
        if std::time::Instant::now() >= deadline {
            return json(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({
                    "error": "promotion requested but the replication task has not stopped yet"
                }),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // A restart must not follow again: drop the stored replica role.
    if let Some(dir) = state.cfg.data_dir.as_deref() {
        if let Err(error) = crate::config::persist_without_roles(dir, &state.cfg, false) {
            tracing::error!(%error, "promoted, but config.yml still names the leader");
            return json(
                StatusCode::OK,
                &serde_json::json!({ "promoted": true, "persisted": false, "error": error }),
            );
        }
    }
    json(
        StatusCode::OK,
        &serde_json::json!({"promoted": true, "persisted": true}),
    )
}
