//! The read-write lock of a writable mapping.
//!
//! BRAVO (Dice and Kogan, "BRAVO: Biased Locking for Reader-Writer
//! Locks", USENIX ATC 2019) over one lock word, with 64 reader slots per
//! lock, each on its own 128-byte block.
//!
//! - **Fast read.** While the bias bit `B` is set and no writer holds or
//!   waits, a reader claims a free slot near its thread's home slot,
//!   then re-checks the word (a Dekker handshake with the writer, see
//!   [`hs`]). Readers on different cores write different cache lines,
//!   so shared reads scale with cores instead of contending on one
//!   counter, which is what limits `parking_lot`'s `RwLock` here.
//! - **Slow read.** Otherwise the reader counts itself in the word. A
//!   slow reader turns the bias back on once the inhibit time set by the
//!   last revocation has passed.
//! - **Write.** With the bias off and no readers, a writer takes `X`
//!   in one compare-and-swap: write-only use costs what an ordinary lock
//!   costs. With the bias on, the writer first revokes it: in one RMW it
//!   clears `B` and sets `R` (revoking) and `W`, then waits until every
//!   slot is empty and the count is zero, and only then takes `X`. After
//!   a revocation the bias stays off for `INHIBIT_FACTOR` times what the
//!   wait cost, so revocations take a bounded share of writing.
//!
//! **The invariant behind the write path.** `B` is cleared only by a
//! writer that holds `R` and, before it lets go of `R`, either finishes
//! its scan or sets `B` again. Readers set `B` only in the RMW that counts
//! them, and only over a word with neither `W` nor `R`, so `B` never comes
//! on during a scan. No writer takes `X` while `B` or another writer's `R`
//! is set. So a writer that takes `X` with `B` clear follows a finished
//! scan, which waited out every fast reader that could have seen `B`;
//! readers whose re-check came after the clearing RMW see `B` clear
//! (the [`hs`] handshake) and count themselves in the word instead.
//!
//! **Nested reads.** A thread that holds a view may take another one
//! while a writer waits. New readers hold off while a writer waits
//! (`W`; writers get preference), except a thread that already holds a
//! read guard: it goes past `W`, or it would wait for a writer that waits
//! for it. Going past `W` is always sound: the writer still needs the
//! count at zero to take `X`, and the slots empty. The writer never holds
//! `X` while it waits for readers, so a nested reader never waits for a
//! writer that waits for it. The per-thread count of held guards is only
//! a hint: guards are `Send`, so a guard dropped on another thread leaves
//! the count wrong on both, which can let a reader past `W` needlessly or
//! make a nested reader wait behind `W`. For the second case a writer
//! that cannot get the lock within a bound steps back: it clears `W` (and
//! `R`, setting `B` again so the next writer scans), lets readers in, and
//! retries after a grace period.
//!
//! **Turns.** A thread that lets go of the lock and takes it again at once
//! is much faster than a parked one wakes up, so without help a waiting
//! thread gets in only by luck. A thread that has waited for
//! `STARVED_AFTER` sets `F`, and keeps setting it until it has the lock.
//! While `F` is set, writers that have not waited that long themselves hold
//! off. `F` outlives the release of `X`; the thread that set it clears it
//! when it takes the lock or gives up. With several such threads, one may
//! clear the `F` of another, which sets it again after its next park.
//!
//! No one holds off without end: a writer that has done so for
//! `STARVED_AFTER` gets a turn too. So a thread that is slow to wake up can
//! be overtaken again, but it cannot stop the others. `F` never lets anyone
//! in by itself, so it cannot break the invariant above.
//!
//! Waiting spins briefly, yields, then parks with a timeout. The `P` bit
//! tells the releasing side that someone may be parked; a wakeup that is
//! missed anyway costs at most one park timeout, never a hang.

use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

#[cfg(mmap_io_loom)]
use loom::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(not(mmap_io_loom))]
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// A writer holds the lock.
const X: u32 = 1 << 31;
/// A writer waits for the readers to leave; new readers hold off.
const W: u32 = 1 << 30;
/// Bias: readers may use their slots.
const B: u32 = 1 << 29;
/// A writer is revoking the bias (scanning the slots); no writer may take
/// `X` meanwhile.
const R: u32 = 1 << 28;
/// Someone may be parked on this lock.
const P: u32 = 1 << 27;
/// First: a thread that has waited long goes next; new writers hold off.
const F: u32 = 1 << 26;
/// Readers counted in the word (slow readers and downgraded writers).
const COUNT: u32 = F - 1;

/// Reader slots per lock. Four under loom keeps the models small.
const SLOTS: usize = if cfg!(mmap_io_loom) { 4 } else { 64 };
/// The word a reader puts in its slot when it does not say which bytes it
/// reads. With the `atomic` feature a reader can put its byte range there
/// instead (`view_slots.rs`; never 0 or 1). The lock only asks whether a
/// slot is 0.
pub(crate) const NO_RANGE: usize = 1;
/// Slots a reader tries, from its home slot, before counting in the word.
const PROBES: usize = 4;
/// A writer that revoked the bias keeps it off for this many times the
/// revocation's cost (BRAVO's N = 9: revocation takes at most about a
/// tenth of a writer's time).
const INHIBIT_FACTOR: u64 = 9;
/// Wait steps after which a writer steps back to let nested readers in:
/// about 1.6 ms (20 quick steps, then parks of `PARK_TIMEOUT`).
#[cfg(not(mmap_io_loom))]
const RETREAT_STEPS: u32 = 28;
#[cfg(mmap_io_loom)]
const RETREAT_STEPS: u32 = 3;
/// After stepping back, a writer waits this many steps before it raises
/// `W` again (about 0.4 ms), so the readers it let in, which may have to
/// wake from a park first, get the lock.
#[cfg(not(mmap_io_loom))]
const GRACE_STEPS: u32 = 22;
#[cfg(mmap_io_loom)]
const GRACE_STEPS: u32 = 2;
#[cfg(not(mmap_io_loom))]
const PARK_TIMEOUT: std::time::Duration = std::time::Duration::from_micros(200);
/// A thread that has been yielding and parking for this long asks for its
/// turn. Yields count: on a busy machine each can take milliseconds.
/// Shorter waits cost more when many threads write at once.
#[cfg(not(mmap_io_loom))]
const STARVED_AFTER: std::time::Duration = std::time::Duration::from_millis(1);
/// Wait steps that only spin; then come yields, then parks.
#[cfg(not(mmap_io_loom))]
const SPINS: u32 = 10;
/// Under loom, which has no time: after this many steps. With 2, no model
/// gets so far that a thread asks for its turn.
#[cfg(mmap_io_loom)]
const STARVED_STEPS: u32 = 1;

