//! Lock-free registration of plain views and copies for the view
//! registry (`views.rs`).
//!
//! The registry has to know every plain view (`MappedSlice`, iterator
//! item) and every running copy (`read_into`, `touch`) of a writable
//! mapping, so that an atomic view is never created over bytes that are
//! being read plainly. Before this module, each plain view took a shard
//! mutex twice and each copy took the atomic set's read lock: one or two
//! shared cache lines per call, which cost about 25 ns on one thread and
//! stopped reads of one mapping from scaling with threads.
//!
//! Here a plain view or a copy publishes its byte range in one of
//! [`SLOTS`] slots, each on its own cache line, near its thread's home
//! slot, and then checks the number of live atomic views. An atomic view
//! announces itself by incrementing that number, and then scans the
//! slots. This is the same Dekker handshake as the mapping lock (see
//! `map_lock.rs`): with `SeqCst` on the publish, the announce and both
//! checks, at least one side sees the other.
//!
//! - The plain side sees no atomic view: an atomic view that registers
//!   later finds the slot in its scan, and fails (plain view) or waits
//!   for it to end (copy, which runs no user code).
//! - The plain side sees an atomic view: it falls back to the atomic
//!   set's lock, as before, to check for overlap (plain view) or to copy
//!   the bytes of atomic views with atomic loads (copy).
//!
//! **One publish for lock and range.** A view or copy also needs a read
//! guard, and a guard on the lock's fast path already sits in a slot of
//! its own. So the range usually goes there: the reader puts
//! [`range_word`] in the lock's slot (`MapLock::read_with`) instead of a
//! bare mark, and then checks the number of live atomic views. The atomic
//! side scans the lock's slots as well as the ones here. A reader that
//! the lock counted in its word instead of a slot, or whose range does
//! not fit, uses the slots here.
//!
//! A slot is one word holding the whole range: on 64-bit targets 40 bits
//! of start, 22 bits of length and 2 bits of kind (on 32-bit targets 20,
//! 10 and 2). Publishing is one compare-and-swap from free, releasing one
//! store, and a scanner reads a range in one load. Ranges that do not fit
//! (on 64-bit targets an offset past 1 TiB or a length of 4 MiB or more),
//! and callers whose probed slots are all taken, fall back to the
//! registry's shard mutexes (plain views) or the atomic set's lock
//! (copies), as before.

#[cfg(mmap_io_loom)]
use loom::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(mmap_io_loom))]
use std::sync::atomic::{AtomicUsize, Ordering};

/// A slot word, here and in the mapping's lock (loom's type under loom).
pub(crate) type SlotWord = AtomicUsize;

/// Slots per registry. Two under loom keeps the models small.
const SLOTS: usize = if cfg!(mmap_io_loom) { 2 } else { 64 };
/// Slots a caller tries, from its home slot, before giving up.
const PROBES: usize = if cfg!(mmap_io_loom) { 2 } else { 4 };

/// A free slot.
const FREE: usize = 0;
/// The low two bits: what the slot holds.
const KIND_BITS: u32 = 2;
/// Kind 1 is not used here: a word of 1 in a slot of the mapping's lock
/// is a reader that gives no range (`map_lock::NO_RANGE`).
///
/// A plain view lives over the range.
const VIEW: usize = 2;
/// A copy is reading the range; it ends without running user code.
const COPY: usize = 3;
/// Bits for the length, above the kind.
const LEN_BITS: u32 = if usize::BITS >= 64 { 22 } else { 10 };
/// Bits for the start, above the length.
const START_BITS: u32 = usize::BITS - KIND_BITS - LEN_BITS;

/// The slot word for `[start, end)`, or `None` if it does not fit.
#[inline]
fn pack(start: usize, end: usize, kind: usize) -> Option<usize> {
    let len = end - start;
    if start >> START_BITS != 0 || len >> LEN_BITS != 0 {
        return None;
    }
    Some(start << (KIND_BITS + LEN_BITS) | len << KIND_BITS | kind)
}

/// The word for `[offset, offset + len)` in the reader slot of the
/// mapping's lock, or `NO_RANGE` if the range does not fit.
#[inline]
pub(crate) fn range_word(offset: u64, len: u64, kind: Kind) -> usize {
    let range = usize::try_from(offset)
        .ok()
        .zip(usize::try_from(len).ok())
        .and_then(|(start, len)| Some((start, start.checked_add(len)?)));
    range
        .and_then(|(start, end)| pack(start, end, kind.bits()))
        .unwrap_or(crate::map_lock::NO_RANGE)
}

