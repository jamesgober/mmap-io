//! 2.0, reading: `open`, the map as a slice, and `refresh`.

// Miri cannot map files.
#![cfg(not(miri))]

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind as Io, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use mmap_io::{ErrorKind, MemoryMappedFile, Mmap};

fn byte(i: usize) -> u8 {
    (i % 251) as u8
}

fn bytes(from: usize, count: usize) -> Vec<u8> {
    (from..from + count).map(byte).collect()
}

fn right(all: &[u8]) -> bool {
    all.iter().enumerate().all(|(i, b)| *b == byte(i))
}

/// A file with `len` bytes, and a handle that appends to it.
fn file(dir: &tempfile::TempDir, len: usize) -> (PathBuf, File) {
    let path = dir.path().join("f");
    std::fs::write(&path, bytes(0, len)).expect("write");
    let append = OpenOptions::new().append(true).open(&path).expect("open");
    (path, append)
}

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("dir")
}

#[test]
fn a_map_is_a_slice() {
    let dir = dir();
    let (path, _) = file(&dir, 10_000);
    let map = mmap_io::open(&path).expect("open");
    assert_eq!(map.len(), 10_000);
    assert!(!map.is_empty());
    assert!(right(&map));
    assert_eq!(&map[250..253], [250, 0, 1]);
    assert!(map.starts_with(&[0, 1, 2]));
    let all: &[u8] = map.as_ref();
    assert_eq!(all.len(), 10_000);
    assert_eq!(map.path(), Some(path.as_path()));
}

#[test]
fn a_map_of_an_open_file() {
    let dir = dir();
    let (path, mut append) = file(&dir, 100);
    let map = Mmap::from_file(&File::open(path).expect("open")).expect("map");
    assert!(right(&map));
    assert_eq!(map.path(), None);
    append.write_all(&bytes(100, 50)).expect("append");
    assert_eq!(map.refresh().expect("refresh"), 150);
    assert!(right(&map));
}

#[test]
fn the_default_is_a_map_of_no_file() {
    let map = Mmap::default();
    assert_eq!((&map[..], map.len(), map.path()), (&[][..], 0, None));
    assert_eq!(map.refresh().expect("refresh"), 0);
    map.read_from_file(0, &mut []).expect("nothing");
    assert!(map.read_from_file(0, &mut [0]).is_err());
    assert_eq!(map.owned::<u8>(..).expect("owned").len(), 0);
    // Nothing to read, so the alignment of the type does not matter.
    assert_eq!(map.get_slice::<u128>(..).expect("slice"), &[] as &[u128]);
    assert_eq!(map.owned::<u128>(..).expect("owned").len(), 0);
    drop(map.tuning().lock(..).expect("nothing"));
    map.tuning().populate(..).expect("nothing");

    // It can hold the place of a map and let go of the file.
    let dir = dir();
    let (path, _) = file(&dir, 10);
    let mut map = mmap_io::open(&path).expect("open");
    assert!(MemoryMappedFile::open_rw(&path).is_err());
    assert_eq!(std::mem::take(&mut map).len(), 10);
    drop(MemoryMappedFile::open_rw(&path).expect("the file is free"));
    assert!(map.is_empty());
}

#[test]
fn an_empty_file_is_an_empty_map() {
    let dir = dir();
    let (path, mut append) = file(&dir, 0);
    let map = mmap_io::open(path).expect("open");
    assert!(map.is_empty());
    assert_eq!(&map[..], b"");
    assert_eq!(map.refresh().expect("refresh"), 0);
    append.write_all(&bytes(0, 9)).expect("append");
    assert_eq!(map.refresh().expect("refresh"), 9);
    assert!(right(&map));
}

#[test]
fn errors_say_what_failed_and_where() {
    let dir = dir();
    let path = dir.path().join("not-there");
    let error = mmap_io::open(&path).expect_err("no such file");
    assert_eq!(error.kind(), ErrorKind::Io);
    assert_eq!(error.op(), Some("open"));
    assert_eq!(error.io().expect("source").kind(), Io::NotFound);
    let text = error.to_string();
    assert!(text.starts_with("cannot open "), "{text}");
    assert!(text.contains("not-there"), "{text}");
    let source = std::error::Error::source(&error).expect("source");
    assert!(source.downcast_ref::<std::io::Error>().is_some());
    assert_eq!(std::io::Error::from(error).kind(), Io::NotFound);

    // A directory cannot be mapped. Which call refuses it differs.
    let error = mmap_io::open(dir.path()).expect_err("a directory");
    assert_eq!(error.kind(), ErrorKind::Io);
}

/// The result of most calls is then no larger than a pointer.
#[test]
fn an_error_is_one_pointer() {
    assert_eq!(
        std::mem::size_of::<mmap_io::Error>(),
        std::mem::size_of::<usize>()
    );
    fn thread_safe<T: Send + Sync + 'static>() {}
    thread_safe::<mmap_io::Error>();
    thread_safe::<Mmap>();
}

#[test]
fn refresh_shows_what_was_appended() {
    let dir = dir();
    let (path, mut append) = file(&dir, 5);
    let map = mmap_io::open(path).expect("open");
    let first = &map[..];
    let (mut len, mut old) = (5, vec![]);
    for count in [1, 4091, 4096, 1, 100_000, 7].into_iter().cycle().take(40) {
        append.write_all(&bytes(len, count)).expect("append");
        assert_eq!(map.len(), len as u64, "only refresh changes the length");
        len += count;
        assert_eq!(map.refresh().expect("refresh"), len as u64);
        assert_eq!(map.refresh().expect("nothing new"), len as u64);
        assert!(right(&map));
        old.push(&map[..]);
    }
    // Every slice taken on the way is as it was.
    assert_eq!(first, bytes(0, 5));
    assert!(old.iter().all(|slice| right(slice)));
}

