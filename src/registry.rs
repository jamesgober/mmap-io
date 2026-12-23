//! Process-wide registry of the files mapped by [`MemoryMappedFile`]
//! (since 1.2.0).
//!
//! Every `MemoryMappedFile` keeps a [`Claim`] on the file it maps,
//! keyed by the file's identity (device and inode on Unix, volume
//! serial number and file id on Windows), not by its path. Clones of one
//! handle share one claim. The registry is what lets the safe
//! constructors refuse to create a second mapping that could change or
//! truncate the bytes behind a live `&[u8]` of the first:
//!
//! - a read claim (`ReadOnly`, `CopyOnWrite`) is refused while a write
//!   claim on the same file exists;
//! - a write claim (`ReadWrite`) is refused while any other claim on the
//!   same file exists.
//!
//! A claim taken through
//! [`MemoryMappedFileBuilder::allow_aliasing`](crate::mmap::MemoryMappedFileBuilder::allow_aliasing)
//! is not checked, but it is still recorded, so later checked opens see
//! it.
//!
//! The registry only knows about mappings made by this crate in this
//! process. Other processes, and `std::fs` writes in this process, are
//! outside it; see `docs/SAFETY.md`.
//!
//! [`MemoryMappedFile`]: crate::MemoryMappedFile

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// Identity of an open file, independent of the path used to open it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileId {
    volume: u64,
    file: u128,
}

/// What a mapping can do to the bytes of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// The mapping never changes the file (`ReadOnly`, `CopyOnWrite`).
    Read,
    /// The mapping writes to the file and may resize it (`ReadWrite`).
    Write,
}

#[derive(Debug, Default)]
struct Counts {
    readers: usize,
    writers: usize,
}

impl Counts {
    fn total(&self) -> usize {
        self.readers + self.writers
    }
}

type Table = HashMap<FileId, Counts>;

fn table() -> MutexGuard<'static, Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        // The table holds plain counters and every update completes
        // before the guard is released, so a poisoned lock still holds a
        // consistent table.
        .unwrap_or_else(PoisonError::into_inner)
}

/// How many write claims (on any file) have been released. Only the
/// holder of a write claim changes a file's length, so a length read
/// while this number stands still, and followed by a successful claim,
/// is still the file's length (see [`Claim::acquire_with_len`]). Changed
/// only while the table is locked.
static WRITE_RELEASES: AtomicU64 = AtomicU64::new(0);

/// Why a checked claim was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Conflict {
    /// A writable mapping of the file exists.
    Writer,
    /// Another mapping of the file exists and a writable one was asked
    /// for.
    Mapped,
}

impl Conflict {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Conflict::Writer => {
                "the file is already mapped read-write by another MemoryMappedFile in this \
                 process; a second mapping could see its bytes change under a borrow \
                 (open it through the existing handle, or see MemoryMappedFileBuilder::allow_aliasing)"
            }
            Conflict::Mapped => {
                "the file is already mapped by another MemoryMappedFile in this process; a \
                 read-write mapping needs exclusive access (open it through the existing \
                 handle, or see MemoryMappedFileBuilder::allow_aliasing)"
            }
        }
    }
}

/// Result of [`Claim::acquire_with_len`].
pub(crate) enum Acquired {
    Claimed(Claim),
    Refused(Conflict),
}

/// One mapping's registration. Released when dropped.
#[derive(Debug)]
pub(crate) struct Claim {
    /// `None` on targets where the file identity cannot be read; such
    /// claims are not tracked.
    id: Option<FileId>,
    access: Access,
    checked: bool,
}

