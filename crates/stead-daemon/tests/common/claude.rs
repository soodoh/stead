//! `stead-fake-harness` as Claude, and a client that follows what it does in a Thread.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use stead_client::Client;
use stead_daemon::serve::RunningSteady;
use stead_fake_harness::{Action, Scenario, StdinLogEntry, TurnSpec};
use stead_protocol::request::{FollowUp, Outcome, RequestBody, ResponseBody, RewindMode};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::{Thread, ThreadOptions, ThreadState};
use stead_protocol::thread_log::{Item, ItemId, ItemKind, RewindId, ThreadId, TurnOutcome};

use super::{Home, PATIENCE, outcome, sh_log_launch, wait_for, write_script};

/// `stead-fake-harness` as the `claude` that Steady runs, noting each launch.
pub struct FakeClaude {
    dir: PathBuf,
}

impl FakeClaude {
    /// Installs it on `home`, with `scenario` for every process launched from here on.
    pub fn install(home: &Home, scenario: &Scenario) -> Self {
        Self::install_at(&home.claude(), scenario)
    }

    /// Installs it as the program at `path`.
    pub fn install_at(path: &Path, scenario: &Scenario) -> Self {
        let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
        let binary = steady.with_file_name("stead-fake-harness");
        assert!(
            binary.is_file(),
            "`stead-fake-harness` is not built; build it and run these tests with \
             `mise run test -- -p stead-daemon [--test <name>]`"
        );
        let dir = path.with_file_name("fake");
        fs::create_dir_all(&dir).unwrap();
        let log_launch = sh_log_launch("$PPID", &format!("{}/launches", dir.display()));
        write_script(
            path,
            &format!(
                r#"env > "{dir}/env"
{log_launch}
if [ -x "{dir}/on-launch" ]; then "{dir}/on-launch" "$@"; fi
exec "{binary}" --scenario "{dir}/scenario.json" --stdin-log "{dir}/stdin.jsonl" "$@""#,
                dir = dir.display(),
                binary = binary.display(),
            ),
        );
        let claude = Self { dir };
        claude.script(scenario);
        claude
    }

    /// Installs a shell hook executed with the launch arguments right before `stead-fake-harness`.
    pub fn on_launch(&self, script: &str) {
        write_script(&self.dir.join("on-launch"), script);
    }

    /// Changes the scenario for every process launched from here on.
    pub fn script(&self, scenario: &Scenario) {
        scenario
            .write_to_file(&self.dir.join("scenario.json"))
            .unwrap();
    }

    /// The pid of the holder and the arguments of each launch.
    pub fn launches(&self) -> Vec<(i32, String)> {
        let launches = fs::read_to_string(self.dir.join("launches")).unwrap_or_default();
        launches
            .lines()
            .map(|line| {
                let (pid, args) = line.split_once(' ').unwrap();
                (pid.parse().unwrap(), args.to_owned())
            })
            .collect()
    }

    /// A variable of the environment that the last launch had.
    pub fn env(&self, name: &str) -> Option<String> {
        let env = fs::read_to_string(self.dir.join("env")).unwrap();
        let mut values = env
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix('='));
        values.next().map(str::to_owned)
    }

    /// Whether it has been sent anything with `text` in it, which can be asked while it is
    /// still noting that.
    pub fn was_sent(&self, text: &str) -> bool {
        fs::read_to_string(self.dir.join("stdin.jsonl")).is_ok_and(|log| log.contains(text))
    }

    /// What it was sent, over all its processes: each prompt's text and each control request's
    /// subtype, with what it sets. The three requests that follow every `initialize` are checked
    /// and left out.
    ///
    /// Waits until the stdin log has at least one whole line and ends with a newline before
    /// parsing it, so a line that is still being written finishes first. It doesn't wait for
    /// messages that haven't been sent yet.
    pub fn received(&self) -> Vec<String> {
        let mut entries = read_complete_stdin_log(&self.dir.join("stdin.jsonl"))
            .unwrap()
            .into_iter()
            .map(|entry| {
                let request = &entry.raw["request"];
                let settings = &request["settings"];
                let set = match entry.control_subtype.as_deref() {
                    // One that opens the session sets this.
                    Some("apply_flag_settings")
                        if settings.get("autoContinueAtUsageLimit").is_none() =>
                    {
                        Some(settings.to_string())
                    }
                    Some("set_model_option") => {
                        let option = request["option"].as_str().unwrap();
                        Some(format!("{option}={}", request["value"]))
                    }
                    Some("set_permission_mode") => request["mode"].as_str().map(str::to_owned),
                    _ => None,
                };
                let what = entry.prompt_text.or(entry.control_subtype).unwrap();
                set.map_or(what.clone(), |set| format!("{what} {set}"))
            });
        let mut received = Vec::new();
        while let Some(entry) = entries.next() {
            if entry == "initialize" {
                let opening: Vec<String> = entries.by_ref().take(3).collect();
                assert_eq!(
                    opening,
                    ["apply_flag_settings", "get_usage", "get_settings"]
                );
            }
            received.push(entry);
        }
        received
    }
}

