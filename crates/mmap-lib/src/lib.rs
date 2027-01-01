//! Memory mapping for library authors: files and anonymous memory, with
//! checked ranges and errors instead of surprises.
//!
//! This crate makes the operating system calls that create, flush and
//! release a mapping, and nothing else: no lock to read, no policy, no threads. It
//! depends on `libc` on Unix and on nothing on Windows.
//!
//! To read, share or change files in an application, use
//! [`mmap-io`](https://docs.rs/mmap-io), which is built on this crate and
//! needs no `unsafe`.
//!
//! The names are those of `memmap2`: [`Mmap`], [`MmapMut`],
//! [`MmapOptions`]. See [the README](https://crates.io/crates/mmap-lib) for
//! what differs.
//!
//! # Types
//!
//! - [`Mmap`]: read-only, shared view of a file. Derefs to `[u8]`.
//! - [`MmapMut`]: writable view. Shared with the file
//!   ([`MmapOptions::map_mut`]), private copy-on-write
//!   ([`MmapOptions::map_copy`]), or anonymous
//!   ([`MmapMut::map_anon`]). Derefs to `[u8]` and `mut [u8]`.
//! - [`MmapOptions`]: builder for an offset / length window.
//! - [`GrowMmap`]: a mapping that follows a growing file without moving.
//! - [`mem`] and [`file`](mod@file): the same system calls for code that keeps its own
//!   bookkeeping.
//!
//! # Guarantees
//!
//! - Every `(offset, len)` is validated with checked arithmetic before
//!   any pointer is formed or any syscall is made. Invalid ranges
//!   return `io::ErrorKind::InvalidInput`; nothing in this crate
//!   panics on caller input.
//! - A window that would extend past the end of the file is rejected
//!   up front instead of producing a mapping that faults (`SIGBUS`) on
//!   access.
//! - Arbitrary offsets are supported: the OS mapping starts at the
//!   offset rounded down to the OS granularity (page size on Unix,
//!   allocation granularity on Windows) and the extra leading bytes
//!   are hidden.
//! - Zero-length windows (empty file, `len(0)`, offset at end of file)
//!   create no OS mapping at all and deref to an empty slice.
//! - `flush` waits until the drive says the data is safe, on every system.
//!   [`FlushLevel`] has the faster choices.
//! - Access through `Deref` is a pointer and a length: no allocation,
//!   no lock, no syscall.
//! - A mapping stays valid after the `File` it was created from is
//!   dropped.
//!
//! # Platform support
//!
//! Unix (Linux, Android, macOS, iOS, FreeBSD and the other BSDs) and
//! Windows have native backends. On any other target every constructor
//! returns `io::ErrorKind::Unsupported`.
//!
//! # Example
//!
//! ```
//! use std::fs::OpenOptions;
//! use mmap_lib::{Mmap, MmapMut};
//!
//! # fn main() -> std::io::Result<()> {
//! let dir = tempfile::tempdir()?;
//! let path = dir.path().join("data.bin");
//! let file = OpenOptions::new()
//!     .read(true)
//!     .write(true)
//!     .create(true)
//!     .truncate(true)
//!     .open(&path)?;
//! file.set_len(16)?;
//!
//! // SAFETY: the file is private to this example; nothing else
//! // modifies or truncates it while the mappings are alive.
//! let mut rw = unsafe { MmapMut::map_mut(&file)? };
//! rw[..5].copy_from_slice(b"hello");
//! rw.flush()?;
//! drop(rw);
//!
//! let ro = unsafe { Mmap::map(&file)? };
//! assert_eq!(&ro[..5], b"hello");
//! # Ok(())
//! # }
//! ```

#![cfg_attr(not(test), deny(clippy::unwrap_used))]
#![deny(missing_docs)]
#![doc(html_root_url = "https://docs.rs/mmap-lib")]

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};
use std::ptr::NonNull;
use std::slice;

/// Compiles and runs the example in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

pub mod file;
mod grow;
pub mod mem;
mod range;

pub use grow::GrowMmap;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as os;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

#[cfg(not(any(unix, windows)))]
mod stub;
#[cfg(not(any(unix, windows)))]
use stub as os;

/// Requested access for a file-backed mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// `PROT_READ` + `MAP_SHARED` / `PAGE_READONLY` + `FILE_MAP_READ`.
    Read,
    /// `PROT_READ|PROT_WRITE` + `MAP_SHARED` /
    /// `PAGE_READWRITE` + `FILE_MAP_WRITE`.
    Write,
    /// `PROT_READ|PROT_WRITE` + `MAP_PRIVATE` /
    /// `PAGE_WRITECOPY` + `FILE_MAP_COPY`.
    Copy,
}

/// What kind of OS mapping a `Mapping` is. Fixed at creation; decides
/// which protections it may switch between and whether `DontNeed`
/// advice would discard private data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Shared file mapping created read-only.
    Read,
    /// Shared file mapping created writable.
    Write,
    /// Private copy-on-write file mapping.
    Copy,
    /// Private anonymous mapping.
    Anon,
}

impl Kind {
    /// Private memory: `MADV_DONTNEED` discards its contents.
    fn is_private(self) -> bool {
        matches!(self, Kind::Copy | Kind::Anon)
    }
}

/// Page protection for [`Mmap::make_mut`] and
/// [`MmapMut::make_read_only`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protection {
    /// `PROT_READ` / `PAGE_READONLY`.
    ReadOnly,
    /// `PROT_READ|PROT_WRITE` / `PAGE_READWRITE`.
    ReadWrite,
    /// `PROT_READ|PROT_WRITE` on a private mapping / `PAGE_WRITECOPY`.
    WriteCopy,
}

/// What a mapping is kept out of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exclude {
    /// The memory of child processes.
    Fork,
    /// Core dumps.
    Dumps,
}

/// Optional mapping flags set through [`MmapOptions`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MapFlags {
    /// `MAP_POPULATE` (Linux / Android).
    pub(crate) populate: bool,
    /// `MAP_HUGETLB` for anonymous mappings (Linux / Android).
    pub(crate) huge: bool,
}

