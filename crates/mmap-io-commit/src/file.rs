use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use mmap_io::{MappedSlice, MemoryMappedFile, MmapMode};

use crate::error::{Error, Result};
use crate::held::{self, Held};
use crate::journal::{Journal, Storage, Writes, RECORD_HEADER, WRITE_HEADER};
use crate::os;

const DEFAULT_JOURNAL: u64 = 4 << 20;

/// Settings for opening a file; [`create`] and [`open`] use the defaults.
#[derive(Debug, Clone)]
pub struct Options {
    journal_capacity: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            journal_capacity: DEFAULT_JOURNAL,
        }
    }
}

impl Options {
    /// The defaults: a journal of 4 MiB.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Size of the journal in bytes, for a journal that does not exist yet.
    ///
    /// Each commit takes its bytes plus 64, plus 16 per write, rounded up to
    /// 4096. A full journal makes one commit wait until the data file is
    /// synced, so a larger one makes that pause rarer and recovery longer. A
    /// commit that does not fit makes the journal grow.
    #[must_use]
    pub fn journal_capacity(mut self, bytes: u64) -> Self {
        self.journal_capacity = bytes;
        self
    }

    /// See [`create`].
    ///
    /// # Errors
    ///
    /// As for [`create`].
    pub fn create(&self, path: impl AsRef<Path>, len: u64) -> Result<CommitFile> {
        let path = path.as_ref();
        if len == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "length is zero").into());
        }
        // A journal without its data file may hold the only copy of commits.
        let journal = journal_path(path);
        if journal.exists() {
            let why = format!("{} is left from another file", journal.display());
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, why).into());
        }
        let data = os::open_data(path, true)?;
        let made = data
            .set_len(1)
            .map_err(Error::from)
            .and_then(|()| self.finish(path, data, Some(len)));
        if made.is_err() {
            // Both files are ours and empty: `create_new` made the first.
            let _ = std::fs::remove_file(journal);
            let _ = std::fs::remove_file(path);
        }
        made
    }

    /// See [`open`].
    ///
    /// # Errors
    ///
    /// As for [`open`].
    pub fn open(&self, path: impl AsRef<Path>) -> Result<CommitFile> {
        let path = path.as_ref();
        self.finish(path, os::open_data(path, false)?, None)
    }

    fn finish(&self, path: &Path, data: File, grow_to: Option<u64>) -> Result<CommitFile> {
        // Through a symbolic link, the journal sits next to the real file.
        let path = std::fs::canonicalize(path)?;
        let journal_path = journal_path(&path);
        if data.metadata()?.len() == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "the file is empty").into());
        }
        // Before mapping: on Windows this is what finds a second handle.
        let (journal, new) = os::open_journal(&journal_path)?;
        let map = MemoryMappedFile::from_file(data.try_clone()?, MmapMode::ReadWrite, &path)?;
        if let Some(len) = grow_to {
            // Reserves the disk space, so a full disk fails here.
            map.resize(len)?;
            data.sync_all()?;
        }
        let files = Files { map, data, journal };
        let state = if new {
            Journal::create(&files, self.journal_capacity)?
        } else {
            Journal::recover(&files, self.journal_capacity)?
        };
        // Also for a journal that was there: the process that made it may
        // have been killed before this step.
        os::sync_parent(&path)?;
        Ok(CommitFile {
            id: held::new_id(),
            files,
            journal_path,
            state: Mutex::new(State {
                journal: state,
                buf: Vec::new(),
            }),
        })
    }
}

fn journal_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(".commit-journal");
    name.into()
}

/// Makes a new file of `len` zero bytes, and its journal next to it.
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// let file = mmap_io_commit::create(dir.path().join("state.bin"), 1 << 20)?;
/// assert_eq!(file.len(), 1 << 20);
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// [`Error::Io`] if the file or its journal exists already, if `len` is zero,
/// or if the disk has no room for `len` bytes.
pub fn create(path: impl AsRef<Path>, len: u64) -> Result<CommitFile> {
    Options::new().create(path, len)
}

/// Opens an existing file for commits.
///
/// Commits that finished before a crash are applied, an unfinished one is
/// dropped. The file may be any file that is not empty; if it has no journal
/// yet, it gets one.
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("state.bin");
/// std::fs::write(&path, b"any existing file")?;
/// let file = mmap_io_commit::open(&path)?;
/// assert_eq!(&file.read(4, 8)?[..], b"existing");
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// [`Error::Io`] if the file is missing or empty, [`Error::InUse`] if it is
/// open for commits already, and [`Error::JournalDamaged`] or
/// [`Error::WrongDataFile`] if the journal cannot be applied safely.
pub fn open(path: impl AsRef<Path>) -> Result<CommitFile> {
    Options::new().open(path)
}

struct Files {
    map: MemoryMappedFile,
    data: File,
    journal: File,
}

impl Storage for Files {
    fn journal_read(&self) -> io::Result<Vec<u8>> {
        os::read_all(&self.journal)
    }

