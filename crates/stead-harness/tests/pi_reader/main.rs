//! Seam 2 for pi: the pinned sessions in `fixtures/pi/<version>/reader/`, and sessions the
//! tests write, go in, and Harness events and discovered Harness sessions come out.

mod discover;
mod growth;
mod home;
mod read;
mod rewind;
mod running;
#[path = "../session_checks/mod.rs"]
mod session_checks;
mod untouched;
