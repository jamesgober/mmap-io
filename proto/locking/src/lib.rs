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
//!
//! Not production code: no recursion handling for readers while a writer
//! waits (documented per type), no parking (bounded spin, then yield).

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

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

/// Spin briefly, then yield. Prototype only: production code parks.
struct Backoff(u32);

impl Backoff {
    #[inline]
    fn new() -> Self {
        Self(0)
    }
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
pub struct Global(parking_lot::RwLock<()>);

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
pub struct StdGlobal(std::sync::RwLock<()>);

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

    /// `success` is the ordering of the RMW that takes `X`. [`Slots`]
    /// needs `SeqCst` there (its Dekker handshake with fast readers).
    #[inline]
    fn write_lock(&self, a: usize, b: usize, success: Ordering) {
        for i in a..b {
            let w = self.word(i);
            let mut backoff = Backoff::new();
            loop {
                let v = w.load(Ordering::Relaxed);
                if v & (X | COUNT) == 0 {
                    // Free, or only our (or another writer's) W: take it.
                    if w.compare_exchange_weak(v, X, success, Ordering::Relaxed)
                        .is_ok()
                    {
                        break;
                    }
                } else if v & (X | W) == 0 {
                    // Readers inside: announce the wait so no new reader
                    // enters, then wait for them to drain.
                    let _ = w.compare_exchange_weak(v, v | W, success, Ordering::Relaxed);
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

/// Reader slots per mapping.
pub const SLOTS: usize = 64;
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
/// Why it is sound: the reader's slot RMW and the writer's stripe RMW are
/// both `SeqCst`, and each side then loads the other's location with
/// `SeqCst`; in the single total order one of the two loads sees the
/// other's store (store-buffer litmus test), so either the reader backs
/// off or the writer waits. To be proven in loom (D1 step 3).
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
        (a..b).all(|i| self.stripes.word(i).load(Ordering::SeqCst) & (X | W) == 0)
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
                    .compare_exchange(0, value, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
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
        self.stripes.write_lock(a, b, Ordering::SeqCst);
        for s in self.slots.iter() {
            let mut backoff = Backoff::new();
            while overlaps(s.0.load(Ordering::SeqCst), a, b) {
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

// ----------------------------------------------------------------- tests

#[cfg(test)]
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
