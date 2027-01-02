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
//! - [`pty`]: runs a command in a pseudo-terminal and reads its screen.
//!
//! Put new helpers in a dedicated submodule (`pub mod <name>;`) instead of directly in this file,
//! so `check:stress` narrows to the test binaries that use them.

// Every test file compiles its own copy of this module, and none uses all of it.
#![allow(dead_code, unused_imports, unused_macros)]

pub mod app_driver;
pub mod e2e;
pub mod fake_steady;
pub mod open_thread;
pub mod probe_app;
pub mod pty;
pub mod terminal_pane;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::ClientEvent;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};

pub use fake_steady::{ENVIRONMENT_ID, FakeSteady};

/// Whether `event` is a response to a connection-scoped `view_activity` or `view_close` request,
/// including `unknown_request` from a fake Steady that has no responder for them.
pub fn is_view_response(event: &ClientEvent) -> bool {
    match event {
        ClientEvent::Response {
            outcome: Outcome::Result(ResponseBody::ViewActivityNoted | ResponseBody::ViewClosed),
            ..
        } => true,
        ClientEvent::Response {
            outcome: Outcome::Error(error),
            ..
        } if error.code == ErrorCode::UnknownRequest
            && (error.message.contains("ViewActivity") || error.message.contains("ViewClose")) =>
        {
            true
        }
        _ => false,
    }
}

/// How long a test waits for something that should happen soon, before it fails.
///
/// It is long because the machine that runs the tests may be busy with other test suites, and a
/// test that passes takes no longer for it. It stays below the fake harness's 30 s waits and
/// nextest's 120 s limit, so that a stuck wait fails with its own message.
pub const PATIENCE: Duration = Duration::from_secs(25);

/// Looks every few milliseconds until `find` returns something, or `None` after
/// [`PATIENCE`].
pub fn wait_for<T>(find: impl FnMut() -> Option<T>) -> Option<T> {
    wait_for_within(PATIENCE, find)
}

/// [`wait_for`], but giving up after `patience`.
pub fn wait_for_within<T>(patience: Duration, mut find: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    loop {
        let found = find();
        if found.is_some() || Instant::now() >= deadline {
            return found;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // Keep paths short so Unix socket paths stay well below sun_path limits. That rules out
    // `temp_dir()`: macOS's `$TMPDIR` is long enough to put a holder's socket past them.
    let dir = Path::new("/tmp").join(format!(
        "sc-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

pub struct Scratch {
    pub root: PathBuf,
}

impl Scratch {
    pub fn new(name: &str) -> Self {
        Self {
            root: scratch_dir(name),
        }
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub fn socket(&self) -> PathBuf {
        self.home().join("steady.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn write_script(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
