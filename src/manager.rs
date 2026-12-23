//! High-level API for managing memory-mapped files.
//!
//! Provides convenience functions that wrap low-level mmap operations.

use std::fs::{self, File};
use std::path::Path;

use crate::errors::Result;
use crate::mmap::{MemoryMappedFile, MmapMode};

/// Create a new read-write memory-mapped file of the given size.
/// Truncates if the file already exists.
///
/// Same as [`MemoryMappedFile::create_rw`]: since 1.2.0 a file that
/// another `MemoryMappedFile` in this process maps is refused with
/// `InvalidMode` and left untouched, instead of being truncated under
/// that mapping.
///
/// # Errors
///
/// Returns errors from `MemoryMappedFile::create_rw`.
pub fn create_mmap<P: AsRef<Path>>(path: P, size: u64) -> Result<MemoryMappedFile> {
    MemoryMappedFile::create_rw(path, size)
}

/// Load an existing memory-mapped file in the requested mode.
///
/// Since 1.2.0 a mapping that conflicts with another `MemoryMappedFile`
/// of the same file in this process is refused with `InvalidMode` (see
/// [`MemoryMappedFile::open_ro`] and [`MemoryMappedFile::open_rw`]).
///
/// # Errors
///
/// Returns errors from `MemoryMappedFile::open_ro` or `open_rw`.
pub fn load_mmap<P: AsRef<Path>>(path: P, mode: MmapMode) -> Result<MemoryMappedFile> {
    match mode {
        MmapMode::ReadOnly => MemoryMappedFile::open_ro(path),
        MmapMode::ReadWrite => MemoryMappedFile::open_rw(path),
        #[cfg(feature = "cow")]
        MmapMode::CopyOnWrite => MemoryMappedFile::open_cow(path),
        #[cfg(not(feature = "cow"))]
        MmapMode::CopyOnWrite => Err(crate::errors::MmapIoError::InvalidMode(
            "copy-on-write mode not enabled (feature `cow`)",
        )),
    }
}

/// Write bytes at an offset into the specified file path (RW).
/// Convenience wrapper around [`MemoryMappedFile::open_rw`] and
/// `update_region`: it maps the whole file, writes `data`, and unmaps
/// it again. It does **not** flush; the bytes reach the page cache (and
/// every other reader of the file) at once, but are durable only after
/// the OS writes them back.
///
/// Since 1.2.0 it fails with `InvalidMode`, and writes nothing, while
/// another `MemoryMappedFile` of the same file is alive in this process:
/// the write would change bytes behind that mapping's borrows. Write
/// through the existing handle (`update_region`) instead.
///
/// # Errors
///
/// Returns errors from file opening or update operations, and
/// `InvalidMode` if the file is mapped elsewhere in this process
/// (since 1.2.0).
pub fn write_mmap<P: AsRef<Path>>(path: P, offset: u64, data: &[u8]) -> Result<()> {
    let mmap = MemoryMappedFile::open_rw(path)?;
    mmap.update_region(offset, data)
}

/// Update a region in an existing mapping (RW).
///
/// # Errors
///
/// Returns errors from `MemoryMappedFile::update_region`.
pub fn update_region(mmap: &MemoryMappedFile, offset: u64, data: &[u8]) -> Result<()> {
    mmap.update_region(offset, data)
}

/// Flush changes for an existing mapping.
///
/// # Errors
///
/// Returns errors from `MemoryMappedFile::flush`.
pub fn flush(mmap: &MemoryMappedFile) -> Result<()> {
    mmap.flush()
}

