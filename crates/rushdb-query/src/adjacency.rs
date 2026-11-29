//! Adjacency of one relationship type for traversals: read from the store's
//! `adj` rows, or from a resident graph (a layer of
//! `rushdb_storage::resident`, which decides when one is worth building).
//!
//! Under steady writes a resident graph made at commit `c0` stays a *base*:
//! a reader at `ci` applies the adjacency rows the commits in `(c0, ci]`
//! wrote (from the store's conflict window, each classified as present or
//! gone at the reader's own snapshot) over it, and the newest such delta is
//! kept for the next reader to extend. When a commit in that range is not
//! held, or the delta outgrows an eighth of the base, the reader reads the
//! store and the graph is rebuilt.
//!
//! Every relationship has one outgoing and one incoming row,
//! `T/adj/{out|in}/<node:8>/<type>/<other:8>/<rel:8>`, keyed by record: a
//! record's neighbours are one range scan, and a whole type is a scan of
//! every outgoing row of the tenant.

use std::sync::Arc;

use rushdb_storage::{ReadView, ScanBounds, ScanProjection};
use rushdb_types::ids::TenantId;

use crate::{Direction, QueryError, QuerySnapshot};

/// Neighbours of a record along one relationship shape.
pub(crate) trait Adjacency {
    /// Append `(neighbour, relationship ordinal)` of `node` to `out`:
    /// along the shape's direction when `forward`, against it otherwise.
    fn neighbours(
        &self,
        node: u64,
        forward: bool,
        out: &mut Vec<(u64, u64)>,
    ) -> Result<(), QueryError>;

    /// Whether a trail may go back over the same relationship in the other
    /// direction (`both`): the relationship is then one undirected edge.
    fn undirected(&self) -> bool;
}

/// Which row directions a step along `direction` (or against it) reads.
fn row_directions(direction: Direction, forward: bool) -> &'static [bool] {
    // `true` = outgoing rows.
    match (direction, forward) {
        (Direction::Outgoing, true) | (Direction::Incoming, false) => &[true],
        (Direction::Incoming, true) | (Direction::Outgoing, false) => &[false],
        (Direction::Both, _) => &[true, false],
    }
}

/// Append one record's rows of both directions, dropping the incoming copy
/// of a self-loop (one relationship, listed under both).
fn both_directions(
    node: u64,
    out: &mut Vec<(u64, u64)>,
    mut read: impl FnMut(bool, &mut Vec<(u64, u64)>) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    read(true, out)?;
    let before = out.len();
    read(false, out)?;
    let mut at = before;
    while at < out.len() {
        let (other, rel) = out[at];
        if other == node && out[..before].contains(&(node, rel)) {
            out.remove(at);
        } else {
            at += 1;
        }
    }
    Ok(())
}

/// Adjacency of one relationship type (every type when `None`) at one
/// snapshot, resident when the graph cache holds or buys it.
pub(crate) enum TypeAdjacency {
    Resident {
        graph: Arc<ResidentGraph>,
        direction: Direction,
    },
    /// A base graph and the changes since it, up to the snapshot.
    Based {
        graph: Arc<ResidentGraph>,
        delta: Arc<GraphDelta>,
        direction: Direction,
    },
    Store(StoreAdjacency),
}

impl TypeAdjacency {
    /// The adjacency of `rel_type` for a traversal along `direction`: the
    /// resident graph when the layer holds one valid at the snapshot;
    /// otherwise the store, whose reads are rented toward a background
    /// build.
    pub(crate) fn open(
        snap: &QuerySnapshot,
        tenant: TenantId,
        rel_type: Option<&str>,
        direction: Direction,
    ) -> Self {
        let key = GraphKey::new(tenant, rel_type);
        let layer = snap.residents().layer::<Graphs>();
        if let Some(graph) = layer.get(&key, snap) {
            return Self::Resident { graph, direction };
        }
        if let Some((graph, delta)) = based(&layer, &key, snap) {
            return Self::Based {
                graph,
                delta,
                direction,
            };
        }
        Self::Store(StoreAdjacency {
            snap: Arc::clone(snap),
            tenant,
            rel_type: rel_type.map(str::to_owned),
            direction,
            rows: std::cell::Cell::new(0),
        })
    }
}

