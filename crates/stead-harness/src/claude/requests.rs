//! What Claude asks the user. Approvals, plans and questions all arrive as `can_use_tool`
//! requests, and all are answered with a permission result.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{modes, tools, wire};
use crate::capabilities::AccessLevel;
use crate::event::{Event, EventKind, ToolCallId};
use crate::request::{
    ApprovalOption, ApprovalOptionKind, OptionId, Question, QuestionAnswer, QuestionId,
    QuestionOption, RequestId,
};

const ASK_TOOL: &str = "AskUserQuestion";
/// The tool Claude ends plan mode with, which hands over its plan.
pub(super) const PLAN_TOOL: &str = "ExitPlanMode";

/// A request that waits for the user's answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OpenRequest {
    pub(super) id: RequestId,
    /// The event that asked the user.
    pub(super) asked: Event,
    pub(super) ask: Ask,
}

/// What a request asks, with what its answer needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Ask {
    Approval {
        choices: Vec<(OptionId, Choice)>,
    },
    /// Holds the tool's input, which goes back with the answers in it.
    Question {
        input: Value,
    },
}

/// What an option of an approval request does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Choice {
    Allow,
    /// Allows the action and makes these changes to Claude's permissions.
    AllowAlways(Vec<Value>),
    /// Allows Claude to carry out its plan.
    ApprovePlan,
    Deny,
}

impl Ask {
    /// Reads a request. Returns it with the event that asks the user. `planning` is whether
    /// plan mode is on, which no option but the approval of a plan may end.
    pub(super) fn new(
        request_id: RequestId,
        request: wire::CanUseTool,
        planning: bool,
    ) -> (Self, EventKind) {
        let call_id = Some(ToolCallId::new(&*request.tool_use_id));
        if request.tool_name == ASK_TOOL
            && let Some(questions) = questions(&request.input)
        {
            let asked = EventKind::QuestionAsked {
                request_id,
                call_id,
                questions: questions.into_iter().map(shown).collect(),
                blocking: true,
            };
            let input = request.input;
            return (Self::Question { input }, asked);
        }
        let mut choices = Vec::new();
        let mut options = Vec::new();
        for (id, kind, label, choice) in approval_options(&request, planning) {
            let id = OptionId::new(id);
            choices.push((id.clone(), choice));
            options.push(ApprovalOption { id, kind, label });
        }
        let title = if request.tool_name == PLAN_TOOL {
            "Approve the plan".to_owned()
        } else {
            let title = request.title;
            plain_text(&title.unwrap_or_else(|| tools::title(&request.tool_name, &request.input)))
        };
        let asked = EventKind::ApprovalRequested {
            request_id,
            call_id,
            title,
            reason: request.decision_reason.map(|reason| plain_text(&reason)),
            input: request.input,
            options,
        };
        (Self::Approval { choices }, asked)
    }

    /// What an option of this approval request does, if it has that option.
    pub(super) fn choice(&self, option: &OptionId) -> Option<&Choice> {
        let Self::Approval { choices } = self else {
            return None;
        };
        let (_, choice) = choices.iter().find(|(id, _)| id == option)?;
        Some(choice)
    }

    /// The permission result that answers this question, with answers that were checked.
    /// `mark_unanswered` is whether Claude takes a note on why a question has no answer.
    pub(super) fn answered(
        &self,
        answers: &[QuestionAnswer],
        mark_unanswered: bool,
    ) -> Option<Value> {
        let Self::Question { input } = self else {
            return None;
        };
        let mut texts = Vec::new();
        for question in questions(input)? {
            let answer = answers.iter().find(|a| a.question_id == question.id);
            let mut parts = Vec::new();
            for id in answer.into_iter().flat_map(|answer| &answer.selected) {
                let option = question.options.iter().find(|option| option.id == *id)?;
                parts.push(option.label.as_str());
            }
            let text = answer.and_then(|answer| answer.text.as_deref());
            parts.extend(text.filter(|text| !text.trim().is_empty()));
            // Claude reads several answers as one text with commas.
            let text = (!parts.is_empty()).then(|| parts.join(", "));
            texts.push((question.text, text));
        }
        Some(question_result(
            input,
            texts,
            mark_unanswered.then_some("skipped"),
        ))
    }

    /// The permission result that closes this question because the user replies with a message.
    pub(super) fn dismissed(&self, mark_unanswered: bool) -> Option<Value> {
        let Self::Question { input } = self else {
            return None;
        };
        let texts = questions(input)?.into_iter().map(|q| (q.text, None));
        Some(question_result(
            input,
            texts,
            mark_unanswered.then_some("replied_in_chat"),
        ))
    }
}

impl Choice {
    /// Removes a change of the permission mode. Returns whether there was one.
    pub(super) fn remove_mode_change(&mut self) -> bool {
        let Self::AllowAlways(updates) = self else {
            return false;
        };
        let before = updates.len();
        updates.retain(|update| update["type"] != "setMode");
        updates.len() < before
    }

