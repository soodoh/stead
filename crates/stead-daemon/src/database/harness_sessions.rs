//! The Threads' Harness sessions: what Steady needs to resume each one, the mapper's state,
//! and the process that runs it, if one does. A Thread's current session is its last.
//!
//! Only the current session has a process, so a Thread gets its next one once the process of the
//! current one has ended. The exception is a Harness that moves to another session by itself,
//! which takes its process [along](follow).
//!
//! The mapping state changes both when the Harness says something and when a request is
//! accepted, so nothing keeps a copy of it between transactions. The adapter's state changes
//! only with its process's runner, which does keep it in memory.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_harness::{Anchor, AnchorKind, Capabilities, Capability, NativeSessionId, StateBlob};
use stead_holder::paths::HolderId;
use stead_protocol::Timestamp;
use stead_protocol::thread::{BackgroundWorkReport, HarnessCommand};
use stead_protocol::thread_log::{HandoffReason, ItemId, ThreadId};

use super::holders::decode_id;
use super::{WriteTx, json, outbox, thread_log, threads};
use crate::harnesses::replacement::RunsWith;
use crate::mapper::{MappingState, SessionUpdate};
use crate::model_options::Report;
use crate::profile::ContinuationKey;

/// Selects the current Harness session of the Thread `?1`.
macro_rules! current {
    ($statement:literal) => {
        concat!(
            $statement,
            " WHERE thread_id = ?1 AND session_index =
             (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)"
        )
    };
}

/// A Harness session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessSession {
    /// Its place among the Thread's Harness sessions, from 0.
    pub index: u32,
    /// How it started, unless it is the Thread's first.
    pub start: Option<SessionStart>,
    /// The Harness's own id for it, once it is known.
    pub native_id: Option<NativeSessionId>,
    /// Whether the Harness has started a Turn in it, so there is something to resume.
    pub resumable: bool,
    /// The Harness and home directory it was last launched with. It is `None` until then, and for
    /// a session from before these were kept.
    pub continuation_key: Option<ContinuationKey>,
    /// What it supports, as the Harness last reported.
    pub capabilities: Option<Capabilities>,
    /// Slash commands and skills advertised by the running Harness.
    pub commands: Vec<HarnessCommand>,
    /// Latest Suggested reply offered by the Harness for this session, if any.
    pub suggested_reply: Option<String>,
    /// The model options that the Harness last said it offers. They can be for a profile or model
    /// that the Thread no longer runs on, and stay when the process ends.
    pub model_options: Option<Report>,
    /// Live Background work reported by the running Harness.
    pub background_work: BackgroundWorkReport,
    /// The last Harness-native anchor seen on an unscoped event of this session.
    pub last_anchor: Option<Anchor>,
    /// A pending Claude Rewind cut that has not yet persisted a Turn to disk.
    pub pending_rewind: Option<Anchor>,
    /// For a native Claude Fork, the seq of the last copied item whose anchor may still need
    /// translation once Claude writes the forked transcript on its first Turn.
    pub fork_anchor_limit: Option<u64>,
    /// Whether Stead's injected MCP server is available to this Harness session.
    pub stead_mcp: SteadMcpState,
    /// Fingerprint of the instructions text snapshotted for this Harness session (`None` when
    /// unknown, such as a migrated session or one started outside Stead).
    pub instructions_fingerprint: Option<String>,
    /// Thread log seq at which a compaction last changed or established
    /// `instructions_fingerprint`, used to invalidate it when a Claude Rewind or Fork cuts at or
    /// before that compaction.
    pub instructions_compacted_at_seq: Option<u64>,
    /// Prompt-borne `<stead_instructions>` delivery state for ACP sessions without native
    /// `Capability::SystemPrompt`.
    pub prompt_instructions: Option<PromptInstructions>,
    /// The process that runs it, unless that has ended.
    pub process: Option<SessionProcess>,
}

/// Persisted prompt-borne `<stead_instructions>` delivery state for an ACP Harness session
/// without native `Capability::SystemPrompt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptInstructions {
    /// Fingerprint of the instructions text that was delivered.
    pub fingerprint: String,
    /// Thread log item id of the user message that carried the block, if matched to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    /// Harness-native anchor of that user message (such as an ACP v2 `messageId`), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
}

