//! Calls on a mapped file itself, next to those on its mapping.

use std::fs::File;
use std::io;

use crate::os;

/// `fsync` on Unix, `FlushFileBuffers` on Windows.
///
/// On macOS this is weaker than [`File::sync_all`]: the data reaches the
/// drive but may still sit in the drive's own cache. It is as strong as
/// `msync`, and unlike `msync` it reports that the pages of a mapping could
/// not be written because the volume is full. Elsewhere it waits for the
/// drive.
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
/// mmap_lib::file::fsync(&file)?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn fsync(file: &File) -> io::Result<()> {
    os::fsync(file)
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
