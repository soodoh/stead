//! The end-to-end harness: the real `stead`, `steady` and `stead-fake-harness` processes.

mod common;

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use common::app_driver::AppDriver;
use common::e2e::{E2e, HolderEvent, HolderExit, Process, PtyHolder, kill};
use common::probe_app::ProbeApp;
use common::{PATIENCE, Scratch, wait_for, write_script};
use serde_json::{Value, json};
use stead_cli::connect::{Connections, EnvironmentName};
use stead_client::{Client, ClientEvent, RequestId};
use stead_fake_harness::{Scenario, SignInSpec, WireProtocol};
use stead_protocol::harness::HarnessBinary;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{
    TerminalColourScheme, TerminalId, TerminalOpen, TerminalPalette, TerminalRgb, TerminalSize,
};

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits for `pid`, whose parent is init, to be gone and reaped.
fn assert_ends(pid: i32) {
    wait_for(|| (!process_exists(pid)).then_some(()))
        .unwrap_or_else(|| panic!("process {pid} is still running"));
}

#[test]
fn stead_starts_the_real_steady_beside_it_and_teardown_ends_it() {
    let e2e = E2e::new("e2e-stead");
    let first = e2e.stead().args(["thread", "list"]).output().unwrap();
    assert!(first.status.success(), "{first:?}");
    let steady = e2e.steady_pid();
    assert!(process_exists(steady));

    let second = e2e.stead().args(["thread", "list"]).output().unwrap();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(e2e.steady_pid(), steady, "no second Steady started");

    let home = e2e.home();
    drop(e2e);
    assert_ends(steady);
    assert!(!home.exists());
}

#[test]
fn an_app_in_process_survives_a_kill_of_the_real_steady() {
    let e2e = E2e::new("e2e-app");
    let mut driver = AppDriver::new(ProbeApp::new(None), e2e.connect());
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    assert!(driver.screen().contains("connected"), "{}", driver.screen());

    let killed = e2e.steady_pid();
    kill(killed);
    driver.wait_for(|event| matches!(event, ClientEvent::Disconnected));
    assert!(
        driver.screen().contains("reconnecting"),
        "{}",
        driver.screen()
    );
    driver.wait_for(|event| matches!(event, ClientEvent::Connected { .. }));
    assert!(driver.screen().contains("connected"), "{}", driver.screen());
    let restarted = e2e.steady_pid();
    assert_ne!(restarted, killed);

    drop(driver);
    drop(e2e);
    assert_ends(restarted);
}

#[test]
fn claude_on_the_path_is_the_scripted_fake_harness() {
    let e2e = E2e::new("e2e-claude");
    let mut scenario = Scenario::claude();
    scenario.claude_code_version = "9.9.9-scripted".to_owned();
    e2e.script_claude(&scenario);

    let mut command = e2e.command("claude");
    command.args([
        "-p",
        "--output-format=stream-json",
        "--input-format=stream-json",
    ]);
    let mut claude = e2e.spawn(command);
    let initialize = json!({
        "type": "control_request",
        "request_id": "1",
        "request": { "subtype": "initialize" },
    });
    writeln!(claude.stdin.as_mut().unwrap(), "{initialize}").unwrap();
    let mut line = String::new();
    BufReader::new(claude.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        frame["response"]["response"]["claude_code_version"],
        "9.9.9-scripted"
    );

    let pid = i32::try_from(claude.id()).unwrap();
    assert!(process_exists(pid), "claude waits for more input");
    drop(claude);
    assert!(
        !process_exists(pid),
        "a dropped process is killed and reaped"
    );
}

#[test]
fn steady_finds_no_harness_that_is_installed_on_this_machine() {
    let e2e = E2e::new("e2e-harnesses");
    let connections = connected(&e2e);
    let client = connections.local().unwrap();

    let request = client.request(RequestBody::HarnessList);
    let harnesses = match response(client, request) {
        Outcome::Result(ResponseBody::HarnessList { harnesses }) => harnesses,
        other => panic!("harness_list failed: {other:?}"),
    };

    let bin = e2e.home().with_file_name("bin");
    // The ACP Harness has no binary of its own.
    for harness in harnesses.iter().filter(|harness| harness.id != "acp") {
        assert!(
            matches!(
                &harness.binary,
                HarnessBinary::Found { path, .. } if Path::new(path).starts_with(&bin)
            ),
            "{} is not one of the test's own binaries: {:?}",
            harness.id,
            harness.binary,
        );
    }
}

