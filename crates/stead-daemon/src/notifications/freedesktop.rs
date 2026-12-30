//! Shows notifications on a Linux desktop, through the `org.freedesktop.Notifications` server on the
//! session bus. A thread of its own holds the one connection to the bus.
//!
//! A machine without a desktop has no session bus, or no such server on it. Then this stays quiet,
//! and its [status](Sink::status) says why. It tries again with each notification, since a desktop
//! can start after Steady does.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{self as std_mpsc, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures_util::future::{Either, select};
use futures_util::stream::{self, StreamExt};
use stead_protocol::notification::{NotificationClicked, NotificationObject};
use zbus::proxy::{OwnerChangedStream, SignalStream};
use zbus::zvariant::Variant;
use zbus::{Connection, Message, Proxy};

use super::decision::Notification;
use super::sink::{BackendState, BackendStatus, OnClick, Sink};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// The action that clicking the notification itself stands for.
const DEFAULT_ACTION: &str = "default";

/// How long the server has to answer, so that one that hangs holds nothing up for good.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the last notifications have to go out when Steady stops.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// Connects to the session bus.
type Connect =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = zbus::Result<Connection>>>> + Send + 'static>;

enum Command {
    Deliver(Box<Notification>),
    Withdraw(NotificationObject),
}

/// The [`Sink`] of a Linux desktop.
pub struct DesktopSink {
    /// `None` only while this is being dropped.
    commands: Option<UnboundedSender<Command>>,
    state: Arc<Mutex<BackendState>>,
    /// Closes when the thread has ended.
    ended: Mutex<Receiver<()>>,
}

impl DesktopSink {
    /// Connects to the session bus in the background. `on_click` hears of every click.
    pub fn start(on_click: OnClick) -> Self {
        let connect = || async {
            zbus::connection::Builder::session()
                .method_timeout(CALL_TIMEOUT)
                .build()
                .await
        };
        Self::start_with(Box::new(move || Box::pin(connect())), on_click)
    }

    /// Like [`start`](Self::start), on the bus that `connect` connects to.
    fn start_with(connect: Connect, on_click: OnClick) -> Self {
        let (commands, inbox) = unbounded();
        let state = Arc::new(Mutex::new(BackendState::Connecting));
        let (alive, ended) = std_mpsc::channel();
        let backend = Backend {
            connect,
            on_click,
            state: Arc::clone(&state),
            desktop: None,
        };
        let spawned = thread::Builder::new()
            .name("steady-desktop".to_owned())
            .spawn(move || {
                let _alive = alive;
                zbus::block_on(backend.run(inbox));
            });
        if let Err(error) = spawned {
            set(&state, unavailable(&error));
        }
        Self {
            commands: Some(commands),
            state,
            ended: Mutex::new(ended),
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            // It fails only when the thread couldn't start.
            let _ = commands.unbounded_send(command);
        }
    }
}

impl Sink for DesktopSink {
    fn deliver(&self, _recipient: &str, notification: &Notification) {
        self.send(Command::Deliver(Box::new(notification.clone())));
    }

    fn withdraw(&self, _recipient: &str, object: &NotificationObject) {
        self.send(Command::Withdraw(object.clone()));
    }

    fn status(&self) -> BackendStatus {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        BackendStatus {
            backend: NAME,
            state: state.clone(),
        }
    }
}

impl Drop for DesktopSink {
    fn drop(&mut self) {
        // The thread ends once it has done what it was sent.
        drop(self.commands.take());
        let ended = self.ended.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = ended.recv_timeout(STOP_TIMEOUT);
    }
}

fn set(state: &Mutex<BackendState>, to: BackendState) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if *state != to {
        match &to {
            BackendState::Unavailable { reason } => {
                tracing::info!(reason, "desktop notifications are unavailable");
            }
            BackendState::Ready { server } => tracing::info!(server, "desktop notifications work"),
            BackendState::Connecting => {}
        }
        *state = to;
    }
}

