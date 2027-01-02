//! Values other than bytes: [`Plain`] and [`Owned`].

use std::fmt;
use std::ops::{Bound, Deref, Range, RangeBounds};
use std::ptr::NonNull;
use std::slice;
use std::sync::Arc;

use super::map::{Mmap, Shared};
use super::{Error, ErrorKind};

/// Types that can be read straight out of a file, because every possible
/// content of their bytes is a valid value.
///
/// Implemented for the integers and floats and for arrays of them. Values
/// are in the byte order of this machine.
///
/// # Safety
///
/// Only implement it for a type that
///
/// - has `#[repr(C)]` or `#[repr(transparent)]`,
/// - has no padding,
/// - consists only of `Plain` types. That leaves out `bool`, `char`, enums,
///   references and pointers.
///
/// # Example
///
/// ```
/// use mmap_io::Plain;
///
/// #[derive(Clone, Copy)]
/// #[repr(C)]
/// struct Header {
///     magic: [u8; 4],
///     version: u32,
/// }
/// // SAFETY: `repr(C)`, 4 + 4 bytes without padding, both fields are `Plain`.
/// unsafe impl Plain for Header {}
///
/// # let mut file = tempfile::tempfile()?;
/// # use std::io::Write;
/// # file.write_all(b"DATA")?;
/// # file.write_all(&2_u32.to_ne_bytes())?;
/// # let map = mmap_io::Mmap::from_file(&file)?;
/// let header = map.get::<Header>(0)?;
/// assert_eq!((&header.magic, header.version), (b"DATA", 2));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub unsafe trait Plain: Copy + Send + Sync + 'static {}

macro_rules! plain {
    ($($t:ty)*) => { $(
        // SAFETY: a primitive number: no padding, every bit pattern valid.
        unsafe impl Plain for $t {}
    )* };
}
plain!(u8 u16 u32 u64 u128 usize i8 i16 i32 i64 i128 isize f32 f64);

// SAFETY: an array has no padding of its own, and its elements are `Plain`.
unsafe impl<T: Plain, const N: usize> Plain for [T; N] {}

/// Part of a map that keeps the map alive by itself.
///
/// Made by [`Mmap::owned`]. It has no lifetime, so it can be stored next to
/// its map, returned from a function or given to another thread. Cloning it
/// copies no data. The file stays mapped until the last one is dropped.
///
/// Derefs to `[T]`.
///
/// # Example
///
/// ```
/// # use std::io::Write;
/// # let mut file = tempfile::tempfile()?;
/// # file.write_all(b"some text")?;
/// # let map = mmap_io::Mmap::from_file(&file)?;
/// let text = map.owned::<u8>(5..)?;
/// drop(map);
/// let thread = std::thread::spawn(move || text.len());
/// assert_eq!(thread.join().unwrap(), 4);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Owned<T = u8> {
    start: NonNull<T>,
    len: usize,
    shared: Arc<Shared>,
}

// SAFETY: it only hands out `&[T]` of memory that `shared` keeps valid in
// every thread, like an `Arc<[T]>`, which needs the same bounds.
unsafe impl<T: Send + Sync> Send for Owned<T> {}
// SAFETY: as above.
unsafe impl<T: Send + Sync> Sync for Owned<T> {}

impl Mmap {
    /// The value at `offset`, which must be a multiple of the alignment of
    /// `T`.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::OutOfBounds`]: the map ends before the value does.
    /// - [`ErrorKind::Misaligned`]: a `T` cannot be at this offset.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::io::Write;
    /// # let mut file = tempfile::tempfile()?;
    /// file.write_all(&[7_u32.to_ne_bytes(), 8_u32.to_ne_bytes()].concat())?;
    /// let map = mmap_io::Mmap::from_file(&file)?;
    /// assert_eq!(*map.get::<u32>(4)?, 8);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[inline]
    pub fn get<T: Plain>(&self, offset: u64) -> Result<&T, Error> {
        let size = std::mem::size_of::<T>();
        let bytes: &[u8] = self;
        let start = usize::try_from(offset).ok();
        let found = start.and_then(|start| bytes.get(start..start.checked_add(size)?));
        let Some(found) = found else {
            let range = offset..offset.saturating_add(size as u64);
            return Err(self.out_of_bounds("read", range, bytes.len() as u64));
        };
        let value = found.as_ptr().cast::<T>();
        if !aligned(value) {
            return Err(self.misaligned::<T>(offset..offset + size as u64));
        }
        // SAFETY: not null, aligned (checked), and `size` bytes inside the
        // map, which `self` keeps valid for this borrow. Every content is a
        // valid `T` (`Plain`).
        Ok(unsafe { &*value })
    }

