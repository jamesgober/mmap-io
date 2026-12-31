//! Opening files so that only one handle can commit, and positioned I/O.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

use crate::error::{Error, Result};

/// Opens the data file. On Unix this takes the lock that keeps a second
/// handle out; it goes away with the last descriptor.
pub(crate) fn open_data(path: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(create)
        .open(path)?;
    lock(&file)?;
    Ok(file)
}

/// Opens the journal, or makes an empty one. On Windows this handle is the
/// lock: nobody else may open the journal for writing while it lives.
pub(crate) fn open_journal(path: &Path) -> Result<(File, bool)> {
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let opened = match options.open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            options.create_new(true).open(path).map(|f| (f, true))
        }
        other => other.map(|f| (f, false)),
    };
    opened.map_err(|e| if in_use(&e) { Error::InUse } else { e.into() })
}

#[cfg(windows)]
fn in_use(e: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) || e.kind() == io::ErrorKind::AlreadyExists
}

#[cfg(not(windows))]
fn in_use(_: &io::Error) -> bool {
    false
}

#[cfg(unix)]
fn lock(file: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: `flock` only reads its two integer arguments, and the
        // descriptor is open for as long as `file` is borrowed.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Err(Error::InUse),
            _ => return Err(e.into()),
        }
    }
}

#[cfg(not(unix))]
fn lock(_: &File) -> Result<()> {
    Ok(())
}

/// Makes the names of new files in `path`'s directory durable. Windows has no
/// such call; there the sync of the file itself covers its name on NTFS.
pub(crate) fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    let _ = path;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn write_at(file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

#[cfg(windows)]
pub(crate) fn write_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(crate) fn read_all(mut file: &File) -> io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}
