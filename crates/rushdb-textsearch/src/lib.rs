//! Full-text indexes for `RushDB`.
//!
//! A text index is a declared index (`IndexKind::Text`) on one record label
//! and one property — or every string property (`*`). Its tantivy index is
//! persistent, one directory per index under `data_dir/text/<tenant>/<id>/`
//! (in RAM for in-memory stores), and maintained incrementally:
//!
//! - every commit that touches a covered record leaves a `TEXT_PENDING`
//!   row (written by the expander, see `rushdb_lmpg::index`);
//! - [`TextIndexes::apply`] reads pending rows at a snapshot, re-reads each
//!   record's current text, updates tantivy (delete the owner's document,
//!   add the current one), commits tantivy, then commits `IndexApplied`, which
//!   removes exactly the rows it consumed (a change after the snapshot stays
//!   pending). Re-applying after a crash between the two commits is
//!   idempotent;
//! - an `eventual` index is searched as applied and reports its backlog; an
//!   `immediate` index applies its pending rows before searching
//!   (read-your-writes).
//!
//! Nothing here pins the WAL, and a tenant without changes never commits.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

mod scan;
mod syntax;

pub use scan::{ColumnFilter, ColumnValue, GroupKey, ScanAnswer, ScanResult, TextScan, MAX_GROUPS};

use rushdb_lmpg::index::{self, pending};
use rushdb_storage::ReadView;
use rushdb_types::ids::TenantId;
use rushdb_types::index::{
    IncludedColumn, IndexDef, IndexKind, IndexState, TextConsistency, TEXT_ALL_PROPERTIES,
};

/// Owners applied per [`TextIndexes::apply`] step.
pub const APPLY_BATCH: usize = 512;

/// Pending rows an `immediate` search applies before giving up (bounds a
/// search behind a write storm; the response then reports the backlog).
const IMMEDIATE_APPLY_LIMIT: usize = 64 * APPLY_BATCH;

/// A backlog of at least this many owners (an index built over loaded
/// records, a bulk load) is applied in bulk: [`BULK_BATCH`] owners per
/// commit through one long-lived writer ([`Bulk`]).
const BULK_FROM: usize = 20_000;

/// Owners per commit in bulk.
const BULK_BATCH: usize = 20_000;

/// Indexing heap of the bulk writer, charged to the managed budget while it
/// lives.
const BULK_WRITER_HEAP: usize = 128 << 20;

/// Indexing heap of a writer applying one small batch.
const WRITER_HEAP: usize = 15_000_000;

/// Open tantivy indexes kept per process over a persistent store (an
/// in-memory store keeps every index open: it holds the index's only copy).
const MAX_OPEN_INDEXES: usize = 256;

/// How a query string is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TextSyntax {
    /// Plain words: every character is text, and the query's terms are the
    /// tokens the index's own analysis produces. The default of `query.text`
    /// and the hybrid text leg, because callers send colons, apostrophes
    /// and the words `and`/`or`/`not`.
    #[default]
    Terms,
    /// The operator syntax: `+`, `-`, quotes, parentheses, upper-case
    /// `AND`/`OR`/`NOT`, and the term patterns `conn*`, `*tion`,
    /// `connection~1` and `/c.che/` (see the `syntax` module). A query that
    /// does not parse, or uses a form the index cannot answer, is refused as
    /// [`TextSearchError::InvalidQuery`].
    Query,
}

/// Lexical search options.
#[derive(Debug, Clone, Copy, Default)]
pub struct LexicalOptions {
    /// Every query term must match (AND); otherwise any term may (OR).
    pub all_terms: bool,
    /// Match the whole query as a phrase (term adjacency).
    pub phrase: bool,
    /// How the query string is read.
    pub syntax: TextSyntax,
}

/// Why a text search could not run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TextSearchError {
    /// No index of that name.
    #[error("unknown text index `{0}`")]
    UnknownIndex(String),
    /// The name belongs to an index of another kind.
    #[error("`{0}` is not a text index")]
    NotATextIndex(String),
    /// The index exists but is not `ready` yet; the search can be retried.
    #[error("text index `{index}` is {state}")]
    NotReady {
        /// The index name.
        index: String,
        /// Its current state.
        state: String,
    },
    /// The query string does not parse under [`TextSyntax::Query`], or
    /// names a field other than the indexed text.
    #[error("text query cannot be parsed: {0}")]
    InvalidQuery(String),
    /// A storage or index fault; the detail is for the log.
    #[error("{0}")]
    Internal(String),
}

impl From<String> for TextSearchError {
    fn from(message: String) -> Self {
        Self::Internal(message)
    }
}

/// One BM25-ranked owner with its raw score.
#[derive(Debug, Clone)]
pub struct ScoredDoc {
    /// Record ordinal within the tenant.
    pub owner_ord: u64,
    /// Raw BM25 score; only comparable within one result set.
    pub score: f64,
}

/// One text search.
#[derive(Debug, Clone, Copy)]
pub struct TextQuery<'a> {
    /// Text index name.
    pub index: &'a str,
    /// Query string.
    pub query: &'a str,
    /// Matching options.
    pub opts: LexicalOptions,
    /// Hits to return; [`ALL_HITS`] returns every match.
    pub top_k: usize,
    /// Also count every match ([`TextHits::matches`]); otherwise a search
    /// only collects the best `top_k`.
    pub count: bool,
}

/// [`TextQuery::top_k`] that returns every match.
pub const ALL_HITS: usize = usize::MAX;

/// A search result and how far the index trails the searched snapshot.
#[derive(Debug, Clone)]
pub struct TextHits {
    /// Ranked owners.
    pub hits: Vec<ScoredDoc>,
    /// Owners matching the query (within the candidates, when given), of
    /// which `hits` are the best `top_k`; counted when the query asked
    /// ([`TextQuery::count`]) or when a large `top_k` (every hit, say) is
    /// sized by them.
    pub matches: Option<u64>,
    /// Changes not yet applied when the search ran (always 0 for an
    /// `immediate` index unless a write storm exceeded its apply bound).
    pub pending: u64,
}

struct OpenIndex {
    index: tantivy::Index,
    reader: tantivy::IndexReader,
    owner_field: tantivy::schema::Field,
    text_field: tantivy::schema::Field,
    /// The definition's included columns, each with its fast field.
    columns: Vec<(IncludedColumn, tantivy::schema::Field)>,
    /// The newest store commit an applied document was read at (the
    /// tantivy commit payload); [`UNKNOWN_APPLIED`] when the files do not
    /// say. Raised before the reader reloads, so a searcher that holds a
    /// document never sees an older value.
    applied_through: std::sync::atomic::AtomicU64,
    /// One applier at a time per index (tantivy allows one writer), and the
    /// bulk writer while a large backlog applies: every write to the index
    /// goes through it until [`Bulk::finish`].
    apply: Mutex<Option<Bulk>>,
}

/// The writer of a large backlog, kept between its batches: each batch
/// commits without waiting for the merges it starts, and the merges are
/// waited for once, when the backlog is applied. A writer per 512 owners,
/// committed and settled each time, spent nine tenths of a bulk build in
/// tantivy commits and merge waits.
struct Bulk {
    writer: tantivy::IndexWriter,
    /// [`BULK_WRITER_HEAP`] of the managed budget.
    _memory: rushdb_storage::resources::ByteReservation,
    _permit: BulkPermit,
}

/// The process's one bulk writer at a time, released on drop.
struct BulkPermit(Arc<std::sync::atomic::AtomicBool>);

impl BulkPermit {
    fn take(running: &Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(running)))
    }
}

