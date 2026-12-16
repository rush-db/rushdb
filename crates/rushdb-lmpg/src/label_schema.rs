//! Label-scoped property changes: rename a property of one label, or remove
//! it from one label, in one commit (SQL `ALTER TABLE ... RENAME COLUMN` and
//! `DROP COLUMN`).
//!
//! A property name belongs to the tenant (one family per name), so these
//! rewrite the occurrences of the label's records rather than the family:
//! other labels keep the name and their values. Both run with the tenant's
//! commits held, like other DDL, so no write slips in between the records
//! they read and the commit that changes them.

use std::collections::HashSet;

use rushdb_storage::StorageError;
use rushdb_types::command::Mutation;
use rushdb_types::ids::{OwnerKind, TenantId};
use rushdb_types::index::IndexState;
use rushdb_types::keys as k;
use rushdb_types::value::{normalize_name, ID_FIELD, LABEL_FIELD};
use serde_json::Value as Json;

use crate::plan::FieldChange;
use crate::reader::TryRead;
use crate::{BatchOp, BatchTx, Lmpg, LmpgError, LmpgResult, RecordRef};

#[expect(
    clippy::needless_pass_by_value,
    reason = "the error mapper of `map_err`, which hands the error over"
)]
fn storage(error: StorageError) -> LmpgError {
    LmpgError::Conflict(error.to_string())
}

/// The record refs of `label` in `view`, in ordinal order.
pub(crate) fn label_records<R: TryRead + ?Sized>(
    view: &R,
    t: TenantId,
    label: &str,
) -> Result<Vec<RecordRef>, StorageError> {
    let mut out = Vec::new();
    for (key, _) in view.range_prefix(&k::label_member_prefix(t, label))? {
        let (_, ordinal) = k::parse_label_member_key(&key).ok_or(StorageError::CorruptLog)?;
        let raw = view
            .get(&k::record_hdr_key(t, ordinal))?
            .ok_or(StorageError::CorruptLog)?;
        let (record_id, _) = k::decode_record_hdr(&raw).ok_or(StorageError::CorruptLog)?;
        out.push(RecordRef { record_id, ordinal });
    }
    Ok(out)
}

/// What a label-scoped property change did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabelPropertyChange {
    /// Records of the label that carried the property.
    pub records: u64,
    /// Indexes that now name the new property (a rename).
    pub indexes: u64,
    /// The commit, or the snapshot read when nothing changed.
    pub commit_index: u64,
}

impl Lmpg {
    /// The value of property `norm` on each record of `label` that has one
    /// (an explicit null included), read at `view`.
    fn label_values(
        &self,
        view: &rushdb_storage::ReadView,
        label: &str,
        norm: &str,
    ) -> LmpgResult<Vec<(RecordRef, Json)>> {
        let selected = HashSet::from([norm.to_owned()]);
        let mut session = crate::reconstruct::ReconstructSession::new(view, self.tenant);
        let mut out = Vec::new();
        for record in label_records(view, self.tenant, label).map_err(storage)? {
            let Some(Json::Object(doc)) = session
                .reconstruct_record_selected(record.ordinal, &selected)
                .map_err(storage)?
            else {
                continue;
            };
            if let Some((_, value)) = doc
                .into_iter()
                .find(|(name, _)| name != ID_FIELD && name != LABEL_FIELD)
            {
                out.push((record, value));
            }
        }
        Ok(out)
    }

