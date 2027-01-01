//! `cargo xtask record-harness [--bin <path>] pi <scenario>`: drives a real pi through its
//! adapter and commits the wire, scrubbed, as
//! `crates/stead-harness/fixtures/pi/<version>/<scenario>.jsonl`, in the format
//! `crates/stead-harness/tests/replay/mod.rs` describes. The `pi` on `PATH` is recorded, unless
//! `--bin <path>` names another executable. Its version must be in `PiAdapter::tested_versions`.
//!
//! - `streaming`: one reply streams reasoning and text and calls two tools. The second fails
//!   while the first is still putting out. The Thread is then renamed, and a second prompt
//!   follows.
//! - `tool_images`: `read` returns an image.
//!
//! A scripted model on localhost (`scripted_model.rs`) answers them, so recording needs no login
//! or network and spends nothing. pi runs in a throwaway `HOME` and `PI_CODING_AGENT_DIR`, with
//! only `PATH` kept from the environment, so nothing set up on this machine reaches it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};

use serde_json::json;
use stead_harness::adapter::{Adapter, AdapterOutput, OutputStream};
use stead_harness::capabilities::{TestedVersionRange, VersionCheck};
use stead_harness::command::{Command, CommandBody, CommandId, ContentBlock};
use stead_harness::event::{EventKind, NativeSessionId, TurnOutcome};
use stead_harness::launch::{HeadlessLaunchRequest, HeadlessSession};
use stead_harness::pi::PiAdapter;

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

struct Scenario {
    name: &'static str,
    /// Files put in the working directory, as name and contents.
    files: &'static [(&'static str, &'static [u8])],
    /// The tools that the model is offered.
    tools: &'static str,
    /// The scripted model's replies, one for each call.
    replies: fn() -> Vec<Reply>,
    steps: &'static [Step],
}