/// Whether Stead's injected MCP server is available to a Harness session, readable by Steady and
/// workflow steps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SteadMcpState {
    /// No process has launched with Stead MCP tracking yet (or the session predates it).
    #[default]
    Unknown,
    /// Stead MCP injection is turned off for this session (for example `mcp.stead = false`).
    Disabled,
    /// Stead injected its MCP server at launch and is waiting for the Harness to list tools.
    Pending,
    /// The Harness listed or called Stead's MCP tools.
    Available,
    /// The Harness explicitly rejected Stead's MCP server (such as Claude `system/init` failure,
    /// pi registration/startup failure, or ACP missing/rejected stdio MCP support).
    Rejected {
        /// Why the Harness rejected Stead's MCP server.
        reason: String,
    },
    /// The Harness accepted startup without rejecting Stead's MCP server, then finished its first
    /// Turn without ever requesting Stead's tool list.
    NeverListed,
}

impl SteadMcpState {
    /// Human-readable reason used when a Harness finishes its first Turn without listing tools.
    pub const NEVER_LISTED_REASON: &str =
        "The Harness finished its first Turn without requesting Stead's tool list.";

    /// Whether the Harness has confirmed access to Stead's MCP tools.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// Why the Harness explicitly rejected Stead's MCP server, if it did.
    pub fn rejected_reason(&self) -> Option<&str> {
        match self {
            Self::Rejected { reason } => Some(reason.as_str()),
            _ => None,
        }
    }

    /// Why Stead's MCP tools are unavailable, whether explicitly rejected or never listed.
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Rejected { reason } => Some(reason.as_str()),
            Self::NeverListed => Some(Self::NEVER_LISTED_REASON),
            _ => None,
        }
    }
}

/// How a Thread's Harness session started, other than its first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionStart {
    /// As a Fresh session, with nothing of what came before.
    Fresh,
    /// With a Handoff.
    Handoff {
        /// Why the session before couldn't go on.
        reason: HandoffReason,
    },
    /// The Harness moved to it by itself, such as for a command of its own.
    Harness,
    /// As a native Fork of another Thread's Harness session.
    Fork {
        /// The parent Thread's Harness session id to fork from.
        parent_session_id: NativeSessionId,
        /// The last anchor in the parent session to keep, or `None` for the whole session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Anchor>,
    },
}

impl SessionStart {
    /// Whether this pending session transition is a profile-switch Handoff that can still be
    /// cancelled with [`stay`] before the running process ends.
    pub fn is_reversible_profile_switch(&self) -> bool {
        matches!(
            self,
            Self::Handoff {
                reason: HandoffReason::ProfileSwitch
            }
        )
    }
}

/// The process that runs a Harness session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionProcess {
    /// The holder that owns it.
    pub holder_id: HolderId,
    /// The adapter's state at the holder's cursor.
    pub adapter_state: StateBlob,
    /// What it runs with. A process from before this was kept has none.
    pub runs_with: Option<RunsWith>,
    /// Whether another program wrote to the session, making this process stale.
    pub stale: bool,
    /// Whether the owner asked to apply pending profile settings now, without waiting for
    /// Background work.
    pub replace_now: bool,
}

/// Adds a Thread's first Harness session.
pub fn create_first(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    insert(tx, thread_id, None, &MappingState::new(0))
}

/// Adds a Forked Thread's first Harness session with its initial `start`, optional
/// `continuation_key`, and optional inherited `model_options` report.
pub fn create_first_fork(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    continuation_key: Option<&ContinuationKey>,
    model_options: Option<&Report>,
) -> rusqlite::Result<()> {
    let state = MappingState::new(0);
    tx.prepare_cached(
        "INSERT INTO harness_sessions
         (thread_id, session_index, start, continuation_key, model_options, mapping_state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        thread_id.as_str(),
        state.session_index(),
        json::encode(&start)?,
        json::encode_optional(continuation_key)?,
        json::encode_optional(model_options)?,
        json::encode(&state)?,
    ])?;
    Ok(())
}

/// A Harness session that Migration read from the Harness's files.
pub struct ReadSession {
    /// How it started, unless it is the Thread's first.
    pub start: Option<SessionStart>,
    /// The Harness's own id for it.
    pub native_id: NativeSessionId,
    /// The Harness, and the home it was found in.
    pub continuation_key: ContinuationKey,
    /// The last of its records that is in the Thread log.
    pub last_anchor: Option<Anchor>,
    /// The mapper's state after that, which has the session's place among the Thread's.
    pub mapping: MappingState,
}

