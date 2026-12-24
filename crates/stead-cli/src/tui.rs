//! Runs the [`App`] in a terminal: feeds it what happens, carries out its effects, and
//! draws it.

use std::io;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::execute;
use stead_client::{Client, ClientEvent};
use stead_protocol::{Timestamp, Ulid};

use crate::app::{App, AppInput, Effect, Exit, TAIL, Topic};
use crate::config::{ClientFiles, ClientStateFile, ConfigError, ConfigFile};
use crate::connect::{Connections, EnvironmentEvent, EnvironmentName};
use crate::opener::Opener;
use crate::render;
use crate::terminal_io::TerminalIo;

/// How long to wait for terminal input before looking for client state events. The two come
/// from different places, and nothing waits for both at once.
const POLL: Duration = Duration::from_millis(16);

/// The time between ticks.
const TICK: Duration = Duration::from_millis(100);

/// How many client state events are taken in before the screen is drawn again.
const BATCH: usize = 1000;

/// What the app's effects act on.
#[derive(Clone, Copy)]
pub struct Outside<'a> {
    /// The connection to Steady.
    pub client: &'a Client,
    /// What this Device remembers.
    pub client_state: &'a ClientStateFile,
    /// Opens a web address in the user's browser.
    pub open_url: &'a dyn Fn(&str) -> io::Result<()>,
    /// Puts text on the user's clipboard.
    pub copy: &'a dyn Fn(&str) -> io::Result<()>,
}

/// Feeds `app` one input, and carries out what it asks. Returns why the app is done, once it is.
pub fn feed(app: &mut App, input: AppInput, outside: Outside<'_>) -> Option<Exit> {
    let effects = app.handle(input);
    carry_out(app, effects, outside)
}

/// Carries out what `app` asks. Returns why the app is done, once it is.
pub fn carry_out(app: &mut App, effects: Vec<Effect>, outside: Outside<'_>) -> Option<Exit> {
    let Outside {
        client,
        client_state,
        open_url,
        copy,
    } = outside;
    for effect in effects {
        match effect {
            Effect::Request(body) => {
                let id = client.request(body.clone());
                app.requested(id, body);
            }
            Effect::Subscribe(topic) => {
                let id = match &topic {
                    Topic::EnvironmentIndex => client.subscribe_environment_index(),
                    Topic::ThreadLog(thread_id) => {
                        client.subscribe_thread_log_tail(thread_id.clone(), TAIL)
                    }
                };
                app.subscribed(&topic, id);
            }
            Effect::Unsubscribe(id) => client.unsubscribe(id),
            Effect::LoadOlder(id) => client.load_older(id, TAIL),
            Effect::Remember(memory) => {
                if let Err(error) = client_state.update(|state| memory.apply(state)) {
                    app.not_remembered(&error.to_string());
                }
            }
            Effect::Copy(text) => {
                if let Err(error) = copy(&text) {
                    app.not_copied(&error.to_string());
                }
            }
            Effect::OpenUrl(url) => {
                if let Err(error) = open_url(&url) {
                    app.not_opened(&error.to_string());
                }
            }
            Effect::Exit(exit) => return Some(exit),
        }
    }
    None
}

/// The input that tells the app what `config` says now.
pub fn config_input(config: &ConfigFile) -> AppInput {
    AppInput::Config {
        loaded: Box::new(config.current().clone()),
        error: config.error().map(ConfigError::summary),
    }
}

fn tick() -> AppInput {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = i64::try_from(since_epoch.as_millis())
        .ok()
        .and_then(Timestamp::from_unix_millis);
    AppInput::Tick(now.expect("the clock is in a year that has four digits"))
}

/// Runs the TUI on `connections`, whose local Environment has just been welcomed as
/// `environment_id`, for a `stead` started in `cwd`. The terminal is put back before it returns.
pub(crate) fn run(
    connections: &Connections,
    environment_id: Ulid,
    cwd: String,
) -> io::Result<Exit> {
    let client = connections
        .local()
        .ok_or_else(|| io::Error::other("there is no local Environment"))?;
    let files = ClientFiles::from_env()?;
    let mut config = ConfigFile::open(files.config);
    let client_state = ClientStateFile::new(files.client_state);
    // What can't be read is as good as forgotten. If it can't be written either, the app says so.
    let mut app = App::new(cwd, client_state.load().unwrap_or_default());

    let opener = Opener::default();
    let outside = Outside {
        client,
        client_state: &client_state,
        open_url: &|url| opener.open(url),
        // With OSC 52, which reaches the clipboard of the terminal's machine, also over SSH.
        copy: &|text| execute!(io::stdout(), CopyToClipboard::to_clipboard_from(text)),
    };

    let _terminal_io = TerminalIo::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let size = terminal.size()?;
    let connected = AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Connected { environment_id },
    });
    for input in [
        tick(),
        config_input(&config),
        AppInput::Tty(Event::Resize(size.width, size.height)),
        connected,
    ] {
        if let Some(exit) = feed(&mut app, input, outside) {
            return Ok(exit);
        }
    }

    let events = connections.events();
    let mut next_tick = Instant::now() + TICK;
    let mut wait = Duration::ZERO;
    loop {
        terminal.draw(|frame| render::draw(frame, &app.view()))?;

        let mut changed = false;
        while !changed {
            while event::poll(wait)? {
                changed = true;
                wait = Duration::ZERO;
                if let Some(exit) = feed(&mut app, AppInput::Tty(event::read()?), outside) {
                    return Ok(exit);
                }
            }
            wait = POLL;
            for taken in 1..=BATCH {
                let event = match events.try_recv() {
                    Ok(event) => event,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        return Err(io::Error::other("the connection to Steady has ended"));
                    }
                };
                changed = true;
                if let Some(exit) = feed(&mut app, AppInput::Environment(event), outside) {
                    return Ok(exit);
                }
                if taken == BATCH {
                    // More may be waiting.
                    wait = Duration::ZERO;
                }
            }
            if Instant::now() >= next_tick {
                next_tick = Instant::now() + TICK;
                changed = true;
                feed(&mut app, tick(), outside);
                if config.poll(Instant::now()) {
                    feed(&mut app, config_input(&config), outside);
                }
                if let Some(failure) = opener.failure() {
                    app.not_opened(&failure);
                }
            }
        }
    }
}
