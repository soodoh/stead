//! A headless driver for a TUI app: real `stead-client` events, keys and mouse events in,
//! and `insta` snapshots of its screen out.
//!
//! The driver runs anything that is a [`HeadlessApp`]. It feeds the app every event its
//! Steady sends, from a [`FakeSteady`](super::FakeSteady) or a real one, and draws it on
//! ratatui's `TestBackend`. [`assert_app_snapshots`] then compares the screen with one
//! committed snapshot per size in [`SIZES`].

use std::fs;
use std::time::Instant;

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{Event, KeyEvent, MouseEvent};
use ratatui::layout::Size;
use ratatui::{Frame, Terminal};
use stead_cli::app::{App, AppInput, Exit};
use stead_cli::config::{ClientState, ClientStateFile, ConfigFile};
use stead_cli::connect::{Connections, EnvironmentEvent, EnvironmentName};
use stead_cli::{render, tui};
use stead_client::{Client, ClientEvent};

use super::{PATIENCE, Scratch};

/// The terminal sizes every snapshot covers: roomy, standard and narrow.
pub const SIZES: [Size; 3] = [Size::new(120, 40), Size::new(80, 24), Size::new(60, 20)];

/// The time it is in every test.
pub const NOW: &str = "2026-12-24T12:00:00.000Z";

/// What the driver needs from an app.
///
/// An app that returns effects rather than sending requests itself implements it with a
/// `handle` that carries those effects out on `client`.
pub trait HeadlessApp {
    /// Handles one input, sending any requests it leads to through `client`.
    fn handle(&mut self, input: AppInput, client: &Client);
    /// Draws the whole screen.
    fn render(&self, frame: &mut Frame<'_>);
}

/// `stead`'s own TUI, with a `config.toml` and client state of its own, which remembers why it is
/// done.
pub struct SteadTui {
    app: App,
    client_state: ClientStateFile,
    config: ConfigFile,
    /// Holds both files.
    _directory: Scratch,
    pub exit: Option<Exit>,
}

impl SteadTui {
    /// The TUI as `stead` starts it in `cwd`, on a Device that remembers nothing.
    pub fn new(cwd: &str) -> Self {
        Self::on_device(cwd, ClientState::default())
    }

    /// The TUI as `stead` starts it in `cwd`, on a Device that remembers `state`.
    pub fn on_device(cwd: &str, state: ClientState) -> Self {
        let directory = Scratch::new("tui");
        let client_state = ClientStateFile::new(directory.root.join("client-state.json"));
        client_state.update(|on_disk| *on_disk = state).unwrap();
        Self {
            app: App::new(cwd.to_owned(), client_state.load().unwrap()),
            client_state,
            config: ConfigFile::open(directory.root.join("config.toml")),
            _directory: directory,
            exit: None,
        }
    }

    /// What the Device remembers now.
    pub fn remembered(&self) -> ClientState {
        self.client_state.load().unwrap()
    }
}

impl HeadlessApp for SteadTui {
    fn handle(&mut self, input: AppInput, client: &Client) {
        assert_eq!(self.exit, None, "nothing happens to an app that is done");
        self.exit = tui::feed(&mut self.app, input, client, &self.client_state);
    }

    fn render(&self, frame: &mut Frame<'_>) {
        render::draw(frame, &self.app.view());
    }
}

/// The driven app's connection.
pub enum AppConnection {
    /// A bare client, such as [`FakeSteady::client`](super::FakeSteady::client).
    Client(Client),
    /// `stead`'s own connections, which restart a local Steady that dies.
    Connections(Connections),
}

impl From<Client> for AppConnection {
    fn from(client: Client) -> Self {
        Self::Client(client)
    }
}

impl From<Connections> for AppConnection {
    fn from(connections: Connections) -> Self {
        Self::Connections(connections)
    }
}

impl AppConnection {
    fn client(&self) -> &Client {
        match self {
            Self::Client(client) => client,
            Self::Connections(connections) => connections.local().expect("the local Environment"),
        }
    }
}

/// Drives `app` over one connection. It starts at the first of [`SIZES`].
pub struct AppDriver<A> {
    app: A,
    connection: AppConnection,
    size: Size,
}

impl<A: HeadlessApp> AppDriver<A> {
    pub fn new(app: A, connection: impl Into<AppConnection>) -> Self {
        let mut driver = Self {
            app,
            connection: connection.into(),
            size: SIZES[0],
        };
        driver.resize(SIZES[0]);
        driver
    }