impl Adjacency for TypeAdjacency {
    fn neighbours(
        &self,
        node: u64,
        forward: bool,
        out: &mut Vec<(u64, u64)>,
    ) -> Result<(), QueryError> {
        match self {
            Self::Resident { graph, direction } => {
                let read = |outgoing: bool, out: &mut Vec<(u64, u64)>| {
                    out.extend_from_slice(graph.edges(node, outgoing));
                    Ok(())
                };
                if *direction == Direction::Both {
                    both_directions(node, out, read)
                } else {
                    read(row_directions(*direction, forward)[0], out)
                }
            }
            Self::Based {
                graph,
                delta,
                direction,
            } => {
                let read = |outgoing: bool, out: &mut Vec<(u64, u64)>| {
                    delta.apply(node, outgoing, graph.edges(node, outgoing), out);
                    Ok(())
                };
                if *direction == Direction::Both {
                    both_directions(node, out, read)
                } else {
                    read(row_directions(*direction, forward)[0], out)
                }
            }
            Self::Store(store) => store.neighbours(node, forward, out),
        }
    }

    fn undirected(&self) -> bool {
        match self {
            Self::Resident { direction, .. } | Self::Based { direction, .. } => {
                *direction == Direction::Both
            }
            Self::Store(store) => store.direction == Direction::Both,
        }
    }
}

/// The base graph for `key` and its delta up to `snap`, when the layer holds
/// a base and the store holds every commit since it.
fn based(
    layer: &Arc<rushdb_storage::resident::Layer<Graphs>>,
    key: &GraphKey,
    snap: &ReadView,
) -> Option<(Arc<ResidentGraph>, Arc<GraphDelta>)> {
    let (graph, version) = layer.get_base(key, snap)?;
    let ci = snap.commit_index();
    let kept = layer.resident().delta(key, &graph, version);
    // Extend the newest delta when this reader is at or past it; an older
    // reader starts again from the base and keeps its own.
    let start = match &kept {
        Some(kept) if kept.through == ci => return Some((graph, Arc::clone(kept))),
        Some(kept) if kept.through < ci => (**kept).clone(),
        _ => GraphDelta::empty(version),
    };
    let delta = start.extended(key, snap).ok().flatten()?;
    if delta.changes.len() > delta_limit(&graph) {
        // Rebuilding is cheaper than applying a delta this large to
        // every read: the reader reads the store meanwhile.
        layer.refresh(key);
        return None;
    }
    let delta = Arc::new(delta);
    if kept
        .as_ref()
        .is_none_or(|kept| kept.through < delta.through)
    {
        layer
            .resident()
            .keep_delta(key.clone(), &graph, Arc::clone(&delta));
    }
    Some((graph, delta))
}

/// The most changes a delta may hold over `graph` before it is rebuilt:
/// an eighth of its relationships, and at least 1,024.
fn delta_limit(graph: &ResidentGraph) -> usize {
    (graph.outgoing.edges.len() / 8).max(1_024)
}

/// Relationships of one type that commits after a base graph's version
/// created or deleted, each as present or gone at `through`.
#[derive(Clone)]
pub(crate) struct GraphDelta {
    /// The base graph's version.
    from: u64,
    /// The snapshot the changes are classified at.
    through: u64,
    /// `(source, target, relationship)` → present at `through`.
    changes: std::collections::HashMap<(u64, u64, u64), bool>,
    /// Per record and direction (`true`: outgoing), the changed
    /// `(neighbour, relationship, present)` triples.
    nodes: NodeChanges,
}

/// Per record and direction, the changed `(neighbour, relationship,
/// present)` triples.
type NodeChanges = std::collections::HashMap<(u64, bool), Vec<(u64, u64, bool)>>;

