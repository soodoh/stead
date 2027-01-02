//! Declarative statusline under the composer, mode indicator helper, and shared Harness badge.
//!
//! Pure formatting functions take a [`StatuslineContext`] and [`Config`] so segment formatting,
//! styles, separators, and multi-line layouts can be golden-tested directly.

use std::collections::BTreeMap;

use std::cmp::Ordering;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stead_protocol::Timestamp;
use stead_protocol::quota::{QuotaRecord, QuotaSource, QuotaWindow};
use stead_protocol::thread::{AccessLevel, ModelOption, ModelOptionValue};
use stead_protocol::thread_log::ItemKind;
use unicode_width::UnicodeWidthStr;

use super::composer::CHIP;
use crate::app::{GitStatusRecord, ViewState, dir_label};
use crate::config::{
    Config, HarnessLook, IndicatorPosition, ModeIndicator, ModeLook, Segment, SegmentName,
    StatuslineStyle, UsageFigure,
};
use crate::keymap::ComposerMode;
use crate::text::{one_line, truncate};

/// A Harness's icon, optional label, and foreground style resolved from `[harness.<name>]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HarnessBadge {
    /// Icon glyph or fallback first character.
    pub(crate) icon: String,
    /// Optional configured label beside the icon.
    pub(crate) label: Option<String>,
    /// Foreground color style (empty when unconfigured).
    pub(crate) color: Style,
}

/// Resolves `[harness.<name>]` consistently for the sidebar, header, and statusline.
pub(crate) fn harness_badge(looks: &BTreeMap<String, HarnessLook>, harness: &str) -> HarnessBadge {
    let look = looks.get(harness);
    let color = look
        .and_then(|look| look.color)
        .map_or(Style::new(), |color| Style::new().fg(color.0));
    let icon = look
        .and_then(|look| look.icon.as_deref())
        .map(one_line)
        .filter(|icon| !icon.is_empty());
    let letter = || harness.chars().next().map(String::from);
    let icon = truncate(&icon.or_else(letter).unwrap_or_else(|| "·".to_owned()), 4);
    let label = look
        .and_then(|look| look.label.as_deref())
        .map(one_line)
        .filter(|label| !label.trim().is_empty());
    HarnessBadge { icon, label, color }
}

/// Formats a Harness badge's icon and optional label spans with `style` applied on top of the
/// Harness color (use `Style::new()` for normal, or `Style::new().dim()` for quiet rows).
pub(crate) fn badge_spans(badge: &HarnessBadge, extra: Style) -> Vec<Span<'static>> {
    let style = badge.color.patch(extra);
    let mut spans = vec![Span::styled(format!("{} ", badge.icon), style)];
    if let Some(label) = &badge.label {
        spans.push(Span::styled(format!("{label} "), style));
    }
    spans
}

/// Non-empty display name for a [`ModelOption`], falling back to its id.
pub(crate) fn option_display_name(option: &ModelOption) -> String {
    let name = one_line(&option.name);
    if name.trim().is_empty() {
        one_line(&option.id)
    } else {
        name
    }
}

/// Display label for one value of a choice [`ModelOption`], falling back to the raw value.
pub(crate) fn choice_display_name(option: &ModelOption, raw: &str) -> String {
    option
        .choices
        .iter()
        .find(|choice| choice.value == raw)
        .map(|choice| one_line(&choice.name))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| one_line(raw))
}

/// Returns the [`ModeLook`] for the Thread's current mode (plan overrides access level).
pub(crate) fn mode_look(
    indicator: &ModeIndicator,
    access_level: AccessLevel,
    plan_mode: bool,
) -> &ModeLook {
    if plan_mode {
        return &indicator.plan;
    }
    match access_level {
        AccessLevel::Supervised => &indicator.supervised,
        AccessLevel::AutoAcceptEdits => &indicator.accept_edits,
        AccessLevel::Auto => &indicator.auto,
        AccessLevel::FullAccess => &indicator.full_access,
    }
}

/// Returns the non-empty mode indicator `(text, color)` for `position`, if it should render.
pub(crate) fn indicator_at(
    indicator: &ModeIndicator,
    position: IndicatorPosition,
    access_level: AccessLevel,
    plan_mode: bool,
) -> Option<(String, Color)> {
    if indicator.position != position {
        return None;
    }
    let look = mode_look(indicator, access_level, plan_mode);
    let text = one_line(&look.text);
    (!text.trim().is_empty()).then_some((text, look.color.0))
}

