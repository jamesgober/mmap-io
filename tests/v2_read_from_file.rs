//! `Mmap::read_from_file`: a read that goes to the file and not to the map.
#![cfg(not(miri))]

use std::io::Write;

use mmap_io::{ErrorKind, Mmap};

fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn it_reads_what_the_map_shows() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("data");
    std::fs::write(&path, bytes(300_000)).expect("write");
    let map = mmap_io::open(&path).expect("open");
    for (at, len) in [
        (0, 300_000),
        (0, 1),
        (4095, 2),
        (123_457, 65_537),
        (299_999, 1),
    ] {
        let mut buf = vec![0xFF; len];
        map.read_from_file(at as u64, &mut buf).expect("read");
        assert_eq!(buf, map[at..at + len], "{len} bytes at {at}");
    }
}

#[test]
fn it_is_limited_to_the_map() {
    let mut file = tempfile::tempfile().expect("file");
    file.write_all(&bytes(100)).expect("write");
    let map = Mmap::from_file(&file).expect("map");
    for (at, len) in [
        (0_u64, 101),
        (100, 1),
        (99, 2),
        (u64::MAX, 1),
        (u64::MAX, 0),
        (101, 0),
    ] {
        let mut buf = vec![0xFF; len];
        let error = map.read_from_file(at, &mut buf).expect_err("outside");
        assert_eq!(error.kind(), ErrorKind::OutOfBounds, "{len} at {at}");
        assert_eq!(error.range(), Some(at..at.saturating_add(len as u64)));
        assert!(buf.iter().all(|b| *b == 0xFF), "touched the buffer");
    }
    map.read_from_file(100, &mut [])
        .expect("nothing at the end");

    // What was appended is there after `refresh`, as in the map.
    file.write_all(b"more").expect("append");
    let mut more = [0; 4];
    assert!(map.read_from_file(100, &mut more).is_err());
    map.refresh().expect("refresh");
    map.read_from_file(100, &mut more).expect("read");
    assert_eq!(&more, b"more");
}

/// On Unix, touching the map where the file has been cut off kills the
/// process. This is the way to read such a file.
#[test]
#[cfg(unix)]
fn a_missing_part_is_an_error() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("data");
    std::fs::write(&path, bytes(20_000)).expect("write");
    let map = mmap_io::open(&path).expect("open");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("file");
    file.set_len(5_000).expect("cut");

    let mut buf = [0; 1000];
    let error = map.read_from_file(4_500, &mut buf).expect_err("cut");
    assert_eq!(error.kind(), ErrorKind::Truncated);
    assert_eq!(error.range(), Some(4_500..5_500));
    let text = error.to_string();
    assert!(
        text.contains("4500..5500") && text.contains("data"),
        "{text}"
    );
    map.read_from_file(4_000, &mut buf).expect("still there");
    assert_eq!(buf[..], bytes(5_000)[4_000..]);
}

#[test]
fn threads_read_at_once() {
    let mut file = tempfile::tempfile().expect("file");
    let all = bytes(1 << 20);
    file.write_all(&all).expect("write");
    let map = Mmap::from_file(&file).expect("map");
    std::thread::scope(|s| {
        for t in 0..4_usize {
            let (map, all) = (&map, &all);
            s.spawn(move || {
                let mut buf = [0; 777];
                for i in 0..500 {
                    let at = (t * 104_729 + i * 7_919) % (all.len() - buf.len());
                    map.read_from_file(at as u64, &mut buf).expect("read");
                    assert_eq!(buf[..], all[at..at + buf.len()], "at {at}");
                }
            });
        }
    });
}
