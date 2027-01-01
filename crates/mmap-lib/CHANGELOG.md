# Changelog

## [Unreleased]

First version. The code was the module `mmap_io::raw` of mmap-io 1.5.0.

- `Mmap`, `MmapMut` and `MmapOptions` map files and anonymous memory.
- `GrowMmap` follows a file that grows, without moving and without touching old slices. Being allowed to read the file is enough; on Windows that needs version 1803 or later.
- `flush` waits for the drive on every system, macOS included. `flush_with` and `FlushLevel` have the faster choices.
- `file::grow` makes a file longer and reserves the disk space for it.
- `exclude_from_fork` and `exclude_from_dumps` keep private memory out of child processes and core dumps.
- `prefer_huge_pages` lets Linux back private memory with huge pages, without reserved ones.
- `mem` has the same calls by address, for code that keeps its own bookkeeping. `file` has `sync` and `start_writeback`.
- `MmapOptions::assume_file_len` takes a file length you already know.
