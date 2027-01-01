/// Hint for when to touch (prewarm) memory pages during mapping creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TouchHint {
    /// Don't touch pages during creation (default).
    #[default]
    Never,
    /// Eagerly touch all pages during creation to prewarm page tables
    /// and improve first-access latency. Useful for benchmarking scenarios
    /// where you want consistent timing without page fault overhead.
    Eager,
    /// Same as `Never`: pages are faulted in by the OS on first
    /// access. No separate lazy prefetch is performed; the variant is
    /// kept for API compatibility.
    #[deprecated(
        since = "1.3.0",
        note = "identical to `TouchHint::Never`; use that. Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
    )]
    Lazy,
}

use std::{
    fs::{File, OpenOptions},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    sync::Arc,
};

use crate::raw::{RawMmap, RawMmapMut, RawMmapOptions};

use crate::flush::FlushPolicy;

use crate::map_lock::{MapLock, ReadGuard, WriteGuard};
use parking_lot::RwLock;

use crate::errors::{MmapIoError, Result};
use crate::registry::{Access, Acquired, Claim};
use crate::utils::slice_range;
use crate::views::{self, PlainReg, ViewRegistry};

// Error message constants
const ERR_ZERO_SIZE: &str = "Size must be greater than zero";
const ERR_ZERO_LENGTH_FILE: &str = "Cannot map zero-length file";
const ERR_COW_READ_ONLY: &str = "copy-on-write mapping is read-only; open it with open_cow_writable() or the builder's cow_writable(true) to write privately";

// Maximum safe mmap size: 128TB (reasonable limit for most systems)
// This prevents accidental exhaustion of address space or disk
// Note: This is intentionally very large to support legitimate use cases
// while still preventing obvious errors like u64::MAX
#[cfg(target_pointer_width = "64")]
const MAX_MMAP_SIZE: u64 = 128 * (1 << 40); // 128 TB on 64-bit systems

#[cfg(target_pointer_width = "32")]
const MAX_MMAP_SIZE: u64 = 2 * (1 << 30); // 2 GB on 32-bit systems (practical limit)

/// Access mode for a memory-mapped file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmapMode {
    /// Read-only mapping.
    ReadOnly,
    /// Read-write mapping.
    ReadWrite,
    /// Copy-on-write mode (`open_cow`, feature `cow`). The file only
    /// needs read permission and is never modified through the mapping.
    ///
    /// By default the mapping is read-only through the safe API, as in
    /// 1.0: the write methods (`update_region`, `as_slice_mut`,
    /// `chunks_mut`, segment writes, atomic views) return
    /// [`MmapIoError::InvalidMode`], `as_slice_bytes` works, and
    /// `flush` / `flush_range` are `Ok` no-ops.
    ///
    /// Since 1.1.0 the write methods can be turned on with
    /// `MemoryMappedFile::open_cow_writable` or the builder's
    /// `cow_writable(true)`. The file is then mapped privately
    /// (`MAP_PRIVATE` / `PAGE_WRITECOPY`): changes are visible through
    /// this mapping only and never reach the file, `pending_bytes`
    /// stays 0, and `as_slice_bytes` returns `InvalidMode`. `resize`
    /// returns `InvalidMode` either way.
    CopyOnWrite,
}

#[doc(hidden)]
pub struct Inner {
    // Fields are dropped in this order: mapping, claim, file.
    //
    // The mapping itself. We use an enum to hold either RO or RW mapping.
    // Unmapped before the claim is released: once it is, another thread
    // may truncate the file, which Windows refuses while a view exists.
    pub(crate) map: MapVariant,
    // Registration of this mapping in the process-wide registry (see
    // `crate::registry`). Released while the file is still open: the
    // registry keys on the file's identity (device and inode), and once
    // the last descriptor and mapping of an unlinked file are gone the OS
    // may give the same inode number to a new file, which a
    // still-registered claim would then block.
    pub(crate) claim: Claim,
    pub(crate) path: PathBuf,
    pub(crate) file: File,
    pub(crate) mode: MmapMode,
    // Cached mapping length for `len()`. Only written by `resize()`
    // while it holds the RW write lock; accessors that touch mapped
    // memory validate against the length of the mapping they hold a
    // guard on, never against this value.
    pub(crate) cached_len: AtomicU64,
    // Flush policy and accounting (RW only). The bytes written since the
    // last successful full flush are `Inner::pending_bytes`: those
    // counted in the mapping's lock (`MapLock::written`, for writes under
    // a write guard) plus those in `written_unlocked` (every other write
    // path), minus `flushed`. The first two only grow (and wrap), so a
    // writer that holds the lock counts without an atomic
    // read-modify-write. `writes_since_last_flush` counts
    // `update_region` calls under `FlushPolicy::EveryWrites` (and stays 0
    // under every other policy, which never reads it). Both only
    // drive the policy's automatic flushes; an explicit `flush()`
    // always flushes.
    pub(crate) flush_policy: FlushPolicy,
    pub(crate) written_unlocked: AtomicU64,
    // The value of the two sums above that the last full flush covers.
    // Changed only under `sync_lock`.
    pub(crate) flushed: AtomicU64,
    pub(crate) writes_since_last_flush: AtomicU64,
    // The first durable flush that failed and has not been cleared with
    // `clear_flush_error`. While set, every flush returns it instead of
    // flushing: after a failed write-back Linux marks the pages clean,
    // so a retry would return `Ok` for data that never reached the
    // disk. `flush_failed` mirrors `is_some()` so the flush path checks
    // one atomic, not the mutex.
    pub(crate) flush_error: std::sync::Mutex<Option<String>>,
    pub(crate) flush_failed: std::sync::atomic::AtomicBool,
    // Serializes durable flushes of this mapping, from the OS call to
    // recording its failure. Without it a flush that starts while
    // another one is failing can call the OS before the failure is
    // stored and get `Ok`: on Linux the kernel reports a failed
    // write-back to only one sync per open file. Lock order: taken
    // after the mapping's read guard (or with no mapping lock held),
    // never while holding the write guard, and its holder never waits
    // for the mapping lock.
    pub(crate) sync_lock: std::sync::Mutex<()>,
    // Time-based flusher background thread (used only when
    // FlushPolicy::EveryMillis is selected on the builder path). Held
    // here so the worker thread's lifetime is bound to the mapping;
    // Drop signals shutdown.
    pub(crate) flusher: RwLock<Option<crate::flush::TimeBasedFlusher>>,
    // Live views of a writable (RW / writable COW) mapping, so an atomic
    // view and a plain byte view of the same bytes can never coexist.
    // See `crate::views`. Unused for read-only mappings
    // (`MapVariant::Ro`), which have no atomics.
    pub(crate) views: ViewRegistry,
    // Huge pages preference (builder-set), effective on supported platforms
    #[cfg(feature = "hugepages")]
    pub(crate) huge_pages: bool,
    // Builder `sparse(true)`: `resize` growth does not reserve disk
    // blocks for the new range (see `crate::prealloc`).
    pub(crate) sparse: bool,
    // Number of live `MemoryMappedFile` handles (clones) of this state.
    // The `EveryMillis` worker holds only a `Weak`, upgraded while it
    // flushes, and is not counted. See `Drop for MemoryMappedFile`.
    pub(crate) handles: std::sync::atomic::AtomicUsize,
}

impl Inner {
    /// State of a mapping with the default options: no flush policy,
    /// no flusher, no huge pages, disk space reserved on growth.
    fn new(
        path: PathBuf,
        file: File,
        mode: MmapMode,
        len: u64,
        map: MapVariant,
        claim: Claim,
    ) -> Self {
        Inner {
            path,
            file,
            mode,
            cached_len: AtomicU64::new(len),
            map,
            flush_policy: FlushPolicy::Never,
            written_unlocked: AtomicU64::new(0),
            flushed: AtomicU64::new(0),
            writes_since_last_flush: AtomicU64::new(0),
            flush_error: std::sync::Mutex::new(None),
            flush_failed: std::sync::atomic::AtomicBool::new(false),
            sync_lock: std::sync::Mutex::new(()),
            flusher: RwLock::new(None),
            views: ViewRegistry::new(),
            #[cfg(feature = "hugepages")]
            huge_pages: false,
            sparse: false,
            handles: std::sync::atomic::AtomicUsize::new(1),
            claim,
        }
    }
}

/// Register a mapping of `file` in the process-wide registry. With
/// `checked`, refuse it (`InvalidMode`) if it conflicts with a mapping
/// of the same file that already exists in this process.
///
/// Also returns the file's length, read together with its identity (one
/// `fstat` on Unix), so the mapping code does not ask the OS again.
fn claim_file(file: &File, access: Access, checked: bool) -> Result<(Claim, u64)> {
    match Claim::acquire_with_len(file, access, checked)? {
        (Acquired::Claimed(claim), len) => Ok((claim, len)),
        (Acquired::Refused(conflict), _) => Err(MmapIoError::InvalidMode(conflict.message())),
    }
}

/// Claim a file this call has just created exclusively at `path`.
///
/// Other threads can open the file from the moment it exists, so the
/// claim can be refused, or another mapping can have filled the file and
/// gone again (the returned length is then not 0). Either way the file is
/// not this call's to remove any more. It is removed only if the claim
/// failed because the OS could not identify the file.
fn claim_created(file: File, path: &Path, checked: bool) -> Result<(File, Claim, u64)> {
    match claim_file(&file, Access::Write, checked) {
        Ok((claim, len)) => Ok((file, claim, len)),
        Err(e) => {
            // Closed before removing: Windows cannot delete an open file.
            drop(file);
            if !matches!(e, MmapIoError::InvalidMode(_)) {
                let _ = std::fs::remove_file(path);
            }
            Err(e)
        }
    }
}

/// Open the existing file at `path` read-write after an exclusive create
/// said that something is there. If there is no file after all, `path` is
/// a symlink to a missing one (or the file was removed a moment ago):
/// create it through the link, as a plain create does. `O_CREAT` is kept
/// for that case because Linux can refuse it on another user's existing
/// file (`fs.protected_regular`).
fn open_present(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    match opts.open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            opts.create(true).truncate(false).open(path)
        }
        opened => opened,
    }
}

/// `Io` with `ErrorKind::InvalidInput`: a file or argument the call
/// cannot work with (an empty file on a writable path, a missing size).
fn invalid_input(msg: &'static str) -> MmapIoError {
    MmapIoError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
}

/// Set `file` to `new_len` bytes and, unless `sparse`, reserve disk
/// blocks for the bytes past `old_len` (see `crate::prealloc`). On a
/// failure the file is put back to `old_len`.
fn extend_file(file: &File, old_len: u64, new_len: u64, sparse: bool) -> std::io::Result<()> {
    use crate::prealloc::{reserve, RESERVE_BEFORE_SET_LEN};

    if sparse || new_len <= old_len {
        return file.set_len(new_len);
    }
    let grow = new_len - old_len;
    let extended = if RESERVE_BEFORE_SET_LEN {
        reserve(file, old_len, grow).and_then(|_| file.set_len(new_len))
    } else {
        file.set_len(new_len)
            .and_then(|()| reserve(file, old_len, grow).map(|_| ()))
    };
    if extended.is_err() {
        let _ = file.set_len(old_len);
    }
    extended
}

/// A file opened for a new `ReadWrite` mapping, sized and registered,
/// that has not been mapped yet.
struct NewFile {
    // Before `file`, so it is released while the file is still open
    // (see `Inner::claim`).
    claim: Claim,
    file: File,
    /// Whether this call created the file and nobody else has used it
    /// since (rather than truncating an existing one), so a later failure
    /// can remove it again.
    created: bool,
}

impl NewFile {
    /// Create `path`, or truncate it if it exists, and size it to `size`
    /// bytes, reserving the disk space unless `sparse`.
    ///
    /// The file is created exclusively first, so a failure never
    /// removes a file this call did not create, or one that another
    /// mapping took over meanwhile. An existing file is
    /// registered before it is truncated: with `checked`, a file another
    /// `MemoryMappedFile` maps is refused and left untouched.
    fn create_truncated(path: &Path, size: u64, sparse: bool, checked: bool) -> Result<Self> {
        let new = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => {
                let (file, claim, len) = claim_created(file, path, checked)?;
                NewFile {
                    file,
                    claim,
                    created: len == 0,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let file = open_present(path)?;
                let (claim, _) = claim_file(&file, Access::Write, checked)?;
                NewFile {
                    file,
                    claim,
                    created: false,
                }
            }
            Err(e) => return Err(e.into()),
        };
        // A file this call created is empty already; an existing one is
        // truncated first so the new length reads as zeros.
        let truncated = if new.created {
            Ok(())
        } else {
            new.file.set_len(0)
        };
        let sized = truncated.and_then(|()| extend_file(&new.file, 0, size, sparse));
        match sized {
            Ok(()) => Ok(new),
            Err(e) => Err(new.undo(path, e.into())),
        }
    }

    /// Undo a failed create: remove the file if this call created it,
    /// otherwise leave it truncated to zero (it was truncated already).
    /// Returns `err`.
    fn undo(self, path: &Path, err: MmapIoError) -> MmapIoError {
        let NewFile {
            file,
            claim,
            created,
        } = self;
        // Released while the file is still open (see `Inner::claim`).
        drop(claim);
        if created {
            // Closed before removing: Windows cannot delete an open file.
            drop(file);
            let _ = std::fs::remove_file(path);
        } else {
            let _ = file.set_len(0);
            drop(file);
        }
        err
    }
}

/// The body of `MemoryMappedFile::flush_rw`, on the shared state, so
/// the `EveryMillis` worker can flush without holding a
/// `MemoryMappedFile` handle (see `Drop for MemoryMappedFile`).
///
/// Where the flush needs the read guard, it waits for it until
/// `cancelled` returns `true`; it then returns `Ok(false)` and has
/// changed nothing (the bytes stay pending).
fn flush_rw_inner(
    inner: &Inner,
    lock: &MapLock<RawMmapMut>,
    cancelled: impl Fn() -> bool,
) -> Result<bool> {
    // Lock order: the mapping's read guard first (where the OS call
    // needs the view), then `sync_lock`, as in `flush_range`. Waiting
    // for the read guard while holding `sync_lock` deadlocks: a
    // `flush_range` holding a read guard waits for `sync_lock`, a
    // writer waits for that reader, and a read from a thread that holds
    // no read guard waits behind the waiting writer.
    #[cfg(not(target_os = "linux"))]
    let Some(guard) = lock.read_unless(cancelled) else {
        return Ok(false);
    };
    #[cfg(target_os = "linux")]
    let _ = (lock, cancelled);
    let _serial = inner
        .sync_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(e) = inner.stored_flush_error() {
        return Err(e);
    }
    // Take the counters before flushing: anything recorded after this
    // point (e.g. an atomic view dropped during the flush, or a write
    // that lands while the lock is released below) stays pending for
    // the next flush.
    let written = inner.written_total();
    let flushed_before = inner.flushed.swap(written, Ordering::AcqRel);
    let writes = inner.writes_since_last_flush.swap(0, Ordering::AcqRel);
    #[cfg(test)]
    if let Some(e) = race_probe::injected_flush_error(std::ptr::from_ref(inner) as usize) {
        inner.flushed.store(flushed_before, Ordering::Release);
        inner
            .writes_since_last_flush
            .fetch_add(writes, Ordering::AcqRel);
        return Err(inner.record_flush_error(e.to_string()));
    }
    #[cfg(target_os = "linux")]
    let result = inner.file.sync_data();
    // `FlushFileBuffers` waits for the device; writers need not wait
    // with it, so the read guard is released before it.
    #[cfg(windows)]
    let result = {
        let started = guard.flush_async();
        drop(guard);
        started.and_then(|()| inner.file.sync_data())
    };
    // On macOS `msync` leaves the data in the drive's cache and hides a
    // full volume; the BSDs promise no more. syncing the file, which needs no guard, does neither.
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    let result = {
        let written = guard.flush_with(mmap_lib::FlushLevel::Written);
        drop(guard);
        written.and_then(|()| mmap_lib::file::sync(&inner.file))
    };
    #[cfg(target_os = "android")]
    let result = guard.flush();
    if let Err(e) = result {
        inner.flushed.store(flushed_before, Ordering::Release);
        inner
            .writes_since_last_flush
            .fetch_add(writes, Ordering::AcqRel);
        return Err(inner.record_flush_error(e.to_string()));
    }
    Ok(true)
}

impl Inner {
    /// Bytes ever counted as written to the mapping; wraps. 0 for
    /// mappings that are never flushed.
    #[inline]
    fn written_total(&self) -> u64 {
        match &self.map {
            MapVariant::Rw(lock) => lock
                .written()
                .wrapping_add(self.written_unlocked.load(Ordering::Acquire)),
            MapVariant::Ro(_) | MapVariant::Cow(_) => 0,
        }
    }

    /// Bytes counted as written that no successful full flush covers.
    #[inline]
    fn pending_bytes(&self) -> u64 {
        // `flushed` first: the total read after it is at least the total
        // it was set to, so the difference never goes below 0.
        let flushed = self.flushed.load(Ordering::Acquire);
        self.written_total().wrapping_sub(flushed)
    }

    /// The stored failure of an earlier flush, as the error every flush
    /// returns until it is cleared.
    fn stored_flush_error(&self) -> Option<MmapIoError> {
        if !self.flush_failed.load(Ordering::Acquire) {
            return None;
        }
        let slot = self
            .flush_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.as_ref().map(|first| {
            MmapIoError::FlushFailed(format!(
                "an earlier flush failed ({first}); data written before it may not be on disk. \
                 Rewrite it, then call clear_flush_error()"
            ))
        })
    }

    /// Store the failure of a durable flush (the first one wins) and
    /// return it as the flush's error.
    fn record_flush_error(&self, message: String) -> MmapIoError {
        let mut slot = self
            .flush_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(message.clone());
        }
        self.flush_failed.store(true, Ordering::Release);
        MmapIoError::FlushFailed(message)
    }
}

/// Map `file` (opened for reading, `len` bytes long) read-only.
fn map_ro_inner(path: PathBuf, file: File, len: u64, claim: Claim) -> Result<Inner> {
    // SAFETY: `RawMmap::map` requires that nobody modifies or truncates
    // the file while the mapping lives. Within this process the
    // caller's registry claim (`Access::Read`) rules out every
    // `MemoryMappedFile` that could write the file: a checked read claim
    // is refused while a read-write mapping exists, and a read-write
    // mapping is refused while this one exists. An unchecked claim
    // (`allow_aliasing`) moves that duty to the caller, who promised it
    // in an `unsafe` call. Other processes and `std::fs` writes are not
    // excluded; the caller must rule them out (documented on the type and
    // in `docs/SAFETY.md`). The mapping is never written through. `len`
    // was read with the claim; nothing this crate controls can have
    // shortened the file since, and outside truncation is excluded by the
    // same contract, so it is no larger than the file's current length,
    // as `assume_file_len` requires.
    // Contract: `crate::raw::RawMmapOptions::map` (see `docs/SAFETY.md`, raw mapping layer).
    let mmap = unsafe { RawMmapOptions::new().assume_file_len(len).map(&file)? };
    Ok(Inner::new(
        path,
        file,
        MmapMode::ReadOnly,
        len,
        MapVariant::Ro(mmap),
        claim,
    ))
}

/// Map an existing, non-empty `file` (opened read-write, `len` bytes
/// long) read-write.
fn map_rw_inner(path: PathBuf, file: File, len: u64, claim: Claim) -> Result<Inner> {
    if len == 0 {
        return Err(invalid_input(ERR_ZERO_LENGTH_FILE));
    }
    let map_len = usize::try_from(len).map_err(|_| {
        MmapIoError::ResizeFailed(format!("File length {len} does not fit in usize"))
    })?;
    // The mapping call's contract is discharged in `map_file_rw`, with
    // the caller's write claim; see `create_rw`.
    let mmap = map_file_rw(&file, map_len, len, false)?;
    Ok(Inner::new(
        path,
        file,
        MmapMode::ReadWrite,
        len,
        MapVariant::Rw(MapLock::new(mmap)),
        claim,
    ))
}

pub(crate) enum MapVariant {
    /// Read-only mapping: `ReadOnly`, and `CopyOnWrite` without the
    /// writable opt-in (the same read-only mapping 1.0 used for it).
    /// Never written or remapped, so readers need no lock.
    Ro(RawMmap),
    Rw(MapLock<RawMmapMut>),
    /// Writable copy-on-write mapping (opt-in, `map_copy`). Writes go
    /// to private pages and never reach the file. Locked exactly like
    /// `Rw`: writers take the write lock, readers a read guard. Built
    /// only with the `cow` feature.
    #[cfg_attr(not(feature = "cow"), allow(dead_code))]
    Cow(MapLock<RawMmapMut>),
}

impl MapVariant {
    /// The lock of a writable mapping (`Rw` or writable `Cow`); `None`
    /// for `Ro`.
    #[inline]
    pub(crate) fn locked(&self) -> Option<&MapLock<RawMmapMut>> {
        match self {
            MapVariant::Ro(_) => None,
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => Some(lock),
        }
    }
}

/// Memory-mapped file with safe, zero-copy region access.
///
/// This is the core type for memory-mapped file operations. It provides:
/// - Safe concurrent access through interior mutability
/// - Zero-copy reads and writes
/// - Automatic bounds checking
/// - Cross-platform compatibility
///
/// # What the caller must guarantee
///
/// The zero-copy accessors hand out `&[u8]` (and `&mut [u8]`) that
/// point straight into the file's pages. Rust requires those bytes not
/// to change while such a borrow is alive. The crate enforces that for
/// everything it controls in this process:
///
/// - clones of one handle share one lock, so a write waits for every
///   borrow of the same mapping;
/// - since 1.2.0 every mapping is recorded in a process-wide registry
///   keyed by the file's identity (device and inode on Unix, volume and
///   file id on Windows, so another path to the same file counts). A
///   `ReadWrite` mapping is refused while any other mapping of the file
///   exists, a `ReadOnly` or `CopyOnWrite` mapping is refused while a
///   `ReadWrite` one exists, `create_rw` refuses to truncate a mapped
///   file, and a shrinking `resize` is refused while another mapping
///   exists. The refusals are [`MmapIoError::InvalidMode`] (and
///   `ResizeFailed` for the shrink). This covers the free functions
///   ([`write_mmap`](crate::write_mmap), [`create_mmap`](crate::create_mmap)),
///   which open their own mapping.
///
/// What it cannot see, the caller must rule out for as long as any
/// borrow of the mapping is alive: **no other writer may modify the
/// file or truncate it** while it is mapped. That means `std::fs` writes
/// and `set_len` on the same file in this process, and any other
/// process. A changed byte behind a live `&[u8]` is undefined
/// behaviour; a truncation raises `SIGBUS` on Unix when the borrow is
/// read. Use OS file locks or a protocol between the processes. For
/// files other processes may write, prefer the copying reads
/// ([`read_into`](Self::read_into), the [`reader`](Self::reader)'s
/// `Read` impl): they hold no borrow into the mapping once they return,
/// so a concurrent change can only give a torn copy (a truncation can
/// still fault the copy itself).
///
/// To map a file twice in one process anyway, and take on the contract
/// above for both mappings, use the builder's `unsafe`
/// [`allow_aliasing`](MemoryMappedFileBuilder::allow_aliasing). Prefer
/// cloning one handle.
///
/// # Examples
///
/// ```no_run
/// use mmap_io::{MemoryMappedFile, MmapMode};
///
/// // Create a new 1KB file
/// let mmap = MemoryMappedFile::create_rw("data.bin", 1024)?;
///
/// // Write some data
/// mmap.update_region(0, b"Hello, world!")?;
/// mmap.flush()?;
///
/// // Open existing file read-only
/// let ro_mmap = MemoryMappedFile::open_ro("data.bin")?;
/// let data = ro_mmap.as_slice(0, 13)?;
/// assert_eq!(data, b"Hello, world!");
/// # Ok::<(), mmap_io::MmapIoError>(())
/// ```
///
/// Cloning this struct is cheap; it clones an Arc to the inner state.
/// For read-write mappings, interior mutability is protected with a
/// reader-writer lock.
pub struct MemoryMappedFile {
    pub(crate) inner: Arc<Inner>,
}

