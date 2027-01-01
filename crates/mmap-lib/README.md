# mmap-lib

A thin layer over the operating system's memory mapping: files and anonymous
memory, with every range checked and every failure an `io::Error`.

It makes the system calls that create, flush and release a mapping, and
nothing else. No locks, no policy, no threads. It depends on `libc` on Unix and
on nothing on Windows.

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

## Coming from memmap2

`Mmap`, `MmapMut` and `MmapOptions` are named and used as in `memmap2`. What
differs:

| | `memmap2` 0.9.12 | `mmap-lib` |
|---|---|---|
| A window that ends past the end of the file | On Unix it is mapped, and touching the missing pages raises `SIGBUS` | `InvalidInput` error |
| `DontNeed` on private memory | `unsafe`, in `UncheckedAdvice` | Refused with an error |
| `map` takes | Files and raw descriptors | `&File` |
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
