//! A headless driver for a TUI app: real `stead-client` events, keys and mouse events in,
//! and `insta` snapshots of its screen out.
//!
//! The driver runs anything that is a [`HeadlessApp`]. It feeds the app every event its
//! Steady sends, from a [`FakeSteady`](super::FakeSteady) or a real one, and draws it on
//! ratatui's `TestBackend`. [`assert_app_snapshots`] then compares the screen with one
//! committed snapshot per size in [`SIZES`].

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, io};

use ratatui::backend::{Backend, TestBackend};
use ratatui::buffer::Buffer;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::crossterm::event::{Event, KeyEvent, MouseEvent};
use ratatui::layout::{Position, Size};
use ratatui::{Frame, Terminal};
use stead_cli::app::outline::Group;
use stead_cli::app::pages::route::{PageRoute, PageTab};
use stead_cli::app::{
    App, AppInput, DirEntry, Effect, Exit, FileTarget, Launch, Mark, PaletteCommand, PathEntry,
    PopupPlace,
};
use stead_cli::click_routing::ClickTarget;
use stead_cli::clipboard::Clipped;
use stead_cli::config::{ClientState, ClientStateFile, ConfigFile};
use stead_cli::connect::{Connections, EnvironmentEvent, EnvironmentName};
use stead_cli::opener::probe_local_image;
use stead_cli::{render, tui};
use stead_client::{Client, ClientEvent};
use stead_protocol::Timestamp;
use stead_protocol::layout::TabId;
use stead_protocol::request::{Outcome, ResponseBody};
use stead_protocol::terminal::{TerminalId, TerminalPalette};
use stead_vt::ClipboardTarget;

use super::{PATIENCE, Scratch, is_view_response};

/// The terminal sizes every snapshot covers: roomy, standard and narrow.
pub const SIZES: [Size; 3] = [Size::new(120, 40), Size::new(80, 24), Size::new(60, 20)];

/// The time it is in every test.
pub const NOW: &str = "2026-12-24T12:00:00.000Z";

/// The time this many milliseconds after [`NOW`].
pub fn after_now(millis: i64) -> Timestamp {
    let now: Timestamp = NOW.parse().unwrap();
    Timestamp::from_unix_millis(now.unix_millis() + millis).unwrap()
}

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

type ClipboardFn = dyn Fn() -> Result<Clipped, String>;
type FileListerFn = dyn Fn(&Path) -> Result<Vec<PathEntry>, String>;
type RootScannerFn = dyn Fn(&str, u8) -> Result<Vec<String>, String>;
type DirListerFn = dyn Fn(&str) -> Result<Vec<DirEntry>, String>;

