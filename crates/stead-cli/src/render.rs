//! Draws the TUI: the conversation, over the composer, over a one-line status. Everything
//! here is a pure function of the [`ViewState`] and the size.

pub(crate) mod conversation;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::{ConnectionState, ThreadStatus, ViewState};
use crate::composer::Composer;
use crate::text::{one_line, truncate};

/// The column that marks what a block of text is, and the space after it.
const GUTTER: u16 = 2;

/// What the status line shows while a Turn runs, one after the other.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Where everything goes.
struct Areas {
    conversation: Rect,
    /// The line above the composer.
    rule: Rect,
    composer: Rect,
    status: Rect,
}

impl Areas {
    fn new(composer: &Composer, area: Rect) -> Self {
        let rows = composer.rows(composer_width(area)).rows.len();
        // The composer grows to a third of the screen, then scrolls.
        let composer = u16::try_from(rows)
            .unwrap_or(u16::MAX)
            .min((area.height / 3).max(1));
        let [conversation, rule, composer, status] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(composer),
            Constraint::Length(1),
        ])
        .areas(area);
        Self {
            conversation,
            rule,
            composer,
            status,
        }
    }
}

fn composer_width(area: Rect) -> usize {
    // After a full row, the cursor needs a column too.
    area.width.saturating_sub(GUTTER + 1).into()
}

/// How big the conversation is on a screen of this size.
pub(crate) fn conversation_size(composer: &Composer, size: Size) -> Size {
    let area = Rect::from((Position::ORIGIN, size));
    Areas::new(composer, area).conversation.as_size()
}

/// Draws the whole screen.
pub fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>) {
    let areas = Areas::new(view.composer, frame.area());
    draw_conversation(frame, view, areas.conversation);
    let rule = "─".repeat(areas.rule.width.into());
    frame.render_widget(Line::from(rule).dim(), areas.rule);
    draw_composer(frame, view.composer, areas.composer);
    draw_status(frame, view, areas.status);
}

fn draw_conversation(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let height = usize::from(area.height);
    let mut lines = conversation::tail(view.items, area.width, view.scroll + height);
    let end = lines.len().saturating_sub(view.scroll).max(height);
    lines.truncate(end);
    lines.drain(..lines.len().saturating_sub(height));
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_composer(frame: &mut Frame<'_>, composer: &Composer, area: Rect) {
    if area.is_empty() {
        return;
    }
    let shown = composer.rows(composer_width(area));
    let height = usize::from(area.height);
    let first = (shown.cursor_row + 1).saturating_sub(height);
    let rows = shown.rows.into_iter().enumerate();
    let lines: Vec<Line<'_>> = rows
        .skip(first)
        .take(height)
        .map(|(at, row)| {
            Line::from(vec![
                gutter(if at == 0 { "›" } else { "" }).cyan(),
                row.into(),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
    let column = u16::try_from(shown.cursor_column).unwrap_or(u16::MAX);
    let row = u16::try_from(shown.cursor_row - first).unwrap_or(u16::MAX);
    frame.set_cursor_position(Position {
        x: area.x.saturating_add(GUTTER).saturating_add(column),
        y: area.y.saturating_add(row),
    });
}

/// `mark`, which is at most one column wide, as wide as the [`GUTTER`].
fn gutter(mark: &str) -> Span<'static> {
    Span::raw(format!("{mark:<width$}", width = usize::from(GUTTER)))
}

fn draw_status(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let connection = match view.connection {
        ConnectionState::Connecting => "connecting".yellow(),
        ConnectionState::Connected => "connected".green(),
        ConnectionState::Reconnecting => "reconnecting".yellow(),
    };
    let spinner = SPINNER[view.ticks % SPINNER.len()];
    let status = match view.status {
        ThreadStatus::Opening => "opening".to_owned(),
        ThreadStatus::Idle => "idle".to_owned(),
        ThreadStatus::Working => format!("{spinner} working"),
        ThreadStatus::Interrupting => format!("{spinner} interrupting"),
    };
    let mut spans = vec![connection, " · ".dim(), status.into()];
    if view.sending > 0 && view.connection != ConnectionState::Connected {
        spans.extend([" · ".dim(), format!("{} sending", view.sending).yellow()]);
    }
    let hint = match (view.scroll, view.status) {
        (1.., _) => "↓ more below",
        (_, ThreadStatus::Working) => "C-c interrupt",
        _ => "C-c quit",
    };
    spans.push(" · ".dim());
    let used: usize = spans.iter().map(Span::width).sum();
    // The hint, with a space on each side, goes at the right.
    let left = usize::from(area.width).saturating_sub(used + Span::raw(hint).width() + 1);
    let (text, style) = match view.notice {
        Some(notice) => (notice, Style::new().red()),
        None => (view.name, Style::new().dim()),
    };
    let text = truncate(&one_line(text), left);
    let gap = left - Span::raw(text.as_str()).width() + 1;
    spans.extend([
        Span::styled(text, style),
        " ".repeat(gap).into(),
        hint.dim(),
    ]);
    frame.render_widget(Line::from(spans), area);
}
