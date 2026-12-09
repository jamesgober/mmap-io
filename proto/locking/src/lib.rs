//! Range-lock candidates for the mmap-io 2.0 `MmapMut` (design step D1).
//!
//! Each candidate guards byte ranges of one mapping: a read lock lets the
//! holder form `&[u8]` over its range, a write lock `&mut [u8]`. They are
//! compared by `src/main.rs` on the same workload and checked by the same
//! stress test (`tests` below). See `.dev/2.0/LOCKING.md` and
//! `.dev/2.0/REVIEW-2026-12.md` (R1) for why each one exists.
//!
//! | Candidate | Read fast path writes | Source |
//! |-----------|-----------------------|--------|
//! | [`NoLock`] | nothing (floor; unsound for writers) | |
//! | [`Global`] | one shared word (`parking_lot` `read_recursive`) | 1.x today |
//! | [`StdGlobal`] | one shared word (`std::sync::RwLock`) | |
//! | [`Stripes`] | the stripe word(s) it covers (packed, 16 per line) | LOCKING.md 4.3 |
//! | [`StripesPadded`] | the stripe word(s), one per cache line | LOCKING.md 4.3, no false sharing |
//! | [`Slots`] | the thread's own slot line only | REVIEW R1 (biased reader slots) |
//! | [`GroupedSlots`] | own slot line in the stripe's group | R1, iteration 2 |
//! | [`Bravo`] | own slot line while the stripe is read-biased | R1, iteration 3 (BRAVO per stripe) |
//!
//! Not production code: no recursion handling for readers while a writer
//! waits (documented per type), no parking (bounded spin, then yield).

use std::cell::Cell;
// The thread counter is bookkeeping, not part of any protocol: always std.
use std::sync::atomic::AtomicUsize;

// Under `--cfg loom` the protocol's atomics are loom's, so the model
// checker explores every interleaving of them (tests/loom.rs).
#[cfg(loom)]
use loom::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Stripe size: 64 KiB (LOCKING.md 4.3).
pub const STRIPE_SHIFT: u32 = 16;

/// Stripes `[first, end)` covered by `len > 0` bytes at `start`.
#[inline]
#[must_use]
pub fn stripes_of(start: usize, len: usize) -> (usize, usize) {
    debug_assert!(len > 0);
    (
        start >> STRIPE_SHIFT,
        ((start + len - 1) >> STRIPE_SHIFT) + 1,
    )
}

/// A lock over byte ranges of a buffer of `len` bytes.
pub trait RangeLock: Send + Sync {
    /// Held while a reader may read its range.
    type Read<'a>
    where
        Self: 'a;
    /// Held while a writer may write its range.
    type Write<'a>
    where
        Self: 'a;
    /// Name in result tables.
    const NAME: &'static str;
    /// Whether the candidate actually excludes writers (the stress test
    /// skips the floor).
    const SOUND: bool = true;
    fn new(len: usize) -> Self;
    fn read(&self, start: usize, len: usize) -> Self::Read<'_>;
    fn write(&self, start: usize, len: usize) -> Self::Write<'_>;
}

/// Orderings of the reader-slot handshake (Dekker: each side stores to
/// its own location, then loads the other's; at least one must see the
/// other). Two forms, both correct under the C++20 model:
///
/// - **Production:** the store is a `SeqCst` RMW and the load a `SeqCst`
///   load, with no fence. All four accesses are in the single total
///   order of `SeqCst` operations, which forbids both loads missing
///   (the store-buffering litmus test). On x86 the RMW is a `lock`ed
///   instruction, already a full barrier, so this costs nothing extra;
///   a `fence(SeqCst)` would add an `mfence` (D1 run 2: 1.8x slower
///   fast path). crossbeam-epoch makes the same substitution.
/// - **Under loom:** loom models `SeqCst` accesses as acquire/release
///   only (a documented limitation) and would report a false race, so
///   the models use the fenced form: relaxed RMW, `fence(SeqCst)`,
///   acquire load, which loom checks exactly.
///
/// The models therefore check the fenced form; the production form is
/// the same protocol with the fence folded into the accesses.
#[cfg(not(loom))]
mod hs {
    use super::Ordering;
    /// Reader publishes its slot.
    pub const PUBLISH: Ordering = Ordering::SeqCst;
    /// Writer takes a stripe.
    pub const TAKE: Ordering = Ordering::SeqCst;
    /// Either side loads the other's location.
    pub const CHECK: Ordering = Ordering::SeqCst;
    #[inline(always)]
    pub fn handshake() {}
}