impl GraphDelta {
    fn empty(from: u64) -> Self {
        Self {
            from,
            through: from,
            changes: std::collections::HashMap::new(),
            nodes: std::collections::HashMap::new(),
        }
    }

    /// This delta extended through `snap`: every outgoing adjacency row of
    /// `key`'s tenant and type that a commit in `(through, snap]` wrote,
    /// classified by whether it is present at `snap`. `None` when the store
    /// does not hold every one of those commits, or one of them wrote over
    /// the adjacency rows as a range (a purge).
    fn extended(mut self, key: &GraphKey, snap: &ReadView) -> Result<Option<Self>, QueryError> {
        let ci = snap.commit_index();
        if ci == self.through {
            return Ok(Some(self));
        }
        let Some(commits) = snap.residents().committed_keys_between(self.through, ci) else {
            return Ok(None);
        };
        let prefix = rushdb_types::keys::key(key.tenant, &[b"adj", b"out", b""]);
        let mut seen = std::collections::HashSet::new();
        for written in commits.iter().rev() {
            for row in written.iter() {
                if !row.starts_with(&prefix) {
                    if prefix.starts_with(row) {
                        // A range over the adjacency rows.
                        return Ok(None);
                    }
                    continue;
                }
                // The newest write of a row decides; the snapshot read below
                // classifies it, so older writes of the same row add nothing.
                if !seen.insert(row.as_slice()) {
                    continue;
                }
                let rest = &row[prefix.len()..];
                if rest.len() < 8 + 1 + 1 + 18 {
                    return Ok(None);
                }
                if key
                    .rel_type
                    .as_deref()
                    .is_some_and(|wanted| wanted.as_bytes() != &rest[9..rest.len() - 18])
                {
                    continue;
                }
                let source = u64::from_be_bytes(rest[..8].try_into().unwrap_or_default());
                let (target, rel) = adjacency_tail(rest)?;
                let present = snap.with_value(row, |value| value.is_some())?;
                self.changes.insert((source, target, rel), present);
            }
        }
        self.through = ci;
        self.nodes.clear();
        for (&(source, target, rel), &present) in &self.changes {
            self.nodes
                .entry((source, true))
                .or_default()
                .push((target, rel, present));
            self.nodes
                .entry((target, false))
                .or_default()
                .push((source, rel, present));
        }
        Ok(Some(self))
    }

    /// Append `node`'s edges in one direction: the base's `edges` without
    /// the relationships gone since, plus the ones created since, in the
    /// base's order (neighbour, then relationship).
    fn apply(&self, node: u64, outgoing: bool, edges: &[(u64, u64)], out: &mut Vec<(u64, u64)>) {
        let Some(changed) = self.nodes.get(&(node, outgoing)) else {
            out.extend_from_slice(edges);
            return;
        };
        let start = out.len();
        out.extend(edges.iter().copied().filter(|&(other, rel)| {
            !changed
                .iter()
                .any(|&(o, r, present)| !present && o == other && r == rel)
        }));
        for &(other, rel, present) in changed {
            if present && !edges.contains(&(other, rel)) {
                out.push((other, rel));
            }
        }
        out[start..].sort_unstable();
    }
}

/// Rows of every relationship of the tenant: what one build reads.
fn build_rows(snap: &ReadView, tenant: TenantId) -> Result<u64, QueryError> {
    Ok(rushdb_lmpg::derived::tenant_usage(snap, tenant)?.relationships)
}

/// One relationship type (every type when `None`) of one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GraphKey {
    tenant: TenantId,
    rel_type: Option<String>,
}

impl GraphKey {
    fn new(tenant: TenantId, rel_type: Option<&str>) -> Self {
        Self {
            tenant,
            rel_type: rel_type.map(str::to_owned),
        }
    }
}

