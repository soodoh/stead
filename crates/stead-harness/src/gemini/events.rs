//! Turning a session's messages into Harness events.

use std::collections::HashSet;

use serde_json::Value;

use super::chat::{self, Chat, ChatFile, Project, timestamp};
use super::tools;
use crate::command::{Attachment, ContentBlock};
use crate::event::{
    Anchor, Event, EventKind, MessageId, ReasoningId, SubagentOutcome, SubagentScope, ToolCallId,
    ToolCallStatus, TurnOutcome,
};
use crate::reader::SessionEvent;
use crate::time::Timestamp;

/// What Gemini CLI writes as the model's reply when a response was cut short.
const INTERRUPTED: &str = "[The previous response was interrupted before it completed.]";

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
];

/// The events of the session that `file` logs as `chat`, with those of its Subagents inside
/// the calls that started them.
pub(super) fn map(project: &Project, file: &ChatFile, chat: &Chat) -> Vec<SessionEvent> {
    let mut mapper = Mapper {
        project,
        // A Subagent's own Subagents are logged beside it, under the main session's id.
        subagents_dir: file
            .parent_dir
            .clone()
            .unwrap_or_else(|| dir_name(&file.id)),
        visited: HashSet::from([file.id.clone()]),
        events: Vec::new(),
        turn: None,
        prompt: None,
        for_next_turn: Vec::new(),
    };
    mapper.chat(chat, None);
    mapper.finish_turn();
    if file.parent_dir.is_none() {
        mapper.unnamed_subagents();
    }
    mapper.events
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
    /// How it ends if nothing more comes.
    outcome: TurnOutcome,
}

struct Mapper<'a> {
    project: &'a Project,
    /// The directory under `chats/` with the Subagents' logs.
    subagents_dir: String,
    /// The sessions already mapped, so that no log is mapped twice.
    visited: HashSet<String>,
    events: Vec<SessionEvent>,
    turn: Option<Turn>,
    /// The last message that the user sent.
    prompt: Option<Value>,
    /// The calls that slash commands made and the next Turn reports.
    for_next_turn: Vec<Value>,
}

