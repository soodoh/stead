//! Seam 1 tests for #468: safe process replacement around Background work (deferred profile
//! settings reload + Apply now, profile switch refusal/wait/restart/cancel/now, Fresh session
//! refusal/stop/keep, NotReported acting as none) and lost Background work reporting/recovery
//! (notice + note from Stead, Subagent auto-resume under setting & 3-in-a-row cap, internal
//! resume-any-lost-work option, and owner-stopped work never resuming).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::claude::{FakeClaude, Follower, on_profile, outcomes, says, session_after, shape};
use common::pi::{FakePi, pi_scenario};
use common::{Home, kind_of, next_event, outcome, wait_for, write_script};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::{WriteTx, threads};
use stead_daemon::notifications::NotificationFact;
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_fake_harness::Scenario;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexChange;
use stead_protocol::request::{
    ErrorCode, ErrorDetails, FreshSessionBackgroundWork, Outcome, ProfileSwitchTiming, RequestBody,
    RequestError, ResponseBody,
};
use stead_protocol::server::Principal;
use stead_protocol::settings::SETTINGS_STATUS_KIND;
use stead_protocol::thread::{
    BackgroundWork, BackgroundWorkId, BackgroundWorkKind, THREAD_RECORD_KIND, ThreadState,
};
use stead_protocol::thread_log::{
    Item, ItemKind, MessageSender, NoticeLevel, SteadReason, SteadReasonKind, ThreadId, TurnOutcome,
};

const OPENING: &str = "[Stead] This is an automatic message, not from the user.";
const COMPLETED: TurnOutcome = TurnOutcome::Completed;

/// How long the Harness has to start a Turn for Background work that has ended.
const GRACE: Duration = Duration::from_secs(10);

/// Long enough for a process that mustn't end yet to end anyway.
const A_WHILE: Duration = Duration::from_millis(300);

type Call = Box<dyn FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) + Send>;

#[derive(Clone, Default)]
struct Internal {
    next: Arc<Mutex<Option<Call>>>,
}

impl Requests for Internal {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        if body == RequestBody::TestIncrement {
            let call = self.next.lock().unwrap().take().unwrap();
            call(tx, profiles, now);
            return Ok(Outcome::Result(ResponseBody::TestIncremented { count: 0 }));
        }
        SteadyRequests.apply(tx, principal, body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

impl Internal {
    fn options(&self, home: &Home) -> Options {
        Options {
            requests: Arc::new(self.clone()),
            ..home.options()
        }
    }

    fn call<T: Send + 'static>(
        &self,
        thread: &Follower,
        call: impl FnOnce(&mut WriteTx<'_>, &Profiles, Timestamp) -> rusqlite::Result<T>
        + Send
        + 'static,
    ) -> T {
        let result = Arc::new(Mutex::new(None));
        let returned = Arc::clone(&result);
        *self.next.lock().unwrap() = Some(Box::new(move |tx, profiles, now| {
            *returned.lock().unwrap() = Some(call(tx, profiles, now).unwrap());
        }));
        let request = thread.client.request(RequestBody::TestIncrement);
        outcome(&thread.client, request);
        let returned = result.lock().unwrap().take();
        returned.unwrap()
    }
}

fn options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

fn refusal(client: &Client, body: RequestBody) -> RequestError {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => error,
        Outcome::Result(result) => panic!("the request succeeded: {result:?}"),
    }
}

fn wait_for_thread_index<T>(
    home: &Home,
    thread_id: &ThreadId,
    what: &str,
    ready: impl Fn(&Value) -> Option<T>,
) -> T {
    let (client, _) = home.connect();
    let sub = client.subscribe_environment_index();
    wait_for(what, || {
        while client.events().try_recv().is_ok() {}
        let (_, records) = client.environment_index(sub)?;
        records
            .get(THREAD_RECORD_KIND, thread_id.as_str())
            .and_then(&ready)
    })
}

fn wait_for_background_entry(home: &Home, thread_id: &ThreadId) {
    wait_for_thread_index(home, thread_id, "one bg entry", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then_some(())
    });
}

fn wait_for_no_background_work(home: &Home, thread_id: &ThreadId) {
    wait_for_thread_index(home, thread_id, "no bg work", |rec| {
        let entries = rec["background_work"]["entries"].as_array();
        entries.is_none_or(Vec::is_empty).then_some(())
    });
}

fn reconfigure(home: &Home, text: &str) {
    let (client, _) = home.connect();
    client.subscribe_environment_index();
    let next_change = || loop {
        if let ClientEvent::EnvironmentIndexChange { change, .. } = next_event(&client)
            && kind_of(&change) == SETTINGS_STATUS_KIND
        {
            break change;
        }
    };
    home.configure("log = 1");
    assert!(matches!(next_change(), IndexChange::Upsert { .. }));
    home.configure(text);
    assert!(matches!(next_change(), IndexChange::Delete { .. }));
}

/// A scripted Claude that launches with controllable Background work, clear (`/clear`),
/// launch counter, env recording, and stdin capture.
struct ScriptedBgClaude {
    dir: PathBuf,
    finish_bg: PathBuf,
    crash_flag: PathBuf,
    tasks_file: PathBuf,
    launches_file: PathBuf,
    stdin_file: PathBuf,
    env_file: PathBuf,
}