enum Step {
    /// A prompt, whose Turn has to complete.
    Prompt(&'static str),
    Rename(&'static str),
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        name: "streaming",
        files: &[],
        tools: "read,bash,ask_user_question",
        replies: streaming,
        steps: &[
            Step::Prompt("TOOLS please"),
            Step::Rename("Two tools"),
            Step::Prompt("Reply with ok"),
        ],
    },
    Scenario {
        name: "tool_images",
        files: &[("red.png", record::RED_PNG)],
        tools: "read",
        replies: tool_images,
        steps: &[Step::Prompt("Which color is red.png?")],
    },
];

/// A reply with the token counts that the fixtures pin.
fn with_pinned_usage(reply: Reply) -> Reply {
    reply.usage(1000, 600, 20)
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
         of every scenario in tests/pi_replay.rs, adding those this recorder lacks to its table.",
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

/// Runs the scenario in `scratch` and returns the scrubbed transcript.
fn record(scenario: &Scenario, scratch: &Path, binary: &Path) -> Result<String, String> {
    let work = scratch.join("work");
    let home = scratch.join(HOME);
    let agent = home.join(".pi/agent");
    let state = scratch.join("state");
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

    let session = HeadlessSession::New {
        session_id: Some(NativeSessionId::new(SESSION_ID)),
    };
    let adapter = PiAdapter::new(session.clone());
    let mut request = HeadlessLaunchRequest::new_session(&work);
    request.session = session.clone();
    request.state_dir = Some(state.clone());
    request.model = Some("small".to_owned());
    request.profile.home_dir = Some(agent);
    let utf8 = home.to_str().ok_or("the scratch directory is not UTF-8")?;
    request
        .profile
        .env
        .insert("HOME".to_owned(), utf8.to_owned());
    request.profile.extra_args = [
        "--offline",
        "--provider",
        "scripted",
        "--no-skills",
        "--no-prompt-templates",
        "--no-context-files",
        "--system-prompt",
        SYSTEM_PROMPT,
        "--tools",
        scenario.tools,
    ]
    .map(str::to_owned)
    .into();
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
    let mut recording = Recording::start(adapter, command, &session)?;
    recording.read_until(
        |event| Ok(matches!(event, EventKind::SessionStarted { .. })),
        Vec::new(),
    )?;
    let mut commands = 0;
    for step in scenario.steps {
        commands += 1;
        recording.step(CommandId::new(format!("cmd-{commands}")), step)?;
    }
    let transcript = recording.finish()?;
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

/// One running pi and the adapter that drives it.
struct Recording {
    adapter: PiAdapter,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<std::io::Result<String>>,
    transcript: String,
}

impl Recording {
    fn start(
        adapter: PiAdapter,
        mut command: Process,
        session: &HeadlessSession,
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
            transcript: String::new(),
        };
        let launch = serde_json::to_string(session).map_err(|err| err.to_string())?;
        record::push(&mut recording.transcript, "launch", &launch);
        recording.drain()?;
        Ok(recording)
    }

    /// Sends the step's command and reads until pi has carried it out.
    fn step(&mut self, id: CommandId, step: &Step) -> Result<(), String> {
        let body = match *step {
            Step::Prompt(text) => CommandBody::Prompt {
                content: vec![ContentBlock::text(text)],
            },
            Step::Rename(title) => CommandBody::Rename {
                title: title.to_owned(),
            },
        };
        let command = Command::new(id, body);
        let recorded = serde_json::to_string(&command).map_err(|err| err.to_string())?;
        record::push(&mut self.transcript, "command", &recorded);
        self.adapter.handle_command(command);
        let events = self.drain()?;
        let is_done = |event: &EventKind| match (event, step) {
            (EventKind::TurnFinished { outcome }, Step::Prompt(_)) => match outcome {
                TurnOutcome::Completed => Ok(true),
                outcome => Err(format!("the Turn ended {outcome:?}")),
            },
            (EventKind::TitleChanged { .. }, Step::Rename(_)) => Ok(true),
            _ => Ok(false),
        };
        self.read_until(is_done, events)
    }

    /// Reads until `is_done` holds for one of `events`, or of those that follow them.
    fn read_until(
        &mut self,
        is_done: impl Fn(&EventKind) -> Result<bool, String>,
        mut events: Vec<EventKind>,
    ) -> Result<(), String> {
        loop {
            for event in &events {
                if is_done(event)? {
                    return Ok(());
                }
            }
            events = self.read()?.ok_or("pi's output ended")?;
        }
    }

    /// Records what the adapter has to write, and writes it. Returns its events. A notice says
    /// that something went wrong, so it ends the recording, whenever it comes.
    fn drain(&mut self) -> Result<Vec<EventKind>, String> {
        let mut events = Vec::new();
        for output in self.adapter.drain_outputs() {
            match output {
                AdapterOutput::Event { event } => match event.kind {
                    EventKind::Notice { text, .. } => return Err(format!("a notice: {text}")),
                    kind => events.push(kind),
                },
                AdapterOutput::WriteBytes(write) => {
                    let text = std::str::from_utf8(&write.bytes).map_err(|err| err.to_string())?;
                    for line in text.lines() {
                        record::push(&mut self.transcript, "stdin", line);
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

    /// Reads one line from pi. `None` once its output has ended.
    fn read(&mut self) -> Result<Option<Vec<EventKind>>, String> {
        let line = match self.stdout.recv_timeout(record::SILENCE_LIMIT) {
            Ok(line) => line.map_err(|err| format!("reading from pi: {err}"))?,
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!("pi was silent for {:?}", record::SILENCE_LIMIT));
            }
        };
        record::push(&mut self.transcript, "stdout", &line);
        self.adapter
            .feed_output(OutputStream::Stdout, format!("{line}\n").as_bytes());
        self.drain().map(Some)
    }

    /// Closes stdin, records what pi still writes, waits for it to exit and returns the
    /// transcript.
    fn finish(mut self) -> Result<String, String> {
        self.stdin = None;
        while self.read()?.is_some() {}
        record::push(&mut self.transcript, "eof", "true");
        self.adapter.finish_output(OutputStream::Stdout);
        self.drain()?;
        let status = self.child.wait().map_err(|err| err.to_string())?;
        if status.success() {
            Ok(std::mem::take(&mut self.transcript))
        } else {
            Err(format!("pi exited with {status}"))
        }
    }
}

impl Drop for Recording {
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

    use super::{check_version, models_json, record_with, scrubbed};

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
    fn an_unknown_scenario_is_refused_before_pi_runs() {
        let dir = TestDir::new();
        let pi = dir.fake_pi(&tested_version(), "");

        let err = record_with(&dir.0, "nope", &pi, no_scratch).unwrap_err();

        assert!(err.contains("unknown scenario \"nope\""), "{err}");
        assert!(err.contains("streaming, tool_images"), "{err}");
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
            let command = "cargo xtask record-harness --bin \
                           \"$(mise where npm:@earendil-works/pi-coding-agent@1.0.3)\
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
