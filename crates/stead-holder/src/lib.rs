//! The holder process that keeps one Terminal or harness process alive across Steady restarts (ADR 0007).
//!
//! - [`spool`] is the durable, append-only record of what the holder's child did, in a
//!   format frozen from M1.
//! - [`protocol`] is holder protocol v0: the messages Steady and link shims exchange with a
//!   holder over its socket, and their framing. It is versioned apart from the spool.
//!
//! This crate depends on no other workspace crate, and in particular not on `stead-harness`:
//! the holder client takes its own spawn spec (spec #95). `cargo xtask check-deps` enforces
//! the edges ADR 0014 sets out.
#![deny(missing_docs)]

pub mod protocol;
pub mod spool;
