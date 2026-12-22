//! The TUI as a state machine: one Thread's conversation over a composer.
//!
//! [`App::handle`] takes what happens (client state events, terminal events and ticks) and
//! returns the [`Effect`]s to carry out. [`App::view`] is the state to draw. Nothing here
//! touches a socket or a terminal, so tests drive it directly.
//!
//! The Thread's state isn't sent live yet, so the app reads it off the Thread log, and asks
//! Steady where the log doesn't say.

use std::collections::BTreeMap;
use std::path::Path;

use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::Size;
use stead_client::{ClientEvent, RequestId};
use stead_protocol::handshake::RejectReason;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemKind, Items, ThreadId, changed_item, fold,
};

use crate::composer::Composer;
use crate::connect::EnvironmentEvent;
use crate::render::{self, conversation};

/// How many lines one step of the mouse wheel scrolls.
const WHEEL_LINES: usize = 3;

/// Something that happens to the app.
#[derive(Clone, Debug)]
pub enum AppInput {
    /// A client state event from an Environment.
    Environment(EnvironmentEvent),
    /// An event from the terminal `stead` itself runs in.
    Tty(Event),
    /// Time passed.
    Tick,
}

/// Something the app wants done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Send this request, then tell the app its id with [`App::requested`].
    Request(RequestBody),
    /// Subscribe to this Thread's log, from its start.
    Subscribe(ThreadId),
    /// Leave the TUI.
    Exit(Exit),
}

/// Why the app is done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The user quit.
    Quit,
    /// Steady refused this client, so nothing more will arrive.
    Rejected(RejectReason),
    /// Steady refused to open a Thread, for this reason.
    Failed(String),
}

/// Where the connection to Steady is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    Connecting,
    Connected,
    Reconnecting,
}

/// What the status line says the open Thread is doing. Unlike the protocol's `ThreadState`, it
/// covers what only this client knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadStatus {
    /// Its log hasn't arrived yet.
    Opening,
    Idle,
    /// A Turn is running, or is about to.
    Working,
    /// Steady hasn't answered the request to interrupt its Turn yet.
    Interrupting,
}

/// Everything there is to draw, which [`render::draw`] takes.
#[derive(Clone, Copy, Debug)]
pub struct ViewState<'a> {
    pub(crate) connection: ConnectionState,
    pub(crate) status: ThreadStatus,
    /// The Thread's title, or else its directory.
    pub(crate) name: &'a str,
    pub(crate) items: &'a Items,
    /// How many lines the conversation is scrolled up from its end.
    pub(crate) scroll: usize,
    pub(crate) composer: &'a Composer,
    /// How many messages Steady hasn't answered yet.
    pub(crate) sending: usize,
    /// What went wrong with the last request.
    pub(crate) notice: Option<&'a str>,
    /// Counts up as time passes.
    pub(crate) ticks: usize,
}

/// A request Steady hasn't answered.
#[derive(Debug)]
struct Asked {
    body: RequestBody,
    /// How many items there were when it was sent.
    items: usize,
}

/// The TUI's state.
#[derive(Debug)]
pub struct App {
    cwd: String,
    size: Size,
    connection: ConnectionState,
    /// The open Thread, once Steady has said which it is.
    thread: Option<Thread>,
    /// Whether the Thread's log has arrived.
    loaded: bool,
    items: Items,
    /// How many of the items were there when Steady last said that no Turn was running or
    /// due. The messages among them don't wait for a Turn.
    settled: usize,
    /// The requests Steady hasn't answered.
    unanswered: BTreeMap<RequestId, Asked>,
    composer: Composer,
    scroll: usize,
    notice: Option<String>,
    ticks: usize,
}

impl App {
    /// An app that will open the newest Thread in `cwd`, an absolute path, or create one.
    pub fn new(cwd: String) -> Self {
        Self {
            cwd,
            size: Size::default(),
            connection: ConnectionState::Connecting,
            thread: None,
            loaded: false,
            items: Items::new(),
            settled: 0,
            unanswered: BTreeMap::new(),
            composer: Composer::default(),
            scroll: 0,
            notice: None,
            ticks: 0,
        }
    }