/// The reader-writer handshake (a Dekker pattern): a reader publishes
/// its slot and then loads the word; a writer takes the word and then
/// loads the slots. At least one of the two must see the other.
///
/// Production uses `SeqCst` on all three accesses, which C++20 makes a
/// single total order, and costs no extra instruction on x86 (the RMWs
/// are `lock`ed already; a separate fence would add an `mfence`, measured
/// 1.8x slower on the fast path). Loom models `SeqCst` accesses only as
/// acquire/release, so under loom the same protocol is written in the
/// fenced form (RMW, `fence(SeqCst)`, acquire load), which loom checks
/// exactly.
#[cfg(not(mmap_io_loom))]
mod hs {
    use super::Ordering;
    /// A reader publishes its slot.
    pub(super) const PUBLISH: Ordering = Ordering::SeqCst;
    /// A writer takes the word.
    pub(super) const TAKE: Ordering = Ordering::SeqCst;
    /// Either side loads the other's location.
    pub(super) const CHECK: Ordering = Ordering::SeqCst;
    #[inline(always)]
    pub(super) fn handshake() {}
}

#[cfg(mmap_io_loom)]
mod hs {
    use super::{fence, Ordering};
    pub(super) const PUBLISH: Ordering = Ordering::Relaxed;
    pub(super) const TAKE: Ordering = Ordering::Acquire;
    pub(super) const CHECK: Ordering = Ordering::Acquire;
    #[inline]
    pub(super) fn handshake() {
        fence(Ordering::SeqCst);
    }
}

/// One value per 128-byte block: two adjacent lines, because x86 and
/// Apple cores prefetch line pairs.
#[repr(align(128))]
struct Padded<T>(T);

/// The lock word, and the bytes written under write guards since the lock
/// was made ([`WriteGuard::add_written`]; wraps). The count sits in the
/// word's cache line, which a writer owns already, and is changed by a
/// plain load and store: only the thread that holds `X` changes it.
#[repr(align(128))]
struct Word(AtomicU32, AtomicU64);

/// The read-write lock of a writable mapping; see the module docs.
pub(crate) struct MapLock<T> {
    word: Word,
    /// Nanoseconds (see `now_ns`) before which readers must not turn the
    /// bias back on.
    inhibit_until: AtomicU64,
    slots: Box<[Padded<AtomicUsize>]>,
    data: UnsafeCell<T>,
}

// SAFETY: the lock hands out `&T` to many threads at once (needs
// `T: Sync`) and `&mut T` to one thread at a time, possibly another one
// than created the value (needs `T: Send`); the same bounds as
// `std::sync::RwLock`.
unsafe impl<T: Send> Send for MapLock<T> {}
// SAFETY: as above.
unsafe impl<T: Send + Sync> Sync for MapLock<T> {}

/// Shared access; see [`MapLock::read`].
#[must_use = "the lock is released when the guard is dropped"]
pub(crate) struct ReadGuard<'a, T> {
    lock: &'a MapLock<T>,
    /// The slot this reader published, or `SLOTS` if it is counted in the
    /// word.
    slot: usize,
    // The guard hands out `&T`: `Send` and `Sync` follow `&T`'s rules
    // through `&MapLock<T>`, whose `Sync` needs `T: Send + Sync`.
    _data: PhantomData<&'a T>,
}

/// Exclusive access; see [`MapLock::write`].
#[must_use = "the lock is released when the guard is dropped"]
pub(crate) struct WriteGuard<'a, T> {
    lock: &'a MapLock<T>,
    _data: PhantomData<&'a mut T>,
}

impl<T> MapLock<T> {
    pub(crate) fn new(data: T) -> Self {
        Self {
            word: Word(AtomicU32::new(0), AtomicU64::new(0)),
            inhibit_until: AtomicU64::new(0),
            slots: (0..SLOTS).map(|_| Padded(AtomicUsize::new(0))).collect(),
            data: UnsafeCell::new(data),
        }
    }

    /// The value, without locking: `&mut self` proves no guard exists.
    #[cfg(test)]
    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Bytes counted by [`WriteGuard::add_written`] so far; wraps.
    #[inline]
    pub(crate) fn written(&self) -> u64 {
        self.word.1.load(Ordering::Acquire)
    }

