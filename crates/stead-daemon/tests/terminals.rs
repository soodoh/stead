//! Seam 1 integration tests for Terminals: real in-process `stead-daemon` + real `steady hold`
//! PTY holders driven through `stead-client`, verifying persistence, recovery, incompatible M2
//! holders, ephemeral (`sign_in` & popup) timeouts, shell/env/`oom_score_adj`, attach +
//! latest-activity sizing with `terminal_resync`, palette propagation, Environment index records,
//! ended/Restart, and slow-client backpressure resync.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use common::diagnostics::{describe_holder_socket, describe_pid};
use common::{Home, PATIENCE, build, next_event, outcome, wait_for, wait_for_or, write_script};
use serde_json::json;
use stead_client::{Client, ClientEvent};
use stead_daemon::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
use stead_daemon::database::terminals::{self as db_terminals, StoredTerminal, TerminalCommand};
use stead_daemon::database::{Database, MIGRATIONS, environment_index};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_daemon::terminals::{EPHEMERAL_IDLE_TIMEOUT, SpawnTerminal};
use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{
    self as holder_protocol, ClientMessage, HolderMessage, PROTOCOL_VERSION, PtySize,
    TerminalReport,
};
use stead_holder::spool::{ExitStatus, Record, SpooledRecord};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::layout::{SplitDirection, TabId, ThreadLayout};
use stead_protocol::open_items::{OPEN_ITEMS_RECORD_KIND, OpenItemsRecord};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, Outcome, Page, Request, RequestBody, Response, ResponseBody, ViewedObject,
};
use stead_protocol::stream::{Stream, SubscriptionId};
use stead_protocol::terminal::{
    MAX_INPUT_FILE_LEN, MAX_INPUT_FILE_NAME_LEN, NewTabPosition, TERMINAL_RECORD_KIND,
    TerminalColourScheme, TerminalEndReason, TerminalId, TerminalInputFile, TerminalKind,
    TerminalOnExit, TerminalOpen, TerminalOpenPlacement, TerminalPalette, TerminalRecord,
    TerminalRgb, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{ControlFrame, Timestamp, UuidV7};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket while unread bytes remain buffered.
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

/// `stead-size-echo`, which is built beside `steady`.
fn size_echo() -> PathBuf {
    let binary = Path::new(env!("CARGO_BIN_EXE_steady")).with_file_name("stead-size-echo");
    assert!(
        binary.is_file(),
        "`stead-size-echo` is not built; build it and run these tests with \
         `mise run test -- -p stead-daemon [--test <name>]`"
    );
    binary
}

fn steady_options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git init failed");
}

fn add_project(client: &Client, repo: &Path) -> ProjectId {
    let request = client.request(RequestBody::ProjectAdd {
        path: repo.to_string_lossy().into_owned(),
        title: None,
    });
    match outcome(client, request) {
        Outcome::Result(ResponseBody::ProjectAdded { project }) => project.id,
        other => panic!("ProjectAdd failed: {other:?}"),
    }
}

fn create_thread(client: &Client, cwd: &Path) -> ThreadId {
    let request = client.request(RequestBody::ThreadCreate {
        cwd: cwd.to_string_lossy().into_owned(),
        title: Some("terminal test".to_owned()),
        options: None,
        workspace: None,
    });
    match outcome(client, request) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => thread.id,
        other => panic!("ThreadCreate failed: {other:?}"),
    }
}

fn terminal_record_from_index(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
) -> Option<TerminalRecord> {
    let (_, records) = client.environment_index(index_sub)?;
    let value = records.get(TERMINAL_RECORD_KIND, terminal_id.as_str())?;
    Some(serde_json::from_value(value.clone()).expect("valid TerminalRecord JSON"))
}

fn wait_for_index_record_within(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
    timeout: Duration,
    mut predicate: impl FnMut(&TerminalRecord) -> bool,
) -> Option<TerminalRecord> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(record) = terminal_record_from_index(client, index_sub, terminal_id)
            && predicate(&record)
        {
            return Some(record);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

fn wait_for_index_record(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
    what: &str,
    predicate: impl FnMut(&TerminalRecord) -> bool,
) -> TerminalRecord {
    wait_for_index_record_within(client, index_sub, terminal_id, PATIENCE, predicate)
        .unwrap_or_else(|| panic!("timed out waiting for {what}"))
}

fn wait_for_index_record_absent(
    client: &Client,
    index_sub: SubscriptionId,
    terminal_id: &TerminalId,
    what: &str,
) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        // Without a cursor, the snapshot hasn't arrived and a missing record says nothing.
        if let Some((Some(_), records)) = client.environment_index(index_sub)
            && records
                .get(TERMINAL_RECORD_KIND, terminal_id.as_str())
                .is_none()
        {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "timed out waiting for {what}");
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(50)));
    }
}

/// Mirror of one attached Terminal View over `stead-client`.
struct ViewMirror {
    sub: SubscriptionId,
    size: TerminalSize,
    parser: vt100::Parser,
    resyncs: Vec<TerminalSize>,
}

impl ViewMirror {
    fn attach(client: &Client, terminal_id: &TerminalId, requested: TerminalSize) -> Self {
        let sub = client.attach_terminal(terminal_id.clone(), requested);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = client
                .events()
                .recv_timeout(left)
                .expect("timed out waiting for TerminalAttached");
            if let ClientEvent::TerminalAttached {
                subscription_id,
                size,
                snapshot,
            } = event
                && subscription_id == sub
            {
                let mut parser = vt100::Parser::new(size.rows, size.columns, 1000);
                parser.process(&snapshot);
                return Self {
                    sub,
                    size,
                    parser,
                    resyncs: Vec::new(),
                };
            }
        }
    }

    fn apply(&mut self, event: &ClientEvent) -> bool {
        match event {
            ClientEvent::TerminalOutput {
                subscription_id,
                bytes,
            } if *subscription_id == self.sub => {
                self.parser.process(bytes);
                true
            }
            ClientEvent::TerminalResync {
                subscription_id,
                size,
                snapshot,
            } if *subscription_id == self.sub => {
                self.size = *size;
                self.resyncs.push(*size);
                let mut parser = vt100::Parser::new(size.rows, size.columns, 1000);
                parser.process(snapshot);
                self.parser = parser;
                true
            }
            _ => false,
        }
    }

    fn text(&self) -> String {
        self.parser.screen().contents()
    }

    fn until(&mut self, client: &Client, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "timed out waiting for {what}; size={:?}, resyncs={:?}, screen:\n{}",
                self.size,
                self.resyncs,
                self.text()
            );
            if let Ok(event) = client
                .events()
                .recv_timeout(left.min(Duration::from_millis(50)))
            {
                self.apply(&event);
            }
        }
    }
}

fn wait_for_unsubscribed(client: &Client, sub: SubscriptionId) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = client
            .events()
            .recv_timeout(left)
            .expect("timed out waiting for Unsubscribed");
        match event {
            ClientEvent::Unsubscribed { subscription_id } if subscription_id == sub => return,
            ClientEvent::UnsubscribeFailed {
                subscription_id,
                error,
            } if subscription_id == sub => {
                panic!("unsubscribe failed for {subscription_id:?}: {error:?}");
            }
            _ => {}
        }
    }
}

fn wait_for_file(dir: &Path, name: &str) -> String {
    let path = dir.join(name);
    wait_for(&format!("file {name}"), || {
        path.exists().then(|| fs::read_to_string(&path).unwrap())
    })
}

fn wait_file_script(dir: &Path, name: &str) -> String {
    format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done",
        dir.join(name).display()
    )
}

fn ask_query_script(dir: &Path, query: &str, last: char, file: &str) -> String {
    let part = dir.join(format!("{file}.part"));
    let final_path = dir.join(file);
    format!(
        "printf '{query}'
        while c=$(dd bs=1 count=1 2>/dev/null); do
            printf '%s' \"$c\" >> '{}'
            [ \"$c\" = '{last}' ] && break
        done
        mv '{}' '{}'",
        part.display(),
        part.display(),
        final_path.display()
    )
}

fn palette(
    fg: (u8, u8, u8),
    bg: (u8, u8, u8),
    ansi1: (u8, u8, u8),
    scheme: TerminalColourScheme,
) -> TerminalPalette {
    let rgb = |(r, g, b)| TerminalRgb { r, g, b };
    TerminalPalette {
        foreground: rgb(fg),
        background: rgb(bg),
        cursor: None,
        ansi: vec![rgb((0, 0, 0)), rgb(ansi1)],
        scheme,
    }
}

#[test]
fn non_ephemeral_terminal_persists_survives_view_close_and_steady_restart() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let thread_id = create_thread(&client, &repo);

    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: Some(thread_id.clone()),
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    "echo started; while IFS= read -r line; do echo \"got:$line\"; done".to_owned(),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: None,
        })
        .unwrap();
    assert_eq!(terminal.project_id.as_ref(), Some(&project_id));
    assert_eq!(terminal.thread_id.as_ref(), Some(&thread_id));
    assert!(!terminal.ephemeral);
    assert!(terminal.attachable);

    let sockets_before = home.holder_sockets();
    assert_eq!(sockets_before.len(), 1);

    let mut view = ViewMirror::attach(&client, &terminal.id, size(80, 24));
    view.until(&client, "initial output", |v| v.text().contains("started"));
    client.terminal_input(view.sub, b"alpha\n");
    view.until(&client, "echo alpha", |v| v.text().contains("got:alpha"));

    // Closing the View and dropping the client leaves the Terminal and its holder running.
    client.unsubscribe(view.sub);
    drop(client);
    assert_eq!(home.holder_sockets(), sockets_before);

    // Restarting Steady recovers the persisted Terminal and its live PTY holder.
    drop(steady);
    assert_eq!(home.holder_sockets(), sockets_before);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();
    let recovered =
        wait_for_index_record(&client, index_sub, &terminal.id, "recovered record", |r| {
            r.state == TerminalState::Running && r.attachable
        });
    assert_eq!(recovered.project_id.as_ref(), Some(&project_id));
    assert_eq!(recovered.thread_id.as_ref(), Some(&thread_id));
    assert_eq!(home.holder_sockets(), sockets_before);

    let mut view = ViewMirror::attach(&client, &terminal.id, size(80, 24));
    view.until(&client, "recovered prior output", |v| {
        v.text().contains("got:alpha")
    });
    client.terminal_input(view.sub, b"beta\n");
    view.until(&client, "post-restart echo beta", |v| {
        v.text().contains("got:beta")
    });

    // Closing the Terminal explicitly stops its PTY holder and removes its index record.
    steady.terminals().close(&terminal.id).unwrap();
    wait_for_index_record_absent(&client, index_sub, &terminal.id, "closed Terminal removed");
    wait_for("holder socket removed", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn incompatible_terminal_holder_is_left_running_and_marked_not_attachable_on_recovery() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);

    // Seed a Project first through Steady so schema & Project exist cleanly.
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    drop(client);
    drop(steady);

    let terminal_id = TerminalId::new("01TERM0000000INCOMPATIBLE0");
    let holder_id = HolderId::new("01HOLD0000000INCOMPATIBLE0").unwrap();
    let holder_paths =
        HolderPaths::from_dirs(&home.paths().runtime, &home.paths().state, &holder_id);
    fs::create_dir_all(holder_paths.socket.parent().unwrap()).unwrap();
    fs::create_dir_all(holder_paths.spool.parent().unwrap()).unwrap();

    // Start a mock holder speaking future protocol version 99.
    let listener = UnixListener::bind(&holder_paths.socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_mock = Arc::new(AtomicBool::new(false));
    let probed = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop_mock);
    let probed_flag = Arc::clone(&probed);
    let mock_thread = thread::spawn(move || {
        while !stop_flag.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    probed_flag.store(true, Ordering::SeqCst);
                    let _ = set_read_timeout(&stream, Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = stream.read(&mut buf)
                        && n > 0
                    {
                        let mut decoder = holder_protocol::Decoder::<ClientMessage>::new();
                        decoder.push(&buf[..n]);
                        let _ = decoder.next_message();
                    }
                    let reply = holder_protocol::encode(&HolderMessage::Rejected {
                        protocol_version: 99,
                        reason: "unsupported protocol version".to_owned(),
                    })
                    .unwrap();
                    let _ = stream.write_all(&reply);
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    // Persist the Terminal and its PTY holder in SQLite before Steady starts.
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    let db = Database::open(
        &home.paths().database(),
        &home.paths().progress_note(),
        MIGRATIONS,
        now,
        |_| {},
    )
    .unwrap();
    let stored = StoredTerminal {
        id: terminal_id.clone(),
        project_id,
        thread_id: None,
        kind: TerminalKind::Shell,
        on_exit: TerminalOnExit::Keep,
        launch_cwd: repo.to_string_lossy().into_owned(),
        command: TerminalCommand::Shell,
        title: None,
        cwd: repo.to_string_lossy().into_owned(),
        foreground_program: None,
        size: size(80, 24),
        state: TerminalState::Running,
        attachable: true,
        bell_count: 0,
        output_count: 0,
        holder_id: Some(holder_id.clone()),
        input_file: None,
    };
    let holder = Holder {
        id: holder_id.clone(),
        kind: HolderKind::Pty,
        owner: HolderOwner::Terminal(terminal_id.clone()),
        paths: holder_paths.clone(),
        pid: Some(std::process::id()),
        protocol_version: Some(99),
        state: HolderState::Running,
        cursor: 0,
    };
    db.write(move |tx| {
        holders::insert(tx, &holder)?;
        db_terminals::create(tx, &stored, now)
    })
    .unwrap();
    drop(db);

    // Start Steady: recovery must probe the holder, leave it running, and mark it not attachable.
    let _steady = home.start(steady_options(&home));
    assert!(probed.load(Ordering::SeqCst), "recovery probed the holder");
    assert!(
        holder_paths.socket.exists(),
        "incompatible holder socket must be left running"
    );

    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();
    let record = wait_for_index_record(&client, index_sub, &terminal_id, "not attachable", |r| {
        !r.attachable
    });
    assert_eq!(record.state, TerminalState::Running);
    assert!(!record.attachable);

    // Attaching must fail with TerminalNotAttachable.
    let attach_sub = client.attach_terminal(terminal_id.clone(), size(80, 24));
    loop {
        if let ClientEvent::SubscribeFailed {
            subscription_id,
            error,
        } = next_event(&client)
            && subscription_id == attach_sub
        {
            assert_eq!(error.code, ErrorCode::TerminalNotAttachable);
            break;
        }
    }

    // Restarting must also refuse with TerminalNotAttachable rather than killing the holder.
    let restart_req = client.request(RequestBody::TerminalRestart {
        terminal_id: terminal_id.clone(),
    });
    match outcome(&client, restart_req) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalNotAttachable),
        other => panic!("expected TerminalNotAttachable, got {other:?}"),
    }
    assert!(holder_paths.socket.exists());

    // Stop Steady and verify the DB recorded `HolderState::Incompatible`.
    drop(client);
    drop(_steady);
    let db = Database::open(
        &home.paths().database(),
        &home.paths().progress_note(),
        MIGRATIONS,
        now,
        |_| {},
    )
    .unwrap();
    let saved_holder = db
        .read(|conn| holders::get(conn, &holder_id))
        .unwrap()
        .unwrap();
    assert_eq!(saved_holder.state, HolderState::Incompatible);
    assert_eq!(saved_holder.protocol_version, Some(99));
    drop(db);

    stop_mock.store(true, Ordering::SeqCst);
    let _ = UnixStream::connect(&holder_paths.socket);
    let _ = mock_thread.join();
    let _ = fs::remove_file(&holder_paths.socket);
}

