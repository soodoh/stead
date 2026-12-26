//! The smallest app that shows everything the [driver](super::app_driver) feeds it, so the
//! test support can be tested apart from `stead`'s TUI.

use ratatui::Frame;
use ratatui::crossterm::event::{Event, KeyCode};
use ratatui::widgets::{Block, Paragraph, Wrap};
use stead_cli::app::AppInput;
use stead_client::{Client, ClientEvent};
use stead_protocol::request::RequestBody;
use stead_protocol::thread_log::{ItemKind, Items, ThreadId};

use super::app_driver::HeadlessApp;

/// Shows one Thread's log if it has one. Enter sends a `test_increment`.
#[derive(Default)]
pub struct ProbeApp {
    thread_id: Option<ThreadId>,
    subscribed: bool,
    connection: &'static str,
    items: Items,
    typed: String,
    clicked: Option<(u16, u16)>,
    ticks: u32,
    size: (u16, u16),
}

impl ProbeApp {
    pub fn new(thread_id: Option<ThreadId>) -> Self {
        Self {
            thread_id,
            connection: "connecting",
            ..Self::default()
        }
    }
}

impl HeadlessApp for ProbeApp {
    fn handle(&mut self, input: AppInput, client: &Client) {
        match input {
            AppInput::Tick(_) => self.ticks += 1,
            AppInput::Config { .. } | AppInput::Palette(_) => {}
            AppInput::Tty(Event::Key(key)) => match key.code {
                KeyCode::Enter => {
                    client.request(RequestBody::TestIncrement);
                }
                KeyCode::Char(typed) => self.typed.push(typed),
                _ => {}
            },
            AppInput::Tty(Event::Mouse(mouse)) => {
                self.clicked = Some((mouse.column, mouse.row));
            }
            AppInput::Tty(Event::Resize(width, height)) => self.size = (width, height),
            AppInput::Tty(_) => {}
            AppInput::Environment(event) => match event.event {
                ClientEvent::Connected { .. } => {
                    self.connection = "connected";
                    if let Some(thread_id) = &self.thread_id
                        && !std::mem::replace(&mut self.subscribed, true)
                    {
                        client.subscribe_thread_log(thread_id.clone(), None);
                    }
                }
                ClientEvent::Disconnected => self.connection = "reconnecting",
                ClientEvent::ThreadLogSnapshot {
                    subscription_id, ..
                }
                | ClientEvent::ThreadLogEntry {
                    subscription_id, ..
                } => {
                    (_, self.items) = client.thread_log(subscription_id).unwrap();
                }
                _ => {}
            },
        }
    }

    fn render(&self, frame: &mut Frame<'_>) {
        let mut lines = vec![
            format!("told {}x{}", self.size.0, self.size.1),
            format!("typed {:?}", self.typed),
            format!("clicked {:?}", self.clicked),
            format!("ticks {}", self.ticks),
        ];
        lines.extend(self.items.as_slice().iter().map(|item| match &item.kind {
            ItemKind::UserMessage { text, .. } => format!("user: {text}"),
            ItemKind::AssistantMessage { text } => format!("agent: {text}"),
            other => format!("{other:?}"),
        }));
        let screen = Paragraph::new(lines.join("\n"))
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(self.connection));
        frame.render_widget(screen, frame.area());
    }
}
