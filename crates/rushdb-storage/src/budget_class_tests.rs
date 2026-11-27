//! Budget classes (revamp 8): retained bytes give way, least recently used
//! first across caches, before a commit or a request is refused.

use super::*;
use std::collections::VecDeque;

/// A retained cache of reservations, least recently used first.
struct Lru {
    budget: ByteBudget,
    entries: Mutex<VecDeque<(u64, ByteReservation)>>,
}

impl Lru {
    fn new(budget: &ByteBudget) -> Arc<Self> {
        let lru = Arc::new(Self {
            budget: budget.clone(),
            entries: Mutex::new(VecDeque::new()),
        });
        let evictor: Arc<dyn Evictor> = lru.clone();
        budget.register_evictor(Arc::downgrade(&evictor));
        lru
    }

    fn fill(&self, bytes: usize) -> bool {
        let Ok(reservation) = self.budget.try_reserve(bytes) else {
            return false;
        };
        let mut entries = self.entries.lock().unwrap();
        entries.push_back((next_use(), reservation));
        true
    }

    fn bytes(&self) -> usize {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .map(|(_, reservation)| reservation.bytes())
            .sum()
    }
}

impl Evictor for Lru {
    fn oldest_use(&self) -> Option<u64> {
        self.entries
            .try_lock()
            .ok()?
            .front()
            .map(|(stamp, _)| *stamp)
    }

    fn evict_oldest(&self) -> usize {
        let Ok(mut entries) = self.entries.try_lock() else {
            return 0;
        };
        entries
            .pop_front()
            .map_or(0, |(_, reservation)| reservation.bytes())
    }
}

/// A root of `limit` with a retained child and a commit child that take
/// all of it (no headroom), and two caches on the retained child.
fn tree(limit: usize) -> (ByteBudget, ByteBudget, Arc<Lru>, Arc<Lru>) {
    let root = ByteBudget::new("root", limit).unwrap();
    let retained = root
        .child_leaving("cache", limit, 0, BudgetClass::Retained)
        .unwrap();
    let commit = root.child("staging", limit).unwrap();
    let (a, b) = (Lru::new(&retained), Lru::new(&retained));
    (root, commit, a, b)
}

#[test]
fn a_commit_short_at_the_root_evicts_retained_entries_oldest_first() {
    let (root, commit, a, b) = tree(100);
    assert!(a.fill(30) && b.fill(30) && a.fill(30));
    assert_eq!(root.snapshot().used, 90);

    // 40 needs 30 more: a's first entry is the oldest across both caches.
    let held = commit.try_reserve(40).unwrap();
    assert_eq!((a.bytes(), b.bytes()), (30, 30));
    let classes = |class| root.class_snapshot(class);
    assert_eq!(classes(BudgetClass::Commit).used, 40);
    assert_eq!(classes(BudgetClass::Retained).used, 60);
    assert_eq!(classes(BudgetClass::Commit).evicted_for, 30);

    // Growing the reservation evicts the next oldest, b's entry.
    let mut held = held;
    held.resize(70).unwrap();
    assert_eq!((a.bytes(), b.bytes()), (30, 0));
    assert_eq!(classes(BudgetClass::Commit).refused, 0);
}

#[test]
fn a_commit_over_its_own_limit_or_the_whole_root_evicts_nothing() {
    let root = ByteBudget::new("root", 100).unwrap();
    let retained = root
        .child_leaving("cache", 100, 0, BudgetClass::Retained)
        .unwrap();
    let staging = root.child("staging", 20).unwrap();
    let cache = Lru::new(&retained);
    assert!(cache.fill(60));
    // Its own limit refuses: evicting cannot help.
    assert!(staging.try_reserve(30).is_err());
    assert_eq!(cache.bytes(), 60);
    // More than the root holds even with every retained byte evicted.
    let commit = root.child("work", 100).unwrap();
    let _taken = commit.try_reserve(30).unwrap();
    assert!(commit.try_reserve(80).is_err());
    assert_eq!(cache.bytes(), 60, "a refusal keeps the caches");
    assert_eq!(root.class_snapshot(BudgetClass::Commit).refused, 2);
}

