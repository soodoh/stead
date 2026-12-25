//! The approval requests and questions of each Thread, by the Harness's own id for them. An open
//! one keeps its id when Steady restarts. A settled one stays, so that a late answer can be told
//! who came first.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_harness::request::{ApprovalOption, Question, RequestId};
use stead_protocol::server::Principal;
use stead_protocol::thread_log::{DeviceId, ItemId, ThreadId};

use super::{WriteTx, json};
use crate::mapper::OpenedRequest;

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
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE open_requests SET status = ?3, resolved_by = ?4
         WHERE thread_id = ?1 AND request_id = ?2",
    )?
    .execute(params![
        thread_id.as_str(),
        request_id.as_str(),
        json::encode(&status)?,
        json::encode_optional(resolved_by)?,
    ])?;
    Ok(())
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
