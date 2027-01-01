//! Turning a session's messages into Harness events.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::chat::{self, ChatFile, Lineage, Project, timestamp};
use super::replay::Chat;
use super::tools;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, ReasoningId, SubagentOutcome, SubagentScope, ToolCallId,
    ToolCallStatus, TurnCause, TurnOutcome,
};
use crate::instructions;
use crate::reader::SessionEvent;
use crate::time::Timestamp;

/// What Gemini CLI writes as the model's reply when a response was cut short.
pub(super) const INTERRUPTED: &str = "[The previous response was interrupted before it completed.]";

/// How the notices start that Gemini CLI logs when it stops without an answer.
const STOPPED: &[&str] = &[
    "Request cancelled.",
    "User cancelled the request.",
    // A hook stopped it.
    "Agent execution stopped:",
    "A potential loop was detected.",
    "The session has reached the maximum number of turns:",
    // The next request would be too large.
    "Sending this message (",
];

/// The tool that loads a skill.
const ACTIVATE_SKILL: &str = "activate_skill";

/// How what Gemini CLI itself writes as the user starts, whether part of a message or all of it.
const INJECTED: &[&str] = &[
    "<session_context>",
    "<hook_context>",
    "Here is the user's editor context",
    "Here is a summary of changes in the user's editor context",
    // Loop recovery. After a loop in a Turn's first response, what the user typed is the
    // message's `displayContent`, and the only copy of the prompt left.
    "System: Potential loop detected.",
    // The model answered a tool's result with nothing.
    "[System: You successfully executed a tool but returned an empty response.",
    "User has manually exited Plan Mode.",
    // `/directory add`.
    "- **Workspace Directories:**",
    // A shell command that the user ran with `!`, and what it printed.
    "I ran the following shell command:\n```sh\n",
];

/// The events of the session that `file` logs as `chat`. Of the Subagents it started, they only
/// tell that each started and finished. A Subagent's own session gives its conversation.
pub(super) fn map(project: &Project, file: &ChatFile, chat: &Chat) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        project,
        scope: file
            .parent_dir
            .is_some()
            .then(|| SubagentScope::new(&file.id)),
        subagents_dir: file.subagents_dir(),
        told: HashSet::new(),
        events: Vec::new(),
        turn: None,
        prompt: None,
        is_prompt_taken_back: false,
        for_next_turn: Vec::new(),
    };
    mapper.chat(chat);
    mapper.end();
    if file.parent_dir.is_none() {
        mapper.unnamed_subagents(chat);
    }
    mapper.events
}

/// Whether the session that `file` logs as `chat` ends with a Turn that isn't over.
pub(super) fn has_open_turn(project: &Project, file: &ChatFile, chat: &Chat) -> bool {
    map(project, file, chat)
        .iter()
        .rev()
        .find_map(|event| match event.event.kind {
            EventKind::TurnStarted { .. } => Some(true),
            EventKind::TurnFinished { .. } => Some(false),
            _ => None,
        })
        .unwrap_or_default()
}

/// The name Gemini CLI gives the directory of a session's Subagents.
pub(super) fn dir_name(session_id: &str) -> String {
    session_id
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || c == '-' => c,
            _ => '_',
        })
        .collect()
}

/// The record that events come from.
#[derive(Clone)]
struct Source {
    anchor: Anchor,
    timestamp: Option<Timestamp>,
}

impl Source {
    fn of(message: &Value) -> Option<Self> {
        Some(Self {
            anchor: Anchor::gemini_message_id(message["id"].as_str()?),
            timestamp: timestamp(&message["timestamp"]),
        })
    }
}

/// The Turn that is open.
struct Turn {
    last_source: Source,
    /// How it ended if nothing more comes, or `None` while Gemini CLI has more to do.
    outcome: Option<TurnOutcome>,
}

struct Mapper<'a> {
    project: &'a Project,
    /// The scope of every event, when the session is a Subagent's. A Subagent has no Turns.
    scope: Option<SubagentScope>,
    /// The directory under `chats/` with the Subagents' logs.
    subagents_dir: String,
    /// The Subagents already told, so that none is told twice.
    told: HashSet<String>,
    events: Vec<SessionEvent>,
    turn: Option<Turn>,
    /// The last message that the user sent.
    prompt: Option<Value>,
    /// Whether Gemini CLI took back a prompt since, so that what it shows is about that one.
    is_prompt_taken_back: bool,
    /// The calls of slash commands that the next Turn reports, with where they were logged.
    for_next_turn: Vec<(Source, Value)>,
}