    /// Shared access. Waits while a writer holds the lock or waits for
    /// it; a writer that waits long steps back (module docs), so a thread
    /// may take a read guard while it already holds one.
    #[inline]
    pub(crate) fn read(&self) -> ReadGuard<'_, T> {
        self.read_with(NO_RANGE)
    }

    /// [`read`](Self::read), with `word` (not 0) in the reader's slot. A
    /// reader that found no slot is counted in the lock word instead and
    /// its `word` is lost: see [`ReadGuard::in_slot`].
    #[inline]
    pub(crate) fn read_with(&self, word: usize) -> ReadGuard<'_, T> {
        if let Some(slot) = self.fast_read(word) {
            return self.read_guard(slot);
        }
        self.slow_read()
    }

    /// Like [`read`](Self::read), but gives up once `cancelled` returns
    /// `true`. It is asked only while the lock is not available, at least
    /// once per park timeout.
    #[cfg(any(not(target_os = "linux"), all(test, not(mmap_io_loom))))]
    pub(crate) fn read_unless(&self, cancelled: impl Fn() -> bool) -> Option<ReadGuard<'_, T>> {
        if let Some(slot) = self.fast_read(NO_RANGE) {
            return Some(self.read_guard(slot));
        }
        self.slow_read_unless(cancelled)
    }

    /// Shared access if it is available without waiting.
    #[inline]
    #[cfg(all(test, not(mmap_io_loom)))]
    pub(crate) fn try_read(&self) -> Option<ReadGuard<'_, T>> {
        self.try_read_with(NO_RANGE)
    }

    /// [`try_read`](Self::try_read), with `word` as in
    /// [`read_with`](Self::read_with).
    #[inline]
    pub(crate) fn try_read_with(&self, word: usize) -> Option<ReadGuard<'_, T>> {
        if let Some(slot) = self.fast_read(word) {
            return Some(self.read_guard(slot));
        }
        let blocking = if holds_a_read() { X } else { X | W };
        loop {
            let v = self.word.0.load(Ordering::Relaxed);
            if v & blocking != 0 {
                return None;
            }
            if self.try_count_reader(v, 0) {
                return Some(self.read_guard(SLOTS));
            }
        }
    }

    /// Exclusive access. Waits for other writers and for every reader.
    #[inline]
    pub(crate) fn write(&self) -> WriteGuard<'_, T> {
        // Uncontended: no bias, no readers, nobody waiting or parked. One
        // compare-and-swap, inline, as `parking_lot` does; everything else
        // goes through `take_exclusive`.
        if self
            .word
            .0
            .compare_exchange_weak(0, X, hs::TAKE, Ordering::Relaxed)
            .is_ok()
        {
            return self.write_guard();
        }
        self.write_slow()
    }

    #[cold]
    fn write_slow(&self) -> WriteGuard<'_, T> {
        let mut wait = Waiter::new();
        loop {
            if self.take_exclusive(&mut wait) {
                return self.write_guard();
            }
            // Stepped back for the readers; `take_exclusive` waits out
            // the grace period before it raises `W` again.
            wait.retreated();
        }
    }

    /// Exclusive access if it is available without waiting for anyone.
    pub(crate) fn try_write(&self) -> Option<WriteGuard<'_, T>> {
        let v = self.word.0.load(Ordering::Relaxed);
        if v & (X | R | F | COUNT) != 0 {
            return None;
        }
        if v & B == 0 {
            return self
                .word
                .0
                .compare_exchange(v, X | (v & P), hs::TAKE, Ordering::Relaxed)
                .ok()
                .map(|_| self.write_guard());
        }
        // Revoke without waiting: claim `R`, clear `B`, look at the slots
        // once.
        if self
            .word
            .0
            .compare_exchange(v, (v & !B) | R, hs::TAKE, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let t0 = now_ns();
        hs::handshake();
        if self.slots.iter().all(|s| s.0.load(hs::CHECK) == 0) {
            let t1 = now_ns();
            let mut v = self.word.0.load(Ordering::Relaxed);
            loop {
                if v & COUNT != 0 {
                    break;
                }
                match self.word.0.compare_exchange_weak(
                    v,
                    X | (v & (P | F)),
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        self.inhibit_bias(t0, t1);
                        return Some(self.write_guard());
                    }
                    Err(now) => v = now,
                }
            }
        }
        self.abandon_revocation();
        None
    }

    // ------------------------------------------------------- read paths

    #[inline]
    fn fast_read(&self, word: usize) -> Option<usize> {
        debug_assert_ne!(word, 0);
        let ok = |v: u32| v & (X | B) == B && (v & W == 0 || holds_a_read());
        if !ok(self.word.0.load(Ordering::Relaxed)) {
            return None;
        }
        let home = thread_index() % SLOTS;
        for probe in 0..PROBES {
            let i = (home + probe) % SLOTS;
            let slot = &self.slots[i].0;
            if slot.load(Ordering::Relaxed) == 0
                && slot
                    .compare_exchange(0, word, hs::PUBLISH, Ordering::Relaxed)
                    .is_ok()
            {
                hs::handshake();
                if ok(self.word.0.load(hs::CHECK)) {
                    return Some(i);
                }
                self.release_slot(i);
                return None;
            }
        }
        None
    }

    #[cold]
    fn slow_read(&self) -> ReadGuard<'_, T> {
        loop {
            if let Some(guard) = self.slow_read_unless(|| false) {
                return guard;
            }
        }
    }

    fn slow_read_unless(&self, cancelled: impl Fn() -> bool) -> Option<ReadGuard<'_, T>> {
        let mut wait = Waiter::new();
        let blocking = if holds_a_read() { X } else { X | W };
        loop {
            let v = self.word.0.load(Ordering::Relaxed);
            if v & blocking == 0 {
                if self.try_count_reader(v, wait.turn()) {
                    return Some(self.read_guard(SLOTS));
                }
                continue;
            }
            if cancelled() {
                if wait.turn() != 0 {
                    self.word.0.fetch_and(!F, Ordering::Relaxed);
                }
                return None;
            }
            wait.wait(self, Key::Readers, |v| v & blocking != 0);
        }
    }

    /// Count a reader in the word if it still holds `v`, and clear `turn`
    /// (see [`Waiter::turn`]). Turns the bias back on when the inhibit time
    /// has passed.
    ///
    /// The bias comes on in the same RMW that counts the reader. Set in a
    /// second step, `B` could land after another thread had turned the
    /// bias on and a writer had started to revoke it: `B` and `R` set
    /// together, a nested reader in a slot the writer has already
    /// scanned, and the writer taking `X` over it.
    #[inline]
    fn try_count_reader(&self, v: u32, turn: u32) -> bool {
        assert!(
            v & COUNT != COUNT,
            "mmap-io: too many readers of one mapping"
        );
        // The callers checked `X`. With `W` and `R` clear too, no writer
        // holds the lock, waits or revokes; one that comes later finds
        // `B` and revokes before it takes `X`.
        let bias = if v & (B | W | R) == 0 && self.bias_allowed() {
            B
        } else {
            0
        };
        self.word
            .0
            .compare_exchange_weak(
                v,
                ((v + 1) | bias) & !turn,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    // ------------------------------------------------------ write paths

    /// Take `X`, revoking the bias first if it is on. `false` if the
    /// writer stepped back for the readers (module docs).
    fn take_exclusive(&self, wait: &mut Waiter) -> bool {
        loop {
            let v = self.word.0.load(Ordering::Relaxed);
            if v & (X | R) != 0 {
                // Another writer holds the lock or is revoking.
                wait.wait(self, Key::Writer, |v| v & (X | R) != 0);
                continue;
            }
            // Someone else's turn. Not with `W` set: then a writer that got
            // past this is waiting for the readers, and they wait for it.
            if v & (F | W) == F && wait.turn() == 0 {
                wait.wait(self, Key::Writer, |v| v & (F | W | X | R) == F);
                continue;
            }
            if v & (B | COUNT) == 0 {
                if self
                    .word
                    .0
                    .compare_exchange_weak(
                        v,
                        X | (v & (P | F) & !wait.turn()),
                        hs::TAKE,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    return true;
                }
                continue;
            }
            if !wait.in_grace() {
                if v & B != 0 {
                    if self
                        .word
                        .0
                        .compare_exchange_weak(v, (v & !B) | R | W, hs::TAKE, Ordering::Relaxed)
                        .is_ok()
                    {
                        return self.revoke(wait);
                    }
                    continue;
                }
                if v & W == 0 {
                    let _ = self.word.0.compare_exchange_weak(
                        v,
                        v | W,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                    continue;
                }
            }
            if v & W != 0 && wait.should_retreat() {
                // Readers hold the lock and one may be nested behind `W`
                // (the per-thread hint was wrong): let them in.
                self.word.0.fetch_and(!W, Ordering::Relaxed);
                self.wake_all();
                return false;
            }
            wait.wait(self, Key::Writer, |v| v & (X | R | B | COUNT) != 0);
        }
    }

    /// Holding `R` (with `B` cleared and `W` set by this writer's RMW):
    /// wait for every slot to empty and the count to reach zero, then
    /// take `X`. On a step back, give up `R` and set `B` again.
    fn revoke(&self, wait: &mut Waiter) -> bool {
        let t0 = now_ns();
        hs::handshake();
        for (i, s) in self.slots.iter().enumerate() {
            while s.0.load(hs::CHECK) != 0 {
                if wait.should_retreat() {
                    self.abandon_revocation();
                    return false;
                }
                wait.wait_slot(self, i);
            }
        }
        let t1 = now_ns();
        loop {
            let v = self.word.0.load(Ordering::Relaxed);
            debug_assert!(v & (R | B) == R, "the bias came on during a revocation");
            if v & COUNT == 0 {
                if self
                    .word
                    .0
                    .compare_exchange_weak(
                        v,
                        X | (v & (P | F) & !wait.turn()),
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    self.inhibit_bias(t0, t1);
                    return true;
                }
                continue;
            }
            if wait.should_retreat() {
                self.abandon_revocation();
                return false;
            }
            wait.wait(self, Key::Writer, |v| v & COUNT != 0);
        }
    }

    /// Give up `R` without finishing the scan: set `B` again so the next
    /// writer scans (fast readers may still hold slots), clear `W`, wake
    /// whoever is parked.
    #[cold]
    fn abandon_revocation(&self) {
        let mut v = self.word.0.load(Ordering::Relaxed);
        loop {
            debug_assert!(v & R != 0 && v & X == 0);
            match self.word.0.compare_exchange_weak(
                v,
                (v & !(R | W | P)) | B,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(now) => v = now,
            }
        }
        self.wake_all();
    }

    /// Release `X` and wake whoever is parked. This clears `P` itself, so it
    /// wakes directly: `wake_parked` would find `P` clear and wake no one,
    /// leaving parked threads to their park timeout.
    ///
    /// `F` stays, which keeps this thread from taking the lock again before
    /// the one whose turn it is. An `F` that arrives between the load and
    /// the swap is lost; its thread is woken and sets it again if it has to
    /// park once more.
    #[inline]
    fn release_exclusive(&self) {
        let old = if self.word.0.load(Ordering::Relaxed) & F == 0 {
            self.word.0.swap(0, Ordering::Release)
        } else {
            self.word.0.fetch_and(F, Ordering::Release)
        };
        if old & P != 0 {
            self.wake_all();
        }
    }

    /// After a revocation that took `t1 - t0` ns, keep the bias off for
    /// `INHIBIT_FACTOR` times as long.
    #[inline]
    fn inhibit_bias(&self, t0: u64, t1: u64) {
        let until = t1.saturating_add(INHIBIT_FACTOR.saturating_mul(t1.saturating_sub(t0).max(1)));
        self.inhibit_until.store(until, Ordering::Relaxed);
    }

    #[cfg(not(mmap_io_loom))]
    #[inline]
    fn bias_allowed(&self) -> bool {
        now_ns() >= self.inhibit_until.load(Ordering::Relaxed)
    }

    /// Under loom the bias always comes back, so the models visit every
    /// revocation path.
    #[cfg(mmap_io_loom)]
    #[inline]
    fn bias_allowed(&self) -> bool {
        let _ = &self.inhibit_until;
        true
    }

    // ----------------------------------------------- release and wakeup

    /// The slot words, for the atomic side of the view registry
    /// (`view_slots.rs`).
    #[cfg(any(feature = "atomic", mmap_io_loom))]
    pub(crate) fn slot_words(&self) -> impl Iterator<Item = &AtomicUsize> {
        self.slots.iter().map(|s| &s.0)
    }

    #[inline]
    fn release_slot(&self, i: usize) {
        self.slots[i].0.store(0, Ordering::Release);
        if self.word.0.load(Ordering::Relaxed) & P != 0 {
            self.wake_parked();
        }
    }

    #[inline]
    fn release_counted_reader(&self) {
        let old = self.word.0.fetch_sub(1, Ordering::Release);
        if old & P != 0 && old & COUNT == 1 {
            self.wake_parked();
        }
    }

    /// Clear `P` and wake every parked thread; each re-checks the word.
    #[cold]
    fn wake_parked(&self) {
        if self.word.0.fetch_and(!P, Ordering::Relaxed) & P != 0 {
            self.wake_all();
        }
    }

    #[cold]
    fn wake_all(&self) {
        #[cfg(not(mmap_io_loom))]
        // SAFETY: the keys are addresses inside `self`, used only by this
        // lock; `unpark_all` has no other requirement.
        unsafe {
            parking_lot_core::unpark_all(
                Key::Readers.of(self),
                parking_lot_core::DEFAULT_UNPARK_TOKEN,
            );
            parking_lot_core::unpark_all(
                Key::Writer.of(self),
                parking_lot_core::DEFAULT_UNPARK_TOKEN,
            );
        }
    }

    // ------------------------------------------------------------ guards

    #[inline]
    fn read_guard(&self, slot: usize) -> ReadGuard<'_, T> {
        THREAD.with(|t| t.reads.set(t.reads.get().wrapping_add(1)));
        ReadGuard {
            lock: self,
            slot,
            _data: PhantomData,
        }
    }

    #[inline]
    fn write_guard(&self) -> WriteGuard<'_, T> {
        WriteGuard {
            lock: self,
            _data: PhantomData,
        }
    }
}

