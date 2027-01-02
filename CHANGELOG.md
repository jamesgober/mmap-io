# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **The first part of the 2.0 API: reading.** `mmap_io::open(path)` gives an `Mmap`, which is used like a `&[u8]`. `refresh` makes visible what was appended to the file since, through a shared reference, and slices taken before stay valid. Clones share the memory and keep their own length. `get::<u32>(offset)` and `get_slice::<f32>(range)` read numbers, or your own types that implement `Plain`, without copying. `owned(range)` gives a slice that keeps the map alive by itself, for other threads. `read_from_file` reads through the file, so that a bad sector or a shortened file is an error and does not stop the program. `tuning()` has hints for the system (`advise`), loading ahead (`populate`) and keeping pages in memory (`lock`). Its errors are the new `Error` with an `ErrorKind`, the operation, the path and the system's answer. The 1.x types are still here and go away when the 2.0 API is complete.

### Changed

- **macOS: `flush` waits for the drive.** It called `msync` and `fsync`, which leave the data in the drive's own cache, where a power cut can lose it. It now uses `F_FULLFSYNC`, as Rust's `File::sync_data` does. A flush takes longer there: 0.76 ms instead of 0.16 ms for one page in our test. Linux and Windows already wait for the drive. `RawMmapMut::flush` changes in the same way, and a writable raw mapping keeps one file descriptor open there for it; `flush_with(FlushLevel::Written)` is the old behaviour.
- **The platform layer is a crate of its own, `mmap-lib`.** `mmap_io::raw` is a re-export of it and works as before, with two differences: `advise`, `lock` and `unlock` of the raw types no longer need the features `advise` and `locking`, and `{:?}` prints the types under their new names, `Mmap` and `MmapMut`.

### Documentation

- The 1.4.2 notes said that `as_slice` on read-only mappings costs what `memmap2` costs. That held in the program it was measured with. In other programs, [mmap-bench](https://github.com/jamesgober/mmap-bench) among them, it is up to 1.8 times as slow, which is a fraction of a nanosecond per call. The notes now say so. They also say that the comparison for small writes is with `memmap2` behind a lock: writing through an exclusive `&mut MmapMut` takes no lock and is much faster (26 times for 8 bytes in mmap-bench). For many small writes, `as_slice_mut` takes the lock once for all of them and ties with `memmap2` there.

## [1.5.0] - 2026-12-31

Minor release: one new method. Nothing else changed in the library.

### Added

- **`MemoryMappedFile::read_from_file(offset, buf)`: a disk error is an error.** It copies the same bytes as `read_into`, unflushed writes included, but the system reads them from the file instead of the mapping. A bad sector, a lost network share or a file another program cut short comes back as `MmapIoError::Io`; touching the mapping there kills the process with `SIGBUS` or `EXCEPTION_IN_PAGE_ERROR`. It costs one system call per read. Tested on a device with one unreadable block, where a mapped read of the same block does kill the process.

## [1.4.2] - 2026-12-30

Patch release: faster reads and small writes. No API was added or changed.

### Performance

- **Small writes take about half the time.** An 8-byte `update_region` took 15.2 / 18.5 ns and takes 8.3 / 9.8 ns, level with a `memmap2` 0.9.12 `MmapMut` behind a `std` `Mutex` (8.3 / 10.2 ns); without a lock, through an exclusive `&mut MmapMut`, `memmap2` is much faster (Windows 11 / Linux in WSL2, AMD Ryzen 9 9950X3D, rustc 1.95.0, release build, medians of 11 to 15 alternating rounds on a machine with other load). The count behind `pending_bytes()` was a third locked instruction per write; it now sits next to the lock word and is updated under the lock. The common path also inlines into the caller. Threads writing to their own regions gain too: 4 KiB writes on 16 threads 202 / 112 -> 147 / 73 ns per write, 8-byte writes on 32 threads 124 / 107 -> 106 / 60 ns. A `Mutex` around `memmap2` is still faster in that last case (74 / 53 ns). No API change.
- **Views and copying reads are faster with the `atomic` feature.** A view or copy of a writable mapping took two locked instructions, one for its read guard and one to publish its byte range for the check against atomic views. The range now goes into the guard's own slot. Measured on Windows 11 (AMD Ryzen 9 9950X3D, rustc 1.95.0, release build, ranges of four alternating runs on a machine with other load, before -> after): `as_slice` 64 B 22.6 to 23.7 -> 15.8 to 16.7 ns, `read_into` 8 B 16.2 to 17.3 -> 9.9 to 12.0 ns; on 16 threads 497 to 526 -> 665 to 780 M views/s and 564 to 700 -> 929 to 1028 M reads/s. The cost: creating and dropping an atomic view now also scans the lock's 64 slots and takes 129 to 184 ns instead of 116 to 137, so keep an atomic view instead of making one per operation. No change without the feature. No API change.
- **`as_slice` on read-only mappings takes less than half the time.** With the default features, reading 8 bytes through a new view took 0.71 / 1.35 ns and takes 0.29 / 0.59 ns; `&map[a..b]` on `memmap2` 0.9.12 takes 0.30 / 0.65 ns in the same run. How the two compare depends on the code around the call: in other programs `as_slice` was up to 1.8 times as slow (corrected after the release) (Windows 11 / Linux in WSL2, AMD Ryzen 9 9950X3D, rustc 1.95.0, release build, medians of 11 to 15 alternating rounds on a machine with other load). The view kept its bytes inside an enum, so every access checked which kind of view it was. Views of writable mappings and iterators cost the same as before, and so does `as_slice` with the `atomic` feature (1.2 ns on Windows; `as_slice_bytes` takes 0.27 ns there). No API change.

### Documentation

- `docs/SAFETY.md` (category 9) describes how views are registered since 1.4.0; it still described the mutexes that release replaced.
- `docs/API.md` compares the raw layer with `memmap2` 0.9.12. The old table was measured against an earlier release and showed a lead that is mostly gone on Linux.

## [1.4.1] - 2026-12-29

Patch release: two fixes. No API was added or changed.

### Fixed

- **Dropping an `EveryMillis` mapping no longer hangs on a leaked view (Windows and macOS).** If a view from `as_slice_mut` was leaked with `mem::forget` while bytes were pending, the background thread waited for that view's lock forever, and the last drop (or `unmap`) of the mapping waited for the thread. The thread now stops waiting once the last handle is gone. As before, dropping the mapping does not flush.
- **Linux: `Sequential` and `Random` hints work on explicit huge pages.** On a raw mapping made with `RawMmapOptions::huge()`, `advise` and `advise_range` failed with `EINVAL` for every range that did not cover whole huge pages, and so for the whole mapping if its length was not a multiple of the huge page size (usually 2 MiB). The hint now applies to every huge page the range touches.

### Documentation

- **The docs build without warnings on Rust 1.101.** rustdoc 1.101 resolves two links of the `raw` module docs differently and could not find their targets.
- The README, `docs/API.md` and `Cargo.toml` no longer name system calls the crate does not make (`posix_madvise`, Windows large pages).

## [1.4.0] - 2026-12-23

Minor release: fixes from a second full audit of the crate, and concurrent reads of one mapping that scale with threads. Upgrade from 1.3.0 in particular: an open that races with a resize could map past the end of the file there. No API was added or changed.

### Security

- **Soundness: an open that races with a resize maps the file's real length (regression in 1.3.0).** 1.3.0 read the length of the file just before it registered the mapping. If another mapping of the same file in this process resized it and was dropped in between, the new mapping used the old length: after a shrink, `open_ro`, `open_rw`, `open_cow` and `from_file` returned a mapping that reached past the end of the file, and a read there passed the bounds check and raised `SIGBUS` on Unix (on Windows the open failed); and `open_or_create`, which had seen an empty file, could cut a file that had been filled meanwhile back to its default size. The length is now read again when a writable mapping went away during the open. An open without such a race still costs one `fstat`.

### Performance

- **Reads of one read-write mapping scale with threads.** Read-write mappings, writable copy-on-write mappings and `AnonymousMmap` now guard their bytes with a reader-biased lock (BRAVO, Dice and Kogan 2019) instead of `parking_lot::RwLock`, whose single reader count made concurrent reads of one mapping slower as threads were added. While no writer is active, each reader marks one of 64 per-lock slots on its own cache line. Measured on Linux (WSL2 6.18, Ubuntu 24.04, AMD Ryzen 9 9950X3D, rustc 1.95.0; new bench `rw_read_scaling`, 8-byte `read_into` at random offsets of one mapping, default features, three alternating rounds on a machine with other load): 82 to 90 M reads/s on 1 thread and 24 to 28 M/s on 16 before, 84 to 119 M/s and 669 to 828 M/s now. Single-thread, ns per call (minimum over 300 batches, medians of 5 alternating runs): `read_into` 8 B 9.60 -> 7.15, `as_slice` 64 B 9.12 -> 6.41, `update_region` 8 B 13.57 -> 13.78, `as_slice_mut` 64 B 18.33 -> 18.36; `read_into` of 4 KiB is 5% slower (28.31 -> 29.70). With the `atomic` feature, see the next entry. No API change.
- **With the `atomic` feature, reads of one read-write mapping scale with threads too.** The view registry, which keeps atomic views and plain reads of the same bytes apart, took a shard mutex twice for every `MappedSlice` and its own read lock for every `read_into` and `touch`. Plain views and copies now publish their byte range in one of 64 per-mapping slots, each a single word on its own cache line, and atomic views announce themselves and scan the slots; a handshake checked with loom guarantees that an overlapping pair is never both let through. Measured on Linux (WSL2 6.18, Ubuntu 24.04, AMD Ryzen 9 9950X3D, rustc 1.95.0, `atomic` feature, medians of 5 alternating runs on a machine with other load): 8-byte `read_into` plus 8-byte `as_slice` at random offsets of one mapping, 35.6 -> 45.0 M calls/s on 1 thread, 33.2 -> 137.2 on 4, 18.8 -> 419.7 on 16. Single-thread, ns per call (minimum over 300 batches): `as_slice` 64 B 35.71 -> 25.91, `read_into` 8 B 16.81 -> 14.66, `read_into` 4 KiB 33.47 -> 32.52; writes unchanged (`update_region` 8 B 14.52 -> 14.49, `as_slice_mut` 64 B 19.23 -> 19.27). Views spread over a large mapping gain most: 64-byte `as_slice` at random offsets of a 16 MiB mapping (bench `rw_views/as_slice_64`, GitHub runner with an Intel Xeon 6973P-C, rustc 1.100.1, medians of 3 alternating rounds) 52.6 -> 28.9 ns. Plain views still cost more with the feature on than off (`as_slice` 64 B is about 7 ns without it). Ranges of 4 MiB or more or past 1 TiB, and calls that find the slots near their thread's taken, use the old locked paths. No behaviour or API change.
- **Writers are no longer starved by a steady stream of readers.** New readers now wait while a writer waits, which `read_recursive` did not do. A thread that already holds a view can still take another one while a writer waits: a writer that cannot get in within about 1.6 ms steps back, lets readers in, and tries again.

### Fixed

- **Losing a race to create a file no longer deletes the winner's file.** When two threads created the same path at once (`create_rw`, `open_or_create`, the builder's `create` and `create_new`), the second could map the new file before the first had registered it. The first call was then refused, and removed the file on its way out: the other mapping went on writing and flushing to a deleted file. The refused call now leaves the file alone. If the other mapping filled the new file and was dropped again, `create_new` now fails with `AlreadyExists` instead of resizing it, and `create_rw` clears it instead of keeping its bytes.
- **macOS: `flush()` and `flush_range()` report a full volume.** On macOS `msync` returns success when the volume has no room for the pages, so a flush of a sparse file on a full volume returned `Ok` for data that was never written. An `fsync` on the file, which does report it, now follows. `RawMmapMut::flush` does not keep the file and is unchanged; its docs say so.
- **macOS: `create_rw` and a growing `resize` reserve the file's own blocks.** The space was reserved behind the end of the file, so writing the new pages on a full APFS volume still failed, and every written page took a second block (3 MiB on disk for a 1 MiB file grown to 2 MiB). The space is now reserved before the file is extended.
- **`is_hugepage_backed()` sees huge pages of file mappings.** It read only the `/proc/self/smaps` fields for anonymous memory and hugetlbfs, so a file on a tmpfs mounted with `huge=always`, the main case where `huge_pages(true)` has an effect, reported `Some(false)` while the kernel mapped it with huge pages. It now also reads `ShmemPmdMapped` and `FilePmdMapped`, and looks at every entry of a mapping that `advise` or `lock` on a part of it has split, not only the first.
- **Creating through a symlink to a missing file works again.** `create_rw`, the builder's `create`, `open_or_create` and `copy_mmap` create the link's target, as `File::create` and `std::fs::copy` do. 1.2.0 (1.3.0 for `copy_mmap`) failed with an error.
- **Windows: a file can be truncated as soon as its last mapping is dropped.** Dropping a mapping released its registration before it unmapped the file, so a `create_rw`, a shrinking `resize` or a `copy_mmap` on another thread could be let through too early and fail with OS error 1224 ("user-mapped section open"). The file is now unmapped first.
- **Windows: `unlock` and `unlock_all` unlock a partly locked range.** Windows refuses to unlock a range if any page of it is not locked, and that error was reported as success, so after `lock(0, 4096)` and `unlock_all()` the first page stayed locked until the mapping was dropped. The locked pages of the range are now unlocked, as on Unix.
- **Bytes written by a `chunks_mut` closure that then panics count as pending.** If the caller caught the panic, `pending_bytes()` had missed them, and an `EveryMillis` mapping, which flushes only when something is pending, did not write them out in the background. An explicit `flush()` always did.
- **`watch` reports a mapped file that is removed or replaced as `Removed` on Linux.** The mapping keeps the old file alive, so Linux only reported a metadata change, the watch stayed active on the old file, and changes to a new file at the path were missed. The callback now gets `Removed` and the watch ends, as documented.
- **`watch` works on Windows for a file opened through another spelling of its name** (`DATA.BIN` for `data.bin`, or the short 8.3 name). `watch` returned `Ok`, and no event ever arrived.
- **No `watch` callback runs after its handle is dropped.** Events queued before the drop were still delivered, for example several more after a callback dropped its own handle.