impl Clone for MemoryMappedFile {
    fn clone(&self) -> MemoryMappedFile {
        self.inner.handles.fetch_add(1, Ordering::Relaxed);
        MemoryMappedFile {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for MemoryMappedFile {
    /// When the last handle goes, stop and join the `EveryMillis`
    /// worker first. The worker upgrades its `Weak` while it flushes;
    /// joining it here means the mapping, its file and its registry
    /// claim are released by the time this `drop` returns, so the file
    /// can be opened again (or `unmap` can succeed) right away.
    fn drop(&mut self) {
        // Only EveryMillis mappings have a worker to stop.
        if !matches!(self.inner.flush_policy, FlushPolicy::EveryMillis(_)) {
            self.inner.handles.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        // The decrement and the take are one step under the flusher
        // lock, so `unmap` (which puts a handle back under the same
        // lock) either sees the worker gone and restarts it, or puts its
        // handle back first, and this drop is then not the last.
        let flusher = {
            let mut slot = self.inner.flusher.write();
            // AcqRel: the last handle sees every other handle's release.
            if self.inner.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
                #[cfg(test)]
                race_probe::in_last_drop(Arc::as_ptr(&self.inner) as usize);
                slot.take()
            } else {
                None
            }
        };
        // Joined outside the lock; the worker never takes it.
        drop(flusher);
    }
}

/// Positioned read of the whole buffer.
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_: &File, _: &mut [u8], _: u64) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

impl MemoryMappedFile {
    /// Wrap a freshly built `Inner`.
    fn from_inner(inner: Inner) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }
}

impl std::fmt::Debug for MemoryMappedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut ds = f.debug_struct("MemoryMappedFile");
        ds.field("path", &self.inner.path)
            .field("mode", &self.inner.mode)
            .field("len", &self.len());
        #[cfg(feature = "hugepages")]
        {
            ds.field("huge_pages", &self.inner.huge_pages);
        }
        ds.finish()
    }
}

impl MemoryMappedFile {
    /// Builder for constructing a MemoryMappedFile with custom options.
    ///
    /// Example:
    /// ```
    /// # use mmap_io::{MemoryMappedFile, MmapMode};
    /// # use mmap_io::flush::FlushPolicy;
    /// // let mmap = MemoryMappedFile::builder("file.bin")
    /// //     .mode(MmapMode::ReadWrite)
    /// //     .size(1_000_000)
    /// //     .flush_policy(FlushPolicy::EveryBytes(1_000_000))
    /// //     .create().unwrap();
    /// ```
    pub fn builder<P: AsRef<Path>>(path: P) -> MemoryMappedFileBuilder {
        MemoryMappedFileBuilder {
            path: path.as_ref().to_path_buf(),
            size: None,
            mode: None,
            flush_policy: FlushPolicy::default(),
            touch_hint: TouchHint::default(),
            #[cfg(feature = "hugepages")]
            huge_pages: false,
            #[cfg(feature = "cow")]
            cow_writable: false,
            sparse: false,
            allow_aliasing: false,
        }
    }

    /// Create a new file (truncating if exists) and memory-map it in read-write mode with the given size.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(1) for mapping creation
    /// - **Memory Usage**: Virtual address space of `size` bytes (physical memory allocated on demand)
    /// - **I/O Operations**: One file creation, one truncate, one disk
    ///   reservation (see below), one mmap syscall
    ///
    /// # Disk space
    ///
    /// Since 1.2.0 the disk blocks for the whole `size` are reserved up
    /// front (`fallocate` on Linux and Android, `F_PREALLOCATE` on
    /// macOS), so a full disk fails this call with an
    /// [`MmapIoError::Io`] (`ENOSPC`) instead of killing the process
    /// with `SIGBUS` on a later write through the mapping. On Windows
    /// NTFS allocates the whole length when the file is extended, so
    /// the same holds there; the file is not sparse on Windows. On a
    /// file system that cannot reserve space (no `fallocate` support)
    /// and on other platforms the file stays sparse, and a write into a
    /// page that has no disk block yet can still raise `SIGBUS` when the
    /// disk is full. To keep a large file sparse on purpose, use the
    /// builder's [`sparse(true)`](MemoryMappedFileBuilder::sparse).
    ///
    /// # Other mappings of the file
    ///
    /// Fails with [`MmapIoError::InvalidMode`], and leaves the file
    /// untouched, if another `MemoryMappedFile` in this process maps the
    /// same file (by identity, whatever path it was opened with): the
    /// truncation would pull the bytes out from under that mapping's
    /// borrows. See [`MemoryMappedFileBuilder::allow_aliasing`] and
    /// `docs/SAFETY.md`.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::ResizeFailed` if size is zero or exceeds the maximum safe limit.
    /// Returns `MmapIoError::InvalidMode` if another `MemoryMappedFile`
    /// in this process maps the file (since 1.2.0).
    /// Returns `MmapIoError::Io` if file creation, the disk reservation,
    /// or mapping fails.
    pub fn create_rw<P: AsRef<Path>>(path: P, size: u64) -> Result<Self> {
        validated_create_size(Some(size))?;
        let path_ref = path.as_ref();
        let new = NewFile::create_truncated(path_ref, size, false, true)?;
        let map_len = match usize::try_from(size) {
            Ok(n) => n,
            Err(_) => {
                return Err(new.undo(
                    path_ref,
                    MmapIoError::ResizeFailed(format!("Size {size} does not fit in usize")),
                ))
            }
        };
        // SAFETY (of the mapping call in `map_file_rw`): the raw
        // contract requires that, while the mapping lives, nobody
        // modifies or truncates the mapped bytes except through this
        // mapping. Within this process the registry claim taken above is
        // a checked, exclusive write claim: no other `MemoryMappedFile`
        // maps this file while this one lives, and every access to this
        // mapping is mediated by its `RwLock`. Other processes, and
        // `std::fs` writes or `set_len` on the same file in this process,
        // are not excluded; the caller must rule them out (documented in
        // `docs/SAFETY.md` and on the type). `create_rw` ignores huge
        // pages; use the builder for that.
        let mmap = match map_file_rw(&new.file, map_len, size, false) {
            Ok(mmap) => mmap,
            Err(e) => return Err(new.undo(path_ref, e)),
        };
        let NewFile { file, claim, .. } = new;
        Ok(Self::from_inner(Inner::new(
            path_ref.to_path_buf(),
            file,
            MmapMode::ReadWrite,
            size,
            MapVariant::Rw(MapLock::new(mmap)),
            claim,
        )))
    }

