//! Seam 1 tests for notifications: what a sink is told to show and to take away while a real Steady
//! drives fake Harnesses, and where clicks go. The rules themselves have golden tests beside them.

mod common;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower};
use common::{Home, build, outcome, wait_for};
use serde_json::{Value, json};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_daemon::database::open_requests::{self, RequestStatus, ResolvedBy};
use stead_daemon::notifications::decision::Notification;
use stead_daemon::notifications::sink::{BackendState, BackendStatus, OnClick, Sink};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnResultSpec, TurnSpec};
use stead_harness::request::RequestId as HarnessRequest;
use stead_protocol::Timestamp;
use stead_protocol::handshake::ClientKind;
use stead_protocol::notification::{CLICKS_CAPABILITY, NotificationClicked, NotificationObject};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::thread_log::{ApprovalOptionId, HarnessRequestId, Item, ItemKind, ThreadId};

/// What the wait after the last of the Background work comes to.
const GRACE: Duration = Duration::from_secs(10);

/// Long enough for a notification that shouldn't come to come anyway.
const A_WHILE: Duration = Duration::from_millis(300);

/// A sink that notes what it is told.
#[derive(Clone, Default)]
struct Desktop {
    told: Arc<Mutex<Vec<String>>>,
    on_click: Arc<Mutex<Option<OnClick>>>,
}

impl Sink for Desktop {
    fn deliver(&self, _: &str, notification: &Notification) {
        let Notification { title, body, .. } = notification;
        let line = format!("{title}: {}", body.replace('\n', " / "));
        self.told.lock().unwrap().push(line);
    }

    fn withdraw(&self, _: &str, _: &NotificationObject) {
        self.told.lock().unwrap().push("withdrawn".to_owned());
    }

    fn status(&self) -> BackendStatus {
        BackendStatus {
            backend: "test",
            state: BackendState::Ready {
                server: "Desktop".to_owned(),
            },
        }
    }
}

impl Desktop {
    fn options(&self, home: &Home) -> Options {
        let desktop = self.clone();
        Options {
            requests: Arc::new(SteadyRequests),
            notification_sinks: Arc::new(move |context| {
                *desktop.on_click.lock().unwrap() = Some(context.on_click);
                vec![Box::new(desktop.clone())]
            }),
            ..home.options()
        }
    }

    fn told(&self) -> Vec<String> {
        self.told.lock().unwrap().clone()
    }

    /// Waits until it has been told exactly this since the last time.
    #[track_caller]
    fn wait_for(&self, expected: &[&str]) {
        wait_for(&format!("{expected:?}, not {:?}", self.told()), || {
            (self.told().len() >= expected.len()).then_some(())
        });
        assert_eq!(*self.told.lock().unwrap(), expected);
        self.told.lock().unwrap().clear();
    }

    /// Checks that nothing more comes.
    #[track_caller]
    fn stays_quiet(&self) {
        thread::sleep(A_WHILE);
        assert_eq!(self.told(), [""; 0]);
    }

    fn click(&self, thread_id: &ThreadId) -> NotificationClicked {
        let click = NotificationClicked {
            object: NotificationObject::Thread {
                thread_id: thread_id.clone(),
            },
            needs_you_id: None,
            activation_token: Some("token".to_owned()),
        };
        (self.on_click.lock().unwrap().as_ref().unwrap())(click.clone());
        click
    }
}

/// A `claude` that does what a test says as it goes along. It answers each message with the lines
/// that the test [scripted](Self::script) for it. Between Turns, it prints what the test has it
/// [emit](Self::emit).
struct Puppet {
    dir: PathBuf,
}