impl Mapper<'_> {
    /// Maps a session's messages. `scope` is the Subagent whose session it is.
    fn chat(&mut self, chat: &Chat, scope: Option<&SubagentScope>) {
        let messages: Vec<&Value> = chat.messages().collect();
        for (index, message) in messages.iter().enumerate() {
            let Some(source) = Source::of(message) else {
                continue;
            };
            let id = source.anchor.value.as_str();
            match message["type"].as_str() {
                // A Subagent's prompt is reported where it starts.
                Some("user") if scope.is_none() => self.user_message(&source, message),
                Some("gemini") => self.reply(&source, id, message, &messages[index + 1..], scope),
                Some("error") if scope.is_none() => {
                    let error = text(&message["content"]);
                    self.turn_goes_on(&source, TurnOutcome::Failed { error });
                }
                _ => {}
            }
        }
    }

    fn emit(&mut self, source: &Source, scope: Option<&SubagentScope>, kind: EventKind) {
        let mut event = Event::new(kind).with_anchor(source.anchor.clone());
        event.scope = scope.cloned();
        self.events.push(SessionEvent {
            timestamp: source.timestamp,
            event,
        });
    }

    /// Notes that the Turn now goes to `source`, starting one if none is open.
    fn turn_goes_on(&mut self, source: &Source, outcome: TurnOutcome) {
        if self.turn.is_none() {
            self.emit(source, None, EventKind::TurnStarted);
        }
        self.turn = Some(Turn {
            last_source: source.clone(),
            outcome,
        });
    }

    fn finish_turn(&mut self) {
        if let Some(turn) = self.turn.take() {
            let outcome = turn.outcome;
            self.emit(&turn.last_source, None, EventKind::TurnFinished { outcome });
        }
    }

    fn user_message(&mut self, source: &Source, message: &Value) {
        // The results of tool calls belong to the reply that made them.
        let responses = responses(&message["content"]);
        if !responses.is_empty() {
            if let Some(turn) = &mut self.turn
                && !responses.iter().all(is_from_slash_command)
            {
                turn.last_source = source.clone();
            }
            return;
        }
        if continues(message, self.prompt.as_ref()) {
            self.turn_goes_on(source, TurnOutcome::Interrupted);
            return;
        }
        let content = user_content(message);
        if content.is_empty() {
            return;
        }
        self.prompt = Some(message.clone());
        self.finish_turn();
        self.turn_goes_on(source, TurnOutcome::Interrupted);
        let echo = EventKind::UserMessage {
            command_id: None,
            content,
        };
        self.emit(source, None, echo);
        for call in std::mem::take(&mut self.for_next_turn) {
            self.tool_call(source, &call, &[], None);
        }
    }

    /// Maps one response of the model: its thoughts, its text and the tools it called.
    /// `later` holds the messages after it, where the results of its calls can be.
    fn reply(
        &mut self,
        source: &Source,
        id: &str,
        message: &Value,
        later: &[&Value],
        scope: Option<&SubagentScope>,
    ) {
        let text = Some(text(&message["content"]))
            .filter(|text| text != INTERRUPTED)
            .unwrap_or_default();
        let thoughts = thoughts(message);
        let (slash_command_calls, calls): (Vec<_>, Vec<_>) =
            calls(message).into_iter().partition(is_from_slash_command);
        for call in slash_command_calls {
            // A skill is activated for the prompt that follows, but logged with the reply
            // before it.
            if self.turn.is_none() || call["name"] == "activate_skill" {
                self.for_next_turn.push(call);
            } else {
                self.tool_call(source, &call, later, scope);
            }
        }
        // Gemini CLI also logs replies that hold nothing of the model's, such as one that
        // stands for a slash command's call. They say nothing about how the Turn ends.
        if text.is_empty() && calls.is_empty() && thoughts.is_empty() {
            return;
        }
        if scope.is_none() {
            // A Subagent answers by calling `complete_task`.
            let answered =
                (calls.is_empty() && !text.is_empty()) || calls.iter().any(completes_task);
            let outcome = if answered {
                TurnOutcome::Completed
            } else {
                TurnOutcome::Interrupted
            };
            self.turn_goes_on(source, outcome);
        }
        for (number, thought) in thoughts.into_iter().enumerate() {
            let reasoning_id = ReasoningId::new(format!("{id}:{number}"));
            let started = EventKind::ReasoningStarted {
                reasoning_id: reasoning_id.clone(),
            };
            self.emit(source, scope, started);
            let delta = EventKind::ReasoningDelta {
                reasoning_id: reasoning_id.clone(),
                delta: thought,
            };
            self.emit(source, scope, delta);
            self.emit(source, scope, EventKind::ReasoningFinished { reasoning_id });
        }
        if !text.is_empty() {
            let message_id = MessageId::new(id);
            let started = EventKind::AssistantMessageStarted {
                message_id: message_id.clone(),
            };
            self.emit(source, scope, started);
            let delta = EventKind::AssistantTextDelta {
                message_id: message_id.clone(),
                delta: text,
            };
            self.emit(source, scope, delta);
            let finished = EventKind::AssistantMessageFinished { message_id };
            self.emit(source, scope, finished);
        }
        for call in calls {
            self.tool_call(source, &call, later, scope);
        }
    }

    fn tool_call(
        &mut self,
        source: &Source,
        call: &Value,
        later: &[&Value],
        scope: Option<&SubagentScope>,
    ) {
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
        self.emit(source, scope, started);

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
            self.subagent(source, agent, call, status, result.as_ref(), scope);
        }
        let finished = EventKind::ToolCallFinished {
            call_id: ToolCallId::new(call_id),
            status,
            result,
        };
        self.emit(source, scope, finished);
    }

    /// Maps the Subagent that `call` started, with what its log holds.
    fn subagent(
        &mut self,
        source: &Source,
        agent: &str,
        call: &Value,
        status: ToolCallStatus,
        result: Option<&Value>,
        scope: Option<&SubagentScope>,
    ) {
        if !self.visited.insert(agent.to_owned()) {
            return;
        }
        let file = self.project.files.iter().find(|file| {
            file.id == agent && file.parent_dir.as_deref() == Some(self.subagents_dir.as_str())
        });
        // A log that is gone or can't be read leaves the call and its result.
        let chat = file.and_then(|file| chat::load(&file.path).ok());
        let args = &call["args"];
        let prompt = args["prompt"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| chat.as_ref().and_then(prompt));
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
        self.emit(source, scope, started);
        if let Some(chat) = &chat {
            self.chat(chat, Some(&subagent));
        }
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
        self.emit(source, scope, finished);
    }

    /// Maps the Subagents that no call names, each where it started. A call that was cut
    /// short never learns its Subagent's id.
    fn unnamed_subagents(&mut self) {
        let mut unnamed: Vec<(Option<Timestamp>, &str, Chat)> = self
            .project
            .files
            .iter()
            .filter(|file| file.parent_dir.as_deref() == Some(self.subagents_dir.as_str()))
            .filter(|file| !self.visited.contains(&file.id))
            .filter_map(|file| {
                let chat = chat::load(&file.path).ok()?;
                let started = chat.metadata.get("startTime").and_then(timestamp);
                Some((started, file.id.as_str(), chat))
            })
            .collect();
        unnamed.sort_by_key(|&(started, id, _)| (started, id));
        for (started, agent, chat) in unnamed {
            let (Some(first), Some(last)) = (chat.messages().next(), chat.messages().next_back())
            else {
                continue;
            };
            let (Some(first), Some(last)) = (Source::of(first), Source::of(last)) else {
                continue;
            };
            // A Subagent that another of these started is already mapped.
            if !self.visited.insert(agent.to_owned()) {
                continue;
            }
            let mut at = self
                .events
                .iter()
                .position(|event| {
                    started.is_some() && event.event.scope.is_none() && event.timestamp > started
                })
                .unwrap_or(self.events.len());
            // Not before the first Turn, which a log rewritten at a later time would ask for.
            let first_turn = self
                .events
                .iter()
                .position(|event| matches!(event.event.kind, EventKind::TurnStarted));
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
            let prompt = prompt(&chat);
            let description = first_line(prompt.as_deref()).unwrap_or_default();
            let began = EventKind::SubagentStarted {
                subagent: subagent.clone(),
                call_id: None,
                description,
                agent_type: None,
                prompt,
            };
            self.emit(&first, None, began);
            self.chat(&chat, Some(&subagent));
            let completed = chat
                .messages()
                .flat_map(calls)
                .any(|call| completes_task(&call));
            let outcome = if completed {
                SubagentOutcome::Completed
            } else {
                SubagentOutcome::Stopped
            };
            let finished = EventKind::SubagentFinished {
                subagent,
                outcome,
                result: None,
            };
            self.emit(&last, None, finished);
            self.events.extend(after);
        }
    }
}

