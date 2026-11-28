//! Pure-Rust Windows Core Audio. Empty on non-Windows targets.
#![cfg(windows)]

mod com;
mod error;

pub use error::{Error, Result};