/// How far a flush goes before it returns.
///
/// | | Linux, Android | macOS, BSD | Windows |
/// |---|---|---|---|
/// | `Start` | `msync(MS_ASYNC)`, which does nothing | `msync(MS_ASYNC)` | `FlushViewOfFile` |
/// | `Written` | as `Durable` | `msync(MS_SYNC)` | `FlushViewOfFile` |
/// | `Durable` | `msync(MS_SYNC)` | `msync(MS_SYNC)`, then [`file::sync`] | `FlushViewOfFile`, then `FlushFileBuffers` |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushLevel {
    /// Ask the system to write the changes soon, and do not wait.
    Start,
    /// Wait until the changes are handed to the drive. They may still be in
    /// its cache, and a power cut can lose them. Faster than `Durable` on
    /// macOS and Windows.
    Written,
    /// Wait until the drive says that the changes are safe. They survive a
    /// power cut, unless the drive says so too early.
    Durable,
}

/// What the program will do with a range of memory. Every value is a hint
/// that the OS may ignore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advice {
    /// Nothing special. Takes back an earlier `Random` or `Sequential`.
    Normal,
    /// Access in random order: do not read ahead.
    Random,
    /// Access from start to end: read ahead further.
    Sequential,
    /// Access soon: start reading the range in.
    WillNeed,
    /// No access soon: the pages may be dropped. On private memory this
    /// throws the contents away, so the checked methods refuse it there.
    DontNeed,
}

/// One OS mapping, or the empty placeholder.
///
/// Invariants:
/// - `len == 0` if and only if no OS mapping exists. Then `ptr` is a
///   non-null, granularity-aligned address that is never dereferenced
///   for more than zero bytes and never unmapped.
/// - Otherwise the OS mapping starts at `ptr - delta`, is `os_len`
///   bytes long with `delta + len <= os_len <= isize::MAX` (`os_len`
///   exceeds `delta + len` only for huge-page anonymous mappings, which
///   are rounded up to the huge page size), is readable for its whole
///   length, and is owned exclusively by this value.
/// - `kind` records how the mapping was created and never changes,
///   except that `make_mut` of a `Kind::Read` mapping turns it into
///   `Kind::Write` once the OS granted write access.
struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
    delta: usize,
    os_len: usize,
    backing: os::Backing,
    kind: Kind,
}

// SAFETY: `Mapping` owns its OS mapping exclusively, in the same way a
// `Box<[u8]>` owns its allocation: the address is not shared with any
// other Rust value, a mapping is valid process-wide (from every
// thread), and `munmap` / `UnmapViewOfFile` may be called from any
// thread. Outside Linux `Backing::Shared` holds a `File`, which
// is itself `Send + Sync`. Through `&Mapping` the public types only
// produce `&[u8]` and raw pointers; `&mut [u8]` is produced only from
// `&mut MmapMut`, so the borrow checker rules out data races inside
// the process. Modification from outside the process is excluded by
// the `# Safety` contract of the file-backed constructors.
unsafe impl Send for Mapping {}
// SAFETY: see the `Send` impl above; shared references only permit
// reads of the mapped bytes and validated flush / advise / lock
// syscalls, all of which are thread-safe and leave the bytes unchanged
// (`DontNeed` on private memory, which would change them, is refused).
unsafe impl Sync for Mapping {}

impl Mapping {
    /// The zero-length placeholder. No OS call is made.
    fn empty(align: usize, kind: Kind) -> Self {
        // Use an aligned non-null address with no allocation behind it,
        // as `NonNull::dangling` does but aligned to the mapping
        // granularity so pointer arithmetic by callers on an empty
        // mapping sees the same alignment as on a real one. Valid for
        // zero-length slices, which is the only way it is used.
        let ptr = NonNull::new(std::ptr::null_mut::<u8>().wrapping_add(align))
            .unwrap_or(NonNull::dangling());
        Self {
            ptr,
            len: 0,
            delta: 0,
            os_len: 0,
            backing: os::Backing::Private,
            kind,
        }
    }

    /// Wrap a fresh OS mapping described by `layout`.
    ///
    /// # Safety
    ///
    /// `base` must be the start of a live OS mapping of exactly
    /// `os_len >= layout.map_len` bytes, with `layout.len > 0`, that
    /// nothing else owns.
    unsafe fn from_os(
        base: NonNull<u8>,
        layout: &range::Layout,
        os_len: usize,
        backing: os::Backing,
        kind: Kind,
    ) -> Self {
        // SAFETY: `layout.delta < layout.map_len <= os_len` because
        // `map_len == delta + len` and `len > 0` (caller contract), so
        // `base + delta` stays inside the mapping and cannot be null
        // (a mapping never wraps around the address space).
        let ptr = unsafe { NonNull::new_unchecked(base.as_ptr().add(layout.delta)) };
        Self {
            ptr,
            len: layout.len,
            delta: layout.delta,
            os_len,
            backing,
            kind,
        }
    }

