//! Draws the full-screen three-step local-Environment welcome wizard.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::harness::HarnessBinary;
use stead_protocol::migration::T3OverlayReport;
use unicode_width::UnicodeWidthStr;

use super::{ACCENT, horizontal, spread};
use crate::app::ViewState;
use crate::app::welcome::{
    HarnessMigration, MigrationMode, MigrationPhase, ProjectSection, RootPreview, SourceTotals,
    Welcome, WelcomeStep,
};
use crate::text::{one_line, truncate, truncate_start};

/// Width below which the header and rows switch to compact formatting.
const COMPACT: u16 = 74;

/// Draws the welcome wizard across `frame`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, welcome: &Welcome) {
    let area = frame.area();
    let [header, rule, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, welcome, header);
    frame.render_widget(horizontal(rule, false), rule);

    let inner = Rect {
        x: body.x.saturating_add(1),
        width: body.width.saturating_sub(2),
        ..body
    };
    if !inner.is_empty() {
        match welcome.step {
            WelcomeStep::Harnesses => draw_harnesses(frame, welcome, inner),
            WelcomeStep::Migration => draw_migration(frame, welcome, inner),
            WelcomeStep::Projects => draw_projects(frame, welcome, inner),
        }
    }

    draw_footer(frame, view, welcome, footer);
}

fn draw_header(frame: &mut Frame<'_>, welcome: &Welcome, area: Rect) {
    let compact = area.width < COMPACT;
    let mut left = vec![" Welcome ".fg(ACCENT).reversed(), "  ".into()];
    for (idx, step) in WelcomeStep::ALL.into_iter().enumerate() {
        if idx > 0 {
            left.push("  ".into());
        }
        let label = if compact {
            if step == welcome.step {
                format!("[{}]", step.number())
            } else {
                step.number().to_string()
            }
        } else if step == welcome.step {
            format!("[{} {}]", step.number(), step.title())
        } else {
            format!("{} {}", step.number(), step.title())
        };
        let span = if step == welcome.step {
            label.bold().fg(ACCENT)
        } else {
            label.dim()
        };
        left.push(span);
    }
    let right = if area.width >= 76 {
        vec!["local Environment ".dim()]
    } else {
        Vec::new()
    };
    frame.render_widget(spread(left, right, area.width), area);
}

fn draw_footer(frame: &mut Frame<'_>, view: &ViewState<'_>, welcome: &Welcome, area: Rect) {
    if view.after_prefix {
        let line = spread(
            vec![" PREFIX ".fg(Color::Black).bg(ACCENT).bold()],
            Vec::new(),
            area.width,
        );
        frame.render_widget(line, area);
        return;
    }
    let compact = area.width < COMPACT;
    let hints = match welcome.step {
        WelcomeStep::Harnesses => {
            let mut parts = vec![if compact { "j/k" } else { "j/k move" }];
            if welcome.can_sign_in_selected() {
                parts.push(if compact {
                    "i sign in"
                } else {
                    "i/Enter sign in"
                });
            }
            if welcome
                .selected_harness()
                .is_some_and(|h| h.profiles.len() > 1)
            {
                parts.push(if compact { "p prof" } else { "p profile" });
            }
            parts.push(if compact { "r" } else { "r re-run" });
            parts.push("n next");
            parts.push("s skip");
            parts.join(" · ")
        }
        WelcomeStep::Migration => {
            if compact {
                "j/k · Space · m run · n next · s skip · b back".to_owned()
            } else if area.width < 92 {
                "j/k · Space · a all · t T3 · m run · r · n next · s skip · b back".to_owned()
            } else {
                "j/k move · Space toggle · a all · t T3 · m migrate · r re-run · n next · s skip · b back"
                    .to_owned()
            }
        }
        WelcomeStep::Projects => {
            if welcome.editing_input {
                "type text · Enter save/clone · Esc done".to_owned()
            } else if compact {
                "Tab · Enter · f finish · s skip · b back".to_owned()
            } else if area.width < 84 {
                "Tab · Enter · h/l depth · r refresh · f finish · s skip · b back".to_owned()
            } else {
                "Tab section · Enter action · h/l depth · r refresh · f finish · s skip · b back"
                    .to_owned()
            }
        }
    };
    let line = truncate(&format!(" {hints}"), area.width.into());
    frame.render_widget(Line::from(line.dim()), area);
}