    /// The values in a range of bytes. The range must start at a multiple of
    /// the alignment of `T` and hold a whole number of them.
    ///
    /// # Errors
    ///
    /// - [`ErrorKind::OutOfBounds`]: the range is not inside the map.
    /// - [`ErrorKind::Misaligned`]: the range does not start where a `T` can
    ///   be, or cuts one in half.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::io::Write;
    /// # let mut file = tempfile::tempfile()?;
    /// # file.write_all(&[0_f32, 0.5, 1.0, 1.5].map(f32::to_ne_bytes).concat())?;
    /// # let map = mmap_io::Mmap::from_file(&file)?;
    /// let vector = map.get_slice::<f32>(4..12)?;
    /// assert_eq!(vector, [0.5, 1.0]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn get_slice<T: Plain>(&self, range: impl RangeBounds<u64>) -> Result<&[T], Error> {
        let (range, found) = self.part("read", range)?;
        if found.is_empty() {
            return Ok(&[]);
        }
        let size = std::mem::size_of::<T>();
        let start = found.as_ptr().cast::<T>();
        if size == 0 || found.len() % size != 0 || !aligned(start) {
            return Err(self.misaligned::<T>(range));
        }
        // SAFETY: not null, aligned, and a whole number of `T` inside the
        // map (all checked), which `self` keeps valid for this borrow. Every
        // content is a valid `T` (`Plain`).
        Ok(unsafe { slice::from_raw_parts(start, found.len() / size) })
    }

    /// Like [`get_slice`](Self::get_slice), but the result keeps the map
    /// alive instead of borrowing from it.
    ///
    /// # Errors
    ///
    /// As for [`get_slice`](Self::get_slice).
    ///
    /// # Example
    ///
    /// See [`Owned`].
    pub fn owned<T: Plain>(&self, range: impl RangeBounds<u64>) -> Result<Owned<T>, Error> {
        let values = self.get_slice::<T>(range)?;
        Ok(Owned {
            start: NonNull::from(values).cast::<T>(),
            len: values.len(),
            shared: Arc::clone(self.shared()),
        })
    }

    /// The bytes in `range`, and `range` with both ends. `op` is for the
    /// error.
    pub(super) fn part(
        &self,
        op: &'static str,
        range: impl RangeBounds<u64>,
    ) -> Result<(Range<u64>, &[u8]), Error> {
        let bytes: &[u8] = self;
        let range = whole_range(&range, bytes.len() as u64);
        let inside = || {
            let start = usize::try_from(range.start).ok()?;
            bytes.get(start..usize::try_from(range.end).ok()?)
        };
        // `u64::MAX` as an inclusive end stands for one byte more than
        // there can be, and no file is that long either.
        match inside() {
            Some(found) => Ok((range, found)),
            None => Err(self.out_of_bounds(op, range, bytes.len() as u64)),
        }
    }

    #[cold]
    pub(super) fn out_of_bounds(&self, op: &'static str, range: Range<u64>, len: u64) -> Error {
        let message = format!("they are not inside the {len} bytes of the map");
        Error::new(ErrorKind::OutOfBounds, op, self.path(), message).with_range(range)
    }

    #[cold]
    fn misaligned<T>(&self, range: Range<u64>) -> Error {
        let (name, size) = (std::any::type_name::<T>(), std::mem::size_of::<T>());
        let message = format!(
            "{name} needs a multiple of {size} bytes that starts at a multiple of {}",
            std::mem::align_of::<T>()
        );
        Error::new(ErrorKind::Misaligned, "read", self.path(), message).with_range(range)
    }
}

/// `<*const T>::is_aligned`, which is newer than the oldest Rust we support.
#[inline]
fn aligned<T>(pointer: *const T) -> bool {
    pointer as usize % std::mem::align_of::<T>() == 0
}

/// `range` with both ends, for something that is `len` long.
fn whole_range(range: &impl RangeBounds<u64>, len: u64) -> Range<u64> {
    let start = match range.start_bound() {
        Bound::Included(start) => *start,
        Bound::Excluded(before) => before.saturating_add(1),
        Bound::Unbounded => 0,
    };
    let end = match range.end_bound() {
        Bound::Included(last) => last.saturating_add(1),
        Bound::Excluded(end) => *end,
        Bound::Unbounded => len,
    };
    start..end
}

impl<T> Clone for Owned<T> {
    fn clone(&self) -> Self {
        Self {
            start: self.start,
            len: self.len,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Deref for Owned<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        // SAFETY: from a `&[T]` into a view of `shared`. Views are never
        // removed while `shared` lives, and `self` keeps it alive.
        unsafe { slice::from_raw_parts(self.start.as_ptr(), self.len) }
    }
}

impl<T> AsRef<[T]> for Owned<T> {
    #[inline]
    fn as_ref(&self) -> &[T] {
        self
    }
}

impl<T: fmt::Debug> fmt::Debug for Owned<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}
