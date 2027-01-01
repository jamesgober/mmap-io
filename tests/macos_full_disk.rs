//! What a mapping does on a full APFS volume (macOS).
//!
//! The tests that need a full volume create a small disk image with
//! `hdiutil`, fill it, and write through a mapping of a file on it. They
//! take some seconds and only run when `MMAP_IO_DISK_IMAGES` is set:
//!
//! ```text
//! MMAP_IO_DISK_IMAGES=1 cargo test --test macos_full_disk -- --nocapture
//! ```
#![cfg(target_os = "macos")]

use mmap_io::MemoryMappedFile;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const MIB: u64 = 1 << 20;

/// A mounted 64 MiB APFS disk image, detached on drop.
struct Volume {
    mount: PathBuf,
    // Dropped after `Volume::drop` has detached the image inside it.
    _dir: tempfile::TempDir,
}

impl Volume {
    /// `None` (and a note) unless `MMAP_IO_DISK_IMAGES` is set.
    fn new() -> Option<Self> {
        if std::env::var_os("MMAP_IO_DISK_IMAGES").is_none() {
            eprintln!("MMAP_IO_DISK_IMAGES not set; skipped");
            return None;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let image = dir.path().join("volume.dmg");
        let mount = dir.path().join("mount");
        fs::create_dir(&mount).expect("mount point");
        hdiutil(
            &[
                "create", "-ov", "-size", "64m", "-fs", "APFS", "-volname", "mmap-io",
            ],
            &image,
        );
        let mount_arg = mount.to_str().expect("UTF-8 path");
        hdiutil(&["attach", "-nobrowse", "-mountpoint", mount_arg], &image);
        Some(Self { mount, _dir: dir })
    }

    /// Write a file until the volume takes no more data.
    fn fill(&self) {
        let mut file = File::create(self.mount.join("filler")).expect("filler");
        let chunk = vec![9u8; MIB as usize];
        let mut size = chunk.len();
        while size >= 4096 {
            while file.write_all(&chunk[..size]).is_ok() {}
            let _ = file.sync_all();
            size /= 4;
        }
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(&self.mount)
            .status();
    }
}

/// Sometimes macOS fails to create a disk image. That says nothing about the
/// crate, so it is tried again, and every error is shown.
fn hdiutil(args: &[&str], image: &Path) {
    for attempt in 1..=5 {
        let output = Command::new("hdiutil")
            .args(args)
            .arg(image)
            .output()
            .expect("run hdiutil");
        if output.status.success() {
            return;
        }
        let error = String::from_utf8_lossy(&output.stderr);
        eprintln!(
            "hdiutil {args:?}, attempt {attempt}: {}: {error}",
            output.status
        );
        std::thread::sleep(std::time::Duration::from_secs(attempt));
    }
    panic!("hdiutil {args:?} failed five times");
}

fn write_every_page(map: &MemoryMappedFile) {
    for page in 0..map.len() / 4096 {
        map.update_region(page * 4096, &[5; 4096]).expect("write");
    }
}

/// The blocks were reserved behind the end of the file, so the first
/// write to each page allocated new ones: 3 MiB for this 2 MiB file.
#[test]
fn reserved_blocks_are_the_ones_the_file_uses() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("data.bin");
    let map = MemoryMappedFile::create_rw(&path, MIB).expect("create");
    map.resize(2 * MIB).expect("resize");
    let reserved = fs::metadata(&path).expect("metadata").blocks() * 512;
    if reserved < 2 * MIB {
        eprintln!("the file system reserved {reserved} bytes; skipped");
        return;
    }
    write_every_page(&map);
    map.flush().expect("flush");
    let used = fs::metadata(&path).expect("metadata").blocks() * 512;
    assert_eq!(used, reserved, "writing the reserved pages allocated more");
}

/// Space reserved by `create_rw` and `resize` takes writes on a volume
/// that is full.
#[test]
fn reserved_space_can_be_written_on_a_full_volume() {
    let Some(volume) = Volume::new() else { return };
    let path = volume.mount.join("data.bin");
    let map = MemoryMappedFile::create_rw(&path, 8 * MIB).expect("create");
    map.resize(16 * MIB).expect("resize");
    volume.fill();
    write_every_page(&map);
    map.flush().expect("flush");
    // Not only `flush`: the file itself must have no write error left.
    File::open(&path)
        .expect("open")
        .sync_all()
        .expect("sync_all");
}

/// Growing a file that already has holes still reserves the new part.
#[test]
fn growing_a_sparse_file_reserves_the_new_part() {
    let Some(volume) = Volume::new() else { return };
    let path = volume.mount.join("data.bin");
    File::create(&path)
        .expect("create")
        .set_len(8 * MIB)
        .expect("set_len");
    let map = MemoryMappedFile::open_rw(&path).expect("open");
    map.resize(16 * MIB).expect("resize");
    volume.fill();
    for page in 2048..4096 {
        map.update_region(page * 4096, &[5; 4096]).expect("write");
    }
    map.flush().expect("flush");
    File::open(&path)
        .expect("open")
        .sync_all()
        .expect("sync_all");
}

/// `msync` returns 0 on macOS when the volume has no room for the pages;
/// only syncing the file reports it. `flush` said `Ok` and the data was lost.
#[test]
fn flush_reports_a_full_volume() {
    let Some(volume) = Volume::new() else { return };
    let create = |name: &str| {
        MemoryMappedFile::builder(volume.mount.join(name))
            .size(16 * MIB)
            .sparse(true)
            .create()
            .expect("create")
    };
    let (whole, part) = (create("whole.bin"), create("part.bin"));
    volume.fill();
    write_every_page(&whole);
    write_every_page(&part);
    let flushed = [whole.flush(), part.flush_range(4096, 15 * MIB)];
    assert!(
        flushed.iter().all(Result::is_err),
        "[flush, flush_range] hid the full volume: {flushed:?}"
    );
}