    /// Start of the OS mapping (equal to `ptr` when `delta == 0`).
    #[inline]
    fn base(&self) -> *mut u8 {
        // `delta <= ptr - base` by construction, so this stays in
        // bounds; `wrapping_sub` keeps it free of `unsafe`.
        self.ptr.as_ptr().wrapping_sub(self.delta)
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: per the struct invariants `ptr` is non-null and, when
        // `len > 0`, valid for reads of `len` bytes for as long as
        // `self` is alive; when `len == 0` any non-null aligned pointer
        // is valid. `len <= isize::MAX` (range::MAX_LEN). File pages
        // and anonymous pages are initialised by the kernel. No `&mut`
        // to the same bytes can coexist with this `&self` borrow inside
        // safe code; outside writers are excluded by the constructors'
        // `# Safety` contract.
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: as in `as_slice`, plus: only called for writable
        // mappings (`MmapMut`), and `&mut self` guarantees no other
        // borrow of the bytes exists in safe code.
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// Validate `[offset, offset + len)` against the window and return
    /// the page-aligned span of the OS mapping that covers it, as a
    /// start address and byte count, or `None` for an empty range.
    ///
    /// A returned span is non-empty, page aligned, and inside the live
    /// OS mapping: the precondition of every ranged `os::` call
    /// (`flush`, `advise`, `lock`).
    fn span(&self, offset: usize, len: usize) -> io::Result<Option<(*mut u8, usize)>> {
        // All validation happens in `flush_span` before any pointer
        // arithmetic. An empty mapping only accepts (0, 0) and returns
        // `None` without touching `ptr`.
        let page = os::page_size()?;
        let Some((start, count)) = range::flush_span(self.delta, self.len, offset, len, page)?
        else {
            return Ok(None);
        };
        // SAFETY: `count > 0` implies `self.len > 0`, so a real OS
        // mapping of `os_len >= delta + len` bytes starts at `base()`.
        // `flush_span` guarantees `start + count <= delta + len`, so
        // `base + start` is inside the mapping, and `start` is a
        // multiple of the page size, so the address is page aligned
        // (the mapping base is aligned to at least a page).
        let addr = unsafe { self.base().add(start) };
        Ok(Some((addr, count)))
    }

    fn flush(&self, offset: usize, len: usize, mode: FlushLevel) -> io::Result<()> {
        let Some((addr, count)) = self.span(offset, len)? else {
            return Ok(());
        };
        // SAFETY: `span` returned a page-aligned, non-empty range inside
        // this live mapping, which is `os::flush`'s contract.
        unsafe { os::flush(addr, count, &self.backing, mode) }
    }

    fn advise(&self, advice: Advice, offset: usize, len: usize) -> io::Result<()> {
        // Validate first so a bad range is reported as a range error.
        let span = self.span(offset, len)?;
        if advice == Advice::DontNeed && self.kind.is_private() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "DontNeed is refused on private (copy-on-write or anonymous) mappings: \
                 it would discard the private pages while they may be borrowed",
            ));
        }
        let Some((addr, count)) = span else {
            return Ok(());
        };
        #[cfg(unix)]
        let (addr, count) = match self.backing.hint_unit() {
            Some(unit) => {
                let start = addr as usize - self.base() as usize;
                let (start, count) = range::widen(start, count, unit, self.os_len);
                // SAFETY: `widen` keeps `start + count` within `os_len`,
                // the length of the live OS mapping that starts at
                // `base()`, and `start` a multiple of the huge page size.
                (unsafe { self.base().add(start) }, count)
            }
            None => (addr, count),
        };
        // SAFETY: page-aligned, non-empty range inside this live
        // mapping (`span`), and DontNeed on private memory was refused
        // above, which is `os::advise`'s contract.
        unsafe { os::advise(addr, count, advice) }
    }

    fn lock(&self, lock: bool) -> io::Result<()> {
        let Some((addr, count)) = self.span(0, self.len)? else {
            return Ok(());
        };
        // SAFETY: page-aligned, non-empty range inside this live
        // mapping (`span`), which is `os::lock`'s contract.
        unsafe { os::lock(addr, count, lock) }
    }

    fn exclude(&self, from: Exclude) -> io::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        // SAFETY: `len > 0`, so `base()` / `os_len` describe exactly the
        // live OS mapping this value owns (`os::exclude`'s contract).
        unsafe { os::exclude(self.base(), self.os_len, from) }
    }

    fn prefer_huge_pages(&self) -> io::Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        // Memory on reserved huge pages has them already, and the kernel
        // refuses the hint there.
        #[cfg(unix)]
        if self.backing.hint_unit().is_some() {
            return Ok(());
        }
        // SAFETY: `len > 0`, so `base()` / `os_len` describe exactly the
        // live OS mapping this value owns.
        unsafe { os::prefer_huge_pages(self.base(), self.os_len) }
    }

    /// Change the protection of the whole OS mapping. Takes `self` by
    /// value, so no borrow of the bytes can be alive. On error the
    /// mapping is dropped (unmapped) and the error returned.
    fn protect(self, prot: Protection) -> io::Result<Self> {
        if self.len == 0 {
            return Ok(self);
        }
        // SAFETY: `len > 0`, so `base()` / `os_len` describe exactly the
        // live OS mapping this value owns, and it is held by value, so
        // no Rust reference into it exists (`os::protect`'s contract).
        unsafe { os::protect(self.base(), self.os_len, prot)? };
        Ok(self)
    }

    /// Give the mapping write access again (or for the first time, for
    /// a `Kind::Read` shared file mapping).
    fn into_writable(mut self) -> io::Result<Self> {
        let prot = match self.kind {
            Kind::Read => {
                // Unix: flush must call msync from now on. Windows: a
                // PAGE_READONLY section cannot become writable; fails
                // here before any OS call.
                if self.len > 0 {
                    self.backing.mark_shared_writable()?;
                }
                self.kind = Kind::Write;
                Protection::ReadWrite
            }
            Kind::Write | Kind::Anon => Protection::ReadWrite,
            Kind::Copy => Protection::WriteCopy,
        };
        self.protect(prot)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        // SAFETY: `len > 0`, so `base()` is the start of a live OS
        // mapping of `os_len` bytes (at most isize::MAX, checked at
        // creation) owned by this value. `drop` runs at most once and
        // no borrow of the bytes can outlive `self`.
        unsafe { os::unmap(self.base(), self.os_len, &self.backing) };
    }
}

/// Builder for a mapping window: file offset, length, and optional
/// flags ([`populate`](Self::populate), [`huge`](Self::huge)).
///
/// Mirrors `memmap2::MmapOptions` for these options
/// (`offset`, `len`, `populate`, `huge`). The constructors that map a file are `unsafe`;
/// see [`MmapOptions::map`] for the contract.
///
/// # Example
///
/// ```
/// use std::io::Write;
/// use mmap_lib::MmapOptions;
///
/// # fn main() -> std::io::Result<()> {
/// let mut file = tempfile::tempfile()?;
/// file.write_all(b"0123456789")?;
///
/// // SAFETY: the temporary file is private to this example.
/// let window = unsafe { MmapOptions::new().offset(3).len(4).map(&file)? };
/// assert_eq!(&window[..], b"3456");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Default)]
pub struct MmapOptions {
    offset: u64,
    len: Option<usize>,
    file_len: Option<u64>,
    flags: MapFlags,
}

impl MmapOptions {
    /// Options for a window starting at offset 0 and running to the end
    /// of the file.
    ///
    /// # Example
    ///
    /// ```
    /// let opts = mmap_lib::MmapOptions::new();
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub const fn new() -> Self {
        Self {
            offset: 0,
            len: None,
            file_len: None,
            flags: MapFlags {
                populate: false,
                huge: false,
            },
        }
    }

    /// Start the window at byte `offset` of the file. Any value is
    /// accepted here; it is validated against the file size when the
    /// mapping is created. Ignored by [`map_anon`](Self::map_anon).
    ///
    /// # Example
    ///
    /// ```
    /// let mut opts = mmap_lib::MmapOptions::new();
    /// opts.offset(4096);
    /// ```
    pub fn offset(&mut self, offset: u64) -> &mut Self {
        self.offset = offset;
        self
    }

    /// Make the window `len` bytes long. Without this call the window
    /// runs from the offset to the end of the file. Required (else
    /// zero) for [`map_anon`](Self::map_anon).
    ///
    /// # Example
    ///
    /// ```
    /// let mut opts = mmap_lib::MmapOptions::new();
    /// opts.offset(10).len(20);
    /// ```
    pub fn len(&mut self, len: usize) -> &mut Self {
        self.len = Some(len);
        self
    }