/// Waits until the stdin log at `path` has at least one whole line and ends with a newline, then
/// parses the bytes it read.
///
/// Parsing the snapshot that passed the newline check avoids a race with another line being
/// appended between checking and reading. A complete line that isn't valid JSON still fails with
/// [`io::ErrorKind::InvalidData`].
pub fn read_complete_stdin_log(path: &Path) -> io::Result<Vec<StdinLogEntry>> {
    let bytes = wait_for("a whole last line in the stdin log", || {
        match fs::read(path) {
            Ok(bytes) => bytes.ends_with(b"\n").then_some(Ok(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => Some(Err(err)),
        }
    })?;
    let text =
        String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
        })
        .collect()
}

/// The Harness session, or anything else, that a launch's arguments name with `flag`.
pub fn session_after(args: &str, flag: &str) -> Option<String> {
    let mut args = args.split(' ').skip_while(|arg| *arg != flag);
    args.nth(1).map(str::to_owned)
}

/// A client that follows one Thread.
pub struct Follower {
    pub client: Client,
    pub thread_id: ThreadId,
    subscription_id: SubscriptionId,
}

impl Follower {
    pub fn of_a_new_thread(home: &Home) -> Self {
        Self::of_a_new_thread_on(home.connect().0)
    }

    pub fn of_a_new_thread_on(client: Client) -> Self {
        Self::of_a_new_thread_with(client, None)
    }

    pub fn of_a_new_thread_with(client: Client, options: Option<ThreadOptions>) -> Self {
        let request = client.request(RequestBody::ThreadCreate {
            cwd: "/".to_owned(),
            title: None,
            options: options.map(Box::new),
            workspace: None,
        });
        match outcome(&client, request) {
            Outcome::Result(ResponseBody::ThreadCreated { thread }) => {
                Self::follow(client, thread.id)
            }
            other => panic!("not a new Thread: {other:?}"),
        }
    }

    pub fn follow(client: Client, thread_id: ThreadId) -> Self {
        let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
        Self {
            client,
            thread_id,
            subscription_id,
        }
    }

    /// Disconnects the client and stops the Steady behind it, and returns the Thread's id for
    /// the next one.
    pub fn stop_with(self, steady: RunningSteady) -> ThreadId {
        drop(self.client);
        drop(steady);
        self.thread_id
    }

    pub fn send(&self, text: &str) -> ItemId {
        let request = self.client.request(RequestBody::ThreadSend {
            thread_id: self.thread_id.clone(),
            text: text.to_owned(),
            follow_up: None,
            attachments: Vec::new(),
        });
        match outcome(&self.client, request) {
            Outcome::Result(ResponseBody::ThreadSent { item_id, .. }) => item_id,
            other => panic!("the message wasn't accepted: {other:?}"),
        }
    }

