//! `read_from_file`: the same bytes as `read_into`, but a disk that cannot
//! deliver them is an error instead of the end of the process.

// Miri cannot map files.
#![cfg(not(miri))]

use mmap_io::{MemoryMappedFile, MmapIoError, MmapMode};

const LEN: usize = 200_000;

fn pattern(seed: u8) -> Vec<u8> {
    (0..LEN).map(|i| (i / 7) as u8 ^ seed).collect()
}

/// Ranges at the edges, inside one page and across many.
const RANGES: [(usize, usize); 6] = [
    (0, 1),
    (0, LEN),
    (LEN - 1, 1),
    (4_095, 2),
    (10_000, 100),
    (65_000, 100_000),
];

fn assert_same_as_mapping(map: &MemoryMappedFile, expected: &[u8]) {
    for (at, len) in RANGES {
        let mut from_file = vec![0; len];
        map.read_from_file(at as u64, &mut from_file).unwrap();
        assert!(from_file == expected[at..at + len], "{at}+{len}");
        let mut mapped = vec![0; len];
        map.read_into(at as u64, &mut mapped).unwrap();
        assert!(from_file == mapped, "{at}+{len}");
    }
}

#[test]
fn reads_what_the_mapping_holds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, pattern(1)).unwrap();
    let ro = MemoryMappedFile::open_ro(&path).unwrap();
    assert_same_as_mapping(&ro, &pattern(1));
    drop(ro);

    // Writes through the mapping count at once, before any flush.
    let rw = MemoryMappedFile::open_rw(&path).unwrap();
    for seed in 2..12 {
        rw.update_region(0, &pattern(seed)).unwrap();
        assert_same_as_mapping(&rw, &pattern(seed));
    }
    rw.as_slice_mut(4_095, 2).unwrap().copy_from_slice(b"xy");
    let mut two = [0; 2];
    rw.read_from_file(4_095, &mut two).unwrap();
    assert_eq!(&two, b"xy");
}

#[test]
fn checks_bounds_like_read_into() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    let map = MemoryMappedFile::create_rw(&path, 100).unwrap();
    let mut buf = [7; 10];
    for at in [91, 100, u64::MAX] {
        assert!(matches!(
            map.read_from_file(at, &mut buf),
            Err(MmapIoError::OutOfBounds { total: 100, .. })
        ));
    }
    assert_eq!(buf, [7; 10]);
    map.read_from_file(u64::MAX, &mut []).unwrap();

    map.resize(10_000).unwrap();
    map.update_region(9_990, b"0123456789").unwrap();
    map.read_from_file(9_990, &mut buf).unwrap();
    assert_eq!(&buf, b"0123456789");
    // The file may be longer than the mapping; the mapping decides.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, b"more"))
        .unwrap();
    assert!(map.read_from_file(9_995, &mut buf).is_err());
}

/// Private changes are not in the file, so reading it would return bytes
/// the mapping does not show.
#[cfg(feature = "cow")]
#[test]
fn copy_on_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, pattern(1)).unwrap();
    let cow = MemoryMappedFile::open_cow(&path).unwrap();
    assert_same_as_mapping(&cow, &pattern(1));
    drop(cow);
    let writable = MemoryMappedFile::open_cow_writable(&path).unwrap();
    assert!(matches!(
        writable.read_from_file(0, &mut [0]),
        Err(MmapIoError::InvalidMode(_))
    ));
}

/// `update_region` in another thread is seen whole or not at all.
#[test]
fn never_sees_half_an_update() {
    let dir = tempfile::tempdir().unwrap();
    let map = MemoryMappedFile::create_rw(dir.path().join("a"), LEN as u64).unwrap();
    std::thread::scope(|s| {
        let writer = s.spawn(|| {
            for i in 0..300 {
                map.update_region(0, &vec![i as u8; LEN]).unwrap();
            }
        });
        let mut buf = vec![0; LEN];
        while !writer.is_finished() {
            map.read_from_file(0, &mut buf).unwrap();
            assert!(buf.iter().all(|&b| b == buf[0]));
        }
    });
}

/// Another program cut the file. A mapped read of the missing part would
/// kill the process with `SIGBUS`. Windows does not allow the cut.
#[cfg(unix)]
#[test]
fn a_file_cut_by_someone_else_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, pattern(1)).unwrap();
    let map = MemoryMappedFile::open_ro(&path).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(5_000)
        .unwrap();
    let mut buf = [0; 100];
    match map.read_from_file(150_000, &mut buf) {
        Err(MmapIoError::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::UnexpectedEof),
        other => panic!("{other:?}"),
    }
    map.read_from_file(4_900, &mut buf).unwrap();
    assert_eq!(buf[..], pattern(1)[4_900..5_000]);
}

#[test]
fn works_on_a_file_you_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a");
    std::fs::write(&path, pattern(3)).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let map = MemoryMappedFile::from_file(file, MmapMode::ReadOnly, &path).unwrap();
    assert_same_as_mapping(&map, &pattern(3));
}

/// A disk with one unreadable block. `.github/scripts/bad-sector.sh` makes
/// it: block 10 of the file named in `MMAP_IO_BAD_SECTOR` cannot be read.
#[cfg(target_os = "linux")]
#[test]
fn a_bad_sector_is_an_error_not_a_crash() {
    use std::os::unix::process::ExitStatusExt;
    const BLOCK: u64 = 4_096;
    let Some(path) = std::env::var_os("MMAP_IO_BAD_SECTOR") else {
        eprintln!("skipped: MMAP_IO_BAD_SECTOR is not set");
        return;
    };
    let map = MemoryMappedFile::open_ro(&path).unwrap();
    let mut buf = [0; BLOCK as usize];
    if std::env::var_os("MMAP_IO_BAD_SECTOR_TOUCH").is_some() {
        // The child: a mapped read of that block. It must not get past this.
        map.read_into(10 * BLOCK, &mut buf).unwrap();
        std::process::exit(0);
    }
    // Backwards: reading forwards, Linux fetches several blocks at once and
    // the good ones next to the bad one fail with it.
    for block in (0..20).rev() {
        let result = map.read_from_file(block * BLOCK, &mut buf);
        if block == 10 {
            let Err(MmapIoError::Io(e)) = result else {
                panic!("the bad block: {result:?}")
            };
            assert_eq!(e.raw_os_error(), Some(libc::EIO), "{e}");
        } else {
            result.unwrap();
            assert!(buf.iter().all(|&b| b == b'A'), "block {block}");
        }
    }
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_bad_sector_is_an_error_not_a_crash"])
        .env("MMAP_IO_BAD_SECTOR_TOUCH", "1")
        .status()
        .unwrap();
    assert_eq!(child.signal(), Some(libc::SIGBUS), "{child}");
    println!("bad sector tested");
}
