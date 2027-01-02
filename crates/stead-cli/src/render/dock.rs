//! Draws the dock above the composer: an open Question (one prompt at a time with numbered
//! choices, description and Markdown preview) or a Thread status banner (`waiting_for_reset`,
//! `setup_failed`, `interrupted`).

use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::thread::UsageLimitResume;
use stead_protocol::thread_log::InterruptReason;
use unicode_width::UnicodeWidthStr;

use super::ACCENT;
use super::highlight::Colors;
use super::hyperlink;
use super::markdown;
use crate::app::{
    BannerAction, DockHit, Docked, DockedQuestion, Hit, InterruptedBanner, ProfilePendingBanner,
    SetupFailedBanner, UsageLimitBanner, ViewState, choice_label, clean_inline, clean_multiline,
    dock_thread_context,
};
use crate::keymap::Action;
use crate::text::{truncate, wrap};

const QUESTION_COLOR: Color = Color::Yellow;
const USAGE_LIMIT_COLOR: Color = Color::LightRed;
const SETUP_FAILED_COLOR: Color = Color::Red;
const INTERRUPTED_COLOR: Color = Color::Yellow;
const PENDING_PROFILE_COLOR: Color = Color::Yellow;

/// One rendered dock line, with its clickable column spans and optional OSC 8 links.
struct DockLine {
    line: Line<'static>,
    clicks: Vec<(Range<usize>, DockHit)>,
    links: Vec<hyperlink::Link>,
}

impl DockLine {
    fn plain(line: Line<'static>) -> Self {
        Self {
            line,
            clicks: Vec::new(),
            links: Vec::new(),
        }
    }
}

/// How many rows the dock takes out of `room` rows above the composer and status line.
pub(super) fn height(view: &ViewState<'_>, width: u16, room: u16) -> u16 {
    if room < 3 || width < 8 {
        return 0;
    }
    let Some(docked) = view.dock() else {
        return 0;
    };
    let cap = max_dock_height(&docked, room);
    let lines = build_lines(
        view,
        &docked,
        Colors::Off,
        usize::from(width),
        usize::from(cap),
    );
    u16::try_from(lines.len()).unwrap_or(cap).min(cap)
}

/// Draws the dock in `area` (which starts at the Thread area's left edge, matching the composer
/// border's width).
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    if area.is_empty() || area.width < 8 {
        return;
    }
    let Some(docked) = view.dock() else {
        return;
    };
    let lines = build_lines(
        view,
        &docked,
        Colors::On,
        usize::from(area.width),
        usize::from(area.height),
    );
    let has_links = lines.iter().any(|l| !l.links.is_empty());
    if has_links {
        hyperlink::draw_lines(frame, lines.into_iter().map(|l| (l.line, l.links)), area);
    } else {
        let drawn: Vec<Line<'static>> = lines.into_iter().map(|l| l.line).collect();
        frame.render_widget(Paragraph::new(drawn), area);
    }
}

/// What a mouse click at `at` hits inside the dock `area`.
pub(super) fn hit(view: &ViewState<'_>, area: Rect, at: Position) -> Option<Hit> {
    if !area.contains(at) {
        return None;
    }
    let docked = view.dock()?;
    let lines = build_lines(
        view,
        &docked,
        Colors::Off,
        usize::from(area.width),
        usize::from(area.height),
    );
    let row = usize::from(at.y.checked_sub(area.y)?);
    let col = usize::from(at.x.checked_sub(area.x)?);
    let line = lines.get(row)?;
    for (cols, target) in &line.clicks {
        if cols.contains(&col) {
            return Some(Hit::Dock(target.clone()));
        }
    }
    None
}