    /// Pre-fault the mapping when it is created (`MAP_POPULATE` on
    /// Linux and Android): the `mmap` call itself reads every page in
    /// (file) or allocates it (anonymous), so first accesses do not
    /// fault. Creation takes longer and commits memory up front. On
    /// other platforms the option is accepted and has no effect.
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapOptions::new().len(8192).populate().map_anon()?;
    /// assert_eq!(anon.len(), 8192);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn populate(&mut self) -> &mut Self {
        self.flags.populate = true;
        self
    }

    /// Back an anonymous mapping ([`map_anon`](Self::map_anon)) with
    /// explicit huge pages: `MAP_HUGETLB` on Linux and Android, using
    /// the default huge page size from `/proc/meminfo`. The OS mapping
    /// is rounded up to whole huge pages; [`MmapMut::len`] still
    /// reports the requested length.
    ///
    /// Huge pages must be reserved by the administrator
    /// (`vm.nr_hugepages`); without them `map_anon` fails with the OS
    /// error (usually `ENOMEM`) and does not fall back. Try
    /// again without this option if normal pages will do, perhaps with
    /// [`MmapMut::prefer_huge_pages`], which needs no reserved pages.
    /// Ignored for file mappings and on other platforms (Windows large
    /// pages need `SeLockMemoryPrivilege` and are not used).
    ///
    /// # Example
    ///
    /// ```
    /// let mut opts = mmap_lib::MmapOptions::new();
    /// opts.len(2 * 1024 * 1024).huge();
    /// // On Linux this fails unless huge pages are reserved.
    /// if let Ok(map) = opts.map_anon() {
    ///     assert_eq!(map.len(), 2 * 1024 * 1024);
    /// }
    /// ```
    pub fn huge(&mut self) -> &mut Self {
        self.flags.huge = true;
        self
    }

    /// Say how long the file is, instead of having every call ask the OS.
    /// For code that has just read the length anyway.
    ///
    /// # Safety
    ///
    /// Whenever this value maps a file, `len` must not be larger than that
    /// file. The window is checked against it, and a window past the real
    /// end of the file faults (`SIGBUS`) when it is touched.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::MmapOptions;
    ///
    /// let file = tempfile::tempfile()?;
    /// file.set_len(100)?;
    /// let len = file.metadata()?.len();
    /// // SAFETY: the file is private to this example, and `len` is its length.
    /// let map = unsafe { MmapOptions::new().assume_file_len(len).map(&file)? };
    /// assert_eq!(map.len(), 100);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub unsafe fn assume_file_len(&mut self, len: u64) -> &mut Self {
        self.file_len = Some(len);
        self
    }

    /// Validate the window against `file` and create the OS mapping.
    ///
    /// # Safety
    ///
    /// Same contract as [`MmapOptions::map`].
    unsafe fn map_impl(&self, file: &File, access: Access) -> io::Result<Mapping> {
        let file_len = match self.file_len {
            Some(len) => len,
            None => file.metadata()?.len(),
        };
        let gran = os::offset_granularity()?;
        let len = range::resolve_len(file_len, self.offset, self.len, range::MAX_LEN)?;
        let layout = range::layout(self.offset, len, gran, range::MAX_LEN)?;
        let kind = match access {
            Access::Read => Kind::Read,
            Access::Write => Kind::Write,
            Access::Copy => Kind::Copy,
        };
        if layout.len == 0 {
            return Ok(Mapping::empty(gran, kind));
        }
        // SAFETY: `layout.len > 0` so `map_len > 0`; the window lies
        // inside the file (`resolve_len`) and `layout` aligned the
        // offset to `offset_granularity()`. The mapping is handed
        // straight to `Mapping`, which unmaps it exactly once.
        let (base, backing) = unsafe { os::map_file(file, access, &layout, self.flags)? };
        // SAFETY: `base` is a fresh mapping of `layout.map_len` bytes
        // with `layout.len > 0`, owned by nobody else.
        Ok(unsafe { Mapping::from_os(base, &layout, layout.map_len, backing, kind) })
    }

    /// Create a read-only, shared mapping of the window.
    ///
    /// Writes to the file made by other mappings or processes become
    /// visible through this mapping (it shares the page cache).
    ///
    /// # Safety
    ///
    /// The returned value hands out `&[u8]` that Rust assumes nothing
    /// else changes while it is borrowed. The OS cannot enforce that
    /// for a file, so the caller must guarantee that, for the lifetime
    /// of the mapping, the mapped range is neither modified nor
    /// truncated by:
    ///
    /// - another mapping of the same file in this process, while a
    ///   slice borrowed from this mapping is alive;
    /// - `write` / `set_len` / any other I/O on the file in this
    ///   process;
    /// - any other process.
    ///
    /// Concurrent modification is undefined behaviour under Rust's
    /// aliasing rules (in practice: torn or changing reads). Truncation
    /// below the mapped range makes later accesses raise `SIGBUS` on
    /// Unix or an `EXCEPTION_IN_PAGE_ERROR` on Windows (Windows refuses
    /// to shrink a file with a live view, with `ERROR_USER_MAPPED_FILE`,
    /// but other processes may still write to it). Typical ways to meet
    /// the contract are file permissions, advisory locks honoured by
    /// all writers, or a private temporary file.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the offset is past the end of the file, if
    ///   `offset + len` overflows or exceeds the file size, or if the
    ///   window does not fit in this target's address space
    ///   (`isize::MAX`, relevant on 32-bit targets).
    /// - The OS error if reading the file metadata or creating the
    ///   mapping fails (for example a file not opened for reading).
    /// - `Unsupported` on targets without a mapping backend.
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// use mmap_lib::MmapOptions;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(b"abcdef")?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { MmapOptions::new().offset(2).map(&file)? };
    /// assert_eq!(&map[..], b"cdef");
    /// # Ok(())
    /// # }
    /// ```
    pub unsafe fn map(&self, file: &File) -> io::Result<Mmap> {
        // SAFETY: forwarded caller contract.
        unsafe { self.map_impl(file, Access::Read) }.map(|map| Mmap { map })
    }

    /// Create a writable mapping of the window that is shared with the
    /// file: writes reach the file (after [`MmapMut::flush`] for
    /// durability) and are visible to other mappings of it.
    ///
    /// The file must be opened for reading and writing.
    ///
    /// # Safety
    ///
    /// Same contract as [`map`](Self::map). In addition, writes through
    /// this mapping are visible to other mappings of the file, so the
    /// caller must not write here while a slice borrowed from another
    /// mapping of the same range is alive.
    ///
    /// # Errors
    ///
    /// Same as [`map`](Self::map); a file opened read-only fails with
    /// the OS permission error.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::MmapOptions;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(8192)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut map = unsafe { MmapOptions::new().offset(4096).map_mut(&file)? };
    /// map[0] = 7;
    /// map.flush()?;
    /// # Ok(())
    /// # }
    /// ```
    pub unsafe fn map_mut(&self, file: &File) -> io::Result<MmapMut> {
        // SAFETY: forwarded caller contract.
        unsafe { self.map_impl(file, Access::Write) }.map(|map| MmapMut { map })
    }

    /// Create a private copy-on-write mapping of the window
    /// (`MAP_PRIVATE` on Unix, `PAGE_WRITECOPY` / `FILE_MAP_COPY` on
    /// Windows). Writes stay in this process and never reach the file;
    /// [`MmapMut::flush`] is a no-op that returns `Ok`.
    ///
    /// The file only needs to be opened for reading.
    ///
    /// # Safety
    ///
    /// Same contract as [`map`](Self::map). Pages that have not been
    /// written yet may still reflect later changes to the file (POSIX
    /// leaves this unspecified; Windows shows them), so outside
    /// modification is excluded for the same reason.
    ///
    /// # Errors
    ///
    /// Same as [`map`](Self::map).
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// use mmap_lib::MmapOptions;
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(b"original")?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut cow = unsafe { MmapOptions::new().map_copy(&file)? };
    /// cow[..4].copy_from_slice(b"EDIT");
    /// assert_eq!(&cow[..], b"EDITinal");
    /// # Ok(())
    /// # }
    /// ```
    pub unsafe fn map_copy(&self, file: &File) -> io::Result<MmapMut> {
        // SAFETY: forwarded caller contract.
        unsafe { self.map_impl(file, Access::Copy) }.map(|map| MmapMut { map })
    }

    /// Create a private, zero-filled anonymous mapping of the configured
    /// length (zero if [`len`](Self::len) was not called). The offset is
    /// ignored.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the length exceeds `isize::MAX` (after
    ///   rounding up to the huge page size when [`huge`](Self::huge) is
    ///   set).
    /// - The OS error if the kernel refuses the allocation, including
    ///   a [`huge`](Self::huge) request with no huge pages available.
    /// - `Unsupported` on targets without a mapping backend.
    ///
    /// # Example
    ///
    /// ```
    /// let mut anon = mmap_lib::MmapOptions::new().len(4096).map_anon()?;
    /// assert!(anon.iter().all(|&b| b == 0));
    /// anon[0] = 1;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn map_anon(&self) -> io::Result<MmapMut> {
        let gran = os::offset_granularity()?;
        let layout = range::layout(0, self.len.unwrap_or(0), gran, range::MAX_LEN)?;
        if layout.len == 0 {
            return Ok(MmapMut {
                map: Mapping::empty(gran, Kind::Anon),
            });
        }
        // SAFETY: `layout.map_len == layout.len > 0` and at most
        // isize::MAX. The mapping is handed straight to `Mapping`.
        let (base, backing, os_len) = unsafe { os::map_anon(layout.map_len, self.flags)? };
        // SAFETY: fresh mapping of `os_len >= map_len` bytes with
        // `len > 0`, owned by nobody else.
        Ok(MmapMut {
            map: unsafe { Mapping::from_os(base, &layout, os_len, backing, Kind::Anon) },
        })
    }
}

