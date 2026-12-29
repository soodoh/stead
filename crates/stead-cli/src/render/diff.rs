//! Draws the reusable diff View widget and reports what a click inside it hits.
//!
//! Nothing here knows about `ViewState`, the right panel, or a Thread, so both the panel (or
//! narrow sheet) and #132's Pull requests Code tab call [`draw`] and [`hit`] directly.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::{ACCENT, spread, width_of};
use crate::app::diff::{DiffBody, DiffFile, DiffLine, DiffLineKind, DiffView, FileStatus};
use crate::config::DiffLayout;
use crate::text::{TAB, counted, one_line, printable, truncate, truncate_start, wrap};

/// Maximum rows reserved for the compact file list strip above the hunks viewport.
const MAX_FILE_ROWS: u16 = 6;

/// Minimum width for showing old/new line numbers in unified layout.
const UNIFIED_LINENO_MIN_WIDTH: usize = 34;

/// Minimum half-column width for showing a line number in side-by-side layout.
const SPLIT_LINENO_MIN_WIDTH: usize = 20;

/// Columns at the start of a file list row that toggle collapse when clicked (`› ▾ `).
const FOLD_HIT_COLS: u16 = 4;

/// Inputs for drawing the reusable diff View widget.
pub struct DiffDraw<'a> {
    /// Widget state.
    pub view: &'a DiffView,
    /// Rendering layout (`diff.layout`).
    pub layout: DiffLayout,
    /// Whether the widget currently has keyboard focus.
    pub focused: bool,
    /// Key hints shown along the bottom row as `(key, label)`.
    pub hints: &'a [(String, &'static str)],
}

/// What a click inside the diff View hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffHit {
    /// A tab in the range/commit tab bar.
    Tab(usize),
    /// A file row in the file list (selects it and scrolls its hunks into view).
    File(usize),
    /// The fold marker on a file list row, or a file section header in the hunks viewport.
    ToggleFile(usize),
    /// Anywhere else inside the hunks viewport.
    Hunks,
}

/// Draws the diff View inside `area`.
pub fn draw(frame: &mut Frame<'_>, area: Rect, props: &DiffDraw<'_>) {
    if area.is_empty() {
        return;
    }
    let sections = Sections::new(props, area);
    draw_header(frame, props, sections.header);
    if let Some(tabs_area) = sections.tabs {
        draw_tabs(frame, props, tabs_area);
    }
    if let Some(meta_area) = sections.meta {
        let lines = meta_lines(props.view, meta_area.width);
        frame.render_widget(Paragraph::new(lines), meta_area);
    }

    match &props.view.body {
        DiffBody::Idle | DiffBody::Loading => {
            if let Some(body) = sections.hunks {
                frame.render_widget(Line::from("Loading diff…").dim(), body);
            }
        }
        DiffBody::Empty => {
            if let Some(body) = sections.hunks {
                let text = wrap(&props.view.empty_message, usize::from(body.width).max(1));
                let lines: Vec<_> = text
                    .into_iter()
                    .map(|line| Line::from(line).dim())
                    .collect();
                frame.render_widget(Paragraph::new(lines), body);
            }
        }
        DiffBody::Error(message) => {
            if let Some(body) = sections.hunks {
                let text = wrap(message, usize::from(body.width).max(1));
                let lines: Vec<_> = text
                    .into_iter()
                    .map(|line| Line::from(line).red())
                    .collect();
                frame.render_widget(Paragraph::new(lines), body);
            }
        }
        DiffBody::Loaded => {
            if let Some(list_area) = sections.file_list {
                draw_file_list(frame, props, list_area);
            }
            if let Some(rule_area) = sections.rule {
                draw_rule(frame, props.view, rule_area);
            }
            if let Some(hunks_area) = sections.hunks {
                let rendered = render_hunks(props.view, props.layout, hunks_area.width);
                let max = rendered
                    .lines
                    .len()
                    .saturating_sub(usize::from(hunks_area.height));
                let scroll = props.view.scroll.min(max);
                let lines: Vec<_> = rendered
                    .lines
                    .into_iter()
                    .skip(scroll)
                    .take(usize::from(hunks_area.height))
                    .map(|row| row.line)
                    .collect();
                frame.render_widget(Paragraph::new(lines), hunks_area);
            }
        }
    }

    if let Some(hints_area) = sections.hints {
        frame.render_widget(hints_line(props.hints, hints_area.width), hints_area);
    }
}

