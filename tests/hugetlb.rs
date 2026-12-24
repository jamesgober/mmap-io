//! Explicit huge pages (`MAP_HUGETLB`, `RawMmapOptions::huge`) on Linux.
//!
//! These need huge pages reserved by the administrator, so they only run
//! when `MMAP_IO_HUGETLB` is set:
//!
//! ```text
//! sudo sysctl vm.nr_hugepages=16
//! MMAP_IO_HUGETLB=1 cargo test --all-features --test hugetlb -- --nocapture
//! ```
#![cfg(all(target_os = "linux", not(miri)))]

use mmap_io::raw::{RawMmapMut, RawMmapOptions};

const PAGE: usize = 4096;

/// One huge page and a bit, so the last huge page is only partly used.
/// `None` (and a note) unless `MMAP_IO_HUGETLB` is set.
fn huge_map() -> Option<RawMmapMut> {
    if std::env::var_os("MMAP_IO_HUGETLB").is_none() {
        eprintln!("MMAP_IO_HUGETLB not set; skipped");
        return None;
    }
    let huge = huge_page_size();
    let map = RawMmapOptions::new()
        .len(huge + PAGE)
        .huge()
        .map_anon()
        .expect("map huge pages: is vm.nr_hugepages set?");
    assert_eq!(map.len(), huge + PAGE);
    Some(map)
}

fn huge_page_size() -> usize {
    let info = std::fs::read_to_string("/proc/meminfo").expect("meminfo");
    let line = info
        .lines()
        .find_map(|line| line.strip_prefix("Hugepagesize:"))
        .expect("Hugepagesize");
    let kib = line.split_whitespace().next().expect("size");
    kib.parse::<usize>().expect("number") * 1024
}

/// The kernel cannot split a huge page between two hints: a range that
/// does not cover whole huge pages failed with `EINVAL`, even the whole
/// mapping if its length is not a multiple of the huge page size.
#[cfg(feature = "advise")]
#[test]
fn every_hint_is_accepted_for_any_range() {
    use mmap_io::MmapAdvice;

    let Some(mut map) = huge_map() else { return };
    map.fill(7);
    let huge = huge_page_size();
    let ranges = [
        ("whole", 0, map.len()),
        ("first huge page", 0, huge),
        ("one page", PAGE, PAGE),
        ("one byte", huge - 1, 1),
        ("across", huge - PAGE, 2 * PAGE),
        ("tail", huge, PAGE),
    ];
    let mut refused = Vec::new();
    for (name, offset, len) in ranges {
        // Each hint differs from the one before it: the kernel accepts a
        // hint that changes nothing for any range.
        for advice in [
            MmapAdvice::Sequential,
            MmapAdvice::Random,
            MmapAdvice::WillNeed,
            MmapAdvice::Normal,
        ] {
            let result = map.advise_range(advice, offset, len);
            eprintln!("{advice:?}, {name}: {result:?}");
            if result.is_err() {
                refused.push((advice, name));
            }
        }
    }
    assert!(refused.is_empty(), "refused: {refused:?}");
    assert!(map.iter().all(|&b| b == 7), "a hint changed the bytes");
}

#[cfg(feature = "locking")]
#[test]
fn lock_and_unlock() {
    let Some(map) = huge_map() else { return };
    map.lock().expect("lock");
    map.unlock().expect("unlock");
}

#[test]
fn protection_changes_keep_the_bytes() {
    let Some(mut map) = huge_map() else { return };
    map.fill(3);
    let map = map.make_read_only().expect("read-only");
    assert!(map.iter().all(|&b| b == 3));
}
