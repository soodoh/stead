//! Draws the [`Figures`] of a tab that has them rather than rows: the Usage page's Cost & tokens.

use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Chart as RatatuiChart, Dataset, GraphType, Widget};
use unicode_width::UnicodeWidthStr;

use super::{GUTTER, gutter, width_of};
use crate::app::outline::{Block, Chart, Column, Emphasis, Figures, Portion, Series, Table};
use crate::app::pages::cost::apportion;
use crate::text::{truncate, wrap};

/// The longest that a bar gets.
const BAR: usize = 60;

/// The height of the timeline chart in terminal rows (plot rows plus X axis and labels).
const CHART_HEIGHT: u16 = 7;

/// The widest that a name gets beside its bar.
const NAME: usize = 16;

/// Every line of `figures` in `width` columns, before any scrolling.
pub(super) fn lines(figures: &Figures, width: u16) -> Vec<Line<'static>> {
    let room = usize::from(width.saturating_sub(GUTTER)).max(1);
    let mut lines = Vec::new();
    for block in &figures.blocks {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        match block {
            Block::Text(text) => {
                for (text, emphasis) in text {
                    lines.extend(wrap(text, room).into_iter().map(|line| {
                        let line = Line::from(vec![gutter(""), line.into()]);
                        match emphasis {
                            Emphasis::Plain => line,
                            Emphasis::Strong => line.bold(),
                            Emphasis::Dim => line.dim(),
                        }
                    }));
                }
            }
            Block::Shares(portions) => lines.extend(shares(portions, room)),
            Block::Stats(stats) => lines.extend(table(stats, room)),
            Block::Whole(title, portions) => {
                let title = Span::raw(truncate(title, room)).bold();
                lines.push(Line::from(vec![gutter(""), title]));
                lines.push(whole(portions, room));
                lines.extend(legend(portions, room));
            }
            Block::Chart(data) => lines.extend(chart(data, room)),
            Block::Table(data) => lines.extend(breakdown_table(data, room)),
        }
    }
    lines
}

fn color_style(color: Option<Color>) -> Style {
    color.map_or(Style::new(), |color| Style::new().fg(color))
}

fn colored(portion: &Portion) -> Style {
    color_style(portion.color)
}

/// `text` with spaces after it, up to `width` columns.
fn padded(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    let pad = width.saturating_sub(text.width());
    format!("{text}{}", " ".repeat(pad))
}

/// `text` with spaces before it, up to `width` columns.
fn aligned(text: &str, width: usize) -> String {
    let pad = width.saturating_sub(text.width());
    format!("{}{text}", " ".repeat(pad))
}

fn widest<'a>(texts: impl Iterator<Item = &'a String>) -> usize {
    texts.map(|text| text.width()).max().unwrap_or(0)
}

/// A line for each portion: its name, a bar as long as it is large, its figure and its percentage.
fn shares(portions: &[Portion], room: usize) -> Vec<Line<'static>> {
    let name = widest(portions.iter().map(|it| &it.name)).min(NAME);
    let figure = widest(portions.iter().map(|it| &it.figure));
    let percent = widest(portions.iter().map(|it| &it.percent));
    // Two spaces between each of the four.
    let bar = room.saturating_sub(name + figure + percent + 6).min(BAR);
    let total: u128 = portions.iter().map(|it| u128::from(it.value)).sum();
    let line = |portion: &Portion| {
        let cells = (u128::from(portion.value) * bar as u128 + total / 2).checked_div(total);
        let cells = usize::try_from(cells.unwrap_or(0)).unwrap_or(bar);
        let drawn = portion.glyph.to_string().repeat(cells);
        Line::from(vec![
            gutter(""),
            Span::styled(padded(&portion.name, name), colored(portion)),
            "  ".into(),
            Span::styled(padded(&drawn, bar), colored(portion)),
            "  ".into(),
            aligned(&portion.figure, figure).into(),
            "  ".into(),
            aligned(&portion.percent, percent).dim(),
        ])
    };
    portions.iter().map(line).collect()
}

