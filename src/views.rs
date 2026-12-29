//! Run-time exclusion between atomic views and plain byte access.
//!
//! An atomic view (`AtomicView`, `AtomicSliceView`) and a plain view
//! (`MappedSlice`, iterator items) of a writable mapping both hold read
//! guards, so the mapping lock alone lets them coexist. If they cover
//! the same bytes, an atomic store races with the non-atomic reads of
//! the `&[u8]`, which is undefined behavior in the Rust memory model
//! (and a `&[u8]` asserts that its bytes do not change at all while it
//! is alive). Two atomic views of different element sizes over the
//! same bytes are mixed-size atomic accesses, which are undefined
//! behavior too.
//!
//! [`ViewRegistry`] tracks the byte ranges of every live view of one
//! mapping and refuses the combinations that would overlap:
//!
//! - a plain view over a range that overlaps a live atomic view;
//! - an atomic view over a range that overlaps a live plain view, or a
//!   live atomic view with a different element size.
//!
//! Disjoint ranges never conflict, so a header of atomic counters next
//! to plain data keeps working. Copying reads (`read_into`, snapshots
//! for iterator items, page touching) do not create views: while no
//! atomic view is live they publish their range for the duration of the
//! copy (an atomic view over it waits for the copy), and otherwise they
//! hold the atomic set's read lock for the copy and read bytes covered by
//! an atomic view with atomic loads of that view's element size.
//!
//! Without the `atomic` feature no atomic view can exist, and the
//! registry compiles to nothing.
//!
//! # Protocol
//!
//! Plain views and copies are published in lock-free slots: the slot of
//! their own read guard in the mapping's lock, or, if the guard has none
//! or the range does not fit, one of the registry's (`view_slots.rs`). A
//! plain view that finds no free slot there goes to one of the overflow
//! shards (each a `Mutex<Slab>`). Atomic views live in
//! one `RwLock<AtomicSet>`, with their number mirrored in the slot
//! table's count.
//!
//! - Plain registration publishes the range in a slot, then loads the
//!   count (a Dekker handshake, `SeqCst` on both sides; see
//!   `view_slots.rs`), or inserts the range into its overflow shard
//!   under the shard mutex and then loads the count. If it is zero, the
//!   registration is done without touching the atomic set. Otherwise it
//!   read-locks the atomic set and, on overlap, removes its entry again
//!   and fails.
//! - Atomic registration write-locks the atomic set, increments the
//!   count, then scans every slot of the lock and the registry (failing on an overlapping view,
//!   waiting for an overlapping copy) and locks every shard in turn and
//!   scans it. On overlap it decrements the count and fails; otherwise
//!   it inserts its entry before releasing the write lock.
//!
//! Why a plain view P in a shard and an overlapping atomic view A can
//! never both succeed: both lock P's shard mutex, so one of them gets it
//! first. If P does, A's later lock of that mutex synchronizes with P's
//! unlock, so A's scan sees P's entry and A fails. If A does, A's
//! unlock synchronizes with P's later lock, so A's increment
//! happens-before P's load of the count, which therefore reads a
//! non-zero value (A's increment is only undone when A fails or its
//! view is dropped). P then waits for the read lock of the atomic set,
//! which A holds for writing until its entry is in place, and finds the
//! entry. For a P in a slot the handshake gives the same: P's check sees
//! A's increment, or A's scan sees P's slot. At most one side of a
//! conflicting pair succeeds; occasionally both fail, which is a
//! spurious `InvalidMode`, never an overlap.
//!
//! Lock order: mapping lock, then the atomic set, then one plain shard.
//! None of these locks is held while user code runs. An atomic
//! registration may wait for a published copy while it holds the atomic
//! set's write lock; a copy in a slot holds no registry lock and runs no
//! user code, so that wait always ends. A copy whose range is in its
//! guard's slot withdraws the range before it takes the atomic set's
//! lock, for the same reason.

#[cfg(feature = "atomic")]
pub(crate) use imp::AtomicReg;
pub(crate) use imp::{copy_word, view_word, PlainReg, ViewRegistry};

