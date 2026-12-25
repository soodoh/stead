//! What a PTY holder decides on top of the rules every holder has: when Steady gets a snapshot
//! of its Terminal, the output after it, and the reports.
//!
//! One thread, the terminal's, owns the PTY and the emulator. It asks
//! [`HolderState::terminal_work`] what Steady wants from it, and hands over what the program
//! does. Steady's writer gets that from [`HolderState::next_for_steady`].

use std::collections::VecDeque;
use std::mem;

use super::{HolderState, Received, Step};
use crate::protocol::{ClientMessage, HolderMessage, Palette, PtySize, TerminalReport};
use crate::spool::{CommandId, Seq};

/// The most output that may wait for Steady to read it. A Steady that falls further behind gets
/// a snapshot instead, so that it can neither stall the program nor fill the holder's memory.
pub(super) const MAX_WAITING_OUTPUT: usize = 4 * 1024 * 1024;
/// The largest part of a snapshot that is sent in one message.
pub(super) const SNAPSHOT_PART_LEN: usize = 8 * 1024 * 1024;

/// What a PTY holder keeps, whichever connection is Steady's.
#[derive(Default)]
pub(super) struct Terminal {
    /// A palette that the emulator doesn't have yet.
    palette: Option<Box<Palette>>,
    /// The newest size Steady asked for, until it is applied.
    resize: Option<PtySize>,
    /// The latest report of each kind with its number, in the order they were made.
    reports: Vec<(u64, TerminalReport)>,
    /// The number of the newest report.
    last_report: u64,
    /// The ids of the inputs that were written, each with the seq of the record that says so.
    pub(super) written: VecDeque<(Seq, CommandId)>,
}

/// What one Steady connection is still to get of the Terminal.
#[derive(Default)]
pub(super) struct Feed {
    /// Whether output goes to it. If not, it needs a snapshot first.
    live: bool,
    /// Whether the terminal's thread has to take a snapshot for it.
    wants_snapshot: bool,
    /// The newest request when the terminal's thread began to take one, if it is taking one now.
    /// What Steady asks for meanwhile can't count on it.
    taking_snapshot: Option<u64>,
    /// The number of Steady's newest request.
    last_request: u64,
    /// Whether output was dropped because it read too slowly. It gets a snapshot once it has
    /// taken everything it was sent.
    behind: bool,
    /// Whether the emulator couldn't give the snapshot it needs.
    failed: bool,
    /// Snapshots and output, in order.
    waiting: Vec<HolderMessage>,
    /// How much output `waiting` holds, in bytes.
    waiting_output: usize,
    /// The number of the last report it got.
    last_report: u64,
}

/// What the terminal's thread should do now, in this order.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TerminalWork {
    /// Give the emulator these colours.
    pub palette: Option<Box<Palette>>,
    /// Resize the PTY and the emulator.
    pub resize: Option<PtySize>,
    /// Take a snapshot, and hand it to [`HolderState::snapshot_taken`] before any more output.
    pub snapshot: bool,
    /// Whether the program still runs. Once it doesn't, only what it wrote before is left.
    pub child_running: bool,
}

impl Feed {
    fn attach(&mut self, request: u64) {
        self.last_request = request;
        // One that waits, and the output behind it, are as good as a new one, unless a snapshot or
        // resize is already queued or being taken.
        if self.is_owed_snapshot() || !self.waiting_snapshot_answers(request) {
            self.want_snapshot();
        }
    }

    fn resize(&mut self, request: u64) {
        self.last_request = request;
        // Always a new one: one that waits may have the old size.
        self.want_snapshot();
    }

    fn want_snapshot(&mut self) {
        self.wants_snapshot = true;
        self.behind = false;
    }

    /// Has the snapshot that waits answer `request`. Returns whether there is one.
    fn waiting_snapshot_answers(&mut self, request: u64) -> bool {
        self.waiting.iter_mut().any(|message| match message {
            HolderMessage::Snapshot { answers, .. } => {
                *answers = (*answers).max(request);
                true
            }
            _ => false,
        })
    }

    /// Whether a snapshot is still to come that Steady asked for or needs.
    pub(super) fn is_owed_snapshot(&self) -> bool {
        self.wants_snapshot || self.taking_snapshot.is_some() || self.behind
    }

    pub(super) fn has_failed(&self) -> bool {
        self.failed
    }

    fn snapshot(&mut self, size: PtySize, resized: bool, bytes: Vec<u8>) {
        let Some(answers) = self.taking_snapshot.take() else {
            return;
        };
        let resync = resized || !self.live;
        if resync {
            // Every View starts again from the snapshot, so nothing before it is needed.
            self.drop_waiting();
        } else if self.waiting_snapshot_answers(answers) {
            return;
        }
        self.live = true;
        self.waiting.push(HolderMessage::Snapshot {
            size,
            resync,
            more: false,
            answers,
            bytes,
        });
    }

    fn output(&mut self, new: &[u8]) {
        if !self.live {
            return;
        }
        if self.waiting_output + new.len() > MAX_WAITING_OUTPUT {
            self.drop_waiting();
            self.live = false;
            self.behind = true;
            return;
        }
        self.waiting_output += new.len();
        if let Some(HolderMessage::TerminalOutput { bytes }) = self.waiting.last_mut() {
            bytes.extend_from_slice(new);
        } else {
            self.waiting.push(HolderMessage::TerminalOutput {
                bytes: new.to_vec(),
            });
        }
    }

