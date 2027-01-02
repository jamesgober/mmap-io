//! [`LockGuard`]: pages that the system must keep in memory.

use std::fmt;
use std::io;
use std::ops::{Range, RangeBounds};
use std::sync::{Mutex, PoisonError};

use super::tuning::Tuning;
use super::Error;
use crate::utils::page_size;

/// The system keeps the locked pages in memory while this lives. Made by
/// [`Tuning::lock`].
///
/// Guards may overlap: a page is unlocked when the last guard that covers it
/// is dropped.
#[must_use = "the pages are unlocked when the guard is dropped"]
pub struct LockGuard<'a> {
    locks: &'a Locks,
    /// `None` for an empty range.
    pages: Option<Range<usize>>,
}

/// The pages that the guards of a map and its clones have locked, as
/// addresses, one entry per guard.
///
/// The systems do not count: one `munlock` or `VirtualUnlock` ends every
/// lock of a page, however often it was locked.
#[derive(Default)]
pub(super) struct Locks(Mutex<Vec<Range<usize>>>);

impl<'a> Tuning<'a> {
    /// Load a range of bytes and keep it in memory until the guard is
    /// dropped: reading it never waits for the disk.
    ///
    /// It works in whole pages. Systems limit how much a process may lock,
    /// often to a few megabytes or less, so lock small parts and be ready for
    /// an error. On Linux the limit is `ulimit -l`, on Windows the minimum
    /// size of the working set.
    ///
    /// The lock is for the memory the map has now. When
    /// [`refresh`](crate::Mmap::refresh) has to move the map, lock it again
    /// before you drop the old guard.
    ///
    /// # Errors
    ///
    /// Nothing stays locked that was not locked before:
    ///
    /// - [`ErrorKind::OutOfBounds`](crate::ErrorKind::OutOfBounds): the range
    ///   is not inside the map.
    /// - [`ErrorKind::Io`](crate::ErrorKind::Io): the system refused it,
    ///   usually because it is too much.
    ///
    /// # Example
    ///
    /// ```
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("index");
    /// # std::fs::write(&path, [1; 10_000])?;
    /// let index = mmap_io::open(&path)?;
    /// // Go on without it where the system does not allow it.
    /// let root = index.tuning().lock(..4096).ok();
    /// // ... many fast queries ...
    /// drop(root);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn lock(&self, range: impl RangeBounds<u64>) -> Result<LockGuard<'a>, Error> {
        let (range, bytes) = self.map.part("lock", range)?;
        let locks = self.map.locks();
        if bytes.is_empty() {
            return Ok(LockGuard { locks, pages: None });
        }
        let page = page_size();
        let start = bytes.as_ptr() as usize;
        // No overflow: the end of the last page of a mapping is an address.
        let end = (start + bytes.len()).next_multiple_of(page);
        let pages = start - start % page..end;
        // SAFETY: whole pages of one view: views start at a page, and what a
        // system maps ends at one. The guard borrows the map, which keeps its
        // views alive.
        match unsafe { locks.lock(pages.clone()) } {
            Ok(()) => Ok(LockGuard {
                locks,
                pages: Some(pages),
            }),
            Err(e) => Err(Error::io_in("lock", self.map.path(), e).with_range(range)),
        }
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        if let Some(pages) = self.pages.take() {
            // SAFETY: this guard locked them, and the map it borrows is
            // alive.
            unsafe { self.locks.unlock(pages) }
        }
    }
}

impl fmt::Debug for LockGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes = self.pages.as_ref().map_or(0, ExactSizeIterator::len);
        f.debug_struct("LockGuard").field("bytes", &bytes).finish()
    }
}

impl Locks {
    /// # Safety
    ///
    /// `pages` are whole pages, at least one, of one mapping that is alive
    /// until they have been unlocked.
    unsafe fn lock(&self, pages: Range<usize>) -> io::Result<()> {
        // The system is called under this lock, or another guard could
        // unlock pages between the two steps.
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // SAFETY: the caller's contract.
        let locked = unsafe { mmap_lib::mem::lock(pages.start as *mut u8, pages.len()) };
        if locked.is_ok() {
            all.push(pages);
        } else {
            // A part may be locked: Linux can report the error after that.
            // SAFETY: the caller's contract.
            unsafe { unlock_all_but(pages, &all) }
        }
        locked
    }

    /// # Safety
    ///
    /// `pages` were locked by `lock`, once more than they were unlocked, and
    /// their mapping is alive.
    unsafe fn unlock(&self, pages: Range<usize>) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = all.iter().position(|other| *other == pages) {
            all.swap_remove(i);
        }
        // SAFETY: the caller's contract.
        unsafe { unlock_all_but(pages, &all) }
    }
}

/// Unlock the parts of `pages` that are not in any of `others`.
///
/// # Safety
///
/// `pages` are whole pages, at least one, of one mapping that is alive.
unsafe fn unlock_all_but(pages: Range<usize>, others: &[Range<usize>]) {
    for part in without(pages, others) {
        // Nobody can do anything about an error here, and the pages are
        // unlocked at the latest when the mapping ends.
        // SAFETY: part of `pages`, cut only where other ranges of whole pages
        // start or end.
        let _ = unsafe { mmap_lib::mem::unlock(part.start as *mut u8, part.len()) };
    }
}

/// What is left of `range` without `others`, in any order, no part empty.
fn without(range: Range<usize>, others: &[Range<usize>]) -> Vec<Range<usize>> {
    others.iter().fold(vec![range], |parts, other| {
        let cut = |part: Range<usize>| {
            let before = part.start..part.end.min(other.start);
            let after = part.start.max(other.end)..part.end;
            [before, after]
        };
        let cut = parts.into_iter().flat_map(cut);
        cut.filter(|part| !part.is_empty()).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::without;

    /// Against the slow and obvious way, for every pair of other ranges.
    #[test]
    fn without_leaves_what_nobody_else_has() {
        const END: usize = 7;
        let ranges = || (0..END).flat_map(|a| (a + 1..=END).map(move |b| a..b));
        for a in ranges() {
            for b in ranges() {
                let mut left: Vec<usize> = without(1..6, &[a.clone(), b.clone()])
                    .into_iter()
                    .inspect(|part| assert!(!part.is_empty()))
                    .flatten()
                    .collect();
                left.sort_unstable();
                let expected = (1..6).filter(|i| !a.contains(i) && !b.contains(i));
                assert!(left.iter().copied().eq(expected), "{a:?} {b:?}: {left:?}");
            }
        }
        assert_eq!(without(3..9, &[]).first(), Some(&(3..9)));
    }
}
