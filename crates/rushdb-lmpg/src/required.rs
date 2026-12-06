//! Required properties: a label-scoped rule that every record of the label
//! carries a non-null value of one property, with an optional default for a
//! record written without it (SQL `NOT NULL` with `DEFAULT`).
//!
//! A rule is one row ([`k::required_key`]), written by
//! [`Mutation::DeclareRequired`] in the commit that also fills the label's
//! existing records. Like a unique index it is enforced in commit expansion,
//! which runs under the writer one commit after another and sees the
//! occurrences of every write path: a commit that leaves a record of the
//! label without a non-null value is refused. A default is filled in when a
//! record is planned ([`with_defaults`]), so a create that omits the property
//! stores it; an explicit null is refused, as in SQL, and so is a retype into
//! the label of a record that lacks it.

use std::collections::{BTreeMap, BTreeSet};

use rushdb_storage::{StorageError, Txn};
use rushdb_types::command::Mutation;
use rushdb_types::ids::{OwnerKind, TenantId};
use rushdb_types::keys as k;
use rushdb_types::occurrence::{decode_occ_value, OccurrenceValue};
use rushdb_types::value::normalize_name;
use serde_json::Value as Json;

use crate::plan::FieldChange;
use crate::reader::TryRead;
use crate::{BatchOp, BatchTx, Lmpg, LmpgError, LmpgResult};

/// The prefix of every refusal by a required property (a conflict on the
/// wire).
pub const REQUIRED_CONFLICT: &str = "required property conflict";

/// One label's rule for one property.
#[derive(Debug, Clone, PartialEq)]
pub struct RequiredRule {
    /// Record label.
    pub label: String,
    /// Normalized property name.
    pub property: String,
    /// What a record created without the property is given.
    pub default: Option<Json>,
}

fn decode_rule(t: TenantId, key: &[u8], raw: &[u8]) -> Result<RequiredRule, StorageError> {
    let (label, property) = k::parse_required_key(t, key).ok_or(StorageError::CorruptLog)?;
    let default = if raw.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(raw).map_err(|_| StorageError::CorruptLog)?)
    };
    Ok(RequiredRule {
        label,
        property,
        default,
    })
}

/// The required-property rules of `label`, or of every label when `None`.
///
/// # Errors
/// Returns [`StorageError`] if the read fails or a rule is corrupt.
pub fn rules<R: TryRead + ?Sized>(
    r: &R,
    t: TenantId,
    label: Option<&str>,
) -> Result<Vec<RequiredRule>, StorageError> {
    let prefix = match label {
        Some(label) => k::required_label_prefix(t, label),
        None => k::required_prefix(t),
    };
    r.range_prefix(&prefix)?
        .iter()
        .map(|(key, raw)| decode_rule(t, key, raw))
        .collect()
}

/// Expand a rule mutation.
pub(crate) fn expand(t: TenantId, m: &Mutation, txn: &mut Txn) {
    match m {
        Mutation::DeclareRequired {
            label,
            property,
            default,
        } => txn.put(
            k::required_key(t, label, property),
            default.clone().unwrap_or_default().into_bytes(),
        ),
        Mutation::DropRequired { label, property } => {
            txn.del(k::required_key(t, label, property));
        }
        _ => {}
    }
}

