//! Zero-copy iterator-based access to a memory-mapped file.
//!
//! [`ChunkIterator`] and [`PageIterator`] yield [`MappedSlice<'a>`]
//! items that borrow directly from the underlying mapping (no
//! allocation, no copy). On RW and writable COW mappings the iterator
//! holds a read guard for its entire lifetime, which blocks any
//! concurrent `resize()` and write until iteration completes, and every
//! yielded item keeps that guard alive as well, so an item kept after
//! the iterator is dropped still blocks writers until the item itself
//! is dropped.
//!
//! # Atomic views
//!
//! Plain byte views and atomic views of the same bytes must not coexist
//! (see `crate::atomic`). Every item of a RW or writable COW mapping is
//! registered as a plain view of its own range while it lives, so an
//! atomic view over that range cannot be created meanwhile (it returns
//! `InvalidMode`); other ranges are unaffected. An item whose range
//! overlaps a live atomic view when it is produced is an owned copy
//! (one allocation) read with atomic loads for the atomic elements,
//! instead of a zero-copy borrow.
//!
//! The owned variants ([`ChunkIteratorOwned`], [`PageIteratorOwned`])
//! yield `Result<Vec<u8>>` for callers that genuinely need owned
//! buffers (e.g. when handing data to a thread that outlives the
//! mapping borrow). They allocate one `Vec<u8>` per item.

use crate::errors::Result;
use crate::map_lock::{MapLock, ReadGuard};
use crate::mmap::{MapVariant, MappedSlice, MemoryMappedFile};
use crate::raw::RawMmapMut;
use crate::utils::page_size;
#[cfg(not(feature = "atomic"))]
use crate::views::PlainReg;
use crate::views::{view_word, ViewRegistry};
use std::marker::PhantomData;

/// Where a [`ChunkIterator`] reads its bytes from.
enum ChunkSource<'a> {
    /// RO mapping: the underlying `RawMmap` is never remapped or
    /// written, so a plain borrow is valid for `'a`.
    Shared(&'a [u8]),
    /// RW or writable COW mapping. `pin` keeps the length stable for the
    /// iterator's lifetime (so `ExactSizeIterator` stays accurate);
    /// each item takes its own recursive read guard from `lock` and a
    /// plain registration in `views` (or becomes a snapshot).
    Locked {
        lock: &'a MapLock<RawMmapMut>,
        views: &'a ViewRegistry,
        pin: ReadGuard<'a, RawMmapMut>,
    },
}

/// Iterator over fixed-size chunks of a memory-mapped file.
///
/// Yields [`MappedSlice<'a>`] items that borrow directly from the
/// mapped region. On RW and writable COW mappings the iterator holds
/// the read lock for its lifetime and every yielded item keeps a read
/// guard, so `resize()` and writes from another thread block until the
/// iterator AND every item it produced have been dropped. See the
/// module docs for how the iterator interacts with atomic views.
///
/// Calling a write method (`update_region`, `as_slice_mut`, `resize`,
/// `chunks_mut`) on the same thread while the iterator or one of its
/// items is alive deadlocks: the write lock waits for the read guards
/// this thread holds.
///
/// # Examples
///
/// ```no_run
/// use mmap_io::MemoryMappedFile;
///
/// let mmap = MemoryMappedFile::open_ro("data.bin")?;
///
/// // Iterate over 4 KiB chunks. Each `chunk` is `MappedSlice<'_>`,
/// // which derefs to `&[u8]`.
/// for (i, chunk) in mmap.chunks(4096).enumerate() {
///     let _ = chunk.len();
///     let _first_byte = chunk[0];
///     println!("Chunk {} has {} bytes", i, chunk.len());
/// }
/// # Ok::<(), mmap_io::MmapIoError>(())
/// ```
pub struct ChunkIterator<'a> {
    source: ChunkSource<'a>,
    /// Total bytes in the mapping, read under the pin guard (RW,
    /// writable COW) or from the immutable mapping (read-only).
    total_len: usize,
    /// Bytes per yielded chunk. The final chunk may be shorter.
    chunk_size: usize,
    /// Offset into the mapped region of the next chunk to yield.
    current_offset: usize,
}

