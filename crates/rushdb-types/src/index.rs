//! Declared secondary indexes: the client chooses what is fast.
//!
//! An index belongs to one record label and one property (by normalized
//! family name, so it covers every typed definition of that property). Its
//! entries are derived rows maintained by the apply-time deriver; the state
//! decides which records they cover, so entries always equal a from-scratch
//! derivation of the base rows, including while a build or drop is running.

use serde::{Deserialize, Serialize};

/// One declared index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexDef {
    /// Tenant-local index id (allocated at definition, never reused).
    pub id: u32,
    /// Tenant-unique name.
    pub name: String,
    /// Record label the index covers.
    pub label: String,
    /// Normalized property (family) name.
    pub property: String,
    /// Index kind.
    pub kind: IndexKind,
    /// Build/drop state.
    pub state: IndexState,
    /// A text index's included columns: values of the label's records it
    /// keeps next to each document, so a search can filter, count, group
    /// and order by them without reading the records. Empty for every
    /// other index, and for a text index declared without them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<IncludedColumn>,
}

/// A column a text index keeps next to its documents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncludedColumn {
    /// Normalized property name.
    pub property: String,
    /// The one type the label's records hold it as, fixed when the index
    /// is declared: values of another type are not kept.
    #[serde(rename = "type")]
    pub ty: crate::model::LogicalType,
}

/// Types a text index can include a column of.
pub const INCLUDABLE_TYPES: [crate::model::LogicalType; 6] = [
    crate::model::LogicalType::Utf8,
    crate::model::LogicalType::Int64,
    crate::model::LogicalType::Float64,
    crate::model::LogicalType::Boolean,
    crate::model::LogicalType::DateTime,
    crate::model::LogicalType::Date,
];

/// Most columns a text index includes.
pub const MAX_INCLUDED_COLUMNS: usize = 16;

/// What an index answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IndexKind {
    /// Ordered entries `(value, owner)`: equality, `$in`, ranges, prefix.
    Ordered,
    /// Full-text (BM25) over the property's string values — every string
    /// property of the record when the property is [`TEXT_ALL_PROPERTIES`].
    /// Maintained by the text applier from pending rows.
    Text {
        /// When a search sees a write.
        consistency: TextConsistency,
    },
    /// Structural embeddings: one vector per record of the label, derived
    /// from the graph around it (`FastRP` over every relationship, ignoring
    /// direction), bound into the vector space named after the index.
    /// Maintained by the structural applier from pending rows: a
    /// relationship or record change marks the records within two hops.
    /// Its property is [`TEXT_ALL_PROPERTIES`]: it reads topology, not a
    /// property.
    Structural {
        /// Vector dimensions.
        dimensions: u32,
    },
    /// An ordered index whose values are unique under the label (#148):
    /// a write of a value another record of the label holds is refused
    /// with a conflict. Last, so encodings of the other kinds are unchanged.
    Unique,
}

impl IndexKind {
    /// Whether the index keeps ordered `(value, owner)` entries.
    #[must_use]
    pub fn ordered(self) -> bool {
        matches!(self, Self::Ordered | Self::Unique)
    }

    /// Whether an applier outside the store maintains the index from pending
    /// rows (text and structural), rather than apply-time entries.
    #[must_use]
    pub fn applied(self) -> bool {
        matches!(self, Self::Text { .. } | Self::Structural { .. })
    }
}

/// Property name of a text index covering every string property (and of a
/// structural index, which covers no single property).
pub const TEXT_ALL_PROPERTIES: &str = "*";

/// When a text search sees committed writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TextConsistency {
    /// A search first applies every pending change up to its snapshot
    /// (read-your-writes).
    Immediate,
    /// A search reads what the background applier has applied and reports
    /// the backlog.
    Eventual,
}

/// Lifecycle of an index. Records covered by the entries:
/// `Building{cursor}` covers ordinals `< cursor`, `Ready` covers all, and
/// `Dropping{cursor}` covers ordinals `≥ cursor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum IndexState {
    /// Backfill has covered records below `cursor`.
    Building {
        /// First record ordinal not yet backfilled.
        cursor: u64,
    },
    /// Every record is covered; the planner may use the index.
    Ready,
    /// Entries of records below `cursor` have been removed.
    Dropping {
        /// First record ordinal whose entries remain.
        cursor: u64,
        /// Why the engine dropped it; `None` for a drop asked for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<DropReason>,
    },
}

/// Why the engine dropped an index nobody asked to drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DropReason {
    /// A unique index's build found two records of the label holding one
    /// value.
    RepeatedValue,
}

impl DropReason {
    /// Wire label (`repeatedValue`).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::RepeatedValue => "repeatedValue",
        }
    }
}

impl IndexState {
    /// Half-open ordinal interval `[start, end)` of covered records.
    #[must_use]
    pub fn covered(self) -> (u64, u64) {
        match self {
            Self::Building { cursor } => (0, cursor),
            Self::Ready => (0, u64::MAX),
            Self::Dropping { cursor, .. } => (cursor, u64::MAX),
        }
    }

    /// Whether record ordinal `ord` is covered.
    #[must_use]
    pub fn covers(self, ord: u64) -> bool {
        let (start, end) = self.covered();
        start <= ord && ord < end
    }

    /// Wire label (`building`, `ready`, `dropping`).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Building { .. } => "building",
            Self::Ready => "ready",
            Self::Dropping { .. } => "dropping",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_follows_the_cursor() {
        assert!(!IndexState::Building { cursor: 0 }.covers(0));
        let building = IndexState::Building { cursor: 5 };
        assert!(building.covers(0) && building.covers(4) && !building.covers(5));
        assert!(IndexState::Ready.covers(u64::MAX - 1));
        let dropping = IndexState::Dropping {
            cursor: 5,
            reason: None,
        };
        assert!(!dropping.covers(4) && dropping.covers(5));
    }

    #[test]
    fn a_drop_reason_is_optional_on_the_wire() {
        let asked: IndexState = serde_json::from_str(r#"{"state":"dropping","cursor":3}"#).unwrap();
        assert_eq!(
            asked,
            IndexState::Dropping {
                cursor: 3,
                reason: None
            }
        );
        assert_eq!(
            serde_json::to_string(&asked).unwrap(),
            r#"{"state":"dropping","cursor":3}"#
        );
        let dropped = IndexState::Dropping {
            cursor: 0,
            reason: Some(DropReason::RepeatedValue),
        };
        let text = serde_json::to_string(&dropped).unwrap();
        assert_eq!(
            text,
            r#"{"state":"dropping","cursor":0,"reason":"repeatedValue"}"#
        );
        assert_eq!(serde_json::from_str::<IndexState>(&text).unwrap(), dropped);
    }
}