impl Puppet {
    fn install(home: &Home) -> Self {
        let dir = home.root().join("puppet");
        fs::create_dir_all(&dir).unwrap();
        home.install(&format!(
            r#"
dir="{dir}"
name=
answer() {{
    req_id=$(printf '%s' "$1" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":%s}}}}\n' "$req_id" "$2"
}}
while IFS= read -r line; do
    case "$line" in
        *'"type":"control_response"'*) ;;
        *'"subtype":"initialize"'*)
            answer "$line" '{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":[],"commands":[],"models":[]}}' ;;
        *'"subtype":"get_settings"'*)
            answer "$line" '{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}' ;;
        *'"type":"control_request"'*)
            answer "$line" '{{}}' ;;
        *'"type":"user"'*)
            uuid=$(printf '%s' "$line" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
            text=$(printf '%s' "$line" | sed -n 's/.*"text":"\([^"]*\)".*/\1/p')
            printf '{{"type":"system","subtype":"init","session_id":"s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"s","message":{{"role":"user","content":[{{"type":"text","text":"%s"}}]}}}}\n' "$uuid" "$text"
            cat "$dir/$text"
            if [ -z "$name" ]; then
                name=$text
                # It ends with the process that it belongs to.
                (
                    next=1
                    while kill -0 $$ 2>/dev/null; do
                        if [ -f "$dir/$name.$next" ]; then
                            cat "$dir/$name.$next"
                            next=$((next + 1))
                        else
                            sleep 0.02
                        fi
                    done
                ) &
            fi ;;
    esac
done
"#,
            dir = dir.display(),
        ));
        Self { dir }
    }

    /// What it answers the message `text` with.
    fn script(&self, text: &str, lines: &[Value]) {
        fs::write(self.dir.join(text), joined(lines)).unwrap();
    }

    /// Has the process whose first message was `first` print these lines, once it has printed those
    /// of the calls before. `number` counts the calls for that process from 1.
    fn emit(&self, first: &str, number: usize, lines: &[Value]) {
        let unfinished = self.dir.join("unfinished");
        fs::write(&unfinished, joined(lines)).unwrap();
        fs::rename(unfinished, self.dir.join(format!("{first}.{number}"))).unwrap();
    }
}

fn joined(lines: &[Value]) -> String {
    lines.iter().map(|line| format!("{line}\n")).collect()
}

/// The Turn's answer, and its end.
fn answers(text: &str) -> Vec<Value> {
    vec![
        json!({"type": "assistant", "uuid": format!("a-{text}"), "session_id": "s", "message": {
            "id": format!("m-{text}"), "role": "assistant", "model": "claude-haiku-5-5",
            "content": [{"type": "text", "text": text}], "stop_reason": "end_turn"}}),
        json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 1,
            "session_id": "s", "result": text}),
    ]
}

/// The Background work that runs from here on, by each entry's `task_type`.
fn background(task_types: &[&str]) -> Value {
    let task = |(at, task_type): (usize, &&str)| {
        json!({"task_id": format!("bg-{at}-{task_type}"), "task_type": task_type,
            "description": task_type})
    };
    let tasks: Vec<Value> = task_types.iter().enumerate().map(task).collect();
    json!({"type": "system", "subtype": "background_tasks_changed", "tasks": tasks})
}

/// The start of a Turn that no message started.
fn wakes_up() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": "s",
        "claude_code_version": "2.1.348", "user_message_uuids": []})
}

fn with(first: Value, rest: Vec<Value>) -> Vec<Value> {
    std::iter::once(first).chain(rest).collect()
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        refused => panic!("refused: {refused:?}"),
    }
}

fn titled(home: &Home, title: &str) -> Follower {
    let thread = Follower::of_a_new_thread(home);
    let rename = RequestBody::ThreadRename {
        thread_id: thread.thread_id.clone(),
        title: Some(title.to_owned()),
    };
    assert_eq!(result(&thread.client, rename), ResponseBody::ThreadRenamed);
    thread
}

