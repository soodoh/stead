//! Neither a `kill -9` of Steady nor an `execve` loses or repeats anything: real `steady`,
//! `steady hold` and `stead-fake-harness` processes, driven through `stead-client`.
//!
//! Each test stops Steady over and over, at chosen [`Point`]s of its work with a holder. It
//! finds them from outside, with a [`HolderLink`] between the two.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use common::claude::{FakeClaude, Follower, outcomes, says, shape};
use common::process::{Scratch, restart, restarted};
use common::{PATIENCE, next_event};
use serde_json::json;
use stead_client::{ClientEvent, RequestId};
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_holder::protocol::{self, ClientMessage, Decoder, HolderMessage, Message};
use stead_holder::spool::Record;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::thread_log::ItemKind;

/// A point of Steady's work with a holder at which it stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Point {
    /// Steady has read output of a batch that it hasn't committed.
    MidBatch,
    /// Steady has committed a batch, and the holder doesn't hear that it did.
    BeforeAcknowledge,
    /// The holder has just heard that Steady committed a batch, and may have dropped it.
    AfterAcknowledge,
    /// The holder has got only half of a prompt.
    MidSend,
    /// The holder has written a prompt to the Harness, and Steady doesn't hear that it did.
    BeforeInputWritten,
}

const POINTS: [Point; 5] = [
    Point::MidBatch,
    Point::BeforeAcknowledge,
    Point::AfterAcknowledge,
    Point::MidSend,
    Point::BeforeInputWritten,
];

/// How much of the message that a [`HolderLink`] stops at still gets through.
enum Passes {
    Nothing,
    Half,
    Everything,
}

impl Point {
    /// Whether this is where Steady sends `message` to the holder.
    fn is_at_sent(self, message: &ClientMessage) -> Option<Passes> {
        match (self, message) {
            (Self::BeforeAcknowledge, ClientMessage::Acknowledge { .. }) => Some(Passes::Nothing),
            (Self::AfterAcknowledge, ClientMessage::Acknowledge { .. }) => Some(Passes::Everything),
            (Self::MidSend, ClientMessage::WriteInput { .. }) => Some(Passes::Half),
            _ => None,
        }
    }

    /// Whether this is where the holder sends `message` to Steady.
    fn is_at_received(self, message: &HolderMessage) -> Option<Passes> {
        let HolderMessage::Record(record) = message else {
            return None;
        };
        match (self, &record.record) {
            (Self::MidBatch, Record::Output { .. }) => Some(Passes::Everything),
            (Self::BeforeInputWritten, Record::InputWritten { .. }) => Some(Passes::Nothing),
            _ => None,
        }
    }
}

/// Where a [`HolderLink`] stops next, and what it does there.
struct Stop {
    point: Point,
    act: Box<dyn FnOnce() + Send>,
    reached: Sender<()>,
}

/// Sits between a holder and every Steady that connects to it from now on, and passes on what
/// they say until it gets to a [`Point`]. From there nothing gets through any more on that
/// connection, whichever Steady is behind it.
struct HolderLink {
    /// Where Steady looks for the holder.
    socket: PathBuf,
    /// Where the holder is instead.
    holder: PathBuf,
    next_stop: Arc<Mutex<Option<Stop>>>,
}

impl HolderLink {
    fn install(socket: PathBuf) -> Self {
        // As long as the original, which is close to the platform's limit.
        let holder = socket.with_extension("real");
        fs::rename(&socket, &holder).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        let next_stop = Arc::<Mutex<Option<Stop>>>::default();
        let link = Self {
            socket,
            holder: holder.clone(),
            next_stop: Arc::clone(&next_stop),
        };
        thread::spawn(move || {
            for steady in listener.incoming() {
                let steady = steady.unwrap();
                // Without a holder, Steady finds the connection closed.
                if let Ok(holder) = UnixStream::connect(&holder) {
                    connect(&steady, &holder, &next_stop);
                }
            }
        });
        link
    }

    /// Stops at the next `point`: it runs `act` right there, and then says so.
    fn stop_at(&self, point: Point, act: impl FnOnce() + Send + 'static) -> Receiver<()> {
        let (reached, is_reached) = mpsc::channel();
        let stop = Stop {
            point,
            act: Box::new(act),
            reached,
        };
        *self.next_stop.lock().unwrap() = Some(stop);
        is_reached
    }
}

