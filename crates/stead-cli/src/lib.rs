//! `stead`, the terminal client for Steady. It talks to Steady only over the protocol
//! (ADR 0014).
//!
//! - [`activity`]: outer terminal focus tracking and debounced `view_activity` reporting;
//! - [`app`]: the TUI as a state machine: the shell, its Views and the composer;
//! - [`build`]: this binary's build identity (`version` + `git_sha`);
//! - [`cli`]: the clap command tree, global flags, the `thread`, `terminal`, `project`, `needs`,
//!   `config`, `secret`, `doctor`, `service`, `stop` and `steady` commands, output formats and the
//!   frozen exit-code contract;
//! - [`click_routing`]: pure routing of notification clicks to Views;
//! - [`clipboard`]: reads the system clipboard, for what is pasted and attached from it;
//! - [`composer`]: the text editor that messages are written in, with vim's or emacs's keys;
//! - [`copy_mode`]: moving through lines of text, searching them and copying from them;
//! - [`quick_select`]: labelling what is on the screen, to copy or paste it with a key or two;
//! - [`keymap`]: which key does what: contexts, presets, remaps and the help listing;
//! - [`config`]: `config.toml`, loaded, watched and edited, and the client state file;
//! - [`geometry`]: where the Panes of a Tab go;
//! - [`editor`]: reusable local `$EDITOR` compare-and-swap edit flow;
//! - [`render`]: draws the TUI;
//! - [`tab_title`]: what a Tab is called, from `[tabs]`;
//! - [`tui`]: runs the TUI in a terminal;
//! - [`opener`]: opens web addresses and local files, detects SSH, and inspects local image files;
//! - [`terminal_io`]: sets the terminal up for the TUI and puts it back;
//! - [`outer_palette`]: asks that terminal for its colours, which Steady answers programs with;
//! - [`terminal_input`]: what a Terminal's program gets for the user's keys, pastes and mouse;
//! - [`connect`]: local Environment socket resolution, auto-start and restart of Steady,
//!   build-mismatch diagnostics, and per-Environment client state event streams.
#![deny(missing_docs)]

pub mod activity;
pub mod app;
pub mod build;
pub mod cli;
pub mod click_routing;
pub mod clipboard;
pub mod composer;
pub mod config;
pub mod connect;
pub mod copy_mode;
pub mod editor;
pub mod geometry;
pub mod keymap;
pub mod opener;
pub mod outer_palette;
pub mod quick_select;
pub mod render;
pub mod tab_title;
pub mod terminal_input;
pub mod terminal_io;
mod text;
pub mod tui;

use std::ffi::OsString;
use std::io;

pub use cli::{AutoStartPolicy, Cli, ExitStatus};

/// Runs the `stead` binary entrypoint with the given command-line arguments.
pub fn run<I, T>(args: I) -> ExitStatus
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    cli::run(args, &mut stdout, &mut stderr)
}
