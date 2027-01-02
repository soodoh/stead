//! The approval requests and questions of each Thread, by the Harness's own id for them. An open
//! one keeps its id when Steady restarts. A settled one stays, so that a late answer can be told
//! who came first.
//!
//! Each open one is in [Needs you](crate::needs_you), under the id of its item in the Thread
//! log, from the transaction that opens it to the one that settles it.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use stead_harness::request::{ApprovalOption, Question, RequestId};
use stead_protocol::Timestamp;
use stead_protocol::project::ProjectId;
use stead_protocol::server::Principal;
use stead_protocol::thread_log::{DeviceId, ItemId, ItemKind, ThreadId};

use super::{WriteTx, json, needs_you as needs_you_table, thread_log};
use crate::mapper::OpenedRequest;
use crate::needs_you::{self, Content, Kind, NewItem, Owner};

/// Lifecycle state of a stored request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    /// Still waiting for an answer.
    Open,
    /// Answered with a valid choice/decision.
    Answered,
    /// Dismissed without answering (questions only).
    Dismissed,
    /// Withdrawn by the Harness or cancelled on process/holder end.
    Cancelled,
}

/// Who resolved an approval request or question.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolvedBy {
    /// Answered from the local Unix socket client.
    Local,
    /// Answered from a paired Device.
    Device {
        /// The paired Device that answered.
        device_id: DeviceId,
    },
    /// Answered by another Thread (M4 delegation; never for approvals).
    Thread {
        /// The Thread that answered.
        thread_id: ThreadId,
    },
}

impl ResolvedBy {
    /// Who a [`Principal`] represents.
    pub fn from_principal(principal: Principal) -> Self {
        match principal {
            Principal::Local => Self::Local,
            Principal::Device(device_id) => Self::Device {
                device_id: DeviceId::new(device_id.to_string()),
            },
        }
    }

    /// Human-readable description included in `already_answered` error messages.
    pub fn describe(&self) -> String {
        match self {
            Self::Local => "the local client".to_owned(),
            Self::Device { device_id } => format!("Device {device_id}"),
            Self::Thread { thread_id } => format!("Thread {thread_id}"),
        }
    }

    /// The `device_id` to write into a Thread log [`Resolution`](stead_protocol::thread_log::Resolution).
    pub fn device_id(&self) -> Option<DeviceId> {
        match self {
            Self::Device { device_id } => Some(device_id.clone()),
            Self::Local | Self::Thread { .. } => None,
        }
    }

    /// The `thread_id` to write into a Thread log [`Resolution`](stead_protocol::thread_log::Resolution).
    pub fn thread_id(&self) -> Option<ThreadId> {
        match self {
            Self::Thread { thread_id } => Some(thread_id.clone()),
            Self::Local | Self::Device { .. } => None,
        }
    }
}

/// Harness-side validation payload saved alongside an open request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RequestPayload {
    /// Approval request options.
    Approval {
        /// Allowed options reported by the Harness.
        options: Vec<ApprovalOption>,
    },
    /// Question definitions from `#452`.
    Question {
        /// Prompts to validate answers against.
        questions: Vec<Question>,
    },
    /// Stead's own per-Project pi trust question (`#451`).
    ProjectTrust {
        /// The Project whose pi trust decision is being asked.
        project_id: ProjectId,
        /// Prompt definition to validate answers against.
        questions: Vec<Question>,
    },
}

/// An approval request or question, open or settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRequest {
    /// The Harness's id for it, which stays the same when Steady restarts.
    pub request_id: RequestId,
    /// Its item in the Thread log.
    pub item_id: ItemId,
    /// What an answer is checked against.
    pub payload: RequestPayload,
    /// Whether it still waits.
    pub status: RequestStatus,
    /// Who settled it, unless it was cancelled.
    pub resolved_by: Option<ResolvedBy>,
}