impl<'a> ChunkIterator<'a> {
    pub(crate) fn new(mmap: &'a MemoryMappedFile, chunk_size: usize) -> Self {
        let source = match &mmap.inner.map {
            MapVariant::Ro(m) => ChunkSource::Shared(&m[..]),
            MapVariant::Rw(lock) | MapVariant::Cow(lock) => ChunkSource::Locked {
                lock,
                views: &mmap.inner.views,
                // Recursive so a caller that already holds a view on
                // this thread cannot deadlock behind a queued writer.
                pin: lock.read(),
            },
        };
        let total_len = match &source {
            ChunkSource::Shared(s) => s.len(),
            ChunkSource::Locked { pin, .. } => pin.len(),
        };
        Self {
            source,
            total_len,
            chunk_size,
            current_offset: 0,
        }
    }
}

impl<'a> Iterator for ChunkIterator<'a> {
    type Item = MappedSlice<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.chunk_size == 0 || self.current_offset >= self.total_len {
            return None;
        }
        let start = self.current_offset;
        let end = start + (self.total_len - start).min(self.chunk_size);
        self.current_offset = end;
        match &self.source {
            ChunkSource::Shared(s) => Some(MappedSlice::owned(&s[start..end])),
            // The item gets its own guard and registration: it may
            // outlive the iterator (and the pin guard), and must keep
            // writers and atomic views of its bytes out for as long as
            // it lives. `end <= total_len` was read under the pin guard,
            // which is still held, so the range is valid.
            ChunkSource::Locked { lock, views, .. } => {
                let word = view_word(start as u64, (end - start) as u64);
                let guard = lock.read_with(word);
                // Without the `atomic` feature no atomic view exists, so
                // there is nothing to register against.
                #[cfg(not(feature = "atomic"))]
                {
                    let _ = views;
                    Some(MappedSlice::guarded(
                        guard,
                        PlainReg::untracked(),
                        start..end,
                    ))
                }
                #[cfg(feature = "atomic")]
                Some(match views.register_view(&guard, word, start, end) {
                    Ok(reg) => MappedSlice::guarded(guard, reg, start..end),
                    Err(_) => {
                        // Overlaps a live atomic view: copy instead of
                        // lending `&[u8]` to bytes that may be stored to.
                        guard.clear_range();
                        let mut copy = vec![0u8; end - start].into_boxed_slice();
                        // SAFETY: `[start, end)` lies within the mapping
                        // `guard` holds a read guard on (checked against
                        // `total_len` above), and every atomic view of
                        // this mapping registers in `views`, which is
                        // `copy_out`'s contract.
                        unsafe { views.copy_out(RawMmapMut::as_ptr(&guard), start, &mut copy) };
                        MappedSlice::snapshot(copy)
                    }
                })
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.chunk_size == 0 {
            return (0, Some(0));
        }
        let remaining = self.total_len.saturating_sub(self.current_offset);
        let chunks = remaining.div_ceil(self.chunk_size);
        (chunks, Some(chunks))
    }
}

impl<'a> ExactSizeIterator for ChunkIterator<'a> {}

/// Iterator over page-aligned chunks of a memory-mapped file.
///
/// Equivalent to `mmap.chunks(page_size())` with the same zero-copy
/// guarantees.
///
/// # Examples
///
/// ```no_run
/// use mmap_io::MemoryMappedFile;
///
/// let mmap = MemoryMappedFile::open_ro("data.bin")?;
/// for page in mmap.pages() {
///     let _ = page.len();
/// }
/// # Ok::<(), mmap_io::MmapIoError>(())
/// ```
pub struct PageIterator<'a> {
    inner: ChunkIterator<'a>,
}

impl<'a> PageIterator<'a> {
    pub(crate) fn new(mmap: &'a MemoryMappedFile) -> Self {
        Self {
            inner: ChunkIterator::new(mmap, page_size()),
        }
    }
}

impl<'a> Iterator for PageIterator<'a> {
    type Item = MappedSlice<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a> ExactSizeIterator for PageIterator<'a> {}

/// Migration-aid iterator that yields owned `Vec<u8>` chunks. Each
/// chunk is allocated and copied from the mapping. Prefer
/// [`ChunkIterator`] (via `chunks()`) for zero-copy access.
///
/// # Examples
///
/// ```no_run
/// use mmap_io::MemoryMappedFile;
///
/// let mmap = MemoryMappedFile::open_ro("data.bin")?;
/// for chunk in mmap.chunks_owned(4096) {
///     let bytes: Vec<u8> = chunk?;
///     let _ = bytes;
/// }
/// # Ok::<(), mmap_io::MmapIoError>(())
/// ```
pub struct ChunkIteratorOwned<'a> {
    inner: ChunkIterator<'a>,
}

