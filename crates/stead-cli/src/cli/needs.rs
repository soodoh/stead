//! `stead needs …`: list and answer Needs you items (Thread approvals and questions).

use std::io::Write;

use clap::Subcommand;
use clap::builder::NonEmptyStringValueParser;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use stead_protocol::Timestamp;
use stead_protocol::request::{RequestBody, ResponseBody};
use stead_protocol::thread_log::{
    ApprovalOptionId, ChoiceId, HarnessRequestId, ItemId, ItemKind, PromptAnswer, ThreadId,
};

use super::link::{Failure, Link, report_outcome, unexpected_response, write_json, write_line};
use super::{Cli, ExitStatus};
use crate::text::one_line;

const NEEDS_YOU_RECORD_KIND: &str = "needs_you";

/// The verbs on Needs you.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum NeedsCommand {
    /// List everything currently waiting in Needs you.
    List,
    /// Answer a Thread's approval request or question.
    Answer {
        /// The Needs you item id (from `stead needs list`).
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        id: String,
        /// Option id for an approval, or choice id / free-text answer for a question.
        #[arg(value_parser = NonEmptyStringValueParser::new())]
        choice: String,
        /// Optional message or explanation sent along with the answer.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct NeedsYouEntry {
    kind: String,
    title: String,
    thread_id: Option<ThreadId>,
    request_id: Option<HarnessRequestId>,
    created_at: Option<Timestamp>,
}

/// Runs `command` over a connected `link`.
pub(super) fn run(
    command: &NeedsCommand,
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    match command {
        NeedsCommand::List => list(cli, link, stdout),
        NeedsCommand::Answer { id, choice, reason } => {
            answer(cli, link, stdout, id, choice, reason.as_deref())
        }
    }
}

fn list(cli: &Cli, link: &mut Link<'_>, stdout: &mut impl Write) -> Result<ExitStatus, Failure> {
    let (_, records) = link.subscribe_environment_index()?;
    let mut entries: Vec<(&str, &Value, NeedsYouEntry)> = records
        .of_kind(NEEDS_YOU_RECORD_KIND)
        .map(|(key, value)| {
            let parsed = NeedsYouEntry::deserialize(value).unwrap_or_default();
            (key, value, parsed)
        })
        .collect();
    entries
        .sort_by(|(ka, _, a), (kb, _, b)| a.created_at.cmp(&b.created_at).then_with(|| ka.cmp(kb)));

    if cli.json {
        let json_items: Vec<Value> = entries
            .into_iter()
            .map(|(id, value, _)| {
                let mut map = match value {
                    Value::Object(existing) => existing.clone(),
                    other => {
                        let mut map = Map::new();
                        map.insert("value".to_owned(), other.clone());
                        map
                    }
                };
                map.insert("id".to_owned(), Value::String(id.to_owned()));
                Value::Object(map)
            })
            .collect();
        write_json(stdout, &json_items)?;
    } else if cli.quiet {
        for (id, _, _) in entries {
            write_line(stdout, id)?;
        }
    } else {
        for (id, _, entry) in entries {
            let thread = entry
                .thread_id
                .as_ref()
                .map(|id| one_line(id.as_str()))
                .unwrap_or_else(|| "-".to_owned());
            write_line(
                stdout,
                &format!(
                    "{}  {}  {}  {}",
                    one_line(id),
                    one_line(&entry.kind),
                    thread,
                    one_line(&entry.title),
                ),
            )?;
        }
    }
    Ok(ExitStatus::Ok)
}

