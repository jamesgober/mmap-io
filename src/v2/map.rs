//! [`Mmap`]: a file as a `&[u8]` that can follow the file as it grows.

use std::fmt;
use std::fs::File;
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mmap_lib::{GrowMmap, MmapOptions};

use super::lock::Locks;
use super::{Error, ErrorKind};
use crate::registry::{Access, Acquired, Claim};

/// Open a file for reading and map it. The short form of [`Mmap::open`].
///
/// # Errors
///
/// As for [`Mmap::open`].
///
/// # Example
///
/// ```
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("events.log");
/// # std::fs::write(&path, "first line\nsecond line\n")?;
/// let log = mmap_io::open(&path)?;
/// assert!(log.starts_with(b"first"));
/// assert_eq!(log.iter().filter(|b| **b == b'\n').count(), 2);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn open(path: impl AsRef<Path>) -> Result<Mmap, Error> {
    Mmap::open(path)
}

/// A file mapped for reading. Use it like the `&[u8]` it derefs to.
///
/// Nothing is copied and no lock is taken: the bytes are the system's own
/// cache of the file.
///
/// # A file that grows
///
/// The map shows the file as long as it was when it was opened. After
/// something has been appended, [`refresh`](Self::refresh) makes it visible,
/// also through a shared reference. Slices taken before stay valid.
///
/// # Clones
///
/// A clone is cheap and shares the file and its memory. Each has its own
/// length, which only its own `refresh` changes. Threads that should all see
/// a `refresh` share one `Mmap`, through `&Mmap` or `Arc<Mmap>`.
///
/// # What can go wrong
///
/// The bytes come from the file while you read them. This process cannot
/// open a writable map of the same file meanwhile: that is refused on both
/// sides. But nobody can stop another program, or `std::fs` in this one:
///
/// - If a file is **shortened**, reading the missing part kills the process
///   on Unix. Windows refuses to shorten a mapped file.
/// - If bytes are **overwritten** while a slice covers them, the slice
///   changes under your hands, which Rust does not allow for a `&[u8]`.
///
/// So map files that are finished or that are only appended to.
///
/// # Example
///
/// ```
/// use std::io::Write;
///
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("events.log");
/// # let mut log = std::fs::File::create(&path)?;
/// log.write_all(b"first")?;
/// let map = mmap_io::open(&path)?;
/// let first = &map[..];
///
/// log.write_all(b", second")?;
/// map.refresh()?;
/// assert_eq!(&map[..], b"first, second");
/// assert_eq!(first, b"first"); // still valid
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Mmap {
    /// Where the bytes are. Set before `len`.
    base: AtomicPtr<u8>,
    /// How many bytes at `base` may be read. Never goes down.
    len: AtomicUsize,
    shared: Arc<Shared>,
}

/// What all clones have in common. Fields are dropped in this order: the
/// memory, the file, and the claim last, so that nobody gets a writable map
/// while this one still exists.
pub(super) struct Shared {
    /// The newest last. Older ones stay for the slices that point into them.
    views: Mutex<Vec<View>>,
    /// Which of their pages are locked in memory.
    locks: Locks,
    /// `None` in a map of no file, which has no view.
    file: Option<File>,
    path: Option<PathBuf>,
    _claim: Option<Claim>,
}

enum View {
    /// As long as the file was. The cheapest to make.
    Fixed(mmap_lib::Mmap),
    /// With room behind it, for a file that has been seen growing.
    Growing(GrowMmap),
}

impl View {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Fixed(map) => map,
            Self::Growing(map) => map,
        }
    }
}

