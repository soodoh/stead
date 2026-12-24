//! Seam 2 for agy: the pinned home in `fixtures/agy/<version>/` goes in, and Harness events
//! and discovered Harness sessions come out.

mod discover;
mod growth;
mod home;
mod read;
#[path = "../session_checks/mod.rs"]
mod session_checks;
mod untouched;
mod variants;
