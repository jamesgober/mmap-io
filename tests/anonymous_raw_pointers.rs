//! `AnonymousMmap::as_mut_ptr` only reads the mapping's base address.
//! Up to 1.2.0 it took the write lock to do so, so a thread that held a
//! view of the mapping and asked for the pointer blocked on itself
//! forever. `MemoryMappedFile::as_mut_ptr` never had this problem.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::mpsc;
use std::time::Duration;

use mmap_io::AnonymousMmap;

#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn as_mut_ptr_does_not_wait_for_this_threads_view() {
    let (tx, rx) = mpsc::channel();
    // A thread of its own, so a deadlock fails the test instead of
    // hanging the test binary.
    std::thread::spawn(move || {
        let anon = AnonymousMmap::new(4096).unwrap();
        anon.update_region(0, b"abcd").unwrap();
        let view = anon.as_slice(0, 4).unwrap();
        // SAFETY: the pointer is only compared with the view's address,
        // never dereferenced.
        let ptr = unsafe { anon.as_mut_ptr() };
        let _ = tx.send(std::ptr::eq(ptr.cast_const(), view.as_ptr()));
        drop(view);
    });
    let same = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("as_mut_ptr blocked on the view held by its own thread");
    assert!(
        same,
        "as_mut_ptr returned another address than the mapping base"
    );
}

#[cfg_attr(miri, ignore = "FFI mmap syscalls are not supported by Miri")]
#[test]
fn as_mut_ptr_still_writes_into_the_mapping() {
    let anon = AnonymousMmap::new(4096).unwrap();
    // SAFETY: no view of the mapping is alive, and the write stays inside
    // the first 4 KiB.
    unsafe { anon.as_mut_ptr().add(10).write(0x5A) };
    let mut b = [0u8; 1];
    anon.read_into(10, &mut b).unwrap();
    assert_eq!(b, [0x5A]);
}