#[cfg(loom)]
mod hs {
    use super::{fence, Ordering};
    pub const PUBLISH: Ordering = Ordering::Relaxed;
    pub const TAKE: Ordering = Ordering::Acquire;
    pub const CHECK: Ordering = Ordering::Acquire;
    #[inline]
    pub fn handshake() {
        fence(Ordering::SeqCst);
    }
}

/// Spin briefly, then yield. Prototype only: production code parks.
struct Backoff(u32);

impl Backoff {
    #[inline]
    fn new() -> Self {
        Self(0)
    }
    /// Under loom: yield; after 50 waits stop exploring this execution;
    /// after 5,000 fail loudly, naming the loop.
    ///
    /// Why: loom may let a spinning plain load return a stale value
    /// forever (the C++ model promises visibility only "in a reasonable
    /// amount of time"; cache coherence rules it out on real hardware).
    /// Found 2026-12-09 in `bravo_two_readers_and_a_writer` at bound 2:
    /// both readers had published and cleared their slots (counted
    /// outside the model), yet the writer still read one as set, and the
    /// search ran 56 minutes into loom's branch cap. `skip_branch` ends
    /// the exploration of such an execution; the rest of it still runs,
    /// on loom's default schedule and latest values, with every access
    /// still checked for races. A real deadlock still spins there, and
    /// hits the panic with the loop's location.
    #[cfg(loom)]
    #[track_caller]
    #[inline]
    fn snooze(&mut self) {
        self.0 += 1;
        if self.0 == 50 {
            loom::skip_branch();
        }
        if self.0 > 5_000 {
            panic!(
                "spin loop at {} waited 5,000 times: deadlock",
                std::panic::Location::caller()
            );
        }
        loom::thread::yield_now();
    }
    #[cfg(not(loom))]
    #[inline]
    fn snooze(&mut self) {
        if self.0 < 7 {
            for _ in 0..(1u32 << self.0) {
                std::hint::spin_loop();
            }
            self.0 += 1;
        } else {
            std::thread::yield_now();
        }
    }
}

// ---------------------------------------------------------------- floor

/// No lock at all: the cost floor. Unsound with writers.
pub struct NoLock;

impl RangeLock for NoLock {
    type Read<'a> = ();
    type Write<'a> = ();
    const NAME: &'static str = "none (floor)";
    const SOUND: bool = false;
    fn new(_: usize) -> Self {
        Self
    }
    #[inline]
    fn read(&self, _: usize, _: usize) {}
    #[inline]
    fn write(&self, _: usize, _: usize) {}
}

// --------------------------------------------------------- global locks

/// One reader-writer lock for the whole mapping, as in 1.x
/// (`parking_lot::RwLock`, readers use `read_recursive`).
#[cfg(not(loom))]
pub struct Global(parking_lot::RwLock<()>);

#[cfg(not(loom))]
impl RangeLock for Global {
    type Read<'a> = parking_lot::RwLockReadGuard<'a, ()>;
    type Write<'a> = parking_lot::RwLockWriteGuard<'a, ()>;
    const NAME: &'static str = "global parking_lot (1.x)";
    fn new(_: usize) -> Self {
        Self(parking_lot::RwLock::new(()))
    }
    #[inline]
    fn read(&self, _: usize, _: usize) -> Self::Read<'_> {
        self.0.read_recursive()
    }
    #[inline]
    fn write(&self, _: usize, _: usize) -> Self::Write<'_> {
        self.0.write()
    }
}

/// One `std::sync::RwLock` for the whole mapping.
#[cfg(not(loom))]
pub struct StdGlobal(std::sync::RwLock<()>);

