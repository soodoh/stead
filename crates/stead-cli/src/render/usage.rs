//! Draws the [`Figures`] of a tab that has them rather than rows: the Usage page's Cost & tokens.

use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::{GUTTER, gutter, width_of};
use crate::app::outline::{Block, Emphasis, Figures, Portion};
use crate::app::pages::cost::apportion;
use crate::text::{truncate, wrap};

/// The longest that a bar gets.
const BAR: usize = 60;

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
        }
    }
    lines
}

fn colored(portion: &Portion) -> Style {
    portion
        .color
        .map_or(Style::new(), |color| Style::new().fg(color))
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