    pub fn app(&self) -> &A {
        &self.app
    }

    fn handle(&mut self, input: AppInput) {
        self.app.handle(input, self.connection.client());
    }

    pub fn key(&mut self, key: impl Into<KeyEvent>) {
        self.handle(AppInput::Tty(Event::Key(key.into())));
    }

    pub fn paste(&mut self, text: &str) {
        self.handle(AppInput::Tty(Event::Paste(text.to_owned())));
    }

    pub fn mouse(&mut self, mouse: MouseEvent) {
        self.handle(AppInput::Tty(Event::Mouse(mouse)));
    }

    pub fn resize(&mut self, size: Size) {
        self.size = size;
        self.handle(AppInput::Tty(Event::Resize(size.width, size.height)));
    }

    /// Lets time pass. It is always [`NOW`].
    pub fn tick(&mut self) {
        self.handle(AppInput::Tick(NOW.parse().unwrap()));
    }

    /// Feeds the app a client state event its Steady didn't send, for states that are
    /// awkward to bring about.
    pub fn client_event(&mut self, event: ClientEvent) {
        self.handle(AppInput::Environment(EnvironmentEvent {
            environment: EnvironmentName::Local,
            event,
        }));
    }

    /// Feeds the app the events its Steady sends, up to and including the first that
    /// matches.
    pub fn wait_for(&mut self, matches: impl Fn(&ClientEvent) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        let mut seen = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(event) = self.connection.client().events().recv_timeout(left) else {
                panic!(
                    "the client state event never came; got {seen:#?}\n{}",
                    self.screen()
                );
            };
            let found = matches(&event);
            seen.push(event.clone());
            self.client_event(event);
            if found {
                return;
            }
        }
    }

    fn draw(&self) -> Terminal<TestBackend> {
        let backend = TestBackend::new(self.size.width, self.size.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| self.app.render(frame)).unwrap();
        terminal
    }

    /// The screen at the current size, one quoted line per row.
    pub fn screen(&self) -> String {
        self.draw().backend().to_string()
    }

    /// The screen at the current size, with its styles.
    pub fn buffer(&self) -> Buffer {
        self.draw().backend().buffer().clone()
    }

    /// The screen at each of [`SIZES`], named `<width>x<height>`. The app sees each resize,
    /// and is left at the size it had.
    pub fn screens(&mut self) -> Vec<(String, String)> {
        let original = self.size;
        let screens = SIZES
            .map(|size| {
                self.resize(size);
                (format!("{}x{}", size.width, size.height), self.screen())
            })
            .into();
        self.resize(original);
        screens
    }
}

impl AppDriver<SteadTui> {
    /// Saves `text` as the `config.toml`, and has the app take it over.
    pub fn save_config(&mut self, text: &str) {
        let config = &mut self.app.config;
        fs::write(config.path(), text).unwrap();
        assert!(config.reload());
        let input = tui::config_input(config);
        self.handle(input);
    }
}

/// Asserts the driven app's screen at each of [`SIZES`] against the snapshots
/// `snapshots/<test file>__<name>@<width>x<height>.snap` beside the calling test.
///
/// `mise run check` sets `INSTA_UPDATE=no`, so a missing or different snapshot fails and
/// writes nothing. To accept a deliberate change, run the test with `INSTA_UPDATE=always`
/// and review the `.snap` diff.
macro_rules! assert_app_snapshots {
    ($driver:expr, $name:expr) => {
        for (size, screen) in $driver.screens() {
            insta::with_settings!({ snapshot_suffix => size, omit_expression => true }, {
                insta::assert_snapshot!($name, screen);
            });
        }
    };
}
pub(crate) use assert_app_snapshots;