/// Why a view could not be registered. Turned into
/// `MmapIoError::InvalidMode` by the callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Without the `atomic` feature no atomic view exists, so registration
// never fails and the variants are never constructed.
#[cfg_attr(not(feature = "atomic"), allow(dead_code))]
pub(crate) enum Conflict {
    /// A plain view would overlap a live atomic view.
    AtomicLive,
    /// An atomic view would overlap a live plain view.
    PlainLive,
    /// An atomic view would overlap a live atomic view with a
    /// different element size.
    MixedSize,
}

impl Conflict {
    /// Message for `MmapIoError::InvalidMode`.
    pub(crate) fn message(self) -> &'static str {
        match self {
            Conflict::AtomicLive => {
                "range overlaps a live atomic view of this mapping; read those bytes through \
                 the atomic view or copy them with read_into"
            }
            Conflict::PlainLive => {
                "range overlaps a live MappedSlice or iterator item of this mapping; drop it \
                 before creating an atomic view over the same bytes"
            }
            Conflict::MixedSize => {
                "range overlaps a live atomic view with a different element size; mixed-size \
                 atomic access to the same bytes is not allowed"
            }
        }
    }
}

impl From<Conflict> for crate::errors::MmapIoError {
    fn from(c: Conflict) -> Self {
        crate::errors::MmapIoError::InvalidMode(c.message())
    }
}

/// Plain copy of mapping bytes `[from, to)` into `dst` (which starts at
/// mapping offset `dst_start`).
///
/// # Safety
///
/// `[from, to)` must be valid for reads at `base`, inside
/// `[dst_start, dst_start + dst.len())`, and not concurrently written.
unsafe fn plain_copy(base: *const u8, from: usize, to: usize, dst_start: usize, dst: &mut [u8]) {
    let out = &mut dst[from - dst_start..to - dst_start];
    // SAFETY: caller contract; `out` has exactly `to - from` bytes and
    // is a distinct Rust allocation, so the ranges do not overlap.
    unsafe { std::ptr::copy_nonoverlapping(base.add(from), out.as_mut_ptr(), to - from) };
}

/// One volatile byte read, to fault a page in.
///
/// # Safety
///
/// `base + off` must be valid for reads and not concurrently written.
unsafe fn touch_byte(base: *const u8, off: usize) {
    // SAFETY: caller contract. `black_box` keeps the read.
    let byte = unsafe { std::ptr::read_volatile(base.add(off)) };
    std::hint::black_box(byte);
}

#[cfg(feature = "atomic")]
mod imp {
    use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

    use parking_lot::{Mutex, RwLock};

    use super::{plain_copy, touch_byte, Conflict};
    use crate::map_lock::{MapLock, ReadGuard, NO_RANGE};
    use crate::view_slots::{range_word, Kind, SlotTable, SlotWord};

    /// What a reader that will lend `[offset, offset + len)` puts in its
    /// slot of the mapping's lock (`MapLock::read_with`), so that an
    /// atomic view finds the range there. `NO_RANGE` if it does not fit.
    #[inline]
    pub(crate) fn view_word(offset: u64, len: u64) -> usize {
        range_word(offset, len, Kind::View)
    }

    /// As [`view_word`], for a reader that copies the range out.
    #[inline]
    pub(crate) fn copy_word(offset: u64, len: u64) -> usize {
        range_word(offset, len, Kind::Copy)
    }

    /// Number of plain-view shards. Each thread registers its plain
    /// views in one shard, so concurrent readers rarely share a lock.
    const SHARDS: usize = 8;