    /// What to draw now.
    pub fn view(&self) -> ViewState<'_> {
        let title = self.thread.as_ref().and_then(|it| it.title.as_deref());
        ViewState {
            connection: self.connection,
            status: self.status(),
            name: title.unwrap_or(&self.cwd),
            items: &self.items,
            scroll: self.scroll,
            composer: &self.composer,
            sending: self.sending(),
            notice: self.notice.as_deref(),
            ticks: self.ticks,
        }
    }

    /// Handles one input, and returns what to do about it, in order.
    pub fn handle(&mut self, input: AppInput) -> Vec<Effect> {
        match input {
            AppInput::Environment(event) => self.client_event(event.event),
            AppInput::Tty(event) => self.tty_event(event),
            AppInput::Tick => {
                self.ticks = self.ticks.wrapping_add(1);
                Vec::new()
            }
        }
    }

    /// Records the id that the request of an [`Effect::Request`] was sent under.
    pub fn requested(&mut self, id: RequestId, body: RequestBody) {
        let items = self.items.len();
        self.unanswered.insert(id, Asked { body, items });
    }

    fn client_event(&mut self, event: ClientEvent) -> Vec<Effect> {
        match event {
            ClientEvent::Connected { .. } => {
                let first = self.connection == ConnectionState::Connecting;
                self.connection = ConnectionState::Connected;
                if first {
                    return vec![Effect::Request(RequestBody::ThreadList)];
                }
            }
            ClientEvent::Disconnected => self.connection = ConnectionState::Reconnecting,
            ClientEvent::Rejected { reason } => return vec![Effect::Exit(Exit::Rejected(reason))],
            ClientEvent::Response {
                request_id,
                outcome,
            } => {
                if let Some(asked) = self.unanswered.remove(&request_id) {
                    return self.answered(asked, outcome);
                }
            }
            // The app only ever subscribes to its one Thread.
            ClientEvent::ThreadLogSnapshot { items, .. } => {
                self.items = items;
                self.loaded = true;
                self.settled = 0;
                self.clamp_scroll();
                return self.check_waiting_messages();
            }
            ClientEvent::ThreadLogEntry { entry, .. } => {
                self.fold_entry(&entry);
                if matches!(&entry.body, EntryBody::Create { item } if is_turn_end(item)) {
                    return self.check_waiting_messages();
                }
            }
            ClientEvent::SubscribeFailed { error, .. } => {
                return vec![Effect::Exit(Exit::Failed(error.message))];
            }
            _ => {}
        }
        Vec::new()
    }

    /// Takes Steady's answer to a request.
    fn answered(&mut self, asked: Asked, outcome: Outcome) -> Vec<Effect> {
        match (asked.body, outcome) {
            (RequestBody::ThreadList, Outcome::Result(ResponseBody::ThreadList { threads }))
                if let Some(open) = &self.thread =>
            {
                let now = threads.iter().find(|thread| thread.id == open.id);
                if now.is_some_and(|thread| thread.state == ThreadState::Idle) {
                    self.settled = asked.items;
                }
                Vec::new()
            }
            (RequestBody::ThreadList, Outcome::Result(ResponseBody::ThreadList { threads })) => {
                // Steady lists Threads oldest first.
                let newest = threads
                    .into_iter()
                    .rfind(|thread| Path::new(&thread.cwd) == Path::new(&self.cwd));
                match newest {
                    Some(thread) => self.open(thread),
                    None => vec![Effect::Request(RequestBody::ThreadCreate {
                        cwd: self.cwd.clone(),
                        title: None,
                    })],
                }
            }
            (_, Outcome::Result(ResponseBody::ThreadCreated { thread })) => self.open(thread),
            (_, Outcome::Result(_)) => Vec::new(),
            (RequestBody::ThreadSend { text, .. }, Outcome::Error(error)) => {
                self.composer.restore(&text);
                self.fail(error);
                Vec::new()
            }
            (RequestBody::ThreadInterrupt { .. }, Outcome::Error(error)) => {
                // The Turn has ended meanwhile, which is what the user wanted.
                if error.code == ErrorCode::ThreadNotWorking {
                    self.settled = asked.items;
                } else {
                    self.fail(error);
                }
                Vec::new()
            }
            (_, Outcome::Error(error)) if self.thread.is_some() => {
                self.fail(error);
                Vec::new()
            }
            (_, Outcome::Error(error)) => vec![Effect::Exit(Exit::Failed(error.message))],
        }
    }

    fn open(&mut self, thread: Thread) -> Vec<Effect> {
        let id = thread.id.clone();
        self.thread = Some(thread);
        vec![Effect::Subscribe(id)]
    }

    fn fail(&mut self, error: RequestError) {
        self.notice = Some(error.message);
    }

    /// Asks Steady what the Thread is doing if messages seem to wait for a Turn with none
    /// running. When the Harness died, Steady may have given up on them, and the log doesn't
    /// say on which.
    fn check_waiting_messages(&self) -> Vec<Effect> {
        let items = self.items.as_slice();
        if !is_turn_running(items) && is_message_waiting(items, self.settled) {
            return vec![Effect::Request(RequestBody::ThreadList)];
        }
        Vec::new()
    }

    /// Folds an entry in. A conversation that is scrolled up stays where it is when something
    /// below what it shows changes height.
    fn fold_entry(&mut self, entry: &Entry) {
        let id = changed_item(entry);
        let width = self.conversation_size().width;
        let height = |items: &Items| conversation::height_of(items, &id, width);
        let is_below = conversation::lines_after(&self.items, &id, width) < self.scroll;
        let before = is_below.then(|| height(&self.items));
        self.items = fold(std::mem::take(&mut self.items), entry);
        if let Some(before) = before {
            self.scroll = (self.scroll + height(&self.items)).saturating_sub(before);
        }
    }

    fn tty_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => return self.key(key),
            Event::Paste(text) => self.composer.insert(&text),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_up(WHEEL_LINES),
                MouseEventKind::ScrollDown => self.scroll_down(WHEEL_LINES),
                _ => {}
            },
            Event::Resize(width, height) => {
                self.size = Size::new(width, height);
                self.clamp_scroll();
            }
            _ => {}
        }
        Vec::new()
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        self.notice = None;
        let page = usize::from(self.conversation_size().height).max(1);
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => return self.interrupt_or_quit(),
            (KeyCode::Char('j'), KeyModifiers::CONTROL)
            // Few terminals tell Shift-Enter from Enter.
            | (KeyCode::Enter, KeyModifiers::SHIFT) => self.composer.insert("\n"),
            (KeyCode::Enter, _) => return self.send(),
            (KeyCode::Char(typed), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                self.composer.insert(typed.encode_utf8(&mut [0; 4]));
            }
            (KeyCode::Backspace, _) => self.composer.backspace(),
            (KeyCode::Left, _) => self.composer.left(),
            (KeyCode::Right, _) => self.composer.right(),
            (KeyCode::Home, _) => self.composer.home(),
            (KeyCode::End, _) => self.composer.end(),
            (KeyCode::PageUp, _) => self.scroll_up(page),
            (KeyCode::PageDown, _) => self.scroll_down(page),
            _ => {}
        }
        Vec::new()
    }

    /// Sends the message, unless it is blank or there is no Thread to send it to yet.
    fn send(&mut self) -> Vec<Effect> {
        let Some(thread) = &self.thread else {
            return Vec::new();
        };
        if self.composer.text().trim().is_empty() {
            return Vec::new();
        }
        self.scroll = 0;
        vec![Effect::Request(RequestBody::ThreadSend {
            thread_id: thread.id.clone(),
            text: self.composer.take(),
        })]
    }

    /// Interrupts the Turn if one is running or due, and quits otherwise. It also quits when
    /// Steady hasn't answered an earlier interrupt, so that a Steady that is gone doesn't
    /// keep the user here.
    fn interrupt_or_quit(&self) -> Vec<Effect> {
        match (&self.thread, self.status()) {
            (Some(thread), ThreadStatus::Working) => {
                vec![Effect::Request(RequestBody::ThreadInterrupt {
                    thread_id: thread.id.clone(),
                })]
            }
            _ => vec![Effect::Exit(Exit::Quit)],
        }
    }

    fn status(&self) -> ThreadStatus {
        let interrupting =
            |asked: &Asked| matches!(asked.body, RequestBody::ThreadInterrupt { .. });
        let items = self.items.as_slice();
        if !self.loaded {
            ThreadStatus::Opening
        } else if self.unanswered.values().any(interrupting) {
            ThreadStatus::Interrupting
        } else if self.sending() > 0
            || is_turn_running(items)
            || is_message_waiting(items, self.settled)
        {
            ThreadStatus::Working
        } else {
            ThreadStatus::Idle
        }
    }

    /// How many messages Steady hasn't answered yet.
    fn sending(&self) -> usize {
        let is_send = |asked: &&Asked| matches!(asked.body, RequestBody::ThreadSend { .. });
        self.unanswered.values().filter(is_send).count()
    }

    fn conversation_size(&self) -> Size {
        render::conversation_size(&self.composer, self.size)
    }

    fn scroll_up(&mut self, lines: usize) {
        self.scroll += lines;
        self.clamp_scroll();
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    /// Keeps the conversation from scrolling past its first line.
    fn clamp_scroll(&mut self) {
        if self.scroll > 0 {
            let size = self.conversation_size();
            let height = usize::from(size.height);
            let lines = conversation::tail(&self.items, size.width, self.scroll + height).len();
            self.scroll = self.scroll.min(lines.saturating_sub(height));
        }
    }
}

fn is_turn_end(item: &Item) -> bool {
    matches!(item.kind, ItemKind::TurnFinished { .. })
}

/// The Thread's own items, last first. A Subagent's say nothing about the Thread's Turn.
fn own_items_reversed(items: &[Item]) -> impl Iterator<Item = &Item> {
    items.iter().rev().filter(|item| item.scope.is_none())
}

fn is_turn_running(items: &[Item]) -> bool {
    own_items_reversed(items)
        .find(|item| item.kind == ItemKind::TurnStarted || is_turn_end(item))
        .is_some_and(|item| item.kind == ItemKind::TurnStarted)
}

/// Whether a message after the first `settled` items waits for the Harness to take it, which
/// anchors the message.
fn is_message_waiting(items: &[Item], settled: usize) -> bool {
    // Messages are taken in order, so none before the last one taken still waits.
    own_items_reversed(items.get(settled..).unwrap_or_default())
        .find(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .is_some_and(|item| item.anchor.is_none())
}