/// A read-only, shared memory mapping of a file window.
///
/// Derefs to `[u8]`. Created with [`Mmap::map`] or
/// [`MmapOptions::map`]. The mapping is released when the value is
/// dropped; it does not keep the `File` open in Rust terms, but the OS
/// keeps the underlying file alive until the mapping is gone.
///
/// `Mmap` is `Send + Sync`: any number of threads may read it
/// concurrently.
///
/// # Example
///
/// ```
/// use std::io::Write;
/// use mmap_lib::Mmap;
///
/// # fn main() -> std::io::Result<()> {
/// let mut file = tempfile::tempfile()?;
/// file.write_all(b"data")?;
/// // SAFETY: the temporary file is private to this example.
/// let map = unsafe { Mmap::map(&file)? };
/// drop(file); // the mapping stays valid
/// assert_eq!(&*map, b"data");
/// # Ok(())
/// # }
/// ```
pub struct Mmap {
    map: Mapping,
}

impl Mmap {
    /// Map the whole file read-only. Equivalent to
    /// `MmapOptions::new().map(file)`.
    ///
    /// # Safety
    ///
    /// See [`MmapOptions::map`].
    ///
    /// # Errors
    ///
    /// See [`MmapOptions::map`].
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(b"xyz")?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// assert_eq!(map.len(), 3);
    /// # Ok(())
    /// # }
    /// ```
    pub unsafe fn map(file: &File) -> io::Result<Self> {
        // SAFETY: forwarded caller contract.
        unsafe { MmapOptions::new().map(file) }
    }

    /// Length of the window in bytes.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// assert_eq!(map.len(), 0);
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len
    }

    /// Whether the window is empty (no OS mapping exists).
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// assert!(map.is_empty());
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.len == 0
    }

    /// Pointer to the first byte of the window. For an empty window
    /// this is a non-null, aligned address that must not be read.
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(b"q")?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// // SAFETY: the window is one byte long and alive.
    /// assert_eq!(unsafe { *map.as_ptr() }, b'q');
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.map.ptr.as_ptr().cast_const()
    }
}

impl Mmap {
    /// Give the mapping write access, consuming it (`mprotect` on Unix,
    /// `VirtualProtect` on Windows).
    ///
    /// For a mapping that came from [`MmapMut::make_read_only`] this
    /// restores the original access: shared writes reach the file,
    /// copy-on-write and anonymous mappings stay private.
    ///
    /// For a mapping created read-only ([`Mmap::map`] /
    /// [`MmapOptions::map`]):
    ///
    /// - **Unix**: the file must have been opened for writing, or the
    ///   call fails with the OS permission error (`EACCES`). The result
    ///   is a shared writable mapping; [`MmapMut::flush`] writes it
    ///   back. The writes are visible to every other mapping of the file,
    ///   which is covered by the `# Safety` contract the mapping was
    ///   created under: nothing else may hold a borrow of those bytes
    ///   while they are written.
    /// - **Windows**: always fails with `io::ErrorKind::Unsupported`. The
    ///   view belongs to a `PAGE_READONLY` section, which can never be
    ///   made writable. Map with [`MmapOptions::map_mut`] and use
    ///   [`MmapMut::make_read_only`] when a mapping has to switch.
    ///
    /// An empty mapping is converted without a syscall.
    ///
    /// # Errors
    ///
    /// The OS error from `mprotect` / `VirtualProtect`, or `Unsupported`
    /// as described above. The mapping is released on error.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let mut anon = mmap_lib::MmapMut::map_anon(4096)?;
    /// anon[0] = 1;
    /// let ro = anon.make_read_only()?;
    /// assert_eq!(ro[0], 1);
    /// let mut rw = ro.make_mut()?;
    /// rw[0] = 2;
    /// assert_eq!(rw[0], 2);
    /// # Ok(())
    /// # }
    /// ```
    pub fn make_mut(self) -> io::Result<MmapMut> {
        let Mmap { map } = self;
        map.into_writable().map(|map| MmapMut { map })
    }

