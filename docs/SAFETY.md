# mmap-io - Safety Contract

This document describes how `mmap-io` keeps its `unsafe` code sound:
the locking model every accessor follows, each category of `unsafe`
block, and the limits of what the crate can guarantee. The
`// SAFETY:` comment at each block is the source of truth for that
block; this file explains the shape and the shared invariants. It
names functions rather than line numbers, so it does not drift as the
code moves.

Everything in the public API is safe to call except five `unsafe fn`
escape hatches, which carry their own contracts:
`MemoryMappedFile::as_ptr`, `MemoryMappedFile::as_mut_ptr`,
`AnonymousMmap::as_ptr`, `AnonymousMmap::as_mut_ptr`, and
`MemoryMappedFileBuilder::allow_aliasing` (since 1.2.0).

**What the caller of the safe API must guarantee.** A file mapping
hands out `&[u8]` into the file's pages, and Rust requires those bytes
not to change while the borrow lives. The crate enforces that for every
mapping it makes in this process (the lock, and since 1.2.0 the
process-wide registry, category 1). It cannot see other writers, so the
caller must guarantee: **while any borrow of a mapping is alive, no
other writer modifies the mapped bytes or truncates the file**, in this
process (`std::fs` writes, `File::set_len`) or in another one. Breaking
that is undefined behaviour for a changed byte, and `SIGBUS` on Unix for
a truncation. Use OS file locks or a protocol between processes; for
files other processes may write, prefer the copying reads
(`read_into`, `MmapReader`'s `Read`), which keep no borrow into the
mapping after they return. They still touch the mapping, so a truncation
can crash them too; `read_from_file` (since 1.5.0) does not touch it and
returns an error.
The `mmap_io::raw` tier adds `unsafe fn` file-backed constructors
(`RawMmap::map`, `RawMmapMut::map_mut`, `RawMmapOptions::map`,
`map_mut`, `map_copy`) for the reason given in category 8 below.

## Locking model

### Which mappings are locked

- **ReadWrite** mappings live in `MapVariant::Rw(MapLock<RawMmapMut>)`
  (the reader-writer lock in `src/map_lock.rs`). `resize()` replaces the `RawMmapMut`, so
  any access to the mapped bytes must hold a guard on this lock.
- **Writable CopyOnWrite** mappings (opt-in since 1.1:
  `open_cow_writable`, builder `cow_writable(true)`) live in
  `MapVariant::Cow(MapLock<RawMmapMut>)`, a private `map_copy` mapping.
  They are never resized, but they are written, so every access takes
  the same guards as `ReadWrite`.
- **ReadOnly** mappings, and **CopyOnWrite** mappings without the
  writable opt-in (the default, as in 1.0), live in
  `MapVariant::Ro(RawMmap)`: an immutable read-only mapping that is
  never replaced or written. `mode()` still reports `CopyOnWrite` for
  the latter; every write path asks for the lock of `Rw` / `Cow` and
  gets `InvalidMode` for `Ro`. A plain `&[u8]` borrow tied to
  `&MemoryMappedFile` is enough, and `as_slice_bytes` hands one out
  only for `Ro`.

### Who holds which guard

| Read guard (shared) | Write guard (exclusive) |
|---------------------|-------------------------|
| `MappedSlice` from `as_slice` / `Segment::as_slice` (RW / writable COW only) | `update_region` (for the copy) |
| `chunks()` / `pages()` iterators **and every item they yield** | `as_slice_mut` / `SegmentMut::as_slice_mut` (`MappedSliceMut`) |
| `AtomicView` / `AtomicSliceView` | `chunks_mut().for_each_mut` |
| `read_into`, `read_from_file`, `touch_pages*`, `flush`, `flush_range`, `advise`, `lock`/`unlock` (for the duration of the call) | `resize` |

Consequences callers must know:

- Any live read view blocks **every** write method, whatever region
  it covers, and `resize()`. Writes to "disjoint" regions are not
  exempt.
- Calling a write method on a thread that holds a read view of the
  same mapping deadlocks. Drop the view first, or use the non-blocking
  `try_update_region` / `try_as_slice_mut` / `try_as_slice` (1.1),
  which use `try_write` / `try_read_recursive` and return "would
  block" instead of waiting.
- Read paths take the lock with `read_recursive()`, so a thread that
  already holds a view can take another one even while a writer is
  queued (a fair `read()` would deadlock there).

### Range validation happens under the guard

Every accessor acquires its guard first and validates
`offset + len` against the length of the mapping that guard protects
(`guard.len()`), never against a length read earlier. The cached
length (`Inner::cached_len`, an `AtomicU64`) only serves `len()` and
`current_len()`; it is written by `resize()` while it holds the write
lock. A concurrent `resize()` therefore shows up as `OutOfBounds`,
never as an out-of-range access. Zero-length requests are accepted at
any offset and touch nothing (see the crate docs, "Range
validation").

### resize

`resize()` takes the write lock **before** touching the file, so no
view can observe a truncated file:

- **Grow** (all platforms): extend the file, map the new length, swap
  the mapping in (the old one is unmapped as it is dropped). If the
  new mapping fails, the file is set back to its old length.
- **Shrink on Unix**: map the surviving prefix of the still-long file,
  truncate, swap. A mapping failure leaves file and mapping unchanged.
- **Shrink on Windows**: Windows refuses to truncate a file with a
  mapped view (`ERROR_USER_MAPPED_FILE`), so the view is first
  replaced by an empty anonymous placeholder, then the file is
  truncated and the prefix mapped. If truncation fails, the old
  length is remapped. If only the final remap fails, the mapping
  stays empty (`len() == 0`) and every access returns `OutOfBounds`.

## Categories of `unsafe`

### 1. Mapping construction (`src/mmap.rs`)

`raw::RawMmap::map`, `RawMmapMut::map_mut`, and `RawMmapOptions::map`
/ `map_mut` / `map_copy` are `unsafe` because nothing in the OS stops
someone else from modifying or truncating the file under the mapping:
another mapping in this process, a `write` or `set_len` in this
process, or another process. The managed layer discharges the in-process
part as follows.

- **One mapping and its clones.** All access to RW mappings goes
  through the lock described above (writable COW included), and RO
  mappings (default COW included) are never written.
- **Several mappings of one file (since 1.2.0).** Every
  `MemoryMappedFile` takes a claim in a process-wide registry
  (`src/registry.rs`), keyed by the file's identity (device and inode
  on Unix, volume serial number and file id on Windows), so a second
  path to the same file is the same entry. Read claims (`ReadOnly`,
  `CopyOnWrite`) share; a write claim (`ReadWrite`) is exclusive. The
  claim is taken after the file is opened and before it is mapped or
  truncated, and released when the last clone is dropped. It is the
  first field of `Inner`, so it is released while the file is still
  open: once an unlinked file's last descriptor and mapping are gone the
  OS may reuse its inode number for a new file, which a stale entry
  would block. Nothing can borrow the mapping by then. `create_rw`
  (and `create_mmap`) open the file without truncating, claim it, and
  only then truncate, so a mapped file is never truncated. `write_mmap`
  goes through `open_rw` and is refused the same way. `copy_mmap` and
  `copy_mmap_async` (since 1.3.0) open their destination without
  changing it, take a checked write claim on it, and only then let
  `std::fs::copy` overwrite it, so a mapped destination is refused
  instead of being overwritten or truncated. A shrinking
  `resize` checks the registry under the write lock and is refused if
  another claim on the file exists (possible only through
  `allow_aliasing`). The `EveryMillis` worker holds only a `Weak` to the
  mapping state; dropping the last handle joins it, so the claim is
  released by the time `drop` returns. A view leaked with
  `mem::forget` cannot block that join: the worker stops waiting for
  the mapping's lock once no handle is left.
- **`allow_aliasing`.** The builder's `unsafe fn allow_aliasing` skips
  the registry checks for the mapping it builds (the claim is still
  recorded). Its contract is the raw one restated for the managed
  layer: while a borrow of that mapping, or of any other mapping of the
  same file, is alive, nothing modifies those bytes or truncates the
  file.
- **Not covered.** `std::fs` writes and `set_len` on the same file in
  this process, and other processes. These are the caller's to rule
  out (the contract at the top of this file). Cross-process
  coordination is out of scope (REPS.md section 5.1).

Sites: `create_rw`, `open_ro`, `open_rw`, `from_file`,
`MemoryMappedFileBuilder::open_existing` (RO), `map_file_rw`, which
every builder RW path and `resize()` use, and `cow_inner` (`open_cow`,
`open_cow_writable`, `from_file` and the builder with `CopyOnWrite`),
which maps with `RawMmapOptions::map` (read-only, the default) or
`map_copy` (writable opt-in). These helpers never map a length beyond
the file's current length.

Contract: `RawMmapOptions::map` (category 8 below).

### 2. Guarded slices (`MappedSlice`, `src/mmap.rs`)

For RW and writable COW mappings a `MappedSlice` stores the read guard
plus a raw `*const [u8]` computed once at construction, so `Deref` is
a pointer dereference with no range arithmetic. Soundness: the slice
was taken from the guarded mapping, the guard lives exactly as long as
the `MappedSlice`, and the returned borrow is tied to `&self`.

`MappedSlice` has `unsafe impl Send + Sync`. The guard it carries is
`Send` because the crate enables parking_lot's `send_guard` feature;
the constant `_ASSERT_GUARDS_SEND_SYNC` makes the build fail if that
feature is ever dropped. (parking_lot rejects `send_guard` together
with its `deadlock_detection` feature at compile time.)

Iterator items take their own recursive read guard, so a chunk kept
after its iterator is dropped still pins the mapping.

On RW and writable COW mappings the slice also holds a `PlainReg`, its
entry in the mapping's view registry (category 9), so no atomic view
of its bytes can exist while it lives. The slice pointer is computed
with `RawMmapMut::as_ptr` plus an offset (`sub_slice_ptr`) rather than
by indexing `&guard[..]`, so no `&[u8]` over the whole mapping (which
could cover bytes under a live atomic view elsewhere) is ever formed.
A fourth variant, `Snapshot(Box<[u8]>)`, is an owned copy used for
iterator items that overlap a live atomic view.

### 3. Atomic views (`src/atomic.rs`)

`view_parts` casts `guard.as_ptr().add(offset)` to `*const AtomicU32`
or `*const AtomicU64`. It is sound because:

1. Only writable mappings are accepted (`ReadWrite`, writable
   `CopyOnWrite` since 1.1, and `AnonymousMmap`); RO and default
   (read-only) COW mappings return `InvalidMode`, since a safe `store`
   on a read-only page faults.
2. The offset is checked to be a multiple of the type's alignment, and
   the mapping base is page-aligned.
3. `offset + count * size_of::<T>()` is checked against the guarded
   mapping's length.
4. `T` is restricted by a sealed trait to `AtomicU32` / `AtomicU64`,
   which have the layout of `u32` / `u64` and accept every bit
   pattern; `size == align`, so every element of a run is aligned.
5. The range is registered in the mapping's view registry (category
   9), which refuses it if a plain view of any of its bytes, or an
   atomic view of the other element size, is alive, and keeps such
   views from being created until the atomic view is dropped.

