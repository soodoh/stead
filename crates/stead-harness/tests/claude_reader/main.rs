//! Seam 2 for the Claude session reader: session files in, events with anchors out.

mod discover;
mod fork;
mod growth;
mod home;
mod read;
mod recorded;
#[path = "../session_checks/mod.rs"]
mod session_checks;
mod shared;
mod subagents;
mod versions;