/// Makes `child` a Delegated thread of `parent`, as no request does yet.
fn delegate(steady: &RunningSteady, parent: &ThreadId, child: &ThreadId) {
    let parent = json!({"type": "delegated", "thread_id": parent.as_str()}).to_string();
    let child = child.clone();
    steady
        .database()
        .write(move |tx| {
            tx.execute(
                "UPDATE threads SET parent = ?2 WHERE id = ?1",
                [child.as_str(), &parent],
            )
        })
        .unwrap();
}

/// Waits until Steady knows of Background work of these many entries.
fn wait_for_background(steady: &RunningSteady, thread_id: &ThreadId, entries: usize) {
    wait_for("the Background work", || {
        let mapping = steady
            .database()
            .read(|it| stead_daemon::database::harness_sessions::mapping(it, thread_id))
            .unwrap();
        let report = serde_json::to_value(mapping.background_work()).unwrap();
        let running = report["entries"].as_array().map_or(0, Vec::len);
        (running == entries).then_some(())
    });
}

fn view(client: &Client, thread_id: &ThreadId, focused: bool, last_input: Timestamp) {
    let body = RequestBody::ViewActivity {
        object: ViewedObject::Thread {
            thread_id: thread_id.clone(),
        },
        focused,
        last_input,
    };
    assert_eq!(result(client, body), ResponseBody::ViewActivityNoted);
}

fn approval(request_id: &str) -> TurnSpec {
    let input = json!({ "command": "rm -rf target" });
    let spec = ApprovalSpec {
        request_id: Some(request_id.to_owned()),
        tool_use_id: "toolu_1".to_owned(),
        tool_name: "Bash".to_owned(),
        title: Some("Run a command".to_owned()),
        decision_reason: None,
        input: input.clone(),
        permission_suggestions: Vec::new(),
        suppress_always_allow_rule: false,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: None,
    };
    TurnSpec::new()
        .with_action(Action::text(["I need to clean up."]))
        .with_action(Action::tool_use("toolu_1", "Bash", input))
        .with_action(Action::Approval(spec))
}

fn allow(thread: &Follower, request_id: &str) -> RequestBody {
    RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new(request_id),
        option_id: ApprovalOptionId::new("allow"),
        message: None,
    }
}

#[test]
fn a_finished_turn_notifies_at_once_and_says_what_still_runs() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let _steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Build");

    puppet.script("one", &answers("It builds."));
    thread.send("one");
    desktop.wait_for(&["Build: Turn finished / It builds."]);

    let running = background(&["local_bash", "local_bash", "monitor_ws"]);
    puppet.script("two", &with(running, answers("Benchmarks run.")));
    thread.send("two");
    desktop.wait_for(&[
        "Build: Turn finished, 2 commands and 1 monitor still running / Benchmarks run.",
    ]);

    // Their end is no news.
    puppet.emit("one", 1, &[background(&[])]);
    home.advance_clock(GRACE * 2);
    desktop.stays_quiet();
}

#[test]
fn a_turn_with_subagents_in_the_background_is_finished_when_the_one_they_start_ends() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Research");

    let agents = background(&["local_agent", "local_bash"]);
    puppet.script("go", &with(agents, answers("Two agents look into it.")));
    thread.send("go");
    thread.wait_for_turns(1);
    // However long it takes.
    home.advance_clock(GRACE * 100);
    desktop.stays_quiet();

    // The first ends, and the Turn that takes its report starts another.
    puppet.emit("go", 1, &[background(&["local_bash"])]);
    wait_for_background(&steady, &thread.thread_id, 1);
    home.advance_clock(GRACE / 2);
    let another = background(&["remote_agent", "local_bash"]);
    let turn = with(another, answers("One is left."));
    puppet.emit("go", 2, &with(wakes_up(), turn));
    thread.wait_for_turns(2);
    home.advance_clock(GRACE * 2);
    desktop.stays_quiet();

    puppet.emit("go", 3, &[background(&["local_bash"])]);
    puppet.emit("go", 4, &with(wakes_up(), answers("All done.")));
    desktop.wait_for(&["Research: Turn finished, 1 command still running / All done."]);
    home.advance_clock(GRACE * 2);
    desktop.stays_quiet();
}

