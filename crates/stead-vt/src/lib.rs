//! Terminal emulation for Stead's terminal Panes, on top of libghostty-vt (ADR 0016).
//!
//! The PTY holder feeds a Terminal's output to an [`Emulator`], and a View that attaches gets its
//! snapshot and then the bytes that follow (ADR 0007). `stead` feeds those to an emulator of its own
//! and draws the Terminal from that. Only the holder's emulator answers the program's queries.
//!
//! This crate depends on no other workspace crate (ADR 0014), which `cargo xtask check-deps`
//! enforces.
#![deny(missing_docs)]

mod emulator;
mod events;
mod input;
mod modes;
mod palette;
mod screen;
mod scrollback;
mod semantic;

pub use emulator::{Emulator, Error};
pub use events::Event;
pub use input::{KeyEvent, MouseEvent};
pub use libghostty_vt::color::Rgb;
pub use libghostty_vt::effect::ClipboardLocation as ClipboardTarget;
pub use libghostty_vt::key::{Action as KeyAction, Key, KittyKeyFlags, Mods};
pub use libghostty_vt::mouse::{
    Action as MouseAction, Button as MouseButton, Format as MouseFormat,
    TrackingMode as MouseTracking,
};
pub use libghostty_vt::style::Underline;
pub use modes::Modes;
pub use palette::{ColourScheme, Palette};
pub use screen::{
    Attributes, Cell, CellContent, CellWidth, Colour, Cursor, CursorShape, Line, LineMark, Screen,
};
pub use scrollback::Position;