    /// Puts a message into the Thread's queue, behind the Turn that runs.
    pub fn enqueue(&self, text: &str) -> ItemId {
        let request = self.client.request(RequestBody::ThreadSend {
            thread_id: self.thread_id.clone(),
            text: text.to_owned(),
            follow_up: Some(FollowUp::Queue),
            attachments: Vec::new(),
        });
        match outcome(&self.client, request) {
            Outcome::Result(ResponseBody::ThreadSent {
                item_id,
                queued: true,
            }) => item_id,
            other => panic!("the message wasn't queued: {other:?}"),
        }
    }

    /// Asks to change what the Thread runs on.
    pub fn try_set(&self, options: ThreadOptions) -> Outcome {
        let request = self.client.request(RequestBody::ThreadSetOptions {
            thread_id: self.thread_id.clone(),
            options,
            on_background_work: None,
        });
        outcome(&self.client, request)
    }

    /// Changes what the Thread runs on.
    pub fn set(&self, options: ThreadOptions) -> Thread {
        match self.try_set(options) {
            Outcome::Result(ResponseBody::ThreadOptionsSet { thread }) => *thread,
            other => panic!("the options weren't set: {other:?}"),
        }
    }

    pub fn try_fresh_session(&self) -> Outcome {
        let request = self.client.request(RequestBody::ThreadFreshSession {
            thread_id: self.thread_id.clone(),
            on_background_work: None,
        });
        outcome(&self.client, request)
    }

    pub fn try_fork(&self, item_id: ItemId, title: Option<&str>) -> Outcome {
        let request = self.client.request(RequestBody::ThreadFork {
            thread_id: self.thread_id.clone(),
            item_id,
            title: title.map(str::to_owned),
        });
        outcome(&self.client, request)
    }

    pub fn fork(&self, item_id: ItemId, title: Option<&str>) -> Thread {
        match self.try_fork(item_id, title) {
            Outcome::Result(ResponseBody::ThreadForked { thread }) => *thread,
            other => panic!("the Thread wasn't forked: {other:?}"),
        }
    }

    pub fn try_rewind(&self, target_item_id: ItemId) -> Outcome {
        let request = self.client.request(RequestBody::ThreadRewind {
            thread_id: self.thread_id.clone(),
            target_item_id,
            mode: RewindMode::ConversationOnly,
        });
        outcome(&self.client, request)
    }

    pub fn rewind(&self, target_item_id: ItemId) -> RewindId {
        match self.try_rewind(target_item_id) {
            Outcome::Result(ResponseBody::ThreadRewound { rewind_id }) => rewind_id,
            other => panic!("the Thread wasn't rewound: {other:?}"),
        }
    }

    pub fn interrupt(&self) {
        let request = self.client.request(RequestBody::ThreadInterrupt {
            thread_id: self.thread_id.clone(),
        });
        assert_eq!(
            outcome(&self.client, request),
            Outcome::Result(ResponseBody::ThreadInterruptRequested)
        );
    }

    pub fn state(&self) -> ThreadState {
        self.thread().state
    }

    /// The Thread as Steady lists it.
    pub fn thread(&self) -> Thread {
        let request = self.client.request(RequestBody::ThreadList);
        match outcome(&self.client, request) {
            Outcome::Result(ResponseBody::ThreadList { threads }) => {
                let mut threads = threads.into_iter();
                threads.find(|thread| thread.id == self.thread_id).unwrap()
            }
            other => panic!("not a list of Threads: {other:?}"),
        }
    }

    /// The subscription to the Thread's log.
    pub fn subscription(&self) -> SubscriptionId {
        self.subscription_id
    }

    /// The items the subscription has so far.
    pub fn items(&self) -> Vec<Item> {
        self.client
            .thread_log(self.subscription_id)
            .map(|(_, items)| items.as_slice().to_vec())
            .unwrap_or_default()
    }

