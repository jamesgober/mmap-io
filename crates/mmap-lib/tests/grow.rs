//! `GrowMmap`: following a file that grows, at a fixed address.

// Miri cannot map files.
#![cfg(not(miri))]

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use mmap_lib::{mem, GrowMmap};

const MIB: usize = 1 << 20;

fn map(file: &File, capacity: usize) -> GrowMmap {
    // SAFETY: every test here uses a private file that it only appends to.
    unsafe { GrowMmap::map(file, capacity) }.expect("map")
}

fn byte(i: usize) -> u8 {
    (i % 251) as u8
}

fn append(file: &mut File, from: usize, count: usize) {
    let bytes: Vec<u8> = (from..from + count).map(byte).collect();
    file.seek(SeekFrom::End(0)).expect("seek");
    file.write_all(&bytes).expect("append");
}

#[test]
fn new_bytes_appear_behind_the_old_ones() {
    let mut file = tempfile::tempfile().expect("file");
    append(&mut file, 0, 100_001);
    let map = map(&file, 64 * MIB);
    let (start, old) = (map.as_ptr(), &map[..]);
    assert_eq!(old.len(), 100_001);

    // Inside the last page, past it, past 64 KiB steps, and far.
    let mut len = 100_001;
    for count in [1, 500, 4096, 65_536, 300_007, 20 * MIB + 3] {
        append(&mut file, len, count);
        assert_eq!(map.len(), len, "nothing changes before refresh");
        len += count;
        assert_eq!(map.refresh().expect("refresh"), len);
        assert_eq!(map.as_ptr(), start, "the mapping moved");
        assert_eq!(map.len(), len);
        assert!(map.iter().enumerate().all(|(i, b)| *b == byte(i)));
    }
    assert!(old.iter().enumerate().all(|(i, b)| *b == byte(i)));
    assert_eq!(map.refresh().expect("nothing new"), len);
    assert_eq!(file.metadata().expect("metadata").len(), len as u64);
}

#[test]
fn it_starts_with_an_empty_file() {
    let mut file = tempfile::tempfile().expect("file");
    let map = map(&file, MIB);
    assert!(map.is_empty());
    assert_eq!(&map[..], b"");
    assert_eq!(map.refresh().expect("still empty"), 0);
    map.flush_range(0, 0).expect("nothing to flush");

    append(&mut file, 0, 10);
    assert_eq!(map.refresh().expect("refresh"), 10);
    assert!(map.iter().enumerate().all(|(i, b)| *b == byte(i)));
    let start = map.as_ptr();
    append(&mut file, 10, 100_000);
    map.refresh().expect("refresh");
    assert_eq!(map.as_ptr(), start);
    assert_eq!(map[100_009], byte(100_009));
}

