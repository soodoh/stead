//! Terminal emulation for Stead's terminal Panes, on top of libghostty-vt (ADR 0016).
//!
//! The PTY holder feeds a Terminal's output to an [`Emulator`], and a View that attaches gets its
//! snapshot and then the bytes that follow (ADR 0007).
//!
//! This crate depends on no other workspace crate (ADR 0014), which `cargo xtask check-deps`
//! enforces.
#![deny(missing_docs)]

mod emulator;

pub use emulator::{Emulator, Error};