fn unavailable(reason: &impl ToString) -> BackendState {
    BackendState::Unavailable {
        reason: reason.to_string(),
    }
}

/// What the thread works with.
struct Backend {
    connect: Connect,
    on_click: OnClick,
    state: Arc<Mutex<BackendState>>,
    /// The connection, while there is one.
    desktop: Option<Desktop>,
}

/// What comes from the bus.
enum Heard {
    Signal(Message),
    /// A server came to the bus, or left it.
    ServerChanged,
}

impl Backend {
    /// Does what it is sent, until nobody can send it anything more.
    async fn run(mut self, mut inbox: UnboundedReceiver<Command>) {
        if self.connected().await {
            self.look_at_server().await;
        }
        loop {
            let Some(desktop) = &mut self.desktop else {
                match inbox.next().await {
                    Some(command) => self.obey(command).await,
                    None => return,
                }
                continue;
            };
            match select(inbox.next(), desktop.heard.next()).await {
                Either::Left((Some(command), _)) => self.obey(command).await,
                Either::Left((None, _)) => return,
                Either::Right((Some(Heard::Signal(signal)), _)) => {
                    if let Some(click) = desktop.showing.clicked(&signal) {
                        (self.on_click)(click);
                    }
                }
                Either::Right((Some(Heard::ServerChanged), _)) => {
                    if desktop.keep_what_the_server_shows().await {
                        self.look_at_server().await;
                    } else {
                        set(
                            &self.state,
                            unavailable(&"no notification server is running"),
                        );
                    }
                }
                Either::Right((None, _)) => {
                    self.desktop = None;
                    set(&self.state, unavailable(&"the session bus went away"));
                }
            }
        }
    }

    /// Whether there is a connection to the bus, after trying to make one if there wasn't.
    async fn connected(&mut self) -> bool {
        if self.desktop.is_none() {
            let connected = match (self.connect)().await {
                Ok(connection) => Desktop::on(connection).await,
                Err(error) => Err(error),
            };
            match connected {
                Ok(desktop) => self.desktop = Some(desktop),
                Err(error) => {
                    let reason = format!("cannot reach the session bus: {error}");
                    set(&self.state, unavailable(&reason));
                }
            }
        }
        self.desktop.is_some()
    }

    /// Finds out whether there is a notification server, and what it can do. Returns whether one
    /// answers.
    async fn look_at_server(&mut self) -> bool {
        let Some(desktop) = &mut self.desktop else {
            return false;
        };
        let state = match desktop.look_at_server().await {
            Ok(server) => BackendState::Ready { server },
            Err(error) => no_server(&error),
        };
        let answers = matches!(state, BackendState::Ready { .. });
        set(&self.state, state);
        answers
    }

    async fn obey(&mut self, command: Command) {
        match command {
            Command::Deliver(notification) => {
                if !self.connected().await {
                    return;
                }
                let is_ready = matches!(
                    *self.state.lock().unwrap_or_else(PoisonError::into_inner),
                    BackendState::Ready { .. }
                );
                if !is_ready && !self.look_at_server().await {
                    return;
                }
                let Some(desktop) = &mut self.desktop else {
                    return;
                };
                if let Err(error) = desktop.show(*notification).await {
                    tracing::debug!(%error, "cannot show a notification");
                    set(&self.state, no_server(&error));
                }
            }
            Command::Withdraw(object) => {
                if let Some(desktop) = &mut self.desktop {
                    desktop.close(&object).await;
                }
            }
        }
    }
}

fn no_server(error: &zbus::Error) -> BackendState {
    unavailable(&format!("no notification server answers: {error}"))
}

/// One notification that shows, as far as the server has said.
struct Shown {
    id: u32,
    /// The server that gave it the id, by its name on the bus.
    server: Option<String>,
    object: NotificationObject,
    needs_you_id: Option<String>,
    /// The token that came for it, right before the click on it.
    activation_token: Option<String>,
}