/// Reports what a click at `at` inside `area` hits.
pub fn hit(props: &DiffDraw<'_>, area: Rect, at: Position) -> Option<DiffHit> {
    if !area.contains(at) {
        return None;
    }
    let sections = Sections::new(props, area);
    if let Some(tabs_area) = sections.tabs
        && tabs_area.contains(at)
    {
        let col = usize::from(at.x.saturating_sub(tabs_area.x));
        for (idx, span_start, span_end) in tab_spans(props.view, tabs_area.width).positions {
            if col >= span_start && col < span_end {
                return Some(DiffHit::Tab(idx));
            }
        }
        return None;
    }
    if props.view.body != DiffBody::Loaded {
        return None;
    }
    if let Some(list_area) = sections.file_list
        && list_area.contains(at)
    {
        let first = file_window_start(
            props.view.selected_file,
            props.view.files.len(),
            usize::from(list_area.height),
        );
        let index = first + usize::from(at.y - list_area.y);
        if index < props.view.files.len() {
            return Some(if at.x.saturating_sub(list_area.x) < FOLD_HIT_COLS {
                DiffHit::ToggleFile(index)
            } else {
                DiffHit::File(index)
            });
        }
        return None;
    }
    if let Some(hunks_area) = sections.hunks
        && hunks_area.contains(at)
    {
        let rendered = render_hunks(props.view, props.layout, hunks_area.width);
        let max = rendered
            .lines
            .len()
            .saturating_sub(usize::from(hunks_area.height));
        let scroll = props.view.scroll.min(max);
        let row_index = scroll + usize::from(at.y - hunks_area.y);
        if let Some(Some(file_index)) = rendered.lines.get(row_index).map(|row| row.header_of) {
            return Some(DiffHit::ToggleFile(file_index));
        }
        return Some(DiffHit::Hunks);
    }
    None
}

/// First row index of `file_index`'s header inside the rendered hunks viewport.
pub fn file_start_line(
    view: &DiffView,
    layout: DiffLayout,
    width: u16,
    file_index: usize,
) -> usize {
    let rendered = render_hunks(view, layout, width);
    rendered.file_starts.get(file_index).copied().unwrap_or(0)
}

/// Maximum valid vertical scroll offset for the hunks viewport when drawn in `area`.
pub fn max_scroll(props: &DiffDraw<'_>, area: Rect) -> usize {
    if props.view.body != DiffBody::Loaded {
        return 0;
    }
    let Some(hunks_area) = Sections::new(props, area).hunks else {
        return 0;
    };
    let rendered = render_hunks(props.view, props.layout, hunks_area.width);
    rendered
        .lines
        .len()
        .saturating_sub(usize::from(hunks_area.height))
}

/// Vertical partitions inside the diff widget area.
struct Sections {
    header: Rect,
    tabs: Option<Rect>,
    meta: Option<Rect>,
    file_list: Option<Rect>,
    rule: Option<Rect>,
    hunks: Option<Rect>,
    hints: Option<Rect>,
}