#[test]
fn the_capacity_is_a_limit_and_not_a_trap() {
    let page = mem::page_size().expect("page size");
    let mut file = tempfile::tempfile().expect("file");
    append(&mut file, 0, page);
    let map = map(&file, page + 1);
    assert_eq!(map.capacity(), 2 * page);

    append(&mut file, page, page);
    assert_eq!(map.refresh().expect("exactly full"), 2 * page);
    append(&mut file, 2 * page, 1);
    let error = map.refresh().expect_err("one byte too many");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert_eq!(map.len(), 2 * page, "the mapping stays usable");
    assert_eq!(map[2 * page - 1], byte(2 * page - 1));

    // SAFETY: as in `map` above.
    let error = unsafe { GrowMmap::map(&file, page) }.expect_err("longer than the capacity");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    // SAFETY: as above.
    let error = unsafe { GrowMmap::map(&file, usize::MAX) }.expect_err("no such address space");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

#[test]
fn writes_reach_the_file() {
    let mut file = tempfile::tempfile().expect("file");
    // SAFETY: a private file that only grows.
    let map = unsafe { GrowMmap::map_mut(&file, 4 * MIB) }.expect("map_mut");
    for len in [10, 5000, MIB + 1] {
        file.set_len(len as u64).expect("grow");
        assert_eq!(map.refresh().expect("refresh"), len);
        assert_eq!(map[len - 1], 0, "new bytes are zero");
        // SAFETY: the last visible byte, and nothing borrows it.
        unsafe { map.as_mut_ptr().add(len - 1).write(9) };
        map.flush_range(len - 1, 1).expect("flush");
        assert_eq!(map[len - 1], 9);

        let mut last = [0];
        file.seek(SeekFrom::Start(len as u64 - 1)).expect("seek");
        file.read_exact(&mut last).expect("read");
        assert_eq!(last, [9]);
    }
    let error = map.flush_range(MIB, 2).expect_err("past the end");
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
}

/// Checked before anything is mapped, so an empty file gives the same answer
/// as a full one.
#[test]
fn a_read_only_file() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    for content in [&b""[..], b"data"] {
        std::fs::write(&path, content).expect("write");
        let file = File::open(&path).expect("open");
        // SAFETY: a private file that nothing changes.
        let error = unsafe { GrowMmap::map_mut(&file, MIB) }.expect_err("map_mut");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(&map(&file, MIB)[..], content);
        // Checking changed nothing.
        assert_eq!(std::fs::read(&path).expect("read"), content);
    }
}

#[test]
fn a_write_only_file_is_refused() {
    let dir = tempfile::tempdir().expect("dir");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.path().join("f"))
        .expect("create");
    file.set_len(10).expect("set_len");
    // SAFETY: a private file that nothing changes.
    let error = unsafe { GrowMmap::map(&file, MIB) }.expect_err("not readable");
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
}

/// The right to read is enough to follow a file, at one address, whatever
/// the lengths are. On Windows each new stretch of pages is a view of its
/// own there, so the seams matter.
#[test]
fn a_read_only_handle_follows_the_file() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    let page = mem::page_size().expect("page");
    for start in [0, 1, page - 1, page, page + 1, 100_000] {
        let mut file = File::create(&path).expect("create");
        append(&mut file, 0, start);
        let map = map(&File::open(&path).expect("open"), 4 * MIB);
        let first = &map[..];
        let (mut len, mut address) = (start, None);
        let steps = [1, page - 1, page, 1, 65_536, 7, 3 * page + 5, 70_001];
        for count in steps.into_iter().cycle().take(60) {
            append(&mut file, len, count);
            len += count;
            assert_eq!(map.refresh().expect("refresh"), len);
            assert_eq!(*address.get_or_insert(map.as_ptr()), map.as_ptr());
            assert!(map.iter().enumerate().all(|(i, b)| *b == byte(i)));
        }
        assert_eq!(first.len(), start);
        assert!(first.iter().enumerate().all(|(i, b)| *b == byte(i)));
    }
    // Nothing holds the file any more.
    std::fs::remove_file(&path).expect("remove");
    std::fs::write(&path, b"new").expect("write");
}

/// The last page of the capacity can be used as well, and a file that grows
/// past it leaves the mapping as it was.
#[test]
fn a_read_only_handle_up_to_the_capacity() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    let page = mem::page_size().expect("page");
    for start in [0, 10, page] {
        let mut file = File::create(&path).expect("create");
        append(&mut file, 0, start);
        let map = map(&File::open(&path).expect("open"), 4 * page);
        append(&mut file, start, 3 * page + 1 - start);
        assert_eq!(map.refresh().expect("refresh"), 3 * page + 1);
        append(&mut file, 3 * page + 1, page - 1);
        assert_eq!(map.refresh().expect("refresh"), 4 * page);
        append(&mut file, 4 * page, 1);
        let error = map.refresh().expect_err("longer than the capacity");
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(map.iter().enumerate().all(|(i, b)| *b == byte(i)));
        assert_eq!(map.len(), 4 * page);
    }
}

