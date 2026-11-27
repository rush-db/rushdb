//! Filter-aware walk of a frozen segment's graph for owner sets of middling
//! selectivity (ACORN-1 style).
//!
//! `usearch`'s filtered search walks through rejected nodes but measures a
//! distance to every node it reaches, admitted or not, so at selectivity `s`
//! it computes about `ef / s` distances and keeps only `ef`. This walk reads
//! the base layer's neighbour lists itself and measures only admitted nodes:
//! a rejected neighbour is a bridge, and its own neighbours are looked at in
//! its place (two hops), without a distance for the bridge.
//!
//! The upper layers are not walked here: an unfiltered search of a few
//! candidates descends them and seeds the base-layer walk near the query.
//! Seeds the filter rejects are bridges like any other.
//!
//! An owner set can admit several regions of the space that lie apart
//! (a filter correlated with the vectors), and the region nearest the
//! unfiltered seeds can fill the walk's breadth before any other is
//! reached. So once the walk ends, admitted nodes sampled across the key
//! range that beat what it kept restart it: every admitted region large
//! enough to be sampled has an entry point, and the result is never worse
//! than the walk's own.
//!
//! Distances during the walk come from the graph's own copy of each vector
//! (dequantized by `usearch`), so which candidates are gathered can differ
//! from an exact scan; every gathered candidate is reranked exactly by the
//! caller, so returned scores never do.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rushdb_types::occurrence::Similarity;

use crate::kernel::PreparedQuery;

/// Unfiltered candidates the upper-layer descent seeds the walk with.
const SEEDS: usize = 16;

/// Admitted nodes sampled across the key range as further seeds.
const SAMPLED_SEEDS: usize = 256;

/// Filter checks per sampled seed: the sample stops short of
/// [`SAMPLED_SEEDS`] when the owner set is sparser than this allows.
const SAMPLE_PROBES: usize = 64;

/// Most second-hop neighbours a bridge contributes, as a multiple of its
/// own neighbour count: bounds the work one rejected node can add.
const TWO_HOP_FANOUT: usize = 2;

/// What the walk knows about a key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    Unseen,
    /// Admitted and measured.
    Measured,
    /// Rejected; its neighbours were not looked at yet.
    Rejected,
    /// Rejected, and already used as a bridge.
    Bridged,
}

/// A measured key, ordered by score (higher is more similar).
#[derive(Clone, Copy)]
struct Scored {
    score: f32,
    key: u64,
}

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Scored {}

impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.key.cmp(&self.key))
    }
}

/// Work one walk did, for the search profile and the routing calibration.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalkStats {
    /// Distances computed (admitted nodes measured).
    pub measured: usize,
    /// Filter checks (each key is checked at most once).
    pub checked: usize,
    /// Rejected nodes used as bridges.
    pub bridged: usize,
}

struct Walk<'a> {
    index: &'a usearch::Index,
    prepared: PreparedQuery<'a>,
    admit: &'a dyn Fn(usize) -> bool,
    marks: Vec<Mark>,
    buffer: Vec<f32>,
    neighbours: Vec<u64>,
    second: Vec<u64>,
    /// Best-first frontier (max-heap by score).
    frontier: BinaryHeap<Scored>,
    /// Rejected keys a bridge reached, in the order reached: crossed
    /// further only when the frontier runs dry short of `breadth`.
    unbridged: std::collections::VecDeque<u64>,
    /// The best `breadth` measured so far (min-heap by score).
    best: BinaryHeap<std::cmp::Reverse<Scored>>,
    breadth: usize,
    stats: WalkStats,
}

