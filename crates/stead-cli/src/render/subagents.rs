//! Subagents in the conversation: what each one is called, what it does or what came of it, its
//! model and how long it has worked.

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Span;
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{Item, ItemKind, ItemStatus};
use unicode_width::UnicodeWidthStr;

use super::GUTTER;
use super::folding::{Layout, between, created, is_done, is_request};
use super::hyperlink::{self, Link};
use super::motion::Pulse;
use super::rows::{Row, boxed, cut, cut_linked};
use super::tool_calls::{Call, beside_rail, more, rail, status_mark};
use crate::config::{Conversation as Settings, Thinking};
use crate::text::{duration, one_line, truncate};

/// How short the activity gets before the model makes room for it.
const LEAST_ACTIVITY: usize = 12;

/// How much of a name has to fit beside the model.
const NAME_BESIDE_MODEL: usize = 40;

/// What there is to say about a Subagent.
pub(super) struct Subagent {
    name: String,
    status: ItemStatus,
    /// What it does now, or what it reported once it is done.
    activity: String,
    /// The links in `activity`.
    links: Vec<Link>,
    model: Option<String>,
    /// In milliseconds.
    time: Option<i64>,
}

impl Subagent {
    /// The Subagent that `item` started, if it did start one. It ended at `ended`, if that is
    /// known.
    pub(super) fn new(
        item: &Item,
        items: &[Item],
        layout: &Layout<'_>,
        ended: Option<Timestamp>,
        now: Option<Timestamp>,
    ) -> Option<Self> {
        let ItemKind::SubagentStarted {
            subagent_id,
            description,
            model,
            status,
            ..
        } = &item.kind
        else {
            return None;
        };
        let inside = layout
            .scopes
            .get(subagent_id)
            .map_or(&[][..], Vec::as_slice);
        let inside = inside.iter().map(|at| &items[*at]);
        let is_done = is_done(item);
        let last = inside.clone().next_back().and_then(created);
        let millis = |time: Timestamp| time.unix_millis();
        // A Thread that was opened later doesn't say when it ended, but what it did last is close.
        let until = if is_done {
            ended.map(millis).or(last)
        } else {
            now.map(millis)
        };
        let is_asking = || {
            let mut own = items
                .iter()
                .filter(|it| it.scope.as_ref() == Some(subagent_id));
            own.any(|it| is_request(it) && it.resolution.is_none())
        };
        let (activity, links) = if is_done {
            inside.rev().find_map(result).map(said).unwrap_or_default()
        } else if is_asking() {
            said("Waiting for you".to_owned())
        } else {
            let doing = inside.rev().find_map(doing);
            doing.unwrap_or_else(|| said("Starting".to_owned()))
        };
        Some(Self {
            name: one_line(description.trim()),
            status: *status,
            activity,
            links,
            model: model.as_deref().map(one_line),
            time: between(created(item), until),
        })
    }

    /// The model and the time, or without `model` only the time.
    fn aside(&self, model: bool) -> String {
        let model = self.model.clone().filter(|_| model);
        let parts = model.into_iter().chain(self.time.map(duration));
        parts.collect::<Vec<_>>().join(" · ")
    }

    /// It on one row.
    pub(super) fn row(&self, pulse: Pulse, width: usize) -> Row {
        let width = width.saturating_sub(GUTTER.into());
        let gap = |text: &str| if text.is_empty() { 0 } else { 2 };
        let beside = |aside: &str| width.saturating_sub(aside.width() + gap(aside));
        let least = self.activity.width().min(LEAST_ACTIVITY) + gap(&self.activity);
        let name = self.name.width().min(NAME_BESIDE_MODEL);
        let mut aside = self.aside(true);
        if name + least > beside(&aside) {
            aside = self.aside(false);
        }
        let room = beside(&aside);
        // A long name leaves something for the activity.
        let for_name = room.saturating_sub(least).max(room * 3 / 5);
        let name = truncate(&self.name, for_name);
        let room = room.saturating_sub(name.width() + gap(&self.activity));
        let activity = truncate(&self.activity, room);
        let mut row = cut(&name, Style::new(), for_name);
        if !activity.is_empty() {
            row = row.then("  ".into()).then(activity.dim());
        }
        let fill = width.saturating_sub(row.line.width() + aside.width());
        row.then(" ".repeat(fill).into())
            .then(aside.dim())
            .after(status_mark(self.status, pulse))
    }