impl Sections {
    fn new(props: &DiffDraw<'_>, area: Rect) -> Self {
        let mut remaining = area;
        let take_top = |rem: &mut Rect, height: u16| -> Option<Rect> {
            let h = height.min(rem.height);
            if h == 0 {
                return None;
            }
            let [top, rest] =
                Layout::vertical([Constraint::Length(h), Constraint::Fill(1)]).areas(*rem);
            *rem = rest;
            Some(top)
        };
        let take_bottom = |rem: &mut Rect, height: u16| -> Option<Rect> {
            let h = height.min(rem.height);
            if h == 0 {
                return None;
            }
            let [rest, bot] =
                Layout::vertical([Constraint::Fill(1), Constraint::Length(h)]).areas(*rem);
            *rem = rest;
            Some(bot)
        };

        let header = take_top(&mut remaining, 1).unwrap_or_default();
        let tabs = if !props.view.tabs.is_empty() && remaining.height > 1 {
            take_top(&mut remaining, 1)
        } else {
            None
        };
        let hints = if !props.hints.is_empty() && remaining.height > 1 {
            take_bottom(&mut remaining, 1)
        } else {
            None
        };
        let meta_h = u16::try_from(meta_lines(props.view, remaining.width).len())
            .unwrap_or(u16::MAX)
            .min(remaining.height.saturating_sub(1));
        let meta = (meta_h > 0)
            .then(|| take_top(&mut remaining, meta_h))
            .flatten();

        if props.view.body != DiffBody::Loaded || props.view.files.is_empty() {
            return Self {
                header,
                tabs,
                meta,
                file_list: None,
                rule: None,
                hunks: (!remaining.is_empty()).then_some(remaining),
                hints,
            };
        }

        // Reserve at least 2 rows for hunks whenever height allows, keeping the file list compact.
        let file_count = u16::try_from(props.view.files.len()).unwrap_or(u16::MAX);
        let list_cap = (remaining.height / 4).clamp(1, MAX_FILE_ROWS);
        let list_h = if remaining.height >= 4 {
            file_count
                .min(list_cap)
                .min(remaining.height.saturating_sub(3))
        } else {
            0
        };
        let file_list = (list_h > 0)
            .then(|| take_top(&mut remaining, list_h))
            .flatten();
        let rule = (file_list.is_some() && remaining.height > 1)
            .then(|| take_top(&mut remaining, 1))
            .flatten();
        let hunks = (!remaining.is_empty()).then_some(remaining);

        Self {
            header,
            tabs,
            meta,
            file_list,
            rule,
            hunks,
            hints,
        }
    }
}

fn draw_header(frame: &mut Frame<'_>, props: &DiffDraw<'_>, area: Rect) {
    let mut left = vec![one_line(&props.view.title).bold()];
    if props.view.body == DiffBody::Loaded {
        let count = props.view.files.len();
        let additions: usize = props.view.files.iter().map(|f| f.additions).sum();
        let deletions: usize = props.view.files.iter().map(|f| f.deletions).sum();
        left.push(format!("  {}", counted(count, "file")).dim());
        if additions > 0 {
            left.push(format!(" +{additions}").fg(Color::Green));
        }
        if deletions > 0 {
            left.push(format!(" -{deletions}").fg(Color::Red));
        }
    }
    let right = if props.focused {
        vec!["Esc closes".dim()]
    } else {
        Vec::new()
    };
    frame.render_widget(spread(left, right, area.width), area);
}

struct TabBar {
    spans: Vec<Span<'static>>,
    positions: Vec<(usize, usize, usize)>,
}

fn tab_spans(view: &DiffView, width: u16) -> TabBar {
    let full_width: usize = view
        .tabs
        .iter()
        .map(|tab| one_line(&tab.label).width() + 2)
        .sum::<usize>()
        + view.tabs.len().saturating_sub(1);
    let use_short = full_width > usize::from(width);
    let mut spans = Vec::new();
    let mut positions = Vec::new();
    let mut x = 0usize;
    for (idx, tab) in view.tabs.iter().enumerate() {
        if idx > 0 {
            spans.push(" ".into());
            x += 1;
        }
        let raw = if use_short { &tab.short } else { &tab.label };
        let label = format!(" {} ", one_line(raw));
        let w = label.width();
        let span = if idx == view.active_tab {
            label.fg(ACCENT).reversed()
        } else {
            label.dim()
        };
        positions.push((idx, x, x + w));
        x += w;
        spans.push(span);
    }
    TabBar { spans, positions }
}