/// `stead`'s own TUI, with a `config.toml` and client state of its own, which remembers why it is
/// done.
pub struct SteadTui {
    app: App,
    client_state: ClientStateFile,
    config: RefCell<ConfigFile>,
    /// Holds both files.
    _directory: Scratch,
    /// The web addresses it opened in the browser.
    pub opened: RefCell<Vec<String>>,
    /// The local file paths it opened in the system's viewer.
    pub opened_paths: RefCell<Vec<PathBuf>>,
    /// The activation tokens passed when raising the terminal app after clicks.
    pub raised: RefCell<Vec<Option<String>>>,
    /// What it put on the clipboard.
    pub copied: RefCell<Vec<String>>,
    /// What it put on the clipboard for programs in Terminals.
    pub copied_for_programs: RefCell<Vec<(ClipboardTarget, Vec<u8>)>>,
    /// How many times it asked for Steady to be started.
    pub steady_starts: Cell<usize>,
    /// Why the browser can't be opened, if it can't.
    pub no_browser: Option<String>,
    /// Why the system viewer can't be opened, if it can't.
    pub no_viewer: Option<String>,
    /// Stands in for the system clipboard.
    clipboard: Box<ClipboardFn>,
    /// Lists a directory for "Attach file…".
    file_lister: Box<FileListerFn>,
    /// Deterministic root scanner for welcome wizard tests.
    root_scanner: Box<RootScannerFn>,
    /// Deterministic directory lister for welcome wizard tests.
    dir_lister: Box<DirListerFn>,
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
            config: RefCell::new(ConfigFile::open(directory.root.join("config.toml"))),
            _directory: directory,
            opened: RefCell::default(),
            opened_paths: RefCell::default(),
            raised: RefCell::default(),
            copied: RefCell::default(),
            copied_for_programs: RefCell::default(),
            steady_starts: Cell::new(0),
            no_browser: None,
            no_viewer: None,
            clipboard: Box::new(|| Ok(Clipped::Empty)),
            file_lister: Box::new(tui::list_files),
            root_scanner: Box::new(|path, _| Err(format!("cannot read `{path}`"))),
            dir_lister: Box::new(|_| Ok(Vec::new())),
            exit: None,
        }
    }

    /// Opens the welcome wizard on startup for wizard tests.
    pub fn with_welcome(mut self, open: bool) -> Self {
        self.app = self.app.with_welcome(open);
        self
    }

    /// Has reading the clipboard find what `clipboard` says.
    pub fn with_clipboard(
        mut self,
        clipboard: impl Fn() -> Result<Clipped, String> + 'static,
    ) -> Self {
        self.clipboard = Box::new(clipboard);
        self
    }

    /// Overrides what "Attach file…" lists.
    pub fn with_file_lister(
        mut self,
        lister: impl Fn(&Path) -> Result<Vec<PathEntry>, String> + 'static,
    ) -> Self {
        self.file_lister = Box::new(lister);
        self
    }

    /// Overrides Project root scanning for deterministic welcome wizard tests.
    pub fn with_root_scanner(
        mut self,
        scanner: impl Fn(&str, u8) -> Result<Vec<String>, String> + 'static,
    ) -> Self {
        self.root_scanner = Box::new(scanner);
        self
    }

    /// Overrides directory listing for deterministic welcome wizard tests.
    pub fn with_dir_lister(
        mut self,
        lister: impl Fn(&str) -> Result<Vec<DirEntry>, String> + 'static,
    ) -> Self {
        self.dir_lister = Box::new(lister);
        self
    }

    /// The same, for a user whose home directory is `home`.
    pub fn with_home(mut self, home: &str) -> Self {
        self.app = self.app.with_home(Some(home.to_owned()));
        self
    }

    /// The same, on a Device in this IANA time zone.
    pub fn in_time_zone(mut self, time_zone: &str) -> Self {
        self.app = self.app.with_time_zone(time_zone.to_owned());
        self
    }

    /// Simulates running `stead` over SSH.
    pub fn over_ssh(mut self) -> Self {
        self.app = self.app.with_ssh(true);
        self
    }

    fn carry_out(&mut self, effects: Vec<Effect>, client: &Client) {
        let outside = tui::Outside {
            client,
            client_state: &self.client_state,
            config: &self.config,
            open_url: &|url| match &self.no_browser {
                Some(reason) => Err(io::Error::other(reason.clone())),
                None => {
                    self.opened.borrow_mut().push(url.to_owned());
                    Ok(())
                }
            },
            open_path: &|path| match &self.no_viewer {
                Some(reason) => Err(io::Error::other(reason.clone())),
                None => {
                    self.opened_paths.borrow_mut().push(path.to_path_buf());
                    Ok(())
                }
            },
            inspect_image: &probe_local_image,
            scan_root: &|path, depth| (self.root_scanner)(path, depth),
            list_dirs: &|path| (self.dir_lister)(path),
            raise_terminal: &|token| {
                self.raised.borrow_mut().push(token.map(str::to_owned));
                Ok(())
            },
            copy: &|text| {
                self.copied.borrow_mut().push(text.to_owned());
                Ok(())
            },
            copy_for_program: &|write| {
                let mut copied = self.copied_for_programs.borrow_mut();
                copied.push((write.target, write.text.clone()));
                Ok(())
            },
            read_clipboard: &|| (self.clipboard)(),
            list_files: &|directory| (self.file_lister)(directory),
            start_steady: &|| self.steady_starts.set(self.steady_starts.get() + 1),
        };
        self.exit = tui::carry_out(&mut self.app, effects, outside);
    }

    /// What the Device remembers now.
    pub fn remembered(&self) -> ClientState {
        self.client_state.load().unwrap()
    }

    /// Says that the Steady it asked for couldn't be started, for this reason.
    pub fn not_started(&mut self, reason: &str) {
        self.app.not_started(reason);
    }
}

