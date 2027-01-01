//! Seam 3 integration tests of the PTY holder: real detached `steady hold` processes that run
//! programs in a PTY, driven through the public `stead-holder` client API.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{
    ColourScheme, HolderMessage, Palette, PtySize, Rgb, Signal, TerminalReport,
};
use stead_holder::spool::{CommandId, ExitStatus, Record, Seq};

const TIMEOUT: Duration = Duration::from_secs(25);

/// A scratch directory with one PTY holder, which is killed on drop.
struct Holder {
    root: PathBuf,
    socket: PathBuf,
    pid: u32,
}

impl Holder {
    /// Runs `script` in a PTY of 80 by 24, from the scratch directory. `$DIR` is that directory.
    /// No client is connected.
    fn run(script: &str) -> Self {
        Self::start(script, |spec| spec.pty(size(80, 24)))
    }

    fn start(script: &str, configure: impl FnOnce(SpawnSpec) -> SpawnSpec) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        // Short, so that the socket path stays under macOS's limit.
        let root = std::env::temp_dir().join(format!("sp-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // As the programs see it: macOS's temporary directory is behind a symlink.
        let root = root.canonicalize().unwrap();
        let id = HolderId::new(format!("t{n}-{:x}", std::process::id())).unwrap();
        let paths = HolderPaths::from_dirs(&root.join("rt"), &root.join("st"), &id);
        let spec = SpawnSpec::new("/bin/sh", &root)
            .args(["-c", script])
            .env("DIR", root.to_str().unwrap());
        let steady = env!("CARGO_BIN_EXE_steady");
        let request = HolderSpawnRequest::new(steady, id, paths, configure(spec));
        let spawned = spawn_detached(&request).unwrap();
        Self {
            root,
            socket: spawned.paths.socket,
            pid: spawned.pid,
        }
    }

    fn connect(&self) -> Client {
        Client {
            holder: HolderClient::connect(&self.socket).unwrap(),
            view: view(size(80, 24)),
            snapshots: Vec::new(),
            reports: Vec::new(),
            records: Vec::new(),
            inputs: 0,
            requests: 0,
        }
    }

    /// Lets a script go on that waits for the file `$DIR/<name>`.
    fn touch(&self, name: &str) {
        fs::write(self.root.join(name), "").unwrap();
    }

    /// Waits until the script has written the file `$DIR/<name>`, and returns what is in it. The
    /// script must rename it into place.
    #[track_caller]
    fn file(&self, name: &str) -> String {
        let path = self.root.join(name);
        let deadline = Instant::now() + TIMEOUT;
        while !path.exists() {
            assert!(Instant::now() < deadline, "the script never wrote {name}");
            thread::sleep(Duration::from_millis(10));
        }
        fs::read_to_string(path).unwrap()
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        // The program goes with its PTY.
        // SAFETY: this ends the holder that this test started.
        unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// An empty View, with 1000 lines of scrollback.
fn view(size: PtySize) -> vt100::Parser {
    vt100::Parser::new(size.rows, size.columns, 1000)
}

/// Steady's side of the connection, with one View that shows what arrives.
struct Client {
    holder: HolderClient,
    view: vt100::Parser,
    /// The size of each snapshot, and whether it was a resync.
    snapshots: Vec<(PtySize, bool)>,
    reports: Vec<TerminalReport>,
    records: Vec<(Seq, Record)>,
    inputs: usize,
    requests: u64,
}

impl Client {
    /// Handles messages until `done` is true.
    #[track_caller]
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.holder.next_message_timeout(left) {
                Ok(Some(message)) => self.handle(message),
                end => panic!(
                    "{end:?} before {what}. Reports: {:?}. Screen:\n{}",
                    self.reports,
                    self.text()
                ),
            }
        }
    }

    fn handle(&mut self, message: HolderMessage) {
        match message {
            HolderMessage::Snapshot {
                size,
                resync,
                bytes,
                ..
            } => {
                self.snapshots.push((size, resync));
                if resync {
                    self.view = view(size);
                    self.view.process(&bytes);
                }
            }
            HolderMessage::TerminalOutput { bytes } => self.view.process(&bytes),
            HolderMessage::TerminalReport(report) => self.reports.push(report),
            HolderMessage::Record(record) => self.records.push((record.seq, record.record)),
            other => panic!("unexpected message: {other:?}"),
        }
    }

    /// Attaches, and waits for the snapshot.
    #[track_caller]
    fn attach(&mut self) {
        let before = self.snapshots.len();
        self.requests += 1;
        self.holder.attach(self.requests).unwrap();
        self.until("the snapshot", |client| client.snapshots.len() > before);
    }

    fn resize(&mut self, size: PtySize) {
        self.requests += 1;
        self.holder.resize(size, self.requests).unwrap();
    }

    #[track_caller]
    fn until_shown(&mut self, text: &str) {
        self.until(text, |client| client.text().contains(text));
    }

    #[track_caller]
    fn until_reported(&mut self, report: TerminalReport) {
        self.until(&format!("{report:?}"), |client| {
            client.reports.contains(&report)
        });
    }

    /// What the View shows, without its scrollback.
    fn text(&self) -> String {
        self.view.screen().contents()
    }

    /// The oldest screenful of the View's scrollback.
    fn oldest_text(&mut self) -> String {
        self.view.screen_mut().set_scrollback(usize::MAX);
        let text = self.text();
        self.view.screen_mut().set_scrollback(0);
        text
    }

    fn type_in(&mut self, input: &str) {
        self.inputs += 1;
        let command_id = CommandId::new(format!("input-{}", self.inputs));
        self.holder
            .write_input(command_id, input.as_bytes())
            .unwrap();
    }

    /// Reads the records up to the exit, and returns its seq and status.
    #[track_caller]
    fn exit(&mut self) -> (Seq, ExitStatus) {
        self.holder.read_from(0).unwrap();
        let is_exit = |(_, record): &(Seq, Record)| matches!(record, Record::Exit { .. });
        self.until("the exit", |client| client.records.iter().any(is_exit));
        match self.records.last() {
            Some((seq, Record::Exit { status })) => (*seq, *status),
            other => panic!("the exit isn't the last record: {other:?}"),
        }
    }
}

fn size(columns: u16, rows: u16) -> PtySize {
    PtySize::new(columns, rows).unwrap()
}

/// Has a script wait until the test [touches](Holder::touch) the file `name`.
fn wait_for(name: &str) -> String {
    format!("while [ ! -e \"$DIR/{name}\" ]; do sleep 0.02; done")
}

#[test]
fn attaching_gives_the_scrollback_and_screen_and_then_the_output() {
    let holder = Holder::run(&format!(
        "i=1; while [ $i -le 60 ]; do echo \"line $i.\"; i=$((i + 1)); done
        printf waiting; mv \"$(mktemp \"$DIR/x.XXXX\")\" \"$DIR/written\"
        {}; echo; echo 'after the attach'; read -r line; printf 'got %s' \"$line\"; sleep 60",
        wait_for("go")
    ));
    holder.file("written");

    let mut first = holder.connect();
    first.attach();
    first.until_shown("waiting");
    assert!(first.text().contains("line 60.\nwaiting"));
    assert!(first.oldest_text().starts_with("line 1.\nline 2.\n"));
    assert_eq!(first.snapshots, [(size(80, 24), true)]);

    holder.touch("go");
    first.until_shown("after the attach");
    assert!(first.text().contains("waiting\nafter the attach"));

    // A second View attaches, and the first one's output has no gap.
    first.attach();
    assert_eq!(first.snapshots.last(), Some(&(size(80, 24), false)));
    first.type_in("hello\n");
    first.until_shown("got hello");

    // A restarted Steady sees the same.
    let mut second = holder.connect();
    second.attach();
    assert_eq!(second.text(), first.text());
    assert_eq!(second.oldest_text(), first.oldest_text());
}

#[test]
fn a_resize_and_its_snapshot_are_one_step() {
    let holder = Holder::run(
        "stty size; printf '%090d\\n' 7
        trap 'stty size' WINCH; echo ready; while :; do sleep 0.02; done",
    );
    let mut client = holder.connect();
    client.attach();
    client.until_shown("ready");
    assert!(client.text().starts_with("24 80\n"));
    let wide_line = format!("{:090}\n", 7);
    // It wraps, which vt100 joins again, so count the rows, up to the empty one after `ready`.
    client.until("the row after `ready`", |client| {
        client.view.screen().cursor_position() == (4, 0)
    });

    client.resize(size(100, 30));
    client.until("the snapshot", |client| client.snapshots.len() > 1);
    assert_eq!(client.snapshots.last(), Some(&(size(100, 30), true)));
    // The snapshot is of the resized screen, where the line fits, and has nothing after it yet.
    assert_eq!(
        client.text(),
        format!("24 80\n{wide_line}ready"),
        "right after the resize"
    );
    client.until_shown("ready\n30 100");

    // To the size it has already: the program notices nothing, and the output goes on.
    client.resize(size(100, 30));
    client.until("the snapshot", |client| client.snapshots.len() > 2);
    assert_eq!(client.snapshots.last(), Some(&(size(100, 30), false)));
}

/// Has a script ask the terminal `query`, and write the answer to `$DIR/<file>`, whose last byte
/// is `last`.
fn ask(query: &str, last: char, file: &str) -> String {
    format!(
        "printf '{query}'
        while c=$(dd bs=1 count=1 2>/dev/null); do
            printf '%s' \"$c\" >> \"$DIR/{file}.part\"
            [ \"$c\" = '{last}' ] && break
        done
        mv \"$DIR/{file}.part\" \"$DIR/{file}\""
    )
}

#[test]
fn queries_are_answered_with_steadys_palette_and_no_client_attached() {
    let background = "\\033]11;?\\033\\\\\\033[?996n";
    let holder = Holder::run(&format!(
        "stty raw -echo; {}; {}; {}; {}; sleep 60",
        ask("ab\\033[6n", 'R', "cursor"),
        ask(background, 'n', "default"),
        wait_for("go"),
        ask(background, 'n', "light"),
    ));
    // No client has ever connected.
    assert_eq!(holder.file("cursor"), "\x1b[1;3R");
    assert_eq!(
        holder.file("default"),
        "\x1b]11;rgb:2828/2c2c/3434\x1b\\\x1b[?997;1n"
    );

    let mut client = holder.connect();
    let palette = Palette {
        background: Rgb {
            r: 0xfa,
            g: 0xfb,
            b: 0xfc,
        },
        scheme: ColourScheme::Light,
        ..Palette::default()
    };
    client.holder.set_palette(&palette).unwrap();
    // Once a later request is answered, the palette is in use.
    client.attach();
    client.holder.close();
    holder.touch("go");
    assert_eq!(
        holder.file("light"),
        "\x1b]11;rgb:fafa/fbfb/fcfc\x1b\\\x1b[?997;2n"
    );
}

#[test]
fn a_program_that_asks_is_told_about_a_resize() {
    let holder = Holder::run(&format!(
        "stty raw -echo; {}; {}; sleep 60",
        ask("\\033[?2048h", 't', "first"),
        ask("ready", 't', "resized"),
    ));
    let mut client = holder.connect();
    client.attach();
    client.until_shown("ready");
    assert_eq!(holder.file("first"), "\x1b[48;24;80;0;0t");
    client.resize(size(100, 30));
    assert_eq!(holder.file("resized"), "\x1b[48;30;100;0;0t");
}

#[test]
fn a_program_that_asks_is_told_when_the_colour_scheme_changes() {
    let holder = Holder::run(&format!(
        "stty raw -echo; printf '\\033[?2031hready'; {}; {}; sleep 60",
        ask("", 'n', "light"),
        ask("", 'n', "dark"),
    ));
    let mut client = holder.connect();
    client.attach();
    client.until_shown("ready");
    let light = Palette {
        scheme: ColourScheme::Light,
        ..Palette::default()
    };

    // The program writes nothing more, so nothing else makes the holder look for an answer.
    client.holder.set_palette(&light).unwrap();
    assert_eq!(holder.file("light"), "\x1b[?997;2n");
    // New colours in the same scheme are no news: a report of them would be what the program
    // reads next, instead of the one for the change back to dark.
    let other_light = Palette {
        background: Rgb {
            r: 0xfa,
            g: 0xfb,
            b: 0xfc,
        },
        ..light
    };
    client.holder.set_palette(&other_light).unwrap();
    client.holder.set_palette(&Palette::default()).unwrap();
    assert_eq!(holder.file("dark"), "\x1b[?997;1n");
}

#[test]
fn the_title_working_directory_and_bell_are_reported() {
    let holder = Holder::run(&format!(
        "mkdir sub; cd sub
        printf '\\033]0;first title\\007\\a\\a'; {}
        printf '\\033]2;second title\\033\\\\\\a'
        printf '\\033]7;file:///named%%20one\\033\\\\'; {}
        printf '\\033]7;\\033\\\\'; sleep 60",
        wait_for("named"),
        wait_for("cleared"),
    ));
    let title = |title: &str| TerminalReport::Title(title.to_owned());
    let directory = |path: &Path| TerminalReport::WorkingDirectory(path.to_owned());

    // Reports come without attaching. The program hasn't named a directory, so it is its own.
    let mut client = holder.connect();
    client.until_reported(title("first title"));
    client.until_reported(TerminalReport::Bell { count: 2 });
    client.until_reported(directory(&holder.root.join("sub")));

    // What happens while Steady is away is there when it returns.
    client.holder.close();
    holder.touch("named");
    let mut client = holder.connect();
    client.until_reported(title("second title"));
    client.until_reported(TerminalReport::Bell { count: 3 });
    client.until_reported(directory(Path::new("/named one")));

    client.reports.clear();
    holder.touch("cleared");
    client.until_reported(directory(&holder.root.join("sub")));
    assert!(!client.reports.contains(&title("second title")));
}

#[test]
fn the_foreground_program_is_reported() {
    // With job control, as in an interactive shell, `cat` gets a process group of its own.
    let holder = Holder::run("set -m; cat; set +m; while :; do echo again; sleep 0.05; done");
    let mut client = holder.connect();
    let foreground = |client: &Client| {
        client.reports.iter().rev().find_map(|report| match report {
            TerminalReport::ForegroundProgram { name, is_shell } => Some((name.clone(), *is_shell)),
            _ => None,
        })
    };
    // The program is looked up when there is output, which `cat` gives only for input. On a busy
    // machine a lookup can still find the shell's child before it has become `cat`.
    let deadline = Instant::now() + TIMEOUT;
    while foreground(&client) != Some(("cat".to_owned(), false)) {
        assert!(Instant::now() < deadline, "{:?}", client.reports);
        client.type_in("some input\n");
        if let Ok(Some(message)) = client
            .holder
            .next_message_timeout(Duration::from_millis(50))
        {
            client.handle(message);
        }
    }

    // Ctrl-D ends `cat`.
    client.type_in("\x04");
    client.until("the shell again", |client| {
        foreground(client).is_some_and(|(_, is_shell)| is_shell)
    });
}

#[test]
fn a_foreground_program_is_named_as_it_was_started() {
    // Linux cuts the name it keeps of a process itself to 15 bytes.
    let holder = Holder::run(
        "ln -s /bin/sh a-shell-with-a-long-name
        set -m; ./a-shell-with-a-long-name -c 'while :; do echo again; sleep 0.05; done'",
    );
    let mut client = holder.connect();
    client.until_reported(TerminalReport::ForegroundProgram {
        name: "a-shell-with-a-long-name".to_owned(),
        is_shell: false,
    });
}

#[test]
fn the_exit_and_the_last_screen_stay_until_steady_acknowledges_the_exit() {
    let holder = Holder::run("read -r line; echo \"last words: $line\"; exit 7");
    let mut client = holder.connect();
    // Written once, however often it is sent.
    client.type_in("bye\n");
    client.inputs -= 1;
    client.type_in("bye\n");
    assert_eq!(client.exit().1, ExitStatus::Code(7));
    client.holder.close();

    let mut client = holder.connect();
    let (exit_seq, status) = client.exit();
    assert_eq!(status, ExitStatus::Code(7));
    // Output isn't spooled: a Terminal's holder would keep all of it for ever.
    assert_eq!(
        client.records,
        [
            (
                1,
                Record::InputWritten {
                    command_id: CommandId::new("input-1")
                }
            ),
            (2, Record::Exit { status }),
        ]
    );
    client.attach();
    assert_eq!(client.text(), "bye\nlast words: bye");
    client.resize(size(40, 10));
    client.until("the snapshot", |client| client.snapshots.len() > 1);
    assert_eq!(client.text(), "bye\nlast words: bye");

    client.holder.acknowledge(exit_seq).unwrap();
    assert_eq!(client.holder.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!holder.socket.exists());
}

#[test]
fn everything_the_program_wrote_arrives_before_its_exit() {
    let holder = Holder::run(&format!(
        "{}; i=0; while [ $i -lt 2000 ]; do echo \"line $i.\"; i=$((i + 1)); done",
        wait_for("go")
    ));
    let mut client = holder.connect();
    client.attach();
    holder.touch("go");
    assert_eq!(client.exit().1, ExitStatus::Code(0));
    assert!(
        client.text().ends_with("line 1998.\nline 1999."),
        "missing last lines before exit. Reports: {:?}. Screen:\n{}",
        client.reports,
        client.text()
    );
}

#[test]
fn a_process_left_in_the_background_doesnt_hold_back_the_exit() {
    struct KillOnDrop(libc::pid_t);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            // SAFETY: ends the SIGHUP-ignoring background sleeper started by this test.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }

    // It keeps the PTY open for longer than the test waits.
    let holder = Holder::run(
        "(trap '' HUP; : > \"$DIR/ready\"; exec sleep 30) & \
         printf '%s' \"$!\" > \"$DIR/bg.tmp\"; mv \"$DIR/bg.tmp\" \"$DIR/bg\"; \
         while [ ! -e \"$DIR/ready\" ]; do sleep 0.01; done; \
         echo bye; exit 3",
    );
    let _bg = KillOnDrop(holder.file("bg").trim().parse().unwrap());
    let mut client = holder.connect();
    assert_eq!(client.exit().1, ExitStatus::Code(3));
    client.attach();
    assert_eq!(client.text(), "bye");
}

#[test]
fn a_client_that_reads_too_slowly_doesnt_stall_the_program_and_gets_a_snapshot() {
    let holder = Holder::run(&format!(
        "{}; head -c 16000000 /dev/zero | tr '\\0' x; echo; echo flooded
        mv \"$(mktemp \"$DIR/x.XXXX\")\" \"$DIR/flooded\"; sleep 60",
        wait_for("go")
    ));
    let mut client = holder.connect();
    client.attach();
    holder.touch("go");
    // The client reads nothing until the program is done.
    holder.file("flooded");
    client.until_shown("flooded");
    assert!(client.snapshots.len() > 1);
    assert_eq!(client.snapshots.last(), Some(&(size(80, 24), true)));
}

#[test]
fn a_program_that_reads_nothing_still_gets_its_output_shown() {
    let holder =
        Holder::run("stty raw -echo; echo ready; while :; do echo alive; sleep 0.05; done");
    let mut client = holder.connect();
    client.attach();
    client.until_shown("ready");
    // Far more than a PTY holds.
    client.type_in(&"x".repeat(1_000_000));
    client.attach();
    client.view = view(size(80, 24));
    client.until_shown("alive");
}

#[test]
fn env_remove_drops_inherited_variables_while_overrides_apply() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "test process inherits CARGO_MANIFEST_DIR"
    );
    let holder = Holder::start(
        "printf 'KEEP=%s;DROP=%s;SET=%s' \"${PATH:+yes}\" \"${CARGO_MANIFEST_DIR-unset}\" \"${TERM_PROGRAM-unset}\" > \"$DIR/x\"
        mv \"$DIR/x\" \"$DIR/env\"",
        |spec| {
            spec.pty(size(80, 24))
                .env_remove("CARGO_MANIFEST_DIR")
                .env_remove("TERM_PROGRAM")
                .env("TERM_PROGRAM", "stead")
        },
    );
    assert_eq!(holder.file("env"), "KEEP=yes;DROP=unset;SET=stead");
}

