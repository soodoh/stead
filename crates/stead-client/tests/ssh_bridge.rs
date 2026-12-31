//! The SSH bridge transport, with `ssh` replaced by a script. The script runs the remote command in
//! a shell, as sshd would, on a "remote machine" whose `PATH` is one directory of the test's. What
//! the test puts there as `steady` pumps its stdio to a socket, whose far end the test plays as
//! Steady by hand.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Keepalive, SshRoute};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, RequestBody, Response, ResponseBody};
use stead_protocol::{ControlFrame, Nonce, Ulid};

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(25);

/// It takes the options `stead` may pass, and knows one host.
const FAKE_SSH: &str = r#"#!/bin/bash
here=${0%/*}
echo run >> "$here/runs"
while getopts 'To:' _; do :; done
shift $((OPTIND - 1))
if [[ $1 != vps ]]; then
  echo "ssh: Could not resolve hostname $1" >&2
  exit 255
fi
shift
exec env PATH="$here/bin" /bin/bash -c "$*"
"#;

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn environment_id() -> Ulid {
    "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
}

fn config() -> ClientConfig {
    ClientConfig::local(build(), ClientKind::Stead)
}

/// A remote machine called `vps`, and the `ssh` that reaches it.
struct Remote {
    dir: PathBuf,
}

impl Remote {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "stead-ssh-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let remote = Self {
            dir: std::env::temp_dir().join(name),
        };
        fs::create_dir_all(remote.dir.join("bin")).unwrap();
        remote.write_script("ssh", FAKE_SSH);
        remote
    }

    fn write_script(&self, path: &str, script: &str) {
        let path = self.dir.join(path);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Installs a program on the remote machine's `PATH` that runs `body`.
    fn install(&self, program: &str, body: &str) {
        let script = format!("#!/bin/bash\nPATH=/usr/bin:/bin\nhere=${{0%/*/*}}\n{body}\n");
        self.write_script(&format!("bin/{program}"), &script);
    }

    /// Installs a program that is a bridge when it gets exactly these arguments. Each time it
    /// runs, the far end of its connection arrives.
    fn install_bridge(&self, program: &str, args: &[&str]) -> Receiver<ServerEnd> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let args: String = args.iter().map(|arg| format!("<{arg}>")).collect();
        self.install(
            program,
            &format!(
                r#"[[ $(printf '<%s>' "$@") == "{args}" ]] || exit 2
exec 3<>/dev/tcp/127.0.0.1/{port} 4<&0
cat <&4 >&3 &
cat <&3
kill $!
exit 1"#
            ),
        );
        let (accepted, connections) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let server_end = ServerEnd {
                    stream: stream.unwrap(),
                    decoder: length_prefixed::Decoder::new(),
                };
                if accepted.send(server_end).is_err() {
                    return;
                }
            }
        });
        connections
    }

    fn read(&self, file: &str) -> String {
        let text = fs::read_to_string(self.dir.join(file)).unwrap();
        text.trim().to_owned()
    }

    fn route(&self) -> SshRoute {
        SshRoute::new("vps").with_program(self.dir.join("ssh"))
    }

    /// How often `ssh` has been run.
    fn runs(&self) -> usize {
        let runs = fs::read_to_string(self.dir.join("runs")).unwrap_or_default();
        runs.lines().count()
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Steady's end of a bridge.
struct ServerEnd {
    stream: TcpStream,
    decoder: length_prefixed::Decoder,
}

impl ServerEnd {
    fn send(&mut self, frame: ControlFrame) {
        let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
        self.stream.write_all(&bytes).unwrap();
    }

    fn receive(&mut self) -> ControlFrame {
        self.stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut buf = [0; 4096];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(frame)) => return frame,
                Some(frame) => panic!("not a control frame: {frame:?}"),
                None => {}
            }
            let read = self.stream.read(&mut buf).unwrap();
            assert_ne!(read, 0, "the client closed the connection");
            self.decoder.push(&buf[..read]);
        }
    }

    fn shake_hands(&mut self) {
        self.send(ControlFrame::ServerHello(ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            environment_id: environment_id(),
            capabilities: Capabilities::new(),
            nonce: Nonce::from_bytes([7; Nonce::LEN]),
        }));
        let hello = self.receive();
        assert!(matches!(hello, ControlFrame::Hello(_)), "{hello:?}");
        self.send(ControlFrame::Welcome { device_id: None });
    }

    /// Reads a ping request, and answers it.
    fn answer_ping(&mut self) {
        let ControlFrame::Request(request) = self.receive() else {
            panic!("not a request");
        };
        assert_eq!(request.body, RequestBody::Ping);
        self.send(ControlFrame::Response(Response {
            id: request.id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }));
    }
}

fn accept(connections: &Receiver<ServerEnd>) -> ServerEnd {
    connections
        .recv_timeout(PATIENCE)
        .expect("the client runs the bridge")
}

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