/// Adds a Harness session that Migration read, which becomes the Thread's current one.
pub fn add_read(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    session: &ReadSession,
) -> rusqlite::Result<()> {
    insert(tx, thread_id, session.start.clone(), &session.mapping)?;
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET native_id = ?2, continuation_key = ?3, last_anchor = ?4, resumable = 1"
    ))?
    .execute(params![
        thread_id.as_str(),
        session.native_id.as_str(),
        json::encode(&session.continuation_key)?,
        json::encode_optional(session.last_anchor.as_ref())?,
    ])?;
    Ok(())
}

/// Adds a Thread's next Harness session, which becomes its current one, and takes over the
/// messages that wait for a process. The process of the last one must have ended.
pub fn begin(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let state = mapping(tx, thread_id)?.into_next_session();
    insert(tx, thread_id, Some(start), &state)?;
    // They are the last that is known, as long as the Thread runs on what they are for.
    tx.prepare_cached(
        "UPDATE harness_sessions SET model_options =
             (SELECT model_options FROM harness_sessions
              WHERE thread_id = ?1 AND session_index = ?2 - 1)
         WHERE thread_id = ?1 AND session_index = ?2",
    )?
    .execute(params![thread_id.as_str(), state.session_index()])?;
    // A Rewind command carries an anchor from the previous Harness session and must never cross
    // into a new one.
    outbox::remove_rewinds(tx, thread_id)?;
    take_waiting_messages(tx, thread_id, &state, now)
}

/// Has the messages that still wait belong to the session that `state` is for, wherever they were
/// to go when they were sent.
fn take_waiting_messages(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &MappingState,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for item_id in state.waiting_items() {
        thread_log::move_to_session(tx, thread_id, item_id, state.session_index(), now)?;
    }
    Ok(())
}

/// Has a Thread go on in its current Harness session after all, instead of the next one it was
/// about to leave for.
pub fn stay(tx: &mut WriteTx<'_>, thread_id: &ThreadId, now: Timestamp) -> rusqlite::Result<()> {
    threads::set_next_session(tx, thread_id, None)?;
    let state = mapping(tx, thread_id)?;
    take_waiting_messages(tx, thread_id, &state, now)
}

fn insert(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: Option<SessionStart>,
    state: &MappingState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO harness_sessions (thread_id, session_index, start, mapping_state)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        thread_id.as_str(),
        state.session_index(),
        json::encode_optional(start.as_ref())?,
        json::encode(state)?
    ])?;
    Ok(())
}

impl HarnessSession {
    /// Whether a process runs it that has `capability`, as far as the Harness said.
    pub fn supports(&self, capability: Capability) -> bool {
        self.process.is_some()
            && self
                .capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.supports(capability))
    }
}

/// Follows a Thread's Harness to the session `native_id`, which it moved to by itself. That
/// becomes the Thread's current one, and the process now runs it. There is something to resume in
/// it already when that was `in_turn`.
///
/// The caller [saves](set_mapping) the mapper's state for it.
pub fn follow(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    native_id: &NativeSessionId,
    in_turn: bool,
) -> rusqlite::Result<()> {
    follow_as(tx, thread_id, SessionStart::Harness, native_id, in_turn)
}

/// Follows a Thread's Harness to the session `native_id` on the same live process, recording how
/// the new session started (`SessionStart::Harness` or `SessionStart::Fresh`).
pub fn follow_as(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    start: SessionStart,
    native_id: &NativeSessionId,
    in_turn: bool,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "INSERT INTO harness_sessions
         (thread_id, session_index, start, native_id, resumable, harness_version, capabilities,
          commands, background_work, mapping_state, holder_id, adapter_state, continuation_key,
          runs_with, process_replace_now, model_options, stead_mcp,
          instructions_fingerprint, process_instructions_fingerprint)
         SELECT thread_id, session_index + 1, ?2, ?3, ?4, harness_version, capabilities,
             commands, background_work, mapping_state, holder_id, adapter_state, continuation_key,
             runs_with, process_replace_now, model_options, stead_mcp,
             process_instructions_fingerprint, process_instructions_fingerprint
         FROM harness_sessions"
    ))?
    .execute(params![
        thread_id.as_str(),
        json::encode(&start)?,
        native_id.as_str(),
        in_turn
    ])?;
    tx.prepare_cached(
        "UPDATE harness_sessions
         SET holder_id = NULL, adapter_state = NULL, runs_with = NULL, process_stale = 0,
             process_replace_now = 0, process_instructions_fingerprint = NULL
         WHERE thread_id = ?1 AND session_index <
         (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)",
    )?
    .execute([thread_id.as_str()])?;
    outbox::remove_rewinds(tx, thread_id)?;
    Ok(())
}

