//! HTTP adapter for `RushDB`'s transport-neutral operation protocol.
//! Axum/Hyper own HTTP parsing, connection handling, limits, and tracing.
//!
//! Where code goes:
//! - this file: the router (`AppState`, `HttpRouter`, binding, serving,
//!   shutdown);
//! - `http/jobs.rs`: background jobs (`jobs::Job` impls) and their spawning;
//! - `http/operator.rs`: operator endpoints (health, readiness, metrics,
//!   replication, tenant usage, backups);
//! - `http/execute.rs`: the protocol endpoint, its body and response budgets;
//! - `http/respond.rs`: response and authorization helpers;
//! - `http/p11_tests.rs`: the module's tests.

use std::net::TcpListener;
use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use tower_http::trace::TraceLayer;

use crate::node::Node;
use crate::retention::MaintenanceConfig;
use crate::ServerConfig;

mod execute;
mod jobs;
mod operator;
mod respond;

use execute::execute;
pub(crate) use jobs::{spawn_background_jobs, BackgroundJobs};
use jobs::{Compaction, HistoryGc, MemoryWatchdog, WalArchiver};
use operator::{
    backup_base_online, health, metrics, ready, replication_promote, replication_wal_tail,
    tenant_usage,
};
use respond::not_found;

/// P11 output budget: a successful response larger than this is rejected with
/// an explicit error rather than silently truncated. This bounds slow-client
/// and oversized-result memory at the transport boundary.
/// P11 output budget is `ServerConfig::max_request_bytes` (see `bounded_response`).

#[derive(Clone)]
struct AppState {
    cfg: ServerConfig,
    node: Arc<Node>,
    /// Node-wide budget for request bodies being read or executed.
    inflight_bodies: rushdb_storage::resources::ByteBudget,
    /// Bound on concurrently admitted protocol requests (scheduler workers +
    /// queue). Each admitted request holds a blocking-pool thread while it
    /// waits for the scheduler, so the bound also caps those threads; excess
    /// requests are shed immediately with a retryable 503.
    inflight_requests: Arc<tokio::sync::Semaphore>,
}

/// A bound HTTP protocol adapter: listener, router, and background workers.
pub struct HttpRouter {
    /// Resolved listen address (ephemeral port 0 becomes the assigned port).
    addr: std::net::SocketAddr,
    /// Pre-bound listener for the plaintext path (None when TLS is enabled —
    /// `axum-server` binds its own listener).
    listener: Option<TcpListener>,
    app: Router,
    node: std::sync::Weak<Node>,
    /// PEM certificate chain + private key paths when HTTPS is enabled.
    tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// Growth/memory maintenance policy resolved from `resources`.
    maintenance: MaintenanceConfig,
    /// HTTP worker threads; 0 = adapter default.
    threads: usize,
    /// History/GC sweep period (checkpoint interval).
    checkpoint_interval: std::time::Duration,
}

/// Boot a node from `cfg` and bind the HTTP adapter to its configured address.
///
/// # Errors
///
/// Returns a message when the node cannot bootstrap (for example an invalid
/// data directory) or the listener cannot bind the configured address.
pub fn new_router(mut cfg: ServerConfig) -> Result<(HttpRouter, u16), String> {
    let node = Arc::new(Node::bootstrap(&mut cfg)?);
    bind_router(cfg, node)
}

/// Bind the HTTP adapter around an already-bootstrapped node. `new_router`
/// is the usual entry point (bootstraps its own node); this is exposed
/// separately for callers that need their own handle to the same node
/// alongside the bound server (e.g. a test driving the node directly while
/// also exercising its HTTP surface).
///
/// # Errors
/// Returns a message when the listener cannot bind the configured address.
pub fn bind_router(cfg: ServerConfig, node: Arc<Node>) -> Result<(HttpRouter, u16), String> {
    crate::install_crypto_provider();
    let listener =
        TcpListener::bind((cfg.listen_addr.as_str(), cfg.port)).map_err(|e| e.to_string())?;
    bind_router_with_listener(cfg, node, listener)
}

