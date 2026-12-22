//! Runs the [`App`] in a terminal: feeds it what happens, carries out its effects, and
//! draws it.

use std::io;
use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{self, Event};
use stead_client::{Client, ClientEvent};
use stead_protocol::Ulid;

use crate::app::{App, AppInput, Effect, Exit};
use crate::connect::{Connections, EnvironmentEvent, EnvironmentName};
use crate::render;
use crate::terminal_io::TerminalIo;

/// How long to wait for terminal input before looking for client state events. The two come
/// from different places, and nothing waits for both at once.
const POLL: Duration = Duration::from_millis(16);

/// The time between ticks.
const TICK: Duration = Duration::from_millis(100);

/// How many client state events are taken in before the screen is drawn again.
const BATCH: usize = 1000;

/// Feeds `app` one input, and carries out what it asks on `client`. Returns why the app is
/// done, once it is.
pub fn feed(app: &mut App, input: AppInput, client: &Client) -> Option<Exit> {
    for effect in app.handle(input) {
        match effect {
            Effect::Request(body) => {
                let id = client.request(body.clone());
                app.requested(id, body);
            }
            Effect::Subscribe(thread_id) => {
                client.subscribe_thread_log(thread_id, None);
            }
            Effect::Exit(exit) => return Some(exit),
        }
    }
    None
}

/// Runs the TUI on `connections`, whose local Environment has just been welcomed as
/// `environment_id`, for the Thread of `cwd`. The terminal is put back before it returns.
pub(crate) fn run(
    connections: &Connections,
    environment_id: Ulid,
    cwd: String,
) -> io::Result<Exit> {
    let client = connections
        .local()
        .ok_or_else(|| io::Error::other("there is no local Environment"))?;
    let _terminal_io = TerminalIo::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut app = App::new(cwd);

    let size = terminal.size()?;
    let connected = AppInput::Environment(EnvironmentEvent {
        environment: EnvironmentName::Local,
        event: ClientEvent::Connected { environment_id },
    });
    for input in [
        AppInput::Tty(Event::Resize(size.width, size.height)),
        connected,
    ] {
        if let Some(exit) = feed(&mut app, input, client) {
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
                if let Some(exit) = feed(&mut app, AppInput::Tty(event::read()?), client) {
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
                if let Some(exit) = feed(&mut app, AppInput::Environment(event), client) {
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
                feed(&mut app, AppInput::Tick, client);
            }
        }
    }
}
