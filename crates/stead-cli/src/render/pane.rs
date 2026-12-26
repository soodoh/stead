//! A Pane: its border, which says what state its Terminal is in, and the Terminal's View.

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};
use stead_protocol::terminal::{TerminalEndReason, TerminalId, TerminalSize};

use super::terminal::TerminalView;
use super::{border, horizontal, spread};
use crate::app::{Focus, PaneState, ViewState};
use crate::keymap::{Action, Context};
use crate::text::one_line;

/// The border over a Pane in `area`, and where its Terminal goes.
fn areas(area: Rect) -> (Rect, Rect) {
    let [border, inner] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    (border, inner)
}

/// The size of a View in a Pane in `area`, if there is room for one.
pub(super) fn view_size(area: Rect) -> Option<TerminalSize> {
    let (_, inner) = areas(area);
    TerminalSize::new(inner.width, inner.height)
}

/// Draws the Pane of this Terminal in `area`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, id: &TerminalId, area: Rect) {
    let (edge, inner) = areas(area);
    let has_focus = view.focus == Focus::Terminal;
    let state = view.pane_state(id);
    frame.render_widget(horizontal(edge, has_focus), edge);
    let label = match state {
        PaneState::Ended { .. } => " ended ",
        PaneState::NotAttachable(_) => " not attachable ",
        PaneState::Running(mirror) if Some(mirror.size()) != view_size(area) => {
            " sized by another View "
        }
        PaneState::Running(_) | PaneState::Attaching => "",
    };
    let label = Line::from(label).style(border(has_focus));
    let place = edge.inner(Margin::new(2, 0));
    let width = place.width.min(label.width() as u16);
    frame.render_widget(label, Rect { width, ..place });

    match state {
        PaneState::Attaching => say(frame, "Attaching…", inner),
        PaneState::Running(mirror) => {
            frame.render_widget(TerminalView::new(mirror), inner);
            if let Some((at, _)) = cursor(view, id, area) {
                frame.set_cursor_position(at);
            }
        }
        PaneState::Ended { reason, mirror } => {
            let [screen, end] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inner);
            if let Some(mirror) = mirror {
                frame.render_widget(TerminalView::new(mirror), screen);
            }
            let keys = [
                (Action::RestartTerminal, "restart"),
                (Action::CloseTerminal, "close"),
            ]
            .into_iter()
            .filter_map(|(action, name)| {
                let keymap = &view.loaded.keymap;
                let keys = keymap.keys_for(Context::EndedTerminal, action);
                (!keys.is_empty()).then(|| format!("{} {name}", keys.join("/")))
            });
            let keys = keys.collect::<Vec<_>>().join(" · ");
            let line = spread(vec![ending(reason).bold()], vec![keys.dim()], end.width);
            frame.render_widget(line, end);
        }
        PaneState::NotAttachable(why) => {
            let text = match why {
                Some(why) => format!("This Terminal can't be shown: {}", one_line(why)),
                None => "This Terminal keeps running, but it can't be shown: Steady can't speak \
                         to its holder, which is from another version."
                    .to_owned(),
            };
            say(frame, &text, inner);
        }
    }
}

/// Where the cursor of the Terminal in the Pane in `area` shows, and its shape. Only a Pane that
/// has the focus shows one.
pub(super) fn cursor(
    view: &ViewState<'_>,
    id: &TerminalId,
    area: Rect,
) -> Option<(Position, SetCursorStyle)> {
    // Under a popup, the cursor is the popup's.
    if view.focus != Focus::Terminal || view.popup.is_some() {
        return None;
    }
    match view.pane_state(id) {
        PaneState::Running(mirror) => TerminalView::new(mirror).cursor(areas(area).1),
        _ => None,
    }
}

fn say(frame: &mut Frame<'_>, text: &str, area: Rect) {
    let text = Paragraph::new(text.dim()).wrap(Wrap { trim: true });
    frame.render_widget(text, area.inner(Margin::new(1, 0)));
}

/// How a program ended.
fn ending(reason: Option<&TerminalEndReason>) -> String {
    match reason {
        Some(TerminalEndReason::Exited { code }) => format!("Exit status {code}"),
        Some(TerminalEndReason::Signaled { signal }) => format!("Ended by signal {signal}"),
        Some(TerminalEndReason::SpawnFailed { message }) => {
            format!("Couldn't restart: {}", one_line(message))
        }
        Some(TerminalEndReason::HolderLost) => "Ended with its holder".to_owned(),
        Some(TerminalEndReason::IdleTimeout) => "Ended after 10 minutes unseen".to_owned(),
        Some(TerminalEndReason::Closed) => "Closed".to_owned(),
        _ => "Ended".to_owned(),
    }
}
