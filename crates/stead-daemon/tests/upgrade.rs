//! Steady replacing itself in place: `steady_restart` and the clients of newer builds, with
//! real processes.

mod common;

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, says, shape};
use common::process::{ALREADY_RUNNING, Scratch, request_restart, restart, restarted};
use common::{Home, PATIENCE, next_event, outcome, said, wait_for, write_script};
use stead_client::ClientEvent;
use stead_daemon::build;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{
    Auth, Build, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR, RejectReason, Upgrade,
};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody};

const STEADY: &str = env!("CARGO_BIN_EXE_steady");

/// How long a test gives Steady to do what it shouldn't.
const A_WHILE: Duration = Duration::from_millis(100);

/// A `steady` of build `build` that notes the descriptors it is handed, and takes a moment
/// before it goes on as the real one.
struct SlowSteady {
    path: PathBuf,
    note: PathBuf,
}

impl SlowSteady {
    fn install(path: PathBuf, build: &Build) -> Self {
        let note = path.with_file_name("handed-over");
        write_script(
            &path,
            &format!(
                r#"if [ "$1" = --build ]; then echo '{build}'; exit; fi
echo "$STEAD_INHERITED_FDS" > "{note}.new"
mv "{note}.new" "{note}"
sleep 0.5
exec "{STEADY}" "$@""#,
                build = serde_json::to_string(build).unwrap(),
                note = note.display(),
            ),
        );
        Self { path, note }
    }

    /// Waits until it runs in the old Steady's place, and returns the names of the
    /// descriptors it was handed.
    fn wait_until_it_runs(&self) -> Vec<String> {
        let note = wait_for("the new Steady", || fs::read_to_string(&self.note).ok());
        note.trim()
            .split(',')
            .map(|descriptor| descriptor.split_once('=').unwrap().0.to_owned())
            .collect()
    }
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket (even with unread bytes still buffered). Zero-duration timeouts and other I/O
/// errors still fail.
fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// Reads the first frame from a connection to Steady.
fn first_frame(stream: &mut UnixStream) -> Frame {
    set_read_timeout(stream, Some(PATIENCE)).unwrap();
    let mut decoder = length_prefixed::Decoder::new();
    let mut buf = [0; 4096];
    loop {
        if let Some(frame) = decoder.next_frame().unwrap() {
            return frame;
        }
        let read = stream.read(&mut buf).unwrap();
        assert_ne!(read, 0, "Steady closed the connection");
        decoder.push(&buf[..read]);
    }
}

#[test]
fn a_restart_keeps_the_pid_the_listener_and_the_lock() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let next = SlowSteady::install(scratch.root.join("next"), &build::current());
    let socket = fs::metadata(scratch.socket()).unwrap().ino();
    let client = scratch.connect();
    let request = request_restart(&client, &next.path);

    assert_eq!(next.wait_until_it_runs(), ["lock", "local"]);
    // No Steady runs right now, yet nobody else can take its place, and a client only waits.
    let other = scratch.run(&["serve"]);
    assert_eq!(other.status.code(), Some(ALREADY_RUNNING), "{other:?}");
    let mut waiting = UnixStream::connect(scratch.socket()).unwrap();
    assert!(matches!(
        first_frame(&mut waiting),
        Frame::Control(ControlFrame::ServerHello(_))
    ));

    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert_eq!(outcome(&client, request), restarted());
    let pid = scratch.pid();
    assert_eq!(scratch.logged_pids(), [pid, pid]);
    assert_eq!(fs::metadata(scratch.socket()).unwrap().ino(), socket);

    // Whatever was handed over can be handed over again.
    fs::remove_file(&next.note).unwrap();
    assert_eq!(restart(&client, &next.path), restarted());
    assert_eq!(next.wait_until_it_runs(), ["lock", "local"]);
    assert_eq!(scratch.logged_pids(), [pid, pid, pid]);
}

