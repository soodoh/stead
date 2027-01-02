//! Launching a Thread's Harness in a holder.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value};
use stead_harness::agy::AgyReader;
use stead_harness::catalogue::{Harness, Protocol};
use stead_harness::launch::{
    HeadlessLaunchRequest, HeadlessSession, HomeFile, SignInLaunchRequest, StateFile,
};
use stead_harness::reader::{FlagReason, ReaderError};
use stead_harness::{
    Anchor, AnchorKind, Capability, Command, CommandBody, CommandId, LaunchError, LaunchSpec,
    ModelOptionValue, NativeSessionId,
};
use stead_holder::client::{HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::request::{ErrorCode, RequestError};
use stead_protocol::thread::ThreadParent;
use stead_protocol::thread_log::{HandoffReason, ThreadId};

use super::adapter::{self, HarnessAdapter};
use super::replacement::RunsWith;
use super::runner::{Error, Process};
use super::{Context, ingest};
use crate::database::harness_sessions::{
    self, HarnessSession, PromptInstructions, SessionProcess, SessionStart, SteadMcpState,
};
use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
use crate::database::{WriteTx, outbox, thread_log, threads, untested_notices};
use crate::model_options::ModelOptions;
use crate::profile::{ContinuationKey, Profiles, Variables, agy_data_dir};
use crate::project_trust::{LaunchTrust, LaunchTrustSnapshot};
use crate::settings::atomic;
use crate::{handoff, model_options, random};

/// How many times `launch` immediately re-prepares when concurrent catch-up or a Handoff changes
/// the current session between `prepare` and claiming the process slot.
const MAX_PREPARE_RETRIES: usize = 4;

/// Whether the launch transaction claimed the process slot for the prepared session.
#[derive(Debug, PartialEq, Eq)]
enum Claim {
    Claimed,
    Aborted,
    Retry,
}

/// Prepared process-slot state committed atomically by [`claim_slot`].
struct PendingClaim {
    holder: Holder,
    expected_session: ExpectedSession,
    expected_project_trust: Option<LaunchTrustSnapshot>,
    native_id: Option<NativeSessionId>,
    continuation_key: ContinuationKey,
    session_process: SessionProcess,
    launched_with: BTreeMap<String, ModelOptionValue>,
    awaits_options: bool,
    changes: Vec<CommandBody>,
    opening_inputs: Vec<outbox::Input>,
    opening_events: Vec<stead_harness::Event>,
    opening_saves_session: bool,
    stead_mcp: SteadMcpState,
    session_instructions_fingerprint: Option<String>,
    process_instructions_fingerprint: String,
}

/// Whether `thread_id` still exists, is active (not archived), and wants a Harness process.
fn should_launch(
    connection: &rusqlite::Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<bool> {
    Ok(threads::get(connection, thread_id)?.is_some()
        && !threads::is_archived(connection, thread_id)?
        && outbox::wants_process(connection, thread_id)?)
}

/// Claims `thread_id`'s process slot inside a write transaction if the Thread is still active,
/// still wants a process, has no live process, and still matches `claim.expected_session`.
fn claim_slot(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    claim: PendingClaim,
    profiles: &Profiles,
    now: stead_protocol::Timestamp,
) -> rusqlite::Result<Claim> {
    if !should_launch(tx, thread_id)? {
        return Ok(Claim::Aborted);
    }
    let current = harness_sessions::current(tx, thread_id)?;
    if current.process.is_some() {
        return Ok(Claim::Aborted);
    }
    if current.index != claim.expected_session.index
        || current.start != claim.expected_session.start
        || current.resumable != claim.expected_session.resumable
        || current.native_id != claim.expected_session.native_id
        || current.last_anchor != claim.expected_session.last_anchor
        || current.pending_rewind != claim.expected_session.pending_rewind
        || current.instructions_fingerprint != claim.expected_session.instructions_fingerprint
        || current.prompt_instructions != claim.expected_session.prompt_instructions
    {
        return Ok(Claim::Retry);
    }
    if let Some(snapshot) = &claim.expected_project_trust
        && !crate::project_trust::snapshot_matches(tx, thread_id, snapshot, profiles)?
    {
        return Ok(Claim::Retry);
    }
    holders::insert(tx, &claim.holder)?;
    harness_sessions::start_process(
        tx,
        thread_id,
        claim.native_id.as_ref(),
        &claim.continuation_key,
        &claim.session_process,
    )?;
    if let Some(fingerprint) = &claim.session_instructions_fingerprint {
        harness_sessions::set_instructions_fingerprint(tx, thread_id, Some(fingerprint))?;
    }
    harness_sessions::set_process_instructions_fingerprint(
        tx,
        thread_id,
        &claim.process_instructions_fingerprint,
    )?;
    match (&claim.stead_mcp, &current.stead_mcp) {
        (SteadMcpState::Disabled, _)
        | (SteadMcpState::Pending, SteadMcpState::Unknown | SteadMcpState::Disabled) => {
            harness_sessions::set_stead_mcp(tx, thread_id, &claim.stead_mcp)?;
        }
        _ => {}
    }
    harness_sessions::update_mapping(tx, thread_id, |mapping| {
        mapping
            .options_mut()
            .launched(claim.launched_with, claim.awaits_options);
        claim
            .changes
            .iter()
            .for_each(|change| mapping.expect_change(change));
    })?;
    for input in &claim.opening_inputs {
        outbox::record_input(tx, thread_id, input)?;
    }
    ingest::record_events(
        tx,
        thread_id,
        &claim.opening_events,
        claim.opening_saves_session,
        profiles,
        now,
    )?;
    crate::threads::index::publish(tx, thread_id, profiles, now)?;
    Ok(Claim::Claimed)
}

/// Starts a process for a Thread's current Harness session: a new session until the Harness
/// has started a Turn in it, and from then on a resumed one. A session that this process can't
/// resume goes on in another one, with a Handoff.
///
/// It returns `None` when the process can't be started. The messages that were waiting for it
/// have then failed, and the Thread log says why. An `Err` means Steady couldn't tell or record
/// what happened.
pub fn launch(context: &Context, thread_id: &ThreadId) -> Result<Option<Process>, Error> {
    // To the next Steady, a holder that is registered but not started yet would be lost.
    let _launching = context.upgrader.hold_off();
    let database = &context.database;
    let mut attempt = 0;
    let (now, holder_id, paths, spawn, tested_versions, profile_slug, harness, process) = loop {
        if !database.read(|connection| should_launch(connection, thread_id))? {
            return Ok(None);
        }
        let (project_trust, expected_project_trust) =
            match crate::project_trust::ensure_launch_trust(context, thread_id)? {
                LaunchTrust::Ready {
                    project_trust,
                    snapshot,
                } => (project_trust, Some(snapshot)),
                LaunchTrust::Waiting => return Ok(None),
                LaunchTrust::Retry => {
                    attempt += 1;
                    if attempt >= MAX_PREPARE_RETRIES {
                        return Err(io::Error::other(
                            "Thread state changed repeatedly while checking project trust",
                        )
                        .into());
                    }
                    continue;
                }
            };
        let now = (context.clock)();
        let holder_id = HolderId::new(random::ulid(now)?.to_string())?;
        let paths =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id);
        let Prepared {
            built:
                Built {
                    adapter,
                    spawn,
                    opening: bodies,
                    launched_with,
                    stead_mcp,
                    session_instructions_fingerprint,
                    process_instructions_fingerprint,
                },
            native_id,
            continuation_key,
            runs_with,
            awaits_options,
            profile_slug,
            harness,
            expected_session,
        } = match prepare(context, thread_id, &holder_id, &paths.socket, project_trust)? {
            Ok(prepared) => prepared,
            Err(problem) => {
                if !database.read(|connection| should_launch(connection, thread_id))? {
                    return Ok(None);
                }
                return give_up(context, thread_id, None, &*problem);
            }
        };
        let tested_versions = adapter.tested_versions();
        let mut process = Process::new(holder_id.clone(), paths.socket.clone(), adapter, 0);

        // What the adapter opens with is in the outbox before the holder exists, so whichever
        // Steady connects to the holder sends it.
        let changes = bodies.clone();
        let mut opening = Vec::new();
        for body in bodies {
            let id = CommandId::new(random::ulid(now)?.to_string());
            opening.push(Command::new(id, body));
        }
        let opening = process.digest(Vec::new(), opening, now, None)?;
        let holder = Holder {
            id: holder_id.clone(),
            kind: HolderKind::Pipe,
            owner: HolderOwner::Thread(thread_id.clone()),
            paths: paths.clone(),
            pid: None,
            protocol_version: None,
            state: HolderState::Spawning,
            cursor: 0,
        };
        let current_profiles = context.profiles.current();
        let claim = PendingClaim {
            holder,
            expected_session,
            expected_project_trust,
            native_id,
            continuation_key,
            session_process: SessionProcess {
                holder_id: holder_id.clone(),
                adapter_state: opening.adapter_state,
                runs_with: Some(runs_with),
                stale: false,
                replace_now: false,
            },
            launched_with,
            awaits_options,
            changes,
            opening_inputs: opening.inputs,
            opening_events: opening.events,
            opening_saves_session: opening.saves_session,
            stead_mcp,
            session_instructions_fingerprint,
            process_instructions_fingerprint,
        };
        let claimed = database.write({
            let thread_id = thread_id.clone();
            move |tx| claim_slot(tx, &thread_id, claim, &current_profiles, now)
        })?;
        match claimed {
            Claim::Claimed => {
                break (
                    now,
                    holder_id,
                    paths,
                    spawn,
                    tested_versions,
                    profile_slug,
                    harness,
                    process,
                );
            }
            Claim::Aborted => return Ok(None),
            Claim::Retry => {
                attempt += 1;
                if attempt >= MAX_PREPARE_RETRIES {
                    return Err(io::Error::other(
                        "Harness session changed repeatedly while preparing launch",
                    )
                    .into());
                }
            }
        }
    };

    let steady = &context.steady_binary;
    let request = HolderSpawnRequest::new(steady, holder_id.clone(), paths, spawn);
    match spawn_detached(&request) {
        Ok(spawned) => {
            if let Some(warning) = &spawned.warning {
                tracing::warn!(%thread_id, %holder_id, %warning, "holder fell back to setsid");
            }
            tracing::info!(%thread_id, %holder_id, pid = spawned.pid, "started a Harness");
            let thread_id = thread_id.clone();
            let current_profiles = context.profiles.current();
            database.write(move |tx| {
                holders::started(tx, &holder_id, spawned.pid)?;
                if let Some(notice) =
                    untested_notices::take(tx, &profile_slug, harness, &tested_versions)?
                {
                    ingest::record_events(
                        tx,
                        &thread_id,
                        &[notice],
                        false,
                        &current_profiles,
                        now,
                    )?;
                }
                Ok(())
            })?;
            Ok(Some(process))
        }
        Err(error) => give_up(context, thread_id, Some(holder_id), &error),
    }
}

/// Records that a Harness couldn't be started, and why.
fn give_up(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: Option<HolderId>,
    problem: &dyn std::error::Error,
) -> Result<Option<Process>, Error> {
    tracing::error!(%thread_id, %problem, "cannot start a Harness");
    let problem = format!("Stead couldn't start the Harness: {problem}");
    ingest::fail_launch(context, thread_id, holder_id, problem)?;
    Ok(None)
}

/// The session state `prepare` built this launch against, re-verified inside `launch`'s write
/// transaction before claiming the process slot.
struct ExpectedSession {
    index: u32,
    start: Option<SessionStart>,
    resumable: bool,
    native_id: Option<NativeSessionId>,
    last_anchor: Option<Anchor>,
    pending_rewind: Option<Anchor>,
    instructions_fingerprint: Option<String>,
    prompt_instructions: Option<PromptInstructions>,
}

/// What a launch needs.
struct Prepared {
    built: Built,
    /// The session's id, unless the Harness is to choose it.
    native_id: Option<NativeSessionId>,
    continuation_key: ContinuationKey,
    runs_with: RunsWith,
    /// Whether the Harness is sure to report its model options before its first Turn, and any of
    /// them changes the speed.
    awaits_options: bool,
    profile_slug: String,
    harness: &'static Harness,
    expected_session: ExpectedSession,
}

/// The part of [`Prepared`] that can fail for a reason that is the user's to know.
struct Built {
    adapter: HarnessAdapter,
    spawn: SpawnSpec,
    /// The commands to start with.
    opening: Vec<CommandBody>,
    /// The model options that are given at launch.
    launched_with: BTreeMap<String, ModelOptionValue>,
    /// Initial Stead MCP availability tracking state for this process launch.
    stead_mcp: SteadMcpState,
    /// Instructions fingerprint to persist on the session row when starting a new session.
    session_instructions_fingerprint: Option<String>,
    /// Effective instructions fingerprint the running process is launched with.
    process_instructions_fingerprint: String,
}

/// Works out how to launch a Thread's Harness. The inner error is why it can't be, for the user.
fn prepare(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: &HolderId,
    holder_socket: &Path,
    project_trust: Option<bool>,
) -> Result<Result<Prepared, Error>, Error> {
    let profiles = context.profiles.current();
    let (thread, mut session) = context.database.read(|connection| {
        let thread = threads::get(connection, thread_id)?;
        Ok((
            thread.ok_or(rusqlite::Error::QueryReturnedNoRows)?,
            harness_sessions::current(connection, thread_id)?,
        ))
    })?;
    let profile = match profiles.find(&thread.profile) {
        Ok(profile) => profile,
        Err(problem) => return Ok(Err(problem.into())),
    };
    let continuation_key = profiles.continuation_key(&profile);
    let must_recover = if session.resumable {
        !can_resume(&session, &continuation_key, &profiles)
    } else if let Some(SessionStart::Fork {
        parent_session_id,
        at,
    }) = &session.start
    {
        !crate::threads::can_fork(&session, &continuation_key, profile.harness, &profiles)
            || (at.is_none()
                && !context.database.read(|connection| {
                    parent_still_at_fork_tip(connection, &thread, parent_session_id)
                })?)
    } else if session.continuation_key.is_some()
        && !can_resume(&session, &continuation_key, &profiles)
    {
        session.start == Some(SessionStart::Harness)
            || context.database.read(|connection| {
                thread_log::has_session_activity(connection, thread_id, session.index, false)
            })?
    } else {
        false
    };
    if must_recover {
        let is_fork =
            !session.resumable && matches!(session.start, Some(SessionStart::Fork { .. }));
        let (thread_id, now) = (thread_id.clone(), (context.clock)());
        session = context.database.write(move |tx| {
            if is_fork {
                handoff::start_fork_fallback(tx, &thread_id, now)?;
            } else {
                handoff::start_session(tx, &thread_id, HandoffReason::Recovery, now)?;
            }
            harness_sessions::current(tx, &thread_id)
        })?;
    }
    let protocol = profile.harness.protocol;
    let expected_session = ExpectedSession {
        index: session.index,
        start: session.start.clone(),
        resumable: session.resumable,
        native_id: session.native_id.clone(),
        last_anchor: session.last_anchor.clone(),
        pending_rewind: session.pending_rewind.clone(),
        instructions_fingerprint: session.instructions_fingerprint.clone(),
        prompt_instructions: session.prompt_instructions.clone(),
    };
    let stored_instructions_fp = session.instructions_fingerprint.clone();
    let stored_prompt_instructions = session.prompt_instructions.clone();
    let pending_rewind = match (&session.native_id, session.resumable) {
        (Some(_), true) => session.pending_rewind.clone(),
        _ => None,
    };
    let agy_cursors = if profile.harness.id == "agy"
        && session.resumable
        && let Some(native_id) = session.native_id.as_ref()
    {
        let last_anchor = session
            .last_anchor
            .clone()
            .filter(|anchor| anchor.kind == AnchorKind::AgyStepIndex);
        let session_index = session.index;
        let (parent_from_log, mut children, known_subagents, subagent_parents) =
            context.database.read(|connection| {
                let mapping = harness_sessions::mapping(connection, thread_id)?;
                let scopes: BTreeMap<_, _> = mapping
                    .subagent_scopes()
                    .map(|(id, scope)| (id.clone(), NativeSessionId::new(scope.as_str())))
                    .collect();
                let known_subagents: Vec<NativeSessionId> = scopes.values().cloned().collect();
                let subagent_parents: Vec<(NativeSessionId, NativeSessionId)> = mapping
                    .subagent_parents()
                    .map(|(child, parent)| {
                        (
                            NativeSessionId::new(child.as_str()),
                            NativeSessionId::new(parent.as_str()),
                        )
                    })
                    .collect();
                let (parent_from_log, children) =
                    thread_log::agy_step_cursors(connection, thread_id, session_index, &scopes)?;
                Ok((parent_from_log, children, known_subagents, subagent_parents))
            })?;
        // External-writer catch-up has already run before launch, and the previous process ran
        // its final child poll on exit and settled any open subagents. Advancing `parent_cursor`
        // and each known child's cursor to at least the transcript's current last step on disk
        // keeps the resumed process from re-scanning historical `send_message` steps, suppressed
        // pre-kill `SubagentFinished` steps, or trailing unanchored `SubagentFinished` steps.
        let reader = AgyReader::new(agy_data_dir(&continuation_key.home_dir, Some(&profile)));
        let parent_cursor = max_agy_step_anchor([
            last_anchor,
            parent_from_log,
            agy_disk_last_step(&reader, thread_id, native_id, "resume"),
        ]);
        for child_id in &known_subagents {
            let log_cursor = children.remove(child_id);
            if let Some(cursor) = max_agy_step_anchor([
                log_cursor,
                agy_disk_last_step(&reader, thread_id, child_id, "resume"),
            ]) {
                children.insert(child_id.clone(), cursor);
            }
        }
        Some((parent_cursor, children, known_subagents, subagent_parents))
    } else if profile.harness.id == "agy"
        && !session.resumable
        && let Some(SessionStart::Fork {
            parent_session_id, ..
        }) = &session.start
    {
        let session_index = session.index;
        let (parent_from_log, _) = context.database.read(|connection| {
            thread_log::agy_step_cursors(connection, thread_id, session_index, &BTreeMap::new())
        })?;
        let reader = AgyReader::new(agy_data_dir(&continuation_key.home_dir, Some(&profile)));
        let parent_cursor = max_agy_step_anchor([
            parent_from_log,
            agy_disk_last_step(&reader, thread_id, parent_session_id, "fork"),
        ]);
        Some((parent_cursor, BTreeMap::new(), Vec::new(), Vec::new()))
    } else {
        None
    };
    let known = ModelOptions::of(profile.harness, session.model_options.as_ref());
    let awaits_options = known.declares_speed();
    let options_at_launch = known.at_launch(&thread);
    let session = match (&session.native_id, session.resumable, &session.start) {
        (Some(session_id), true, _) => HeadlessSession::Resume {
            session_id: session_id.clone(),
        },
        (
            _,
            false,
            Some(SessionStart::Fork {
                parent_session_id,
                at,
            }),
        ) => adapter::fork_session(protocol, parent_session_id.clone(), at.clone())?,
        // The Harness may have kept the id of a session it never started a Turn in, and
        // would refuse to start another with it.
        _ => adapter::new_session(protocol)?,
    };
    let native_id = session.session_id().cloned();

    let build = || -> Result<Built, Error> {
        let cwd = PathBuf::from(&thread.cwd);
        let access_level = adapter::access_level(thread.access_level);
        let mut adapter = HarnessAdapter::new(profile.harness, &cwd, &session)?
            .for_process(holder_id, access_level);
        if let Some(anchor) = pending_rewind {
            adapter = adapter.with_pending_rewind(anchor);
        }
        if let Some((parent_cursor, subagent_cursors, known_subagents, subagent_parents)) =
            agy_cursors
        {
            adapter = adapter.with_agy_cursors(
                parent_cursor,
                subagent_cursors,
                known_subagents,
                subagent_parents,
            );
        }
        let capabilities = adapter.static_capabilities();
        let at_launch = adapter.launch_settings();
        if thread.plan_mode && !capabilities.supports(Capability::PlanMode) {
            return Err(LaunchError::Unsupported("plan mode".to_owned()).into());
        }
        // A Harness that can't be launched with a setting may take it once it runs. The launch
        // refuses any other setting it doesn't have.
        let mut opening = Vec::new();
        let (mut model, mut effort) = (thread.model.clone(), thread.effort.clone());
        if !at_launch.model && capabilities.supports(Capability::SetModel) {
            let model = model.take();
            opening.extend(model.map(|model| CommandBody::SetModel { model }));
        }
        if !at_launch.effort && capabilities.supports(Capability::SetEffort) {
            let effort = effort.take();
            opening.extend(effort.map(|effort| CommandBody::SetEffort { effort }));
        }
        let chosen = thread.model_options.iter();
        let chosen = chosen.map(|(id, value)| (id.clone(), model_options::to_harness(value)));
        let launched_with: BTreeMap<_, _> = if at_launch.model_options {
            options_at_launch
        } else if capabilities.supports(Capability::SetModelOption) {
            opening.extend(
                chosen.map(|(option, value)| CommandBody::SetModelOption { option, value }),
            );
            BTreeMap::new()
        } else {
            chosen.collect()
        };
        if thread.plan_mode {
            opening.push(CommandBody::SetPlanMode { enabled: true });
        }
        let mcp_server = if profile.settings.mcp.stead && adapter.supports_mcp_injection() {
            let socket_utf8 = holder_socket.to_str().ok_or_else(|| {
                LaunchError::InvalidRequest(format!(
                    "holder socket {holder_socket:?} is not valid UTF-8"
                ))
            })?;
            let mut env = BTreeMap::new();
            env.insert(
                stead_holder::paths::SOCKET_ENV.to_owned(),
                socket_utf8.to_owned(),
            );
            Some(stead_harness::McpServerSpec {
                name: crate::mcp::SERVER_NAME.to_owned(),
                command: context.steady_binary.clone(),
                args: vec!["mcp".to_owned()],
                env,
                pre_approved_tools: context
                    .mcp
                    .registry()
                    .pre_approved_tool_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            })
        } else {
            None
        };
        let stead_mcp = if let Some(spec) = &mcp_server {
            adapter = adapter.with_mcp_server(spec.clone());
            SteadMcpState::Pending
        } else {
            SteadMcpState::Disabled
        };
        let resolved_profile = profiles.resolve(&profile)?;
        let stead_instructions = profile.stead_instructions();
        let effective_instructions_fp = if protocol == Protocol::Claude {
            let effective = stead_harness::claude::effective_append_system_prompt(
                &resolved_profile.extra_args,
                stead_instructions.as_deref(),
            );
            stead_harness::instructions::fingerprint(effective.as_deref())
        } else {
            stead_harness::instructions::fingerprint(stead_instructions.as_deref())
        };
        if let Some(instructions) = &stead_instructions {
            adapter = adapter.with_instructions(instructions.clone());
        }
        let is_existing = matches!(
            session,
            HeadlessSession::Resume { .. } | HeadlessSession::Fork { .. }
        );
        if is_existing {
            if protocol == Protocol::Claude
                && stored_instructions_fp.as_deref() != Some(effective_instructions_fp.as_str())
            {
                adapter = adapter.without_system_prompt_snapshot();
            }
            if let Some(delivered) = &stored_prompt_instructions {
                adapter = adapter.with_prompt_instructions_delivered(
                    delivered.fingerprint.clone(),
                    delivered.anchor.clone(),
                );
            }
        }
        let session_instructions_fingerprint =
            (!is_existing).then(|| effective_instructions_fp.clone());
        let process_instructions_fingerprint = effective_instructions_fp;
        let request = HeadlessLaunchRequest {
            session: session.clone(),
            access_level,
            model,
            effort,
            model_options: launched_with.clone(),
            state_dir: Some(context.paths.state.clone()),
            mcp_server,
            instructions: stead_instructions,
            project_trust,
            profile: resolved_profile,
            ..HeadlessLaunchRequest::new_session(cwd)
        };
        let home_dir = request.profile.home_dir.clone();
        let mut launch = adapter.headless_launch_spec(&request)?;
        for file in std::mem::take(&mut launch.state_files) {
            stage(&context.paths.state, &file)?;
        }
        let oom_score_adj = context
            .profiles
            .settings
            .current()
            .get::<crate::settings::sections::Harness>()
            .oom_score_adj;
        let mut spawn = spawn_spec(
            launch,
            home_dir.as_deref(),
            home_variable(profile.harness),
            profiles.variables(),
        )?;
        if oom_score_adj > 0 {
            spawn = spawn.oom_score_adj(i32::from(oom_score_adj));
        }
        Ok(Built {
            adapter,
            spawn,
            opening,
            launched_with,
            stead_mcp,
            session_instructions_fingerprint,
            process_instructions_fingerprint,
        })
    };
    Ok(build().map(|built| Prepared {
        built,
        native_id,
        continuation_key,
        runs_with: RunsWith::of(&thread, &profile),
        awaits_options,
        profile_slug: profile.slug,
        harness: profile.harness,
        expected_session,
    }))
}

fn max_agy_step_anchor(anchors: impl IntoIterator<Item = Option<Anchor>>) -> Option<Anchor> {
    anchors
        .into_iter()
        .flatten()
        .filter(|anchor| anchor.kind == AnchorKind::AgyStepIndex)
        .filter_map(|anchor| anchor.value.parse::<u64>().ok().map(|step| (step, anchor)))
        .max_by_key(|(step, _)| *step)
        .map(|(_, anchor)| anchor)
}

fn agy_disk_last_step(
    reader: &AgyReader,
    thread_id: &ThreadId,
    conversation: &NativeSessionId,
    reason: &str,
) -> Option<Anchor> {
    match reader.last_step_anchor(conversation) {
        Ok(anchor) => anchor,
        Err(
            ReaderError::SessionNotFound(_) | ReaderError::Flagged(FlagReason::MissingTranscript),
        ) => None,
        Err(error) => {
            tracing::debug!(
                %thread_id,
                %conversation,
                %error,
                "cannot read agy transcript last step on {reason}"
            );
            None
        }
    }
}

/// For a whole-session native Fork (`at: None`), verifies that the parent Thread's forked session
/// is still resumable on the same native session and has neither grown nor been rewound past the
/// fork point since `thread_fork`; otherwise the Fork falls back to a Handoff so post-fork parent
/// Turns never leak in and rewound Turns are not silently dropped.
fn parent_still_at_fork_tip(
    connection: &rusqlite::Connection,
    thread: &stead_protocol::thread::Thread,
    parent_session_id: &NativeSessionId,
) -> rusqlite::Result<bool> {
    let Some(ThreadParent::Fork {
        thread_id: parent_id,
        item_id,
    }) = thread.parent.as_deref()
    else {
        return Ok(false);
    };
    let Some((_, items)) = thread_log::snapshot(connection, parent_id)? else {
        return Ok(false);
    };
    let slice = items.as_slice();
    let Some(pos) = slice.iter().position(|item| item.id == *item_id) else {
        return Ok(false);
    };
    let session_index = slice[pos].session_index;
    let Some(parent_session) = harness_sessions::get(connection, parent_id, session_index)? else {
        return Ok(false);
    };
    Ok(parent_session.resumable
        && parent_session.native_id.as_ref() == Some(parent_session_id)
        && slice[pos].rewound_by.is_none()
        && parent_session.pending_rewind.is_none()
        && crate::threads::is_at_session_tip(slice, pos, session_index))
}

/// Whether a process launched with this Continuation key can go on with the session. It can't
/// when the profile's home has changed, or when the agent said that it can't resume any.
///
/// While a process is still starting up and hasn't reported its live capabilities yet
/// (`capabilities` is `None`), this assumes the session can be resumed. If a switch within the
/// same Continuation key happens in that window and the agent later reports it can't resume, the
/// switch stays recorded as `Native` and the next launch starts another session with a `Recovery`
/// Handoff.
pub fn can_resume(session: &HarnessSession, key: &ContinuationKey, profiles: &Profiles) -> bool {
    let capabilities = session.capabilities.as_ref();
    capabilities.is_none_or(|it| it.supports(Capability::Resume))
        && match &session.continuation_key {
            Some(own) => own == key,
            None => profiles.first_continuation_key() == *key,
        }
}

/// How to start the TUI of the Harness of the profile called `slug` in a Terminal, for signing in.
/// It writes the files that the Harness reads its settings from.
pub fn sign_in(profiles: &Profiles, slug: &str) -> Result<SpawnSpec, RequestError> {
    let profile = profiles.find(slug)?;
    let name = profile.harness.name;
    if !adapter::signs_in(profile.harness) {
        return Err(RequestError {
            code: ErrorCode::SignInUnsupported,
            message: format!("Stead can't start a TUI of {name} to sign in with"),
            details: None,
        });
    }
    let request = SignInLaunchRequest {
        cwd: profiles.user_home(),
        profile: profiles.resolve(&profile)?,
    };
    HarnessAdapter::without_session(profile.harness)
        .sign_in_launch_spec(&request)
        .and_then(|launch| {
            spawn_spec(
                launch,
                request.profile.home_dir.as_deref(),
                home_variable(profile.harness),
                profiles.variables(),
            )
        })
        .map_err(|error| {
            RequestError::new(
                match error {
                    LaunchError::Unsupported(_) => ErrorCode::SignInUnsupported,
                    _ => ErrorCode::ProfileUnavailable,
                },
                format!("Stead can't start {name} to sign in: {error}"),
            )
        })
}

/// Writes a file of Stead's own into Steady's state directory. A Harness that runs already may be
/// reading the one that is there, so it is replaced as a whole, and only when it has changed.
pub(crate) fn stage(state_dir: &Path, file: &StateFile) -> io::Result<()> {
    let path = state_dir.join(&file.relative_path);
    if fs::read(&path).is_ok_and(|current| current == file.contents.as_bytes()) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Several Threads can launch at once.
    let mut unfinished = path.clone().into_os_string();
    unfinished.push(format!(".{}", random::uuid()?));
    fs::write(&unfinished, &file.contents)?;
    fs::rename(&unfinished, &path)
}

/// Ensures any `home_files` required by a launch spec are atomically written into `home_dir`.
fn ensure_home_files(home_dir: Option<&Path>, home_files: &[HomeFile]) -> Result<(), LaunchError> {
    if home_files.is_empty() {
        return Ok(());
    }
    let Some(home_dir) = home_dir else {
        return Err(LaunchError::InvalidRequest(
            "launch spec has home_files but profile has no home_dir".to_owned(),
        ));
    };
    write_home_files(home_dir, home_files)
}

/// Builds a direct [`std::process::Command`] for a non-holder Harness launch (such as version,
/// model-list, or usage probes). Writes any `home_files` atomically into `home_dir`, removes
/// [`crate::MULTIPLEXER_ENV_VARS`], sets non-empty `HOME` and `PATH` from `variables`, applies
/// `spec.env`, and isolates `home_var` identically to [`spawn_spec`] (forwarding non-empty `OsStr`
/// values directly from `variables`, or removing `home_var` when neither `spec.env` nor `variables`
/// supplies one). Direct probes do not take a `state_dir`, so `spec.state_files` is ignored.
pub(crate) fn direct_command(
    spec: &LaunchSpec,
    home_dir: Option<&Path>,
    home_var: Option<&str>,
    variables: &Variables,
) -> Result<std::process::Command, LaunchError> {
    let LaunchSpec {
        binary,
        args,
        env,
        cwd,
        home_files,
        state_files: _,
    } = spec;
    ensure_home_files(home_dir, home_files)?;
    let mut command = std::process::Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null());
    for name in crate::MULTIPLEXER_ENV_VARS {
        command.env_remove(name);
    }
    for name in ["HOME", "PATH"] {
        if let Some(value) = variables(name).filter(|value| !value.is_empty()) {
            command.env(name, value);
        }
    }
    command.envs(env);
    if let Some((var, action)) = resolve_home_var(env, home_var, variables) {
        match action {
            HomeVarAction::Forward(value) => {
                command.env(var, value);
            }
            HomeVarAction::Remove => {
                command.env_remove(var);
            }
        }
    }
    Ok(command)
}