    /// Open an existing file and memory-map it read-only.
    ///
    /// Since 1.2.0 this fails with [`MmapIoError::InvalidMode`] if a
    /// `ReadWrite` `MemoryMappedFile` of the same file exists in this
    /// process, because that handle could change the bytes behind this
    /// mapping's borrows. Several read-only and copy-on-write mappings of
    /// one file can coexist. See [`MemoryMappedFileBuilder::allow_aliasing`].
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::InvalidMode` if a `ReadWrite` mapping of the
    /// file exists in this process (since 1.2.0).
    /// Returns `MmapIoError::Io` if file opening or mapping fails.
    pub fn open_ro<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let file = OpenOptions::new().read(true).open(path_ref)?;
        let (claim, len) = claim_file(&file, Access::Read, true)?;
        Ok(Self::from_inner(map_ro_inner(
            path_ref.to_path_buf(),
            file,
            len,
            claim,
        )?))
    }

    /// Open an existing file and memory-map it read-write.
    ///
    /// Since 1.2.0 this fails with [`MmapIoError::InvalidMode`] if any
    /// other `MemoryMappedFile` of the same file exists in this process:
    /// a read-write mapping needs exclusive access, or the bytes behind
    /// another mapping's borrows could change. Clone the existing handle
    /// instead (clones share one lock), or see
    /// [`MemoryMappedFileBuilder::allow_aliasing`].
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::Io` with `ErrorKind::InvalidInput` if the
    /// file is zero-length (`ResizeFailed` before 1.2.0).
    /// Returns `MmapIoError::InvalidMode` if another mapping of the file
    /// exists in this process (since 1.2.0).
    /// Returns `MmapIoError::Io` if file opening or mapping fails.
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let file = OpenOptions::new().read(true).write(true).open(path_ref)?;
        let (claim, len) = claim_file(&file, Access::Write, true)?;
        Ok(Self::from_inner(map_rw_inner(
            path_ref.to_path_buf(),
            file,
            len,
            claim,
        )?))
    }

    /// Return current mapping mode.
    #[inline]
    #[must_use]
    pub fn mode(&self) -> MmapMode {
        self.inner.mode
    }

    /// Total length of the mapped file in bytes (cached).
    #[inline]
    #[must_use]
    pub fn len(&self) -> u64 {
        self.inner.cached_len.load(Ordering::Acquire)
    }

    /// Whether the mapped file is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Get a zero-copy read-only slice for the given `[offset, offset + len)`.
    ///
    /// Works on all three mapping modes. The returned [`MappedSlice`]
    /// implements `Deref<Target = [u8]>`, so callers use it directly
    /// (indexing, iteration, passing as `&[u8]` via `&*slice` or
    /// `slice.as_ref()`).
    ///
    /// For RW and writable COW mappings the slice holds an internal read guard
    /// for its lifetime. Other readers are not blocked, but every
    /// operation that needs the write lock is: `resize()`,
    /// `update_region()`, `as_slice_mut()`, and `chunks_mut()` wait
    /// until the slice is dropped, whatever region they touch. Calling
    /// one of those on the thread that holds the slice deadlocks; drop
    /// the slice first, or use the non-blocking
    /// [`try_update_region`](Self::try_update_region) /
    /// [`try_as_slice_mut`](Self::try_as_slice_mut), which return
    /// "would block" instead of waiting. Taking more read views on the
    /// same thread is fine.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(1) - direct pointer access
    /// - **Memory Usage**: No additional allocation (zero-copy)
    /// - **Cache Behavior**: May trigger page faults on first access
    ///
    /// A zero-length request returns an empty slice at any offset
    /// without taking the lock.
    ///
    /// # Atomic views
    ///
    /// On `ReadWrite` and writable `CopyOnWrite` mappings a `MappedSlice` and an
    /// atomic view of the same bytes cannot be alive at the same time:
    /// an atomic store would race with the slice's plain reads. A
    /// request that overlaps a live atomic view returns
    /// [`MmapIoError::InvalidMode`]; read those bytes through the
    /// atomic view, or copy them with [`read_into`](Self::read_into),
    /// which reads them atomically. Ranges next to an atomic view are
    /// unaffected.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::OutOfBounds`] if `offset + len` exceeds
    /// the file's current length.
    /// Returns [`MmapIoError::InvalidMode`] if the range overlaps a
    /// live atomic view (since 1.1.0).
    #[inline]
    pub fn as_slice(&self, offset: u64, len: u64) -> Result<MappedSlice<'_>> {
        if len == 0 {
            return Ok(MappedSlice::owned(&[]));
        }
        match &self.inner.map {
            // A read-only mapping is a bounds check and a pointer. Kept
            // inline so the caller's optimizer sees exactly that.
            MapVariant::Ro(m) => {
                let (start, end) = slice_range(offset, len, m.len() as u64)?;
                Ok(MappedSlice::owned(&m[start..end]))
            }
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => self.as_slice_locked(lock, offset, len),
        }
    }

    /// [`as_slice`](Self::as_slice) on a writable mapping: take the read
    /// guard, validate against the mapping it protects, register the
    /// view. Out of line: the lock dominates its cost, and keeping it
    /// out of callers keeps the read-only path above small.
    fn as_slice_locked<'a>(
        &'a self,
        lock: &'a MapLock<RawMmapMut>,
        offset: u64,
        len: u64,
    ) -> Result<MappedSlice<'a>> {
        // The range goes into the guard's slot before it is checked: the
        // length is only known under the guard. A range past the end
        // names no byte an atomic view could hold.
        let word = views::view_word(offset, len);
        let guard = lock.read_with(word);
        self.guarded_view(guard, word, offset, len)
    }

    /// The view of `[offset, offset + len)` under `guard`, taken with
    /// `word` for that range.
    #[inline]
    fn guarded_view<'a>(
        &'a self,
        guard: ReadGuard<'a, RawMmapMut>,
        word: usize,
        offset: u64,
        len: u64,
    ) -> Result<MappedSlice<'a>> {
        let (start, end) = slice_range(offset, len, RawMmapMut::len(&guard) as u64)?;
        let reg = self.inner.views.register_view(&guard, word, start, end)?;
        Ok(MappedSlice::guarded(guard, reg, start..end))
    }

    /// Migration shim that mirrors the 0.9.6 `as_slice` signature:
    /// returns `Result<&[u8]>` directly for `ReadOnly` and (read-only,
    /// the default) `CopyOnWrite` mappings, and
    /// `MmapIoError::InvalidMode` for `ReadWrite` mappings and for
    /// copy-on-write mappings opened writable (see
    /// [`is_cow_writable`](Self::is_cow_writable)). A plain `&[u8]`
    /// tied to `&self` cannot keep writers out, so it is only handed
    /// out for memory nothing can write.
    ///
    /// **Prefer [`as_slice`](Self::as_slice)** for new code; that
    /// method returns a [`MappedSlice<'_>`] which works uniformly
    /// across all three mapping modes (RO, COW, AND RW).
    ///
    /// This shim exists because 0.9.7 changed `as_slice`'s return
    /// type from `Result<&[u8]>` to `Result<MappedSlice<'_>>`. That
    /// was a breaking change Cargo's resolver did not flag (the
    /// 0.9.6 → 0.9.7 bump is treated as a minor version per
    /// pre-1.0 semver rules), so downstream code that bound the
    /// return type as `let s: &[u8] = ...` failed to compile.
    /// Callers in that position can switch one method name:
    /// `as_slice(off, len)` → `as_slice_bytes(off, len)` and their
    /// 0.9.6-shaped code compiles unchanged.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if `offset + len` exceeds
    /// the file's current length.
    /// Returns `MmapIoError::InvalidMode` on `ReadWrite` and writable
    /// `CopyOnWrite` mappings (use `as_slice` or `read_into` there).
    #[inline]
    pub fn as_slice_bytes(&self, offset: u64, len: u64) -> Result<&[u8]> {
        match &self.inner.map {
            MapVariant::Ro(_) if len == 0 => Ok(&[]),
            MapVariant::Ro(m) => {
                let (start, end) = slice_range(offset, len, m.len() as u64)?;
                Ok(&m[start..end])
            }
            MapVariant::Rw(_) | MapVariant::Cow(_) => Err(MmapIoError::InvalidMode(
                "use as_slice() for writable mappings; as_slice_bytes is the 0.9.6 compat shim and supports read-only mappings only",
            )),
        }
    }

    /// Construct a `bytes::Bytes` containing the requested
    /// `[offset, offset + len)` slice of the mapping. Works on every
    /// mapping mode. The returned `Bytes` is independent of the
    /// mapping lifetime: one heap allocation + memcpy at the
    /// boundary, then the buffer can travel freely through the
    /// hyper / tower / tonic / axum / reqwest ecosystem.
    ///
    /// Available with `feature = "bytes"`.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if the range exceeds the
    /// file's current length.
    #[cfg(feature = "bytes")]
    pub fn read_bytes(&self, offset: u64, len: u64) -> Result<bytes::Bytes> {
        if len == 0 {
            return Ok(bytes::Bytes::new());
        }
        // Validate before allocating, then copy under the same guard
        // (bytes under live atomic views are read atomically).
        let map = self.map_read();
        let (start, end) = slice_range(offset, len, map.len() as u64)?;
        let mut buf = vec![0u8; end - start];
        map.copy_to(&self.inner.views, start, &mut buf);
        Ok(bytes::Bytes::from(buf))
    }

    /// Construct an `io::Read` + `io::Seek` cursor over the
    /// mapping. Useful for plugging the mapping into any parser /
    /// decoder that takes a generic `R: Read`: `serde_json::from_reader`,
    /// `flate2::read::GzDecoder`, `tar::Archive::new`,
    /// `image::ImageReader::new`, etc. The cursor borrows the
    /// mapping; multiple cursors can coexist and read concurrently.
    ///
    /// The cursor delegates each `read` call to `read_into`, which
    /// is bounds-checked. EOF is signalled the standard way (a
    /// zero-length `read` return). Since 1.1.0 it also implements
    /// `std::io::BufRead` (zero-copy on read-only mappings); see
    /// [`MmapReader`].
    #[must_use]
    pub fn reader(&self) -> MmapReader<'_> {
        MmapReader {
            mmap: self,
            pos: 0,
            buf: [0; READER_BUF_LEN],
            buf_start: 0,
            buf_len: 0,
        }
    }

    /// Get a zero-copy mutable slice for the given [offset, offset+len).
    /// Available on `ReadWrite` mappings and (private writes, since
    /// 1.1.0) on copy-on-write mappings opened writable (see
    /// [`is_cow_writable`](Self::is_cow_writable)).
    ///
    /// The returned guard holds the mapping's write lock for its
    /// lifetime: every other reader and writer (on any region) waits
    /// until it is dropped. Calling this while the same thread holds a
    /// [`MappedSlice`], an iterator item, or an atomic view of this
    /// mapping deadlocks; [`try_as_slice_mut`](Self::try_as_slice_mut)
    /// returns `Ok(None)` instead.
    ///
    /// A zero-length request returns an empty slice at any offset (it
    /// still takes the write lock).
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::InvalidMode` on a `ReadOnly` or read-only
    /// `CopyOnWrite` mapping.
    /// Returns `MmapIoError::OutOfBounds` if range exceeds file bounds.
    pub fn as_slice_mut(&self, offset: u64, len: u64) -> Result<MappedSliceMut<'_>> {
        let lock = self.write_lock("mutable access on read-only mapping")?;
        let guard = lock.write();
        let (start, end) = if len == 0 {
            (0, 0)
        } else {
            slice_range(offset, len, guard.len() as u64)?
        };
        Ok(MappedSliceMut {
            guard,
            range: start..end,
            counted: self.tracks_writes(),
        })
    }

    /// Copy the provided bytes into the mapped file at the given offset.
    /// Bounds-checked, zero-copy write. Empty `data` is accepted at any
    /// offset (and in any mode) and does nothing.
    ///
    /// Takes the mapping's write lock for the duration of the copy, so
    /// it waits for every live [`MappedSlice`], iterator item, and
    /// atomic view to be dropped, whatever region they cover. Calling
    /// it on a thread that holds one of those deadlocks;
    /// [`try_update_region`](Self::try_update_region) returns
    /// `Ok(false)` instead.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(n) where n is data.len()
    /// - **Memory Usage**: No additional allocation
    /// - **I/O Operations**: May trigger flush based on flush policy
    ///
    /// On a writable `CopyOnWrite` mapping (opt-in since 1.1.0, see
    /// [`is_cow_writable`](Self::is_cow_writable)) the bytes go to
    /// private pages: visible through this mapping, never written to
    /// the file, and not counted in
    /// [`pending_bytes`](Self::pending_bytes).
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::InvalidMode` on a `ReadOnly` or read-only
    /// `CopyOnWrite` mapping.
    /// Returns `MmapIoError::OutOfBounds` if range exceeds file bounds.
    #[inline]
    pub fn update_region(&self, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.update_region_within(offset, data, data.len() as u64)
    }

    /// Write `data` at `offset` after checking, under the write lock,
    /// that the whole span `[offset, offset + span)` (with
    /// `span >= data.len()`) fits the current mapping. Used by
    /// `SegmentMut::write`, whose segment must still fit as a whole.
    // `always`: as a call, this costs a small write about a third more
    // than the lock does, mostly because `copy_from_slice` then no longer
    // knows the length and calls `memcpy`. What is rare is out of line.
    #[inline(always)]
    pub(crate) fn update_region_within(&self, offset: u64, data: &[u8], span: u64) -> Result<()> {
        let lock = self.write_lock("Update region requires ReadWrite or CopyOnWrite mode.")?;
        let len = data.len() as u64;
        {
            let mut guard = lock.write();
            let (start, _) = slice_range(offset, span.max(len), guard.len() as u64)?;
            guard[start..start + data.len()].copy_from_slice(data);
            if self.tracks_writes() {
                guard.add_written(len);
            }
        }
        // Apply flush policy after releasing the write lock; flushing
        // only needs a read guard.
        self.apply_flush_policy()
    }

    /// Non-blocking [`as_slice`](Self::as_slice): returns `Ok(None)`
    /// instead of waiting when the mapping's lock is held for writing
    /// (a live [`MappedSliceMut`], a running `update_region`,
    /// `chunks_mut`, or `resize`). Since 1.1.0.
    ///
    /// Readers never block each other, so this only reports "would
    /// block" while a writer holds the lock; a thread that holds read
    /// views can always take another. `ReadOnly` mappings have no lock
    /// and always return `Some`. Otherwise it behaves exactly like
    /// `as_slice`: the range is validated against the mapping under the
    /// lock (it is not checked when `None` is returned), a zero-length
    /// request returns an empty slice at any offset, and a range that
    /// overlaps a live atomic view is refused.
    ///
    /// The call never waits for a lock held by user code. It may wait
    /// briefly for the crate's internal view-tracking locks, which are
    /// only held for a few instructions.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::OutOfBounds`] if `offset + len` exceeds
    /// the mapping length.
    /// Returns [`MmapIoError::InvalidMode`] if the range overlaps a
    /// live atomic view.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("t.bin"), 64)?;
    /// mmap.update_region(0, b"hello")?;
    ///
    /// let writer = mmap.as_slice_mut(32, 8)?; // holds the write lock
    /// assert!(mmap.try_as_slice(0, 5)?.is_none()); // would block
    /// drop(writer);
    /// let view = mmap.try_as_slice(0, 5)?.expect("lock is free");
    /// assert_eq!(&*view, b"hello");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_as_slice(&self, offset: u64, len: u64) -> Result<Option<MappedSlice<'_>>> {
        if len == 0 {
            return Ok(Some(MappedSlice::owned(&[])));
        }
        match &self.inner.map {
            MapVariant::Ro(m) => {
                let (start, end) = slice_range(offset, len, m.len() as u64)?;
                Ok(Some(MappedSlice::owned(&m[start..end])))
            }
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => {
                let word = views::view_word(offset, len);
                match lock.try_read_with(word) {
                    Some(guard) => self.guarded_view(guard, word, offset, len).map(Some),
                    None => Ok(None),
                }
            }
        }
    }

    /// Non-blocking [`as_slice_mut`](Self::as_slice_mut): returns
    /// `Ok(None)` instead of waiting when any view or writer holds the
    /// mapping's lock. Since 1.1.0.
    ///
    /// This is the way to write from a thread that may itself hold a
    /// [`MappedSlice`], an iterator item, or an atomic view of the
    /// mapping: `as_slice_mut` would deadlock there, this returns
    /// `Ok(None)`. Otherwise it behaves like `as_slice_mut`: the range
    /// is validated under the lock (not checked when `None` is
    /// returned), and a zero-length request returns an empty slice.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::InvalidMode`] on a `ReadOnly` or read-only
    /// `CopyOnWrite` mapping (checked before the lock, so also when it
    /// would block).
    /// Returns [`MmapIoError::OutOfBounds`] if the range exceeds the
    /// mapping length.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("t.bin"), 64)?;
    /// let reader = mmap.as_slice(0, 8)?;
    /// // `as_slice_mut` would deadlock here: this thread holds a view.
    /// assert!(mmap.try_as_slice_mut(16, 8)?.is_none());
    /// drop(reader);
    /// let mut w = mmap.try_as_slice_mut(16, 8)?.expect("lock is free");
    /// w.copy_from_slice(b"12345678");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_as_slice_mut(&self, offset: u64, len: u64) -> Result<Option<MappedSliceMut<'_>>> {
        let lock = self.write_lock("mutable access on read-only mapping")?;
        let Some(guard) = lock.try_write() else {
            return Ok(None);
        };
        let (start, end) = if len == 0 {
            (0, 0)
        } else {
            slice_range(offset, len, guard.len() as u64)?
        };
        Ok(Some(MappedSliceMut {
            guard,
            range: start..end,
            counted: self.tracks_writes(),
        }))
    }

    /// Non-blocking [`update_region`](Self::update_region): returns
    /// `Ok(false)` instead of waiting when any view or writer holds the
    /// mapping's lock, and `Ok(true)` once the bytes are written. Since
    /// 1.1.0.
    ///
    /// The return value is a `bool` rather than `Option<()>` because
    /// the only information is "written or not". `Ok(false)` means
    /// nothing was written and nothing was validated; retry later or
    /// drop the views this thread holds. Use it where `update_region`
    /// could deadlock: on a thread that may hold a [`MappedSlice`], an
    /// iterator item, or an atomic view of the mapping.
    ///
    /// Otherwise it behaves like `update_region`: empty `data` returns
    /// `Ok(true)` at any offset, the range is validated under the lock,
    /// the write is counted in [`pending_bytes`](Self::pending_bytes),
    /// and the [`FlushPolicy`] runs. A policy flush happens under the
    /// same lock, downgraded to a read guard, so the call never waits
    /// for another lock holder; it does wait for the disk when the
    /// policy flushes.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::InvalidMode`] on a `ReadOnly` or read-only
    /// `CopyOnWrite` mapping (checked before the lock).
    /// Returns [`MmapIoError::OutOfBounds`] if the range exceeds the
    /// mapping length.
    /// Returns [`MmapIoError::FlushFailed`] if a policy flush fails
    /// (the bytes are written in that case).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("t.bin"), 64)?;
    /// let view = mmap.as_slice(0, 4)?;
    /// // `update_region` would deadlock on this thread.
    /// assert!(!mmap.try_update_region(8, b"data")?);
    /// drop(view);
    /// assert!(mmap.try_update_region(8, b"data")?);
    /// assert_eq!(&*mmap.as_slice(8, 4)?, b"data");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn try_update_region(&self, offset: u64, data: &[u8]) -> Result<bool> {
        if data.is_empty() {
            return Ok(true);
        }
        let lock = self.write_lock("Update region requires ReadWrite or CopyOnWrite mode.")?;
        let Some(mut guard) = lock.try_write() else {
            return Ok(false);
        };
        let len = data.len() as u64;
        let (start, end) = slice_range(offset, len, guard.len() as u64)?;
        guard[start..end].copy_from_slice(data);
        if self.tracks_writes() {
            guard.add_written(len);
        }
        if self.policy_wants_flush() {
            // Flush while holding the lock we already have, downgraded
            // so readers can proceed: `flush_rw` only takes recursive
            // read guards, which this read guard satisfies at once, so
            // the call never waits for another holder.
            let guard = WriteGuard::downgrade(guard);
            let flushed = self.flush_rw(lock);
            drop(guard);
            flushed?;
        }
        Ok(true)
    }

    /// Async write that enforces Async-Only Flushing semantics: always flush after write.
    ///
    /// Runs the underlying sync write + flush on the `blocking`
    /// crate's thread pool so the async scheduler is not stuck on
    /// disk I/O. `blocking` works on every async executor (tokio,
    /// smol, async-std), so callers are no longer locked into
    /// tokio (since 0.9.11).
    ///
    /// # Allocation
    ///
    /// `data` is copied into a heap-allocated `Vec<u8>` (one
    /// allocation of `data.len()` bytes) because the blocking task
    /// must own its input; the caller's slice cannot be borrowed
    /// across the thread hand-off. For large or frequent writes from
    /// async code, prefer calling [`update_region`](Self::update_region)
    /// plus [`flush_async`](Self::flush_async).
    ///
    /// # Errors
    ///
    /// Propagates any error from the synchronous [`update_region`](Self::update_region)
    /// call (out-of-bounds, mode mismatch, I/O failure).
    #[cfg(feature = "async")]
    pub async fn update_region_async(&self, offset: u64, data: &[u8]) -> Result<()> {
        let this = self.clone();
        let data_vec = data.to_vec();
        blocking::unblock(move || {
            this.update_region(offset, &data_vec)?;
            // Async-only flushing: unconditionally flush after write
            // when using the async path so post-await visibility is
            // consistent across platforms.
            this.flush()
        })
        .await
    }

    /// Flush changes to disk and wait for the OS to report them
    /// written. For read-only and copy-on-write mappings this is a
    /// no-op that returns `Ok`: copy-on-write changes live in private
    /// pages and are never written to the file.
    ///
    /// On a `ReadWrite` mapping every call flushes, whatever
    /// [`pending_bytes`](Self::pending_bytes) reports; the counter only
    /// drives the [`FlushPolicy`] automatic flushes. The flush is
    /// synchronous:
    ///
    /// - **Linux / Unix**: `msync(MS_SYNC)` over the whole mapping.
    ///   On Linux this writes the dirty pages and the metadata needed
    ///   to read them back (`fdatasync` semantics). On macOS
    ///   `F_FULLFSYNC` on the file follows since 2.0, which waits for the
    ///   drive to empty its cache. Before 2.0 the data could still be lost
    ///   in a power cut there.
    /// - **Windows**: `FlushViewOfFile` followed by `FlushFileBuffers`
    ///   on the file handle, which waits for the data to reach the
    ///   device.
    ///
    /// Since 1.2.0 the slow, synchronous part runs without the mapping
    /// lock on Linux (`fdatasync` on the file, which is what
    /// `msync(MS_SYNC)` does for a shared file mapping there) and on
    /// Windows (`FlushFileBuffers`; `FlushViewOfFile` still runs under
    /// the read lock), so writers are not stalled while the device
    /// catches up. On macOS and the BSDs the read lock is held through
    /// `msync`, and writers wait for that part. Bytes written
    /// while the flush runs may or may not be included; they stay
    /// counted in [`pending_bytes`](Self::pending_bytes) either way.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(n) where n is the size of dirty pages
    /// - **I/O Operations**: Synchronous write-back of modified pages;
    ///   expect milliseconds, not nanoseconds (see `docs/PERFORMANCE.md`)
    ///
    /// # When a flush fails
    ///
    /// Treat [`MmapIoError::FlushFailed`] as possible data loss for
    /// everything written since the last successful flush, not as a
    /// condition to retry. On Linux, when the device fails to write a
    /// dirty page, the kernel records the error on the file, reports it
    /// once to the next `fdatasync` / `msync` through each open file, and
    /// on most file systems marks the page clean although its data never
    /// reached the disk, so a plain retry would return `Ok` without
    /// writing anything. Other operating systems do not document what
    /// they guarantee after a failed flush; assume the same.
    ///
    /// Since 1.3.0 the mapping therefore remembers the first failure:
    /// every later `flush`, `flush_range` and policy flush on this
    /// mapping (and its clones) returns `FlushFailed` without flushing,
    /// including after a failure in the `EveryMillis` background
    /// thread. To recover, rewrite the affected data from your own copy,
    /// call [`clear_flush_error`](Self::clear_flush_error), and flush
    /// again; or drop the mapping, reopen the file and check what is on
    /// disk.
    ///
    /// A device error while *reading* a mapped page cannot be returned at
    /// all: the kernel delivers `SIGBUS` (Unix) or an
    /// `EXCEPTION_IN_PAGE_ERROR` (Windows) to the reading thread. Use
    /// [`read_from_file`](Self::read_from_file) where it must become an
    /// `Err`.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::FlushFailed` if the flush fails, or if an
    /// earlier flush of this mapping failed and the failure has not been
    /// cleared; see "When a flush fails" above.
    pub fn flush(&self) -> Result<()> {
        match &self.inner.map {
            // Copy-on-write pages are private: there is nothing to
            // write back, by design.
            MapVariant::Ro(_) | MapVariant::Cow(_) => Ok(()),
            MapVariant::Rw(lock) => self.flush_rw(lock),
        }
    }

    /// Clear the stored failure of an earlier flush and return it, or
    /// `None` if no flush of this mapping has failed since the last
    /// clear. Since 1.3.0.
    ///
    /// After a flush fails, every later flush of the mapping returns
    /// `FlushFailed` until this is called (see "When a flush fails" on
    /// [`flush`](Self::flush)). Call it only after you have dealt with
    /// the possible loss, typically by rewriting everything written
    /// since the last successful flush; the next `flush()` then writes
    /// and reports normally. The failure is shared by all clones of the
    /// mapping, so clearing it through one clone clears it for all.
    ///
    /// Read-only and copy-on-write mappings never store a failure.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use mmap_io::MemoryMappedFile;
    /// # fn rewrite(_: &MemoryMappedFile) -> Result<(), mmap_io::MmapIoError> { Ok(()) }
    /// let map = MemoryMappedFile::create_rw("data.bin", 4096)?;
    /// map.update_region(0, b"record")?;
    /// if map.flush().is_err() {
    ///     rewrite(&map)?; // put the data back from your own copy
    ///     if let Some(first) = map.clear_flush_error() {
    ///         eprintln!("recovered from: {first}");
    ///     }
    ///     map.flush()?;
    /// }
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    #[must_use = "the returned error says what failed; dropping it hides a possible data loss"]
    pub fn clear_flush_error(&self) -> Option<MmapIoError> {
        let mut slot = self
            .inner
            .flush_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner.flush_failed.store(false, Ordering::Release);
        slot.take().map(MmapIoError::FlushFailed)
    }

    /// Durably flush the RW mapping behind `lock` and reset the pending
    /// counters.
    ///
    /// The slow, synchronous part runs without the mapping lock where
    /// that is safe, so writers are not stalled for its duration:
    ///
    /// - Linux: `msync(MS_SYNC)` on a shared file mapping is
    ///   `vfs_fsync_range` on the file, the same as `fdatasync`, because
    ///   the mapping shares the file's page cache. The flush calls
    ///   `fdatasync` (`File::sync_data`) on the file without the lock.
    /// - Windows: `FlushViewOfFile` needs the view, so it runs under the
    ///   read guard; `FlushFileBuffers` (`File::sync_data`), which waits
    ///   for the device, runs after the guard is released.
    /// - macOS, iOS and the BSDs: `msync(MS_SYNC)` under the read guard, then
    ///   a sync of the file (`F_FULLFSYNC` on macOS) without it, which waits
    ///   for the drive and reports a full volume.
    /// - Android: `msync(MS_SYNC)` under the read guard.
    fn flush_rw(&self, lock: &MapLock<RawMmapMut>) -> Result<()> {
        flush_rw_inner(&self.inner, lock, || false).map(|_| ())
    }

    /// Async flush changes to disk. For read-only or COW mappings, this is a no-op.
    /// This method enforces "async-only flushing" semantics for async paths.
    /// Runtime-agnostic since 0.9.11 (uses `blocking::unblock`).
    ///
    /// # Errors
    ///
    /// Propagates any error from the synchronous [`flush`](Self::flush) call.
    #[cfg(feature = "async")]
    pub async fn flush_async(&self) -> Result<()> {
        let this = self.clone();
        blocking::unblock(move || this.flush()).await
    }

    /// Async flush a specific byte range to disk. Runtime-agnostic
    /// since 0.9.11.
    ///
    /// # Errors
    ///
    /// Propagates any error from the synchronous [`flush_range`](Self::flush_range)
    /// call (out-of-bounds or I/O failure).
    #[cfg(feature = "async")]
    pub async fn flush_range_async(&self, offset: u64, len: u64) -> Result<()> {
        let this = self.clone();
        blocking::unblock(move || this.flush_range(offset, len)).await
    }

    /// Flush a specific byte range to disk and wait for the OS to
    /// report it written. Same durability and platform behavior as
    /// [`flush`](Self::flush); the kernel works in whole pages, so the
    /// range is widened to page boundaries internally.
    ///
    /// A range that covers the whole mapping resets
    /// [`pending_bytes`](Self::pending_bytes) like `flush()`. A partial
    /// range leaves the counter unchanged: the crate does not track
    /// which bytes are dirty, so it cannot know how many pending bytes
    /// the range covered. On Windows, `FlushFileBuffers` flushes the
    /// whole file's buffers regardless of the range.
    ///
    /// A zero-length range is accepted at any offset and does nothing.
    /// On read-only and copy-on-write mappings the range is validated
    /// and nothing else happens.
    ///
    /// A failed range flush means the same as a failed
    /// [`flush`](Self::flush): possible data loss, not retryable. It is
    /// stored like one, and every later flush of the mapping returns it
    /// until [`clear_flush_error`](Self::clear_flush_error) is called.
    /// See "When a flush fails" on `flush`.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if range exceeds file bounds.
    /// Returns `MmapIoError::FlushFailed` if the flush fails, or if an
    /// earlier flush of this mapping failed and was not cleared.
    pub fn flush_range(&self, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        match &self.inner.map {
            MapVariant::Ro(_) | MapVariant::Cow(_) => {
                // Nothing to write back (read-only, or private
                // copy-on-write pages), but the range is still
                // validated so callers get the same contract everywhere.
                let map = self.map_read();
                slice_range(offset, len, map.len() as u64)?;
                Ok(())
            }
            MapVariant::Rw(lock) => {
                let guard = lock.read();
                let (start, end) = slice_range(offset, len, guard.len() as u64)?;
                if start == 0 && end == guard.len() {
                    drop(guard);
                    return self.flush();
                }
                let _serial = self
                    .inner
                    .sync_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(e) = self.inner.stored_flush_error() {
                    return Err(e);
                }
                #[cfg(test)]
                if let Some(e) = race_probe::injected_flush_error(Arc::as_ptr(&self.inner) as usize)
                {
                    return Err(self.inner.record_flush_error(e.to_string()));
                }
                // As in `flush_rw_inner`.
                #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
                let result = {
                    let written =
                        guard.flush_range_with(start, end - start, mmap_lib::FlushLevel::Written);
                    drop(guard);
                    written.and_then(|()| mmap_lib::file::sync(&self.inner.file))
                };
                #[cfg(any(target_os = "linux", target_os = "android", windows))]
                let result = guard.flush_range(start, end - start);
                result.map_err(|e| self.inner.record_flush_error(e.to_string()))
            }
        }
    }

    /// Start writing the whole mapping back to the file **without
    /// waiting** for the write to finish. Not durable: when this
    /// returns, the data may still be only in memory, and a crash or
    /// power loss can lose it. Call [`flush`](Self::flush) when the data
    /// must survive a crash. Since 1.1.0.
    ///
    /// Use it to get write-back started early (for example after a
    /// batch of writes, before a later `flush()`), so the durable flush
    /// has less left to do, or to keep dirty memory from piling up
    /// without paying for a synchronous flush. Equivalent to
    /// [`schedule_flush_range`](Self::schedule_flush_range) over the
    /// whole mapping; see there for the platform behavior.
    ///
    /// [`pending_bytes`](Self::pending_bytes) is not reset: nothing is
    /// known to be durable afterwards. `ReadOnly` and `CopyOnWrite`
    /// mappings have nothing to write back; the call is an `Ok` no-op.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::FlushFailed`] if the OS rejects the
    /// request.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("log.bin"), 1 << 20)?;
    /// mmap.update_region(0, b"batch of records")?;
    /// mmap.schedule_flush()?; // write-back started, not durable yet
    /// // ... more work ...
    /// mmap.flush()?; // durable
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn schedule_flush(&self) -> Result<()> {
        match &self.inner.map {
            MapVariant::Ro(_) | MapVariant::Cow(_) => Ok(()),
            MapVariant::Rw(lock) => {
                let guard = lock.read();
                let len = guard.len();
                self.schedule_mapped(&guard, 0, len)
            }
        }
    }

    /// Start writing `[offset, offset + len)` back to the file
    /// **without waiting** for the write to finish. Not durable; see
    /// [`schedule_flush`](Self::schedule_flush). Since 1.1.0.
    ///
    /// The range is validated like [`flush_range`](Self::flush_range):
    /// against the mapping under its read guard, a zero-length range is
    /// accepted at any offset and does nothing, and on `ReadOnly` /
    /// `CopyOnWrite` mappings the range is validated and nothing else
    /// happens. [`pending_bytes`](Self::pending_bytes) is not changed.
    ///
    /// # Platform behavior
    ///
    /// - **Linux**: `sync_file_range(SYNC_FILE_RANGE_WRITE)` on the
    ///   backing file. This queues the dirty pages for write-out right
    ///   away; it does not wait, does not write metadata, and does not
    ///   flush the device cache. (Linux treats `msync(MS_ASYNC)` as a
    ///   no-op, which is why it is not used.)
    /// - **macOS and other Unix**: `msync(MS_ASYNC)` over the page
    ///   range, which schedules write-back and returns.
    /// - **Windows**: `FlushViewOfFile` without `FlushFileBuffers`: the
    ///   pages are handed to the file system cache, and the call does
    ///   not wait for the disk.
    ///
    /// The kernel works in whole pages, so neighbouring bytes on the
    /// same pages may be written as well.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::OutOfBounds`] if the range exceeds the
    /// mapping length.
    /// Returns [`MmapIoError::FlushFailed`] if the OS rejects the
    /// request.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::create_rw(dir.path().join("a.bin"), 64 * 1024)?;
    /// mmap.update_region(4096, b"segment")?;
    /// mmap.schedule_flush_range(4096, 7)?;
    /// assert!(mmap.schedule_flush_range(64 * 1024, 1).is_err());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn schedule_flush_range(&self, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        match &self.inner.map {
            MapVariant::Ro(_) | MapVariant::Cow(_) => {
                let map = self.map_read();
                slice_range(offset, len, map.len() as u64)?;
                Ok(())
            }
            MapVariant::Rw(lock) => {
                let guard = lock.read();
                let (start, end) = slice_range(offset, len, guard.len() as u64)?;
                self.schedule_mapped(&guard, start, end - start)
            }
        }
    }

    /// Start non-durable write-back of `[start, start + count)` of the
    /// RW mapping `map`, which the caller holds a guard on and has
    /// validated the range against.
    fn schedule_mapped(&self, map: &RawMmapMut, start: usize, count: usize) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        let result = {
            // Managed mappings start at file offset 0, so mapping
            // offsets are file offsets. `map` is unused: the request
            // goes to the file, whose page cache the mapping shares.
            let _ = map;
            mmap_lib::file::start_writeback(&self.inner.file, start as u64, count as u64)
        };
        #[cfg(not(target_os = "linux"))]
        let result = map.flush_async_range(start, count);
        result.map_err(|e| MmapIoError::FlushFailed(format!("schedule_flush: {e}")))
    }

    /// Resize (grow or shrink) the mapped file (RW only). This remaps the file internally.
    ///
    /// The whole operation runs under the mapping's write lock, so it
    /// waits for every live [`MappedSlice`], iterator item, atomic
    /// view, and [`MappedSliceMut`] to be dropped before it touches the
    /// file. Calling `resize` on a thread that holds one of those
    /// deadlocks.
    ///
    /// Shrinking truncates the backing file on every platform; bytes
    /// past `new_size` are discarded, and growing again later exposes
    /// zeros there. Since 1.2.0 a shrink is refused with
    /// [`MmapIoError::ResizeFailed`], before the file is touched, while
    /// another `MemoryMappedFile` of the same file exists in this process
    /// (one opened through
    /// [`allow_aliasing`](MemoryMappedFileBuilder::allow_aliasing)): the
    /// truncation would fault that mapping's borrows. A mapping opened
    /// through `allow_aliasing` itself skips this check; its caller
    /// promised to rule that out.
    ///
    /// Growing reserves the disk blocks of the new range (since 1.2.0;
    /// see [`create_rw`](Self::create_rw)) unless the mapping was built
    /// with [`sparse(true)`](MemoryMappedFileBuilder::sparse), so a full
    /// disk fails the resize with [`MmapIoError::Io`] and leaves the
    /// mapping and the file at their old size.
    ///
    /// # Platform notes
    ///
    /// - **Windows** refuses to truncate a file while any view of it is
    ///   mapped. `resize` unmaps its own view first, but a mapping of
    ///   the same file in another process (or one in this process that
    ///   skipped the check above through `allow_aliasing`) makes a
    ///   shrink fail with `MmapIoError::Io`. The mapping is restored at
    ///   its old size in that case.
    /// - If remapping fails after the file was already truncated
    ///   (Windows only, e.g. out of address space), the mapping is left
    ///   empty: `len()` reports 0 and every access returns
    ///   `OutOfBounds` until a later `resize` succeeds.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(1) for the remap operation
    /// - **Memory Usage**: Allocates new virtual address space of `new_size`
    /// - **I/O Operations**: File truncate/extend + new mmap syscall
    /// - **Note**: Raw pointers from `as_ptr`/`as_mut_ptr` become invalid after resize
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::InvalidMode` if not in `ReadWrite` mode.
    /// Returns `MmapIoError::ResizeFailed` if new size is zero or exceeds
    /// the maximum safe limit, or for a shrink while another mapping of
    /// the file exists in this process (since 1.2.0).
    /// Returns `MmapIoError::Io` if resize operation fails, including a
    /// failed disk reservation when growing (since 1.2.0).
    pub fn resize(&self, new_size: u64) -> Result<()> {
        if self.inner.mode != MmapMode::ReadWrite {
            return Err(MmapIoError::InvalidMode("Resize requires ReadWrite mode"));
        }
        if new_size == 0 {
            return Err(MmapIoError::ResizeFailed(
                "New size must be greater than zero".into(),
            ));
        }
        if new_size > MAX_MMAP_SIZE {
            return Err(MmapIoError::ResizeFailed(format!(
                "New size {new_size} exceeds maximum safe limit of {MAX_MMAP_SIZE} bytes"
            )));
        }
        let new_len = usize::try_from(new_size).map_err(|_| {
            MmapIoError::ResizeFailed(format!("New size {new_size} does not fit in usize"))
        })?;
        let MapVariant::Rw(lock) = &self.inner.map else {
            return Err(MmapIoError::InvalidMode("Resize requires ReadWrite mode"));
        };

        // Take the write lock BEFORE touching the file: a live view of
        // the tail must never observe a truncated file (SIGBUS on
        // Unix), and the cached length must change atomically with
        // the mapping.
        let mut guard = lock.write();
        let current_len = guard.len();
        // A shrink truncates the file under every other mapping of it.
        // Checked mappings exclude other mappings already; this catches
        // a mapping opened later through `allow_aliasing`, whose borrows
        // would fault (SIGBUS on Unix) after the truncation.
        if new_len < current_len && self.inner.claim.is_checked() && self.inner.claim.has_others() {
            return Err(MmapIoError::ResizeFailed(
                "cannot shrink: another MemoryMappedFile in this process maps the file".into(),
            ));
        }
        let result = match new_len.cmp(&current_len) {
            std::cmp::Ordering::Equal => Ok(()),
            std::cmp::Ordering::Greater => {
                self.grow_locked(&mut guard, current_len as u64, new_size, new_len)
            }
            std::cmp::Ordering::Less => {
                self.shrink_locked(&mut guard, current_len, new_size, new_len)
            }
        };
        self.inner
            .cached_len
            .store(guard.len() as u64, Ordering::Release);
        result
    }

    /// Whether the builder asked for huge pages on this mapping.
    fn huge_pages(&self) -> bool {
        #[cfg(feature = "hugepages")]
        {
            self.inner.huge_pages
        }
        #[cfg(not(feature = "hugepages"))]
        {
            false
        }
    }

    /// Grow the file and remap. Caller holds the write lock.
    fn grow_locked(
        &self,
        map: &mut RawMmapMut,
        current_size: u64,
        new_size: u64,
        new_len: usize,
    ) -> Result<()> {
        // Extend first: mapping past end-of-file is invalid. The old
        // mapping stays valid because it only covers the old length.
        // Unless the builder asked for `sparse(true)`, the new range's
        // disk blocks are reserved here, so a full disk fails the resize
        // instead of a later write through the mapping (SIGBUS).
        extend_file(&self.inner.file, current_size, new_size, self.inner.sparse)?;
        match map_file_rw(&self.inner.file, new_len, new_size, self.huge_pages()) {
            Ok(new_map) => {
                // Old mapping is dropped (unmapped) here, after the new
                // one exists, while no other guard can be alive.
                *map = new_map;
                Ok(())
            }
            Err(e) => {
                // Best effort: put the file back to the size the live
                // mapping covers.
                let _ = self.inner.file.set_len(current_size);
                Err(e)
            }
        }
    }

    /// Truncate the file and remap. Caller holds the write lock.
    #[cfg(not(windows))]
    fn shrink_locked(
        &self,
        map: &mut RawMmapMut,
        current_len: usize,
        new_size: u64,
        new_len: usize,
    ) -> Result<()> {
        // Map the surviving prefix first so a mapping failure leaves
        // the file and the old mapping untouched. Then truncate; the
        // old mapping's tail now lies past end-of-file, but nothing
        // can touch it: we hold the write lock and replace it next.
        // The file is still `current_len` bytes long here.
        let new_map = map_file_rw(
            &self.inner.file,
            new_len,
            current_len as u64,
            self.huge_pages(),
        )?;
        self.inner.file.set_len(new_size)?;
        *map = new_map;
        Ok(())
    }

    /// Truncate the file and remap. Caller holds the write lock.
    #[cfg(windows)]
    fn shrink_locked(
        &self,
        map: &mut RawMmapMut,
        current_len: usize,
        new_size: u64,
        new_len: usize,
    ) -> Result<()> {
        // Windows rejects SetEndOfFile on a file with a mapped view
        // (ERROR_USER_MAPPED_FILE, os error 1224), so unmap our view
        // first by swapping in an empty anonymous placeholder.
        drop(std::mem::replace(map, RawMmapMut::map_anon(0)?));
        if let Err(e) = self.inner.file.set_len(new_size) {
            // File unchanged: restore the mapping at its old length.
            *map = map_file_rw(
                &self.inner.file,
                current_len,
                current_len as u64,
                self.huge_pages(),
            )?;
            return Err(e.into());
        }
        *map = map_file_rw(&self.inner.file, new_len, new_size, self.huge_pages())?;
        Ok(())
    }

    /// Path to the underlying file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Touch (prewarm) pages by reading the first byte of each page.
    /// This forces the OS to load all pages into physical memory, eliminating
    /// page faults during subsequent access. Useful for benchmarking and
    /// performance-critical sections.
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(n) where n is the number of pages
    /// - **Memory Usage**: Forces all pages into physical memory
    /// - **I/O Operations**: May trigger disk reads for unmapped pages
    /// - **Cache Behavior**: Optimizes subsequent access patterns
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let mmap = MemoryMappedFile::open_ro("data.bin")?;
    ///
    /// // Prewarm all pages before performance-critical section
    /// mmap.touch_pages()?;
    ///
    /// // Now all subsequent accesses will be fast (no page faults)
    /// let data = mmap.as_slice(0, 1024)?;
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Never returns an error today; the `Result` is kept so a future
    /// platform-specific prefault call can report failure without an
    /// API change.
    pub fn touch_pages(&self) -> Result<()> {
        // Hold the read guard (RW) for the whole walk so the mapping
        // cannot be remapped underneath it. We never form a Rust
        // reference to the mapped memory, only one volatile byte read
        // per page.
        let map = self.map_read();
        self.touch_locked(&map, 0, map.len(), crate::utils::page_size());
        Ok(())
    }

    /// Touch (prewarm) a specific range of pages.
    /// Similar to `touch_pages()` but only affects the specified range.
    ///
    /// # Arguments
    ///
    /// * `offset` - Starting offset in bytes
    /// * `len` - Length of range to touch in bytes
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if range exceeds file bounds.
    pub fn touch_pages_range(&self, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        let map = self.map_read();
        let (start, end) = slice_range(offset, len, map.len() as u64)?;
        // Walk every page that intersects [start, end). `end` is within
        // the mapping, so the page holding byte `end - 1` is mapped.
        let page_sz = crate::utils::page_size();
        let first_page = start - start % page_sz;
        self.touch_locked(&map, first_page, end - first_page, page_sz);
        Ok(())
    }

    /// Touch `[start, start + len)` of the mapping `map` gives access
    /// to; the range must be inside it.
    fn touch_locked(&self, map: &MapRead<'_>, start: usize, len: usize, page_sz: usize) {
        match map {
            MapRead::Shared(_) => touch_range_with_ptr(map.base_ptr(), start, len, page_sz),
            // SAFETY: the range is inside the mapping (caller contract)
            // and `map` holds its read guard for the call, which is
            // `ViewRegistry::touch`'s contract. Bytes under live atomic
            // views are touched with atomic loads instead of plain
            // volatile reads.
            MapRead::Guarded(_) => unsafe {
                self.inner.views.touch(map.base_ptr(), start, len, page_sz)
            },
        }
    }
}

// 0.9.8 ergonomic and introspection surface.
//
// These methods are additive (no breaking changes) and were tracked
// under audit IDs E1, E2, E6, E7, F2, F5, F9.
impl MemoryMappedFile {
    /// Open `path` for read-write, creating it at `default_size` if
    /// it does not exist.
    ///
    /// The file is never truncated. If it already exists and is not
    /// empty, `default_size` is **ignored** and the file is opened at
    /// its current length; use [`resize`](Self::resize) afterward if
    /// you need to change the size. An existing zero-length file is
    /// extended to `default_size`. Creation is exclusive, so a file
    /// created concurrently by another process is opened rather than
    /// overwritten.
    ///
    /// # Disk space
    ///
    /// When the file is created or extended, the disk blocks for
    /// `default_size` are reserved up front (since 1.2.0), so a full disk
    /// fails this call instead of a later write; see
    /// [`create_rw`](Self::create_rw) for the platform details and the
    /// builder's [`sparse(true)`](MemoryMappedFileBuilder::sparse) for
    /// keeping the file sparse.
    ///
    /// Like [`open_rw`](Self::open_rw), this fails with
    /// [`MmapIoError::InvalidMode`] if another `MemoryMappedFile` in this
    /// process maps the file (since 1.2.0).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] if the filesystem rejects the
    /// create or open call, or the disk reservation fails.
    /// Returns [`MmapIoError::InvalidMode`] if another mapping of the
    /// file exists in this process (since 1.2.0).
    /// Returns [`MmapIoError::ResizeFailed`] if `default_size` is zero
    /// or exceeds the maximum safe size (only checked when the file is
    /// created or extended; non-empty existing files of any size are
    /// accepted).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::MemoryMappedFile;
    ///
    /// // Either opens "data.bin" or creates it at 1 MiB if absent.
    /// let mmap = MemoryMappedFile::open_or_create("data.bin", 1024 * 1024)?;
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    pub fn open_or_create<P: AsRef<Path>>(path: P, default_size: u64) -> Result<Self> {
        Self::builder(path)
            .mode(MmapMode::ReadWrite)
            .size(default_size)
            .open_or_create()
    }

    /// Construct a `MemoryMappedFile` from a pre-opened `File`. The
    /// `File` must have permissions matching `mode` (read for any
    /// mode, write for `ReadWrite`).
    ///
    /// This is the escape hatch for callers that have already opened
    /// the file via their own `OpenOptions` (e.g. with `O_DIRECT`,
    /// `O_NOATIME`, or a custom security context) and want to mmap
    /// it without re-opening.
    ///
    /// A `CopyOnWrite` mapping built here is the default, read-only
    /// kind; private writes need `open_cow_writable` or the builder's
    /// `cow_writable(true)`.
    ///
    /// Since 1.2.0 the mapping is registered like every other one: it is
    /// refused with [`MmapIoError::InvalidMode`] if it conflicts with a
    /// `MemoryMappedFile` of the same file that already exists in this
    /// process (see [`open_ro`](Self::open_ro) and
    /// [`open_rw`](Self::open_rw)).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] with `ErrorKind::InvalidInput` if the
    /// file is zero-length on the `ReadWrite` or `CopyOnWrite` paths
    /// (`ResizeFailed` before 1.2.0).
    /// Returns [`MmapIoError::InvalidMode`] if another mapping of the
    /// file conflicts (since 1.2.0).
    /// Returns [`MmapIoError::Io`] if `metadata()` or the mapping
    /// call fails. The `path` argument is informational only; it
    /// is used by [`path`](Self::path) and error messages.
    pub fn from_file<P: AsRef<Path>>(file: File, mode: MmapMode, path: P) -> Result<Self> {
        let path_ref = path.as_ref().to_path_buf();
        match mode {
            MmapMode::ReadOnly => {
                let (claim, len) = claim_file(&file, Access::Read, true)?;
                Ok(Self::from_inner(map_ro_inner(path_ref, file, len, claim)?))
            }
            MmapMode::ReadWrite => {
                let (claim, len) = claim_file(&file, Access::Write, true)?;
                Ok(Self::from_inner(map_rw_inner(path_ref, file, len, claim)?))
            }
            // Read-only, as in 1.0; the builder's `cow_writable` opts in
            // to private writes.
            #[cfg(feature = "cow")]
            MmapMode::CopyOnWrite => {
                let (claim, len) = claim_file(&file, Access::Read, true)?;
                Ok(Self::from_inner(cow_inner(
                    path_ref, file, len, false, claim,
                )?))
            }
            #[cfg(not(feature = "cow"))]
            MmapMode::CopyOnWrite => Err(MmapIoError::InvalidMode(
                "CopyOnWrite mode requires 'cow' feature",
            )),
        }
    }

    /// Consume this mapping and return the underlying [`File`]. The
    /// mapping is dropped (memory unmapped, background flusher
    /// stopped) before the file is returned, so the caller can
    /// safely perform file-level operations (truncate, sync_all,
    /// rename, etc.) on the returned handle.
    ///
    /// Returns the mapping unchanged (wrapped in `Err`) if other
    /// [`MemoryMappedFile`] clones of this mapping exist; the
    /// underlying [`File`] is shared and cannot be extracted while
    /// other handles hold references. Drop the other clones first.
    ///
    /// Since 1.2.0 an `EveryMillis` background flusher is stopped and
    /// joined when the last handle is dropped or unmapped, before the
    /// clones are counted, so a flush in progress no longer makes
    /// `unmap` fail as if another clone existed.
    ///
    /// # Errors
    ///
    /// Returns `Err(self)` if other clones of this `MemoryMappedFile`
    /// are alive when this call runs.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::MemoryMappedFile;
    /// use std::io::Write;
    ///
    /// let mmap = MemoryMappedFile::create_rw("data.bin", 1024)?;
    /// mmap.update_region(0, b"hello")?;
    /// mmap.flush()?;
    ///
    /// // Drop the mapping and reclaim the File.
    /// let mut file = mmap.unmap().expect("no other clones alive");
    /// file.write_all(b"more bytes via plain File")?;
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    pub fn unmap(self) -> std::result::Result<File, Self> {
        // Dropping this handle stops and joins the EveryMillis worker if
        // it is the last one (see `Drop`), so the worker's temporary
        // strong reference cannot be counted as a clone below.
        let inner = Arc::clone(&self.inner);
        drop(self);
        match Arc::try_unwrap(inner) {
            Ok(inner) => {
                // Destructure so we can control drop order: drop the
                // mapping (releases address space; on Windows this must
                // happen BEFORE the file handle is closed), then release
                // the registry claim, then hand back the file by value.
                let Inner {
                    file,
                    map,
                    flusher,
                    claim,
                    ..
                } = inner;
                drop(flusher);
                drop(map);
                drop(claim);
                Ok(file)
            }
            Err(arc) => {
                #[cfg(test)]
                race_probe::after_failed_unwrap(Arc::as_ptr(&arc) as usize);
                if let FlushPolicy::EveryMillis(ms) = arc.flush_policy {
                    // Same lock as `Drop`: if the other handles went away
                    // meanwhile, the last of them stopped the worker
                    // before this check; start it again.
                    let mut slot = arc.flusher.write();
                    arc.handles.fetch_add(1, Ordering::AcqRel);
                    if slot.is_none() {
                        *slot = time_based_flusher(&arc, ms);
                    }
                } else {
                    arc.handles.fetch_add(1, Ordering::AcqRel);
                }
                Err(Self { inner: arc })
            }
        }
    }

    /// Return the [`FlushPolicy`] this mapping was constructed with.
    ///
    /// `FlushPolicy::Never` is the default when not set via the
    /// builder.
    #[inline]
    #[must_use]
    pub fn flush_policy(&self) -> FlushPolicy {
        self.inner.flush_policy
    }

    /// Bytes written since the last successful full flush, under
    /// every flush policy. Mainly useful for diagnostics and for
    /// seeing how close [`FlushPolicy::EveryBytes`] is to its next
    /// automatic flush.
    ///
    /// Counted write paths: [`update_region`](Self::update_region)
    /// (at the write), [`MappedSliceMut`] from
    /// [`as_slice_mut`](Self::as_slice_mut) or `SegmentMut` (its full
    /// length, when it is dropped), `chunks_mut` (bytes handed to the
    /// closure), atomic views (their byte size, when dropped; stores
    /// cannot be observed individually), and
    /// [`as_mut_ptr`](Self::as_mut_ptr) (the whole mapping length,
    /// since writes through the pointer are invisible to the crate).
    /// The count is reset by [`flush`](Self::flush) and by a
    /// [`flush_range`](Self::flush_range) that covers the whole
    /// mapping. It is a policy heuristic, not a dirty-page tracker.
    ///
    /// Three atomic loads; no I/O is performed.
    #[inline]
    #[must_use]
    pub fn pending_bytes(&self) -> u64 {
        self.inner.pending_bytes()
    }

    /// Raw read-only pointer to the start of the mapped region.
    ///
    /// Useful for handing the mapping to a C library expecting a
    /// `const void *` plus a length. Combine with
    /// [`len()`](Self::len) to express the full region. The caller
    /// is responsible for not dereferencing past `len()`, not
    /// retaining the pointer past a [`resize`](Self::resize) call,
    /// and not holding the pointer across an `unmap`. The pointer
    /// stays valid for as long as `&self` is alive and no
    /// `resize()` has been called.
    ///
    /// On RW mappings the pointer aliases with the same memory that
    /// [`as_slice`](Self::as_slice) and
    /// [`as_slice_mut`](Self::as_slice_mut) lend out; honour Rust
    /// aliasing rules at the FFI boundary.
    ///
    /// # Safety
    ///
    /// The caller MUST:
    /// - Not dereference past `self.len()` bytes from the returned
    ///   pointer.
    /// - Not hold the pointer across calls to
    ///   [`resize`](Self::resize), which can move the mapping to a
    ///   different virtual address.
    /// - Honour Rust aliasing rules: do not form a `&mut` reference
    ///   to the same bytes while a Rust `&` (e.g. an active
    ///   [`MappedSlice`]) exists.
    #[must_use]
    pub unsafe fn as_ptr(&self) -> *const u8 {
        match &self.inner.map {
            MapVariant::Ro(m) => m.as_ptr(),
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => lock.read().as_ptr(),
        }
    }

    /// Raw mutable pointer to the start of the mapped region.
    /// Available on `ReadWrite` mappings and, since 1.1.0, on writable
    /// `CopyOnWrite` mappings (writes through it stay private).
    ///
    /// See [`as_ptr`](Self::as_ptr) for the safety contract; the
    /// same rules apply, plus the caller MUST NOT alias this
    /// pointer with any live Rust `&` reference to the same bytes
    /// (a [`MappedSlice`] would alias).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::InvalidMode`] on a `ReadOnly` or read-only
    /// `CopyOnWrite` mapping.
    ///
    /// # Safety
    ///
    /// Same as [`as_ptr`](Self::as_ptr), plus the no-aliasing rule
    /// above.
    pub unsafe fn as_mut_ptr(&self) -> Result<*mut u8> {
        // A read guard is enough to read the base address and does not
        // deadlock when this thread already holds a view. The pointer
        // comes from the raw mapping's base pointer (not from a
        // `&[u8]`), so writing through it is permitted.
        let lock = self.write_lock("as_mut_ptr requires a writable mapping")?;
        let guard = lock.read();
        // Writes through the pointer are invisible to us; count the
        // whole mapping as pending so EveryMillis/EveryBytes still see
        // a dirty mapping (no-op for copy-on-write).
        self.record_write(guard.len() as u64);
        Ok(guard.as_ptr().cast_mut())
    }

    /// Hint the kernel that the given `[offset, offset + len)` range
    /// of the **backing file** will be read soon. On Linux this
    /// issues `posix_fadvise(POSIX_FADV_WILLNEED)` against the file
    /// descriptor, which prompts the page cache to start
    /// readahead. On platforms that do not expose an equivalent
    /// syscall this is a no-op that returns `Ok(())`.
    ///
    /// This is distinct from [`advise`](Self::advise) (with
    /// `MmapAdvice::WillNeed`), which operates on the **mapped
    /// virtual memory range** via `madvise`. They are
    /// complementary: `prefetch_range` warms the page cache from
    /// the file side, `advise` from the VM side. Issuing both is
    /// occasionally useful for cold reads of huge files.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::OutOfBounds`] if the range exceeds the
    /// mapping's current length.
    /// Returns [`MmapIoError::AdviceFailed`] if the underlying
    /// syscall reports an error.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub fn prefetch_range(&self, offset: u64, len: u64) -> Result<()> {
        use std::os::fd::AsRawFd;
        if len == 0 {
            return Ok(());
        }
        crate::utils::ensure_in_bounds(offset, len, self.len())?;
        let fd = self.inner.file.as_raw_fd();
        // SAFETY: `posix_fadvise64` is a documented syscall that
        // takes an fd, offset, length, and advice flag. The fd is
        // owned by `self.inner.file` and remains valid for the
        // duration of the call. The kernel reads the file backing
        // the fd; no Rust references are formed. Off-by-one on
        // `offset + len > file size` is harmless on Linux (the
        // kernel silently clamps), but we still bounds-check above
        // so the documented contract holds.
        // Reference: https://man7.org/linux/man-pages/man2/posix_fadvise.2.html
        let ret = unsafe {
            libc::posix_fadvise(
                fd,
                offset as libc::off_t,
                len as libc::off_t,
                libc::POSIX_FADV_WILLNEED,
            )
        };
        if ret == 0 {
            Ok(())
        } else {
            Err(MmapIoError::AdviceFailed(format!(
                "posix_fadvise(WILLNEED) failed with errno {ret}"
            )))
        }
    }

    /// No-op fallback on non-Linux platforms. See the Linux variant
    /// for the contract.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::OutOfBounds`] if `[offset, offset + len)`
    /// exceeds the current mapping length. Otherwise always `Ok(())`.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub fn prefetch_range(&self, offset: u64, len: u64) -> Result<()> {
        if len == 0 {
            return Ok(());
        }
        crate::utils::ensure_in_bounds(offset, len, self.len())?;
        Ok(())
    }
}

