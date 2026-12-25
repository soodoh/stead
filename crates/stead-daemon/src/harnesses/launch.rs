//! Launching a Thread's Harness in a holder.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use stead_harness::catalogue::Harness;
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession, StateFile};
use stead_harness::{
    Anchor, Capability, Command, CommandBody, CommandId, LaunchError, LaunchSpec, NativeSessionId,
};
use stead_holder::client::{HolderSpawnRequest, SpawnSpec, spawn_detached};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::thread_log::{HandoffReason, ThreadId};

use super::adapter::{self, HarnessAdapter};
use super::replacement::RunsWith;
use super::runner::{Error, Process};
use super::{Context, ingest};
use crate::database::harness_sessions::{self, HarnessSession, SessionProcess, SessionStart};
use crate::database::holders::{self, Holder, HolderKind, HolderState};
use crate::database::{outbox, thread_log, threads, untested_notices};
use crate::profile::{ContinuationKey, Profiles};
use crate::{handoff, random};

/// How many times `launch` immediately re-prepares when concurrent catch-up or a Handoff changes
/// the current session between `prepare` and claiming the process slot.
const MAX_PREPARE_RETRIES: usize = 4;

/// Whether the launch transaction claimed the process slot for the prepared session.
enum Claim {
    Claimed,
    Aborted,
    Retry,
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
        let now = (context.clock)();
        let holder_id = HolderId::new(random::ulid(now)?.to_string())?;
        let paths =
            HolderPaths::from_dirs(&context.paths.runtime, &context.paths.state, &holder_id);
        let Prepared {
            adapter,
            spawn,
            native_id,
            continuation_key,
            runs_with,
            opening: bodies,
            profile_slug,
            harness,
            expected_session,
        } = match prepare(context, thread_id, &holder_id)? {
            Ok(prepared) => prepared,
            Err(problem) => return give_up(context, thread_id, None, &*problem),
        };
        let tested_versions = adapter.tested_versions();
        let mut process = Process::new(holder_id.clone(), paths.socket.clone(), adapter, 0);

        // What the adapter opens with is in the outbox before the holder exists, so whichever
        // Steady connects to the holder sends it.
        let mut opening = Vec::new();
        let mut expected_plan_mode = None;
        let mut expected_access_level = None;
        let mut expected_model = None;
        let mut expected_effort = None;
        for body in bodies {
            match &body {
                CommandBody::SetPlanMode { enabled } => expected_plan_mode = Some(*enabled),
                CommandBody::SetAccessLevel { level } => {
                    expected_access_level = Some(adapter::wire_access_level(*level));
                }
                CommandBody::SetModel { model } => expected_model = Some(model.clone()),
                CommandBody::SetEffort { effort } => expected_effort = Some(effort.clone()),
                _ => {}
            }
            let id = CommandId::new(random::ulid(now)?.to_string());
            opening.push(Command::new(id, body));
        }
        let opening = process.digest(Vec::new(), opening, now)?;
        let holder = Holder {
            id: holder_id.clone(),
            kind: HolderKind::Pipe,
            thread_id: thread_id.clone(),
            paths: paths.clone(),
            pid: None,
            protocol_version: None,
            state: HolderState::Spawning,
            cursor: 0,
        };
        let current_profiles = context.profiles.current();
        let claimed = database.write({
            let thread_id = thread_id.clone();
            let session_process = SessionProcess {
                holder_id: holder_id.clone(),
                adapter_state: opening.adapter_state,
                runs_with: Some(runs_with),
                stale: false,
            };
            move |tx| {
                if threads::get(tx, &thread_id)?.is_none() {
                    return Ok(Claim::Aborted);
                }
                let current = harness_sessions::current(tx, &thread_id)?;
                if current.process.is_some() {
                    return Ok(Claim::Aborted);
                }
                if current.index != expected_session.index
                    || current.native_id != expected_session.native_id
                    || current.last_anchor != expected_session.last_anchor
                    || current.pending_rewind != expected_session.pending_rewind
                {
                    return Ok(Claim::Retry);
                }
                holders::insert(tx, &holder)?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    native_id.as_ref(),
                    &continuation_key,
                    &session_process,
                )?;
                if expected_plan_mode.is_some()
                    || expected_access_level.is_some()
                    || expected_model.is_some()
                    || expected_effort.is_some()
                {
                    harness_sessions::update_mapping(tx, &thread_id, |mapping| {
                        if let Some(enabled) = expected_plan_mode {
                            mapping.expect_plan_mode(enabled);
                        }
                        if let Some(level) = expected_access_level {
                            mapping.expect_access_level(level);
                        }
                        if let Some(model) = expected_model {
                            mapping.expect_model(model);
                        }
                        if let Some(effort) = expected_effort {
                            mapping.expect_effort(effort);
                        }
                    })?;
                }
                for input in &opening.inputs {
                    outbox::record_input(tx, &thread_id, input)?;
                }
                ingest::record_events(
                    tx,
                    &thread_id,
                    &opening.events,
                    opening.saves_session,
                    &current_profiles,
                    now,
                )?;
                crate::threads::index::publish(tx, &thread_id, &current_profiles, now)?;
                Ok(Claim::Claimed)
            }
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
    native_id: Option<NativeSessionId>,
    last_anchor: Option<Anchor>,
    pending_rewind: Option<Anchor>,
}

/// What a launch needs.
struct Prepared {
    adapter: HarnessAdapter,
    spawn: SpawnSpec,
    /// The session's id, unless the Harness is to choose it.
    native_id: Option<NativeSessionId>,
    continuation_key: ContinuationKey,
    runs_with: RunsWith,
    /// The commands to start with.
    opening: Vec<CommandBody>,
    profile_slug: String,
    harness: &'static Harness,
    expected_session: ExpectedSession,
}

/// Works out how to launch a Thread's Harness. The inner error is why it can't be, for the user.
fn prepare(
    context: &Context,
    thread_id: &ThreadId,
    holder_id: &HolderId,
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
        let (thread_id, now) = (thread_id.clone(), (context.clock)());
        session = context.database.write(move |tx| {
            handoff::start_session(tx, &thread_id, HandoffReason::Recovery, now)?;
            harness_sessions::current(tx, &thread_id)
        })?;
    }
    let protocol = profile.harness.protocol;
    let expected_session = ExpectedSession {
        index: session.index,
        native_id: session.native_id.clone(),
        last_anchor: session.last_anchor.clone(),
        pending_rewind: session.pending_rewind.clone(),
    };
    let pending_rewind = match (&session.native_id, session.resumable) {
        (Some(_), true) => session.pending_rewind.clone(),
        _ => None,
    };
    let session = match session.native_id {
        Some(session_id) if session.resumable => HeadlessSession::Resume { session_id },
        // The Harness may have kept the id of a session it never started a Turn in, and
        // would refuse to start another with it.
        _ => adapter::new_session(protocol)?,
    };
    let native_id = session.session_id().cloned();

