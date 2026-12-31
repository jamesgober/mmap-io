#![doc = include_str!("../README.md")]
#![deny(missing_docs, unsafe_op_in_unsafe_fn)]
#![cfg(any(unix, windows))]

mod crc;
mod error;
mod file;
mod held;
mod journal;
mod os;
#[cfg(test)]
mod sim;

pub use error::{Error, Result};
pub use file::{create, open, CommitFile, Options, Transaction, View};