/// Following a file for days must not use up address space: the map may move
/// only when the file has outgrown the room set aside for it.
#[test]
fn following_a_file_does_not_map_it_again_each_time() {
    let dir = dir();
    let (path, mut append) = file(&dir, 1);
    let map = mmap_io::open(path).expect("open");
    let (mut moves, mut at) = (0, map.as_ptr());
    for i in 0..3000 {
        append
            .write_all(&bytes(1 + i * 1000, 1000))
            .expect("append");
        map.refresh().expect("refresh");
        moves += usize::from(map.as_ptr() != at);
        at = map.as_ptr();
    }
    assert!(right(&map));
    assert!(moves <= 12, "moved {moves} times");
}

/// Each clone has its own length, so a thread can go on working with the
/// length it knows.
#[test]
fn clones_share_the_file_and_not_the_length() {
    let dir = dir();
    let (path, mut append) = file(&dir, 10);
    let one = mmap_io::open(path).expect("open");
    let two = one.clone();
    append.write_all(&bytes(10, 90_000)).expect("append");
    assert_eq!(one.refresh().expect("refresh"), 90_010);
    assert_eq!(two.len(), 10);
    let three = one.clone();
    assert_eq!(three.len(), 90_010);
    assert_eq!(two.refresh().expect("refresh"), 90_010);
    drop(one);
    assert!(right(&two) && right(&three));
}

/// Unix lets a mapped file be shortened. That must not go unnoticed.
#[test]
fn a_shortened_file_is_an_error() {
    let dir = dir();
    let (path, mut append) = file(&dir, 100_000);
    let map = mmap_io::open(&path).expect("open");
    for round in 0..2 {
        let len = map.len();
        let shorter = OpenOptions::new().write(true).open(&path).expect("open");
        if cfg!(windows) {
            shorter.set_len(10).expect_err("Windows refuses it");
            assert_eq!(map.refresh().expect("refresh"), len);
        } else {
            shorter.set_len(10).expect("shorten");
            let error = map.refresh().expect_err("shorter than the map");
            assert_eq!(error.kind(), ErrorKind::Truncated, "round {round}");
            assert_eq!(map.len(), len);
            shorter.set_len(len).expect("restore");
            assert_eq!(map.refresh().expect("refresh"), len);
        }
        // Once with the map as opened, once with one that has grown.
        append.write_all(&[1; 100]).expect("append");
        map.refresh().expect("refresh");
    }
}

/// Readers look at every byte while one thread appends and others refresh
/// the same map. The length never goes down.
#[test]
fn readers_go_on_while_the_map_grows() {
    const END: usize = 3 << 20;
    let dir = dir();
    let (path, mut append) = file(&dir, 1000);
    let (map, stop) = (mmap_io::open(path).expect("open"), AtomicBool::new(false));
    std::thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                let mut seen = 0;
                while seen < END && !stop.load(Ordering::Relaxed) {
                    let now = &map[..];
                    assert!(now.len() >= seen, "the length went down");
                    assert!((seen..now.len()).all(|i| now[i] == byte(i)));
                    seen = now.len();
                }
            });
        }
        for _ in 0..2 {
            s.spawn(|| {
                while map.refresh().expect("refresh") < END as u64 && !stop.load(Ordering::Relaxed)
                {
                }
            });
        }
        let mut len = 1000;
        while len < END {
            let count = (END - len).min(7919);
            append.write_all(&bytes(len, count)).expect("append");
            len += count;
        }
    });
    stop.store(true, Ordering::Relaxed);
    assert!(right(&map));
}

/// A writable map of the same file could change the bytes behind a slice.
#[test]
fn a_writable_map_of_the_same_file_is_refused() {
    let dir = dir();
    let (path, _) = file(&dir, 100);
    let write = |path: &Path| MemoryMappedFile::open_rw(path);
    let map = mmap_io::open(&path).expect("open");
    let second = mmap_io::open(&path).expect("more readers are fine");
    assert!(write(&path).is_err());
    let clone = map.clone();
    drop((map, second));
    assert!(write(&path).is_err(), "a clone still reads the file");
    drop(clone);
    let writer = write(&path).expect("nobody reads any more");
    let error = mmap_io::open(&path).expect_err("a writer has it");
    assert_eq!(error.kind(), ErrorKind::AlreadyMapped);
    assert!(error.io().is_none());
    drop(writer);
    mmap_io::open(&path).expect("free again");
}

/// Windows does not let a mapped file go. Also true for a map that has moved.
#[test]
fn dropping_the_map_frees_the_file() {
    let dir = dir();
    let (path, mut append) = file(&dir, 100);
    let map = mmap_io::open(&path).expect("open");
    append.write_all(&bytes(100, 100_000)).expect("append");
    map.refresh().expect("refresh");
    drop((map, append));
    let file = OpenOptions::new().write(true).open(&path).expect("open");
    file.set_len(0).expect("shorten");
    drop(file);
    std::fs::remove_file(&path).expect("remove");
}