/// Label placed in the composer's top border while a question is docked.
pub(super) fn composer_label(view: &ViewState<'_>) -> Option<String> {
    if !view.is_answering_question() {
        return None;
    }
    let q = view.docked_question()?;
    let mut parts = Vec::new();
    if q.prompt.free_text {
        parts.push(if q.prompt.choices.is_empty() {
            "Answer".to_owned()
        } else {
            "Other".to_owned()
        });
    } else {
        parts.push("Choices only".to_owned());
    }
    let choice_count = q.prompt.choices.len().min(9);
    if choice_count > 0 {
        let verb = if q.prompt.multi_select {
            "toggle"
        } else {
            "select"
        };
        let keys = if choice_count == 1 {
            "1".to_owned()
        } else {
            format!("1-{choice_count}")
        };
        parts.push(format!("{keys} {verb}"));
    }
    let submit_action = if view.focus == crate::app::Focus::Conversation {
        Action::Open
    } else {
        Action::Send
    };
    let action = if q.submitting {
        "sending…"
    } else if q.is_last() {
        "submit"
    } else {
        "next"
    };
    let context = dock_thread_context(view);
    if let Some(enter) = view.loaded.keymap.key_for(context, submit_action) {
        parts.push(format!("{enter} {action}"));
    } else {
        parts.push(action.to_owned());
    }
    Some(format!(" {} ", parts.join(" · ")))
}

fn max_dock_height(docked: &Docked<'_>, room: u16) -> u16 {
    match docked {
        Docked::Question(_) => {
            if room < 8 {
                room.saturating_sub(2).max(2)
            } else {
                (room * 3 / 5).max(4).min(room.saturating_sub(3))
            }
        }
        Docked::UsageLimit(_)
        | Docked::SetupFailed(_)
        | Docked::Interrupted(_)
        | Docked::ProfilePending(_) => room.saturating_sub(2).clamp(2, 7),
    }
}

fn build_lines(
    view: &ViewState<'_>,
    docked: &Docked<'_>,
    colors: Colors,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    if max_height == 0 || width < 4 {
        return Vec::new();
    }
    match docked {
        Docked::Question(q) => build_question_lines(view, q, colors, width, max_height),
        Docked::UsageLimit(b) => build_usage_limit_lines(view, b, width, max_height),
        Docked::SetupFailed(b) => build_setup_failed_lines(b, width, max_height),
        Docked::Interrupted(b) => build_interrupted_lines(b, width, max_height),
        Docked::ProfilePending(b) => build_profile_pending_lines(b, width, max_height),
    }
}