#[test]
fn signals_reach_the_program() {
    let holder = Holder::run("exec sleep 60");
    let mut client = holder.connect();
    client.holder.signal(Signal::Hangup).unwrap();
    assert_eq!(client.exit().1, ExitStatus::Signal(libc::SIGHUP));
}

#[cfg(target_os = "linux")]
#[test]
fn only_the_childs_oom_score_adj_is_raised() {
    let script = "cat /proc/self/oom_score_adj > \"$DIR/x\"; mv \"$DIR/x\" \"$DIR/score\"";
    let score = |path: &str| -> i32 { fs::read_to_string(path).unwrap().trim().parse().unwrap() };
    let inherited = score("/proc/self/oom_score_adj");
    let raised = inherited + (1000 - inherited) / 2;

    for pty in [None, Some(size(80, 24))] {
        for (asked, expected) in [
            (None, inherited),
            (Some(0), inherited),
            (Some(raised), raised),
            // It is only ever raised.
            (Some(inherited - 1), inherited),
        ] {
            let holder = Holder::start(script, |mut spec| {
                spec.pty = pty;
                spec.oom_score_adj = asked;
                spec
            });
            let child: i32 = holder.file("score").trim().parse().unwrap();
            assert_eq!(child, expected, "asked for {asked:?} with {pty:?}");
            assert_eq!(
                score(&format!("/proc/{}/oom_score_adj", holder.pid)),
                inherited
            );
        }
    }
}