#[test]
fn a_held_turn_goes_out_ten_seconds_after_the_last_subagent_also_over_a_restart() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Research");
    let agent = background(&["local_agent"]);
    puppet.script("go", &with(agent, answers("An agent looks into it.")));
    thread.send("go");
    thread.wait_for_turns(1);
    wait_for_background(&steady, &thread.thread_id, 1);

    // Held over a restart.
    let thread_id = thread.stop_with(steady);
    let steady = home.start(desktop.options(&home));
    desktop.stays_quiet();

    // And so is the wait after it, which goes on from where it was.
    puppet.emit("go", 1, &[background(&[])]);
    wait_for_background(&steady, &thread_id, 0);
    wait_for("the wait", || {
        steady
            .database()
            .read(|it| stead_daemon::database::turn_ends::get(it, &thread_id))
            .unwrap()
            .due_at
    });
    home.advance_clock(GRACE - Duration::from_secs(1));
    desktop.stays_quiet();
    drop(steady);
    let steady = home.start(desktop.options(&home));
    desktop.stays_quiet();
    home.advance_clock(Duration::from_secs(1));
    desktop.wait_for(&["Research: Turn finished / An agent looks into it."]);

    drop(steady);
    let _steady = home.start(desktop.options(&home));
    desktop.stays_quiet();
}

#[test]
fn a_subagent_that_ends_around_the_end_of_the_turn_leaves_time_for_a_turn_of_its_own() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let _steady = home.start(desktop.options(&home));

    // Right before it, and right after it in one go.
    let (runs, none) = (background(&["local_agent"]), background(&[]));
    let before = [vec![runs.clone(), none.clone()], answers("Started.")].concat();
    let after = [vec![runs], answers("Started."), vec![none]].concat();
    for (name, lines) in [("before", before), ("after", after)] {
        let thread = titled(&home, name);
        puppet.script(name, &lines);
        thread.send(name);
        thread.wait_for_turns(1);
        desktop.stays_quiet();
        puppet.emit(name, 1, &with(wakes_up(), answers("It worked.")));
        desktop.wait_for(&[&format!("{name}: Turn finished / It worked.")]);
    }
}

#[test]
fn a_subagent_that_ends_while_steady_is_away_leaves_time_too() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Research");
    puppet.script("go", &[]);
    thread.send("go");
    let is_start = |item: &Item| matches!(item.kind, ItemKind::TurnStarted { .. });
    thread.wait_until("the start of the Turn", |items| items.iter().any(is_start));
    let thread_id = thread.stop_with(steady);

    let agent = background(&["local_agent"]);
    puppet.emit("go", 1, &with(agent, answers("An agent looks into it.")));
    puppet.emit("go", 2, &[background(&[])]);
    let steady = home.start(desktop.options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    thread.wait_for_turns(1);
    wait_for_background(&steady, &thread.thread_id, 0);
    desktop.stays_quiet();
    home.advance_clock(GRACE);
    desktop.wait_for(&["Research: Turn finished / An agent looks into it."]);
}

#[test]
fn a_message_of_the_owners_takes_the_place_of_a_held_turn() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Research");
    let agent = background(&["local_agent"]);
    puppet.script("go", &with(agent, answers("An agent looks into it.")));
    thread.send("go");
    thread.wait_for_turns(1);

    // This Turn is held by the same Subagent.
    puppet.script("more", &answers("Noted."));
    thread.send("more");
    thread.wait_for_turns(2);
    desktop.stays_quiet();
    puppet.emit("go", 1, &[background(&[])]);
    wait_for_background(&steady, &thread.thread_id, 0);
    wait_for("the notification", || {
        home.advance_clock(GRACE);
        (!desktop.told().is_empty()).then_some(())
    });
    desktop.wait_for(&["Research: Turn finished / Noted."]);
}

