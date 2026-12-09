//! The process-wide registry (1.2.0) identifies a file by what it is
//! (device and inode on Unix, volume serial and file id on Windows), not
//! by the path it was opened through. These tests pin that for every way
//! a second path can lead to the same file, and for the cases where the
//! same path leads to a different file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;

use mmap_io::{MemoryMappedFile, MmapIoError};

mod common;
use common::tmp_path;

fn refused<T>(r: &Result<T, MmapIoError>) -> bool {
    matches!(r, Err(MmapIoError::InvalidMode(_)))
}

/// A symbolic link to a mapped file is the same file.
#[cfg(unix)]
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_symlink_to_a_mapped_file_is_the_same_file() {
    let path = tmp_path("target.bin");
    let rw = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    rw.update_region(0, b"live").unwrap();
    let link = path.sibling("link.bin");
    std::os::unix::fs::symlink(&*path, &link).unwrap();
    assert!(refused(&MemoryMappedFile::open_ro(&link)));
    assert!(refused(&MemoryMappedFile::open_rw(&link)));
    assert!(refused(&MemoryMappedFile::create_rw(&link, 64)));
    assert_eq!(fs::metadata(&*path).unwrap().len(), 4096, "not truncated");
    assert_eq!(&*rw.as_slice(0, 4).unwrap(), b"live");
}

/// Windows symbolic links need a privilege most accounts lack; skip
/// when the link cannot be created.
#[cfg(windows)]
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_symlink_to_a_mapped_file_is_the_same_file() {
    let path = tmp_path("target.bin");
    let rw = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    rw.update_region(0, b"live").unwrap();
    let link = path.sibling("link.bin");
    if let Err(e) = std::os::windows::fs::symlink_file(&*path, &link) {
        eprintln!("cannot create a symbolic link here ({e}); skipped");
        return;
    }
    assert!(refused(&MemoryMappedFile::open_ro(&link)));
    assert!(refused(&MemoryMappedFile::open_rw(&link)));
    assert!(refused(&MemoryMappedFile::create_rw(&link, 64)));
    assert_eq!(&*rw.as_slice(0, 4).unwrap(), b"live");
}

/// Renaming a mapped file does not hide it: the new name is the same
/// file. (Windows refuses to rename a file that has a mapped view open
/// without delete sharing, so this runs on Unix.)
#[cfg(unix)]
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_renamed_mapped_file_is_still_the_same_file() {
    let path = tmp_path("before.bin");
    let rw = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    rw.update_region(0, b"keep").unwrap();
    let renamed = path.sibling("after.bin");
    fs::rename(&*path, &renamed).unwrap();
    assert!(refused(&MemoryMappedFile::open_ro(&renamed)));
    assert!(refused(&MemoryMappedFile::create_rw(&renamed, 64)));
    assert_eq!(fs::metadata(&renamed).unwrap().len(), 4096, "not truncated");
    // The old name is free now: a new file there is a different file.
    let fresh = MemoryMappedFile::create_rw(&path, 64).unwrap();
    fresh.update_region(0, b"new").unwrap();
    assert_eq!(&*rw.as_slice(0, 4).unwrap(), b"keep");
}

/// A file replaced on disk (a new file renamed over the mapped one's
/// path, the usual atomic-save pattern) is a different file: mapping it
/// is allowed, and the old mapping keeps the old contents.
#[cfg(unix)]
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_file_replaced_on_disk_is_a_different_file() {
    let path = tmp_path("config.bin");
    fs::write(&*path, b"old version").unwrap();
    let old = MemoryMappedFile::open_ro(&path).unwrap();
    let staged = path.sibling("config.bin.tmp");
    fs::write(&staged, b"new version").unwrap();
    fs::rename(&staged, &*path).unwrap();

    let new = MemoryMappedFile::open_rw(&path).expect("a different file");
    assert_eq!(&*new.as_slice(0, 11).unwrap(), b"new version");
    assert_eq!(&*old.as_slice(0, 11).unwrap(), b"old version");
    new.update_region(0, b"NEW").unwrap();
    assert_eq!(
        &*old.as_slice(0, 3).unwrap(),
        b"old",
        "old mapping untouched"
    );
}

/// A mapped file that was deleted keeps its registration while the
/// mapping lives; a new file created at the same path is unrelated.
#[cfg(unix)]
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_new_file_at_a_deleted_mapped_files_path_is_unrelated() {
    let path = tmp_path("gone.bin");
    let rw = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    rw.update_region(0, b"ghost").unwrap();
    fs::remove_file(&*path).unwrap();
    let fresh = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    fresh.update_region(0, b"fresh").unwrap();
    assert_eq!(&*rw.as_slice(0, 5).unwrap(), b"ghost");
    assert_eq!(&*fresh.as_slice(0, 5).unwrap(), b"fresh");
}

/// A file opened through `std::fs` and handed to `from_file` is checked
/// like any other open.
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn from_file_is_checked_against_the_registry() {
    use mmap_io::MmapMode;
    let path = tmp_path("ff.bin");
    let rw = MemoryMappedFile::create_rw(&path, 4096).unwrap();
    let file = fs::File::open(&*path).unwrap();
    assert!(refused(&MemoryMappedFile::from_file(
        file,
        MmapMode::ReadOnly,
        &*path
    )));
    drop(rw);
    let file = fs::File::open(&*path).unwrap();
    let ro = MemoryMappedFile::from_file(file, MmapMode::ReadOnly, &*path).unwrap();
    assert_eq!(ro.len(), 4096);
}