/// A Thread's Harness session at `session_index`, or `None` when there is no such session.
pub fn get(
    connection: &Connection,
    thread_id: &ThreadId,
    session_index: u32,
) -> rusqlite::Result<Option<HarnessSession>> {
    connection
        .prepare_cached(
            "SELECT session_index, start, native_id, resumable, continuation_key, capabilities,
                 commands, background_work, last_anchor, pending_rewind, holder_id, adapter_state,
                 runs_with, process_stale, model_options, fork_anchor_limit, suggested_reply,
                 process_replace_now, stead_mcp, instructions_fingerprint, prompt_instructions,
                 instructions_compacted_at_seq
             FROM harness_sessions
             WHERE thread_id = ?1 AND session_index = ?2",
        )?
        .query_row(params![thread_id.as_str(), session_index], decode_session)
        .optional()
}

/// A Thread's current Harness session, or `None` when there is no such Thread or session.
pub fn current_optional(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<HarnessSession>> {
    connection
        .prepare_cached(current!(
            "SELECT session_index, start, native_id, resumable, continuation_key, capabilities,
                 commands, background_work, last_anchor, pending_rewind, holder_id, adapter_state,
                 runs_with, process_stale, model_options, fork_anchor_limit, suggested_reply,
                 process_replace_now, stead_mcp, instructions_fingerprint, prompt_instructions,
                 instructions_compacted_at_seq
             FROM harness_sessions"
        ))?
        .query_row([thread_id.as_str()], decode_session)
        .optional()
}

fn decode_session(row: &Row<'_>) -> rusqlite::Result<HarnessSession> {
    let holder_id = row
        .get::<_, Option<String>>(10)?
        .map(|text| decode_id(text, 10))
        .transpose()?;
    let process = match holder_id {
        Some(holder_id) => Some(SessionProcess {
            holder_id,
            adapter_state: json::get(row, 11)?,
            runs_with: json::get_optional(row, 12)?,
            stale: row.get(13)?,
            replace_now: row.get(17)?,
        }),
        None => None,
    };
    Ok(HarnessSession {
        index: row.get(0)?,
        start: json::get_optional(row, 1)?,
        native_id: row.get::<_, Option<String>>(2)?.map(NativeSessionId::new),
        resumable: row.get(3)?,
        continuation_key: json::get_optional(row, 4)?,
        capabilities: json::get_optional(row, 5)?,
        commands: json::get_optional::<Vec<HarnessCommand>>(row, 6)?.unwrap_or_default(),
        suggested_reply: row.get(16)?,
        model_options: json::get_optional(row, 14)?,
        background_work: json::get_optional::<BackgroundWorkReport>(row, 7)?.unwrap_or_default(),
        last_anchor: json::get_optional(row, 8)?,
        pending_rewind: json::get_optional(row, 9)?,
        fork_anchor_limit: row.get::<_, Option<i64>>(15)?.map(thread_log::from_sql),
        stead_mcp: json::get_optional::<SteadMcpState>(row, 18)?.unwrap_or_default(),
        instructions_fingerprint: row.get(19)?,
        instructions_compacted_at_seq: row.get::<_, Option<i64>>(21)?.map(thread_log::from_sql),
        prompt_instructions: json::get_optional(row, 20)?,
        process,
    })
}

/// The indices of a Thread's Harness sessions that started without a Handoff, oldest first.
pub fn without_handoff(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<u32>> {
    connection
        .prepare_cached(
            "SELECT session_index FROM harness_sessions
             WHERE thread_id = ?1 AND ifnull(start ->> '$.type', '') <> 'handoff'
             ORDER BY session_index",
        )?
        .query_map([thread_id.as_str()], |row| row.get(0))?
        .collect()
}

/// A Thread's current Harness session. It fails when there is no such Thread.
pub fn current(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<HarnessSession> {
    current_optional(connection, thread_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
}

/// The mapper's state for a Thread's current Harness session.
pub fn mapping(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<MappingState> {
    connection
        .prepare_cached(current!("SELECT mapping_state FROM harness_sessions"))?
        .query_row([thread_id.as_str()], |row| json::get(row, 0))
}

/// The mapper's state for a Thread's Harness session at `session_index`.
pub fn mapping_of(
    connection: &Connection,
    thread_id: &ThreadId,
    session_index: u32,
) -> rusqlite::Result<MappingState> {
    connection
        .prepare_cached(
            "SELECT mapping_state FROM harness_sessions
             WHERE thread_id = ?1 AND session_index = ?2",
        )?
        .query_row(params![thread_id.as_str(), session_index], |row| {
            json::get(row, 0)
        })
}

/// Records how far Migration has read a Harness session, which need not be the Thread's current
/// one: the one that `mapping` is for.
pub fn set_read_to(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    last_anchor: &Anchor,
    mapping: &MappingState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE harness_sessions SET last_anchor = ?3, mapping_state = ?4
         WHERE thread_id = ?1 AND session_index = ?2",
    )?
    .execute(params![
        thread_id.as_str(),
        mapping.session_index(),
        json::encode(last_anchor)?,
        json::encode(mapping)?,
    ])?;
    Ok(())
}

/// Replaces the mapper's state for a Thread's current Harness session.
pub fn set_mapping(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &MappingState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET mapping_state = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(state)?])?;
    Ok(())
}

/// Changes the mapper's state for a Thread's current Harness session.
pub fn update_mapping(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    change: impl FnOnce(&mut MappingState),
) -> rusqlite::Result<()> {
    let mut state = mapping(tx, thread_id)?;
    change(&mut state);
    set_mapping(tx, thread_id, &state)
}

/// Records the process about to run a Thread's current Harness session, with the Continuation
/// key it is launched with. `native_id` is the id the session has from now on, unless the
/// Harness is to choose it.
pub fn start_process(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    native_id: Option<&NativeSessionId>,
    continuation_key: &ContinuationKey,
    process: &SessionProcess,
) -> rusqlite::Result<()> {
    // What it supports, its commands and its Background work are known again once the Harness says so.
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET native_id = ?2, continuation_key = ?3, capabilities = NULL, commands = NULL,
             background_work = NULL, holder_id = ?4, adapter_state = ?5, runs_with = ?6,
             process_stale = 0, process_replace_now = 0, process_instructions_fingerprint = NULL"
    ))?
    .execute(params![
        thread_id.as_str(),
        native_id.map(NativeSessionId::as_str),
        json::encode(continuation_key)?,
        process.holder_id.as_str(),
        json::encode(&process.adapter_state)?,
        json::encode_optional(process.runs_with.as_ref())?
    ])?;
    Ok(())
}