#[test]
fn a_turn_that_a_queued_message_follows_isnt_finished() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let _steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Queue");
    puppet.script("one", &[]);
    puppet.script("two", &answers("Both are done."));
    thread.send("one");
    thread.wait_until("the start of the Turn", |items| {
        let is_start = |item: &Item| matches!(item.kind, ItemKind::TurnStarted { .. });
        items.iter().any(is_start)
    });
    thread.enqueue("two");
    puppet.emit("one", 1, &answers("One is done."));
    desktop.wait_for(&["Queue: Turn finished / Both are done."]);
    desktop.stays_quiet();
}

#[test]
fn approvals_notify_at_once_and_go_when_any_client_answers() {
    let home = Home::new();
    let desktop = Desktop::default();
    let scenario = Scenario::claude().with_turn(approval("req-1"));
    let _claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Clean");
    // Also while the user looks at the Thread.
    view(&thread.client, &thread.thread_id, true, home.now());

    thread.send("Clean up");
    desktop.wait_for(&["Clean: Approval needed: Run a command / I need to clean up."]);
    let other = Follower::follow(home.connect().0, thread.thread_id.clone());
    let allowed = result(&other.client, allow(&other, "req-1"));
    assert_eq!(allowed, ResponseBody::ApprovalAnswered);
    // The user still looks at it when the Turn finishes.
    thread.wait_for_turns(1);
    desktop.wait_for(&["withdrawn"]);
    desktop.stays_quiet();
}

#[test]
fn a_background_subagents_approval_notifies_while_the_turn_is_held() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let _steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Research");
    let agent = background(&["local_agent"]);
    puppet.script("go", &with(agent, answers("An agent looks into it.")));
    thread.send("go");
    thread.wait_for_turns(1);
    desktop.stays_quiet();

    let asks = json!({"type": "control_request", "request_id": "req-bg", "request": {
        "subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_bg",
        "title": "Fetch a page", "input": {"command": "curl example.com"}}});
    puppet.emit("go", 1, &[asks]);
    desktop.wait_for(&["Research: Approval needed: Fetch a page / An agent looks into it."]);
    let allowed = result(&thread.client, allow(&thread, "req-bg"));
    assert_eq!(allowed, ResponseBody::ApprovalAnswered);
    desktop.wait_for(&["withdrawn"]);
}

#[test]
fn a_turn_is_held_until_its_delegated_threads_are_done_which_send_none_themselves() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let parent = titled(&home, "Parent");
    let child = titled(&home, "Child");
    delegate(&steady, &parent.thread_id, &child.thread_id);

    // The child's own command counts for it, as every kind does.
    let command = background(&["local_bash"]);
    puppet.script("task", &with(command, answers("Half done.")));
    child.send("task");
    child.wait_for_turns(1);
    puppet.script("plan", &answers("I handed it on."));
    parent.send("plan");
    parent.wait_for_turns(1);
    home.advance_clock(GRACE * 3);
    desktop.stays_quiet();

    puppet.emit(
        "task",
        1,
        &with(background(&[]), with(wakes_up(), answers("Done."))),
    );
    child.wait_for_turns(2);
    desktop.stays_quiet();
    // The child is done after its wait, and then the parent has its own, in which it is told.
    let turn_end = |thread_id: &ThreadId| {
        let end = steady
            .database()
            .read(|it| stead_daemon::database::turn_ends::get(it, thread_id));
        end.unwrap()
    };
    home.advance_clock(GRACE);
    wait_for("the end of the task", || {
        turn_end(&child.thread_id).task_done.then_some(())
    });
    wait_for("the parent's wait", || turn_end(&parent.thread_id).due_at);
    desktop.stays_quiet();
    puppet.script("results", &answers("Everything is done."));
    parent.send("results");
    desktop.wait_for(&["Parent: Turn finished / Everything is done."]);

    // What the owner has the child do now is the owner's to know.
    puppet.script("again", &answers("As you wish."));
    child.send("again");
    desktop.wait_for(&["Child: Turn finished / As you wish."]);
    home.advance_clock(GRACE * 3);
    desktop.stays_quiet();
}

