//! What stands out in the conversation: the user's messages, and the cards of what the agent asks
//! and plans.

use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ApprovalOption, Attachment, ItemId, PromptAnswer,
    QuestionAnswer, QuestionPrompt, Resolution, Todo, TodoStatus,
};

use super::GUTTER;
use super::composer::chip_style;
use super::highlight::Colors;
use super::hyperlink::Link;
use super::markdown;
use super::rows::{Piece, Row, boxed, boxed_with_footer, cut, gutter_of, marked, plain, wrapped};
use super::sidebar::pull_request_color;
use super::tool_calls::Call;
use crate::app::{
    ApprovalKeys, Hit, PullRequestCard, PullRequestState, approval_offers_always, choice_label,
    clean_inline,
};
use crate::composer::{Composer, KnownChips, chip_ranges};
use crate::config::Chips;
use crate::keymap::Preset;
use crate::text::{counted, printable};

/// The columns that a box takes up around its text.
const BORDERS: usize = 4;

/// How a card that waits for the user looks.
const WAITING: Color = Color::Yellow;

/// A message of the user's, in a bubble at the right.
pub(super) fn bubble(
    text: &str,
    attachments: &[Attachment],
    known: &KnownChips,
    chips: &Chips,
    width: usize,
) -> Vec<Row> {
    let widest = (width * 4 / 5).max(20).min(width);
    let room = widest.saturating_sub(BORDERS).max(1);
    let mut rows = Vec::new();
    if !text.trim().is_empty() || attachments.is_empty() {
        let trimmed = text.trim_end();
        if chip_ranges(trimmed, known).is_empty() {
            rows.extend(plain(trimmed, Style::new(), room));
        } else {
            rows.extend(bubble_with_chips(trimmed, known, chips, room));
        }
    }
    rows.extend(attachments.iter().map(|attachment| {
        let name = match attachment {
            Attachment::Path { path } => path.as_str(),
            Attachment::Content(stored) => stored.name.as_str(),
        };
        cut(&format!("attached: {name}"), Style::new().dim(), room)
    }));
    let text_width = rows.iter().map(|row| row.line.width()).max().unwrap_or(0);
    let bubble_width = text_width + BORDERS;
    let left = " ".repeat(width.saturating_sub(bubble_width));
    let border = Style::new().cyan().dim();
    let rows = boxed("".into(), None, rows, border, bubble_width.min(width));
    let to_the_right = |row: Row| row.after(left.clone().into());
    rows.into_iter().map(to_the_right).collect()
}

fn bubble_with_chips(text: &str, known: &KnownChips, chips: &Chips, width: usize) -> Vec<Row> {
    let mut composer = Composer::with_text(Preset::Vim, text);
    composer.recognize_chips(known, false);
    let shown = composer.rows(width, chips);
    shown
        .rows
        .into_iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            if row.indent > 0 {
                spans.push(Span::raw(" ".repeat(row.indent)));
            }
            for unit in row.units {
                let style = match unit.chip {
                    Some(kind) => chip_style(kind, chips),
                    None => Style::new(),
                };
                match spans.last_mut() {
                    Some(last) if last.style == style => {
                        last.content.to_mut().push_str(&unit.shown)
                    }
                    _ => spans.push(Span::styled(unit.shown.into_owned(), style)),
                }
            }
            Row::from(Line::from(spans)).all_said()
        })
        .collect()
}