/// Records what the process of a Thread's current Harness session runs with, once it has been
/// told of a change.
pub fn set_runs_with(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    runs_with: &RunsWith,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET runs_with = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(runs_with)?])?;
    Ok(())
}

/// Gives the profile `from` its new slug `to` in what every process runs with, so that the new
/// name replaces none, and in what the model options are for.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE harness_sessions SET runs_with = json_set(runs_with, '$.profile', ?2)
         WHERE runs_with ->> '$.profile' = ?1",
    )?
    .execute([from, to])?;
    tx.prepare_cached(
        "UPDATE harness_sessions SET model_options = json_set(model_options, '$.profile', ?2)
         WHERE model_options ->> '$.profile' = ?1",
    )?
    .execute([from, to])?;
    Ok(())
}

/// Replaces the adapter's state for the process of a Thread's current Harness session.
pub fn set_adapter_state(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &StateBlob,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET adapter_state = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(state)?])?;
    Ok(())
}

/// Records that the process of a Thread's current Harness session has ended.
pub fn end_process(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET holder_id = NULL, adapter_state = NULL, runs_with = NULL, process_stale = 0,
             process_replace_now = 0, commands = NULL, process_instructions_fingerprint = NULL"
    ))?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// Records the slash commands and skills advertised by the running Harness.
pub fn set_commands(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    commands: &[HarnessCommand],
) -> rusqlite::Result<()> {
    let encoded = (!commands.is_empty())
        .then(|| json::encode(&commands))
        .transpose()?;
    tx.prepare_cached(current!("UPDATE harness_sessions SET commands = ?2"))?
        .execute(params![thread_id.as_str(), encoded])?;
    Ok(())
}

