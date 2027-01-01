//! Calls on a mapped file itself, next to those on its mapping.

use std::fs::File;
use std::io;

use crate::os;

/// Wait until the drive has the data of `file` safely. Changes made through a
/// mapping are included on Linux; elsewhere they have to be flushed first,
/// with [`FlushLevel::Written`](crate::FlushLevel::Written).
///
/// This is [`File::sync_data`], except on macOS, where it also works on file
/// systems that do not know `F_FULLFSYNC`. There it falls back to `fsync`,
/// and the data may stay in the drive's cache.
///
/// # Errors
///
/// The OS error, or `Unsupported` on targets without memory mapping.
///
/// # Example
///
/// ```
/// let file = tempfile::tempfile()?;
/// file.set_len(4096)?;
/// mmap_lib::file::sync(&file)?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn sync(file: &File) -> io::Result<()> {
    os::sync(file)
}

/// Tell the OS to start writing the changed bytes in
/// `[offset, offset + len)` of `file`, and do not wait
/// (`sync_file_range`). Changes made through a mapping are included.
/// Nothing is durable when this returns.
///
/// Linux only. A `len` of 0 means up to the end of the file.
///
/// # Errors
///
/// - `InvalidInput` if `offset` or `len` does not fit in the system's file
///   offset type.
/// - `Unsupported` on everything but Linux.
/// - The OS error.
///
/// # Example
///
/// ```
/// let file = tempfile::tempfile()?;
/// file.set_len(4096)?;
/// match mmap_lib::file::start_writeback(&file, 0, 4096) {
///     Ok(()) => {}
///     Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::Unsupported),
/// }
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn start_writeback(file: &File, offset: u64, len: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        os::start_writeback(file, offset, len)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, len);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "starting write-back without waiting is only available on Linux",
        ))
    }
}

/// Make `file` longer, to `new_len` bytes, and reserve the disk space for
/// the new part. The new bytes are zero.
///
/// Setting the length alone promises space that may not be there. When the
/// disk is full later, a write through a mapping has no way to report an
/// error: on Linux it kills the process (`SIGBUS`), on macOS the data is
/// lost. After this call the space belongs to the file, and a full disk is
/// an error here.
///
/// Returns `false` if the file is longer now but the file system cannot
/// reserve space. Then the danger above remains. ext4, XFS, Btrfs, tmpfs,
/// APFS and NTFS can.
///
/// Copy-on-write file systems need new space to change existing data as
/// well. There, and in files with snapshots or clones, reserving is not a
/// full guarantee.
///
/// Nobody else may change the length of the file during the call.
///
/// # Errors
///
/// The file keeps its length, as far as the system allows:
///
/// - `InvalidInput` if the file is already longer than `new_len`.
/// - The OS error, for example that the disk is full.
/// - `Unsupported` on targets without memory mapping.
///
/// # Example
///
/// ```
/// use mmap_lib::{file, GrowMmap};
///
/// let data = tempfile::tempfile()?;
/// // SAFETY: the file is private to this example and never shortened.
/// let map = unsafe { GrowMmap::map_mut(&data, 1 << 30)? };
/// file::grow(&data, 1 << 20)?;
/// map.refresh()?; // one megabyte, and every byte can be written
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn grow(file: &File, new_len: u64) -> io::Result<bool> {
    let old_len = os::file_len(file)?;
    let Some(more) = new_len.checked_sub(old_len) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the file has {old_len} bytes, which is more than {new_len}"),
        ));
    };
    if more == 0 {
        return Ok(true);
    }
    let grown = if RESERVE_FIRST {
        reserve(file, old_len, more).and_then(|reserved| file.set_len(new_len).map(|()| reserved))
    } else {
        file.set_len(new_len)
            .and_then(|()| reserve(file, old_len, more))
    };
    if grown.is_err() {
        // Nothing useful can be done if this fails too.
        let _ = file.set_len(old_len);
    }
    grown
}