impl Mapper<'_> {
    fn chat(&mut self, chat: &Chat) {
        // Gemini CLI takes back what it sent the model. What it showed the user happened anyway.
        let is_gone = |message: &Value, is_taken_back: bool| {
            is_taken_back && matches!(message["type"].as_str(), Some("user" | "gemini"))
        };
        let messages: Vec<&Value> = chat
            .log()
            .filter(|&(message, is_taken_back)| !is_gone(message, is_taken_back))
            .map(|(message, _)| message)
            .collect();
        let mut later = &messages[..];
        for (message, is_taken_back) in chat.log() {
            if is_gone(message, is_taken_back) {
                self.taken_back(message);
                continue;
            }
            later = &later[1..];
            let Some(source) = Source::of(message) else {
                continue;
            };
            match message["type"].as_str() {
                Some("user") if self.scope.is_some() => self.task(&source, message),
                Some("user") => self.user_message(&source, message),
                Some("gemini") => self.reply(&source, message, later),
                Some("error") => self.error(&source, text(&message["content"])),
                Some("info") => self.notice(&source, &text(&message["content"])),
                _ => {}
            }
        }
    }

    /// Notes what a message that Gemini CLI took back says about the Turn, which is all that is
    /// told of it.
    fn taken_back(&mut self, message: &Value) {
        if self.scope.is_some() || self.is_prompt_taken_back {
            return;
        }
        let outcome = if message["type"] == "gemini" {
            // The user declined what the model wanted to do.
            if !are_cancelled(&calls(message)) {
                return;
            }
            Some(TurnOutcome::Interrupted)
        } else if !responses(&message["content"]).is_empty() {
            return;
        } else if continues(message, self.prompt.as_ref()) {
            // The Turn went on until then.
            None
        } else if user_content(message).is_empty() {
            return;
        } else {
            self.is_prompt_taken_back = true;
            self.prompt = None;
            self.for_next_turn
                .retain(|(_, call)| call["name"] != ACTIVATE_SKILL);
            Some(TurnOutcome::Interrupted)
        };
        if let Some(turn) = &mut self.turn {
            turn.outcome = outcome.map(|outcome| turn.outcome.take().unwrap_or(outcome));
        }
    }

    fn emit(&mut self, source: &Source, kind: EventKind) {
        let mut event = Event::new(kind).with_anchor(source.anchor.clone());
        event.scope.clone_from(&self.scope);
        self.events.push(SessionEvent {
            timestamp: source.timestamp,
            event,
        });
    }

    /// Notes that the Turn now goes to `source`, starting one if none is open. `outcome` is how
    /// it ended if nothing more comes, or `None` while Gemini CLI has more to do.
    fn turn_goes_on(&mut self, source: &Source, outcome: Option<TurnOutcome>) {
        self.is_prompt_taken_back = false;
        if self.turn.is_none() {
            // No prompt opened it, so Gemini CLI went on by itself.
            self.start_turn(source, TurnCause::Harness);
        }
        self.turn = Some(Turn {
            last_source: source.clone(),
            outcome,
        });
    }

    fn start_turn(&mut self, source: &Source, cause: TurnCause) {
        self.emit(source, EventKind::TurnStarted { cause });
        self.turn = Some(Turn {
            last_source: source.clone(),
            outcome: None,
        });
    }

    /// Whether what Gemini CLI shows now can be about the Turn. It logs what slash commands show
    /// too, which says nothing about a Turn that is over.
    fn is_working(&self) -> bool {
        let turn = self.turn.as_ref();
        !self.is_prompt_taken_back && turn.is_some_and(|turn| turn.outcome.is_none())
    }

    /// Maps an error that Gemini CLI showed.
    fn error(&mut self, source: &Source, error: String) {
        if self.is_working() {
            self.turn_goes_on(source, Some(TurnOutcome::Failed { error }));
        }
    }

    /// Maps a notice that Gemini CLI showed. Most say nothing about the Turn.
    fn notice(&mut self, source: &Source, notice: &str) {
        if self.is_working() && says_stopped(notice) {
            self.turn_goes_on(source, Some(TurnOutcome::Interrupted));
        }
    }

    fn finish_turn(&mut self) {
        if let Some(turn) = self.turn.take() {
            // What Gemini CLI never came back to was cut short.
            let outcome = turn.outcome.unwrap_or(TurnOutcome::Interrupted);
            self.emit(&turn.last_source, EventKind::TurnFinished { outcome });
        }
    }

    /// Maps what the end of the log says. A Turn that isn't over stays open, because Gemini CLI
    /// may still be working on it.
    fn end(&mut self) {
        // No prompt followed these calls, so they stay where they were made.
        for (source, call) in std::mem::take(&mut self.for_next_turn) {
            let last = self.turn.as_ref().map(|turn| turn.last_source.clone());
            self.tool_call(&last.unwrap_or(source), &call, &[]);
        }
        if self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.outcome.is_some())
        {
            self.finish_turn();
        }
    }

    /// Maps a user message in a Subagent's log. The first is the task it was given, and Gemini
    /// CLI wrote the others.
    fn task(&mut self, source: &Source, message: &Value) {
        let content = user_content(message);
        if self.prompt.is_none() && !content.is_empty() {
            self.prompt = Some(message.clone());
            let echo = EventKind::UserMessage {
                command_id: None,
                content,
            };
            self.emit(source, echo);
        }
    }

    fn user_message(&mut self, source: &Source, message: &Value) {
        // The results of tool calls belong to the reply that made them.
        let responses = responses(&message["content"]);
        if !responses.is_empty() {
            if let Some(turn) = &mut self.turn
                && !responses.iter().all(is_by_slash_command)
            {
                turn.last_source = source.clone();
            }
            return;
        }
        if continues(message, self.prompt.as_ref()) {
            self.turn_goes_on(source, None);
            return;
        }
        let content = user_content(message);
        if content.is_empty() {
            return;
        }
        self.prompt = Some(message.clone());
        self.finish_turn();
        self.start_turn(source, TurnCause::Message);
        self.turn_goes_on(source, None);
        let echo = EventKind::UserMessage {
            command_id: None,
            content,
        };
        self.emit(source, echo);
        for (_, call) in std::mem::take(&mut self.for_next_turn) {
            self.tool_call(source, &call, &[]);
        }
    }

    /// Maps one response of the model: its thoughts, its text and the tools it called.
    /// `later` holds the messages after it, where the results of its calls can be.
    fn reply(&mut self, source: &Source, message: &Value, later: &[&Value]) {
        let id = source.anchor.value.as_str();
        let text = Some(text(&message["content"]))
            .filter(|text| text != INTERRUPTED)
            .unwrap_or_default();
        let thoughts = thoughts(message);
        let calls = calls(message);
        let is_silent = text.is_empty() && thoughts.is_empty();
        // A Subagent gets no commands.
        let is_main = self.scope.is_none();
        let is_by_command = |call: &Value| is_main && is_by_slash_command(call);
        // A skill is activated for the prompt that follows, but logged with the reply before it.
        let (for_next_turn, calls): (Vec<_>, Vec<_>) = calls.into_iter().partition(|call| {
            is_by_command(call) && (self.turn.is_none() || call["name"] == ACTIVATE_SKILL)
        });
        let kept = for_next_turn.into_iter().map(|call| (source.clone(), call));
        self.for_next_turn.extend(kept);
        let own_calls: Vec<&Value> = calls.iter().filter(|call| !is_by_command(call)).collect();
        // Gemini CLI also logs replies that hold nothing of the model's, such as one that
        // stands for a slash command's call. They say nothing about how the Turn ends.
        let is_empty = is_silent && own_calls.is_empty();
        if self.scope.is_none() && !is_empty {
            let outcome = if own_calls.is_empty() {
                (!text.is_empty()).then_some(TurnOutcome::Completed)
            } else {
                // Gemini CLI stops once the user cancelled every call.
                are_cancelled(own_calls).then_some(TurnOutcome::Interrupted)
            };
            self.turn_goes_on(source, outcome);
        }
        // A slash command's call goes with the end of the Turn, which it can be logged after.
        let ended_at = self.turn.as_ref().map(|turn| turn.last_source.clone());
        let calls: Vec<(Source, Value)> = calls
            .into_iter()
            .map(|call| {
                let ended_at = ended_at.clone().filter(|_| is_by_command(&call));
                (ended_at.unwrap_or_else(|| source.clone()), call)
            })
            .collect();
        for (number, thought) in thoughts.into_iter().enumerate() {
            let reasoning_id = ReasoningId::new(format!("{id}:{number}"));
            let started = EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone(),
            };
            self.emit(source, started);
            let delta = EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: thought,
            };
            self.emit(source, delta);
            self.emit(source, EventKind::ReasoningFinished { reasoning_id });
        }
        if !text.is_empty() {
            let message_id = MessageId::new(id);
            let started = EventKind::AssistantMessageStarted {
                message_id: message_id.clone(),
            };
            self.emit(source, started);
            let delta = EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: text,
            };
            self.emit(source, delta);
            let finished = EventKind::AssistantMessageFinished { message_id };
            self.emit(source, finished);
        }
        for (source, call) in calls {
            self.tool_call(&source, &call, later);
        }
    }

    fn tool_call(&mut self, source: &Source, call: &Value, later: &[&Value]) {
        let call_id = call["id"].as_str().unwrap_or_default();
        let name = call["name"].as_str().unwrap_or_default();
        let input = call["args"].clone();
        let started = EventKind::ToolCallStarted {
            call_id: ToolCallId::new(call_id),
            tool_name: name.to_owned(),
            tool_kind: tools::kind(name),
            title: tools::title(name, &input),
            input,
        };
        self.emit(source, started);

        // A call that was still running when it was recorded has its result in a later
        // message.
        let mut response = response_to(&call["result"], call_id).or_else(|| {
            later
                .iter()
                .find_map(|message| response_to(&message["content"], call_id))
        });
        if response.is_none() && !call["result"].is_null() {
            response = Some(call["result"].clone());
        }
        let status = match call["status"].as_str() {
            // It may still be running.
            _ if !is_finished(call)
                && response.is_none()
                && later.iter().all(|message| is_aside(message)) =>
            {
                return;
            }
            Some("success") => ToolCallStatus::Completed,
            Some("error" | "cancelled") => ToolCallStatus::Failed,
            _ if response
                .as_ref()
                .is_some_and(|it| it.get("error").is_none()) =>
            {
                ToolCallStatus::Completed
            }
            _ => ToolCallStatus::Failed,
        };
        let result = response.map(result);

        if let Some(agent) = call["agentId"].as_str() {
            self.subagent(source, agent, call, status, result.as_ref());
        }
        let finished = EventKind::ToolCallFinished {
            call_id: ToolCallId::new(call_id),
            status,
            result,
            images: Vec::new(),
        };
        self.emit(source, finished);
    }

    /// Tells that `call` started a Subagent, and how that finished.
    fn subagent(
        &mut self,
        source: &Source,
        agent: &str,
        call: &Value,
        status: ToolCallStatus,
        result: Option<&Value>,
    ) {
        if !self.told.insert(agent.to_owned()) {
            return;
        }
        let args = &call["args"];
        let prompt = args["prompt"].as_str().map(str::to_owned).or_else(|| {
            let file = self.subagent_files().find(|file| file.id == agent)?;
            prompt(&chat::load(&file.path).ok()?)
        });
        let agent_type = args["agent_name"]
            .as_str()
            .or_else(|| call["name"].as_str())
            .map(str::to_owned);
        let description = first_line(prompt.as_deref())
            .or_else(|| agent_type.clone())
            .unwrap_or_default();
        let subagent = SubagentScope::new(agent);
        let started = EventKind::SubagentStarted {
            subagent: subagent.clone(),
            call_id: call["id"].as_str().map(ToolCallId::new),
            description,
            agent_type,
            prompt,
        };
        self.emit(source, started);
        let shown = &call["resultDisplay"];
        let reported = shown["result"]
            .as_str()
            .or_else(|| result.and_then(Value::as_str))
            .map(str::to_owned);
        // Gemini CLI records a Subagent that died as a successful call, and says what
        // happened in what it displays. One that ran out of time or turns even displays as
        // completed, and only the reason tells.
        let failed = || SubagentOutcome::Failed {
            error: reported.clone().unwrap_or_default(),
        };
        let outcome = match (shown["state"].as_str(), shown["terminateReason"].as_str()) {
            (Some("cancelled"), _) | (_, Some("ABORTED")) => SubagentOutcome::Stopped,
            (Some("error"), _) => failed(),
            (_, Some(reason)) if reason != "GOAL" => failed(),
            _ if call["status"] == "cancelled" => SubagentOutcome::Stopped,
            _ if status == ToolCallStatus::Completed => SubagentOutcome::Completed,
            _ => failed(),
        };
        let finished = EventKind::SubagentFinished {
            subagent,
            outcome,
            result: reported,
        };
        self.emit(source, finished);
    }

    /// The logs of the session's Subagents, and of those that they started.
    fn subagent_files(&self) -> impl Iterator<Item = &ChatFile> {
        self.project
            .files
            .iter()
            .filter(|file| file.parent_dir.as_deref() == Some(self.subagents_dir.as_str()))
    }

    /// Tells the Subagents that no call names, each where it started. A call that was cut
    /// short never learns its Subagent's id. `own` is the session's own log.
    fn unnamed_subagents(&mut self, own: &Chat) {
        let logs: Vec<(String, Chat)> = self
            .subagent_files()
            .filter_map(|file| Some((file.id.clone(), chat::load(&file.path).ok()?)))
            .collect();
        let lineages: Vec<Lineage> = logs.iter().map(|(_, chat)| chat.lineage()).collect();
        let by_id: HashMap<&str, &Lineage> = logs
            .iter()
            .zip(&lineages)
            .map(|((id, _), lineage)| (id.as_str(), lineage))
            .collect();
        let taken_back = chat::taken_back(&own.lineage(), &by_id);
        // What another of them started is told in that one's session.
        let is_named = |id: &str| lineages.iter().any(|lineage| lineage.named.contains(id));
        let mut unnamed: Vec<(Option<Timestamp>, &str, &Chat)> = logs
            .iter()
            .zip(&lineages)
            .filter(|((id, _), _)| !is_named(id) && !taken_back.contains(id.as_str()))
            .map(|((id, chat), lineage)| (lineage.started_at, id.as_str(), chat))
            .collect();
        unnamed.sort_by_key(|&(started, id, _)| (started, id));
        for (started, agent, chat) in unnamed {
            // One that was cancelled can have taken back all it was told.
            let mut log = chat.log().filter_map(|(message, _)| Source::of(message));
            let Some(first) = log.next() else {
                continue;
            };
            let last = log.next_back().unwrap_or_else(|| first.clone());
            if !self.told.insert(agent.to_owned()) {
                continue;
            }
            let mut at = self
                .events
                .iter()
                .position(|event| started.is_some() && event.timestamp > started)
                .unwrap_or(self.events.len());
            // Not before the first Turn, which a log rewritten at a later time would ask for.
            let first_turn = self
                .events
                .iter()
                .position(|event| matches!(event.event.kind, EventKind::TurnStarted { .. }));
            at = at.max(first_turn.map_or(0, |turn| turn + 1));
            // Not between two Turns.
            if let Some(before) = at.checked_sub(1)
                && matches!(
                    self.events[before].event.kind,
                    EventKind::TurnFinished { .. }
                )
            {
                at = before;
            }
            let after = self.events.split_off(at);

            let subagent = SubagentScope::new(agent);
            let prompt = prompt(chat);
            let description = first_line(prompt.as_deref()).unwrap_or_default();
            let began = EventKind::SubagentStarted {
                subagent: subagent.clone(),
                call_id: None,
                description,
                agent_type: None,
                prompt,
            };
            self.emit(&first, began);
            let completed = chat
                .messages()
                .flat_map(calls)
                .any(|call| completes_task(&call));
            let outcome = if completed {
                SubagentOutcome::Completed
            } else {
                SubagentOutcome::Stopped
            };
            // While nothing came after it, it may still be at work.
            if completed || !after.is_empty() {
                let finished = EventKind::SubagentFinished {
                    subagent,
                    outcome,
                    result: None,
                };
                self.emit(&last, finished);
            }
            self.events.extend(after);
        }
    }
}

