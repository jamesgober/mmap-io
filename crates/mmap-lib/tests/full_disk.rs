//! What happens on a full disk. Needs a small volume of its own, which this
//! test fills: set `MMAP_IO_SMALL_FS` to an empty directory on one with about
//! 64 MiB. CI does that with ext4, tmpfs, NTFS and APFS.

// Miri cannot map files.
#![cfg(not(miri))]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use mmap_lib::{file, GrowMmap};

const MIB: u64 = 1 << 20;

/// `ENOSPC`, or on Windows `ERROR_DISK_FULL`.
const FULL: i32 = if cfg!(windows) { 112 } else { 28 };

/// Write a file until the volume takes no more.
fn fill(path: &Path) {
    let mut filler = File::create(path).expect("filler");
    let chunk = vec![9; MIB as usize];
    let mut size = chunk.len();
    while size >= 512 {
        while filler.write_all(&chunk[..size]).is_ok() {}
        let _ = filler.sync_all();
        size /= 2;
    }
}

#[test]
fn a_full_disk_is_an_error_and_never_a_crash() {
    let Some(dir) = std::env::var_os("MMAP_IO_SMALL_FS") else {
        eprintln!("MMAP_IO_SMALL_FS not set; skipped");
        return;
    };
    let (path, filler) = (Path::new(&dir).join("data"), Path::new(&dir).join("filler"));
    let data = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("create");
    // SAFETY: only this test uses the file, and it never gets shorter than
    // what is mapped.
    let map = unsafe { GrowMmap::map_mut(&data, 1 << 30) }.expect("map");
    assert!(file::grow(&data, 8 * MIB).expect("grow"), "not reserved");
    map.refresh().expect("refresh");

    // More than the volume has: an error, and the file is as before.
    let error = file::grow(&data, 512 * MIB).expect_err("fits on the volume?");
    assert_eq!(error.raw_os_error(), Some(FULL), "{error}");
    assert_eq!(data.metadata().expect("metadata").len(), 8 * MIB);
    assert_eq!(map.refresh().expect("refresh") as u64, 8 * MIB);

    // It still can grow by what is there.
    assert!(file::grow(&data, 16 * MIB).expect("grow"), "not reserved");
    assert_eq!(map.refresh().expect("refresh") as u64, 16 * MIB);

    // Somebody else takes the rest. Every reserved byte can be written and
    // arrives.
    fill(&filler);
    let error = file::grow(&data, 24 * MIB).expect_err("the volume is full");
    assert_eq!(error.raw_os_error(), Some(FULL), "{error}");
    for start in (0..map.len()).step_by(4096) {
        // SAFETY: inside the visible bytes, and nothing borrows them.
        unsafe { map.as_mut_ptr().add(start).write_bytes(5, 4096) };
    }
    map.flush_range(0, map.len()).expect("flush");
    file::sync(&data).expect("sync");
    drop((map, data));
    let content = fs::read(&path).expect("read");
    assert_eq!(content.len() as u64, 16 * MIB);
    assert!(content.iter().all(|b| *b == 5), "data was lost");

    fs::remove_file(&filler).expect("remove");
    fs::remove_file(&path).expect("remove");
}