    /// Shard used by the current thread, assigned round-robin.
    fn shard_index() -> usize {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static INDEX: usize = NEXT.fetch_add(1, Ordering::Relaxed) % SHARDS;
        }
        // `try_with` fails only during thread-local destruction; any
        // shard is correct, the index only spreads contention.
        INDEX.try_with(|i| *i).unwrap_or(0)
    }

    /// The ranges `[a0, a1)` and `[b0, b1)` share at least one byte.
    #[inline]
    fn overlaps(a0: usize, a1: usize, b0: usize, b1: usize) -> bool {
        a0 < b1 && b0 < a1
    }

    /// Live plain views of one shard: a slab of ranges with a free
    /// list, so registration and removal are O(1) and allocation-free
    /// once it has grown to the peak number of simultaneous views.
    #[derive(Default)]
    struct Slab {
        entries: Vec<Option<(usize, usize)>>,
        free: Vec<usize>,
    }

    impl Slab {
        fn insert(&mut self, range: (usize, usize)) -> usize {
            if let Some(slot) = self.free.pop() {
                self.entries[slot] = Some(range);
                slot
            } else {
                self.entries.push(Some(range));
                self.entries.len() - 1
            }
        }

        fn remove(&mut self, slot: usize) {
            if let Some(entry) = self.entries.get_mut(slot) {
                if entry.take().is_some() {
                    self.free.push(slot);
                }
            }
        }

        fn overlaps(&self, start: usize, end: usize) -> bool {
            self.entries
                .iter()
                .flatten()
                .any(|&(s, e)| overlaps(s, e, start, end))
        }
    }

    /// One shard, on its own cache line.
    #[repr(align(64))]
    #[derive(Default)]
    struct Shard {
        slab: Mutex<Slab>,
    }

    /// A live atomic view: byte range, element size (4 or 8), id.
    #[derive(Clone, Copy)]
    struct AtomicEntry {
        start: usize,
        end: usize,
        size: usize,
        id: u64,
    }

    #[derive(Default)]
    struct AtomicSet {
        entries: Vec<AtomicEntry>,
        next_id: u64,
    }

    /// Live views of one writable mapping. See the module docs.
    #[derive(Default)]
    pub(crate) struct ViewRegistry {
        atomics: RwLock<AtomicSet>,
        /// Lock-free slots for plain views and copies, and the count of
        /// live atomic views (see `view_slots.rs`).
        slots: SlotTable,
        /// Plain views that found no free slot.
        plain: [Shard; SHARDS],
    }

    impl ViewRegistry {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Register a plain view of `[start, end)` read under `guard`,
        /// which was taken with `word` (see [`view_word`]). Fails if the
        /// range overlaps a live atomic view.
        ///
        /// If the guard's own slot holds the range there is nothing to
        /// add: the view lives no longer than the guard.
        #[inline]
        pub(crate) fn register_view<T>(
            &self,
            guard: &ReadGuard<'_, T>,
            word: usize,
            start: usize,
            end: usize,
        ) -> Result<PlainReg<'_>, Conflict> {
            if word == NO_RANGE || !guard.in_slot() {
                return self.register_plain(start, end);
            }
            if !self.slots.none_live_after_publish() {
                self.refuse_under_atomics(start, end)?;
            }
            Ok(PlainReg {
                registry: self,
                at: At::GUARD,
            })
        }

        /// Fails if `[start, end)` overlaps a live atomic view.
        fn refuse_under_atomics(&self, start: usize, end: usize) -> Result<(), Conflict> {
            let atomics = self.atomics.read();
            if atomics
                .entries
                .iter()
                .any(|a| overlaps(a.start, a.end, start, end))
            {
                return Err(Conflict::AtomicLive);
            }
            Ok(())
        }

        /// Register a plain view of `[start, end)` in this registry's own
        /// slots. Fails if the range overlaps a live atomic view.
        pub(crate) fn register_plain(
            &self,
            start: usize,
            end: usize,
        ) -> Result<PlainReg<'_>, Conflict> {
            let reg = if let Some((slot, no_atomics)) = self.slots.publish(start, end, Kind::View) {
                let reg = PlainReg {
                    registry: self,
                    at: At::slot(slot),
                };
                // See `view_slots.rs`: an atomic view that registers
                // after this check finds the slot.
                if no_atomics {
                    return Ok(reg);
                }
                reg
            } else {
                let shard = shard_index();
                let slot = self.plain[shard].slab.lock().insert((start, end));
                let reg = PlainReg {
                    registry: self,
                    at: At::shard(shard, slot),
                };
                // The insert above was published by the shard mutex; see
                // "Protocol" in the module docs for why this load cannot
                // miss an atomic registration that missed the insert.
                if !self.slots.atomics_live_now() {
                    return Ok(reg);
                }
                reg
            };
            // On failure dropping `reg` removes the entry again.
            self.refuse_under_atomics(start, end)?;
            Ok(reg)
        }

        /// Register an atomic view of `[start, end)` with elements of
        /// `size` bytes. Fails if the range overlaps a live plain view
        /// or a live atomic view with a different element size. An
        /// empty range registers nothing. `lock` is the lock of this
        /// registry's mapping, whose slots hold ranges too.
        pub(crate) fn register_atomic_view<T>(
            &self,
            lock: &MapLock<T>,
            start: usize,
            end: usize,
            size: usize,
        ) -> Result<AtomicReg<'_>, Conflict> {
            self.register_atomic_over(lock.slot_words(), start, end, size)
        }

        /// [`register_atomic_view`](Self::register_atomic_view) without a
        /// lock, for tests of the registry alone.
        #[cfg(test)]
        pub(crate) fn register_atomic(
            &self,
            start: usize,
            end: usize,
            size: usize,
        ) -> Result<AtomicReg<'_>, Conflict> {
            self.register_atomic_over(std::iter::empty(), start, end, size)
        }

        fn register_atomic_over<'s>(
            &self,
            lock_slots: impl Iterator<Item = &'s SlotWord>,
            start: usize,
            end: usize,
            size: usize,
        ) -> Result<AtomicReg<'_>, Conflict> {
            if start == end {
                return Ok(AtomicReg {
                    registry: self,
                    id: None,
                });
            }
            let mut atomics = self.atomics.write();
            if atomics
                .entries
                .iter()
                .any(|a| a.size != size && overlaps(a.start, a.end, start, end))
            {
                return Err(Conflict::MixedSize);
            }
            // Announce, then scan the slots (waiting for overlapping
            // copies) and the overflow shards; see "Protocol" in the
            // module docs. Plain views registered after the announcement
            // either show up in the scan or see the count and wait for
            // the write lock.
            if self
                .slots
                .announce_and_scan(lock_slots, start, end)
                .is_err()
            {
                return Err(Conflict::PlainLive);
            }
            if self
                .plain
                .iter()
                .any(|shard| shard.slab.lock().overlaps(start, end))
            {
                self.slots.retire();
                return Err(Conflict::PlainLive);
            }
            let id = atomics.next_id;
            atomics.next_id = atomics.next_id.wrapping_add(1);
            atomics.entries.push(AtomicEntry {
                start,
                end,
                size,
                id,
            });
            Ok(AtomicReg {
                registry: self,
                id: Some(id),
            })
        }

        /// [`copy_out`](Self::copy_out) under `guard`, which was taken
        /// with `word` (see [`copy_word`]). The caller must drop the
        /// guard soon after, without running user code: an atomic view of
        /// the range waits for it.
        ///
        /// # Safety
        ///
        /// As for `copy_out`, with `guard` as the read guard.
        #[inline]
        pub(crate) unsafe fn copy_under<T>(
            &self,
            guard: &ReadGuard<'_, T>,
            word: usize,
            base: *const u8,
            start: usize,
            dst: &mut [u8],
        ) {
            if word == NO_RANGE || !guard.in_slot() {
                // SAFETY: caller contract.
                return unsafe { self.copy_out(base, start, dst) };
            }
            if self.slots.none_live_after_publish() {
                // SAFETY: caller contract for the range and the read
                // guard; no atomic view covers any of it while the
                // guard's slot holds the range.
                return unsafe { plain_copy(base, start, start + dst.len(), start, dst) };
            }
            // Withdraw the range before waiting for the atomic set: an
            // atomic registration holds that lock while it waits for
            // overlapping copies to end.
            guard.clear_range();
            // SAFETY: caller contract.
            unsafe { self.copy_beside_atomics(base, start, dst) };
        }

        /// Copy `dst.len()` bytes starting at mapping offset `start`
        /// into `dst`. Bytes covered by a live atomic view are read with
        /// atomic loads of that view's element size; all other bytes
        /// are copied plainly.
        ///
        /// # Safety
        ///
        /// `base` must be the base of a mapping that is valid for reads
        /// of `[start, start + dst.len())`, and the caller must hold a
        /// read guard on that mapping's lock for the duration of the
        /// call, so no writer and no resize can run. Every atomic view
        /// of those bytes must be registered in `self` (the atomic
        /// constructors register, at element-aligned offsets).
        pub(crate) unsafe fn copy_out(&self, base: *const u8, start: usize, dst: &mut [u8]) {
            let end = start + dst.len();
            // Fast path: publish the copy; with no atomic view live, none
            // can be created over these bytes until the slot is released
            // (see `view_slots.rs`).
            if let Some((slot, no_atomics)) = self.slots.publish(start, end, Kind::Copy) {
                if no_atomics {
                    // SAFETY: caller contract for the range and the read
                    // guard; no atomic view covers any of it while the
                    // slot is published.
                    unsafe { plain_copy(base, start, end, start, dst) };
                    self.slots.release(slot);
                    return;
                }
                self.slots.release(slot);
            }
            // SAFETY: caller contract.
            unsafe { self.copy_beside_atomics(base, start, dst) };
        }

        /// [`copy_out`](Self::copy_out) when atomic views may be live.
        ///
        /// # Safety
        ///
        /// As for `copy_out`.
        unsafe fn copy_beside_atomics(&self, base: *const u8, start: usize, dst: &mut [u8]) {
            let end = start + dst.len();
            // Held for the whole copy: no atomic view can be created
            // over the bytes being copied plainly.
            let atomics = self.atomics.read();
            let mut spans: Vec<AtomicEntry> = Vec::new();
            if !atomics.entries.is_empty() {
                spans.extend(
                    atomics
                        .entries
                        .iter()
                        .filter(|a| overlaps(a.start, a.end, start, end))
                        .copied(),
                );
                spans.sort_unstable_by_key(|a| a.start);
            }
            let mut pos = start;
            for span in &spans {
                if span.start > pos {
                    let plain_to = span.start.min(end);
                    // SAFETY: `[pos, plain_to)` is inside the caller's
                    // valid range and covered by no live atomic view
                    // (spans are sorted and `pos` only moves forward past
                    // them); the read guard excludes writers, so this is
                    // a race-free plain read.
                    unsafe { plain_copy(base, pos, plain_to, start, dst) };
                    pos = plain_to;
                }
                let atomic_to = span.end.min(end);
                if pos < atomic_to {
                    // SAFETY: `[pos, atomic_to)` lies in a registered
                    // atomic view, so its elements are aligned elements of
                    // `span.size` inside the valid range, read here only
                    // with atomic loads of exactly that size.
                    unsafe { atomic_copy(base, pos, atomic_to, span.size, start, dst) };
                    pos = atomic_to;
                }
            }
            if pos < end {
                // SAFETY: as for the plain span above.
                unsafe { plain_copy(base, pos, end, start, dst) };
            }
        }

        /// Fault in every page of `[start, start + len)` by reading one
        /// byte (or, inside a live atomic view, one element) per page.
        ///
        /// # Safety
        ///
        /// Same as [`copy_out`](Self::copy_out) for the range.
        pub(crate) unsafe fn touch(&self, base: *const u8, start: usize, len: usize, page: usize) {
            if len == 0 || page == 0 {
                return;
            }
            let end = start + len;
            if let Some((slot, no_atomics)) = self.slots.publish(start, end, Kind::Copy) {
                if no_atomics {
                    let mut off = start;
                    while off < end {
                        // SAFETY: caller contract; no atomic view covers
                        // the range while the slot is published.
                        unsafe { touch_byte(base, off) };
                        off += page;
                    }
                    self.slots.release(slot);
                    return;
                }
                self.slots.release(slot);
            }
            let atomics = self.atomics.read();
            let mut off = start;
            while off < end {
                match atomics
                    .entries
                    .iter()
                    .find(|a| a.start <= off && off < a.end)
                {
                    Some(a) => {
                        let elem = off - off % a.size;
                        // SAFETY: `elem` is an aligned element of a live
                        // atomic view inside the valid range, read with
                        // an atomic load of the view's element size.
                        let v = unsafe { atomic_load(base, elem, a.size) };
                        std::hint::black_box(v);
                    }
                    // SAFETY: `off` is inside the valid range, under no
                    // live atomic view, and the read guard excludes
                    // writers.
                    None => unsafe { touch_byte(base, off) },
                }
                off += page;
            }
        }
    }

    /// Copy mapping bytes `[from, to)` of an atomic view with element
    /// size `size` into `dst`, one atomic load per element.
    ///
    /// # Safety
    ///
    /// Every element of `size` bytes intersecting `[from, to)` must be
    /// an aligned element of a live atomic view, valid for reads.
    unsafe fn atomic_copy(
        base: *const u8,
        from: usize,
        to: usize,
        size: usize,
        dst_start: usize,
        dst: &mut [u8],
    ) {
        let mut elem = from - from % size;
        while elem < to {
            // SAFETY: forwarded caller contract for this element.
            let bytes = unsafe { atomic_load(base, elem, size) };
            let lo = elem.max(from);
            let hi = (elem + size).min(to);
            dst[lo - dst_start..hi - dst_start].copy_from_slice(&bytes[lo - elem..hi - elem]);
            elem += size;
        }
    }

    /// Atomically load the element of `size` (4 or 8) bytes at mapping
    /// offset `elem`, in memory byte order (the low `size` bytes of the
    /// result are meaningful).
    ///
    /// # Safety
    ///
    /// `base + elem` must be aligned for and valid as an `AtomicU32`
    /// (`size == 4`) or `AtomicU64` (`size == 8`).
    unsafe fn atomic_load(base: *const u8, elem: usize, size: usize) -> [u8; 8] {
        let mut out = [0u8; 8];
        // SAFETY: caller contract: an aligned, live atomic element of
        // exactly this size; reading it through a shared reference to
        // the atomic type is the access the atomic view itself performs.
        // `AtomicU32` / `AtomicU64` have the layout of `u32` / `u64`.
        unsafe {
            if size == 4 {
                let a = &*base.add(elem).cast::<AtomicU32>();
                out[..4].copy_from_slice(&a.load(Ordering::Acquire).to_ne_bytes());
            } else {
                let a = &*base.add(elem).cast::<AtomicU64>();
                out.copy_from_slice(&a.load(Ordering::Acquire).to_ne_bytes());
            }
        }
        out
    }

    /// Where a plain view is registered, in one word so that a
    /// `MappedSlice` stays small: a lock-free slot (`view_slots.rs`) as
    /// `slot << 1`, or an overflow shard's slab entry as
    /// `(slot * SHARDS + shard) << 1 | 1`, or `GUARD` when the slot of
    /// the view's own read guard holds the range.
    #[derive(Clone, Copy)]
    struct At(usize);

    impl At {
        const GUARD: Self = Self(usize::MAX);
        #[inline]
        fn slot(slot: usize) -> Self {
            Self(slot << 1)
        }
        #[inline]
        fn shard(shard: usize, slot: usize) -> Self {
            Self((slot * SHARDS + shard) << 1 | 1)
        }
    }

    /// Registration of a live plain view; removes itself on drop.
    pub(crate) struct PlainReg<'a> {
        registry: &'a ViewRegistry,
        at: At,
    }

    impl Drop for PlainReg<'_> {
        #[inline]
        fn drop(&mut self) {
            let At(at) = self.at;
            if at == At::GUARD.0 {
                // The guard releases its slot.
            } else if at & 1 == 0 {
                self.registry.slots.release(at >> 1);
            } else {
                self.registry.remove_from_shard(at >> 1);
            }
        }
    }

    impl ViewRegistry {
        /// The overflow path of `PlainReg::drop`, kept out of callers.
        #[cold]
        #[inline(never)]
        fn remove_from_shard(&self, entry: usize) {
            self.plain[entry % SHARDS]
                .slab
                .lock()
                .remove(entry / SHARDS);
        }
    }

    /// Registration of a live atomic view; removes itself on drop.
    pub(crate) struct AtomicReg<'a> {
        registry: &'a ViewRegistry,
        id: Option<u64>,
    }

    impl Drop for AtomicReg<'_> {
        fn drop(&mut self) {
            if let Some(id) = self.id {
                let mut atomics = self.registry.atomics.write();
                if let Some(i) = atomics.entries.iter().position(|a| a.id == id) {
                    atomics.entries.swap_remove(i);
                    self.registry.slots.retire();
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn plain_and_atomic_exclude_each_other_only_on_overlap() {
            let r = ViewRegistry::new();
            let a = r.register_atomic(0, 8, 8).expect("atomic");
            assert_eq!(r.register_plain(4, 12).err(), Some(Conflict::AtomicLive));
            let p = r.register_plain(8, 64).expect("disjoint plain");
            assert_eq!(
                r.register_atomic(16, 24, 8).err(),
                Some(Conflict::PlainLive)
            );
            let a3 = r.register_atomic(0, 8, 8).expect("same size, same bytes");
            assert_eq!(r.register_atomic(0, 4, 4).err(), Some(Conflict::MixedSize));
            assert_eq!(r.slots.atomic_count(), 2);
            drop((a, a3));
            assert_eq!(r.slots.atomic_count(), 0);
            drop(p);
            let _a = r.register_atomic(0, 64, 4).expect("all views gone");
            let _e = r.register_atomic(10, 10, 8).expect("empty range");
            assert_eq!(r.slots.atomic_count(), 1);
        }

        #[test]
        fn failed_plain_registration_leaves_no_entry() {
            let r = ViewRegistry::new();
            let a = r.register_atomic(0, 8, 8).expect("atomic");
            assert!(r.register_plain(0, 8).is_err());
            drop(a);
            r.register_atomic(0, 8, 8).expect("no stale plain entry");
        }

        #[test]
        fn views_past_the_slots_overflow_to_shards_and_are_removed() {
            let r = ViewRegistry::new();
            let regs: Vec<_> = (0..100)
                .map(|i| r.register_plain(i * 8, i * 8 + 8).expect("plain"))
                .collect();
            let in_shards: usize = r
                .plain
                .iter()
                .map(|s| s.slab.lock().entries.iter().flatten().count())
                .sum();
            assert!(
                in_shards > 90,
                "100 live views overflow the probed slots: {in_shards}"
            );
            for i in [0, 50, 99] {
                assert!(
                    r.register_atomic(i * 8, i * 8 + 8, 8).is_err(),
                    "view {i} is live"
                );
            }
            drop(regs);
            r.register_atomic(0, 800, 8)
                .expect("every view, in a slot or a shard, removed itself");
        }

        #[test]
        fn slab_reuses_slots() {
            let r = ViewRegistry::new();
            let regs: Vec<_> = (0..100)
                .map(|i| r.register_plain(i, i + 1).expect("plain"))
                .collect();
            drop(regs);
            let _again: Vec<_> = (0..100)
                .map(|i| r.register_plain(i, i + 1).expect("plain"))
                .collect();
            let total: usize = r.plain.iter().map(|s| s.slab.lock().entries.len()).sum();
            assert!(total <= 100, "slots were not reused: {total}");
        }

        #[cfg_attr(
            miri,
            ignore = "parking_lot_core futex call: Miri rejects &AtomicI32 for the *mut u32 syscall argument (dependency false positive)"
        )]
        #[test]
        fn racing_registrations_never_both_succeed() {
            use std::sync::{Arc, Barrier};
            for _ in 0..200 {
                let r = Arc::new(ViewRegistry::new());
                let barrier = Arc::new(Barrier::new(2));
                let (r2, b2) = (Arc::clone(&r), Arc::clone(&barrier));
                let t = std::thread::spawn(move || {
                    b2.wait();
                    r2.register_plain(0, 16).map(std::mem::forget).is_ok()
                });
                barrier.wait();
                let atomic_ok = r.register_atomic(8, 16, 8).map(std::mem::forget).is_ok();
                let plain_ok = t.join().expect("join");
                assert!(
                    !(atomic_ok && plain_ok),
                    "overlapping views both registered"
                );
            }
        }

        #[test]
        fn copy_out_uses_atomic_loads_inside_atomic_spans() {
            let words: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
            words[1].store(u64::from_ne_bytes(*b"ABCDEFGH"), Ordering::SeqCst);
            words[2].store(u64::from_ne_bytes(*b"IJKLMNOP"), Ordering::SeqCst);
            let base = words.as_ptr().cast::<u8>();
            let r = ViewRegistry::new();
            let _a = r.register_atomic(8, 24, 8).expect("atomic");
            let _b = r.register_atomic(16, 24, 8).expect("nested, same size");
            let mut out = [0xFFu8; 20];
            // SAFETY: `words` is 32 bytes of live atomics; 2..22 is
            // inside it and nothing writes it during the copy.
            unsafe { r.copy_out(base, 2, &mut out) };
            assert_eq!(&out[..6], &[0; 6]);
            assert_eq!(&out[6..20], b"ABCDEFGHIJKLMN");
            let mut whole = [0u8; 32];
            // SAFETY: as above.
            unsafe { r.copy_out(base, 0, &mut whole) };
            assert_eq!(&whole[8..24], b"ABCDEFGHIJKLMNOP");
            let mut mid = [0u8; 3];
            // SAFETY: as above.
            unsafe { r.copy_out(base, 10, &mut mid) };
            assert_eq!(&mid, b"CDE");
            // SAFETY: as above; touch only reads.
            unsafe { r.touch(base, 0, 32, 4) };
        }
    }
}

