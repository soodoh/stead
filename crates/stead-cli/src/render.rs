//! Draws the TUI: the shell and the View that is open in it. Everything here is a pure function
//! of the [`ViewState`] and the size.
//!
//! The focus shows where it is, in the line at the edge of the region that has it: the sidebar's
//! border, the conversation's or the page's gutter, the composer's top border, a terminal Pane's
//! borders or the right panel's edge. That line is heavy and coloured, so it also shows without colours.

mod attachment;
mod bars;
mod cards;
pub mod composer;
pub(crate) mod conversation;
mod copy_mode;
pub mod diff;
mod dock;
mod filter_bar;
pub(crate) mod folding;
mod full_screen;
mod highlight;
mod hyperlink;
pub(crate) mod item_text;
pub(crate) mod markdown;
pub(crate) mod motion;
mod new_thread;
pub mod outline;
mod output_box;
mod pane;
mod pending;
pub(crate) mod popover;
mod popup;
mod quick_select;
mod rows;
mod running_work;
mod settings;
mod sidebar;
pub mod statusline;
mod stead;
mod streaming;
mod subagents;
pub mod terminal;
mod terminal_popup;
mod thread_options;
mod tool_calls;
mod usage;
mod welcome;

use ratatui::Frame;
use ratatui::crossterm::cursor::SetCursorStyle;
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect, Size};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::Timestamp;
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::ContentRef;
use unicode_width::UnicodeWidthStr;

use crate::app::{
    CONVERSATION, CancelStep, ConnectionState, CopySource, FileTarget, Find, Focus, Hit, Mode,
    NEEDS_NEWER, ThreadStatus, ViewState, running_note, running_summary,
};
use crate::config::{IndicatorPosition, View};
use crate::geometry::{Direction, Geometry, Neighbour, Pane, PlacedPane};
use crate::keymap::{Action, Context};
use crate::text::{one_line, truncate, truncate_start};

/// The column that marks what a block of text is, and the space after it.
const GUTTER: u16 = 2;

/// Under this width, one region shows at a time.
const NARROW: u16 = 80;

const SIDEBAR_WIDTH: u16 = 34;

/// How wide the main column has to be for the right panel to go beside the conversation. In a
/// smaller one it goes over it.
const ROOM_FOR_PANEL: u16 = 80;

/// The colour of the region that has the focus, and of what is open.
const ACCENT: Color = Color::Cyan;

/// Whether a screen of this size shows one region at a time.
pub(crate) fn is_narrow(size: Size) -> bool {
    size.width < NARROW
}

/// Where the shell's parts go. A part that doesn't show has no place.
struct Shell {
    sidebar: Option<Rect>,
    main: Option<MainColumn>,
    panel: Option<Rect>,
    /// The sheet with the detail of a page's row.
    sheet: Option<Rect>,
    bar: Rect,
}

/// The main column, without the right panel.
struct MainColumn {
    header: Rect,
    /// The line under the header.
    rule: Rect,
    details: Rect,
    /// The open Tab or the page, unless the panel is over it.
    tab: Option<Rect>,
    /// The page or the conversation, unless a terminal Pane or another Tab is over it.
    body: Option<Rect>,
    /// The other Panes of the open Tab that show.
    panes: Vec<PlacedPane>,
}

impl Shell {
    fn new(view: &ViewState<'_>, area: Rect) -> Self {
        let [area, bar] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        let has_panel = view.panel && view.is_thread();
        let sidebar_has_focus = view.focus == Focus::Sidebar;
        let panel_has_focus = has_panel && view.focus == Focus::Panel;

        if is_narrow(area.as_size()) {
            let has_sheet = view.sheet().is_some();
            let main = !sidebar_has_focus && !panel_has_focus && !has_sheet;
            return Self {
                sidebar: sidebar_has_focus.then_some(area),
                main: main.then(|| {
                    let (column, body) = MainColumn::new(view, area);
                    column.with_body(view, body, true)
                }),
                panel: panel_has_focus.then_some(area),
                sheet: has_sheet.then_some(area),
                bar,
            };
        }

        let shows_sidebar = !view.sidebar_hidden || sidebar_has_focus;
        let sidebar_width = if shows_sidebar { SIDEBAR_WIDTH } else { 0 };
        let [sidebar, column] =
            Layout::horizontal([Constraint::Length(sidebar_width), Constraint::Fill(1)])
                .areas(area);
        let (main, below) = MainColumn::new(view, column);
        let (body, panel) = if has_panel && column.width >= ROOM_FOR_PANEL {
            let halves = [Constraint::Percentage(55), Constraint::Percentage(45)];
            let [body, panel] = Layout::horizontal(halves).areas(below);
            (Some(body), Some(panel))
        } else if panel_has_focus {
            (None, Some(below))
        } else {
            (Some(below), None)
        };
        Self {
            sidebar: shows_sidebar.then_some(sidebar),
            main: Some(match body {
                Some(body) => main.with_body(view, body, false),
                None => main,
            }),
            panel,
            sheet: None,
            bar,
        }
    }
}