fn draw_tabs(frame: &mut Frame<'_>, props: &DiffDraw<'_>, area: Rect) {
    let bar = tab_spans(props.view, area.width);
    frame.render_widget(Line::from(bar.spans), area);
}

fn meta_lines(view: &DiffView, width: u16) -> Vec<Line<'static>> {
    let room = usize::from(width).max(1);
    let mut lines = Vec::new();
    if let Some(base_ref) = &view.base_ref {
        let text = truncate(&format!("vs {}", one_line(base_ref)), room);
        lines.push(Line::from(text).fg(Color::Cyan));
    }
    if !view.labeled_turns.is_empty() {
        let parts: Vec<String> = view
            .labeled_turns
            .iter()
            .map(|entry| {
                let id = truncate(&one_line(entry.turn_id.as_str()), 12);
                format!("Turn {id}: {}", DiffView::turn_label_kind(entry.kind))
            })
            .collect();
        let summary = parts.join(" · ");
        for row in wrap(&summary, room) {
            lines.push(Line::from(row).fg(Color::Yellow));
        }
    }
    if view.truncated {
        let text = truncate("Patch truncated at Steady's limit", room);
        lines.push(Line::from(text).fg(Color::Yellow));
    }
    lines
}

fn file_window_start(selected: usize, total: usize, height: usize) -> usize {
    if height == 0 || total <= height {
        return 0;
    }
    let half = height / 2;
    selected.saturating_sub(half).min(total - height)
}

fn status_span(file: &DiffFile) -> Span<'static> {
    let badge = file.status.badge();
    match file.status {
        FileStatus::Added => badge.fg(Color::Green),
        FileStatus::Modified => badge.fg(Color::Yellow),
        FileStatus::Deleted => badge.fg(Color::Red),
        FileStatus::Renamed | FileStatus::Copied => badge.fg(Color::Cyan),
    }
}

fn count_spans(file: &DiffFile) -> Vec<Span<'static>> {
    if file.is_binary {
        return vec![" binary".dim()];
    }
    let mut spans = Vec::new();
    if file.additions > 0 {
        spans.push(format!(" +{}", file.additions).fg(Color::Green));
    }
    if file.deletions > 0 {
        spans.push(format!(" -{}", file.deletions).fg(Color::Red));
    }
    spans
}