impl Walk<'_> {
    fn mark(&self, key: u64) -> Mark {
        usize::try_from(key)
            .ok()
            .and_then(|key| self.marks.get(key).copied())
            .unwrap_or(Mark::Bridged)
    }

    fn set(&mut self, key: u64, mark: Mark) {
        if let Some(slot) = usize::try_from(key)
            .ok()
            .and_then(|key| self.marks.get_mut(key))
        {
            *slot = mark;
        }
    }

    /// The worst score `best` keeps, once it is full.
    fn bound(&self) -> Option<f32> {
        (self.best.len() >= self.breadth)
            .then(|| self.best.peek().map(|worst| worst.0.score))
            .flatten()
    }

    /// Measure an admitted key and keep it if it is among the best so far.
    fn measure(&mut self, key: u64) {
        self.set(key, Mark::Measured);
        let Ok(found) = self.index.get(key, self.buffer.as_mut_slice()) else {
            return;
        };
        if found == 0 {
            return;
        }
        self.stats.measured += 1;
        let score = self.prepared.score(&self.buffer);
        if !score.is_finite() {
            return;
        }
        if self.bound().is_some_and(|bound| score <= bound) {
            return;
        }
        let scored = Scored { score, key };
        self.frontier.push(scored);
        self.best.push(std::cmp::Reverse(scored));
        if self.best.len() > self.breadth {
            self.best.pop();
        }
    }

    /// Check an unseen key against the filter: measure it if admitted,
    /// else remember it as a possible bridge. `true` when it was rejected.
    fn visit(&mut self, key: u64) -> bool {
        self.stats.checked += 1;
        let admitted = usize::try_from(key).is_ok_and(|key| (self.admit)(key));
        if admitted {
            self.measure(key);
            false
        } else {
            self.set(key, Mark::Rejected);
            true
        }
    }

    fn load(&mut self, key: u64, second: bool) -> usize {
        let mut cursor = self.index.neighbors(key, 0);
        let total = cursor.total();
        let buffer = if second {
            &mut self.second
        } else {
            &mut self.neighbours
        };
        buffer.resize(total, 0);
        let read = cursor.drain_into(buffer);
        buffer.truncate(read);
        read
    }

    /// Measure admitted keys spread over `0..size`: in each of
    /// [`SAMPLED_SEEDS`] equal stretches, the first admitted key within
    /// [`SAMPLE_PROBES`] checks from a hashed point of the stretch (its
    /// start would favour whatever owner set lines up with the stretch
    /// size, as interleaved inserts do). Only a key that beats the walk's
    /// bound joins the frontier. A rejected key checked here is left
    /// unseen: marked, it would no longer bridge (a bridge only crosses to
    /// unseen keys), and a narrow walk would lose the paths it takes.
    fn sample(&mut self, size: usize) {
        let stretches = SAMPLED_SEEDS.min(size);
        for stretch in 0..stretches {
            let start = stretch * size / stretches;
            let len = (stretch + 1) * size / stretches - start;
            if len == 0 {
                continue;
            }
            let hashed = (stretch as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32;
            let from = usize::try_from(hashed).unwrap_or_default() % len;
            for at in (0..len.min(SAMPLE_PROBES)).map(|step| start + (from + step) % len) {
                let key = u64::try_from(at).unwrap_or(u64::MAX);
                if self.mark(key) != Mark::Unseen {
                    continue;
                }
                self.stats.checked += 1;
                if (self.admit)(at) {
                    self.measure(key);
                    break;
                }
            }
        }
    }

    /// Walk best-first from the frontier until it holds nothing better
    /// than the worst key kept.
    fn run(&mut self) {
        loop {
            while let Some(next) = self.frontier.pop() {
                if self.bound().is_some_and(|bound| next.score < bound) {
                    break;
                }
                self.expand(next.key);
            }
            if self.best.len() >= self.breadth {
                break;
            }
            // The admitted nodes reached are exhausted short of `breadth`:
            // the gaps between them are wider than two hops (a sparse or
            // anti-correlated owner set). Cross further through the
            // rejected nodes, nearest to the walk first, until admitted
            // ones turn up again or nothing is left to reach.
            let Some(key) = self.unbridged.pop_front() else {
                break;
            };
            if self.mark(key) == Mark::Rejected {
                self.bridge(key, usize::MAX);
            }
        }
    }

    /// Use a rejected key as a bridge: look at its unseen neighbours, up to
    /// the two-hop fan-out.
    fn bridge(&mut self, key: u64, cap: usize) {
        self.set(key, Mark::Bridged);
        self.stats.bridged += 1;
        let count = self.load(key, true);
        let mut taken = 0;
        for at in 0..count {
            if taken >= cap {
                break;
            }
            let next = self.second[at];
            if self.mark(next) == Mark::Unseen {
                taken += 1;
                if self.visit(next) {
                    self.unbridged.push_back(next);
                }
            }
        }
    }

    /// Expand a measured key: its admitted neighbours are measured, its
    /// rejected ones are bridges.
    fn expand(&mut self, key: u64) {
        let count = self.load(key, false);
        let cap = count.saturating_mul(TWO_HOP_FANOUT).max(1);
        let mut bridges = Vec::new();
        for at in 0..count {
            let next = self.neighbours[at];
            match self.mark(next) {
                Mark::Unseen => {
                    if self.visit(next) {
                        bridges.push(next);
                    }
                }
                Mark::Rejected => bridges.push(next),
                Mark::Measured | Mark::Bridged => {}
            }
        }
        for bridge in bridges {
            self.bridge(bridge, cap);
        }
    }
}

/// The keys of the best `breadth` admitted nodes the walk reaches in
/// `index` (keys are positions, as `FrozenSegment::build` assigns them),
/// best first, with the work it did.
pub(crate) fn gather(
    index: &usearch::Index,
    query: &[f32],
    similarity: Similarity,
    breadth: usize,
    admit: &dyn Fn(usize) -> bool,
) -> (Vec<usize>, WalkStats) {
    let size = index.size();
    if size == 0 || breadth == 0 {
        return (Vec::new(), WalkStats::default());
    }
    let mut walk = Walk {
        index,
        prepared: PreparedQuery::new(query, similarity),
        admit,
        marks: vec![Mark::Unseen; size],
        buffer: vec![0.0; index.dimensions()],
        neighbours: Vec::new(),
        second: Vec::new(),
        frontier: BinaryHeap::new(),
        unbridged: std::collections::VecDeque::new(),
        best: BinaryHeap::new(),
        breadth,
        stats: WalkStats::default(),
    };
    let seeds = index
        .search(query, SEEDS.min(size))
        .map_or_default(|matches| matches.keys);
    let mut bridges = Vec::new();
    for seed in seeds {
        if walk.mark(seed) == Mark::Unseen && walk.visit(seed) {
            bridges.push(seed);
        }
    }
    for seed in bridges {
        walk.bridge(seed, SEEDS.saturating_mul(TWO_HOP_FANOUT));
    }
    walk.run();
    // Then from the sampled keys that beat what the walk kept: it only
    // gains (its `best` is the best of more measured keys), and an
    // admitted region the seeds never reached gets walked.
    walk.sample(size);
    walk.run();
    let stats = walk.stats;
    let mut best: Vec<Scored> = walk.best.into_iter().map(|kept| kept.0).collect();
    best.sort_unstable_by(|a, b| b.cmp(a));
    let keys: Vec<usize> = best
        .into_iter()
        .filter_map(|scored| usize::try_from(scored.key).ok())
        .collect();
    (keys, stats)
}