/// Git metadata supplied to the `git` statusline segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatuslineGit<'a> {
    /// Current branch name, or `None` when `HEAD` is detached.
    pub branch: Option<&'a str>,
    /// Number of dirty files.
    pub dirty_count: u64,
    /// Commits ahead of upstream.
    pub ahead: Option<u64>,
    /// Commits behind upstream.
    pub behind: Option<u64>,
}

/// All inputs required to format the statusline purely.
#[derive(Clone, Debug)]
pub struct StatuslineContext<'a> {
    /// Harness id (key under `[harness.<name>]`).
    pub harness: &'a str,
    /// Profile slug.
    pub profile: &'a str,
    /// Configured model id, if any.
    pub model: Option<&'a str>,
    /// Configured effort level, if any.
    pub effort: Option<&'a str>,
    /// Chosen model options by id.
    pub model_options: &'a BTreeMap<String, ModelOptionValue>,
    /// Offered model options from the Thread's index record.
    pub offered_model_options: &'a [ModelOption],
    /// Current access level.
    pub access_level: AccessLevel,
    /// Whether plan mode is active.
    pub plan_mode: bool,
    /// Quota record matching the Thread's billing account, if any.
    pub quota: Option<&'a QuotaRecord>,
    /// Tokens used in the context window, if reported.
    pub context_used: Option<u64>,
    /// Total context window size in tokens, if reported.
    pub context_window: Option<u64>,
    /// Git status for the Thread's directory, if reported.
    pub git: Option<StatuslineGit<'a>>,
    /// Environment name.
    pub environment: &'a str,
    /// Workspace display label (for example `checkout` or `worktree (feat)`).
    pub workspace: &'a str,
    /// Short directory name.
    pub dir: &'a str,
    /// Full working directory path.
    pub cwd: &'a str,
    /// Composer editing mode.
    pub composer_mode: ComposerMode,
}

/// One formatted non-empty segment ready to lay out in a statusline style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedSegment {
    /// Which segment produced this text.
    pub kind: SegmentName,
    /// Rendered plain text (sanitised to one line).
    pub text: String,
    /// Resolved foreground color, if any.
    pub color: Option<Color>,
}

/// A rendered statusline row together with the horizontal span of each segment for hit-testing.
struct PlacedLine {
    line: Line<'static>,
    segments: Vec<(SegmentName, u16, u16)>,
}

/// Formats all configured lines into non-empty segments, dropping empty segments and empty lines.
pub fn format_lines(config: &Config, ctx: &StatuslineContext<'_>) -> Vec<Vec<FormattedSegment>> {
    let configured = &config.statusline.lines;
    if configured.is_empty() {
        return Vec::new();
    }
    let has_mode_segment = configured
        .iter()
        .flatten()
        .any(|segment| segment.segment == SegmentName::Mode);
    let mut out: Vec<Vec<FormattedSegment>> = configured
        .iter()
        .map(|line| {
            line.iter()
                .filter_map(|segment| format_segment(config, ctx, segment))
                .collect()
        })
        .collect();
    if config.mode_indicator.position == IndicatorPosition::Statusline
        && !has_mode_segment
        && let Some(mode) = format_segment(config, ctx, &Segment::from(SegmentName::Mode))
        && let Some(first) = out.first_mut()
    {
        first.push(mode);
    }
    out.retain(|line| !line.is_empty());
    out
}