fn draw_file_list(frame: &mut Frame<'_>, props: &DiffDraw<'_>, area: Rect) {
    let height = usize::from(area.height);
    let total = props.view.files.len();
    let first = file_window_start(props.view.selected_file, total, height);
    let mut lines = Vec::with_capacity(height);
    for (idx, file) in props.view.files.iter().enumerate().skip(first).take(height) {
        let selected = idx == props.view.selected_file;
        let collapsed = props.view.is_collapsed(file);
        let cursor = if selected && props.focused {
            "› ".fg(ACCENT).bold()
        } else if selected {
            "› ".dim()
        } else {
            "  ".into()
        };
        let fold = if collapsed { "▸ " } else { "▾ " }.dim();
        let status = status_span(file);
        let right = count_spans(file);
        let prefix_w = 2 + 2 + 1 + 1;
        let path_room = usize::from(area.width).saturating_sub(prefix_w + width_of(&right));
        let path = truncate_start(&one_line(&file.display_path()), path_room);
        let path_span = if selected { path.bold() } else { path.into() };
        let line = spread(
            vec![cursor, fold, status, " ".into(), path_span],
            right,
            area.width,
        );
        lines.push(if selected && props.focused {
            line.reversed()
        } else {
            line
        });
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_rule(frame: &mut Frame<'_>, view: &DiffView, area: Rect) {
    let width = usize::from(area.width);
    let counter = if view.files.len() > 1 {
        format!(" {}/{}", view.selected_file + 1, view.files.len())
    } else {
        String::new()
    };
    let dashes = width.saturating_sub(counter.width());
    let text = format!("{}{counter}", "─".repeat(dashes));
    frame.render_widget(Line::from(text).dim(), area);
}

fn hints_line(hints: &[(String, &'static str)], width: u16) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0usize;
    let max_w = usize::from(width);
    for (idx, (key, label)) in hints.iter().enumerate() {
        let sep = if idx == 0 { 0 } else { 2 };
        let part_w = key.width() + 1 + label.width();
        if used + sep + part_w > max_w {
            break;
        }
        if idx > 0 {
            spans.push("  ".into());
            used += 2;
        }
        spans.push(key.clone().fg(ACCENT));
        spans.push(format!(" {label}").dim());
        used += part_w;
    }
    Line::from(spans)
}

struct RenderedRow {
    line: Line<'static>,
    /// File index when this row is a file section header.
    header_of: Option<usize>,
}

struct RenderedHunks {
    lines: Vec<RenderedRow>,
    file_starts: Vec<usize>,
}

fn render_hunks(view: &DiffView, layout: DiffLayout, width: u16) -> RenderedHunks {
    let w = usize::from(width);
    let mut lines = Vec::new();
    let mut file_starts = Vec::with_capacity(view.files.len());
    for (file_idx, file) in view.files.iter().enumerate() {
        if file_idx > 0 {
            lines.push(RenderedRow {
                line: Line::default(),
                header_of: None,
            });
        }
        file_starts.push(lines.len());
        let collapsed = view.is_collapsed(file);
        lines.push(RenderedRow {
            line: file_header_line(file, file_idx == view.selected_file, collapsed, width),
            header_of: Some(file_idx),
        });
        if collapsed {
            continue;
        }
        for header in &file.header_lines {
            let text = truncate(&clean(header), w);
            lines.push(RenderedRow {
                line: Line::from(text).dim(),
                header_of: None,
            });
        }
        let lineno_w = max_lineno_width(file);
        for hunk in &file.hunks {
            let header = truncate(&clean(&hunk.header), w);
            lines.push(RenderedRow {
                line: Line::from(header).fg(Color::Cyan),
                header_of: None,
            });
            match layout {
                DiffLayout::Unified => render_unified_hunk(&hunk.lines, lineno_w, w, &mut lines),
                DiffLayout::Split => render_split_hunk(&hunk.lines, lineno_w, w, &mut lines),
            }
        }
    }
    RenderedHunks { lines, file_starts }
}

fn file_header_line(file: &DiffFile, selected: bool, collapsed: bool, width: u16) -> Line<'static> {
    let fold = if collapsed { "▸ " } else { "▾ " };
    let status = status_span(file);
    let mut right = count_spans(file);
    if collapsed {
        right.push(" (collapsed)".dim());
    }
    let path_room = usize::from(width).saturating_sub(4 + width_of(&right));
    let path = truncate_start(&one_line(&file.display_path()), path_room);
    let path_span = if selected {
        path.fg(ACCENT).bold()
    } else {
        path.bold()
    };
    spread(
        vec![fold.into(), status, " ".into(), path_span],
        right,
        width,
    )
}

fn max_lineno_width(file: &DiffFile) -> usize {
    let max_num = file
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter_map(|line| line.old_lineno.max(line.new_lineno))
        .max()
        .unwrap_or(1);
    max_num.to_string().len().clamp(2, 5)
}

fn clean(text: &str) -> String {
    printable(text).replace('\t', TAB)
}

fn render_unified_hunk(
    hunk_lines: &[DiffLine],
    lineno_w: usize,
    width: usize,
    out: &mut Vec<RenderedRow>,
) {
    let show_numbers = width >= UNIFIED_LINENO_MIN_WIDTH;
    for line in hunk_lines {
        let rendered = match line.kind {
            DiffLineKind::NoNewline => Line::from(truncate(&clean(&line.text), width))
                .dim()
                .italic(),
            kind => {
                let (sign, style) = match kind {
                    DiffLineKind::Added => ("+", Style::new().fg(Color::Green)),
                    DiffLineKind::Removed => ("-", Style::new().fg(Color::Red)),
                    DiffLineKind::Context => (" ", Style::new()),
                    DiffLineKind::NoNewline => unreachable!(),
                };
                let mut spans = Vec::new();
                let mut prefix_w = 1;
                if show_numbers {
                    let old_s = line
                        .old_lineno
                        .map_or_else(|| " ".repeat(lineno_w), |n| format!("{n:>lineno_w$}"));
                    let new_s = line
                        .new_lineno
                        .map_or_else(|| " ".repeat(lineno_w), |n| format!("{n:>lineno_w$}"));
                    spans.push(format!("{old_s} {new_s} ").dim());
                    prefix_w += lineno_w * 2 + 2;
                }
                let text = truncate(&clean(&line.text), width.saturating_sub(prefix_w));
                spans.push(Span::styled(sign, style));
                spans.push(Span::styled(text, style));
                Line::from(spans)
            }
        };
        out.push(RenderedRow {
            line: rendered,
            header_of: None,
        });
    }
}

fn render_split_hunk(
    hunk_lines: &[DiffLine],
    lineno_w: usize,
    width: usize,
    out: &mut Vec<RenderedRow>,
) {
    let left_w = width.saturating_sub(1) / 2;
    let right_w = width.saturating_sub(1 + left_w);
    // Decide once from the narrower side so both halves show or omit line numbers together.
    let show_num = left_w >= SPLIT_LINENO_MIN_WIDTH;
    let mut i = 0;
    while i < hunk_lines.len() {
        match hunk_lines[i].kind {
            DiffLineKind::Context => {
                let line = &hunk_lines[i];
                let mut spans = split_cell(Some(line), left_w, lineno_w, show_num, false);
                spans.push("│".dim());
                spans.extend(split_cell(Some(line), right_w, lineno_w, show_num, true));
                out.push(RenderedRow {
                    line: Line::from(spans),
                    header_of: None,
                });
                i += 1;
            }
            DiffLineKind::NoNewline => {
                out.push(RenderedRow {
                    line: Line::from(truncate(&clean(&hunk_lines[i].text), width))
                        .dim()
                        .italic(),
                    header_of: None,
                });
                i += 1;
            }
            DiffLineKind::Removed => {
                let rem_start = i;
                while i < hunk_lines.len() && hunk_lines[i].kind == DiffLineKind::Removed {
                    i += 1;
                }
                let add_start = i;
                while i < hunk_lines.len() && hunk_lines[i].kind == DiffLineKind::Added {
                    i += 1;
                }
                let removed = &hunk_lines[rem_start..add_start];
                let added = &hunk_lines[add_start..i];
                let rows = removed.len().max(added.len());
                for row in 0..rows {
                    let mut spans = split_cell(removed.get(row), left_w, lineno_w, show_num, false);
                    spans.push("│".dim());
                    spans.extend(split_cell(
                        added.get(row),
                        right_w,
                        lineno_w,
                        show_num,
                        true,
                    ));
                    out.push(RenderedRow {
                        line: Line::from(spans),
                        header_of: None,
                    });
                }
            }
            DiffLineKind::Added => {
                let add_start = i;
                while i < hunk_lines.len() && hunk_lines[i].kind == DiffLineKind::Added {
                    i += 1;
                }
                for line in &hunk_lines[add_start..i] {
                    let mut spans = split_cell(None, left_w, lineno_w, show_num, false);
                    spans.push("│".dim());
                    spans.extend(split_cell(Some(line), right_w, lineno_w, show_num, true));
                    out.push(RenderedRow {
                        line: Line::from(spans),
                        header_of: None,
                    });
                }
            }
        }
    }
}

fn split_cell(
    line: Option<&DiffLine>,
    width: usize,
    lineno_w: usize,
    show_num: bool,
    is_new: bool,
) -> Vec<Span<'static>> {
    let Some(line) = line else {
        return vec![" ".repeat(width).into()];
    };
    let (sign, style) = match line.kind {
        DiffLineKind::Added => ("+", Style::new().fg(Color::Green)),
        DiffLineKind::Removed => ("-", Style::new().fg(Color::Red)),
        DiffLineKind::Context => (" ", Style::new()),
        DiffLineKind::NoNewline => (" ", Style::new().dim()),
    };
    let mut spans = Vec::new();
    let mut used = 0usize;
    if show_num {
        let lineno = if is_new {
            line.new_lineno
        } else {
            line.old_lineno
        };
        let num = lineno.map_or_else(|| " ".repeat(lineno_w), |n| format!("{n:>lineno_w$}"));
        let num_text = format!("{num} ");
        used += num_text.width();
        spans.push(num_text.dim());
    }
    if used < width {
        spans.push(Span::styled(sign, style));
        used += 1;
    }
    let text_room = width.saturating_sub(used);
    let text = truncate(&clean(&line.text), text_room);
    used += text.width();
    spans.push(Span::styled(text, style));
    if used < width {
        spans.push(" ".repeat(width - used).into());
    }
    spans
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::{Position, Rect};
    use stead_protocol::request::{DiffTurnLabel, DiffTurnLabelKind};
    use stead_protocol::thread_log::TurnId;

    use super::{DiffDraw, DiffHit, draw, file_start_line, hit};
    use crate::app::diff::DiffView;
    use crate::config::DiffLayout;

    fn render_to_string(props: &DiffDraw<'_>, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, Rect::new(0, 0, width, height), props))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = Vec::new();
        for y in 0..height {
            let mut row = String::new();
            for x in 0..width {
                row.push_str(buffer[(x, y)].symbol());
            }
            out.push(row);
        }
        out.join("\n")
    }

    const SAMPLE: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 fn a() {
-    old();
+    new();
 }
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1 +1 @@
-v1
+v2
";

    #[test]
    fn renders_unified_and_split_layouts_labels_and_hits() {
        let mut view = DiffView::thread_panel();
        view.set_patch(
            SAMPLE.to_owned(),
            true,
            Some("origin/main".to_owned()),
            vec![DiffTurnLabel {
                turn_id: TurnId::new("t1"),
                kind: DiffTurnLabelKind::PulledAndMerged,
            }],
            &["*.lock".to_owned()],
        );
        let hints = [("P".to_owned(), "pager")];
        let unified = DiffDraw {
            view: &view,
            layout: DiffLayout::Unified,
            focused: true,
            hints: &hints,
        };
        let screen = render_to_string(&unified, 60, 18);
        assert!(screen.contains("vs origin/main"), "{screen}");
        assert!(screen.contains("Turn t1: pulled & merged"), "{screen}");
        assert!(screen.contains("truncated"), "{screen}");
        assert!(screen.contains("Cargo.lock"), "{screen}");
        assert!(screen.contains("(collapsed)"), "{screen}");
        assert!(screen.contains("-    old();"), "{screen}");
        assert!(screen.contains("+    new();"), "{screen}");
        assert!(
            !screen.contains("-v1"),
            "collapsed file hides hunks: {screen}"
        );

        let split = DiffDraw {
            layout: DiffLayout::Split,
            ..unified
        };
        let split_screen = render_to_string(&split, 60, 18);
        assert!(split_screen.contains("-    old();"), "{split_screen}");
        assert!(split_screen.contains("+    new();"), "{split_screen}");
        assert!(
            split_screen
                .lines()
                .any(|line| line.contains("-    old();") && line.contains("+    new();")),
            "split layout pairs removed and added lines on one row:\n{split_screen}"
        );

        let area = Rect::new(0, 0, 60, 18);
        // Header (0), tabs (1), meta (2..=4), file list (5..=6).
        assert_eq!(
            hit(&unified, area, Position::new(10, 1)),
            Some(DiffHit::Tab(1))
        );
        assert_eq!(
            hit(&unified, area, Position::new(1, 5)),
            Some(DiffHit::ToggleFile(0))
        );
        assert_eq!(
            hit(&unified, area, Position::new(10, 6)),
            Some(DiffHit::File(1))
        );
        assert!(file_start_line(&view, DiffLayout::Unified, 60, 1) > 0);
    }
}