#[test]
fn terminal_uses_configured_shell_sets_environment_and_raises_oom_score_adj() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let out_dir = home.paths().data.join("out");
    fs::create_dir_all(&out_dir).unwrap();

    // Custom shell binary configured in steady.toml.
    let custom_shell = home.paths().data.join("custom-shell");
    let shell_dump = out_dir.join("shell-env");
    write_script(
        &custom_shell,
        &format!(
            "printf 'SHELL=custom\\nTERM=%s\\nCOLORTERM=%s\\nTERM_PROGRAM=%s\\nTERM_PROGRAM_VERSION=%s\\nSTEAD_PROJECT=%s\\nSTEAD_THREAD=%s\\nSTEAD_TERMINAL=%s\\nTMUX=%s\\n' \
             \"${{TERM-unset}}\" \"${{COLORTERM-unset}}\" \"${{TERM_PROGRAM-unset}}\" \"${{TERM_PROGRAM_VERSION-unset}}\" \
             \"${{STEAD_PROJECT-unset}}\" \"${{STEAD_THREAD-unset}}\" \"${{STEAD_TERMINAL-unset}}\" \"${{TMUX-unset}}\" > '{}.tmp'
             mv '{}.tmp' '{}'
             sleep 60",
            shell_dump.display(),
            shell_dump.display(),
            shell_dump.display()
        ),
    );

    #[cfg(target_os = "linux")]
    let (inherited_oom, custom_oom) = {
        let inherited: i32 = fs::read_to_string("/proc/self/oom_score_adj")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let raised = (inherited + (1000 - inherited) / 2).clamp(1, 1000);
        (inherited, raised)
    };
    #[cfg(not(target_os = "linux"))]
    let custom_oom = 600;

    fs::create_dir_all(home.paths().config.as_path()).unwrap();
    fs::write(
        home.paths().settings(),
        format!(
            "[terminal]\nshell = \"{}\"\n\n[harness]\noom_score_adj = {custom_oom}\n",
            custom_shell.display()
        ),
    )
    .unwrap();

    // Holders inherit what a Steady started in another terminal or multiplexer has.
    let inheriting = home.paths().data.join("inheriting-steady");
    write_script(
        &inheriting,
        &format!(
            "export TERM_PROGRAM=other TERM_PROGRAM_VERSION=1 TMUX=/tmp/tmux STEAD_THREAD=other STEAD_PROJECT=other STEAD_TERMINAL=other
             exec '{}' \"$@\"",
            env!("CARGO_BIN_EXE_steady")
        ),
    );
    let steady = home.start(Options {
        steady_binary: inheriting,
        ..steady_options(&home)
    });
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let thread_id = create_thread(&client, &repo);

    // 1. Default shell Terminal uses `terminal.shell` from steady.toml and sets all STEAD_* vars.
    let shell_term = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: Some(thread_id.clone()),
            cwd: repo.clone(),
            kind: TerminalKind::Shell,
            command: TerminalCommand::Shell,
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();

    let env_text = wait_for_file(&out_dir, "shell-env");
    let expected = format!(
        "SHELL=custom\nTERM=xterm-256color\nCOLORTERM=truecolor\nTERM_PROGRAM=stead\nTERM_PROGRAM_VERSION=unset\nSTEAD_PROJECT={}\nSTEAD_THREAD={}\nSTEAD_TERMINAL={}\nTMUX=unset\n",
        project_id.as_str(),
        thread_id.as_str(),
        shell_term.id.as_str(),
    );
    assert_eq!(env_text, expected);

    // 2. Project-only Terminal leaves STEAD_THREAD unset; on Linux verify oom_score_adj raised.
    let oom_term = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    format!(
                        "printf 'THREAD=%s\\nOOM=%s\\n' \"${{STEAD_THREAD-unset}}\" \"$(cat /proc/self/oom_score_adj 2>/dev/null || echo na)\" > '{}'
                         mv '{}' '{}'
                         sleep 60",
                        out_dir.join("oom.tmp").display(),
                        out_dir.join("oom.tmp").display(),
                        out_dir.join("oom").display(),
                    ),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();
    let oom_text = wait_for_file(&out_dir, "oom");
    assert!(
        oom_text.contains("THREAD=unset\n"),
        "expected STEAD_THREAD unset: {oom_text}"
    );

    #[cfg(target_os = "linux")]
    {
        let child_oom: i32 = oom_text
            .lines()
            .find_map(|line| line.strip_prefix("OOM="))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(child_oom, custom_oom);

        // Verify the holder process itself kept the inherited oom_score_adj.
        let holder_pid = {
            let db = Database::open(
                &home.paths().database(),
                &home.paths().progress_note(),
                MIGRATIONS,
                Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
                |_| {},
            )
            .unwrap();
            db.read(|conn| holders::of_terminal(conn, &oom_term.id))
                .unwrap()
                .pop()
                .unwrap()
                .pid
                .unwrap()
        };
        let holder_oom: i32 = fs::read_to_string(format!("/proc/{holder_pid}/oom_score_adj"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(holder_oom, inherited_oom);
    }

    steady.terminals().close(&shell_term.id).unwrap();
    steady.terminals().close(&oom_term.id).unwrap();

    // 3. Setting `harness.oom_score_adj = 0` disables raising the child's score.
    #[cfg(target_os = "linux")]
    {
        drop(client);
        drop(steady);
        fs::write(
            home.paths().settings(),
            format!(
                "[terminal]\nshell = \"{}\"\n\n[harness]\noom_score_adj = 0\n",
                custom_shell.display()
            ),
        )
        .unwrap();
        let steady = home.start(steady_options(&home));
        let disabled = steady
            .terminals()
            .spawn(SpawnTerminal {
                project_id: Some(project_id),
                thread_id: None,
                cwd: repo,
                kind: TerminalKind::Command,
                command: TerminalCommand::Exec {
                    program: PathBuf::from("/bin/sh"),
                    args: vec![
                        "-c".to_owned(),
                        format!(
                            "cat /proc/self/oom_score_adj > '{}' && mv '{}' '{}' && sleep 60",
                            out_dir.join("oom0.tmp").display(),
                            out_dir.join("oom0.tmp").display(),
                            out_dir.join("oom0").display(),
                        ),
                    ],
                    env_remove: Vec::new(),
                    env: BTreeMap::new(),
                },
                ephemeral: false,
                on_exit: TerminalOnExit::Keep,
                size: None,
                placement: None,
                on_ended: None,
            })
            .unwrap();
        let disabled_oom: i32 = wait_for_file(&out_dir, "oom0").trim().parse().unwrap();
        assert_eq!(disabled_oom, inherited_oom);
        steady.terminals().close(&disabled.id).unwrap();
    }
}

#[test]
fn latest_activity_sizing_and_terminal_resync_across_views() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let project_id = add_project(&client_a, &repo);
    let index_sub = client_a.subscribe_environment_index();

    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id),
            thread_id: None,
            cwd: repo,
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: size_echo(),
                args: Vec::new(),
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: None,
        })
        .unwrap();

    // View A attaches at 80x24.
    let mut view_a = ViewMirror::attach(&client_a, &terminal.id, size(80, 24));
    view_a.until(&client_a, "initial 80x24", |v| {
        v.text().contains("24 80") && v.text().contains("ready")
    });
    assert_eq!(view_a.size, size(80, 24));

    // View B attaches at 120x40 -> becomes active, resizes holder, and resyncs View A.
    let mut view_b = ViewMirror::attach(&client_b, &terminal.id, size(120, 40));
    assert_eq!(view_b.size, size(120, 40));
    view_a.until(&client_a, "View A resynced to 120x40", |v| {
        v.size == size(120, 40) && v.text().contains("40 120")
    });
    view_b.until(&client_b, "View B sees 40 120", |v| {
        v.text().contains("40 120")
    });
    wait_for_index_record(&client_a, index_sub, &terminal.id, "index 120x40", |r| {
        r.size == size(120, 40)
    });

    // View A sends input -> View A (80x24) becomes winner, BOTH Views receive TerminalResync(80x24).
    let a_resyncs = view_a.resyncs.len();
    let b_resyncs = view_b.resyncs.len();
    client_a.terminal_input(view_a.sub, b"ping\n");
    view_a.until(&client_a, "View A resynced back to 80x24", |v| {
        v.resyncs.len() > a_resyncs && v.size == size(80, 24) && v.text().contains("in:ping")
    });
    view_b.until(&client_b, "View B resynced to 80x24", |v| {
        v.resyncs.len() > b_resyncs && v.size == size(80, 24) && v.text().contains("in:ping")
    });

    // View B resizes its Pane to 100x30 -> View B becomes winner, BOTH receive TerminalResync(100x30).
    let a_resyncs = view_a.resyncs.len();
    let b_resyncs = view_b.resyncs.len();
    client_b.resize_terminal(view_b.sub, size(100, 30));
    view_a.until(&client_a, "View A resynced to 100x30", |v| {
        v.resyncs.len() > a_resyncs && v.size == size(100, 30) && v.text().contains("30 100")
    });
    view_b.until(&client_b, "View B resynced to 100x30", |v| {
        v.resyncs.len() > b_resyncs && v.size == size(100, 30) && v.text().contains("30 100")
    });

    // View B detaches -> remaining View A (80x24) becomes winner and receives TerminalResync(80x24).
    let a_resyncs = view_a.resyncs.len();
    client_b.unsubscribe(view_b.sub);
    view_a.until(&client_a, "View A restored to 80x24 on B detach", |v| {
        v.resyncs.len() > a_resyncs && v.size == size(80, 24)
    });
    wait_for_index_record(&client_a, index_sub, &terminal.id, "index 80x24", |r| {
        r.size == size(80, 24)
    });

    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn palette_from_most_recently_active_client_propagates_to_all_holders() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let query_dir = home.paths().data.join("queries");
    fs::create_dir_all(&query_dir).unwrap();

    let steady = home.start(steady_options(&home));
    let (client_a, _) = home.connect();
    let (client_b, _) = home.connect();
    let project_id = add_project(&client_a, &repo);

    // Reject palettes with more than 256 ANSI entries.
    let bad_palette = TerminalPalette {
        foreground: TerminalRgb { r: 1, g: 2, b: 3 },
        background: TerminalRgb { r: 4, g: 5, b: 6 },
        cursor: None,
        ansi: vec![TerminalRgb { r: 0, g: 0, b: 0 }; 257],
        scheme: TerminalColourScheme::Dark,
    };
    let bad_req = client_a.request(RequestBody::TerminalPalette {
        palette: bad_palette,
    });
    match outcome(&client_a, bad_req) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::InvalidPalette),
        other => panic!("expected InvalidPalette, got {other:?}"),
    }

    let query = "\\033]10;?\\033\\\\\\033]11;?\\033\\\\\\033]4;1;?\\033\\\\\\033[?996n";

    // Terminal 1 has NO View attached at all: queries are answered solely by the holder.
    let t1_script = format!(
        "stty raw -echo; {}; {}; {}; {}; sleep 60",
        wait_file_script(&query_dir, "go1"),
        ask_query_script(&query_dir, query, 'n', "t1-dark"),
        wait_file_script(&query_dir, "go2"),
        ask_query_script(&query_dir, query, 'n', "t1-light"),
    );
    let t1 = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), t1_script],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();

    let dark = palette(
        (0x11, 0x22, 0x33),
        (0x0a, 0x0b, 0x0c),
        (0xaa, 0x10, 0x20),
        TerminalColourScheme::Dark,
    );
    let light = palette(
        (0x21, 0x22, 0x23),
        (0xfa, 0xfb, 0xfc),
        (0xbb, 0x30, 0x40),
        TerminalColourScheme::Light,
    );

    // Client A registers dark palette and reports input activity (even with a client clock skewed
    // 1 hour ahead of Steady); Client B registers light palette without input yet, so A wins.
    let skewed_client_ts = Timestamp::from_unix_millis(1_700_003_600_000).unwrap();
    let req_a = client_a.request(RequestBody::TerminalPalette { palette: dark });
    assert_eq!(
        outcome(&client_a, req_a),
        Outcome::Result(ResponseBody::TerminalPaletteSet)
    );
    let act_a = client_a.request(RequestBody::ViewActivity {
        object: ViewedObject::Page {
            page: Page::Workflows,
        },
        focused: true,
        last_input: skewed_client_ts,
    });
    assert_eq!(
        outcome(&client_a, act_a),
        Outcome::Result(ResponseBody::ViewActivityNoted)
    );
    let req_b = client_b.request(RequestBody::TerminalPalette { palette: light });
    assert_eq!(
        outcome(&client_b, req_b),
        Outcome::Result(ResponseBody::TerminalPaletteSet)
    );

    // Spawn Terminal 2 AFTER Client A is active: it must inherit Client A's dark palette at spawn.
    let t2_script = format!(
        "stty raw -echo; {}; dd bs=1 count=1 >/dev/null 2>&1; touch '{}'; {}; {}; sleep 60",
        ask_query_script(&query_dir, query, 'n', "t2-dark"),
        query_dir.join("got-input").display(),
        wait_file_script(&query_dir, "go2"),
        ask_query_script(&query_dir, query, 'n', "t2-light"),
    );
    let t2 = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id),
            thread_id: None,
            cwd: repo,
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), t2_script],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();

    // Ensure Terminal 1's holder has processed the pushed palette before triggering its query.
    let tmp_view = ViewMirror::attach(&client_a, &t1.id, size(80, 24));
    client_a.unsubscribe(tmp_view.sub);
    fs::write(query_dir.join("go1"), "").unwrap();

    let expected_dark = "\x1b]10;rgb:1111/2222/3333\x1b\\\x1b]11;rgb:0a0a/0b0b/0c0c\x1b\\\x1b]4;1;rgb:aaaa/1010/2020\x1b\\\x1b[?997;1n";
    assert_eq!(wait_for_file(&query_dir, "t1-dark"), expected_dark);
    assert_eq!(wait_for_file(&query_dir, "t2-dark"), expected_dark);

    // Now Client B sends Terminal input at a later Steady clock time -> Client B's light palette
    // must win even though Client A's clock was skewed ahead, AND a repeated ViewActivity from
    // Client A with an unchanged `last_input` must not steal the active palette back.
    home.advance_clock(Duration::from_secs(5));
    let view_b = ViewMirror::attach(&client_b, &t2.id, size(80, 24));
    client_b.terminal_input(view_b.sub, b"k");
    wait_for_file(&query_dir, "got-input");
    let repeat_act_a = client_a.request(RequestBody::ViewActivity {
        object: ViewedObject::Page {
            page: Page::Workflows,
        },
        focused: true,
        last_input: skewed_client_ts,
    });
    assert_eq!(
        outcome(&client_a, repeat_act_a),
        Outcome::Result(ResponseBody::ViewActivityNoted)
    );
    // Nor may a client that only now connects, whose user was last active long ago.
    let (client_c, _) = home.connect();
    let req_c = client_c.request(RequestBody::TerminalPalette {
        palette: palette((1, 1, 1), (2, 2, 2), (3, 3, 3), TerminalColourScheme::Dark),
    });
    assert_eq!(
        outcome(&client_c, req_c),
        Outcome::Result(ResponseBody::TerminalPaletteSet)
    );
    let act_c = client_c.request(RequestBody::ViewActivity {
        object: ViewedObject::Page {
            page: Page::Workflows,
        },
        focused: false,
        last_input: Timestamp::from_unix_millis(1_600_000_000_000).unwrap(),
    });
    assert_eq!(
        outcome(&client_c, act_c),
        Outcome::Result(ResponseBody::ViewActivityNoted)
    );
    // Round-trip a sync attach on both holders to guarantee both processed SetPalette before querying.
    let sync1 = ViewMirror::attach(&client_b, &t1.id, size(80, 24));
    client_b.unsubscribe(sync1.sub);
    let sync2 = ViewMirror::attach(&client_a, &t2.id, size(80, 24));
    client_a.unsubscribe(sync2.sub);

    fs::write(query_dir.join("go2"), "").unwrap();
    let expected_light = "\x1b]10;rgb:2121/2222/2323\x1b\\\x1b]11;rgb:fafa/fbfb/fcfc\x1b\\\x1b]4;1;rgb:bbbb/3030/4040\x1b\\\x1b[?997;2n";
    assert_eq!(wait_for_file(&query_dir, "t1-light"), expected_light);
    assert_eq!(wait_for_file(&query_dir, "t2-light"), expected_light);

    steady.terminals().close(&t1.id).unwrap();
    steady.terminals().close(&t2.id).unwrap();
}