#[test]
fn an_archived_delegated_thread_is_done_and_works_for_the_owner_from_then_on() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let (parent, child) = (titled(&home, "Parent"), titled(&home, "Child"));
    delegate(&steady, &parent.thread_id, &child.thread_id);
    let command = background(&["local_bash"]);
    puppet.script("task", &with(command, answers("Half done.")));
    child.send("task");
    child.wait_for_turns(1);

    let archive = RequestBody::ThreadArchive {
        thread_id: child.thread_id.clone(),
    };
    assert_eq!(result(&child.client, archive), ResponseBody::ThreadArchived);
    puppet.script("plan", &answers("Never mind the child."));
    parent.send("plan");
    desktop.wait_for(&["Parent: Turn finished / Never mind the child."]);
    puppet.script("again", &answers("As you wish."));
    child.send("again");
    desktop.wait_for(&["Child: Turn finished / As you wish."]);
}

#[test]
fn a_failed_delegated_thread_notifies_and_holds_nobody_up() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    let steady = home.start(desktop.options(&home));
    let parent = titled(&home, "Parent");
    let child = titled(&home, "Child");
    delegate(&steady, &parent.thread_id, &child.thread_id);

    let failed = json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
        "num_turns": 1, "session_id": "s", "errors": ["the API is down"]});
    puppet.script("task", &[failed]);
    child.send("task");
    child.wait_for_turns(1);
    wait_for("the failure", || {
        let told = desktop.told();
        (told.len() == 1 && told[0].starts_with("Child: Failed")).then_some(())
    });
    desktop.told.lock().unwrap().clear();
    puppet.script("plan", &answers("It failed."));
    parent.send("plan");
    desktop.wait_for(&["Parent: Turn finished / It failed."]);
}

#[test]
fn a_delegated_threads_question_goes_when_the_parents_agent_answers() {
    let home = Home::new();
    let desktop = Desktop::default();
    let scenario = Scenario::claude().with_turn(TurnSpec::new().with_action(Action::Question {
        request_id: Some("q-1".to_owned()),
        tool_use_id: "toolu_ask".to_owned(),
        questions: vec![json!({"question": "Which branch?", "header": "Branch",
                "multiSelect": false, "options": [{"label": "main"}, {"label": "next"}]})],
        timeout_ms: None,
    }));
    let _claude = FakeClaude::install(&home, &scenario);
    let steady = home.start(desktop.options(&home));
    let (parent, child) = (titled(&home, "Parent"), titled(&home, "Child"));
    delegate(&steady, &parent.thread_id, &child.thread_id);
    child.send("Go");
    desktop.wait_for(&["Child: Question: Branch"]);

    // As the parent's agent will.
    let (child_id, now) = (child.thread_id.clone(), home.now());
    let by = ResolvedBy::Thread {
        thread_id: parent.thread_id.clone(),
    };
    steady
        .database()
        .write(move |tx| {
            let request = HarnessRequest::new("q-1");
            let status = RequestStatus::Answered;
            open_requests::resolve(tx, &child_id, &request, status, Some(&by), now)
        })
        .unwrap();
    desktop.wait_for(&["withdrawn"]);
}