#[cfg(not(loom))]
impl RangeLock for StdGlobal {
    type Read<'a> = std::sync::RwLockReadGuard<'a, ()>;
    type Write<'a> = std::sync::RwLockWriteGuard<'a, ()>;
    const NAME: &'static str = "global std::sync::RwLock";
    fn new(_: usize) -> Self {
        Self(std::sync::RwLock::new(()))
    }
    #[inline]
    fn read(&self, _: usize, _: usize) -> Self::Read<'_> {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[inline]
    fn write(&self, _: usize, _: usize) -> Self::Write<'_> {
        self.0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// ---------------------------------------------------------- stripe words

/// Writer holds the stripe.
const X: u32 = 1 << 31;
/// A writer waits for the stripe: new readers stay out (no writer
/// starvation).
const W: u32 = 1 << 30;
/// Reader count.
const COUNT: u32 = W - 1;

/// Cache-line padding (128 bytes: two lines, against the adjacent-line
/// prefetcher on x86).
#[repr(align(128))]
pub struct Padded<T>(pub T);

/// Storage of one stripe word.
pub trait Word: Send + Sync {
    fn zero() -> Self;
    fn get(&self) -> &AtomicU32;
}

impl Word for AtomicU32 {
    fn zero() -> Self {
        AtomicU32::new(0)
    }
    #[inline]
    fn get(&self) -> &AtomicU32 {
        self
    }
}

impl Word for Padded<AtomicU32> {
    fn zero() -> Self {
        Padded(AtomicU32::new(0))
    }
    #[inline]
    fn get(&self) -> &AtomicU32 {
        &self.0
    }
}

/// One word per stripe: `X` | `W` | reader count. Readers increment the
/// count of every stripe they cover, in ascending order (so two
/// multi-stripe acquirers cannot deadlock); writers set `W`, wait for the
/// count to drain, then take `X`.
///
/// A thread that holds a read lock and asks for another read lock of the
/// same stripe while a writer waits deadlocks (the writer's `W` keeps it
/// out). Production code needs the recursion rule from LOCKING.md L3.
pub struct StripeTable<S: Word> {
    words: Box<[S]>,
}

impl<S: Word> StripeTable<S> {
    fn new(len: usize) -> Self {
        let n = (len >> STRIPE_SHIFT).max(1) + 1;
        Self {
            words: (0..n).map(|_| S::zero()).collect(),
        }
    }

    #[inline]
    fn word(&self, i: usize) -> &AtomicU32 {
        self.words[i].get()
    }

    #[inline]
    fn read_lock(&self, a: usize, b: usize) {
        for i in a..b {
            let w = self.word(i);
            let mut backoff = Backoff::new();
            loop {
                let v = w.load(Ordering::Relaxed);
                if v & (X | W) == 0 {
                    if w.compare_exchange_weak(v, v + 1, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                } else {
                    backoff.snooze();
                }
            }
        }
    }

    #[inline]
    fn read_unlock(&self, a: usize, b: usize) {
        for i in a..b {
            self.word(i).fetch_sub(1, Ordering::Release);
        }
    }

    #[inline]
    fn write_lock(&self, a: usize, b: usize, take: Ordering) {
        for i in a..b {
            let w = self.word(i);
            let mut backoff = Backoff::new();
            loop {
                let v = w.load(Ordering::Relaxed);
                if v & (X | COUNT) == 0 {
                    // Free, or only our (or another writer's) W: take it.
                    if w.compare_exchange_weak(v, X, take, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                } else if v & (X | W) == 0 {
                    // Readers inside: announce the wait so no new reader
                    // enters, then wait for them to drain.
                    let _ = w.compare_exchange_weak(v, v | W, Ordering::Relaxed, Ordering::Relaxed);
                } else {
                    backoff.snooze();
                }
            }
        }
    }

    #[inline]
    fn write_unlock(&self, a: usize, b: usize) {
        for i in a..b {
            self.word(i).store(0, Ordering::Release);
        }
    }
}

/// Read guard of a stripe table.
pub struct StripeRead<'a, S: Word> {
    table: &'a StripeTable<S>,
    a: usize,
    b: usize,
}

impl<S: Word> Drop for StripeRead<'_, S> {
    #[inline]
    fn drop(&mut self) {
        self.table.read_unlock(self.a, self.b);
    }
}

/// Write guard of a stripe table.
pub struct StripeWrite<'a, S: Word> {
    table: &'a StripeTable<S>,
    a: usize,
    b: usize,
}

impl<S: Word> Drop for StripeWrite<'_, S> {
    #[inline]
    fn drop(&mut self) {
        self.table.write_unlock(self.a, self.b);
    }
}

/// Stripe words packed 16 to a 64-byte line (LOCKING.md 4.3 as written).
pub struct Stripes(StripeTable<AtomicU32>);

impl RangeLock for Stripes {
    type Read<'a> = StripeRead<'a, AtomicU32>;
    type Write<'a> = StripeWrite<'a, AtomicU32>;
    const NAME: &'static str = "stripes, packed (LOCKING 4.3)";
    fn new(len: usize) -> Self {
        Self(StripeTable::new(len))
    }
    #[inline]
    fn read(&self, start: usize, len: usize) -> Self::Read<'_> {
        let (a, b) = stripes_of(start, len);
        self.0.read_lock(a, b);
        StripeRead {
            table: &self.0,
            a,
            b,
        }
    }
    #[inline]
    fn write(&self, start: usize, len: usize) -> Self::Write<'_> {
        let (a, b) = stripes_of(start, len);
        self.0.write_lock(a, b, Ordering::Acquire);
        StripeWrite {
            table: &self.0,
            a,
            b,
        }
    }
}