fn build_question_lines(
    view: &ViewState<'_>,
    q: &DockedQuestion<'_>,
    colors: Colors,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    let inner = width.saturating_sub(2).max(1);
    let mut lines = Vec::new();

    // Row 0: Top rule with title, step counter ("2 of 3"), and clickable right controls.
    let header = q.prompt.header.as_deref().and_then(clean_inline);
    let step_label = (q.total > 1).then(|| format!("{} of {}", q.step + 1, q.total));
    let left_title = match (header.as_deref(), step_label.as_deref()) {
        (Some(h), Some(s)) => format!("{h} · {s}"),
        (Some(h), None) => format!("Question · {h}"),
        (None, Some(s)) => format!("Question · {s}"),
        (None, None) => "Question".to_owned(),
    };

    let context = dock_thread_context(view);
    let key_dismiss = view.loaded.keymap.key_for(context, Action::DismissQuestion);
    let key_skip = view.loaded.keymap.key_for(context, Action::SkipQuestion);
    let mut controls: Vec<(String, String, DockHit)> = Vec::new();
    if q.step > 0 {
        controls.push(("← back".to_owned(), "←".to_owned(), DockHit::Back));
    }
    if !q.prompt.required {
        let (full, compact) = match key_skip {
            Some(key) => (format!("{key} skip"), key),
            None => ("skip".to_owned(), "skip".to_owned()),
        };
        controls.push((full, compact, DockHit::Skip));
    }
    let (full, compact) = match key_dismiss {
        Some(key) => (format!("{key} dismiss"), key),
        None => ("dismiss".to_owned(), "dismiss".to_owned()),
    };
    controls.push((full, compact, DockHit::Dismiss));

    lines.push(top_rule_with_controls(
        &left_title,
        step_label.as_deref(),
        &controls,
        QUESTION_COLOR,
        width,
    ));

    let body_budget = max_height.saturating_sub(1);
    if body_budget == 0 {
        return lines;
    }

    // Error lines (highest priority inside the body).
    let mut error_lines = Vec::new();
    if let Some(error) = q.error.and_then(clean_inline) {
        for (i, row) in wrap(&error, inner.saturating_sub(2).max(1))
            .into_iter()
            .take(2)
            .enumerate()
        {
            let prefix = if i == 0 { "✗ " } else { "  " };
            error_lines.push(bar_line(
                QUESTION_COLOR,
                vec![Span::styled(
                    format!("{prefix}{row}"),
                    Style::new().red().bold(),
                )],
            ));
        }
    }

    // Prompt text lines (sanitized, wrapped).
    let mut prompt_lines = Vec::new();
    let prompt_text = clean_multiline(&q.prompt.text).unwrap_or_default();
    let mut tag = Vec::new();
    if !q.prompt.required {
        tag.push("optional".to_owned());
    }
    if q.prompt.multi_select {
        match (q.prompt.min_choices, q.prompt.max_choices) {
            (Some(min), Some(max)) if min == max => tag.push(format!("pick {min}")),
            (Some(min), Some(max)) => tag.push(format!("pick {min}–{max}")),
            (Some(min), None) => tag.push(format!("pick at least {min}")),
            (None, Some(max)) => tag.push(format!("pick up to {max}")),
            (None, None) => tag.push("multi-select".to_owned()),
        }
    }
    let tag_suffix = if tag.is_empty() {
        String::new()
    } else {
        format!(" ({})", tag.join(", "))
    };
    let wrapped_prompt = if prompt_text.is_empty() {
        Vec::new()
    } else {
        wrap(&prompt_text, inner)
    };
    let max_prompt_rows = if q.prompt.choices.is_empty() {
        body_budget.saturating_sub(error_lines.len()).max(1)
    } else {
        // Leave room for choices below the prompt.
        let leave = q.prompt.choices.len().min(3);
        body_budget
            .saturating_sub(error_lines.len() + leave)
            .clamp(1, 3)
    };
    let last_idx = wrapped_prompt.len().min(max_prompt_rows).saturating_sub(1);
    for (idx, row) in wrapped_prompt.into_iter().take(max_prompt_rows).enumerate() {
        let mut spans = vec![Span::styled(row.clone(), Style::new().bold())];
        if idx == last_idx && !tag_suffix.is_empty() && row.width() + tag_suffix.width() <= inner {
            spans.push(Span::styled(tag_suffix.clone(), Style::new().dim()));
        }
        prompt_lines.push(bar_line(QUESTION_COLOR, spans));
    }
    if prompt_lines.is_empty() && !tag_suffix.is_empty() {
        prompt_lines.push(bar_line(
            QUESTION_COLOR,
            vec![Span::styled(
                tag_suffix.trim().to_owned(),
                Style::new().dim(),
            )],
        ));
    }

    // Selected choice detail (description + Markdown preview).
    let mut detail_lines: Vec<DockLine> = Vec::new();
    if let Some(choice) = q.detail_choice() {
        let desc = choice.description.as_deref().and_then(clean_multiline);
        let preview = choice.preview.as_deref().and_then(clean_multiline);
        let detail_room = inner.saturating_sub(2).max(1);
        if let Some(desc) = desc {
            for row in wrap(desc.trim(), detail_room) {
                detail_lines.push(bar_line(
                    QUESTION_COLOR,
                    vec![Span::raw("  "), Span::styled(row, Style::new().dim())],
                ));
            }
        }
        if let Some(preview) = preview {
            let rendered = markdown::render(&preview, false, colors, detail_room);
            for row in rendered {
                let mut spans = vec![
                    Span::styled("│ ", Style::new().fg(QUESTION_COLOR)),
                    Span::raw("  "),
                ];
                spans.extend(row.line.spans);
                let links = row.links.into_iter().map(|link| link.shifted(4)).collect();
                detail_lines.push(DockLine {
                    line: Line::from(spans),
                    clicks: Vec::new(),
                    links,
                });
            }
        }
    }

    // Allocate vertical budget: error -> prompt -> choices -> detail/preview.
    let used = error_lines.len() + prompt_lines.len();
    let remaining = body_budget.saturating_sub(used);

    let (choice_lines, detail_budget) = if q.prompt.choices.is_empty() || remaining == 0 {
        (Vec::new(), remaining)
    } else {
        let want_detail = detail_lines.len().min(remaining / 2);
        let choice_budget = remaining.saturating_sub(want_detail).max(1);
        let choices = build_choice_lines(q, inner, choice_budget);
        let leftover = remaining.saturating_sub(choices.len());
        (choices, leftover)
    };

    lines.extend(error_lines);
    lines.extend(prompt_lines);
    lines.extend(choice_lines);

    if detail_budget > 0 && !detail_lines.is_empty() {
        if detail_lines.len() <= detail_budget {
            lines.extend(detail_lines);
        } else {
            let keep = detail_budget.saturating_sub(1);
            lines.extend(detail_lines.into_iter().take(keep));
            lines.push(bar_line(
                QUESTION_COLOR,
                vec![Span::raw("  "), Span::styled("…", Style::new().dim())],
            ));
        }
    }

    lines.truncate(max_height);
    lines
}

