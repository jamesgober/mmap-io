//! Bare memory mappings, without locks, flush policy or a path: the types of
//! the [`mmap-lib`](https://docs.rs/mmap-lib) crate, which this crate is built
//! on, under the names they have had here since 1.1.
//!
//! Use [`MemoryMappedFile`](crate::MemoryMappedFile) unless you need exactly
//! this. A crate that needs only bare mappings can depend on `mmap-lib` alone.
//!
//! | here | in `mmap-lib` |
//! |---|---|
//! | [`RawMmap`] | `Mmap` |
//! | [`RawMmapMut`] | `MmapMut` |
//! | [`RawMmapOptions`] | `MmapOptions` |
//! | [`offset_granularity`] | `mem::offset_granularity` |
//!
//! # Example
//!
//! ```
//! use mmap_io::raw::RawMmapMut;
//!
//! let mut memory = RawMmapMut::map_anon(4096)?;
//! memory[0] = 1;
//! # Ok::<(), std::io::Error>(())
//! ```

pub use mmap_lib::mem::offset_granularity;
pub use mmap_lib::{Mmap as RawMmap, MmapMut as RawMmapMut, MmapOptions as RawMmapOptions};