/// Walk a mapped region with stride `page_sz`, performing one volatile
/// byte read per page to force the OS to fault each page into the
/// process's resident set. The caller has already established (a) the
/// pointer points to a valid mapping of at least `start + walk_len`
/// bytes and (b) holds the lifetime guard required for the underlying
/// mapping mode (read guard for RW / writable COW; none for read-only
/// mappings, which are never written or remapped). `read_volatile` is
/// wrapped in `black_box` so the optimiser cannot eliminate the dead
/// read.
#[inline]
fn touch_range_with_ptr(base: *const u8, start: usize, walk_len: usize, page_sz: usize) {
    if walk_len == 0 || page_sz == 0 {
        return;
    }
    let end = start + walk_len;
    let mut off = start;
    // SAFETY:
    //   1. `base.add(off)` produces a pointer inside the mapped region
    //      because `off < end <= mapping length` (the caller validates
    //      this before invoking).
    //   2. `read_volatile::<u8>` reads exactly one byte; the kernel
    //      page-faults that page in if it isn't already resident. A
    //      one-byte read is well-defined for any mapped page on every
    //      supported OS (POSIX `mmap` / Windows `MapViewOfFile`).
    //   3. The mapping cannot be remapped or shrunk while this loop
    //      runs: for RW / writable COW the caller holds the read lock;
    //      a read-only mapping is never remapped while `self` lives.
    //   4. `black_box` defeats LLVM dead-store elimination so the read
    //      is observable and actually triggers the fault.
    // Reference: https://doc.rust-lang.org/std/ptr/fn.read_volatile.html
    while off < end {
        unsafe {
            let byte = std::ptr::read_volatile(base.add(off));
            std::hint::black_box(byte);
        }
        off += page_sz;
    }
}

