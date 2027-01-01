//! [`GrowMmap`]: a mapping that follows its file as the file grows.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::ptr::NonNull;
use std::slice;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::{os, range, FlushLevel};

/// A mapping of a whole file that grows with the file and never moves.
///
/// An [`Mmap`](crate::Mmap) shows the file as long as it was when it was
/// mapped. To see bytes appended later it has to be mapped again, which
/// costs more the larger the file is and needs every old slice gone.
/// `GrowMmap` sets aside address space for `capacity` bytes up front. After
/// the file has grown, [`refresh`](Self::refresh) makes the new bytes
/// visible behind the old ones. Slices taken before stay valid, and other
/// threads can go on reading meanwhile.
///
/// The capacity costs address space, not memory. On a 64-bit system a
/// generous value is fine.
///
/// Derefs to `[u8]`: the bytes that were visible at the last `refresh`.
/// Reading takes no lock.
///
/// # Platforms
///
/// Windows refuses to shorten the file while it is mapped. How it grows
/// there depends on the handle:
///
/// - Open for writing: one view is extended. The calls behind it
///   (`NtCreateSection`, `NtMapViewOfSection`, `NtExtendSection`) are
///   exported by every Windows version but are not part of the documented
///   Win32 interface.
/// - Open only for reading, or for reading and appending: each `refresh`
///   that finds new pages adds a view behind the last one. This needs
///   Windows 10 version 1803 or Windows Server 2019. Each view costs the
///   system a little memory until the `GrowMmap` is dropped, so refresh when
///   there is something to read and not after every few bytes.
///
/// # Example
///
/// ```
/// use mmap_lib::GrowMmap;
/// use std::io::Write;
///
/// let mut file = tempfile::tempfile()?;
/// file.write_all(b"first")?;
///
/// // SAFETY: the file is private to this example and only ever appended to.
/// let map = unsafe { GrowMmap::map(&file, 1 << 20)? };
/// let first = &map[..];
///
/// file.write_all(b", second")?;
/// map.refresh()?;
/// assert_eq!(&map[..], b"first, second");
/// assert_eq!(first, b"first"); // still valid
/// # Ok::<(), std::io::Error>(())
/// ```
pub struct GrowMmap {
    /// Start of the view. Set once, when the file is first seen non-empty;
    /// before that an aligned address with nothing behind it.
    base: AtomicPtr<u8>,
    /// How many bytes at `base` may be read. Never goes down. Stored
    /// (`Release`) after `base` and after the system made the bytes
    /// accessible.
    len: AtomicUsize,
    /// Bytes of address space, a multiple of the page size.
    capacity: usize,
    writable: bool,
    /// The caller's file (a duplicate of the handle).
    file: File,
    /// The view, once there is one. Also keeps two growing calls apart.
    view: Mutex<Option<os::GrowView>>,
}

// SAFETY: the view belongs to this value alone and is valid in every
// thread. `base` and `len` are atomics, `view` is behind a mutex, and `File`
// is `Send + Sync`. Through `&self` the type hands out `&[u8]` and raw
// pointers only. `os::GrowView` holds at most a section handle or the
// addresses of its views, which any thread may use and release.
unsafe impl Send for GrowMmap {}
// SAFETY: as above.
unsafe impl Sync for GrowMmap {}

impl GrowMmap {
    /// Map `file` read-only, with room to grow to `capacity` bytes (rounded
    /// up to whole pages).
    ///
    /// # Safety
    ///
    /// While this value lives, nobody shortens the file, in this process or
    /// any other. Bytes that a slice of this mapping covers do not change
    /// while the slice is alive. Appending is fine: bytes past
    /// [`len`](Self::len) are never looked at.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the file is longer than `capacity`, or `capacity`
    ///   exceeds the address space.
    /// - The OS error, for example `PermissionDenied` for a file that is not
    ///   open for reading, or out of memory for a capacity the process may
    ///   not reserve. On Windows before version 1803 also `PermissionDenied`
    ///   for a file that is not open for writing.
    /// - `Unsupported` on targets without memory mapping.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::GrowMmap;
    ///
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { GrowMmap::map(&file, 1 << 20)? };
    /// assert!(map.is_empty()); // an empty file is fine
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub unsafe fn map(file: &File, capacity: usize) -> io::Result<Self> {
        // SAFETY: the caller's contract is that of `new`.
        unsafe { Self::new(file, capacity, false) }
    }

