//! Seam 3 holder integration tests: real detached `steady hold` processes driven through
//! the public `stead-holder` client API.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use stead_holder::client::{
    ClientError, HolderClient, HolderSpawnRequest, LinkClient, SpawnSpec, spawn_detached,
};
use stead_holder::paths::{HolderId, HolderPaths, SOCKET_ENV};
use stead_holder::pipe::HoldStarted;
use stead_holder::protocol::{
    self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION, Role, Signal,
};
use stead_holder::spool::{
    CommandId, ExitStatus, LinkId, OutputStream, Record, Seq, Spool, SpoolError, SpooledRecord,
};

const TIMEOUT: Duration = Duration::from_secs(25);

/// Isolated scratch directory that tracks any spawned holder PIDs so Drop cleans them up
/// even if a test fails.
struct Scratch {
    root: PathBuf,
    holder_pids: Vec<u32>,
}

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short name so Unix socket paths stay well under macOS's 104-byte sun_path limit.
        let root = std::env::temp_dir().join(format!(
            "sh-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            holder_pids: Vec::new(),
        }
    }

    fn runtime_dir(&self) -> PathBuf {
        self.root.join("rt")
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("st")
    }

    fn holder_paths(&self, id: &HolderId) -> HolderPaths {
        HolderPaths::from_dirs(&self.runtime_dir(), &self.state_dir(), id)
    }

    fn spawn_request(&self, id: &str, spawn: SpawnSpec) -> HolderSpawnRequest {
        let id = HolderId::new(id).unwrap();
        let paths = self.holder_paths(&id);
        HolderSpawnRequest::new(env!("CARGO_BIN_EXE_steady"), id, paths, spawn)
    }

    fn track(&mut self, pid: u32) {
        self.holder_pids.push(pid);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for &pid in &self.holder_pids {
            // SAFETY: Cleaning up holder processes started by this test.
            unsafe {
                let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sh_spec(cwd: &Path, script: &str) -> SpawnSpec {
    SpawnSpec::new("/bin/sh", cwd).args(["-c", script])
}

fn process_exists(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    predicate()
}

fn read_until_exit(
    client: &mut HolderClient,
) -> (Vec<u8>, Vec<u8>, Vec<CommandId>, Seq, ExitStatus) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut inputs = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for exit record");
        match client.next_message_timeout(remaining).unwrap() {
            Some(HolderMessage::Record(rec)) => match rec.record {
                Record::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => stdout.extend_from_slice(&bytes),
                Record::Output {
                    stream: OutputStream::Stderr,
                    bytes,
                } => stderr.extend_from_slice(&bytes),
                Record::InputWritten { command_id } => inputs.push(command_id),
                Record::Exit { status } => return (stdout, stderr, inputs, rec.seq, status),
                Record::LinkFrame { .. } | Record::Unknown { .. } => {}
            },
            Some(other) => panic!("unexpected holder message: {other:?}"),
            None => panic!("holder closed connection before exit record"),
        }
    }
}

#[test]
fn steady_hold_detaches_with_setsid_and_uses_xdg_paths() {
    let mut scratch = Scratch::new("xdg");
    let xdg_runtime = scratch.root.join("xr");
    let xdg_state = scratch.root.join("xs");

    let output = Command::new(env!("CARGO_BIN_EXE_steady"))
        .args([
            "hold",
            "--id",
            "xdg-1",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ok'",
        ])
        .env_remove("STEAD_HOME")
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("XDG_STATE_HOME", &xdg_state)
        .output()
        .expect("run steady hold");
    assert!(
        output.status.success(),
        "steady hold failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let started: HoldStarted = serde_json::from_slice(&output.stdout).expect("valid JSON");
    scratch.track(started.pid);

    let expected_socket = xdg_runtime.join("stead/h/xdg-1.sock");
    let expected_spool = xdg_state.join("stead/holders/xdg-1.spool");
    assert_eq!(started.socket, expected_socket);
    assert_eq!(started.spool, expected_spool);
    assert!(expected_socket.exists());
    assert!(expected_spool.exists());
    assert_eq!(
        fs::metadata(expected_socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&expected_socket).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Detached: new session (setsid), and forked again so not that session's leader.
    // SAFETY: getsid(2) is read-only.
    let (ours, theirs) = unsafe { (libc::getsid(0), libc::getsid(started.pid as libc::pid_t)) };
    assert_ne!(theirs, -1);
    assert_ne!(ours, theirs, "holder must run in its own session");
    assert_ne!(
        theirs, started.pid as libc::pid_t,
        "double-forked holder must not be a session leader"
    );

    let mut client = HolderClient::connect(&expected_socket).unwrap();
    assert_eq!(client.protocol_version(), PROTOCOL_VERSION);
    client.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(stdout, b"ok");
    assert!(stderr.is_empty());
    assert_eq!(status, ExitStatus::Code(0));

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!expected_spool.exists());
    assert!(!expected_socket.exists());
    assert!(wait_until(TIMEOUT, || !process_exists(started.pid)));
}

/// Helper invoked in a child process by `spool_survives_client_kill_and_holder_keeps_running`
/// so the test can send a real `SIGKILL` to a live connected client process.
#[test]
#[ignore = "helper process invoked by spool_survives_client_kill_and_holder_keeps_running"]
fn helper_client_process_for_sigkill() {
    let socket = PathBuf::from(std::env::var_os("STEAD_TEST_HOLDER_SOCKET").unwrap());
    let ready = PathBuf::from(std::env::var_os("STEAD_TEST_CLIENT_READY").unwrap());
    let mut client = HolderClient::connect(&socket).unwrap();
    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("part1\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected output record");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }
    fs::write(&ready, b"ready").unwrap();
    // Stay connected without acknowledging until the parent kills us with SIGKILL.
    thread::sleep(Duration::from_secs(60));
}

#[test]
fn spool_survives_client_kill_and_holder_keeps_running() {
    let mut scratch = Scratch::new("kill");
    let trigger = scratch.root.join("go");
    let client_ready = scratch.root.join("client_ready");
    let script = format!(
        "printf 'part1\\n'; while [ ! -f '{}' ]; do sleep 0.02; done; printf 'part2\\n'",
        trigger.display()
    );
    let req = scratch.spawn_request("kill-1", sh_spec(&scratch.root, &script));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Launch a real separate OS client process, wait until it has read part1, then SIGKILL it.
    let mut client_proc = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_client_process_for_sigkill",
            "--ignored",
            "--nocapture",
        ])
        .env("STEAD_TEST_HOLDER_SOCKET", &spawned.paths.socket)
        .env("STEAD_TEST_CLIENT_READY", &client_ready)
        .spawn()
        .expect("spawn helper client process");

    assert!(
        wait_until(TIMEOUT, || client_ready.exists()),
        "helper client never received part1"
    );
    // Kill the connected client process with SIGKILL before it acknowledges anything.
    client_proc.kill().unwrap();
    let status = client_proc.wait().unwrap();
    assert!(!status.success());

    // Holder still holds the spool lock while running.
    assert!(matches!(
        Spool::open(&spawned.paths.spool),
        Err(SpoolError::Locked)
    ));

    // Trigger part2 while NO client is connected.
    fs::write(&trigger, b"1").unwrap();

    // Reconnect with a brand-new client and read everything from cursor 0.
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(stdout, b"part1\npart2\n");
    assert!(stderr.is_empty());
    assert_eq!(status, ExitStatus::Code(0));

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!spawned.paths.spool.exists());
}

