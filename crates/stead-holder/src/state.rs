//! What a holder decides about Steady's connection, the child's input, link shims, the exit
//! and a PTY holder's Terminal, as plain state (ADR 0007).
//!
//! The caller owns the sockets, the child's pipes or PTY, the emulator, the process and the threads. It tells
//! [`HolderState`] what happened, asks it what to do next, and does that. Nothing here locks,
//! blocks on a peer or starts a thread, and the only I/O is through the [`Spool`], so a test
//! can put events in any order.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::protocol::{ClientMessage, HolderMessage, Signal};
use crate::spool::{
    CommandId, ExitStatus, LinkId, MAX_LINK_FRAME_LEN, MAX_RECORD_PAYLOAD_LEN, OutputStream,
    Record, Seq, Spool,
};

mod terminal;
#[cfg(test)]
mod tests;

pub(crate) use terminal::TerminalWork;
use terminal::{Feed, Terminal};

/// The most spool records handed out at a time to stream to Steady.
const STREAM_BATCH_RECORDS: usize = 64;
/// How many messages may wait for a link shim to read them.
const LINK_QUEUE_LEN: usize = 64;

/// The state of one holder.
///
/// `C` is an opaque handle to a connection. It is only stored, and handed back when the
/// caller must shut that connection down.
pub(crate) struct HolderState<C> {
    /// `None` once the holder has [ended](Self::end).
    spool: Option<Spool>,
    /// Set once the exit is spooled. Nothing is spooled after it.
    exit_seq: Option<Seq>,
    /// Whether the exit was acknowledged or the holder ended.
    ending: bool,

    /// The newest Steady connection, even if it has closed.
    steady: Option<Steady<C>>,
    /// The id of the newest Steady connection.
    last_steady: u64,

    /// The command ids accepted, so that a resend is not written again. A PTY holder forgets one
    /// once Steady has acknowledged that it was written.
    seen_commands: HashSet<CommandId>,
    /// Accepted input that is still to be written to the child.
    input: VecDeque<Input>,
    /// Whether new input can still reach the child.
    input_open: bool,
    /// Whether the child can be signaled.
    child_running: bool,

    links: HashMap<LinkId, Link<C>>,
    /// The id of the newest link shim's connection.
    last_link: LinkId,
    /// The latest frame Steady broadcast to link shims, delivered to future shims on connect.
    link_broadcast: Option<Vec<u8>>,

    /// `None` in a pipe holder.
    terminal: Option<Terminal>,
}

/// Names one accepted Steady connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SteadyConn(u64);

struct Steady<C> {
    conn: SteadyConn,
    handle: C,
    /// The cursor of a `ReadFrom` that is not acted on yet.
    read_from: Option<Seq>,
    /// The last record streamed, or `None` when not streaming.
    streamed: Option<Seq>,
    /// What it is to get of a PTY holder's Terminal.
    feed: Feed,
    /// Nothing more can be sent to it. What it sent before may still arrive.
    closed: bool,
}

struct Link<C> {
    handle: C,
    /// What is still to be sent to it.
    queue: VecDeque<HolderMessage>,
    /// Nothing more is read from it or queued for it.
    left: bool,
}

/// What a thread that waits for work should do now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step<T> {
    /// Do this.
    Ready(T),
    /// Nothing yet: wait for a change, then ask again.
    Wait,
    /// Return, and leave the socket alone. Someone else closes it.
    Stop,
    /// Shut the socket down, then return.
    Close,
}

/// What a message from Steady asks of the caller.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Received<C> {
    /// Nothing: read the next message.
    Continue,
    /// Send the child this signal before releasing the lock on this state, then read the next
    /// message.
    Signal(Signal),
    /// These link shims fell too far behind: shut them down, then read the next message.
    CloseLinks(Vec<C>),
    /// The exit was acknowledged: end the holder. Leave the socket open.
    End,
    /// Return, and leave the socket alone. Someone else closes it.
    Stop,
    /// Shut the socket down, then return.
    Close,
}

/// One command's input for the child.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Input {
    pub command_id: CommandId,
    pub bytes: Vec<u8>,
}

impl<C> HolderState<C> {
    /// The state of a PTY holder.
    pub fn with_terminal(spool: Spool) -> Self {
        Self {
            terminal: Some(Terminal::default()),
            ..Self::new(spool)
        }
    }