#[test]
fn teardown_ends_a_detached_holder_and_its_claude() {
    let e2e = E2e::new("e2e-hold");
    e2e.script_claude(&Scenario::claude());
    let claude = r#"echo $$ > "$STEAD_HOME/pid" && mv "$STEAD_HOME/pid" "$STEAD_HOME/claude.pid" && exec claude -p"#;
    let output = e2e
        .steady()
        .args(["hold", "--id", "h1", "--", "sh", "-c", claude])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let started: Value = serde_json::from_slice(&output.stdout).unwrap();
    let holder = i32::try_from(started["pid"].as_i64().unwrap()).unwrap();
    let claude = wait_for_pid(&e2e.home().join("claude.pid"));
    assert!(process_exists(holder));
    assert!(process_exists(claude));

    drop(e2e);
    assert_ends(holder);
    assert_ends(claude);
}

/// A process on `e2e`'s `STEAD_HOME` that stays until it is killed.
fn sleeper(e2e: &E2e) -> Process {
    // A binary built here: with System Integrity Protection, macOS's `ps` shows no environment
    // for a system one such as `sleep`, so teardown would not find it.
    let mut sign_in = e2e.command(e2e.fake_harness());
    // It prints its banner, then waits for a line on its stdin, which stays open.
    sign_in.arg("--sign-in");
    let mut sleeper = e2e.spawn(sign_in);
    // Right after `spawn` its environment may not be readable yet, and the banner says that it is.
    let mut banner = String::new();
    BufReader::new(sleeper.stdout.as_mut().unwrap())
        .read_line(&mut banner)
        .unwrap();
    sleeper
}

#[test]
fn a_process_that_outlives_teardown_is_named_with_its_state_and_what_kill_said() {
    let e2e = E2e::new("e2e-survivor");
    let survivor = sleeper(&e2e);

    let refused = |_| Err(io::Error::from_raw_os_error(libc::EPERM));
    let error = e2e
        .end_processes_within(Duration::ZERO, refused)
        .unwrap_err();

    for part in [
        &format!("pid {}: state ", survivor.id()),
        &format!("ppid {}", std::process::id()),
        "stead-fake-harness --sign-in",
        "Operation not permitted",
    ] {
        assert!(error.contains(part), "no {part:?} in: {error}");
    }
}

#[test]
fn teardown_looks_once_more_after_its_last_kill() {
    let e2e = E2e::new("e2e-last-look");
    let mut survivor = sleeper(&e2e);

    // With no time to wait, the only kill is the last one.
    let mut was_killed = false;
    let ended = e2e.end_processes_within(Duration::ZERO, |_| {
        was_killed = true;
        survivor.kill()?;
        survivor.wait().map(drop)
    });

    assert!(was_killed, "teardown never found the process");
    assert_eq!(ended, Ok(()));
}

