//! Publishing `thread` records into the Environment index.
//!
//! Each Thread has one record under [`THREAD_RECORD_KIND`] keyed by its [`ThreadId`]. Its shape
//! matches `stead`'s `ThreadRecord` and also carries the Thread's live capabilities, Background
//! work report (beside its state, never replacing `idle`), options, slash commands, Suggested
//! reply and usage limit reset time.

use serde::Serialize;
use stead_protocol::environment_index::{IndexRecord, MAX_RECORD_LEN};
use stead_protocol::project::ProjectId;
use stead_protocol::thread::{
    AccessLevel, BackgroundWorkReport, HarnessCommand, ModelOption, THREAD_RECORD_KIND,
    ThreadParent, ThreadState, UsageLimitResume,
};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{Timestamp, Ulid};

use crate::database::{WriteTx, environment_index, harness_sessions, thread_log, threads};
use crate::model_options::{Chosen, ModelOptions};
use crate::profile::Profiles;

/// One `thread` record published to the Environment index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThreadIndexRecord {
    /// The directory its Harness runs in.
    pub cwd: String,
    /// Its title, if one was set by the user or reported by the Harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The slug of its Harness profile.
    pub profile: String,
    /// The name of its Harness, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// What the Thread is doing.
    pub state: ThreadState,
    /// The Thread's live Background work, beside its state.
    pub background_work: BackgroundWorkReport,
    /// The Project this Thread belongs to, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// The Thread it was forked from or delegated by, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<ThreadId>,
    /// Whether the Thread is pinned to the top of its list.
    pub pinned: bool,
    /// Whether the Thread is archived.
    pub archived: bool,
    /// Whether no message or Turn has happened in it yet.
    pub empty: bool,
    /// Unsent composer text synced across Devices, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
    /// The Thread log seq up to which the user has read, shared across Devices.
    pub read_seq: u64,
    /// The seq of the last entry currently in the Thread's log (0 when empty).
    pub head_seq: u64,
    /// Live capabilities of the running Harness session (empty when no process runs), using the
    /// serde names of `stead_harness::Capability`.
    pub capabilities: Vec<String>,
    /// The model the Thread is configured with, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The effort level the Thread is configured with, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The model options the Thread chose, by their ids.
    #[serde(skip_serializing_if = "Chosen::is_empty")]
    pub model_options: Chosen,
    /// The model options on offer. One without a value hasn't been checked for the Thread's model:
    /// no session has said yet whether that has it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub offered_model_options: Vec<ModelOption>,
    /// The access level the Thread is configured with.
    pub access_level: AccessLevel,
    /// Whether plan mode is enabled.
    pub plan_mode: bool,
    /// Slash commands and skills advertised by the running Harness.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<HarnessCommand>,
    /// The latest Suggested reply offered by the Harness, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_reply: Option<String>,
    /// When a usage limit resets, while `state == WaitingForReset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
    /// Scheduled resume or refusal state, while `state == WaitingForReset`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_limit_resume: Option<UsageLimitResume>,
    /// When the owner last acted in the Thread, or a Turn that they started ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
}