/// Every notification that shows, as far as the servers have said.
///
/// A signal says which notification it is about by its id. The same id can be another program's, or
/// one that another server gave out, and those signals come here too. So it takes the id and the
/// server.
#[derive(Default)]
struct Showing(Vec<Shown>);

impl Showing {
    fn about(&self, object: &NotificationObject) -> Option<&Shown> {
        self.0.iter().find(|shown| shown.object == *object)
    }

    /// Takes in a signal of a server's, and returns the click that it stands for, if it does.
    fn clicked(&mut self, signal: &Message) -> Option<NotificationClicked> {
        let header = signal.header();
        let server = header.sender().map(|sender| sender.as_str());
        let body = signal.body();
        let is_it = |shown: &Shown, id| shown.id == id && shown.server.as_deref() == server;
        match header.member()?.as_str() {
            "ActivationToken" => {
                let (id, token): (u32, String) = body.deserialize().ok()?;
                let shown = self.0.iter_mut().find(|shown| is_it(shown, id))?;
                shown.activation_token = Some(token);
                None
            }
            "ActionInvoked" => {
                let (id, action): (u32, String) = body.deserialize().ok()?;
                let shown = self.0.iter_mut().find(|shown| is_it(shown, id))?;
                let activation_token = shown.activation_token.take();
                (action == DEFAULT_ACTION).then(|| NotificationClicked {
                    object: shown.object.clone(),
                    needs_you_id: shown.needs_you_id.clone(),
                    activation_token,
                })
            }
            "NotificationClosed" => {
                let (id, _reason): (u32, u32) = body.deserialize().ok()?;
                self.0.retain(|shown| !is_it(shown, id));
                None
            }
            _ => None,
        }
    }
}

/// A connection to the session bus.
struct Desktop {
    server: Proxy<'static>,
    heard: Pin<Box<dyn stream::Stream<Item = Heard> + Send>>,
    /// Whether the server takes markup in a body, so that plain text has to be escaped.
    takes_markup: bool,
    showing: Showing,
}

impl Desktop {
    async fn on(connection: Connection) -> zbus::Result<Self> {
        let server = Proxy::new_owned(connection, NAME, PATH, NAME).await?;
        let signals: SignalStream<'static> = server.receive_all_signals().await?;
        let owners: OwnerChangedStream<'static> = server.receive_owner_changed().await?;
        // When the connection is lost, the signals end, and so must the whole.
        let signals = signals
            .map(|signal| Some(Heard::Signal(signal)))
            .chain(stream::iter([None]));
        let owners = owners.map(|_| Some(Heard::ServerChanged));
        let heard = stream::select(signals, owners)
            .take_while(|heard| std::future::ready(heard.is_some()))
            .filter_map(std::future::ready);
        Ok(Self {
            server,
            heard: Box::pin(heard),
            takes_markup: false,
            showing: Showing::default(),
        })
    }