fn draw_message(frame: &mut Frame<'_>, welcome: &Welcome, area: Rect) {
    let Some((is_error, text)) = &welcome.message else {
        return;
    };
    let line = truncate(&one_line(text), area.width.into());
    let span = if *is_error { line.red() } else { line.green() };
    frame.render_widget(Line::from(span), area);
}

fn draw_harnesses(frame: &mut Frame<'_>, welcome: &Welcome, area: Rect) {
    let msg_rows = u16::from(welcome.message.is_some());
    let detail_rows = 3u16.min(area.height.saturating_sub(4));
    let [subtitle, list_area, msg_area, detail_rule, detail_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(msg_rows),
        Constraint::Length(u16::from(detail_rows > 0)),
        Constraint::Length(detail_rows),
    ])
    .areas(area);

    let sub = if welcome.harnesses_loading && !welcome.harnesses.is_empty() {
        "Step 1 of 3 · Harnesses (refreshing…)"
    } else {
        "Step 1 of 3 · Harnesses on this machine"
    };
    frame.render_widget(
        Line::from(truncate(sub, subtitle.width.into()).bold()),
        subtitle,
    );

    if let Some(error) = &welcome.harnesses_error {
        let lines = vec![
            Line::from(
                truncate(
                    &format!("Could not list Harnesses: {error}"),
                    list_area.width.into(),
                )
                .red(),
            ),
            Line::from("Press r to retry or s to skip.".dim()),
        ];
        frame.render_widget(Paragraph::new(lines), list_area);
    } else if welcome.harnesses_loading && welcome.harnesses.is_empty() {
        let lines = vec![
            Line::from("Checking installed Harnesses…".dim()),
            Line::from("Probing versions can take up to 10s per Harness.".dim()),
        ];
        frame.render_widget(Paragraph::new(lines), list_area);
    } else {
        let sorted = welcome.sorted_harnesses();
        let height = usize::from(list_area.height);
        let skip = scroll_offset(welcome.harness_selected, height);
        let mut lines = Vec::new();
        for (idx, harness) in sorted.iter().enumerate().skip(skip).take(height) {
            let selected = idx == welcome.harness_selected;
            let cursor = if selected {
                "▸ ".fg(ACCENT).bold()
            } else {
                "  ".into()
            };
            let (dot, right) = match &harness.binary {
                HarnessBinary::Found {
                    version: Some(version),
                    tested: true,
                    ..
                } => (
                    "● ".green(),
                    vec![format!("{version} ").into(), "[tested]".green()],
                ),
                HarnessBinary::Found {
                    version: Some(version),
                    tested: false,
                    ..
                } => (
                    "● ".yellow(),
                    vec![format!("{version} ").into(), "[untested]".yellow()],
                ),
                HarnessBinary::Found { version: None, .. } => {
                    ("● ".yellow(), vec!["version unknown".yellow()])
                }
                HarnessBinary::Missing {
                    looked_for: Some(binary),
                } => ("○ ".dim(), vec![format!("missing ({binary})").dim()]),
                HarnessBinary::Missing { looked_for: None } => ("○ ".dim(), vec!["missing".dim()]),
            };
            let name = if selected {
                one_line(&harness.name).bold()
            } else if matches!(harness.binary, HarnessBinary::Found { .. }) {
                one_line(&harness.name).into()
            } else {
                one_line(&harness.name).dim()
            };
            lines.push(spread(vec![cursor, dot, name], right, list_area.width));
        }
        if sorted.is_empty() {
            lines.push(Line::from("No Harnesses reported.".dim()));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    draw_message(frame, welcome, msg_area);
    if detail_rows > 0 {
        frame.render_widget(horizontal(detail_rule, false), detail_rule);
        if let Some(harness) = welcome.selected_harness() {
            let mut detail = Vec::new();
            match &harness.binary {
                HarnessBinary::Found { path, .. } => {
                    detail.push(Line::from(
                        truncate(&format!("path: {path}"), detail_area.width.into()).dim(),
                    ));
                }
                HarnessBinary::Missing {
                    looked_for: Some(binary),
                } => {
                    detail.push(Line::from(
                        truncate(
                            &format!("binary `{binary}` not found on PATH"),
                            detail_area.width.into(),
                        )
                        .dim(),
                    ));
                }
                HarnessBinary::Missing { looked_for: None } => {
                    detail.push(Line::from("no binary configured".dim()));
                }
            }
            if let Some(tested) = &harness.tested_versions {
                detail.push(Line::from(
                    truncate(
                        &format!("tested versions: {tested}"),
                        detail_area.width.into(),
                    )
                    .dim(),
                ));
            }
            if harness.signs_in
                && let Some(profile) = welcome.selected_profile(harness)
            {
                let suffix = if harness.profiles.len() > 1 {
                    format!(
                        " ({}/{}, p cycles)",
                        (welcome.profile_choice % harness.profiles.len()) + 1,
                        harness.profiles.len()
                    )
                } else {
                    String::new()
                };
                detail.push(Line::from(truncate(
                    &format!("sign-in profile: {}{suffix}", profile.slug),
                    detail_area.width.into(),
                )));
            }
            frame.render_widget(Paragraph::new(detail), detail_area);
        }
    }
}

fn draw_migration(frame: &mut Frame<'_>, welcome: &Welcome, area: Rect) {
    let msg_rows = u16::from(welcome.message.is_some());
    let detail_rows = 4u16.min(area.height.saturating_sub(7));
    let [
        subtitle,
        t3_area,
        list_area,
        total_area,
        msg_area,
        detail_rule,
        detail_area,
    ] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(msg_rows),
        Constraint::Length(u16::from(detail_rows > 0)),
        Constraint::Length(detail_rows),
    ])
    .areas(area);

    let sub = match &welcome.migration_mode {
        MigrationMode::DryRunning {
            active,
            done,
            total,
            ..
        } => {
            let who = active
                .and_then(|idx| welcome.migrations.get(idx))
                .map(|m| m.label)
                .unwrap_or("…");
            format!("Step 2 of 3 · Dry run {done}/{total} · scanning {who}…")
        }
        MigrationMode::Running {
            active,
            done,
            total,
            ..
        } => {
            let who = active
                .and_then(|idx| welcome.migrations.get(idx))
                .map(|m| m.label)
                .unwrap_or("…");
            format!("Step 2 of 3 · Migrating {done}/{total} · {who}…")
        }
        MigrationMode::Finished { failed: 0 } => "Step 2 of 3 · Migration complete".to_owned(),
        MigrationMode::Finished { failed } => {
            format!("Step 2 of 3 · Migration finished ({failed} failed)")
        }
        MigrationMode::Idle => "Step 2 of 3 · Migration (choose Harnesses)".to_owned(),
    };
    frame.render_widget(
        Line::from(truncate(&sub, subtitle.width.into()).bold()),
        subtitle,
    );

    let t3_line = if !welcome.t3_overlay_enabled {
        "T3 store: disabled".dim()
    } else {
        match &welcome.t3_overlay {
            Some(T3OverlayReport::Used { problems }) if problems.is_empty() => {
                "T3 store: supported (used)".green()
            }
            Some(T3OverlayReport::Used { problems }) => {
                let count: u64 = problems.iter().map(|p| p.count).sum();
                format!("T3 store: supported (used, {count} problem(s))").yellow()
            }
            Some(T3OverlayReport::Skipped { reason }) => {
                format!("T3 store: unsupported — {}", one_line(reason)).yellow()
            }
            Some(T3OverlayReport::NotFound) => "T3 store: not found".dim(),
            None => "T3 store: checking…".dim(),
        }
    };
    frame.render_widget(
        Line::from(truncate(&t3_line.content, t3_area.width.into())).style(t3_line.style),
        t3_area,
    );

    let height = usize::from(list_area.height);
    let skip = scroll_offset(welcome.migration_selected, height);
    let compact = list_area.width < COMPACT;
    let mut lines = Vec::new();
    for (idx, item) in welcome
        .migrations
        .iter()
        .enumerate()
        .skip(skip)
        .take(height)
    {
        let selected = idx == welcome.migration_selected;
        let cursor = if selected {
            "▸ ".fg(ACCENT).bold()
        } else {
            "  ".into()
        };
        let check = if item.selected { "[x] " } else { "[ ] " };
        let label = if selected {
            item.label.bold()
        } else {
            item.label.into()
        };
        let right = migration_row_right(item, compact);
        lines.push(spread(
            vec![cursor, check.into(), label],
            right,
            list_area.width,
        ));
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    let totals = welcome.migration_totals();
    let total_text = if compact {
        format!(
            "Total: {}s {}t {}p +{} {}d {} flag",
            totals.sessions,
            totals.new_threads,
            totals.new_projects,
            totals.records_appended,
            totals.duplicates_collapsed,
            totals.flagged,
        )
    } else if total_area.width < 86 {
        format!(
            "Total: {}s {}t {}p · +{} appended · {} dup · {} flag",
            totals.sessions,
            totals.new_threads,
            totals.new_projects,
            totals.records_appended,
            totals.duplicates_collapsed,
            totals.flagged,
        )
    } else {
        format!(
            "Total: {} sessions · {} threads · {} projects · {} appended · {} dupes · {} flagged",
            totals.sessions,
            totals.new_threads,
            totals.new_projects,
            totals.records_appended,
            totals.duplicates_collapsed,
            totals.flagged,
        )
    };
    frame.render_widget(
        Line::from(truncate(&total_text, total_area.width.into()).dim()),
        total_area,
    );

    draw_message(frame, welcome, msg_area);
    if detail_rows > 0 {
        frame.render_widget(horizontal(detail_rule, false), detail_rule);
        if let Some(item) = welcome.migrations.get(welcome.migration_selected) {
            let mut detail = Vec::new();
            let t = item.totals();
            let failed = matches!(&item.phase, MigrationPhase::Failed { .. });
            if let MigrationPhase::Failed { message: err, .. } = &item.phase {
                detail.push(Line::from(
                    truncate(
                        &format!("error: {}", one_line(err)),
                        detail_area.width.into(),
                    )
                    .red(),
                ));
            }
            let show_counts = !failed || !t.is_empty();
            let sources = item.display_sources();
            let homes_line = sources.and_then(|sources| {
                let homes: Vec<String> = sources
                    .iter()
                    .map(|s| match &s.failed {
                        Some(err) => {
                            let cleaned = one_line(err);
                            let trimmed = cleaned.trim();
                            if trimmed.is_empty() {
                                format!("{} (failed)", one_line(&s.home))
                            } else {
                                format!("{} (failed: {trimmed})", one_line(&s.home))
                            }
                        }
                        None => one_line(&s.home),
                    })
                    .collect();
                (!homes.is_empty()).then(|| {
                    Line::from(
                        truncate(
                            &format!("homes: {}", homes.join(", ")),
                            detail_area.width.into(),
                        )
                        .dim(),
                    )
                })
            });
            let flagged_line = sources.and_then(|sources| {
                let flagged_preview: Vec<String> = sources
                    .iter()
                    .filter(|s| s.failed.is_none())
                    .flat_map(|s| s.flagged.iter())
                    .take(2)
                    .map(|f| format!("{}: {}", one_line(&f.session_id), one_line(&f.reason)))
                    .collect();
                (!flagged_preview.is_empty()).then(|| {
                    Line::from(
                        truncate(
                            &format!("flagged: {}", flagged_preview.join("; ")),
                            detail_area.width.into(),
                        )
                        .yellow(),
                    )
                })
            });
            if show_counts {
                let (summary, extra) = if detail_area.width < COMPACT {
                    (
                        format!(
                            "{}: {}s · {}t · {}p · +{} · {} dup",
                            item.label,
                            t.sessions,
                            t.new_threads,
                            t.new_projects,
                            t.records_appended,
                            t.duplicates_collapsed,
                        ),
                        format!(
                            "writing: {} · empty: {} · skip: {} · miss: {} · flag: {}",
                            t.being_written, t.empty, t.skipped, t.missing_content, t.flagged
                        ),
                    )
                } else {
                    (
                        format!(
                            "{}: {} sessions · {} threads · {} projects · {} appended · {} dupes",
                            item.label,
                            t.sessions,
                            t.new_threads,
                            t.new_projects,
                            t.records_appended,
                            t.duplicates_collapsed,
                        ),
                        format!(
                            "being written: {} · empty: {} · skipped: {} · missing content: {} · flagged: {}",
                            t.being_written, t.empty, t.skipped, t.missing_content, t.flagged
                        ),
                    )
                };
                detail.push(Line::from(truncate(&summary, detail_area.width.into())));
                let reserved =
                    usize::from(homes_line.is_some()) + usize::from(flagged_line.is_some());
                let show_extra = !failed
                    || (t.has_extra() && detail.len() + 1 + reserved <= usize::from(detail_rows));
                if show_extra {
                    detail.push(Line::from(truncate(&extra, detail_area.width.into()).dim()));
                }
            }
            if let Some(line) = homes_line {
                detail.push(line);
            }
            if let Some(line) = flagged_line {
                detail.push(line);
            }
            frame.render_widget(Paragraph::new(detail), detail_area);
        }
    }
}

