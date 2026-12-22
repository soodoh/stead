//! An end-to-end harness: the real `stead` and `steady` on an isolated `STEAD_HOME`, with
//! `stead-fake-harness` on `PATH` as `claude`.
//!
//! Everything started through an [`E2e`] ends when it is dropped, detached processes such
//! as Steady and its holders included.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;

use serde_json::Value;
use stead_cli::connect::{
    Connections, LocalConnectConfig, StartOutput, StartSpawnError, SteadyLauncher,
};
use stead_fake_harness::{ENV_SCENARIO_JSON, ENV_SCENARIO_PATH, ENV_STDIN_LOG, Scenario};

use super::{Scratch, wait_for};

/// The real binaries, which cargo builds side by side.
#[derive(Clone, Debug)]
struct Binaries {
    stead: PathBuf,
    steady: PathBuf,
    fake_harness: PathBuf,
}

impl Binaries {
    /// The binaries in `dir`, or a message naming the first one that isn't built.
    fn beside(dir: &Path) -> Result<Self, String> {
        let find = |name: &str| {
            let path = dir.join(name);
            if path.is_file() {
                return Ok(path);
            }
            Err(format!(
                "`{name}` is not built: there is no {}. End-to-end tests run the real binaries; \
                 build them and run these tests with `mise run test -- -p stead-cli`.",
                path.display()
            ))
        };
        Ok(Self {
            stead: find("stead")?,
            steady: find("steady")?,
            fake_harness: find("stead-fake-harness")?,
        })
    }
}

/// The environment that isolates every process of one [`E2e`].
#[derive(Clone)]
struct Isolation {
    stead_home: PathBuf,
    user_home: PathBuf,
    path: OsString,
}

impl Isolation {
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env("STEAD_HOME", &self.stead_home)
            .env("HOME", &self.user_home)
            .env("PATH", &self.path);
        for variable in [
            "XDG_RUNTIME_DIR",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            // A test run inside a Stead Terminal would otherwise act on the owner's Thread.
            "STEAD_THREAD",
            // These would override the scenario in `STEAD_HOME`.
            ENV_SCENARIO_JSON,
            ENV_SCENARIO_PATH,
            ENV_STDIN_LOG,
        ] {
            command.env_remove(variable);
        }
        command
    }
}

/// Runs the real `steady start` in an [`Isolation`], for `stead`'s library in this process.
struct IsolatedLauncher {
    steady: PathBuf,
    isolation: Isolation,
}

impl SteadyLauncher for IsolatedLauncher {
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError> {
        let path = self.steady.clone();
        match self.isolation.command(&path).arg("start").output() {
            Ok(output) => Ok(StartOutput {
                path,
                status_code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }),
            Err(source) => Err(StartSpawnError { path, source }),
        }
    }
}

/// A child process that is killed and reaped when dropped.
pub struct Process(Child);

impl Deref for Process {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Process {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // It fails only when the child has already exited.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One isolated Environment for the real binaries. Drop every connection to it first: one
/// that outlives it would start Steady again.
pub struct E2e {
    binaries: Binaries,
    isolation: Isolation,
    scratch: Scratch,
}

impl E2e {
    /// An Environment with no Steady running yet. It fails the test, naming the binary, when
    /// `steady` or `stead-fake-harness` isn't built beside `stead`.
    pub fn new(name: &str) -> Self {
        let stead = Path::new(env!("CARGO_BIN_EXE_stead"));
        Self::with_binaries_in(stead.parent().unwrap(), name)
    }

