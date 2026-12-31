//! The popup: a Terminal's View in a frame that floats over the View, over 80% of the width and
//! height of the screen, or over all of a narrow one. The top of the frame has its title and what
//! there is to say of it, and the bottom the key that closes it.

use ratatui::Frame;
use ratatui::buffer::CellWidth as _;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Margin, Position, Rect, Size};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear};
use stead_protocol::terminal::{TerminalId, TerminalSize};

use super::{ACCENT, bars, copy_mode, full_screen, is_narrow, pane, whole, width_of};
use crate::app::{ConnectionState, CopySource, PaneState, TerminalPopup, ViewState};
use crate::text::{one_line, truncate};

/// How much of the screen's width and of its height it covers, in percent.
const SHARE: u32 = 80;

/// Where its frame goes on a screen of this size.
fn frame_area(size: Size) -> Rect {
    if is_narrow(size) {
        return whole(size);
    }
    let share = |of: u16| u16::try_from(u32::from(of) * SHARE / 100).unwrap_or(of);
    let (width, height) = (share(size.width), share(size.height));
    Rect {
        x: (size.width - width) / 2,
        y: (size.height - height) / 2,
        width,
        height,
    }
}

/// What is inside its frame.
fn inside(size: Size) -> Rect {
    frame_area(size).inner(Margin::new(1, 1))
}

/// The size of the View on a screen of this size, if there is room for one.
pub(super) fn view_size(size: Size) -> Option<TerminalSize> {
    let area = inside(size);
    TerminalSize::new(area.width, area.height)
}

/// Where the Terminal's screen goes on a screen of this size.
pub(super) fn screen_area(view: &ViewState<'_>, id: &TerminalId, size: Size) -> Rect {
    pane::screen_area(view, id, inside(size))
}

/// Where the program's cursor shows, and its shape.
pub(super) fn cursor(view: &ViewState<'_>, size: Size) -> Option<(Position, SetCursorStyle)> {
    let id = view.terminal_popup?.terminal()?;
    pane::cursor_inside(view, id, inside(size), true)
}

/// Draws the popup over what has been drawn.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, popup: &TerminalPopup) {
    let size = frame.area().as_size();
    let area = frame_area(size);
    if area.is_empty() {
        return;
    }
    cut_wide_characters(frame, area);
    frame.render_widget(Clear, area);

    let id = popup.terminal();
    let state = id.map_or(PaneState::Attaching, |id| view.pane_state(id));
    let copying = id.and_then(|id| view.copying_on(&CopySource::Terminal(id.clone())));
    // A space at each end of the frame's top, and a column of it at each side of them.
    let room = usize::from(area.width.saturating_sub(6));
    let mut said: Vec<Span<'static>> = Vec::new();
    // A narrow screen's bottom bar, which would say this, is covered.
    let notice = view.notice.filter(|_| is_narrow(size));
    let notice = notice.map(bars::notice_in_header);
    match view.connection {
        ConnectionState::Connected => {}
        ConnectionState::Stopped => said.push(format!("  {}", bars::stopped(view)).yellow()),
        ConnectionState::Connecting | ConnectionState::Reconnecting => {
            said.push("  reconnecting".yellow());
        }
    }
    if let Some(copying) = copying {
        said.push("  ".into());
        let left_over = room.saturating_sub(width_of(&said));
        let after = notice.as_ref().map_or(0, Span::width);
        said.extend(copy_mode::status(copying, left_over, after));
    } else if let Some(scrolled) = pane::scrolled_back(state) {
        said.push(format!("  {scrolled}").dim());
    } else if let PaneState::Running(mirror) = state
        && Some(mirror.size()) != view_size(size)
    {
        said.push("  sized by another View".dim());
    }
    said.extend(notice);
    let title = truncate(
        &one_line(&popup.title),
        room.saturating_sub(width_of(&said)).max(1),
    );
    said.insert(0, format!(" {title}").bold());
    said.push(" ".into());
    let keys = full_screen::keys_at_right(view, "close", is_narrow(size));
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::from(said));
    if !keys.is_empty() {
        let keys = [vec![" ".into()], keys].concat();
        block = block.title_bottom(Line::from(keys).right_aligned());
    }
    frame.render_widget(block, area);

    let inner = inside(size);
    let Some(id) = id else {
        return pane::draw_screen(frame, state, inner);
    };
    pane::draw_inside(frame, view, id, inner, true);
}

/// Blanks the wide characters that reach into `area` from the column at its left, which would
/// otherwise hide its edge.
fn cut_wide_characters(frame: &mut Frame<'_>, area: Rect) {
    let Some(left) = area.x.checked_sub(1) else {
        return;
    };
    let buffer = frame.buffer_mut();
    for row in area.rows() {
        let cell = &mut buffer[(left, row.y)];
        if cell.cell_width() > 1 {
            cell.set_symbol(" ");
        }
    }
}