fn migration_row_right(item: &HarnessMigration, compact: bool) -> Vec<Span<'static>> {
    match &item.phase {
        MigrationPhase::Pending => vec!["pending".dim()],
        MigrationPhase::Scanning => vec!["scanning…".fg(ACCENT)],
        MigrationPhase::Migrating => vec!["migrating…".fg(ACCENT)],
        MigrationPhase::Failed { .. } => {
            let t = item.totals();
            if t.is_empty() {
                vec!["failed".red()]
            } else {
                migration_counts_spans("failed ".red(), t, compact)
            }
        }
        MigrationPhase::Ready => migration_counts_spans("".into(), item.totals(), compact),
        MigrationPhase::Done => migration_counts_spans("done ".green(), item.totals(), compact),
    }
}

fn migration_counts_spans(
    state: Span<'static>,
    t: SourceTotals,
    compact: bool,
) -> Vec<Span<'static>> {
    if compact {
        let flag = if t.flagged > 0 {
            format!(" {}!", t.flagged).yellow()
        } else {
            "".into()
        };
        vec![
            state,
            format!("{}s {}t {}p", t.sessions, t.new_threads, t.new_projects).into(),
            flag,
        ]
    } else {
        let flag = if t.flagged > 0 {
            format!("  {} flag", t.flagged).yellow()
        } else {
            "".into()
        };
        vec![
            state,
            format!(
                "{}s {}t {}p  +{}  {} dup",
                t.sessions,
                t.new_threads,
                t.new_projects,
                t.records_appended,
                t.duplicates_collapsed
            )
            .into(),
            flag,
        ]
    }
}