#[test]
fn environment_index_publishes_metadata_counters_and_foreground_program() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let sub_dir = repo.join("nested");
    fs::create_dir_all(&sub_dir).unwrap();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index_sub = client.subscribe_environment_index();

    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    "printf '\\033]0;build logs\\007\\a\\a'
                     printf '\\033]7;file:///named%%20dir\\033\\\\'
                     set -m; cat; set +m
                     printf '\\033]0;\\007'
                     while :; do echo back-in-shell; sleep 0.05; done"
                        .to_owned(),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: None,
        })
        .unwrap();

    let view = ViewMirror::attach(&client, &terminal.id, size(80, 24));

    // Wait for title, OSC 7 cwd, bell_count, output_count, and foreground program `cat`.
    let deadline = Instant::now() + PATIENCE;
    let observed = loop {
        if let Some(rec) = terminal_record_from_index(&client, index_sub, &terminal.id)
            && rec.title.as_deref() == Some("build logs")
            && rec.cwd == "/named dir"
            && rec.bell_count == 2
            && rec.output_count > 0
            && rec
                .foreground_program
                .as_ref()
                .is_some_and(|fg| fg.name == "cat" && !fg.is_shell)
        {
            break rec;
        }
        assert!(
            Instant::now() < deadline,
            "never saw full metadata + cat foreground"
        );
        client.terminal_input(view.sub, b"hello\n");
        let _ = client.events().recv_timeout(Duration::from_millis(50));
    };
    assert_eq!(observed.kind, TerminalKind::Command);
    assert!(!observed.ephemeral);
    assert_eq!(observed.on_exit, TerminalOnExit::Keep);
    assert_eq!(observed.size, size(80, 24));
    assert_eq!(observed.state, TerminalState::Running);

    // Send Ctrl-D to end `cat` -> title clears to None and foreground returns to shell.
    client.terminal_input(view.sub, b"\x04");
    let after_cat = wait_for_index_record(
        &client,
        index_sub,
        &terminal.id,
        "cleared title and shell foreground",
        |r| r.title.is_none() && r.foreground_program.as_ref().is_some_and(|fg| fg.is_shell),
    );
    assert!(after_cat.output_count >= observed.output_count);

    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn ended_terminal_keeps_last_screen_and_restarts_cleanly() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    // As the OS reports it: macOS's temporary directory is behind a symlink.
    let repo = fs::canonicalize(&repo).unwrap();
    let run_file = home.paths().data.join("runs");
    let gate_file = home.paths().data.join("exit-run-1");

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index_sub = client.subscribe_environment_index();

    let script = format!(
        "n=0; [ -f '{r}' ] && n=$(cat '{r}'); n=$((n + 1)); echo \"$n\" > '{r}'
         printf '\\033]0;run-%s\\007\\a' \"$n\"
         echo \"hello-run-$n\"
         if [ \"$n\" -eq 1 ]; then
             while [ ! -e '{g}' ]; do sleep 0.02; done
             exit 7
         fi
         while IFS= read -r line; do echo \"r2:$line\"; done",
        r = run_file.display(),
        g = gate_file.display(),
    );

    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), script],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: None,
        })
        .unwrap();

    wait_for_index_record(&client, index_sub, &terminal.id, "run-1 title", |r| {
        r.title.as_deref() == Some("run-1") && r.bell_count == 1
    });

    // Restarting while still running must be refused with TerminalRunning.
    let while_running = client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.id.clone(),
    });
    match outcome(&client, while_running) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalRunning),
        other => panic!("expected TerminalRunning, got {other:?}"),
    }

    // Let run 1 exit with status 7.
    fs::write(&gate_file, "").unwrap();
    wait_for_index_record(&client, index_sub, &terminal.id, "ended code 7", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::Exited { code: 7 },
            }
    });

    // Restarting Steady while ended must preserve the last screen from the unacknowledged holder.
    drop(client);
    drop(steady);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();

    // The View is on a client of its own, because `outcome` drops the events before the answer.
    let (viewer, _) = home.connect();
    let mut view = ViewMirror::attach(&viewer, &terminal.id, size(80, 24));
    assert!(
        view.text().contains("hello-run-1"),
        "expected last screen after Steady restart, got:\n{}",
        view.text()
    );

    // Restart via `terminal_restart` with explicit dedupe id.
    let dedupe_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c073999".parse().unwrap();
    let restart_req = client.request_with_client_request_id(
        RequestBody::TerminalRestart {
            terminal_id: terminal.id.clone(),
        },
        Some(dedupe_id),
    );
    assert_eq!(
        outcome(&client, restart_req),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );

    // Attached View receives a TerminalResync for the fresh process and sees run 2.
    view.until(&viewer, "resynced run-2 output", |v| {
        !v.resyncs.is_empty() && v.text().contains("hello-run-2")
    });
    assert!(
        !view.text().contains("hello-run-1"),
        "fresh Restart screen should not contain run 1:\n{}",
        view.text()
    );
    let running_again = wait_for_index_record(&client, index_sub, &terminal.id, "run-2", |r| {
        r.state == TerminalState::Running
            && r.title.as_deref() == Some("run-2")
            && r.bell_count == 1
    });
    assert_eq!(running_again.cwd, repo.to_string_lossy());

    // Repeating the same client_request_id is deduped and does NOT start a third run.
    let repeat_req = client.request_with_client_request_id(
        RequestBody::TerminalRestart {
            terminal_id: terminal.id.clone(),
        },
        Some(dedupe_id),
    );
    assert_eq!(
        outcome(&client, repeat_req),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );
    assert_eq!(fs::read_to_string(&run_file).unwrap().trim(), "2");

    viewer.terminal_input(view.sub, b"alive\n");
    view.until(&viewer, "run 2 interactive", |v| {
        v.text().contains("r2:alive")
    });

    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn ephemeral_popup_and_sign_in_terminals_idle_timeout_and_no_persistence() {
    let home = Home::new();
    let workdir = home.paths().data.join("ephemeral-cwd");
    fs::create_dir_all(&workdir).unwrap();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();

    // 1. Popup ephemeral Terminal with NO Project and NO Thread.
    let (popup_ended_tx, popup_ended_rx) = mpsc::channel();
    let popup = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: workdir.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    format!(
                        "printf 'P=%s;T=%s;ID=%s;TP=%s' \"${{STEAD_PROJECT-unset}}\" \"${{STEAD_THREAD-unset}}\" \"${{STEAD_TERMINAL-unset}}\" \"${{TERM_PROGRAM-unset}}\" > '{}'
                         mv '{}' '{}'
                         echo popup-ready; sleep 60",
                        workdir.join("env.tmp").display(),
                        workdir.join("env.tmp").display(),
                        workdir.join("env").display(),
                    ),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: Some(Box::new(move |reason| {
                let _ = popup_ended_tx.send(reason);
            })),
        })
        .unwrap();
    assert!(popup.ephemeral);
    assert!(popup.project_id.is_none());
    assert!(popup.thread_id.is_none());

    let env_line = wait_for_file(&workdir, "env");
    assert_eq!(
        env_line,
        format!("P=unset;T=unset;ID={};TP=stead", popup.id.as_str())
    );

    // An ephemeral Terminal can't be restarted: Steady answers that there is no such Terminal.
    let restart = client.request(RequestBody::TerminalRestart {
        terminal_id: popup.id.clone(),
    });
    match outcome(&client, restart) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::UnknownTerminal),
        other => panic!("expected UnknownTerminal, got {other:?}"),
    }

    // Published to Environment index, never persisted to SQLite `terminals`, never in Open items.
    let popup_rec = wait_for_index_record(&client, index_sub, &popup.id, "popup record", |r| {
        r.ephemeral && r.state == TerminalState::Running
    });
    assert_eq!(popup_rec.kind, TerminalKind::Command);
    let (_, all_records) = client.environment_index(index_sub).unwrap();
    assert!(
        all_records.of_kind("open_items").next().is_none(),
        "ephemeral Terminal must never create an open_items record"
    );

    // Attach a View and advance the clock past 10 minutes: must NOT time out while attached!
    let mut view = ViewMirror::attach(&client, &popup.id, size(80, 24));
    view.until(&client, "popup output", |v| {
        v.text().contains("popup-ready")
    });
    home.advance_clock(EPHEMERAL_IDLE_TIMEOUT + Duration::from_secs(60));
    thread::sleep(Duration::from_millis(150));
    assert!(
        popup_ended_rx.try_recv().is_err(),
        "attached ephemeral Terminal must not time out"
    );

    // Detach the View: stays alive for 9 minutes, then ends at 10 minutes with IdleTimeout.
    client.unsubscribe(view.sub);
    wait_for_unsubscribed(&client, view.sub);
    assert!(
        steady.terminals().sync_runner(&popup.id),
        "popup runner must handle detach"
    );
    home.advance_clock(Duration::from_secs(9 * 60));
    thread::sleep(Duration::from_millis(150));
    assert!(
        popup_ended_rx.try_recv().is_err(),
        "ephemeral Terminal must not time out before 10 minutes"
    );
    home.advance_clock(Duration::from_secs(60));
    let reason = popup_ended_rx
        .recv_timeout(PATIENCE)
        .expect("ephemeral Terminal must time out after 10 minutes detached");
    assert_eq!(reason, TerminalEndReason::IdleTimeout);
    wait_for_index_record_absent(&client, index_sub, &popup.id, "timed-out popup deleted");

    // 2. Sign-in ephemeral Terminal: ends immediately when its program exits and invokes on_ended.
    let (signin_ended_tx, signin_ended_rx) = mpsc::channel();
    let signin_gate = workdir.join("signin-done");
    let signin = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: workdir.clone(),
            kind: TerminalKind::SignIn,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    format!(
                        "echo signing-in; {}; exit 0",
                        wait_file_script(&workdir, "signin-done")
                    ),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: Some(Box::new(move |reason| {
                let _ = signin_ended_tx.send(reason);
            })),
        })
        .unwrap();
    let signin_rec = wait_for_index_record(&client, index_sub, &signin.id, "sign_in record", |r| {
        r.kind == TerminalKind::SignIn && r.ephemeral
    });
    assert!(signin_rec.project_id.is_none());
    fs::write(&signin_gate, "").unwrap();
    let signin_reason = signin_ended_rx
        .recv_timeout(PATIENCE)
        .expect("sign_in on_ended callback");
    assert_eq!(signin_reason, TerminalEndReason::Exited { code: 0 });
    wait_for_index_record_absent(&client, index_sub, &signin.id, "exited sign_in deleted");

    // 3. Never-attached ephemeral Terminal also ends after 10 minutes, and an active ephemeral
    // Terminal does NOT survive a Steady restart.
    let (never_attached_tx, never_attached_rx) = mpsc::channel();
    let never_attached = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: workdir.clone(),
            kind: TerminalKind::SignIn,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "sleep 60".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: Some(Box::new(move |reason| {
                let _ = never_attached_tx.send(reason);
            })),
        })
        .unwrap();
    home.advance_clock(EPHEMERAL_IDLE_TIMEOUT);
    assert_eq!(
        never_attached_rx
            .recv_timeout(PATIENCE)
            .expect("never-attached ephemeral idle timeout"),
        TerminalEndReason::IdleTimeout
    );
    wait_for_index_record_absent(
        &client,
        index_sub,
        &never_attached.id,
        "never-attached sign_in deleted",
    );

    // Spawn one more ephemeral Terminal and stop Steady: it must not persist across restart.
    let transient = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: workdir,
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "sleep 60".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();
    drop(client);
    drop(steady);

    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index_sub = client.subscribe_environment_index();
    wait_for_index_record_absent(
        &client,
        index_sub,
        &transient.id,
        "ephemeral gone on restart",
    );
    assert!(home.holder_sockets().is_empty());
}

#[test]
fn slow_terminal_client_resyncs_through_real_steady() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let gate_dir = home.paths().data.join("slow");
    fs::create_dir_all(&gate_dir).unwrap();

    let mut options = steady_options(&home);
    options.dead_after = Duration::from_secs(3600);
    let steady = home.start(options);
    let (setup_client, _) = home.connect();
    let project_id = add_project(&setup_client, &repo);
    drop(setup_client);

    // Emit ~8 MiB (> 4 MiB outbound queue limit) once triggered, then print a marker line.
    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id),
            thread_id: None,
            cwd: repo,
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec![
                    "-c".to_owned(),
                    format!(
                        "echo ready; {}; head -c 8000000 /dev/zero | tr '\\0' x; printf '\\nFINAL_MARKER\\n'; touch '{}'; sleep 60",
                        wait_file_script(&gate_dir, "go"),
                        gate_dir.join("done").display()
                    ),
                ],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: Some(size(80, 24)),
            placement: None,
            on_ended: None,
        })
        .unwrap();

    // Connect a raw hand-driven client that stops reading during the burst.
    let mut stream = UnixStream::connect(home.paths().socket()).unwrap();
    set_read_timeout(&stream, Some(PATIENCE)).unwrap();
    let mut decoder = length_prefixed::Decoder::new();
    let send = |stream: &mut UnixStream, frame: ControlFrame| {
        stream
            .write_all(&length_prefixed::encode(&Frame::Control(frame)).unwrap())
            .unwrap();
    };
    let next_frame =
        |stream: &mut UnixStream, decoder: &mut length_prefixed::Decoder| -> io::Result<Frame> {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if let Some(frame) = decoder.next_frame().unwrap() {
                    return Ok(frame);
                }
                let n = stream.read(&mut buf)?;
                assert!(n > 0, "unexpected EOF from Steady");
                decoder.push(&buf[..n]);
            }
        };

    send(
        &mut stream,
        ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            capabilities: Capabilities::new(),
            client_kind: ClientKind::Stead,
            auth: Auth::Local,
        }),
    );
    assert!(matches!(
        next_frame(&mut stream, &mut decoder).unwrap(),
        Frame::Control(ControlFrame::ServerHello(_))
    ));
    assert!(matches!(
        next_frame(&mut stream, &mut decoder).unwrap(),
        Frame::Control(ControlFrame::Welcome { device_id: None })
    ));
    send(
        &mut stream,
        ControlFrame::Request(Request {
            id: 1,
            client_request_id: None,
            body: RequestBody::Subscribe {
                subscription_id: 1,
                stream: Stream::Terminal {
                    terminal_id: terminal.id.clone(),
                    size: size(80, 24),
                },
            },
        }),
    );
    let mut snapshot_remaining = match next_frame(&mut stream, &mut decoder).unwrap() {
        Frame::Control(ControlFrame::Response(Response {
            id: 1,
            outcome: Outcome::Result(ResponseBody::TerminalAttached { snapshot_len, .. }),
        })) => snapshot_len as usize,
        other => panic!("expected TerminalAttached response, got {other:?}"),
    };

    // Trigger the burst while NOT reading from the socket.
    fs::write(gate_dir.join("go"), "").unwrap();
    wait_for_file(&gate_dir, "done");
    thread::sleep(Duration::from_millis(200));

    // Now drain frames until we observe both a TerminalResync and FINAL_MARKER on the mirror.
    let mut saw_resync = false;
    let initial_size = size(80, 24);
    let mut parser = vt100::Parser::new(initial_size.rows, initial_size.columns, 1000);
    let mut snapshot_buf = Vec::new();
    let mut snapshot_size = initial_size;
    let deadline = Instant::now() + PATIENCE;
    while !parser.screen().contents().contains("FINAL_MARKER") {
        assert!(
            Instant::now() < deadline,
            "never saw FINAL_MARKER; saw_resync={saw_resync}, screen:\n{}",
            parser.screen().contents()
        );
        match next_frame(&mut stream, &mut decoder).unwrap() {
            Frame::Control(ControlFrame::TerminalResync(resync)) => {
                saw_resync = true;
                snapshot_size = resync.size;
                snapshot_remaining = resync.snapshot_len as usize;
                snapshot_buf.clear();
                if snapshot_remaining == 0 {
                    parser = vt100::Parser::new(resync.size.rows, resync.size.columns, 1000);
                }
            }
            Frame::Stream { bytes, .. } => {
                if snapshot_remaining > 0 {
                    let take = snapshot_remaining.min(bytes.len());
                    snapshot_buf.extend_from_slice(&bytes[..take]);
                    snapshot_remaining -= take;
                    if snapshot_remaining == 0 {
                        parser =
                            vt100::Parser::new(snapshot_size.rows, snapshot_size.columns, 1000);
                        parser.process(&snapshot_buf);
                        snapshot_buf.clear();
                        if take < bytes.len() {
                            parser.process(&bytes[take..]);
                        }
                    }
                } else {
                    parser.process(&bytes);
                }
            }
            _ => {}
        }
    }
    assert!(
        saw_resync,
        "expected a TerminalResync when slow client fell behind"
    );

    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn signaled_exit_on_exit_close_and_project_delete_clean_up_terminals() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index_sub = client.subscribe_environment_index();

    // 1. Signaled exit records TerminalEndReason::Signaled.
    let signaled = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "kill -TERM $$".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();
    wait_for_index_record(&client, index_sub, &signaled.id, "signaled SIGTERM", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::Signaled {
                    signal: libc::SIGTERM,
                },
            }
    });

    // 2. Non-ephemeral `on_exit: Close` removes itself and stops its holder on exit.
    let one_shot = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: repo.clone(),
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "echo done; exit 0".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();
    wait_for_index_record_absent(&client, index_sub, &one_shot.id, "on_exit Close removed");

    // 3. Deleting the Project stops and cleans up remaining owned Terminals and their holders.
    let survivor = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: Some(project_id.clone()),
            thread_id: None,
            cwd: repo,
            kind: TerminalKind::Command,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), "sleep 60".to_owned()],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: false,
            on_exit: TerminalOnExit::Keep,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap();
    wait_for_index_record(&client, index_sub, &survivor.id, "survivor running", |r| {
        r.state == TerminalState::Running
    });

    let delete_req = client.request(RequestBody::ProjectDelete {
        project_id,
        confirm: true,
    });
    assert!(matches!(
        outcome(&client, delete_req),
        Outcome::Result(ResponseBody::ProjectDeleted { .. })
    ));
    wait_for_index_record_absent(
        &client,
        index_sub,
        &signaled.id,
        "signaled removed with project",
    );
    wait_for_index_record_absent(
        &client,
        index_sub,
        &survivor.id,
        "survivor removed with project",
    );
    wait_for("all project Terminal holders stopped", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

/// A Terminal that runs `script` with `sh`, and stays when it ends.
fn command(project_id: &ProjectId, cwd: &Path, script: &str) -> SpawnTerminal {
    SpawnTerminal {
        project_id: Some(project_id.clone()),
        thread_id: None,
        cwd: cwd.to_owned(),
        kind: TerminalKind::Command,
        command: TerminalCommand::Exec {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env_remove: Vec::new(),
            env: BTreeMap::new(),
        },
        ephemeral: false,
        on_exit: TerminalOnExit::Keep,
        size: Some(size(80, 24)),
        placement: None,
        on_ended: None,
    }
}

/// The database of a Steady that isn't running, or is.
fn open_database(home: &Home) -> Database {
    Database::open(
        &home.paths().database(),
        &home.paths().progress_note(),
        MIGRATIONS,
        Timestamp::from_unix_millis(1_700_000_000_000).unwrap(),
        |_| {},
    )
    .unwrap()
}

/// The holders registered for a Terminal.
fn registered(home: &Home, terminal_id: &TerminalId) -> Vec<Holder> {
    open_database(home)
        .read(|connection| holders::of_terminal(connection, terminal_id))
        .unwrap()
}

/// Starts a PTY holder that sleeps and registers it for `terminal_id`, as a Steady that crashed
/// would have left it.
fn leave_holder(home: &Home, id: &str, terminal_id: &TerminalId) -> HolderPaths {
    let id = HolderId::new(id).unwrap();
    let paths = HolderPaths::from_dirs(&home.paths().runtime, &home.paths().state, &id);
    let row = Holder {
        id: id.clone(),
        kind: HolderKind::Pty,
        owner: HolderOwner::Terminal(terminal_id.clone()),
        paths: paths.clone(),
        pid: None,
        protocol_version: None,
        state: HolderState::Spawning,
        cursor: 0,
    };
    open_database(home)
        .write(move |tx| holders::insert(tx, &row))
        .unwrap();
    let spec = SpawnSpec::new("/bin/sh", &home.paths().data)
        .args(["-c", "sleep 60"])
        .pty(PtySize {
            columns: size(80, 24).columns,
            rows: size(80, 24).rows,
        });
    let binary = env!("CARGO_BIN_EXE_steady");
    let request = HolderSpawnRequest::new(binary, id, paths.clone(), spec);
    let (client, _) = HolderClient::spawn(&request).unwrap();
    client.close();
    assert!(paths.socket.exists());
    paths
}

#[test]
fn holders_that_a_crash_left_without_a_terminal_are_ended_on_recovery() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let kept = steady
        .terminals()
        .spawn(command(&project_id, &repo, "echo kept; sleep 60"))
        .unwrap();

    // The holder of an ephemeral Terminal is registered too, so that a crash can't orphan it.
    let popup = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            ephemeral: true,
            ..command(&project_id, &repo, "sleep 60")
        })
        .unwrap();
    assert_eq!(registered(&home, &popup.id).len(), 1);
    steady.terminals().close(&popup.id).unwrap();
    assert_eq!(registered(&home, &popup.id), []);
    drop(client);
    drop(steady);

    // A popup's holder, and one that a Restart was starting when Steady crashed.
    let popup_holder = leave_holder(&home, "01HOLD000000000000000POPUP", &popup.id);
    let restart_holder = leave_holder(&home, "01HOLD0000000000000RESTART", &kept.id);

    let steady = home.start(steady_options(&home));
    wait_for("the popup's holder to end", || {
        (!popup_holder.socket.exists()).then_some(())
    });
    wait_for("the abandoned Restart's holder to end", || {
        (!restart_holder.socket.exists()).then_some(())
    });
    wait_for("their rows to go", || {
        (registered(&home, &popup.id).is_empty() && registered(&home, &kept.id).len() == 1)
            .then_some(())
    });
    let (client, _) = home.connect();
    let view = ViewMirror::attach(&client, &kept.id, size(80, 24));
    assert!(view.text().contains("kept"), "{}", view.text());
    steady.terminals().close(&kept.id).unwrap();
}