#[test]
fn a_process_that_appears_after_the_last_kill_is_named_with_what_kill_said() {
    let e2e = E2e::new("e2e-late");
    let mut first = sleeper(&e2e);
    let mut late = None;

    // The first kill starts another process, and every later one is refused.
    let error = e2e
        .end_processes_within(Duration::ZERO, |_| {
            if late.is_some() {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            first.kill()?;
            first.wait()?;
            late = Some(sleeper(&e2e));
            Ok(())
        })
        .unwrap_err();

    let late = late.expect("teardown found the first process");
    for part in [
        &format!("pid {}: state ", late.id()),
        "SIGKILL failed: Operation not permitted",
    ] {
        assert!(error.contains(part), "no {part:?} in: {error}");
    }
}

/// The pid a process writes to the file at `path`.
fn wait_for_pid(path: &Path) -> i32 {
    let pid = wait_for(|| fs::read_to_string(path).ok()).expect("the process writes its pid");
    pid.trim().parse().unwrap()
}

/// The message an [`E2e`] fails with on stub binaries: each of `stubs` is a name and the
/// script under it.
fn unusable_binaries_message(stubs: &[(&str, &str)]) -> String {
    let scratch = Scratch::new("e2e-stubs");
    for (name, script) in stubs {
        write_script(&scratch.root.join(name), script);
    }
    let dir: PathBuf = scratch.root.clone();
    let panic = thread::spawn(move || drop(E2e::with_binaries_in(&dir, "e2e-never")))
        .join()
        .expect_err("unusable binaries fail the test");
    *panic.downcast::<String>().unwrap()
}

fn missing_binary_message(built: &[&str]) -> String {
    let stubs: Vec<_> = built.iter().map(|name| (*name, "#!/bin/sh\n")).collect();
    unusable_binaries_message(&stubs)
}

#[test]
fn a_binary_that_is_not_built_fails_the_test_by_name() {
    let message = missing_binary_message(&["stead"]);
    assert!(message.contains("`steady` is not built"), "{message}");
    assert!(
        message.contains("mise run test -- -p stead-cli"),
        "{message}"
    );

    let message = missing_binary_message(&["stead", "steady"]);
    assert!(
        message.contains("`stead-fake-harness` is not built"),
        "{message}"
    );

    let message = missing_binary_message(&["stead", "steady", "stead-fake-harness"]);
    assert!(
        message.contains("`stead-size-echo` is not built"),
        "{message}"
    );
}

#[test]
fn a_steady_from_another_commit_fails_the_test_with_both_commits() {
    let other = "0123456789abcdef0123456789abcdef01234567";
    let steady = format!("#!/bin/sh\necho '{{\"version\":\"0.0.0\",\"git_sha\":\"{other}\"}}'\n");

    let message = unusable_binaries_message(&[
        ("stead", "#!/bin/sh\n"),
        ("steady", &steady),
        ("stead-fake-harness", "#!/bin/sh\n"),
        ("stead-size-echo", "#!/bin/sh\n"),
    ]);

    assert!(message.contains(other), "{message}");
    assert!(message.contains(env!("STEAD_GIT_SHA")), "{message}");
    assert!(
        message.contains("mise run test -- -p stead-cli"),
        "{message}"
    );
}

fn new_parser(rows: u16, columns: u16) -> vt100::Parser {
    vt100::Parser::new(
        NonZeroU16::new(rows).unwrap(),
        NonZeroU16::new(columns).unwrap(),
        1000,
    )
}

fn wait_for_holder_event<T>(
    holder: &mut PtyHolder,
    parser: &mut vt100::Parser,
    mut done: impl FnMut(Option<HolderEvent>, &vt100::Parser) -> Option<T>,
) -> Option<T> {
    wait_for(|| {
        let event = holder.next_event(std::time::Duration::from_millis(200));
        match &event {
            Some(HolderEvent::Snapshot {
                columns,
                rows,
                resync: true,
                bytes,
            }) => {
                *parser = new_parser(*rows, *columns);
                parser.process(bytes);
            }
            Some(HolderEvent::Output(bytes)) => parser.process(bytes),
            Some(HolderEvent::Snapshot { resync: false, .. } | HolderEvent::Exit { .. }) | None => {
            }
        }
        done(event, parser)
    })
}

fn wait_for_holder_text(holder: &mut PtyHolder, parser: &mut vt100::Parser, needle: &str) {
    let found = wait_for_holder_event(holder, parser, |_, parser| {
        parser.screen().contents().contains(needle).then_some(())
    });
    assert!(
        found.is_some(),
        "{needle:?} never appeared on holder screen:\n{}",
        parser.screen().contents()
    );
}

fn wait_for_holder_exit(holder: &mut PtyHolder, parser: &mut vt100::Parser) -> (u64, HolderExit) {
    wait_for_holder_event(holder, parser, |event, _| match event {
        Some(HolderEvent::Exit { seq, status }) => Some((seq, status)),
        _ => None,
    })
    .unwrap_or_else(|| {
        panic!(
            "holder never exited; screen:\n{}",
            parser.screen().contents()
        )
    })
}

#[test]
fn a_pty_holder_serves_snapshot_input_resize_and_reconnect() {
    let e2e = E2e::new("e2e-pty-holder");
    let size_echo = e2e.size_echo().to_str().unwrap();
    let mut holder = e2e.spawn_pty_holder("pty1", 80, 24, size_echo, &[]);
    let mut parser = new_parser(24, 80);

    holder.attach();
    wait_for_holder_text(&mut holder, &mut parser, "ready");
    assert!(parser.screen().contents().contains("24 80"));

    holder.resize(100, 30);
    wait_for_holder_text(&mut holder, &mut parser, "30 100");

    // A fresh connection receives a resync snapshot of the resized, still-running Terminal.
    holder.reconnect();
    parser = new_parser(24, 80);
    holder.attach();
    let reattached = wait_for_holder_event(&mut holder, &mut parser, |event, _| {
        matches!(
            event,
            Some(HolderEvent::Snapshot {
                columns: 100,
                rows: 30,
                resync: true,
                ..
            })
        )
        .then_some(())
    });
    assert!(
        reattached.is_some(),
        "reconnect never delivered a 100x30 resync snapshot"
    );
    assert!(
        parser.screen().contents().contains("30 100"),
        "{}",
        parser.screen().contents()
    );
    holder.write_input(b"hello\n");
    wait_for_holder_text(&mut holder, &mut parser, "in:hello");

    let pid = holder.pid();
    assert!(process_exists(pid));
    drop(e2e);
    assert_ends(pid);
}

#[test]
fn a_sign_in_screen_runs_inside_a_real_pty_holder_and_exits_on_keypress() {
    let e2e = E2e::new("e2e-sign-in");
    let mut default_holder = e2e.spawn_sign_in_holder("si-default", 80, 24, None);
    let mut default_parser = new_parser(24, 80);
    default_holder.attach();
    default_holder.read_from(0);
    let default_spec = SignInSpec::default();
    wait_for_holder_text(
        &mut default_holder,
        &mut default_parser,
        &default_spec.banner,
    );
    default_holder.write_input(b"\n");
    let (seq, status) = wait_for_holder_exit(&mut default_holder, &mut default_parser);
    assert_eq!(status, HolderExit::Code(0));
    assert!(
        default_parser
            .screen()
            .contents()
            .contains(&default_spec.success_message)
    );
    default_holder.acknowledge(seq);
    assert_eq!(default_holder.next_event(PATIENCE), None);

    let mut custom = Scenario::sign_in();
    custom.wire = WireProtocol::SignIn;
    custom.sign_in = SignInSpec {
        banner: "Sign in to Stead Test".to_owned(),
        prompt: "Press Enter> ".to_owned(),
        success_message: "Signed in!".to_owned(),
        exit_code: 3,
    };
    let mut custom_holder = e2e.spawn_sign_in_holder("si-custom", 80, 24, Some(&custom));
    let mut custom_parser = new_parser(24, 80);
    custom_holder.attach();
    custom_holder.read_from(0);
    wait_for_holder_text(
        &mut custom_holder,
        &mut custom_parser,
        "Sign in to Stead Test",
    );
    custom_holder.write_input(b"x\n");
    let (seq, status) = wait_for_holder_exit(&mut custom_holder, &mut custom_parser);
    assert_eq!(status, HolderExit::Code(3));
    assert!(custom_parser.screen().contents().contains("Signed in!"));
    custom_holder.acknowledge(seq);
    assert_eq!(custom_holder.next_event(PATIENCE), None);
}

/// An Environment whose Terminals run `/bin/sh`, whatever the shell of the user running the tests.
fn e2e_with_sh(name: &str) -> E2e {
    let e2e = E2e::new(name);
    e2e.steady_settings("[terminal]\nshell = \"/bin/sh\"\n");
    e2e
}

/// A client of the real Steady, once it is connected.
fn connected(e2e: &E2e) -> Connections {
    let connections = e2e.connect();
    connections
        .wait_connected(&EnvironmentName::Local, PATIENCE)
        .unwrap();
    connections
}

fn terminal_size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// How long a wait for a client's next event lasts before it looks again.
const POLL: Duration = Duration::from_millis(50);

/// Opens an ephemeral Terminal, in no Thread, that runs `command` in `cwd`.
fn open_terminal(client: &Client, cwd: &Path, command: &str) -> TerminalId {
    let request = client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        cwd: Some(cwd.to_str().unwrap().to_owned()),
        command: Some(command.to_owned()),
        ephemeral: true,
        ..TerminalOpen::default()
    })));
    match response(client, request) {
        Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) => terminal_id,
        other => panic!("terminal_open failed: {other:?}"),
    }
}