fn draw_projects(frame: &mut Frame<'_>, welcome: &Welcome, area: Rect) {
    let msg_rows = u16::from(welcome.message.is_some());
    let [subtitle, root_area, browse_area, clone_area, msg_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(4),
        Constraint::Fill(1),
        Constraint::Length(2),
        Constraint::Length(msg_rows),
    ])
    .areas(area);

    frame.render_widget(
        Line::from(
            truncate(
                "Step 3 of 3 · Projects and Project roots",
                subtitle.width.into(),
            )
            .bold(),
        ),
        subtitle,
    );

    // 1. Project root path, depth, live preview.
    let [root_line, depth_line, preview_line, saved_line] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(root_area);

    let on_path = welcome.project_section == ProjectSection::RootPath;
    let on_depth = welcome.project_section == ProjectSection::RootDepth;
    let path_prefix = if on_path {
        "▸ Root path: "
    } else {
        "  Root path: "
    };
    let path_display = if welcome.root_path.is_empty() && !welcome.editing_input {
        "~/Projects (none found — e to type)".to_owned()
    } else {
        welcome.root_path.clone()
    };
    let path_style = if on_path && welcome.editing_input {
        Style::new().fg(ACCENT).bold()
    } else if on_path {
        Style::new().bold()
    } else {
        Style::new()
    };
    let path_text = truncate(
        &format!("{path_prefix}{path_display}"),
        root_line.width.into(),
    );
    frame.render_widget(Line::from(Span::styled(path_text, path_style)), root_line);
    if on_path && welcome.editing_input {
        let col = path_prefix.width() + welcome.root_path.width();
        if let Ok(col) = u16::try_from(col)
            && col < root_line.width
        {
            frame.set_cursor_position(Position::new(root_line.x + col, root_line.y));
        }
    }

    let depth_prefix = if on_depth {
        "▸ Depth:     "
    } else {
        "  Depth:     "
    };
    let depth_span = format!(
        "{depth_prefix}‹ {} › (1–3, Enter saves)",
        welcome.root_depth
    );
    let depth_style = if on_depth {
        Style::new().fg(ACCENT).bold()
    } else {
        Style::new()
    };
    frame.render_widget(
        Line::from(Span::styled(
            truncate(&depth_span, depth_line.width.into()),
            depth_style,
        )),
        depth_line,
    );

    let preview_text = match &welcome.root_preview {
        RootPreview::Empty => "  Preview: enter a directory path".to_owned(),
        RootPreview::Scanning => "  Preview: scanning…".to_owned(),
        RootPreview::Error(err) => format!("  Preview: {}", one_line(err)),
        RootPreview::Found(repos) if repos.is_empty() => {
            format!(
                "  Preview: no git repos found at depth {}",
                welcome.root_depth
            )
        }
        RootPreview::Found(repos) => {
            let shown: Vec<&str> = repos.iter().take(6).map(String::as_str).collect();
            let more = repos.len().saturating_sub(shown.len());
            let suffix = if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            };
            format!(
                "  Preview ({} repos): {}{suffix}",
                repos.len(),
                shown.join(", ")
            )
        }
    };
    let preview_style = if matches!(welcome.root_preview, RootPreview::Error(_)) {
        Style::new().yellow()
    } else {
        Style::new().dim()
    };
    frame.render_widget(
        Line::from(Span::styled(
            truncate(&preview_text, preview_line.width.into()),
            preview_style,
        )),
        preview_line,
    );

    let saved_text = if welcome.saved_roots.is_empty() {
        "  Saved roots: none yet".to_owned()
    } else {
        let items: Vec<String> = welcome
            .saved_roots
            .iter()
            .map(|(p, d)| format!("{} (d{d})", one_line(p)))
            .collect();
        format!("  Saved roots: {}", items.join(", "))
    };
    frame.render_widget(
        Line::from(truncate(&saved_text, saved_line.width.into()).dim()),
        saved_line,
    );

    // 2. Directory picker.
    let on_browse = welcome.project_section == ProjectSection::BrowseRepos;
    if browse_area.height >= 2 {
        let [browse_hdr, browse_list] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(browse_area);
        let dir_prefix = if on_browse {
            "▸ Browse: "
        } else {
            "  Browse: "
        };
        let room = usize::from(browse_hdr.width).saturating_sub(dir_prefix.width());
        let shown_dir = truncate_start(&welcome.browse_path, room);
        let hdr_style = if on_browse {
            Style::new().fg(ACCENT).bold()
        } else {
            Style::new().bold()
        };
        frame.render_widget(
            Line::from(Span::styled(format!("{dir_prefix}{shown_dir}"), hdr_style)),
            browse_hdr,
        );

        let height = usize::from(browse_list.height);
        let skip = scroll_offset(welcome.browse_selected, height);
        let mut lines = Vec::new();
        if welcome.browse_loading {
            lines.push(Line::from("  Reading directory…".dim()));
        } else if let Some(err) = &welcome.browse_error {
            lines.push(Line::from(
                truncate(&format!("  {err}"), browse_list.width.into()).red(),
            ));
        } else {
            for idx in skip..(welcome.browse_entries.len() + 1).min(skip + height) {
                let selected = on_browse && idx == welcome.browse_selected;
                let cursor = if selected {
                    "  ▸ ".fg(ACCENT).bold()
                } else {
                    "    ".into()
                };
                let (name, badge) = if idx == 0 {
                    ("../".to_owned(), Vec::new())
                } else {
                    let entry = &welcome.browse_entries[idx - 1];
                    let badge = if entry.is_git_repo {
                        vec!["[git]".green()]
                    } else {
                        Vec::new()
                    };
                    (format!("{}/", one_line(&entry.name)), badge)
                };
                let label = if selected { name.bold() } else { name.into() };
                lines.push(spread(vec![cursor, label], badge, browse_list.width));
            }
        }
        frame.render_widget(Paragraph::new(lines), browse_list);
    }

    // 3. Clone repository.
    let on_clone = welcome.project_section == ProjectSection::CloneSource;
    let [clone_line, added_line] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(clone_area);
    let clone_prefix = if on_clone {
        "▸ Clone URL: "
    } else {
        "  Clone URL: "
    };
    let clone_val = if welcome.cloning {
        format!("{} (cloning…)", welcome.clone_source)
    } else if welcome.clone_source.is_empty() && !welcome.editing_input {
        "owner/repo or git URL (e to type)".to_owned()
    } else {
        welcome.clone_source.clone()
    };
    let clone_style = if on_clone && welcome.editing_input {
        Style::new().fg(ACCENT).bold()
    } else if on_clone {
        Style::new().bold()
    } else {
        Style::new()
    };
    frame.render_widget(
        Line::from(Span::styled(
            truncate(
                &format!("{clone_prefix}{clone_val}"),
                clone_line.width.into(),
            ),
            clone_style,
        )),
        clone_line,
    );
    if on_clone && welcome.editing_input {
        let col = clone_prefix.width() + welcome.clone_source.width();
        if let Ok(col) = u16::try_from(col)
            && col < clone_line.width
        {
            frame.set_cursor_position(Position::new(clone_line.x + col, clone_line.y));
        }
    }

    let added_text = if welcome.added_projects.is_empty() {
        "  Added this session: none".to_owned()
    } else {
        format!(
            "  Added this session ({}): {}",
            welcome.added_projects.len(),
            welcome.added_projects.join(", ")
        )
    };
    frame.render_widget(
        Line::from(truncate(&added_text, added_line.width.into()).dim()),
        added_line,
    );

    draw_message(frame, welcome, msg_area);
}

fn scroll_offset(selected: usize, height: usize) -> usize {
    if height == 0 {
        return 0;
    }
    selected.saturating_sub(height - 1)
}