    /// The state of a pipe holder.
    pub fn new(spool: Spool) -> Self {
        Self {
            spool: Some(spool),
            exit_seq: None,
            ending: false,
            steady: None,
            last_steady: 0,
            seen_commands: HashSet::new(),
            input: VecDeque::new(),
            input_open: true,
            child_running: true,
            links: HashMap::new(),
            last_link: 0,
            link_broadcast: None,
            terminal: None,
        }
    }

    /// Makes a new connection Steady's, and returns the handle of the one it replaces.
    ///
    /// Returns `None` when the holder is ending.
    pub fn steady_connected(&mut self, handle: C) -> Option<(SteadyConn, Option<C>)> {
        if self.ending {
            return None;
        }
        self.last_steady += 1;
        let conn = SteadyConn(self.last_steady);
        let replaced = self.steady.replace(Steady {
            conn,
            handle,
            read_from: None,
            streamed: None,
            feed: Feed::default(),
            closed: false,
        });
        Some((conn, replaced.map(|old| old.handle)))
    }

    /// Applies a message from Steady. One from a connection that was replaced has no effect.
    pub fn steady_message(&mut self, conn: SteadyConn, message: ClientMessage) -> Received<C> {
        let steady = match self.steady.as_mut() {
            Some(steady) if steady.conn == conn && !self.ending => steady,
            _ => return Received::Stop,
        };
        let received = match message {
            ClientMessage::ReadFrom { cursor } => {
                steady.read_from = Some(cursor);
                Received::Continue
            }
            ClientMessage::Acknowledge { seq } => {
                let acknowledged = self.spool.as_mut().map(|spool| spool.acknowledge(seq));
                if let (Some(Ok(())), Some(terminal)) = (&acknowledged, &mut self.terminal) {
                    // Steady committed that these were written, so it never resends them. In a
                    // Terminal every key can be an input, and their ids would add up.
                    while let Some((_, id)) = terminal.written.pop_front_if(|(at, _)| *at <= seq) {
                        self.seen_commands.remove(&id);
                    }
                }
                match acknowledged {
                    Some(Ok(())) if self.exit_seq.is_some_and(|exit| seq >= exit) => {
                        self.ending = true;
                        Received::End
                    }
                    Some(Ok(())) => Received::Continue,
                    Some(Err(_)) | None => Received::Close,
                }
            }
            // Such an id could never be recorded as written.
            ClientMessage::WriteInput { command_id, .. }
                if command_id.as_str().len() > MAX_RECORD_PAYLOAD_LEN =>
            {
                Received::Close
            }
            ClientMessage::WriteInput { command_id, bytes } => {
                if self.seen_commands.insert(command_id.clone()) && self.input_open {
                    self.input.push_back(Input { command_id, bytes });
                }
                Received::Continue
            }
            ClientMessage::Signal { signal } if self.child_running => Received::Signal(signal),
            ClientMessage::Signal { .. } => Received::Continue,
            ClientMessage::LinkReply { link, bytes } => return self.relay_reply(link, bytes),
            ClientMessage::LinkBroadcast { bytes } => return self.broadcast_link(bytes),
            ClientMessage::Attach { .. }
            | ClientMessage::Resize { .. }
            | ClientMessage::SetPalette { .. } => self.terminal_message(message),
            // A second Hello, or a link shim's frame.
            ClientMessage::Hello { .. } | ClientMessage::LinkFrame { .. } => Received::Close,
        };
        if matches!(received, Received::Close)
            && let Some(steady) = self.steady.as_mut()
        {
            steady.closed = true;
        }
        received
    }

    /// What to send Steady next: a PTY holder's snapshots, output and reports, then the records
    /// it asked for, in seq order.
    ///
    /// On `Ready`, wake the terminal's thread: it may have a snapshot to take now. The list is
    /// empty when that is all there is to do.
    pub fn next_for_steady(&mut self, conn: SteadyConn) -> Step<Vec<HolderMessage>> {
        let Some(steady) = self.steady.as_mut() else {
            return Step::Stop;
        };
        if self.ending || steady.conn != conn || steady.closed {
            return Step::Stop;
        }
        if steady.feed.has_failed() {
            steady.closed = true;
            return Step::Close;
        }
        let terminal = self.terminal.as_ref();
        let from_terminal = terminal.and_then(|terminal| steady.feed.take(terminal));
        // Everything the program wrote comes before its exit, also what Steady gets as a snapshot.
        if self.exit_seq.is_some() && steady.feed.is_owed_snapshot() {
            return from_terminal.map_or(Step::Wait, Step::Ready);
        }
        match (from_terminal, self.next_records()) {
            (Some(mut messages), Step::Ready(records)) => {
                messages.extend(records);
                Step::Ready(messages)
            }
            (Some(messages), Step::Wait) => Step::Ready(messages),
            (_, records) => records,
        }
    }