impl<'a> ChunkIteratorOwned<'a> {
    pub(crate) fn new(mmap: &'a MemoryMappedFile, chunk_size: usize) -> Self {
        Self {
            inner: ChunkIterator::new(mmap, chunk_size),
        }
    }
}

impl<'a> Iterator for ChunkIteratorOwned<'a> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|slice| Ok(slice.as_slice().to_vec()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a> ExactSizeIterator for ChunkIteratorOwned<'a> {}

/// Migration-aid iterator that yields owned page-sized `Vec<u8>`
/// buffers. Prefer [`PageIterator`] (via `pages()`) for zero-copy.
pub struct PageIteratorOwned<'a> {
    inner: PageIterator<'a>,
}

impl<'a> PageIteratorOwned<'a> {
    pub(crate) fn new(mmap: &'a MemoryMappedFile) -> Self {
        Self {
            inner: PageIterator::new(mmap),
        }
    }
}

impl<'a> Iterator for PageIteratorOwned<'a> {
    type Item = Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next().map(|slice| Ok(slice.as_slice().to_vec()))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<'a> ExactSizeIterator for PageIteratorOwned<'a> {}

/// Counts the bytes handed to a `chunks_mut` closure as written when it
/// is dropped, so also when the closure panics. Every one of them may
/// have been written (not counted on copy-on-write mappings, which are
/// never flushed).
struct HandedOut<'a> {
    mmap: &'a MemoryMappedFile,
    bytes: usize,
}

impl Drop for HandedOut<'_> {
    fn drop(&mut self) {
        self.mmap.record_write(self.bytes as u64);
    }
}

/// Mutable chunk iterator: callback-based because Rust's borrow
/// checker does not allow yielding multiple mutable references from
/// one iterator. The iterator acquires the underlying RW write lock
/// once and holds it for the entire iteration, then drives the
/// caller's closure on each chunk in order. The mapping length is
/// read under that write lock, so a `resize()` between `chunks_mut()`
/// and `for_each_mut()` is picked up correctly.
pub struct ChunkIteratorMut<'a> {
    mmap: &'a MemoryMappedFile,
    chunk_size: usize,
    _phantom: PhantomData<&'a mut [u8]>,
}

impl<'a> ChunkIteratorMut<'a> {
    pub(crate) fn new(mmap: &'a MemoryMappedFile, chunk_size: usize) -> Self {
        Self {
            mmap,
            chunk_size,
            _phantom: PhantomData,
        }
    }

    /// Run `f` over every chunk under one held write guard. Stops at
    /// the first `Err` from `f` and returns it as `Ok(Err(e))`. Bytes
    /// handed to `f` are added to the mapping's pending-bytes counter.
    fn drive<F, E>(self, mut f: F) -> Result<std::result::Result<(), E>>
    where
        F: FnMut(u64, &mut [u8]) -> std::result::Result<(), E>,
    {
        // Mode first: a read-only mapping is an error even when there is
        // nothing to iterate.
        let lock = self
            .mmap
            .write_lock("chunks_mut requires a ReadWrite or writable CopyOnWrite mapping")?;
        if self.chunk_size == 0 {
            return Ok(Ok(()));
        }
        let mut guard = lock.write();
        let total = guard.len();
        // Dropped before `guard`, on a panic in `f` too.
        let mut handed_out = HandedOut {
            mmap: self.mmap,
            bytes: 0,
        };
        while handed_out.bytes < total {
            let offset = handed_out.bytes;
            let end = offset + (total - offset).min(self.chunk_size);
            handed_out.bytes = end;
            if let Err(e) = f(offset as u64, &mut guard[offset..end]) {
                return Ok(Err(e));
            }
        }
        Ok(Ok(()))
    }

