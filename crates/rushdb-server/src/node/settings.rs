//! The node's settings, as the request path reads them.

use super::{disk_free_ok, Node, READ_LEASE_FLOOR_MS, READ_LEASE_GRACE_MS};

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
        if self.disk_space_threshold_percent == 0 {
            return true;
        }
        let Some(path) = self.data_dir.as_deref() else {
            return true;
        };
        disk_free_ok(path, self.disk_space_threshold_percent).unwrap_or(true)
    }

    /// The startup language-enablement set (`searchquery` is always on).
    pub fn languages(&self) -> rushdb_protocol::LanguageSet {
        self.languages
    }
}
