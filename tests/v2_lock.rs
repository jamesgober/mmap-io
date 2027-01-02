//! `Tuning::lock`: pages that stay in memory while the guard lives.
#![cfg(not(miri))]

use std::io::Write;

use mmap_io::{ErrorKind, Mmap};

const PAGE: usize = 4096;

fn map_of(pages: usize) -> (Mmap, std::fs::File) {
    let mut file = tempfile::tempfile().expect("file");
    file.write_all(&vec![7; pages * PAGE]).expect("write");
    (Mmap::from_file(&file).expect("map"), file)
}

#[test]
fn ranges_are_checked() {
    let (map, _file) = map_of(1);
    for range in [0..4097_u64, 4097..4097, 1..u64::MAX] {
        let error = map.tuning().lock(range.clone()).expect_err("outside");
        assert_eq!(error.kind(), ErrorKind::OutOfBounds);
        assert_eq!(error.range(), Some(range));
        assert_eq!(error.op(), Some("lock"));
    }
    drop(map.tuning().lock(7..7).expect("empty"));
}

/// Only where a program can ask which of its pages are locked.
#[cfg(any(windows, target_os = "linux"))]
mod pages_are_locked {
    use super::*;

    fn pages(from: usize, to: usize) -> std::ops::Range<u64> {
        (from * PAGE) as u64..(to * PAGE) as u64
    }

    /// Checks pages 0, 1, 2, ... of `map`; `x` is a locked one.
    #[track_caller]
    fn assert_locked(map: &[u8], expected: &str) {
        let now: String = map
            .chunks(PAGE)
            .map(|page| if locked(page.as_ptr()) { 'x' } else { '.' })
            .collect();
        assert_eq!(now, expected);
    }

    #[test]
    fn while_the_guard_lives() {
        let (map, _file) = map_of(8);
        assert_locked(&map, "........");
        // From the middle of one page into another: both as a whole.
        let guard = map.tuning().lock(5000..8193).expect("lock");
        assert_locked(&map, ".xx.....");
        let all = map.tuning().lock(..).expect("lock");
        assert_locked(&map, "xxxxxxxx");
        drop(guard);
        assert_locked(&map, "xxxxxxxx");
        drop(all);
        assert_locked(&map, "........");
    }

    /// The systems do not count: one unlock ends every lock of a page. Two
    /// parts of a program must not take each other's pages away.
    #[test]
    fn overlapping_guards_do_not_unlock_each_other() {
        let (map, _file) = map_of(8);
        let clone = map.clone();
        let a = map.tuning().lock(pages(0, 4)).expect("lock");
        let b = clone.tuning().lock(pages(2, 6)).expect("lock");
        let c = map.tuning().lock(pages(3, 4)).expect("lock");
        let same = map.tuning().lock(pages(3, 4)).expect("lock");
        assert_locked(&map, "xxxxxx..");
        drop(b);
        assert_locked(&map, "xxxx....");
        drop(a);
        assert_locked(&map, "...x....");
        drop(c);
        assert_locked(&map, "...x....");
        // In the same page, without sharing a byte.
        let first = map.tuning().lock(0..10).expect("lock");
        let last = map.tuning().lock(4000..4001).expect("lock");
        drop((same, first));
        assert_locked(&map, "x.......");
        drop(last);
        assert_locked(&map, "........");
    }

    #[test]
    fn a_hole_in_the_middle_is_unlocked() {
        let (map, _file) = map_of(8);
        let all = map.tuning().lock(..).expect("lock");
        let ends = [pages(0, 2), pages(3, 4), pages(6, 8)].map(|r| map.tuning().lock(r));
        drop(all);
        assert_locked(&map, "xx.x..xx");
        drop(ends);
        assert_locked(&map, "........");
    }

    /// `refresh` can move the map. The old memory stays locked until the
    /// guard is dropped, and dropping it does not touch the new memory.
    #[test]
    fn a_map_that_moves() {
        let (map, mut file) = map_of(4);
        let old = &map[..];
        let guard = map.tuning().lock(..).expect("lock");
        file.write_all(&[7; 2 * PAGE]).expect("append");
        map.refresh().expect("refresh");
        assert_locked(old, "xxxx");
        let again = map.tuning().lock(..).expect("lock");
        drop(guard);
        assert_locked(&map, "xxxxxx");
        if old.as_ptr() != map.as_ptr() {
            assert_locked(old, "....");
        }
        drop(again);
        assert_locked(&map, "......");
    }

    #[cfg(windows)]
    fn locked(page: *const u8) -> bool {
        use std::ffi::c_void;
        extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn K32QueryWorkingSetEx(process: *mut c_void, entries: *mut c_void, size: u32) -> i32;
        }
        // `PSAPI_WORKING_SET_EX_INFORMATION`: the address, then flags. Bit 0
        // says that the page is there, bit 22 that it is locked.
        let mut entry = [page as usize, 0];
        let size = u32::try_from(std::mem::size_of_val(&entry)).expect("size");
        // SAFETY: the buffer is valid for `size` bytes and has the layout
        // that the call expects; it does not access the address in it.
        let ok =
            unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), entry.as_mut_ptr().cast(), size) };
        assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
        entry[1] & 1 == 1 && entry[1] >> 22 & 1 == 1
    }

    /// `lo` among the flags of the mapping the page is in.
    #[cfg(target_os = "linux")]
    fn locked(page: *const u8) -> bool {
        let smaps = std::fs::read_to_string("/proc/self/smaps").expect("smaps");
        let mut inside = false;
        for line in smaps.lines() {
            let first = line.split(' ').next().unwrap_or("");
            let hex = |s| usize::from_str_radix(s, 16).ok();
            if let Some((Some(from), Some(to))) =
                first.split_once('-').map(|(a, b)| (hex(a), hex(b)))
            {
                inside = (from..to).contains(&(page as usize));
            } else if inside && first == "VmFlags:" {
                return line.split(' ').any(|flag| flag == "lo");
            }
        }
        panic!("no mapping at {page:?}");
    }
}
