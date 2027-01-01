//! The `mem` and `file` modules and `assume_file_len`: the parts of the
//! public API that other tests do not reach.

// Miri cannot map files.
#![cfg(not(miri))]

use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};

use mmap_lib::{file, mem, Advice, Mmap, MmapMut, MmapOptions};

fn page() -> usize {
    mem::page_size().expect("page size")
}

#[test]
fn page_size_and_granularity_fit_together() {
    let (page, step) = (page(), mem::offset_granularity().expect("step"));
    assert!(page.is_power_of_two() && step.is_power_of_two());
    assert_eq!(step % page, 0);
}

#[test]
fn a_known_file_length_replaces_the_question() {
    let mut f = tempfile::tempfile().expect("file");
    f.write_all(&[7; 300]).expect("write");

    let mut options = MmapOptions::new();
    // SAFETY: the file is private to this test and stays 300 bytes long or
    // gets longer.
    unsafe {
        options.assume_file_len(300);
        assert_eq!(&options.map(&f).expect("map")[..], &[7; 300]);

        // The value stays as given, also when the file has grown since.
        f.write_all(&[8; 100]).expect("grow");
        assert_eq!(options.map(&f).expect("map").len(), 300);
        assert_eq!(options.map_mut(&f).expect("map_mut").len(), 300);
        assert_eq!(options.map_copy(&f).expect("map_copy").len(), 300);

        // And the window is checked against it.
        let error = options.offset(200).len(101).map(&f).expect_err("too long");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(options.len(100).map(&f).expect("map")[..], [7; 100]);
    }
}

#[test]
fn hints_by_address() {
    let mut map = MmapMut::map_anon(3 * page()).expect("map");
    map.fill(5);
    let second = map.as_mut_ptr().wrapping_add(page());
    for advice in [
        Advice::Normal,
        Advice::Random,
        Advice::Sequential,
        Advice::WillNeed,
    ] {
        // SAFETY: the second page of a live mapping; none of these hints
        // changes its contents.
        unsafe { mem::advise(second, page(), advice) }.expect("advise");
    }
    assert!(map.iter().all(|b| *b == 5));
}

#[test]
fn locking_by_address() {
    let mut map = MmapMut::map_anon(3 * page()).expect("map");
    let start = map.as_mut_ptr();
    // SAFETY: pages of a live mapping, for all calls.
    unsafe {
        mem::unlock(start, 3 * page()).expect("nothing was locked");
        // May be refused, for example in a container.
        if mem::lock(start.wrapping_add(page()), page()).is_ok() {
            // Only the middle page is locked; unlocking all three works.
            mem::unlock(start, 3 * page()).expect("unlock");
        }
    }
}

#[test]
fn fsync_works_with_and_without_a_mapping() {
    let mut f = tempfile::tempfile().expect("file");
    file::fsync(&f).expect("empty file");
    f.set_len(4096).expect("set_len");
    // SAFETY: the file is private to this test.
    let mut map = unsafe { MmapMut::map_mut(&f) }.expect("map");
    map[..5].copy_from_slice(b"hello");
    map.flush().expect("flush");
    file::fsync(&f).expect("fsync");

    let mut start = [0; 5];
    f.seek(SeekFrom::Start(0)).expect("seek");
    f.read_exact(&mut start).expect("read");
    assert_eq!(&start, b"hello");
}

#[test]
fn write_back_starts_on_linux_only() {
    let f = tempfile::tempfile().expect("file");
    f.set_len(2 * page() as u64).expect("set_len");
    // SAFETY: the file is private to this test.
    let mut map = unsafe { MmapMut::map_mut(&f) }.expect("map");
    map[page()] = 1;
    let started = file::start_writeback(&f, page() as u64, 1);
    let too_far = file::start_writeback(&f, u64::MAX, 1).expect_err("offset");
    if cfg!(target_os = "linux") {
        started.expect("start");
        file::start_writeback(&f, 0, 0).expect("the whole file");
        assert_eq!(too_far.kind(), ErrorKind::InvalidInput);
    } else {
        assert_eq!(started.expect_err("start").kind(), ErrorKind::Unsupported);
        assert_eq!(too_far.kind(), ErrorKind::Unsupported);
    }
}

#[test]
fn a_mapping_outlives_its_file() {
    let mut f = tempfile::tempfile().expect("file");
    f.write_all(b"data").expect("write");
    // SAFETY: the file is private to this test.
    let map = unsafe { Mmap::map(&f) }.expect("map");
    drop(f);
    assert_eq!(&map[..], b"data");
}