    fn journal_write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        os::write_at(&self.journal, offset, data)
    }

    fn journal_sync(&self) -> io::Result<()> {
        self.journal.sync_data()
    }

    fn data_len(&self) -> u64 {
        self.map.len()
    }

    fn apply(&self, writes: Writes<'_>) -> io::Result<()> {
        // One guard for all writes: a reader sees the whole commit or
        // nothing of it.
        let mut all = self
            .map
            .as_slice_mut(0, self.map.len())
            .map_err(io::Error::other)?;
        for (offset, data) in writes {
            let target = usize::try_from(offset)
                .ok()
                .and_then(|o| all.get_mut(o..o.checked_add(data.len())?))
                .ok_or_else(|| io::Error::other("a write lies outside the file"))?;
            target.copy_from_slice(data);
        }
        Ok(())
    }

    fn data_sync(&self) -> io::Result<()> {
        self.map.flush().map_err(io::Error::other)?;
        // There `flush` stops at the drive's cache; this call empties it.
        #[cfg(target_vendor = "apple")]
        self.data.sync_data()?;
        Ok(())
    }
}

struct State {
    journal: Journal,
    /// The record being built; kept to save an allocation per commit.
    buf: Vec<u8>,
}

/// A memory-mapped file whose changes are all-or-nothing.
///
/// Made by [`create`], [`open`] or [`Options`]. Share it between threads by
/// reference or in an `Arc`: reads run side by side, commits one after the
/// other.
///
/// Dropping it syncs the data file and empties the journal, and cannot
/// report a failure; [`close`](Self::close) can. No commit is lost either
/// way: the journal keeps it until the data file has it.
pub struct CommitFile {
    id: usize,
    files: Files,
    journal_path: PathBuf,
    state: Mutex<State>,
}

impl std::fmt::Debug for CommitFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitFile")
            .field("len", &self.len())
            .field("journal", &self.journal_path)
            .finish_non_exhaustive()
    }
}

