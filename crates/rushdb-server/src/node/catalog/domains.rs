//! A label's value domains and dictionaries: distinct counts, the values a property holds, and the dictionary heads that answer them.

use rushdb_types::value_match::ValueMatcher;

use super::super::working_set::{value_bytes, WorkingSet};
use super::{access, dictionary_value, OwnerKind, RequestScope, ValueDomainIndex};

impl RequestScope<'_> {
    /// Whether the value dictionary alone answers `pid` exactly under
    /// `labels` (all labels when empty): no array occurrence (whole-array
    /// semantics differ from element values) and no value too long for the
    /// dictionary.
    pub(super) fn dictionary_answers(
        &self,
        view: &rushdb_storage::ReadView,
        pid: u64,
        labels: &[String],
    ) -> Result<bool, String> {
        let t = self.tenant();
        let (_, array_labels) =
            rushdb_lmpg::derived::array_markers(view, t, OwnerKind::Record, pid)
                .map_err(|e| e.to_string())?;
        let has_array = array_labels
            .iter()
            .any(|label| labels.is_empty() || labels.contains(label));
        let long = rushdb_lmpg::derived::long_values(view, t, OwnerKind::Record, pid, labels)
            .map_err(|e| e.to_string())?;
        Ok(!has_array && long == 0)
    }

    /// O(1)-per-definition exact distinct count for an unscoped property from
    /// the on-disk counters, or `None` (caller scans) for an
    /// array property or a property with no scalar definition.
    pub(crate) fn distinct_count_from_index_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
    ) -> Result<Option<u64>, String> {
        let Some(definitions) = self.scalar_definitions(view, property)? else {
            return Ok(None);
        };
        let mut total = 0u64;
        for (_, pid) in &definitions {
            let (has_array, _) =
                rushdb_lmpg::derived::array_markers(view, self.tenant(), OwnerKind::Record, *pid)
                    .map_err(|e| e.to_string())?;
            if has_array {
                return Ok(None);
            }
            total = total.saturating_add(
                rushdb_lmpg::derived::distinct_count(view, self.tenant(), OwnerKind::Record, *pid)
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok((!definitions.is_empty()).then_some(total))
    }

    /// Value domain of a property under `labels` (all labels when empty) from
    /// the value dictionary: exact
    /// distinct count, explicit-null presence, and numeric min/max. `None`
    /// (caller scans) when a definition holds arrays or long values, or no
    /// scalar definition exists. `numeric_only` tells the caller whether
    /// `min`/`max` are meaningful. The distinct set is working set while it
    /// is counted (`meter`), released before returning.
    ///
    /// # Errors
    ///
    /// Returns a message when a read fails, a row is corrupt, or the meter
    /// stops the read.
    pub(crate) fn value_domain_from_index_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        labels: &[String],
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<ValueDomainIndex>, String> {
        self.value_domain_of_types_in_view(view, property, labels, &[], meter)
    }

    /// [`Self::value_domain_from_index_in_view`] over the property's
    /// definitions of `types` only (all when empty): one entry of a type
    /// split reads its own values, not the whole property's.
    #[expect(
        clippy::too_many_lines,
        reason = "one linear catalog scan; splitting would scatter the shared read-view borrows"
    )]
    pub(crate) fn value_domain_of_types_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        labels: &[String],
        types: &[rushdb_types::model::LogicalType],
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<ValueDomainIndex>, String> {
        use rushdb_types::value::{scalar_cmp, scalar_to_json, Scalar};
        use std::cmp::Ordering;
        let Some(definitions) = self.scalar_definitions_of(view, property, types)? else {
            return Ok(None);
        };
        if definitions.is_empty() {
            return Ok(None);
        }
        let t = self.tenant();
        if let [label] = labels {
            if let Some(domain) = self.label_domain_in_view(view, label, &definitions)? {
                return Ok(Some(domain));
            }
        }
        let mut distinct = std::collections::BTreeSet::<Vec<u8>>::new();
        let mut held = 0u64;
        let mut numeric_only = true;
        let mut any_numeric = false;
        let mut null_present = false;
        let mut min: Option<Scalar> = None;
        let mut max: Option<Scalar> = None;
        let mut outcome: Result<bool, String> = Ok(true);
        for (ty, pid) in definitions {
            // A definition with no owner under `labels` says nothing about
            // them: a name stored as text on one label must not hide the
            // numeric range of another.
            if !labels.is_empty()
                && !access::prop_support_label_counts(view, t, pid)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .any(|(label, count)| count > 0 && labels.contains(&label))
            {
                continue;
            }
            if rushdb_lmpg::derived::has_nulls(view, t, OwnerKind::Record, pid, labels)
                .map_err(|e| e.to_string())?
            {
                null_present = true;
            }
            if !self.dictionary_answers(view, pid, labels)? {
                outcome = Ok(false);
                break;
            }
            let numeric = ty.numeric();
            if numeric {
                any_numeric = true;
            } else {
                numeric_only = false;
            }
            let read = rushdb_lmpg::derived::for_each_dictionary_entry(
                view,
                t,
                OwnerKind::Record,
                pid,
                labels,
                &mut |entry, _| {
                    let Some(payload) = entry.get(1..) else {
                        outcome = Err("corrupt value dictionary entry".into());
                        return false;
                    };
                    if !distinct.contains(payload) {
                        let bytes = value_bytes(payload.len());
                        if let Err(error) = meter.charge(bytes) {
                            outcome = Err(error);
                            return false;
                        }
                        held += bytes;
                        distinct.insert(payload.to_vec());
                    }
                    if numeric {
                        if let Ok(scalar) =
                            rushdb_types::encoding::decode_order_preserving(ty, payload)
                        {
                            // Incomparable values replace, as before.
                            let replaces = |held: Option<&Scalar>, beaten: Ordering| {
                                held.is_none_or(|m| {
                                    scalar_cmp(m, &scalar).is_none_or(|order| order == beaten)
                                })
                            };
                            if replaces(min.as_ref(), Ordering::Greater) {
                                min = Some(scalar.clone());
                            }
                            if replaces(max.as_ref(), Ordering::Less) {
                                max = Some(scalar);
                            }
                        }
                    }
                    true
                },
            );
            if let Err(error) = read {
                outcome = Err(error.to_string());
            }
            if outcome.is_err() {
                break;
            }
        }
        meter.release(held);
        if !outcome? {
            return Ok(None);
        }
        Ok(Some(ValueDomainIndex {
            distinct: distinct.len() as u64,
            null_present,
            min: min.map(|scalar| scalar_to_json(&scalar)),
            max: max.map(|scalar| scalar_to_json(&scalar)),
            numeric_only: numeric_only && any_numeric,
        }))
    }

    /// The value domain under one `label` when exactly one of `definitions`
    /// has owners there and the dictionary answers for it: the distinct
    /// count from its counter and a numeric range from the dictionary's
    /// first and last entries, so the read does not grow with the number
    /// of distinct values. `None` sends the caller to the dictionary walk.
    pub(super) fn label_domain_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        label: &str,
        definitions: &[(rushdb_types::model::LogicalType, u64)],
    ) -> Result<Option<ValueDomainIndex>, String> {
        let t = self.tenant();
        let mut held = Vec::new();
        for &(ty, pid) in definitions {
            if access::prop_support_label_counts(view, t, pid)
                .map_err(|e| e.to_string())?
                .into_iter()
                .any(|(owner, count)| count > 0 && owner == label)
            {
                held.push((ty, pid));
            }
        }
        let [(ty, pid)] = held[..] else {
            return Ok(None);
        };
        let labels = [label.to_string()];
        if !self.dictionary_answers(view, pid, &labels)? {
            return Ok(None);
        }
        let derived = |e: rushdb_storage::StorageError| e.to_string();
        let null_present =
            rushdb_lmpg::derived::has_nulls(view, t, OwnerKind::Record, pid, &labels)
                .map_err(derived)?;
        let distinct = rushdb_lmpg::derived::label_distinct(view, t, OwnerKind::Record, label, pid)
            .map_err(derived)?;
        let numeric = ty.numeric();
        let (mut min, mut max) = (None, None);
        if numeric {
            if let Some((first, last)) =
                rushdb_lmpg::derived::dictionary_bounds(view, t, OwnerKind::Record, label, pid)
                    .map_err(derived)?
            {
                let decode = |entry: &[u8]| -> Result<serde_json::Value, String> {
                    let payload = entry.get(1..).ok_or("corrupt value dictionary entry")?;
                    rushdb_types::encoding::decode_order_preserving(ty, payload)
                        .map(|scalar| rushdb_types::value::scalar_to_json(&scalar))
                        .map_err(|e| e.to_string())
                };
                min = Some(decode(&first)?);
                max = Some(decode(&last)?);
            }
        }
        Ok(Some(ValueDomainIndex {
            distinct,
            null_present,
            min,
            max,
            numeric_only: numeric,
        }))
    }

    /// Exact top-k `(value, owner count)` pairs under `labels` (all labels
    /// when empty) from the value dictionary's
    /// refcounts (C7 `TopK`, DC10). `None` (caller counts during the scan)
    /// when a definition holds arrays or long values, or no scalar definition
    /// exists.
    pub(crate) fn value_domain_top_k_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        k: usize,
        labels: &[String],
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<Vec<(serde_json::Value, u64)>>, String> {
        if let [label] = labels {
            if let Some(head) =
                self.label_dictionary_head_in_view(view, property, label, k, meter)?
            {
                return Ok(Some(head));
            }
        }
        Ok(self
            .value_dictionary_in_view(view, property, labels, None, meter)?
            .map(|mut out| {
                for (value, _) in out.drain(k.min(out.len())..) {
                    let encoded = serde_json::to_vec(&value).map_or(0, |bytes| bytes.len());
                    meter.release(value_bytes(encoded));
                }
                out
            }))
    }

    /// The best `k` `(value, owner count)` pairs of one label's dictionary,
    /// ranked as [`Self::value_dictionary_in_view`] ranks (descending count,
    /// ties by the value's JSON text), when exactly one definition of
    /// `property` has owners under `label` and the dictionary answers for
    /// it. Only `k` values are held while the dictionary streams, so a
    /// column of unique values fits the working set. `None` sends the caller
    /// to the full dictionary read.
    ///
    /// # Errors
    ///
    /// Returns a message when a read fails, a row is corrupt, or the meter
    /// stops the read.
    pub(super) fn label_dictionary_head_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        label: &str,
        k: usize,
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<Vec<(serde_json::Value, u64)>>, String> {
        use std::cmp::{Ordering, Reverse};
        use std::collections::BinaryHeap;
        // Heap order: the greatest entry is the worst kept one.
        struct Ranked(u64, String, serde_json::Value);
        impl PartialEq for Ranked {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other) == Ordering::Equal
            }
        }
        impl Eq for Ranked {}
        impl PartialOrd for Ranked {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Ranked {
            fn cmp(&self, other: &Self) -> Ordering {
                Reverse(self.0)
                    .cmp(&Reverse(other.0))
                    .then_with(|| self.1.cmp(&other.1))
            }
        }
        let Some(definitions) = self.scalar_definitions_of(view, property, &[])? else {
            return Ok(None);
        };
        let t = self.tenant();
        let mut held_by_label = Vec::new();
        for (ty, pid) in definitions {
            if access::prop_support_label_counts(view, t, pid)
                .map_err(|e| e.to_string())?
                .into_iter()
                .any(|(owner, count)| count > 0 && owner == label)
            {
                held_by_label.push((ty, pid));
            }
        }
        let [(ty, pid)] = held_by_label[..] else {
            return Ok(None);
        };
        let labels = [label.to_string()];
        if !self.dictionary_answers(view, pid, &labels)? {
            return Ok(None);
        }
        let mut heap: BinaryHeap<Ranked> = BinaryHeap::with_capacity(k.saturating_add(1));
        let mut held = 0u64;
        let mut outcome: Result<(), String> = Ok(());
        let read = rushdb_lmpg::derived::for_each_dictionary_entry(
            view,
            t,
            OwnerKind::Record,
            pid,
            &labels,
            &mut |entry, owner_count| {
                if k == 0 {
                    return false;
                }
                // A count below the worst kept one cannot enter a full head.
                if heap.len() == k && heap.peek().is_some_and(|worst| owner_count < worst.0) {
                    return true;
                }
                let Some(value) = entry
                    .get(1..)
                    .and_then(|payload| dictionary_value(ty, payload))
                else {
                    return true;
                };
                let text = serde_json::to_string(&value).unwrap_or_default();
                let bytes = value_bytes(text.len());
                if let Err(error) = meter.charge(bytes) {
                    outcome = Err(error);
                    return false;
                }
                held += bytes;
                heap.push(Ranked(owner_count, text, value));
                if heap.len() > k {
                    if let Some(dropped) = heap.pop() {
                        let bytes = value_bytes(dropped.1.len());
                        meter.release(bytes);
                        held -= bytes;
                    }
                }
                true
            },
        );
        if let Err(error) = read.map_err(|e| e.to_string()).and(outcome) {
            meter.release(held);
            return Err(error);
        }
        // Kept values stay charged while the caller holds them, as the full
        // dictionary read leaves them.
        Ok(Some(
            heap.into_sorted_vec()
                .into_iter()
                .map(|Ranked(count, _, value)| (value, count))
                .collect(),
        ))
    }

    /// Every distinct `(value, owner count)` pair under `labels` (all labels
    /// when empty) from the value dictionary, keeping only the values that
    /// match `search`, ranked by descending owner count (ties by the
    /// value's JSON text). Values read back as the records response shows
    /// them. `None` (caller scans) when a definition holds arrays or long
    /// values, or no scalar definition exists.
    ///
    /// The dictionary is streamed, and each kept value is charged to `meter`
    /// as it is kept; the returned values stay charged while the caller
    /// holds them.
    ///
    /// # Errors
    ///
    /// Returns a message when a read fails, a row is corrupt, or the meter
    /// stops the read.
    pub(crate) fn value_dictionary_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        labels: &[String],
        search: Option<&ValueMatcher>,
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<Vec<(serde_json::Value, u64)>>, String> {
        self.value_dictionary_of_types_in_view(view, property, labels, &[], search, meter)
    }

    /// [`Self::value_dictionary_in_view`] over the property's definitions of
    /// `types` only (all when empty).
    pub(crate) fn value_dictionary_of_types_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        labels: &[String],
        types: &[rushdb_types::model::LogicalType],
        search: Option<&ValueMatcher>,
        meter: &mut WorkingSet<'_>,
    ) -> Result<Option<Vec<(serde_json::Value, u64)>>, String> {
        use std::collections::hash_map::Entry;
        use std::collections::HashMap;
        let Some(definitions) = self.scalar_definitions_of(view, property, types)? else {
            return Ok(None);
        };
        if definitions.is_empty() {
            return Ok(None);
        }
        let t = self.tenant();
        // Across definitions the higher count wins; within one, a value held
        // under several labels sums their counts.
        let mut counts: HashMap<Vec<u8>, (serde_json::Value, u64)> = HashMap::new();
        let mut held = 0u64;
        let mut outcome: Result<bool, String> = Ok(true);
        for (ty, pid) in definitions {
            if !self.dictionary_answers(view, pid, labels)? {
                outcome = Ok(false);
                break;
            }
            let mut definition: HashMap<Vec<u8>, (serde_json::Value, u64)> = HashMap::new();
            let read = rushdb_lmpg::derived::for_each_dictionary_entry(
                view,
                t,
                OwnerKind::Record,
                pid,
                labels,
                &mut |entry, owner_count| {
                    let Some(payload) = entry.get(1..) else {
                        outcome = Err("corrupt value dictionary entry".into());
                        return false;
                    };
                    let Some(value) = dictionary_value(ty, payload) else {
                        return true;
                    };
                    if search.is_some_and(|search| !search.matches(&value)) {
                        return true;
                    }
                    let fingerprint = match serde_json::to_vec(&value) {
                        Ok(fingerprint) => fingerprint,
                        Err(error) => {
                            outcome = Err(error.to_string());
                            return false;
                        }
                    };
                    match definition.entry(fingerprint) {
                        Entry::Occupied(mut kept) => kept.get_mut().1 += owner_count,
                        Entry::Vacant(slot) => {
                            let bytes = value_bytes(slot.key().len());
                            if let Err(error) = meter.charge(bytes) {
                                outcome = Err(error);
                                return false;
                            }
                            held += bytes;
                            slot.insert((value, owner_count));
                        }
                    }
                    true
                },
            );
            if let Err(error) = read {
                outcome = Err(error.to_string());
            }
            if outcome.is_err() {
                break;
            }
            for (fingerprint, (value, count)) in definition {
                match counts.entry(fingerprint) {
                    Entry::Occupied(mut kept) => {
                        let bytes = value_bytes(kept.key().len());
                        meter.release(bytes);
                        held -= bytes;
                        kept.get_mut().1 = kept.get().1.max(count);
                    }
                    Entry::Vacant(slot) => {
                        slot.insert((value, count));
                    }
                }
            }
        }
        if !matches!(outcome, Ok(true)) {
            meter.release(held);
            outcome?;
            return Ok(None);
        }
        let mut out: Vec<(serde_json::Value, u64)> = counts.into_values().collect();
        out.sort_by(|a, b| {
            b.1.cmp(&a.1).then_with(|| {
                let left = serde_json::to_string(&a.0).unwrap_or_default();
                let right = serde_json::to_string(&b.0).unwrap_or_default();
                left.cmp(&right)
            })
        });
        Ok(Some(out))
    }
}