fn build_choice_lines(q: &DockedQuestion<'_>, inner: usize, budget: usize) -> Vec<DockLine> {
    let total = q.prompt.choices.len();
    let visible = total.min(budget);
    let focus = q.focused_choice.min(total.saturating_sub(1));
    let first = if total <= visible {
        0
    } else {
        (focus + 1).saturating_sub(visible).min(total - visible)
    };
    let mut out = Vec::with_capacity(visible);
    for idx in first..first + visible {
        let choice = &q.prompt.choices[idx];
        let is_selected = q.selected.contains(&choice.id);
        let is_focused = q.show_detail && idx == focus;
        let pointer = if is_focused {
            Span::styled("› ", Style::new().fg(ACCENT).bold())
        } else {
            Span::raw("  ")
        };
        let num = if idx < 9 {
            format!("{} ", idx + 1)
        } else {
            "· ".to_owned()
        };
        let mark = match (q.prompt.multi_select, is_selected) {
            (true, true) => Span::styled("☑ ", Style::new().fg(ACCENT).bold()),
            (true, false) => Span::styled("☐ ", Style::new().dim()),
            (false, true) => Span::styled("● ", Style::new().fg(ACCENT).bold()),
            (false, false) => Span::styled("○ ", Style::new().dim()),
        };
        let label_raw = choice_label(choice);
        let prefix_w = pointer.width() + num.width() + mark.width();
        let label_room = inner.saturating_sub(prefix_w);
        let label = truncate(&label_raw, label_room);
        let label_w = label.width();
        let label_style = if is_selected {
            Style::new().bold()
        } else {
            Style::new()
        };
        let mut spans = vec![
            Span::styled("│ ", Style::new().fg(QUESTION_COLOR)),
            pointer,
            Span::styled(num, Style::new().fg(QUESTION_COLOR)),
            mark,
            Span::styled(label, label_style),
        ];
        // Show compact inline description for non-expanded choices if room allows.
        if !is_focused && let Some(desc) = choice.description.as_deref().and_then(clean_inline) {
            let desc_room = label_room.saturating_sub(label_w + 2);
            if desc_room >= 8 {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(truncate(&desc, desc_room), Style::new().dim()));
            }
        }
        out.push(DockLine {
            line: Line::from(spans),
            clicks: vec![(2..inner + 2, DockHit::Choice(idx))],
            links: Vec::new(),
        });
    }
    out
}

fn build_banner_lines(
    title: &str,
    color: Color,
    body: &str,
    error: Option<&str>,
    actions: &[BannerAction],
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    let inner = width.saturating_sub(2).max(1);
    let mut lines = vec![simple_top_rule(title, color, width)];
    for row in wrap(body, inner).into_iter().take(2) {
        lines.push(bar_line(color, vec![Span::raw(row)]));
    }
    if let Some(err) = error.and_then(clean_inline) {
        for row in wrap(&err, inner.saturating_sub(2).max(1))
            .into_iter()
            .take(1)
        {
            lines.push(bar_line(
                color,
                vec![Span::styled(format!("✗ {row}"), Style::new().red().bold())],
            ));
        }
    }
    lines.extend(action_button_lines(color, actions, inner));
    lines.truncate(max_height);
    lines
}