#[test]
fn restarts_mid_turn_lose_and_repeat_nothing_and_leave_the_harness_running() {
    const RESTARTS: usize = 5;
    let mut scratch = Scratch::new();
    let burst = TurnSpec::new().with_action(Action::text_burst(400, "w", true, 2));
    let mut scenario = Scenario::claude().with_turn(burst);
    for answer in 0..=RESTARTS {
        scenario = scenario.with_turn(says(&format!("Answer {answer}")));
    }
    let claude = FakeClaude::install_at(&scratch.bin().join("claude"), &scenario);
    let config_dir = scratch.home().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("steady.toml"), common::NO_AUTO_TITLES).unwrap();
    let copy = scratch.copy_steady();

    scratch.serve();
    let thread = Follower::of_a_new_thread_on(scratch.connect());
    thread.send("Go");
    thread.wait_for_text("w0");
    let other = scratch.connect();
    for message in 0..RESTARTS {
        // The message and the restart race each other.
        let restart = request_restart(&other, &copy);
        thread.send(&format!("Message {message}"));
        assert_eq!(outcome(&other, restart), restarted());
    }

    let items = thread.wait_for_turns(1 + RESTARTS);
    let items_of = |who: &str| -> Vec<String> {
        shape(&items)
            .into_iter()
            .filter(|item| item.starts_with(who))
            .collect()
    };
    let streamed: String = (0..400).map(|chunk| format!("w{chunk}")).collect();
    let mut answers = vec![format!("assistant: {streamed}")];
    answers.extend((0..RESTARTS).map(|answer| format!("assistant: Answer {answer}")));
    assert_eq!(items_of("assistant"), answers);
    let mut sent = vec!["initialize".to_owned(), "Go".to_owned()];
    sent.extend((0..RESTARTS).map(|message| format!("Message {message}")));
    assert_eq!(claude.received(), sent);
    assert_eq!(claude.launches().len(), 1);
    let pid = scratch.pid();
    assert_eq!(scratch.logged_pids(), [pid; 1 + RESTARTS]);

    // The next Steady could take neither the lock nor the socket if a holder had them.
    claude.script(&Scenario::claude().with_turn(says("Hello")));
    let started_after = Follower::of_a_new_thread_on(scratch.connect());
    started_after.send("Hi");
    started_after.wait_for_turns(1);
    scratch.kill();
    scratch.serve();
    thread.send("Still there?");
    thread.wait_for_text(&format!("Answer {RESTARTS}"));
}

#[test]
fn a_restart_waits_for_a_harness_that_is_starting() {
    let home = Home::new();
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("Hello")));
    let slow = home.claude().with_file_name("slow-steady");
    let starting = home.claude().with_file_name("starting");
    write_script(
        &slow,
        &format!(
            r#"touch "{}"; sleep 0.3; exec "{STEADY}" "$@""#,
            starting.display()
        ),
    );
    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        steady_binary: slow,
        ..home.options()
    });
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Hi");
    wait_for("the holder's start", || starting.exists().then_some(()));

    // One that fails shows when it was tried.
    let (client, _) = home.connect();
    let failed = restart(&client, Path::new("/missing/steady"));
    assert!(matches!(failed, Outcome::Error(_)), "{failed:?}");
    assert_eq!(home.holder_sockets().len(), 1);
    thread.wait_for_turns(1);
    assert_eq!(claude.launches().len(), 1);
}

#[test]
fn nothing_is_accepted_or_committed_while_the_target_is_checked() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (asks, _) = home.connect();
    let (writes, _) = home.connect();
    let file = |name: &str| home.claude().with_file_name(name);
    let (target, checking, finish) = (file("target"), file("checking"), file("finish"));
    write_script(
        &target,
        &format!(
            r#"touch "{}"; until [ -e "{}" ]; do sleep 0.01; done; exit 1"#,
            checking.display(),
            finish.display()
        ),
    );
    let restart = request_restart(&asks, &target);
    wait_for("the check", || checking.exists().then_some(()));

    let write = writes.request(RequestBody::TestIncrement);
    let mut waiting = UnixStream::connect(home.paths().socket()).unwrap();
    set_read_timeout(&waiting, Some(A_WHILE)).unwrap();
    let unanswered = waiting.read(&mut [0; 1]).unwrap_err();
    assert!(
        matches!(
            unanswered.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ),
        "{unanswered}"
    );
    assert!(writes.events().try_recv().is_err());

    // The restart fails, and both go on.
    fs::write(finish, "").unwrap();
    assert!(matches!(outcome(&asks, restart), Outcome::Error(_)));
    assert_eq!(said(outcome(&writes, write)), 1);
    assert!(matches!(
        first_frame(&mut waiting),
        Frame::Control(ControlFrame::ServerHello(_))
    ));
}