/// Whether [`reserve`] has to run before the length is set (macOS and iOS)
/// or after it.
///
/// `F_PREALLOCATE` adds blocks behind the end of the file, and a later
/// `ftruncate` that extends the file takes them in. The other way round
/// they stay behind the new end: the file's own pages have no blocks,
/// and on APFS a write to them still fails when the volume is full.
/// `tests/macos_full_disk.rs` of mmap-io checks this on a full volume.
const RESERVE_FIRST: bool = cfg!(any(target_os = "macos", target_os = "ios"));

/// Reserve disk blocks for `[offset, offset + len)` of `file`, the range it
/// is being extended by. [`RESERVE_FIRST`] says whether that happens before
/// or after the length is set.
///
/// Returns `Ok(true)` if the space is reserved, `Ok(false)` if this file
/// system or platform cannot reserve space (the range stays sparse).
///
/// # Errors
///
/// The OS error, `ENOSPC` included, if the file system refuses the
/// reservation for any other reason.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn reserve(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    // Same split as the mmap entry points in `unix.rs`: 32-bit glibc
    // and bionic only take a 64-bit offset through the `*64` symbol.
    #[cfg(not(any(target_os = "android", all(target_os = "linux", target_env = "gnu"))))]
    use libc::{fallocate as sys_fallocate, off_t as SysOff};
    #[cfg(any(target_os = "android", all(target_os = "linux", target_env = "gnu")))]
    use libc::{fallocate64 as sys_fallocate, off64_t as SysOff};

    if len == 0 {
        return Ok(true);
    }
    let (Ok(off), Ok(count)) = (SysOff::try_from(offset), SysOff::try_from(len)) else {
        // Not expressible on this target; the mapping layer rejects
        // such sizes anyway.
        return Ok(false);
    };
    let fd = file.as_raw_fd();
    loop {
        // SAFETY: `fallocate(2)` takes a file descriptor and plain
        // integers and touches no caller memory. `fd` is owned by
        // `file`, which is borrowed for the call. Mode 0 allocates the
        // range and extends the file size if the range ends past it; it
        // never changes existing data.
        // Reference: https://man7.org/linux/man-pages/man2/fallocate.2.html
        let ret = unsafe { sys_fallocate(fd, 0, off, count) };
        if ret == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR) => continue,
            // The file system has no fallocate (EOPNOTSUPP), the kernel
            // has no syscall (ENOSYS), or the file type does not support
            // it (EINVAL is also returned by some FUSE file systems).
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => return Ok(false),
            _ => return Err(err),
        }
    }
}

/// See the Linux version. On Apple platforms `F_PREALLOCATE` reserves
/// `len` bytes behind the end of the file, so the file must still have
/// its old length, `offset`, which is not passed on.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn reserve(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    let _ = offset;
    if len == 0 {
        return Ok(true);
    }
    let Ok(count) = libc::off_t::try_from(len) else {
        return Ok(false);
    };
    let fd = file.as_raw_fd();
    // Contiguous first (cheaper to map), then any blocks.
    for flags in [
        libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
        libc::F_ALLOCATEALL,
    ] {
        let mut store = libc::fstore_t {
            fst_flags: flags,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: count,
            fst_bytesalloc: 0,
        };
        // SAFETY: `fcntl(F_PREALLOCATE)` reads and writes the `fstore_t`
        // it is given; `store` is a valid, writable `fstore_t` that lives
        // for the call. `fd` is owned by `file`, borrowed for the call.
        // The call only reserves blocks; it never changes file data or
        // the file size.
        // Reference: `man 2 fcntl` (macOS), F_PREALLOCATE.
        let ret = unsafe { libc::fcntl(fd, libc::F_PREALLOCATE, &mut store) };
        if ret != -1 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENOSPC | libc::EDQUOT | libc::EFBIG) => {
                if flags == libc::F_ALLOCATEALL {
                    return Err(err);
                }
                // No contiguous run; try again without that constraint.
            }
            Some(libc::ENOTSUP | libc::EINVAL) => return Ok(false),
            _ => return Err(err),
        }
    }
    Ok(false)
}

/// Nothing to do on Windows: NTFS allocates the whole length when the end of
/// a file that is not marked sparse is moved. Other targets cannot reserve
/// space here.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios"
)))]
fn reserve(file: &File, offset: u64, len: u64) -> io::Result<bool> {
    let _ = (file, offset, len);
    Ok(cfg!(windows))
}
