//! Draws the New thread empty state ("What should we work on in …?"), its four interactive
//! setup chips, and any `ItemKind::Notice` items written to the empty Draft, sharing the exact
//! chip rectangles with mouse hit-testing.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::thread_log::ItemKind;
use unicode_width::UnicodeWidthStr;

use super::rows::{self, Row};
use super::{ACCENT, draw_edge, hyperlink};
use crate::app::{Focus, Hit, NewThreadChip, ViewState};
use crate::text::{one_line, truncate, wrap};

/// One laid-out setup chip and the screen rectangle it occupies.
struct PlacedChip {
    chip: NewThreadChip,
    label: String,
    area: Rect,
}

/// Complete empty-state layout shared by [`draw`] and [`hit`].
struct EmptyLayout {
    heading: Vec<Line<'static>>,
    heading_y: u16,
    chips: Vec<PlacedChip>,
    hint: Option<(Line<'static>, u16)>,
    notices: Option<(Vec<Row>, Rect)>,
}

impl EmptyLayout {
    fn new(view: &ViewState<'_>, area: Rect) -> Self {
        let width = usize::from(area.width).saturating_sub(2).max(1);
        let heading_text = view.new_thread_heading();
        let heading: Vec<Line<'static>> = wrap(&one_line(&heading_text), width)
            .into_iter()
            .map(|row| Line::from(row).bold().centered())
            .collect();

        let chip_texts: Vec<(NewThreadChip, String)> = NewThreadChip::ALL
            .into_iter()
            .map(|chip| {
                let value = one_line(&view.new_thread_chip_value(chip));
                let raw = format!(" {}: {value} ", chip.label());
                let max_chip = usize::from(area.width).saturating_sub(2).max(4);
                (chip, truncate(&raw, max_chip))
            })
            .collect();

        let mut rows: Vec<Vec<(NewThreadChip, String, u16)>> = Vec::new();
        let mut current: Vec<(NewThreadChip, String, u16)> = Vec::new();
        let mut used: usize = 0;
        let max_row = usize::from(area.width).saturating_sub(2).max(1);
        for (chip, label) in chip_texts {
            let chip_width = label.width();
            let gap = usize::from(!current.is_empty());
            if !current.is_empty() && used + gap + chip_width > max_row {
                rows.push(std::mem::take(&mut current));
                used = 0;
            }
            let gap = usize::from(!current.is_empty());
            used += gap + chip_width;
            current.push((chip, label, u16::try_from(chip_width).unwrap_or(u16::MAX)));
        }
        if !current.is_empty() {
            rows.push(current);
        }

        let notice_blocks: Vec<Vec<Row>> = view
            .items
            .as_slice()
            .iter()
            .filter(|item| item.scope.is_none() && item.rewound_by.is_none())
            .filter_map(|item| match &item.kind {
                ItemKind::Notice { level, text } => Some(rows::notice(*level, text, width)),
                _ => None,
            })
            .collect();

        let area_h = usize::from(area.height);
        let heading_h = heading.len();
        let chips_h = rows.len();
        let (gap_before_chips, show_hint, gap_before_hint, gap_before_notices, notice_rows) =
            if notice_blocks.is_empty() {
                let gap_before_chips = usize::from(area_h > heading_h + chips_h + 1);
                let show_hint = area_h > heading_h + gap_before_chips + chips_h + 1;
                let gap_before_hint = usize::from(show_hint);
                (gap_before_chips, show_hint, gap_before_hint, 0, Vec::new())
            } else {
                let all_rows: usize = notice_blocks.iter().map(Vec::len).sum();
                if heading_h + 1 + chips_h + 1 + 1 + 1 + all_rows <= area_h {
                    (1, true, 1, 1, notice_blocks.into_iter().flatten().collect())
                } else if heading_h + 1 + chips_h + 1 + all_rows <= area_h {
                    // Tight height: drop the hint so every notice stays visible with gaps.
                    (
                        1,
                        false,
                        0,
                        1,
                        notice_blocks.into_iter().flatten().collect(),
                    )
                } else if heading_h + chips_h + 1 + all_rows <= area_h {
                    (
                        0,
                        false,
                        0,
                        1,
                        notice_blocks.into_iter().flatten().collect(),
                    )
                } else {
                    // Very tight height: keep heading and chips visible and fit the latest notices.
                    let room = area_h.saturating_sub(heading_h + chips_h);
                    let visible = fit_notice_rows(notice_blocks, room);
                    let gap = usize::from(
                        !visible.is_empty() && heading_h + chips_h + 1 + visible.len() <= area_h,
                    );
                    (0, false, 0, gap, visible)
                }
            };

        let hint_h = usize::from(show_hint);
        let total = heading_h
            + gap_before_chips
            + chips_h
            + gap_before_hint
            + hint_h
            + gap_before_notices
            + notice_rows.len();

        let top_pad = area_h.saturating_sub(total) / 2;
        let heading_y = area.y.saturating_add(u16::try_from(top_pad).unwrap_or(0));
        let chips_y = heading_y
            .saturating_add(u16::try_from(heading_h + gap_before_chips).unwrap_or(u16::MAX));

        let mut chips = Vec::new();
        for (row_idx, row) in rows.into_iter().enumerate() {
            let row_w: u16 = row
                .iter()
                .map(|(_, _, w)| *w)
                .sum::<u16>()
                .saturating_add(u16::try_from(row.len().saturating_sub(1)).unwrap_or(0));
            let mut x = area.x.saturating_add(area.width.saturating_sub(row_w) / 2);
            let y = chips_y.saturating_add(u16::try_from(row_idx).unwrap_or(0));
            for (chip, label, w) in row {
                let chip_area = Rect {
                    x,
                    y,
                    width: w,
                    height: 1,
                }
                .intersection(area);
                chips.push(PlacedChip {
                    chip,
                    label,
                    area: chip_area,
                });
                x = x.saturating_add(w).saturating_add(1);
            }
        }

        let hint = show_hint.then(|| {
            let text = truncate("Tab selects · Enter changes · click a chip", width);
            let y = chips_y.saturating_add(u16::try_from(chips_h + gap_before_hint).unwrap_or(0));
            (Line::from(Span::raw(text).dim()).centered(), y)
        });

        let notices = (!notice_rows.is_empty()).then(|| {
            let notices_y = chips_y.saturating_add(
                u16::try_from(chips_h + gap_before_hint + hint_h + gap_before_notices)
                    .unwrap_or(u16::MAX),
            );
            let block_w = notice_rows
                .iter()
                .map(|row| row.line.width())
                .max()
                .unwrap_or(0)
                .min(usize::from(area.width));
            let block_w = u16::try_from(block_w).unwrap_or(area.width);
            let x = area
                .x
                .saturating_add(area.width.saturating_sub(block_w) / 2);
            let height = u16::try_from(notice_rows.len()).unwrap_or(u16::MAX);
            let rect = Rect {
                x,
                y: notices_y,
                width: block_w,
                height,
            }
            .intersection(area);
            (notice_rows, rect)
        });

        Self {
            heading,
            heading_y,
            chips,
            hint,
            notices,
        }
    }
}

/// Keeps as many of the latest notice blocks as fit in `room` rows; when the newest notice alone
/// exceeds `room`, keeps its top `room` rows so its gutter mark and start stay readable.
fn fit_notice_rows(notice_blocks: Vec<Vec<Row>>, room: usize) -> Vec<Row> {
    if room == 0 {
        return Vec::new();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for block in notice_blocks.into_iter().rev() {
        if used + block.len() <= room {
            used += block.len();
            kept.push(block);
        } else if kept.is_empty() {
            kept.push(block.into_iter().take(room).collect());
            break;
        } else {
            break;
        }
    }
    kept.reverse();
    kept.into_iter().flatten().collect()
}

/// Draws the empty Draft setup state in `conversation`, with the focus edge in `edge`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, edge: Rect, area: Rect) {
    if view.focus == Focus::Conversation {
        draw_edge(frame, edge, true);
    }
    if area.is_empty() {
        return;
    }
    let layout = EmptyLayout::new(view, area);
    let heading_h = u16::try_from(layout.heading.len()).unwrap_or(u16::MAX);
    let heading_area = Rect {
        y: layout.heading_y,
        height: heading_h,
        ..area
    }
    .intersection(area);
    if !heading_area.is_empty() {
        frame.render_widget(Paragraph::new(layout.heading), heading_area);
    }

    let focused_chip = (view.focus == Focus::Conversation).then_some(view.new_thread_chip());
    for placed in layout.chips {
        if placed.area.is_empty() {
            continue;
        }
        let style = if focused_chip == Some(placed.chip) {
            Style::new().fg(Color::Black).bg(ACCENT).bold()
        } else {
            Style::new().bg(Color::DarkGray)
        };
        frame.render_widget(Line::from(Span::styled(placed.label, style)), placed.area);
    }

    if let Some((hint, y)) = layout.hint {
        let hint_area = Rect {
            y,
            height: 1,
            ..area
        }
        .intersection(area);
        if !hint_area.is_empty() {
            frame.render_widget(hint, hint_area);
        }
    }

    if let Some((rows, rect)) = layout.notices
        && !rect.is_empty()
    {
        let lines = rows.into_iter().map(|row| (row.line, row.links));
        hyperlink::draw_lines(frame, lines, rect);
    }
}

/// Returns the chip at `at`, if any.
pub(super) fn hit(view: &ViewState<'_>, area: Rect, at: Position) -> Option<Hit> {
    if !area.contains(at) {
        return None;
    }
    let layout = EmptyLayout::new(view, area);
    layout
        .chips
        .into_iter()
        .find(|placed| placed.area.contains(at))
        .map(|placed| Hit::NewThreadChip(placed.chip))
}
