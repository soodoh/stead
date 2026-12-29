//! What a PTY holder does on top of the [holder runtime](crate::pipe): it owns the PTY, feeds
//! what the program writes to a terminal emulator, answers the program's queries, and tells
//! Steady what the Terminal shows (ADR 0007).
//!
//! One thread does all of that, because the emulator must stay on one, and because a resize
//! and the snapshot after it are then one step without any locking. It never blocks on the PTY,
//! so a program that doesn't read its input can't stop its output. What Steady gets, and when,
//! is decided in [`HolderState`].

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use stead_vt::{Emulator, Event};

use crate::pipe::{Shared, set_cloexec, set_nonblocking};
use crate::process;
use crate::protocol::{Palette, PtySize, TerminalReport};
use crate::spool::CommandId;
use crate::state::{HolderState, Input, Step, TerminalWork};

/// The most output that is handled in one go.
const READ_BUF_LEN: usize = 64 * 1024;
/// The most that is read after the program has ended. It is more than a PTY holds, so the
/// program's own output fits. A process it left behind could keep writing for ever.
const MAX_LAST_OUTPUT: usize = 1024 * 1024;
/// The most answers to queries that wait for the program to read them. A program that asks on
/// and on without reading gets no more.
const MAX_WAITING_REPLIES: usize = 64 * 1024;
/// How long after output the foreground program is looked up. The output is often the echo of a
/// command line, and the shell has yet to start the command.
const FOREGROUND_DELAY: Duration = Duration::from_millis(100);
/// The shortest time between two lookups of the foreground program.
const FOREGROUND_INTERVAL: Duration = Duration::from_secs(1);
/// How long a Terminal must be quiet before its scrollback is compressed.
const COMPRESSION_DELAY: Duration = Duration::from_secs(2);

/// A PTY and its size.
pub(crate) struct Pty<M = File> {
    /// The holder's end, which never blocks.
    master: M,
    /// The program's end. The holder keeps it open too, so that the PTY stays usable when the
    /// program closes its own.
    slave: OwnedFd,
    size: PtySize,
}

