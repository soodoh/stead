//! Draws the composer's `/`, `$`, and `@` popover table directly above the composer border.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{Hit, PopoverItem, PopoverKind, PopoverView};
use crate::config::Chips;
use crate::text::{one_line, truncate};

/// Most rows shown in the popover before it scrolls.
pub(crate) const MAX_ROWS: usize = 8;

/// Inner box width below which the right-aligned source column is hidden.
const SOURCE_MIN_WIDTH: usize = 60;

/// Target width of the name column for commands and skills.
const NAME_WIDTH: usize = 20;

/// Width of the right-aligned source column when shown.
const SOURCE_WIDTH: usize = 15;

/// Background behind the highlighted row.
const SELECTED_BG: Color = Color::DarkGray;

/// Geometry and scroll window shared between popover drawing and mouse hit-testing.
struct PopoverLayout {
    area: Rect,
    inner: Rect,
    visible: usize,
    first: usize,
}

fn layout(top: u16, composer_border: Rect, popover: &PopoverView) -> Option<PopoverLayout> {
    let room = composer_border.y.saturating_sub(top);
    if room < 3 || composer_border.width < 6 {
        return None;
    }
    let row_count = if popover.items.is_empty() && popover.loading {
        1
    } else {
        popover.items.len()
    };
    let visible = row_count.min(MAX_ROWS).min(usize::from(room - 2));
    let height = u16::try_from(visible + 2).unwrap_or(u16::MAX);
    let area = Rect {
        x: composer_border.x,
        y: composer_border.y - height,
        width: composer_border.width,
        height,
    };
    let inner = Block::bordered().inner(area);
    let first = popover
        .scroll
        .min(popover.selected)
        .max((popover.selected + 1).saturating_sub(visible))
        .min(popover.items.len().saturating_sub(visible));
    Some(PopoverLayout {
        area,
        inner,
        visible,
        first,
    })
}

/// What a mouse click at `at` hits on `popover`, if it lies inside the popover box.
pub(super) fn hit(
    top: u16,
    composer_border: Rect,
    popover: &PopoverView,
    at: Position,
) -> Option<Hit> {
    let layout = layout(top, composer_border, popover)?;
    if !layout.area.contains(at) {
        return None;
    }
    if layout.inner.contains(at) && !popover.items.is_empty() {
        let offset = usize::from(at.y - layout.inner.y);
        if offset < layout.visible {
            let index = layout.first + offset;
            if index < popover.items.len() {
                return Some(Hit::PopoverItem(index));
            }
        }
    }
    Some(Hit::Popover)
}

/// Draws `popover` immediately above `composer_border`, covering whatever lies there, up to
/// `top` (the top edge of the Thread's body area).
pub(super) fn draw(
    frame: &mut Frame<'_>,
    top: u16,
    composer_border: Rect,
    popover: &PopoverView,
    chips: &Chips,
) {
    let Some(layout) = layout(top, composer_border, popover) else {
        return;
    };

    frame.render_widget(Clear, layout.area);
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().dim())
        .title(popover.kind.title().bold());
    if !popover.items.is_empty() {
        let count = format!(" {}/{} ", popover.selected + 1, popover.items.len());
        block = block.title(Line::from(count.dim()).right_aligned());
    }
    frame.render_widget(block, layout.area);
    if layout.inner.is_empty() {
        return;
    }

    if popover.items.is_empty() && popover.loading {
        let row = Rect {
            height: 1,
            ..layout.inner
        };
        frame.render_widget(Paragraph::new(Line::from(" Searching…").dim()), row);
        return;
    }

    let width = usize::from(layout.inner.width);
    let is_files = popover.kind == PopoverKind::Files;
    let rows = popover
        .items
        .iter()
        .enumerate()
        .skip(layout.first)
        .take(layout.visible);
    for (offset, (idx, item)) in rows.enumerate() {
        let y = layout.inner.y + u16::try_from(offset).unwrap_or(0);
        let row_area = Rect {
            y,
            height: 1,
            ..layout.inner
        };
        let is_selected = idx == popover.selected;
        let base = if is_selected {
            Style::new().bg(SELECTED_BG)
        } else {
            Style::new()
        };
        let line = row_line(item, chips, width, is_files, base);
        frame.render_widget(Paragraph::new(line).style(base), row_area);
    }
}