/// Something that the user has been asked, and how it was answered.
fn request(
    title: &'static str,
    outcome: Option<String>,
    footer: &[(Span<'static>, Option<Hit>)],
    rows: Vec<Row>,
    width: usize,
) -> Vec<Row> {
    let (color, label) = match outcome {
        Some(outcome) => (Color::Reset, outcome.dim()),
        None => (WAITING, "waiting for you".fg(WAITING).bold()),
    };
    let border = match color {
        Color::Reset => Style::new().dim(),
        color => Style::new().fg(color),
    };
    boxed_with_footer(
        title.fg(color).bold(),
        Some((label, None)),
        footer,
        rows,
        border,
        width,
    )
}

/// A pull request that the Thread is linked to. Its title and its address link to it.
pub(super) fn pull_request(card: &PullRequestCard, width: usize) -> Vec<Row> {
    let room = width.saturating_sub(BORDERS).max(1);
    let url = card.url.as_str();
    let mut rows = Vec::new();
    if let Some(title) = card.title.as_deref() {
        let title = Piece::new(title.trim(), Style::new().bold()).to(url);
        rows.extend(wrapped(&[title], room));
    }
    rows.push(cut(&card.repository, Style::new().dim(), room));
    let failing = &card.failing_checks;
    if !failing.is_empty() {
        let fail = if failing.len() == 1 { "s" } else { "" };
        let checks = counted(failing.len(), "check");
        let text = format!("✗ {checks} fail{fail}: {}", failing.join(", "));
        rows.extend(plain(&text, Style::new().red(), room));
    }
    let review = match card.review_decision.as_deref() {
        Some("approved") => Some("Approved".green()),
        Some("changes_requested") => Some("Changes requested".red()),
        Some("review_required") => Some("Review required".yellow()),
        _ => None,
    };
    let merge = match card.mergeability.as_deref() {
        Some("mergeable") => Some("No conflicts".green()),
        Some("conflicting") => Some("Conflicts".red()),
        _ => None,
    };
    let verdicts: Vec<_> = review.into_iter().chain(merge).collect();
    if !verdicts.is_empty() {
        let pieces = verdicts.iter().enumerate().flat_map(|(at, verdict)| {
            let gap = (at > 0).then(|| Piece::new(" · ", Style::new().dim()));
            gap.into_iter()
                .chain([Piece::new(&verdict.content, verdict.style)])
        });
        rows.extend(wrapped(&pieces.collect::<Vec<_>>(), room));
    }
    rows.extend(wrapped(&[Piece::address(url, Style::new())], room));
    let state = state_of(card).map(|state| (state, None));
    let title = format!("Pull request #{}", card.number).bold();
    boxed(title, state, rows, Style::new().dim(), width)
}

/// A pull request in one line, which links to it.
pub(super) fn pull_request_line(card: &PullRequestCard, width: usize) -> Row {
    let title = card.title.as_deref().unwrap_or(&card.repository);
    let text = format!("#{} {}", card.number, title.trim());
    let state = state_of(card).map(|state| {
        let text = format!(" · {}", state.content);
        Span::styled(text, state.style)
    });
    let taken = state.as_ref().map_or(0, Span::width) + usize::from(GUTTER);
    let room = width.saturating_sub(taken);
    let line = cut(&text, Style::new(), room);
    let mut line = state.into_iter().fold(line, Row::then);
    line.links = Link::new(0..line.line.width(), &card.url)
        .into_iter()
        .collect();
    line.after(super::gutter(""))
}

/// Where a pull request stands, as far as the forge has said.
fn state_of(card: &PullRequestCard) -> Option<Span<'static>> {
    let state = card.state?;
    let name = match state {
        PullRequestState::Open => "open",
        PullRequestState::Draft => "draft",
        PullRequestState::Merged => "merged",
        PullRequestState::Closed => "closed",
        PullRequestState::Unknown => return None,
    };
    Some(name.fg(pull_request_color(state)))
}

/// Details of an approval card unpacked from an [`ItemKind::ApprovalRequest`].
pub(super) struct ApprovalCard<'a> {
    pub(super) item_id: &'a ItemId,
    pub(super) call: Call<'a>,
    pub(super) reason: Option<&'a str>,
    pub(super) options: &'a [ApprovalOption],
    pub(super) can_always_allow: bool,
    pub(super) is_open: bool,
    pub(super) keys: ApprovalKeys,
    pub(super) resolution: Option<&'a Resolution>,
    pub(super) held: bool,
}

