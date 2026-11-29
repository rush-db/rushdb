//! `describe.properties`: a label set's properties, their types and owner counts, from the catalog or a scan.

use super::{
    access, logical_type_name, paginate_entries, Arc, OwnerKind, PropertyMetadata, RequestScope,
};

impl RequestScope<'_> {
    /// Describe property definitions, types, support counts, and value statistics for matching records.
    ///
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn describe_properties(
        &self,
        body: &serde_json::Value,
    ) -> Result<Vec<rushdb_protocol::PropertyDescription>, String> {
        let view = Arc::new(self.store.read_view().map_err(|e| e.to_string())?);
        self.describe_properties_in_view(&view, body, None, &|| false)
    }

    /// Describe properties from a caller-owned pinned snapshot. An
    /// unfiltered request is answered from the `describe` resident layer
    /// while nothing it reads was written, else computed and offered to it.
    pub(crate) fn describe_properties_in_view(
        &self,
        view: &Arc<rushdb_storage::ReadView>,
        body: &serde_json::Value,
        matched: Option<&[u64]>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<rushdb_protocol::PropertyDescription>, String> {
        let unfiltered = matched.is_none()
            && body.get("where").is_none_or(|v| {
                v.is_null() || v.as_object().is_some_and(serde_json::Map::is_empty)
            });
        if !unfiltered {
            return self.describe_properties_computed(view, body, matched, is_cancelled);
        }
        let layer = view
            .residents()
            .layer::<super::resident_catalog::Describes>();
        let key = (self.tenant(), body.to_string());
        if let Some(answer) = layer.get(&key, view) {
            return Ok(answer.as_ref().clone());
        }
        let answer = self.describe_properties_computed(view, body, None, is_cancelled)?;
        layer.offer(key, view, Arc::new(answer.clone()));
        Ok(answer)
    }

    #[expect(
        clippy::too_many_lines,
        clippy::cast_possible_truncation,
        reason = "single linear operation/reader; splitting it would scatter shared borrows and hurt auditability"
    )]
    pub(super) fn describe_properties_computed(
        &self,
        view: &Arc<rushdb_storage::ReadView>,
        body: &serde_json::Value,
        matched: Option<&[u64]>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<rushdb_protocol::PropertyDescription>, String> {
        let meta = self.property_meta_in_view(view)?;
        let null_only = self.null_properties_in_view(view)?;
        // E8 type-split siblings: every definition sharing a normalized name
        // carries the other canonical types present for that name, so a
        // client cached on a single-type definition can detect partitioned
        // support mechanically instead of silently under-reading. Siblings
        // are logical type names (`int64` vs `float64`): the display
        // `value_type` collapses both to `number`, which is exactly the
        // false-certainty hazard this flag exists to dispel.
        let mut sibling_map: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for (norm, defs) in &meta {
            let mut types: Vec<String> = defs
                .iter()
                .map(|(_, _, _, logical)| logical_type_name(*logical))
                .collect();
            types.sort();
            types.dedup();
            if types.len() > 1 {
                sibling_map.insert(norm.clone(), types);
            }
        }
        let siblings_of = |norm: &str, logical: &rushdb_types::model::LogicalType| -> Vec<String> {
            let here = logical_type_name(*logical);
            sibling_map.get(norm).map_or_default(|types| {
                types
                    .iter()
                    .filter(|t| t.as_str() != here)
                    .cloned()
                    .collect()
            })
        };
        // E2 entry pagination: slice of the returned entry list, independent
        // of the stats scan window below.
        let entry_skip = body
            .get("entry_skip")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let entry_limit = body
            .get("entry_limit")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as usize);
        // E2 catalog detail: names, types, exact support counts, array shape
        // and sibling flags from catalog indexes alone (no record scan).
        // A filtered (`where`) catalog read is refused — filtering needs the
        // record scan, which is exactly what `Full` (the default) does.
        let catalog = body
            .get("detail")
            .and_then(|v| v.as_str())
            .is_some_and(|d| d == "catalog");
        let where_empty = match body.get("where") {
            None => true,
            Some(v) => v.is_null() || v.as_object().is_some_and(serde_json::Map::is_empty),
        };
        if catalog {
            if !where_empty {
                return Err(
                    "catalog detail does not support `where`; use full detail or a label filter"
                        .to_string(),
                );
            }
            let mut out = merge_number_definitions(
                self.describe_properties_catalog(view, &meta, &null_only, &siblings_of, body)?,
                &meta,
            );
            out.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(paginate_entries(out, entry_skip, entry_limit));
        }
        // Resolve the match set to ordinals through the shared search path,
        // then attribute statistics per (label, pid) from occurrence rows, so
        // one describe.schema call yields per-label properties without
        // building record JSON. Filtered support counts cover every match
        // (an oversized match set fails on the query working-set cap rather
        // than returning a partial count disguised as an exact one); the
        // unfiltered read takes samples from the first 10k records and
        // exact counts from the catalog below.
        let document = serde_json::json!({
            "labels": body.get("labels").cloned().unwrap_or(serde_json::Value::Array(vec![])),
            "where": body.get("where").cloned().unwrap_or_else(|| serde_json::json!({})),
        });
        let parsed =
            rushdb_query::document::parse_document(&document).map_err(|e| e.to_string())?;
        let described: std::collections::HashSet<u64> = meta
            .values()
            .flat_map(|defs| defs.iter().map(|(pid, _, _, _)| *pid))
            .chain(null_only.iter().map(|(pid, _)| *pid))
            .collect();
        let (stats, catalog) = if where_empty {
            // The unfiltered sample covers only the first records of each
            // label (10k shared between the labels, at least 1k each), so
            // the read does not grow with a label and a label written after
            // others still has samples. Support, shape and ranges come from
            // the catalog below, so only the samples are read, through each
            // property's presence rows.
            let labels = if parsed.search.labels.is_empty() {
                self.labels_in_view(view)?
            } else {
                parsed.search.labels.clone()
            };
            let each = (10_000 / labels.len().max(1)).max(1_000);
            let mut samples: std::collections::BTreeMap<String, Vec<u64>> =
                std::collections::BTreeMap::new();
            for label in labels {
                let search = rushdb_query::SearchRequest {
                    labels: vec![label.clone()],
                    ..parsed.search.clone()
                };
                let mut ords = self.facet_ordinals_first(view, &search, each, is_cancelled)?;
                ords.sort_unstable();
                ords.dedup();
                samples.insert(label, ords);
            }
            let catalog =
                self.describe_properties_catalog(view, &meta, &null_only, &siblings_of, body)?;
            let mut wanted = Vec::new();
            for entry in &catalog {
                let (Some(label), Some(pid)) =
                    (entry.label.as_ref(), Self::private_property_id(&entry.id))
                else {
                    continue;
                };
                if entry.records_count == 0 || !described.contains(&pid) {
                    continue;
                }
                // Every stored value is counted by the label's dictionary or
                // long-value counter, so a property holding fewer distinct
                // values than the cap is complete at that many samples.
                let distinct = rushdb_lmpg::derived::label_distinct(
                    view.as_ref(),
                    self.tenant(),
                    OwnerKind::Record,
                    label,
                    pid,
                )
                .map_err(|e| e.to_string())?;
                let target = usize::try_from(distinct)
                    .unwrap_or(usize::MAX)
                    .min(super::SCHEMA_SAMPLE_CAP);
                wanted.push((label.clone(), pid, target));
            }
            let stats =
                self.facet_property_samples(view.as_ref(), &samples, &wanted, is_cancelled)?;
            (stats, Some(catalog))
        } else {
            let resolved;
            // The caller may have resolved this filtered query's match set.
            let ords: &[u64] = if let Some(ords) = matched {
                ords
            } else {
                resolved = self.facet_ordinals(view, &parsed.search, is_cancelled)?;
                &resolved
            };
            (
                self.facet_property_stats(
                    view.as_ref(),
                    ords,
                    &described,
                    super::only_label(&parsed.search.labels),
                    is_cancelled,
                )?,
                None,
            )
        };
        let catalog_view = where_empty.then(|| Arc::clone(view));
        // The types each name holds on each label within the match set.
        let present: std::collections::BTreeSet<(&str, &str, String)> = stats
            .keys()
            .filter_map(|(label, pid)| {
                meta.iter().find_map(|(norm, defs)| {
                    defs.iter()
                        .find(|(id, _, _, _)| id == pid)
                        .map(|(_, _, _, logical)| {
                            (label.as_str(), norm.as_str(), logical_type_name(*logical))
                        })
                })
            })
            .collect();
        let mut out: Vec<rushdb_protocol::PropertyDescription> = stats
            .iter()
            .filter_map(|((label, pid), s)| {
                let typed = meta
                    .values()
                    .flat_map(|defs| defs.iter())
                    .find(|(definition_pid, _, _, _)| definition_pid == pid);
                let (name, value_type, sibling_types) = if let Some((_, name, ty, logical)) = typed
                {
                    let norm = rushdb_types::value::normalize_name(name);
                    let siblings = siblings_of(&norm, logical)
                        .into_iter()
                        .filter(|sibling| {
                            present.contains(&(label.as_str(), norm.as_str(), sibling.clone()))
                        })
                        .collect();
                    (name.clone(), ty.clone(), siblings)
                } else {
                    let (_, name) = null_only.iter().find(|(null_pid, _)| null_pid == pid)?;
                    (name.clone(), "null".to_string(), Vec::new())
                };
                Some(rushdb_protocol::PropertyDescription {
                    id: Self::public_property_id(*pid),
                    records_count: s.records_count as u64,
                    label: Some(label.clone()),
                    is_array: s.is_array,
                    sibling_types,
                    sample_values: s.samples.clone(),
                    min: s.min.clone(),
                    max: s.max.clone(),
                    name,
                    value_type,
                })
            })
            .collect();
        if where_empty {
            // The bounded scan above supplies samples and ranges. Replace its
            // support facts with the exact maintained `(label, pid)` catalog;
            // this also removes typed siblings that were not actually present
            // on a sampled label.
            let Some(catalog_view) = catalog_view.as_ref() else {
                unreachable!("unfiltered scan retains its catalog view")
            };
            let mut exact: std::collections::BTreeMap<
                (String, String),
                rushdb_protocol::PropertyDescription,
            > = catalog
                .unwrap_or_default()
                .into_iter()
                .filter_map(|entry| Some(((entry.label.clone()?, entry.id.clone()), entry)))
                .collect();
            out.retain_mut(|entry| {
                let Some(label) = entry.label.as_ref() else {
                    return false;
                };
                let Some(catalog_entry) = exact.remove(&(label.clone(), entry.id.clone())) else {
                    return false;
                };
                entry.records_count = catalog_entry.records_count;
                entry.is_array = catalog_entry.is_array;
                // Type splits on this label, not elsewhere in the tenant.
                entry.sibling_types = catalog_entry.sibling_types;
                true
            });
            // Catalog entries outside the bounded sample remain part of the
            // schema, with empty sample fields from the catalog row.
            out.extend(exact.into_values());
            // The sample's range would describe the first records only:
            // ranges come from the label's value dictionary instead, exact
            // over every record, and are left out where the dictionary does
            // not hold every value (arrays, long strings).
            for entry in &mut out {
                let range = match (entry.label.as_ref(), Self::private_property_id(&entry.id)) {
                    (Some(label), Some(pid)) => {
                        self.exact_range(catalog_view.as_ref(), &meta, label, pid)?
                    }
                    _ => None,
                };
                (entry.min, entry.max) = range.unzip();
            }
        }
        let mut out = merge_number_definitions(out, &meta);
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(paginate_entries(out, entry_skip, entry_limit))
    }

    /// E2 catalog detail: per-`(label, property)` live owner counts, array
    /// shape, and sibling flags from maintained catalog indexes alone — no
    /// record scan. Counts come from the label-scoped support rows
    /// (`P_PROP_SUPPORT`, sharded by owner ordinal); array shape from the
    /// sticky `P_PROP_ARRAY` marker. Cost is
    /// O(properties × labels-with-that-property), independent of record count.
    pub(in crate::node) fn describe_properties_catalog(
        &self,
        view: &Arc<rushdb_storage::ReadView>,
        meta: &PropertyMetadata,
        null_only: &[(u64, String)],
        siblings_of: &dyn Fn(&str, &rushdb_types::model::LogicalType) -> Vec<String>,
        body: &serde_json::Value,
    ) -> Result<Vec<rushdb_protocol::PropertyDescription>, String> {
        let tenant = self.tenant();
        // Absent or empty `labels` = all labels (matches the full-scan path).
        let label_filter: Option<std::collections::BTreeSet<String>> = match body.get("labels") {
            Some(serde_json::Value::Array(items)) if !items.is_empty() => Some(
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            ),
            _ => None,
        };
        // (label, pid) -> description; ordered to match the member-scan oracle.
        let mut out: std::collections::BTreeMap<
            (String, u64),
            rushdb_protocol::PropertyDescription,
        > = std::collections::BTreeMap::new();
        let (supported, present) =
            label_supports(view.as_ref(), tenant, meta, label_filter.as_ref())?;
        for (norm, pid, name, ty, logical, label, records_count) in supported {
            let on_label = present.get(&(label.clone(), norm.to_string()));
            let sibling_types = siblings_of(norm, &logical)
                .into_iter()
                .filter(|sibling| on_label.is_some_and(|types| types.contains(sibling)))
                .collect();
            let is_array = view
                .get(&rushdb_types::keys::array_label_marker_key(
                    tenant,
                    OwnerKind::Record,
                    pid,
                    &label,
                ))
                .map_err(|e| e.to_string())?
                .is_some();
            out.insert(
                (label.clone(), pid),
                rushdb_protocol::PropertyDescription {
                    id: Self::public_property_id(pid),
                    name: name.clone(),
                    value_type: ty.clone(),
                    records_count,
                    label: Some(label),
                    is_array,
                    sibling_types,
                    sample_values: Vec::new(),
                    min: None,
                    max: None,
                },
            );
        }
        // A property only ever set to `null` has type `null`.
        for (pid, name) in null_only {
            for (label, records_count) in
                access::prop_support_label_counts(view.as_ref(), tenant, *pid)
                    .map_err(|e| e.to_string())?
            {
                if label_filter
                    .as_ref()
                    .is_some_and(|filter| !filter.contains(&label))
                {
                    continue;
                }
                out.insert(
                    (label.clone(), *pid),
                    rushdb_protocol::PropertyDescription {
                        id: Self::public_property_id(*pid),
                        name: name.clone(),
                        value_type: "null".to_string(),
                        records_count,
                        label: Some(label),
                        is_array: false,
                        sibling_types: Vec::new(),
                        sample_values: Vec::new(),
                        min: None,
                        max: None,
                    },
                );
            }
        }
        Ok(out.into_values().collect())
    }

    /// Differential oracle for [`Self::describe_properties_catalog`]: compute
    /// the same per-`(label, pid)` counts and array shape by scanning every
    /// label member and its occurrence-owner keys. Test-only; O(records) by
    /// construction, which is exactly why the production path no longer uses
    /// it.
    #[cfg(test)]
    pub(in crate::node) fn describe_properties_catalog_scan(
        &self,
        view: &Arc<rushdb_storage::ReadView>,
        meta: &PropertyMetadata,
        siblings_of: &dyn Fn(&str, &rushdb_types::model::LogicalType) -> Vec<String>,
        body: &serde_json::Value,
    ) -> Result<Vec<rushdb_protocol::PropertyDescription>, String> {
        let tenant = self.tenant();
        // pid -> (norm, display name, display type, logical type) over catalog.
        let mut by_pid: std::collections::BTreeMap<
            u64,
            (String, String, String, rushdb_types::model::LogicalType),
        > = std::collections::BTreeMap::new();
        for (norm, defs) in meta {
            for (pid, name, ty, logical) in defs {
                by_pid.insert(*pid, (norm.clone(), name.clone(), ty.clone(), *logical));
            }
        }
        let labels: Vec<String> = match body.get("labels") {
            Some(serde_json::Value::Array(items)) if !items.is_empty() => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            // Absent or empty = all labels (matches the full-scan path,
            // which treats an empty label list as unscoped).
            _ => access::labels(view.as_ref(), tenant).map_err(|e| e.to_string())?,
        };
        // (label, pid) -> (distinct owners, array evidence).
        let mut counts: std::collections::BTreeMap<(String, u64), (u64, bool)> =
            std::collections::BTreeMap::new();
        for label in &labels {
            let members =
                access::label_members(view.as_ref(), tenant, label).map_err(|e| e.to_string())?;
            for ord in members {
                // pid -> array evidence for this owner, from one occurrence
                // prefix scan.
                let mut per_pid: std::collections::BTreeMap<u64, bool> =
                    std::collections::BTreeMap::new();
                for occ in
                    access::occurrences_of_owner(view.as_ref(), tenant, OwnerKind::Record, ord)
                        .map_err(|e| e.to_string())?
                {
                    *per_pid.entry(occ.pid).or_default() |= occ.array;
                }
                for (pid, is_array) in per_pid {
                    let slot = counts.entry((label.clone(), pid)).or_insert((0, false));
                    slot.0 += 1;
                    slot.1 |= is_array;
                }
            }
        }
        let mut out = Vec::new();
        for ((label, pid), (records, is_array)) in counts {
            let Some((norm, name, ty, logical)) = by_pid.get(&pid) else {
                continue;
            };
            out.push(rushdb_protocol::PropertyDescription {
                id: Self::public_property_id(pid),
                name: name.clone(),
                value_type: ty.clone(),
                records_count: records,
                label: Some(label),
                is_array,
                sibling_types: siblings_of(norm, logical),
                sample_values: Vec::new(),
                min: None,
                max: None,
            });
        }
        Ok(out)
    }
}