/// The labels in a column, and their figures in another.
fn table(stats: &[(String, String)], room: usize) -> Vec<Line<'static>> {
    let figure = widest(stats.iter().map(|(_, figure)| figure));
    let label = widest(stats.iter().map(|(label, _)| label));
    let label = label.min(room.saturating_sub(figure + 2));
    let line = |(name, value): &(String, String)| {
        Line::from(vec![
            gutter(""),
            padded(name, label).dim(),
            "  ".into(),
            aligned(value, figure).into(),
        ])
    };
    stats.iter().map(line).collect()
}

/// One bar of the whole, in which each portion has its share. Without anything in any, it is bare.
fn whole(portions: &[Portion], room: usize) -> Line<'static> {
    let width = room.min(BAR);
    let values: Vec<u64> = portions.iter().map(|it| it.value).collect();
    let cells = apportion(&values, width as u64);
    let mut spans = vec![gutter("")];
    for (portion, cells) in portions.iter().zip(cells) {
        let cells = usize::try_from(cells).unwrap_or(width);
        let drawn = portion.glyph.to_string().repeat(cells);
        spans.push(Span::styled(drawn, colored(portion)));
    }
    if width_of(&spans) == usize::from(GUTTER) {
        spans.push("─".repeat(width).dim());
    }
    Line::from(spans)
}

/// What each part of the bar is, on as many lines as they need.
fn legend(portions: &[Portion], room: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = vec![gutter("")];
    for portion in portions {
        let Portion {
            name,
            glyph,
            figure,
            percent,
            ..
        } = portion;
        let text = format!(" {name} {figure} {percent}");
        let used = width_of(&spans) - usize::from(GUTTER);
        if used > 0 && used + 3 + 1 + text.width() > room {
            lines.push(Line::from(std::mem::replace(&mut spans, vec![gutter("")])));
        } else if used > 0 {
            spans.push("   ".into());
        }
        spans.push(Span::styled(glyph.to_string(), colored(portion)));
        spans.push(text.into());
    }
    lines.push(Line::from(spans));
    lines
}

/// Renders a braille line chart into an off-screen buffer so it scrolls cleanly inside `Figures`.
fn chart(data: &Chart, room: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![
        gutter(""),
        Span::raw(truncate(&data.title, room)).bold(),
    ])];
    let width = u16::try_from(room.min(BAR)).unwrap_or(u16::MAX);
    if width > 0 {
        let points: Vec<Vec<(f64, f64)>> = data
            .series
            .iter()
            .map(|series| {
                series
                    .values
                    .iter()
                    .enumerate()
                    .map(|(i, value)| (i as f64, *value as f64))
                    .collect()
            })
            .collect();
        let datasets: Vec<Dataset<'_>> = data
            .series
            .iter()
            .zip(&points)
            .map(|(series, coords)| {
                Dataset::default()
                    .marker(symbols::Marker::Braille)
                    .graph_type(GraphType::Line)
                    .style(color_style(series.color))
                    .data(coords)
            })
            .collect();
        let x_max = data.buckets.saturating_sub(1).max(1) as f64;
        let x_labels: Vec<Line<'_>> = data
            .x_labels
            .iter()
            .map(|label| Line::from(label.as_str()).dim())
            .collect();
        let y_labels: Vec<Line<'_>> = data
            .y_labels
            .iter()
            .map(|label| Line::from(label.as_str()).dim())
            .collect();
        let widget = RatatuiChart::new(datasets)
            .x_axis(
                Axis::default()
                    .bounds([0.0, x_max])
                    .labels(x_labels)
                    .labels_alignment(Alignment::Right)
                    .style(Style::new().dim()),
            )
            .y_axis(
                Axis::default()
                    .bounds([0.0, data.max_value as f64])
                    .labels(y_labels)
                    .labels_alignment(Alignment::Right)
                    .style(Style::new().dim()),
            )
            .legend_position(None);
        let area = Rect::new(0, 0, width, CHART_HEIGHT);
        let mut buffer = Buffer::empty(area);
        widget.render(area, &mut buffer);
        for y in 0..area.height {
            lines.push(buffer_row(&buffer, y, area.width));
        }
    }
    lines.extend(chart_legend(&data.series, room));
    lines
}

