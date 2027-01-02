//! [`Tuning`]: what makes a map faster without changing what it shows.

use std::ops::RangeBounds;

pub use mmap_lib::Advice;

use super::map::Mmap;
use super::Error;
use crate::utils::page_size;

/// Calls that can make a map faster. They never change what it shows, and a
/// program is correct without them. Made by [`Mmap::tuning`].
///
/// Measure before and after: the system reads ahead on its own, and for many
/// programs that is enough.
#[derive(Debug, Clone, Copy)]
pub struct Tuning<'a> {
    pub(super) map: &'a Mmap,
}

impl Mmap {
    /// Hints, preloading and locking in memory, see [`Tuning`].
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::Advice;
    ///
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("index");
    /// # std::fs::write(&path, [1; 10_000])?;
    /// let index = mmap_io::open(&path)?;
    /// index.tuning().advise(.., Advice::Random)?;
    /// index.tuning().populate(..4096)?; // the part every query needs
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn tuning(&self) -> Tuning<'_> {
        Tuning { map: self }
    }
}

impl Tuning<'_> {
    /// Tell the system how a range of bytes is going to be used. It may
    /// ignore that.
    ///
    /// It works in whole pages, so the hint also covers the rest of the first
    /// and the last page. On Windows only [`Advice::WillNeed`] does anything.
    ///
    /// The hint is for the memory the map has now. When
    /// [`refresh`](Mmap::refresh) has to move the map, give it again.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::OutOfBounds`](crate::ErrorKind::OutOfBounds): the range
    ///   is not inside the map.
    /// - [`ErrorKind::Io`](crate::ErrorKind::Io): the system refused it.
    ///
    /// # Example
    ///
    /// See [`Mmap::tuning`].
    pub fn advise(&self, range: impl RangeBounds<u64>, advice: Advice) -> Result<(), Error> {
        let (range, bytes) = self.map.part("advise", range)?;
        if bytes.is_empty() {
            return Ok(());
        }
        let before = bytes.as_ptr() as usize % page_size();
        let start = bytes.as_ptr().wrapping_sub(before).cast_mut();
        // SAFETY: the start of a page, and up to the last byte of the range
        // all inside one view: views start at a page, so going back to the
        // start of the page does not leave it. `self` keeps the view alive.
        // No advice changes the bytes of a read-only map of a file, not even
        // `DontNeed`: they come back from the file.
        unsafe { mmap_lib::mem::advise(start, before + bytes.len(), advice) }
            .map_err(|e| Error::io_in("advise", self.map.path(), e).with_range(range))
    }

    /// Bring a range of bytes into memory now, so that reading it later does
    /// not wait for the disk.
    ///
    /// It returns when every page of the range has been read once. The system
    /// may drop them again when memory gets tight. To start loading without
    /// waiting, use [`advise`](Self::advise) with [`Advice::WillNeed`].
    ///
    /// # Errors
    ///
    /// [`ErrorKind::OutOfBounds`](crate::ErrorKind::OutOfBounds): the range
    /// is not inside the map.
    ///
    /// It touches the bytes like any other read, so what
    /// [`Mmap`] says under "What can go wrong" applies.
    ///
    /// # Example
    ///
    /// See [`Mmap::tuning`].
    pub fn populate(&self, range: impl RangeBounds<u64>) -> Result<(), Error> {
        let (range, bytes) = self.map.part("populate", range)?;
        // Lets the system read in large pieces. Without it, it still works.
        let _ = self.advise(range, Advice::WillNeed);
        let page = page_size();
        // One byte of every page: the first of the range, then the first of
        // each page after it.
        let second = (page - bytes.as_ptr() as usize % page).min(bytes.len());
        let (first, rest) = bytes.split_at(second);
        for byte in first.iter().take(1).chain(rest.iter().step_by(page)) {
            std::hint::black_box(*byte);
        }
        Ok(())
    }
}