/// Records an opened approval or question. It takes the place of a settled one with the same id:
/// a Harness may number its requests anew in each process.
pub fn record_open(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request: &OpenedRequest,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let (request_id, item_id, payload) = match request {
        OpenedRequest::Approval {
            request_id,
            item_id,
            options,
        } => {
            let options = options.clone();
            (request_id, item_id, RequestPayload::Approval { options })
        }
        OpenedRequest::Question {
            request_id,
            item_id,
            questions,
            ..
        } => {
            let questions = questions.clone();
            (request_id, item_id, RequestPayload::Question { questions })
        }
    };
    tx.prepare_cached(
        "INSERT INTO open_requests (thread_id, request_id, item_id, payload, status)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (thread_id, request_id) DO UPDATE
         SET item_id = excluded.item_id, payload = excluded.payload, status = excluded.status,
             resolved_by = NULL",
    )?
    .execute(params![
        thread_id.as_str(),
        request_id.as_str(),
        item_id.as_str(),
        json::encode(&payload)?,
        json::encode(&RequestStatus::Open)?,
    ])?;
    add_to_needs_you(tx, thread_id, request_id, item_id, now)
}

/// Records an opened Stead pi project-trust question for `project_id` on `thread_id`, and
/// publishes its Needs you item.
pub fn record_project_trust(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request_id: &RequestId,
    item_id: &ItemId,
    project_id: &ProjectId,
    questions: Vec<Question>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let payload = RequestPayload::ProjectTrust {
        project_id: project_id.clone(),
        questions,
    };
    tx.prepare_cached(
        "INSERT INTO open_requests (thread_id, request_id, item_id, payload, status)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (thread_id, request_id) DO UPDATE
         SET item_id = excluded.item_id, payload = excluded.payload, status = excluded.status,
             resolved_by = NULL",
    )?
    .execute(params![
        thread_id.as_str(),
        request_id.as_str(),
        item_id.as_str(),
        json::encode(&payload)?,
        json::encode(&RequestStatus::Open)?,
    ])?;
    add_to_needs_you(tx, thread_id, request_id, item_id, now)
}

/// Every currently open pi project-trust question for `project_id`.
pub fn open_project_trust_for_project(
    connection: &Connection,
    project_id: &ProjectId,
) -> rusqlite::Result<Vec<(ThreadId, StoredRequest)>> {
    connection
        .prepare_cached(
            "SELECT thread_id, request_id, item_id, payload, status, resolved_by
             FROM open_requests
             WHERE status = ?1
               AND payload ->> '$.type' = 'project_trust'
               AND payload ->> '$.project_id' = ?2",
        )?
        .query_map(
            params![json::encode(&RequestStatus::Open)?, project_id.as_str()],
            |row| {
                Ok((
                    ThreadId::new(row.get::<_, String>(0)?),
                    StoredRequest {
                        request_id: RequestId::new(row.get::<_, String>(1)?),
                        item_id: ItemId::new(row.get::<_, String>(2)?),
                        payload: json::get(row, 3)?,
                        status: json::get(row, 4)?,
                        resolved_by: json::get_optional(row, 5)?,
                    },
                ))
            },
        )?
        .collect()
}