impl<'a, T> WriteGuard<'a, T> {
    /// Count `bytes` as written under this guard; see
    /// [`MapLock::written`].
    #[inline]
    pub(crate) fn add_written(&mut self, bytes: u64) {
        // No read-modify-write needed: this guard is the only one, and
        // the lock orders it after the guard before it.
        let written = &self.lock.word.1;
        let sum = written.load(Ordering::Relaxed).wrapping_add(bytes);
        written.store(sum, Ordering::Release);
    }

    /// Turn exclusive access into shared access without letting a writer
    /// in between.
    pub(crate) fn downgrade(this: Self) -> ReadGuard<'a, T> {
        let lock = this.lock;
        std::mem::forget(this);
        // `X` becomes one counted reader; `W`, `P` and `F` stay as they are
        // (`B` is clear while `X` is held).
        let old = lock.word.0.fetch_sub(X - 1, Ordering::Release);
        if old & P != 0 {
            lock.wake_parked();
        }
        lock.read_guard(SLOTS)
    }
}

impl<T> Deref for ReadGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: a read guard exists only while no write guard does
        // (module docs), so no `&mut T` is alive.
        unsafe { &*self.lock.data.get() }
    }
}

#[cfg(any(feature = "atomic", mmap_io_loom))]
impl<T> ReadGuard<'_, T> {
    /// Whether this reader's word is in a slot, where a scan finds it.
    #[inline]
    pub(crate) fn in_slot(&self) -> bool {
        self.slot < SLOTS
    }

    /// Replace the range in this reader's slot by [`NO_RANGE`]: it still
    /// keeps writers out, but no longer says which bytes it reads.
    pub(crate) fn clear_range(&self) {
        if self.in_slot() {
            // Release: an atomic view that waited for this range starts
            // after the reads made under it.
            self.lock.slots[self.slot]
                .0
                .store(NO_RANGE, Ordering::Release);
        }
    }
}

