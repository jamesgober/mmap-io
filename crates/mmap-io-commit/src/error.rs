use std::{fmt, io};

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The operating system refused an operation. Nothing was committed.
    Io(io::Error),
    /// A range lies outside the file.
    OutOfBounds {
        /// First byte asked for.
        offset: u64,
        /// Number of bytes asked for.
        len: u64,
        /// Length of the file.
        total: u64,
    },
    /// Another process, or another handle in this one, has the file open for
    /// commits.
    InUse,
    /// The call would wait for its own thread forever: it was made while the
    /// thread holds a [`View`](crate::View) of the same file, or from inside
    /// a commit of the same file. Nothing was changed.
    WouldDeadlock,
    /// The journal is damaged in a place no power cut explains, or it is not
    /// a journal. Neither file was changed. Finished commits may exist only
    /// in the journal, so keep a copy of both files before you delete it.
    JournalDamaged(String),
    /// The journal holds finished commits for a longer file than this one:
    /// the data file was cut short or replaced. Neither file was changed.
    WrongDataFile {
        /// Length the journal was written for.
        expected: u64,
        /// Length of the data file now.
        found: u64,
    },
    /// Writing to disk failed, now or in an earlier call, and the file takes
    /// no more changes. Reading still works. Open the file again to go on:
    /// every commit that returned `Ok` is there, and the one that failed is
    /// there completely or not at all.
    Stopped(String),
    /// The commit closure gave up; see [`Error::abort`]. Nothing was changed.
    Aborted(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// An error of your own, to leave a commit without changing anything.
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let dir = tempfile::tempdir()?;
    /// use mmap_io_commit::Error;
    /// let file = mmap_io_commit::create(dir.path().join("a"), 4096)?;
    /// let result = file.commit(|tx| {
    ///     tx.write_at(0, b"half")?;
    ///     Err::<(), _>(Error::abort("not enough credit"))
    /// });
    /// assert!(matches!(result, Err(Error::Aborted(_))));
    /// assert_eq!(&file.read(0, 4)?[..], [0; 4]);
    /// # Ok(()) }
    /// ```
    pub fn abort(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self::Aborted(reason.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::OutOfBounds { offset, len, total } => write!(
                f,
                "range out of bounds: offset={offset}, len={len}, file length={total}"
            ),
            Self::InUse => write!(f, "the file is already open for commits"),
            Self::WouldDeadlock => write!(
                f,
                "this thread holds a view of the file or is inside one of its commits"
            ),
            Self::JournalDamaged(what) => write!(f, "the journal is damaged: {what}"),
            Self::WrongDataFile { expected, found } => write!(
                f,
                "the journal belongs to a file of at least {expected} bytes, this one has {found}"
            ),
            Self::Stopped(why) => write!(f, "no more changes after a failed write: {why}"),
            Self::Aborted(why) => write!(f, "commit aborted: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Aborted(e) => Some(&**e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<mmap_io::MmapIoError> for Error {
    fn from(e: mmap_io::MmapIoError) -> Self {
        use mmap_io::MmapIoError as M;
        match e {
            M::Io(e) => Self::Io(e),
            M::OutOfBounds { offset, len, total } => Self::OutOfBounds { offset, len, total },
            other => Self::Io(io::Error::other(other.to_string())),
        }
    }
}