/// `(start, end, kind)` of a non-free slot word.
#[inline]
fn unpack(w: usize) -> (usize, usize, usize) {
    let start = w >> (KIND_BITS + LEN_BITS);
    let len = (w >> KIND_BITS) & ((1 << LEN_BITS) - 1);
    (start, start + len, w & ((1 << KIND_BITS) - 1))
}

/// The handshake orderings; see `hs` in `map_lock.rs`, which this
/// mirrors: `SeqCst` accesses in production, and under loom the fenced
/// form, which loom checks exactly.
#[cfg(not(mmap_io_loom))]
mod hs {
    use super::Ordering;
    /// A caller publishes its slot.
    pub(super) const PUBLISH: Ordering = Ordering::SeqCst;
    /// An atomic view announces itself.
    pub(super) const ANNOUNCE: Ordering = Ordering::SeqCst;
    /// Either side loads the other's location.
    pub(super) const CHECK: Ordering = Ordering::SeqCst;
    #[inline(always)]
    pub(super) fn handshake() {}
}

#[cfg(mmap_io_loom)]
mod hs {
    use loom::sync::atomic::{fence, Ordering};
    pub(super) const PUBLISH: Ordering = Ordering::Relaxed;
    pub(super) const ANNOUNCE: Ordering = Ordering::Relaxed;
    pub(super) const CHECK: Ordering = Ordering::Acquire;
    #[inline]
    pub(super) fn handshake() {
        fence(Ordering::SeqCst);
    }
}

#[repr(align(64))]
struct Slot(AtomicUsize);

/// What a published slot is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// A plain view: an overlapping atomic view fails.
    View,
    /// A copy: an overlapping atomic view waits for it.
    Copy,
}

impl Kind {
    #[inline]
    fn bits(self) -> usize {
        match self {
            Kind::View => VIEW,
            Kind::Copy => COPY,
        }
    }
}

/// An atomic view overlaps a published plain view.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ViewOverlap;

/// The slots of one registry and its count of live atomic views.
pub(crate) struct SlotTable {
    slots: Box<[Slot]>,
    /// Live atomic views of the mapping (announced or registered).
    atomic_live: AtomicUsize,
}

impl Default for SlotTable {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn overlaps(a0: usize, a1: usize, b0: usize, b1: usize) -> bool {
    a0 < b1 && b0 < a1
}

/// Whether a slot holds no plain view of any byte of `[start, end)`.
/// Waits for a copy of such bytes: it ends without running user code.
fn clear_of(slot: &AtomicUsize, start: usize, end: usize) -> bool {
    let mut waits = 0u32;
    loop {
        let w = slot.load(hs::CHECK);
        if w == FREE || w == crate::map_lock::NO_RANGE {
            return true;
        }
        let (a, b, kind) = unpack(w);
        if !overlaps(a, b, start, end) {
            return true;
        }
        if kind == VIEW {
            return false;
        }
        waits += 1;
        snooze(waits);
    }
}

impl SlotTable {
    pub(crate) fn new() -> Self {
        Self {
            slots: (0..SLOTS).map(|_| Slot(AtomicUsize::new(FREE))).collect(),
            atomic_live: AtomicUsize::new(0),
        }
    }

    /// Publish `[start, end)` as `kind`, then check for atomic views.
    /// `Some((slot, no_atomics))` on success, where `no_atomics` says
    /// that no atomic view was live at the check (so none can come to
    /// overlap without seeing the slot); `None` if the range does not
    /// fit a slot or the probed slots were taken. The slot stays
    /// published until [`release`](Self::release).
    #[inline]
    pub(crate) fn publish(&self, start: usize, end: usize, kind: Kind) -> Option<(usize, bool)> {
        let word = pack(start, end, kind.bits())?;
        let home = crate::map_lock::thread_index() % SLOTS;
        for probe in 0..PROBES {
            let i = (home + probe) % SLOTS;
            let slot = &self.slots[i].0;
            if slot.load(Ordering::Relaxed) == FREE
                && slot
                    .compare_exchange(FREE, word, hs::PUBLISH, Ordering::Relaxed)
                    .is_ok()
            {
                hs::handshake();
                let no_atomics = self.atomic_live.load(hs::CHECK) == 0;
                return Some((i, no_atomics));
            }
        }
        None
    }