enum HomeVarAction {
    Forward(std::ffi::OsString),
    Remove,
}

fn resolve_home_var<'a>(
    env: &BTreeMap<String, String>,
    home_var: Option<&'a str>,
    variables: &Variables,
) -> Option<(&'a str, HomeVarAction)> {
    let var = home_var?;
    if env.contains_key(var) {
        return None;
    }
    let action = match variables(var).filter(|value| !value.is_empty()) {
        Some(value) => HomeVarAction::Forward(value),
        None => HomeVarAction::Remove,
    };
    Some((var, action))
}

pub(crate) fn home_variable(harness: &Harness) -> Option<&'static str> {
    harness.home.as_ref().and_then(|home| home.variable)
}

/// Applies the `home_var` isolation rule to a [`SpawnSpec`] after `spec.env` has been inserted.
///
/// When `home_var` is `Some(var)` and `spawn.env` does not already contain `var` (including an
/// explicit empty string), forwards a non-empty UTF-8 value from `variables`, leaves non-UTF-8
/// values to be inherited verbatim, and otherwise adds `var` to `spawn.env_remove`.
pub(crate) fn apply_spawn_home_var(
    spawn: &mut SpawnSpec,
    home_var: Option<&str>,
    variables: &Variables,
) {
    if let Some((var, action)) = resolve_home_var(&spawn.env, home_var, variables) {
        match action {
            HomeVarAction::Forward(value) => {
                if let Some(value) = value.to_str() {
                    spawn.env.insert(var.to_owned(), value.to_owned());
                }
            }
            HomeVarAction::Remove => spawn.env_remove.push(var.to_owned()),
        }
    }
}