impl Claim {
    /// Register a mapping of `file` with `access`. With `checked`, refuse
    /// it if it conflicts with a mapping that already exists.
    ///
    /// Also returns the file's length, read together with its identity.
    /// On Unix both come from one `fstat`, so a caller that needs the
    /// length does not ask the OS a second time.
    ///
    /// The length is current as of the claim: no `MemoryMappedFile` of
    /// this process has changed it since, and with a checked claim none
    /// can while the claim is held. The identity is needed before the
    /// claim can be taken, so the length is first read before it too, and
    /// a writer may resize the file and go away in between. A writer that
    /// is still there makes a checked claim fail; one that has gone has
    /// moved [`WRITE_RELEASES`], and the length is then read again under
    /// the claim.
    ///
    /// # Errors
    ///
    /// The OS error if the file's identity or length cannot be read.
    pub(crate) fn acquire_with_len(
        file: &File,
        access: Access,
        checked: bool,
    ) -> io::Result<(Acquired, u64)> {
        // Acquire: a release this load sees happened, resizes included,
        // before the length is read below.
        let releases = WRITE_RELEASES.load(Ordering::Acquire);
        let (id, mut len) = file_id_and_len(file)?;
        #[cfg(test)]
        race_probe::before_register();
        let (acquired, releases_now) = Self::register(id, access, checked);
        if releases_now != releases && matches!(acquired, Acquired::Claimed(_)) {
            len = file.metadata()?.len();
        }
        Ok((acquired, len))
    }

    /// Register `id` (see [`acquire_with_len`](Self::acquire_with_len)).
    /// Also returns [`WRITE_RELEASES`] as of the registration.
    fn register(id: Option<FileId>, access: Access, checked: bool) -> (Acquired, u64) {
        let mut table = table();
        let releases = WRITE_RELEASES.load(Ordering::Relaxed);
        let Some(key) = id else {
            let claim = Claim {
                id,
                access,
                checked,
            };
            return (Acquired::Claimed(claim), releases);
        };
        let counts = table.entry(key).or_default();
        if checked {
            let conflict = match access {
                Access::Read if counts.writers > 0 => Some(Conflict::Writer),
                Access::Write if counts.total() > 0 => Some(Conflict::Mapped),
                _ => None,
            };
            if let Some(conflict) = conflict {
                if counts.total() == 0 {
                    table.remove(&key);
                }
                return (Acquired::Refused(conflict), releases);
            }
        }
        match access {
            Access::Read => counts.readers += 1,
            Access::Write => counts.writers += 1,
        }
        let claim = Claim {
            id,
            access,
            checked,
        };
        (Acquired::Claimed(claim), releases)
    }

    /// Whether the claim was checked for conflicts when it was taken.
    pub(crate) fn is_checked(&self) -> bool {
        self.checked
    }

    /// Whether another mapping (any other `MemoryMappedFile`, not a clone
    /// of this one) of the same file is registered right now.
    pub(crate) fn has_others(&self) -> bool {
        let Some(key) = self.id else {
            return false;
        };
        table().get(&key).is_some_and(|c| c.total() > 1)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        #[cfg(test)]
        race_probe::before_release();
        let mut table = table();
        if self.access == Access::Write {
            WRITE_RELEASES.fetch_add(1, Ordering::Release);
        }
        let Some(key) = self.id else {
            return;
        };
        if let Some(counts) = table.get_mut(&key) {
            match self.access {
                Access::Read => counts.readers = counts.readers.saturating_sub(1),
                Access::Write => counts.writers = counts.writers.saturating_sub(1),
            }
            if counts.total() == 0 {
                table.remove(&key);
            }
        }
    }
}

/// Whether `a` and `b` are the same file, whatever paths they were
/// opened through (hard links, `./`, symlinks). `false` on targets where
/// the identity cannot be read.
///
/// # Errors
///
/// The OS error if a file's identity cannot be read.
pub(crate) fn same_file(a: &File, b: &File) -> io::Result<bool> {
    Ok(match (file_id_and_len(a)?.0, file_id_and_len(b)?.0) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    })
}

/// Device, inode and length of `file`, from one `fstat`.
#[cfg(unix)]
fn file_id_and_len(file: &File) -> io::Result<(Option<FileId>, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let id = FileId {
        volume: meta.dev(),
        file: u128::from(meta.ino()),
    };
    Ok((Some(id), meta.len()))
}

/// Identity and length of `file`. Windows has no single call that gives
/// the 128-bit file id and the size, so this is two calls there.
#[cfg(windows)]
fn file_id_and_len(file: &File) -> io::Result<(Option<FileId>, u64)> {
    let id = file_id(file)?;
    Ok((id, file.metadata()?.len()))
}