The view keeps the read guard for its lifetime. `AtomicView` and
`AtomicSliceView` are `Send + Sync` for `T: Sync`, on the same
`send_guard` basis as `MappedSlice`.

### 4. Kernel range calls (`src/advise.rs`, `src/lock.rs`, `src/mmap.rs`)

`madvise`, `PrefetchVirtualMemory`, `mlock` / `munlock`, and
`VirtualLock` / `VirtualUnlock` take an address range. The address
and length come from a subslice of the mapping that the method holds
read access to, and that access (the guard, for RW) stays alive until
the syscall returns. `posix_fadvise` (`prefetch_range`, Linux) takes a
file descriptor and a file range instead; it touches no memory, and
the range is still bounds-checked. `advise()` widens the start
down to a page boundary because `madvise` rejects unaligned
addresses. None of these calls read or write the bytes through Rust
references. `MADV_DONTNEED` on these file-backed mappings drops page
table entries; the next access re-faults from the page cache or file.

The `hugepages` hint (`advise_huge_pages`) calls `madvise` with
`MADV_HUGEPAGE` over a whole mapping it borrows for the call.

References: [`madvise(2)`](https://man7.org/linux/man-pages/man2/madvise.2.html),
[`mlock(2)`](https://man7.org/linux/man-pages/man2/mlock.2.html),
[`PrefetchVirtualMemory`](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-prefetchvirtualmemory),
[`VirtualLock`](https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-virtuallock).

### 5. Page touching (`touch_range_with_ptr`, `src/mmap.rs`)

`touch_pages` and `touch_pages_range` do one `read_volatile` per page
over a range validated under the held read access. The volatile read
is wrapped in `black_box` so it is not optimized away.

### 6. Platform queries (`src/utils.rs`)

`GetSystemInfo` fills a caller-provided `SYSTEM_INFO` in a
`MaybeUninit` and has no failure mode. `sysconf(_SC_PAGESIZE)` takes
no pointers; a non-positive result falls back to 4096 so callers
never divide by zero.

### 7. Caller-facing `unsafe fn`

`as_ptr` / `as_mut_ptr` return the mapping base without holding a
lock. The caller must not use the pointer past `len()`, across a
`resize()` (which can move the mapping), or in a way that aliases a
live `&` / `&mut` the crate handed out. `MemoryMappedFile::as_mut_ptr`
adds the whole mapping length to `pending_bytes()`, since writes
through the pointer are invisible to the crate.

### 8. Raw mapping layer (`crates/mmap-lib`)

The platform layer is a crate of its own, `mmap-lib` (`Mmap`, `MmapMut`,
`MmapOptions`). `mmap_io::raw` is a re-export of it under the names
`RawMmap`, `RawMmapMut` and `RawMmapOptions`. It is split so that the arithmetic and the syscalls can
be reviewed apart:

- `range.rs`: pure, `unsafe`-free offset and length arithmetic. Runs
  under Miri.
- `unix.rs`: `mmap` / `msync` / `munmap` / `mprotect`, plus `madvise`,
  `mlock` / `munlock`, `fsync` and `sync_file_range` (Linux), via `libc`.
- `windows.rs`: `CreateFileMappingW` / `MapViewOfFile` /
  `FlushViewOfFile` / `UnmapViewOfFile` / `VirtualProtect` /
  `GetSystemInfo`, plus `PrefetchVirtualMemory` and `VirtualLock` /
  `VirtualUnlock`, declared by hand with `extern "system"` (no
  `windows-sys`).
- `stub.rs`: every constructor returns `Unsupported`.
- `lib.rs`: the owning `Mapping` type, `Deref`, `Drop`, `Send`/`Sync`.
- `mem.rs`: `advise`, `lock` and `unlock` by address, `unsafe fn` because
  they cannot check that the range is mapped. `MemoryMappedFile` calls
  them under its own guard, with a range it has validated.
- `file.rs`: `sync`, `start_writeback` and `grow`, safe: they take a `&File` and
  no memory.

- `grow.rs`: `GrowMmap`, below.

**Growing in place.** `GrowMmap` reserves address space for a fixed
capacity and never moves. On Unix the mapping covers the whole capacity
from the start, and the kernel checks each page against the length the file
has when the page is touched. On Windows the view is larger than its
section (`NtMapViewOfSection` with `MEM_RESERVE`), and `NtExtendSection`
makes more of it accessible. The visible length is an atomic that only goes
up. It is stored with `Release` after the system made the bytes accessible
and loaded with `Acquire` before a slice is formed, so a slice never covers
bytes past the end of the file, and growing changes nothing a slice can see.
The constructors are `unsafe fn`: nobody may shorten the file.

`MmapOptions::assume_file_len` skips asking the system for the length of
the file. It is `unsafe`: a length larger than the file would let a window
past its end through the check, and touching that faults.

**Why the file-backed constructors are `unsafe fn`.** A mapping hands
out `&[u8]` (and `&mut [u8]` for `RawMmapMut`), and Rust assumes the
bytes behind a shared reference do not change while it is alive. The
OS cannot enforce that for a file: another process, another mapping
in this process, or a plain `write` can change the bytes, and a
truncation makes later accesses fault (`SIGBUS` on Unix,
`EXCEPTION_IN_PAGE_ERROR` on Windows). Only the caller can rule this
out, so the contract is pushed to the caller exactly as `memmap2`
does. `map_anon` is safe: anonymous memory has no outside writer.

**Invariants of `Mapping`** (established at construction, relied on by
`Deref`, `flush` and `Drop`):

1. `len == 0` if and only if no OS mapping exists. Zero-length windows
   never call `mmap` (POSIX: a zero length fails with `EINVAL`) or
   `CreateFileMappingW` (fails on empty files). The pointer is then a
   non-null, granularity-aligned address used only for zero-length
   slices and never unmapped.
2. Otherwise the OS mapping starts at `ptr - delta` and is `os_len`
   bytes long, with `delta` below the OS offset granularity (page size
   on Unix, allocation granularity on Windows) and
   `delta + len <= os_len <= isize::MAX`. `delta` and `delta + len` are
   computed by `range::layout` with checked arithmetic; `os_len` is
   larger only for `huge()` anonymous mappings, rounded up (checked) to
   the huge page size because `munmap` of a `MAP_HUGETLB` mapping needs
   a huge-page multiple. `Drop` unmaps `os_len` bytes.
3. The window `[offset, offset + len)` lies inside the file at mapping
   time (`range::resolve_len`): mapping past end of file is rejected
   up front instead of producing a mapping that faults on access.
4. The mapping is owned exclusively by one value, so `Drop` unmaps it
   exactly once and never panics (errors from `munmap` /
   `UnmapViewOfFile` are ignored, as there is no caller to report to).

**Protection changes.** `make_read_only` and `make_mut` call
`mprotect` / `VirtualProtect` on the whole OS mapping. Both take the
mapping by value, so no `&[u8]` or `&mut [u8]` into it can be alive
when the protection changes (a `&mut [u8]` to pages that just became
read-only would fault on write; a `&[u8]` to pages that just became
writable through another handle would break its immutability). The
mapping records its kind at creation (shared read, shared write,
copy-on-write, anonymous), so `make_mut` restores exactly the original
access; on Windows a view of a `PAGE_READONLY` section is never made
writable (the call fails before any OS call). On Unix, making a
read-only shared file mapping writable switches its backing so `flush`
calls `msync`. A failed call drops (unmaps) the mapping.

**Advice and locking.** `advise_range` and `lock` validate the range
with the same `range::flush_span` as `flush_range`, so the address is
page aligned and inside the mapping before `madvise` / `mlock` /
`PrefetchVirtualMemory` / `VirtualLock` sees it. None of these calls
reads or writes the bytes, except `MADV_DONTNEED` on private memory,
which replaces private pages with file contents (copy-on-write) or
zeros (anonymous) and would change bytes behind live `&[u8]` borrows.
The raw tier therefore refuses `DontNeed` on private mappings with
`InvalidInput`. On shared file mappings it only drops page table
entries.

**Forks and dumps.** `exclude_from_fork` and `exclude_from_dumps` pass the
whole OS mapping to `madvise` (`minherit` on macOS and FreeBSD). Neither
changes the memory for this process. In a child process, memory excluded from
the fork is not mapped, and touching it is a crash; `fork` itself is `unsafe`.

**Bounds before pointers.** `flush_range` passes the caller's
`(offset, len)` through `range::flush_span`, which rejects
`offset > len`, `len > window - offset` and any overflow, and aligns
the start down to a page, before `ptr.add` or any syscall. This is the
bug class of RUSTSEC-2026-0186 in `memmap2` (unchecked offset and
length in `flush_range` / `advise_range`).

**Windows handle lifetime.** The section handle from
`CreateFileMappingW` is closed right after `MapViewOfFile`; MSDN
documents that a view holds its own reference to the section. Shared
writable views keep a duplicate of the file handle
(`File::try_clone`, i.e. `DuplicateHandle` with
`DUPLICATE_SAME_ACCESS`) so that a durable `flush` can call
`FlushFileBuffers` after the caller's `File` is gone; the duplicate is
closed when the mapping drops. Last-error values are captured before
`CloseHandle` can overwrite them.

**`Send` / `Sync`.** `Mapping` owns its OS mapping the way `Box<[u8]>`
owns an allocation; a mapping is valid from every thread and can be
released from any thread. Shared access only yields `&[u8]` and
validated flush syscalls, and `&mut [u8]` requires `&mut RawMmapMut`.

References:

- POSIX `mmap`: https://pubs.opengroup.org/onlinepubs/9799919799/functions/mmap.html
- POSIX `msync`: https://pubs.opengroup.org/onlinepubs/9799919799/functions/msync.html
- `CreateFileMappingW`: https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-createfilemappingw
- `MapViewOfFile`: https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile
- `FlushViewOfFile`: https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-flushviewoffile

## Flushing

The managed layer has no `unsafe` on the flush path. `flush()` and
`flush_range()` call the raw layer, which issues `msync(MS_SYNC)` on
Unix and `FlushViewOfFile` + `FlushFileBuffers` on Windows over a range
validated by `range::flush_span`, while holding a read guard so the
mapping cannot be replaced during the call. On macOS and the
BSDs the guard is released after `msync`, and `mmap_lib::file::sync` on the
mapping's own file follows: on macOS `msync` leaves the data in the cache
of the drive and returns success when the volume is full.

`schedule_flush()` / `schedule_flush_range()` (1.1) hold the same read
guard and validate the range the same way. On Linux they call
`sync_file_range(SYNC_FILE_RANGE_WRITE)` on the backing file
descriptor (`mmap_lib::file::start_writeback`): the call takes an fd and two
integers, touches no memory, and only queues already-dirty page-cache
pages for write-out. Elsewhere they use the raw layer's
`flush_async_range` (`msync(MS_ASYNC)` / `FlushViewOfFile`). Neither
is durable.

### 9. View registry (`src/views.rs`)

An atomic view and a plain view (`MappedSlice`, iterator item) both
hold read guards, so the lock alone would let them cover the same
bytes. An atomic store would then race with the slice's non-atomic
reads, and a `&[u8]` asserts that its bytes do not change at all while
it lives: undefined behavior. Two atomic views of different element
sizes over the same bytes are mixed-size atomic accesses, also
undefined. Before 1.1 this was only documented; since 1.1 each
writable mapping (RW, writable COW, `AnonymousMmap`) carries a
`ViewRegistry` that records the byte range of every live plain and
atomic view and refuses:

- a plain view overlapping a live atomic view (`as_slice`,
  `Segment::as_slice`, `try_as_slice` return `InvalidMode`; iterator
  items become owned snapshots instead);
- an atomic view overlapping a live plain view, or a live atomic view
  of the other element size (`InvalidMode`).

Disjoint ranges never conflict. Copying reads (`read_into`,
`read_bytes`, `MmapReader`, snapshots) publish their range for the
length of the copy, and a new atomic view of those bytes waits for the
copy to end. If atomic views are already live, the copy instead holds
the registry's atomic-set read lock, so no atomic view can appear under
it, and reads bytes under an existing atomic view with atomic loads of
that view's element size (`copy_out`). `touch_pages` does the same per
page.

Registration protocol: a plain view or copy publishes its range in one
atomic word, then loads an `atomic_live` counter; only when it is
non-zero does it read-lock the atomic set and check for overlap. The
word is the slot that the view's own read guard already occupies in the
mapping's lock (`src/map_lock.rs`), or, if the guard has no slot or the
range does not fit in the word, a slot of the registry
(`src/view_slots.rs`) or an overflow shard behind a mutex. An atomic
view write-locks the atomic set, increments the counter, then scans all
of those places. Each side writes before it reads, and the two are
ordered so that at least one sees the other. At most one of a
conflicting pair succeeds (rarely both fail, which is a spurious
`InvalidMode`, never an overlap). The module docs carry the full
argument; loom models check both sides, including models that must fail
when a step is left out, and tests race them on real mappings.

Without the `atomic` feature no atomic view can exist and the registry
compiles to nothing, so plain views cost exactly what they did in 1.0.
With it, a RW / writable COW plain view normally needs no locked
instruction beyond the one its read guard takes anyway.

What it does not cover: raw pointers (`as_ptr` / `as_mut_ptr`), and
other mappings of the same file in another process, or in this process
through `allow_aliasing`. Those are separate mappings with separate
view registries, the same class as cross-process modification. Since
1.2.0 the safe constructors refuse a second in-process mapping that
could conflict (category 1).

## What the crate cannot guarantee

- **Other processes.** If another process writes to or truncates the
  file, readers here can see torn data or receive `SIGBUS`. Callers
  that share a file across processes must coordinate (REPS.md 5.1).
- **`std::fs` in this process.** A `write` or `set_len` on the mapped
  file through a plain `File` changes or truncates the bytes behind
  live borrows, exactly like another process. The registry only knows
  about mappings.
- **Atomic and plain access through mappings opened with
  `allow_aliasing`.** Within one mapping (and its clones) the view
  registry (category 9) keeps atomic and plain views of the same bytes
  apart. Two mappings of the same file (possible in one process only
  through `allow_aliasing`), or a raw pointer, are not covered: an
  atomic store through one and a plain read through the other is a data
  race, like cross-process access.
- **Sparse files on a full disk.** A write through a mapping into a
  page that has no disk block yet raises `SIGBUS` (Unix) when the file
  system is full, because a page fault cannot return an error. On macOS
  (APFS) the write succeeds and the data is lost at write-back, which
  `flush()` reports as an error since 1.4.0. Since
  1.2.0 `create_rw`, the builder's create paths and a growing `resize`
  reserve the blocks up front (`fallocate` on Linux and Android,
  `F_PREALLOCATE` on macOS, where it only covers the file's own pages
  since 1.4.0; NTFS allocates on extend), so a full
  disk fails those calls instead. Still exposed: files built with
  `sparse(true)`, file systems without `fallocate` support, other Unix
  platforms, sparse files that already existed before they were
  opened, and holes punched by other programs.
- **Raw pointers** from `as_ptr` / `as_mut_ptr` follow the caller's
  contract above; the crate cannot check it.
- **`fork` (Unix).** The child inherits every mapping, and shared
  mappings stay shared: from then on parent and child are two processes
  writing the same pages, the first item in this list. The child also
  inherits the registry's table, which stays consistent with the child's
  mappings, but the table sits behind a `std::sync::Mutex`. If another
  thread held it at the moment of `fork`, the child's copy stays locked
  and the child's next open or last drop of a mapping blocks forever.
  An `EveryMillis` worker thread does not exist in the child either, so
  dropping such a mapping there tries to stop a thread that is not
  running. This is POSIX's rule for `fork` in a multi-threaded process
  (until `exec`, the child may only call async-signal-safe functions),
  not something a library can repair. Fork before creating mappings, or
  have the child `exec` (as `std::process::Command` does) without
  touching them.

## Audit history

- **S1** (`windows_page_size` lacked a SAFETY comment): closed in 0.9.5.
- **S2** (shallow SAFETY comments): closed in 0.9.6; every block cites
  the syscall contract it relies on.
- **S3** (guard released before using the pointer in `advise.rs`,
  `lock.rs`): 0.9.6 only documented it. Since 1.1 the guard is kept
  alive across the syscall, and ranges are validated under it.
- **S4** (COW write semantics): COW mappings are read-only at the
  API by default, as in 1.0, and are mapped read-only (`Ro`), so
  `as_slice_bytes` may lend them out unguarded and nothing can write
  them. Since 1.1 a COW mapping can opt in to writes
  (`open_cow_writable`, builder `cow_writable(true)`); it is then
  mapped writable and private (`map_copy`) and locked like
  `ReadWrite`, so the write methods and atomic views are sound on it;
  `as_slice_bytes` (an unguarded `&[u8]`) is refused on it, and
  `advise(DontNeed)`, which discards private pages, takes the write
  lock.
- **Atomic vs plain views** (documented as a caller obligation
  through 1.0): enforced at run time by the view registry since 1.1.
- **1.1 review**: iterator items outliving their guard
  (use-after-free on `resize`), atomic views on read-only pages,
  validation against a length read before the lock, truncation before
  locking in `resize`, and `Send` impls that relied on parking_lot
  internals. All fixed; `tests/soundness_regressions.rs` pins each.
- **2026-11 review (1.2.0)**: the safe constructors and the free
  functions let one process change or truncate the bytes behind a live
  `&[u8]` through a second mapping of the same file (`write_mmap`,
  `create_mmap`, a second `open_rw` and `resize`), which the SAFETY
  comments claimed could not happen in-process. Fixed for every mapping
  the crate makes, with the process-wide registry (category 1); the
  remaining caller contract is stated at the top of this file. Writes
  into sparse pages on a full disk raised `SIGBUS`; space is now
  reserved on create and grow. `tests/review_2026_11.rs` pins each.
  Making the safe constructors themselves `unsafe`, or returning a
  guard that prevents aliasing by construction, needs a breaking change
  and is planned for 2.0.

## Verification

- Property tests: `tests/proptest_bounds.rs`, `tests/proptest_atomic.rs`,
  `tests/proptest_flush.rs` (`PROPTEST_CASES=10000` for a deep run).
- Fuzz targets under `fuzz/`: `atomic_view`, `bounds_checks`,
  `read_into`, `update_region`, `raw_map`.
- Regression tests for the soundness fixes:
  `tests/soundness_regressions.rs`.
- Raw layer: `mapping.rs`, `concurrency.rs`, `leak.rs`,
  `ranges_proptest.rs` and `system_calls.rs` in `crates/mmap-lib/tests`.
- Miri runs the pure offset and length arithmetic in
  `crates/mmap-lib/src/range.rs`; it cannot execute the `mmap` family of syscalls,
  so the FFI tests are skipped under Miri.