/// The holder's form of an adapter's launch spec. Writes any `home_files` atomically into
/// `home_dir` before returning so the Harness starts with the settings it expects, forwards
/// non-empty UTF-8 `HOME` (and `home_var`, when set) from `variables` unless `launch.env` already
/// overrides it, and removes `home_var` when neither `launch.env` nor `variables` supplies a
/// non-empty value so ambient runner env cannot diverge from `Profiles::home_dir`.
fn spawn_spec(
    launch: LaunchSpec,
    home_dir: Option<&Path>,
    home_var: Option<&str>,
    variables: &Variables,
) -> Result<SpawnSpec, LaunchError> {
    let LaunchSpec {
        binary,
        args,
        env,
        cwd,
        home_files,
        // Written already.
        state_files: _,
    } = launch;
    ensure_home_files(home_dir, &home_files)?;
    let mut spawn = SpawnSpec::new(binary, cwd).args(args);
    spawn.env_remove = crate::MULTIPLEXER_ENV_VARS
        .iter()
        .map(|&key| key.to_owned())
        .collect();
    spawn.env = env;
    if let Some(home) = variables("HOME")
        .filter(|value| !value.is_empty())
        .and_then(|value| value.to_str().map(str::to_owned))
    {
        spawn.env.entry("HOME".to_owned()).or_insert(home);
    }
    apply_spawn_home_var(&mut spawn, home_var, variables);
    Ok(spawn)
}

/// Serializes `write_home_files` in-process so concurrent launches for the same profile cannot
/// lose keys during read-modify-write JSON merges.
static HOME_FILE_LOCK: Mutex<()> = Mutex::new(());

/// Validates and atomically writes `files` into `home_dir`.
///
/// For JSON files whose target already exists, object fields are deep-merged so unrelated user
/// preferences (such as themes or model defaults) are preserved.
pub(crate) fn write_home_files(home_dir: &Path, files: &[HomeFile]) -> Result<(), LaunchError> {
    let _guard = HOME_FILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for file in files {
        let mut components = file.relative_path.components();
        if components.clone().next().is_none()
            || !components.all(|component| matches!(component, Component::Normal(_)))
        {
            return Err(LaunchError::InvalidRequest(format!(
                "refusing non-normal home file path {:?}",
                file.relative_path
            )));
        }
        let joined = home_dir.join(&file.relative_path);
        // Follow symlinks (including dangling ones) and create missing parent directories via
        // `settings::atomic::follow`, matching Steady's own config writes.
        let target = atomic::follow(&joined)
            .map_err(|err| LaunchError::InvalidRequest(format!("resolve {joined:?}: {err}")))?;
        let bytes = merged_home_file_bytes(&target, file)?;
        let expected_mode = file.mode.map(|mode| mode & 0o777);
        let unchanged = match fs::metadata(&target) {
            Ok(metadata) => {
                let mode_matches =
                    expected_mode.is_none_or(|mode| metadata.permissions().mode() & 0o777 == mode);
                mode_matches && fs::read(&target).is_ok_and(|current| current == bytes)
            }
            Err(_) => false,
        };
        if unchanged {
            continue;
        }
        let access = expected_mode.map_or(atomic::Access::Unchanged, atomic::Access::Mode);
        atomic::prepare(&target, &bytes, access)
            .and_then(atomic::Replacement::put_in_place)
            .map_err(|err| LaunchError::InvalidRequest(format!("write {target:?}: {err}")))?;
    }
    Ok(())
}

fn merged_home_file_bytes(target: &Path, file: &HomeFile) -> Result<Vec<u8>, LaunchError> {
    if file.relative_path.extension() != Some(OsStr::new("json")) {
        return Ok(file.contents.clone());
    }
    let incoming: Value = serde_json::from_slice(&file.contents).map_err(|err| {
        LaunchError::InvalidRequest(format!("parse incoming {:?}: {err}", file.relative_path))
    })?;
    let existing_bytes = match fs::read(target) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut created = incoming;
            if let Value::Object(map) = &mut created {
                strip_null_values(map);
                let mut text = serde_json::to_string_pretty(&created)
                    .map_err(|err| LaunchError::InvalidRequest(err.to_string()))?;
                text.push('\n');
                return Ok(text.into_bytes());
            }
            return Ok(file.contents.clone());
        }
        Err(err) => {
            return Err(LaunchError::InvalidRequest(format!(
                "read {target:?}: {err}"
            )));
        }
    };
    let mut existing: Value = serde_json::from_slice(&existing_bytes)
        .map_err(|err| LaunchError::InvalidRequest(format!("parse {target:?}: {err}")))?;
    match (&mut existing, incoming) {
        (Value::Object(existing_map), Value::Object(incoming_map)) => {
            merge_json_object(existing_map, incoming_map);
            let mut text = serde_json::to_string_pretty(&existing)
                .map_err(|err| LaunchError::InvalidRequest(err.to_string()))?;
            text.push('\n');
            Ok(text.into_bytes())
        }
        _ => Err(LaunchError::InvalidRequest(format!(
            "expected JSON objects when merging {target:?}"
        ))),
    }
}

/// RFC 7396 JSON Merge Patch for objects: `Value::Null` removes a key, and nested objects that
/// become empty after key removal are pruned so cleared sections leave no stale wrapper behind.
fn merge_json_object(target: &mut Map<String, Value>, incoming: Map<String, Value>) {
    for (key, value) in incoming {
        match (target.get_mut(&key), value) {
            (_, Value::Null) => {
                target.remove(&key);
            }
            (Some(Value::Object(existing_child)), Value::Object(incoming_child)) => {
                merge_json_object(existing_child, incoming_child);
                if existing_child.is_empty() {
                    target.remove(&key);
                }
            }
            (_, Value::Object(mut incoming_child)) => {
                strip_null_values(&mut incoming_child);
                if !incoming_child.is_empty() {
                    target.insert(key, Value::Object(incoming_child));
                }
            }
            (_, new_value) => {
                target.insert(key, new_value);
            }
        }
    }
}

