# mmap-lib

A thin layer over the operating system's memory mapping: files and anonymous
memory, with every range checked and every failure an `io::Error`.

It makes the system calls that create, flush and release a mapping, and
nothing else. No lock to read, no policy, no threads. It depends on `libc` on
Unix and on nothing on Windows.

This crate is for library authors. To read, share or change files in an
application, use [`mmap-io`](https://crates.io/crates/mmap-io), which is built
on it and needs no `unsafe`.

```rust
use mmap_lib::{Mmap, MmapMut};

# fn main() -> std::io::Result<()> {
let file = tempfile::tempfile()?;
file.set_len(4096)?;

// SAFETY: nothing else changes or shortens this file while it is mapped.
let mut map = unsafe { MmapMut::map_mut(&file)? };
map[..5].copy_from_slice(b"hello");
map.flush()?;
drop(map);

let map = unsafe { Mmap::map(&file)? };
assert_eq!(&map[..5], b"hello");
# Ok(()) }
```

## Why mapping a file is `unsafe`

A mapping hands out `&[u8]`, and Rust assumes those bytes do not change while
they are borrowed. The system cannot promise that for a file: another program
can write to it, or shorten it, and touching a page past the new end kills the
process. Only you can rule that out, so you have to say so. Anonymous memory
belongs to your process alone, and `MmapMut::map_anon` is safe.

## Files that grow

A plain mapping shows the file as long as it was when it was mapped.
`GrowMmap` follows the file: it sets address space aside, and `refresh` makes
appended bytes visible in place. Nothing moves, old slices stay valid, and
other threads keep reading.

```rust
use mmap_lib::GrowMmap;
use std::io::Write;

# fn main() -> std::io::Result<()> {
let mut log = tempfile::tempfile()?;
// SAFETY: this file is only ever appended to.
let map = unsafe { GrowMmap::map(&log, 1 << 30)? };

log.write_all(b"entry 1")?;
map.refresh()?;
assert_eq!(&map[..], b"entry 1");
# Ok(()) }
```

A file that is open only for reading can be followed as well. On Windows that
needs version 1803 or later.

Making 64 KiB visible that were just appended to a 256 MiB file takes 4.2 us on
Windows (file open for writing) and 1.5 us on Linux, whatever the size of the file. Unmapping and
mapping it again with `memmap2` takes about 2,090 and 336 us. (Ryzen 9 9950X3D,
Windows 11 on NTFS and WSL2 on ext4, all pages of the file in use, medians of
five rounds of 300 appends, 2027-01-01.)

To make a file longer yourself, use `file::grow` and not `set_len`. It also
reserves the disk space, so a full disk is an error there. Without that, a
write through the mapping hits the full disk later, and on Linux that kills the
process.

## When is it on the disk?

`flush` returns when the drive says the data is safe, on every system. If that
is more than you need, `flush_with` takes a level:

- `Durable`: what `flush` does. Survives a power cut.
- `Written`: handed to the drive, maybe still in its cache. Faster on macOS and
  Windows, and the same as `Durable` on Linux.
- `Start`: write soon, do not wait.

## Memory for buffers

`MmapMut::map_anon` gives zeroed memory that starts at a page boundary, as
direct I/O needs it. On Linux, `prefer_huge_pages` lets large buffers use 2 MiB
pages without any setup. Three calls protect the memory further:

- `exclude_from_fork`: a child process does not get it. A device that writes
  into a buffer during a `fork` could otherwise write into the wrong process.
- `exclude_from_dumps`: it is not in the core dump after a crash. Linux,
  Android and FreeBSD only; elsewhere it is an error, so you know.
- `lock`: it is not written to the swap file.

## Coming from memmap2

`Mmap`, `MmapMut` and `MmapOptions` are named and used as in `memmap2`. What
differs:

| | `memmap2` 0.9.12 | `mmap-lib` |
|---|---|---|
| A window that ends past the end of the file | On Unix it is mapped, and touching the missing pages raises `SIGBUS` | `InvalidInput` error |
| `DontNeed` on private memory | `unsafe`, in `UncheckedAdvice` | Refused with an error |
| `map` takes | Files and raw descriptors | `&File` |
| Following a growing file | Map it again, or `mremap` on Linux | `GrowMmap`, on all systems |
| `flush` on macOS | Data may stay in the cache of the drive | Waits for the drive |
| `huge` | Takes a page size | Takes the system's default huge page size |
| Executable mappings, `mremap`, `map_raw` | Yes | No |
| Dependencies on Windows | None | None |

The check costs one question to the system per mapping when you give a length
yourself. If you already know how long the file is, `assume_file_len` saves it.

## Platforms

Linux, Android, macOS, iOS, FreeBSD and the other BSDs, and Windows. On any
other target the crate compiles and every constructor returns `Unsupported`.
Tests run on Linux (x86-64, ARM64), Windows (64 and 32 bit) and macOS (ARM64).

Needs Rust 1.75.

## License

MIT or Apache-2.0, at your choice.