impl<T> Drop for ReadGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // Wrapping: a guard dropped on another thread than took it
        // (guards are `Send`) decrements that thread's count; the count
        // is only a hint (module docs).
        THREAD.with(|t| t.reads.set(t.reads.get().wrapping_sub(1)));
        if self.slot < SLOTS {
            self.lock.release_slot(self.slot);
        } else {
            self.lock.release_counted_reader();
        }
    }
}

impl<T> Deref for WriteGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: this guard is the only one (module docs).
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for WriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this guard is the only one, and `&mut self` makes this
        // the only reference derived from it.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for WriteGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.release_exclusive();
    }
}

// --------------------------------------------------------------- waiting

/// What a parked thread waits for. Each is its own parking key.
#[derive(Clone, Copy)]
enum Key {
    Readers,
    Writer,
}

impl Key {
    #[cfg(not(mmap_io_loom))]
    fn of<T>(self, lock: &MapLock<T>) -> usize {
        let base = &lock.word.0 as *const AtomicU32 as usize;
        match self {
            Key::Readers => base,
            Key::Writer => base + 1,
        }
    }
}

/// One wait loop: spin, then yield, then park with a timeout.
struct Waiter {
    /// Steps since the start or the last step back; picks spin, yield or
    /// park, and when to step back.
    phase: u32,
    /// The writer has stepped back at least once.
    retreated: bool,
    /// `F` once this thread has waited so long that it gets its turn.
    turn: u32,
    /// When it first yielded.
    #[cfg(not(mmap_io_loom))]
    since: Option<std::time::Instant>,
    /// Steps in total (loom's no-progress check).
    #[cfg(mmap_io_loom)]
    total: u32,
}

impl Waiter {
    fn new() -> Self {
        Self {
            phase: 0,
            retreated: false,
            turn: 0,
            #[cfg(not(mmap_io_loom))]
            since: None,
            #[cfg(mmap_io_loom)]
            total: 0,
        }
    }

    /// `F` if this thread has waited long enough to go first, else 0.
    fn turn(&self) -> u32 {
        self.turn
    }

    /// Ask for a turn if this thread has waited long enough. Spinning is
    /// too short to count.
    #[cfg(not(mmap_io_loom))]
    fn count_time<T>(&mut self, lock: &MapLock<T>) {
        if self.phase < SPINS {
            return;
        }
        let now = std::time::Instant::now();
        let since = *self.since.get_or_insert(now);
        if now.duration_since(since) >= STARVED_AFTER {
            self.turn = F;
            lock.word.0.fetch_or(F, Ordering::Relaxed);
        }
    }

    /// The writer has waited long enough to step back.
    fn should_retreat(&self) -> bool {
        self.phase >= RETREAT_STEPS
    }

    /// The writer stepped back: start over, in the grace period.
    fn retreated(&mut self) {
        self.phase = 0;
        self.retreated = true;
    }

    /// After a step back, the writer does not raise `W` for a while.
    fn in_grace(&self) -> bool {
        self.retreated && self.phase < GRACE_STEPS
    }

    /// Wait a little while `blocked(word)` holds.
    #[cfg(not(mmap_io_loom))]
    fn wait<T>(&mut self, lock: &MapLock<T>, key: Key, blocked: impl Fn(u32) -> bool) {
        self.count_time(lock);
        if !self.quick_step() {
            Self::park(lock, key, || blocked(lock.word.0.load(Ordering::Relaxed)));
        }
    }

