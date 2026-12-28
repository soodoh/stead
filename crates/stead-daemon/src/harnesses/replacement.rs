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
//! one, but for a steer, which is for the running Turn. It doesn't know yet of
//! Background work, which ends with the process (#468).

use std::collections::BTreeMap;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use stead_harness::{Command, CommandBody};
use stead_protocol::thread::{AccessLevel, Thread};
use stead_protocol::thread_log::ThreadId;

use crate::database::{harness_sessions, outbox, threads};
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
}

impl RunsWith {
    /// What `thread` is to run with under `profile`, which is its profile.
    pub fn of(thread: &Thread, profile: &HarnessProfile) -> Self {
        Self {
            profile: profile.slug.clone(),
            settings: profile.fingerprint(),
            model: thread.model.clone(),
            effort: thread.effort.clone(),
            model_options: thread.model_options.clone(),
            access_level: thread.access_level,
            plan_mode: thread.plan_mode,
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
    /// Once its Turn has ended. It gets no more messages but the steers for that Turn.
    AfterTurn,
    /// Now.
    Now,
    /// It ends now, even during a Turn, because the user stopped the Thread. Another takes its
    /// place only once there is a message for it.
    Stopped,
}

/// Decides whether a Thread's process is replaced, and when.
pub fn decide(situation: &Situation<'_>) -> Replacement {
    if situation.mapping.is_stopping() {
        return Replacement::Stopped;
    }
    let is_outdated = situation.wanted.is_some() && situation.runs_with != situation.wanted;
    if !is_outdated && !situation.is_leaving_session && !situation.is_stale {
        Replacement::NotNeeded
    } else if situation.mapping.is_between_turns(situation.waiting)
        && (situation.is_stale || !is_answer_due(situation))
    {
        Replacement::Now
    } else {
        Replacement::AfterTurn
    }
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
}

/// What a Thread's runner does next with the process of its current Harness session.
pub fn agenda(
    connection: &Connection,
    thread_id: &ThreadId,
    profiles: &Profiles,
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
        mapping: &mapping,
        waiting: &unsent,
    });
    match replacement {
        // Messages wait while the Harness hasn't answered about the speed that they would run at.
        Replacement::NotNeeded => {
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
    Ok(Agenda {
        replacement,
        commands,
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

        let planned = db.read(|conn| agenda(conn, &thread_id, &profiles)).unwrap();
        assert_eq!(planned.replacement, Replacement::AfterTurn);
        assert_eq!(
            planned.commands.iter().map(|c| &c.id).collect::<Vec<_>>(),
            vec![&interrupt.id],
            "Replacement::AfterTurn must exclude RewindTo while still allowing in-turn commands"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