    /// The permission result for this choice. `message` is what the user said about it, and
    /// `after_plan` the mode to leave plan mode in, if not the one from before it.
    pub(super) fn result(&self, message: Option<&str>, after_plan: Option<&str>) -> Value {
        let set_mode = |mode| json!({"type": "setMode", "mode": mode, "destination": "session"});
        let (class, updates) = match self {
            Self::Allow => ("user_temporary", Vec::new()),
            Self::AllowAlways(updates) => ("user_permanent", updates.clone()),
            Self::ApprovePlan => (
                "user_temporary",
                after_plan.map(set_mode).into_iter().collect(),
            ),
            Self::Deny => {
                return json!({
                    "behavior": "deny",
                    "message": denial(message),
                    "decisionClassification": "user_reject",
                });
            }
        };
        let mut result = json!({"behavior": "allow", "decisionClassification": class});
        if !updates.is_empty() {
            result["updatedPermissions"] = updates.into();
        }
        result
    }
}

/// What Claude reads about a denial, in the words Claude Code itself uses. A bare message would
/// look like an error from the tool, which Claude doesn't take as the user's wish.
fn denial(message: Option<&str>) -> String {
    let rejected =
        "The user doesn't want to proceed with this tool use. The tool use was rejected.";
    match message.filter(|message| !message.trim().is_empty()) {
        Some(message) => {
            format!("{rejected} To tell you how to proceed, the user said:\n{message}")
        }
        None => rejected.to_owned(),
    }
}

/// The options of an approval request, in the order to show them.
fn approval_options(
    request: &wire::CanUseTool,
    planning: bool,
) -> Vec<(&'static str, ApprovalOptionKind, String, Choice)> {
    use ApprovalOptionKind::{AllowAlways, AllowOnce, DenyOnce};

    if request.tool_name == PLAN_TOOL {
        return vec![
            (
                "allow",
                AllowOnce,
                "Approve the plan".to_owned(),
                Choice::ApprovePlan,
            ),
            ("deny", DenyOnce, "Keep planning".to_owned(), Choice::Deny),
        ];
    }
    let mut options = vec![("allow", AllowOnce, "Allow once".to_owned(), Choice::Allow)];
    // Claude suggests everything it would take to stop asking, a rule and a broader mode at
    // once. Each is an option of its own, so that saving a rule never raises the access level.
    let mut suggestions = Suggestions::of(request);
    if planning {
        // Claude suggests a mode even then, and taking it would end plan mode.
        suggestions.mode = None;
    }
    if let Some(label) = suggestions.rule_label() {
        let updates = [&*suggestions.rules, &suggestions.directories].concat();
        options.push((
            "allow_always",
            AllowAlways,
            label,
            Choice::AllowAlways(updates),
        ));
    }
    if let Some((mode, level)) = &suggestions.mode {
        let updates = [suggestions.directories.as_slice(), &[(*mode).clone()]].concat();
        let label = match level {
            AccessLevel::Supervised => "Allow, and ask about edits and commands",
            AccessLevel::AutoAcceptEdits => "Allow, and stop asking about edits",
            AccessLevel::Auto => "Allow, and let Claude decide when to ask",
            AccessLevel::FullAccess => "Allow, and never ask again",
        };
        let label = match suggestions.folders() {
            Some(folders) => format!("{label}, also in {folders}"),
            None => label.to_owned(),
        };
        options.push((
            "allow_mode",
            AllowAlways,
            label,
            Choice::AllowAlways(updates),
        ));
    }
    options.push(("deny", DenyOnce, "Deny".to_owned(), Choice::Deny));
    options
}

/// The permission updates Claude suggests with a request, sorted by what they do.
#[derive(Default)]
struct Suggestions<'a> {
    rules: Vec<Value>,
    directories: Vec<Value>,
    mode: Option<(&'a Value, AccessLevel)>,
    offers_rule: bool,
}

impl<'a> Suggestions<'a> {
    fn of(request: &'a wire::CanUseTool) -> Self {
        let mut suggestions = Self {
            offers_rule: !request.suppress_always_allow_rule,
            ..Self::default()
        };
        // Claude drops any update that comes with such an answer.
        if request.auto_mode_unchecked {
            return suggestions;
        }
        for update in &request.permission_suggestions {
            match update["type"].as_str() {
                Some("addRules") if update["behavior"] == "allow" => {
                    suggestions.rules.push(update.clone());
                }
                Some("addDirectories") => suggestions.directories.push(update.clone()),
                Some("setMode") => {
                    let level = update["mode"].as_str().and_then(modes::access_level);
                    suggestions.mode = level.map(|level| (update, level));
                }
                _ => {}
            }
        }
        suggestions
    }

