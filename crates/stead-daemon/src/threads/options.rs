//! What a Thread runs on: its Harness profile, model, effort, model options, access level and plan
//! mode.
//!
//! A change is stored on the Thread first. The process that runs is then told of it where its
//! Harness can change it, and what it [runs with](RunsWith) says so. While a switch to another
//! profile (or a reload that changes the profile's Harness) waits for the Turn to end, the
//! running Turn gets only a narrower access level or plan mode, and the rest applies from the
//! next process on. Where it can't change a setting now, that stays as it was, and
//! [`replacement`](crate::harnesses::replacement) sees the difference.

use std::collections::BTreeMap;

use stead_harness::catalogue::Protocol;
use stead_harness::{Capabilities, Capability, Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::request::{
    ErrorCode, Outcome, ProfileSwitchTiming, RequestError, ResponseBody,
};
use stead_protocol::thread::{
    AccessLevel, MAX_MODEL_OPTIONS, MAX_OPTION_LEN, ModelOptionValue, Thread, ThreadOptions,
    ThreadState,
};
use stead_protocol::thread_log::{
    HandoffReason, ItemKind, NoticeLevel, ProfileSlug, ProfileSwitch, ThreadId,
};

use super::{
    add_item, fresh_command_id, index, leave_session, next_message_session, unknown_thread,
};
use crate::database::harness_sessions::{HarnessSession, SessionStart};
use crate::database::{WriteTx, harness_sessions, outbox, thread_log, threads, untested_notices};
use crate::harnesses::adapter;
use crate::harnesses::can_resume;
use crate::harnesses::replacement::{self, RunsWith};
use crate::mcp::policy::access_rank;
use crate::model_options::{self, Chosen, Defaults, EFFORT, LeftOut, ModelOptions};
use crate::profile::{HarnessProfile, IMPLICIT_CLAUDE, ProfileError, Profiles};
use crate::settings::Warning;
use crate::usage_limits;

/// What a new Thread runs on.
pub struct RunsOn {
    pub profile: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub model_options: Chosen,
    pub access_level: AccessLevel,
    pub plan_mode: bool,
    /// What the settings chose that the Harness can't have.
    pub left_out: Vec<Warning>,
}

/// Which of the settings' options a new Thread gets where it names none.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NewThreadDefaults {
    /// All of them, for a Thread that the owner starts.
    #[default]
    All,
    /// None that changes the speed, for a Thread that nobody watches: one that another Thread or a
    /// Workflow starts. While nobody knows yet what an option does, it isn't given either.
    WithoutSpeed,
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
    let defaults = NewThreadDefaults::All;
    let chosen = for_new_thread(options, defaults, project_path, profiles)?;
    if is_named {
        profiles.offered(&chosen.profile)?;
    }
    // Otherwise nobody chose it, and the Thread says what is wrong once it is to run.
    Ok(())
}