impl CommitFile {
    /// Length of the file in bytes.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.files.map.len()
    }

    /// Always `false`: an empty file cannot be opened.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Where the journal is. Copy or move it together with the file, or
    /// [`close`](Self::close) first: then it holds nothing.
    #[must_use]
    pub fn journal_path(&self) -> &Path {
        &self.journal_path
    }

    /// Borrows `len` bytes at `offset`, without copying them.
    ///
    /// The bytes do not change while the view lives, and never show a commit
    /// half done. In return a commit waits, after it is safely on disk, until
    /// every view is dropped. Keep views short.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let dir = tempfile::tempdir()?;
    /// let file = mmap_io_commit::create(dir.path().join("a"), 4096)?;
    /// file.commit(|tx| tx.write_at(10, b"hello"))?;
    /// assert_eq!(&file.read(10, 5)?[..], b"hello");
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] if the range does not lie in the file.
    pub fn read(&self, offset: u64, len: u64) -> Result<View<'_>> {
        let bytes = self.files.map.as_slice(offset, len)?;
        Ok(View {
            bytes,
            _held: Held::new(self.id),
        })
    }

    /// Copies the bytes at `offset` into `buf`.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] if the range does not lie in the file.
    pub fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        Ok(self.files.map.read_into(offset, buf)?)
    }

    /// Changes the file: all writes made in `change`, or none.
    ///
    /// When this returns `Ok`, the changes survive a crash and a power cut.
    /// If `change` returns an error or panics, nothing was changed. Only one
    /// commit runs at a time, so what `change` reads through the transaction
    /// cannot be changed by another commit before it is done.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let dir = tempfile::tempdir()?;
    /// # let accounts = mmap_io_commit::create(dir.path().join("a"), 4096)?;
    /// # accounts.commit(|tx| tx.write_at(0, &100u64.to_le_bytes()))?;
    /// // Move 30 from the first account to the second.
    /// accounts.commit(|tx| {
    ///     let (mut a, mut b) = ([0; 8], [0; 8]);
    ///     tx.read_into(0, &mut a)?;
    ///     tx.read_into(8, &mut b)?;
    ///     tx.write_at(0, &(u64::from_le_bytes(a) - 30).to_le_bytes())?;
    ///     tx.write_at(8, &(u64::from_le_bytes(b) + 30).to_le_bytes())
    /// })?;
    /// # assert_eq!(accounts.read(0, 16)?[..], [70, 0, 0, 0, 0, 0, 0, 0, 30, 0, 0, 0, 0, 0, 0, 0]);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Whatever `change` returns; [`Error::WouldDeadlock`] if this thread
    /// holds a [`View`] of the file or is inside a commit of it;
    /// [`Error::Io`] if the journal had to grow and could not;
    /// [`Error::Stopped`] if writing to disk failed.
    pub fn commit<T>(&self, change: impl FnOnce(&mut Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut state = self.lock()?;
        let State { journal, buf } = &mut *state;
        journal.check()?;
        buf.clear();
        buf.resize(RECORD_HEADER, 0);
        let inside = Held::new(self.id);
        let mut tx = Transaction {
            map: &self.files.map,
            len: self.len(),
            buf,
        };
        let value = change(&mut tx)?;
        drop(inside);
        // `change` may have kept a view, also in the value it returns.
        self.refuse_deadlock()?;
        if buf.len() > RECORD_HEADER {
            journal.commit(&self.files, buf)?;
            // Do not hold on to the memory of one huge commit.
            if buf.capacity() as u64 > DEFAULT_JOURNAL {
                *buf = Vec::new();
            }
        }
        Ok(value)
    }

    /// Makes the file longer; the new bytes are zero.
    ///
    /// Waits for every [`View`] to be dropped. Does nothing if the file is
    /// that long already.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if there is no room on the disk; [`Error::WouldDeadlock`]
    /// and [`Error::Stopped`] as for [`commit`](Self::commit).
    pub fn grow_to(&self, len: u64) -> Result<()> {
        let mut state = self.lock()?;
        state.journal.check()?;
        if len > self.len() {
            self.files.map.resize(len)?;
            // On disk before a commit can rely on the new length.
            let synced = self.files.data.sync_all();
            state.journal.stop("syncing the new length", synced)?;
        }
        Ok(())
    }

    /// Syncs the data file and empties the journal.
    ///
    /// Never needed for safety. Call it at a quiet moment to spare a later
    /// commit the pause, or before you copy the file while it is open.
    ///
    /// # Errors
    ///
    /// [`Error::WouldDeadlock`] and [`Error::Stopped`] as for
    /// [`commit`](Self::commit).
    pub fn checkpoint(&self) -> Result<()> {
        self.lock()?.journal.checkpoint(&self.files)
    }

    /// Syncs the data file, empties the journal and closes both.
    ///
    /// # Errors
    ///
    /// [`Error::Stopped`] if writing to disk fails, now or earlier. No commit
    /// is lost: the next [`open`] applies the journal.
    pub fn close(self) -> Result<()> {
        self.checkpoint()
    }

    fn refuse_deadlock(&self) -> Result<()> {
        if Held::count(self.id) == 0 {
            Ok(())
        } else {
            Err(Error::WouldDeadlock)
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>> {
        self.refuse_deadlock()?;
        // A panic in a commit closure leaves nothing half done: the journal
        // is only touched after it.
        Ok(self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Drop for CommitFile {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        // On failure the journal still has every commit.
        let _ = state.journal.checkpoint(&self.files);
    }
}

/// Bytes borrowed from the file by [`CommitFile::read`].
///
/// It stays on the thread that made it. To let other threads read, give them
/// the `&[u8]` it derefs to, for example with `std::thread::scope`.
pub struct View<'a> {
    bytes: MappedSlice<'a>,
    _held: Held,
}

impl Deref for View<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

impl AsRef<[u8]> for View<'_> {
    fn as_ref(&self) -> &[u8] {
        self
    }
}

impl std::fmt::Debug for View<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "View({} bytes)", self.len())
    }
}

/// The changes of one [`commit`](CommitFile::commit), kept in memory until
/// its closure returns.
pub struct Transaction<'a> {
    map: &'a MemoryMappedFile,
    len: u64,
    buf: &'a mut Vec<u8>,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("writes", &Writes(&self.buf[RECORD_HEADER..]).count())
            .finish_non_exhaustive()
    }
}

impl Transaction<'_> {
    /// Writes `data` at `offset` when the commit finishes. Where writes
    /// overlap, the last one counts.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] if the range does not lie in the file.
    pub fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.check(offset, data.len())?;
        if !data.is_empty() {
            self.buf.reserve(WRITE_HEADER + data.len());
            self.buf.extend_from_slice(&offset.to_le_bytes());
            self.buf
                .extend_from_slice(&(data.len() as u64).to_le_bytes());
            self.buf.extend_from_slice(data);
        }
        Ok(())
    }

    /// Copies the bytes at `offset` into `buf`, with the writes made so far
    /// in this transaction.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] if the range does not lie in the file.
    pub fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.check(offset, buf.len())?;
        self.map.read_into(offset, buf)?;
        let end = offset + buf.len() as u64;
        for (at, data) in Writes(&self.buf[RECORD_HEADER..]) {
            let from = at.max(offset);
            let to = (at + data.len() as u64).min(end);
            if from < to {
                buf[(from - offset) as usize..(to - offset) as usize]
                    .copy_from_slice(&data[(from - at) as usize..(to - at) as usize]);
            }
        }
        Ok(())
    }

    fn check(&self, offset: u64, len: usize) -> Result<()> {
        match offset.checked_add(len as u64) {
            Some(end) if end <= self.len => Ok(()),
            _ => Err(Error::OutOfBounds {
                offset,
                len: len as u64,
                total: self.len,
            }),
        }
    }
}