/// Formats one [`Segment`], returning `None` when the segment has nothing to show.
pub fn format_segment(
    config: &Config,
    ctx: &StatuslineContext<'_>,
    segment: &Segment,
) -> Option<FormattedSegment> {
    let (default_text, default_color, vars) = match segment.segment {
        SegmentName::Model => {
            let badge = harness_badge(&config.harness, ctx.harness);
            let model_raw = ctx
                .model
                .filter(|m| !m.trim().is_empty())
                .or_else(|| (!ctx.profile.trim().is_empty()).then_some(ctx.profile))
                .unwrap_or(ctx.harness);
            let model = one_line(model_raw);
            let mut parts = Vec::new();
            if !badge.icon.is_empty() {
                parts.push(badge.icon.clone());
            }
            if let Some(label) = &badge.label {
                parts.push(label.clone());
            }
            if !model.is_empty() {
                parts.push(model.clone());
            }
            let text = parts.join(" ");
            let color = badge.color.fg;
            let harness = one_line(ctx.harness);
            let profile = one_line(ctx.profile);
            let label = badge.label.unwrap_or_default();
            (
                text,
                color,
                vec![
                    ("icon", badge.icon),
                    ("label", label),
                    ("harness", harness),
                    ("profile", profile),
                    ("model", model),
                ],
            )
        }
        SegmentName::Effort => {
            let effort = one_line(ctx.effort?.trim());
            if effort.is_empty() {
                return None;
            }
            (effort.clone(), Some(Color::Cyan), vec![("effort", effort)])
        }
        SegmentName::Options => {
            let options = format_options(ctx.model_options, ctx.offered_model_options)?;
            (
                options.clone(),
                Some(Color::Yellow),
                vec![("options", options)],
            )
        }
        SegmentName::Mode => {
            let (text, color) = indicator_at(
                &config.mode_indicator,
                IndicatorPosition::Statusline,
                ctx.access_level,
                ctx.plan_mode,
            )?;
            (text.clone(), Some(color), vec![("mode", text)])
        }
        SegmentName::Usage => {
            let quota = ctx.quota?;
            let window = tightest_window(&quota.windows)?;
            let used_pct = used_percent(window);
            let left_pct = 100u32.saturating_sub(used_pct);
            let (percent, label) = match config.usage.show {
                UsageFigure::Left => (left_pct, "left"),
                UsageFigure::Used => (used_pct, "used"),
            };
            let icon = quota_source_icon(config, &quota.source);
            let stale = if quota.stale { " (stale)" } else { "" };
            let text = if icon.is_empty() {
                format!("{percent}% {label}{stale}")
            } else {
                format!("{icon} {percent}% {label}{stale}")
            };
            let color = if used_pct >= 80 {
                Color::Red
            } else if used_pct >= 50 {
                Color::Yellow
            } else {
                Color::Green
            };
            (
                text,
                Some(color),
                vec![
                    ("icon", icon),
                    ("window", one_line(&window.name)),
                    ("percent", percent.to_string()),
                    ("pct", percent.to_string()),
                    ("left", left_pct.to_string()),
                    ("used", used_pct.to_string()),
                    ("label", label.to_owned()),
                    ("account", one_line(&quota.account)),
                    ("stale", stale.trim().to_owned()),
                ],
            )
        }
        SegmentName::Context => {
            let used = ctx.context_used?;
            let used_text = format_tokens(used);
            match ctx.context_window.filter(|&w| w > 0) {
                Some(window) => {
                    let pct = ((used as f64 / window as f64) * 100.0).round() as u32;
                    let color = if pct >= 85 {
                        Color::Red
                    } else if pct >= 60 {
                        Color::Yellow
                    } else {
                        Color::Green
                    };
                    (
                        format!("{pct}% ctx"),
                        Some(color),
                        vec![
                            ("used", used_text),
                            ("window", format_tokens(window)),
                            ("percent", pct.to_string()),
                            ("pct", pct.to_string()),
                        ],
                    )
                }
                None => (
                    format!("{used_text} ctx"),
                    None,
                    vec![
                        ("used", used_text),
                        ("window", String::new()),
                        ("percent", String::new()),
                        ("pct", String::new()),
                    ],
                ),
            }
        }
        SegmentName::Git => {
            let git = ctx.git.as_ref()?;
            let branch = git
                .branch
                .map(one_line)
                .filter(|b| !b.is_empty())
                .unwrap_or_else(|| "detached".to_owned());
            let mut text = branch.clone();
            if git.dirty_count > 0 {
                text.push_str(&format!(" ●{}", git.dirty_count));
            }
            if let Some(ahead) = git.ahead.filter(|&a| a > 0) {
                text.push_str(&format!(" ↑{ahead}"));
            }
            if let Some(behind) = git.behind.filter(|&b| b > 0) {
                text.push_str(&format!(" ↓{behind}"));
            }
            let color = (git.dirty_count > 0).then_some(Color::Yellow);
            (
                text,
                color,
                vec![
                    ("branch", branch),
                    ("dirty", git.dirty_count.to_string()),
                    (
                        "ahead",
                        git.ahead.map(|a| a.to_string()).unwrap_or_default(),
                    ),
                    (
                        "behind",
                        git.behind.map(|b| b.to_string()).unwrap_or_default(),
                    ),
                ],
            )
        }
        SegmentName::Env => {
            let env = one_line(ctx.environment);
            if env.is_empty() {
                return None;
            }
            (env.clone(), None, vec![("env", env)])
        }
        SegmentName::Workspace => {
            let workspace = one_line(ctx.workspace);
            if workspace.is_empty() {
                return None;
            }
            (
                workspace.clone(),
                None,
                vec![
                    ("workspace", workspace),
                    ("dir", one_line(ctx.dir)),
                    ("cwd", one_line(ctx.cwd)),
                ],
            )
        }
        SegmentName::Vim => {
            let look = match ctx.composer_mode {
                ComposerMode::Insert => &config.mode_indicator.insert,
                ComposerMode::Normal => &config.mode_indicator.normal,
                ComposerMode::Emacs => return None,
            };
            let text = one_line(&look.text);
            if text.trim().is_empty() {
                return None;
            }
            (
                text.clone(),
                Some(look.color.0),
                vec![("vim", text.clone()), ("mode", text)],
            )
        }
    };

    let text = match &segment.format {
        Some(template) => one_line(&format_template(template, |key| {
            vars.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
        })),
        None => default_text,
    };
    if text.trim().is_empty() {
        return None;
    }
    let color = segment.color.map(|c| c.0).or(default_color);
    Some(FormattedSegment {
        kind: segment.segment,
        text,
        color,
    })
}