### Documentation

- **Samples and contracts that no longer matched the code.** One sample in `docs/API.md` deadlocked and one did not compile; several descriptions in the README, `docs/` and the rustdoc were out of date.

## [1.3.0] - 2026-12-11

### Added

- **`MemoryMappedFile::clear_flush_error()`**: clears the stored failure of an earlier flush and returns it (see "A failed flush stays failed until you clear it" under Changed).

### Performance

- **Read-only accessors are inlined.** `as_slice`, `as_slice_bytes` and `read_into` are now `#[inline]`, with the read-only case resolved in the caller and the locked (read-write, writable copy-on-write) case kept out of line. Before, every call crossed the crate boundary and returned its `Result` through memory, which cost more than the bounds check and pointer the read itself needs. Measured on Windows 11 (AMD Zen 5, rustc 1.95.0, cargo release defaults, 256 MiB file, medians of 9 interleaved rounds), reading a `u64` at a random offset of a read-only mapping:

  | accessor | 1.2.0 | now | memmap2 0.9.12 `&m[a..b]` | unchecked raw pointer |
  |----------|------:|----:|--------------------------:|----------------------:|
  | `as_slice_bytes`, offsets in a 32 KiB window | 1.10 ns | 0.24 ns | 0.25 ns | 0.21 ns |
  | `as_slice`, same | 1.42 ns | 0.36 ns | | |
  | `read_into`, same | 3.66 ns | 0.44 ns | | |
  | `as_slice_bytes`, offsets over the whole file | 11.1 ns | 5.2 ns | 4.6 ns | 2.9 ns |
  | `as_slice`, same | 15.9 ns | 4.6 ns | | |
  | `read_into`, same | 19.4 ns | 7.2 ns | | |

  So the read-only path now matches memmap2 within noise, while staying a safe call. Copies of 4 KiB and sequential scans were already at parity and are unchanged, as are the read-write paths, where the lock dominates. No behaviour or signature change.

- **One metadata call per open instead of three.** The process-wide registry, the managed layer and the raw mapping layer each asked the OS for the file's metadata, so on Linux `open_ro` / `open_rw` / `from_file` / the builder's `open` made three `statx` calls where memmap2 makes one. The registry now returns the length it reads together with the file's identity (one `fstat` on Unix) and the mapping code reuses it. Measured on Linux (WSL2 6.18, Ubuntu 24.04, ext4; `strace -f -c`, 1,000 opens minus 0): open + map + unmap of a file is 5 syscalls, the same as memmap2 0.9.12 (was 7); `create_rw` is 8 (was 9; the extra one against memmap2 is the `fallocate` that prevents `SIGBUS` on a full disk). Time to open a 4 KiB file, map it, read two bytes and unmap it, Linux: 9.87 us -> 9.18 us, against 8.61-8.67 us for memmap2 in the same runs. Windows has no single call for the file id and the size, so an open there makes two metadata calls instead of three. No behaviour or signature change.

- **`update_region` and `try_update_region` do one atomic update fewer per write.** Every write bumped two counters: the pending bytes (reported by `pending_bytes()` under every policy) and a write count that only `FlushPolicy::EveryWrites` reads. The write count is now only kept under `EveryWrites`. Measured on Linux (WSL2 6.18, Ubuntu 24.04, AMD Ryzen 9 9950X3D, rustc 1.95.0, release defaults; medians of 15 interleaved rounds), one `update_region` of 8 bytes at a random offset: 18.1 -> 14.3 ns within a 32 KiB window, 45.7 -> 37.1 ns across a 64 MiB file. A `Mutex<memmap2::MmapMut>` locked per write measured 8.0 and 14.4-15.1 ns in the same runs, so `update_region` is still slower than that; a batch of writes under one `as_slice_mut` guard costs the same as writing through memmap2 directly (0.35 ns). No behaviour change: `pending_bytes()` and every flush policy work as before.

### Documentation

- **What a failed flush means.** `flush`, `flush_range`, `docs/API.md` and `FlushPolicy::EveryMillis` now say that `FlushFailed` means possible data loss for everything written since the last successful flush and is not safe to retry: on Linux a failed write-back is reported once per open file and the pages are usually marked clean, so a second flush returns `Ok` without writing them. Also documented: errors from `EveryMillis` background flushes are not reported to the caller, which on Linux can hide a failed write-back from a later explicit `flush()`; and a device error while reading a mapped page is `SIGBUS` / `EXCEPTION_IN_PAGE_ERROR`, never an `Err`. `docs/API.md` also stops describing the Linux `flush()` as `msync`: since 1.2 it is `fdatasync` on the file.

### Fixed

- **`AnonymousMmap::as_mut_ptr` blocked forever on a thread that held a view.** It took the mapping's write lock only to read the base address, so a thread holding a `MappedSlice`, a `MappedSliceMut` or an atomic view of the mapping waited for itself. It now takes a recursive read lock, as `MemoryMappedFile::as_mut_ptr` always did. `tests/anonymous_raw_pointers.rs`.

- **`unmap` no longer leaves an `EveryMillis` mapping without its background flusher.** When `unmap` failed because a clone was alive, and that clone was dropped as the last other handle at the same moment, the handle `unmap` handed back could keep `FlushPolicy::EveryMillis` with no worker thread, so its writes were never flushed in the background. The last-handle check in `Drop` and the handle `unmap` puts back are now ordered by one lock.

### Security

- **Soundness: `copy_mmap` and `copy_mmap_async` could overwrite or truncate a mapped file.** 1.2.0 put every constructor and `write_mmap` / `create_mmap` / `load_mmap` behind the process-wide registry, but the copy helpers still called `std::fs::copy` directly. Copying onto a file that a `MemoryMappedFile` in the same process maps changed the bytes behind its live `&[u8]` (undefined behaviour), and on Unix a shorter source truncated the file under the mapping, so the next read of the tail raised `SIGBUS`. On Windows the OS already refused such a copy (it cannot truncate a file with a mapped view). The destination is now identified and checked against the registry before it is touched: a mapped destination, through any path or hard link, is refused with `MmapIoError::InvalidMode` and left as it was. A mapped source is fine. `tests/copy_mmap_registry.rs`.

### Changed

- **A failed flush stays failed until you clear it.** After a durable flush fails, every later `flush`, `flush_range` and policy flush of that mapping, and of its clones, returns `MmapIoError::FlushFailed` without flushing, until the new `MemoryMappedFile::clear_flush_error()` is called (it returns the first failure). Before, a retry called the OS again, and on Linux that retry returns `Ok` because the kernel reports a failed write-back once and marks the pages clean: reproduced with a dm-error device on Linux 6.18 (ext4), where the retry returned `Ok`, `pending_bytes()` dropped to 0, and the file on disk still held the old bytes. The `EveryMillis` background thread, which used to drop its errors, now stores them the same way, so the next explicit `flush()` reports them. Durable flushes of one mapping are serialized from the OS call to storing its failure, so a flush that runs while another one is failing cannot return `Ok` either (on Linux only one sync per open file is told about a failed write-back). To recover: rewrite the data written since the last successful flush, call `clear_flush_error()`, flush again.
- **Licence: `MIT OR Apache-2.0`** (was `Apache-2.0`), the usual choice for Rust crates, so the crate can be used wherever either licence is required. `LICENSE` is now `LICENSE-APACHE`, next to a new `LICENSE-MIT`. Releases up to 1.2.0 stay under Apache-2.0 only.
- **`copy_mmap(path, path)` on one file is an error** (`MmapIoError::Io`, `ErrorKind::InvalidInput`) instead of destroying it: on Unix `std::fs::copy` opens the destination with `O_TRUNC` before it reads the source, so copying a file onto itself (also through a hard link or `./`) left it empty.
- **A failed `copy_mmap` no longer leaves a destination it created.** The destination is now created (empty, exclusively) before the copy so that it can be checked; if the copy then fails, that file is removed again. An existing destination is never removed.

### Deprecated

These are removed in 2.0. Each keeps working, unchanged, for the rest of 1.x; the deprecation note names the replacement, and `docs/MIGRATION_1.x_TO_2.0.md` (new) shows before and after.

- **`MemoryMappedFile::current_len()`**: use `len()`, the same value without a `Result`.
- **`TouchHint::Lazy`**: use `TouchHint::Never`, which behaves the same.
- **`FlushPolicy::Manual`**: use `FlushPolicy::Never`, which behaves the same and is the default.
- **`copy_mmap`, `delete_mmap`, `copy_mmap_async`, `delete_mmap_async`**: they copy and delete files and map nothing; use `std::fs::copy` / `std::fs::remove_file` (on a blocking pool from async code). Unlike `copy_mmap`, `std::fs::copy` does not refuse a destination that this process maps, so drop such mappings first.

## [1.2.0] - 2026-11-12

Minor release: soundness and reliability fixes from an independent review of 1.1.1. Safe code could change or truncate the bytes behind a live `&[u8]` through a second mapping of the same file, including through the crate's own `write_mmap` and `create_mmap` (undefined behaviour, and `SIGBUS` on Linux for a truncation); writes into a sparse mapping on a full disk crashed with `SIGBUS`. Both are closed for everything the crate controls. No public item was removed or renamed and no signature changed; the behaviour changes are listed under **Changed**, and code that mapped one file twice in one process now gets an error where it used to get undefined behaviour. Upgrading is recommended for every user.

### Security

- **Soundness: a second mapping of a mapped file is refused.** Every `MemoryMappedFile` is now recorded in a process-wide registry keyed by the file's identity (device and inode on Unix, volume serial number and file id on Windows), so another path to the same file (`./a.bin`, a hard link) counts as the same file. A `ReadWrite` mapping is refused while any other mapping of the file exists; a `ReadOnly` or `CopyOnWrite` mapping is refused while a `ReadWrite` one exists; read-only and copy-on-write mappings share. The refusal is `MmapIoError::InvalidMode` and happens before the file is touched. This covers every constructor (`create_rw`, `open_ro`, `open_rw`, `open_cow`, `open_cow_writable`, `open_or_create`, `from_file`, the builder) and the free functions: `write_mmap` and `load_mmap` on a mapped file are refused, and `create_rw` / `create_mmap` / builder `create` no longer truncate a file another mapping maps. Clones of one handle are unaffected: they share one lock and one view registry, as before.
- **Soundness: a shrinking `resize` is refused while another mapping of the file exists** (`ResizeFailed`), so that mapping's borrows cannot fault after the truncation. With the checks above this can only happen through `allow_aliasing`.
- **Honest safety contract.** The SAFETY comments and README claimed that in-process access was sound whatever the caller did. They now state what the crate enforces (one lock per mapping, the registry) and what the caller must still guarantee: while a borrow of a mapping is alive, no other writer modifies the file or truncates it, neither another process nor `std::fs` writes or `File::set_len` in this process. See the new "What the caller must guarantee" section on `MemoryMappedFile` and `docs/SAFETY.md`. For files other processes can write, the docs recommend the copying reads (`read_into`, `reader()`), which keep no borrow into the mapping.
- **No `SIGBUS` on a full disk for new space.** `create_rw`, the builder's `create`, `create_new` and `open_or_create`, and a growing `resize` now reserve the disk blocks of the new range (`fallocate` on Linux and Android, `F_PREALLOCATE` on macOS), so a full file system fails the call with `MmapIoError::Io` (`ENOSPC`) and leaves the file and mapping at their old size, instead of a later write through the mapping killing the process. Windows already allocated the whole length (see **Fixed**). Remaining exposure, documented: `sparse(true)`, file systems without `fallocate` support, other Unix platforms, files that were already sparse when opened, and holes punched by other programs.