    /// End a publication.
    #[inline]
    pub(crate) fn release(&self, i: usize) {
        debug_assert_ne!(self.slots[i].0.load(Ordering::Relaxed), FREE);
        self.slots[i].0.store(FREE, Ordering::Release);
    }

    /// After a reader published its range in a slot of the mapping's lock
    /// ([`range_word`]): whether no atomic view is live. The lock's own
    /// handshake ran after the publish, so one publish serves both.
    #[inline]
    pub(crate) fn none_live_after_publish(&self) -> bool {
        self.atomic_live.load(hs::CHECK) == 0
    }

    /// Whether an atomic view is announced. For the overflow shards,
    /// whose mutex orders this load after any announcement that missed
    /// the shard's entry (see "Protocol" in `views.rs`).
    #[inline]
    pub(crate) fn atomics_live_now(&self) -> bool {
        self.atomic_live.load(Ordering::SeqCst) != 0
    }

    /// Announce an atomic view of `[start, end)`, then scan the slots:
    /// `lock_slots`, those of the mapping's lock, and this table's.
    /// Fails if a published plain view overlaps; waits for overlapping
    /// copies to end. On failure the announcement is withdrawn; on
    /// success it stays until [`retire`](Self::retire).
    ///
    /// The caller serializes atomic registrations (the atomic set's
    /// write lock) and scans its overflow shards after this succeeds.
    pub(crate) fn announce_and_scan<'s>(
        &self,
        lock_slots: impl Iterator<Item = &'s AtomicUsize>,
        start: usize,
        end: usize,
    ) -> Result<(), ViewOverlap> {
        self.atomic_live.fetch_add(1, hs::ANNOUNCE);
        hs::handshake();
        let mut own_slots = self.slots.iter().map(|s| &s.0);
        let mut lock_slots = lock_slots;
        if lock_slots.all(|s| clear_of(s, start, end)) && own_slots.all(|s| clear_of(s, start, end))
        {
            return Ok(());
        }
        self.retire();
        Err(ViewOverlap)
    }

    /// Withdraw one announcement (an atomic view ended or failed).
    #[inline]
    pub(crate) fn retire(&self) {
        self.atomic_live.fetch_sub(1, Ordering::Release);
    }

    /// Live atomic views (tests).
    #[cfg(test)]
    pub(crate) fn atomic_count(&self) -> usize {
        self.atomic_live.load(Ordering::SeqCst)
    }
}