impl MainColumn {
    /// The column in `area`, and what is left for the body and the panel.
    fn new(view: &ViewState<'_>, area: Rect) -> (Self, Rect) {
        let details = if view.details && view.open_thread().is_some() {
            bars::DETAILS_HEIGHT
        } else {
            0
        };
        let [header, rule, details, below] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(details),
            Constraint::Fill(1),
        ])
        .areas(area);
        let column = Self {
            header,
            rule,
            details,
            tab: None,
            body: None,
            panes: Vec::new(),
        };
        (column, below)
    }

    /// The column with the View in `area`: a page, or the Panes of the open Tab.
    fn with_body(self, view: &ViewState<'_>, area: Rect, is_narrow: bool) -> Self {
        let tab = Some(area);
        let focused = view.focused_pane();
        let zoomed = view.shows_one_pane(is_narrow).then_some(&focused);
        let Some(geometry) = geometry(view, area, zoomed) else {
            let body = tab;
            return Self { tab, body, ..self };
        };
        let (conversation, panes): (Vec<_>, Vec<_>) = geometry
            .panes(view.tab_id())
            .into_iter()
            .partition(|placed| placed.pane == Pane::Conversation);
        Self {
            tab,
            body: conversation.first().map(|placed| placed.area),
            panes,
            ..self
        }
    }
}

/// How the open Thread's Panes go in `area`, if its layout is known.
fn geometry<'a>(
    view: &ViewState<'a>,
    area: Rect,
    zoomed: Option<&'a Pane>,
) -> Option<Geometry<'a>> {
    Some(Geometry {
        layout: view.layout()?,
        area,
        side: view.conversation_side(),
        zoomed,
        edge: view.loaded.config.terminal.edge,
    })
}

/// Where the parts of a Thread's View go.
struct ThreadAreas {
    /// The line at the left of the conversation.
    edge: Rect,
    conversation: Rect,
    /// The box for the output of commands, which is empty if there is none.
    output: Rect,
    /// The Pending messages, which is empty if there are none.
    pending: Rect,
    /// The docked question or status banner, between `pending` and `running`.
    dock: Rect,
    /// The line that counts what runs, which is empty if nothing does.
    running: Rect,
    /// The composer's top border.
    border: Rect,
    composer: Rect,
    /// Declarative `[statusline]` lines directly under the composer.
    statusline: Rect,
    status: Rect,
}

fn thread_mode_indicator(
    view: &ViewState<'_>,
    position: IndicatorPosition,
) -> Option<(String, Color)> {
    let (_, record) = view.open_thread_record()?;
    statusline::indicator_at(
        &view.loaded.config.mode_indicator,
        position,
        record.access_level,
        record.plan_mode,
    )
}

impl ThreadAreas {
    fn new(view: &ViewState<'_>, area: Rect) -> Self {
        let [edge, inner] =
            Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        let chips = &view.loaded.config.chips;
        let prefix_mode = thread_mode_indicator(view, IndicatorPosition::ComposerPrefix);
        let prefix_ref = prefix_mode
            .as_ref()
            .map(|(text, color)| (text.as_str(), *color));
        let composer = composer::height_with_prefix(
            view.composer,
            chips,
            view.suggestion,
            prefix_ref,
            inner.width,
            area.height,
        );
        // The status line has a row too; the declarative statusline sits right under the composer.
        let below_composer = area.height.saturating_sub(composer + 1);
        let statusline = statusline::height(view, below_composer);
        let room = below_composer.saturating_sub(statusline);
        let running = u16::from(room > 0 && !view.running_work().is_empty());
        let room = room - running;
        let dock = dock::height(view, area.width, room);
        let above_dock = room.saturating_sub(dock);
        let pending = pending::height(view, above_dock);
        let output = output_box::height(view, above_dock.saturating_sub(pending));
        let [
            conversation,
            output,
            pending,
            dock,
            running,
            border,
            composer,
            statusline,
            status,
        ] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(output),
            Constraint::Length(pending),
            Constraint::Length(dock),
            Constraint::Length(running),
            Constraint::Length(1),
            Constraint::Length(composer - 1),
            Constraint::Length(statusline),
            Constraint::Length(1),
        ])
        .areas(inner);
        Self {
            edge: Rect {
                height: conversation.height,
                ..edge
            },
            conversation,
            output,
            pending,
            dock: Rect {
                x: area.x,
                width: area.width,
                ..dock
            },
            running,
            border: Rect {
                x: area.x,
                width: area.width,
                ..border
            },
            composer,
            statusline,
            status,
        }
    }
}

/// How many columns the composer's text has on a screen of this size.
pub(crate) fn composer_text_width(view: &ViewState<'_>, size: Size) -> usize {
    let body = Shell::new(view, whole(size)).main.and_then(|it| it.body);
    // Without the edge of the conversation, which goes on beside it.
    let area_width = body.unwrap_or_default().width.saturating_sub(1);
    let prefix = thread_mode_indicator(view, IndicatorPosition::ComposerPrefix);
    let prefix_ref = prefix.as_ref().map(|(text, color)| (text.as_str(), *color));
    composer::text_width_with_prefix(area_width, prefix_ref)
}

fn whole(size: Size) -> Rect {
    Rect::from((Position::ORIGIN, size))
}

/// How big the conversation is on a screen of this size. While something is over it, that is how
/// big it will be again.
pub(crate) fn conversation_size(view: &ViewState<'_>, size: Size) -> Size {
    let body = |view: &ViewState<'_>| Shell::new(view, whole(size)).main.and_then(|it| it.body);
    let body = body(view).or_else(|| {
        let mut view = *view;
        view.tab = &CONVERSATION;
        view.focus = Focus::Composer;
        body(&view)
    });
    let body = body.unwrap_or_default();
    ThreadAreas::new(view, body).conversation.as_size()
}

/// Whether the end of the open Thread's conversation is on a screen of this size.
pub(crate) fn shows_head(view: &ViewState<'_>, size: Size) -> bool {
    let body = Shell::new(view, whole(size)).main.and_then(|it| it.body);
    let conversation = body.map(|body| ThreadAreas::new(view, body).conversation);
    !view.is_overlaid()
        && view.full_screen.is_none()
        && view.open_thread().is_some()
        && view.open_subagent().is_none()
        && view.copying_on(&CopySource::Conversation).is_none()
        && view.scroll == 0
        && conversation.is_some_and(|area| !area.is_empty())
}