    /// Says everything that always allowing the action allows, or returns `None` where Claude
    /// doesn't offer that by itself.
    fn rule_label(&self) -> Option<String> {
        if !self.offers_rule {
            return None;
        }
        let scope = |updates: &[Value]| match updates.first()?["destination"].as_str() {
            Some("userSettings") => Some("everywhere"),
            Some("localSettings" | "projectSettings") => Some("in this project"),
            _ => Some("in this session"),
        };
        let rules = listed(&self.rules, "rules", |rule| {
            let tool = rule["toolName"].as_str()?;
            Some(match rule["ruleContent"].as_str() {
                Some(content) => format!("{tool}({})", shortened(content)),
                None => tool.to_owned(),
            })
        });
        let work = self.folders().zip(scope(&self.directories));
        let work = work.map(|(folders, scope)| format!("work in {folders} {scope}"));
        match (rules.zip(scope(&self.rules)), work) {
            (Some((rules, scope)), None) => Some(format!("Always allow {rules} {scope}")),
            (Some((rules, scope)), Some(work)) => {
                Some(format!("Always allow {rules} {scope}, and {work}"))
            }
            // With a mode, the folders are part of that option.
            (None, Some(work)) if self.mode.is_none() => Some(format!("Always allow {work}")),
            (None, _) => None,
        }
    }

    /// The folders that Claude may work in from then on, if it suggests any.
    fn folders(&self) -> Option<String> {
        listed(&self.directories, "directories", |folder| {
            Some(shortened(folder.as_str()?))
        })
    }
}

/// What `updates` have in `field`, as text, or `None` if that is nothing.
fn listed(
    updates: &[Value],
    field: &str,
    show: impl Fn(&Value) -> Option<String>,
) -> Option<String> {
    let entries = updates.iter().filter_map(|update| update[field].as_array());
    let shown: Vec<String> = entries.flatten().filter_map(show).collect();
    (!shown.is_empty()).then(|| shown.join(", "))
}

/// `text` on one line, cut where it gets too long for an option.
fn shortened(text: &str) -> String {
    const LIMIT: usize = 60;
    let line = plain_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match line.char_indices().nth(LIMIT) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

/// `text` without terminal escape sequences and control characters, which Claude passes on
/// from what a tool was called with.
fn plain_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.next() {
                // A control sequence ends at its final byte.
                Some('[') => {
                    chars.find(|c| ('@'..='~').contains(c));
                }
                // A string, such as a window title, ends at BEL or ESC \.
                Some(']' | 'P' | '^' | '_') => {
                    if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}')) == Some('\u{1b}') {
                        chars.next();
                    }
                }
                Some(' '..='/') => {
                    chars.find(|c| ('0'..='~').contains(c));
                }
                _ => {}
            }
        } else if !c.is_control() || matches!(c, '\n' | '\t') {
            plain.push(c);
        }
    }
    plain
}

/// The questions in the ask tool's input, or `None` if it has none the user could answer.
///
/// Claude has no ids for questions and options, so their positions, from 1, name them.
fn questions(input: &Value) -> Option<Vec<Question>> {
    let questions = Vec::<wire::Question>::deserialize(input.get("questions")?).ok()?;
    let position = |index: usize| (index + 1).to_string();
    let questions: Vec<Question> = questions
        .into_iter()
        .enumerate()
        .map(|(index, question)| Question {
            id: QuestionId::new(position(index)),
            header: question.header.filter(|header| !header.is_empty()),
            text: question.question,
            options: question
                .options
                .into_iter()
                .enumerate()
                .map(|(index, option)| QuestionOption {
                    id: OptionId::new(position(index)),
                    label: option.label,
                    description: option.description.filter(|text| !text.is_empty()),
                    preview: option.preview.filter(|text| !text.is_empty()),
                })
                .collect(),
            multi_select: question.multi_select,
            free_text: true,
            required: false,
            default: None,
            min_selected: None,
            max_selected: None,
        })
        .collect();
    (!questions.is_empty()).then_some(questions)
}

/// A question as the user reads it. Its answer still goes by the text Claude wrote.
fn shown(question: Question) -> Question {
    let plain = |text: String| plain_text(&text);
    let options = question.options.into_iter().map(|option| QuestionOption {
        label: plain(option.label),
        description: option.description.map(plain),
        preview: option.preview.map(plain),
        ..option
    });
    Question {
        header: question.header.map(plain),
        text: plain(question.text),
        options: options.collect(),
        ..question
    }
}

/// The permission result for the ask tool. `texts` has each question's text and its answer, and
/// `unanswered` is the note for those without one.
fn question_result(
    input: &Value,
    texts: impl IntoIterator<Item = (String, Option<String>)>,
    unanswered: Option<&str>,
) -> Value {
    let mut answers = Map::new();
    let mut annotations = Map::new();
    for (question, answer) in texts {
        if let Some(answer) = answer {
            answers.insert(question, answer.into());
        } else if let Some(unanswered) = unanswered {
            annotations.insert(question, json!({"unanswered": unanswered}));
        }
    }
    let mut input = input.clone();
    input["answers"] = answers.into();
    if !annotations.is_empty() {
        input["annotations"] = annotations.into();
    }
    json!({
        "behavior": "allow",
        "updatedInput": input,
        "decisionClassification": "user_temporary",
    })
}