/// Stands in for a holder on `socket`. It answers its nth connection with `answers[n]`, and has
/// ended by the connection after the last of them. Returns how many connections it has taken.
fn stand_in_for_holder(socket: &Path, answers: Vec<HolderMessage>) -> Arc<AtomicUsize> {
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let listener = UnixListener::bind(socket).unwrap();
    let socket = socket.to_owned();
    let connections = Arc::new(AtomicUsize::new(0));
    let taken = Arc::clone(&connections);
    thread::spawn(move || {
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            taken.fetch_add(1, Ordering::SeqCst);
            // The `Hello`.
            let _ = stream.read(&mut [0; 4096]).unwrap();
            stream
                .write_all(&holder_protocol::encode(&answer).unwrap())
                .unwrap();
        }
        let last = listener.accept().unwrap();
        fs::remove_file(&socket).unwrap();
        drop((listener, last));
    });
    connections
}

/// Registers a holder that no Terminal uses and stands in for it, as [`stand_in_for_holder`]
/// does.
fn leave_stand_in_holder(
    home: &Home,
    id: &str,
    answers: Vec<HolderMessage>,
) -> (HolderId, Arc<AtomicUsize>) {
    let id = HolderId::new(id).unwrap();
    let paths = HolderPaths::from_dirs(&home.paths().runtime, &home.paths().state, &id);
    let connections = stand_in_for_holder(&paths.socket, answers);
    let row = Holder {
        id: id.clone(),
        kind: HolderKind::Pty,
        owner: HolderOwner::Terminal(TerminalId::new("01TERM000000000000000GONE0")),
        paths: paths.clone(),
        pid: None,
        protocol_version: Some(PROTOCOL_VERSION),
        state: HolderState::Running,
        cursor: 0,
    };
    open_database(home)
        .write(move |tx| holders::insert(tx, &row))
        .unwrap();
    (id, connections)
}

#[test]
fn a_holder_that_cannot_be_stopped_is_tried_again_unless_it_rejects_steady() {
    let home = Home::new();
    // It makes the database that the holders are registered in.
    drop(home.start(steady_options(&home)));
    let rejected = HolderMessage::Rejected {
        protocol_version: PROTOCOL_VERSION + 1,
        reason: "unsupported protocol version".to_owned(),
    };
    // Twice, so that a retry of the rejecting one would have come before its second retry.
    let (rejecting, rejecting_connections) = leave_stand_in_holder(
        &home,
        "01HOLD00000000000REJECTING",
        vec![rejected.clone(), rejected],
    );
    // `LinkQueued` is no answer to a `Hello`, so each of these connections fails.
    let (failing, _) = leave_stand_in_holder(
        &home,
        "01HOLD000000000000FAILING0",
        vec![HolderMessage::LinkQueued, HolderMessage::LinkQueued],
    );

    let _steady = home.start(steady_options(&home));

    let holder = |id: &HolderId| {
        open_database(&home)
            .read(|connection| holders::get(connection, id))
            .unwrap()
    };
    wait_for("the failing holder's row to go", || {
        holder(&failing).is_none().then_some(())
    });
    assert_eq!(rejecting_connections.load(Ordering::SeqCst), 1);
    assert!(holder(&rejecting).is_some());
}

#[test]
fn a_terminal_whose_holder_steady_can_speak_to_again_is_attachable_again() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let terminal = steady
        .terminals()
        .spawn(command(&project_id, &repo, "echo still-here; sleep 60"))
        .unwrap();
    drop(client);
    drop(steady);

    // Another version of Steady couldn't speak to the holder.
    mark_incompatible(&home, &terminal.id);

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    wait_for_index_record(&client, index, &terminal.id, "attachable", |r| r.attachable);
    let view = ViewMirror::attach(&client, &terminal.id, size(80, 24));
    assert!(view.text().contains("still-here"), "{}", view.text());
    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn a_terminal_goes_on_when_the_connection_to_its_holder_drops() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();
    let terminal = steady
        .terminals()
        .spawn(command(
            &project_id,
            &repo,
            "echo ready; while IFS= read -r line; do echo \"got:$line\"; done",
        ))
        .unwrap();
    let mut view = ViewMirror::attach(&client, &terminal.id, size(80, 24));
    view.until(&client, "ready", |v| v.text().contains("ready"));

    // A holder keeps one Steady connection, and closes it when a newer one comes.
    let sockets = home.holder_sockets();
    assert_eq!(sockets.len(), 1);
    HolderClient::connect(&sockets[0]).unwrap().close();

    view.until(&client, "a resync", |v| !v.resyncs.is_empty());
    client.terminal_input(view.sub, b"more\n");
    view.until(&client, "its echo", |v| v.text().contains("got:more"));
    let record = terminal_record_from_index(&client, index, &terminal.id).unwrap();
    assert_eq!(record.state, TerminalState::Running);
    assert_eq!(home.holder_sockets(), sockets);
    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn an_attach_is_answered_at_the_size_it_asks_for() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let terminal = steady
        .terminals()
        .spawn(command(&project_id, &repo, "sleep 60"))
        .unwrap();
    let first = ViewMirror::attach(&client, &terminal.id, size(80, 24));
    for round in 0..20 {
        // Snapshots for these are still under way when the attach comes.
        client.resize_terminal(first.sub, size(90 + round, 24));
        client.resize_terminal(first.sub, size(90 + round, 30));
        let asked = size(120 + round, 40);
        let view = ViewMirror::attach(&client, &terminal.id, asked);
        assert_eq!(view.size, asked, "round {round}");
        client.unsubscribe(view.sub);
    }
    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn an_ephemeral_terminal_ends_after_the_client_that_showed_it_is_gone() {
    let home = Home::new();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let (ended, reason) = mpsc::channel();
    let popup = steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            ephemeral: true,
            on_ended: Some(Box::new(move |reason| ended.send(reason).unwrap())),
            ..command(&ProjectId::new("none"), &home.paths().data, "sleep 60")
        })
        .unwrap();
    ViewMirror::attach(&client, &popup.id, size(80, 24));

    // The client crashes without detaching its View.
    drop(client);
    wait_for("the timeout", || {
        // The time without a View only starts once Steady notices.
        home.advance_clock(EPHEMERAL_IDLE_TIMEOUT);
        reason.recv_timeout(Duration::from_millis(100)).ok()
    });
}

#[test]
fn a_terminal_whose_holder_died_restarts_at_the_size_of_its_view() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();
    let terminal = steady
        .terminals()
        .spawn(command(&project_id, &repo, "stty size; sleep 60"))
        .unwrap();
    // The View is on a client of its own, because `outcome` drops the events before the answer.
    let (viewer, _) = home.connect();
    let mut view = ViewMirror::attach(&viewer, &terminal.id, size(80, 24));

    let holder = registered(&home, &terminal.id).pop().unwrap();
    let killed = Command::new("kill")
        .args(["-9", &holder.pid.unwrap().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    wait_for_index_record(&client, index, &terminal.id, "the loss", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            }
    });

    // Its View is still attached, and is resized meanwhile.
    viewer.resize_terminal(view.sub, size(101, 31));
    // Once this is answered, Steady has the resize too.
    let ping = viewer.request(RequestBody::Ping);
    assert_eq!(outcome(&viewer, ping), Outcome::Result(ResponseBody::Pong));
    let restart = client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.id.clone(),
    });
    assert_eq!(
        outcome(&client, restart),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );
    view.until(&viewer, "the new program", |v| {
        v.size == size(101, 31) && v.text().contains("31 101")
    });
    assert_eq!(registered(&home, &terminal.id).len(), 1);
    steady.terminals().close(&terminal.id).unwrap();
}

#[test]
fn a_restart_that_cannot_start_the_program_leaves_the_terminal_ended() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let program = home.paths().data.join("program");
    write_script(&program, "echo ran; exit 0");
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();
    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            command: TerminalCommand::Exec {
                program: program.clone(),
                args: Vec::new(),
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ..command(&project_id, &repo, "")
        })
        .unwrap();
    let ended = TerminalState::Ended {
        reason: TerminalEndReason::Exited { code: 0 },
    };
    wait_for_index_record(&client, index, &terminal.id, "the exit", |r| {
        r.state == ended
    });
    let restart = || {
        let request = client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.id.clone(),
        });
        outcome(&client, request)
    };

    fs::remove_file(&program).unwrap();
    match restart() {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalSpawnFailed),
        other => panic!("expected TerminalSpawnFailed, got {other:?}"),
    }
    let record = terminal_record_from_index(&client, index, &terminal.id).unwrap();
    assert_eq!(record.state, ended);
    // The View is on a client of its own, because `outcome` drops the events before the answer.
    let (viewer, _) = home.connect();
    let mut view = ViewMirror::attach(&viewer, &terminal.id, size(80, 24));

    // Once the program is back, so is the Terminal.
    write_script(&program, "echo ran again; sleep 60");
    assert_eq!(restart(), Outcome::Result(ResponseBody::TerminalRestarted));
    view.until(&viewer, "the new program", |v| {
        v.text().contains("ran again")
    });
    steady.terminals().close(&terminal.id).unwrap();
    wait_for("every holder to end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn an_exit_while_steady_is_down_is_taken_in_on_recovery() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let gate = home.paths().data.join("gate");
    fs::create_dir_all(&gate).unwrap();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let script = |code: u8| {
        let wait = wait_file_script(&gate, "go");
        format!(
            "{wait}; echo last words; touch '{}/{code}'; exit {code}",
            gate.display()
        )
    };
    let kept = steady
        .terminals()
        .spawn(command(&project_id, &repo, &script(3)))
        .unwrap();
    let one_shot = steady
        .terminals()
        .spawn(SpawnTerminal {
            on_exit: TerminalOnExit::Close,
            ..command(&project_id, &repo, &script(4))
        })
        .unwrap();
    drop(client);
    drop(steady);
    fs::write(gate.join("go"), "").unwrap();
    wait_for_file(&gate, "3");
    wait_for_file(&gate, "4");

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    wait_for_index_record(&client, index, &kept.id, "the exit", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::Exited { code: 3 },
            }
    });
    let view = ViewMirror::attach(&client, &kept.id, size(80, 24));
    assert!(view.text().contains("last words"), "{}", view.text());
    wait_for_index_record_absent(&client, index, &one_shot.id, "the one-shot to close");
    steady.terminals().close(&kept.id).unwrap();
    wait_for("every holder to end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn a_terminal_whose_project_is_deleted_while_it_starts_leaves_nothing_behind() {
    let home = Home::new();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    for round in 0..8 {
        let repo = home.paths().data.join(format!("repo-{round}"));
        init_git_repo(&repo);
        let project_id = add_project(&client, &repo);
        thread::scope(|scope| {
            let spawning = scope.spawn(|| {
                // It ignores SIGHUP, as a program does that started before anyone could end it.
                let script = "trap '' HUP; sleep 1";
                steady
                    .terminals()
                    .spawn(command(&project_id, &repo, script))
            });
            thread::sleep(Duration::from_millis(4 * round));
            let delete = client.request(RequestBody::ProjectDelete {
                project_id: project_id.clone(),
                confirm: true,
            });
            assert!(matches!(
                outcome(&client, delete),
                Outcome::Result(ResponseBody::ProjectDeleted { .. })
            ));
            // Whether it came first or not, its Project is gone.
            let _ = spawning.join().unwrap();
        });
    }
    wait_for_or(
        || (home.holder_sockets().is_empty() && home.spools().is_empty()).then_some(()),
        || {
            let rows = open_database(&home).read(holders::abandoned_by_terminals);
            format!(
                "every holder to end never came; sockets: {:?}; spools: {:?}; rows: {rows:?}",
                home.holder_sockets(),
                home.spools(),
            )
        },
    );
    wait_for("their rows to go", || {
        let left = open_database(&home).read(holders::abandoned_by_terminals);
        left.unwrap().is_empty().then_some(())
    });
}

/// Sets a Terminal and its holder to what a Steady leaves that couldn't speak to the holder.
fn mark_incompatible(home: &Home, terminal_id: &TerminalId) {
    let terminal_id = terminal_id.clone();
    open_database(home)
        .write(move |tx| {
            let mut stored = db_terminals::get(tx, &terminal_id)?.unwrap();
            stored.attachable = false;
            let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
            db_terminals::update_live(tx, &stored, now)?;
            let holder_id = stored.holder_id.unwrap();
            holders::incompatible(tx, &holder_id, Some(PROTOCOL_VERSION + 1))
        })
        .unwrap();
}

#[test]
fn an_ended_terminal_restarts_and_closes_after_its_holder_was_incompatible() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();
    let exited = |record: &TerminalRecord| {
        let reason = TerminalEndReason::Exited { code: 3 };
        record.state == TerminalState::Ended { reason }
    };
    let [restarted, closed] = [(); 2].map(|()| {
        let terminal = steady
            .terminals()
            .spawn(command(&project_id, &repo, "echo last words; exit 3"))
            .unwrap();
        wait_for_index_record(&client, index, &terminal.id, "the exit", exited);
        terminal.id
    });
    drop(client);
    drop(steady);
    mark_incompatible(&home, &restarted);
    mark_incompatible(&home, &closed);

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    for id in [&restarted, &closed] {
        assert_eq!(registered(&home, id)[0].state, HolderState::Exited);
        let view = ViewMirror::attach(&client, id, size(80, 24));
        assert!(view.text().contains("last words"), "{}", view.text());
    }
    let restart = client.request(RequestBody::TerminalRestart {
        terminal_id: restarted.clone(),
    });
    assert_eq!(
        outcome(&client, restart),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );

    // Closing the other must not wait for an exit that came long ago.
    let (done, is_done) = mpsc::channel();
    let terminals = Arc::clone(steady.terminals());
    thread::spawn(move || done.send(terminals.close(&closed)));
    assert_eq!(is_done.recv_timeout(PATIENCE), Ok(Ok(true)));
    steady.terminals().close(&restarted).unwrap();
    wait_for("every holder to end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

/// A holder that a test plays itself, for what a real one does only by chance.
struct ScriptedHolder {
    listener: UnixListener,
}

/// Steady's connection to a [`ScriptedHolder`].
struct ScriptedConnection {
    stream: UnixStream,
    decoder: holder_protocol::Decoder<ClientMessage>,
}

impl ScriptedHolder {
    /// Registers a running Terminal of 80 by 24 that this holds. Steady must not be running.
    fn register(home: &Home, project_id: &ProjectId, terminal_id: &TerminalId) -> Self {
        Self::register_with_on_exit(home, project_id, terminal_id, TerminalOnExit::Keep)
    }

    /// Registers a running Terminal of 80 by 24 with `on_exit` that this holds. Steady must not
    /// be running.
    fn register_with_on_exit(
        home: &Home,
        project_id: &ProjectId,
        terminal_id: &TerminalId,
        on_exit: TerminalOnExit,
    ) -> Self {
        let id = HolderId::new("01HOLD00000000000SCRIPTED0").unwrap();
        let paths = HolderPaths::from_dirs(&home.paths().runtime, &home.paths().state, &id);
        fs::create_dir_all(paths.socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let cwd = home.paths().data.to_string_lossy().into_owned();
        let stored = StoredTerminal {
            id: terminal_id.clone(),
            project_id: project_id.clone(),
            thread_id: None,
            kind: TerminalKind::Shell,
            on_exit,
            launch_cwd: cwd.clone(),
            command: TerminalCommand::Shell,
            title: None,
            cwd,
            foreground_program: None,
            size: size(80, 24),
            state: TerminalState::Running,
            attachable: true,
            bell_count: 0,
            output_count: 0,
            holder_id: Some(id.clone()),
            input_file: None,
        };
        let holder = Holder {
            id,
            kind: HolderKind::Pty,
            owner: HolderOwner::Terminal(terminal_id.clone()),
            paths,
            pid: None,
            protocol_version: Some(PROTOCOL_VERSION),
            state: HolderState::Running,
            cursor: 0,
        };
        open_database(home)
            .write(move |tx| {
                holders::insert(tx, &holder)?;
                let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
                db_terminals::create(tx, &stored, now)
            })
            .unwrap();
        Self { listener }
    }

    /// Takes Steady's next connection, up to its `Hello`.
    fn accept(&self) -> ScriptedConnection {
        let (stream, _) = self.listener.accept().unwrap();
        let mut connection = ScriptedConnection {
            stream,
            decoder: holder_protocol::Decoder::new(),
        };
        let hello = connection.next();
        assert!(matches!(hello, Some(ClientMessage::Hello { .. })));
        connection
    }
}

impl ScriptedConnection {
    fn send(&mut self, message: &HolderMessage) {
        // Steady may have gone.
        let _ = self
            .stream
            .write_all(&holder_protocol::encode(message).unwrap());
    }

    fn welcome(&mut self) {
        self.send(&HolderMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        });
    }

    fn snapshot(&mut self, size: PtySize, resync: bool, answers: u64) {
        self.send(&HolderMessage::Snapshot {
            size,
            resync,
            more: false,
            answers,
            bytes: format!("{} wide", size.columns).into_bytes(),
        });
    }

    /// Steady's next message, or `None` once it has closed the connection.
    fn next(&mut self) -> Option<ClientMessage> {
        let mut buf = [0; 4096];
        loop {
            if let Some(message) = self.decoder.next_message().unwrap() {
                return Some(message);
            }
            match self.stream.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(read) => self.decoder.push(&buf[..read]),
            }
        }
    }
}

/// A home with a Project in it, and no Steady running.
fn home_with_project() -> (Home, ProjectId) {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    drop(client);
    drop(steady);
    (home, project_id)
}

#[test]
fn a_snapshot_nobody_asked_for_does_not_answer_an_attach() {
    let (home, project_id) = home_with_project();
    let terminal_id = TerminalId::new("01TERM00000000000SCRIPTED0");
    let holder = ScriptedHolder::register(&home, &project_id, &terminal_id);
    thread::spawn(move || {
        let mut steady = holder.accept();
        steady.welcome();
        let mut now = PtySize::new(80, 24).unwrap();
        let mut answered = 0;
        while let Some(message) = steady.next() {
            match message {
                ClientMessage::Attach { request } => {
                    steady.snapshot(now, false, request);
                    answered = request;
                }
                ClientMessage::Resize { size, request } => {
                    // Steady had read too slowly, so this one was on its way already.
                    steady.snapshot(now, true, answered);
                    // If that passed for the answer, Steady would act on it before this one.
                    thread::sleep(Duration::from_millis(50));
                    steady.snapshot(size, true, request);
                    (now, answered) = (size, request);
                }
                _ => {}
            }
        }
    });

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let mut first = ViewMirror::attach(&client, &terminal_id, size(80, 24));
    for asked in [size(120, 40), size(100, 30), size(90, 20)] {
        let view = ViewMirror::attach(&client, &terminal_id, asked);
        assert_eq!(view.size, asked);
        assert!(view.text().contains(&format!("{} wide", asked.columns)));
    }
    // The View that was attached already starts over from each of them.
    first.until(&client, "the last size", |view| view.size == size(90, 20));
    drop(client);
    drop(steady);
}