/// Waits for the answer to `request`, dropping the events before it.
fn response(client: &Client, request: RequestId) -> Outcome {
    let answer = wait_for(|| match client.events().recv_timeout(POLL) {
        Ok(ClientEvent::Response {
            request_id,
            outcome,
        }) if request_id == request => Some(outcome),
        _ => None,
    });
    answer.expect("Steady answers the request")
}

/// What one View of a Terminal shows, from the frames of its Terminal stream.
struct View<'a> {
    client: &'a Client,
    subscription: SubscriptionId,
    size: TerminalSize,
    screen: vt100::Parser,
    /// The size each `terminal_resync` carried, oldest first.
    resyncs: Vec<TerminalSize>,
}

impl<'a> View<'a> {
    fn attach(client: &'a Client, terminal_id: &TerminalId, size: TerminalSize) -> Self {
        let subscription = client.attach_terminal(terminal_id.clone(), size);
        let attached = wait_for(|| match client.events().recv_timeout(POLL) {
            Ok(ClientEvent::TerminalAttached {
                subscription_id,
                size,
                snapshot,
            }) if subscription_id == subscription => Some((size, snapshot)),
            _ => None,
        });
        let (size, snapshot) = attached.expect("the Terminal attaches");
        let mut screen = new_parser(size.rows.get(), size.columns.get());
        screen.process(&snapshot);
        Self {
            client,
            subscription,
            size,
            screen,
            resyncs: Vec::new(),
        }
    }