    /// It in a box.
    pub(super) fn card(&self, pulse: Pulse, width: usize) -> Vec<Row> {
        /// What the border needs around the name and what is at its right.
        const AROUND: usize = 8;
        let room = |aside: &str| width.saturating_sub(aside.width() + AROUND);
        let mut aside = self.aside(true);
        if self.name.width().min(NAME_BESIDE_MODEL) > room(&aside) {
            aside = self.aside(false);
        }
        let name = truncate(&self.name, room(&aside)).bold();
        let label = (!aside.is_empty()).then(|| (aside.dim(), None));
        let (style, links) = (Style::new().dim(), self.links.clone());
        let activity = cut_linked(&self.activity, links, style, width.saturating_sub(4));
        let border = Style::new().fg(Color::Yellow);
        // What it does is said by the items in it.
        let mut rows = boxed(name, label, vec![activity.label()], border, width);
        // The name is after the corner and a dash.
        if let Some(top) = rows.first_mut() {
            if self.status == ItemStatus::InProgress
                && let Some(dash) = top.line.spans.get_mut(1)
            {
                // Without a name, it is the whole line that starts there.
                let rest = dash.content.strip_prefix('─').unwrap_or_default();
                *dash = format!("{}{rest}", pulse.spinner()).fg(Color::Yellow);
            }
            *top = std::mem::take(top).saying(2);
        }
        rows
    }
}

/// The last `output_lines` lines of what the Subagent that `item` started has done, which show
/// under it while the user peeks, `width` columns wide.
pub(super) fn peek_at(
    item: &Item,
    items: &[Item],
    layout: &Layout<'_>,
    settings: &Settings,
    pulse: Pulse,
    width: usize,
) -> Vec<Row> {
    let ItemKind::SubagentStarted { subagent_id, .. } = &item.kind else {
        return Vec::new();
    };
    let room = width.saturating_sub(rail().width());
    let dim = Style::new().dim();
    let mut lines = Vec::new();
    for at in layout.scopes.get(subagent_id).into_iter().flatten() {
        let item = &items[*at];
        let said = |text: &str, style| {
            let said = text.lines().filter(|line| !line.trim().is_empty());
            said.map(|line| cut(line, style, room)).collect::<Vec<_>>()
        };
        match &item.kind {
            ItemKind::ToolCall { status, .. } => {
                let call = Call::of(item);
                let row = call.map(|call| {
                    let mark = status_mark(*status, pulse);
                    call.summary(room.saturating_sub(mark.width())).after(mark)
                });
                lines.extend(row);
            }
            ItemKind::AssistantMessage { text } => lines.extend(said(text, Style::new())),
            ItemKind::Reasoning { text } if settings.thinking != Thinking::Hide => {
                lines.extend(said(text, dim.italic()));
            }
            ItemKind::Notice { text, .. } => lines.extend(said(text, dim)),
            // One that it started is something it did, too.
            ItemKind::SubagentStarted {
                description,
                status,
                ..
            } => {
                let mark = status_mark(*status, pulse);
                let room = room.saturating_sub(mark.width());
                lines.push(cut(description.trim(), Style::new(), room).after(mark));
            }
            _ => {}
        }
    }
    let shown = usize::from(settings.output_lines);
    if shown == 0 {
        return Vec::new();
    }
    if lines.is_empty() {
        lines.push(cut("Nothing yet", dim, room));
    }
    let hidden = lines.len().saturating_sub(shown);
    lines.drain(..hidden);
    let lines = more(hidden, "earlier").into_iter().chain(lines);
    // All of it is said by the items themselves.
    lines.map(|row| beside_rail(row).label()).collect()
}

/// `text`, and the links to the web addresses that it says.
fn said(text: String) -> (String, Vec<Link>) {
    let links = hyperlink::in_line(&text);
    (text, links)
}