/// Formats active switches and non-first choices from `offered_model_options`, appending
/// ` (paused)` to any option that is held back. Returns `None` when nothing should be named.
pub fn format_options(
    chosen: &BTreeMap<String, ModelOptionValue>,
    offered: &[ModelOption],
) -> Option<String> {
    let mut parts = Vec::new();
    for option in offered {
        let effective = chosen.get(&option.id).or(option.value.as_ref());
        let label = if option.choices.is_empty() {
            match effective {
                Some(ModelOptionValue::Switch(true)) => Some(option_display_name(option)),
                _ => None,
            }
        } else {
            let first = option.choices[0].value.as_str();
            match effective {
                Some(ModelOptionValue::Choice(value)) if value != first => {
                    Some(choice_display_name(option, value))
                }
                _ => None,
            }
        };
        if let Some(mut label) = label.filter(|label| !label.trim().is_empty()) {
            if option
                .held_back
                .as_deref()
                .is_some_and(|reason| !reason.trim().is_empty())
            {
                label.push_str(" (paused)");
            }
            parts.push(label);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Whether a window says how much of it is used.
pub(crate) fn is_measured(window: &QuotaWindow) -> bool {
    window.limit.is_finite() && window.limit > 0.0 && window.used.is_finite()
}

/// The share of a [measured](is_measured) window that is used.
fn used_ratio(window: &QuotaWindow) -> f64 {
    (window.used / window.limit).clamp(0.0, 1.0)
}

/// How much of a [measured](is_measured) window is used, in whole percent.
pub(crate) fn used_percent(window: &QuotaWindow) -> u32 {
    (used_ratio(window) * 100.0).round() as u32
}

/// Which of two [measured](is_measured) windows is the tighter: the one with more of it used, or
/// else the one that resets sooner.
pub(crate) fn by_tightness(a: &QuotaWindow, b: &QuotaWindow) -> Ordering {
    let never = |window: &QuotaWindow| window.resets_at.map_or(i64::MAX, Timestamp::unix_millis);
    let more_used = used_ratio(a).total_cmp(&used_ratio(b));
    more_used.then_with(|| never(b).cmp(&never(a)))
}

/// Returns the tightest valid quota window: the one with the most of it used, then the one that
/// resets sooner, then the first of them.
pub fn tightest_window(windows: &[QuotaWindow]) -> Option<&QuotaWindow> {
    windows
        .iter()
        .filter(|w| is_measured(w))
        .enumerate()
        .max_by(|(idx_a, a), (idx_b, b)| by_tightness(a, b).then_with(|| idx_b.cmp(idx_a)))
        .map(|(_, window)| window)
}

pub(crate) fn quota_source_icon(config: &Config, source: &QuotaSource) -> String {
    match source {
        QuotaSource::Harness { harness } => harness_badge(&config.harness, harness).icon,
        QuotaSource::AgyUsage => harness_badge(&config.harness, "agy").icon,
        QuotaSource::Http { .. } => "◈".to_owned(),
        _ => String::new(),
    }
}

/// Formats token counts compactly (for example `950`, `12.4k`, `128k`, `1.2M`).
pub fn format_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 100_000 {
        let value = format!("{:.1}", tokens as f64 / 1_000.0);
        format!("{}k", value.strip_suffix(".0").unwrap_or(&value))
    } else if tokens < 1_000_000 {
        format!("{}k", (tokens as f64 / 1_000.0).round() as u64)
    } else {
        let value = format!("{:.1}", tokens as f64 / 1_000_000.0);
        format!("{}M", value.strip_suffix(".0").unwrap_or(&value))
    }
}

/// Replaces `{name}` placeholders using `lookup`, leaving unknown or unclosed braces literal.
pub fn format_template(template: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &after_open[..close];
        if let Some(value) = lookup(key) {
            out.push_str(&value);
        } else {
            out.push('{');
            out.push_str(key);
            out.push('}');
        }
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Renders all non-empty statusline lines using `[statusline].style` and `[statusline].separator`.
pub fn render_lines(
    config: &Config,
    ctx: &StatuslineContext<'_>,
    width: u16,
) -> Vec<Line<'static>> {
    place_lines(config, ctx, width)
        .into_iter()
        .map(|placed| placed.line)
        .collect()
}

fn place_lines(config: &Config, ctx: &StatuslineContext<'_>, width: u16) -> Vec<PlacedLine> {
    let style = config.statusline.style;
    let default_sep = match style {
        StatuslineStyle::Chips => " ",
        StatuslineStyle::Powerline => " \u{e0b1} ",
        StatuslineStyle::Plain => " · ",
    };
    let separator = config
        .statusline
        .separator
        .as_deref()
        .map(one_line)
        .unwrap_or_else(|| default_sep.to_owned());
    let max_width = usize::from(width);
    format_lines(config, ctx)
        .into_iter()
        .map(|segments| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut hits: Vec<(SegmentName, u16, u16)> = Vec::new();
            let mut used = 0usize;
            for (index, segment) in segments.into_iter().enumerate() {
                if index > 0 && !separator.is_empty() {
                    if used >= max_width {
                        break;
                    }
                    let sep = truncate(&separator, max_width - used);
                    used += sep.width();
                    spans.push(Span::styled(sep, Style::new().dim()));
                }
                if used >= max_width {
                    break;
                }
                let (text, span_style) = match style {
                    StatuslineStyle::Chips => {
                        let fg = segment.color.unwrap_or(Color::Gray);
                        let bg = CHIP;
                        let fg = if fg == bg { Color::Gray } else { fg };
                        (format!(" {} ", segment.text), Style::new().fg(fg).bg(bg))
                    }
                    StatuslineStyle::Powerline | StatuslineStyle::Plain => {
                        let fg = segment.color.unwrap_or(Color::DarkGray);
                        (segment.text, Style::new().fg(fg))
                    }
                };
                let shown = truncate(&text, max_width - used);
                let span_width = shown.width();
                if span_width == 0 {
                    continue;
                }
                let start = u16::try_from(used).unwrap_or(u16::MAX);
                used += span_width;
                let end = u16::try_from(used).unwrap_or(u16::MAX);
                hits.push((segment.kind, start, end));
                spans.push(Span::styled(shown, span_style));
            }
            PlacedLine {
                line: Line::from(spans),
                segments: hits,
            }
        })
        .collect()
}

/// Owns computed workspace/directory labels alongside borrowed [`ViewState`] data for rendering.
pub(crate) struct OwnedStatusline<'a> {
    environment: String,
    workspace: String,
    dir: String,
    base: StatuslineContext<'a>,
}

