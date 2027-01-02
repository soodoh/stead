//! Draws a [`Composer`], in any page that has one: a line above it, which says how many rows are
//! hidden, and the text, with its Markdown styled and its chips as icons and names.

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use pulldown_cmark::{Event, Parser, Tag};

use super::markdown::OPTIONS;
use super::rows::LINK;
use super::{ACCENT, GUTTER, border, gutter, horizontal};
use crate::composer::{ChipKind, Composer, ComposerRows, Unit};
use crate::config::Chips;
use crate::keymap::ComposerMode;
use crate::text::{one_line, truncate, wrap};

/// What is behind a chip's icon and name.
pub(super) const CHIP: Color = Color::DarkGray;

/// What is drawn, and how.
#[derive(Clone, Copy, Debug)]
pub struct ComposerWidget<'a> {
    /// The text being written.
    pub composer: &'a Composer,
    /// How chips look.
    pub chips: &'a Chips,
    /// Whether the composer has the focus.
    pub has_focus: bool,
    /// Whether it has the cursor too, which something over it can have instead.
    pub has_cursor: bool,
    /// What the line above it says.
    pub label: Option<&'a str>,
    /// Thread mode indicator shown on the composer border.
    pub border_mode: Option<(&'a str, Color)>,
    /// Thread mode indicator shown before the composer text.
    pub prefix_mode: Option<(&'a str, Color)>,
    /// Suggested reply shown when the composer is empty.
    pub suggestion: Option<&'a str>,
}

/// Width reserved for a composer mode prefix (including its trailing space), if any.
pub(super) fn prefix_width(prefix: Option<(&str, Color)>, area_width: u16) -> usize {
    let Some((text, _)) = prefix else {
        return 0;
    };
    let max_prefix = usize::from(area_width.saturating_sub(GUTTER + 2));
    if text.is_empty() || max_prefix == 0 {
        return 0;
    }
    (text.width() + 1).min(max_prefix)
}

/// How many columns the text has in an area of this width, as
/// [`Composer::handle_key`] has to know.
pub fn text_width(area_width: u16) -> usize {
    // After a full row, the cursor needs a column too.
    area_width.saturating_sub(GUTTER + 1).into()
}

/// How many columns the text has when `prefix` occupies columns after the gutter.
pub(super) fn text_width_with_prefix(area_width: u16, prefix: Option<(&str, Color)>) -> usize {
    text_width(area_width)
        .saturating_sub(prefix_width(prefix, area_width))
        .max(1)
}

/// How high the composer is with all of its text, at most a third of `available` rows. The line
/// above it is part of it, so it is at least two rows high.
pub fn height(
    composer: &Composer,
    chips: &Chips,
    suggestion: Option<&str>,
    area_width: u16,
    available: u16,
) -> u16 {
    height_with_prefix(composer, chips, suggestion, None, area_width, available)
}

/// Same as [`height`], reserving columns for a composer mode prefix when present.
pub(super) fn height_with_prefix(
    composer: &Composer,
    chips: &Chips,
    suggestion: Option<&str>,
    prefix: Option<(&str, Color)>,
    area_width: u16,
    available: u16,
) -> u16 {
    let width = text_width_with_prefix(area_width, prefix);
    let rows = if composer.text().is_empty()
        && let Some(suggestion) = widget_suggestion(suggestion)
    {
        suggestion_lines(suggestion, width).len()
    } else {
        composer.rows(width, chips).rows.len()
    };
    let rows = u16::try_from(rows + 1).unwrap_or(u16::MAX);
    rows.min((available / 3).max(2))
}

/// The shape of the cursor in the composer: a block in NORMAL, or else the user's.
pub fn cursor_style(composer: &Composer) -> SetCursorStyle {
    match composer.mode() {
        ComposerMode::Normal => SetCursorStyle::SteadyBlock,
        ComposerMode::Insert | ComposerMode::Emacs => SetCursorStyle::DefaultUserShape,
    }
}

/// Draws the composer in `area`, with the line above it.
pub fn draw(frame: &mut Frame<'_>, area: Rect, widget: &ComposerWidget<'_>) {
    let [line, text] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    draw_under(frame, line, text, widget);
}

/// The first of `rows` that shows in `height` of them.
fn first_row(rows: &ComposerRows<'_>, height: usize) -> usize {
    // The cursor is in the middle, unless that would leave rows empty.
    let last = rows.rows.len().saturating_sub(height);
    rows.cursor_row.saturating_sub(height / 2).min(last)
}

/// A prefix that takes columns.
fn shown_prefix(prefix: Option<(&str, Color)>) -> Option<(&str, Color)> {
    prefix.filter(|(text, _)| !text.trim().is_empty())
}

/// The byte of the text whose chip shows at `at`, where the text is drawn in `area`.
pub(super) fn chip_at(
    area: Rect,
    composer: &Composer,
    chips: &Chips,
    prefix: Option<(&str, Color)>,
    at: Position,
) -> Option<usize> {
    if !area.contains(at) {
        return None;
    }
    let prefix = shown_prefix(prefix);
    let shown = composer.rows(text_width_with_prefix(area.width, prefix), chips);
    let first = first_row(&shown, area.height.into());
    let row = shown.rows.get(first + usize::from(at.y - area.y))?;
    let before = usize::from(GUTTER) + prefix_width(prefix, area.width) + row.indent;
    let column = usize::from(at.x - area.x).checked_sub(before)?;
    let mut end = 0;
    let unit = row.units.iter().find(|unit| {
        end += unit.shown.width();
        column < end
    })?;
    unit.chip.map(|_| unit.at.start)
}

/// Draws the composer in `area`, and the line above it in `line`, which may be wider.
pub(super) fn draw_under(
    frame: &mut Frame<'_>,
    line: Rect,
    area: Rect,
    widget: &ComposerWidget<'_>,
) {
    let composer = widget.composer;
    let prefix = shown_prefix(widget.prefix_mode);
    let prefix_cols = prefix_width(prefix, area.width);
    let prefix_pad = " ".repeat(prefix_cols);
    let prefix_span = |row: usize| -> Option<Span<'static>> {
        if prefix_cols == 0 {
            return None;
        }
        if row == 0
            && let Some((text, color)) = prefix
        {
            let shown = truncate(&one_line(text), prefix_cols.saturating_sub(1));
            let pad = prefix_cols.saturating_sub(shown.width());
            Some(Span::styled(
                format!("{shown}{}", " ".repeat(pad)),
                Style::new().fg(color).bold(),
            ))
        } else {
            Some(Span::raw(prefix_pad.clone()))
        }
    };
    let width = text_width_with_prefix(area.width, prefix);
    if composer.text().is_empty()
        && let Some(suggestion) = widget_suggestion(widget.suggestion)
    {
        draw_line(frame, line, widget, 0, 0);
        if area.is_empty() {
            return;
        }
        let lines = suggestion_lines(suggestion, width);
        let height = usize::from(area.height);
        let lines: Vec<Line<'static>> = lines
            .into_iter()
            .take(height)
            .enumerate()
            .map(|(at, mut spans)| {
                if let Some(span) = prefix_span(at) {
                    spans.insert(0, span);
                }
                spans.insert(0, gutter(if at == 0 { "›" } else { "" }).fg(ACCENT));
                Line::from(spans)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), area);
        if widget.has_cursor {
            let x = area
                .x
                .saturating_add(GUTTER)
                .saturating_add(u16::try_from(prefix_cols).unwrap_or(u16::MAX))
                .min(area.right() - 1);
            frame.set_cursor_position(Position { x, y: area.y });
        }
        return;
    }
    let shown = composer.rows(width, widget.chips);
    let height = usize::from(area.height);
    let first = first_row(&shown, height);
    let below = shown.rows.len().saturating_sub(first + height);
    draw_line(frame, line, widget, first, below);
    if area.is_empty() {
        return;
    }

    let styles = Styles::of(composer);
    let is_on = |unit: &Unit<'_>| {
        widget.has_cursor
            && composer.mode() == ComposerMode::Normal
            && unit.at.start == composer.cursor()
    };
    let rows = shown.rows.iter().enumerate().skip(first).take(height);
    let lines = rows.map(|(at, row)| {
        let mut spans = vec![gutter(if at == 0 { "›" } else { "" }).fg(ACCENT)];
        if let Some(span) = prefix_span(at) {
            spans.push(span);
        }
        spans.push(Span::raw(" ".repeat(row.indent)));
        for unit in &row.units {
            let style = match unit.chip {
                Some(kind) => {
                    let style = chip_style(kind, widget.chips);
                    // The cursor is on all of it.
                    if is_on(unit) { style.reversed() } else { style }
                }
                None => styles.at(unit.at.start),
            };
            match spans.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push_str(&unit.shown),
                _ => spans.push(Span::styled(unit.shown.to_string(), style)),
            }
        }
        Line::from(spans)
    });
    frame.render_widget(Paragraph::new(lines.collect::<Vec<_>>()), area);

    if widget.has_cursor {
        let column =
            u16::try_from(shown.cursor_column.saturating_add(prefix_cols)).unwrap_or(u16::MAX);
        let row = u16::try_from(shown.cursor_row - first).unwrap_or(u16::MAX);
        let x = area.x.saturating_add(GUTTER).saturating_add(column);
        frame.set_cursor_position(Position {
            x: x.min(area.right() - 1),
            y: area.y.saturating_add(row),
        });
    }
}