    /// Advise the kernel about the expected access pattern for the
    /// whole mapping. See [`advise_range`](Self::advise_range).
    ///
    /// # Errors
    ///
    /// See [`advise_range`](Self::advise_range).
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// use mmap_lib::Advice;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(&[7u8; 8192])?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// map.advise(Advice::Sequential)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn advise(&self, advice: Advice) -> io::Result<()> {
        self.map.advise(advice, 0, self.map.len)
    }

    /// Advise the kernel about the expected access pattern for
    /// `[offset, offset + len)` of the window.
    ///
    /// The start is widened down to a page boundary, as `madvise`
    /// requires; the end is not widened past the window. On a mapping of
    /// explicit huge pages ([`MmapOptions::huge`]) the hint applies to
    /// every huge page the range touches. A zero-length range is a
    /// validated no-op.
    ///
    /// - **Unix**: `madvise` with the matching `MADV_*` constant.
    /// - **Windows**: `WillNeed` calls `PrefetchVirtualMemory`; the
    ///   other hints are accepted and do nothing.
    ///
    /// `DontNeed` is refused with `InvalidInput` on private mappings
    /// (a [`Mmap`] made read-only from a copy-on-write or anonymous
    /// [`MmapMut`]): on private memory it discards the pages, so the
    /// bytes behind live `&[u8]` borrows would change. On shared file
    /// mappings it only drops the page table entries and the bytes are
    /// read back unchanged.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if `offset > self.len()` or
    ///   `len > self.len() - offset` (checked before any syscall), or
    ///   for `DontNeed` on a private mapping.
    /// - The OS error from `madvise` / `PrefetchVirtualMemory`.
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// use mmap_lib::Advice;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(&[7u8; 8192])?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// map.advise_range(Advice::WillNeed, 100, 5000)?;
    /// assert!(map.advise_range(Advice::WillNeed, 8000, 500).is_err());
    /// # Ok(())
    /// # }
    /// ```
    pub fn advise_range(&self, advice: Advice, offset: usize, len: usize) -> io::Result<()> {
        self.map.advise(advice, offset, len)
    }

    /// Lock the pages of the window in RAM (`mlock` on Unix,
    /// `VirtualLock` on Windows), so they are not paged out. Usually
    /// needs privileges or a raised `RLIMIT_MEMLOCK` / working-set size.
    /// The pages are unlocked by [`unlock`](Self::unlock) or when the
    /// mapping is dropped. An empty mapping is a no-op.
    ///
    /// # Errors
    ///
    /// The OS error (for example `EPERM` / `ENOMEM` on Linux).
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(&[1u8; 4096])?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// if map.lock().is_ok() {
    ///     map.unlock()?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn lock(&self) -> io::Result<()> {
        self.map.lock(true)
    }

    /// Unlock pages locked by [`lock`](Self::lock) (`munlock` /
    /// `VirtualUnlock`). Unlocking pages that are not locked succeeds.
    ///
    /// # Errors
    ///
    /// The OS error.
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::Write;
    /// # fn main() -> std::io::Result<()> {
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(&[1u8; 16])?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::Mmap::map(&file)? };
    /// map.unlock()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn unlock(&self) -> io::Result<()> {
        self.map.lock(false)
    }
}

impl Deref for Mmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.map.as_slice()
    }
}

impl AsRef<[u8]> for Mmap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.map.as_slice()
    }
}

impl fmt::Debug for Mmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mmap")
            .field("ptr", &self.as_ptr())
            .field("len", &self.len())
            .finish()
    }
}

/// A writable memory mapping: shared with a file, private
/// copy-on-write, or anonymous.
///
/// Derefs to `[u8]` and `mut [u8]`. Created with
/// [`MmapMut::map_mut`], [`MmapMut::map_anon`],
/// [`MmapOptions::map_mut`], [`MmapOptions::map_copy`] or
/// [`MmapOptions::map_anon`].
///
/// `MmapMut` is `Send + Sync`. Mutable access requires `&mut self`,
/// so concurrent writers need external synchronisation (for example a
/// lock around the value).
///
/// # Example
///
/// ```
/// # fn main() -> std::io::Result<()> {
/// let file = tempfile::tempfile()?;
/// file.set_len(4)?;
/// // SAFETY: the temporary file is private to this example.
/// let mut map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
/// map.copy_from_slice(b"abcd");
/// map.flush()?;
/// # Ok(())
/// # }
/// ```
pub struct MmapMut {
    map: Mapping,
}

impl MmapMut {
    /// Map the whole file read-write, shared with the file. Equivalent
    /// to `MmapOptions::new().map_mut(file)`.
    ///
    /// # Safety
    ///
    /// See [`MmapOptions::map_mut`].
    ///
    /// # Errors
    ///
    /// See [`MmapOptions::map_mut`].
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(1)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
    /// map[0] = 0xAB;
    /// # Ok(())
    /// # }
    /// ```
    pub unsafe fn map_mut(file: &File) -> io::Result<Self> {
        // SAFETY: forwarded caller contract.
        unsafe { MmapOptions::new().map_mut(file) }
    }