/// No file identity on this target; the length is still read.
#[cfg(not(any(unix, windows)))]
fn file_id_and_len(file: &File) -> io::Result<(Option<FileId>, u64)> {
    Ok((None, file.metadata()?.len()))
}

/// Volume serial number and file id of `file`.
#[cfg(windows)]
fn file_id(file: &File) -> io::Result<Option<FileId>> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    /// `FILE_ID_INFO` (winbase.h).
    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: u64,
        file_id: [u8; 16],
    }

    /// `BY_HANDLE_FILE_INFORMATION` (fileapi.h). The three `FILETIME`s
    /// are two `DWORD`s each.
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        times: [u32; 6],
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    /// `FileIdInfo` in `FILE_INFO_BY_HANDLE_CLASS`.
    const FILE_ID_INFO_CLASS: i32 = 18;

    extern "system" {
        fn GetFileInformationByHandleEx(
            file: *mut c_void,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation)
            -> i32;
    }

    let handle = file.as_raw_handle();
    let mut info = FileIdInfo {
        volume_serial_number: 0,
        file_id: [0; 16],
    };
    // SAFETY: `handle` is the open handle owned by `file`, which is
    // borrowed for the call. `info` is a writable `FILE_ID_INFO` and the
    // size passed is its exact size, as `GetFileInformationByHandleEx`
    // requires for the `FileIdInfo` class. The call only writes `info`.
    // Reference: https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getfileinformationbyhandleex
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.cast(),
            FILE_ID_INFO_CLASS,
            (&mut info as *mut FileIdInfo).cast(),
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    if ok != 0 {
        return Ok(Some(FileId {
            volume: info.volume_serial_number,
            file: u128::from_le_bytes(info.file_id),
        }));
    }
    // File systems without 128-bit ids (FAT, some network file
    // systems) still report the 64-bit index.
    let mut info = ByHandleFileInformation {
        file_attributes: 0,
        times: [0; 6],
        volume_serial_number: 0,
        file_size_high: 0,
        file_size_low: 0,
        number_of_links: 0,
        file_index_high: 0,
        file_index_low: 0,
    };
    // SAFETY: `handle` is the open handle owned by `file`, borrowed for
    // the call, and `info` is a writable `BY_HANDLE_FILE_INFORMATION`.
    // The call only writes `info`.
    // Reference: https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-getfileinformationbyhandle
    let ok = unsafe { GetFileInformationByHandle(handle.cast(), &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(FileId {
        volume: u64::from(info.volume_serial_number),
        file: (u128::from(info.file_index_high) << 32) | u128::from(info.file_index_low),
    }))
}

