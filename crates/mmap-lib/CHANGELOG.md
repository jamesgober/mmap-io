# Changelog

## [Unreleased]

First version. The code was the module `mmap_io::raw` of mmap-io 1.5.0.

- `Mmap`, `MmapMut` and `MmapOptions` map files and anonymous memory.
- `mem` has the same calls by address, for code that keeps its own bookkeeping. `file` has `fsync` and `start_writeback`.
- `MmapOptions::assume_file_len` takes a file length you already know.