impl ScriptedBgClaude {
    fn install_at(path: &Path, initial_tasks_json: &str) -> Self {
        let dir = path.with_file_name(format!(
            "bg-script-{}",
            path.file_name().unwrap().to_string_lossy()
        ));
        fs::create_dir_all(&dir).unwrap();
        let finish_bg = dir.join("finish-bg");
        let crash_flag = dir.join("crash-flag");
        let tasks_file = dir.join("tasks.json");
        let launches_file = dir.join("launches");
        let stdin_file = dir.join("stdin.jsonl");
        let env_file = dir.join("env");
        fs::write(&tasks_file, initial_tasks_json).unwrap();
        let log_launch = common::sh_log_launch("$PPID $$", &launches_file.display().to_string());
        let script = format!(
            r#"
trap 'exit 143' TERM
env > "{env}"
{log_launch}
case " $* " in
    *" --mcp-config "*)
        if [ -n "${{STEAD_HOLDER_SOCKET:-}}" ]; then
            printf '{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}\n' | "{steady}" mcp >/dev/null 2>&1 || true
        fi
        ;;
esac
session_id="s-init"
prev=""
for arg in "$@"; do
    if [ "$prev" = "--session-id" ] || [ "$prev" = "--resume" ]; then
        session_id="$arg"
    fi
    prev="$arg"
done
field() {{ printf '%s' "$line" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }}
answer() {{ printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":%s}}}}\n' "$(field request_id)" "$1"; }}
bg_watcher_started=0
start_watcher() {{
    if [ "$bg_watcher_started" -eq 0 ]; then
        bg_watcher_started=1
        # It ends with the process that it belongs to.
        (
            while kill -0 $$ 2>/dev/null; do
                if [ -f "{finish_bg}" ]; then
                    cat "{finish_bg}"
                    rm -f "{finish_bg}"
                fi
                if [ -f "{crash_flag}" ]; then
                    rm -f "{crash_flag}"
                    kill -9 $$ 2>/dev/null || true
                    exit 0
                fi
                sleep 0.02
            done
        ) &
    fi
}}
while IFS= read -r line; do
    printf '%s\n' "$line" >> "{stdin}"
    case "$line" in
        *'"subtype":"initialize"'*)
            answer '{{"claude_code_version":"2.1.348","current_permission_mode":"bypassPermissions","capabilities":["stop_task","background_tasks"],"commands":[],"models":[]}}'
            ;;
        *'"subtype":"get_settings"'*)
            answer '{{"applied":{{"model":"claude-haiku-5-5","effort":"high"}}}}'
            ;;
        *'"type":"control_request"'*)
            answer '{{}}'
            ;;
        *'"/clear"'*)
            uuid=$(field uuid)
            session_id="s-cleared-$$"
            printf '{{"type":"conversation_reset","user_message_uuid":"%s"}}\n' "$uuid"
            printf '{{"type":"system","subtype":"background_tasks_changed","tasks":%s}}\n' "$(cat "{tasks}")"
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":[]}}\n' "$session_id"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"%s","message":{{"role":"user","content":"<command-name>/clear</command-name>"}}}}\n' "$uuid" "$session_id"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":0,"session_id":"%s","result":""}}\n' "$session_id"
            ;;
        *'"type":"user"'*)
            uuid=$(field uuid)
            tasks=$(cat "{tasks}")
            printf '{{"type":"system","subtype":"init","session_id":"%s","claude_code_version":"2.1.348","user_message_uuids":["%s"]}}\n' "$session_id" "$uuid"
            printf '{{"type":"user","uuid":"%s","isReplay":true,"session_id":"%s","message":{{"role":"user","content":[{{"type":"text","text":"echo"}}]}}}}\n' "$uuid" "$session_id"
            if [ -n "$tasks" ] && [ "$tasks" != "[]" ]; then
                printf '{{"type":"system","subtype":"background_tasks_changed","tasks":%s}}\n' "$tasks"
                start_watcher
            fi
            printf '{{"type":"assistant","uuid":"a-%s","session_id":"%s","message":{{"id":"m-%s","role":"assistant","model":"claude-haiku-5-5","content":[{{"type":"text","text":"Reply from %s"}}],"stop_reason":"end_turn"}}}}\n' "$uuid" "$session_id" "$uuid" "$session_id"
            printf '{{"type":"result","subtype":"success","is_error":false,"num_turns":1,"session_id":"%s","result":"Reply from %s"}}\n' "$session_id" "$session_id"
            ;;
    esac
done
"#,
            env = env_file.display(),
            finish_bg = finish_bg.display(),
            crash_flag = crash_flag.display(),
            stdin = stdin_file.display(),
            tasks = tasks_file.display(),
            steady = env!("CARGO_BIN_EXE_steady"),
        );
        write_script(path, &script);
        Self {
            dir,
            finish_bg,
            crash_flag,
            tasks_file,
            launches_file,
            stdin_file,
            env_file,
        }
    }

    fn install(home: &Home, initial_tasks_json: &str) -> Self {
        Self::install_at(&home.claude(), initial_tasks_json)
    }

    fn set_tasks(&self, tasks_json: &str) {
        fs::write(&self.tasks_file, tasks_json).unwrap();
    }

    fn finish_background_work(&self) {
        let nothing = json!({"type": "system", "subtype": "background_tasks_changed", "tasks": []});
        self.emit(&[nothing]);
    }

    /// Has Claude start a Turn by itself, as it does once Background work has ended.
    fn wake_up(&self) {
        self.emit(&[
            json!({"type": "system", "subtype": "init", "session_id": "s-woken",
                "claude_code_version": "2.1.348", "user_message_uuids": []}),
            json!({"type": "assistant", "uuid": "a-woken", "session_id": "s-woken", "message": {
                "id": "m-woken", "role": "assistant", "model": "claude-haiku-5-5",
                "content": [{"type": "text", "text": "It passed"}], "stop_reason": "end_turn"}}),
            json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 1,
                "session_id": "s-woken", "result": "It passed"}),
        ]);
    }

    /// Has the running process print these lines between two Turns.
    fn emit(&self, lines: &[Value]) {
        wait_for("the lines before these", || {
            (!self.finish_bg.exists()).then_some(())
        });
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let unfinished = self.dir.join("unfinished");
        fs::write(&unfinished, text).unwrap();
        fs::rename(unfinished, &self.finish_bg).unwrap();
    }

    fn crash_current(&self) {
        fs::write(&self.crash_flag, "").unwrap();
    }

    /// `(holder_pid, harness_pid, args)` for every launch so far.
    fn launches(&self) -> Vec<(i32, i32, String)> {
        let text = fs::read_to_string(&self.launches_file).unwrap_or_default();
        text.lines()
            .map(|line| {
                let mut parts = line.splitn(3, ' ');
                let holder: i32 = parts.next().unwrap().parse().unwrap();
                let pid: i32 = parts.next().unwrap().parse().unwrap();
                let args = parts.next().unwrap_or("").to_owned();
                (holder, pid, args)
            })
            .collect()
    }

    fn kill_last_holder(&self) {
        let (holder, _, _) = *self.launches().last().unwrap();
        // SAFETY: kill(2) has no Rust memory effects.
        unsafe { libc::kill(holder, libc::SIGKILL) };
    }

    fn env(&self, name: &str) -> Option<String> {
        let env = fs::read_to_string(&self.env_file).unwrap_or_default();
        env.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::to_owned)
    }

    fn stdin_prompts(&self) -> Vec<String> {
        let text = fs::read_to_string(&self.stdin_file).unwrap_or_default();
        text.lines()
            .filter_map(|line| {
                let v: Value = serde_json::from_str(line).ok()?;
                if v["type"] != "user" {
                    return None;
                }
                let blocks = v["message"]["content"].as_array()?;
                let joined = blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                Some(joined)
            })
            .collect()
    }
}

