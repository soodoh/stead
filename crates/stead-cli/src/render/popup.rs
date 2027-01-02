//! Draws what lies over the shell, the popups and the note about the Option key, and says what a
//! click on it is on.

use ratatui::Frame;
use ratatui::layout::{Margin, Position, Rect, Size};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use stead_protocol::layout::TabId;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::Origin;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::running_work;
use super::sidebar::{state_of, status};
use super::{ACCENT, gutter, settings, spread};
use crate::app::{
    ArchiveConfirm, Choice, CloseAction, CloseThreadDialog, CloseWarnings, DeleteConfirm, Hit,
    Mode, PaletteFilter, PickerKind, Popup, REWIND_MODES, Recalled, Rewinding, ViewState,
    WorkQuestion, WorkspaceChoice, WorkspaceInputKind, idle_running, item_kind_label, origin_label,
    parse_file_query,
};
use crate::config::ProjectKey;
use crate::copy_mode;
use crate::keymap::{Action, Context};
use crate::quick_select;
use crate::text::{matches_of, one_line, truncate, truncate_start, wrap};

const WIDTH: u16 = 76;
const TIP_WIDTH: u16 = 64;

/// The widest the help's column of keys gets.
const KEYS_WIDTH: usize = 24;

/// The help for `of` over `area`: its lines, and where its popup goes.
fn help_layout(view: &ViewState<'_>, of: Context, area: Rect) -> (Vec<Line<'static>>, Rect) {
    let lines = help(view, of, area);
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
                PickerKind::Threads => match view.picker_environment {
                    Some(env) => format!("Threads ({env})"),
                    None => "Threads".to_owned(),
                },
                PickerKind::Projects => "Projects".to_owned(),
                PickerKind::NewThread => "New thread".to_owned(),
                PickerKind::Environments => "Environment".to_owned(),
                PickerKind::Workspaces => "Workspace".to_owned(),
                PickerKind::Models => {
                    let profile = view
                        .open_thread_record()
                        .map(|(_, thread)| thread.profile.as_str())
                        .filter(|p| !p.is_empty())
                        .unwrap_or("default");
                    format!("Models ({profile})")
                }
                PickerKind::Commands => "Command Palette".to_owned(),
                PickerKind::Files => "Files".to_owned(),
                PickerKind::Profiles => "Switch profile".to_owned(),
                PickerKind::OpenableFiles => "Open file".to_owned(),
                PickerKind::Attach => "Attach file".to_owned(),
            };
            let footer_text = if *kind == PickerKind::Files {
                "Enter edits · file:line · Esc closes"
            } else if *kind == PickerKind::Profiles {
                "Enter switches · Esc closes"
            } else if *kind == PickerKind::OpenableFiles && view.is_ssh {
                "Enter copies path · Esc closes"
            } else if *kind == PickerKind::Attach {
                "Tab completes · Enter attaches · Esc closes"
            } else if *kind == PickerKind::Models {
                "Enter picks · type any model · Esc closes"
            } else if *kind == PickerKind::Workspaces {
                "Enter chooses · Esc closes"
            } else if *kind == PickerKind::NewThread {
                if view.is_new_thread_picker_waiting() {
                    "Esc closes (continues)"
                } else {
                    "Enter starts · path or URL · Esc closes"
                }
            } else if picker.is_search {
                "Enter opens · Tab filters · Esc closes"
            } else {
                "Enter opens · Esc closes"
            };
            draw_frame(frame, picker.outer, &title, footer_text);
            let inner = inside(picker.outer);
            let room = usize::from(inner.width).saturating_sub(3);
            // The end of a long query is what is being typed.
            let shown_query = truncate_start(query, room);
            let mut lines = vec![Line::from(vec![
                gutter("›").fg(ACCENT),
                shown_query.clone().into(),
            ])];
            if picker.is_search {
                lines.push(filter_bar(view, query, inner.width).line);
            } else if !picker.status_lines.is_empty() {
                lines.extend(picker.status_lines);
            }
            lines.push(Line::default());
            if picker.choices.is_empty() {
                lines.extend(picker.empty_lines);
            } else {
                let search_query = picker
                    .is_search
                    .then(|| view.command_palette.parse_search(query, view.index).query);
                let file_line = (*kind == PickerKind::Files)
                    .then(|| parse_file_query(query).1)
                    .flatten();
                let rows = picker
                    .choices
                    .iter()
                    .enumerate()
                    .skip(picker.first)
                    .take(picker.visible_items);
                for (at, choice) in rows {
                    lines.extend(row_lines(
                        view,
                        choice,
                        at == picker.at,
                        inner.width,
                        search_query.as_deref(),
                        file_line,
                    ));
                }
                if picker.is_search && view.command_palette.search.truncated {
                    lines.push(Line::from("  More matches; narrow query or filters").dim());
                } else if *kind == PickerKind::Files && view.command_palette.files.truncated {
                    lines.push(Line::from("  More files; narrow your query").dim());
                }
            }
            frame.render_widget(Paragraph::new(lines), inner);
            if !inner.is_empty() {
                let column = u16::try_from(shown_query.width()).unwrap_or(u16::MAX);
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
            draw_rename(frame, view, area, "Rename the Tab", "renames it", name);
        }
        Popup::RenameThread { title, .. } => {
            draw_rename(frame, view, area, "Rename the Thread", "renames it", title);
        }
        Popup::WorkspaceInput { kind, value } => {
            let (title, hint, confirm) = match kind {
                WorkspaceInputKind::NewWorktreeBase => (
                    "New worktree base ref",
                    "Leave empty for default branch",
                    "creates it",
                ),
                WorkspaceInputKind::ExistingWorktreePath => (
                    "Existing worktree path",
                    "Absolute path on the Environment",
                    "uses it",
                ),
            };
            draw_prompt_input(frame, view, area, title, hint, confirm, value);
        }
        Popup::CloseThread(dialog) => {
            let lines = close_thread_lines(dialog, area);
            let outer = frame_of(area, lines.len());
            let footer = "Enter chooses · a archives · d deletes · Esc keeps it";
            draw_frame(frame, outer, "Close the Thread?", footer);
            frame.render_widget(Paragraph::new(lines), inside(outer));
        }
        Popup::ConfirmArchive(confirm) => {
            let lines = archive_confirm_lines(confirm, area);
            let outer = frame_of(area, lines.len());
            let footer = "Enter/y archives · n/Esc keeps it";
            draw_frame(frame, outer, "Archive the Thread?", footer);
            frame.render_widget(Paragraph::new(lines), inside(outer));
        }
        Popup::ConfirmDelete(confirm) => {
            let (lines, _) = delete_confirm_lines(confirm, area);
            let outer = frame_of(area, lines.len());
            let footer = if confirm.worktree_path.is_some() {
                "Enter/y deletes · Space Worktree · n/Esc keeps it"
            } else {
                "Enter/y deletes · n/Esc keeps it"
            };
            draw_frame(frame, outer, "Delete the Thread permanently?", footer);
            frame.render_widget(Paragraph::new(lines), inside(outer));
        }
        Popup::Rewind(rewinding) => {
            let outer = frame_of(area, rewind_lines(rewinding, area).len());
            let title = if rewinding.edit.is_some() {
                "Edit from here"
            } else {
                "Rewind to here"
            };
            let footer = footer(view, "rewinds", "keeps it");
            draw_frame(frame, outer, title, &footer);
            let lines = rewind_lines(rewinding, area);
            frame.render_widget(Paragraph::new(lines), inside(outer));
        }
        Popup::ThreadOptions(state) => super::thread_options::draw(frame, view, state, area),
        Popup::RunningWork(list) => running_work::draw(frame, view, list, area),
        Popup::WorkQuestion(question) => {
            let lines = work_question_lines(question, area);
            let outer = frame_of(area, lines.len());
            let footer = footer(view, "chooses", "cancels");
            draw_frame(frame, outer, question.title, &footer);
            frame.render_widget(Paragraph::new(lines), inside(outer));
        }
    }
}

