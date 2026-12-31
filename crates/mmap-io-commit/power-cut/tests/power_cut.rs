//! Power cuts on a real ext4 or XFS file system. `outage` records what
//! reaches the disk below the file system, rebuilds the disk as each cut
//! could have left it, mounts it and runs the check.
//!
//! The first three tests are about `outage` itself: does it see writes made
//! through a mapping at all? A test tool that misses them would pass
//! everything.
//!
//! Needs Linux, root (or passwordless `sudo`) and the `dm-log-writes` module:
//!
//! ```text
//! OUTAGE_KERNEL_WORK=/tmp/outage OUTAGE_KERNEL_MNT=/mnt/outage \
//!   cargo test -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `OUTAGE_KERNEL_FS=xfs` selects XFS.

#![cfg(target_os = "linux")]

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use mmap_io::MemoryMappedFile;
use mmap_io_commit::Options;
use outage::kernel::{FileSystem, Kernel};
use outage::{Acks, Budget, Error, Outage};

const LEN: u64 = 64 << 10;
const STAMP: usize = 1_536;
/// Far apart, and not on block boundaries.
const PLACES: [u64; 3] = [700, 20_000, 45_000];
const CHANGES: u64 = 8;

fn kernel(name: &str) -> Kernel {
    let var = |v: &str| PathBuf::from(std::env::var_os(v).unwrap_or_else(|| panic!("set {v}")));
    let fs = match std::env::var("OUTAGE_KERNEL_FS").as_deref() {
        Ok("xfs") => FileSystem::Xfs,
        _ => FileSystem::Ext4,
    };
    Kernel::new(
        var("OUTAGE_KERNEL_WORK").join(name),
        var("OUTAGE_KERNEL_MNT"),
    )
    .file_system(fs)
    .size(512 << 20)
    .log_size(1 << 30)
    .subsets(16)
}

fn stamp(i: u64) -> Vec<u8> {
    i.to_le_bytes().repeat(STAMP / 8)
}

/// Which change the file holds, or what is wrong with it.
fn change_in(bytes: &[u8]) -> Result<u64, String> {
    let first = PLACES[0] as usize;
    let n = u64::from_le_bytes(bytes[first..first + 8].try_into().unwrap());
    for p in PLACES {
        if bytes[p as usize..p as usize + STAMP] != stamp(n)[..] {
            return Err(format!("half applied: place {p} does not hold change {n}"));
        }
    }
    Ok(n)
}

fn judge(bytes: &[u8], acked: &[u64]) -> Result<(), String> {
    let last = acked.last().copied().unwrap_or(0);
    match change_in(bytes)? {
        n if n < last => Err(format!("lost: change {last} was acknowledged, found {n}")),
        n if n > last + 1 => Err(format!("change {n} was never made")),
        _ => Ok(()),
    }
}

/// `mmap-io` alone: write `places` places through the mapping, then maybe flush.
fn mapped(places: usize, flush: bool) -> impl FnOnce(&Path, &mut Acks<u64>) -> io::Result<()> {
    move |dir, acks| {
        let path = dir.join("data");
        let map = MemoryMappedFile::create_rw(&path, LEN).map_err(io::Error::other)?;
        map.flush().map_err(io::Error::other)?;
        std::fs::File::open(&path)?.sync_all()?;
        std::fs::File::open(dir)?.sync_all()?;
        acks.push(0);
        for i in 1..=CHANGES {
            for p in &PLACES[..places] {
                map.update_region(*p, &stamp(i)).map_err(io::Error::other)?;
            }
            if flush {
                map.flush().map_err(io::Error::other)?;
            }
            acks.push(i);
        }
        Ok(())
    }
}

/// Only the first place, which lies inside one block: nothing to tear.
fn first_place(dir: &Path, acked: &[u64]) -> Result<(), String> {
    let bytes = std::fs::read(dir.join("data")).map_err(|e| e.to_string())?;
    let at = PLACES[0] as usize;
    let n = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let last = acked.last().copied().unwrap_or(0);
    if n < last {
        return Err(format!("lost: change {last} was acknowledged, found {n}"));
    }
    Ok(())
}