/// Sets or clears the latest Suggested reply for a Thread's current Harness session, returning
/// whether the stored value changed.
pub fn set_suggested_reply(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    suggested_reply: Option<&str>,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached(
            "UPDATE harness_sessions SET suggested_reply = ?2
             WHERE thread_id = ?1 AND session_index =
             (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)
             AND suggested_reply IS NOT ?2",
        )?
        .execute(params![thread_id.as_str(), suggested_reply])?;
    Ok(updated > 0)
}

/// Records the model options that the running Harness says it offers.
pub fn set_model_options(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    report: &Report,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET model_options = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(report)?])?;
    Ok(())
}

/// Records what is known about the running Harness's Background work.
pub fn set_background_work(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    report: &BackgroundWorkReport,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET background_work = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(report)?])?;
    let has_entries = matches!(
        report,
        BackgroundWorkReport::Reported { entries } if !entries.is_empty()
    );
    if !has_entries {
        tx.recheck_archive();
    }
    Ok(())
}

/// Records the last Harness-native anchor seen on an unscoped event of a Thread's current Harness
/// session.
pub fn set_last_anchor(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    anchor: &Anchor,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET last_anchor = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(anchor)?])?;
    Ok(())
}

/// Advances the last Harness-native anchor seen on an unscoped event of a Thread's current Harness
/// session, refusing to regress an existing numeric [`AnchorKind::AgyStepIndex`] anchor backwards.
pub fn advance_last_anchor(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    anchor: &Anchor,
) -> rusqlite::Result<()> {
    if anchor.kind == AnchorKind::AgyStepIndex
        && let Ok(new_step) = anchor.value.parse::<u64>()
    {
        let existing: Option<Anchor> = tx
            .prepare_cached(current!("SELECT last_anchor FROM harness_sessions"))?
            .query_row([thread_id.as_str()], |row| json::get_optional(row, 0))
            .optional()?
            .flatten();
        if let Some(current) = existing
            && current.kind == AnchorKind::AgyStepIndex
            && let Ok(current_step) = current.value.parse::<u64>()
            && (new_step < current_step || current == *anchor)
        {
            return Ok(());
        }
    }
    set_last_anchor(tx, thread_id, anchor)
}

/// Records or clears the pending Claude Rewind cut on a Thread's current Harness session.
pub fn set_pending_rewind(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    anchor: Option<&Anchor>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET pending_rewind = ?2"))?
        .execute(params![thread_id.as_str(), json::encode_optional(anchor)?])?;
    Ok(())
}

/// Records or clears the seq limit of copied items awaiting Claude Fork anchor translation on a
/// Thread's current Harness session.
pub fn set_fork_anchor_limit(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    limit: Option<u64>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET fork_anchor_limit = ?2"
    ))?
    .execute(params![thread_id.as_str(), limit.map(thread_log::to_sql)])?;
    Ok(())
}

/// Marks the running process of a Thread's current Harness session as stale so its runner
/// replaces it at once, and wakes the runner. Does nothing when no process is running.
pub fn mark_process_stale(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    let updated = tx
        .prepare_cached(
            "UPDATE harness_sessions SET process_stale = 1
             WHERE thread_id = ?1 AND holder_id IS NOT NULL AND session_index =
             (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)",
        )?
        .execute([thread_id.as_str()])?;
    if updated > 0 {
        tx.wake_harness(thread_id);
    }
    Ok(())
}

/// Marks the running process of a Thread's current Harness session for immediate replacement
/// without waiting for Background work, and wakes its runner.
pub fn mark_process_replace_now(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    let updated = tx
        .prepare_cached(
            "UPDATE harness_sessions SET process_replace_now = 1
             WHERE thread_id = ?1 AND holder_id IS NOT NULL AND session_index =
             (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)",
        )?
        .execute([thread_id.as_str()])?;
    if updated > 0 {
        tx.wake_harness(thread_id);
    }
    Ok(())
}

/// Clears `process_replace_now` on a Thread's current Harness session if it is set.
pub fn clear_process_replace_now(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE harness_sessions SET process_replace_now = 0
         WHERE thread_id = ?1 AND process_replace_now = 1 AND session_index =
         (SELECT max(session_index) FROM harness_sessions WHERE thread_id = ?1)",
    )?
    .execute([thread_id.as_str()])?;
    Ok(())
}

