//! The full-screen Terminal View: a line with its title and the keys that stop its program, and
//! the Terminal's View in all the rest of the screen. It covers everything else while it is open.

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::Stylize;
use ratatui::text::Span;
use stead_protocol::terminal::TerminalSize;

use super::terminal::TerminalView;
use super::{ACCENT, copy_mode, pane, spread, whole};
use crate::app::{ConnectionState, CopySource, FullScreen, NoticeKind, PaneState, ViewState};
use crate::keymap::{Action, Context};
use crate::text::one_line;

/// Where the header and the Terminal's View go.
fn areas(screen: Rect) -> (Rect, Rect) {
    let [header, view] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(screen);
    (header, view)
}

/// Where the Terminal's screen goes on a screen of this size.
pub(super) fn screen_area(size: Size) -> Rect {
    areas(whole(size)).1
}

/// The size of the View on a screen of this size, if there is room for one.
pub(super) fn view_size(size: Size) -> Option<TerminalSize> {
    let area = screen_area(size);
    TerminalSize::new(area.width, area.height)
}

/// Draws the whole screen.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, full: &FullScreen) {
    let (header, screen) = areas(frame.area());
    let id = &full.terminal;
    let state = view.pane_state(id);
    let copying = view.copying_on(&CopySource::Terminal(id.clone()));

    let mut left = vec![format!(" {} ", one_line(&full.title)).fg(ACCENT).reversed()];
    // The bottom bar, which would say these, is covered.
    if view.connection != ConnectionState::Connected {
        left.push("  reconnecting".yellow());
    }
    if let PaneState::Running(mirror) = state
        && Some(mirror.size()) != view_size(frame.area().as_size())
    {
        left.push("  sized by another View".dim());
    }
    if let Some(notice) = view.notice {
        let text = format!("  {}", one_line(&notice.text));
        left.push(match notice.kind {
            NoticeKind::Error => text.red(),
            NoticeKind::Prompt => text.yellow().bold(),
            NoticeKind::Info => text.into(),
        });
    }
    if let Some(copying) = copying {
        left.push("  ".into());
        left.extend(copy_mode::status(copying, header.width.into()));
    }
    frame.render_widget(spread(left, right(view), header.width), header);

    if let Some(copying) = copying {
        return copy_mode::draw(frame, copying, screen, view.popup.is_none());
    }
    pane::draw_screen(frame, state, screen);
    if let Some((at, _)) = cursor(view, full, frame.area().as_size()) {
        frame.set_cursor_position(at);
    }
}

/// What is at the right of the header: whether the prefix key was pressed, and the keys that stop
/// the program.
fn right(view: &ViewState<'_>) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if view.after_prefix {
        spans.extend([" PREFIX ".black().on_yellow().bold(), " ".into()]);
    }
    let keys = view
        .loaded
        .keymap
        .keys_for(Context::Global, Action::ClosePane);
    // The ones after the prefix key, which every terminal can send.
    let keys = keys.iter().find(|it| it.contains(' ')).or(keys.first());
    if let Some(keys) = keys {
        spans.push(format!("{keys} stop ").dim());
    }
    spans
}

/// Where the program's cursor shows, and its shape.
pub(super) fn cursor(
    view: &ViewState<'_>,
    full: &FullScreen,
    size: Size,
) -> Option<(Position, SetCursorStyle)> {
    // Under a popup, the cursor is the popup's.
    if view.popup.is_some() {
        return None;
    }
    match view.pane_state(&full.terminal) {
        PaneState::Running(mirror) => TerminalView::new(mirror).cursor(screen_area(size)),
        _ => None,
    }
}