    /// Process each chunk under a single held write guard. The
    /// closure receives `(offset, &mut [u8])` for each chunk in
    /// order. Returning `Err` aborts iteration and surfaces the
    /// error to the caller.
    ///
    /// The closure's error type is the crate's [`MmapIoError`](crate::MmapIoError).
    /// Callers carrying a foreign error type should map into
    /// `MmapIoError` before returning (e.g. via `.map_err(|e|
    /// MmapIoError::Io(...))`).
    ///
    /// Every byte handed to the closure counts toward
    /// [`MemoryMappedFile::pending_bytes`]. The flush policy is not
    /// evaluated here; call [`MemoryMappedFile::flush`] when the data
    /// must be durable.
    ///
    /// # Errors
    ///
    /// Returns [`MmapIoError::InvalidMode`](crate::MmapIoError::InvalidMode) on read-only mappings.
    /// Copy-on-write mappings opened writable are accepted since 1.1.0
    /// (the writes stay private); default, read-only ones are refused.
    /// Returns any error propagated from the user closure.
    pub fn for_each_mut<F>(self, f: F) -> Result<()>
    where
        F: FnMut(u64, &mut [u8]) -> Result<()>,
    {
        self.drive(f)?
    }

    /// Migration shim that mirrors the 0.9.6 `for_each_mut`
    /// signature: returns `Result<std::result::Result<(), E>>`
    /// where `E` is the closure's error type.
    ///
    /// **Prefer [`for_each_mut`](Self::for_each_mut)** for new
    /// code; that method was flattened to `Result<()>` (using
    /// the crate's `MmapIoError`) in 0.9.7. Foreign error types
    /// should be mapped via `.map_err(|e| MmapIoError::Io(...))`
    /// before returning.
    ///
    /// This shim exists for callers migrating off the 0.9.6
    /// signature. Internally it uses the same single-held-guard
    /// implementation as `for_each_mut`; only the return shape is
    /// back-compat.
    ///
    /// # Errors
    ///
    /// Returns the outer `Err(MmapIoError::InvalidMode)` on read-only
    /// mappings. Returns `Ok(Err(E))` for closure errors.
    /// Returns `Ok(Ok(()))` when iteration completes cleanly.
    pub fn for_each_mut_legacy<F, E>(self, f: F) -> Result<std::result::Result<(), E>>
    where
        F: FnMut(u64, &mut [u8]) -> std::result::Result<(), E>,
    {
        self.drive(f)
    }
}

