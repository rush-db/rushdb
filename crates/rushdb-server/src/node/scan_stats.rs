//! Property scan statistics and the value-domain index a catalog read builds from them.

use super::SCHEMA_SAMPLE_CAP;

/// Per-property statistics collected during the describe scan. `min`/`max`
/// use `serde_json`'s scalar ordering (numeric for numbers, lexical for
/// strings/ISO datetimes); `samples` is a bounded set of distinct scalars.
#[derive(Default)]
pub(super) struct PropertyScanStats {
    pub(crate) records_count: usize,
    pub(crate) is_array: bool,
    pub(crate) samples: Vec<serde_json::Value>,
    pub(crate) min: Option<serde_json::Value>,
    pub(crate) max: Option<serde_json::Value>,
}

/// Index-derived value domain for a property (see
/// [`Node::value_domain_from_index`]).
#[derive(Debug, Clone)]
pub(crate) struct ValueDomainIndex {
    /// Exact distinct scalar values from the equality postings.
    pub distinct: u64,
    /// Whether an explicit-null occurrence exists (null is one distinct value).
    pub null_present: bool,
    pub min: Option<serde_json::Value>,
    pub max: Option<serde_json::Value>,
    /// True when every known definition is numeric, so `min`/`max` are valid.
    pub numeric_only: bool,
}

impl ValueDomainIndex {
    pub(crate) fn distinct_total(&self) -> u64 {
        self.distinct + u64::from(self.null_present)
    }
}

/// E2 entry pagination: slice of an already-sorted property-entry list.
/// `skip` past the end yields an empty list; `limit: None` takes the tail.
pub(super) fn paginate_entries(
    entries: Vec<rushdb_protocol::PropertyDescription>,
    skip: usize,
    limit: Option<usize>,
) -> Vec<rushdb_protocol::PropertyDescription> {
    if skip >= entries.len() {
        return Vec::new();
    }
    let mut out = entries.into_iter().skip(skip);
    match limit {
        Some(n) => out.by_ref().take(n).collect(),
        None => out.collect(),
    }
}

impl PropertyScanStats {
    pub(crate) fn observe(&mut self, value: &serde_json::Value) {
        if !value.is_number() && !value.is_string() && !value.is_boolean() {
            return;
        }
        if self.samples.len() < SCHEMA_SAMPLE_CAP && !self.samples.contains(value) {
            self.samples.push(value.clone());
        }
        if !(value.is_number() || value.is_string()) {
            return;
        }
        self.observe_min(value);
        self.observe_max(value);
    }

    /// Fold in the stats of the records that follow these in scan order:
    /// the result is what one scan over both would have built.
    pub(crate) fn merge(&mut self, later: Self) {
        self.records_count += later.records_count;
        self.is_array |= later.is_array;
        for sample in later.samples {
            if self.samples.len() >= SCHEMA_SAMPLE_CAP {
                break;
            }
            if !self.samples.contains(&sample) {
                self.samples.push(sample);
            }
        }
        if let Some(min) = later.min {
            self.observe_min(&min);
        }
        if let Some(max) = later.max {
            self.observe_max(&max);
        }
    }

    fn observe_min(&mut self, value: &serde_json::Value) {
        if self
            .min
            .as_ref()
            .is_none_or(|current| scan_order(value, current) == std::cmp::Ordering::Less)
        {
            self.min = Some(value.clone());
        }
    }

    fn observe_max(&mut self, value: &serde_json::Value) {
        if self
            .max
            .as_ref()
            .is_none_or(|current| scan_order(value, current) == std::cmp::Ordering::Greater)
        {
            self.max = Some(value.clone());
        }
    }
}

/// Order of two observed values: numbers among numbers, strings among
/// strings; values of different kinds tie (the first kind seen is kept).
pub(super) fn scan_order(
    value: &serde_json::Value,
    current: &serde_json::Value,
) -> std::cmp::Ordering {
    match (value, current) {
        (serde_json::Value::Number(_), serde_json::Value::Number(_)) => {
            rushdb_types::value::json_scalar_cmp(value, current)
                .unwrap_or(std::cmp::Ordering::Equal)
        }
        (serde_json::Value::String(a), serde_json::Value::String(b)) => a.cmp(b),
        _ => std::cmp::Ordering::Equal,
    }
}
