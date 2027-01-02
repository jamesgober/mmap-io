//! The 2.0 API, part by part. It replaces the modules of 1.x next to it,
//! which go away when the last part is done.

mod error;
mod lock;
mod map;
mod tuning;
mod typed;

pub use error::{Error, ErrorKind};
pub use lock::LockGuard;
pub use map::{open, Mmap};
pub use tuning::{Advice, Tuning};
pub use typed::{Owned, Plain};