fn notices(items: &[Item]) -> Vec<(NoticeLevel, String)> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Notice { level, text } => Some((*level, text.clone())),
            _ => None,
        })
        .collect()
}

fn stead_messages_in(items: &[Item]) -> Vec<(String, Vec<SteadReason>)> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::UserMessage {
                text,
                withdrawn: false,
                sender: Some(MessageSender::Stead { reasons }),
                ..
            } => Some((text.clone(), reasons.clone())),
            _ => None,
        })
        .collect()
}

fn extract_bg_running_details(error: RequestError) -> Vec<BackgroundWork> {
    assert_eq!(error.code, ErrorCode::BackgroundWorkRunning);
    match error.details {
        Some(ErrorDetails::BackgroundWorkRunning { background_work }) => background_work,
        other => panic!("expected BackgroundWorkRunning details, got {other:?}"),
    }
}

#[test]
fn profile_settings_change_waits_for_background_work_allows_messages_and_apply_now_replaces() {
    // 1. Settings change waits while Background work runs, messages keep going to the old process,
    //    index reports pending settings, reverting clears it, and Apply now replaces at once.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"bg-1","task_type":"local_bash","description":"cargo check"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start bg");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "bg work reported", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });
        assert_eq!(claude.launches().len(), 1);
        assert_eq!(claude.env("RELOAD_TEST"), None);

        // Change profile settings -> must NOT replace the process; index reports pending settings.
        reconfigure(
            &home,
            r#"
[profiles.claude]
harness = "claude"
env = { RELOAD_TEST = "v2" }
"#,
        );
        wait_for_thread_index(
            &home,
            &thread.thread_id,
            "pending_profile_settings",
            |rec| (rec["pending_profile_settings"] == true).then_some(()),
        );
        assert_eq!(claude.launches().len(), 1);
        assert_eq!(home.holder_sockets().len(), 1);

        // Messages keep going to the OLD process while new settings wait.
        thread.send("Still on old");
        thread.wait_for_turns(2);
        assert_eq!(claude.launches().len(), 1);
        assert_eq!(claude.env("RELOAD_TEST"), None);

        // Reverting settings clears `pending_profile_settings`.
        reconfigure(&home, "");
        wait_for_thread_index(&home, &thread.thread_id, "pending cleared", |rec| {
            rec.get("pending_profile_settings").is_none().then_some(())
        });

        // Re-apply settings change, then call `ThreadApplyProfileSettings` (Apply now).
        reconfigure(
            &home,
            r#"
[profiles.claude]
harness = "claude"
env = { RELOAD_TEST = "v2" }
"#,
        );
        wait_for_thread_index(
            &home,
            &thread.thread_id,
            "pending_profile_settings again",
            |rec| (rec["pending_profile_settings"] == true).then_some(()),
        );
        claude.set_tasks("[]");
        assert_eq!(
            result(
                &thread.client,
                RequestBody::ThreadApplyProfileSettings {
                    thread_id: thread.thread_id.clone(),
                },
            ),
            ResponseBody::ThreadProfileSettingsApplied
        );
        wait_for("old process ended after Apply now", || {
            home.holder_sockets().is_empty().then_some(())
        });
        wait_for_thread_index(
            &home,
            &thread.thread_id,
            "pending cleared after Apply now",
            |rec| rec.get("pending_profile_settings").is_none().then_some(()),
        );

        // A Warning notice lists what stopped, and commands alone do NOT resume the Thread.
        let items = thread.wait_until("lost-work notice", |items| {
            notices(items)
                .iter()
                .any(|(lvl, txt)| *lvl == NoticeLevel::Warning && txt.contains("cargo check"))
        });
        assert_eq!(outcomes(&items), [COMPLETED, COMPLETED]);
        assert_eq!(thread.state(), ThreadState::Idle);
        assert_eq!(claude.launches().len(), 1);

        // Next message launches process #2 with the NEW env and delivers the Stead lost-work note.
        thread.send("Now on new");
        let items = thread.wait_for_turns(3);
        assert_eq!(claude.launches().len(), 2);
        assert_eq!(claude.env("RELOAD_TEST").as_deref(), Some("v2"));
        let stead_notes = stead_messages_in(&items);
        assert_eq!(stead_notes.len(), 1);
        assert!(stead_notes[0].0.starts_with(OPENING));
        assert!(stead_notes[0].0.contains("cargo check"));
        assert_eq!(
            stead_notes[0].1,
            [SteadReason {
                kind: SteadReasonKind::LostBackgroundWork,
                threads: Vec::new(),
            }]
        );
        let last_prompt = claude.stdin_prompts().pop().unwrap();
        assert!(last_prompt.contains(OPENING), "{last_prompt}");
        assert!(last_prompt.contains("cargo check"), "{last_prompt}");
        assert!(last_prompt.contains("Now on new"), "{last_prompt}");
    }

    // 2. When Background work finishes naturally, Claude still gets to start its Turn for that.
    //    Then the process is replaced with no lost-work notice, and the next message launches with
    //    the new settings.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"bg-1","task_type":"local_bash","description":"cargo test"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "bg reported", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });

        reconfigure(
            &home,
            r#"
[profiles.claude]
harness = "claude"
env = { RELOAD_TEST = "natural" }
"#,
        );
        wait_for_thread_index(&home, &thread.thread_id, "pending settings", |rec| {
            (rec["pending_profile_settings"] == true).then_some(())
        });

        claude.set_tasks("[]");
        claude.finish_background_work();
        wait_for_no_background_work(&home, &thread.thread_id);
        home.advance_clock(GRACE / 2);
        std::thread::sleep(A_WHILE);
        assert_eq!(home.holder_sockets().len(), 1);
        claude.wake_up();
        thread.wait_for_turns(2);
        wait_for("process replaced after bg finished", || {
            home.holder_sockets().is_empty().then_some(())
        });
        assert!(
            notices(&thread.items()).is_empty(),
            "no lost-work notice when work finished cleanly"
        );

        thread.send("After bg finished");
        let items = thread.wait_for_turns(3);
        assert_eq!(claude.launches().len(), 2);
        assert_eq!(claude.env("RELOAD_TEST").as_deref(), Some("natural"));
        assert!(stead_messages_in(&items).is_empty());
    }
}