/// Draws the line above the text, with the label and with how many rows are hidden `above` and
/// `below`.
fn draw_line(
    frame: &mut Frame<'_>,
    area: Rect,
    widget: &ComposerWidget<'_>,
    above: usize,
    below: usize,
) {
    frame.render_widget(horizontal(area, widget.has_focus), area);
    let hidden = match (above, below) {
        (0, 0) => String::new(),
        (above, 0) => format!(" ↑ {above} "),
        (0, below) => format!(" ↓ {below} "),
        (above, below) => format!(" ↑ {above} · ↓ {below} "),
    };
    let label = widget.label.unwrap_or_default();
    let mode_text = widget
        .border_mode
        .filter(|(text, _)| !text.trim().is_empty())
        .map(|(text, color)| (format!(" {} ", one_line(text)), color));
    // Two columns of the line show before the label, and one after the count.
    let [_, label_area, hidden_area, _] = Layout::horizontal([
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(hidden.width()).unwrap_or(u16::MAX)),
        Constraint::Length(1),
    ])
    .areas(area);
    let label = truncate(label, label_area.width.into());
    let label_width = u16::try_from(label.width()).unwrap_or(label_area.width);
    let style = border(widget.has_focus);
    if !label.is_empty() {
        let area = Rect {
            width: label_width,
            ..label_area
        };
        frame.render_widget(Line::from(label).style(style), area);
    }
    if let Some((mode, color)) = mode_text {
        let offset = if label_width > 0 { label_width + 1 } else { 0 };
        let room = label_area.width.saturating_sub(offset);
        if room > 0 {
            let shown = truncate(&mode, room.into());
            let mode_area = Rect {
                x: label_area.x.saturating_add(offset),
                width: u16::try_from(shown.width()).unwrap_or(room),
                ..label_area
            };
            frame.render_widget(
                Line::from(Span::styled(shown, Style::new().fg(color).bold())),
                mode_area,
            );
        }
    }
    frame.render_widget(Line::from(hidden).dim(), hidden_area);
}