#[cfg(not(mmap_io_loom))]
fn snooze(waits: u32) {
    if waits < 64 {
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
}

/// Under loom: yield; stop exploring a branch that spins long (see
/// `Waiter::snooze` in `map_lock.rs`), and fail if it never ends.
#[cfg(mmap_io_loom)]
#[track_caller]
fn snooze(waits: u32) {
    if waits == 50 {
        loom::skip_branch();
    }
    assert!(waits <= 5_000, "view slots: no progress");
    loom::thread::yield_now();
}

#[cfg(all(test, not(mmap_io_loom)))]
mod tests {
    use super::*;

    #[test]
    fn views_and_atomics_exclude_each_other_only_on_overlap() {
        let t = SlotTable::new();
        let (v, clear) = t.publish(0, 16, Kind::View).expect("slot");
        assert!(clear, "no atomic view yet");
        assert_eq!(
            t.announce_and_scan(std::iter::empty(), 8, 24),
            Err(ViewOverlap)
        );
        assert_eq!(t.atomic_count(), 0, "a failed announcement is withdrawn");
        t.announce_and_scan(std::iter::empty(), 16, 24)
            .expect("disjoint");
        let (w, clear) = t.publish(16, 32, Kind::View).expect("slot");
        assert!(!clear, "an atomic view is live: the caller must check");
        t.release(w);
        t.release(v);
        t.announce_and_scan(std::iter::empty(), 0, 16)
            .expect("view released");
        t.retire();
        t.retire();
        assert_eq!(t.atomic_count(), 0);
    }

    #[test]
    fn ranges_pack_exactly_or_not_at_all() {
        let max_start = (1usize << START_BITS) - 1;
        let max_len = (1usize << LEN_BITS) - 1;
        for &(s, e) in &[
            (0, 0),
            (0, 1),
            (4096, 4104),
            (max_start, max_start + max_len),
        ] {
            let w = pack(s, e, VIEW).expect("fits");
            assert_ne!(w, FREE);
            assert_eq!(unpack(w), (s, e, VIEW));
        }
        assert_eq!(pack(0, max_len + 1, COPY), None, "length too large");
        assert_eq!(
            pack(max_start + 1, max_start + 2, VIEW),
            None,
            "start too large"
        );
        let t = SlotTable::new();
        assert!(t.publish(0, max_len + 1, Kind::Copy).is_none());
    }

    #[test]
    fn range_words_never_look_free_or_rangeless() {
        use crate::map_lock::NO_RANGE;
        for (offset, len) in [(0, 0), (0, 1), (4096, 64), (1 << 20, 100)] {
            for kind in [Kind::View, Kind::Copy] {
                let w = range_word(offset, len, kind);
                if w != NO_RANGE {
                    let (start, end, bits) = unpack(w);
                    assert_eq!((start as u64, (end - start) as u64), (offset, len));
                    assert_eq!(bits, kind.bits());
                    assert!(w > NO_RANGE);
                }
            }
        }
        for (offset, len) in [(u64::MAX, 1), (1, u64::MAX), (0, 1 << 40), (1 << 60, 8)] {
            assert_eq!(range_word(offset, len, Kind::View), NO_RANGE);
        }
    }

    #[test]
    fn released_slots_are_reused_and_probes_are_bounded() {
        let t = SlotTable::new();
        let held: Vec<_> = (0..PROBES)
            .map(|i| t.publish(i, i + 1, Kind::View).expect("slot").0)
            .collect();
        assert!(
            t.publish(100, 101, Kind::View).is_none(),
            "all probed slots taken"
        );
        for i in held {
            t.release(i);
        }
        let (i, _) = t.publish(100, 101, Kind::View).expect("reused");
        t.release(i);
    }

    #[test]
    fn an_atomic_view_waits_for_an_overlapping_copy() {
        use std::sync::Arc;
        let t = Arc::new(SlotTable::new());
        let (c, _) = t.publish(0, 64, Kind::Copy).expect("slot");
        let t2 = Arc::clone(&t);
        let atomic = std::thread::spawn(move || t2.announce_and_scan(std::iter::empty(), 0, 8));
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(
            !atomic.is_finished(),
            "the atomic view must wait for the copy"
        );
        t.release(c);
        atomic.join().expect("join").expect("copy ended");
    }
}

#[cfg(all(test, mmap_io_loom))]
mod loom_tests {
    //! `RUSTFLAGS="--cfg mmap_io_loom" cargo test --release --lib view_slots::loom_tests`
    use super::*;
    use loom::sync::Arc;
    use loom::thread;

    /// A plain view and an overlapping atomic view race: never both
    /// succeed.
    #[test]
    fn view_vs_atomic_never_both_succeed() {
        loom::model(|| {
            let t = Arc::new(SlotTable::new());
            let t2 = Arc::clone(&t);
            let h = thread::spawn(move || t2.announce_and_scan(std::iter::empty(), 8, 16).is_ok());
            let view_ok = match t.publish(0, 16, Kind::View) {
                // The registry would now check the atomic set and, with
                // an overlapping atomic view in it, fail.
                Some((_, clear)) => clear,
                None => false,
            };
            let atomic_ok = h.join().unwrap();
            assert!(!(view_ok && atomic_ok), "overlapping views both registered");
        });
    }

    /// A copy that saw no atomic view finishes before an overlapping
    /// atomic view is registered; loom checks the plain read of the data
    /// against the atomic view's write.
    #[test]
    fn copy_vs_atomic_never_race() {
        use loom::cell::UnsafeCell;
        struct Data(UnsafeCell<u64>);
        // SAFETY: accesses are ordered by the protocol under test (loom
        // reports any that are not).
        unsafe impl Sync for Data {}
        loom::model(|| {
            let t = Arc::new(SlotTable::new());
            let d = Arc::new(Data(UnsafeCell::new(0)));
            let (t2, d2) = (Arc::clone(&t), Arc::clone(&d));
            let h = thread::spawn(move || {
                if t2.announce_and_scan(std::iter::empty(), 0, 8).is_ok() {
                    // Stands in for the atomic view's store.
                    d2.0.with_mut(|p| unsafe { *p = 1 });
                }
            });
            if let Some((i, clear)) = t.publish(0, 8, Kind::Copy) {
                if clear {
                    let _ = d.0.with(|p| unsafe { *p });
                }
                t.release(i);
            }
            h.join().unwrap();
        });
    }

    /// A slot released and reused while an atomic view scans it.
    /// Neither range overlaps the atomic view, so it must succeed.
    #[test]
    fn scan_never_reads_a_torn_range() {
        loom::model(|| {
            let t = Arc::new(SlotTable::new());
            let (i, _) = t.publish(0, 8, Kind::View).unwrap();
            let t2 = Arc::clone(&t);
            let h =
                thread::spawn(move || t2.announce_and_scan(std::iter::empty(), 100, 108).is_ok());
            t.release(i);
            if let Some((j, _)) = t.publish(200, 208, Kind::View) {
                t.release(j);
            }
            assert!(h.join().unwrap(), "disjoint atomic view refused");
        });
    }

    /// A mapping lock whose bias is on, so that readers use its slots.
    fn biased_lock() -> crate::map_lock::MapLock<()> {
        let lock = crate::map_lock::MapLock::new(());
        drop(lock.read());
        lock
    }

    /// A view whose range is in the slot of its own read guard, against an
    /// overlapping atomic view: `scan_lock` says whether the atomic side
    /// looks at the lock's slots.
    fn guarded_view_vs_atomic(scan_lock: bool) {
        let s = Arc::new((biased_lock(), SlotTable::new()));
        let s2 = Arc::clone(&s);
        let h = thread::spawn(move || {
            let _guard = s2.0.read();
            let words = s2.0.slot_words().filter(|_| scan_lock);
            s2.1.announce_and_scan(words, 8, 16).is_ok()
        });
        let word = range_word(0, 16, Kind::View);
        let guard = s.0.read_with(word);
        let view_ok = guard.in_slot() && s.1.none_live_after_publish();
        let atomic_ok = h.join().unwrap();
        drop(guard);
        assert!(!(view_ok && atomic_ok), "overlapping views both registered");
    }

    #[test]
    fn a_range_in_the_guards_slot_keeps_atomic_views_out() {
        loom::model(|| guarded_view_vs_atomic(true));
    }

    /// The model above has teeth: an atomic side that does not scan the
    /// lock's slots misses the view.
    #[test]
    #[should_panic(expected = "overlapping views both registered")]
    fn the_models_catch_an_unscanned_lock() {
        loom::model(|| guarded_view_vs_atomic(false));
    }

    /// A copy under a guard that holds its range: the atomic view waits
    /// for the guard to go (or for the range to be withdrawn), and loom
    /// checks the plain read against the atomic view's write.
    #[test]
    fn a_copy_under_its_guard_never_races() {
        use loom::cell::UnsafeCell;
        struct Data(UnsafeCell<u64>);
        // SAFETY: accesses are ordered by the protocol under test (loom
        // reports any that are not).
        unsafe impl Sync for Data {}
        loom::model(|| {
            let s = Arc::new((biased_lock(), SlotTable::new(), Data(UnsafeCell::new(0))));
            let s2 = Arc::clone(&s);
            let h = thread::spawn(move || {
                let _guard = s2.0.read();
                if s2.1.announce_and_scan(s2.0.slot_words(), 0, 8).is_ok() {
                    // Stands in for the atomic view's store.
                    s2.2 .0.with_mut(|p| unsafe { *p = 1 });
                }
            });
            let guard = s.0.read_with(range_word(0, 8, Kind::Copy));
            if guard.in_slot() {
                if s.1.none_live_after_publish() {
                    let _ = s.2 .0.with(|p| unsafe { *p });
                } else {
                    guard.clear_range();
                }
            }
            drop(guard);
            h.join().unwrap();
        });
    }

    /// The models have teeth: without the announcement a view and an
    /// overlapping atomic view both succeed.
    #[test]
    #[should_panic(expected = "overlapping views both registered")]
    fn the_models_catch_a_missing_announcement() {
        loom::model(|| {
            let t = Arc::new(SlotTable::new());
            let t2 = Arc::clone(&t);
            // An atomic side that only scans, without announcing.
            let h = thread::spawn(move || {
                let w = t2.slots[0].0.load(Ordering::Acquire);
                w == FREE || unpack(w).2 != VIEW
            });
            let view_ok = matches!(t.publish(0, 16, Kind::View), Some((_, true)));
            let atomic_ok = h.join().unwrap();
            assert!(!(view_ok && atomic_ok), "overlapping views both registered");
        });
    }
}