/// Resident graphs, one per relationship type. A commit that writes the
/// tenant's adjacency (its rows are keyed by record, not by type) leaves a
/// graph a base that readers apply the delta since to; the newest delta of
/// each key is kept here, with the base it applies to.
#[derive(Default)]
pub(crate) struct Graphs {
    deltas: std::sync::Mutex<std::collections::HashMap<GraphKey, KeptDelta>>,
}

/// A delta and the base graph it was computed over.
struct KeptDelta {
    base: std::sync::Weak<ResidentGraph>,
    delta: Arc<GraphDelta>,
}

/// Most keys with a kept delta: each holds at most an eighth of its base.
const KEPT_DELTAS: usize = 64;

impl Graphs {
    /// The kept delta of `key`, if it applies to `base` at `version`.
    fn delta(
        &self,
        key: &GraphKey,
        base: &Arc<ResidentGraph>,
        version: u64,
    ) -> Option<Arc<GraphDelta>> {
        let deltas = self
            .deltas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let kept = deltas.get(key)?;
        (kept.delta.from == version
            && kept
                .base
                .upgrade()
                .is_some_and(|kept| Arc::ptr_eq(&kept, base)))
        .then(|| Arc::clone(&kept.delta))
    }

    fn keep_delta(&self, key: GraphKey, base: &Arc<ResidentGraph>, delta: Arc<GraphDelta>) {
        let mut deltas = self
            .deltas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if deltas.len() >= KEPT_DELTAS && !deltas.contains_key(&key) {
            deltas.retain(|_, kept| kept.base.strong_count() > 0);
            if deltas.len() >= KEPT_DELTAS {
                deltas.clear();
            }
        }
        deltas.insert(
            key,
            KeptDelta {
                base: Arc::downgrade(base),
                delta,
            },
        );
    }
}

impl rushdb_storage::resident::Resident for Graphs {
    type Key = GraphKey;
    type Value = ResidentGraph;
    const NAME: &'static str = "graph";
    const BUDGET: rushdb_storage::resident::Budget = rushdb_storage::resident::Budget::Graph;

    fn deps(
        &self,
        key: &GraphKey,
        _view: &ReadView,
    ) -> Result<Vec<rushdb_storage::resident::Dep>, rushdb_storage::StorageError> {
        Ok(vec![rushdb_storage::resident::Dep::Adjacency(key.tenant)])
    }

    fn follows(&self, key: &GraphKey) -> Option<rushdb_storage::resident::Dep> {
        Some(rushdb_storage::resident::Dep::Adjacency(key.tenant))
    }

    fn build(
        &self,
        key: &GraphKey,
        view: &ReadView,
        cx: &rushdb_storage::resident::BuildCx,
    ) -> Result<Option<ResidentGraph>, rushdb_storage::resident::BuildError> {
        let refused = std::cell::Cell::new(false);
        let built = ResidentGraph::build(
            view,
            key.tenant,
            key.rel_type.as_deref(),
            &|| Ok(()),
            &|bytes| {
                let fits = cx.admit(bytes).is_ok();
                refused.set(!fits);
                fits
            },
        );
        match built {
            Ok(graph) => Ok(Some(graph)),
            Err(_) if refused.get() => Err(rushdb_storage::resident::BuildError::Refused),
            Err(QueryError::Storage(error)) => Err(error.into()),
            Err(other) => Err(rushdb_storage::StorageError::InvalidRead(other.to_string()).into()),
        }
    }

    fn bytes(graph: &ResidentGraph) -> usize {
        graph.outgoing.bytes() + graph.incoming.bytes()
    }
}

/// Adjacency read from the store's `adj` rows: one key-only range scan per
/// record and direction. The rows it reads are rented toward a resident
/// graph when it is dropped.
pub(crate) struct StoreAdjacency {
    snap: QuerySnapshot,
    tenant: TenantId,
    rel_type: Option<String>,
    direction: Direction,
    rows: std::cell::Cell<u64>,
}