#[test]
fn attaching_while_steady_loses_touch_with_the_holder_says_it_is_not_attachable() {
    let (home, project_id) = home_with_project();
    let terminal_id = TerminalId::new("01TERM00000000000SCRIPTED0");
    let holder = ScriptedHolder::register(&home, &project_id, &terminal_id);
    let (connecting, is_connecting) = mpsc::channel();
    let (attaching, is_attaching) = mpsc::channel();
    let played = thread::spawn(move || {
        let mut first = holder.accept();
        first.welcome();
        assert!(first.next().is_some());
        drop(first);
        let mut second = holder.accept();
        connecting.send(()).unwrap();
        is_attaching.recv().unwrap();
        // Another program took the holder's place, say.
        second.send(&HolderMessage::Rejected {
            protocol_version: PROTOCOL_VERSION + 1,
            reason: "another version".to_owned(),
        });
        holder
    });

    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    is_connecting.recv_timeout(PATIENCE).unwrap();
    let attach = client.attach_terminal(terminal_id.clone(), size(80, 24));
    // Until it waits for the runner. If this is too short, it finds the Terminal marked already.
    thread::sleep(Duration::from_millis(200));
    attaching.send(()).unwrap();
    let error = loop {
        if let ClientEvent::SubscribeFailed {
            subscription_id,
            error,
        } = next_event(&client)
            && subscription_id == attach
        {
            break error;
        }
    };
    assert_eq!(error.code, ErrorCode::TerminalNotAttachable);
    drop(played.join().unwrap());
}

#[test]
fn attach_precedes_read_from_on_start_and_reconnect() {
    let (home, project_id) = home_with_project();
    let terminal_id = TerminalId::new("01TERM00000000000SCRIPTED0");
    let holder = ScriptedHolder::register_with_on_exit(
        &home,
        &project_id,
        &terminal_id,
        TerminalOnExit::Close,
    );
    let (attached_tx, attached_rx) = mpsc::channel();
    let played = thread::spawn(move || {
        let pty_size = PtySize::new(80, 24).unwrap();
        let mut first = holder.accept();
        first.welcome();
        // On initial start/recovery, Attach must arrive before ReadFrom so an already-exited
        // holder holds Record::Exit behind the snapshot.
        let req1 = match first.next() {
            Some(ClientMessage::Attach { request }) => request,
            other => panic!("expected Attach before ReadFrom on start, got {other:?}"),
        };
        assert_eq!(first.next(), Some(ClientMessage::ReadFrom { cursor: 0 }));
        first.snapshot(pty_size, true, req1);
        // Steady handles this after the snapshot, so the title shows that it has.
        first.send(&HolderMessage::TerminalReport(TerminalReport::Title(
            "snapshot sent".to_owned(),
        )));

        let req2 = match first.next() {
            Some(ClientMessage::Attach { request }) => request,
            other => panic!("expected Attach for View, got {other:?}"),
        };
        first.snapshot(pty_size, false, req2);
        attached_rx.recv().unwrap();
        // Drop the connection to force PtyRunner::reconnect().
        drop(first);

        let mut second = holder.accept();
        second.welcome();
        // On reconnect, Attach/Resize must likewise precede ReadFrom.
        let req3 = match second.next() {
            Some(ClientMessage::Attach { request }) => request,
            other => panic!("expected Attach before ReadFrom on reconnect, got {other:?}"),
        };
        assert_eq!(second.next(), Some(ClientMessage::ReadFrom { cursor: 0 }));
        // Deliver the final snapshot followed immediately by Exit, as a real holder does once
        // Attach precedes ReadFrom.
        second.send(&HolderMessage::Snapshot {
            size: pty_size,
            resync: true,
            more: false,
            answers: req3,
            bytes: b"final screen".to_vec(),
        });
        second.send(&HolderMessage::Record(SpooledRecord {
            seq: 1,
            record: Record::Exit {
                status: ExitStatus::Code(0),
            },
        }));
        assert_eq!(second.next(), Some(ClientMessage::Acknowledge { seq: 1 }));
        drop(second);
        holder
    });

    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    // An attach that came before the first snapshot would be answered from it, with no
    // `Attach` of its own.
    wait_for_index_record(
        &client,
        index,
        &terminal_id,
        "first snapshot handled",
        |r| r.title.as_deref() == Some("snapshot sent"),
    );
    let mut view = ViewMirror::attach(&client, &terminal_id, size(80, 24));
    attached_tx.send(()).unwrap();

    view.until(&client, "final resync before close", |v| {
        !v.resyncs.is_empty() && v.text().contains("final screen")
    });
    wait_for_index_record_absent(&client, index, &terminal_id, "on_exit Close removed");
    drop(played.join().unwrap());
}

#[test]
fn restarting_a_fast_exiting_on_exit_close_terminal_delivers_its_final_screen() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let program = home.paths().data.join("one-shot-program");
    write_script(&program, "echo first-run; sleep 60");

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let (viewer, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();

    let terminal = steady
        .terminals()
        .spawn(SpawnTerminal {
            command: TerminalCommand::Exec {
                program: program.clone(),
                args: Vec::new(),
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            on_exit: TerminalOnExit::Close,
            ..command(&project_id, &repo, "")
        })
        .unwrap();

    let mut view = ViewMirror::attach(&viewer, &terminal.id, size(80, 24));
    view.until(&viewer, "first run output", |v| {
        v.text().contains("first-run")
    });

    // Kill the holder so the `on_exit = Close` Terminal transitions to HolderLost with its View
    // still parked.
    let holder = registered(&home, &terminal.id).pop().unwrap();
    let killed = Command::new("kill")
        .args(["-9", &holder.pid.unwrap().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    wait_for_index_record(&client, index, &terminal.id, "holder lost", |r| {
        r.state
            == TerminalState::Ended {
                reason: TerminalEndReason::HolderLost,
            }
    });

    // Replace the program with one that prints a final screen and exits immediately.
    fs::remove_file(&program).unwrap();
    write_script(&program, "echo final-close-output; exit 0");

    let restart = client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.id.clone(),
    });
    assert_eq!(
        outcome(&client, restart),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );

    // The attached View must receive the final screen resync before Exit removes the Terminal.
    view.until(&viewer, "final screen resync on fast exit", |v| {
        !v.resyncs.is_empty() && v.text().contains("final-close-output")
    });
    wait_for_index_record_absent(
        &client,
        index,
        &terminal.id,
        "restarted on_exit Close removed",
    );
    wait_for("every holder to end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

#[test]
fn spawning_fast_exiting_on_exit_close_terminals_succeeds_and_cleans_up() {
    let home = Home::new();
    let repo = home.paths().data.join("repo");
    init_git_repo(&repo);
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let project_id = add_project(&client, &repo);
    let index = client.subscribe_environment_index();

    for round in 0..10 {
        let (ended_tx, ended_rx) = mpsc::channel();
        let terminal = steady
            .terminals()
            .spawn(SpawnTerminal {
                on_exit: TerminalOnExit::Close,
                on_ended: Some(Box::new(move |reason| {
                    let _ = ended_tx.send(reason);
                })),
                ..command(&project_id, &repo, "exit 0")
            })
            .unwrap_or_else(|error| panic!("round {round} failed to spawn: {error:?}"));
        assert_eq!(
            ended_rx.recv_timeout(PATIENCE),
            Ok(TerminalEndReason::Exited { code: 0 }),
            "round {round} did not exit cleanly"
        );
        wait_for_index_record_absent(&client, index, &terminal.id, "fast on_exit Close removed");
    }

    wait_for("every holder to end", || {
        (home.holder_sockets().is_empty() && home.spools().is_empty()).then_some(())
    });
    wait_for("their rows to go", || {
        let left = open_database(&home).read(holders::abandoned_by_terminals);
        left.unwrap().is_empty().then_some(())
    });
}

/// A Steady with a Project and a Thread in it, whose directory is a subdirectory of the Project.
struct Opened {
    steady: RunningSteady,
    client: Client,
    index: SubscriptionId,
    project: ProjectId,
    repo: PathBuf,
    thread: ThreadId,
    thread_dir: PathBuf,
}

impl Opened {
    fn new(home: &Home, options: Options) -> Self {
        let repo = home.paths().data.join("repo");
        let thread_dir = repo.join("sub");
        init_git_repo(&repo);
        fs::create_dir_all(&thread_dir).unwrap();
        let steady = home.start(options);
        let (client, _) = home.connect();
        let index = client.subscribe_environment_index();
        let project = add_project(&client, &repo);
        let thread = create_thread(&client, &thread_dir);
        Self {
            steady,
            client,
            index,
            project,
            repo: fs::canonicalize(repo).unwrap(),
            thread,
            thread_dir: fs::canonicalize(thread_dir).unwrap(),
        }
    }

    /// A request for a new Tab at the end of the Thread's, running `command`.
    fn in_new_tab(&self, command: impl Into<String>) -> TerminalOpen {
        TerminalOpen {
            thread_id: Some(self.thread.clone()),
            command: Some(command.into()),
            placement: Some(new_tab(NewTabPosition::End)),
            ..TerminalOpen::default()
        }
    }

    fn open_items(&self) -> OpenItemsRecord {
        let (_, records) = self.client.environment_index(self.index).unwrap();
        let record = records
            .get(OPEN_ITEMS_RECORD_KIND, self.project.as_str())
            .expect("the Project has Open items");
        serde_json::from_value(record.clone()).unwrap()
    }

    fn layout(&self) -> ThreadLayout {
        self.open_items().layouts[&self.thread].clone()
    }

    /// Waits until the Thread's layout shows exactly `terminals`, in this order.
    fn wait_for_layout(&self, terminals: &[&TerminalId]) -> ThreadLayout {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let layout = self.layout();
            if layout.terminals() == terminals {
                return layout;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "expected {terminals:?}, got {layout:?}");
            let _ = self
                .client
                .events()
                .recv_timeout(left.min(Duration::from_millis(50)));
        }
    }

    fn runs_a_program(&self) -> bool {
        self.steady
            .database()
            .read(|connection| db_terminals::thread_has_running_program(connection, &self.thread))
            .unwrap()
    }
}

fn new_tab(position: NewTabPosition) -> TerminalOpenPlacement {
    TerminalOpenPlacement::NewTab { position }
}

fn open(client: &Client, request: TerminalOpen) -> TerminalId {
    let id = client.request(RequestBody::TerminalOpen(Box::new(request)));
    match outcome(client, id) {
        Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) => terminal_id,
        other => panic!("expected TerminalOpened, got {other:?}"),
    }
}

fn open_error(client: &Client, request: TerminalOpen) -> ErrorCode {
    let id = client.request(RequestBody::TerminalOpen(Box::new(request)));
    match outcome(client, id) {
        Outcome::Error(error) => error.code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn close(client: &Client, terminal: &TerminalId) {
    let id = client.request(RequestBody::TerminalClose {
        terminal_id: terminal.clone(),
    });
    assert_eq!(
        outcome(client, id),
        Outcome::Result(ResponseBody::TerminalClosed)
    );
}

/// A shell command that writes what `command` prints to `file` in one step.
fn write_script_output(command: &str, file: &Path) -> String {
    let file = file.display();
    format!("{command} > '{file}.part' && mv '{file}.part' '{file}'")
}

/// The options for a Steady whose `HOME` is `user_home` and whose `PATH` starts with it.
fn options_with_home(home: &Home, user_home: Option<&Path>) -> Options {
    let user_home = user_home.map(Path::to_path_buf);
    Options {
        variables: Arc::new(move |name| match (name, &user_home) {
            ("HOME", user_home) => user_home.clone().map(PathBuf::into_os_string),
            ("SHELL", _) => Some("/bin/sh".into()),
            ("PATH", Some(user_home)) => {
                let mut path = user_home.clone().into_os_string();
                path.push(":");
                path.push(std::env::var_os("PATH").unwrap_or_default());
                Some(path)
            }
            _ => std::env::var_os(name),
        }),
        ..steady_options(home)
    }
}

fn user_home(home: &Home) -> PathBuf {
    let dir = home.paths().data.join("user-home");
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(dir).unwrap()
}

#[test]
fn terminal_open_places_the_terminal_in_one_layout_edit() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));

    let pane = open(
        &at.client,
        TerminalOpen {
            placement: Some(TerminalOpenPlacement::ConversationPane),
            ..at.in_new_tab("sleep 60")
        },
    );
    let layout = at.wait_for_layout(&[&pane]);
    assert_eq!(layout.revision, 1);
    let shown = layout.conversation_pane.unwrap();
    assert_eq!((shown.terminal, shown.visible), (pane.clone(), true));

    let last = open(&at.client, at.in_new_tab("sleep 60"));
    let layout = at.wait_for_layout(&[&pane, &last]);
    assert_eq!(layout.revision, 2);
    let last_tab = layout.tabs[0].id.clone();
    let first = open(
        &at.client,
        TerminalOpen {
            placement: Some(new_tab(NewTabPosition::AfterConversation)),
            ..at.in_new_tab("sleep 60")
        },
    );
    let after = open(
        &at.client,
        TerminalOpen {
            placement: Some(new_tab(NewTabPosition::After { tab_id: last_tab })),
            ..at.in_new_tab("sleep 60")
        },
    );
    at.wait_for_layout(&[&pane, &first, &last, &after]);

    let split = |direction| TerminalOpen {
        placement: Some(TerminalOpenPlacement::Split {
            terminal_id: last.clone(),
            direction,
        }),
        ..at.in_new_tab("sleep 60")
    };
    let beside = open(&at.client, split(SplitDirection::Beside));
    let below = open(&at.client, split(SplitDirection::Below));
    let layout = at.wait_for_layout(&[&pane, &first, &last, &below, &beside, &after]);
    assert_eq!(
        serde_json::to_value(&layout.tabs[1]).unwrap()["root"],
        json!({ "split": "beside", "children": [
            { "weight": 1.0, "node": { "split": "below", "children": [
                { "weight": 1.0, "node": { "pane": last.as_str() } },
                { "weight": 1.0, "node": { "pane": below.as_str() } },
            ] } },
            { "weight": 1.0, "node": { "pane": beside.as_str() } },
        ] })
    );
    assert_eq!(
        at.open_items().terminals,
        [&pane, &last, &first, &after, &beside, &below].map(Clone::clone)
    );
    assert_eq!(layout.revision, 6);
}

#[test]
fn a_refused_terminal_open_leaves_the_layout_as_it_was() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let in_pane = || TerminalOpen {
        placement: Some(TerminalOpenPlacement::ConversationPane),
        ..at.in_new_tab("sleep 60")
    };
    let pane = open(&at.client, in_pane());
    let before = at.wait_for_layout(&[&pane]);

    let split_of = |terminal_id| TerminalOpen {
        placement: Some(TerminalOpenPlacement::Split {
            terminal_id,
            direction: SplitDirection::Beside,
        }),
        ..at.in_new_tab("sleep 60")
    };
    let missing_tab = NewTabPosition::After {
        tab_id: TabId::new("tab_missing"),
    };
    for (request, code) in [
        (in_pane(), ErrorCode::InvalidPlacement),
        (split_of(pane.clone()), ErrorCode::InvalidPlacement),
        (
            split_of(TerminalId::new("trm_missing")),
            ErrorCode::UnknownTerminal,
        ),
        (
            TerminalOpen {
                placement: Some(new_tab(missing_tab)),
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::InvalidPlacement,
        ),
        (
            TerminalOpen {
                placement: None,
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::InvalidPlacement,
        ),
        (
            TerminalOpen {
                ephemeral: true,
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::InvalidPlacement,
        ),
        (
            TerminalOpen {
                project_id: Some(at.project.clone()),
                thread_id: None,
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::InvalidPlacement,
        ),
        (
            TerminalOpen {
                thread_id: Some(ThreadId::new("thr_missing")),
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::UnknownThread,
        ),
        (
            TerminalOpen {
                cwd: Some("sub".to_owned()),
                ..at.in_new_tab("sleep 60")
            },
            ErrorCode::InvalidCwd,
        ),
        (at.in_new_tab(" "), ErrorCode::InvalidCommand),
    ] {
        assert_eq!(open_error(&at.client, request.clone()), code, "{request:?}");
    }
    assert_eq!(at.layout(), before);
    assert_eq!(at.open_items().terminals, [pane]);
}

#[test]
fn a_repeated_terminal_open_or_close_is_answered_without_doing_it_again() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let twice = |body: RequestBody, key: &str| -> [Outcome; 2] {
        let key: UuidV7 = key.parse().unwrap();
        let requests = [(); 2].map(|()| {
            at.client
                .request_with_client_request_id(body.clone(), Some(key))
        });
        // They can be answered in any order.
        let mut answers = Vec::new();
        while answers.len() < 2 {
            if let ClientEvent::Response {
                request_id,
                outcome,
            } = next_event(&at.client)
                && requests.contains(&request_id)
            {
                answers.push(outcome);
            }
        }
        answers.try_into().unwrap()
    };

    // The second is sent while the first may still be under way.
    let [first, second] = twice(
        RequestBody::TerminalOpen(Box::new(at.in_new_tab("sleep 60"))),
        "0191e4a0-0000-7000-8000-000000000201",
    );
    assert_eq!(first, second);
    let Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) = first else {
        panic!("expected TerminalOpened, got {first:?}");
    };
    at.wait_for_layout(&[&terminal_id]);
    assert_eq!(
        at.open_items().terminals,
        std::slice::from_ref(&terminal_id)
    );

    let closed = twice(
        RequestBody::TerminalClose { terminal_id },
        "0191e4a0-0000-7000-8000-000000000202",
    );
    for outcome in closed {
        assert_eq!(outcome, Outcome::Result(ResponseBody::TerminalClosed));
    }
    at.wait_for_layout(&[]);
}

#[test]
fn terminals_leave_the_layout_when_closed_or_when_on_exit_close_ends() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let kept = open(&at.client, at.in_new_tab("exit 0"));
    let one_shot = open(
        &at.client,
        TerminalOpen {
            on_exit: TerminalOnExit::Close,
            placement: Some(TerminalOpenPlacement::Split {
                terminal_id: kept.clone(),
                direction: SplitDirection::Below,
            }),
            ..at.in_new_tab(wait_file_script(&at.repo, "go"))
        },
    );
    at.wait_for_layout(&[&kept, &one_shot]);

    fs::write(at.repo.join("go"), "").unwrap();
    let layout = at.wait_for_layout(&[&kept]);
    assert_eq!(
        serde_json::to_value(&layout.tabs[0]).unwrap()["root"],
        json!({ "pane": kept.as_str() })
    );
    wait_for_index_record(
        &at.client,
        at.index,
        &kept,
        "kept after its end",
        |record| {
            record.state
                == TerminalState::Ended {
                    reason: TerminalEndReason::Exited { code: 0 },
                }
        },
    );

    close(&at.client, &kept);
    let layout = at.wait_for_layout(&[]);
    assert!(layout.tabs.is_empty());
    assert!(at.open_items().terminals.is_empty());
    let again = at
        .client
        .request(RequestBody::TerminalClose { terminal_id: kept });
    match outcome(&at.client, again) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::UnknownTerminal),
        other => panic!("expected UnknownTerminal, got {other:?}"),
    }
}

