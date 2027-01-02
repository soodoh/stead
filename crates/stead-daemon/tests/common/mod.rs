//! A real Steady in this process, on a scratch `STEAD_HOME`, driven through `stead-client`.
//!
//! This file only declares and re-exports submodules, which `check:lint` enforces. Put a new
//! helper in one of them, or in a new one (`pub mod <name>;`), and call it by its module path, so
//! `check:stress` narrows to the test binaries that use it: a new `pub use` line here runs all of
//! them.
#![allow(
    dead_code,
    unused_imports,
    reason = "each test binary uses only some of these helpers"
)]

pub mod ambient;
pub mod claude;
pub mod diagnostics;
pub mod home;
pub mod index;
pub mod pi;
pub mod process;
pub mod say;
pub mod script;
pub mod wait;

pub use ambient::in_ambient_harness_env;
pub use home::{Home, NO_AUTO_TITLES, build, end_holder};
pub use say::{Say, create_thread, said, say, take_one, thread_id};
pub use script::{sh_log_launch, write_script};
pub use wait::{PATIENCE, kind_of, next_event, outcome, wait_for, wait_for_or};