#[test]
fn profile_switch_refuses_defers_survives_restart_cancels_and_switches_now() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"bg-1","task_type":"local_bash","description":"dev server"}]"#,
    );
    let work_bin = home.claude().with_file_name("claude-work");
    let work_claude = ScriptedBgClaude::install_at(&work_bin, "[]");
    home.configure(&format!(
        r#"
[profiles.claude]
harness = "claude"

[profiles.work]
harness = "claude"
binary_path = "{}"
home = "~/.claude-work"
"#,
        work_bin.display()
    ));
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start server");
    thread.wait_for_turns(1);
    wait_for_thread_index(&home, &thread.thread_id, "bg running", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then_some(())
    });

    // 1. Plain profile switch refuses with typed error listing what would stop.
    let err = refusal(
        &thread.client,
        RequestBody::ThreadSetOptions {
            thread_id: thread.thread_id.clone(),
            options: on_profile("work"),
            on_background_work: None,
        },
    );
    let listed = extract_bg_running_details(err);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.as_str(), "bg-1");
    assert_eq!(listed[0].kind, BackgroundWorkKind::Command);
    assert_eq!(listed[0].description, "dev server");
    assert_eq!(thread.thread().profile, "claude");
    assert_eq!(home.holder_sockets().len(), 1);

    // 2. Ask again with `when_finished`, then cancel it -> stays on `claude`, no ProfileChanged.
    let ResponseBody::ThreadOptionsSet { thread: updated } = result(
        &thread.client,
        RequestBody::ThreadSetOptions {
            thread_id: thread.thread_id.clone(),
            options: on_profile("work"),
            on_background_work: Some(ProfileSwitchTiming::WhenFinished),
        },
    ) else {
        panic!("expected ThreadOptionsSet");
    };
    assert_eq!(updated.profile, "claude");
    wait_for_thread_index(&home, &thread.thread_id, "pending_profile_switch", |rec| {
        (rec["pending_profile_switch"] == "work").then_some(())
    });
    assert_eq!(
        result(
            &thread.client,
            RequestBody::ThreadCancelProfileSwitch {
                thread_id: thread.thread_id.clone(),
            },
        ),
        ResponseBody::ThreadProfileSwitchCancelled
    );
    wait_for_thread_index(&home, &thread.thread_id, "pending switch cleared", |rec| {
        rec.get("pending_profile_switch").is_none().then_some(())
    });
    assert!(
        !thread
            .items()
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ProfileChanged { .. }))
    );

    // 3. Schedule `when_finished` again, restart Steady while waiting, verify durability, then
    //    finish Background work -> switch applies cleanly to `work`!
    result(
        &thread.client,
        RequestBody::ThreadSetOptions {
            thread_id: thread.thread_id.clone(),
            options: on_profile("work"),
            on_background_work: Some(ProfileSwitchTiming::WhenFinished),
        },
    );
    wait_for_thread_index(
        &home,
        &thread.thread_id,
        "pending_profile_switch before restart",
        |rec| (rec["pending_profile_switch"] == "work").then_some(()),
    );
    let thread_id = thread.stop_with(steady);
    // The holder stays alive across Steady restart.
    assert_eq!(home.holder_sockets().len(), 1);
    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id.clone());
    let rec = wait_for_thread_index(
        &home,
        &thread_id,
        "pending_profile_switch after restart",
        |rec| (rec["pending_profile_switch"] == "work").then(|| rec.clone()),
    );
    assert_eq!(rec["profile"], "claude");

    // Finish background work -> waiting switch applies, process #1 ends, next message runs `work`.
    claude.set_tasks("[]");
    claude.finish_background_work();
    wait_for_no_background_work(&home, &thread_id);
    std::thread::sleep(A_WHILE);
    assert_eq!(home.holder_sockets().len(), 1);
    assert_eq!(thread.thread().profile, "claude");
    home.advance_clock(GRACE);
    wait_for("old process ended after deferred switch applied", || {
        home.holder_sockets().is_empty().then_some(())
    });
    let rec = wait_for_thread_index(&home, &thread_id, "switched to work", |rec| {
        (rec["profile"] == "work" && rec.get("pending_profile_switch").is_none())
            .then(|| rec.clone())
    });
    assert_eq!(rec["profile"], "work");
    assert!(
        thread
            .items()
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ProfileChanged { .. }))
    );
    assert!(notices(&thread.items()).is_empty());

    thread.send("On work now");
    thread.wait_for_turns(2);
    assert_eq!(work_claude.launches().len(), 1);

    // 4. Switch `now` while Background work runs on `work` -> stops process, logs Notice, attaches
    //    lost-work note to next message on `claude`.
    work_claude
        .set_tasks(r#"[{"task_id":"bg-w","task_type":"local_bash","description":"work watcher"}]"#);
    thread.send("Start work bg");
    thread.wait_for_turns(3);
    wait_for_thread_index(&home, &thread_id, "work bg reported", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then_some(())
    });

    let ResponseBody::ThreadOptionsSet { thread: switched } = result(
        &thread.client,
        RequestBody::ThreadSetOptions {
            thread_id: thread_id.clone(),
            options: on_profile("claude"),
            on_background_work: Some(ProfileSwitchTiming::Now),
        },
    ) else {
        panic!("expected ThreadOptionsSet");
    };
    assert_eq!(switched.profile, "claude");
    wait_for("work process ended after switch now", || {
        home.holder_sockets().is_empty().then_some(())
    });
    let items = thread.wait_until("switch-now lost-work notice", |items| {
        notices(items)
            .iter()
            .any(|(lvl, txt)| *lvl == NoticeLevel::Warning && txt.contains("work watcher"))
    });
    assert_eq!(outcomes(&items).len(), 3);

    thread.send("Back on claude");
    let items = thread.wait_for_turns(4);
    let stead = stead_messages_in(&items);
    assert_eq!(stead.len(), 1);
    assert!(stead[0].0.contains("work watcher"));
    assert_eq!(claude.launches().len(), 2);
}