/// Closes `terminal` while a trigger `on` some change fails the database, and then without it.
fn close_despite_a_storage_failure(
    home: &Home,
    steady: &RunningSteady,
    client: &Client,
    terminal: &TerminalId,
    on: &str,
) {
    let tamper = |sql: String| {
        let write = steady.database().write(move |tx| tx.execute_batch(&sql));
        write.unwrap();
    };
    tamper(format!(
        "CREATE TRIGGER fails BEFORE {on} BEGIN SELECT RAISE(ABORT, 'a test fails this'); END"
    ));
    let closing = client.request(RequestBody::TerminalClose {
        terminal_id: terminal.clone(),
    });
    // The client gets no answer, and sends the request again when it is connected anew.
    while !matches!(next_event(client), ClientEvent::Disconnected) {}
    let record = steady.database().read(|connection| {
        environment_index::get(connection, TERMINAL_RECORD_KIND, terminal.as_str())
    });
    assert!(record.unwrap().is_some(), "removed without an answer: {on}");

    tamper("DROP TRIGGER fails".to_owned());
    assert_eq!(
        outcome(client, closing),
        Outcome::Result(ResponseBody::TerminalClosed),
        "{on}"
    );
    let record = steady.database().read(|connection| {
        environment_index::get(connection, TERMINAL_RECORD_KIND, terminal.as_str())
    });
    assert_eq!(record.unwrap(), None, "{on}");
    wait_for("the holder to end", || {
        home.holder_sockets().is_empty().then_some(())
    });
}

const REMOVING_A_TERMINAL: &str = "DELETE ON terminals";
const RECORDING_THE_CLOSE: &str = "INSERT ON dedupe WHEN NEW.outcome LIKE '%terminal_closed%'";

#[test]
fn a_running_terminal_is_removed_and_its_close_answered_in_one_transaction() {
    for on in [REMOVING_A_TERMINAL, RECORDING_THE_CLOSE] {
        let home = Home::new();
        let at = Opened::new(&home, steady_options(&home));
        let terminal = open(&at.client, at.in_new_tab("sleep 60"));
        close_despite_a_storage_failure(&home, &at.steady, &at.client, &terminal, on);
        at.wait_for_layout(&[]);
    }
}

const MAX_CAPTURED_LOG_LINES: usize = 1024;

#[derive(Default)]
struct LogBuffer {
    next_seq: u64,
    lines: VecDeque<(u64, String)>,
}

impl LogBuffer {
    fn push_event_bytes(&mut self, bytes: &[u8]) {
        for raw in String::from_utf8_lossy(bytes).lines() {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() || !is_interesting_runner_log(line) {
                continue;
            }
            let seq = self.next_seq;
            self.next_seq += 1;
            if self.lines.len() >= MAX_CAPTURED_LOG_LINES {
                self.lines.pop_front();
            }
            self.lines.push_back((seq, line.to_owned()));
        }
    }
}

fn is_interesting_runner_log(line: &str) -> bool {
    line.contains("stead_daemon::terminals") || line.contains(" ERROR ") || line.contains(" WARN ")
}

static LOG_BUFFER: OnceLock<Mutex<LogBuffer>> = OnceLock::new();
static TRACING_INSTALLED: OnceLock<bool> = OnceLock::new();

fn lock_log_buffer() -> MutexGuard<'static, LogBuffer> {
    LOG_BUFFER
        .get_or_init(|| Mutex::new(LogBuffer::default()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy)]
struct SharedLogWriter;

#[derive(Default)]
struct SharedLogLineWriter {
    buf: Vec<u8>,
}

impl<'a> MakeWriter<'a> for SharedLogWriter {
    type Writer = SharedLogLineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogLineWriter::default()
    }
}

impl Write for SharedLogLineWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SharedLogLineWriter {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            lock_log_buffer().push_event_bytes(&self.buf);
        }
    }
}

/// Installs a global `DEBUG`-level `tracing` capture subscriber once per test process and
/// returns the current log mark, or `None` if another global subscriber was already set.
fn capture_runner_tracing_mark() -> Option<u64> {
    let installed = *TRACING_INSTALLED.get_or_init(|| {
        tracing_subscriber::registry()
            .with(LevelFilter::DEBUG)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_target(true)
                    .with_writer(SharedLogWriter),
            )
            .try_init()
            .is_ok()
    });
    installed.then(|| lock_log_buffer().next_seq)
}

fn captured_runner_logs_since(mark: u64) -> (u64, Vec<String>) {
    let guard = lock_log_buffer();
    let evicted = guard
        .lines
        .front()
        .map_or(0, |(first_seq, _)| first_seq.saturating_sub(mark));
    let lines = guard
        .lines
        .iter()
        .filter(|(seq, _)| *seq >= mark)
        .map(|(_, line)| line.clone())
        .collect();
    (evicted, lines)
}

struct KillResult {
    rc: libc::c_int,
    error: Option<io::Error>,
}

struct HolderLossContext<'a> {
    case: &'a str,
    home: &'a Home,
    steady: &'a RunningSteady,
    client: &'a Client,
    index: SubscriptionId,
    terminal: &'a TerminalId,
    holder: &'a Holder,
    kill: KillResult,
    log_mark: Option<u64>,
}

fn wait_for_holder_loss_within(
    ctx: &HolderLossContext<'_>,
    timeout: Duration,
) -> Result<TerminalRecord, String> {
    let started = Instant::now();
    wait_for_index_record_within(ctx.client, ctx.index, ctx.terminal, timeout, |record| {
        matches!(record.state, TerminalState::Ended { .. })
    })
    .ok_or_else(|| format_holder_loss_timeout(ctx, started.elapsed(), timeout))
}

fn format_holder_loss_timeout(
    ctx: &HolderLossContext<'_>,
    elapsed: Duration,
    timeout: Duration,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "timed out waiting for the loss in case={} after {elapsed:?} (timeout={timeout:?})",
        ctx.case
    );
    let _ = writeln!(
        out,
        "  terminal_id={}, holder_id={}",
        ctx.terminal.as_str(),
        ctx.holder.id.as_str()
    );
    let _ = writeln!(
        out,
        "  kill(SIGKILL): rc={}, err={:?} (raw_os_error={:?})",
        ctx.kill.rc,
        ctx.kill.error,
        ctx.kill.error.as_ref().and_then(io::Error::raw_os_error)
    );
    match ctx.client.environment_index(ctx.index) {
        Some((cursor, records)) => match records.get(TERMINAL_RECORD_KIND, ctx.terminal.as_str()) {
            Some(value) => match serde_json::from_value::<TerminalRecord>(value.clone()) {
                Ok(record) => {
                    let _ = writeln!(
                        out,
                        "  last client index record (cursor={cursor:?}): state={:?}, attachable={}",
                        record.state, record.attachable
                    );
                }
                Err(error) => {
                    let _ = writeln!(
                        out,
                        "  last client index record (cursor={cursor:?}): invalid JSON ({error}): {value}"
                    );
                }
            },
            None => {
                let _ = writeln!(
                    out,
                    "  last client index record (cursor={cursor:?}): absent"
                );
            }
        },
        None => {
            let _ = writeln!(out, "  last client index record: subscription not ready");
        }
    }
    let db_state = ctx.steady.database().read(|conn| {
        let terminal_row = db_terminals::get(conn, ctx.terminal)?;
        let holder_row = holders::get(conn, &ctx.holder.id)?;
        let index_head = environment_index::head(conn)?;
        let index_row = environment_index::get(conn, TERMINAL_RECORD_KIND, ctx.terminal.as_str())?;
        Ok((terminal_row, holder_row, index_head, index_row))
    });
    match db_state {
        Ok((terminal_row, holder_row, index_head, index_row)) => {
            match terminal_row {
                Some(row) => {
                    let _ = writeln!(
                        out,
                        "  db terminal row: state={:?}, attachable={}, holder_id={:?}",
                        row.state, row.attachable, row.holder_id
                    );
                }
                None => {
                    let _ = writeln!(out, "  db terminal row: absent");
                }
            }
            match holder_row {
                Some(row) => {
                    let _ = writeln!(
                        out,
                        "  db holder row: state={:?}, pid={:?}, protocol_version={:?}, cursor={}",
                        row.state, row.pid, row.protocol_version, row.cursor
                    );
                }
                None => {
                    let _ = writeln!(out, "  db holder row: absent");
                }
            }
            let _ = writeln!(
                out,
                "  db index_records: head={index_head:?}, record={index_row:?}"
            );
        }
        Err(error) => {
            let _ = writeln!(out, "  db read failed: {error}");
        }
    }
    let _ = writeln!(out, "  holder pid: {}", describe_pid(ctx.holder.pid));
    let _ = writeln!(
        out,
        "  holder socket: {} (home_sockets={:?}, home_spools={:?})",
        describe_holder_socket(&ctx.holder.paths.socket),
        ctx.home.holder_sockets(),
        ctx.home.spools()
    );
    match ctx.log_mark {
        None => {
            let _ = writeln!(
                out,
                "  runner tracing: unavailable (global tracing subscriber already set)"
            );
        }
        Some(mark) => {
            let (evicted, logs) = captured_runner_logs_since(mark);
            let _ = writeln!(
                out,
                "  runner tracing ({} matching lines, {evicted} evicted):",
                logs.len()
            );
            for line in logs {
                let _ = writeln!(out, "    {line}");
            }
        }
    }
    out
}

#[test]
fn a_terminal_without_a_holder_is_removed_and_its_close_answered_in_one_transaction() {
    for (case_name, on) in [
        ("REMOVING_A_TERMINAL", REMOVING_A_TERMINAL),
        ("RECORDING_THE_CLOSE", RECORDING_THE_CLOSE),
    ] {
        let log_mark = capture_runner_tracing_mark();
        let home = Home::new();
        let at = Opened::new(&home, steady_options(&home));
        let terminal = open(&at.client, at.in_new_tab("sleep 60"));
        let holder = registered(&home, &terminal).pop().unwrap();
        let pid: libc::pid_t = holder.pid.unwrap().try_into().unwrap();
        // SAFETY: `kill` has no memory effects.
        let kill_rc = unsafe { libc::kill(pid, libc::SIGKILL) };
        let kill_err = (kill_rc != 0).then(io::Error::last_os_error);
        let case = format!("{case_name} ({on})");
        wait_for_holder_loss_within(
            &HolderLossContext {
                case: &case,
                home: &home,
                steady: &at.steady,
                client: &at.client,
                index: at.index,
                terminal: &terminal,
                holder: &holder,
                kill: KillResult {
                    rc: kill_rc,
                    error: kill_err,
                },
                log_mark,
            },
            PATIENCE,
        )
        .unwrap_or_else(|report| panic!("{report}"));
        close_despite_a_storage_failure(&home, &at.steady, &at.client, &terminal, on);
        at.wait_for_layout(&[]);
    }
}

#[test]
fn holder_loss_timeout_report_captures_loop_case_state_pid_socket_and_reconnect_reason() {
    let log_mark = capture_runner_tracing_mark();
    assert!(
        log_mark.is_some(),
        "tracing capture should install in test process"
    );
    let (home, project_id) = home_with_project();
    let terminal = TerminalId::new("01TERM000000000DIAGNOSTIC0");
    let scripted = ScriptedHolder::register(&home, &project_id, &terminal);
    let played = thread::spawn(move || {
        let mut first = scripted.accept();
        first.welcome();
        assert!(first.next().is_some());
        drop(first);

        let mut second = scripted.accept();
        second.send(&HolderMessage::Rejected {
            protocol_version: PROTOCOL_VERSION + 1,
            reason: "version mismatch for diagnostic test".to_owned(),
        });
        scripted
    });

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let record = wait_for_index_record(&client, index, &terminal, "not attachable", |r| {
        !r.attachable
    });
    assert_eq!(record.state, TerminalState::Running);
    // Synchronize past `leave_holder`'s `tracing::error!` and `fail_pending_views`: attaching now
    // returns `TerminalNotAttachable` only once the runner has finished `leave_holder`.
    let attach = client.attach_terminal(terminal.clone(), size(80, 24));
    loop {
        if let ClientEvent::SubscribeFailed {
            subscription_id,
            error,
        } = next_event(&client)
            && subscription_id == attach
        {
            assert_eq!(error.code, ErrorCode::TerminalNotAttachable);
            break;
        }
    }

    let mut holder = steady
        .database()
        .read(|conn| holders::of_terminal(conn, &terminal))
        .unwrap()
        .pop()
        .unwrap();
    holder.pid = Some(std::process::id());

    let report = wait_for_holder_loss_within(
        &HolderLossContext {
            case: "REMOVING_A_TERMINAL (DELETE ON terminals)",
            home: &home,
            steady: &steady,
            client: &client,
            index,
            terminal: &terminal,
            holder: &holder,
            kill: KillResult { rc: 0, error: None },
            log_mark,
        },
        Duration::from_millis(50),
    )
    .expect_err("unreachable holder must stay Running and produce a diagnostic timeout report");

    assert!(
        report.contains("REMOVING_A_TERMINAL (DELETE ON terminals)"),
        "report missing loop case:\n{report}"
    );
    assert!(
        report.contains("state=Running, attachable=false"),
        "report missing last index record state/attachable:\n{report}"
    );
    assert!(
        report.contains(&format!("pid={} exists=true", std::process::id())),
        "report missing live holder pid status:\n{report}"
    );
    assert!(
        report.contains("exists=true (home_sockets="),
        "report missing socket existence:\n{report}"
    );
    assert!(
        report.contains("cannot speak to a Terminal's holder"),
        "report missing leave_holder tracing:\n{report}"
    );
    assert!(
        report.contains("version mismatch for diagnostic test"),
        "report missing why reconnect gave up:\n{report}"
    );

    // Also verify missing pid and missing socket are reported accurately.
    let mut exited = Command::new("/bin/sh").args(["-c", ":"]).spawn().unwrap();
    let dead_pid = exited.id();
    let _ = exited.wait();
    assert!(
        describe_pid(Some(dead_pid)).contains("exists=false"),
        "dead pid should report exists=false: {}",
        describe_pid(Some(dead_pid))
    );
    let missing_socket = home.paths().runtime.join("missing.sock");
    assert!(
        describe_holder_socket(&missing_socket).contains("exists=false"),
        "missing socket should report exists=false: {}",
        describe_holder_socket(&missing_socket)
    );

    drop(client);
    drop(steady);
    drop(played.join().unwrap());
}

fn fail_terminal_updates(steady: &RunningSteady) {
    fail_updates(steady, "terminals");
}

/// Makes every update of `table` fail until [`allow_updates`].
fn fail_updates(steady: &RunningSteady, table: &str) {
    fail_before(steady, &format!("UPDATE ON {table}"));
}

/// Makes every write that `event`, a trigger's event and condition, matches fail until
/// [`allow_updates`].
fn fail_before(steady: &RunningSteady, event: &str) {
    let trigger = format!(
        "CREATE TRIGGER fails BEFORE {event} \
         BEGIN SELECT RAISE(ABORT, 'a test fails this'); END"
    );
    steady
        .database()
        .write(move |tx| tx.execute_batch(&trigger))
        .unwrap();
}

fn allow_updates(steady: &RunningSteady) {
    steady
        .database()
        .write(|tx| tx.execute_batch("DROP TRIGGER fails"))
        .unwrap();
}