/// The terminal Panes that show on a screen of this size.
fn terminal_panes(view: &ViewState<'_>, size: Size) -> Vec<(TerminalId, PlacedPane)> {
    let main = Shell::new(view, whole(size)).main;
    let panes = main.into_iter().flat_map(|main| main.panes);
    let panes = panes.filter_map(|placed| match &placed.pane {
        Pane::Terminal(id) => Some((id.clone(), placed)),
        Pane::Conversation | Pane::Placeholder => None,
    });
    panes.collect()
}

/// Where the Panes of the open Tab go on a screen of this size, without a zoom.
pub(crate) fn tab_geometry<'a>(view: &ViewState<'a>, size: Size) -> Option<Geometry<'a>> {
    let area = Shell::new(view, whole(size)).main?.tab?;
    geometry(view, area, None)
}

/// The Pane that a move from the focused one goes to, on a screen of this size.
pub(crate) fn neighbour(view: &ViewState<'_>, size: Size, towards: Direction) -> Option<Neighbour> {
    tab_geometry(view, size)?.neighbour(view.tab_id(), &view.focused_pane(), towards)
}

/// Whether the conversation's terminal Pane shows on a screen of this size.
pub(crate) fn shows_terminal_pane(view: &ViewState<'_>, size: Size) -> bool {
    view.tab_id().is_none() && !terminal_panes(view, size).is_empty()
}

/// The Terminals that show on a screen of this size, each with the size of its View.
pub(crate) fn terminals(view: &ViewState<'_>, size: Size) -> Vec<(TerminalId, TerminalSize)> {
    // It covers every other one.
    if let Some(full) = view.full_screen {
        let shown = full_screen::view_size(size).map(|size| (full.terminal.clone(), size));
        return shown.into_iter().collect();
    }
    let popup = view.terminal_popup.and_then(|popup| popup.terminal());
    let popup = popup
        .zip(terminal_popup::view_size(size))
        .map(|(id, size)| (id.clone(), size));
    // On a narrow screen, it covers every other one.
    if view.terminal_popup.is_some() && is_narrow(size) {
        return popup.into_iter().collect();
    }
    let panes = terminal_panes(view, size).into_iter();
    let shown = panes.filter_map(|(id, placed)| Some((id, pane::view_size(&placed)?)));
    shown.chain(popup).collect()
}

/// The Terminal whose screen is at this place of a screen of this size, for the mouse.
pub(crate) fn terminal_at(view: &ViewState<'_>, size: Size, at: Position) -> Option<TerminalId> {
    let is_on_tip = view
        .tip
        .is_some_and(|(_, text)| popup::tip_area(text, size).contains(at));
    if view.popup.is_some() || is_on_tip {
        return None;
    }
    let covering = match (view.full_screen, view.terminal_popup) {
        (Some(full), _) => Some(Some(full.terminal.clone())),
        // What is beside it waits.
        (None, Some(popup)) => Some(popup.terminal().cloned()),
        (None, None) => None,
    };
    let mut shown = match covering {
        Some(id) => id.into_iter().collect(),
        None => {
            let panes = terminal_panes(view, size).into_iter();
            panes.map(|(id, _)| id).collect::<Vec<_>>()
        }
    };
    shown.retain(|id| {
        let on = CopySource::Terminal(id.clone());
        area_of(view, size, &on).contains(at)
    });
    shown.pop()
}

/// Where a Terminal's screen or the conversation is on a screen of this size, which is where copy
/// mode goes and where the mouse is on it. It is empty for one that doesn't show.
pub(crate) fn area_of(view: &ViewState<'_>, size: Size, on: &CopySource) -> Rect {
    match on {
        CopySource::Conversation => {
            let body = Shell::new(view, whole(size)).main.and_then(|it| it.body);
            body.map_or_else(Rect::default, |body| {
                ThreadAreas::new(view, body).conversation
            })
        }
        CopySource::Terminal(_) if view.full_screen.is_some() => full_screen::screen_area(size),
        CopySource::Terminal(on)
            if view.terminal_popup.and_then(|popup| popup.terminal()) == Some(on) =>
        {
            terminal_popup::screen_area(view, on, size)
        }
        CopySource::Terminal(on) => {
            let mut panes = terminal_panes(view, size).into_iter();
            let pane = panes.find(|(id, _)| id == on);
            let area = pane.map(|(id, placed)| pane::screen_area(view, &id, placed.inner));
            area.unwrap_or_default()
        }
    }
}

/// How much room copy mode or quick select has on a screen of this size.
pub(crate) fn copy_mode_size(view: &ViewState<'_>, size: Size, on: &CopySource) -> Size {
    match on {
        CopySource::Conversation => conversation_size(view, size),
        CopySource::Terminal(_) => area_of(view, size, on).as_size(),
    }
}

/// The shape of the cursor on a screen of this size: copy mode's, a focused Terminal's own, or else
/// the user's.
pub fn cursor_style(view: &ViewState<'_>, size: Size) -> SetCursorStyle {
    if matches!(view.line_mode(), Some(Mode::Copy(_))) && view.popup.is_none() {
        // It is on the character that a selection ends with, not before it.
        return SetCursorStyle::SteadyBlock;
    }
    if matches!(view.context, Context::Composer(_)) {
        return composer::cursor_style(view.composer);
    }
    let cursor = match view.full_screen {
        Some(full) => full_screen::cursor(view, full, size),
        None if view.terminal_popup.is_some() => terminal_popup::cursor(view, size),
        None => {
            let mut panes = terminal_panes(view, size).into_iter();
            panes.find_map(|(id, placed)| pane::cursor(view, &id, &placed))
        }
    };
    cursor.map_or(SetCursorStyle::DefaultUserShape, |(_, style)| style)
}