/// Stripe words one per 128-byte block: no false sharing between
/// stripes, 32x the table memory.
pub struct StripesPadded(StripeTable<Padded<AtomicU32>>);

impl RangeLock for StripesPadded {
    type Read<'a> = StripeRead<'a, Padded<AtomicU32>>;
    type Write<'a> = StripeWrite<'a, Padded<AtomicU32>>;
    const NAME: &'static str = "stripes, padded";
    fn new(len: usize) -> Self {
        Self(StripeTable::new(len))
    }
    #[inline]
    fn read(&self, start: usize, len: usize) -> Self::Read<'_> {
        let (a, b) = stripes_of(start, len);
        self.0.read_lock(a, b);
        StripeRead {
            table: &self.0,
            a,
            b,
        }
    }
    #[inline]
    fn write(&self, start: usize, len: usize) -> Self::Write<'_> {
        let (a, b) = stripes_of(start, len);
        self.0.write_lock(a, b, Ordering::Acquire);
        StripeWrite {
            table: &self.0,
            a,
            b,
        }
    }
}

// ------------------------------------------------------- reader slots

/// Reader slots per mapping (4 under loom, to keep the model small).
pub const SLOTS: usize = if cfg!(loom) { 4 } else { 64 };
/// Slots a reader tries before falling back to the stripe count.
const PROBES: usize = 4;

static NEXT_THREAD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_INDEX: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// A small per-thread number, assigned on first use.
#[inline]
fn thread_index() -> usize {
    THREAD_INDEX.with(|c| {
        let v = c.get();
        if v != usize::MAX {
            return v;
        }
        let n = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
        c.set(n);
        n
    })
}

/// Stripe range `[a, b)` as a non-zero slot value (`b >= 1`).
#[inline]
fn encode(a: usize, b: usize) -> u64 {
    ((b as u64) << 32) | a as u64
}

#[inline]
fn overlaps(slot: u64, a: usize, b: usize) -> bool {
    let sa = (slot & 0xFFFF_FFFF) as usize;
    let sb = (slot >> 32) as usize;
    sa < b && a < sb
}

/// Biased reader slots (REVIEW R1; BRAVO, Dice and Kogan, USENIX ATC
/// 2019). A reader publishes its stripe range in a slot of its own (one
/// per 128-byte block, picked by thread), then checks that no writer
/// holds or waits on those stripes: one RMW on a line no other core is
/// writing, and plain loads of stripe words that only writers modify. A
/// writer takes the stripes as in [`Stripes`] (so slow-path readers and
/// other writers are excluded the usual way), then waits until no slot
/// overlaps its range.
///
/// Why it is sound: each side stores to its own location (reader: slot;
/// writer: stripe word), then loads the other's, with the ordering
/// described at `hs`: in every execution at least one side sees the
/// other, so either the reader backs off or the writer waits. The loads
/// acquire, so a reader that sees the stripe free, or a writer that sees
/// a slot cleared, also sees the data the other side wrote.
pub struct Slots {
    slots: Box<[Padded<AtomicU64>]>,
    stripes: StripeTable<AtomicU32>,
}

/// Read guard of [`Slots`].
pub enum SlotRead<'a> {
    Fast { lock: &'a Slots, slot: usize },
    Slow { lock: &'a Slots, a: usize, b: usize },
}

impl Drop for SlotRead<'_> {
    #[inline]
    fn drop(&mut self) {
        match *self {
            SlotRead::Fast { lock, slot } => lock.slots[slot].0.store(0, Ordering::Release),
            SlotRead::Slow { lock, a, b } => lock.stripes.read_unlock(a, b),
        }
    }
}

impl Slots {
    #[inline]
    fn writers_clear(&self, a: usize, b: usize) -> bool {
        (a..b).all(|i| self.stripes.word(i).load(hs::CHECK) & (X | W) == 0)
    }
}