    /// Like [`map`](Self::map), and the bytes can be changed through
    /// [`as_mut_ptr`](Self::as_mut_ptr). The file must be open for reading
    /// and writing.
    ///
    /// # Safety
    ///
    /// As for [`map`](Self::map).
    ///
    /// # Errors
    ///
    /// As for [`map`](Self::map); a file opened read-only is refused on
    /// every system.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::GrowMmap;
    ///
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { GrowMmap::map_mut(&file, 1 << 20)? };
    /// file.set_len(100)?;
    /// assert_eq!(map.refresh()?, 100);
    /// // SAFETY: inside the 100 bytes, and nothing borrows them.
    /// unsafe { map.as_mut_ptr().add(99).write(7) };
    /// map.flush_range(99, 1)?;
    /// assert_eq!(map[99], 7);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub unsafe fn map_mut(file: &File, capacity: usize) -> io::Result<Self> {
        // SAFETY: the caller's contract is that of `new`.
        unsafe { Self::new(file, capacity, true) }
    }

    /// # Safety
    ///
    /// As for [`map`](Self::map).
    unsafe fn new(file: &File, capacity: usize, writable: bool) -> io::Result<Self> {
        let page = os::page_size()?;
        let capacity = capacity
            .max(1)
            .checked_next_multiple_of(page)
            .filter(|n| *n <= range::MAX_LEN)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("a capacity of {capacity} bytes exceeds the address space"),
                )
            })?;
        let map = Self {
            base: AtomicPtr::new(page as *mut u8),
            len: AtomicUsize::new(0),
            capacity,
            writable,
            file: file.try_clone()?,
            view: Mutex::new(None),
        };
        if map.refresh()? == 0 {
            // Nothing is mapped yet. Say now what would fail later.
            os::check_growable(&map.file, writable)?;
        }
        Ok(map)
    }

    /// Make everything visible that the file holds now, and return the new
    /// length. Does nothing if the file has not grown.
    ///
    /// The cost does not depend on the size of the file. Threads that read
    /// the mapping are not disturbed and do not delay this call.
    ///
    /// # Errors
    ///
    /// In each case the mapping stays as it was and can still be used:
    ///
    /// - `InvalidInput` if the file is longer than
    ///   [`capacity`](Self::capacity). Map it again with a larger one.
    /// - `UnexpectedEof` if the file is shorter than [`len`](Self::len).
    ///   Someone broke the contract of [`map`](Self::map): do not touch the
    ///   missing bytes.
    /// - The OS error.
    ///
    /// # Example
    ///
    /// See [`GrowMmap`].
    pub fn refresh(&self) -> io::Result<usize> {
        // Nothing in here leaves a half-done state behind, so a panic in
        // another thread is no reason to stop.
        let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        let len = self.len.load(Ordering::Relaxed);
        let file_len = os::file_len(&self.file)?;
        if file_len < len as u64 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("the file was shortened to {file_len} bytes while {len} are mapped"),
            ));
        }
        let new_len = usize::try_from(file_len)
            .ok()
            .filter(|n| *n <= self.capacity)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "the file has {file_len} bytes, the capacity is {}",
                        self.capacity
                    ),
                )
            })?;
        if new_len == len {
            return Ok(len);
        }
        match &mut *view {
            // SAFETY: the file this view was made of. It has `new_len` bytes,
            // and that is at most the capacity.
            Some(view) => unsafe { view.extend(&self.file, new_len)? },
            None => {
                // SAFETY: `0 < new_len <= capacity`, the capacity is a
                // multiple of the page size and at most `isize::MAX`, and
                // `new_len` is the length of the file.
                let (base, new) =
                    unsafe { os::map_growable(&self.file, self.writable, new_len, self.capacity)? };
                self.base.store(base.as_ptr(), Ordering::Relaxed);
                *view = Some(new);
            }
        }
        self.len.store(new_len, Ordering::Release);
        Ok(new_len)
    }

    /// Bytes visible since the last [`refresh`](Self::refresh).
    ///
    /// # Example
    ///
    /// ```
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { mmap_lib::GrowMmap::map(&file, 1 << 20)? };
    /// file.set_len(10)?;
    /// assert_eq!(map.len(), 0);
    /// map.refresh()?;
    /// assert_eq!(map.len(), 10);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// Whether no byte is visible yet.
    ///
    /// # Example
    ///
    /// See [`map`](Self::map).
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The length up to which the mapping can grow.
    ///
    /// # Example
    ///
    /// ```
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { mmap_lib::GrowMmap::map(&file, 1)? };
    /// assert_eq!(map.capacity(), mmap_lib::mem::page_size()?); // whole pages
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The first byte. The address stays the same from the moment the
    /// mapping is not empty.
    ///
    /// # Example
    ///
    /// ```
    /// let file = tempfile::tempfile()?;
    /// file.set_len(1)?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { mmap_lib::GrowMmap::map(&file, 1 << 20)? };
    /// let start = map.as_ptr();
    /// file.set_len(1 << 20)?;
    /// map.refresh()?;
    /// assert_eq!(map.as_ptr(), start);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.as_slice().as_ptr()
    }

    /// The first byte, for writing.
    ///
    /// The pointer may be used to write to the first [`len`](Self::len)
    /// bytes if this value was made with [`map_mut`](Self::map_mut), and
    /// only to bytes that no slice covers and that no other thread reads or
    /// writes at the same time. On a mapping made with [`map`](Self::map)
    /// writing kills the process.
    ///
    /// # Example
    ///
    /// See [`map_mut`](Self::map_mut).
    #[inline]
    #[must_use]
    pub fn as_mut_ptr(&self) -> *mut u8 {
        // Not through a slice: a pointer derived from `&[u8]` must not be
        // written to. `len` first, so that `base` is the one it belongs to.
        let _ = self.len();
        self.base.load(Ordering::Relaxed)
    }

    /// Write the changed bytes in `[offset, offset + len)` to the disk and
    /// wait for it, as [`MmapMut::flush_range`](crate::MmapMut::flush_range)
    /// does. Does nothing on a read-only mapping.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the range does not lie inside the visible bytes.
    /// - The OS error.
    ///
    /// # Example
    ///
    /// See [`map_mut`](Self::map_mut).
    pub fn flush_range(&self, offset: usize, len: usize) -> io::Result<()> {
        self.flush_range_with(offset, len, FlushLevel::Durable)
    }

    /// [`flush_range`](Self::flush_range) with a choice of how long to wait.
    ///
    /// # Errors
    ///
    /// As for [`flush_range`](Self::flush_range). See also
    /// [`MmapMut::flush_with`](crate::MmapMut::flush_with).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::{FlushLevel, GrowMmap};
    ///
    /// let file = tempfile::tempfile()?;
    /// file.set_len(100)?;
    /// // SAFETY: the file is private to this example and never shortened.
    /// let map = unsafe { GrowMmap::map_mut(&file, 1 << 20)? };
    /// map.flush_range_with(0, 100, FlushLevel::Start)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn flush_range_with(&self, offset: usize, len: usize, level: FlushLevel) -> io::Result<()> {
        let span = range::flush_span(0, self.len(), offset, len, os::page_size()?)?;
        let Some((start, count)) = span.filter(|_| self.writable) else {
            return Ok(());
        };
        // In bounds: `start + count <= len`.
        let addr = self.as_mut_ptr().wrapping_add(start);
        // SAFETY: `flush_span` returned a page-aligned, non-empty range
        // inside the visible bytes of a live shared writable view.
        unsafe { os::flush_shared(addr, count, &self.file, level) }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        let len = self.len();
        let base = self.base.load(Ordering::Relaxed);
        // SAFETY: the `Acquire` load of `len` saw a store made after `base`
        // was set and after the system made `len` bytes at `base`
        // accessible. They stay so until `self` is dropped, which this
        // borrow prevents. With `len == 0`, `base` is non-null and aligned,
        // which is enough for an empty slice. Nothing changes the bytes
        // meanwhile (contract of `map`), and `len <= isize::MAX`.
        unsafe { slice::from_raw_parts(base, len) }
    }
}

impl Drop for GrowMmap {
    fn drop(&mut self) {
        let view = self.view.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let (Some(view), Some(base)) = (view.take(), NonNull::new(*self.base.get_mut())) {
            // SAFETY: `base` and `capacity` are those of `map_growable`, the
            // view is released once, and no borrow outlives `self`.
            unsafe { view.unmap(base, self.capacity) };
        }
    }
}

impl Deref for GrowMmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for GrowMmap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl fmt::Debug for GrowMmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrowMmap")
            .field("ptr", &self.as_ptr())
            .field("len", &self.len())
            .field("capacity", &self.capacity)
            .field("writable", &self.writable)
            .finish()
    }
}