#[test]
fn a_notification_goes_when_the_user_turns_to_the_thread_or_deletes_it() {
    let home = Home::new();
    let desktop = Desktop::default();
    let turn = |text: &str| TurnSpec::new().with_action(Action::text([text]));
    let failed = turn("Hm.").with_result(TurnResultSpec::failed("overloaded"));
    let scenario = Scenario::claude()
        .with_turn(turn("One."))
        .with_turn(turn("Two."))
        .with_turn(turn("Three."))
        .with_turn(failed);
    let _claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(desktop.options(&home));
    let thread = titled(&home, "Chat");
    let look = |focused, last_input| view(&thread.client, &thread.thread_id, focused, last_input);

    thread.send("1");
    desktop.wait_for(&["Chat: Turn finished / One."]);
    look(true, home.now());
    desktop.wait_for(&["withdrawn"]);

    // Nothing shows for what the user is looking at.
    thread.send("2");
    thread.wait_for_turns(2);
    desktop.stays_quiet();

    // After two minutes without input, they may be away.
    home.advance_clock(Duration::from_secs(121));
    thread.send("3");
    desktop.wait_for(&["Chat: Turn finished / Three."]);
    look(false, home.now());
    desktop.stays_quiet();
    thread.send("4");
    wait_for("the failure", || {
        desktop
            .told()
            .iter()
            .any(|it| it.starts_with("Chat: Failed"))
            .then_some(())
    });
    desktop.told.lock().unwrap().clear();

    let delete = RequestBody::ThreadDelete {
        thread_id: thread.thread_id.clone(),
        remove_worktree: false,
    };
    assert_eq!(result(&thread.client, delete), ResponseBody::ThreadDeleted);
    desktop.wait_for(&["withdrawn"]);
}

#[test]
fn a_settings_error_notifies_until_it_is_fixed_and_the_switches_count_at_once() {
    let home = Home::new();
    let desktop = Desktop::default();
    let puppet = Puppet::install(&home);
    home.configure("log = 1");
    let _steady = home.start(desktop.options(&home));
    desktop.wait_for(&["steady.toml was refused: line 1: `log` has to be a table"]);
    home.configure("[notifications]\nturn_finished = false");
    desktop.wait_for(&["withdrawn"]);

    let thread = titled(&home, "Quiet");
    puppet.script("one", &answers("One."));
    thread.send("one");
    thread.wait_for_turns(1);
    desktop.stays_quiet();
}

/// A client that says whether it takes clicks.
fn client(home: &Home, takes_clicks: bool) -> Client {
    let mut config = ClientConfig::local(build(), ClientKind::Stead);
    if takes_clicks {
        config.capabilities.insert(CLICKS_CAPABILITY.to_owned());
    }
    let socket = home.paths().socket();
    let client = Client::with_dialer(config, Backoff::default(), move || {
        Connection::unix(std::os::unix::net::UnixStream::connect(&socket)?)
    });
    let connected = common::next_event(&client);
    assert!(matches!(connected, ClientEvent::Connected { .. }));
    client
}

#[track_caller]
fn next_click(client: &Client) -> NotificationClicked {
    wait_for("a click", || match client.events().try_recv() {
        Ok(ClientEvent::NotificationClicked { click }) => Some(click),
        _ => None,
    })
}

#[test]
fn a_click_goes_to_the_client_used_last_or_waits_for_one() {
    let home = Home::new();
    let desktop = Desktop::default();
    let _steady = home.start(desktop.options(&home));
    let thread_id = ThreadId::new("t");

    // One that takes no clicks, such as a `stead` command, doesn't get in the way.
    let command = client(&home, false);
    view(&command, &thread_id, true, home.now());
    let waiting = desktop.click(&thread_id);
    let first = client(&home, true);
    assert_eq!(next_click(&first), waiting);

    let second = client(&home, true);
    view(&second, &thread_id, false, home.now());
    home.advance_clock(Duration::from_secs(1));
    view(&first, &thread_id, false, home.now());
    let click = desktop.click(&ThreadId::new("for the first"));
    assert_eq!(next_click(&first), click);
    home.advance_clock(Duration::from_secs(1));
    view(&second, &thread_id, false, home.now());
    let click = desktop.click(&ThreadId::new("for the second"));
    assert_eq!(next_click(&second), click);
}