impl RangeLock for Slots {
    type Read<'a> = SlotRead<'a>;
    type Write<'a> = StripeWrite<'a, AtomicU32>;
    const NAME: &'static str = "reader slots (REVIEW R1)";
    fn new(len: usize) -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Padded(AtomicU64::new(0))).collect(),
            stripes: StripeTable::new(len),
        }
    }

    #[inline]
    fn read(&self, start: usize, len: usize) -> Self::Read<'_> {
        let (a, b) = stripes_of(start, len);
        let value = encode(a, b);
        let home = thread_index() % SLOTS;
        for probe in 0..PROBES {
            let i = (home + probe) % SLOTS;
            let slot = &self.slots[i].0;
            if slot.load(Ordering::Relaxed) == 0
                && slot
                    .compare_exchange(0, value, hs::PUBLISH, Ordering::Relaxed)
                    .is_ok()
            {
                hs::handshake();
                if self.writers_clear(a, b) {
                    return SlotRead::Fast {
                        lock: self,
                        slot: i,
                    };
                }
                slot.store(0, Ordering::Release);
                break;
            }
        }
        self.stripes.read_lock(a, b);
        SlotRead::Slow { lock: self, a, b }
    }

    #[inline]
    fn write(&self, start: usize, len: usize) -> Self::Write<'_> {
        let (a, b) = stripes_of(start, len);
        self.stripes.write_lock(a, b, hs::TAKE);
        // Dekker handshake with fast readers: see `Slots`.
        hs::handshake();
        for s in self.slots.iter() {
            let mut backoff = Backoff::new();
            while overlaps(s.0.load(hs::CHECK), a, b) {
                backoff.snooze();
            }
        }
        StripeWrite {
            table: &self.stripes,
            a,
            b,
        }
    }
}

// ------------------------------------------------ grouped reader slots

/// Stripe groups for [`GroupedSlots`] (stripe `s` is in group `s % GROUPS`).
pub const GROUPS: usize = if cfg!(loom) { 2 } else { 16 };
/// Slots per group: at least the core count of the machines we target,
/// so each thread of a hot stripe has a line of its own.
pub const GROUP_SLOTS: usize = if cfg!(loom) { 2 } else { 32 };

/// Reader slots sharded by stripe group (iteration 2 of REVIEW R1, after
/// `Slots` measured a 64-slot scan per write: 45 M writes/s single
/// thread, and 1 M/s for a writer next to 32 busy readers).
///
/// A reader of a single stripe `s` publishes in group `s % GROUPS`; a
/// writer scans only the groups of the stripes it takes. Readers of
/// other stripes write lines in other groups, so a writer's scan touches
/// lines nobody is modifying. A read that spans two or more stripes takes
/// the stripe counts (slow path): a fast reader is only ever visible in
/// the group of its one stripe, which is the group the writer of that
/// stripe scans. Same handshake as [`Slots`] otherwise.
pub struct GroupedSlots {
    slots: Box<[Padded<AtomicU64>]>,
    stripes: StripeTable<AtomicU32>,
}

/// Read guard of [`GroupedSlots`].
pub enum GroupedRead<'a> {
    Fast {
        lock: &'a GroupedSlots,
        slot: usize,
    },
    Slow {
        lock: &'a GroupedSlots,
        a: usize,
        b: usize,
    },
}

impl Drop for GroupedRead<'_> {
    #[inline]
    fn drop(&mut self) {
        match *self {
            GroupedRead::Fast { lock, slot } => lock.slots[slot].0.store(0, Ordering::Release),
            GroupedRead::Slow { lock, a, b } => lock.stripes.read_unlock(a, b),
        }
    }
}

impl RangeLock for GroupedSlots {
    type Read<'a> = GroupedRead<'a>;
    type Write<'a> = StripeWrite<'a, AtomicU32>;
    const NAME: &'static str = "reader slots, grouped by stripe";
    fn new(len: usize) -> Self {
        Self {
            slots: (0..GROUPS * GROUP_SLOTS)
                .map(|_| Padded(AtomicU64::new(0)))
                .collect(),
            stripes: StripeTable::new(len),
        }
    }

    #[inline]
    fn read(&self, start: usize, len: usize) -> Self::Read<'_> {
        let (a, b) = stripes_of(start, len);
        if b == a + 1 {
            let group = (a % GROUPS) * GROUP_SLOTS;
            let home = thread_index() % GROUP_SLOTS;
            let value = encode(a, b);
            for probe in 0..PROBES.min(GROUP_SLOTS) {
                let i = group + (home + probe) % GROUP_SLOTS;
                let slot = &self.slots[i].0;
                if slot.load(Ordering::Relaxed) == 0
                    && slot
                        .compare_exchange(0, value, hs::PUBLISH, Ordering::Relaxed)
                        .is_ok()
                {
                    hs::handshake();
                    if self.stripes.word(a).load(hs::CHECK) & (X | W) == 0 {
                        return GroupedRead::Fast {
                            lock: self,
                            slot: i,
                        };
                    }
                    slot.store(0, Ordering::Release);
                    break;
                }
            }
        }
        self.stripes.read_lock(a, b);
        GroupedRead::Slow { lock: self, a, b }
    }

    #[inline]
    fn write(&self, start: usize, len: usize) -> Self::Write<'_> {
        let (a, b) = stripes_of(start, len);
        self.stripes.write_lock(a, b, hs::TAKE);
        // Dekker handshake with fast readers: see `Slots`.
        hs::handshake();
        // Each group once, even when the range covers more stripes than
        // there are groups.
        for g in a..b.min(a + GROUPS) {
            let base = (g % GROUPS) * GROUP_SLOTS;
            for s in &self.slots[base..base + GROUP_SLOTS] {
                let mut backoff = Backoff::new();
                while overlaps(s.0.load(hs::CHECK), a, b) {
                    backoff.snooze();
                }
            }
        }
        StripeWrite {
            table: &self.stripes,
            a,
            b,
        }
    }
}