impl StoreAdjacency {
    fn scan(&self, outgoing: bool, node: u64, out: &mut Vec<(u64, u64)>) -> Result<(), QueryError> {
        let dir: &[u8] = if outgoing { b"out" } else { b"in" };
        let prefix = match self.rel_type.as_deref() {
            Some(rel_type) => {
                // `/` ends the type name, so a longer name sharing this
                // one's prefix is not read as this type.
                let mut prefix = rushdb_lmpg::reader::keys_ext::adj_prefix_typed(
                    self.tenant,
                    dir,
                    node,
                    rel_type,
                );
                prefix.push(b'/');
                prefix
            }
            None => rushdb_types::keys::key(self.tenant, &[b"adj", dir, &node.to_be_bytes()]),
        };
        let mut cursor = self
            .snap
            .scan(ScanBounds::prefix(&prefix), ScanProjection::Keys)?;
        // A range open costs about one row.
        let mut rows = 1u64;
        loop {
            let batch = cursor.next_batch(4_096, 1 << 20)?;
            for row in batch.rows {
                let (other, rel) = adjacency_tail(&row.key)?;
                out.push((other, rel));
                rows += 1;
            }
            if batch.done {
                break;
            }
        }
        self.rows.set(self.rows.get().saturating_add(rows));
        Ok(())
    }

    fn neighbours(
        &self,
        node: u64,
        forward: bool,
        out: &mut Vec<(u64, u64)>,
    ) -> Result<(), QueryError> {
        if self.direction == Direction::Both {
            return both_directions(node, out, |outgoing, out| self.scan(outgoing, node, out));
        }
        self.scan(row_directions(self.direction, forward)[0], node, out)
    }
}

impl Drop for StoreAdjacency {
    fn drop(&mut self) {
        let rows = self.rows.get();
        if rows == 0 {
            return;
        }
        if let Ok(build) = build_rows(&self.snap, self.tenant) {
            self.snap.residents().layer::<Graphs>().rent(
                &GraphKey::new(self.tenant, self.rel_type.as_deref()),
                &self.snap,
                rows,
                build,
            );
        }
    }
}

/// `(other, relationship ordinal)` from the `…/<other:8>/<rel:8>` tail of an
/// adjacency key.
fn adjacency_tail(key: &[u8]) -> Result<(u64, u64), QueryError> {
    let Some(tail) = key.len().checked_sub(17).map(|at| &key[at..]) else {
        return Err(rushdb_storage::StorageError::CorruptLog.into());
    };
    let other = u64::from_be_bytes(tail[..8].try_into().unwrap_or_default());
    let rel = u64::from_be_bytes(tail[9..17].try_into().unwrap_or_default());
    Ok((other, rel))
}

/// Every relationship of one type at one snapshot, in both directions,
/// sorted by record for lookup (compressed sparse rows).
#[derive(PartialEq)]
pub(crate) struct ResidentGraph {
    outgoing: Rows,
    incoming: Rows,
}

/// One direction: `edges[start[i]..start[i + 1]]` are the
/// `(neighbour, relationship)` pairs of `nodes[i]`.
#[derive(PartialEq)]
struct Rows {
    nodes: Vec<u64>,
    start: Vec<usize>,
    edges: Vec<(u64, u64)>,
}

impl Rows {
    /// From `(node, neighbour, relationship)` triples sorted by node.
    fn from_sorted(triples: &[(u64, u64, u64)]) -> Self {
        let mut rows = Rows {
            nodes: Vec::new(),
            start: Vec::new(),
            edges: Vec::with_capacity(triples.len()),
        };
        for &(node, other, rel) in triples {
            if rows.nodes.last() != Some(&node) {
                rows.nodes.push(node);
                rows.start.push(rows.edges.len());
            }
            rows.edges.push((other, rel));
        }
        rows.start.push(rows.edges.len());
        rows
    }

    fn of(&self, node: u64) -> &[(u64, u64)] {
        match self.nodes.binary_search(&node) {
            Ok(at) => &self.edges[self.start[at]..self.start[at + 1]],
            Err(_) => &[],
        }
    }

