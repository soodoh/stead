//! Replacing a Harness's process, because the Thread runs on something else now, or ending it
//! because the user stopped the Thread.
//!
//! A process runs with what it was launched with, and with what its Harness could change since.
//! When the Thread is to run on something else, its process is replaced: it ends, and the next
//! message launches another. That is so after a switch to another Harness profile, after a
//! change to the profile's settings, or to an option that the running Harness can't change, and
//! when the Thread is to get another Harness session.
//!
//! [`decide`] is the one place that says whether and when. A process isn't replaced while a Turn
//! runs, unless the user stopped the Thread, and the messages that come meanwhile wait for the next
//! one, but for a steer, which is for the running Turn. When only a profile's settings changed and
//! reported Background work is running, it waits until that work finishes (unless applied now or
//! made stale), and messages keep going to the old process meanwhile. A profile switch that waits
//! for the work isn't made yet, so it is none of [`decide`]'s business until it
//! [is due](is_switch_due).

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use stead_harness::{Command, CommandBody};
use stead_protocol::Timestamp;
use stead_protocol::thread::{AccessLevel, Thread};
use stead_protocol::thread_log::ThreadId;

use crate::database::harness_sessions::HarnessSession;
use crate::database::{WriteTx, harness_sessions, outbox, threads};
use crate::mapper::MappingState;
use crate::model_options::Chosen;
use crate::profile::{HarnessProfile, Profiles};

/// What a Harness's process runs with, as far as another process may have to take its place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunsWith {
    /// The slug of the Harness profile.
    pub profile: String,
    /// The [fingerprint](HarnessProfile::fingerprint) of the profile's settings.
    pub settings: String,
    /// The Harness's name for the model, if the Thread names one.
    pub model: Option<String>,
    /// The Harness's name for the effort, if the Thread names one.
    pub effort: Option<String>,
    /// The model options that the Thread chose. What was kept before there were any has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_options: Chosen,
    /// What the agent may do without asking.
    pub access_level: AccessLevel,
    /// Whether it is in plan mode.
    pub plan_mode: bool,
    /// Fingerprint of Stead's fixed instructions text when enabled on the profile (`None` when
    /// disabled or when started by a Steady that predates Stead's instructions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl RunsWith {
    /// What `thread` is to run with under `profile`, which is its profile.
    pub fn of(thread: &Thread, profile: &HarnessProfile) -> Self {
        let instructions = profile.settings.instructions.stead.then(|| {
            let text = stead_harness::instructions::build();
            stead_harness::instructions::fingerprint(Some(&text))
        });
        Self {
            profile: profile.slug.clone(),
            settings: profile.fingerprint(),
            model: thread.model.clone(),
            effort: thread.effort.clone(),
            model_options: thread.model_options.clone(),
            access_level: thread.access_level,
            plan_mode: thread.plan_mode,
            instructions,
        }
    }
}

/// Everything that decides whether a Thread's process is replaced.
pub struct Situation<'a> {
    /// What the process runs with, if that was kept.
    pub runs_with: Option<&'a RunsWith>,
    /// What the Thread is to run with, or `None` when its profile is gone. The process then goes
    /// on, since no other could take its place.
    pub wanted: Option<&'a RunsWith>,
    /// Whether the Thread is to get another Harness session.
    pub is_leaving_session: bool,
    /// Whether another program wrote to the Harness session, making this process stale.
    /// Replacing a stale process never waits for Background work (#439, #468), because
    /// continuing on it would split the conversation.
    pub is_stale: bool,
    /// Whether the owner asked to apply pending profile settings now, without waiting for
    /// Background work.
    pub replace_now: bool,
    /// The time.
    pub now: Timestamp,
    /// What came of what the Harness was given.
    pub mapping: &'a MappingState,
    /// The commands that it is still to be given.
    pub waiting: &'a [Command],
}