impl<'a> OwnedStatusline<'a> {
    pub(crate) fn as_context(&self) -> StatuslineContext<'_> {
        StatuslineContext {
            environment: &self.environment,
            workspace: &self.workspace,
            dir: &self.dir,
            ..self.base
        }
    }
}

pub(crate) fn owned_from_view<'a>(view: &'a ViewState<'a>) -> Option<OwnedStatusline<'a>> {
    let (id, record) = view.open_thread_record()?;
    let quota = view
        .settings
        .profile_billing_account(&record.profile)
        .and_then(|account| view.index.quota_for_account(account))
        .or_else(|| view.index.quota_for_profile(&record.profile));
    let (context_used, context_window) = latest_context_usage(view);
    let git = view.index.git_status(id).map(statusline_git);
    let environment = view.environment.to_string();
    let dir = dir_label(&record.cwd);
    let workspace = workspace_label(view, record);
    Some(OwnedStatusline {
        environment,
        workspace,
        dir,
        base: StatuslineContext {
            harness: record.harness(),
            profile: &record.profile,
            model: record.model.as_deref(),
            effort: record.effort.as_deref(),
            model_options: &record.model_options,
            offered_model_options: &record.offered_model_options,
            access_level: record.access_level,
            plan_mode: record.plan_mode,
            quota,
            context_used,
            context_window,
            git,
            environment: "",
            workspace: "",
            dir: "",
            cwd: &record.cwd,
            composer_mode: view.composer.mode(),
        },
    })
}