    fn bytes(&self) -> usize {
        self.nodes.len() * 8 + self.start.len() * 8 + self.edges.len() * 16
    }
}

impl ResidentGraph {
    /// The resident graph of `rel_type` (every type when `None`) at the
    /// view's snapshot: the resident one, or one built now from every
    /// outgoing adjacency row of the tenant and offered to the layer.
    pub(crate) fn keep(
        snap: &ReadView,
        tenant: TenantId,
        rel_type: Option<&str>,
        cancel: &dyn Fn() -> Result<(), QueryError>,
    ) -> Result<Arc<Self>, QueryError> {
        let key = GraphKey::new(tenant, rel_type);
        let layer = snap.residents().layer::<Graphs>();
        if let Some(graph) = layer.get(&key, snap) {
            return Ok(graph);
        }
        let graph = Arc::new(Self::build(snap, tenant, rel_type, cancel, &|_| true)?);
        layer.offer(key, snap, Arc::clone(&graph));
        Ok(graph)
    }

    /// Every relationship of `rel_type` at `snap`. `admit(bytes)` is asked
    /// as the rows grow; `false` stops the build (a resource-limit error).
    fn build(
        snap: &ReadView,
        tenant: TenantId,
        rel_type: Option<&str>,
        cancel: &dyn Fn() -> Result<(), QueryError>,
        admit: &dyn Fn(usize) -> bool,
    ) -> Result<Self, QueryError> {
        let prefix = rushdb_types::keys::key(tenant, &[b"adj", b"out", b""]);
        let mut cursor = snap.scan(ScanBounds::prefix(&prefix), ScanProjection::Keys)?;
        let mut triples: Vec<(u64, u64, u64)> = Vec::new();
        loop {
            cancel()?;
            let batch = cursor.next_batch(4_096, 1 << 20)?;
            for row in batch.rows {
                // `<source:8>/<type>/<target:8>/<rel:8>` after the prefix.
                let Some(rest) = row.key.strip_prefix(prefix.as_slice()) else {
                    continue;
                };
                if rest.len() < 8 + 1 + 1 + 18 {
                    return Err(rushdb_storage::StorageError::CorruptLog.into());
                }
                if rel_type.is_some_and(|wanted| wanted.as_bytes() != &rest[9..rest.len() - 18]) {
                    continue;
                }
                let source = u64::from_be_bytes(rest[..8].try_into().unwrap_or_default());
                let (target, rel) = adjacency_tail(rest)?;
                triples.push((source, target, rel));
            }
            // Both directions of every triple end up resident.
            if !admit(triples.len().saturating_mul(2 * 8 * 4)) {
                return Err(QueryError::ResourceLimit("graph exceeds its budget".into()));
            }
            if batch.done {
                break;
            }
        }
        triples.sort_unstable();
        let outgoing = Rows::from_sorted(&triples);
        for triple in &mut triples {
            *triple = (triple.1, triple.0, triple.2);
        }
        triples.sort_unstable();
        let incoming = Rows::from_sorted(&triples);
        Ok(Self { outgoing, incoming })
    }

    /// `(neighbour, relationship)` pairs of `node`'s outgoing (or incoming)
    /// relationships.
    pub(crate) fn edges(&self, node: u64, outgoing: bool) -> &[(u64, u64)] {
        if outgoing {
            self.outgoing.of(node)
        } else {
            self.incoming.of(node)
        }
    }

    /// Every record with an outgoing relationship in the graph, ascending.
    pub(crate) fn sources(&self) -> &[u64] {
        &self.outgoing.nodes
    }
}

#[cfg(test)]
mod tests {
    use rushdb_lmpg::plan::FieldChange;
    use rushdb_lmpg::{Lmpg, RecordRef, RelationshipRef};

    use super::*;