/// Copies one row of `buffer` into a `Line`, coalescing adjacent cells with identical styles.
fn buffer_row(buffer: &Buffer, y: u16, width: u16) -> Line<'static> {
    let mut spans = vec![gutter("")];
    let mut current: Option<(Style, String)> = None;
    for x in 0..width {
        let cell = &buffer[(x, y)];
        let style = cell.style();
        let symbol = cell.symbol();
        match &mut current {
            Some((prev, text)) if *prev == style => text.push_str(symbol),
            prev => {
                if let Some((prev_style, text)) = prev.take() {
                    spans.push(Span::styled(text, prev_style));
                }
                *prev = Some((style, symbol.to_owned()));
            }
        }
    }
    if let Some((style, text)) = current {
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// Legend under the chart, wrapped to `room` so it never hides data points on narrow screens.
fn chart_legend(series: &[Series], room: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = vec![gutter("")];
    for item in series {
        let text = format!(" {}", item.name);
        let used = width_of(&spans) - usize::from(GUTTER);
        if used > 0 && used + 3 + 1 + text.width() > room {
            lines.push(Line::from(std::mem::replace(&mut spans, vec![gutter("")])));
        } else if used > 0 {
            spans.push("   ".into());
        }
        spans.push(Span::styled("─", color_style(item.color)));
        spans.push(text.into());
    }
    lines.push(Line::from(spans));
    lines
}

/// Renders a breakdown table with aligned columns, tightening gaps and shrinking text columns to
/// stay readable in `room` columns.
fn breakdown_table(data: &Table, room: usize) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(vec![
        gutter(""),
        Span::raw(truncate(&data.title, room)).bold(),
    ])];
    if data.columns.is_empty() {
        return lines;
    }
    let headers: Vec<String> = data
        .columns
        .iter()
        .map(|col| {
            if col.sorted {
                format!("{} ▾", col.header)
            } else {
                col.header.clone()
            }
        })
        .collect();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.width()).collect();
    for row in &data.rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    let gaps = widths.len().saturating_sub(1);
    let total = |widths: &[usize], gap: usize| widths.iter().sum::<usize>() + gaps * gap;
    let gap = if total(&widths, 2) <= room { 2 } else { 1 };
    let mut overflow = total(&widths, gap).saturating_sub(room);
    // Shrink the widest text columns first so numeric figures stay readable.
    while overflow > 0 {
        let candidate = data
            .columns
            .iter()
            .enumerate()
            .filter(|(i, col)| !col.align_right && widths[*i] > 4)
            .max_by_key(|(i, _)| widths[*i])
            .map(|(i, _)| i);
        let Some(index) = candidate else {
            break;
        };
        widths[index] -= 1;
        overflow -= 1;
    }
    // If even right-aligned columns overflow an extremely narrow viewport, trim widest remaining.
    while overflow > 0 {
        let Some(index) = (0..widths.len())
            .filter(|i| widths[*i] > 1)
            .max_by_key(|i| widths[*i])
        else {
            break;
        };
        widths[index] -= 1;
        overflow -= 1;
    }
    let sep = " ".repeat(gap);
    let cell_text = |text: &str, width: usize, col: &Column| {
        if col.align_right {
            aligned(&truncate(text, width), width)
        } else {
            padded(text, width)
        }
    };

    let mut header_spans = vec![gutter("")];
    for (i, (header, col)) in headers.iter().zip(&data.columns).enumerate() {
        if i > 0 {
            header_spans.push(sep.clone().into());
        }
        let span = Span::raw(cell_text(header, widths[i], col));
        header_spans.push(if col.sorted { span.bold() } else { span.dim() });
    }
    lines.push(Line::from(header_spans));

    for row in &data.rows {
        let mut row_spans = vec![gutter("")];
        for (i, col) in data.columns.iter().enumerate() {
            if i > 0 {
                row_spans.push(sep.clone().into());
            }
            let text = row.get(i).map_or("", String::as_str);
            row_spans.push(cell_text(text, widths[i], col).into());
        }
        lines.push(Line::from(row_spans));
    }
    lines
}