#[test]
fn a_restart_that_fails_says_why_and_steady_goes_on() {
    let mut scratch = Scratch::new();
    let claude = FakeClaude::install_at(
        &scratch.bin().join("claude"),
        &Scenario::claude().with_turn(says("Hello")),
    );
    let config_dir = scratch.home().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("steady.toml"), common::NO_AUTO_TITLES).unwrap();
    scratch.serve();
    let client = scratch.connect();
    let script = |name: &str, script: &str| {
        let path = scratch.root.join(name);
        write_script(&path, script);
        path
    };
    let build = build::line();
    let vanishes = script("vanishes", &format!("rm \"$0\"; echo '{build}'"));
    for (path, code, reason) in [
        (PathBuf::new(), ErrorCode::InvalidSteadyPath, "empty"),
        ("steady".into(), ErrorCode::InvalidSteadyPath, "absolute"),
        (
            scratch.root.join("missing"),
            ErrorCode::RestartFailed,
            "cannot run it",
        ),
        (
            script("fails", &format!("echo '{build}'; exit 3")),
            ErrorCode::RestartFailed,
            "exit status: 3",
        ),
        (
            script("other", "echo 'other 1.0'"),
            ErrorCode::RestartFailed,
            "something other than a build",
        ),
        // It gives its build, and only then can't be run.
        (vanishes, ErrorCode::RestartFailed, "cannot exec it"),
    ] {
        match restart(&client, &path) {
            Outcome::Error(error) => {
                assert_eq!(error.code, code, "{error:?}");
                assert!(error.message.contains(reason), "{error:?}");
            }
            other => panic!("{path:?} was restarted into: {other:?}"),
        }
        // On the same connection, which would first have to come back otherwise.
        let ping = client.request(RequestBody::Ping);
        assert!(
            matches!(next_event(&client), ClientEvent::Response { request_id, .. } if request_id == ping)
        );
    }
    assert_eq!(scratch.logged_pids().len(), 1);

    // It still accepts clients and runs Harnesses, which get none of the descriptors.
    let thread = Follower::of_a_new_thread_on(scratch.connect());
    thread.send("Hi");
    thread.wait_for_turns(1);
    scratch.kill();
    scratch.serve();
    let _again = scratch.connect();
    assert_eq!(claude.launches().len(), 1);
}

/// Where [`act_as_a_newer_stead`] finds Steady, and where it writes what Steady said. Without
/// the latter, it never reads.
const SOCKET: &str = "STEAD_TEST_SOCKET";
const ANSWER: &str = "STEAD_TEST_ANSWER";

fn newer() -> Build {
    Build {
        version: "99.0.0".to_owned(),
        git_sha: "f".repeat(40),
    }
}

/// Not a test: [`newer_stead`] runs it from a copy of this test binary, because Steady looks
/// for the `steady` next to its client's executable.
#[test]
#[ignore = "other tests run it as their client"]
fn act_as_a_newer_stead() {
    let Some(socket) = std::env::var_os(SOCKET) else {
        return;
    };
    let mut stream = UnixStream::connect(socket).unwrap();
    let hello = Frame::Control(ControlFrame::Hello(Hello {
        protocol_major: PROTOCOL_MAJOR,
        build: newer(),
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth: Auth::Local,
    }));
    stream
        .write_all(&length_prefixed::encode(&hello).unwrap())
        .unwrap();
    let Some(answer) = std::env::var_os(ANSWER) else {
        // Its test kills it long before this.
        thread::sleep(PATIENCE);
        return;
    };
    let mut received = Vec::new();
    stream.read_to_end(&mut received).unwrap();
    fs::write(answer, received).unwrap();
}