    /// The records to send Steady's current connection next.
    fn next_records(&mut self) -> Step<Vec<HolderMessage>> {
        let (Some(spool), Some(steady)) = (self.spool.as_mut(), self.steady.as_mut()) else {
            return Step::Stop;
        };
        let acknowledged = spool.acknowledged();
        if let Some(cursor) = steady.read_from.take() {
            let last = spool.last_seq();
            if cursor < acknowledged || cursor > last {
                steady.streamed = None;
                return Step::Ready(vec![HolderMessage::CursorOutOfRange {
                    cursor,
                    acknowledged,
                    last,
                }]);
            }
            steady.streamed = Some(cursor);
        }
        let Some(streamed) = steady.streamed else {
            return Step::Wait;
        };
        // Steady may have acknowledged records it was not sent yet.
        let Ok(records) = spool.read_from(streamed.max(acknowledged), STREAM_BATCH_RECORDS) else {
            steady.closed = true;
            return Step::Close;
        };
        let Some(last) = records.last() else {
            return Step::Wait;
        };
        steady.streamed = Some(last.seq);
        Step::Ready(records.into_iter().map(HolderMessage::Record).collect())
    }

    /// Steady's connection can't be read from or written to any more.
    ///
    /// It stays current: Steady may acknowledge and close at once, and what it sent before
    /// closing must still apply.
    pub fn steady_closed(&mut self, conn: SteadyConn) {
        if let Some(steady) = self.steady.as_mut().filter(|steady| steady.conn == conn) {
            steady.closed = true;
            steady.feed = Feed::default();
        }
    }

    /// Lists a new link shim, and returns the id its frames are spooled under.
    ///
    /// Returns `None` when the holder is ending.
    pub fn link_connected(&mut self, handle: C) -> Option<LinkId> {
        if self.ending {
            return None;
        }
        self.last_link += 1;
        let mut queue = VecDeque::new();
        if let Some(bytes) = &self.link_broadcast {
            queue.push_back(HolderMessage::LinkReply {
                bytes: bytes.clone(),
            });
        }
        self.links.insert(
            self.last_link,
            Link {
                handle,
                queue,
                left: false,
            },
        );
        Some(self.last_link)
    }

    /// Spools a link shim's frame, and only then queues the `LinkQueued` that tells it so.
    ///
    /// On `Wait` nothing was spooled: the shim isn't reading, so ask again with the same
    /// message once there is room. `Stop` refuses the message, and the shim has left.
    pub fn link_message(&mut self, link: LinkId, message: &ClientMessage) -> Step<()> {
        let Some(shim) = self.links.get_mut(&link).filter(|shim| !shim.left) else {
            return Step::Stop;
        };
        let bytes = match message {
            ClientMessage::LinkFrame { bytes }
                if bytes.len() <= MAX_LINK_FRAME_LEN && self.exit_seq.is_none() && !self.ending =>
            {
                bytes
            }
            _ => {
                shim.left = true;
                return Step::Stop;
            }
        };
        if shim.queue.len() >= LINK_QUEUE_LEN {
            return Step::Wait;
        }
        let spooled = self.append_durably(&Record::LinkFrame {
            link,
            bytes: bytes.clone(),
        });
        let Some(shim) = self.links.get_mut(&link) else {
            return Step::Stop;
        };
        if !spooled {
            shim.left = true;
            return Step::Stop;
        }
        shim.queue.push_back(HolderMessage::LinkQueued);
        Step::Ready(())
    }

    /// What to send a link shim next. It goes on after the shim left, and while the holder
    /// ends, until its queue is empty.
    pub fn next_for_link(&mut self, link: LinkId) -> Step<HolderMessage> {
        let Some(shim) = self.links.get_mut(&link) else {
            return Step::Close;
        };
        if let Some(message) = shim.queue.pop_front() {
            return Step::Ready(message);
        }
        if shim.left {
            self.links.remove(&link);
            return Step::Close;
        }
        Step::Wait
    }

    /// Nothing more is read from this link shim. What is queued for it is still sent.
    pub fn link_left(&mut self, link: LinkId) {
        if let Some(shim) = self.links.get_mut(&link) {
            shim.left = true;
        }
    }

