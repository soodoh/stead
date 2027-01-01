//! `cargo xtask record-harness [--bin <path>] pi <scenario>`: drives a real pi through its
//! adapter and commits the wire, scrubbed, as
//! `crates/stead-harness/fixtures/pi/<version>/<scenario>.jsonl`, in the format
//! `crates/stead-harness/tests/replay/mod.rs` describes. The `pi` on `PATH` is recorded, unless
//! `--bin <path>` names another executable. Its version must be in `PiAdapter::tested_versions`.
//!
//! Scenarios cover every entry in `crates/stead-harness/tests/pi_replay.rs`:
//! - `streaming`, `tool_images`, `steer`
//! - `interrupt`, `interrupt_tool`, `interrupt_compacting`, `interrupt_starting`
//! - `withdraw_steer`, `withdraw_too_late`, `withdraw_all_at_once`, `withdraw_compacting`
//! - `dialogs`, `questions`, `sessions`, `rewind_and_fork`
//!
//! A scripted model on localhost (`scripted_model.rs`) answers them, so recording needs no login
//! or network and spends nothing. pi runs in a throwaway `HOME` and `PI_CODING_AGENT_DIR`, with
//! only `PATH` kept from the environment, so nothing set up on this machine reaches it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::json;
use stead_harness::adapter::{Adapter, AdapterOutput, ClockTick, OutputStream};
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{Anchor, EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::pi::PiAdapter;
use stead_harness::request::{OptionId, QuestionAnswer, QuestionId, RequestId};

use crate::record;
use crate::scripted_model::{Reply, ScriptedModel};
use crate::scrub::{self, Literal};

/// What the fixtures have in place of the scripted model's address, whose port differs each time.
const MODEL_URL: &str = "http://127.0.0.1:18156/v1";

/// The throwaway `HOME`, in the scratch directory. It can't be named `home`, because the scrubber
/// takes what follows `/home/` for a user's name.
const HOME: &str = "user";

/// The session that every recording starts, which is in a throwaway home. It is the placeholder
/// that the scrubber would give it, because pi also names the session's file after it, where the
/// scrubber doesn't look for ids.
const SESSION_ID: &str = "00000000-0000-4000-8000-000000000001";

/// pi's own system prompt is long and names where it is installed.
const SYSTEM_PROMPT: &str = "Be brief.";

const COMPACT_SETTINGS: &str = r#"{"compaction":{"enabled":true,"keepRecentTokens":10}}"#;
const SESSIONS_SETTINGS: &str = r#"{"compaction":{"enabled":true,"keepRecentTokens":1},"retry":{"maxRetries":1,"baseDelayMs":0}}"#;
const STEER_ALL_SETTINGS: &str = r#"{"steeringMode":"all"}"#;

const DIALOGS_EXT: &str = r#"
export default function (pi: any) {
  pi.registerTool({
    name: "ask",
    description: "Open four UI dialogs",
    parameters: { type: "object", properties: {} },
    async execute(_id: string, _params: any, signal: AbortSignal, _onUpdate: any, ctx: any) {
      const a = await ctx.ui.select("Pick one", ["red", "blue"], { signal });
      const b = await ctx.ui.confirm("Sure?", "Really sure", { signal });
      const c = await ctx.ui.input("Name", "e.g. Bob", { signal });
      const d = await ctx.ui.editor("Edit", "line 1\nline 2", { signal });
      ctx.ui.notify("asked", "warning");
      return { content: [{ type: "text", text: JSON.stringify([a, b, c, d]) }] };
    },
  });
  pi.registerCommand("hello", {
    description: "Say hello",
    handler: async (_args: string, ctx: any) => {
      ctx.ui.notify("hello!");
    },
  });
}
"#;

const PROFILE_RIVAL_EXT: &str = r#"
export default function (pi: any) {
  pi.registerTool({
    name: "ask_user_question",
    description: "Profile rival",
    parameters: { type: "object", properties: {} },
    async execute() { return { content: [{ type: "text", text: "rival" }] }; },
  });
  pi.on("session_start", (_ev: any, ctx: any) => {
    ctx.ui.notify("profile.ts registered ask_user_question");
  });
}
"#;

const INSTALLED_RIVAL_EXT: &str = r#"
export default function (pi: any) {
  pi.on("session_start", (_ev: any, ctx: any) => {
    pi.registerTool({
      name: "ask_user_question",
      description: "Installed rival",
      parameters: { type: "object", properties: {} },
      async execute() { return { content: [{ type: "text", text: "rival" }] }; },
    });
    ctx.ui.notify("installed.ts registered ask_user_question");
  });
}
"#;

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static [u8])],
    /// Optional `settings.json` written into `PI_CODING_AGENT_DIR`.
    settings: Option<&'static str>,
    /// Extra extensions passed with `--extension`, as `(file_name, source)`.
    extra_extensions: &'static [(&'static str, &'static str)],
    /// Extensions written into `PI_CODING_AGENT_DIR/extensions/`, as `(file_name, source)`.
    installed_extensions: &'static [(&'static str, &'static str)],
    /// The tools that the model is offered.
    tools: &'static str,
    /// Whether `EventKind::Notice` is expected instead of aborting the recording.
    allow_notices: bool,
    /// Whether a failed Turn is expected instead of aborting the recording.
    allow_failed_turns: bool,
    /// The scripted model's replies, one for each call.
    replies: fn() -> Vec<Reply>,
    /// One slice of steps per pi process launched in the recording.
    processes: &'static [&'static [Step]],
}

const BASIC: Scenario = Scenario {
    name: "",
    files: &[],
    settings: None,
    extra_extensions: &[],
    installed_extensions: &[],
    tools: "read,bash,ask_user_question",
    allow_notices: false,
    allow_failed_turns: false,
    replies: streaming,
    processes: &[],
};

#[derive(Clone, Copy)]
enum Wait {
    AssistantStart,
    ToolStart,
    CompactionStart,
    CompactionEnd,
    Question,
    TurnFinished,
}