/// Whether record `owner` holds a non-null value of any of `pids` in `r`.
pub(crate) fn holds_value<R: TryRead + ?Sized>(
    r: &R,
    t: TenantId,
    owner: u64,
    pids: impl IntoIterator<Item = u64>,
) -> Result<bool, StorageError> {
    for pid in pids {
        for (_, raw) in r.range_prefix(&k::occ_pid_prefix(t, OwnerKind::Record, owner, pid))? {
            let occ = decode_occ_value(&raw).map_err(|_| StorageError::CorruptLog)?;
            if matches!(occ.value, OccurrenceValue::Stored { .. }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn record_header(
    txn: &Txn,
    t: TenantId,
    owner: u64,
) -> Result<Option<([u8; 16], String)>, StorageError> {
    txn.get(&k::record_hdr_key(t, owner))?
        .map(|raw| {
            k::decode_record_hdr(&raw)
                .map(|(id, label)| (id, label.to_owned()))
                .ok_or(StorageError::CorruptLog)
        })
        .transpose()
}

/// Refuse the commit when it left a record of `owners` (the records it
/// touched) without a property its label requires. Runs after the commit's
/// mutations are expanded, so it judges the records as committed.
pub(crate) fn enforce(
    txn: &Txn,
    t: TenantId,
    owners: impl IntoIterator<Item = u64>,
) -> Result<(), StorageError> {
    let mut owners = owners.into_iter().peekable();
    if owners.peek().is_none() {
        return Ok(());
    }
    let all = rules(txn, t, None)?;
    if all.is_empty() {
        return Ok(());
    }
    let mut by_label: BTreeMap<&str, Vec<(&RequiredRule, BTreeSet<u64>)>> = BTreeMap::new();
    for rule in &all {
        let pids = crate::index::record_property_pids(txn, t, &rule.property)?;
        by_label
            .entry(rule.label.as_str())
            .or_default()
            .push((rule, pids));
    }
    for owner in owners {
        let Some((id, label)) = record_header(txn, t, owner)? else {
            continue; // deleted by this commit
        };
        for (rule, pids) in by_label.get(label.as_str()).into_iter().flatten() {
            if !holds_value(txn, t, owner, pids.iter().copied())? {
                return Err(StorageError::Builder(format!(
                    "{REQUIRED_CONFLICT}: record {} of `{label}` has no value for `{}`, \
                     which the label requires",
                    uuid::Uuid::from_bytes(id),
                    rule.property
                )));
            }
        }
    }
    Ok(())
}

/// `fields` of a record created under `label`, with the default of every
/// required property they do not name.
///
/// # Errors
/// Returns [`StorageError`] if the rules cannot be read.
pub(crate) fn with_defaults<R: TryRead + ?Sized>(
    r: &R,
    t: TenantId,
    label: &str,
    fields: Vec<(String, FieldChange)>,
) -> Result<Vec<(String, FieldChange)>, StorageError> {
    Ok(apply_defaults(&rules(r, t, Some(label))?, fields))
}

/// `fields` with the default of every rule in `rules` (one label's) they do
/// not name. A batch reads each label's rules once and applies them here.
pub(crate) fn apply_defaults(
    rules: &[RequiredRule],
    mut fields: Vec<(String, FieldChange)>,
) -> Vec<(String, FieldChange)> {
    for rule in rules {
        let Some(default) = &rule.default else {
            continue;
        };
        if !fields
            .iter()
            .any(|(name, _)| normalize_name(name) == rule.property)
        {
            fields.push((rule.property.clone(), FieldChange::Set(default.clone())));
        }
    }
    fields
}

/// What [`Lmpg::declare_required`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Declared {
    /// Existing records given the default.
    pub filled: u64,
    /// The commit that declared the rule.
    pub commit_index: u64,
}

impl Lmpg {
    /// Require `property` on every record of `label`, in one commit that also
    /// gives `default` to every existing record without a non-null value of
    /// it. Without a default, such a record refuses the declaration (SQL
    /// `SET NOT NULL` on a column holding nulls). Declaring a rule that
    /// exists replaces its default.
    ///
    /// The commit is planned with the tenant's commits held, so no write
    /// slips in between the records it reads and the rule it writes.
    ///
    /// # Errors
    /// [`LmpgError::Conflict`] naming a record without the property when no
    /// default is given, or a failed read or commit.
    pub fn declare_required(
        &self,
        label: &str,
        property: &str,
        default: Option<&Json>,
    ) -> LmpgResult<Declared> {
        let property = normalize_name(property);
        if property.is_empty() || label.is_empty() {
            return Err(LmpgError::Conflict(
                "invalid required property: a label and a property name must be given".into(),
            ));
        }
        if default.is_some_and(Json::is_null) {
            return Err(LmpgError::Conflict(
                "invalid default: the default of a required property must not be null".into(),
            ));
        }
        let storage = |e: StorageError| LmpgError::Conflict(e.to_string());
        self.with_writes_held(|| {
            let view = self.store.read_view().map_err(storage)?;
            let pids: Vec<u64> = crate::index::record_property_types(&view, self.tenant, &property)
                .map_err(storage)?
                .into_iter()
                .map(|(_, pid)| pid)
                .collect();
            let mut batch = BatchTx { ops: Vec::new() };
            for record in
                crate::label_schema::label_records(&view, self.tenant, label).map_err(storage)?
            {
                if holds_value(&view, self.tenant, record.ordinal, pids.iter().copied())
                    .map_err(storage)?
                {
                    continue;
                }
                let Some(default) = default else {
                    return Err(LmpgError::Conflict(format!(
                        "{REQUIRED_CONFLICT}: record {} of `{label}` has no value for \
                         `{property}`; give a default or set one first",
                        uuid::Uuid::from_bytes(record.record_id)
                    )));
                };
                batch.ops.push(BatchOp::UpdateFields {
                    owner: OwnerKind::Record,
                    owner_ord: record.ordinal,
                    owner_public_id: record.record_id,
                    fields: vec![(property.clone(), FieldChange::Set(default.clone()))],
                });
            }
            let filled = batch.ops.len() as u64;
            batch
                .ops
                .push(BatchOp::LabelSchema(Mutation::DeclareRequired {
                    label: label.to_owned(),
                    property: property.clone(),
                    default: default.map(Json::to_string),
                }));
            let committed = self.run_batch_at_version(batch, view.commit_index())?;
            Ok(Declared {
                filled,
                commit_index: committed.commit_index,
            })
        })?
    }

    /// Stop requiring `property` on the records of `label`; `false` when no
    /// such rule exists.
    ///
    /// # Errors
    /// Returns [`LmpgError`] if the read or the commit fails.
    pub fn drop_required(&self, label: &str, property: &str) -> LmpgResult<bool> {
        let property = normalize_name(property);
        let view = self
            .store
            .read_view()
            .map_err(|e| LmpgError::Conflict(e.to_string()))?;
        if view
            .get(&k::required_key(self.tenant, label, &property))
            .map_err(|e| LmpgError::Conflict(e.to_string()))?
            .is_none()
        {
            return Ok(false);
        }
        self.run_batch(BatchTx {
            ops: vec![BatchOp::LabelSchema(Mutation::DropRequired {
                label: label.to_owned(),
                property,
            })],
        })?;
        Ok(true)
    }
}
