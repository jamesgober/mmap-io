//! `copy_mmap` copies with the file system, so before 1.3.0 it could
//! overwrite or truncate a file that a `MemoryMappedFile` in this
//! process maps: the bytes behind a live `&[u8]` changed (undefined
//! behaviour), and on Unix a shorter source truncated the destination
//! under the mapping (`SIGBUS` on the next read). The registry that
//! guards every constructor now guards the copy destination too.

// `copy_mmap` is deprecated as of 1.3.0; these tests stay until 2.0
// removes it.
#![allow(deprecated)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::io::ErrorKind;

use mmap_io::{copy_mmap, MemoryMappedFile, MmapIoError};

mod common;
use common::tmp_path;

/// Same length, different content: no fault, so the test observes the
/// change itself. Fails on 1.2.0 (Unix: the live slice reads `B`;
/// Windows: the OS refuses with an `Io` error, not `InvalidMode`).
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn copy_onto_a_mapped_destination_is_refused() {
    let dst = tmp_path("dst.bin");
    let src = dst.sibling("src.bin");
    fs::write(&dst, [b'A'; 8192]).unwrap();
    fs::write(&src, [b'B'; 8192]).unwrap();

    let ro = MemoryMappedFile::open_ro(&dst).unwrap();
    let bytes: &[u8] = ro.as_slice_bytes(0, 8192).unwrap();
    let r = copy_mmap(src.as_path(), &*dst);
    assert!(matches!(r, Err(MmapIoError::InvalidMode(_))), "{r:?}");
    assert!(bytes.iter().all(|b| *b == b'A'), "the live slice changed");
    assert_eq!(fs::metadata(&dst).unwrap().len(), 8192);

    drop(ro);
    copy_mmap(src.as_path(), &*dst).unwrap();
    assert_eq!(fs::read(&dst).unwrap(), vec![b'B'; 8192]);
}

/// A shorter source truncates the destination. On Unix 1.2.0 this
/// succeeds and the next read of the live slice's tail raises `SIGBUS`;
/// the refusal must come before the file is touched.
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_shorter_source_cannot_truncate_a_mapped_destination() {
    let dst = tmp_path("big.bin");
    let src = dst.sibling("small.bin");
    fs::write(&src, b"tiny").unwrap();

    let rw = MemoryMappedFile::create_rw(&dst, 64 * 1024).unwrap();
    rw.update_region(60_000, b"tailtail").unwrap();
    let view = rw.as_slice(60_000, 8).unwrap();
    let r = copy_mmap(src.as_path(), &*dst);
    assert!(matches!(r, Err(MmapIoError::InvalidMode(_))), "{r:?}");
    assert_eq!(fs::metadata(&dst).unwrap().len(), 64 * 1024);
    assert_eq!(&*view, b"tailtail");
}

/// Another path to the mapped file (a hard link) is the same file.
#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn a_hard_link_to_a_mapped_destination_is_refused() {
    let dst = tmp_path("dst.bin");
    let src = dst.sibling("src.bin");
    let link = dst.sibling("link.bin");
    fs::write(&dst, [b'A'; 4096]).unwrap();
    fs::write(&src, [b'B'; 4096]).unwrap();
    if fs::hard_link(&dst, &link).is_err() {
        eprintln!("hard links not supported here; skipped");
        return;
    }
    let ro = MemoryMappedFile::open_ro(&dst).unwrap();
    let r = copy_mmap(src.as_path(), link.as_path());
    assert!(matches!(r, Err(MmapIoError::InvalidMode(_))), "{r:?}");
    assert_eq!(&*ro.as_slice(0, 4).unwrap(), b"AAAA");
}

/// Copying a file onto itself would truncate it before reading it on
/// Unix (`std::fs::copy` opens the destination with `O_TRUNC`).
#[cfg_attr(miri, ignore = "file metadata syscalls are not supported by Miri")]
#[test]
fn copying_a_file_onto_itself_is_refused_and_keeps_the_data() {
    let path = tmp_path("same.bin");
    fs::write(&path, b"keep me").unwrap();
    let r = copy_mmap(&*path, &*path);
    assert!(
        matches!(&r, Err(MmapIoError::Io(e)) if e.kind() == ErrorKind::InvalidInput),
        "{r:?}"
    );
    assert_eq!(fs::read(&path).unwrap(), b"keep me");
}

/// The ordinary cases still work, and a failed copy leaves no stray
/// destination behind.
#[cfg_attr(miri, ignore = "file metadata syscalls are not supported by Miri")]
#[test]
fn unmapped_destinations_copy_as_before() {
    let src = tmp_path("src.bin");
    fs::write(&src, b"payload").unwrap();

    let fresh = src.sibling("fresh.bin");
    copy_mmap(&*src, fresh.as_path()).unwrap();
    assert_eq!(fs::read(&fresh).unwrap(), b"payload");

    let existing = src.sibling("existing.bin");
    fs::write(&existing, b"something longer than the payload").unwrap();
    copy_mmap(&*src, existing.as_path()).unwrap();
    assert_eq!(fs::read(&existing).unwrap(), b"payload");

    // A mapped *source* is fine: the copy only reads it.
    let mapped = MemoryMappedFile::open_ro(&src).unwrap();
    let again = src.sibling("again.bin");
    copy_mmap(&*src, again.as_path()).unwrap();
    assert_eq!(fs::read(&again).unwrap(), b"payload");
    drop(mapped);

    let missing = src.sibling("missing.bin");
    let never = src.sibling("never.bin");
    let r = copy_mmap(missing.as_path(), never.as_path());
    assert!(
        matches!(&r, Err(MmapIoError::Io(e)) if e.kind() == ErrorKind::NotFound),
        "{r:?}"
    );
    assert!(!never.exists(), "a failed copy left the destination behind");
}
