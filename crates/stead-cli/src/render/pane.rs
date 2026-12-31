//! A Pane: its borders, of which the top one says what state its Terminal is in, and the Terminal's View.

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Wrap};
use stead_protocol::terminal::{TerminalEndReason, TerminalId, TerminalSize};

use super::terminal::TerminalView;
use super::{border, copy_mode, draw_vertical, horizontal, spread};
use crate::app::{CopySource, PaneState, ViewState};
use crate::geometry::PlacedPane;
use crate::keymap::{Action, Context};
use crate::text::{counted, one_line};

/// The size of a View in a Pane, if there is room for one.
pub(super) fn view_size(placed: &PlacedPane) -> Option<TerminalSize> {
    TerminalSize::new(placed.inner.width, placed.inner.height)
}

/// Where the screen of a Terminal goes inside its borders, over the line that says how it ended if
/// it has.
pub(super) fn screen_area(view: &ViewState<'_>, id: &TerminalId, inner: Rect) -> Rect {
    match view.pane_state(id) {
        PaneState::Ended { .. } => with_end(inner).0,
        _ => inner,
    }
}

/// The areas of the screen of a Terminal that has ended and of the line that says how.
fn with_end(inner: Rect) -> (Rect, Rect) {
    let [screen, end] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(inner);
    (screen, end)
}

/// That what shows of a Terminal is scrolled back, and how far, if it is.
pub(super) fn scrolled_back(state: PaneState<'_>) -> Option<String> {
    let mirror = match state {
        PaneState::Running(mirror) => mirror,
        PaneState::Ended { mirror, .. } => mirror?,
        PaneState::Attaching | PaneState::NotAttachable(_) => return None,
    };
    let lines = mirror.scrolled() as usize;
    (lines > 0).then(|| format!("scrolled up {}", counted(lines, "line")))
}

/// Draws the Pane of this Terminal.
pub(super) fn draw(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    id: &TerminalId,
    placed: &PlacedPane,
) {
    let (edge, inner) = (placed.top, placed.inner);
    let has_focus = view.has_focus(&placed.pane);
    let state = view.pane_state(id);
    frame.render_widget(horizontal(edge, has_focus), edge);
    draw_vertical(frame, placed.left, has_focus);
    let copying = view.copying_on(&CopySource::Terminal(id.clone()));
    let label = match state {
        _ if let Some(copying) = copying => {
            // Two columns of the edge show at each end, and a space around it.
            let status = copy_mode::status(copying, edge.width.saturating_sub(6).into(), 0);
            Line::from([vec![" ".into()], status, vec![" ".into()]].concat())
        }
        state if let Some(scrolled) = scrolled_back(state) => format!(" {scrolled} ").into(),
        PaneState::Ended { .. } => " ended ".into(),
        PaneState::NotAttachable(_) => " not attachable ".into(),
        PaneState::Running(mirror) if Some(mirror.size()) != view_size(placed) => {
            " sized by another View ".into()
        }
        PaneState::Running(_) | PaneState::Attaching => Line::default(),
    };
    let label = label.style(border(has_focus));
    let place = edge.inner(Margin::new(2, 0));
    let width = place.width.min(label.width() as u16);
    frame.render_widget(label, Rect { width, ..place });
    let has_cursor = has_focus && view.terminal_popup.is_none();
    draw_inside(frame, view, id, inner, has_cursor);
}

/// Draws what is inside the borders around a Terminal: its screen, copy mode or quick select, and
/// how its program ended.
pub(super) fn draw_inside(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    id: &TerminalId,
    inner: Rect,
    has_focus: bool,
) {
    let state = view.pane_state(id);
    if let Some(copying) = view.copying_on(&CopySource::Terminal(id.clone())) {
        let screen = screen_area(view, id, inner);
        copy_mode::draw(frame, copying, screen, view.popup.is_none());
        // Its keys do something else now.
        if let PaneState::Ended { reason, .. } = state {
            frame.render_widget(ending(reason).bold(), with_end(inner).1);
        }
        return;
    }
    match state {
        PaneState::Ended { reason, .. } => {
            let (screen, end) = with_end(inner);
            draw_screen(frame, state, screen);
            // Steady can't restart an ephemeral Terminal, which a popup's is.
            let is_of_popup = view.terminal_popup.and_then(|popup| popup.terminal()) == Some(id);
            let restart = (!is_of_popup).then_some((Action::RestartTerminal, "restart"));
            let offered = restart.into_iter();
            let offered = offered.chain([(Action::CloseTerminal, "close")]);
            let keys = offered.filter_map(|(action, name)| {
                let keymap = &view.loaded.keymap;
                let keys = keymap.keys_for(Context::EndedTerminal, action);
                (!keys.is_empty()).then(|| format!("{} {name}", keys.join("/")))
            });
            let keys = keys.collect::<Vec<_>>().join(" · ");
            let line = spread(vec![ending(reason).bold()], vec![keys.dim()], end.width);
            frame.render_widget(line, end);
        }
        _ => {
            draw_screen(frame, state, inner);
            if let Some((at, _)) = cursor_inside(view, id, inner, has_focus) {
                frame.set_cursor_position(at);
            }
        }
    }
}

/// Draws the screen of a Terminal, if it has one to show, or else says why not.
pub(super) fn draw_screen(frame: &mut Frame<'_>, state: PaneState<'_>, area: Rect) {
    match state {
        PaneState::Attaching => say(frame, "Attaching…", area),
        PaneState::Running(mirror)
        | PaneState::Ended {
            mirror: Some(mirror),
            ..
        } => frame.render_widget(TerminalView::new(mirror), area),
        PaneState::Ended { mirror: None, .. } => {}
        PaneState::NotAttachable(why) => {
            let text = match why {
                Some(why) => format!("This Terminal can't be shown: {}", one_line(why)),
                None => "This Terminal keeps running, but it can't be shown: Steady can't speak \
                         to its holder, which is from another version."
                    .to_owned(),
            };
            say(frame, &text, area);
        }
    }
}

/// Where the cursor of the Terminal in a Pane shows, and its shape. Only a Pane that
/// has the focus shows one.
pub(super) fn cursor(
    view: &ViewState<'_>,
    id: &TerminalId,
    placed: &PlacedPane,
) -> Option<(Position, SetCursorStyle)> {
    // Under a popup, the cursor is the popup's.
    let has_focus = view.has_focus(&placed.pane) && view.terminal_popup.is_none();
    cursor_inside(view, id, placed.inner, has_focus)
}

/// The same for a Terminal inside these borders.
pub(super) fn cursor_inside(
    view: &ViewState<'_>,
    id: &TerminalId,
    inner: Rect,
    has_focus: bool,
) -> Option<(Position, SetCursorStyle)> {
    if !has_focus || view.popup.is_some() {
        return None;
    }
    match view.pane_state(id) {
        PaneState::Running(mirror) => TerminalView::new(mirror).cursor(inner),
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
        Some(TerminalEndReason::StoppedByUser) => "Stopped by user".to_owned(),
        _ => "Ended".to_owned(),
    }
}