/// The parts of a message's content, which is a string, a part or a list of them.
pub(super) fn parts(content: &Value) -> Vec<Value> {
    match content {
        Value::Null => Vec::new(),
        Value::String(text) => vec![serde_json::json!({ "text": text })],
        Value::Array(parts) => parts.iter().flat_map(self::parts).collect(),
        part => vec![part.clone()],
    }
}

/// Whether a slash command such as `/my-skill` or `/setup-github` made a call, and not the
/// model. `call` can also be the response to one.
///
/// Gemini CLI gives such a call the id `<tool>-<ms>-<random hex>` and adds it to the reply before
/// it, or to an empty one of its own when it logged a notice since. A cancelled call of the model
/// can have `<tool>-<ms>-<index>`.
pub(super) fn is_by_slash_command(call: &Value) -> bool {
    let (Some(id), Some(name)) = (call["id"].as_str(), call["name"].as_str()) else {
        return false;
    };
    let rest = id
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-'));
    rest.and_then(|rest| rest.split_once('-'))
        .is_some_and(|(millis, random)| {
            millis.parse::<u64>().is_ok()
                && random.len() > 3
                && random.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Whether the user cancelled every call of a reply, after which Gemini CLI stops.
fn are_cancelled<'a>(calls: impl IntoIterator<Item = &'a Value>) -> bool {
    let mut calls = calls.into_iter().peekable();
    calls.peek().is_some() && calls.all(|call| call["status"] == "cancelled")
}

/// Whether Gemini CLI logs a message for the user alone and never sends it to the model: a
/// notice or error, or the empty reply that holds a slash command's call.
pub(super) fn is_for_user_only(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("user") => false,
        Some("gemini") => {
            let calls = message["toolCalls"].as_array();
            calls.is_some_and(|calls| !calls.is_empty() && calls.iter().all(is_by_slash_command))
                && text(&message["content"]).is_empty()
        }
        _ => true,
    }
}

/// Whether a `functionCall` stands for a call that is logged under another id. It has no id, or
/// one that Gemini CLI made up later.
fn is_stand_in(call: &Value) -> bool {
    match (call["id"].as_str(), call["name"].as_str()) {
        (Some(id), Some(name)) => id.starts_with(&format!("synth_{name}_")),
        (id, _) => id.is_none(),
    }
}

/// Whether a notice says that Gemini CLI stopped without an answer.
fn says_stopped(notice: &str) -> bool {
    STOPPED.iter().any(|start| notice.starts_with(start))
}

/// Whether `message` is a notice that Gemini CLI can show while it works.
fn is_aside(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("info") => !says_stopped(&text(&message["content"])),
        Some("warning") => true,
        _ => false,
    }
}

