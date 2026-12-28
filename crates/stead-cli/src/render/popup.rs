//! Draws what lies over the shell, the popups and the note about the Option key, and says what a
//! click on it is on.

use ratatui::Frame;
use ratatui::layout::{Margin, Position, Rect, Size};
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use stead_protocol::layout::TabId;
use stead_protocol::terminal::TerminalId;
use unicode_width::UnicodeWidthStr;

use super::sidebar::status;
use super::{ACCENT, gutter, settings, spread};
use crate::app::{Choice, Hit, Mode, PickerKind, Popup, ViewState};
use crate::config::ProjectKey;
use crate::copy_mode;
use crate::keymap::{Action, Context};
use crate::quick_select;
use crate::text::{one_line, truncate, truncate_start, wrap};

const WIDTH: u16 = 76;
const TIP_WIDTH: u16 = 64;

/// The widest the help's column of keys gets.
const KEYS_WIDTH: usize = 24;

/// The help for `of` over `area`: its lines, and where its popup goes.
fn help_layout(view: &ViewState<'_>, of: Context, area: Rect) -> (Vec<Line<'static>>, Rect) {
    let lines = help(view, of, area.width.min(WIDTH).saturating_sub(2));
    let outer = frame_of(area, lines.len());
    (lines, outer)
}

/// Where a popup with `lines` lines inside goes, over `area`.
pub(super) fn frame_of(area: Rect, lines: usize) -> Rect {
    let width = area.width.min(WIDTH);
    // A line above it stays in sight, unless there is none to spare.
    let top = u16::from(area.height > 4);
    let height = u16::try_from(lines.saturating_add(2)).unwrap_or(u16::MAX);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + top,
        width,
        height: height.min(area.height - top),
    }
}

pub(super) fn inside(popup: Rect) -> Rect {
    popup.inner(Margin::new(1, 1))
}

pub(super) fn draw_frame(frame: &mut Frame<'_>, area: Rect, title: &str, footer: &str) {
    frame.render_widget(Clear, area);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(ratatui::style::Style::new().fg(ACCENT))
        .title(format!(" {title} ").bold())
        .title_bottom(format!(" {footer} ").dim());
    frame.render_widget(block, area);
}

/// Draws the open popup over `area`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, popup: &Popup, area: Rect) {
    match popup {
        Popup::Help { of, scroll } => {
            let (lines, outer) = help_layout(view, *of, area);
            let inner = inside(outer);
            let last = lines.len().saturating_sub(inner.height.into());
            let scroll = (*scroll).min(last);
            let footer = if scroll < last {
                "↓ more · Esc closes"
            } else {
                "Esc closes"
            };
            draw_frame(frame, outer, "Keys", footer);
            let lines: Vec<_> = lines.into_iter().skip(scroll).collect();
            frame.render_widget(Paragraph::new(lines), inner);
        }
        Popup::Picker {
            kind,
            query,
            selected,
        } => {
            let picker = Picker::new(view, *kind, query, selected.as_ref(), area);
            let title = match kind {
                PickerKind::Threads => "Threads",
                PickerKind::Projects => "Projects",
                PickerKind::Commands => "Command Palette",
            };
            draw_frame(frame, picker.outer, title, "Enter opens · Esc closes");
            let inner = inside(picker.outer);
            let room = usize::from(inner.width).saturating_sub(3);
            // The end of a long query is what is being typed.
            let query = truncate_start(query, room);
            let mut lines = vec![
                Line::from(vec![gutter("›").fg(ACCENT), query.clone().into()]),
                Line::default(),
            ];
            if picker.choices.is_empty() {
                lines.push(Line::from("  No match").dim());
            }
            let rows = picker.choices.iter().enumerate().skip(picker.first);
            lines.extend(rows.map(|(at, choice)| row(view, choice, at == picker.at, inner.width)));
            frame.render_widget(Paragraph::new(lines), inner);
            if !inner.is_empty() {
                let column = u16::try_from(query.width()).unwrap_or(u16::MAX);
                frame.set_cursor_position(Position {
                    x: inner.x.saturating_add(2).saturating_add(column),
                    y: inner.y,
                });
            }
        }
        Popup::Filters { at } => {
            let filters = FiltersPopup::new(view, *at, area);
            let footer = footer(view, "toggles", "closes");
            draw_frame(frame, filters.outer, "Filters", &footer);
            let lines = filters.lines.into_iter().skip(filters.first);
            let lines: Vec<_> = lines.map(|(line, _)| line).collect();
            frame.render_widget(Paragraph::new(lines), inside(filters.outer));
        }
        Popup::Form(form) => settings::draw_form(frame, view, form, area),
        Popup::ConversationSettings => settings::draw_conversation(frame, view, area),
        Popup::ClosePane(terminal) => {
            let lines = close_question(view, terminal);
            draw_question(frame, view, area, "Close the Pane?", lines);
        }
        Popup::CloseTab(tab) => {
            let lines = close_tab_question(view, tab);
            draw_question(frame, view, area, "Close the Tab?", lines);
        }
        Popup::RenameTab { name, .. } => {
            let outer = frame_of(area, 1);
            let footer = footer(view, "renames it", "keeps it");
            draw_frame(frame, outer, "Rename the Tab", &footer);
            let inner = inside(outer);
            // The end of a long name is what is being typed.
            let room = usize::from(inner.width).saturating_sub(3);
            let name = truncate_start(name, room);
            let line = Line::from(vec![gutter("›").fg(ACCENT), name.clone().into()]);
            frame.render_widget(Paragraph::new(line), inner);
            if !inner.is_empty() {
                let column = u16::try_from(name.width()).unwrap_or(u16::MAX);
                frame.set_cursor_position(Position {
                    x: inner.x.saturating_add(2).saturating_add(column),
                    y: inner.y,
                });
            }
        }
    }
}