fn row_line(
    item: &PopoverItem,
    chips: &Chips,
    width: usize,
    is_files: bool,
    base: Style,
) -> Line<'static> {
    let look = item.kind.look(chips);
    let icon_text = if look.icon.is_empty() {
        " "
    } else {
        look.icon.as_str()
    };
    let icon_width = icon_text.width();
    let mut spans = vec![
        Span::styled(" ", base),
        Span::styled(icon_text.to_owned(), base.fg(look.color.0)),
        Span::styled(" ", base),
    ];
    let prefix_width = 2 + icon_width;

    if is_files {
        let name_room = width.saturating_sub(prefix_width + 1);
        spans.extend(marked_name(
            &item.name,
            &item.matches,
            base,
            name_room,
            true,
        ));
        return Line::from(spans);
    }

    let show_source = width >= SOURCE_MIN_WIDTH;
    let name_col = NAME_WIDTH.min(width.saturating_sub(prefix_width) / 2);
    let source_col = if show_source { SOURCE_WIDTH } else { 0 };
    let name_spans = marked_name(&item.name, &item.matches, base, name_col, false);
    let shown_name_width: usize = name_spans.iter().map(Span::width).sum();
    spans.extend(name_spans);
    let pad = name_col.saturating_sub(shown_name_width) + 1;
    spans.push(Span::styled(" ".repeat(pad), base));

    let source_gap = usize::from(show_source);
    let desc_room = width.saturating_sub(prefix_width + name_col + 1 + source_gap + source_col + 1);
    let desc = truncate(&one_line(&item.description), desc_room);
    let desc_pad = desc_room.saturating_sub(desc.width());
    spans.push(Span::styled(desc, base.dim()));
    spans.push(Span::styled(" ".repeat(desc_pad), base));
    if show_source {
        let source = truncate(&one_line(&item.source), source_col);
        let source_pad = source_col.saturating_sub(source.width());
        spans.push(Span::styled(" ".repeat(1 + source_pad), base));
        spans.push(Span::styled(source, base.dim()));
    }
    Line::from(spans)
}

/// Renders `name` truncated to `max_width` columns (losing the start when `from_start` is true so
/// file names stay visible) with matched character indices highlighted bold and yellow.
fn marked_name(
    name: &str,
    matches: &[usize],
    base: Style,
    max_width: usize,
    from_start: bool,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = name.chars().enumerate().collect();
    let truncated = name.width() > max_width;
    let slice = if !truncated {
        chars
    } else {
        let budget = max_width.saturating_sub(1);
        let mut kept = Vec::new();
        let mut used = 0;
        let ordered: Box<dyn Iterator<Item = (usize, char)>> = if from_start {
            Box::new(chars.into_iter().rev())
        } else {
            Box::new(chars.into_iter())
        };
        for (idx, ch) in ordered {
            let cw = ch.width().unwrap_or(0);
            if used + cw > budget {
                break;
            }
            used += cw;
            kept.push((idx, ch));
        }
        if from_start {
            kept.reverse();
        }
        kept
    };

    let mut spans = Vec::new();
    if truncated && from_start {
        spans.push(Span::styled("…", base));
    }
    for (idx, ch) in slice {
        let style = if matches.contains(&idx) {
            base.fg(Color::Yellow).bold()
        } else {
            base
        };
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(ch),
            _ => spans.push(Span::styled(ch.to_string(), style)),
        }
    }
    if truncated && !from_start {
        spans.push(Span::styled("…", base));
    }
    spans
}