fn answer(
    cli: &Cli,
    link: &mut Link<'_>,
    stdout: &mut impl Write,
    id: &str,
    choice: &str,
    reason: Option<&str>,
) -> Result<ExitStatus, Failure> {
    let (_, records) = link.subscribe_environment_index()?;
    let value = records
        .get(NEEDS_YOU_RECORD_KIND, id)
        .ok_or_else(|| Failure::request(format!("no Needs you item with id `{id}`")))?;
    let entry: NeedsYouEntry = NeedsYouEntry::deserialize(value)
        .map_err(|error| Failure::request(format!("can't read Needs you item `{id}`: {error}")))?;

    match entry.kind.as_str() {
        "approval" => {
            let (thread_id, request_id) = require_thread_request(id, &entry)?;
            let body = RequestBody::ApprovalAnswer {
                thread_id: thread_id.clone(),
                request_id: request_id.clone(),
                option_id: ApprovalOptionId::new(choice),
                message: reason.map(str::to_owned),
            };
            let ResponseBody::ApprovalAnswered = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            report_outcome(
                cli,
                stdout,
                &json!({
                    "id": id,
                    "thread_id": thread_id,
                    "request_id": request_id,
                    "option_id": choice,
                }),
                "answered",
            )?;
            Ok(ExitStatus::Ok)
        }
        "question" => {
            let (thread_id, request_id) = require_thread_request(id, &entry)?;
            let (_, items) = link.subscribe_thread_log(&thread_id, None)?;
            let item = items.get(&ItemId::new(id)).ok_or_else(|| {
                Failure::request(format!(
                    "question item `{id}` wasn't found in Thread `{thread_id}`"
                ))
            })?;
            let ItemKind::Question { prompts, .. } = &item.kind else {
                return Err(Failure::request(format!(
                    "item `{id}` in Thread `{thread_id}` is not a question"
                )));
            };
            let prompt = match prompts.as_slice() {
                [] => {
                    return Err(Failure::request(format!("question `{id}` has no prompts")));
                }
                [prompt] => prompt,
                _ => {
                    return Err(Failure::request(format!(
                        "question `{id}` has multiple prompts and can't be answered with a \
                         single choice from the CLI"
                    )));
                }
            };
            let is_choice = prompt.choices.iter().any(|c| c.id.as_str() == choice);
            let prompt_answer = if !is_choice && prompt.free_text {
                if reason.is_some() {
                    return Err(Failure::request(
                        "--reason can only be sent when picking a listed choice, not with a \
                         free-text answer",
                    ));
                }
                PromptAnswer {
                    prompt_id: prompt.id.clone(),
                    choices: Vec::new(),
                    other: Some(choice.to_owned()),
                }
            } else {
                // Forward matching choices directly; unknown choices on non-free-text prompts are
                // forwarded so Steady rejects them with the authoritative error.
                PromptAnswer {
                    prompt_id: prompt.id.clone(),
                    choices: vec![ChoiceId::new(choice)],
                    other: reason.map(str::to_owned),
                }
            };
            let body = RequestBody::QuestionAnswer {
                thread_id: thread_id.clone(),
                request_id: request_id.clone(),
                answers: vec![prompt_answer],
            };
            let ResponseBody::QuestionAnswered = link.call(body, |_| {})? else {
                return Err(unexpected_response());
            };
            report_outcome(
                cli,
                stdout,
                &json!({
                    "id": id,
                    "thread_id": thread_id,
                    "request_id": request_id,
                    "choice": choice,
                }),
                "answered",
            )?;
            Ok(ExitStatus::Ok)
        }
        other => Err(Failure::request(format!(
            "Needs you item `{id}` of kind `{other}` can't be answered from the CLI"
        ))),
    }
}

fn require_thread_request(
    id: &str,
    entry: &NeedsYouEntry,
) -> Result<(ThreadId, HarnessRequestId), Failure> {
    let thread_id = entry
        .thread_id
        .clone()
        .ok_or_else(|| Failure::request(format!("Needs you item `{id}` has no thread_id")))?;
    let request_id = entry
        .request_id
        .clone()
        .ok_or_else(|| Failure::request(format!("Needs you item `{id}` has no request_id")))?;
    Ok((thread_id, request_id))
}