/// [`bind_router`] over an already-bound socket — the one a
/// [`crate::boot::BootListener`] answered probes on while the node booted, so
/// the port is never closed between boot and serving.
///
/// # Errors
/// Returns a message when the socket cannot be configured.
pub fn bind_router_with_listener(
    cfg: ServerConfig,
    node: Arc<Node>,
    listener: TcpListener,
) -> Result<(HttpRouter, u16), String> {
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = addr.port();
    let weak_node = Arc::downgrade(&node);
    let tls = match (&cfg.tls_cert, &cfg.tls_key) {
        (Some(cert), Some(key)) => Some((cert.clone(), key.clone())),
        _ => None,
    };
    let maintenance = cfg.resources.maintenance(&cfg.token);
    let threads = cfg.resources.threads;
    let checkpoint_interval = cfg.resources.checkpoint_interval();
    let inflight_bodies = rushdb_storage::resources::ByteBudget::new(
        "http-inflight-bodies",
        cfg.resources
            .http_inflight_body_bytes
            .0
            .max(cfg.max_request_bytes),
    )
    .map_err(|e| e.to_string())?;
    let (workers, queue) = cfg.resources.scheduler_shape();
    let state = AppState {
        cfg,
        node,
        inflight_bodies,
        inflight_requests: Arc::new(tokio::sync::Semaphore::new(workers + queue)),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/protocol/v1/execute", post(execute))
        .route("/internal/replication/wal", get(replication_wal_tail))
        .route("/internal/replication/promote", post(replication_promote))
        .route("/internal/backup/base", post(backup_base_online))
        .route("/internal/usage", post(tenant_usage))
        .fallback(not_found)
        // No body-limit layer: every handler reads its body through
        // `bounded_body`, so an oversized body is refused after
        // authentication and with the protocol error envelope. A layer
        // answered first, with a plain-text 413 no JSON client could read.
        .layer(TraceLayer::new_for_http())
        .with_state(state);
    Ok((
        HttpRouter {
            addr,
            listener: Some(listener),
            app,
            node: weak_node,
            tls,
            maintenance,
            threads,
            checkpoint_interval,
        },
        port,
    ))
}

impl HttpRouter {
    /// The node this router serves, without keeping it alive: once every
    /// holder lets go the store closes, which [`node_released`] waits for.
    #[must_use]
    pub fn node(&self) -> std::sync::Weak<Node> {
        self.node.clone()
    }

    /// Return the shared stop signal for all transports and maintenance work.
    pub fn shutdown_handle(&self) -> impl Fn() + 'static {
        let node = self.node.clone();
        move || {
            if let Some(node) = node.upgrade() {
                node.store().begin_shutdown();
            }
        }
    }
    /// Serve HTTP(S) until an unrecoverable error stops the listener, running
    /// the transaction reaper, GC, and optional compaction/watchdog workers.
    ///
    /// # Panics
    ///
    /// Panics if the multi-threaded Tokio runtime cannot be built, if the TLS
    /// certificate/key files cannot be loaded, or if the pre-bound listener
    /// cannot be adopted by Tokio.
    #[expect(
        clippy::too_many_lines,
        reason = "serve lifecycle keeps listener, maintenance task ownership, cancellation and final checkpoint together"
    )]
    /// # Errors
    /// Returns listener, checkpoint, or bounded shutdown failures.
    pub fn serve_forever(&mut self) -> Result<(), String> {
        let Some(listener) = self.listener.take() else {
            return Ok(());
        };
        let app = self.app.clone();
        let weak_node = self.node.clone();
        let tls = self.tls.clone();
        let self_addr = self.addr;
        let maintenance = self.maintenance.clone();
        let threads = self.threads;
        let checkpoint_interval = self.checkpoint_interval;
        let threads = if threads == 0 {
            std::thread::available_parallelism().map_or(4, std::num::NonZero::get)
        } else {
            threads.max(1)
        };
        // Long reads split across the same number of threads, shared by
        // every query (`rushdb_storage::parallel`).
        rushdb_storage::parallel::set_threads(threads);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(threads)
            .build()
            .expect("HTTP runtime");
        let outcome = runtime.block_on(async move {
            // The reaper, the index applier (≤ 250 ms linger; idle tenants
            // cost one catalog read and never commit) and the declared-index
            // builder (runs while any build is pending), as background jobs.
            // Durable byte accounting is refreshed off the request path so
            // a `/metrics` scrape never blocks on a full keyspace scan; the
            // scan is O(keyspace), so it runs every 15 minutes. Idle-window
            // compaction and the RSS watchdog are opt-in.
            let jobs = spawn_background_jobs(
                &weak_node,
                BackgroundJobs {
                    transaction_reaper: Some(std::time::Duration::from_secs(1)),
                    index_applier: Some(std::time::Duration::from_millis(250)),
                    index_builder: Some(checkpoint_interval),
                    storage_stats: Some(std::time::Duration::from_mins(15)),
                    compaction: maintenance.compact_interval.map(|period| Compaction {
                        period,
                        quiesce: maintenance.compact_quiesce,
                        growth_percent: maintenance.compact_growth_percent,
                        max_file_bytes: maintenance.compact_max_file_bytes,
                        over_cap: std::sync::atomic::AtomicBool::new(false),
                    }),
                    memory_watchdog: maintenance.rss_max_bytes.map(|rss_max_bytes| {
                        MemoryWatchdog {
                            period: std::time::Duration::from_secs(10),
                            rss_max_bytes,
                            quiesce: maintenance.compact_quiesce,
                            max_file_bytes: maintenance.compact_max_file_bytes,
                        }
                    }),
                    // Continuous incremental GC: bounded, resumable history
                    // sweeps and policy-driven per-commit metadata retention.
                    history_gc: Some(HistoryGc {
                        period: checkpoint_interval,
                        max_keys_per_tick: 512,
                        retention: maintenance.retention,
                        keep_commits: maintenance.keep_commits,
                        retention_bytes: maintenance.retention_bytes,
                    }),
                    // Continuous logical-WAL archiving: append-only segment
                    // files plus a durable watermark, for off-box durability
                    // and PITR.
                    wal_archiver: maintenance.wal_archive_dir.clone().map(|dir| WalArchiver {
                        period: std::time::Duration::from_secs(5),
                        dir,
                        retention: maintenance.wal_archive_retention,
                        retention_bytes: maintenance.wal_archive_retention_bytes,
                    }),
                },
            );
            // Streaming replication follower: tails a
            // configured leader's WAL and replays it locally.
            let replication_follower = maintenance.replica.clone().map(|replica| {
                tokio::spawn(crate::replication::run_replication_follower(
                    weak_node.clone(),
                    replica,
                ))
            });
            // Kept for the shutdown path.
            let shutdown_node = weak_node;
            let addr = self_addr;
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
            let tls_handle = axum_server::Handle::new();
            let tls_handle_for_server = tls_handle.clone();
            // Serve until an unrecoverable error OR a shutdown signal. On a
            // signal we fall through and drop the node, which closes the redb
            // file cleanly — an unclean kill makes redb repair (O(file)) on the
            // next open.
            let server = async move {
                if let Some((cert, key)) = tls {
                    tracing::debug!("HTTPS enabled on {addr}");
                    let config = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
                        .await
                        .expect("load TLS certificate/key");
                    axum_server::tls_rustls::from_tcp_rustls(listener, config)
                        .handle(tls_handle_for_server)
                        .serve(app.into_make_service())
                        .await.map_err(|error| error.to_string())
                } else {
                    let listener =
                        tokio::net::TcpListener::from_std(listener).expect("HTTP listener");
                    axum::serve(listener, app)
                        .with_graceful_shutdown(async {
                            let _ = shutdown_rx.await;
                        })
                        .await.map_err(|error| error.to_string())
                }
            };
            tokio::pin!(server);
            let stop = async {
                tokio::select! {
                    () = shutdown_signal() => {},
                    () = async {
                        loop {
                            if shutdown_node.upgrade().is_none_or(|node| node.store().maintenance_aborted()) { break; }
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                    } => {},
                }
            };
            let mut outcome = tokio::select! {
                result = &mut server => result,
                () = stop => {
                    tracing::info!("shutdown signal received; closing the store cleanly");
                    // Stop in-flight maintenance scans so the store closes
                    // promptly instead of waiting for a full keyspace scan.
                    if let Some(node) = shutdown_node.upgrade() {
                        node.store().begin_shutdown();
                    }
                    let _ = shutdown_tx.send(());
                    tls_handle.graceful_shutdown(Some(std::time::Duration::from_secs(30)));
                    tokio::time::timeout(std::time::Duration::from_secs(30), &mut server)
                        .await.unwrap_or_else(|_| Err("HTTP transport drain deadline elapsed".into()))
                }
            };
            jobs.stop();
            if let Some(follower) = replication_follower.as_ref() {
                follower.abort();
            }
            // Make shutdown deterministic: cancel maintenance, wait for every
            // task to observe cancellation, then flush buffered durability
            // before the owning Node/runtime is dropped.
            if let Some(node) = shutdown_node.upgrade() {
                node.store().begin_shutdown();
                // Aborting the loops above does not stop a closure already on
                // the blocking pool. Wait for every one to return (they observe
                // `begin_shutdown`) so no detached closure still holds the
                // Store when the runtime exits; otherwise redb is never closed
                // and the next open runs a full repair.
                if !node.maintenance_work().drained(std::time::Duration::from_secs(30)).await {
                    outcome = Err(format!(
                        "{} maintenance task(s) still running at the shutdown deadline",
                        node.maintenance_work().inflight()
                    ));
                }
                let checkpoint = tokio::task::spawn_blocking(move || node.store().checkpoint());
                match tokio::time::timeout(std::time::Duration::from_secs(5), checkpoint).await {
                    Ok(Ok(Ok(_))) => {},
                    failed => { outcome = Err(format!("final durability checkpoint failed: {failed:?}")); }
                }
            }
            jobs.drain().await;
            if let Some(follower) = replication_follower {
                let _ = follower.await;
            }
            outcome
        });
        runtime.shutdown_timeout(std::time::Duration::from_secs(1));
        outcome
    }
}

/// Wait until nothing holds `node` any more (requests and transports have
/// let go, and the last holder's drop closed the store), or `deadline`
/// passes. Returns how many holders remain (`0` once released).
#[must_use]
pub fn node_released(node: &std::sync::Weak<Node>, deadline: std::time::Duration) -> usize {
    let until = std::time::Instant::now() + deadline;
    while node.strong_count() > 0 && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    node.strong_count()
}

/// Resolve when the process receives SIGTERM or SIGINT, so the server can shut
/// down cleanly (drop the store, close redb) instead of dying mid-write and
/// forcing an O(file) repair on the next open.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(mut term) = signal(SignalKind::terminate()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};
        // Ctrl+C, Ctrl+Break, a closed console window and a system shutdown
        // all end the server cleanly; ctrl_c alone if the others cannot be
        // registered.
        let (Ok(mut brk), Ok(mut close), Ok(mut shutdown)) =
            (ctrl_break(), ctrl_close(), ctrl_shutdown())
        else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = brk.recv() => {}
            _ = close.recv() => {}
            _ = shutdown.recv() => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod p11_tests;