// ------------------------------------------------- biased stripes (BRAVO)

/// Readers may take the slot fast path on this stripe.
const B: u32 = 1 << 29;
/// Reader count of a [`Bravo`] stripe word.
const BCOUNT: u32 = B - 1;
/// A writer that revoked the bias keeps it off for this many times the
/// revocation cost (BRAVO's N = 9: revocation is at most ~10% of a
/// writer's time).
const INHIBIT_FACTOR: u64 = 9;

/// One stripe of [`Bravo`]: its word and the time before which readers
/// may not re-enable the bias. One per 128-byte block (no false sharing
/// between stripes).
#[repr(align(128))]
pub struct BiasedStripe {
    word: AtomicU32,
    inhibit_until: AtomicU64,
}

/// Nanoseconds since the first call (monotonic). Not modeled by loom, so
/// unused under it.
#[cfg(not(loom))]
fn now_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// Biased stripes with reader slots: BRAVO (Dice and Kogan, USENIX ATC
/// 2019) applied per stripe. Iteration 3 of REVIEW R1, after [`Slots`]
/// and [`GroupedSlots`] measured the cost of scanning slots on every
/// write.
///
/// Each stripe word carries `X` (writer holds), `W` (writer waits), `B`
/// (bias: fast readers allowed) and a reader count.
///
/// - **Fast read.** If `B` is set and no writer holds or waits: publish
///   the stripe range in a slot of the thread's own, handshake (`hs`),
///   re-check the word. Writes one line no other core writes.
/// - **Slow read.** Count in the stripe word, as [`StripesPadded`]. If
///   the bias is off and its inhibit time has passed, turn it back on.
/// - **Write.** Take `X` in each stripe word, which also clears `B`. If
///   any word had `B`, this writer revokes the bias: handshake (`hs`),
///   wait for overlapping slots to empty, then inhibit the bias for
///   `INHIBIT_FACTOR` times what that cost. A writer of a stripe whose
///   bias is already off does no scan at all.
///
/// Why a writer that saw no `B` needs no scan: a reader is on the fast
/// path only if its re-check, after its fence, saw `B`. `B` is cleared
/// only by a writer that then scans, and set only by a slow reader
/// while no writer holds the stripe. The word's RMWs are totally ordered,
/// so a writer whose RMW reads no `B` follows the revoking writer, whose
/// scan waited out every fast reader that could have seen the old `B`;
/// readers whose fence came after the revoking writer's fence see `B`
/// clear and take the slow path. Checked by loom (tests/loom.rs).
pub struct Bravo {
    slots: Box<[Padded<AtomicU64>]>,
    stripes: Box<[BiasedStripe]>,
}

/// Read guard of [`Bravo`].
pub enum BravoRead<'a> {
    Fast { lock: &'a Bravo, slot: usize },
    Slow { lock: &'a Bravo, a: usize, b: usize },
}

impl Drop for BravoRead<'_> {
    #[inline]
    fn drop(&mut self) {
        match *self {
            BravoRead::Fast { lock, slot } => lock.slots[slot].0.store(0, Ordering::Release),
            BravoRead::Slow { lock, a, b } => {
                for i in a..b {
                    lock.stripes[i].word.fetch_sub(1, Ordering::Release);
                }
            }
        }
    }
}

/// Write guard of [`Bravo`].
pub struct BravoWrite<'a> {
    lock: &'a Bravo,
    a: usize,
    b: usize,
}

impl Drop for BravoWrite<'_> {
    #[inline]
    fn drop(&mut self) {
        for i in self.a..self.b {
            self.lock.stripes[i].word.store(0, Ordering::Release);
        }
    }
}

