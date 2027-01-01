//! Fallback backend for targets that are neither Unix nor Windows
//! (for example `wasm32-unknown-unknown`). Every mapping constructor
//! returns `io::ErrorKind::Unsupported`, including zero-length
//! windows (the constructors query [`offset_granularity`] first), so
//! the crate still compiles and callers get an error instead of a
//! link failure.

use std::fs::File;
use std::io;
use std::ptr::NonNull;

use super::range::Layout;
use super::{Access, Exclude, FlushLevel, MapFlags, Protection};

/// No mapping can exist on this target, so there is nothing to back.
#[derive(Debug)]
pub(crate) enum Backing {
    /// The only variant; never constructed for a real mapping.
    Private,
}

impl Backing {
    /// Never reached: no mapping exists on this target.
    pub(crate) fn mark_shared_writable(&mut self) -> io::Result<()> {
        Err(unsupported())
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "memory mapping is not supported on this target",
    )
}

/// Always fails with `Unsupported`.
pub(crate) fn page_size() -> io::Result<usize> {
    Err(unsupported())
}

/// Always fails with `Unsupported`; every constructor calls this
/// before anything else, so no mapping value is ever created.
pub(crate) fn offset_granularity() -> io::Result<usize> {
    Err(unsupported())
}

/// Always fails with `Unsupported`.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn map_file(
    _file: &File,
    _access: Access,
    _layout: &Layout,
    _extra: MapFlags,
) -> io::Result<(NonNull<u8>, Backing)> {
    Err(unsupported())
}

/// Always fails with `Unsupported`.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn map_anon(
    _map_len: usize,
    _extra: MapFlags,
) -> io::Result<(NonNull<u8>, Backing, usize)> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn flush(
    _addr: *mut u8,
    _count: usize,
    _backing: &Backing,
    _mode: FlushLevel,
) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn exclude(_base: *mut u8, _os_len: usize, _from: Exclude) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn prefer_huge_pages(_base: *mut u8, _os_len: usize) -> io::Result<()> {
    Err(unsupported())
}

/// Always fails with `Unsupported`.
pub(crate) fn sync(_file: &File) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn protect(_base: *mut u8, _os_len: usize, _prot: Protection) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn advise(
    _addr: *mut u8,
    _count: usize,
    _advice: crate::Advice,
) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn lock(_addr: *mut u8, _count: usize, _lock: bool) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn unmap(_base: *mut u8, _map_len: usize, _backing: &Backing) {}

/// Always fails with `Unsupported`.
pub(crate) fn file_len(_file: &File) -> io::Result<u64> {
    Err(unsupported())
}

/// Always fails with `Unsupported`.
pub(crate) fn check_growable(_file: &File, _writable: bool) -> io::Result<()> {
    Err(unsupported())
}

/// Never reached: no non-empty mapping exists on this target.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn flush_shared(
    _addr: *mut u8,
    _count: usize,
    _file: &File,
    _mode: FlushLevel,
) -> io::Result<()> {
    Err(unsupported())
}

/// Never constructed on this target.
pub(crate) struct GrowView;

/// Always fails with `Unsupported`.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn map_growable(
    _file: &File,
    _writable: bool,
    _file_len: usize,
    _capacity: usize,
) -> io::Result<(NonNull<u8>, GrowView)> {
    Err(unsupported())
}

impl GrowView {
    /// Never reached.
    ///
    /// # Safety
    ///
    /// Trivially safe; `unsafe` only to match the other backends.
    pub(crate) unsafe fn extend(&mut self, _file: &File, _file_len: usize) -> io::Result<()> {
        Err(unsupported())
    }

    /// Never reached.
    ///
    /// # Safety
    ///
    /// Trivially safe; `unsafe` only to match the other backends.
    pub(crate) unsafe fn unmap(self, _base: NonNull<u8>, _capacity: usize) {}
}