/// Whether the right panel shows on a screen of this size.
pub(crate) fn shows_panel(view: &ViewState<'_>, size: Size) -> bool {
    Shell::new(view, whole(size)).panel.is_some()
}

/// Whether `at` lies inside the right panel on a screen of this size.
pub(crate) fn shows_panel_at(view: &ViewState<'_>, size: Size, at: Position) -> bool {
    Shell::new(view, whole(size))
        .panel
        .is_some_and(|panel| panel.contains(at))
}

/// Inner drawable area of the right diff panel, if it shows on a screen of this size.
pub(crate) fn diff_panel_area(view: &ViewState<'_>, size: Size) -> Option<Rect> {
    Shell::new(view, whole(size)).panel.map(panel_inner)
}

/// Visible row count of the right diff panel's hunks viewport on a screen of this size.
pub(crate) fn diff_hunks_height(view: &ViewState<'_>, size: Size) -> usize {
    let Some(area) = diff_panel_area(view, size) else {
        return 0;
    };
    with_panel_diff(view, |props| diff::hunks_height(props, area))
}

/// Maximum vertical scroll offset for the right diff panel on a screen of this size.
pub(crate) fn diff_max_scroll(view: &ViewState<'_>, size: Size) -> usize {
    let Some(area) = diff_panel_area(view, size) else {
        return 0;
    };
    with_panel_diff(view, |props| diff::max_scroll(props, area))
}

fn with_panel_diff<R>(view: &ViewState<'_>, f: impl FnOnce(&diff::DiffDraw<'_>) -> R) -> R {
    let hints = crate::app::diff::panel_hints(view);
    let close_hint = crate::app::diff::panel_close_hint(view);
    let props = diff::DiffDraw {
        view: view.diff,
        layout: view.loaded.config.diff.layout,
        focused: view.focus == Focus::Panel,
        hints: &hints,
        close_hint: close_hint.as_deref(),
    };
    f(&props)
}

fn panel_inner(area: Rect) -> Rect {
    let [_, inner] = Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    inner.inner(Margin::new(1, 0))
}

/// What a click at this place on a screen of this size is on.
pub(crate) fn hit(view: &ViewState<'_>, size: Size, at: Position) -> Option<Hit> {
    let shell = Shell::new(view, whole(size));
    if let Some(open) = view.popup {
        return Some(popup::hit(view, open, over_shell(whole(size)), at));
    }
    // A click outside it would kill its program if it closed it, and what it covers waits.
    if view.terminal_popup.is_some() && view.full_screen.is_none() {
        return None;
    }
    if view
        .tip
        .is_some_and(|(_, text)| popup::tip_area(text, size).contains(at))
    {
        return Some(Hit::Tip);
    }
    if view.full_screen.is_some() || view.welcome.is_some() {
        return None;
    }
    if shell.bar.contains(at) {
        return bars::hit_bottom(view, shell.bar, at);
    }
    if let Some(area) = shell.sidebar.filter(|area| area.contains(at)) {
        return sidebar::hit(view, area, area.width == size.width, at);
    }
    if let Some(area) = shell.sheet.filter(|area| area.contains(at)) {
        let is_back = outline::is_back(&view.sheet()?, page_areas(area).1, at);
        return is_back.then_some(Hit::CloseSheet);
    }
    if let Some(area) = shell.panel.filter(|area| area.contains(at)) {
        let hit = with_panel_diff(view, |props| diff::hit(props, panel_inner(area), at))
            .unwrap_or(diff::DiffHit::Hunks);
        return Some(Hit::Diff(hit));
    }
    let main = shell.main.as_ref()?;
    if main.header.contains(at) {
        return bars::hit_header(view, &shell, main.header, at);
    }
    if let Some(placed) = main.panes.iter().find(|placed| placed.area.contains(at)) {
        // A Pane that covers its Tab has no border to another.
        let border = tab_geometry(view, size)
            .filter(|_| !view.shows_one_pane(is_narrow(size)))
            .and_then(|geometry| geometry.border_at(view.tab_id(), at));
        return Some(match border {
            Some(border) => Hit::Border(border, placed.pane.clone()),
            None => Hit::Pane(placed.pane.clone()),
        });
    }
    let body = main.body.filter(|body| body.contains(at))?;
    match view.view {
        None | Some(View::Thread { .. }) => {
            let areas = ThreadAreas::new(view, body);
            if let Some(popover) = view.popover
                && let Some(hit) = popover::hit(body.y, areas.border, popover, at)
            {
                Some(hit)
            } else if areas.pending.contains(at) {
                pending::message_at(view, areas.pending, at)
            } else if areas.dock.contains(at) {
                dock::hit(view, areas.dock, at)
            } else if areas.running.contains(at) || is_on_count(view, areas.status, at) {
                Some(Hit::RunningWork)
            } else if areas.statusline.contains(at) {
                statusline::hit(view, areas.statusline, at).map(Hit::Statusline)
            } else if let Some(file) = attachment_at(view, areas.composer, at) {
                Some(Hit::OpenFile(FileTarget::Stored(file)))
            } else if areas.border.contains(at) || areas.composer.contains(at) {
                Some(Hit::Composer)
            } else if areas.conversation.contains(at) && view.shows_new_thread_chips() {
                new_thread::hit(view, areas.conversation, at).or(Some(Hit::Conversation))
            } else if areas.conversation.contains(at)
                && view.copying_on(&CopySource::Conversation).is_none()
            {
                let rows = conversation::window(view, areas.conversation.as_size());
                let shown = rows.into_iter().nth((at.y - areas.conversation.y).into());
                let column = usize::from(at.x - areas.conversation.x);
                let hit = shown.map(|shown| match shown.row.hit(column) {
                    Some(hit) => hit.clone(),
                    None => shown.block.map_or(Hit::Conversation, Hit::Block),
                });
                Some(hit.unwrap_or(Hit::Conversation))
            } else if areas.edge.contains(at) || areas.conversation.contains(at) {
                Some(Hit::Conversation)
            } else {
                None
            }
        }
        Some(_) => {
            let (_, inner) = page_areas(body);
            let page = view.outline(is_narrow(size))?;
            let selection = view.page_state.selection.as_ref();
            let part = outline::part_at(&page, selection, inner, at);
            part.map(|part| Hit::Page(part, at.y))
        }
    }
}

