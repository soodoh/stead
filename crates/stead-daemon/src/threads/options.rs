//! What a Thread runs on: its Harness profile, model, effort, access level and plan mode.
//!
//! A change is stored on the Thread first. The process that runs is then told of it where its
//! Harness can change it, and what it [runs with](RunsWith) says so. While a switch to another
//! profile (or a reload that changes the profile's Harness) waits for the Turn to end, the
//! running Turn gets only a narrower access level or plan mode, and the rest applies from the
//! next process on. Where it can't change a setting now, that stays as it was, and
//! [`replacement`](crate::harnesses::replacement) sees the difference.

use stead_harness::{Capabilities, Capability, Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::thread::{AccessLevel, MAX_OPTION_LEN, Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::{HandoffReason, ItemKind, ProfileSlug, ProfileSwitch, ThreadId};

use super::{
    add_item, fresh_command_id, index, leave_session, next_message_session, unknown_thread,
};
use crate::database::harness_sessions::{HarnessSession, SessionStart};
use crate::database::{WriteTx, harness_sessions, outbox, thread_log, threads, untested_notices};
use crate::harnesses::adapter::{self, HarnessAdapter};
use crate::harnesses::can_resume;
use crate::harnesses::replacement::RunsWith;
use crate::profile::{HarnessProfile, IMPLICIT_CLAUDE, ProfileError, Profiles};
use crate::settings::sections::{DefaultModel, OptionValue};

/// What a new Thread runs on.
pub struct Chosen {
    pub profile: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access_level: AccessLevel,
    pub plan_mode: bool,
}

/// Refuses a new Thread that couldn't run on these `options`. This looks for the profile's
/// binary, which can be slow, so it runs outside the transaction.
pub fn check_for_new_thread(
    options: ThreadOptions,
    project_path: Option<&str>,
    profiles: &Profiles,
) -> Result<(), RequestError> {
    let is_named =
        options.profile.is_some() || profiles.threads_for(project_path).default_model.is_some();
    let chosen = for_new_thread(options, project_path, profiles)?;
    if is_named {
        profiles.offered(&chosen.profile)?;
    }
    // Otherwise nobody chose it, and the Thread says what is wrong once it is to run.
    Ok(())
}

/// What a new Thread runs on: the `options`, and the settings where those say nothing.
pub fn for_new_thread(
    options: ThreadOptions,
    project_path: Option<&str>,
    profiles: &Profiles,
) -> Result<Chosen, RequestError> {
    check_names(&options)?;
    let defaults = profiles.threads_for(project_path);
    let default_model = defaults.default_model.as_ref();
    let slug = options
        .profile
        .or_else(|| default_model.map(|default| default.profile.clone()))
        .unwrap_or_else(|| IMPLICIT_CLAUDE.to_owned());
    let profile = profiles.find(&slug)?;
    if !profile.settings.enabled {
        return Err(ProfileError::TurnedOff(slug).into());
    }
    // The model that the settings name is one of their profile's.
    let default_model = default_model.filter(|default| default.profile == slug);
    let chosen = Chosen {
        profile: slug,
        model: name_or(options.model, || default_model?.model.clone()),
        effort: name_or(options.effort, || default_effort(default_model?)),
        access_level: options
            .access_level
            .unwrap_or_else(|| adapter::wire_access_level(defaults.default_access)),
        plan_mode: options.plan_mode.unwrap_or_default(),
    };
    Supported::by(&profile, None).check(&ThreadOptions {
        profile: None,
        model: chosen.model.clone(),
        effort: chosen.effort.clone(),
        access_level: Some(chosen.access_level),
        plan_mode: Some(chosen.plan_mode),
    })?;
    Ok(chosen)
}

/// The name of a model or an effort that a request comes to: none when it leaves that to the
/// Harness, and what it `was` when it doesn't mention it.
fn name_or(name: Option<String>, was: impl FnOnce() -> Option<String>) -> Option<String> {
    match name {
        Some(name) => Some(name).filter(|name| !name.is_empty()),
        None => was(),
    }
}

/// The effort in `threads.default_model`.
fn default_effort(default: &DefaultModel) -> Option<String> {
    match default.options.get("effort")? {
        OptionValue::Choice(effort) => Some(effort.clone()),
        OptionValue::Switch(_) => None,
    }
}

/// Refuses options that no Thread could be set to. Like [`check_for_new_thread`], it can be
/// slow.
pub fn check(options: &ThreadOptions, profiles: &Profiles) -> Result<(), RequestError> {
    check_names(options)?;
    if let Some(slug) = &options.profile {
        profiles.offered(slug)?;
    }
    Ok(())
}

fn check_names(options: &ThreadOptions) -> Result<(), RequestError> {
    for (name, what) in [(&options.model, "model"), (&options.effort, "effort")] {
        if let Some(name) = name
            && (name.len() > MAX_OPTION_LEN || (!name.is_empty() && name.trim().is_empty()))
        {
            return Err(unsupported(format!(
                "the name of a {what} can't be blank or longer than {MAX_OPTION_LEN} bytes"
            )));
        }
    }
    Ok(())
}

/// Answers a `thread_set_options` that passed [`check`](super::check).
pub fn set(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    options: ThreadOptions,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(before) = threads::get(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let session = harness_sessions::current(tx, thread_id)?;
    let is_leaving = threads::next_session(tx, thread_id)?.is_some();
    let (after, profile) = match changed(&before, options, &session, is_leaving, profiles) {
        Ok(changed) => changed,
        Err(refusal) => return Ok(Outcome::Error(refusal)),
    };
    threads::set_options(tx, &after)?;
    if after.profile != before.profile {
        switch_profile(tx, &before, &profile, &session, profiles, now)?;
    }
    tell_process(tx, &after, &profile, &session, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadOptionsSet {
        thread: Box::new(after),
    }))
}

/// The Thread `before` with these options, and its profile then.
fn changed(
    before: &Thread,
    options: ThreadOptions,
    session: &HarnessSession,
    is_leaving: bool,
    profiles: &Profiles,
) -> Result<(Thread, HarnessProfile), RequestError> {
    let slug = options.profile.as_ref().unwrap_or(&before.profile);
    let profile = profiles.find(slug)?;
    let mut after = Thread {
        profile: slug.clone(),
        ..before.clone()
    };
    let is_switch = after.profile != before.profile;
    let old_profile = profiles.find(&before.profile).ok();
    if old_profile.is_none_or(|old| old.harness != profile.harness) {
        // Each Harness has names of its own for these.
        after.model = None;
        after.effort = None;
    }
    let to_check = if is_switch {
        // What the Thread keeps has to work with the new profile too. Running at another access
        // level instead isn't for Steady to decide.
        ThreadOptions {
            access_level: options.access_level.or(Some(before.access_level)),
            plan_mode: options.plan_mode.or(Some(before.plan_mode)),
            ..options.clone()
        }
    } else {
        options.clone()
    };
    // Only trust live capabilities when the running process belongs to this profile and Harness
    // and isn't already leaving for another session.
    let running = (!is_switch && !is_leaving && runs_as(session, &profile)).then_some(session);
    Supported::by(&profile, running).check(&to_check)?;
    after.model = name_or(options.model, || after.model.take());
    after.effort = name_or(options.effort, || after.effort.take());
    after.access_level = options.access_level.unwrap_or(after.access_level);
    after.plan_mode = options.plan_mode.unwrap_or(after.plan_mode);
    Ok((after, profile))
}

/// Records that a Thread switched to `profile`, and has it go on in another Harness session if
/// its current one can't go with it.
fn switch_profile(
    tx: &mut WriteTx<'_>,
    before: &Thread,
    profile: &HarnessProfile,
    session: &HarnessSession,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let starting_with = |start: Option<SessionStart>| match start {
        Some(SessionStart::Handoff { .. }) => ProfileSwitch::Handoff,
        _ => ProfileSwitch::Native,
    };
    let key = profiles.continuation_key(profile);
    let can_keep = if session.continuation_key.is_some() || session.resumable {
        can_resume(session, &key, profiles)
    } else {
        profiles
            .find(&before.profile)
            .ok()
            .is_some_and(|old| profiles.continuation_key(&old) == key)
    };
    let switch = if let Some(next) = threads::next_session(tx, &before.id)? {
        let left_by_switch = SessionStart::Handoff {
            reason: HandoffReason::ProfileSwitch,
        };
        if next == left_by_switch && can_keep {
            // Back before the Turn has ended.
            harness_sessions::stay(tx, &before.id, now)?;
            ProfileSwitch::Native
        } else {
            // The session it is about to leave for can be the new profile's as well.
            starting_with(Some(next))
        }
    } else if !session_has_activity(tx, before, session)? {
        // Nothing has happened in the current session yet (no Turn or settled message in the
        // Thread log, and no running process working in it), so it has no context to bring
        // along, though it may still have to start with a Handoff.
        starting_with(session.start)
    } else if can_keep {
        ProfileSwitch::Native
    } else {
        let reason = HandoffReason::ProfileSwitch;
        leave_session(tx, &before.id, SessionStart::Handoff { reason }, now)?;
        ProfileSwitch::Handoff
    };
    let session_index = next_message_session(tx, &before.id)?;
    let item = ItemKind::ProfileChanged {
        from_profile: ProfileSlug::new(before.profile.as_str()),
        to_profile: ProfileSlug::new(profile.slug.as_str()),
        switch,
    };
    add_item(tx, &before.id, session_index, item, now)?;
    Ok(())
}

/// Whether anything has happened in `session` that a switch across Continuation keys has to hand
/// off: a saved session, a session the Harness moved to itself, a running process working in it,
/// or a Turn or settled message in the Thread log for it.
fn session_has_activity(
    tx: &WriteTx<'_>,
    before: &Thread,
    session: &HarnessSession,
) -> rusqlite::Result<bool> {
    let busy = matches!(
        before.state,
        ThreadState::Working | ThreadState::WaitingOnUser
    );
    if session.resumable
        || session.start == Some(SessionStart::Harness)
        || (busy && session.process.is_some())
    {
        return Ok(true);
    }
    thread_log::has_session_activity(tx, &before.id, session.index, !busy)
}

/// Whether `session`'s running process belongs to `profile` and its current Harness.
fn runs_as(session: &HarnessSession, profile: &HarnessProfile) -> bool {
    session
        .process
        .as_ref()
        .and_then(|process| process.runs_with.as_ref())
        .is_some_and(|runs_with| runs_with.profile == profile.slug)
        && session
            .continuation_key
            .as_ref()
            .is_some_and(|key| key.harness == profile.harness.id)
}

/// Tells the process that runs, if one does, what it can change by itself of what `thread` runs
/// on now.
fn tell_process(
    tx: &mut WriteTx<'_>,
    thread: &Thread,
    profile: &HarnessProfile,
    session: &HarnessSession,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(process) = &session.process else {
        return Ok(());
    };
    // Its runner also sees to what the process can't change.
    tx.wake_harness(&thread.id);
    let Some(mut runs_with) = process.runs_with.clone() else {
        return Ok(());
    };
    let runs_as_profile = runs_as(session, profile);
    let capabilities = session.capabilities.clone().or_else(|| {
        let adapter = HarnessAdapter::restore(&process.adapter_state).ok()?;
        Some(adapter.static_capabilities())
    });
    let commands = own_changes(
        &mut runs_with,
        thread,
        runs_as_profile,
        &capabilities.unwrap_or_default(),
    );
    let mut expected_plan_mode = None;
    let mut expected_access_level = None;
    let mut expected_model = None;
    let mut expected_effort = None;
    for command in commands {
        match &command {
            CommandBody::SetPlanMode { enabled } => expected_plan_mode = Some(*enabled),
            CommandBody::SetAccessLevel { level } => {
                expected_access_level = Some(adapter::wire_access_level(*level));
            }
            CommandBody::SetModel { model } => expected_model = Some(model.clone()),
            CommandBody::SetEffort { effort } => expected_effort = Some(effort.clone()),
            _ => {}
        }
        let id = fresh_command_id(now)?;
        outbox::push(tx, &thread.id, &Command::new(id, command))?;
    }
    if expected_plan_mode.is_some()
        || expected_access_level.is_some()
        || expected_model.is_some()
        || expected_effort.is_some()
    {
        harness_sessions::update_mapping(tx, &thread.id, |mapping| {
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
    harness_sessions::set_runs_with(tx, &thread.id, &runs_with)
}

/// The commands for what a process can change by itself, and brings what it `runs_with` up to
/// date with them.
fn own_changes(
    runs_with: &mut RunsWith,
    thread: &Thread,
    runs_as_profile: bool,
    capabilities: &Capabilities,
) -> Vec<CommandBody> {
    let mut commands = Vec::new();
    // While a switch to another profile (or a reload that changes the profile's Harness) waits
    // for the Turn to end, the running process goes on under its old profile: model and effort
    // wait for the next process, and so do widening access or leaving plan mode.
    if runs_as_profile {
        if runs_with.model != thread.model
            && let Some(model) = &thread.model
            && capabilities.supports(Capability::SetModel)
        {
            runs_with.model.clone_from(&thread.model);
            let model = model.clone();
            commands.push(CommandBody::SetModel { model });
        }
        if runs_with.effort != thread.effort
            && let Some(effort) = &thread.effort
            && capabilities.supports(Capability::SetEffort)
        {
            runs_with.effort.clone_from(&thread.effort);
            let effort = effort.clone();
            commands.push(CommandBody::SetEffort { effort });
        }
    }
    let level = adapter::access_level(thread.access_level);
    let may_change_access =
        runs_as_profile || access_rank(thread.access_level) <= access_rank(runs_with.access_level);
    if runs_with.access_level != thread.access_level
        && may_change_access
        && capabilities.supports(level.capability())
    {
        runs_with.access_level = thread.access_level;
        commands.push(CommandBody::SetAccessLevel { level });
    }
    let may_change_plan = runs_as_profile || thread.plan_mode;
    if runs_with.plan_mode != thread.plan_mode
        && may_change_plan
        && capabilities.supports(Capability::PlanMode)
    {
        runs_with.plan_mode = thread.plan_mode;
        let enabled = thread.plan_mode;
        commands.push(CommandBody::SetPlanMode { enabled });
    }
    commands
}

/// How permissive an access level is, from most restricted to unrestricted.
fn access_rank(level: AccessLevel) -> u8 {
    match level {
        AccessLevel::Supervised => 0,
        AccessLevel::AutoAcceptEdits => 1,
        AccessLevel::Auto => 2,
        AccessLevel::FullAccess => 3,
    }
}

/// Gives the Harness profile `from` its new slug `to` on every Thread that runs under it, and
/// republishes their Environment index records.
pub fn rename_profile(
    tx: &mut WriteTx<'_>,
    from: &str,
    to: &str,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let affected = threads::ids_by_profile(tx, from)?;
    threads::rename_profile(tx, from, to)?;
    harness_sessions::rename_profile(tx, from, to)?;
    untested_notices::rename_profile(tx, from, to)?;
    for thread_id in &affected {
        index::publish(tx, thread_id, profiles, now)?;
    }
    Ok(())
}

/// What a Harness can be set to.
struct Supported {
    harness: &'static str,
    capabilities: Capabilities,
    model: bool,
    effort: bool,
}

impl Supported {
    /// What the Harness of `profile` can be set to: as the `running` session says, if that has
    /// started, and otherwise what Stead knows of the Harness.
    fn by(profile: &HarnessProfile, running: Option<&HarnessSession>) -> Self {
        let (known, at_launch) = adapter::supported(profile.harness.protocol);
        let live = running.and_then(|session| session.capabilities.clone());
        let live = live.unwrap_or_else(|| known.clone());
        // A Harness that has a command for a setting says whether the session has the setting.
        let takes = |command, at_launch| {
            if known.supports(command) {
                live.supports(command)
            } else {
                at_launch
            }
        };
        Self {
            harness: profile.harness.name,
            model: takes(Capability::SetModel, at_launch.model),
            effort: takes(Capability::SetEffort, at_launch.effort),
            capabilities: live,
        }
    }

    /// Refuses `options` with one that the Harness doesn't have. Their profile isn't looked at.
    fn check(&self, options: &ThreadOptions) -> Result<(), RequestError> {
        let harness = self.harness;
        let is_named = |name: &Option<String>| name.as_ref().is_some_and(|it| !it.is_empty());
        if is_named(&options.model) && !self.model {
            return Err(unsupported(format!(
                "Stead can't choose the model of {harness}"
            )));
        }
        if is_named(&options.effort) && !self.effort {
            return Err(unsupported(format!(
                "Stead can't choose how much effort {harness} makes"
            )));
        }
        if let Some(level) = options.access_level
            && !(self.capabilities).supports(adapter::access_level(level).capability())
        {
            let level = match level {
                AccessLevel::Supervised => "supervised",
                AccessLevel::AutoAcceptEdits => "auto-accept edits",
                AccessLevel::Auto => "auto",
                AccessLevel::FullAccess => "full access",
            };
            return Err(unsupported(format!(
                "{harness} can't run at the access level \"{level}\"; choose another one with it"
            )));
        }
        if options.plan_mode == Some(true) && !self.capabilities.supports(Capability::PlanMode) {
            return Err(unsupported(format!("{harness} has no plan mode")));
        }
        Ok(())
    }
}

fn unsupported(message: String) -> RequestError {
    RequestError {
        code: ErrorCode::UnsupportedOption,
        message,
    }
}