/// Draws a question that is answered with yes or no.
fn draw_question(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    area: Rect,
    title: &str,
    lines: Vec<Line<'static>>,
) {
    let outer = frame_of(area, lines.len());
    let footer = footer(view, "closes it", "keeps it");
    draw_frame(frame, outer, title, &footer);
    frame.render_widget(Paragraph::new(lines), inside(outer));
}

/// The keys that choose in a popup and that close it, each with what that does there.
pub(super) fn footer(view: &ViewState<'_>, open: &str, close: &str) -> String {
    let keys = [(Action::Open, open), (Action::Close, close)];
    let keys = keys.into_iter().filter_map(|(action, does)| {
        let key = view.loaded.keymap.key_for(Context::Popup, action)?;
        Some(format!("{key} {does}"))
    });
    keys.collect::<Vec<_>>().join(" · ")
}

/// What ends if the Pane of this Terminal closes.
fn close_question(view: &ViewState<'_>, terminal: &TerminalId) -> Vec<Line<'static>> {
    vec![
        running_line(view, terminal),
        Line::from(" Closing the Pane ends it."),
    ]
}

/// What ends if this Tab closes.
fn close_tab_question(view: &ViewState<'_>, tab: &TabId) -> Vec<Line<'static>> {
    match view.running_in(tab)[..] {
        [terminal] => vec![
            running_line(view, terminal),
            Line::from(" Closing the Tab ends it."),
        ],
        // They may have ended since it was asked.
        [] => vec![Line::from(" Closing the Tab ends its Terminals.")],
        ref programs => vec![
            Line::from(format!(" {} programs are running in it.", programs.len())),
            Line::from(" Closing the Tab ends them."),
        ],
    }
}

/// Says which program runs in a Terminal.
fn running_line(view: &ViewState<'_>, terminal: &TerminalId) -> Line<'static> {
    let record = view.index.terminal(terminal);
    let program = record.and_then(|record| record.foreground_program.as_ref());
    // A command's program can pass for its shell.
    let name = program.filter(|program| !program.is_shell);
    let name = name.map_or("A program".to_owned(), |program| one_line(&program.name));
    let name = truncate(&name, 40);
    Line::from(vec![" ".into(), name.bold(), " is running in it.".into()])
}

/// What a click at `at` is on, with `popup` open over `area`.
pub(super) fn hit(view: &ViewState<'_>, popup: &Popup, area: Rect, at: Position) -> Hit {
    let outer = match popup {
        Popup::Help { of, .. } => help_layout(view, *of, area).1,
        Popup::Picker {
            kind,
            query,
            selected,
        } => {
            let mut picker = Picker::new(view, *kind, query, selected.as_ref(), area);
            let inner = inside(picker.outer);
            // The query and the line under it come before the rows.
            let rows = inner.y.saturating_add(2);
            if inner.contains(at) && at.y >= rows {
                let row = picker.first + usize::from(at.y - rows);
                if row < picker.choices.len() {
                    return Hit::Choice(picker.choices.swap_remove(row));
                }
            }
            picker.outer
        }
        Popup::Filters { at: selected } => {
            let filters = FiltersPopup::new(view, *selected, area);
            let inner = inside(filters.outer);
            if inner.contains(at) {
                let line = filters.first + usize::from(at.y - inner.y);
                if let Some((_, Some(option))) = filters.lines.get(line) {
                    return Hit::FilterOption(*option);
                }
            }
            filters.outer
        }
        Popup::Form(form) => {
            let (outer, cell) = settings::form_at(form, area, at);
            if let Some(cell) = cell {
                return Hit::FormCell(cell);
            }
            outer
        }
        Popup::ConversationSettings => {
            let (outer, part) = settings::conversation_at(view, area, at);
            if let Some(part) = part {
                return Hit::ConversationSetting(part, at.y);
            }
            outer
        }
        Popup::ClosePane(terminal) => frame_of(area, close_question(view, terminal).len()),
        Popup::CloseTab(tab) => frame_of(area, close_tab_question(view, tab).len()),
        Popup::RenameTab { .. } => frame_of(area, 1),
    };
    if outer.contains(at) {
        Hit::Popup
    } else {
        Hit::OutsidePopup
    }
}

/// How far the help for `of` scrolls on a screen of this size, over `area`.
pub(super) fn help_max_scroll(view: &ViewState<'_>, of: Context, area: Rect) -> usize {
    let (lines, outer) = help_layout(view, of, area);
    lines.len().saturating_sub(inside(outer).height.into())
}

/// The keys that work in `of`, as lines `width` wide.
fn help(view: &ViewState<'_>, of: Context, width: u16) -> Vec<Line<'static>> {
    // Steady can't restart an ephemeral Terminal, which a popup's is.
    let restart = view
        .terminal_popup
        .map(|_| Action::RestartTerminal.description());
    let groups = view.loaded.keymap.help(of).into_iter();
    let groups = groups.map(|mut group| {
        let entries = &mut group.entries;
        entries.retain(|entry| Some(&entry.description) != restart.as_ref());
        (group.context.to_string(), group.entries)
    });
    let own = view.line_mode().map(|mode| match mode {
        Mode::Copy(_) => ("copy mode".to_owned(), copy_mode::help()),
        Mode::QuickSelect(_) => ("quick select".to_owned(), quick_select::help()),
    });
    let groups: Vec<_> = own.into_iter().chain(groups).collect();
    let entries = groups.iter().flat_map(|(_, entries)| entries);
    let keys_width = entries
        .map(|entry| entry.keys.join(", ").width())
        .max()
        .unwrap_or_default()
        .min(KEYS_WIDTH)
        .min(usize::from(width) / 3);
    let mut lines = Vec::new();
    for (name, entries) in groups {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::from(format!(" {name}")).bold());
        for entry in entries {
            let keys = truncate(&entry.keys.join(", "), keys_width);
            let pad = " ".repeat(keys_width - keys.width());
            let room = usize::from(width).saturating_sub(keys_width + 3);
            lines.push(Line::from(vec![
                " ".into(),
                keys.fg(ACCENT),
                format!("{pad}  ").into(),
                truncate(&one_line(&entry.description), room).into(),
            ]));
        }
    }
    lines
}

/// Where a picker goes, and which of its rows show.
struct Picker {
    outer: Rect,
    choices: Vec<Choice>,
    /// The selected one.
    at: usize,
    /// The first one that shows.
    first: usize,
}

impl Picker {
    fn new(
        view: &ViewState<'_>,
        kind: PickerKind,
        query: &str,
        selected: Option<&Choice>,
        area: Rect,
    ) -> Self {
        let choices = view.choices(kind, query);
        let at = ViewState::chosen(&choices, selected);
        // The query, the line under it, and the rows or what says that there are none.
        let outer = frame_of(area, choices.len().max(1) + 2);
        let room = usize::from(inside(outer).height.saturating_sub(2));
        let first = (at + 1).saturating_sub(room);
        Self {
            outer,
            choices,
            at,
            first,
        }
    }
}

/// The popup with a page's filters.
struct FiltersPopup {
    outer: Rect,
    /// Its lines, with the option that each one shows.
    lines: Vec<(Line<'static>, Option<usize>)>,
    /// The first line that shows.
    first: usize,
}

impl FiltersPopup {
    /// The popup over `area`, with the option at `selected` selected.
    fn new(view: &ViewState<'_>, selected: usize, area: Rect) -> Self {
        let (offered, filters) = view.offered_filters();
        let mut lines: Vec<(Line<'static>, Option<usize>)> = Vec::new();
        let mut selected_line = 0;
        let mut at = 0;
        for filter in &offered {
            if !lines.is_empty() {
                lines.push((Line::default(), None));
            }
            let title = one_line(&filter.title);
            lines.push((Line::from(format!(" {title}")).bold(), None));
            for option in &filter.options {
                let sign = match (filter.takes_many, filter.is_chosen(&filters, &option.name)) {
                    (true, true) => "[x] ",
                    (true, false) => "[ ] ",
                    (false, true) => "(•) ",
                    (false, false) => "( ) ",
                };
                let is_selected = at == selected;
                if is_selected {
                    selected_line = lines.len();
                }
                let line = vec![
                    mark(is_selected),
                    sign.into(),
                    one_line(&option.title).into(),
                ];
                let line = spread(line, Vec::new(), area.width.min(WIDTH).saturating_sub(2));
                let line = if is_selected { line.reversed() } else { line };
                lines.push((line, Some(at)));
                at += 1;
            }
        }
        let outer = frame_of(area, lines.len());
        let height = usize::from(inside(outer).height);
        // The first filter's name shows with its first option.
        let first = if selected == 0 {
            0
        } else {
            (selected_line + 1).saturating_sub(height)
        };
        Self {
            outer,
            lines,
            first,
        }
    }
}

/// What a row that can be selected starts with.
pub(super) fn mark(is_selected: bool) -> Span<'static> {
    if is_selected {
        gutter("›").fg(ACCENT).bold()
    } else {
        gutter("")
    }
}

fn row(view: &ViewState<'_>, choice: &Choice, is_selected: bool, width: u16) -> Line<'static> {
    let (name, right) = match choice {
        Choice::Thread(id) => {
            let thread = view.index.thread(id);
            let name = thread.map_or("", |thread| thread.name()).to_owned();
            let right = thread.map_or_else(String::new, |thread| {
                let word = if view.is_draft(id, thread) {
                    "Draft"
                } else {
                    status(view.activity(id, thread)).1
                };
                let project = view.index.project_id(thread);
                match project.filter(|_| view.project == Some(&ProjectKey::All)) {
                    Some(project) => format!("{word} · {}", view.index.project_name(project)),
                    None => word.to_owned(),
                }
            });
            (name, right)
        }
        Choice::Project(id) => (
            view.index.project_name(id),
            view.index.project_path(id).unwrap_or_default(),
        ),
        Choice::Page(route) => (route.title(), "page".to_owned()),
    };
    let right = truncate(&one_line(&right), usize::from(width) / 2);
    let right = Span::raw(format!(" {right} ")).dim();
    let line = spread(
        vec![mark(is_selected), one_line(&name).into()],
        vec![right],
        width,
    );
    if is_selected { line.reversed() } else { line }
}

/// Where the note about the Option key goes on a screen of this size: under the header, at the
/// right.
pub(super) fn tip_area(text: &str, size: Size) -> Rect {
    let width = size.width.min(TIP_WIDTH);
    let lines = wrap(text, usize::from(width.saturating_sub(4)).max(1)).len();
    let height = u16::try_from(lines.saturating_add(2)).unwrap_or(u16::MAX);
    let top = 2.min(size.height);
    Rect {
        x: size.width - width,
        y: top,
        width,
        // The bottom bar stays in sight.
        height: height.min((size.height - top).saturating_sub(1)),
    }
}

pub(super) fn draw_tip(frame: &mut Frame<'_>, text: &str) {
    let area = tip_area(text, frame.area().as_size());
    if area.is_empty() {
        return;
    }
    draw_frame(frame, area, "Tip", "click to dismiss");
    let inner = area.inner(Margin::new(2, 1));
    let lines = wrap(text, usize::from(inner.width).max(1));
    let lines: Vec<Line<'_>> = lines.into_iter().map(Line::from).collect();
    frame.render_widget(Paragraph::new(lines), inner);
}