    /// This link shim can't be written to. What is queued for it is dropped.
    pub fn link_closed(&mut self, link: LinkId) {
        self.links.remove(&link);
    }

    /// Queues Steady's reply for the link shim it names. It never waits for the shim, so one
    /// that doesn't read can't stall Steady: it is disconnected instead.
    fn relay_reply(&mut self, link: LinkId, bytes: Vec<u8>) -> Received<C> {
        let Entry::Occupied(mut shim) = self.links.entry(link) else {
            return Received::Continue;
        };
        if shim.get().left {
            return Received::Continue;
        }
        if shim.get().queue.len() >= LINK_QUEUE_LEN {
            return Received::CloseLinks(vec![shim.remove().handle]);
        }
        shim.get_mut()
            .queue
            .push_back(HolderMessage::LinkReply { bytes });
        Received::Continue
    }

    /// Retains `bytes` for future link shims and queues it to every currently connected shim,
    /// disconnecting any shim whose queue is full so it can't stall Steady.
    fn broadcast_link(&mut self, bytes: Vec<u8>) -> Received<C> {
        self.link_broadcast = Some(bytes.clone());
        let mut overflowed = Vec::new();
        for (&link, shim) in &mut self.links {
            if shim.left {
                continue;
            }
            if shim.queue.len() >= LINK_QUEUE_LEN {
                overflowed.push(link);
            } else {
                shim.queue.push_back(HolderMessage::LinkReply {
                    bytes: bytes.clone(),
                });
            }
        }
        if overflowed.is_empty() {
            return Received::Continue;
        }
        let closed = overflowed
            .into_iter()
            .filter_map(|link| self.links.remove(&link).map(|shim| shim.handle))
            .collect();
        Received::CloseLinks(closed)
    }

    /// The child wrote `bytes` to `stream`.
    pub fn output(&mut self, stream: OutputStream, bytes: &[u8]) {
        self.append(&Record::Output {
            stream,
            bytes: bytes.to_vec(),
        });
    }

    /// The next input to write to the child, in the order it was accepted.
    pub fn next_input(&mut self) -> Step<Input> {
        match self.input.pop_front() {
            Some(input) => Step::Ready(input),
            None if self.input_open => Step::Wait,
            None => Step::Stop,
        }
    }

    /// The input of this command was written to the child.
    pub fn input_written(&mut self, command_id: CommandId) {
        let record = Record::InputWritten {
            command_id: command_id.clone(),
        };
        if self.terminal.is_none() {
            self.append_durably(&record);
            return;
        }
        // Not synced, because that would delay the echo of every key. Only a crash of the
        // machine could lose the record, and the Terminal's program doesn't survive that.
        if self.append(&record)
            && let (Some(spool), Some(terminal)) = (&self.spool, &mut self.terminal)
        {
            terminal.written.push_back((spool.last_seq(), command_id));
        }
    }

    /// The child's stdin or PTY can't be written to any more.
    pub fn input_closed(&mut self) {
        self.input_open = false;
        self.input.clear();
    }

    /// The child ended but is not reaped yet: it gets no more signals or new input.
    pub fn child_ended(&mut self) {
        self.child_running = false;
        self.input_open = false;
    }

    /// The child is reaped, and its output and input are finished.
    pub fn exited(&mut self, status: ExitStatus) {
        self.append_durably(&Record::Exit { status });
    }

    /// Ends the holder: drops the spool, which releases its lock, and returns the handle of
    /// Steady's connection.
    pub fn end(&mut self) -> Option<C> {
        self.ending = true;
        self.spool = None;
        self.steady.take().map(|steady| steady.handle)
    }

    /// Spools a record, unless the exit is spooled: Steady ends the holder by acknowledging
    /// the exit, so a record after it could be lost unread. Returns whether it was spooled.
    ///
    /// Every append goes through here.
    fn append(&mut self, record: &Record) -> bool {
        let Some(spool) = self.spool.as_mut() else {
            return false;
        };
        if self.exit_seq.is_some() {
            return false;
        }
        let Ok(seq) = spool.append(record) else {
            return false;
        };
        if matches!(record, Record::Exit { .. }) {
            self.exit_seq = Some(seq);
        }
        true
    }

    /// [Spools](Self::append) a record and syncs it. Returns whether both worked.
    fn append_durably(&mut self, record: &Record) -> bool {
        self.append(record)
            && self
                .spool
                .as_mut()
                .is_some_and(|spool| spool.sync().is_ok())
    }
}
