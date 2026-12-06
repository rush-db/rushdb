//! The node's settings, as the request path reads them.

use super::{disk_free_percent, Node, READ_LEASE_FLOOR_MS, READ_LEASE_GRACE_MS};

impl Node {
    /// Slow-call log threshold in milliseconds (0 = disabled).
    pub fn slow_call_threshold_ms(&self) -> u64 {
        self.slow_call_threshold_ms
    }

    /// Server-side request deadline in milliseconds (0 = none).
    pub fn request_timeout_ms(&self) -> u64 {
        self.request_timeout_ms
    }

    /// How long a read view may live before GC treats it as abandoned and
    /// cancels it. It must outlast every legitimate reader: a transaction or
    /// cursor snapshot (both capped by `tx-max-age-seconds`) and a request
    /// running up to `request-timeout-ms`; never below one minute.
    pub fn read_lease_ms(&self) -> u64 {
        let transaction_ms =
            u64::try_from(self.transactions.max_ttl().as_millis()).unwrap_or(u64::MAX);
        READ_LEASE_FLOOR_MS
            .max(transaction_ms)
            .max(self.request_timeout_ms)
            .saturating_add(READ_LEASE_GRACE_MS)
    }

    /// Configured free-disk readiness threshold percentage (0 = disabled).
    pub fn disk_space_threshold_percent(&self) -> u8 {
        self.disk_space_threshold_percent
    }

    /// Configured prefix applied to exported Prometheus metric names.
    pub fn metrics_prefix(&self) -> Option<&str> {
        self.metrics_prefix.as_deref()
    }

    /// Configured substring filter selecting which metric families are exported.
    pub fn metrics_filter(&self) -> Option<&str> {
        self.metrics_filter.as_deref()
    }

    /// Readiness disk guard: true when the data filesystem has at least the
    /// configured free percentage (or the guard is disabled / unsupported).
    /// An in-memory node writes no store, so the host's disk does not gate it.
    pub fn disk_space_ok(&self) -> bool {
        self.disk_space_short().is_none()
    }

    /// The guard tripped: `(free percent, threshold percent)` of the data
    /// filesystem. `None` while writes may proceed.
    pub fn disk_space_short(&self) -> Option<(u8, u8)> {
        let threshold = self.disk_space_threshold_percent;
        if threshold == 0 {
            return None;
        }
        let free = disk_free_percent(self.data_dir.as_deref()?)?;
        (free < threshold).then_some((free, threshold))
    }

    /// The startup language-enablement set (`searchquery` is always on).
    pub fn languages(&self) -> rushdb_protocol::LanguageSet {
        self.languages
    }
}

/// Writes the free-disk guard refused, for `rushdb_disk_guard_rejections_total`.
pub(crate) static DISK_GUARD_REJECTIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Count a write the free-disk guard refused, and say so in the log at most
/// once a minute: a node refusing writes for want of disk must not be
/// silent, nor flood the log with one line per write.
pub(crate) fn disk_guard_refused(free: u8, threshold: u8) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_WARNED_SECS: AtomicU64 = AtomicU64::new(0);
    DISK_GUARD_REJECTIONS.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let last = LAST_WARNED_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 60
        && LAST_WARNED_SECS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            free_percent = free,
            threshold_percent = threshold,
            "free disk below the threshold: writes are refused until space is freed"
        );
    }
}
