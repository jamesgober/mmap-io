//! [`Error`]: what failed, in which operation, and on which file.

use std::fmt;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// What went wrong, for code that decides what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The system refused a call. [`Error::io`] has its answer.
    Io,
    /// This process already maps the file in a way that does not go together
    /// with what was asked for: a writable map allows no other map.
    AlreadyMapped,
    /// The file is shorter than the map. Somebody shortened it, and reading
    /// the missing bytes would kill the process.
    Truncated,
    /// The size does not fit in the address space of this process.
    InvalidSize,
    /// The range is not inside the map. [`Error::range`] has it.
    OutOfBounds,
    /// A value of this type cannot start at this offset, or the range does
    /// not hold a whole number of them.
    Misaligned,
}

/// The error of every 2.0 function.
///
/// As large as a pointer, so a `Result` costs next to nothing when all goes
/// well.
///
/// # Example
///
/// ```
/// use mmap_io::ErrorKind;
///
/// let error = mmap_io::open("no/such/file").unwrap_err();
/// assert_eq!(error.kind(), ErrorKind::Io);
/// assert_eq!(error.op(), Some("open"));
/// assert_eq!(error.io().unwrap().kind(), std::io::ErrorKind::NotFound);
/// ```
pub struct Error(Box<Inner>);

struct Inner {
    kind: ErrorKind,
    op: &'static str,
    path: Option<PathBuf>,
    range: Option<Range<u64>>,
    /// What to say when there is no `io`.
    message: String,
    io: Option<io::Error>,
}

impl Error {
    pub(super) fn io_in(op: &'static str, path: Option<&Path>, io: io::Error) -> Self {
        // The base crate refuses sizes itself, without asking the system.
        let size = io.kind() == io::ErrorKind::InvalidInput && io.raw_os_error().is_none();
        let kind = if size {
            ErrorKind::InvalidSize
        } else {
            ErrorKind::Io
        };
        Self(Box::new(Inner {
            kind,
            op,
            path: path.map(Path::to_path_buf),
            range: None,
            message: String::new(),
            io: Some(io),
        }))
    }

    pub(super) fn new(
        kind: ErrorKind,
        op: &'static str,
        path: Option<&Path>,
        message: String,
    ) -> Self {
        Self(Box::new(Inner {
            kind,
            op,
            path: path.map(Path::to_path_buf),
            range: None,
            message,
            io: None,
        }))
    }

    pub(super) fn with_range(mut self, range: Range<u64>) -> Self {
        self.0.range = Some(range);
        self
    }

    /// What went wrong.
    ///
    /// # Example
    ///
    /// See [`Error`].
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// The operation that failed: `"open"`, `"map"`, `"refresh"`,
    /// `"read"`, `"advise"`, `"populate"` or `"lock"`.
    ///
    /// # Example
    ///
    /// See [`Error`].
    #[must_use]
    pub fn op(&self) -> Option<&'static str> {
        Some(self.0.op)
    }

    /// The bytes that were asked for, if it was about a range.
    ///
    /// # Example
    ///
    /// ```
    /// # let file = tempfile::tempfile()?;
    /// # file.set_len(6)?;
    /// # let map = mmap_io::Mmap::from_file(&file)?;
    /// let error = map.get::<u32>(4).unwrap_err();
    /// assert_eq!(error.range(), Some(4..8));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn range(&self) -> Option<Range<u64>> {
        self.0.range.clone()
    }

    /// The answer of the system, if the error came from there.
    ///
    /// # Example
    ///
    /// See [`Error`].
    #[must_use]
    pub fn io(&self) -> Option<&io::Error> {
        self.0.io.as_ref()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot {} ", self.0.op)?;
        if let Some(Range { start, end }) = &self.0.range {
            write!(f, "bytes {start}..{end} of ")?;
        }
        match &self.0.path {
            Some(path) => write!(f, "{}", path.display())?,
            None => f.write_str("the file")?,
        }
        match &self.0.io {
            Some(io) => write!(f, ": {io}"),
            None => write!(f, ": {}", self.0.message),
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.0.kind)
            .field("message", &self.to_string())
            .finish()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.io.as_ref().map(|io| io as _)
    }
}

/// Keeps the kind of the system's answer, and the whole error as its source.
impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        let kind = match (error.io(), error.kind()) {
            (Some(io), _) => io.kind(),
            (None, ErrorKind::Truncated) => io::ErrorKind::UnexpectedEof,
            (None, ErrorKind::InvalidSize | ErrorKind::OutOfBounds | ErrorKind::Misaligned) => {
                io::ErrorKind::InvalidInput
            }
            (None, _) => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    }
}