#[test]
fn fresh_session_while_background_work_runs_refuses_keeps_or_stops() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"bg-1","task_type":"local_bash","description":"tail logs"}]"#,
    );
    let finished = Arc::new(Mutex::new(0));
    let _steady = home.start(Options {
        on_notification_fact: {
            let finished = Arc::clone(&finished);
            Arc::new(move |fact| {
                if matches!(fact, NotificationFact::TurnFinished { .. }) {
                    *finished.lock().unwrap() += 1;
                }
            })
        },
        ..options(&home)
    });
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start tail");
    thread.wait_for_turns(1);
    wait_for_thread_index(&home, &thread.thread_id, "tail running", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then_some(())
    });
    assert_eq!(claude.launches().len(), 1);

    // 1. Plain Fresh session refuses with BackgroundWorkRunning listing what would stop.
    let err = refusal(
        &thread.client,
        RequestBody::ThreadFreshSession {
            thread_id: thread.thread_id.clone(),
            on_background_work: None,
        },
    );
    let listed = extract_bg_running_details(err);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].description, "tail logs");

    // 2. Ask again with `keep` -> keeps process #1 and its Background work, clears via `/clear`.
    assert_eq!(
        result(
            &thread.client,
            RequestBody::ThreadFreshSession {
                thread_id: thread.thread_id.clone(),
                on_background_work: Some(FreshSessionBackgroundWork::Keep),
            },
        ),
        ResponseBody::ThreadFreshSessionStarted
    );
    wait_for("/clear sent to live process", || {
        claude
            .stdin_prompts()
            .iter()
            .any(|p| p == "/clear")
            .then_some(())
    });
    // Process #1 is STILL running, and Background work is STILL reported!
    assert_eq!(claude.launches().len(), 1);
    let rec = wait_for_thread_index(&home, &thread.thread_id, "bg kept after clear", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then(|| rec.clone())
    });
    assert_eq!(
        rec["background_work"]["entries"][0]["description"],
        "tail logs"
    );

    // Next message runs on the SAME process #1 in the cleared session (session_index 1).
    thread.send("After clear");
    let items = thread.wait_for_turns(2);
    assert_eq!(claude.launches().len(), 1);
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::FreshSession) && item.session_index == 1),
        "expected FreshSession on session 1: {:?}",
        shape(&items)
    );
    let after_clear = items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "After clear"))
        .unwrap();
    assert_eq!(after_clear.session_index, 1);
    assert!(
        items.iter().any(|item| matches!(
            &item.kind,
            ItemKind::AssistantMessage { text } if text.contains("s-cleared-")
        )),
        "expected reply from cleared session: {:?}",
        shape(&items)
    );
    assert!(stead_messages_in(&items).is_empty());
    // Claude's own handling of `/clear` is neither a message nor a Turn, and tells nobody anything.
    let messages: Vec<&str> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::UserMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(messages, ["Start tail", "After clear"]);
    assert_eq!(outcomes(&items), [COMPLETED, COMPLETED]);
    wait_for("both Turns told", || {
        (*finished.lock().unwrap() >= 2).then_some(())
    });
    std::thread::sleep(A_WHILE);
    assert_eq!(*finished.lock().unwrap(), 2);

    // 3. Ask again with `stop` -> replaces process #1, does NOT resume and sends NO lost-work note
    //    to the brand-new Fresh session.
    claude.set_tasks("[]");
    assert_eq!(
        result(
            &thread.client,
            RequestBody::ThreadFreshSession {
                thread_id: thread.thread_id.clone(),
                on_background_work: Some(FreshSessionBackgroundWork::Stop),
            },
        ),
        ResponseBody::ThreadFreshSessionStarted
    );
    wait_for("process ended after fresh session stop", || {
        home.holder_sockets().is_empty().then_some(())
    });
    assert_eq!(thread.state(), ThreadState::Idle);
    assert_eq!(claude.launches().len(), 1);

    thread.send("Brand new");
    let items = thread.wait_for_turns(3);
    assert_eq!(claude.launches().len(), 2);
    let launches = claude.launches();
    assert_ne!(
        session_after(&launches[0].2, "--session-id"),
        session_after(&launches[1].2, "--session-id")
    );
    assert!(stead_messages_in(&items).is_empty());
    let told = notices(&items);
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].0, NoticeLevel::Info);
    assert!(told[0].1.contains("tail logs"), "{told:?}");
    assert_eq!(claude.stdin_prompts().last().unwrap(), "Brand new");
}