impl Bravo {
    #[inline]
    fn fast_read(&self, a: usize, b: usize) -> Option<usize> {
        let ok = |v: u32| v & (X | W | B) == B;
        if !(a..b).all(|i| ok(self.stripes[i].word.load(Ordering::Relaxed))) {
            return None;
        }
        let value = encode(a, b);
        let home = thread_index() % SLOTS;
        for probe in 0..PROBES {
            let i = (home + probe) % SLOTS;
            let slot = &self.slots[i].0;
            if slot.load(Ordering::Relaxed) == 0
                && slot
                    .compare_exchange(0, value, hs::PUBLISH, Ordering::Relaxed)
                    .is_ok()
            {
                hs::handshake();
                if (a..b).all(|j| ok(self.stripes[j].word.load(hs::CHECK))) {
                    return Some(i);
                }
                slot.store(0, Ordering::Release);
                return None;
            }
        }
        None
    }

    #[inline]
    fn slow_read(&self, a: usize, b: usize) {
        for i in a..b {
            let w = &self.stripes[i].word;
            let mut backoff = Backoff::new();
            loop {
                let v = w.load(Ordering::Relaxed);
                if v & (X | W) == 0 {
                    if w.compare_exchange_weak(v, v + 1, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        if v & B == 0 && self.bias_allowed(i) {
                            // Holding a read count: no writer holds the
                            // stripe, so setting B cannot race a revocation
                            // that already scanned.
                            w.fetch_or(B, Ordering::Relaxed);
                        }
                        break;
                    }
                } else {
                    backoff.snooze();
                }
            }
        }
    }

    #[cfg(not(loom))]
    #[inline]
    fn bias_allowed(&self, i: usize) -> bool {
        now_ns() >= self.stripes[i].inhibit_until.load(Ordering::Relaxed)
    }

    /// Under loom the bias always comes back: deterministic, and it makes
    /// the model visit every revocation path.
    #[cfg(loom)]
    #[inline]
    fn bias_allowed(&self, _: usize) -> bool {
        true
    }
}

impl RangeLock for Bravo {
    type Read<'a> = BravoRead<'a>;
    type Write<'a> = BravoWrite<'a>;
    const NAME: &'static str = "biased stripes + slots (BRAVO)";
    fn new(len: usize) -> Self {
        let n = (len >> STRIPE_SHIFT).max(1) + 1;
        Self {
            slots: (0..SLOTS).map(|_| Padded(AtomicU64::new(0))).collect(),
            stripes: (0..n)
                .map(|_| BiasedStripe {
                    word: AtomicU32::new(0),
                    inhibit_until: AtomicU64::new(0),
                })
                .collect(),
        }
    }

    #[inline]
    fn read(&self, start: usize, len: usize) -> Self::Read<'_> {
        let (a, b) = stripes_of(start, len);
        if let Some(slot) = self.fast_read(a, b) {
            return BravoRead::Fast { lock: self, slot };
        }
        self.slow_read(a, b);
        BravoRead::Slow { lock: self, a, b }
    }

    #[inline]
    fn write(&self, start: usize, len: usize) -> Self::Write<'_> {
        let (a, b) = stripes_of(start, len);
        let mut revoked = false;
        for i in a..b {
            let w = &self.stripes[i].word;
            let mut backoff = Backoff::new();
            loop {
                let v = w.load(Ordering::Relaxed);
                if v & (X | BCOUNT) == 0 {
                    if w.compare_exchange_weak(v, X, hs::TAKE, Ordering::Relaxed)
                        .is_ok()
                    {
                        revoked |= v & B != 0;
                        break;
                    }
                } else if v & (X | W) == 0 {
                    let _ = w.compare_exchange_weak(v, v | W, Ordering::Relaxed, Ordering::Relaxed);
                } else {
                    backoff.snooze();
                }
            }
        }
        if revoked {
            #[cfg(not(loom))]
            let t0 = now_ns();
            hs::handshake();
            for s in self.slots.iter() {
                let mut backoff = Backoff::new();
                while overlaps(s.0.load(hs::CHECK), a, b) {
                    backoff.snooze();
                }
            }
            #[cfg(not(loom))]
            {
                let t1 = now_ns();
                let until = t1 + INHIBIT_FACTOR * (t1 - t0).max(1);
                for i in a..b {
                    self.stripes[i]
                        .inhibit_until
                        .store(until, Ordering::Relaxed);
                }
            }
        }
        BravoWrite { lock: self, a, b }
    }
}