/// Whether and when a process is replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Replacement {
    /// It isn't.
    #[default]
    NotNeeded,
    /// Once no reported Background work is left, the Harness has had time to start a Turn for what
    /// came of it, and no Turn runs. Messages keep going to the old process meanwhile.
    AfterBackgroundWork,
    /// Once its Turn has ended. It gets no more messages but the steers for that Turn.
    AfterTurn,
    /// Now.
    Now,
    /// It ends now, even during a Turn, because the user stopped the Thread. Another takes its
    /// place only once there is a message for it.
    Stopped,
}

impl Replacement {
    /// Whether prompts and steers may still go to the running process.
    pub fn allows_messages(self) -> bool {
        matches!(self, Self::NotNeeded | Self::AfterBackgroundWork)
    }
}

/// Whether the only difference between `runs_with` and `wanted` is the profile's settings
/// fingerprint or Stead's instructions text fingerprint.
fn is_settings_only(runs_with: Option<&RunsWith>, wanted: Option<&RunsWith>) -> bool {
    matches!(
        (runs_with, wanted),
        (Some(runs_with), Some(wanted))
            if runs_with.profile == wanted.profile
                && (runs_with.settings != wanted.settings
                    || runs_with.instructions != wanted.instructions)
                && runs_with.model == wanted.model
                && runs_with.effort == wanted.effort
                && runs_with.model_options == wanted.model_options
                && runs_with.access_level == wanted.access_level
                && runs_with.plan_mode == wanted.plan_mode
    )
}

/// Decides whether a Thread's process is replaced, and when.
pub fn decide(situation: &Situation<'_>) -> Replacement {
    if situation.mapping.is_stopping() {
        return Replacement::Stopped;
    }
    let is_outdated = situation.wanted.is_some() && situation.runs_with != situation.wanted;
    if !is_outdated && !situation.is_leaving_session && !situation.is_stale {
        return Replacement::NotNeeded;
    }
    let settings_only = is_outdated
        && !situation.is_leaving_session
        && !situation.is_stale
        && !situation.replace_now
        && is_settings_only(situation.runs_with, situation.wanted);
    if settings_only && situation.mapping.awaits_background_work(situation.now) {
        return Replacement::AfterBackgroundWork;
    }
    if situation.mapping.is_between_turns(situation.waiting)
        && (situation.is_stale || !is_answer_due(situation))
    {
        Replacement::Now
    } else {
        Replacement::AfterTurn
    }
}

/// Whether a Thread has a profile switch that waited for its Background work and no longer has to.
pub fn is_switch_due(
    connection: &Connection,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    if threads::pending_profile_switch(connection, thread_id)?.is_none() {
        return Ok(false);
    }
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    Ok(!mapping.is_working() && !mapping.awaits_background_work(now))
}

/// Whether a Thread's running process is deferring a profile-settings reload until its reported
/// Background work finishes.
pub fn has_pending_profile_settings(
    thread: &Thread,
    session: &HarnessSession,
    mapping: &MappingState,
    is_leaving_session: bool,
    profiles: &Profiles,
    now: Timestamp,
) -> bool {
    let Some(process) = &session.process else {
        return false;
    };
    let wanted = profiles
        .find(&thread.profile)
        .ok()
        .map(|profile| RunsWith::of(thread, &profile));
    decide(&Situation {
        runs_with: process.runs_with.as_ref(),
        wanted: wanted.as_ref(),
        is_leaving_session,
        is_stale: process.stale,
        replace_now: process.replace_now,
        now,
        mapping,
        waiting: &[],
    }) == Replacement::AfterBackgroundWork
}

/// Clears `process_replace_now` on any running process whose desired `RunsWith` now matches what
/// it already runs with (for example, when profile settings reverted mid-Turn before the process
/// was replaced), so later settings changes wait for Background work again.
pub fn clear_obsolete_replace_now(
    tx: &mut WriteTx<'_>,
    profiles: &Profiles,
) -> rusqlite::Result<()> {
    for thread_id in harness_sessions::threads_marked_replace_now(tx)? {
        let Some(thread) = threads::get(tx, &thread_id)? else {
            continue;
        };
        let session = harness_sessions::current(tx, &thread_id)?;
        let Some(runs_with) = session
            .process
            .as_ref()
            .and_then(|process| process.runs_with.as_ref())
        else {
            continue;
        };
        let Ok(profile) = profiles.find(&thread.profile) else {
            continue;
        };
        let wanted = RunsWith::of(&thread, &profile);
        let is_leaving = threads::next_session(tx, &thread_id)?.is_some();
        if !is_leaving && *runs_with == wanted {
            harness_sessions::clear_process_replace_now(tx, &thread_id)?;
        }
    }
    Ok(())
}

