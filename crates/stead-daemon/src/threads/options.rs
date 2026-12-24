//! What a Thread runs on: its Harness profile, model, effort, access level and plan mode.
//!
//! A change is stored on the Thread first. The process that runs is then told of it where its
//! Harness can change it, and what it [runs with](RunsWith) says so. Where it can't, that stays
//! as it was, and [`replacement`](crate::harnesses::replacement) sees the difference.

use stead_harness::{Capabilities, Capability, Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::thread::{AccessLevel, MAX_OPTION_LEN, Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::{HandoffReason, ItemKind, ProfileSlug, ProfileSwitch, ThreadId};

use super::{add_item, fresh_command_id, leave_session, next_message_session, unknown_thread};
use crate::database::harness_sessions::{HarnessSession, SessionStart};
use crate::database::{WriteTx, harness_sessions, outbox, threads};
use crate::harnesses::adapter::{self, HarnessAdapter};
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
    profiles: &Profiles,
) -> Result<(), RequestError> {
    let is_named = options.profile.is_some() || profiles.threads().default_model.is_some();
    let chosen = for_new_thread(options, profiles)?;
    if is_named {
        profiles.offered(&chosen.profile)?;
    }
    // Otherwise nobody chose it, and the Thread says what is wrong once it is to run.
    Ok(())
}

/// What a new Thread runs on: the `options`, and the settings where those say nothing.
pub fn for_new_thread(options: ThreadOptions, profiles: &Profiles) -> Result<Chosen, RequestError> {
    check_names(&options)?;
    let defaults = profiles.threads();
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
            .unwrap_or_else(|| configured_access(defaults.default_access)),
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

/// The wire's form of the access level in the settings.
fn configured_access(level: stead_harness::AccessLevel) -> AccessLevel {
    match level {
        stead_harness::AccessLevel::Supervised => AccessLevel::Supervised,
        stead_harness::AccessLevel::AutoAcceptEdits => AccessLevel::AutoAcceptEdits,
        stead_harness::AccessLevel::Auto => AccessLevel::Auto,
        stead_harness::AccessLevel::FullAccess => AccessLevel::FullAccess,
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
    let (after, profile) = match changed(&before, options, &session, profiles) {
        Ok(changed) => changed,
        Err(refusal) => return Ok(Outcome::Error(refusal)),
    };
    threads::set_options(tx, &after)?;
    if after.profile != before.profile {
        switch_profile(tx, &before, &profile, &session, profiles, now)?;
    }
    tell_process(tx, &after, &session, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadOptionsSet {
        thread: after,
    }))
}

/// The Thread `before` with these options, and its profile then.
fn changed(
    before: &Thread,
    options: ThreadOptions,
    session: &HarnessSession,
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
    let running = Some(session).filter(|session| !is_switch && session.process.is_some());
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
    let is_handoff = |start: Option<SessionStart>| {
        matches!(start, Some(SessionStart::Handoff { .. })).then_some(ProfileSwitch::Handoff)
    };
    let switch = if let Some(next) = threads::next_session(tx, &before.id)? {
        // The session it is about to leave for can be the new profile's as well.
        is_handoff(Some(next)).unwrap_or(ProfileSwitch::Native)
    } else if !session.resumable
        && (before.state != ThreadState::Working || session.continuation_key.is_none())
    {
        // Nothing has happened in the session yet, so it has no context to bring along, but it
        // can still have to start with a Handoff.
        is_handoff(session.start).unwrap_or(ProfileSwitch::Native)
    } else {
        let own_key = session.continuation_key.clone();
        let own_key = own_key.unwrap_or_else(|| profiles.first_continuation_key());
        if own_key == profiles.continuation_key(profile) {
            ProfileSwitch::Native
        } else {
            let reason = HandoffReason::ProfileSwitch;
            leave_session(tx, &before.id, SessionStart::Handoff { reason })?;
            ProfileSwitch::Handoff
        }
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

/// Tells the process that runs, if one does, what it can change by itself of what `thread` runs
/// on now.
fn tell_process(
    tx: &mut WriteTx<'_>,
    thread: &Thread,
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
    let capabilities = session.capabilities.clone().or_else(|| {
        let adapter = HarnessAdapter::restore(&process.adapter_state).ok()?;
        Some(adapter.static_capabilities())
    });
    for command in own_changes(&mut runs_with, thread, &capabilities.unwrap_or_default()) {
        let id = fresh_command_id(now)?;
        outbox::push(tx, &thread.id, &Command::new(id, command))?;
    }
    harness_sessions::set_runs_with(tx, &thread.id, &runs_with)
}

/// The commands for what a process can change by itself, and brings what it `runs_with` up to
/// date with them.
fn own_changes(
    runs_with: &mut RunsWith,
    thread: &Thread,
    capabilities: &Capabilities,
) -> Vec<CommandBody> {
    let mut commands = Vec::new();
    // After a switch, the process goes on under the old profile until its Turn ends. The names of
    // models are the new one's, but the access level counts for the running Turn too.
    if runs_with.profile == thread.profile {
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
    if runs_with.access_level != thread.access_level && capabilities.supports(level.capability()) {
        runs_with.access_level = thread.access_level;
        commands.push(CommandBody::SetAccessLevel { level });
    }
    if runs_with.plan_mode != thread.plan_mode && capabilities.supports(Capability::PlanMode) {
        runs_with.plan_mode = thread.plan_mode;
        let enabled = thread.plan_mode;
        commands.push(CommandBody::SetPlanMode { enabled });
    }
    commands
}

/// Gives the Harness profile `from` its new slug `to` on every Thread that runs under it.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    threads::rename_profile(tx, from, to)?;
    harness_sessions::rename_profile(tx, from, to)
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