/// An approval request. What it would do shows in full until it is answered, or longer if it is
/// `held`.
pub(super) fn approval(card: ApprovalCard<'_>, width: usize) -> Vec<Row> {
    let room = width.saturating_sub(BORDERS).max(1);
    let Some(resolution) = card.resolution else {
        let mut rows = card.call.detail(room);
        if let Some(reason) = card.reason.and_then(clean_inline) {
            rows.extend(plain(&reason, Style::new().dim(), room));
        }
        let mut footer = Vec::new();
        if card.is_open {
            let label = |key: Option<&str>, action: &str| match key {
                Some(key) => format!("{key} {action}"),
                None => action.to_owned(),
            };
            footer.push((
                label(card.keys.approve.as_deref(), "Approve").green(),
                Some(Hit::Approve(card.item_id.clone())),
            ));
            if approval_offers_always(card.options, card.can_always_allow) {
                footer.push((
                    label(card.keys.always_allow.as_deref(), "Always allow").cyan(),
                    Some(Hit::AlwaysAllow(card.item_id.clone())),
                ));
            }
            footer.push((
                label(card.keys.deny.as_deref(), "Deny").red(),
                Some(Hit::Deny(card.item_id.clone())),
            ));
        }
        return request("Approval", None, &footer, rows, width);
    };
    let answer = serde_json::from_value::<ApprovalAnswer>(resolution.answer.clone());
    let outcome = match answer.map(|answer| answer.decision) {
        Ok(ApprovalDecision::AllowOnce) => "allowed once",
        Ok(ApprovalDecision::AllowAlways) => "always allowed",
        Ok(ApprovalDecision::Deny) => "denied",
        Ok(ApprovalDecision::Cancelled) => "withdrawn",
        Err(_) => "answered",
    };
    let rows = if card.held {
        card.call.detail(room)
    } else {
        vec![card.call.summary(room)]
    };
    request("Approval", Some(outcome.to_owned()), &[], rows, width)
}

/// A question. `by` names the Thread that answered it, if one did instead of the user. What can be
/// answered shows until it is, or longer if it is `held`.
pub(super) fn question(
    prompts: &[QuestionPrompt],
    resolution: Option<&Resolution>,
    by: Option<&str>,
    held: bool,
    width: usize,
) -> Vec<Row> {
    let room = width.saturating_sub(BORDERS).max(1);
    let answer = resolution
        .map(|resolution| serde_json::from_value::<QuestionAnswer>(resolution.answer.clone()));
    let (outcome, answers) = match answer {
        None => (None, None),
        Some(Ok(QuestionAnswer::Answered { answers })) => {
            let by = by.map(|by| format!(" by {by}")).unwrap_or_default();
            (Some(format!("answered{by}")), Some(answers))
        }
        Some(Ok(QuestionAnswer::Dismissed)) => (Some("dismissed".to_owned()), None),
        Some(Ok(QuestionAnswer::Cancelled)) => (Some("withdrawn".to_owned()), None),
        Some(Err(_)) => (Some("answered".to_owned()), None),
    };
    let mut rows = Vec::new();
    for prompt in prompts {
        if !rows.is_empty() {
            rows.push(Row::default());
        }
        let header = prompt.header.as_deref().and_then(clean_inline);
        let header = header.map(|header| Piece::new(&format!("{header}  "), Style::new().dim()));
        let text = Piece::new(printable(&prompt.text).trim(), Style::new().bold());
        let asked: Vec<_> = header.into_iter().chain([text]).collect();
        rows.extend(wrapped(&asked, room));
        if held || outcome.is_none() {
            rows.extend(choices(prompt, room));
        }
        if let Some(answers) = &answers {
            let answer = answers.iter().find(|answer| answer.prompt_id == prompt.id);
            rows.extend(answered(prompt, answer, room));
        }
    }
    request("Question", outcome, &[], rows, width)
}