#[test]
fn reattach_reads_from_cursor_without_gaps_or_duplicates() {
    let mut scratch = Scratch::new("cur");
    let script = "\
i=1
while [ $i -le 10 ]; do
    printf 'line-%02d\\n' $i
    i=$((i + 1))
done
IFS= read -r _
while [ $i -le 20 ]; do
    printf 'line-%02d\\n' $i
    i=$((i + 1))
done
";
    let req = scratch.spawn_request("cur-1", sh_spec(&scratch.root, script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client1.read_from(0).unwrap();
    let mut first_half = Vec::new();
    let mut seqs_seen = Vec::new();
    while !String::from_utf8_lossy(&first_half).contains("line-10\n") {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        seqs_seen.push(rec.seq);
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            first_half.extend_from_slice(&bytes);
        }
    }
    let last_seq_client1 = *seqs_seen.last().unwrap();
    // Acknowledge up to the first record (seq 1) and disconnect.
    client1.acknowledge(1).unwrap();
    // Give the holder a moment to process the ack before disconnecting, or verify via cursor check.
    drop(client1);

    // Reconnect and check CursorOutOfRange for cursors outside [acknowledged, last].
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    // Wait until ack 1 is reflected (or test ahead cursor immediately).
    client2.read_from(last_seq_client1 + 50).unwrap();
    let msg = client2.next_message_timeout(TIMEOUT).unwrap();
    assert!(
        matches!(
            msg,
            Some(HolderMessage::CursorOutOfRange { cursor, .. }) if cursor == last_seq_client1 + 50
        ),
        "expected CursorOutOfRange for ahead cursor, got {msg:?}"
    );

    // Also acknowledge last_seq_client1, then test a behind cursor (cursor 0 < ack).
    if last_seq_client1 >= 1 {
        client2.acknowledge(last_seq_client1).unwrap();
        client2.read_from(0).unwrap();
        let behind = client2.next_message_timeout(TIMEOUT).unwrap();
        assert!(
            matches!(
                behind,
                Some(HolderMessage::CursorOutOfRange {
                    cursor: 0,
                    acknowledged,
                    ..
                }) if acknowledged == last_seq_client1
            ),
            "expected CursorOutOfRange for behind cursor, got {behind:?}"
        );
    }

    // Now resume from exact `last_seq_client1` and trigger the second half.
    client2.read_from(last_seq_client1).unwrap();
    client2
        .write_input(CommandId::new("cmd-more"), b"go\n")
        .unwrap();

    let mut second_half = Vec::new();
    let exit_seq = loop {
        let Some(HolderMessage::Record(rec)) = client2.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        seqs_seen.push(rec.seq);
        match rec.record {
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => second_half.extend_from_slice(&bytes),
            Record::Exit { status } => {
                assert_eq!(status, ExitStatus::Code(0));
                break rec.seq;
            }
            _ => {}
        }
    };

    // Verify strictly consecutive seqs with zero gaps and zero duplicates.
    let expected_seqs: Vec<Seq> = (1..=exit_seq).collect();
    assert_eq!(seqs_seen, expected_seqs);

    // Verify combined stdout has lines 1..=20 in order with no gaps or duplicates.
    let mut combined = first_half;
    combined.extend_from_slice(&second_half);
    let expected_output: String = (1..=20).map(|i| format!("line-{i:02}\n")).collect();
    assert_eq!(String::from_utf8(combined).unwrap(), expected_output);

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn input_is_written_once_despite_resends_and_reconnects() {
    let mut scratch = Scratch::new("once");
    let log_path = scratch.root.join("stdin.log");
    let script = format!(
        "\
while IFS= read -r line; do
    printf '%s\\n' \"$line\" >> '{}'
    printf 'echo:%s\\n' \"$line\"
    if [ \"$line\" = 'quit' ]; then
        break
    fi
done
",
        log_path.display()
    );
    let req = scratch.spawn_request("once-1", sh_spec(&scratch.root, &script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client1.read_from(0).unwrap();
    // Send the same command id three times in rapid succession.
    for _ in 0..3 {
        client1
            .write_input(CommandId::new("cmd-1"), b"alpha\n")
            .unwrap();
    }

    // Wait until we see both InputWritten("cmd-1") and the child's echo.
    let mut seen_input_written = Vec::new();
    let mut seen_stdout = Vec::new();
    let mut cursor = 0;
    while !(seen_input_written.contains(&CommandId::new("cmd-1"))
        && String::from_utf8_lossy(&seen_stdout).contains("echo:alpha\n"))
    {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        cursor = rec.seq;
        match rec.record {
            Record::InputWritten { command_id } => seen_input_written.push(command_id),
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => seen_stdout.extend_from_slice(&bytes),
            _ => {}
        }
    }

    // Disconnect and reconnect, re-sending cmd-1 again alongside new commands.
    drop(client1);
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(cursor).unwrap();
    client2
        .write_input(CommandId::new("cmd-1"), b"alpha\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-2"), b"beta\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-2"), b"beta\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-3"), b"quit\n")
        .unwrap();

    let (stdout2, stderr2, inputs2, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(status, ExitStatus::Code(0));
    assert!(stderr2.is_empty());

    seen_input_written.extend(inputs2);
    assert_eq!(
        seen_input_written,
        [
            CommandId::new("cmd-1"),
            CommandId::new("cmd-2"),
            CommandId::new("cmd-3"),
        ]
    );

    seen_stdout.extend_from_slice(&stdout2);
    assert_eq!(
        String::from_utf8(seen_stdout).unwrap(),
        "echo:alpha\necho:beta\necho:quit\n"
    );

    // The child's own stdin log proves each command reached stdin exactly once.
    let recorded_stdin = fs::read_to_string(&log_path).unwrap();
    assert_eq!(recorded_stdin, "alpha\nbeta\nquit\n");

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn exit_status_is_retained_until_acknowledged_then_cleaned_up() {
    let mut scratch = Scratch::new("exit");
    let script = "printf 'out-bytes'; printf 'err-bytes' >&2; exit 42";
    let req = scratch.spawn_request("exit-1", sh_spec(&scratch.root, script));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Client 1 reads the full output + exit record, then disconnects WITHOUT acknowledging.
    {
        let mut client1 = HolderClient::connect(&spawned.paths.socket).unwrap();
        client1.read_from(0).unwrap();
        let (stdout, stderr, _, _, status) = read_until_exit(&mut client1);
        assert_eq!(stdout, b"out-bytes");
        assert_eq!(stderr, b"err-bytes");
        assert_eq!(status, ExitStatus::Code(42));
    }

    // The holder stays up until the exit is acknowledged, so client 2 reconnects and still
    // receives everything including Exit(Code(42)).
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(stdout, b"out-bytes");
    assert_eq!(stderr, b"err-bytes");
    assert_eq!(status, ExitStatus::Code(42));
    assert!(exit_seq >= 2);

    // Acknowledging exit_seq deletes spool and socket and ends the holder.
    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!spawned.paths.spool.exists());
    assert!(!spawned.paths.socket.exists());
    assert!(wait_until(TIMEOUT, || !process_exists(spawned.pid)));
}

#[test]
fn continuous_output_flows_while_disconnected_without_pipe_stall_or_stdin_eof() {
    let mut scratch = Scratch::new("burst");
    let marker = scratch.root.join("burst_done");
    // Build a 1 KiB block using pure POSIX sh, write 512 KiB to stdout and 128 KiB to stderr
    // (far exceeding Linux 64 KiB and macOS 16 KiB pipe capacities), create the marker file,
    // and then read one line from stdin to prove stdin did NOT hit EOF while disconnected.
    let script = format!(
        "\
b='0123456789abcdef'
b=\"$b$b$b$b\"
b=\"$b$b$b$b\"
b=\"$b$b$b$b\"
i=0
while [ $i -lt 512 ]; do
    printf '%s' \"$b\"
    i=$((i + 1))
done
j=0
while [ $j -lt 128 ]; do
    printf '%s' \"$b\" >&2
    j=$((j + 1))
done
printf 'done' > '{}'
if IFS= read -r token; then
    printf 'stdin:%s\\n' \"$token\"
else
    printf 'stdin:EOF\\n'
fi
",
        marker.display()
    );

    let req = scratch.spawn_request("burst-1", sh_spec(&scratch.root, &script));
    // Spawn detached with ZERO clients connected.
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Wait for the child to finish writing all 640 KiB while no client is connected.
    assert!(
        wait_until(TIMEOUT, || marker.exists()),
        "child stalled while disconnected (marker never created)"
    );

    // Now connect, send input on stdin, and drain the entire spool.
    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(0).unwrap();
    client
        .write_input(CommandId::new("cmd-open"), b"still-alive\n")
        .unwrap();

    let (stdout, stderr, inputs, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Code(0));
    assert_eq!(inputs, [CommandId::new("cmd-open")]);

    let block = "0123456789abcdef".repeat(64);
    assert_eq!(block.len(), 1024);
    let mut expected_stdout = block.repeat(512).into_bytes();
    expected_stdout.extend_from_slice(b"stdin:still-alive\n");
    let expected_stderr = block.repeat(128).into_bytes();

    assert_eq!(stdout.len(), expected_stdout.len());
    assert_eq!(stdout, expected_stdout);
    assert_eq!(stderr.len(), expected_stderr.len());
    assert_eq!(stderr, expected_stderr);

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn newer_steady_connection_replaces_older_and_rejected_does_not() {
    let mut scratch = Scratch::new("repl");
    let script = "\
while IFS= read -r line; do
    printf 'got:%s\\n' \"$line\"
    [ \"$line\" = 'done' ] && break
done
";
    let req = scratch.spawn_request("repl-1", sh_spec(&scratch.root, script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    client1.read_from(0).unwrap();

    // Incompatible protocol versions (both pre-v1 and future) must be Rejected and must NOT kick client1.
    for hello in [
        ClientMessage::Hello {
            protocol_version: 0,
            role: Role::Steady,
        },
        ClientMessage::Hello {
            protocol_version: 99,
            role: Role::Steady,
        },
        ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Unknown(9),
        },
    ] {
        let mut raw = UnixStream::connect(&spawned.paths.socket).unwrap();
        raw.write_all(&protocol::encode(&hello).unwrap()).unwrap();
        raw.flush().unwrap();
        let mut decoder = Decoder::<HolderMessage>::new();
        let mut buf = [0u8; 1024];
        let n = raw.read(&mut buf).unwrap();
        decoder.push(&buf[..n]);
        let reply = decoder.next_message().unwrap();
        assert!(
            matches!(
                reply,
                Some(HolderMessage::Rejected {
                    protocol_version: PROTOCOL_VERSION,
                    ..
                })
            ),
            "expected Rejected, got {reply:?}"
        );
    }

    // client1 is still alive and receiving records.
    client1
        .write_input(CommandId::new("c1"), b"hello\n")
        .unwrap();
    let mut c1_stdout = Vec::new();
    let mut input_written = false;
    let mut cursor = 0;
    // The echo can be recorded before InputWritten, so drain both.
    while !(input_written && String::from_utf8_lossy(&c1_stdout).contains("got:hello\n")) {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("client1 should still be active");
        };
        cursor = rec.seq;
        match rec.record {
            Record::InputWritten { .. } => input_written = true,
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => c1_stdout.extend_from_slice(&bytes),
            _ => {}
        }
    }

    // Connecting a newer valid Steady client replaces client1 cleanly.
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(client1.next_message_timeout(TIMEOUT).unwrap(), None);

    client2.read_from(cursor).unwrap();
    client2
        .write_input(CommandId::new("c2"), b"done\n")
        .unwrap();
    let (c2_stdout, _, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(c2_stdout, b"got:done\n");
    assert_eq!(status, ExitStatus::Code(0));

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn signal_delivers_to_child_and_records_signal_exit() {
    let mut scratch = Scratch::new("sig");
    // `exec sleep 60` replaces the shell so sleep itself is the direct child killed by SIGTERM.
    let script = "printf 'ready\\n'; exec sleep 60";
    let req = scratch.spawn_request("sig-1", sh_spec(&scratch.root, script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("ready\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected ready output");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }

    client.signal(Signal::Terminate).unwrap();
    let (_, _, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGTERM));

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn spawn_spec_applies_env_args_and_cwd_and_split_client_works() {
    let mut scratch = Scratch::new("spec");
    let workdir = scratch.root.join("sub/dir");
    fs::create_dir_all(&workdir).unwrap();
    let canonical_workdir = fs::canonicalize(&workdir).unwrap();

    let spec = SpawnSpec::new("/bin/sh", &workdir)
        .args(["-c", "printf '%s|%s|%s\\n' \"$(pwd)\" \"$STEAD_SECRET\" \"$1\"; IFS= read -r x; printf 'ack:%s\\n' \"$x\"", "sh", "arg-one"])
        .env("STEAD_SECRET", "top-secret-value");
    let req = scratch.spawn_request("spec-1", spec);
    let (client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    let (mut reader, writer) = client.split();
    writer.read_from(0).unwrap();

    let writer_thread = thread::spawn(move || {
        writer
            .write_input(CommandId::new("cmd-split"), b"ping\n")
            .unwrap();
        writer
    });

    let mut stdout = Vec::new();
    let exit_seq = loop {
        match reader.next_message_timeout(TIMEOUT).unwrap() {
            Some(HolderMessage::Record(rec)) => match rec.record {
                Record::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => stdout.extend_from_slice(&bytes),
                Record::Exit { status } => {
                    assert_eq!(status, ExitStatus::Code(0));
                    break rec.seq;
                }
                _ => {}
            },
            other => panic!("unexpected: {other:?}"),
        }
    };

    let expected = format!(
        "{}|top-secret-value|arg-one\nack:ping\n",
        canonical_workdir.display()
    );
    assert_eq!(String::from_utf8(stdout).unwrap(), expected);

    let writer = writer_thread.join().unwrap();
    writer.acknowledge(exit_seq).unwrap();
    assert_eq!(reader.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn spool_on_disk_retains_output_if_holder_crashes() {
    let mut scratch = Scratch::new("crash");
    let script = "printf 'before-crash\\n'; exec sleep 60";
    let req = scratch.spawn_request("crash-1", sh_spec(&scratch.root, script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("before-crash\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected output before crash");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }

    // Terminate child first so we don't leak a sleep process, wait for exit record, then SIGKILL holder.
    client.signal(Signal::Kill).unwrap();
    let (_, _, _, _, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGKILL));
    drop(client);

    // Now abruptly SIGKILL the holder before Steady acknowledges.
    // SAFETY: killing the holder started by this test.
    unsafe {
        libc::kill(spawned.pid as libc::pid_t, libc::SIGKILL);
    }
    assert!(wait_until(TIMEOUT, || !process_exists(spawned.pid)));

    // Steady can open the dead holder's spool directly and drain every record.
    let mut spool = Spool::open(&spawned.paths.spool).unwrap();
    let records = spool.read_from(0, usize::MAX).unwrap();
    let mut drained_stdout = Vec::new();
    let mut saw_exit = None;
    for rec in records {
        match rec.record {
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => drained_stdout.extend_from_slice(&bytes),
            Record::Exit { status } => saw_exit = Some(status),
            _ => {}
        }
    }
    assert_eq!(drained_stdout, b"before-crash\n");
    assert_eq!(saw_exit, Some(ExitStatus::Signal(libc::SIGKILL)));
}

#[test]
fn failed_spawn_cleans_up_files_and_duplicate_id_is_refused() {
    let mut scratch = Scratch::new("err");

    // Nonexistent binary must fail startup and leave no socket or spool behind.
    let bad_req = scratch.spawn_request(
        "bad-1",
        SpawnSpec::new("/definitely/no/such/stead-binary", &scratch.root),
    );
    let err = HolderClient::spawn(&bad_req)
        .err()
        .expect("spawn must fail");
    assert!(
        matches!(err, stead_holder::client::ClientError::SpawnFailed(_)),
        "{err}"
    );
    assert!(!bad_req.paths.socket.exists());
    assert!(!bad_req.paths.spool.exists());

    // Starting a second holder with an active holder's id must fail without disturbing the first.
    let req = scratch.spawn_request("dup-1", sh_spec(&scratch.root, "printf 'first\\n'"));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    let dup_err = spawn_detached(&req).unwrap_err();
    assert!(
        matches!(dup_err, stead_holder::client::ClientError::SpawnFailed(_)),
        "{dup_err}"
    );

    client.read_from(0).unwrap();
    let (stdout, _, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(stdout, b"first\n");
    assert_eq!(status, ExitStatus::Code(0));
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// The next record `client` reads.
fn next_record(client: &mut HolderClient) -> SpooledRecord {
    match client.next_message_timeout(TIMEOUT).unwrap() {
        Some(HolderMessage::Record(rec)) => rec,
        other => panic!("expected a record, got {other:?}"),
    }
}

#[test]
fn a_child_finds_its_holders_socket_in_its_environment() {
    let mut scratch = Scratch::new("env");
    let script = format!("printf '%s' \"${SOCKET_ENV}\"");
    let req = scratch.spawn_request("env-1", sh_spec(&scratch.root, &script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    client.read_from(0).unwrap();
    let (stdout, _, _, exit_seq, _) = read_until_exit(&mut client);
    assert_eq!(stdout, spawned.paths.socket.as_os_str().as_encoded_bytes());
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// Sends each frame over a link shim of its own, returning once the holder has queued it.
fn send_over_shims(socket: &Path, frames: &[&[u8]]) {
    for frame in frames {
        let mut shim = LinkClient::connect(socket).unwrap();
        shim.send(frame).unwrap();
    }
}

#[test]
fn frames_sent_while_steady_is_away_reach_it_in_order_and_intact() {
    let mut scratch = Scratch::new("away");
    let req = scratch.spawn_request("away-1", sh_spec(&scratch.root, "exec sleep 60"));
    // No Steady has ever connected while the first two frames are sent.
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);
    let first: [&[u8]; 2] = [
        br#"{"method":"tools/call"}"#,
        b"two\nlines and \x00\xff bytes\n",
    ];
    send_over_shims(&spawned.paths.socket, &first);

    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(0).unwrap();
    assert_eq!(next_link_frame(&mut client).1, first[0]);
    let second = next_record(&mut client);
    assert!(
        matches!(&second.record, Record::LinkFrame { bytes, .. } if bytes == first[1]),
        "{second:?}"
    );

    // Steady goes away, as it does to restart, and two more frames are sent meanwhile.
    client.acknowledge(second.seq).unwrap();
    client.close();
    send_over_shims(&spawned.paths.socket, &[b"third", b"fourth"]);

    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(second.seq).unwrap();
    assert_eq!(next_link_frame(&mut client).1, b"third");
    assert_eq!(next_link_frame(&mut client).1, b"fourth");

    client.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut client);
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// The next link frame among the records `client` reads, with the link it came over.
fn next_link_frame(client: &mut HolderClient) -> (LinkId, Vec<u8>) {
    loop {
        if let Record::LinkFrame { link, bytes } = next_record(client).record {
            return (link, bytes);
        }
    }
}

#[test]
fn steady_replies_reach_the_shim_that_sent_the_frame() {
    let mut scratch = Scratch::new("reply");
    let req = scratch.spawn_request("reply-1", sh_spec(&scratch.root, "exec sleep 60"));
    let (mut steady, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    steady.read_from(0).unwrap();

    // Two shims beside Steady, neither of which replaces it or the other.
    let mut first = LinkClient::connect(&spawned.paths.socket).unwrap();
    let mut second = LinkClient::connect(&spawned.paths.socket).unwrap();
    second.send(b"from second").unwrap();
    first.send(b"from first").unwrap();

    let (second_link, frame) = next_link_frame(&mut steady);
    assert_eq!(frame, b"from second");
    let (first_link, frame) = next_link_frame(&mut steady);
    assert_eq!(frame, b"from first");
    assert_ne!(first_link, second_link);

    steady.reply_link(first_link, b"to first").unwrap();
    steady
        .reply_link(second_link, b"to second\x00\xff")
        .unwrap();
    assert_eq!(
        first.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"to first"
    );
    assert_eq!(
        second.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"to second\x00\xff"
    );

    steady.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut steady);
    // The exit is the spool's last record, so nothing more is queued behind it.
    let late = first.send(b"after exit").unwrap_err();
    assert!(
        matches!(late, ClientError::NotQueued | ClientError::Io(_)),
        "{late}"
    );
    steady.acknowledge(exit_seq).unwrap();
    assert_eq!(steady.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn steady_link_broadcast_reaches_existing_and_later_shims() {
    let mut scratch = Scratch::new("bcast");
    let req = scratch.spawn_request("bcast-1", sh_spec(&scratch.root, "exec sleep 60"));
    let (steady, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    steady.read_from(0).unwrap();

    // Shim connected before broadcast receives it once Steady sends it.
    let mut early = LinkClient::connect(&spawned.paths.socket).unwrap();
    steady.broadcast_link(b"cache-1").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-1"
    );

    // Shim connected later receives the retained latest broadcast right away.
    let mut late = LinkClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-1"
    );

    // An updated broadcast reaches both connected shims and replaces the retained frame.
    steady.broadcast_link(b"cache-2").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );

    // Even while Steady is away, a newly connecting shim gets the last retained broadcast.
    steady.close();
    let mut while_away = LinkClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(
        while_away.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );

    // Reconnecting Steady broadcasts a fresh frame to all connected shims.
    let mut steady = HolderClient::connect(&spawned.paths.socket).unwrap();
    steady.read_from(0).unwrap();
    steady.broadcast_link(b"cache-3").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );
    assert_eq!(
        while_away.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );

    steady.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut steady);
    steady.acknowledge(exit_seq).unwrap();
    assert_eq!(steady.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn a_link_shim_with_no_holder_to_reach_fails() {
    let scratch = Scratch::new("nohold");
    let error = LinkClient::connect(scratch.root.join("gone.sock"))
        .err()
        .expect("connect must fail");
    assert!(matches!(error, ClientError::Io(_)), "{error}");
}

#[test]
fn rapid_concurrent_steady_replacements_always_receive_welcome() {
    let mut scratch = Scratch::new("race");
    let req = scratch.spawn_request("race-1", sh_spec(&scratch.root, "exec sleep 60"));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    let rounds = 100;
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|id| {
            let socket = spawned.paths.socket.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                for round in 0..rounds {
                    let client = HolderClient::connect(&socket).unwrap_or_else(|err| {
                        panic!("thread {id} round {round} failed handshake: {err:?}");
                    });
                    client.close();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    let mut final_client = HolderClient::connect(&spawned.paths.socket).unwrap();
    final_client.read_from(0).unwrap();
    final_client.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, status) = read_until_exit(&mut final_client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGKILL));
    final_client.acknowledge(exit_seq).unwrap();
    assert_eq!(final_client.next_message_timeout(TIMEOUT).unwrap(), None);
}