    /// Forgets what another server showed than the one that is there now. Its ids start over, so one
    /// from before could be another program's by now. Returns whether there is a server.
    ///
    /// It asks the bus, because a change can be old news: showing a notification can start a server.
    async fn keep_what_the_server_shows(&mut self) -> bool {
        let bus = self.server.connection().call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &NAME,
        );
        let answer = bus.await.ok();
        let now: Option<String> = answer.and_then(|answer| answer.body().deserialize().ok());
        self.showing.0.retain(|shown| shown.server == now);
        now.is_some()
    }

    /// The server's name and version. The bus starts one if it knows how to.
    async fn look_at_server(&mut self) -> zbus::Result<String> {
        let (name, _vendor, version, _spec): (String, String, String, String) =
            self.server.call("GetServerInformation", &()).await?;
        // One that doesn't say takes plain text.
        let capabilities = self.server.call("GetCapabilities", &()).await;
        let capabilities: Vec<String> = capabilities.unwrap_or_default();
        self.takes_markup = capabilities.iter().any(|it| it == "body-markup");
        Ok(format!("{name} {version}"))
    }

    async fn show(&mut self, notification: Notification) -> zbus::Result<()> {
        let Notification {
            object,
            title,
            body,
            needs_you_id,
            ..
        } = notification;
        let body = if self.takes_markup {
            escape(&body)
        } else {
            body
        };
        if self.showing.about(&object).is_some() {
            // The server may have changed without a word so far.
            self.keep_what_the_server_shows().await;
        }
        let replaces = self.showing.about(&object).map_or(0, |shown| shown.id);
        let hints: HashMap<&str, Variant<'_>> = HashMap::new();
        // The server's own choice of how long it shows.
        let expires = -1_i32;
        let answer = self
            .server
            .call_method(
                "Notify",
                &(
                    "Stead",
                    replaces,
                    "",
                    title,
                    body,
                    [DEFAULT_ACTION, "Open"].as_slice(),
                    hints,
                    expires,
                ),
            )
            .await?;
        let id: u32 = answer.body().deserialize()?;
        let server = answer.header().sender().map(ToString::to_string);
        self.showing
            .0
            .retain(|shown| shown.id != id && shown.object != object);
        self.showing.0.push(Shown {
            id,
            server,
            object,
            needs_you_id,
            activation_token: None,
        });
        Ok(())
    }

    async fn close(&mut self, object: &NotificationObject) {
        if self.showing.about(object).is_none() {
            return;
        }
        // The server may have changed without a word so far.
        self.keep_what_the_server_shows().await;
        let Some(id) = self.showing.about(object).map(|shown| shown.id) else {
            return;
        };
        self.showing.0.retain(|shown| shown.id != id);
        let closed: zbus::Result<()> = self.server.call("CloseNotification", &id).await;
        if let Err(error) = closed {
            // Some servers refuse one that the user has closed already.
            tracing::debug!(%error, "cannot take a notification away");
        }
    }
}