/// What can be answered to `prompt`.
fn choices(prompt: &QuestionPrompt, width: usize) -> Vec<Row> {
    let mark = if prompt.multi_select { "☐" } else { "○" };
    let mut rows = Vec::new();
    for choice in &prompt.choices {
        let label = choice_label(choice);
        let mut pieces = vec![Piece::new(&label, Style::new())];
        if let Some(desc) = choice.description.as_deref().and_then(clean_inline) {
            pieces.push(Piece::new(&format!("  {desc}"), Style::new().dim()));
        }
        rows.extend(in_list(mark.dim(), &pieces, width));
    }
    if prompt.free_text {
        let hint = if prompt.choices.is_empty() {
            "Answer in your own words"
        } else {
            "Or answer in your own words"
        };
        rows.push(cut(hint, Style::new().dim(), width).label());
    }
    rows
}

/// What was answered to `prompt`.
fn answered(prompt: &QuestionPrompt, answer: Option<&PromptAnswer>, width: usize) -> Vec<Row> {
    let picked = answer.map_or(&[][..], |answer| &answer.choices);
    let picked = picked.iter().map(|id| {
        prompt
            .choices
            .iter()
            .find(|choice| choice.id == *id)
            .map(choice_label)
            .unwrap_or_else(|| clean_inline(id.as_str()).unwrap_or_default())
    });
    let other = answer
        .and_then(|answer| answer.other.as_deref())
        .map(|text| printable(text).trim().to_owned());
    let answers: Vec<String> = picked
        .chain(other)
        .filter(|answer| !answer.is_empty())
        .collect();
    if answers.is_empty() {
        return vec![cut("skipped", Style::new().dim(), width).label()];
    }
    let row = |answer: &String| in_list("→".cyan(), &[Piece::new(answer, Style::new())], width);
    answers.iter().flat_map(row).collect()
}

/// Wrapped text after a mark.
fn in_list(mark: Span<'static>, pieces: &[Piece], width: usize) -> Vec<Row> {
    let mark = gutter_of(mark);
    let room = width.saturating_sub(mark.width()).max(1);
    marked(mark, wrapped(pieces, room))
}

/// A plan the agent proposes. `implement` names the key that has the agent carry it out, if it
/// can be. With `grows`, more of `text` is still to come.
pub(super) fn plan(
    text: &str,
    grows: bool,
    colors: Colors,
    implement: Option<&str>,
    width: usize,
) -> Vec<Row> {
    let button = implement.map(|key| {
        let label = format!(" {} ", format!("{key} Implement").trim());
        (label.cyan().reversed(), Some(Hit::ImplementPlan))
    });
    let rows = markdown::render(text, grows, colors, width.saturating_sub(BORDERS));
    boxed(
        "Plan".cyan().bold(),
        button,
        rows,
        Style::new().cyan(),
        width,
    )
}

/// The agent's list of what it has to do.
pub(super) fn todo_list(todos: &[Todo], width: usize) -> Vec<Row> {
    let is_done = |todo: &&Todo| todo.status == TodoStatus::Completed;
    let done = todos.iter().filter(is_done).count();
    let label = format!("{done} of {} done", todos.len()).dim();
    let row = |todo: &Todo| {
        let (mark, style) = match todo.status {
            TodoStatus::Pending => ("○".dim(), Style::new()),
            TodoStatus::InProgress => ("●".yellow(), Style::new().bold()),
            TodoStatus::Completed => ("✓".green(), Style::new().dim()),
        };
        let text = Piece::new(todo.text.trim(), style);
        in_list(mark, &[text], width.saturating_sub(BORDERS))
    };
    let rows = todos.iter().flat_map(row).collect();
    let border = Style::new().dim();
    boxed("Todos".bold(), Some((label, None)), rows, border, width)
}