/// One `(label, property definition)` with owners on the label: normalized
/// name, pid, display name, display type, logical type, label, owners.
pub(super) type LabelSupport<'a> = (
    &'a str,
    u64,
    &'a String,
    &'a String,
    rushdb_types::model::LogicalType,
    String,
    u64,
);

/// `(label, normalized name)` -> the logical types held there.
pub(super) type TypesOnLabel =
    std::collections::BTreeMap<(String, String), std::collections::BTreeSet<String>>;

/// Every definition's owner count per label (under `label_filter`), and the
/// logical types each normalized name holds on each label, so a type split
/// is reported where it exists, not wherever the name is used.
pub(super) fn label_supports<'a>(
    view: &rushdb_storage::ReadView,
    tenant: rushdb_types::ids::TenantId,
    meta: &'a PropertyMetadata,
    label_filter: Option<&std::collections::BTreeSet<String>>,
) -> Result<(Vec<LabelSupport<'a>>, TypesOnLabel), String> {
    let mut supported = Vec::new();
    let mut present = TypesOnLabel::new();
    for (norm, defs) in meta {
        for (pid, name, ty, logical) in defs {
            for (label, records_count) in
                access::prop_support_label_counts(view, tenant, *pid).map_err(|e| e.to_string())?
            {
                if label_filter.is_some_and(|filter| !filter.contains(&label)) {
                    continue;
                }
                if records_count > 0 {
                    present
                        .entry((label.clone(), norm.clone()))
                        .or_default()
                        .insert(logical_type_name(*logical));
                }
                supported.push((
                    norm.as_str(),
                    *pid,
                    name,
                    ty,
                    *logical,
                    label,
                    records_count,
                ));
            }
        }
    }
    Ok((supported, present))
}

