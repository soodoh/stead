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
use crate::composer::{ChipKind, Composer, Unit};
use crate::config::Chips;
use crate::keymap::ComposerMode;
use crate::text::{one_line, truncate, wrap};

/// What is behind a chip's icon and name.
const CHIP: Color = Color::DarkGray;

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
    /// Suggested reply shown when the composer is empty.
    pub suggestion: Option<&'a str>,
}

/// How many columns the text has in an area of this width, as
/// [`Composer::handle_key`] has to know.
pub fn text_width(area_width: u16) -> usize {
    // After a full row, the cursor needs a column too.
    area_width.saturating_sub(GUTTER + 1).into()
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
    let rows = if composer.text().is_empty()
        && let Some(suggestion) = widget_suggestion(suggestion)
    {
        suggestion_lines(suggestion, text_width(area_width)).len()
    } else {
        composer.rows(text_width(area_width), chips).rows.len()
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

/// Draws the composer in `area`, and the line above it in `line`, which may be wider.
pub(super) fn draw_under(
    frame: &mut Frame<'_>,
    line: Rect,
    area: Rect,
    widget: &ComposerWidget<'_>,
) {
    let composer = widget.composer;
    if composer.text().is_empty()
        && let Some(suggestion) = widget_suggestion(widget.suggestion)
    {
        draw_line(frame, line, widget, 0, 0);
        if area.is_empty() {
            return;
        }
        let lines = suggestion_lines(suggestion, text_width(area.width));
        let height = usize::from(area.height);
        let lines: Vec<Line<'static>> = lines
            .into_iter()
            .take(height)
            .enumerate()
            .map(|(at, mut spans)| {
                spans.insert(0, gutter(if at == 0 { "›" } else { "" }).fg(ACCENT));
                Line::from(spans)
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), area);
        if widget.has_cursor {
            let x = area.x.saturating_add(GUTTER).min(area.right() - 1);
            frame.set_cursor_position(Position { x, y: area.y });
        }
        return;
    }
    let shown = composer.rows(text_width(area.width), widget.chips);
    let height = usize::from(area.height);
    // The cursor is in the middle, unless that would leave rows empty.
    let last = shown.rows.len().saturating_sub(height);
    let first = shown.cursor_row.saturating_sub(height / 2).min(last);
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
        let mut spans = vec![
            gutter(if at == 0 { "›" } else { "" }).fg(ACCENT),
            Span::raw(" ".repeat(row.indent)),
        ];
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
        let column = u16::try_from(shown.cursor_column).unwrap_or(u16::MAX);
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
    // Two columns of the line show before the label, and one after the count.
    let [_, label_area, hidden_area, _] = Layout::horizontal([
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(hidden.width()).unwrap_or(u16::MAX)),
        Constraint::Length(1),
    ])
    .areas(area);
    let label = truncate(label, label_area.width.into());
    let label_area = Rect {
        width: u16::try_from(label.width()).unwrap_or(label_area.width),
        ..label_area
    };
    let style = border(widget.has_focus);
    frame.render_widget(Line::from(label).style(style), label_area);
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
