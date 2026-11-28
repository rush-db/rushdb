//! Node catalog operations. Context entry points retain caller-owned
//! snapshot, tenant, cancellation, and budget semantics.
//!
//! Where code goes:
//! - this file: labels, counts, metadata, property ids and names;
//! - `catalog/domains.rs`: value domains, dictionaries and distinct counts;
//! - `catalog/describe.rs`: `describe.properties` and its catalog and scan
//!   paths.

use super::{
    access, logical_type_name, paginate_entries, type_name_str, Arc, CachedMetadata, OwnerKind,
    PropertyMetadata, RequestScope, ValueDomainIndex,
};

mod describe;
mod domains;

// The moved bodies name these through `super::`, as they did from here.
use super::{only_label, resident_catalog, SCHEMA_SAMPLE_CAP};

/// A text property's exact distinct count and, when few, its values with owner counts.
pub(super) type ScannedText = (u64, Vec<(serde_json::Value, u64)>);
impl RequestScope<'_> {
    // The tenant identity is collision-free and derived from the request
    // scope, so the keyspace prefix is the sole isolation boundary. Records
    // never carry a discriminator property; nothing is stamped on write,
    // injected into queries, or stripped from responses. The scope value is
    // only used to derive the tenant id and to match the protocol context.

    // ---- graph ----------------------------------------------------------

    /// Sorted labels present for the current tenant.
    ///
    /// # Errors
    ///
    /// Returns a message when the label catalog cannot be read.
    pub fn labels(&self) -> Result<Vec<String>, String> {
        Ok(self.metadata_cached()?.0.clone())
    }

    /// Read labels from a caller-owned snapshot. Protocol describe paths use
    /// this entry point so catalog metadata cannot switch to a newer commit
    /// after the request context has pinned its view.
    pub(crate) fn labels_in_view(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<Vec<String>, String> {
        let data = self.metadata_cached_in_view(view)?;
        Ok(data.0.clone())
    }

    /// Read exact per-label counts from a caller-owned snapshot.
    pub(crate) fn label_counts_in_view(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<Vec<(String, u64)>, String> {
        let data = self.metadata_cached_in_view(view)?;
        Ok(data.1.clone())
    }

    /// `(labels, per-label counts)` from the resident label catalog: exact
    /// for the view, valid until a commit writes the tenant's labels.
    pub(super) fn metadata_cached(&self) -> Result<CachedMetadata, String> {
        let view = self.store.read_view().map_err(|e| e.to_string())?;
        self.metadata_cached_in_view(&view)
    }

    pub(super) fn metadata_cached_in_view(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<CachedMetadata, String> {
        let tenant = self.tenant();
        super::resident_catalog::cached::<super::resident_catalog::Labels, _>(view, tenant, || {
            super::resident_catalog::label_catalog(view, tenant).map_err(|e| e.to_string())
        })
    }

    /// Per-label live record counts from the maintained label catalog
    /// (`O(labels)`), used by unscoped schema description.
    ///
    /// # Errors
    ///
    /// Returns a message when the label catalog cannot be read.
    pub fn label_counts(&self) -> Result<Vec<(String, u64)>, String> {
        Ok(self.metadata_cached()?.1.clone())
    }

    /// Typed scalar definitions `(type, pid)` of an unscoped record property,
    /// or `None` when no record ever carried the name.
    /// The property's scalar definitions of `types` (all when empty).
    pub(super) fn scalar_definitions_of(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        types: &[rushdb_types::model::LogicalType],
    ) -> Result<Option<Vec<(rushdb_types::model::LogicalType, u64)>>, String> {
        Ok(self
            .scalar_definitions(view, property)?
            .map(|mut definitions| {
                if !types.is_empty() {
                    definitions.retain(|(ty, _)| types.contains(ty));
                }
                definitions
            }))
    }

    pub(super) fn scalar_definitions(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
    ) -> Result<Option<Vec<(rushdb_types::model::LogicalType, u64)>>, String> {
        use rushdb_lmpg::reader::keys_ext as kx;
        use rushdb_types::model::{LogicalType, TypeState};
        let t = self.tenant();
        let norm = rushdb_types::value::normalize_name(property);
        let sig = kx::family_sig_key(t, "default", OwnerKind::Record, &norm);
        let Some(raw) = view.get(&sig).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let fid = u64::from_be_bytes(
            raw.as_slice()
                .try_into()
                .map_err(|_| "corrupt family signature".to_string())?,
        );
        let mut out = Vec::new();
        for ty in LogicalType::CATALOG_ORDER {
            let Some(pid_raw) = view
                .get(&kx::definition_key(t, fid, TypeState::Known(ty)))
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            out.push((
                ty,
                u64::from_be_bytes(
                    pid_raw
                        .as_slice()
                        .try_into()
                        .map_err(|_| "corrupt property definition".to_string())?,
                ),
            ));
        }
        Ok(Some(out))
    }

    /// Whether any record under `labels` (all labels when empty) holds an
    /// explicit null for `property`, under any of its definitions, the
    /// untyped one (a null seen before any value) included. Nulls are not
    /// dictionary entries, so a list read from the dictionary would miss them.
    ///
    /// # Errors
    ///
    /// Returns a message when a read fails or a row is corrupt.
    pub(crate) fn explicit_nulls_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        property: &str,
        labels: &[String],
    ) -> Result<bool, String> {
        use rushdb_lmpg::reader::keys_ext as kx;
        use rushdb_types::model::{LogicalType, TypeState};
        let t = self.tenant();
        let norm = rushdb_types::value::normalize_name(property);
        let sig = kx::family_sig_key(t, "default", OwnerKind::Record, &norm);
        let Some(raw) = view.get(&sig).map_err(|e| e.to_string())? else {
            return Ok(false);
        };
        let fid = u64::from_be_bytes(
            raw.as_slice()
                .try_into()
                .map_err(|_| "corrupt family signature".to_string())?,
        );
        let states = std::iter::once(TypeState::Unresolved)
            .chain(LogicalType::CATALOG_ORDER.map(TypeState::Known));
        for state in states {
            let Some(pid_raw) = view
                .get(&kx::definition_key(t, fid, state))
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let pid = u64::from_be_bytes(
                pid_raw
                    .as_slice()
                    .try_into()
                    .map_err(|_| "corrupt property definition".to_string())?,
            );
            if rushdb_lmpg::derived::has_nulls(view, t, OwnerKind::Record, pid, labels)
                .map_err(|e| e.to_string())?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether vector writes/searches must carry an explicit index name.
    #[must_use]
    pub fn require_vector_index_name(&self) -> bool {
        self.require_vector_index_name
    }

    /// See `resources.introspection-value-max-chars` (0 = no cap).
    #[must_use]
    pub fn introspection_value_max_chars(&self) -> usize {
        self.introspection_value_max_chars
    }
    /// Property-definition metadata keyed by normalized property name. A
    /// family may have more than one typed definition, and every definition
    /// gets its own public id.
    pub(super) fn property_meta_in_view(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<PropertyMetadata, String> {
        property_meta(view, self.tenant())
    }

    /// Property definitions actually present on records matched by a query.
    /// The id is a tenant-local ordinal reference: it is only ever resolved
    /// against the current request's tenant catalog (`resolve_property_name`),
    /// so it carries no tenant fingerprint or cross-tenant capability.
    pub(super) fn public_property_id(property_id: u64) -> String {
        format!("p{property_id:016x}")
    }

    /// The property id behind [`Self::public_property_id`].
    pub(super) fn private_property_id(public: &str) -> Option<u64> {
        let hex = public.strip_prefix('p')?;
        (hex.len() == 16)
            .then(|| u64::from_str_radix(hex, 16).ok())
            .flatten()
    }

    /// Exact `(min, max)` of `pid` on `label` from the bounds of the label's
    /// value dictionary, whose entries sort in value order; `None` when the
    /// dictionary does not hold every value (arrays, long strings) or holds
    /// none. Datetimes render as records do.
    fn exact_range(
        &self,
        view: &rushdb_storage::ReadView,
        meta: &PropertyMetadata,
        label: &str,
        pid: u64,
    ) -> Result<Option<(serde_json::Value, serde_json::Value)>, String> {
        let Some(ty) = meta
            .values()
            .flatten()
            .find_map(|(id, _, _, logical)| (*id == pid).then_some(*logical))
        else {
            return Ok(None);
        };
        let scope = [label.to_string()];
        if !self.dictionary_answers(view, pid, &scope)? {
            return Ok(None);
        }
        // Entries whose count falls to zero are deleted on write, so the
        // first and last key are the live minimum and maximum: a few dozen
        // seeks, not a walk of the dictionary.
        let (first, last) = rushdb_lmpg::derived::dictionary_bounds(
            view,
            self.tenant(),
            OwnerKind::Record,
            label,
            pid,
        )
        .map_err(|e| e.to_string())?
        .unzip();
        let decode = |entry: Option<Vec<u8>>| -> Result<Option<serde_json::Value>, String> {
            let Some(entry) = entry else {
                return Ok(None);
            };
            let payload = entry
                .get(1..)
                .ok_or_else(|| "corrupt value dictionary entry".to_string())?;
            let scalar = rushdb_types::encoding::decode_order_preserving(ty, payload)
                .map_err(|e| e.to_string())?;
            Ok(Some(rushdb_types::value::scalar_to_json(&scalar)))
        };
        Ok(decode(first)?.zip(decode(last)?))
    }

    /// Resolve either a stable property identifier or a raw property name.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn resolve_property_name(&self, id: &str) -> Result<String, String> {
        let view = self.store.read_view().map_err(|e| e.to_string())?;
        self.resolve_property_name_in_view(&view, id)
    }

    /// The untyped definition every explicit `null` of a record property
    /// lands on: `(pid, display name)` per family that has one. Described as
    /// the property's `null` entry, beside any typed entries.
    pub(super) fn null_properties_in_view(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<Vec<(u64, String)>, String> {
        use rushdb_types::keys::{key, P_FAMILY};
        let tenant = self.tenant();
        let mut families = std::collections::BTreeMap::new();
        for (_, raw) in view
            .range_prefix(&key(tenant, &[P_FAMILY, b""]))
            .map_err(|e| e.to_string())?
        {
            let fam: rushdb_types::occurrence::PropertyFamily = serde_json::from_slice(&raw)
                .map_err(|e| format!("corrupt property family: {e}"))?;
            families.insert(fam.family_id, fam);
        }
        let mut untyped = Vec::new();
        for (_, raw) in view
            .range_prefix(&key(tenant, &[b"property-row", b""]))
            .map_err(|e| e.to_string())?
        {
            let def: rushdb_types::occurrence::PropertyDefinition = serde_json::from_slice(&raw)
                .map_err(|e| format!("corrupt property definition: {e}"))?;
            if def.type_state == rushdb_types::model::TypeState::Unresolved {
                untyped.push((def.family_id, def.property_id));
            }
        }
        Ok(untyped
            .into_iter()
            .filter_map(|(family, pid)| {
                let fam = families.get(&family)?;
                (fam.namespace == "default" && fam.owner_scope == OwnerKind::Record)
                    .then(|| (pid, fam.display_name.clone()))
            })
            .collect())
    }

    /// Resolve a property identifier against a caller-owned pinned view.
    pub(crate) fn resolve_property_name_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        id: &str,
    ) -> Result<String, String> {
        if id.starts_with('p') {
            for (norm, defs) in self.property_meta_in_view(view)? {
                for (pid, _, _, _) in defs {
                    if Self::public_property_id(pid) == id {
                        return Ok(norm);
                    }
                }
            }
        }
        Ok(rushdb_types::value::normalize_name(id))
    }
}

/// A value-dictionary payload of type `ty` in its public form (a datetime
/// in UTC: the dictionary keeps no offset), or `None` when it does not
/// decode.
fn dictionary_value(
    ty: rushdb_types::model::LogicalType,
    payload: &[u8],
) -> Option<serde_json::Value> {
    let scalar = rushdb_types::encoding::decode_order_preserving(ty, payload).ok()?;
    Some(rushdb_types::value::scalar_to_json(&scalar))
}

/// Every known-typed record property of `tenant` at `view`: normalized
/// name → `(pid, display name, type name, type)` per typed definition.
pub(super) fn property_meta(
    view: &rushdb_storage::ReadView,
    tenant: rushdb_types::ids::TenantId,
) -> Result<PropertyMetadata, String> {
    use rushdb_types::keys::{key, P_FAMILY};
    // Include the separator: `property-family-signature` is a different
    // key family and must not be scanned as a PropertyFamily row.
    let pref = key(tenant, &[P_FAMILY, b""]);
    let mut families = std::collections::BTreeMap::new();
    let mut out = std::collections::BTreeMap::new();
    for (_, raw) in view.range_prefix(&pref).map_err(|e| e.to_string())? {
        let fam: rushdb_types::occurrence::PropertyFamily =
            serde_json::from_slice(&raw).map_err(|e| format!("corrupt property family: {e}"))?;
        families.insert(fam.family_id, fam);
    }
    // Scan definitions once, not once per property family.
    for (_, raw) in view
        .range_prefix(&key(tenant, &[b"property-row", b""]))
        .map_err(|e| e.to_string())?
    {
        let def: rushdb_types::occurrence::PropertyDefinition = serde_json::from_slice(&raw)
            .map_err(|e| format!("corrupt property definition: {e}"))?;
        let fam = families
            .get(&def.family_id)
            .ok_or("corrupt property definition: missing family")?;
        if fam.namespace != "default" || fam.owner_scope != OwnerKind::Record {
            continue;
        }
        if let rushdb_types::model::TypeState::Known(ty) = def.type_state {
            out.entry(fam.normalized_name.clone())
                .or_insert_with(Vec::new)
                .push((
                    def.property_id,
                    fam.display_name.clone(),
                    type_name_str(ty),
                    ty,
                ));
        }
    }
    Ok(out)
}