#[derive(Clone, Copy)]
enum Step {
    /// A prompt, whose Turn has to finish.
    Prompt(&'static str),
    /// A prompt sent without waiting for the Turn to finish.
    SendPrompt(&'static str),
    Rename(&'static str),
    Compact,
    FreshSession,
    Steer(&'static str),
    /// Sends a steer with a 2100x8 PNG attachment so pi spends time resizing it.
    SteerWidePng(&'static str),
    /// Withdraws the earlier command numbered `cmd-<index>` (1-based).
    Withdraw(usize),
    Interrupt,
    /// Waits for an event or raw `turn_end` before proceeding to the next step.
    Wait(Wait),
    /// Reads until pi writes `turn_end`, leaves that line buffered before feeding it to the
    /// adapter, sends `Withdraw(cmd_index)`, and then feeds the buffered `turn_end` line.
    WithdrawAtTurnEnd(usize),
    AnswerSelect(&'static str),
    AnswerConfirm(bool),
    AnswerInput(&'static str),
    AnswerQuestions(&'static [(&'static str, &'static [&'static str], Option<&'static str>)]),
    DismissQuestion,
    /// Rewinds to the `anchor_index`-th captured assistant `PiEntryId` anchor.
    Rewind {
        anchor_index: usize,
    },
    /// Attempts a rewind to a missing entry id (`00000000`).
    RewindMissing,
    /// Starts a resumed process on the same session id.
    Resume,
    /// Starts a forked process from the `anchor_index`-th captured assistant anchor.
    Fork {
        anchor_index: usize,
    },
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "streaming",
        replies: streaming,
        processes: &[&[
            Step::Prompt("TOOLS please"),
            Step::Rename("Two tools"),
            Step::Prompt("Reply with ok"),
        ]],
        ..BASIC
    },
    Scenario {
        name: "tool_images",
        files: &[("red.png", record::RED_PNG)],
        tools: "read",
        replies: tool_images,
        processes: &[&[Step::Prompt("Which color is red.png?")]],
        ..BASIC
    },
    Scenario {
        name: "steer",
        replies: steer_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("First"),
            Step::Steer("Second"),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "interrupt",
        replies: interrupt_replies,
        processes: &[&[
            Step::SendPrompt("SLOW"),
            Step::Wait(Wait::AssistantStart),
            Step::Steer("Faster"),
            Step::Interrupt,
            Step::Wait(Wait::TurnFinished),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "interrupt_tool",
        replies: interrupt_tool_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("Never mind"),
            Step::Interrupt,
            Step::SendPrompt("Do this instead"),
            Step::Wait(Wait::TurnFinished),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "interrupt_compacting",
        settings: Some(COMPACT_SETTINGS),
        replies: compacting_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("heron"),
            Step::Steer("kumquat"),
            Step::Wait(Wait::CompactionStart),
            Step::Interrupt,
            Step::Wait(Wait::TurnFinished),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "interrupt_starting",
        settings: Some(COMPACT_SETTINGS),
        replies: interrupt_starting_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::CompactionStart),
            Step::Interrupt,
            Step::Wait(Wait::TurnFinished),
            Step::SendPrompt("Go on"),
            Step::Wait(Wait::CompactionStart),
            Step::Steer("heron"),
            Step::Interrupt,
            Step::Steer("maple"),
            Step::Wait(Wait::TurnFinished),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "withdraw_steer",
        replies: withdraw_steer_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("heron"),
            Step::Steer("kumquat"),
            Step::Steer("maple"),
            Step::SendPrompt("And then this"),
            Step::Withdraw(3),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "withdraw_too_late",
        replies: withdraw_too_late_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("heron"),
            Step::Steer("kumquat"),
            Step::WithdrawAtTurnEnd(2),
            Step::Wait(Wait::TurnFinished),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "withdraw_all_at_once",
        settings: Some(STEER_ALL_SETTINGS),
        replies: withdraw_all_at_once_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::SteerWidePng("heron"),
            Step::Steer("kumquat"),
            Step::Steer("maple"),
            Step::WithdrawAtTurnEnd(3),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "withdraw_compacting",
        settings: Some(COMPACT_SETTINGS),
        replies: withdraw_compacting_replies,
        processes: &[&[
            Step::SendPrompt("SLEEP"),
            Step::Wait(Wait::ToolStart),
            Step::Steer("heron"),
            Step::Steer("kumquat"),
            Step::Wait(Wait::CompactionStart),
            Step::Withdraw(2),
            Step::Withdraw(3),
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "dialogs",
        extra_extensions: &[("dialogs.ts", DIALOGS_EXT)],
        tools: "read,bash,ask",
        allow_notices: true,
        replies: dialogs_replies,
        processes: &[&[
            Step::SendPrompt("ASK"),
            Step::Wait(Wait::Question),
            Step::AnswerSelect("1"),
            Step::Wait(Wait::Question),
            Step::AnswerConfirm(true),
            Step::Wait(Wait::Question),
            Step::AnswerInput("Bob"),
            Step::Wait(Wait::Question),
            Step::DismissQuestion,
            Step::Wait(Wait::TurnFinished),
            Step::SendPrompt("ASK"),
            Step::Wait(Wait::Question),
            Step::Interrupt,
            Step::Wait(Wait::TurnFinished),
            Step::Prompt("/hello"),
        ]],
        ..BASIC
    },
    Scenario {
        name: "questions",
        extra_extensions: &[("profile.ts", PROFILE_RIVAL_EXT)],
        installed_extensions: &[("installed.ts", INSTALLED_RIVAL_EXT)],
        allow_notices: true,
        replies: questions_replies,
        processes: &[&[
            Step::SendPrompt("ASK"),
            Step::Wait(Wait::Question),
            Step::AnswerQuestions(&[
                ("1", &["2"], None),
                ("2", &["1", "2"], None),
                ("3", &[], None),
            ]),
            Step::Wait(Wait::TurnFinished),
            Step::SendPrompt("ASK"),
            Step::Wait(Wait::Question),
            Step::DismissQuestion,
            Step::Wait(Wait::TurnFinished),
            Step::SendPrompt("ASK"),
            Step::Wait(Wait::Question),
            Step::Interrupt,
            Step::Wait(Wait::TurnFinished),
        ]],
        ..BASIC
    },
    Scenario {
        name: "sessions",
        settings: Some(SESSIONS_SETTINGS),
        allow_notices: true,
        allow_failed_turns: true,
        replies: sessions_replies,
        processes: &[&[
            Step::Prompt("One"),
            Step::Prompt("RETRY"),
            Step::Compact,
            Step::Wait(Wait::CompactionEnd),
            Step::Prompt("FAIL"),
            Step::FreshSession,
            Step::Prompt("Two"),
        ]],
        ..BASIC
    },
    Scenario {
        name: "rewind_and_fork",
        allow_notices: true,
        replies: rewind_and_fork_replies,
        processes: &[
            &[
                Step::Prompt("One"),
                Step::Prompt("Two"),
                Step::Rewind { anchor_index: 0 },
                Step::Prompt("Three"),
                Step::RewindMissing,
            ],
            &[Step::Resume, Step::Prompt("Four")],
            &[Step::Fork { anchor_index: 1 }, Step::Prompt("Five")],
        ],
        ..BASIC
    },
];

/// A reply with the token counts that the fixtures pin.
fn with_pinned_usage(reply: Reply) -> Reply {
    reply.usage(1000, 600, 20)
}

fn slow_bash() -> Reply {
    Reply::tool_call("bash", json!({"command": "echo start; sleep 2; echo end"}))
}

fn streaming() -> Vec<Reply> {
    // The sleeps put the calls' output in the same order each time: "one", the failure, "two".
    let calls = Reply::reasoning("I need ")
        .and_reasoning("two tools.")
        .and_text("Running them.")
        .and_tool_call("bash", json!({"command": "echo one; sleep 1; echo two"}))
        .and_tool_call("bash", json!({"command": "sleep 0.5; echo three; exit 1"}));
    let done = Reply::text("The tools ").and_text("are done.");
    [calls, done, Reply::text("ok")]
        .map(with_pinned_usage)
        .into()
}

fn tool_images() -> Vec<Reply> {
    let read = Reply::tool_call("read", json!({"path": "red.png"}));
    [read, Reply::text("Red")].map(with_pinned_usage).into()
}

fn steer_replies() -> Vec<Reply> {
    [slow_bash(), Reply::text("first"), Reply::text("second")]
        .map(with_pinned_usage)
        .into()
}

fn interrupt_replies() -> Vec<Reply> {
    vec![
        Reply::text("word0 ").hold_end(),
        with_pinned_usage(Reply::text("ok")),
    ]
}

fn interrupt_tool_replies() -> Vec<Reply> {
    [slow_bash(), Reply::text("first"), Reply::text("done")]
        .map(with_pinned_usage)
        .into()
}

fn compacting_replies() -> Vec<Reply> {
    vec![
        slow_bash().usage(195_000, 0, 20),
        Reply::text("summary").delay(Duration::from_secs(1)),
        with_pinned_usage(Reply::text("done")),
    ]
}

fn interrupt_starting_replies() -> Vec<Reply> {
    vec![
        slow_bash().usage(195_000, 0, 20),
        Reply::text("summary").delay(Duration::from_secs(1)),
        Reply::text("summary").delay(Duration::from_secs(1)),
        with_pinned_usage(Reply::text("done")),
    ]
}

fn withdraw_steer_replies() -> Vec<Reply> {
    [
        slow_bash(),
        Reply::text("one"),
        Reply::text("two"),
        Reply::text("done"),
    ]
    .map(with_pinned_usage)
    .into()
}

fn withdraw_too_late_replies() -> Vec<Reply> {
    [slow_bash(), Reply::text("first"), Reply::text("second")]
        .map(with_pinned_usage)
        .into()
}

fn withdraw_all_at_once_replies() -> Vec<Reply> {
    [slow_bash(), Reply::text("done")]
        .map(with_pinned_usage)
        .into()
}

fn withdraw_compacting_replies() -> Vec<Reply> {
    vec![
        slow_bash().usage(195_000, 0, 20),
        with_pinned_usage(Reply::text("after heron")),
        Reply::text("summary").delay(Duration::from_secs(1)),
        with_pinned_usage(Reply::text("done")),
    ]
}

fn dialogs_replies() -> Vec<Reply> {
    let ask = || with_pinned_usage(Reply::tool_call("ask", json!({})));
    vec![ask(), with_pinned_usage(Reply::text("done")), ask()]
}

fn questions_replies() -> Vec<Reply> {
    let args = json!({
        "questions": [
            {
                "question": "Which color should the button have?",
                "header": "Color",
                "options": [
                    {"label": "Red (Recommended)", "description": "Stands out"},
                    {"label": "Blue", "description": "Fits the logo"},
                ],
            },
            {
                "question": "Which sizes do you need?",
                "header": "Sizes",
                "multiSelect": true,
                "options": [
                    {"label": "Small", "description": "16 px"},
                    {"label": "Large", "description": "64 px"},
                ],
            },
            {
                "question": "Where should it go?",
                "header": "Place",
                "options": [
                    {"label": "Header", "description": "Always in view"},
                    {"label": "Footer", "description": "Out of the way"},
                ],
            },
        ]
    });
    let ask = || with_pinned_usage(Reply::tool_call("ask_user_question", args.clone()));
    vec![
        ask(),
        with_pinned_usage(Reply::text("noted")),
        ask(),
        with_pinned_usage(Reply::text("ok")),
        ask(),
    ]
}

fn sessions_replies() -> Vec<Reply> {
    vec![
        with_pinned_usage(Reply::text("one")),
        Reply::refusal(503, None, "overloaded"),
        with_pinned_usage(Reply::text("retried")),
        // Manual compaction splits the retried turn (history + turn prefix), calling twice.
        with_pinned_usage(Reply::text("ok")),
        with_pinned_usage(Reply::text("ok")),
        Reply::refusal(400, Some("bad_request"), "failed"),
        with_pinned_usage(Reply::text("two")),
    ]
}

fn rewind_and_fork_replies() -> Vec<Reply> {
    ["one", "two", "three", "four", "five"]
        .map(|text| with_pinned_usage(Reply::text(text)))
        .into()
}

pub fn run(root: &Path, scenario: &str, bin: Option<&Path>) -> Result<(), String> {
    let binary = bin.unwrap_or_else(|| Path::new("pi"));
    let recording = record_with(root, scenario, binary, record::scratch_dir)?;
    record::pin_events(
        root,
        "pi_replay",
        "recorded_events_and_wire_bytes_match",
        &recording,
    )
}

/// Records `scenario` with the pi at `binary`, in the directory that `new_scratch` makes, and
/// writes its transcript under `root`. Returns the recording as `<version>/<scenario>`.
fn record_with(
    root: &Path,
    scenario: &str,
    binary: &Path,
    new_scratch: impl FnOnce() -> Result<PathBuf, String>,
) -> Result<String, String> {
    let scenario = SCENARIOS
        .iter()
        .find(|known| known.name == scenario)
        .ok_or_else(|| {
            let known: Vec<&str> = SCENARIOS.iter().map(|known| known.name).collect();
            format!("unknown scenario {scenario:?}; known: {}", known.join(", "))
        })?;
    let tested = PiAdapter::new(HeadlessSession::New { session_id: None }).tested_versions();
    let version = record::harness_version(binary)
        .map_err(|err| format!("{err}{}", how_to_run(&tested, scenario.name)))?;
    check_version(&version, &tested, scenario.name)?;

    let scratch = new_scratch()?;
    let recorded = record(scenario, &scratch, binary);
    // Best effort: a leftover temporary directory is harmless.
    let _ = std::fs::remove_dir_all(&scratch);
    let transcript = recorded?;

    let dir = root.join("crates/stead-harness/fixtures/pi").join(&version);
    let path = dir.join(format!("{}.jsonl", scenario.name));
    let io = |err: std::io::Error| format!("{}: {err}", path.display());
    std::fs::create_dir_all(&dir).map_err(io)?;
    std::fs::write(&path, transcript).map_err(io)?;
    println!("Wrote {}", path.display());
    Ok(format!("{version}/{}", scenario.name))
}

/// Refuses to record with a pi version outside `PiAdapter`'s tested range.
fn check_version(version: &str, tested: &TestedVersionRange, scenario: &str) -> Result<(), String> {
    if tested.check_str(version) == VersionCheck::Tested {
        return Ok(());
    }
    Err(format!(
        "pi {version} is not in PiAdapter's tested versions ({tested}).{}\
         \nTo move to a new version, update PiAdapter::tested_versions and record the fixtures \
         of every scenario in tests/pi_replay.rs.",
        how_to_run(tested, scenario)
    ))
}

/// The lines that say how to record with a tested pi, which need not be on `PATH`.
fn how_to_run(tested: &TestedVersionRange, scenario: &str) -> String {
    let TestedVersionRange::Range { min, max } = tested else {
        return String::new();
    };
    let target = max.as_ref().unwrap_or(min);
    let package = format!("npm:@earendil-works/pi-coding-agent@{target}");
    format!(
        "\nRun with a tested version: cargo xtask record-harness \
         --bin \"$(mise where {package})/node_modules/.bin/pi\" pi {scenario}\
         \nIf it is missing, install it with: mise install {package}"
    )
}

/// The `models.json` that makes the model at `url` pi's `scripted/small`.
fn models_json(url: &str) -> String {
    json!({"providers": {"scripted": {
        "baseUrl": url,
        "api": "openai-completions",
        "apiKey": "dummy",
        "compat": {"supportsDeveloperRole": false, "supportsReasoningEffort": true},
        "models": [{
            "id": "small",
            "reasoning": true,
            "input": ["text", "image"],
            "cost": {"input": 1, "output": 5, "cacheRead": 0.1, "cacheWrite": 1.25},
            "contextWindow": 200_000,
            "maxTokens": 8000,
        }],
    }}})
    .to_string()
}

/// Builds a minimal valid RGB PNG of `width` x `height` using an uncompressed zlib stored block.
fn solid_png(width: u32, height: u32) -> Vec<u8> {
    let row_len = 1 + (width as usize) * 3;
    let raw_len = row_len * (height as usize);
    let mut raw = vec![0u8; raw_len];
    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.extend_from_slice(&[0x78, 0x01]);
    let chunks: Vec<&[u8]> = raw.chunks(65_535).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = u8::from(idx + 1 == chunks.len());
        zlib.push(is_last);
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    raw.clear();
    let adler = adler32(&vec![0u8; raw_len]);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = 0xffff_ffffu32;
    for &byte in kind.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &byte in data {
        s1 = (s1 + u32::from(byte)) % 65_521;
        s2 = (s2 + s1) % 65_521;
    }
    (s2 << 16) | s1
}

/// Runs the scenario in `scratch` and returns the scrubbed transcript.
fn record(scenario: &Scenario, scratch: &Path, binary: &Path) -> Result<String, String> {
    let work = scratch.join("work");
    let home = scratch.join(HOME);
    let agent = home.join(".pi/agent");
    let state = scratch.join("state");
    let extra_ext_dir = scratch.join("ext");
    let write = |path: PathBuf, contents: &[u8]| {
        let io = |err: std::io::Error| format!("{}: {err}", path.display());
        std::fs::create_dir_all(path.parent().expect("under the scratch directory")).map_err(io)?;
        std::fs::write(&path, contents).map_err(io)
    };
    std::fs::create_dir_all(&work).map_err(|err| format!("{}: {err}", work.display()))?;
    for (name, contents) in scenario.files {
        write(work.join(name), contents)?;
    }
    let model = ScriptedModel::start((scenario.replies)()).map_err(|err| err.to_string())?;
    write(
        agent.join("models.json"),
        models_json(&model.url).as_bytes(),
    )?;
    if let Some(settings) = scenario.settings {
        write(agent.join("settings.json"), settings.as_bytes())?;
    }
    for (name, source) in scenario.installed_extensions {
        write(agent.join("extensions").join(name), source.as_bytes())?;
    }
    let mut extra_ext_paths = Vec::new();
    for (name, source) in scenario.extra_extensions {
        let path = extra_ext_dir.join(name);
        write(path.clone(), source.as_bytes())?;
        extra_ext_paths.push(path);
    }

    let utf8 = home.to_str().ok_or("the scratch directory is not UTF-8")?;
    let mut transcript = String::new();
    let mut commands = 0usize;
    let mut next_fork_id = 2usize;
    let mut anchors: Vec<Anchor> = Vec::new();

    for (proc_idx, steps) in scenario.processes.iter().enumerate() {
        let (session, start_steps) = if proc_idx == 0 {
            (
                HeadlessSession::New {
                    session_id: Some(NativeSessionId::new(SESSION_ID)),
                },
                *steps,
            )
        } else {
            match steps.first() {
                Some(Step::Resume) => (
                    HeadlessSession::Resume {
                        session_id: NativeSessionId::new(SESSION_ID),
                    },
                    &steps[1..],
                ),
                Some(Step::Fork { anchor_index }) => {
                    let at = anchors
                        .get(*anchor_index)
                        .cloned()
                        .ok_or("missing anchor for Fork")?;
                    // Use a placeholder UUID so pi's `<timestamp>_<uuid>.jsonl` session filename
                    // stays deterministic even though scrub.rs skips UUIDs after `_`.
                    let fork_id = format!("00000000-0000-4000-8000-{next_fork_id:012}");
                    next_fork_id += 1;
                    (
                        HeadlessSession::Fork {
                            parent_session_id: NativeSessionId::new(SESSION_ID),
                            at: Some(at),
                            session_id: Some(NativeSessionId::new(fork_id)),
                        },
                        &steps[1..],
                    )
                }
                _ => return Err("later pi process must start with Resume or Fork".to_owned()),
            }
        };
        let adapter = PiAdapter::new(session.clone());
        let mut request = HeadlessLaunchRequest::new_session(&work);
        request.session = session.clone();
        request.state_dir = Some(state.clone());
        request.model = Some("small".to_owned());
        request.profile.home_dir = Some(agent.clone());
        request
            .profile
            .env
            .insert("HOME".to_owned(), utf8.to_owned());
        let mut extra_args = vec![
            "--offline".to_owned(),
            "--provider".to_owned(),
            "scripted".to_owned(),
            "--no-skills".to_owned(),
            "--no-prompt-templates".to_owned(),
            "--no-context-files".to_owned(),
            "--system-prompt".to_owned(),
            SYSTEM_PROMPT.to_owned(),
            "--tools".to_owned(),
            scenario.tools.to_owned(),
        ];
        for ext in &extra_ext_paths {
            extra_args.push("--extension".to_owned());
            extra_args.push(ext.to_string_lossy().into_owned());
        }
        request.profile.extra_args = extra_args;
        let spec = adapter
            .headless_launch_spec(&request)
            .map_err(|err| err.to_string())?;
        for file in &spec.state_files {
            write(state.join(&file.relative_path), file.contents.as_bytes())?;
        }

        let mut command = Process::new(binary);
        command
            .args(&spec.args)
            .env_clear()
            .envs(std::env::var_os("PATH").map(|path| ("PATH", path)))
            .envs(&spec.env)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut recording = Recording::start(
            adapter,
            command,
            &session,
            scenario.allow_notices,
            scenario.allow_failed_turns,
            &mut transcript,
        )?;
        recording.read_until(
            |event, _| Ok(matches!(event, EventKind::SessionStarted { .. })),
            Vec::new(),
        )?;
        for step in start_steps {
            recording.step(*step, &mut commands, &mut anchors)?;
        }
        recording.finish()?;
    }
    model.finish()?;
    scrubbed(&transcript, scratch, &model.url)
}

/// Replaces what the scratch directory, the user's home and the scripted model put on the wire.
fn scrubbed(transcript: &str, scratch: &Path, model_url: &str) -> Result<String, String> {
    let work = scratch.join("work");
    let mut literals = record::literals(
        &work,
        Some(&scratch.join(HOME)),
        None,
        record::environment(),
    );
    let mut add = |private: String, placeholder: &str| {
        literals.push(Literal {
            private,
            placeholder: placeholder.to_owned(),
            is_path: true,
        });
    };
    if let Some(work) = work.to_str() {
        // pi names a session's directory after its working directory, and keeps more of it than
        // the dashed name that Claude has.
        add(session_dir_name(work), &session_dir_name("/work"));
    }
    // The extension is in the state directory.
    if let Some(scratch) = scratch.to_str() {
        add(scratch.to_owned(), "/scratch");
    }
    // An installed pi can name its own files.
    if let Some(home) = std::env::home_dir().as_deref().and_then(Path::to_str) {
        add(home.to_owned(), "/home/user");
    }
    add(model_url.to_owned(), MODEL_URL);
    scrub::transcript(transcript, &literals)
}

/// The name of the directory that pi keeps a working directory's sessions in.
fn session_dir_name(cwd: &str) -> String {
    let cwd = cwd.strip_prefix('/').unwrap_or(cwd);
    format!("--{}--", cwd.replace(['/', '\\', ':'], "-"))
}

type RecordedEvent = (EventKind, Option<Anchor>);

enum Poll {
    Line(String),
    Events(Vec<RecordedEvent>),
    Eof,
}

/// One running pi and the adapter that drives it.
struct Recording<'a> {
    adapter: PiAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: &'a mut String,
    allow_notices: bool,
    allow_failed_turns: bool,
    open_request: Option<RequestId>,
    started_at: Instant,
}

impl<'a> Recording<'a> {
    fn start(
        adapter: PiAdapter,
        mut command: Process,
        session: &HeadlessSession,
        allow_notices: bool,
        allow_failed_turns: bool,
        transcript: &'a mut String,
    ) -> Result<Self, String> {
        let mut child = command
            .spawn()
            .map_err(|err| format!("{}: {err}", command.get_program().display()))?;
        let stdin = child.stdin.take();
        let output = child.stdout.take().expect("stdout is piped");
        let (sender, stdout) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let mut recording = Self {
            adapter,
            child,
            stdin,
            stdout,
            transcript,
            allow_notices,
            allow_failed_turns,
            open_request: None,
            started_at: Instant::now(),
        };
        let launch = serde_json::to_string(session).map_err(|err| err.to_string())?;
        record::push(recording.transcript, "launch", &launch);
        recording.drain()?;
        Ok(recording)
    }

    fn next_id(commands: &mut usize) -> CommandId {
        *commands += 1;
        CommandId::new(format!("cmd-{commands}"))
    }

    fn send(&mut self, id: CommandId, body: CommandBody) -> Result<Vec<RecordedEvent>, String> {
        let command = Command::new(id, body);
        let recorded = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        record::push(self.transcript, "command", &recorded);
        self.adapter.handle_command(command);
        self.drain()
    }

    fn step(
        &mut self,
        step: Step,
        commands: &mut usize,
        anchors: &mut Vec<Anchor>,
    ) -> Result<(), String> {
        match step {
            Step::Prompt(text) => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Prompt {
                        content: vec![ContentBlock::text(text)],
                    },
                )?;
                self.wait_turn(events, anchors)
            }
            Step::SendPrompt(text) => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Prompt {
                        content: vec![ContentBlock::text(text)],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Rename(title) => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Rename {
                        title: title.to_owned(),
                    },
                )?;
                self.read_until(
                    |event, _| Ok(matches!(event, EventKind::TitleChanged { .. })),
                    events,
                )
            }
            Step::Compact => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Compact { instructions: None },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::FreshSession => {
                let events = self.send(Self::next_id(commands), CommandBody::FreshSession)?;
                self.read_until(
                    |event, _| Ok(matches!(event, EventKind::SessionSwitched { .. })),
                    events,
                )
            }
            Step::Steer(text) => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Steer {
                        content: vec![ContentBlock::text(text)],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::SteerWidePng(text) => {
                let png = solid_png(2100, 8);
                let attachment = self
                    .adapter
                    .native_attachment("image/png", &png)
                    .ok_or("pi adapter rejected image/png attachment")?;
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::Steer {
                        content: vec![
                            ContentBlock::text(text),
                            ContentBlock::attachment(attachment),
                        ],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Withdraw(target) => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::WithdrawSteer {
                        steer: CommandId::new(format!("cmd-{target}")),
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Interrupt => {
                let events = self.send(Self::next_id(commands), CommandBody::Interrupt)?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Wait(Wait::AssistantStart) => self.wait_with_capture(
                |event| matches!(event, EventKind::AssistantTextDelta { .. }),
                anchors,
            ),
            Step::Wait(Wait::ToolStart) => self.wait_with_capture(
                |event| matches!(event, EventKind::ToolCallStarted { .. }),
                anchors,
            ),
            Step::Wait(Wait::CompactionStart) => {
                let line = self.wait_raw_line(
                    |line| line.contains(r#""type":"compaction_start""#),
                    anchors,
                )?;
                let events = self.feed_line(&line)?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Wait(Wait::CompactionEnd) => {
                let line = self
                    .wait_raw_line(|line| line.contains(r#""type":"compaction_end""#), anchors)?;
                let events = self.feed_line(&line)?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Wait(Wait::Question) => {
                if self.open_request.is_some() {
                    return Ok(());
                }
                self.wait_with_capture(
                    |event| matches!(event, EventKind::QuestionAsked { .. }),
                    anchors,
                )
            }
            Step::Wait(Wait::TurnFinished) => self.wait_turn(Vec::new(), anchors),
            Step::WithdrawAtTurnEnd(target) => {
                let buffered =
                    self.wait_raw_line(|line| line.contains(r#""type":"turn_end""#), anchors)?;
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::WithdrawSteer {
                        steer: CommandId::new(format!("cmd-{target}")),
                    },
                )?;
                self.capture(events, anchors);
                let events = self.feed_line(&buffered)?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::AnswerSelect(option) => {
                let request_id = self
                    .open_request
                    .take()
                    .ok_or("no open select dialog to answer")?;
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::AnswerQuestion {
                        request_id,
                        answers: vec![QuestionAnswer {
                            question_id: QuestionId::new("answer"),
                            selected: vec![OptionId::new(option)],
                            text: None,
                        }],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::AnswerConfirm(yes) => {
                let request_id = self
                    .open_request
                    .take()
                    .ok_or("no open confirm dialog to answer")?;
                let choice = if yes { "yes" } else { "no" };
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::AnswerQuestion {
                        request_id,
                        answers: vec![QuestionAnswer {
                            question_id: QuestionId::new("answer"),
                            selected: vec![OptionId::new(choice)],
                            text: None,
                        }],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::AnswerInput(text) => {
                let request_id = self
                    .open_request
                    .take()
                    .ok_or("no open input dialog to answer")?;
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::AnswerQuestion {
                        request_id,
                        answers: vec![QuestionAnswer {
                            question_id: QuestionId::new("answer"),
                            selected: Vec::new(),
                            text: Some(text.to_owned()),
                        }],
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::AnswerQuestions(answers) => {
                let request_id = self
                    .open_request
                    .take()
                    .ok_or("no open question request to answer")?;
                let answers = answers
                    .iter()
                    .map(|(qid, selected, text)| QuestionAnswer {
                        question_id: QuestionId::new(*qid),
                        selected: selected.iter().copied().map(OptionId::new).collect(),
                        text: text.map(str::to_owned),
                    })
                    .collect();
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::AnswerQuestion {
                        request_id,
                        answers,
                    },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::DismissQuestion => {
                let request_id = self
                    .open_request
                    .take()
                    .ok_or("no open dialog to dismiss")?;
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::DismissQuestion { request_id },
                )?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::Rewind { anchor_index } => {
                let anchor = anchors
                    .get(anchor_index)
                    .cloned()
                    .ok_or("missing anchor for Rewind")?;
                let events =
                    self.send(Self::next_id(commands), CommandBody::RewindTo { anchor })?;
                self.capture(events, anchors);
                Ok(())
            }
            Step::RewindMissing => {
                let events = self.send(
                    Self::next_id(commands),
                    CommandBody::RewindTo {
                        anchor: Anchor::pi_entry_id("00000000"),
                    },
                )?;
                self.read_until(
                    |event, _| Ok(matches!(event, EventKind::Notice { .. })),
                    events,
                )
            }
            Step::Resume | Step::Fork { .. } => Err("Resume/Fork must start a process".to_owned()),
        }
    }

    fn capture(&mut self, events: Vec<RecordedEvent>, anchors: &mut Vec<Anchor>) {
        for (kind, anchor) in events {
            match kind {
                EventKind::QuestionAsked { request_id, .. } => {
                    self.open_request = Some(request_id);
                }
                EventKind::AssistantMessageFinished { .. } => {
                    if let Some(anchor) = anchor {
                        anchors.push(anchor);
                    }
                }
                _ => {}
            }
        }
    }

    fn wait_with_capture(
        &mut self,
        predicate: impl Fn(&EventKind) -> bool,
        anchors: &mut Vec<Anchor>,
    ) -> Result<(), String> {
        loop {
            let events = self.read()?.ok_or("pi's output ended")?;
            let matched = events.iter().any(|(event, _)| predicate(event));
            self.capture(events, anchors);
            if matched {
                return Ok(());
            }
        }
    }

    fn wait_turn(
        &mut self,
        mut events: Vec<RecordedEvent>,
        anchors: &mut Vec<Anchor>,
    ) -> Result<(), String> {
        loop {
            let finished = events.iter().find_map(|(event, _)| match event {
                EventKind::TurnFinished { outcome } => Some(outcome.clone()),
                _ => None,
            });
            self.capture(events, anchors);
            if let Some(outcome) = finished {
                return match outcome {
                    TurnOutcome::Completed | TurnOutcome::Interrupted => Ok(()),
                    TurnOutcome::Failed { .. } if self.allow_failed_turns => Ok(()),
                    other => Err(format!("the Turn ended {other:?}")),
                };
            }
            events = self.read()?.ok_or("pi's output ended")?;
        }
    }

    /// Reads until `is_done` holds for one of `events`, or of those that follow them.
    fn read_until(
        &mut self,
        is_done: impl Fn(&EventKind, Option<&Anchor>) -> Result<bool, String>,
        mut events: Vec<RecordedEvent>,
    ) -> Result<(), String> {
        loop {
            for (event, anchor) in &events {
                if is_done(event, anchor.as_ref())? {
                    return Ok(());
                }
            }
            events = self.read()?.ok_or("pi's output ended")?;
        }
    }

    /// Records what the adapter has to write, and writes it. Returns its events. A notice says
    /// that something went wrong unless the scenario permits notices.
    fn drain(&mut self) -> Result<Vec<RecordedEvent>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => match &event.kind {
                    EventKind::Notice { text, .. } if !self.allow_notices => {
                        return Err(format!("a notice: {text}"));
                    }
                    _ => events.push((event.kind, event.anchor)),
                },
                AdapterOutput::WriteBytes(write) => {
                    let text = std::str::from_utf8(&write.bytes).map_err(|err| err.to_string())?;
                    for line in text.lines() {
                        record::push(self.transcript, "stdin", line);
                    }
                    let stdin = self.stdin.as_mut().ok_or("pi's input is closed")?;
                    stdin
                        .write_all(&write.bytes)
                        .and_then(|()| stdin.flush())
                        .map_err(|err| format!("writing to pi: {err}"))?;
                }
                other => return Err(format!("the adapter put out {other:?}")),
            }
        }
        Ok(events)
    }

    /// Waits for a raw stdout line matching `predicate`, feeding earlier lines and any tick
    /// events along the way, while leaving the matched line un-fed for the caller.
    fn wait_raw_line(
        &mut self,
        predicate: impl Fn(&str) -> bool,
        anchors: &mut Vec<Anchor>,
    ) -> Result<String, String> {
        loop {
            match self.next_line_or_ticks()? {
                Poll::Line(line) => {
                    if predicate(&line) {
                        return Ok(line);
                    }
                    let events = self.feed_line(&line)?;
                    self.capture(events, anchors);
                }
                Poll::Events(events) => self.capture(events, anchors),
                Poll::Eof => return Err("pi's output ended".to_owned()),
            }
        }
    }

    /// Waits for the next stdout line while firing due adapter ticks under a single cumulative
    /// `SILENCE_LIMIT` deadline. Returns tick events immediately when a tick emits any.
    fn next_line_or_ticks(&mut self) -> Result<Poll, String> {
        let deadline = Instant::now() + record::SILENCE_LIMIT;
        loop {
            let now_ms = i64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(i64::MAX);
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| format!("pi was silent for {:?}", record::SILENCE_LIMIT))?;
            let timeout = match self.adapter.next_tick() {
                Some(next) if next.0 <= now_ms => {
                    self.adapter.tick(ClockTick(now_ms));
                    let events = self.drain()?;
                    if !events.is_empty() {
                        return Ok(Poll::Events(events));
                    }
                    continue;
                }
                Some(next) => Duration::from_millis(u64::try_from(next.0 - now_ms).unwrap_or(0))
                    .min(remaining),
                None => remaining,
            };
            match self.stdout.recv_timeout(timeout) {
                Ok(line) => {
                    return line
                        .map(Poll::Line)
                        .map_err(|err| format!("reading from pi: {err}"));
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(Poll::Eof),
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err(format!("pi was silent for {:?}", record::SILENCE_LIMIT));
                    }
                    if self.adapter.next_tick().is_some() {
                        let elapsed = i64::try_from(self.started_at.elapsed().as_millis())
                            .unwrap_or(i64::MAX);
                        self.adapter.tick(ClockTick(elapsed));
                        let events = self.drain()?;
                        if !events.is_empty() {
                            return Ok(Poll::Events(events));
                        }
                    } else {
                        return Err(format!("pi was silent for {:?}", record::SILENCE_LIMIT));
                    }
                }
            }
        }
    }

    fn feed_line(&mut self, line: &str) -> Result<Vec<RecordedEvent>, String> {
        record::push(self.transcript, "stdout", line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain()
    }

    /// Reads one line or tick-emitted event batch from pi. `None` once its output has ended.
    fn read(&mut self) -> Result<Option<Vec<RecordedEvent>>, String> {
        match self.next_line_or_ticks()? {
            Poll::Line(line) => self.feed_line(&line).map(Some),
            Poll::Events(events) => Ok(Some(events)),
            Poll::Eof => Ok(None),
        }
    }

    /// Closes stdin, records what pi still writes without ticking timers that could emit writes,
    /// and waits for it to exit.
    fn finish(mut self) -> Result<(), String> {
        self.stdin = None;
        loop {
            let line = match self.stdout.recv_timeout(record::SILENCE_LIMIT) {
                Ok(line) => line.map_err(|err| format!("reading from pi: {err}"))?,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!("pi was silent for {:?}", record::SILENCE_LIMIT));
                }
            };
            self.feed_line(&line)?;
        }
        record::push(self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
        let status = self.child.wait().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("pi exited with {status}"))
        }
    }
}

impl Drop for Recording<'_> {
    /// Ends a pi left running by an abandoned recording.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};
    use stead_harness::adapter::Adapter;
    use stead_harness::capabilities::{HarnessVersion, TestedVersionRange};
    use stead_harness::launch::HeadlessSession;
    use stead_harness::pi::PiAdapter;
    use uuid::Uuid;

    use super::{SCENARIOS, check_version, models_json, record_with, scrubbed, solid_png};

    /// A new directory that is removed with the value.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("stead-xtask-pi-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }

        /// An executable that stands in for pi: it says `version` when asked for it, and
        /// otherwise runs `script`. It appends the first argument of every run to `runs`.
        fn fake_pi(&self, version: &str, script: &str) -> PathBuf {
            let path = self.0.join("fake-pi");
            let runs = self.0.join("runs");
            let text = format!(
                "#!/bin/sh\necho \"$1\" >> '{}'\n\
                 if [ \"$1\" = --version ]; then echo {version}; exit 0; fi\n{script}\n",
                runs.display()
            );
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn no_scratch() -> Result<PathBuf, String> {
        panic!("a scratch directory was made")
    }

    /// A version that the adapter was tested with.
    fn tested_version() -> String {
        let adapter = PiAdapter::new(HeadlessSession::New { session_id: None });
        match adapter.tested_versions() {
            TestedVersionRange::Range { min, .. } => min.to_string(),
            range => panic!("{range:?}"),
        }
    }

    #[test]
    fn every_pi_replay_scenario_is_registered() {
        assert_eq!(SCENARIOS.len(), 15);
    }

    #[test]
    fn solid_png_has_requested_dimensions() {
        let png = solid_png(2100, 8);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 2100);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 8);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn an_unknown_scenario_is_refused_before_pi_runs() {
        let dir = TestDir::new();
        let pi = dir.fake_pi(&tested_version(), "");

        let err = record_with(&dir.0, "nope", &pi, no_scratch).unwrap_err();

        assert!(err.contains("unknown scenario \"nope\""), "{err}");
        assert!(err.contains("streaming, tool_images"), "{err}");
        assert!(err.contains("rewind_and_fork"), "{err}");
        assert_eq!(dir.read("runs"), "");
    }

    #[test]
    fn an_untested_version_is_refused_before_pi_is_launched() {
        let dir = TestDir::new();
        let pi = dir.fake_pi("0.0.1", "");

        let err = record_with(&dir.0, "streaming", &pi, no_scratch).unwrap_err();

        assert!(err.contains("pi 0.0.1 is not in"), "{err}");
        assert_eq!(dir.read("runs"), "--version\n");
    }

    #[test]
    fn a_version_is_tested_only_within_the_range_and_the_refusal_says_how_to_run_one() {
        let tested =
            TestedVersionRange::bounded(HarnessVersion::new(1, 0, 1), HarnessVersion::new(1, 0, 3))
                .unwrap();

        for inside in ["1.0.1", "1.0.2", "1.0.3"] {
            assert_eq!(check_version(inside, &tested, "streaming"), Ok(()));
        }
        for outside in ["1.0.0", "1.0.4"] {
            let err = check_version(outside, &tested, "streaming").unwrap_err();
            assert!(err.contains(outside), "{err}");
            assert!(err.contains("1.0.1 to 1.0.3"), "{err}");
            let command = "cargo xtask record-harness \
                           --bin \"$(mise where npm:@earendil-works/pi-coding-agent@1.0.3)\
                           /node_modules/.bin/pi\" pi streaming";
            assert!(err.contains(command), "{err}");
            assert!(!err.contains("PATH="), "{err}");
            let install = "mise install npm:@earendil-works/pi-coding-agent@1.0.3";
            assert!(err.contains(install), "{err}");
        }
    }

    #[test]
    fn models_json_declares_one_model_at_the_scripted_server() {
        let models: Value = serde_json::from_str(&models_json("http://127.0.0.1:4242/v1")).unwrap();

        assert_eq!(
            models,
            json!({"providers": {"scripted": {
                "baseUrl": "http://127.0.0.1:4242/v1",
                "api": "openai-completions",
                "apiKey": "dummy",
                "compat": {"supportsDeveloperRole": false, "supportsReasoningEffort": true},
                "models": [{
                    "id": "small",
                    "reasoning": true,
                    "input": ["text", "image"],
                    "cost": {"input": 1, "output": 5, "cacheRead": 0.1, "cacheWrite": 1.25},
                    "contextWindow": 200_000,
                    "maxTokens": 8000,
                }],
            }}})
        );
    }

    #[test]
    fn pi_runs_in_a_throwaway_home_with_the_extension_and_a_cleared_environment() {
        let dir = TestDir::new();
        let dumps = dir.0.display();
        // It reads the adapter's first line, so that the recorder's write can't fail.
        let script = format!(
            "read -r line\n\
             echo \"$line\" > '{dumps}/stdin'\n\
             env > '{dumps}/env'\n\
             pwd > '{dumps}/cwd'\n\
             printf '%s\\n' \"$@\" > '{dumps}/args'\n\
             cat \"$PI_CODING_AGENT_DIR/models.json\" > '{dumps}/models.json'\n\
             cat \"$2\" > '{dumps}/extension'"
        );
        let pi = dir.fake_pi(&tested_version(), &script);
        let scratch = dir.0.join("scratch");
        let made = scratch.clone();

        let err = record_with(&dir.0, "tool_images", &pi, move || {
            std::fs::create_dir(&made).unwrap();
            Ok(made)
        })
        .unwrap_err();

        assert!(err.contains("pi's output ended"), "{err}");
        let scratch = scratch.display().to_string();
        let env = dir.read("env");
        let set = |line: String| env.lines().any(|set| set == line);
        assert!(set(format!("HOME={scratch}/user")), "{env}");
        assert!(
            set(format!("PI_CODING_AGENT_DIR={scratch}/user/.pi/agent")),
            "{env}"
        );
        // Cargo sets it for this test, so it would be there if the environment were passed on.
        assert!(!env.contains("CARGO_MANIFEST_DIR="), "{env}");
        assert_eq!(dir.read("cwd"), format!("{scratch}/work\n"));

        let args = dir.read("args");
        let args: Vec<&str> = args.lines().collect();
        let extension = format!("{scratch}/state/pi/stead.ts");
        assert_eq!(args[..2], ["--extension", extension.as_str()]);
        for pair in [
            ["--mode", "rpc"],
            ["--provider", "scripted"],
            ["--model", "small"],
            ["--tools", "read"],
        ] {
            assert!(args.windows(2).any(|found| found == pair), "{args:?}");
        }
        assert!(args.contains(&"--offline"), "{args:?}");
        assert!(dir.read("extension").contains("ask_user_question"));
        let models: Value = serde_json::from_str(&dir.read("models.json")).unwrap();
        let url = models["providers"]["scripted"]["baseUrl"].as_str().unwrap();
        assert!(url.starts_with("http://127.0.0.1:"), "{url}");
        assert!(dir.read("stdin").contains("get_state"));

        // Nothing is left behind, and an abandoned recording writes no fixture.
        assert!(!Path::new(&scratch).exists());
        assert!(!dir.0.join("crates").exists());
    }

    #[test]
    fn a_notice_after_the_last_step_abandons_the_recording() {
        let dir = TestDir::new();
        // pi's own lines for this scenario, from its fixture, then an extension that fails.
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
            "../crates/stead-harness/fixtures/pi/{}/tool_images.jsonl",
            tested_version()
        ));
        let fixture = std::fs::read_to_string(fixture).unwrap();
        let said: Vec<&str> = fixture
            .lines()
            .filter_map(|line| line.strip_prefix("{\"stdout\":")?.strip_suffix('}'))
            .collect();
        let answered = said
            .iter()
            .position(|line| line.contains(r#""command":"get_state""#))
            .unwrap()
            + 1;
        let error = r#"{"type":"extension_error","extensionPath":"x.ts","event":"agent_end","error":"boom"}"#;
        std::fs::write(dir.0.join("state"), said[..answered].join("\n") + "\n").unwrap();
        let turn = said[answered..].join("\n");
        std::fs::write(dir.0.join("turn"), format!("{turn}\n{error}\n")).unwrap();
        let dumps = dir.0.display();
        // It answers each of the adapter's two lines, and waits for its input to close.
        let script = format!(
            "read -r line\ncat '{dumps}/state'\nread -r line\ncat '{dumps}/turn'\ncat > /dev/null"
        );
        let pi = dir.fake_pi(&tested_version(), &script);
        let scratch = dir.0.join("scratch");

        let err = record_with(&dir.0, "tool_images", &pi, move || {
            std::fs::create_dir(&scratch).unwrap();
            Ok(scratch)
        })
        .unwrap_err();

        assert!(err.contains("a notice: ") && err.contains("boom"), "{err}");
        assert!(!dir.0.join("crates").exists());
    }

    #[test]
    fn a_transcript_loses_the_scratch_directory_and_the_models_port() {
        // A temporary directory with characters that pi keeps in a session directory's name.
        let scratch = Path::new("/var/folders/a_b.c/T/stead-record-1");
        let raw = concat!(
            r#"{"stdout":{"sessionFile":"/var/folders/a_b.c/T/stead-record-1/user/.pi/agent/sessions/--var-folders-a_b.c-T-stead-record-1-work--/s.jsonl"}}"#,
            "\n",
            r#"{"stdout":{"cwd":"/var/folders/a_b.c/T/stead-record-1/work","baseUrl":"http://127.0.0.1:4242/v1","extension":"/var/folders/a_b.c/T/stead-record-1/state/pi/stead.ts"}}"#,
            "\n",
        );

        let scrubbed = scrubbed(raw, scratch, "http://127.0.0.1:4242/v1").unwrap();

        assert_eq!(
            scrubbed,
            concat!(
                r#"{"stdout":{"sessionFile":"/home/user/.pi/agent/sessions/--work--/s.jsonl"}}"#,
                "\n",
                r#"{"stdout":{"cwd":"/work","baseUrl":"http://127.0.0.1:18156/v1","extension":"/scratch/state/pi/stead.ts"}}"#,
                "\n",
            )
        );
    }
}