/// The attached file whose chip shows at `at`, in the composer whose text is drawn in `area`.
fn attachment_at(view: &ViewState<'_>, area: Rect, at: Position) -> Option<ContentRef> {
    let prefix = thread_mode_indicator(view, IndicatorPosition::ComposerPrefix);
    let prefix = prefix.as_ref().map(|(text, color)| (text.as_str(), *color));
    let chips = &view.loaded.config.chips;
    let chip = composer::chip_at(area, view.composer, chips, prefix, at)?;
    Some(view.composer.file_at(chip)?.content_ref.clone())
}

/// How far the open sheet scrolls on a screen of this size.
pub(crate) fn sheet_max_scroll(view: &ViewState<'_>, size: Size) -> usize {
    let area = Shell::new(view, whole(size)).sheet;
    let scroll = area.zip(view.sheet()).map(|(area, sheet)| {
        let (_, inner) = page_areas(area);
        outline::sheet_max_scroll(&sheet, inner)
    });
    scroll.unwrap_or(0)
}

/// How far the open page's figures scroll on a screen of this size.
pub(crate) fn page_max_scroll(view: &ViewState<'_>, size: Size) -> usize {
    let shell = Shell::new(view, whole(size));
    let body = shell.main.and_then(|main| main.body);
    let page = body.zip(view.outline(is_narrow(size)));
    let scroll = page.map(|(body, page)| {
        let (_, inner) = page_areas(body);
        outline::max_figures_scroll(&page, inner)
    });
    scroll.unwrap_or(0)
}

/// How far the help for `of` scrolls on a screen of this size.
pub(crate) fn help_max_scroll(view: &ViewState<'_>, size: Size, of: Context) -> usize {
    popup::help_max_scroll(view, of, over_shell(whole(size)))
}

/// What a popup opens over: the screen, but for the bottom bar.
fn over_shell(area: Rect) -> Rect {
    Rect {
        height: area.height.saturating_sub(1),
        ..area
    }
}

/// Draws the whole screen.
pub fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>) {
    match (view.full_screen, view.welcome) {
        (Some(full), _) => full_screen::draw(frame, view, full),
        (None, Some(welcome)) => welcome::draw(frame, view, welcome),
        (None, None) => draw_shell(frame, view),
    }
    if let Some((title, text)) = view.tip {
        popup::draw_tip(frame, title, text);
    }
    if let Some(open) = view.terminal_popup
        && view.full_screen.is_none()
    {
        terminal_popup::draw(frame, view, open);
    }
    if let Some(open) = view.popup {
        popup::draw(frame, view, open, over_shell(frame.area()));
    }
}

fn draw_shell(frame: &mut Frame<'_>, view: &ViewState<'_>) {
    let shell = Shell::new(view, frame.area());
    if let Some(area) = shell.sidebar {
        sidebar::draw(frame, view, area);
    }
    if let Some(main) = &shell.main {
        frame.render_widget(horizontal(main.rule, false), main.rule);
        bars::draw_header(frame, view, &shell, main.header, main.rule);
        bars::draw_details(frame, view, main.details);
        if let Some(body) = main.body {
            match view.view {
                None | Some(View::Thread { .. }) => draw_thread(frame, view, body),
                Some(_) => draw_page(frame, view, body),
            }
        }
        for placed in &main.panes {
            match &placed.pane {
                Pane::Terminal(id) => pane::draw(frame, view, id, placed),
                Pane::Placeholder => draw_placeholder(frame, view, placed.area),
                // It is the body.
                Pane::Conversation => {}
            }
        }
    }
    if let Some(area) = shell.panel {
        draw_panel(frame, view, area);
    }
    if let Some((area, sheet)) = shell.sheet.zip(view.sheet()) {
        let (edge, inner) = page_areas(area);
        draw_edge(frame, edge, true);
        outline::draw_sheet(frame, &sheet, inner);
    }
    bars::draw_bottom(frame, view, shell.bar);
}