/// Text as the markup that shows it as it is.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for char in text.chars() {
        match char {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(char),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command as Process, Stdio};
    use std::sync::mpsc::{Sender, channel};
    use std::time::Instant;

    use stead_protocol::thread_log::ThreadId;
    use tempfile::TempDir;
    use zbus::connection::Builder;
    use zbus::zvariant::OwnedVariant;

    use super::*;
    use crate::settings::sections::NotificationKind;

    const PATIENCE: Duration = Duration::from_secs(20);

    /// What the fake server was asked to do.
    #[derive(Debug, PartialEq)]
    enum Asked {
        Notify {
            replaces: u32,
            title: String,
            body: String,
            actions: Vec<String>,
        },
        Close(u32),
    }

    /// A notification server that shows nothing, and gives out ids from 1.
    struct FakeServer {
        capabilities: Vec<String>,
        next_id: u32,
        asked: Sender<Asked>,
    }

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl FakeServer {
        fn get_server_information(&self) -> (String, String, String, String) {
            let it = ["Fake", "Stead", "1.0", "1.2"];
            it.map(str::to_owned).into()
        }

        fn get_capabilities(&self) -> Vec<String> {
            self.capabilities.clone()
        }

        #[expect(
            clippy::too_many_arguments,
            reason = "the desktop's interface has this many"
        )]
        fn notify(
            &mut self,
            app_name: String,
            replaces: u32,
            _app_icon: String,
            title: String,
            body: String,
            actions: Vec<String>,
            _hints: HashMap<String, OwnedVariant>,
            expires: i32,
        ) -> u32 {
            assert_eq!((app_name.as_str(), expires), ("Stead", -1));
            let _ = self.asked.send(Asked::Notify {
                replaces,
                title,
                body,
                actions,
            });
            if replaces != 0 {
                return replaces;
            }
            self.next_id += 1;
            self.next_id
        }

        fn close_notification(&self, id: u32) {
            let _ = self.asked.send(Asked::Close(id));
        }
    }

    /// A signal for a [`Server`] to send.
    enum Signal {
        ActivationToken(u32, &'static str),
        ActionInvoked(u32, &'static str),
        NotificationClosed(u32),
    }

    /// A running [`FakeServer`]. Dropping it takes it off the bus.
    struct Server {
        signals: Option<UnboundedSender<Signal>>,
        asked: Receiver<Asked>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Server {
        /// Runs on the connection that `builder` makes, and returns once it serves.
        fn start(
            builder: impl FnOnce() -> Builder<'static> + Send + 'static,
            markup: bool,
        ) -> Self {
            let (asked, was_asked) = channel();
            let (signals, mut to_send) = unbounded();
            let mut capabilities = vec!["actions".to_owned(), "body".to_owned()];
            capabilities.extend(markup.then(|| "body-markup".to_owned()));
            let server = FakeServer {
                capabilities,
                next_id: 0,
                asked,
            };
            let thread = thread::spawn(move || {
                zbus::block_on(async move {
                    let builder = builder().serve_at(PATH, server);
                    let connection = builder.build().await.unwrap();
                    while let Some(signal) = to_send.next().await {
                        let none = None::<&str>;
                        match signal {
                            Signal::ActivationToken(id, token) => {
                                let body = (id, token);
                                connection
                                    .emit_signal(none, PATH, NAME, "ActivationToken", &body)
                                    .await
                            }
                            Signal::ActionInvoked(id, action) => {
                                let body = (id, action);
                                connection
                                    .emit_signal(none, PATH, NAME, "ActionInvoked", &body)
                                    .await
                            }
                            Signal::NotificationClosed(id) => {
                                let body = (id, 2_u32);
                                connection
                                    .emit_signal(none, PATH, NAME, "NotificationClosed", &body)
                                    .await
                            }
                        }
                        .unwrap();
                    }
                });
            });
            Self {
                signals: Some(signals),
                asked: was_asked,
                thread: Some(thread),
            }
        }

        fn send(&self, signal: Signal) {
            let signals = self.signals.as_ref().unwrap();
            signals.unbounded_send(signal).unwrap();
        }

        #[track_caller]
        fn asked(&self) -> Asked {
            self.asked.recv_timeout(PATIENCE).expect("a call")
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            drop(self.signals.take());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A sink with a server at the other end of a socket, without a bus between them.
    fn connected(markup: bool) -> (DesktopSink, Server, Receiver<NotificationClicked>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let server = Server::start(
            || {
                Builder::unix_stream(theirs)
                    .server(zbus::Guid::generate())
                    .p2p()
            },
            markup,
        );
        let ours = Mutex::new(Some(ours));
        let connect = move || -> Pin<Box<dyn Future<Output = _>>> {
            let stream = ours.lock().unwrap().take();
            Box::pin(async {
                let Some(stream) = stream else {
                    return Err(zbus::Error::Failure("there is no bus".to_owned()));
                };
                Builder::unix_stream(stream).p2p().build().await
            })
        };
        let (on_click, clicks) = clicks();
        let sink = DesktopSink::start_with(Box::new(connect), on_click);
        (sink, server, clicks)
    }

    fn clicks() -> (OnClick, Receiver<NotificationClicked>) {
        let (clicked, clicks) = channel();
        let clicked = Mutex::new(clicked);
        let on_click = move |click| {
            let _ = clicked.lock().unwrap().send(click);
        };
        (Arc::new(on_click), clicks)
    }

    fn thread(id: &str) -> NotificationObject {
        NotificationObject::Thread {
            thread_id: ThreadId::new(id),
        }
    }

    fn notification(id: &str, body: &str) -> Notification {
        Notification {
            kind: NotificationKind::TurnFinished,
            object: thread(id),
            title: format!("Thread {id}"),
            body: body.to_owned(),
            needs_you_id: None,
        }
    }

    fn notify(replaces: u32, id: &str, body: &str) -> Asked {
        Asked::Notify {
            replaces,
            title: format!("Thread {id}"),
            body: body.to_owned(),
            actions: vec!["default".to_owned(), "Open".to_owned()],
        }
    }

    #[track_caller]
    fn wait_for_state(sink: &DesktopSink, is_it: impl Fn(&BackendState) -> bool) -> BackendState {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let state = sink.status().state;
            if is_it(&state) {
                return state;
            }
            assert!(Instant::now() < deadline, "still {state:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn ready() -> BackendState {
        BackendState::Ready {
            server: "Fake 1.0".to_owned(),
        }
    }

    #[test]
    fn shows_replaces_and_withdraws() {
        let (sink, server, _clicks) = connected(false);
        sink.deliver("local", &notification("a", "Turn <b>finished</b>"));
        assert_eq!(server.asked(), notify(0, "a", "Turn <b>finished</b>"));
        assert_eq!(wait_for_state(&sink, |it| *it == ready()), ready());
        sink.deliver("local", &notification("b", "Failed"));
        assert_eq!(server.asked(), notify(0, "b", "Failed"));
        sink.deliver("local", &notification("a", "Again"));
        assert_eq!(server.asked(), notify(1, "a", "Again"));

        sink.withdraw("local", &thread("a"));
        assert_eq!(server.asked(), Asked::Close(1));
        // It has gone, so the next one is new.
        sink.withdraw("local", &thread("a"));
        sink.deliver("local", &notification("a", "Once more"));
        assert_eq!(server.asked(), notify(0, "a", "Once more"));
    }

    #[test]
    fn text_is_escaped_for_a_server_that_takes_markup() {
        let (sink, server, _clicks) = connected(true);
        sink.deliver("local", &notification("a", "if a < b && c > d"));
        let escaped = "if a &lt; b &amp;&amp; c &gt; d";
        assert_eq!(server.asked(), notify(0, "a", escaped));
    }

    #[test]
    fn a_click_carries_what_it_was_about_and_the_activation_token() {
        let (sink, server, clicks) = connected(false);
        let question = Notification {
            needs_you_id: Some("item".to_owned()),
            ..notification("a", "Question")
        };
        sink.deliver("local", &question);
        sink.deliver("local", &notification("b", "Turn finished"));
        assert_eq!(server.asked(), notify(0, "a", "Question"));
        assert_eq!(server.asked(), notify(0, "b", "Turn finished"));

        server.send(Signal::ActivationToken(1, "token"));
        server.send(Signal::ActionInvoked(1, "default"));
        assert_eq!(
            clicks.recv_timeout(PATIENCE).unwrap(),
            NotificationClicked {
                object: thread("a"),
                needs_you_id: Some("item".to_owned()),
                activation_token: Some("token".to_owned()),
            }
        );

        // Another program's in between doesn't get in the way.
        server.send(Signal::ActivationToken(2, "mine"));
        server.send(Signal::ActivationToken(7, "another's"));
        server.send(Signal::ActionInvoked(7, "default"));
        server.send(Signal::NotificationClosed(7));
        server.send(Signal::ActionInvoked(2, "default"));
        let click = clicks.recv_timeout(PATIENCE).unwrap();
        assert_eq!(click.object, thread("b"));
        assert_eq!(click.activation_token.as_deref(), Some("mine"));

        // Another program's, another action, and one that the user closed first are no clicks.
        server.send(Signal::ActionInvoked(7, "default"));
        server.send(Signal::ActivationToken(2, "used up"));
        server.send(Signal::ActionInvoked(2, "other"));
        server.send(Signal::NotificationClosed(1));
        server.send(Signal::ActionInvoked(1, "default"));
        server.send(Signal::ActionInvoked(2, "default"));
        assert_eq!(
            clicks.recv_timeout(PATIENCE).unwrap(),
            NotificationClicked {
                object: thread("b"),
                needs_you_id: None,
                activation_token: None,
            }
        );
    }

    #[test]
    fn a_signal_of_another_server_is_about_another_notification() {
        let signal = |server: &'static str, member: &'static str, body: (u32, &str)| {
            let signal = Message::signal(PATH, NAME, member).sender(server);
            signal.build(&body).unwrap()
        };
        let closed = |server: &'static str| {
            let signal = Message::signal(PATH, NAME, "NotificationClosed").sender(server);
            signal.build(&(1_u32, 2_u32)).unwrap()
        };
        let mut showing = Showing(vec![Shown {
            id: 1,
            server: Some(":1.10".to_owned()),
            object: thread("a"),
            needs_you_id: None,
            activation_token: None,
        }]);
        for member in ["ActivationToken", "ActionInvoked"] {
            let heard = showing.clicked(&signal(":1.20", member, (1, "default")));
            assert_eq!(heard, None);
        }
        assert_eq!(showing.clicked(&closed(":1.20")), None);

        let clicked = showing.clicked(&signal(":1.10", "ActionInvoked", (1, "default")));
        assert_eq!(clicked.unwrap().activation_token, None);
        assert_eq!(showing.clicked(&closed(":1.10")), None);
        assert!(showing.0.is_empty());
    }

    #[test]
    fn stays_quiet_without_a_bus_and_says_why() {
        let (on_click, _clicks) = clicks();
        let none = || -> Pin<Box<dyn Future<Output = _>>> {
            Box::pin(async { Err(zbus::Error::Failure("there is no bus".to_owned())) })
        };
        let sink = DesktopSink::start_with(Box::new(none), on_click);
        let state = wait_for_state(&sink, |it| *it != BackendState::Connecting);
        let BackendState::Unavailable { reason } = state else {
            panic!("not unavailable: {state:?}");
        };
        assert!(
            reason.starts_with("cannot reach the session bus"),
            "{reason}"
        );
        sink.deliver("local", &notification("a", "Turn finished"));
        sink.withdraw("local", &thread("a"));
    }

    #[test]
    fn says_so_when_the_bus_goes_away() {
        let (sink, server, _clicks) = connected(false);
        wait_for_state(&sink, |it| *it == ready());
        drop(server);
        wait_for_state(&sink, |it| matches!(it, BackendState::Unavailable { .. }));
        sink.deliver("local", &notification("a", "Turn finished"));
    }

    /// A session bus of the test's own.
    struct Bus {
        daemon: Child,
        address: String,
        dir: TempDir,
    }

    impl Bus {
        /// `None` where there is no `dbus-daemon`.
        fn start() -> Option<Self> {
            let dir = TempDir::new().unwrap();
            let socket = dir.path().join("bus");
            let address = format!("unix:path={}", socket.display());
            let config = dir.path().join("session.conf");
            let services = dir.path().display();
            let policy =
                r#"<allow send_destination="*"/><allow receive_sender="*"/><allow own="*"/>"#;
            fs::write(
                &config,
                format!(
                    r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>{address}</listen><auth>EXTERNAL</auth>
<servicedir>{services}</servicedir><policy context="default">{policy}</policy></busconfig>"#
                ),
            )
            .unwrap();
            let daemon = Process::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .arg("--nofork")
                .stdin(Stdio::null())
                .spawn()
                .ok()?;
            let bus = Self {
                daemon,
                address,
                dir,
            };
            bus.wait_for(&socket);
            Some(bus)
        }

        fn wait_for(&self, socket: &Path) {
            let deadline = Instant::now() + PATIENCE;
            while UnixStream::connect(socket).is_err() {
                assert!(Instant::now() < deadline, "the bus never came up");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Has the bus start a notification server when somebody wants one. It touches the file at the
        /// returned path, for the test to start the server.
        fn starts_servers(&self) -> PathBuf {
            let wanted = self.dir.path().join("wanted");
            let service = format!(
                "[D-BUS Service]\nName={NAME}\nExec=/bin/touch {}\n",
                wanted.display()
            );
            fs::write(self.dir.path().join(format!("{NAME}.service")), service).unwrap();
            wanted
        }

        fn server(&self) -> Server {
            let address = self.address.clone();
            Server::start(move || Builder::address(address.as_str()).name(NAME), false)
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    #[test]
    fn works_on_a_session_bus_whose_server_comes_and_goes() {
        let Some(bus) = Bus::start() else {
            eprintln!("skipped: there is no `dbus-daemon` here");
            return;
        };
        let address = bus.address.clone();
        let connect = move || -> Pin<Box<dyn Future<Output = _>>> {
            let address = address.clone();
            Box::pin(async move { Builder::address(address.as_str()).build().await })
        };
        let (on_click, clicks) = clicks();
        let sink = DesktopSink::start_with(Box::new(connect), on_click);

        // A bus without a notification server.
        let state = wait_for_state(&sink, |it| *it != BackendState::Connecting);
        let BackendState::Unavailable { reason } = state else {
            panic!("not unavailable: {state:?}");
        };
        assert!(
            reason.starts_with("no notification server answers"),
            "{reason}"
        );
        sink.deliver("local", &notification("a", "Lost"));

        let server = bus.server();
        wait_for_state(&sink, |it| *it == ready());
        sink.deliver("local", &notification("a", "Turn finished"));
        // The one before was dropped, unless the server was there in time for it.
        while server.asked() != notify(0, "a", "Turn finished") {}
        server.send(Signal::ActivationToken(1, "token"));
        server.send(Signal::ActionInvoked(1, "default"));
        let click = clicks.recv_timeout(PATIENCE).unwrap();
        assert_eq!(click.object, thread("a"));
        assert_eq!(click.activation_token.as_deref(), Some("token"));

        // Another server's ids start over, so what the first one showed is neither replaced nor
        // withdrawn.
        drop(server);
        wait_for_state(&sink, |it| matches!(it, BackendState::Unavailable { .. }));
        let server = bus.server();
        wait_for_state(&sink, |it| *it == ready());
        sink.withdraw("local", &thread("a"));
        sink.deliver("local", &notification("a", "Again"));
        assert_eq!(server.asked(), notify(0, "a", "Again"));
    }

    #[test]
    fn keeps_track_of_what_it_shows_on_a_server_that_the_bus_starts_for_it() {
        let Some(bus) = Bus::start() else {
            eprintln!("skipped: there is no `dbus-daemon` here");
            return;
        };
        let address = bus.address.clone();
        let connect = move || -> Pin<Box<dyn Future<Output = _>>> {
            let address = address.clone();
            Box::pin(async move { Builder::address(address.as_str()).build().await })
        };
        let (on_click, clicks) = clicks();
        let sink = DesktopSink::start_with(Box::new(connect), on_click);
        wait_for_state(&sink, |it| matches!(it, BackendState::Unavailable { .. }));

        let wanted = bus.starts_servers();
        sink.deliver("local", &notification("a", "Turn finished"));
        sink.deliver("local", &notification("a", "Again"));
        let deadline = Instant::now() + PATIENCE;
        while !wanted.exists() {
            assert!(Instant::now() < deadline, "nobody wanted a server");
            thread::sleep(Duration::from_millis(5));
        }
        let server = bus.server();
        assert_eq!(server.asked(), notify(0, "a", "Turn finished"));
        assert_eq!(server.asked(), notify(1, "a", "Again"));
        // By now, the sink has heard that the server came.
        wait_for_state(&sink, |it| *it == ready());
        thread::sleep(Duration::from_millis(100));
        server.send(Signal::ActionInvoked(1, "default"));
        assert_eq!(clicks.recv_timeout(PATIENCE).unwrap().object, thread("a"));
        sink.withdraw("local", &thread("a"));
        assert_eq!(server.asked(), Asked::Close(1));
    }
}