fn kill_holder(holder: &Holder) {
    let killed = Command::new("kill")
        .args(["-9", &holder.pid.unwrap().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
}

fn wait_for_holder_loss_store_failure(log_mark: u64, terminal: &TerminalId) {
    wait_for("the failed holder-loss write", || {
        let (_, lines) = captured_runner_logs_since(log_mark);
        lines
            .iter()
            .any(|line| {
                line.contains("cannot store a Terminal") && line.contains(terminal.as_str())
            })
            .then_some(())
    });
}

fn terminal_and_holder_rows(
    steady: &RunningSteady,
    terminal: &TerminalId,
    holder_id: &HolderId,
) -> (Option<StoredTerminal>, Option<Holder>) {
    steady
        .database()
        .read(|conn| {
            Ok((
                db_terminals::get(conn, terminal)?,
                holders::get(conn, holder_id)?,
            ))
        })
        .unwrap()
}

fn open_with_failed_holder_loss(log_mark: u64) -> (Home, Opened, TerminalId, Holder) {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let terminal = open(&at.client, at.in_new_tab("sleep 60"));
    let holder = registered(&home, &terminal).pop().unwrap();
    fail_terminal_updates(&at.steady);
    kill_holder(&holder);
    wait_for_holder_loss_store_failure(log_mark, &terminal);
    (home, at, terminal, holder)
}

#[test]
fn a_terminal_whose_holder_died_records_the_loss_once_storage_works_again() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let (_home, at, terminal, holder) = open_with_failed_holder_loss(log_mark);

    // Both the Terminal and holder updates rolled back together while storage failed.
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
    assert_eq!(db_holder.unwrap().state, HolderState::Running);
    let record = terminal_record_from_index(&at.client, at.index, &terminal).unwrap();
    assert_eq!(record.state, TerminalState::Running);

    allow_updates(&at.steady);
    wait_for_index_record(
        &at.client,
        at.index,
        &terminal,
        "holder loss after storage recovers",
        |record| {
            record.state
                == TerminalState::Ended {
                    reason: TerminalEndReason::HolderLost,
                }
        },
    );
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    assert_eq!(
        db_terminal.unwrap().state,
        TerminalState::Ended {
            reason: TerminalEndReason::HolderLost,
        }
    );
    assert_eq!(db_holder.unwrap().state, HolderState::Lost);
}

#[test]
fn a_pending_holder_loss_retry_does_not_block_close_restart_or_shutdown() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");

    // 1. Close succeeds while the retry is pending and dropping the trigger never resurrects it.
    {
        let (_home, at, terminal, _holder) = open_with_failed_holder_loss(log_mark);

        close(&at.client, &terminal);
        wait_for_index_record_absent(&at.client, at.index, &terminal, "closed while retrying");
        allow_updates(&at.steady);
        thread::sleep(Duration::from_millis(150));
        let (db_terminal, index_row) = at
            .steady
            .database()
            .read(|conn| {
                Ok((
                    db_terminals::get(conn, &terminal)?,
                    environment_index::get(conn, TERMINAL_RECORD_KIND, terminal.as_str())?,
                ))
            })
            .unwrap();
        assert!(db_terminal.is_none());
        assert!(index_row.is_none());
    }

    // 2. Restart does not block while retrying (still Running in DB), and succeeds once storage recovers.
    {
        let (_home, at, terminal, _holder) = open_with_failed_holder_loss(log_mark);

        let req = at.client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.clone(),
        });
        match outcome(&at.client, req) {
            Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalRunning),
            other => panic!("expected TerminalRunning while storage fails, got {other:?}"),
        }

        allow_updates(&at.steady);
        wait_for_index_record(
            &at.client,
            at.index,
            &terminal,
            "holder loss before restart",
            |record| {
                record.state
                    == TerminalState::Ended {
                        reason: TerminalEndReason::HolderLost,
                    }
            },
        );
        let req = at.client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.clone(),
        });
        assert_eq!(
            outcome(&at.client, req),
            Outcome::Result(ResponseBody::TerminalRestarted)
        );
        wait_for_index_record(
            &at.client,
            at.index,
            &terminal,
            "restarted Terminal Running",
            |record| record.state == TerminalState::Running,
        );
        close(&at.client, &terminal);
    }

    // 3. For an already-exited Terminal, restarting once storage recovers is never overwritten by the pending loss.
    {
        let home = Home::new();
        let at = Opened::new(&home, steady_options(&home));
        let marker = at.repo.join("ran-once");
        let script = format!(
            "if [ -e '{}' ]; then sleep 60; else : > '{}'; exit 0; fi",
            marker.display(),
            marker.display()
        );
        let terminal = open(&at.client, at.in_new_tab(script));
        wait_for_index_record(
            &at.client,
            at.index,
            &terminal,
            "program exited",
            |record| matches!(record.state, TerminalState::Ended { .. }),
        );
        let old_holder = registered(&home, &terminal).pop().unwrap();
        fail_terminal_updates(&at.steady);
        kill_holder(&old_holder);
        wait_for_holder_loss_store_failure(log_mark, &terminal);

        allow_updates(&at.steady);
        let req = at.client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.clone(),
        });
        assert_eq!(
            outcome(&at.client, req),
            Outcome::Result(ResponseBody::TerminalRestarted)
        );
        let new_holder = registered(&home, &terminal).pop().unwrap();
        assert_ne!(new_holder.id, old_holder.id);
        thread::sleep(Duration::from_millis(150));
        let (db_terminal, db_new_holder) =
            terminal_and_holder_rows(&at.steady, &terminal, &new_holder.id);
        let db_terminal = db_terminal.unwrap();
        assert_eq!(db_terminal.state, TerminalState::Running);
        assert_eq!(db_terminal.holder_id.as_ref(), Some(&new_holder.id));
        assert_eq!(db_new_holder.unwrap().state, HolderState::Running);
        close(&at.client, &terminal);
    }

    // 4. Steady shutdown returns promptly even while storage still fails and a retry is pending.
    {
        let (_home, at, _terminal, _holder) = open_with_failed_holder_loss(log_mark);

        let started = Instant::now();
        drop(at);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown waited {elapsed:?} for a pending holder-loss retry"
        );
    }
}

/// A shell command that waits for `marker` and then exits 0.
fn exit_once_created(marker: &Path) -> String {
    format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; exit 0",
        marker.display()
    )
}

fn wait_for_exit_store_failure(log_mark: u64, terminal: &TerminalId) {
    wait_for("the failed exit write", || {
        let (_, lines) = captured_runner_logs_since(log_mark);
        lines
            .iter()
            .any(|line| {
                line.contains("cannot persist Terminal exit") && line.contains(terminal.as_str())
            })
            .then_some(())
    });
}

fn open_with_failed_exit_write(log_mark: u64) -> (Home, Opened, TerminalId, Holder) {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let marker = at.repo.join("exit-now");
    let terminal = open(&at.client, at.in_new_tab(exit_once_created(&marker)));
    let holder = registered(&home, &terminal).pop().unwrap();
    fail_terminal_updates(&at.steady);
    fs::write(&marker, "").unwrap();
    wait_for_exit_store_failure(log_mark, &terminal);
    (home, at, terminal, holder)
}

#[test]
fn a_terminal_whose_program_exited_records_the_exit_once_storage_works_again() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let (_home, at, terminal, holder) = open_with_failed_exit_write(log_mark);
    let exited = TerminalState::Ended {
        reason: TerminalEndReason::Exited { code: 0 },
    };

    // The Terminal and holder updates rolled back together while storage failed.
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    let db_holder = db_holder.unwrap();
    assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
    assert_eq!(db_holder.state, HolderState::Running);
    assert_eq!(db_holder.cursor, 0);
    let record = terminal_record_from_index(&at.client, at.index, &terminal).unwrap();
    assert_eq!(record.state, TerminalState::Running);
    let restart = at.client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.clone(),
    });
    match outcome(&at.client, restart) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalRunning),
        other => panic!("expected TerminalRunning while storage fails, got {other:?}"),
    }

    allow_updates(&at.steady);
    wait_for_index_record(
        &at.client,
        at.index,
        &terminal,
        "the exit after storage recovers",
        |record| record.state == exited,
    );
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    let db_holder = db_holder.unwrap();
    assert_eq!(db_terminal.unwrap().state, exited);
    assert_eq!(db_holder.state, HolderState::Exited);
    assert!(db_holder.cursor > 0, "the exit's cursor was not stored");

    let restart = at.client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.clone(),
    });
    assert_eq!(
        outcome(&at.client, restart),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );
    close(&at.client, &terminal);
}

#[test]
fn a_resize_while_an_exit_is_unstored_does_not_store_the_end_without_the_holder() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let marker = at.repo.join("exit-now");
    let terminal = open(&at.client, at.in_new_tab(exit_once_created(&marker)));
    let holder = registered(&home, &terminal).pop().unwrap();
    // Only holder updates fail, so a write of the Terminal alone would succeed.
    fail_updates(&at.steady, "holders");
    fs::write(&marker, "").unwrap();
    wait_for_exit_store_failure(log_mark, &terminal);

    // The resize is published at most 1 s after the last try. Wait until the tries are further
    // apart than that, so the publish comes before the next one.
    thread::sleep(Duration::from_millis(1700));
    let _view = ViewMirror::attach(&at.client, &terminal, size(100, 30));
    thread::sleep(Duration::from_millis(1200));
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
    assert_eq!(db_holder.unwrap().state, HolderState::Running);

    allow_updates(&at.steady);
    wait_for_index_record(
        &at.client,
        at.index,
        &terminal,
        "the exit after storage recovers",
        |record| {
            matches!(record.state, TerminalState::Ended { .. }) && record.size == size(100, 30)
        },
    );
    let (_, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    assert_eq!(db_holder.unwrap().state, HolderState::Exited);
}

#[test]
fn a_pending_exit_retry_does_not_block_close_holder_loss_or_shutdown() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");

    // 1. Close succeeds while the retry is pending and dropping the trigger never resurrects it.
    {
        let (_home, at, terminal, _holder) = open_with_failed_exit_write(log_mark);

        close(&at.client, &terminal);
        wait_for_index_record_absent(&at.client, at.index, &terminal, "closed while retrying");
        allow_updates(&at.steady);
        thread::sleep(Duration::from_millis(150));
        let (db_terminal, index_row) = at
            .steady
            .database()
            .read(|conn| {
                Ok((
                    db_terminals::get(conn, &terminal)?,
                    environment_index::get(conn, TERMINAL_RECORD_KIND, terminal.as_str())?,
                ))
            })
            .unwrap();
        assert!(db_terminal.is_none());
        assert!(index_row.is_none());
    }

    // 2. A holder that dies before the exit is stored leaves the Terminal ended as it exited.
    {
        let (_home, at, terminal, holder) = open_with_failed_exit_write(log_mark);

        kill_holder(&holder);
        wait_for_holder_loss_store_failure(log_mark, &terminal);
        allow_updates(&at.steady);
        wait_for_index_record(
            &at.client,
            at.index,
            &terminal,
            "the exit once the holder is gone",
            |record| {
                record.state
                    == TerminalState::Ended {
                        reason: TerminalEndReason::Exited { code: 0 },
                    }
            },
        );
        let (_, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
        assert_eq!(db_holder.unwrap().state, HolderState::Lost);
    }

    // 3. Steady shutdown returns promptly even while storage still fails and a retry is pending.
    {
        let (_home, at, _terminal, _holder) = open_with_failed_exit_write(log_mark);

        let started = Instant::now();
        drop(at);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown waited {elapsed:?} for a pending exit retry"
        );
    }
}

#[test]
fn leaving_an_unreachable_holder_stores_the_cursor_of_an_unstored_exit() {
    let (home, project_id) = home_with_project();
    let terminal_id = TerminalId::new("01TERM00000000000SCRIPTED0");
    let holder = ScriptedHolder::register(&home, &project_id, &terminal_id);
    let holder_id = HolderId::new("01HOLD00000000000SCRIPTED0").unwrap();
    let (exit_now, may_exit) = mpsc::channel();
    let (drop_now, may_drop) = mpsc::channel();
    let played = thread::spawn(move || {
        let mut first = holder.accept();
        first.welcome();
        may_exit.recv().unwrap();
        first.send(&HolderMessage::Record(SpooledRecord {
            seq: 1,
            record: Record::Exit {
                status: ExitStatus::Code(0),
            },
        }));
        may_drop.recv().unwrap();
        drop(first);
        // Steady can't speak to what answers its reconnect.
        holder.accept().send(&HolderMessage::Rejected {
            protocol_version: PROTOCOL_VERSION + 1,
            reason: "another version".to_owned(),
        });

        // The next Steady reaches it again. A close before the exit is replayed acknowledges it.
        let mut recovered = holder.accept();
        recovered.welcome();
        loop {
            match recovered.next() {
                Some(ClientMessage::Acknowledge { seq }) => return seq,
                Some(_) => {}
                None => panic!("Steady closed the connection without acknowledging"),
            }
        }
    });

    let steady = home.start(steady_options(&home));
    // Fails the write of the exit, but not the one that leaves the holder.
    fail_before(
        &steady,
        "UPDATE OF state ON holders WHEN NEW.state = '\"exited\"'",
    );
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    exit_now.send(()).unwrap();
    wait_for_exit_store_failure(log_mark, &terminal_id);
    drop_now.send(()).unwrap();

    let exited = TerminalState::Ended {
        reason: TerminalEndReason::Exited { code: 0 },
    };
    let (stored, holder) = wait_for("the holder to be left", || {
        let (stored, holder) = terminal_and_holder_rows(&steady, &terminal_id, &holder_id);
        let holder = holder.unwrap();
        (holder.state == HolderState::Incompatible).then_some((stored.unwrap(), holder))
    });
    assert_eq!(stored.state, exited);
    assert_eq!(holder.cursor, 1);
    allow_updates(&steady);
    drop(steady);

    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    close(&client, &terminal_id);
    assert_eq!(played.join().unwrap(), 1);
    drop(client);
    drop(steady);
}

/// Makes every delete from `table` fail until [`allow_updates`].
fn fail_deletes(steady: &RunningSteady, table: &str) {
    let trigger = format!(
        "CREATE TRIGGER fails BEFORE DELETE ON {table} \
         BEGIN SELECT RAISE(ABORT, 'a test fails this'); END"
    );
    steady
        .database()
        .write(move |tx| tx.execute_batch(&trigger))
        .unwrap();
}

fn wait_for_remove_failure(log_mark: u64, terminal: &TerminalId) {
    wait_for("the failed Terminal removal", || {
        let (_, lines) = captured_runner_logs_since(log_mark);
        lines
            .iter()
            .any(|line| {
                line.contains("WARN")
                    && line.contains("cannot remove a Terminal")
                    && line.contains(terminal.as_str())
            })
            .then_some(())
    });
}

/// A Terminal whose program has exited, and whose removal fails until [`allow_updates`].
type FailedRemoval = (Home, Opened, TerminalId, Holder);

fn open_with_failed_removal(log_mark: u64) -> FailedRemoval {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let marker = at.repo.join("exit-now");
    let terminal = open(
        &at.client,
        TerminalOpen {
            on_exit: TerminalOnExit::Close,
            ..at.in_new_tab(exit_once_created(&marker))
        },
    );
    let holder = registered(&home, &terminal).pop().unwrap();
    fail_deletes(&at.steady, "terminals");
    fs::write(&marker, "").unwrap();
    wait_for_remove_failure(log_mark, &terminal);
    (home, at, terminal, holder)
}

fn wait_for_removed(
    home: &Home,
    steady: &RunningSteady,
    terminal: &TerminalId,
    holder_id: &HolderId,
) {
    wait_for(
        "the Terminal, index record, holder row, and socket to be removed",
        || {
            let (db_terminal, db_holder) = terminal_and_holder_rows(steady, terminal, holder_id);
            let index = steady
                .database()
                .read(|conn| environment_index::get(conn, TERMINAL_RECORD_KIND, terminal.as_str()))
                .unwrap();
            (db_terminal.is_none()
                && index.is_none()
                && db_holder.is_none()
                && home.holder_sockets().is_empty())
            .then_some(())
        },
    );
}

#[test]
fn a_terminal_with_on_exit_close_is_removed_once_storage_works_again() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let (home, at, terminal, holder) = open_with_failed_removal(log_mark);

    // While deletion fails, the Terminal, index record and holder remain Running.
    let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
    assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
    assert_eq!(db_holder.unwrap().state, HolderState::Running);
    let record = terminal_record_from_index(&at.client, at.index, &terminal).unwrap();
    assert_eq!(record.state, TerminalState::Running);
    let restart = at.client.request(RequestBody::TerminalRestart {
        terminal_id: terminal.clone(),
    });
    match outcome(&at.client, restart) {
        Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalRunning),
        other => panic!("expected TerminalRunning while storage fails, got {other:?}"),
    }

    allow_updates(&at.steady);
    wait_for_index_record_absent(&at.client, at.index, &terminal, "removal after recovery");
    wait_for_removed(&home, &at.steady, &terminal, &holder.id);
}

#[test]
fn a_pending_removal_retry_does_not_block_close_restart_or_shutdown() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");

    // 1. TerminalClose fails cleanly while removal is pending, then finishes without orphans.
    {
        let (home, at, terminal, holder) = open_with_failed_removal(log_mark);

        let closing = at.client.request(RequestBody::TerminalClose {
            terminal_id: terminal.clone(),
        });
        while !matches!(next_event(&at.client), ClientEvent::Disconnected) {}
        let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
        assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
        assert_eq!(db_holder.unwrap().state, HolderState::Running);
        assert!(!home.holder_sockets().is_empty());

        allow_updates(&at.steady);
        match outcome(&at.client, closing) {
            Outcome::Result(ResponseBody::TerminalClosed) => {}
            Outcome::Error(error) if error.code == ErrorCode::UnknownTerminal => {}
            other => panic!("expected TerminalClosed or UnknownTerminal, got {other:?}"),
        }
        wait_for_removed(&home, &at.steady, &terminal, &holder.id);
    }

    // 2. TerminalRestart answers TerminalRunning while pending, then UnknownTerminal once removed.
    {
        let (home, at, terminal, holder) = open_with_failed_removal(log_mark);

        let restart = at.client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.clone(),
        });
        match outcome(&at.client, restart) {
            Outcome::Error(error) => assert_eq!(error.code, ErrorCode::TerminalRunning),
            other => panic!("expected TerminalRunning while storage fails, got {other:?}"),
        }
        let (db_terminal, db_holder) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
        assert_eq!(db_terminal.unwrap().state, TerminalState::Running);
        assert_eq!(db_holder.unwrap().state, HolderState::Running);
        assert!(!home.holder_sockets().is_empty());

        allow_updates(&at.steady);
        wait_for_index_record_absent(&at.client, at.index, &terminal, "removal after recovery");
        wait_for_removed(&home, &at.steady, &terminal, &holder.id);
        let restart = at.client.request(RequestBody::TerminalRestart {
            terminal_id: terminal.clone(),
        });
        match outcome(&at.client, restart) {
            Outcome::Error(error) => assert_eq!(error.code, ErrorCode::UnknownTerminal),
            other => panic!("expected UnknownTerminal after removal, got {other:?}"),
        }
    }

    // 3. Shutdown does not block while removal is pending, and the next start cleans up.
    {
        let (home, at, terminal, holder) = open_with_failed_removal(log_mark);

        let started = Instant::now();
        drop(at);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "shutdown waited {elapsed:?} for a pending removal retry"
        );

        let db = open_database(&home);
        db.write(|tx| tx.execute_batch("DROP TRIGGER fails"))
            .unwrap();
        drop(db);

        let steady = home.start(steady_options(&home));
        let (client, _) = home.connect();
        let index = client.subscribe_environment_index();
        wait_for_index_record_absent(&client, index, &terminal, "removal on next start");
        wait_for_removed(&home, &steady, &terminal, &holder.id);
    }
}