#[test]
fn not_reported_background_work_acts_as_none() {
    let home = Home::new();
    let pi = FakePi::install(&home, &pi_scenario(&["One", "Two", "Three", "Four"]));
    let claude = FakeClaude::install(&home, &Scenario::claude().with_turn(says("On claude")));
    home.configure(
        r#"
[profiles.pi]
harness = "pi"

[profiles.claude]
harness = "claude"
"#,
    );
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = Follower::of_a_new_thread_with(client, Some(on_profile("pi")));
    thread.send("First");
    thread.wait_for_turns(1);
    let rec = wait_for_thread_index(&home, &thread.thread_id, "pi not_reported", |rec| {
        (rec["background_work"]["type"] == "not_reported").then(|| rec.clone())
    });
    assert_eq!(rec["background_work"]["type"], "not_reported");
    assert_eq!(home.holder_sockets().len(), 1);

    // 1. Settings reload replaces immediately without waiting or setting pending_profile_settings.
    reconfigure(
        &home,
        r#"
[profiles.pi]
harness = "pi"
env = { PI_RELOAD = "1" }

[profiles.claude]
harness = "claude"
"#,
    );
    wait_for("pi process replaced immediately on settings change", || {
        home.holder_sockets().is_empty().then_some(())
    });
    thread.send("Second");
    thread.wait_for_turns(2);
    assert_eq!(home.holder_sockets().len(), 1);

    // 2. Fresh session without `on_background_work` succeeds without refusal.
    assert_eq!(
        result(
            &thread.client,
            RequestBody::ThreadFreshSession {
                thread_id: thread.thread_id.clone(),
                on_background_work: None,
            },
        ),
        ResponseBody::ThreadFreshSessionStarted
    );
    wait_for("pi process replaced on fresh session", || {
        home.holder_sockets().is_empty().then_some(())
    });
    thread.send("Third");
    thread.wait_for_turns(3);

    // 3. Profile switch without `on_background_work` succeeds without refusal.
    let ResponseBody::ThreadOptionsSet { thread: switched } = result(
        &thread.client,
        RequestBody::ThreadSetOptions {
            thread_id: thread.thread_id.clone(),
            options: on_profile("claude"),
            on_background_work: None,
        },
    ) else {
        panic!("expected ThreadOptionsSet");
    };
    assert_eq!(switched.profile, "claude");
    wait_for("pi process ended for switch", || {
        home.holder_sockets().is_empty().then_some(())
    });
    thread.send("Fourth");
    thread.wait_for_turns(4);
    assert_eq!(claude.launches().len(), 1);
    assert!(!pi.prompts().is_empty());
}

#[test]
fn lost_commands_and_monitors_do_not_resume_and_attach_note_to_next_message() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"bg-cmd","task_type":"local_bash","description":"cargo build"},{"task_id":"bg-mon","task_type":"monitor_mcp","description":"watch CI"}]"#,
    );
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start background");
    thread.wait_for_turns(1);
    wait_for_thread_index(&home, &thread.thread_id, "two bg entries", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 2).then_some(())
    });

    // Crash the process (or lose its holder) -> log gets Notice listing both, NO resume!
    claude.set_tasks("[]");
    claude.crash_current();
    let items = thread.wait_until("lost-work notice after crash", |items| {
        notices(items).iter().any(|(lvl, txt)| {
            *lvl == NoticeLevel::Warning
                && txt.contains("command: cargo build")
                && txt.contains("monitor: watch CI")
        })
    });
    assert_eq!(outcomes(&items), [COMPLETED]);
    assert_eq!(thread.state(), ThreadState::Idle);
    assert_eq!(claude.launches().len(), 1);
    assert!(stead_messages_in(&items).is_empty());

    // A command of the Harness's own only works with nothing in front of it.
    thread.send("/compact");
    let items = thread.wait_for_turns(2);
    assert_eq!(claude.stdin_prompts().last().unwrap(), "/compact");
    assert!(stead_messages_in(&items).is_empty());

    // Next user message carries the Stead note in the same Turn without starting an extra Turn.
    thread.send("/tmp/build.log is empty. What happened?");
    let items = thread.wait_for_turns(3);
    assert_eq!(outcomes(&items), [COMPLETED, COMPLETED, COMPLETED]);
    assert_eq!(claude.launches().len(), 2);
    let stead = stead_messages_in(&items);
    assert_eq!(stead.len(), 1);
    assert!(stead[0].0.starts_with(OPENING));
    assert!(stead[0].0.contains("command: cargo build"));
    assert!(stead[0].0.contains("monitor: watch CI"));
    assert_eq!(
        stead[0].1,
        [SteadReason {
            kind: SteadReasonKind::LostBackgroundWork,
            threads: Vec::new(),
        }]
    );
    // Both the Stead note and the user message belong to Turn 3.
    let turn_id = items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::TurnStarted { .. }))
        .nth(2)
        .unwrap()
        .turn_id
        .clone();
    let stead_item = items
        .iter()
        .find(|item| {
            matches!(
                item.kind,
                ItemKind::UserMessage {
                    sender: Some(MessageSender::Stead { .. }),
                    ..
                }
            )
        })
        .unwrap();
    let user_item = items
        .iter()
        .find(|item| matches!(&item.kind, ItemKind::UserMessage { text, sender: None, .. } if text.ends_with("What happened?")))
        .unwrap();
    assert_eq!(stead_item.turn_id, turn_id);
    assert_eq!(user_item.turn_id, turn_id);
}

#[test]
fn lost_subagents_resume_under_setting_and_limit_of_three_in_a_row() {
    // 1. Default setting: losing a Subagent resumes with "Continue where you left off" + list.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"sub-1","task_type":"local_agent","description":"review PR"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start review");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "subagent running", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });

        claude.set_tasks("[]");
        claude.kill_last_holder();
        let items = thread.wait_for_turns(2);
        assert_eq!(outcomes(&items), [COMPLETED, COMPLETED]);
        assert!(notices(&items).iter().any(|(lvl, txt)| {
            *lvl == NoticeLevel::Warning && txt.contains("subagent: review PR")
        }));
        let stead = stead_messages_in(&items);
        assert_eq!(stead.len(), 1);
        assert!(stead[0].0.starts_with(OPENING));
        assert!(stead[0].0.contains("Continue where you left off"));
        assert!(stead[0].0.contains("subagent: review PR"));
        assert_eq!(
            stead[0].1,
            [
                SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                },
                SteadReason {
                    kind: SteadReasonKind::LostBackgroundWork,
                    threads: Vec::new(),
                },
            ]
        );
        assert_eq!(claude.launches().len(), 2);
    }

    // 2. Setting off (`continue_after_interruption = false`): does NOT resume, state becomes
    //    `Interrupted`, and note rides along with next user message.
    {
        let home = Home::new();
        home.configure("[threads]\ncontinue_after_interruption = false");
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"sub-1","task_type":"local_agent","description":"audit deps"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Audit");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "subagent running", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });

        claude.set_tasks("[]");
        claude.kill_last_holder();
        thread.wait_until("lost subagent notice", |items| {
            notices(items)
                .iter()
                .any(|(_, txt)| txt.contains("subagent: audit deps"))
        });
        assert_eq!(thread.state(), ThreadState::Interrupted);
        assert_eq!(claude.launches().len(), 1);

        thread.send("Carry on");
        let items = thread.wait_for_turns(2);
        let stead = stead_messages_in(&items);
        assert_eq!(stead.len(), 1);
        assert!(!stead[0].0.contains("Continue where you left off"));
        assert!(stead[0].0.contains("subagent: audit deps"));
    }

    // 3. Cap of 3 in a row: losing a Subagent 4 times in a row resumes 3 times and stops on 4th.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"sub-loop","task_type":"local_agent","description":"endless agent"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Go");
        for attempt in 1..=4 {
            thread.wait_for_turns(attempt);
            wait_for_thread_index(&home, &thread.thread_id, "subagent active", |rec| {
                let entries = rec["background_work"]["entries"].as_array()?;
                (entries.len() == 1).then_some(())
            });
            claude.kill_last_holder();
            if attempt < 4 {
                wait_for("recovery launch", || {
                    (claude.launches().len() > attempt).then_some(())
                });
            }
        }
        wait_for("4th loss stops resuming and marks Interrupted", || {
            (notices(&thread.items()).len() == 4 && thread.state() == ThreadState::Interrupted)
                .then_some(())
        });
        assert_eq!(claude.launches().len(), 4);
        assert_eq!(stead_messages_in(&thread.items()).len(), 3);

        // A Turn of the user's own starts the count over, also with the Subagent still running.
        thread.send("Go again");
        thread.wait_for_turns(5);
        wait_for_thread_index(&home, &thread.thread_id, "subagent active", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });
        claude.kill_last_holder();
        thread.wait_for_turns(6);
        assert_eq!(claude.launches().len(), 6);
    }
}