impl Pty {
    pub fn open(size: PtySize) -> io::Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let mut winsize = winsize(size);
        // SAFETY: openpty writes the two descriptors, reads `winsize`, and accepts null for the
        // rest. On success both descriptors are open and owned by nothing else.
        let (master, slave) = unsafe {
            if libc::openpty(
                &mut master,
                &mut slave,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::from_mut(&mut winsize),
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;
        set_nonblocking(master.as_raw_fd())?;
        erase_whole_characters(&slave);
        Ok(Self {
            master,
            slave,
            size,
        })
    }

    /// Has `cmd` run in this PTY, as the leader of a session of its own.
    pub fn connect(&self, cmd: &mut Command) -> io::Result<()> {
        cmd.stdin(Stdio::from(self.slave.try_clone()?))
            .stdout(Stdio::from(self.slave.try_clone()?))
            .stderr(Stdio::from(self.slave.try_clone()?));
        // SAFETY: signal and setsid are async-signal-safe, this ioctl is a bare system call, and
        // nothing is allocated here.
        unsafe {
            cmd.pre_exec(|| {
                // A Steady started by `nohup`, say, ignores these, and so would the program.
                for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }
}

impl<M: AsRawFd> Pty<M> {
    fn resize(&mut self, size: PtySize) {
        self.size = size;
        let winsize = winsize(size);
        // SAFETY: the ioctl only reads `winsize`. It has no reason to fail on an open PTY.
        unsafe {
            let _ = libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &raw const winsize,
            );
        }
    }
}

fn winsize(size: PtySize) -> libc::winsize {
    libc::winsize {
        ws_row: size.rows.get(),
        ws_col: size.columns.get(),
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

/// Has Backspace erase a whole UTF-8 character, not one byte of it, while the program leaves
/// line editing to the PTY.
fn erase_whole_characters(slave: &OwnedFd) {
    // SAFETY: termios is plain data, for which zeroes are valid. tcgetattr only writes to it, and
    // tcsetattr only reads it.
    unsafe {
        let mut settings: libc::termios = mem::zeroed();
        if libc::tcgetattr(slave.as_raw_fd(), &mut settings) == 0 {
            settings.c_iflag |= libc::IUTF8;
            let _ = libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings);
        }
    }
}

/// Starts the thread that owns the PTY. What this returns waits until that thread has handed
/// over everything the program wrote, once the program has ended. The thread goes on, because
/// Steady can still ask for the last screen.
pub(crate) fn start(
    pty: Pty,
    wakeup_rx: OwnedFd,
    initial_palette: Option<Box<Palette>>,
    shared: &Arc<Shared>,
) -> io::Result<impl FnOnce() + Send + use<>> {
    let (progress, wait) = mpsc::channel();
    let shared = Arc::clone(shared);
    thread::Builder::new()
        .name("holder-terminal".to_owned())
        .spawn(move || {
            let (columns, rows) = (pty.size.columns.get(), pty.size.rows.get());
            let Ok(mut emulator) = Emulator::new(columns, rows) else {
                return;
            };
            emulator.set_query_replies(true);
            if let Some(palette) = initial_palette {
                let _ = emulator.set_palette(&palette);
            }
            let _ = progress.send(());
            TerminalThread {
                shared,
                pty,
                wakeup_rx,
                emulator,
                writing: None,
                replies: Vec::new(),
                program_directory: None,
                bells: 0,
                // Even a program that writes nothing is reported, once it had time to start.
                foreground_due: Some(Instant::now() + FOREGROUND_DELAY),
                foreground_checked: None,
                last_output: None,
                compression_due: None,
                running: Some(Box::new(move || {
                    let _ = progress.send(());
                })),
            }
            .run();
        })?;
    // The emulator is created.
    wait.recv()
        .map_err(|_| io::Error::other("cannot start the terminal emulator"))?;
    Ok(move || {
        let _ = wait.recv();
    })
}

struct TerminalThread<M = File> {
    shared: Arc<Shared>,
    pty: Pty<M>,
    wakeup_rx: OwnedFd,
    emulator: Emulator,
    /// What is being written to the program.
    writing: Option<Writing>,
    /// Answers to the program's queries that are still to be written.
    replies: Vec<u8>,
    /// The directory the program named last, until it takes that back.
    program_directory: Option<PathBuf>,
    bells: u64,
    /// When to look up the foreground program.
    foreground_due: Option<Instant>,
    /// When that was last done.
    foreground_checked: Option<Instant>,
    /// When the program last wrote something.
    last_output: Option<Instant>,
    /// When to compress the scrollback.
    compression_due: Option<Instant>,
    /// Called once everything the program wrote is handled, or once the PTY is gone, to let the
    /// exit be recorded. `None` after that.
    running: Option<Box<dyn FnOnce() + Send>>,
}

/// Input for the program, partly written.
struct Writing {
    /// The command the input belongs to. An answer to a query has none.
    command_id: Option<CommandId>,
    bytes: Vec<u8>,
    written: usize,
}

impl<M: Read + Write + AsRawFd> TerminalThread<M> {
    fn run(mut self) {
        let mut buf = vec![0; READ_BUF_LEN];
        loop {
            let Step::Ready(work) = self.shared.lock_state().terminal_work() else {
                return;
            };
            if !work.child_running && self.running.is_some() {
                self.finish(&mut buf);
            }
            self.work(work);
            let (readable, writable) = self.wait();
            if readable {
                self.read_output(&mut buf);
            }
            if writable {
                self.write_input();
            }
            self.do_what_is_due();
        }
    }

    /// Does what Steady asked for, with no output handled in between.
    fn work(&mut self, work: TerminalWork) {
        if let Some(palette) = work.palette {
            // This can only fail for lack of memory, and then the old colours stay.
            let _ = self.emulator.set_palette(&palette);
            // A program can ask to be told when the scheme changes.
            self.take_replies();
        }
        let resized = work.resize.is_some_and(|size| self.resize(size));
        if !work.snapshot {
            return;
        }
        let snapshot = self.emulator.snapshot();
        self.compression_due = Some(Instant::now() + COMPRESSION_DELAY);
        let size = self.pty.size;
        self.shared.update(|state| match snapshot {
            Ok(snapshot) => state.snapshot_taken(size, resized, snapshot),
            Err(_) => state.snapshot_failed(),
        });
    }

    /// Changes the size, and returns whether it did. A size the emulator has no memory for
    /// changes nothing.
    fn resize(&mut self, size: PtySize) -> bool {
        if size == self.pty.size
            || self
                .emulator
                .resize(size.columns.get(), size.rows.get())
                .is_err()
        {
            return false;
        }
        self.pty.resize(size);
        // A program can ask to be told about its size.
        self.take_replies();
        true
    }

    /// Waits until there is something to do. Returns whether the PTY can be read, and whether it
    /// can be written and there is something to write.
    fn wait(&mut self) -> (bool, bool) {
        if self.writing.is_none() {
            self.writing = self.next_input();
        }
        // poll skips a negative descriptor.
        let pty_fd = match self.running {
            Some(_) => self.pty.master.as_raw_fd(),
            None => -1,
        };
        let pty_events = match self.writing {
            Some(_) => libc::POLLIN | libc::POLLOUT,
            None => libc::POLLIN,
        };
        let mut fds = [
            (self.wakeup_rx.as_raw_fd(), libc::POLLIN),
            (pty_fd, pty_events),
        ]
        .map(|(fd, events)| libc::pollfd {
            fd,
            events,
            revents: 0,
        });
        let due = [self.foreground_due, self.compression_due];
        let timeout = due.into_iter().flatten().min().map_or(-1, |due| {
            let wait = due.saturating_duration_since(Instant::now());
            // Rounded up, or the last millisecond would be spent polling.
            i32::try_from(wait.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
        });
        // SAFETY: `fds` is a valid array of `pollfd`.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready <= 0 {
            return (false, false);
        }
        if fds[0].revents != 0 {
            self.clear_wakeups();
        }
        let ends = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
        (
            fds[1].revents & (libc::POLLIN | ends) != 0,
            fds[1].revents & libc::POLLOUT != 0,
        )
    }

    fn clear_wakeups(&self) {
        let mut bytes = [0u8; 64];
        // SAFETY: `bytes` is valid for writes of its length, and the pipe never blocks.
        while unsafe {
            libc::read(
                self.wakeup_rx.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        } == bytes.len() as isize
        {}
    }
}

impl<M: Read> TerminalThread<M> {
    /// Handles the output there is, up to a buffer full. Returns how much that was.
    fn read_output(&mut self, buf: &mut [u8]) -> usize {
        let mut len = 0;
        let mut ended = false;
        // Linux gives a few KB at a time.
        while len < buf.len() {
            match self.pty.master.read(&mut buf[len..]) {
                Ok(read @ 1..) => len += read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                // The PTY is gone. macOS does that once the session's leader has ended.
                Ok(0) | Err(_) => {
                    ended = true;
                    break;
                }
            }
        }
        if len > 0 {
            self.output(&buf[..len]);
        }
        if ended {
            self.stop_running();
        }
        len
    }
}

impl<M> TerminalThread<M> {
    fn output(&mut self, bytes: &[u8]) {
        self.emulator.feed(bytes);
        self.take_replies();
        let mut reports = Vec::new();
        for event in self.emulator.take_events() {
            match event {
                Event::Title(title) => reports.push(TerminalReport::Title(title)),
                Event::WorkingDirectory(directory) => {
                    self.program_directory = named_directory(&directory);
                    if let Some(directory) = self.program_directory.clone() {
                        reports.push(TerminalReport::WorkingDirectory(directory));
                    }
                }
                Event::Bell => {
                    self.bells += 1;
                    reports.push(TerminalReport::Bell { count: self.bells });
                }
                // The Views see it in the output.
                Event::ClipboardWrite { .. } => {}
            }
        }
        self.shared.update(|state| {
            state.terminal_output(bytes);
            for report in reports {
                state.terminal_report(report);
            }
        });

        let now = Instant::now();
        self.last_output = Some(now);
        self.compression_due = Some(now + COMPRESSION_DELAY);
        if self.running.is_some() && self.foreground_due.is_none() {
            let soon = now + FOREGROUND_DELAY;
            let allowed = self.foreground_checked.map(|at| at + FOREGROUND_INTERVAL);
            self.foreground_due = Some(allowed.map_or(soon, |allowed| allowed.max(soon)));
        }
    }

    fn take_replies(&mut self) {
        let replies = self.emulator.take_replies();
        if self.replies.len() + replies.len() <= MAX_WAITING_REPLIES {
            self.replies.extend_from_slice(&replies);
        }
    }

    /// What to write to the program next: the answers it waits for, then Steady's input.
    fn next_input(&mut self) -> Option<Writing> {
        self.running.as_ref()?;
        let (command_id, bytes) = if self.replies.is_empty() {
            let Step::Ready(Input { command_id, bytes }) = self.shared.lock_state().next_input()
            else {
                return None;
            };
            (Some(command_id), bytes)
        } else {
            (None, mem::take(&mut self.replies))
        };
        Some(Writing {
            command_id,
            bytes,
            written: 0,
        })
    }
}

impl<M: Read + Write + AsRawFd> TerminalThread<M> {
    /// Writes as much input as the PTY takes.
    fn write_input(&mut self) {
        while let Some(writing) = &mut self.writing {
            let rest = &writing.bytes[writing.written..];
            if rest.is_empty() {
                if let Some(command_id) = writing.command_id.take() {
                    self.shared.update(|state| state.input_written(command_id));
                }
                self.writing = self.next_input();
                continue;
            }
            match self.pty.master.write(rest) {
                Ok(written @ 1..) => writing.written += written,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Ok(0) | Err(_) => {
                    self.writing = None;
                    self.shared.update(HolderState::input_closed);
                }
            }
        }
    }

    /// Handles what the program wrote before it ended.
    fn finish(&mut self, buf: &mut [u8]) {
        let mut handled = 0;
        while handled < MAX_LAST_OUTPUT && self.running.is_some() {
            match self.read_output(buf) {
                0 => break,
                read => handled += read,
            }
        }
        self.stop_running();
    }
}

impl<M> TerminalThread<M> {
    /// Leaves the PTY alone from now on, and lets the exit be recorded.
    fn stop_running(&mut self) {
        self.writing = None;
        self.foreground_due = None;
        if let Some(stopped) = self.running.take() {
            self.shared.update(HolderState::input_closed);
            stopped();
        }
    }
}

impl<M: Read + Write + AsRawFd> TerminalThread<M> {
    fn do_what_is_due(&mut self) {
        let now = Instant::now();
        if self.foreground_due.is_some_and(|due| due <= now) {
            // Output that came just now may announce a program that hasn't started yet.
            let too_soon = |at| now.duration_since(at) < FOREGROUND_DELAY;
            let again = self.last_output.is_some_and(too_soon);
            self.foreground_due = again.then_some(now + FOREGROUND_INTERVAL);
            self.foreground_checked = Some(now);
            self.report_foreground();
        }
        // One step at a time, so that output never waits for more than one.
        if self.compression_due.is_some_and(|due| due <= now)
            && !self.emulator.compress_step().unwrap_or(false)
        {
            self.compression_due = None;
        }
    }

    fn report_foreground(&self) {
        // SAFETY: tcgetpgrp takes no pointers.
        let group = unsafe { libc::tcgetpgrp(self.pty.master.as_raw_fd()) };
        if group <= 0 {
            return;
        }
        let Some(process) = process::in_group(group) else {
            return;
        };
        self.shared.update(|state| {
            state.terminal_report(TerminalReport::ForegroundProgram {
                name: process.name,
                is_shell: group == self.shared.child_pid,
            });
            if let (None, Some(directory)) = (&self.program_directory, process.directory) {
                state.terminal_report(TerminalReport::WorkingDirectory(directory));
            }
        });
    }
}

/// The directory in this machine's file system that a program said it is in: a `file://` URL
/// (`OSC 7`) or a plain path.
///
/// A shell on another host, over SSH, names a directory there. That is no use here.
fn named_directory(named: &str) -> Option<PathBuf> {
    let path = match named.strip_prefix("file://") {
        Some(rest) => {
            let (host, path) = rest.split_at(rest.find('/')?);
            if !is_this_host(host) {
                return None;
            }
            percent_decode(path)
        }
        None => named.as_bytes().to_vec(),
    };
    path.starts_with(b"/")
        .then(|| PathBuf::from(OsString::from_vec(path)))
}

fn is_this_host(host: &str) -> bool {
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let mut name = [0u8; 256];
    // SAFETY: gethostname writes at most the given length. The last byte stays 0.
    let result = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) };
    let end = name.iter().position(|&byte| byte == 0).unwrap_or(0);
    result == 0 && name[..end].eq_ignore_ascii_case(host.as_bytes())
}

/// Decodes `%2F` and the like. A `%` that starts no such code is kept.
fn percent_decode(text: &str) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let code = after
            .first_chunk::<2>()
            .filter(|digits| *first == b'%' && digits.iter().all(u8::is_ascii_hexdigit))
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        decoded.push(code.unwrap_or(*first));
        rest = if code.is_some() { &after[2..] } else { after };
    }
    decoded
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use stead_vt::Emulator;

    use super::{Pty, READ_BUF_LEN, TerminalThread, named_directory};
    use crate::pipe::Shared;
    use crate::protocol::{ClientMessage, HolderMessage, PtySize};
    use crate::spool::{ExitStatus, Record, Spool, SpooledRecord};
    use crate::state::Step;
    use crate::support::TempDir;

    struct ScriptedMaster(VecDeque<io::Result<Vec<u8>>>);

    impl Read for ScriptedMaster {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let chunk = self
                .0
                .pop_front()
                .expect("unexpected extra read after end of script")?;
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn output_is_handled_before_the_end_of_the_pty_allows_the_exit() {
        for (name, end) in [
            ("eof", Ok(Vec::new())),
            ("eio", Err(io::Error::from_raw_os_error(libc::EIO))),
        ] {
            let dir = TempDir::new("pty-output-before-exit");
            let spool = Spool::create(dir.path().join("h.spool")).unwrap();
            let shared = Arc::new(Shared::with_terminal_for_test(spool).unwrap());
            let size = PtySize::new(80, 24).unwrap();
            let (stream, _peer) = UnixStream::pair().unwrap();
            let conn = shared.update(|state| {
                let (conn, _) = state.steady_connected(stream).unwrap();
                state.steady_message(conn, ClientMessage::ReadFrom { cursor: 0 });
                state.steady_message(conn, ClientMessage::Attach { request: 1 });
                let Step::Ready(work) = state.terminal_work() else {
                    panic!("expected terminal work");
                };
                assert!(work.snapshot);
                state.snapshot_taken(size, false, Vec::new());
                let Step::Ready(initial) = state.next_for_steady(conn) else {
                    panic!("expected initial snapshot");
                };
                assert!(matches!(
                    initial.as_slice(),
                    [HolderMessage::Snapshot { resync: true, .. }]
                ));
                conn
            });

            let seen = Arc::new(Mutex::new(None));
            let on_stop_shared = Arc::clone(&shared);
            let on_stop_seen = Arc::clone(&seen);
            let running = Box::new(move || {
                let messages = on_stop_shared.update(|state| {
                    state.exited(ExitStatus::Code(0));
                    match state.next_for_steady(conn) {
                        Step::Ready(messages) => messages,
                        other => panic!("expected messages after exit, got {other:?}"),
                    }
                });
                *on_stop_seen.lock().unwrap() = Some(messages);
            });

            let mut terminal = TerminalThread {
                shared,
                pty: Pty {
                    master: ScriptedMaster(VecDeque::from([
                        Ok(b"last ".to_vec()),
                        Ok(b"output".to_vec()),
                        end,
                    ])),
                    slave: File::open("/dev/null").unwrap().into(),
                    size,
                },
                wakeup_rx: File::open("/dev/null").unwrap().into(),
                emulator: Emulator::new(size.columns.get(), size.rows.get()).unwrap(),
                writing: None,
                replies: Vec::new(),
                program_directory: None,
                bells: 0,
                foreground_due: None,
                foreground_checked: None,
                last_output: None,
                compression_due: None,
                running: Some(running),
            };

            let mut buf = vec![0; READ_BUF_LEN];
            assert_eq!(
                terminal.read_output(&mut buf),
                b"last output".len(),
                "{name}"
            );
            assert!(terminal.running.is_none(), "{name}");
            assert_eq!(terminal.foreground_due, None, "{name}");

            let messages = seen.lock().unwrap().take().expect("stop_running ran");
            assert_eq!(
                messages,
                [
                    HolderMessage::TerminalOutput {
                        bytes: b"last output".to_vec(),
                    },
                    HolderMessage::Record(SpooledRecord {
                        seq: 1,
                        record: Record::Exit {
                            status: ExitStatus::Code(0),
                        },
                    }),
                ],
                "{name}"
            );
        }
    }

    #[test]
    fn the_directory_a_program_names_is_decoded() {
        for (named, directory) in [
            ("file:///srv/a%20b%C3%A9", "/srv/a bé"),
            ("file://localhost/srv", "/srv"),
            ("file:///100%/%zz/%2", "/100%/%zz/%2"),
            ("/plain%20path", "/plain%20path"),
        ] {
            assert_eq!(
                named_directory(named).as_deref(),
                Some(Path::new(directory)),
                "{named}"
            );
        }
    }

    #[test]
    fn a_directory_on_another_host_or_none_at_all_is_ignored() {
        for named in [
            "",
            "file://",
            "file://elsewhere.invalid/srv",
            "relative",
            "https://localhost/srv",
        ] {
            assert_eq!(named_directory(named), None, "{named}");
        }
    }
}