/// Read access to the mapped bytes, used by every read-side accessor.
///
/// For RW and writable COW mappings this holds a recursive read guard, so the
/// mapping cannot be remapped (by `resize`) or written while it lives,
/// and a thread that already holds a view does not deadlock behind a
/// queued writer. RO mappings are never remapped or written, so a
/// plain borrow is enough. Range checks against `len()` of this value
/// are checks against the mapping actually being accessed.
pub(crate) enum MapRead<'a> {
    /// RO mapping.
    Shared(&'a [u8]),
    /// RW / writable COW mapping, read-locked.
    Guarded(ReadGuard<'a, RawMmapMut>),
}

impl<'a> MapRead<'a> {
    /// Length of the mapping this access covers. Inherent, so it is
    /// used instead of `<[u8]>::len` through `Deref`: it does not form
    /// a reference to the whole mapping.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            MapRead::Shared(s) => s.len(),
            MapRead::Guarded(g) => g.len(),
        }
    }

    /// Base address of the mapping, without forming a slice reference.
    #[inline]
    pub(crate) fn base_ptr(&self) -> *const u8 {
        match self {
            MapRead::Shared(s) => s.as_ptr(),
            MapRead::Guarded(g) => RawMmapMut::as_ptr(g),
        }
    }

    /// Copy `dst.len()` bytes at mapping offset `start` into `dst`.
    /// The range must have been validated against `self.len()`. On RW and
    /// writable COW mappings bytes under a live atomic view are read with atomic
    /// loads.
    #[cfg(feature = "bytes")]
    pub(crate) fn copy_to(&self, views: &ViewRegistry, start: usize, dst: &mut [u8]) {
        match self {
            MapRead::Shared(s) => dst.copy_from_slice(&s[start..start + dst.len()]),
            // SAFETY: `copy_out` needs the mapping valid for
            // `[start, start + dst.len())` and a read guard held for the
            // call: the caller validated the range against `self.len()`,
            // and `g` is that read guard. Atomic views of this mapping
            // all register in `views` (see `crate::atomic`).
            MapRead::Guarded(g) => unsafe { views.copy_out(RawMmapMut::as_ptr(g), start, dst) },
        }
    }
}

impl std::ops::Deref for MapRead<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            MapRead::Shared(s) => s,
            MapRead::Guarded(g) => g,
        }
    }
}

impl MemoryMappedFile {
    /// Acquire read access to the current mapping. See [`MapRead`].
    #[inline]
    pub(crate) fn map_read(&self) -> MapRead<'_> {
        match &self.inner.map {
            MapVariant::Ro(m) => MapRead::Shared(m),
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => MapRead::Guarded(lock.read()),
        }
    }

    /// The lock of a writable (`ReadWrite` or writable `CopyOnWrite`)
    /// mapping, or `InvalidMode` for a read-only one: `msg` for
    /// `ReadOnly`, a pointer to the writable opt-in for `CopyOnWrite`.
    #[inline]
    pub(crate) fn write_lock(&self, msg: &'static str) -> Result<&MapLock<RawMmapMut>> {
        match self.inner.map.locked() {
            Some(lock) => Ok(lock),
            None => Err(self.not_writable(msg)),
        }
    }

    #[cold]
    fn not_writable(&self, msg: &'static str) -> MmapIoError {
        MmapIoError::InvalidMode(if self.inner.mode == MmapMode::CopyOnWrite {
            ERR_COW_READ_ONLY
        } else {
            msg
        })
    }

    /// Whether writes count toward `pending_bytes` and the flush
    /// policy: only shared (`ReadWrite`) mappings have anything to
    /// flush.
    #[inline]
    pub(crate) fn tracks_writes(&self) -> bool {
        matches!(self.inner.map, MapVariant::Rw(_))
    }

    /// The counter for bytes written without a write guard, or `None`
    /// for copy-on-write mappings, whose writes are never flushed. Under
    /// a write guard, [`WriteGuard::add_written`] is the cheaper one.
    #[inline]
    pub(crate) fn pending_counter(&self) -> Option<&AtomicU64> {
        if self.tracks_writes() {
            Some(&self.inner.written_unlocked)
        } else {
            None
        }
    }
}

/// Map `len` bytes of `file` read-write from offset 0. `file_len` is
/// the length the caller knows the file has (it just sized the file, or
/// read the length with the registry claim), so the OS is not asked
/// again. With `huge` set (and the `hugepages` feature on), also issue
/// the transparent huge page hint; see [`advise_huge_pages`].
fn map_file_rw(file: &File, len: usize, file_len: u64, huge: bool) -> Result<RawMmapMut> {
    // SAFETY: `RawMmapOptions::map_mut` requires that, while the
    // mapping lives, nobody modifies or truncates the mapped bytes
    // except through this mapping. Every caller holds the file's
    // registry claim with `Access::Write` (see `crate::registry`): a
    // checked claim means no other `MemoryMappedFile` maps the file in
    // this process, and none can be created while this one lives, except
    // through `allow_aliasing`, whose caller promised in an `unsafe` call
    // to rule out conflicting access; an unchecked claim carries that
    // same promise. Within the mapping, all access goes through the
    // `RwLock` in `MapVariant::Rw`, and `resize` replaces the mapping
    // only under its write lock. Other processes, and `std::fs` writes or
    // `set_len` on the file in this process, are not excluded; the caller
    // must rule them out (documented on `MemoryMappedFile` and in
    // `docs/SAFETY.md`). Callers pass a `file_len` no larger than the
    // file's current length (the size they just gave it, or the length
    // read with their claim, which nothing this crate controls can have
    // shortened since), as `assume_file_len` requires; the raw
    // layer still checks `len <= file_len`, so every mapped page is
    // backed by the file.
    // Contract: `crate::raw::RawMmapOptions::map_mut` (see `docs/SAFETY.md`, raw mapping layer).
    let map = unsafe {
        RawMmapOptions::new()
            .len(len)
            .assume_file_len(file_len)
            .map_mut(file)?
    };
    #[cfg(feature = "hugepages")]
    if huge {
        advise_huge_pages(&map);
    }
    #[cfg(not(feature = "hugepages"))]
    let _ = huge;
    Ok(map)
}

/// Build the state of a `CopyOnWrite` mapping of `file` (opened for
/// reading). Every copy-on-write constructor ends here.
///
/// Read-only (the default) maps the file read-only, the same mapping
/// 1.0 used for this mode: no write method can reach it, `as_slice_bytes`
/// may lend it out unguarded, and no commit charge is taken for private
/// copies. `writable` maps it privately (`map_copy`) behind the same
/// `RwLock` as `ReadWrite`.
#[cfg(feature = "cow")]
fn cow_inner(path: PathBuf, file: File, len: u64, writable: bool, claim: Claim) -> Result<Inner> {
    if len == 0 {
        return Err(invalid_input(ERR_ZERO_LENGTH_FILE));
    }
    let map_len = usize::try_from(len).map_err(|_| {
        MmapIoError::ResizeFailed(format!("File length {len} does not fit in usize"))
    })?;
    let mut opts = RawMmapOptions::new();
    opts.len(map_len);
    let map = if writable {
        // SAFETY: `RawMmapOptions::map_copy` requires that nobody else
        // modifies or truncates the file while the mapping lives: pages
        // this mapping has not written yet still show the file. The
        // caller's registry claim (`Access::Read`) excludes, within this
        // process, every read-write `MemoryMappedFile` of the file (see
        // `map_ro_inner`); other processes and `std::fs` writes are the
        // caller's to rule out (`docs/SAFETY.md`). Writes through the
        // mapping go to private pages (MAP_PRIVATE / PAGE_WRITECOPY) and
        // never reach the file or any other mapping, and within the
        // process every access goes through the `RwLock` in
        // `MapVariant::Cow`, exactly as for `Rw`. `len` (= `map_len`) is
        // the file length read with the claim, no larger than the file's
        // current length (see `map_ro_inner`), so the window lies inside
        // the file.
        // Contract: `crate::raw::RawMmapOptions::map_copy` (see `docs/SAFETY.md`, raw mapping layer).
        MapVariant::Cow(MapLock::new(unsafe {
            opts.assume_file_len(len).map_copy(&file)?
        }))
    } else {
        // SAFETY: same contract and justification as `map_ro_inner`. The
        // mapping is read-only and lives in `MapVariant::Ro`, which no
        // write path accepts, so no `&mut [u8]` ever points into it.
        // `len` (= `map_len`) is the file length read with the claim, no
        // larger than the file's current length (see `map_ro_inner`), so
        // the window lies inside the file.
        // Contract: `crate::raw::RawMmapOptions::map` (see `docs/SAFETY.md`, raw mapping layer).
        MapVariant::Ro(unsafe { opts.assume_file_len(len).map(&file)? })
    };
    // Nothing to flush: the file is never written through the mapping.
    Ok(Inner::new(
        path,
        file,
        MmapMode::CopyOnWrite,
        len,
        map,
        claim,
    ))
}

/// Hint the kernel to back `map` with transparent huge pages.
///
/// Linux only: issues `madvise(MADV_HUGEPAGE)` over the whole mapping.
/// This is a hint, not a request that can fail the mapping. For
/// file-backed mappings the kernel honors it only where the page cache
/// of that filesystem can use huge pages (for example tmpfs or shmem
/// mounted with `huge=`); on most disk filesystems the mapping stays
/// on base pages. `MAP_HUGETLB` is not used: it needs a hugetlbfs file.
/// Elsewhere this does nothing. Failures are logged at debug level.
#[cfg(feature = "hugepages")]
pub(crate) fn advise_huge_pages(map: &RawMmapMut) {
    #[cfg(target_os = "linux")]
    {
        if map.is_empty() {
            return;
        }
        // SAFETY: `madvise(addr, len, MADV_HUGEPAGE)` requires `addr`
        // page-aligned and `[addr, addr + len)` inside a mapping of
        // this process. `map.as_ptr()` is the base of a mapping that
        // starts at file offset 0, which `mmap(2)` page-aligns, and
        // `map.len()` is that mapping's length; `map` is borrowed for
        // the duration of the call, so the range stays mapped.
        // MADV_HUGEPAGE only changes the kernel's page-size policy for
        // the range; it does not read or write the contents.
        // Reference: https://man7.org/linux/man-pages/man2/madvise.2.html
        let ret = unsafe {
            libc::madvise(
                map.as_ptr() as *mut libc::c_void,
                map.len(),
                libc::MADV_HUGEPAGE,
            )
        };
        if ret == 0 {
            log::debug!("madvise(MADV_HUGEPAGE) accepted for {} bytes", map.len());
        } else {
            log::debug!(
                "madvise(MADV_HUGEPAGE) failed: {}; using base pages",
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = map;
    }
}

#[cfg(feature = "cow")]
impl MemoryMappedFile {
    /// Open an existing file and memory-map it in copy-on-write mode.
    ///
    /// The file only needs read permission. The mapping is read-only
    /// through the safe API, exactly as in 1.0: every write method
    /// ([`update_region`](Self::update_region),
    /// [`as_slice_mut`](Self::as_slice_mut), `chunks_mut`, segment
    /// writes, atomic views, [`as_mut_ptr`](Self::as_mut_ptr)) returns
    /// [`MmapIoError::InvalidMode`], [`as_slice_bytes`](Self::as_slice_bytes)
    /// lends the bytes out directly, [`flush`](Self::flush) and
    /// [`flush_range`](Self::flush_range) are `Ok` no-ops, and
    /// [`resize`](Self::resize) returns `InvalidMode`.
    ///
    /// For private writes that never reach the file, use
    /// [`open_cow_writable`](Self::open_cow_writable) (or the
    /// builder's [`cow_writable`](MemoryMappedFileBuilder::cow_writable)).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] if the file cannot be opened or mapped,
    /// and with `ErrorKind::InvalidInput` if the file is zero-length
    /// (`ResizeFailed` before 1.2.0).
    /// Returns [`MmapIoError::InvalidMode`] if a `ReadWrite` mapping of
    /// the file exists in this process (since 1.2.0).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::{MemoryMappedFile, MmapIoError};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let path = dir.path().join("cow.bin");
    /// std::fs::write(&path, b"original")?;
    ///
    /// let cow = MemoryMappedFile::open_cow(&path)?;
    /// assert!(!cow.is_cow_writable());
    /// assert_eq!(cow.as_slice_bytes(0, 4)?, b"orig");
    /// assert!(matches!(cow.update_region(0, b"EDIT"), Err(MmapIoError::InvalidMode(_))));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open_cow<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let file = OpenOptions::new().read(true).open(path_ref)?;
        let (claim, len) = claim_file(&file, Access::Read, true)?;
        Ok(Self::from_inner(cow_inner(
            path_ref.to_path_buf(),
            file,
            len,
            false,
            claim,
        )?))
    }

    /// Open an existing file and memory-map it copy-on-write with
    /// private writes enabled. Since 1.1.0; the same as
    /// `builder(path).mode(MmapMode::CopyOnWrite).cow_writable(true).open()`.
    ///
    /// The file only needs read permission. The mapping is private
    /// (`MAP_PRIVATE` / `PAGE_WRITECOPY`): every write method works on
    /// it ([`update_region`](Self::update_region),
    /// [`as_slice_mut`](Self::as_slice_mut), `chunks_mut`, segment
    /// writes, atomic views, [`as_mut_ptr`](Self::as_mut_ptr)), each
    /// written page is copied on first write, and the changes are
    /// visible through this mapping (and its clones) only. They never
    /// reach the file, and they are lost when the mapping is dropped.
    /// [`flush`](Self::flush) and [`flush_range`](Self::flush_range) are
    /// `Ok` no-ops, [`pending_bytes`](Self::pending_bytes) stays 0,
    /// [`resize`](Self::resize) returns [`MmapIoError::InvalidMode`],
    /// and so does [`as_slice_bytes`](Self::as_slice_bytes), whose
    /// unguarded `&[u8]` could not keep writers out (use
    /// [`as_slice`](Self::as_slice)).
    ///
    /// Locking works as for `ReadWrite`: a live read view blocks the
    /// write methods, and a write on the thread that holds a view
    /// deadlocks (use the `try_` methods to avoid that). On Linux,
    /// `advise(.., MmapAdvice::DontNeed)` discards the private copies
    /// and so also takes the write lock.
    ///
    /// Pages not yet written may still show later changes made to the
    /// file by others (POSIX leaves this unspecified; Windows shows
    /// them), the same caveat as any mapping of a shared file. On
    /// Windows a private mapping is charged against the system commit
    /// limit for its whole length, since every page may be copied.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] if the file cannot be opened or mapped,
    /// and with `ErrorKind::InvalidInput` if the file is zero-length
    /// (`ResizeFailed` before 1.2.0).
    /// Returns [`MmapIoError::InvalidMode`] if a `ReadWrite` mapping of
    /// the file exists in this process (since 1.2.0).
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let path = dir.path().join("cow.bin");
    /// std::fs::write(&path, b"original")?;
    ///
    /// let cow = MemoryMappedFile::open_cow_writable(&path)?;
    /// assert!(cow.is_cow_writable());
    /// cow.update_region(0, b"EDIT")?;
    /// assert_eq!(&*cow.as_slice(0, 8)?, b"EDITinal");
    /// cow.flush()?; // no-op: private pages are never written back
    /// assert_eq!(std::fs::read(&path)?, b"original");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open_cow_writable<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let file = OpenOptions::new().read(true).open(path_ref)?;
        let (claim, len) = claim_file(&file, Access::Read, true)?;
        Ok(Self::from_inner(cow_inner(
            path_ref.to_path_buf(),
            file,
            len,
            true,
            claim,
        )?))
    }
}

impl MemoryMappedFile {
    /// Whether this is a copy-on-write mapping opened with private
    /// writes enabled ([`MmapMode::CopyOnWrite`] through
    /// `open_cow_writable` or the builder's `cow_writable(true)`).
    /// Since 1.1.0.
    ///
    /// `false` for `ReadOnly` and `ReadWrite` mappings and for the
    /// default, read-only copy-on-write mappings.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let rw = MemoryMappedFile::create_rw(dir.path().join("a.bin"), 64)?;
    /// assert!(!rw.is_cow_writable());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn is_cow_writable(&self) -> bool {
        matches!(self.inner.map, MapVariant::Cow(_))
    }
}

impl MemoryMappedFile {
    /// Add `bytes` to the pending-bytes counter without evaluating the
    /// flush policy. Used by write paths that cannot flush at the
    /// point of the write (guards being dropped, closures returning).
    /// Copy-on-write writes are not counted: they are never flushed.
    pub(crate) fn record_write(&self, bytes: u64) {
        if let Some(pending) = self.pending_counter() {
            pending.fetch_add(bytes, Ordering::AcqRel);
        }
    }

    /// Run the flush policy after an `update_region`, whose bytes are
    /// counted already. Called after the write lock has been released. A
    /// no-op on copy-on-write mappings.
    #[inline]
    fn apply_flush_policy(&self) -> Result<()> {
        if self.policy_wants_flush() {
            self.flush()
        } else {
            Ok(())
        }
    }

    /// Whether the flush policy asks for a flush now, after one
    /// `update_region` (which this counts, for `EveryWrites`). Always
    /// `false` on copy-on-write mappings, which have nothing to flush.
    #[inline]
    fn policy_wants_flush(&self) -> bool {
        // The policies that never flush here are checked inline, the
        // others out of line: that keeps `update_region` small enough to
        // inline into its callers.
        !matches!(
            self.inner.flush_policy,
            FlushPolicy::Never | FlushPolicy::EveryMillis(_)
        ) && self.counting_policy_wants_flush()
    }

    fn counting_policy_wants_flush(&self) -> bool {
        if !self.tracks_writes() {
            return false;
        }
        match self.inner.flush_policy {
            // EveryMillis flushes from its background thread, which
            // checks `pending_bytes()`.
            FlushPolicy::Never | FlushPolicy::EveryMillis(_) => false,
            // Deprecated alias of `Never`; still has to behave like it.
            #[allow(deprecated)]
            FlushPolicy::Manual => false,
            FlushPolicy::Always => true,
            FlushPolicy::EveryBytes(n) => n > 0 && self.pending_bytes() >= n as u64,
            // Only this policy reads the write count, so only it pays
            // for an atomic update on every write.
            FlushPolicy::EveryWrites(w) => {
                let writes = self
                    .inner
                    .writes_since_last_flush
                    .fetch_add(1, Ordering::AcqRel)
                    .saturating_add(1);
                w > 0 && writes >= w as u64
            }
        }
    }

    /// Return the mapping length (cached). Same value as
    /// [`len`](Self::len); kept for API compatibility. Deprecated since
    /// 1.3.0: call `len()`, which returns the same value without a
    /// `Result`.
    ///
    /// The value can be stale by the time the caller uses it if
    /// another thread calls [`resize`](Self::resize) concurrently.
    /// Every accessor in this crate re-validates its range under the
    /// mapping lock, so passing a stale length to them yields
    /// `OutOfBounds` rather than an out-of-range access.
    ///
    /// # Errors
    ///
    /// Never returns an error; the `Result` is kept for API
    /// compatibility.
    #[deprecated(
        since = "1.3.0",
        note = "same value as `len()`, which returns it without a `Result`. Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
    )]
    pub fn current_len(&self) -> Result<u64> {
        Ok(self.len())
    }

    /// Read bytes from the mapping into the provided buffer starting at `offset`.
    /// Length is `buf.len()`; performs bounds checks. An empty `buf`
    /// is accepted at any offset.
    ///
    /// The range may overlap live atomic views: those bytes are read
    /// with atomic loads of the view's element size, so the copy never
    /// races with concurrent atomic stores (each element is copied
    /// whole, but the buffer as a whole is not one atomic snapshot).
    ///
    /// # Performance
    ///
    /// - **Time Complexity**: O(n) where n is buf.len()
    /// - **Memory Usage**: Uses provided buffer, no additional allocation
    /// - **Cache Behavior**: Sequential access pattern is cache-friendly
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if range exceeds file bounds.
    #[inline]
    pub fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        match &self.inner.map {
            // Read-only: a bounds check and a copy, inline so a small
            // fixed-size `buf` compiles to plain loads.
            MapVariant::Ro(m) => {
                let (start, end) = slice_range(offset, buf.len() as u64, m.len() as u64)?;
                buf.copy_from_slice(&m[start..end]);
                Ok(())
            }
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => {
                self.read_into_locked(lock, offset, buf)
            }
        }
    }

    /// [`read_into`](Self::read_into) on a writable mapping; see
    /// `as_slice_locked` for why it is out of line.
    fn read_into_locked(
        &self,
        lock: &MapLock<RawMmapMut>,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<()> {
        let word = views::copy_word(offset, buf.len() as u64);
        let guard = lock.read_with(word);
        let (start, _end) = slice_range(offset, buf.len() as u64, RawMmapMut::len(&guard) as u64)?;
        // SAFETY: the range was checked against the length of the mapping
        // `guard` protects, `guard` is held for the call, and every atomic
        // view of this mapping registers in `views` (see `crate::atomic`).
        unsafe {
            self.inner
                .views
                .copy_under(&guard, word, RawMmapMut::as_ptr(&guard), start, buf);
        }
        Ok(())
    }

    /// Copy bytes into `buf` like [`read_into`](Self::read_into), but let
    /// the operating system read them from the file instead of touching the
    /// mapping. Since 1.5.0.
    ///
    /// Use it where the storage may fail. If a page of a mapping cannot be
    /// read (a bad sector, a lost network share, a file another program made
    /// shorter), touching it kills the process with `SIGBUS` or
    /// `EXCEPTION_IN_PAGE_ERROR`; this call returns an error. It protects
    /// only what it reads itself: [`as_slice`](Self::as_slice) and
    /// `read_into` on the same range can still crash. The system reads in
    /// larger pieces, so healthy bytes close to the damage may fail as well.
    ///
    /// On Linux, macOS and Windows with a local file, the bytes are the same
    /// ones `read_into` returns, including writes through this mapping that
    /// are not flushed yet. That does not hold for a file opened for
    /// unbuffered I/O (`O_DIRECT`, `FILE_FLAG_NO_BUFFERING`) and passed to
    /// [`from_file`](Self::from_file), and network file systems may not keep
    /// the two in step.
    ///
    /// Bytes under a live atomic view may be copied while another thread
    /// stores to them, so an element can be read half old and half new.
    ///
    /// # Performance
    ///
    /// One system call per read: about 0.4 us on top of `read_into` on Linux
    /// and 5 to 9 us on Windows (cached file, AMD Ryzen 9 9950X3D). On a writable mapping it holds the read lock like any
    /// other read, and writers wait until the disk has answered.
    ///
    /// On Windows the call moves the cursor of the file handle, which
    /// matters only if you use that handle yourself (after
    /// [`unmap`](Self::unmap), for example).
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::OutOfBounds` if the range exceeds the mapping.
    /// Returns `MmapIoError::Io` with the system's error if the file cannot
    /// be read, and with `UnexpectedEof` if it is now shorter than the
    /// mapping. `buf` may then hold part of the data.
    /// Returns `MmapIoError::InvalidMode` on a writable copy-on-write
    /// mapping, whose private changes are not in the file.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("archive.bin");
    /// # std::fs::write(&path, [7; 8192])?;
    /// use mmap_io::{MemoryMappedFile, MmapIoError};
    ///
    /// let map = MemoryMappedFile::open_ro(&path)?;
    /// let mut block = [0; 4096];
    /// match map.read_from_file(4096, &mut block) {
    ///     Ok(()) => assert_eq!(block[0], 7),
    ///     Err(MmapIoError::Io(e)) => eprintln!("this block is damaged: {e}"),
    ///     Err(e) => return Err(e.into()),
    /// }
    /// # Ok(()) }
    /// ```
    pub fn read_from_file(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        // Held during the read, so that no write is seen half done and
        // `resize` cannot cut the file meanwhile.
        let _guard;
        let len = match &self.inner.map {
            MapVariant::Ro(m) => m.len(),
            // Only writable copy-on-write mappings are this variant.
            MapVariant::Cow(_) => {
                return Err(MmapIoError::InvalidMode(
                    "read_from_file on a writable copy-on-write mapping: its changes are not in the file",
                ));
            }
            MapVariant::Rw(lock) => {
                let guard = lock.read();
                let len = guard.len();
                _guard = guard;
                len
            }
        };
        if buf.is_empty() {
            return Ok(());
        }
        slice_range(offset, buf.len() as u64, len as u64)?;
        read_exact_at(&self.inner.file, buf, offset)?;
        Ok(())
    }
}