/// What a new Thread runs on: the `options`, and the settings where those say nothing.
pub fn for_new_thread(
    options: ThreadOptions,
    wanted: NewThreadDefaults,
    project_path: Option<&str>,
    profiles: &Profiles,
) -> Result<RunsOn, RequestError> {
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
    let known = ModelOptions::of(profile.harness, None);
    let from_settings = default_model.map(|default| {
        Defaults::of(default, profile.harness, |key| match key {
            EFFORT => options.effort.is_none(),
            _ if options.model_options.contains_key(key) => false,
            _ => wanted == NewThreadDefaults::All || !known.may_be_speed(key),
        })
    });
    let from_settings = from_settings.unwrap_or_default();
    let mut model_options = from_settings.model_options;
    let supported = Supported::by(&profile, None);
    supported.set_model_options(&mut model_options, &known, None, options.model_options)?;
    let left_out = from_settings.left_out.into_iter();
    let chosen = RunsOn {
        profile: slug,
        model: name_or(options.model, || default_model?.model.clone()),
        effort: name_or(options.effort, || from_settings.effort),
        model_options,
        access_level: options
            .access_level
            .unwrap_or_else(|| adapter::wire_access_level(defaults.default_access)),
        plan_mode: options.plan_mode.unwrap_or_default(),
        left_out: left_out
            .map(|LeftOut { key, reason }| Warning::unusable_option(None, &key, reason))
            .collect(),
    };
    supported.check(&ThreadOptions {
        profile: None,
        model: chosen.model.clone(),
        effort: chosen.effort.clone(),
        model_options: BTreeMap::new(),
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
    for (id, value) in &options.model_options {
        model_options::check_form(id, value.as_ref()).map_err(unsupported)?;
    }
    Ok(())
}

/// Answers a `thread_set_options` that passed [`check`](super::check).
pub fn set(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    options: ThreadOptions,
    on_background_work: Option<ProfileSwitchTiming>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(before) = threads::get(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let session = harness_sessions::current(tx, thread_id)?;
    let is_leaving = threads::next_session(tx, thread_id)?.is_some();
    let changed = match changed(&before, options.clone(), &session, is_leaving, profiles) {
        Ok(changed) => changed,
        Err(refusal) => return Ok(Outcome::Error(refusal)),
    };
    if changed.after.profile != before.profile {
        let switches_process = session.process.is_some() && !runs_as(&session, &changed.profile);
        let mapping = harness_sessions::mapping(tx, thread_id)?;
        if switches_process && mapping.has_reported_background_work() {
            match on_background_work {
                None => {
                    return Ok(Outcome::Error(RequestError::background_work_running(
                        "the Thread's Background work would stop; switch now anyway, or when it \
                         finishes",
                        mapping.reported_background_work().to_vec(),
                    )));
                }
                Some(ProfileSwitchTiming::WhenFinished) => {
                    threads::set_pending_profile_switch(tx, thread_id, Some(&options))?;
                    index::publish(tx, thread_id, profiles, now)?;
                    return Ok(Outcome::Result(ResponseBody::ThreadOptionsSet {
                        thread: Box::new(before),
                    }));
                }
                Some(ProfileSwitchTiming::Now) => {}
                Some(_) => {
                    return Ok(Outcome::Error(RequestError::new(
                        ErrorCode::UnsupportedOption,
                        "unsupported `on_background_work` value for profile switch",
                    )));
                }
            }
        }
    }
    if options.profile.is_some() {
        // It takes the place of a switch that waits.
        threads::set_pending_profile_switch(tx, thread_id, None)?;
    }
    let after = apply_changed(tx, &before, changed, &session, profiles, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadOptionsSet {
        thread: Box::new(after),
    }))
}

/// Applies validated `Changed` options onto `before`, recording any profile switch, dropped-speed
/// notice, and live commands for the running process.
fn apply_changed(
    tx: &mut WriteTx<'_>,
    before: &Thread,
    Changed {
        mut after,
        profile,
        dropped_speeds,
    }: Changed,
    session: &HarnessSession,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Thread> {
    let thread_id = &before.id;
    threads::set_options(tx, &after)?;
    if after.profile != before.profile {
        usage_limits::cancel(tx, thread_id, true, now)?;
        if profile.harness.protocol != Protocol::Pi
            && crate::project_trust::cancel_thread(tx, thread_id, now)?
        {
            tx.wake_harness(thread_id);
        }
        switch_profile(tx, before, &profile, session, profiles, now)?;
        after.state = threads::state(tx, thread_id)?.unwrap_or(after.state);
    }
    if !dropped_speeds.is_empty() {
        let dropped = dropped_speeds.iter().map(|id| format!("`{id}`"));
        let dropped = dropped.collect::<Vec<_>>().join(", ");
        let text = format!(
            "The Harness profile `{}` bills another account, so the Thread no longer has the \
             options that change its speed and cost: {dropped}.",
            after.profile
        );
        let session_index = next_message_session(tx, thread_id)?;
        let level = NoticeLevel::Info;
        add_item(
            tx,
            thread_id,
            session_index,
            ItemKind::Notice { level, text },
            now,
        )?;
    }
    tell_process(tx, &after, &profile, session, now)?;
    Ok(after)
}

/// Answers `thread_apply_profile_settings`: replaces a Thread's running process without waiting
/// for its Background work when pending profile settings are waiting.
pub fn apply_profile_settings(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(thread) = threads::get(tx, thread_id)? else {
        return Ok(unknown_thread());
    };
    let session = harness_sessions::current(tx, thread_id)?;
    let mapping = harness_sessions::mapping(tx, thread_id)?;
    let is_leaving = threads::next_session(tx, thread_id)?.is_some();
    if replacement::has_pending_profile_settings(
        &thread, &session, &mapping, is_leaving, profiles, now,
    ) {
        harness_sessions::mark_process_replace_now(tx, thread_id)?;
        index::publish(tx, thread_id, profiles, now)?;
    }
    Ok(Outcome::Result(ResponseBody::ThreadProfileSettingsApplied))
}

/// Answers `thread_cancel_profile_switch`: cancels a profile switch that was waiting for a
/// Thread's Background work to finish.
pub fn cancel_profile_switch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    if threads::state(tx, thread_id)?.is_none() {
        return Ok(unknown_thread());
    }
    if threads::pending_profile_switch(tx, thread_id)?.is_some() {
        threads::set_pending_profile_switch(tx, thread_id, None)?;
        index::publish(tx, thread_id, profiles, now)?;
    }
    Ok(Outcome::Result(ResponseBody::ThreadProfileSwitchCancelled))
}

/// Applies the profile switch that waits for a Thread's Background work, if the work has finished,
/// with what the Harness does of its own accord after that, and publishes the Thread. Returns
/// whether the Thread changed.
pub fn settle_pending_switch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if !replacement::is_switch_due(tx, thread_id, now)? {
        return Ok(false);
    }
    let has_changed = apply_pending_switch(tx, thread_id, profiles, now)?;
    index::publish(tx, thread_id, profiles, now)?;
    Ok(has_changed)
}

/// Applies the profile switch that waits for a Thread's Background work, which has ended with its
/// process at the latest. Returns whether the Thread changed. A switch that is no longer possible
/// leaves a notice instead.
pub fn apply_pending_switch(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let Some(pending) = threads::pending_profile_switch(tx, thread_id)? else {
        return Ok(false);
    };
    threads::set_pending_profile_switch(tx, thread_id, None)?;
    if threads::is_archived(tx, thread_id)? {
        return Ok(false);
    }
    let Some(before) = threads::get(tx, thread_id)? else {
        return Ok(false);
    };
    let session = harness_sessions::current(tx, thread_id)?;
    let is_leaving = threads::next_session(tx, thread_id)?.is_some();
    let is_turned_off = |slug: &String| {
        let profile = profiles.find(slug);
        profile.is_ok_and(|profile| !profile.settings.enabled)
    };
    let switched = match pending.profile.clone().filter(is_turned_off) {
        Some(slug) => Err(ProfileError::TurnedOff(slug).into()),
        None => changed(&before, pending, &session, is_leaving, profiles),
    };
    match switched {
        Ok(changed) => {
            apply_changed(tx, &before, changed, &session, profiles, now)?;
            Ok(true)
        }
        Err(refusal) => {
            let text = format!("Cancelled the waiting profile switch: {}.", refusal.message);
            super::add_notice(tx, thread_id, NoticeLevel::Warning, &text, now)?;
            Ok(true)
        }
    }
}

/// What a change of its options makes of a Thread.
struct Changed {
    after: Thread,
    /// Its profile then.
    profile: HarnessProfile,
    /// The ids of the options that it lost because they are speeds, or may be, and the new profile
    /// bills another account.
    dropped_speeds: Vec<String>,
}

/// The Thread `before` with these options.
fn changed(
    before: &Thread,
    options: ThreadOptions,
    session: &HarnessSession,
    is_leaving: bool,
    profiles: &Profiles,
) -> Result<Changed, RequestError> {
    let slug = options.profile.as_ref().unwrap_or(&before.profile);
    let profile = profiles.find(slug)?;
    let mut after = Thread {
        profile: slug.clone(),
        ..before.clone()
    };
    let is_switch = after.profile != before.profile;
    let old_profile = profiles.find(&before.profile).ok();
    let known = ModelOptions::of(profile.harness, session.model_options.as_ref());
    let mut dropped_speeds = Vec::new();
    match old_profile {
        Some(old) if old.harness == profile.harness => {
            // The user agreed to what a speed costs on the last account, not on this one.
            let is_billed_elsewhere =
                profiles.billing_account(&old) != profiles.billing_account(&profile);
            let named = &options.model_options;
            let names_speed =
                |(id, value): (&String, &Option<_>)| value.is_some() && known.is_speed(id);
            if is_billed_elsewhere && !named.iter().any(names_speed) {
                let is_dropped = |id: &String| known.may_be_speed(id) && !named.contains_key(id);
                let chosen = after.model_options.keys();
                dropped_speeds = chosen.filter(|id| is_dropped(id)).cloned().collect();
                after
                    .model_options
                    .retain(|id, _| !dropped_speeds.contains(id));
            }
        }
        // Each Harness has names of its own for these.
        _ => {
            after.model = None;
            after.effort = None;
            after.model_options.clear();
        }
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
    let supported = Supported::by(&profile, running);
    supported.check(&to_check)?;
    after.model = name_or(options.model, || after.model.take());
    after.effort = name_or(options.effort, || after.effort.take());
    after.access_level = options.access_level.unwrap_or(after.access_level);
    after.plan_mode = options.plan_mode.unwrap_or(after.plan_mode);
    let mut model_options = std::mem::take(&mut after.model_options);
    // What the session says is about the model that it runs.
    let unchanged = (after.model == before.model).then_some(&after);
    let supported = match unchanged {
        Some(_) => supported,
        None => Supported::by(&profile, None),
    };
    supported.set_model_options(&mut model_options, &known, unchanged, options.model_options)?;
    after.model_options = model_options;
    Ok(Changed {
        after,
        profile,
        dropped_speeds,
    })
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
    let starting_with = |start: Option<&SessionStart>| match start {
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
    let mut leaves_session = false;
    let has_pending_fresh = harness_sessions::mapping(tx, &before.id)?.has_pending_fresh_session();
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
            starting_with(Some(&next))
        }
    } else if has_pending_fresh {
        // A live Fresh session (`/clear`) is already pending on this process, so the next session
        // starts fresh on the new profile without a Handoff.
        ProfileSwitch::Native
    } else if !session_has_activity(tx, before, session)? {
        // Nothing has happened in the current session yet (no Turn or settled message in the
        // Thread log, and no running process working in it), so it has no context to bring
        // along, though it may still have to start with a Handoff.
        starting_with(session.start.as_ref())
    } else if can_keep {
        ProfileSwitch::Native
    } else {
        leaves_session = true;
        ProfileSwitch::Handoff
    };
    let session_index = next_message_session(tx, &before.id)? + u32::from(leaves_session);
    let item = ItemKind::ProfileChanged {
        from_profile: ProfileSlug::new(before.profile.as_str()),
        to_profile: ProfileSlug::new(profile.slug.as_str()),
        switch,
    };
    add_item(tx, &before.id, session_index, item, now)?;
    if leaves_session {
        // Without a process, the session starts now, and the log has the reason first.
        let reason = HandoffReason::ProfileSwitch;
        leave_session(tx, &before.id, SessionStart::Handoff { reason }, now)?;
    }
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
    // A Fork that starts with a Handoff already holds copied items on session 0, but has not yet
    // launched or run a Turn; switching profile before its first message keeps session 0 as a
    // Handoff rather than adding a duplicate Handoff session.
    if matches!(
        session.start,
        Some(SessionStart::Handoff {
            reason: HandoffReason::Fork
        })
    ) && session.process.is_none()
        && session.continuation_key.is_none()
    {
        return Ok(false);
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
    let commands = own_changes(
        &mut runs_with,
        thread,
        runs_as_profile,
        &adapter::capabilities(session),
        &ModelOptions::of(profile.harness, session.model_options.as_ref()),
    );
    harness_sessions::update_mapping(tx, &thread.id, |mapping| {
        commands
            .iter()
            .for_each(|command| mapping.expect_change(command));
    })?;
    for command in commands {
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
    runs_as_profile: bool,
    capabilities: &Capabilities,
    known: &ModelOptions<'_>,
) -> Vec<CommandBody> {
    let mut commands = Vec::new();
    // While a switch to another profile (or a reload that changes the profile's Harness) waits
    // for the Turn to end, the running process goes on under its old profile: model, effort and
    // model options wait for the next process, and so do widening access or leaving plan mode.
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
        // The options are for the model, which waits for the next process if it still differs.
        if runs_with.model == thread.model && capabilities.supports(Capability::SetModelOption) {
            let chosen = thread.model_options.iter();
            for (id, value) in chosen {
                if runs_with.model_options.get(id) != Some(value) {
                    commands.push(CommandBody::SetModelOption {
                        option: id.clone(),
                        value: model_options::to_harness(value),
                    });
                    runs_with.model_options.insert(id.clone(), value.clone());
                }
            }
            runs_with.model_options.retain(|id, _| {
                if thread.model_options.contains_key(id) {
                    return true;
                }
                let Some(value) = known.cleared(id) else {
                    // What the Harness would choose is only known to a new process.
                    return true;
                };
                let option = id.clone();
                commands.push(CommandBody::SetModelOption { option, value });
                false
            });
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
pub(crate) struct Supported {
    harness: &'static str,
    capabilities: Capabilities,
    model: bool,
    effort: bool,
    model_options: bool,
}

impl Supported {
    /// What the Harness of `profile` can be set to: as the `running` session says, if that has
    /// started, and otherwise what Stead knows of the Harness.
    pub(crate) fn by(profile: &HarnessProfile, running: Option<&HarnessSession>) -> Self {
        let (known, at_launch) = adapter::supported(profile.harness);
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
            model_options: takes(Capability::SetModelOption, at_launch.model_options),
            capabilities: live,
        }
    }

    /// Whether `model` is set at launch because the Harness has no live `set_model` capability.
    pub(crate) fn model_at_launch(&self) -> bool {
        self.model && !self.capabilities.supports(Capability::SetModel)
    }

    /// Whether `effort` is set at launch because the Harness has no live `set_effort` capability.
    pub(crate) fn effort_at_launch(&self) -> bool {
        self.effort && !self.capabilities.supports(Capability::SetEffort)
    }

    /// Changes `chosen` as a request says, or refuses it. `known` is what the Harness has, and the
    /// Thread is `unchanged` if the request leaves its profile and model alone.
    fn set_model_options(
        &self,
        chosen: &mut Chosen,
        known: &ModelOptions<'_>,
        unchanged: Option<&Thread>,
        request: BTreeMap<String, Option<ModelOptionValue>>,
    ) -> Result<(), RequestError> {
        for (id, value) in request {
            let Some(value) = value else {
                chosen.remove(&id);
                continue;
            };
            let value = known.check(unchanged, &id, &value).map_err(unsupported)?;
            if !self.model_options {
                let harness = self.harness;
                return Err(unsupported(format!(
                    "{harness} offers no model options now, so not `{id}`"
                )));
            }
            chosen.insert(id, value);
        }
        if chosen.len() > MAX_MODEL_OPTIONS {
            return Err(unsupported(model_options::too_many()));
        }
        Ok(())
    }

    /// Refuses `options` with one that the Harness doesn't have. Their profile and their model
    /// options aren't looked at.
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
        details: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stead_harness::catalogue;

    fn session_with_caps(capabilities: Capabilities) -> HarnessSession {
        HarnessSession {
            index: 0,
            start: None,
            native_id: None,
            resumable: false,
            continuation_key: None,
            capabilities: Some(capabilities),
            commands: Vec::new(),
            suggested_reply: None,
            model_options: None,
            background_work: stead_protocol::thread::BackgroundWorkReport::default(),
            last_anchor: None,
            pending_rewind: None,
            fork_anchor_limit: None,
            stead_mcp: crate::database::harness_sessions::SteadMcpState::Unknown,
            instructions_fingerprint: None,
            instructions_compacted_at_seq: None,
            prompt_instructions: None,
            process: None,
        }
    }

    #[test]
    fn supported_reports_launch_only_model_and_effort_for_pi_only() {
        let caps = Capabilities::from_iter([Capability::Streaming]);
        let session = session_with_caps(caps);

        let pi = HarnessProfile::own(catalogue::harness("pi").unwrap());
        let pi_supported = Supported::by(&pi, Some(&session));
        assert!(pi_supported.model_at_launch());
        assert!(pi_supported.effort_at_launch());

        let claude = HarnessProfile::own(catalogue::harness("claude").unwrap());
        let claude_supported = Supported::by(&claude, Some(&session));
        assert!(!claude_supported.model_at_launch());
        assert!(!claude_supported.effort_at_launch());

        let acp = HarnessProfile::own(catalogue::harness("acp").unwrap());
        let acp_supported = Supported::by(&acp, Some(&session));
        assert!(!acp_supported.model_at_launch());
        assert!(!acp_supported.effort_at_launch());
    }
}