### Added

- **`MemoryMappedFileBuilder::allow_aliasing`** (`unsafe fn`): skip the registry checks for the mapping being built, for callers who take on the contract themselves (the mapping is still recorded, so later checked opens see it). Its `# Safety` section states the contract: while a borrow of this mapping, or of another mapping of the same file, is alive, nothing modifies those bytes or truncates the file.
- **`MemoryMappedFileBuilder::sparse(bool)`**: keep new file space sparse instead of reserving it (the 1.1 behaviour), for files sized beyond the free disk on purpose. Applies to creation and every later growing `resize` of that mapping. No effect on Windows.

### Changed

- **A second, conflicting mapping of one file in one process is an error** (see **Security**). Code that opened a writer and a reader of the same file side by side must share one handle (clone it), drop the writer first, read the file with `std::fs`, or opt in with `allow_aliasing`. `write_mmap` on a file that is mapped elsewhere in the process fails; write through the existing handle.
- **New space is reserved on disk by default** (see **Security**). Creating a file larger than the free space now fails up front; use `sparse(true)` to keep the old behaviour. Reserving space with `fallocate` is fast on ext4, xfs, btrfs and tmpfs; on APFS `F_PREALLOCATE` is used.
- **Performance (REPS section 7, justified regression).** The reservation is real work: on the Linux CI runner (ext4) `create_rw` of 4 KiB to 1 MiB went from about 40 µs to about 140 µs, and `resize` 1 MiB -> 8 MiB -> 1 MiB from about 21 µs to about 94 µs. Reserved files can also read slower afterwards: on the same runner, random 64 B to 64 KiB reads through a fresh read-only mapping of a 16 MiB file that was created reserved and then written were up to about 2x slower than on a file created sparse, and touching every page of a never-written 1 GiB file about 15% slower; the file system lays out a reserved file differently (unwritten extents). The read and write code paths are unchanged. All benches now build their setup files with `sparse(true)`, so they measure the code paths and stay comparable with 1.1; `create_rw_reserved/*`, `resize/grow_1MB_to_8MB_reserved` and `random_read_reserved/*` measure the 1.2 default. For read-heavy files on a disk that cannot fill up, `sparse(true)` keeps the 1.1 behaviour.
- **Error variants.** An empty file opened read-write or copy-on-write (`open_rw`, `open_cow`, `open_cow_writable`, `from_file`, builder `open`, `load_mmap`, `write_mmap`) and a missing builder size (`create`, `create_new`, `open_or_create`) now return `MmapIoError::Io` with `ErrorKind::InvalidInput` instead of `ResizeFailed`: nothing was resized. A zero or oversized size is still `ResizeFailed`.
- **`create_rw` and builder `create` create the file exclusively first** and only truncate an existing file after registering it, so a failure can no longer remove a file another process created between the existence check and the open (review F-9).
- **`flush()` no longer holds the mapping lock while the device catches up** on Linux and Windows. On Linux `msync(MS_SYNC)` on a shared file mapping is `fdatasync` on the file, so the flush calls `File::sync_data` without the lock; on Windows `FlushViewOfFile` runs under the read lock and `FlushFileBuffers` after it is released. Writers, including those racing the `EveryMillis` flusher, are no longer stalled for the length of a flush. macOS and other Unix keep `msync` under the read lock.
- **`MemoryMappedFile` implements `Drop`** (and `Clone` by hand, with the same behaviour as the derived one): dropping the last handle stops and joins the `EveryMillis` flusher, so the mapping, its file and its registry entry are released when `drop` returns and the file can be mapped again at once.

### Fixed

- **`unmap()` failed spuriously with `FlushPolicy::EveryMillis`** (4 in 200 runs on Windows, 41 in 200 on Linux in the review). The flusher held a strong reference while it flushed, which `unmap` counted as another clone. The flusher now holds only a weak reference to the shared state, never a handle, and `unmap` joins it before counting clones.
- **Docs: Windows files are not sparse.** The `create_rw` and `open_or_create` docs claimed `set_len` produced a sparse file on every platform including NTFS; NTFS allocates the whole length of a file that is not marked sparse. Corrected.
- **Docs: iterators and atomic views.** The `atomic` module said a `chunks()` / `pages()` iterator covered the whole mapping against atomic views; it registers each item's range only. An atomic view ahead of the iterator is accepted, and the iterator then yields an owned snapshot (one allocation) for those bytes. The module docs and the README's zero-allocation bullet now say so.
- **Docs: `write_mmap` does not flush.** Now stated.

### Tests

- `tests/review_2026_11.rs` pins every fix above: second handles and other paths to the same file refused, readers sharing, truncation under a live slice refused (the `SIGBUS` case, run on Linux), `allow_aliasing` and the shrink refusal, no spurious `unmap` failure in 200 `EveryMillis(1)` rounds, reopening right after the last drop, the error variants, preallocation versus `sparse(true)` (Linux), `ENOSPC` instead of `SIGBUS` on a 1 MiB tmpfs (Linux, run when `MMAP_IO_SMALL_FS` points at a small file system), `flush()` completing while a writer holds the lock (Linux), and fresh files that reuse the inode number of a just-dropped mapping never being refused (Unix; the registry entry is released while the file is still open).
- CI: the benchmark gate now runs the PR head and its base alternately in three rounds on one runner and fails only when a benchmark is over the limit in all three; a single pair of runs on a shared runner flagged unchanged code (for example `flush_range`) at up to 4x.
- Unit tests for the registry and the space reservation. Existing tests that opened a second mapping of a file next to a writer now read the file with `std::fs`, drop the writer first, or opt in with `allow_aliasing`.

```toml
[dependencies]
mmap-io = "1.2"
```

## [1.1.1] - 2026-11-11

Test-only patch release: no library code changes.

### Fixed

