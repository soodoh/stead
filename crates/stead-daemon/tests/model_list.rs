//! Seam 1 tests for `model_list`: a real Steady driven through `stead-client`, covering
//! Claude/pi/agy model lists, generic ACP session-only lists, failures & timeouts, non-blocking
//! execution, every profile setting (`custom_models`, `hidden_models`, `model_order`,
//! `favorite_models`), Thread current model fallback, every re-read trigger (settings change,
//! Harness version change, sign-in, `refresh`), profile rename, and secret/response-field hygiene.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Home, PATIENCE, next_event, outcome, wait_for, write_script};
use rusqlite::Connection;
use serde_json::json;
use stead_client::{Client, ClientEvent};
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_protocol::Timestamp;
use stead_protocol::harness::{ModelInfo, ModelListError, ModelListReason};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::settings::{SecretText, SettingsEdit, SettingsScope};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{TERMINAL_RECORD_KIND, TerminalId};
use stead_protocol::thread::ThreadOptions;
use stead_protocol::thread_log::{ItemKind, ThreadId};

fn fake_harness_bin() -> PathBuf {
    let steady = Path::new(env!("CARGO_BIN_EXE_steady"));
    let binary = steady.with_file_name("stead-fake-harness");
    assert!(
        binary.is_file(),
        "`stead-fake-harness` is not built; run these tests with \
         `mise run test -- -p stead-daemon --test model_list`"
    );
    binary
}

fn steady_options(home: &Home) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn install_script(home: &Home, name: &str, script: &str) -> PathBuf {
    let path = home.claude().with_file_name(name);
    write_script(&path, &format!("PATH=/usr/bin:/bin\n{script}"));
    path
}

struct ModelListReply {
    profile: String,
    models: Vec<ModelInfo>,
    default_model: Option<String>,
    read_at: Option<Timestamp>,
    error: Option<ModelListError>,
}

fn model_list(
    client: &Client,
    profile: &str,
    refresh: bool,
    thread_id: Option<ThreadId>,
) -> ModelListReply {
    let req = client.request(RequestBody::ModelList {
        profile: profile.to_owned(),
        refresh,
        thread_id,
    });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::ModelList {
            profile,
            models,
            default_model,
            read_at,
            error,
        }) => ModelListReply {
            profile,
            models,
            default_model,
            read_at,
            error: error.map(|error| *error),
        },
        other => panic!("expected ModelList result, got {other:?}"),
    }
}

fn edit_settings(client: &Client, edits: Vec<SettingsEdit>) {
    let text_req = client.request(RequestBody::SettingsText);
    let base = match outcome(client, text_req) {
        Outcome::Result(ResponseBody::SettingsText { revision, .. }) => revision,
        other => panic!("expected SettingsText, got {other:?}"),
    };
    let req = client.request(RequestBody::SettingsEdit { base, edits });
    match outcome(client, req) {
        Outcome::Result(ResponseBody::SettingsWritten { .. }) => {}
        other => panic!("expected SettingsWritten, got {other:?}"),
    }
}

fn set_profile_key(slug: &str, key: &[&str], value: serde_json::Value) -> SettingsEdit {
    SettingsEdit::Set {
        scope: SettingsScope::Profile {
            slug: slug.to_owned(),
        },
        key: key.iter().map(|s| (*s).to_owned()).collect(),
        value,
    }
}

fn wait_for_terminal_record(
    client: &Client,
    index: SubscriptionId,
    terminal: &TerminalId,
    present: bool,
) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some((_, records)) = client.environment_index(index)
            && records
                .get(TERMINAL_RECORD_KIND, terminal.as_str())
                .is_some()
                == present
        {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "terminal record presence never became {present}"
        );
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(25)));
    }
}

fn wait_for_turn_finished(client: &Client, thread_id: &ThreadId) {
    let sub = client.subscribe_thread_log(thread_id.clone(), None);
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some((_, items)) = client.thread_log(sub)
            && items
                .as_slice()
                .iter()
                .any(|item| matches!(item.kind, ItemKind::TurnFinished { .. }))
        {
            return;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "turn never finished for {thread_id}");
        let _ = client
            .events()
            .recv_timeout(left.min(Duration::from_millis(25)));
    }
}

fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[test]
fn claude_pi_and_agy_read_models_with_efforts_and_no_sessions_left_behind() {
    let home = Home::new();
    let fake = fake_harness_bin();
    let claude_home = home.root().join("claude-home");
    let pi_home = home.root().join("pi-home");
    let agy_home = home.root().join("agy-home");
    fs::create_dir_all(&claude_home).unwrap();
    fs::create_dir_all(&pi_home).unwrap();
    fs::create_dir_all(&agy_home).unwrap();

    let claude_scenario = home.root().join("claude-scenario.json");
    let claude_args_log = home.root().join("claude-args.log");
    fs::write(
        &claude_scenario,
        serde_json::to_string_pretty(&json!({
            "wire": "claude",
            "claude_code_version": "2.1.348",
            "initialize": {
                "models": [
                    {
                        "value": "default",
                        "displayName": "Default (recommended)",
                        "description": "Opus 5.5",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                    },
                    {
                        "value": "claude-haiku-4-5-20251001",
                        "displayName": "Haiku 4.5",
                        "description": "Fast"
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    install_script(
        &home,
        "claude",
        &format!(
            r#"echo "$*" >> "{log}"
exec "{fake}" --scenario "{scenario}" "$@""#,
            log = claude_args_log.display(),
            fake = fake.display(),
            scenario = claude_scenario.display(),
        ),
    );

    let pi_scenario = home.root().join("pi-scenario.json");
    let pi_args_log = home.root().join("pi-args.log");
    fs::write(
        &pi_scenario,
        serde_json::to_string_pretty(&json!({
            "wire": "pi",
            "pi": {
                "version": "1.10.0",
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "thinking_level": "xhigh",
                "available_models": [
                    {
                        "id": "claude-opus-5-5",
                        "name": "Claude Opus 5.5",
                        "provider": "anthropic",
                        "reasoning": true,
                        "thinkingLevelMap": {
                            "off": null,
                            "minimal": null,
                            "xhigh": "xhigh",
                            "max": "max"
                        }
                    },
                    {
                        "id": "claude-haiku-4-5",
                        "name": "Claude Haiku 4.5",
                        "provider": "anthropic",
                        "reasoning": true
                    },
                    {
                        "id": "gpt-4.1",
                        "name": "GPT-4.1",
                        "provider": "openai",
                        "reasoning": false
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    install_script(
        &home,
        "pi",
        &format!(
            r#"echo "$*" >> "{log}"
exec "{fake}" --scenario "{scenario}" "$@""#,
            log = pi_args_log.display(),
            fake = fake.display(),
            scenario = pi_scenario.display(),
        ),
    );

    let agy_args_log = home.root().join("agy-args.log");
    install_script(
        &home,
        "agy",
        &format!(
            r#"echo "$*" >> "{log}"
case "$*" in
  *--version*) echo "1.6.4" ;;
  *models*)
    echo "Fetching available models..." >&2
    printf 'gemini-4-neon-high\tGemini 4 Neon (High)\n'
    printf 'gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n'
    printf 'gemini-4-neon-low\tGemini 4 Neon (Low)\n'
    printf 'gemini-3.1-pro-low\tGemini 3.1 Pro (Low)\n'
    printf 'gemini-3.1-pro-high\tGemini 3.1 Pro (High)\n'
    ;;
  *) exit 1 ;;
esac"#,
            log = agy_args_log.display(),
        ),
    );

    home.configure(&format!(
        r#"
[profiles.claude]
home = "{claude_home}"

[profiles.pi]
home = "{pi_home}"

[profiles.agy]
home = "{agy_home}"
auth_method = "personal"
"#,
        claude_home = claude_home.display(),
        pi_home = pi_home.display(),
        agy_home = agy_home.display(),
    ));
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();

    // Claude
    let claude = model_list(&client, "claude", false, None);
    assert_eq!(claude.profile, "claude");
    assert_eq!(claude.error, None);
    assert_eq!(claude.read_at, Some(home.now()));
    assert_eq!(claude.default_model.as_deref(), Some("default"));
    assert_eq!(claude.models.len(), 2);
    assert_eq!(claude.models[0].id, "default");
    assert_eq!(
        claude.models[0].effort_levels.as_deref(),
        Some(
            &[
                "low".into(),
                "medium".into(),
                "high".into(),
                "xhigh".into(),
                "max".into()
            ][..]
        )
    );
    assert_eq!(claude.models[1].id, "claude-haiku-4-5-20251001");
    assert_eq!(claude.models[1].effort_levels, Some(Vec::new()));
    let claude_invocations = fs::read_to_string(&claude_args_log).unwrap();
    assert!(
        claude_invocations.contains("--safe-mode"),
        "{claude_invocations}"
    );
    assert!(
        claude_invocations.contains("--no-session-persistence"),
        "{claude_invocations}"
    );
    assert!(
        claude_invocations.contains("--strict-mcp-config"),
        "{claude_invocations}"
    );
    assert!(
        !claude_home.join("projects").exists(),
        "Claude probe must not leave a session behind"
    );

    // pi
    let pi = model_list(&client, "pi", false, None);
    assert_eq!(pi.error, None);
    assert_eq!(
        pi.default_model.as_deref(),
        Some("anthropic/claude-opus-5-5")
    );
    assert_eq!(pi.models.len(), 3);
    assert_eq!(pi.models[0].id, "anthropic/claude-opus-5-5");
    assert_eq!(
        pi.models[0].effort_levels,
        Some(vec![
            "low".into(),
            "medium".into(),
            "high".into(),
            "xhigh".into(),
            "max".into(),
        ])
    );
    assert_eq!(pi.models[0].default_effort.as_deref(), Some("xhigh"));
    assert_eq!(pi.models[1].id, "anthropic/claude-haiku-4-5");
    assert_eq!(
        pi.models[1].effort_levels,
        Some(vec![
            "off".into(),
            "minimal".into(),
            "low".into(),
            "medium".into(),
            "high".into(),
        ])
    );
    assert_eq!(pi.models[1].default_effort.as_deref(), Some("high"));
    assert_eq!(pi.models[2].id, "openai/gpt-4.1");
    assert_eq!(pi.models[2].effort_levels, Some(vec!["off".into()]));
    assert_eq!(pi.models[2].default_effort.as_deref(), Some("off"));
    let pi_invocations = fs::read_to_string(&pi_args_log).unwrap();
    assert!(pi_invocations.contains("--no-session"), "{pi_invocations}");
    assert!(!pi_invocations.contains("stead.ts"), "{pi_invocations}");
    assert!(
        !pi_home.join("sessions").exists(),
        "pi probe must not leave a session behind"
    );

    // agy
    let agy = model_list(&client, "agy", false, None);
    assert_eq!(agy.error, None);
    assert_eq!(agy.default_model, None);
    assert_eq!(agy.models.len(), 2);
    assert_eq!(agy.models[0].id, "gemini-4-neon");
    assert_eq!(
        agy.models[0].effort_levels,
        Some(vec!["low".into(), "high".into(), "xhigh".into()])
    );
    assert_eq!(agy.models[1].id, "gemini-3.1-pro");
    assert_eq!(
        agy.models[1].effort_levels,
        Some(vec!["low".into(), "high".into()])
    );
    let agy_invocations = fs::read_to_string(&agy_args_log).unwrap();
    assert!(
        agy_invocations.contains(&format!("--gemini_dir {} models", agy_home.display())),
        "{agy_invocations}"
    );
}

#[test]
fn generic_acp_has_no_list_until_a_session_opens_and_uses_last_reported() {
    let home = Home::new();
    let fake = fake_harness_bin();
    let work = home.root().join("work");
    fs::create_dir_all(&work).unwrap();

    let acp_scenario = home.root().join("acp-scenario.json");
    let acp_launches = home.root().join("acp-launches.log");
    fs::write(
        &acp_scenario,
        serde_json::to_string_pretty(&json!({
            "wire": "acp_v2",
            "acp": {
                "name": "fake-acp",
                "version": "1.0.0",
                "current_model": "alpha",
                "models": [
                    { "value": "alpha", "name": "Alpha Model", "description": "Primary" },
                    { "value": "beta", "name": "Beta Model" }
                ]
            },
            "turns": [
                {
                    "actions": [
                        { "type": "text", "chunks": ["hello from acp"] }
                    ]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let agent = install_script(
        &home,
        "fake-acp",
        &format!(
            r#"echo "$*" >> "{log}"
exec "{fake}" --scenario "{scenario}" "$@""#,
            log = acp_launches.display(),
            fake = fake.display(),
            scenario = acp_scenario.display(),
        ),
    );

    home.configure(&format!(
        r#"
[profiles.custom-acp]
harness = "acp"
binary_path = "{}"
"#,
        agent.display(),
    ));
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();

    // Before any session opens, Steady reports no_session_yet and NEVER launches the ACP binary.
    for refresh in [false, true] {
        let reply = model_list(&client, "custom-acp", refresh, None);
        assert_eq!(reply.read_at, None);
        assert!(reply.models.is_empty());
        assert_eq!(reply.default_model, None);
        assert_eq!(
            reply.error.as_ref().map(|e| e.reason),
            Some(ModelListReason::NoSessionYet)
        );
    }
    assert_eq!(
        count_lines(&acp_launches),
        0,
        "Steady must not spawn a generic ACP agent to ask for models"
    );

    // Open a real Thread on custom-acp and run a Turn so the session opens and reports configOptions.
    let create = client.request(RequestBody::ThreadCreate {
        cwd: work.to_string_lossy().into_owned(),
        title: Some("ACP session".to_owned()),
        options: Some(Box::new(ThreadOptions {
            profile: Some("custom-acp".to_owned()),
            ..ThreadOptions::default()
        })),
        workspace: None,
    });
    let thread_id = match outcome(&client, create) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };
    let send = client.request(RequestBody::ThreadSend {
        thread_id: thread_id.clone(),
        text: "hi".to_owned(),
        attachments: Vec::new(),
        follow_up: None,
    });
    assert!(matches!(
        outcome(&client, send),
        Outcome::Result(ResponseBody::ThreadSent { .. })
    ));
    wait_for_turn_finished(&client, &thread_id);

    // Now model_list returns the list reported by the session without spawning another process.
    let launches_before = count_lines(&acp_launches);
    let reply = model_list(&client, "custom-acp", false, None);
    assert_eq!(reply.error, None);
    assert!(reply.read_at.is_some());
    assert_eq!(reply.default_model.as_deref(), Some("alpha"));
    assert_eq!(reply.models.len(), 2);
    assert_eq!(reply.models[0].id, "alpha");
    assert_eq!(reply.models[0].name, "Alpha Model");
    assert_eq!(reply.models[0].description.as_deref(), Some("Primary"));
    assert_eq!(reply.models[1].id, "beta");
    assert_eq!(reply.models[1].name, "Beta Model");
    assert_eq!(
        count_lines(&acp_launches),
        launches_before,
        "reading cached ACP session models must not launch a new process"
    );

    // Overlay-only settings edits (favorite_models) keep the session list without re-launching.
    edit_settings(
        &client,
        vec![set_profile_key(
            "custom-acp",
            &["favorite_models"],
            json!(["beta"]),
        )],
    );
    let overlaid = model_list(&client, "custom-acp", false, None);
    assert_eq!(overlaid.error, None);
    assert_eq!(overlaid.models.len(), 2);
    assert!(!overlaid.models[0].favorite);
    assert!(overlaid.models[1].favorite);
    assert_eq!(count_lines(&acp_launches), launches_before);

    // Repointing binary_path to another ACP agent invalidates the cached session list back to
    // no_session_yet without spawning the new binary.
    let other_launches = home.root().join("acp-other-launches.log");
    let other_agent = install_script(
        &home,
        "fake-acp-other",
        &format!(
            r#"echo "$*" >> "{log}"
exit 0"#,
            log = other_launches.display(),
        ),
    );
    edit_settings(
        &client,
        vec![set_profile_key(
            "custom-acp",
            &["binary_path"],
            json!(other_agent.to_string_lossy()),
        )],
    );
    let after_repoint = model_list(&client, "custom-acp", false, None);
    assert_eq!(after_repoint.read_at, None);
    assert!(after_repoint.models.is_empty());
    assert_eq!(after_repoint.default_model, None);
    assert_eq!(
        after_repoint.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::NoSessionYet)
    );
    assert_eq!(
        count_lines(&other_launches),
        0,
        "repointing a generic ACP binary must not spawn it to read models"
    );
}

#[test]
fn failed_and_timed_out_reads_keep_last_list_and_never_block_other_requests() {
    let home = Home::new();
    let fake = fake_harness_bin();
    let mode_file = home.root().join("claude-mode");
    let scenario = home.root().join("claude-scenario.json");
    fs::write(
        &scenario,
        serde_json::to_string_pretty(&json!({
            "wire": "claude",
            "claude_code_version": "2.1.348",
            "initialize": {
                "models": [
                    {
                        "value": "default",
                        "displayName": "Default",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "high"]
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&mode_file, "fail").unwrap();
    install_script(
        &home,
        "claude",
        &format!(
            r#"mode=$(cat "{mode}")
case "$*" in
  *--version*) echo "2.1.348 (Claude Code)"; exit 0 ;;
esac
case "$mode" in
  fail)
    echo "STDERR_SECRET_SHOULD_NOT_LEAK" >&2
    exit 1
    ;;
  slow)
    sleep 5
    exit 0
    ;;
  ok)
    exec "{fake}" --scenario "{scenario}" "$@"
    ;;
esac"#,
            mode = mode_file.display(),
            fake = fake.display(),
            scenario = scenario.display(),
        ),
    );

    let mut opts = steady_options(&home);
    opts.model_list_timeout = Duration::from_millis(400);
    let _steady = home.start(opts);
    let (client, _) = home.connect();

    // 1. Initial read fails: no list, ReadFailed, no leaked stderr.
    let failed = model_list(&client, "claude", false, None);
    assert_eq!(failed.read_at, None);
    assert!(failed.models.is_empty());
    let err = failed.error.expect("expected failure");
    assert_eq!(err.reason, ModelListReason::ReadFailed);
    assert!(
        !err.message.contains("STDERR_SECRET_SHOULD_NOT_LEAK"),
        "stderr must not leak: {}",
        err.message
    );

    // 2. Next read succeeds and records t1.
    fs::write(&mode_file, "ok").unwrap();
    home.advance_clock(Duration::from_secs(10));
    let t1 = home.now();
    let ok = model_list(&client, "claude", false, None);
    assert_eq!(ok.error, None);
    assert_eq!(ok.read_at, Some(t1));
    assert_eq!(ok.models.len(), 1);
    assert_eq!(ok.models[0].id, "default");

    // 3. Subsequent failed refresh keeps the last list and read_at, and reports ReadFailed.
    fs::write(&mode_file, "fail").unwrap();
    home.advance_clock(Duration::from_secs(10));
    let failed_after = model_list(&client, "claude", true, None);
    assert_eq!(failed_after.read_at, Some(t1));
    assert_eq!(failed_after.models.len(), 1);
    assert_eq!(failed_after.models[0].id, "default");
    assert_eq!(
        failed_after.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::ReadFailed)
    );

    // 3b. A later cached read (refresh: false) keeps surfacing the persisted failure alongside the
    // last list instead of silently clearing the error.
    let cached_after_fail = model_list(&client, "claude", false, None);
    assert_eq!(cached_after_fail.read_at, Some(t1));
    assert_eq!(cached_after_fail.models.len(), 1);
    assert_eq!(cached_after_fail.models[0].id, "default");
    assert_eq!(
        cached_after_fail.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::ReadFailed)
    );

    // 4. Slow probe times out while keeping the last list AND never blocks concurrent requests.
    fs::write(&mode_file, "slow").unwrap();
    let slow_req = client.request(RequestBody::ModelList {
        profile: "claude".to_owned(),
        refresh: true,
        thread_id: None,
    });
    let ping_started = Instant::now();
    let ping_req = client.request(RequestBody::Ping);

    let mut ping_done_at = None;
    let mut slow_reply = None;
    while ping_done_at.is_none() || slow_reply.is_none() {
        match next_event(&client) {
            ClientEvent::Response {
                request_id,
                outcome: Outcome::Result(ResponseBody::Pong),
            } if request_id == ping_req => {
                ping_done_at = Some(ping_started.elapsed());
            }
            ClientEvent::Response {
                request_id,
                outcome:
                    Outcome::Result(ResponseBody::ModelList {
                        models,
                        read_at,
                        error,
                        ..
                    }),
            } if request_id == slow_req => {
                slow_reply = Some((models, read_at, error.map(|error| *error)));
            }
            _ => {}
        }
    }
    assert!(
        ping_done_at.unwrap() < Duration::from_millis(300),
        "Ping was blocked by slow model_list: {:?}",
        ping_done_at
    );
    let (models, read_at, error) = slow_reply.unwrap();
    assert_eq!(read_at, Some(t1));
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "default");
    assert_eq!(
        error.as_ref().map(|e| e.reason),
        Some(ModelListReason::TimedOut)
    );

    // 4b. Cached read right after timeout returns the kept list + TimedOut immediately without
    // re-blocking on the slow Harness.
    let cached_timeout_started = Instant::now();
    let cached_after_timeout = model_list(&client, "claude", false, None);
    assert!(
        cached_timeout_started.elapsed() < Duration::from_millis(300),
        "cached read after timeout re-probed slowly: {:?}",
        cached_timeout_started.elapsed()
    );
    assert_eq!(cached_after_timeout.read_at, Some(t1));
    assert_eq!(cached_after_timeout.models.len(), 1);
    assert_eq!(
        cached_after_timeout.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::TimedOut)
    );

    // 5. A succeeding refresh clears the persisted failure on both that reply and later cached reads.
    fs::write(&mode_file, "ok").unwrap();
    home.advance_clock(Duration::from_secs(10));
    let t2 = home.now();
    let recovered = model_list(&client, "claude", true, None);
    assert_eq!(recovered.error, None);
    assert_eq!(recovered.read_at, Some(t2));
    let cached_recovered = model_list(&client, "claude", false, None);
    assert_eq!(cached_recovered.error, None);
    assert_eq!(cached_recovered.read_at, Some(t2));
}

#[test]
fn profile_settings_overlay_thread_current_model_and_error_codes() {
    let home = Home::new();
    let fake = fake_harness_bin();
    let work = home.root().join("work");
    fs::create_dir_all(&work).unwrap();
    let probe_count = home.root().join("probe-count");
    let scenario = home.root().join("claude-scenario.json");
    fs::write(
        &scenario,
        serde_json::to_string_pretty(&json!({
            "wire": "claude",
            "claude_code_version": "2.1.348",
            "initialize": {
                "models": [
                    {
                        "value": "default",
                        "displayName": "Default",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "high"]
                    },
                    {
                        "value": "sonnet",
                        "displayName": "Sonnet",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium", "high"]
                    },
                    {
                        "value": "haiku",
                        "displayName": "Haiku"
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    install_script(
        &home,
        "claude",
        &format!(
            r#"case "$*" in
  *--version*) echo "2.1.348 (Claude Code)"; exit 0 ;;
esac
echo x >> "{count}"
exec "{fake}" --scenario "{scenario}" "$@""#,
            count = probe_count.display(),
            fake = fake.display(),
            scenario = scenario.display(),
        ),
    );

    home.configure(
        r#"
[profiles.claude]
custom_models = ["my-custom-model"]
hidden_models = ["haiku"]
favorite_models = ["sonnet", "my-custom-model"]
model_order = ["my-custom-model", "nonexistent-in-order", "haiku"]

[profiles.off]
harness = "claude"
enabled = false

[profiles.missing-bin]
harness = "pi"
binary_path = "/no/such/pi"
"#,
    );
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();

    // Create a Thread whose current model isn't in Claude's initialize list.
    let create = client.request(RequestBody::ThreadCreate {
        cwd: work.to_string_lossy().into_owned(),
        title: Some("Old model thread".to_owned()),
        options: Some(Box::new(ThreadOptions {
            profile: Some("claude".to_owned()),
            model: Some("claude-opus-4-1-20250805".to_owned()),
            ..ThreadOptions::default()
        })),
        workspace: None,
    });
    let thread_id = match outcome(&client, create) {
        Outcome::Result(ResponseBody::ThreadCreated { thread }) => thread.id,
        other => panic!("expected ThreadCreated, got {other:?}"),
    };

    let reply = model_list(&client, "claude", false, Some(thread_id.clone()));
    assert_eq!(reply.error, None);
    let ids: Vec<&str> = reply.models.iter().map(|m| m.id.as_str()).collect();
    // Order: model_order first (my-custom-model, haiku), then Harness's own order (default,
    // sonnet), then Thread's current model.
    assert_eq!(
        ids,
        [
            "my-custom-model",
            "haiku",
            "default",
            "sonnet",
            "claude-opus-4-1-20250805",
        ]
    );
    assert!(reply.models[0].custom);
    assert!(reply.models[0].favorite);
    assert!(!reply.models[0].hidden);
    assert_eq!(reply.models[0].effort_levels, None);
    assert_eq!(reply.models[0].default_effort, None);

    assert!(reply.models[1].hidden);
    assert!(!reply.models[1].custom);
    assert_eq!(reply.models[1].effort_levels, Some(Vec::new()));

    assert!(reply.models[3].favorite);
    assert_eq!(
        reply.models[3].effort_levels,
        Some(vec!["low".into(), "medium".into(), "high".into()])
    );

    assert!(!reply.models[4].custom);
    assert_eq!(reply.models[4].effort_levels, None);
    assert_eq!(reply.models[4].default_effort, None);
    assert_eq!(count_lines(&probe_count), 1);

    // Changing display/overlay settings (favorite_models, model_order) takes effect immediately
    // WITHOUT re-spawning the Harness.
    edit_settings(
        &client,
        vec![
            set_profile_key("claude", &["model_order"], json!(["sonnet"])),
            set_profile_key("claude", &["favorite_models"], json!(["default"])),
        ],
    );
    let updated = model_list(&client, "claude", false, None);
    let updated_ids: Vec<&str> = updated.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        updated_ids,
        ["sonnet", "default", "haiku", "my-custom-model"]
    );
    assert!(updated.models[1].favorite);
    assert!(!updated.models[0].favorite);
    assert_eq!(
        count_lines(&probe_count),
        1,
        "overlay-only settings edit must not trigger a Harness re-probe"
    );

    // Disabling a cached profile reports ProfileUnavailable while keeping its last list, and
    // re-enabling it clears the transient unavailability without poisoning last_error or re-probing.
    edit_settings(
        &client,
        vec![set_profile_key("claude", &["enabled"], json!(false))],
    );
    let disabled = model_list(&client, "claude", false, None);
    assert_eq!(
        disabled.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::ProfileUnavailable)
    );
    assert_eq!(disabled.models.len(), 4);
    edit_settings(
        &client,
        vec![set_profile_key("claude", &["enabled"], json!(true))],
    );
    let re_enabled = model_list(&client, "claude", false, None);
    assert_eq!(re_enabled.error, None);
    assert_eq!(re_enabled.models.len(), 4);
    assert_eq!(count_lines(&probe_count), 1);

    // Unavailable profiles return ProfileUnavailable in ModelList; unknown profile / thread return
    // RequestError.
    let off = model_list(&client, "off", false, None);
    assert_eq!(
        off.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::ProfileUnavailable)
    );
    let missing_bin = model_list(&client, "missing-bin", false, None);
    assert_eq!(
        missing_bin.error.as_ref().map(|e| e.reason),
        Some(ModelListReason::ProfileUnavailable)
    );

    let unknown_profile = client.request(RequestBody::ModelList {
        profile: "no-such-profile".to_owned(),
        refresh: false,
        thread_id: None,
    });
    assert!(matches!(
        outcome(&client, unknown_profile),
        Outcome::Error(err) if err.code == ErrorCode::UnknownProfile
    ));

    let unknown_thread = client.request(RequestBody::ModelList {
        profile: "claude".to_owned(),
        refresh: false,
        thread_id: Some(ThreadId::new("01JFQ0000000000000000000ZZ")),
    });
    assert!(matches!(
        outcome(&client, unknown_thread),
        Outcome::Error(err) if err.code == ErrorCode::UnknownThread
    ));
}

#[test]
fn cache_re_reads_on_settings_version_sign_in_and_refresh_and_survives_rename() {
    let home = Home::new();
    let fake = fake_harness_bin();
    let probe_count = home.root().join("probe-count");
    let version_file = home.root().join("claude-version");
    let scenario_file = home.root().join("claude-scenario.json");
    let write_scenario = |version: &str, model_id: &str| {
        fs::write(&version_file, version).unwrap();
        fs::write(
            &scenario_file,
            serde_json::to_string_pretty(&json!({
                "wire": "claude",
                "claude_code_version": version,
                "initialize": {
                    "models": [
                        {
                            "value": model_id,
                            "displayName": model_id,
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "high"]
                        }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_scenario("2.1.348", "m-v1");

    install_script(
        &home,
        "claude",
        &format!(
            r#"case "$*" in
  *--version*)
    ver=$(cat "{ver}")
    echo "$ver (Claude Code)"
    exit 0
    ;;
  *-p*)
    echo x >> "{count}"
    exec "{fake}" --scenario "{scenario}" "$@"
    ;;
  *)
    # Sign-in TUI: exit immediately.
    exit 0
    ;;
esac"#,
            ver = version_file.display(),
            count = probe_count.display(),
            fake = fake.display(),
            scenario = scenario_file.display(),
        ),
    );

    home.configure(
        r#"
[profiles.work]
harness = "claude"
"#,
    );
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();

    // 1. First read probes once.
    let r1 = model_list(&client, "work", false, None);
    assert_eq!(r1.models[0].id, "m-v1");
    assert_eq!(count_lines(&probe_count), 1);

    // 2. Second read hits cache without spawning model probe again.
    let r2 = model_list(&client, "work", false, None);
    assert_eq!(r2.models[0].id, "m-v1");
    assert_eq!(count_lines(&probe_count), 1);

    // 3. Explicit refresh re-reads.
    write_scenario("2.1.348", "m-refreshed");
    let r3 = model_list(&client, "work", true, None);
    assert_eq!(r3.models[0].id, "m-refreshed");
    assert_eq!(count_lines(&probe_count), 2);

    // 4. Harness version change triggers re-read without refresh: true.
    write_scenario("2.1.358", "m-v2");
    let r4 = model_list(&client, "work", false, None);
    assert_eq!(r4.models[0].id, "m-v2");
    assert_eq!(count_lines(&probe_count), 3);

    // 5. Launch-affecting profile setting change (env) triggers re-read without refresh: true.
    write_scenario("2.1.358", "m-env");
    edit_settings(
        &client,
        vec![set_profile_key(
            "work",
            &["env", "ANTHROPIC_BASE_URL"],
            json!("https://proxy.example"),
        )],
    );
    let r5 = model_list(&client, "work", false, None);
    assert_eq!(r5.models[0].id, "m-env");
    assert_eq!(count_lines(&probe_count), 4);

    // 6. Sign-in Terminal exit invalidates cache atomically so the next read re-probes.
    write_scenario("2.1.358", "m-signed-in");
    let sign_in_req = client.request(RequestBody::ProfileSignIn {
        profile: "work".to_owned(),
    });
    let terminal_id = match outcome(&client, sign_in_req) {
        Outcome::Result(ResponseBody::ProfileSignInStarted { terminal_id }) => terminal_id,
        other => panic!("expected ProfileSignInStarted, got {other:?}"),
    };
    wait_for_terminal_record(&client, index, &terminal_id, false);
    let r6 = model_list(&client, "work", false, None);
    assert_eq!(r6.models[0].id, "m-signed-in");
    assert_eq!(count_lines(&probe_count), 5);
    // A second read right after sign-in must hit cache rather than racing a second invalidation.
    let r6_cached = model_list(&client, "work", false, None);
    assert_eq!(r6_cached.models[0].id, "m-signed-in");
    assert_eq!(count_lines(&probe_count), 5);

    // 7. Renaming the profile preserves its cached list without re-probing.
    edit_settings(
        &client,
        vec![SettingsEdit::RenameProfile {
            from: "work".to_owned(),
            to: "renamed".to_owned(),
        }],
    );
    let r7 = model_list(&client, "renamed", false, None);
    assert_eq!(r7.models[0].id, "m-signed-in");
    assert_eq!(count_lines(&probe_count), 5);
}

#[test]
fn secrets_and_extra_harness_fields_are_neither_returned_nor_stored() {
    let home = Home::new();
    let scenario = home.root().join("claude-secret-scenario.json");
    // Emit a raw initialize response containing extra account/command fields plus secret noise on stderr.
    let response_json = json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": "stead-models",
            "response": {
                "account": {
                    "email": "PRIVATE_ACCOUNT_EMAIL@example.com",
                    "apiKeySource": "env"
                },
                "commands": [
                    { "name": "SECRET_CMD", "description": "INTERNAL_ONLY" }
                ],
                "models": [
                    {
                        "value": "default",
                        "displayName": "Default",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "high"],
                        "extraSecretField": "EXTRA_MODEL_SECRET"
                    }
                ]
            }
        }
    });
    fs::write(&scenario, response_json.to_string()).unwrap();

    install_script(
        &home,
        "claude",
        &format!(
            r#"case "$*" in
  *--version*) echo "2.1.348 (Claude Code)"; exit 0 ;;
esac
echo "STDERR_TOKEN_LEAK=$MY_SECRET" >&2
cat "{scenario}"
echo ""
"#,
            scenario = scenario.display(),
        ),
    );

    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();

    // Store a secret and wire it into profiles.claude.env.
    let set_secret = client.request(RequestBody::SecretSet {
        name: "api_tok".to_owned(),
        value: SecretText("SUPER_SECRET_VALUE_999".to_owned()),
    });
    assert!(matches!(
        outcome(&client, set_secret),
        Outcome::Result(ResponseBody::SecretSet)
    ));
    edit_settings(
        &client,
        vec![set_profile_key(
            "claude",
            &["env", "MY_SECRET"],
            json!({ "secret": "api_tok" }),
        )],
    );

    let reply = model_list(&client, "claude", false, None);
    assert_eq!(reply.error, None);
    let wire_json = serde_json::to_string(&reply.models).unwrap();
    for forbidden in [
        "SUPER_SECRET_VALUE_999",
        "STDERR_TOKEN_LEAK",
        "PRIVATE_ACCOUNT_EMAIL",
        "SECRET_CMD",
        "EXTRA_MODEL_SECRET",
    ] {
        assert!(
            !wire_json.contains(forbidden),
            "wire response leaked `{forbidden}`: {wire_json}"
        );
    }

    // Inspect the SQLite model_lists table directly to confirm no secrets or extra fields were persisted.
    let db = Connection::open(home.paths().database()).unwrap();
    let row_dump: String = db
        .query_row(
            "SELECT coalesce(fingerprint,'') || ' ' || coalesce(models,'') || ' ' || coalesce(last_error,'')
             FROM model_lists WHERE profile = 'claude'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for forbidden in [
        "SUPER_SECRET_VALUE_999",
        "STDERR_TOKEN_LEAK",
        "PRIVATE_ACCOUNT_EMAIL",
        "SECRET_CMD",
        "EXTRA_MODEL_SECRET",
    ] {
        assert!(
            !row_dump.contains(forbidden),
            "SQLite model_lists row leaked `{forbidden}`: {row_dump}"
        );
    }

    // Rotating the secret value changes the SHA-256 fingerprint and triggers a fresh read!
    let prev_fp: String = db
        .query_row(
            "SELECT fingerprint FROM model_lists WHERE profile = 'claude'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let rotate = client.request(RequestBody::SecretSet {
        name: "api_tok".to_owned(),
        value: SecretText("SUPER_SECRET_VALUE_ROTATED".to_owned()),
    });
    assert!(matches!(
        outcome(&client, rotate),
        Outcome::Result(ResponseBody::SecretSet)
    ));
    home.advance_clock(Duration::from_secs(5));
    let after_rotate = model_list(&client, "claude", false, None);
    assert_eq!(after_rotate.read_at, Some(home.now()));
    let next_fp: String = wait_for("updated fingerprint", || {
        let fp: String = db
            .query_row(
                "SELECT fingerprint FROM model_lists WHERE profile = 'claude'",
                [],
                |row| row.get(0),
            )
            .ok()?;
        (fp != prev_fp).then_some(fp)
    });
    assert!(!next_fp.contains("SUPER_SECRET_VALUE_ROTATED"));
}