/// Kills `holder` and stands in for it on its socket, as [`stand_in_for_holder`] does.
fn replace_with_stand_in(holder: &Holder, answers: Vec<HolderMessage>) -> Arc<AtomicUsize> {
    kill_holder(holder);
    fs::remove_file(&holder.paths.socket).unwrap();
    stand_in_for_holder(&holder.paths.socket, answers)
}

/// As [`open_with_failed_removal`] does, with an ephemeral Terminal, which has only an index record.
fn open_ephemeral_with_failed_removal(log_mark: u64) -> FailedRemoval {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let marker = at.repo.join("exit-now");
    let terminal = at
        .steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: at.repo.clone(),
            kind: TerminalKind::SignIn,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), exit_once_created(&marker)],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: None,
        })
        .unwrap()
        .id;
    let holder = registered(&home, &terminal).pop().unwrap();
    fail_deletes(&at.steady, "index_records");
    fs::write(&marker, "").unwrap();
    wait_for_remove_failure(log_mark, &terminal);
    (home, at, terminal, holder)
}

/// Removing a persisted Terminal sends the supervisor an event, and removing an ephemeral one
/// doesn't.
const OPEN_EACH_WITH_FAILED_REMOVAL: [fn(u64) -> FailedRemoval; 2] =
    [open_with_failed_removal, open_ephemeral_with_failed_removal];

#[test]
fn a_removed_terminals_holder_that_fails_to_stop_is_tried_again() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    for open_with_failed_removal in OPEN_EACH_WITH_FAILED_REMOVAL {
        let (home, at, terminal, holder) = open_with_failed_removal(log_mark);
        // `LinkQueued` is no answer to a `Hello`, so the first stop fails.
        replace_with_stand_in(&holder, vec![HolderMessage::LinkQueued]);
        assert!(!home.spools().is_empty());

        allow_updates(&at.steady);

        wait_for_removed(&home, &at.steady, &terminal, &holder.id);
        assert!(home.spools().is_empty());
    }
}

#[test]
fn a_removed_terminals_holder_that_rejects_steady_is_tried_once_and_left() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    for open_with_failed_removal in OPEN_EACH_WITH_FAILED_REMOVAL {
        let (_home, at, terminal, holder) = open_with_failed_removal(log_mark);
        let rejected = HolderMessage::Rejected {
            protocol_version: PROTOCOL_VERSION + 1,
            reason: "unsupported protocol version".to_owned(),
        };
        // Twice, so that a second try would be answered and counted.
        let connections = replace_with_stand_in(&holder, vec![rejected.clone(), rejected]);

        allow_updates(&at.steady);

        wait_for("the stop to be tried", || {
            (connections.load(Ordering::SeqCst) > 0).then_some(())
        });
        // A retry would come 50 ms after the failed stop.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(connections.load(Ordering::SeqCst), 1);
        let (_, row) = terminal_and_holder_rows(&at.steady, &terminal, &holder.id);
        assert!(row.is_some());
    }
}

#[test]
fn an_ephemeral_sign_in_terminal_retries_removal_and_fires_on_ended_once() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let marker = at.repo.join("signin-done");
    let (ended_tx, ended_rx) = mpsc::channel();
    let signin = at
        .steady
        .terminals()
        .spawn(SpawnTerminal {
            project_id: None,
            thread_id: None,
            cwd: at.repo.clone(),
            kind: TerminalKind::SignIn,
            command: TerminalCommand::Exec {
                program: PathBuf::from("/bin/sh"),
                args: vec!["-c".to_owned(), exit_once_created(&marker)],
                env_remove: Vec::new(),
                env: BTreeMap::new(),
            },
            ephemeral: true,
            on_exit: TerminalOnExit::Close,
            size: None,
            placement: None,
            on_ended: Some(Box::new(move |reason| {
                let _ = ended_tx.send(reason);
            })),
        })
        .unwrap();
    wait_for_index_record(&at.client, at.index, &signin.id, "sign_in running", |r| {
        r.kind == TerminalKind::SignIn && r.ephemeral
    });
    let holder = registered(&home, &signin.id).pop().unwrap();

    fail_deletes(&at.steady, "index_records");
    fs::write(&marker, "").unwrap();
    wait_for_remove_failure(log_mark, &signin.id);

    assert_eq!(
        ended_rx.recv_timeout(PATIENCE).expect("sign_in on_ended"),
        TerminalEndReason::Exited { code: 0 }
    );
    let record = terminal_record_from_index(&at.client, at.index, &signin.id).unwrap();
    assert_eq!(record.state, TerminalState::Running);
    let (_, db_holder) = terminal_and_holder_rows(&at.steady, &signin.id, &holder.id);
    assert_eq!(db_holder.unwrap().state, HolderState::Running);

    allow_updates(&at.steady);
    wait_for_index_record_absent(&at.client, at.index, &signin.id, "sign_in removed");
    wait_for("the sign_in holder row and socket to be removed", || {
        let (_, db_holder) = terminal_and_holder_rows(&at.steady, &signin.id, &holder.id);
        (db_holder.is_none() && home.holder_sockets().is_empty()).then_some(())
    });
    assert!(
        ended_rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "on_ended must not fire twice when removal is retried"
    );
}

#[test]
fn a_disconnected_ephemeral_terminal_is_removed_once_storage_works_again() {
    let log_mark = capture_runner_tracing_mark().expect("tracing capture should install");
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let popup = open(
        &at.client,
        TerminalOpen {
            cwd: Some(at.repo.to_string_lossy().into_owned()),
            command: Some("sleep 60".to_owned()),
            ephemeral: true,
            ..TerminalOpen::default()
        },
    );
    wait_for_index_record(&at.client, at.index, &popup, "popup running", |r| {
        r.ephemeral
    });
    let holder = registered(&home, &popup).pop().unwrap();

    fail_deletes(&at.steady, "index_records");
    kill_holder(&holder);
    wait_for_remove_failure(log_mark, &popup);

    let record = terminal_record_from_index(&at.client, at.index, &popup).unwrap();
    assert_eq!(record.state, TerminalState::Running);
    let (_, db_holder) = terminal_and_holder_rows(&at.steady, &popup, &holder.id);
    assert_eq!(db_holder.unwrap().state, HolderState::Running);

    allow_updates(&at.steady);
    wait_for_index_record_absent(&at.client, at.index, &popup, "disconnected popup removed");
    wait_for("the popup holder row and socket to be removed", || {
        let (_, db_holder) = terminal_and_holder_rows(&at.steady, &popup, &holder.id);
        (db_holder.is_none() && home.holder_sockets().is_empty()).then_some(())
    });
}

#[test]
fn an_ephemeral_terminal_is_removed_and_its_close_answered_in_one_transaction() {
    let home = Home::new();
    let steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let popup = open(
        &client,
        TerminalOpen {
            cwd: Some(home.paths().data.to_string_lossy().into_owned()),
            command: Some("sleep 60".to_owned()),
            ephemeral: true,
            ..TerminalOpen::default()
        },
    );
    close_despite_a_storage_failure(&home, &steady, &client, &popup, RECORDING_THE_CLOSE);
}

#[test]
fn terminal_close_kills_a_program_that_ignores_sighup_after_5_seconds() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let stubborn = open(
        &at.client,
        at.in_new_tab(format!(
            "trap '' HUP; {}; while true; do sleep 1; done",
            write_script_output("echo $$", &at.repo.join("pid"))
        )),
    );
    let pid: libc::pid_t = wait_for_file(&at.repo, "pid").trim().parse().unwrap();

    let started = Instant::now();
    close(&at.client, &stubborn);
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(4500), "killed after {took:?}");
    at.wait_for_layout(&[]);
    wait_for("the program to be gone", || {
        // SAFETY: `kill` takes no pointers, and signal 0 only checks whether the process exists.
        (unsafe { libc::kill(pid, 0) } == -1).then_some(())
    });
}

#[test]
fn terminal_open_runs_in_the_given_cwd_else_the_threads_else_the_projects_else_home() {
    let home = Home::new();
    let user_home = user_home(&home);
    let at = Opened::new(&home, options_with_home(&home, Some(&user_home)));
    let given = home.paths().data.join("given");
    fs::create_dir_all(&given).unwrap();
    let given = fs::canonicalize(given).unwrap();

    let in_thread = TerminalOpen {
        project_id: Some(at.project.clone()),
        thread_id: Some(at.thread.clone()),
        ..TerminalOpen::default()
    };
    let in_project = TerminalOpen {
        project_id: Some(at.project.clone()),
        ..TerminalOpen::default()
    };
    let in_given = TerminalOpen {
        cwd: Some(given.to_string_lossy().into_owned()),
        ..in_thread.clone()
    };
    for (index, (request, expected)) in [
        (in_given, &given),
        (in_thread, &at.thread_dir),
        (in_project, &at.repo),
        (TerminalOpen::default(), &user_home),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("cwd-{index}");
        let terminal = open(
            &at.client,
            TerminalOpen {
                command: Some(write_script_output("pwd -P", &at.repo.join(&name))),
                on_exit: TerminalOnExit::Close,
                ephemeral: true,
                ..request
            },
        );
        let cwd = wait_for_file(&at.repo, &name);
        assert_eq!(Path::new(cwd.trim_end()), expected);
        wait_for_index_record_absent(&at.client, at.index, &terminal, "it ended");
    }
}

#[test]
fn terminal_open_without_a_command_starts_an_interactive_shell() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let shell = open(
        &at.client,
        TerminalOpen {
            command: None,
            ..at.in_new_tab("")
        },
    );
    let record = wait_for_index_record(&at.client, at.index, &shell, "running", |_| true);
    assert_eq!(record.kind, TerminalKind::Shell);
    assert_eq!(record.on_exit, TerminalOnExit::Keep);

    let view = ViewMirror::attach(&at.client, &shell, size(80, 24));
    let command = write_script_output("echo hello", &at.repo.join("typed"));
    at.client
        .terminal_input(view.sub, format!("{command}\n").as_bytes());
    assert_eq!(wait_for_file(&at.repo, "typed"), "hello\n");
}

#[test]
fn terminal_open_refuses_a_bad_input_file() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let input = |name: &str, len: usize| {
        Some(TerminalInputFile {
            name: name.to_owned(),
            bytes: vec![b'a'; len],
        })
    };
    let long_name = "x".repeat(MAX_INPUT_FILE_NAME_LEN + 1);
    for (name, len) in [
        ("../escape", 1),
        ("sub/file", 1),
        ("..", 1),
        ("", 1),
        ("bad\nname", 1),
        (long_name.as_str(), 1),
        ("huge", MAX_INPUT_FILE_LEN + 1),
    ] {
        let request = TerminalOpen {
            input_file: input(name, len),
            ..at.in_new_tab("cat {file}")
        };
        assert_eq!(
            open_error(&at.client, request),
            ErrorCode::InvalidInputFile,
            "{name:?} of {len} bytes"
        );
    }
    let no_command = TerminalOpen {
        input_file: input("a.txt", 1),
        command: None,
        ..at.in_new_tab("")
    };
    assert_eq!(
        open_error(&at.client, no_command),
        ErrorCode::InvalidInputFile
    );
    let unplaceable = TerminalOpen {
        input_file: input("a.txt", 1),
        placement: Some(TerminalOpenPlacement::Split {
            terminal_id: TerminalId::new("trm_missing"),
            direction: SplitDirection::Beside,
        }),
        ..at.in_new_tab("cat {file}")
    };
    assert_eq!(
        open_error(&at.client, unplaceable),
        ErrorCode::UnknownTerminal
    );
    let left = fs::read_dir(home.paths().terminal_inputs()).map_or(0, Iterator::count);
    assert_eq!(left, 0);
}

/// Opens a Terminal that writes the path it gets for `{file}`, copies the file and then waits
/// for the file `go`. Returns the Terminal and that path.
fn open_with_input(at: &Opened, name: &str, on_exit: TerminalOnExit) -> (TerminalId, PathBuf) {
    let out = |file: &str| at.repo.join(file);
    let terminal = open(
        &at.client,
        TerminalOpen {
            on_exit,
            input_file: Some(TerminalInputFile {
                name: name.to_owned(),
                bytes: b"line 1\n\xff'$HOME'\n".to_vec(),
            }),
            ..at.in_new_tab(format!(
                "{} && {}; {}; {}",
                write_script_output("cat {file}", &out("copy")),
                write_script_output("printf %s {file}", &out("path")),
                wait_file_script(&at.repo, "go"),
                write_script_output("cat {file}", &out("late-copy")),
            ))
        },
    );
    (terminal, PathBuf::from(wait_for_file(&at.repo, "path")))
}

#[test]
fn an_input_file_is_private_quoted_and_deleted_when_the_terminal_ends() {
    for on_exit in [TerminalOnExit::Keep, TerminalOnExit::Close] {
        let home = Home::new();
        let at = Opened::new(&home, steady_options(&home));
        let name = r"my 'scroll' $HOME $(touch pwned) `touch pwned`.diff";
        let (terminal, path) = open_with_input(&at, name, on_exit);

        assert!(path.starts_with(&home.paths().runtime), "{path:?}");
        assert!(path.to_string_lossy().ends_with(name), "{path:?}");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert_eq!(
            fs::read(at.repo.join("copy")).unwrap(),
            b"line 1\n\xff'$HOME'\n"
        );
        assert!(!at.thread_dir.join("pwned").exists());

        fs::write(at.repo.join("go"), "").unwrap();
        wait_for("the input file to be deleted", || {
            (!path.exists()).then_some(())
        });
        match on_exit {
            TerminalOnExit::Keep => at.wait_for_layout(&[&terminal]),
            _ => at.wait_for_layout(&[]),
        };
    }
}

#[test]
fn an_input_file_is_deleted_when_the_terminal_is_closed() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let (terminal, path) = open_with_input(&at, "a.txt", TerminalOnExit::Keep);
    assert!(path.exists());
    close(&at.client, &terminal);
    assert!(!path.exists());
}

#[test]
fn an_input_file_outlives_steady_but_not_its_terminal() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let (terminal, path) = open_with_input(&at, "a.txt", TerminalOnExit::Close);
    let orphan = home.paths().terminal_inputs().join("trm_gone-b.txt");
    fs::write(&orphan, "").unwrap();

    drop(at.client);
    drop(at.steady);
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    assert!(!orphan.exists());
    assert!(path.exists());

    fs::write(at.repo.join("go"), "").unwrap();
    wait_for("the file to be read again", || {
        at.repo.join("late-copy").exists().then_some(())
    });
    assert_eq!(
        fs::read(at.repo.join("late-copy")).unwrap(),
        b"line 1\n\xff'$HOME'\n"
    );
    wait_for_index_record_absent(&client, index, &terminal, "it ended");
    assert!(!path.exists());
}

#[test]
fn an_ephemeral_terminal_needs_no_project_and_ends_after_10_minutes_without_a_view() {
    let home = Home::new();
    let _steady = home.start(options_with_home(&home, None));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let dir = home.paths().data.clone();
    let popup = |cwd: Option<&Path>| TerminalOpen {
        cwd: cwd.map(|cwd| cwd.to_string_lossy().into_owned()),
        command: Some(format!(
            "{}; sleep 60",
            write_script_output("printf %s {file}", &dir.join("path"))
        )),
        input_file: Some(TerminalInputFile {
            name: "run.log".to_owned(),
            bytes: b"log".to_vec(),
        }),
        ephemeral: true,
        ..TerminalOpen::default()
    };

    // Without a `HOME` either, only one that names its cwd can start.
    assert_eq!(open_error(&client, popup(None)), ErrorCode::InvalidCwd);
    let terminal = open(&client, popup(Some(&dir)));
    let record = wait_for_index_record(&client, index, &terminal, "running", |_| true);
    assert!(record.ephemeral);
    assert_eq!((record.project_id, record.thread_id), (None, None));
    let input = PathBuf::from(wait_for_file(&dir, "path"));
    assert!(input.exists());

    home.advance_clock(EPHEMERAL_IDLE_TIMEOUT);
    wait_for_index_record_absent(&client, index, &terminal, "it timed out");
    assert!(!input.exists());
}

#[test]
fn only_a_terminal_that_is_not_ephemeral_counts_as_running_a_program() {
    let home = Home::new();
    let at = Opened::new(&home, steady_options(&home));
    let ephemeral = open(
        &at.client,
        TerminalOpen {
            ephemeral: true,
            placement: None,
            ..at.in_new_tab("sleep 60")
        },
    );
    let record = wait_for_index_record(&at.client, at.index, &ephemeral, "running", |_| true);
    assert_eq!(record.thread_id.as_ref(), Some(&at.thread));
    assert!(!at.runs_a_program());
    assert!(at.open_items().terminals.is_empty());

    let command = open(&at.client, at.in_new_tab(wait_file_script(&at.repo, "go")));
    assert!(at.runs_a_program());
    fs::write(at.repo.join("go"), "").unwrap();
    wait_for_index_record(&at.client, at.index, &command, "ended", |record| {
        matches!(record.state, TerminalState::Ended { .. })
    });
    assert!(!at.runs_a_program());

    let shell = open(
        &at.client,
        TerminalOpen {
            command: None,
            ..at.in_new_tab("")
        },
    );
    let view = ViewMirror::attach(&at.client, &shell, size(80, 24));
    assert!(!at.runs_a_program());
    // The holder looks for the foreground program when there is output.
    let wait_until_runs = |expected: bool, input: &[u8]| {
        wait_for("the foreground program", || {
            at.client.terminal_input(view.sub, input);
            thread::sleep(Duration::from_millis(50));
            (at.runs_a_program() == expected).then_some(())
        });
    };
    at.client.terminal_input(view.sub, b"set -m; cat\n");
    wait_until_runs(true, b"ping\n");
    at.client.terminal_input(view.sub, b"\x04");
    wait_until_runs(false, b"\n");
}