    /// Park until woken, but not for long, unless `blocked` is false by now.
    #[cfg(not(mmap_io_loom))]
    fn park<T>(lock: &MapLock<T>, key: Key, blocked: impl Fn() -> bool) {
        lock.word.0.fetch_or(P, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + PARK_TIMEOUT;
        // SAFETY: the key is an address inside `lock`, used only by this
        // lock; the validate callback only loads an atomic and does not
        // panic or call into `parking_lot`.
        unsafe {
            parking_lot_core::park(
                key.of(lock),
                blocked,
                || {},
                |_, _| {},
                parking_lot_core::DEFAULT_PARK_TOKEN,
                Some(deadline),
            );
        }
    }

    /// Wait a little while slot `i` is taken (a writer's scan).
    #[cfg(not(mmap_io_loom))]
    fn wait_slot<T>(&mut self, lock: &MapLock<T>, i: usize) {
        self.count_time(lock);
        if !self.quick_step() {
            Self::park(lock, Key::Writer, || {
                lock.slots[i].0.load(Ordering::Relaxed) != 0
            });
        }
    }

    /// Spin or yield for the first steps; `false` once it is time to park.
    #[cfg(not(mmap_io_loom))]
    fn quick_step(&mut self) -> bool {
        self.phase += 1;
        if self.phase <= SPINS {
            for _ in 0..(1u32 << self.phase.min(6)) {
                std::hint::spin_loop();
            }
            true
        } else if self.phase <= 20 {
            std::thread::yield_now();
            true
        } else {
            false
        }
    }

    #[cfg(mmap_io_loom)]
    fn wait<T>(&mut self, lock: &MapLock<T>, _: Key, _: impl Fn(u32) -> bool) {
        self.ask_for_turn(lock);
        self.snooze();
    }

    #[cfg(mmap_io_loom)]
    fn wait_slot<T>(&mut self, lock: &MapLock<T>, _: usize) {
        self.ask_for_turn(lock);
        self.snooze();
    }

    #[cfg(mmap_io_loom)]
    fn ask_for_turn<T>(&mut self, lock: &MapLock<T>) {
        if self.total >= STARVED_STEPS {
            self.turn = F;
            lock.word.0.fetch_or(F, Ordering::Relaxed);
        }
    }

    /// Under loom: yield; after 50 waits stop exploring this execution;
    /// after 5,000 fail, naming the loop. Loom may let a spinning load
    /// return a stale value forever, which real cache coherence rules
    /// out; `skip_branch` ends the exploration of such an execution (the
    /// rest of it still runs and is still checked). A real deadlock still
    /// spins, and hits the panic.
    #[cfg(mmap_io_loom)]
    #[track_caller]
    fn snooze(&mut self) {
        self.phase += 1;
        self.total += 1;
        if self.total == 50 {
            loom::skip_branch();
        }
        assert!(self.total <= 5_000, "mmap-io lock: no progress (deadlock?)");
        loom::thread::yield_now();
    }
}

/// Nanoseconds since the first call, monotonic.
#[cfg(not(mmap_io_loom))]
fn now_ns() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    u64::try_from(EPOCH.get_or_init(Instant::now).elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Loom does not model time: the clock stands still, and
/// `bias_allowed` ignores it.
#[cfg(mmap_io_loom)]
fn now_ns() -> u64 {
    0
}

/// Per-thread state of the lock module.
struct ThreadState {
    /// Home slot number, assigned on first use (`usize::MAX` before).
    #[cfg_attr(mmap_io_loom, allow(dead_code))]
    index: std::cell::Cell<usize>,
    /// Read guards taken on this thread minus those dropped on it, over
    /// all locks. A hint only (module docs): wrapping, and wrong once a
    /// guard moves between threads.
    reads: std::cell::Cell<u32>,
}

#[cfg(not(mmap_io_loom))]
thread_local! {
    static THREAD: ThreadState = const {
        ThreadState {
            index: std::cell::Cell::new(usize::MAX),
            reads: std::cell::Cell::new(0),
        }
    };
}

// Loom runs its threads on one OS thread: its own thread-locals keep
// them apart.
#[cfg(mmap_io_loom)]
loom::thread_local! {
    static THREAD: ThreadState = ThreadState {
        index: std::cell::Cell::new(usize::MAX),
        reads: std::cell::Cell::new(0),
    };
}

/// A small number per thread, assigned on first use; picks the thread's
/// home slot. Correctness does not depend on it: any free slot works.
#[cfg(not(mmap_io_loom))]
#[inline]
pub(crate) fn thread_index() -> usize {
    use std::sync::atomic::AtomicUsize;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    THREAD.with(|t| {
        let v = t.index.get();
        if v != usize::MAX {
            return v;
        }
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        t.index.set(n);
        n
    })
}

/// Under loom every thread starts at slot 0 (a second reader probes on
/// to the next). A counter here would keep counting across loom's
/// iterations, so the same schedule would touch different slots in
/// different iterations, and loom requires each iteration to replay
/// deterministically: it reported impossible stale reads until this.
#[cfg(mmap_io_loom)]
#[inline]
pub(crate) fn thread_index() -> usize {
    0
}

/// This thread probably holds a read guard (of any lock).
#[inline]
fn holds_a_read() -> bool {
    THREAD.with(|t| t.reads.get() != 0)
}

#[cfg(all(test, not(mmap_io_loom)))]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Run `f` on a thread; fail if it does not finish within `secs`.
    fn finishes_within(secs: u64, f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(secs)).is_ok(),
            "did not finish within {secs} s (deadlock?)"
        );
    }

    /// Writers store one value into both halves; readers must never see
    /// the halves differ. Two writers, four readers, both read paths
    /// (the first read turns the bias on, revocations turn it off).
    #[cfg_attr(miri, ignore = "slow under Miri")]
    #[test]
    fn readers_never_see_a_torn_value() {
        let lock = Arc::new(MapLock::new([0u64; 2]));
        let stop = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for w in 0..2u64 {
            let (lock, stop) = (Arc::clone(&lock), Arc::clone(&stop));
            handles.push(thread::spawn(move || {
                let mut n = w;
                while !stop.load(Ordering::Relaxed) {
                    n += 2;
                    let mut g = lock.write();
                    g[0] = n;
                    g[1] = n;
                }
            }));
        }
        for _ in 0..4 {
            let (lock, stop) = (Arc::clone(&lock), Arc::clone(&stop));
            handles.push(thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let g = lock.read();
                    assert_eq!(g[0], g[1], "torn read");
                    reads += 1;
                }
                assert!(reads > 0);
            }));
        }
        thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().expect("thread panicked");
        }
    }

    /// A thread that holds a counted read takes a second one while a
    /// writer waits (`W` set): the writer must step back.
    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn nested_read_while_a_writer_waits_does_not_deadlock() {
        finishes_within(10, || {
            let lock = Arc::new(MapLock::new(0u64));
            // Keep the bias off so the first read is counted in the word.
            lock.inhibit_until.store(u64::MAX, Ordering::Relaxed);
            let outer = lock.read();
            assert_eq!(outer.slot, SLOTS, "counted read expected");
            let writer = {
                let lock = Arc::clone(&lock);
                thread::spawn(move || *lock.write() += 1)
            };
            // Let the writer raise `W`.
            let t = Instant::now();
            while lock.word.0.load(Ordering::Relaxed) & W == 0 {
                assert!(t.elapsed() < Duration::from_secs(5), "writer never waited");
                thread::yield_now();
            }
            let inner = lock.read();
            assert_eq!(*inner, 0);
            drop(inner);
            drop(outer);
            writer.join().expect("writer");
            assert_eq!(*lock.read(), 1);
        });
    }

    /// A thread that holds a fast (slot) read takes a second one while a
    /// writer revokes the bias (holds `R`, waits for the slots): the
    /// nested read is counted in the word and the writer gets in after.
    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn nested_read_during_a_revocation_does_not_deadlock() {
        finishes_within(10, || {
            let lock = Arc::new(MapLock::new(0u64));
            drop(lock.read()); // turns the bias on
            let outer = lock.read();
            assert!(outer.slot < SLOTS, "slot read expected");
            let writer = {
                let lock = Arc::clone(&lock);
                thread::spawn(move || *lock.write() += 1)
            };
            let t = Instant::now();
            while lock.word.0.load(Ordering::Relaxed) & R == 0 {
                assert!(t.elapsed() < Duration::from_secs(5), "writer never revoked");
                thread::yield_now();
            }
            let inner = lock.read();
            assert_eq!(*inner, 0);
            drop(inner);
            drop(outer);
            writer.join().expect("writer");
            assert_eq!(*lock.read(), 1);
        });
    }

    /// Readers that keep the lock busy do not starve a writer: new
    /// readers hold off while it waits (review F-8).
    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn steady_readers_do_not_starve_a_writer() {
        let lock = Arc::new(MapLock::new(0u64));
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (lock, stop) = (Arc::clone(&lock), Arc::clone(&stop));
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _a = lock.read();
                        let _b = lock.read(); // overlapping, as a nested view
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        for _ in 0..100 {
            *lock.write() += 1;
        }
        let took = t.elapsed();
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().expect("reader");
        }
        assert_eq!(*lock.read(), 100);
        assert!(took < Duration::from_secs(5), "100 writes took {took:?}");
    }

    /// The other direction: a writer that takes the lock again as soon as
    /// it lets go (a resize loop) must not starve readers. Each write holds
    /// the lock for about 20 µs, as a remap does.
    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn a_relocking_writer_does_not_starve_readers() {
        let lock = Arc::new(MapLock::new(0u64));
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (lock, stop) = (Arc::clone(&lock), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut g = lock.write();
                    *g += 1;
                    let held = Instant::now();
                    while held.elapsed() < Duration::from_micros(20) {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let lock = Arc::clone(&lock);
                thread::spawn(move || {
                    for _ in 0..2_000 {
                        std::hint::black_box(*lock.read());
                    }
                })
            })
            .collect();
        for r in readers {
            r.join().expect("reader");
        }
        let took = t.elapsed();
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer");
        assert!(
            took < Duration::from_secs(10),
            "4 x 2,000 reads took {took:?}"
        );
    }

    /// One thread writes all the time and holds the lock for 5 ms each
    /// time. How often does it get the lock while `wait` waits for it once?
    /// The median of 41 tries.
    fn overtaken(wait: impl Fn(&MapLock<u64>)) -> u64 {
        let lock = Arc::new(MapLock::new(0u64));
        let stop = Arc::new(AtomicBool::new(false));
        let busy = {
            let (lock, stop) = (Arc::clone(&lock), Arc::clone(&stop));
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut g = lock.write();
                    g.add_written(1);
                    *g += 1;
                    let held = Instant::now();
                    while held.elapsed() < Duration::from_millis(5) {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        let mut counts: Vec<u64> = (0..41)
            .map(|_| {
                thread::sleep(Duration::from_millis(3));
                let before = lock.written();
                wait(&lock);
                lock.written() - before
            })
            .collect();
        stop.store(true, Ordering::Relaxed);
        busy.join().expect("busy writer");
        counts.sort_unstable();
        counts[counts.len() / 2]
    }

    /// A thread that writes all the time must let a waiting reader in after
    /// about a millisecond, and not when the reader gets lucky.
    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn a_busy_writer_lets_a_waiting_reader_in() {
        let n = overtaken(|lock| drop(lock.read()));
        assert!(n <= 3, "the writer went first {n} times");
    }

    #[cfg_attr(miri, ignore = "timing-based")]
    #[test]
    fn a_busy_writer_lets_a_waiting_writer_in() {
        let n = overtaken(|lock| drop(lock.write()));
        assert!(n <= 3, "the busy writer went first {n} times");
    }

    #[test]
    fn downgrade_keeps_writers_out_until_the_read_ends() {
        let lock = Arc::new(MapLock::new(1u64));
        let mut w = lock.write();
        *w = 2;
        let r = WriteGuard::downgrade(w);
        assert_eq!(*r, 2);
        assert!(
            lock.try_write().is_none(),
            "writer got in past a downgraded guard"
        );
        assert!(
            lock.try_read().is_some(),
            "readers may share a downgraded guard"
        );
        drop(r);
        assert!(lock.try_write().is_some());
    }

    #[test]
    fn try_paths_never_wait() {
        let lock = MapLock::new(0u64);
        {
            let _w = lock.write();
            assert!(lock.try_read().is_none());
            assert!(lock.try_write().is_none());
        }
        {
            let _r = lock.read();
            assert!(lock.try_write().is_none());
            assert!(lock.try_read().is_some());
        }
        drop(lock.read()); // bias on
        {
            let _r = lock.read(); // slot read
            assert!(
                lock.try_write().is_none(),
                "try_write ignored a slot reader"
            );
        }
        assert!(lock.try_write().is_some());
        // A failed try_write during a revocation put the bias back, and
        // the next write still sees every reader.
        assert_eq!(lock.word.0.load(Ordering::Relaxed) & (X | W | COUNT), 0);
    }

    #[test]
    fn read_unless_waits_until_cancelled() {
        finishes_within(10, || {
            let lock = MapLock::new(0u32);
            // Free: the question is never asked.
            assert!(lock.read_unless(|| unreachable!()).is_some());

            let writer = lock.write();
            let asked = AtomicU64::new(0);
            let read = lock.read_unless(|| asked.fetch_add(1, Ordering::Relaxed) == 100);
            assert!(read.is_none(), "a reader got in beside the writer");
            assert_eq!(asked.load(Ordering::Relaxed), 101);
            drop(writer);

            // Giving up left nothing behind: both kinds of access work.
            drop(lock.read_unless(|| false).expect("read"));
            drop(lock.try_write().expect("write"));
        });
    }

    #[test]
    fn get_mut_and_guards_see_the_same_value() {
        let mut lock = MapLock::new(5u64);
        *lock.get_mut() = 6;
        assert_eq!(*lock.read(), 6);
        *lock.write() = 7;
        assert_eq!(*lock.get_mut(), 7);
    }
}

#[cfg(all(test, mmap_io_loom))]
mod loom_tests {
    //! `RUSTFLAGS="--cfg mmap_io_loom" LOOM_MAX_PREEMPTIONS=3 cargo test --release --lib map_lock::loom_tests`
    use super::*;
    use loom::cell::UnsafeCell as Cell;
    use loom::sync::Arc;
    use loom::thread;

    /// Data guarded by the lock; loom checks every access for a race.
    struct Data(Cell<u64>);
    // SAFETY: only accessed through `MapLock` guards in these models
    // (loom reports any access the lock does not order).
    unsafe impl Sync for Data {}

    fn new_lock() -> Arc<MapLock<Data>> {
        Arc::new(MapLock::new(Data(Cell::new(0))))
    }

    fn read(lock: &MapLock<Data>) -> u64 {
        let g = lock.read();
        g.0.with(|p| unsafe { *p })
    }

    fn write(lock: &MapLock<Data>, v: u64) {
        let g = lock.write();
        g.0.with_mut(|p| unsafe { *p = v });
    }

    /// Nothing is left in the word but the bias and `P`, which a thread
    /// sets before it finds out that it need not park.
    fn assert_free(lock: &MapLock<Data>) {
        let v = lock.word.0.load(Ordering::Relaxed);
        assert_eq!(v & !(B | P), 0, "left in the word: {v:#x}");
    }

    /// A writer that takes the lock again at once, and a reader that has to
    /// wait for its turn. The turn must not be left behind: it would hold
    /// up every later writer.
    #[test]
    fn a_turn_does_not_outlive_its_reader() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || {
                write(&l2, 1);
                write(&l2, 2);
            });
            assert!(read(&lock) <= 2);
            t.join().unwrap();
            assert_free(&lock);
        });
    }

    /// The same for a waiting writer.
    #[test]
    fn a_turn_does_not_outlive_its_writer() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || {
                write(&l2, 1);
                write(&l2, 2);
            });
            write(&lock, 3);
            t.join().unwrap();
            assert_free(&lock);
        });
    }

    /// Two threads that may both ask for a turn, against one that holds the
    /// lock: a reader with the bias on and a writer. At most two
    /// preemptions: with three it does not finish in 25 minutes.
    #[test]
    fn two_turns_at_once() {
        let mut model = loom::model::Builder::new();
        model.preemption_bound = Some(model.preemption_bound.map_or(2, |n| n.min(2)));
        model.check(|| {
            let lock = new_lock();
            drop(lock.read()); // turns the bias on
            let (l2, l3) = (Arc::clone(&lock), Arc::clone(&lock));
            let w = thread::spawn(move || write(&l2, 1));
            let r = thread::spawn(move || assert!(read(&l3) <= 2));
            write(&lock, 2);
            w.join().unwrap();
            r.join().unwrap();
            assert_free(&lock);
        });
    }

    /// A reader and a writer, bias off at the start.
    #[test]
    fn reader_vs_writer() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 1));
            let v = read(&lock);
            assert!(v == 0 || v == 1);
            t.join().unwrap();
        });
    }

    /// A reader on the fast path (bias on) and a writer that revokes.
    #[test]
    fn fast_reader_vs_revoking_writer() {
        loom::model(|| {
            let lock = new_lock();
            drop(lock.read()); // turns the bias on
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 1));
            let v = read(&lock);
            assert!(v == 0 || v == 1);
            t.join().unwrap();
        });
    }

    /// `add_written` is a plain load and store, so the lock alone has to
    /// keep two writers from losing each other's bytes; a thread without
    /// the lock sees a sum that was true at some point.
    #[test]
    fn written_bytes_are_never_lost() {
        loom::model(|| {
            let lock = new_lock();
            drop(lock.read()); // turns the bias on
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || l2.write().add_written(1));
            let seen = lock.written();
            assert!(seen <= 1);
            lock.write().add_written(2);
            assert!(lock.written() >= 2);
            t.join().unwrap();
            assert_eq!(lock.written(), 3);
        });
    }

    #[test]
    fn two_writers() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 1));
            write(&lock, 2);
            t.join().unwrap();
            let v = read(&lock);
            assert!(v == 1 || v == 2);
        });
    }

    /// The bias comes back after a revocation and is revoked again.
    #[test]
    fn bias_reenabled_then_revoked() {
        loom::model(|| {
            let lock = new_lock();
            drop(lock.read());
            write(&lock, 1); // revokes
            drop(lock.read()); // turns it back on (loom ignores the inhibit)
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 2));
            let v = read(&lock);
            assert!(v == 1 || v == 2);
            t.join().unwrap();
        });
    }

    /// A thread holding a read takes another while a writer waits: must
    /// terminate (the writer steps back), and stay race-free.
    #[test]
    fn nested_read_vs_writer_terminates() {
        loom::model(|| {
            let lock = new_lock();
            drop(lock.read()); // bias on: the outer read takes a slot
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 1));
            let outer = lock.read();
            let inner = lock.read();
            let a = outer.0.with(|p| unsafe { *p });
            let b = inner.0.with(|p| unsafe { *p });
            assert_eq!(a, b);
            drop(inner);
            drop(outer);
            t.join().unwrap();
        });
    }

    /// A guard taken on one thread and moved to another (guards are
    /// `Send`) leaves the per-thread hint wrong: the receiving thread's
    /// nested read waits behind `W`, so the writer, mid-revocation, must
    /// step back, and must leave `B` set so its retry scans again while
    /// the moved guard's slot is still taken.
    #[test]
    fn moved_guard_nested_read_vs_writer() {
        loom::model(|| {
            // 'static guards for the moved-guard thread; the lock is
            // freed by the OS with the test process.
            let lock: &'static MapLock<Data> =
                Box::leak(Box::new(MapLock::new(Data(Cell::new(0)))));
            drop(lock.read()); // bias on: the next read takes a slot
            let outer = lock.read();
            let w = thread::spawn(move || write(lock, 1));
            let t = thread::spawn(move || {
                // Nothing orders this read against the writer: it races
                // unless the writer is still kept out by the slot.
                let before = outer.0.with(|p| unsafe { *p });
                let inner = lock.read();
                let a = inner.0.with(|p| unsafe { *p });
                drop(inner);
                let b = outer.0.with(|p| unsafe { *p });
                assert_eq!(before, b);
                assert_eq!(a, b);
                drop(outer);
            });
            t.join().unwrap();
            w.join().unwrap();
        });
    }

    /// The bias must not come on while a writer revokes it. The outer
    /// read is counted while the bias is off; before it gets to turn the
    /// bias on, the other thread does so and then starts to revoke it.
    /// If the late reader then set `B`, its nested read would take a slot
    /// that the writer has already scanned, and the writer would take the
    /// lock once the outer read ended.
    #[test]
    fn late_bias_vs_revoking_writer() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || {
                drop(l2.read()); // turns the bias on
                write(&l2, 1); // revokes it
            });
            let outer = lock.read();
            let inner = lock.read();
            drop(outer);
            let _ = inner.0.with(|p| unsafe { *p });
            drop(inner);
            t.join().unwrap();
        });
    }

    /// A downgraded writer shares with readers, excludes writers.
    #[test]
    fn downgrade_vs_writer() {
        loom::model(|| {
            let lock = new_lock();
            let l2 = Arc::clone(&lock);
            let t = thread::spawn(move || write(&l2, 2));
            let mut g = lock.write();
            g.0.with_mut(|p| unsafe { *p = 1 });
            let r = WriteGuard::downgrade(g);
            let v = r.0.with(|p| unsafe { *p });
            assert!(v == 1 || v == 2);
            drop(r);
            t.join().unwrap();
        });
    }

    /// The models have teeth: the same accesses without the lock race.
    #[test]
    #[should_panic(expected = "Causality violation")]
    fn the_models_catch_a_missing_lock() {
        loom::model(|| {
            let data = Arc::new(Data(Cell::new(0)));
            let d2 = Arc::clone(&data);
            let t = thread::spawn(move || d2.0.with_mut(|p| unsafe { *p = 1 }));
            let _ = data.0.with(|p| unsafe { *p });
            t.join().unwrap();
        });
    }
}