impl Drop for BulkPermit {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl Bulk {
    /// Wait for the merges the bulk commits started, so the index keeps a
    /// logarithmic number of segments, then make them searchable.
    fn finish(self, opened: &OpenIndex) -> Result<(), String> {
        self.writer.wait_merging_threads().map_err(err)?;
        opened.reader.reload().map_err(err)
    }
}

/// The process's text indexes over one store.
pub struct TextIndexes {
    store: Arc<rushdb_storage::Store>,
    open: Mutex<HashMap<(TenantId, u32), Arc<OpenIndex>>>,
    /// Indexes whose files [`Self::remove`] deleted in this process. An
    /// applier that read the catalog before the drop must not open one
    /// again: opening creates its directory. Ids are reused only after a
    /// purge, which forgets the tenant's entries ([`Self::remove_tenant`]).
    /// Locked inside `open`.
    dropped: Mutex<HashSet<(TenantId, u32)>>,
    /// Held shared by everything that writes or removes index files, and
    /// exclusively by [`Self::paused`]: a base backup copies the files with
    /// no applier between its tantivy commit and its `IndexApplied`.
    gate: std::sync::RwLock<()>,
    /// Whether a [`Bulk`] writer is open (one per process).
    bulk: Arc<std::sync::atomic::AtomicBool>,
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl TextIndexes {
    /// Text indexes over `store`.
    #[must_use]
    pub fn new(store: Arc<rushdb_storage::Store>) -> Self {
        Self {
            store,
            open: Mutex::new(HashMap::new()),
            dropped: Mutex::new(HashSet::new()),
            gate: std::sync::RwLock::new(()),
            bulk: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Run `f` with every text index's files at rest: no apply, merge or
    /// removal runs until it returns. Each apply commits tantivy and then its
    /// `IndexApplied` while holding the gate, so the files match the store
    /// at any commit taken inside `f`.
    /// A bulk writer still open finishes first: its merges write files.
    ///
    /// # Errors
    /// Returns an error if a bulk writer's merges fail, or `f`'s error.
    pub fn paused<R>(&self, f: impl FnOnce() -> Result<R, String>) -> Result<R, String> {
        let _gate = self
            .gate
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.finish_bulks()?;
        f()
    }

    /// Finish the bulk writer, if one is open: wait for its merges and
    /// release its heap and the process's bulk permit. A node that stops
    /// applying (a leader become a follower) calls it, or the writer would
    /// hold both until the next pause.
    ///
    /// # Errors
    /// Returns an error if its merges or the reader reload fail.
    pub fn finish_bulks(&self) -> Result<(), String> {
        if !self.bulk.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let open: Vec<Arc<OpenIndex>> = self
            .open
            .lock()
            .map_err(|_| "text index cache poisoned")?
            .values()
            .cloned()
            .collect();
        for opened in open {
            let bulk = opened
                .apply
                .lock()
                .map_err(|_| "text applier poisoned")?
                .take();
            if let Some(bulk) = bulk {
                bulk.finish(&opened)?;
            }
        }
        Ok(())
    }

    /// Whether the files of text index `id` are gone (a restore from a base
    /// that did not carry them, or a deleted directory): its documents must
    /// be rebuilt. Always `false` for an in-memory store, and for an index
    /// this process holds open: opening one creates its directory before its
    /// files, under the same lock.
    #[must_use]
    pub fn lost(&self, tenant: TenantId, id: u32) -> bool {
        let Ok(open) = self.open.lock() else {
            return false;
        };
        !open.contains_key(&(tenant, id))
            && self
                .dir(tenant, id)
                .is_some_and(|dir| !dir.join("meta.json").exists())
    }

    /// Create an empty text index `id` (its files included), so that
    /// [`Self::lost`] holds no more once the index rebuilds.
    ///
    /// # Errors
    /// Returns an error if the index cannot be created.
    pub fn create_empty(&self, tenant: TenantId, def: &IndexDef) -> Result<(), String> {
        let id = def.id;
        let _gate = self.gate.read().map_err(|_| "text index gate poisoned")?;
        let opened = self
            .open
            .lock()
            .map_err(|_| "text index cache poisoned")?
            .remove(&(tenant, id));
        // No bulk writer outlives the files it writes.
        let _single = match &opened {
            Some(opened) => {
                let mut single = opened.apply.lock().map_err(|_| "text applier poisoned")?;
                single.take();
                Some(single)
            }
            None => None,
        };
        if let Some(dir) = self.dir(tenant, id) {
            // Leftover files without a `meta.json` are no index.
            if dir.exists() {
                std::fs::remove_dir_all(&dir).map_err(err)?;
            }
        }
        self.open
            .lock()
            .map_err(|_| "text index cache poisoned")?
            .remove(&(tenant, id));
        self.open_index(tenant, def).map(drop)
    }

    /// Directory of one text index, for persistent stores.
    fn dir(&self, tenant: TenantId, id: u32) -> Option<std::path::PathBuf> {
        self.store.data_dir().map(|data| {
            data.join("text")
                .join(rushdb_types::keys::tenant_hex(tenant))
                .join(id.to_string())
        })
    }

    fn open_index(&self, tenant: TenantId, def: &IndexDef) -> Result<Arc<OpenIndex>, String> {
        self.open_live(tenant, def)?
            .ok_or_else(|| format!("text index {} was dropped", def.id))
    }

    /// Open text index `def`, or `None` once [`Self::remove`] has deleted
    /// it. Its schema follows from the definition: the owner and the text,
    /// then a fast field per included column.
    fn open_live(
        &self,
        tenant: TenantId,
        def: &IndexDef,
    ) -> Result<Option<Arc<OpenIndex>>, String> {
        let id = def.id;
        let mut open = self.open.lock().map_err(|_| "text index cache poisoned")?;
        if let Some(found) = open.get(&(tenant, id)) {
            return Ok(Some(Arc::clone(found)));
        }
        if self
            .dropped
            .lock()
            .map_err(|_| "text index cache poisoned")?
            .contains(&(tenant, id))
        {
            return Ok(None);
        }
        let (schema, owner_field, text_field, columns) = schema_of(def);
        let index = match self.dir(tenant, id) {
            Some(dir) => {
                std::fs::create_dir_all(&dir).map_err(err)?;
                #[cfg(test)]
                tests::DIR_CREATED.with(|hook| hook.borrow().as_ref().map(|hook| hook()));
                let directory = tantivy::directory::MmapDirectory::open(&dir).map_err(err)?;
                tantivy::Index::open_or_create(directory, schema).map_err(err)?
            }
            None => tantivy::Index::create_in_ram(schema),
        };
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .map_err(err)?;
        let applied_through = applied_through(&index)?;
        let opened = Arc::new(OpenIndex {
            index,
            reader,
            owner_field,
            text_field,
            columns,
            applied_through: std::sync::atomic::AtomicU64::new(applied_through),
            apply: Mutex::new(None),
        });
        // Idle on-disk indexes reopen from their files; an in-memory index
        // is its only copy, so only a persistent store evicts.
        if open.len() >= MAX_OPEN_INDEXES && self.store.data_dir().is_some() {
            open.retain(|_, index| Arc::strong_count(index) > 1);
        }
        open.insert((tenant, id), Arc::clone(&opened));
        Ok(Some(opened))
    }

    /// Searchable segments of text index `id` (each search visits every
    /// one).
    ///
    /// # Errors
    /// Returns an error if the index cannot be opened or its segments read.
    pub fn segments(&self, tenant: TenantId, def: &IndexDef) -> Result<usize, String> {
        Ok(self
            .open_index(tenant, def)?
            .index
            .searchable_segment_ids()
            .map_err(err)?
            .len())
    }

    /// Text indexes open in this process (bounded by the open-index cache).
    #[must_use]
    pub fn open_indexes(&self) -> usize {
        self.open.lock().map_or(0, |open| open.len())
    }

    /// Forget and delete the files of a text index whose definition is gone.
    /// An apply already writing them finishes first, and none opens the
    /// index again.
    ///
    /// # Errors
    /// Returns an error if the directory cannot be removed.
    pub fn remove(&self, tenant: TenantId, id: u32) -> Result<(), String> {
        let _gate = self.gate.read().map_err(|_| "text index gate poisoned")?;
        let opened = {
            let mut open = self.open.lock().map_err(|_| "text index cache poisoned")?;
            self.dropped
                .lock()
                .map_err(|_| "text index cache poisoned")?
                .insert((tenant, id));
            open.remove(&(tenant, id))
        };
        // An applier that opened the index before the drop holds its apply
        // lock while it writes; one that locks after this sees no
        // definition at its snapshot and writes nothing.
        let mut single = opened
            .as_ref()
            .map(|opened| opened.apply.lock())
            .transpose()
            .map_err(|_| "text applier poisoned")?;
        // A bulk writer's files go with the directory; its merges need not
        // finish.
        if let Some(single) = single.as_mut() {
            single.take();
        }
        match self.dir(tenant, id) {
            Some(dir) if dir.exists() => std::fs::remove_dir_all(dir).map_err(err),
            _ => Ok(()),
        }
    }

    /// Forget and delete every text index of a purged tenant, dropped ones
    /// included: a purge starts the tenant's index ids over, so an index
    /// declared after it may take the id of one dropped before it.
    ///
    /// # Errors
    /// Returns an error if the tenant's directory cannot be removed.
    pub fn remove_tenant(&self, tenant: TenantId) -> Result<(), String> {
        let _gate = self.gate.read().map_err(|_| "text index gate poisoned")?;
        {
            let mut open = self.open.lock().map_err(|_| "text index cache poisoned")?;
            open.retain(|(owner, _), _| *owner != tenant);
            self.dropped
                .lock()
                .map_err(|_| "text index cache poisoned")?
                .retain(|(owner, _)| *owner != tenant);
        }
        match self.store.data_dir() {
            Some(data) => {
                let dir = data
                    .join("text")
                    .join(rushdb_types::keys::tenant_hex(tenant));
                if dir.exists() {
                    std::fs::remove_dir_all(dir).map_err(err)?;
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Apply up to `max_owners` pending changes of text index `def`: index
    /// each owner's current text, commit tantivy, then commit `IndexApplied`.
    /// Returns the owners applied (0 when nothing is pending).
    ///
    /// # Errors
    /// Returns an error if a read, the tantivy commit, or the store commit
    /// fails; pending rows then stay for the next attempt.
    pub fn apply(
        &self,
        lmpg: &rushdb_lmpg::Lmpg,
        index: u32,
        max_owners: usize,
    ) -> Result<usize, String> {
        self.apply_batch(lmpg, index, max_owners, false)
    }

    /// [`Self::apply`]; with `background`, as the background applier: it
    /// waits for the segment merges its commit starts. Each batch commits a
    /// segment of its own, and a writer dropped right after its commit
    /// abandons the merges, so segments piled up one per batch (11 for 5,183
    /// documents) and every search visited each. The background applier
    /// waits, so the index keeps a logarithmic number of segments (tantivy's
    /// log merge policy); an `immediate` index applying inside a search does
    /// not. A backlog of [`BULK_FROM`] owners or more the background applier
    /// takes in bulk ([`Bulk`]), [`BULK_BATCH`] owners a step, until it is
    /// applied.
    fn apply_batch(
        &self,
        lmpg: &rushdb_lmpg::Lmpg,
        index: u32,
        max_owners: usize,
        background: bool,
    ) -> Result<usize, String> {
        let tenant = lmpg.tenant;
        // Held through the tantivy commit and `IndexApplied` (see `paused`).
        let _gate = self.gate.read().map_err(|_| "text index gate poisoned")?;
        // The definition the files were created from (an index's schema
        // never changes); dropped since the caller read the catalog:
        // nothing to apply.
        let Some(declared) =
            index::by_id(&lmpg.store.read_view().map_err(err)?, tenant, index).map_err(err)?
        else {
            return Ok(0);
        };
        let Some(opened) = self.open_live(tenant, &declared)? else {
            return Ok(0);
        };
        let mut slot = opened.apply.lock().map_err(|_| "text applier poisoned")?;
        let snap = lmpg.store.read_view().map_err(err)?;
        // Coverage is judged by the definition at this snapshot
        // (`index::by_id`): a build step that commits in between marks its
        // records pending and widens the covered range in one commit, and an
        // older range would skip those records, then clear them as applied.
        let Some(def) = index::by_id(&snap, tenant, index)
            .map_err(err)?
            .filter(|current| !matches!(current.state, IndexState::Dropping { .. }))
        else {
            return Ok(0);
        };
        let def = &def;
        let read = if background { BULK_BATCH } else { max_owners };
        let mut owners = pending(&snap, tenant, def.id, read).map_err(err)?;
        if background && slot.is_none() && owners.len() >= BULK_FROM {
            *slot = self.open_bulk(&opened)?;
        }
        if slot.is_none() {
            owners.truncate(max_owners);
        }
        // The background applier finishes the bulk writer once the backlog
        // is applied; a search applying meanwhile writes through it.
        let finish = |slot: &mut Option<Bulk>| match slot.take() {
            Some(bulk) if background => bulk.finish(&opened),
            kept => {
                *slot = kept;
                Ok(())
            }
        };
        if owners.is_empty() {
            finish(&mut slot)?;
            return Ok(0);
        }
        if let Some(bulk) = slot.as_mut() {
            let written =
                Self::write_owners(&opened, def, &snap, tenant, &owners, &mut bulk.writer);
            if written.is_err() {
                // Its uncommitted documents go with it.
                slot.take();
            }
            written?;
        } else {
            let mut writer = opened.index.writer(WRITER_HEAP).map_err(err)?;
            Self::write_owners(&opened, def, &snap, tenant, &owners, &mut writer)?;
            if background {
                writer.wait_merging_threads().map_err(err)?;
            }
        }
        let applied = owners.len();
        lmpg.index_applied(def.id, snap.commit_index(), owners)
            .map_err(|e| e.to_string())?;
        if applied < BULK_BATCH {
            finish(&mut slot)?;
        }
        Ok(applied)
    }

    /// The bulk writer, if no other is open in the process and the managed
    /// budget has room for its heap; otherwise the backlog applies in small
    /// batches, as any other.
    fn open_bulk(&self, opened: &OpenIndex) -> Result<Option<Bulk>, String> {
        let Some(permit) = BulkPermit::take(&self.bulk) else {
            return Ok(None);
        };
        let Ok(memory) = self.store.resource_budget().try_reserve(BULK_WRITER_HEAP) else {
            return Ok(None);
        };
        // One indexing thread: one segment per commit.
        let writer = opened
            .index
            .writer_with_num_threads(1, BULK_WRITER_HEAP)
            .map_err(err)?;
        Ok(Some(Bulk {
            writer,
            _memory: memory,
            _permit: permit,
        }))
    }

    /// Write the current text of `owners` (at `snap`) into `opened` with
    /// `writer`, as index `def`: each owner's document is replaced, or
    /// removed when the record is gone or not covered. Commits tantivy, then
    /// reloads the reader.
    fn write_owners(
        opened: &OpenIndex,
        def: &rushdb_types::index::IndexDef,
        snap: &ReadView,
        tenant: TenantId,
        owners: &[u64],
        writer: &mut tantivy::IndexWriter,
    ) -> Result<(), String> {
        let mut session = rushdb_lmpg::reconstruct::ReconstructSession::new(snap, tenant);
        // An index on one property decodes that property alone; `*` needs
        // every string of the record.
        // Its included columns are read with it.
        let selected: Option<HashSet<String>> = (def.property != TEXT_ALL_PROPERTIES).then(|| {
            [
                def.property.clone(),
                rushdb_types::value::normalize_name(&def.property),
            ]
            .into_iter()
            .chain(def.include.iter().map(|column| column.property.clone()))
            .collect()
        });
        for &owner in owners {
            writer.delete_term(tantivy::Term::from_field_u64(opened.owner_field, owner));
            let covered = def.state.covers(owner)
                && rushdb_lmpg::reader::try_access::record_by_ord(snap, tenant, owner)
                    .map_err(err)?
                    .is_some_and(|header| header.label == def.label);
            if !covered {
                continue;
            }
            let record = match &selected {
                Some(selected) => session.reconstruct_record_selected(owner, selected),
                None => session.reconstruct_record(owner),
            }
            .map_err(err)?;
            let Some(record) = record else {
                continue;
            };
            let text = record_text(&record, &def.property);
            if !text.is_empty() {
                let mut document = tantivy::doc!(
                    opened.owner_field => owner,
                    opened.text_field => text
                );
                for (column, field) in &opened.columns {
                    included_value(&mut document, *field, column, &record);
                }
                writer.add_document(document).map_err(err)?;
            }
        }
        // The commit says which store commit its documents were read at.
        let mut prepared = writer.prepare_commit().map_err(err)?;
        prepared.set_payload(&snap.commit_index().to_string());
        prepared.commit().map_err(err)?;
        // Every document is now read at this commit or an earlier one, also
        // in files that did not say ([`UNKNOWN_APPLIED`]). The update always
        // returns a value, so it cannot fail.
        let commit = snap.commit_index();
        let _ = opened.applied_through.try_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |through| {
                Some(if through == UNKNOWN_APPLIED {
                    commit
                } else {
                    through.max(commit)
                })
            },
        );
        opened.reader.reload().map_err(err)?;
        Ok(())
    }

    /// On a follower, which commits nothing of its own: write the owners an
    /// `IndexApplied { index, owners }` of the leader names into this node's
    /// text index `index`, before the batch carrying it is applied. Their
    /// text is read at the follower's current state, which is the leader's
    /// just before that commit: what the leader indexed, or newer, which is
    /// pending again on both nodes. Writing again after a crash is harmless.
    /// Not a text index, or one being dropped: nothing to do.
    ///
    /// # Errors
    /// Returns an error if a read or the tantivy commit fails.
    pub fn replay_applied(
        &self,
        lmpg: &rushdb_lmpg::Lmpg,
        index: u32,
        owners: &[u64],
    ) -> Result<(), String> {
        let tenant = lmpg.tenant;
        let _gate = self.gate.read().map_err(|_| "text index gate poisoned")?;
        let snap = lmpg.store.read_view().map_err(err)?;
        let Some(def) = index::by_id(&snap, tenant, index)
            .map_err(err)?
            .filter(|def| {
                matches!(def.kind, IndexKind::Text { .. })
                    && !matches!(def.state, IndexState::Dropping { .. })
            })
        else {
            return Ok(());
        };
        let Some(opened) = self.open_live(tenant, &def)? else {
            return Ok(());
        };
        let mut slot = opened.apply.lock().map_err(|_| "text applier poisoned")?;
        // A bulk writer left from before this node followed holds the lock.
        if let Some(bulk) = slot.as_mut() {
            return Self::write_owners(&opened, &def, &snap, tenant, owners, &mut bulk.writer);
        }
        let mut writer = opened.index.writer(WRITER_HEAP).map_err(err)?;
        Self::write_owners(&opened, &def, &snap, tenant, owners, &mut writer)
    }

    /// Apply the pending changes of every text index of `lmpg`'s tenant, a
    /// batch at a time, until done or `budget` elapses. Returns the owners
    /// applied.
    ///
    /// # Errors
    /// Returns the first apply error.
    pub fn apply_tenant(
        &self,
        lmpg: &rushdb_lmpg::Lmpg,
        budget: std::time::Duration,
    ) -> Result<usize, String> {
        let started = std::time::Instant::now();
        let view = lmpg.store.read_view().map_err(err)?;
        let defs = index::definitions(&view, lmpg.tenant).map_err(err)?;
        drop(view);
        let mut applied = 0;
        for def in defs {
            if !matches!(def.kind, IndexKind::Text { .. })
                || matches!(def.state, IndexState::Dropping { .. })
            {
                continue;
            }
            loop {
                let step = self.apply_batch(lmpg, def.id, APPLY_BATCH, true)?;
                applied += step;
                if step < APPLY_BATCH || started.elapsed() >= budget {
                    break;
                }
            }
            if started.elapsed() >= budget {
                break;
            }
        }
        Ok(applied)
    }

    /// BM25 top-k for `request` at `view`, restricted to
    /// `candidates` when given. An `immediate` index first applies its
    /// pending changes (bounded); an `eventual` one reports its backlog.
    ///
    /// # Errors
    /// Returns [`TextSearchError`]: an unknown name, an index of another
    /// kind, an index not yet ready, a query that does not parse, or an
    /// index or storage fault.
    pub fn search(
        &self,
        tenant: TenantId,
        view: &ReadView,
        request: TextQuery<'_>,
        candidates: Option<Arc<roaring::RoaringTreemap>>,
    ) -> Result<TextHits, TextSearchError> {
        let TextQuery {
            index: name,
            query,
            opts,
            top_k,
            count,
        } = request;
        // The store's expander and deriver are installed when it opens;
        // `Lmpg::new` would install them again, two store-wide write locks
        // per search.
        let lmpg = rushdb_lmpg::Lmpg::new_with_authorizer(Arc::clone(&self.store), tenant, None);
        let def = index::by_name(view, tenant, name)
            .map_err(err)?
            .ok_or_else(|| TextSearchError::UnknownIndex(name.to_owned()))?;
        let IndexKind::Text { consistency } = def.kind else {
            return Err(TextSearchError::NotATextIndex(name.to_owned()));
        };
        if def.state != IndexState::Ready {
            return Err(TextSearchError::NotReady {
                index: name.to_owned(),
                state: def.state.label().to_owned(),
            });
        }
        // A follower commits nothing of its own: it searches what its
        // leader has applied, and reports the rest as pending.
        if consistency == TextConsistency::Immediate && !lmpg.store.is_following() {
            let mut applied = 0;
            while applied < IMMEDIATE_APPLY_LIMIT {
                let step = self.apply(&lmpg, def.id, APPLY_BATCH)?;
                if step == 0 {
                    break;
                }
                applied += step;
            }
        }
        // The backlog as of the newest commit: the request's own view when
        // nothing has been published since it was taken.
        let pending = if view.commit_index() == lmpg.store.committed_version() {
            pending(view, tenant, def.id, IMMEDIATE_APPLY_LIMIT)
        } else {
            pending(
                &lmpg.store.read_view().map_err(err)?,
                tenant,
                def.id,
                IMMEDIATE_APPLY_LIMIT,
            )
        }
        .map_err(err)?
        .len() as u64;
        if query.trim().is_empty() {
            return Ok(TextHits {
                hits: Vec::new(),
                matches: (count || top_k == ALL_HITS).then_some(0),
                pending,
            });
        }
        let opened = self.open_index(tenant, &def)?;
        let (hits, matches) = ranked(&opened, query, opts, top_k, candidates, count)?;
        Ok(TextHits {
            hits,
            matches: matches.map(|matches| u64::try_from(matches).unwrap_or(u64::MAX)),
            pending,
        })
    }

    /// The name of the `ready` text index on exactly `label` and `property`
    /// (`*` names the index over every string of the record), if any.
    ///
    /// # Errors
    /// Returns an error if the index catalog cannot be read.
    pub fn index_for<R: rushdb_lmpg::reader::TryRead + ?Sized>(
        view: &R,
        tenant: TenantId,
        label: &str,
        property: &str,
    ) -> Result<Option<String>, rushdb_storage::StorageError> {
        let property = if property == TEXT_ALL_PROPERTIES {
            TEXT_ALL_PROPERTIES.to_string()
        } else {
            rushdb_types::value::normalize_name(property)
        };
        Ok(index::definitions(view, tenant)?
            .into_iter()
            .find(|def| {
                matches!(def.kind, IndexKind::Text { .. })
                    && def.state == IndexState::Ready
                    && def.label == label
                    && def.property == property
            })
            .map(|def| def.name))
    }
}

/// The query `text` denotes under `opts.syntax`, and whether its score is
/// constant (see [`syntax::compile`]).
fn build_query(
    opened: &OpenIndex,
    text: &str,
    opts: LexicalOptions,
) -> Result<(Box<dyn tantivy::query::Query>, bool), TextSearchError> {
    use tantivy::query::{BooleanQuery, EmptyQuery, Occur, PhraseQuery, Query, TermQuery};
    use tantivy::schema::IndexRecordOption;
    use tantivy::tokenizer::TokenStream;
    use tantivy::Term;
    match opts.syntax {
        TextSyntax::Query => {
            let expression = if opts.phrase {
                format!("\"{}\"", text.replace('"', "\\\""))
            } else {
                text.to_string()
            };
            let analyzer = opened
                .index
                .tokenizer_for_field(opened.text_field)
                .map_err(err)?;
            syntax::compile(&expression, opened.text_field, analyzer, opts.all_terms)
        }
        TextSyntax::Terms => {
            // The index's own analysis: what it did to the documents.
            let mut analyzer = opened
                .index
                .tokenizer_for_field(opened.text_field)
                .map_err(err)?;
            let mut stream = analyzer.token_stream(text);
            let mut terms = Vec::new();
            while stream.advance() {
                terms.push(Term::from_field_text(
                    opened.text_field,
                    &stream.token().text,
                ));
            }
            let occur = if opts.all_terms {
                Occur::Must
            } else {
                Occur::Should
            };
            let query: Box<dyn Query> = match (terms.len(), opts.phrase) {
                (0, _) => Box::new(EmptyQuery),
                (1, _) => Box::new(TermQuery::new(
                    terms.remove(0),
                    IndexRecordOption::WithFreqs,
                )),
                (_, true) => Box::new(PhraseQuery::new(terms)),
                (_, false) => Box::new(BooleanQuery::new(
                    terms
                        .into_iter()
                        .map(|term| {
                            let query: Box<dyn Query> =
                                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs));
                            (occur, query)
                        })
                        .collect(),
                )),
            };
            Ok((query, false))
        }
    }
}

/// A `top_k` above this counts the matches first, so the collector is never
/// sized past them.
const COUNT_FIRST_ABOVE: usize = 10_000;

/// The best `top_k` owners for `query` (every match for [`ALL_HITS`]),
/// ordered by score, then owner; with `count`, also the number of matches.
///
/// One pass unless `top_k` is above [`COUNT_FIRST_ABOVE`] ([`ALL_HITS`]
/// included), which counts first, without scoring, to size the collector.
/// With candidates, the top-k runs under the owner filter. Without, it runs
/// bare, so tantivy prunes blocks (block-WAND); that sums a document's term
/// scores in the order its term cursors happen to sit, which moves a BM25
/// score in its last bits, so two identical documents can score apart. The
/// pruned top-k only chooses the hits: they are scored again in index order
/// (as the filtered path scores them), the cut is checked against scores
/// near the last kept one, not only equal ones, and results, scores and
/// tie order are the filtered path's. Ties at the `top_k`-th score of a BM25
/// query are resolved by owner: the collection widens until it holds every
/// hit tying the last one kept, so which tied owners make the cut never
/// depends on where they sit in the index. The filtered path widens by
/// doubling; the pruned one, in a second and last pass that takes every hit
/// scoring near the cut or above (repeated text ties far past it). A query
/// with a constant score (patterns, exclusions only) ties nearly every hit
/// and its ties carry no relevance, so it cuts at `top_k` in one pass
/// instead of widening to every match.
fn ranked(
    opened: &OpenIndex,
    query: &str,
    opts: LexicalOptions,
    top_k: usize,
    candidates: Option<Arc<roaring::RoaringTreemap>>,
    count: bool,
) -> Result<(Vec<ScoredDoc>, Option<usize>), TextSearchError> {
    use tantivy::collector::{Count, FilterCollector, TopDocs};
    let searcher = opened.reader.searcher();
    let (parsed, constant) = build_query(opened, query, opts)?;
    let restricted = candidates.is_some();
    let accepts = move |owner: u64| candidates.as_ref().is_none_or(|c| c.contains(owner));
    // The matches alone: nothing is scored, and without candidates no owner
    // is read (a single term's count is its document frequency).
    let count_only = || -> Result<usize, TextSearchError> {
        let counted = if restricted {
            searcher.search(
                &*parsed,
                &FilterCollector::new("owner".to_string(), accepts.clone(), Count),
            )
        } else {
            searcher.search(&*parsed, &Count)
        };
        Ok(counted.map_err(err)?)
    };
    // Block-WAND prunes only a bare top-k, and only a scored one.
    let pruned = !restricted && !constant;
    let filtered = |limit: usize,
                    with_count: bool|
     -> Result<(usize, Vec<(f32, tantivy::DocAddress)>), TextSearchError> {
        #[cfg(test)]
        tests::PASSES.with(|passes| passes.set(passes.get() + 1));
        let top = TopDocs::with_limit(limit.max(1)).order_by_score();
        if pruned {
            // A count beside the top-k would turn the pruning off: count
            // apart, unscored.
            let matches = if with_count { count_only()? } else { 0 };
            let found = searcher.search(&*parsed, &top).map_err(err)?;
            return Ok((matches, exact_scores(&searcher, &*parsed, found)?));
        }
        let (matches, found) = if with_count {
            searcher.search(
                &*parsed,
                &FilterCollector::new("owner".to_string(), accepts.clone(), (Count, top)),
            )
        } else {
            searcher
                .search(
                    &*parsed,
                    &FilterCollector::new("owner".to_string(), accepts.clone(), top),
                )
                .map(|found| (0, found))
        }
        .map_err(err)?;
        Ok((matches, found))
    };
    // A large `top_k` (every hit, say) is sized by the matches: count first.
    let counted = if top_k > COUNT_FIRST_ABOVE || (top_k == 0 && count) {
        Some(count_only()?)
    } else {
        None
    };
    let mut matches = counted;
    let wanted = counted.map_or(top_k, |all| top_k.min(all));
    let found = if wanted == 0 {
        Vec::new()
    } else {
        // `wanted + 1` hits tell whether the last one kept ties a later one;
        // while the last one collected still ties, collect more.
        let ceiling = counted.unwrap_or(usize::MAX);
        let mut limit = wanted.saturating_add(1).min(ceiling);
        let mut first = true;
        loop {
            // The matches are counted once, by the first pass.
            let with_count = first && count && counted.is_none();
            let (all, found) = filtered(limit, with_count)?;
            if with_count {
                matches = Some(all);
            }
            first = false;
            let (cut, tied) = tie_at_cut(&found, wanted, pruned);
            let ties_past_the_cut = !constant && found.len() == limit && limit < ceiling && tied;
            if !ties_past_the_cut {
                break found;
            }
            if let (true, Some(cut)) = (pruned, cut) {
                // Repeated text ties far past the cut, where doubling under
                // block-WAND rescans for little: one pass takes every hit
                // scoring near the cut or above.
                break at_least(&searcher, &*parsed, cut - cut.abs() * NEAR_TIE)?;
            }
            limit = limit.saturating_mul(2).min(ceiling);
        }
    };
    Ok((owners_of(&searcher, found, wanted)?, matches))
}

/// The owners of `found`, ordered by score, then owner, cut at `wanted`.
fn owners_of(
    searcher: &tantivy::Searcher,
    found: Vec<(f32, tantivy::DocAddress)>,
    wanted: usize,
) -> Result<Vec<ScoredDoc>, TextSearchError> {
    let mut hits = Vec::with_capacity(found.len());
    let mut owners: Vec<Option<tantivy::columnar::Column<u64>>> =
        vec![None; searcher.segment_readers().len()];
    for (score, address) in found {
        let segment = address.segment_ord as usize;
        if owners[segment].is_none() {
            owners[segment] = Some(
                searcher
                    .segment_reader(address.segment_ord)
                    .fast_fields()
                    .u64("owner")
                    .map_err(err)?,
            );
        }
        if let Some(owner) = owners[segment]
            .as_ref()
            .and_then(|column| column.first(address.doc_id))
        {
            hits.push(ScoredDoc {
                owner_ord: owner,
                score: f64::from(score),
            });
        }
    }
    // Deterministic ties: score, then owner.
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.owner_ord.cmp(&b.owner_ord))
    });
    hits.truncate(wanted);
    Ok(hits)
}

/// How close, relative to the cut, a block-WAND score must come to the
/// `top_k`-th one to widen the collection: far above the few units in the
/// last place its summation order can move a score.
const NEAR_TIE: f32 = 1e-5;

/// The score of the `wanted`-th hit, and whether the last hit collected ties
/// it: equals it or, for a pruned search, comes within [`NEAR_TIE`] of it
/// (a pruned score may sit a few units in the last place below its exact
/// value, so a near tie may hide an exact one).
fn tie_at_cut(
    found: &[(f32, tantivy::DocAddress)],
    wanted: usize,
    pruned: bool,
) -> (Option<f32>, bool) {
    let cut = found.get(wanted - 1).map(|hit| hit.0);
    let last = found.last().map(|hit| hit.0);
    let tied = match (cut, last) {
        (Some(cut), Some(last)) if pruned => cut - last <= cut.abs() * NEAR_TIE,
        _ => cut == last,
    };
    (cut, tied)
}

/// Every hit of `query` scoring above `threshold`, in one block-WAND pass
/// (blocks that cannot reach it are skipped), with exact scores, ordered as
/// [`exact_scores`] orders them.
fn at_least(
    searcher: &tantivy::Searcher,
    query: &dyn tantivy::query::Query,
    threshold: f32,
) -> Result<Vec<(f32, tantivy::DocAddress)>, TextSearchError> {
    use tantivy::query::EnableScoring;
    #[cfg(test)]
    tests::PASSES.with(|passes| passes.set(passes.get() + 1));
    let weight = query
        .weight(EnableScoring::enabled_from_searcher(searcher))
        .map_err(err)?;
    let mut found = Vec::new();
    for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
        let segment_ord = u32::try_from(ordinal).map_err(err)?;
        // The pruning walk visits deleted documents too: replaced ones
        // would come back under their owner.
        let alive = reader.alive_bitset();
        weight
            .for_each_pruning(threshold, reader, &mut |doc_id, score| {
                if alive.is_none_or(|alive| alive.is_alive(doc_id)) {
                    found.push((score, tantivy::DocAddress::new(segment_ord, doc_id)));
                }
                threshold
            })
            .map_err(err)?;
    }
    exact_scores(searcher, query, found)
}

/// `found` scored in index order, as an unpruned search scores them: each
/// segment's scorer seeks the hits in document order. Ordered by score,
/// then address.
fn exact_scores(
    searcher: &tantivy::Searcher,
    query: &dyn tantivy::query::Query,
    mut found: Vec<(f32, tantivy::DocAddress)>,
) -> Result<Vec<(f32, tantivy::DocAddress)>, TextSearchError> {
    use tantivy::query::{EnableScoring, Scorer};
    use tantivy::DocSet;
    let weight = query
        .weight(EnableScoring::enabled_from_searcher(searcher))
        .map_err(err)?;
    found.sort_by_key(|(_, address)| *address);
    let mut scorer: Option<(u32, Box<dyn Scorer>)> = None;
    for (score, address) in &mut found {
        if scorer.as_ref().map(|(segment, _)| *segment) != Some(address.segment_ord) {
            let reader = searcher.segment_reader(address.segment_ord);
            scorer = Some((
                address.segment_ord,
                weight.scorer(reader, 1.0).map_err(err)?,
            ));
        }
        let Some((_, segment)) = scorer.as_mut() else {
            continue;
        };
        if segment.doc() <= address.doc_id && segment.seek(address.doc_id) == address.doc_id {
            *score = segment.score();
        }
    }
    found.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(found)
}

/// `applied_through` of an index whose files say nothing (written before
/// commits carried their store commit).
const UNKNOWN_APPLIED: u64 = u64::MAX;

/// The store commit the newest documents of `index` were read at: its last
/// commit's payload; 0 for an index without documents.
fn applied_through(index: &tantivy::Index) -> Result<u64, String> {
    let metas = index.load_metas().map_err(err)?;
    Ok(match metas.payload.as_deref().map(str::parse::<u64>) {
        Some(Ok(commit)) => commit,
        _ if metas.segments.is_empty() => 0,
        _ => UNKNOWN_APPLIED,
    })
}

/// The tantivy schema of text index `def`: `owner` and `text`, as every
/// text index has them, then one field per included column, named by its
/// position (`c0`, `c1`, ...) so no property name can collide with the
/// index's own fields.
fn schema_of(
    def: &IndexDef,
) -> (
    tantivy::schema::Schema,
    tantivy::schema::Field,
    tantivy::schema::Field,
    Vec<(IncludedColumn, tantivy::schema::Field)>,
) {
    use rushdb_types::model::LogicalType;
    use tantivy::schema::{DateOptions, DateTimePrecision, Schema, FAST, INDEXED, STORED, TEXT};
    let mut schema = Schema::builder();
    let owner_field = schema.add_u64_field("owner", INDEXED | STORED | FAST);
    let text_field = schema.add_text_field("text", TEXT);
    // Columns are fast fields only: filters on them run as fast-field
    // ranges (an equality is the range of one value), at full precision.
    let columns = def
        .include
        .iter()
        .enumerate()
        .map(|(position, column)| {
            let name = format!("c{position}");
            let field = match column.ty {
                LogicalType::Utf8 => schema.add_text_field(&name, FAST),
                LogicalType::Int64 => schema.add_i64_field(&name, FAST),
                LogicalType::Float64 => schema.add_f64_field(&name, FAST),
                LogicalType::Boolean => schema.add_bool_field(&name, FAST),
                // Instants and dates, as microseconds since the epoch (a
                // date at its UTC midnight).
                _ => schema.add_date_field(
                    &name,
                    DateOptions::default()
                        .set_fast()
                        .set_precision(DateTimePrecision::Microseconds),
                ),
            };
            (column.clone(), field)
        })
        .collect();
    (schema.build(), owner_field, text_field, columns)
}

/// Add `record`'s value of the included `column` to `document`, when it
/// holds one of the column's type (a value of another type, an array or no
/// value adds nothing).
fn included_value(
    document: &mut tantivy::TantivyDocument,
    field: tantivy::schema::Field,
    column: &IncludedColumn,
    record: &serde_json::Value,
) {
    use rushdb_types::model::LogicalType;
    use rushdb_types::value::Scalar;
    let serde_json::Value::Object(fields) = record else {
        return;
    };
    let Some(value) = fields
        .iter()
        .find(|(key, _)| rushdb_types::value::normalize_name(key) == column.property)
        .map(|(_, value)| value)
    else {
        return;
    };
    let micros = |micros: i64| tantivy::DateTime::from_timestamp_micros(micros);
    match (column.ty, value) {
        (LogicalType::Utf8, serde_json::Value::String(text)) => document.add_text(field, text),
        (LogicalType::Int64, serde_json::Value::Number(number)) => {
            if let Some(number) = number.as_i64() {
                document.add_i64(field, number);
            }
        }
        (LogicalType::Float64, serde_json::Value::Number(number)) => {
            if let Some(number) = number.as_f64() {
                document.add_f64(field, number);
            }
        }
        (LogicalType::Boolean, serde_json::Value::Bool(flag)) => document.add_bool(field, *flag),
        // Instants and dates come in their tagged form.
        (LogicalType::DateTime | LogicalType::Date, tagged) => {
            match rushdb_types::types::tagged_scalar(tagged) {
                Some(Scalar::DateTime(instant)) if column.ty == LogicalType::DateTime => {
                    document.add_date(field, micros(instant.micros));
                }
                Some(Scalar::Date(days)) if column.ty == LogicalType::Date => {
                    document.add_date(field, micros(i64::from(days) * MICROS_PER_DAY));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Microseconds in a day: an included date is kept as its UTC midnight.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// The text a record contributes: every string value of `property`
/// (normalized), or of the whole record for `*`.
fn record_text(record: &serde_json::Value, property: &str) -> String {
    let mut values = Vec::new();
    if property == TEXT_ALL_PROPERTIES {
        collect_text_values(record, &mut values);
    } else if let serde_json::Value::Object(fields) = record {
        for (key, value) in fields {
            if rushdb_types::value::normalize_name(key) == property {
                collect_text_values(value, &mut values);
            }
        }
    }
    values.join(" ")
}

fn collect_text_values(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(value) => out.push(value.clone()),
        serde_json::Value::Array(values) => values
            .iter()
            .for_each(|value| collect_text_values(value, out)),
        serde_json::Value::Object(values) => values
            .iter()
            .filter(|(key, _)| !rushdb_types::value::is_reserved_name(key))
            .for_each(|(_, value)| collect_text_values(value, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use rushdb_lmpg::plan::FieldChange;
    use rushdb_lmpg::Lmpg;
    use rushdb_storage::Store;
    use rushdb_types::ids::TenantId;
    use rushdb_types::index::{IndexKind, TextConsistency};

    use super::{LexicalOptions, TextIndexes, TextQuery, TextSyntax};

    thread_local! {
        /// Collector passes `ranked` made on this thread.
        pub(super) static PASSES: Cell<usize> = const { Cell::new(0) };
        /// Runs when this thread has created an index's directory, before
        /// the index writes its files there.
        pub(super) static DIR_CREATED: std::cell::RefCell<Option<Box<dyn Fn()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// An index being created has its directory before its `meta.json`: a
    /// look for lost files in between must not take it for lost (it would
    /// be rebuilt under a search's feet).
    #[test]
    fn an_index_being_created_is_not_lost() {
        let path = rushdb_storage::TempPath::store("text-created");
        let store = Arc::new(Store::open(&path).unwrap());
        let lmpg = Lmpg::new(Arc::clone(&store), TenantId::from_ordinal(3));
        let text = Arc::new(TextIndexes::new(store));
        let def = lmpg
            .define_index(
                "notes",
                "Note",
                "body",
                IndexKind::Text {
                    consistency: TextConsistency::Immediate,
                },
            )
            .unwrap();
        while lmpg.index_step(def.id, 1_000).unwrap() != rushdb_lmpg::index::IndexStep::Finished {}
        let (tenant, id) = (lmpg.tenant, def.id);
        let checker = Arc::new(std::sync::Mutex::new(None));
        let early = Arc::new(std::sync::Mutex::new(None::<bool>));
        {
            let (text, checker, early) =
                (Arc::clone(&text), Arc::clone(&checker), Arc::clone(&early));
            DIR_CREATED.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let looking = Arc::clone(&text);
                    *checker.lock().unwrap() = Some(std::thread::spawn(move || {
                        let lost = looking.lost(tenant, id);
                        tx.send(lost).ok();
                        lost
                    }));
                    // Either it answers while the files are not written yet,
                    // or it waits for the index to be created.
                    *early.lock().unwrap() =
                        rx.recv_timeout(std::time::Duration::from_millis(300)).ok();
                }));
            });
        }
        let view = lmpg.store.read_view().unwrap();
        text.search(
            tenant,
            &view,
            TextQuery {
                index: "notes",
                query: "anything",
                opts: LexicalOptions::default(),
                top_k: 10,
                count: false,
            },
            None,
        )
        .unwrap();
        DIR_CREATED.with(|hook| hook.borrow_mut().take());
        assert_eq!(
            *early.lock().unwrap(),
            None,
            "answered before the index was created"
        );
        let after = checker.lock().unwrap().take().unwrap().join().unwrap();
        assert!(!after, "an index this process created is not lost");
        drop(text);
    }

    #[test]
    fn a_constant_score_top_k_is_one_pass_however_many_hits_tie() {
        let store = Arc::new(Store::new_in_memory());
        let lmpg = Lmpg::new(Arc::clone(&store), TenantId::from_ordinal(3));
        let text = TextIndexes::new(store);
        for n in 0..3_000 {
            let body = if n % 100 == 0 { "spam" } else { "connection" };
            lmpg.create_record(
                "Log",
                None,
                vec![(
                    "body".into(),
                    FieldChange::Set(serde_json::json!(format!("{body} {n}"))),
                )],
            )
            .unwrap();
        }
        let def = lmpg
            .define_index(
                "logs",
                "Log",
                "body",
                IndexKind::Text {
                    consistency: TextConsistency::Immediate,
                },
            )
            .unwrap();
        while lmpg.index_step(def.id, 10_000).unwrap() != rushdb_lmpg::index::IndexStep::Finished {}
        let view = lmpg.store.read_view().unwrap();
        let passes = |query: &str, count: bool| {
            // Applies the queued records first, outside the count.
            let search = || {
                text.search(
                    lmpg.tenant,
                    &view,
                    TextQuery {
                        index: "logs",
                        query,
                        opts: LexicalOptions {
                            syntax: TextSyntax::Query,
                            ..LexicalOptions::default()
                        },
                        top_k: 10,
                        count,
                    },
                    None,
                )
                .unwrap()
            };
            search();
            PASSES.with(|passes| passes.set(0));
            let hits = search();
            assert_eq!(hits.hits.len(), 10, "{query}");
            (PASSES.with(Cell::get), hits.matches)
        };
        // 2,970 hits all score 1: one pass, not a widening to every match.
        for query in [
            "conn*",
            "*nnec*",
            "connection~1",
            "/conn.*/",
            "-spam",
            "NOT spam",
        ] {
            assert_eq!(passes(query, false), (1, None), "{query}");
            assert_eq!(passes(query, true), (1, Some(2_970)), "{query}");
        }
        // A BM25 query still widens to resolve its ties by owner: without
        // candidates, in one more pass however many hits tie, and counted
        // once.
        assert_eq!(passes("connection", false), (2, None));
        assert_eq!(passes("connection", true), (2, Some(2_970)));
    }
}

#[cfg(test)]
mod included_column_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use rushdb_lmpg::plan::FieldChange;
    use rushdb_lmpg::{BatchOp, BatchTx, Lmpg, RecordRef};
    use rushdb_storage::Store;
    use rushdb_types::ids::{OwnerKind, TenantId};
    use rushdb_types::index::{IndexDef, TextConsistency};
    use rushdb_types::model::LogicalType;
    use serde_json::json;

    use std::ops::Bound;

    use super::{
        ColumnFilter, ColumnValue, GroupKey, ScanAnswer, ScanResult, TextIndexes, TextScan,
    };

    /// One document's included values: `service`, `n`, `ok`, `ts` (µs).
    type Row = (Option<String>, Option<i64>, Option<bool>, Option<i64>);

    /// Log `n`: `service` a/b/c in turn (none for every 7th), `n`, `ok`
    /// for the even ones, `ts` second `n` of the day.
    fn log(n: i64) -> Vec<(String, FieldChange)> {
        let mut fields = vec![
            ("body".into(), FieldChange::Set(json!(format!("error {n}")))),
            ("n".into(), FieldChange::Set(json!(n))),
            ("ok".into(), FieldChange::Set(json!(n % 2 == 0))),
            (
                "ts".into(),
                FieldChange::Set(json!({ "__datetime": format!("2025-09-23T00:00:{n:02}Z") })),
            ),
        ];
        if n % 7 != 0 {
            fields.push((
                "Service".into(),
                FieldChange::Set(json!(["a", "b", "c"][usize::try_from(n % 3).unwrap()])),
            ));
        }
        fields
    }

    fn logs() -> (Lmpg, TextIndexes, Vec<RecordRef>) {
        let store = Arc::new(Store::new_in_memory());
        let lmpg = Lmpg::new(Arc::clone(&store), TenantId::from_ordinal(4));
        let created = lmpg
            .run_batch(BatchTx {
                ops: (0..30)
                    .map(|n| BatchOp::CreateRecord {
                        label: "Log".into(),
                        explicit_id: None,
                        fields: log(n),
                    })
                    .collect(),
            })
            .unwrap()
            .created_records;
        (lmpg, TextIndexes::new(store), created)
    }

    fn define(lmpg: &Lmpg, include: &[&str]) -> rushdb_lmpg::LmpgResult<IndexDef> {
        let include: Vec<String> = include.iter().map(|&column| column.to_owned()).collect();
        let def =
            lmpg.define_text_index("logs", "Log", "body", TextConsistency::Eventual, &include)?;
        while lmpg.index_step(def.id, 1_000).unwrap() != rushdb_lmpg::index::IndexStep::Finished {}
        Ok(def)
    }

    fn apply(lmpg: &Lmpg, text: &TextIndexes, def: &IndexDef) {
        while text.apply(lmpg, def.id, 1_000).unwrap() > 0 {}
    }

    /// Every document's included values, by owner.
    fn rows(lmpg: &Lmpg, text: &TextIndexes, def: &IndexDef) -> BTreeMap<u64, Row> {
        let opened = text.open_index(lmpg.tenant, def).unwrap();
        let searcher = opened.reader.searcher();
        let mut rows = BTreeMap::new();
        for segment in searcher.segment_readers() {
            let fast = segment.fast_fields();
            let owner = fast.u64("owner").unwrap();
            let service = fast.str("c0").unwrap().unwrap();
            let (n, ok, ts) = (
                fast.i64("c1").unwrap(),
                fast.bool("c2").unwrap(),
                fast.date("c3").unwrap(),
            );
            for doc in segment.doc_ids_alive() {
                let mut name = String::new();
                let service = service.term_ords(doc).next().map(|ord| {
                    service.ord_to_str(ord, &mut name).unwrap();
                    name.clone()
                });
                rows.insert(
                    owner.first(doc).unwrap(),
                    (
                        service,
                        n.first(doc),
                        ok.first(doc),
                        ts.first(doc).map(tantivy::DateTime::into_timestamp_micros),
                    ),
                );
            }
        }
        rows
    }

    fn expected(n: i64) -> Row {
        (
            (n % 7 != 0).then(|| ["a", "b", "c"][usize::try_from(n % 3).unwrap()].to_owned()),
            Some(n),
            Some(n % 2 == 0),
            Some(1_758_585_600_000_000 + n * 1_000_000),
        )
    }

    #[test]
    fn a_text_index_keeps_its_included_columns_with_each_document() {
        let (lmpg, text, created) = logs();
        let def = define(&lmpg, &["service", "n", "ok", "ts"]).unwrap();
        let types: Vec<LogicalType> = def.include.iter().map(|column| column.ty).collect();
        assert_eq!(
            types,
            [
                LogicalType::Utf8,
                LogicalType::Int64,
                LogicalType::Boolean,
                LogicalType::DateTime
            ]
        );
        assert_eq!(def.include[0].property, "service");
        apply(&lmpg, &text, &def);
        let all: BTreeMap<u64, Row> = created
            .iter()
            .zip(0..)
            .map(|(record, n)| (record.ordinal, expected(n)))
            .collect();
        assert_eq!(rows(&lmpg, &text, &def), all);

        // A changed column and a deleted record follow their record.
        let (changed, gone) = (created[1], created[2]);
        lmpg.run_batch(BatchTx {
            ops: vec![BatchOp::UpdateFields {
                owner: OwnerKind::Record,
                owner_ord: changed.ordinal,
                owner_public_id: changed.record_id,
                fields: vec![
                    ("Service".into(), FieldChange::Set(json!("z"))),
                    ("n".into(), FieldChange::Delete),
                ],
            }],
        })
        .unwrap();
        lmpg.delete_record(gone).unwrap();
        apply(&lmpg, &text, &def);
        let mut after = all;
        after.insert(
            changed.ordinal,
            (Some("z".into()), None, Some(false), expected(1).3),
        );
        after.remove(&gone.ordinal);
        assert_eq!(rows(&lmpg, &text, &def), after);
    }

    fn scan(
        lmpg: &Lmpg,
        text: &TextIndexes,
        view: &rushdb_storage::ReadView,
        filters: Vec<ColumnFilter>,
        answer: ScanAnswer,
    ) -> Option<ScanResult> {
        text.scan(
            lmpg.tenant,
            view,
            &TextScan {
                index: "logs",
                query: "error",
                opts: crate::LexicalOptions::default(),
                filters,
                answer,
            },
        )
        .unwrap()
    }

    /// `(service, count)` groups, sorted.
    fn sorted(result: Option<ScanResult>) -> Vec<(Vec<Option<ColumnValue>>, u64)> {
        let Some(ScanResult::Groups(mut groups)) = result else {
            panic!("{result:?}");
        };
        groups.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        groups
    }

    const T0: i64 = 1_758_585_600_000_000;

    #[test]
    fn a_scan_counts_groups_and_orders_by_included_columns() {
        let (lmpg, text, _) = logs();
        let def = define(&lmpg, &["service", "n", "ok", "ts"]).unwrap();
        apply(&lmpg, &text, &def);
        let view = lmpg.store.read_view().unwrap();
        let service = |n: i64| {
            (n % 7 != 0)
                .then(|| ColumnValue::Text(["a", "b", "c"][usize::try_from(n % 3).unwrap()].into()))
        };
        // Every match, then those of service b from second 10 (excluded).
        assert_eq!(
            scan(&lmpg, &text, &view, vec![], ScanAnswer::Count),
            Some(ScanResult::Count(30))
        );
        let b_after_10 = vec![
            ColumnFilter::In {
                property: "service".into(),
                values: vec![ColumnValue::Text("b".into())],
            },
            ColumnFilter::Range {
                property: "ts".into(),
                lower: Bound::Excluded(ColumnValue::Micros(T0 + 10_000_000)),
                upper: Bound::Unbounded,
            },
        ];
        let expected_b: Vec<i64> = (11..30).filter(|n| n % 3 == 1 && n % 7 != 0).collect();
        assert_eq!(
            scan(&lmpg, &text, &view, b_after_10.clone(), ScanAnswer::Count),
            Some(ScanResult::Count(expected_b.len() as u64))
        );
        // Groups by service (the records without one form a group).
        let mut by_service: BTreeMap<String, u64> = BTreeMap::new();
        for n in 0..30 {
            *by_service.entry(format!("{:?}", service(n))).or_default() += 1;
        }
        let groups = sorted(scan(
            &lmpg,
            &text,
            &view,
            vec![],
            ScanAnswer::Groups(vec![GroupKey {
                property: "service".into(),
                bucket_micros: None,
            }]),
        ));
        let found: BTreeMap<String, u64> = groups
            .into_iter()
            .map(|(key, count)| (format!("{:?}", key[0]), count))
            .collect();
        assert_eq!(found, by_service);
        // Ten-second buckets of `ts` and `ok`, two keys.
        let groups = sorted(scan(
            &lmpg,
            &text,
            &view,
            vec![],
            ScanAnswer::Groups(vec![
                GroupKey {
                    property: "ts".into(),
                    bucket_micros: Some(10_000_000),
                },
                GroupKey {
                    property: "ok".into(),
                    bucket_micros: None,
                },
            ]),
        ));
        assert_eq!(groups.len(), 6);
        for (key, count) in &groups {
            assert_eq!(*count, 5, "{key:?}");
            let Some(ColumnValue::Micros(bucket)) = key[0] else {
                panic!("{key:?}");
            };
            assert_eq!((bucket - T0) % 10_000_000, 0);
        }
        // The newest three of service b after second 10, and the oldest.
        let top = |descending| {
            let Some(ScanResult::Top(rows)) = scan(
                &lmpg,
                &text,
                &view,
                b_after_10.clone(),
                ScanAnswer::Top {
                    property: "ts".into(),
                    descending,
                    k: 3,
                },
            ) else {
                panic!();
            };
            rows.into_iter()
                .map(|(_, value)| match value {
                    ColumnValue::Micros(micros) => (micros - T0) / 1_000_000,
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<i64>>()
        };
        let mut newest = expected_b.clone();
        newest.reverse();
        assert_eq!(top(true), newest[..3]);
        assert_eq!(top(false), expected_b[..3]);
    }

    #[test]
    fn a_scan_declines_when_the_index_is_not_at_the_snapshot() {
        let (lmpg, text, created) = logs();
        let def = define(&lmpg, &["service"]).unwrap();
        apply(&lmpg, &text, &def);
        let before = lmpg.store.read_view().unwrap();
        lmpg.delete_record(created[0]).unwrap();
        // Pending at the newer snapshot.
        let pending = lmpg.store.read_view().unwrap();
        assert_eq!(
            scan(&lmpg, &text, &pending, vec![], ScanAnswer::Count),
            None
        );
        // Applied after the older one.
        apply(&lmpg, &text, &def);
        assert_eq!(scan(&lmpg, &text, &before, vec![], ScanAnswer::Count), None);
        let now = lmpg.store.read_view().unwrap();
        assert_eq!(
            scan(&lmpg, &text, &now, vec![], ScanAnswer::Count),
            Some(ScanResult::Count(29))
        );
        // A column the index does not include.
        assert_eq!(
            scan(
                &lmpg,
                &text,
                &now,
                vec![],
                ScanAnswer::Groups(vec![GroupKey {
                    property: "n".into(),
                    bucket_micros: None
                }])
            ),
            None
        );
    }

    /// Files whose commits carry no store commit (written before 3.0.21)
    /// say nothing of their documents: the index answers no scan until its
    /// next commit, which says.
    #[test]
    fn an_index_whose_files_do_not_say_answers_after_its_next_commit() {
        use super::{applied_through, UNKNOWN_APPLIED, WRITER_HEAP};
        let (lmpg, text, created) = logs();
        let def = define(&lmpg, &["service"]).unwrap();
        apply(&lmpg, &text, &def);
        let opened = text.open_index(lmpg.tenant, &def).unwrap();
        // A commit without a payload, as an earlier release wrote.
        let mut writer: tantivy::IndexWriter = opened.index.writer(WRITER_HEAP).unwrap();
        writer.commit().unwrap();
        assert_eq!(applied_through(&opened.index).unwrap(), UNKNOWN_APPLIED);
        opened
            .applied_through
            .store(UNKNOWN_APPLIED, std::sync::atomic::Ordering::SeqCst);
        drop(writer);
        let now = lmpg.store.read_view().unwrap();
        assert_eq!(scan(&lmpg, &text, &now, vec![], ScanAnswer::Count), None);
        lmpg.delete_record(created[0]).unwrap();
        // The commit the apply reads its documents at.
        let deleted = lmpg.store.read_view().unwrap().commit_index();
        apply(&lmpg, &text, &def);
        let now = lmpg.store.read_view().unwrap();
        assert_eq!(
            scan(&lmpg, &text, &now, vec![], ScanAnswer::Count),
            Some(ScanResult::Count(29))
        );
        assert_eq!(applied_through(&opened.index).unwrap(), deleted);
    }

    #[test]
    fn a_column_of_several_types_or_arrays_or_none_is_not_included() {
        let (lmpg, _text, _) = logs();
        lmpg.run_batch(BatchTx {
            ops: vec![
                BatchOp::CreateRecord {
                    label: "Log".into(),
                    explicit_id: None,
                    fields: vec![
                        ("mixed".into(), FieldChange::Set(json!(1))),
                        ("tags".into(), FieldChange::Set(json!(["x", "y"]))),
                    ],
                },
                BatchOp::CreateRecord {
                    label: "Log".into(),
                    explicit_id: None,
                    fields: vec![("mixed".into(), FieldChange::Set(json!("one")))],
                },
            ],
        })
        .unwrap();
        for column in ["mixed", "tags", "missing"] {
            let error = define(&lmpg, &["service", column]).unwrap_err().to_string();
            assert!(error.contains(&format!("`{column}`")), "{column}: {error}");
        }
        // Twice the same column, under two spellings.
        assert!(define(&lmpg, &["service", "SERVICE"]).is_err());
    }

    #[test]
    fn an_included_column_cannot_be_renamed_under_its_index() {
        let (lmpg, _text, _) = logs();
        define(&lmpg, &["service"]).unwrap();
        let error = lmpg
            .rename_property("Log", "service", "svc")
            .unwrap_err()
            .to_string();
        assert!(error.contains("text index `logs`"), "{error}");
        // A column the index does not include renames as before.
        lmpg.rename_property("Log", "ok", "fine").unwrap();
    }
}