    /// Follows the log until its items pass `done`, and returns them.
    pub fn wait_until(&self, what: &str, done: impl Fn(&[Item]) -> bool) -> Vec<Item> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let items = self.items();
            if done(&items) {
                return items;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if self.client.events().recv_timeout(left).is_err() {
                panic!("{what} never came: {:#?}", shape(&items));
            }
        }
    }

    /// Follows the log until `count` Turns have finished, and returns its items.
    pub fn wait_for_turns(&self, count: usize) -> Vec<Item> {
        self.wait_until("the end of the Turn", |items| {
            outcomes(items).len() == count
        })
    }

    /// Follows the log until the agent has said `text` in a message.
    pub fn wait_for_text(&self, text: &str) {
        self.wait_until(text, |items| {
            shape(items).iter().any(|item| item.contains(text))
        });
    }
}

pub fn outcomes(items: &[Item]) -> Vec<TurnOutcome> {
    items
        .iter()
        .filter_map(|item| match item.kind {
            ItemKind::TurnFinished { outcome } => Some(outcome),
            _ => None,
        })
        .collect()
}

/// Each item in brief: its kind, and what it says.
pub fn shape(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .map(|item| match &item.kind {
            ItemKind::TurnStarted { cause } => match cause {
                stead_protocol::thread_log::TurnCause::Message => "started".to_owned(),
                stead_protocol::thread_log::TurnCause::BackgroundWork { finished } => {
                    format!("started (background: {})", finished.len())
                }
                stead_protocol::thread_log::TurnCause::Harness => "started (harness)".to_owned(),
            },
            ItemKind::TurnFinished { outcome } => match outcome {
                TurnOutcome::Completed => "completed".to_owned(),
                TurnOutcome::Failed => "failed".to_owned(),
                TurnOutcome::Interrupted { reason } => format!("interrupted: {reason:?}"),
            },
            ItemKind::UserMessage { text, .. } => format!("user: {text}"),
            ItemKind::AssistantMessage { text } => format!("assistant: {text}"),
            ItemKind::Reasoning { text } => format!("reasoning: {text}"),
            ItemKind::ToolCall {
                tool_name,
                output,
                status,
                ..
            } => format!("{tool_name}: {output} ({status:?})"),
            ItemKind::ApprovalRequest {
                request_id, title, ..
            } => format!("approval({request_id}): {title}"),
            ItemKind::Question {
                request_id,
                prompts,
                ..
            } => format!("question({request_id}): {}", prompts.len()),
            ItemKind::SubagentStarted {
                description,
                status,
                ..
            } => format!("subagent: {description} ({status:?})"),
            ItemKind::Plan { text } => format!("plan: {text}"),
            ItemKind::TodoList { todos } => format!("todos: {}", todos.len()),
            ItemKind::ContextUsage {
                used_tokens,
                window_tokens,
            } => format!("context: {used_tokens}/{window_tokens:?}"),
            ItemKind::Unknown { name, .. } => format!("unknown: {name}"),
            ItemKind::Notice { text, .. } => format!("notice: {text}"),
            ItemKind::ProfileChanged {
                from_profile,
                to_profile,
                switch,
            } => format!("profile: {from_profile} to {to_profile} ({switch:?})"),
            ItemKind::FreshSession => "fresh session".to_owned(),
            ItemKind::Handoff {
                from_session_index,
                to_session_index,
                reason,
                ..
            } => format!("handoff: {reason:?} {from_session_index:?} to {to_session_index}"),
            ItemKind::ForkOrigin {
                parent_thread_id,
                parent_item_id,
            } => format!("fork_origin: {parent_thread_id}@{parent_item_id}"),
            ItemKind::Rewind {
                rewind_id,
                target_item_id,
            } => format!("rewind({rewind_id}): {target_item_id}"),
            kind => format!("{kind:?}"),
        })
        .collect()
}

pub fn says(text: &str) -> TurnSpec {
    TurnSpec::new().with_action(Action::text([text]))
}

/// Turns that say these texts.
pub fn turns(texts: &[&str]) -> Scenario {
    let texts = texts.iter();
    texts.fold(Scenario::claude(), |scenario, text| {
        scenario.with_turn(says(text))
    })
}

pub fn on_profile(slug: &str) -> ThreadOptions {
    ThreadOptions {
        profile: Some(slug.to_owned()),
        ..ThreadOptions::default()
    }
}