/// What the question about the Background work says over `area`, whose last lines are its choices.
fn work_question_lines(question: &WorkQuestion, area: Rect) -> Vec<Line<'static>> {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(2);
    // The frame, the line above and the choices take theirs.
    let fits = usize::from(area.height).saturating_sub(question.choices.len() + 4);
    let mut lines = vec![Line::from(" Background work is running:")];
    lines.extend(running_work::listed(&question.work, room, fits));
    for (at, (name, _)) in question.choices.iter().enumerate() {
        lines.push(if at == question.at {
            Line::from(vec![gutter("›").fg(ACCENT), name.bold()])
        } else {
            Line::from(vec![gutter(""), (*name).into()])
        });
    }
    lines
}

/// What the popup before a Rewind says over `area`, whose last lines are its choices.
fn rewind_lines(rewinding: &Rewinding, area: Rect) -> Vec<Line<'static>> {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(4).max(1);
    let mut lines = Vec::new();
    let said = |text: &str, style: Style| {
        let rows = wrap(&one_line(text), room).into_iter();
        rows.map(move |row| Line::from(vec![" ".into(), Span::styled(row, style)]))
    };
    if let Some(refusal) = &rewinding.refusal {
        lines.extend(said(refusal, Style::new().red()));
    }
    if rewinding
        .edit
        .as_ref()
        .is_some_and(Recalled::replaces_something)
    {
        lines.extend(said(
            "Replaces what is in the composer.",
            Style::new().yellow(),
        ));
    }
    let choices = REWIND_MODES.iter().enumerate().map(|(at, (_, name))| {
        if at == rewinding.at {
            Line::from(vec![gutter("›").fg(ACCENT), name.bold()])
        } else {
            Line::from(vec![gutter(""), (*name).into()])
        }
    });
    lines.extend(choices);
    lines
}

/// Draws a single-line rename prompt with the cursor at the end of `value`.
fn draw_rename(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    area: Rect,
    title: &str,
    confirm: &str,
    value: &str,
) {
    let outer = frame_of(area, 1);
    let footer = footer(view, confirm, "keeps it");
    draw_frame(frame, outer, title, &footer);
    let inner = inside(outer);
    // The end of a long name is what is being typed.
    let room = usize::from(inner.width).saturating_sub(3);
    let value = truncate_start(value, room);
    let line = Line::from(vec![gutter("›").fg(ACCENT), value.clone().into()]);
    frame.render_widget(Paragraph::new(line), inner);
    if !inner.is_empty() {
        let column = u16::try_from(value.width()).unwrap_or(u16::MAX);
        frame.set_cursor_position(Position {
            x: inner.x.saturating_add(2).saturating_add(column),
            y: inner.y,
        });
    }
}