    fn edges(adjacency: &TypeAdjacency, node: u64, forward: bool) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        adjacency.neighbours(node, forward, &mut out).unwrap();
        out.sort_unstable();
        out
    }

    /// After every commit of random links, unlinks and record deletes, the
    /// adjacency a traversal opens (a base and its delta once the graph is
    /// resident) is the adjacency of a graph built from storage at that
    /// snapshot, for each type, the other type sharing its prefix, every
    /// type, and each direction; a view older than the base keeps its own.
    #[test]
    fn base_and_delta_match_a_graph_built_from_storage_at_every_commit() {
        let lmpg = Lmpg::new(
            Arc::new(rushdb_storage::Store::new_in_memory()),
            TenantId::from_ordinal(9),
        );
        let tenant = lmpg.tenant;
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % bound as u64).unwrap()
        };
        let mut alive: Vec<RecordRef> = (0..24)
            .map(|i| {
                lmpg.create_record(
                    "P",
                    None,
                    vec![("i".into(), FieldChange::Set(serde_json::json!(i)))],
                )
                .unwrap()
            })
            .collect();
        let ordinals: Vec<u64> = alive.iter().map(|record| record.ordinal).collect();
        let types = ["K", "KL"];
        let mut rels: Vec<RelationshipRef> = Vec::new();
        let link =
            |alive: &[RecordRef], rels: &mut Vec<RelationshipRef>, ty: &str, a: usize, b: usize| {
                if let Ok(rel) = lmpg.create_relationship(ty, alive[a], alive[b], vec![]) {
                    rels.push(rel);
                }
            };
        for _ in 0..48 {
            let (a, b, ty) = (next(alive.len()), next(alive.len()), types[next(2)]);
            link(&alive, &mut rels, ty, a, b);
        }
        let pinned = Arc::new(lmpg.store.read_view().unwrap());
        lmpg.create_relationship("K", alive[0], alive[1], vec![])
            .unwrap();
        let shapes = [Some("K"), Some("KL"), None];
        let snap = Arc::new(lmpg.store.read_view().unwrap());
        for rel_type in shapes {
            ResidentGraph::keep(&snap, tenant, rel_type, &|| Ok(())).unwrap();
        }
        let directions = [Direction::Outgoing, Direction::Incoming, Direction::Both];
        let same_at = |snap: &QuerySnapshot| -> usize {
            let mut based = 0;
            for rel_type in shapes {
                let built = Arc::new(
                    ResidentGraph::build(snap, tenant, rel_type, &|| Ok(()), &|_| true).unwrap(),
                );
                for direction in directions {
                    let opened = TypeAdjacency::open(snap, tenant, rel_type, direction);
                    based += usize::from(matches!(opened, TypeAdjacency::Based { .. }));
                    let reference = TypeAdjacency::Resident {
                        graph: Arc::clone(&built),
                        direction,
                    };
                    for &node in &ordinals {
                        for forward in [true, false] {
                            assert_eq!(
                                edges(&opened, node, forward),
                                edges(&reference, node, forward),
                                "{rel_type:?} {direction:?} node {node} forward {forward} at {}",
                                snap.commit_index()
                            );
                        }
                    }
                }
            }
            based
        };
        let mut based = 0;
        for round in 0..60 {
            match next(10) {
                0..=2 if !rels.is_empty() => {
                    // Gone already when a record delete took it along.
                    let rel = rels.swap_remove(next(rels.len()));
                    let _ = lmpg.delete_relationship(rel);
                }
                3 if round % 6 == 0 && alive.len() > 4 => {
                    let record = alive.swap_remove(next(alive.len()));
                    lmpg.delete_record(record).unwrap();
                }
                _ => {
                    let (a, b, ty) = (next(alive.len()), next(alive.len()), types[next(2)]);
                    link(&alive, &mut rels, ty, a, b);
                }
            }
            based += same_at(&Arc::new(lmpg.store.read_view().unwrap()));
        }
        // The view from before the base reads storage, at its own snapshot.
        assert_eq!(same_at(&pinned), 0);
        if rushdb_storage::resident::residents_enabled() {
            assert!(based > 0, "no traversal was answered from a base");
        }
    }
}
