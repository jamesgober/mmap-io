//! `Mmap::tuning`: calls that change how fast a map is, never what it shows.
#![cfg(not(miri))]

use std::io::Write;

use mmap_io::{Advice, ErrorKind, Mmap};

const PAGE: usize = 4096;

fn map_of(len: usize) -> (Mmap, Vec<u8>, std::fs::File) {
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let mut file = tempfile::tempfile().expect("file");
    file.write_all(&bytes).expect("write");
    (Mmap::from_file(&file).expect("map"), bytes, file)
}

const ALL: [Advice; 5] = [
    Advice::Normal,
    Advice::Random,
    Advice::Sequential,
    Advice::WillNeed,
    Advice::DontNeed,
];

#[test]
fn advice_changes_no_byte() {
    let (map, mut bytes, mut file) = map_of(40 * PAGE + 7);
    for advice in ALL {
        map.tuning().advise(.., advice).expect("everything");
        map.tuning().advise(5..6, advice).expect("one byte");
        map.tuning()
            .advise(PAGE as u64 - 1.., advice)
            .expect("rest");
        map.tuning().advise(9..9, advice).expect("nothing");
        assert!(map[..] == bytes[..], "{advice:?}");
    }
    // The same for a map that has moved to a view with room behind it.
    file.write_all(&[9; 3 * PAGE]).expect("append");
    bytes.extend([9; 3 * PAGE]);
    map.refresh().expect("refresh");
    for advice in ALL {
        map.tuning().advise(.., advice).expect("everything");
        assert!(map[..] == bytes[..], "{advice:?}");
    }
}

#[test]
fn ranges_are_checked() {
    let (map, ..) = map_of(100);
    let advise = |r| map.tuning().advise(r, Advice::WillNeed);
    let populate = |r| map.tuning().populate(r);
    for range in [0..101_u64, 101..101, 100..u64::MAX] {
        for (op, result) in [
            ("advise", advise(range.clone())),
            ("populate", populate(range.clone())),
        ] {
            let error = result.expect_err("outside");
            assert_eq!(error.kind(), ErrorKind::OutOfBounds);
            assert_eq!(error.range(), Some(range.clone()));
            assert_eq!(error.op(), Some(op), "{error}");
        }
    }
    advise(100..100).expect("empty");
    populate(100..100).expect("empty");

    let (empty, ..) = map_of(0);
    empty
        .tuning()
        .advise(.., Advice::Random)
        .expect("empty map");
    empty.tuning().populate(..).expect("empty map");
}

/// Only where a program can ask, without privileges, which pages it has.
#[test]
#[cfg(any(windows, target_os = "linux"))]
fn populate_brings_the_pages_in() {
    let (map, bytes, _file) = map_of(1024 * PAGE);
    assert!(in_memory(&map[512 * PAGE..]) < 64, "there without populate");
    map.tuning().populate(..512 * PAGE as u64).expect("half");
    assert_eq!(in_memory(&map[..512 * PAGE]), 512);
    assert!(in_memory(&map[768 * PAGE..]) < 64, "more than asked for");
    // From the middle of a page to the middle of another: both are included.
    map.tuning()
        .populate(900 * PAGE as u64 + 100..902 * PAGE as u64 + 1)
        .expect("three pages");
    assert_eq!(in_memory(&map[900 * PAGE..903 * PAGE]), 3);
    assert!(map[..] == bytes[..]);
}

/// How many pages of `bytes` this process can touch without a page fault.
#[cfg(windows)]
fn in_memory(bytes: &[u8]) -> usize {
    use std::ffi::c_void;
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32QueryWorkingSetEx(process: *mut c_void, entries: *mut c_void, size: u32) -> i32;
    }
    /// `PSAPI_WORKING_SET_EX_INFORMATION`. The lowest bit of the second
    /// field says that the page is there.
    #[repr(C)]
    struct Entry {
        address: *const u8,
        attributes: usize,
    }
    let mut entries: Vec<Entry> = bytes
        .chunks(PAGE)
        .map(|page| Entry {
            address: page.as_ptr(),
            attributes: 0,
        })
        .collect();
    let size = u32::try_from(std::mem::size_of_val(&entries[..])).expect("size");
    // SAFETY: the buffer is valid for `size` bytes and has the layout that
    // the call expects; it does not access the addresses in it.
    let ok =
        unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entries.as_mut_ptr().cast(), size) };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    entries.iter().filter(|e| e.attributes & 1 == 1).count()
}

/// The same from the page table: bit 63 of an entry says that the page is
/// there. Needs no privileges; only the page's address is hidden.
#[cfg(target_os = "linux")]
fn in_memory(bytes: &[u8]) -> usize {
    use std::os::unix::fs::FileExt;
    let table = std::fs::File::open("/proc/self/pagemap").expect("page table");
    let first = bytes.as_ptr() as usize / PAGE;
    let mut entries = vec![0; bytes.len().div_ceil(PAGE) * 8];
    table
        .read_exact_at(&mut entries, first as u64 * 8)
        .expect("entries");
    let there = |e: &[u8]| u64::from_le_bytes(e.try_into().expect("8")) >> 63 == 1;
    entries.chunks(8).filter(|e| there(e)).count()
}