impl Mmap {
    /// Open a file for reading and map it.
    ///
    /// An empty file gives an empty map, which can grow.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::Io`]: the file cannot be opened or mapped.
    /// - [`ErrorKind::AlreadyMapped`]: this process has a writable map of the
    ///   file.
    /// - [`ErrorKind::InvalidSize`]: the file is larger than the address
    ///   space (on 32-bit systems).
    ///
    /// # Example
    ///
    /// See [`open`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|e| Error::io_in("open", Some(path), e))?;
        Self::new(file, Some(path))
    }

    /// Map a file that is already open for reading.
    ///
    /// The map keeps a handle of its own, so `file` can be closed.
    ///
    /// # Errors
    ///
    /// As for [`open`](Self::open).
    ///
    /// # Example
    ///
    /// ```
    /// # use std::io::Write;
    /// let mut file = tempfile::tempfile()?;
    /// file.write_all(b"data")?;
    /// let map = mmap_io::Mmap::from_file(&file)?;
    /// assert_eq!(&map[..], b"data");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_file(file: &File) -> Result<Self, Error> {
        let file = file.try_clone().map_err(|e| Error::io_in("map", None, e))?;
        Self::new(file, None)
    }

    fn new(file: File, path: Option<&Path>) -> Result<Self, Error> {
        let fail = |e| Error::io_in("map", path, e);
        let (claim, len) = Claim::acquire_with_len(&file, Access::Read, true).map_err(fail)?;
        let claim = match claim {
            Acquired::Claimed(claim) => claim,
            Acquired::Refused(_) => {
                return Err(Error::new(
                    ErrorKind::AlreadyMapped,
                    "map",
                    path,
                    "this process has a writable map of it".into(),
                ))
            }
        };
        // SAFETY: `len` is the length of the file under the claim, which
        // keeps every writable map of this crate away. What other programs
        // and plain file calls do is beyond our reach; the documentation of
        // `Mmap` says so.
        let map = unsafe { MmapOptions::new().assume_file_len(len).map(&file) }.map_err(fail)?;
        let (base, len) = (map.as_ptr().cast_mut(), map.len());
        Ok(Self {
            base: AtomicPtr::new(base),
            len: AtomicUsize::new(len),
            shared: Arc::new(Shared {
                views: Mutex::new(vec![View::Fixed(map)]),
                locks: Locks::default(),
                file: Some(file),
                path: path.map(Path::to_path_buf),
                _claim: Some(claim),
            }),
        })
    }

    /// Make everything visible that the file holds now, and return the new
    /// length.
    ///
    /// Slices taken before stay valid, and threads that read the map are not
    /// disturbed. Once a file has been seen growing, the cost does not depend
    /// on its size, except when it has outgrown the room set aside for it.
    /// That is at least twice its length, so it happens rarely.
    ///
    /// It can move the map, so the address of `map[..]` before and after may
    /// differ. To find where in the file a slice is, compare it with another
    /// slice you hold, and do not take `map[..]` again for that.
    ///
    /// Windows before version 1803 cannot extend a map. There, each call that
    /// finds new bytes maps the file again and keeps the old map until this
    /// one and all its clones are dropped.
    ///
    /// # Errors
    ///
    /// The map stays as it was and can still be used:
    ///
    /// - [`ErrorKind::Truncated`]: the file is shorter than the map. On Unix,
    ///   do not touch the missing bytes.
    /// - [`ErrorKind::Io`] and [`ErrorKind::InvalidSize`] as for
    ///   [`open`](Self::open).
    ///
    /// # Example
    ///
    /// See [`Mmap`].
    pub fn refresh(&self) -> Result<u64, Error> {
        let shared = &*self.shared;
        // Nothing in here leaves a half-done state behind, so a panic in
        // another thread is no reason to stop.
        let mut views = shared.views.lock().unwrap_or_else(PoisonError::into_inner);
        let newest = shared.newest(&mut views)?;
        // Both under the lock, so that the length cannot go down when two
        // threads refresh. The pointer first: the new view covers the old
        // length as well, but not the other way round.
        self.base
            .store(newest.as_ptr().cast_mut(), Ordering::Release);
        self.len.store(newest.len(), Ordering::Release);
        Ok(newest.len() as u64)
    }

    /// Fill `buf` with the bytes at `offset`, read from the file instead of
    /// the map.
    ///
    /// Use it where a broken disk or a shortened file must not stop the
    /// program: touching such bytes in the map kills the process on Unix and
    /// raises an exception on Windows, while this returns an error. It costs
    /// a system call and a copy each time.
    ///
    /// # Errors
    ///
    /// `buf` may have been filled in part, except after the first:
    ///
    /// - [`ErrorKind::OutOfBounds`]: the range is not inside the map.
    /// - [`ErrorKind::Truncated`]: the file has been shortened and ends before
    ///   the range does.
    /// - [`ErrorKind::Io`]: the system cannot read it, for example because of
    ///   a bad sector.
    ///
    /// # Example
    ///
    /// ```
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("f");
    /// std::fs::write(&path, "checksum: 1234")?;
    /// let map = mmap_io::open(&path)?;
    /// let mut sum = [0; 4];
    /// map.read_from_file(10, &mut sum)?;
    /// assert_eq!(&sum, b"1234");
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn read_from_file(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        let (len, size) = (self.len(), buf.len() as u64);
        if offset > len || size > len - offset {
            return Err(self.out_of_bounds("read", offset..offset.saturating_add(size), len));
        }
        let Some(file) = &self.shared.file else {
            return Ok(()); // a map of no file: `buf` is empty
        };
        crate::mmap::read_exact_at(file, buf, offset).map_err(|e| {
            let error = if e.kind() == io::ErrorKind::UnexpectedEof {
                let message = "the file has been shortened and ends before that".into();
                Error::new(ErrorKind::Truncated, "read", self.path(), message)
            } else {
                Error::io_in("read", self.path(), e)
            };
            error.with_range(offset..offset + size)
        })
    }

    /// How many bytes the map shows: the length of the file when it was
    /// opened or last [refreshed](Self::refresh).
    ///
    /// # Example
    ///
    /// ```
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("f");
    /// std::fs::write(&path, "abc")?;
    /// assert_eq!(mmap_io::open(&path)?.len(), 3);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len.load(Ordering::Acquire) as u64
    }

    /// Whether the map shows no bytes.
    ///
    /// # Example
    ///
    /// ```
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("f");
    /// std::fs::write(&path, "")?;
    /// assert!(mmap_io::open(&path)?.is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The path it was opened with. `None` after
    /// [`from_file`](Self::from_file).
    ///
    /// # Example
    ///
    /// ```
    /// # let dir = tempfile::tempdir()?;
    /// # let path = dir.path().join("f");
    /// std::fs::write(&path, "abc")?;
    /// assert_eq!(mmap_io::open(&path)?.path(), Some(path.as_path()));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.shared.path.as_deref()
    }

    pub(super) fn locks(&self) -> &Locks {
        &self.shared.locks
    }

    pub(super) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // The length first: a pointer read after it belongs to the same
        // view or to a newer one, which covers at least as much.
        let len = self.len.load(Ordering::Acquire);
        let base = self.base.load(Ordering::Acquire);
        // SAFETY: `base` is the start of a view in `shared` of at least
        // `len` bytes. Views are never removed while `shared` lives, which
        // `self` keeps alive for this borrow, and they never get shorter.
        // For an empty view `base` is not null and aligned, which is enough.
        // For changes to the bytes see "What can go wrong" in the docs.
        unsafe { slice::from_raw_parts(base, len) }
    }
}