/// The right to append is not enough to extend a view on Windows, but it
/// includes the right to read.
#[test]
fn a_file_opened_for_appending() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    for content in [&b""[..], b"data"] {
        std::fs::write(&path, content).expect("write");
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .expect("open");
        let map = map(&file, MIB);
        file.write_all(b"more").expect("append");
        assert_eq!(map.refresh().expect("refresh"), content.len() + 4);
        assert!(map.ends_with(b"more"));
    }
}

/// Unix lets the file be shortened. `refresh` must say so, and not hide it.
/// Windows refuses to shorten a mapped file.
#[test]
fn a_shortened_file_is_noticed() {
    let mut file = tempfile::tempfile().expect("file");
    append(&mut file, 0, 100_000);
    let map = map(&file, MIB);
    let shortened = file.set_len(10);
    if cfg!(windows) {
        assert!(shortened.is_err());
        assert_eq!(map.refresh().expect("refresh"), 100_000);
    } else {
        shortened.expect("set_len");
        let error = map.refresh().expect_err("shorter than the mapping");
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        file.set_len(100_000).expect("restore");
        assert_eq!(map.refresh().expect("refresh"), 100_000);
    }
}

#[test]
fn the_mapping_keeps_the_file_usable_after_it_is_closed() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    std::fs::write(&path, b"one").expect("write");
    let open = || OpenOptions::new().read(true).write(true).open(&path);
    let map = map(&open().expect("open"), MIB);
    // Another handle appends; the one the mapping was made from is closed.
    let mut other = open().expect("open");
    other.seek(SeekFrom::End(0)).expect("seek");
    other.write_all(b"two").expect("append");
    assert_eq!(map.refresh().expect("refresh"), 6);
    assert_eq!(&map[..], b"onetwo");
}

/// Readers check every byte they can see while one thread appends and two
/// threads refresh.
#[test]
fn readers_go_on_while_it_grows() {
    let mut file = tempfile::tempfile().expect("file");
    append(&mut file, 0, 1000);
    let map = map(&file, 32 * MIB);
    read_while_it_grows(file, &map);
}

#[test]
fn readers_go_on_while_it_grows_through_a_read_only_handle() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    let mut file = File::create(&path).expect("create");
    append(&mut file, 0, 1000);
    let map = map(&File::open(&path).expect("open"), 32 * MIB);
    read_while_it_grows(file, &map);
}

fn read_while_it_grows(mut file: File, map: &GrowMmap) {
    let done = AtomicBool::new(false);
    let end = 2 * MIB;
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                let mut seen = 0;
                while seen < end {
                    let now = &map[..];
                    assert!(now.len() >= seen, "the length went down");
                    let new = now.iter().enumerate().skip(seen);
                    assert!(new.into_iter().all(|(i, b)| *b == byte(i)));
                    seen = now.len();
                    assert!(seen == end || !done.load(Ordering::Relaxed) || map.len() == end);
                }
            });
        }
        for _ in 0..2 {
            s.spawn(|| while map.refresh().expect("refresh") < end {});
        }
        let mut len = 1000;
        while len < end {
            let count = (end - len).min(7919);
            append(&mut file, len, count);
            len += count;
        }
        while map.len() < end {
            std::thread::yield_now();
        }
        done.store(true, Ordering::Relaxed);
    });
}

/// All of them together would be more than a process can have.
#[cfg(all(windows, target_pointer_width = "64"))]
#[test]
fn dropping_gives_the_address_space_back() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("f");
    let mut file = File::create(&path).expect("create");
    append(&mut file, 0, 10);
    let read = File::open(&path).expect("open");
    let write = OpenOptions::new().read(true).write(true).open(&path);
    let write = write.expect("open");
    let mut len = 10;
    for i in 0..300 {
        let map = map(if i % 2 == 0 { &read } else { &write }, 1 << 40);
        append(&mut file, len, 5000);
        len += 5000;
        assert_eq!(map.refresh().expect("refresh"), len);
    }
}