/// The holder's memory use in bytes: a `Vm...` line of its `/proc/<pid>/status`.
#[cfg(target_os = "linux")]
fn memory(holder: &Holder, line: &str) -> u64 {
    let status = fs::read_to_string(format!("/proc/{}/status", holder.pid)).unwrap();
    let line = status
        .lines()
        .find_map(|status_line| status_line.strip_prefix(line));
    let kilobytes = line.unwrap().trim_matches(|c: char| !c.is_ascii_digit());
    kilobytes.parse::<u64>().unwrap() * 1024
}

#[cfg(target_os = "linux")]
#[test]
fn the_scrollback_of_a_quiet_terminal_takes_less_memory() {
    let holder = Holder::run(
        "i=0; while [ $i -lt 12000 ]; do echo \"line $i.\"; i=$((i + 1)); done; sleep 60",
    );
    let mut client = holder.connect();
    client.attach();
    client.until_shown("line 11999.");
    let deadline = Instant::now() + TIMEOUT;
    // A full scrollback takes about 7 MB, and less than 1 MB compressed. The allocator keeps some of
    // the rest.
    while memory(&holder, "VmRSS:") + 3_000_000 > memory(&holder, "VmHWM:") {
        assert!(
            Instant::now() < deadline,
            "{} of {} bytes left",
            memory(&holder, "VmRSS:"),
            memory(&holder, "VmHWM:")
        );
        thread::sleep(Duration::from_millis(50));
    }
}