/// Whether a call is over, as its status says.
pub(super) fn is_finished(call: &Value) -> bool {
    matches!(
        call["status"].as_str(),
        Some("success" | "error" | "cancelled")
    )
}

/// Whether a call handed a Subagent's result to the session that started it.
fn completes_task(call: &Value) -> bool {
    call["name"] == "complete_task" && call["status"] == "success"
}

/// The first line of a Subagent's prompt, which describes its task.
fn first_line(prompt: Option<&str>) -> Option<String> {
    prompt?.trim().lines().next().map(str::to_owned)
}

/// The text of a content, without the model's thoughts.
pub(super) fn text(content: &Value) -> String {
    parts(content)
        .iter()
        .filter(|part| part["thought"] != true)
        .filter_map(|part| part["text"].as_str())
        .collect()
}

/// What Gemini CLI shows for a user message: what the user typed, where the content holds
/// what it was expanded to.
fn shown(message: &Value) -> &Value {
    match &message["displayContent"] {
        Value::Null => &message["content"],
        shown => shown,
    }
}

/// Whether Gemini CLI wrote `message` to go on with the Turn of `prompt`, for example because
/// an `AfterAgent` hook blocked its end. Such a message shows what the request before it did:
/// the prompt, or the result of a tool call.
///
/// A prompt that the user sent twice in a row is taken for one too when it was expanded and the
/// expansions open differently, such as a custom command that starts with a command's output:
/// the log doesn't tell the two apart.
fn continues(message: &Value, prompt: Option<&Value>) -> bool {
    if !responses(&message["displayContent"]).is_empty() {
        return true;
    }
    let Some(prompt) = prompt else {
        return false;
    };
    let opening = |content: &Value| {
        let parts = parts(content);
        first_line(parts.iter().find_map(|part| part["text"].as_str()))
    };
    let own = opening(&message["content"]);
    !message["displayContent"].is_null()
        && text(shown(message)) == text(shown(prompt))
        // A prompt that the user sent again opens with what they typed, or as it did before
        // where that was expanded, such as a custom command.
        && own != opening(shown(message))
        && own != opening(&prompt["content"])
}