/// The command of a `stead` of a [`newer`] build, in `dir`, that connects once.
fn newer_stead(scratch: &Scratch, dir: &Path) -> Command {
    let stead = dir.join("stead");
    let this = std::env::current_exe().unwrap();
    let copied = Command::new("cp").arg(this).arg(&stead).status().unwrap();
    assert!(copied.success());
    let mut command = Command::new(stead);
    command
        .args(["--exact", "act_as_a_newer_stead", "--ignored"])
        .env(SOCKET, scratch.socket());
    command
}

/// Has a [`newer_stead`] connect, and returns what Steady sends it after its own hello, up to
/// when Steady closes the connection.
fn connect_as_a_newer_stead(scratch: &Scratch, dir: &Path) -> Vec<Frame> {
    let answer = dir.join("answer");
    let output = newer_stead(scratch, dir)
        .env(ANSWER, &answer)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let mut decoder = length_prefixed::Decoder::new();
    decoder.push(&fs::read(answer).unwrap());
    let mut frames: Vec<_> = std::iter::from_fn(|| decoder.next_frame().unwrap()).collect();
    assert!(matches!(
        frames.remove(0),
        Frame::Control(ControlFrame::ServerHello(_))
    ));
    frames
}

#[test]
fn a_newer_local_client_upgrades_steady_into_the_steady_next_to_it() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let dir = scratch.root.join("newer");
    fs::create_dir(&dir).unwrap();
    let steady = SlowSteady::install(dir.join("steady"), &newer());

    // It is closed without being refused, so that it connects again.
    assert_eq!(connect_as_a_newer_stead(&scratch, &dir), []);
    assert_eq!(steady.wait_until_it_runs(), ["lock", "local"]);
    let _client = scratch.connect();
    let pid = scratch.pid();
    assert_eq!(scratch.logged_pids(), [pid, pid]);
}

#[test]
fn a_newer_local_client_that_never_reads_still_upgrades_steady() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let dir = scratch.root.join("newer");
    fs::create_dir(&dir).unwrap();
    let steady = SlowSteady::install(dir.join("steady"), &newer());

    let mut client = newer_stead(&scratch, &dir)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert_eq!(steady.wait_until_it_runs(), ["lock", "local"]);
    client.kill().unwrap();
    client.wait().unwrap();
}

#[test]
fn a_newer_local_client_without_a_steady_of_its_build_is_refused() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let refused = Frame::Control(ControlFrame::Rejected {
        reason: RejectReason::BuildMismatch {
            server_build: build::current(),
            upgrade: Upgrade::Server,
        },
    });
    let answers = |build: &Build| format!("echo '{}'", serde_json::to_string(build).unwrap());
    let other = Build {
        git_sha: "e".repeat(40),
        ..newer()
    };
    for (name, steady) in [
        ("none", None),
        ("other", Some(answers(&other))),
        // It is right when it is asked first, and gone once Steady is ready to upgrade.
        (
            "vanishes",
            Some(format!("rm \"$0\"; {}", answers(&newer()))),
        ),
    ] {
        let dir = scratch.root.join(name);
        fs::create_dir(&dir).unwrap();
        if let Some(steady) = steady {
            write_script(&dir.join("steady"), &steady);
        }
        let answer = connect_as_a_newer_stead(&scratch, &dir);
        assert_eq!(answer, std::slice::from_ref(&refused), "{name}");
    }
    let _client = scratch.connect();
    assert_eq!(scratch.logged_pids().len(), 1);
}

#[test]
fn set_read_timeout_rejects_zero_and_drains_a_closed_socket() {
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let err = set_read_timeout(&stream, Some(Duration::ZERO)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(err.raw_os_error(), None);

    peer.write_all(b"buffered").unwrap();
    drop(peer);

    set_read_timeout(&stream, Some(PATIENCE)).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"buffered");
}