/// Draws a single-line input prompt with a dim helper line above the input field.
fn draw_prompt_input(
    frame: &mut Frame<'_>,
    view: &ViewState<'_>,
    area: Rect,
    title: &str,
    hint: &str,
    confirm: &str,
    value: &str,
) {
    let outer = frame_of(area, 2);
    let footer = footer(view, confirm, "cancels");
    draw_frame(frame, outer, title, &footer);
    let inner = inside(outer);
    let room = usize::from(inner.width).saturating_sub(3);
    let value = truncate_start(value, room);
    let lines = vec![
        Line::from(format!(
            " {}",
            truncate(hint, usize::from(inner.width).saturating_sub(1))
        ))
        .dim(),
        Line::from(vec![gutter("›").fg(ACCENT), value.clone().into()]),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
    if inner.height >= 2 {
        let column = u16::try_from(value.width()).unwrap_or(u16::MAX);
        frame.set_cursor_position(Position {
            x: inner.x.saturating_add(2).saturating_add(column),
            y: inner.y.saturating_add(1),
        });
    }
}

fn wrapped_styled(text: &str, room: usize, style: Style) -> Vec<Line<'static>> {
    wrap(&one_line(text), room)
        .into_iter()
        .map(|row| Line::from(vec![" ".into(), Span::styled(row, style)]))
        .collect()
}

/// What the dialogs that close a Thread warn of over `area`, where `others` of their lines aren't
/// part of it.
fn warning_lines(warnings: &CloseWarnings, area: Rect, others: usize) -> Vec<Line<'static>> {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(4).max(1);
    let said = |warning: String| wrapped_styled(&warning, room, Style::new().yellow());
    let mut lines: Vec<_> = warnings.before_work().into_iter().flat_map(said).collect();
    let after: Vec<_> = warnings.after_work().into_iter().flat_map(said).collect();
    if !warnings.background_work.is_empty() {
        lines.extend(said("Background work that will stop:".to_owned()));
        // The frame takes two lines, and the line above the popup one.
        let taken = others + lines.len() + after.len() + 3;
        let fits = usize::from(area.height).saturating_sub(taken);
        let width = usize::from(area.width.min(WIDTH)).saturating_sub(2);
        lines.extend(running_work::listed(&warnings.background_work, width, fits));
    }
    lines.extend(after);
    lines
}

fn close_thread_lines(dialog: &CloseThreadDialog, area: Rect) -> Vec<Line<'static>> {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(4).max(1);
    let mut lines = wrapped_styled(&dialog.title, room, Style::new().bold());
    let others = lines.len() + CloseAction::ALL.len();
    lines.extend(warning_lines(&dialog.warnings, area, others));
    for action in CloseAction::ALL {
        let name = action.label();
        let line = if action == dialog.selected {
            Line::from(vec![gutter("›").fg(ACCENT), name.bold()])
        } else {
            Line::from(vec![gutter(""), name.into()])
        };
        lines.push(line);
    }
    lines
}

fn archive_confirm_lines(confirm: &ArchiveConfirm, area: Rect) -> Vec<Line<'static>> {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(4).max(1);
    let mut lines = wrapped_styled(&confirm.title, room, Style::new().bold());
    let told = wrapped_styled(
        "Archiving stops its Terminals and running work.",
        room,
        Style::new(),
    );
    let others = lines.len() + told.len();
    lines.extend(warning_lines(&confirm.warnings, area, others));
    lines.extend(told);
    lines
}