fn message(result: Result<outage::Report, Error>) -> String {
    match result {
        Err(Error::Failed(failure)) => {
            eprintln!("{failure}");
            failure.message().to_owned()
        }
        other => panic!("expected a failing crash state, got {other:?}"),
    }
}

/// Passes only if the flushed bytes, written through the mapping and nowhere
/// else, are on the rebuilt disks.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn outage_sees_flushed_mapped_writes() {
    let report = Outage::new()
        .kernel(kernel("mapped-flushed"))
        .without_recovery_crashes()
        .run(mapped(1, true), first_place)
        .unwrap();
    eprintln!("mapped and flushed: {report}");
    assert_eq!(report.acknowledgements as u64, CHANGES + 1);
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn outage_catches_a_missing_flush() {
    let result = Outage::new()
        .kernel(kernel("mapped-unflushed"))
        .without_recovery_crashes()
        .run(mapped(1, false), first_place);
    assert!(message(result).starts_with("lost"));
}

/// The problem this crate exists for: several places and a correct flush.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn a_flush_alone_leaves_changes_half_applied() {
    let result = Outage::new()
        .kernel(kernel("mapped-three-places"))
        .without_recovery_crashes()
        .run(mapped(3, true), |dir, acked| {
            judge(
                &std::fs::read(dir.join("data")).map_err(|e| e.to_string())?,
                acked,
            )
        });
    assert!(message(result).starts_with("half applied"));
}

/// Commits, with a journal so small that it is emptied every other time.
/// With `write_back`, another thread makes the kernel write the data file at
/// moments the crate did not choose.
fn commits(write_back: bool) -> impl FnOnce(&Path, &mut Acks<u64>) -> io::Result<()> {
    move |dir, acks| {
        let path = dir.join("data");
        let file = Options::new()
            .journal_capacity(16 << 10)
            .create(&path, LEN)
            .map_err(io::Error::other)?;
        acks.push(0);
        let data = std::fs::File::open(&path)?;
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            if write_back {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        let _ = data.sync_data();
                        std::thread::sleep(std::time::Duration::from_micros(300));
                    }
                });
            }
            let result = (1..=CHANGES).try_for_each(|i| {
                file.commit(|tx| PLACES.iter().try_for_each(|p| tx.write_at(*p, &stamp(i))))
                    .map_err(io::Error::other)?;
                acks.push(i);
                Ok(())
            });
            done.store(true, Ordering::Relaxed);
            result
        })
    }
}

/// Opening repairs the file, so `outage` also cuts the power during that.
fn check_commits(dir: &Path, acked: &[u64]) -> Result<(), String> {
    let file = mmap_io_commit::open(dir.join("data")).map_err(|e| e.to_string())?;
    let view = file.read(0, LEN).map_err(|e| e.to_string())?;
    judge(&view, acked)
}

fn commits_survive(name: &str, block: u64, write_back: bool) {
    let report = Outage::new()
        .kernel(kernel(name).block(block))
        .recovery(Budget::new(8, 600))
        .run(commits(write_back), check_commits)
        .unwrap();
    eprintln!("{name}: {report}");
    assert_eq!(report.acknowledgements as u64, CHANGES + 1);
    assert!(report.states_checked as u64 > CHANGES, "{report}");
    assert!(report.recovery_states_checked > 0, "{report}");
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn commits_survive_every_cut() {
    commits_survive("commits", 4096, false);
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn commits_survive_early_write_back() {
    commits_survive("commits-write-back", 4096, true);
}

/// A device that fails its writes: commits stop, and none that returned `Ok`
/// is missing.
#[test]
#[ignore = "needs root, dm-log-writes and dm-flakey"]
fn commits_stop_when_the_device_fails() {
    for n in [2, 3] {
        let report = Outage::new()
            .kernel(kernel("commits-fault").fault(outage::kernel::Fault::writes(n)))
            .run(commits(false), check_commits)
            .unwrap();
        eprintln!("device failing after {n}: {report}");
        assert_eq!(report.acknowledgements, n, "{report}");
    }
}