impl Drop for HolderLink {
    fn drop(&mut self) {
        // The scratch directory ends the holder, and may not get through to it here.
        let _ = fs::rename(&self.holder, &self.socket);
    }
}

/// Passes on what Steady and the holder say to each other, in the background.
fn connect(steady: &UnixStream, holder: &UnixStream, next_stop: &Arc<Mutex<Option<Stop>>>) {
    let stopped = Arc::<AtomicBool>::default();
    let ends = |from: &UnixStream, to: &UnixStream| {
        let (from, to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
        (from, to, Arc::clone(next_stop), Arc::clone(&stopped))
    };
    let (from, to, next_stop, stopped) = ends(steady, holder);
    thread::spawn(move || pass_on(from, to, &next_stop, &stopped, Point::is_at_sent));
    let (from, to, next_stop, stopped) = ends(holder, steady);
    thread::spawn(move || pass_on(from, to, &next_stop, &stopped, Point::is_at_received));
}

/// Passes on messages one way, until either end goes away.
fn pass_on<M: Message>(
    mut from: UnixStream,
    mut to: UnixStream,
    next_stop: &Mutex<Option<Stop>>,
    stopped: &AtomicBool,
    is_at: fn(Point, &M) -> Option<Passes>,
) {
    let mut decoder = Decoder::<M>::new();
    let mut buf = [0; 64 * 1024];
    while let Ok(read @ 1..) = from.read(&mut buf) {
        decoder.push(&buf[..read]);
        while let Some(message) = decoder.next_message().unwrap() {
            if stopped.load(Ordering::SeqCst) {
                continue;
            }
            let frame = protocol::encode(&message).unwrap();
            let reached = {
                let mut next_stop = next_stop.lock().unwrap();
                let passes = next_stop
                    .as_ref()
                    .and_then(|stop| is_at(stop.point, &message));
                passes.and_then(|passes| Some((passes, next_stop.take()?)))
            };
            let Some((passes, stop)) = reached else {
                // It fails when the other end has gone, which ends both ways.
                let _ = to.write_all(&frame);
                continue;
            };
            stopped.store(true, Ordering::SeqCst);
            let passes = match passes {
                Passes::Nothing => 0,
                Passes::Half => frame.len() / 2,
                Passes::Everything => frame.len(),
            };
            let _ = to.write_all(&frame[..passes]);
            (stop.act)();
            let _ = stop.reached.send(());
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

/// How many tool calls the long Turn makes, with a message before each.
const STEPS: usize = 80;
/// How many chunks each of those messages streams in.
const CHUNKS: usize = 5;
/// How many times each test goes through all the [`POINTS`].
const ROUNDS: usize = 2;

fn tool_output(step: usize) -> String {
    (0..10).map(|line| format!("{step}:{line}\n")).collect()
}

/// A long Turn with tool output, and a short one for each message sent meanwhile.
fn script() -> Scenario {
    let mut long = TurnSpec::new();
    for step in 0..STEPS {
        let id = format!("tool-{step}");
        long = long
            .with_action(Action::text_burst(CHUNKS, format!("s{step}c"), true, 5))
            .with_action(Action::tool_use(&id, "Bash", json!({ "command": "ls" })))
            .with_action(Action::tool_result(&id, json!(tool_output(step)), false));
    }
    let mut scenario = Scenario::claude().with_turn(long);
    for message in 0..ROUNDS * POINTS.len() {
        scenario = scenario.with_turn(says(&format!("Answer {message}")));
    }
    scenario
}

/// What the [`script`] does, as [`shape`] puts it.
fn scripted_items() -> Vec<String> {
    let mut items = vec!["started".to_owned()];
    for step in 0..STEPS {
        let text: String = (0..CHUNKS)
            .map(|chunk| format!("s{step}c{chunk}"))
            .collect();
        items.push(format!("assistant: {text}"));
        items.push(format!("Bash: {} (Completed)", tool_output(step)));
    }
    items.push("completed".to_owned());
    for message in 0..ROUNDS * POINTS.len() {
        items.push("started".to_owned());
        items.push(format!("assistant: Answer {message}"));
        items.push("completed".to_owned());
    }
    items
}

/// A client that stays subscribed to one Thread, and counts how often it connected again and
/// how often it was sent the whole log rather than what it missed.
struct Subscriber {
    thread: Follower,
    connections: usize,
    snapshots: usize,
}

impl Subscriber {
    fn next_event(&mut self) -> ClientEvent {
        let event = next_event(&self.thread.client);
        match event {
            ClientEvent::Connected { .. } => self.connections += 1,
            ClientEvent::ThreadLogSnapshot { .. } => self.snapshots += 1,
            _ => {}
        }
        event
    }

    fn send(&self, text: &str) -> RequestId {
        self.thread.client.request(RequestBody::ThreadSend {
            thread_id: self.thread.thread_id.clone(),
            text: text.to_owned(),
        })
    }

    fn wait_until_accepted(&mut self, message: RequestId) {
        loop {
            if let ClientEvent::Response {
                request_id,
                outcome,
            } = self.next_event()
                && request_id == message
            {
                assert!(
                    matches!(outcome, Outcome::Result(ResponseBody::ThreadSent { .. })),
                    "{outcome:?}"
                );
                return;
            }
        }
    }

    fn wait_for_connection(&mut self, count: usize) {
        while self.connections < count {
            self.next_event();
        }
    }
}

/// Runs the [`script`] while Steady is replaced at each of the [`POINTS`] in turn, and checks
/// that every item and every prompt arrived exactly once.
///
/// `at_point` is told the Steady's pid right at the point, and `replace` then has the next
/// one in its place.
fn arrives_exactly_once(
    scratch: &mut Scratch,
    at_point: fn(i32),
    mut replace: impl FnMut(&mut Scratch),
) {
    let claude = FakeClaude::install_at(&scratch.bin().join("claude"), &script());
    scratch.serve();
    let mut client = Subscriber {
        thread: Follower::of_a_new_thread_on(scratch.connect()),
        connections: 0,
        snapshots: 0,
    };
    let go = client.send("Go");
    client.wait_until_accepted(go);
    let is_streaming = |items: &[String]| items.iter().any(|item| item.starts_with("assistant"));
    while !is_streaming(&shape(&client.thread.items())) {
        client.next_event();
    }

    // The next Steady is the first to connect through the link.
    let [socket] = scratch.holder_sockets().try_into().unwrap();
    let link = HolderLink::install(socket);
    replace(scratch);
    client.wait_for_connection(1);
    let mut sent = vec!["Go".to_owned()];
    for (message, point) in [POINTS; ROUNDS].into_iter().flatten().enumerate() {
        let text = format!("Message {message}");
        let pid = scratch.pid();
        let reached = link.stop_at(point, move || at_point(pid));
        let request = client.send(&text);
        reached
            .recv_timeout(PATIENCE)
            .unwrap_or_else(|_| panic!("Steady never got to {point:?}"));
        replace(scratch);
        client.wait_until_accepted(request);
        client.wait_for_connection(2 + message);
        sent.push(text);
    }
    while outcomes(&client.thread.items()).len() < sent.len() {
        client.next_event();
    }

    let items = client.thread.items();
    let (messages, done): (Vec<_>, Vec<_>) = items
        .iter()
        .cloned()
        .partition(|item| matches!(item.kind, ItemKind::UserMessage { .. }));
    assert_eq!(shape(&done), scripted_items());
    let said: Vec<_> = sent.iter().map(|text| format!("user: {text}")).collect();
    assert_eq!(shape(&messages), said);
    sent.insert(0, "initialize".to_owned());
    assert_eq!(claude.received(), sent);
    assert_eq!(claude.launches().len(), 1);

    // It went on from its cursor every time, and has what a client without one gets.
    assert_eq!(client.snapshots, 1);
    let thread_id = client.thread.thread_id.clone();
    let other = Follower::follow(scratch.connect(), thread_id);
    assert_eq!(other.wait_for_turns(outcomes(&items).len()), items);
    assert_eq!(scratch.logged_pids().len(), 2 + ROUNDS * POINTS.len());
}

#[test]
fn killing_steady_loses_and_repeats_nothing() {
    let kill = |pid| {
        // SAFETY: kill(2) has no memory effects.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    };
    arrives_exactly_once(&mut Scratch::new(), kill, |scratch| {
        scratch.kill();
        scratch.serve();
    });
}

#[test]
fn restarting_steady_in_place_loses_and_repeats_nothing() {
    let mut scratch = Scratch::new();
    let copy = scratch.copy_steady();
    arrives_exactly_once(
        &mut scratch,
        |_| {},
        |scratch| {
            assert_eq!(restart(&scratch.connect(), &copy), restarted());
        },
    );
    let pid = scratch.pid();
    assert!(scratch.logged_pids().iter().all(|logged| *logged == pid));
}
