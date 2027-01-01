//! Anonymous memory for buffers: where it starts, and what it is kept out of.

#[cfg(not(miri))]
use std::io::ErrorKind;

use mmap_lib::{mem, MmapMut};

/// Runs under Miri as well: code that keeps buffers in such memory can test
/// its pointer logic there.
#[cfg(any(unix, not(miri)))]
#[test]
fn it_starts_at_a_page_is_zero_and_can_be_split_by_pointer() {
    let page = mem::page_size().expect("page size");
    let mut memory = MmapMut::map_anon(4 * page).expect("map_anon");
    memory.exclude_from_fork().expect("exclude_from_fork");
    assert_eq!(memory.as_ptr() as usize % page, 0);
    assert!(memory.iter().step_by(97).all(|b| *b == 0));

    // A pool keeps the pointer and hands out a part to each user.
    let start = memory.as_mut_ptr();
    let memory = memory; // moving it does not move the bytes
    for slot in 0..4 {
        // SAFETY: each slot is one page of the live mapping, and no slice of
        // it exists.
        unsafe { start.add(slot * page).write_bytes(slot as u8 + 1, 64) };
    }
    for slot in 0..4 {
        assert_eq!(memory[slot * page..][..64], [slot as u8 + 1; 64]);
    }
}

#[cfg(any(unix, not(miri)))]
#[test]
fn excluding_empty_memory_is_fine() {
    let empty = MmapMut::map_anon(0).expect("map_anon");
    empty.exclude_from_fork().expect("fork");
    empty.exclude_from_dumps().expect("dumps");
    empty.prefer_huge_pages().expect("huge pages");
}

/// Fork, and let the child read the first byte. Did it see `expected`?
#[cfg(all(unix, not(miri)))]
fn child_sees(memory: &MmapMut, expected: u8) -> bool {
    let first = memory.as_ptr();
    // SAFETY: the child only reads one byte and leaves with `_exit`, which is
    // allowed after a fork in a process with threads. If the memory is not
    // there, the read ends the child and nothing else.
    unsafe {
        let pid = libc::fork();
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // No core dump of the child.
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::_exit(i32::from(first.read_volatile() != expected));
        }
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }
}

#[cfg(all(unix, not(miri)))]
#[test]
fn a_child_does_not_get_excluded_memory() {
    let page = mem::page_size().expect("page size");
    let mut memory = MmapMut::map_anon(2 * page).expect("map_anon");
    memory[0] = 7;
    assert!(child_sees(&memory, 7), "the test itself does not work");
    memory.exclude_from_fork().expect("exclude_from_fork");
    assert!(!child_sees(&memory, 7), "the child can read it");
    assert_eq!(memory[0], 7, "this process lost it");
    memory[2 * page - 1] = 8;
}

/// A line of what Linux says about the mapping that `memory` is in.
#[cfg(all(target_os = "linux", not(miri)))]
fn linux_says(memory: &MmapMut, what: &str) -> String {
    let start = memory.as_ptr() as usize;
    let smaps = std::fs::read_to_string("/proc/self/smaps").expect("smaps");
    let mut inside = false;
    for line in smaps.lines() {
        let range = line.split_whitespace().next().unwrap_or("");
        if let Some((from, to)) = range.split_once('-') {
            let parse = |s| usize::from_str_radix(s, 16);
            if let (Ok(from), Ok(to)) = (parse(from), parse(to)) {
                inside = (from..to).contains(&start);
            }
        } else if inside && line.starts_with(what) {
            return line.to_owned();
        }
    }
    panic!("no {what} for {start:#x}");
}

#[cfg(all(target_os = "linux", not(miri)))]
fn has_flag(memory: &MmapMut, flag: &str) -> bool {
    linux_says(memory, "VmFlags:")
        .split_whitespace()
        .any(|f| f == flag)
}

/// `dd` is "not in dumps".
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn linux_keeps_it_out_of_dumps() {
    let memory = MmapMut::map_anon(2 * 4096).expect("map_anon");
    assert!(!has_flag(&memory, "dd"));
    memory.exclude_from_dumps().expect("exclude_from_dumps");
    assert!(has_flag(&memory, "dd"));
}

/// `hg` is "huge pages wanted". Whether the kernel has one free is its
/// business, so the test only prints how many it gave.
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn linux_takes_the_hint_for_huge_pages() {
    let mut memory = MmapMut::map_anon(16 << 20).expect("map_anon");
    match memory.prefer_huge_pages() {
        Ok(()) => assert!(has_flag(&memory, "hg")),
        Err(e) => {
            let known = std::path::Path::new("/sys/kernel/mm/transparent_hugepage").exists();
            assert!(!known && e.kind() == ErrorKind::Unsupported, "{e}");
        }
    }
    memory.fill(3);
    assert!(memory.iter().step_by(4093).all(|b| *b == 3));
    println!("{}", linux_says(&memory, "AnonHugePages:"));
}

/// Memory on reserved huge pages does not need the hint. Runs where the
/// machine has such pages, and CI says with `MMAP_IO_HUGETLB` that it does.
#[cfg(all(target_os = "linux", not(miri)))]
#[test]
fn reserved_huge_pages_accept_the_hint() {
    let reserved = mmap_lib::MmapOptions::new().len(2 << 20).huge().map_anon();
    match reserved {
        Ok(memory) => memory.prefer_huge_pages().expect("prefer_huge_pages"),
        Err(e) if std::env::var_os("MMAP_IO_HUGETLB").is_some() => panic!("no huge pages: {e}"),
        Err(e) => println!("skipped, no reserved huge pages: {e}"),
    }
}

/// Where it cannot be done it is an error, and not a silent nothing.
#[cfg(not(any(
    miri,
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd"
)))]
#[test]
fn elsewhere_they_are_errors() {
    let memory = MmapMut::map_anon(4096).expect("map_anon");
    let error = memory.exclude_from_dumps().expect_err("not supported");
    assert_eq!(error.kind(), ErrorKind::Unsupported);
    let error = memory.prefer_huge_pages().expect_err("not supported");
    assert_eq!(error.kind(), ErrorKind::Unsupported);
}

#[cfg(all(
    not(miri),
    any(target_os = "linux", target_os = "android", target_os = "freebsd")
))]
#[test]
fn excluding_twice_is_fine() {
    let memory = MmapMut::map_anon(4096).expect("map_anon");
    for _ in 0..2 {
        let result = memory.exclude_from_dumps().map_err(|e| e.kind());
        assert_ne!(result, Err(ErrorKind::Unsupported));
        result.expect("exclude_from_dumps");
    }
}