/// Test-only: run a closure on this thread at a point too narrow to hit
/// by chance.
#[cfg(test)]
pub(crate) mod race_probe {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static BEFORE_REGISTER: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static BEFORE_RELEASE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `hook` once, when this thread next releases a claim, before
    /// the claim is gone.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set_before_release(hook: impl FnOnce() + 'static) {
        BEFORE_RELEASE.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_release() {
        let hook = BEFORE_RELEASE.with(|h| h.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Run `hook` once, in this thread's next claim, between reading the
    /// file's length and registering the claim.
    pub(crate) fn set_before_register(hook: impl FnOnce() + 'static) {
        BEFORE_REGISTER.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_register() {
        // Taken first: the hook may take claims itself.
        let hook = BEFORE_REGISTER.with(|h| h.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// Opens that race with a writable mapping which changes the file's
/// length and is then dropped: the writer is gone when the claim is
/// taken, so nothing is refused, and the new mapping must use the length
/// the writer left.
#[cfg(test)]
mod length_race_tests {
    use super::race_probe::set_before_register;
    use crate::{MemoryMappedFile, MmapIoError};

    /// 1.3.0 mapped 8192 bytes of a file that was 4096 long by then, and
    /// `as_slice(4096, 1)` passed its bounds check and raised `SIGBUS`.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn an_open_that_races_with_a_shrink_maps_the_new_length() {
        let dir = tempfile::tempdir().expect("tempdir");
        for open in [MemoryMappedFile::open_ro, MemoryMappedFile::open_rw] {
            let path = dir.path().join("shrink.bin");
            let writer = MemoryMappedFile::create_rw(&path, 8192).expect("create");
            set_before_register(move || {
                writer.resize(4096).expect("shrink");
                drop(writer);
            });
            let map = open(path.clone()).expect("open");
            assert_eq!(map.len(), 4096);
            assert!(matches!(
                map.as_slice(4096, 1),
                Err(MmapIoError::OutOfBounds { .. })
            ));
        }
    }

    /// Once a claim is released another thread may create or shrink a
    /// mapping of the file, and Windows refuses to truncate a file that
    /// has a mapped view: the view must be gone by then.
    #[cfg(windows)]
    #[test]
    fn a_dropped_mapping_is_unmapped_before_its_claim_is_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("order.bin");
        let map = MemoryMappedFile::create_rw(&path, 8192).expect("create");
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = std::rc::Rc::clone(&ran);
        super::race_probe::set_before_release(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("open");
            file.set_len(1).expect("the view is still mapped");
            flag.set(true);
        });
        drop(map);
        assert!(ran.get());
    }

    /// 1.3.0 took the file for empty and "extended" it to 4096 bytes,
    /// which cut off what the other mapping had written.
    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    fn open_or_create_never_truncates_a_file_filled_meanwhile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("grow.bin");
        std::fs::write(&path, b"").expect("empty file");
        let other = path.clone();
        set_before_register(move || {
            let writer = MemoryMappedFile::open_or_create(&other, 8192).expect("other");
            writer.update_region(8000, b"kept").expect("write");
        });
        let map = MemoryMappedFile::open_or_create(&path, 4096).expect("open_or_create");
        assert_eq!(map.len(), 8192, "truncated to its own default size");
        assert_eq!(&*map.as_slice(8000, 4).expect("read"), b"kept");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(file: &File, access: Access, checked: bool) -> Option<Claim> {
        match Claim::acquire_with_len(file, access, checked).expect("file id") {
            (Acquired::Claimed(c), _) => Some(c),
            (Acquired::Refused(_), _) => None,
        }
    }

    #[cfg_attr(miri, ignore = "file metadata syscalls are not supported by Miri")]
    #[test]
    fn readers_share_writers_exclude() {
        let file = tempfile::tempfile().expect("tempfile");
        let other = file.try_clone().expect("clone handle");
        let r1 = claim(&file, Access::Read, true).expect("first reader");
        let r2 = claim(&other, Access::Read, true).expect("readers share");
        assert!(r1.has_others());
        assert!(claim(&file, Access::Write, true).is_none());
        drop((r1, r2));
        let w = claim(&file, Access::Write, true).expect("alone");
        assert!(!w.has_others());
        assert!(claim(&other, Access::Read, true).is_none());
        assert!(claim(&other, Access::Write, true).is_none());
        let unchecked = claim(&other, Access::Read, false).expect("unchecked");
        assert!(!unchecked.is_checked());
        assert!(w.has_others());
        drop(unchecked);
        assert!(!w.has_others());
        drop(w);
        assert!(claim(&file, Access::Write, true).is_some());
    }

    #[cfg_attr(miri, ignore = "file metadata syscalls are not supported by Miri")]
    #[test]
    fn the_length_is_returned_with_the_claim() {
        let file = tempfile::tempfile().expect("tempfile");
        file.set_len(12_345).expect("set_len");
        let (acquired, len) = Claim::acquire_with_len(&file, Access::Read, true).expect("file id");
        assert!(matches!(acquired, Acquired::Claimed(_)));
        assert_eq!(len, 12_345);
    }

    #[cfg_attr(miri, ignore = "file metadata syscalls are not supported by Miri")]
    #[test]
    fn distinct_files_do_not_conflict() {
        let a = tempfile::tempfile().expect("tempfile");
        let b = tempfile::tempfile().expect("tempfile");
        let _wa = claim(&a, Access::Write, true).expect("a");
        let _wb = claim(&b, Access::Write, true).expect("b");
    }
}