#[test]
fn retained_growth_never_evicts_another_cache() {
    let (root, _commit, a, b) = tree(100);
    assert!(a.fill(60) && b.fill(40));
    assert!(!b.fill(10), "the root is full and b may not evict a");
    assert_eq!((a.bytes(), b.bytes()), (60, 40));
    assert_eq!(root.class_snapshot(BudgetClass::Retained).refused, 1);
}

#[test]
fn a_cache_in_use_is_skipped_instead_of_waited_for() {
    let (_root, commit, a, b) = tree(100);
    assert!(a.fill(50) && b.fill(50));
    let busy = a.entries.lock().unwrap();
    // a is older but locked (as by the thread asking for room): b gives way.
    let _held = commit.try_reserve(50).unwrap();
    drop(busy);
    assert_eq!((a.bytes(), b.bytes()), (50, 0));
}

#[test]
fn a_queued_request_makes_room_before_it_waits() {
    let root = ByteBudget::new("root", 100).unwrap();
    let retained = root
        .child_leaving("cache", 100, 0, BudgetClass::Retained)
        .unwrap();
    let phase = root
        .child_leaving("phase", 100, 10, BudgetClass::Request)
        .unwrap();
    let cache = Lru::new(&retained);
    assert!(cache.fill(50) && cache.fill(50));
    let gate = FairAdmission::new(phase);
    let never = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 40 plus the request headroom of 10: the older entry is enough.
    let token = gate.acquire(40, now_ms() + 1_000, &never).unwrap();
    assert_eq!(token.bytes(), 40);
    assert_eq!(cache.bytes(), 50);
    assert_eq!(root.class_snapshot(BudgetClass::Request).evicted_for, 50);
    // 20 more: the other entry gives way too.
    let more = gate.acquire(20, now_ms() + 1_000, &never).unwrap();
    assert_eq!((more.bytes(), cache.bytes()), (20, 0));
}

/// xorshift64*: deterministic per seed, no dependency.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        usize::try_from(self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n).unwrap()
    }
}

#[test]
fn random_sequences_never_refuse_work_that_fits_beside_other_work_while_retained_bytes_remain() {
    const LIMIT: usize = 1_000;
    const HEADROOM: usize = 50;
    for seed in 1..=200u64 {
        let root = ByteBudget::new("root", LIMIT).unwrap();
        let retained = root
            .child_leaving("cache", LIMIT, HEADROOM, BudgetClass::Retained)
            .unwrap();
        let commit = root.child("staging", LIMIT).unwrap();
        let request = root
            .child_leaving("phase", LIMIT, HEADROOM, BudgetClass::Request)
            .unwrap();
        let caches = [
            Lru::new(&retained),
            Lru::new(&retained),
            Lru::new(&retained),
        ];
        let mut held: Vec<ByteReservation> = Vec::new();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for step in 0..400 {
            let work_used = |class| root.class_snapshot(class).used;
            let work = work_used(BudgetClass::Commit) + work_used(BudgetClass::Request);
            let retained_bytes = work_used(BudgetClass::Retained);
            match rng.below(10) {
                0..=3 => {
                    let _ = caches[rng.below(3)].fill(1 + rng.below(80));
                }
                4..=5 => {
                    let bytes = 1 + rng.below(120);
                    match commit.try_reserve(bytes) {
                        Ok(reservation) => held.push(reservation),
                        Err(_) => assert!(
                            bytes > LIMIT - work,
                            "seed {seed} step {step}: a commit of {bytes} refused with \
                             {retained_bytes} retained bytes and {work} bytes of work"
                        ),
                    }
                }
                6 => {
                    let bytes = 1 + rng.below(120);
                    match request.try_reserve(bytes) {
                        Ok(reservation) => held.push(reservation),
                        Err(_) => assert!(
                            bytes + HEADROOM > LIMIT - work,
                            "seed {seed} step {step}: a request of {bytes} refused with \
                             {retained_bytes} retained bytes and {work} bytes of work"
                        ),
                    }
                }
                _ => {
                    if !held.is_empty() {
                        let at = rng.below(held.len() as u64);
                        held.swap_remove(at);
                    }
                }
            }
            assert!(root.snapshot().used <= LIMIT);
        }
        drop(held);
        drop(caches);
        assert_eq!(root.snapshot().used, 0, "seed {seed}");
        for class in BudgetClass::ALL {
            assert_eq!(root.class_snapshot(class).used, 0, "seed {seed} {class:?}");
        }
    }
}