fn build_usage_limit_lines(
    view: &ViewState<'_>,
    banner: &UsageLimitBanner<'_>,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    let status_text = match (&banner.resume, banner.resets_at) {
        (
            Some(UsageLimitResume::Scheduled {
                resume_at,
                retry: 0,
            }),
            _,
        ) => {
            format!(
                "Scheduled to resume at {}",
                view.format_reset_time(*resume_at)
            )
        }
        (Some(UsageLimitResume::Scheduled { resume_at, retry }), _) => {
            let which = if *retry <= 3 {
                format!("retry {retry} of 3")
            } else {
                format!("retry {retry}")
            };
            format!(
                "Resume refused · {which} at {}",
                view.format_reset_time(*resume_at)
            )
        }
        (Some(UsageLimitResume::Refused), _) => {
            "Scheduled resume was refused after retries.".to_owned()
        }
        (None, Some(resets_at)) => {
            format!(
                "Usage limit reached · resets at {}",
                view.format_reset_time(resets_at)
            )
        }
        (None, None) => "Usage limit reached · reset time unknown".to_owned(),
        (Some(_), _) => "Usage limit reached".to_owned(),
    };
    build_banner_lines(
        "Usage limit",
        USAGE_LIMIT_COLOR,
        &with_note(status_text, &banner.pending),
        banner.error,
        &banner.actions(),
        width,
        max_height,
    )
}

fn build_setup_failed_lines(
    banner: &SetupFailedBanner<'_>,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    build_banner_lines(
        "Worktree setup failed",
        SETUP_FAILED_COLOR,
        "Setup command failed; messages wait until resolved.",
        banner.error,
        &banner.actions(),
        width,
        max_height,
    )
}

fn build_interrupted_lines(
    banner: &InterruptedBanner<'_>,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    let msg = match banner.reason {
        Some(InterruptReason::User) => "The last Turn was interrupted by you.",
        Some(InterruptReason::SteadyRestart) => "The last Turn was interrupted (Steady restarted).",
        Some(InterruptReason::HolderLost) => "The last Turn was interrupted (holder lost).",
        None => "The last Turn was interrupted.",
    };
    build_banner_lines(
        "Turn interrupted",
        INTERRUPTED_COLOR,
        &with_note(msg.to_owned(), &banner.pending),
        banner.error,
        &banner.actions(),
        width,
        max_height,
    )
}

/// A banner's text, with what it says of a profile change that waits.
fn with_note(text: String, pending: &ProfilePendingBanner<'_>) -> String {
    match pending.note() {
        Some(note) => format!("{text} {note}"),
        None => text,
    }
}

fn build_profile_pending_lines(
    banner: &ProfilePendingBanner<'_>,
    width: usize,
    max_height: usize,
) -> Vec<DockLine> {
    let (title, msg) = match banner.switch_to {
        Some(profile) => (
            "Profile switch pending",
            format!("Switches to {profile} once the Background work finishes."),
        ),
        None => (
            "Profile settings pending",
            "Changed settings apply once the Background work finishes.".to_owned(),
        ),
    };
    build_banner_lines(
        title,
        PENDING_PROFILE_COLOR,
        &msg,
        None,
        &banner.actions(),
        width,
        max_height,
    )
}