#[test]
fn internal_option_resumes_any_lost_work_and_owner_stopped_never_resumes() {
    // 1. Internal option (`resume_any_lost_work`) makes losing even a command resume the Thread.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"bg-1","task_type":"local_bash","description":"run suite"}]"#,
        );
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let tid = thread.thread_id.clone();
        internal.call(&thread, move |tx, _, _| {
            threads::set_resume_any_lost_work(tx, &tid, true)
        });

        thread.send("Run tests");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "bg command active", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });

        claude.set_tasks("[]");
        claude.kill_last_holder();
        let items = thread.wait_for_turns(2);
        assert_eq!(outcomes(&items), [COMPLETED, COMPLETED]);
        let stead = stead_messages_in(&items);
        assert_eq!(stead.len(), 1);
        assert!(stead[0].0.contains("Continue where you left off"));
        assert!(stead[0].0.contains("command: run suite"));
        assert_eq!(
            stead[0].1,
            [
                SteadReason {
                    kind: SteadReasonKind::InterruptedTurn,
                    threads: Vec::new(),
                },
                SteadReason {
                    kind: SteadReasonKind::LostBackgroundWork,
                    threads: Vec::new(),
                },
            ]
        );
    }

    // 2. Owner-stopped work (`ThreadStop` on idle Thread) NEVER causes a resume, even with
    //    Subagents running and `resume_any_lost_work = true`.
    {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"sub-1","task_type":"local_agent","description":"owner stops me"}]"#,
        );
        let internal = Internal::default();
        let _steady = home.start(internal.options(&home));
        let thread = Follower::of_a_new_thread(&home);
        let tid = thread.thread_id.clone();
        internal.call(&thread, move |tx, _, _| {
            threads::set_resume_any_lost_work(tx, &tid, true)
        });

        thread.send("Start subagent");
        thread.wait_for_turns(1);
        wait_for_thread_index(&home, &thread.thread_id, "subagent active", |rec| {
            let entries = rec["background_work"]["entries"].as_array()?;
            (entries.len() == 1).then_some(())
        });

        claude.set_tasks("[]");
        assert_eq!(
            result(
                &thread.client,
                RequestBody::ThreadStop {
                    thread_id: thread.thread_id.clone(),
                },
            ),
            ResponseBody::ThreadStopRequested
        );
        wait_for("stopped process ended", || {
            home.holder_sockets().is_empty().then_some(())
        });
        assert_eq!(outcomes(&thread.items()), [COMPLETED]);
        assert_eq!(thread.state(), ThreadState::Idle);
        assert_eq!(claude.launches().len(), 1);
        assert!(stead_messages_in(&thread.items()).is_empty());

        // Sending a new message resumes cleanly and passes the note without having resumed.
        thread.send("Do something else");
        let items = thread.wait_for_turns(2);
        assert_eq!(claude.launches().len(), 2);
        let stead = stead_messages_in(&items);
        assert_eq!(stead.len(), 1);
        assert!(!stead[0].0.contains("Continue where you left off"));
        assert!(stead[0].0.contains("owner stops me"));
    }
}

#[test]
fn work_that_a_reboot_ended_while_steady_was_away_is_reported_and_continued() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"sub-1","task_type":"local_agent","description":"review PR"}]"#,
    );
    let steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start review");
    thread.wait_for_turns(1);
    wait_for_thread_index(&home, &thread.thread_id, "subagent running", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        (entries.len() == 1).then_some(())
    });
    let thread_id = thread.stop_with(steady);
    claude.set_tasks("[]");
    claude.kill_last_holder();

    let _steady = home.start(options(&home));
    let thread = Follower::follow(home.connect().0, thread_id);
    let items = thread.wait_for_turns(2);
    let told = notices(&items);
    assert_eq!(told.len(), 1);
    assert!(told[0].1.contains("subagent: review PR"), "{told:?}");
    let stead = stead_messages_in(&items);
    assert_eq!(stead.len(), 1);
    assert!(stead[0].0.contains("Continue where you left off"));
    assert!(stead[0].0.contains("subagent: review PR"));
}