fn draw_thread(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let areas = ThreadAreas::new(view, area);
    if view.shows_new_thread_chips() {
        new_thread::draw(frame, view, areas.edge, areas.conversation);
    } else {
        draw_conversation(frame, view, &areas);
    }
    output_box::draw(frame, view, areas.output);
    let marks = Rect {
        x: areas.edge.x,
        width: areas.edge.width,
        ..areas.pending
    };
    pending::draw(frame, view, marks, areas.pending);
    dock::draw(frame, view, areas.dock);
    draw_running(frame, view, areas.running);
    let has_focus = view.focus == Focus::Composer;
    let label = composer_label(view);
    let border_mode = thread_mode_indicator(view, IndicatorPosition::ComposerBorder);
    let prefix_mode = thread_mode_indicator(view, IndicatorPosition::ComposerPrefix);
    let widget = composer::ComposerWidget {
        composer: view.composer,
        chips: &view.loaded.config.chips,
        has_focus,
        // Under a popup, the cursor is the popup's.
        has_cursor: has_focus && !view.is_overlaid(),
        label: label.as_deref(),
        border_mode: border_mode
            .as_ref()
            .map(|(text, color)| (text.as_str(), *color)),
        prefix_mode: prefix_mode
            .as_ref()
            .map(|(text, color)| (text.as_str(), *color)),
        suggestion: view.suggestion,
    };
    composer::draw_under(frame, areas.border, areas.composer, &widget);
    if let Some(popover) = view.popover {
        popover::draw(
            frame,
            area.y,
            areas.border,
            popover,
            &view.loaded.config.chips,
        );
    }
    statusline::draw(frame, view, areas.statusline);
    draw_status(frame, view, areas.status);
}

/// The line above the composer that counts what runs, with the key that lists it.
fn draw_running(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    if area.is_empty() {
        return;
    }
    let Some(summary) = running_summary(&view.running_work()) else {
        return;
    };
    let left = vec![gutter("●").yellow(), summary.into()];
    let key = view
        .loaded
        .keymap
        .key_for(view.context, Action::ShowRunningWork);
    // At least two spaces go between the two sides, or the key has no place.
    let hint = key.map(|key| {
        fitting(&left, area.width, |is_tight| {
            if is_tight {
                key.clone()
            } else {
                format!("{key} lists")
            }
        })
    });
    let room = usize::from(area.width).saturating_sub(width_of(&left) + 2);
    let hint = hint.filter(|hint| hint.width() <= room).map(Stylize::dim);
    frame.render_widget(spread(left, hint.into_iter().collect(), area.width), area);
}

/// What the line above the composer says: where what is written in a Subagent View goes, or
/// that a Pending message is edited, and which files go out that no chip stands for.
fn composer_label(view: &ViewState<'_>) -> Option<String> {
    if let Some(subagent) = view.open_subagent() {
        let label = if subagent.controls.steer {
            " steer "
        } else {
            " via parent "
        };
        return Some(label.to_owned());
    }
    let editing = view.is_editing_pending().then(|| {
        let key = view.loaded.keymap.key_for(view.context, Action::Send);
        let save = key.map(|key| format!(" · {key} saves, empty cancels"));
        format!("editing{}", save.unwrap_or_default())
    });
    if editing.is_none()
        && let Some(label) = dock::composer_label(view)
    {
        return Some(label);
    }
    // A chip shows its file by itself.
    let files = view.composer.loose_attachments();
    let names: Vec<_> = files.map(|file| one_line(&file.name)).collect();
    let attached = (!names.is_empty()).then(|| format!("attached: {}", names.join(", ")));
    let said: Vec<_> = editing.into_iter().chain(attached).collect();
    (!said.is_empty()).then(|| format!(" {} ", said.join(" · ")))
}

/// Draws the conversation, and the cursor as a thicker part of the line at its left.
fn draw_conversation(frame: &mut Frame<'_>, view: &ViewState<'_>, areas: &ThreadAreas) {
    let area = areas.conversation;
    if let Some(copying) = view.copying_on(&CopySource::Conversation) {
        draw_edge(frame, areas.edge, true);
        return copy_mode::draw(frame, copying, area, view.popup.is_none());
    }
    let shown = conversation::window(view, area.as_size());
    if view.focus == Focus::Conversation {
        draw_edge(frame, areas.edge, true);
        let cursor = conversation::cursor(view, &shown);
        for (row, shown) in areas.edge.rows().zip(&shown) {
            if cursor.is_some() && shown.block.as_ref() == cursor {
                frame.render_widget(Line::from("█").style(border(true)), row);
            }
        }
    }
    let rows = shown.into_iter().map(|shown| shown.row);
    hyperlink::draw_lines(frame, rows.map(|row| (row.line, row.links)), area);
}

/// `mark`, which is at most one column wide, as wide as the [`GUTTER`].
fn gutter(mark: &str) -> Span<'static> {
    Span::raw(format!("{mark:<width$}", width = usize::from(GUTTER)))
}

/// How the Thread's state reads in the status line, and how much runs for it while it is idle.
fn status_words(view: &ViewState<'_>) -> (String, Option<String>) {
    let spinner = view.pulse().spinner();
    let status = match view.status {
        ThreadStatus::Opening => "opening".to_owned(),
        ThreadStatus::Idle => "idle".to_owned(),
        ThreadStatus::Working => format!("{spinner} working"),
        ThreadStatus::Interrupting => format!("{spinner} interrupting"),
    };
    if let Some(subagent) = view.open_subagent() {
        return (subagent.status_name().to_owned(), None);
    }
    // The line says "idle" whatever else the Thread's record makes of it.
    let record = view.open_thread_record();
    let running = record
        .filter(|_| view.status == ThreadStatus::Idle)
        .and_then(|(_, record)| running_note(record));
    (status, running)
}

/// Whether `at` is on the state in the status line while that counts what runs.
fn is_on_count(view: &ViewState<'_>, area: Rect, at: Position) -> bool {
    let (status, Some(running)) = status_words(view) else {
        return false;
    };
    // Something else has the line then.
    let is_taken = view.find.is_some() || view.copying_on(&CopySource::Conversation).is_some();
    let before = width_of(&[connection_word(view), " · ".dim()]);
    let width = status.width() + " · ".width() + running.width();
    let from = usize::from(at.x.saturating_sub(area.x));
    !is_taken && area.contains(at) && (before..before + width).contains(&from)
}