/// Publishes the current Environment index record for `thread_id`, if the Thread exists.
/// Identical records are deduplicated by [`environment_index::upsert`].
pub fn publish(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(meta) = threads::metadata(tx, thread_id)? else {
        return Ok(());
    };
    let session = harness_sessions::current_optional(tx, thread_id)?;
    let empty = !thread_log::has_conversation(tx, thread_id)?;
    let head_seq = thread_log::last_seq(tx, thread_id)?.unwrap_or(0);
    let thread = meta.thread;
    let profile = profiles.find(&thread.profile).ok();
    let report = session.as_ref().and_then(|s| s.model_options.as_ref());
    let offered_model_options = profile
        .as_ref()
        .map(|profile| ModelOptions::of(profile.harness, report).offered(&thread))
        .unwrap_or_default();
    let harness = profile
        .map(|profile| profile.harness.id.to_owned())
        .or_else(|| {
            session
                .as_ref()
                .and_then(|s| s.continuation_key.as_ref())
                .map(|key| key.harness.clone())
        });
    let capabilities = session
        .as_ref()
        .filter(|s| s.process.is_some())
        .and_then(|s| s.capabilities.as_ref())
        .and_then(|caps| serde_json::to_value(caps).ok())
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .unwrap_or_default();
    let background_work = session
        .as_ref()
        .map(|s| s.background_work.clone())
        .unwrap_or_default();
    let commands = session
        .as_ref()
        .filter(|s| s.process.is_some())
        .map(|s| s.commands.clone())
        .unwrap_or_default();
    let suggested_reply = session.as_ref().and_then(|s| s.suggested_reply.clone());
    let parent_id = thread.parent.as_deref().and_then(|parent| match parent {
        ThreadParent::Fork { thread_id, .. } | ThreadParent::Delegated { thread_id } => {
            Some(thread_id.clone())
        }
        ThreadParent::Step { .. } => None,
    });
    let updated_at = meta
        .owner_activity_at
        .or_else(|| created_at_from_id(thread.id.as_str()));
    let resets_at = (thread.state == ThreadState::WaitingForReset)
        .then_some(meta.resets_at)
        .flatten();
    let usage_limit_resume = (thread.state == ThreadState::WaitingForReset)
        .then_some(meta.usage_limit_resume)
        .flatten();

    let mut payload = ThreadIndexRecord {
        cwd: thread.cwd,
        title: thread.title,
        profile: thread.profile,
        harness,
        state: thread.state,
        background_work,
        project_id: thread.project_id,
        parent_id,
        pinned: meta.pinned,
        archived: meta.archived_at.is_some(),
        empty,
        draft: meta.draft,
        read_seq: meta.read_seq,
        head_seq,
        capabilities,
        model: thread.model,
        effort: thread.effort,
        model_options: thread.model_options,
        offered_model_options,
        access_level: thread.access_level,
        plan_mode: thread.plan_mode,
        commands,
        suggested_reply,
        resets_at,
        usage_limit_resume,
        updated_at,
    };

    let record = bounded_record(thread_id, &mut payload);
    if environment_index::upsert(tx, &record, now)?.is_err() {
        tracing::error!(
            %thread_id,
            "the Thread record is still too large for the Environment index after trimming"
        );
    }
    Ok(())
}

/// Publishes every Thread's Environment index record (used on startup to backfill existing
/// databases migrated from before `thread` index records existed).
pub fn publish_all(
    tx: &mut WriteTx<'_>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    for thread_id in threads::all_ids(tx)? {
        publish(tx, &thread_id, profiles, now)?;
    }
    Ok(())
}

/// Builds an [`IndexRecord`] that fits within [`MAX_RECORD_LEN`], shedding optional details of
/// commands and model options, the Suggested reply, and long background-work descriptions before
/// failing.
fn bounded_record(thread_id: &ThreadId, payload: &mut ThreadIndexRecord) -> IndexRecord {
    let make = |payload: &ThreadIndexRecord| IndexRecord {
        kind: THREAD_RECORD_KIND.to_owned(),
        key: thread_id.as_str().to_owned(),
        value: serde_json::to_value(payload).expect("a ThreadIndexRecord serializes to JSON"),
    };
    let fits = |record: &IndexRecord| {
        serde_json::to_string(record).is_ok_and(|encoded| encoded.len() <= MAX_RECORD_LEN)
    };

    let record = make(payload);
    if fits(&record) {
        return record;
    }
    // 1. Strip command descriptions and argument hints first.
    for cmd in &mut payload.commands {
        cmd.description = None;
        cmd.argument_hint = None;
    }
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    // 2. Drop commands if the list itself is huge.
    payload.commands.clear();
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    // 3. The same for the model options on offer.
    for option in &mut payload.offered_model_options {
        option.description.clear();
    }
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    payload.offered_model_options.clear();
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    // 4. Drop the optional Suggested reply before trimming Background work.
    payload.suggested_reply = None;
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    // 5. Trim background-work descriptions, then entries, if still over the limit.
    if let BackgroundWorkReport::Reported { entries } = &mut payload.background_work {
        for entry in entries.iter_mut() {
            if entry.description.len() > 256 {
                let end = entry.description.floor_char_boundary(256);
                entry.description.truncate(end);
            }
        }
    }
    let record = make(payload);
    if fits(&record) {
        return record;
    }
    loop {
        let can_shrink = match &mut payload.background_work {
            BackgroundWorkReport::Reported { entries } if entries.len() > 1 => {
                entries.truncate(entries.len() / 2);
                true
            }
            _ => false,
        };
        if !can_shrink {
            break;
        }
        let record = make(payload);
        if fits(&record) {
            return record;
        }
    }
    make(payload)
}

/// When the Thread with this id was created, which the ids that Steady makes say.
pub(crate) fn created_at_from_id(id: &str) -> Option<Timestamp> {
    let ulid: Ulid = id.parse().ok()?;
    let millis = i64::try_from(ulid.to_u128() >> 80).ok()?;
    Timestamp::from_unix_millis(millis)
}