/// Every currently open pi project-trust question on `thread_id`, paired with its Project id.
pub fn open_project_trust_on_thread(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<(ProjectId, StoredRequest)>> {
    connection
        .prepare_cached(
            "SELECT payload ->> '$.project_id', request_id, item_id, payload, status, resolved_by
             FROM open_requests
             WHERE thread_id = ?1
               AND status = ?2
               AND payload ->> '$.type' = 'project_trust'",
        )?
        .query_map(
            params![thread_id.as_str(), json::encode(&RequestStatus::Open)?],
            |row| {
                Ok((
                    ProjectId::new(row.get::<_, String>(0)?),
                    StoredRequest {
                        request_id: RequestId::new(row.get::<_, String>(1)?),
                        item_id: ItemId::new(row.get::<_, String>(2)?),
                        payload: json::get(row, 3)?,
                        status: json::get(row, 4)?,
                        resolved_by: json::get_optional(row, 5)?,
                    },
                ))
            },
        )?
        .collect()
}

/// Gives every open request that has no Needs you item one, which a database from before Needs
/// you can have. The item's time of creation is then `now`.
pub fn publish_all(tx: &mut WriteTx<'_>, now: Timestamp) -> rusqlite::Result<()> {
    let open: Vec<(ThreadId, RequestId, ItemId)> = tx
        .prepare_cached(
            "SELECT thread_id, request_id, item_id FROM open_requests WHERE status = ?1",
        )?
        .query_map([json::encode(&RequestStatus::Open)?], |row| {
            Ok((
                ThreadId::new(row.get::<_, String>(0)?),
                RequestId::new(row.get::<_, String>(1)?),
                ItemId::new(row.get::<_, String>(2)?),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (thread_id, request_id, item_id) in open {
        if needs_you_table::get(tx, item_id.as_str())?.is_none() {
            add_to_needs_you(tx, &thread_id, &request_id, &item_id, now)?;
        }
    }
    Ok(())
}

/// Puts an open request in Needs you, with what its item in the Thread log says.
fn add_to_needs_you(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request_id: &RequestId,
    item_id: &ItemId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(item) = thread_log::created_item(tx, thread_id, item_id)? else {
        return Ok(());
    };
    let mut details = Map::new();
    details.insert("request_id".to_owned(), request_id.as_str().into());
    let (kind, title, summary) = match item.kind {
        ItemKind::ApprovalRequest {
            tool_name,
            title,
            reason,
            ..
        } => {
            let title = first_with_words(&[&title, &tool_name], "Approval request");
            details.insert("tool_name".to_owned(), Value::String(tool_name));
            (Kind::APPROVAL, title, reason)
        }
        ItemKind::Question { prompts, .. } => {
            let names = prompts
                .first()
                .map(|first| [first.header.as_deref().unwrap_or_default(), &first.text]);
            let title = first_with_words(names.as_ref().map_or(&[], |names| names), "Question");
            let texts: Vec<&str> = prompts.iter().map(|prompt| prompt.text.as_str()).collect();
            let summary =
                Some(texts.join("\n")).filter(|texts| !texts.trim().is_empty() && *texts != title);
            (Kind::QUESTION, title, summary)
        }
        _ => return Ok(()),
    };
    let item = NewItem {
        id: item_id.as_str().to_owned(),
        kind,
        owner: Owner::Thread(thread_id.clone()),
        content: Content {
            title,
            summary,
            details,
        },
    };
    if needs_you::create(tx, item, now)?.is_err() {
        tracing::error!(%thread_id, %item_id, "the request is too large for Needs you");
    }
    Ok(())
}

/// Looks up one request for a Thread, whether still open or already resolved.
pub fn get(
    connection: &Connection,
    thread_id: &ThreadId,
    request_id: &RequestId,
) -> rusqlite::Result<Option<StoredRequest>> {
    connection
        .prepare_cached(
            "SELECT request_id, item_id, payload, status, resolved_by FROM open_requests
             WHERE thread_id = ?1 AND request_id = ?2",
        )?
        .query_row([thread_id.as_str(), request_id.as_str()], decode)
        .optional()
}

/// Records how a request that was open ended, and who settled it.
pub fn resolve(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    request_id: &RequestId,
    status: RequestStatus,
    resolved_by: Option<&ResolvedBy>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let item_id: Option<String> = tx
        .prepare_cached(
            "UPDATE open_requests SET status = ?3, resolved_by = ?4
             WHERE thread_id = ?1 AND request_id = ?2
             RETURNING item_id",
        )?
        .query_row(
            params![
                thread_id.as_str(),
                request_id.as_str(),
                json::encode(&status)?,
                json::encode_optional(resolved_by)?,
            ],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(item_id) = item_id {
        needs_you::resolve(tx, &item_id, now)?;
    }
    Ok(())
}

/// The first of `names` that isn't blank, or else `fallback`.
fn first_with_words(names: &[&str], fallback: &str) -> String {
    let named = names.iter().find(|name| !name.trim().is_empty());
    (*named.unwrap_or(&fallback)).to_owned()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredRequest> {
    Ok(StoredRequest {
        request_id: RequestId::new(row.get::<_, String>(0)?),
        item_id: ItemId::new(row.get::<_, String>(1)?),
        payload: json::get(row, 2)?,
        status: json::get(row, 3)?,
        resolved_by: json::get_optional(row, 4)?,
    })
}