#[cfg(not(feature = "atomic"))]
mod imp {
    use std::marker::PhantomData;

    use super::{plain_copy, touch_byte, Conflict};
    use crate::map_lock::{ReadGuard, NO_RANGE};

    /// No ranges to announce: every reader is just a reader.
    #[inline]
    pub(crate) fn view_word(_offset: u64, _len: u64) -> usize {
        NO_RANGE
    }

    /// See [`view_word`].
    #[inline]
    pub(crate) fn copy_word(_offset: u64, _len: u64) -> usize {
        NO_RANGE
    }

    /// Without the `atomic` feature no atomic view can exist, so there
    /// is nothing to track: registration always succeeds and costs
    /// nothing.
    pub(crate) struct ViewRegistry;

    /// Zero-sized stand-in for the registration of a plain view.
    pub(crate) struct PlainReg<'a>(PhantomData<&'a ViewRegistry>);

    impl PlainReg<'_> {
        /// A registration that tracks nothing (no atomic views exist).
        pub(crate) fn untracked() -> Self {
            PlainReg(PhantomData)
        }
    }

    impl ViewRegistry {
        pub(crate) fn new() -> Self {
            ViewRegistry
        }

        #[inline]
        pub(crate) fn register_view<T>(
            &self,
            _guard: &ReadGuard<'_, T>,
            _word: usize,
            _start: usize,
            _end: usize,
        ) -> Result<PlainReg<'_>, Conflict> {
            Ok(PlainReg::untracked())
        }

        /// See the `atomic`-feature version; here every byte is plain.
        ///
        /// # Safety
        ///
        /// As for [`copy_out`](Self::copy_out).
        #[inline]
        pub(crate) unsafe fn copy_under<T>(
            &self,
            _guard: &ReadGuard<'_, T>,
            _word: usize,
            base: *const u8,
            start: usize,
            dst: &mut [u8],
        ) {
            // SAFETY: caller contract.
            unsafe { self.copy_out(base, start, dst) };
        }

        /// See the `atomic`-feature version; here every byte is plain.
        ///
        /// # Safety
        ///
        /// `[start, start + dst.len())` must be valid for reads at
        /// `base`, and the caller must hold a read guard on the mapping.
        pub(crate) unsafe fn copy_out(&self, base: *const u8, start: usize, dst: &mut [u8]) {
            // SAFETY: caller contract; no atomic views exist.
            unsafe { plain_copy(base, start, start + dst.len(), start, dst) };
        }

        /// See the `atomic`-feature version.
        ///
        /// # Safety
        ///
        /// Same as [`copy_out`](Self::copy_out) for the range.
        pub(crate) unsafe fn touch(&self, base: *const u8, start: usize, len: usize, page: usize) {
            if page == 0 {
                return;
            }
            let mut off = start;
            while off < start + len {
                // SAFETY: caller contract; no atomic views exist.
                unsafe { touch_byte(base, off) };
                off += page;
            }
        }
    }
}