#[test]
fn an_archived_threads_agent_is_still_told_what_it_lost() {
    // The command is lost before the Thread is archived, or the archive ends it.
    for is_lost_before in [true, false] {
        let home = Home::new();
        let claude = ScriptedBgClaude::install(
            &home,
            r#"[{"task_id":"bg-1","task_type":"local_bash","description":"dev server"}]"#,
        );
        let _steady = home.start(options(&home));
        let thread = Follower::of_a_new_thread(&home);
        thread.send("Start server");
        thread.wait_for_turns(1);
        wait_for_background_entry(&home, &thread.thread_id);
        claude.set_tasks("[]");
        if is_lost_before {
            claude.kill_last_holder();
            thread.wait_until("lost-work notice", |items| !notices(items).is_empty());
        }

        let archive = RequestBody::ThreadArchive {
            thread_id: thread.thread_id.clone(),
        };
        assert_eq!(
            result(&thread.client, archive),
            ResponseBody::ThreadArchived
        );
        thread.wait_until("lost-work notice", |items| !notices(items).is_empty());
        std::thread::sleep(A_WHILE);
        assert_eq!(claude.launches().len(), 1);
        assert!(stead_messages_in(&thread.items()).is_empty());

        thread.send("Is it still up?");
        let items = thread.wait_for_turns(2);
        let told = stead_messages_in(&items);
        assert_eq!(told.len(), 1, "{:?}", shape(&items));
        assert!(told[0].0.contains("command: dev server"), "{told:?}");
        assert!(claude.stdin_prompts().pop().unwrap().contains(&told[0].0));
    }
}

#[test]
fn a_subagent_that_the_owner_stopped_never_resumes_the_thread() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"sub-1","task_type":"local_agent","description":"review PR"}]"#,
    );
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start review");
    thread.wait_for_turns(1);
    wait_for_background_entry(&home, &thread.thread_id);
    // Its task has another id than its messages.
    claude.emit(&[
        json!({"type": "system", "subtype": "task_started", "task_id": "sub-1",
        "tool_use_id": "toolu_1", "description": "review PR", "task_type": "local_agent",
        "session_id": "s-init"}),
    ]);
    let find = |items: &[Item]| {
        items.iter().find_map(|item| match &item.kind {
            ItemKind::SubagentStarted { subagent_id, .. } => Some(subagent_id.clone()),
            _ => None,
        })
    };
    let items = thread.wait_until("the Subagent", |items| find(items).is_some());

    let stop = RequestBody::SubagentStop {
        thread_id: thread.thread_id.clone(),
        subagent_id: find(&items).unwrap(),
    };
    assert_eq!(
        result(&thread.client, stop),
        ResponseBody::SubagentStopRequested
    );
    // Claude is gone before it says that the Subagent is.
    claude.set_tasks("[]");
    claude.kill_last_holder();
    thread.wait_until("lost-work notice", |items| !notices(items).is_empty());
    std::thread::sleep(A_WHILE);
    assert_eq!(claude.launches().len(), 1);
    assert_eq!(outcomes(&thread.items()), [COMPLETED]);

    thread.send("Go on without it");
    let told = stead_messages_in(&thread.wait_for_turns(2));
    assert_eq!(told.len(), 1);
    assert!(told[0].0.contains("subagent: review PR"), "{told:?}");
    assert!(!told[0].0.contains("Continue where you left off"));
}

#[test]
fn an_agent_that_goes_on_is_told_which_of_its_subagents_the_owner_stopped() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"sub-1","task_type":"local_agent","description":"review PR"},{"task_id":"sub-2","task_type":"local_agent","description":"audit deps"}]"#,
    );
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start both");
    thread.wait_for_turns(1);
    let stopped = wait_for_thread_index(&home, &thread.thread_id, "two Subagents", |rec| {
        let entries = rec["background_work"]["entries"].as_array()?;
        let entry = entries.iter().find(|e| e["description"] == "review PR")?;
        (entries.len() == 2).then(|| entry["id"].as_str().unwrap().to_owned())
    });
    let stop = RequestBody::BackgroundWorkStop {
        thread_id: thread.thread_id.clone(),
        work_id: BackgroundWorkId::new(stopped),
    };
    assert_eq!(
        result(&thread.client, stop),
        ResponseBody::BackgroundWorkStopRequested
    );
    // Claude is gone before it says that the Subagent is.
    claude.set_tasks("[]");
    claude.kill_last_holder();

    let items = thread.wait_for_turns(2);
    let told = stead_messages_in(&items);
    assert_eq!(told.len(), 1);
    assert!(told[0].0.contains("Continue where you left off"));
    let lists = "The following Background work stopped when the Harness process ended:\n\
                 - subagent: audit deps\n\n\
                 The user stopped the following Background work:\n\
                 - subagent: review PR";
    assert!(told[0].0.contains(lists), "{told:?}");
    let notice = "Background work stopped when the Harness process ended:\n\
                  - subagent: audit deps\n\n\
                  Background work stopped by the user:\n\
                  - subagent: review PR";
    assert_eq!(notices(&items), [(NoticeLevel::Warning, notice.to_owned())]);
}

#[test]
fn a_switch_now_with_a_subagent_running_goes_on_under_the_new_profile() {
    let home = Home::new();
    let claude = ScriptedBgClaude::install(
        &home,
        r#"[{"task_id":"sub-1","task_type":"local_agent","description":"review PR"}]"#,
    );
    let work_bin = home.claude().with_file_name("claude-work");
    let work_claude = ScriptedBgClaude::install_at(&work_bin, "[]");
    home.configure(&format!(
        "[profiles.claude]\nharness = \"claude\"\n\
         [profiles.work]\nharness = \"claude\"\nbinary_path = \"{}\"\n",
        work_bin.display()
    ));
    let _steady = home.start(options(&home));
    let thread = Follower::of_a_new_thread(&home);
    thread.send("Start review");
    thread.wait_for_turns(1);
    wait_for_background_entry(&home, &thread.thread_id);

    let switch = RequestBody::ThreadSetOptions {
        thread_id: thread.thread_id.clone(),
        options: on_profile("work"),
        on_background_work: Some(ProfileSwitchTiming::Now),
    };
    result(&thread.client, switch);

    let told = stead_messages_in(&thread.wait_for_turns(2));
    assert_eq!(told.len(), 1);
    assert!(
        told[0].0.contains("Continue where you left off"),
        "{told:?}"
    );
    assert!(told[0].0.contains("subagent: review PR"), "{told:?}");
    assert_eq!(claude.launches().len(), 1);
    assert_eq!(work_claude.stdin_prompts(), [told[0].0.as_str()]);
}