/// The parts of a message's content, which is a string, a part or a list of them.
fn parts(content: &Value) -> Vec<Value> {
    match content {
        Value::Null => Vec::new(),
        Value::String(text) => vec![serde_json::json!({ "text": text })],
        Value::Array(parts) => parts.iter().flat_map(self::parts).collect(),
        part => vec![part.clone()],
    }
}

/// Whether a slash command such as `/my-skill` or `/setup-github` made a call, and not the
/// model. `call` is the call or its response.
///
/// Gemini CLI gives such a call the id `<tool>-<ms>-<random hex>`. A cancelled call of the model
/// can have `<tool>-<ms>-<index>`.
fn is_from_slash_command(call: &Value) -> bool {
    let (Some(id), Some(name)) = (call["id"].as_str(), call["name"].as_str()) else {
        return false;
    };
    id.strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('-')?.split_once('-'))
        .is_some_and(|(millis, random)| {
            !millis.is_empty()
                && millis.bytes().all(|byte| byte.is_ascii_digit())
                && random.len() > 3
                && random.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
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
    parts(shown(message))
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
        .collect()
}

/// The text of a session's first user message.
fn prompt(chat: &Chat) -> Option<String> {
    chat.messages()
        .filter(|message| message["type"] == "user")
        .map(|message| text(&message["content"]))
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
        let Some(id) = call["id"].as_str() else {
            continue;
        };
        // What stands for a skill that a slash command activated has no id, or one that
        // Gemini CLI made up later. The call itself is logged under its own id.
        let made_up = call["name"]
            .as_str()
            .is_some_and(|name| id.starts_with(&format!("synth_{name}_")));
        if !made_up && !calls.iter().any(|known| known["id"] == call["id"]) {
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