fn statusline_git(record: &GitStatusRecord) -> StatuslineGit<'_> {
    StatuslineGit {
        branch: record.branch.as_deref(),
        dirty_count: record.dirty_count,
        ahead: record.ahead,
        behind: record.behind,
    }
}

fn latest_context_usage(view: &ViewState<'_>) -> (Option<u64>, Option<u64>) {
    view.items
        .as_slice()
        .iter()
        .rev()
        .find_map(|item| match item.kind {
            ItemKind::ContextUsage {
                used_tokens,
                window_tokens,
            } if item.scope.is_none() && item.rewound_by.is_none() => {
                Some((Some(used_tokens), window_tokens))
            }
            _ => None,
        })
        .unwrap_or((None, None))
}

fn workspace_label(view: &ViewState<'_>, record: &crate::app::ThreadRecord) -> String {
    if let Some(project_id) = view.index.project_id(record)
        && let Some(project_path) = view.index.project_path(project_id)
        && !crate::app::trim_trailing_slash(&project_path).is_empty()
        && !record.cwd.trim().is_empty()
    {
        if crate::app::is_same_or_descendant(&record.cwd, &project_path) {
            return "checkout".to_owned();
        }
        return format!("worktree ({})", dir_label(&record.cwd));
    }
    dir_label(&record.cwd)
}

/// Height in terminal rows occupied by the statusline for `view`, capped by `max_height`.
pub(super) fn height(view: &ViewState<'_>, max_height: u16) -> u16 {
    let Some(owned) = owned_from_view(view) else {
        return 0;
    };
    let count = format_lines(&view.loaded.config, &owned.as_context()).len();
    u16::try_from(count).unwrap_or(u16::MAX).min(max_height)
}

/// Draws the statusline in `area`.
pub(super) fn draw(frame: &mut Frame<'_>, view: &ViewState<'_>, area: Rect) {
    if area.is_empty() {
        return;
    }
    let Some(owned) = owned_from_view(view) else {
        return;
    };
    let lines = render_lines(&view.loaded.config, &owned.as_context(), area.width);
    frame.render_widget(Paragraph::new(lines), area);
}

/// Returns the statusline segment clicked at `at`, if any.
pub(super) fn hit(view: &ViewState<'_>, area: Rect, at: Position) -> Option<SegmentName> {
    if !area.contains(at) {
        return None;
    }
    let owned = owned_from_view(view)?;
    let placed = place_lines(&view.loaded.config, &owned.as_context(), area.width);
    let line = placed.get(usize::from(at.y - area.y))?;
    let col = at.x - area.x;
    line.segments
        .iter()
        .find(|(_, start, end)| col >= *start && col < *end)
        .map(|(kind, _, _)| *kind)
}