/// What a Subagent does while this is the last thing that it did, and the links in that.
fn doing(item: &Item) -> Option<(String, Vec<Link>)> {
    Some(said(match &item.kind {
        ItemKind::Reasoning { .. } => "Thinking".to_owned(),
        ItemKind::AssistantMessage { .. } => "Writing its reply".to_owned(),
        // The call's row knows its links better than its text says them.
        ItemKind::ToolCall { .. } => {
            let row = Call::of(item)?.summary(usize::MAX);
            let text = row.line.spans.iter().map(|span: &Span<'_>| &*span.content);
            return Some((text.collect(), row.links));
        }
        ItemKind::SubagentStarted {
            description,
            status: ItemStatus::Pending | ItemStatus::InProgress,
            ..
        } => format!("Waiting for {}", one_line(description.trim())),
        _ => return None,
    }))
}

/// What a Subagent reported, if it is this.
fn result(item: &Item) -> Option<String> {
    let ItemKind::AssistantMessage { text } = &item.kind else {
        return None;
    };
    let first = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(one_line(first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::motion::STILL_PULSE;

    fn reviewer(activity: &str) -> Subagent {
        Subagent {
            name: "Review the change".to_owned(),
            status: ItemStatus::Completed,
            activity: activity.to_owned(),
            links: Vec::new(),
            model: Some("haiku".to_owned()),
            time: Some(65_000),
        }
    }

    /// Asserts what is on the row at this width, whatever the space before its right end.
    #[track_caller]
    fn assert_row(subagent: &Subagent, width: usize, expected: &str) {
        let row = subagent.row(STILL_PULSE, width).line;
        assert_eq!(row.width(), width);
        let row = row.to_string();
        let parts = row.split("  ").map(str::trim).filter(|it| !it.is_empty());
        assert_eq!(parts.collect::<Vec<_>>().join("  "), expected, "{width}");
    }

    #[test]
    fn the_activity_gets_shorter_before_the_model_goes() {
        let subagent = reviewer("The change is right.");
        let whole = "✓ Review the change  The change is right.  haiku · 1m 05s";
        assert_row(&subagent, 80, whole);
        assert_row(&subagent, 57, whole);
        let shorter = "✓ Review the change  The change is ri…  haiku · 1m 05s";
        assert_row(&subagent, 54, shorter);
        let shortest = "✓ Review the change  The change …  haiku · 1m 05s";
        assert_row(&subagent, 49, shortest);
        assert_row(
            &subagent,
            48,
            "✓ Review the change  The change is righ…  1m 05s",
        );
        assert_row(&subagent, 30, "✓ Review the …  The c…  1m 05s");
        let quiet = reviewer("");
        assert_row(&quiet, 35, "✓ Review the change  haiku · 1m 05s");
        assert_row(&quiet, 34, "✓ Review the change  1m 05s");
    }

    #[test]
    fn a_card_gives_up_the_model_before_the_name() {
        let subagent = reviewer("The change is right.");
        let card = |width| {
            let rows = subagent.card(STILL_PULSE, width).into_iter();
            let rows = rows.map(|row| row.line.to_string());
            rows.collect::<Vec<_>>().join("\n")
        };
        assert_eq!(
            card(40),
            "╭─ Review the change ─ haiku · 1m 05s ─╮\n\
             │ The change is right.                 │\n\
             ╰──────────────────────────────────────╯"
        );
        assert_eq!(
            card(38),
            "╭─ Review the change ─────── 1m 05s ─╮\n\
             │ The change is right.               │\n\
             ╰────────────────────────────────────╯"
        );
        assert_eq!(
            card(24),
            "╭─ Review th…  1m 05s ─╮\n\
             │ The change is right. │\n\
             ╰──────────────────────╯"
        );
    }

    #[test]
    fn the_border_of_a_running_card_is_as_wide_as_the_card() {
        for name in ["Review the change", "", "日本語のテスト"] {
            let subagent = Subagent {
                name: name.to_owned(),
                status: ItemStatus::InProgress,
                ..reviewer("Reading")
            };
            for width in 5..=80 {
                let rows = subagent.card(STILL_PULSE, width);
                let widths = rows.iter().map(|row| row.line.width());
                assert_eq!(widths.collect::<Vec<_>>(), [width; 3], "{name:?}");
                assert!(
                    rows[0].line.to_string().starts_with("╭●"),
                    "{name:?} {width}"
                );
            }
        }
    }
}