    fn drop_waiting(&mut self) {
        self.waiting.clear();
        self.waiting_output = 0;
    }

    /// Takes everything there is to send. Returns `None` when there is nothing.
    ///
    /// An empty list means that the terminal's thread now has to take a snapshot. Steady's
    /// writer only comes back here once the socket has taken what was sent before.
    pub(super) fn take(&mut self, terminal: &Terminal) -> Option<Vec<HolderMessage>> {
        let caught_up = mem::take(&mut self.behind);
        self.wants_snapshot |= caught_up;
        self.waiting_output = 0;
        let mut messages = Vec::new();
        for message in mem::take(&mut self.waiting) {
            push_in_parts(&mut messages, message);
        }
        let sent = mem::replace(&mut self.last_report, terminal.last_report);
        messages.extend(
            terminal
                .reports
                .iter()
                .filter(|(number, _)| *number > sent)
                .map(|(_, report)| HolderMessage::TerminalReport(report.clone())),
        );
        (caught_up || !messages.is_empty()).then_some(messages)
    }
}

/// Adds a message, split up when it is a snapshot too large to send as one.
fn push_in_parts(messages: &mut Vec<HolderMessage>, message: HolderMessage) {
    match message {
        HolderMessage::Snapshot {
            size,
            resync,
            answers,
            bytes,
            ..
        } if bytes.len() > SNAPSHOT_PART_LEN => {
            let parts = bytes.len().div_ceil(SNAPSHOT_PART_LEN);
            messages.extend(
                bytes
                    .chunks(SNAPSHOT_PART_LEN)
                    .enumerate()
                    .map(|(index, part)| HolderMessage::Snapshot {
                        size,
                        resync,
                        more: index + 1 < parts,
                        answers,
                        bytes: part.to_vec(),
                    }),
            );
        }
        message => messages.push(message),
    }
}

impl<C> HolderState<C> {
    /// Applies a message that only a PTY holder takes, from Steady's current connection.
    pub(super) fn terminal_message(&mut self, message: ClientMessage) -> Received<C> {
        let (Some(terminal), Some(steady)) = (self.terminal.as_mut(), self.steady.as_mut()) else {
            return Received::Close;
        };
        match message {
            ClientMessage::Attach { request } => steady.feed.attach(request),
            ClientMessage::Resize { size, request } => {
                terminal.resize = Some(size);
                steady.feed.resize(request);
            }
            ClientMessage::SetPalette { palette } => terminal.palette = Some(palette),
            _ => return Received::Close,
        }
        Received::Continue
    }

    /// What the terminal's thread should do now. `Stop` once the holder ends.
    pub fn terminal_work(&mut self) -> Step<TerminalWork> {
        let Some(terminal) = self.terminal.as_mut().filter(|_| !self.ending) else {
            return Step::Stop;
        };
        let mut snapshot = false;
        if let Some(steady) = self.steady.as_mut().filter(|steady| !steady.closed) {
            snapshot = mem::take(&mut steady.feed.wants_snapshot);
            if snapshot {
                steady.feed.taking_snapshot = Some(steady.feed.last_request);
            }
        }
        Step::Ready(TerminalWork {
            palette: terminal.palette.take(),
            resize: terminal.resize.take(),
            snapshot,
            child_running: self.child_running,
        })
    }

    /// The snapshot that [`Self::terminal_work`] asked for, and whether the Terminal's size
    /// changed since the output before it.
    pub fn snapshot_taken(&mut self, size: PtySize, resized: bool, bytes: Vec<u8>) {
        if let Some(steady) = self.steady.as_mut().filter(|steady| !steady.closed) {
            steady.feed.snapshot(size, resized, bytes);
        }
    }

    /// The emulator failed to give the snapshot that [`Self::terminal_work`] asked for. Steady's
    /// connection closes, because there is no other way to tell it.
    pub fn snapshot_failed(&mut self) {
        if let Some(steady) = self.steady.as_mut() {
            steady.feed.failed = true;
        }
    }

    /// The program wrote `bytes` to its PTY.
    pub fn terminal_output(&mut self, bytes: &[u8]) {
        if let Some(steady) = self.steady.as_mut().filter(|steady| !steady.closed) {
            steady.feed.output(bytes);
        }
    }

    /// Something about the Terminal may have changed. A report like the last of its kind isn't
    /// sent again.
    pub fn terminal_report(&mut self, report: TerminalReport) {
        let Some(terminal) = self.terminal.as_mut() else {
            return;
        };
        let kind = mem::discriminant(&report);
        let same_kind = |(_, last): &(u64, TerminalReport)| mem::discriminant(last) == kind;
        if let Some(index) = terminal.reports.iter().position(same_kind) {
            if terminal.reports[index].1 == report {
                return;
            }
            terminal.reports.remove(index);
        }
        terminal.last_report += 1;
        terminal.reports.push((terminal.last_report, report));
    }
}