    let build = || -> Result<(HarnessAdapter, SpawnSpec, Vec<CommandBody>), Error> {
        let cwd = PathBuf::from(&thread.cwd);
        let access_level = adapter::access_level(thread.access_level);
        let mut adapter =
            HarnessAdapter::new(protocol, &cwd, &session)?.for_process(holder_id, access_level);
        if let Some(anchor) = pending_rewind {
            adapter = adapter.with_pending_rewind(anchor);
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
        if thread.plan_mode {
            opening.push(CommandBody::SetPlanMode { enabled: true });
        }
        let request = HeadlessLaunchRequest {
            session: session.clone(),
            access_level,
            model,
            effort,
            state_dir: Some(context.paths.state.clone()),
            profile: profiles.resolve(&profile)?,
            ..HeadlessLaunchRequest::new_session(cwd)
        };
        let mut launch = adapter.headless_launch_spec(&request)?;
        for file in std::mem::take(&mut launch.state_files) {
            stage(&context.paths.state, &file)?;
        }
        Ok((adapter, spawn_spec(launch)?, opening))
    };
    Ok(build().map(|(adapter, spawn, opening)| Prepared {
        adapter,
        spawn,
        native_id,
        continuation_key,
        runs_with: RunsWith::of(&thread, &profile),
        opening,
        profile_slug: profile.slug,
        harness: profile.harness,
        expected_session,
    }))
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

/// Writes a file of Stead's own into Steady's state directory. A Harness that runs already may be
/// reading the one that is there, so it is replaced as a whole, and only when it has changed.
fn stage(state_dir: &Path, file: &StateFile) -> io::Result<()> {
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

/// The holder's form of an adapter's launch spec.
fn spawn_spec(launch: LaunchSpec) -> Result<SpawnSpec, LaunchError> {
    let LaunchSpec {
        binary,
        args,
        env,
        cwd,
        home_files,
        // Written already.
        state_files: _,
    } = launch;
    if !home_files.is_empty() {
        // No adapter asks for any yet, and leaving them out would start a Harness that is
        // set up wrong.
        return Err(LaunchError::Unsupported(
            "writing files into the profile's home directory".to_owned(),
        ));
    }
    let mut spawn = SpawnSpec::new(binary, cwd).args(args);
    spawn.env = env;
    Ok(spawn)
}

#[cfg(test)]
mod tests {
    use stead_harness::HomeFile;

    use super::*;

    #[test]
    fn a_holder_runs_exactly_what_the_adapter_asked_for() {
        let mut launch = LaunchSpec::new("claude", "/repo");
        launch.args = vec!["-p".to_owned(), "--verbose".to_owned()];
        launch
            .env
            .insert("CLAUDE_CONFIG_DIR".to_owned(), "/home/claude".to_owned());
        assert_eq!(
            spawn_spec(launch),
            Ok(SpawnSpec::new("claude", "/repo")
                .args(["-p", "--verbose"])
                .env("CLAUDE_CONFIG_DIR", "/home/claude"))
        );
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
    fn a_launch_that_needs_files_written_is_refused_rather_than_started_without_them() {
        let mut launch = LaunchSpec::new("agy", "/repo");
        launch
            .home_files
            .push(HomeFile::utf8("settings.json", "{}"));
        assert!(spawn_spec(launch).is_err());
    }
}