fn strip_null_values(map: &mut Map<String, Value>) {
    map.retain(|_, value| match value {
        Value::Null => false,
        Value::Object(child) => {
            strip_null_values(child);
            !child.is_empty()
        }
        _ => true,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_command_strips_multiplexer_vars_applies_env_and_nulls_stdin() {
        let mut launch = LaunchSpec::new("/bin/sh", "/tmp");
        launch.args = vec![
            "-c".to_owned(),
            "if IFS= read -r _; then exit 1; fi; [ -z \"${TMUX+x}\" ] && [ \"$CUSTOM_FLAG\" = enabled ] && [ \"$HOME\" = /user/home ] && [ \"$PATH\" = /spec/bin ]".to_owned(),
        ];
        launch.env.insert("PATH".to_owned(), "/spec/bin".to_owned());
        launch
            .env
            .insert("CUSTOM_FLAG".to_owned(), "enabled".to_owned());

        let vars: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some("/user/home".into()),
            "PATH" => Some("/vars/bin".into()),
            _ => None,
        });
        let mut command = direct_command(&launch, None, None, &vars).expect("build direct command");
        assert_eq!(command.get_program(), OsStr::new("/bin/sh"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("-c"), OsStr::new(launch.args[1].as_str())]
        );
        assert_eq!(command.get_current_dir(), Some(Path::new("/tmp")));

        let envs = command_env_map(&command);
        for removed in [
            "TMUX",
            "TMUX_PANE",
            "ZELLIJ",
            "ZELLIJ_SESSION_NAME",
            "ZELLIJ_PANE_ID",
            "HERDR_ENV",
            "HERDR_PANE_ID",
            "HERDR_SOCKET_PATH",
            "STY",
        ] {
            assert_eq!(envs.get(removed), Some(&None), "expected {removed} removed");
        }
        for removed in crate::MULTIPLEXER_ENV_VARS {
            assert_eq!(
                envs.get(*removed),
                Some(&None),
                "expected MULTIPLEXER_ENV_VARS entry {removed} removed"
            );
        }
        assert_eq!(envs.get("HOME"), Some(&Some("/user/home".into())));
        assert_eq!(envs.get("PATH"), Some(&Some("/spec/bin".into())));
        assert_eq!(envs.get("CUSTOM_FLAG"), Some(&Some("enabled".into())));

        // Empty HOME/PATH values from `variables` are skipped instead of blanking them out.
        let empty_vars: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some("".into()),
            "PATH" => Some("".into()),
            _ => None,
        });
        let plain = LaunchSpec::new("agy", "/repo");
        let plain_envs =
            command_env_map(&direct_command(&plain, None, None, &empty_vars).expect("plain"));
        assert!(!plain_envs.contains_key("HOME"));
        assert!(!plain_envs.contains_key("PATH"));

        // Non-empty HOME/PATH values from `variables` are forwarded when `spec.env` omits them.
        let vars_envs = command_env_map(&direct_command(&plain, None, None, &vars).expect("vars"));
        assert_eq!(vars_envs.get("HOME"), Some(&Some("/user/home".into())));
        assert_eq!(vars_envs.get("PATH"), Some(&Some("/vars/bin".into())));

        // Running with `spawn` (which inherits stdin unless set to null) proves stdin is EOF
        // and the configured environment reaches the child process.
        let status = command.spawn().expect("spawn sh").wait().expect("wait sh");
        assert!(status.success(), "child check failed: {status}");
    }

    fn command_env_map(
        cmd: &std::process::Command,
    ) -> BTreeMap<String, Option<std::ffi::OsString>> {
        cmd.get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|s| s.to_owned())))
            .collect()
    }

    #[test]
    fn direct_command_isolates_home_var_matching_spawn_spec() {
        // Unset `home_var` in `variables` removes it.
        let empty = empty_variables();
        let plain = LaunchSpec::new("claude", "/repo");
        let envs = command_env_map(
            &direct_command(&plain, None, Some("CLAUDE_CONFIG_DIR"), &empty).expect("unset"),
        );
        assert_eq!(envs.get("CLAUDE_CONFIG_DIR"), Some(&None));

        // `home_var = None` removes nothing extra.
        let envs = command_env_map(&direct_command(&plain, None, None, &empty).expect("none"));
        assert!(!envs.contains_key("CLAUDE_CONFIG_DIR"));

        // Explicit `spec.env` override (including empty string) wins without removal.
        let vars: Variables = std::sync::Arc::new(|name| match name {
            "CLAUDE_CONFIG_DIR" => Some("/vars/claude".into()),
            _ => None,
        });
        let mut overridden = LaunchSpec::new("claude", "/repo");
        overridden
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), "/custom/claude".to_owned());
        let envs = command_env_map(
            &direct_command(&overridden, None, Some("CLAUDE_CONFIG_DIR"), &vars)
                .expect("overridden"),
        );
        assert_eq!(
            envs.get("CLAUDE_CONFIG_DIR"),
            Some(&Some("/custom/claude".into()))
        );

        let mut cleared = LaunchSpec::new("claude", "/repo");
        cleared
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), String::new());
        let envs = command_env_map(
            &direct_command(&cleared, None, Some("CLAUDE_CONFIG_DIR"), &vars).expect("cleared"),
        );
        assert_eq!(envs.get("CLAUDE_CONFIG_DIR"), Some(&Some("".into())));

        // Non-empty `home_var` in `variables` (including non-UTF-8 OsStr) is forwarded directly.
        use std::os::unix::ffi::OsStringExt;
        let non_utf8 = std::ffi::OsString::from_vec(vec![0x2f, 0xff]);
        let non_utf8_expected = non_utf8.clone();
        let env_vars: Variables = std::sync::Arc::new(move |name| match name {
            "PI_CODING_AGENT_DIR" => Some(non_utf8.clone()),
            _ => None,
        });
        let envs = command_env_map(
            &direct_command(&plain, None, Some("PI_CODING_AGENT_DIR"), &env_vars)
                .expect("non-utf8 forwarded"),
        );
        assert_eq!(
            envs.get("PI_CODING_AGENT_DIR"),
            Some(&Some(non_utf8_expected))
        );

        // Empty `home_var` in `variables` is removed.
        let blank_vars: Variables = std::sync::Arc::new(|name| match name {
            "PI_CODING_AGENT_DIR" => Some("".into()),
            _ => None,
        });
        let envs = command_env_map(
            &direct_command(&plain, None, Some("PI_CODING_AGENT_DIR"), &blank_vars)
                .expect("blank removed"),
        );
        assert_eq!(envs.get("PI_CODING_AGENT_DIR"), Some(&None));
    }

    #[test]
    fn direct_command_writes_home_files_and_requires_home_dir() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path();
        let vars: Variables = std::sync::Arc::new(|_| None);
        let mut launch = LaunchSpec::new("agy", "/repo");
        launch.home_files.push(
            HomeFile::utf8(
                "antigravity-cli/settings.json",
                r#"{"auth":{"type":"oauth-personal"}}"#,
            )
            .with_mode(0o600),
        );

        let err = direct_command(&launch, None, None, &vars).expect_err("home_files need home_dir");
        assert!(matches!(err, LaunchError::InvalidRequest(_)));

        let _command = direct_command(&launch, Some(home), None, &vars).expect("write home_files");
        let target = home.join("antigravity-cli/settings.json");
        let contents: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(contents["auth"]["type"], "oauth-personal");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum ScanToken {
        Ident(String),
        DoubleColon,
        Punct(char),
    }

    fn is_ident_start(ch: char) -> bool {
        ch == '_' || ch.is_ascii_alphabetic()
    }

    fn is_ident_continue(ch: char) -> bool {
        ch == '_' || ch.is_ascii_alphanumeric()
    }

    fn tokenize_rust(source: &str) -> Vec<ScanToken> {
        let chars: Vec<char> = source.chars().collect();
        let mut tokens = Vec::new();
        let mut i = 0;
        let mut prev_was_ident = false;

        while i < chars.len() {
            let ch = chars[i];
            if ch.is_whitespace() {
                i += 1;
                prev_was_ident = false;
                continue;
            }
            // Line comment.
            if ch == '/' && chars.get(i + 1) == Some(&'/') {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                prev_was_ident = false;
                continue;
            }
            // Nested block comment.
            if ch == '/' && chars.get(i + 1) == Some(&'*') {
                let mut depth = 1usize;
                i += 2;
                while i < chars.len() && depth > 0 {
                    if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                        depth += 1;
                        i += 2;
                    } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                prev_was_ident = false;
                continue;
            }
            // Raw string literals `r"..."`, `br"..."`, `cr"..."` (and `#`-delimited variants).
            let raw_start = if !prev_was_ident && ch == 'r' {
                Some(i + 1)
            } else if !prev_was_ident && matches!(ch, 'b' | 'c') && chars.get(i + 1) == Some(&'r') {
                Some(i + 2)
            } else {
                None
            };
            if let Some(mut j) = raw_start {
                let mut hashes = 0usize;
                while chars.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if chars.get(j) == Some(&'"') {
                    j += 1;
                    while j < chars.len() {
                        if chars[j] == '"' {
                            let closing = (0..hashes).all(|k| chars.get(j + 1 + k) == Some(&'#'));
                            if closing {
                                j += 1 + hashes;
                                break;
                            }
                        }
                        j += 1;
                    }
                    i = j;
                    prev_was_ident = false;
                    continue;
                }
            }
            // Raw identifiers like `r#use` stay single identifiers rather than splitting on `#`.
            if !prev_was_ident
                && ch == 'r'
                && chars.get(i + 1) == Some(&'#')
                && chars.get(i + 2).copied().is_some_and(is_ident_start)
            {
                let start = i;
                i += 3;
                while i < chars.len() && is_ident_continue(chars[i]) {
                    i += 1;
                }
                tokens.push(ScanToken::Ident(chars[start..i].iter().collect()));
                prev_was_ident = true;
                continue;
            }
            // Regular, byte, or C string literal.
            if ch == '"'
                || (!prev_was_ident && matches!(ch, 'b' | 'c') && chars.get(i + 1) == Some(&'"'))
            {
                i += if ch == '"' { 1 } else { 2 };
                while i < chars.len() {
                    if chars[i] == '\\' {
                        i += 2;
                    } else if chars[i] == '"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                prev_was_ident = false;
                continue;
            }
            // Char/byte literal (without swallowing Rust lifetimes like `'a`).
            if ch == '\'' || (!prev_was_ident && ch == 'b' && chars.get(i + 1) == Some(&'\'')) {
                let quote = if ch == 'b' { i + 1 } else { i };
                if chars.get(quote + 1) == Some(&'\\') {
                    // Start at the opening backslash so `\\` and `\'` consume both characters.
                    i = quote + 1;
                    while i < chars.len() {
                        if chars[i] == '\\' {
                            i += 2;
                        } else if chars[i] == '\'' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    prev_was_ident = false;
                    continue;
                }
                if chars.get(quote + 2) == Some(&'\'') {
                    i = quote + 3;
                    prev_was_ident = false;
                    continue;
                }
                i += 1;
                prev_was_ident = false;
                continue;
            }
            if is_ident_start(ch) {
                let start = i;
                i += 1;
                while i < chars.len() && is_ident_continue(chars[i]) {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                tokens.push(ScanToken::Ident(ident));
                prev_was_ident = true;
                continue;
            }
            if ch == ':' && chars.get(i + 1) == Some(&':') {
                tokens.push(ScanToken::DoubleColon);
                i += 2;
            } else {
                tokens.push(ScanToken::Punct(ch));
                i += 1;
            }
            prev_was_ident = false;
        }

        tokens
    }

    fn is_cfg_test_predicate(tokens: &[ScanToken]) -> bool {
        if tokens == [ScanToken::Ident("test".to_owned())] {
            return true;
        }
        if !matches!(
            (tokens.first(), tokens.get(1), tokens.last()),
            (
                Some(ScanToken::Ident(name)),
                Some(ScanToken::Punct('(')),
                Some(ScanToken::Punct(')'))
            ) if name == "all"
        ) {
            return false;
        }
        // Only match a direct top-level `test` clause inside `all(...)`, so `all(test, not(windows))`
        // is stripped while `all(any(test, feature = "bench"), unix)` is kept.
        let inner = &tokens[2..tokens.len() - 1];
        let mut depth = 0usize;
        let mut start = 0usize;
        for (idx, token) in inner.iter().enumerate() {
            match token {
                ScanToken::Punct('(') | ScanToken::Punct('[') | ScanToken::Punct('{') => {
                    depth += 1;
                }
                ScanToken::Punct(')') | ScanToken::Punct(']') | ScanToken::Punct('}') => {
                    depth = depth.saturating_sub(1);
                }
                ScanToken::Punct(',') if depth == 0 => {
                    if is_cfg_test_predicate(&inner[start..idx]) {
                        return true;
                    }
                    start = idx + 1;
                }
                _ => {}
            }
        }
        is_cfg_test_predicate(&inner[start..])
    }

    fn is_cfg_test_attr(attr_tokens: &[ScanToken]) -> bool {
        if !matches!(
            (attr_tokens.first(), attr_tokens.get(1), attr_tokens.last()),
            (
                Some(ScanToken::Ident(name)),
                Some(ScanToken::Punct('(')),
                Some(ScanToken::Punct(')'))
            ) if name == "cfg"
        ) {
            return false;
        }
        is_cfg_test_predicate(&attr_tokens[2..attr_tokens.len() - 1])
    }

    fn matching_delim(tokens: &[ScanToken], open_idx: usize, open: char, close: char) -> usize {
        let mut depth = 0usize;
        for (idx, token) in tokens.iter().enumerate().skip(open_idx) {
            match token {
                ScanToken::Punct(c) if *c == open => depth += 1,
                ScanToken::Punct(c) if *c == close => {
                    depth -= 1;
                    if depth == 0 {
                        return idx;
                    }
                }
                _ => {}
            }
        }
        tokens.len().saturating_sub(1)
    }

    fn skip_item_or_field(tokens: &[ScanToken], start: usize) -> usize {
        let mut i = start;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut saw_item_keyword = false;
        let mut header_checked = false;

        while i < tokens.len() {
            if !header_checked && paren_depth == 0 && bracket_depth == 0 {
                match &tokens[i] {
                    ScanToken::Ident(kw) if kw == "pub" => {
                        i += 1;
                        if matches!(tokens.get(i), Some(ScanToken::Punct('('))) {
                            i = matching_delim(tokens, i, '(', ')') + 1;
                        }
                        continue;
                    }
                    ScanToken::Ident(kw)
                        if matches!(kw.as_str(), "async" | "unsafe" | "default") =>
                    {
                        i += 1;
                        continue;
                    }
                    ScanToken::Ident(kw)
                        if matches!(
                            kw.as_str(),
                            "mod"
                                | "fn"
                                | "impl"
                                | "struct"
                                | "enum"
                                | "trait"
                                | "use"
                                | "type"
                                | "const"
                                | "static"
                                | "extern"
                                | "union"
                                | "macro_rules"
                        ) =>
                    {
                        saw_item_keyword = true;
                        header_checked = true;
                    }
                    _ => header_checked = true,
                }
            }
            match tokens[i] {
                ScanToken::Punct('(') => paren_depth += 1,
                ScanToken::Punct(')') => paren_depth = paren_depth.saturating_sub(1),
                ScanToken::Punct('[') => bracket_depth += 1,
                ScanToken::Punct(']') => bracket_depth = bracket_depth.saturating_sub(1),
                ScanToken::Punct('{') if paren_depth == 0 && bracket_depth == 0 => {
                    return matching_delim(tokens, i, '{', '}') + 1;
                }
                ScanToken::Punct(';') if paren_depth == 0 && bracket_depth == 0 => {
                    return i + 1;
                }
                ScanToken::Punct(',')
                    if !saw_item_keyword && paren_depth == 0 && bracket_depth == 0 =>
                {
                    return i + 1;
                }
                ScanToken::Punct('}')
                    if !saw_item_keyword && paren_depth == 0 && bracket_depth == 0 =>
                {
                    // Leave the enclosing struct/enum/match closing brace in place.
                    return i;
                }
                _ => {}
            }
            i += 1;
        }
        i
    }

    fn strip_cfg_test_items(tokens: Vec<ScanToken>) -> Vec<ScanToken> {
        let mut out = Vec::new();
        let mut i = 0;
        let mut brace_depth = 0usize;

        while i < tokens.len() {
            // Inner attribute `#![cfg(test)]`: skip the remainder of the enclosing block/file.
            if matches!(
                (tokens.get(i), tokens.get(i + 1), tokens.get(i + 2)),
                (
                    Some(ScanToken::Punct('#')),
                    Some(ScanToken::Punct('!')),
                    Some(ScanToken::Punct('['))
                )
            ) {
                let end = matching_delim(&tokens, i + 2, '[', ']');
                if is_cfg_test_attr(&tokens[i + 3..end]) {
                    let target_depth = brace_depth;
                    i = end + 1;
                    while i < tokens.len() {
                        match tokens[i] {
                            ScanToken::Punct('{') => brace_depth += 1,
                            ScanToken::Punct('}') => {
                                if brace_depth == target_depth {
                                    break;
                                }
                                brace_depth -= 1;
                            }
                            _ => {}
                        }
                        i += 1;
                    }
                    continue;
                }
            }
            // Outer attribute `#[cfg(test)]`: skip following attributes and the attached item/field.
            if matches!(
                (tokens.get(i), tokens.get(i + 1)),
                (Some(ScanToken::Punct('#')), Some(ScanToken::Punct('[')))
            ) {
                let end = matching_delim(&tokens, i + 1, '[', ']');
                if is_cfg_test_attr(&tokens[i + 2..end]) {
                    i = end + 1;
                    while matches!(
                        (tokens.get(i), tokens.get(i + 1)),
                        (Some(ScanToken::Punct('#')), Some(ScanToken::Punct('[')))
                    ) {
                        i = matching_delim(&tokens, i + 1, '[', ']') + 1;
                    }
                    i = skip_item_or_field(&tokens, i);
                    continue;
                }
            }
            match &tokens[i] {
                ScanToken::Punct('{') => brace_depth += 1,
                ScanToken::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
                _ => {}
            }
            out.push(tokens[i].clone());
            i += 1;
        }

        out
    }

    #[derive(Default)]
    struct UseBindings {
        cmd_aliases: std::collections::BTreeSet<String>,
        mod_aliases: std::collections::BTreeSet<String>,
        glob_process: bool,
        stead_harness_cmd: bool,
    }

    impl UseBindings {
        fn record(&mut self, path: &[String], alias: Option<&str>) {
            if path == ["std", "process", "Command"] {
                let name = alias.unwrap_or("Command");
                if name != "_" {
                    self.cmd_aliases.insert(name.to_owned());
                }
            } else if path == ["std", "process"] {
                let name = alias.unwrap_or("process");
                if name != "_" {
                    self.mod_aliases.insert(name.to_owned());
                }
            } else if path == ["stead_harness", "Command"] && alias.is_none_or(|a| a == "Command") {
                self.stead_harness_cmd = true;
            }
        }

        fn parse_tree(&mut self, tokens: &[ScanToken], i: &mut usize, prefix: &[String]) {
            let mut path = prefix.to_vec();
            while *i < tokens.len() {
                match &tokens[*i] {
                    ScanToken::DoubleColon => *i += 1,
                    ScanToken::Ident(name) if name == "self" => {
                        *i += 1;
                        let alias = self.parse_optional_alias(tokens, i);
                        self.record(&path, alias);
                        return;
                    }
                    ScanToken::Ident(name) if name == "as" => {
                        let alias = self.parse_optional_alias(tokens, i);
                        self.record(&path, alias);
                        return;
                    }
                    ScanToken::Ident(name) => {
                        path.push(name.clone());
                        *i += 1;
                    }
                    ScanToken::Punct('{') => {
                        *i += 1;
                        while *i < tokens.len() && !matches!(tokens[*i], ScanToken::Punct('}')) {
                            if matches!(tokens[*i], ScanToken::Punct(',')) {
                                *i += 1;
                                continue;
                            }
                            let before = *i;
                            self.parse_tree(tokens, i, &path);
                            if *i == before {
                                *i += 1;
                            }
                        }
                        if matches!(tokens.get(*i), Some(ScanToken::Punct('}'))) {
                            *i += 1;
                        }
                        return;
                    }
                    ScanToken::Punct('*') => {
                        *i += 1;
                        if path == ["std", "process"] {
                            self.glob_process = true;
                        }
                        return;
                    }
                    ScanToken::Punct(',') | ScanToken::Punct('}') | ScanToken::Punct(';') => {
                        self.record(&path, None);
                        return;
                    }
                    _ => return,
                }
            }
        }

        fn parse_optional_alias<'a>(
            &self,
            tokens: &'a [ScanToken],
            i: &mut usize,
        ) -> Option<&'a str> {
            if !matches!(tokens.get(*i), Some(ScanToken::Ident(kw)) if kw == "as") {
                return None;
            }
            *i += 1;
            let Some(ScanToken::Ident(alias)) = tokens.get(*i) else {
                return None;
            };
            *i += 1;
            Some(alias.as_str())
        }
    }

    /// File-level heuristic detecting production code that builds a `std::process::Command`
    /// directly for a `LaunchSpec` instead of calling `harnesses::direct_command`.
    fn direct_launch_spec_command_violation(source: &str) -> Option<&'static str> {
        let tokens = strip_cfg_test_items(tokenize_rust(source));
        let mut bindings = UseBindings::default();

        let mut i = 0;
        while i < tokens.len() {
            if matches!(&tokens[i], ScanToken::Ident(name) if name == "use") {
                i += 1;
                bindings.parse_tree(&tokens, &mut i, &[]);
            } else {
                i += 1;
            }
        }

        let mut has_launch_spec_call = false;
        let mut has_raw_process_command_new = false;

        for idx in 0..tokens.len() {
            let ScanToken::Ident(ident) = &tokens[idx] else {
                continue;
            };
            if ident.ends_with("_launch_spec")
                && matches!(tokens.get(idx + 1), Some(ScanToken::Punct('(')))
                && !matches!(
                    idx.checked_sub(1).and_then(|j| tokens.get(j)),
                    Some(ScanToken::Ident(prev)) if prev == "fn"
                )
            {
                has_launch_spec_call = true;
            }
            if ident != "new"
                || !matches!(tokens.get(idx + 1), Some(ScanToken::Punct('(')))
                || !matches!(
                    idx.checked_sub(1).and_then(|j| tokens.get(j)),
                    Some(ScanToken::DoubleColon)
                )
            {
                continue;
            }
            let Some(ScanToken::Ident(cmd_name)) = idx.checked_sub(2).and_then(|j| tokens.get(j))
            else {
                continue;
            };
            let is_std_process_cmd = (idx >= 6
                && matches!(
                    &tokens[idx - 6..=idx - 2],
                    [
                        ScanToken::Ident(a),
                        ScanToken::DoubleColon,
                        ScanToken::Ident(b),
                        ScanToken::DoubleColon,
                        ScanToken::Ident(c),
                    ] if a == "std" && b == "process" && c == "Command"
                ))
                || (idx >= 4
                    && cmd_name == "Command"
                    && matches!(
                        &tokens[idx - 4..=idx - 3],
                        [ScanToken::Ident(m), ScanToken::DoubleColon]
                            if bindings.mod_aliases.contains(m)
                    )
                    && !matches!(
                        idx.checked_sub(5).and_then(|j| tokens.get(j)),
                        Some(ScanToken::DoubleColon)
                    ))
                || ((bindings.cmd_aliases.contains(cmd_name)
                    || (bindings.glob_process
                        && !bindings.stead_harness_cmd
                        && cmd_name == "Command"))
                    && !matches!(
                        idx.checked_sub(3).and_then(|j| tokens.get(j)),
                        Some(ScanToken::DoubleColon)
                    ));
            if !is_std_process_cmd {
                continue;
            }
            has_raw_process_command_new = true;
            let close_idx = matching_delim(&tokens, idx + 1, '(', ')');
            let args = &tokens[idx + 2..close_idx];
            if args.windows(2).any(|pair| {
                matches!(
                    pair,
                    [ScanToken::Punct('.'), ScanToken::Ident(field)] if field == "binary"
                )
            }) {
                return Some("passes .binary directly to std::process::Command::new");
            }
        }

        if has_launch_spec_call && has_raw_process_command_new {
            return Some("calls *_launch_spec and std::process::Command::new in the same file");
        }
        None
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .expect("read source dir")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension() == Some(OsStr::new("rs")) {
                out.push(path);
            }
        }
    }

    #[test]
    fn source_scan_detects_direct_launch_spec_bypasses_without_false_positives() {
        for bad in [
            "fn f(spec: &LaunchSpec) { let _ = std::process::Command::new(&spec.binary); }",
            "use std::process::{Command as ProcCmd, Stdio}; fn f(s: &LaunchSpec) { let _ = ProcCmd::new(s.binary); }",
            "use std::{fs, process::{self, Command as C}}; fn f(s: &LaunchSpec) { let _ = C::new(&s.binary); }",
            "use std::process; fn f(s: &LaunchSpec) { let _ = process::Command::new(&s.binary); }",
            "use std::process::*; fn f(a: &Adapter, r: &Req) { let s = a.one_shot_launch_spec(r)?; let _ = Command::new(s.program()); }",
            "use std::process::Command; fn f(a: &Adapter, r: &Req) { let s = a.probe_launch_spec(r)?; let bin = s.binary; let _ = Command::new(bin); }",
            // `cfg(all(any(test, ...), unix))` is NOT test-only, so it must still be scanned.
            "#[cfg(all(any(test, feature = \"bench\"), unix))] fn f(s: &LaunchSpec) { let _ = std::process::Command::new(&s.binary); }",
            // `#[cfg(test)]` field inside a struct must not swallow following production code.
            "struct S { #[cfg(test)] flag: bool, real: u8 } fn f(s: &LaunchSpec) { let _ = std::process::Command::new(&s.binary); }",
            // `#[cfg(test)] pub(crate)` field inside a struct must not swallow following production code.
            "struct S { #[cfg(test)] pub(crate) flag: bool, real: u8 } fn f(s: &LaunchSpec) { let _ = std::process::Command::new(&s.binary); }",
            // Escaped backslash/quote char and byte literals must not swallow a later bypass.
            "fn f(s: &LaunchSpec) { let _ = '\\\\'; let _ = std::process::Command::new(&s.binary); }",
            "fn f(s: &LaunchSpec) { let _ = b'\\\\'; let _ = std::process::Command::new(&s.binary); }",
            "fn f(s: &LaunchSpec) { let _ = ['\\'','a']; let _ = std::process::Command::new(&s.binary); }",
            "fn f(s: &LaunchSpec) { let _ = [b'\\'',b'a']; let _ = std::process::Command::new(&s.binary); }",
        ] {
            assert!(
                direct_launch_spec_command_violation(bad).is_some(),
                "expected violation for: {bad}"
            );
        }

        for ok in [
            // `choose_agy_profile` style: only calls `probe_launch_spec(...).is_ok()`.
            "fn choose(a: &Adapter, r: &Req) -> bool { a.probe_launch_spec(r).is_ok() }",
            // `text_generation.rs` style: runs `one_shot_launch_spec` through `SpawnSpec`.
            "fn gen(a: &Adapter, r: &Req) { let s = a.one_shot_launch_spec(r)?; let _ = SpawnSpec::new(s.binary, s.cwd); }",
            // Unrelated `git` / `gh` commands.
            "use std::process::Command; fn git() { let _ = Command::new(\"git\"); }",
            // Qualified `stead_harness::Command::new` alongside `std::process::Command`.
            "use std::process::Command; fn f(a: &Adapter, r: &Req) { let _ = a.probe_launch_spec(r); let _ = stead_harness::Command::new(id, body); }",
            // `#[cfg(test)]` code (including `[u8; 4]`, `all(test, not(windows))`, raw C-strings,
            // comments, and raw strings) is ignored.
            "fn f() { /* std::process::Command::new(&spec.binary) */ let _ = cr#\"}\" \"std::process::Command::new(&spec.binary)\"#; let _ = r#\"}\" \"std::process::Command::new(&spec.binary)\"#; let r#use = 1; let _ = r#use; } #[cfg(all(test, not(windows)))] fn t(_buf: [u8; 4]) { let _ = std::process::Command::new(&spec.binary); } #[cfg(test)] mod tests { use std::process::Command; fn t() { let _ = Command::new(&spec.binary); } }",
            // `#[cfg(test)]` items with restricted visibility (`pub(crate)`, `pub(super)`,
            // `pub(self)`, `pub(in ...)`) and commas in headers must stay fully stripped.
            "#[cfg(test)] pub(crate) fn helper<A, B>() -> Result<(), ()> { let _ = std::process::Command::new(&spec.binary); Ok(()) }",
            "#[cfg(test)] pub(super) fn helper<A, B>() -> Result<(), ()> { let _ = std::process::Command::new(&spec.binary); Ok(()) }",
            "#[cfg(test)] pub(self) fn helper<A, B>() -> Result<(), ()> { let _ = std::process::Command::new(&spec.binary); Ok(()) }",
            "#[cfg(test)] pub(in crate::harnesses) fn helper<A, B>() -> Result<(), ()> { let _ = std::process::Command::new(&spec.binary); Ok(()) }",
            "#[cfg(test)] pub(crate) use foo::{bar, baz}; fn ok() {}",
            // Escaped single quotes inside arrays do not desync tokenization around subsequent strings.
            "fn ok() { let _ = ['\\'','a']; let _ = [b'\\'',b'a']; let _ = \"std::process::Command::new(&spec.binary)\"; }",
        ] {
            assert_eq!(
                direct_launch_spec_command_violation(ok),
                None,
                "unexpected violation for: {ok}"
            );
        }
    }

    #[test]
    fn no_production_file_outside_launch_builds_raw_command_for_launch_spec() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let launch_rs = Path::new("harnesses/launch.rs");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);

        let mut violations = Vec::new();
        for path in files {
            let relative = path.strip_prefix(&src_dir).expect("under src");
            if relative == launch_rs {
                continue;
            }
            let source = fs::read_to_string(&path).expect("read rs file");
            if let Some(reason) = direct_launch_spec_command_violation(&source) {
                violations.push(format!("{}: {reason}", relative.display()));
            }
        }
        assert!(
            violations.is_empty(),
            "raw std::process::Command construction for LaunchSpec found outside harnesses/launch.rs (use harnesses::direct_command):\n{}",
            violations.join("\n")
        );
    }

    fn empty_variables() -> Variables {
        std::sync::Arc::new(|_| None)
    }

    #[test]
    fn a_holder_runs_what_the_adapter_asked_for_without_multiplexer_vars() {
        let mut launch = LaunchSpec::new("claude", "/repo");
        launch.args = vec!["-p".to_owned(), "--verbose".to_owned()];
        launch
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), "/home/claude".to_owned());
        assert_eq!(
            spawn_spec(launch, None, Some("CLAUDE_CONFIG_DIR"), &empty_variables()),
            Ok(SpawnSpec::new("claude", "/repo")
                .args(["-p", "--verbose"])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .env_remove("ZELLIJ")
                .env_remove("ZELLIJ_SESSION_NAME")
                .env_remove("ZELLIJ_PANE_ID")
                .env_remove("HERDR_ENV")
                .env_remove("HERDR_PANE_ID")
                .env_remove("HERDR_SOCKET_PATH")
                .env_remove("STY")
                .env("CLAUDE_CONFIG_DIR", "/home/claude"))
        );
    }

    #[test]
    fn spawn_spec_isolates_home_and_removes_unset_home_var() {
        use std::os::unix::ffi::OsStringExt;

        let vars: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some("/scratch/user".into()),
            "PATH" => Some("/scratch/bin".into()),
            _ => None,
        });
        let spec = spawn_spec(
            LaunchSpec::new("claude", "/repo"),
            None,
            Some("CLAUDE_CONFIG_DIR"),
            &vars,
        )
        .unwrap();
        assert_eq!(
            spec.env.get("HOME").map(String::as_str),
            Some("/scratch/user")
        );
        assert!(!spec.env.contains_key("PATH"));
        assert!(spec.env_remove.iter().any(|key| key == "CLAUDE_CONFIG_DIR"));

        // Explicit `launch.env` overrides keep both `HOME` and `home_var`.
        let mut overridden = LaunchSpec::new("claude", "/repo");
        overridden
            .env
            .insert("HOME".to_owned(), "/custom/home".to_owned());
        overridden
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), "/custom/claude".to_owned());
        let spec = spawn_spec(overridden, None, Some("CLAUDE_CONFIG_DIR"), &vars).unwrap();
        assert_eq!(
            spec.env.get("HOME").map(String::as_str),
            Some("/custom/home")
        );
        assert_eq!(
            spec.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/custom/claude")
        );
        assert!(!spec.env_remove.iter().any(|key| key == "CLAUDE_CONFIG_DIR"));

        // Explicit empty `home_var` in `launch.env` is passed through without removal.
        let mut cleared = LaunchSpec::new("claude", "/repo");
        cleared
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), String::new());
        let spec = spawn_spec(cleared, None, Some("CLAUDE_CONFIG_DIR"), &vars).unwrap();
        assert_eq!(
            spec.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("")
        );
        assert!(!spec.env_remove.iter().any(|key| key == "CLAUDE_CONFIG_DIR"));

        // Non-empty `home_var` in `variables` is forwarded (when UTF-8) instead of relying on
        // process inheritance, and non-UTF-8 values are left to be inherited verbatim.
        let host_vars: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some("/host/user".into()),
            "PI_CODING_AGENT_DIR" => Some("/host/pi".into()),
            _ => None,
        });
        let spec = spawn_spec(
            LaunchSpec::new("pi", "/repo"),
            None,
            Some("PI_CODING_AGENT_DIR"),
            &host_vars,
        )
        .unwrap();
        assert_eq!(spec.env.get("HOME").map(String::as_str), Some("/host/user"));
        assert_eq!(
            spec.env.get("PI_CODING_AGENT_DIR").map(String::as_str),
            Some("/host/pi")
        );
        assert!(
            !spec
                .env_remove
                .iter()
                .any(|key| key == "PI_CODING_AGENT_DIR")
        );

        let non_utf8_home_var: Variables = std::sync::Arc::new(|name| match name {
            "PI_CODING_AGENT_DIR" => Some(std::ffi::OsString::from_vec(vec![0xff])),
            _ => None,
        });
        let spec = spawn_spec(
            LaunchSpec::new("pi", "/repo"),
            None,
            Some("PI_CODING_AGENT_DIR"),
            &non_utf8_home_var,
        )
        .unwrap();
        assert!(!spec.env.contains_key("PI_CODING_AGENT_DIR"));
        assert!(
            !spec
                .env_remove
                .iter()
                .any(|key| key == "PI_CODING_AGENT_DIR")
        );

        // Empty `home_var` in `variables` is removed, and empty or non-UTF-8 `HOME` is skipped.
        let empty_and_non_utf8: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some(std::ffi::OsString::from_vec(vec![0xff])),
            "PI_CODING_AGENT_DIR" => Some("".into()),
            _ => None,
        });
        let spec = spawn_spec(
            LaunchSpec::new("pi", "/repo"),
            None,
            Some("PI_CODING_AGENT_DIR"),
            &empty_and_non_utf8,
        )
        .unwrap();
        assert!(!spec.env.contains_key("HOME"));
        assert!(
            spec.env_remove
                .iter()
                .any(|key| key == "PI_CODING_AGENT_DIR")
        );

        let empty_home: Variables = std::sync::Arc::new(|name| match name {
            "HOME" => Some("".into()),
            _ => None,
        });
        let spec = spawn_spec(LaunchSpec::new("pi", "/repo"), None, None, &empty_home).unwrap();
        assert!(!spec.env.contains_key("HOME"));
    }

    #[test]
    fn a_state_file_is_written_once_and_replaced_when_it_changes() {
        let state = std::env::temp_dir().join(format!("stead-stage-{}", random::uuid().unwrap()));
        let mut file = StateFile {
            relative_path: "pi/stead.ts".into(),
            contents: "one".to_owned(),
        };
        let path = state.join("pi/stead.ts");
        let read = || fs::read_to_string(&path).unwrap();

        stage(&state, &file).unwrap();
        assert_eq!(read(), "one");
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        stage(&state, &file).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), written);
        file.contents = "two".to_owned();
        stage(&state, &file).unwrap();
        assert_eq!(read(), "two");
        let files = fs::read_dir(state.join("pi")).unwrap();
        assert_eq!(files.count(), 1, "it left something behind");

        fs::remove_dir_all(&state).unwrap();
    }

    #[test]
    fn home_files_require_a_home_dir_and_reject_non_normal_paths() {
        let home =
            std::env::temp_dir().join(format!("stead-home-files-{}", random::uuid().unwrap()));
        let mut missing_home = LaunchSpec::new("agy", "/repo");
        missing_home
            .home_files
            .push(HomeFile::utf8("antigravity-cli/settings.json", "{}"));
        let empty_vars = empty_variables();
        assert!(spawn_spec(missing_home, None, None, &empty_vars).is_err());

        for bad in [
            "../escape.json",
            "/abs/settings.json",
            "./settings.json",
            "",
        ] {
            let mut spec = LaunchSpec::new("agy", "/repo");
            spec.home_files.push(HomeFile::utf8(bad, "{}"));
            assert!(
                spawn_spec(spec, Some(&home), None, &empty_vars).is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert!(!home.exists());
    }

    #[test]
    fn home_files_write_with_mode_and_deep_merge_existing_json() {
        let home =
            std::env::temp_dir().join(format!("stead-home-merge-{}", random::uuid().unwrap()));
        let target = home.join("antigravity-cli/settings.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(
            &target,
            r#"{"theme":"dark","auth":{"type":"oauth-personal","keep":true}}"#,
        )
        .unwrap();

        let mut spec = LaunchSpec::new("agy", "/repo");
        spec.home_files.push(
            HomeFile::utf8(
                "antigravity-cli/settings.json",
                r#"{"auth":{"type":"agent-platform"},"gcp":{"project":"p1"}}"#,
            )
            .with_mode(0o600),
        );
        let empty_vars = empty_variables();
        spawn_spec(spec.clone(), Some(&home), None, &empty_vars).unwrap();
        let merged: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(
            merged,
            serde_json::json!({
                "theme": "dark",
                "auth": { "type": "agent-platform", "keep": true },
                "gcp": { "project": "p1" }
            })
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Malformed existing JSON fails instead of clobbering user settings.
        fs::write(&target, "{not json").unwrap();
        assert!(spawn_spec(spec, Some(&home), None, &empty_vars).is_err());

        // Switching auth mode with null merge-patch keys clears stale modelProvider and emptied gcp.
        fs::write(
            &target,
            r#"{"theme":"dark","modelProvider":"gemini","auth":{"type":"gemini-api-key","keep":true},"gcp":{"project":"old","location":"us"}}"#,
        )
        .unwrap();
        let mut switched = LaunchSpec::new("agy", "/repo");
        switched.home_files.push(
            HomeFile::utf8(
                "antigravity-cli/settings.json",
                r#"{"modelProvider":null,"auth":{"type":"oauth-personal"},"gcp":{"project":null,"location":null}}"#,
            )
            .with_mode(0o600),
        );
        spawn_spec(switched.clone(), Some(&home), None, &empty_vars).unwrap();
        let cleared: Value = serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(
            cleared,
            serde_json::json!({
                "theme": "dark",
                "auth": { "type": "oauth-personal", "keep": true }
            })
        );

        // Creating a new file strips nulls cleanly.
        let fresh_home =
            std::env::temp_dir().join(format!("stead-home-fresh-{}", random::uuid().unwrap()));
        spawn_spec(switched.clone(), Some(&fresh_home), None, &empty_vars).unwrap();
        let fresh: Value = serde_json::from_str(
            &fs::read_to_string(fresh_home.join("antigravity-cli/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            fresh,
            serde_json::json!({ "auth": { "type": "oauth-personal" } })
        );

        // Dangling symlink target is written through while preserving the symlink.
        let linked_home =
            std::env::temp_dir().join(format!("stead-home-link-{}", random::uuid().unwrap()));
        let link_path = linked_home.join("antigravity-cli/settings.json");
        let real_target = linked_home.join("real/settings.json");
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real_target, &link_path).unwrap();
        spawn_spec(switched, Some(&linked_home), None, &empty_vars).unwrap();
        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(real_target.exists());

        fs::remove_dir_all(&home).unwrap();
        fs::remove_dir_all(&fresh_home).unwrap();
        fs::remove_dir_all(&linked_home).unwrap();
    }

    #[test]
    fn agy_resume_seeds_unanchored_subagents_and_nested_parents_from_mapping() {
        use std::sync::Arc;

        use stead_harness::{Adapter, Event, EventKind, OutputStream, SubagentScope};
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::{Database, MIGRATIONS};
        use crate::mapper::{self, MappingState};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir =
            std::env::temp_dir().join(format!("stead-agy-resume-seed-{}", random::uuid().unwrap()));
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_agy = bin_dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            stead_protocol::Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(move |name| match name {
                "HOME" => Some("/home/dev".into()),
                "PATH" => Some(bin_dir.clone().into_os_string()),
                _ => None,
            }),
        };
        let profiles = profile_source.current();
        let agy_profile = profiles.find("agy").unwrap();
        let continuation_key = profiles.continuation_key(&agy_profile);
        let thread_id = ThreadId::new("t-agy-seed");
        let parent_id = "00000000-0000-4000-8000-000000000060";
        let child_id = "00000000-0000-4000-8000-000000000062";
        let grandchild_id = "00000000-0000-4000-8000-000000000061";

        let now = stead_protocol::Timestamp::from_unix_millis(10).unwrap();
        let mut mapping = MappingState::new(0);
        for event in [
            Event::new(EventKind::SubagentStarted {
                subagent: SubagentScope::new(child_id),
                call_id: None,
                description: "Child".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            Event {
                scope: Some(SubagentScope::new(child_id)),
                anchor: None,
                kind: EventKind::SubagentStarted {
                    subagent: SubagentScope::new(grandchild_id),
                    call_id: None,
                    description: "Grandchild".to_owned(),
                    agent_type: None,
                    prompt: None,
                },
            },
        ] {
            mapping = mapper::map_event(mapping, &event, || random::ulid(now).unwrap()).state;
        }
        let parent_pairs: Vec<(&str, &str)> = mapping
            .subagent_parents()
            .map(|(child, parent)| (child.as_str(), parent.as_str()))
            .collect();
        assert_eq!(parent_pairs, [(grandchild_id, child_id)]);

        db.write({
            let thread_id = thread_id.clone();
            let mapping = mapping.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/work".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "agy".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                tx.execute(
                    "UPDATE harness_sessions SET native_id = ?2, resumable = 1, continuation_key = ?3 WHERE thread_id = ?1",
                    rusqlite::params![
                        thread_id.as_str(),
                        parent_id,
                        serde_json::to_string(&continuation_key).unwrap()
                    ],
                )?;
                harness_sessions::set_mapping(tx, &thread_id, &mapping)
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);
        let holder_id = HolderId::new("01JFQ0000000000000000000AF").unwrap();
        let holder_socket =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id).socket;
        let prepared = prepare(&context, &thread_id, &holder_id, &holder_socket, None)
            .unwrap()
            .unwrap();
        let HarnessAdapter::Agy(mut adapter) = prepared.built.adapter else {
            panic!("expected Agy adapter");
        };
        assert_eq!(
            adapter.tracked_subagents(),
            vec![
                NativeSessionId::new(grandchild_id),
                NativeSessionId::new(child_id),
            ],
            "unanchored subagents from MappingState must be seeded on resume"
        );

        // Sending `send_message` to the unanchored child right after resume and killing it
        // immediately emits `Stopped` even before any discovery poll runs.
        while adapter.poll_output().is_some() {}
        for line in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": { "resume": {} } },
                    "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                    "authMethods": []
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "send-unanchored",
                        "name": "send_message",
                        "kind": "other",
                        "status": "in_progress",
                        "title": "Send",
                        "rawInput": { "Recipient": child_id, "Message": "Go" }
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "send-unanchored",
                        "status": "completed",
                        "rawOutput": { "output": "Sent." }
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "kill-unanchored",
                        "name": "manage_subagents",
                        "kind": "other",
                        "status": "in_progress",
                        "title": "Kill",
                        "rawInput": { "Action": "kill", "ConversationIds": [child_id] }
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": parent_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "kill-unanchored",
                        "status": "completed",
                        "rawOutput": { "output": "Killed." }
                    }
                }
            }),
        ] {
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        }
        let mut saw_stopped = false;
        while let Some(output) = adapter.poll_output() {
            if let stead_harness::AdapterOutput::Event { event } = output
                && matches!(
                    &event.kind,
                    EventKind::SubagentFinished {
                        subagent,
                        outcome: stead_harness::SubagentOutcome::Stopped,
                        ..
                    } if subagent.as_str() == child_id
                )
            {
                saw_stopped = true;
            }
        }
        assert!(
            saw_stopped,
            "resumed unanchored subagent must emit Stopped when killed after send_message"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_resume_advances_parent_cursor_to_disk_last_step_when_last_anchor_is_none() {
        use std::sync::Arc;

        use stead_harness::{
            Adapter, Event, EventKind, OutputStream, SubagentOutcome, SubagentScope,
        };
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::{Database, MIGRATIONS};
        use crate::mapper::{self, MappingState};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-agy-resume-disk-cursor-{}",
            random::uuid().unwrap()
        ));
        let user_home = dir.join("home");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_agy = bin_dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let parent_id = "00000000-0000-4000-8000-0000000000b0";
        let child_id = "00000000-0000-4000-8000-0000000000b1";
        let agy_data = user_home.join(".gemini").join(stead_harness::agy::DATA_DIR);
        let parent_transcript = agy_data
            .join("brain")
            .join(parent_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        fs::create_dir_all(parent_transcript.parent().unwrap()).unwrap();
        let append_parent = |lines: &[serde_json::Value]| {
            let mut text = fs::read_to_string(&parent_transcript).unwrap_or_default();
            for line in lines {
                text.push_str(&format!("{line}\n"));
            }
            fs::write(&parent_transcript, text).unwrap();
        };

        // Process 1 ran invoke_subagent, send_message, a pre-kill Completed suppressed by
        // Process 1, and manage_subagents(kill) without ever emitting an agent_message_chunk,
        // leaving `harness_sessions.last_anchor == None` and `resumable == 1`.
        append_parent(&[
            serde_json::json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "W", "Prompt": "Go" } }]
            }),
            serde_json::json!({
                "step_index": 1,
                "type": "GENERIC",
                "status": "DONE",
                "content": format!("Started {{\"conversationId\":\"{child_id}\"}} successfully.")
            }),
            serde_json::json!({
                "step_index": 2,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child_id, "Message": "P1" } }]
            }),
            serde_json::json!({
                "step_index": 3,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            serde_json::json!({
                "step_index": 4,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child_id} content=P1 suppressed</SYSTEM_MESSAGE>")
            }),
            serde_json::json!({
                "step_index": 5,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "manage_subagents", "args": { "Action": "kill", "ConversationIds": [child_id] } }]
            }),
            serde_json::json!({
                "step_index": 6,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Killed."
            }),
        ]);

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            stead_protocol::Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new({
                let user_home = user_home.clone();
                move |name| match name {
                    "HOME" => Some(user_home.clone().into_os_string()),
                    "PATH" => Some(bin_dir.clone().into_os_string()),
                    _ => None,
                }
            }),
        };
        let profiles = profile_source.current();
        let agy_profile = profiles.find("agy").unwrap();
        let continuation_key = profiles.continuation_key(&agy_profile);
        let thread_id = ThreadId::new("t-agy-disk-cursor");
        let now = stead_protocol::Timestamp::from_unix_millis(10).unwrap();

        let mut mapping = MappingState::new(0);
        mapping = mapper::map_event(
            mapping,
            &Event::new(EventKind::SubagentStarted {
                subagent: SubagentScope::new(child_id),
                call_id: None,
                description: "W".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            || random::ulid(now).unwrap(),
        )
        .state;
        mapping = mapper::map_event(
            mapping,
            &Event::new(EventKind::SubagentFinished {
                subagent: SubagentScope::new(child_id),
                outcome: SubagentOutcome::Stopped,
                result: None,
            }),
            || random::ulid(now).unwrap(),
        )
        .state;

        db.write({
            let thread_id = thread_id.clone();
            let mapping = mapping.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/work".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "agy".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                tx.execute(
                    "UPDATE harness_sessions SET native_id = ?2, resumable = 1, last_anchor = NULL, continuation_key = ?3 WHERE thread_id = ?1",
                    rusqlite::params![
                        thread_id.as_str(),
                        parent_id,
                        serde_json::to_string(&continuation_key).unwrap()
                    ],
                )?;
                harness_sessions::set_mapping(tx, &thread_id, &mapping)
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);
        let holder_id = HolderId::new("01JFQ0000000000000000000AG").unwrap();
        let holder_socket =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id).socket;
        let prepared = prepare(&context, &thread_id, &holder_id, &holder_socket, None)
            .unwrap()
            .unwrap();
        let HarnessAdapter::Agy(mut adapter) = prepared.built.adapter else {
            panic!("expected Agy adapter");
        };
        while adapter.poll_output().is_some() {}
        for line in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": { "resume": {} } },
                    "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                    "authMethods": []
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }),
        ] {
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        }
        while adapter.poll_output().is_some() {}

        let reader = AgyReader::new(&agy_data);
        // Process 2's first poll must NOT re-emit Process 1's suppressed Completed or read
        // Process 1's historical send_message.
        let initial_poll = adapter.poll_child_work(&reader).unwrap();
        assert!(
            initial_poll.is_empty(),
            "Process 2 must not re-scan Process 1 parent steps: {initial_poll:?}"
        );

        let feed_live_tool = |adapter: &mut stead_harness::agy::AgyAdapter,
                              id: &str,
                              name: &str,
                              input: serde_json::Value,
                              output: &str| {
            for line in [
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": parent_id,
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": id,
                            "name": name,
                            "kind": "other",
                            "status": "in_progress",
                            "title": name,
                            "rawInput": input
                        }
                    }
                }),
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": parent_id,
                        "update": {
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": id,
                            "status": "completed",
                            "rawOutput": { "output": output }
                        }
                    }
                }),
            ] {
                adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
            }
        };

        // Turn 2: send_message(child) completes cleanly on disk.
        feed_live_tool(
            &mut adapter,
            "p2-t2-send",
            "send_message",
            serde_json::json!({ "Recipient": child_id, "Message": "T2" }),
            "Sent.",
        );
        while adapter.poll_output().is_some() {}
        append_parent(&[
            serde_json::json!({
                "step_index": 7,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "tool_calls": [{ "name": "send_message", "args": { "Recipient": child_id, "Message": "T2" } }]
            }),
            serde_json::json!({
                "step_index": 8,
                "type": "GENERIC",
                "status": "DONE",
                "content": "Sent."
            }),
            serde_json::json!({
                "step_index": 9,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={child_id} content=T2 done</SYSTEM_MESSAGE>")
            }),
        ]);
        let t2_polled = adapter.poll_child_work(&reader).unwrap();
        assert!(t2_polled.iter().any(|e| matches!(
            &e.kind,
            EventKind::SubagentFinished { subagent, outcome: SubagentOutcome::Completed, .. }
                if subagent.as_str() == child_id
        )));

        // Turn 3: live send_message(child) followed by live kill([child]) must still pair cleanly
        // (not with Process 1's send_message) and emit Stopped.
        feed_live_tool(
            &mut adapter,
            "p2-t3-send",
            "send_message",
            serde_json::json!({ "Recipient": child_id, "Message": "T3" }),
            "Sent.",
        );
        while adapter.poll_output().is_some() {}
        feed_live_tool(
            &mut adapter,
            "p2-t3-kill",
            "manage_subagents",
            serde_json::json!({ "Action": "kill", "ConversationIds": [child_id] }),
            "Killed.",
        );
        let mut saw_t3_stopped = false;
        while let Some(output) = adapter.poll_output() {
            if let stead_harness::AdapterOutput::Event { event } = output
                && matches!(
                    &event.kind,
                    EventKind::SubagentFinished {
                        subagent,
                        outcome: SubagentOutcome::Stopped,
                        ..
                    } if subagent.as_str() == child_id
                )
            {
                saw_t3_stopped = true;
            }
        }
        assert!(
            saw_t3_stopped,
            "Turn 3 live send_message + kill after resume must emit Stopped"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_resume_floors_child_cursors_to_disk_last_step() {
        use std::sync::Arc;

        use stead_harness::{
            Adapter, Anchor, Event, EventKind, OutputStream, SubagentOutcome, SubagentScope,
        };
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::{Database, MIGRATIONS};
        use crate::mapper::{self, MappingState};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-agy-resume-child-cursor-{}",
            random::uuid().unwrap()
        ));
        let user_home = dir.join("home");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let fake_agy = bin_dir.join("agy");
        fs::write(&fake_agy, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

        let parent_id = "00000000-0000-4000-8000-0000000000c0";
        let child_killed = "00000000-0000-4000-8000-0000000000c1";
        let gc_killed = "00000000-0000-4000-8000-0000000000c2";
        let child_completed = "00000000-0000-4000-8000-0000000000c3";
        let gc_completed = "00000000-0000-4000-8000-0000000000c4";
        let child_log_ahead = "00000000-0000-4000-8000-0000000000c5";

        let agy_data = user_home.join(".gemini").join(stead_harness::agy::DATA_DIR);
        let write_transcript = |conv: &str, lines: &[serde_json::Value]| {
            let path = agy_data
                .join("brain")
                .join(conv)
                .join(".system_generated/logs/transcript_full.jsonl");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            fs::write(path, text).unwrap();
        };
        let append_transcript = |conv: &str, lines: &[serde_json::Value]| {
            let path = agy_data
                .join("brain")
                .join(conv)
                .join(".system_generated/logs/transcript_full.jsonl");
            let mut text = fs::read_to_string(&path).unwrap_or_default();
            for line in lines {
                text.push_str(&format!("{line}\n"));
            }
            fs::write(path, text).unwrap();
        };

        write_transcript(
            parent_id,
            &[serde_json::json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "content": "Start"
            })],
        );
        // Case 1: Process 1 polled step 2 (`SubagentStarted(gc_killed)`, anchor "2" persisted in
        // thread_log), parent killed `child_killed` live (`gc_killed` became Stopped), and
        // `child_killed` flushed pre-kill step 3 (`SubagentFinished(gc_killed, Completed)`) which
        // Process 1 suppressed before exiting (so nothing at anchor 3 is in thread_log).
        write_transcript(
            child_killed,
            &[
                serde_json::json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent_id} content=Go</SYSTEM_MESSAGE>")
                }),
                serde_json::json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GC", "Prompt": "Work" } }]
                }),
                serde_json::json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": format!("Started {{\"conversationId\":\"{gc_killed}\"}} successfully.")
                }),
                serde_json::json!({
                    "step_index": 3,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": format!("<SYSTEM_MESSAGE>[Message] sender={gc_killed} content=Pre-kill stale report</SYSTEM_MESSAGE>")
                }),
            ],
        );
        // Case 2: Process 1 polled step 2 (`SubagentStarted(gc_completed)`, anchor "2" in
        // thread_log) and unsuppressed trailing step 3 (`SubagentFinished(gc_completed, Completed)`,
        // mapped via Patch::SetStatus without persisting anchor "3" in thread_log) and exited.
        write_transcript(
            child_completed,
            &[
                serde_json::json!({
                    "step_index": 0,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent_id} content=Go</SYSTEM_MESSAGE>")
                }),
                serde_json::json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "tool_calls": [{ "name": "invoke_subagent", "args": { "Role": "GC2", "Prompt": "Work" } }]
                }),
                serde_json::json!({
                    "step_index": 2,
                    "type": "GENERIC",
                    "status": "DONE",
                    "content": format!("Started {{\"conversationId\":\"{gc_completed}\"}} successfully.")
                }),
                serde_json::json!({
                    "step_index": 3,
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "content": format!("<SYSTEM_MESSAGE>[Message] sender={gc_completed} content=Already completed</SYSTEM_MESSAGE>")
                }),
            ],
        );
        // Case 3: Numeric max keeps thread_log cursor "10" over a smaller disk step "9" (and
        // verifies missing transcripts for `gc_killed`/`gc_completed` do not fail `prepare`).
        write_transcript(
            child_log_ahead,
            &[serde_json::json!({
                "step_index": 9,
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": format!("<SYSTEM_MESSAGE>[Message] sender={parent_id} content=Hi</SYSTEM_MESSAGE>")
            })],
        );

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            stead_protocol::Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new({
                let user_home = user_home.clone();
                move |name| match name {
                    "HOME" => Some(user_home.clone().into_os_string()),
                    "PATH" => Some(bin_dir.clone().into_os_string()),
                    _ => None,
                }
            }),
        };
        let profiles = profile_source.current();
        let agy_profile = profiles.find("agy").unwrap();
        let continuation_key = profiles.continuation_key(&agy_profile);
        let thread_id = ThreadId::new("t-agy-child-disk-cursor");
        let now = stead_protocol::Timestamp::from_unix_millis(10).unwrap();

        let mut mapping = MappingState::new(0);
        let mut entries = Vec::new();
        for event in [
            Event::new(EventKind::SubagentStarted {
                subagent: SubagentScope::new(child_killed),
                call_id: None,
                description: "ChildKilled".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            Event {
                scope: Some(SubagentScope::new(child_killed)),
                anchor: Some(Anchor::agy_step_index("2")),
                kind: EventKind::SubagentStarted {
                    subagent: SubagentScope::new(gc_killed),
                    call_id: None,
                    description: "GCKilled".to_owned(),
                    agent_type: None,
                    prompt: None,
                },
            },
            Event::new(EventKind::SubagentFinished {
                subagent: SubagentScope::new(gc_killed),
                outcome: SubagentOutcome::Stopped,
                result: None,
            }),
            Event::new(EventKind::SubagentFinished {
                subagent: SubagentScope::new(child_killed),
                outcome: SubagentOutcome::Stopped,
                result: None,
            }),
            Event::new(EventKind::SubagentStarted {
                subagent: SubagentScope::new(child_completed),
                call_id: None,
                description: "ChildCompleted".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            Event {
                scope: Some(SubagentScope::new(child_completed)),
                anchor: Some(Anchor::agy_step_index("2")),
                kind: EventKind::SubagentStarted {
                    subagent: SubagentScope::new(gc_completed),
                    call_id: None,
                    description: "GCCompleted".to_owned(),
                    agent_type: None,
                    prompt: None,
                },
            },
            Event {
                scope: Some(SubagentScope::new(child_completed)),
                anchor: Some(Anchor::agy_step_index("3")),
                kind: EventKind::SubagentFinished {
                    subagent: SubagentScope::new(gc_completed),
                    outcome: SubagentOutcome::Completed,
                    result: Some("Already completed".to_owned()),
                },
            },
            Event::new(EventKind::SubagentStarted {
                subagent: SubagentScope::new(child_log_ahead),
                call_id: None,
                description: "ChildLogAhead".to_owned(),
                agent_type: None,
                prompt: None,
            }),
            Event {
                scope: Some(SubagentScope::new(child_log_ahead)),
                anchor: Some(Anchor::agy_step_index("10")),
                kind: EventKind::AssistantMessageStarted {
                    message_id: stead_harness::MessageId::new("m-ahead"),
                },
            },
        ] {
            let mapped = mapper::map_event(mapping, &event, || random::ulid(now).unwrap());
            mapping = mapped.state;
            entries.extend(mapped.entries);
        }

        db.write({
            let thread_id = thread_id.clone();
            let mapping = mapping.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/work".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "agy".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                tx.execute(
                    "UPDATE harness_sessions SET native_id = ?2, resumable = 1, continuation_key = ?3 WHERE thread_id = ?1",
                    rusqlite::params![
                        thread_id.as_str(),
                        parent_id,
                        serde_json::to_string(&continuation_key).unwrap()
                    ],
                )?;
                for entry in entries {
                    thread_log::append(
                        tx,
                        &thread_id,
                        thread_log::NewEntry {
                            timestamp: now,
                            turn_id: entry.turn_id,
                            body: entry.body,
                        },
                    )?;
                }
                harness_sessions::set_mapping(tx, &thread_id, &mapping)
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);
        let holder_id = HolderId::new("01JFQ0000000000000000000AH").unwrap();
        let holder_socket =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id).socket;
        let prepared = prepare(&context, &thread_id, &holder_id, &holder_socket, None)
            .unwrap()
            .unwrap();
        let HarnessAdapter::Agy(mut adapter) = prepared.built.adapter else {
            panic!("expected Agy adapter");
        };
        assert_eq!(
            adapter.subagent_cursor(&NativeSessionId::new(child_killed)),
            Some(&Anchor::agy_step_index("3")),
            "suppressed pre-kill child step must advance child cursor to disk last step"
        );
        assert_eq!(
            adapter.subagent_cursor(&NativeSessionId::new(child_completed)),
            Some(&Anchor::agy_step_index("3")),
            "trailing unanchored SubagentFinished must advance child cursor to disk last step"
        );
        assert_eq!(
            adapter.subagent_cursor(&NativeSessionId::new(child_log_ahead)),
            Some(&Anchor::agy_step_index("10")),
            "numeric max must keep higher thread_log cursor over smaller disk step"
        );
        assert_eq!(
            adapter.subagent_cursor(&NativeSessionId::new(gc_killed)),
            None,
            "missing transcript child remains unanchored"
        );

        while adapter.poll_output().is_some() {}
        for line in [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": { "resume": {} } },
                    "agentInfo": { "name": "Antigravity ACP Server", "version": "1.6.4" },
                    "authMethods": []
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }),
        ] {
            adapter.feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        }
        while adapter.poll_output().is_some() {}

        let reader = AgyReader::new(&agy_data);
        // Process 2's first poll must NOT re-emit gc_killed's suppressed pre-kill Completed
        // or gc_completed's trailing unanchored Completed. child_log_ahead's cursor (10) is past
        // its last step on disk (9), which the reader rejects as AnchorNotFound, so append the
        // already recorded step 10 before polling.
        append_transcript(
            child_log_ahead,
            &[serde_json::json!({
                "step_index": 10,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Already recorded"
            })],
        );
        let initial_poll = adapter.poll_child_work(&reader).unwrap();
        assert!(
            initial_poll.is_empty(),
            "Process 2 must not re-emit suppressed pre-kill or trailing unanchored child SubagentFinished: {initial_poll:?}"
        );

        // New work written to `child_completed` after resume is still polled normally.
        append_transcript(
            child_completed,
            &[serde_json::json!({
                "step_index": 4,
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Fresh Process 2 reply"
            })],
        );
        let resumed_poll = adapter.poll_child_work(&reader).unwrap();
        assert!(
            resumed_poll.iter().any(|event| {
                event.scope == Some(SubagentScope::new(child_completed))
                    && matches!(
                        &event.kind,
                        EventKind::AssistantTextDelta { delta, .. }
                            if delta == "Fresh Process 2 reply"
                    )
            }),
            "new post-resume child steps must still be polled: {resumed_poll:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_still_at_fork_tip_rejects_in_place_rewind_and_unresumable_parent() {
        use std::collections::BTreeMap;

        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadParent, ThreadState};
        use stead_protocol::thread_log::{
            EntryBody, Item, ItemId, ItemKind, Origin, Patch, RewindId, ThreadId, TurnCause,
            TurnId, TurnOutcome,
        };

        use crate::database::thread_log::NewEntry;
        use crate::database::{Database, MIGRATIONS, harness_sessions, thread_log, threads};
        use crate::mapper::SessionUpdate;

        let dir = std::env::temp_dir().join(format!(
            "stead-launch-fork-tip-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let parent_id = ThreadId::new("parent-1");
        let fork_id = ThreadId::new("fork-1");
        let parent_native = NativeSessionId::new("acp-parent-1");
        let turn2_asst_id = ItemId::new("t2-asst");

        let make_thread = |id: ThreadId, parent: Option<Box<ThreadParent>>| Thread {
            id,
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent,
        };
        let parent_thread = make_thread(parent_id.clone(), None);
        let fork_thread = make_thread(
            fork_id.clone(),
            Some(Box::new(ThreadParent::Fork {
                thread_id: parent_id.clone(),
                item_id: turn2_asst_id.clone(),
            })),
        );

        db.write({
            let parent_id = parent_id.clone();
            let parent_native = parent_native.clone();
            let turn2_asst_id = turn2_asst_id.clone();
            let fork_thread = fork_thread.clone();
            move |tx| {
                threads::create(tx, &parent_thread, now)?;
                harness_sessions::create_first(tx, &parent_id)?;
                harness_sessions::report(
                    tx,
                    &parent_id,
                    &SessionUpdate {
                        native_session_id: parent_native,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                let mut append_turn =
                    |prefix: &str, turn: &str, asst_id: ItemId| -> rusqlite::Result<()> {
                        let tid = Some(TurnId::new(turn));
                        for (id, kind) in [
                            (
                                ItemId::new(format!("{prefix}-u")),
                                ItemKind::UserMessage {
                                    text: prefix.to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            ),
                            (
                                ItemId::new(format!("{prefix}-ts")),
                                ItemKind::TurnStarted {
                                    cause: TurnCause::Message,
                                },
                            ),
                            (
                                asst_id,
                                ItemKind::AssistantMessage {
                                    text: format!("reply {prefix}"),
                                },
                            ),
                            (
                                ItemId::new(format!("{prefix}-tf")),
                                ItemKind::TurnFinished {
                                    outcome: TurnOutcome::Completed,
                                },
                            ),
                        ] {
                            thread_log::append(
                                tx,
                                &parent_id,
                                NewEntry {
                                    timestamp: now,
                                    turn_id: tid.clone(),
                                    body: EntryBody::Create {
                                        item: Item {
                                            id,
                                            turn_id: None,
                                            scope: None,
                                            session_index: 0,
                                            anchor: None,
                                            origin: Origin::Live,
                                            rewound_by: None,
                                            resolution: None,
                                            kind,
                                        },
                                    },
                                },
                            )?;
                        }
                        Ok(())
                    };
                append_turn("t1", "turn-1", ItemId::new("t1-asst"))?;
                append_turn("t2", "turn-2", turn2_asst_id)?;
                threads::create(tx, &fork_thread, now)?;
                Ok(())
            }
        })
        .unwrap();

        // Unresumable parent session must return false.
        let before_resumable = db
            .read(|conn| parent_still_at_fork_tip(conn, &fork_thread, &parent_native))
            .unwrap();
        assert!(!before_resumable);

        // Once resumable and untouched at Turn 2's AssistantMessage, tip check succeeds.
        db.write({
            let parent_id = parent_id.clone();
            move |tx| harness_sessions::set_resumable(tx, &parent_id)
        })
        .unwrap();
        assert!(
            db.read(|conn| parent_still_at_fork_tip(conn, &fork_thread, &parent_native))
                .unwrap()
        );
        assert!(
            !db.read(|conn| {
                parent_still_at_fork_tip(conn, &fork_thread, &NativeSessionId::new("other"))
            })
            .unwrap()
        );

        // Simulating an in-place ACP v2 rewind leaves `pending_rewind == None` but marks Turn 2
        // rewound; `parent_still_at_fork_tip` must reject native fork so Fork falls back to Handoff.
        db.write({
            let parent_id = parent_id.clone();
            let turn2_asst_id = turn2_asst_id.clone();
            move |tx| {
                thread_log::append(
                    tx,
                    &parent_id,
                    NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: turn2_asst_id,
                            patch: Patch::MarkRewound {
                                rewind_id: RewindId::new("rw-in-place"),
                            },
                        },
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();
        assert!(
            !db.read(|conn| parent_still_at_fork_tip(conn, &fork_thread, &parent_native))
                .unwrap()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_still_at_fork_tip_rejects_rewound_session_markers() {
        use std::collections::BTreeMap;

        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadParent, ThreadState};
        use stead_protocol::thread_log::{
            EntryBody, Item, ItemId, ItemKind, NoticeLevel, Origin, Patch, RewindId, ThreadId,
            TurnCause, TurnId, TurnOutcome,
        };

        use crate::database::thread_log::NewEntry;
        use crate::database::{Database, MIGRATIONS, harness_sessions, thread_log, threads};
        use crate::mapper::SessionUpdate;

        #[derive(Clone, Copy)]
        struct LogWriter {
            now: Timestamp,
        }

        impl LogWriter {
            fn item(
                self,
                tx: &mut crate::database::WriteTx<'_>,
                thread_id: &ThreadId,
                session_index: u32,
                turn: Option<&str>,
                id: &str,
                kind: ItemKind,
            ) -> rusqlite::Result<ItemId> {
                let item_id = ItemId::new(id);
                thread_log::append(
                    tx,
                    thread_id,
                    NewEntry {
                        timestamp: self.now,
                        turn_id: turn.map(TurnId::new),
                        body: EntryBody::Create {
                            item: Item {
                                id: item_id.clone(),
                                turn_id: None,
                                scope: None,
                                session_index,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind,
                            },
                        },
                    },
                )?;
                Ok(item_id)
            }

            fn turn(
                self,
                tx: &mut crate::database::WriteTx<'_>,
                thread_id: &ThreadId,
                session_index: u32,
                prefix: &str,
                turn: &str,
                rewound_by: Option<&str>,
            ) -> rusqlite::Result<()> {
                for (suffix, kind) in [
                    (
                        "u",
                        ItemKind::UserMessage {
                            text: prefix.to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    ),
                    (
                        "ts",
                        ItemKind::TurnStarted {
                            cause: TurnCause::Message,
                        },
                    ),
                    (
                        "a",
                        ItemKind::AssistantMessage {
                            text: format!("reply {prefix}"),
                        },
                    ),
                    (
                        "tf",
                        ItemKind::TurnFinished {
                            outcome: TurnOutcome::Completed,
                        },
                    ),
                ] {
                    let item_id = self.item(
                        tx,
                        thread_id,
                        session_index,
                        Some(turn),
                        &format!("{prefix}-{suffix}"),
                        kind,
                    )?;
                    if let Some(rewind_id) = rewound_by {
                        thread_log::append(
                            tx,
                            thread_id,
                            NewEntry {
                                timestamp: self.now,
                                turn_id: None,
                                body: EntryBody::Patch {
                                    item_id,
                                    patch: Patch::MarkRewound {
                                        rewind_id: RewindId::new(rewind_id),
                                    },
                                },
                            },
                        )?;
                    }
                }
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "stead-launch-fork-rewound-markers-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let writer = LogWriter { now };

        let make_thread = |id: &str, parent: Option<Box<ThreadParent>>| Thread {
            id: ThreadId::new(id),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent,
        };
        let fork_at = |fork_id: &str, parent_id: &str, item_id: &str| {
            make_thread(
                fork_id,
                Some(Box::new(ThreadParent::Fork {
                    thread_id: ThreadId::new(parent_id),
                    item_id: ItemId::new(item_id),
                })),
            )
        };

        let same_native = NativeSessionId::new("sess-same-0");
        let cross_s0 = NativeSessionId::new("sess-cross-0");
        let cross_s1 = NativeSessionId::new("sess-cross-1");
        let full_native = NativeSessionId::new("sess-full-0");

        db.write({
            let same_native = same_native.clone();
            let cross_s0 = cross_s0.clone();
            let cross_s1 = cross_s1.clone();
            let full_native = full_native.clone();
            move |tx| {
                // 1. Same-session rewind on resumable Session 0 + trailing `Rewind` and `Notice`.
                let p_same = make_thread("parent-same", None);
                threads::create(tx, &p_same, now)?;
                harness_sessions::create_first(tx, &p_same.id)?;
                harness_sessions::report(
                    tx,
                    &p_same.id,
                    &SessionUpdate {
                        native_session_id: same_native,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, &p_same.id)?;
                writer.turn(tx, &p_same.id, 0, "t1", "turn-1", None)?;
                writer.turn(tx, &p_same.id, 0, "t2", "turn-2", Some("rw-same"))?;
                writer.item(
                    tx,
                    &p_same.id,
                    0,
                    None,
                    "rw-same-marker",
                    ItemKind::Rewind {
                        rewind_id: RewindId::new("rw-same"),
                        target_item_id: ItemId::new("t1-tf"),
                    },
                )?;
                writer.item(
                    tx,
                    &p_same.id,
                    0,
                    None,
                    "rw-same-notice",
                    ItemKind::Notice {
                        level: NoticeLevel::Error,
                        text: "rewind refused".to_owned(),
                    },
                )?;

                // 2. Cross-session rewind from resumable Session 1 back to Session 0 + `Rewind`
                //    marker written on Session 1.
                let p_cross = make_thread("parent-cross", None);
                threads::create(tx, &p_cross, now)?;
                harness_sessions::create_first(tx, &p_cross.id)?;
                harness_sessions::report(
                    tx,
                    &p_cross.id,
                    &SessionUpdate {
                        native_session_id: cross_s0,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, &p_cross.id)?;
                writer.turn(tx, &p_cross.id, 0, "t1", "turn-1", None)?;
                harness_sessions::follow(tx, &p_cross.id, &cross_s1, true)?;
                writer.turn(tx, &p_cross.id, 1, "t2", "turn-2", Some("rw-cross"))?;
                writer.item(
                    tx,
                    &p_cross.id,
                    1,
                    None,
                    "rw-cross-marker",
                    ItemKind::Rewind {
                        rewind_id: RewindId::new("rw-cross"),
                        target_item_id: ItemId::new("t1-tf"),
                    },
                )?;

                // 3. Full-session rewind on resumable Session 0 back to pre-Turn `Notice`.
                let p_full = make_thread("parent-full", None);
                threads::create(tx, &p_full, now)?;
                harness_sessions::create_first(tx, &p_full.id)?;
                harness_sessions::report(
                    tx,
                    &p_full.id,
                    &SessionUpdate {
                        native_session_id: full_native,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, &p_full.id)?;
                writer.item(
                    tx,
                    &p_full.id,
                    0,
                    None,
                    "pre-notice",
                    ItemKind::Notice {
                        level: NoticeLevel::Info,
                        text: "warning".to_owned(),
                    },
                )?;
                writer.turn(tx, &p_full.id, 0, "t1", "turn-1", Some("rw-full"))?;
                writer.item(
                    tx,
                    &p_full.id,
                    0,
                    None,
                    "rw-full-marker",
                    ItemKind::Rewind {
                        rewind_id: RewindId::new("rw-full"),
                        target_item_id: ItemId::new("pre-notice"),
                    },
                )?;

                Ok(())
            }
        })
        .unwrap();

        let same_rw_fork = fork_at("f-same-rw", "parent-same", "rw-same-marker");
        let same_notice_fork = fork_at("f-same-notice", "parent-same", "rw-same-notice");
        let cross_rw_fork = fork_at("f-cross-rw", "parent-cross", "rw-cross-marker");
        let full_rw_fork = fork_at("f-full-rw", "parent-full", "rw-full-marker");

        assert!(
            !db.read(|conn| parent_still_at_fork_tip(conn, &same_rw_fork, &same_native))
                .unwrap(),
            "same-session rewind marker must not count as parent fork tip"
        );
        assert!(
            !db.read(|conn| parent_still_at_fork_tip(conn, &same_notice_fork, &same_native))
                .unwrap(),
            "post-rewind Notice must not count as parent fork tip"
        );
        assert!(
            !db.read(|conn| parent_still_at_fork_tip(conn, &cross_rw_fork, &cross_s1))
                .unwrap(),
            "cross-session rewind marker on Session 1 must not count as parent fork tip"
        );
        assert!(
            !db.read(|conn| parent_still_at_fork_tip(conn, &full_rw_fork, &full_native))
                .unwrap(),
            "full-session rewind marker must not count as parent fork tip"
        );

        // Once a subsequent completed kept Turn 3 finishes on an in-place-rewound Session 0,
        // whole-session fork at Turn 3's AssistantMessage is allowed.
        db.write(move |tx| writer.turn(tx, &ThreadId::new("parent-same"), 0, "t3", "turn-3", None))
            .unwrap();
        let same_t3_fork = fork_at("f-same-t3", "parent-same", "t3-a");
        assert!(
            db.read(|conn| parent_still_at_fork_tip(conn, &same_t3_fork, &same_native))
                .unwrap(),
            "completed kept Turn after in-place rewind is at parent fork tip"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_classifies_recovery_handoff_on_resumable_native_fork_as_recovery_not_fork() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadParent, ThreadState};
        use stead_protocol::thread_log::{
            EntryBody, HandoffReason, Item, ItemId, ItemKind, Origin, ThreadId, TurnId,
        };

        use crate::database::thread_log::NewEntry;
        use crate::database::{Database, MIGRATIONS, harness_sessions, thread_log, threads};
        use crate::mapper::SessionUpdate;
        use crate::profile::{ContinuationKey, ProfileSource};
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-launch-fork-recovery-{}",
            crate::random::uuid().unwrap()
        ));
        let new_home = dir.join("claude-new");
        let old_home = dir.join("claude-old");
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.claude]\nharness = \"claude\"\nhome = \"{}\"\n",
                new_home.display()
            ),
        )
        .unwrap();

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let now = Timestamp::from_unix_millis(10).unwrap();
        let old_key = ContinuationKey {
            harness: "claude".to_owned(),
            home_dir: old_home,
        };

        let make_fork = move |tx: &mut crate::database::WriteTx<'_>,
                              id: &ThreadId,
                              resumable: bool|
              -> rusqlite::Result<()> {
            threads::create(
                tx,
                &Thread {
                    id: id.clone(),
                    project_id: None,
                    cwd: "/".to_owned(),
                    title: None,
                    state: ThreadState::Idle,
                    profile: "claude".to_owned(),
                    model: None,
                    effort: None,
                    model_options: BTreeMap::new(),
                    access_level: AccessLevel::FullAccess,
                    plan_mode: false,
                    parent: Some(Box::new(ThreadParent::Fork {
                        thread_id: ThreadId::new("parent-1"),
                        item_id: ItemId::new("p-a1"),
                    })),
                },
                now,
            )?;
            harness_sessions::create_first_fork(
                tx,
                id,
                SessionStart::Fork {
                    parent_session_id: NativeSessionId::new("claude-parent-1"),
                    at: Some(Anchor::claude_uuid("u-parent-1")),
                },
                Some(&old_key),
                None,
            )?;
            if resumable {
                harness_sessions::report(
                    tx,
                    id,
                    &SessionUpdate {
                        native_session_id: NativeSessionId::new("claude-fork-saved"),
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, id)?;
            }
            thread_log::append(
                tx,
                id,
                NewEntry {
                    timestamp: now,
                    turn_id: Some(TurnId::new("turn-1")),
                    body: EntryBody::Create {
                        item: Item {
                            id: ItemId::new("u1"),
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: None,
                            origin: Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::UserMessage {
                                text: "Hello".to_owned(),
                                attachments: Vec::new(),
                                withdrawn: false,
                                sender: None,
                            },
                        },
                    },
                },
            )?;
            Ok(())
        };

        let resumable_fork_id = ThreadId::new("fork-resumable");
        let unresumable_fork_id = ThreadId::new("fork-unresumable");
        db.write({
            let r = resumable_fork_id.clone();
            let u = unresumable_fork_id.clone();
            move |tx| {
                make_fork(tx, &r, true)?;
                make_fork(tx, &u, false)?;
                Ok(())
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);

        // 1. Resumable native Fork whose home changed must get a Recovery Handoff from session 0.
        let holder_1 = HolderId::new("01JFQ0000000000000000000R1").unwrap();
        let socket_1 =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_1).socket;
        let _ = prepare(&context, &resumable_fork_id, &holder_1, &socket_1, None).unwrap();
        let (session_r, items_r) = context
            .database
            .read(|conn| {
                Ok((
                    harness_sessions::current(conn, &resumable_fork_id)?,
                    thread_log::snapshot(conn, &resumable_fork_id)?.unwrap().1,
                ))
            })
            .unwrap();
        assert_eq!(session_r.index, 1);
        assert_eq!(
            session_r.start,
            Some(SessionStart::Handoff {
                reason: HandoffReason::Recovery,
            })
        );
        assert!(items_r.as_slice().iter().any(|item| matches!(
            item.kind,
            ItemKind::Handoff {
                from_session_index: Some(0),
                to_session_index: 1,
                reason: HandoffReason::Recovery,
                ..
            }
        )));

        // 2. Unresumable native Fork whose home changed still gets a Fork fallback Handoff.
        let holder_2 = HolderId::new("01JFQ0000000000000000000R2").unwrap();
        let socket_2 =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_2).socket;
        let _ = prepare(&context, &unresumable_fork_id, &holder_2, &socket_2, None).unwrap();
        let (session_u, items_u) = context
            .database
            .read(|conn| {
                Ok((
                    harness_sessions::current(conn, &unresumable_fork_id)?,
                    thread_log::snapshot(conn, &unresumable_fork_id)?.unwrap().1,
                ))
            })
            .unwrap();
        assert_eq!(session_u.index, 1);
        assert_eq!(
            session_u.start,
            Some(SessionStart::Handoff {
                reason: HandoffReason::Fork,
            })
        );
        assert!(items_u.as_slice().iter().any(|item| matches!(
            item.kind,
            ItemKind::Handoff {
                from_session_index: None,
                to_session_index: 1,
                reason: HandoffReason::Fork,
                ..
            }
        )));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wants_process_and_launch_claim_abort_when_archived_during_prepare_window() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::{Database, MIGRATIONS, harness_sessions, holders, outbox, threads};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;
        use crate::threads::lifecycle;

        let dir = std::env::temp_dir().join(format!(
            "stead-launch-archive-race-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake_binary = dir.join("fake-claude");
        fs::write(&fake_binary, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&fake_binary, fs::Permissions::from_mode(0o755)).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.claude]\nharness = \"claude\"\nbinary_path = \"{}\"\nhome = \"{}\"\n",
                fake_binary.display(),
                dir.join("claude-home").display()
            ),
        )
        .unwrap();

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let now = Timestamp::from_unix_millis(10_000).unwrap();
        let thread_id = ThreadId::new("thread-archive-race");

        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                outbox::push(
                    tx,
                    &thread_id,
                    &Command::prompt_text(CommandId::new("cmd-1"), "hello"),
                )
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);

        assert!(
            context
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );
        assert!(
            !context
                .database
                .read(|c| outbox::wants_process(c, &ThreadId::new("missing-thread")))
                .unwrap(),
            "wants_process must return false without error for missing/deleted Threads"
        );

        let build_pending_claim = |prepared: Prepared, holder_id: HolderId| {
            let paths =
                HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id);
            let Prepared {
                built:
                    Built {
                        adapter,
                        opening: bodies,
                        launched_with,
                        stead_mcp,
                        session_instructions_fingerprint,
                        process_instructions_fingerprint,
                        ..
                    },
                native_id,
                continuation_key,
                runs_with,
                awaits_options,
                expected_session,
                ..
            } = prepared;
            let mut process = Process::new(holder_id.clone(), paths.socket.clone(), adapter, 0);
            let changes = bodies.clone();
            let opening_cmds = bodies
                .into_iter()
                .enumerate()
                .map(|(i, body)| Command::new(CommandId::new(format!("open-{i}")), body))
                .collect();
            let opening = process.digest(Vec::new(), opening_cmds, now, None).unwrap();
            PendingClaim {
                holder: Holder {
                    id: holder_id.clone(),
                    kind: HolderKind::Pipe,
                    owner: HolderOwner::Thread(thread_id.clone()),
                    paths,
                    pid: None,
                    protocol_version: None,
                    state: HolderState::Spawning,
                    cursor: 0,
                },
                expected_session,
                expected_project_trust: None,
                native_id,
                continuation_key,
                session_process: SessionProcess {
                    holder_id,
                    adapter_state: opening.adapter_state,
                    runs_with: Some(runs_with),
                    stale: false,
                    replace_now: false,
                },
                launched_with,
                awaits_options,
                changes,
                opening_inputs: opening.inputs,
                opening_events: opening.events,
                opening_saves_session: opening.saves_session,
                stead_mcp,
                session_instructions_fingerprint,
                process_instructions_fingerprint,
            }
        };

        // 1. Prepare succeeds while the Thread is active and has a Prompt in outbox.
        let holder_1 = HolderId::new("01JFQ0000000000000000000A1").unwrap();
        let socket_1 =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_1).socket;
        let prepared = prepare(&context, &thread_id, &holder_1, &socket_1, None)
            .unwrap()
            .expect("prepare succeeds on active Thread");

        // 2. Concurrent `ThreadArchive` commits before the claim write transaction: `stop::end_all`
        //    clears `outbox` and synchronously runs `settle_stopped`, resetting `stopping = false`
        //    without changing `expected_session` fields.
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| lifecycle::archive(tx, &thread_id, &profiles, now)
            })
            .unwrap();
        assert!(
            context
                .database
                .read(|c| threads::is_archived(c, &thread_id))
                .unwrap()
        );
        assert!(
            !context
                .database
                .read(|c| harness_sessions::mapping(c, &thread_id))
                .unwrap()
                .is_stopping(),
            "settle_stopped already cleared mapping.stopping before claim runs"
        );
        assert!(
            !context
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );

        // 3. Claim transaction must abort rather than inserting a holder / starting a process.
        let claim = build_pending_claim(prepared, holder_1);
        let claimed = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| claim_slot(tx, &thread_id, claim, &profiles, now)
            })
            .unwrap();
        assert_eq!(claimed, Claim::Aborted);
        assert!(
            context
                .database
                .read(|c| holders::of_thread(c, &thread_id))
                .unwrap()
                .is_empty()
        );
        assert!(
            context
                .database
                .read(|c| harness_sessions::current(c, &thread_id))
                .unwrap()
                .process
                .is_none()
        );

        // 4. Even with a stray command in `outbox` on the archived Thread, `wants_process` is
        //    false, `claim_slot` aborts, and `launch::launch` returns `Ok(None)` without spawning.
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                move |tx| {
                    outbox::push(
                        tx,
                        &thread_id,
                        &Command::prompt_text(CommandId::new("cmd-stray"), "stale"),
                    )
                }
            })
            .unwrap();
        assert!(
            !context
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap(),
            "wants_process must return false on an archived Thread even with outbox rows"
        );
        let holder_2 = HolderId::new("01JFQ0000000000000000000A2").unwrap();
        let socket_2 =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_2).socket;
        let prepared_2 = prepare(&context, &thread_id, &holder_2, &socket_2, None)
            .unwrap()
            .expect("prepare builds spec");
        let claim_2 = build_pending_claim(prepared_2, holder_2);
        let claimed_2 = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| claim_slot(tx, &thread_id, claim_2, &profiles, now)
            })
            .unwrap();
        assert_eq!(claimed_2, Claim::Aborted);
        assert!(launch(&context, &thread_id).unwrap().is_none());
        assert!(
            context
                .database
                .read(|c| holders::of_thread(c, &thread_id))
                .unwrap()
                .is_empty()
        );

        // 5. On an active Thread whose outbox was cleared during `prepare` (e.g. withdrawn prompt
        //    or archive + unarchive without a new message), `claim_slot` also aborts.
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| {
                    lifecycle::unarchive(tx, &thread_id, &profiles, now)?;
                    outbox::clear(tx, &thread_id)
                }
            })
            .unwrap();
        assert!(
            !context
                .database
                .read(|c| outbox::wants_process(c, &thread_id))
                .unwrap()
        );
        let holder_3 = HolderId::new("01JFQ0000000000000000000A3").unwrap();
        let socket_3 =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_3).socket;
        let prepared_3 = prepare(&context, &thread_id, &holder_3, &socket_3, None)
            .unwrap()
            .expect("prepare builds spec");
        let claim_3 = build_pending_claim(prepared_3, holder_3);
        let claimed_3 = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| claim_slot(tx, &thread_id, claim_3, &profiles, now)
            })
            .unwrap();
        assert_eq!(claimed_3, Claim::Aborted);
        assert!(
            context
                .database
                .read(|c| holders::of_thread(c, &thread_id))
                .unwrap()
                .is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_claim_retries_when_thread_switches_from_non_pi_to_pi_during_prepare_window() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadOptions, ThreadState};

        use crate::database::{Database, MIGRATIONS, harness_sessions, outbox, threads};
        use crate::profile::ProfileSource;
        use crate::project_trust::{LaunchTrust, ensure_launch_trust};
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;
        use crate::threads as daemon_threads;

        let dir = std::env::temp_dir().join(format!(
            "stead-launch-trust-profile-race-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake_claude = dir.join("fake-claude");
        let fake_pi = dir.join("fake-pi");
        for bin in [&fake_claude, &fake_pi] {
            fs::write(bin, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.claude]\nharness = \"claude\"\nbinary_path = \"{}\"\nhome = \"{}\"\n\n\
                 [profiles.pi]\nharness = \"pi\"\nbinary_path = \"{}\"\nhome = \"{}\"\n",
                fake_claude.display(),
                dir.join("claude-home").display(),
                fake_pi.display(),
                dir.join("pi-home").display(),
            ),
        )
        .unwrap();

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let now = Timestamp::from_unix_millis(10_000).unwrap();
        let thread_id = ThreadId::new("thread-profile-race");

        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                outbox::push(
                    tx,
                    &thread_id,
                    &Command::prompt_text(CommandId::new("cmd-1"), "hello"),
                )
            }
        })
        .unwrap();

        let paths = crate::paths::Paths {
            runtime: dir.clone(),
            data: dir.clone(),
            state: dir.clone(),
            config: dir.clone(),
        };
        let lock = crate::lock::InstanceLock::acquire(&dir.join("steady.lock")).unwrap();
        let context = Context::for_test(db, profile_source, paths, lock, now);

        // 1. Trust check runs while Thread is on `claude` -> Ready with `is_pi: false` snapshot.
        let LaunchTrust::Ready {
            project_trust,
            snapshot,
        } = ensure_launch_trust(&context, &thread_id).unwrap()
        else {
            panic!("expected Ready for claude");
        };
        assert_eq!(project_trust, None);
        assert!(!snapshot.is_pi);

        // 2. Concurrent `ThreadSetOptions` switches the Thread to `pi` before `prepare`/`claim_slot`.
        context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| {
                    daemon_threads::set_options(
                        tx,
                        &thread_id,
                        ThreadOptions {
                            profile: Some("pi".to_owned()),
                            ..ThreadOptions::default()
                        },
                        None,
                        &profiles,
                        now,
                    )
                }
            })
            .unwrap();

        // 3. `prepare` now sees `pi` (with stale `project_trust: None`), so `claim_slot` MUST
        //    return `Claim::Retry` rather than launching `pi` without a pi trust check.
        let holder_id = HolderId::new("01JFQ0000000000000000000B1").unwrap();
        let holder_paths =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id);
        let prepared = prepare(&context, &thread_id, &holder_id, &holder_paths.socket, None)
            .unwrap()
            .expect("prepare succeeds");
        let Prepared {
            built:
                Built {
                    adapter,
                    opening: bodies,
                    launched_with,
                    stead_mcp,
                    session_instructions_fingerprint,
                    process_instructions_fingerprint,
                    ..
                },
            native_id,
            continuation_key,
            runs_with,
            awaits_options,
            expected_session,
            ..
        } = prepared;
        let mut process = Process::new(holder_id.clone(), holder_paths.socket.clone(), adapter, 0);
        let changes = bodies.clone();
        let opening_cmds = bodies
            .into_iter()
            .enumerate()
            .map(|(i, body)| Command::new(CommandId::new(format!("open-{i}")), body))
            .collect();
        let opening = process.digest(Vec::new(), opening_cmds, now, None).unwrap();
        let claim = PendingClaim {
            holder: Holder {
                id: holder_id.clone(),
                kind: HolderKind::Pipe,
                owner: HolderOwner::Thread(thread_id.clone()),
                paths: holder_paths,
                pid: None,
                protocol_version: None,
                state: HolderState::Spawning,
                cursor: 0,
            },
            expected_session,
            expected_project_trust: Some(snapshot),
            native_id,
            continuation_key,
            session_process: SessionProcess {
                holder_id,
                adapter_state: opening.adapter_state,
                runs_with: Some(runs_with),
                stale: false,
                replace_now: false,
            },
            launched_with,
            awaits_options,
            changes,
            opening_inputs: opening.inputs,
            opening_events: opening.events,
            opening_saves_session: opening.saves_session,
            stead_mcp,
            session_instructions_fingerprint,
            process_instructions_fingerprint,
        };
        let claimed = context
            .database
            .write({
                let thread_id = thread_id.clone();
                let profiles = context.profiles.current();
                move |tx| claim_slot(tx, &thread_id, claim, &profiles, now)
            })
            .unwrap();
        assert_eq!(claimed, Claim::Retry);

        let _ = fs::remove_dir_all(&dir);
    }
}
