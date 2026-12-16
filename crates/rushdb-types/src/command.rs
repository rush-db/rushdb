use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ids::OwnerKind;
use crate::ids::TenantId;
use crate::model::{Cardinality, Nullability, TypeState};
use crate::occurrence::{EmbeddingBinding, EmbeddingSpaceInfo, OccurrenceRow};

/// Current deterministic command format; it is independent of the platform
/// wire protocol. Reset to 1 for the first release; bump it whenever a
/// command type changes.
///
/// 2 adds the store-metadata mutations ([`Mutation::RecordAbortedOutcome`],
/// [`Mutation::SweepReceipts`]): from 3.0.16 an aborted outcome and a
/// receipt sweep are commits of their own, replicated like any other. It
/// also adds [`Mutation::RebuildIndex`].
///
/// 3 adds the label schema mutations of 3.0.17: [`Mutation::RetargetIndex`]
/// (a property rename carries its indexes along) and
/// [`Mutation::DeclareRequired`] / [`Mutation::DropRequired`].
///
/// From 4 on, a batch is stamped with the oldest format that holds every
/// one of its mutations ([`CommitBatch::stamp`]), not the newest this build
/// reads: a node of an earlier release keeps reading every batch that uses
/// none of the newer mutations, so a cluster can be upgraded one node at a
/// time and a store moved back as long as it never wrote one.
/// [`COMMAND_VERSION`] stays the format of a batch of older mutations.
pub const COMMAND_VERSION: u32 = 3;

/// The newest command format this build reads and writes: 4 adds
/// [`Mutation::DefineIndexIncluding`] (a text index with included columns).
pub const NEWEST_COMMAND_VERSION: u32 = 4;

/// Oldest command format the expander still accepts: logs written before
/// [`COMMAND_VERSION`] replay unchanged.
pub const OLDEST_COMMAND_VERSION: u32 = 1;

/// Whether the expander accepts a batch written in command format `version`.
#[must_use]
pub fn command_version_supported(version: u32) -> bool {
    (OLDEST_COMMAND_VERSION..=NEWEST_COMMAND_VERSION).contains(&version)
}

/// Deterministic mutation set applied atomically by the replicated state
/// machine. Contains allocated IDs and encoded values; apply never reads a
/// clock, RNG, network or parser (plan documents 05/07).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitBatch {
    /// Command format version used to interpret the batch.
    pub command_version: u32,
    /// Tenant whose keyspace the batch mutates.
    pub tenant: TenantId,
    /// Client-visible transaction identifier.
    pub transaction_id: String,
    /// Caller-chosen idempotency key; replays discover the stored outcome.
    pub commit_key: Uuid,
    /// Commit index the batch is expected to be applied at.
    pub start_index: u64,
    /// Isolation level under which the batch was planned.
    pub isolation: IsolationMode,
    /// Conditions that must hold before any mutation is applied.
    pub preconditions: Vec<Precondition>,
    /// Ordered mutations applied atomically.
    pub mutations: Vec<Mutation>,
}

/// Isolation level used when planning a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IsolationMode {
    /// Observe reads committed before the batch was planned.
    ReadCommitted,
    /// Read a consistent snapshot taken at planning time.
    Snapshot,
    /// Fully serializable execution.
    Serializable,
}

/// A single key condition guarding a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Precondition {
    /// Key the condition inspects.
    pub key: Vec<u8>,
    /// Condition evaluated against the key.
    pub kind: PreconditionKind,
}

/// The two supported precondition checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreconditionKind {
    /// The key must exist.
    Exists,
    /// The key must be absent.
    Absent,
}

impl Precondition {
    /// Require `key` to exist.
    #[must_use]
    pub fn exists(key: Vec<u8>) -> Self {
        Precondition {
            key,
            kind: PreconditionKind::Exists,
        }
    }

    /// Require `key` to be absent.
    #[must_use]
    pub fn absent(key: Vec<u8>) -> Self {
        Precondition {
            key,
            kind: PreconditionKind::Absent,
        }
    }
}