    fn text(&self) -> String {
        self.screen.screen().contents()
    }

    fn type_in(&self, bytes: &[u8]) {
        self.client.terminal_input(self.subscription, bytes);
    }

    /// Takes in the frames of this View's stream until `done`.
    #[track_caller]
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let shown = wait_for(|| {
            while let Ok(event) = self.client.events().try_recv() {
                self.take(event);
            }
            done(self).then_some(())
        });
        assert!(
            shown.is_some(),
            "never {what}: size {:?}, resyncs {:?}, screen:\n{}",
            self.size,
            self.resyncs,
            self.text()
        );
    }

    fn take(&mut self, event: ClientEvent) {
        match event {
            ClientEvent::TerminalOutput {
                subscription_id,
                bytes,
            } if subscription_id == self.subscription => self.screen.process(&bytes),
            ClientEvent::TerminalResync {
                subscription_id,
                size,
                snapshot,
            } if subscription_id == self.subscription => {
                self.size = size;
                self.resyncs.push(size);
                self.screen = new_parser(size.rows.get(), size.columns.get());
                self.screen.process(&snapshot);
            }
            _ => {}
        }
    }
}

#[test]
fn two_views_of_different_sizes_follow_the_one_with_the_latest_input() {
    let e2e = e2e_with_sh("e2e-sizing");
    let mac_connection = connected(&e2e);
    let phone_connection = connected(&e2e);
    let mac = mac_connection.local().unwrap();
    let phone = phone_connection.local().unwrap();
    // It prints its size when it starts and on every change, and echoes each line it reads.
    let command = format!("exec '{}'", e2e.size_echo().display());
    let terminal = open_terminal(mac, &e2e.home(), &command);

    let mut on_mac = View::attach(mac, &terminal, terminal_size(80, 24));
    on_mac.until("started at 80x24", |view| {
        view.text().contains("24 80") && view.text().contains("ready")
    });

    // An attach is activity, so the phone's View sizes the Terminal, and the Mac's gets a resync.
    let mut on_phone = View::attach(phone, &terminal, terminal_size(50, 20));
    assert_eq!(on_phone.size, terminal_size(50, 20));
    on_mac.until("resynced to the phone's size", |view| {
        view.resyncs.last() == Some(&terminal_size(50, 20)) && view.text().contains("20 50")
    });

    // Typing on the Mac makes its View the latest again: both Views get a resync to its size.
    let phone_resyncs = on_phone.resyncs.len();
    on_mac.type_in(b"from the mac\n");
    on_phone.until("resynced to the Mac's size", |view| {
        view.resyncs.len() > phone_resyncs
            && view.size == terminal_size(80, 24)
            && view.text().contains("24 80")
    });
    on_mac.until("its own input echoed at its own size", |view| {
        view.size == terminal_size(80, 24) && view.text().contains("in:from the mac")
    });

    // And typing on the phone takes the size back.
    let mac_resyncs = on_mac.resyncs.len();
    on_phone.type_in(b"from the phone\n");
    on_mac.until("resynced to the phone's size again", |view| {
        view.resyncs.len() > mac_resyncs
            && view.size == terminal_size(50, 20)
            && view.text().contains("in:from the phone")
    });
}