/// Thread ids whose current running Harness session has `process_replace_now = 1`.
pub fn threads_marked_replace_now(connection: &Connection) -> rusqlite::Result<Vec<ThreadId>> {
    connection
        .prepare_cached(
            "SELECT hs.thread_id
             FROM harness_sessions hs
             WHERE hs.holder_id IS NOT NULL
               AND hs.process_replace_now = 1
               AND hs.session_index = (
                   SELECT max(session_index)
                   FROM harness_sessions
                   WHERE thread_id = hs.thread_id
               )",
        )?
        .query_map([], |row| Ok(ThreadId::new(row.get::<_, String>(0)?)))?
        .collect()
}

/// Records what a Thread's current Harness session reported about itself.
pub fn report(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    update: &SessionUpdate,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET native_id = ?2, harness_version = ?3, capabilities = ?4"
    ))?
    .execute(params![
        thread_id.as_str(),
        update.native_session_id.as_str(),
        update.harness_version,
        json::encode(&update.capabilities)?
    ])?;
    Ok(())
}

/// Records that a Thread's current Harness session has something to resume.
pub fn set_resumable(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET resumable = 1"))?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Records whether Stead's injected MCP server is available to a Thread's current Harness session.
pub fn set_stead_mcp(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    state: &SteadMcpState,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!("UPDATE harness_sessions SET stead_mcp = ?2"))?
        .execute(params![thread_id.as_str(), json::encode(state)?])?;
    Ok(())
}

/// Reads whether Stead's injected MCP server is available to a Thread's current Harness session.
pub fn stead_mcp(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<SteadMcpState> {
    let state = connection
        .prepare_cached(current!("SELECT stead_mcp FROM harness_sessions"))?
        .query_row([thread_id.as_str()], |row| {
            json::get_optional::<SteadMcpState>(row, 0)
        })
        .optional()?
        .flatten();
    Ok(state.unwrap_or_default())
}

/// Records or clears the snapshotted instructions fingerprint of a Thread's current Harness
/// session. Clearing it to `None` also clears `instructions_compacted_at_seq`.
pub fn set_instructions_fingerprint(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    fingerprint: Option<&str>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET instructions_fingerprint = ?2,
             instructions_compacted_at_seq = CASE
                 WHEN ?2 IS NULL THEN NULL
                 ELSE instructions_compacted_at_seq
             END"
    ))?
    .execute(params![thread_id.as_str(), fingerprint])?;
    Ok(())
}

/// Records or clears the Thread log seq at which a compaction last changed or established
/// `instructions_fingerprint` on a Thread's current Harness session.
pub fn set_instructions_compacted_at_seq(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    seq: Option<u64>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET instructions_compacted_at_seq = ?2"
    ))?
    .execute(params![thread_id.as_str(), seq.map(thread_log::to_sql)])?;
    Ok(())
}

/// Records the effective instructions fingerprint of the process currently running a Thread's
/// Harness session.
pub fn set_process_instructions_fingerprint(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    fingerprint: &str,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET process_instructions_fingerprint = ?2"
    ))?
    .execute(params![thread_id.as_str(), fingerprint])?;
    Ok(())
}

/// Records or clears the prompt-borne `<stead_instructions>` delivery state on a Thread's current
/// Harness session.
pub fn set_prompt_instructions(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    delivered: Option<&PromptInstructions>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions SET prompt_instructions = ?2"
    ))?
    .execute(params![
        thread_id.as_str(),
        json::encode_optional(delivered)?
    ])?;
    Ok(())
}

/// Updates a Thread's current Harness session after a compaction: promotes the running process's
/// instructions fingerprint (when known) onto the session, records `compacted_at_seq` when that
/// changes or establishes the session fingerprint so an earlier Rewind or Fork can invalidate it,
/// and clears prompt-borne delivery state.
pub fn on_compacted(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    compacted_at_seq: u64,
) -> rusqlite::Result<()> {
    tx.prepare_cached(current!(
        "UPDATE harness_sessions
         SET instructions_compacted_at_seq = CASE
                 WHEN process_instructions_fingerprint IS NOT NULL
                      AND (instructions_fingerprint IS NULL
                           OR instructions_fingerprint <> process_instructions_fingerprint)
                 THEN ?2
                 ELSE instructions_compacted_at_seq
             END,
             instructions_fingerprint = coalesce(process_instructions_fingerprint, instructions_fingerprint),
             prompt_instructions = NULL"
    ))?
    .execute(params![
        thread_id.as_str(),
        thread_log::to_sql(compacted_at_seq)
    ])?;
    Ok(())
}