/// Whether the Harness still waits for an answer. A background Subagent can ask something between
/// two Turns.
fn is_answer_due(situation: &Situation<'_>) -> bool {
    let is_answer = |command: &Command| {
        matches!(
            command.body,
            CommandBody::AnswerApproval { .. }
                | CommandBody::AnswerQuestion { .. }
                | CommandBody::DismissQuestion { .. }
        )
    };
    situation.mapping.has_open_requests() || situation.waiting.iter().any(is_answer)
}

/// What a Thread's runner does next with the process that runs. By default, that is nothing.
#[derive(Default)]
pub struct Agenda {
    /// Whether it replaces the process.
    pub replacement: Replacement,
    /// The commands to give the process, in order. The others wait for the next one.
    pub commands: Vec<Command>,
    /// Whether something waits for the Background work to finish, so that time alone can change
    /// what is to be done.
    pub awaits_background_work: bool,
    /// Whether a profile switch waited for the Background work, and no longer has to.
    pub is_switch_due: bool,
}

/// What a Thread's runner does next with the process of its current Harness session.
pub fn agenda(
    connection: &Connection,
    thread_id: &ThreadId,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<Agenda> {
    let thread = threads::get(connection, thread_id)?;
    let thread = thread.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let session = harness_sessions::current(connection, thread_id)?;
    let runs_with = session
        .process
        .as_ref()
        .and_then(|process| process.runs_with.as_ref());
    let is_stale = session
        .process
        .as_ref()
        .is_some_and(|process| process.stale);
    let replace_now = session
        .process
        .as_ref()
        .is_some_and(|process| process.replace_now);
    let wanted = profiles.find(&thread.profile).ok();
    let wanted = wanted.map(|profile| RunsWith::of(&thread, &profile));
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    let unsent = outbox::unsent(connection, thread_id)?;
    let mut commands = outbox::accepted(connection, thread_id)?;
    if !mapping.is_in_turn() {
        // The Turn that these were to steer has ended, so they start the next one.
        for command in &mut commands {
            if let CommandBody::Steer { content } = &mut command.body {
                let content = std::mem::take(content);
                command.body = CommandBody::Prompt { content };
            }
        }
    }
    let replacement = decide(&Situation {
        runs_with,
        wanted: wanted.as_ref(),
        is_leaving_session: threads::next_session(connection, thread_id)?.is_some(),
        is_stale,
        replace_now,
        now,
        mapping: &mapping,
        waiting: &unsent,
    });
    match replacement {
        // Messages wait while the Harness hasn't answered about the speed that they would run at.
        Replacement::NotNeeded | Replacement::AfterBackgroundWork => {
            let options = mapping.options();
            let (holds_prompts, holds_steers) = (options.holds_prompts(), options.holds_steers());
            let mut holds_one = false;
            commands.retain(|command| {
                let is_held = match command.body {
                    CommandBody::Prompt { .. } => holds_prompts,
                    CommandBody::Steer { .. } => holds_steers,
                    // It is for the message before it, which has no Turn yet.
                    CommandBody::Interrupt => holds_one && !mapping.is_in_turn(),
                    _ => false,
                };
                holds_one |= is_held;
                !is_held
            });
        }
        // What is about the running Turn still has to reach it, but for a steer while a speed that
        // the Thread didn't choose is to be set back.
        Replacement::AfterTurn => {
            let options = mapping.options();
            let holds_steers = options.holds_steers() || options.is_replaced_for_speed;
            commands.retain(|command| match command.body {
                CommandBody::Prompt { .. } | CommandBody::RewindTo { .. } => false,
                CommandBody::Steer { .. } => !holds_steers,
                _ => true,
            });
        }
        Replacement::Now | Replacement::Stopped => commands.clear(),
    }
    let has_switch = threads::pending_profile_switch(connection, thread_id)?.is_some();
    let is_switch_due = is_switch_due(connection, thread_id, now)?;
    Ok(Agenda {
        replacement,
        commands,
        awaits_background_work: has_switch || replacement == Replacement::AfterBackgroundWork,
        is_switch_due,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use stead_harness::request::RequestId;
    use stead_harness::{CommandId, Event, EventKind};
    use stead_protocol::Ulid;
    use stead_protocol::thread::ModelOptionValue;
    use stead_protocol::thread_log::ItemId;

    use super::*;
    use crate::mapper::map_event;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_millis(secs * 1_000).unwrap()
    }

    #[test]
    fn a_process_is_replaced_between_turns_once_it_runs_with_something_else() {
        let runs_with = RunsWith {
            profile: "claude".to_owned(),
            settings: "f1".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            instructions: Some("i1".to_owned()),
        };
        let change = |change: fn(&mut RunsWith)| {
            let mut changed = runs_with.clone();
            change(&mut changed);
            changed
        };
        let message = Command::prompt_text(CommandId::new("c1"), "Hi");
        let idle = MappingState::new(0);
        let mut working = MappingState::new(0);
        working.user_message_accepted(message.id.clone(), ItemId::new("i1"));

        let decide = |wanted: Option<&RunsWith>, is_leaving_session, is_stale, mapping, waiting| {
            super::decide(&Situation {
                runs_with: Some(&runs_with),
                wanted,
                is_leaving_session,
                is_stale,
                replace_now: false,
                now: at(0),
                mapping,
                waiting,
            })
        };
        let (same, waiting) = (Some(&runs_with), std::slice::from_ref(&message));
        assert_eq!(
            decide(same, false, false, &idle, &[]),
            Replacement::NotNeeded
        );
        // Its profile is gone.
        assert_eq!(
            decide(None, false, false, &idle, &[]),
            Replacement::NotNeeded
        );
        for wanted in [
            change(|it| it.profile = "work".to_owned()),
            change(|it| it.settings = "f2".to_owned()),
            change(|it| it.model = Some("opus".to_owned())),
            change(|it| it.effort = Some("high".to_owned())),
            change(|it| {
                let on = ModelOptionValue::Switch(true);
                it.model_options.insert("fast".to_owned(), on);
            }),
            change(|it| it.access_level = AccessLevel::Supervised),
            change(|it| it.plan_mode = true),
            change(|it| it.instructions = Some("i2".to_owned())),
        ] {
            let wanted = Some(&wanted);
            assert_eq!(decide(wanted, false, false, &idle, &[]), Replacement::Now);
            // The Harness has the message, or doesn't yet.
            assert_eq!(
                decide(wanted, false, false, &working, &[]),
                Replacement::AfterTurn
            );
            assert_eq!(
                decide(wanted, false, false, &working, waiting),
                Replacement::Now
            );
        }
        assert_eq!(decide(same, true, false, &idle, &[]), Replacement::Now);
        // A background Subagent asks something between two Turns.
        let asked = Event::new(EventKind::ApprovalRequested {
            request_id: RequestId::new("r"),
            call_id: None,
            title: String::new(),
            reason: None,
            input: Value::Null,
            options: Vec::new(),
        });
        let asking = map_event(MappingState::new(0), &asked, || Ulid::from_u128(1)).state;
        let after = Replacement::AfterTurn;
        assert_eq!(decide(same, true, false, &asking, &[]), after);
        assert_eq!(decide(same, false, true, &asking, &[]), Replacement::Now);
        // The answer reaches the process that asked.
        let dismiss = CommandBody::DismissQuestion {
            request_id: RequestId::new("r"),
        };
        let answer = [Command::new(CommandId::new("c2"), dismiss)];
        assert_eq!(decide(same, true, false, &idle, &answer), after);
        assert_eq!(
            decide(None, true, false, &working, &[]),
            Replacement::AfterTurn
        );
        // A stale process (after an external writer) is replaced immediately between Turns,
        // even when its profile and settings haven't changed or its profile is gone.
        assert_eq!(decide(same, false, true, &idle, &[]), Replacement::Now);
        assert_eq!(
            decide(same, false, true, &working, waiting),
            Replacement::Now
        );
        assert_eq!(decide(None, false, true, &idle, &[]), Replacement::Now);
        assert_eq!(
            decide(same, false, true, &working, &[]),
            Replacement::AfterTurn
        );
    }

    #[test]
    fn changed_profile_settings_wait_for_reported_background_work_until_applied_or_stale() {
        use stead_harness::{
            BackgroundWork as HarnessBg, BackgroundWorkId as HarnessBgId,
            BackgroundWorkKind as HarnessBgKind, BackgroundWorkReport as HarnessBgReport,
        };

        let runs_with = RunsWith {
            profile: "claude".to_owned(),
            settings: "f1".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            instructions: Some("i1".to_owned()),
        };
        let mut settings_changed = runs_with.clone();
        settings_changed.settings = "f2".to_owned();
        let mut switched_profile = runs_with.clone();
        switched_profile.profile = "work".to_owned();

        let bg_event = Event::new(EventKind::BackgroundWorkChanged {
            report: HarnessBgReport::Reported {
                entries: vec![HarnessBg {
                    id: HarnessBgId::new("bg-1"),
                    kind: HarnessBgKind::Command,
                    description: "cargo check".to_owned(),
                    started_at: None,
                }],
            },
        });
        let with_bg = map_event(MappingState::new(0), &bg_event, || Ulid::from_u128(1)).state;
        let not_reported = MappingState::new(0);

        // Changed profile settings wait while reported Background work runs, and allow messages.
        let decision = decide(&Situation {
            runs_with: Some(&runs_with),
            wanted: Some(&settings_changed),
            is_leaving_session: false,
            is_stale: false,
            replace_now: false,
            now: at(0),
            mapping: &with_bg,
            waiting: &[],
        });
        assert_eq!(decision, Replacement::AfterBackgroundWork);
        assert!(decision.allows_messages());

        // Once the work has ended, the Harness has 10 seconds to start a Turn for it.
        let decide_at = |mapping: &MappingState, secs| {
            decide(&Situation {
                runs_with: Some(&runs_with),
                wanted: Some(&settings_changed),
                is_leaving_session: false,
                is_stale: false,
                replace_now: false,
                now: at(secs),
                mapping,
                waiting: &[],
            })
        };
        let mut ended = MappingState::new(0);
        ended.background_work_ended(at(20));
        assert_eq!(decide_at(&ended, 29), Replacement::AfterBackgroundWork);
        assert_eq!(decide_at(&ended, 30), Replacement::Now);
        // The Turn that it starts is all that is left to wait for.
        let started = Event::new(EventKind::TurnStarted {
            cause: stead_harness::TurnCause::BackgroundWork {
                finished: Vec::new(),
            },
        });
        let woken = map_event(ended, &started, || Ulid::from_u128(1)).state;
        assert_eq!(decide_at(&woken, 21), Replacement::AfterTurn);

        // `replace_now` (Apply now) replaces immediately between Turns.
        assert_eq!(
            decide(&Situation {
                runs_with: Some(&runs_with),
                wanted: Some(&settings_changed),
                is_leaving_session: false,
                is_stale: false,
                replace_now: true,
                now: at(0),
                mapping: &with_bg,
                waiting: &[],
            }),
            Replacement::Now
        );

        // External writer (`is_stale`) replaces immediately without waiting for Background work.
        assert_eq!(
            decide(&Situation {
                runs_with: Some(&runs_with),
                wanted: Some(&settings_changed),
                is_leaving_session: false,
                is_stale: true,
                replace_now: false,
                now: at(0),
                mapping: &with_bg,
                waiting: &[],
            }),
            Replacement::Now
        );

        // Switching profile does not defer into `AfterBackgroundWork` (switch waiting is handled
        // via `threads.pending_profile_switch`).
        assert_eq!(
            decide(&Situation {
                runs_with: Some(&runs_with),
                wanted: Some(&switched_profile),
                is_leaving_session: false,
                is_stale: false,
                replace_now: false,
                now: at(0),
                mapping: &with_bg,
                waiting: &[],
            }),
            Replacement::Now
        );

        // With Background work not reported, changed settings replace immediately.
        assert_eq!(
            decide(&Situation {
                runs_with: Some(&runs_with),
                wanted: Some(&settings_changed),
                is_leaving_session: false,
                is_stale: false,
                replace_now: false,
                now: at(0),
                mapping: &not_reported,
                waiting: &[],
            }),
            Replacement::Now
        );
    }

    #[test]
    fn agenda_excludes_rewind_to_while_replacement_waits_for_turn_end() {
        use std::fs;
        use std::sync::Arc;

        use stead_harness::{Adapter, Anchor, ClaudeAdapter, NativeSessionId};
        use stead_holder::paths::{HolderId, HolderPaths};
        use stead_protocol::Timestamp;
        use stead_protocol::thread::ThreadState;

        use crate::database::harness_sessions::{SessionProcess, SessionStart};
        use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
        use crate::database::{Database, MIGRATIONS};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-replacement-rewind-{}",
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
        let files = Arc::new(SettingsFiles::new(
            dir.join("steady.toml"),
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let profiles = profile_source.current();
        let profile = profiles.find("claude").unwrap();
        let thread_id = ThreadId::new("t-repl-rewind");
        let holder_id = HolderId::new("01JFQ0000000000000000000RP").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let thread = Thread {
            id: thread_id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: None,
            state: ThreadState::Working,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        };
        let runs_with = RunsWith::of(&thread, &profile);
        let key = profiles.continuation_key(&profile);
        let state_blob = ClaudeAdapter::new(NativeSessionId::new("sess-1"))
            .save_state()
            .unwrap();
        let rewind = Command::new(
            CommandId::new("cmd-rw"),
            CommandBody::RewindTo {
                anchor: Anchor::claude_uuid("a1"),
            },
        );
        let interrupt = Command::new(CommandId::new("cmd-int"), CommandBody::Interrupt);

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let rewind = rewind.clone();
            let interrupt = interrupt.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(tx, &thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("sess-1")),
                    &key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: state_blob,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                let mut working = MappingState::new(0);
                working.user_message_accepted(CommandId::new("in-flight"), ItemId::new("u1"));
                harness_sessions::set_mapping(tx, &thread_id, &working)?;
                threads::set_next_session(tx, &thread_id, Some(SessionStart::Fresh))?;
                outbox::push(tx, &thread_id, &rewind)?;
                outbox::push(tx, &thread_id, &interrupt)?;
                Ok(())
            }
        })
        .unwrap();

        let planned = db
            .read(|conn| agenda(conn, &thread_id, &profiles, at(0)))
            .unwrap();
        assert_eq!(planned.replacement, Replacement::AfterTurn);
        assert_eq!(
            planned.commands.iter().map(|c| &c.id).collect::<Vec<_>>(),
            vec![&interrupt.id],
            "Replacement::AfterTurn must exclude RewindTo while still allowing in-turn commands"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_pending_profile_settings_matches_decide_and_clear_obsolete_replace_now() {
        use std::fs;
        use std::sync::Arc;

        use stead_harness::{
            Adapter, BackgroundWork as HarnessBg, BackgroundWorkId as HarnessBgId,
            BackgroundWorkKind as HarnessBgKind, BackgroundWorkReport as HarnessBgReport,
            ClaudeAdapter, NativeSessionId,
        };
        use stead_holder::paths::{HolderId, HolderPaths};
        use stead_protocol::Timestamp;
        use stead_protocol::thread::ThreadState;

        use crate::database::harness_sessions::SessionProcess;
        use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
        use crate::database::{Database, MIGRATIONS};
        use crate::profile::ProfileSource;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-repl-pending-{}",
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

        let load_profiles = |name: &str, toml: &str| {
            let cfg_dir = dir.join(name);
            fs::create_dir_all(&cfg_dir).unwrap();
            fs::write(cfg_dir.join("steady.toml"), toml).unwrap();
            let files = Arc::new(SettingsFiles::new(
                cfg_dir.join("steady.toml"),
                cfg_dir.join("secrets.json"),
                registry(),
            ));
            let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
            let source = ProfileSource {
                settings: watcher.settings().clone(),
                files,
                variables: Arc::new(|var| (var == "HOME").then(|| "/home/dev".into())),
            };
            source.current()
        };

        let profiles_v1 = load_profiles(
            "v1",
            "[profiles.claude]\nharness = \"claude\"\nargs = [\"--a\"]\n",
        );
        let profiles_v2 = load_profiles(
            "v2",
            "[profiles.claude]\nharness = \"claude\"\nargs = [\"--b\"]\n",
        );
        let profile_v1 = profiles_v1.find("claude").unwrap();
        let thread_id = ThreadId::new("t-repl-pending");
        let holder_id = HolderId::new("01JFQ0000000000000000000PS").unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let mut thread = Thread {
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
        };
        let runs_with = RunsWith::of(&thread, &profile_v1);
        let key = profiles_v1.continuation_key(&profile_v1);
        let state_blob = ClaudeAdapter::new(NativeSessionId::new("sess-1"))
            .save_state()
            .unwrap();
        let bg_event = Event::new(EventKind::BackgroundWorkChanged {
            report: HarnessBgReport::Reported {
                entries: vec![HarnessBg {
                    id: HarnessBgId("bg-1".to_owned()),
                    kind: HarnessBgKind::Command,
                    description: "watch".to_owned(),
                    started_at: None,
                }],
            },
        });
        let bg_mapping = map_event(MappingState::new(0), &bg_event, || Ulid::from_u128(1)).state;

        db.write({
            let thread_id = thread_id.clone();
            let holder_id = holder_id.clone();
            let thread = thread.clone();
            let bg_mapping = bg_mapping.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(tx, &thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&NativeSessionId::new("sess-1")),
                    &key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: state_blob,
                        runs_with: Some(runs_with),
                        stale: false,
                        replace_now: false,
                    },
                )?;
                harness_sessions::set_mapping(tx, &thread_id, &bg_mapping)?;
                Ok(())
            }
        })
        .unwrap();

        let session = db
            .read(|conn| harness_sessions::current(conn, &thread_id))
            .unwrap();
        // Only settings changed with reported BG work -> pending.
        assert!(has_pending_profile_settings(
            &thread,
            &session,
            &bg_mapping,
            false,
            &profiles_v2,
            at(0),
        ));
        // Another RunsWith field also differs -> decide is Now/AfterTurn, NOT AfterBackgroundWork.
        thread.model = Some("opus".to_owned());
        assert!(!has_pending_profile_settings(
            &thread,
            &session,
            &bg_mapping,
            false,
            &profiles_v2,
            at(0),
        ));
        thread.model = None;
        // Stopping -> decide is Stopped, NOT AfterBackgroundWork.
        let mut stopping = bg_mapping.clone();
        stopping.stop();
        assert!(!has_pending_profile_settings(
            &thread,
            &session,
            &stopping,
            false,
            &profiles_v2,
            at(0),
        ));

        // Marking replace_now then reverting settings back to v1 clears obsolete replace_now.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                harness_sessions::mark_process_replace_now(tx, &thread_id)?;
                Ok(())
            }
        })
        .unwrap();
        db.write(move |tx| clear_obsolete_replace_now(tx, &profiles_v1))
            .unwrap();
        let session_after = db
            .read(|conn| harness_sessions::current(conn, &thread_id))
            .unwrap();
        assert!(!session_after.process.as_ref().unwrap().replace_now);
        assert!(has_pending_profile_settings(
            &thread,
            &session_after,
            &bg_mapping,
            false,
            &profiles_v2,
            at(0),
        ));

        let _ = fs::remove_dir_all(&dir);
    }
}