    /// Rename property `from` to `to` on the records of `label`, in one
    /// commit: each value moves to the new name with its type, the label's
    /// indexes on `from` (ordered, unique, full-text) answer for `to` from
    /// the same commit, and a required rule moves with it. Other labels keep
    /// `from`.
    ///
    /// # Errors
    /// [`LmpgError::NotFound`] when no record of `label` has `from`;
    /// [`LmpgError::Conflict`] when the names are the same, a record of
    /// `label` already has `to`, or the read or commit fails.
    pub fn rename_property(
        &self,
        label: &str,
        from: &str,
        to: &str,
    ) -> LmpgResult<LabelPropertyChange> {
        let (from, to) = (normalize_name(from), normalize_name(to));
        if from.is_empty() || to.is_empty() || from == to {
            return Err(LmpgError::Conflict(format!(
                "invalid rename of `{from}` to `{to}`: the names must be two different \
                 property names"
            )));
        }
        self.with_writes_held(|| {
            let view = self.store.read_view().map_err(storage)?;
            if !self.label_values(&view, label, &to)?.is_empty() {
                return Err(LmpgError::Conflict(format!(
                    "property `{to}` already exists on records of `{label}`"
                )));
            }
            let values = self.label_values(&view, label, &from)?;
            if values.is_empty() {
                return Err(LmpgError::NotFound(format!(
                    "no record of `{label}` has a property `{from}`"
                )));
            }
            let mut ops = Vec::new();
            // The index and rule changes come first: a unique index then
            // checks the new name's values as they are written (each claim
            // is already held by the same record), not the old one's.
            let mut indexes = 0u64;
            for def in crate::index::definitions(&view, self.tenant).map_err(storage)? {
                // The index's files keep the column under its name: a
                // rename would leave them stale.
                if def.label == label
                    && !matches!(def.state, IndexState::Dropping { .. })
                    && def.include.iter().any(|column| column.property == from)
                {
                    return Err(LmpgError::Conflict(format!(
                        "property `{from}` is included by text index `{}`: drop the index, \
                         rename the property and declare the index again",
                        def.name
                    )));
                }
                if def.label == label
                    && def.property == from
                    && !matches!(def.state, IndexState::Dropping { .. })
                {
                    ops.push(BatchOp::LabelSchema(Mutation::RetargetIndex {
                        id: def.id,
                        property: to.clone(),
                    }));
                    indexes += 1;
                }
            }
            if let Some(rule) = crate::required::rules(&view, self.tenant, Some(label))
                .map_err(storage)?
                .into_iter()
                .find(|rule| rule.property == from)
            {
                ops.push(BatchOp::LabelSchema(Mutation::DropRequired {
                    label: label.to_owned(),
                    property: from.clone(),
                }));
                ops.push(BatchOp::LabelSchema(Mutation::DeclareRequired {
                    label: label.to_owned(),
                    property: to.clone(),
                    default: rule.default.as_ref().map(Json::to_string),
                }));
            }
            let records = values.len() as u64;
            for (record, value) in values {
                let moved = if value.is_null() {
                    FieldChange::ExplicitNull
                } else {
                    FieldChange::Set(value)
                };
                ops.push(BatchOp::UpdateFields {
                    owner: OwnerKind::Record,
                    owner_ord: record.ordinal,
                    owner_public_id: record.record_id,
                    fields: vec![(to.clone(), moved), (from.clone(), FieldChange::Delete)],
                });
            }
            let committed = self.run_batch_at_version(BatchTx { ops }, view.commit_index())?;
            Ok(LabelPropertyChange {
                records,
                indexes,
                commit_index: committed.commit_index,
            })
        })?
    }

    /// Remove property `name` from the records of `label`, in one commit;
    /// other labels keep it. A required rule on it goes too. The label's
    /// index definitions stay (empty until the property is written again).
    ///
    /// # Errors
    /// Returns [`LmpgError`] if the read or the commit fails.
    pub fn delete_label_property(
        &self,
        label: &str,
        name: &str,
    ) -> LmpgResult<LabelPropertyChange> {
        let name = normalize_name(name);
        self.with_writes_held(|| {
            let view = self.store.read_view().map_err(storage)?;
            let values = self.label_values(&view, label, &name)?;
            let mut ops: Vec<BatchOp> = values
                .iter()
                .map(|(record, _)| BatchOp::UpdateFields {
                    owner: OwnerKind::Record,
                    owner_ord: record.ordinal,
                    owner_public_id: record.record_id,
                    fields: vec![(name.clone(), FieldChange::Delete)],
                })
                .collect();
            if view
                .get(&k::required_key(self.tenant, label, &name))
                .map_err(storage)?
                .is_some()
            {
                ops.push(BatchOp::LabelSchema(Mutation::DropRequired {
                    label: label.to_owned(),
                    property: name.clone(),
                }));
            }
            let commit_index = if ops.is_empty() {
                view.commit_index()
            } else {
                self.run_batch_at_version(BatchTx { ops }, view.commit_index())?
                    .commit_index
            };
            Ok(LabelPropertyChange {
                records: values.len() as u64,
                indexes: 0,
                commit_index,
            })
        })?
    }
}