/// Integers and floats are one `number` to clients, but a property holding
/// both is stored in two definitions (`Int64`, then `Float64` once a float
/// arrives). Describe them as one entry per label: the counts add up
/// exactly, since a record holds one of the two (a mixed array is stored as
/// floats); ranges and samples combine; the id is the property's first
/// numeric definition, the same on every label; and the int/float split is
/// not reported as a sibling type.
pub(super) fn merge_number_definitions(
    entries: Vec<rushdb_protocol::PropertyDescription>,
    meta: &super::PropertyMetadata,
) -> Vec<rushdb_protocol::PropertyDescription> {
    // Display name -> id of its first numeric definition.
    let canonical: std::collections::HashMap<&str, String> = meta
        .values()
        .flat_map(|defs| defs.iter())
        .filter(|(_, _, _, logical)| logical.numeric())
        .fold(
            std::collections::HashMap::new(),
            |mut first, (pid, name, _, _)| {
                first
                    .entry(name.as_str())
                    .and_modify(|lowest: &mut u64| *lowest = (*lowest).min(*pid))
                    .or_insert(*pid);
                first
            },
        )
        .into_iter()
        .map(|(name, pid)| (name, RequestScope::public_property_id(pid)))
        .collect();
    let mut merged: Vec<rushdb_protocol::PropertyDescription> = Vec::with_capacity(entries.len());
    let mut at: std::collections::HashMap<(Option<String>, String), usize> =
        std::collections::HashMap::new();
    for mut entry in entries {
        if entry.value_type != "number" {
            merged.push(entry);
            continue;
        }
        if let Some(id) = canonical.get(entry.name.as_str()) {
            entry.id.clone_from(id);
        }
        entry
            .sibling_types
            .retain(|ty| ty != "int64" && ty != "float64");
        let key = (entry.label.clone(), entry.name.clone());
        let Some(&index) = at.get(&key) else {
            at.insert(key, merged.len());
            merged.push(entry);
            continue;
        };
        let into = &mut merged[index];
        into.records_count += entry.records_count;
        into.is_array |= entry.is_array;
        for value in entry.sample_values {
            if into.sample_values.len() < super::SCHEMA_SAMPLE_CAP
                && !into.sample_values.contains(&value)
            {
                into.sample_values.push(value);
            }
        }
        let pick = |current: &mut Option<serde_json::Value>,
                    other: Option<serde_json::Value>,
                    keep: std::cmp::Ordering| {
            if let Some(other) = other {
                let replace = current.as_ref().is_none_or(|value| {
                    rushdb_types::value::json_scalar_cmp(&other, value) == Some(keep)
                });
                if replace {
                    *current = Some(other);
                }
            }
        };
        pick(&mut into.min, entry.min, std::cmp::Ordering::Less);
        pick(&mut into.max, entry.max, std::cmp::Ordering::Greater);
    }
    merged
}