fn assert_connected(client: &Client) {
    let environment_id = environment_id();
    assert_eq!(
        next_event(client),
        ClientEvent::Connected { environment_id }
    );
}

/// Asks through `client`, whose bridge ends at `server`, and gets the answer.
fn assert_answers(client: &Client, server: &mut ServerEnd) {
    let request_id = client.request(RequestBody::Ping);
    server.answer_ping();
    assert_eq!(
        next_event(client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

fn wait_until(what: &str, mut happened: impl FnMut() -> bool) {
    let started = Instant::now();
    while !happened() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_request_goes_through_the_bridge_and_is_sent_again_after_a_drop() {
    let remote = Remote::new();
    let bridges = remote.install_bridge("steady", &["bridge"]);
    let client = Client::connect_ssh(config(), remote.route());
    let mut first = accept(&bridges);
    first.shake_hands();
    assert_connected(&client);
    assert_answers(&client, &mut first);

    let request_id = client.request(RequestBody::Ping);
    first.receive();
    drop(first);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    let mut second = accept(&bridges);
    second.shake_hands();
    assert_connected(&client);
    second.answer_ping();
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

/// The shell on the remote machine splits the command, so quotes in it work.
#[test]
fn a_custom_remote_command_replaces_the_default_as_it_is_written() {
    let remote = Remote::new();
    let bridges = remote.install_bridge("docker", &["exec", "-i", "my steady", "steady", "bridge"]);
    let route = remote
        .route()
        .with_remote_command("docker exec -i 'my steady' steady bridge");
    let client = Client::connect_ssh(config(), route);
    let mut server = accept(&bridges);
    server.shake_hands();
    assert_connected(&client);
    assert_answers(&client, &mut server);
}

/// The reason in the client's one event, after which it runs `ssh` no more.
fn why_unreachable(remote: &Remote, route: SshRoute) -> String {
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let client = Client::with_dialer(config(), backoff, move || route.connect(&build()));
    let event = next_event(&client);
    let ClientEvent::Unreachable { reason } = event else {
        panic!("not unreachable: {event:?}");
    };
    let more = client.events().recv_timeout(Duration::from_millis(300));
    assert!(more.is_err(), "{more:?}");
    assert_eq!(remote.runs(), 1);
    reason
}

#[test]
fn a_bridge_that_cannot_start_steady_is_final() {
    let remote = Remote::new();
    remote.install(
        "steady",
        "echo 'steady: the database is locked' >&2\nexit 69",
    );
    assert_eq!(
        why_unreachable(&remote, remote.route()),
        "no Steady could be started on vps\nsteady: the database is locked"
    );
}

#[test]
fn a_missing_steady_gives_an_install_hint() {
    let remote = Remote::new();
    let reason = why_unreachable(&remote, remote.route());
    let hint = "`steady bridge` failed on vps: `steady` wasn't found on the SSH session's PATH. \
                It may be installed elsewhere on vps: if so, give this Route a remote command with \
                the full path. If not, install Stead 0.1.0 there: \
                https://github.com/soodoh/stead#readme";
    assert!(reason.starts_with(hint), "{reason}");
    // The shell's own words, which name the program that is missing.
    assert!(reason.contains("steady: command not found"), "{reason}");
}

#[test]
fn a_missing_program_in_a_custom_remote_command_gives_the_hint_and_its_name() {
    let remote = Remote::new();
    let command = "docker exec -i steady steady bridge";
    let reason = why_unreachable(&remote, remote.route().with_remote_command(command));
    let start = "`docker exec -i steady steady bridge` failed on vps: `steady`, or another \
                 program in the command, wasn't found on the SSH session's PATH.";
    assert!(reason.starts_with(start), "{reason}");
    assert!(reason.contains("docker: command not found"), "{reason}");
}

/// `docker exec` prints why it can't start a command on stdout, where frames would be. It exits
/// with 126 before Docker 28, and with 127 since.
#[test]
fn a_container_without_steady_gives_the_hint_and_dockers_own_words() {
    for (code, why) in [
        (
            "126",
            "wasn't found on the SSH session's PATH, or couldn't be run.",
        ),
        ("127", "wasn't found on the SSH session's PATH."),
    ] {
        let remote = Remote::new();
        let words = "OCI runtime exec failed: exec: \"steady\": executable file not found in $PATH";
        remote.install("docker", &format!("echo '{words}'\nexit {code}"));
        let command = "docker exec -i steady steady bridge";
        let reason = why_unreachable(&remote, remote.route().with_remote_command(command));
        let hint = format!(
            "`docker exec -i steady steady bridge` failed on vps: `steady`, or another program in \
             the command, {why} It may be installed elsewhere on vps"
        );
        assert!(reason.starts_with(&hint), "{reason}");
        assert!(reason.ends_with(words), "{reason}");
    }
}

/// The shell can greet the user before it runs the command, and Steady can take a moment to fail.
#[test]
fn a_bridge_that_cannot_start_steady_is_final_after_other_output_too() {
    let remote = Remote::new();
    remote.install(
        "steady",
        "echo Welcome to vps\nsleep 0.2\necho 'steady: the database is locked' >&2\nexit 69",
    );
    assert_eq!(
        why_unreachable(&remote, remote.route()),
        "no Steady could be started on vps\nWelcome to vps\nsteady: the database is locked"
    );
}

unsafe extern "C" {
    /// POSIX `getsid`, which only reads the session of a process.
    safe fn getsid(pid: i32) -> i32;
}

/// `ssh` and what it starts, such as another `ssh` for a jump host, can't ask the user anything:
/// a process in a session of its own has no terminal to open.
#[test]
fn ssh_runs_without_the_terminal_and_without_askpass() {
    let remote = Remote::new();
    let bridges = remote.install_bridge("steady", &["bridge"]);
    let ssh = FAKE_SSH.replace(
        "while getopts",
        "echo $$ > \"$here/pid\"; echo \"$SSH_ASKPASS_REQUIRE\" > \"$here/askpass\"\nwhile getopts",
    );
    remote.write_script("ssh", &ssh);
    let _client = Client::connect_ssh(config(), remote.route());
    let _server = accept(&bridges);
    let pid = remote.read("pid").parse().unwrap();
    assert_eq!(getsid(pid), pid);
    assert_eq!(remote.read("askpass"), "never");
}

/// Exit 255 is `ssh`'s own, such as when the network is down.
#[test]
fn an_ssh_that_fails_is_run_again() {
    let remote = Remote::new();
    let bridges = remote.install_bridge("steady", &["bridge"]);
    let ssh = FAKE_SSH.replace(
        "while getopts",
        "mkdir \"$here/up\" && exit 255\nwhile getopts",
    );
    remote.write_script("ssh", &ssh);
    let client = Client::connect_ssh(config(), remote.route());
    let mut server = accept(&bridges);
    server.shake_hands();
    assert_connected(&client);
    assert_eq!(remote.runs(), 2);
}

/// Whether the process that wrote its id to `file` is still there.
fn is_running(remote: &Remote, file: &str) -> bool {
    let kill = Command::new("kill")
        .args(["-0", &remote.read(file)])
        .output();
    kill.unwrap().status.success()
}

#[test]
fn an_ssh_whose_connection_is_dead_is_killed_and_replaced() {
    let remote = Remote::new();
    let bridges = remote.install_bridge("steady", &["bridge"]);
    // Only the first one hangs, and so does what it started, as `ssh` does for a jump host.
    let ssh = FAKE_SSH.replace(
        "while getopts",
        "[[ -e $here/hung ]] || { sleep 600 & echo $! > \"$here/jump\"; \
         echo $$ > \"$here/hung\"; exec sleep 600; }\nwhile getopts",
    );
    remote.write_script("ssh", &ssh);
    let route = remote.route();
    let mut first = Some(Keepalive {
        ping_after: PATIENCE,
        dead_after: Duration::from_secs(1),
    });
    let client = Client::with_dialer(config(), Backoff::default(), move || {
        let keepalive = first.take().unwrap_or_default();
        Ok(route.connect(&build())?.with_keepalive(keepalive))
    });
    let mut server = accept(&bridges);
    server.shake_hands();
    assert_connected(&client);
    assert!(!is_running(&remote, "hung"));
    // It has no parent left, so the system reaps it in its own time.
    wait_until("the jump host's ssh is gone", || {
        !is_running(&remote, "jump")
    });
}

/// Such as when the remote shell greets the user.
#[test]
fn an_ssh_that_breaks_the_protocol_is_killed_and_replaced() {
    let remote = Remote::new();
    remote.install(
        "steady",
        "[[ -e $here/hung ]] && exit 1\necho $$ > \"$here/hung\"\necho Welcome to vps\nexec sleep 600",
    );
    let _client = Client::connect_ssh(config(), remote.route());
    wait_until("another ssh runs", || remote.runs() > 1);
    // A process that nobody waited for would still count.
    wait_until("the first one is gone", || !is_running(&remote, "hung"));
}

/// `ssh` gets to end by itself, which another `ssh` that shares its connection may depend on.
#[test]
fn dropping_the_client_ends_the_bridge() {
    let remote = Remote::new();
    remote.install(
        "steady",
        "echo > \"$here/started\"\ncat > /dev/null\necho > \"$here/ended\"",
    );
    let client = Client::connect_ssh(config(), remote.route());
    wait_until("the bridge runs", || remote.dir.join("started").exists());
    drop(client);
    wait_until("the bridge ends", || remote.dir.join("ended").exists());
}
