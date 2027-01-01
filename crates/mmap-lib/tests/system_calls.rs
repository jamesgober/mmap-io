//! The `mem` and `file` modules and `assume_file_len`: the parts of the
//! public API that other tests do not reach.

// Miri cannot map files.
#![cfg(not(miri))]

use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};

use mmap_lib::{file, mem, Advice, FlushLevel, Mmap, MmapMut, MmapOptions};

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
fn sync_works_with_and_without_a_mapping() {
    let mut f = tempfile::tempfile().expect("file");
    file::sync(&f).expect("empty file");
    f.set_len(4096).expect("set_len");
    // SAFETY: the file is private to this test.
    let mut map = unsafe { MmapMut::map_mut(&f) }.expect("map");
    map[..5].copy_from_slice(b"hello");
    map.flush().expect("flush");
    file::sync(&f).expect("sync");

    let mut start = [0; 5];
    f.seek(SeekFrom::Start(0)).expect("seek");
    f.read_exact(&mut start).expect("read");
    assert_eq!(&start, b"hello");
}

const LEVELS: [FlushLevel; 3] = [FlushLevel::Start, FlushLevel::Written, FlushLevel::Durable];

#[test]
fn every_flush_level_on_every_kind_of_mapping() {
    let mut f = tempfile::tempfile().expect("file");
    f.set_len(3 * page() as u64).expect("set_len");
    // SAFETY: the file is private to this test.
    let (shared, private) = unsafe {
        let options = MmapOptions::new();
        (options.map_mut(&f), options.map_copy(&f))
    };
    let (mut shared, mut private) = (shared.expect("map_mut"), private.expect("map_copy"));
    private[0] = 99;
    let anon = MmapMut::map_anon(page()).expect("map_anon");
    for (i, level) in LEVELS.into_iter().enumerate() {
        let at = page() + i;
        shared[at] = i as u8 + 1;
        shared.flush_with(level).expect("flush_with");
        shared.flush_range_with(at, 1, level).expect("one byte");
        shared
            .flush_range_with(3 * page(), 0, level)
            .expect("empty");
        let error = shared
            .flush_range_with(3 * page(), 1, level)
            .expect_err("outside");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        private.flush_with(level).expect("private");
        anon.flush_with(level).expect("anonymous");
    }
    let mut content = vec![0; 3 * page()];
    f.seek(SeekFrom::Start(0)).expect("seek");
    f.read_exact(&mut content).expect("read");
    assert_eq!(content[page()..page() + 3], [1, 2, 3]);
    assert_eq!(content[0], 0, "a private change reached the file");
}

/// On macOS and the BSDs such a mapping has no file to sync.
#[cfg(unix)]
#[test]
fn flushing_a_mapping_that_was_read_only() {
    let f = tempfile::tempfile().expect("file");
    f.set_len(100).expect("set_len");
    // SAFETY: the file is private to this test.
    let map = unsafe { Mmap::map(&f) }.expect("map");
    let mut map = map.make_mut().expect("make_mut");
    map[0] = 1;
    for level in LEVELS {
        map.flush_with(level).expect("flush_with");
    }
    file::sync(&f).expect("sync");
}

#[test]
fn growing_a_file_keeps_its_content() {
    let mut f = tempfile::tempfile().expect("file");
    f.write_all(b"keep").expect("write");
    file::grow(&f, 1 << 20).expect("grow");
    assert_eq!(f.metadata().expect("metadata").len(), 1 << 20);
    assert!(file::grow(&f, 1 << 20).expect("nothing to add"));
    let error = file::grow(&f, 4).expect_err("shorter");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);

    let mut content = Vec::new();
    f.seek(SeekFrom::Start(0)).expect("seek");
    f.read_to_end(&mut content).expect("read");
    assert_eq!(content.len(), 1 << 20);
    assert_eq!(&content[..4], b"keep");
    assert!(content[4..].iter().all(|b| *b == 0));
}

#[test]
fn growing_a_read_only_file_fails_and_changes_nothing() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    std::fs::write(&path, b"data").expect("write");
    let f = std::fs::File::open(&path).expect("open");
    assert!(file::grow(&f, 100).is_err());
    assert_eq!(std::fs::read(&path).expect("read"), b"data");
}

/// A flush still works when the file the mapping was made from is closed.
#[test]
fn flushing_after_the_file_is_closed() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
    };
    let f = open().expect("open");
    f.set_len(10).expect("set_len");
    // SAFETY: the file is private to this test.
    let mut map = unsafe { MmapMut::map_mut(&f) }.expect("map");
    drop(f);
    map.copy_from_slice(b"0123456789");
    map.flush().expect("flush");
    drop(map);
    assert_eq!(std::fs::read(&path).expect("read"), b"0123456789");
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