    /// Create a private, zero-filled anonymous mapping of `len` bytes.
    /// Equivalent to `MmapOptions::new().len(len).map_anon()`. A
    /// length of zero returns an empty mapping without a syscall.
    ///
    /// # Errors
    ///
    /// See [`MmapOptions::map_anon`].
    ///
    /// # Example
    ///
    /// ```
    /// let mut anon = mmap_lib::MmapMut::map_anon(64)?;
    /// anon[63] = 1;
    /// assert_eq!(anon.len(), 64);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn map_anon(len: usize) -> io::Result<Self> {
        MmapOptions::new().len(len).map_anon()
    }

    /// Length of the window in bytes.
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapMut::map_anon(10)?;
    /// assert_eq!(anon.len(), 10);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len
    }

    /// Whether the window is empty (no OS mapping exists).
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapMut::map_anon(0)?;
    /// assert!(anon.is_empty());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.len == 0
    }

    /// Pointer to the first byte of the window. For an empty window
    /// this is a non-null, aligned address that must not be accessed.
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapMut::map_anon(8)?;
    /// assert!(!anon.as_ptr().is_null());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn as_ptr(&self) -> *const u8 {
        self.map.ptr.as_ptr().cast_const()
    }

    /// Mutable pointer to the first byte of the window. Takes
    /// `&mut self`, matching `<[u8]>::as_mut_ptr`, so the pointer is
    /// derived from exclusive access.
    ///
    /// # Example
    ///
    /// ```
    /// let mut anon = mmap_lib::MmapMut::map_anon(8)?;
    /// let p = anon.as_mut_ptr();
    /// // SAFETY: the window is 8 bytes long and exclusively borrowed.
    /// unsafe { p.write(5) };
    /// assert_eq!(anon[0], 5);
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.map.ptr.as_ptr()
    }

    /// Write all changes to the file and wait until the drive has them
    /// safely: [`FlushLevel::Durable`].
    ///
    /// Afterwards the data survives a power cut, on every system. File
    /// metadata such as the modification time may not.
    ///
    /// One exception: on macOS and the BSDs, a mapping that was made from a read-only
    /// [`Mmap`] with [`Mmap::make_mut`] does not know its file and only
    /// reaches [`FlushLevel::Written`]. Call [`file::sync`] after it.
    ///
    /// Copy-on-write and anonymous mappings have nothing to write back;
    /// for them this returns `Ok(())` without a syscall.
    ///
    /// # Errors
    ///
    /// The OS error if write-back fails.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(16)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
    /// map[0] = 1;
    /// map.flush()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush(&self) -> io::Result<()> {
        self.map.flush(0, self.map.len, FlushLevel::Durable)
    }

    /// Start writing all modified pages of the window back to the file
    /// without waiting for completion (`msync(MS_ASYNC)` on Unix,
    /// `FlushViewOfFile` on Windows). Not durable on return.
    ///
    /// On Linux `msync(MS_ASYNC)` does nothing: the kernel writes modified
    /// pages back on its own schedule either way. [`file::start_writeback`]
    /// does start it there.
    ///
    /// # Errors
    ///
    /// The OS error if the request fails.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(16)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
    /// map.flush_async()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush_async(&self) -> io::Result<()> {
        self.map.flush(0, self.map.len, FlushLevel::Start)
    }

    /// Durably write the modified pages that overlap
    /// `[offset, offset + len)` of the window. Same mechanism and
    /// guarantees as [`flush`](Self::flush); the range is widened to
    /// page boundaries, so neighbouring bytes on the same pages may be
    /// written as well. `len == 0` is a validated no-op.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if `offset > self.len()` or
    ///   `len > self.len() - offset`. This is checked before any pointer
    ///   arithmetic or syscall.
    /// - The OS error if write-back fails.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(10_000)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
    /// map[5000] = 9;
    /// map.flush_range(5000, 1)?;
    /// assert!(map.flush_range(9_999, 2).is_err());
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush_range(&self, offset: usize, len: usize) -> io::Result<()> {
        self.map.flush(offset, len, FlushLevel::Durable)
    }

    /// [`flush`](Self::flush) with a choice of how long to wait.
    ///
    /// # Errors
    ///
    /// The OS error. On macOS, `Written` reports success although the volume
    /// was full and nothing was written; `Durable` does not.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::{FlushLevel, MmapMut};
    ///
    /// let file = tempfile::tempfile()?;
    /// file.set_len(16)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let mut map = unsafe { MmapMut::map_mut(&file)? };
    /// map[0] = 1;
    /// map.flush_with(FlushLevel::Written)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn flush_with(&self, level: FlushLevel) -> io::Result<()> {
        self.map.flush(0, self.map.len, level)
    }

    /// [`flush_range`](Self::flush_range) with a choice of how long to wait.
    ///
    /// # Errors
    ///
    /// As for [`flush_range`](Self::flush_range) and
    /// [`flush_with`](Self::flush_with).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::{FlushLevel, MmapMut};
    ///
    /// let file = tempfile::tempfile()?;
    /// file.set_len(10_000)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { MmapMut::map_mut(&file)? };
    /// map.flush_range_with(5000, 1, FlushLevel::Start)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn flush_range_with(&self, offset: usize, len: usize, level: FlushLevel) -> io::Result<()> {
        self.map.flush(offset, len, level)
    }

    /// Asynchronous variant of [`flush_range`](Self::flush_range), with
    /// the semantics of [`flush_async`](Self::flush_async).
    ///
    /// # Errors
    ///
    /// Same as [`flush_range`](Self::flush_range).
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let file = tempfile::tempfile()?;
    /// file.set_len(64)?;
    /// // SAFETY: the temporary file is private to this example.
    /// let map = unsafe { mmap_lib::MmapMut::map_mut(&file)? };
    /// map.flush_async_range(8, 8)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush_async_range(&self, offset: usize, len: usize) -> io::Result<()> {
        self.map.flush(offset, len, FlushLevel::Start)
    }
}