/// Copy the file at `src` to `dst` with the file system
/// ([`std::fs::copy`]): `dst` is created, or overwritten and truncated
/// to the length of `src`. Nothing is mapped; only file contents are
/// copied.
///
/// Since 1.3.0 the destination is checked against the process-wide
/// registry before it is touched: if a `MemoryMappedFile` in this
/// process maps `dst` (by file identity, so through any path or hard
/// link), the copy is refused with `InvalidMode` and the file is left
/// as it was. Overwriting it would change the bytes behind that
/// mapping's borrows, and a shorter `src` would truncate it under the
/// mapping (`SIGBUS` on Unix). Copying a file onto itself is refused
/// with `Io` (`ErrorKind::InvalidInput`); on Unix `std::fs::copy` would
/// truncate the file before reading it. A mapped `src` is fine.
///
/// The check covers mappings made by this crate in this process. As
/// everywhere, other processes are not seen; see `docs/SAFETY.md`.
///
/// # Errors
///
/// Returns `MmapIoError::InvalidMode` if `dst` is mapped by a
/// `MemoryMappedFile` in this process (since 1.3.0).
/// Returns `MmapIoError::Io` if `src` and `dst` are the same file
/// (`ErrorKind::InvalidInput`, since 1.3.0) or the copy fails.
#[deprecated(
    since = "1.3.0",
    note = "copies files, it does not map them; use `std::fs::copy` (drop any mapping of the destination first). Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
)]
pub fn copy_mmap<P: AsRef<Path>>(src: P, dst: P) -> Result<()> {
    copy_file(src.as_ref(), dst.as_ref())
}

/// Open `dst` to identify it without changing it, creating it (empty)
/// if it does not exist. Returns the file and whether this call created
/// it.
///
/// Creating a missing destination here, exclusively, closes a race: a
/// destination that another thread created and mapped between "not
/// found" and the copy would otherwise be truncated by the copy.
fn open_destination(dst: &Path) -> std::io::Result<(File, bool)> {
    use std::io::ErrorKind;
    match File::open(dst) {
        Ok(file) => Ok((file, false)),
        // Not readable, but perhaps writable, which is all the copy
        // needs. Opening without `truncate` leaves the content alone.
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            Ok((fs::OpenOptions::new().write(true).open(dst)?, false))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dst)
            {
                Ok(file) => Ok((file, true)),
                // Created by someone else meanwhile: identify that one.
                // Or a symlink to a missing file: create that file
                // through the link, as `std::fs::copy` would.
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    let file = fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(dst)?;
                    Ok((file, false))
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// The body of [`copy_mmap`] and `copy_mmap_async`.
pub(crate) fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    use crate::errors::MmapIoError;
    use crate::registry::{same_file, Access, Acquired, Claim};

    // Opened first, so a missing or unreadable source fails before a
    // destination is created.
    let src_file = File::open(src)?;
    let (dst_file, created) = open_destination(dst)?;
    // Remove a destination this call created if the copy does not
    // happen. Never called for a file that existed before.
    let undo = |dst_file: File| {
        drop(dst_file);
        if created {
            let _ = fs::remove_file(dst);
        }
    };

    match same_file(&src_file, &dst_file) {
        Ok(false) => {}
        Ok(true) => {
            return Err(MmapIoError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source and destination are the same file",
            )));
        }
        Err(e) => {
            undo(dst_file);
            return Err(e.into());
        }
    }
    drop(src_file);

    // A checked write claim: refused while any `MemoryMappedFile` maps
    // the destination, and while it is held no checked mapping of the
    // destination can be created, so none appears mid-copy.
    let claim = match Claim::acquire_with_len(&dst_file, Access::Write, true)
        .map(|(acquired, _len)| acquired)
    {
        Ok(Acquired::Claimed(claim)) => claim,
        Ok(Acquired::Refused(_)) => {
            // An existing file, or one this call created and another
            // mapping has taken over since; it is left untouched.
            return Err(MmapIoError::InvalidMode(
                "the destination file is mapped by a MemoryMappedFile in this process; \
                 copying over it would change or truncate the bytes behind that mapping's \
                 borrows (drop the mapping first, or write through it)",
            ));
        }
        Err(e) => {
            undo(dst_file);
            return Err(e.into());
        }
    };

    // Windows opens the copy destination without sharing, so our handle
    // must be closed first. The claim then outlives the handle for the
    // length of the copy. That is harmless: a file id is only reused
    // after the file is deleted, and the worst outcome is one spurious
    // refusal of a mapping of that new file. Windows also refuses, by
    // itself, to overwrite a file that has a mapped view.
    let held = if cfg!(windows) {
        drop(dst_file);
        None
    } else {
        Some(dst_file)
    };

    let copied = fs::copy(src, dst);

    // Released while the file is still open on Unix (see `Inner::claim`
    // in `crate::mmap` for why the order matters there).
    drop(claim);
    drop(held);

    match copied {
        Ok(_) => Ok(()),
        Err(e) => {
            if created {
                let _ = fs::remove_file(dst);
            }
            Err(e.into())
        }
    }
}