// Hugepage runtime introspection (1.0.0).
//
// The hugepages builder flag is a request; the kernel decides what to
// actually back the mapping with. `is_hugepage_backed` answers the
// question after the fact, by inspecting `/proc/self/smaps` on Linux.
impl MemoryMappedFile {
    /// Report whether the kernel currently backs this mapping with
    /// huge pages.
    ///
    /// Returns:
    /// - `Some(true)` if any portion of the mapping is backed by huge
    ///   pages (transparent or explicit HugeTLB).
    /// - `Some(false)` if the mapping is backed by regular pages only.
    /// - `None` on platforms without a queryable hugepage status
    ///   (everything except Linux at present), or if the status could
    ///   not be determined (e.g. `/proc/self/smaps` unreadable, no
    ///   matching entry found).
    ///
    /// On Linux, this parses `/proc/self/smaps` and inspects the
    /// entries that cover the mapping: `AnonHugePages`,
    /// `ShmemPmdMapped` (tmpfs and shmem files), `FilePmdMapped` (other
    /// files), `Private_Hugetlb` and `Shared_Hugetlb`. Any non-zero
    /// value yields `Some(true)`. Before 1.4.0 the two `PmdMapped`
    /// fields were not read, so a file on a tmpfs with huge pages
    /// reported `Some(false)`.
    ///
    /// # Notes
    ///
    /// Treat `None` as "unknown", not as "definitely regular pages".
    /// The result reflects state at the moment of the call; the kernel
    /// may promote or demote pages over time (Transparent Huge Pages).
    #[must_use]
    pub fn is_hugepage_backed(&self) -> Option<bool> {
        #[cfg(target_os = "linux")]
        {
            let (base, len) = self.addr_range();
            smaps_hugepage_lookup(base, len)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    /// Return the base address and length of the mapping. The lock
    /// (for RW) is released before the address is returned; the address
    /// remains the kernel-reported base for the mapping's current
    /// generation. If a concurrent `resize` runs between this call and
    /// any subsequent address-keyed lookup, the lookup may not find the
    /// mapping. Callers must treat that as "unknown".
    #[cfg(target_os = "linux")]
    fn addr_range(&self) -> (usize, usize) {
        let map = self.map_read();
        (map.base_ptr() as usize, map.len())
    }
}

/// Whether huge pages back any part of `[base, base + len)`, from
/// `/proc/self/smaps`; `None` if that cannot be told.
#[cfg(target_os = "linux")]
pub(crate) fn smaps_hugepage_lookup(base: usize, len: usize) -> Option<bool> {
    let file = std::fs::File::open("/proc/self/smaps").ok()?;
    smaps_hugepage_status(std::io::BufReader::new(file), base, len)
}

/// The `smaps` fields that count huge pages: transparent ones of
/// anonymous memory, of tmpfs and shmem files, and of other files, and
/// hugetlbfs pages.
#[cfg(any(target_os = "linux", test))]
const SMAPS_HUGE_FIELDS: &[&str] = &[
    "AnonHugePages:",
    "ShmemPmdMapped:",
    "FilePmdMapped:",
    "Private_Hugetlb:",
    "Shared_Hugetlb:",
];

/// [`smaps_hugepage_lookup`] on the text of an `smaps` file. The kernel
/// splits a mapping into several entries when `madvise` or `mlock` treats
/// a part of it differently, so every entry in the range counts.
#[cfg(any(target_os = "linux", test))]
fn smaps_hugepage_status(smaps: impl std::io::BufRead, base: usize, len: usize) -> Option<bool> {
    let end = base.saturating_add(len);
    let mut found = None;
    let mut in_range = false;
    for line in smaps.lines() {
        let line = line.ok()?;
        if let Some((lo, hi)) = parse_smaps_range(&line) {
            in_range = lo < end && base < hi;
            if in_range {
                found = Some(false);
            }
        } else if in_range
            && parse_smaps_kb_field(&line, SMAPS_HUGE_FIELDS).is_some_and(|kb| kb > 0)
        {
            return Some(true);
        }
    }
    found
}

#[cfg(any(target_os = "linux", test))]
fn parse_smaps_range(line: &str) -> Option<(usize, usize)> {
    // Range header lines look like:
    //   7f1234567000-7f1234578000 rw-s 00000000 00:00 0
    // and are distinguished from stat lines by the leading hex range.
    let first = line.split_whitespace().next()?;
    let (lo_s, hi_s) = first.split_once('-')?;
    let lo = usize::from_str_radix(lo_s, 16).ok()?;
    let hi = usize::from_str_radix(hi_s, 16).ok()?;
    Some((lo, hi))
}

#[cfg(any(target_os = "linux", test))]
fn parse_smaps_kb_field(line: &str, prefixes: &[&str]) -> Option<u64> {
    for p in prefixes {
        if let Some(rest) = line.strip_prefix(p) {
            // rest looks like "       128 kB"
            let num = rest.split_whitespace().next()?;
            return num.parse::<u64>().ok();
        }
    }
    None
}

/// The builder's huge-page request (always `false` without the
/// `hugepages` feature).
fn builder_huge_pages(builder: &MemoryMappedFileBuilder) -> bool {
    #[cfg(feature = "hugepages")]
    {
        builder.huge_pages
    }
    #[cfg(not(feature = "hugepages"))]
    {
        let _ = builder;
        false
    }
}

/// Builder for MemoryMappedFile construction with options.
pub struct MemoryMappedFileBuilder {
    path: PathBuf,
    size: Option<u64>,
    mode: Option<MmapMode>,
    flush_policy: FlushPolicy,
    touch_hint: TouchHint,
    #[cfg(feature = "hugepages")]
    huge_pages: bool,
    #[cfg(feature = "cow")]
    cow_writable: bool,
    sparse: bool,
    allow_aliasing: bool,
}

impl MemoryMappedFileBuilder {
    /// Specify the size (required for create/ReadWrite new files).
    pub fn size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    /// Specify the mode (ReadOnly, ReadWrite, CopyOnWrite).
    pub fn mode(mut self, mode: MmapMode) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Specify the flush policy.
    pub fn flush_policy(mut self, policy: FlushPolicy) -> Self {
        self.flush_policy = policy;
        self
    }

    /// Specify when to touch (prewarm) memory pages.
    pub fn touch_hint(mut self, hint: TouchHint) -> Self {
        self.touch_hint = hint;
        self
    }

    /// Ask for transparent huge pages on `ReadWrite` mappings.
    ///
    /// On Linux the mapping gets a `madvise(MADV_HUGEPAGE)` hint after
    /// it is created (and again after every `resize`). The kernel
    /// decides whether to use huge pages; for files on most disk
    /// filesystems it will not, while tmpfs/shmem mounted with
    /// `huge=` can. `MAP_HUGETLB` is not attempted, and nothing is
    /// pre-faulted. On macOS and Windows the flag has no effect. Use
    /// [`MemoryMappedFile::is_hugepage_backed`] to see what the kernel
    /// actually did. Ignored for `ReadOnly` and `CopyOnWrite`.
    #[cfg(feature = "hugepages")]
    pub fn huge_pages(mut self, enable: bool) -> Self {
        self.huge_pages = enable;
        self
    }

    /// Enable private writes on a `CopyOnWrite` mapping. Since 1.1.0;
    /// off by default.
    ///
    /// Without it a `CopyOnWrite` mapping is read-only through the
    /// safe API, as in 1.0. With it the file is mapped privately and
    /// every write method works, with the changes visible through this
    /// mapping only and never written to the file; see
    /// [`MemoryMappedFile::open_cow_writable`] for the full behavior.
    /// Ignored for `ReadOnly` and `ReadWrite`, like `huge_pages` is
    /// for the modes it does not apply to; check
    /// [`MemoryMappedFile::is_cow_writable`] on the result if in doubt.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::{MemoryMappedFile, MmapMode};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let path = dir.path().join("cow.bin");
    /// std::fs::write(&path, b"original")?;
    ///
    /// let cow = MemoryMappedFile::builder(&path)
    ///     .mode(MmapMode::CopyOnWrite)
    ///     .cow_writable(true)
    ///     .open()?;
    /// assert!(cow.is_cow_writable());
    /// cow.update_region(0, b"EDIT")?;
    /// assert_eq!(std::fs::read(&path)?, b"original");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "cow")]
    pub fn cow_writable(mut self, enabled: bool) -> Self {
        self.cow_writable = enabled;
        self
    }

    /// Keep new file space sparse instead of reserving disk blocks for
    /// it. Since 1.2.0; off by default. Applies to `ReadWrite`
    /// mappings: to the file sized by `create`, `create_new` and
    /// `open_or_create`, and to every later [`resize`](MemoryMappedFile::resize)
    /// that grows the mapping.
    ///
    /// By default the crate reserves the disk blocks for new space
    /// (`fallocate` on Linux and Android, `F_PREALLOCATE` on macOS), so
    /// a full disk is reported as an `ENOSPC` error when the file is
    /// created or grown. With `sparse(true)` the space is only
    /// allocated when a page is first written, which lets a file be
    /// sized far beyond the free disk space, at a cost: on Linux and
    /// macOS a write through the mapping into a page without a disk
    /// block raises `SIGBUS` and kills the process when the file system
    /// is full, because a page fault cannot return an error. Use it only
    /// when the disk cannot fill up, or when that crash is acceptable.
    ///
    /// No effect on Windows, where NTFS allocates the whole length of a
    /// file that is not marked sparse when it is extended.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let dir = tempfile::tempdir()?;
    /// let mmap = MemoryMappedFile::builder(dir.path().join("index.bin"))
    ///     .size(1 << 20)
    ///     .sparse(true)
    ///     .create()?;
    /// assert_eq!(mmap.len(), 1 << 20);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn sparse(mut self, enabled: bool) -> Self {
        self.sparse = enabled;
        self
    }

    /// Skip the check that keeps a second `MemoryMappedFile` of the same
    /// file from changing or truncating the bytes behind this mapping's
    /// borrows, and the other way round. Since 1.2.0.
    ///
    /// Every mapping made by this crate is recorded in a process-wide
    /// registry, keyed by the file's identity. Without this call the
    /// terminal methods refuse, with [`MmapIoError::InvalidMode`], a
    /// mapping that conflicts with one that already exists: a
    /// `ReadWrite` mapping while any other mapping of the file exists,
    /// and a `ReadOnly` or `CopyOnWrite` mapping while a `ReadWrite` one
    /// exists. `create` also refuses to truncate a mapped file, and
    /// [`resize`](MemoryMappedFile::resize) refuses to shrink a file that
    /// another mapping still maps. With this call none of that is
    /// checked for the mapping being built (it is still recorded, so
    /// later checked opens see it).
    ///
    /// Prefer cloning one handle: clones share one lock and one view
    /// registry and are always sound.
    ///
    /// # Safety
    ///
    /// For as long as any borrow handed out by the resulting mapping is
    /// alive ([`MappedSlice`], [`MappedSliceMut`], iterator items,
    /// segments, atomic views, the [`MmapReader`] buffer, or a slice
    /// from `as_slice_bytes`), and for as long as any borrow handed out
    /// by another mapping of the same file is alive, the caller must
    /// ensure that no other mapping or writer modifies those bytes or
    /// truncates the file under them. That includes other
    /// `MemoryMappedFile`s of the file in this process (their
    /// `update_region`, `as_slice_mut`, `resize`, and the free functions
    /// `write_mmap` and `create_mmap`), `std::fs` writes and `set_len`
    /// on the file, and other processes. Changing the bytes behind a
    /// live `&[u8]` is undefined behaviour; truncating the file under a
    /// live borrow raises `SIGBUS` on Unix.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::{MemoryMappedFile, MmapMode};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let path = dir.path().join("shared.bin");
    /// let writer = MemoryMappedFile::create_rw(&path, 4096)?;
    /// // A checked second mapping is refused while the writer lives.
    /// assert!(MemoryMappedFile::open_ro(&path).is_err());
    /// // SAFETY: `reader` hands out no borrow while `writer` writes, and
    /// // `writer` writes only after `reader` is dropped.
    /// let reader = unsafe {
    ///     MemoryMappedFile::builder(&path)
    ///         .mode(MmapMode::ReadOnly)
    ///         .allow_aliasing()
    /// }
    /// .open()?;
    /// let mut header = [0u8; 4];
    /// reader.read_into(0, &mut header)?;
    /// drop(reader);
    /// writer.update_region(0, b"done")?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub unsafe fn allow_aliasing(mut self) -> Self {
        self.allow_aliasing = true;
        self
    }

    /// Whether the registry checks conflicts for this builder.
    fn checked(&self) -> bool {
        !self.allow_aliasing
    }

    /// Create a new mapping; for ReadWrite requires size for creation.
    ///
    /// For `ReadWrite` (the default mode here) the file is created or
    /// truncated to `size`, with disk space reserved unless
    /// [`sparse(true)`](Self::sparse) (see
    /// [`MemoryMappedFile::create_rw`]). A file another
    /// `MemoryMappedFile` in this process maps is refused and left
    /// untouched (see [`allow_aliasing`](Self::allow_aliasing)). For
    /// `ReadOnly` and `CopyOnWrite` the file must already exist and is
    /// opened as-is.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] with `ErrorKind::InvalidInput` if
    /// size is missing for a `ReadWrite` create (`ResizeFailed` before
    /// 1.2.0), and [`MmapIoError::ResizeFailed`] if it is zero or exceeds
    /// the maximum safe size.
    /// Returns [`MmapIoError::InvalidMode`] if the requested mode is
    /// `CopyOnWrite` without the `cow` feature enabled, or if another
    /// mapping of the file conflicts (since 1.2.0).
    /// Returns [`MmapIoError::Io`] if file creation, the disk
    /// reservation, or mapping fails.
    pub fn create(self) -> Result<MemoryMappedFile> {
        let mode = self.mode.unwrap_or(MmapMode::ReadWrite);
        match mode {
            MmapMode::ReadWrite => {
                let size = validated_create_size(self.size)?;
                let path = self.path.clone();
                let new = NewFile::create_truncated(&path, size, self.sparse, self.checked())?;
                let NewFile {
                    file,
                    claim,
                    created,
                } = new;
                match self.finish_rw(file, size, claim) {
                    Ok(mmap) => Ok(mmap),
                    Err(e) => {
                        if created {
                            let _ = std::fs::remove_file(&path);
                        }
                        Err(e)
                    }
                }
            }
            MmapMode::ReadOnly | MmapMode::CopyOnWrite => self.open_existing(mode),
        }
    }