impl MmapMut {
    /// Keep this memory out of child processes: after a `fork` the child does
    /// not have it, and touching it there is a crash.
    ///
    /// Two uses. Buffers that a device writes to directly (`O_DIRECT`,
    /// io_uring): a fork in the middle of such a read can send the data to
    /// the wrong process. And secrets that a child has no business with.
    ///
    /// Covers the whole mapping, for as long as it exists.
    ///
    /// # Errors
    ///
    /// - `Unsupported` where the system cannot do it. Linux, Android, macOS,
    ///   iOS and FreeBSD can. Windows has no `fork`, so there is nothing to
    ///   do and this succeeds.
    /// - The OS error.
    ///
    /// # Example
    ///
    /// ```
    /// let buffers = mmap_lib::MmapMut::map_anon(1 << 20)?;
    /// buffers.exclude_from_fork()?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn exclude_from_fork(&self) -> io::Result<()> {
        self.map.exclude(Exclude::Fork)
    }

    /// Keep this memory out of the core dump that the system writes when the
    /// process crashes. For keys, passwords and decrypted data, together with
    /// [`lock`](Self::lock), which keeps them out of the swap file.
    ///
    /// Covers the whole mapping, for as long as it exists. A debugger that
    /// reads the live process still sees it.
    ///
    /// # Errors
    ///
    /// - `Unsupported` where the system cannot do it for a part of the
    ///   memory: everywhere but on Linux, Android and FreeBSD.
    /// - The OS error.
    ///
    /// # Example
    ///
    /// ```
    /// use std::io::ErrorKind;
    ///
    /// let key = mmap_lib::MmapMut::map_anon(4096)?;
    /// match key.exclude_from_dumps() {
    ///     Ok(()) => {}
    ///     Err(e) if e.kind() == ErrorKind::Unsupported => {} // decide what to do
    ///     Err(e) => return Err(e),
    /// }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn exclude_from_dumps(&self) -> io::Result<()> {
        self.map.exclude(Exclude::Dumps)
    }

    /// Let Linux use huge pages (usually 2 MiB) for this memory where it can.
    /// Large buffers that are read all over then need fewer address lookups.
    ///
    /// Unlike [`MmapOptions::huge`] this needs no reserved pages and no
    /// rights, and it is only a hint: memory that gets no huge page works as
    /// before. Call it before the first write, because pages that are in use
    /// already stay small at first. Only whole, aligned blocks can become
    /// huge, so it does nothing for a mapping smaller than that.
    ///
    /// The cost: the first write into a block clears all of it, and the
    /// block takes its full size in memory.
    ///
    /// Meant for anonymous memory. Most file systems ignore it.
    ///
    /// # Errors
    ///
    /// - `Unsupported` where there is no such hint: everywhere but on Linux
    ///   and Android, and on kernels built without it.
    /// - The OS error.
    ///
    /// # Example
    ///
    /// ```
    /// let mut buffers = mmap_lib::MmapMut::map_anon(64 << 20)?;
    /// // Only a hint, so an error can be ignored.
    /// let _ = buffers.prefer_huge_pages();
    /// buffers[0] = 1;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn prefer_huge_pages(&self) -> io::Result<()> {
        self.map.prefer_huge_pages()
    }
}

impl MmapMut {
    /// Remove write access, consuming the mapping (`mprotect(PROT_READ)`
    /// on Unix, `VirtualProtect(PAGE_READONLY)` on Windows). The result
    /// can be made writable again with [`Mmap::make_mut`], which
    /// restores the original access (shared, copy-on-write, or
    /// anonymous).
    ///
    /// Pending writes of a shared file mapping are not flushed by this
    /// call; call [`flush`](Self::flush) first if they must be durable.
    /// An empty mapping is converted without a syscall.
    ///
    /// # Errors
    ///
    /// The OS error from `mprotect` / `VirtualProtect`. The mapping is
    /// released on error.
    ///
    /// # Example
    ///
    /// ```
    /// # fn main() -> std::io::Result<()> {
    /// let mut anon = mmap_lib::MmapMut::map_anon(16)?;
    /// anon[..3].copy_from_slice(b"abc");
    /// let ro = anon.make_read_only()?;
    /// assert_eq!(&ro[..3], b"abc");
    /// # Ok(())
    /// # }
    /// ```
    pub fn make_read_only(self) -> io::Result<Mmap> {
        let MmapMut { map } = self;
        map.protect(Protection::ReadOnly).map(|map| Mmap { map })
    }

    /// Advise the kernel about the expected access pattern for the
    /// whole mapping. See [`advise_range`](Self::advise_range).
    ///
    /// # Errors
    ///
    /// See [`advise_range`](Self::advise_range).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::Advice;
    /// let anon = mmap_lib::MmapMut::map_anon(8192)?;
    /// anon.advise(Advice::Random)?;
    /// // DontNeed would discard private pages; it is refused.
    /// assert!(anon.advise(Advice::DontNeed).is_err());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn advise(&self, advice: Advice) -> io::Result<()> {
        self.map.advise(advice, 0, self.map.len)
    }

    /// Advise the kernel about the expected access pattern for
    /// `[offset, offset + len)` of the window. Same validation and
    /// platform behavior as [`Mmap::advise_range`].
    ///
    /// `DontNeed` is refused with `InvalidInput` on copy-on-write
    /// ([`MmapOptions::map_copy`]) and anonymous mappings, where it
    /// would discard private writes and change bytes that `&self`
    /// borrows may be reading. It is allowed on shared file mappings
    /// ([`MmapOptions::map_mut`]), where dirty data stays in the page
    /// cache and the bytes do not change.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` for an out-of-range request (checked before any
    ///   syscall) or `DontNeed` on a private mapping.
    /// - The OS error from `madvise` / `PrefetchVirtualMemory`.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_lib::Advice;
    /// let anon = mmap_lib::MmapMut::map_anon(3 * 4096)?;
    /// anon.advise_range(Advice::WillNeed, 4097, 100)?;
    /// assert!(anon.advise_range(Advice::WillNeed, 3 * 4096, 1).is_err());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn advise_range(&self, advice: Advice, offset: usize, len: usize) -> io::Result<()> {
        self.map.advise(advice, offset, len)
    }

    /// Lock the pages of the window in RAM. Same behavior as
    /// [`Mmap::lock`].
    ///
    /// # Errors
    ///
    /// The OS error (for example `EPERM` / `ENOMEM` on Linux).
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapMut::map_anon(4096)?;
    /// if anon.lock().is_ok() {
    ///     anon.unlock()?;
    /// }
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn lock(&self) -> io::Result<()> {
        self.map.lock(true)
    }

    /// Unlock pages locked by [`lock`](Self::lock). Unlocking pages
    /// that are not locked succeeds.
    ///
    /// # Errors
    ///
    /// The OS error.
    ///
    /// # Example
    ///
    /// ```
    /// let anon = mmap_lib::MmapMut::map_anon(4096)?;
    /// anon.unlock()?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn unlock(&self) -> io::Result<()> {
        self.map.lock(false)
    }
}

impl Deref for MmapMut {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.map.as_slice()
    }
}

impl DerefMut for MmapMut {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.map.as_mut_slice()
    }
}

impl AsRef<[u8]> for MmapMut {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.map.as_slice()
    }
}

impl AsMut<[u8]> for MmapMut {
    #[inline]
    fn as_mut(&mut self) -> &mut [u8] {
        self.map.as_mut_slice()
    }
}

impl fmt::Debug for MmapMut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapMut")
            .field("ptr", &self.as_ptr())
            .field("len", &self.len())
            .finish()
    }
}

#[cfg(test)]
mod tests;