impl HeadlessApp for SteadTui {
    fn handle(&mut self, input: AppInput, client: &Client) {
        assert_eq!(self.exit, None, "nothing happens to an app that is done");
        let effects = self.app.handle(input);
        self.carry_out(effects, client);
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

/// Whether `event` answers a request that the tests don't drive: View activity, or the New thread
/// picker's `directory_suggest`, which a fake Steady with no responder for it refuses.
pub fn is_background_response(event: &ClientEvent) -> bool {
    let is_suggestion = match event {
        ClientEvent::Response { outcome, .. } => match outcome {
            Outcome::Result(ResponseBody::DirectorySuggestions { .. }) => true,
            Outcome::Error(error) => error.message.contains("DirectorySuggest"),
            Outcome::Result(_) => false,
        },
        _ => false,
    };
    is_suggestion || is_view_response(event)
}

/// Drives `app` over one connection. It starts at the first of [`SIZES`].
pub struct AppDriver<A> {
    app: A,
    connection: AppConnection,
    size: Size,
    /// How many milliseconds after [`NOW`] the next tick is.
    next_tick: i64,
}

impl<A: HeadlessApp> AppDriver<A> {
    pub fn new(app: A, connection: impl Into<AppConnection>) -> Self {
        let mut driver = Self {
            app,
            connection: connection.into(),
            size: SIZES[0],
            next_tick: 0,
        };
        driver.resize(SIZES[0]);
        driver
    }

    pub fn app(&self) -> &A {
        &self.app
    }

    pub fn app_mut(&mut self) -> &mut A {
        &mut self.app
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

    /// The outer terminal gains the focus, or loses it.
    pub fn focus(&mut self, gained: bool) {
        self.handle(AppInput::Tty(if gained {
            Event::FocusGained
        } else {
            Event::FocusLost
        }));
    }

    pub fn mouse(&mut self, mouse: MouseEvent) {
        self.handle(AppInput::Tty(Event::Mouse(mouse)));
    }

    pub fn resize(&mut self, size: Size) {
        self.size = size;
        self.handle(AppInput::Tty(Event::Resize(size.width, size.height)));
    }

    /// Lets a tenth of a second pass. The first time it is [`NOW`].
    pub fn tick(&mut self) {
        self.tick_at(self.next_tick);
    }

    /// Lets time pass until this many milliseconds after [`NOW`].
    pub fn tick_at(&mut self, millis: i64) {
        self.handle(AppInput::Tick(after_now(millis)));
        self.next_tick = millis + 100;
    }

    /// Feeds the app a client state event its Steady didn't send, for states that are
    /// awkward to bring about.
    pub fn client_event(&mut self, event: ClientEvent) {
        self.environment_event(EnvironmentName::Local, event);
    }

    /// Feeds the app a client state event attributed to `environment`.
    pub fn environment_event(&mut self, environment: EnvironmentName, event: ClientEvent) {
        self.handle(AppInput::Environment(EnvironmentEvent {
            environment,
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

    /// Feeds the app the events its Steady sends, up to and including the first response that
    /// isn't a [background one](is_background_response).
    pub fn wait_for_response(&mut self) {
        self.wait_for(|event| {
            matches!(event, ClientEvent::Response { .. }) && !is_background_response(event)
        });
    }

    fn draw(&self) -> Terminal<TestBackend> {
        let backend = TestBackend::new(self.size.width, self.size.height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| self.app.render(frame)).unwrap();
        terminal
    }

    /// The screen at the current size, one quoted line per row. What is a link shows as its text:
    /// [`links`](Self::links) has where it leads.
    pub fn screen(&self) -> String {
        without_links(&self.draw().backend().to_string())
    }

    /// The hyperlinks on the screen, from the top: the text of each on one line, and its address.
    pub fn links(&self) -> Vec<(String, String)> {
        let buffer = self.buffer();
        let mut links: Vec<(String, String)> = Vec::new();
        let mut before = None;
        for (at, cell) in buffer.content().iter().enumerate() {
            let Some(sequence) = cell.symbol().strip_prefix("\x1b]8;") else {
                continue;
            };
            let (parameters, rest) = sequence.split_once(';').unwrap();
            assert!(parameters.starts_with("id="), "{parameters:?}");
            let (url, rest) = rest.split_once("\x1b\\").unwrap();
            let text = rest.strip_suffix("\x1b]8;;\x1b\\").unwrap();
            let is_first = at % usize::from(self.size.width) == 0;
            match links.last_mut() {
                Some((shown, to)) if before == Some(at - 1) && !is_first && to == url => {
                    shown.push_str(text);
                }
                _ => links.push((text.to_owned(), url.to_owned())),
            }
            before = Some(at);
        }
        links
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

/// `text` without its OSC 8 sequences.
pub fn without_links(text: &str) -> String {
    let mut parts = text.split("\x1b]8;");
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |text, part| {
        text + part.split_once("\x1b\\").unwrap().1
    })
}

impl AppDriver<SteadTui> {
    /// Sets what a page's tab lists.
    pub fn list(&mut self, tab: PageTab, groups: Vec<Group>) {
        self.app.app.list(tab, groups);
    }

    /// Follows a link into a page.
    pub fn open_page(&mut self, route: PageRoute) {
        let effects = self.app.app.open_page(route);
        self.app.carry_out(effects, self.connection.client());
    }

    /// Shows a Terminal over the whole screen, as sign-in does.
    pub fn open_full_screen_terminal(&mut self, terminal: &TerminalId, title: &str) {
        let app = &mut self.app.app;
        let effects = app.open_full_screen_terminal(terminal.clone(), title.to_owned());
        self.app.carry_out(effects, self.connection.client());
    }

    /// Opens a one-shot Tab, as the file picker does.
    pub fn open_one_shot_tab(&mut self, launch: Launch) {
        let effects = self.app.app.open_one_shot_tab(launch);
        self.app.carry_out(effects, self.connection.client());
    }

    /// Registers an entry in the Command Palette.
    pub fn register_palette_command(&mut self, command: PaletteCommand) {
        self.app.app.register_palette_command(command);
    }

    /// Registers #132's picker hook invoked when New thread runs in All Projects.
    pub fn set_new_thread_picker(&mut self, picker: fn(&mut App) -> Vec<Effect>) {
        self.app.app.set_new_thread_picker(picker);
    }

    /// Opens a popup, as a page does.
    pub fn open_terminal_popup(&mut self, launch: Launch, place: PopupPlace) {
        let effects = self.app.app.open_terminal_popup(launch, place);
        self.app.carry_out(effects, self.connection.client());
    }

    /// The web addresses that were opened in the browser.
    pub fn opened(&self) -> Vec<String> {
        self.app.opened.borrow().clone()
    }

    /// The local file paths that were opened in the system's viewer.
    pub fn opened_paths(&self) -> Vec<PathBuf> {
        self.app.opened_paths.borrow().clone()
    }

    /// Calls the reusable file opener helper directly, as a composer chip will.
    pub fn open_file(&mut self, target: FileTarget) {
        let effect = self.app.app.open_file(target);
        self.app.carry_out(vec![effect], self.connection.client());
    }

    /// The activation tokens passed when raising the terminal app.
    pub fn raised(&self) -> Vec<Option<String>> {
        self.app.raised.borrow().clone()
    }

    /// Whether the outer terminal has sent any focus report.
    pub fn seen_focus_report(&self) -> bool {
        self.app.app.seen_focus_report()
    }

    /// Routes an explicit click target (such as a remote summary click).
    pub fn handle_click_target(&mut self, target: ClickTarget, activation_token: Option<String>) {
        let effects = self.app.app.handle_click_target(target, activation_token);
        self.app.carry_out(effects, self.connection.client());
    }

    /// What was put on the clipboard.
    pub fn copied(&self) -> Vec<String> {
        self.app.copied.borrow().clone()
    }

    /// What was put on the clipboard for programs in Terminals.
    pub fn copied_for_programs(&self) -> Vec<(ClipboardTarget, Vec<u8>)> {
        self.app.copied_for_programs.borrow().clone()
    }

    /// The outer terminal tells its colours.
    pub fn palette(&mut self, palette: TerminalPalette) {
        self.handle(AppInput::Palette(palette));
    }

    /// Where the cursor shows, if it does, and its shape.
    pub fn cursor(&self) -> Option<(Position, SetCursorStyle)> {
        let mut terminal = self.draw();
        let style = render::cursor_style(&self.app.app.view(), self.size);
        let backend = terminal.backend_mut();
        let at = backend.get_cursor_position().unwrap();
        backend.cursor_visible().then_some((at, style))
    }

    /// What a Tab of the open Thread is marked with: this one, or the conversation.
    pub fn tab_mark(&self, tab: Option<&TabId>) -> Option<Mark> {
        self.app.app.tab_mark(tab)
    }

    /// Has the browser fail to open from here on, for this reason.
    pub fn lose_the_browser(&mut self, reason: &str) {
        self.app.no_browser = Some(reason.to_owned());
    }

    /// Has the system viewer fail to open from here on, for this reason.
    pub fn lose_the_viewer(&mut self, reason: &str) {
        self.app.no_viewer = Some(reason.to_owned());
    }

    /// Saves `text` as the `config.toml`, and has the app take it over.
    pub fn save_config(&mut self, text: &str) {
        let mut config = self.app.config.borrow_mut();
        fs::write(config.path(), text).unwrap();
        assert!(config.reload());
        let input = tui::config_input(&config);
        drop(config);
        self.handle(input);
    }

    /// Something else writes the `config.toml`, which the app hasn't noticed yet.
    pub fn write_config_unnoticed(&mut self, text: &str) {
        fs::write(self.app.config.borrow().path(), text).unwrap();
    }

    /// What is in the `config.toml`.
    pub fn saved_config(&self) -> String {
        fs::read_to_string(self.app.config.borrow().path()).unwrap()
    }

    /// How long after the last tick the next one is due.
    pub fn tick_after(&self) -> Duration {
        self.app.app.tick_after()
    }

    /// Draws what shows with `draw` if it may have changed since the last time.
    pub fn draw_changes(&mut self, draw: impl FnOnce(&SteadTui)) {
        if self.app.app.needs_draw() {
            draw(&self.app);
            self.app.app.drawn();
        }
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