fn connection_word(view: &ViewState<'_>) -> Span<'static> {
    match view.connection {
        ConnectionState::Connecting => "connecting".yellow(),
        ConnectionState::Connected => "connected".green(),
        ConnectionState::Reconnecting => "reconnecting".yellow(),
        ConnectionState::Stopped => "stopped".yellow(),
    }
}

fn draw_status(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let connection = connection_word(view);
    let subagent = view.open_subagent();
    let status = match status_words(view) {
        (status, Some(running)) => format!("{status} · {running}"),
        (status, None) => status,
    };
    let mut spans = vec![connection.clone(), " · ".dim(), status.into()];
    // That Steady can't be reached matters more than what is looked for, so it goes in front.
    let unreached = match view.connection {
        ConnectionState::Connected => Vec::new(),
        _ => vec![connection, " · ".dim()],
    };
    let room = usize::from(area.width).saturating_sub(width_of(&unreached));
    let copying = view.copying_on(&CopySource::Conversation);
    let copying = copying.map(|copying| copy_mode::status(copying, room, 0));
    let has_own_keys = copying.is_some() || view.find.is_some();
    let find = || Some(find_status(view, view.find?, area.width, room));
    if let Some(status) = copying.or_else(find) {
        spans = unreached;
        spans.extend(status);
    }
    if view.loading_older {
        spans.extend([" · ".dim(), "loading earlier items".dim()]);
    }
    if view.sending > 0 && view.connection != ConnectionState::Connected {
        spans.extend([" · ".dim(), format!("{} sending", view.sending).yellow()]);
    }
    let hint = if has_own_keys {
        None
    } else if let Some(subagent) = subagent.filter(|_| view.focus == Focus::Conversation) {
        Some(fitting(&spans, area.width, |is_tight| {
            subagent.hint(view, is_tight)
        }))
    } else if let Some(keys) = pending::SelectedKeys::new(view) {
        Some(fitting(&spans, area.width, |is_tight| keys.hint(is_tight)))
    } else if view.scroll > 0 {
        Some("↓ more below".to_owned())
    } else {
        key_hint(view)
    };
    let hint = hint.map(|hint| hint.dim()).into_iter().collect();
    frame.render_widget(spread(spans, hint, area.width), area);
}

/// The hint beside `left` in a line of this width, in its tight form if the other has no room.
fn fitting(left: &[Span<'_>], width: u16, hint: impl Fn(bool) -> String) -> String {
    // At least two spaces go between the two sides.
    let room = usize::from(width).saturating_sub(width_of(left) + 2);
    let whole = hint(false);
    if whole.width() > room {
        hint(true)
    } else {
        whole
    }
}

/// How a match looks that a search has found, and the one that it is at.
fn match_style(is_current: bool) -> Style {
    let style = Style::new().fg(Color::Yellow).reversed();
    if is_current {
        style.bold().underlined()
    } else {
        style
    }
}

/// How many matches a search has found, or which of them it is at, counted from 0. There may be
/// `more`.
fn matches_told(count: usize, at: Option<usize>, more: bool) -> String {
    let and_more = if more { "+" } else { "" };
    match (count, at) {
        (_, Some(at)) => format!("{} of {count}{and_more}", at + 1),
        (0, None) if !more => "no matches".to_owned(),
        (1, None) if !more => "1 match".to_owned(),
        (_, None) => format!("{count}{and_more} matches"),
    }
}

/// What is being looked for, and how far along its matches that is, in a conversation `width` wide.
/// The query is cut so that it, the caret and the count go in at most `room` columns.
fn find_status(view: &ViewState<'_>, find: &Find, width: u16, room: usize) -> Vec<Span<'static>> {
    // The status line is as wide as the conversation.
    let matches = conversation::matches(view, width, &find.query);
    let caret = if find.typing { "█" } else { "" };
    let told = if find.query.is_empty() {
        String::new()
    } else {
        // Counted from the newest.
        let count = matches.len();
        let at = find.place_in(&matches).map(|at| count - 1 - at);
        // There may be more in what isn't loaded.
        format!("  {}", matches_told(count, at, view.has_older))
    };
    let query_room = room.saturating_sub("/".width() + caret.width() + told.width());
    // The end of a long query is what is being typed.
    let query = truncate_start(&find.query, query_room);
    let mut spans = vec![format!("/{query}{caret}").into(), told.dim()];
    if !find.typing && !find.query.is_empty() {
        let key_for = |action| view.loaded.keymap.key_for(Context::Conversation, action);
        let step = key_for(Action::FindNext).zip(key_for(Action::FindPrevious));
        if let Some((next, previous)) = step {
            spans.push(format!(" · {next} {previous} step").dim());
        }
        spans.push(" · Esc close".dim());
    }
    spans
}

/// The keys that interrupt the running Turn, or else the ones that quit, if there are any where
/// the focus is.
fn key_hint(view: &ViewState<'_>) -> Option<String> {
    // Under a popup, the keys are the popup's.
    if view.popup.is_some() {
        return None;
    }
    let key_for = |action| view.loaded.keymap.key_for(view.context, action);
    let cancel = key_for(Action::Cancel);
    let step = view.cancel_step();
    if view.status == ThreadStatus::Working {
        // The first press leaves INSERT, and the next one interrupts.
        let cancel = cancel.map(|key| match step {
            CancelStep::LeaveInsert => format!("{key} {key}"),
            _ => key,
        });
        let key = cancel.or_else(|| key_for(Action::StopTurn))?;
        let ends = if view.stop_ends_background_work() {
            ", ends Background work"
        } else {
            ""
        };
        return Some(format!("{key} interrupt{ends}"));
    }
    if view.cancel_step_past_insert() == CancelStep::StopBackgroundWork {
        return cancel.map(|key| match step {
            CancelStep::LeaveInsert => format!("{key} {key} stop"),
            _ => format!("{key} stop"),
        });
    }
    let is_empty = view.composer.text().is_empty();
    let quit_if_empty = is_empty.then(|| key_for(Action::QuitIfEmpty)).flatten();
    let quit = match cancel {
        Some(key) if step == CancelStep::Quit => Some(key),
        Some(_) => quit_if_empty.or_else(|| key_for(Action::Quit)),
        None => key_for(Action::Quit).or(quit_if_empty),
    };
    Some(format!("{} quit", quit?))
}

/// The line at the left of a page, and where its content goes.
fn page_areas(area: Rect) -> (Rect, Rect) {
    let [edge, inner] =
        Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    (edge, inner.inner(Margin::new(1, 0)))
}

/// A View that isn't a Thread's.
fn draw_page(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let (edge, inner) = page_areas(area);
    draw_edge(frame, edge, view.focus == Focus::Page);
    if let Some(page) = view.outline(is_narrow(frame.area().as_size())) {
        outline::draw(frame, &page, view.page_state.selection.as_ref(), inner);
    }
}

/// What stands in for a Tab of a kind that this `stead` doesn't know.
fn draw_placeholder(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let (edge, inner) = page_areas(area);
    draw_edge(frame, edge, view.focus == Focus::Placeholder);
    frame.render_widget(Line::from(NEEDS_NEWER).dim(), inner);
}

/// The right panel, which hosts the reusable diff View widget.
fn draw_panel(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    let [edge, inner] =
        Layout::horizontal([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    draw_vertical(frame, edge, view.focus == Focus::Panel);
    with_panel_diff(view, |props| {
        diff::draw(frame, inner.inner(Margin::new(1, 0)), props);
    });
}

/// How a border is drawn.
fn border(has_focus: bool) -> Style {
    if has_focus {
        Style::new().fg(ACCENT)
    } else {
        Style::new().dim()
    }
}

/// A border along the top of a region.
fn horizontal(area: Rect, has_focus: bool) -> Line<'static> {
    let mark = if has_focus { "━" } else { "─" };
    Line::from(mark.repeat(area.width.into())).style(border(has_focus))
}

/// A border along the side of a region.
fn draw_vertical(frame: &mut Frame<'_>, area: Rect, has_focus: bool) {
    let mark = if has_focus { "┃" } else { "│" };
    let lines = vec![Line::from(mark); area.height.into()];
    frame.render_widget(Paragraph::new(lines).style(border(has_focus)), area);
}

/// The gutter at the left of a region, which is empty unless the region has the focus.
fn draw_edge(frame: &mut Frame<'_>, area: Rect, has_focus: bool) {
    if has_focus {
        draw_vertical(frame, area, true);
    }
}

fn width_of(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// A line of this width with `left` at its left and `right` at its right. What doesn't fit is cut
/// off the end of `left`.
fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let room = usize::from(width).saturating_sub(width_of(&right));
    let mut spans = Vec::new();
    let mut used = 0;
    for mut span in left {
        let fits = room - used;
        if span.width() > fits {
            span.content = truncate(&span.content, fits).into();
        }
        used += span.width();
        spans.push(span);
    }
    spans.push(" ".repeat(room - used).into());
    spans.extend(right);
    Line::from(spans)
}

/// How long ago `then` was, such as `5m` or `3d`. It is blank if either time isn't known.
pub(crate) fn age(then: Option<Timestamp>, now: Option<Timestamp>) -> String {
    let (Some(then), Some(now)) = (then, now) else {
        return String::new();
    };
    // Steady's clock may be a little ahead of this one.
    let minutes = (now.unix_millis() - then.unix_millis()).max(0) / 60_000;
    match (minutes, minutes / 60, minutes / (60 * 24)) {
        (0, ..) => "now".to_owned(),
        (minutes, 0, _) => format!("{minutes}m"),
        (_, hours, 0) => format!("{hours}h"),
        (.., days @ ..14) => format!("{days}d"),
        (.., days @ ..365) => format!("{}w", days / 7),
        (.., days) => format!("{}y", days / 365),
    }
}

#[cfg(test)]
mod tests {
    use super::age;
    use stead_protocol::Timestamp;

    #[test]
    fn an_age_has_one_unit() {
        const MINUTE: i64 = 60_000;
        const DAY: i64 = 24 * 60 * MINUTE;
        let shown = |ago| {
            let at = |millis| Timestamp::from_unix_millis(millis);
            age(at(1_000 * DAY - ago), at(1_000 * DAY))
        };
        assert_eq!(shown(MINUTE - 1), "now");
        assert_eq!(shown(MINUTE), "1m");
        assert_eq!(shown(59 * MINUTE), "59m");
        assert_eq!(shown(60 * MINUTE), "1h");
        assert_eq!(shown(DAY - 1), "23h");
        assert_eq!(shown(DAY), "1d");
        assert_eq!(shown(13 * DAY), "13d");
        assert_eq!(shown(14 * DAY), "2w");
        assert_eq!(shown(364 * DAY), "52w");
        assert_eq!(shown(800 * DAY), "2y");
        assert_eq!(shown(-MINUTE), "now", "Steady's clock is ahead");
        assert_eq!(age(None, Timestamp::from_unix_millis(0)), "");
    }
}