// ----------------------------------------------------------------- tests

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct Buf(UnsafeCell<Vec<u8>>);
    // SAFETY: every access in the test goes through the lock under test.
    unsafe impl Sync for Buf {}

    /// Offsets of 16-byte records, including two that straddle a stripe
    /// boundary (multi-stripe locking).
    const OFFSETS: [usize; 6] = [
        0,
        64,
        4096,
        (1 << STRIPE_SHIFT) - 8,
        (3 << STRIPE_SHIFT) - 8,
        1 << 20,
    ];

    /// Writers store the same value into both halves of a 16-byte record;
    /// readers check the halves agree. A torn record means the lock let a
    /// reader and a writer (or two writers) overlap.
    fn no_torn_records<L: RangeLock>() {
        let lock = L::new(2 << 20);
        let buf = Buf(UnsafeCell::new(vec![0u8; 2 << 20]));
        let stop = AtomicBool::new(false);
        let checked = AtomicU64::new(0);
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let (lock, buf, stop) = (&lock, &buf, &stop);
                s.spawn(move || {
                    let mut v = t << 48;
                    while !stop.load(Ordering::Relaxed) {
                        for &off in &OFFSETS {
                            v += 1;
                            let _g = lock.write(off, 16);
                            // SAFETY: the write lock covers [off, off + 16).
                            unsafe {
                                let p = (*buf.0.get()).as_mut_ptr().add(off).cast::<u64>();
                                p.write_unaligned(v);
                                std::hint::black_box(());
                                p.add(1).write_unaligned(v);
                            }
                        }
                    }
                });
            }
            for _ in 0..4 {
                let (lock, buf, stop, checked) = (&lock, &buf, &stop, &checked);
                s.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        for &off in &OFFSETS {
                            let _g = lock.read(off, 16);
                            // SAFETY: the read lock covers [off, off + 16).
                            let (x, y) = unsafe {
                                let p = (*buf.0.get()).as_ptr().add(off).cast::<u64>();
                                (p.read_unaligned(), p.add(1).read_unaligned())
                            };
                            assert_eq!(x, y, "{}: torn record at {off}", L::NAME);
                            checked.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(400));
            stop.store(true, Ordering::Relaxed);
        });
        assert!(
            checked.load(Ordering::Relaxed) > 1000,
            "{}: readers starved",
            L::NAME
        );
    }

    #[test]
    fn global_excludes() {
        no_torn_records::<Global>();
    }
    #[test]
    fn std_global_excludes() {
        no_torn_records::<StdGlobal>();
    }
    #[test]
    fn stripes_exclude() {
        no_torn_records::<Stripes>();
    }
    #[test]
    fn padded_stripes_exclude() {
        no_torn_records::<StripesPadded>();
    }
    #[test]
    fn slots_exclude() {
        no_torn_records::<Slots>();
    }
    #[test]
    fn bravo_excludes() {
        no_torn_records::<Bravo>();
    }
    #[test]
    fn bravo_does_not_starve_writers() {
        writer_not_starved::<Bravo>();
    }
    #[test]
    fn grouped_slots_exclude() {
        no_torn_records::<GroupedSlots>();
    }
    #[test]
    fn grouped_slots_do_not_starve_writers() {
        writer_not_starved::<GroupedSlots>();
    }

    /// A writer under a steady stream of readers of the same stripe still
    /// gets through (the `W` bit and the slot check).
    fn writer_not_starved<L: RangeLock>() {
        let lock = L::new(1 << 20);
        let stop = AtomicBool::new(false);
        let writes = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                let (lock, stop) = (&lock, &stop);
                s.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let g = lock.read(0, 8);
                        std::hint::black_box(&g);
                    }
                });
            }
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                let g = lock.write(0, 8);
                std::hint::black_box(&g);
                drop(g);
                writes.fetch_add(1, Ordering::Relaxed);
            }
            stop.store(true, Ordering::Relaxed);
        });
        assert!(
            writes.load(Ordering::Relaxed) > 100,
            "{}: writer starved",
            L::NAME
        );
    }

    #[test]
    fn stripes_do_not_starve_writers() {
        writer_not_starved::<Stripes>();
    }
    #[test]
    fn slots_do_not_starve_writers() {
        writer_not_starved::<Slots>();
    }

    #[test]
    fn stripe_math() {
        assert_eq!(stripes_of(0, 1), (0, 1));
        assert_eq!(stripes_of((1 << STRIPE_SHIFT) - 1, 2), (0, 2));
        assert_eq!(stripes_of(1 << STRIPE_SHIFT, 1 << STRIPE_SHIFT), (1, 2));
        assert!(overlaps(encode(2, 4), 3, 5));
        assert!(!overlaps(encode(2, 4), 4, 6));
        assert!(!overlaps(0, 0, 1), "an empty slot overlaps nothing");
    }
}