/// Delete the file backing a mapping path. The mapping itself should be dropped by users before invoking this.
/// On Unix, deleting an open file keeps the data until last handle drops; prefer dropping mappings before deleting.
///
/// # Errors
///
/// Returns `MmapIoError::Io` if the delete operation fails.
#[deprecated(
    since = "1.3.0",
    note = "deletes a file, it does not unmap anything; use `std::fs::remove_file`. Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
)]
pub fn delete_mmap<P: AsRef<Path>>(path: P) -> Result<()> {
    fs::remove_file(path)?;
    Ok(())
}

#[cfg(feature = "async")]
pub mod r#async {
    //! Runtime-agnostic async helpers for file lifecycle operations.
    //!
    //! Since 0.9.11 these wrap `std::fs` calls inside
    //! `blocking::unblock`, which dispatches to a dedicated thread
    //! pool managed by the `blocking` crate. The pool is shared
    //! with every other crate using `blocking` (smol, async-net,
    //! async-fs, etc.) and does not require a specific async
    //! runtime. Works on tokio, smol, async-std, or any future
    //! executor that drives `Future`s to completion.
    use std::fs;
    use std::path::{Path, PathBuf};

    use crate::errors::{MmapIoError, Result};
    use crate::mmap::MemoryMappedFile;

    /// Create a new file with the specified size asynchronously, then map it RW.
    ///
    /// Same behavior as [`MemoryMappedFile::create_rw`] (truncates an
    /// existing file), run on the `blocking` thread pool. The size is
    /// validated before the file is touched.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::ResizeFailed` if `size` is zero or exceeds
    /// the maximum safe size; otherwise errors from the underlying
    /// filesystem call or mapping.
    pub async fn create_mmap_async<P: AsRef<Path>>(path: P, size: u64) -> Result<MemoryMappedFile> {
        let path: PathBuf = path.as_ref().to_path_buf();
        blocking::unblock(move || MemoryMappedFile::create_rw(&path, size)).await
    }

    /// Copy a file asynchronously. Same checks as
    /// [`copy_mmap`](crate::copy_mmap): a destination that a
    /// `MemoryMappedFile` in this process maps is refused (since 1.3.0).
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::InvalidMode` if the destination is mapped
    /// in this process, and `MmapIoError::Io` if the copy fails or the
    /// source and destination are the same file.
    #[deprecated(
        since = "1.3.0",
        note = "copies files, it does not map them; use `std::fs::copy` on your executor's blocking pool. Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
    )]
    pub async fn copy_mmap_async<P: AsRef<Path>>(src: P, dst: P) -> Result<()> {
        let src: PathBuf = src.as_ref().to_path_buf();
        let dst: PathBuf = dst.as_ref().to_path_buf();
        blocking::unblock(move || super::copy_file(&src, &dst)).await
    }

    /// Delete a file asynchronously.
    ///
    /// # Errors
    ///
    /// Returns `MmapIoError::Io` if the underlying delete operation fails.
    #[deprecated(
        since = "1.3.0",
        note = "deletes a file, it does not unmap anything; use `std::fs::remove_file` on your executor's blocking pool. Removed in 2.0, see docs/MIGRATION_1.x_TO_2.0.md"
    )]
    pub async fn delete_mmap_async<P: AsRef<Path>>(path: P) -> Result<()> {
        let path: PathBuf = path.as_ref().to_path_buf();
        blocking::unblock(move || fs::remove_file(path).map_err(MmapIoError::Io)).await
    }
}