/// Renders numbered clickable banner action buttons (`[1] Label  [2] Label`), wrapping onto
/// additional rows cleanly when narrow.
fn action_button_lines(color: Color, actions: &[BannerAction], inner: usize) -> Vec<DockLine> {
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = vec![Span::styled("│ ", Style::new().fg(color))];
    let mut clicks: Vec<(Range<usize>, DockHit)> = Vec::new();
    let mut col = 2usize;

    for (idx, &action) in actions.iter().enumerate() {
        let key_str = format!("[{}]", idx + 1);
        let label = action.label();
        let pill_w = key_str.width() + 1 + label.width();
        let gap = if col > 2 { 3 } else { 0 };
        if col > 2 && col - 2 + gap + pill_w > inner {
            lines.push(DockLine {
                line: Line::from(spans),
                clicks,
                links: Vec::new(),
            });
            spans = vec![Span::styled("│ ", Style::new().fg(color))];
            clicks = Vec::new();
            col = 2;
        } else if gap > 0 {
            spans.push(Span::raw("   "));
            col += gap;
        }
        let start = col;
        let max_label = inner.saturating_sub(col - 2 + key_str.width() + 1);
        let shown_label = truncate(label, max_label);
        let end = start + key_str.width() + 1 + shown_label.width();
        spans.push(Span::styled(key_str, Style::new().fg(color).bold()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(shown_label, Style::new().bold()));
        clicks.push((start..end, DockHit::Banner(action)));
        col = end;
    }

    if spans.len() > 1 {
        lines.push(DockLine {
            line: Line::from(spans),
            clicks,
            links: Vec::new(),
        });
    }
    lines
}

fn bar_line(color: Color, mut content: Vec<Span<'static>>) -> DockLine {
    content.insert(0, Span::styled("│ ", Style::new().fg(color)));
    DockLine::plain(Line::from(content))
}

fn simple_top_rule(title: &str, color: Color, width: usize) -> DockLine {
    let lead = "── ";
    let tail = " ";
    let room = width.saturating_sub(lead.width() + tail.width() + 2);
    let title = truncate(title, room);
    let fill = width.saturating_sub(lead.width() + title.width() + tail.width());
    let rule = Style::new().fg(color);
    DockLine::plain(Line::from(vec![
        Span::styled(lead, rule),
        Span::styled(title, rule.bold()),
        Span::styled(tail, rule),
        Span::styled("─".repeat(fill), rule),
    ]))
}

fn top_rule_with_controls(
    title: &str,
    step_label: Option<&str>,
    controls: &[(String, String, DockHit)],
    color: Color,
    width: usize,
) -> DockLine {
    let rule = Style::new().fg(color);
    let lead = "── ";
    // Decide full vs compact control labels so the title (and step counter) stay legible.
    let full_w: usize = controls.iter().map(|(f, _, _)| f.width()).sum::<usize>()
        + controls.len().saturating_sub(1) * 3;
    let compact_w: usize = controls.iter().map(|(_, c, _)| c.width()).sum::<usize>()
        + controls.len().saturating_sub(1) * 3;
    let min_title = step_label.map_or(8, |s| s.width() + 4);
    let use_compact = lead.width() + min_title + 3 + full_w + 3 > width;
    let labels: Vec<(&str, &DockHit)> = controls
        .iter()
        .map(|(f, c, hit)| (if use_compact { c.as_str() } else { f.as_str() }, hit))
        .collect();
    let controls_w = if use_compact { compact_w } else { full_w };
    let show_controls = lead.width() + min_title + 2 + controls_w + 3 <= width;

    if !show_controls {
        return simple_top_rule(title, color, width);
    }

    let title_room = width.saturating_sub(lead.width() + 3 + controls_w + 3);
    let shown_title = if title.width() <= title_room {
        title.to_owned()
    } else if let Some(step) = step_label
        && step.width() <= title_room
    {
        // Keep the "2 of 3" counter intact while truncating any prefix header.
        let prefix_room = title_room.saturating_sub(step.width() + 3);
        if prefix_room >= 3 {
            let prefix = title
                .strip_suffix(step)
                .unwrap_or(title)
                .trim_end_matches([' ', '·']);
            format!("{} · {step}", truncate(prefix, prefix_room))
        } else {
            step.to_owned()
        }
    } else {
        truncate(title, title_room)
    };

    let mut spans = vec![
        Span::styled(lead, rule),
        Span::styled(shown_title.clone(), rule.bold()),
        Span::styled(" ", rule),
    ];
    let left_w = lead.width() + shown_title.width() + 1;
    let right_total = 1 + controls_w + 3;
    let fill = width.saturating_sub(left_w + right_total).max(1);
    spans.push(Span::styled("─".repeat(fill), rule));
    spans.push(Span::styled(" ", rule));

    let mut col = left_w + fill + 1;
    let mut clicks = Vec::new();
    for (idx, (label, hit)) in labels.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::new().dim()));
            col += 3;
        }
        let end = col + label.width();
        spans.push(Span::styled(label.to_owned(), Style::new().dim()));
        clicks.push((col..end, (*hit).clone()));
        col = end;
    }
    let tail_fill = width.saturating_sub(col);
    if tail_fill > 0 {
        spans.push(Span::styled(" ", rule));
        if tail_fill > 1 {
            spans.push(Span::styled("─".repeat(tail_fill - 1), rule));
        }
    }

    DockLine {
        line: Line::from(spans),
        clicks,
        links: Vec::new(),
    }
}