    /// Like [`new`](Self::new), with the binaries in `dir`.
    pub fn with_binaries_in(dir: &Path, name: &str) -> Self {
        let binaries = Binaries::beside(dir).unwrap_or_else(|missing| panic!("{missing}"));
        let scratch = Scratch::new(name);
        let bin = scratch.root.join("bin");
        let user_home = scratch.root.join("user");
        for dir in [&bin, &user_home, &scratch.home()] {
            fs::create_dir(dir).unwrap();
        }
        symlink(&binaries.fake_harness, bin.join("claude")).unwrap();
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&inherited)));
        Self {
            binaries,
            isolation: Isolation {
                stead_home: scratch.home(),
                user_home,
                path: path.unwrap(),
            },
            scratch,
        }
    }

    /// The isolated `STEAD_HOME`.
    pub fn home(&self) -> PathBuf {
        self.scratch.home()
    }

    /// Scripts every `claude` started from here on.
    pub fn script_claude(&self, scenario: &Scenario) {
        let script = serde_json::to_vec(scenario).unwrap();
        fs::write(self.home().join("fake-harness.json"), script).unwrap();
    }

    /// Runs `program`, found on the isolated `PATH`, in the isolated environment.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        self.isolation.command(program)
    }

    /// The real `stead`, which finds the real `steady` beside it.
    pub fn stead(&self) -> Command {
        self.command(&self.binaries.stead)
    }

    /// The real `steady`.
    pub fn steady(&self) -> Command {
        self.command(&self.binaries.steady)
    }

    /// Starts `command` with its stdio piped, to be killed when the result is dropped.
    pub fn spawn(&self, mut command: Command) -> Process {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Process(command.spawn().expect("the command starts"))
    }

    /// Connects `stead`'s library, in this process, to the real Steady, starting it if need
    /// be. Give the result to an [`AppDriver`](super::app_driver::AppDriver) to run an app
    /// end to end.
    pub fn connect(&self) -> Connections {
        let config = LocalConnectConfig::from_env()
            .with_socket_path(self.scratch.socket())
            .with_launcher(IsolatedLauncher {
                steady: self.binaries.steady.clone(),
                isolation: self.isolation.clone(),
            });
        Connections::connect_local(config).unwrap_or_else(|error| panic!("{error}"))
    }

    /// The pid of the Steady that started last, from its log.
    pub fn steady_pid(&self) -> i32 {
        let log = fs::read_to_string(self.home().join("state/steady.log"))
            .expect("Steady has started and logs");
        let pid = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["fields"]["message"] == "steady starting")
            .filter_map(|line| line["fields"]["pid"].as_i64())
            .next_back()
            .expect("Steady logs its pid when it starts");
        i32::try_from(pid).unwrap()
    }

    /// Kills every process on this `STEAD_HOME`, and returns once none is left.
    fn end_processes(&self) -> Result<(), String> {
        let mut left = Vec::new();
        wait_for(|| {
            // Each pass looks again, for what a process started just before it was killed.
            left = processes_on(&self.home());
            left.iter().copied().for_each(kill);
            left.is_empty().then_some(())
        })
        .ok_or_else(|| format!("processes {left:?} outlived the end-to-end test"))
    }
}

impl Drop for E2e {
    fn drop(&mut self) {
        if let Err(error) = self.end_processes() {
            // A second panic would abort the test before it reports the first.
            if thread::panicking() {
                eprintln!("{error}");
            } else {
                panic!("{error}");
            }
        }
    }
}

/// `kill -9`s a process this test started.
pub fn kill(pid: i32) {
    // SAFETY: kill(2) has no memory effects. It fails only when the process has gone.
    unsafe { libc::kill(pid, libc::SIGKILL) };
}

/// The running processes whose environment has `home` as `STEAD_HOME`. Every process that
/// Steady starts inherits it, however it detaches.
#[cfg(target_os = "linux")]
fn processes_on(home: &Path) -> Vec<i32> {
    use std::os::unix::ffi::OsStrExt;

    let variable = [b"STEAD_HOME=", home.as_os_str().as_bytes()].concat();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let pid = entry.ok()?.file_name().to_str()?.parse().ok()?;
            // Unreadable for other users' processes, and empty for one that has exited.
            let environment = fs::read(format!("/proc/{pid}/environ")).ok()?;
            environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == variable)
                .then_some(pid)
        })
        .collect()
}

/// The running processes whose environment has `home` as `STEAD_HOME`. Every process that
/// Steady starts inherits it, however it detaches.
#[cfg(not(target_os = "linux"))]
fn processes_on(home: &Path) -> Vec<i32> {
    // `-E` appends each process's environment to its command line.
    let output = Command::new("ps")
        .args(["-A", "-E", "-ww", "-o", "pid=,command="])
        .output()
        .expect("run ps");
    let variable = format!("STEAD_HOME={}", home.display());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            words.any(|word| word == variable).then_some(pid)
        })
        .collect()
}
