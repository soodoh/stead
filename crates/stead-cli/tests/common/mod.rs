//! Shared test support for `stead-cli`, one module per seam:
//!
//! - [`fake_steady`]: a scripted fake Steady, in this process, that a test seeds, extends
//!   while clients watch, and asks what they requested;
//! - [`app_driver`]: drives a TUI app without a terminal and snapshots its screen at every
//!   supported size;
//! - [`e2e`]: runs the real `stead` and `steady` on an isolated `STEAD_HOME`, with
//!   `stead-fake-harness` on `PATH` as `claude`;
//! - [`open_thread`]: a Thread that is open in the TUI, and the entries of its log;
//! - [`terminal_pane`]: a Thread whose conversation shows a Terminal in its Pane;
//! - [`pty`]: runs a command in a pseudo-terminal and reads its screen;
//! - [`probe_app`]: the smallest app that shows everything the driver feeds it;
//! - [`scratch`], [`view`] and [`wait`]: what the others share.
//!
//! This file only declares and re-exports submodules, which `check:lint` enforces. Put a new
//! helper in one of them, or in a new one (`pub mod <name>;`), and call it by its module path, so
//! `check:stress` narrows to the test binaries that use it: a new `pub use` line here runs all of
//! them.

// Every test file compiles its own copy of this module, and none uses all of it.
#![allow(dead_code, unused_imports, unused_macros)]

pub mod app_driver;
pub mod e2e;
pub mod fake_steady;
pub mod open_thread;
pub mod probe_app;
pub mod pty;
pub mod scratch;
pub mod terminal_pane;
pub mod view;
pub mod wait;

pub use fake_steady::{ENVIRONMENT_ID, FakeSteady};
pub use scratch::{Scratch, scratch_dir, write_script};
pub use view::is_view_response;
pub use wait::{PATIENCE, wait_for, wait_for_within};