/// A single deterministic mutation applied by the state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Mutation {
    /// Publish a tenant policy, using the applying CI as its generation.
    SetSecurityPolicy {
        /// Policy payload to publish.
        policy: crate::security::DataAccessPolicy,
        /// Enforcement strength for the policy.
        mode: crate::security::AuthorizationMode,
    },
    /// Create a record header with the given id, ordinal and label.
    CreateRecordHeader {
        /// Public id of the new record.
        record_id: [u8; 16],
        /// Dense ordinal assigned to the record.
        ordinal: u64,
        /// Primary label of the record.
        label: String,
    },
    /// Delete a record header by id, ordinal and label.
    DeleteRecordHeader {
        /// Dense ordinal of the record.
        ordinal: u64,
        /// Public id of the record.
        record_id: [u8; 16],
        /// Primary label of the record.
        label: String,
    },
    /// Move a record between its single primary-label membership sets while
    /// preserving its stable public id, ordinal, fields, and relationships.
    RetypeRecordHeader {
        /// Public id of the record.
        record_id: [u8; 16],
        /// Dense ordinal of the record.
        ordinal: u64,
        /// Label the record is leaving.
        from_label: String,
        /// Label the record is moving to.
        to_label: String,
    },
    /// Create a relationship header between two records.
    CreateRelationshipHeader {
        /// Public id of the new relationship.
        relationship_id: [u8; 16],
        /// Dense ordinal assigned to the relationship.
        ordinal: u64,
        /// Relationship type.
        rel_type: String,
        /// Ordinal of the source record.
        source_ord: u64,
        /// Ordinal of the target record.
        target_ord: u64,
        /// Public id of the source record.
        source_id: [u8; 16],
        /// Public id of the target record.
        target_id: [u8; 16],
    },
    /// Delete a relationship header by id, ordinal and type.
    DeleteRelationshipHeader {
        /// Public id of the relationship.
        relationship_id: [u8; 16],
        /// Dense ordinal of the relationship.
        ordinal: u64,
        /// Relationship type.
        rel_type: String,
        /// Ordinal of the source record.
        source_ord: u64,
        /// Ordinal of the target record.
        target_ord: u64,
    },
    /// Create a property family if it does not already exist.
    EnsureFamily {
        /// Dense id of the family.
        family_id: u64,
        /// Namespace of the property.
        namespace: String,
        /// Whether the family is owned by records or relationships.
        owner_scope: OwnerKind,
        /// Normalized name used for lookup.
        normalized_name: String,
        /// Human-readable display name.
        display_name: String,
    },
    /// Create a property definition within a family.
    EnsureDefinition {
        /// Dense id of the property.
        property_id: u64,
        /// Family the property belongs to.
        family_id: u64,
        /// Current type resolution state.
        type_state: TypeState,
        /// Allowed value cardinality.
        cardinality: Cardinality,
        /// Nullability constraint.
        nullability: Nullability,
    },
    /// Atomically remove a property family: every occurrence of the family
    /// (records and relationships), the family row/signature, and all property
    /// definitions. Used by the protocol `deleteProperty` operation.
    DeleteFamily {
        /// Dense id of the family.
        family_id: u64,
        /// Namespace of the property.
        namespace: String,
        /// Whether the family is owned by records or relationships.
        owner_scope: OwnerKind,
        /// Normalized name used for lookup.
        normalized_name: String,
        /// Human-readable display name.
        display_name: String,
    },
    /// Insert or update one property occurrence.
    PutOccurrence {
        /// Occurrence row to persist.
        row: OccurrenceRow,
        /// Canonical encoded payload, or `None` for payload-free states.
        canonical_value_bytes: Option<Vec<u8>>,
    },
    /// Delete one property occurrence.
    DeleteOccurrence {
        /// Occurrence row to remove.
        row: OccurrenceRow,
    },
    /// Create or update an embedding space.
    EnsureEmbeddingSpace {
        /// Alias the space is reachable under.
        alias: String,
        /// Space definition to ensure.
        info: EmbeddingSpaceInfo,
        /// Whether this creates a new space.
        new: bool,
    },
    /// Insert or update an embedding binding.
    UpsertEmbeddingBinding {
        /// Binding to persist.
        binding: EmbeddingBinding,
        /// Vector payload to store, if any.
        vector: Option<Vec<f32>>,
        /// When set, statuses are recomputed against this expected live hash.
        expect_live_hash: bool,
    },
    /// v3: resolve and remove canonical binary vector keys at apply time.
    /// The alias must still identify this space; counters and the immutable
    /// space definition remain so a recreated alias receives a fresh space ID.
    ClearEmbeddingSpace {
        /// Alias of the space to clear.
        alias: String,
        /// Dense id of the space.
        space_id: u64,
    },
    /// Replicated meta bookkeeping (projection watermarks and similar);
    /// value semantics are opaque to the state machine.
    SetMetaValue {
        /// Logical meta key.
        key: String,
        /// New integer value.
        value: u64,
    },
    /// Replicated opaque blob (policies, configuration); replayed verbatim
    /// by the deterministic state machine like any other mutation.
    SetMetaBlob {
        /// Logical meta key.
        key: String,
        /// New blob value.
        value: Vec<u8>,
    },
    /// Deterministic deletion of a replicated meta blob (index registry rows).
    DeleteMetaBlob {
        /// Logical meta key.
        key: String,
    },
    /// Delete one tenant-scoped raw key during an explicit maintenance repair.
    /// The maintenance caller must validate the key belongs to its tenant.
    DeleteRawKey {
        /// Canonical tenant-scoped key to remove.
        key: Vec<u8>,
    },
    /// Record that one label's derived rows disagree with its base rows
    /// (SELF-HEAL): its suspect marker survives restarts and replicates.
    MarkSuspect {
        /// The record label found disagreeing.
        label: String,
    },
    /// Re-derive one label's record rows from its base rows (SELF-HEAL):
    /// every node that applies the commit recomputes them through the same
    /// deriver, so a repair converges everywhere it is replayed.
    RederiveLabel {
        /// The record label whose derived rows are recomputed.
        label: String,
    },
    /// Put one tenant-scoped raw key during an explicit maintenance fixture
    /// or rebuild operation.
    PutRawKey {
        /// Canonical tenant-scoped key to write.
        key: Vec<u8>,
        /// Value bytes to store.
        value: Vec<u8>,
    },
    /// One bounded, resumable purge step: delete up to `max_keys` of the
    /// smallest remaining purgeable keys (tenant keyspace excluding the
    /// security subrange, then vector/ANN metadata), without retaining MVCC
    /// history for erased keys. The driver loops commits until nothing
    /// remains; expansion is a pure function of (state, batch), so replay
    /// reproduces the same sequence.
    PurgeTenantChunk {
        /// Maximum number of keys this step may delete.
        max_keys: u64,
    },
    /// Register a tenant scope in the directory: assign the next
    /// ordinal unless the scope already has an active one. Expansion reads
    /// and bumps the directory sequence, so replay reproduces the ordinal.
    RegisterTenant {
        /// SHA-256 digest of the scope value (the scope string is never
        /// stored).
        scope: crate::ids::TenantScope,
    },
    /// Retire the batch tenant's ordinal after its keyspace is purged: both
    /// directory rows move to `Purged`, and the ordinal is never reassigned.
    RetireTenant,
    /// Reclaim embedding vector slots whose superseding binding version is at
    /// or below `through_ci` (the GC watermark). A re-binding allocates a fresh
    /// slot and records the old one in the reclamation index; the old slot's
    /// bytes stay readable by pinned views until the history floor passes it.
    /// Expansion deletes a bounded batch of the oldest reclaimable slots plus
    /// their reclamation rows; the driver loops commits until none remain.
    ReclaimEmbeddingSlots {
        /// Highest superseding commit index safe to reclaim (inclusive).
        through_ci: u64,
    },
    /// Declare an index: allocate the next id and store the
    /// definition as `Building { cursor: 0 }`. From this commit on, the
    /// deriver maintains entries of covered records.
    DefineIndex {
        /// Tenant-unique name.
        name: String,
        /// Record label.
        label: String,
        /// Property name (normalized at expansion).
        property: String,
        /// Index kind.
        kind: crate::index::IndexKind,
    },
    /// Advance a building index's cursor to `through` (the deriver backfills
    /// the records it newly covers from their current values), or mark it
    /// `Ready` when `through` is `None`.
    IndexBackfill {
        /// Index id.
        id: u32,
        /// New cursor, or `None` for `Ready`.
        through: Option<u64>,
    },
    /// Start dropping an index by name: `Dropping { cursor: 0 }`.
    DropIndex {
        /// Index name.
        name: String,
    },
    /// Advance a dropping index's cursor to `through` (the deriver removes
    /// the entries it no longer covers), or remove the definition when
    /// `through` is `None`.
    IndexDrop {
        /// Index id.
        id: u32,
        /// New cursor, or `None` to remove the definition.
        through: Option<u64>,
    },
    /// An index applier (text or structural) processed `owners` of index
    /// `index` as of commit `upto`: remove each owner's pending row
    /// unless a later commit re-marked it.
    IndexApplied {
        /// Index id.
        index: u32,
        /// Snapshot the applier read.
        upto: u64,
        /// Owners whose current text was applied.
        owners: Vec<u64>,
    },
    /// [`Mutation::SetSecurityPolicy`] with a small-count threshold.
    /// Appended last so earlier logs keep their variant indexes; written only
    /// when the threshold is set, so a log without one stays readable by
    /// binaries that predate it.
    SetSecurityPolicyThreshold {
        /// Policy payload to publish.
        policy: crate::security::DataAccessPolicy,
        /// Enforcement strength for the policy.
        mode: crate::security::AuthorizationMode,
        /// Smallest group a catalog read may report.
        min_count: u64,
    },
    /// Store metadata (command format 2): the terminal aborted outcome of
    /// `commit_key`, so a retry under that key reports `aborted`. Written
    /// by the store itself, in a batch of store metadata only.
    RecordAbortedOutcome {
        /// The aborted commit's idempotency key.
        commit_key: Uuid,
        /// When the abort was recorded (unix ms, the leader's receipt clock).
        created_ms: u64,
    },
    /// Store metadata (command format 2): remove up to `max_keys` receipts
    /// of physical shard `shard` created before `cutoff_ms`, oldest first,
    /// with their expiry index rows; the commit belongs to that shard. Each
    /// node removes the receipts it holds, so the op-sets of nodes whose
    /// receipt clocks differ may differ too. Written by the store itself, in
    /// a batch of store metadata only.
    SweepReceipts {
        /// Receipts created strictly before this time (unix ms) go.
        cutoff_ms: u64,
        /// Largest number of expiry index rows removed by this commit.
        max_keys: u64,
        /// The physical shard whose receipts go (0 with one shard).
        shard: u32,
    },
    /// (Command format 2.) Build index `id` again from its first record:
    /// the documents it keeps outside the store (a text index's files) are
    /// gone, as after a restore from a base that did not carry them.
    RebuildIndex {
        /// Index id.
        id: u32,
    },
    /// (Command format 3.) Point index `id` at another property of its
    /// label, keeping its state. Only a rename of the property writes it, in
    /// the commit that moves every value of the label to the new name, so
    /// the index's entries (keyed by value and record) stay exactly right.
    RetargetIndex {
        /// Index id.
        id: u32,
        /// The new normalized property name.
        property: String,
    },
    /// (Command format 3.) Require `property` on every record of `label`:
    /// a commit that leaves such a record without a non-null value is
    /// refused. `default` (a JSON document value, as text) is what a record
    /// created without the property is given.
    DeclareRequired {
        /// Record label.
        label: String,
        /// Normalized property name.
        property: String,
        /// The default value as JSON text, if any.
        default: Option<String>,
    },
    /// (Command format 3.) Remove the rule [`Mutation::DeclareRequired`]
    /// wrote.
    DropRequired {
        /// Record label.
        label: String,
        /// Normalized property name.
        property: String,
    },
    /// (Command format 4.) [`Mutation::DefineIndex`] of a text index that
    /// keeps `include` next to its documents. A text index without included
    /// columns is still declared with [`Mutation::DefineIndex`].
    DefineIndexIncluding {
        /// Tenant-unique name.
        name: String,
        /// Record label.
        label: String,
        /// Property name (normalized at expansion).
        property: String,
        /// Index kind (a text index).
        kind: crate::index::IndexKind,
        /// The included columns, each with its type.
        include: Vec<crate::index::IncludedColumn>,
    },
}

impl Mutation {
    /// Whether the store, not the expander, writes this mutation's rows.
    #[must_use]
    pub fn is_store_metadata(&self) -> bool {
        matches!(
            self,
            Self::RecordAbortedOutcome { .. } | Self::SweepReceipts { .. }
        )
    }
}

impl Mutation {
    /// The oldest command format that holds this mutation.
    #[must_use]
    pub fn command_version(&self) -> u32 {
        match self {
            Self::DefineIndexIncluding { .. } => 4,
            _ => COMMAND_VERSION,
        }
    }
}

impl CommitBatch {
    /// Stamp the batch with the oldest command format that holds every one
    /// of its mutations (never older than the format it already carries).
    pub fn stamp(&mut self) {
        let needed = self
            .mutations
            .iter()
            .map(Mutation::command_version)
            .max()
            .unwrap_or(COMMAND_VERSION);
        self.command_version = self.command_version.max(needed);
    }

    /// Whether this is a batch of store metadata: at least one mutation,
    /// and every one of them [`Mutation::is_store_metadata`].
    #[must_use]
    pub fn is_store_metadata(&self) -> bool {
        !self.mutations.is_empty() && self.mutations.iter().all(Mutation::is_store_metadata)
    }
}