- **`linux_schedule_flush_starts_writeback` failed on tmpfs and overlayfs** (#13). The test watches the mapping's dirty page count in `/proc/self/smaps` fall after `schedule_flush()`. On tmpfs and ramfs there is no backing store, and on overlayfs the count does not fall, so the test timed out after 20 s even though `schedule_flush` worked. It now checks the temp directory's filesystem with `statfs` and skips on tmpfs, ramfs and overlayfs, as it already skipped when the pages were clean to begin with. Reported by the Debian packager, who builds on overlayfs.

## [1.1.0] - 2026-10-07

Minor release: security fixes, soundness fixes, a first-party mapping layer, and new APIs. memmap2 is replaced by the in-house `mmap_io::raw` layer (closing RUSTSEC-2026-0186 for this crate); several fixes below are memory-safety bugs reachable from safe code (marked **soundness**), including run-time exclusion of atomic and plain views of the same bytes, so upgrading is recommended for every user. New: non-blocking `try_` accessors, opt-in writable copy-on-write mappings, `schedule_flush` (write-back without waiting), atomic views and huge pages on `AnonymousMmap`, `BufRead` for `MmapReader`, `MemoryMappedFileBuilder::create_new`, `FnMut` watch callbacks, and memmap2-style additions to `raw`. Everything is additive: no public items were removed or renamed and no signatures changed (one trait bound was relaxed); the behavior changes are listed under **Changed**.

### Security

- **`memmap2` removed; mapping now goes through the in-house `mmap_io::raw` layer** ([RUSTSEC-2026-0186](https://rustsec.org/advisories/RUSTSEC-2026-0186.html)). memmap2 before 0.9.11 did not validate `offset` / `len` in `flush_range` and `advise_range`. The memmap2 bump that first addressed this was contributed by **@merces** in #10; 1.1.0 goes further and drops the dependency. `mmap_io::raw` checks every range with overflow-checked arithmetic before any pointer math or syscall, and the managed API validates every range again under the mapping lock, pinned by `tests/range_validation_edges.rs`.
- **Removed the unused `anyhow` dependency** ([RUSTSEC-2026-0190](https://rustsec.org/advisories/RUSTSEC-2026-0190.html)).
- **`event-listener` 5.4.1 -> 5.4.2** in `Cargo.lock` ([RUSTSEC-2026-0221](https://rustsec.org/advisories/RUSTSEC-2026-0221.html)). Reached through `blocking` under the `async` feature.

### Added

- **`mmap_io::raw`**: a first-party, dependency-free memory-mapping layer (`RawMmap`, `RawMmapMut`, `RawMmapOptions`, `offset_granularity`) for Unix (`mmap` / `msync` / `munmap`) and Windows (`CreateFileMappingW` / `MapViewOfFile` / `FlushViewOfFile` + `FlushFileBuffers`), with a stub that returns `Unsupported` elsewhere. Its API follows memmap2's shape for the calls most code uses, so migrating is mostly an import change. Durable `flush` on every platform, offsets aligned to the OS granularity (64 KiB on Windows), mapping past end of file rejected up front instead of faulting on access, zero-length windows without an OS mapping. Measured never slower than memmap2 0.9.11; on Windows, map+drop is up to 2x faster (no write/exec probing, no handle duplication for read-only maps). Covered by unit, integration, concurrency, leak, property, Miri (range arithmetic) and fuzz (`raw_map`) tests. The managed `MemoryMappedFile` is built on it.
- **`raw` additions from memmap2's API.** `RawMmapOptions::populate()` (`MAP_POPULATE` on Linux / Android, ignored elsewhere) and `RawMmapOptions::huge()` (`MAP_HUGETLB` for `map_anon` on Linux / Android; the OS mapping is rounded up to whole huge pages and no fallback is attempted). `RawMmapMut::make_read_only(self) -> io::Result<RawMmap>` and `RawMmap::make_mut(self) -> io::Result<RawMmapMut>` (`mprotect` / `VirtualProtect`; a mapping made read-only gets its original shared, copy-on-write or anonymous access back; a mapping created read-only can be made writable on Unix if the file was opened for writing, and never on Windows, where it returns `Unsupported` because a `PAGE_READONLY` section cannot become writable). `advise` / `advise_range` (feature `advise`, reusing `MmapAdvice`; ranges validated before the syscall, start widened to a page; `DontNeed` refused with `InvalidInput` on copy-on-write and anonymous mappings, where it would discard private pages under live borrows) and `lock` / `unlock` (feature `locking`) on both `RawMmap` and `RawMmapMut`.
- **Non-blocking accessors** on `MemoryMappedFile`: `try_as_slice(offset, len) -> Result<Option<MappedSlice<'_>>>`, `try_as_slice_mut(offset, len) -> Result<Option<MappedSliceMut<'_>>>`, `try_update_region(offset, data) -> Result<bool>`; and on `AnonymousMmap`: `try_as_slice`, `try_as_mut_slice`, `try_update_region`. They return `Ok(None)` / `Ok(false)` instead of waiting for the mapping lock (`try_read_recursive` / `try_write`), and otherwise match the blocking versions (mode checks, validation under the lock, zero-length rule, atomic-overlap check, pending-bytes accounting and flush policy, the policy flush running under the already-held lock). This is the documented way to write from a thread that may hold a view, where the blocking methods deadlock. `tests/try_accessors.rs`.
- **`MemoryMappedFile::schedule_flush()` and `schedule_flush_range(offset, len)`**: start write-back without waiting for durability. Linux uses `sync_file_range(SYNC_FILE_RANGE_WRITE)` on the backing file (it really starts write-out, unlike `msync(MS_ASYNC)`, which Linux ignores); macOS and other Unix use `msync(MS_ASYNC)`; Windows uses `FlushViewOfFile` without `FlushFileBuffers`. **Not durable**: `flush()` / `flush_range()` remain the only durable calls, and `pending_bytes()` is not reset. Ranges are validated like `flush_range`; `ReadOnly` and `CopyOnWrite` mappings are validated no-ops. Measured in `docs/PERFORMANCE.md` (Linux, 4 KiB: 0.28 µs vs 4.7 ms for `flush_range`). `tests/schedule_flush.rs`, including a Linux check that dirty pages are actually written back.
- **Atomic views on `AnonymousMmap`** (feature `atomic`): `atomic_u64`, `atomic_u32`, `atomic_u64_slice`, `atomic_u32_slice`, with the same signatures, view types (`AtomicView` / `AtomicSliceView`) and checks (alignment, bounds, overlap with live views) as on `MemoryMappedFile`. The module docs used to say anonymous mappings had none. `tests/anonymous_atomic.rs`.
- **Opt-in writable copy-on-write mappings** (feature `cow`): `MemoryMappedFile::open_cow_writable(path)`, `MemoryMappedFileBuilder::cow_writable(bool)` (used with `MmapMode::CopyOnWrite` by `open`, `create` and `open_or_create`; ignored for the other modes) and `MemoryMappedFile::is_cow_writable()`. Such a mapping is mapped privately writable (`MAP_PRIVATE` / `PAGE_WRITECOPY` through `raw::RawMmapOptions::map_copy`): `update_region`, `try_update_region`, `as_slice_mut`, `try_as_slice_mut`, `SegmentMut`, `chunks_mut`, `as_mut_ptr` and the atomic views write private pages, visible through the mapping and its clones, never written to the file, lost on drop. `flush` / `flush_range` stay `Ok` no-ops (ranges validated), `pending_bytes()` stays 0, `resize` returns `InvalidMode`. It takes the same locks as `ReadWrite`, so a live view blocks the write methods; `as_slice_bytes` returns `InvalidMode` on it (it cannot guard a plain `&[u8]` against writers); `advise(.., DontNeed)` takes the write lock, because on Linux it discards the private copies (the range reads the file again). On Windows a private view is charged against the system commit limit for its whole length. Copy-on-write mappings opened any other way (`open_cow`, the builder without the flag, `load_mmap`, `from_file`) behave as in 1.0: read-only through the safe API, every write method returns `InvalidMode`, `as_slice_bytes` works, `flush` is an `Ok` no-op. `tests/cow_writable.rs` (private writes never reach the file, read back with `std::fs::read`; default mappings refuse every write on every constructor).
- **`MmapReader` implements `std::io::BufRead`.** On `ReadOnly` and default (read-only) `CopyOnWrite` mappings `fill_buf` returns the rest of the mapping zero-copy, so `lines()`, `read_until` and `split` work on the mapped memory directly. On `ReadWrite` / writable `CopyOnWrite` mappings lending mapped bytes would require holding a read guard between calls (blocking writers, deadlocking a write on the reader's thread), so `fill_buf` copies up to 4 KiB into a buffer inside the reader (through `read_into`, atomic-view aware) and holds no lock. The buffer is inline rather than heap-allocated so `MmapReader` keeps no drop glue: code that drops the mapping after the reader's last use still compiles. Its auto traits are unchanged. `tests/reader_bufread.rs`.
- **`MemoryMappedFileBuilder::create_new()`**: like `create()`, but fails with `MmapIoError::Io` (`ErrorKind::AlreadyExists`) instead of truncating an existing file (exclusive create: `O_EXCL` / `CREATE_NEW`). Requires `ReadWrite` mode (`InvalidMode` otherwise); size and mode are checked before the filesystem is touched, and a file it created is removed again if sizing or mapping fails. Applies every builder option like `create()`. `tests/create_new.rs`, including a race where exactly one of several threads wins.
- **`AnonymousMmap::with_huge_pages(size)`** (feature `hugepages`) and **`AnonymousMmap::is_hugepage_backed()`**. On Linux `with_huge_pages` tries `MAP_HUGETLB` first and, when the kernel refuses (no reserved huge pages, the common case), falls back to a normal mapping with `madvise(MADV_HUGEPAGE)`; the fallback never fails the call. Windows large pages need `SeLockMemoryPrivilege` and are not attempted; on Windows and macOS it is the same as `new`. `is_hugepage_backed` reports what the kernel did, as on `MemoryMappedFile`. `tests/anonymous_hugepages.rs` (fallback path exercised on Linux).
- **`impl Debug for MappedSliceMut`**, formatting the bytes like `MappedSlice`'s `Debug`.

### Fixed

- **Soundness: atomic views and plain views of the same bytes could coexist.** An `AtomicView` / `AtomicSliceView` and a `MappedSlice` (or iterator item, `Segment::as_slice`) both hold read guards, so a safe atomic `store` could race with the slice's plain reads, which is undefined behavior; two atomic views of different element sizes over the same bytes were mixed-size atomic accesses. 1.0 documented this as the caller's responsibility. Each writable mapping (`ReadWrite`, writable `CopyOnWrite`, `AnonymousMmap`) now tracks the byte ranges of its live views and refuses the overlapping combinations with `MmapIoError::InvalidMode`; disjoint ranges are unaffected. Copying reads (`read_into`, `read_bytes`, `MmapReader`, owned iterators, `touch_pages`) are never refused: they read bytes under a live atomic view with atomic loads of the view's element size. `chunks()` / `pages()` items that overlap a live atomic view are owned copies instead of borrows. See `docs/SAFETY.md` category 9 and `tests/atomic_plain_exclusion.rs`. Without the `atomic` feature the tracking compiles to nothing.
- **Soundness: use-after-free through `chunks()` / `pages()` items.** On RW mappings the read guard lived in the iterator while yielded items were plain borrows, so an item kept after the iterator was dropped pointed into memory that `resize()` could unmap. Every yielded item now holds its own read guard.
- **Soundness: atomic views on read-only pages.** `atomic_u32` / `atomic_u64` and the slice variants returned views into RO and COW mappings whose safe `store` / `fetch_add` fault the process. They now return `MmapIoError::InvalidMode` unless the mapping is `ReadWrite` (or, with the new opt-in, a writable copy-on-write mapping, whose private pages are writable).
- **Soundness: range checks against a stale length.** Accessors read the cached length, validated, and only then took the map lock, so a concurrent `resize()` could make `read_into` / `as_slice` index past the new mapping (panic, or `SIGBUS` on Linux). Every accessor now validates against the length of the mapping its guard protects. `advise()` and `lock()` / `unlock()` keep the guard alive across the syscall instead of releasing it before using the pointer.
- **Soundness: `resize()` truncated before locking.** A shrink called `set_len` before taking the write lock, so live views of the tail faulted with `SIGBUS`. `resize()` now takes the write lock first.
- **Soundness: `Send` impls relied on parking_lot internals.** `ChunkIterator`, `AtomicView`, and `AtomicSliceView` claimed parking_lot read guards are `Send`; they are not unless the `send_guard` feature is on. The feature is now enabled and a compile-time assertion guards it.
- **Explicit `flush()` never flushed.** Under the default `FlushPolicy::Never` / `Manual` the dirty counter was never incremented, and `flush()` / `flush_range()` returned early when it was zero; writes through `as_slice_mut`, `chunks_mut`, atomics, `as_mut_ptr`, and `SegmentMut` never counted under any policy. On Linux the flush path used `msync(MS_ASYNC)`, which only schedules writeback. `flush()` now always performs a synchronous flush on RW mappings (`msync(MS_SYNC)` on Unix, `FlushViewOfFile` + `FlushFileBuffers` on Windows). See **Changed** for the counter semantics and **Performance** for the cost.
- **`flush_range()` debited the global counter by an unrelated range**, which could suppress the next `EveryBytes` flush. A partial range now leaves the counter unchanged; a range covering the whole mapping resets it.
- **Windows `resize()` shrink was virtual.** It only lowered the cached length: the file never shrank, and a later grow failed with os error 1224 or exposed the bytes that should have been cut off. The view is now unmapped, the file truncated, and the prefix remapped.
- **Same-thread deadlock with a queued writer.** Taking a second read view (or calling `read_into`) on a thread that already held one deadlocked once another thread was waiting for the write lock. Read paths now use recursive read locks.
- **`huge_pages(true)` pre-faulted the whole file.** The builder ran `madvise(MADV_POPULATE_WRITE)` over every mapping of 2 MiB or more, allocating every block of a sparse file and dirtying every page. It now only issues the `MADV_HUGEPAGE` hint.
- **Builder `open()` ignored `FlushPolicy::EveryMillis` and `TouchHint::Eager`** (no flusher thread was started), and `open_or_create()` inherited that on its open path. All builder RW paths now apply every option.
- **`open_or_create()` could truncate a file created concurrently** (`exists()` followed by a truncating create). It now opens without truncating and creates with `create_new`.
- **`create_mmap_async()` truncated the file before validating the size.** It now delegates to `create_rw`, which validates first.
- **`SegmentMut::write` wrote past the segment** when `data` was longer than the segment. It now returns `OutOfBounds` (segment-relative fields).
- **`advise()` failed with `EINVAL` on Linux and macOS for offsets that are not page multiples.** The range start is now widened down to a page boundary.
- **`MmapReader::seek(SeekFrom::End(i64::MIN))` panicked**, and seeking before position 0 silently clamped. Seeking now matches `std::io::Cursor`: `InvalidInput` for negative or overflowing targets, position unchanged.
- **`utils::align_up(u64::MAX, 4096)` overflowed** (panic in debug, 0 in release). It now saturates to `u64::MAX`.
- **`TimeBasedFlusher` and `WatchHandle` drop.** Both spawned a throwaway thread to join their worker, so the worker could still run after the drop returned. They now join directly (skipping the join when dropped on the worker itself), and the flusher sleeps on a condition variable instead of waking every 50 ms. `Drop` never panics.
- **`utils::ensure_in_bounds` / `slice_range` accepted overflowing ranges when `total == u64::MAX`.** The saturated end compared equal to `total`, so `slice_range` then overflowed computing the end (panic in debug builds, wrapped range in release). Both now use `checked_add` and return `OutOfBounds` on overflow. Found by the `bounds_checks` fuzz target.
- **`AnonymousMmap` rejected zero-length requests past the end**, unlike every other range API. `read_into`, `update_region`, `as_slice`, `as_mut_slice` (and the new `try_` methods) now accept a zero-length request at any offset and do nothing.
- **`AnonymousMmap` read paths used fair read locks**, so a thread holding one view deadlocked taking a second one while a writer was queued. They now use recursive read locks, as `MemoryMappedFile` does (also for the new atomic views).
- **`SegmentMut::write` succeeded on a segment cut off by a shrinking `resize`** when `data` alone still fit the parent. The whole segment is now validated against the current mapping length under the write lock, and the write returns `OutOfBounds` as documented.
- **`chunks_mut(0)` on a read-only mapping returned `Ok`**; the mode is now checked before the zero-chunk-size shortcut, so it returns `InvalidMode` like every other chunk size.
- **`create_rw` left the file behind when sizing or mapping failed.** A file it created is removed again; a pre-existing file (already truncated by `create_rw`'s open) is set back to length 0 instead of staying extended.

### Changed

- **Atomic and plain views of the same bytes are refused at run time** (see **Fixed**). `as_slice`, `try_as_slice` and `Segment::as_slice` return `InvalidMode` for a range that overlaps a live atomic view; `atomic_u32` / `atomic_u64` and the slice variants return `InvalidMode` for a range that overlaps a live `MappedSlice` or iterator item, or a live atomic view of the other element size (checked after alignment and bounds). Iterator items that overlap a live atomic view are owned copies (one allocation). Code that keeps atomic and plain regions disjoint, as 1.0 required, is unaffected; code that creates atomic views while another thread scans the same bytes (for example `chunks()` over the whole file) can now see `InvalidMode` for that moment and should create its atomic views up front or retry (`tests/feature_integration.rs` needed such a retry). With the `atomic` feature on, each RW / writable COW plain view costs one extra lock round trip (see **Performance**).
- **`advise` and `lock` / `unlock` go through the raw layer** (`madvise` / `PrefetchVirtualMemory`, `mlock` / `VirtualLock`), and `lock` / `unlock` widen the start down to a page boundary like `advise`. Error variants and messages are unchanged.
- **Zero-length range rule.** A zero-length request is accepted at any offset and does nothing, on every range API. Before, `as_slice`, `as_slice_mut`, `read_into`, and `Segment::new` rejected a zero-length request past the end while `flush_range`, `advise`, and the rest accepted it. Atomic views are not range requests and are unchanged. Documented in the crate docs and `docs/API.md`.
- **`pending_bytes()` counts every write path under every policy**: `update_region`, `MappedSliceMut` (on drop), `chunks_mut`, atomic views (their size, on drop), and `as_mut_ptr` (the whole mapping). Under `EveryWrites` it now reports bytes, not the call count. It only drives automatic flushes; explicit `flush()` ignores it.
- **Atomic views require a `ReadWrite` mapping** (or a writable copy-on-write one, see **Added**; `InvalidMode` on RO and default COW, see **Fixed**). Checks run in the order mode, alignment, bounds.
- **`resize()` truncates on Windows** and fails with `MmapIoError::Io` if another independent mapping of the same file is open, since Windows cannot truncate a mapped file. The mapping is restored at its old length in that case.
- **`open_or_create()` extends an existing zero-length file** to `default_size` instead of failing, and never leaves an empty file behind when it errors. Builder `open_or_create()` defaults to `ReadWrite` on both paths, as documented; it opened existing files read-only before.
- **`huge_pages(true)` is a hint**: `madvise(MADV_HUGEPAGE)` on Linux RW mappings (including after `resize`), no effect elsewhere. `MAP_HUGETLB` and Windows large pages were documented but never attempted; the docs now say so.
- **parking_lot's `send_guard` feature is enabled.** parking_lot rejects `send_guard` together with its `deadlock_detection` feature, so a dependency graph that turns on `parking_lot/deadlock_detection` no longer compiles with mmap-io.
- **`MappedSlice` and `MappedSliceMut` are now `Send`** (additive auto-trait change; `public-api.txt` updated). `MappedSliceMut` gained a `Drop` impl (pending-bytes accounting).
- **`chunks()`, `pages()`, `chunks_owned()`, `pages_owned()`, and `chunks_mut()` no longer contain unreachable `expect` calls**; their incorrect `# Panics` sections are gone. `ChunkIteratorMut` reads the mapping length under its write lock.
- **Dependencies:** `thiserror` and `cfg-if` removed (`MmapIoError` implements `Display` / `Error` / `From<io::Error>` by hand with byte-identical messages, pinned by a test); `libc` is a Unix-only dependency; docs.rs metadata drops the redundant `features = ["async"]`.
- **Internals:** the cached length and the flush counters are `AtomicU64` instead of `RwLock<u64>`; `MappedSlice` caches its slice pointer at construction instead of re-indexing the guard on every deref.
- **CI:** tests run for the default feature set, all features, no features, and each feature alone on Linux, macOS, and Windows; a new MSRV job builds the library on 1.75 on all three OSes; the bench-regression gate (which could never fail) parses critcmp's table and uses the REPS.md 10% limit; `actions/cache` v6 and `actions/upload-artifact` v7; tool installs no longer come from never-expiring caches.
- **`MemoryMappedFile::watch` accepts `FnMut` callbacks** (the bound was `Fn(ChangeEvent) + Send + 'static`). The callback only ever runs on the dispatcher thread, one call at a time, so it may keep mutable state without a lock. Relaxing a bound on a method's own type parameter is not a breaking change: every `Fn` closure is `FnMut`, no public trait carries the bound, and explicit type arguments still satisfy it.

### Performance

Measured with `cargo bench --all-features --bench mmap_bench` on the reference machines in `docs/PERFORMANCE.md` (Windows 11 / NTFS on SSD, and WSL2 Ubuntu / ext4 on the same SSD), 1.0.0 vs this release. REPS.md section 7 requires flush changes to state their measured cost and any regression above 10% to be justified:

- **Flush paths are much slower because they now flush.** `flush_range` after a small write: 36-67 ns -> 0.43-1.28 ms (Windows), 35-61 ns -> 1.1-2.1 ms (Linux). `update_region` + `flush()`: 43 ns-16 µs -> 0.44-0.87 ms (Windows), 66 ns-14 µs -> 0.87-1.75 ms (Linux). The 1.0 numbers measured a flush that never reached the OS; there was no fast flush to preserve. Justified: the old behavior was a durability bug.
- **`EveryBytes(64 KiB)` sequential write on Linux: 62 µs -> 58 ms** (`msync(MS_ASYNC)` -> `MS_SYNC`, 64 flushes). Unchanged on Windows (19 ms), where the flush was already synchronous. **`EveryBytes(n)` threshold bench** (one flush per write) on Linux: 0.15-15 µs -> 0.95-1.7 ms. Justified: same reason.
- **`EveryMillis(10)` sequential write on Linux: 55 µs -> 80 µs**, because the background flush now holds the read lock for a synchronous `msync` that writers wait for. Windows: 71 µs -> 58 µs (noise).
- **`resize` grow + shrink on Windows: 24 µs -> 77 µs**, because a shrink now really unmaps, truncates, and remaps (1.0 only lowered the cached length, which was the bug). Linux: 6.9 µs -> 6.1 µs.
- **Faster:** zero-copy `chunks()` / `pages()` about 3x (16 MiB file, 4 KiB chunks: 26 µs -> 8-10 µs), random `as_slice` 4-10x (e.g. 64 B: 95 ns -> 11 ns Windows, 77 ns -> 15 ns Linux), `as_slice` on RO 2.5x (14 ns -> 5.5 ns), small `read_into` 10-25% (one lock acquisition instead of two), from the cached slice pointer, inlined accessors, and the atomic length.
- **Within noise, flagged for the record:** `sequential_read/as_slice` at 16 MiB measured 1.2-1.45x slower on Linux and 0.9-1.33x on Windows across three reruns, while two runs of the unchanged 1.0 build differed by up to 1.3x on the same benches. The RO `as_slice` path does the same work as in 1.0 (one bounds check, no lock). `create_rw` and `open_cow` on Windows swung more than 2x between runs of the same build.
- **Atomic / plain view check** (see **Fixed**): with the `atomic` feature on, each plain view of a RW / writable COW mapping costs about 25-30 ns more (one shard lock to register, one to deregister): `as_slice` 9 -> 38 ns (Windows) / 9 -> 40 ns (Linux), a `chunks()` item 9.6 -> 34 ns / 9.4 -> 37 ns, `read_into` 64 B 9.7 -> 18.5 ns / 10 -> 20 ns (hot-cache loop). A 16 MiB RW scan in 4 KiB chunks goes from about 40 µs to 155 µs. Without the `atomic` feature, and on read-only mappings, nothing changes. Justified as a soundness fix (REPS.md section 2); numbers in `docs/PERFORMANCE.md`.
- **`schedule_flush_range`** (new): on Linux 0.28 µs for a 4 KiB range versus 4.7 ms for the durable `flush_range`; on Windows 0.3 ms versus 6 ms on the same run.

### Documentation

- **`docs/SAFETY.md` rewritten** around the locking model: who holds which guard, validation under the guard, the per-platform `resize` protocol, every `unsafe` category by function name, and what the crate cannot guarantee (other processes, mixing atomic and plain access to the same bytes, raw pointers).
- **README, `docs/API.md`, rustdoc, examples:** `flush()` semantics and durability vs visibility; any live read view blocks every write (not only `resize`) and a same-thread write deadlocks; COW mappings are read-only in practice; `TouchHint::Lazy` equals `Never`; async helpers are runtime-agnostic and `update_region_async` allocates; corrected the README iterator example and version strings.
- **`docs/PERFORMANCE.md`** re-measured for every flush path; the "36 ns microflush" figure measured a flush that never ran.
- **`REPS.md`:** section 4 matches the real signatures, 4.3 describes the huge-page hint, 5.1 / 5.2 describe the locking and range rules, section 10 lists the actual dependencies, section 11 lists the four fuzz targets and what CI runs on MSRV.

### Notes

- MSRV unchanged at Rust 1.75 (library). The test suite's dev-dependencies (`proptest` 1.11, `half` 2.6 via `criterion`) need a newer toolchain.
- New regression tests: `tests/soundness_regressions.rs`, `tests/behavior_regressions.rs` and `tests/v1_1_regressions.rs`, plus unit tests for the flusher shutdown and a hugepages sparse-file test.

<br>

<!-- VERSION: 1.0.0 -->
## [1.0.0] - 2026-05-18

The stable release. API surface is now locked under SemVer: breaking
changes require a major-version bump (`2.0.0`), additive features ship
as minor bumps (`1.1.0`+), bug fixes ship as patch bumps (`1.0.1`+).
CI enforces this via `cargo-semver-checks` and a new `cargo public-api`
diff workflow.

API-compatible with `0.9.11`. Callers on `0.9.11` upgrade by bumping
the version string. See [`docs/MIGRATION_0.9_TO_1.0.md`](docs/MIGRATION_0.9_TO_1.0.md)
for the full upgrade story, including the recovery path for callers
still on `0.9.6` or earlier.

### Added

- **`AnonymousMmap`** (new module `mmap_io::anonymous`). Process-local memory mapping with no backing file. Useful for shared scratch memory between threads, large temporary allocations that should bypass the heap, or as the kernel-side substrate for fd-passing IPC patterns. Pages are zero-initialized on first touch; memory is released when the value drops. Methods: `new(size)`, `len`, `is_empty`, `read_into`, `update_region`, `as_slice`, `as_mut_slice`, `as_ptr` / `as_mut_ptr` (unsafe). 17 tests in `tests/v1_0_0_additions.rs`. Closes audit F1.
- **`MemoryMappedFile::is_hugepage_backed() -> Option<bool>`**. Runtime introspection for whether the kernel currently backs a mapping with huge pages. On Linux, parses `/proc/self/smaps` and inspects `AnonHugePages`, `Private_Hugetlb`, `Shared_Hugetlb` for the entry containing the mapping's base address. Returns `Some(true)` if any portion is huge-page backed, `Some(false)` for regular pages, `None` on non-Linux platforms or when the lookup fails. Closes audit F4.
- **Multi-process IPC integration test** (`tests/ipc_cross_process.rs`). Verifies bidirectional byte visibility: parent writes, spawns child via `std::process::Command::new(std::env::current_exe())`, child reads parent's writes and writes its own bytes, parent verifies child's writes. The test invokes itself with libtest's `--exact` filter so only the target test function runs in the child. Closes audit T6.
- **`public-api.txt`** committed to the repository. A `cargo public-api --simplified --all-features` snapshot of the locked 1.0.0 surface. A new CI workflow (`.github/workflows/public-api.yml`) regenerates the snapshot on every PR and fails the build if the diff is non-empty without an accompanying snapshot update. Catches accidental API changes at PR review time rather than at release.

### Changed

- **`# Errors` and `# Panics` rustdoc completeness pass.** Every `Result`-returning public method now documents the error conditions it can return; every public method that calls `.expect()` documents the panic conditions. Previously the crate root denied `missing_docs` (every item has a doc comment); now `clippy::missing_errors_doc` and `clippy::missing_panics_doc` also pass clean.
- **Sparse-file behavior documented** on `create_rw` and `open_or_create`. The `set_len(size)` call produces a sparse file on every supported platform; a 1 TB `default_size` does not consume 1 TB of free disk until pages are written. Closes audit F6.

### Documentation

- **README rewritten as a fresh 1.0.0 launch.** Migration-from-0.9.6 content moved out of the README and into `docs/MIGRATION_0.9_TO_1.0.md`. README now focuses on the current product and stability commitment, not on a transition story.
- **`docs/MIGRATION_0.9_TO_1.0.md`** new file. Covers the upgrade path from any 0.9.x version: direct version bump from 0.9.11, compat-shim recovery from 0.9.6 (or earlier), and the optional zero-copy migration to the modern API.
- **`docs/API.md`** updated with the new `AnonymousMmap`, `is_hugepage_backed`, and `MmapReader` types, plus the 0.9.11 `read_bytes` / `reader` / `as_slice_bytes` entries that were not yet documented there. Feature table updated; the `async` description no longer says "Tokio-based" (runtime-agnostic since 0.9.11).
- **`REPS.md`** version refs bumped to 1.0.0.

### Internals

- New bench warning fix: `Arc` import in `benches/mmap_bench.rs` gated behind `#[cfg(feature = "atomic")]` to match its sole usage site.
- `tempfile` remains a dev-dependency; not pulled into the production tree.

### Notes

- MSRV unchanged at Rust 1.75.
- No public API breaks vs 0.9.11; existing 0.9.11 code compiles unchanged.
- Total test count: 158 passing (up from 140 in 0.9.11): 17 new in `v1_0_0_additions.rs`, 1 new in `ipc_cross_process.rs`. 1 ignored (unrelated hugepages-fallback). 0 failed.
- `cargo build / test --all-features / clippy / doc / audit / semver-checks / fmt / public-api` all clean.

<br>

<!-- VERSION: 0.9.11 -->
## [0.9.11] - 2026-05-14

Patch release. Two issues from the field (semver violation flagged
by **bbqsrc** in #6, smol runtime support requested by **ararog**)
plus opportunistic ecosystem polish: `bytes::Bytes` integration,
`io::Read` + `io::Seek` cursor, and `AsRawFd` / `AsHandle` trait
impls. Everything is additive; no API breaks.

### Added

- **`MemoryMappedFile::as_slice_bytes(offset, len) -> Result<&[u8]>`** — migration shim mirroring the 0.9.6 `as_slice` signature. RO and COW mappings return `&[u8]` directly; RW returns `MmapIoError::InvalidMode` matching the 0.9.6 behavior. Callers broken by the 0.9.7 `as_slice` return-type change recover with a one-method-name rename. Prefer `as_slice` for new code.
- **`ChunkIteratorMut::for_each_mut_legacy<F, E>(F) -> Result<Result<(), E>>`** — migration shim mirroring the 0.9.6 nested-Result signature. Internally uses the same single-held-write-guard loop as the flattened `for_each_mut`, so the H2 perf win is preserved.
- **`feature = "bytes"`** — `bytes::Bytes` integration. New `MemoryMappedFile::read_bytes(offset, len) -> Result<bytes::Bytes>` plus `From<MappedSlice<'_>>` / `From<&MappedSlice<'_>>` for `bytes::Bytes`. One allocation + memcpy at the conversion boundary; the resulting `Bytes` is mapping-lifetime-independent and travels freely through hyper / tower / tonic / axum / reqwest. Opt-in via `--features bytes`.
- **`MemoryMappedFile::reader() -> MmapReader<'_>`** — cursor implementing `std::io::Read` + `std::io::Seek`. Plugs the mapping into every parser / decoder that takes a generic `R: Read`: `serde_json::from_reader`, `flate2::read::GzDecoder`, `tar::Archive::new`, `image::ImageReader::new`, etc. `MmapReader::position()` and `set_position()` for direct cursor manipulation.
- **`AsFd` + `AsRawFd`** (Unix) and **`AsHandle` + `AsRawHandle`** (Windows) trait impls on `MemoryMappedFile`. Standard Rust way to hand the underlying file descriptor / handle to FFI code or other crates (`nix`, `rustix`, `polling`) without going through `unmap`.

### Changed

- **`feature = "async"` is now runtime-agnostic.** Was tokio-only through 0.9.10; now uses the `blocking` crate under the hood. Existing tokio users see no API change — the async methods (`update_region_async`, `flush_async`, `flush_range_async`, `manager::async::*`) still return futures with the same signatures and behavior. The change is that those futures now run on any executor (tokio, smol, async-std, embassy on hosted, etc.), not just tokio. Fixes the ararog issue: smol-based callers can use the async surface without dragging tokio into their dep tree. The transitive dep tree under `--features async` shrinks: tokio + tokio's pile of deps out, the much smaller `blocking` crate in.

### Documentation

- **CHANGELOG explicit acknowledgement of the 0.9.7 semver violation.** The breaking signature changes to `as_slice`, the iterator `Item`, and `for_each_mut` shipped in 0.9.7 should have been a 0.10.0 bump per Rust's pre-1.0 semver convention (Cargo's `^0.9.6` resolver treats 0.9.7 as a compatible upgrade). The crate carried this break for four releases (0.9.7 through 0.9.10) without flagging it; the `cargo-semver-checks` workflow added in 0.9.10 would have caught this exact case at PR time. The compat shims in this release (`as_slice_bytes`, `for_each_mut_legacy`) give downstream callers a one-line recovery path. Apologies to bbqsrc and to anyone else whose 0.9.6 code stopped compiling on 0.9.7.
- README gains a **"Migrating from 0.9.6"** mini-section pointing at the compat shims.
- `docs/API.md` documents the new methods, the new `bytes` feature, and the `MmapReader` type.
- `REPS.md` section 4 lists the new public surface.

### Internals

- `tokio` removed from `[dependencies]`; added to `[dev-dependencies]` purely so the existing `#[tokio::test]` test suite continues to drive the runtime-agnostic async surface. Downstream consumers no longer pull tokio via `--features async`.
- New `tests/v0_9_11_additions.rs` covers every new method (13 tests), including a `block_on` built from `std::thread::park` to prove the async surface works without a tokio runtime.

### Notes

- MSRV unchanged at Rust 1.75.
- All 0.9.7-introduced API surface (`MappedSlice`, the new iterator items, the flattened `for_each_mut`) remains the recommended path. The compat shims are explicitly migration aids.
- Total test count: 140 passing (up from 127 in 0.9.10), 1 ignored (unrelated hugepages-fallback), 0 failed.

<br>

<!-- VERSION: 0.9.10 -->
## [0.9.10] - 2026-05-13

### Added

- **Focused example suite** (audit D1). Ten one-purpose examples
  under `examples/`, each runnable via `cargo run --example
  NN_name [--features feat]`. Files: `01_read_a_file`,
  `02_create_and_write`, `03_segment_views`, `04_atomic_counter`
  (`atomic`), `05_log_appender`, `06_chunked_processing`
  (`iterator`), `07_watch_for_changes` (`watch`),
  `08_huge_pages_simulation` (`hugepages`), `09_async_writes`
  (`async`), `10_ipc_shared_state` (`atomic`). Each demonstrates
  one concrete use case in under 100 lines.
- **`cargo-fuzz` scaffold** (audit D7-related). Four fuzz targets
  under `fuzz/fuzz_targets/`: `read_into`, `update_region`,
  `atomic_view`, `bounds_checks`. The fuzz crate is workspace-
  isolated (`fuzz/Cargo.toml` with `[workspace]`) so it does not
  affect `cargo build` from the repo root. Linux/WSL + nightly
  required to run; the maintainer drives one-hour runs per target
  on a Linux box before tagging. See `fuzz/README.md`.
- **`docs/PERFORMANCE.md`** (audit D8) with **measured** numbers
  from the workload-pattern benches added in 0.9.7. Concrete
  speedup tables for the H1 (iterator zero-copy: 13-475x), H4
  (`as_slice` on RW: 15-49x), and H2 (`touch_pages` 1 GiB in 2 ms)
  audit wins. Reference machine noted; reproduction instructions
  inline.
- **CI: `cargo-audit` workflow** (`.github/workflows/audit.yml`).
  Runs on every push, PR, and a daily 04:17 UTC cron. `--deny
  warnings` catches yanked crates at PR time instead of at
  `cargo publish` time. Companion `cargo-deny` job runs as
  `continue-on-error: true` until the maintainer commits a
  `deny.toml` policy.
- **CI: `cargo-semver-checks` workflow**
  (`.github/workflows/semver-checks.yml`). Runs on PRs against
  `main`. Detects accidental breaking changes to the public API
  by walking it against the version on crates.io. Pre-1.0 this
  surfaces information; post-1.0 it gates merges.
- **CI: bench-regression hard gate**
  (`.github/workflows/bench-regression.yml`). Was previously
  upload-artifact only. Now runs the bench against the PR's
  merge-base on the same runner (same CPU, same noise floor) and
  fails the PR if any bench group regresses more than 15%. Uses
  `critcmp` for the comparison.

### Documentation

- **MSRV decision: hold at Rust 1.75 for the foreseeable future.**
  No stable Rust feature in 1.76-1.85 is on the critical path for
  the crate; the C3 atomic wrappers, the `notify`-backed watch
  feature, and the `OnceLock` / `parking_lot` patterns all work
  on 1.75. Holding gives downstream users continuity. Documented
  in `clippy.toml` (already pinned) and `Cargo.toml`
  (`rust-version = "1.75"`).
- **REPS R1-R7 verification.** The REPS-correction items from
  the original audit (`docs/AUDIT.md` section 4) have landed
  across prior milestones. R1 (lock signature), R2
  (`atomic_u32_slice`), R3 (Segment/SegmentMut public-or-hidden:
  PUBLIC), R4 (SAFETY comments complete: 0.9.6), R5 (doctests
  per public method: covered through 0.9.9), R6 (`ChangeKind`
  enum listing matches code: `Modified`/`Metadata`/`Removed`),
  R7 (`MappedSliceMut` public-or-hidden: PUBLIC, re-exported in
  0.9.7).
- **D5 verification.** `# Safety` rustdoc headings appear only
  on `unsafe fn` declarations (`as_ptr`, `as_mut_ptr`); no safe
  function carries one. Conforms to the Rust API guidelines'
  reservation of `# Safety` for unsafe contracts.

### Fixed

- **Lockfile bump: `slab 0.4.10` → `0.4.12`.** `slab 0.4.10`
  (transitive via `tokio` under the `async` feature) was yanked
  from crates.io after we shipped 0.9.9. Lockfile already bumped
  in commit `b5167be` ahead of this release; the fix is folded
  into the 0.9.10 changelog so the warning timeline is clear in
  the public record.

### Notes

- **0.9.10 is the technical lockdown release.** All audit items
  through D8 + R7 are closed. The crate is structurally ready for
  1.0.0; 1.0.0 remains on indefinite hold pending the
  maintainer's cross-repo presentation pass (consistent
  headers/branding/SECURITY.md across the project family).
- No new runtime dependencies. The fuzz scaffold uses
  `libfuzzer-sys` + `arbitrary` but only inside the isolated
  `fuzz/` crate, never reachable from a downstream `cargo add
  mmap-io` build.
- MSRV unchanged at Rust 1.75. Verified via `cargo +1.75 build
  --all-features`.

<br>

<!-- VERSION: 0.9.9 -->
## [0.9.9] - 2026-05-12

### Changed (BREAKING for watch implementors only)

- **Native watch backends.** The polling-based watch implementation
  is gone; the `watch` feature now uses `notify 6` under the hood,
  which dispatches to `inotify` on Linux, FSEvents on macOS, and
  `ReadDirectoryChangesW` on Windows. The public surface is
  unchanged: `MemoryMappedFile::watch(callback) -> Result<WatchHandle>`
  with `ChangeEvent { offset, len, kind }` and
  `ChangeKind { Modified, Metadata, Removed }`. The breaking aspect
  is implementation-side: anyone depending on polling-specific
  timing (e.g. the previous ~100 ms polling interval as a debounce
  floor) sees different timing now. Latency drops from 100 ms+ to
  <10 ms on Linux/Windows and <50 ms on macOS (FSEvents
  coalescing). Note: mmap-side writes (`update_region` + `flush`)
  are not a reliable trigger for native FS watchers on any
  platform; they reach the watcher only at OS-decided writeback
  time. Reliable detection requires `std::fs` API writes from
  another handle / process, which is the real-world use case for
  the watch feature.

### Added

- `notify` 6.x as an optional dependency, gated on the `watch`
  feature with `default-features = false` and only the
  `macos_fsevent` feature enabled to keep the dep tree tight.
- `tests/watch_native.rs` — five new integration tests
  (`watch_modify_detected`, `watch_truncate_detected`,
  `watch_extend_detected`,
  `watch_rapid_sequence_coalesces_or_reports_each`,
  `watch_removed_event_terminates_dispatcher`) that exercise the
  native backends through `std::fs` API writes.
- `src/watch.rs` gains a `WatchHandle::is_active()` method (was
  previously gated behind `#[allow(dead_code)]`); useful for tests
  and diagnostics.

### Fixed

- **Three previously-ignored Windows watch tests now pass live:**
  `watch::tests::test_watch_file_changes`,
  `watch::tests::test_multiple_watchers`,
  `tests/feature_integration.rs::test_all_features_integration`.
  The `#[cfg_attr(windows, ignore = "...")]` markers were the
  symptom of Windows polling-watch unreliability; with
  `ReadDirectoryChangesW` they pass on every platform.

### Documentation

- `README.md`: watch feature description updated to "native
  inotify/FSEvents/RDCW" (not "polling fallback"). Added a note
  about mmap-write detection limitations.
- `docs/API.md`: full rewrite of the watch section. New
  platform-behavior table (Linux <1 ms / macOS <50 ms / Windows
  <10 ms typical latencies), coalescing notes, error contract.
  Version history entry added. Install snippet bumped to 0.9.9.
- `REPS.md`: watch surface annotated `Since 0.9.9: backed by
  notify`.
- Roadmap: **1.0.0 placed on indefinite hold** pending
  cross-repo presentation cleanup (consistent headers / branding /
  SECURITY.md / CONTRIBUTING.md across the project family). The
  previously-planned `1.0.0-rc.1` candidate phase is dropped:
  hyphenated release tags caused tooling issues in prior cycles,
  and the soak / hardening work happens on the last 0.9.x
  in real-world deployment instead. Versioning strategy through
  1.0.0 unblocks: continue with `0.9.x` minor / patch releases as
  needed.

### Notes

- MSRV unchanged at Rust 1.75.
- `notify 6.1.x` advertises MSRV 1.60; verified buildable on 1.75.
- The transitive dep set added by `notify` (with default features
  off and only `macos_fsevent` enabled) is bounded and stable:
  `crossbeam-channel`, `mio` on Linux, `filetime`, and the
  Windows-side `windows_x86_64_msvc` target shim. No surprise
  pulls.

<br>

<!-- VERSION: 0.9.8 -->
## [0.9.8] - 2026-05-12

### Added

- **(E1, E6)** `MemoryMappedFile::open_or_create(path, default_size)`
  and `MemoryMappedFileBuilder::open_or_create()` for the
  open-if-present / create-if-absent pattern in one call.
- **(F9)** `MemoryMappedFile::from_file(file, mode, path)` to wrap a
  pre-opened `std::fs::File` (e.g. one opened with custom
  `OpenOptions` flags like `O_DIRECT` / `O_NOATIME` or inherited
  from a parent process).
- **(F5)** `MemoryMappedFile::unmap(self) -> Result<File, Self>`
  consumes the mapping, drops the underlying mapping + background
  flusher in safe order, and returns the underlying `File`. Returns
  `Err(self)` unchanged if other clones of the mapping are alive.
- **(E7)** `flush_policy()` returns the configured `FlushPolicy`;
  `pending_bytes()` returns the live `EveryBytes` / `EveryWrites`
  accumulator value. Both are `#[inline]` and `O(1)`; useful for
  diagnostics and observability dashboards.
- **(E2)** `unsafe fn as_ptr(&self) -> *const u8` and `unsafe fn
  as_mut_ptr(&self) -> Result<*mut u8>` expose raw base pointers
  to the mapping for FFI / advanced use. Full safety contract in
  the rustdoc.
- **(F2)** `prefetch_range(offset, len)` issues
  `posix_fadvise(POSIX_FADV_WILLNEED)` on the file descriptor on
  Linux (warms the page cache from the file side, complementary to
  `advise(MmapAdvice::WillNeed)` which warms via `madvise` on the
  VM side). No-op fallback on non-Linux. Bounds-checked.
- `tests/ergonomic_api.rs` (17 tests) covers every new method:
  open_or_create both paths, builder open_or_create, from_file
  RO/RW/zero-length, unmap unique/shared, flush_policy /
  pending_bytes, as_ptr / as_mut_ptr roundtrips, prefetch_range
  in-bounds / OOB / zero-length.

### Fixed

- **`flush::TimeBasedFlusher`** thread loop used `interval -
  elapsed` directly. If `thread::sleep` overshot under heavy
  scheduler contention `elapsed` could exceed `interval` and the
  subtraction would panic on Duration underflow. Switched to
  `interval.saturating_sub(elapsed)` so the next slice clamps to
  zero (immediate retry) instead of panicking.

### Performance

- **Bounds-check helpers `#[inline]`-ed.** `ensure_in_bounds` and
  `slice_range` are called from every bounds-checked public method
  (`as_slice`, `as_slice_mut`, `read_into`, `update_region`,
  `flush_range`, `touch_pages_range`, `prefetch_range`, advise,
  lock, segment access). Inlining removes a call/return boundary
  on every read/write. Also merged the two-branch bounds check
  into a single `saturating_add` comparison.
- **`len()` / `is_empty()` / `mode()` / `flush_policy()` /
  `pending_bytes()` marked `#[inline]`**: trivial accessors that
  the optimiser should fold into the call site every time.

### Documentation

- `docs/API.md`: full sections for all eight new methods, TOC
  updated, version snippets bumped to 0.9.8, Version History
  entry added.
- `REPS.md` section 4: new ergonomic methods + builder addition
  listed with `// Since 0.9.8` markers.
- `Cargo.toml` SEO: description leads with the unique selling
  point (zero-copy), names the supported platforms, and lists use
  cases concretely; keywords tightened to the highest-volume
  search terms (`mmap`, `memory-mapped`, `zero-copy`, `filesystem`,
  `io`); categories include `concurrency`.
- `README.md`: opening hook rewritten around the actual
  differentiators (zero-copy on every mode, zero-allocation
  iteration, lock-free atomic views, configurable durability).

### Notes

- No new runtime dependencies. The Linux `posix_fadvise` path uses
  the already-required `libc` crate.
- MSRV unchanged at Rust 1.75.
- **F1** (anonymous shared-memory mapping) remains open. The
  refactor (Inner.file: `Option<File>`, sentinel path handling,
  per-method "anonymous-aware" branches) is sized for a focused
  pass rather than rolled into this ergonomic milestone.

<br>

<!-- VERSION: 0.9.7 -->
## [0.9.7] - 2026-05-12

### Changed (BREAKING)

- **(H1, H4)** `MemoryMappedFile::as_slice(offset, len)` now returns
  `Result<MappedSlice<'_>>` for all three mapping modes (RO, COW,
  **and RW**). Previously RW returned `MmapIoError::InvalidMode`.
  `MappedSlice<'_>` is a wrapper that derefs to `&[u8]` and, on RW
  mappings, holds a read guard for its lifetime so concurrent
  `resize()` blocks until the slice is dropped. Callers that
  previously caught the `InvalidMode` error on RW should remove
  that branch; the call now succeeds and returns a zero-copy view.
  Callers that used `as_slice` on RO/COW and stored the result as
  `&[u8]` should change the binding to `MappedSlice<'_>` or call
  `.as_slice()` / `&*slice` / `slice.as_ref()` at the use site.
- **(H1)** Iterator `Item` types changed. `ChunkIterator::Item` and
  `PageIterator::Item` are now `MappedSlice<'a>` (was
  `Result<Vec<u8>>`). The iterators no longer allocate or copy per
  chunk; they yield direct views into the mapped region. For a
  1 GiB file at 4 KiB chunks this eliminates 262,144 heap
  allocations per scan and roughly 2x of the previous memory
  bandwidth. Callers that genuinely need owned `Vec<u8>` buffers
  should migrate to `chunks_owned()` / `pages_owned()` (added
  below).
- **(audit E4)** `ChunkIteratorMut::for_each_mut` flattened. New
  signature: `fn for_each_mut<F>(self, F) -> Result<()>` where
  `F: FnMut(u64, &mut [u8]) -> Result<()>`. The previous
  triple-nested `Result<Result<(), E>>` is gone. Callers that
  returned `Ok::<(), std::io::Error>(())` should return `Ok(())`
  with `Result<()> = Result<(), MmapIoError>` and map any foreign
  error into `MmapIoError::Io(...)` before returning. Iteration
  now acquires the write guard ONCE for the entire iteration
  instead of per-chunk.

### Added

- `MappedSlice<'a>` public wrapper type: derefs to `[u8]`,
  implements `AsRef<[u8]>`, `Debug`, `PartialEq` (against itself,
  `[u8]`, `&[u8]`, `[u8; N]`, `&[u8; N]`). Re-exported from the
  crate root.
- `MemoryMappedFile::chunks_owned(chunk_size)` returns
  `ChunkIteratorOwned<'_>` yielding `Result<Vec<u8>>`. Migration
  aid for callers that need owned chunks.
- `MemoryMappedFile::pages_owned()` returns `PageIteratorOwned<'_>`.
  Same as `chunks_owned` but page-sized.
- `benches/mmap_bench.rs` workload-pattern benches:
  - `sequential_read` at 1 MiB / 16 MiB / 256 MiB (`as_slice` vs
    `read_into`)
  - `random_read` with hand-rolled xorshift64 PRNG (no new dep) at
    64 B / 256 B / 4 KiB / 64 KiB request sizes
  - `sequential_write` under `Manual` / `EveryBytes(64 KiB)` /
    `EveryMillis(10)` (post-C2)
  - `iterator_throughput` at 4 KiB / 64 KiB chunks plus pages,
    comparing zero-copy `chunks()` to `chunks_owned()` to
    show the H1 win
  - `touch_pages_large` on 1 GiB (post-H2)
  - `atomic_contention` across 1 / 2 / 4 / 8 threads with
    `fetch_add` on a shared `AtomicU64`
- `.github/workflows/bench-regression.yml` runs the full bench
  suite on every push and PR, uploads the criterion JSON as an
  artifact for diffing against the checked-in baseline. The
  10%-regression hard-fail gate is deferred to 0.9.10 per
  ROADMAP; this workflow is the data plumbing.

### Performance

- **(H2)** `touch_pages` / `touch_pages_range` rewritten to acquire
  the underlying lock (RW) or base pointer (RO/COW) ONCE per call
  and walk pages in a tight `ptr::read_volatile` loop wrapped in
  `std::hint::black_box`. Previously each page took a separate
  `read_into(offset, &mut [0u8; 1])` call, which acquired the
  lock, validated bounds, and memcpy'd a byte. Expected speedup
  on a 1 GiB file: ~50-100x. Captured under the
  `bench_touch_pages_large` group.
- **(H1)** Iterator zero-copy: see "Changed" above. The yielded
  `MappedSlice<'a>` borrows from the mapping directly with no
  allocation and no per-chunk memcpy.
- **(audit E4 follow-on)** `chunks_mut().for_each_mut(...)` now
  acquires the write guard once for the entire iteration instead
  of per-chunk. Other writers and readers see the same total
  blocked window they did before; the change only eliminates the
  per-chunk lock-acquire overhead inside the iteration.

### Documentation

- `docs/API.md`: `as_slice` examples updated to reflect the
  unified `MappedSlice<'_>` return; iterator examples updated to
  zero-copy form; new sections call out `chunks_owned` /
  `pages_owned` as the migration path; install snippets bumped to
  0.9.7.
- `REPS.md` section 4 reflects the new return types and adds
  `MappedSlice<'a>` to the public surface.

### Internals

- `tests/feature_integration.rs`, `tests/proptest_bounds.rs`,
  `tests/segment_after_resize.rs`, `tests/basic.rs`,
  `tests/platform_parity.rs` all updated for the new API. The
  obsolete `as_slice_rw_invalid_mode` property test was rewritten
  to verify the new `as_slice` succeeds on RW.

<br>

<!-- VERSION: 0.9.6 -->
## [0.9.6] - 2026-05-12

### Added

- `proptest` 1.5 added to `[dev-dependencies]` (default-features off;
  `std`, `bit-set`, `fork`, `timeout` opted in). Holds MSRV 1.75.
- `tests/proptest_bounds.rs` exercises bounds-checking on `as_slice`,
  `as_slice_mut`, `read_into`, `update_region`, and `flush_range`
  across random `(offset, len)` pairs and explicit boundary picks
  (off-by-one, wrapping-add overflow, zero-length at end, etc.).
- `tests/proptest_atomic.rs` exercises alignment + bounds on
  `atomic_u32`, `atomic_u64`, `atomic_u32_slice`, and
  `atomic_u64_slice`. Verifies the correct `Misaligned` /
  `OutOfBounds` variant fires for every misaligned or out-of-range
  offset and that aligned in-bounds slots round-trip via
  store/load.
- `tests/proptest_flush.rs` exercises `FlushPolicy` state transitions
  including the C1 regression scenario under random mixed
  `update_region` + `flush_range` sequences, plus `EveryWrites` and
  `Manual` policies.
- Each property test runs at least 1,024 cases per property by
  default; set `PROPTEST_CASES=10000` for the deep sweep run before
  releases.

### Fixed

- CI: `tests/atomic_view_resize_safety.rs` (added in 0.9.5) now
  carries the `#![cfg(feature = "atomic")]` crate gate. The matrix
  CI runs `cargo test --no-default-features --features "<combo>"`
  across feature subsets that exclude `atomic`; before the gate the
  test failed to compile under every such combination. The
  `full-build` job (all-features) masked it during the 0.9.5 cycle.

### Changed

- CI: bumped `actions/checkout@v4` to `actions/checkout@v5` across
  `.github/workflows/CI.yml` (4 occurrences). The v4 action runs on
  Node 20, which GitHub deprecated on 2025-09-19 (forced to Node 24
  starting 2026-06-02; removed 2026-09-16). v5 supports Node 24
  natively. No behavior change in the workflow itself.

### Documentation

- `docs/SAFETY.md` added: the authoritative catalog of every
  `unsafe` block in the crate, grouped by category (mapping
  construction, advise, locking, atomic views, flush, platform
  shims, test helpers), with the invariants each block relies on
  and citations to the relevant man page / MSDN page.
- Every `unsafe` block in `src/advise.rs`, `src/lock.rs`, and the
  non-atomic paths of `src/mmap.rs` (open / create / resize / COW /
  hugepages / msync) now has a `// SAFETY:` comment that states the
  invariants the syscall requires, demonstrates how local context
  establishes them, and cites the platform spec. Closes audit
  findings **S2** and **S3**.
- The two `libc::utime` test helpers in `src/watch.rs` (gated on
  `#[cfg(test)]`) now have explicit SAFETY comments citing
  POSIX `utime(2)`.
- `docs/API.md`: corrected MSRV to 1.75; version examples bumped to
  0.9.6; atomic return types updated to reflect the C3 wrapper
  types (`AtomicView<'_, T>` / `AtomicSliceView<'_, T>`); stray
  character removed from the `SegmentMut` section; added 0.9.5 and
  0.9.6 entries to the Version History.
- `REPS.md` section 4 updated to match the actual implementation:
  `TouchHint` variants (`Never`, `Eager`, `Lazy`); `as_slice_mut`
  return type (`MappedSliceMut<'_>`); atomic API returns wrapper
  types and includes `atomic_u32_slice`; locking API matches
  `lock`/`unlock`/`lock_all`/`unlock_all`; `MmapAdvice::advise`
  signature carries `(offset, len, advice)`; `ChangeKind` variants
  align with the polling implementation (`Modified`/`Metadata`/
  `Removed`).

<br>

<!-- VERSION: 0.9.5 -->
## [0.9.5] - 2026-05-12

### Fixed

- **(C1)** `flush_range` no longer zeros the global dirty-byte
  accumulator after a partial-range flush. Previously, calling
  `flush_range` on a sub-region would clear the accumulator entirely,
  silently breaking `FlushPolicy::EveryBytes` for any caller that
  mixed `update_region` with `flush_range`. The accumulator is now
  debited by the actual flushed length (clamped at zero), so the
  policy correctly tracks unflushed pages. Regression test:
  `tests/flush_range_accumulator.rs`.
- **(C2)** `FlushPolicy::EveryMillis` actually triggers automatic
  flushes. The previous implementation created a dangling
  `Weak::new()` and discarded the `TimeBasedFlusher` value, leaving
  the policy as a silent no-op despite the test
  `flush_policy_interval_is_manual_now` documenting it as
  intentional. The flusher is now stored on `Inner` with a real
  `Arc::downgrade` weak reference and a shutdown signal so the
  worker thread exits cleanly on drop. Regression tests:
  `tests/time_based_flush.rs`. The misnamed test in `tests/basic.rs`
  was rewritten to verify the actual fixed behavior.
- **(H5)** `WatchHandle::drop` now signals the polling thread to
  exit via an `AtomicBool` shutdown flag. Previously, dropping the
  handle did nothing and the background thread continued polling
  indefinitely (until the watched file was deleted), causing a
  per-call thread leak.
- **(H6)** `Segment::as_slice` and `SegmentMut::as_slice_mut` /
  `SegmentMut::write` now re-validate bounds on every call instead
  of relying on the construction-time check. Parent mappings can be
  resized between segment construction and use, so the previous
  "validated in constructor" claim was misleading. New helper
  `is_valid()` lets callers check cheaply without paying for an
  access. Regression test: `tests/segment_after_resize.rs`.
- Removed three unused imports (`std::mem` and `std::ptr` in
  `advise.rs`, `std::ptr` in `lock.rs`) that triggered clippy
  warnings.
- Fixed `examples/critical_features_demo.rs` to not use
  `std::io::ErrorKind::IsADirectory` (stable since 1.83) so the
  example compiles on MSRV 1.75.
- Added clippy allow attributes for intentional uses of
  `Permissions::set_readonly(false)` in Windows test paths.

### Changed

- **(C3, BREAKING)** Atomic-view methods (`atomic_u64`, `atomic_u32`,
  `atomic_u64_slice`, `atomic_u32_slice`) now return wrapper types
  `AtomicView<'_, T>` and `AtomicSliceView<'_, T>` instead of bare
  references `&AtomicU64` etc. The wrappers implement `Deref`, so
  call sites that do `view.fetch_add(...)`, `slice.iter()`, etc.,
  keep working. The change fixes a use-after-free unsoundness: the
  old API released the read lock before returning the reference,
  letting a concurrent `resize()` unmap the memory under a live
  view. The wrappers now hold the read guard for the view's
  lifetime, so `resize()` blocks while any view is alive.

  **Migration**: callers must drop the view before calling
  `resize()` on the same mapping from the same thread (otherwise
  that thread self-deadlocks because the view holds the read lock
  and `resize()` needs the write lock). Pattern: take the view in
  a tight scope or call `drop(view)` explicitly before subsequent
  write operations. Regression tests:
  `tests/atomic_view_resize_safety.rs`.
- MSRV dropped from 1.76 to 1.75 (no source changes required).
- Repository ownership transferred from `asotex/mmap-io` to
  `jamesgober/mmap-io`.
- README rewritten to remove Asotex branding and fix outdated API
  example.
- CHANGELOG header rebranded.
- `docs/API.md` header replaced with the standard `jamesgober`
  Triple Hexagon header to match `docs/README.md`. Footer reduced to
  a simple license-only copyright. All Asotex brand links and the
  `Copyright (c) 2025 Asotex Inc.` line removed.

### Performance

- **(H7)** `utils::page_size()` is now cached in a
  `OnceLock<usize>`, eliminating a `sysconf` / `GetSystemInfo`
  syscall on every call. Hot paths affected: `flush_range`
  microflush optimization, `touch_pages`, `touch_pages_range`, and
  the page-iterator.

### Documentation

- Added `clippy.toml` with MSRV pin and breaking-API guard.
- Added `REPS.md` (project specification) covering design
  principles, module structure, public API surface, safety contract,
  MSRV policy, performance contract, stability guarantees,
  dependency policy, testing requirements, and out-of-scope items.

### Known issues

- Two polling-based file-watch tests (`test_watch_file_changes`,
  `test_multiple_watchers`) and one integration test
  (`test_all_features_integration`) remain
  `#[cfg_attr(windows, ignore)]`. Windows mtime granularity makes
  polling-based change detection flaky without native
  `ReadDirectoryChangesW` integration. Tracked for `0.9.9`.

<br>

## [0.9.4] - 2025-08-20

### Added

- Final update and publish under previous ownership.

<br>

<!-- VERSION: 0.9.3 -->
## [0.9.3] - 2025-08-20

### Added

- **Touch Pages Feature**: Added `touch_pages()` and `touch_pages_range()`
  methods to prewarm memory pages, eliminating page faults for
  benchmarking and performance-critical sections.
- **Page Fault Cost Benchmarks**: Added benchmarks to investigate
  allocator/page fault costs at 4K-64K block sizes.
- **Microflush Optimization Benchmarks**: Added benchmarks to measure
  microflush overhead and optimization effectiveness.
- **Time-Based Flushing**: Implemented `FlushPolicy::EveryMillis` with
  background thread for automatic time-based flushing.
- **Enhanced Flush Range Optimization**: Improved `flush_range()` with
  microflush detection and page-aligned batching for sub-page-size ranges.
- **Real Huge Page Retention**: Enhanced huge pages implementation with
  multi-tier approach (optimized mapping + THP + fallback).
- **TouchHint::Eager Option**: Added `TouchHint` enum with `Eager` option
  for pre-touching pages during creation, useful for benchmarking.
- **Fallback Documentation**: Clearly documented that `.huge_pages(true)`
  does not guarantee huge pages and the fallback behavior.

### Enhanced

- **Flush Performance**: Optimized microflush operations by expanding
  small ranges to page boundaries, reducing syscall overhead.
- **Benchmarking Suite**: Added `bench_touch_pages`,
  `bench_page_fault_costs`, and `bench_microflush_overhead` benchmarks.
- **Memory Management**: Enhanced page prewarming for better performance
  predictability.

### Performance

- **Microflush Optimization**: Ranges smaller than page size are now
  page-aligned for better cache locality and reduced syscall overhead.
- **Page Fault Elimination**: `touch_pages` API allows prewarming memory
  to eliminate page faults in critical sections.
- **Time-Based Flushing**: Background thread handles automatic flushing
  at configurable intervals.

### Developer experience

- **Benchmarks**: Detailed benchmarks comparing cold vs warm page
  performance across different block sizes.
- **Production Features**: All new features designed for high-performance,
  energy efficiency, and predictable behavior.

<br>

<!-- VERSION: 0.9.0 -->
## [0.9.0] - 2025-08-06

### Fixed

- Critical issues in `atomic.rs`.
- Critical issues in `mmap.rs`.
- Performance issues in `mmap.rs`.
- Efficiency issues in `iterator.rs`.
- Efficiency issues in `segment.rs`.
- Code quality in `watch.rs`.
- Code quality in `mmap.rs`.

<br>

<!-- VERSION: 0.8.0 -->
## [0.8.0] - 2025-08-06

### Added

- `hugepages` flag to `Cargo.toml` features.
- `Huge Pages` feature.
- Test case for `Huge Pages`.
- `Async-Only Flushing` support.
- `async_flush.rs` file for `Async-Only Flushing` support.
- Test case for `Async-Only Flushing`.
- `Platform Parity` support.
- Test case for `Platform Parity`.
- `Huge Pages`, `Async-Only Flushing`, and `Platform Parity` documentation
  in `API.md`.
- `Huge Pages`, `Async-Only Flushing`, and `Platform Parity` documentation
  in `README.md`.
- Smarter internal guards for `flush()`.

### Changed

- `Optional Features` in `README.md` to include `hugepages` flag.
- `Features` in `API.md` to include `hugepages` flag.

### Fixed

- Performance issues and errors in `watch.rs`.
- Performance issues and errors in `mmap.rs`.

<br>

<!-- VERSION: 0.7.5 -->
## [0.7.5] - 2025-08-06

### Added

- Benchmark added to `Cargo.toml`.
- Benchmark functionality created.
- `FlushPolicy` via `flush.rs`.
- Test case for `FlushPolicy`.

### Changed

- Extended `MmapFile` in `mmap.rs` to store the `flush_policy`.

### Fixed

- Fix build error (Windows) `[cannot find value 'current']` in `mmap.rs`.

<br>

<!-- VERSION: 0.7.3 -->
## [0.7.3] - 2025-08-06

### Changed

- Changed the header for `CHANGELOG.md`.

### Fixed

- Fixed build error in `mmap.rs`.
- Fixed build error in `advise.rs`.
- Fixed deprecated command in `ci.yml`.
- Fixed warning in `mmap.rs`.

<br>

<!-- VERSION: 0.7.2 -->
## [0.7.2] - 2025-08-05

### Added

- README now includes `Optional Features`.
- README now includes `Default Features`.
- README now includes `Example Usage`.
- README now includes `Safety Notes`.
- API Documentation now includes `Safety and Best Practices` section.
- This CHANGELOG.
- README now links to CHANGELOG.
- API Documentation now links to CHANGELOG.

### Changed

- Updated Cargo default features.
- Updated GitHub Actions (CI) to include basic test build with all features.

<br>

<!-- VERSION: 0.7.1 -->
## [0.7.1] - 2025-08-05

### Added

- Copy-On-Write feature.
- Advice feature.
- Iterator feature.
- Atomic feature.
- Locking feature.
- Watch feature.
- Cargo available features.
- API documentation.
- GitHub Actions (CI) test build.

### Changed

- Updated README.

<br>

<!-- VERSION: 0.2.0 -->
## [0.2.0] - 2025-08-05

### Added

- Initial APIs.
- Async support with Tokio.
- Basic README.

<!-- LINK REFERENCE -->
[Unreleased]: https://github.com/jamesgober/mmap-io/compare/v1.4.2...HEAD
[1.4.2]: https://github.com/jamesgober/mmap-io/compare/v1.4.1...v1.4.2
[1.4.1]: https://github.com/jamesgober/mmap-io/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/jamesgober/mmap-io/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/jamesgober/mmap-io/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/jamesgober/mmap-io/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/jamesgober/mmap-io/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/jamesgober/mmap-io/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/jamesgober/mmap-io/compare/v0.9.11...v1.0.0
[0.9.11]: https://github.com/jamesgober/mmap-io/compare/v0.9.10...v0.9.11
[0.9.10]: https://github.com/jamesgober/mmap-io/compare/v0.9.9...v0.9.10
[0.9.9]: https://github.com/jamesgober/mmap-io/compare/v0.9.8...v0.9.9
[0.9.8]: https://github.com/jamesgober/mmap-io/compare/v0.9.7...v0.9.8
[0.9.7]: https://github.com/jamesgober/mmap-io/compare/v0.9.6...v0.9.7
[0.9.6]: https://github.com/jamesgober/mmap-io/compare/v0.9.5...v0.9.6
[0.9.5]: https://github.com/jamesgober/mmap-io/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/jamesgober/mmap-io/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/jamesgober/mmap-io/compare/v0.9.0...v0.9.3
[0.9.0]: https://github.com/jamesgober/mmap-io/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/jamesgober/mmap-io/compare/v0.7.5...v0.8.0
[0.7.5]: https://github.com/jamesgober/mmap-io/compare/v0.7.3...v0.7.5
[0.7.3]: https://github.com/jamesgober/mmap-io/compare/v0.7.2...v0.7.3
[0.7.2]: https://github.com/jamesgober/mmap-io/compare/0.7.1...v0.7.2
[0.7.1]: https://github.com/jamesgober/mmap-io/compare/0.2.0...0.7.1
[0.2.0]: https://github.com/jamesgober/mmap-io/releases/tag/0.2.0