    /// Like [`create`](Self::create), but fail if the file already
    /// exists instead of truncating it. Since 1.1.0.
    ///
    /// The file is created with an exclusive create (`O_CREAT | O_EXCL`
    /// on Unix, `CREATE_NEW` on Windows), so of several threads or
    /// processes racing to create the same path exactly one succeeds
    /// and nobody's data is truncated. The new file is sized to
    /// `size` (with disk space reserved unless
    /// [`sparse(true)`](Self::sparse)) and mapped `ReadWrite` with every
    /// builder option applied (flush policy including the `EveryMillis`
    /// flusher, touch hint, huge pages), exactly as `create` does.
    ///
    /// The mode must be `ReadWrite` (the default); a new, empty file
    /// cannot be opened read-only or copy-on-write. Size and mode are
    /// checked before anything touches the filesystem. If sizing or
    /// mapping the new file fails, the file is removed again (best
    /// effort) so no half-created file is left behind.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] with `ErrorKind::AlreadyExists` if
    /// the path exists (the existing file is left untouched).
    /// Returns [`MmapIoError::Io`] with `ErrorKind::InvalidInput` if
    /// `size` was not set (`ResizeFailed` before 1.2.0), and
    /// [`MmapIoError::ResizeFailed`] if it is zero or exceeds the
    /// maximum safe size.
    /// Returns [`MmapIoError::InvalidMode`] if the mode is not
    /// `ReadWrite`.
    /// Returns [`MmapIoError::Io`] if creating, sizing, or mapping the
    /// file fails for another reason.
    ///
    /// # Example
    ///
    /// ```
    /// use mmap_io::{MemoryMappedFile, MmapIoError};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let path = dir.path().join("fresh.bin");
    /// let mmap = MemoryMappedFile::builder(&path).size(4096).create_new()?;
    /// assert_eq!(mmap.len(), 4096);
    ///
    /// // A second create_new on the same path refuses to truncate it.
    /// let err = MemoryMappedFile::builder(&path).size(4096).create_new().unwrap_err();
    /// assert!(matches!(err, MmapIoError::Io(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn create_new(self) -> Result<MemoryMappedFile> {
        let mode = self.mode.unwrap_or(MmapMode::ReadWrite);
        if mode != MmapMode::ReadWrite {
            return Err(MmapIoError::InvalidMode(
                "create_new creates a new ReadWrite mapping; open existing files with open()",
            ));
        }
        let size = validated_create_size(self.size)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&self.path)?;
        let path = self.path.clone();
        let (file, claim, len) = claim_created(file, &path, self.checked())?;
        if len != 0 {
            // Another mapping opened the new file, filled it and is gone
            // again. That call was the one to create it.
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        let result = match extend_file(&file, 0, size, self.sparse) {
            Ok(()) => self.finish_rw(file, size, claim),
            Err(e) => {
                // Released while the file is still open (see
                // `Inner::claim`), and the file closed before the
                // removal below.
                drop(claim);
                drop(file);
                Err(e.into())
            }
        };
        if result.is_err() {
            // We created the file exclusively a moment ago, and it was
            // still empty when we claimed it: remove it rather than leave
            // a stray file. The
            // handle is closed by now (Windows cannot delete open files).
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// Open an existing file with provided mode (size ignored).
    ///
    /// The mode defaults to `ReadOnly`. For `ReadWrite`, the
    /// configured `flush_policy` (including the `EveryMillis`
    /// background flusher), `touch_hint`, and `huge_pages` apply
    /// exactly as they do for [`create`](Self::create). For
    /// `CopyOnWrite`, `cow_writable` (feature `cow`) decides whether the
    /// mapping accepts private writes. A mapping that conflicts with
    /// another `MemoryMappedFile` of the file in this process is refused
    /// (see [`allow_aliasing`](Self::allow_aliasing)).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::InvalidMode`] if `CopyOnWrite` was
    /// requested without the `cow` feature, or if another mapping of the
    /// file conflicts (since 1.2.0).
    /// Returns [`MmapIoError::Io`] if the file cannot be opened or
    /// mapped, and with `ErrorKind::InvalidInput` if the file is
    /// zero-length on the `ReadWrite` or `CopyOnWrite` paths
    /// (`ResizeFailed` before 1.2.0).
    pub fn open(self) -> Result<MemoryMappedFile> {
        let mode = self.mode.unwrap_or(MmapMode::ReadOnly);
        self.open_existing(mode)
    }

    /// Terminal builder method that opens the file if it exists, or
    /// creates it (using the builder's configured size) if it does
    /// not. The mode defaults to `ReadWrite`.
    ///
    /// For `ReadWrite` the file is never truncated: a non-empty
    /// existing file is mapped at its current length (`size` is
    /// ignored), and a missing or zero-length file is created or
    /// extended to `size`, with disk space reserved unless
    /// [`sparse(true)`](Self::sparse). Creation uses an exclusive
    /// create, so two processes racing to create the same path cannot
    /// truncate each other's data. The configured `flush_policy`,
    /// `touch_hint`, and `huge_pages` apply on both paths. For
    /// `ReadOnly` and `CopyOnWrite` this is the same as
    /// [`open`](Self::open).
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::Io`] with `ErrorKind::InvalidInput` if the
    /// file has to be created or extended and `.size()` was not set
    /// (`ResizeFailed` before 1.2.0), and [`MmapIoError::ResizeFailed`]
    /// if it was set to zero.
    /// Returns [`MmapIoError::InvalidMode`] if another mapping of the
    /// file conflicts (since 1.2.0).
    /// Returns [`MmapIoError::Io`] if the open or create call fails.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::{MemoryMappedFile, MmapMode};
    /// use mmap_io::flush::FlushPolicy;
    ///
    /// let mmap = MemoryMappedFile::builder("data.bin")
    ///     .mode(MmapMode::ReadWrite)
    ///     .size(1024 * 1024) // used only if creating
    ///     .flush_policy(FlushPolicy::EveryBytes(64 * 1024))
    ///     .open_or_create()?;
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    pub fn open_or_create(self) -> Result<MemoryMappedFile> {
        let mode = self.mode.unwrap_or(MmapMode::ReadWrite);
        if mode != MmapMode::ReadWrite {
            return self.open_existing(mode);
        }
        let (file, len, claim) =
            open_or_create_rw_file(&self.path, self.size, self.sparse, self.checked())?;
        self.finish_rw(file, len, claim)
    }

    /// Open an existing file in `mode`. Shared by `open`, and by
    /// `create` / `open_or_create` for the non-RW modes.
    fn open_existing(self, mode: MmapMode) -> Result<MemoryMappedFile> {
        let checked = self.checked();
        match mode {
            MmapMode::ReadOnly => {
                let file = OpenOptions::new().read(true).open(&self.path)?;
                let (claim, len) = claim_file(&file, Access::Read, checked)?;
                Ok(MemoryMappedFile::from_inner(map_ro_inner(
                    self.path, file, len, claim,
                )?))
            }
            MmapMode::ReadWrite => {
                let file = OpenOptions::new().read(true).write(true).open(&self.path)?;
                let (claim, len) = claim_file(&file, Access::Write, checked)?;
                if len == 0 {
                    return Err(invalid_input(ERR_ZERO_LENGTH_FILE));
                }
                self.finish_rw(file, len, claim)
            }
            #[cfg(feature = "cow")]
            MmapMode::CopyOnWrite => {
                let file = OpenOptions::new().read(true).open(&self.path)?;
                let (claim, len) = claim_file(&file, Access::Read, checked)?;
                Ok(MemoryMappedFile::from_inner(cow_inner(
                    self.path,
                    file,
                    len,
                    self.cow_writable,
                    claim,
                )?))
            }
            #[cfg(not(feature = "cow"))]
            MmapMode::CopyOnWrite => Err(MmapIoError::InvalidMode(
                "CopyOnWrite mode requires 'cow' feature",
            )),
        }
    }

    /// Map an RW file of `len` bytes and apply every builder option:
    /// huge-page hint, flush policy (starting the `EveryMillis`
    /// background flusher), sparse growth, and touch hint. Every RW
    /// builder path ends here so `create`, `open`, and `open_or_create`
    /// behave alike. `claim` is the file's write claim.
    fn finish_rw(self, file: File, len: u64, claim: Claim) -> Result<MemoryMappedFile> {
        let map_len = usize::try_from(len).map_err(|_| {
            MmapIoError::ResizeFailed(format!("File length {len} does not fit in usize"))
        })?;
        let huge = builder_huge_pages(&self);
        // The mapping call's contract is discharged in `map_file_rw`
        // with this write claim (see `create_rw`); an unchecked claim
        // carries the caller's `allow_aliasing` promise instead.
        let mmap = map_file_rw(&file, map_len, len, huge)?;
        let base = Inner::new(
            self.path,
            file,
            MmapMode::ReadWrite,
            len,
            MapVariant::Rw(MapLock::new(mmap)),
            claim,
        );
        let mmap_file = MemoryMappedFile::from_inner(Inner {
            flush_policy: self.flush_policy,
            #[cfg(feature = "hugepages")]
            huge_pages: huge,
            sparse: self.sparse,
            ..base
        });

        // The flusher holds a Weak that must point at the live Arc, so
        // it can only be attached after the Arc exists.
        if let FlushPolicy::EveryMillis(ms) = self.flush_policy {
            start_time_based_flusher(&mmap_file, ms);
        }

        if self.touch_hint == TouchHint::Eager {
            log::debug!("Eagerly touching all pages for {len} bytes");
            if let Err(e) = mmap_file.touch_pages() {
                // Prewarming is an optimization; never fail the open.
                log::warn!("Failed to eagerly touch pages: {e}");
            }
        }
        Ok(mmap_file)
    }
}

/// Validate the builder size for creating a new RW file.
fn validated_create_size(size: Option<u64>) -> Result<u64> {
    let size =
        size.ok_or_else(|| invalid_input("Size must be set for create() in ReadWrite mode"))?;
    if size == 0 {
        return Err(MmapIoError::ResizeFailed(ERR_ZERO_SIZE.into()));
    }
    if size > MAX_MMAP_SIZE {
        return Err(MmapIoError::ResizeFailed(format!(
            "Size {size} exceeds maximum safe limit of {MAX_MMAP_SIZE} bytes"
        )));
    }
    Ok(size)
}

/// Open `path` read-write without ever truncating it, creating it at
/// `size` if it does not exist and extending it to `size` if it is
/// empty (reserving the disk space unless `sparse`). Returns the file,
/// its length, and its write claim, taken before the file is changed.
///
/// The create step uses `create_new`, so a file created by someone else
/// between our open attempt and our create is opened, not truncated.
fn open_or_create_rw_file(
    path: &Path,
    size: Option<u64>,
    sparse: bool,
    checked: bool,
) -> Result<(File, u64, Claim)> {
    let existing = |file: File| -> Result<(File, Claim, u64)> {
        let (claim, len) = claim_file(&file, Access::Write, checked)?;
        Ok((file, claim, len))
    };
    let mut created = false;
    let (file, claim, len) = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => existing(file)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Checked before anything is created.
            validated_create_size(size)?;
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(file) => {
                    created = true;
                    claim_created(file, path, checked)?
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    existing(open_present(path)?)?
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(e.into()),
    };
    // Also for a file this call created: another mapping can have filled
    // it before the claim.
    if len > 0 {
        return Ok((file, len, claim));
    }
    let size = validated_create_size(size)?;
    if let Err(e) = extend_file(&file, 0, size, sparse) {
        // Released while the file is still open (see `Inner::claim`).
        drop(claim);
        drop(file);
        if created {
            let _ = std::fs::remove_file(path);
        }
        return Err(e.into());
    }
    Ok((file, size, claim))
}

/// Attach an `EveryMillis(ms)` background flusher to `mmap_file`.
/// `ms == 0` disables time-based flushing.
fn start_time_based_flusher(mmap_file: &MemoryMappedFile, ms: u64) {
    let flusher = time_based_flusher(&mmap_file.inner, ms);
    // Stored on Inner so the worker lives exactly as long as the
    // mapping; dropping Inner stops it.
    *mmap_file.inner.flusher.write() = flusher;
}

/// Spawn an `EveryMillis(ms)` worker for `inner` (`None` for `ms == 0`).
/// The worker holds only a `Weak` and never takes `inner.flusher`.
fn time_based_flusher(inner: &Arc<Inner>, ms: u64) -> Option<crate::flush::TimeBasedFlusher> {
    let inner_weak = Arc::downgrade(inner);
    crate::flush::TimeBasedFlusher::new(ms, move || {
        // Upgrade the weak ref. Returns None once the mapping has
        // been dropped; the callback then does nothing.
        let Some(inner) = inner_weak.upgrade() else {
            return false;
        };
        if inner.pending_bytes() == 0 {
            return false;
        }
        // Flush through the shared state, not through a temporary
        // `MemoryMappedFile`: handles are counted in `Inner::handles`.
        match &inner.map {
            // The last drop joins this thread with no handle left. Only a
            // leaked view (`mem::forget`) can hold the lock then, and it
            // never lets go: stop waiting, or the drop never returns.
            MapVariant::Rw(lock) => {
                let last_drop = || inner.handles.load(Ordering::Acquire) == 0;
                flush_rw_inner(&inner, lock, last_drop).unwrap_or(false)
            }
            MapVariant::Ro(_) | MapVariant::Cow(_) => false,
        }
    })
}

/// Raw pointer to `guard[range]` without forming a reference to the
/// whole mapping (another part of it may be under a live atomic view).
///
/// # Panics
///
/// Panics if `range` is not within the mapping.
#[inline]
fn sub_slice_ptr(guard: &RawMmapMut, range: std::ops::Range<usize>) -> *const [u8] {
    assert!(
        range.start <= range.end && range.end <= guard.len(),
        "range checked by the caller"
    );
    // `wrapping_add` stays in bounds (asserted above) and avoids
    // `unsafe`; the pointer is only dereferenced by `MappedSlice`.
    std::ptr::slice_from_raw_parts(
        guard.as_ptr().wrapping_add(range.start),
        range.end - range.start,
    )
}

/// Wrapper for a mutable slice that holds a write lock guard,
/// ensuring exclusive access for the lifetime of the slice.
///
/// For file-backed mappings, dropping it adds its length to
/// [`MemoryMappedFile::pending_bytes`]; the bytes are assumed written.
pub struct MappedSliceMut<'a> {
    guard: WriteGuard<'a, RawMmapMut>,
    range: std::ops::Range<usize>,
    /// Whether the bytes count as pending: not for copy-on-write
    /// mappings and `AnonymousMmap`, which have nothing to flush.
    counted: bool,
}

impl<'a> MappedSliceMut<'a> {
    /// Construct a `MappedSliceMut` that holds a write guard for its
    /// lifetime. Used by `AnonymousMmap`, which has no flush
    /// accounting.
    pub(crate) fn guarded(
        guard: WriteGuard<'a, RawMmapMut>,
        range: std::ops::Range<usize>,
    ) -> Self {
        Self {
            guard,
            range,
            counted: false,
        }
    }

    /// Get the mutable slice.
    ///
    /// Note: This method is intentionally named `as_mut` for consistency,
    /// even though it conflicts with the standard trait naming.
    // Public since 0.9.x; renaming it or replacing it with an `AsMut`
    // impl would break callers, so the lint is silenced here.
    #[allow(clippy::should_implement_trait)]
    pub fn as_mut(&mut self) -> &mut [u8] {
        // Avoid clone by using the range directly
        let start = self.range.start;
        let end = self.range.end;
        &mut self.guard[start..end]
    }

    /// Length of the mutable slice in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.range.end - self.range.start
    }

    /// Whether the slice is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.range.start == self.range.end
    }
}

impl Drop for MappedSliceMut<'_> {
    fn drop(&mut self) {
        // Runs before the write guard is released, so a flush cannot
        // observe the lock free while this write is still uncounted.
        if self.counted {
            let bytes = self.len() as u64;
            self.guard.add_written(bytes);
        }
    }
}

impl std::ops::Deref for MappedSliceMut<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.guard[self.range.clone()]
    }
}

impl std::ops::DerefMut for MappedSliceMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        let start = self.range.start;
        let end = self.range.end;
        &mut self.guard[start..end]
    }
}

/// Wrapper for an immutable slice into a memory-mapped file.
///
/// For RO mappings this is a thin wrapper around a `&[u8]` borrowed
/// directly from the underlying immutable mapping. For RW and writable COW
/// mappings this also holds the `RwLock` read guard for its lifetime,
/// blocking any concurrent `resize()` (and every write, which also
/// needs the write lock) while the slice is alive, and it keeps atomic
/// views off its bytes (creating an overlapping atomic view returns
/// `InvalidMode`). Iterator items that overlap a live atomic view are
/// owned copies instead (see `MemoryMappedFile::chunks`).
///
/// Implements [`Deref<Target = [u8]>`] and [`AsRef<[u8]>`], so callers
/// can use it as a byte slice directly: indexing, iteration,
/// `slice.len()`, `&slice[..]`, etc. all work.
pub struct MappedSlice<'a> {
    view: HeldBytes<'a>,
}

/// The contents of a [`MappedSlice`]. A type of its own so that its `Drop`
/// is not part of the public API.
struct HeldBytes<'a> {
    /// The bytes, computed once at construction. Kept outside `_hold` so
    /// that reading them is a plain load, whatever keeps them valid.
    bytes: *const [u8],
    _hold: Hold<'a>,
}

/// What keeps the bytes of a [`HeldBytes`] readable while it lives.
enum Hold<'a> {
    /// RO: the mapping is immutable and outlives `'a`.
    Borrowed(PhantomData<&'a [u8]>),
    /// RW / writable COW: the read guard keeps the mapping alive (and prevents
    /// `resize()` and writes from running) for the slice's lifetime,
    /// and the registration keeps atomic views off these bytes.
    Guarded {
        _reg: PlainReg<'a>,
        _guard: ReadGuard<'a, RawMmapMut>,
    },
    /// Owned copy of the bytes, used for iterator items that overlap a
    /// live atomic view: those bytes cannot be lent as `&[u8]`, so they
    /// are copied with atomic loads instead. Only exists when atomic
    /// views and iterators both do, so other builds pay nothing for it.
    /// `HeldBytes::bytes` points to the copy and owns it: `Drop` frees it.
    #[cfg(all(feature = "atomic", feature = "iterator"))]
    Snapshot,
}

#[cfg(all(feature = "atomic", feature = "iterator"))]
impl Drop for HeldBytes<'_> {
    #[inline]
    fn drop(&mut self) {
        if matches!(self._hold, Hold::Snapshot) {
            // SAFETY: only `MappedSlice::snapshot` sets `Hold::Snapshot`,
            // with `bytes` from `Box::into_raw`. Nothing changes either
            // field, so the copy is freed once, here, and every borrow
            // of it ended before `self` could be dropped.
            drop(unsafe { Box::from_raw(self.bytes.cast_mut()) });
        }
    }
}

// SAFETY: `MappedSlice` only ever hands out `&[u8]` to bytes that no
// one can mutate while it lives: RO mappings are immutable; for RW and
// writable COW the held read guard excludes every writer and the
// plain-view registration excludes atomic views of the same bytes. `Borrowed`
// stands for a `&[u8]` and `Snapshot` owns its heap copy like a
// `Box<[u8]>`, both `Send + Sync`.
// `Guarded` holds a `MapLock` read guard, which is `Send` and `Sync`
// because `RawMmapMut` is `Send + Sync` (checked at compile time by
// `_ASSERT_GUARDS_SEND_SYNC` below), plus a `PlainReg` (a shared reference to the
// `Sync` registry and two indices, or nothing without the `atomic`
// feature). The raw `bytes` pointer is only a cached view of memory
// owned by that guarded mapping, so moving or sharing it across
// threads is no different from moving or sharing the guard itself.
unsafe impl Send for MappedSlice<'_> {}
// SAFETY: see the `Send` impl above; shared access only reads.
unsafe impl Sync for MappedSlice<'_> {}

/// Compile-time proof that the guards stored in `MappedSlice`,
/// `MappedSliceMut`, the iterators, and the atomic views are
/// `Send + Sync`. This fails to build if a change to `MapLock` ever
/// makes its guards `!Send` or `!Sync`, which would make the
/// `unsafe impl Send` blocks in this crate unsound.
const _ASSERT_GUARDS_SEND_SYNC: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ReadGuard<'static, RawMmapMut>>();
    assert_send_sync::<WriteGuard<'static, RawMmapMut>>();
};

impl<'a> MappedSlice<'a> {
    /// Construct a `MappedSlice` from a direct `&[u8]`. Used for read-only
    /// mappings (`ReadOnly` and default `CopyOnWrite`), which are
    /// immutable.
    #[inline]
    pub(crate) fn owned(slice: &'a [u8]) -> Self {
        Self {
            view: HeldBytes {
                bytes: slice,
                _hold: Hold::Borrowed(PhantomData),
            },
        }
    }

    /// Construct a `MappedSlice` that holds a read guard and a plain
    /// view registration for its lifetime. Used for RW / writable COW paths.
    ///
    /// # Panics
    ///
    /// Panics if `range` is not within `guard`'s mapping. Callers
    /// validate the range against `guard.len()` first.
    #[inline]
    pub(crate) fn guarded(
        guard: ReadGuard<'a, RawMmapMut>,
        reg: PlainReg<'a>,
        range: std::ops::Range<usize>,
    ) -> Self {
        let bytes = sub_slice_ptr(&guard, range);
        Self {
            view: HeldBytes {
                bytes,
                _hold: Hold::Guarded {
                    _reg: reg,
                    _guard: guard,
                },
            },
        }
    }

    /// Construct an owned copy (see `Hold::Snapshot`).
    #[cfg(all(feature = "atomic", feature = "iterator"))]
    pub(crate) fn snapshot(bytes: Box<[u8]>) -> Self {
        Self {
            view: HeldBytes {
                bytes: Box::into_raw(bytes),
                _hold: Hold::Snapshot,
            },
        }
    }

    /// Borrow the underlying byte slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `bytes` is valid for reads, and nothing writes the
        // bytes, for as long as `_hold` lives, which is exactly as long
        // as `self`; the returned borrow is tied to `&self`. Per case:
        //
        // - `Borrowed`: made from a `&'a [u8]` (`owned`).
        // - `Guarded`: derived from the mapping in `_guard`, in bounds,
        //   at construction. While that read guard is alive the mapping
        //   cannot be unmapped or remapped, and no `&mut` into it can
        //   exist, because `resize` and every `&mut`-producing path need
        //   the write lock. Atomic views also hold read guards, but the
        //   `PlainReg` stored next to the guard makes the registry
        //   refuse any atomic view overlapping these bytes for as long
        //   as the slice lives (and the slice was only created because
        //   no such view existed), so nothing stores to them.
        // - `Snapshot`: a heap copy that `self` owns and frees on drop;
        //   nothing hands out a `&mut` to it.
        unsafe { &*self.view.bytes }
    }

    /// Length of the slice in bytes.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Whether the slice is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl std::ops::Deref for MappedSlice<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for MappedSlice<'_> {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Conversion into `bytes::Bytes`. Copies the slice into a fresh
/// `Bytes` (one allocation + memcpy). The resulting `Bytes` outlives
/// the mapping borrow because it owns its data; this is the point
/// of the conversion for handing data into async networking code.
///
/// Available with `feature = "bytes"`.
#[cfg(feature = "bytes")]
impl From<MappedSlice<'_>> for bytes::Bytes {
    fn from(slice: MappedSlice<'_>) -> Self {
        Self::copy_from_slice(slice.as_slice())
    }
}

/// Borrowing version of the `Bytes` conversion. Identical cost
/// (one allocation + memcpy) but takes a reference so the caller
/// can keep using the `MappedSlice` after the conversion.
#[cfg(feature = "bytes")]
impl From<&MappedSlice<'_>> for bytes::Bytes {
    fn from(slice: &MappedSlice<'_>) -> Self {
        Self::copy_from_slice(slice.as_slice())
    }
}

/// `io::Read` + `io::Seek` + `io::BufRead` cursor over a memory-mapped
/// file.
///
/// Constructed via [`MemoryMappedFile::reader`]. Each `read` call
/// delegates to `read_into`, which is bounds-checked. EOF is
/// signalled by a zero-length read.
///
/// The cursor borrows the mapping; multiple cursors can coexist
/// and read concurrently on the same mapping.
///
/// # `BufRead` (since 1.1.0)
///
/// - **`ReadOnly` and read-only `CopyOnWrite` mappings**:
///   [`fill_buf`](std::io::BufRead::fill_buf) returns the rest of the
///   mapping from the current position, zero-copy (the buffer is the
///   mapped memory, which nothing can change), so `lines()`,
///   `read_until` and `split` never copy into an intermediate buffer.
/// - **`ReadWrite` and writable `CopyOnWrite` mappings**: the mapped
///   bytes can be written, and lending them as `&[u8]` would require
///   the reader to hold a read guard between calls (blocking every
///   writer, and deadlocking a write on the reader's thread). Instead
///   `fill_buf` copies up to 4 KiB into a buffer inside the reader,
///   through `read_into` (so bytes under a live atomic view are read
///   with atomic loads), and holds no lock between calls. The buffered
///   bytes are a snapshot taken when the buffer was filled, as with
///   `std::io::BufReader` over a file.
///
/// The reader holds no lock and owns no heap memory, so it can be
/// dropped or forgotten at any point. `read`, `seek` and
/// `set_position` discard buffered bytes.
///
/// # Example
///
/// ```
/// use std::io::BufRead;
/// use mmap_io::MemoryMappedFile;
///
/// let dir = tempfile::tempdir()?;
/// let path = dir.path().join("log.txt");
/// std::fs::write(&path, "ok\nERROR disk\nok\n")?;
/// let log = MemoryMappedFile::open_ro(&path)?;
/// let errors: Vec<String> = log
///     .reader()
///     .lines()
///     .filter_map(Result::ok)
///     .filter(|l| l.starts_with("ERROR"))
///     .collect();
/// assert_eq!(errors, ["ERROR disk"]);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct MmapReader<'a> {
    mmap: &'a MemoryMappedFile,
    pos: u64,
    /// `BufRead` buffer for writable mappings: `buf[..buf_len]` holds
    /// the file bytes starting at `buf_start`. Inline (no heap) so the
    /// reader keeps no drop glue: dropping it is a no-op, exactly as in
    /// 1.0, and borrows of the mapping end at its last use.
    buf: [u8; READER_BUF_LEN],
    buf_start: u64,
    buf_len: usize,
}

/// Size of the inline `BufRead` buffer for writable mappings.
const READER_BUF_LEN: usize = 4096;

impl<'a> std::io::Read for MmapReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // `read` copies fresh bytes; drop any `fill_buf` snapshot.
        self.buf_len = 0;
        let total = self.mmap.len();
        if self.pos >= total {
            return Ok(0); // EOF
        }
        let remaining = total - self.pos;
        let want = u64::min(buf.len() as u64, remaining) as usize;
        if want == 0 {
            return Ok(0);
        }
        self.mmap
            .read_into(self.pos, &mut buf[..want])
            .map_err(std::io::Error::other)?;
        self.pos += want as u64;
        Ok(want)
    }
}

/// Same contract as `std::io::Cursor`: seeking past the end is allowed
/// (the next `read` returns 0), seeking to a negative position or past
/// `u64::MAX` returns `ErrorKind::InvalidInput` and leaves the position
/// unchanged.
impl<'a> std::io::Seek for MmapReader<'a> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        self.buf_len = 0;
        let (base, delta) = match pos {
            SeekFrom::Start(n) => {
                self.pos = n;
                return Ok(n);
            }
            SeekFrom::End(delta) => (self.mmap.len(), delta),
            SeekFrom::Current(delta) => (self.pos, delta),
        };
        let new_pos = if delta >= 0 {
            base.checked_add(delta.unsigned_abs())
        } else {
            base.checked_sub(delta.unsigned_abs())
        };
        match new_pos {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid seek to a negative or overflowing position",
            )),
        }
    }
}

impl<'a> MmapReader<'a> {
    /// Current cursor position in bytes from the start of the file.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Set the cursor position directly (no validation; out-of-range
    /// positions are clamped at the next `read` call which returns
    /// EOF). Discards any buffered `BufRead` bytes.
    pub fn set_position(&mut self, pos: u64) {
        self.buf_len = 0;
        self.pos = pos;
    }
}

/// `BufRead` (since 1.1.0): zero-copy on `ReadOnly` mappings, a 4 KiB
/// inline copy on writable ones. See [`MmapReader`].
impl<'a> std::io::BufRead for MmapReader<'a> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if let MapVariant::Ro(m) = &self.mmap.inner.map {
            // Immutable mapping: lend the remaining bytes directly.
            let start = usize::try_from(self.pos).unwrap_or(usize::MAX).min(m.len());
            return Ok(&m[start..]);
        }
        let buffered_end = self.buf_start + self.buf_len as u64;
        if self.buf_len == 0 || self.pos < self.buf_start || self.pos >= buffered_end {
            self.buf_len = 0;
            let total = self.mmap.len();
            if self.pos >= total {
                return Ok(&[]);
            }
            let n = (total - self.pos).min(READER_BUF_LEN as u64) as usize;
            self.mmap
                .read_into(self.pos, &mut self.buf[..n])
                .map_err(std::io::Error::other)?;
            self.buf_start = self.pos;
            self.buf_len = n;
        }
        // `buf_start <= pos < buf_start + buf_len`, so the offset is in
        // the buffer.
        let from = (self.pos - self.buf_start) as usize;
        Ok(&self.buf[from..self.buf_len])
    }

    fn consume(&mut self, amt: usize) {
        // `amt` must not exceed what `fill_buf` returned; a larger value
        // only moves the cursor further (like `Cursor`), never past
        // `u64::MAX`.
        self.pos = self.pos.saturating_add(amt as u64);
    }
}

// `AsFd` / `AsRawFd` (Unix) and `AsHandle` / `AsRawHandle` (Windows)
// expose the underlying OS handle to callers that need to hand it
// to a C library, the `nix` crate, `rustix`, `polling`, etc., without
// going through `unmap`.

#[cfg(unix)]
impl std::os::fd::AsFd for MemoryMappedFile {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.inner.file.as_fd()
    }
}

#[cfg(unix)]
impl std::os::fd::AsRawFd for MemoryMappedFile {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        std::os::fd::AsRawFd::as_raw_fd(&self.inner.file)
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsHandle for MemoryMappedFile {
    fn as_handle(&self) -> std::os::windows::io::BorrowedHandle<'_> {
        self.inner.file.as_handle()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawHandle for MemoryMappedFile {
    fn as_raw_handle(&self) -> std::os::windows::io::RawHandle {
        std::os::windows::io::AsRawHandle::as_raw_handle(&self.inner.file)
    }
}

/// Formats the bytes like `[u8]`, matching [`MappedSlice`]'s `Debug`.
/// Since 1.1.0.
impl std::fmt::Debug for MappedSliceMut<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&**self, f)
    }
}

impl std::fmt::Debug for MappedSlice<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Forward to byte-slice Debug so callers can use the wrapper
        // with `assert_eq!` and `dbg!` without losing readability.
        std::fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl PartialEq for MappedSlice<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for MappedSlice<'_> {}

impl PartialEq<[u8]> for MappedSlice<'_> {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_slice() == other
    }
}

impl PartialEq<&[u8]> for MappedSlice<'_> {
    fn eq(&self, other: &&[u8]) -> bool {
        self.as_slice() == *other
    }
}