pub(super) fn chip_style(kind: ChipKind, chips: &Chips) -> Style {
    let style = Style::new().fg(kind.look(chips).color.0).bold();
    // As text it is told from the rest by its color alone.
    if chips.plain { style } else { style.bg(CHIP) }
}

fn widget_suggestion(suggestion: Option<&str>) -> Option<&str> {
    suggestion.map(str::trim).filter(|text| !text.is_empty())
}

/// Dimmed italic lines for a Suggested reply, followed by a `Tab` hint pill.
fn suggestion_lines(suggestion: &str, width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let hint_text = " Tab ";
    let hint_gap = "  ";
    let hint_total = hint_gap.width() + hint_text.width();
    let suggestion = one_line(suggestion);
    let text_style = Style::new().dim().italic();
    let hint_style = Style::new().fg(Color::Gray).bg(CHIP);
    let wrapped = wrap(&suggestion, width);
    let mut lines: Vec<Vec<Span<'static>>> = wrapped
        .into_iter()
        .map(|row| vec![Span::styled(row, text_style)])
        .collect();
    if lines.is_empty() {
        lines.push(vec![Span::styled(suggestion, text_style)]);
    }
    let last_width = lines
        .last()
        .map(|spans| spans.iter().map(Span::width).sum::<usize>())
        .unwrap_or(0);
    if last_width + hint_total <= width {
        let last = lines.last_mut().expect("at least one line");
        last.push(Span::raw(hint_gap));
        last.push(Span::styled(hint_text, hint_style));
    } else if width >= hint_text.width() {
        lines.push(vec![Span::styled(hint_text, hint_style)]);
    } else {
        lines.push(vec![Span::styled(
            truncate(hint_text.trim(), width),
            hint_style,
        )]);
    }
    lines
}

/// How the parts of the text look as Markdown. The markers stay, and are dimmed.
struct Styles {
    /// Where each part starts, in order, and how it looks up to the next one.
    parts: Vec<(usize, Style)>,
}

impl Styles {
    fn of(composer: &Composer) -> Self {
        // A chip is a word, whatever is in it.
        let text = composer.text_with_blank_chips();
        // What the parser finds no text in is a marker.
        let marker = Style::new().dim();
        let mut parts = vec![(0, marker)];
        let mut put = |start: usize, end: usize, style: Style| {
            if parts.last().is_some_and(|(at, _)| *at == start) {
                parts.pop();
            }
            parts.extend([(start, style), (end, marker)]);
        };
        let mut styles = vec![Style::new()];
        for (event, at) in Parser::new_ext(&text, OPTIONS).into_offset_iter() {
            let style = *styles.last().expect("one for each open tag");
            match event {
                Event::Start(tag) => styles.push(match tag {
                    // The line under a heading's text may be a list that is only begun.
                    Tag::Heading { .. } if text[at].starts_with('#') => style.bold(),
                    Tag::Strong => style.bold(),
                    Tag::Emphasis | Tag::BlockQuote(_) => style.italic(),
                    Tag::Strikethrough => style.crossed_out(),
                    Tag::CodeBlock(_) => style.fg(Color::Yellow),
                    Tag::Link { .. } | Tag::Image { .. } => style.patch(LINK),
                    _ => style,
                }),
                Event::End(_) => {
                    styles.pop();
                }
                Event::Text(_) | Event::Html(_) | Event::InlineHtml(_) => {
                    put(at.start, at.end, style);
                }
                Event::Code(_) => {
                    let code = &text[at.clone()];
                    let ticks = code.len() - code.trim_start_matches('`').len();
                    put(at.start + ticks, at.end - ticks, style.fg(Color::Yellow));
                }
                _ => {}
            }
        }
        Self { parts }
    }

    fn at(&self, at: usize) -> Style {
        let after = self.parts.partition_point(|(start, _)| *start <= at);
        self.parts[after - 1].1
    }
}
