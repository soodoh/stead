//! Draws a page's [`FilterBar`]: the search, then a chip for each filter in use, on as many lines
//! as they need.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{ACCENT, width_of};
use crate::app::outline::FilterBar;
use crate::text::{one_line, truncate};

/// What comes before the text that is searched for.
const SEARCH: &str = "/";

/// How many lines the bar takes up at this width.
pub(super) fn height(bar: &FilterBar, width: u16) -> u16 {
    u16::try_from(lines(bar, width).len()).unwrap_or(u16::MAX)
}

/// Draws the bar in `area`, with the cursor in its search while the user writes there.
pub(super) fn draw(frame: &mut Frame<'_>, bar: &FilterBar, area: Rect) {
    frame.render_widget(Paragraph::new(lines(bar, area.width)), area);
    if bar.is_writing && !area.is_empty() {
        let shown = SEARCH.width() + written(bar, area.width).width();
        frame.set_cursor_position(Position {
            x: area.x + u16::try_from(shown).unwrap_or(u16::MAX).min(area.width - 1),
            y: area.y,
        });
    }
}

fn lines(bar: &FilterBar, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut chips = Vec::new();
    if bar.is_writing {
        // It has a line of its own, so that nothing moves while the user writes.
        lines.push(Line::from(vec![
            SEARCH.fg(ACCENT).bold(),
            written(bar, width).into(),
        ]));
    } else if !bar.text.is_empty() {
        chips.push(format!("{SEARCH}{}", one_line(&bar.text)));
    }
    chips.extend(bar.chips.iter().map(|chip| one_line(chip)));

    let room = usize::from(width);
    let mut line: Vec<Span<'static>> = Vec::new();
    for chip in chips {
        let chip = Span::raw(format!(" {} ", truncate(&chip, room.saturating_sub(2)))).reversed();
        if !line.is_empty() && width_of(&line) + 1 + chip.width() > room {
            lines.push(Line::from(std::mem::take(&mut line)));
        }
        if !line.is_empty() {
            line.push(" ".into());
        }
        line.push(chip);
    }
    if !line.is_empty() {
        lines.push(Line::from(line));
    }
    lines
}

/// The end of the text that is searched for, as much as fits before the cursor.
fn written(bar: &FilterBar, width: u16) -> String {
    let room = usize::from(width).saturating_sub(SEARCH.width() + 1);
    let text = one_line(&bar.text);
    let mut used = 0;
    let graphemes = text.graphemes(true).rev().take_while(|grapheme| {
        used += grapheme.width();
        used <= room
    });
    let mut shown: Vec<&str> = graphemes.collect();
    shown.reverse();
    shown.concat()
}