impl<const N: usize> PartialEq<[u8; N]> for MappedSlice<'_> {
    fn eq(&self, other: &[u8; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for MappedSlice<'_> {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

/// Test-only pause points for interleavings that are too narrow to hit
/// by chance. Each is keyed by the address of one mapping's `Inner`, so
/// tests running in parallel in the same process are not affected.
#[cfg(test)]
pub(crate) mod race_probe {
    use std::sync::Mutex;
    use std::time::Duration;

    type Hook = Box<dyn FnOnce() + Send>;

    static AFTER_FAILED_UNWRAP: Mutex<Option<(usize, Hook)>> = Mutex::new(None);
    static IN_LAST_DROP: Mutex<Option<(usize, Duration)>> = Mutex::new(None);

    /// Run `hook` once, in `unmap`, right after `Arc::try_unwrap` of the
    /// mapping at `key` fails.
    pub(crate) fn set_after_failed_unwrap(key: usize, hook: Hook) {
        *AFTER_FAILED_UNWRAP.lock().expect("probe") = Some((key, hook));
    }

    /// Sleep for `pause`, once, in `Drop` of the last handle of the
    /// mapping at `key`, after the handle count reached zero and before
    /// the flusher is taken.
    pub(crate) fn set_in_last_drop(key: usize, pause: Duration) {
        *IN_LAST_DROP.lock().expect("probe") = Some((key, pause));
    }

    /// Pending injected flush failures, per mapping (tests run in
    /// parallel, each on its own mapping).
    static FAIL_FLUSHES: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

    /// Make the next `count` durable flushes of the mapping at `key`
    /// fail at the OS call, as a device write error would.
    pub(crate) fn set_fail_flushes(key: usize, count: u32) {
        let mut slots = FAIL_FLUSHES.lock().expect("probe");
        slots.retain(|(k, _)| *k != key);
        slots.push((key, count));
    }

    /// Injected flushes of the mapping at `key` not yet consumed.
    pub(crate) fn flush_failures_left(key: usize) -> u32 {
        let slots = FAIL_FLUSHES.lock().expect("probe");
        slots.iter().find(|(k, _)| *k == key).map_or(0, |(_, n)| *n)
    }

    static PAUSE_AFTER_FAILURE: Mutex<Option<(usize, Duration)>> = Mutex::new(None);

    /// After the next injected failure of the mapping at `key` is
    /// consumed, sleep for `pause` before the flush reports it: the
    /// window in which the OS has reported the error but the mapping
    /// has not stored it yet.
    pub(crate) fn set_pause_after_failure(key: usize, pause: Duration) {
        *PAUSE_AFTER_FAILURE.lock().expect("probe") = Some((key, pause));
    }

    /// `Some(error)` if this flush of the mapping at `key` must fail.
    pub(crate) fn injected_flush_error(key: usize) -> Option<std::io::Error> {
        {
            let mut slots = FAIL_FLUSHES.lock().expect("probe");
            let slot = slots.iter_mut().find(|(k, n)| *k == key && *n > 0)?;
            slot.1 -= 1;
        }
        let pause = {
            let mut p = PAUSE_AFTER_FAILURE.lock().expect("probe");
            match *p {
                Some((k, d)) if k == key => {
                    *p = None;
                    Some(d)
                }
                _ => None,
            }
        };
        if let Some(d) = pause {
            std::thread::sleep(d);
        }
        Some(std::io::Error::other("injected write-back failure"))
    }

    pub(crate) fn after_failed_unwrap(key: usize) {
        let mut slot = AFTER_FAILED_UNWRAP.lock().expect("probe");
        if slot.as_ref().is_some_and(|(k, _)| *k == key) {
            let (_, hook) = slot.take().expect("checked");
            drop(slot);
            hook();
        }
    }

    pub(crate) fn in_last_drop(key: usize) {
        let mut slot = IN_LAST_DROP.lock().expect("probe");
        if slot.as_ref().is_some_and(|(k, _)| *k == key) {
            let (_, pause) = slot.take().expect("checked");
            drop(slot);
            std::thread::sleep(pause);
        }
    }
}

/// Creating calls that race with another mapping of the path. The hook
/// runs between creating the file and claiming it, the window in which
/// another thread can open, claim and use the new file.
#[cfg(all(test, feature = "atomic", feature = "iterator"))]
mod snapshot_tests {
    use super::MappedSlice;

    /// A copied view owns its bytes: they stay readable wherever the view
    /// is moved, and are freed once. Runs under Miri, which checks both.
    #[test]
    fn a_snapshot_survives_moves_and_is_freed() {
        let view = MappedSlice::snapshot(vec![1, 2, 3].into_boxed_slice());
        let first = view.as_slice().as_ptr();
        let moved = vec![view, MappedSlice::snapshot(Box::default())];
        assert_eq!(&*moved[0], [1, 2, 3]);
        assert_eq!(moved[0].as_slice().as_ptr(), first);
        assert!(moved[1].is_empty());
        let view = std::thread::spawn(move || moved).join().unwrap().remove(0);
        assert_eq!(&*view, [1, 2, 3]);
    }
}

#[cfg(test)]
mod create_race_tests {
    use std::cell::RefCell;
    use std::path::Path;
    use std::rc::Rc;

    use super::MemoryMappedFile;
    use crate::errors::{MmapIoError, Result};
    use crate::registry::race_probe::set_before_register;

    type Create = fn(&Path) -> Result<MemoryMappedFile>;

    const CREATES: [(&str, Create); 4] = [
        ("create_rw", |p| MemoryMappedFile::create_rw(p, 4096)),
        ("open_or_create", |p| {
            MemoryMappedFile::open_or_create(p, 4096)
        }),
        ("builder create", |p| {
            MemoryMappedFile::builder(p).size(4096).create()
        }),
        ("create_new", |p| {
            MemoryMappedFile::builder(p).size(4096).create_new()
        }),
    ];

    /// The other thread wins and keeps its mapping: the loser is refused
    /// and must leave the winner's file alone. Up to 1.3.0 it removed it,
    /// and everything written through the winner's mapping was lost.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn losing_a_create_race_does_not_delete_the_winners_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, create) in CREATES {
            let path = dir.path().join(name);
            let winner = Rc::new(RefCell::new(None));
            let (slot, other) = (Rc::clone(&winner), path.clone());
            set_before_register(move || {
                let m = MemoryMappedFile::open_or_create(&other, 8192).expect("winner");
                *slot.borrow_mut() = Some(m);
            });
            let lost = create(&path);
            assert!(
                matches!(lost, Err(MmapIoError::InvalidMode(_))),
                "{name}: {lost:?}"
            );
            let winner = winner.borrow_mut().take().expect("hook ran");
            winner.update_region(0, b"kept").expect("write");
            winner.flush().expect("flush");
            drop(winner);
            let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((bytes.len(), &bytes[..4]), (8192, &b"kept"[..]), "{name}");
        }
    }

    /// The other thread fills the new file and is gone again before the
    /// claim: each call must treat the file as the existing one it now is.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn a_new_file_filled_before_the_claim_is_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, create) in CREATES {
            let path = dir.path().join(name);
            let other = path.clone();
            set_before_register(move || {
                let m = MemoryMappedFile::open_or_create(&other, 8192).expect("other");
                m.update_region(0, b"data").expect("write");
            });
            let result = create(&path);
            match name {
                // Never truncates: opens it as it is.
                "open_or_create" => {
                    let m = result.expect(name);
                    assert_eq!(m.len(), 8192, "{name}");
                    assert_eq!(&*m.as_slice(0, 4).expect("read"), b"data");
                }
                // Refuses a file that exists, and leaves it alone.
                "create_new" => {
                    assert!(
                        matches!(&result, Err(MmapIoError::Io(e))
                            if e.kind() == std::io::ErrorKind::AlreadyExists),
                        "{name}: {result:?}"
                    );
                    let bytes = std::fs::read(&path).expect("still there");
                    assert_eq!((bytes.len(), &bytes[..4]), (8192, &b"data"[..]));
                }
                // Truncate, so the file reads as zeros.
                _ => {
                    let m = result.expect(name);
                    assert_eq!(m.len(), 4096, "{name}");
                    assert_eq!(&*m.as_slice(0, 4).expect("read"), &[0u8; 4], "{name}");
                }
            }
        }
    }

    /// A symlink to a missing file: the target is created, as
    /// `File::create` does. `create_new` refuses the link itself.
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn a_dangling_symlink_creates_its_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, create) in CREATES {
            let target = dir.path().join(format!("{name}.target"));
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(&target, &link).expect("symlink");
            let result = create(&link);
            if name == "create_new" {
                assert!(
                    matches!(&result, Err(MmapIoError::Io(e))
                        if e.kind() == std::io::ErrorKind::AlreadyExists),
                    "{name}: {result:?}"
                );
                assert!(!target.exists());
                continue;
            }
            assert_eq!(result.expect(name).len(), 4096, "{name}");
            assert_eq!(std::fs::metadata(&target).expect(name).len(), 4096);
        }
        let src = dir.path().join("src");
        std::fs::write(&src, b"copied").expect("src");
        let (target, link) = (dir.path().join("copy.target"), dir.path().join("copy"));
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        #[allow(deprecated)]
        crate::copy_mmap(&src, &link).expect("copy_mmap");
        assert_eq!(std::fs::read(&target).expect("target"), b"copied");
    }
}

#[cfg(test)]
mod unmap_race_tests {
    use std::sync::atomic::Ordering;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    use super::race_probe;
    use super::{MemoryMappedFile, MmapMode};
    use crate::flush::FlushPolicy;

    /// `unmap` fails because a clone is alive; that clone is then dropped
    /// as the last handle between `unmap` putting its handle back and
    /// the clone's drop taking the flusher. The handle `unmap` returns
    /// must still have its `EveryMillis` worker.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn unmap_racing_the_last_clone_drop_keeps_the_flusher() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = MemoryMappedFile::builder(dir.path().join("race.bin"))
            .mode(MmapMode::ReadWrite)
            .size(4096)
            .flush_policy(FlushPolicy::EveryMillis(10_000))
            .create()
            .expect("create");
        assert!(a.inner.flusher.read().is_some(), "worker starts");
        let b = a.clone();
        let key = Arc::as_ptr(&a.inner) as usize;
        let weak = Arc::downgrade(&a.inner);

        let (go, wait) = mpsc::channel::<()>();
        let dropper = std::thread::spawn(move || {
            wait.recv().expect("go");
            drop(b);
        });
        // The clone's drop pauses once its decrement made it the last
        // handle, before it takes the flusher.
        race_probe::set_in_last_drop(key, Duration::from_millis(300));
        // When `unmap` has failed to unwrap, start the clone's drop and
        // wait until it has counted itself out.
        race_probe::set_after_failed_unwrap(
            key,
            Box::new(move || {
                go.send(()).expect("send");
                while weak
                    .upgrade()
                    .is_some_and(|i| i.handles.load(Ordering::Acquire) != 0)
                {
                    std::thread::yield_now();
                }
            }),
        );

        let a = a.unmap().expect_err("a clone was alive when unmap ran");
        dropper.join().expect("dropper");
        assert_eq!(a.inner.handles.load(Ordering::Acquire), 1);
        assert!(
            a.inner.flusher.read().is_some(),
            "the surviving handle lost its EveryMillis worker"
        );
        drop(a);
    }
}

#[cfg(test)]
mod smaps_status_tests {
    //! `is_hugepage_backed` on fixed `smaps` text (all platforms).

    use super::smaps_hugepage_status;

    /// Entries as the kernel writes them (6.x, shortened): a mapping of
    /// a file in `[0x10000, 0x30000)` that `madvise` or `mlock` on a part
    /// has split in two, next to unrelated neighbours that use huge pages.
    fn smaps(first: &str, second: &str) -> String {
        format!(
            "0000f000-00010000 rw-p 00000000 00:00 0 [heap]\n\
             Size:                  4 kB\n\
             AnonHugePages:      2048 kB\n\
             VmFlags: rd wr mr mw me ac sd\n\
             00010000-00020000 rw-s 00000000 00:2a 3 /t/f.bin\n\
             Rss:                  64 kB\n\
             {first}\n\
             VmFlags: rd wr sh mr mw me ms sd\n\
             00020000-00030000 rw-s 00010000 00:2a 3 /t/f.bin\n\
             Rss:                  64 kB\n\
             {second}\n\
             VmFlags: rd wr sh mr mw me ms lo sd\n\
             00030000-00040000 rw-p 00000000 00:00 0\n\
             AnonHugePages:      2048 kB\n"
        )
    }

    fn status(text: &str, base: usize, len: usize) -> Option<bool> {
        smaps_hugepage_status(text.as_bytes(), base, len)
    }

    #[test]
    fn every_kind_of_huge_page_counts() {
        for field in [
            "AnonHugePages",
            "ShmemPmdMapped",
            "FilePmdMapped",
            "Shared_Hugetlb",
            "Private_Hugetlb",
        ] {
            let text = smaps(&format!("{field}:     2048 kB"), "THPeligible: 1");
            assert_eq!(status(&text, 0x10000, 0x20000), Some(true), "{field}");
            let text = smaps(&format!("{field}:        0 kB"), "THPeligible: 1");
            assert_eq!(status(&text, 0x10000, 0x20000), Some(false), "{field}");
        }
    }

    /// "Any portion" includes the parts past the first entry.
    #[test]
    fn a_split_mapping_is_checked_to_its_end() {
        let text = smaps("ShmemPmdMapped: 0 kB", "AnonHugePages: 2048 kB");
        assert_eq!(status(&text, 0x10000, 0x20000), Some(true));
        // Only the first half: neither the second half nor the
        // neighbours count.
        assert_eq!(status(&text, 0x10000, 0x10000), Some(false));
    }

    #[test]
    fn an_unmapped_range_is_unknown() {
        let text = smaps("AnonHugePages: 2048 kB", "AnonHugePages: 2048 kB");
        assert_eq!(status(&text, 0x50000, 0x1000), None);
        assert_eq!(status("", 0x10000, 0x1000), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod smaps_tests {
    //! Unit tests for the private `/proc/self/smaps` parsing behind
    //! `is_hugepage_backed`.

    use super::{parse_smaps_kb_field, smaps_hugepage_lookup};

    const FIELDS: &[&str] = &["AnonHugePages:", "Private_Hugetlb:", "Shared_Hugetlb:"];

    // The fixtures are 64-bit kernel addresses; they do not fit `usize`
    // on 32-bit targets, where /proc/self/smaps never contains them.
    #[cfg(target_pointer_width = "64")]
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn range_headers_parse_and_stat_lines_do_not() {
        use super::parse_smaps_range;

        assert_eq!(
            parse_smaps_range("7f1234567000-7f1234578000 rw-s 00000000 00:00 0 /x"),
            Some((0x7f12_3456_7000, 0x7f12_3457_8000))
        );
        assert_eq!(parse_smaps_range("0-1 r--p"), Some((0, 1)));
        assert_eq!(
            parse_smaps_range("ffffffffff600000-ffffffffff601000 --xp 0 0:0 0 [vsyscall]"),
            Some((0xffff_ffff_ff60_0000, 0xffff_ffff_ff60_1000))
        );
        for line in [
            "",
            "   ",
            "Size:                  4 kB",
            "AnonHugePages:      2048 kB",
            "VmFlags: rd wr sh mr mw me ms sd",
            "7f12-zz rw-p",
            "-7f12 rw-p",
            "7f12- rw-p",
            "nothex-1 rw-p",
            "1ffffffffffffffffffff-2 rw-p",
        ] {
            assert_eq!(parse_smaps_range(line), None, "{line:?}");
        }
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn kb_fields_parse_only_for_requested_prefixes() {
        assert_eq!(
            parse_smaps_kb_field("AnonHugePages:      2048 kB", FIELDS),
            Some(2048)
        );
        assert_eq!(
            parse_smaps_kb_field("Private_Hugetlb:        0 kB", FIELDS),
            Some(0)
        );
        assert_eq!(
            parse_smaps_kb_field("Shared_Hugetlb: 4096 kB", FIELDS),
            Some(4096)
        );
        assert_eq!(
            parse_smaps_kb_field("Rss:                 4 kB", FIELDS),
            None
        );
        assert_eq!(parse_smaps_kb_field("AnonHugePages:", FIELDS), None);
        assert_eq!(
            parse_smaps_kb_field("AnonHugePages:   lots kB", FIELDS),
            None
        );
        assert_eq!(parse_smaps_kb_field("AnonHugePages: -1 kB", FIELDS), None);
        assert_eq!(parse_smaps_kb_field(" AnonHugePages: 1 kB", FIELDS), None);
        assert_eq!(parse_smaps_kb_field("AnonHugePages: 1 kB", &[]), None);
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn lookup_of_an_unmapped_address_is_unknown() {
        // Page zero is never mapped (vm.mmap_min_addr).
        assert_eq!(smaps_hugepage_lookup(0, 1), None);
        assert_eq!(smaps_hugepage_lookup(1, 1), None);
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn lookup_of_live_mappings_is_known() {
        let heap = vec![1u8; 1 << 20];
        assert!(smaps_hugepage_lookup(heap.as_ptr() as usize, heap.len()).is_some());
        let stack = 0u64;
        assert!(smaps_hugepage_lookup(std::ptr::addr_of!(stack) as usize, 8).is_some());
        // The last entry in smaps (no header follows it) is decided at
        // end of input. Its address is not fixed, so just exercise it.
        let _ = smaps_hugepage_lookup(usize::MAX - 4095, 4095);
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn transparent_huge_pages_are_detected_when_the_kernel_provides_them() {
        // Ask for THP on an anonymous region and fault it in. Whether
        // the kernel complies depends on its THP setting, so only the
        // lookup itself is checked; a kernel that backs the region with
        // huge pages takes the `kb > 0` branch.
        let len = 8 << 20;
        let mut m = crate::raw::RawMmapMut::map_anon(len).expect("anon map");
        // SAFETY: madvise on a range this test owns; MADV_HUGEPAGE only
        // changes the page-size policy, never the contents. Failure
        // (THP disabled) is fine.
        let _ = unsafe {
            libc::madvise(
                m.as_mut_ptr().cast::<libc::c_void>(),
                len,
                libc::MADV_HUGEPAGE,
            )
        };
        m.fill(7);
        assert!(smaps_hugepage_lookup(m.as_ptr() as usize, len).is_some());
    }
}

#[cfg(test)]
mod flush_error_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::race_probe;
    use super::{MemoryMappedFile, MmapMode};
    use crate::errors::MmapIoError;
    use crate::flush::FlushPolicy;

    fn rw_map(dir: &tempfile::TempDir, name: &str, policy: FlushPolicy) -> MemoryMappedFile {
        MemoryMappedFile::builder(dir.path().join(name))
            .mode(MmapMode::ReadWrite)
            .size(8192)
            .flush_policy(policy)
            .create()
            .expect("create")
    }

    fn key(m: &MemoryMappedFile) -> usize {
        Arc::as_ptr(&m.inner) as usize
    }

    /// On Linux a failed write-back is reported once and the pages are
    /// then marked clean, so the next flush returns `Ok` although the
    /// data never reached the disk (reproduced with dm-error). A flush
    /// after a failed flush must report the failure again.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn a_flush_after_a_failed_flush_reports_the_failure_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let m = rw_map(&dir, "sticky.bin", FlushPolicy::Never);
        m.update_region(0, b"BBBB").expect("write");
        race_probe::set_fail_flushes(key(&m), 1);
        assert!(matches!(m.flush(), Err(MmapIoError::FlushFailed(_))));
        match m.flush() {
            Err(MmapIoError::FlushFailed(msg)) => assert_eq!(
                msg,
                "an earlier flush failed (injected write-back failure); data written before \
                 it may not be on disk. Rewrite it, then call clear_flush_error()"
            ),
            other => panic!("second flush returned {other:?} after a failed flush"),
        }
        let clone = m.clone();
        assert!(
            matches!(clone.flush(), Err(MmapIoError::FlushFailed(_))),
            "a clone of the same mapping returned Ok after a failed flush"
        );
    }

    /// A failed partial `flush_range` is a failed flush too.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn a_failed_range_flush_is_reported_by_the_next_flush() {
        let dir = tempfile::tempdir().expect("tempdir");
        let m = rw_map(&dir, "range.bin", FlushPolicy::Never);
        m.update_region(0, b"BBBB").expect("write");
        race_probe::set_fail_flushes(key(&m), 1);
        assert!(matches!(
            m.flush_range(0, 4096),
            Err(MmapIoError::FlushFailed(_))
        ));
        assert!(
            matches!(m.flush(), Err(MmapIoError::FlushFailed(_))),
            "flush returned Ok after a failed flush_range"
        );
    }

    /// The `EveryMillis` worker has nobody to return an error to; its
    /// failure must reach the next explicit flush instead of vanishing.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn a_background_flush_failure_is_reported_by_the_next_flush() {
        let dir = tempfile::tempdir().expect("tempdir");
        let m = rw_map(&dir, "worker.bin", FlushPolicy::EveryMillis(5));
        race_probe::set_fail_flushes(key(&m), 1);
        // Widen the window between the worker getting the error from the
        // OS and storing it; an explicit flush in that window must still
        // report the failure (seen on macOS CI before the fix).
        race_probe::set_pause_after_failure(key(&m), Duration::from_millis(300));
        m.update_region(0, b"BBBB").expect("write");
        let deadline = Instant::now() + Duration::from_secs(10);
        while race_probe::flush_failures_left(key(&m)) > 0 {
            assert!(Instant::now() < deadline, "the worker never flushed");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            matches!(m.flush(), Err(MmapIoError::FlushFailed(_))),
            "the worker's failed flush was lost: explicit flush returned Ok"
        );
    }

    /// `clear_flush_error` hands back the first failure once, and the
    /// next flush writes again.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn clearing_the_failure_lets_the_next_flush_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        let m = rw_map(&dir, "clear.bin", FlushPolicy::Never);
        assert!(m.clear_flush_error().is_none(), "nothing stored yet");
        m.update_region(0, b"BBBB").expect("write");
        race_probe::set_fail_flushes(key(&m), 2);
        let Err(MmapIoError::FlushFailed(first)) = m.flush() else {
            panic!("injected failure not reported");
        };
        // The stored failure is returned without calling the OS again,
        // so the second injected failure is still pending.
        assert!(m.flush().is_err());
        assert_eq!(race_probe::flush_failures_left(key(&m)), 1);
        match m.clone().clear_flush_error() {
            Some(MmapIoError::FlushFailed(msg)) => assert_eq!(msg, first),
            other => panic!("expected the first failure, got {other:?}"),
        }
        assert!(m.clear_flush_error().is_none(), "cleared for every clone");
        // The next flush reaches the OS again: it consumes the second
        // injected failure, and after clearing that one, succeeds.
        assert!(m.flush().is_err());
        assert_eq!(race_probe::flush_failures_left(key(&m)), 0);
        let _ = m.clear_flush_error();
        m.update_region(0, b"CCCC").expect("write");
        m.flush().expect("flush after clearing");
        assert_eq!(m.pending_bytes(), 0);
        drop(dir);
    }

    /// Read-only and copy-on-write mappings never store a failure.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn read_only_mappings_have_no_stored_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ro.bin");
        std::fs::write(&path, [0u8; 4096]).expect("write file");
        let m = MemoryMappedFile::open_ro(&path).expect("open");
        assert!(m.flush().is_ok());
        assert!(m.clear_flush_error().is_none());
    }
}
