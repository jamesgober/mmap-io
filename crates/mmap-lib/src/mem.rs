//! Page sizes, and hints and locks for an address range.
//!
//! [`Mmap`](crate::Mmap) and [`MmapMut`](crate::MmapMut) have checked
//! methods for the same calls. The functions here are for code that keeps
//! its own bookkeeping about a mapping and already knows the range.

use std::io;

use crate::{os, Advice};

/// The page size of the system.
///
/// # Errors
///
/// The OS reported a value that is not a power of two, or `Unsupported`
/// on targets without memory mapping.
///
/// # Example
///
/// ```
/// assert!(mmap_lib::mem::page_size()?.is_power_of_two());
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn page_size() -> io::Result<usize> {
    os::page_size()
}

/// The step at which the OS can place the start of a file mapping: the
/// page size on Unix, the allocation granularity on Windows (usually
/// 64 KiB).
///
/// The constructors of this crate accept any offset and align it
/// themselves. The value helps to pick offsets that waste no address space.
///
/// # Errors
///
/// As for [`page_size`].
///
/// # Example
///
/// ```
/// let step = mmap_lib::mem::offset_granularity()?;
/// assert_eq!(step % mmap_lib::mem::page_size()?, 0);
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn offset_granularity() -> io::Result<usize> {
    os::offset_granularity()
}

/// Give the OS a hint about `len` bytes at `addr`. The unchecked form of
/// [`Mmap::advise_range`](crate::Mmap::advise_range).
///
/// # Safety
///
/// - `addr` is page aligned, `len > 0`, and `[addr, addr + len)` lies inside
///   one live mapping made by this crate until the call returns. On explicit
///   huge pages, `addr` and `len` are multiples of the huge page size.
/// - [`Advice::DontNeed`] on private memory (copy-on-write or anonymous)
///   throws the contents away: nothing may borrow the range.
///
/// # Errors
///
/// The OS error.
///
/// # Example
///
/// ```
/// use mmap_lib::{mem, Advice, MmapMut};
///
/// let mut map = MmapMut::map_anon(mem::page_size()?)?;
/// // SAFETY: the whole live mapping, which is one page long.
/// unsafe { mem::advise(map.as_mut_ptr(), map.len(), Advice::WillNeed)? };
/// # Ok::<(), std::io::Error>(())
/// ```
pub unsafe fn advise(addr: *mut u8, len: usize, advice: Advice) -> io::Result<()> {
    // SAFETY: the caller's contract is that of `os::advise`.
    unsafe { os::advise(addr, len, advice) }
}

/// Keep `len` bytes at `addr` in memory (`mlock`, `VirtualLock`). The
/// unchecked form of [`Mmap::lock`](crate::Mmap::lock).
///
/// # Safety
///
/// `addr` is page aligned, `len > 0`, and `[addr, addr + len)` lies inside
/// one live mapping made by this crate until the call returns.
///
/// # Errors
///
/// The OS error, usually because the process may not lock that much.
///
/// # Example
///
/// ```
/// use mmap_lib::{mem, MmapMut};
///
/// let mut map = MmapMut::map_anon(mem::page_size()?)?;
/// // SAFETY: the whole live mapping, for both calls.
/// unsafe {
///     if mem::lock(map.as_mut_ptr(), map.len()).is_ok() {
///         mem::unlock(map.as_mut_ptr(), map.len())?;
///     }
/// }
/// # Ok::<(), std::io::Error>(())
/// ```
pub unsafe fn lock(addr: *mut u8, len: usize) -> io::Result<()> {
    // SAFETY: the caller's contract is that of `os::lock`.
    unsafe { os::lock(addr, len, true) }
}

/// Undo [`lock`]. Pages that are not locked are fine, on every system.
///
/// # Safety
///
/// As for [`lock`].
///
/// # Errors
///
/// The OS error.
///
/// # Example
///
/// ```
/// use mmap_lib::{mem, MmapMut};
///
/// let mut map = MmapMut::map_anon(mem::page_size()?)?;
/// // SAFETY: the whole live mapping.
/// unsafe { mem::unlock(map.as_mut_ptr(), map.len())? }; // was not locked
/// # Ok::<(), std::io::Error>(())
/// ```
pub unsafe fn unlock(addr: *mut u8, len: usize) -> io::Result<()> {
    // SAFETY: the caller's contract is that of `os::lock`.
    unsafe { os::lock(addr, len, false) }
}