impl Shared {
    /// The bytes of the whole file, in the last view or in a new one.
    fn newest<'a>(&self, views: &'a mut Vec<View>) -> Result<&'a [u8], Error> {
        let fail = |e| Error::io_in("refresh", self.path.as_deref(), e);
        let shown = views.last().map_or(0, |view| view.bytes().len());
        let fits = match views.last() {
            Some(View::Growing(map)) => match map.refresh() {
                Ok(_) => true,
                // More than its room. All other errors are for the caller.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => false,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Err(self.truncated(shown))
                }
                Err(e) => return Err(fail(e)),
            },
            _ => self.file.is_none(),
        };
        if let (false, Some(file)) = (fits, &self.file) {
            let len = file.metadata().map_err(fail)?.len();
            if len < shown as u64 {
                return Err(self.truncated(shown));
            }
            if len > shown as u64 {
                let view = map_again(file, len).map_err(fail)?;
                // Shortened since we asked for its length.
                if view.bytes().len() < shown {
                    return Err(self.truncated(shown));
                }
                views.push(view);
            }
        }
        Ok(views.last().map_or(&[], View::bytes))
    }

    fn truncated(&self, shown: usize) -> Error {
        Error::new(
            ErrorKind::Truncated,
            "refresh",
            self.path.as_deref(),
            format!("the file is shorter than the {shown} bytes of the map"),
        )
    }
}

/// A new view of a file that has `len` bytes, with room behind it if the
/// system allows that.
fn map_again(file: &File, len: u64) -> io::Result<View> {
    // SAFETY: as in `Mmap::new`: the caller holds a claim on the file.
    let growing = |room| unsafe { GrowMmap::map(file, room) };
    let (len, room) = (usize::try_from(len).ok(), room_for(len));
    if let Some(map) = room.and_then(|room| growing(room).ok()) {
        return Ok(View::Growing(map));
    }
    // Too little address space for so much room, or a Windows that cannot
    // extend a view.
    if let Some(map) = len.and_then(|len| growing(len).ok()) {
        return Ok(View::Growing(map));
    }
    // SAFETY: as above.
    let map = unsafe { MmapOptions::new().map(file) }?;
    Ok(View::Fixed(map))
}