impl MemoryMappedFile {
    /// Zero-copy chunk iterator. Yields [`MappedSlice<'_>`] of size
    /// `chunk_size` (final chunk may be shorter). A `chunk_size` of
    /// zero yields nothing.
    ///
    /// For RW and writable COW mappings, the iterator and every item it
    /// yields hold a read guard; concurrent `resize()` and writes block
    /// until all of them are dropped.
    ///
    /// Atomic views (since 1.1.0): while an item is alive, an atomic
    /// view over its bytes cannot be created (`InvalidMode`). An item
    /// that overlaps a live atomic view when it is produced is an owned
    /// copy, read with atomic loads, instead of a zero-copy borrow.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::MemoryMappedFile;
    /// let mmap = MemoryMappedFile::open_ro("data.bin")?;
    /// for chunk in mmap.chunks(64 * 1024) {
    ///     let _ = chunk.len();
    /// }
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    #[cfg(feature = "iterator")]
    #[must_use]
    pub fn chunks(&self, chunk_size: usize) -> ChunkIterator<'_> {
        ChunkIterator::new(self, chunk_size)
    }

    /// Zero-copy page-aligned iterator. Same lifetime rules as
    /// [`chunks`](Self::chunks).
    #[cfg(feature = "iterator")]
    #[must_use]
    pub fn pages(&self) -> PageIterator<'_> {
        PageIterator::new(self)
    }

    /// Migration-aid: chunk iterator yielding owned `Vec<u8>` items.
    /// Allocates one `Vec<u8>` per chunk and copies the data into it.
    /// Prefer `chunks()` for zero-copy.
    #[cfg(feature = "iterator")]
    #[must_use]
    pub fn chunks_owned(&self, chunk_size: usize) -> ChunkIteratorOwned<'_> {
        ChunkIteratorOwned::new(self, chunk_size)
    }

    /// Migration-aid: page iterator yielding owned `Vec<u8>` items.
    /// Prefer `pages()` for zero-copy.
    #[cfg(feature = "iterator")]
    #[must_use]
    pub fn pages_owned(&self) -> PageIteratorOwned<'_> {
        PageIteratorOwned::new(self)
    }

    /// Callback-driven mutable iterator. Acquires a single write
    /// guard for the entire iteration (in
    /// [`ChunkIteratorMut::for_each_mut`]). Available on `ReadWrite`
    /// and writable `CopyOnWrite` mappings; the mode is checked when
    /// iteration runs.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use mmap_io::MemoryMappedFile;
    ///
    /// let mmap = MemoryMappedFile::open_rw("data.bin")?;
    /// mmap.chunks_mut(4096).for_each_mut(|_offset, chunk| {
    ///     chunk.fill(0);
    ///     Ok(())
    /// })?;
    /// # Ok::<(), mmap_io::MmapIoError>(())
    /// ```
    #[cfg(feature = "iterator")]
    #[must_use]
    pub fn chunks_mut(&self, chunk_size: usize) -> ChunkIteratorMut<'_> {
        ChunkIteratorMut::new(self, chunk_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_mmap;
    use std::fs;
    use std::path::PathBuf;

    /// A path in a fresh private temp dir; the dir is removed when
    /// the returned `TempDir` drops.
    fn tmp_path(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(name);
        (dir, path)
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_chunk_iterator_zero_copy() {
        let (_dir, path) = tmp_path("chunk_iter");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 10240).expect("create");
        for i in 0..10 {
            let data = vec![i as u8; 1024];
            mmap.update_region(i * 1024, &data).expect("write");
        }
        mmap.flush().expect("flush");

        // Aligned chunks: 10 x 1024.
        let chunks: Vec<Vec<u8>> = mmap.chunks(1024).map(|s| s.as_slice().to_vec()).collect();
        assert_eq!(chunks.len(), 10);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.len(), 1024);
            assert!(chunk.iter().all(|&b| b == i as u8));
        }

        // Unaligned chunks: 3000 / 3000 / 3000 / 1240.
        let chunks: Vec<Vec<u8>> = mmap.chunks(3000).map(|s| s.as_slice().to_vec()).collect();
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[3].len(), 1240);

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_page_iterator_zero_copy() {
        let (_dir, path) = tmp_path("page_iter");
        let _ = fs::remove_file(&path);

        let ps = page_size();
        let file_size = ps * 3 + 100;

        let mmap = create_mmap(&path, file_size as u64).expect("create");

        let pages: Vec<usize> = mmap.pages().map(|p| p.len()).collect();
        assert_eq!(pages.len(), 4);
        assert_eq!(pages[0], ps);
        assert_eq!(pages[1], ps);
        assert_eq!(pages[2], ps);
        assert_eq!(pages[3], 100);

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_chunks_owned_compat() {
        let (_dir, path) = tmp_path("chunks_owned");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 4096).expect("create");
        mmap.update_region(0, &vec![0x11u8; 4096]).expect("write");

        let owned: Vec<Vec<u8>> = mmap
            .chunks_owned(1024)
            .collect::<Result<Vec<_>>>()
            .expect("collect");
        assert_eq!(owned.len(), 4);
        for v in &owned {
            assert_eq!(v.len(), 1024);
            assert!(v.iter().all(|&b| b == 0x11));
        }

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_mutable_chunk_iterator_single_guard() {
        let (_dir, path) = tmp_path("mut_chunk_iter");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 4096).expect("create");

        mmap.chunks_mut(1024)
            .for_each_mut(|offset, chunk| {
                let value = (offset / 1024) as u8;
                chunk.fill(value);
                Ok(())
            })
            .expect("for_each_mut");

        mmap.flush().expect("flush");

        let mut buf = [0u8; 1024];
        for i in 0..4 {
            mmap.read_into(i * 1024, &mut buf).expect("read");
            assert!(buf.iter().all(|&b| b == i as u8));
        }

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_iterator_size_hint() {
        let (_dir, path) = tmp_path("size_hint");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 10000).expect("create");

        {
            let iter = mmap.chunks(1000);
            assert_eq!(iter.size_hint(), (10, Some(10)));
        }
        {
            let iter = mmap.chunks(3000);
            assert_eq!(iter.size_hint(), (4, Some(4)));
        }

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_iterator_zero_chunk_size_yields_nothing() {
        let (_dir, path) = tmp_path("zero_chunk");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 4096).expect("create");
        assert_eq!(mmap.chunks(0).count(), 0);

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }

    #[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
    #[test]
    #[cfg(feature = "iterator")]
    fn test_one_byte_file_iteration() {
        let (_dir, path) = tmp_path("one_byte_iter");
        let _ = fs::remove_file(&path);

        let mmap = create_mmap(&path, 1).expect("create");
        let chunks: Vec<usize> = mmap.chunks(1024).map(|s| s.len()).collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], 1);

        drop(mmap);
        fs::remove_file(&path).expect("cleanup");
    }
}