/// What the second confirmation of Delete says, and the first line of its checkbox, if it has one.
fn delete_confirm_lines(confirm: &DeleteConfirm, area: Rect) -> (Vec<Line<'static>>, usize) {
    let room = usize::from(area.width.min(WIDTH)).saturating_sub(4).max(1);
    let mut lines = wrapped_styled(&confirm.title, room, Style::new().bold());
    lines.extend(wrapped_styled(
        "This removes the Thread log permanently.",
        room,
        Style::new().red(),
    ));
    // The checkbox stays below the warnings, where it is clicked.
    let checkbox = confirm.worktree_path.as_ref().map(|path| {
        let check = if confirm.remove_worktree {
            "[x]"
        } else {
            "[ ]"
        };
        let label = format!("{check} Remove unused Worktree ({})", one_line(path));
        wrapped_styled(&label, room, Style::new())
    });
    let checkbox = checkbox.unwrap_or_default();
    let others = lines.len() + checkbox.len();
    lines.extend(warning_lines(&confirm.warnings, area, others));
    let first = lines.len();
    lines.extend(checkbox);
    (lines, first)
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
            if picker.is_search && at.y == inner.y.saturating_add(1) && inner.contains(at) {
                let bar = filter_bar(view, query, inner.width);
                let col = at.x.saturating_sub(inner.x);
                if let Some(chip) = bar
                    .chips
                    .into_iter()
                    .find(|chip| col >= chip.start && col < chip.end)
                {
                    return Hit::PaletteFilter(chip.filter);
                }
            }
            // The query, optional filter bar, and the blank line come before the rows.
            let rows = inner.y.saturating_add(picker.header_lines as u16);
            if inner.contains(at) && at.y >= rows {
                let offset = usize::from(at.y - rows) / picker.item_height;
                let row = picker.first + offset;
                if offset < picker.visible_items && row < picker.choices.len() {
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
        Popup::RenameTab { .. } | Popup::RenameThread { .. } => frame_of(area, 1),
        Popup::WorkspaceInput { .. } => frame_of(area, 2),
        Popup::CloseThread(dialog) => {
            let lines = close_thread_lines(dialog, area).len();
            let outer = frame_of(area, lines);
            let choices = inside(outer);
            let first = lines.saturating_sub(CloseAction::ALL.len());
            let row = usize::from(at.y.saturating_sub(choices.y));
            if choices.contains(at) && row >= first && row < lines {
                return Hit::CloseThread(CloseAction::ALL[row - first]);
            }
            outer
        }
        Popup::ConfirmArchive(confirm) => {
            frame_of(area, archive_confirm_lines(confirm, area).len())
        }
        Popup::ConfirmDelete(confirm) => {
            let (lines, first) = delete_confirm_lines(confirm, area);
            let outer = frame_of(area, lines.len());
            if confirm.worktree_path.is_some() {
                let inner = inside(outer);
                let row = usize::from(at.y.saturating_sub(inner.y));
                if inner.contains(at) && row >= first && row < lines.len() {
                    return Hit::DeleteWorktreeToggle;
                }
            }
            outer
        }
        Popup::Rewind(rewinding) => {
            let lines = rewind_lines(rewinding, area).len();
            let outer = frame_of(area, lines);
            let choices = inside(outer);
            let first = lines.saturating_sub(REWIND_MODES.len());
            let row = usize::from(at.y.saturating_sub(choices.y));
            if choices.contains(at) && row >= first && row < lines {
                return Hit::Rewind(row - first);
            }
            outer
        }
        Popup::ThreadOptions(state) => {
            let (outer, hit) = super::thread_options::hit(view, state, area, at);
            if let Some(hit) = hit {
                return Hit::ThreadOption(hit);
            }
            outer
        }
        Popup::WorkQuestion(question) => {
            let lines = work_question_lines(question, area).len();
            let outer = frame_of(area, lines);
            let choices = inside(outer);
            let first = lines.saturating_sub(question.choices.len());
            let row = usize::from(at.y.saturating_sub(choices.y));
            if choices.contains(at) && row >= first && row < lines {
                return Hit::WorkChoice(row - first);
            }
            outer
        }
        Popup::RunningWork(list) => {
            let (outer, entry) = running_work::hit(view, list, area, at);
            if let Some(entry) = entry {
                return Hit::Work(entry);
            }
            outer
        }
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

/// The keys that work in `of`, formatted for a popup over `area`.
fn help(view: &ViewState<'_>, of: Context, area: Rect) -> Vec<Line<'static>> {
    let width = area.width.min(WIDTH).saturating_sub(2);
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
    let own = view
        .line_mode()
        .map(|mode| match mode {
            Mode::Copy(_) => ("copy mode".to_owned(), copy_mode::help()),
            Mode::QuickSelect(_) => ("quick select".to_owned(), quick_select::help()),
        })
        .or_else(|| {
            let focused_approval = (of == Context::Conversation
                && view.tab_id().is_none()
                && view.full_screen.is_none()
                && view.terminal_popup.is_none()
                && view.has_open_approval())
            .then(|| {
                let size =
                    super::conversation_size(view, Size::new(area.width, view.screen_height));
                let shown = super::conversation::window(view, size);
                let cursor = super::conversation::cursor(view, &shown)?;
                (cursor.level == super::folding::Level::Item).then(|| cursor.item.clone())
            })
            .flatten();
            crate::app::dock_help_group(view, of, focused_approval.as_ref())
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
    /// Whether this picker is showing Thread search results.
    is_search: bool,
    /// Rows reserved above the items (query, optional filter bar, blank line).
    header_lines: usize,
    /// Height in lines of one item (2 for Thread search hits, 1 otherwise).
    item_height: usize,
    /// Optional status banner lines above choices (Models or New thread picker).
    status_lines: Vec<Line<'static>>,
    /// The selected one.
    at: usize,
    /// The first one that shows.
    first: usize,
    /// How many items fit at once.
    visible_items: usize,
    /// Wrapped status lines shown when `choices` is empty.
    empty_lines: Vec<Line<'static>>,
}

impl Picker {
    fn new(
        view: &ViewState<'_>,
        kind: PickerKind,
        query: &str,
        selected: Option<&Choice>,
        area: Rect,
    ) -> Self {
        let is_search = view.command_palette.is_thread_search(kind, query);
        let choices = view.choices(kind, query);
        let at = ViewState::chosen(&choices, selected);
        let inner_width = area.width.min(WIDTH).saturating_sub(2);
        let banner_lines = picker_status_lines(view, kind, inner_width);
        let header_lines = 1 + usize::from(is_search) + banner_lines.len() + 1;
        let item_height = if is_search { 2 } else { 1 };
        let empty_lines = if choices.is_empty() {
            status_lines(view, kind, is_search, query, inner_width)
        } else {
            Vec::new()
        };
        let has_more_line = usize::from(
            !choices.is_empty()
                && ((is_search && view.command_palette.search.truncated)
                    || (kind == PickerKind::Files && view.command_palette.files.truncated)),
        );
        let body_lines = if choices.is_empty() {
            empty_lines.len().max(1)
        } else {
            choices.len().saturating_mul(item_height) + has_more_line
        };
        let outer = frame_of(area, header_lines + body_lines);
        let room = usize::from(inside(outer).height).saturating_sub(header_lines + has_more_line);
        let visible_items = (room / item_height).max(1);
        let first = (at + 1).saturating_sub(visible_items);
        Self {
            outer,
            choices,
            is_search,
            header_lines,
            item_height,
            status_lines: banner_lines,
            at,
            first,
            visible_items,
            empty_lines,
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

fn file_status(view: &ViewState<'_>) -> String {
    if let Some(error) = &view.command_palette.files.error {
        return one_line(error);
    }
    if view.command_palette.files.loading {
        return "Searching…".to_owned();
    }
    "No matching files".to_owned()
}

fn search_status(view: &ViewState<'_>, query: &str) -> String {
    let parsed = view.command_palette.parse_search(query, view.index);
    if let Some(invalid) = parsed.invalid_filter {
        return invalid;
    }
    if let Some(error) = &view.command_palette.search.error {
        return one_line(error);
    }
    if parsed.query.is_empty() {
        return "Type to search matching Threads".to_owned();
    }
    if view.command_palette.search.loading {
        return "Searching…".to_owned();
    }
    "No match".to_owned()
}

fn project_label(view: &ViewState<'_>, project_id: &str) -> String {
    if view.index.has_project(project_id) && !view.index.is_by_directory() {
        view.index.project_name(project_id)
    } else {
        project_id.to_owned()
    }
}

struct FilterChipHit {
    filter: PaletteFilter,
    start: u16,
    end: u16,
}

struct FilterBar {
    line: Line<'static>,
    chips: Vec<FilterChipHit>,
}

fn filter_bar(view: &ViewState<'_>, query: &str, width: u16) -> FilterBar {
    let parsed = view.command_palette.parse_search(query, view.index);
    let compact = width < 68;
    let labels = [
        (
            PaletteFilter::Project,
            if compact { "Proj" } else { "Project" },
            parsed
                .filters
                .project_id
                .as_ref()
                .map(|id| project_label(view, id.as_str())),
        ),
        (
            PaletteFilter::Harness,
            if compact { "Harn" } else { "Harness" },
            parsed.filters.harness.clone(),
        ),
        (
            PaletteFilter::Kind,
            "Kind",
            (!parsed.filters.kinds.is_empty()).then(|| {
                parsed
                    .filters
                    .kinds
                    .iter()
                    .copied()
                    .map(item_kind_label)
                    .collect::<Vec<_>>()
                    .join(",")
            }),
        ),
        (
            PaletteFilter::Origin,
            if compact { "Orig" } else { "Origin" },
            parsed.filters.origin.map(|o| origin_label(o).to_owned()),
        ),
    ];

    let fixed_cols = 1
        + labels
            .iter()
            .map(|(_, label, _)| label.len() + 1)
            .sum::<usize>()
        + 3 * 3;
    let max_val = usize::from(width)
        .saturating_sub(fixed_cols)
        .checked_div(4)
        .unwrap_or(0)
        .clamp(1, 14);
    let mut spans = vec![Span::raw(" ")];
    let mut chips = Vec::new();
    let mut x: u16 = 1;
    for (index, (filter, label, active)) in labels.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" · ").dim());
            x = x.saturating_add(3);
        }
        let is_active = active.is_some();
        let is_focused = view.command_palette.focused_filter == Some(filter);
        let value = truncate(&one_line(active.as_deref().unwrap_or("all")), max_val);
        let text = format!("{label}:{value}");
        let chip_width = u16::try_from(text.width()).unwrap_or(u16::MAX);
        chips.push(FilterChipHit {
            filter,
            start: x,
            end: x.saturating_add(chip_width),
        });
        x = x.saturating_add(chip_width);

        let mut style = Style::new();
        if is_active {
            style = style.fg(ACCENT).add_modifier(Modifier::BOLD);
        } else {
            style = style.add_modifier(Modifier::DIM);
        }
        if is_focused {
            style = style.add_modifier(Modifier::REVERSED);
        }
        spans.push(Span::styled(text, style));
    }
    FilterBar {
        line: Line::from(spans),
        chips,
    }
}

fn styled_status_line(text: String, is_warning: bool) -> Line<'static> {
    let line = Line::from(format!(" {text}"));
    if is_warning {
        line.yellow()
    } else {
        line.dim()
    }
}

fn picker_status_lines(view: &ViewState<'_>, kind: PickerKind, width: u16) -> Vec<Line<'static>> {
    let room = usize::from(width).saturating_sub(2).max(1);
    match kind {
        PickerKind::Models => model_status(view)
            .map(|(status, is_warning)| {
                vec![styled_status_line(truncate(&status, room), is_warning)]
            })
            .unwrap_or_default(),
        PickerKind::NewThread => view
            .new_thread_picker_status()
            .map(|(status, is_warning)| {
                wrap(&status, room)
                    .into_iter()
                    .map(|row| styled_status_line(row, is_warning))
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn model_status(view: &ViewState<'_>) -> Option<(String, bool)> {
    let profile = view
        .open_thread_record()
        .map(|(_, thread)| thread.profile.as_str())
        .unwrap_or_default();
    match view.model_list_state(profile) {
        Some(state) if state.loading => Some(("Loading models…".to_owned(), false)),
        Some(state) if let Some(error) = &state.error => Some((one_line(error), true)),
        Some(state) if state.models.iter().any(|model| !model.hidden) => None,
        _ => Some(("No models listed; type a model id".to_owned(), false)),
    }
}

fn status_lines(
    view: &ViewState<'_>,
    kind: PickerKind,
    is_search: bool,
    query: &str,
    width: u16,
) -> Vec<Line<'static>> {
    let status = if kind == PickerKind::Files {
        file_status(view)
    } else if kind == PickerKind::Profiles {
        if view.settings.is_loading_harnesses() {
            "Loading profiles…".to_owned()
        } else if view.settings.has_no_enabled_profiles() {
            "No Harness profiles available".to_owned()
        } else {
            "No matching profiles".to_owned()
        }
    } else if kind == PickerKind::Attach {
        match &view.listing.entries {
            Err(why) => one_line(why),
            Ok(_) => "No such file".to_owned(),
        }
    } else if kind == PickerKind::NewThread {
        if query.trim().is_empty() {
            "No Projects yet — type a folder path or repo URL".to_owned()
        } else {
            "No match".to_owned()
        }
    } else if is_search {
        search_status(view, query)
    } else {
        "No match".to_owned()
    };
    let room = usize::from(width).saturating_sub(3).max(1);
    wrap(&status, room)
        .into_iter()
        .map(|line| Line::from(format!("  {line}")).dim())
        .collect()
}

/// Windows `snippet` to at most `width` columns, centered on the first case-insensitive match of
/// `query` (or the middle when Steady already trimmed the start with `…` and no literal match is
/// found), adding leading/trailing `…` only where text is trimmed.
fn snippet_window(snippet: &str, query: &str, width: usize) -> String {
    let text = one_line(snippet);
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text;
    }
    let needle = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let match_range = (!needle.is_empty())
        .then(|| matches_of(&text, &needle).into_iter().next())
        .flatten();

    let mut graphemes: Vec<(&str, usize, usize, usize)> = Vec::new();
    let mut total_cols = 0usize;
    for (byte_start, grapheme) in text.grapheme_indices(true) {
        let g_width = grapheme.width();
        graphemes.push((
            grapheme,
            byte_start,
            byte_start + grapheme.len(),
            total_cols,
        ));
        total_cols += g_width;
    }

    let center_range = if let Some(range) = match_range {
        let start_col = graphemes
            .iter()
            .find(|(_, _, end, _)| *end > range.start)
            .map_or(0, |(_, _, _, col)| *col);
        let end_col = graphemes
            .iter()
            .rev()
            .find(|(_, start, _, _)| *start < range.end)
            .map_or(total_cols, |(g, _, _, col)| *col + g.width());
        Some((start_col, end_col))
    } else if text.starts_with('…') {
        let mid = total_cols / 2;
        Some((mid, mid))
    } else {
        None
    };

    let Some((anchor_start, anchor_end)) = center_range else {
        return truncate(&text, width);
    };

    let anchor_width = anchor_end.saturating_sub(anchor_start);
    let inner_budget = width.saturating_sub(2);
    let desired_start = if anchor_width >= inner_budget {
        anchor_start
    } else {
        let center = (anchor_start + anchor_end) / 2;
        center.saturating_sub(width / 2)
    };
    let desired_start = desired_start.min(total_cols.saturating_sub(width.saturating_sub(1)));

    let mut start_idx = graphemes
        .iter()
        .position(|(_, _, _, col)| *col >= desired_start)
        .unwrap_or(graphemes.len());

    // If the slice reaches the end with room left over, pull `start_idx` back so we fill `width`.
    while start_idx > 0 {
        let prev_col = graphemes[start_idx - 1].3;
        let next_has_lead = start_idx - 1 > 0 && graphemes[start_idx - 1].0 != "…";
        let needed = total_cols.saturating_sub(prev_col) + usize::from(next_has_lead);
        if needed <= width {
            start_idx -= 1;
        } else {
            break;
        }
    }

    let has_lead = start_idx > 0 && graphemes.get(start_idx).is_some_and(|(g, ..)| *g != "…");
    let lead_cols = usize::from(has_lead);
    let start_byte = graphemes.get(start_idx).map_or(text.len(), |(_, b, ..)| *b);
    let start_col = graphemes
        .get(start_idx)
        .map_or(total_cols, |(_, _, _, col)| *col);

    // Decide whether the remainder fits without a trailing ellipsis.
    let remaining_cols = total_cols.saturating_sub(start_col);
    if lead_cols + remaining_cols <= width {
        let prefix = if has_lead { "…" } else { "" };
        return format!("{prefix}{}", &text[start_byte..]);
    }

    let mut end_idx = start_idx;
    let mut used = lead_cols;
    let mut end_byte = start_byte;
    while end_idx < graphemes.len() {
        let (g, _, b_end, _) = graphemes[end_idx];
        let is_last_ellipsis = end_idx + 1 == graphemes.len() && g == "…";
        let trail_reserve = usize::from(!is_last_ellipsis);
        if used + g.width() + trail_reserve > width {
            break;
        }
        used += g.width();
        end_byte = b_end;
        end_idx += 1;
    }

    let has_trail = end_idx < graphemes.len()
        && (end_idx == start_idx || graphemes[end_idx - 1].0 != "…")
        && !(has_lead && end_idx == start_idx);
    let prefix = if has_lead { "…" } else { "" };
    let suffix = if has_trail { "…" } else { "" };
    format!("{prefix}{}{suffix}", &text[start_byte..end_byte])
}

fn row_lines(
    view: &ViewState<'_>,
    choice: &Choice,
    is_selected: bool,
    width: u16,
    search_query: Option<&str>,
    file_line: Option<u32>,
) -> Vec<Line<'static>> {
    if let Choice::SearchHit(index) = choice
        && let Some(hit) = view.command_palette.search.items.get(*index)
    {
        let title = hit
            .thread_title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .or_else(|| view.index.thread(&hit.thread_id).map(|t| t.name()))
            .unwrap_or("Untitled thread");
        let mut meta = Vec::new();
        if hit.archived {
            meta.push("archived".to_owned());
        }
        if let Some(project_id) = &hit.project_id {
            meta.push(one_line(&project_label(view, project_id.as_str())));
        }
        if let Some(harness) = &hit.harness
            && !harness.trim().is_empty()
        {
            meta.push(one_line(harness));
        }
        meta.push(item_kind_label(hit.kind).to_owned());
        if hit.scope.is_some()
            && hit.kind != stead_protocol::request::SearchItemKind::SubagentPrompt
        {
            meta.push("subagent".to_owned());
        }
        if hit.origin != Origin::Live {
            meta.push(origin_label(hit.origin).to_owned());
        }
        let right = truncate(&meta.join(" · "), usize::from(width) * 2 / 3);
        let right = Span::raw(format!(" {right} ")).dim();
        let top = spread(
            vec![mark(is_selected), one_line(title).into()],
            vec![right],
            width,
        );
        let snippet_room = usize::from(width).saturating_sub(3);
        let snippet = snippet_window(&hit.snippet, search_query.unwrap_or(""), snippet_room);
        let bottom = spread(vec![gutter(""), snippet.dim()], Vec::new(), width);
        return if is_selected {
            vec![top.reversed(), bottom.reversed()]
        } else {
            vec![top, bottom]
        };
    }
    vec![row(view, choice, is_selected, width, file_line)]
}

fn row(
    view: &ViewState<'_>,
    choice: &Choice,
    is_selected: bool,
    width: u16,
    file_line: Option<u32>,
) -> Line<'static> {
    if let Choice::File(index) = choice {
        let path = view
            .command_palette
            .files
            .items
            .get(*index)
            .map_or("", |m| m.path.as_str());
        let right = file_line.map_or_else(String::new, |line| format!("line {line}"));
        let right_width = if right.is_empty() {
            0
        } else {
            right.width() + 2
        };
        let path_room = usize::from(width).saturating_sub(2 + right_width.max(1));
        let shown_path = truncate_start(&one_line(path), path_room);
        let right_span = if right.is_empty() {
            Vec::new()
        } else {
            vec![Span::raw(format!(" {right} ")).dim()]
        };
        let line = spread(
            vec![mark(is_selected), shown_path.into()],
            right_span,
            width,
        );
        return if is_selected { line.reversed() } else { line };
    }
    if let Choice::Project(id) | Choice::NewThreadProject(id) = choice {
        return project_row(view, id, is_selected, width);
    }
    if let Choice::NewThreadDirectory(path) = choice {
        let label = format!("Add {}", one_line(&crate::app::dir_label(path)));
        return new_thread_action_row(&label, path, is_selected, width, 4, true);
    }
    if let Choice::NewThreadClone { source, repo_name } = choice {
        let label = format!("Clone {}", one_line(repo_name));
        return new_thread_action_row(&label, source, is_selected, width, 6, false);
    }
    let (name, right) = match choice {
        Choice::Thread(id) => {
            let thread = view.index.thread(id);
            let name = thread.map_or("", |thread| thread.name()).to_owned();
            let right = thread.map_or_else(String::new, |thread| {
                let activity = view.activity(id, thread);
                let word = if view.is_draft(id, thread) {
                    "Draft"
                } else {
                    status(activity).1
                };
                let word = state_of(word, idle_running(activity, thread));
                let project = view.index.project_id(thread);
                match project.filter(|_| view.project == Some(&ProjectKey::All)) {
                    Some(project) => format!("{word} · {}", view.index.project_name(project)),
                    None => word,
                }
            });
            (name, right)
        }
        Choice::AllProjects => (
            crate::app::pages::projects::ALL_PROJECTS_NAME.to_owned(),
            "every project".to_owned(),
        ),
        Choice::Environment(env) => {
            let right = if env == view.environment {
                "current"
            } else {
                ""
            };
            (env.to_string(), right.to_owned())
        }
        Choice::Workspace(workspace) => match workspace {
            WorkspaceChoice::Checkout => {
                let path = view
                    .open_thread_record()
                    .and_then(|(_, t)| view.index.project_id(t))
                    .and_then(|pid| view.index.project_path(pid))
                    .unwrap_or_default();
                ("Checkout".to_owned(), path)
            }
            WorkspaceChoice::NewWorktree => {
                ("New worktree…".to_owned(), "from base ref".to_owned())
            }
            WorkspaceChoice::ExistingWorktree(path) => (
                format!("Worktree ({})", crate::app::dir_label(path)),
                path.clone(),
            ),
            WorkspaceChoice::ExistingWorktreePrompt => (
                "Existing worktree path…".to_owned(),
                "enter path".to_owned(),
            ),
        },
        Choice::Model(id) => {
            let current = view
                .open_thread_record()
                .and_then(|(_, t)| t.model.as_deref())
                .unwrap_or_default();
            if id.is_empty() {
                let right = match (view.default_model_id(), current.is_empty()) {
                    (Some(def), true) => format!("{def} · current"),
                    (Some(def), false) => def.to_owned(),
                    (None, true) => "current".to_owned(),
                    (None, false) => "harness default".to_owned(),
                };
                ("Default".to_owned(), right)
            } else {
                let info = view.model_info(id);
                let mut name = info.map_or_else(|| id.clone(), |info| info.name.clone());
                if info.is_some_and(|info| info.favorite) {
                    name = format!("★ {name}");
                }
                let mut tags = Vec::new();
                if info.is_some_and(|info| info.custom) {
                    tags.push("custom");
                }
                if id == current {
                    tags.push("current");
                }
                let right = if tags.is_empty() {
                    id.clone()
                } else {
                    format!("{id} · {}", tags.join(" · "))
                };
                (name, right)
            }
        }
        Choice::ModelCustom(id) => (format!("Use \"{id}\""), "custom".to_owned()),
        Choice::Page(route) => (route.title(), "page".to_owned()),
        Choice::Command(id) => match view.palette_commands.iter().find(|cmd| cmd.id == *id) {
            Some(cmd) => (
                cmd.title_for(view).to_owned(),
                cmd.key_hint(view).unwrap_or_else(|| "command".to_owned()),
            ),
            None => ((*id).to_owned(), "command".to_owned()),
        },
        Choice::Profile(slug) => {
            let current = view
                .open_thread()
                .and_then(|id| view.index.thread(id))
                .is_some_and(|t| t.profile == *slug);
            let info = view.settings.profile_info(slug);
            let title = match info
                .and_then(|(_, name)| name)
                .filter(|n| !n.trim().is_empty())
            {
                Some(name) => format!("{slug} · {name}"),
                None => slug.clone(),
            };
            let harness = info.map_or("", |(h, _)| h);
            let right = match (harness, current) {
                ("", true) => "current".to_owned(),
                (h, true) => format!("{h} · current"),
                (h, false) => h.to_owned(),
            };
            (title, right)
        }
        Choice::OpenableFile(index) => {
            let label = view
                .picked_files
                .get(*index)
                .map(|file| file.label.clone())
                .unwrap_or_default();
            let right = if view.is_ssh { "copy path" } else { "open" };
            (label, right.to_owned())
        }
        Choice::PathEntry(index) => {
            let entries = view.listing.entries.as_ref().ok();
            match entries.and_then(|entries| entries.get(*index)) {
                Some(entry) if entry.is_dir => (format!("{}/", entry.name), "folder".to_owned()),
                Some(entry) => (entry.name.clone(), String::new()),
                None => (String::new(), String::new()),
            }
        }
        Choice::SearchHit(_)
        | Choice::File(_)
        | Choice::Project(_)
        | Choice::NewThreadProject(_)
        | Choice::NewThreadDirectory(_)
        | Choice::NewThreadClone { .. } => (String::new(), String::new()),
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

fn new_thread_action_row(
    label: &str,
    detail: &str,
    is_selected: bool,
    width: u16,
    min_label: usize,
    from_start: bool,
) -> Line<'static> {
    let mark_span = mark(is_selected);
    let label_room = usize::from(width).saturating_sub(mark_span.width()) / 2;
    let left = truncate(label, label_room.max(min_label));
    let right_room = usize::from(width).saturating_sub(mark_span.width() + left.width() + 2);
    let detail = one_line(detail);
    let right = if from_start {
        truncate_start(&detail, right_room)
    } else {
        truncate(&detail, right_room)
    };
    let right = Span::raw(format!(" {right} ")).dim();
    let line = spread(vec![mark_span, left.into()], vec![right], width);
    if is_selected { line.reversed() } else { line }
}

fn project_row(view: &ViewState<'_>, id: &str, is_selected: bool, width: u16) -> Line<'static> {
    let active = view
        .index
        .has_active_threads(id, &view.loaded.config.sidebar);
    let missing = view.index.is_project_missing(id);
    let path = view.index.project_path(id).unwrap_or_default();
    let right = truncate(&one_line(&path), usize::from(width) / 2);
    let right = Span::raw(format!(" {right} ")).dim();
    let mark_span = mark(is_selected);
    let badge = missing.then_some(" [missing]");
    let badge_width = badge.map_or(0, str::len);
    let name_room =
        usize::from(width).saturating_sub(right.width() + mark_span.width() + badge_width);
    let name = truncate(&one_line(&view.index.project_name(id)), name_room);
    let name_style = if active {
        Style::new()
    } else {
        Style::new().dim()
    };
    let mut left = vec![mark_span, Span::styled(name, name_style)];
    if let Some(badge) = badge {
        let badge_style = if active {
            Style::new().yellow()
        } else {
            Style::new().yellow().dim()
        };
        left.push(Span::styled(badge, badge_style));
    }
    let line = spread(left, vec![right], width);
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

pub(super) fn draw_tip(frame: &mut Frame<'_>, title: &str, text: &str) {
    let area = tip_area(text, frame.area().as_size());
    if area.is_empty() {
        return;
    }
    draw_frame(frame, area, title, "click to dismiss");
    let inner = area.inner(Margin::new(2, 1));
    let lines = wrap(text, usize::from(inner.width).max(1));
    let lines: Vec<Line<'_>> = lines.into_iter().map(Line::from).collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::snippet_window;

    #[test]
    fn snippet_window_keeps_centered_match_and_handles_diacritics_and_edges() {
        let centered = format!("…{}MATCH_HERE{}…", "a".repeat(94), "b".repeat(94));
        for width in [71, 55] {
            let shown = snippet_window(&centered, "match_here", width);
            assert!(shown.contains("MATCH_HERE"), "width={width}: {shown}");
            assert!(shown.starts_with('…') && shown.ends_with('…'), "{shown}");
            assert!(
                !shown.starts_with("……") && !shown.ends_with("……"),
                "{shown}"
            );
            assert!(shown.width() <= width, "width={width}: {}", shown.width());
        }

        // Diacritic-folded match has no literal case-insensitive hit; falls back to middle.
        let folded = format!("…{}café{}…", "a".repeat(97), "b".repeat(97));
        let shown = snippet_window(&folded, "cafe", 55);
        assert!(shown.contains("café"), "{shown}");
        assert!(shown.width() <= 55);

        // Match at start adds only trailing ellipsis; match at end adds only leading ellipsis.
        let leading = format!("START_HIT {}", "x".repeat(120));
        let shown_lead = snippet_window(&leading, "start_hit", 40);
        assert!(
            shown_lead.starts_with("START_HIT") && shown_lead.ends_with('…'),
            "{shown_lead}"
        );
        let trailing = format!("{} END_HIT", "x".repeat(120));
        let shown_trail = snippet_window(&trailing, "end_hit", 40);
        assert!(
            shown_trail.starts_with('…') && shown_trail.ends_with("END_HIT"),
            "{shown_trail}"
        );

        // Tiny width never panics or exceeds width.
        assert_eq!(snippet_window(&centered, "match_here", 0), "");
        assert!(snippet_window(&centered, "match_here", 1).width() <= 1);
    }
}