/// How much address space to set aside for a file of `len` bytes that grows.
/// It costs no memory. With a multiple of the length, a file that grows for
/// ever is mapped again only a few dozen times.
fn room_for(len: u64) -> Option<usize> {
    /// Small in our own tests, which outgrow it.
    const AT_LEAST: u64 = if cfg!(test) { 1 << 16 } else { 1 << 30 };
    let room = if cfg!(target_pointer_width = "64") {
        len.checked_mul(4)?.max(AT_LEAST)
    } else {
        len.checked_mul(2)?
    };
    usize::try_from(room).ok()
}

/// An empty map of no file. It holds the place of a map: to have one before
/// there is a file, or to let go of a file with [`std::mem::take`]. It stays
/// empty; [`Mmap::refresh`] changes nothing.
///
/// # Example
///
/// ```
/// use mmap_io::Mmap;
///
/// # let dir = tempfile::tempdir()?;
/// # let path = dir.path().join("f");
/// # std::fs::write(&path, "abc")?;
/// let mut map = mmap_io::open(&path)?;
/// drop(std::mem::take(&mut map)); // the file is free
/// assert!(map.is_empty());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
impl Default for Mmap {
    fn default() -> Self {
        Self {
            base: AtomicPtr::new(std::ptr::NonNull::dangling().as_ptr()),
            len: AtomicUsize::new(0),
            shared: Arc::new(Shared {
                views: Mutex::new(vec![]),
                locks: Locks::default(),
                file: None,
                path: None,
                _claim: None,
            }),
        }
    }
}

impl Clone for Mmap {
    fn clone(&self) -> Self {
        // One consistent pair, in case another thread refreshes right now.
        let bytes = self.as_slice();
        Self {
            base: AtomicPtr::new(bytes.as_ptr().cast_mut()),
            len: AtomicUsize::new(bytes.len()),
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Deref for Mmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for Mmap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl fmt::Debug for Mmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Mmap")
            .field("path", &self.shared.path)
            .field("len", &self.len())
            .finish()
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::io::Write;

    fn byte(i: usize) -> u8 {
        (i % 251) as u8
    }

    fn append(file: &mut File, from: usize, count: usize) {
        let bytes: Vec<u8> = (from..from + count).map(byte).collect();
        file.write_all(&bytes).expect("append");
    }

    /// The map moves when the file outgrows its room. Slices of every view
    /// it ever had stay valid, and it does not move more often than needed.
    #[test]
    fn a_file_can_outgrow_its_room() {
        let mut file = tempfile::tempfile().expect("file");
        let map = Mmap::from_file(&file).expect("map");
        let (mut len, mut moves, mut old) = (0, 0, vec![]);
        for count in [1, 5000, 4095, 70_001].into_iter().cycle().take(200) {
            append(&mut file, len, count);
            len += count;
            let before = map.as_ptr();
            assert_eq!(map.refresh().expect("refresh"), len as u64);
            moves += usize::from(map.as_ptr() != before);
            old.push((&map[..], map.clone(), len));
        }
        // 64 KiB of room at first, then a multiple of the length: 4 MB.
        assert!((3..=8).contains(&moves), "moved {moves} times");
        for (slice, clone, len) in old {
            assert_eq!((slice.len(), clone.len()), (len, len as u64));
            assert!(slice.iter().enumerate().all(|(i, b)| *b == byte(i)));
            assert_eq!(&clone[len - 1], &byte(len - 1));
        }
    }

    /// The same with readers that never stop. They must not see the new
    /// length together with the old, shorter view.
    #[test]
    fn readers_go_on_while_the_map_moves() {
        const END: usize = 1 << 21;
        for _ in 0..20 {
            let mut file = tempfile::tempfile().expect("file");
            append(&mut file, 0, 10);
            let map = Mmap::from_file(&file).expect("map");
            std::thread::scope(|s| {
                for _ in 0..3 {
                    s.spawn(|| {
                        let mut seen = 0;
                        while seen < END {
                            let now = &map[..];
                            assert!(now.len() >= seen, "the length went down");
                            if let Some(last) = now.last() {
                                assert_eq!(*last, byte(now.len() - 1));
                            }
                            seen = now.len();
                        }
                    });
                }
                s.spawn(|| while map.refresh().expect("refresh") < END as u64 {});
                let mut len = 10;
                while len < END {
                    let count = (END - len).min(30_011);
                    append(&mut file, len, count);
                    len += count;
                }
            });
        }
    }
}
