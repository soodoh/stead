//! The full-screen Terminal View: a line with its title and the keys that stop its program, and
//! the Terminal's View in all the rest of the screen. It covers everything else while it is open.

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::Stylize;
use ratatui::text::Span;
use stead_protocol::terminal::TerminalSize;

use super::terminal::TerminalView;
use super::{ACCENT, bars, copy_mode, pane, spread, whole, width_of};
use crate::app::{ConnectionState, CopySource, FullScreen, PaneState, ViewState};
use crate::keymap::{Action, Context};
use crate::text::{one_line, truncate};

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

    let right = keys_at_right(view, "stop", true);
    let room = usize::from(header.width).saturating_sub(width_of(&right));
    // What follows the title.
    let mut said = Vec::new();
    let notice = view.notice.map(bars::notice_in_header);
    // The bottom bar, which would say this and the notice, is covered.
    match view.connection {
        ConnectionState::Connected => {}
        ConnectionState::Stopped => said.push(format!("  {}", bars::stopped(view)).yellow()),
        ConnectionState::Connecting | ConnectionState::Reconnecting => {
            said.push("  reconnecting".yellow());
        }
    }
    // As on a Pane's border, the status of copy mode or quick select takes the place of the size.
    if let Some(copying) = copying {
        said.push("  ".into());
        let left_over = room.saturating_sub(width_of(&said));
        let after = notice.as_ref().map_or(0, Span::width);
        said.extend(copy_mode::status(copying, left_over, after));
    } else if let Some(scrolled) = pane::scrolled_back(state) {
        said.push(format!("  {scrolled}").dim());
    } else if let PaneState::Running(mirror) = state
        && Some(mirror.size()) != view_size(frame.area().as_size())
    {
        said.push("  sized by another View".dim());
    }
    said.extend(notice);
    let mut title = format!(" {} ", one_line(&full.title));
    if copying.is_some() {
        // What is being searched for matters more than what the View is called.
        title = truncate(&title, room.saturating_sub(width_of(&said)));
    }
    said.insert(0, title.fg(ACCENT).reversed());
    frame.render_widget(spread(said, right, header.width), header);

    if let Some(copying) = copying {
        return copy_mode::draw(frame, copying, screen, view.popup.is_none());
    }
    pane::draw_screen(frame, state, screen);
    if let Some((at, _)) = cursor(view, full, frame.area().as_size()) {
        frame.set_cursor_position(at);
    }
}

/// What is at the right of the header: whether the prefix key was pressed, unless something else
/// shows that, and the keys that end the program, with what they are said to do.
pub(super) fn keys_at_right(view: &ViewState<'_>, does: &str, badge: bool) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if badge && view.after_prefix {
        spans.extend(bars::prefix_badge());
    }
    let keys = view
        .loaded
        .keymap
        .keys_for(Context::Global, Action::ClosePane);
    // The ones after the prefix key, which every terminal can send.
    let keys = keys.iter().find(|it| it.contains(' ')).or(keys.first());
    if let Some(keys) = keys {
        spans.push(format!("{keys} {does} ").dim());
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