/// What the user sent, or nothing for a message that Gemini CLI wrote itself.
fn user_content(message: &Value) -> Vec<ContentBlock> {
    let mut content: Vec<ContentBlock> = parts(shown(message))
        .into_iter()
        .filter_map(|part| {
            if let Some(text) = part["text"].as_str() {
                let injected = INJECTED.iter().any(|tag| text.starts_with(tag));
                return (!injected && !text.is_empty()).then(|| ContentBlock::text(text));
            }
            let data = part.get("inlineData").or_else(|| part.get("fileData"))?;
            let media_type = data["mimeType"].as_str().map(str::to_owned);
            let block = Attachment::Native {
                media_type,
                block: part.clone(),
            };
            Some(ContentBlock::attachment(block))
        })
        .collect();
    instructions::strip_prompt_block(&mut content);
    content
}

/// The text of a session's first user message.
fn prompt(chat: &Chat) -> Option<String> {
    chat.messages()
        .filter(|message| message["type"] == "user")
        .map(|message| {
            let raw = text(&message["content"]);
            instructions::strip_prompt_block_str(&raw).to_owned()
        })
        .find(|text| !text.is_empty())
}

/// What the model thought before a response.
fn thoughts(message: &Value) -> Vec<String> {
    // A message that Gemini CLI rebuilt from its history holds them as parts instead.
    let Some(thoughts) = message["thoughts"].as_array() else {
        return parts(&message["content"])
            .iter()
            .filter(|part| part["thought"] == true)
            .filter_map(|part| part["text"].as_str().map(str::to_owned))
            .collect();
    };
    thoughts
        .iter()
        .map(|thought| {
            let subject = thought["subject"].as_str().unwrap_or_default();
            let description = thought["description"].as_str().unwrap_or_default();
            match (subject, description) {
                ("", text) | (text, "") => text.to_owned(),
                (subject, description) => format!("**{subject}** {description}"),
            }
        })
        .filter(|thought| !thought.is_empty())
        .collect()
}

/// The tool calls of a response.
pub(super) fn calls(message: &Value) -> Vec<Value> {
    let mut calls = message["toolCalls"].as_array().cloned().unwrap_or_default();
    // A message that Gemini CLI rebuilt from its history names them in its content alone.
    for part in parts(&message["content"]) {
        let call = &part["functionCall"];
        if !is_stand_in(call) && !calls.iter().any(|known| known["id"] == call["id"]) {
            calls.push(call.clone());
        }
    }
    calls
}

/// The function responses in a content.
pub(super) fn responses(content: &Value) -> Vec<Value> {
    parts(content)
        .into_iter()
        .filter_map(|mut part| part.get_mut("functionResponse").map(Value::take))
        .collect()
}

/// What `content` says the call `call_id` returned. Gemini CLI can store the responses of
/// every call of a reply with each of them.
fn response_to(content: &Value, call_id: &str) -> Option<Value> {
    responses(content)
        .into_iter()
        .find(|response| response["id"] == call_id)
        .map(|mut response| response["response"].take())
}

/// A tool's output or error as the result of its call.
fn result(mut response: Value) -> Value {
    for member in ["output", "error"] {
        if response[member].is_string() {
            return response[member].take();
        }
    }
    response
}