/// Has a script clear the screen and ask the terminal `queries`, read the answers up to each of
/// `last_bytes` in turn, then go on reading until nothing more comes for a second, and write all
/// it read to the file at `answers`.
fn ask_once_script(queries: &str, last_bytes: &[char], answers: &Path) -> String {
    let part = format!("{}.part", answers.display());
    let read_up_to = last_bytes
        .iter()
        .map(|last| {
            format!(
                "while c=$(dd bs=1 count=1 2>/dev/null); do
                    printf '%s' \"$c\" >> '{part}'
                    [ \"$c\" = '{last}' ] && break
                done"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "stty raw -echo
        printf '\\033[H\\033[2J{queries}'
        {read_up_to}
        stty min 0 time 10
        while c=$(dd bs=1 count=1 2>/dev/null); [ -n \"$c\" ]; do printf '%s' \"$c\" >> '{part}'; done
        mv '{part}' '{}'
        sleep 60",
        answers.display()
    )
}

#[test]
fn a_program_asking_for_the_cursor_and_background_gets_exactly_one_answer_with_no_view_attached() {
    let e2e = e2e_with_sh("e2e-queries");
    let connections = connected(&e2e);
    let client = connections.local().unwrap();
    let work = e2e.home().join("work");
    fs::create_dir(&work).unwrap();
    // The cursor's position, after two characters, and the background colour.
    let queries = r"ab\033[6n\033]11;?\033\\";
    let ends = ['R', '\\'];

    let before_any_palette = work.join("dark");
    open_terminal(
        client,
        &work,
        &ask_once_script(queries, &ends, &before_any_palette),
    );
    let answers = wait_for(|| fs::read_to_string(&before_any_palette).ok()).unwrap();
    // The background of the dark palette that holders use until a client sends one.
    assert_eq!(answers, "\x1b[1;3R\x1b]11;rgb:2828/2c2c/3434\x1b\\");

    // With the palette of a client's outer terminal, which no View of the Terminal sent.
    let mut ansi = vec![TerminalRgb { r: 0, g: 0, b: 0 }; 16];
    ansi[1] = TerminalRgb {
        r: 0xaa,
        g: 0,
        b: 0,
    };
    let palette = TerminalPalette {
        foreground: TerminalRgb { r: 0, g: 0, b: 0 },
        background: TerminalRgb {
            r: 0xfa,
            g: 0xfb,
            b: 0xfc,
        },
        cursor: None,
        ansi,
        scheme: TerminalColourScheme::Light,
    };
    let request = client.request(RequestBody::TerminalPalette { palette });
    assert_eq!(
        response(client, request),
        Outcome::Result(ResponseBody::TerminalPaletteSet)
    );
    let with_palette = work.join("light");
    open_terminal(
        client,
        &work,
        &ask_once_script(queries, &ends, &with_palette),
    );
    let answers = wait_for(|| fs::read_to_string(&with_palette).ok()).unwrap();
    assert_eq!(answers, "\x1b[1;3R\x1b]11;rgb:fafa/fbfb/fcfc\x1b\\");
}
